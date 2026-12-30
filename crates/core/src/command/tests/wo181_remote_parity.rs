use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusqlite::params;
use tokio::net::TcpListener;

use super::super::*;
use crate::control::{ControlCall, ControlClient, ControlRequest, ControlResponse, PeerRpcControlReply};
use crate::model::{HarnessKind, RemoteHostState, ThreadRunState, TranscriptItem, WorkbenchStore};
use crate::peer::{
    HostIdentity, ListRemoteThreadsParams, ListSharedWorkspacesResponse, LivePeerTrustStore,
    METHOD_ARCHIVE_THREAD, METHOD_FORK_THREAD, METHOD_LIST_SCHEDULED_TASKS,
    METHOD_LIST_SHARED_WORKSPACES, METHOD_LIST_THREADS, METHOD_RENAME_THREAD,
    METHOD_RUN_SCHEDULED_TASK, METHOD_SET_THREAD_PINNED, METHOD_TOGGLE_SCHEDULED_TASK,
    METHOD_UNARCHIVE_THREAD, PairedPeerRecord, PeerCapabilities, PeerGrantDraft, PeerMtlsAcceptor,
    PeerMtlsConnector, PeerRpcBackend, RemoteArchiveThreadParams,
    RemoteForkThreadParams, RemoteListScheduledTasksParams, RemoteRenameThreadParams,
    RemoteRunScheduledTaskParams, RemoteSetThreadPinnedParams, RemoteSharedWorkspaceInfo,
    RemoteThreadSummary, RemoteToggleScheduledTaskParams, RemoteUnarchiveThreadParams,
    ThreadIndexView, TrustedPeer, accept_and_serve_stream, connect_peer_with_fallback,
};
use crate::schedule::{ScheduleSpec, ScheduledTaskDraft};
use crate::store::schema::{CURRENT_SCHEMA_VERSION, apply_migration_026_in_tx};
use crate::store::{WorkbenchDb, unix_epoch_ms};

