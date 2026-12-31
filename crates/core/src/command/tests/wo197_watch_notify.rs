use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::super::*;
use crate::control::{
    ControlCall, ControlClient, ControlRequest, ControlResponse, EventSubscriptionRegistry,
    PeerRpcControlReply,
};
use crate::model::{HarnessKind, ThreadRunState, TurnMetrics};
use crate::peer::{
    HostIdentity, ListThreadIndexParams, LivePeerTrustStore, PeerCapabilities, PeerGrantDraft,
    PeerMtlsAcceptor, PeerMtlsConnector, PeerPushEvent, PeerRpcBackend, PeerRpcClient,
    RemoteThreadViewUpdate, SubscribeThreadViewParams, ThreadIndexView, TrustedPeer,
    serve_mtls_stream,
};
use crate::store::{WorkbenchDb, unix_epoch_ms};
use crate::watch::{
    RegisterWatchRequest, WatchTerminalOutcome, claim_pending_watches_for_parent,
    list_active_watch_counts_by_notify_thread, mark_watches_delivered, register_watch,
    settle_armed_watches_for_target,
};

static WO197_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo197_temp_dir(tag: &str) -> PathBuf {
    let seq = WO197_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo197-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo197 temp dir");
    dir
}

fn seed_granted_workspace_and_threads(
    db: &mut WorkbenchDb,
    ws_dir: &std::path::Path,
    peer_host_id: &str,
    peer_fp: &str,
    now: i64,
) -> (crate::peer::PeerPermissionGrant, String, String, String) {
    let ws = db
        .open_or_create_project(&ws_dir.to_string_lossy(), now)
        .expect("open workspace");
    let shared_ws = db
        .upsert_shared_workspace(&ws.id, Some("sws-wo197"), true, now)
        .expect("enable shared workspace");
    db.upsert_paired_peer(&crate::peer::PairedPeerRecord {
        host_id: peer_host_id.to_string(),
        display_name: "Mobile-Client".to_string(),
        cert_sha256: peer_fp.to_string(),
        endpoints: Vec::new(),
        relay_url: None,
        revoked: false,
        paired_at_ms: now,
        updated_at_ms: now,
    })
    .expect("upsert paired peer");

    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".into()]);
    let grant = db
        .upsert_peer_grant_with_version(
            peer_host_id,
            0,
            &PeerGrantDraft {
                allow_all_workspaces: false,
                allowed_workspace_ids: vec![shared_ws.shared_workspace_id.clone()],
                allowed_harnesses: vec![HarnessKind::Codex],
                allowed_models,
                capabilities: PeerCapabilities::full_for_tests(),
                expires_at_ms: None,
            },
            now,
        )
        .expect("create peer grant");

    let parent = db
        .create_thread(
            &ws.id,
            "Parent Supervisor",
            HarnessKind::Codex,
            Some("gpt-5.4"),
            None,
            None,
            now,
        )
        .expect("create parent thread");
    let child = db
        .create_thread_with_meta(
            &ws.id,
            "Delegated Worker",
            HarnessKind::Codex,
            Some("gpt-5.4"),
            None,
            None,
            &crate::store::ThreadCreationMeta::from_origin(
                crate::model::ThreadCreationOrigin::Delegated,
            ),
            now + 1,
        )
        .expect("create child thread");
    (grant, shared_ws.shared_workspace_id, parent.id, child.id)
}

