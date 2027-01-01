use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;

use super::super::*;
use crate::context::{
    ContextProposalDecision, ContextProposalPayload, ExpectedContextTarget, FactKind,
    FactScopeKind,
};
use crate::control::SessionControlCommand;
use crate::control::pipe::{PipeControlRequest, handle_pipe_request_line};
use crate::model::HarnessKind;
use crate::peer::{
    FEATURE_CONTEXT_PROPOSALS_V1, HostIdentity, LivePeerTrustStore, PeerCapabilities,
    PeerGrantDraft, PeerMtlsConnector, PeerPushEvent, PeerRpcClient,
    RemoteContextProposalDecision, RemoteGetCapabilitiesParams, RemoteListContextProposalsParams,
    RemoteResolveContextProposalParams, RemoteThreadViewUpdate, SubscribeThreadViewParams,
    TrustedPeer,
};
use crate::store::schema::CURRENT_SCHEMA_VERSION;
use crate::store::unix_epoch_ms;

static WO207_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo207_temp_dir(tag: &str) -> PathBuf {
    let seq = WO207_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo207-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo207 temp dir");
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

struct Wo207PeerNode {
    handle: CoreHandle,
    host_id: String,
    listen_addr: SocketAddr,
    identity_dir: PathBuf,
}

fn spawn_peer_node(dir: &Path, name: &str) -> Wo207PeerNode {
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
    let handle = CoreRuntime::spawn_file(db_path, cfg);
    let (host_id, listen_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    Wo207PeerNode {
        handle,
        host_id,
        listen_addr,
        identity_dir,
    }
}

fn mutually_pair(a: &Wo207PeerNode, b: &Wo207PeerNode) {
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
    host: &Wo207PeerNode,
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

fn open_workspace(host: &Wo207PeerNode, ws_dir: &Path) -> String {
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

fn open_shared_workspace(host: &Wo207PeerNode, ws_dir: &Path, sws_id: &str) -> (String, String) {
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

fn create_thread_with_long_session(
    host: &Wo207PeerNode,
    project_id: &str,
    title: &str,
) -> String {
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
    let tid = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } if thread.workspace_id == project_id => {
            Some(thread.id)
        }
        _ => None,
    });
    host.handle
        .try_send(UiCommand::SetThreadLongSessionEnabled {
            thread_id: tid.clone(),
            enabled: true,
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadContextInspectorLoaded(snap)
            if snap.thread_id == tid && snap.approval_rule_enabled =>
        {
            Some(())
        }
        _ => None,
    });
    tid
}

fn submit_context_proposal(
    host: &Wo207PeerNode,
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

async fn connect_rpc_client(
    client_node: &Wo207PeerNode,
    server_node: &Wo207PeerNode,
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
fn wo207_capabilities_advertise_context_proposals_v1_and_serde_contracts() {
    assert_eq!(FEATURE_CONTEXT_PROPOSALS_V1, "context_proposals_v1");
    assert_eq!(
        crate::command::FEATURE_CONTEXT_PROPOSALS_V1,
        "context_proposals_v1"
    );

    // Strict deny_unknown_fields checks on request DTOs
    assert!(
        serde_json::from_str::<RemoteListContextProposalsParams>(
            r#"{"thread_id":"thr-1","bogus":true}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<RemoteResolveContextProposalParams>(
            r#"{"thread_id":"thr-1","proposal_id":"cp-1","decision":{"kind":"ignore"},"extra":1}"#
        )
        .is_err()
    );

    // Tagged decision JSON roundtrips
    let approve_fact_json = json!({
        "kind": "approve_fact",
        "scope": "project",
        "topic_key": "release.semver",
        "fact_kind": "task_constraint",
        "content": "新功能递增 minor"
    });
    let parsed_fact: RemoteContextProposalDecision =
        serde_json::from_value(approve_fact_json).expect("parse approve_fact");
    assert!(matches!(
        parsed_fact,
        RemoteContextProposalDecision::ApproveFact {
            scope: FactScopeKind::Project,
            fact_kind: FactKind::TaskConstraint,
            ..
        }
    ));

    let approve_cred_json = json!({
        "kind": "approve_credential_guide",
        "alias": "gitcode_token",
        "purpose": "发布 Release",
        "allowed_actions": ["git push gitcode"],
        "usage_hint": "从环境变量读取",
        "require_approval": true
    });
    let parsed_cred: RemoteContextProposalDecision =
        serde_json::from_value(approve_cred_json).expect("parse approve_credential_guide");
    assert!(matches!(
        parsed_cred,
        RemoteContextProposalDecision::ApproveCredentialGuide {
            require_approval: true,
            ..
        }
    ));

    let parsed_ignore: RemoteContextProposalDecision =
        serde_json::from_value(json!({ "kind": "ignore" })).expect("parse ignore");
    assert_eq!(parsed_ignore, RemoteContextProposalDecision::Ignore);

    // Capability feature advertisement check on real Peer RPC host
    let dir = wo207_temp_dir("caps-feature");
    let server = spawn_peer_node(&dir, "server");
    let client = spawn_peer_node(&dir, "client");
    mutually_pair(&server, &client);
    let (_proj_id, sws_id) = open_shared_workspace(&server, &dir.join("ws-a"), "sws-a");

    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".to_string()]);
    set_peer_grant(
        &server,
        &client.host_id,
        0,
        false,
        &[sws_id.as_str()],
        vec![HarnessKind::Codex],
        allowed_models.clone(),
        PeerCapabilities::read_only(),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let caps = rpc
            .get_capabilities(&RemoteGetCapabilitiesParams::default())
            .await
            .expect("get_capabilities");
        assert!(
            caps.features.iter().any(|f| f == FEATURE_CONTEXT_PROPOSALS_V1),
            "features must include context_proposals_v1 when ReadThread is enabled: {:?}",
            caps.features
        );
    });

    // When ReadThread is disabled, feature flag is omitted.
    let mut no_read = PeerCapabilities::none();
    no_read.allow_list_threads = true;
    set_peer_grant(
        &server,
        &client.host_id,
        1,
        false,
        &[sws_id.as_str()],
        vec![HarnessKind::Codex],
        allowed_models,
        no_read,
    );
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let caps = rpc
            .get_capabilities(&RemoteGetCapabilitiesParams::default())
            .await
            .expect("get_capabilities without read_thread");
        assert!(
            !caps.features.iter().any(|f| f == FEATURE_CONTEXT_PROPOSALS_V1),
            "features must omit context_proposals_v1 without ReadThread: {:?}",
            caps.features
        );
    });

    server.handle.shutdown();
    client.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo207_list_context_proposals_returns_fact_and_credential_guide_and_rejects_unauthorized() {
    let dir = wo207_temp_dir("list-proposals");
    let server = spawn_peer_node(&dir, "server");
    let client = spawn_peer_node(&dir, "client");
    mutually_pair(&server, &client);

    let (proj_shared, sws_id) = open_shared_workspace(&server, &dir.join("ws-shared"), "sws-a");
    let proj_private = open_workspace(&server, &dir.join("ws-private"));

    let shared_tid = create_thread_with_long_session(&server, &proj_shared, "Shared Thread");
    let private_tid = create_thread_with_long_session(&server, &proj_private, "Private Thread");

    let (fact_pid, _) = submit_context_proposal(
        &server,
        &shared_tid,
        "req-fact-1",
        json!({
            "kind": "fact",
            "topic_key": "deploy.port",
            "fact_kind": "task_constraint",
            "content": "默认后端端口为 8088",
            "suggested_scope": "thread",
            "request_id": "req-fact-1",
        }),
    );
    let (cred_pid, _) = submit_context_proposal(
        &server,
        &shared_tid,
        "req-cred-1",
        json!({
            "kind": "credential_guide",
            "alias": "release_token",
            "purpose": "发布版本附件",
            "allowed_actions": ["git push", "upload release"],
            "usage_hint": "从环境变量 RELEASE_TOKEN 读取",
            "request_id": "req-cred-1",
        }),
    );

    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".to_string()]);
    set_peer_grant(
        &server,
        &client.host_id,
        0,
        false,
        &[sws_id.as_str()],
        vec![HarnessKind::Codex],
        allowed_models.clone(),
        PeerCapabilities::read_only(),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;

        // Authorized thread returns both pending Fact and CredentialGuide proposals
        let listed = rpc
            .list_context_proposals(&RemoteListContextProposalsParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: shared_tid.clone(),
            })
            .await
            .expect("list_context_proposals on authorized thread");
        assert_eq!(listed.host_id, server.host_id);
        assert_eq!(listed.thread_id, shared_tid);
        assert_eq!(listed.pending_proposals.len(), 2);
        assert!(listed.pending_proposals.iter().any(|p| {
            p.proposal_id == fact_pid
                && matches!(
                    &p.payload,
                    ContextProposalPayload::Fact { topic_key, content, .. }
                        if topic_key == "deploy.port" && content == "默认后端端口为 8088"
                )
        }));
        assert!(listed.pending_proposals.iter().any(|p| {
            p.proposal_id == cred_pid
                && matches!(
                    &p.payload,
                    ContextProposalPayload::CredentialGuide { alias, purpose, .. }
                        if alias == "release_token" && purpose == "发布版本附件"
                )
        }));

        // Unshared workspace thread is rejected with 404 not_found
        let err_private = rpc
            .list_context_proposals(&RemoteListContextProposalsParams {
                shared_workspace_id: None,
                thread_id: private_tid.clone(),
            })
            .await
            .expect_err("unshared thread must be rejected");
        assert_eq!(err_private.status_code, 404);
        assert_eq!(err_private.code, "not_found");

        // Mismatched shared_workspace_id is rejected with 404 not_found
        let err_wrong_ws = rpc
            .list_context_proposals(&RemoteListContextProposalsParams {
                shared_workspace_id: Some("sws-nonexistent".to_string()),
                thread_id: shared_tid.clone(),
            })
            .await
            .expect_err("mismatched shared_workspace_id must be rejected");
        assert_eq!(err_wrong_ws.status_code, 404);
    });

    // Revoking ReadThread returns 403 permission_denied
    let mut no_read = PeerCapabilities::none();
    no_read.allow_list_threads = true;
    set_peer_grant(
        &server,
        &client.host_id,
        1,
        false,
        &[sws_id.as_str()],
        vec![HarnessKind::Codex],
        allowed_models,
        no_read,
    );
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let err_403 = rpc
            .list_context_proposals(&RemoteListContextProposalsParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: shared_tid.clone(),
            })
            .await
            .expect_err("missing ReadThread must return 403");
        assert_eq!(err_403.status_code, 403);
        assert_eq!(err_403.code, "permission_denied");
    });

    server.handle.shutdown();
    client.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo207_resolve_context_proposal_auth_fact_credential_ignore_and_idempotency() {
    let dir = wo207_temp_dir("resolve-proposals");
    let server = spawn_peer_node(&dir, "server");
    let client = spawn_peer_node(&dir, "client");
    mutually_pair(&server, &client);

    let (proj_shared, sws_id) = open_shared_workspace(&server, &dir.join("ws-shared"), "sws-a");
    let tid = create_thread_with_long_session(&server, &proj_shared, "Approval Thread");

    let (fact_pid, _) = submit_context_proposal(
        &server,
        &tid,
        "req-fact-approve",
        json!({
            "kind": "fact",
            "topic_key": "build.jobs",
            "fact_kind": "task_constraint",
            "content": "CARGO_BUILD_JOBS=2",
            "suggested_scope": "thread",
            "request_id": "req-fact-approve",
        }),
    );
    let (cred_pid, _) = submit_context_proposal(
        &server,
        &tid,
        "req-cred-approve",
        json!({
            "kind": "credential_guide",
            "alias": "deploy_key",
            "purpose": "部署静态站点",
            "allowed_actions": ["rsync dist"],
            "usage_hint": "使用环境变量 DEPLOY_KEY",
            "request_id": "req-cred-approve",
        }),
    );
    let (ignore_pid, _) = submit_context_proposal(
        &server,
        &tid,
        "req-fact-ignore",
        json!({
            "kind": "fact",
            "topic_key": "tmp.note",
            "fact_kind": "progress_checkpoint",
            "content": "临时记录不需要保留",
            "suggested_scope": "thread",
            "request_id": "req-fact-ignore",
        }),
    );

    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".to_string()]);

    // 1. Read-only grant (lacks ResolveApproval) -> 403 permission_denied
    set_peer_grant(
        &server,
        &client.host_id,
        0,
        false,
        &[sws_id.as_str()],
        vec![HarnessKind::Codex],
        allowed_models.clone(),
        PeerCapabilities::read_only(),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let denied = rpc
            .resolve_context_proposal(&RemoteResolveContextProposalParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                proposal_id: fact_pid.clone(),
                decision: RemoteContextProposalDecision::Ignore,
            })
            .await
            .expect_err("resolve_context_proposal without ResolveApproval must return 403");
        assert_eq!(denied.status_code, 403);
        assert_eq!(denied.code, "permission_denied");
    });

    // 2. Grant full personal capabilities (includes ResolveApproval) -> approve fact with edited scope/content,
    //    approve credential guide, ignore proposal, and re-resolve idempotently.
    set_peer_grant(
        &server,
        &client.host_id,
        1,
        true,
        &[sws_id.as_str()],
        vec![HarnessKind::Codex],
        allowed_models,
        PeerCapabilities::all(),
    );

    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;

        // 2a. Approve Fact with edited scope (Thread -> Project) and edited content
        let fact_res = rpc
            .resolve_context_proposal(&RemoteResolveContextProposalParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                proposal_id: fact_pid.clone(),
                decision: RemoteContextProposalDecision::ApproveFact {
                    scope: FactScopeKind::Project,
                    topic_key: "build.jobs".to_string(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "始终设置 CARGO_BUILD_JOBS=2 串行编译".to_string(),
                },
            })
            .await
            .expect("approve fact with edited scope and content");
        assert!(fact_res.resolved);
        assert!(!fact_res.already_resolved);
        assert_eq!(fact_res.proposal_id, fact_pid);
        assert_eq!(fact_res.pending_proposals.len(), 2);

        // Verify persisted fact on host inspector has Project scope and edited content
        server
            .handle
            .try_send(UiCommand::LoadThreadContextInspector {
                thread_id: tid.clone(),
            })
            .unwrap();
        let snap = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadContextInspectorLoaded(s)
                if s.thread_id == tid
                    && s.active_facts
                        .iter()
                        .any(|f| f.topic_key.as_deref() == Some("build.jobs")) =>
            {
                Some(s)
            }
            _ => None,
        });
        let saved_fact = snap
            .active_facts
            .iter()
            .find(|f| f.topic_key.as_deref() == Some("build.jobs"))
            .expect("saved project fact");
        assert_eq!(saved_fact.scope_kind, FactScopeKind::Project);
        assert_eq!(saved_fact.content, "始终设置 CARGO_BUILD_JOBS=2 串行编译");
        assert_eq!(saved_fact.revision, 1);

        // 2b. Propose an updated Fact on the SAME topic_key & scope and approve it remotely ->
        //     host computes ExpectedContextTarget::Existing automatically and bumps revision to 2!
        let (fact_v2_pid, _) = submit_context_proposal(
            &server,
            &tid,
            "req-fact-v2",
            json!({
                "kind": "fact",
                "topic_key": "build.jobs",
                "fact_kind": "task_constraint",
                "content": "串行编译上限更新为 CARGO_BUILD_JOBS=2（含检查）",
                "suggested_scope": "project",
                "request_id": "req-fact-v2",
            }),
        );
        let fact_v2_res = rpc
            .resolve_context_proposal(&RemoteResolveContextProposalParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                proposal_id: fact_v2_pid.clone(),
                decision: RemoteContextProposalDecision::ApproveFact {
                    scope: FactScopeKind::Project,
                    topic_key: "build.jobs".to_string(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "串行编译上限更新为 CARGO_BUILD_JOBS=2（含检查）".to_string(),
                },
            })
            .await
            .expect("approve v2 fact superseding existing active fact");
        assert!(fact_v2_res.resolved);
        assert!(!fact_v2_res.already_resolved);

        // 2c. Approve CredentialGuide proposal with edited purpose/usage_hint
        let cred_res = rpc
            .resolve_context_proposal(&RemoteResolveContextProposalParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                proposal_id: cred_pid.clone(),
                decision: RemoteContextProposalDecision::ApproveCredentialGuide {
                    alias: "deploy_key".to_string(),
                    purpose: "生产站点静态资源发布".to_string(),
                    allowed_actions: vec!["rsync dist".to_string()],
                    usage_hint: "读取用户级环境变量 DEPLOY_KEY，禁止回显".to_string(),
                    require_approval: true,
                },
            })
            .await
            .expect("approve credential guide");
        assert!(cred_res.resolved);
        assert!(!cred_res.already_resolved);
        assert_eq!(cred_res.pending_proposals.len(), 1);

        // Verify persisted credential guide on host
        server
            .handle
            .try_send(UiCommand::LoadThreadContextInspector {
                thread_id: tid.clone(),
            })
            .unwrap();
        let snap2 = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadContextInspectorLoaded(s)
                if s.thread_id == tid
                    && s.credential_guides.iter().any(|g| g.alias == "deploy_key") =>
            {
                Some(s)
            }
            _ => None,
        });
        let saved_guide = snap2
            .credential_guides
            .iter()
            .find(|g| g.alias == "deploy_key")
            .expect("saved credential guide");
        assert_eq!(saved_guide.purpose, "生产站点静态资源发布");
        assert_eq!(saved_guide.usage_hint, "读取用户级环境变量 DEPLOY_KEY，禁止回显");
        assert!(saved_guide.require_approval);

        // 2d. Ignore remaining proposal
        let ignore_res = rpc
            .resolve_context_proposal(&RemoteResolveContextProposalParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                proposal_id: ignore_pid.clone(),
                decision: RemoteContextProposalDecision::Ignore,
            })
            .await
            .expect("ignore proposal");
        assert!(ignore_res.resolved);
        assert!(!ignore_res.already_resolved);
        assert!(ignore_res.pending_proposals.is_empty());

        // 2e. Re-resolving an already-resolved proposal returns idempotently without panicking
        let replay_res = rpc
            .resolve_context_proposal(&RemoteResolveContextProposalParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                proposal_id: fact_pid.clone(),
                decision: RemoteContextProposalDecision::Ignore,
            })
            .await
            .expect("re-resolving already approved proposal must succeed idempotently");
        assert!(!replay_res.resolved);
        assert!(replay_res.already_resolved);
        assert!(replay_res.pending_proposals.is_empty());

        // 2f. Non-existent proposal_id returns 404 not_found
        let missing = rpc
            .resolve_context_proposal(&RemoteResolveContextProposalParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                proposal_id: "cp-does-not-exist".to_string(),
                decision: RemoteContextProposalDecision::Ignore,
            })
            .await
            .expect_err("unknown proposal_id must return 404");
        assert_eq!(missing.status_code, 404);
    });

    server.handle.shutdown();
    client.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo207_live_stream_pushes_context_proposals_updated_only_to_opted_in_clients() {
    let dir = wo207_temp_dir("live-stream");
    let server = spawn_peer_node(&dir, "server");
    let client_legacy = spawn_peer_node(&dir, "legacy");
    let client_mobile = spawn_peer_node(&dir, "mobile");
    mutually_pair(&server, &client_legacy);
    mutually_pair(&server, &client_mobile);

    let (proj_shared, sws_id) = open_shared_workspace(&server, &dir.join("ws-shared"), "sws-a");
    let tid = create_thread_with_long_session(&server, &proj_shared, "Live Proposals Thread");

    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".to_string()]);
    for peer_id in [&client_legacy.host_id, &client_mobile.host_id] {
        set_peer_grant(
            &server,
            peer_id,
            0,
            true,
            &[sws_id.as_str()],
            vec![HarnessKind::Codex],
            allowed_models.clone(),
            PeerCapabilities::all(),
        );
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let rpc_legacy = connect_rpc_client(&client_legacy, &server).await;
        let rpc_mobile = connect_rpc_client(&client_mobile, &server).await;

        let sub_legacy = rpc_legacy
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                after_seq: None,
                tail_limit: Some(20),
                queue_capacity: None,
            })
            .await
            .expect("legacy subscribe");
        let sub_mobile = rpc_mobile
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                after_seq: None,
                tail_limit: Some(20),
                queue_capacity: None,
            })
            .await
            .expect("mobile subscribe");

        // Mobile client calls list_context_proposals (opts its connection into context_proposals_v1).
        let initial = rpc_mobile
            .list_context_proposals(&RemoteListContextProposalsParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
            })
            .await
            .expect("initial list_context_proposals");
        assert!(initial.pending_proposals.is_empty());

        // Host AI proposes a new fact -> mobile receives ContextProposalsUpdated in real time!
        let (pid, pseq) = submit_context_proposal(
            &server,
            &tid,
            "req-live-1",
            json!({
                "kind": "fact",
                "topic_key": "ui.theme",
                "fact_kind": "user_verbatim",
                "content": "不要在 UI 里使用 emoji",
                "suggested_scope": "project",
                "request_id": "req-live-1",
            }),
        );

        let mobile_push = tokio::time::timeout(Duration::from_secs(3), rpc_mobile.recv_push_event())
            .await
            .expect("timed out waiting for ContextProposalsUpdated on mobile")
            .expect("push event");
        match mobile_push {
            PeerPushEvent::ThreadViewUpdate {
                subscription_id,
                thread_id,
                update:
                    RemoteThreadViewUpdate::ContextProposalsUpdated {
                        thread_id: upd_tid,
                        pending_count,
                        pending_proposals,
                    },
                ..
            } => {
                assert_eq!(subscription_id, sub_mobile.subscription_id);
                assert_eq!(thread_id, tid);
                assert_eq!(upd_tid, tid);
                assert_eq!(pending_count, 1);
                assert_eq!(pending_proposals.len(), 1);
                assert_eq!(pending_proposals[0].proposal_id, pid);
            }
            other => panic!("expected ContextProposalsUpdated, got {other:?}"),
        }

        // Trigger a normal ThreadTitleUpdated event to prove legacy client NEVER saw
        // ContextProposalsUpdated ahead of it (strict backwards compatibility).
        server
            .handle
            .try_send(UiCommand::RenameThread {
                thread_id: tid.clone(),
                title: "Renamed Live Thread".to_string(),
            })
            .unwrap();

        let legacy_push = tokio::time::timeout(Duration::from_secs(3), rpc_legacy.recv_push_event())
            .await
            .expect("timed out waiting for ThreadTitleUpdated on legacy client")
            .expect("legacy push");
        assert!(
            matches!(
                legacy_push,
                PeerPushEvent::ThreadViewUpdate {
                    subscription_id,
                    update: RemoteThreadViewUpdate::ThreadTitleUpdated { ref title },
                    ..
                } if subscription_id == sub_legacy.subscription_id && title == "Renamed Live Thread"
            ),
            "legacy client must NOT receive ContextProposalsUpdated, got {legacy_push:?}"
        );

        // Drain ThreadTitleUpdated on mobile client too.
        let mobile_title = tokio::time::timeout(Duration::from_secs(3), rpc_mobile.recv_push_event())
            .await
            .expect("mobile title push")
            .expect("push");
        assert!(matches!(
            mobile_title,
            PeerPushEvent::ThreadViewUpdate {
                update: RemoteThreadViewUpdate::ThreadTitleUpdated { .. },
                ..
            }
        ));

        // Desktop resolves the proposal -> mobile receives ContextProposalsUpdated(pending_count = 0)
        server
            .handle
            .try_send(UiCommand::ResolveContextProposal {
                operation_id: "op-desktop-ignore".to_string(),
                thread_id: tid.clone(),
                proposal_id: pid,
                expected_proposal_seq: pseq,
                expected_target: ExpectedContextTarget::Missing,
                decision: ContextProposalDecision::Ignore,
            })
            .unwrap();

        let cleared_push = tokio::time::timeout(Duration::from_secs(3), rpc_mobile.recv_push_event())
            .await
            .expect("timed out waiting for cleared ContextProposalsUpdated")
            .expect("cleared push");
        assert!(matches!(
            cleared_push,
            PeerPushEvent::ThreadViewUpdate {
                update: RemoteThreadViewUpdate::ContextProposalsUpdated {
                    pending_count: 0,
                    ref pending_proposals,
                    ..
                },
                ..
            } if pending_proposals.is_empty()
        ));
    });

    server.handle.shutdown();
    client_legacy.handle.shutdown();
    client_mobile.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