static WO181_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo181_temp_dir(tag: &str) -> PathBuf {
    let seq = WO181_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo181-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo181 temp dir");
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
    allow_all_workspaces: bool,
    ws_ids: &[&str],
    capabilities: PeerCapabilities,
) {
    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".into(), "gpt-6".into()]);
    allowed_models.insert(HarnessKind::Pi, vec!["gpt-5.4".into()]);
    allowed_models.insert(HarnessKind::Agy, vec!["gpt-5.4".into()]);
    host.handle
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: peer_id.to_string(),
            expected_version,
            draft: PeerGrantDraft {
                allow_all_workspaces,
                allowed_workspace_ids: ws_ids.iter().map(|s| (*s).to_string()).collect(),
                allowed_harnesses: vec![HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy],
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

fn open_workspace(host: &PeerNode, ws_dir: &Path) -> String {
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

fn set_shared_workspace_enabled(
    host: &PeerNode,
    project_id: &str,
    shared_ws_id: Option<&str>,
    enabled: bool,
) -> String {
    host.handle
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project_id.to_string(),
            shared_workspace_id: shared_ws_id.map(str::to_string),
            enabled,
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.project_id == project_id && workspace.enabled == enabled =>
        {
            Some(workspace.shared_workspace_id)
        }
        _ => None,
    })
}

fn create_thread(host: &PeerNode, workspace_id: &str, title: &str) -> String {
    host.handle
        .try_send(UiCommand::CreateThread {
            workspace_id: workspace_id.to_string(),
            title: title.to_string(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: Some("gpt-5.4".into()),
            thinking_level: None,
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } if thread.title == title => Some(thread.id),
        _ => None,
    })
}

fn direct_rpc_client(
    rt: &tokio::runtime::Runtime,
    client_node: &PeerNode,
    server_node: &PeerNode,
) -> crate::peer::PeerRpcClient {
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
    let target = crate::peer::PeerDialTarget {
        host_id: server_node.host_id.clone(),
        endpoints: vec![server_node.listen_addr.to_string()],
        relay_url: None,
        relay_auth_token: None,
        relay_tls: RelayTlsConfig::SystemRoots,
        disable_direct: false,
    };
    rt.block_on(async {
        connect_peer_with_fallback(&connector, &target)
            .await
            .expect("direct mTLS connect")
            .client
    })
}

#[test]
fn wo181_schema_v26_migration_backfills_projects_and_upgrades_only_unrestricted_full_grants() {
    let dir = wo181_temp_dir("schema-v26");
    let db_path = dir.join("upgrade.sqlite");
    let now = unix_epoch_ms();

    // Seed a database and rewind it to Schema v25 state to simulate pre-WO-181 upgrade.
    {
        let mut db = WorkbenchDb::open(&db_path).expect("open fresh db");
        let conn = db.conn_mut();
        conn.execute(
            "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms, worktree_policy)
             VALUES (?1, ?2, ?3, ?4, ?5, 'auto')",
            params!["ws-en-1", "Enabled 1", dir.join("w1").to_string_lossy().as_ref(), "E1", now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms, worktree_policy)
             VALUES (?1, ?2, ?3, ?4, ?5, 'auto')",
            params!["ws-en-2", "Enabled 2", dir.join("w2").to_string_lossy().as_ref(), "E2", now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms, worktree_policy)
             VALUES (?1, ?2, ?3, ?4, ?5, 'auto')",
            params!["ws-off-3", "Disabled 3", dir.join("w3").to_string_lossy().as_ref(), "D3", now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms, worktree_policy)
             VALUES (?1, ?2, ?3, ?4, ?5, 'auto')",
            params!["ws-missing-4", "Missing 4", dir.join("w4").to_string_lossy().as_ref(), "M4", now],
        )
        .unwrap();

        // Pre-migration shared_workspaces: w1 & w2 enabled, w3 explicitly disabled, w4 missing!
        conn.execute("DELETE FROM shared_workspaces", []).unwrap();
        conn.execute(
            "INSERT INTO shared_workspaces (shared_workspace_id, project_id, enabled, updated_at_ms)
             VALUES ('sws-en-1', 'ws-en-1', 1, ?1),
                    ('sws-en-2', 'ws-en-2', 1, ?1),
                    ('sws-off-3', 'ws-off-3', 0, ?1)",
            params![now],
        )
        .unwrap();

        // Paired peers & three legacy grants (`allow_all_workspaces = 0`, `version = 1`):
        for (peer_id, fp) in [
            (
                "peer-legacy-full",
                "1111111111111111111111111111111111111111111111111111111111111111",
            ),
            (
                "peer-subset-full",
                "2222222222222222222222222222222222222222222222222222222222222222",
            ),
            (
                "peer-readonly-all",
                "3333333333333333333333333333333333333333333333333333333333333333",
            ),
        ] {
            conn.execute(
                "INSERT INTO paired_peers (host_id, display_name, cert_sha256, endpoints_json, relay_url, paired_at_ms, revoked, updated_at_ms)
                 VALUES (?1, ?1, ?2, '[]', NULL, ?3, 0, ?3)",
                params![peer_id, fp, now],
            )
            .unwrap();
        }
        let all_caps = serde_json::to_string(&PeerCapabilities::all()).unwrap();
        let ro_caps = serde_json::to_string(&PeerCapabilities::read_only()).unwrap();
        conn.execute(
            "INSERT INTO peer_grants
                (peer_id, grant_id, bound_fp, version, source_invite_id, capabilities_json,
                 allowed_harnesses_json, allowed_models_json, allow_all_workspaces, expires_at_ms, revoked_at_ms, updated_at_ms)
             VALUES
                ('peer-legacy-full', 'gr-legacy-full', '1111111111111111111111111111111111111111111111111111111111111111', 1, NULL, ?1, '[\"Codex\"]', '{}', 0, NULL, NULL, ?3),
                ('peer-subset-full', 'gr-subset-full', '2222222222222222222222222222222222222222222222222222222222222222', 1, NULL, ?1, '[\"Codex\"]', '{}', 0, NULL, NULL, ?3),
                ('peer-readonly-all', 'gr-readonly-all', '3333333333333333333333333333333333333333333333333333333333333333', 1, NULL, ?2, '[\"Codex\"]', '{}', 0, NULL, NULL, ?3)",
            params![all_caps, ro_caps, now],
        )
        .unwrap();
        // Legacy unrestricted grant covers ALL pre-migration enabled shared workspaces (sws-en-1 + sws-en-2).
        conn.execute(
            "INSERT INTO peer_grant_workspaces (grant_id, shared_workspace_id, project_id, root_identity, root_version)
             VALUES
                ('gr-legacy-full', 'sws-en-1', 'ws-en-1', 'r1', 1),
                ('gr-legacy-full', 'sws-en-2', 'ws-en-2', 'r2', 1),
                ('gr-subset-full', 'sws-en-1', 'ws-en-1', 'r1', 1),
                ('gr-readonly-all', 'sws-en-1', 'ws-en-1', 'r1', 1),
                ('gr-readonly-all', 'sws-en-2', 'ws-en-2', 'r2', 1)",
            [],
        )
        .unwrap();

        conn.execute("DELETE FROM schema_migrations WHERE version >= 26", [])
            .unwrap();
    }

    // Re-open triggers Schema v25 -> v26 migration.
    let mut db = WorkbenchDb::open(&db_path).expect("reopen triggering v26 migration");
    assert_eq!(db.schema_version(), CURRENT_SCHEMA_VERSION);
    assert_eq!(CURRENT_SCHEMA_VERSION, 26);

    let shared = db.list_shared_workspaces(false).unwrap();
    let sw_off = shared
        .iter()
        .find(|w| w.project_id == "ws-off-3")
        .expect("explicit disabled workspace row preserved");
    assert!(!sw_off.enabled, "explicit enabled=0 must never be overwritten");

    let sw_backfilled = shared
        .iter()
        .find(|w| w.project_id == "ws-missing-4")
        .expect("unregistered existing project must be auto-backfilled into shared_workspaces");
    assert!(sw_backfilled.enabled, "backfilled project must default to enabled=1");

    // Verify grant upgrade selectivity:
    let g_legacy = db.get_peer_grant("peer-legacy-full").unwrap().unwrap();
    assert!(
        g_legacy.allow_all_workspaces,
        "pre-v0.1.17 full-coverage full-capability grant must upgrade to allow_all_workspaces=1"
    );
    assert_eq!(g_legacy.version, 2);
    assert!(g_legacy.allows_workspace(&sw_backfilled.shared_workspace_id));

    let g_subset = db.get_peer_grant("peer-subset-full").unwrap().unwrap();
    assert!(
        !g_subset.allow_all_workspaces,
        "restricted subset whitelist must NOT be falsely upgraded"
    );
    assert_eq!(g_subset.version, 1);

    let g_readonly = db.get_peer_grant("peer-readonly-all").unwrap().unwrap();
    assert!(
        !g_readonly.allow_all_workspaces,
        "read-only grant must NOT be falsely upgraded to allow_all_workspaces"
    );
    assert_eq!(g_readonly.version, 1);

    // Re-running migration 026 inside a transaction must be strictly idempotent.
    let backfilled_id_before = sw_backfilled.shared_workspace_id.clone();
    {
        let tx = db.conn_mut().transaction().unwrap();
        apply_migration_026_in_tx(&tx, now + 5_000).unwrap();
        tx.commit().unwrap();
    }
    let shared_after = db.list_shared_workspaces(false).unwrap();
    assert_eq!(
        shared_after
            .iter()
            .find(|w| w.project_id == "ws-missing-4")
            .unwrap()
            .shared_workspace_id,
        backfilled_id_before
    );
    assert!(!shared_after.iter().find(|w| w.project_id == "ws-off-3").unwrap().enabled);
    assert_eq!(db.get_peer_grant("peer-legacy-full").unwrap().unwrap().version, 2);
    assert!(!db.get_peer_grant("peer-subset-full").unwrap().unwrap().allow_all_workspaces);
    assert!(!db.get_peer_grant("peer-readonly-all").unwrap().unwrap().allow_all_workspaces);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo181_host_new_workspace_and_thread_push_auto_discovered_by_remote_client() {
    let dir = wo181_temp_dir("live-ws-push");
    let server = spawn_peer_node(&dir, "server");
    let client_open = spawn_peer_node(&dir, "client-open");
    let client_restricted = spawn_peer_node(&dir, "client-restricted");

    mutually_pair(&server, &client_open, "Server", "Client-Open");
    mutually_pair(&server, &client_restricted, "Server", "Client-Restricted");

    // Initial workspace W1 + thread T1 on server.
    let w1_id = open_workspace(&server, &dir.join("ws-initial"));
    let sws1_id = set_shared_workspace_enabled(&server, &w1_id, Some("sws-initial"), true);
    let t1_id = create_thread(&server, &w1_id, "Initial Thread W1");

    // `client_open` has allow_all_workspaces=true; `client_restricted` is pinned strictly to W1.
    set_peer_grant(
        &server,
        &client_open.host_id,
        0,
        true,
        &[],
        PeerCapabilities::all(),
    );
    set_peer_grant(
        &server,
        &client_restricted.host_id,
        0,
        false,
        &[sws1_id.as_str()],
        PeerCapabilities::all(),
    );

    // Initial remote head load automatically starts the per-host `subscribe_thread_index` watcher.
    client_open
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: server.host_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let initial_page = recv_matching(&client_open.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p) if p.host_id == server.host_id => Some(p),
        _ => None,
    });
    assert_eq!(initial_page.threads.len(), 1);
    assert_eq!(initial_page.threads[0].thread_id, t1_id);
    assert_eq!(
        initial_page.shared_workspaces.as_ref().map(|v| v.len()),
        Some(1)
    );

    let mut store = WorkbenchStore::empty_state();
    store.apply_remote_host_threads_loaded(initial_page);

    client_restricted
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: server.host_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let restricted_initial =
        recv_matching(&client_restricted.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteHostThreadsLoaded(p) if p.host_id == server.host_id => Some(p),
            _ => None,
        });
    assert_eq!(restricted_initial.threads.len(), 1);

    // Wait briefly for the live `subscribe_thread_index` streams to settle before mutating host.
    std::thread::sleep(Duration::from_millis(200));

    // Host opens a brand-new workspace W2 (auto-shared enabled=1) and creates thread T2 — NO client reconnect!
    let w2_id = open_workspace(&server, &dir.join("ws-brand-new"));
    let t2_id = create_thread(&server, &w2_id, "Brand New Workspace Thread W2");

    // `client_open` MUST automatically receive a pushed refresh containing BOTH W2 in `list_shared_workspaces`
    // and T2 in `list_threads` without calling `LoadRemoteHostThreads` again!
    let pushed_page = recv_matching(&client_open.handle, Duration::from_secs(8), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p)
            if p.host_id == server.host_id
                && p.threads.iter().any(|t| t.thread_id == t2_id)
                && p.shared_workspaces
                    .as_ref()
                    .is_some_and(|ws| ws.len() >= 2 && ws.iter().any(|w| w.name == "ws-brand-new")) =>
        {
            Some(p)
        }
        _ => None,
    });
    store.apply_remote_host_threads_loaded(pushed_page);
    let cached_host: &RemoteHostState = store
        .remote_host_states
        .get(&server.host_id)
        .expect("cached remote host state");
    assert!(
        cached_host
            .shared_workspaces
            .iter()
            .any(|w| w.name == "ws-brand-new")
    );
    assert!(cached_host.threads.iter().any(|t| t.thread_id == t2_id));

    // Disabling W2 sharing on host must also push an immediate refresh hiding W2 & T2 from `client_open`.
    let _ = set_shared_workspace_enabled(&server, &w2_id, None, false);
    let hidden_page = recv_matching(&client_open.handle, Duration::from_secs(8), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p)
            if p.host_id == server.host_id
                && !p.threads.iter().any(|t| t.thread_id == t2_id)
                && p.shared_workspaces
                    .as_ref()
                    .is_some_and(|ws| ws.iter().all(|w| w.name != "ws-brand-new")) =>
        {
            Some(p)
        }
        _ => None,
    });
    assert_eq!(hidden_page.threads.len(), 1);
    assert_eq!(hidden_page.threads[0].thread_id, t1_id);

    // `client_restricted` must NEVER see W2 or T2 even when re-enabling W2 and reloading explicitly.
    let _ = set_shared_workspace_enabled(&server, &w2_id, None, true);
    client_restricted
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: server.host_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let restricted_after =
        recv_matching(&client_restricted.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteHostThreadsLoaded(p) if p.host_id == server.host_id => Some(p),
            _ => None,
        });
    assert_eq!(restricted_after.threads.len(), 1);
    assert_eq!(restricted_after.threads[0].thread_id, t1_id);
    assert_eq!(
        restricted_after.shared_workspaces.as_ref().map(|v| v.len()),
        Some(1)
    );

    client_open.handle.shutdown();
    client_restricted.handle.shutdown();
    server.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo181_remote_thread_parity_ops_and_auth_denials() {
    // 0. Backward-compatible deserialization of RemoteThreadSummary from an older host lacking new fields.
    let legacy_json = serde_json::json!({
        "host_id": "wb-old",
        "shared_workspace_id": "sws-old",
        "thread_id": "thr-old",
        "title": "Legacy Thread",
        "harness": HarnessKind::Codex,
        "state": ThreadRunState::Idle,
        "updated_label": "刚刚",
        "updated_at_ms": 1234,
        "total_transcript_items": 0
    });
    let parsed_legacy: RemoteThreadSummary =
        serde_json::from_value(legacy_json).expect("legacy RemoteThreadSummary must deserialize");
    assert!(!parsed_legacy.is_pinned);
    assert!(parsed_legacy.scheduled_task_id.is_none());
    assert!(parsed_legacy.scheduled_task_name.is_none());
    assert!(parsed_legacy.archived_at_ms.is_none());

    let dir = wo181_temp_dir("thread-ops");
    let server = spawn_peer_node(&dir, "server");
    let client_full = spawn_peer_node(&dir, "client-full");
    let client_ro = spawn_peer_node(&dir, "client-ro");
    let client_no_create = spawn_peer_node(&dir, "client-no-create");

    mutually_pair(&server, &client_full, "Server", "Client-Full");
    mutually_pair(&server, &client_ro, "Server", "Client-RO");
    mutually_pair(&server, &client_no_create, "Server", "Client-NoCreate");

    let w1_id = open_workspace(&server, &dir.join("ws-allowed"));
    let sws1_id = set_shared_workspace_enabled(&server, &w1_id, Some("sws-ops-w1"), true);
    let w2_id = open_workspace(&server, &dir.join("ws-secret"));
    let _sws2_id = set_shared_workspace_enabled(&server, &w2_id, Some("sws-ops-w2"), true);

    set_peer_grant(
        &server,
        &client_full.host_id,
        0,
        false,
        &[sws1_id.as_str()],
        PeerCapabilities::all(),
    );
    set_peer_grant(
        &server,
        &client_ro.host_id,
        0,
        false,
        &[sws1_id.as_str()],
        PeerCapabilities::read_only(),
    );
    let mut no_create_caps = PeerCapabilities::all();
    no_create_caps.allow_create_thread = false;
    set_peer_grant(
        &server,
        &client_no_create.host_id,
        0,
        false,
        &[sws1_id.as_str()],
        no_create_caps,
    );

    // Seed parent thread + child thread in W1, and a secret thread in W2.
    let parent_tid = create_thread(&server, &w1_id, "Original Remote Title");
    server
        .handle
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: parent_tid.clone(),
            item: Box::new(TranscriptItem::user("u-1", "请检查远端接口", "刚刚")),
        })
        .unwrap();
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::TranscriptItemAppended { thread_id, .. } if thread_id == parent_tid => Some(()),
        _ => None,
    });
    server
        .handle
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: parent_tid.clone(),
            item: Box::new(TranscriptItem::assistant("a-1", "已完成检查", "刚刚", false)),
        })
        .unwrap();
    let second_seq = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::TranscriptItemAppended { thread_id, item } if thread_id == parent_tid => {
            Some(item.item_seq)
        }
        _ => None,
    });

    // Insert a child thread under parent_tid directly in server DB so cascade archive/unarchive is tested.
    let child_tid = {
        let mut db = WorkbenchDb::open(&server.db_path).unwrap();
        let child = db
            .create_thread(
                &w1_id,
                "Child Sub-Thread",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                None,
                unix_epoch_ms(),
            )
            .unwrap();
        db.conn_mut()
            .execute(
                "UPDATE threads SET parent_thread_id = ?1 WHERE id = ?2",
                params![parent_tid, child.id],
            )
            .unwrap();
        child.id
    };
    let secret_tid = create_thread(&server, &w2_id, "Secret Workspace Thread");

    // Pre-populate store with remote threads.
    let mut store = WorkbenchStore::empty_state();
    client_full
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: server.host_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let initial = recv_matching(&client_full.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p) if p.host_id == server.host_id => Some(p),
        _ => None,
    });
    store.apply_remote_host_threads_loaded(initial);

    // 1. RemoteRenameThread
    client_full
        .handle
        .try_send(UiCommand::RemoteRenameThread {
            host_id: server.host_id.clone(),
            shared_workspace_id: Some(sws1_id.clone()),
            thread_id: parent_tid.clone(),
            title: "Renamed Remote Title".into(),
        })
        .unwrap();
    let renamed_title = recv_matching(&client_full.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadRenamed {
            host_id,
            thread_id,
            title,
            ..
        } if host_id == server.host_id && thread_id == parent_tid => Some(title),
        _ => None,
    });
    assert_eq!(renamed_title, "Renamed Remote Title");
    store.apply_remote_thread_renamed(&server.host_id, &parent_tid, &renamed_title);
    assert_eq!(
        store.remote_host_states[&server.host_id]
            .threads
            .iter()
            .find(|t| t.thread_id == parent_tid)
            .unwrap()
            .title,
        "Renamed Remote Title"
    );

    // 2. RemoteSetThreadPinned (pin -> verify SQLite app_preferences + list_threads + list_thread_index -> unpin)
    client_full
        .handle
        .try_send(UiCommand::RemoteSetThreadPinned {
            host_id: server.host_id.clone(),
            shared_workspace_id: Some(sws1_id.clone()),
            thread_id: parent_tid.clone(),
            pinned: true,
        })
        .unwrap();
    let is_pinned = recv_matching(&client_full.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadPinnedUpdated {
            host_id,
            thread_id,
            is_pinned,
            ..
        } if host_id == server.host_id && thread_id == parent_tid => Some(is_pinned),
        _ => None,
    });
    assert!(is_pinned);
    store.apply_remote_thread_pinned_updated(&server.host_id, &parent_tid, true);
    assert!(
        store.remote_host_states[&server.host_id]
            .threads
            .iter()
            .find(|t| t.thread_id == parent_tid)
            .unwrap()
            .is_pinned
    );
    {
        let db = WorkbenchDb::open(&server.db_path).unwrap();
        assert!(db.is_thread_pinned(&parent_tid).unwrap());
    }

    let rt = tokio::runtime::Runtime::new().unwrap();
    let rpc_full = direct_rpc_client(&rt, &client_full, &server);
    let listed_pinned = rt
        .block_on(rpc_full.list_threads(&ListRemoteThreadsParams {
            shared_workspace_id: Some(sws1_id.clone()),
            search: None,
            cursor: None,
            limit: Some(20),
            top_level_only: None,
        }))
        .unwrap();
    assert!(
        listed_pinned
            .threads
            .iter()
            .find(|t| t.thread_id == parent_tid)
            .unwrap()
            .is_pinned
    );
    let idx_pinned = rt
        .block_on(rpc_full.list_thread_index(&crate::peer::ListThreadIndexParams {
            view: ThreadIndexView::All,
            shared_workspace_id: Some(sws1_id.clone()),
            parent_thread_id: None,
            search: None,
            origin_group: None,
            status: None,
            harness: None,
            cursor: None,
            limit: Some(20),
            pending_cursor: None,
        }))
        .unwrap();
    assert!(
        idx_pinned
            .rows
            .iter()
            .find(|r| r.summary.thread_id == parent_tid)
            .unwrap()
            .summary
            .is_pinned
    );

    client_full
        .handle
        .try_send(UiCommand::RemoteSetThreadPinned {
            host_id: server.host_id.clone(),
            shared_workspace_id: Some(sws1_id.clone()),
            thread_id: parent_tid.clone(),
            pinned: false,
        })
        .unwrap();
    let is_pinned_after =
        recv_matching(&client_full.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteThreadPinnedUpdated {
                host_id,
                thread_id,
                is_pinned,
                ..
            } if host_id == server.host_id && thread_id == parent_tid => Some(is_pinned),
            _ => None,
        });
    assert!(!is_pinned_after);
    {
        let db = WorkbenchDb::open(&server.db_path).unwrap();
        assert!(!db.is_thread_pinned(&parent_tid).unwrap());
    }

    // 3. RemoteForkThread
    client_full
        .handle
        .try_send(UiCommand::RemoteForkThread {
            host_id: server.host_id.clone(),
            shared_workspace_id: Some(sws1_id.clone()),
            source_thread_id: parent_tid.clone(),
            fork_from_item_seq: Some(second_seq),
            fork_from_item_id: None,
        })
        .unwrap();
    let forked_thread = recv_matching(&client_full.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadForked {
            host_id,
            shared_workspace_id,
            thread,
            ..
        } if host_id == server.host_id && shared_workspace_id == sws1_id => Some(thread),
        _ => None,
    });
    assert_ne!(forked_thread.thread_id, parent_tid);
    store.apply_remote_thread_forked(&server.host_id, forked_thread.clone());
    assert!(
        store.remote_host_states[&server.host_id]
            .threads
            .iter()
            .any(|t| t.thread_id == forked_thread.thread_id)
    );

    // 4. RemoteArchiveThread (cascades to child_tid just like local archive)
    client_full
        .handle
        .try_send(UiCommand::RemoteArchiveThread {
            host_id: server.host_id.clone(),
            shared_workspace_id: Some(sws1_id.clone()),
            thread_id: parent_tid.clone(),
        })
        .unwrap();
    let (archived_ids, archived_at_ms) =
        recv_matching(&client_full.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteThreadArchived {
                host_id,
                root_thread_id,
                archived_thread_ids,
                archived_at_ms,
                ..
            } if host_id == server.host_id && root_thread_id == parent_tid => {
                Some((archived_thread_ids, archived_at_ms))
            }
            _ => None,
        });
    assert!(archived_at_ms > 0);
    assert!(archived_ids.contains(&parent_tid));
    assert!(archived_ids.contains(&child_tid));
    store.apply_remote_thread_archived(&server.host_id, &archived_ids);
    assert!(
        store.remote_host_states[&server.host_id]
            .threads
            .iter()
            .all(|t| t.thread_id != parent_tid && t.thread_id != child_tid)
    );

    // 5. RemoteUnarchiveThread (cascades restore of parent + child)
    client_full
        .handle
        .try_send(UiCommand::RemoteUnarchiveThread {
            host_id: server.host_id.clone(),
            shared_workspace_id: Some(sws1_id.clone()),
            thread_id: parent_tid.clone(),
            include_descendants: true,
        })
        .unwrap();
    let restored = recv_matching(&client_full.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadUnarchived {
            host_id,
            root_thread_id,
            restored_threads,
            ..
        } if host_id == server.host_id && root_thread_id == parent_tid => Some(restored_threads),
        _ => None,
    });
    assert!(restored.iter().any(|t| t.thread_id == parent_tid && t.archived_at_ms.is_none()));
    assert!(restored.iter().any(|t| t.thread_id == child_tid && t.archived_at_ms.is_none()));
    store.apply_remote_thread_unarchived(&server.host_id, restored);
    assert!(
        store.remote_host_states[&server.host_id]
            .threads
            .iter()
            .any(|t| t.thread_id == parent_tid)
    );

    // 6. Auth denials:
    // 6a) Read-only client gets 403 permission_denied on ALL 5 write RPCs.
    let rpc_ro = direct_rpc_client(&rt, &client_ro, &server);
    let err_rename = rt
        .block_on(rpc_ro.rename_thread(&RemoteRenameThreadParams {
            shared_workspace_id: Some(sws1_id.clone()),
            thread_id: parent_tid.clone(),
            title: "Should Fail".into(),
        }))
        .unwrap_err();
    assert_eq!(err_rename.status_code, 403);
    assert_eq!(err_rename.code, "permission_denied");

    let err_archive = rt
        .block_on(rpc_ro.archive_thread(&RemoteArchiveThreadParams {
            shared_workspace_id: Some(sws1_id.clone()),
            thread_id: parent_tid.clone(),
        }))
        .unwrap_err();
    assert_eq!(err_archive.status_code, 403);

    let err_unarchive = rt
        .block_on(rpc_ro.unarchive_thread(&RemoteUnarchiveThreadParams {
            shared_workspace_id: Some(sws1_id.clone()),
            thread_id: parent_tid.clone(),
            include_descendants: true,
        }))
        .unwrap_err();
    assert_eq!(err_unarchive.status_code, 403);

    let err_pin = rt
        .block_on(rpc_ro.set_thread_pinned(&RemoteSetThreadPinnedParams {
            shared_workspace_id: Some(sws1_id.clone()),
            thread_id: parent_tid.clone(),
            pinned: true,
        }))
        .unwrap_err();
    assert_eq!(err_pin.status_code, 403);

    let err_fork = rt
        .block_on(rpc_ro.fork_thread(&RemoteForkThreadParams {
            shared_workspace_id: Some(sws1_id.clone()),
            source_thread_id: parent_tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: None,
        }))
        .unwrap_err();
    assert_eq!(err_fork.status_code, 403);

    // 6b) Client with send=true but create_thread=false gets 403 specifically on fork_thread.
    let rpc_no_create = direct_rpc_client(&rt, &client_no_create, &server);
    let err_fork_cap = rt
        .block_on(rpc_no_create.fork_thread(&RemoteForkThreadParams {
            shared_workspace_id: Some(sws1_id.clone()),
            source_thread_id: parent_tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: None,
        }))
        .unwrap_err();
    assert_eq!(err_fork_cap.status_code, 403);

    // 6c) Cross-workspace secret thread gets 404 not_found (zero existence oracle).
    assert_eq!(
        rt.block_on(rpc_full.rename_thread(&RemoteRenameThreadParams {
            shared_workspace_id: None,
            thread_id: secret_tid.clone(),
            title: "Steal".into(),
        }))
        .unwrap_err()
        .status_code,
        404
    );
    assert_eq!(
        rt.block_on(rpc_full.archive_thread(&RemoteArchiveThreadParams {
            shared_workspace_id: None,
            thread_id: secret_tid.clone(),
        }))
        .unwrap_err()
        .status_code,
        404
    );
    assert_eq!(
        rt.block_on(rpc_full.set_thread_pinned(&RemoteSetThreadPinnedParams {
            shared_workspace_id: None,
            thread_id: secret_tid.clone(),
            pinned: true,
        }))
        .unwrap_err()
        .status_code,
        404
    );
    assert_eq!(
        rt.block_on(rpc_full.fork_thread(&RemoteForkThreadParams {
            shared_workspace_id: None,
            source_thread_id: secret_tid,
            fork_from_item_seq: None,
            fork_from_item_id: None,
        }))
        .unwrap_err()
        .status_code,
        404
    );

    // 6d) Disabling shared_workspaces.enabled=0 immediately blocks further remote thread mutations (404).
    let _ = set_shared_workspace_enabled(&server, &w1_id, Some(&sws1_id), false);
    assert_eq!(
        rt.block_on(rpc_full.rename_thread(&RemoteRenameThreadParams {
            shared_workspace_id: Some(sws1_id),
            thread_id: parent_tid,
            title: "After Disable".into(),
        }))
        .unwrap_err()
        .status_code,
        404
    );

    client_full.handle.shutdown();
    client_ro.handle.shutdown();
    client_no_create.handle.shutdown();
    server.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo181_remote_scheduled_tasks_workspace_filtering_run_toggle_and_cache() {
    let dir = wo181_temp_dir("sched-rpc");
    let server = spawn_peer_node(&dir, "server");
    let client_w1 = spawn_peer_node(&dir, "client-w1");
    let client_ro = spawn_peer_node(&dir, "client-ro");

    mutually_pair(&server, &client_w1, "Server", "Client-W1");
    mutually_pair(&server, &client_ro, "Server", "Client-RO");

    let w1_id = open_workspace(&server, &dir.join("ws-sched-1"));
    let sws1_id = set_shared_workspace_enabled(&server, &w1_id, Some("sws-sched-1"), true);
    let w2_id = open_workspace(&server, &dir.join("ws-sched-2"));
    let sws2_id = set_shared_workspace_enabled(&server, &w2_id, Some("sws-sched-2"), true);

    set_peer_grant(
        &server,
        &client_w1.host_id,
        0,
        false,
        &[sws1_id.as_str()],
        PeerCapabilities::all(),
    );
    set_peer_grant(
        &server,
        &client_ro.host_id,
        0,
        false,
        &[sws1_id.as_str()],
        PeerCapabilities::read_only(),
    );

    // Create scheduled task in authorized W1 and unauthorized W2.
    server
        .handle
        .try_send(UiCommand::UpsertScheduledTask {
            draft: ScheduledTaskDraft {
                id: Some("task-w1".into()),
                workspace_id: w1_id.clone(),
                name: "每日代码巡检".into(),
                prompt: "检查今日提交".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: None,
                permission_mode: None,
                fallback_models: Vec::new(),
                fallback_triggers: Vec::new(),
                spec: ScheduleSpec::Interval { every_minutes: 60 },
                enabled: true,
            },
        })
        .unwrap();
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ScheduledTasksUpdated { tasks } if tasks.iter().any(|t| t.id == "task-w1") => {
            Some(())
        }
        _ => None,
    });

    server
        .handle
        .try_send(UiCommand::UpsertScheduledTask {
            draft: ScheduledTaskDraft {
                id: Some("task-w2".into()),
                workspace_id: w2_id.clone(),
                name: "私密工作区巡检".into(),
                prompt: "不可越权访问".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: None,
                permission_mode: None,
                fallback_models: Vec::new(),
                fallback_triggers: Vec::new(),
                spec: ScheduleSpec::Interval { every_minutes: 60 },
                enabled: true,
            },
        })
        .unwrap();
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ScheduledTasksUpdated { tasks } if tasks.iter().any(|t| t.id == "task-w2") => {
            Some(())
        }
        _ => None,
    });

    // 1. LoadRemoteScheduledTasks filters strictly to W1 and caches in RemoteHostState.
    client_w1
        .handle
        .try_send(UiCommand::LoadRemoteScheduledTasks {
            host_id: server.host_id.clone(),
            shared_workspace_id: None,
        })
        .unwrap();
    let (tasks, supported) =
        recv_matching(&client_w1.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteScheduledTasksLoaded {
                host_id,
                tasks,
                supported,
            } if host_id == server.host_id => Some((tasks, supported)),
            _ => None,
        });
    assert!(supported);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task_id, "task-w1");
    assert_eq!(tasks[0].shared_workspace_id, sws1_id);
    assert!(tasks[0].enabled);

    let mut store = WorkbenchStore::empty_state();
    store.apply_remote_scheduled_tasks_loaded(&server.host_id, tasks);
    assert_eq!(store.remote_host_states[&server.host_id].scheduled_tasks.len(), 1);

    // 2. RemoteToggleScheduledTask disables & re-enables task-w1.
    client_w1
        .handle
        .try_send(UiCommand::RemoteToggleScheduledTask {
            host_id: server.host_id.clone(),
            shared_workspace_id: Some(sws1_id.clone()),
            task_id: "task-w1".into(),
            enabled: false,
        })
        .unwrap();
    let toggled_off = recv_matching(&client_w1.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteScheduledTaskToggled { host_id, task }
            if host_id == server.host_id && task.task_id == "task-w1" =>
        {
            Some(task)
        }
        _ => None,
    });
    assert!(!toggled_off.enabled);
    store.apply_remote_scheduled_task_updated(&server.host_id, toggled_off);
    assert!(!store.remote_host_states[&server.host_id].scheduled_tasks[0].enabled);

    client_w1
        .handle
        .try_send(UiCommand::RemoteToggleScheduledTask {
            host_id: server.host_id.clone(),
            shared_workspace_id: Some(sws1_id.clone()),
            task_id: "task-w1".into(),
            enabled: true,
        })
        .unwrap();
    let toggled_on = recv_matching(&client_w1.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteScheduledTaskToggled { host_id, task }
            if host_id == server.host_id && task.task_id == "task-w1" =>
        {
            Some(task)
        }
        _ => None,
    });
    assert!(toggled_on.enabled);

    // 3. RemoteRunScheduledTask triggers task-w1 and populates scheduled_task_id/name on the run thread.
    client_w1
        .handle
        .try_send(UiCommand::RemoteRunScheduledTask {
            host_id: server.host_id.clone(),
            shared_workspace_id: Some(sws1_id.clone()),
            task_id: "task-w1".into(),
        })
        .unwrap();
    let (triggered_task, run_thread_id) =
        recv_matching(&client_w1.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteScheduledTaskTriggered {
                host_id,
                task,
                thread_id,
                ..
            } if host_id == server.host_id && task.task_id == "task-w1" => Some((task, thread_id)),
            _ => None,
        });
    let run_tid = run_thread_id.expect("triggered scheduled task should produce a run thread_id");
    assert_eq!(triggered_task.last_thread_id.as_deref(), Some(run_tid.as_str()));
    assert!(triggered_task.last_run_status.is_some());
    store.apply_remote_scheduled_task_updated(&server.host_id, triggered_task);

    // Verify `list_threads` and `list_thread_index` populate `scheduled_task_id` & `scheduled_task_name`.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let rpc_w1 = direct_rpc_client(&rt, &client_w1, &server);
    let threads_resp = rt
        .block_on(rpc_w1.list_threads(&ListRemoteThreadsParams {
            shared_workspace_id: Some(sws1_id.clone()),
            search: None,
            cursor: None,
            limit: Some(20),
            top_level_only: None,
        }))
        .unwrap();
    let run_summary = threads_resp
        .threads
        .iter()
        .find(|t| t.thread_id == run_tid)
        .expect("scheduled run thread must appear in list_threads");
    assert_eq!(run_summary.scheduled_task_id.as_deref(), Some("task-w1"));
    assert_eq!(run_summary.scheduled_task_name.as_deref(), Some("每日代码巡检"));

    let idx_resp = rt
        .block_on(rpc_w1.list_thread_index(&crate::peer::ListThreadIndexParams {
            view: ThreadIndexView::All,
            shared_workspace_id: Some(sws1_id.clone()),
            parent_thread_id: None,
            search: None,
            origin_group: None,
            status: None,
            harness: None,
            cursor: None,
            limit: Some(20),
            pending_cursor: None,
        }))
        .unwrap();
    let idx_row = idx_resp
        .rows
        .iter()
        .find(|r| r.summary.thread_id == run_tid)
        .expect("scheduled run thread must appear in list_thread_index");
    assert_eq!(idx_row.summary.scheduled_task_id.as_deref(), Some("task-w1"));
    assert_eq!(
        idx_row.summary.scheduled_task_name.as_deref(),
        Some("每日代码巡检")
    );

    // 4. Auth denials on scheduled task RPCs:
    // 4a) Cross-workspace task_w2 returns 404 on list filter, run, and toggle.
    assert_eq!(
        rt.block_on(rpc_w1.list_scheduled_tasks(&RemoteListScheduledTasksParams {
            shared_workspace_id: Some(sws2_id),
        }))
        .unwrap_err()
        .status_code,
        404
    );
    assert_eq!(
        rt.block_on(rpc_w1.run_scheduled_task(&RemoteRunScheduledTaskParams {
            shared_workspace_id: None,
            task_id: "task-w2".into(),
        }))
        .unwrap_err()
        .status_code,
        404
    );
    assert_eq!(
        rt.block_on(rpc_w1.toggle_scheduled_task(&RemoteToggleScheduledTaskParams {
            shared_workspace_id: None,
            task_id: "task-w2".into(),
            enabled: false,
        }))
        .unwrap_err()
        .status_code,
        404
    );

    // 4b) Read-only client can list W1 tasks, but gets 403 on run and toggle.
    let rpc_ro = direct_rpc_client(&rt, &client_ro, &server);
    let ro_list = rt
        .block_on(rpc_ro.list_scheduled_tasks(&RemoteListScheduledTasksParams {
            shared_workspace_id: None,
        }))
        .unwrap();
    assert_eq!(ro_list.tasks.len(), 1);
    assert_eq!(
        rt.block_on(rpc_ro.run_scheduled_task(&RemoteRunScheduledTaskParams {
            shared_workspace_id: Some(sws1_id.clone()),
            task_id: "task-w1".into(),
        }))
        .unwrap_err()
        .status_code,
        403
    );
    assert_eq!(
        rt.block_on(rpc_ro.toggle_scheduled_task(&RemoteToggleScheduledTaskParams {
            shared_workspace_id: Some(sws1_id.clone()),
            task_id: "task-w1".into(),
            enabled: false,
        }))
        .unwrap_err()
        .status_code,
        403
    );

    // 4c) Disabling W1 hides task-w1 from list and rejects run/toggle with 404.
    let _ = set_shared_workspace_enabled(&server, &w1_id, Some(&sws1_id), false);
    let after_disable = rt
        .block_on(rpc_w1.list_scheduled_tasks(&RemoteListScheduledTasksParams {
            shared_workspace_id: None,
        }))
        .unwrap();
    assert!(after_disable.tasks.is_empty());
    assert_eq!(
        rt.block_on(rpc_w1.toggle_scheduled_task(&RemoteToggleScheduledTaskParams {
            shared_workspace_id: Some(sws1_id),
            task_id: "task-w1".into(),
            enabled: false,
        }))
        .unwrap_err()
        .status_code,
        404
    );

    client_w1.handle.shutdown();
    client_ro.handle.shutdown();
    server.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