#[test]
fn wo197_remote_thread_summary_populates_and_clears_active_watch_count() {
    let dir = wo197_temp_dir("summary");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let mut db = WorkbenchDb::open(dir.join("wo197.sqlite")).expect("open sqlite");
    let now = unix_epoch_ms();
    let host_id = "wb-host-wo197";
    let peer_fp = "a".repeat(64);

    let (grant, sws_id, parent_id, child_id) =
        seed_granted_workspace_and_threads(&mut db, &ws_dir, "wb-mobile-1", &peer_fp, now);

    // 1. Baseline: no armed watches -> active_watch_count == 0 everywhere.
    let parent_meta = db
        .get_thread_metadata(&parent_id, now)
        .unwrap()
        .expect("parent meta");
    let base_single = db
        .build_safe_remote_thread_summary(host_id, &grant, &sws_id, &parent_meta)
        .expect("single summary");
    assert_eq!(base_single.active_watch_count, 0);

    let base_top = db
        .list_granted_top_level_threads(host_id, &grant, Some(&sws_id), None, None, 20, now)
        .expect("top level list");
    assert_eq!(base_top.threads.len(), 1);
    assert_eq!(base_top.threads[0].thread_id, parent_id);
    assert_eq!(base_top.threads[0].active_watch_count, 0);

    // 2. Register an armed watch on `child_id` notifying `parent_id`.
    let watch = register_watch(
        &mut db,
        &RegisterWatchRequest {
            delegation_request_id: None,
            target_thread_id: child_id.clone(),
            target_host_id: None,
            notify_thread_id: parent_id.clone(),
            timeout_ms: None,
        },
        None,
        now + 10,
    )
    .expect("register armed watch")
    .record()
    .clone();

    // Verify single summary, batch summary, top-level list, and thread index ALL report 1 for parent and 0 for child.
    let armed_single = db
        .build_safe_remote_thread_summary(host_id, &grant, &sws_id, &parent_meta)
        .expect("armed single summary");
    assert_eq!(armed_single.active_watch_count, 1);

    let batch_counts = list_active_watch_counts_by_notify_thread(&db).expect("batch watch counts");
    let child_meta = db
        .get_thread_metadata(&child_id, now + 10)
        .unwrap()
        .expect("child meta");
    let armed_batch_parent = db
        .build_safe_remote_thread_summary_with_watch_counts(
            host_id,
            &grant,
            &sws_id,
            &parent_meta,
            &batch_counts,
        )
        .expect("armed batch parent");
    let armed_batch_child = db
        .build_safe_remote_thread_summary_with_watch_counts(
            host_id,
            &grant,
            &sws_id,
            &child_meta,
            &batch_counts,
        )
        .expect("armed batch child");
    assert_eq!(armed_batch_parent.active_watch_count, 1);
    assert_eq!(armed_batch_child.active_watch_count, 0);

    let armed_top = db
        .list_granted_top_level_threads(host_id, &grant, Some(&sws_id), None, None, 20, now + 10)
        .expect("armed top level list");
    assert_eq!(armed_top.threads[0].active_watch_count, 1);

    let armed_index = db
        .list_granted_thread_index(
            host_id,
            &grant,
            &ListThreadIndexParams {
                view: ThreadIndexView::All,
                shared_workspace_id: Some(sws_id.clone()),
                parent_thread_id: None,
                search: None,
                origin_group: None,
                status: None,
                harness: None,
                cursor: None,
                limit: Some(20),
                pending_cursor: None,
            },
            now + 10,
        )
        .expect("armed thread index");
    let parent_row = armed_index
        .rows
        .iter()
        .find(|r| r.summary.thread_id == parent_id)
        .expect("parent row in index");
    let child_row = armed_index
        .rows
        .iter()
        .find(|r| r.summary.thread_id == child_id)
        .expect("child row in index");
    assert_eq!(parent_row.summary.active_watch_count, 1);
    assert_eq!(child_row.summary.active_watch_count, 0);

    // 3. Settle armed -> pending_delivery (still active/watching), then claim -> delivering -> delivered (drops to 0).
    let settled = settle_armed_watches_for_target(
        &mut db,
        &child_id,
        WatchTerminalOutcome::Succeeded,
        None,
        None,
        now + 20,
    )
    .expect("settle armed watch");
    assert_eq!(settled.len(), 1);
    let pending_single = db
        .build_safe_remote_thread_summary(host_id, &grant, &sws_id, &parent_meta)
        .expect("pending delivery summary");
    assert_eq!(
        pending_single.active_watch_count, 1,
        "pending_delivery still counts as active watching until claimed"
    );

    let claimed = claim_pending_watches_for_parent(&mut db, &parent_id, now + 30)
        .expect("claim pending watch");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, watch.id);
    mark_watches_delivered(
        &mut db,
        &[watch.id],
        HarnessKind::Codex,
        &crate::delegation::NativeAcceptanceEvidence::Codex {
            native_thread_id: "nt-wo197".into(),
            turn_id: "turn-wo197-1".into(),
            connection_generation: None,
        },
        now + 40,
    )
    .expect("mark watch delivered");

    let cleared_single = db
        .build_safe_remote_thread_summary(host_id, &grant, &sws_id, &parent_meta)
        .expect("cleared single summary");
    assert_eq!(cleared_single.active_watch_count, 0);

    let cleared_index = db
        .list_granted_thread_index(
            host_id,
            &grant,
            &ListThreadIndexParams {
                view: ThreadIndexView::Main,
                shared_workspace_id: Some(sws_id),
                parent_thread_id: None,
                search: None,
                origin_group: None,
                status: None,
                harness: None,
                cursor: None,
                limit: Some(20),
                pending_cursor: None,
            },
            now + 40,
        )
        .expect("cleared thread index");
    assert_eq!(cleared_index.rows.len(), 1);
    assert_eq!(cleared_index.rows[0].summary.active_watch_count, 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo197_live_thread_state_updated_push_tracks_active_watch_count() {
    let dir = wo197_temp_dir("live-push");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let host_identity = HostIdentity::load_or_generate(&dir.join("host_id")).unwrap();
    let mobile_identity = HostIdentity::load_or_generate(&dir.join("mobile_id")).unwrap();
    let host_id = host_identity.host_id().to_string();
    let mobile_id = mobile_identity.host_id().to_string();

    let mut db = WorkbenchDb::open(dir.join("wo197-live.sqlite")).expect("open sqlite");
    let now = unix_epoch_ms();
    let (grant, sws_id, parent_id, child_id) = seed_granted_workspace_and_threads(
        &mut db,
        &ws_dir,
        &mobile_id,
        mobile_identity.cert_sha256(),
        now,
    );

    // Arm one watch before subscribing so initial subscribe snapshot reports active_watch_count == 1.
    register_watch(
        &mut db,
        &RegisterWatchRequest {
            delegation_request_id: None,
            target_thread_id: child_id.clone(),
            target_host_id: None,
            notify_thread_id: parent_id.clone(),
            timeout_ms: None,
        },
        None,
        now + 5,
    )
    .expect("register initial armed watch");

    let parent_meta = db
        .get_thread_metadata(&parent_id, now + 5)
        .unwrap()
        .expect("parent meta");
    let project_id = parent_meta.workspace_id.clone();
    let initial_summary = db
        .build_safe_remote_thread_summary(&host_id, &grant, &sws_id, &parent_meta)
        .expect("initial summary");
    assert_eq!(initial_summary.active_watch_count, 1);

    // Build a minimal real mTLS PeerRpcBackend over tokio::io::duplex.
    let (ctrl_tx, ctrl_rx) = flume::bounded::<ControlCall>(16);
    let control = ControlClient::new(ctrl_tx);
    let subscriptions: EventSubscriptionRegistry<SequencedEvent> = EventSubscriptionRegistry::new();
    let backend = Arc::new(PeerRpcBackend::new(
        host_id.clone(),
        control,
        subscriptions.clone(),
    ));

    let host_id_ctrl = host_id.clone();
    let project_id_ctrl = project_id.clone();
    let parent_id_ctrl = parent_id.clone();
    let initial_summary_ctrl = initial_summary.clone();
    let ctrl_thread = std::thread::spawn(move || {
        while let Ok(call) = ctrl_rx.recv() {
            match call.request {
                ControlRequest::PeerRpcCall { method, .. }
                    if method == "__authorize_thread_view" =>
                {
                    let payload = serde_json::json!({
                        "host_id": host_id_ctrl,
                        "project_id": project_id_ctrl,
                        "thread": initial_summary_ctrl,
                        "snapshot": crate::model::TranscriptPage {
                            thread_id: parent_id_ctrl.clone(),
                            items: Vec::new(),
                            earliest_seq: None,
                            latest_seq: None,
                            total_items: 0,
                            has_more: false,
                            has_newer: false,
                            payload_blobs: Vec::new(),
                        },
                        "pending_interactions": []
                    });
                    let _ = call
                        .reply_tx
                        .send(Ok(ControlResponse::PeerRpcResult(PeerRpcControlReply::ok(
                            payload,
                        ))));
                }
                _ => {
                    let _ = call.reply_tx.send(Ok(ControlResponse::PeerRpcResult(
                        PeerRpcControlReply::err(404, "unknown_method", "unsupported in test"),
                    )));
                }
            }
        }
    });

    let server_trust = Arc::new(LivePeerTrustStore::new());
    server_trust
        .upsert_active_peer(TrustedPeer {
            host_id: mobile_id.clone(),
            display_name: "Mobile".into(),
            cert_sha256: mobile_identity.cert_sha256().to_string(),
        })
        .unwrap();
    let client_trust = Arc::new(LivePeerTrustStore::new());
    client_trust
        .upsert_active_peer(TrustedPeer {
            host_id: host_id.clone(),
            display_name: "Host".into(),
            cert_sha256: host_identity.cert_sha256().to_string(),
        })
        .unwrap();

    let acceptor = PeerMtlsAcceptor::new(&host_identity, server_trust).unwrap();
    let connector = PeerMtlsConnector::new(mobile_identity, client_trust);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let (server_raw, client_raw) = tokio::io::duplex(64 * 1024);
        let backend_c = Arc::clone(&backend);
        let server_task = tokio::spawn(async move {
            let authed = acceptor.accept(server_raw).await.expect("mtls accept");
            let _ = serve_mtls_stream(authed, backend_c).await;
        });

        let client = PeerRpcClient::connect_over_stream(&connector, &host_id, client_raw)
            .await
            .expect("mtls connect");

        // 1. Subscribe to parent thread view -> snapshot carries active_watch_count == 1.
        let sub_resp = client
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: parent_id.clone(),
                after_seq: None,
                tail_limit: Some(20),
                queue_capacity: Some(32),
            })
            .await
            .expect("subscribe_thread_view");
        assert_eq!(sub_resp.thread.active_watch_count, 1);

        // 2. Parent completes its supervising turn while watch is still armed -> push carries active_watch_count == 1.
        subscriptions.publish(
            1,
            &SequencedEvent {
                seq: 1,
                event: CoreEvent::ThreadStateUpdated {
                    thread_id: parent_id.clone(),
                    state: ThreadRunState::Completed,
                    turn_metrics: TurnMetrics::default(),
                },
            },
        );
        let ev1 = tokio::time::timeout(Duration::from_secs(3), client.recv_push_event())
            .await
            .expect("recv push 1 timeout")
            .expect("push 1");
        match ev1 {
            PeerPushEvent::ThreadViewUpdate {
                update:
                    RemoteThreadViewUpdate::ThreadStateUpdated {
                        state,
                        active_watch_count,
                        ..
                    },
                ..
            } => {
                assert_eq!(state, ThreadRunState::Completed);
                assert_eq!(active_watch_count, 1);
            }
            other => panic!("expected ThreadStateUpdated(Completed, 1), got {other:?}"),
        }

        // 3. Child settles & watch is claimed -> CoreWorker emits ThreadWatchCountUpdated(0),
        //    then parent wakes (Running) and finishes (Completed) -> pushes carry active_watch_count == 0.
        subscriptions.publish(
            2,
            &SequencedEvent {
                seq: 2,
                event: CoreEvent::ThreadWatchCountUpdated {
                    thread_id: parent_id.clone(),
                    active_watch_count: 0,
                },
            },
        );
        subscriptions.publish(
            3,
            &SequencedEvent {
                seq: 3,
                event: CoreEvent::ThreadStateUpdated {
                    thread_id: parent_id.clone(),
                    state: ThreadRunState::Running {
                        action_summary: "Processing child result".into(),
                    },
                    turn_metrics: TurnMetrics::default(),
                },
            },
        );
        subscriptions.publish(
            4,
            &SequencedEvent {
                seq: 4,
                event: CoreEvent::ThreadStateUpdated {
                    thread_id: parent_id.clone(),
                    state: ThreadRunState::Completed,
                    turn_metrics: TurnMetrics::default(),
                },
            },
        );

        let ev2 = tokio::time::timeout(Duration::from_secs(3), client.recv_push_event())
            .await
            .expect("recv push 2 timeout")
            .expect("push 2");
        match ev2 {
            PeerPushEvent::ThreadViewUpdate {
                update:
                    RemoteThreadViewUpdate::ThreadStateUpdated {
                        state: ThreadRunState::Running { .. },
                        active_watch_count,
                        ..
                    },
                ..
            } => {
                assert_eq!(active_watch_count, 0);
            }
            other => panic!("expected ThreadStateUpdated(Running, 0), got {other:?}"),
        }

        let ev3 = tokio::time::timeout(Duration::from_secs(3), client.recv_push_event())
            .await
            .expect("recv push 3 timeout")
            .expect("push 3");
        match ev3 {
            PeerPushEvent::ThreadViewUpdate {
                update:
                    RemoteThreadViewUpdate::ThreadStateUpdated {
                        state: ThreadRunState::Completed,
                        active_watch_count,
                        ..
                    },
                ..
            } => {
                assert_eq!(active_watch_count, 0);
            }
            other => panic!("expected ThreadStateUpdated(Completed, 0), got {other:?}"),
        }

        // 4. Arming a new watch mid-turn (ThreadWatchCountUpdated(2)) immediately updates subsequent push.
        subscriptions.publish(
            5,
            &SequencedEvent {
                seq: 5,
                event: CoreEvent::ThreadWatchCountUpdated {
                    thread_id: parent_id.clone(),
                    active_watch_count: 2,
                },
            },
        );
        subscriptions.publish(
            6,
            &SequencedEvent {
                seq: 6,
                event: CoreEvent::ThreadStateUpdated {
                    thread_id: parent_id.clone(),
                    state: ThreadRunState::Completed,
                    turn_metrics: TurnMetrics::default(),
                },
            },
        );
        let ev4 = tokio::time::timeout(Duration::from_secs(3), client.recv_push_event())
            .await
            .expect("recv push 4 timeout")
            .expect("push 4");
        match ev4 {
            PeerPushEvent::ThreadViewUpdate {
                update:
                    RemoteThreadViewUpdate::ThreadStateUpdated {
                        state: ThreadRunState::Completed,
                        active_watch_count,
                        ..
                    },
                ..
            } => {
                assert_eq!(active_watch_count, 2);
            }
            other => panic!("expected ThreadStateUpdated(Completed, 2), got {other:?}"),
        }

        drop(client);
        let _ = server_task.await;
    });

    drop(backend);
    let _ = ctrl_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}
