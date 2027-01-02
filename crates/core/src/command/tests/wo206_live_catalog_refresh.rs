use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;

use super::super::*;
use crate::model::{HarnessKind, ThinkingLevel};
use crate::peer::{
    HostIdentity, ListRemoteThreadsParams, LivePeerTrustStore, PeerCapabilities, PeerGrantDraft,
    PeerMtlsConnector, PeerRpcClient, ReadRemoteThreadParams, RemoteCreateThreadParams,
    RemoteGetCapabilitiesParams, RemoteThreadSendParams, RemoteUpdateThreadConfigParams,
    TrustedPeer,
};
use crate::store::unix_epoch_ms;

static WO206_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo206_temp_dir(tag: &str) -> PathBuf {
    let seq = WO206_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo206-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo206 temp dir");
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

struct Wo206PeerNode {
    handle: CoreHandle,
    host_id: String,
    listen_addr: SocketAddr,
    identity_dir: PathBuf,
}

fn spawn_peer_node(
    dir: &Path,
    name: &str,
    codex_factory: Option<CodexClientFactory>,
) -> Wo206PeerNode {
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
        Some(factory) => CoreRuntime::spawn_file_with_codex_factory(db_path, cfg, factory),
        None => CoreRuntime::spawn_file(db_path, cfg),
    };
    let (host_id, listen_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    Wo206PeerNode {
        handle,
        host_id,
        listen_addr,
        identity_dir,
    }
}

fn mutually_pair(a: &Wo206PeerNode, b: &Wo206PeerNode) {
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
    host: &Wo206PeerNode,
    peer_id: &str,
    expected_version: i64,
    allow_all_workspaces: bool,
    ws_ids: &[&str],
    harnesses: Vec<HarnessKind>,
    allowed_models: BTreeMap<HarnessKind, Vec<String>>,
    capabilities: PeerCapabilities,
) {
    host.handle
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: peer_id.to_string(),
            expected_version,
            draft: PeerGrantDraft {
                allow_all_workspaces,
                allowed_workspace_ids: ws_ids.iter().map(|s| (*s).to_string()).collect(),
                allowed_harnesses: harnesses,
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

fn open_shared_workspace(host: &Wo206PeerNode, ws_dir: &Path, sws_id: &str) -> String {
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
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.project_id == project_id && workspace.enabled =>
        {
            Some(workspace.shared_workspace_id)
        }
        _ => None,
    })
}

async fn connect_rpc_client(
    client_node: &Wo206PeerNode,
    server_node: &Wo206PeerNode,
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
fn wo206_remote_get_capabilities_params_serde_backwards_compat() {
    // 1. Legacy client omitting `refresh` (empty object or only `shared_workspace_id`)
    let empty: RemoteGetCapabilitiesParams = serde_json::from_str("{}").unwrap();
    assert_eq!(empty.shared_workspace_id, None);
    assert!(!empty.refresh);

    let legacy_ws: RemoteGetCapabilitiesParams =
        serde_json::from_str(r#"{"shared_workspace_id":"sws-1"}"#).unwrap();
    assert_eq!(legacy_ws.shared_workspace_id.as_deref(), Some("sws-1"));
    assert!(!legacy_ws.refresh);

    // 2. New client setting `refresh: true` and `refresh: false`
    let with_refresh: RemoteGetCapabilitiesParams =
        serde_json::from_str(r#"{"shared_workspace_id":"sws-1","refresh":true}"#).unwrap();
    assert_eq!(with_refresh.shared_workspace_id.as_deref(), Some("sws-1"));
    assert!(with_refresh.refresh);

    let with_refresh_false: RemoteGetCapabilitiesParams =
        serde_json::from_str(r#"{"refresh":false}"#).unwrap();
    assert_eq!(with_refresh_false.shared_workspace_id, None);
    assert!(!with_refresh_false.refresh);

    // 3. Wire serialization omits `refresh` when false (legacy host compatible), includes when true
    let serialized_default = serde_json::to_value(&legacy_ws).unwrap();
    assert!(
        serialized_default.get("refresh").is_none(),
        "refresh=false must be omitted for backwards compat, got {serialized_default}"
    );
    let serialized_refresh = serde_json::to_value(&with_refresh).unwrap();
    assert_eq!(serialized_refresh["refresh"], json!(true));

    // 4. Unknown fields remain strictly rejected (`deny_unknown_fields`)
    assert!(serde_json::from_str::<RemoteGetCapabilitiesParams>(r#"{"bogus":1}"#).is_err());
}

#[test]
fn wo206_parse_pi_models_json_supports_array_and_object_providers() {
    let sample = r#"{
        "providers": {
            "cpa": {
                "models": [
                    { "id": "gpt-6.1-sol" },
                    { "id": "gpt-6.1-terra" },
                    { "id": "cpa/gpt-6.1-sol" }
                ]
            },
            "magpie": {
                "models": [
                    { "id": "group/deepseek-flash" },
                    { "id": "birdman/deepseek-v4.1-flash-FREE" }
                ]
            },
            "custom": {
                "models": {
                    "qwen3-coder-plus": { "name": "Qwen3 Coder Plus" }
                }
            }
        }
    }"#;
    let models = peer_rpc::parse_pi_models_json(sample);
    assert!(models.contains(&"cpa/gpt-6.1-sol".to_string()));
    assert!(models.contains(&"cpa/gpt-6.1-terra".to_string()));
    assert!(models.contains(&"magpie/group/deepseek-flash".to_string()));
    assert!(models.contains(&"magpie/birdman/deepseek-v4.1-flash-FREE".to_string()));
    assert!(models.contains(&"custom/qwen3-coder-plus".to_string()));
    // Duplicate `cpa/gpt-6.1-sol` is deduplicated
    assert_eq!(
        models.iter().filter(|m| m.as_str() == "cpa/gpt-6.1-sol").count(),
        1
    );
}

#[test]
fn wo206_personal_grant_merges_live_harnesses_models_and_supports_live_refresh() {
    let dir = wo206_temp_dir("personal-live-merge");
    let model_list_calls = Arc::new(AtomicUsize::new(0));
    let model_list_calls_clone = Arc::clone(&model_list_calls);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let calls = Arc::clone(&model_list_calls_clone);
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
                                "userAgent": "mock-codex/wo206",
                                "codexHome": "C:\\codex",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    "model/list" => {
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        let models = if n == 1 {
                            json!([
                                {
                                    "id": "gpt-6.3-live-v1",
                                    "model": "gpt-6.3-live-v1",
                                    "displayName": "GPT-6.3 Live v1",
                                    "description": "First catalog snapshot",
                                    "defaultReasoningEffort": "high",
                                    "supportedReasoningEfforts": ["low", "medium", "high", "xhigh"],
                                    "isDefault": true,
                                    "hidden": false
                                }
                            ])
                        } else {
                            json!([
                                {
                                    "id": "gpt-6.4-live-refreshed",
                                    "model": "gpt-6.4-live-refreshed",
                                    "displayName": "GPT-6.4 Live Refreshed",
                                    "description": "Refreshed catalog snapshot",
                                    "defaultReasoningEffort": "high",
                                    "supportedReasoningEfforts": ["low", "medium", "high", "xhigh"],
                                    "isDefault": true,
                                    "hidden": false
                                },
                                {
                                    "id": "gpt-6.3-live-v1",
                                    "model": "gpt-6.3-live-v1",
                                    "displayName": "GPT-6.3 Live v1",
                                    "description": "Previous model",
                                    "defaultReasoningEffort": "high",
                                    "supportedReasoningEfforts": ["low", "medium", "high"],
                                    "isDefault": false,
                                    "hidden": false
                                }
                            ])
                        };
                        send(
                            &mut w,
                            json!({
                                "id": id.unwrap(),
                                "result": { "data": models, "nextCursor": null }
                            }),
                        );
                    }
                    "thread/start" => send(
                        &mut w,
                        json!({
                            "id": id.unwrap(),
                            "result": {
                                "thread": { "id": "codex-live-thr-1" },
                                "model": msg["params"]["model"].as_str().unwrap_or("gpt-6.4-live-refreshed"),
                                "cwd": msg["params"]["cwd"]
                            }
                        }),
                    ),
                    "turn/start" => send(
                        &mut w,
                        json!({
                            "id": id.unwrap(),
                            "result": { "turn": { "id": "turn-live-1", "status": "completed", "items": [] } }
                        }),
                    ),
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let server = spawn_peer_node(&dir, "server", Some(codex_factory));
    let mobile = spawn_peer_node(&dir, "mobile", None);
    mutually_pair(&server, &mobile);

    let sws_id = open_shared_workspace(&server, &dir.join("ws-personal"), "sws-wo206-personal");

    // Stale pairing-day full personal-device grant: all 3 legacy core harnesses (Codex/Pi/Agy)
    // with stale models, and ZERO OpenCode / QwenCode harnesses in the static grant snapshot!
    let mut static_models = BTreeMap::new();
    static_models.insert(HarnessKind::Codex, vec!["stale-pairing-model".to_string()]);
    static_models.insert(HarnessKind::Pi, vec!["claude-sonnet-4".to_string()]);
    static_models.insert(HarnessKind::Agy, vec!["gemini-2.5-pro".to_string()]);
    set_peer_grant(
        &server,
        &mobile.host_id,
        0,
        true,
        &[],
        vec![HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy],
        static_models,
        PeerCapabilities::all(),
    );

    // 1. Trigger initial Codex model load on host -> populates live codex_catalog + keeps client alive
    server
        .handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ModelsLoaded {
            harness: HarnessKind::Codex,
            models,
        } if models.iter().any(|m| m.id == "gpt-6.3-live-v1") => Some(()),
        _ => None,
    });

    // Also seed live catalogs for newly added harnesses (OpenCode & QwenCode) post-pairing
    server.handle.peer_shared.set_live_catalog_models(
        HarnessKind::OpenCode,
        vec![
            "magpie/group/deepseek-flash".to_string(),
            "openai/gpt-5.4".to_string(),
        ],
    );
    server.handle.peer_shared.set_live_catalog_models(
        HarnessKind::QwenCode,
        vec!["qwen3-coder-plus".to_string()],
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let client = connect_rpc_client(&mobile, &server).await;

        // 2. Non-refresh get_capabilities returns merged live harnesses + freshest models first!
        let caps1 = client
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some(sws_id.clone()),
                refresh: false,
            })
            .await
            .expect("get_capabilities without refresh");
        assert!(
            caps1
                .features
                .iter()
                .any(|f| f == FEATURE_LIVE_CATALOG_REFRESH_V1),
            "host must advertise live_catalog_refresh_v1 feature: {:?}",
            caps1.features
        );
        assert!(caps1.harnesses.contains(&HarnessKind::Codex));
        assert!(caps1.harnesses.contains(&HarnessKind::OpenCode));
        assert!(caps1.harnesses.contains(&HarnessKind::QwenCode));
        let codex_models_1 = caps1
            .models_by_harness
            .get(&HarnessKind::Codex)
            .expect("codex models");
        assert_eq!(
            codex_models_1[0], "gpt-6.3-live-v1",
            "freshest live Codex model must come before stale static grant model: {codex_models_1:?}"
        );
        assert!(codex_models_1.contains(&"stale-pairing-model".to_string()));
        assert_eq!(
            caps1.models_by_harness.get(&HarnessKind::OpenCode),
            Some(&vec![
                "magpie/group/deepseek-flash".to_string(),
                "openai/gpt-5.4".to_string()
            ])
        );

        // 3. Force-refresh get_capabilities(refresh=true) triggers non-blocking live Codex `model/list`
        //    and immediately returns the newly discovered `gpt-6.4-live-refreshed`!
        let caps2 = client
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some(sws_id.clone()),
                refresh: true,
            })
            .await
            .expect("get_capabilities with refresh=true");
        assert!(
            model_list_calls.load(Ordering::SeqCst) >= 2,
            "refresh=true must trigger live Codex model/list call"
        );
        let codex_models_2 = caps2
            .models_by_harness
            .get(&HarnessKind::Codex)
            .expect("refreshed codex models");
        assert_eq!(
            codex_models_2[0], "gpt-6.4-live-refreshed",
            "refreshed live model must be at the front: {codex_models_2:?}"
        );

        // 4. create_thread accepts the live refreshed Codex model NOT in static pairing-day grant
        let created_codex = client
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6.4-live-refreshed".to_string()),
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "test live model creation".to_string(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".to_string()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect("personal grant must accept live refreshed Codex model in create_thread");
        assert_eq!(
            created_codex.model_id.as_deref(),
            Some("gpt-6.4-live-refreshed")
        );

        // 5. update_thread_config accepts switching to another live model NOT in static grant
        let updated = client
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: created_codex.thread_id.clone(),
                model_id: Some("gpt-6.3-live-v1".to_string()),
                thinking_level: Some(ThinkingLevel::Medium),
                permission_mode: None,
            })
            .await
            .expect("personal grant must accept live model in update_thread_config");
        assert_eq!(updated.model_id.as_deref(), Some("gpt-6.3-live-v1"));
        assert_eq!(updated.thinking_level, Some(ThinkingLevel::Medium));

        // 6. create_thread ALSO accepts a post-pairing newly available harness (OpenCode) & its live model
        let created_oc = client
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::OpenCode,
                model_id: Some("magpie/group/deepseek-flash".to_string()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "test post-pairing opencode harness".to_string(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".to_string()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect("personal grant must accept live OpenCode harness and model");
        assert_eq!(created_oc.harness, HarnessKind::OpenCode);
        assert_eq!(
            created_oc.model_id.as_deref(),
            Some("magpie/group/deepseek-flash")
        );
    });

    mobile.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo206_restricted_guest_grant_strictly_blocks_live_harnesses_and_models() {
    let dir = wo206_temp_dir("restricted-guest-strict");
    let server = spawn_peer_node(&dir, "server", None);
    let guest = spawn_peer_node(&dir, "guest", None);
    mutually_pair(&server, &guest);

    let sws_id = open_shared_workspace(&server, &dir.join("ws-guest"), "sws-wo206-guest");

    // Seed rich live catalogs on the host across Codex, OpenCode, and Agy
    server.handle.peer_shared.set_live_catalog_models(
        HarnessKind::Codex,
        vec![
            "gpt-6.4-live-secret".to_string(),
            "allowed-guest-model".to_string(),
        ],
    );
    server.handle.peer_shared.set_live_catalog_models(
        HarnessKind::OpenCode,
        vec!["magpie/group/deepseek-flash".to_string()],
    );
    server.handle.peer_shared.set_live_catalog_models(
        HarnessKind::Agy,
        vec!["gemini-4-neon".to_string()],
    );

    // Restricted scoped guest grant (`allow_all_workspaces = false`):
    // ONLY Codex + `allowed-guest-model` on `sws-wo206-guest`!
    let mut guest_models = BTreeMap::new();
    guest_models.insert(HarnessKind::Codex, vec!["allowed-guest-model".to_string()]);
    set_peer_grant(
        &server,
        &guest.host_id,
        0,
        false,
        &[sws_id.as_str()],
        vec![HarnessKind::Codex],
        guest_models,
        PeerCapabilities::all(),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let client = connect_rpc_client(&guest, &server).await;

        // 1. Both refresh=false and refresh=true strictly return ONLY static grant allowlist
        for refresh in [false, true] {
            let caps = client
                .get_capabilities(&RemoteGetCapabilitiesParams {
                    shared_workspace_id: Some(sws_id.clone()),
                    refresh,
                })
                .await
                .expect("guest get_capabilities");
            assert_eq!(caps.harnesses, vec![HarnessKind::Codex]);
            assert_eq!(
                caps.models_by_harness.get(&HarnessKind::Codex),
                Some(&vec!["allowed-guest-model".to_string()])
            );
            assert!(!caps.models_by_harness.contains_key(&HarnessKind::OpenCode));
            assert!(!caps.models_by_harness.contains_key(&HarnessKind::Agy));
        }

        // 2. create_thread with live model outside guest allowlist -> strictly 403 permission_denied
        let err_model = client
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6.4-live-secret".to_string()),
                thinking_level: None,
                first_prompt: "unauthorized live model".to_string(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: None,
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect_err("restricted guest must be denied live model outside grant");
        assert_eq!(err_model.status_code, 403);
        assert_eq!(err_model.code, "permission_denied");

        // 3. create_thread with live harness outside guest allowlist -> strictly 403 permission_denied
        let err_harness = client
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::OpenCode,
                model_id: Some("magpie/group/deepseek-flash".to_string()),
                thinking_level: None,
                first_prompt: "unauthorized live harness".to_string(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: None,
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect_err("restricted guest must be denied live harness outside grant");
        assert_eq!(err_harness.status_code, 403);
        assert_eq!(err_harness.code, "permission_denied");

        // 4. create_thread with explicitly allowed model succeeds, then update_thread_config to
        //    ungranted live model is strictly rejected with 403 permission_denied
        let created = client
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("allowed-guest-model".to_string()),
                thinking_level: None,
                first_prompt: "allowed guest prompt".to_string(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: None,
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect("restricted guest can create with allowed model");

        let err_update = client
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: created.thread_id,
                model_id: Some("gpt-6.4-live-secret".to_string()),
                thinking_level: None,
                permission_mode: None,
            })
            .await
            .expect_err("restricted guest must be denied update_thread_config to ungranted live model");
        assert_eq!(err_update.status_code, 403);
        assert_eq!(err_update.code, "permission_denied");
    });

    guest.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo206_allow_all_workspaces_with_restricted_harness_subset_blocks_ungranted_harnesses() {
    let dir = wo206_temp_dir("subset-harness-strict");
    let server = spawn_peer_node(&dir, "server", None);
    let peer = spawn_peer_node(&dir, "peer", None);
    mutually_pair(&server, &peer);

    let ws_dir = dir.join("ws-subset");
    std::fs::create_dir_all(&ws_dir).unwrap();
    server
        .handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let project_id = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });
    server
        .handle
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project_id.clone(),
            shared_workspace_id: Some("sws-wo206-subset".to_string()),
            enabled: true,
        })
        .unwrap();
    let sws_id = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.project_id == project_id && workspace.enabled =>
        {
            Some(workspace.shared_workspace_id)
        }
        _ => None,
    });

    // Seed live host catalogs for Codex, Pi, Agy, and OpenCode
    server.handle.peer_shared.set_live_catalog_models(
        HarnessKind::Codex,
        vec!["gpt-6.4-live".to_string(), "stale-codex-model".to_string()],
    );
    server.handle.peer_shared.set_live_catalog_models(
        HarnessKind::Pi,
        vec!["cpa/gpt-6.1-sol".to_string()],
    );
    server.handle.peer_shared.set_live_catalog_models(
        HarnessKind::OpenCode,
        vec!["magpie/group/deepseek-flash".to_string()],
    );
    server.handle.peer_shared.set_live_catalog_models(
        HarnessKind::Agy,
        vec!["gemini-4-neon".to_string()],
    );

    // Create existing local Pi and OpenCode threads inside the shared workspace
    server
        .handle
        .try_send(UiCommand::CreateThread {
            workspace_id: project_id.clone(),
            title: "Local Pi Thread".to_string(),
            harness: HarnessKind::Pi,
            native_session_id: None,
            model_id: Some("cpa/gpt-6.1-sol".to_string()),
            thinking_level: None,
        })
        .unwrap();
    let pi_thread_id = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } if thread.title == "Local Pi Thread" => {
            Some(thread.id)
        }
        _ => None,
    });

    server
        .handle
        .try_send(UiCommand::CreateThread {
            workspace_id: project_id.clone(),
            title: "Local OpenCode Thread".to_string(),
            harness: HarnessKind::OpenCode,
            native_session_id: None,
            model_id: Some("magpie/group/deepseek-flash".to_string()),
            thinking_level: None,
        })
        .unwrap();
    let opencode_thread_id = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } if thread.title == "Local OpenCode Thread" => {
            Some(thread.id)
        }
        _ => None,
    });

    // Grant has allow_all_workspaces=true BUT explicitly restricts allowed_harnesses to ONLY Codex!
    let mut subset_models = BTreeMap::new();
    subset_models.insert(HarnessKind::Codex, vec!["stale-codex-model".to_string()]);
    set_peer_grant(
        &server,
        &peer.host_id,
        0,
        true,
        &[],
        vec![HarnessKind::Codex],
        subset_models,
        PeerCapabilities::all(),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let client = connect_rpc_client(&peer, &server).await;

        // 1. get_capabilities (both refresh=false & refresh=true) MUST expose ONLY Codex (never Pi/Agy/OpenCode)
        for refresh in [false, true] {
            let caps = client
                .get_capabilities(&RemoteGetCapabilitiesParams {
                    shared_workspace_id: Some(sws_id.clone()),
                    refresh,
                })
                .await
                .expect("subset get_capabilities");
            assert_eq!(caps.harnesses, vec![HarnessKind::Codex]);
            assert!(!caps.models_by_harness.contains_key(&HarnessKind::Pi));
            assert!(!caps.models_by_harness.contains_key(&HarnessKind::OpenCode));
            assert!(!caps.models_by_harness.contains_key(&HarnessKind::Agy));
            let codex_models = caps
                .models_by_harness
                .get(&HarnessKind::Codex)
                .expect("codex models present");
            assert_eq!(codex_models[0], "gpt-6.4-live");
        }

        // 2. create_thread for Pi and OpenCode MUST be strictly denied (403 permission_denied)
        for (ungranted_harness, model) in [
            (HarnessKind::Pi, "cpa/gpt-6.1-sol"),
            (HarnessKind::OpenCode, "magpie/group/deepseek-flash"),
        ] {
            let err = client
                .create_thread(&RemoteCreateThreadParams {
                    shared_workspace_id: sws_id.clone(),
                    harness: ungranted_harness,
                    model_id: Some(model.to_string()),
                    thinking_level: None,
                    first_prompt: "must be blocked".to_string(),
                    client_op_id: None,
                    references: Vec::new(),
                    annotations: Vec::new(),
                    creation_intent: None,
                    image_attachments: Vec::new(),
                    file_attachments: Vec::new(),
                    permission_mode: None,
                })
                .await
                .expect_err("ungranted harness must be blocked in create_thread");
            assert_eq!(err.status_code, 403);
            assert_eq!(err.code, "permission_denied");
        }

        // 3. update_thread_config and read_thread on existing Pi / OpenCode threads MUST be strictly blocked (404 not_found)
        for (ungranted_tid, model) in [
            (&pi_thread_id, "cpa/gpt-6.1-sol"),
            (&opencode_thread_id, "magpie/group/deepseek-flash"),
        ] {
            let err = client
                .update_thread_config(&RemoteUpdateThreadConfigParams {
                    shared_workspace_id: Some(sws_id.clone()),
                    thread_id: ungranted_tid.clone(),
                    model_id: Some(model.to_string()),
                    thinking_level: None,
                    permission_mode: None,
                })
                .await
                .expect_err("ungranted harness thread must be blocked in update_thread_config");
            assert_eq!(err.status_code, 404);
            assert_eq!(err.code, "not_found");

            let read_err = client
                .read_thread(&ReadRemoteThreadParams {
                    shared_workspace_id: Some(sws_id.clone()),
                    thread_id: ungranted_tid.clone(),
                    view: "messages".to_string(),
                    at_seq: None,
                    cursor_seq: None,
                    expected_sha256: None,
                    before_seq: None,
                    after_seq: None,
                    limit: Some(20),
                    max_bytes: None,
                })
                .await
                .expect_err("ungranted harness thread must be blocked in read_thread");
            assert_eq!(read_err.status_code, 404);
            assert_eq!(read_err.code, "not_found");
        }

        // 3b. list_threads MUST NOT expose ungranted Pi / OpenCode threads
        let listed_subset = client
            .list_threads(&ListRemoteThreadsParams {
                shared_workspace_id: Some(sws_id.clone()),
                search: None,
                cursor: None,
                limit: Some(50),
                top_level_only: None,
            })
            .await
            .expect("subset list_threads succeeds");
        assert!(
            !listed_subset
                .threads
                .iter()
                .any(|t| t.thread_id == pi_thread_id || t.thread_id == opencode_thread_id),
            "subset grant must never leak ungranted Pi/OpenCode threads in list_threads: {:?}",
            listed_subset.threads
        );

        // 4. Allowed Codex harness still works for create_thread & update_thread_config
        let created_codex = client
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6.4-live".to_string()),
                thinking_level: None,
                first_prompt: "allowed codex prompt".to_string(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: None,
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect("allowed Codex harness succeeds");
        let updated_codex = client
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: created_codex.thread_id,
                model_id: Some("stale-codex-model".to_string()),
                thinking_level: Some(ThinkingLevel::Low),
                permission_mode: None,
            })
            .await
            .expect("allowed Codex update_thread_config succeeds");
        assert_eq!(updated_codex.model_id.as_deref(), Some("stale-codex-model"));
    });

    peer.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo206_personal_grant_live_model_and_harness_threads_visible_in_list_and_read_thread() {
    let dir = wo206_temp_dir("live-list-read-send");
    let model_list_calls = Arc::new(AtomicUsize::new(0));
    let model_list_calls_clone = Arc::clone(&model_list_calls);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let calls = Arc::clone(&model_list_calls_clone);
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
                                "userAgent": "mock-codex/wo206-r2",
                                "codexHome": "C:\\codex",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    "model/list" => {
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        let models = if n == 1 {
                            json!([
                                {
                                    "id": "gpt-6.3-initial",
                                    "model": "gpt-6.3-initial",
                                    "displayName": "GPT-6.3 Initial",
                                    "description": "Initial catalog snapshot",
                                    "defaultReasoningEffort": "high",
                                    "supportedReasoningEfforts": ["low", "medium", "high"],
                                    "isDefault": true,
                                    "hidden": false
                                }
                            ])
                        } else {
                            json!([
                                {
                                    "id": "gpt-6.5-live-refreshed",
                                    "model": "gpt-6.5-live-refreshed",
                                    "displayName": "GPT-6.5 Live Refreshed",
                                    "description": "Refreshed catalog snapshot",
                                    "defaultReasoningEffort": "high",
                                    "supportedReasoningEfforts": ["low", "medium", "high"],
                                    "isDefault": true,
                                    "hidden": false
                                }
                            ])
                        };
                        send(
                            &mut w,
                            json!({
                                "id": id.unwrap(),
                                "result": { "data": models, "nextCursor": null }
                            }),
                        );
                    }
                    "thread/start" => send(
                        &mut w,
                        json!({
                            "id": id.unwrap(),
                            "result": {
                                "thread": { "id": "codex-r2-thr-1" },
                                "model": msg["params"]["model"].as_str().unwrap_or("gpt-6.5-live-refreshed"),
                                "cwd": msg["params"]["cwd"]
                            }
                        }),
                    ),
                    "turn/start" => send(
                        &mut w,
                        json!({
                            "id": id.unwrap(),
                            "result": { "turn": { "id": "turn-r2-1", "status": "completed", "items": [] } }
                        }),
                    ),
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let server = spawn_peer_node(&dir, "server", Some(codex_factory));
    let mobile = spawn_peer_node(&dir, "mobile", None);
    mutually_pair(&server, &mobile);

    let sws_id = open_shared_workspace(&server, &dir.join("ws-r2-live"), "sws-wo206-r2-live");

    // Unrestricted personal-device grant with stale pairing-day models and legacy [Codex, Pi, Agy]
    // (NO `gpt-6.5-live-refreshed` and NO `OpenCode` in the static grant!).
    let mut static_models = BTreeMap::new();
    static_models.insert(HarnessKind::Codex, vec!["stale-codex-model".to_string()]);
    static_models.insert(HarnessKind::Pi, vec!["claude-sonnet-4".to_string()]);
    static_models.insert(HarnessKind::Agy, vec!["gemini-2.5-pro".to_string()]);
    set_peer_grant(
        &server,
        &mobile.host_id,
        0,
        true,
        &[],
        vec![HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy],
        static_models,
        PeerCapabilities::all(),
    );

    // Load initial Codex catalog so Codex client is alive.
    server
        .handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ModelsLoaded {
            harness: HarnessKind::Codex,
            models,
        } if models.iter().any(|m| m.id == "gpt-6.3-initial") => Some(()),
        _ => None,
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let client = connect_rpc_client(&mobile, &server).await;

        // 1. Warm the effective-grant cache BEFORE live refresh & before OpenCode discovery.
        let caps_before = client
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some(sws_id.clone()),
                refresh: false,
            })
            .await
            .expect("warm effective grant cache");
        assert!(
            !caps_before
                .models_by_harness
                .get(&HarnessKind::Codex)
                .map(|v| v.iter().any(|m| m == "gpt-6.5-live-refreshed"))
                .unwrap_or(false)
        );
        let epoch_before = server.handle.peer_shared.live_catalog_epoch();

        // 2. Force live refresh (discovers `gpt-6.5-live-refreshed`) AND seed live `OpenCode`
        //    harness; both MUST bump `live_catalog_epoch` and invalidate the cached effective grant!
        let caps_refreshed = client
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some(sws_id.clone()),
                refresh: true,
            })
            .await
            .expect("refresh live capabilities");
        assert!(
            caps_refreshed
                .models_by_harness
                .get(&HarnessKind::Codex)
                .map(|v| v.iter().any(|m| m == "gpt-6.5-live-refreshed"))
                .unwrap_or(false),
            "refreshed capabilities must expose gpt-6.5-live-refreshed"
        );
        server.handle.peer_shared.set_live_catalog_models(
            HarnessKind::OpenCode,
            vec!["magpie/group/deepseek-flash".to_string()],
        );
        assert!(
            server.handle.peer_shared.live_catalog_epoch() > epoch_before,
            "live catalog updates must bump live_catalog_epoch to invalidate cached effective grant"
        );

        // 3. Create one thread with the live-refreshed Codex model AND one with the live-discovered
        //    OpenCode harness (neither present in the static pairing-day grant).
        let created_codex = client
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6.5-live-refreshed".to_string()),
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "r2 regression live codex model".to_string(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".to_string()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect("create_thread with live-refreshed model succeeds");

        let created_oc = client
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::OpenCode,
                model_id: Some("magpie/group/deepseek-flash".to_string()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "r2 regression live opencode harness".to_string(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".to_string()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect("create_thread with live-discovered OpenCode harness succeeds");

        // 4. list_threads MUST include BOTH threads (previously filtered out by raw grant check!)
        let listed = client
            .list_threads(&ListRemoteThreadsParams {
                shared_workspace_id: Some(sws_id.clone()),
                search: None,
                cursor: None,
                limit: Some(50),
                top_level_only: None,
            })
            .await
            .expect("list_threads succeeds");
        let listed_ids: Vec<&str> = listed.threads.iter().map(|t| t.thread_id.as_str()).collect();
        assert!(
            listed_ids.contains(&created_codex.thread_id.as_str()),
            "list_threads must include live-refreshed model thread {}, got {:?}",
            created_codex.thread_id,
            listed_ids
        );
        assert!(
            listed_ids.contains(&created_oc.thread_id.as_str()),
            "list_threads must include live-discovered OpenCode thread {}, got {:?}",
            created_oc.thread_id,
            listed_ids
        );

        // 5. read_thread MUST succeed (NOT 404!) on BOTH threads via authorize_peer_thread
        let codex_read = client
            .read_thread(&ReadRemoteThreadParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: created_codex.thread_id.clone(),
                view: "messages".to_string(),
                at_seq: None,
                cursor_seq: None,
                expected_sha256: None,
                before_seq: None,
                after_seq: None,
                limit: Some(20),
                max_bytes: None,
            })
            .await
            .expect("read_thread must succeed (NOT 404) for live-refreshed model thread");
        assert_eq!(
            codex_read["thread_id"].as_str(),
            Some(created_codex.thread_id.as_str())
        );

        let oc_read = client
            .read_thread(&ReadRemoteThreadParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: created_oc.thread_id.clone(),
                view: "messages".to_string(),
                at_seq: None,
                cursor_seq: None,
                expected_sha256: None,
                before_seq: None,
                after_seq: None,
                limit: Some(20),
                max_bytes: None,
            })
            .await
            .expect("read_thread must succeed (NOT 404) for live-discovered OpenCode thread");
        assert_eq!(
            oc_read["thread_id"].as_str(),
            Some(created_oc.thread_id.as_str())
        );

        // 6. thread_send MUST also succeed (NOT 404!) on the live-refreshed model thread
        let send_resp = client
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: created_codex.thread_id.clone(),
                message: "follow-up on live-refreshed model thread".to_string(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
            })
            .await
            .expect("thread_send must succeed (NOT 404) on live-refreshed model thread");
        assert_eq!(
            send_resp["thread_id"].as_str(),
            Some(created_codex.thread_id.as_str())
        );
    });

    mobile.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}