fn spawn_legacy_peer_backend(host_id: String) -> (Arc<PeerRpcBackend>, std::thread::JoinHandle<()>) {
    let (ctrl_tx, ctrl_rx) = flume::bounded::<ControlCall>(64);
    let host_for_worker = host_id.clone();
    let worker = std::thread::spawn(move || {
        while let Ok(env) = ctrl_rx.recv() {
            let resp = match env.request {
                ControlRequest::HasActivePeerInvite => Ok(ControlResponse::HasActivePeerInvite(false)),
                ControlRequest::PeerRpcCall { method, .. } => {
                    let reply = match method.as_str() {
                        METHOD_LIST_SHARED_WORKSPACES => PeerRpcControlReply::ok(
                            serde_json::to_value(ListSharedWorkspacesResponse {
                                host_id: host_for_worker.clone(),
                                workspaces: vec![RemoteSharedWorkspaceInfo {
                                    shared_workspace_id: "sws-legacy".into(),
                                    name: "Legacy WS".into(),
                                }],
                            })
                            .unwrap(),
                        ),
                        METHOD_LIST_THREADS => PeerRpcControlReply::ok(serde_json::json!({
                            "host_id": host_for_worker,
                            "threads": [
                                {
                                    "host_id": host_for_worker,
                                    "shared_workspace_id": "sws-legacy",
                                    "thread_id": "thr-legacy-1",
                                    "title": "Legacy Thread",
                                    "harness": HarnessKind::Codex,
                                    "state": ThreadRunState::Idle,
                                    "updated_label": "刚刚",
                                    "updated_at_ms": 1000,
                                    "total_transcript_items": 1
                                }
                            ],
                            "next_cursor": null,
                            "has_more": false,
                            "pending_interactions": []
                        })),
                        // Simulate older host returning `404 method_not_found` / `unknown_method`.
                        METHOD_LIST_SCHEDULED_TASKS => PeerRpcControlReply::err(
                            404,
                            "method_not_found",
                            "legacy host lacks method",
                        ),
                        other => PeerRpcControlReply::err(
                            404,
                            "unknown_method",
                            format!("unsupported Peer RPC method '{other}'"),
                        ),
                    };
                    Ok(ControlResponse::PeerRpcResult(reply))
                }
                _ => Ok(ControlResponse::PeerRpcResult(PeerRpcControlReply::err(
                    404,
                    "unknown_method",
                    "legacy host does not support request",
                ))),
            };
            let _ = env.reply_tx.send(resp);
        }
    });
    let backend = Arc::new(PeerRpcBackend::new(
        host_id,
        ControlClient::new(ctrl_tx),
        EventSubscriptionRegistry::new(),
    ));
    (backend, worker)
}

#[test]
fn wo181_legacy_host_unsupported_rpc_graceful_degradation() {
    let dir = wo181_temp_dir("legacy-degrade");
    let client = spawn_peer_node(&dir, "client");
    let legacy_identity = HostIdentity::generate_ephemeral().unwrap();
    let legacy_host_id = legacy_identity.host_id().to_string();
    let legacy_fp = legacy_identity.cert_sha256().to_string();

    let client_identity = HostIdentity::load_or_generate(&client.identity_dir).unwrap();
    let server_trust = LivePeerTrustStore::new();
    let now = unix_epoch_ms();
    server_trust
        .upsert_active_peer(TrustedPeer {
            host_id: client.host_id.clone(),
            display_name: "client".into(),
            cert_sha256: client_identity.cert_sha256().to_string(),
        })
        .unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let acceptor = PeerMtlsAcceptor::new(&legacy_identity, Arc::new(server_trust)).unwrap();
    let (backend, _backend_worker) = spawn_legacy_peer_backend(legacy_host_id.clone());
    let (legacy_addr, shutdown_tx) = rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accept_res = listener.accept() => {
                        let Ok((stream, _)) = accept_res else { break; };
                        let acc = acceptor.clone();
                        let b = Arc::clone(&backend);
                        tokio::spawn(async move {
                            let _ = accept_and_serve_stream(&acc, stream, b).await;
                        });
                    }
                }
            }
        });
        (addr, tx)
    });

    // Register legacy peer in client's DB and reload trust store via pairing / direct DB + reload.
    {
        let mut db = WorkbenchDb::open(&client.db_path).unwrap();
        db.upsert_paired_peer(&PairedPeerRecord {
            host_id: legacy_host_id.clone(),
            display_name: "Legacy-Host".into(),
            cert_sha256: legacy_fp,
            endpoints: vec![legacy_addr.to_string()],
            relay_url: None,
            revoked: false,
            paired_at_ms: now,
            updated_at_ms: now,
        })
        .unwrap();
    }
    // Restart client handle against the same DB so trust store loads the paired legacy peer.
    client.handle.shutdown();
    let client = {
        let cfg = CoreRuntimeConfig::default()
            .with_control_pipe(false)
            .with_os_scheduler_sync(false)
            .with_publish_schedule_endpoint(false)
            .with_managed_skill_sync(false)
            .with_managed_pi_extension(false)
            .with_peer_identity_dir(Some(client.identity_dir.clone()))
            .with_peer_listen_addr(
                Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                true,
            );
        let handle = CoreRuntime::spawn_file(client.db_path.clone(), cfg);
        let (host_id, listen_addr) =
            recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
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
            identity_dir: client.identity_dir,
            db_path: client.db_path,
        }
    };

    // 1. LoadRemoteScheduledTasks on legacy host degrades gracefully: supported=false, tasks=[], ZERO Error.
    client
        .handle
        .try_send(UiCommand::LoadRemoteScheduledTasks {
            host_id: legacy_host_id.clone(),
            shared_workspace_id: None,
        })
        .unwrap();
    let (tasks, supported) =
        recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteScheduledTasksLoaded {
                host_id,
                tasks,
                supported,
            } if host_id == legacy_host_id => Some((tasks, supported)),
            CoreEvent::Error { operation, message } => {
                panic!("legacy LoadRemoteScheduledTasks must NOT emit CoreEvent::Error: {operation}: {message}");
            }
            _ => None,
        });
    assert!(!supported);
    assert!(tasks.is_empty());

    // 2. All new write RPCs on legacy host emit RemoteRpcUnsupported instead of CoreEvent::Error!
    let cmds: Vec<(UiCommand, &str)> = vec![
        (
            UiCommand::RemoteRenameThread {
                host_id: legacy_host_id.clone(),
                shared_workspace_id: Some("sws-legacy".into()),
                thread_id: "thr-legacy-1".into(),
                title: "New".into(),
            },
            METHOD_RENAME_THREAD,
        ),
        (
            UiCommand::RemoteArchiveThread {
                host_id: legacy_host_id.clone(),
                shared_workspace_id: Some("sws-legacy".into()),
                thread_id: "thr-legacy-1".into(),
            },
            METHOD_ARCHIVE_THREAD,
        ),
        (
            UiCommand::RemoteUnarchiveThread {
                host_id: legacy_host_id.clone(),
                shared_workspace_id: Some("sws-legacy".into()),
                thread_id: "thr-legacy-1".into(),
                include_descendants: true,
            },
            METHOD_UNARCHIVE_THREAD,
        ),
        (
            UiCommand::RemoteSetThreadPinned {
                host_id: legacy_host_id.clone(),
                shared_workspace_id: Some("sws-legacy".into()),
                thread_id: "thr-legacy-1".into(),
                pinned: true,
            },
            METHOD_SET_THREAD_PINNED,
        ),
        (
            UiCommand::RemoteForkThread {
                host_id: legacy_host_id.clone(),
                shared_workspace_id: Some("sws-legacy".into()),
                source_thread_id: "thr-legacy-1".into(),
                fork_from_item_seq: None,
                fork_from_item_id: None,
            },
            METHOD_FORK_THREAD,
        ),
        (
            UiCommand::RemoteRunScheduledTask {
                host_id: legacy_host_id.clone(),
                shared_workspace_id: Some("sws-legacy".into()),
                task_id: "task-1".into(),
            },
            METHOD_RUN_SCHEDULED_TASK,
        ),
        (
            UiCommand::RemoteToggleScheduledTask {
                host_id: legacy_host_id.clone(),
                shared_workspace_id: Some("sws-legacy".into()),
                task_id: "task-1".into(),
                enabled: false,
            },
            METHOD_TOGGLE_SCHEDULED_TASK,
        ),
    ];

    for (cmd, expected_method) in cmds {
        client.handle.try_send(cmd).unwrap();
        let got_method = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteRpcUnsupported {
                host_id, method, ..
            } if host_id == legacy_host_id => Some(method),
            CoreEvent::Error { operation, message } => {
                panic!("legacy {expected_method} must NOT emit CoreEvent::Error: {operation}: {message}");
            }
            _ => None,
        });
        assert_eq!(got_method, expected_method);
    }

    // 3. LoadRemoteHostThreads on legacy host succeeds even though `subscribe_thread_index` returns 404.
    client
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: legacy_host_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let page = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p) if p.host_id == legacy_host_id => Some(p),
        CoreEvent::Error { operation, message } => {
            panic!("legacy LoadRemoteHostThreads must NOT fail: {operation}: {message}");
        }
        _ => None,
    });
    assert_eq!(page.threads.len(), 1);
    assert_eq!(page.threads[0].state, ThreadRunState::Idle);
    assert!(!page.threads[0].is_pinned);

    let _ = shutdown_tx.send(());
    client.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
