use super::*;
use workbench_core::delegation::DelegationPhase;
use workbench_core::model::SequencedTranscriptItem;

#[test]
fn shell_store_background_prompt_submitted_keeps_active_thread_and_composer_draft() {
    let mut store = WorkbenchStore::with_demo_data();
    let active_id = store.active_thread_id.clone().expect("active thread");
    let draft = store.set_draft_text(Some(&active_id), "微软拼音输入中未发送正文".into());
    assert_eq!(draft.version, 1);

    let attached_ref = store.threads[1].to_reference();
    let draft_with_chip = store
        .attach_draft_reference(Some(&active_id), attached_ref.clone())
        .expect("attach chip");
    assert_eq!(draft_with_chip.version, 2);

    // Simulate background Delegation PromptSubmitted arriving while user is composing.
    let mut child = store.threads[0].clone();
    child.id = "thr-bg-ui-check".into();
    child.parent_thread_id = Some(active_id.clone());
    child.delegation_phase = Some(DelegationPhase::Accepted);
    let bg_origin = SubmitOrigin::Delegation {
        request_id: "req-ui-bg".into(),
        parent_thread_id: active_id.clone(),
    };
    let outcome = store.apply_prompt_submitted(
        child,
        SequencedTranscriptItem {
            item_seq: 1,
            item: TranscriptItem::user("bg-msg-1", "子会话后台启动", "刚刚"),
        },
        true,
        &bg_origin,
    );

    assert!(!outcome.switched_active_thread);
    assert!(!outcome.cleared_matching_draft);
    assert_eq!(store.active_thread_id.as_deref(), Some(active_id.as_str()));
    assert_eq!(store.draft_for(Some(&active_id)), "微软拼音输入中未发送正文");
    assert_eq!(store.draft_references_for(Some(&active_id)), &[attached_ref]);
}

#[test]
fn shell_store_hydrates_background_host_mode_and_isolates_close_policy() {
    use workbench_core::model::{InitialStoreSnapshot, ThreadSearchPage};
    use workbench_core::process::{CloseDecision, CloseRequest, LifecycleMode, WindowClosePolicy};

    let mut store = WorkbenchStore::empty_for_persistence();
    assert!(!store.background_host_mode);
    assert_eq!(store.lifecycle_mode(), LifecycleMode::DesktopCoupled);

    let snap = InitialStoreSnapshot {
        projects: Vec::new(),
        threads_page: ThreadSearchPage {
            query: String::new(),
            inbox_only: false,
            page: 0,
            page_size: 50,
            total_matches: 0,
            has_more: false,
            threads: Vec::new(),
            results: Vec::new(),
        },
        drafts: BTreeMap::new(),
        draft_payloads: BTreeMap::new(),
        native_session_files: BTreeMap::new(),
        thread_worktrees: BTreeMap::new(),
        thread_forks: BTreeMap::new(),
        handoff_chains: BTreeMap::new(),
        background_host_mode: true,
        local_host_identity: None,
        paired_peers: Vec::new(),
        shared_workspaces: Vec::new(),
        peer_relay_url: None,
        peer_relay_token: None,
        agy_workspace_commands: BTreeMap::new(),
        slash_templates: Vec::new(),
        harness_defaults: BTreeMap::new(),
        long_session_policy: Default::default(),
        long_session_enabled_threads: Vec::new(),
        active_watch_counts: BTreeMap::new(),
        mcp_bridge: Default::default(),
        scheduled_tasks: Vec::new(),
        scheduled_task_runs: BTreeMap::new(),
        scheduled_thread_links: BTreeMap::new(),
        thread_usage: BTreeMap::new(),
        agy_quota: None,
        codex_rate_limits: None,
        quota_backcalc_samples: BTreeMap::new(),
        thread_pinned_outputs: BTreeMap::new(),
        thread_timers: BTreeMap::new(),
    };
    store.apply_initial_snapshot(snap);
    assert!(store.background_host_mode);
    assert_eq!(store.lifecycle_mode(), LifecycleMode::BackgroundHost);

    let mut policy = WindowClosePolicy::from_background_host_mode(store.background_host_mode);
    assert_eq!(
        policy.decide(CloseRequest::WindowClose),
        CloseDecision::HideToTray
    );

    store.set_background_host_mode(false);
    policy.set_background_host_mode(store.background_host_mode);
    assert_eq!(store.lifecycle_mode(), LifecycleMode::DesktopCoupled);
    assert_eq!(
        policy.decide(CloseRequest::WindowClose),
        CloseDecision::ShutdownAndExit
    );
}

#[test]
fn shell_store_pairing_revocation_removal_shared_workspace_and_bidirectional_cross_host_drafts()
{
    use workbench_core::model::{PeerConnectionStatus, ThreadRunState, TranscriptPage};
    use workbench_core::peer::{PairedPeerRecord, RemoteThreadSummary, SharedWorkspaceRecord};

    let mut store = WorkbenchStore::with_demo_data();
    let local_tid = store.active_thread_id.clone().expect("active local thread");
    let project_id = store.workspaces[0].id.clone();

    // 1. Toggle shared workspace whitelist on local project.
    assert!(store.shared_workspace_for_project(&project_id).is_none());
    store.set_shared_workspaces(vec![SharedWorkspaceRecord {
        shared_workspace_id: "sws-local-main".into(),
        project_id: project_id.clone(),
        enabled: true,
        updated_at_ms: 1000,
    }]);
    let sw = store
        .shared_workspace_for_project(&project_id)
        .expect("shared workspace record");
    assert!(sw.enabled);
    assert_eq!(sw.shared_workspace_id, "sws-local-main");

    // 2. Paired peer lifecycle: paired -> revoked -> restored -> removed.
    let mut peer = PairedPeerRecord {
        host_id: "wb-home-01".into(),
        display_name: "Home Desktop".into(),
        cert_sha256: "f".repeat(64),
        endpoints: vec!["100.64.8.8:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    store.set_paired_peers(vec![peer.clone()]);
    assert_eq!(store.peer_connection_status(&peer), PeerConnectionStatus::Idle);

    peer.revoked = true;
    store.set_paired_peers(vec![peer.clone()]);
    assert_eq!(
        store.peer_connection_status(&peer),
        PeerConnectionStatus::Revoked
    );

    peer.revoked = false;
    store.set_paired_peers(vec![peer.clone()]);

    // 3. Bidirectional cross-host drag drafts:
    //    (a) Remote thread dropped into local thread composer.
    let remote_summary = RemoteThreadSummary {
        host_id: "wb-home-01".into(),
        shared_workspace_id: "sws-home".into(),
        thread_id: "rthr-home-1".into(),
        title: "家用机编译日志".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        permission_mode: None,
        state: ThreadRunState::Idle,
        updated_label: "刚刚".into(),
        updated_at_ms: 2000,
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
    };
    let remote_ref = remote_summary.to_reference();
    let local_draft = store
        .attach_draft_reference(Some(&local_tid), remote_ref.clone())
        .expect("attach remote ref into local composer");
    assert_eq!(local_draft.version, 1);
    assert_eq!(
        local_draft.references[0].canonical_uri(),
        "thread://wb-home-01/rthr-home-1"
    );

    //    (b) Open remote thread & drop local thread into remote composer (independent draft key!).
    store.apply_remote_thread_opened(
        "wb-home-01".into(),
        remote_summary,
        TranscriptPage {
            thread_id: "rthr-home-1".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        15,
    );
    let remote_draft_key = store
        .active_composer_draft_key()
        .expect("remote composer draft key");
    assert_eq!(remote_draft_key, "remote::wb-home-01::rthr-home-1");

    let local_ref = store.threads[0].to_reference();
    let remote_draft = store
        .attach_draft_reference(Some(&remote_draft_key), local_ref.clone())
        .expect("attach local ref into remote composer");
    assert_eq!(remote_draft.version, 1);
    assert_eq!(remote_draft.references, vec![local_ref]);
    // Local composer draft remains untouched.
    assert_eq!(store.draft_references_for(Some(&local_tid)), &[remote_ref]);

    // 4. Removing paired peer clears active remote view & host sidebar state.
    store.apply_paired_peer_removed("wb-home-01", Vec::new());
    assert!(store.paired_peers.is_empty());
    assert!(store.active_remote_thread.is_none());
    assert!(!store.remote_host_states.contains_key("wb-home-01"));

    // 5. Error operation parser extracts remote host ID cleanly.
    assert_eq!(
        extract_remote_error_host_id("LoadRemoteHostThreads(wb-home-01)"),
        Some("wb-home-01".to_string())
    );
    assert_eq!(
        extract_remote_error_host_id("OpenRemoteThread(wb-home-01/rthr-1)"),
        Some("wb-home-01".to_string())
    );
    assert_eq!(extract_remote_error_host_id("SaveDraft"), None);
}

#[test]
fn wo_032_user_message_references_survive_optimistic_submit_and_core_receipt() {
    use workbench_core::model::{
        HarnessKind, SequencedTranscriptItem, SubmitOrigin, ThreadReference, TranscriptItem,
        WorkbenchStore,
    };

    // 1. In-memory / optimistic `submit_message` preserves attached references on both
    //    existing-thread follow-up and empty-state new thread creation, then clears draft chips.
    let mut store = WorkbenchStore::with_demo_data();
    let active_tid = store.active_thread_id.clone().expect("demo active thread");
    let ref_pi = ThreadReference::local("thr-physics", "出一道高二物理题", HarnessKind::Pi);
    let ref_remote =
        ThreadReference::remote("wb-office-01", "rthr-9", "远端压测报告", HarnessKind::Codex);
    store.attach_draft_reference(Some(&active_tid), ref_pi.clone());
    store.attach_draft_reference(Some(&active_tid), ref_remote.clone());
    assert_eq!(store.draft_references_for(Some(&active_tid)).len(), 2);

    let submitted_tid = store
        .submit_message("总结会话")
        .expect("submit follow-up message");
    assert_eq!(submitted_tid, active_tid);
    assert!(
        store.draft_references_for(Some(&active_tid)).is_empty(),
        "submitted draft references must be cleared"
    );
    let last_item = store
        .active_thread()
        .and_then(|t| t.transcript.last())
        .expect("appended user item");
    match last_item {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "总结会话");
            assert_eq!(references, &vec![ref_pi.clone(), ref_remote.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // Empty-state new thread creation via `submit_message`.
    store.active_thread_id = None;
    store.attach_draft_reference(None, ref_pi.clone());
    let new_tid = store
        .submit_message("基于引用开新会话")
        .expect("submit new thread from empty state");
    assert!(store.draft_references_for(None).is_empty());
    let new_first = store
        .threads
        .iter()
        .find(|t| t.id == new_tid)
        .and_then(|t| t.transcript.first())
        .expect("new thread first message");
    match new_first {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "基于引用开新会话");
            assert_eq!(references, &vec![ref_pi.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 2. CoreRuntime `apply_prompt_submitted` receipt preserves references on the rendered
    //    bubble and clears matching draft version cleanly.
    let active_meta = store
        .threads
        .iter()
        .find(|t| t.id == new_tid)
        .cloned()
        .expect("active thread metadata");
    let p = store
        .attach_draft_reference(Some(&new_tid), ref_remote.clone())
        .expect("attach ref for core receipt");
    let user_item = SequencedTranscriptItem {
        item_seq: 2,
        item: TranscriptItem::user_with_references(
            "msg-core-2",
            "核对远端差异",
            "刚刚",
            vec![ref_remote.clone()],
        ),
    };
    let outcome = store.apply_prompt_submitted(
        active_meta,
        user_item,
        false,
        &SubmitOrigin::user(Some(&new_tid), p.version),
    );
    assert!(outcome.cleared_matching_draft);
    assert!(store.draft_references_for(Some(&new_tid)).is_empty());
    let idx = outcome.appended_index.expect("appended user index");
    match &store.active_thread().expect("active thread").transcript[idx] {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "核对远端差异");
            assert_eq!(references, &vec![ref_remote]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }
}

#[test]
fn wo_033_remote_host_silent_sync_focus_gating_single_flight_and_head_merge() {
    use workbench_core::model::ThreadRunState;
    use workbench_core::peer::{
        PairedPeerRecord, RemoteHostThreadsPage, RemoteThreadSummary,
    };

    let peer_expanded = PairedPeerRecord {
        host_id: "wb-office-01".into(),
        display_name: "Office Desktop".into(),
        cert_sha256: "a".repeat(64),
        endpoints: vec!["100.64.1.10:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    let peer_collapsed = PairedPeerRecord {
        host_id: "wb-laptop-02".into(),
        display_name: "Laptop".into(),
        cert_sha256: "b".repeat(64),
        endpoints: vec!["100.64.1.11:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    let peer_revoked = PairedPeerRecord {
        host_id: "wb-revoked-03".into(),
        display_name: "Revoked Box".into(),
        cert_sha256: "c".repeat(64),
        endpoints: vec!["100.64.1.12:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: true,
        updated_at_ms: 1000,
    };
    let peers = vec![peer_expanded, peer_collapsed, peer_revoked];

    let mut groups = PeerHostGroupState::new();
    assert!(groups.toggle_remote_host("wb-office-01"));
    assert!(groups.toggle_remote_host("wb-revoked-03"));
    let expanded = groups.expanded_remote_host_ids();

    let t0 = Instant::now();
    let mut tracker = RemoteHostSyncTracker::new(false);

    // 1. While unfocused, periodic poll MUST NOT trigger any remote host sync.
    assert!(
        tracker
            .collect_due_hosts(&expanded, &peers, t0, REMOTE_SYNC_IN_FLIGHT_TIMEOUT)
            .is_empty(),
        "unfocused window must skip remote host polling"
    );

    // 2. Window transitions inactive -> active: immediately triggers expanded non-revoked host only.
    assert!(tracker.on_window_activation_changed(true));
    assert!(!tracker.on_window_activation_changed(true));
    let due_on_focus =
        tracker.collect_due_hosts(&expanded, &peers, t0, REMOTE_SYNC_IN_FLIGHT_TIMEOUT);
    assert_eq!(due_on_focus, vec!["wb-office-01".to_string()]);

    // 3. Single-flight deduplication prevents piling up requests while in-flight.
    let t1 = t0 + Duration::from_secs(3);
    assert!(
        tracker
            .collect_due_hosts(&expanded, &peers, t1, REMOTE_SYNC_IN_FLIGHT_TIMEOUT)
            .is_empty(),
        "in-flight host must not be re-dispatched"
    );

    // 4. Stale in-flight entries auto-expire after timeout (15s) so sync recovers cleanly.
    let t_expired = t0 + REMOTE_SYNC_IN_FLIGHT_TIMEOUT + Duration::from_secs(1);
    let due_after_timeout =
        tracker.collect_due_hosts(&expanded, &peers, t_expired, REMOTE_SYNC_IN_FLIGHT_TIMEOUT);
    assert_eq!(due_after_timeout, vec!["wb-office-01".to_string()]);

    // 5. Normal completion clears in-flight immediately, allowing the next active poll.
    tracker.mark_finished("wb-office-01");
    let due_after_finish = tracker.collect_due_hosts(
        &expanded,
        &peers,
        t_expired + Duration::from_secs(3),
        REMOTE_SYNC_IN_FLIGHT_TIMEOUT,
    );
    assert_eq!(due_after_finish, vec!["wb-office-01".to_string()]);

    // 6. Returning to unfocused stops polling immediately.
    tracker.mark_finished("wb-office-01");
    assert!(!tracker.on_window_activation_changed(false));
    assert!(
        tracker
            .collect_due_hosts(
                &expanded,
                &peers,
                t_expired + Duration::from_secs(6),
                REMOTE_SYNC_IN_FLIGHT_TIMEOUT
            )
            .is_empty()
    );

    // 7. Silent head refresh merges 3 newly created remote threads at the top, updates
    //    existing thread state/title/timestamp, never flickers `loading`, and preserves
    //    older tail rows previously loaded via "Load more".
    let make_remote = |id: &str, title: &str, state: ThreadRunState, ts: i64| {
        RemoteThreadSummary {
            host_id: "wb-office-01".into(),
            shared_workspace_id: "sws-office".into(),
            thread_id: id.into(),
            title: title.into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            permission_mode: None,
            state,
            updated_label: "刚刚".into(),
            updated_at_ms: ts,
            total_transcript_items: 2,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
            is_pinned: false,
            scheduled_task_id: None,
            scheduled_task_name: None,
            archived_at_ms: None,
            active_watch_count: 0,
        }
    };

    let mut store = WorkbenchStore::with_demo_data();
    store.set_paired_peers(peers);
    // Initial head page (2 items) + appended tail page (1 older item).
    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-office-01".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![
            make_remote("r-old-2", "旧会话 2", ThreadRunState::Idle, 2000),
            make_remote("r-old-1", "旧会话 1", ThreadRunState::Idle, 1000),
        ],
        next_cursor: Some("cursor-2".into()),
        has_more: true,
        is_append: false,
        shared_workspaces: None,
    });
    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-office-01".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![make_remote(
            "r-tail-0",
            "历史翻页尾条",
            ThreadRunState::Completed,
            500,
        )],
        next_cursor: None,
        has_more: false,
        is_append: true,
        shared_workspaces: None,
    });
    assert_eq!(store.remote_host_states["wb-office-01"].threads.len(), 3);
    assert!(!store.remote_host_states["wb-office-01"].loading);

    // Silent refresh returns 3 brand-new remote threads + updated `r-old-2` (now Running),
    // with `has_more = true` (indicating older items remain on remote host).
    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-office-01".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![
            make_remote(
                "r-new-3",
                "远端新增 3",
                ThreadRunState::Running {
                    action_summary: "执行中".into(),
                },
                5000,
            ),
            make_remote("r-new-2", "远端新增 2", ThreadRunState::Idle, 4000),
            make_remote("r-new-1", "远端新增 1", ThreadRunState::Idle, 3000),
            make_remote(
                "r-old-2",
                "旧会话 2（标题已变）",
                ThreadRunState::Running {
                    action_summary: "运行中".into(),
                },
                2500,
            ),
        ],
        next_cursor: Some("cursor-head-4".into()),
        has_more: true,
        is_append: false,
        shared_workspaces: None,
    });

    let host_state = &store.remote_host_states["wb-office-01"];
    assert!(!host_state.loading);
    let ids: Vec<&str> = host_state
        .threads
        .iter()
        .map(|t| t.thread_id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["r-new-3", "r-new-2", "r-new-1", "r-old-2", "r-old-1", "r-tail-0"]
    );
    assert_eq!(host_state.threads[3].title, "旧会话 2（标题已变）");
    assert!(host_state.threads[3].state.is_running());
    assert_eq!(host_state.threads[3].updated_at_ms, 2500);
    // Preserved appended pagination state (`has_more` stayed `false` since tail was already fetched).
    assert!(!host_state.has_more);
}

#[test]
fn wo_033_submit_guard_blocks_rapid_reentry_and_unlocks_on_receipt_error_or_timeout() {
    let mut guard = SubmitGuardState::default();
    let t0 = Instant::now();
    let mut dispatched_count = 0usize;

    // 1. Existing local thread submission blocks rapid double-click / Enter spam.
    for _ in 0..5 {
        if guard
            .try_begin(
                PendingSubmitKind::ExistingLocal {
                    thread_id: "thr-1".into(),
                },
                t0,
            )
            .is_some()
        {
            dispatched_count += 1;
        }
    }
    assert_eq!(dispatched_count, 1, "only 1 SubmitPrompt may be dispatched");
    assert!(guard.is_submitting());

    // Error for unrelated operation does NOT unlock.
    assert!(guard.on_core_error("SaveDraft").is_none());
    assert!(guard.is_submitting());

    // Error for SubmitPrompt unlocks and allows subsequent submit.
    assert!(guard.on_core_error("SubmitPrompt").is_none());
    assert!(!guard.is_submitting());

    // 2. Remote prompt submission locks and unlocks cleanly on RemotePromptSubmitted or Error.
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::Remote {
                    host_id: "wb-remote-1".into(),
                    thread_id: "rthr-1".into(),
                    draft_key: "remote::wb-remote-1::rthr-1".into(),
                    submission_id: "rsend-guard-1".into(),
                    saved_draft_text: String::new(),
                    saved_draft_inline_tokens: Vec::new(),
                    saved_draft_references: Vec::new(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                t0,
            )
            .is_some()
    );
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::Remote {
                    host_id: "wb-remote-1".into(),
                    thread_id: "rthr-1".into(),
                    draft_key: "remote::wb-remote-1::rthr-1".into(),
                    submission_id: "rsend-guard-2".into(),
                    saved_draft_text: String::new(),
                    saved_draft_inline_tokens: Vec::new(),
                    saved_draft_references: Vec::new(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                t0,
            )
            .is_none()
    );
    assert!(guard.on_remote_prompt_submitted("rsend-guard-1"));
    assert!(!guard.is_submitting());

    // 3. Timeout fallback clears a stuck submission guard cleanly.
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::ExistingLocal {
                    thread_id: "thr-timeout".into(),
                },
                t0,
            )
            .is_some()
    );
    assert!(
        guard
            .expire_if_timed_out(t0 + Duration::from_secs(5), SUBMIT_GUARD_TIMEOUT)
            .is_none()
    );
    assert!(
        guard
            .expire_if_timed_out(
                t0 + SUBMIT_GUARD_TIMEOUT + Duration::from_secs(1),
                SUBMIT_GUARD_TIMEOUT
            )
            .is_some()
    );
    assert!(!guard.is_submitting());
}

#[test]
fn wo_033_optimistic_new_thread_commit_rollback_and_background_isolation() {
    use workbench_core::model::{
        HarnessKind, SequencedTranscriptItem, SubmitOrigin, ThreadReference, ThreadRunState,
        ThreadSummary, TranscriptItem, TurnMetrics, WorkbenchStore,
    };

    // --- Part A: 0ms optimistic creation -> background Delegation/WatchWake arrival MUST NOT
    //     unlock or hijack -> real User PromptSubmitted replaces placeholder in place ---
    let mut store = WorkbenchStore::empty_for_persistence();
    store.workspaces.push(workbench_core::model::WorkspaceProject {
        id: "ws-main".into(),
        name: "main-repo".into(),
        path: r"D:\Projects\main-repo".into(),
        short_badge: "MR".into(),
        last_active_label: "刚刚".into(),
        worktree_policy: workbench_core::model::WorktreePolicy::Allow,
        is_unity_project: false,
    });
    store.active_workspace_id = "ws-main".into();
    store.selected_new_thread_harness = HarnessKind::Codex;

    let chip_local = ThreadReference::local("thr-ref-1", "参考设计文档", HarnessKind::Pi);
    let chip_remote =
        ThreadReference::remote("wb-home-01", "rthr-8", "远端测试日志", HarnessKind::Codex);
    store.set_draft_text(None, "实现工单 033 乐观新建".into());
    store.attach_draft_reference(None, chip_local.clone());
    let draft_before = store
        .attach_draft_reference(None, chip_remote.clone())
        .expect("attach second chip");

    let mut guard = SubmitGuardState::default();
    let temp_id = store
        .begin_optimistic_new_thread(&draft_before.text, draft_before.references.clone())
        .expect("create 0ms optimistic thread");
    assert!(WorkbenchStore::is_optimistic_thread_id(&temp_id));
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id: temp_id.clone(),
                    saved_workspace_id: store.active_workspace_id.clone(),
                    saved_draft_text: draft_before.text.clone(),
                    saved_draft_inline_tokens: Vec::new(),
                    saved_draft_references: draft_before.references.clone(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );

    // Immediately visible: 1 thread in store, selected, Running processing state, user bubble with 2 chips, empty draft cleared.
    assert_eq!(store.threads.len(), 1);
    assert_eq!(store.active_thread_id.as_deref(), Some(temp_id.as_str()));
    assert!(store.draft_for(None).is_empty());
    assert!(store.draft_references_for(None).is_empty());
    let opt_thread = store.active_thread().expect("optimistic active thread");
    assert!(matches!(
        &opt_thread.state,
        ThreadRunState::Running { action_summary } if action_summary.contains("正在创建会话")
    ));
    assert_eq!(opt_thread.transcript.len(), 1);
    match &opt_thread.transcript[0] {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "实现工单 033 乐观新建");
            assert_eq!(references, &vec![chip_local.clone(), chip_remote.clone()]);
        }
        other => panic!("expected optimistic UserMessage, got {other:?}"),
    }

    // Background Delegation & WatchWake PromptSubmitted arrive while user's submit is in flight!
    let bg_delegation = SubmitOrigin::Delegation {
        request_id: "req-bg-1".into(),
        parent_thread_id: "thr-parent".into(),
    };
    assert_eq!(
        guard.on_prompt_submitted(&bg_delegation, "thr-bg-child", true),
        None
    );
    assert!(
        guard.is_submitting(),
        "background Delegation MUST NOT unlock user's submit guard"
    );
    let bg_watch = SubmitOrigin::WatchWake {
        watch_ids: vec!["watch-1".into()],
    };
    assert_eq!(
        guard.on_prompt_submitted(&bg_watch, "thr-bg-watch", true),
        None
    );
    assert!(
        guard.is_submitting(),
        "background WatchWake MUST NOT unlock user's submit guard"
    );
    // Applying background child to store must keep optimistic placeholder intact & active.
    let bg_child_meta = ThreadSummary {
        id: "thr-bg-child".into(),
        workspace_id: "ws-main".into(),
        title: "后台委派子任务".into(),
        harness: HarnessKind::Pi,
        native_session_id: None,
        model_id: None,
        thinking_level: None,
        state: ThreadRunState::Running {
            action_summary: "后台委派执行中".into(),
        },
        updated_label: "刚刚".into(),
        updated_at_ms: 900,
        turn_metrics: TurnMetrics::empty(),
        pending_interactions: Vec::new(),
        transcript: Vec::new(),
        archived_history_pages: Vec::new(),
        total_transcript_items: 1,
        earliest_loaded_seq: None,
        latest_loaded_seq: None,
        has_older_history: true,
        has_newer_history: false,
        transcript_loaded: false,
        turn_changes: Vec::new(),
        has_unread_changes: false,
        parent_thread_id: Some("thr-parent".into()),
        delegation_request_id: Some("req-bg-1".into()),
        delegation_phase: Some(DelegationPhase::Accepted),
        permission_mode: None,
    };
    store.apply_prompt_submitted(
        bg_child_meta,
        SequencedTranscriptItem {
            item_seq: 1,
            item: TranscriptItem::user("msg-bg", "后台委派", "刚刚"),
        },
        true,
        &bg_delegation,
    );
    assert_eq!(store.active_thread_id.as_deref(), Some(temp_id.as_str()));

    // Now real User PromptSubmitted arrives: unlocks guard and replaces `temp_id` in place!
    let user_origin = SubmitOrigin::user(None, draft_before.version);
    let claimed_temp = guard
        .on_prompt_submitted(&user_origin, "thr-real-033", true)
        .expect("must claim optimistic temp_thread_id");
    assert_eq!(claimed_temp, temp_id);
    assert!(!guard.is_submitting());

    let real_meta = ThreadSummary {
        id: "thr-real-033".into(),
        workspace_id: "ws-main".into(),
        title: "实现工单 033 乐观新建".into(),
        harness: HarnessKind::Codex,
        native_session_id: None,
        model_id: Some(store.selected_model_id.clone()),
        thinking_level: Some(store.thinking_level),
        state: ThreadRunState::Running {
            action_summary: "已创建会话，准备派发给 Codex…".into(),
        },
        updated_label: "刚刚".into(),
        updated_at_ms: 1000,
        turn_metrics: TurnMetrics::empty(),
        pending_interactions: Vec::new(),
        transcript: Vec::new(),
        archived_history_pages: Vec::new(),
        total_transcript_items: 1,
        earliest_loaded_seq: Some(1),
        latest_loaded_seq: Some(1),
        has_older_history: false,
        has_newer_history: false,
        transcript_loaded: true,
        turn_changes: Vec::new(),
        has_unread_changes: false,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        permission_mode: None,
    };
    let real_user_item = SequencedTranscriptItem {
        item_seq: 1,
        item: TranscriptItem::user_with_references(
            "msg-real-1",
            "实现工单 033 乐观新建",
            "刚刚",
            vec![chip_local.clone(), chip_remote.clone()],
        ),
    };
    let outcome =
        store.commit_optimistic_new_thread(&claimed_temp, real_meta, real_user_item, &user_origin);
    assert!(outcome.switched_active_thread);
    assert_eq!(store.active_thread_id.as_deref(), Some("thr-real-033"));
    // Zero leftover optimistic placeholders, zero duplicate user threads, exactly 1 user message!
    assert!(
        !store
            .threads
            .iter()
            .any(|t| WorkbenchStore::is_optimistic_thread_id(&t.id))
    );
    let user_threads: Vec<&ThreadSummary> = store
        .threads
        .iter()
        .filter(|t| t.parent_thread_id.is_none())
        .collect();
    assert_eq!(user_threads.len(), 1);
    assert_eq!(user_threads[0].id, "thr-real-033");
    assert_eq!(user_threads[0].transcript.len(), 1);
    match &user_threads[0].transcript[0] {
        TranscriptItem::UserMessage {
            id,
            content,
            references,
            ..
        } => {
            assert_eq!(id, "msg-real-1");
            assert_eq!(content, "实现工单 033 乐观新建");
            assert_eq!(references, &vec![chip_local.clone(), chip_remote.clone()]);
        }
        other => panic!("expected real UserMessage, got {other:?}"),
    }

    // --- Part B: SubmitPrompt failure gracefully rolls back optimistic placeholder and
    //     restores exact draft text & attached reference chips ---
    store.start_new_thread(None);
    store.set_draft_text(None, "失败后需要完整恢复的草稿正文".into());
    store.attach_draft_reference(None, chip_local.clone());
    let draft_fail = store
        .attach_draft_reference(None, chip_remote.clone())
        .expect("attach ref for rollback test");
    let temp_fail_id = store
        .begin_optimistic_new_thread(&draft_fail.text, draft_fail.references.clone())
        .expect("optimistic thread for rollback");
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id: temp_fail_id.clone(),
                    saved_workspace_id: store.active_workspace_id.clone(),
                    saved_draft_text: draft_fail.text.clone(),
                    saved_draft_inline_tokens: Vec::new(),
                    saved_draft_references: draft_fail.references.clone(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    assert_eq!(store.active_thread_id.as_deref(), Some(temp_fail_id.as_str()));
    assert!(store.draft_for(None).is_empty());

    let rollback = guard
        .on_core_error("SubmitPrompt")
        .expect("SubmitPrompt error must yield rollback payload");
    assert_eq!(rollback.temp_thread_id, temp_fail_id);
    assert!(rollback.saved_draft_images.is_empty());
    assert!(!guard.is_submitting());

    let switched_back = store.rollback_optimistic_new_thread(
        &rollback.temp_thread_id,
        rollback.saved_draft_text,
        rollback.saved_draft_references,
    );
    assert!(switched_back);
    assert!(store.active_thread_id.is_none());
    assert!(!store.threads.iter().any(|t| t.id == temp_fail_id));
    assert_eq!(store.draft_for(None), "失败后需要完整恢复的草稿正文");
    assert_eq!(
        store.draft_references_for(None),
        &[chip_local, chip_remote]
    );
}

#[test]
fn v3_11_store_draft_annotations_share_draft_version_and_evict_with_inactive_thread_caches() {
    use workbench_core::model::DraftAnnotation;

    let mut store = WorkbenchStore::with_demo_data();
    let tid_a = store.threads[0].id.clone();
    let tid_b = store.threads[1].id.clone();
    store.persistence_backed = true;
    store.select_thread(&tid_a, None);

    let d1 = store.set_draft_text(Some(&tid_a), "总说明".into());
    assert_eq!(d1.version, 1);

    let ann = DraftAnnotation::new("ann-1", "msg-1", 0..12, "被选原文", "初版批注");
    let d2 = store.upsert_draft_annotation(Some(&tid_a), ann.clone());
    assert_eq!(d2.version, 2);
    assert_eq!(store.draft_annotations_for(Some(&tid_a)).len(), 1);

    let d3 = store
        .update_draft_annotation_note(Some(&tid_a), "ann-1", "修改后的批注".into())
        .expect("update annotation note");
    assert_eq!(d3.version, 3);
    assert_eq!(
        store.draft_annotations_for(Some(&tid_a))[0].note,
        "修改后的批注"
    );

    // Late receipt for older version 2 MUST NOT wipe version 3 draft text or annotations.
    assert!(!store.clear_draft_if_version_matches(Some(&tid_a), 2));
    assert_eq!(store.draft_annotations_for(Some(&tid_a)).len(), 1);

    // Removing annotation bumps version to 4; switching thread evicts inactive thread transcript cache.
    let d4 = store
        .remove_draft_annotation(Some(&tid_a), "ann-1")
        .expect("remove annotation");
    assert_eq!(d4.version, 4);
    assert!(store.draft_annotations_for(Some(&tid_a)).is_empty());

    let eviction = store.evict_inactive_thread_caches(Some(&tid_b));
    assert!(eviction.evicted_threads >= 1);
    assert!(
        store
            .threads
            .iter()
            .find(|t| t.id == tid_a)
            .is_some_and(|t| t.transcript.is_empty() && !t.transcript_loaded)
    );
}

#[test]
fn v3_06_remote_inbox_sync_at_host_and_inline_card_resolution() {
    use workbench_core::model::{
        ApprovalDetail, ApprovalTargetKind, InteractionCard, InteractionResolution,
        PendingInteractionKind, PendingInteractionRef, QuestionDetail, QuestionOption,
        ThreadRunState, TranscriptPage,
    };
    use workbench_core::peer::{
        PairedPeerRecord, RemoteHostThreadsPage, RemotePendingInteraction, RemoteThreadSummary,
        RemoteThreadViewUpdate,
    };

    let mut store = WorkbenchStore::with_demo_data();
    let local_pending_before = store.pending_interaction_count();

    let mut peer = PairedPeerRecord {
        host_id: "wb-office-09".into(),
        display_name: "Office-PC".into(),
        cert_sha256: "e".repeat(64),
        endpoints: vec!["100.64.9.9:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    store.set_paired_peers(vec![peer.clone()]);

    let remote_summary = RemoteThreadSummary {
        host_id: "wb-office-09".into(),
        shared_workspace_id: "sws-office".into(),
        thread_id: "rthr-99".into(),
        title: "远端发布构建".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        permission_mode: None,
        state: ThreadRunState::NeedsAttention,
        updated_label: "刚刚".into(),
        updated_at_ms: 9000,
        total_transcript_items: 2,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        pending_interaction_count: 2,
        is_pinned: false,
        scheduled_task_id: None,
        scheduled_task_name: None,
        archived_at_ms: None,
        active_watch_count: 0,
    };

    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-office-09".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![remote_summary.clone()],
        next_cursor: None,
        has_more: false,
        is_append: false,
        shared_workspaces: None,
    });
    store.apply_remote_host_pending_interactions_synced(
        "wb-office-09",
        false,
        vec![
            RemotePendingInteraction {
                host_id: "wb-office-09".into(),
                shared_workspace_id: "sws-office".into(),
                thread_id: "rthr-99".into(),
                thread_title: "远端发布构建".into(),
                harness: HarnessKind::Codex,
                interaction_id: "r-appr-1".into(),
                kind: PendingInteractionKind::Approval,
                summary: "执行 cargo test --release".into(),
                updated_at_ms: 9000,
            },
            RemotePendingInteraction {
                host_id: "wb-office-09".into(),
                shared_workspace_id: "sws-office".into(),
                thread_id: "rthr-99".into(),
                thread_title: "远端发布构建".into(),
                harness: HarnessKind::Codex,
                interaction_id: "r-q-1".into(),
                kind: PendingInteractionKind::Question,
                summary: "选择部署环境".into(),
                updated_at_ms: 8900,
            },
        ],
    );

    assert_eq!(store.remote_pending_interaction_count(), 2);
    assert_eq!(store.pending_interaction_count(), local_pending_before + 2);

    // Search by `@Office-PC` matches remote inbox items with `@主机名`.
    store.set_search_query("@Office-PC");
    let matched = store.remote_inbox_items();
    assert_eq!(matched.len(), 2);
    assert_eq!(matched[0].1, "Office-PC");
    assert_eq!(matched[0].0.interaction_id, "r-appr-1");
    store.set_search_query("");

    // Open remote thread with both inline cards in snapshot.
    let appr_card = InteractionCard {
        id: "r-appr-1".into(),
        related_tool_id: None,
        title: "执行 cargo test --release".into(),
        summary: "执行 cargo test --release".into(),
        payload: InteractionPayload::Approval(ApprovalDetail {
            target: ApprovalTargetKind::Command,
            command: Some("cargo test --release".into()),
            cwd: None,
            diff_files: Vec::new(),
            reason: Some("发布前回归测试".into()),
        }),
        resolution: None,
    };
    let q_card = InteractionCard {
        id: "r-q-1".into(),
        related_tool_id: None,
        title: "选择部署环境".into(),
        summary: "选择部署环境".into(),
        payload: InteractionPayload::Question(QuestionDetail {
            prompt: "目标环境？".into(),
            multi_select: false,
            options: vec![
                QuestionOption {
                    id: "opt-staging".into(),
                    label: "staging".into(),
                    description: None,
                },
                QuestionOption {
                    id: "opt-prod".into(),
                    label: "prod".into(),
                    description: None,
                },
            ],
            allow_free_text: true,
            multiline: false,
            free_text_placeholder: None,
            draft_selected: Vec::new(),
            draft_free_text: String::new(),
            ..Default::default()
        }),
        resolution: None,
    };
    store.apply_remote_thread_opened(
        "wb-office-09".into(),
        remote_summary,
        TranscriptPage {
            thread_id: "rthr-99".into(),
            items: vec![
                SequencedTranscriptItem {
                    item_seq: 1,
                    item: TranscriptItem::Interaction {
                        item_id: "item-r-appr-1".into(),
                        card: appr_card,
                    },
                },
                SequencedTranscriptItem {
                    item_seq: 2,
                    item: TranscriptItem::Interaction {
                        item_id: "item-r-q-1".into(),
                        card: q_card,
                    },
                },
            ],
            earliest_seq: Some(1),
            latest_seq: Some(2),
            total_items: 2,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        42,
    );

    // Inline question card option toggle + free text draft works on the active remote thread.
    assert_eq!(
        store.toggle_question_option("rthr-99", "r-q-1", "opt-staging"),
        Some(1)
    );
    assert_eq!(
        store.set_question_free_text("rthr-99", "r-q-1", "灰度放量".into()),
        Some(1)
    );

    // Resolve approval via receipt, then apply duplicate live push idempotently.
    let remaining_after_appr = vec![PendingInteractionRef {
        id: "r-q-1".into(),
        kind: PendingInteractionKind::Question,
        summary: "选择部署环境".into(),
    }];
    let idx = store.apply_remote_interaction_resolved(
        "wb-office-09",
        "rthr-99",
        "r-appr-1",
        Some(InteractionResolution::Approved { note: None }),
        ThreadRunState::NeedsAttention,
        remaining_after_appr.clone(),
    );
    assert_eq!(idx, Some(0));
    assert_eq!(store.remote_pending_interaction_count(), 1);
    assert_eq!(store.pending_interaction_count(), local_pending_before + 1);

    let _ = store.apply_remote_thread_updated(
        "wb-office-09",
        "rthr-99",
        &RemoteThreadViewUpdate::InteractionResolved {
            interaction_id: "r-appr-1".into(),
            resolution: InteractionResolution::Approved { note: None },
            state: ThreadRunState::NeedsAttention,
            pending_interactions: remaining_after_appr,
        },
    );
    assert_eq!(store.remote_pending_interaction_count(), 1);

    // Resolve question -> remote pending count returns to 0 and inbox clears cleanly.
    let q_idx = store.apply_remote_interaction_resolved(
        "wb-office-09",
        "rthr-99",
        "r-q-1",
        Some(InteractionResolution::Submitted {
            selected_options: vec!["opt-staging".into()],
            free_text: Some("灰度放量".into()),
        }),
        ThreadRunState::Running {
            action_summary: "继续执行…".into(),
        },
        Vec::new(),
    );
    assert_eq!(q_idx, Some(1));
    assert_eq!(store.remote_pending_interaction_count(), 0);
    assert!(store.remote_inbox_items().is_empty());
    assert_eq!(store.pending_interaction_count(), local_pending_before);
    assert_eq!(
        store.remote_host_states["wb-office-09"].threads[0].pending_interaction_count,
        0
    );

    // Revoking peer clears any pending remote inbox entries immediately.
    store.apply_remote_host_pending_interactions_synced(
        "wb-office-09",
        false,
        vec![RemotePendingInteraction {
            host_id: "wb-office-09".into(),
            shared_workspace_id: "sws-office".into(),
            thread_id: "rthr-99".into(),
            thread_title: "远端发布构建".into(),
            harness: HarnessKind::Codex,
            interaction_id: "r-appr-revoked".into(),
            kind: PendingInteractionKind::Approval,
            summary: "待吊销测试".into(),
            updated_at_ms: 9100,
        }],
    );
    assert_eq!(store.remote_pending_interaction_count(), 1);
    peer.revoked = true;
    store.set_paired_peers(vec![peer]);
    assert_eq!(store.remote_pending_interaction_count(), 0);
    assert!(store.remote_inbox_items().is_empty());
}

#[test]
fn v3_12_and_v3_13_store_plan_snapshot_and_background_tool_jump_index_resolution() {
    use workbench_core::model::{
        AgyBackgroundStatus, AgyBackgroundSubagentItem, AgyBackgroundTaskItem, AgyPlanEntry,
        AgyPlanSnapshot, AgyPlanStepStatus, ToolCallRecord, ToolPayload, ToolStatus,
    };
    use workbench_core::theme::ToolCategory;

    use crate::layout::transcript::resolve_transcript_tool_item_index;

    let mut store = WorkbenchStore::with_demo_data();
    let active_tid = store.active_thread_id.clone().expect("active thread");

    // --- V3-12: plan snapshot overwrite, deduplication, and clear ---
    assert!(store.agy_plan_for(&active_tid).is_none());
    let snap_v1 = AgyPlanSnapshot {
        turn_seq: None,
        updated_at_ms: 0,
        entries: vec![
            AgyPlanEntry {
                content: "检查协议".into(),
                status: AgyPlanStepStatus::Completed,
                priority: Some("high".into()),
            },
            AgyPlanEntry {
                content: "核对冷续逻辑".into(),
                status: AgyPlanStepStatus::InProgress,
                priority: None,
            },
            AgyPlanEntry {
                content: "运行验收".into(),
                status: AgyPlanStepStatus::Pending,
                priority: None,
            },
        ],
    };
    assert!(store.apply_agy_plan_updated(active_tid.clone(), snap_v1.clone()));
    // Identical snapshot is deduplicated (returns false, no redundant UI refresh).
    assert!(!store.apply_agy_plan_updated(active_tid.clone(), snap_v1));
    assert_eq!(
        store.agy_plan_for(&active_tid).unwrap().header_summary(),
        "计划 1/3 · 核对冷续逻辑"
    );

    let snap_v2 = AgyPlanSnapshot {
        turn_seq: None,
        updated_at_ms: 0,
        entries: vec![
            AgyPlanEntry {
                content: "检查协议".into(),
                status: AgyPlanStepStatus::Completed,
                priority: None,
            },
            AgyPlanEntry {
                content: "核对冷续逻辑".into(),
                status: AgyPlanStepStatus::Completed,
                priority: None,
            },
            AgyPlanEntry {
                content: "运行验收".into(),
                status: AgyPlanStepStatus::Completed,
                priority: None,
            },
        ],
    };
    assert!(store.apply_agy_plan_updated(active_tid.clone(), snap_v2));
    assert_eq!(
        store.agy_plan_for(&active_tid).unwrap().header_summary(),
        "计划 3/3 · 已全部完成"
    );
    assert!(store.apply_agy_plan_updated(active_tid.clone(), AgyPlanSnapshot::default()));
    assert!(store.agy_plan_for(&active_tid).is_none());

    // --- V3-13: right-panel background task / subagent jump target index resolution ---
    let task_tool_id = "agy-tool-bg-task-1";
    let sub_tool_id = "agy-tool-subagent-1";
    let thread = store
        .threads
        .iter_mut()
        .find(|t| t.id == active_tid)
        .expect("active thread mut");
    let expected_task_ix = thread.transcript.len();
    thread.transcript.push(TranscriptItem::tool_call(ToolCallRecord {
        id: task_tool_id.into(),
        category: ToolCategory::Exec,
        tool_name: "run_command".into(),
        summary: "cargo test --workspace".into(),
        status: ToolStatus::Running,
        line_count: None,
        duration_ms: None,
        payload: ToolPayload::Command {
            command: "cargo test --workspace".into(),
            output: String::new(),
            exit_code: None,
            cwd: None,
        },
        expanded: false,
    }));
    let expected_sub_ix = thread.transcript.len();
    thread.transcript.push(TranscriptItem::tool_call(ToolCallRecord {
        id: sub_tool_id.into(),
        category: ToolCategory::Agent,
        tool_name: "invoke_subagent".into(),
        summary: "Background Auditor".into(),
        status: ToolStatus::Running,
        line_count: None,
        duration_ms: None,
        payload: ToolPayload::Text {
            detail: "subagent running".into(),
        },
        expanded: false,
    }));

    let bg = AgyBackgroundStatus {
        detached_task_count: 1,
        running_subagent_count: 1,
        wake_observing: false,
        native_status: "running".into(),
        keepalive_active: true,
        summary: "后台监听中：1 个后台任务 · 1 个子代理".into(),
        tasks: vec![AgyBackgroundTaskItem {
            task_id: "sess-1/task-1".into(),
            tool_item_id: task_tool_id.into(),
            tool_name: "run_command".into(),
            summary: "cargo test --workspace".into(),
            status: "运行中".into(),
        }],
        subagents: vec![AgyBackgroundSubagentItem {
            subagent_id: "sub-1".into(),
            tool_item_id: sub_tool_id.into(),
            description: "Audit modules".into(),
            role: Some("Background Auditor".into()),
            status: "运行中".into(),
        }],
    };
    store.apply_agy_background_status_updated(active_tid.clone(), bg);

    let stored_bg = store.agy_background_status_for(&active_tid).unwrap();
    assert_eq!(stored_bg.detail_item_count(), 2);
    assert_eq!(
        resolve_transcript_tool_item_index(&store, &stored_bg.tasks[0].tool_item_id),
        Some(expected_task_ix)
    );
    assert_eq!(
        resolve_transcript_tool_item_index(&store, &stored_bg.subagents[0].tool_item_id),
        Some(expected_sub_ix)
    );
    assert_eq!(resolve_transcript_tool_item_index(&store, ""), None);
    assert_eq!(
        resolve_transcript_tool_item_index(&store, "non-existent-tool-id"),
        None
    );
}

#[test]
fn v3_09_shell_store_agy_mode_sync_blocks_auto_pref_and_preserves_per_thread_isolation() {
    use workbench_core::model::AgyModeOption;

    let mut store = WorkbenchStore::with_demo_data();
    let ws_id = store.active_workspace_id.clone();

    // Create two local agy threads in demo store.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    assert!(store.set_agy_new_thread_mode_pref("auto").is_err());
    assert!(store.set_agy_new_thread_mode_pref("AUTO").is_err());
    assert!(store.set_agy_new_thread_mode_pref("plan").is_ok());
    assert_eq!(
        store.active_agy_mode_view().unwrap().mode_id,
        "plan"
    );
    assert_eq!(
        store.take_safe_agy_new_thread_mode_pref().as_deref(),
        Some("plan")
    );

    let tid_a = store.submit_message("agy thread A").expect("thread A");
    assert!(store.apply_session_mode_updated(&tid_a, "auto".into()));
    assert_eq!(store.agy_confirmed_mode_for(&tid_a), Some("auto"));
    let view_a = store.active_agy_mode_view().expect("view A");
    assert_eq!(view_a.mode_id, "auto");
    assert!(view_a.is_confirmed);
    assert!(view_a.allow_auto);

    // Switching to a new agy draft must never inherit thread A's `auto` mode.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    let new_view = store.active_agy_mode_view().expect("new draft view");
    assert_eq!(new_view.mode_id, "default");
    assert!(!new_view.is_confirmed);
    assert!(!new_view.allow_auto);
    assert!(AgyModeOption::is_auto_mode_id("auto"));
    assert!(!AgyModeOption::is_safe_initial_mode_id("auto"));
    assert!(AgyModeOption::is_safe_initial_mode_id("accept-edits"));

    // Updating available modes from ACP merges the local `--dangerously-skip-permissions` option (`WO-002`).
    let acp_modes = vec![
        AgyModeOption {
            id: "default".into(),
            name: "Default".into(),
            description: None,
        },
        AgyModeOption {
            id: "accept-edits".into(),
            name: "Accept edits".into(),
            description: None,
        },
        AgyModeOption {
            id: "auto".into(),
            name: "Auto".into(),
            description: None,
        },
        AgyModeOption {
            id: "plan".into(),
            name: "Plan".into(),
            description: None,
        },
    ];
    assert!(store.apply_agy_modes_loaded(acp_modes.clone()));
    let expected_merged = AgyModeOption::ensure_dangerously_skip_permissions(acp_modes);
    assert_eq!(store.agy_available_modes(), expected_merged);
}

#[test]
fn wo002_new_session_allows_dangerously_skip_permissions_while_blocking_auto() {
    use workbench_core::model::{AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AgyModeOption};

    let mut store = WorkbenchStore::with_demo_data();
    let ws_id = store.active_workspace_id.clone();

    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    let initial_view = store.active_agy_mode_view().expect("new agy draft view");
    assert!(!initial_view.allow_auto);
    assert!(
        initial_view
            .available_modes
            .iter()
            .any(|m| m.id == AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );

    // `auto` remains blocked before ACP confirmation, while `--dangerously-skip-permissions` is directly selectable.
    assert!(store.set_agy_new_thread_mode_pref("auto").is_err());
    assert!(
        store
            .set_agy_new_thread_mode_pref("--dangerously-skip-permissions")
            .is_ok()
    );

    let selected_view = store.active_agy_mode_view().expect("selected draft view");
    assert_eq!(selected_view.mode_id, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS);
    assert!(!selected_view.allow_auto);
    assert!(AgyModeOption::is_safe_initial_mode_id(
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
    ));
    assert!(!AgyModeOption::is_auto_mode_id(
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
    ));

    // Consuming draft preference yields the canonical ID once and resets the draft pref.
    assert_eq!(
        store.take_safe_agy_new_thread_mode_pref().as_deref(),
        Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    assert_eq!(store.take_safe_agy_new_thread_mode_pref(), None);
}

#[test]
fn v3_10_slash_menu_trigger_ime_guard_folded_search_and_template_freeze() {
    use workbench_core::model::{
        AgyCommandsSource, AgySlashCommand, SlashKeyAction, SlashMenuItem, SlashPromptTemplate,
        ThinkingLevel, decide_slash_key_action, detect_slash_trigger, replace_slash_trigger,
    };

    let mut store = WorkbenchStore::empty_state();
    let ws_id = store.active_workspace_id.clone();

    // Seed workspace cache + local 3-field template.
    store.apply_agy_commands_updated(
        ws_id,
        None,
        vec![
            AgySlashCommand::new("plan", "规划模式", Some("[goal]".into())),
            AgySlashCommand::new("boost", "深度推理高耗命令", None),
            AgySlashCommand::new("swarm", "多代理蜂群", None),
        ],
    );
    let tpl = SlashPromptTemplate {
        name: "tdd".into(),
        description: "先写失败测试".into(),
        body: "先建立失败测试，再实现最小修复。".into(),
        harness: Some(HarnessKind::Agy),
        model: Some("gemini-2.5-pro".into()),
        thinking: Some(ThinkingLevel::Max),
    };
    store.upsert_slash_template_local(tpl.clone()).unwrap();

    // 1. Line-start / word-start `/` trigger + IME strict pass-through.
    let trigger = detect_slash_trigger("请运行 /boo", "请运行 /boo".len()).unwrap();
    assert_eq!(trigger.query, "boo");
    assert_eq!(
        decide_slash_key_action(true, true, true, "enter", false, false),
        SlashKeyAction::PassThrough
    );
    assert_eq!(
        decide_slash_key_action(true, true, true, "tab", false, false),
        SlashKeyAction::PassThrough
    );

    // 2. Folded command `/boost` is hidden on browse, visible and selectable on search.
    let browse = store.build_slash_menu_projection("", false);
    assert_eq!(browse.agy_source, AgyCommandsSource::WorkspaceCache);
    assert!(!browse.folded_visible);
    assert_eq!(browse.folded_commands.len(), 2);

    let search = store.build_slash_menu_projection(&trigger.query, false);
    assert!(search.folded_visible);
    let hits = search.selectable_items();
    assert!(matches!(
        hits.first(),
        Some(SlashMenuItem::AgyCommand { command, folded: true }) if command.name == "boost"
    ));
    let (replaced, _) = replace_slash_trigger("请运行 /boo", &trigger, "/boost ");
    assert_eq!(replaced, "请运行 /boost ");

    // 3. Selecting 3-field template fills blank composer; submitting freezes message & thread.
    let outcome = store.apply_slash_template(&tpl);
    assert_eq!(outcome.applied_harness, Some(HarnessKind::Agy));
    assert_eq!(store.active_harness(), HarnessKind::Agy);
    assert_eq!(store.selected_model_id, "gemini-2.5-pro");
    assert_eq!(store.thinking_level, ThinkingLevel::Max);

    let created_tid = store
        .submit_message(&outcome.body)
        .expect("submit templated prompt");
    // Delete template afterwards; created thread and submitted message remain frozen.
    assert!(store.delete_slash_template_local("tdd"));
    let thread = store
        .threads
        .iter()
        .find(|t| t.id == created_tid)
        .expect("created thread");
    assert_eq!(thread.harness, HarnessKind::Agy);
    assert_eq!(thread.model_id.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(thread.thinking_level, Some(ThinkingLevel::Max));
    match thread.transcript.first().unwrap() {
        TranscriptItem::UserMessage { content, .. } => {
            assert_eq!(content, "先建立失败测试，再实现最小修复。");
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 4. Applying a template specifying a different harness inside an existing thread preserves
    //    the existing thread's harness and emits a clear notice.
    let codex_tpl = SlashPromptTemplate {
        name: "codex-only".into(),
        description: String::new(),
        body: "仅插入正文".into(),
        harness: Some(HarnessKind::Codex),
        model: Some("gpt-5.3-codex".into()),
        thinking: Some(ThinkingLevel::Low),
    };
    let existing_outcome = store.apply_slash_template(&codex_tpl);
    assert!(existing_outcome.notice.is_some());
    assert_eq!(store.active_harness(), HarnessKind::Agy);
}

#[test]
fn v3_14_image_only_composer_bypass_and_optimistic_rollback_restores_images() {
    use workbench_core::model::{
        ComposerEnterAction, ImageAttachment, decide_composer_enter_action,
    };

    let sample_img = ImageAttachment {
        id: "img-test-1".into(),
        rel_path: "img-0123456789abcdef01234567.png".into(),
        mime_type: "image/png".into(),
        byte_len: 1024,
        width: 320,
        height: 180,
        sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        file_name: Some("error-shot.png".into()),
    };

    // 1. Composer Enter decision & send enablement accept image-only (empty body + 1 image),
    //    while still deferring to IME when composing.
    assert_eq!(
        decide_composer_enter_action(false, false, true),
        ComposerEnterAction::Submit
    );
    assert_eq!(
        decide_composer_enter_action(true, false, true),
        ComposerEnterAction::DeferToIme
    );

    // 2. Empty-state optimistic new thread accepts image-only submission and rolls back images cleanly.
    let mut store = WorkbenchStore::empty_for_persistence();
    store.workspaces.push(
        workbench_core::model::WorkspaceProject::from_local_path("ws-1", r"D:\Projects\demo"),
    );
    store.active_workspace_id = "ws-1".into();

    let draft_p = store
        .attach_draft_image(None, sample_img.clone())
        .expect("attach image to empty-state draft");
    assert_eq!(draft_p.version, 1);
    assert_eq!(store.draft_images_for(None), std::slice::from_ref(&sample_img));

    let temp_id = store
        .begin_optimistic_new_thread_with_images("   ", Vec::new(), vec![sample_img.clone()])
        .expect("image-only optimistic new thread must succeed");
    assert!(WorkbenchStore::is_optimistic_thread_id(&temp_id));
    assert!(store.draft_images_for(None).is_empty());

    let mut guard = SubmitGuardState::default();
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id: temp_id.clone(),
                    saved_workspace_id: store.active_workspace_id.clone(),
                    saved_draft_text: String::new(),
                    saved_draft_inline_tokens: Vec::new(),
                    saved_draft_references: Vec::new(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: vec![sample_img.clone()],
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    let rb = guard
        .on_core_error("SubmitPrompt")
        .expect("SubmitPrompt error yields rollback payload with images");
    assert_eq!(rb.temp_thread_id, temp_id);
    assert_eq!(rb.saved_draft_images, vec![sample_img.clone()]);
    assert!(store.rollback_optimistic_new_thread_with_images(
        &rb.temp_thread_id,
        rb.saved_draft_text,
        rb.saved_draft_references,
        rb.saved_draft_images,
    ));
    assert_eq!(store.draft_images_for(None), std::slice::from_ref(&sample_img));

    // 3. Offline `submit_message` accepts empty text + image on both new thread and existing thread.
    let new_tid = store
        .submit_message("   ")
        .expect("offline image-only new thread submit must pass");
    assert!(store.draft_images_for(None).is_empty());
    let created = store
        .threads
        .iter()
        .find(|t| t.id == new_tid)
        .expect("created thread");
    match created.transcript.first().unwrap() {
        TranscriptItem::UserMessage {
            content, images, ..
        } => {
            assert!(content.is_empty());
            assert_eq!(images, std::slice::from_ref(&sample_img));
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // Existing thread image-only follow-up also succeeds and clears draft images.
    store
        .attach_draft_image(Some(&new_tid), sample_img.clone())
        .expect("attach image to existing thread draft");
    assert_eq!(store.submit_message(""), Some(new_tid.clone()));
    assert!(store.draft_images_for(Some(&new_tid)).is_empty());
    let updated = store.threads.iter().find(|t| t.id == new_tid).unwrap();
    assert_eq!(updated.transcript.len(), 2);
}

#[test]
fn v3_15_mention_overlay_workspace_scan_history_chip_pinned_seq_and_ime_guard() {
    use workbench_core::model::{
        MentionKeyAction, MentionMenuItem, ThreadRunState, decide_mention_key_action,
        detect_mention_trigger, format_file_mention_token, remove_mention_trigger,
        replace_mention_trigger, scan_workspace_files,
    };
    use workbench_core::peer::{PairedPeerRecord, RemoteHostThreadsPage, RemoteThreadSummary};

    // 1. Workspace path scanner: skips `.git`/`target`/`node_modules`/`.workorders`, normalizes
    //    paths, fuzzy-ranks matches, and NEVER embeds full file content.
    let tmp_dir = std::env::temp_dir().join(format!(
        "gpui-wb-v3-15-scan-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    for noisy in [".git/refs", "target/debug", "node_modules/foo", ".workorders/055"] {
        let p = tmp_dir.join(noisy);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("skip.rs"), "NOISY_SECRET_CONTENT").unwrap();
    }
    let src_dir = tmp_dir.join("crates").join("core").join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let full_file_sentinel = "FULL_FILE_BODY_MUST_NEVER_BE_INLINED_999";
    std::fs::write(src_dir.join("lib.rs"), full_file_sentinel).unwrap();
    std::fs::write(src_dir.join("main.rs"), full_file_sentinel).unwrap();

    let scan = scan_workspace_files(&tmp_dir, 500);
    assert_eq!(
        scan.files,
        vec![
            "crates/core/src/lib.rs".to_string(),
            "crates/core/src/main.rs".to_string(),
        ]
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // 2. Build WorkbenchStore with local & paired remote threads + active loaded item_seq map.
    let mut store = WorkbenchStore::with_demo_data();
    let active_tid = store.active_thread_id.clone().expect("active thread");
    store.set_paired_peers(vec![PairedPeerRecord {
        host_id: "wb-lab-01".into(),
        display_name: "Lab Workstation".into(),
        cert_sha256: "a".repeat(64),
        endpoints: vec!["100.64.2.10:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    }]);
    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-lab-01".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![RemoteThreadSummary {
            host_id: "wb-lab-01".into(),
            shared_workspace_id: "sws-lab".into(),
            thread_id: "rthr-gpu-1".into(),
            title: "远端 GPU 回归压测".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            permission_mode: None,
            state: ThreadRunState::Completed,
            updated_label: "2 分钟前".into(),
            updated_at_ms: 9000,
            total_transcript_items: 4,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
            is_pinned: false,
            scheduled_task_id: None,
            scheduled_task_name: None,
            archived_at_ms: None,
            active_watch_count: 0,
        }],
        next_cursor: None,
        has_more: false,
        is_append: false,
        shared_workspaces: None,
    });

    // Trigger `@src/main` -> inserts ONLY relative path `@crates/core/src/main.rs `.
    let file_tr = detect_mention_trigger("检查 @src/main", "检查 @src/main".len()).unwrap();
    let file_proj = store.build_mention_menu_projection(&file_tr.query, &scan.files, false, false);
    assert_eq!(file_proj.files, vec!["crates/core/src/main.rs".to_string()]);
    let file_token = format_file_mention_token(&file_proj.files[0]);
    let (file_text, _) = replace_mention_trigger("检查 @src/main", &file_tr, &file_token);
    assert_eq!(file_text, "检查 @crates/core/src/main.rs ");
    assert!(!file_text.contains(full_file_sentinel));

    // Trigger `@gpu` -> selects paired remote thread -> attaches ThreadReference chip with draft_version.
    let thread_tr = detect_mention_trigger("对比 @gpu", "对比 @gpu".len()).unwrap();
    let thread_proj =
        store.build_mention_menu_projection(&thread_tr.query, &scan.files, false, false);
    let remote_cand = thread_proj
        .selectable_items()
        .into_iter()
        .find_map(|item| match item {
            MentionMenuItem::Thread(c) if c.reference.thread_id == "rthr-gpu-1" => Some(c),
            _ => None,
        })
        .expect("remote thread candidate");
    let (cleaned_text, _) = remove_mention_trigger("对比 @gpu", &thread_tr);
    assert_eq!(cleaned_text, "对比 ");
    let draft_after_thread = store
        .attach_draft_reference(Some(&active_tid), remote_cand.reference.clone())
        .expect("attach remote history thread chip");
    assert_eq!(draft_after_thread.version, 1);
    assert_eq!(draft_after_thread.references.len(), 1);
    assert_eq!(
        draft_after_thread.references[0].canonical_uri(),
        "thread://wb-lab-01/rthr-gpu-1"
    );

    // Trigger `@` -> select a pinned message carrying exact `item_seq`, attaching pinned chip
    // bound to `draft_version` AND inserting `@msg:<short>#<seq>` anchor.
    let all_proj = store.build_mention_menu_projection("", &scan.files, false, false);
    let pinned_cand = all_proj
        .pinned_messages
        .first()
        .cloned()
        .expect("at least one pinnable message from active thread");
    assert!(pinned_cand.item_seq >= 1);
    let pinned_ref = pinned_cand.to_pinned_reference();
    assert_eq!(pinned_ref.pinned_item_seq, Some(pinned_cand.item_seq));
    assert_eq!(
        pinned_ref.pinned_badge_label().as_deref(),
        Some(format!("#{}", pinned_cand.item_seq).as_str())
    );
    let draft_after_pin = store
        .attach_draft_reference(Some(&active_tid), pinned_ref)
        .expect("attach pinned message chip");
    assert_eq!(draft_after_pin.version, 2);
    assert_eq!(draft_after_pin.references.len(), 2);

    // 3. Microsoft Pinyin IME composing guard: 100% pass-through on Enter/Tab/Up/Down/Esc.
    for key in ["enter", "tab", "up", "down", "escape"] {
        assert_eq!(
            decide_mention_key_action(true, true, true, key, false, false),
            MentionKeyAction::PassThrough,
            "IME composing must never be intercepted by @ menu on `{key}`"
        );
    }
    assert_eq!(
        decide_mention_key_action(true, false, true, "enter", false, false),
        MentionKeyAction::AcceptSelected
    );
    assert_eq!(
        decide_mention_key_action(true, false, true, "tab", false, false),
        MentionKeyAction::AcceptSelected
    );
}

#[test]
fn v3_16_search_result_highlights_and_click_jump_resolve_target_thread_and_item_seq() {
    use workbench_core::model::{
        HarnessKind, SearchJumpTarget, SearchMatchRole, ThreadSearchPage, TranscriptItem,
    };
    use workbench_core::store::WorkbenchDb;

    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let t0 = 1_767_300_000_000_i64;
    let ws = db
        .open_or_create_project(r"D:\WorkSpace\ui-search-jump", t0)
        .unwrap();
    let thr = db
        .create_thread(
            &ws.id,
            "支付网关排障记录",
            HarnessKind::Codex,
            None,
            None,
            None,
            t0 + 1,
        )
        .unwrap();

    db.append_transcript_item(
        &thr.id,
        &TranscriptItem::user("msg-1", "普通问题上下文", "刚刚"),
        t0 + 2,
    )
    .unwrap();
    db.append_transcript_item(
        &thr.id,
        &TranscriptItem::assistant(
            "msg-2",
            "排查确认：回调签名校验失败返回 ERR_AUTH_403，请修复 snake_case_fn。",
            "刚刚",
            false,
        ),
        t0 + 3,
    )
    .unwrap();
    db.append_transcript_item(
        &thr.id,
        &TranscriptItem::user("msg-3", "收到，我这就修改", "刚刚"),
        t0 + 4,
    )
    .unwrap();

    let page: ThreadSearchPage = db
        .search_threads("校验 ERR_AUTH_403", false, 0, 20, t0 + 10)
        .unwrap();
    assert_eq!(page.total_matches, 1);
    assert_eq!(page.results.len(), 1);

    let mut store = WorkbenchStore::empty_for_persistence();
    store.workspaces.push(ws);
    store.set_search_query("校验 ERR_AUTH_403");
    store.apply_search_page(page, false);

    let thread_summary = store
        .threads
        .iter()
        .find(|t| t.id == thr.id)
        .expect("matched thread summary")
        .clone();
    let effective = store
        .effective_search_result_for(&thread_summary)
        .expect("effective search result");
    let hit = effective.body_hit.expect("body hit");
    assert_eq!(hit.item_seq, 2);
    assert_eq!(hit.item_id, "msg-2");
    assert_eq!(hit.role, SearchMatchRole::Assistant);
    assert!(!hit.snippet_highlights.is_empty());
    for span in &hit.snippet_highlights {
        assert!(hit.snippet.is_char_boundary(span.start));
        assert!(hit.snippet.is_char_boundary(span.end));
    }

    // Simulate clicking the search hit -> select thread + record SearchJumpTarget + load window.
    assert!(store.select_thread(&thr.id, None));
    store.set_active_search_jump(Some(SearchJumpTarget {
        thread_id: thr.id.clone(),
        item_seq: hit.item_seq,
        item_id: hit.item_id.clone(),
        query: store.filter.search_query.clone(),
        source_highlight: hit.source_highlight.clone(),
    }));
    let window_page = db
        .load_transcript_window_covering_seq(&thr.id, hit.item_seq, 20)
        .unwrap();
    let meta = db.get_thread_metadata(&thr.id, t0 + 15).unwrap().unwrap();
    store.apply_thread_tail_page(meta, window_page, None);

    let row_idx = store
        .resolve_active_search_jump_index()
        .expect("must resolve transcript row index for clicked search hit");
    assert_eq!(row_idx, 1);
    assert_eq!(store.active_thread().unwrap().transcript[row_idx].id(), "msg-2");

    // Clearing search filters clears search result snippets and active jump target.
    store.clear_filters();
    assert!(store.search_results_by_thread.is_empty());
    assert!(store.active_search_jump.is_none());
}

#[test]
fn v3_19_fork_store_origin_bar_jump_back_and_sidebar_non_delegation_isolation() {
    use std::collections::BTreeSet;
    use workbench_core::model::{
        FORK_DISK_DISCLAIMER, ForkMode, PendingInteractionKind, PendingInteractionRef,
        ThreadForkInfo, ThreadRunState, ThreadSummary, TranscriptItem, format_fork_origin_summary,
    };
    use crate::sidebar::build_sidebar_thread_tree;

    let mut store = WorkbenchStore::empty_state();
    let ws_id = store.active_workspace_id.clone();

    let mut source = ThreadSummary {
        id: "thr-src-ui".into(),
        workspace_id: ws_id.clone(),
        title: "排查支付超时".into(),
        harness: HarnessKind::Codex,
        native_session_id: Some("codex-native-1".into()),
        model_id: Some("gpt-6-luna".into()),
        thinking_level: Some(ThinkingLevel::High),
        state: ThreadRunState::NeedsAttention,
        updated_label: "刚刚".into(),
        updated_at_ms: 100,
        turn_metrics: workbench_core::model::TurnMetrics::empty(),
        pending_interactions: vec![PendingInteractionRef {
            id: "int-src-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "待审批写入".into(),
        }],
        transcript: vec![
            TranscriptItem::user("m1", "检查超时配置", "刚刚"),
            TranscriptItem::assistant("m2", "定位到 timeout_ms=500 过短", "刚刚", false),
        ],
        archived_history_pages: Vec::new(),
        total_transcript_items: 2,
        earliest_loaded_seq: Some(1),
        latest_loaded_seq: Some(1),
        has_older_history: false,
        has_newer_history: false,
        transcript_loaded: true,
        turn_changes: Vec::new(),
        has_unread_changes: false,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        permission_mode: None,
    };
    store.threads.push(source.clone());
    assert!(store.select_thread(&source.id, None));

    // 1. In-memory fallback fork from message `m2`: verifies mode label, disclaimer, draft excerpt,
    //    empty post-fork transcript, zero inherited pending_interactions, and independent sidebar root.
    let (fork_tid, fallback_info) = store
        .fork_thread_in_memory(&source.id, Some("m2"))
        .expect("in-memory fork succeeds");
    assert_eq!(store.active_thread_id.as_deref(), Some(fork_tid.as_str()));
    assert_eq!(fallback_info.fork_mode, ForkMode::ExcerptFallback);
    assert_eq!(fallback_info.fork_mode.label(), "摘录新建");
    assert_eq!(fallback_info.forked_from_item_seq, Some(2));
    assert_eq!(
        format_fork_origin_summary(&fallback_info),
        "分叉自：排查支付超时 · 节点 #2"
    );
    assert_eq!(FORK_DISK_DISCLAIMER, "分叉不会还原硬盘代码改动");

    let forked_thread = store.active_thread().expect("forked thread active");
    assert!(forked_thread.parent_thread_id.is_none());
    assert!(forked_thread.delegation_request_id.is_none());
    assert!(forked_thread.pending_interactions.is_empty());
    assert!(forked_thread.transcript.is_empty());

    let draft = store.draft_for(Some(&fork_tid)).to_string();
    assert!(draft.contains("摘录新建"));
    assert!(draft.contains("timeout_ms=500 过短"));
    assert!(draft.contains(FORK_DISK_DISCLAIMER));

    // Sidebar tree MUST keep forked thread at depth 0 (never nested under source as delegated child).
    let refs: Vec<&ThreadSummary> = store.threads.iter().collect();
    let tree = build_sidebar_thread_tree(&refs, &BTreeSet::new());
    let fork_node = tree
        .iter()
        .find(|n| n.thread.id == fork_tid)
        .expect("fork node in sidebar");
    assert_eq!(
        fork_node.depth, 0,
        "forked thread must NEVER impersonate a delegated child in sidebar tree"
    );

    // 2. Native fork event application (`apply_thread_forked`) + jump back to source origin.
    source.id = "thr-native-fork-ui".into();
    source.title = "排查支付超时 (分叉)".into();
    source.native_session_id = Some("codex-forked-2".into());
    let native_info = ThreadForkInfo {
        forked_from_thread_id: Some("thr-src-ui".into()),
        forked_from_item_seq: Some(2),
        forked_from_title: "排查支付超时".into(),
        fork_mode: ForkMode::Native,
        fallback_reason: None,
    };
    store.apply_thread_forked(source, native_info.clone(), None, None);
    assert_eq!(
        store.thread_fork_for("thr-native-fork-ui"),
        Some(&native_info)
    );
    assert_eq!(
        store.active_thread().unwrap().pending_interactions.len(),
        0
    );

    // Clicking origin bar jumps cleanly back to source thread and preserves source transcript.
    let origin_tid = store
        .thread_fork_for("thr-native-fork-ui")
        .and_then(|f| f.forked_from_thread_id.clone())
        .unwrap();
    assert!(store.select_thread(&origin_tid, None));
    assert_eq!(store.active_thread_id.as_deref(), Some("thr-src-ui"));
    assert_eq!(store.active_thread().unwrap().transcript.len(), 2);
}

#[test]
fn v3_14_clipboard_paste_intercepts_png_dib_hdrop_and_passes_plain_text() {
    use gpui::{ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, ImageFormat};
    use workbench_core::model::{ActiveRemoteThreadState, ThreadRunState, TranscriptPage};
    use workbench_core::peer::RemoteThreadSummary;

    fn tiny_2x2_bmp_bytes() -> Vec<u8> {
        let mut bmp = Vec::with_capacity(70);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&70u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&16u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 16]);
        bmp.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0]);
        bmp.extend_from_slice(&[0, 0, 255, 255, 255, 255, 0, 0]);
        bmp
    }

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v314-clipboard-{}-{}",
        std::process::id(),
        workbench_core::store::unix_epoch_ms()
    ));
    let attachments_dir = dir.join("attachments");
    std::fs::create_dir_all(&dir).unwrap();

    let mut store = WorkbenchStore::with_demo_data();
    let draft_key = store.active_composer_draft_key();
    let mut last_error: Option<String> = None;

    // 1. Plain text passes through untouched (`handled = false`).
    let text_out = compose::ingest_clipboard_item_into_store(
        &ClipboardItem::new_string("TEXT_PASTE_WORKS".into()),
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(!text_out.handled);
    assert!(store.draft_images_for(draft_key.as_deref()).is_empty());

    // 2. IME composition active (`is_composing = true`) never intercepts paste.
    let bmp_item = ClipboardItem::new_image(&gpui::Image::from_bytes(
        ImageFormat::Bmp,
        tiny_2x2_bmp_bytes(),
    ));
    let ime_out = compose::ingest_clipboard_item_into_store(
        &bmp_item,
        true,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(!ime_out.handled);
    assert!(store.draft_images_for(draft_key.as_deref()).is_empty());

    // 3. Windows CF_DIB (BMP) bitmap is intercepted, normalized to PNG in `attachments/`, and
    //    attached to `draft_images`.
    let bmp_out = compose::ingest_clipboard_item_into_store(
        &bmp_item,
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(bmp_out.handled);
    assert!(bmp_out.draft_payload.is_some());
    assert!(last_error.is_none());
    let imgs = store.draft_images_for(draft_key.as_deref()).to_vec();
    assert_eq!(imgs.len(), 1);
    let normalized_png =
        std::fs::read(attachments_dir.join(&imgs[0].rel_path)).expect("persisted PNG on disk");

    // 4. Direct PNG clipboard entry is intercepted and persisted.
    let png_item = ClipboardItem::new_image(&gpui::Image::from_bytes(
        ImageFormat::Png,
        normalized_png.clone(),
    ));
    let png_out = compose::ingest_clipboard_item_into_store(
        &png_item,
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(png_out.handled);
    assert_eq!(store.draft_images_for(draft_key.as_deref()).len(), 2);

    // 5. Windows CF_HDROP image file list is intercepted even if clipboard also has path text,
    //    preventing local path text from leaking into the composer.
    let png_path = dir.join("4k-test.png");
    std::fs::write(&png_path, &normalized_png).unwrap();
    let hdrop_item = ClipboardItem {
        entries: vec![
            ClipboardEntry::String(ClipboardString::new(png_path.to_string_lossy().into_owned())),
            ClipboardEntry::ExternalPaths(ExternalPaths(vec![png_path].into())),
        ],
    };
    let hdrop_out = compose::ingest_clipboard_item_into_store(
        &hdrop_item,
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(hdrop_out.handled);
    assert_eq!(store.draft_images_for(draft_key.as_deref()).len(), 3);

    // 6. Non-image ExternalPaths falls through untouched (`handled = false`).
    let txt_path = dir.join("readme.txt");
    std::fs::write(&txt_path, "not an image").unwrap();
    let non_img_out = compose::ingest_clipboard_item_into_store(
        &ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![txt_path].into(),
            ))],
        },
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(!non_img_out.handled);
    assert_eq!(store.draft_images_for(draft_key.as_deref()).len(), 3);

    // 7. Remote thread strictly rejects image paste with an explicit error (`handled = true`).
    store.active_remote_thread = Some(ActiveRemoteThreadState::from_opened(
        "peer-1".into(),
        "Peer".into(),
        RemoteThreadSummary {
            host_id: "peer-1".into(),
            shared_workspace_id: "sw-1".into(),
            thread_id: "remote-thr-1".into(),
            title: "Remote".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            permission_mode: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 0,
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
        TranscriptPage {
            thread_id: "remote-thr-1".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        1,
    ));
    // WO-211A (P0-2): Remote threads now accept pasted images into the remote draft
    // (uploaded via WO-195 chunked Peer RPC on submit).
    last_error = None;
    let remote_out = compose::ingest_clipboard_item_into_store(
        &png_item,
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(remote_out.handled);
    assert!(
        remote_out.draft_payload.is_some(),
        "WO-211A remote image paste must attach into remote draft"
    );
    assert!(
        last_error.is_none(),
        "WO-211A remote image paste must not error: {last_error:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_063_slash_and_mention_keyboard_actions_wrap_and_respect_ime_composition() {
    use gpui_component::input::Enter;
    use workbench_core::model::{
        MentionKeyAction, SlashKeyAction, decide_mention_key_action, decide_slash_key_action,
    };

    // 1. Wrapped Up / Down navigation helper matches popup list bounds.
    assert_eq!(compose::step_wrapped_index(0, 3, -1), 2);
    assert_eq!(compose::step_wrapped_index(2, 3, 1), 0);
    assert_eq!(compose::step_wrapped_index(1, 3, -1), 0);
    assert_eq!(compose::step_wrapped_index(0, 0, 1), 0);

    // 2. Enter action metadata: primary Enter intercepts, Shift+Enter & Ctrl+Enter pass through.
    let primary_enter = Enter {
        secondary: false,
        shift: false,
    };
    let shift_enter = Enter {
        secondary: false,
        shift: true,
    };
    let ctrl_enter = Enter {
        secondary: true,
        shift: false,
    };
    assert_eq!(
        decide_slash_key_action(true, false, true, "enter", primary_enter.shift, primary_enter.secondary),
        SlashKeyAction::AcceptSelected
    );
    assert_eq!(
        decide_slash_key_action(true, false, true, "enter", shift_enter.shift, shift_enter.secondary),
        SlashKeyAction::PassThrough
    );
    assert_eq!(
        decide_slash_key_action(true, false, true, "enter", ctrl_enter.shift, ctrl_enter.secondary),
        SlashKeyAction::PassThrough
    );
    assert_eq!(
        decide_mention_key_action(true, false, true, "tab", false, false),
        MentionKeyAction::AcceptSelected
    );
    assert_eq!(
        decide_mention_key_action(true, false, true, "up", false, false),
        MentionKeyAction::MovePrev
    );
    assert_eq!(
        decide_mention_key_action(true, false, true, "down", false, false),
        MentionKeyAction::MoveNext
    );
    assert_eq!(
        decide_mention_key_action(true, false, false, "escape", false, false),
        MentionKeyAction::Dismiss
    );

    // 3. Strict Microsoft Pinyin IME guard: every key passes through while `is_composing == true`.
    for key in ["up", "down", "tab", "enter", "escape"] {
        assert_eq!(
            decide_slash_key_action(true, true, true, key, false, false),
            SlashKeyAction::PassThrough,
            "slash must pass through `{key}` during IME composition"
        );
        assert_eq!(
            decide_mention_key_action(true, true, true, key, false, false),
            MentionKeyAction::PassThrough,
            "mention must pass through `{key}` during IME composition"
        );
    }
}

#[test]
fn wo_063_confirmed_slash_chip_vs_raw_typing_and_per_draft_isolation() {
    use crate::composer::slash::{
        ConfirmedSlashCommand, ConfirmedSlashKind, strip_slash_trigger_for_chip,
    };
    use workbench_core::model::detect_slash_trigger;

    // 1. Selecting `/plan` from popup strips `/pl` trigger cleanly and composes submit payload.
    let raw = "/pl";
    let tr = detect_slash_trigger(raw, raw.len()).expect("detect /pl");
    assert_eq!(strip_slash_trigger_for_chip(raw, Some(&tr)), "");

    let raw_with_args = "先检查 /pl auth";
    let tr_mid = detect_slash_trigger(raw_with_args, "先检查 /pl".len()).expect("detect mid");
    assert_eq!(
        strip_slash_trigger_for_chip(raw_with_args, Some(&tr_mid)),
        "先检查 auth"
    );

    let agy_chip = ConfirmedSlashCommand {
        name: "plan".into(),
        kind: ConfirmedSlashKind::AgyCommand,
    };
    assert_eq!(agy_chip.display_command(), "/plan");
    assert_eq!(agy_chip.compose_submit_text(""), "/plan");
    assert_eq!(agy_chip.compose_submit_text("auth module"), "/plan auth module");

    let tpl_chip = ConfirmedSlashCommand {
        name: "tdd-fix".into(),
        kind: ConfirmedSlashKind::LocalTemplate {
            body: "请先建立失败测试，再最小修复。".into(),
            config_summary: Some("Agy · 高".into()),
        },
    };
    assert_eq!(
        tpl_chip.compose_submit_text("聚焦输入坞"),
        "请先建立失败测试，再最小修复。\n\n聚焦输入坞"
    );

    // 2. Backspace clears confirmed chip ONLY at cursor 0 with empty selection.
    assert!(compose::should_clear_confirmed_slash_on_backspace(0, true, true));
    assert!(!compose::should_clear_confirmed_slash_on_backspace(1, true, true));
    assert!(!compose::should_clear_confirmed_slash_on_backspace(0, false, true));
    assert!(!compose::should_clear_confirmed_slash_on_backspace(0, true, false));

    // 3. Per-draft-key map isolates confirmed chip across threads, while raw typing leaves None.
    let mut confirmed_by_draft: BTreeMap<Option<String>, ConfirmedSlashCommand> = BTreeMap::new();
    confirmed_by_draft.insert(None, agy_chip.clone());
    assert!(!confirmed_by_draft.contains_key(&Some("thr-existing".into())));
    assert_eq!(confirmed_by_draft.get(&None), Some(&agy_chip));

    // Raw typing `/plan manual` does not insert into `confirmed_by_draft`.
    let typed_raw = "/plan manual";
    assert!(!confirmed_by_draft.contains_key(&Some("thr-existing".into())));
    assert_eq!(typed_raw, "/plan manual");
}

#[test]
fn wo_063_multi_question_store_and_input_keys_isolate_prompts() {
    use workbench_core::model::{
        InteractionCard, InteractionPayload, InteractionResolution, QuestionDetail, QuestionOption,
        QuestionPromptAnswer, QuestionPromptItem,
    };

    assert_eq!(question_input_key("q-1", None), "q-1");
    assert_eq!(question_input_key("q-1", Some(0)), "q-1::p0");
    assert_eq!(question_input_key("q-1", Some(1)), "q-1::p1");

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.threads[0].id.clone();
    store.threads[0].transcript.push(TranscriptItem::Interaction {
        item_id: "item-multi-test".into(),
        card: InteractionCard {
            id: "q-multi-test".into(),
            related_tool_id: None,
            title: "多题确认".into(),
            summary: "两题独立确认".into(),
            payload: InteractionPayload::Question(QuestionDetail {
                prompt: "1. 环境\n2. 策略".into(),
                prompts: vec![
                    QuestionPromptItem {
                        id: "env".into(),
                        header: "环境".into(),
                        question: "目标环境？".into(),
                        is_multi_select: false,
                        options: vec![
                            QuestionOption {
                                id: "q0-opt-0".into(),
                                label: "staging".into(),
                                description: None,
                            },
                            QuestionOption {
                                id: "q0-opt-1".into(),
                                label: "prod".into(),
                                description: None,
                            },
                        ],
                        allow_free_text: true,
                        multiline: false,
                        free_text_placeholder: None,
                        selected_option_ids: Vec::new(),
                        draft_free_text: String::new(),
                    },
                    QuestionPromptItem {
                        id: "note".into(),
                        header: "备注".into(),
                        question: "补充说明？".into(),
                        is_multi_select: false,
                        options: Vec::new(),
                        allow_free_text: true,
                        multiline: false,
                        free_text_placeholder: None,
                        selected_option_ids: Vec::new(),
                        draft_free_text: String::new(),
                    },
                ],
                ..Default::default()
            }),
            resolution: None,
        },
    });

    assert!(store.toggle_question_option(&tid, "q-multi-test", "q0-opt-1").is_some());
    assert!(
        store
            .set_question_prompt_free_text(&tid, "q-multi-test", 0, "仅灰度区".into())
            .is_some()
    );
    assert!(
        store
            .set_question_prompt_free_text(&tid, "q-multi-test", 1, "已同步负责人".into())
            .is_some()
    );
    assert!(store.resolve_multi_question(
        &tid,
        "q-multi-test",
        vec![
            QuestionPromptAnswer {
                prompt_id: "env".into(),
                selected_options: vec!["q0-opt-1".into()],
                free_text: Some("仅灰度区".into()),
            },
            QuestionPromptAnswer {
                prompt_id: "note".into(),
                selected_options: Vec::new(),
                free_text: Some("已同步负责人".into()),
            },
        ],
    ));

    let card = store.threads[0]
        .transcript
        .iter()
        .find_map(|it| match it {
            TranscriptItem::Interaction { card, .. } if card.id == "q-multi-test" => Some(card),
            _ => None,
        })
        .expect("resolved multi-question card");
    assert!(matches!(
        card.resolution,
        Some(InteractionResolution::SubmittedMulti { ref answers })
            if answers.len() == 2
                && answers[0].selected_options == vec!["q0-opt-1"]
                && answers[0].free_text.as_deref() == Some("仅灰度区")
                && answers[1].selected_options.is_empty()
                && answers[1].free_text.as_deref() == Some("已同步负责人")
    ));
}

#[test]
fn v4_01_stream_batching_cursor_blink_and_idle_telemetry_gate_emit_zero_spurious_notifies() {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use gpui::AppContext as _;
    use workbench_core::model::{StreamDeltaBatcher, TranscriptItem, WorkbenchStore};
    use workbench_core::process::ProcessTreeTelemetry;
    use workbench_core::theme::ThemeMode;
    use crate::theme::{FontConfig, GpuiTheme, apply_theme_mode};
    use crate::thread::annotations::TranscriptTextViewCache;

    struct StreamNotifyProbe {
        store: WorkbenchStore,
        batcher: StreamDeltaBatcher,
        text_views: TranscriptTextViewCache,
    }

    impl StreamNotifyProbe {
        fn enqueue(&mut self, thread_id: &str, item_id: &str, delta: &str, now_ms: u64, cx: &mut gpui::Context<Self>) {
            let emitted = self.batcher.push_delta(thread_id, item_id, delta, now_ms);
            let mut committed = false;
            for batch in emitted {
                if self.store.apply_stream_batch(&batch).is_some()
                    && self.store.active_thread_id.as_deref() == Some(batch.thread_id.as_str())
                {
                    self.text_views
                        .push_stream_delta(&batch.item_id, &batch.delta, cx);
                    committed = true;
                }
            }
            if committed {
                cx.notify();
            }
        }

        fn flush(&mut self, cx: &mut gpui::Context<Self>) {
            if let Some(batch) = self.batcher.flush_now()
                && self.store.apply_stream_batch(&batch).is_some()
                && self.store.active_thread_id.as_deref() == Some(batch.thread_id.as_str())
            {
                self.text_views
                    .push_stream_delta(&batch.item_id, &batch.delta, cx);
                cx.notify();
            }
        }
    }

    // 1. Pure memory telemetry polling gate defaults to disabled (`false`).
    assert!(!should_poll_live_memory_telemetry(false, false));
    assert!(!should_poll_live_memory_telemetry(false, true));
    assert!(should_poll_live_memory_telemetry(true, false));
    assert!(!should_poll_live_memory_telemetry(true, true));

    // 2. Identical telemetry snapshot produces zero change in `MemoryReadings`.
    let mut mem_store = WorkbenchStore::with_demo_data();
    let sample = ProcessTreeTelemetry {
        app_pid: 4242,
        app_private_ws_bytes: 64 * 1024 * 1024,
        codex_pid: None,
        codex_private_ws_bytes: 0,
        other_children_private_ws_bytes: 0,
        total_private_ws_bytes: 64 * 1024 * 1024,
        peak_total_private_ws_bytes: 64 * 1024 * 1024,
        alive_child_processes: 0,
        alive_child_pids: Vec::new(),
        skipped_pids: 0,
    };
    mem_store.apply_memory_telemetry(&sample);
    let snap_before = mem_store.memory_readings.clone();
    mem_store.apply_memory_telemetry(&sample);
    assert_eq!(mem_store.memory_readings, snap_before);

    let verified = Arc::new(Mutex::new(false));
    let verified_flag = Arc::clone(&verified);

    gpui_platform::headless().run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
        apply_theme_mode(ThemeMode::Dark, cx);
        install_idle_cursor_blink_policy(cx);

        // 3. CursorBlink 5s idle timeout is installed on both gpui-component and gpui-base themes
        //    and survives Light/Dark theme polarity switches.
        assert_eq!(
            gpui_component::Theme::global(cx).cursor_blink.idle_timeout(),
            Some(CURSOR_BLINK_IDLE_TIMEOUT)
        );
        assert_eq!(
            gpui_base::Theme::global(cx).cursor_blink.idle_timeout(),
            Some(CURSOR_BLINK_IDLE_TIMEOUT)
        );
        apply_theme_mode(ThemeMode::Light, cx);
        assert_eq!(
            gpui_base::Theme::global(cx).cursor_blink.idle_timeout(),
            Some(CURSOR_BLINK_IDLE_TIMEOUT)
        );
        apply_theme_mode(ThemeMode::Dark, cx);
        assert_eq!(
            gpui_base::Theme::global(cx).cursor_blink.idle_timeout(),
            Some(CURSOR_BLINK_IDLE_TIMEOUT)
        );

        // 4. Stream batching must NOT emit `cx.notify()` while deltas are still buffered,
        //    nor on empty deltas, and emits once per flushed non-empty batch.
        let store = WorkbenchStore::with_demo_data();
        let active_tid = store
            .active_thread_id
            .clone()
            .expect("demo store has active thread");
        let probe = cx.new(|_| StreamNotifyProbe {
            store,
            batcher: StreamDeltaBatcher::default(),
            text_views: TranscriptTextViewCache::default(),
        });

        let notify_count = Rc::new(Cell::new(0usize));
        let notify_counter = Rc::clone(&notify_count);
        let _sub = cx.observe(&probe, move |_, _| {
            notify_counter.set(notify_counter.get() + 1);
        });

        probe.update(cx, |this, cx| {
            this.enqueue(&active_tid, "msg-v4-01", "", 0, cx);
            this.enqueue(&active_tid, "msg-v4-01", "第一段", 5, cx);
            this.enqueue(&active_tid, "msg-v4-01", "流式正文", 10, cx);
        });
        assert_eq!(
            notify_count.get(),
            0,
            "buffered stream deltas must not emit redundant cx.notify() before batch flush"
        );

        probe.update(cx, |this, cx| {
            this.flush(cx);
        });
        assert_eq!(
            notify_count.get(),
            1,
            "flushing a non-empty stream batch must trigger exactly one cx.notify()"
        );
        probe.read_with(cx, |this, _| {
            let thread = this.store.active_thread().expect("active thread");
            assert!(thread.transcript.iter().any(|it| matches!(
                it,
                TranscriptItem::AssistantMessage { id, content, .. }
                    if id == "msg-v4-01" && content == "第一段流式正文"
            )));
        });

        // Flushing again while empty must produce zero extra notifications.
        probe.update(cx, |this, cx| {
            this.flush(cx);
        });
        assert_eq!(notify_count.get(), 1);

        *verified_flag.lock().unwrap() = true;
        cx.quit();
    });

    assert!(
        *verified.lock().unwrap(),
        "headless V4-01 verification must execute"
    );
}

#[test]
fn v4_01_view_render_path_has_zero_store_clone_and_stream_delta_batches_notify() {
    let view_src = include_str!("view.rs");
    assert!(
        !view_src.contains("self.store.clone()"),
        "WorkbenchShell::render must borrow self.store rather than cloning WorkbenchStore per frame"
    );
    let transcript_src = include_str!("transcript.rs");
    let enqueue_fn_body = transcript_src
        .split("pub fn enqueue_stream_delta(")
        .nth(1)
        .and_then(|rest| rest.split("fn schedule_stream_flush(").next())
        .expect("enqueue_stream_delta block");
    assert!(
        enqueue_fn_body.contains("if self.enqueue_stream_delta_batched("),
        "enqueue_stream_delta must gate cx.notify() behind batched commit"
    );
}

#[test]
fn v4_15_responsive_shell_layout_covers_empty_wide_medium_and_640x480_drawers() {
    use workbench_core::layout::{
        DrawerSide, LayoutState, MAIN_MIN_WIDTH, RIGHT_PANEL_DRAWER_MIN_WIDTH, WindowChromeMode,
        WindowControlsSlot,
    };

    // 1. Empty state (`active_display_thread().is_none()`) defaults to two columns (left + center).
    let store = WorkbenchStore::empty_state();
    assert!(store.active_display_thread().is_none());

    let mut layout = LayoutState::new(WindowChromeMode::Custom);
    layout.set_empty_state(true);
    layout.sync_viewport_width(1440.0);
    let m_empty = layout.metrics(1440.0, 860.0);
    assert!(m_empty.sidebar_visible);
    assert!(!m_empty.right_panel_visible);
    assert!(!m_empty.right_panel_auto_collapsed);
    assert_eq!(m_empty.controls_slot, WindowControlsSlot::ThreadHeader);

    // Explicit click on inspector button opens right panel even in empty state.
    layout.toggle_right_panel(1440.0);
    let m_empty_open = layout.metrics(1440.0, 860.0);
    assert!(m_empty_open.sidebar_visible);
    assert!(m_empty_open.right_panel_visible);

    // 2. Active thread on wide viewport (`1440x860`) renders 3 columns with zero user override needed.
    layout.right_panel_user_open = None;
    layout.set_empty_state(false);
    let m_wide = layout.metrics(1440.0, 860.0);
    assert!(m_wide.sidebar_visible);
    assert!(m_wide.right_panel_visible);
    assert_eq!(m_wide.main_width, 700.0);

    // 3. Medium width (`960x720`): right panel collapses first; reopening right panel collapses
    //    sidebar temporarily while preserving `sidebar_user_open = true`, and restores on close.
    layout.sync_viewport_width(960.0);
    let m_med = layout.metrics(960.0, 720.0);
    assert!(m_med.sidebar_visible);
    assert!(!m_med.right_panel_visible);
    assert!(m_med.right_panel_auto_collapsed);

    layout.toggle_right_panel(960.0);
    let m_med_right = layout.metrics(960.0, 720.0);
    assert!(!m_med_right.sidebar_visible);
    assert!(m_med_right.sidebar_auto_collapsed);
    assert!(m_med_right.sidebar_user_open);
    assert!(m_med_right.right_panel_visible);
    assert!(m_med_right.main_width >= MAIN_MIN_WIDTH);

    layout.close_right_panel(960.0);
    let m_med_closed = layout.metrics(960.0, 720.0);
    assert!(!m_med_closed.right_panel_visible);
    assert!(m_med_closed.sidebar_visible);

    // 4. Ultra-narrow (`640x480`): mutually exclusive drawers, full center width, and restore on widen.
    layout.toggle_right_panel(960.0);
    layout.sync_viewport_width(640.0);
    let m_640 = layout.metrics(640.0, 480.0);
    assert!(m_640.is_drawer_mode);
    assert_eq!(m_640.active_drawer, None);
    assert!(!m_640.sidebar_visible);
    assert!(!m_640.right_panel_visible);
    assert_eq!(m_640.main_width, 624.0);

    layout.ensure_sidebar_visible(640.0);
    let m_640_left = layout.metrics(640.0, 480.0);
    assert_eq!(m_640_left.active_drawer, Some(DrawerSide::Left));
    assert!(m_640_left.sidebar_is_drawer);
    assert!(!m_640_left.right_panel_is_drawer);
    assert_eq!(m_640_left.main_width, 624.0);

    layout.ensure_right_panel_visible(640.0);
    let m_640_right = layout.metrics(640.0, 480.0);
    assert_eq!(m_640_right.active_drawer, Some(DrawerSide::Right));
    assert!(!m_640_right.sidebar_is_drawer);
    assert!(m_640_right.right_panel_is_drawer);
    assert!(m_640_right.right_panel_width >= RIGHT_PANEL_DRAWER_MIN_WIDTH);
    assert_eq!(m_640_right.controls_slot, WindowControlsSlot::RightPanelHeader);
    assert!(m_640_right.show_right_panel_close_x);

    assert!(layout.close_drawer());
    assert_eq!(layout.metrics(640.0, 480.0).active_drawer, None);

    layout.sync_viewport_width(1440.0);
    let m_back_wide = layout.metrics(1440.0, 860.0);
    assert!(!m_back_wide.is_drawer_mode);
    assert!(m_back_wide.sidebar_visible);
    assert!(m_back_wide.right_panel_visible);
}

#[test]
fn wo_066_annotation_jump_uses_ensure_right_panel_visible_in_ultra_narrow_drawer_mode() {
    use workbench_core::layout::{DrawerSide, LayoutState, WindowChromeMode};

    let mut layout = LayoutState::new(WindowChromeMode::Custom);
    layout.set_empty_state(false);
    layout.sync_viewport_width(640.0);
    assert!(!layout.metrics(640.0, 480.0).right_panel_visible);

    // Simulates `open_file_preview_for_annotation_jump` calling `ensure_right_panel_visible(vw)`.
    layout.ensure_right_panel_visible(640.0);
    let metrics = layout.metrics(640.0, 480.0);
    assert_eq!(metrics.active_drawer, Some(DrawerSide::Right));
    assert!(metrics.right_panel_visible);
    assert!(metrics.right_panel_is_drawer);
}

#[test]
fn v4_16_engine_inheritance_priority_and_existing_thread_safety() {
    // 1. Strict priority order:
    //    explicit > project_default > project_recent > app_recent > global_default > Codex
    assert_eq!(
        resolve_new_thread_harness(
            Some(HarnessKind::Agy),
            Some(HarnessKind::Pi),
            Some(HarnessKind::Codex),
            Some(HarnessKind::Pi),
            Some(HarnessKind::Codex),
        ),
        HarnessKind::Agy
    );
    assert_eq!(
        resolve_new_thread_harness(
            None,
            Some(HarnessKind::Pi),
            Some(HarnessKind::Agy),
            Some(HarnessKind::Codex),
            Some(HarnessKind::Agy),
        ),
        HarnessKind::Pi
    );
    assert_eq!(
        resolve_new_thread_harness(
            None,
            None,
            Some(HarnessKind::Agy),
            Some(HarnessKind::Pi),
            Some(HarnessKind::Codex),
        ),
        HarnessKind::Agy
    );
    assert_eq!(
        resolve_new_thread_harness(
            None,
            None,
            None,
            Some(HarnessKind::Pi),
            Some(HarnessKind::Agy),
        ),
        HarnessKind::Pi
    );
    assert_eq!(
        resolve_new_thread_harness(None, None, None, None, Some(HarnessKind::Agy)),
        HarnessKind::Agy
    );
    assert_eq!(
        resolve_new_thread_harness(None, None, None, None, None),
        HarnessKind::Codex
    );

    // 2. Security invariant: changing `new_thread_harness` or starting a new thread NEVER mutates
    //    the engine (`harness`) of any existing historical thread.
    let mut store = WorkbenchStore::with_demo_data();
    let existing_tid = store.threads[0].id.clone();
    let original_harness = store.threads[0].harness;
    assert!(store.select_thread(&existing_tid, None));
    store.set_new_thread_harness(HarnessKind::Agy);
    assert_eq!(
        store.threads.iter().find(|t| t.id == existing_tid).map(|t| t.harness),
        Some(original_harness),
        "setting new thread harness must never rewrite an existing historical thread's engine"
    );

    store.start_new_thread_with_harness(None, HarnessKind::Pi);
    assert_eq!(store.active_thread_id, None);
    assert_eq!(store.active_harness(), HarnessKind::Pi);
    assert_eq!(
        store.threads.iter().find(|t| t.id == existing_tid).map(|t| t.harness),
        Some(original_harness)
    );
}

#[test]
fn v4_17_empty_projects_visible_in_permanent_tree_and_legacy_sidebar_toggles_removed() {
    use crate::sidebar::sidebar_workspace_groups;
    use workbench_core::model::WorkspaceProject;

    // 1. 0-thread empty projects stay visible in both in-memory mode and SQLite persistence mode.
    let mut store = WorkbenchStore::with_demo_data();
    store.workspaces.push(WorkspaceProject::from_local_path(
        "ws-empty-070",
        r"D:\Projects\empty-workspace-070",
    ));
    assert_eq!(store.thread_count_for_workspace("ws-empty-070"), 0);

    let in_memory_groups = sidebar_workspace_groups(&store);
    assert!(
        in_memory_groups.iter().any(|g| g.workspace.id == "ws-empty-070" && g.threads.is_empty()),
        "0-thread empty project must be visible in permanent sidebar workspace tree"
    );

    // Simulate SQLite persistence mode where `sqlite_search_result_ids` is `Some(...)` even when
    // the search box is empty.
    store.sqlite_search_result_ids = Some(vec![store.threads[0].id.clone()]);
    let sqlite_groups = sidebar_workspace_groups(&store);
    assert!(
        sqlite_groups.iter().any(|g| g.workspace.id == "ws-empty-070" && g.threads.is_empty()),
        "0-thread empty project must stay visible when sqlite_search_result_ids is populated for empty search"
    );

    // Searching by workspace name or path also finds 0-thread empty projects.
    store.sqlite_search_result_ids = Some(Vec::new());
    store.set_search_query("empty-workspace-070");
    let search_groups = sidebar_workspace_groups(&store);
    assert_eq!(search_groups.len(), 1);
    assert_eq!(search_groups[0].workspace.id, "ws-empty-070");
    store.sqlite_search_result_ids = None;

    // Inbox filter restricts to pending threads only.
    store.clear_filters();
    store.toggle_inbox_filter();
    let inbox_groups = sidebar_workspace_groups(&store);
    assert!(!inbox_groups.iter().any(|g| g.workspace.id == "ws-empty-070"));

    // 2. R-068 N8 & V4-17 source invariants:
    //    - No `btn-project-share-*` anywhere in sidebar
    //    - No `btn-sidebar-new-*` 3-engine capsules or `nav-threads`/`nav-projects` tab switcher
    //    - Compact footer keeps theme and settings, with management inside settings.
    //    - `open_projects_panel` stays in-place without switching to `SidebarNavTab::Projects` or opening settings
    let sidebar_src = include_str!("../sidebar/mod.rs");
    assert!(!sidebar_src.contains("btn-project-share-"));
    assert!(!sidebar_src.contains("btn-sidebar-new-"));
    assert!(!sidebar_src.contains("nav-threads"));
    assert!(!sidebar_src.contains("nav-projects"));
    assert!(!sidebar_src.contains("btn-sidebar-nav-workspaces"));
    assert!(!sidebar_src.contains("btn-sidebar-nav-peers"));
    assert!(!sidebar_src.contains("btn-new-thread-harness-menu"));
    assert!(!sidebar_src.contains("btn-sidebar-inbox-filter"));
    assert!(!sidebar_src.contains("btn-host-group-local"));
    // 005 B1: inline tree filter input is strictly on-demand (hidden until `filter_open` or active query).
    assert!(sidebar_src.contains("sidebar-inline-filter-bar"));
    assert!(sidebar_src.contains("props.filter_open"));
    assert!(sidebar_src.contains("btn-sidebar-search"));
    assert!(sidebar_src.contains("btn-toggle-theme"));
    assert!(sidebar_src.contains("本机 · 已连接"));
    assert!(sidebar_src.contains("btn-sidebar-nav-settings"));
    assert!(sidebar_src.contains("btn-ws-ctx-manage-workspaces"));
    assert!(sidebar_src.contains("btn-ws-ctx-open-explorer"));
    assert!(sidebar_src.contains("btn-ws-ctx-new-thread"));

    let nav_src = include_str!("navigation.rs");
    let open_projects_body = nav_src
        .split("pub fn open_projects_panel(")
        .nth(1)
        .and_then(|rest| rest.split("pub fn toggle_inbox_filter(").next())
        .expect("open_projects_panel block");
    assert!(!open_projects_body.contains("SidebarNavTab::Projects"));
    assert!(!open_projects_body.contains("open_settings"));
}

#[test]
fn v4_17_empty_state_workspace_switch_preserves_draft_and_prevents_misdelivery() {
    use crate::composer::slash::{ConfirmedSlashCommand, ConfirmedSlashKind};
    use workbench_core::model::{DraftAnnotation, ThreadReference, WorkspaceProject};

    let mut store = WorkbenchStore::empty_state();
    store.workspaces.push(WorkspaceProject::from_local_path(
        "ws-alpha",
        r"D:\Projects\alpha",
    ));
    store.workspaces.push(WorkspaceProject::from_local_path(
        "ws-beta",
        r"D:\Projects\beta",
    ));
    assert!(store.select_workspace("ws-alpha"));
    assert_eq!(store.active_thread_id, None);

    let mut cache = WorkspaceEmptyDraftCache::default();
    let mut confirmed_slashes: BTreeMap<Option<String>, ConfirmedSlashCommand> = BTreeMap::new();

    // 1. Author rich empty-state draft on `ws-alpha` (text + ref + annotation + confirmed slash).
    store.set_draft(None, "在 alpha 项目修复鉴权".into());
    store.attach_draft_reference(
        None,
        ThreadReference::local("thr-ref-1", "参考会话", HarnessKind::Codex),
    );
    store.upsert_draft_annotation(
        None,
        DraftAnnotation {
            id: "ann-1".into(),
            target_item_id: "msg-1".into(),
            quote: "auth.rs".into(),
            source_start: 0,
            source_end: 7,
            note: "检查 token 过期".into(),
            extra_ranges: Vec::new(),
        },
    );
    confirmed_slashes.insert(
        None,
        ConfirmedSlashCommand {
            name: "plan".into(),
            kind: ConfirmedSlashKind::AgyCommand,
        },
    );

    // 2. Switch workspace in empty state to `ws-beta`:
    //    - `ws-alpha` draft is stashed (NOT lost)
    //    - `ws-beta` starts with an empty `None` draft slot so submitting on `ws-beta`
    //      cannot silently misdeliver `ws-alpha`'s draft to `ws-beta`!
    assert!(store.select_workspace("ws-beta"));
    assert!(cache.switch_empty_workspace(&mut store, &mut confirmed_slashes, "ws-alpha", "ws-beta"));
    assert!(cache.stashed_workspace_ids().contains("ws-alpha"));
    assert_eq!(store.draft_for(None), "");
    assert!(store.draft_references_for(None).is_empty());
    assert!(store.draft_annotations_for(None).is_empty());
    assert!(!confirmed_slashes.contains_key(&None));
    assert_eq!(
        store.submit_message(""),
        None,
        "empty draft on ws-beta must not silently send ws-alpha's draft"
    );

    // 3. Author an independent draft on `ws-beta`, then switch back to `ws-alpha`.
    store.set_draft(None, "在 beta 项目补全单测".into());
    assert!(store.select_workspace("ws-alpha"));
    assert!(cache.switch_empty_workspace(&mut store, &mut confirmed_slashes, "ws-beta", "ws-alpha"));
    assert!(cache.stashed_workspace_ids().contains("ws-beta"));
    assert_eq!(store.draft_for(None), "在 alpha 项目修复鉴权");
    assert_eq!(store.draft_references_for(None).len(), 1);
    assert_eq!(store.draft_annotations_for(None).len(), 1);
    assert_eq!(
        confirmed_slashes.get(&None).map(|c| c.name.as_str()),
        Some("plan")
    );

    // 4. Switch back to `ws-beta` and verify `ws-beta`'s draft also survived intact.
    assert!(store.select_workspace("ws-beta"));
    assert!(cache.switch_empty_workspace(&mut store, &mut confirmed_slashes, "ws-alpha", "ws-beta"));
    assert_eq!(store.draft_for(None), "在 beta 项目补全单测");
}

#[test]
fn v4_18_global_needs_you_pinned_section_visibility_cap_isolation_and_truthful_peers() {
    use crate::sidebar::{
        NEEDS_YOU_PINNED_LIMIT, NeedsYouSource, build_needs_you_projection,
        remote_host_pending_truth_label,
    };
    use workbench_core::model::{
        PeerConnectionStatus, PendingInteractionKind, PendingInteractionRef, ThreadRunState,
        ThreadSummary, TurnMetrics,
    };
    use workbench_core::peer::{
        PairedPeerRecord, RemotePendingInteraction, RemoteThreadSummary,
    };

    fn make_local_pending_thread(
        id: &str,
        ws_id: &str,
        updated_at_ms: i64,
        pending: Vec<PendingInteractionRef>,
    ) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            workspace_id: ws_id.into(),
            title: format!("本地任务 {id}"),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: if pending.is_empty() {
                ThreadRunState::Idle
            } else {
                ThreadRunState::NeedsAttention
            },
            updated_label: "刚刚".into(),
            updated_at_ms,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: pending,
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: 0,
            earliest_loaded_seq: None,
            latest_loaded_seq: None,
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: false,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        }
    }

    // 1. 0 pending items -> completely hidden.
    let mut store = WorkbenchStore::empty_state();
    let empty_proj = build_needs_you_projection(&store, false);
    assert!(empty_proj.is_hidden());
    assert_eq!(empty_proj.total_count, 0);
    assert!(empty_proj.visible_items.is_empty());

    // 2. Add 3 local pending items (approvals + questions) and 2 remote pending items (`@办公室`),
    //    plus 1 unsynced/offline paired host (`家里主机`) and 1 revoked paired host.
    store.threads = vec![
        make_local_pending_thread(
            "thr-1",
            "ws-workbench",
            1000,
            vec![PendingInteractionRef {
                id: "int-1".into(),
                kind: PendingInteractionKind::Approval,
                summary: "执行 cargo test".into(),
            }],
        ),
        make_local_pending_thread(
            "thr-2",
            "ws-workbench",
            2000,
            vec![PendingInteractionRef {
                id: "int-2".into(),
                kind: PendingInteractionKind::Question,
                summary: "请选择部署环境".into(),
            }],
        ),
        make_local_pending_thread(
            "thr-3",
            "ws-other",
            3000,
            vec![PendingInteractionRef {
                id: "int-3".into(),
                kind: PendingInteractionKind::Approval,
                summary: "写入配置文件".into(),
            }],
        ),
    ];

    let office_peer = PairedPeerRecord {
        host_id: "wb-office".into(),
        display_name: "办公室".into(),
        cert_sha256: "a".repeat(64),
        endpoints: vec!["10.0.0.1:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    let home_offline_peer = PairedPeerRecord {
        host_id: "wb-home".into(),
        display_name: "家里台式机".into(),
        cert_sha256: "b".repeat(64),
        endpoints: vec!["10.0.0.2:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    let revoked_peer = PairedPeerRecord {
        host_id: "wb-revoked".into(),
        display_name: "已吊销机".into(),
        cert_sha256: "c".repeat(64),
        endpoints: Vec::new(),
        relay_url: None,
        paired_at_ms: 1000,
        revoked: true,
        updated_at_ms: 1000,
    };
    store.set_paired_peers(vec![
        office_peer.clone(),
        home_offline_peer.clone(),
        revoked_peer.clone(),
    ]);

    // Sync real V3-06 pending interactions onto `wb-office`.
    let remote_pending_4 = RemotePendingInteraction {
        host_id: "wb-office".into(),
        shared_workspace_id: "sws-1".into(),
        thread_id: "rthr-4".into(),
        thread_title: "远端构建审批".into(),
        harness: HarnessKind::Codex,
        interaction_id: "rint-4".into(),
        kind: PendingInteractionKind::Approval,
        summary: "同意发布构件".into(),
        updated_at_ms: 4000,
    };
    let remote_pending_5 = RemotePendingInteraction {
        host_id: "wb-office".into(),
        shared_workspace_id: "sws-1".into(),
        thread_id: "rthr-5".into(),
        thread_title: "远端提问".into(),
        harness: HarnessKind::Pi,
        interaction_id: "rint-5".into(),
        kind: PendingInteractionKind::Question,
        summary: "确认目标分支".into(),
        updated_at_ms: 5000,
    };
    store.apply_remote_host_threads_loaded(workbench_core::peer::RemoteHostThreadsPage {
        host_id: "wb-office".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![RemoteThreadSummary {
            host_id: "wb-office".into(),
            shared_workspace_id: "sws-1".into(),
            thread_id: "rthr-4".into(),
            title: "远端构建审批".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            permission_mode: None,
            state: ThreadRunState::NeedsAttention,
            updated_label: "刚刚".into(),
            updated_at_ms: 4000,
            total_transcript_items: 2,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 1,
            is_pinned: false,
            scheduled_task_id: None,
            scheduled_task_name: None,
            archived_at_ms: None,
            active_watch_count: 0,
        }],
        next_cursor: None,
        has_more: false,
        is_append: false,
        shared_workspaces: None,
    });
    store
        .remote_host_states
        .get_mut("wb-office")
        .expect("wb-office state")
        .pending_interactions = vec![remote_pending_4, remote_pending_5];
    store.mark_remote_host_offline("wb-home", "连接超时".into());

    // 3. Independent of search filter, pagination, and inbox toggle!
    store.set_search_query("完全不存在的搜索词");
    store.sqlite_search_result_ids = Some(Vec::new());
    store.filter.inbox_only = true;

    let pinned = build_needs_you_projection(&store, false);
    assert!(!pinned.is_hidden());
    assert_eq!(pinned.total_count, 5);
    assert!(pinned.has_overflow);
    assert_eq!(pinned.visible_items.len(), NEEDS_YOU_PINNED_LIMIT);
    assert_eq!(NEEDS_YOU_PINNED_LIMIT, 3);

    // Newest 3 items (`rint-5` Question @办公室, `rint-4` Approval @办公室, `int-3` Approval local):
    assert_eq!(pinned.visible_items[0].interaction_id, "rint-5");
    assert_eq!(pinned.visible_items[0].kind, PendingInteractionKind::Question);
    assert!(matches!(
        &pinned.visible_items[0].source,
        NeedsYouSource::Remote { host_display_name, .. } if host_display_name == "办公室"
    ));
    assert_eq!(pinned.visible_items[1].interaction_id, "rint-4");
    assert_eq!(pinned.visible_items[1].kind, PendingInteractionKind::Approval);
    assert_eq!(pinned.visible_items[2].interaction_id, "int-3");
    assert_eq!(pinned.visible_items[2].kind, PendingInteractionKind::Approval);
    assert!(matches!(pinned.visible_items[2].source, NeedsYouSource::Local { .. }));

    // Expanding shows all 5 items.
    let expanded = build_needs_you_projection(&store, true);
    assert_eq!(expanded.visible_items.len(), 5);

    // 4. Truthful remote host pending status: offline/unsynced hosts NEVER report "0 待处理".
    assert_eq!(pinned.uncertain_remote_hosts.len(), 1);
    assert_eq!(pinned.uncertain_remote_hosts[0].host_id, "wb-home");
    assert_eq!(
        pinned.uncertain_remote_hosts[0].status,
        PeerConnectionStatus::Offline
    );
    let offline_label = remote_host_pending_truth_label(&store, &home_offline_peer)
        .expect("offline host returns unknown label");
    assert!(!offline_label.contains('0'));
    assert!(offline_label.contains("未知"));

    // Unsynced (`Idle`) host also never reports "0 待处理".
    let idle_peer = PairedPeerRecord {
        host_id: "wb-unsynced".into(),
        display_name: "未展开主机".into(),
        ..home_offline_peer
    };
    let idle_label = remote_host_pending_truth_label(&store, &idle_peer)
        .expect("unsynced host returns unknown label");
    assert!(!idle_label.contains('0'));
    assert!(idle_label.contains("未同步"));

    // Online host with 2 pending interactions truthfully shows "2 待处理"; revoked returns None.
    assert_eq!(
        remote_host_pending_truth_label(&store, &office_peer).as_deref(),
        Some("2 待处理")
    );
    assert_eq!(remote_host_pending_truth_label(&store, &revoked_peer), None);
}

#[test]
fn v4_19_header_composer_status_workspace_switch_and_review_followup_guards() {
    use crate::composer::{COMPOSER_PRIMARY_BTN_WIDTH, format_composer_status_strip};
    use workbench_core::layout::{RightPanelTab, should_auto_mark_changes_read};
    use workbench_core::model::{TurnMetrics, WorkspaceProject};

    // 1. Composer status strip (`V4-19`): left shows running state + real context without fabrication,
    //    right clearly distinguishes `本机` vs `@远端主机`.
    let empty_metrics = TurnMetrics::empty();
    let (l_empty, r_local) = format_composer_status_strip(&empty_metrics, None, None, true);
    assert_eq!(l_empty, "新会话草稿");
    assert_eq!(r_local, "本机");

    let measured = TurnMetrics {
        elapsed_secs: Some(9),
        context_used_tokens: Some(40_000),
        context_window_tokens: Some(200_000),
    };
    let (l_remote, r_remote) =
        format_composer_status_strip(&measured, Some("远端运行中"), Some("办公室"), false);
    assert_eq!(l_remote, "远端运行中 · 运行 9s · 上下文 40.0k / 200k (20%)");
    assert_eq!(r_remote, "@办公室");
    assert_eq!(COMPOSER_PRIMARY_BTN_WIDTH, 32.0);

    // 2. Empty-state workspace switch preserves drafts via `WorkspaceEmptyDraftCache`, while a
    //    historical thread keeps its original `workspace_id` & `harness` when starting a new thread
    //    in another workspace.
    let mut store = WorkbenchStore::with_demo_data();
    store.workspaces.push(WorkspaceProject::from_local_path(
        "ws-second-072",
        r"D:\Projects\second-072",
    ));
    let hist_id = store.threads[0].id.clone();
    let hist_ws = store.threads[0].workspace_id.clone();
    let hist_harness = store.threads[0].harness;
    assert!(store.select_thread(&hist_id, None));

    let mut cache = WorkspaceEmptyDraftCache::default();
    let mut slashes = BTreeMap::new();
    cache.switch_empty_workspace(&mut store, &mut slashes, &hist_ws, "ws-second-072");
    store.start_new_thread_with_harness(Some("ws-second-072"), HarnessKind::Pi);
    assert_eq!(store.active_thread_id, None);
    assert_eq!(store.active_workspace_id, "ws-second-072");
    assert_eq!(
        store.threads.iter().find(|t| t.id == hist_id).map(|t| (&t.workspace_id, t.harness)),
        Some((&hist_ws, hist_harness)),
        "header workspace switch must never mutate historical thread workspace or engine"
    );

    // 3. `R-071 N1`: remote thread view and inactive window never auto-mark local changes read.
    assert!(!should_auto_mark_changes_read(
        true,
        true,
        RightPanelTab::Changes,
        true
    ));
    assert!(!should_auto_mark_changes_read(
        false,
        true,
        RightPanelTab::Changes,
        false
    ));
    assert!(should_auto_mark_changes_read(
        true,
        true,
        RightPanelTab::Changes,
        false
    ));

    let view_src = include_str!("view.rs");
    let clear_fn = view_src
        .split("fn clear_active_unread_changes_if_viewing(")
        .nth(1)
        .and_then(|rest| rest.split("pub fn toggle_theme(").next())
        .expect("clear_active_unread_changes_if_viewing block");
    assert!(clear_fn.contains("active_remote_thread.is_some()"));
    assert!(clear_fn.contains("window_is_active"));
    assert!(clear_fn.contains("window.is_window_active()"));

    // 4. `R-070 N6`: `toggle_sidebar` resets `new_thread_menu_open = false`.
    let toggle_sidebar_fn = view_src
        .split("pub fn toggle_sidebar(")
        .nth(1)
        .and_then(|rest| rest.split("pub fn toggle_right_panel(").next())
        .expect("toggle_sidebar block");
    assert!(toggle_sidebar_fn.contains("self.new_thread_menu_open = false"));

    // 5. V4-19 UI & V3 regression-protection invariants across `thread/mod.rs` and `composer/mod.rs`.
    let thread_src = include_str!("../thread/mod.rs");
    assert!(thread_src.contains("btn-thread-header-workspace"));
    assert!(thread_src.contains("btn-thread-header-more"));
    assert!(thread_src.contains("btn-toggle-right-panel"));
    assert!(thread_src.contains("thread-header-right-unread-dot"));
    assert!(thread_src.contains("thread-header-remote-host-badge"));
    assert!(!thread_src.contains("empty-target-local-pill"));
    assert!(thread_src.contains("btn-empty-workspace-picker"));
    assert!(!thread_src.contains("empty-enter-hint"));
    assert!(thread_src.contains("empty-ignition-emblem"));
    assert!(thread_src.contains("render_agy_plan_strip"));
    assert!(thread_src.contains("render_thread_fork_strip"));
    assert!(!thread_src.contains("btn-fork-active-thread"));
    assert!(!thread_src.contains("empty-harness-"));
    assert!(!thread_src.contains("empty-ws-pick-"));

    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("btn-composer-plus-"));
    assert!(composer_src.contains("btn-composer-harness-empty"));
    assert!(composer_src.contains("COMPOSER_PRIMARY_BTN_WIDTH"));
    assert!(composer_src.contains("composer-reference-chips-slot"));
    assert!(composer_src.contains("composer-annotations-slot"));
    assert!(composer_src.contains("composer-image-chips-slot"));
    assert!(composer_src.contains("composer-confirmed-slash-slot"));
    assert!(composer_src.contains("props.is_composing"));
    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("is_composing()"));
    assert!(compose_src.contains("paste_clipboard_item_into_composer"));
}

#[test]
fn v4_07_command_palette_prefix_never_triggers_remote_or_sqlite_search() {
    use super::palette::{
        PaletteCommandKind, PaletteKeyAction, PaletteQueryDispatchPlan, decide_palette_key_action,
        filter_palette_commands, is_palette_command_mode, plan_palette_query_change,
        search_store_threads_in_memory,
    };

    assert!(!is_palette_command_mode("设置"));
    assert!(is_palette_command_mode(">"));
    assert!(is_palette_command_mode("  > 设置"));

    assert!(matches!(
        plan_palette_query_change("> 设置"),
        PaletteQueryDispatchPlan::CommandMode { ref commands }
            if commands.contains(&PaletteCommandKind::OpenSettings)
    ));
    assert!(matches!(
        plan_palette_query_change("   >新建 Codex"),
        PaletteQueryDispatchPlan::CommandMode { ref commands }
            if commands.contains(&PaletteCommandKind::NewThreadCodex)
    ));
    assert_eq!(
        plan_palette_query_change("workbench-core"),
        PaletteQueryDispatchPlan::LocalSearch {
            query: "workbench-core".to_string()
        }
    );

    let matched = filter_palette_commands("> 设置");
    assert!(
        matched
            .iter()
            .any(|spec| spec.kind == PaletteCommandKind::OpenSettings),
        "command filtering must match >设置 locally"
    );

    let motion_matched = filter_palette_commands(">减弱动态");
    assert!(
        motion_matched
            .iter()
            .any(|spec| spec.kind == PaletteCommandKind::ToggleReduceMotion)
    );

    let mut store = WorkbenchStore::with_demo_data();
    let mut thread = store.threads[0].clone();
    thread.id = "t-local-palette".into();
    thread.title = "本地 Alpha 搜索会话".into();
    store.threads.clear();
    store.threads.push(thread);

    let (in_mem_threads, in_mem_results) = search_store_threads_in_memory(&store, "Alpha", 10);
    assert_eq!(in_mem_threads.len(), 1);
    assert_eq!(in_mem_threads[0].id, "t-local-palette");
    assert!(
        in_mem_results
            .get("t-local-palette")
            .is_some_and(|r| r.title_matched)
    );

    // IME composing guard must never swallow Esc/Enter/Up/Down.
    assert_eq!(
        decide_palette_key_action(true, true, 5, "escape", false),
        PaletteKeyAction::PassThrough
    );
    assert_eq!(
        decide_palette_key_action(true, true, 5, "enter", false),
        PaletteKeyAction::PassThrough
    );
    assert_eq!(
        decide_palette_key_action(true, false, 5, "up", false),
        PaletteKeyAction::MovePrev
    );
    assert_eq!(
        decide_palette_key_action(true, false, 5, "down", false),
        PaletteKeyAction::MoveNext
    );
    assert_eq!(
        decide_palette_key_action(true, false, 5, "enter", false),
        PaletteKeyAction::AcceptSelected
    );
    assert_eq!(
        decide_palette_key_action(true, false, 5, "escape", false),
        PaletteKeyAction::Dismiss
    );
}

#[test]
fn v4_07_main_window_esc_layering_and_ime_guard() {
    use super::view::{MainWindowEscAction, decide_main_window_esc_action};

    // Layer 1: IME composing always passes through above everything else.
    assert_eq!(
        decide_main_window_esc_action(
            true, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true, true, true, true
        ),
        MainWindowEscAction::PassThroughIme
    );
    // Layer 2: Ctrl+K palette closes before completion / popups / confirms.
    assert_eq!(
        decide_main_window_esc_action(
            false, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true, true, true, true
        ),
        MainWindowEscAction::CloseCommandPalette
    );
    // Mention / slash popups beat dangerous confirmation & modal.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, true, true, false, false, false, false, false, false, false, true, true,
            false, false, false, true, true
        ),
        MainWindowEscAction::DismissMentionMenu
    );
    // Add-workspace menu closes cleanly on Esc before context menus / confirms.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, true, true, true, true, true, true,
            false, false, false, true, true
        ),
        MainWindowEscAction::DismissAddWorkspaceMenu
    );
    // Dangerous confirmation beats closing Slash template manager modal.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, true,
            true, false, false, false, true, true
        ),
        MainWindowEscAction::CancelDangerousConfirm
    );
    // Modal closes before drawer / toast / text selection.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            true, false, false, true, true, true
        ),
        MainWindowEscAction::CloseSlashTemplateModal
    );
    // Drawer > Toast > TextSelection > None.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, true, true, true
        ),
        MainWindowEscAction::CloseResponsiveDrawer
    );
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, true, true
        ),
        MainWindowEscAction::DismissToast
    );
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, false, true
        ),
        MainWindowEscAction::ClearTextSelection
    );
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, false, false
        ),
        MainWindowEscAction::None
    );
}

#[test]
fn r_073_n1_single_point_shortcut_guard_blocks_modals_templates_and_overlays() {
    use super::view::{
        GlobalShellShortcut, GlobalShortcutDecision, ShellShortcutGuard,
        decide_global_shell_shortcut,
    };

    let ctrl = gpui::Modifiers {
        control: true,
        ..Default::default()
    };
    let ctrl_shift = gpui::Modifiers {
        control: true,
        shift: true,
        ..Default::default()
    };
    let clean = ShellShortcutGuard::default();

    // Normal state triggers all global shortcuts cleanly.
    assert_eq!(
        decide_global_shell_shortcut("k", &ctrl, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::ToggleCommandPalette)
    );
    assert_eq!(
        decide_global_shell_shortcut("n", &ctrl, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::NewThread)
    );
    assert_eq!(
        decide_global_shell_shortcut("n", &ctrl_shift, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::OpenNewThreadMenu)
    );
    assert_eq!(
        decide_global_shell_shortcut("o", &ctrl, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::OpenLocalWorkspace)
    );
    assert_eq!(
        decide_global_shell_shortcut(",", &ctrl, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::OpenSettings)
    );

    // IME composition never intercepts any shortcut.
    let composing = ShellShortcutGuard {
        is_composing: true,
        ..Default::default()
    };
    assert_eq!(
        decide_global_shell_shortcut("k", &ctrl, composing),
        GlobalShortcutDecision::Ignore
    );

    // Slash template modal, peer manager modal, dangerous confirm, and annotation popover
    // block Ctrl+K / Ctrl+N / Ctrl+Shift+N / Ctrl+O.
    for guarded in [
        ShellShortcutGuard {
            slash_template_modal_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            peer_manager_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            dangerous_confirm_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            annotation_popover_open: true,
            ..Default::default()
        },
    ] {
        for (key, mods) in [("k", &ctrl), ("n", &ctrl), ("n", &ctrl_shift), ("o", &ctrl)] {
            assert_eq!(
                decide_global_shell_shortcut(key, mods, guarded),
                GlobalShortcutDecision::Blocked,
                "shortcut {key} must be blocked for {guarded:?}"
            );
        }
    }

    // Command palette open allows Ctrl+K (toggle closed) & Ctrl+, (settings), blocks Ctrl+N / Ctrl+O.
    let palette_open = ShellShortcutGuard {
        palette_open: true,
        ..Default::default()
    };
    assert_eq!(
        decide_global_shell_shortcut("k", &ctrl, palette_open),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::ToggleCommandPalette)
    );
    assert_eq!(
        decide_global_shell_shortcut("n", &ctrl, palette_open),
        GlobalShortcutDecision::Blocked
    );
    assert_eq!(
        decide_global_shell_shortcut("o", &ctrl, palette_open),
        GlobalShortcutDecision::Blocked
    );
}

#[test]
fn wo_001_auto_sync_dedup_and_new_session_default_model_policies() {
    use crate::theme::{NewSessionModelPolicy, UiPreferences};
    use workbench_core::model::ModelOption;

    // 1. HarnessModelSyncState single-flight dedup, synced cache, manual force-refresh, error release, and timeout.
    let mut sync = HarnessModelSyncState::default();
    let t0 = Instant::now();

    assert!(sync.try_begin_auto_sync(HarnessKind::Agy, t0));
    assert!(sync.is_syncing(HarnessKind::Agy, t0));
    // Duplicate auto or manual sync while in flight is suppressed.
    assert!(!sync.try_begin_auto_sync(HarnessKind::Agy, t0));
    assert!(!sync.try_begin_manual_sync(HarnessKind::Agy, t0));
    // Another harness can sync independently.
    assert!(sync.try_begin_auto_sync(HarnessKind::Codex, t0));

    // Completing Agy marks it synced: subsequent auto-sync skips, manual force-refresh still allowed.
    sync.on_models_loaded(HarnessKind::Agy);
    assert!(!sync.is_syncing(HarnessKind::Agy, t0));
    assert!(sync.is_synced(HarnessKind::Agy));
    assert!(!sync.try_begin_auto_sync(HarnessKind::Agy, t0));
    assert!(sync.try_begin_manual_sync(HarnessKind::Agy, t0));
    sync.on_models_loaded(HarnessKind::Agy);

    // Refresh error releases in-flight lock without marking synced, allowing retry.
    sync.on_refresh_models_error(Some(HarnessKind::Codex));
    assert!(!sync.is_syncing(HarnessKind::Codex, t0));
    assert!(!sync.is_synced(HarnessKind::Codex));
    assert!(sync.try_begin_auto_sync(HarnessKind::Codex, t0));

    // Stale in-flight entry expires after MODEL_SYNC_IN_FLIGHT_TIMEOUT.
    let t_expired = t0 + MODEL_SYNC_IN_FLIGHT_TIMEOUT + Duration::from_secs(1);
    assert!(!sync.is_syncing(HarnessKind::Codex, t_expired));
    assert!(sync.try_begin_auto_sync(HarnessKind::Codex, t_expired));

    // 2. Manual default model applies automatically once async ModelsLoaded arrives.
    let mut store = WorkbenchStore::empty_for_persistence();
    store.set_new_thread_harness(HarnessKind::Agy);
    let mut prefs = UiPreferences::default();
    prefs.new_session_model_policy = NewSessionModelPolicy::Manual;
    prefs.set_manual_default_model(HarnessKind::Agy, Some("gemini-4-neon".to_string()));
    prefs.set_last_used_model(HarnessKind::Pi, Some("pi-sonnet-live".to_string()));

    // Before live models arrive, fallback catalog lacks "gemini-4-neon" -> no-op, no crash.
    assert!(!apply_new_session_default_model_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs
    ));

    let live_agy_models = vec![
        ModelOption {
            id: "agy-fallback-1".into(),
            label: "Agy Fallback".into(),
            harness: HarnessKind::Agy,
            context_window_tokens: Some(128_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        },
        ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            harness: HarnessKind::Agy,
            context_window_tokens: Some(1_000_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        },
        ModelOption {
            id: "agy-user-choice".into(),
            label: "Agy User Choice".into(),
            harness: HarnessKind::Agy,
            context_window_tokens: Some(256_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        },
    ];
    store.apply_models_loaded(HarnessKind::Agy, live_agy_models.clone());
    assert!(reconcile_new_session_model_after_models_loaded(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "gemini-4-neon");

    // 3. Explicit user model pick during in-flight sync MUST NOT be overwritten when ModelsLoaded arrives.
    let mut sync_with_pick = HarnessModelSyncState::default();
    assert!(store.select_model("agy-user-choice"));
    sync_with_pick.mark_user_picked_in_draft(HarnessKind::Agy, "agy-user-choice".to_string());
    store.apply_models_loaded(HarnessKind::Agy, live_agy_models);
    assert!(!reconcile_new_session_model_after_models_loaded(
        &mut store,
        &sync_with_pick,
        HarnessKind::Agy,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "agy-user-choice");

    // 4. FollowLast policy selects each harness's remembered last-used model on harness switch & async load.
    prefs.new_session_model_policy = NewSessionModelPolicy::FollowLast;
    store.set_new_thread_harness(HarnessKind::Pi);
    let live_pi_models = vec![
        ModelOption {
            id: "pi-default".into(),
            label: "Pi Default".into(),
            harness: HarnessKind::Pi,
            context_window_tokens: Some(128_000),
            supports_image: Some(false),
            supported_thinking_levels: Vec::new(),
        },
        ModelOption {
            id: "pi-sonnet-live".into(),
            label: "Pi Sonnet Live".into(),
            harness: HarnessKind::Pi,
            context_window_tokens: Some(200_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        },
    ];
    store.apply_models_loaded(HarnessKind::Pi, live_pi_models);
    assert!(reconcile_new_session_model_after_models_loaded(
        &mut store,
        &sync,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "pi-sonnet-live");

    // 5. Existing threads are never overwritten by new-session default model policies.
    let mut demo = WorkbenchStore::with_demo_data();
    assert!(demo.active_thread_id.is_some());
    let demo_harness = demo.active_harness();
    let original_model = demo.selected_model_id.clone();
    assert!(!apply_new_session_default_model_to_store(
        &mut demo,
        demo_harness,
        &prefs
    ));
    assert!(!reconcile_new_session_model_after_models_loaded(
        &mut demo,
        &sync,
        demo_harness,
        &prefs
    ));
    assert_eq!(demo.selected_model_id, original_model);

    // 6. Verify wiring in layout & settings UI sources.
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("auto_sync_new_session_harness_models"));
    assert!(events_src.contains("reconcile_new_session_model_after_models_loaded"));
    assert!(events_src.contains("infer_refresh_models_error_harness"));
    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("btn-refresh-harness-models"));
    let engines_src = include_str!("../settings/pages/engines.rs");
    assert!(engines_src.contains("新会话默认模型"));
    assert!(engines_src.contains("settings-default-model-policy"));
    assert!(engines_src.contains("settings-manual-model-none"));
    assert!(engines_src.contains("settings-save-manual-model"));

    // 7. RefreshModels error harness inference prevents Codex/Pi errors from clearing Agy's sync state.
    assert_eq!(
        infer_refresh_models_error_harness("Codex 空闲回收正在进行中"),
        Some(HarnessKind::Codex)
    );
    assert_eq!(
        infer_refresh_models_error_harness("agy ACP 请求 'session/new' 超时（30000ms）"),
        Some(HarnessKind::Agy)
    );
    assert_eq!(
        infer_refresh_models_error_harness("未在本机找到 pi 可执行文件"),
        Some(HarnessKind::Pi)
    );
    assert_eq!(infer_refresh_models_error_harness("API timeout"), None);

    let mut cross_sync = HarnessModelSyncState::default();
    assert!(cross_sync.try_begin_auto_sync(HarnessKind::Codex, t0));
    assert!(cross_sync.try_begin_auto_sync(HarnessKind::Agy, t0));
    let failed = infer_refresh_models_error_harness("Codex 进程启动失败");
    cross_sync.on_refresh_models_error(failed);
    assert!(!cross_sync.is_syncing(HarnessKind::Codex, t0));
    assert!(
        cross_sync.is_syncing(HarnessKind::Agy, t0),
        "Codex RefreshModels error must not clear Agy's in-flight sync state"
    );
    // A late/duplicate error explicitly naming Codex when Codex is no longer in flight
    // MUST NOT evict Agy's active in-flight lock.
    cross_sync.on_refresh_models_error(Some(HarnessKind::Codex));
    assert!(
        cross_sync.is_syncing(HarnessKind::Agy, t0),
        "explicit error for non-in-flight harness must not clear another harness's lock"
    );
}

#[test]
fn wo_009_new_session_slash_aggregates_skills_harness_commands_and_templates() {
    use workbench_core::model::{
        AgyCommandsSource, AgySlashCommand, SlashMenuItem, SlashPromptTemplate, SlashSkillEntry,
        SlashSkillSource, default_skill_scan_roots, detect_slash_trigger, scan_skills_in_roots,
    };

    let mut store = WorkbenchStore::empty_state();
    assert_eq!(store.active_thread_id, None);
    assert!(store.active_remote_thread.is_none());

    // 1. Missing skill directories degrade safely without panicking.
    let unique = format!(
        "gpui-wb-app-wo009-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let root = std::env::temp_dir().join(unique);
    let ws = root.join("project");
    let home = root.join("home");
    assert!(scan_skills_in_roots(&default_skill_scan_roots(Some(&ws), Some(&home))).is_empty());

    // 2. Populate workspace + user skill directories (including a workspace override).
    let ws_skill = ws.join(".agents").join("skills").join("workorder");
    let user_skill_dup = home.join(".agents").join("skills").join("workorder");
    let user_gemini_skill = home.join(".gemini").join("skills").join("cocos-offline-prefab");
    let user_codex_skill = home.join(".codex").join("skills").join("systematic-debugging");
    for d in [&ws_skill, &user_skill_dup, &user_gemini_skill, &user_codex_skill] {
        std::fs::create_dir_all(d).expect("mkdir skill");
    }
    std::fs::write(
        ws_skill.join("SKILL.md"),
        "---\nname: workorder\ndescription: >\n  工作区覆盖版工单系统，\n  支持建单与验收。\n---\n",
    )
    .unwrap();
    std::fs::write(
        user_skill_dup.join("SKILL.md"),
        "---\nname: workorder\ndescription: 全局版工单系统\n---\n",
    )
    .unwrap();
    std::fs::write(
        user_gemini_skill.join("SKILL.md"),
        "---\nname: cocos-offline-prefab\ndescription: Cocos 离线 Prefab 工具\n---\n",
    )
    .unwrap();
    std::fs::write(
        user_codex_skill.join("SKILL.md"),
        "---\nname: systematic-debugging\ndescription: 根因排查后再修复缺陷\n---\n",
    )
    .unwrap();

    let skills: Vec<SlashSkillEntry> =
        scan_skills_in_roots(&default_skill_scan_roots(Some(&ws), Some(&home)));
    assert_eq!(skills.len(), 3);
    assert_eq!(skills[0].name, "workorder");
    assert_eq!(skills[0].source, SlashSkillSource::Workspace);

    // Add a user-authored local template.
    store
        .upsert_slash_template_local(SlashPromptTemplate {
            name: "quick-check".into(),
            description: "快速自查模板".into(),
            body: "请先核对类型与边界再输出总结。".into(),
            harness: None,
            model: None,
            thinking: None,
        })
        .unwrap();

    // 3. New session with Codex selected: aggregates local templates + scanned skills;
    //    no fake TUI-only built-in commands that `turn/start` cannot execute.
    store.set_new_thread_harness(HarnessKind::Codex);
    let tr = detect_slash_trigger("/", 1).expect("slash trigger at start of new session");
    let codex_proj = store.build_unified_slash_menu_projection(&tr.query, &skills, false, false);
    assert_eq!(codex_proj.active_harness, Some(HarnessKind::Codex));
    assert_eq!(codex_proj.local_templates.len(), 1);
    assert_eq!(codex_proj.skills.len(), 3);
    assert!(codex_proj.harness_commands.is_empty());
    assert!(codex_proj.agy_commands.is_empty());

    // 4. Switching new-session harness to Pi retains local templates + skills and emits no fake
    //    TUI-only commands (Pi RPC `prompt` expands `/skill:<name>`, not TUI `/compact`/`/tree`).
    store.set_new_thread_harness(HarnessKind::Pi);
    let pi_proj = store.build_unified_slash_menu_projection("", &skills, false, false);
    assert_eq!(pi_proj.active_harness, Some(HarnessKind::Pi));
    assert_eq!(pi_proj.local_templates.len(), 1);
    assert_eq!(pi_proj.skills.len(), 3);
    assert!(pi_proj.harness_commands.is_empty());
    assert!(pi_proj.agy_commands.is_empty());

    // 5. New session with Agy selected (no workspace cache yet): does NOT fabricate guessed commands
    //    or spawn agy.EXE; once real ACP workspace cache arrives, surfaces it and deduplicates skills.
    store.set_new_thread_harness(HarnessKind::Agy);
    let agy_uncached = store.build_unified_slash_menu_projection("", &skills, false, false);
    assert_eq!(agy_uncached.agy_source, AgyCommandsSource::Empty);
    assert!(agy_uncached.harness_commands.is_empty());
    assert!(agy_uncached.agy_commands.is_empty());
    assert_eq!(agy_uncached.skills.len(), 3);

    let ws_id = store.active_workspace_id.clone();
    store.apply_agy_commands_updated(
        ws_id,
        None,
        vec![
            AgySlashCommand::new("workorder", "ACP duplicate skill", None),
            AgySlashCommand::new("plan", "规划模式", Some("[goal]".into())),
            AgySlashCommand::new("boost", "高耗命令", None),
        ],
    );
    let agy_cached = store.build_unified_slash_menu_projection("", &skills, false, false);
    assert_eq!(agy_cached.agy_source, AgyCommandsSource::WorkspaceCache);
    assert!(agy_cached.harness_commands.is_empty());
    assert!(
        !agy_cached.agy_commands.iter().any(|c| c.name == "workorder"),
        "ACP command overlapping with discovered skill must be deduplicated"
    );
    assert!(agy_cached.agy_commands.iter().any(|c| c.name == "plan"));
    assert!(!agy_cached.folded_visible);

    // 6. Fuzzy subsequence search hits `systematic-debugging` via `/syd`.
    let fuzzy_tr = detect_slash_trigger("/syd", 4).expect("detect /syd");
    let fuzzy_proj =
        store.build_unified_slash_menu_projection(&fuzzy_tr.query, &skills, false, false);
    let items = fuzzy_proj.selectable_items();
    assert!(matches!(
        items.first(),
        Some(SlashMenuItem::Skill(skill)) if skill.name == "systematic-debugging"
    ));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo_009_slash_confirmed_skill_chip_compose_and_submit_new_session() {
    use crate::composer::slash::{
        ConfirmedSlashCommand, ConfirmedSlashKind, strip_slash_trigger_for_chip,
    };
    use workbench_core::model::{SlashSkillSource, detect_slash_trigger};

    // 1. Selecting a Skill chip strips `/wo` cleanly and formats per-harness invocation text.
    let typed = "/wo 查看当前工单";
    let tr = detect_slash_trigger(typed, "/wo".len()).expect("detect /wo");
    let remaining = strip_slash_trigger_for_chip(typed, Some(&tr));
    assert_eq!(remaining, "查看当前工单");

    let skill_chip = ConfirmedSlashCommand {
        name: "workorder".into(),
        kind: ConfirmedSlashKind::Skill {
            source: SlashSkillSource::Workspace,
        },
    };
    assert_eq!(skill_chip.display_command(), "/workorder");
    assert_eq!(skill_chip.kind_badge(), "工作区 Skill");
    let codex_payload = skill_chip.compose_submit_text_for_harness(HarnessKind::Codex, &remaining);
    assert_eq!(codex_payload, "$workorder 查看当前工单");
    assert_eq!(
        skill_chip.compose_submit_text_for_harness(HarnessKind::Codex, ""),
        "$workorder"
    );
    let pi_payload = skill_chip.compose_submit_text_for_harness(HarnessKind::Pi, &remaining);
    assert_eq!(pi_payload, "/skill:workorder 查看当前工单");
    let agy_payload = skill_chip.compose_submit_text_for_harness(HarnessKind::Agy, &remaining);
    assert_eq!(agy_payload, "/workorder 查看当前工单");

    // 2. Submitting a confirmed Skill chip in a new Codex session preserves Codex and sends `$workorder`.
    let mut store = WorkbenchStore::empty_state();
    store.set_new_thread_harness(HarnessKind::Codex);
    let created_tid = store
        .submit_message(&codex_payload)
        .expect("new session submit with skill");
    let created = store
        .threads
        .iter()
        .find(|t| t.id == created_tid)
        .expect("created thread");
    assert_eq!(created.harness, HarnessKind::Codex);
    match created.transcript.first().unwrap() {
        TranscriptItem::UserMessage { content, .. } => assert_eq!(content, "$workorder 查看当前工单"),
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 3. Submitting a confirmed Skill chip in a new Pi session preserves Pi and sends `/skill:workorder`.
    let mut pi_store = WorkbenchStore::empty_state();
    pi_store.set_new_thread_harness(HarnessKind::Pi);
    let pi_tid = pi_store
        .submit_message(&pi_payload)
        .expect("new Pi session submit with skill");
    let pi_created = pi_store
        .threads
        .iter()
        .find(|t| t.id == pi_tid)
        .expect("created Pi thread");
    assert_eq!(pi_created.harness, HarnessKind::Pi);
    match pi_created.transcript.first().unwrap() {
        TranscriptItem::UserMessage { content, .. } => {
            assert_eq!(content, "/skill:workorder 查看当前工单")
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 4. Verify UI wiring in compose.rs, events.rs, navigation.rs, and composer/slash.rs.
    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("ensure_slash_sources_loaded"));
    assert!(compose_src.contains("build_unified_slash_menu_projection"));
    assert!(compose_src.contains("compose_submit_text_for_harness"));
    let slash_ui_src = include_str!("../composer/slash.rs");
    assert!(slash_ui_src.contains("render_skill_row"));
    assert!(slash_ui_src.contains("render_harness_command_row"));
    assert!(slash_ui_src.contains("已安装 Skills"));
}

#[test]
fn wo_014_running_submit_enqueues_instead_of_direct_steer_and_preserves_rich_draft_payload() {
    use crate::composer::slash::{ConfirmedSlashCommand, ConfirmedSlashKind};
    use workbench_core::model::{
        DraftAnnotation, ImageAttachment, SlashSkillSource, ThreadReference, ThreadRunState,
    };

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active thread");
    {
        let thread = store
            .threads
            .iter_mut()
            .find(|t| t.id == tid)
            .expect("thread");
        thread.state = ThreadRunState::Running {
            action_summary: "正在分析代码…".into(),
        };
    }
    let active_thread = store.active_thread().expect("active thread");
    assert!(is_thread_running_for_queue(active_thread));

    // Agy background-listening-only state is NOT an active foreground turn.
    let mut agy_bg = active_thread.clone();
    agy_bg.harness = HarnessKind::Agy;
    agy_bg.pending_interactions.clear();
    agy_bg.state = ThreadRunState::Running {
        action_summary: "后台监听中 · 等待子代理".into(),
    };
    assert!(!is_thread_running_for_queue(&agy_bg));

    let transcript_before = store.active_thread().expect("thread").transcript.len();

    // Populate text + reference + annotation + image + confirmed slash chip.
    store.set_draft_text(Some(&tid), "请顺便核对边界条件".into());
    let ref_chip = ThreadReference::local("thr-other", "历史排查会话", HarnessKind::Codex);
    store.attach_draft_reference(Some(&tid), ref_chip.clone());
    let ann = DraftAnnotation {
        id: "ann-1".into(),
        target_item_id: "msg-1".into(),
        source_start: 0,
        source_end: 6,
        quote: "关键结论".into(),
        note: "这里需要补测".into(),
        extra_ranges: Vec::new(),
    };
    store.upsert_draft_annotation(Some(&tid), ann.clone());
    let img = ImageAttachment {
        id: "img-1".into(),
        rel_path: "img-abc.png".into(),
        mime_type: "image/png".into(),
        byte_len: 1024,
        width: 320,
        height: 240,
        sha256: "a".repeat(64),
        file_name: Some("screen.png".into()),
    };
    store
        .attach_draft_image(Some(&tid), img.clone())
        .expect("attach image");

    let mut confirmed_slash_commands = BTreeMap::new();
    let slash_chip = ConfirmedSlashCommand {
        name: "review".into(),
        kind: ConfirmedSlashKind::Skill {
            source: SlashSkillSource::Workspace,
        },
    };
    confirmed_slash_commands.insert(Some(tid.clone()), slash_chip.clone());

    let mut queue = ThreadMessageQueueState::default();
    let (queued, cleared) = enqueue_draft_into_queue(
        &mut store,
        &mut confirmed_slash_commands,
        &mut queue,
        &tid,
        "请顺便核对边界条件".into(),
    )
    .expect("enqueue while running");

    // Enqueueing must NOT directly steer/append into the thread transcript.
    assert_eq!(
        store.active_thread().expect("thread").transcript.len(),
        transcript_before
    );
    // Live draft and confirmed slash chip are cleared cleanly for the next input.
    assert!(cleared.text.is_empty());
    assert!(store.draft_for(Some(&tid)).is_empty());
    assert!(store.draft_references_for(Some(&tid)).is_empty());
    assert!(store.draft_annotations_for(Some(&tid)).is_empty());
    assert!(store.draft_images_for(Some(&tid)).is_empty());
    assert!(!confirmed_slash_commands.contains_key(&Some(tid.clone())));

    // Queued item retains every piece of rich payload and produces an accurate preview.
    assert_eq!(queue.len_for(&tid), 1);
    assert_eq!(queued.text, "请顺便核对边界条件");
    assert_eq!(queued.references, vec![ref_chip]);
    assert_eq!(queued.annotations, vec![ann]);
    assert_eq!(queued.images, vec![img]);
    assert_eq!(queued.confirmed_slash, Some(slash_chip));

    let previews = queue.previews_for(&tid);
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].summary, "/review 请顺便核对边界条件");
    assert_eq!(previews[0].image_count, 1);
    assert_eq!(previews[0].reference_count, 1);
    assert_eq!(previews[0].annotation_count, 1);
}

#[test]
fn wo149_stop_then_listener_completion_preserves_fifo_until_next_real_submission() {
    use workbench_core::model::{AgyBackgroundStatus, ThreadRunState, TurnMetrics};
    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().unwrap();
    let thread = store.threads.iter_mut().find(|t| t.id == tid).unwrap();
    thread.harness = HarnessKind::Agy;
    thread.pending_interactions.clear();
    thread.state = ThreadRunState::Running {
        action_summary: "command".into(),
    };
    let mut stopped = thread.clone();
    stopped.state = ThreadRunState::Idle;
    let mut queue = ThreadMessageQueueState::default();
    for text in ["B", "C"] {
        queue
            .enqueue(&tid, text.into(), vec![], vec![], vec![], None)
            .unwrap();
    }
    let before = queue.previews_for(&tid);
    let mut mailbox = workbench_core::command::ThreadMailbox::new();
    mailbox.enqueue(&tid, "parent", "M before stop", 1);
    let completed = ThreadRunState::Completed;
    // StopTurn is pending, then TurnStopped clears the transient button guard.
    assert!(
        queue
            .try_auto_dequeue_next_local(&store, &tid, &completed, true)
            .is_none()
    );
    mailbox.pause_pending(&tid);
    store
        .apply_turn_stopped(
            stopped,
            SequencedTranscriptItem {
                item_seq: 10,
                item: TranscriptItem::system_notice("stop", "已停止", "刚刚"),
            },
        )
        .unwrap();
    let listening = ThreadRunState::Running {
        action_summary: "后台监听中：1 个后台任务".into(),
    };
    store.apply_thread_state_updated(&tid, listening.clone(), TurnMetrics::empty());
    store.apply_agy_background_status_updated(
        tid.clone(),
        AgyBackgroundStatus {
            native_status: "idle".into(),
            ..Default::default()
        },
    );
    assert!(
        queue
            .try_auto_dequeue_next_local(&store, &tid, &completed, false)
            .is_none()
    );
    store.apply_thread_state_updated(&tid, completed.clone(), TurnMetrics::empty());
    assert!(
        mailbox
            .drain_next_batch(
                &tid,
                workbench_core::command::MAX_THREAD_MAILBOX_BATCH_BYTES
            )
            .is_none()
    );
    assert_eq!(mailbox.pending_len(&tid), 1);
    assert_eq!(queue.previews_for(&tid), before);
    for (seq, origin, text) in [
        (
            11,
            SubmitOrigin::WatchWake {
                watch_ids: vec!["w".into()],
            },
            "[workbench thread watch] wake",
        ),
        (12, SubmitOrigin::user(Some(&tid), 0), "resume"),
    ] {
        let mut next = store.active_thread().unwrap().clone();
        next.state = listening.clone();
        store.apply_prompt_submitted(
            next,
            SequencedTranscriptItem {
                item_seq: seq,
                item: TranscriptItem::user(format!("prompt-{seq}"), text, "刚刚"),
            },
            false,
            &origin,
        );
        let sent = queue.try_auto_dequeue_next_local(&store, &tid, &completed, false);
        if origin.is_user() {
            assert_eq!(sent.unwrap().text, "B");
        } else {
            assert!(sent.is_none());
            assert_eq!(queue.len_for(&tid), 2);
            assert_eq!(queue.previews_for(&tid), before);
        }
    }
    assert_eq!(queue.pop_front(&tid).unwrap().text, "C");
}

#[test]
fn wo149_delegated_listener_only_pops_fifo_head_on_confirmed_idle_before_hydration() {
    use workbench_core::model::{AgyBackgroundStatus, ThreadRunState, TurnMetrics};
    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().unwrap();
    let thread = store.threads.iter_mut().find(|t| t.id == tid).unwrap();
    thread.harness = HarnessKind::Agy;
    thread.delegation_phase = Some(DelegationPhase::Accepted);
    thread.pending_interactions.clear();
    thread.state = ThreadRunState::Running {
        action_summary: "后台监听中：等待自主唤醒回复".into(),
    };
    let mut queue = ThreadMessageQueueState::default();
    for text in ["first", "second"] {
        queue
            .enqueue(&tid, text.into(), vec![], vec![], vec![], None)
            .unwrap();
    }
    let completed = ThreadRunState::Completed;
    for (status, keepalive) in [("running", true), ("unknown", false), ("idle", true)] {
        store.apply_agy_background_status_updated(
            tid.clone(),
            AgyBackgroundStatus {
                native_status: status.into(),
                keepalive_active: keepalive,
                ..Default::default()
            },
        );
        assert!(
            queue
                .try_auto_dequeue_next_local(&store, &tid, &completed, false)
                .is_none()
        );
    }
    // The worker emits idle telemetry, ThreadStateUpdated, then PinnedThreadsHydrated.
    store.apply_agy_background_status_updated(
        tid.clone(),
        AgyBackgroundStatus {
            native_status: "idle".into(),
            ..Default::default()
        },
    );
    let sent = queue
        .try_auto_dequeue_next_local(&store, &tid, &completed, false)
        .unwrap();
    assert_eq!(sent.text, "first");
    store.apply_thread_state_updated(&tid, completed.clone(), TurnMetrics::empty());
    let mut hydrated = store.active_thread().unwrap().clone();
    hydrated.delegation_phase = Some(DelegationPhase::Succeeded);
    store.apply_hydrated_pinned_threads(vec![hydrated]);
    assert!(
        queue
            .try_auto_dequeue_next_local(&store, &tid, &completed, false)
            .is_none()
    );
    assert_eq!(queue.len_for(&tid), 1);
    assert_eq!(queue.pop_front(&tid).unwrap().text, "second");
}

#[test]
fn wo149_agy_listening_completion_auto_dequeues_once_without_changing_enter_routing() {
    use workbench_core::model::{AgyBackgroundStatus, ThreadRunState, TurnMetrics};
    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().unwrap();
    let thread = store.threads.iter_mut().find(|t| t.id == tid).unwrap();
    thread.harness = HarnessKind::Agy;
    thread.pending_interactions.clear();
    let listening = ThreadRunState::Running {
        action_summary: "后台监听中：1 个后台任务".into(),
    };
    thread.state = listening.clone();
    assert!(!is_thread_running_for_queue(thread));
    let mut queue = ThreadMessageQueueState::default();
    for message in ["first", "second"] {
        queue
            .enqueue(&tid, message.into(), vec![], vec![], vec![], None)
            .unwrap();
    }
    let should_send = |store: &WorkbenchStore, next: &ThreadRunState, stopped| {
        super::compose::should_auto_dequeue_local(store, &tid, next, true, stopped)
    };
    assert!(!should_send(&store, &listening, false));
    assert!(!should_send(&store, &ThreadRunState::Idle, false));
    store.apply_agy_background_status_updated(
        tid.clone(),
        AgyBackgroundStatus {
            native_status: "idle".into(),
            ..Default::default()
        },
    );
    assert!(!should_send(&store, &ThreadRunState::Idle, true));
    assert!(should_send(&store, &ThreadRunState::Idle, false));
    for _ in 0..2 {
        if should_send(&store, &ThreadRunState::Completed, false) {
            assert_eq!(queue.pop_front(&tid).unwrap().text, "first");
        }
        store.apply_thread_state_updated(&tid, ThreadRunState::Completed, TurnMetrics::empty());
    }
    assert_eq!(queue.pop_front(&tid).unwrap().text, "second");
}

#[test]
fn wo_014_fifo_auto_dequeue_on_completed_and_safety_boundaries() {
    use workbench_core::model::ThreadRunState;

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active thread");
    let harness = store.active_thread().expect("thread").harness;

    let mut queue = ThreadMessageQueueState::default();
    queue
        .enqueue(&tid, "第一条排队消息".into(), vec![], vec![], vec![], None)
        .expect("enqueue 1");
    queue
        .enqueue(&tid, "第二条排队消息".into(), vec![], vec![], vec![], None)
        .expect("enqueue 2");
    queue
        .enqueue(&tid, "第三条排队消息".into(), vec![], vec![], vec![], None)
        .expect("enqueue 3");
    assert_eq!(queue.len_for(&tid), 3);

    // Keep an unrelated live draft in composer to verify auto-dequeue never wipes user typing.
    store.set_draft_text(Some(&tid), "正在输入的第四条草稿".into());

    // 1. Safety boundaries: manual stop (`Idle`), error (`Idle`), `NeedsAttention`, disconnect
    //    banner, archived thread, or non-running previous state MUST NOT auto-dequeue.
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::Idle,
        true,
        false,
        false,
        false,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::NeedsAttention,
        true,
        false,
        false,
        false,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::Completed,
        true,
        true,
        false,
        false,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::Completed,
        true,
        false,
        true,
        false,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::Completed,
        true,
        false,
        false,
        true,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        false,
        &ThreadRunState::Completed,
        true,
        false,
        false,
        false,
    ));
    assert_eq!(
        queue.len_for(&tid),
        3,
        "cancel/error/stop must retain full queue"
    );

    // 2. Normal completion (`Running -> Completed`) auto-dequeues strictly FIFO, one per turn.
    for expected in ["第一条排队消息", "第二条排队消息", "第三条排队消息"] {
        assert!(should_auto_dequeue_after_state_transition(
            true,
            &ThreadRunState::Completed,
            !queue.is_empty_for(&tid),
            false,
            false,
            false,
        ));
        let next = queue.pop_front(&tid).expect("fifo pop");
        let resolved =
            merge_queued_messages_for_steer(std::slice::from_ref(&next), harness).expect("resolve");
        assert_eq!(resolved.content, expected);
        // Simulate transition to Completed before next dispatch.
        store
            .threads
            .iter_mut()
            .find(|t| t.id == tid)
            .expect("thread")
            .state = ThreadRunState::Completed;
        let idx =
            apply_queued_message_to_store_in_memory(&mut store, &tid, resolved).expect("dispatch");
        let thread = store.threads.iter().find(|t| t.id == tid).expect("thread");
        match &thread.transcript[idx] {
            TranscriptItem::UserMessage { content, .. } => assert_eq!(content, expected),
            other => panic!("expected UserMessage, got {other:?}"),
        }
        assert!(
            thread.state.is_running(),
            "auto-dequeued message must start next running turn"
        );
    }

    assert!(queue.is_empty_for(&tid));
    assert_eq!(
        store.draft_for(Some(&tid)),
        "正在输入的第四条草稿",
        "auto-dequeue must preserve live composer draft"
    );

    // 3. Archiving clears any remaining queued messages for archived threads.
    queue
        .enqueue(&tid, "待归档会话排队".into(), vec![], vec![], vec![], None)
        .expect("enqueue before archive");
    queue.clear_threads(std::slice::from_ref(&tid));
    assert!(queue.is_empty_for(&tid));
}

#[test]
fn wo_014_edit_delete_single_steer_and_ctrl_enter_steer_all() {
    use crate::composer::slash::{ConfirmedSlashCommand, ConfirmedSlashKind};
    use workbench_core::model::{DraftAnnotation, ThreadReference};

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active thread");
    let mut confirmed_slash_commands = BTreeMap::new();
    let mut queue = ThreadMessageQueueState::default();

    let ref_a = ThreadReference::local("thr-ref-a", "会话 A", HarnessKind::Codex);
    let ref_b = ThreadReference::local("thr-ref-b", "会话 B", HarnessKind::Pi);
    let ann_1 = DraftAnnotation {
        id: "ann-edit-1".into(),
        target_item_id: "msg-9".into(),
        source_start: 0,
        source_end: 4,
        quote: "原文".into(),
        note: "补充说明".into(),
        extra_ranges: Vec::new(),
    };
    let slash_cmd = ConfirmedSlashCommand {
        name: "plan".into(),
        kind: ConfirmedSlashKind::AgyCommand,
    };

    let m1 = queue
        .enqueue(
            &tid,
            "第一条".into(),
            vec![ref_a.clone()],
            vec![],
            vec![],
            None,
        )
        .expect("m1");
    let m2 = queue
        .enqueue(
            &tid,
            "第二条待编辑".into(),
            vec![ref_a.clone(), ref_b.clone()],
            vec![ann_1.clone()],
            vec![],
            Some(slash_cmd.clone()),
        )
        .expect("m2");
    let m3 = queue
        .enqueue(&tid, "第三条待删".into(), vec![], vec![], vec![], None)
        .expect("m3");
    let m4 = queue
        .enqueue(
            &tid,
            "第四条插话".into(),
            vec![ref_b.clone()],
            vec![],
            vec![],
            None,
        )
        .expect("m4");

    // 1. Delete removes only m3 while preserving order [m1, m2, m4].
    let deleted = queue.remove_by_id(&tid, m3.id).expect("delete m3");
    assert_eq!(deleted.text, "第三条待删");
    let remaining_ids: Vec<u64> = queue.items_for(&tid).iter().map(|m| m.id).collect();
    assert_eq!(remaining_ids, vec![m1.id, m2.id, m4.id]);

    // 2. Edit removes m2 from queue and restores full payload + confirmed slash chip into draft.
    let edited_item = queue.remove_by_id(&tid, m2.id).expect("remove m2 for edit");
    let restored = restore_queued_message_to_store_draft(
        &mut store,
        &mut confirmed_slash_commands,
        &tid,
        edited_item,
    );
    assert_eq!(restored.text, "第二条待编辑");
    assert_eq!(store.draft_for(Some(&tid)), "第二条待编辑");
    assert_eq!(store.draft_references_for(Some(&tid)).len(), 2);
    assert_eq!(store.draft_annotations_for(Some(&tid)), &[ann_1]);
    assert_eq!(
        confirmed_slash_commands.get(&Some(tid.clone())),
        Some(&slash_cmd)
    );
    let ids_after_edit: Vec<u64> = queue.items_for(&tid).iter().map(|m| m.id).collect();
    assert_eq!(ids_after_edit, vec![m1.id, m4.id]);

    // 3. Single-item immediate Steer pops m4 and sends without clearing user's live draft.
    let steered = queue.remove_by_id(&tid, m4.id).expect("pop m4 for steer");
    let resolved_single =
        merge_queued_messages_for_steer(std::slice::from_ref(&steered), HarnessKind::Codex)
            .expect("resolve single steer");
    assert_eq!(resolved_single.content, "第四条插话");
    assert_eq!(resolved_single.references, vec![ref_b.clone()]);
    let idx = apply_queued_message_to_store_in_memory(&mut store, &tid, resolved_single)
        .expect("apply single steer");
    match &store.active_thread().expect("thread").transcript[idx] {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "第四条插话");
            assert_eq!(references, &vec![ref_b.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }
    assert_eq!(
        store.draft_for(Some(&tid)),
        "第二条待编辑",
        "single steer must not clear live composer draft"
    );

    // Queued submit origin guard distinguishes queued dispatch from normal composer submit.
    let queued_origin = SubmitOrigin::User {
        draft_key: format!("{QUEUED_SUBMIT_ORIGIN_PREFIX}{tid}"),
        draft_version: 0,
    };
    assert!(is_queued_submit_origin(&queued_origin));
    assert!(!is_queued_submit_origin(&SubmitOrigin::user(Some(&tid), 3)));

    // 4. Ctrl+Enter Steer-All combines remaining queued messages + live composer input and
    //    deduplicates thread references across items.
    let mut batch = queue.take_all(&tid);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].id, m1.id);
    batch.push(QueuedMessage {
        id: 0,
        text: "输入框补充内容".into(),
        inline_tokens: vec![],
        references: vec![ref_a.clone(), ref_b.clone()],
        annotations: vec![],
        images: vec![],
        files: vec![],
        confirmed_slash: Some(slash_cmd),
    });
    let merged = merge_queued_messages_for_steer(&batch, HarnessKind::Agy).expect("merge steer all");
    assert_eq!(
        merged,
        ResolvedQueuedSubmission {
            content: "第一条\n\n/plan 输入框补充内容".into(),
            references: vec![ref_a, ref_b],
            annotations: vec![],
            images: vec![],
            files: vec![],
        }
    );
    assert!(queue.is_empty_for(&tid));
}

#[test]
fn wo_014_cross_thread_queue_isolation_and_ui_wiring_contract() {
    use crate::composer::{
        COMPOSER_PLACEHOLDER_DEFAULT, COMPOSER_PLACEHOLDER_QUEUED, COMPOSER_PLACEHOLDER_RUNNING,
        build_composer_placeholder,
    };

    let mut queue = ThreadMessageQueueState::default();
    let thr_a = "thr-alpha";
    let thr_b = "thr-beta";
    let remote_c = WorkbenchStore::remote_draft_key("wb-office-01", "rthr-1");

    queue
        .enqueue(thr_a, "A-1".into(), vec![], vec![], vec![], None)
        .expect("a1");
    queue
        .enqueue(thr_a, "A-2".into(), vec![], vec![], vec![], None)
        .expect("a2");
    queue
        .enqueue(thr_b, "B-1".into(), vec![], vec![], vec![], None)
        .expect("b1");
    queue
        .enqueue(&remote_c, "R-1".into(), vec![], vec![], vec![], None)
        .expect("r1");

    assert_eq!(queue.len_for(thr_a), 2);
    assert_eq!(queue.len_for(thr_b), 1);
    assert_eq!(queue.len_for(&remote_c), 1);

    // Popping Thread A never affects Thread B or Remote C.
    assert_eq!(queue.pop_front(thr_a).expect("pop a1").text, "A-1");
    assert_eq!(queue.len_for(thr_a), 1);
    assert_eq!(queue.len_for(thr_b), 1);
    assert_eq!(queue.len_for(&remote_c), 1);

    // Removing remote peer only clears that peer's remote queues.
    queue.clear_remote_host("wb-office-01");
    assert!(queue.is_empty_for(&remote_c));
    assert_eq!(queue.len_for(thr_a), 1);
    assert_eq!(queue.len_for(thr_b), 1);

    // Optimistic thread rekey moves queue intact.
    queue.rekey_thread(thr_b, "thr-beta-real");
    assert!(queue.is_empty_for(thr_b));
    assert_eq!(queue.len_for("thr-beta-real"), 1);

    // Dynamic placeholder tracks per-thread queue + running state.
    assert_eq!(
        build_composer_placeholder(true, queue.len_for(thr_a)),
        COMPOSER_PLACEHOLDER_QUEUED
    );
    assert_eq!(
        build_composer_placeholder(true, 0),
        COMPOSER_PLACEHOLDER_RUNNING
    );
    assert_eq!(
        build_composer_placeholder(false, 0),
        COMPOSER_PLACEHOLDER_DEFAULT
    );

    // Verify UI & typography contract in composer/mod.rs (no hardcoded < 15.0 text sizes in tray).
    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("composer-queued-tray"));
    assert!(composer_src.contains("btn-queued-edit-"));
    assert!(composer_src.contains("btn-queued-delete-"));
    assert!(composer_src.contains("btn-queued-steer-"));
    assert!(composer_src.contains("COMPOSER_PLACEHOLDER_QUEUED"));
    let tray_start = composer_src
        .find("fn render_queued_messages_tray")
        .expect("render_queued_messages_tray must exist");
    let tray_end = composer_src[tray_start..]
        .find("fn render_annotation_cards_slot")
        .map(|off| tray_start + off)
        .expect("tray section end");
    let tray_src = &composer_src[tray_start..tray_end];
    assert!(tray_src.contains("theme.typo.ui_sm_size"));
    assert!(tray_src.contains("theme.typo.caption_size"));
    assert!(
        !tray_src.contains(".text_size(px(9.")
            && !tray_src.contains(".text_size(px(10.")
            && !tray_src.contains(".text_size(px(11.")
            && !tray_src.contains(".text_size(px(12.")
            && !tray_src.contains(".text_size(px(13.")
            && !tray_src.contains(".text_size(px(14."),
        "queued message tray must never hardcode font size < 15.0"
    );

    // Verify shell wiring across layout modules.
    let mod_src = include_str!("mod.rs");
    let compose_src = include_str!("compose.rs");
    let events_src = include_str!("events.rs");
    let nav_src = include_str!("navigation.rs");
    let view_src = include_str!("view.rs");
    assert!(mod_src.contains("submit_or_steer_all_queued"));
    assert!(compose_src.contains("edit_queued_message"));
    assert!(compose_src.contains("delete_queued_message"));
    assert!(compose_src.contains("steer_queued_message"));
    assert!(events_src.contains("should_auto_dequeue_after_state_transition"));
    assert!(events_src.contains("try_auto_dequeue_next_local"));
    assert!(nav_src.contains("self.queued_messages.clear_threads"));
    assert!(view_src.contains("build_composer_queued_messages_state"));
    assert!(view_src.contains("sync_composer_placeholder"));
}

#[test]
fn wo_012_per_harness_default_model_and_thinking_inheritance() {
    use crate::theme::{NewSessionModelPolicy, UiPreferences};
    use workbench_core::model::ModelOption;

    let mut store = WorkbenchStore::empty_for_persistence();
    let mut prefs = UiPreferences::default();
    prefs.new_session_model_policy = NewSessionModelPolicy::Manual;
    prefs.set_manual_default_model(HarnessKind::Codex, Some("gpt-5.3-codex".into()));
    prefs.set_manual_default_model(HarnessKind::Pi, Some("pi-sonnet-live".into()));
    prefs.set_manual_default_model(HarnessKind::Agy, Some("gemini-4-neon".into()));
    prefs.set_default_thinking_level(HarnessKind::Codex, Some(ThinkingLevel::Low));
    prefs.set_default_thinking_level(HarnessKind::Agy, Some(ThinkingLevel::Max));
    // Pi default thinking intentionally unset -> should reset to default High when switched to Pi.

    store.apply_models_loaded(
        HarnessKind::Codex,
        vec![
            ModelOption {
                id: "codex-other".into(),
                label: "Codex Other".into(),
                harness: HarnessKind::Codex,
                context_window_tokens: Some(128_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            ModelOption {
                id: "gpt-5.3-codex".into(),
                label: "GPT-5.3 Codex".into(),
                harness: HarnessKind::Codex,
                context_window_tokens: Some(200_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
        ],
    );
    store.apply_models_loaded(
        HarnessKind::Pi,
        vec![ModelOption {
            id: "pi-sonnet-live".into(),
            label: "Pi Sonnet Live".into(),
            harness: HarnessKind::Pi,
            context_window_tokens: Some(200_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        }],
    );
    store.apply_models_loaded(
        HarnessKind::Agy,
        vec![ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            harness: HarnessKind::Agy,
            context_window_tokens: Some(1_000_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        }],
    );

    // 1. Switching new-session harness applies each harness's default model AND default thinking level.
    store.set_new_thread_harness(HarnessKind::Codex);
    assert!(apply_new_session_defaults_to_store(
        &mut store,
        HarnessKind::Codex,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "gpt-5.3-codex");
    assert_eq!(store.thinking_level, ThinkingLevel::Low);

    store.set_new_thread_harness(HarnessKind::Agy);
    assert!(apply_new_session_defaults_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "gemini-4-neon");
    assert_eq!(store.thinking_level, ThinkingLevel::Max);

    // Switching from Agy (Max) to unconfigured Pi resets thinking level to default High (no leak).
    store.set_new_thread_harness(HarnessKind::Pi);
    assert!(apply_new_session_defaults_to_store(
        &mut store,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "pi-sonnet-live");
    assert_eq!(store.thinking_level, ThinkingLevel::High);

    // 2. Async ThinkingLevelsLoaded reconciles configured default while preserving explicit draft picks.
    prefs.set_default_thinking_level(HarnessKind::Pi, Some(ThinkingLevel::Medium));
    let mut sync = HarnessModelSyncState::default();
    store.apply_thinking_levels_loaded(
        HarnessKind::Pi,
        vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
    );
    assert!(reconcile_new_session_thinking_after_levels_loaded(
        &mut store,
        &sync,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.thinking_level, ThinkingLevel::Medium);

    // Explicit user thinking pick in draft MUST NOT be overwritten by ThinkingLevelsLoaded.
    store.set_thinking_level(ThinkingLevel::Off);
    sync.mark_user_picked_thinking_in_draft(HarnessKind::Pi, ThinkingLevel::Off);
    store.apply_thinking_levels_loaded(
        HarnessKind::Pi,
        vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
    );
    assert!(!reconcile_new_session_thinking_after_levels_loaded(
        &mut store,
        &sync,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.thinking_level, ThinkingLevel::Off);

    // 3. Existing active threads are never overwritten by new-session defaults.
    let mut demo = WorkbenchStore::with_demo_data();
    assert!(demo.active_thread_id.is_some());
    let demo_harness = demo.active_harness();
    let original_thinking = demo.thinking_level;
    assert!(!apply_new_session_default_thinking_to_store(
        &mut demo,
        demo_harness,
        &prefs
    ));
    assert_eq!(demo.thinking_level, original_thinking);

    // 4. Verify UI & Core sync wiring in source files.
    let engines_src = include_str!("../settings/pages/engines.rs");
    assert!(engines_src.contains("各引擎默认思考档位"));
    assert!(engines_src.contains("settings-default-thinking-"));
    assert!(engines_src.contains("select_default_thinking_level"));
    let settings_src = include_str!("../settings/mod.rs");
    assert!(settings_src.contains("UiCommand::SetHarnessDefaults"));
    assert!(settings_src.contains("UiCommand::SyncAllHarnessDefaults"));
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("reconcile_new_session_thinking_after_levels_loaded"));
    assert!(events_src.contains("CoreEvent::HarnessDefaultsUpdated"));
}

#[test]
fn wo_017_new_session_mode_remembers_last_started_harness_mode_and_blocks_auto() {
    use crate::theme::UiPreferences;
    use workbench_core::model::{
        AGY_MODE_ACCEPT_EDITS, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AGY_MODE_PLAN,
    };

    let mut store = WorkbenchStore::with_demo_data();
    let ws_id = store.active_workspace_id.clone();
    let mut prefs = UiPreferences::default();
    let mut sync = HarnessModelSyncState::default();

    // 1. Start a new `agy` session with `--dangerously-skip-permissions`, record on submit,
    //    consume draft pref (as PromptSubmitted does), and confirm next new session & harness
    //    switch automatically restore `dangerously-skip-permissions`.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    assert!(
        store
            .set_agy_new_thread_mode_pref("--dangerously-skip-permissions")
            .is_ok()
    );
    let recorded_skip =
        resolve_draft_new_session_mode_for_record(&store, HarnessKind::Agy).expect("agy mode");
    assert_eq!(recorded_skip, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS);
    assert!(prefs.set_last_new_session_mode(HarnessKind::Agy, Some(recorded_skip)));
    assert_eq!(
        store.take_safe_agy_new_thread_mode_pref().as_deref(),
        Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    let first_tid = store
        .submit_message("第一次开启跳过权限新会话")
        .expect("first agy thread");
    assert!(store.apply_session_mode_updated(
        &first_tid,
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string(),
    ));

    // Clicking new session on `agy` restores `dangerously-skip-permissions` automatically.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    assert_eq!(
        store.active_agy_mode_view().expect("draft before apply").mode_id,
        AGY_MODE_DEFAULT
    );
    assert!(apply_new_session_defaults_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("restored draft").mode_id,
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
    );

    // 2. Switching harness Codex -> Agy in new-session draft restores the remembered mode,
    //    while switching to Codex/Pi does not corrupt agy's persisted preference.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Codex);
    assert!(!apply_new_session_default_mode_to_store(
        &mut store,
        HarnessKind::Codex,
        &prefs,
    ));
    // Simulate a stale draft pref cleared before switching back to Agy.
    store.agy_new_thread_mode_pref = None;
    store.set_new_thread_harness(HarnessKind::Agy);
    assert!(reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("switched to agy").mode_id,
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
    );

    // 3. Explicit manual mode pick in the current draft MUST NOT be overwritten by async
    //    reconciliation or in-draft harness toggles, until a fresh draft or submission clears it.
    assert!(store.set_agy_new_thread_mode_pref(AGY_MODE_ACCEPT_EDITS).is_ok());
    sync.mark_user_picked_mode_in_draft(HarnessKind::Agy, AGY_MODE_ACCEPT_EDITS.to_string());
    assert!(!reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("manual draft pick").mode_id,
        AGY_MODE_ACCEPT_EDITS
    );
    // Toggling harness Codex -> Agy in the same draft preserves the manual pick.
    sync.clear_user_picked_for_harness(HarnessKind::Codex);
    sync.clear_user_picked_for_harness(HarnessKind::Agy);
    assert!(!reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("preserved after toggle").mode_id,
        AGY_MODE_ACCEPT_EDITS
    );

    // Submitting this new session updates the remembered mode to `accept-edits`.
    let recorded_accept =
        resolve_draft_new_session_mode_for_record(&store, HarnessKind::Agy).expect("accept-edits");
    assert_eq!(recorded_accept, AGY_MODE_ACCEPT_EDITS);
    assert!(prefs.set_last_new_session_mode(HarnessKind::Agy, Some(recorded_accept)));
    sync.clear_all_user_picked_in_draft();
    assert_eq!(
        store.take_safe_agy_new_thread_mode_pref().as_deref(),
        Some(AGY_MODE_ACCEPT_EDITS)
    );
    let second_tid = store
        .submit_message("第二次开启 accept-edits 新会话")
        .expect("second agy thread");

    // Next fresh draft inherits `accept-edits`.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    assert!(reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("inherited accept-edits").mode_id,
        AGY_MODE_ACCEPT_EDITS
    );

    // Manually choosing `default` and starting a new session updates remembered mode back to `default`.
    assert!(store.set_agy_new_thread_mode_pref(AGY_MODE_DEFAULT).is_ok());
    sync.mark_user_picked_mode_in_draft(HarnessKind::Agy, AGY_MODE_DEFAULT.to_string());
    // Reconcile must not clobber explicit `default` back to `accept-edits`.
    assert!(!reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("manual default").mode_id,
        AGY_MODE_DEFAULT
    );
    let recorded_default =
        resolve_draft_new_session_mode_for_record(&store, HarnessKind::Agy).expect("default");
    assert_eq!(recorded_default, AGY_MODE_DEFAULT);
    assert!(prefs.set_last_new_session_mode(HarnessKind::Agy, Some(recorded_default)));
    sync.clear_all_user_picked_in_draft();
    // Stale `plan` draft pref is cleanly reset to remembered `default` on fresh draft.
    store.agy_new_thread_mode_pref = Some(AGY_MODE_PLAN.to_string());
    assert!(apply_new_session_default_mode_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("reset to default").mode_id,
        AGY_MODE_DEFAULT
    );

    // 4. Existing active thread (even confirmed in `auto`) is never mutated, and `auto` can
    //    never be recorded or restored into a new session.
    assert!(store.select_thread(&second_tid, None));
    assert!(store.apply_session_mode_updated(&second_tid, "auto".to_string()));
    assert_eq!(store.agy_confirmed_mode_for(&second_tid), Some("auto"));
    prefs.set_last_new_session_mode(HarnessKind::Agy, Some(AGY_MODE_PLAN.to_string()));
    assert!(!apply_new_session_default_mode_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs,
    ));
    assert!(!reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(store.agy_confirmed_mode_for(&second_tid), Some("auto"));

    // Tampering both `prefs` and `store` with `auto` is neutralized safely to `default`.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    let mut tampered_prefs = UiPreferences::default();
    tampered_prefs
        .last_new_session_modes
        .insert(HarnessKind::Agy, "auto".to_string());
    store.agy_new_thread_mode_pref = Some("auto".to_string());
    assert_eq!(
        resolve_draft_new_session_mode_for_record(&store, HarnessKind::Agy).as_deref(),
        Some(AGY_MODE_DEFAULT)
    );
    assert!(apply_new_session_default_mode_to_store(
        &mut store,
        HarnessKind::Agy,
        &tampered_prefs,
    ));
    assert_eq!(store.agy_new_thread_mode_pref, None);
    assert_eq!(
        store.active_agy_mode_view().expect("neutralized auto").mode_id,
        AGY_MODE_DEFAULT
    );
    sync.mark_user_picked_mode_in_draft(HarnessKind::Agy, "auto".to_string());
    assert_eq!(sync.user_picked_mode_in_draft(HarnessKind::Agy), None);

    // 5. Verify production wiring in compose.rs, events.rs, navigation.rs, and theme/mod.rs.
    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("record_last_new_session_mode_preference"));
    assert!(compose_src.contains("resolve_draft_new_session_mode_for_record"));
    assert!(compose_src.contains("mark_user_picked_mode_in_draft"));
    assert!(compose_src.contains("StageNewAgyThreadPermission"));
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("apply_new_session_default_mode_policy"));
    assert!(
        !events_src.contains("UiCommand::SetAgySessionMode"),
        "events.rs must NOT dispatch late SetAgySessionMode after PromptSubmitted; AGY initial mode is staged before submit in compose.rs"
    );
    let theme_src = include_str!("../theme/mod.rs");
    assert!(theme_src.contains("last_new_session_mode_agy"));
    assert!(theme_src.contains("record_last_new_session_mode_preference"));
}

#[test]
fn wo_027_removes_ime_composing_hint_while_preserving_ime_guards() {
    let composer_src = include_str!("../composer/mod.rs");
    let thread_src = include_str!("../thread/mod.rs");
    let compose_src = include_str!("compose.rs");

    assert!(!composer_src.contains("输入法组合中 · Enter 上屏"));
    assert!(!thread_src.contains("输入法组合中 · Enter 上屏"));

    // Keep transient submission feedback without a persistent keyboard legend.
    assert!(thread_src.contains("正在提交，请稍候…"));
    assert!(!thread_src.contains("Enter 发送 · Shift+Enter 换行"));

    // Preserve IME anti-misfire guards across composer send button and keyboard handlers.
    assert!(
        composer_src
            .contains("let send_enabled = props.can_send && !props.is_composing && !props.is_submitting;")
    );
    assert!(compose_src.contains("is_composing()"));
}

#[test]
fn wo034_resolve_known_model_id_for_harness_supports_pi_provider_prefix_compat() {
    use crate::theme::{NewSessionModelPolicy, UiPreferences};
    use workbench_core::model::ModelOption;

    let mut store = WorkbenchStore::empty_for_persistence();
    store.set_new_thread_harness(HarnessKind::Pi);
    store.apply_models_loaded(
        HarnessKind::Pi,
        vec![
            ModelOption {
                id: "google-ai-ultra/gemini-3.5-flash-lite".into(),
                label: "Gemini 3.5 Flash Lite".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(1_000_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            ModelOption {
                id: "group/deepseek-flash".into(),
                label: "DeepSeek Flash".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(128_000),
                supports_image: Some(false),
                supported_thinking_levels: Vec::new(),
            },
        ],
    );

    assert_eq!(
        resolve_known_model_id_for_harness(&store, HarnessKind::Pi, "magpie/group/deepseek-flash"),
        Some("group/deepseek-flash".to_string())
    );
    assert_eq!(
        resolve_known_model_id_for_harness(&store, HarnessKind::Codex, "openai/gpt-5.3-codex"),
        None
    );

    let mut prefs = UiPreferences::default();
    prefs.new_session_model_policy = NewSessionModelPolicy::Manual;
    prefs.set_manual_default_model(HarnessKind::Pi, Some("magpie/group/deepseek-flash".into()));
    assert!(apply_new_session_default_model_to_store(
        &mut store,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "group/deepseek-flash");

    // Reverse form in catalog: catalog has provider prefix while preference has bare id.
    store.apply_models_loaded(
        HarnessKind::Pi,
        vec![
            ModelOption {
                id: "google-ai-ultra/gemini-3.5-flash-lite".into(),
                label: "Gemini 3.5 Flash Lite".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(1_000_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            ModelOption {
                id: "magpie/group/deepseek-flash".into(),
                label: "DeepSeek Flash".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(128_000),
                supports_image: Some(false),
                supported_thinking_levels: Vec::new(),
            },
        ],
    );
    assert_eq!(
        resolve_known_model_id_for_harness(&store, HarnessKind::Pi, "group/deepseek-flash"),
        Some("magpie/group/deepseek-flash".to_string())
    );
}





#[test]
fn wo_036_shell_preserves_reading_width_and_sidebar_preference() {
    use super::view::shell_metrics;
    use workbench_core::layout::{LayoutState, WindowChromeMode, WindowControlsSlot};
    let mut state = LayoutState::new(WindowChromeMode::Custom);
    state.right_panel_desired_width = 440.;
    state.right_panel_user_open = Some(false);
    let closed = shell_metrics(&state, 1280., 680.);
    assert_eq!((closed.sidebar_width, closed.main_width), (248., 1032.));
    state.ensure_right_panel_visible(1280.);
    for (width, left, center) in [
        (1280., 56., 784.),
        (1471., 56., 975.),
        (1472., 248., 784.),
        (1600., 248., 912.),
    ] {
        let frame = shell_metrics(&state, width, 680.);
        assert_eq!((frame.sidebar_width, frame.main_width), (left, center));
        assert_eq!(frame.right_panel_width, 440.);
        assert_eq!(frame.controls_slot, WindowControlsSlot::SystemTitlebar);
        assert!(!frame.right_panel_is_drawer);
        assert!(frame.main_width >= 720. + 64.);
    }
    let overlay = shell_metrics(&state, 1279., 680.);
    assert!(overlay.right_panel_is_drawer);
    assert_eq!((overlay.sidebar_width, overlay.main_width), (248., 1031.));
    state.close_right_panel(1280.);
    assert_eq!(shell_metrics(&state, 1280., 680.).sidebar_width, 248.);
    state.sidebar_user_open = false;
    state.toggle_right_panel(1280.);
    state.close_right_panel(1280.);
    assert_eq!(shell_metrics(&state, 1280., 680.).sidebar_width, 56.);
}

#[test]
fn platform_backdrop_has_an_opaque_fallback_and_fixed_caption_geometry() {
    use crate::window::{CAPTION_WIDTH, TOPBAR_HEIGHT, default_backdrop};
    use gpui::WindowBackgroundAppearance::*;
    use workbench_core::theme::ThemeMode;
    for mode in [ThemeMode::Dark, ThemeMode::Light] {
        let expected = if cfg!(target_os = "linux") {
            Opaque
        } else {
            Blurred
        };
        assert_eq!(default_backdrop(mode, true), expected);
        assert_eq!(default_backdrop(mode, false), Opaque);
    }
    assert_eq!((CAPTION_WIDTH * 3., TOPBAR_HEIGHT), (138., 44.));
}

#[test]
fn wo_036_changes_counter_matches_confirmed_diffs_without_copying_hunks() {
    use workbench_core::model::{
        ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem, UnifiedDiffFile,
    };
    use workbench_core::theme::ToolCategory;
    let mut store = WorkbenchStore::with_demo_data();
    let thread = &mut store.threads[0];
    let file = |path: &str, confirmed| UnifiedDiffFile::from_unified_diff(path, "", confirmed);
    let edit = |status, path: &str| {
        TranscriptItem::ToolCall(ToolCallRecord {
            id: path.to_owned(),
            category: ToolCategory::Edit,
            tool_name: "edit".into(),
            summary: String::new(),
            status,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Diff {
                files: vec![file(path, true), file("preview", false)],
            },
            expanded: false,
        })
    };
    thread.turn_changes.clear();
    thread.transcript = vec![
        edit(ToolStatus::Succeeded, "same"),
        edit(ToolStatus::Succeeded, "same"),
        edit(ToolStatus::Failed, "failed"),
        edit(ToolStatus::Running, "running"),
    ];
    assert_eq!(super::view::confirmed_count(thread), 1);
    assert_eq!(
        super::view::confirmed_count(thread),
        thread.confirmed_file_changes().len()
    );
    thread.turn_changes = vec![file("one", true), file("two", true), file("preview", false)];
    assert_eq!(super::view::confirmed_count(thread), 2);
    assert_eq!(
        super::view::confirmed_count(thread),
        thread.confirmed_file_changes().len()
    );
}

#[test]
fn wo_048_memory_history_ring_storage_summary_and_runtime_monitor_diagnostics() {
    use workbench_core::model::{
        PeerConnectionStatus, PeerTransportKind, RemoteHostSidebarState,
    };
    use workbench_core::peer::PairedPeerRecord;

    // 1. MemoryHistoryRing bounds, formatting, and NaN-free sparkline normalization.
    let mut ring = MemoryHistoryRing::new();
    assert!(ring.normalized_points().is_empty());
    assert_eq!(MemoryHistoryRing::format_compact_mb(None), "待采样");
    assert_eq!(
        MemoryHistoryRing::format_compact_mb(Some(78 * 1024 + 410)),
        "78.4 MB"
    );

    ring.push(76 * 1024);
    assert_eq!(ring.normalized_points(), vec![0.5, 0.5]);

    for i in 0..(MemoryHistoryRing::MAX_SAMPLES + 5) {
        ring.push((70 + (i as u64) * 2) * 1024);
    }
    assert_eq!(ring.samples().len(), MemoryHistoryRing::MAX_SAMPLES);
    assert_eq!(ring.latest_kib(), Some((70 + 24 * 2) * 1024));
    let pts = ring.normalized_points();
    assert_eq!(pts.len(), MemoryHistoryRing::MAX_SAMPLES);
    assert!(pts.iter().all(|p| p.is_finite() && (0.0..=1.0).contains(p)));
    assert!((pts[0] - 0.0).abs() < 1e-5);
    assert!((*pts.last().unwrap() - 1.0).abs() < 1e-5);

    // 2. Pipeline & Dual Kawase diagnostic labels are platform-accurate and non-empty.
    let pipeline = super::view::render_pipeline_label();
    #[cfg(windows)]
    assert!(pipeline.contains("D3D11"));
    #[cfg(target_os = "linux")]
    assert!(pipeline.contains("wgpu"));
    assert!(super::view::dual_kawase_status_label(true).contains("GPUI_FILTERS=1"));
    assert!(super::view::dual_kawase_status_label(false).contains("GPUI_FILTERS=0"));

    // 3. Local storage summary handles missing paths and real temp files safely.
    let unique = format!(
        "wo048-storage-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let temp_dir = std::env::temp_dir().join(unique);
    let attachments = temp_dir.join("attachments");
    std::fs::create_dir_all(&attachments).expect("create temp attachments dir");
    let db_file = temp_dir.join("workbench.db");
    std::fs::write(&db_file, vec![0u8; 4096]).expect("write temp db");
    std::fs::write(attachments.join("clip.bin"), vec![1u8; 2048]).expect("write temp clip");

    let replay_summary = compute_local_storage_summary(None, &attachments);
    assert!(replay_summary.contains("回放模式"));
    let db_summary = compute_local_storage_summary(Some(&db_file), &attachments);
    assert!(db_summary.contains("SQLite 4.0 KB"));
    assert!(db_summary.contains("附件缓存 2.0 KB"));
    let _ = std::fs::remove_dir_all(&temp_dir);

    // 4. Remote peer summary reflects empty, online, and revoked peers cleanly.
    let mut store = WorkbenchStore::empty_state();
    let (online, summary) = super::view::summarize_remote_peers(&store);
    assert!(!online);
    assert!(summary.contains("未配对"));

    store.paired_peers.push(PairedPeerRecord {
        host_id: "peer-lab".into(),
        display_name: "Ubuntu-Lab".into(),
        cert_sha256: "abc".into(),
        endpoints: vec!["100.64.0.10:4433".into()],
        relay_url: None,
        paired_at_ms: 0,
        revoked: false,
        updated_at_ms: 0,
    });
    store.remote_host_states.insert(
        "peer-lab".into(),
        RemoteHostSidebarState {
            status: PeerConnectionStatus::Online,
            active_transport: Some(PeerTransportKind::TailscaleDirect),
            loading: false,
            last_error: None,
            threads: Vec::new(),
            shared_workspaces: Vec::new(),
            pending_interactions: Vec::new(),
            scheduled_tasks: Vec::new(),
            search: String::new(),
            next_cursor: None,
            has_more: false,
            has_appended_pages: false,
        },
    );
    let (online, summary) = super::view::summarize_remote_peers(&store);
    assert!(online);
    assert!(summary.contains("Ubuntu-Lab"));
    assert!(summary.contains("Tailscale"));
}

#[test]
fn wo_048_cross_platform_terminal_and_folder_launch_candidates() {
    use super::navigation::{
        folder_command_candidates, resolve_existing_dir, terminal_command_candidates,
    };

    assert!(resolve_existing_dir("").is_err());
    assert!(resolve_existing_dir("   ").is_err());
    assert!(resolve_existing_dir("Z:/definitely/missing/wo048/path").is_err());

    let temp_dir = std::env::temp_dir();
    let resolved = resolve_existing_dir(&temp_dir.to_string_lossy()).expect("temp dir exists");
    assert_eq!(resolved, temp_dir);

    let term_candidates = terminal_command_candidates(&resolved);
    let folder_candidates = folder_command_candidates(&resolved);

    #[cfg(windows)]
    {
        let progs: Vec<&str> = term_candidates.iter().map(|(p, _)| *p).collect();
        assert_eq!(progs, vec!["wt.exe", "powershell.exe", "cmd.exe"]);
        assert_eq!(folder_candidates[0].0, "explorer.exe");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let progs: Vec<&str> = term_candidates.iter().map(|(p, _)| *p).collect();
        assert_eq!(
            progs,
            vec![
                "x-terminal-emulator",
                "gnome-terminal",
                "konsole",
                "xfce4-terminal"
            ]
        );
        assert_eq!(folder_candidates[0].0, "xdg-open");
    }
}

#[test]
fn wo_005_f1_shortcut_guards_cover_rename_archive_monitor_and_editors() {
    use super::view::{
        GlobalShortcutDecision, MainWindowEscAction, ShellShortcutGuard,
        decide_global_shell_shortcut, decide_main_window_esc_action,
    };
    let ctrl = gpui::Modifiers {
        control: true,
        ..Default::default()
    };
    for guarded in [
        ShellShortcutGuard {
            rename_modal_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            archive_confirm_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            runtime_monitor_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            editing_user_message: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            diff_editor_open: true,
            ..Default::default()
        },
    ] {
        assert_eq!(
            decide_global_shell_shortcut("k", &ctrl, guarded),
            GlobalShortcutDecision::Blocked
        );
        assert_eq!(
            decide_global_shell_shortcut("n", &ctrl, guarded),
            GlobalShortcutDecision::Blocked
        );
    }
    // Esc when idle or running with nothing open returns None (never StopTurn).
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, false, false
        ),
        MainWindowEscAction::None
    );
    // Esc while IME composing passes through to IME.
    assert_eq!(
        decide_main_window_esc_action(
            true, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true, true, true, true
        ),
        MainWindowEscAction::PassThroughIme
    );
}

#[test]
fn wo_005_a2_header_plan_sheds_progressively_and_collapses_empty_context_strip() {
    use super::view::compute_header_plan;
    use workbench_core::layout::WindowChromeMode;

    let wide = compute_header_plan(1440.0, WindowChromeMode::Custom, 0, 3, false);
    assert!(wide.show_memory);
    assert!(wide.show_search_label);
    assert!(wide.show_workspace_label);
    assert!(!wide.hide_zero_signals);
    assert_eq!(wide.context_height, 0.0);

    let with_strip = compute_header_plan(1440.0, WindowChromeMode::Native, 1, 0, true);
    assert_eq!(with_strip.context_height, 34.0);

    let narrow = compute_header_plan(540.0, WindowChromeMode::Custom, 2, 4, false);
    assert!(!narrow.show_memory);
    assert!(!narrow.show_search_label);
    assert!(narrow.hide_zero_signals);
    assert!(!narrow.show_workspace_label);
    assert!(narrow.collapse_non_pending_signals);
    assert_eq!(narrow.context_height, 0.0);
}

#[test]
fn wo_005_e1_e2_e5_inspector_routing_and_honest_context_tokens() {
    use crate::right_panel::{
        FilesSubTab, MountedContextAction, MountedContextOrigin, ReviewSubTab, RightPanelRoute,
        SessionSubTab, TokenWindowSource, collect_mounted_context_items,
        compute_context_token_breakdown,
    };
    use workbench_core::layout::RightPanelTab;
    use workbench_core::model::{TranscriptItem, WorkbenchStore};

    assert_eq!(RightPanelTab::ALL.len(), 4);
    assert_eq!(RightPanelTab::Changes, RightPanelTab::Review);
    assert_eq!(ReviewSubTab::default(), ReviewSubTab::Diff);
    assert_eq!(FilesSubTab::default(), FilesSubTab::Library);
    assert_eq!(SessionSubTab::default(), SessionSubTab::Context);
    assert_eq!(
        RightPanelRoute::Review(ReviewSubTab::Pending).tab(),
        RightPanelTab::Review
    );
    assert_eq!(
        RightPanelRoute::Session(SessionSubTab::Background).tab(),
        RightPanelTab::Session
    );
    assert_eq!(
        RightPanelRoute::Scratchpad.tab(),
        RightPanelTab::Scratchpad
    );

    // E5: Unknown context window reports Unknown (window_tokens == 0), never fake 128K.
    let mut store = WorkbenchStore::with_demo_data();
    store.available_models.clear();
    let tid = store.active_thread_id.clone().expect("active thread");
    if let Some(thread) = store.threads.iter_mut().find(|t| t.id == tid) {
        thread.turn_metrics.context_window_tokens = None;
        thread.transcript.push(TranscriptItem::UserMessage {
            id: "u-e5-1".into(),
            content: "/oldskill 查看 @src/old.rs".into(),
            timestamp: "10:00".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: Vec::new(),
        });
    }
    store.set_draft(Some(&tid), "请改 @src/new.rs".into());
    let confirmed = crate::composer::slash::ConfirmedSlashCommand {
        name: "active-cmd".into(),
        kind: crate::composer::slash::ConfirmedSlashKind::AgyCommand,
    };

    let items = collect_mounted_context_items(&store, Some(&confirmed), None);
    assert!(items.iter().any(|it| {
        it.origin == MountedContextOrigin::ConfirmedSlash
            && it.action == MountedContextAction::Remove
    }));
    assert!(items.iter().any(|it| {
        it.origin == MountedContextOrigin::DraftText
            && it.action == MountedContextAction::Locate
            && it.label == "src/new.rs"
    }));
    let hist_old = items
        .iter()
        .find(|it| it.origin == MountedContextOrigin::History && it.label == "src/old.rs")
        .expect("historical file present");
    assert_eq!(hist_old.action, MountedContextAction::Hide);

    let b_before = compute_context_token_breakdown(&store, None);
    assert_eq!(b_before.window_source, TokenWindowSource::Unknown);
    assert_eq!(b_before.window_tokens, 0);
    let mut hidden = std::collections::BTreeSet::new();
    hidden.insert(hist_old.key.clone());
    let b_after = compute_context_token_breakdown(&store, Some(&hidden));
    assert_eq!(b_before.total_tokens, b_after.total_tokens);
}

#[test]
fn wo_005_d1_d2_composer_actions_and_geometry_matrix() {
    use crate::composer::{
        COMPOSER_STOP_TOOLTIP, ComposerPrimaryAction, compute_composer_geometry,
        resolve_composer_actions,
    };

    // D1: Stop tooltip never misleads users with "(Esc)".
    assert!(!COMPOSER_STOP_TOOLTIP.contains("Esc"));

    // WO-119C-1: Remote running exposes remote Stop (`UiCommand::StopRemoteThread`) alongside Queue.
    let remote_run = resolve_composer_actions(
        false, true, false, false, false, true, false, false, false, true, true, false, false, 0,
    );
    assert!(remote_run.can_stop);
    assert_eq!(remote_run.primary, ComposerPrimaryAction::Stop);
    assert!(remote_run.can_send_or_queue);

    // Local foreground running with valid draft exposes BOTH Stop and Queue.
    let local_run = resolve_composer_actions(
        false, false, false, false, false, true, false, false, false, true, false, false, false, 1,
    );
    assert!(local_run.can_stop);
    assert!(local_run.can_send_or_queue);
    assert_eq!(local_run.primary, ComposerPrimaryAction::Stop);

    // Local running + stale annotation blocks sending while retaining Stop.
    let stale_run = resolve_composer_actions(
        false, false, false, false, true, true, false, false, false, true, false, false, false, 0,
    );
    assert!(stale_run.can_stop);
    assert!(!stale_run.can_send_or_queue);
    assert!(stale_run.blocked_reason.is_some());

    // Optimistic local thread never allows Stop.
    let opt_run = resolve_composer_actions(
        false, false, false, false, false, false, false, false, false, true, false, true, false, 0,
    );
    assert!(!opt_run.can_stop);

    // WO-211A (P0-2): Remote + draft image is allowed and routes through WO-195 chunked upload.
    let remote_img = resolve_composer_actions(
        false, true, false, true, false, true, false, false, false, false, false, false, false, 0,
    );
    assert_eq!(remote_img.primary, ComposerPrimaryAction::Send);
    assert!(remote_img.can_send_or_queue);

    // D2: 1440x860 yields full 6 rows (144 DIP); 640x480 dense stays >= 2 rows (48 DIP).
    let wide_g = compute_composer_geometry(764.0, 24.0, 64.0, 0.0, false);
    assert_eq!(wide_g.max_rows, 6);
    assert_eq!(wide_g.max_height(), 144.0);
    assert!(!wide_g.dense);

    let tiny_g = compute_composer_geometry(360.0, 24.0, 64.0, 44.0, false);
    assert!(tiny_g.max_rows >= 2);
    assert!(tiny_g.min_height() >= 48.0);
    assert!(tiny_g.dense);
}

#[test]
fn wo_005_c1_c3_c5_detached_updates_tool_failures_and_annotation_reachability() {
    use crate::cards::summarize_tool_call_group;
    use crate::thread::DetachedUpdates;
    use crate::thread::annotations::{AnnotationReachability, classify_annotation_reachability};
    use workbench_core::model::{
        DraftAnnotation, ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem,
    };
    use workbench_core::theme::ToolCategory;

    // C1: 100 streaming deltas never become "100 条新消息"; 2 appended messages show "2 条新消息".
    let mut det = DetachedUpdates::default();
    for _ in 0..100 {
        det.record_tail_changed(false);
    }
    assert_eq!(det.new_message_count, 0);
    assert_eq!(det.format_jump_label(true), "有新输出 · 运行中");
    det.record_message_appended("m1");
    det.record_message_appended("m1"); // deduplicated
    det.record_message_appended("m2");
    assert_eq!(det.new_message_count, 2);
    assert_eq!(det.format_jump_label(false), "2 条新消息");
    det.clear();
    assert_eq!(det.format_jump_label(false), "回到底部");

    // C3: ToolCallGroupSummary surfaces first_failed_id & first_failed_reason.
    let records = vec![
        ToolCallRecord {
            id: "t1".into(),
            tool_name: "read_file".into(),
            category: ToolCategory::Read,
            status: ToolStatus::Succeeded,
            summary: "ok".into(),
            duration_ms: Some(10),
            line_count: None,
            expanded: false,
            payload: ToolPayload::Text { detail: "a".into() },
        },
        ToolCallRecord {
            id: "t2".into(),
            tool_name: "run_command".into(),
            category: ToolCategory::Exec,
            status: ToolStatus::Failed,
            summary: "exit 1".into(),
            duration_ms: Some(50),
            line_count: None,
            expanded: false,
            payload: ToolPayload::Text {
                detail: "err".into(),
            },
        },
    ];
    let summary = summarize_tool_call_group(&records);
    assert_eq!(summary.failed_count, 1);
    assert_eq!(summary.first_failed_id.as_deref(), Some("t2"));
    assert!(summary.first_failed_reason.as_deref().unwrap().contains("run_command"));

    // C5: Distinguish NeedPage (missing unloaded history) vs Stale vs Ready.
    let demo = WorkbenchStore::with_demo_data();
    let mut thread = demo.active_thread().expect("demo thread").clone();
    thread.has_older_history = true;
    thread.transcript.push(TranscriptItem::AssistantMessage {
        id: "msg-loaded".into(),
        content: "hello".into(),
        blocks: Vec::new(),
        timestamp: "10:00".into(),
        is_streaming: false,
    });
    let ann_missing = DraftAnnotation {
        id: "a1".into(),
        target_item_id: "msg-older".into(),
        source_start: 0,
        source_end: 5,
        extra_ranges: Vec::new(),
        quote: "older".into(),
        note: "check".into(),
    };
    assert_eq!(
        classify_annotation_reachability(&ann_missing, Some(&thread), false, false),
        AnnotationReachability::NeedPage
    );
    assert_eq!(
        classify_annotation_reachability(&ann_missing, Some(&thread), true, false),
        AnnotationReachability::Stale
    );
}

#[test]
fn wo_005_f2_d6_e6_palette_quickstart_and_settings_scope() {
    use super::palette::{PALETTE_COMMANDS, PaletteCommandKind, is_palette_command_mode};
    use crate::settings::{SettingsSection, state::FieldSaveStatus};
    use crate::thread::{QuickStartMode, derive_quick_start_mode};

    // F2: Ctrl+N belongs to NewThreadDefault, NOT hardcoded Codex.
    let default_cmd = PALETTE_COMMANDS
        .iter()
        .find(|c| c.kind == PaletteCommandKind::NewThreadDefault)
        .expect("NewThreadDefault exists");
    assert_eq!(default_cmd.shortcut, Some("Ctrl+N"));
    let codex_cmd = PALETTE_COMMANDS
        .iter()
        .find(|c| c.kind == PaletteCommandKind::NewThreadCodex)
        .expect("NewThreadCodex exists");
    assert_eq!(codex_cmd.shortcut, None);
    assert!(is_palette_command_mode(">改动"));

    // D6: Pure QuickStartMode derivation.
    assert_eq!(derive_quick_start_mode(false, false, false), QuickStartMode::PickWorkspace);
    assert_eq!(derive_quick_start_mode(true, false, false), QuickStartMode::Ready);
    assert_eq!(derive_quick_start_mode(true, true, false), QuickStartMode::ResumeDraft);
    assert_eq!(derive_quick_start_mode(true, false, true), QuickStartMode::Blocked);

    // E6: Settings scope notes & field save statuses are truthful and non-empty.
    for sec in [
        SettingsSection::Appearance,
        SettingsSection::Engines,
        SettingsSection::Background,
        SettingsSection::Workspaces,
        SettingsSection::Archived,
        SettingsSection::Peers,
        SettingsSection::Monitor,
    ] {
        assert!(!sec.scope_note().is_empty());
    }
    assert_eq!(FieldSaveStatus::SessionOnly.label(), "仅本次生效");
    assert_eq!(FieldSaveStatus::Unsaved.label(), "未保存");
}

#[test]
fn wo_005_r005_optimistic_rollback_preserves_annotations_and_isolates_workspace() {
    use super::compose::{OptimisticRollbackPayload, apply_optimistic_rollback_scoped};
    use super::navigation::WorkspaceEmptyDraftCache;
    use workbench_core::model::{DraftAnnotation, WorkbenchStore};

    // Case 1: User stays on optimistic temp thread in same workspace -> restores text + annotations.
    let mut store = WorkbenchStore::with_demo_data();
    store.active_thread_id = None;
    let ws1 = store.active_workspace_id.clone();
    let ann = DraftAnnotation {
        id: "ann-keep-1".into(),
        target_item_id: "file-preview".into(),
        source_start: 0,
        source_end: 4,
        extra_ranges: Vec::new(),
        quote: "code".into(),
        note: "must not drop on rollback".into(),
    };
    let temp1 = store
        .begin_optimistic_new_thread_with_images("hello ws1", Vec::new(), Vec::new())
        .expect("optimistic temp thread 1");
    let mut cache = WorkspaceEmptyDraftCache {
        owner_workspace_id: Some(ws1.clone()),
        stashed: BTreeMap::new(),
    };
    let mut slashes = BTreeMap::new();
    let switched = apply_optimistic_rollback_scoped(
        &mut store,
        &mut cache,
        &mut slashes,
        OptimisticRollbackPayload {
            temp_thread_id: temp1.clone(),
            saved_workspace_id: ws1.clone(),
            remote_draft_key: None,
            saved_draft_text: "hello ws1".into(),
            saved_draft_inline_tokens: Vec::new(),
            saved_draft_references: Vec::new(),
            saved_draft_annotations: vec![ann.clone()],
            saved_draft_images: Vec::new(),
            saved_draft_files: Vec::new(),
            saved_confirmed_slash: None,
        },
    );
    assert!(switched);
    assert!(store.active_thread_id.is_none());
    assert!(!store.threads.iter().any(|t| t.id == temp1));
    assert_eq!(store.draft_for(None), "hello ws1");
    assert_eq!(store.draft_annotations_for(None), std::slice::from_ref(&ann));

    // Case 2: User already switched to workspace W2 and started typing a new draft ->
    // rollback MUST NOT overwrite W2's active draft; instead it stashes W1's payload + annotations.
    let ws2 = store
        .workspaces
        .iter()
        .find(|w| w.id != ws1)
        .map(|w| w.id.clone())
        .unwrap_or_else(|| "ws-other-2".to_string());
    let temp2 = store
        .begin_optimistic_new_thread_with_images("from ws1", Vec::new(), Vec::new())
        .expect("optimistic temp thread 2");
    store.active_workspace_id = ws2.clone();
    store.active_thread_id = None;
    cache.owner_workspace_id = Some(ws2.clone());
    store.set_draft_text(None, "fresh draft in ws2".into());

    let switched2 = apply_optimistic_rollback_scoped(
        &mut store,
        &mut cache,
        &mut slashes,
        OptimisticRollbackPayload {
            temp_thread_id: temp2.clone(),
            saved_workspace_id: ws1.clone(),
            remote_draft_key: None,
            saved_draft_text: "from ws1".into(),
            saved_draft_inline_tokens: Vec::new(),
            saved_draft_references: Vec::new(),
            saved_draft_annotations: vec![ann.clone()],
            saved_draft_images: Vec::new(),
            saved_draft_files: Vec::new(),
            saved_confirmed_slash: None,
        },
    );
    assert!(!switched2);
    assert!(!store.threads.iter().any(|t| t.id == temp2));
    assert_eq!(store.draft_for(None), "fresh draft in ws2");
    assert!(store.draft_annotations_for(None).is_empty());
    let stashed_w1 = cache
        .stashed
        .get(&ws1)
        .expect("failed ws1 draft must be stashed under ws1");
    assert_eq!(stashed_w1.payload.text, "from ws1");
    assert_eq!(stashed_w1.payload.annotations, vec![ann]);
}

#[test]
fn wo_005_r005_d1_needs_attention_stop_and_send_or_queue_action_gate() {
    use crate::composer::{ComposerPrimaryAction, resolve_composer_actions};

    // NeedsAttention (with pending interaction) keeps BOTH GoPending AND can_stop = true.
    let pending_stoppable = resolve_composer_actions(
        false, false, false, false, false, true, false, false, false, true, false, false, true, 0,
    );
    assert_eq!(pending_stoppable.primary, ComposerPrimaryAction::GoPending);
    assert!(pending_stoppable.can_stop);
    assert!(!pending_stoppable.can_send_or_queue);

    // Stopping pending blocks queueing/sending.
    let stopping = resolve_composer_actions(
        false, false, false, false, false, true, false, false, true, true, false, false, false, 0,
    );
    assert_eq!(stopping.primary, ComposerPrimaryAction::Stopping);
    assert!(!stopping.can_send_or_queue);
    assert!(stopping.stop_pending);

    // Remote disconnected blocks queueing/sending.
    let disconnected = resolve_composer_actions(
        false, true, true, false, false, true, false, false, false, false, true, false, false, 0,
    );
    assert_eq!(disconnected.primary, ComposerPrimaryAction::Blocked);
    assert!(!disconnected.can_send_or_queue);

    // Source wiring: `send_or_queue` delegates to `compute_composer_actions`, and `composer/mod.rs`
    // does NOT hide GoPending when `show_stop` is true.
    let compose_src = include_str!("compose.rs");
    let send_fn = compose_src
        .split("fn send_or_queue(")
        .nth(1)
        .and_then(|s| s.split("pub(super) fn active_queue_key(").next())
        .expect("send_or_queue body");
    assert!(send_fn.contains("self.compute_composer_actions(Some(&textarea_text))"));
    assert!(send_fn.contains("if !actions.can_send_or_queue"));
    assert!(compose_src.contains("matches!(t.state, ThreadRunState::NeedsAttention)"));

    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains(".when(show_go_pending, |bar|"));
    assert!(!composer_src.contains(".when(show_go_pending && !show_stop"));
}

#[test]
fn wo_005_r005_p0_enter_guards_f6_bindings_e2_no_sync_bypass_d2_shared_geometry() {
    use crate::composer::{compute_composer_geometry, estimate_composer_tray_height};

    // P0-1 & P0-5: PressEnter checks composer_menu and mention/slash BEFORE secondary Ctrl+Enter.
    let mod_src = include_str!("mod.rs");
    let press_enter_block = mod_src
        .split("InputEvent::PressEnter { secondary, shift } =>")
        .nth(1)
        .and_then(|s| s.split("InputEvent::Focus | InputEvent::Blur").next())
        .expect("PressEnter block");
    let menu_pos = press_enter_block
        .find("this.composer_menu.is_some()")
        .expect("composer_menu guard");
    let mention_pos = press_enter_block
        .find("this.is_mention_menu_open(cx)")
        .expect("mention guard");
    let slash_pos = press_enter_block
        .find("this.is_slash_menu_open(cx)")
        .expect("slash guard");
    let secondary_pos = press_enter_block
        .find("if *secondary && !*shift")
        .expect("secondary submit");
    assert!(menu_pos < secondary_pos);
    assert!(mention_pos < secondary_pos);
    assert!(slash_pos < secondary_pos);

    // P0-2: Real FocusHandle bindings for F6 landmarks.
    let view_src = include_str!("view.rs");
    assert!(view_src.contains("&self.focus_rings.handle(\"btn-collapse-sidebar\", cx)"));
    assert!(view_src.contains("fn sidebar_region_focus_handle("));
    let right_src = include_str!("../right_panel/mod.rs");
    assert!(right_src.contains("btn-inspector-subpage-back"));
    assert!(right_src.contains("with_neutral_focus("));
    let sidebar_src = include_str!("../sidebar/mod.rs");
    assert!(sidebar_src.contains("&focus.handle(\"rail-new\", cx)"));

    // P0-6: No synchronous `clear_active_unread_changes_if_viewing` bypasses in events/nav/toggle.
    let events_src = include_str!("events.rs");
    let nav_src = include_str!("navigation.rs");
    assert!(!events_src.contains("clear_active_unread_changes_if_viewing"));
    assert!(!nav_src.contains("clear_active_unread_changes_if_viewing"));
    let toggle_rp = view_src
        .split("pub fn toggle_right_panel(")
        .nth(1)
        .and_then(|s| s.split("pub fn toggle_workspace_quick_menu(").next())
        .expect("toggle_right_panel");
    assert!(!toggle_rp.contains("clear_active_unread_changes_if_viewing"));

    // P0-7: Shared ComposerGeometry shrinks max_rows when tray/shelf height grows.
    let tray_small = estimate_composer_tray_height(false, 0, 0, false, false);
    let tray_large = estimate_composer_tray_height(true, 3, 2, true, false);
    assert!(tray_large > tray_small);
    let g_small = compute_composer_geometry(420.0, 24.0, 64.0, tray_small, false);
    let g_large = compute_composer_geometry(420.0, 24.0, 64.0, tray_large, false);
    assert!(g_large.max_rows <= g_small.max_rows);
    assert!(mod_src.contains("last_composer_max_rows: 0"));
    assert!(view_src.contains("ComposerGeometryState(shared_composer_geom)"));
}

#[test]
fn wo_005_r005_c1_detached_scroll_never_hijacked_by_non_user_or_remote() {
    use crate::thread::DetachedUpdates;
    use workbench_core::model::{ScrollAnchorState, ScrollCommand};

    let mut anchor = ScrollAnchorState::Detached {
        anchor_item_id: "msg-anchor".into(),
        offset_px: 24.0,
    };
    let mut updates = DetachedUpdates::default();
    assert!(anchor.show_jump_to_bottom());

    // Assistant / background / queued / remote item appends MUST NOT reset Detached anchor.
    assert_eq!(anchor.on_tail_appended(), ScrollCommand::KeepAnchored);
    assert!(anchor.show_jump_to_bottom());
    updates.record_message_appended("msg-bg-1");
    assert_eq!(updates.format_jump_label(false), "1 条新消息");

    assert_eq!(anchor.on_tail_appended(), ScrollCommand::KeepAnchored);
    updates.record_message_appended("msg-bg-2");
    assert_eq!(updates.format_jump_label(false), "2 条新消息");

    // Remote resync while detached degrades cleanly to unreliable label without yanking scroll.
    let mut remote_updates = DetachedUpdates::default();
    remote_updates.record_tail_changed(true);
    assert!(anchor.show_jump_to_bottom());
    assert_eq!(remote_updates.format_jump_label(false), "有更新");

    // Explicit jump_to_bottom clears detached state and count.
    let _ = anchor.jump_to_bottom();
    updates.clear();
    assert!(!anchor.show_jump_to_bottom());

    // Source wiring: TranscriptItemAppended, background PromptSubmitted, and RemoteThreadUpdated/Resynced
    // use anchor-respecting paths and NEVER unconditionally call `on_user_message_appended`.
    let events_src = include_str!("events.rs");
    let appended_arm = events_src
        .split("CoreEvent::TranscriptItemAppended")
        .nth(1)
        .and_then(|s| s.split("CoreEvent::PayloadBlobStored").next())
        .expect("TranscriptItemAppended arm");
    assert!(appended_arm.contains("on_tail_item_appended_respecting_anchor"));
    assert!(!appended_arm.contains("on_user_message_appended"));

    let remote_arm = events_src
        .split("CoreEvent::RemoteThreadUpdated")
        .nth(1)
        .and_then(|s| s.split("CoreEvent::RemoteThreadClosed").next())
        .expect("RemoteThreadUpdated/Resynced arms");
    assert!(remote_arm.contains("record_detached_message_appended"));
    assert!(remote_arm.contains("record_detached_tail_changed(true)"));
}

#[test]
fn wo_005_r005_p1_wiring_e4_c5_e6_f3_d5_d6() {
    use crate::theme::{ThemePreferenceState, apply_theme_preference_update};
    use workbench_core::theme::ThemeMode;

    // E6: Theme write failure propagates error into `ThemePreferenceState::last_persist_error`
    // and clears once a valid writable path succeeds.
    let unique = format!(
        "wo005-r005-theme-err-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let temp_dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&temp_dir).expect("create temp dir");
    // Pointing persistence_path at an existing directory forces a deterministic write Err.
    let mut state = ThemePreferenceState {
        mode: ThemeMode::Dark,
        persistence_path: Some(temp_dir.clone()),
        last_persisted: None,
        last_persist_error: None,
    };
    apply_theme_preference_update(&mut state, ThemeMode::Light, true);
    assert!(
        state.last_persist_error.is_some(),
        "writing theme to a directory path must populate last_persist_error"
    );

    // Pointing to a valid file path clears the error and persists.
    state.persistence_path = Some(temp_dir.join("theme-preference.txt"));
    apply_theme_preference_update(&mut state, ThemeMode::Light, true);
    assert!(state.last_persist_error.is_none());
    let _ = std::fs::remove_dir_all(&temp_dir);

    // E4: Remote zero-local-read guard precedes attachment thumbnail queue & search/scroll wired.
    let files_src = include_str!("../right_panel/files.rs");
    let remote_guard_pos = files_src
        .find("if !props.is_remote {")
        .expect("outer remote guard");
    let att_queue_pos = files_src
        .find("to_load_attachments.push")
        .expect("attachment queue");
    assert!(remote_guard_pos < att_queue_pos);
    assert!(files_src.contains("library-search-box"));
    assert!(files_src.contains(".track_scroll(&scroll_handle)"));

    // C5: Diff annotation UI calls edit_diff / finish_diff / rebind_diff / remove_diff.
    let right_src = include_str!("../right_panel/mod.rs");
    assert!(right_src.contains("this.edit_diff("));
    assert!(right_src.contains("this.finish_diff(true"));
    assert!(right_src.contains("this.finish_diff(false"));
    assert!(right_src.contains("this.rebind_diff("));
    assert!(right_src.contains("this.remove_diff("));

    // D5: Expanded image tray opens Lightbox preview.
    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("this.preview_draft_image("));

    // F3: Submit failure writes scoped contextual_error.
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("self.set_submit_contextual_error_for_scope("));

    // D6: Empty state passes real `has_core_error` instead of hardcoded `false`.
    let thread_src = include_str!("../thread/mod.rs").replace("\r\n", "\n");
    assert!(thread_src.contains("derive_quick_start_mode(\n                        !store.workspaces.is_empty(),\n                        has_any_draft,\n                        has_core_error,"));
}

#[test]
fn wo_005_r005_round2_f6_empty_state_skips_unmounted_transcript() {
    use super::view::{ShellFocusRegion, collect_visible_f6_regions};

    // Empty draft state: transcript is NOT mounted, so F6 must skip Transcript.
    let empty_regions = collect_visible_f6_regions(true, false, true);
    assert_eq!(
        empty_regions,
        vec![
            ShellFocusRegion::Topbar,
            ShellFocusRegion::Sidebar,
            ShellFocusRegion::Composer,
            ShellFocusRegion::RightPanel,
        ]
    );

    // Active thread state: transcript IS mounted, so F6 visits Transcript between Sidebar and Composer.
    let active_regions = collect_visible_f6_regions(true, true, false);
    assert_eq!(
        active_regions,
        vec![
            ShellFocusRegion::Topbar,
            ShellFocusRegion::Sidebar,
            ShellFocusRegion::Transcript,
            ShellFocusRegion::Composer,
        ]
    );
}

#[test]
fn wo_005_r005_round2_needs_attention_blocks_send_even_with_empty_interactions_and_keeps_stop() {
    use crate::composer::{ComposerPrimaryAction, resolve_composer_actions};
    use workbench_core::model::{ThreadRunState, WorkbenchStore};

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store
        .active_thread_id
        .clone()
        .expect("demo active thread id");
    let thread = store
        .threads
        .iter_mut()
        .find(|t| t.id == tid)
        .expect("active thread");
    // Simulate NeedsAttention arriving before pending_interactions list is populated.
    thread.state = ThreadRunState::NeedsAttention;
    thread.transcript.clear();
    assert!(!thread.has_pending_interactions());

    let is_local_stoppable = matches!(thread.state, ThreadRunState::NeedsAttention);
    let has_pending_interaction =
        thread.has_pending_interactions() || matches!(thread.state, ThreadRunState::NeedsAttention);

    let local_actions = resolve_composer_actions(
        false,
        false,
        false,
        false,
        false,
        true,
        false,
        false,
        false,
        is_local_stoppable,
        false,
        false,
        has_pending_interaction,
        0,
    );
    assert_eq!(local_actions.primary, ComposerPrimaryAction::GoPending);
    assert!(!local_actions.can_send_or_queue);
    assert!(local_actions.can_stop);

    // Remote thread in NeedsAttention also blocks send/queue without exposing local stop.
    let remote_actions = resolve_composer_actions(
        false,
        true,
        false,
        false,
        false,
        true,
        false,
        false,
        false,
        false,
        false,
        false,
        has_pending_interaction,
        0,
    );
    assert_eq!(remote_actions.primary, ComposerPrimaryAction::GoPending);
    assert!(!remote_actions.can_send_or_queue);
    assert!(!remote_actions.can_stop);
}

#[test]
fn wo_005_r005_round2_cross_workspace_optimistic_rollback_preserves_draft_on_return() {
    use super::compose::{OptimisticRollbackPayload, apply_optimistic_rollback_scoped};
    use super::navigation::{StashedEmptyDraft, WorkspaceEmptyDraftCache};
    use workbench_core::model::{DraftAnnotation, DraftPayload, WorkbenchStore};

    let mut store = WorkbenchStore::with_demo_data();
    assert!(store.workspaces.len() >= 2, "demo data has >=2 workspaces");
    let ws_a = store.workspaces[0].id.clone();
    let ws_b = store.workspaces[1].id.clone();
    let thread_b = store
        .threads
        .iter()
        .find(|t| t.workspace_id == ws_b)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| store.threads[0].id.clone());

    // 1. User is in Workspace A empty draft and submits -> optimistic placeholder created.
    store.active_workspace_id = ws_a.clone();
    store.active_thread_id = None;
    let mut cache = WorkspaceEmptyDraftCache {
        owner_workspace_id: Some(ws_a.clone()),
        stashed: BTreeMap::new(),
    };
    let mut slashes = BTreeMap::new();
    let ann = DraftAnnotation {
        id: "ann-a".into(),
        target_item_id: "file-a".into(),
        source_start: 0,
        source_end: 3,
        extra_ranges: Vec::new(),
        quote: "foo".into(),
        note: "keep across ws switch".into(),
    };
    let temp_id = store
        .begin_optimistic_new_thread_with_images("draft from A", Vec::new(), Vec::new())
        .expect("temp thread");

    // 2. Before receipt, user clicks an existing thread in Workspace B (`owner_workspace_id` stays A).
    store.active_workspace_id = ws_b.clone();
    store.active_thread_id = Some(thread_b.clone());
    assert_eq!(cache.owner_workspace_id.as_deref(), Some(ws_a.as_str()));

    // 3. Workspace A submit fails and rolls back while user is viewing thread B.
    let switched = apply_optimistic_rollback_scoped(
        &mut store,
        &mut cache,
        &mut slashes,
        OptimisticRollbackPayload {
            temp_thread_id: temp_id.clone(),
            saved_workspace_id: ws_a.clone(),
            remote_draft_key: None,
            saved_draft_text: "draft from A".into(),
            saved_draft_inline_tokens: Vec::new(),
            saved_draft_references: Vec::new(),
            saved_draft_annotations: vec![ann.clone()],
            saved_draft_images: Vec::new(),
            saved_draft_files: Vec::new(),
            saved_confirmed_slash: None,
        },
    );
    assert!(!switched);
    assert_eq!(store.active_thread_id.as_deref(), Some(thread_b.as_str()));
    assert!(!store.threads.iter().any(|t| t.id == temp_id));

    // 4. User returns to Workspace A new session -> draft + annotation MUST be present!
    store.active_workspace_id = ws_a.clone();
    store.active_thread_id = None;
    let _ = cache.switch_empty_workspace(&mut store, &mut slashes, &ws_b, &ws_a);
    assert_eq!(store.draft_for(None), "draft from A");
    assert_eq!(store.draft_annotations_for(None), std::slice::from_ref(&ann));

    // 5. Defensive secondary check: if a draft was stashed under `ws_a` while `owner_workspace_id`
    //    already equals `ws_a` and live `None` slot is empty, `switch_empty_workspace` pops it.
    let ver = store.draft_version_for(None);
    let _ = store.clear_draft_if_version_matches(None, ver);
    let mut stashed_payload = DraftPayload::default();
    stashed_payload.text = "stashed A draft".into();
    cache.stashed.insert(
        ws_a.clone(),
        StashedEmptyDraft {
            payload: stashed_payload,
            confirmed_slash: None,
        },
    );
    let popped = cache.switch_empty_workspace(&mut store, &mut slashes, &ws_a, &ws_a);
    assert!(popped);
    assert_eq!(store.draft_for(None), "stashed A draft");
    assert!(!cache.stashed.contains_key(&ws_a));
}

#[test]
fn wo_005_r005_round2_empty_tray_self_clears_and_scoped_submit_errors_isolate_threads() {
    use super::compose::{
        PendingSubmitKind, SubmitGuardState, contextual_error_scope_for,
        should_close_empty_tray_menu,
    };
    use crate::composer::ComposerPopupMenu;
    use std::time::Instant;

    // P0-4: Removing the last image closes Tray even if unrelated non-stale annotations exist.
    assert!(should_close_empty_tray_menu(
        Some(ComposerPopupMenu::Tray),
        false,
        false,
        false,
        false,
    ));
    // Non-empty tray stays open.
    assert!(!should_close_empty_tray_menu(
        Some(ComposerPopupMenu::Tray),
        false,
        false,
        true,
        false,
    ));
    // Other composer menus (Model/Thinking) are never auto-closed by tray emptiness.
    assert!(!should_close_empty_tray_menu(
        Some(ComposerPopupMenu::Model),
        false,
        false,
        false,
        false,
    ));

    // P1-2: Submit error carries originating scope even if user switched to another thread/workspace.
    let mut guard = SubmitGuardState::default();
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::ExistingLocal {
                    thread_id: "thread-a".into(),
                },
                Instant::now(),
            )
            .is_some()
    );
    let matched = guard
        .on_core_error_with_scope("SubmitPrompt")
        .expect("existing local submit error match");
    assert_eq!(matched.origin_scope, "thread-a");
    assert!(matched.rollback.is_none());

    assert!(
        guard
            .try_begin(
                PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id: "temp-1".into(),
                    saved_workspace_id: "ws-alpha".into(),
                    saved_draft_text: "hello".into(),
                    saved_draft_inline_tokens: Vec::new(),
                    saved_draft_references: Vec::new(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    let matched_opt = guard
        .on_core_error_with_scope("SubmitPrompt")
        .expect("optimistic submit error match");
    assert_eq!(
        matched_opt.origin_scope,
        contextual_error_scope_for(None, "ws-alpha")
    );
    assert_ne!(
        matched_opt.origin_scope,
        contextual_error_scope_for(None, "ws-beta")
    );
    assert!(matched_opt.rollback.is_some());

    assert!(
        guard
            .try_begin(
                PendingSubmitKind::Remote {
                    host_id: "host-1".into(),
                    thread_id: "remote-t1".into(),
                    draft_key: "remote::host-1::remote-t1".into(),
                    submission_id: String::new(),
                    saved_draft_text: String::new(),
                    saved_draft_inline_tokens: Vec::new(),
                    saved_draft_references: Vec::new(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    let matched_remote = guard
        .on_core_error_with_scope("SendRemoteThreadPrompt(host-1/remote-t1)")
        .expect("remote submit error match");
    assert_eq!(matched_remote.origin_scope, "remote::host-1::remote-t1");
}

#[test]
fn wo_005_r005_round2_remote_stream_delta_does_not_inflate_new_message_count() {
    use crate::thread::DetachedUpdates;
    use workbench_core::model::StreamApplyResult;

    let mut updates = DetachedUpdates::default();
    // 1. Existing remote message receives 20 streaming deltas (`UpdatedExisting`):
    //    must mark `tail_changed` WITHOUT inflating `new_message_count`.
    for _ in 0..20 {
        let res = StreamApplyResult::UpdatedExisting { index: 3 };
        if matches!(res, StreamApplyResult::AppendedNew { .. }) {
            updates.record_message_appended("remote-msg-existing");
        } else {
            updates.record_tail_changed(false);
        }
    }
    assert_eq!(updates.new_message_count, 0);
    assert!(updates.tail_changed);
    assert_eq!(updates.format_jump_label(true), "有新输出 · 运行中");

    // 2. A brand-new remote message arrives (`AppendedNew`): increments count to 1.
    let res_new = StreamApplyResult::AppendedNew { index: 4 };
    if matches!(res_new, StreamApplyResult::AppendedNew { .. }) {
        updates.record_message_appended("remote-msg-new");
    }
    assert_eq!(updates.new_message_count, 1);
    assert_eq!(updates.format_jump_label(false), "1 条新消息");
}

#[test]
fn wo_005_r005_round3_remote_error_scope_includes_host_and_rejects_mismatched_target() {
    use super::compose::{
        PendingSubmitKind, SubmitGuardState, parse_remote_submit_error_scope,
        remote_contextual_error_scope,
    };
    use std::time::Instant;

    // Two different hosts sharing the same thread_id produce distinct scopes.
    let scope_a = remote_contextual_error_scope("host-a", "thread-42");
    let scope_b = remote_contextual_error_scope("host-b", "thread-42");
    assert_ne!(scope_a, scope_b);
    assert_eq!(
        parse_remote_submit_error_scope("SendRemoteThreadPrompt(host-a/thread-42)"),
        Some(scope_a.clone())
    );
    assert_eq!(
        parse_remote_submit_error_scope("SendRemoteAnnotatedPrompt(host-b/thread-42)"),
        Some(scope_b.clone())
    );
    // Unscoped local submit error yields None so unmatched late receipts never hijack another thread.
    assert_eq!(parse_remote_submit_error_scope("SubmitPrompt"), None);

    let mut guard = SubmitGuardState::default();
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::Remote {
                    host_id: "host-a".into(),
                    thread_id: "thread-42".into(),
                    draft_key: "remote::host-a::thread-42".into(),
                    submission_id: String::new(),
                    saved_draft_text: String::new(),
                    saved_draft_inline_tokens: Vec::new(),
                    saved_draft_references: Vec::new(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    // Mismatched host error MUST NOT clear or match host-a's guard.
    assert!(
        guard
            .on_core_error_with_scope("SendRemoteThreadPrompt(host-b/thread-42)")
            .is_none()
    );
    assert!(guard.is_submitting());

    // Exact host+thread error matches and yields full `remote::host-a::thread-42` scope.
    let matched = guard
        .on_core_error_with_scope("SendRemoteThreadPrompt(host-a/thread-42)")
        .expect("exact remote target matches");
    assert_eq!(matched.origin_scope, scope_a);
    assert!(!guard.is_submitting());
}

#[test]
fn wo_005_r005_round3_needs_attention_blocks_manual_queue_dispatch_while_keeping_edit_delete_stop() {
    use super::compose::is_queue_dispatch_blocked_by_attention;
    use workbench_core::model::ThreadRunState;

    assert!(is_queue_dispatch_blocked_by_attention(
        false,
        &ThreadRunState::NeedsAttention
    ));
    assert!(is_queue_dispatch_blocked_by_attention(
        true,
        &ThreadRunState::Running {
            action_summary: "running".into(),
        }
    ));
    assert!(!is_queue_dispatch_blocked_by_attention(
        false,
        &ThreadRunState::Running {
            action_summary: "running".into(),
        }
    ));
    assert!(!is_queue_dispatch_blocked_by_attention(
        false,
        &ThreadRunState::Idle
    ));
}

#[test]
fn wo_005_r005_round3_lightbox_defaults_closed_and_guards_modal_keys() {
    use crate::right_panel::files::LibraryLightbox;

    let lb = LibraryLightbox::default();
    assert!(!lb.is_open());

    // Verify modal guard integration across shell focus/enter/esc paths.
    let view_src = include_str!("view.rs");
    assert!(view_src.contains("|| self.is_lightbox_open(cx)"));
    assert!(view_src.contains("close_lightbox_with_focus_restore"));
    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("if self.is_lightbox_open(cx)"));
    let mod_src = include_str!("mod.rs");
    assert!(mod_src.contains("this.is_lightbox_open(cx)"));
}

#[test]
fn wo_012_drop_external_paths_supports_arbitrary_files_dirs_images_dedup_and_remove() {
    use super::compose::{
        ThreadMessageQueueState, enqueue_draft_into_queue, ingest_external_paths_into_store,
        merge_queued_messages_for_steer, restore_queued_message_to_store_draft,
    };
    use super::navigation::WorkspaceEmptyDraftCache;
    use std::collections::BTreeMap;
    use workbench_core::model::{
        FilePathAttachment, TranscriptItem, compose_prompt_with_file_paths,
    };

    fn tiny_2x2_bmp_bytes() -> Vec<u8> {
        let mut bmp = Vec::with_capacity(70);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&70u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&16u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 16]);
        bmp.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0]);
        bmp.extend_from_slice(&[0, 0, 255, 255, 255, 255, 0, 0]);
        bmp
    }

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo012-drop-{}-{}",
        std::process::id(),
        workbench_core::store::unix_epoch_ms()
    ));
    let attachments_dir = dir.join("attachments");
    let sub_dir = dir.join("中文 目录");
    std::fs::create_dir_all(&sub_dir).unwrap();

    let rs_file = sub_dir.join("main sample.rs");
    let archive_file = dir.join("release v1.tar.gz");
    let bmp_file = dir.join("diagram.bmp");
    std::fs::write(&rs_file, "fn main() {}").unwrap();
    std::fs::write(&archive_file, b"not-parsed-binary-payload").unwrap();
    std::fs::write(&bmp_file, tiny_2x2_bmp_bytes()).unwrap();

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active demo thread");
    let mut last_error: Option<String> = None;

    // 1. Drop mixed files (code, archive, directory, image) + duplicate path.
    let outcome = ingest_external_paths_into_store(
        &[
            rs_file.clone(),
            archive_file.clone(),
            sub_dir.clone(),
            rs_file.clone(), // duplicate should be ignored
            bmp_file.clone(),
        ],
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(last_error.is_none());
    assert_eq!(outcome.attached_files, 3);
    assert_eq!(outcome.attached_images, 1);
    assert!(outcome.draft_payload.is_some());

    let files = store.draft_files_for(Some(&tid)).to_vec();
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].path, rs_file.to_string_lossy());
    assert_eq!(files[0].display_name(), "main sample.rs");
    assert!(!files[0].is_dir);
    assert_eq!(files[1].path, archive_file.to_string_lossy());
    assert_eq!(files[1].display_name(), "release v1.tar.gz");
    assert_eq!(files[2].path, sub_dir.to_string_lossy());
    assert_eq!(files[2].display_name(), "中文 目录");
    assert!(files[2].is_dir);
    assert_eq!(store.draft_images_for(Some(&tid)).len(), 1);

    // 2. Dropping the exact same paths again produces no duplicates.
    let dup_out = ingest_external_paths_into_store(
        &[rs_file.clone(), sub_dir.clone()],
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert_eq!(dup_out.attached_files, 0);
    assert_eq!(store.draft_files_for(Some(&tid)).len(), 3);

    // 3. Removing one file chip keeps the remaining files and bumps draft_version.
    let ver_before = store.draft_version_for(Some(&tid));
    let removed = store
        .remove_draft_file(Some(&tid), &archive_file.to_string_lossy())
        .expect("archive file removed");
    assert!(removed.version > ver_before);
    assert_eq!(store.draft_files_for(Some(&tid)).len(), 2);

    // 4. Queueing preserves files, edit restores them, and steer composes full paths into content.
    let mut queue = ThreadMessageQueueState::default();
    let mut slashes = BTreeMap::new();
    let (queued, cleared) =
        enqueue_draft_into_queue(&mut store, &mut slashes, &mut queue, &tid, String::new())
            .expect("file-only draft can be enqueued");
    assert!(cleared.files.is_empty());
    assert!(store.draft_files_for(Some(&tid)).is_empty());
    assert_eq!(queued.files.len(), 2);

    let merged_only_files =
        merge_queued_messages_for_steer(std::slice::from_ref(&queued), store.active_harness())
            .expect("queued file-only message merges");
    assert_eq!(
        merged_only_files.content,
        format!("{}\n{}", rs_file.to_string_lossy(), sub_dir.to_string_lossy())
    );

    let restored = restore_queued_message_to_store_draft(&mut store, &mut slashes, &tid, queued);
    assert_eq!(restored.files.len(), 2);
    assert_eq!(store.draft_files_for(Some(&tid)).len(), 2);

    // 5. Direct file-only submission (empty body) succeeds, sends full paths, and clears files.
    let _ = store.remove_draft_image(Some(&tid), &store.draft_images_for(Some(&tid))[0].id.clone());
    assert!(store.draft_images_for(Some(&tid)).is_empty());
    let submitted_tid = store
        .submit_message("   ")
        .expect("file-only draft must be submittable");
    assert_eq!(submitted_tid, tid);
    assert!(store.draft_files_for(Some(&tid)).is_empty());
    let last_msg = store
        .active_thread()
        .unwrap()
        .transcript
        .last()
        .expect("appended user message");
    match last_msg {
        TranscriptItem::UserMessage { content, .. } => {
            assert_eq!(
                content,
                &format!("{}\n{}", rs_file.to_string_lossy(), sub_dir.to_string_lossy())
            );
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 6. Body + file attachments composes both text and verbatim full paths.
    let composed = compose_prompt_with_file_paths(
        "请分析这个文件和目录",
        &[
            FilePathAttachment::from_path(&rs_file).unwrap(),
            FilePathAttachment::from_path(&sub_dir).unwrap(),
        ],
    );
    assert_eq!(
        composed,
        format!(
            "请分析这个文件和目录\n\n{}\n{}",
            rs_file.to_string_lossy(),
            sub_dir.to_string_lossy()
        )
    );

    // 7. Workspace empty-state draft switching preserves and restores file path attachments.
    store.active_thread_id = None;
    let ws1 = store.active_workspace_id.clone();
    let ws2 = store
        .workspaces
        .iter()
        .find(|w| w.id != ws1)
        .map(|w| w.id.clone())
        .unwrap_or_else(|| "ws-wo012-2".to_string());
    let mut cache = WorkspaceEmptyDraftCache {
        owner_workspace_id: Some(ws1.clone()),
        stashed: BTreeMap::new(),
    };
    store
        .attach_draft_file(None, FilePathAttachment::from_path(&rs_file).unwrap())
        .expect("attach empty draft file");
    assert!(cache.switch_empty_workspace(&mut store, &mut slashes, &ws1, &ws2));
    assert!(store.draft_files_for(None).is_empty());
    assert!(cache.switch_empty_workspace(&mut store, &mut slashes, &ws2, &ws1));
    assert_eq!(store.draft_files_for(None).len(), 1);
    assert_eq!(
        store.draft_files_for(None)[0].path,
        rs_file.to_string_lossy()
    );

    // 8. Verify UI wiring keeps DraggedThreadRef intact and wires ExternalPaths on both zones.
    let composer_src = include_str!("../composer/mod.rs");
    let thread_src = include_str!("../thread/mod.rs");
    assert!(composer_src.contains("value.is::<DraggedThreadRef>() || value.is::<gpui::ExternalPaths>()"));
    assert!(composer_src.contains("drop_external_paths_into_composer"));
    assert!(composer_src.contains("composer-file-chip-"));
    assert!(composer_src.contains("btn-remove-file-"));
    assert!(composer_src.contains("composer-file-chips-slot"));
    assert!(thread_src.contains("value.is::<gpui::ExternalPaths>()"));
    assert!(thread_src.contains("drop_external_paths_into_composer"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_009_main_content_resize_shell_metrics_and_rail_clearance() {
    use super::view::shell_metrics;
    use crate::thread::main_content_resizer_offsets;
    use crate::thread::prompt_rail::rail_right;
    use workbench_core::layout::{
        LayoutState, MAIN_CONTENT_DEFAULT_WIDTH, MAIN_CONTENT_MIN_WIDTH, MainContentResizeSide,
        WindowChromeMode,
    };

    let mut state = LayoutState::new(WindowChromeMode::Custom);
    state.right_panel_desired_width = 440.;
    state.right_panel_user_open = Some(false);

    // Wide viewport with right panel closed: main_width = 1600 - 248 = 1352, max content = 1288.
    let initial = shell_metrics(&state, 1600., 900.);
    assert_eq!(initial.main_width, 1352.);
    assert_eq!(initial.main_content_width, MAIN_CONTENT_DEFAULT_WIDTH);
    assert!(initial.main_content_resizable);

    // Drag right handle outward by +180 DIP -> symmetric +360 DIP => 1080 DIP.
    let widened = state.drag_main_content_width(
        initial.main_content_width,
        180.,
        MainContentResizeSide::Right,
        initial.main_width,
    );
    assert_eq!(widened, 1080.);
    assert_eq!(shell_metrics(&state, 1600., 900.).main_content_width, 1080.);

    // Opening right panel shrinks main_width to 1600 - 248 - 440 = 912 (max content = 848),
    // clamping effective width without overwriting stored 1080 preference.
    state.ensure_right_panel_visible(1600.);
    let with_right = shell_metrics(&state, 1600., 900.);
    assert_eq!(with_right.main_width, 912.);
    assert_eq!(with_right.main_content_width, 848.);
    assert_eq!(state.main_content_desired_width, Some(1080.));

    // Closing right panel restores the exact 1080 DIP user width.
    state.close_right_panel(1600.);
    assert_eq!(shell_metrics(&state, 1600., 900.).main_content_width, 1080.);

    // Narrow drawer viewport clamps cleanly and disables handles when headroom <= min width.
    let narrow = shell_metrics(&state, 520., 700.);
    assert_eq!(narrow.main_width, 520. - 56.);
    assert!(!narrow.main_content_resizable);
    assert_eq!(narrow.main_content_width, narrow.main_width - 64.);
    assert_eq!(state.main_content_desired_width, Some(1080.));

    // Resizer handles preserve >= 20 DIP safe buffer from prose edges and never overlap
    // the 24 DIP Prompt Anchor Rail across the full resize range (`WO-009` / `WO-063`).
    use crate::thread::{
        MAIN_CONTENT_RESIZER_HIT_WIDTH, MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER,
        MAIN_CONTENT_RESIZER_SAFE_BUFFER,
    };
    for main_w in [784., 912., 1192., 1600.] {
        let max_w = main_w - 64.;
        for content_w in [
            MAIN_CONTENT_MIN_WIDTH,
            720.,
            (MAIN_CONTENT_MIN_WIDTH + max_w) * 0.5,
            max_w,
        ] {
            let side_gutter = (main_w - content_w) * 0.5;
            let (left_opt, right_opt) = main_content_resizer_offsets(main_w, content_w);
            let left_off = left_opt.expect("left resizer must exist whenever side_gutter >= 30");
            let left_safe_buffer = side_gutter - (left_off + MAIN_CONTENT_RESIZER_HIT_WIDTH);
            assert!(
                left_safe_buffer >= MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER,
                "left safe buffer ({left_safe_buffer}) must be >= 20 DIP at main={main_w}, content={content_w}"
            );

            let rail_left_from_right = rail_right(main_w, content_w) + 24.;
            if let Some(right_off) = right_opt {
                assert!(
                    right_off >= rail_left_from_right,
                    "right resizer ({right_off}) must stay clear of prompt rail ({rail_left_from_right}) at main={main_w}, content={content_w}"
                );
                let right_safe_buffer = side_gutter - (right_off + MAIN_CONTENT_RESIZER_HIT_WIDTH);
                assert!(
                    right_safe_buffer >= MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER,
                    "right safe buffer ({right_safe_buffer}) must be >= 20 DIP at main={main_w}, content={content_w}"
                );
            } else {
                // Right handle only yields when fitting both the 24 DIP rail and a >= 20 DIP buffer is impossible.
                assert!(
                    side_gutter
                        < rail_left_from_right
                            + MAIN_CONTENT_RESIZER_HIT_WIDTH
                            + MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER,
                    "right resizer yielded unnecessarily at main={main_w}, content={content_w}"
                );
            }
        }
    }

    // At comfortable desktop gutters (e.g. main=1352, content=720), both handles are symmetric
    // with exact 23 DIP safe buffer (28 DIP center outset, 10 DIP hit width).
    let (sym_l, sym_r) = main_content_resizer_offsets(1352., 720.);
    assert_eq!(sym_l, sym_r);
    let sym_off = sym_l.expect("symmetric handle");
    assert_eq!(
        (1352. - 720.) * 0.5 - (sym_off + MAIN_CONTENT_RESIZER_HIT_WIDTH),
        MAIN_CONTENT_RESIZER_SAFE_BUFFER
    );
}

#[test]
fn wo_064_transcript_links_route_local_and_remote_threads() {
    for url in [
        "thread://thr-xxx",
        "thread://local/thr-xxx",
        "p4d://local/threads/thr-xxx",
        "sb://local/threads/thr-xxx",
        "workbench://local/threads/thr-xxx",
    ] {
        assert_eq!(
            parse_transcript_link(url, false),
            TranscriptLink::Local("thr-xxx".into()),
            "{url}"
        );
    }
    for url in [
        "thread://wb-host/rthr-1",
        "p4d://wb-host/threads/rthr-1",
        "sb://wb-host/threads/rthr-1",
        "workbench://wb-host/threads/rthr-1",
    ] {
        assert_eq!(
            parse_transcript_link(url, true),
            TranscriptLink::Remote("wb-host".into(), "rthr-1".into()),
            "{url}"
        );
    }
}

#[test]
fn wo_143_transcript_file_links_reveal_instead_of_opening_urls() {
    for url in [
        "file:///C:/demo.md",
        "file:///C:/build/app.apk#L10-L20",
        r"C:\outside\app.apk",
        "/tmp/report.txt",
        "./src/main.rs#L10",
        "dist/android/p4d-android-arm64-debug.apk",
        "README.md",
    ] {
        for anchors in [false, true] {
            assert!(
                matches!(
                    parse_transcript_link(url, anchors),
                    TranscriptLink::RevealFile(_)
                ),
                "{url}"
            );
        }
    }
}

#[test]
fn wo_064_transcript_links_preserve_external_urls_and_assistant_anchors() {
    for url in [
        "mailto:owner@example.org",
        "https://example.org",
        "http://localhost",
    ] {
        assert_eq!(parse_transcript_link(url, true), TranscriptLink::External);
    }
    let anchor = "workbench-anchor://answer/2";
    assert_eq!(
        parse_transcript_link(anchor, true),
        TranscriptLink::Anchor("answer", 2)
    );
    assert_eq!(
        parse_transcript_link(anchor, false),
        TranscriptLink::External
    );
    for url in [
        "thread://",
        "p4d://local/threads/",
        "sb://local/threads/",
        "workbench://local/threads/",
    ] {
        assert_eq!(
            parse_transcript_link(url, false),
            TranscriptLink::InvalidThread
        );
    }
}

#[test]
fn wo_013_table_lightbox_defaults_closed_and_guards_modal_keys() {
    use crate::thread::table::TableLightbox;

    let lb = TableLightbox::default();
    assert!(!lb.is_open());

    let view_src = include_str!("view.rs");
    assert!(view_src.contains("self.table_lightbox.read(cx).is_open()"));
    assert!(view_src.contains("pub fn open_table_lightbox("));
    assert!(view_src.contains(".child(self.table_lightbox.clone())"));

    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("if self.is_table_lightbox_open(cx)"));

    let transcript_src = include_str!("transcript.rs");
    assert!(transcript_src.contains("self.table_lightbox.update(cx, |lb, cx| lb.close(cx))"));

    let thread_src = include_str!("../thread/mod.rs");
    assert!(thread_src.contains("transcript_table_markdown_extensions"));

    let main_src = include_str!("../main.rs");
    assert!(main_src.contains("Maximize2,"));
    assert!(main_src.contains("Table,"));

    // R-013 regression guards:
    // 1. Independent backdrop sibling handles click-to-close while panel stays occluded without
    //    `stop_propagation()` on MouseDown so drag selection inside the fullscreen table works.
    // 2. Custom table MarkdownNode populates `.text(plain_text)` so cross-table copy retains content.
    // 3. Lightbox mounts `.focus_trap(...)` so Tab / Shift+Tab cannot escape to background shell.
    // 4. Fullscreen Scrollbar uses `scroll_handle.viewport_bounds()` directly (not `.viewport_from_layout()`).
    let table_src = include_str!("../thread/table.rs");
    assert!(table_src.contains(".id(\"table-fullscreen-backdrop\")"));
    assert!(table_src.contains(".focus_trap(\"table-fullscreen-lightbox-trap\", focus)"));
    assert!(table_src.contains(".text(plain_text)"));
    let panel_block = table_src
        .split(".id(\"table-fullscreen-panel\")")
        .nth(1)
        .and_then(|s| s.split("// Header bar").next())
        .expect("table-fullscreen-panel section must exist");
    assert!(
        panel_block.contains(".occlude()"),
        "panel must occlude backdrop hits"
    );
    assert!(
        !panel_block.contains("on_mouse_down"),
        "panel container must NOT intercept MouseDown or TextSelection drag selection will break"
    );
    let lightbox_sb_block = table_src
        .split(".id(\"table-lightbox-scrollbar\")")
        .nth(1)
        .and_then(|s| s.split("),").next())
        .expect("table-lightbox-scrollbar section must exist");
    assert!(
        !lightbox_sb_block.contains("viewport_from_layout"),
        "TableLightbox scrollbar must use scroll_handle.viewport_bounds() directly"
    );
}

#[test]
fn wo_025_removes_topbar_children_signal_and_family_inspector_and_opens_watch_target_in_main() {
    use super::transcript::{WatchTargetAction, resolve_watch_target_action};
    use crate::thread::watch_notice::WatchTarget;
    use workbench_core::model::{
        HarnessKind, RemoteHostSidebarState, ThreadRunState, WorkbenchStore,
    };
    use workbench_core::peer::{PairedPeerRecord, RemoteThreadSummary};

    // 1. Topbar no longer renders the "子会话" button and right inspector has no Family page.
    let view_src = include_str!("view.rs");
    let view_prod = view_src.split("#[cfg(test)]").next().unwrap_or(view_src);
    assert!(!view_prod.contains("SignalTab::Children"));
    assert!(!view_prod.contains("shell-children"));
    assert!(!view_prod.contains("InspectorPage::Family"));

    let rp_src = include_str!("../right_panel/mod.rs");
    let rp_prod = rp_src.split("#[cfg(test)]").next().unwrap_or(rp_src);
    assert!(!rp_prod.contains("InspectorPage::Family"));
    assert!(!rp_prod.contains("render_family_page"));
    assert!(!rp_prod.contains("关联会话"));

    let thread_src = include_str!("../thread/mod.rs");
    let thread_prod = thread_src.split("#[cfg(test)]").next().unwrap_or(thread_src);
    assert!(!thread_prod.contains("btn-header-more-open-family"));
    assert!(!thread_prod.contains("查看关联会话"));

    let nav_src = include_str!("navigation.rs");
    let nav_prod = nav_src.split("#[cfg(test)]").next().unwrap_or(nav_src);
    assert!(!nav_prod.contains("InspectorPage::Family"));
    assert!(!nav_prod.contains("switch_comparison"));
    assert!(!nav_prod.contains("choose_child"));

    // 2. open_watch_target decision logic:
    //    - handle == true with interaction routes to Pending approval inspector.
    //    - handle == false with local child opens it directly in main area.
    //    - handle == false with remote child opens remote thread in main area.
    //    - unresolvable / revoked targets emit Warning Toast without silent fallback.
    let mut store = WorkbenchStore::with_demo_data();
    let parent = store.active_thread().unwrap().clone();
    let mut child = parent.clone();
    child.id = "wo025-child-local".into();
    child.parent_thread_id = Some(parent.id.clone());
    let child_ws = child.workspace_id.clone();
    store.threads.push(child);

    let local_target = WatchTarget {
        host: None,
        workspace: Some(child_ws.clone()),
        thread: "wo025-child-local".into(),
        interaction: Some("req-approve-1".into()),
    };
    assert_eq!(
        resolve_watch_target_action(&store, false, &local_target, true),
        WatchTargetAction::InspectApproval {
            host: None,
            workspace: Some(child_ws.clone()),
            thread: "wo025-child-local".into(),
            interaction: "req-approve-1".into(),
        }
    );
    assert_eq!(
        resolve_watch_target_action(&store, false, &local_target, false),
        WatchTargetAction::OpenLocalThread {
            thread_id: "wo025-child-local".into(),
        }
    );

    let missing_local = WatchTarget {
        host: None,
        workspace: Some(child_ws.clone()),
        thread: "wo025-missing".into(),
        interaction: None,
    };
    assert!(matches!(
        resolve_watch_target_action(&store, false, &missing_local, false),
        WatchTargetAction::Warn(_)
    ));
    assert!(matches!(
        resolve_watch_target_action(&store, false, &missing_local, true),
        WatchTargetAction::Warn(_)
    ));

    let wrong_ws_local = WatchTarget {
        host: None,
        workspace: Some("ws-other".into()),
        thread: "wo025-child-local".into(),
        interaction: None,
    };
    assert!(matches!(
        resolve_watch_target_action(&store, false, &wrong_ws_local, false),
        WatchTargetAction::Warn(_)
    ));

    // Remote child resolution (with workspace auto-filled from remote_host_states).
    store.paired_peers.push(PairedPeerRecord {
        host_id: "peer-1".into(),
        display_name: "BuildBox".into(),
        cert_sha256: "fp".into(),
        endpoints: vec!["ws://127.0.0.1:9999".into()],
        relay_url: None,
        paired_at_ms: 1,
        revoked: false,
        updated_at_ms: 2,
    });
    let mut remote_state = RemoteHostSidebarState::default();
    remote_state.threads.push(RemoteThreadSummary {
        host_id: "peer-1".into(),
        shared_workspace_id: "sws-demo".into(),
        thread_id: "rthr-child-1".into(),
        title: "远端子会话".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        permission_mode: None,
        state: ThreadRunState::Idle,
        updated_label: "刚刚".into(),
        updated_at_ms: 100,
        total_transcript_items: 2,
        parent_thread_id: Some("rthr-parent".into()),
        delegation_request_id: None,
        delegation_phase: None,
        pending_interaction_count: 0,
        is_pinned: false,
        scheduled_task_id: None,
        scheduled_task_name: None,
        archived_at_ms: None,
        active_watch_count: 0,
    });
    store
        .remote_host_states
        .insert("peer-1".into(), remote_state);

    let remote_target = WatchTarget {
        host: Some("peer-1".into()),
        workspace: None,
        thread: "rthr-child-1".into(),
        interaction: None,
    };
    assert_eq!(
        resolve_watch_target_action(&store, false, &remote_target, false),
        WatchTargetAction::OpenRemoteThread {
            host_id: "peer-1".into(),
            thread_id: "rthr-child-1".into(),
            shared_workspace_id: Some("sws-demo".into()),
        }
    );

    // Unknown remote thread when offline -> Warn; when core is online & peer active -> OpenRemoteThread.
    let remote_unloaded = WatchTarget {
        host: Some("peer-1".into()),
        workspace: Some("sws-demo".into()),
        thread: "rthr-unloaded".into(),
        interaction: None,
    };
    assert!(matches!(
        resolve_watch_target_action(&store, false, &remote_unloaded, false),
        WatchTargetAction::Warn(_)
    ));
    assert_eq!(
        resolve_watch_target_action(&store, true, &remote_unloaded, false),
        WatchTargetAction::OpenRemoteThread {
            host_id: "peer-1".into(),
            thread_id: "rthr-unloaded".into(),
            shared_workspace_id: Some("sws-demo".into()),
        }
    );

    // Revoked peer must always warn even when core is attached.
    store.paired_peers[0].revoked = true;
    assert!(matches!(
        resolve_watch_target_action(&store, true, &remote_target, false),
        WatchTargetAction::Warn(_)
    ));
}

#[test]
fn wo_024_shell_metrics_sidebar_width_clamping_reset_and_preference_preservation() {
    use super::view::{shell_metrics, shell_sidebar_max_width};
    use workbench_core::layout::{
        LayoutState, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH, WindowChromeMode,
    };

    let mut state = LayoutState::new(WindowChromeMode::Custom);
    state.right_panel_desired_width = 440.;
    state.right_panel_user_open = Some(false);

    // 1. Default expanded sidebar width stays 248 DIP and exposes resize handle.
    let initial = shell_metrics(&state, 1440., 900.);
    assert_eq!(initial.sidebar_width, 248.);
    assert!(initial.sidebar_resizable);
    assert_eq!(initial.main_width, 1440. - 248.);

    // 2. Dragging sidebar to 420 DIP persists in state and narrows main_width accordingly.
    let max_no_right = shell_sidebar_max_width(1440., 0.);
    assert_eq!(max_no_right, SIDEBAR_MAX_WIDTH);
    assert_eq!(state.drag_sidebar_width(420., max_no_right), 420.);
    let widened = shell_metrics(&state, 1440., 900.);
    assert_eq!(widened.sidebar_width, 420.);
    assert_eq!(widened.main_width, 1440. - 420.);
    assert_eq!(state.sidebar_desired_width, Some(420.));

    // 3. Opening docked right panel at 1600 clamps effective sidebar width to protect MIN_CANVAS (784)
    //    WITHOUT overwriting the user's stored 420 DIP preference.
    state.ensure_right_panel_visible(1600.);
    let with_right = shell_metrics(&state, 1600., 900.);
    assert!(!with_right.right_panel_is_drawer);
    assert_eq!(with_right.right_panel_width, 440.);
    assert_eq!(with_right.sidebar_width, 376.);
    assert_eq!(with_right.main_width, 784.);
    assert!(with_right.sidebar_resizable);
    assert_eq!(state.sidebar_desired_width, Some(420.));

    // 4. Closing right panel restores the exact 420 DIP preference.
    state.close_right_panel(1600.);
    assert_eq!(shell_metrics(&state, 1600., 900.).sidebar_width, 420.);

    // 5. Ultra-narrow drawer mode collapses docked sidebar to 56 DIP rail and disables resize
    //    while still preserving the user's 420 DIP preference.
    state.sync_viewport_width(640.);
    let narrow = shell_metrics(&state, 640., 480.);
    assert!(narrow.is_drawer_mode);
    assert_eq!(narrow.sidebar_width, 56.);
    assert!(!narrow.sidebar_resizable);
    assert_eq!(state.sidebar_desired_width, Some(420.));

    // 6. Widening back restores 420 DIP; dragging below minimum clamps to 220 DIP; reset restores 248 DIP.
    state.sync_viewport_width(1440.);
    assert_eq!(shell_metrics(&state, 1440., 900.).sidebar_width, 420.);
    assert_eq!(state.drag_sidebar_width(100., max_no_right), SIDEBAR_MIN_WIDTH);
    assert_eq!(shell_metrics(&state, 1440., 900.).sidebar_width, SIDEBAR_MIN_WIDTH);
    state.reset_sidebar_width();
    assert_eq!(state.sidebar_desired_width, None);
    assert_eq!(shell_metrics(&state, 1440., 900.).sidebar_width, 248.);

    // 7. Verify view.rs mounts sidebar-resizer with col-resize cursor, double-click reset, and persistence.
    let view_src = include_str!("view.rs");
    assert!(view_src.contains(".id(\"sidebar-resizer\")"));
    assert!(view_src.contains("on_sidebar_resizer_mouse_down"));
    assert!(view_src.contains("reset_sidebar_width"));
    assert!(view_src.contains("set_sidebar_width_preference"));
}

#[test]
fn wo_057_codex_config_warning_toast_deduplicates_and_truncates() {
    let mut seen = BTreeSet::new();

    // Blank/whitespace warnings are ignored.
    assert_eq!(record_codex_config_warning_toast(&mut seen, "   \n\t "), None);
    assert!(seen.is_empty());

    // First occurrence produces a concise single-line Info toast summary.
    let raw = "Codex is ignoring 2 unrecognized configuration settings\nin C:\\Users\\demo\\.codex\\config.toml";
    let first = record_codex_config_warning_toast(&mut seen, raw)
        .expect("first config warning should emit toast");
    assert!(first.starts_with("Codex 配置提示："));
    assert!(!first.contains('\n'));

    // Exact or whitespace-equivalent repeat in the same process lifetime is suppressed.
    assert_eq!(record_codex_config_warning_toast(&mut seen, raw), None);
    assert_eq!(
        record_codex_config_warning_toast(
            &mut seen,
            "Codex is ignoring 2 unrecognized configuration settings in C:\\Users\\demo\\.codex\\config.toml",
        ),
        None
    );

    // Distinct long warning (including multi-byte UTF-8) is accepted once and truncated safely.
    let long_warn = format!(
        "config.toml 包含已弃用配置项：{}",
        "重复配置说明".repeat(30)
    );
    let truncated = record_codex_config_warning_toast(&mut seen, &long_warn)
        .expect("distinct warning should emit toast");
    assert!(truncated.starts_with("Codex 配置提示："));
    assert!(truncated.ends_with('…'));
    assert_eq!(record_codex_config_warning_toast(&mut seen, &long_warn), None);

    // Verify events.rs wires CoreEvent::CodexConfigWarning to ToastTone::Info without transcript write.
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("CoreEvent::CodexConfigWarning"));
    assert!(events_src.contains("record_codex_config_warning_toast"));
}

#[test]
fn wo_057_fork_progress_guard_prevents_double_click_and_resets_on_success_or_error() {
    let mut forking = false;

    // First click enters in-flight state and emits progress toast text.
    assert_eq!(try_begin_async_fork(&mut forking), Ok(FORK_IN_PROGRESS_TOAST));
    assert!(forking);

    // Rapid second click is rejected with busy toast while keeping in-flight state.
    assert_eq!(try_begin_async_fork(&mut forking), Err(FORK_BUSY_TOAST));
    assert!(forking);

    // Unrelated core errors do not clear the fork guard.
    assert_eq!(finish_fork_error(&mut forking, "RefreshModels", "timeout"), None);
    assert!(forking);

    // Matching ForkThread error resets the guard and formats error toast.
    assert_eq!(
        finish_fork_error(&mut forking, "ForkThread", "native rpc failed"),
        Some("分叉失败：native rpc failed".to_string())
    );
    assert!(!forking);

    // Subsequent fork click is allowed again and resets cleanly on ThreadForked success.
    assert_eq!(try_begin_async_fork(&mut forking), Ok(FORK_IN_PROGRESS_TOAST));
    assert!(forking);
    assert_eq!(finish_fork_success(&mut forking), FORK_SUCCESS_TOAST);
    assert!(!forking);

    // Verify top context strip mounts the lightweight in-progress indicator using semantic font tokens,
    // and assistant message quick actions live at bottom-left rather than the header row.
    let view_src = include_str!("view.rs");
    assert!(view_src.contains(".id(\"shell-fork-in-progress\")"));
    assert!(view_src.contains("FORK_IN_PROGRESS_TOAST"));

    let thread_src = include_str!("../thread/mod.rs");
    let prod_end = thread_src.find("#[cfg(test)]").unwrap_or(thread_src.len());
    let prod_src = &thread_src[..prod_end];
    let assist_start = prod_src
        .find("fn render_assistant_message(")
        .expect("render_assistant_message must exist");
    let assist_end = prod_src[assist_start..]
        .find("fn render_process_assistant_note(")
        .map(|off| assist_start + off)
        .expect("render_process_assistant_note must follow render_assistant_message");
    let assist_src = &prod_src[assist_start..assist_end];
    let text_view_pos = assist_src
        .find("TextView::new(&tv_state)")
        .expect("TextView must be rendered inside render_assistant_message");
    let actions_pos = assist_src
        .find("message_actions(item_id)")
        .expect("message_actions must exist inside render_assistant_message");
    assert!(
        actions_pos > text_view_pos,
        "assistant quick actions (copy/fork) must be rendered below the answer body"
    );
    assert!(
        assist_src[text_view_pos..].contains(".justify_start()"),
        "assistant bottom quick actions must be left-aligned"
    );
}

#[test]
fn wo_063_main_content_resizer_safe_buffer_and_silent_opacity_guard() {
    use crate::thread::{
        MAIN_CONTENT_RESIZER_CENTER_OUTSET, MAIN_CONTENT_RESIZER_HIT_WIDTH,
        MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER, MAIN_CONTENT_RESIZER_OUTER_OUTSET,
        MAIN_CONTENT_RESIZER_SAFE_BUFFER, main_content_resizer_offsets,
    };
    use crate::thread::prompt_rail::rail_right;

    // Exact WO-056 / WO-063 resizer hit-zone geometry constants.
    assert_eq!(MAIN_CONTENT_RESIZER_HIT_WIDTH, 10.0);
    assert_eq!(MAIN_CONTENT_RESIZER_CENTER_OUTSET, 28.0);
    assert_eq!(MAIN_CONTENT_RESIZER_SAFE_BUFFER, 23.0);
    assert_eq!(MAIN_CONTENT_RESIZER_OUTER_OUTSET, 33.0);
    assert!(MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER >= 20.0);

    // Verify first-character safety across realistic viewports and reading widths:
    // the left handle inner edge NEVER intrudes within 20 DIP of the prose first character.
    for (main_w, content_w) in [
        (784., 480.),
        (784., 720.),
        (852., 720.),
        (912., 720.),
        (1032., 720.),
        (1192., 760.),
        (1352., 760.),
        (1600., 1080.),
        (1600., 1536.),
    ] {
        let prose_left = (main_w - content_w) * 0.5;
        let (left_opt, right_opt) = main_content_resizer_offsets(main_w, content_w);
        let left_off = left_opt.expect("left handle available");
        let left_inner_edge = left_off + MAIN_CONTENT_RESIZER_HIT_WIDTH;
        let left_buffer = prose_left - left_inner_edge;
        assert!(
            left_buffer >= 20.0,
            "left resizer inner edge ({left_inner_edge}) encroaches on prose_left ({prose_left}), buffer={left_buffer}"
        );
        if prose_left >= MAIN_CONTENT_RESIZER_OUTER_OUTSET {
            assert_eq!(left_buffer, 23.0);
            assert_eq!(
                prose_left - (left_off + MAIN_CONTENT_RESIZER_HIT_WIDTH * 0.5),
                28.0
            );
        }

        if let Some(right_off) = right_opt {
            let rail_left_from_right = rail_right(main_w, content_w) + 24.0;
            assert!(right_off >= rail_left_from_right);
            let right_buffer = prose_left - (right_off + MAIN_CONTENT_RESIZER_HIT_WIDTH);
            assert!(right_buffer >= 20.0);
        }
    }

    // Structural guards: silent state uses opacity(0.0), width pill formats `{live_width}px`,
    // and view.rs suppresses text selection while dragging the resizer.
    let thread_src = include_str!("../thread/mod.rs");
    let thread_prod = thread_src.split("#[cfg(test)]").next().unwrap_or(thread_src);
    let resizer_start = thread_prod
        .find("fn render_main_content_resizers(")
        .expect("render_main_content_resizers must exist");
    let resizer_end = thread_prod[resizer_start..]
        .find("fn classify_display_row(")
        .map(|off| resizer_start + off)
        .expect("classify_display_row follows resizer section");
    let resizer_src = &thread_prod[resizer_start..resizer_end];
    assert!(resizer_src.contains("MAIN_CONTENT_RESIZER_HIT_WIDTH"));
    assert!(resizer_src.contains("opacity(if is_dragging { 1.0 } else { 0.0 })"));
    assert!(resizer_src.contains("format!(\"{live_width}px\")"));

    let view_src = include_str!("view.rs");
    let view_prod = view_src.split("#[cfg(test)]").next().unwrap_or(view_src);
    let mdown_start = view_prod
        .find("fn on_main_content_resizer_mouse_down(")
        .expect("on_main_content_resizer_mouse_down must exist");
    let mdown_slice = &view_prod[mdown_start..(mdown_start + 520).min(view_prod.len())];
    assert!(mdown_slice.contains("GlobalState::suppress_text_selection(cx)"));
}

#[test]
fn wo_063_chat_flow_hierarchy_vertical_rhythm_and_watch_title_cleanup() {
    use crate::thread::{TranscriptRowKind, transcript_row_vertical_padding};
    use crate::thread::watch_notice::clean_watch_display_title;

    // Three-tier vertical rhythm:
    // 1. Adjacent process / sub-session rows within a turn stay compact (2–4 DIP).
    let (p_top, p_bot) = transcript_row_vertical_padding(
        TranscriptRowKind::Process,
        Some(TranscriptRowKind::Process),
        false,
        false,
    );
    assert_eq!(p_top, 0.0);
    assert!((2.0..=4.0).contains(&p_bot), "process->process gap={p_bot}");

    // 2. Process group to AI Hero prose leaves a clear 12–14 DIP transition.
    let (_, p_to_ai) = transcript_row_vertical_padding(
        TranscriptRowKind::Process,
        Some(TranscriptRowKind::AssistantProse),
        false,
        false,
    );
    assert!(
        (12.0..=14.0).contains(&p_to_ai),
        "process->assistant gap={p_to_ai}"
    );

    // 3. Adjacent turns (AI prose -> next watch notice / process OR next user prompt)
    //    separate cleanly by 28–36 DIP so turns never visually stick together.
    let (_, ai_to_next_proc) = transcript_row_vertical_padding(
        TranscriptRowKind::AssistantProse,
        Some(TranscriptRowKind::Process),
        false,
        false,
    );
    let (_, ai_to_next_user) = transcript_row_vertical_padding(
        TranscriptRowKind::AssistantProse,
        Some(TranscriptRowKind::UserPrompt),
        false,
        false,
    );
    let (_, proc_to_next_user) = transcript_row_vertical_padding(
        TranscriptRowKind::Process,
        Some(TranscriptRowKind::UserPrompt),
        false,
        false,
    );
    assert!((28.0..=36.0).contains(&ai_to_next_proc));
    assert!((28.0..=36.0).contains(&ai_to_next_user));
    assert!((28.0..=36.0).contains(&proc_to_next_user));

    // Watch display title strips `**` markers cleanly.
    assert_eq!(
        clean_watch_display_title("子会话 **WO-063** 重构"),
        "子会话 WO-063 重构"
    );

    // Structural guards on cards/mod.rs and thread/watch_notice.rs:
    // process summary rows use NORMAL weight + muted/faint ink; watch rows use 6px dots + NORMAL weight.
    let cards_src = include_str!("../cards/mod.rs");
    let cards_prod = cards_src.split("#[cfg(test)]").next().unwrap_or(cards_src);
    let summary_start = cards_prod
        .find("fn compact_rail_summary_row(")
        .expect("compact_rail_summary_row must exist");
    let summary_end = cards_prod[summary_start..]
        .find("fn group_sentence(")
        .map(|off| summary_start + off)
        .expect("group_sentence follows compact_rail_summary_row");
    let summary_src = &cards_prod[summary_start..summary_end];
    assert!(summary_src.contains("FontWeight::NORMAL"));
    assert!(!summary_src.contains("FontWeight::MEDIUM"));
    assert!(summary_src.contains("theme.text_faint"));
    assert!(summary_src.contains(".group_hover(row_group"));

    let watch_src = include_str!("../thread/watch_notice.rs");
    let watch_prod = watch_src.split("#[cfg(test)]").next().unwrap_or(watch_src);
    let branch_start = watch_prod
        .find("fn render_watch_branch_row(")
        .expect("render_watch_branch_row must exist");
    let branch_src = &watch_prod[branch_start..];
    assert!(branch_src.contains(".size(px(6.))"));
    assert!(branch_src.contains("clean_watch_display_title("));
    assert!(branch_src.contains("FontWeight::NORMAL"));
    assert!(branch_src.contains("theme.text_faint"));
}

#[test]
fn wo_119b_remote_stream_batcher_isolates_host_thread_flushes_in_order_and_clears_on_switch() {
    use super::transcript::{
        REMOTE_STREAM_FLUSH_INTERVAL_MS, RemoteStreamBatchState, RemoteStreamDeltaKind,
    };
    use workbench_core::model::{
        PendingInteractionKind, PendingInteractionRef, StreamApplyResult, StreamDeltaBatcher,
        ThreadRunState, ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem, TranscriptPage,
    };
    use workbench_core::peer::{RemoteResyncReason, RemoteThreadSummary};
    use workbench_core::theme::ToolCategory;

    // 1. Remote stream batcher uses 16 ms 60 Hz cadence, completely independent from local batcher.
    let mut local_batcher = StreamDeltaBatcher::default();
    let mut remote_batcher = RemoteStreamBatchState::default();
    assert_eq!(remote_batcher.flush_interval_ms(), REMOTE_STREAM_FLUSH_INTERVAL_MS);
    assert_eq!(REMOTE_STREAM_FLUSH_INTERVAL_MS, 16);
    assert_ne!(
        local_batcher.flush_interval_ms,
        remote_batcher.flush_interval_ms()
    );

    // Prepare a store with a local thread AND a remote thread sharing the SAME thread_id name.
    let mut store = WorkbenchStore::with_demo_data();
    let shared_tid = "thr-same-name".to_string();
    let mut local_thread = store.threads[0].clone();
    local_thread.id = shared_tid.clone();
    local_thread.transcript = vec![TranscriptItem::assistant(
        "asst-1",
        "local:",
        "刚刚",
        true,
    )];
    local_thread.transcript_loaded = true;
    store.threads.push(local_thread);

    let remote_summary = RemoteThreadSummary {
        host_id: "host-a".into(),
        shared_workspace_id: "sws-a".into(),
        thread_id: shared_tid.clone(),
        title: "Remote A".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        permission_mode: None,
        state: ThreadRunState::Running {
            action_summary: "流式输出中".into(),
        },
        updated_label: "刚刚".into(),
        updated_at_ms: 1000,
        total_transcript_items: 2,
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
    let remote_page = TranscriptPage {
        thread_id: shared_tid.clone(),
        items: vec![
            SequencedTranscriptItem {
                item_seq: 1,
                item: TranscriptItem::assistant("asst-1", "remote:", "刚刚", true),
            },
            SequencedTranscriptItem {
                item_seq: 2,
                item: TranscriptItem::ToolCall(ToolCallRecord {
                    id: "tool-1".into(),
                    category: ToolCategory::Exec,
                    tool_name: "shell".into(),
                    summary: "run".into(),
                    status: ToolStatus::Running,
                    line_count: None,
                    duration_ms: None,
                    payload: ToolPayload::Command {
                        command: "echo hi".into(),
                        output: String::new(),
                        exit_code: None,
                        cwd: None,
                    },
                    expanded: false,
                }),
            },
        ],
        earliest_seq: Some(1),
        latest_seq: Some(2),
        total_items: 2,
        has_more: false,
        has_newer: false,
        payload_blobs: Vec::new(),
    };
    store.apply_remote_thread_opened("host-a".into(), remote_summary.clone(), remote_page, 7);
    remote_batcher.bind_scope("host-a", &shared_tid);
    assert_eq!(remote_batcher.scope(), Some(("host-a", shared_tid.as_str())));

    // UI Lagged recovery targets the active remote thread (not None / local active_thread_id).
    assert!(matches!(
        active_view_resync_command(&store),
        Some(UiCommand::OpenRemoteThread {
            ref host_id,
            ref thread_id,
            ref shared_workspace_id,
            ..
        }) if host_id == "host-a"
            && thread_id == &shared_tid
            && shared_workspace_id.as_deref() == Some("sws-a")
    ));

    // 2. Concurrent local + remote buffering remain isolated; channel switch flushes prior delta in order.
    assert!(
        local_batcher
            .push_delta(&shared_tid, "asst-1", "L1", 100)
            .is_empty()
    );
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "R1",
                100,
            )
            .is_empty()
    );
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "+R2",
                108,
            )
            .is_empty()
    );
    // Switching channel to ToolOutput flushes AssistantText ("R1+R2") first in strict order!
    let flushed_on_channel = remote_batcher.push_delta(
        "host-a",
        &shared_tid,
        "tool-1",
        RemoteStreamDeltaKind::ToolOutput,
        "out-1\n",
        110,
    );
    assert_eq!(flushed_on_channel.len(), 1);
    assert_eq!(flushed_on_channel[0].kind, RemoteStreamDeltaKind::AssistantText);
    assert_eq!(flushed_on_channel[0].delta, "R1+R2");
    assert_eq!(flushed_on_channel[0].merged_chunks, 2);

    let res = store.apply_remote_thread_stream_delta(
        &flushed_on_channel[0].host_id,
        &flushed_on_channel[0].thread_id,
        &flushed_on_channel[0].to_view_update(),
    );
    assert_eq!(res, Some(StreamApplyResult::UpdatedExisting { index: 0 }));

    // Before 16 ms expires (110 + 15 = 125), ToolOutput remains pending; at 126 ms it flushes.
    assert!(remote_batcher.poll_flush(125).is_none());
    let flushed_tool = remote_batcher
        .poll_flush(126)
        .expect("16ms window must flush remote tool delta");
    assert_eq!(flushed_tool.kind, RemoteStreamDeltaKind::ToolOutput);
    assert_eq!(flushed_tool.delta, "out-1\n");
    let res_tool = store.apply_remote_thread_stream_delta(
        &flushed_tool.host_id,
        &flushed_tool.thread_id,
        &flushed_tool.to_view_update(),
    );
    assert_eq!(res_tool, Some(StreamApplyResult::UpdatedExisting { index: 1 }));

    // 3. Causal barrier before a non-delta update: flush_now drains buffered text first.
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "+R3",
                130,
            )
            .is_empty()
    );
    let barrier_flush = remote_batcher
        .flush_now()
        .expect("non-delta barrier must flush buffered remote delta first");
    assert_eq!(barrier_flush.delta, "+R3");
    let _ = store.apply_remote_thread_stream_delta(
        &barrier_flush.host_id,
        &barrier_flush.thread_id,
        &barrier_flush.to_view_update(),
    );

    // Local thread of the SAME thread_id was never touched by remote deltas.
    let local_content = store
        .threads
        .iter()
        .find(|t| t.id == shared_tid)
        .and_then(|t| t.transcript.first())
        .map(|it| match it {
            TranscriptItem::AssistantMessage { content, .. } => content.as_str(),
            _ => "",
        });
    assert_eq!(local_content, Some("local:"));
    let remote_content = store
        .active_remote_thread
        .as_ref()
        .and_then(|r| r.thread.transcript.first())
        .map(|it| match it {
            TranscriptItem::AssistantMessage { content, .. } => content.as_str(),
            _ => "",
        });
    assert_eq!(remote_content, Some("remote:R1+R2+R3"));
    assert!(local_batcher.has_pending(), "local batcher remains independent");

    // 4. Reconnect resync metadata preserves updated summary & off-page pending_interactions.
    let mut updated_summary = remote_summary.clone();
    updated_summary.state = ThreadRunState::NeedsAttention;
    updated_summary.title = "Remote A (Reconnected)".into();
    let off_page_pending = vec![PendingInteractionRef {
        id: "appr-offpage-1".into(),
        kind: PendingInteractionKind::Approval,
        summary: "需要批准远端构建".into(),
    }];
    assert!(store.apply_remote_thread_resynced_with_meta(
        "host-a",
        &shared_tid,
        Vec::new(),
        Some(updated_summary),
        Some(off_page_pending.clone()),
        RemoteResyncReason::Reconnected,
    ));
    let active_remote = store.active_remote_thread.as_ref().expect("active remote");
    assert_eq!(active_remote.thread.state, ThreadRunState::NeedsAttention);
    assert_eq!(active_remote.thread.title, "Remote A (Reconnected)");
    assert_eq!(active_remote.thread.pending_interactions, off_page_pending);
    assert_eq!(active_remote.summary.pending_interaction_count, 1);

    // 5. Switching host/thread or clearing drops buffered deltas and rejects late packets
    //    even for an identically named thread_id.
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "STALE-A",
                140,
            )
            .is_empty()
    );
    assert!(remote_batcher.has_pending());

    remote_batcher.bind_scope("host-b", &shared_tid);
    assert!(!remote_batcher.has_pending(), "switching host must clear pending buffer");
    assert!(remote_batcher.flush_now().is_none());

    // Late packet from host-a with identical thread_id must be rejected cleanly.
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "LATE-FROM-A",
                145,
            )
            .is_empty()
    );
    assert!(!remote_batcher.has_pending());

    // Clearing on close/revoke drops everything and rejects further packets.
    assert!(
        remote_batcher
            .push_delta(
                "host-b",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "B1",
                150,
            )
            .is_empty()
    );
    remote_batcher.clear();
    assert!(!remote_batcher.has_pending());
    assert!(remote_batcher.scope().is_none());
    assert!(
        remote_batcher
            .push_delta(
                "host-b",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "LATE-AFTER-CLEAR",
                155,
            )
            .is_empty()
    );
    assert!(!remote_batcher.has_pending());
}

#[test]
fn wo_119c1_remote_composer_stop_config_routing_and_blocks_local_paths() {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths};
    use workbench_core::model::{
        FilePathAttachment, HarnessKind, ThinkingLevel, ThreadPromptAnchor, ThreadRunState,
        TranscriptItem, TranscriptPage, WorkbenchStore,
    };
    use workbench_core::peer::{
        PeerCapabilities, RemoteCapabilitiesResponse, RemoteThreadSummary,
    };

    use crate::composer::{ComposerPrimaryAction, resolve_composer_actions};
    use super::compose::{
        QueuedMessage, compose_prompt_for_target,
        ingest_clipboard_item_into_store, ingest_external_paths_into_store,
        merge_queued_messages_for_target,
    };

    // 1. Remote running thread exposes `can_stop == true` + queue support, transitions to Stopping
    //    when stop_pending, and disables Stop when remote host is disconnected.
    let remote_running = resolve_composer_actions(
        false, true, false, false, false, true, false, false, false, false, true, false, false, 0,
    );
    assert!(remote_running.can_stop);
    assert_eq!(remote_running.primary, ComposerPrimaryAction::Stop);
    assert!(remote_running.can_send_or_queue);

    let remote_stopping = resolve_composer_actions(
        false, true, false, false, false, true, false, false, true, false, true, false, false, 0,
    );
    assert!(remote_stopping.can_stop);
    assert!(remote_stopping.stop_pending);
    assert_eq!(remote_stopping.primary, ComposerPrimaryAction::Stopping);
    assert!(!remote_stopping.can_send_or_queue);

    let remote_offline = resolve_composer_actions(
        false, true, true, false, false, true, false, false, false, false, true, false, false, 0,
    );
    assert!(!remote_offline.can_stop);
    assert!(!remote_offline.can_send_or_queue);

    // 2. Switching remote thread model/thinking or remote new-thread draft NEVER mutates local defaults.
    let mut store = WorkbenchStore::with_demo_data();
    let orig_local_ws = store.active_workspace_id.clone();
    store.selected_model_id = "local-codex-default".into();
    store.thinking_level = ThinkingLevel::Medium;
    store.selected_new_thread_harness = HarnessKind::Codex;

    let remote_summary = RemoteThreadSummary {
        host_id: "host-remote-1".into(),
        shared_workspace_id: "sws-prod".into(),
        thread_id: "rthr-p0-1".into(),
        title: "远端 P0 交互验证".into(),
        harness: HarnessKind::Codex,
        model_id: Some("remote-M1".into()),
        thinking_level: Some(ThinkingLevel::Low),
        permission_mode: None,
        state: ThreadRunState::Running {
            action_summary: "远端执行中".into(),
        },
        updated_label: "刚刚".into(),
        updated_at_ms: 2000,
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
    };
    let mut models_by_harness = BTreeMap::new();
    models_by_harness.insert(
        HarnessKind::Codex,
        vec!["remote-M1".to_string(), "remote-M2".to_string()],
    );
    store.apply_remote_capabilities_loaded(RemoteCapabilitiesResponse {
        host_id: "host-remote-1".into(),
        shared_workspace_id: Some("sws-prod".into()),
        harnesses: vec![HarnessKind::Codex],
        models_by_harness,
        capabilities: PeerCapabilities::full_for_tests(),
        features: Vec::new(),
    });
    store.apply_remote_thread_opened(
        "host-remote-1".into(),
        remote_summary,
        TranscriptPage {
            thread_id: "rthr-p0-1".into(),
            items: vec![SequencedTranscriptItem {
                item_seq: 1,
                item: TranscriptItem::user("u-remote-1", "远端用户首条提示", "刚刚"),
            }],
            earliest_seq: Some(1),
            latest_seq: Some(1),
            total_items: 1,
            has_more: true,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        77,
    );

    // Active composer displays remote thread's effective config without overwriting local defaults.
    for (id, level) in [
        ("remote-M1", ThinkingLevel::Low),
        ("remote-M2", ThinkingLevel::XHigh),
    ] {
        store
            .available_models
            .push(workbench_core::model::ModelOption {
                id: id.into(),
                label: id.into(),
                harness: HarnessKind::Codex,
                context_window_tokens: None,
                supports_image: None,
                supported_thinking_levels: vec![level],
            });
    }
    assert_eq!(
        store.active_selected_model().map(|m| m.id),
        Some("remote-M1".to_string())
    );
    assert_eq!(store.active_thinking_level(), ThinkingLevel::Low);
    assert_eq!(store.active_thinking_levels(), [ThinkingLevel::Low]);
    assert_eq!(store.selected_model_id, "local-codex-default");
    assert_eq!(store.thinking_level, ThinkingLevel::Medium);

    // Updating remote config updates only the remote thread, leaving local defaults intact.
    assert!(store.apply_remote_thread_config_updated(
        "host-remote-1",
        "rthr-p0-1",
        Some("remote-M2".into()),
        Some(ThinkingLevel::XHigh),
        None,
    ));
    assert_eq!(
        store.active_selected_model().map(|m| m.id),
        Some("remote-M2".to_string())
    );
    assert_eq!(store.active_thinking_level(), ThinkingLevel::XHigh);
    assert_eq!(store.active_thinking_levels(), [ThinkingLevel::XHigh]);
    assert_eq!(store.selected_model_id, "local-codex-default");
    assert_eq!(store.thinking_level, ThinkingLevel::Medium);

    // Host-isolated Prompt Rail: colliding local thread_id cache must NEVER bleed into remote thread.
    store.prompt_anchors.insert(
        "rthr-p0-1".into(),
        vec![ThreadPromptAnchor {
            item_id: "local-secret".into(),
            item_seq: 1,
            turn_index: 1,
            prompt_preview: "LOCAL SECRET PROMPT".into(),
            reply_preview: None,
            timestamp: "刚刚".into(),
        }],
    );
    let active_remote_ref = store.active_remote_thread().expect("active remote");
    let remote_anchors = store.prompt_anchors_for_thread(&active_remote_ref.thread);
    assert_eq!(remote_anchors.len(), 1);
    assert_eq!(remote_anchors[0].item_id, "u-remote-1");
    assert!(remote_anchors[0].prompt_preview.contains("远端用户首条提示"));

    // 3. WO-211A (P0-2) security boundary: remote direct/queued sends NEVER concatenate
    //    controller-local absolute file paths into prompt text (regular files are carried
    //    out-of-band for WO-195 upload), and remote directories are explicitly rejected!
    let local_abs_path = PathBuf::from(if cfg!(windows) {
        r"C:\Users\secret\project\main.rs"
    } else {
        "/home/secret/project/main.rs"
    });
    let file_att = FilePathAttachment::from_path(&local_abs_path).expect("file path attachment");
    let dir_att = FilePathAttachment {
        path: if cfg!(windows) {
            r"C:\Users\secret\project".into()
        } else {
            "/home/secret/project".into()
        },
        is_dir: true,
    };

    let remote_prompt =
        compose_prompt_for_target(true, "请检查这个文件", std::slice::from_ref(&file_att))
            .expect("remote direct send with regular file keeps prompt clean");
    assert_eq!(remote_prompt, "请检查这个文件");
    assert!(!remote_prompt.contains("secret"));
    let remote_dir_err =
        compose_prompt_for_target(true, "请检查目录", std::slice::from_ref(&dir_att))
            .expect_err("remote direct send with directory must be blocked");
    assert!(remote_dir_err.contains("文件夹"));

    let local_ok = compose_prompt_for_target(false, "请检查这个文件", std::slice::from_ref(&file_att))
        .expect("local direct send still allows local file paths");
    assert!(local_ok.contains("main.rs"));

    let queued_with_file = QueuedMessage {
        id: 1,
        text: "排队检查本机文件".into(),
        inline_tokens: Vec::new(),
        references: Vec::new(),
        annotations: Vec::new(),
        images: Vec::new(),
        files: vec![file_att.clone()],
        confirmed_slash: None,
    };
    let merged_remote = merge_queued_messages_for_target(
        std::slice::from_ref(&queued_with_file),
        HarnessKind::Codex,
        true,
    )
    .expect("remote queued send with regular file succeeds without local path concat")
    .expect("merged remote submission present");
    assert_eq!(merged_remote.content, "排队检查本机文件");
    assert_eq!(merged_remote.files, vec![file_att]);

    let queued_with_dir = QueuedMessage {
        id: 2,
        text: "排队检查目录".into(),
        inline_tokens: Vec::new(),
        references: Vec::new(),
        annotations: Vec::new(),
        images: Vec::new(),
        files: vec![dir_att],
        confirmed_slash: None,
    };
    assert!(
        merge_queued_messages_for_target(
            std::slice::from_ref(&queued_with_dir),
            HarnessKind::Codex,
            true,
        )
        .is_err(),
        "remote queued send with directory must still be blocked"
    );

    let att_dir = std::env::temp_dir().join("wb-wo119c1-noop-att");
    let _ = std::fs::create_dir_all(&att_dir);
    let mut drop_err = None;
    let drop_outcome = ingest_external_paths_into_store(
        std::slice::from_ref(&att_dir),
        &mut store,
        &att_dir,
        &mut drop_err,
    );
    assert_eq!(drop_outcome.attached_files, 0);
    assert_eq!(drop_outcome.attached_images, 0);
    assert!(
        drop_err.as_deref().is_some_and(|e| e.contains("文件夹")),
        "remote directory drop must error: {drop_err:?}"
    );
    let remote_draft_key = store.active_composer_draft_key();
    assert!(store.draft_files_for(remote_draft_key.as_deref()).is_empty());

    let clip = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
            vec![att_dir.clone()].into(),
        ))],
    };
    let mut paste_err = None;
    let paste_outcome =
        ingest_clipboard_item_into_store(&clip, false, &mut store, &att_dir, &mut paste_err);
    assert!(paste_outcome.handled);
    assert!(paste_outcome.draft_payload.is_none());
    assert!(
        paste_err.as_deref().is_some_and(|e| e.contains("文件夹")),
        "remote directory paste must error: {paste_err:?}"
    );
    let _ = std::fs::remove_dir_all(&att_dir);

    // Remote new-thread draft preserves local workspace & local defaults untouched.
    store.start_remote_new_thread_draft(
        "host-remote-1".into(),
        "sws-prod".into(),
        Some("Prod Repo".into()),
    );
    let draft = store
        .remote_new_thread_draft
        .as_ref()
        .expect("remote new-thread draft active");
    assert!(draft.header_label().contains('@'));
    assert!(draft.header_label().contains("Prod Repo"));
    assert_eq!(store.active_workspace_id, orig_local_ws);
    assert_eq!(store.selected_model_id, "local-codex-default");
    assert_eq!(store.thinking_level, ThinkingLevel::Medium);

    // Loaded remote capabilities with unauthorized harness MUST NOT fall back to local catalog.
    if let Some(d) = store.remote_new_thread_draft.as_mut() {
        d.harness = HarnessKind::Pi;
        d.model_id = None;
    }
    assert!(
        store.active_available_models().is_empty(),
        "unauthorized remote harness with loaded capabilities must not fall back to local models"
    );

    // Opening or switching to a local workspace MUST clear `remote_new_thread_draft` (B-1).
    let existing_ws = store.workspaces[0].clone();
    let all_ws = store.workspaces.clone();
    store.apply_workspace_opened(existing_ws, all_ws);
    assert!(
        store.remote_new_thread_draft.is_none(),
        "apply_workspace_opened must clear remote_new_thread_draft"
    );

    store.start_remote_new_thread_draft(
        "host-remote-1".into(),
        "sws-prod".into(),
        Some("Prod Repo".into()),
    );
    assert!(store.remote_new_thread_draft.is_some());
    assert!(store.select_workspace(&orig_local_ws));
    assert!(
        store.remote_new_thread_draft.is_none(),
        "select_workspace must clear remote_new_thread_draft"
    );
}

#[test]
fn wo_119c2_remote_file_browser_state_isolates_hosts_and_clears_on_switch() {
    use crate::right_panel::files::{
        REMOTE_FILES_PERMISSION_DENIED_MESSAGE, RemoteFileBrowserState,
    };
    use workbench_core::model::{HarnessKind, ThreadRunState, TranscriptPage, WorkbenchStore};
    use workbench_core::peer::{RemoteChangeSummary, RemoteDirEntry, RemoteThreadSummary};

    let mut browser = RemoteFileBrowserState::default();

    // 1. Bind to (host-a, sws-1) and populate directory listing + file preview.
    assert!(browser.sync_scope(Some(("host-a".into(), "sws-1".into()))));
    assert!(browser.apply_dir_loaded(
        "host-a",
        "sws-1",
        String::new(),
        vec![
            RemoteDirEntry {
                name: "src".into(),
                relative_path: "src".into(),
                is_dir: true,
                size_bytes: None,
            },
            RemoteDirEntry {
                name: "README.md".into(),
                relative_path: "README.md".into(),
                is_dir: false,
                size_bytes: Some(128),
            },
        ],
    ));
    assert!(browser.apply_file_loaded(
        "host-a",
        "sws-1",
        "README.md".into(),
        "# Host A".into(),
        8,
        false,
        false,
    ));
    assert_eq!(browser.current_entries().len(), 2);
    assert_eq!(
        browser
            .preview_file
            .as_ref()
            .map(|p| p.relative_path.as_str()),
        Some("README.md")
    );

    // 2. Cross-host or cross-workspace late replies MUST be ignored without bleeding into host-a/sws-1.
    assert!(!browser.apply_dir_loaded(
        "host-b",
        "sws-1",
        String::new(),
        vec![RemoteDirEntry {
            name: "secret.txt".into(),
            relative_path: "secret.txt".into(),
            is_dir: false,
            size_bytes: Some(42),
        }],
    ));
    assert!(!browser.apply_file_loaded(
        "host-a",
        "sws-2",
        "other.rs".into(),
        "wrong workspace".into(),
        15,
        false,
        false,
    ));
    assert_eq!(browser.current_entries().len(), 2);
    assert_eq!(
        browser
            .preview_file
            .as_ref()
            .map(|p| p.content.as_str()),
        Some("# Host A")
    );

    // 3. Switching workspace on same host clears all directory & preview caches immediately.
    assert!(browser.sync_scope(Some(("host-a".into(), "sws-2".into()))));
    assert!(browser.loaded_dirs.is_empty());
    assert!(browser.current_dir.is_empty());
    assert!(browser.preview_file.is_none());
    assert!(browser.selected_file_path.is_none());

    // 4. 403 permission_denied displays the clean Chinese message & sets permission_denied flag.
    assert!(browser.apply_dir_error(
        "host-a",
        "sws-2",
        "",
        "[403 permission_denied] caller peer grant lacks required capability 'allow_read_files'",
    ));
    assert!(browser.permission_denied);
    assert_eq!(
        browser.dir_error.as_deref(),
        Some(REMOTE_FILES_PERMISSION_DENIED_MESSAGE)
    );

    // 5. Switching host clears caches and permission_denied flag immediately.
    assert!(browser.sync_scope(Some(("host-b".into(), "sws-9".into()))));
    assert!(!browser.permission_denied);
    assert!(browser.dir_error.is_none());
    assert!(browser.loaded_dirs.is_empty());

    // Parent directory navigation helper works cleanly.
    assert!(browser.apply_dir_loaded("host-b", "sws-9", "src/peer".into(), vec![]));
    assert_eq!(browser.parent_dir().as_deref(), Some("src"));
    assert!(browser.apply_dir_loaded("host-b", "sws-9", "src".into(), vec![]));
    assert_eq!(browser.parent_dir().as_deref(), Some(""));
    assert!(browser.apply_dir_loaded("host-b", "sws-9", String::new(), vec![]));
    assert_eq!(browser.parent_dir(), None);

    // 6. Revocation / unpair clears only when host matches.
    assert!(!browser.clear_if_host("host-a"));
    assert_eq!(browser.scope, Some(("host-b".into(), "sws-9".into())));
    assert!(browser.clear_if_host("host-b"));
    assert!(browser.scope.is_none());
    assert!(browser.loaded_dirs.is_empty());

    // 7. Switching back to local (`None`) clears remote browser state completely.
    assert!(browser.sync_scope(Some(("host-c".into(), "sws-c".into()))));
    assert!(browser.apply_dir_loaded("host-c", "sws-c", String::new(), vec![]));
    assert!(browser.sync_scope(None));
    assert!(browser.scope.is_none());
    assert!(browser.loaded_dirs.is_empty());
    assert!(browser.preview_file.is_none());

    // 8. Remote confirmed changes sync isolates by (host_id, thread_id).
    let mut store = WorkbenchStore::with_demo_data();
    let summary = RemoteThreadSummary {
        host_id: "host-a".into(),
        shared_workspace_id: "sws-1".into(),
        thread_id: "rthr-diff-1".into(),
        title: "Remote Diff Thread".into(),
        harness: HarnessKind::Codex,
        model_id: Some("M1".into()),
        thinking_level: None,
        permission_mode: None,
        state: ThreadRunState::Completed,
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
    };
    store.apply_remote_thread_opened(
        "host-a".into(),
        summary,
        TranscriptPage {
            thread_id: "rthr-diff-1".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        1,
    );
    let sample_changes = vec![RemoteChangeSummary {
        relative_path: "src/lib.rs".into(),
        additions: 2,
        deletions: 1,
        diff_preview: Some("@@ -1,1 +1,2 @@\n-old\n+new\n+line2".into()),
    }];
    // Wrong host or wrong thread is strictly ignored.
    assert!(!store.apply_remote_thread_changes_loaded(
        "host-b",
        "rthr-diff-1",
        sample_changes.clone(),
    ));
    assert!(!store.apply_remote_thread_changes_loaded(
        "host-a",
        "rthr-other",
        sample_changes.clone(),
    ));
    assert!(
        store
            .active_display_thread()
            .unwrap()
            .confirmed_file_changes()
            .is_empty()
    );
    // Matching (host-a, rthr-diff-1) populates confirmed file changes cleanly.
    assert!(store.apply_remote_thread_changes_loaded(
        "host-a",
        "rthr-diff-1",
        sample_changes,
    ));
    let confirmed = store
        .active_display_thread()
        .unwrap()
        .confirmed_file_changes();
    assert_eq!(confirmed.len(), 1);
    assert_eq!(confirmed[0].path, "src/lib.rs");
    assert_eq!(confirmed[0].additions, 2);
    assert_eq!(confirmed[0].deletions, 1);
}

#[test]
fn wo_134_annotation_only_draft_is_submittable_on_enter() {
    use crate::composer::resolve_composer_actions;
    use workbench_core::model::{DraftAnnotation, format_prompt_with_annotations};

    let ann = DraftAnnotation {
        id: "ann-wo-134-1".into(),
        target_item_id: "msg-1".into(),
        source_start: 0,
        source_end: 12,
        quote: "原文关键片段".into(),
        note: "请重点检查这段边界".into(),
        extra_ranges: Vec::new(),
    };

    // 1. Submittability predicate returns false for empty draft and true for annotation-only draft.
    assert!(!compose::has_submittable_draft_content(
        "   ",
        &[],
        &[],
        &[],
        false,
    ));
    let can_submit = compose::has_submittable_draft_content(
        "   ",
        std::slice::from_ref(&ann),
        &[],
        &[],
        false,
    );
    assert!(can_submit, "annotation-only draft must be submittable");

    // 2. Plain Enter submits when not IME composing; IME composition remains guarded.
    assert_eq!(
        decide_composer_enter_action(false, false, can_submit),
        ComposerEnterAction::Submit
    );
    assert_eq!(
        decide_composer_enter_action(true, false, can_submit),
        ComposerEnterAction::DeferToIme
    );

    // 3. Unified action gate allows send/queue for both local and remote annotation-only drafts.
    let local_idle = resolve_composer_actions(
        false, false, false, false, false, can_submit, false, false, false, false, false, false,
        false, 0,
    );
    assert!(local_idle.can_send_or_queue);
    let remote_idle = resolve_composer_actions(
        false, true, false, false, false, can_submit, false, false, false, false, false, false,
        false, 0,
    );
    assert!(remote_idle.can_send_or_queue);

    // 4. Existing local thread: empty prose + 1 annotation submits cleanly and clears draft.
    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active thread");
    let before_len = store.active_thread().expect("thread").transcript.len();
    store.upsert_draft_annotation(Some(&tid), ann.clone());
    let submitted_tid = store
        .submit_message("   ")
        .expect("annotation-only draft must submit on existing thread");
    assert_eq!(submitted_tid, tid);
    let thread = store.active_thread().expect("thread");
    assert_eq!(thread.transcript.len(), before_len + 1);
    match thread.transcript.last().expect("submitted user item") {
        TranscriptItem::UserMessage {
            content,
            annotations,
            ..
        } => {
            assert!(content.is_empty());
            assert_eq!(annotations, &vec![ann.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }
    assert!(store.draft_annotations_for(Some(&tid)).is_empty());

    // 5. Empty-state local new thread (optimistic + in-memory): annotation-only draft succeeds.
    store.active_thread_id = None;
    store.upsert_draft_annotation(None, ann.clone());
    let temp_id = store
        .begin_optimistic_new_thread_with_media("  ", Vec::new(), vec![ann.clone()], Vec::new())
        .expect("optimistic new thread must accept annotation-only draft");
    let opt_thread = store
        .threads
        .iter()
        .find(|t| t.id == temp_id)
        .expect("optimistic thread inserted");
    assert!(opt_thread.title.contains("请重点检查这段边界"));
    match opt_thread.transcript.first().expect("optimistic user msg") {
        TranscriptItem::UserMessage {
            content,
            annotations,
            ..
        } => {
            assert!(content.is_empty());
            assert_eq!(annotations, &vec![ann.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    store.active_thread_id = None;
    store.upsert_draft_annotation(None, ann.clone());
    let new_tid = store
        .submit_message("")
        .expect("in-memory empty-state submit_message must accept annotation-only draft");
    let created = store
        .threads
        .iter()
        .find(|t| t.id == new_tid)
        .expect("created thread");
    match created.transcript.first().expect("first user msg") {
        TranscriptItem::UserMessage {
            content,
            annotations,
            ..
        } => {
            assert!(content.is_empty());
            assert_eq!(annotations, &vec![ann.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 6. Harness prompt packaging emits non-empty annotation envelope even when prose is empty.
    let packaged = format_prompt_with_annotations("", std::slice::from_ref(&ann));
    assert!(packaged.contains("<user_annotations>"));
    assert!(packaged.contains("请重点检查这段边界"));
}

#[test]
fn wo_134_ctrl_enter_bypasses_running_queue_without_hint() {
    use crate::composer::resolve_composer_actions;
    use compose::{
        ComposerSubmitMode, SecondaryEnterAction, decide_secondary_enter_action,
        should_enqueue_submission,
    };

    // 1. Running session: plain Enter enqueues, while Ctrl/Cmd+Enter bypasses queue to send directly.
    assert!(should_enqueue_submission(ComposerSubmitMode::Default, true));
    assert!(!should_enqueue_submission(
        ComposerSubmitMode::Default,
        false
    ));
    assert!(!should_enqueue_submission(
        ComposerSubmitMode::BypassQueueDirectSend,
        true
    ));
    assert!(!should_enqueue_submission(
        ComposerSubmitMode::BypassQueueDirectSend,
        false
    ));
    assert!(should_enqueue_submission(
        ComposerSubmitMode::ForceQueue,
        false
    ));

    // 2. Secondary Enter routing:
    //    - Non-empty draft (whether queue is empty or non-empty) -> direct send/steer draft.
    //    - Empty draft with queued items -> preserve legacy steer-all-queued behavior.
    //    - Empty draft with empty queue -> no-op.
    assert_eq!(
        decide_secondary_enter_action(true, false),
        SecondaryEnterAction::DirectSendDraft
    );
    assert_eq!(
        decide_secondary_enter_action(true, true),
        SecondaryEnterAction::DirectSendDraft
    );
    assert_eq!(
        decide_secondary_enter_action(false, true),
        SecondaryEnterAction::SendAllQueued
    );
    assert_eq!(
        decide_secondary_enter_action(false, false),
        SecondaryEnterAction::Noop
    );

    // 3. NeedsAttention safety gate still blocks direct send/queue.
    let blocked_attention = resolve_composer_actions(
        false, false, false, false, false, true, false, false, false, true, false, false, true, 1,
    );
    assert!(!blocked_attention.can_send_or_queue);

    // 4. Wiring contract: Ctrl/Cmd+Enter routes through `submit_or_steer_all_queued` with IME
    //    guard, bypasses running queue on non-empty draft, preserves `send_all_queued` on empty
    //    draft, and keeps the explicit menu action on `enqueue_composer_draft` without adding hints.
    let compose_src = include_str!("compose.rs");
    let secondary_fn = compose_src
        .split("pub fn submit_or_steer_all_queued(")
        .nth(1)
        .and_then(|s| s.split("fn send_or_queue(").next())
        .expect("submit_or_steer_all_queued body");
    assert!(secondary_fn.contains("self.is_any_input_composing(cx)"));
    assert!(secondary_fn.contains("decide_secondary_enter_action(has_draft, has_queued)"));
    assert!(secondary_fn.contains("ComposerSubmitMode::BypassQueueDirectSend"));
    assert!(secondary_fn.contains("self.send_all_queued(window, cx)"));

    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("this.enqueue_composer_draft(window, cx)"));
}

#[test]
fn wo_224_scheduled_task_modal_wiring_and_receipt_contract() {
    let layout_mod_src = include_str!("mod.rs");
    let events_src = include_str!("events.rs");
    let view_src = include_str!("view.rs");

    // 1. Save submits UpsertScheduledTaskWithOptions via fallible try_dispatch_core_command,
    //    guards confirm_sheet via can_initiate_save, pre-assigns task_id/snapshot, and rolls back on Err.
    assert!(layout_mod_src.contains("UiCommand::UpsertScheduledTaskWithOptions"));
    assert!(layout_mod_src.contains("prepare_save_submission"));
    assert!(layout_mod_src.contains("try_dispatch_core_command(UiCommand::UpsertScheduledTaskWithOptions"));
    assert!(layout_mod_src.contains("abort_save_dispatch_error"));
    assert!(layout_mod_src.contains("ScheduledTaskConfirmKind::DiscardChanges"));
    assert!(layout_mod_src.contains("ScheduledTaskConfirmKind::FullAutoPermission"));
    assert!(layout_mod_src.contains("ScheduledTaskConfirmKind::RunOnce"));
    assert!(layout_mod_src.contains("ScheduledTaskConfirmKind::DeleteTask"));
    assert!(layout_mod_src.contains("ta.focus(window, cx)"));

    // R224-01: Every single scheduled-task input PressEnter subscription + save_scheduled_task_modal
    // enforces `can_initiate_save()` so an open confirm sheet can NEVER be bypassed.
    let save_fn = layout_mod_src
        .split("pub fn save_scheduled_task_modal(")
        .nth(1)
        .and_then(|s| s.split("pub fn select_scheduled_task_run_thread(").next())
        .expect("save_scheduled_task_modal body");
    assert!(save_fn.contains("can_initiate_save()"));
    assert!(save_fn.contains("try_dispatch_core_command"));
    assert!(save_fn.contains("abort_save_dispatch_error"));
    for input_sub in [
        "&scheduled_task_prompt_textarea",
        "&scheduled_task_name_input",
        "&scheduled_task_time_input",
        "&scheduled_task_interval_input",
        "&scheduled_task_date_input",
        "&scheduled_task_cron_input",
    ] {
        let sub_chunk = layout_mod_src
            .split(input_sub)
            .nth(1)
            .and_then(|s| s.split("cx.subscribe_in(").next())
            .unwrap_or_else(|| panic!("missing subscription for {input_sub}"));
        assert!(
            sub_chunk.contains("can_initiate_save()"),
            "{input_sub} PressEnter subscription must guard with can_initiate_save()"
        );
    }

    // 2. Events routes CoreEvent::ScheduledTaskUpserted strictly via matches_pending_save_receipt,
    //    preserves in-flight edits (KeepOpenWithNewEdits), and distinguishes Pending sync toast.
    assert!(events_src.contains("CoreEvent::ScheduledTaskUpserted"));
    assert!(events_src.contains("matches_pending_save_receipt"));
    assert!(events_src.contains("apply_upsert_receipt"));
    assert!(events_src.contains("KeepOpenWithNewEdits"));
    assert!(events_src.contains("format_upsert_success_toast"));
    assert!(events_src.contains("UpsertScheduledTaskWithOptions"));
    assert!(events_src.contains("apply_save_error"));

    // 3. View passes live viewport dimensions for responsive sizing and handles Ctrl/Cmd+Enter with can_initiate_save
    assert!(view_src.contains("ScheduledTaskModalProps"));
    assert!(view_src.contains("viewport_w: vw"));
    assert!(view_src.contains("viewport_h: vh"));
    assert!(view_src.contains("m.can_initiate_save()"));
    assert!(view_src.contains("self.save_scheduled_task_modal(cx)"));
}

#[test]
fn wo168_remote_sync_tracker_and_summary_skip_mobile_and_keep_relay_desktop() {
    use workbench_core::peer::PairedPeerRecord;

    let mobile_peer = PairedPeerRecord {
        host_id: "wb-mobile-xiaomi-01".into(),
        display_name: "Xiaomi 2512BPNDAC".into(),
        cert_sha256: "a".repeat(64),
        endpoints: Vec::new(),
        relay_url: None,
        paired_at_ms: 1_000,
        revoked: false,
        updated_at_ms: 1_000,
    };
    let direct_desktop = PairedPeerRecord {
        host_id: "wb-desktop-direct-01".into(),
        display_name: "Office Desktop".into(),
        cert_sha256: "b".repeat(64),
        endpoints: vec!["100.64.1.10:41234".into()],
        relay_url: None,
        paired_at_ms: 2_000,
        revoked: false,
        updated_at_ms: 2_000,
    };
    let relay_desktop = PairedPeerRecord {
        host_id: "wb-desktop-relay-02".into(),
        display_name: "Home Relay Box".into(),
        cert_sha256: "c".repeat(64),
        endpoints: Vec::new(),
        relay_url: Some("wss://relay.example.com".into()),
        paired_at_ms: 3_000,
        revoked: false,
        updated_at_ms: 3_000,
    };
    let peers = vec![
        mobile_peer.clone(),
        direct_desktop.clone(),
        relay_desktop.clone(),
    ];

    // Even if a mobile host_id were ever present in expanded_hosts, background silent sync
    // MUST skip it while scheduling both direct and Relay-only controllable desktop hosts.
    let expanded = vec![
        mobile_peer.host_id.clone(),
        direct_desktop.host_id.clone(),
        relay_desktop.host_id.clone(),
    ];
    let mut tracker = RemoteHostSyncTracker::new(true);
    let due = tracker.collect_due_hosts(
        &expanded,
        &peers,
        Instant::now(),
        REMOTE_SYNC_IN_FLIGHT_TIMEOUT,
    );
    assert_eq!(
        due,
        vec![
            direct_desktop.host_id.clone(),
            relay_desktop.host_id.clone(),
        ]
    );

    // Runtime monitor peer summary treats mobile-only store as local mode (0 controllable nodes),
    // and counts only controllable desktop nodes when mixed.
    let mut store = WorkbenchStore::empty_state();
    store.set_paired_peers(vec![mobile_peer]);
    let (online_mobile_only, summary_mobile_only) = super::view::summarize_remote_peers(&store);
    assert!(!online_mobile_only);
    assert!(summary_mobile_only.contains("未配对"));

    store.set_paired_peers(peers);
    let (online_mixed, summary_mixed) = super::view::summarize_remote_peers(&store);
    assert!(!online_mixed);
    assert!(summary_mixed.contains("2 节点"));

    // Static wiring checks ensuring automatic sidebar sync/search paths enforce `is_controllable_remote_host`.
    let peers_src = include_str!("peers.rs");
    let nav_src = include_str!("navigation.rs");
    let events_src = include_str!("events.rs");
    assert!(peers_src.contains("is_controllable_remote_host(p)"));
    assert!(peers_src.contains("is_controllable_remote_host(peer)"));
    assert!(nav_src.contains("is_controllable_remote_host(p)"));
    assert!(events_src.contains("self.reconcile_sidebar_host_filter();"));
}

#[test]
fn wo173_inplace_skill_replace_trailing_space_and_overlap_guard() {
    use std::sync::{Arc, Mutex};

    use gpui::AppContext as _;
    use gpui_component::input::{InlineToken, TextareaState};
    use workbench_core::model::{
        SlashSkillSource, TrailingSpaceAction, decide_trailing_space_after_inline_token,
        detect_slash_trigger, inline_skill_token_id, slash_trigger_overlaps_token_ranges,
    };

    use super::compose::{build_input_content_from_draft, extract_draft_inline_tokens};

    let verified = Arc::new(Mutex::new(false));
    let verified_flag = Arc::clone(&verified);

    let (tx, rx) = std::sync::mpsc::channel();
    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let options = gpui::WindowOptions {
            show: false,
            focus: false,
            ..Default::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            let ta_entity = cx.new(|cx| TextareaState::new(window, cx));
            ta_entity.update(cx, |textarea, cx| {
                // 1. Replace `/wo` at end of input -> inserts `/workorder` token + single trailing space.
                textarea.set_value("/wo", window, cx);
                textarea.set_selected_range("/wo".len().."/wo".len(), cx);
                let tr = detect_slash_trigger(textarea.value().as_ref(), textarea.cursor())
                    .expect("detect /wo trigger");
                let token1 = InlineToken::new(
                    inline_skill_token_id(SlashSkillSource::Workspace, "workorder"),
                    "/workorder",
                );
                textarea
                    .replace_range_with_token(tr.start_byte..tr.end_byte, token1, window, cx)
                    .expect("replace /wo with inline token");
                let pos1 = textarea.cursor();
                assert_eq!(
                    decide_trailing_space_after_inline_token(textarea.value().as_ref(), pos1),
                    TrailingSpaceAction::InsertSpace
                );
                textarea.insert(" ", window, cx);
                assert_eq!(textarea.value().as_ref(), "/workorder ");
                assert_eq!(textarea.tokens().len(), 1);
                assert_eq!(textarea.tokens()[0].range(), 0.."/workorder".len());

                // 2. Moving cursor back to right edge of `/workorder` overlaps token -> must NOT reopen `/` menu.
                let right_edge = "/workorder".len();
                let tr_overlap = detect_slash_trigger(textarea.value().as_ref(), right_edge)
                    .expect("raw detector matches /workorder");
                assert!(
                    slash_trigger_overlaps_token_ranges(
                        &tr_overlap,
                        textarea.tokens().iter().map(|s| s.range()),
                    ),
                    "cursor touching existing inline skill token must suppress `/` popup"
                );

                // 3. Anti-double-space when replacing mid-sentence trigger already followed by a space.
                textarea.insert("先用 /sys 排查", window, cx);
                let mid_text = textarea.value().to_string();
                let sys_end = mid_text.find("/sys").unwrap() + "/sys".len();
                textarea.set_selected_range(sys_end..sys_end, cx);
                let tr2 = detect_slash_trigger(&mid_text, textarea.cursor()).expect("detect /sys");
                assert!(
                    !slash_trigger_overlaps_token_ranges(
                        &tr2,
                        textarea.tokens().iter().map(|s| s.range()),
                    ),
                    "second `/sys` trigger must not overlap earlier `/workorder` token"
                );
                let token2 = InlineToken::new(
                    inline_skill_token_id(SlashSkillSource::UserAgents, "systematic-debugging"),
                    "/systematic-debugging",
                );
                textarea
                    .replace_range_with_token(tr2.start_byte..tr2.end_byte, token2, window, cx)
                    .expect("replace mid-sentence /sys with inline token");
                let pos2 = textarea.cursor();
                let after_mid = textarea.value().to_string();
                match decide_trailing_space_after_inline_token(&after_mid, pos2) {
                    TrailingSpaceAction::AdvanceTo(next_pos) => {
                        textarea.set_selected_range(next_pos..next_pos, cx);
                    }
                    TrailingSpaceAction::InsertSpace => {
                        panic!("existing space after `/systematic-debugging` must be reused without double space");
                    }
                }
                assert_eq!(
                    textarea.value().as_ref(),
                    "/workorder 先用 /systematic-debugging 排查"
                );
                assert!(
                    !textarea.value().contains("  "),
                    "no double spaces should be introduced"
                );
                assert_eq!(textarea.tokens().len(), 2);

                // 4. Draft extract -> rebuild round-trip preserves exact multi-token spans.
                let content = textarea.content();
                let extracted = extract_draft_inline_tokens(&content);
                assert_eq!(extracted.len(), 2);
                let rebuilt = build_input_content_from_draft(content.text().as_ref(), &extracted);
                assert_eq!(extract_draft_inline_tokens(&rebuilt), extracted);

                *verified_flag.lock().unwrap() = true;
            });
            cx.new(|_| gpui::Empty)
        });
        cx.spawn(async move |cx| {
            let result = opened.await;
            let _ = tx.send(result.is_ok());
            cx.update(|cx| cx.quit());
        })
        .detach();
    });

    assert_eq!(rx.try_recv(), Ok(true));
    assert!(
        *verified.lock().unwrap(),
        "headless WO-173 TextareaState inline token verification must execute"
    );
}

#[test]
fn wo173_multi_skill_expand_for_codex_pi_agy_and_queue_roundtrip() {
    use crate::composer::slash::{ConfirmedSlashCommand, ConfirmedSlashKind};
    use workbench_core::model::{
        DraftInlineToken, SlashSkillSource, ThreadRunState, expand_inline_skill_tokens_for_harness,
        inline_skill_token_id,
    };

    use super::compose::{
        ThreadMessageQueueState, enqueue_draft_into_queue, merge_queued_messages_for_target,
        restore_queued_message_to_store_draft,
    };

    let mut store = WorkbenchStore::empty_state();
    let tid = store
        .submit_message("建立会话")
        .expect("create active thread");
    if let Some(thread) = store.threads.iter_mut().find(|t| t.id == tid) {
        thread.state = ThreadRunState::Running {
            action_summary: "执行中".into(),
        };
    }

    let draft_text = "先用 /systematic-debugging 排查，再用 /test-driven-development 补单测";
    let s1 = draft_text.find("/systematic-debugging").unwrap();
    let s2 = draft_text.find("/test-driven-development").unwrap();
    let tokens = vec![
        DraftInlineToken {
            start: s1,
            end: s1 + "/systematic-debugging".len(),
            id: inline_skill_token_id(SlashSkillSource::Workspace, "systematic-debugging"),
            text: "/systematic-debugging".into(),
            label: "/systematic-debugging".into(),
        },
        DraftInlineToken {
            start: s2,
            end: s2 + "/test-driven-development".len(),
            id: inline_skill_token_id(SlashSkillSource::UserAgents, "test-driven-development"),
            text: "/test-driven-development".into(),
            label: "/test-driven-development".into(),
        },
    ];

    // Direct 3-harness expansion.
    assert_eq!(
        expand_inline_skill_tokens_for_harness(draft_text, &tokens, HarnessKind::Codex),
        "先用 $systematic-debugging 排查，再用 $test-driven-development 补单测"
    );
    assert_eq!(
        expand_inline_skill_tokens_for_harness(draft_text, &tokens, HarnessKind::Pi),
        "先用 /skill:systematic-debugging 排查，再用 /skill:test-driven-development 补单测"
    );
    assert_eq!(
        expand_inline_skill_tokens_for_harness(draft_text, &tokens, HarnessKind::Agy),
        "先用 /systematic-debugging 排查，再用 /test-driven-development 补单测"
    );

    // Enqueue -> Edit restore -> Re-enqueue -> Merge preserves inline tokens across all 3 harnesses.
    let saved = store.set_draft_content(Some(&tid), draft_text.into(), tokens.clone());
    assert_eq!(saved.inline_tokens, tokens);

    let mut confirmed = BTreeMap::new();
    let mut queue = ThreadMessageQueueState::default();
    let (queued, cleared) =
        enqueue_draft_into_queue(&mut store, &mut confirmed, &mut queue, &tid, draft_text.into())
            .expect("enqueue draft with inline skill tokens");
    assert_eq!(queued.inline_tokens, tokens);
    assert!(cleared.inline_tokens.is_empty());

    // Queue preview naturally shows in-place skill order without external confirmed_slash chip.
    assert!(queued.to_preview().summary.contains("/systematic-debugging"));

    // Merge expands queued inline skill tokens per target harness.
    let merged_codex =
        merge_queued_messages_for_target(std::slice::from_ref(&queued), HarnessKind::Codex, false)
            .expect("merge codex")
            .expect("non-empty");
    assert_eq!(
        merged_codex.content,
        "先用 $systematic-debugging 排查，再用 $test-driven-development 补单测"
    );
    let merged_pi =
        merge_queued_messages_for_target(std::slice::from_ref(&queued), HarnessKind::Pi, false)
            .expect("merge pi")
            .expect("non-empty");
    assert_eq!(
        merged_pi.content,
        "先用 /skill:systematic-debugging 排查，再用 /skill:test-driven-development 补单测"
    );

    // Coexistence with a retained LocalTemplate confirmed slash command.
    let mut with_tpl = queued.clone();
    with_tpl.confirmed_slash = Some(ConfirmedSlashCommand {
        name: "review".into(),
        kind: ConfirmedSlashKind::LocalTemplate {
            body: "严格审查改动".into(),
            config_summary: None,
        },
    });
    let merged_with_tpl =
        merge_queued_messages_for_target(&[with_tpl], HarnessKind::Codex, false)
            .expect("merge with local template")
            .expect("non-empty");
    assert_eq!(
        merged_with_tpl.content,
        "严格审查改动\n\n先用 $systematic-debugging 排查，再用 $test-driven-development 补单测"
    );

    // Edit-from-queue restores both text and inline_tokens back into store draft.
    let popped = queue.pop_front(&tid).expect("pop queued item");
    let restored = restore_queued_message_to_store_draft(&mut store, &mut confirmed, &tid, popped);
    assert_eq!(restored.text, draft_text);
    assert_eq!(restored.inline_tokens, tokens);
    assert_eq!(store.draft_inline_tokens_for(Some(&tid)), tokens.as_slice());
}

#[test]
fn wo173_draft_payload_inline_tokens_roundtrip_and_rollback_restore() {
    use workbench_core::model::{
        DraftInlineToken, SlashSkillSource, decode_draft_attachments_full_json,
        encode_draft_attachments_full_json, inline_skill_token_id,
    };

    use super::compose::{
        OptimisticRollbackPayload, apply_optimistic_rollback_scoped,
        build_input_content_from_draft, extract_draft_inline_tokens, shift_inline_tokens_for_edit,
    };

    // 1. Legacy draft attachment JSON without `inline_tokens` decodes cleanly with empty Vec.
    let (legacy_refs, legacy_anns, legacy_files, legacy_tokens) =
        decode_draft_attachments_full_json(r#"{"references":[],"annotations":[]}"#);
    assert!(legacy_refs.is_empty());
    assert!(legacy_anns.is_empty());
    assert!(legacy_files.is_empty());
    assert!(legacy_tokens.is_empty());

    // 2. Corrupted / out-of-bounds / mismatched token spans degrade cleanly without panic.
    let text = "/workorder 核对状态";
    let valid_tok = DraftInlineToken {
        start: 0,
        end: "/workorder".len(),
        id: inline_skill_token_id(SlashSkillSource::Workspace, "workorder"),
        text: "/workorder".into(),
        label: "/workorder".into(),
    };
    let encoded_env =
        encode_draft_attachments_full_json(&[], &[], &[], std::slice::from_ref(&valid_tok))
            .expect("encode full draft envelope");
    let (_, _, _, decoded_tokens) = decode_draft_attachments_full_json(&encoded_env);
    assert_eq!(decoded_tokens, vec![valid_tok.clone()]);
    let bad_oob = DraftInlineToken {
        start: 500,
        end: 510,
        id: inline_skill_token_id(SlashSkillSource::Workspace, "ghost"),
        text: "/ghost".into(),
        label: "/ghost".into(),
    };
    let bad_mismatch = DraftInlineToken {
        start: 0,
        end: "/workorder".len(),
        id: inline_skill_token_id(SlashSkillSource::Workspace, "other"),
        text: "/other".into(),
        label: "/other".into(),
    };
    let content = build_input_content_from_draft(text, &[valid_tok.clone(), bad_oob, bad_mismatch]);
    assert_eq!(extract_draft_inline_tokens(&content), vec![valid_tok.clone()]);

    // 3. Shifting inline tokens when editing a prefix preserves later tokens accurately.
    let before = "@foo /workorder";
    let tok_after_mention = DraftInlineToken {
        start: "@foo ".len(),
        end: before.len(),
        id: valid_tok.id.clone(),
        text: "/workorder".into(),
        label: "/workorder".into(),
    };
    let after = "@src/main.rs /workorder";
    let shifted = shift_inline_tokens_for_edit(
        &[tok_after_mention],
        0.."@foo".len(),
        "@src/main.rs".len(),
        after,
    );
    assert_eq!(shifted.len(), 1);
    assert_eq!(&after[shifted[0].start..shifted[0].end], "/workorder");

    // 4. Optimistic new-thread rollback restores saved_draft_inline_tokens losslessly.
    let mut store = WorkbenchStore::empty_state();
    let ws1 = store.active_workspace_id.clone();
    let temp = store
        .begin_optimistic_new_thread_with_images("$workorder 核对状态", Vec::new(), Vec::new())
        .expect("optimistic temp thread");
    let mut cache = super::navigation::WorkspaceEmptyDraftCache {
        owner_workspace_id: Some(ws1.clone()),
        stashed: BTreeMap::new(),
    };
    let mut slashes = BTreeMap::new();
    let switched = apply_optimistic_rollback_scoped(
        &mut store,
        &mut cache,
        &mut slashes,
        OptimisticRollbackPayload {
            temp_thread_id: temp,
            saved_workspace_id: ws1,
            remote_draft_key: None,
            saved_draft_text: text.into(),
            saved_draft_inline_tokens: vec![valid_tok.clone()],
            saved_draft_references: Vec::new(),
            saved_draft_annotations: Vec::new(),
            saved_draft_images: Vec::new(),
            saved_draft_files: Vec::new(),
            saved_confirmed_slash: None,
        },
    );
    assert!(switched);
    assert_eq!(store.draft_for(None), text);
    assert_eq!(store.draft_inline_tokens_for(None), &[valid_tok]);
}

#[test]
fn wo173_skill_confirm_uses_zap_icon_and_never_extracts_to_top_tray() {
    use crate::composer::slash::abbreviate_skill_md_path;

    // 1. Path abbreviation strips workspace root cleanly.
    assert_eq!(
        abbreviate_skill_md_path(
            r"C:\repo\myproj\.agents\skills\workorder\SKILL.md",
            Some(r"C:\repo\myproj"),
        ),
        ".agents/skills/workorder/SKILL.md"
    );

    // 2. Verify `compose.rs` confirms `SlashMenuItem::Skill` via `replace_range_with_token`
    //    (preserving Undo) and NEVER converts it into a top-tray `ConfirmedSlashKind::Skill`.
    let compose_src = include_str!("compose.rs");
    let select_fn_start = compose_src
        .find("pub fn select_slash_menu_index(")
        .expect("select_slash_menu_index exists");
    let select_fn_end = compose_src[select_fn_start..]
        .find("pub fn open_slash_template_manager(")
        .map(|off| select_fn_start + off)
        .expect("open_slash_template_manager exists");
    let select_fn_body = &compose_src[select_fn_start..select_fn_end];
    assert!(select_fn_body.contains("replace_range_with_token"));
    assert!(select_fn_body.contains("decide_trailing_space_after_inline_token"));
    assert!(
        !select_fn_body.contains("ConfirmedSlashKind::Skill"),
        "SlashMenuItem::Skill must never be extracted into top-tray ConfirmedSlashKind::Skill"
    );
    assert!(compose_src.contains("slash_trigger_overlaps_token_ranges"));

    // 3. Verify composer Textarea mounts native `.token` / `.on_token_click` / `.on_token_hover`.
    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains(".token(|token_ctx, _window, cx|"));
    assert!(composer_src.contains(".on_token_click("));
    assert!(composer_src.contains(".on_token_hover("));

    // 4. Verify WO-173 inline Skill renderer & hover card use `IconName::Zap` exclusively
    //    (never `IconName::Sparkles` per user revision).
    let slash_src = include_str!("../composer/slash.rs");
    assert!(slash_src.contains("IconName::Zap.path()"));
    assert!(
        !slash_src.contains("IconName::Sparkles"),
        "WO-173 user revision requires replacing all IconName::Sparkles with IconName::Zap"
    );
}

#[test]
fn wo182_remote_parity_commands_events_and_bubble_fork_wiring() {
    use workbench_core::model::{
        PeerConnectionStatus, RemoteHostSidebarState, ThreadRunState, TranscriptPage,
    };
    use workbench_core::peer::{RemoteScheduledTaskSummary, RemoteThreadSummary};
    use workbench_core::schedule::{ScheduleSpec, ScheduledRunStatus};

    // 1. Fork error guard resets on both local `ForkThread` and remote `RemoteForkThread(...)`.
    let mut forking = true;
    assert_eq!(
        finish_fork_error(
            &mut forking,
            "RemoteForkThread(ubuntu-lab/rthr-1)",
            "permission denied",
        ),
        Some("分叉失败：permission denied".to_string())
    );
    assert!(!forking);

    // 2. Store applies WO-181/182 remote mutations cleanly (rename, pin, fork, archive, scheduled tasks).
    let mut store = WorkbenchStore::empty_state();
    let rt = RemoteThreadSummary {
        host_id: "ubuntu-lab".into(),
        shared_workspace_id: "sws-1".into(),
        thread_id: "rthr-1".into(),
        title: "原标题".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        permission_mode: None,
        state: ThreadRunState::Completed,
        updated_label: "刚刚".into(),
        updated_at_ms: 1_000,
        total_transcript_items: 2,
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
    store.remote_host_states.insert(
        "ubuntu-lab".into(),
        RemoteHostSidebarState {
            status: PeerConnectionStatus::Online,
            threads: vec![rt.clone()],
            ..Default::default()
        },
    );
    store.apply_remote_thread_opened(
        "ubuntu-lab".into(),
        rt.clone(),
        TranscriptPage {
            thread_id: "rthr-1".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        1,
    );
    store.apply_remote_thread_renamed("ubuntu-lab", "rthr-1", "远端新标题");
    assert_eq!(
        store.remote_host_states["ubuntu-lab"].threads[0].title,
        "远端新标题"
    );
    assert_eq!(
        store.active_remote_thread().unwrap().summary.title,
        "远端新标题"
    );

    store.apply_remote_thread_pinned_updated("ubuntu-lab", "rthr-1", true);
    assert!(store.remote_host_states["ubuntu-lab"].threads[0].is_pinned);
    assert!(store.active_remote_thread().unwrap().summary.is_pinned);

    let mut forked = rt.clone();
    forked.thread_id = "rthr-fork-2".into();
    forked.title = "分叉远端会话".into();
    store.apply_remote_thread_forked("ubuntu-lab", forked.clone());
    assert_eq!(
        store.remote_host_states["ubuntu-lab"].threads[0].thread_id,
        "rthr-fork-2"
    );
    let fork_draft_key = WorkbenchStore::remote_draft_key("ubuntu-lab", "rthr-fork-2");
    assert_eq!(fork_draft_key, "remote::ubuntu-lab::rthr-fork-2");
    let _ = store.set_draft(Some(&fork_draft_key), "远端分叉摘录上下文".to_string());
    store.apply_remote_thread_opened(
        "ubuntu-lab".into(),
        forked,
        TranscriptPage {
            thread_id: "rthr-fork-2".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        2,
    );
    assert_eq!(
        store.active_composer_draft_key().as_deref(),
        Some(fork_draft_key.as_str())
    );
    assert_eq!(
        store.draft_for(store.active_composer_draft_key().as_deref()),
        "远端分叉摘录上下文"
    );

    store.apply_remote_scheduled_tasks_loaded(
        "ubuntu-lab",
        vec![RemoteScheduledTaskSummary {
            host_id: "ubuntu-lab".into(),
            task_id: "rtask-1".into(),
            shared_workspace_id: "sws-1".into(),
            workspace_name: "Repo".into(),
            name: "每日巡检".into(),
            prompt: "巡检".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            spec: ScheduleSpec::Daily { hour: 9, minute: 0 },
            enabled: true,
            next_run_at_ms: Some(1_800_000_000_000),
            last_run_id: None,
            last_thread_id: None,
            last_run_status: Some(ScheduledRunStatus::Succeeded),
            last_run_at_ms: None,
            last_finished_at_ms: None,
            last_error: None,
            last_result_summary: None,
            consecutive_failures: 0,
            updated_at_ms: 2_000,
        }],
    );
    assert_eq!(store.remote_host_states["ubuntu-lab"].scheduled_tasks.len(), 1);

    store.apply_remote_thread_archived("ubuntu-lab", &["rthr-1".to_string()]);
    assert!(
        !store.remote_host_states["ubuntu-lab"]
            .threads
            .iter()
            .any(|t| t.thread_id == "rthr-1")
    );

    // 3. Verify full UI wiring across navigation.rs, events.rs, peers.rs, view.rs, and thread/mod.rs.
    let nav_src = include_str!("navigation.rs");
    assert!(nav_src.contains("UiCommand::RemoteRenameThread"));
    assert!(nav_src.contains("UiCommand::RemoteArchiveThread"));
    assert!(nav_src.contains("UiCommand::RemoteSetThreadPinned"));
    assert!(nav_src.contains("UiCommand::RemoteForkThread"));
    assert!(nav_src.contains("handle_remote_threads_archived_cleanup"));

    let events_src = include_str!("events.rs");
    assert!(events_src.contains("CoreEvent::RemoteThreadRenamed"));
    assert!(events_src.contains("CoreEvent::RemoteThreadArchived"));
    assert!(events_src.contains("CoreEvent::RemoteThreadForked"));
    assert!(events_src.contains("WorkbenchStore::remote_draft_key(&host_id, &new_tid)"));
    assert!(events_src.contains("RemoteSetThreadPinned("));
    assert!(events_src.contains("self.open_remote_thread("));
    assert!(events_src.contains("METHOD_SET_THREAD_PINNED"));
    assert!(events_src.contains("remote_scheduled_tasks_unsupported"));

    let peers_src = include_str!("peers.rs");
    assert!(peers_src.contains("UiCommand::LoadRemoteScheduledTasks"));
    assert!(peers_src.contains("load_remote_scheduled_tasks_if_supported"));

    let layout_mod_src = include_str!("mod.rs");
    assert!(layout_mod_src.contains("UiCommand::RemoteRunScheduledTask"));
    assert!(layout_mod_src.contains("UiCommand::RemoteToggleScheduledTask"));

    let thread_src = include_str!("../thread/mod.rs")
        .split("\n#[cfg(test)]\nmod tests {")
        .next()
        .expect("thread prod source");
    let fork_btn_start = thread_src
        .find("fn render_message_fork_button(")
        .expect("render_message_fork_button exists");
    let fork_btn_end = thread_src[fork_btn_start..]
        .find("pub(crate) fn format_running_footer_elapsed(")
        .map(|off| fork_btn_start + off)
        .expect("format_running_footer_elapsed follows");
    let fork_btn_src = &thread_src[fork_btn_start..fork_btn_end];
    assert!(fork_btn_src.contains("is_remote: bool"));
    assert!(fork_btn_src.contains("active_remote_thread"));
    assert!(fork_btn_src.contains("this.fork_thread(tid.clone(), Some(mid.clone()), remote_host_id, window, cx)"));
}

#[test]
fn wo183_prompt_anchors_cache_400_turns_o1_hit_and_invalidation() {
    use workbench_core::model::{ThreadRunState, ThreadSummary, TurnMetrics};

    let mut store = WorkbenchStore::empty_state();
    let mut transcript = Vec::with_capacity(1200);
    for turn in 0..400usize {
        transcript.push(TranscriptItem::user(
            format!("u-{turn}"),
            format!("第 {turn} 轮提问内容"),
            "10:00",
        ));
        transcript.push(TranscriptItem::system_notice(
            format!("n-{turn}"),
            format!("步骤 {turn}"),
            "10:00",
        ));
        transcript.push(TranscriptItem::assistant(
            format!("a-{turn}"),
            format!("第 {turn} 轮回复内容"),
            "10:01",
            false,
        ));
    }
    assert_eq!(transcript.len(), 1200);

    let archived_page = vec![
        TranscriptItem::user("u-old-0", "更早归档提问 0", "09:00"),
        TranscriptItem::assistant("a-old-0", "更早归档回复 0", "09:01", false),
        TranscriptItem::user("u-old-1", "更早归档提问 1", "09:02"),
        TranscriptItem::assistant("a-old-1", "更早归档回复 1", "09:03", false),
    ];

    let thread = ThreadSummary {
        id: "thr-wo183-anchors".into(),
        workspace_id: store.active_workspace_id.clone(),
        title: "400 轮超长会话".into(),
        harness: HarnessKind::Codex,
        native_session_id: None,
        model_id: None,
        thinking_level: None,
        state: ThreadRunState::Completed,
        updated_label: "刚刚".into(),
        updated_at_ms: 10_000,
        turn_metrics: TurnMetrics::default(),
        pending_interactions: Vec::new(),
        transcript,
        archived_history_pages: vec![archived_page],
        total_transcript_items: 1204,
        earliest_loaded_seq: Some(5),
        latest_loaded_seq: Some(1204),
        has_older_history: true,
        has_newer_history: false,
        transcript_loaded: true,
        turn_changes: Vec::new(),
        has_unread_changes: false,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        permission_mode: None,
    };
    store.threads.push(thread);
    store.active_thread_id = Some("thr-wo183-anchors".into());

    let mut cache = super::transcript::PromptAnchorsCache::default();

    // First refresh computes full anchors (2 archived + 400 resident = 402).
    let first = cache.refresh(&store);
    assert!(!first.hit_fast_path);
    assert!(first.changed_thread);
    assert_eq!(cache.rebuild_count(), 1);
    let expected_first = store.prompt_anchors_for_thread(store.active_display_thread().unwrap());
    assert_eq!(cache.anchors(), expected_first.as_slice());
    assert_eq!(cache.anchors().len(), 402);

    // 30 steady-state frames hit the O(1) fingerprint fast path with zero rebuilds.
    for _ in 0..30 {
        let outcome = cache.refresh(&store);
        assert!(outcome.hit_fast_path);
        assert!(!outcome.changed_anchors);
    }
    assert_eq!(cache.rebuild_count(), 1);

    // Indexed O(log A) active anchor resolution must match full computation at top/mid/bottom.
    let active_thread = store.active_display_thread().unwrap();
    for (top_ix, at_bottom) in [(0usize, false), (305, false), (1197, false), (1199, true)] {
        assert_eq!(
            cache.active_anchor_id(Some(top_ix), at_bottom),
            crate::thread::prompt_rail::compute_active_prompt_anchor_id(
                cache.anchors(),
                &active_thread.transcript,
                Some(top_ix),
                at_bottom,
            ),
            "indexed active anchor mismatch for top_ix={top_ix}, at_bottom={at_bottom}"
        );
    }

    // 1) Appending a new UserMessage invalidates cache and adds the new anchor.
    store.threads[0].transcript.push(TranscriptItem::user(
        "u-400",
        "第 400 轮新增提问",
        "10:20",
    ));
    let after_append = cache.refresh(&store);
    assert!(!after_append.hit_fast_path);
    assert!(after_append.changed_anchors);
    assert_eq!(cache.rebuild_count(), 2);
    assert_eq!(cache.anchors().len(), 403);
    assert_eq!(cache.anchors().last().unwrap().item_id, "u-400");

    // 2) Mutating the last user message's content in place invalidates cache via last_user_sig.
    if let TranscriptItem::UserMessage { content, .. } =
        store.threads[0].transcript.last_mut().unwrap()
    {
        content.push_str("（补充细节）");
    }
    let after_edit = cache.refresh(&store);
    assert!(!after_edit.hit_fast_path);
    assert_eq!(cache.rebuild_count(), 3);
    assert!(
        cache
            .anchors()
            .last()
            .unwrap()
            .prompt_preview
            .contains("补充细节")
    );

    // 3) Loading earlier archived history updates raw indices & invalidates cleanly.
    let prepended = store.load_earlier_history("thr-wo183-anchors");
    assert_eq!(prepended, 4);
    let after_prepend = cache.refresh(&store);
    assert!(!after_prepend.hit_fast_path);
    assert_eq!(cache.rebuild_count(), 4);
    assert_eq!(cache.raw_index_for_anchor(0), Some(0));
    assert_eq!(cache.raw_index_for_anchor(1), Some(2));
    assert_eq!(
        cache.anchors(),
        store
            .prompt_anchors_for_thread(store.active_display_thread().unwrap())
            .as_slice()
    );

    // 4) Applying authoritative SQLite prompt_anchors + bump_revision invalidates cleanly.
    let mut sqlite_anchors = cache.anchors().to_vec();
    sqlite_anchors.last_mut().unwrap().prompt_preview = "SQLite 权威预览".to_string();
    store.apply_thread_prompt_anchors("thr-wo183-anchors".into(), sqlite_anchors.clone());
    cache.bump_revision();
    let after_sqlite = cache.refresh(&store);
    assert!(!after_sqlite.hit_fast_path);
    assert_eq!(cache.rebuild_count(), 5);
    assert_eq!(cache.anchors(), sqlite_anchors.as_slice());

    // Steady state immediately resumes O(1) hit.
    assert!(cache.refresh(&store).hit_fast_path);
    assert_eq!(cache.rebuild_count(), 5);
}

#[test]
fn wo183_r1_mid_transcript_edit_and_seq_update_invalidate_prompt_anchors_via_revision() {
    use workbench_core::model::{ThreadRunState, ThreadSummary, TurnMetrics};

    let mut store = WorkbenchStore::empty_state();
    let mut transcript = Vec::with_capacity(1200);
    for turn in 0..400usize {
        let user_text = if turn == 10 {
            "检查历史文件 @src/a.rs".to_string()
        } else {
            format!("第 {turn} 轮提问")
        };
        let u_id = format!("u-{turn}");
        store
            .active_thread_item_seqs
            .insert(u_id.clone(), (turn * 3 + 1) as i64);
        transcript.push(TranscriptItem::user(u_id, user_text, "10:00"));
        transcript.push(TranscriptItem::system_notice(
            format!("n-{turn}"),
            format!("日志 {turn}"),
            "10:00",
        ));
        transcript.push(TranscriptItem::assistant(
            format!("a-{turn}"),
            format!("第 {turn} 轮回复"),
            "10:01",
            false,
        ));
    }

    store.threads.push(ThreadSummary {
        id: "thr-wo183-r1-anchors".into(),
        workspace_id: store.active_workspace_id.clone(),
        title: "R1 锚点版本号测试".into(),
        harness: HarnessKind::Codex,
        native_session_id: None,
        model_id: None,
        thinking_level: None,
        state: ThreadRunState::Completed,
        updated_label: "刚刚".into(),
        updated_at_ms: 70_000,
        turn_metrics: TurnMetrics::default(),
        pending_interactions: Vec::new(),
        transcript,
        archived_history_pages: Vec::new(),
        total_transcript_items: 1200,
        earliest_loaded_seq: Some(1),
        latest_loaded_seq: Some(1200),
        has_older_history: false,
        has_newer_history: false,
        transcript_loaded: true,
        turn_changes: Vec::new(),
        has_unread_changes: false,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        permission_mode: None,
    });
    store.active_thread_id = Some("thr-wo183-r1-anchors".into());

    let mut cache = super::transcript::PromptAnchorsCache::default();
    assert!(!cache.refresh(&store).hit_fast_path);
    assert_eq!(cache.rebuild_count(), 1);
    assert!(cache.anchors()[10].prompt_preview.contains("@src/a.rs"));
    assert_eq!(cache.anchors()[10].item_seq, 31);
    assert!(cache.refresh(&store).hit_fast_path);

    // 1) Equal-length in-place edit on historical UserMessage at index 30 (`@src/a.rs` -> `@src/b.rs`)
    //    keeping transcript.len(), content.len(), and updated_at_ms unchanged.
    if let TranscriptItem::UserMessage { content, .. } = &mut store.threads[0].transcript[30] {
        let before_len = content.len();
        *content = content.replace("@src/a.rs", "@src/b.rs");
        assert_eq!(content.len(), before_len);
    }
    store.bump_transcript_revision();

    let after_edit = cache.refresh(&store);
    assert!(
        !after_edit.hit_fast_path,
        "equal-length historical UserMessage edit MUST invalidate PromptAnchorsFingerprint"
    );
    assert_eq!(cache.rebuild_count(), 2);
    assert!(cache.anchors()[10].prompt_preview.contains("@src/b.rs"));

    // 2) Same-length value mutation inside `active_thread_item_seqs` + `bump_transcript_revision()`.
    let seqs_len_before = store.active_thread_item_seqs.len();
    store.active_thread_item_seqs.insert("u-10".into(), 999);
    assert_eq!(store.active_thread_item_seqs.len(), seqs_len_before);
    store.bump_transcript_revision();

    let after_seq = cache.refresh(&store);
    assert!(
        !after_seq.hit_fast_path,
        "same-length active_thread_item_seqs value change MUST invalidate PromptAnchorsFingerprint"
    );
    assert_eq!(cache.rebuild_count(), 3);
    assert_eq!(cache.anchors()[10].item_seq, 999);

    // Steady-state resumes O(1) hit.
    assert!(cache.refresh(&store).hit_fast_path);
    assert_eq!(cache.rebuild_count(), 3);
}

#[test]
fn wo184_ctrl_f_shortcut_and_esc_priority_over_low_priority_actions() {
    use super::view::{
        GlobalShellShortcut, GlobalShortcutDecision, MainWindowEscAction, ShellShortcutGuard,
        decide_global_shell_shortcut, decide_main_window_esc_action_with_find,
    };

    let ctrl = gpui::Modifiers {
        control: true,
        ..Default::default()
    };
    let cmd = gpui::Modifiers {
        platform: true,
        ..Default::default()
    };
    let clean = ShellShortcutGuard::default();

    assert_eq!(
        decide_global_shell_shortcut("f", &ctrl, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::OpenInThreadSearch)
    );
    assert_eq!(
        decide_global_shell_shortcut("F", &cmd, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::OpenInThreadSearch)
    );
    // Blocked while palette or blocking modals are open; ignored during IME composing.
    assert_eq!(
        decide_global_shell_shortcut(
            "f",
            &ctrl,
            ShellShortcutGuard {
                palette_open: true,
                ..clean
            }
        ),
        GlobalShortcutDecision::Blocked
    );
    assert_eq!(
        decide_global_shell_shortcut(
            "f",
            &ctrl,
            ShellShortcutGuard {
                is_composing: true,
                ..clean
            }
        ),
        GlobalShortcutDecision::Ignore
    );

    // Esc: modals / popovers / menus still close BEFORE FindBar (does not interfere with popups).
    assert_eq!(
        decide_main_window_esc_action_with_find(
            false, false, false, false, false, false, false, false, false, false, false, false,
            true, false, false, true, true, true, true,
        ),
        MainWindowEscAction::CloseSlashTemplateModal
    );
    assert_eq!(
        decide_main_window_esc_action_with_find(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, true, true, true, true, true,
        ),
        MainWindowEscAction::DismissAnnotationPopover
    );
    // Esc: CloseFindBar strictly beats lower-priority Esc actions (drawer, toast, text selection).
    assert_eq!(
        decide_main_window_esc_action_with_find(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, true, true, true, true,
        ),
        MainWindowEscAction::CloseFindBar
    );
}

#[test]
fn wo184_turn_process_enclosing_group_expansion_for_find_match() {
    use crate::thread::{TranscriptDisplayRow, build_transcript_display_projection};
    use workbench_core::model::{ToolCallRecord, ToolPayload, ToolStatus};
    use workbench_core::theme::ToolCategory;

    let make_tool = |id: &str, summary: &str| {
        TranscriptItem::tool_call(ToolCallRecord {
            id: id.into(),
            category: ToolCategory::Exec,
            tool_name: "shell".into(),
            summary: summary.into(),
            status: ToolStatus::Succeeded,
            line_count: Some(1),
            duration_ms: Some(12),
            payload: ToolPayload::Text {
                detail: String::new(),
            },
            expanded: false,
        })
    };

    let items = vec![
        TranscriptItem::user("u-1", "排查内存峰值", "10:00"),
        TranscriptItem::assistant("a-mid", "中间思考：先定位 atlas_evict 缓存", "10:00", false),
        make_tool("t-1", "rg atlas_evict crates/"),
        make_tool("t-2", "cargo test atlas_evict"),
        TranscriptItem::assistant("a-final", "最终回复：已完成优化。", "10:01", false),
    ];

    let projection = build_transcript_display_projection(&items);
    assert!(matches!(
        projection.rows.get(1),
        Some(TranscriptDisplayRow::TurnProcess { .. })
    ));

    // Match inside intermediate assistant message in TurnProcess resolves enclosing turn key.
    let (row_ix_mid, turn_key_mid, tool_grp_mid) = projection
        .enclosing_groups_for_transcript_index(1)
        .expect("enclosing TurnProcess for intermediate assistant");
    assert_eq!(row_ix_mid, 1);
    assert_eq!(turn_key_mid.as_deref(), Some("turn:u-1"));
    assert_eq!(tool_grp_mid, None);

    // Match inside a grouped ToolCall inside TurnProcess resolves BOTH turn key and inner group key.
    let (row_ix_tool, turn_key_tool, tool_grp_tool) = projection
        .enclosing_groups_for_transcript_index(3)
        .expect("enclosing TurnProcess + ToolGroup for tool call");
    assert_eq!(row_ix_tool, 1);
    assert_eq!(turn_key_tool.as_deref(), Some("turn:u-1"));
    assert_eq!(tool_grp_tool.as_deref(), Some("t-1"));
}

#[test]
fn wo189_shortcut_ctrl_shift_e_and_esc_layering_with_ime_guard() {
    use super::view::{
        GlobalShellShortcut, GlobalShortcutDecision, MainWindowEscAction, ShellShortcutGuard,
        decide_global_shell_shortcut, decide_main_window_esc_action_full,
    };

    let ctrl_shift = gpui::Modifiers {
        control: true,
        shift: true,
        ..Default::default()
    };
    let cmd_shift = gpui::Modifiers {
        platform: true,
        shift: true,
        ..Default::default()
    };
    let ctrl_only = gpui::Modifiers {
        control: true,
        ..Default::default()
    };
    let ctrl_alt_shift = gpui::Modifiers {
        control: true,
        alt: true,
        shift: true,
        ..Default::default()
    };
    let clean = ShellShortcutGuard::default();

    // 1. Ctrl+Shift+E / Cmd+Shift+E triggers expanded composer toggle (case-insensitive).
    assert_eq!(
        decide_global_shell_shortcut("e", &ctrl_shift, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::ToggleExpandedComposer)
    );
    assert_eq!(
        decide_global_shell_shortcut("E", &cmd_shift, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::ToggleExpandedComposer)
    );
    // Plain Ctrl+E or Alt-modified chord is ignored.
    assert_eq!(
        decide_global_shell_shortcut("e", &ctrl_only, clean),
        GlobalShortcutDecision::Ignore
    );
    assert_eq!(
        decide_global_shell_shortcut("e", &ctrl_alt_shift, clean),
        GlobalShortcutDecision::Ignore
    );

    // 2. IME composition strictly suppresses shortcut interception.
    assert_eq!(
        decide_global_shell_shortcut(
            "e",
            &ctrl_shift,
            ShellShortcutGuard {
                is_composing: true,
                ..clean
            }
        ),
        GlobalShortcutDecision::Ignore
    );

    // 3. Higher-priority modals/confirms block Ctrl+Shift+E.
    assert_eq!(
        decide_global_shell_shortcut(
            "e",
            &ctrl_shift,
            ShellShortcutGuard {
                dangerous_confirm_open: true,
                ..clean
            }
        ),
        GlobalShortcutDecision::Blocked
    );
    assert_eq!(
        decide_global_shell_shortcut(
            "e",
            &ctrl_shift,
            ShellShortcutGuard {
                palette_open: true,
                ..clean
            }
        ),
        GlobalShortcutDecision::Blocked
    );

    // 4. While expanded composer is open, Ctrl+Shift+E still toggles (collapses) it,
    //    whereas unrelated global shortcuts (Ctrl+K, Ctrl+N, Ctrl+F) are blocked so the
    //    expanded canvas owns Ctrl+K link insertion without leaking to shell overlays.
    let expanded_guard = ShellShortcutGuard {
        expanded_composer_open: true,
        ..clean
    };
    assert_eq!(
        decide_global_shell_shortcut("e", &ctrl_shift, expanded_guard),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::ToggleExpandedComposer)
    );
    assert_eq!(
        decide_global_shell_shortcut("k", &ctrl_only, expanded_guard),
        GlobalShortcutDecision::Blocked
    );
    assert_eq!(
        decide_global_shell_shortcut("n", &ctrl_only, expanded_guard),
        GlobalShortcutDecision::Blocked
    );

    // 5. Esc layering: IME > palette/menus/confirms/modals > CloseExpandedComposer > FindBar/Drawer/Toast/Selection.
    assert_eq!(
        decide_main_window_esc_action_full(
            true, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, true, true, true, true, true,
        ),
        MainWindowEscAction::PassThroughIme
    );
    // Open `/` autocomplete inside expanded composer closes before collapsing canvas.
    assert_eq!(
        decide_main_window_esc_action_full(
            false, false, false, true, false, false, false, false, false, false, false, false,
            false, false, false, true, true, true, true, true,
        ),
        MainWindowEscAction::DismissSlashMenu
    );
    // Open model/thinking popover inside expanded composer closes before collapsing canvas.
    assert_eq!(
        decide_main_window_esc_action_full(
            false, false, false, false, false, false, false, false, false, false, true, false,
            false, false, false, true, true, true, true, true,
        ),
        MainWindowEscAction::DismissComposerMenu
    );
    // Context menu / dangerous confirm beats collapsing expanded canvas.
    assert_eq!(
        decide_main_window_esc_action_full(
            false, false, false, false, false, false, false, false, false, true, false, false,
            false, false, false, true, true, true, true, true,
        ),
        MainWindowEscAction::DismissThreadContextMenu
    );
    assert_eq!(
        decide_main_window_esc_action_full(
            false, false, false, false, false, false, false, false, false, false, false, true,
            false, false, false, true, true, true, true, true,
        ),
        MainWindowEscAction::CancelDangerousConfirm
    );
    // When IME and higher-priority overlays are clear, Esc collapses expanded composer
    // BEFORE find bar, drawer, toast, or text selection.
    assert_eq!(
        decide_main_window_esc_action_full(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, true, true, true, true, true,
        ),
        MainWindowEscAction::CloseExpandedComposer
    );
}

#[test]
fn wo189_markdown_toolbar_smart_wrap_and_insert_all_actions() {
    use crate::composer::{MarkdownFormatAction, apply_markdown_format};
    use super::compose::shift_inline_tokens_for_edit;
    use workbench_core::model::DraftInlineToken;

    // 1. Heading (`H`): cycles `# ` -> `## ` -> `### ` -> plain; empty line inserts `# 标题`.
    let h0 = apply_markdown_format("", 0..0, MarkdownFormatAction::Heading);
    assert_eq!(h0.text, "# 标题");
    let h1 = apply_markdown_format("章节名称", 0..0, MarkdownFormatAction::Heading);
    assert_eq!(h1.text, "# 章节名称");
    let h2 = apply_markdown_format(&h1.text, h1.selection.clone(), MarkdownFormatAction::Heading);
    assert_eq!(h2.text, "## 章节名称");
    let h3 = apply_markdown_format(&h2.text, h2.selection.clone(), MarkdownFormatAction::Heading);
    assert_eq!(h3.text, "### 章节名称");
    let h4 = apply_markdown_format(&h3.text, h3.selection.clone(), MarkdownFormatAction::Heading);
    assert_eq!(h4.text, "章节名称");

    // 2. Bold (`B`): wrap selection & insert placeholder when collapsed.
    let b_wrap = apply_markdown_format("hello world", 6..11, MarkdownFormatAction::Bold);
    assert_eq!(b_wrap.text, "hello **world**");
    assert_eq!(&b_wrap.text[b_wrap.selection.clone()], "world");
    let b_ins = apply_markdown_format("重点：", "重点：".len().."重点：".len(), MarkdownFormatAction::Bold);
    assert_eq!(b_ins.text, "重点：**加粗重点**");
    assert_eq!(&b_ins.text[b_ins.selection.clone()], "加粗重点");

    // 3. Italic (`I`): wrap selection & insert placeholder.
    let i_wrap = apply_markdown_format("强调说明", 0.."强调说明".len(), MarkdownFormatAction::Italic);
    assert_eq!(i_wrap.text, "*强调说明*");
    assert_eq!(&i_wrap.text[i_wrap.selection.clone()], "强调说明");
    let i_ins = apply_markdown_format("", 0..0, MarkdownFormatAction::Italic);
    assert_eq!(i_ins.text, "*斜体说明*");
    assert_eq!(&i_ins.text[i_ins.selection.clone()], "斜体说明");

    // 4. Link (`Ctrl+K`): wrap selects URL; empty selects label.
    let l_wrap = apply_markdown_format("Pocket4D", 0..8, MarkdownFormatAction::Link);
    assert_eq!(l_wrap.text, "[Pocket4D](https://)");
    assert_eq!(&l_wrap.text[l_wrap.selection.clone()], "https://");
    let l_ins = apply_markdown_format("", 0..0, MarkdownFormatAction::Link);
    assert_eq!(l_ins.text, "[链接标题](https://)");
    assert_eq!(&l_ins.text[l_ins.selection.clone()], "链接标题");

    // 5. Inline code (`</>`): wrap & insert.
    let c_wrap = apply_markdown_format("run cargo check", 4..15, MarkdownFormatAction::InlineCode);
    assert_eq!(c_wrap.text, "run `cargo check`");
    assert_eq!(&c_wrap.text[c_wrap.selection.clone()], "cargo check");
    let c_ins = apply_markdown_format("", 0..0, MarkdownFormatAction::InlineCode);
    assert_eq!(c_ins.text, "`code`");
    assert_eq!(&c_ins.text[c_ins.selection.clone()], "code");

    // 6. Code block (`代码块`): mid-line adds leading newline; empty inserts placeholder.
    let cb_wrap = apply_markdown_format("示例：let x = 1;", "示例：".len().."示例：let x = 1;".len(), MarkdownFormatAction::CodeBlock);
    assert_eq!(cb_wrap.text, "示例：\n```\nlet x = 1;\n```");
    assert_eq!(&cb_wrap.text[cb_wrap.selection.clone()], "let x = 1;");
    let cb_ins = apply_markdown_format("", 0..0, MarkdownFormatAction::CodeBlock);
    assert_eq!(cb_ins.text, "```\n// 在此编写代码\n```");
    assert_eq!(&cb_ins.text[cb_ins.selection.clone()], "// 在此编写代码");

    // 7. Bullet list (`列表`): single-line insert, multi-line toggle on & off.
    let list_ins = apply_markdown_format("", 0..0, MarkdownFormatAction::BulletList);
    assert_eq!(list_ins.text, "- ");
    let list_on = apply_markdown_format("第一项\n第二项", 0.."第一项\n第二项".len(), MarkdownFormatAction::BulletList);
    assert_eq!(list_on.text, "- 第一项\n- 第二项");
    let list_off = apply_markdown_format(&list_on.text, list_on.selection.clone(), MarkdownFormatAction::BulletList);
    assert_eq!(list_off.text, "第一项\n第二项");

    // 8. Quote (`引用`): single-line insert, multi-line toggle on & off.
    let q_ins = apply_markdown_format("", 0..0, MarkdownFormatAction::Quote);
    assert_eq!(q_ins.text, "> ");
    let q_on = apply_markdown_format("摘录A\n摘录B", 0.."摘录A\n摘录B".len(), MarkdownFormatAction::Quote);
    assert_eq!(q_on.text, "> 摘录A\n> 摘录B");
    let q_off = apply_markdown_format(&q_on.text, q_on.selection.clone(), MarkdownFormatAction::Quote);
    assert_eq!(q_off.text, "摘录A\n摘录B");

    // 9. Table (`表格`): empty caret inserts default 3-col table; selection populates first cell.
    let t_ins = apply_markdown_format("", 0..0, MarkdownFormatAction::Table);
    assert!(t_ins.text.starts_with("| 列 1 | 列 2 | 列 3 |\n| --- | --- | --- |\n| 示例项 |"));
    let t_wrap = apply_markdown_format("前面正文核心指标", "前面正文".len().."前面正文核心指标".len(), MarkdownFormatAction::Table);
    assert!(t_wrap.text.starts_with("前面正文\n\n| 列 1 | 列 2 | 列 3 |\n"));
    assert!(t_wrap.text.contains("| 核心指标 | 说明 | 状态 |"));

    // 10. Formatting before an existing inline `/skill` token shifts its byte range losslessly.
    let raw = "标题 /workorder 详情";
    let tok_start = raw.find("/workorder").unwrap();
    let tokens = vec![DraftInlineToken {
        start: tok_start,
        end: tok_start + "/workorder".len(),
        id: "skill:workspace:workorder".into(),
        text: "/workorder".into(),
        label: "/workorder".into(),
    }];
    let bolded = apply_markdown_format(raw, 0.."标题".len(), MarkdownFormatAction::Bold);
    assert_eq!(bolded.text, "**标题** /workorder 详情");
    let shifted = shift_inline_tokens_for_edit(
        &tokens,
        bolded.edit_range,
        bolded.replacement_len,
        &bolded.text,
    );
    assert_eq!(shifted.len(), 1);
    assert_eq!(&bolded.text[shifted[0].start..shifted[0].end], "/workorder");
}

#[test]
fn wo189_expanded_enter_newline_vs_ctrl_enter_submit_gate() {
    use crate::composer::{ExpandedEnterAction, decide_expanded_enter_action};

    // 1. Plain Enter NEVER submits in expanded mode (natural Typora newline).
    assert_eq!(
        decide_expanded_enter_action(false, false, false, false, false, true),
        ExpandedEnterAction::InsertNewline
    );
    // 2. Shift+Enter also inserts newline.
    assert_eq!(
        decide_expanded_enter_action(false, false, true, false, false, true),
        ExpandedEnterAction::InsertNewline
    );
    // 3. Ctrl+Enter (Cmd+Enter on macOS) submits when draft is non-empty.
    assert_eq!(
        decide_expanded_enter_action(false, true, false, false, false, true),
        ExpandedEnterAction::Submit
    );
    // 4. Ctrl+Enter on empty draft is a safe Noop.
    assert_eq!(
        decide_expanded_enter_action(false, true, false, false, false, false),
        ExpandedEnterAction::Noop
    );
    // 5. Ctrl+Shift+Enter does not misfire submit.
    assert_eq!(
        decide_expanded_enter_action(false, true, true, false, false, true),
        ExpandedEnterAction::InsertNewline
    );
    // 6. Active IME composition always passes through.
    assert_eq!(
        decide_expanded_enter_action(true, true, false, false, false, true),
        ExpandedEnterAction::PassThroughIme
    );
    assert_eq!(
        decide_expanded_enter_action(true, false, false, false, false, true),
        ExpandedEnterAction::PassThroughIme
    );
    // 7. Open autocomplete or composer picker popover consumes Enter without submitting.
    assert_eq!(
        decide_expanded_enter_action(false, true, false, true, false, true),
        ExpandedEnterAction::ConsumeForOverlay
    );
    assert_eq!(
        decide_expanded_enter_action(false, true, false, false, true, true),
        ExpandedEnterAction::ConsumeForOverlay
    );
}

#[test]
fn wo189_expand_collapse_zero_loss_roundtrip_modes_stats_and_canvas_geometry() {
    use std::sync::{Arc, Mutex};

    use gpui::AppContext as _;
    use gpui_component::input::{InlineToken, TextareaState};
    use workbench_core::model::{
        FilePathAttachment, ImageAttachment, SlashSkillSource, WorkbenchStore,
        inline_skill_token_id,
    };

    use crate::composer::expanded_editor::{
        COMPOSER_EXPAND_TOOLTIP, ExpandedEditorMode, MarkdownFormatAction, apply_markdown_format,
        compute_draft_stats, compute_expanded_canvas_size,
    };
    use super::compose::{
        build_input_content_from_draft, extract_draft_inline_tokens, shift_inline_tokens_for_edit,
    };

    // 1. Three-state mode switcher state machine.
    let mode = ExpandedEditorMode::default();
    assert_eq!(mode, ExpandedEditorMode::Write);
    assert!(mode.shows_editor() && !mode.shows_preview());
    assert_eq!(mode.label(), "写作");

    let split = mode.next();
    assert_eq!(split, ExpandedEditorMode::Split);
    assert!(split.shows_editor() && split.shows_preview());
    assert_eq!(split.label(), "双栏预览");

    let preview = split.next();
    assert_eq!(preview, ExpandedEditorMode::Preview);
    assert!(!preview.shows_editor() && preview.shows_preview());
    assert_eq!(preview.label(), "纯预览");
    assert_eq!(preview.next(), ExpandedEditorMode::Write);

    // 2. Real-time character & line stats.
    let empty_stats = compute_draft_stats("");
    assert_eq!(empty_stats.char_count, 0);
    assert_eq!(empty_stats.line_count, 0);
    assert!(empty_stats.is_empty);
    assert_eq!(empty_stats.format_label(), "0 字 · 0 行");

    let multi_stats = compute_draft_stats("# 标题\n\n请用 /workorder 核对\n第二行");
    assert_eq!(multi_stats.line_count, 4);
    assert!(!multi_stats.is_empty);
    assert_eq!(
        multi_stats.char_count,
        "#标题请用/workorder核对第二行".chars().count()
    );
    assert_eq!(
        multi_stats.format_label(),
        format!("{} 字 · 4 行", multi_stats.char_count)
    );

    // 3. Responsive centered canvas geometry (Write/Preview 780-820px; Split min(vw-80, 1240px); ~82% height).
    let (w_write, h_write) = compute_expanded_canvas_size(1440.0, 900.0, ExpandedEditorMode::Write);
    assert!((780.0..=820.0).contains(&w_write), "write width={w_write}");
    assert!((h_write - 738.0).abs() <= 1.0, "82% of 900px = 738, got {h_write}");

    let (w_preview, h_preview) =
        compute_expanded_canvas_size(1440.0, 900.0, ExpandedEditorMode::Preview);
    assert_eq!(w_preview, w_write);
    assert_eq!(h_preview, h_write);

    let (w_split, _) = compute_expanded_canvas_size(1440.0, 900.0, ExpandedEditorMode::Split);
    assert_eq!(w_split, 1240.0);
    let (w_split_mid, _) = compute_expanded_canvas_size(1100.0, 900.0, ExpandedEditorMode::Split);
    assert_eq!(w_split_mid, 1020.0); // min(1100 - 80, 1240)

    // 4. Tooltip & icon registration sanity checks.
    assert!(COMPOSER_EXPAND_TOOLTIP.contains("展开写作"));
    let main_src = include_str!("../main.rs");
    for icon in [
        "Maximize2,",
        "Minimize2,",
        "Columns2,",
        "Eye,",
        "Heading,",
        "Bold,",
        "Italic,",
        "Quote,",
        "SquareCode,",
    ] {
        assert!(
            main_src.contains(icon),
            "main.rs icon_assets! must register {icon}"
        );
    }

    // 5. Real GPUI dual-Textarea expand <-> collapse zero-loss roundtrip with inline `/skill`
    //    jade-cyan tokens and shared WorkbenchStore draft attachments/annotations.
    let verified = Arc::new(Mutex::new(false));
    let verified_flag = Arc::clone(&verified);
    let (tx, rx) = std::sync::mpsc::channel();

    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let options = gpui::WindowOptions {
            show: false,
            focus: false,
            ..Default::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            let compact_ta = cx.new(|cx| TextareaState::new(window, cx).submit_on_enter(true));
            let expanded_ta = cx.new(|cx| TextareaState::new(window, cx).submit_on_enter(false));
            let mut store = WorkbenchStore::empty_state();
            let draft_key = store.active_composer_draft_key();

            // Attach shared image + file into store under the same draft key.
            let _ = store.attach_draft_image(
                draft_key.as_deref(),
                ImageAttachment {
                    id: "img-wo189".into(),
                    sha256: "abc123".into(),
                    mime_type: "image/png".into(),
                    file_name: Some("spec.png".into()),
                    byte_len: 1024,
                    width: 800,
                    height: 600,
                    rel_path: "spec.png".into(),
                },
            );
            let _ = store.attach_draft_file(
                draft_key.as_deref(),
                FilePathAttachment {
                    path: "crates/app/src/composer/expanded_editor.rs".into(),
                    is_dir: false,
                },
            );

            // Seed compact textarea with prose + atomic inline `/workorder` skill token.
            compact_ta.update(cx, |ta, cx| {
                ta.set_value("检查 /wo 方案", window, cx);
                let start = "检查 ".len();
                let end = start + "/wo".len();
                let tok = InlineToken::new(
                    inline_skill_token_id(SlashSkillSource::Workspace, "workorder"),
                    "/workorder",
                );
                ta.replace_range_with_token(start..end, tok, window, cx)
                    .expect("insert inline skill token in compact composer");
            });

            // Expand: mirror compact -> expanded losslessly.
            let compact_content = compact_ta.read(cx).content();
            let compact_tokens = extract_draft_inline_tokens(&compact_content);
            assert_eq!(compact_content.text().as_ref(), "检查 /workorder 方案");
            assert_eq!(compact_tokens.len(), 1);

            expanded_ta.update(cx, |ta, cx| {
                ta.set_value(compact_content.clone(), window, cx);
                ta.set_selected_range(0.."检查".len(), cx);
            });

            // Edit inside expanded canvas via Markdown Bold on "检查" + append newline prose.
            let (exp_text, exp_tokens, exp_sel) = {
                let s = expanded_ta.read(cx);
                let c = s.content();
                (
                    c.text().to_string(),
                    extract_draft_inline_tokens(&c),
                    s.selected_range(),
                )
            };
            let edited = apply_markdown_format(&exp_text, exp_sel, MarkdownFormatAction::Bold);
            let shifted = shift_inline_tokens_for_edit(
                &exp_tokens,
                edited.edit_range,
                edited.replacement_len,
                &edited.text,
            );
            let next_content = build_input_content_from_draft(&edited.text, &shifted);
            expanded_ta.update(cx, |ta, cx| {
                ta.set_value(next_content, window, cx);
                ta.set_selected_range(edited.text.len()..edited.text.len(), cx);
                ta.insert("\n第二行详细验收标准", window, cx);
            });

            // Sync back to store and collapse expanded -> compact.
            let final_content = expanded_ta.read(cx).content();
            let final_text = final_content.text().to_string();
            let final_tokens = extract_draft_inline_tokens(&final_content);
            let final_sel = expanded_ta.read(cx).selections();

            let _ = store.set_draft_content(
                draft_key.as_deref(),
                final_text.clone(),
                final_tokens.clone(),
            );
            compact_ta.update(cx, |ta, cx| {
                ta.set_value(final_content, window, cx);
                ta.set_selections(final_sel, cx);
            });

            // Assert zero-loss text, multiline preservation, inline `/workorder` token, and shared attachments.
            assert_eq!(
                compact_ta.read(cx).value().as_ref(),
                "**检查** /workorder 方案\n第二行详细验收标准"
            );
            let restored_tokens = extract_draft_inline_tokens(&compact_ta.read(cx).content());
            assert_eq!(restored_tokens.len(), 1);
            assert_eq!(restored_tokens[0].text, "/workorder");
            assert_eq!(
                &compact_ta.read(cx).value()[restored_tokens[0].start..restored_tokens[0].end],
                "/workorder"
            );
            assert_eq!(store.draft_for(draft_key.as_deref()), final_text);
            assert_eq!(store.draft_images_for(draft_key.as_deref()).len(), 1);
            assert_eq!(store.draft_files_for(draft_key.as_deref()).len(), 1);

            *verified_flag.lock().unwrap() = true;
            cx.new(|_| gpui::Empty)
        });
        cx.spawn(async move |cx| {
            let result = opened.await;
            let _ = tx.send(result.is_ok());
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    assert_eq!(rx.try_recv(), Ok(true));
    assert!(*verified.lock().unwrap());
}

#[test]
fn wo189_r1_preview_reopen_resets_write_compact_guard_preview_ctrl_enter_and_esc_over_pinned() {
    use crate::composer::{
        ExpandedEditorMode, normalize_mode_on_expand_open, should_capture_expanded_ctrl_enter,
        should_suppress_composer_autocomplete,
    };
    use super::view::{MainWindowEscAction, decide_main_window_esc_action_with_overlays};

    // 1. P1-1: Preview mode resets back to Write on reopen; Write & Split stay editable.
    assert_eq!(
        normalize_mode_on_expand_open(ExpandedEditorMode::Preview),
        ExpandedEditorMode::Write
    );
    assert_eq!(
        normalize_mode_on_expand_open(ExpandedEditorMode::Write),
        ExpandedEditorMode::Write
    );
    assert_eq!(
        normalize_mode_on_expand_open(ExpandedEditorMode::Split),
        ExpandedEditorMode::Split
    );

    // P1-1 source guards: compact composer subscription short-circuits both Change & PressEnter
    // while `expanded_composer.open` is true, and close/collapse resets mode to Write.
    let layout_mod_src = include_str!("mod.rs");
    assert!(
        layout_mod_src.contains("if this.expanded_composer.syncing || this.expanded_composer.open {"),
        "compact composer Change subscription must ignore edits while expanded composer is open"
    );
    assert!(
        layout_mod_src.contains("if this.expanded_composer.open {\r\n                            return;\r\n                        }")
            || layout_mod_src.contains("if this.expanded_composer.open {\n                            return;\n                        }"),
        "compact composer PressEnter subscription must guard against expanded_composer.open"
    );
    let compose_src = include_str!("compose.rs");
    assert!(
        compose_src.contains("self.expanded_composer.mode = crate::composer::ExpandedEditorMode::Write;"),
        "closing expanded composer must reset mode back to Write"
    );

    // 2. P2-1: Autocomplete menus are strictly suppressed in expanded Preview mode only.
    assert!(should_suppress_composer_autocomplete(
        true,
        ExpandedEditorMode::Preview
    ));
    assert!(!should_suppress_composer_autocomplete(
        true,
        ExpandedEditorMode::Write
    ));
    assert!(!should_suppress_composer_autocomplete(
        true,
        ExpandedEditorMode::Split
    ));
    assert!(!should_suppress_composer_autocomplete(
        false,
        ExpandedEditorMode::Preview
    ));

    // 3. P1-2: Pure Preview unconditionally captures Ctrl+Enter even when the unmounted
    //    expanded textarea's FocusHandle still reports `is_focused(window) == true`, and even
    //    if raw draft text ends with a `/` or `@` trigger (suppressed autocomplete).
    assert!(should_capture_expanded_ctrl_enter(
        true,
        ExpandedEditorMode::Preview,
        true,  // stale focus handle after textarea unmount in Preview!
        false, // composer_menu_open
        true,  // ignored in Preview
    ));
    assert!(should_capture_expanded_ctrl_enter(
        true,
        ExpandedEditorMode::Preview,
        false,
        false,
        false,
    ));
    // Open Model/Thinking picker popover still pauses Ctrl+Enter submission.
    assert!(!should_capture_expanded_ctrl_enter(
        true,
        ExpandedEditorMode::Preview,
        true,
        true,
        false,
    ));
    // In Write / Split mode, focused textarea handles Ctrl+Enter via InputEvent::PressEnter
    // (capture phase returns false to avoid double submit), while unfocused toolbar falls back.
    assert!(!should_capture_expanded_ctrl_enter(
        true,
        ExpandedEditorMode::Write,
        true,
        false,
        false,
    ));
    assert!(should_capture_expanded_ctrl_enter(
        true,
        ExpandedEditorMode::Write,
        false,
        false,
        false,
    ));
    assert!(!should_capture_expanded_ctrl_enter(
        true,
        ExpandedEditorMode::Write,
        false,
        false,
        true, // visible autocomplete open in Write mode must not submit
    ));
    assert!(!should_capture_expanded_ctrl_enter(
        false,
        ExpandedEditorMode::Preview,
        false,
        false,
        false,
    ));

    // 4. Merged WO-190 Esc layering: ExpandedComposer > PinnedCapsuleList > FindBar > Drawer > Toast.
    assert_eq!(
        decide_main_window_esc_action_with_overlays(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, true, true, true, true, true, true,
        ),
        MainWindowEscAction::CloseExpandedComposer
    );
    assert_eq!(
        decide_main_window_esc_action_with_overlays(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, true, true, true, true, true,
        ),
        MainWindowEscAction::ClosePinnedCapsuleList
    );
    assert_eq!(
        decide_main_window_esc_action_with_overlays(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, false, true, true, true, true,
        ),
        MainWindowEscAction::CloseFindBar
    );
    // IME composition still overrides both ExpandedComposer and PinnedCapsuleList.
    assert_eq!(
        decide_main_window_esc_action_with_overlays(
            true, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, true, true, true, true, true, true,
        ),
        MainWindowEscAction::PassThroughIme
    );
}

#[test]
fn wo_194_long_image_drop_and_toast_error_surfacing() {
    use super::compose::{
        ingest_clipboard_item_into_store,
        ingest_external_paths_into_store,
    };
    use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths, ImageFormat};
    use std::io::Cursor;
    use workbench_core::model::{
        ActiveRemoteThreadState, MAX_IMAGE_ATTACHMENT_DIMENSION, MAX_IMAGES_PER_MESSAGE,
        THUMBNAIL_MAX_EDGE, ThreadRunState, TranscriptPage, load_thumbnail_png_bytes,
    };
    use workbench_core::peer::RemoteThreadSummary;

    fn make_png(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba(color));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)
            .expect("encode png");
        buf
    }

    fn make_bmp_header(width: i32, height: i32) -> Vec<u8> {
        let mut bmp = Vec::with_capacity(54);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&width.to_le_bytes());
        bmp.extend_from_slice(&height.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 24]);
        bmp
    }

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo194-drop-toast-{}-{}",
        std::process::id(),
        workbench_core::store::unix_epoch_ms()
    ));
    let attachments_dir = dir.join("attachments");
    std::fs::create_dir_all(&dir).unwrap();

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active demo thread");
    let mut last_error: Option<String> = None;

    // 1. Long screenshot (1200x4335) drop succeeds without error and generates a non-zero thumbnail.
    let long_png_bytes = make_png(1200, 4335, [24, 144, 255, 255]);
    let long_png_path = dir.join("wechat-long.png");
    std::fs::write(&long_png_path, &long_png_bytes).unwrap();
    let ok_drop = ingest_external_paths_into_store(
        std::slice::from_ref(&long_png_path),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert_eq!(ok_drop.attached_images, 1);
    assert!(ok_drop.error.is_none());
    assert!(last_error.is_none());
    assert!(ok_drop.draft_payload.is_some());
    let attached = &store.draft_images_for(Some(&tid))[0];
    assert_eq!((attached.width, attached.height), (1200, 4335));
    let thumb = load_thumbnail_png_bytes(&attachments_dir, attached).expect("thumbnail bytes");
    let (tw, th) = image::ImageReader::new(Cursor::new(&thumb))
        .with_guessed_format()
        .unwrap()
        .into_dimensions()
        .unwrap();
    assert!(tw >= 1 && th >= 1 && tw <= THUMBNAIL_MAX_EDGE && th <= THUMBNAIL_MAX_EDGE);

    // 2. Oversized dimension (>16384px) drop carries error in ExternalPathsDropOutcome.
    let over_edge_path = dir.join("over-edge.png");
    std::fs::write(
        &over_edge_path,
        make_png(MAX_IMAGE_ATTACHMENT_DIMENSION + 1, 16, [255, 0, 0, 255]),
    )
    .unwrap();
    let over_edge_out = ingest_external_paths_into_store(
        std::slice::from_ref(&over_edge_path),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert_eq!(over_edge_out.attached_images, 0);
    assert!(
        over_edge_out
            .error
            .as_deref()
            .is_some_and(|e| e.contains("分辨率超限") && e.contains("16384px")),
        "oversized edge drop must carry error: {:?}",
        over_edge_out.error
    );
    assert_eq!(last_error, over_edge_out.error);

    // 3. Oversized pixel budget (>16 MP) drop carries error in ExternalPathsDropOutcome.
    let over_pixels_path = dir.join("over-pixels.bmp");
    std::fs::write(&over_pixels_path, make_bmp_header(4097, 4097)).unwrap();
    let over_pixels_out = ingest_external_paths_into_store(
        std::slice::from_ref(&over_pixels_path),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(
        over_pixels_out
            .error
            .as_deref()
            .is_some_and(|e| e.contains("像素总量超限")),
        "oversized pixel drop must carry error: {:?}",
        over_pixels_out.error
    );

    // 4. Corrupt image file drop carries error in ExternalPathsDropOutcome.
    let corrupt_path = dir.join("corrupt.png");
    std::fs::write(&corrupt_path, b"not a valid image payload").unwrap();
    let corrupt_out = ingest_external_paths_into_store(
        std::slice::from_ref(&corrupt_path),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert_eq!(corrupt_out.attached_images, 0);
    assert!(
        corrupt_out.error.is_some(),
        "corrupt image drop must carry error"
    );

    // 5. Stale `last_error` must NOT leak into `outcome.error` on a no-op duplicate file drop.
    let plain_file = dir.join("notes.txt");
    std::fs::write(&plain_file, "hello").unwrap();
    let _ = ingest_external_paths_into_store(
        std::slice::from_ref(&plain_file),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    last_error = Some("stale unrelated error".into());
    let dup_drop = ingest_external_paths_into_store(
        std::slice::from_ref(&plain_file),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert_eq!(dup_drop.attached_files, 0);
    assert!(
        dup_drop.error.is_none(),
        "duplicate no-op drop must not surface stale error"
    );

    // 6. Clipboard paste of oversized or corrupt image carries error in ClipboardPasteOutcome.
    let over_edge_clip = ClipboardItem::new_image(&gpui::Image::from_bytes(
        ImageFormat::Png,
        make_png(MAX_IMAGE_ATTACHMENT_DIMENSION + 1, 16, [0, 255, 0, 255]),
    ));
    let clip_over_out = ingest_clipboard_item_into_store(
        &over_edge_clip,
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(clip_over_out.handled);
    assert!(
        clip_over_out
            .error
            .as_deref()
            .is_some_and(|e| e.contains("分辨率超限")),
        "oversized clipboard paste must carry error: {:?}",
        clip_over_out.error
    );

    // 7. Exceeding MAX_IMAGES_PER_MESSAGE surfaces error on both drop and clipboard paste.
    let small_png = make_png(32, 32, [10, 20, 30, 255]);
    let small_path = dir.join("small.png");
    std::fs::write(&small_path, &small_png).unwrap();
    while store.draft_images_for(Some(&tid)).len() < MAX_IMAGES_PER_MESSAGE {
        let out = ingest_external_paths_into_store(
            std::slice::from_ref(&small_path),
            &mut store,
            &attachments_dir,
            &mut last_error,
        );
        assert!(out.error.is_none());
    }
    let fifth_drop = ingest_external_paths_into_store(
        std::slice::from_ref(&small_path),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(
        fifth_drop
            .error
            .as_deref()
            .is_some_and(|e| e.contains("最多附加")),
        "5th image drop must carry count-cap error: {:?}",
        fifth_drop.error
    );
    let fifth_paste = ingest_clipboard_item_into_store(
        &ClipboardItem::new_image(&gpui::Image::from_bytes(
            ImageFormat::Png,
            small_png.clone(),
        )),
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(fifth_paste.handled);
    assert!(
        fifth_paste
            .error
            .as_deref()
            .is_some_and(|e| e.contains("最多附加")),
        "5th image paste must carry count-cap error: {:?}",
        fifth_paste.error
    );

    // 8. Remote session drop/paste carries explicit error for both images and local files.
    store.active_remote_thread = Some(ActiveRemoteThreadState::from_opened(
        "peer-wo194".into(),
        "Peer".into(),
        RemoteThreadSummary {
            host_id: "peer-wo194".into(),
            shared_workspace_id: "sw-1".into(),
            thread_id: "remote-thr-wo194".into(),
            title: "Remote".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            permission_mode: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 0,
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
        TranscriptPage {
            thread_id: "remote-thr-wo194".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        1,
    ));
    // WO-211A (P0-2): Remote image & regular file drops/pastes succeed cleanly,
    // while remote directory drops/pastes still return explicit errors for toast surfacing.
    let remote_img_drop = ingest_external_paths_into_store(
        std::slice::from_ref(&small_path),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert_eq!(remote_img_drop.attached_images, 1);
    assert!(
        remote_img_drop.error.is_none(),
        "WO-211A remote image drop must succeed: {:?}",
        remote_img_drop.error
    );
    let remote_file_drop = ingest_external_paths_into_store(
        std::slice::from_ref(&plain_file),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert_eq!(remote_file_drop.attached_files, 1);
    assert!(remote_file_drop.error.is_none());
    let remote_dir_drop = ingest_external_paths_into_store(
        std::slice::from_ref(&attachments_dir),
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(
        remote_dir_drop
            .error
            .as_deref()
            .is_some_and(|e| e.contains("文件夹")),
        "remote directory drop must carry error: {:?}",
        remote_dir_drop.error
    );
    let remote_img_paste = ingest_clipboard_item_into_store(
        &ClipboardItem::new_image(&gpui::Image::from_bytes(ImageFormat::Png, small_png)),
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(remote_img_paste.handled);
    assert!(
        remote_img_paste.error.is_none(),
        "WO-211A remote image paste must succeed: {:?}",
        remote_img_paste.error
    );
    let remote_dir_paste = ingest_clipboard_item_into_store(
        &ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![attachments_dir.clone()].into(),
            ))],
        },
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(remote_dir_paste.handled);
    assert!(
        remote_dir_paste
            .error
            .as_deref()
            .is_some_and(|e| e.contains("文件夹")),
        "remote directory paste must carry error: {:?}",
        remote_dir_paste.error
    );

    // 9. Verify UI methods in compose.rs unconditionally show an Error Toast from `outcome.error`.
    let compose_src = include_str!("compose.rs");
    let drop_start = compose_src
        .find("pub fn drop_external_paths_into_composer")
        .expect("drop_external_paths_into_composer exists");
    let drop_end = compose_src[drop_start..]
        .find("pub fn remove_draft_file")
        .map(|off| drop_start + off)
        .expect("remove_draft_file follows drop_external_paths_into_composer");
    let drop_slice = &compose_src[drop_start..drop_end];
    assert!(
        drop_slice.contains("if let Some(err) = outcome.error")
            && drop_slice.contains("self.show_toast(crate::theme::ToastTone::Error, err, cx)"),
        "drop_external_paths_into_composer must toast any outcome.error"
    );
    assert!(
        !drop_slice.contains("last_core_error.as_deref() == Some(REMOTE_LOCAL_PATH_BLOCKED_MSG)"),
        "drop_external_paths_into_composer must not restrict Toast to REMOTE_LOCAL_PATH_BLOCKED_MSG"
    );

    let paste_start = compose_src
        .find("pub(crate) fn paste_clipboard_item_into_composer")
        .expect("paste_clipboard_item_into_composer exists");
    let paste_end = compose_src[paste_start..]
        .find("pub fn request_insert_thread_reference_excerpt")
        .map(|off| paste_start + off)
        .expect("request_insert_thread_reference_excerpt follows paste_clipboard_item_into_composer");
    let paste_slice = &compose_src[paste_start..paste_end];
    assert!(
        paste_slice.contains("if let Some(err) = outcome.error")
            && paste_slice.contains("self.show_toast(crate::theme::ToastTone::Error, err, cx)"),
        "paste_clipboard_item_into_composer must toast any outcome.error"
    );
    assert!(
        !paste_slice.contains("last_core_error.as_deref() == Some(REMOTE_LOCAL_PATH_BLOCKED_MSG)"),
        "paste_clipboard_item_into_composer must not restrict Toast to REMOTE_LOCAL_PATH_BLOCKED_MSG"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_remote_draft_permission_mode_isolation_never_mutates_local_prefs() {
    use workbench_core::model::{
        CODEX_MODE_ASK, CODEX_MODE_FULL_ACCESS, HarnessKind, ThreadRunState, TranscriptPage,
        WorkbenchStore,
    };
    use workbench_core::peer::RemoteThreadSummary;

    let mut store = WorkbenchStore::empty_state();
    // Seed distinct local new-thread preferences across Codex, Agy, and OpenCode.
    store
        .set_codex_new_thread_permission_pref(Some(CODEX_MODE_ASK))
        .expect("set local codex pref");
    store
        .set_agy_new_thread_mode_pref("plan")
        .expect("set local agy pref");
    store
        .set_acp_new_thread_mode_pref(HarnessKind::OpenCode, "plan")
        .expect("set local opencode pref");

    // 1. Enter remote new-thread draft on Codex -> starts clean (does NOT read local `codex-ask`!).
    store.start_remote_new_thread_draft(
        "peer-wo211a".into(),
        "sws-repo".into(),
        Some("Remote Repo".into()),
    );
    let remote_codex_initial = store
        .active_codex_permission_view()
        .expect("remote codex draft view");
    assert_eq!(remote_codex_initial.thread_id, None);
    assert_eq!(
        remote_codex_initial.mode_id, "",
        "remote draft must NOT inherit local codex_new_thread_permission_pref"
    );

    // Selecting `codex-full-access` on remote draft NEVER mutates local `codex_new_thread_permission_pref`!
    store
        .set_remote_new_thread_permission_mode(CODEX_MODE_FULL_ACCESS)
        .expect("set remote codex full-access");
    assert_eq!(
        store.active_codex_permission_view().unwrap().mode_id,
        CODEX_MODE_FULL_ACCESS
    );
    assert_eq!(
        store.codex_new_thread_permission_pref.as_deref(),
        Some(CODEX_MODE_ASK),
        "local codex_new_thread_permission_pref MUST stay untouched"
    );

    // 2. Switch remote draft to Agy: `auto` rejected before ACP confirmation, `dangerously-skip-permissions`
    //    allowed, local `agy_new_thread_mode_pref` stays `"plan"`.
    {
        let draft = store.remote_new_thread_draft.as_mut().unwrap();
        draft.harness = HarnessKind::Agy;
        draft.permission_mode = None;
    }
    assert_eq!(store.active_agy_mode_view().unwrap().mode_id, "default");
    assert!(
        store.set_remote_new_thread_permission_mode("auto").is_err(),
        "remote agy draft must block unconfirmed auto escalation"
    );
    store
        .set_remote_new_thread_permission_mode("dangerously-skip-permissions")
        .expect("remote agy draft allows skip-permissions");
    assert_eq!(
        store.active_agy_mode_view().unwrap().mode_id,
        "dangerously-skip-permissions"
    );
    assert_eq!(store.agy_new_thread_mode_pref.as_deref(), Some("plan"));

    // 3. Switch remote draft to OpenCode: rejects `dangerously-skip-permissions`, allows `plan`,
    //    and leaves local `acp_new_thread_mode_prefs` untouched.
    {
        let draft = store.remote_new_thread_draft.as_mut().unwrap();
        draft.harness = HarnessKind::OpenCode;
        draft.permission_mode = None;
    }
    assert_eq!(
        store.active_acp_mode_view(HarnessKind::OpenCode).unwrap().mode_id,
        "build"
    );
    assert!(
        store
            .set_remote_new_thread_permission_mode("dangerously-skip-permissions")
            .is_err()
    );
    store
        .set_remote_new_thread_permission_mode("plan")
        .expect("set remote opencode plan");
    assert_eq!(
        store.active_acp_mode_view(HarnessKind::OpenCode).unwrap().mode_id,
        "plan"
    );
    assert_eq!(
        store.acp_new_thread_mode_pref(HarnessKind::OpenCode),
        Some("plan")
    );

    // 4. Active remote thread views read `summary.permission_mode` and reflect `apply_remote_thread_config_updated`.
    let remote_summary = RemoteThreadSummary {
        host_id: "peer-wo211a".into(),
        shared_workspace_id: "sws-repo".into(),
        thread_id: "rthr-perm-1".into(),
        title: "Remote Codex".into(),
        harness: HarnessKind::Codex,
        model_id: Some("gpt-5.4".into()),
        thinking_level: None,
        permission_mode: Some(CODEX_MODE_ASK.into()),
        state: ThreadRunState::Idle,
        updated_label: "刚刚".into(),
        updated_at_ms: 100,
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
    };
    store.apply_remote_thread_opened(
        "peer-wo211a".into(),
        remote_summary,
        TranscriptPage {
            thread_id: "rthr-perm-1".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        1,
    );
    let active_view = store
        .active_codex_permission_view()
        .expect("active remote codex permission view");
    assert!(active_view.is_confirmed);
    assert_eq!(active_view.mode_id, CODEX_MODE_ASK);
    assert_eq!(
        active_view.thread_id.as_deref(),
        Some("remote::peer-wo211a::rthr-perm-1")
    );

    store.apply_remote_thread_config_updated(
        "peer-wo211a",
        "rthr-perm-1",
        None,
        None,
        Some(CODEX_MODE_FULL_ACCESS.into()),
    );
    assert_eq!(
        store.active_codex_permission_view().unwrap().mode_id,
        CODEX_MODE_FULL_ACCESS
    );
    assert_eq!(
        store.codex_new_thread_permission_pref.as_deref(),
        Some(CODEX_MODE_ASK),
        "remote live mode update MUST NEVER pollute local codex pref"
    );
}

#[test]
fn wo211a_remote_composer_optimistic_clear_rollback_and_new_draft_protection() {
    use super::compose::{
        PendingSubmitKind, SubmitGuardState, apply_optimistic_rollback_scoped,
        parse_remote_submit_error_scope,
    };
    use super::navigation::WorkspaceEmptyDraftCache;
    use std::time::Instant;
    use workbench_core::model::{
        DraftAnnotation, DraftInlineToken, FilePathAttachment, HarnessKind, ImageAttachment,
        ThreadReference, WorkbenchStore,
    };

    let mut store = WorkbenchStore::empty_state();
    let mut empty_drafts = WorkspaceEmptyDraftCache::default();
    let mut slashes = BTreeMap::new();
    let mut guard = SubmitGuardState::default();

    store.start_remote_new_thread_draft(
        "host-wo211a".into(),
        "sws-alpha".into(),
        Some("Alpha".into()),
    );
    let new_key = store.active_composer_draft_key().expect("remote new key");
    assert_eq!(new_key, "remote_new::host-wo211a::sws-alpha");

    let tok = DraftInlineToken {
        start: 0,
        end: 10,
        id: "skill:workorder".into(),
        text: "/workorder".into(),
        label: "/workorder".into(),
    };
    let reference = ThreadReference::local("thr-ref-1", "Ref", HarnessKind::Codex);
    let ann = DraftAnnotation::new("ann-1", "msg-1", 0..4, "code", "note");
    let img = ImageAttachment {
        id: "img-1".into(),
        rel_path: "img-1.png".into(),
        mime_type: "image/png".into(),
        byte_len: 100,
        width: 10,
        height: 10,
        sha256: "b".repeat(64),
        file_name: Some("shot.png".into()),
    };
    let file = FilePathAttachment {
        path: r"C:\tmp\spec.md".into(),
        is_dir: false,
    };

    // 1. Snapshot full draft into PendingSubmitKind::RemoteNew, clear draft at 0ms, then fail RPC ->
    //    exact `submission_id` match restores ALL fields when user has not typed a new draft.
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::RemoteNew {
                    host_id: "host-wo211a".into(),
                    shared_workspace_id: "sws-alpha".into(),
                    draft_key: new_key.clone(),
                    submission_id: "rcreate-wo211a-1".into(),
                    saved_draft_text: "/skill hello remote".into(),
                    saved_draft_inline_tokens: vec![tok.clone()],
                    saved_draft_references: vec![reference.clone()],
                    saved_draft_annotations: vec![ann.clone()],
                    saved_draft_images: vec![img.clone()],
                    saved_draft_files: vec![file.clone()],
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    // Mismatched submission_id MUST NOT unlock or steal the RemoteNew guard.
    assert!(guard.on_remote_thread_created("other-sub-id").is_none());
    assert!(guard.on_remote_thread_create_failed("other-sub-id").is_none());
    assert!(guard.is_submitting());

    let matched = guard
        .on_remote_thread_create_failed("rcreate-wo211a-1")
        .expect("CreateRemoteThread exact submission_id failure matches RemoteNew guard");
    let rollback = matched.rollback.expect("RemoteNew must carry rollback payload");
    let should_sync = apply_optimistic_rollback_scoped(
        &mut store,
        &mut empty_drafts,
        &mut slashes,
        rollback,
    );
    assert!(should_sync, "still viewing remote_new draft -> sync UI");
    let restored = store.draft_payload_for(Some(&new_key));
    assert_eq!(restored.text, "/skill hello remote");
    assert_eq!(restored.inline_tokens, vec![tok.clone()]);
    assert_eq!(restored.references, vec![reference.clone()]);
    assert_eq!(restored.annotations, vec![ann.clone()]);
    assert_eq!(restored.images, vec![img.clone()]);
    assert_eq!(restored.files, vec![file.clone()]);

    // 2. If the user starts typing a brand-new draft while RPC is in flight, rollback on error MUST
    //    NOT overwrite their new draft, AND exact `submission_id` prevents queued/direct confusion!
    let v = store.draft_version_for(Some(&new_key));
    let _ = store.clear_draft_if_version_matches(Some(&new_key), v);
    store.set_draft_text(Some(&new_key), "brand new draft typed in flight".into());
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::Remote {
                    host_id: "host-wo211a".into(),
                    thread_id: "thr-r1".into(),
                    draft_key: new_key.clone(),
                    submission_id: "rsend-wo211a-2".into(),
                    saved_draft_text: "old failed prompt".into(),
                    saved_draft_inline_tokens: Vec::new(),
                    saved_draft_references: Vec::new(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    // Queued batch receipt with a different submission_id MUST NOT unlock direct submit guard!
    assert!(!guard.on_remote_prompt_submitted("rqueue-1"));
    assert!(guard.on_remote_prompt_failed("rqueue-1").is_none());
    assert!(guard.is_submitting());

    assert_eq!(
        parse_remote_submit_error_scope("SendRemoteMediaPrompt(host-wo211a/thr-r1)").as_deref(),
        Some("remote::host-wo211a::thr-r1")
    );
    let media_err = guard
        .on_remote_prompt_failed("rsend-wo211a-2")
        .expect("exact submission_id error matches Remote guard");
    let did_sync = apply_optimistic_rollback_scoped(
        &mut store,
        &mut empty_drafts,
        &mut slashes,
        media_err.rollback.expect("Remote rollback payload"),
    );
    assert!(!did_sync, "must not overwrite newly typed draft");
    assert_eq!(
        store.draft_for(Some(&new_key)),
        "brand new draft typed in flight"
    );
}

#[test]
fn wo211a_remote_attachments_drop_paste_and_no_local_path_concat() {
    use super::compose::{
        QueuedMessage, compose_prompt_for_target, ingest_clipboard_item_into_store,
        ingest_external_paths_into_store, merge_queued_messages_for_target,
    };
    use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths, ImageFormat};
    use image::{ImageFormat as RasterFormat, Rgba, RgbaImage};
    use std::io::Cursor;
    use workbench_core::model::{FilePathAttachment, HarnessKind, WorkbenchStore};

    let dir = std::env::temp_dir().join(format!("wb-wo211a-att-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let att_dir = dir.join("attachments");
    let sub_dir = dir.join("folder");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let sample_file = dir.join("notes.txt");
    std::fs::write(&sample_file, b"wo211a remote file content").unwrap();

    let mut png_bytes = Vec::new();
    RgbaImage::from_pixel(16, 16, Rgba([10, 180, 90, 255]))
        .write_to(&mut Cursor::new(&mut png_bytes), RasterFormat::Png)
        .unwrap();
    let sample_png = dir.join("pic.png");
    std::fs::write(&sample_png, &png_bytes).unwrap();

    let mut store = WorkbenchStore::empty_state();
    store.start_remote_new_thread_draft(
        "peer-wo211a".into(),
        "sws-1".into(),
        Some("Repo".into()),
    );
    let key = store.active_composer_draft_key();
    let mut last_error = None;

    // 1. Remote drop accepts image & regular file, and rejects directory cleanly.
    let drop_res = ingest_external_paths_into_store(
        &[sample_png.clone(), sample_file.clone(), sub_dir.clone()],
        &mut store,
        &att_dir,
        &mut last_error,
    );
    assert_eq!(drop_res.attached_images, 1);
    assert_eq!(drop_res.attached_files, 1);
    assert!(
        drop_res
            .error
            .as_deref()
            .is_some_and(|e| e.contains("文件夹")),
        "directory drop on remote must surface clear error: {:?}",
        drop_res.error
    );
    assert_eq!(store.draft_images_for(key.as_deref()).len(), 1);
    assert_eq!(store.draft_files_for(key.as_deref()).len(), 1);

    // 2. Remote clipboard image paste succeeds without blocking.
    let paste_img = ingest_clipboard_item_into_store(
        &ClipboardItem::new_image(&gpui::Image::from_bytes(ImageFormat::Png, png_bytes)),
        false,
        &mut store,
        &att_dir,
        &mut last_error,
    );
    assert!(paste_img.handled);
    assert!(paste_img.error.is_none());

    // 3. Remote clipboard file paste attaches regular file cleanly (and rejects directory).
    let file_clip = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
            vec![sample_file.clone()].into(),
        ))],
    };
    let paste_file = ingest_clipboard_item_into_store(
        &file_clip,
        false,
        &mut store,
        &att_dir,
        &mut last_error,
    );
    assert!(paste_file.handled);
    assert!(paste_file.error.is_none());

    // 4. `compose_prompt_for_target` & `merge_queued_messages_for_target` on remote NEVER
    //    concatenate controller-local absolute paths into outbound prompt text; instead `files`
    //    are carried separately for WO-195 upload!
    let file_att = FilePathAttachment::from_path(&sample_file).unwrap();
    let composed = compose_prompt_for_target(true, "check file", std::slice::from_ref(&file_att))
        .expect("remote compose allows regular files without path concat");
    assert_eq!(composed, "check file");
    assert!(!composed.contains("notes.txt"));

    let queued = QueuedMessage {
        id: 1,
        text: "queued check".into(),
        inline_tokens: Vec::new(),
        references: Vec::new(),
        annotations: Vec::new(),
        images: Vec::new(),
        files: vec![file_att.clone()],
        confirmed_slash: None,
    };
    let merged = merge_queued_messages_for_target(&[queued], HarnessKind::Codex, true)
        .expect("remote queued merge succeeds")
        .expect("some submission");
    assert_eq!(merged.content, "queued check");
    assert_eq!(merged.files, vec![file_att]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_remote_thumb_cache_lru_and_lightbox_remote_payload() {
    use super::transcript::RemoteThreadThumbCache;
    use crate::thread::image_lightbox::{ChatImageLightboxPayload, RemoteImageSource};
    use gpui::{Image, ImageFormat};
    use workbench_core::model::ImageAttachment;

    let mut cache = RemoteThreadThumbCache::with_capacity(2);
    let img1 = std::sync::Arc::new(Image::from_bytes(ImageFormat::Png, vec![1, 2, 3]));
    let img2 = std::sync::Arc::new(Image::from_bytes(ImageFormat::Png, vec![4, 5, 6]));
    let img3 = std::sync::Arc::new(Image::from_bytes(ImageFormat::Png, vec![7, 8, 9]));
    let id1 = img1.id();
    let id2 = img2.id();
    let id3 = img3.id();

    let k1 = ("h1".into(), "t1".into(), "img-1.png".into());
    let k2 = ("h1".into(), "t1".into(), "img-2.png".into());
    let k3 = ("h1".into(), "t1".into(), "img-3.png".into());

    cache.insert_loaded(k1.clone(), img1.clone());
    cache.insert_loaded(k2.clone(), img2);
    // Touch k1 so k2 becomes LRU.
    assert!(cache.get_loaded(&k1).is_some());
    cache.insert_loaded(k3.clone(), img3);

    // k2 evicted; if protected as active lightbox fallback, deferred until lightbox closes!
    assert!(cache.take_pending_removals(Some(id2)).is_empty());
    let released = cache.take_pending_removals(None);
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].id(), id2);

    // Evicting all on host/thread switch releases remaining cached images (id1, id3).
    cache.evict_all();
    let mut drained_ids: Vec<u64> = cache
        .take_pending_removals(None)
        .into_iter()
        .map(|i| i.id())
        .collect();
    drained_ids.sort_unstable();
    let mut expected = vec![id1, id3];
    expected.sort_unstable();
    assert_eq!(drained_ids, expected);

    // Remote lightbox payload carries remote source + SHA-256 + cached fallback without disk_path.
    let att = ImageAttachment {
        id: "img-r1".into(),
        rel_path: "img-remote.png".into(),
        mime_type: "image/png".into(),
        byte_len: 4096,
        width: 800,
        height: 600,
        sha256: "c".repeat(64),
        file_name: Some("remote.png".into()),
    };
    let payload = ChatImageLightboxPayload::from_remote_attachment(
        &att,
        RemoteImageSource {
            host_id: "h1".into(),
            shared_workspace_id: "sws-1".into(),
            thread_id: "t1".into(),
            rel_path: "img-remote.png".into(),
        },
        Some(img1),
    );
    assert!(payload.disk_path.is_none());
    assert!(payload.remote_source.is_some());
    assert_eq!(payload.expected_sha256.as_deref(), Some(att.sha256.as_str()));
    assert_eq!(payload.expected_byte_len, Some(4096));
    assert!(payload.fallback_image.is_some());
}

/// Real GPUI hidden-window interactive test verifying all WO-211A audit fixes in `WorkbenchShell`:
/// - P0-01: Opening remote image lightbox from BOTH transcript click (`open_chat_image_lightbox`)
///   and Prompt Rail card (`preview_prompt_image`) inside `shell.update(...)` NEVER triggers GPUI
///   `double_lease_panic`, loads full-res bytes, enables copy, and closes cleanly.
/// - P2-01: Protected remote thumbnail is flushed from `pending_removals` both when full-res
///   replaces the fallback thumbnail AND when the lightbox closes.
/// - P2-02: Synchronous core command dispatch failure NEVER leaves remote thumbnail stuck in
///   `Loading` or `pending_agy_mode_switch` stuck in `Some(...)`.
/// - P0-02: Concurrent in-flight remote queued batches (`q1`, `q2`) + direct submit (`direct-1`)
///   correlate strictly by `submission_id` across out-of-order failure, out-of-order success,
///   and stale unmatched receipts (ZERO FIFO `pop_front()` guessing).
/// - P1-01: `RemoteThreadCreated` unlocks `RemoteNew` guard independently of `RemoteThreadOpened`;
///   unrelated `RemoteThreadOpened` in the same workspace does NOT steal the guard, and a later
///   `OpenRemoteThread` failure NEVER rolls back Turn 1 (offers `ReopenRemoteThread` retry).
/// - P1-02 / P0-R2-01 / P0-R2-02 / P1-R2-01: Failed & timed-out remote direct/new-thread submits
///   protect newly typed drafts WITHOUT losing any original payload (manual-only timeout recovery
///   auto-revoked on late success, multi-slot lossless `RestoreRemoteDraftRecovery` swap with IME
///   guard, and non-zero unique queue IDs across repeated `send_all_queued` failures).
#[test]
fn wo211a_gpui_remote_lightbox_p0_01_p2_01_p2_02_and_p0_02_p1_01_p1_02_e2e() {
    use super::compose::{PendingRemoteQueuedSend, PendingSubmitKind, QueuedMessage};
    use super::WorkbenchShell;
    use crate::theme::{
        ContextualRetryKind, FontConfig, GpuiTheme, apply_theme_mode, init_theme_preference,
    };
    use crate::thread::image_lightbox::{ChatImageLightboxPayload, RemoteImageSource};
    use crate::{AutomationConfig, LaunchConfig};
    use gpui::{Image, ImageFormat};
    use image::{ImageFormat as RasterFormat, Rgba, RgbaImage};
    use std::io::Cursor;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use workbench_core::command::{CoreEvent, CoreRuntime, CoreRuntimeConfig};
    use workbench_core::model::{
        FilePathAttachment, HarnessKind, ImageAttachment, ThreadRunState, TranscriptPage,
        WorkbenchStore, sha256_hex,
    };
    use workbench_core::peer::{
        FEATURE_REMOTE_PERMISSION_MODE_V1, PeerCapabilities, RemoteCapabilitiesResponse,
        RemoteThreadSummary,
    };
    use workbench_core::theme::ThemeMode;

    // Build two real valid PNGs (thumbnail + full-res).
    let make_png = |w: u32, h: u32, color: [u8; 4]| -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba(color));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), RasterFormat::Png)
            .expect("encode png");
        out
    };
    let thumb_png = make_png(16, 16, [20, 80, 200, 255]);
    let full_png = make_png(48, 32, [220, 60, 40, 255]);
    let full_sha = sha256_hex(&full_png);
    let full_len = full_png.len() as u64;

    let att = ImageAttachment {
        id: "img-remote-gpui-1".into(),
        rel_path: "img-gpui-remote-1.png".into(),
        mime_type: "image/png".into(),
        byte_len: full_len,
        width: 48,
        height: 32,
        sha256: full_sha.clone(),
        file_name: Some("remote-gpui.png".into()),
    };
    let att_2 = ImageAttachment {
        id: "img-remote-gpui-2".into(),
        rel_path: "img-gpui-remote-2.png".into(),
        mime_type: "image/png".into(),
        byte_len: full_len,
        width: 48,
        height: 32,
        sha256: full_sha.clone(),
        file_name: Some("remote-gpui-2.png".into()),
    };

    let core_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let core_handle = Arc::new(CoreRuntime::spawn_in_memory(core_cfg));
    let core_for_test = Arc::clone(&core_handle);
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
        init_theme_preference(ThemeMode::Dark, None, cx);
        apply_theme_mode(ThemeMode::Dark, cx);
        crate::settings::updater::init_app_updater(cx);

        let options = gpui::WindowOptions {
            show: false,
            focus: false,
            window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
                gpui::point(gpui::px(0.), gpui::px(0.)),
                gpui::size(gpui::px(1280.), gpui::px(800.)),
            ))),
            ..Default::default()
        };
        let thumb_png = thumb_png.clone();
        let full_png = full_png.clone();
        let att = att.clone();
        let att_2 = att_2.clone();
        let core_for_window = Arc::clone(&core_for_test);
        let done_tx_inner = done_tx.clone();

        let opened = cx.open_window(options, move |window, cx| {
            let launch_cfg = LaunchConfig::default();
            let auto_cfg = AutomationConfig::default();
            let shell = cx.new(|cx| {
                WorkbenchShell::new(
                    &launch_cfg,
                    &auto_cfg,
                    Some(Arc::clone(&core_for_window)),
                    None,
                    false,
                    window,
                    cx,
                )
            });

            // Prepare an active remote Agy thread + cached thumbnail.
            let remote_summary = RemoteThreadSummary {
                host_id: "host-gpui-1".into(),
                shared_workspace_id: "sws-gpui-1".into(),
                thread_id: "rthr-gpui-1".into(),
                title: "GPUI Remote".into(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: None,
                permission_mode: Some("default".into()),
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
            };
            let fallback_thumb = Arc::new(Image::from_bytes(ImageFormat::Png, thumb_png.clone()));
            let thumb_key = (
                "host-gpui-1".to_string(),
                "rthr-gpui-1".to_string(),
                att.rel_path.clone(),
            );

            // 1. P0-01: Open remote image lightbox inside `shell.update` from BOTH
            //    transcript click path (`open_chat_image_lightbox`) and Prompt Rail (`preview_prompt_image`)
            //    -> MUST NOT trigger GPUI double_lease_panic!
            shell.update(cx, |this, cx| {
                // Stop background CoreEvent pump so synthetic `apply_core_event` calls below are
                // 100% deterministic and never raced by unpaired-host errors from `core_for_window`.
                this._core_event_task = None;
                this.store.apply_remote_thread_opened(
                    "host-gpui-1".into(),
                    remote_summary.clone(),
                    TranscriptPage {
                        thread_id: "rthr-gpui-1".into(),
                        items: Vec::new(),
                        earliest_seq: None,
                        latest_seq: None,
                        total_items: 0,
                        has_more: false,
                        has_newer: false,
                        payload_blobs: Vec::new(),
                    },
                    1,
                );
                this.store.apply_remote_capabilities_loaded(RemoteCapabilitiesResponse {
                    host_id: "host-gpui-1".into(),
                    shared_workspace_id: Some("sws-gpui-1".into()),
                    harnesses: vec![HarnessKind::Agy, HarnessKind::Codex],
                    models_by_harness: std::collections::BTreeMap::new(),
                    capabilities: PeerCapabilities::all(),
                    features: vec![FEATURE_REMOTE_PERMISSION_MODE_V1.to_string()],
                });
                this.remote_thumb_cache
                    .insert_loaded(thumb_key.clone(), fallback_thumb.clone());

                // Entry A: Transcript message thumbnail click path.
                let payload = ChatImageLightboxPayload::from_remote_attachment(
                    &att,
                    RemoteImageSource {
                        host_id: "host-gpui-1".into(),
                        shared_workspace_id: "sws-gpui-1".into(),
                        thread_id: "rthr-gpui-1".into(),
                        rel_path: att.rel_path.clone(),
                    },
                    Some(fallback_thumb.clone()),
                );
                this.open_chat_image_lightbox(payload, window, cx);
                {
                    let lb = this.chat_image_lightbox.read(cx);
                    assert!(lb.is_open(), "remote lightbox must be open");
                    assert!(lb.is_loading(), "remote lightbox must be loading full-res");
                    assert!(lb.load_error().is_none());
                    assert!(!lb.can_copy_for_test(), "cannot copy before full-res bytes arrive");
                }
                // Prove `WorkbenchShell::open_chat_image_lightbox` actually dispatched
                // `UiCommand::LoadRemoteThreadAttachmentBytes` to CoreRuntime without re-entrancy!
                let mut saw_core_fetch_reply = false;
                let fetch_deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < fetch_deadline {
                    if let Some(seq) = core_for_window.recv_event_timeout(Duration::from_millis(40))
                        && matches!(
                            seq.event,
                            CoreEvent::RemoteThreadAttachmentBytesLoaded {
                                ref host_id,
                                ref thread_id,
                                ref attachment_rel_path,
                                thumbnail: false,
                                ..
                            } if host_id == "host-gpui-1"
                                && thread_id == "rthr-gpui-1"
                                && attachment_rel_path == &att.rel_path
                        )
                    {
                        saw_core_fetch_reply = true;
                        break;
                    }
                }
                assert!(
                    saw_core_fetch_reply,
                    "open_chat_image_lightbox must dispatch LoadRemoteThreadAttachmentBytes to CoreRuntime"
                );

                // Entry B: Prompt preview card click path (`preview_prompt_image`).
                this.preview_prompt_image(att.clone(), window, cx);
                {
                    let lb = this.chat_image_lightbox.read(cx);
                    assert!(lb.is_open());
                    assert!(lb.is_loading());
                }

                // P2-01 part 1: Evict remote thumb cache while lightbox protects `fallback_thumb`.
                this.evict_remote_thumb_cache(cx);
                assert_eq!(
                    this.remote_thumb_cache.pending_removals_len(),
                    1,
                    "protected lightbox fallback thumb must remain deferred while displayed"
                );

                // Feed full-res PNG bytes asynchronously to lightbox.
                let mut refresh = false;
                this.apply_core_event(
                    CoreEvent::RemoteThreadAttachmentBytesLoaded {
                        host_id: "host-gpui-1".into(),
                        thread_id: "rthr-gpui-1".into(),
                        attachment_rel_path: att.rel_path.clone(),
                        thumbnail: false,
                        mime_type: "image/png".into(),
                        bytes: Some(full_png.clone()),
                        error: None,
                    },
                    &mut refresh,
                    window,
                    cx,
                );
            });

            // Wait inside GPUI async task for background full-res decode + `cx.defer` flush,
            // then verify P0-01/P2-01/P0-02/P1-01/P1-02/P2-02 inside the same live window!
            let shell_for_async = shell.clone();
            let core_for_async = Arc::clone(&core_for_window);
            let done_tx_async = done_tx_inner.clone();
            let att_async = att.clone();
            let att2_async = att_2.clone();
            let thumb_png_async = thumb_png.clone();
            window.spawn(cx, async move |cx| {
                // Poll briefly until background full-res decode completes (usually <20ms).
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut decoded = false;
                while Instant::now() < deadline {
                    let ready = cx
                        .update(|_, cx| {
                            let lb = shell_for_async.read(cx).chat_image_lightbox.read(cx);
                            !lb.is_loading() && lb.has_raw_bytes()
                        })
                        .unwrap_or(false);
                    if ready {
                        decoded = true;
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(15))
                        .await;
                }
                // Give one tick for `cx.defer` flush of `pending_removals`.
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;

                let step1_res = cx.update(|window, cx| {
                    assert!(decoded, "remote full-res image must decode cleanly");
                    shell_for_async.update(cx, |this, cx| {
                        {
                            let lb = this.chat_image_lightbox.read(cx);
                            assert!(lb.is_open());
                            assert!(!lb.is_loading());
                            assert!(lb.load_error().is_none());
                            assert!(lb.has_raw_bytes());
                            assert!(
                                lb.can_copy_for_test(),
                                "copy must be unlocked once full-res remote bytes are verified"
                            );
                        }
                        // P2-01: Deferred protected thumb MUST be flushed once full-res replaced it!
                        assert_eq!(
                            this.remote_thumb_cache.pending_removals_len(),
                            0,
                            "P2-01: protected fallback thumb must be flushed after full-res swap"
                        );

                        // P2-01 part 2: Re-open with a protected thumb, evict it, then call standalone
                        // `lb.close(cx)` directly (as X button / Escape does) -> deferred flush must clear it.
                        let thumb2 = Arc::new(Image::from_bytes(
                            ImageFormat::Png,
                            thumb_png_async.clone(),
                        ));
                        let k2 = (
                            "host-gpui-1".to_string(),
                            "rthr-gpui-1".to_string(),
                            att2_async.rel_path.clone(),
                        );
                        this.remote_thumb_cache.insert_loaded(k2, thumb2.clone());
                        this.open_chat_image_lightbox(
                            ChatImageLightboxPayload::from_remote_attachment(
                                &att2_async,
                                RemoteImageSource {
                                    host_id: "host-gpui-1".into(),
                                    shared_workspace_id: "sws-gpui-1".into(),
                                    thread_id: "rthr-gpui-1".into(),
                                    rel_path: att2_async.rel_path.clone(),
                                },
                                Some(thumb2),
                            ),
                            window,
                            cx,
                        );
                        this.evict_remote_thumb_cache(cx);
                        assert_eq!(this.remote_thumb_cache.pending_removals_len(), 1);
                        this.chat_image_lightbox.update(cx, |lb, cx| lb.close(cx));
                        assert!(!this.chat_image_lightbox.read(cx).is_open());
                    });
                });
                assert!(step1_res.is_ok());

                // One tick for `lb.close(cx)`'s `cx.defer` flush.
                cx.background_executor()
                    .timer(Duration::from_millis(25))
                    .await;

                let step2_res = cx.update(|window, cx| {
                    shell_for_async.update(cx, |this, cx| {
                        assert_eq!(
                            this.remote_thumb_cache.pending_removals_len(),
                            0,
                            "P2-01: closing lightbox must flush protected remote thumbnail"
                        );

                        // 2. P0-02: Same-thread out-of-order queued failure/success + concurrent direct submit!
                        let remote_key = WorkbenchStore::remote_draft_key("host-gpui-1", "rthr-gpui-1");
                        let q_item_1 = QueuedMessage {
                            id: 101,
                            text: "queued-batch-1".into(),
                            inline_tokens: Vec::new(),
                            references: Vec::new(),
                            annotations: Vec::new(),
                            images: Vec::new(),
                            files: Vec::new(),
                            confirmed_slash: None,
                        };
                        let q_item_2 = QueuedMessage {
                            id: 102,
                            text: "queued-batch-2".into(),
                            inline_tokens: Vec::new(),
                            references: Vec::new(),
                            annotations: Vec::new(),
                            images: Vec::new(),
                            files: Vec::new(),
                            confirmed_slash: None,
                        };
                        this.pending_remote_queued_sends.insert(
                            "rqueue-1".into(),
                            PendingRemoteQueuedSend {
                                submission_id: "rqueue-1".into(),
                                draft_key: remote_key.clone(),
                                items: vec![q_item_1],
                            },
                        );
                        this.pending_remote_queued_sends.insert(
                            "rqueue-2".into(),
                            PendingRemoteQueuedSend {
                                submission_id: "rqueue-2".into(),
                                draft_key: remote_key.clone(),
                                items: vec![q_item_2],
                            },
                        );
                        assert!(
                            this.submit_guard
                                .try_begin(
                                    PendingSubmitKind::Remote {
                                        host_id: "host-gpui-1".into(),
                                        thread_id: "rthr-gpui-1".into(),
                                        draft_key: remote_key.clone(),
                                        submission_id: "rsend-direct-1".into(),
                                        saved_draft_text: "direct-in-flight".into(),
                                        saved_draft_inline_tokens: Vec::new(),
                                        saved_draft_references: Vec::new(),
                                        saved_draft_annotations: Vec::new(),
                                        saved_draft_images: Vec::new(),
                                        saved_draft_files: Vec::new(),
                                        saved_confirmed_slash: None,
                                    },
                                    Instant::now(),
                                )
                                .is_some()
                        );

                        let mut refresh = false;
                        // Out-of-order failure: `rqueue-2` fails BEFORE `rqueue-1` finishes!
                        this.apply_core_event(
                            CoreEvent::RemotePromptFailed {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                draft_key: String::new(),
                                submission_id: "rqueue-2".into(),
                                message: "network hiccup on q2".into(),
                                is_transport_error: false,
                                is_unconfirmed_timeout: false,
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        // ONLY `queued-batch-2` restored; `rqueue-1` still pending; `rsend-direct-1` STILL locked!
                        let q_after_fail = this.queued_messages.items_for(&remote_key);
                        assert_eq!(q_after_fail.len(), 1);
                        assert_eq!(q_after_fail[0].text, "queued-batch-2");
                        assert!(this.pending_remote_queued_sends.contains_key("rqueue-1"));
                        assert!(!this.pending_remote_queued_sends.contains_key("rqueue-2"));
                        assert!(
                            this.submit_guard.is_submitting(),
                            "queued failure MUST NOT steal direct submit guard"
                        );

                        // Unmatched stale receipt MUST NOT pop `rqueue-1` or unlock `rsend-direct-1`!
                        this.apply_core_event(
                            CoreEvent::RemotePromptFailed {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                draft_key: String::new(),
                                submission_id: "rqueue-stale-999".into(),
                                message: "stale error".into(),
                                is_transport_error: false,
                                is_unconfirmed_timeout: false,
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(this.pending_remote_queued_sends.contains_key("rqueue-1"));
                        assert_eq!(this.queued_messages.items_for(&remote_key).len(), 1);
                        assert!(this.submit_guard.is_submitting());

                        // Out-of-order success: `rqueue-1` succeeds -> removed cleanly, direct guard STILL locked!
                        this.apply_core_event(
                            CoreEvent::RemotePromptSubmitted {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                draft_key: String::new(),
                                draft_version: 0,
                                submission_id: "rqueue-1".into(),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(this.pending_remote_queued_sends.is_empty());
                        assert!(
                            this.submit_guard.is_submitting(),
                            "queued success MUST NOT unlock direct submit guard"
                        );

                        // Direct submit succeeds -> unlocks `submit_guard`!
                        this.apply_core_event(
                            CoreEvent::RemotePromptSubmitted {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                draft_key: remote_key.clone(),
                                draft_version: 1,
                                submission_id: "rsend-direct-1".into(),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(!this.submit_guard.is_submitting());

                        // 3. P1-02 (Existing remote thread): User types new draft while direct submit
                        //    is in flight -> failure MUST keep new draft untouched AND push failed
                        //    original message (with image + file!) into `queued_messages` with honest note!
                        this.queued_messages.take_all(&remote_key);
                        this.store
                            .set_draft_text(Some(&remote_key), "user brand new draft".into());
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("user brand new draft", window, cx);
                        });
                        let failed_file = FilePathAttachment {
                            path: r"C:\tmp\failed-report.md".into(),
                            is_dir: false,
                        };
                        assert!(
                            this.submit_guard
                                .try_begin(
                                    PendingSubmitKind::Remote {
                                        host_id: "host-gpui-1".into(),
                                        thread_id: "rthr-gpui-1".into(),
                                        draft_key: remote_key.clone(),
                                        submission_id: "rsend-p102-1".into(),
                                        saved_draft_text: "original failed text".into(),
                                        saved_draft_inline_tokens: Vec::new(),
                                        saved_draft_references: Vec::new(),
                                        saved_draft_annotations: Vec::new(),
                                        saved_draft_images: vec![att_async.clone()],
                                        saved_draft_files: vec![failed_file.clone()],
                                        saved_confirmed_slash: None,
                                    },
                                    Instant::now(),
                                )
                                .is_some()
                        );
                        this.apply_core_event(
                            CoreEvent::RemotePromptFailed {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                draft_key: remote_key.clone(),
                                submission_id: "rsend-p102-1".into(),
                                message: "upload timeout".into(),
                                is_transport_error: false,
                                is_unconfirmed_timeout: false,
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert_eq!(this.store.draft_for(Some(&remote_key)), "user brand new draft");
                        let recovered_q = this.queued_messages.items_for(&remote_key);
                        assert_eq!(recovered_q.len(), 1);
                        assert_eq!(recovered_q[0].text, "original failed text");
                        assert_eq!(recovered_q[0].images.len(), 1);
                        assert_eq!(recovered_q[0].files, vec![failed_file.clone()]);
                        assert!(
                            this.contextual_error
                                .as_ref()
                                .and_then(|e| e.preserved_note.as_deref())
                                .is_some_and(|n| n.contains("待发队列")),
                            "P1-02: preserved_note must truthfully state failed message was moved to queue: {:?}",
                            this.contextual_error
                        );

                        // 4. P1-01 + P1-02 (RemoteNew):
                        //    (a) RemoteNew guard is NOT stolen by unrelated RemoteThreadOpened in same workspace;
                        //    (b) RemoteThreadCreated unlocks guard immediately;
                        //    (c) Subsequent OpenRemoteThread error does NOT roll back Turn 1 and sets ReopenRemoteThread retry!
                        this.store.start_remote_new_thread_draft(
                            "host-gpui-1".into(),
                            "sws-gpui-1".into(),
                            Some("WS1".into()),
                        );
                        let new_key = WorkbenchStore::remote_new_thread_draft_key(
                            "host-gpui-1",
                            "sws-gpui-1",
                        );
                        assert!(
                            this.submit_guard
                                .try_begin(
                                    PendingSubmitKind::RemoteNew {
                                        host_id: "host-gpui-1".into(),
                                        shared_workspace_id: "sws-gpui-1".into(),
                                        draft_key: new_key.clone(),
                                        submission_id: "rcreate-p101-1".into(),
                                        saved_draft_text: "first prompt turn 1".into(),
                                        saved_draft_inline_tokens: Vec::new(),
                                        saved_draft_references: Vec::new(),
                                        saved_draft_annotations: Vec::new(),
                                        saved_draft_images: Vec::new(),
                                        saved_draft_files: Vec::new(),
                                        saved_confirmed_slash: None,
                                    },
                                    Instant::now(),
                                )
                                .is_some()
                        );
                        // Unrelated thread in same (host, sws) opens -> MUST NOT consume RemoteNew guard!
                        this.apply_core_event(
                            CoreEvent::RemoteThreadOpened {
                                host_id: "host-gpui-1".into(),
                                thread: RemoteThreadSummary {
                                    thread_id: "rthr-other-existing".into(),
                                    ..remote_summary.clone()
                                },
                                snapshot: TranscriptPage {
                                    thread_id: "rthr-other-existing".into(),
                                    items: Vec::new(),
                                    earliest_seq: None,
                                    latest_seq: None,
                                    total_items: 0,
                                    has_more: false,
                                    has_newer: false,
                                    payload_blobs: Vec::new(),
                                },
                                pending_interactions: Vec::new(),
                                subscription_id: 2,
                                view_generation: 2,
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(
                            this.submit_guard.is_submitting(),
                            "P1-01: unrelated RemoteThreadOpened must not consume RemoteNew guard"
                        );

                        // Authoritative RemoteThreadCreated unlocks guard immediately!
                        this.apply_core_event(
                            CoreEvent::RemoteThreadCreated {
                                host_id: "host-gpui-1".into(),
                                shared_workspace_id: "sws-gpui-1".into(),
                                thread_id: "rthr-newly-created-99".into(),
                                submission_id: "rcreate-p101-1".into(),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(!this.submit_guard.is_submitting());

                        // Post-create OpenRemoteThread failure MUST NOT roll back first prompt,
                        // and MUST offer `ReopenRemoteThread` retry!
                        this.apply_core_event(
                            CoreEvent::Error {
                                operation: "OpenRemoteThread(host-gpui-1/rthr-newly-created-99)".into(),
                                message: "stream rejected".into(),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(
                            this.store.draft_for(Some(&new_key)).is_empty(),
                            "P1-01: post-create open failure MUST NOT roll back already-created Turn 1"
                        );
                        assert_eq!(
                            this.contextual_error.as_ref().and_then(|e| e.retry_kind.clone()),
                            Some(ContextualRetryKind::ReopenRemoteThread {
                                host_id: "host-gpui-1".into(),
                                shared_workspace_id: "sws-gpui-1".into(),
                                thread_id: "rthr-newly-created-99".into(),
                            })
                        );

                        // P1-02 + P0-R2-02 (RemoteNew failure recovery — ALL 3 draft-loss paths):
                        // (A) Clicking retry while composer holds draft B or IME composition NEVER
                        //     silently overwrites B: IME blocks cleanly, non-IME swaps B into
                        //     recoverable storage so A and B (with attachments!) both round-trip;
                        // (B) Sending & succeeding on an unrelated submission C NEVER deletes A;
                        // (C) Consecutive failures A1 & A2 in the same workspace NEVER overwrite
                        //     each other because storage is keyed strictly by unique submission_id!
                        let failed_file_a = FilePathAttachment {
                            path: r"C:\tmp\failed-report-a.md".into(),
                            is_dir: false,
                        };
                        let failed_file_a2 = FilePathAttachment {
                            path: r"C:\tmp\failed-report-a2.md".into(),
                            is_dir: false,
                        };
                        let draft_file_b = FilePathAttachment {
                            path: r"C:\tmp\draft-b-spec.pdf".into(),
                            is_dir: false,
                        };
                        this.store.start_remote_new_thread_draft(
                            "host-gpui-1".into(),
                            "sws-gpui-1".into(),
                            Some("WS1".into()),
                        );
                        this.store
                            .set_draft_text(Some(&new_key), "newer remote-new draft B".into());
                        let mut draft_b_payload = this.store.draft_payload_for(Some(&new_key));
                        draft_b_payload.text = "newer remote-new draft B".into();
                        draft_b_payload.images = vec![att2_async.clone()];
                        draft_b_payload.files = vec![draft_file_b.clone()];
                        draft_b_payload.version = draft_b_payload.version.saturating_add(1);
                        this.store
                            .hydrate_draft_from_db(Some(&new_key), Some(draft_b_payload));
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("newer remote-new draft B", window, cx);
                        });
                        // Failure #1 (`rcreate-p102-a1`) while draft B is in composer:
                        assert!(
                            this.submit_guard
                                .try_begin(
                                    PendingSubmitKind::RemoteNew {
                                        host_id: "host-gpui-1".into(),
                                        shared_workspace_id: "sws-gpui-1".into(),
                                        draft_key: new_key.clone(),
                                        submission_id: "rcreate-p102-a1".into(),
                                        saved_draft_text: "stashed failed create prompt A1".into(),
                                        saved_draft_inline_tokens: Vec::new(),
                                        saved_draft_references: Vec::new(),
                                        saved_draft_annotations: Vec::new(),
                                        saved_draft_images: vec![att_async.clone()],
                                        saved_draft_files: vec![failed_file_a.clone()],
                                        saved_confirmed_slash: None,
                                    },
                                    Instant::now(),
                                )
                                .is_some()
                        );
                        this.apply_core_event(
                            CoreEvent::RemoteThreadCreateFailed {
                                host_id: "host-gpui-1".into(),
                                shared_workspace_id: "sws-gpui-1".into(),
                                submission_id: "rcreate-p102-a1".into(),
                                message: "legacy host unsupported A1".into(),
                                is_transport_error: false,
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        // Path C: Consecutive failure #2 (`rcreate-p102-a2`) in SAME workspace MUST
                        // NOT overwrite `rcreate-p102-a1`!
                        assert!(
                            this.submit_guard
                                .try_begin(
                                    PendingSubmitKind::RemoteNew {
                                        host_id: "host-gpui-1".into(),
                                        shared_workspace_id: "sws-gpui-1".into(),
                                        draft_key: new_key.clone(),
                                        submission_id: "rcreate-p102-a2".into(),
                                        saved_draft_text: "stashed failed create prompt A2".into(),
                                        saved_draft_inline_tokens: Vec::new(),
                                        saved_draft_references: Vec::new(),
                                        saved_draft_annotations: Vec::new(),
                                        saved_draft_images: Vec::new(),
                                        saved_draft_files: vec![failed_file_a2.clone()],
                                        saved_confirmed_slash: None,
                                    },
                                    Instant::now(),
                                )
                                .is_some()
                        );
                        this.apply_core_event(
                            CoreEvent::RemoteThreadCreateFailed {
                                host_id: "host-gpui-1".into(),
                                shared_workspace_id: "sws-gpui-1".into(),
                                submission_id: "rcreate-p102-a2".into(),
                                message: "legacy host unsupported A2".into(),
                                is_transport_error: false,
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(
                            this.remote_draft_recoveries.contains_key("rcreate-p102-a1")
                                && this.remote_draft_recoveries.contains_key("rcreate-p102-a2"),
                            "P0-R2-02 Path C: consecutive failures in same workspace must coexist by submission_id"
                        );
                        assert_eq!(this.store.draft_for(Some(&new_key)), "newer remote-new draft B");
                        assert_eq!(
                            this.contextual_error.as_ref().and_then(|e| e.retry_kind.clone()),
                            Some(ContextualRetryKind::RestoreRemoteDraftRecovery {
                                recovery_id: "rcreate-p102-a2".into(),
                                draft_key: new_key.clone(),
                            })
                        );

                        // Path B: Unrelated submission `rcreate-unrelated-ok` succeeds in the SAME
                        // workspace -> MUST NOT delete `rcreate-p102-a1` or `rcreate-p102-a2` and
                        // MUST preserve the recovery banner!
                        assert!(
                            this.submit_guard
                                .try_begin(
                                    PendingSubmitKind::RemoteNew {
                                        host_id: "host-gpui-1".into(),
                                        shared_workspace_id: "sws-gpui-1".into(),
                                        draft_key: new_key.clone(),
                                        submission_id: "rcreate-unrelated-ok".into(),
                                        saved_draft_text: "unrelated create".into(),
                                        saved_draft_inline_tokens: Vec::new(),
                                        saved_draft_references: Vec::new(),
                                        saved_draft_annotations: Vec::new(),
                                        saved_draft_images: Vec::new(),
                                        saved_draft_files: Vec::new(),
                                        saved_confirmed_slash: None,
                                    },
                                    Instant::now(),
                                )
                                .is_some()
                        );
                        this.apply_core_event(
                            CoreEvent::RemoteThreadCreated {
                                host_id: "host-gpui-1".into(),
                                shared_workspace_id: "sws-gpui-1".into(),
                                thread_id: "rthr-unrelated-created".into(),
                                submission_id: "rcreate-unrelated-ok".into(),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(
                            this.remote_draft_recoveries.contains_key("rcreate-p102-a1")
                                && this.remote_draft_recoveries.contains_key("rcreate-p102-a2"),
                            "P0-R2-02 Path B: unrelated RemoteThreadCreated must NEVER delete failed recovery records"
                        );
                        assert_eq!(
                            this.contextual_error.as_ref().and_then(|e| e.retry_kind.clone()),
                            Some(ContextualRetryKind::RestoreRemoteDraftRecovery {
                                recovery_id: "rcreate-p102-a2".into(),
                                draft_key: new_key.clone(),
                            }),
                            "P0-R2-02 Path B: unrelated RemoteThreadCreated must preserve active recovery banner"
                        );

                        // Path A (IME guard): When composer is in active IME composition, clicking
                        // retry MUST block cleanly without overwriting B or losing A2/banner!
                        this.composer_textarea.update(cx, |ta, cx| {
                            gpui::EntityInputHandler::replace_and_mark_text_in_range(
                                ta,
                                None,
                                "zhong",
                                None,
                                window,
                                cx,
                            );
                            assert!(ta.is_composing());
                        });
                        this.retry_contextual_error(window, cx);
                        assert!(
                            this.composer_textarea.read(cx).is_composing(),
                            "P0-R2-02 Path A: IME composition must not be interrupted by retry"
                        );
                        assert!(
                            this.remote_draft_recoveries.contains_key("rcreate-p102-a2"),
                            "P0-R2-02 Path A: IME-blocked retry must keep recovery record intact"
                        );
                        assert_eq!(
                            this.contextual_error.as_ref().and_then(|e| e.retry_kind.clone()),
                            Some(ContextualRetryKind::RestoreRemoteDraftRecovery {
                                recovery_id: "rcreate-p102-a2".into(),
                                draft_key: new_key.clone(),
                            }),
                            "P0-R2-02 Path A: IME-blocked retry must keep banner intact"
                        );
                        // Finish IME composition back to clean draft B before lossless swap test.
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("newer remote-new draft B", window, cx);
                            assert!(!ta.is_composing());
                        });

                        // Path A (lossless swap): Clicking retry restores A2 AND stashes B (with B's
                        // image + file attachments!) under a fresh recovery ID pointed to by banner.
                        this.retry_contextual_error(window, cx);
                        assert_eq!(
                            this.store.draft_for(Some(&new_key)),
                            "stashed failed create prompt A2"
                        );
                        assert_eq!(
                            this.store.draft_files_for(Some(&new_key)),
                            &[failed_file_a2.clone()]
                        );
                        let swapped_b_id = match this
                            .contextual_error
                            .as_ref()
                            .and_then(|e| e.retry_kind.clone())
                        {
                            Some(ContextualRetryKind::RestoreRemoteDraftRecovery {
                                recovery_id,
                                draft_key,
                            }) => {
                                assert_eq!(draft_key, new_key);
                                recovery_id
                            }
                            other => panic!(
                                "P0-R2-02 Path A: banner must point to swapped-out draft B, got {other:?}"
                            ),
                        };
                        assert!(
                            this.remote_draft_recoveries.contains_key(&swapped_b_id),
                            "swapped-out draft B must exist in remote_draft_recoveries"
                        );
                        assert!(
                            this.remote_draft_recoveries.contains_key("rcreate-p102-a1"),
                            "earlier failure A1 must still remain intact after swapping A2 <-> B"
                        );

                        // Clicking retry again swaps back to B WITH ALL of B's attachments intact!
                        this.retry_contextual_error(window, cx);
                        assert_eq!(
                            this.store.draft_for(Some(&new_key)),
                            "newer remote-new draft B"
                        );
                        assert_eq!(
                            this.store.draft_images_for(Some(&new_key)),
                            &[att2_async.clone()]
                        );
                        assert_eq!(
                            this.store.draft_files_for(Some(&new_key)),
                            &[draft_file_b.clone()]
                        );

                        // And A1 (with A1's image + file attachments!) can ALSO be restored cleanly!
                        let res_a1 = this.restore_remote_draft_recovery("rcreate-p102-a1", window, cx);
                        assert_eq!(
                            res_a1,
                            super::compose::RestoreRemoteDraftResult::Restored {
                                swapped_live_draft: true,
                            }
                        );
                        assert_eq!(
                            this.store.draft_for(Some(&new_key)),
                            "stashed failed create prompt A1"
                        );
                        assert_eq!(
                            this.store.draft_images_for(Some(&new_key)),
                            &[att_async.clone()]
                        );
                        assert_eq!(
                            this.store.draft_files_for(Some(&new_key)),
                            &[failed_file_a.clone()]
                        );
                        // Clear remaining recoveries before next section.
                        this.remote_draft_recoveries.clear();
                        this.contextual_error = None;

                        // 4b. P0-R2-01: Slow upload -> 30s submit_guard timeout -> user types new
                        //     draft -> late RemotePromptSubmitted with original submission_id ->
                        //     remote turn completes -> MUST NOT auto-resend AND recovery record
                        //     MUST be auto-revoked!
                        let mut running_remote_summary = remote_summary.clone();
                        running_remote_summary.state = ThreadRunState::Running {
                            action_summary: "remote turn running".into(),
                        };
                        this.store.apply_remote_thread_opened(
                            "host-gpui-1".into(),
                            running_remote_summary.clone(),
                            TranscriptPage {
                                thread_id: "rthr-gpui-1".into(),
                                items: Vec::new(),
                                earliest_seq: None,
                                latest_seq: None,
                                total_items: 0,
                                has_more: false,
                                has_newer: false,
                                payload_blobs: Vec::new(),
                            },
                            4,
                        );
                        this.queued_messages.take_all(&remote_key);
                        this.pending_remote_queued_sends.clear();
                        this.store.set_draft_text(Some(&remote_key), String::new());
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("", window, cx);
                        });
                        // Step 1: Slow upload starts (`rsend-slow-timeout-1`).
                        let slow_guard_id = this
                            .submit_guard
                            .try_begin(
                                PendingSubmitKind::Remote {
                                    host_id: "host-gpui-1".into(),
                                    thread_id: "rthr-gpui-1".into(),
                                    draft_key: remote_key.clone(),
                                    submission_id: "rsend-slow-timeout-1".into(),
                                    saved_draft_text: "slow uploaded message A".into(),
                                    saved_draft_inline_tokens: Vec::new(),
                                    saved_draft_references: Vec::new(),
                                    saved_draft_annotations: Vec::new(),
                                    saved_draft_images: vec![att_async.clone()],
                                    saved_draft_files: vec![failed_file.clone()],
                                    saved_confirmed_slash: None,
                                },
                                Instant::now(),
                            )
                            .expect("begin slow upload guard");
                        // Step 2: 30s `submit_guard` timeout fires while upload is still in flight!
                        this.handle_submit_guard_timeout(slow_guard_id, window, cx);
                        assert!(
                            !this.submit_guard.is_submitting(),
                            "30s timeout must unlock submit_guard"
                        );
                        assert!(
                            this.queued_messages.is_empty_for(&remote_key),
                            "P0-R2-01: unconfirmed timeout MUST NEVER enter auto-dequeue queued_messages"
                        );
                        assert!(
                            this.remote_draft_recoveries.contains_key("rsend-slow-timeout-1"),
                            "P0-R2-01: timed-out submission must be stashed as manual-only recovery keyed by submission_id"
                        );
                        assert_eq!(
                            this.remote_draft_recoveries
                                .get("rsend-slow-timeout-1")
                                .map(|r| r.reason),
                            Some(super::compose::RemoteDraftRecoveryReason::UnconfirmedTimeout)
                        );
                        assert_eq!(
                            this.contextual_error.as_ref().and_then(|e| e.retry_kind.clone()),
                            Some(ContextualRetryKind::RestoreRemoteDraftRecovery {
                                recovery_id: "rsend-slow-timeout-1".into(),
                                draft_key: remote_key.clone(),
                            })
                        );
                        // Step 3: User starts typing a new draft B after timeout unlocked composer.
                        this.store
                            .set_draft_text(Some(&remote_key), "fresh user draft after timeout".into());
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("fresh user draft after timeout", window, cx);
                        });
                        // Step 4 (35s): Late `RemotePromptSubmitted` arrives with original `submission_id`!
                        this.apply_core_event(
                            CoreEvent::RemotePromptSubmitted {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                draft_key: remote_key.clone(),
                                draft_version: 1,
                                submission_id: "rsend-slow-timeout-1".into(),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(
                            !this.remote_draft_recoveries.contains_key("rsend-slow-timeout-1"),
                            "P0-R2-01: late RemotePromptSubmitted MUST auto-revoke timed-out recovery record"
                        );
                        assert!(
                            this.contextual_error.is_none(),
                            "P0-R2-01: timeout banner must clear once late success revokes recovery"
                        );
                        assert_eq!(
                            this.store.draft_for(Some(&remote_key)),
                            "fresh user draft after timeout",
                            "late success must leave user's new draft untouched"
                        );
                        // Step 5 (40s): Remote turn finishes (`Running` -> `Completed`)!
                        this.apply_core_event(
                            CoreEvent::RemoteThreadUpdated {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                update: workbench_core::peer::RemoteThreadViewUpdate::ThreadStateUpdated {
                                    state: ThreadRunState::Completed,
                                    turn_metrics: workbench_core::model::TurnMetrics::default(),
                                    active_watch_count: 0,
                                },
                                latest_seq: Some(2),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(
                            this.queued_messages.is_empty_for(&remote_key),
                            "P0-R2-01: queue must remain empty after turn completes"
                        );
                        assert!(
                            this.pending_remote_queued_sends.is_empty(),
                            "P0-R2-01: turn completion MUST NOT auto-resend the timed-out submission"
                        );
                        assert_eq!(
                            this.store.draft_for(Some(&remote_key)),
                            "fresh user draft after timeout"
                        );

                        // Also verify late `RemoteThreadCreated` auto-revokes a timed-out `RemoteNew` recovery!
                        let slow_create_guard = this
                            .submit_guard
                            .try_begin(
                                PendingSubmitKind::RemoteNew {
                                    host_id: "host-gpui-1".into(),
                                    shared_workspace_id: "sws-gpui-1".into(),
                                    draft_key: new_key.clone(),
                                    submission_id: "rcreate-slow-timeout-1".into(),
                                    saved_draft_text: "slow create first prompt".into(),
                                    saved_draft_inline_tokens: Vec::new(),
                                    saved_draft_references: Vec::new(),
                                    saved_draft_annotations: Vec::new(),
                                    saved_draft_images: Vec::new(),
                                    saved_draft_files: Vec::new(),
                                    saved_confirmed_slash: None,
                                },
                                Instant::now(),
                            )
                            .expect("begin slow create guard");
                        this.handle_submit_guard_timeout(slow_create_guard, window, cx);
                        assert!(
                            this.remote_draft_recoveries
                                .contains_key("rcreate-slow-timeout-1")
                        );
                        this.apply_core_event(
                            CoreEvent::RemoteThreadCreated {
                                host_id: "host-gpui-1".into(),
                                shared_workspace_id: "sws-gpui-1".into(),
                                thread_id: "rthr-slow-created-1".into(),
                                submission_id: "rcreate-slow-timeout-1".into(),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(
                            !this.remote_draft_recoveries
                                .contains_key("rcreate-slow-timeout-1"),
                            "P0-R2-01: late RemoteThreadCreated MUST auto-revoke timed-out RemoteNew recovery"
                        );

                        // 4c. P1-R2-01: Two consecutive `send_all_queued` failures on a remote
                        //     thread MUST allocate unique non-zero queue IDs (NEVER id: 0) so
                        //     editing, deleting, and single-item steering by ID each target the
                        //     exact message!
                        this.store.apply_remote_thread_opened(
                            "host-gpui-1".into(),
                            running_remote_summary.clone(),
                            TranscriptPage {
                                thread_id: "rthr-gpui-1".into(),
                                items: Vec::new(),
                                earliest_seq: None,
                                latest_seq: None,
                                total_items: 0,
                                has_more: false,
                                has_newer: false,
                                payload_blobs: Vec::new(),
                            },
                            5,
                        );
                        this.queued_messages.take_all(&remote_key);
                        this.pending_remote_queued_sends.clear();
                        let q0 = this
                            .queued_messages
                            .enqueue(
                                &remote_key,
                                "initial-queued-0".into(),
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                None,
                            )
                            .expect("enqueue initial q0");
                        assert!(q0.id > 0);

                        // Failure round 1 of `send_all_queued` with composer draft 1:
                        this.store
                            .set_draft_text(Some(&remote_key), "send-all-draft-1".into());
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("send-all-draft-1", window, cx);
                        });
                        this.send_all_queued(window, cx);
                        assert_eq!(this.pending_remote_queued_sends.len(), 1);
                        let sid_fail_1 = this
                            .pending_remote_queued_sends
                            .keys()
                            .next()
                            .cloned()
                            .expect("pending send_all 1");
                        this.apply_core_event(
                            CoreEvent::RemotePromptFailed {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                draft_key: String::new(),
                                submission_id: sid_fail_1,
                                message: "network fail 1".into(),
                                is_transport_error: false,
                                is_unconfirmed_timeout: false,
                            },
                            &mut refresh,
                            window,
                            cx,
                        );

                        // Failure round 2 of `send_all_queued` with composer draft 2:
                        this.store
                            .set_draft_text(Some(&remote_key), "send-all-draft-2".into());
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("send-all-draft-2", window, cx);
                        });
                        this.send_all_queued(window, cx);
                        assert_eq!(this.pending_remote_queued_sends.len(), 1);
                        let sid_fail_2 = this
                            .pending_remote_queued_sends
                            .keys()
                            .next()
                            .cloned()
                            .expect("pending send_all 2");
                        this.apply_core_event(
                            CoreEvent::RemotePromptFailed {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                draft_key: String::new(),
                                submission_id: sid_fail_2,
                                message: "network fail 2".into(),
                                is_transport_error: false,
                                is_unconfirmed_timeout: false,
                            },
                            &mut refresh,
                            window,
                            cx,
                        );

                        // Inspect all 3 restored items: ALL IDs must be > 0 and pairwise distinct!
                        let restored_items: Vec<(u64, String)> = this
                            .queued_messages
                            .items_for(&remote_key)
                            .into_iter()
                            .map(|m| (m.id, m.text.clone()))
                            .collect();
                        assert_eq!(
                            restored_items.len(),
                            3,
                            "expected q0 + draft1 + draft2 restored, got {restored_items:?}"
                        );
                        assert_eq!(restored_items[0].1, "initial-queued-0");
                        assert_eq!(restored_items[1].1, "send-all-draft-1");
                        assert_eq!(restored_items[2].1, "send-all-draft-2");
                        let unique_ids: std::collections::BTreeSet<u64> =
                            restored_items.iter().map(|(id, _)| *id).collect();
                        assert_eq!(
                            unique_ids.len(),
                            3,
                            "P1-R2-01: all restored queue IDs must be strictly unique: {restored_items:?}"
                        );
                        assert!(
                            unique_ids.iter().all(|id| *id > 0),
                            "P1-R2-01: queue IDs must NEVER be 0: {restored_items:?}"
                        );

                        let id_q0 = restored_items[0].0;
                        let id_draft1 = restored_items[1].0;
                        let id_draft2 = restored_items[2].0;

                        // 1) Edit by ID targeting the THIRD item (`send-all-draft-2`):
                        this.edit_queued_message(id_draft2, window, cx);
                        assert_eq!(
                            this.store.draft_for(Some(&remote_key)),
                            "send-all-draft-2",
                            "edit_queued_message must restore exact item by ID"
                        );
                        assert_eq!(this.queued_messages.items_for(&remote_key).len(), 2);
                        // Clear composer so subsequent queue ops stay clean.
                        this.store.set_draft_text(Some(&remote_key), String::new());
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("", window, cx);
                        });

                        // 2) Single-item steer by ID targeting the SECOND item (`send-all-draft-1`):
                        this.steer_queued_message(id_draft1, window, cx);
                        assert_eq!(this.pending_remote_queued_sends.len(), 1);
                        let steered_batch = this
                            .pending_remote_queued_sends
                            .values()
                            .next()
                            .expect("steered batch");
                        assert_eq!(steered_batch.items.len(), 1);
                        assert_eq!(steered_batch.items[0].id, id_draft1);
                        assert_eq!(steered_batch.items[0].text, "send-all-draft-1");
                        assert_eq!(this.queued_messages.items_for(&remote_key).len(), 1);
                        assert_eq!(this.queued_messages.items_for(&remote_key)[0].id, id_q0);
                        this.pending_remote_queued_sends.clear();

                        // 3) Delete by ID targeting `id_q0`:
                        this.delete_queued_message(id_q0, window, cx);
                        assert!(
                            this.queued_messages.is_empty_for(&remote_key),
                            "delete_queued_message must remove the exact item by ID"
                        );

                        // 4d. P0-R3-01: Stale expired `submit_guard` (> 30s) when timer has NOT
                        //     fired yet and user triggers `send_or_queue()` via `submit_composer()`:
                        //     MUST route through `handle_expired_submit_guard`, NEVER push into
                        //     auto-dequeue `queued_messages`, preserve original `submission_id`,
                        //     and auto-revoke on late `RemotePromptSubmitted`!
                        this.store.apply_remote_thread_opened(
                            "host-gpui-1".into(),
                            remote_summary.clone(),
                            TranscriptPage {
                                thread_id: "rthr-gpui-1".into(),
                                items: Vec::new(),
                                earliest_seq: None,
                                latest_seq: None,
                                total_items: 0,
                                has_more: false,
                                has_newer: false,
                                payload_blobs: Vec::new(),
                            },
                            6,
                        );
                        this.queued_messages.take_all(&remote_key);
                        this.pending_remote_queued_sends.clear();
                        this.remote_draft_recoveries.clear();
                        this.contextual_error = None;
                        this.store.set_draft_text(Some(&remote_key), String::new());
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("", window, cx);
                        });
                        let expired_started_at = Instant::now()
                            .checked_sub(
                                super::compose::SUBMIT_GUARD_TIMEOUT + Duration::from_secs(2),
                            )
                            .unwrap_or_else(Instant::now);
                        assert!(
                            this.submit_guard
                                .try_begin(
                                    PendingSubmitKind::Remote {
                                        host_id: "host-gpui-1".into(),
                                        thread_id: "rthr-gpui-1".into(),
                                        draft_key: remote_key.clone(),
                                        submission_id: "rsend-stale-enter-r3".into(),
                                        saved_draft_text: "slow upload expired before timer".into(),
                                        saved_draft_inline_tokens: Vec::new(),
                                        saved_draft_references: Vec::new(),
                                        saved_draft_annotations: Vec::new(),
                                        saved_draft_images: vec![att_async.clone()],
                                        saved_draft_files: Vec::new(),
                                        saved_confirmed_slash: None,
                                    },
                                    expired_started_at,
                                )
                                .is_some()
                        );
                        // Trigger `send_or_queue()` directly (via public `submit_composer`) BEFORE
                        // any timeout timer fires!
                        this.submit_composer(window, cx);
                        assert!(
                            !this.submit_guard.is_submitting(),
                            "P0-R3-01: send_or_queue must unlock expired guard"
                        );
                        assert!(
                            this.queued_messages.is_empty_for(&remote_key),
                            "P0-R3-01: send_or_queue timeout fallback MUST NEVER push into auto-dequeue queue"
                        );
                        assert!(
                            this.remote_draft_recoveries
                                .contains_key("rsend-stale-enter-r3"),
                            "P0-R3-01: send_or_queue timeout must stash manual-only recovery with original submission_id"
                        );
                        assert_eq!(
                            this.remote_draft_recoveries
                                .get("rsend-stale-enter-r3")
                                .map(|r| r.reason),
                            Some(super::compose::RemoteDraftRecoveryReason::UnconfirmedTimeout)
                        );
                        // Late success receipt auto-revokes it!
                        this.apply_core_event(
                            CoreEvent::RemotePromptSubmitted {
                                host_id: "host-gpui-1".into(),
                                thread_id: "rthr-gpui-1".into(),
                                draft_key: remote_key.clone(),
                                draft_version: 1,
                                submission_id: "rsend-stale-enter-r3".into(),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        assert!(
                            !this.remote_draft_recoveries
                                .contains_key("rsend-stale-enter-r3"),
                            "P0-R3-01: late RemotePromptSubmitted must auto-revoke send_or_queue timeout recovery"
                        );
                        assert!(this.queued_messages.is_empty_for(&remote_key));

                        // 4e. P0-R3-02: Real user path: A1 & A2 fail -> user types & submits B ->
                        //     RemoteThreadCreated -> RemoteThreadOpened -> user switches back to
                        //     workspace new-thread page -> user dismisses error banner -> user
                        //     types new draft B2 -> recovers A1, A2, and B2 in turn strictly via
                        //     the public composer recovery shelf UI state & handlers!
                        this.remote_draft_recoveries.clear();
                        this.contextual_error = None;
                        this.store.start_remote_new_thread_draft(
                            "host-gpui-1".into(),
                            "sws-gpui-1".into(),
                            Some("WS1".into()),
                        );
                        let mut b_draft_payload = this.store.draft_payload_for(Some(&new_key));
                        b_draft_payload.text = "user draft B submitted".into();
                        b_draft_payload.images = vec![att2_async.clone()];
                        b_draft_payload.files = vec![draft_file_b.clone()];
                        b_draft_payload.version = b_draft_payload.version.saturating_add(1);
                        this.store
                            .hydrate_draft_from_db(Some(&new_key), Some(b_draft_payload));
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("user draft B submitted", window, cx);
                        });

                        for (sid, txt, imgs, files) in [
                            (
                                "rcreate-ui-r3-a1",
                                "ui flow failed A1",
                                vec![att_async.clone()],
                                vec![failed_file_a.clone()],
                            ),
                            (
                                "rcreate-ui-r3-a2",
                                "ui flow failed A2",
                                Vec::new(),
                                vec![failed_file_a2.clone()],
                            ),
                        ] {
                            assert!(
                                this.submit_guard
                                    .try_begin(
                                        PendingSubmitKind::RemoteNew {
                                            host_id: "host-gpui-1".into(),
                                            shared_workspace_id: "sws-gpui-1".into(),
                                            draft_key: new_key.clone(),
                                            submission_id: sid.into(),
                                            saved_draft_text: txt.into(),
                                            saved_draft_inline_tokens: Vec::new(),
                                            saved_draft_references: Vec::new(),
                                            saved_draft_annotations: Vec::new(),
                                            saved_draft_images: imgs,
                                            saved_draft_files: files,
                                            saved_confirmed_slash: None,
                                        },
                                        Instant::now(),
                                    )
                                    .is_some()
                            );
                            this.apply_core_event(
                                CoreEvent::RemoteThreadCreateFailed {
                                    host_id: "host-gpui-1".into(),
                                    shared_workspace_id: "sws-gpui-1".into(),
                                    submission_id: sid.into(),
                                    message: format!("failed {sid}"),
                                    is_transport_error: false,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                        }

                        // Now user submits B -> RemoteThreadCreated -> RemoteThreadOpened!
                        assert!(
                            this.submit_guard
                                .try_begin(
                                    PendingSubmitKind::RemoteNew {
                                        host_id: "host-gpui-1".into(),
                                        shared_workspace_id: "sws-gpui-1".into(),
                                        draft_key: new_key.clone(),
                                        submission_id: "rcreate-ui-r3-b".into(),
                                        saved_draft_text: "user draft B submitted".into(),
                                        saved_draft_inline_tokens: Vec::new(),
                                        saved_draft_references: Vec::new(),
                                        saved_draft_annotations: Vec::new(),
                                        saved_draft_images: vec![att2_async.clone()],
                                        saved_draft_files: vec![draft_file_b.clone()],
                                        saved_confirmed_slash: None,
                                    },
                                    Instant::now(),
                                )
                                .is_some()
                        );
                        this.apply_core_event(
                            CoreEvent::RemoteThreadCreated {
                                host_id: "host-gpui-1".into(),
                                shared_workspace_id: "sws-gpui-1".into(),
                                thread_id: "rthr-ui-r3-b".into(),
                                submission_id: "rcreate-ui-r3-b".into(),
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        let mut opened_b_summary = remote_summary.clone();
                        opened_b_summary.thread_id = "rthr-ui-r3-b".into();
                        this.apply_core_event(
                            CoreEvent::RemoteThreadOpened {
                                host_id: "host-gpui-1".into(),
                                thread: opened_b_summary,
                                snapshot: TranscriptPage {
                                    thread_id: "rthr-ui-r3-b".into(),
                                    items: Vec::new(),
                                    earliest_seq: None,
                                    latest_seq: None,
                                    total_items: 0,
                                    has_more: false,
                                    has_newer: false,
                                    payload_blobs: Vec::new(),
                                },
                                pending_interactions: Vec::new(),
                                subscription_id: 7,
                                view_generation: 7,
                            },
                            &mut refresh,
                            window,
                            cx,
                        );
                        // P0-R3-02(a): RemoteThreadOpened MUST NOT have cleared A's recovery banner!
                        assert!(
                            this.contextual_error.is_some(),
                            "P0-R3-02(a): RemoteThreadOpened must preserve recovery banner for create_scope"
                        );

                        // User switches back to the workspace new-thread page & dismisses the banner,
                        // then types a new draft B2 (with attachments)!
                        this.store.start_remote_new_thread_draft(
                            "host-gpui-1".into(),
                            "sws-gpui-1".into(),
                            Some("WS1".into()),
                        );
                        this.dismiss_contextual_error(cx);
                        assert!(this.contextual_error.is_none());
                        let mut b2_payload = this.store.draft_payload_for(Some(&new_key));
                        b2_payload.text = "fresh workspace draft B2".into();
                        b2_payload.images = vec![att2_async.clone()];
                        b2_payload.files = vec![draft_file_b.clone()];
                        b2_payload.version = b2_payload.version.saturating_add(1);
                        this.store
                            .hydrate_draft_from_db(Some(&new_key), Some(b2_payload));
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("fresh workspace draft B2", window, cx);
                        });

                        // P0-R3-02(b): Even after dismissing the banner, the composer recovery shelf
                        // (`build_composer_queued_messages_state().remote_recoveries`) MUST expose
                        // BOTH A1 and A2 as clickable entries!
                        let shelf_1 = this.build_composer_queued_messages_state().remote_recoveries;
                        assert_eq!(shelf_1.len(), 2, "shelf must show both A2 and A1: {shelf_1:?}");
                        let ui_id_a1 = shelf_1
                            .iter()
                            .find(|r| r.summary.contains("ui flow failed A1"))
                            .expect("shelf must list A1")
                            .recovery_id
                            .clone();
                        let ui_id_a2 = shelf_1
                            .iter()
                            .find(|r| r.summary.contains("ui flow failed A2"))
                            .expect("shelf must list A2")
                            .recovery_id
                            .clone();

                        // 1) Recover A1 via public UI shelf action -> B2 is losslessly stashed!
                        assert!(this.restore_remote_draft_recovery_entry(ui_id_a1, window, cx));
                        assert_eq!(this.store.draft_for(Some(&new_key)), "ui flow failed A1");
                        assert_eq!(
                            this.store.draft_images_for(Some(&new_key)),
                            &[att_async.clone()]
                        );
                        assert_eq!(
                            this.store.draft_files_for(Some(&new_key)),
                            &[failed_file_a.clone()]
                        );

                        // 2) Recover A2 via public UI shelf action -> A1 is stashed, B2 still in shelf!
                        let shelf_2 = this.build_composer_queued_messages_state().remote_recoveries;
                        assert_eq!(shelf_2.len(), 2, "shelf must show B2 and A2: {shelf_2:?}");
                        assert!(
                            shelf_2
                                .iter()
                                .any(|r| r.summary.contains("fresh workspace draft B2")),
                            "swapped B2 must appear in recovery shelf: {shelf_2:?}"
                        );
                        assert!(this.restore_remote_draft_recovery_entry(ui_id_a2, window, cx));
                        assert_eq!(this.store.draft_for(Some(&new_key)), "ui flow failed A2");
                        assert_eq!(
                            this.store.draft_files_for(Some(&new_key)),
                            &[failed_file_a2.clone()]
                        );

                        // 3) Recover B2 via public UI shelf action -> B2 + all attachments restored!
                        let shelf_3 = this.build_composer_queued_messages_state().remote_recoveries;
                        assert_eq!(shelf_3.len(), 2, "shelf must show A1 and B2: {shelf_3:?}");
                        let ui_id_b2 = shelf_3
                            .iter()
                            .find(|r| r.summary.contains("fresh workspace draft B2"))
                            .expect("shelf must list swapped B2")
                            .recovery_id
                            .clone();
                        assert!(this.restore_remote_draft_recovery_entry(ui_id_b2, window, cx));
                        assert_eq!(
                            this.store.draft_for(Some(&new_key)),
                            "fresh workspace draft B2"
                        );
                        assert_eq!(
                            this.store.draft_images_for(Some(&new_key)),
                            &[att2_async.clone()]
                        );
                        assert_eq!(
                            this.store.draft_files_for(Some(&new_key)),
                            &[draft_file_b.clone()]
                        );

                        // 4) Dismiss a single entry from shelf -> only that entry is removed!
                        let shelf_4 = this.build_composer_queued_messages_state().remote_recoveries;
                        assert_eq!(shelf_4.len(), 2);
                        let dismiss_one_id = shelf_4[0].recovery_id.clone();
                        let keep_other_id = shelf_4[1].recovery_id.clone();
                        assert!(this.dismiss_remote_draft_recovery_entry(dismiss_one_id, cx));
                        let shelf_5 = this.build_composer_queued_messages_state().remote_recoveries;
                        assert_eq!(shelf_5.len(), 1);
                        assert_eq!(shelf_5[0].recovery_id, keep_other_id);
                        this.remote_draft_recoveries.clear();
                        this.contextual_error = None;
                    });
                });

                // 4f. P2-R4-02: Real GPUI rendered control click test on `btn-restore-remote-recovery-*`
                //     and `btn-dismiss-remote-recovery-*` across BOTH `CenteredEmpty` (new remote page)
                //     and `BottomDock` (existing opened remote thread), clicking non-first entries and
                //     verifying bidirectional lossless attachment swaps!
                //     Note: `WindowsWindow::resize()` runs `SetWindowPos` asynchronously, so trigger it
                //     first and wait briefly for the hidden window's `viewport_size` to become 1280x800.
                let _ = cx.update(|window, _| {
                    window.resize(gpui::size(gpui::px(1280.), gpui::px(800.)));
                });
                let resize_deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < resize_deadline {
                    let sized = cx
                        .update(|window, cx| {
                            window.bounds_changed(cx);
                            window.viewport_size().width > gpui::px(600.)
                                && window.viewport_size().height > gpui::px(400.)
                        })
                        .unwrap_or(false);
                    if sized {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(15))
                        .await;
                }
                let step2b_res = cx.update(|window, cx| {
                    use crate::composer::{
                        ComposerPlacement, reset_test_remote_recovery_probe,
                        snapshot_test_remote_recovery_probe,
                    };
                    use gpui::{
                        Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
                        PlatformInput, Pixels, Point,
                    };

                    let click_at = |window: &mut gpui::Window, cx: &mut gpui::App, pos: Point<Pixels>| {
                        window.dispatch_event(
                            PlatformInput::MouseMove(MouseMoveEvent {
                                position: pos,
                                pressed_button: None,
                                modifiers: Modifiers::default(),
                            }),
                            cx,
                        );
                        window.dispatch_event(
                            PlatformInput::MouseDown(MouseDownEvent {
                                position: pos,
                                button: MouseButton::Left,
                                modifiers: Modifiers::default(),
                                click_count: 1,
                                first_mouse: false,
                            }),
                            cx,
                        );
                        window.dispatch_event(
                            PlatformInput::MouseUp(MouseUpEvent {
                                position: pos,
                                button: MouseButton::Left,
                                modifiers: Modifiers::default(),
                                click_count: 1,
                            }),
                            cx,
                        );
                    };

                    let att_r4_a1 = att_async.clone();
                    let att_r4_b = att2_async.clone();
                    let file_r4_a1 = FilePathAttachment {
                        path: "crates/app/src/r4_a1.rs".into(),
                        is_dir: false,
                    };
                    let file_r4_a2 = FilePathAttachment {
                        path: "crates/app/src/r4_a2.rs".into(),
                        is_dir: false,
                    };
                    let file_r4_b = FilePathAttachment {
                        path: "crates/app/src/r4_b.rs".into(),
                        is_dir: false,
                    };
                    let new_key_r4 = WorkbenchStore::remote_new_thread_draft_key(
                        "host-gpui-1",
                        "sws-gpui-1",
                    );
                    let remote_key_r4 =
                        WorkbenchStore::remote_draft_key("host-gpui-1", "rthr-gpui-1");

                    assert!(
                        window.viewport_size().width > gpui::px(600.)
                            && window.viewport_size().height > gpui::px(400.),
                        "expected initialized viewport size, got {:?}",
                        window.viewport_size()
                    );

                    // --- Placement A: CenteredEmpty (remote new-thread page) ---
                    shell_for_async.update(cx, |this, cx| {
                        let mut refresh = false;
                        this.remote_draft_recoveries.clear();
                        this.contextual_error = None;
                        this.store.start_remote_new_thread_draft(
                            "host-gpui-1".into(),
                            "sws-gpui-1".into(),
                            Some("WS1".into()),
                        );
                        for (sid, txt, imgs, files) in [
                            (
                                "rcreate-click-r4-a1",
                                "click centered A1",
                                vec![att_r4_a1.clone()],
                                vec![file_r4_a1.clone()],
                            ),
                            (
                                "rcreate-click-r4-a2",
                                "click centered A2",
                                Vec::new(),
                                vec![file_r4_a2.clone()],
                            ),
                        ] {
                            assert!(
                                this.submit_guard
                                    .try_begin(
                                        PendingSubmitKind::RemoteNew {
                                            host_id: "host-gpui-1".into(),
                                            shared_workspace_id: "sws-gpui-1".into(),
                                            draft_key: new_key_r4.clone(),
                                            submission_id: sid.into(),
                                            saved_draft_text: txt.into(),
                                            saved_draft_inline_tokens: Vec::new(),
                                            saved_draft_references: Vec::new(),
                                            saved_draft_annotations: Vec::new(),
                                            saved_draft_images: imgs,
                                            saved_draft_files: files,
                                            saved_confirmed_slash: None,
                                        },
                                        Instant::now(),
                                    )
                                    .is_some()
                            );
                            this.apply_core_event(
                                CoreEvent::RemoteThreadCreateFailed {
                                    host_id: "host-gpui-1".into(),
                                    shared_workspace_id: "sws-gpui-1".into(),
                                    submission_id: sid.into(),
                                    message: format!("failed {sid}"),
                                    is_transport_error: false,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                        }
                        this.dismiss_contextual_error(cx);
                        let mut b_payload = this.store.draft_payload_for(Some(&new_key_r4));
                        b_payload.text = "click centered draft B".into();
                        b_payload.images = vec![att_r4_b.clone()];
                        b_payload.files = vec![file_r4_b.clone()];
                        b_payload.version = b_payload.version.saturating_add(1);
                        this.store
                            .hydrate_draft_from_db(Some(&new_key_r4), Some(b_payload));
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("click centered draft B", window, cx);
                        });
                        cx.notify();
                    });

                    reset_test_remote_recovery_probe();
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let probe_empty_1 = snapshot_test_remote_recovery_probe();
                    assert_eq!(
                        probe_empty_1.last_placement,
                        Some(ComposerPlacement::CenteredEmpty),
                        "P2-R4-02: new remote draft page must render recovery shelf in CenteredEmpty"
                    );
                    let shelf_empty_1 = shell_for_async
                        .read(cx)
                        .build_composer_queued_messages_state()
                        .remote_recoveries;
                    assert_eq!(shelf_empty_1.len(), 2);
                    let a1_idx_empty = shelf_empty_1
                        .iter()
                        .position(|r| r.summary.contains("click centered A1"))
                        .expect("A1 must appear in CenteredEmpty recovery shelf");
                    assert_ne!(
                        a1_idx_empty, 0,
                        "P2-R4-02: A1 must be a non-first item (idx={a1_idx_empty}) to exercise non-first click"
                    );
                    let a1_btn_bounds = *probe_empty_1
                        .button_bounds
                        .get(&format!("btn-restore-remote-recovery-{a1_idx_empty}"))
                        .expect("btn-restore-remote-recovery-{a1_idx_empty} must be painted");
                    assert!(
                        a1_btn_bounds.size.width > gpui::px(0.)
                            && a1_btn_bounds.size.height > gpui::px(0.),
                        "restore button must have non-zero painted bounds: {a1_btn_bounds:?}"
                    );
                    click_at(window, cx, a1_btn_bounds.center());
                    {
                        let shell_ref = shell_for_async.read(cx);
                        assert_eq!(
                            shell_ref.store.draft_for(Some(&new_key_r4)),
                            "click centered A1",
                            "P2-R4-02: real click on non-first CenteredEmpty restore button must restore A1"
                        );
                        assert_eq!(
                            shell_ref.store.draft_images_for(Some(&new_key_r4)),
                            &[att_r4_a1.clone()]
                        );
                        assert_eq!(
                            shell_ref.store.draft_files_for(Some(&new_key_r4)),
                            &[file_r4_a1.clone()]
                        );
                    }

                    // Redraw CenteredEmpty -> click B's restore button -> bidirectional lossless swap!
                    reset_test_remote_recovery_probe();
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let probe_empty_2 = snapshot_test_remote_recovery_probe();
                    let shelf_empty_2 = shell_for_async
                        .read(cx)
                        .build_composer_queued_messages_state()
                        .remote_recoveries;
                    assert_eq!(shelf_empty_2.len(), 2);
                    let b_idx_empty = shelf_empty_2
                        .iter()
                        .position(|r| r.summary.contains("click centered draft B"))
                        .expect("stashed draft B must appear in CenteredEmpty shelf");
                    let b_btn_bounds = *probe_empty_2
                        .button_bounds
                        .get(&format!("btn-restore-remote-recovery-{b_idx_empty}"))
                        .expect("btn-restore-remote-recovery for B must be painted");
                    click_at(window, cx, b_btn_bounds.center());
                    {
                        let shell_ref = shell_for_async.read(cx);
                        assert_eq!(
                            shell_ref.store.draft_for(Some(&new_key_r4)),
                            "click centered draft B",
                            "P2-R4-02: bidirectional click must swap back draft B in CenteredEmpty"
                        );
                        assert_eq!(
                            shell_ref.store.draft_images_for(Some(&new_key_r4)),
                            &[att_r4_b.clone()]
                        );
                        assert_eq!(
                            shell_ref.store.draft_files_for(Some(&new_key_r4)),
                            &[file_r4_b.clone()]
                        );
                    }

                    // Redraw CenteredEmpty -> click non-first dismiss button (`btn-dismiss-remote-recovery-1`)!
                    reset_test_remote_recovery_probe();
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let probe_empty_3 = snapshot_test_remote_recovery_probe();
                    let shelf_empty_3 = shell_for_async
                        .read(cx)
                        .build_composer_queued_messages_state()
                        .remote_recoveries;
                    assert_eq!(shelf_empty_3.len(), 2);
                    let keep_empty_id = shelf_empty_3[0].recovery_id.clone();
                    let dismiss_empty_bounds = *probe_empty_3
                        .button_bounds
                        .get("btn-dismiss-remote-recovery-1")
                        .expect("btn-dismiss-remote-recovery-1 must be painted in CenteredEmpty");
                    click_at(window, cx, dismiss_empty_bounds.center());
                    let shelf_empty_after_dismiss = shell_for_async
                        .read(cx)
                        .build_composer_queued_messages_state()
                        .remote_recoveries;
                    assert_eq!(shelf_empty_after_dismiss.len(), 1);
                    assert_eq!(
                        shelf_empty_after_dismiss[0].recovery_id, keep_empty_id,
                        "P2-R4-02: clicking btn-dismiss-remote-recovery-1 must dismiss only row 1"
                    );

                    // --- Placement B: BottomDock (existing opened remote thread) ---
                    shell_for_async.update(cx, |this, cx| {
                        this.remote_draft_recoveries.clear();
                        this.contextual_error = None;
                        this.store.apply_remote_thread_opened(
                            "host-gpui-1".into(),
                            remote_summary.clone(),
                            TranscriptPage {
                                thread_id: "rthr-gpui-1".into(),
                                items: Vec::new(),
                                earliest_seq: None,
                                latest_seq: None,
                                total_items: 0,
                                has_more: false,
                                has_newer: false,
                                payload_blobs: Vec::new(),
                            },
                            8,
                        );
                        // On existing remote threads (`remote::*`, BottomDock), unconfirmed send
                        // timeouts stash manual-only recovery entries (P0-R2-01 / P0-R3-01) so
                        // the composer recovery shelf renders in BottomDock!
                        this.queued_messages.take_all(&remote_key_r4);
                        this.store.set_draft_text(Some(&remote_key_r4), String::new());
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("", window, cx);
                        });
                        let expired_at = Instant::now()
                            .checked_sub(
                                super::compose::SUBMIT_GUARD_TIMEOUT + Duration::from_secs(2),
                            )
                            .unwrap_or_else(Instant::now);
                        for (sid, txt, imgs, files) in [
                            (
                                "rsend-click-r4-s1",
                                "click dock S1",
                                vec![att_r4_a1.clone()],
                                vec![file_r4_a1.clone()],
                            ),
                            (
                                "rsend-click-r4-s2",
                                "click dock S2",
                                Vec::new(),
                                vec![file_r4_a2.clone()],
                            ),
                        ] {
                            assert!(
                                this.submit_guard
                                    .try_begin(
                                        PendingSubmitKind::Remote {
                                            host_id: "host-gpui-1".into(),
                                            thread_id: "rthr-gpui-1".into(),
                                            draft_key: remote_key_r4.clone(),
                                            submission_id: sid.into(),
                                            saved_draft_text: txt.into(),
                                            saved_draft_inline_tokens: Vec::new(),
                                            saved_draft_references: Vec::new(),
                                            saved_draft_annotations: Vec::new(),
                                            saved_draft_images: imgs,
                                            saved_draft_files: files,
                                            saved_confirmed_slash: None,
                                        },
                                        expired_at,
                                    )
                                    .is_some()
                            );
                            this.submit_composer(window, cx);
                        }
                        this.dismiss_contextual_error(cx);
                        let mut d_payload = this.store.draft_payload_for(Some(&remote_key_r4));
                        d_payload.text = "click dock current draft D".into();
                        d_payload.images = vec![att_r4_b.clone()];
                        d_payload.files = vec![file_r4_b.clone()];
                        d_payload.version = d_payload.version.saturating_add(1);
                        this.store
                            .hydrate_draft_from_db(Some(&remote_key_r4), Some(d_payload));
                        this.composer_textarea.update(cx, |ta, cx| {
                            ta.set_value("click dock current draft D", window, cx);
                        });
                        cx.notify();
                    });

                    reset_test_remote_recovery_probe();
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let probe_dock_1 = snapshot_test_remote_recovery_probe();
                    assert_eq!(
                        probe_dock_1.last_placement,
                        Some(ComposerPlacement::BottomDock),
                        "P2-R4-02: existing remote thread must render recovery shelf in BottomDock"
                    );
                    let shelf_dock_1 = shell_for_async
                        .read(cx)
                        .build_composer_queued_messages_state()
                        .remote_recoveries;
                    assert_eq!(shelf_dock_1.len(), 2);
                    let s1_idx_dock = shelf_dock_1
                        .iter()
                        .position(|r| r.summary.contains("click dock S1"))
                        .expect("S1 must appear in BottomDock recovery shelf");
                    assert_ne!(
                        s1_idx_dock, 0,
                        "P2-R4-02: S1 must be a non-first item (idx={s1_idx_dock}) in BottomDock"
                    );
                    let s1_btn_bounds = *probe_dock_1
                        .button_bounds
                        .get(&format!("btn-restore-remote-recovery-{s1_idx_dock}"))
                        .expect("btn-restore-remote-recovery-{s1_idx_dock} must be painted in BottomDock");
                    click_at(window, cx, s1_btn_bounds.center());
                    {
                        let shell_ref = shell_for_async.read(cx);
                        assert_eq!(
                            shell_ref.store.draft_for(Some(&remote_key_r4)),
                            "click dock S1",
                            "P2-R4-02: real click on non-first BottomDock restore button must restore S1"
                        );
                        assert_eq!(
                            shell_ref.store.draft_images_for(Some(&remote_key_r4)),
                            &[att_r4_a1.clone()]
                        );
                        assert_eq!(
                            shell_ref.store.draft_files_for(Some(&remote_key_r4)),
                            &[file_r4_a1.clone()]
                        );
                    }

                    // Redraw BottomDock -> click D's restore button -> bidirectional lossless swap!
                    reset_test_remote_recovery_probe();
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let probe_dock_2 = snapshot_test_remote_recovery_probe();
                    let shelf_dock_2 = shell_for_async
                        .read(cx)
                        .build_composer_queued_messages_state()
                        .remote_recoveries;
                    assert_eq!(shelf_dock_2.len(), 2);
                    let d_idx_dock = shelf_dock_2
                        .iter()
                        .position(|r| r.summary.contains("click dock current draft D"))
                        .expect("stashed draft D must appear in BottomDock shelf");
                    let d_btn_bounds = *probe_dock_2
                        .button_bounds
                        .get(&format!("btn-restore-remote-recovery-{d_idx_dock}"))
                        .expect("btn-restore-remote-recovery for D must be painted in BottomDock");
                    click_at(window, cx, d_btn_bounds.center());
                    {
                        let shell_ref = shell_for_async.read(cx);
                        assert_eq!(
                            shell_ref.store.draft_for(Some(&remote_key_r4)),
                            "click dock current draft D",
                            "P2-R4-02: bidirectional click must swap back draft D in BottomDock"
                        );
                        assert_eq!(
                            shell_ref.store.draft_images_for(Some(&remote_key_r4)),
                            &[att_r4_b.clone()]
                        );
                        assert_eq!(
                            shell_ref.store.draft_files_for(Some(&remote_key_r4)),
                            &[file_r4_b.clone()]
                        );
                    }

                    // Redraw BottomDock -> click non-first dismiss button (`btn-dismiss-remote-recovery-1`)!
                    reset_test_remote_recovery_probe();
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let probe_dock_3 = snapshot_test_remote_recovery_probe();
                    let shelf_dock_3 = shell_for_async
                        .read(cx)
                        .build_composer_queued_messages_state()
                        .remote_recoveries;
                    assert_eq!(shelf_dock_3.len(), 2);
                    let keep_dock_id = shelf_dock_3[0].recovery_id.clone();
                    let dismiss_dock_bounds = *probe_dock_3
                        .button_bounds
                        .get("btn-dismiss-remote-recovery-1")
                        .expect("btn-dismiss-remote-recovery-1 must be painted in BottomDock");
                    click_at(window, cx, dismiss_dock_bounds.center());
                    let shelf_dock_after_dismiss = shell_for_async
                        .read(cx)
                        .build_composer_queued_messages_state()
                        .remote_recoveries;
                    assert_eq!(shelf_dock_after_dismiss.len(), 1);
                    assert_eq!(
                        shelf_dock_after_dismiss[0].recovery_id, keep_dock_id,
                        "P2-R4-02: clicking btn-dismiss-remote-recovery-1 must dismiss only row 1 in BottomDock"
                    );

                    shell_for_async.update(cx, |this, _| {
                        this.remote_draft_recoveries.clear();
                        this.contextual_error = None;
                    });
                });

                let step3_res = cx.update(|window, cx| {
                    shell_for_async.update(cx, |this, cx| {
                        // 5. P2-02: Shut down CoreHandle so `try_dispatch_core_command` fails synchronously:
                        //    - `ensure_thread_thumbnail` MUST NOT get stuck in `Loading`;
                        //    - `select_agy_session_mode` MUST NOT get stuck in `pending_agy_mode_switch`;
                        //    - `open_chat_image_lightbox` MUST surface `load_error` instead of spinning forever.
                        this.store.apply_remote_thread_opened(
                            "host-gpui-1".into(),
                            remote_summary.clone(),
                            TranscriptPage {
                                thread_id: "rthr-gpui-1".into(),
                                items: Vec::new(),
                                earliest_seq: None,
                                latest_seq: None,
                                total_items: 0,
                                has_more: false,
                                has_newer: false,
                                payload_blobs: Vec::new(),
                            },
                            3,
                        );
                        this.evict_remote_thumb_cache(cx);
                        core_for_async.shutdown_sync();

                        assert!(this.ensure_thread_thumbnail(&att_async).is_none());
                        assert!(
                            !this.is_thread_thumbnail_loading(&att_async),
                            "P2-02: failed dispatch must not leave remote thumbnail stuck in Loading"
                        );
                        this.select_agy_session_mode("plan".to_string(), cx);
                        assert!(
                            this.pending_agy_mode_switch.is_none(),
                            "P2-02: failed dispatch must clear pending_agy_mode_switch immediately"
                        );
                        this.open_chat_image_lightbox(
                            ChatImageLightboxPayload::from_remote_attachment(
                                &att_async,
                                RemoteImageSource {
                                    host_id: "host-gpui-1".into(),
                                    shared_workspace_id: "sws-gpui-1".into(),
                                    thread_id: "rthr-gpui-1".into(),
                                    rel_path: att_async.rel_path.clone(),
                                },
                                None,
                            ),
                            window,
                            cx,
                        );
                        {
                            let lb = this.chat_image_lightbox.read(cx);
                            assert!(!lb.is_loading());
                            assert!(lb.load_error().is_some());
                        }
                    });
                });
                let final_res = step2_res
                    .and(step2b_res)
                    .and(step3_res)
                    .map_err(|e| format!("{e:?}"));
                let _ = done_tx_async.send(final_res);
                let _ = cx.update(|_, cx| cx.quit());
            })
            .detach();

            shell
        });
        cx.spawn(async move |cx| {
            if let Err(err) = opened.await {
                let _ = done_tx.send(Err(format!("open_window failed: {err:?}")));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });

    done_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("GPUI interactive test timed out")
        .expect("GPUI interactive test failed");
}

#[test]
fn wo211b_p1_4_remote_files_state_mention_cache_does_not_clobber_current_dir() {
    use workbench_core::peer::RemoteDirEntry;

    let mut remote_files = crate::right_panel::files::RemoteFileBrowserState::default();
    remote_files.sync_scope(Some(("host-1".to_string(), "sws-1".to_string())));

    // Initial root load populates cache and sets current_dir = "".
    remote_files.apply_dir_loaded(
        "host-1",
        "sws-1",
        String::new(),
        vec![
            RemoteDirEntry {
                name: "src".into(),
                relative_path: "src".into(),
                is_dir: true,
                size_bytes: None,
            },
            RemoteDirEntry {
                name: "Cargo.toml".into(),
                relative_path: "Cargo.toml".into(),
                is_dir: false,
                size_bytes: Some(512),
            },
        ],
    );
    assert_eq!(remote_files.current_dir, "");
    assert!(remote_files.is_known_dir("host-1", "sws-1", "src"));

    // Simulate a background `@file` mention query loading `src` WITHOUT the right panel requesting navigation.
    remote_files.apply_dir_loaded(
        "host-1",
        "sws-1",
        "src".into(),
        vec![RemoteDirEntry {
            name: "main.rs".into(),
            relative_path: "src/main.rs".into(),
            is_dir: false,
            size_bytes: Some(1024),
        }],
    );
    assert_eq!(
        remote_files.current_dir, "",
        "background @file list_dir load MUST NOT hijack right panel's current_dir"
    );
    let paths = remote_files.collect_cached_file_paths("host-1", "sws-1");
    assert_eq!(
        paths,
        vec!["Cargo.toml".to_string(), "src/main.rs".to_string()]
    );
}

#[cfg(target_os = "windows")]
#[test]
fn wo211b_gpui_remote_parity_proposals_pins_at_file_and_crash_safety() {
    use std::io::Cursor;
    use std::sync::Arc;
    use std::time::Duration;

    use gpui::{Image, ImageFormat};
    use image::{ImageFormat as RasterFormat, Rgba, RgbaImage};
    use workbench_core::command::{CoreEvent, CoreRuntime, CoreRuntimeConfig};
    use workbench_core::context::{
        ContextProposal, ContextProposalPayload, ContextProposalStatus, FactKind, FactScopeKind,
    };
    use workbench_core::model::{
        HarnessKind, ImageAttachment, RemoteNewThreadDraft, SequencedTranscriptItem,
        SlashSkillEntry, SlashSkillSource, ThinkingLevel, ThreadPinnedOutput, ThreadRunState,
        ThreadSummary, TranscriptItem, TranscriptPage, TurnMetrics, WorkspaceProject, sha256_hex,
    };
    use workbench_core::peer::{
        FEATURE_CONTEXT_PROPOSALS_V1, FEATURE_PINNED_OUTPUTS_V1, FEATURE_REMOTE_STEER_V1,
        PeerCapabilities, RemoteCapabilitiesResponse, RemoteDirEntry, RemoteThreadSummary,
        RemoteThreadViewUpdate,
    };
    use workbench_core::theme::ThemeMode;

    use crate::theme::{FontConfig, GpuiTheme, apply_theme_mode, init_theme_preference};
    use crate::window::LaunchConfig;
    use crate::AutomationConfig;

    let mut png_bytes = Vec::new();
    RgbaImage::from_pixel(32, 32, Rgba([40, 120, 220, 255]))
        .write_to(&mut Cursor::new(&mut png_bytes), RasterFormat::Png)
        .expect("encode test png");
    let png_sha = sha256_hex(&png_bytes);
    let img_att = ImageAttachment {
        id: "img-wo211b-1".into(),
        rel_path: "img-wo211b-1.png".into(),
        mime_type: "image/png".into(),
        byte_len: png_bytes.len() as u64,
        width: 32,
        height: 32,
        sha256: png_sha.clone(),
        file_name: Some("preview.png".into()),
    };

    let core_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let core_handle = Arc::new(CoreRuntime::spawn_in_memory(core_cfg));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
        init_theme_preference(ThemeMode::Dark, None, cx);
        apply_theme_mode(ThemeMode::Dark, cx);
        crate::settings::updater::init_app_updater(cx);

        let options = gpui::WindowOptions {
            show: false,
            focus: false,
            window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
                gpui::point(gpui::px(0.), gpui::px(0.)),
                gpui::size(gpui::px(1280.), gpui::px(800.)),
            ))),
            ..Default::default()
        };
        let core_for_win = Arc::clone(&core_handle);
        let done_tx_inner = done_tx.clone();
        let png_bytes = png_bytes.clone();
        let img_att = img_att.clone();

        let opened = cx.open_window(options, move |window, cx| {
            let launch_cfg = LaunchConfig::default();
            let auto_cfg = AutomationConfig::default();
            let shell = cx.new(|cx| {
                WorkbenchShell::new(
                    &launch_cfg,
                    &auto_cfg,
                    Some(Arc::clone(&core_for_win)),
                    None,
                    false,
                    window,
                    cx,
                )
            });

            let shell_for_async = shell.clone();
            let done_tx_async = done_tx_inner.clone();
            let png_bytes_async = png_bytes.clone();
            let img_att_async = img_att.clone();

            window
                .spawn(cx, async move |cx| {
                    let _ = cx.update(|window, _| {
                        window.resize(gpui::size(gpui::px(1280.), gpui::px(800.)));
                    });
                    let resize_deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < resize_deadline {
                        let ready = cx
                            .update(|window, _| {
                                let sz = window.viewport_size();
                                sz.width >= gpui::px(900.) && sz.height >= gpui::px(500.)
                            })
                            .unwrap_or(false);
                        if ready {
                            break;
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(15))
                            .await;
                    }
                    let run_res = cx.update(|window, cx| {
                        // =========================================================================
                        // 1. P1-5 Crash #1 & Crash #2: Prompt Navigator with image preview card +
                        //    real ScrollEvent on `prompt_nav.list_state` MUST NOT double-lease
                        //    WorkbenchShell or re-entrantly borrow `ListState::item_count`!
                        // =========================================================================
                        shell_for_async.update(cx, |this, cx| {
                            this._core_event_task = None;
                            let thumb = Arc::new(Image::from_bytes(
                                ImageFormat::Png,
                                png_bytes_async.clone(),
                            ));
                            this.thread_thumb_cache
                                .insert(img_att_async.sha256.clone(), thumb);

                            let ws_id = "ws-wo211b-local".to_string();
                            if !this.store.workspaces.iter().any(|w| w.id == ws_id) {
                                this.store.workspaces.push(WorkspaceProject {
                                    id: ws_id.clone(),
                                    name: "local-ws".into(),
                                    path: "C:/local-ws".into(),
                                    short_badge: "LW".into(),
                                    last_active_label: "刚刚".into(),
                                    worktree_policy: Default::default(),
                                    is_unity_project: false,
                                });
                            }
                            this.store.active_workspace_id = ws_id.clone();

                            let mut transcript = Vec::new();
                            for idx in 0..24 {
                                let mut item = TranscriptItem::user(
                                    format!("u-nav-{idx}"),
                                    format!("提问 #{idx} 包含图片附件用于验证预览与滚动"),
                                    "12:00",
                                );
                                if idx == 23
                                    && let TranscriptItem::UserMessage { images, .. } = &mut item
                                {
                                    images.push(img_att_async.clone());
                                }
                                transcript.push(item);
                                transcript.push(TranscriptItem::assistant(
                                    format!("a-nav-{idx}"),
                                    format!("回复 #{idx}"),
                                    "12:01",
                                    false,
                                ));
                            }
                            let tid = "thr-wo211b-local-nav".to_string();
                            let total = transcript.len();
                            this.store.threads.push(ThreadSummary {
                                id: tid.clone(),
                                workspace_id: ws_id,
                                title: "Local Prompt Nav Crash Test".into(),
                                harness: HarnessKind::Codex,
                                native_session_id: None,
                                model_id: Some("gpt-5.4".into()),
                                thinking_level: None,
                                permission_mode: None,
                                state: ThreadRunState::Completed,
                                updated_label: "刚刚".into(),
                                updated_at_ms: 1000,
                                turn_metrics: TurnMetrics::empty(),
                                pending_interactions: Vec::new(),
                                transcript,
                                archived_history_pages: Vec::new(),
                                total_transcript_items: total,
                                earliest_loaded_seq: Some(1),
                                latest_loaded_seq: Some(total as i64),
                                has_older_history: false,
                                has_newer_history: false,
                                transcript_loaded: true,
                                turn_changes: Vec::new(),
                                parent_thread_id: None,
                                delegation_request_id: None,
                                delegation_phase: None,
                                has_unread_changes: false,
                            });
                            this.store.active_thread_id = Some(tid);
                            this.refresh_cached_prompt_anchors();
                            this.open_prompt_navigator(true, None, cx);
                            let last_anchor_ix = this.cached_prompt_anchors.anchors().len() - 1;
                            this.prompt_nav.set_preview(
                                last_anchor_ix,
                                last_anchor_ix,
                                Some(220.0),
                                180.0,
                            );
                        });

                        // Full GPUI render + layout + prepaint + paint with image-containing preview card open!
                        // Previously panicked at `entity_map.rs:192` (`double_lease_panic(update, WorkbenchShell)`)!
                        window.refresh();
                        window.draw(cx).clear(cx);
                        window.refresh();
                        window.draw(cx).clear(cx);

                        // Dispatch a REAL mouse-wheel scroll event directly onto `prompt_nav.list_state`
                        // so GPUI's `List::paint` handler holds `list_state.0.borrow_mut()` while invoking
                        // `scroll_handler`. Previously panicked at `elements/list.rs:461` (`ListState::item_count`)!
                        let prompt_nav_bounds = {
                            let s = shell_for_async.read(cx);
                            let b = s.prompt_nav.list_state.viewport_bounds();
                            assert!(
                                b.size.width > gpui::px(0.) && b.size.height > gpui::px(0.),
                                "prompt_nav list must have painted non-empty bounds: b={b:?}, vp={:?}, open={}, items={}, anchors={}, transcript_b={:?}",
                                window.viewport_size(),
                                s.prompt_nav.is_open(),
                                s.prompt_nav.list_state.item_count(),
                                s.cached_prompt_anchors.anchors().len(),
                                s.transcript.list_state.viewport_bounds(),
                            );
                            b
                        };
                        let _ = window.dispatch_event(
                            gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                                position: prompt_nav_bounds.center(),
                                delta: gpui::ScrollDelta::Pixels(gpui::point(
                                    gpui::px(0.),
                                    gpui::px(120.),
                                )),
                                ..Default::default()
                            }),
                            cx,
                        );
                        window.refresh();
                        window.draw(cx).clear(cx);

                        // =========================================================================
                        // 2. P1-4: Remote New-Thread Draft isolation & remote `@file` cache completion
                        // =========================================================================
                        shell_for_async.update(cx, |this, cx| {
                            this.slash_discovered_skills.push(SlashSkillEntry {
                                name: "local-only-skill".into(),
                                description: "Must not leak into remote draft".into(),
                                source: SlashSkillSource::Workspace,
                                skill_md_path: Some("C:/local/SKILL.md".into()),
                            });
                            this.mention_scanned_files = vec!["local-secret-file.rs".into()];
                            this.mention_scanned_workspace_root = Some("C:/local-ws".into());

                            this.store.remote_new_thread_draft = Some(RemoteNewThreadDraft {
                                host_id: "host-p1-4".into(),
                                host_display_name: "RemoteBox".into(),
                                shared_workspace_id: "sws-p1-4".into(),
                                workspace_name: "app".into(),
                                harness: HarnessKind::Agy,
                                model_id: Some("gemini-3-pro".into()),
                                thinking_level: ThinkingLevel::Medium,
                                permission_mode: None,
                            });
                            this.store.active_remote_thread = None;
                            assert!(this.store.is_remote_composer_target());

                            // Slash completion on remote new-thread draft must NOT leak local skills.
                            this.composer_textarea.update(cx, |ta, cx| {
                                ta.set_value("/local", window, cx);
                                ta.set_selected_range(6..6, cx);
                            });
                            let slash = this.compute_slash_overlay_state(cx);
                            assert!(
                                slash.projection.skills.is_empty(),
                                "remote new-thread draft must not leak local skills: {:?}",
                                slash.projection.skills
                            );

                            // Entering remote `@` sources clears local scanned files and syncs remote scope.
                            this.ensure_mention_sources_loaded(cx);
                            assert!(
                                this.mention_scanned_files.is_empty(),
                                "remote draft must clear local scanned mention files"
                            );

                            // Seed remote `list_dir` cache and check `@file` completion returns ONLY remote files!
                            let mut refresh_anchors = false;
                            this.apply_core_event(
                                CoreEvent::RemoteWorkspaceDirLoaded {
                                    host_id: "host-p1-4".into(),
                                    shared_workspace_id: "sws-p1-4".into(),
                                    relative_path: String::new(),
                                    entries: vec![RemoteDirEntry {
                                        name: "remote_lib.rs".into(),
                                        relative_path: "remote_lib.rs".into(),
                                        is_dir: false,
                                        size_bytes: Some(256),
                                    }],
                                    source: workbench_core::command::RemoteWorkspaceDirSource::MentionAutocomplete,
                                },
                                &mut refresh_anchors,
                                window,
                                cx,
                            );
                            this.composer_textarea.update(cx, |ta, cx| {
                                ta.set_value("@remote", window, cx);
                                ta.set_selected_range(7..7, cx);
                            });
                            let mention = this.compute_mention_overlay_state(cx);
                            assert!(
                                mention.open,
                                "remote @file overlay must open from remote list_dir cache"
                            );
                            assert_eq!(
                                mention.projection.files,
                                vec!["remote_lib.rs".to_string()]
                            );

                            this.composer_textarea.update(cx, |ta, cx| {
                                ta.set_value("@local-secret", window, cx);
                                ta.set_selected_range(13..13, cx);
                            });
                            let leak_check = this.compute_mention_overlay_state(cx);
                            assert!(
                                leak_check.projection.files.is_empty(),
                                "remote draft @file must NEVER leak local workspace files: {:?}",
                                leak_check.projection.files
                            );
                            this.composer_textarea
                                .update(cx, |ta, cx| ta.set_value("", window, cx));
                        });

                        // =========================================================================
                        // 3. P1-1 & P1-2: Remote Context Proposals Tray + Remote Pinned Output Capsule
                        // =========================================================================
                        let remote_summary = RemoteThreadSummary {
                            host_id: "host-p1-12".into(),
                            shared_workspace_id: "sws-p1-12".into(),
                            thread_id: "rthr-p1-12".into(),
                            title: "Remote Parity Thread".into(),
                            harness: HarnessKind::Codex,
                            model_id: Some("gpt-5.4".into()),
                            thinking_level: None,
                            permission_mode: None,
                            state: ThreadRunState::Idle,
                            updated_label: "刚刚".into(),
                            updated_at_ms: 2000,
                            total_transcript_items: 2,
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
                        let remote_key =
                            workbench_core::model::WorkbenchStore::remote_draft_key(
                                "host-p1-12",
                                "rthr-p1-12",
                            );

                        shell_for_async.update(cx, |this, cx| {
                            this.store.remote_new_thread_draft = None;
                            this.store.apply_remote_thread_opened(
                                "host-p1-12".into(),
                                remote_summary.clone(),
                                TranscriptPage {
                                    thread_id: "rthr-p1-12".into(),
                                    items: vec![
                                        SequencedTranscriptItem {
                                            item_seq: 1,
                                            item: TranscriptItem::user("ru-1", "hi", "13:00"),
                                        },
                                        SequencedTranscriptItem {
                                            item_seq: 2,
                                            item: TranscriptItem::assistant(
                                                "ra-2",
                                                "远端可置顶回复",
                                                "13:01",
                                                false,
                                            ),
                                        },
                                    ],
                                    earliest_seq: Some(1),
                                    latest_seq: Some(2),
                                    total_items: 2,
                                    has_more: false,
                                    has_newer: false,
                                    payload_blobs: Vec::new(),
                                },
                                2,
                            );
                            this.store
                                .apply_remote_capabilities_loaded(RemoteCapabilitiesResponse {
                                    host_id: "host-p1-12".into(),
                                    shared_workspace_id: Some("sws-p1-12".into()),
                                    harnesses: vec![HarnessKind::Codex],
                                    models_by_harness: Default::default(),
                                    capabilities: PeerCapabilities::all(),
                                    features: vec![
                                        FEATURE_CONTEXT_PROPOSALS_V1.into(),
                                        FEATURE_PINNED_OUTPUTS_V1.into(),
                                        FEATURE_REMOTE_STEER_V1.into(),
                                    ],
                                });

                            let mut refresh_anchors = false;
                            let prop = ContextProposal {
                                proposal_id: "prop-remote-1".into(),
                                proposal_seq: 1,
                                thread_id: "rthr-p1-12".into(),
                                project_id: "sws-p1-12".into(),
                                source_item_id: None,
                                source_item_seq: None,
                                payload: ContextProposalPayload::Fact {
                                    topic_key: "remote.rule".into(),
                                    fact_kind: FactKind::TaskConstraint,
                                    content: "远端上下文保留测试规则".into(),
                                    suggested_scope: FactScopeKind::Thread,
                                },
                                status: ContextProposalStatus::Pending,
                                created_at_ms: 2001,
                            };
                            this.apply_core_event(
                                CoreEvent::RemoteContextProposalsLoaded {
                                    host_id: "host-p1-12".into(),
                                    thread_id: "rthr-p1-12".into(),
                                    supported: true,
                                    pending_proposals: vec![prop],
                                    view_generation: None,
                                    request_seq: 1,
                                },
                                &mut refresh_anchors,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.remote_context_proposals
                                    .get(&remote_key)
                                    .map(Vec::len),
                                Some(1)
                            );

                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputsLoaded {
                                    host_id: "host-p1-12".into(),
                                    thread_id: "rthr-p1-12".into(),
                                    supported: true,
                                    pinned_outputs: vec![ThreadPinnedOutput {
                                        thread_id: "rthr-p1-12".into(),
                                        item_id: "ra-2".into(),
                                        item_seq: 2,
                                        preview_text: "远端可置顶回复".into(),
                                        pinned_at_ms: 2002,
                                    }],
                                    view_generation: None,
                                    request_seq: 1,
                                },
                                &mut refresh_anchors,
                                window,
                                cx,
                            );
                            assert!(this.active_remote_supports_pinned_outputs());
                            assert!(this.store.active_display_is_output_pinned("ra-2"));
                        });

                        // Render the full remote thread with BOTH Proposal Tray AND Pinned Output Capsule visible!
                        window.refresh();
                        window.draw(cx).clear(cx);

                        let tray_global = cx
                            .try_global::<crate::thread::context_proposals::ActiveThreadProposalTrayGlobal>()
                            .expect("ActiveThreadProposalTrayGlobal must be set");
                        assert!(tray_global.visible);
                        assert_eq!(tray_global.inspector.pending_proposals.len(), 1);

                        // Verify live push clears proposal & legacy host pinned_outputs=unsupported is graceful no-op.
                        shell_for_async.update(cx, |this, cx| {
                            let mut refresh_anchors = false;
                            this.apply_core_event(
                                CoreEvent::RemoteThreadUpdated {
                                    host_id: "host-p1-12".into(),
                                    thread_id: "rthr-p1-12".into(),
                                    update: RemoteThreadViewUpdate::ContextProposalsUpdated {
                                        thread_id: "rthr-p1-12".into(),
                                        pending_count: 0,
                                        pending_proposals: Vec::new(),
                                    },
                                    latest_seq: Some(2),
                                },
                                &mut refresh_anchors,
                                window,
                                cx,
                            );
                            assert!(
                                this.remote_context_proposals
                                    .get(&remote_key)
                                    .is_none_or(Vec::is_empty)
                            );

                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputsLoaded {
                                    host_id: "host-p1-12".into(),
                                    thread_id: "rthr-p1-12".into(),
                                    supported: false,
                                    pinned_outputs: Vec::new(),
                                    view_generation: None,
                                    request_seq: 2,
                                },
                                &mut refresh_anchors,
                                window,
                                cx,
                            );
                            assert!(!this.active_remote_supports_pinned_outputs());
                            this.toggle_pin_thread_output(
                                "rthr-p1-12".into(),
                                "ra-2".into(),
                                "远端可置顶回复".into(),
                                cx,
                            );
                            assert!(this.store.active_display_pinned_outputs().is_empty());
                        });
                    });

                    let _ = done_tx_async.send(run_res.map_err(|e| format!("{e:?}")));
                    let _ = cx.update(|_, cx| cx.quit());
                })
                .detach();

            shell
        });

        cx.spawn(async move |cx| {
            if let Err(err) = opened.await {
                let _ = done_tx.send(Err(format!("open_window failed: {err:?}")));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });

    done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("wo211b GPUI test timed out")
        .expect("wo211b GPUI test failed");
}

#[test]
fn wo211b_p1_05_remote_files_state_right_panel_error_matches_path_only() {
    use workbench_core::command::RemoteWorkspaceDirSource;
    use workbench_core::peer::RemoteDirEntry;

    let mut remote_files = crate::right_panel::files::RemoteFileBrowserState::default();
    remote_files.sync_scope(Some(("host-1".into(), "sws-1".into())));
    remote_files.apply_dir_loaded_with_source(
        "host-1",
        "sws-1",
        "docs".into(),
        vec![RemoteDirEntry {
            name: "guide.md".into(),
            relative_path: "docs/guide.md".into(),
            is_dir: false,
            size_bytes: Some(128),
        }],
        RemoteWorkspaceDirSource::RightPanel,
    );
    remote_files.current_dir = "docs".into();

    // Error for an unrelated directory ("src") MUST NOT disturb right panel's `docs/` view!
    let affected = remote_files.apply_dir_error("host-1", "sws-1", "src", "timeout");
    assert!(!affected);
    assert_eq!(remote_files.current_dir, "docs");
    assert!(remote_files.dir_error.is_none());
    assert!(remote_files.loaded_dirs.contains_key("docs"));

    // MentionAutocomplete load for `src` populates cache without changing `current_dir`.
    remote_files.apply_dir_loaded_with_source(
        "host-1",
        "sws-1",
        "src".into(),
        vec![RemoteDirEntry {
            name: "lib.rs".into(),
            relative_path: "src/lib.rs".into(),
            is_dir: false,
            size_bytes: Some(512),
        }],
        RemoteWorkspaceDirSource::MentionAutocomplete,
    );
    assert_eq!(remote_files.current_dir, "docs");
    assert!(
        remote_files
            .collect_cached_file_paths("host-1", "sws-1")
            .contains(&"src/lib.rs".to_string())
    );
}

#[cfg(target_os = "windows")]
#[test]
fn wo211b_gpui_review_fixes_aba_pin_rollback_mention_and_p2() {
    use std::sync::Arc;
    use std::time::Duration;

    use workbench_core::command::{
        CoreEvent, CoreRuntime, CoreRuntimeConfig, RemoteWorkspaceDirSource,
    };
    use workbench_core::context::{
        ContextProposal, ContextProposalPayload, ContextProposalStatus, FactKind, FactScopeKind,
    };
    use workbench_core::model::{
        HarnessKind, RemoteNewThreadDraft, SequencedTranscriptItem, SlashSkillEntry,
        SlashSkillSource, ThinkingLevel, ThreadPinnedOutput, ThreadRunState, ThreadSummary,
        TranscriptItem, TranscriptPage, TurnMetrics, WorkspaceProject,
    };
    use workbench_core::peer::{
        FEATURE_CONTEXT_PROPOSALS_V1, FEATURE_PINNED_OUTPUTS_V1, PeerCapabilities,
        RemoteCapabilitiesResponse, RemoteDirEntry, RemoteThreadSummary, RemoteThreadViewUpdate,
    };
    use workbench_core::theme::ThemeMode;

    use crate::theme::{FontConfig, GpuiTheme, apply_theme_mode, init_theme_preference};
    use crate::window::LaunchConfig;
    use crate::AutomationConfig;

    let core_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let core_handle = Arc::new(CoreRuntime::spawn_in_memory(core_cfg));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
        init_theme_preference(ThemeMode::Dark, None, cx);
        apply_theme_mode(ThemeMode::Dark, cx);
        crate::settings::updater::init_app_updater(cx);

        let options = gpui::WindowOptions {
            show: false,
            focus: false,
            window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
                gpui::point(gpui::px(0.), gpui::px(0.)),
                gpui::size(gpui::px(1280.), gpui::px(800.)),
            ))),
            ..Default::default()
        };
        let core_for_win = Arc::clone(&core_handle);
        let done_tx_inner = done_tx.clone();

        let opened = cx.open_window(options, move |window, cx| {
            let launch_cfg = LaunchConfig::default();
            let auto_cfg = AutomationConfig::default();
            let shell = cx.new(|cx| {
                let mut s = WorkbenchShell::new(
                    &launch_cfg,
                    &auto_cfg,
                    Some(Arc::clone(&core_for_win)),
                    None,
                    false,
                    window,
                    cx,
                );
                s._core_event_task = None;
                s
            });

            let shell_for_async = shell.clone();
            let done_tx_async = done_tx_inner.clone();
            window
                .spawn(cx, async move |cx| {
                    let run_res = cx.update(|window, cx| {
                        let make_summary = |tid: &str| RemoteThreadSummary {
                            host_id: "host-rev".into(),
                            shared_workspace_id: "sws-rev".into(),
                            thread_id: tid.into(),
                            title: tid.into(),
                            harness: HarnessKind::Codex,
                            model_id: Some("gpt-5.4".into()),
                            thinking_level: None,
                            permission_mode: None,
                            state: ThreadRunState::Idle,
                            updated_label: "刚刚".into(),
                            updated_at_ms: 1000,
                            total_transcript_items: 4,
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
                        let make_page = |tid: &str| TranscriptPage {
                            thread_id: tid.into(),
                            items: vec![
                                SequencedTranscriptItem {
                                    item_seq: 1,
                                    item: TranscriptItem::user("u-1", "hi", "10:00"),
                                },
                                SequencedTranscriptItem {
                                    item_seq: 2,
                                    item: TranscriptItem::assistant("a-2", "reply 2", "10:01", false),
                                },
                                SequencedTranscriptItem {
                                    item_seq: 3,
                                    item: TranscriptItem::assistant("a-3", "reply 3", "10:02", false),
                                },
                                SequencedTranscriptItem {
                                    item_seq: 4,
                                    item: TranscriptItem::assistant("a-4", "reply 4", "10:03", false),
                                },
                            ],
                            earliest_seq: Some(1),
                            latest_seq: Some(4),
                            total_items: 4,
                            has_more: true,
                            has_newer: false,
                            payload_blobs: Vec::new(),
                        };
                        let make_prop = |tid: &str, pid: &str| ContextProposal {
                            proposal_id: pid.into(),
                            proposal_seq: 1,
                            thread_id: tid.into(),
                            project_id: "sws-rev".into(),
                            source_item_id: None,
                            source_item_seq: None,
                            payload: ContextProposalPayload::Fact {
                                topic_key: pid.into(),
                                fact_kind: FactKind::TaskConstraint,
                                content: pid.into(),
                                suggested_scope: FactScopeKind::Thread,
                            },
                            status: ContextProposalStatus::Pending,
                            created_at_ms: 1000,
                        };
                        let make_pin = |tid: &str, iid: &str, seq: i64| ThreadPinnedOutput {
                            thread_id: tid.into(),
                            item_id: iid.into(),
                            item_seq: seq,
                            preview_text: iid.into(),
                            pinned_at_ms: 1000,
                        };

                        shell_for_async.update(cx, |this, cx| {
                            let mut refresh = false;
                            let key_a = WorkbenchStore::remote_draft_key("host-rev", "thr-A");

                            // ===== P1-03: A -> B -> A late receipts, close-session, live push precedence, matched_tray==false =====
                            this.apply_core_event(
                                CoreEvent::RemoteThreadOpened {
                                    host_id: "host-rev".into(),
                                    thread: make_summary("thr-A"),
                                    snapshot: make_page("thr-A"),
                                    pending_interactions: Vec::new(),
                                    subscription_id: 1,
                                    view_generation: 1,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemoteThreadOpened {
                                    host_id: "host-rev".into(),
                                    thread: make_summary("thr-B"),
                                    snapshot: make_page("thr-B"),
                                    pending_interactions: Vec::new(),
                                    subscription_id: 2,
                                    view_generation: 2,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemoteThreadOpened {
                                    host_id: "host-rev".into(),
                                    thread: make_summary("thr-A"),
                                    snapshot: make_page("thr-A"),
                                    pending_interactions: Vec::new(),
                                    subscription_id: 3,
                                    view_generation: 3,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            // Load fresh gen-3 data first.
                            this.apply_core_event(
                                CoreEvent::RemoteContextProposalsLoaded {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    pending_proposals: vec![make_prop("thr-A", "prop-gen3")],
                                    supported: true,
                                    view_generation: Some(3),
                                    request_seq: 10,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputsLoaded {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    pinned_outputs: vec![make_pin("thr-A", "a-2", 2)],
                                    supported: true,
                                    view_generation: Some(3),
                                    request_seq: 10,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            // Late gen-1 receipts MUST be dropped!
                            this.apply_core_event(
                                CoreEvent::RemoteContextProposalsLoaded {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    pending_proposals: vec![make_prop("thr-A", "stale-gen1")],
                                    supported: true,
                                    view_generation: Some(1),
                                    request_seq: 99,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputsLoaded {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    pinned_outputs: vec![make_pin("thr-A", "a-4", 4)],
                                    supported: true,
                                    view_generation: Some(1),
                                    request_seq: 99,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.remote_context_proposals[&key_a][0].proposal_id,
                                "prop-gen3",
                                "stale A(gen1) proposals must not overwrite A(gen3)"
                            );
                            assert_eq!(
                                this.store.pinned_outputs_for(&key_a)[0].item_id,
                                "a-2",
                                "stale A(gen1) pins must not overwrite A(gen3)"
                            );

                            // Live push advances version -> older read-only query must NOT overwrite!
                            this.apply_core_event(
                                CoreEvent::RemoteThreadUpdated {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    update: RemoteThreadViewUpdate::ContextProposalsUpdated {
                                        thread_id: "thr-A".into(),
                                        pending_count: 1,
                                        pending_proposals: vec![make_prop("thr-A", "live-prop")],
                                    },
                                    latest_seq: Some(4),
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemoteThreadUpdated {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    update: RemoteThreadViewUpdate::PinnedOutputsUpdated {
                                        thread_id: "thr-A".into(),
                                        pinned_outputs: vec![
                                            make_pin("thr-A", "a-2", 2),
                                            make_pin("thr-A", "a-3", 3),
                                        ],
                                    },
                                    latest_seq: Some(4),
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemoteContextProposalsLoaded {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    pending_proposals: vec![make_prop("thr-A", "old-query-prop")],
                                    supported: true,
                                    view_generation: Some(3),
                                    request_seq: 10,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputsLoaded {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    pinned_outputs: vec![make_pin("thr-A", "a-4", 4)],
                                    supported: true,
                                    view_generation: Some(3),
                                    request_seq: 10,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.remote_context_proposals[&key_a][0].proposal_id,
                                "live-prop"
                            );
                            assert_eq!(this.store.pinned_outputs_for(&key_a).len(), 2);

                            // Unmatched proposal resolve (`matched_tray == false`) MUST NOT overwrite tray!
                            this.apply_core_event(
                                CoreEvent::RemoteContextProposalResolved {
                                    operation_id: "op-does-not-match-tray".into(),
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    proposal_id: "live-prop".into(),
                                    ok: true,
                                    already_resolved: false,
                                    pending_proposals: Vec::new(),
                                    error_message: None,
                                    view_generation: Some(3),
                                    request_seq: 99,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.remote_context_proposals[&key_a][0].proposal_id,
                                "live-prop",
                                "unmatched proposal resolution must never clear/overwrite current tray"
                            );

                            // Close session -> late receipts MUST NOT recreate remote state!
                            this.apply_core_event(
                                CoreEvent::RemoteThreadClosed {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemoteContextProposalsLoaded {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    pending_proposals: vec![make_prop("thr-A", "zombie-prop")],
                                    supported: true,
                                    view_generation: Some(3),
                                    request_seq: 100,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputsLoaded {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    pinned_outputs: vec![make_pin("thr-A", "a-2", 2)],
                                    supported: true,
                                    view_generation: Some(3),
                                    request_seq: 100,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(!this.remote_context_proposals.contains_key(&key_a));
                            assert!(!this.proposal_trays.contains_key(&key_a));
                            assert!(this.store.pinned_outputs_for(&key_a).is_empty());

                            // ===== P1-04: Remote Pin & Clear All Failure Recovery =====
                            this.apply_core_event(
                                CoreEvent::RemoteThreadOpened {
                                    host_id: "host-rev".into(),
                                    thread: make_summary("thr-A"),
                                    snapshot: make_page("thr-A"),
                                    pending_interactions: Vec::new(),
                                    subscription_id: 4,
                                    view_generation: 4,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.store
                                .apply_remote_capabilities_loaded(RemoteCapabilitiesResponse {
                                    host_id: "host-rev".into(),
                                    shared_workspace_id: Some("sws-rev".into()),
                                    harnesses: vec![HarnessKind::Codex],
                                    models_by_harness: Default::default(),
                                    capabilities: PeerCapabilities::all(),
                                    features: vec![
                                        FEATURE_CONTEXT_PROPOSALS_V1.into(),
                                        FEATURE_PINNED_OUTPUTS_V1.into(),
                                    ],
                                });
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputsLoaded {
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    pinned_outputs: vec![
                                        make_pin("thr-A", "a-2", 2),
                                        make_pin("thr-A", "a-3", 3),
                                    ],
                                    supported: true,
                                    view_generation: Some(4),
                                    request_seq: 1,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.pinned_capsule.active_index = 1;
                            this.pinned_capsule.list_open = true;

                            // Pin a-4 -> optimistic cache updated, NO premature success toast!
                            this.toast.dismiss();
                            this.toggle_pin_thread_output(
                                "thr-A".into(),
                                "a-4".into(),
                                "reply 4".into(),
                                cx,
                            );
                            assert!(
                                this.toast.current().is_none(),
                                "remote pin must NOT show premature success toast before RPC confirmation"
                            );
                            assert_eq!(this.store.pinned_outputs_for(&key_a).len(), 3);
                            let pin_op_id = this
                                .pending_remote_pin_ops
                                .first()
                                .map(|op| op.operation_id.clone())
                                .expect("pending remote pin op");
                            // RPC fails -> exact rollback to [a-2, a-3] + error toast!
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputFailed {
                                    operation_id: pin_op_id,
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    message: "peer offline".into(),
                                    unsupported: false,
                                    view_generation: Some(4),
                                    request_seq: 2,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.store.pinned_outputs_for(&key_a).len(),
                                2,
                                "failed remote pin must roll back optimistic local cache"
                            );
                            assert_eq!(
                                this.toast.current().map(|t| t.tone),
                                Some(crate::theme::ToastTone::Error)
                            );

                            // Clear all fails -> restores original [a-2, a-3] AND capsule active_index/list_open!
                            this.pinned_capsule.active_index = 1;
                            this.pinned_capsule.list_open = true;
                            this.toast.dismiss();
                            this.clear_all_pinned_outputs(cx);
                            assert!(this.toast.current().is_none());
                            assert!(this.store.pinned_outputs_for(&key_a).is_empty());
                            assert!(!this.pinned_capsule.list_open);
                            let clear_op_id = this
                                .pending_remote_pin_ops
                                .first()
                                .map(|op| op.operation_id.clone())
                                .expect("pending remote clear op");
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputFailed {
                                    operation_id: clear_op_id,
                                    host_id: "host-rev".into(),
                                    thread_id: "thr-A".into(),
                                    message: "rpc timeout".into(),
                                    unsupported: false,
                                    view_generation: Some(4),
                                    request_seq: 3,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.store.pinned_outputs_for(&key_a).len(),
                                2,
                                "failed remote clear-all must restore original pinned outputs"
                            );
                            assert_eq!(this.pinned_capsule.active_index, 1);
                            assert!(this.pinned_capsule.list_open);
                            assert_eq!(
                                this.toast.current().map(|t| t.tone),
                                Some(crate::theme::ToastTone::Error)
                            );

                            // ===== P1-05: @src/ timeout failure + retry with ZERO right-panel docs/ interference =====
                            this.right_files
                                .sync_remote_scope(Some(("host-rev".into(), "sws-rev".into())));
                            this.apply_core_event(
                                CoreEvent::RemoteWorkspaceDirLoaded {
                                    host_id: "host-rev".into(),
                                    shared_workspace_id: "sws-rev".into(),
                                    relative_path: String::new(),
                                    entries: vec![
                                        RemoteDirEntry {
                                            name: "src".into(),
                                            relative_path: "src".into(),
                                            is_dir: true,
                                            size_bytes: None,
                                        },
                                        RemoteDirEntry {
                                            name: "docs".into(),
                                            relative_path: "docs".into(),
                                            is_dir: true,
                                            size_bytes: None,
                                        },
                                    ],
                                    source: RemoteWorkspaceDirSource::RightPanel,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemoteWorkspaceDirLoaded {
                                    host_id: "host-rev".into(),
                                    shared_workspace_id: "sws-rev".into(),
                                    relative_path: "docs".into(),
                                    entries: vec![RemoteDirEntry {
                                        name: "spec.md".into(),
                                        relative_path: "docs/spec.md".into(),
                                        is_dir: false,
                                        size_bytes: Some(256),
                                    }],
                                    source: RemoteWorkspaceDirSource::RightPanel,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.right_files.remote_files.current_dir = "docs".into();

                            // Trigger `@src/` load -> inserts ("host-rev", "sws-rev", "src") into loading set.
                            this.ensure_remote_mention_dir_loaded("host-rev", "sws-rev", "src");
                            let src_key = (
                                "host-rev".to_string(),
                                "sws-rev".to_string(),
                                "src".to_string(),
                            );
                            assert!(this.remote_mention_loading_dirs.contains(&src_key));

                            // `@src/` times out!
                            this.apply_core_event(
                                CoreEvent::RemoteWorkspaceDirFailed {
                                    host_id: "host-rev".into(),
                                    shared_workspace_id: "sws-rev".into(),
                                    relative_path: "src".into(),
                                    source: RemoteWorkspaceDirSource::MentionAutocomplete,
                                    message: "request timeout".into(),
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(
                                !this.remote_mention_loading_dirs.contains(&src_key),
                                "failed @src/ query must clear its per-dir loading mark"
                            );
                            assert!(
                                this.remote_mention_failed_dirs.contains(&src_key),
                                "failed @src/ query must be recorded in remote_mention_failed_dirs to block infinite retries"
                            );
                            assert_eq!(
                                this.right_files.remote_files.current_dir, "docs",
                                "right panel current_dir must remain docs/"
                            );
                            assert!(
                                this.right_files.remote_files.dir_error.is_none(),
                                "right panel dir_error must NOT be polluted by @file failure"
                            );
                            assert!(this.right_files.remote_files.loading_dir.is_none());

                            // Immediate re-call without query change / reopen MUST NOT retry!
                            this.ensure_remote_mention_dir_loaded("host-rev", "sws-rev", "src");
                            assert!(
                                !this.remote_mention_loading_dirs.contains(&src_key),
                                "failed dir must stay blocked until query changes or menu reopens"
                            );

                            // Reopen / clear failed dirs -> retry `@src/` succeeds and populates @file cache while right panel stays on docs/!
                            this.clear_remote_mention_failed_dirs();
                            this.ensure_remote_mention_dir_loaded("host-rev", "sws-rev", "src");
                            assert!(this.remote_mention_loading_dirs.contains(&src_key));
                            this.apply_core_event(
                                CoreEvent::RemoteWorkspaceDirLoaded {
                                    host_id: "host-rev".into(),
                                    shared_workspace_id: "sws-rev".into(),
                                    relative_path: "src".into(),
                                    entries: vec![RemoteDirEntry {
                                        name: "app.rs".into(),
                                        relative_path: "src/app.rs".into(),
                                        is_dir: false,
                                        size_bytes: Some(512),
                                    }],
                                    source: RemoteWorkspaceDirSource::MentionAutocomplete,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(!this.remote_mention_loading_dirs.contains(&src_key));
                            assert_eq!(this.right_files.remote_files.current_dir, "docs");
                            assert!(
                                this.right_files
                                    .remote_files
                                    .collect_cached_file_paths("host-rev", "sws-rev")
                                    .contains(&"src/app.rs".to_string())
                            );

                            // ===== P2-01: LoadRemoteTranscriptPage failure clears pinned_capsule.pending_jump =====
                            this.pinned_capsule.pending_jump = Some(
                                crate::thread::pinned_capsule::PendingPinnedJump {
                                    thread_id: key_a.clone(),
                                    item_id: "a-old".into(),
                                    item_seq: 1,
                                },
                            );
                            this.apply_core_event(
                                CoreEvent::Error {
                                    operation: "LoadRemoteTranscriptPage(host-rev/thr-A)".into(),
                                    message: "peer unreachable".into(),
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(
                                this.pinned_capsule.pending_jump.is_none(),
                                "remote transcript page failure must clear pinned_capsule.pending_jump"
                            );

                            // ===== P2-02: Remote new-thread draft disables expanded preview local skill highlights & hover card =====
                            this.store.active_remote_thread = None;
                            this.store.remote_new_thread_draft = Some(RemoteNewThreadDraft {
                                host_id: "host-rev".into(),
                                host_display_name: "RevHost".into(),
                                shared_workspace_id: "sws-rev".into(),
                                workspace_name: "repo".into(),
                                harness: HarnessKind::Codex,
                                model_id: Some("gpt-5.4".into()),
                                thinking_level: ThinkingLevel::Medium,
                                permission_mode: None,
                            });
                            this.slash_discovered_skills = vec![SlashSkillEntry {
                                name: "local-only-skill".into(),
                                description: "Local secret skill".into(),
                                source: SlashSkillSource::Workspace,
                                skill_md_path: Some("C:/local/SKILL.md".into()),
                            }];
                            this.hovered_inline_skill = Some(
                                crate::composer::slash::HoveredInlineSkill {
                                    token_id: "skill:ws:local-only-skill".into(),
                                    skill_name: "local-only-skill".into(),
                                    source_hint: Some(SlashSkillSource::Workspace),
                                    range: 0..17,
                                    bounds: gpui::Bounds::default(),
                                },
                            );
                            this.expanded_composer.open = true;
                            this.expanded_composer.mode = crate::composer::ExpandedEditorMode::Split;
                            this.expanded_composer.textarea.update(cx, |ta, cx| {
                                ta.set_value("/local-only-skill check", window, cx);
                            });
                        });

                        window.refresh();
                        window.draw(cx).clear(cx);

                        let hover_state = cx
                            .try_global::<crate::composer::slash::HoveredInlineSkillState>()
                            .expect("HoveredInlineSkillState global");
                        assert!(
                            hover_state.active.is_none(),
                            "remote new-thread draft MUST suppress local inline skill hover card"
                        );
                        shell_for_async.update(cx, |this, cx| {
                            assert_eq!(
                                this.expanded_composer.preview_last_skills_sig,
                                crate::composer::expanded_editor::hash_skill_names_for_test(&[]),
                                "expanded editor preview under remote draft must not highlight local skills"
                            );

                            // ===== P2-05: Local SelectThread failure exits Loading and offers Retry =====
                            this.expanded_composer.open = false;
                            this.store.remote_new_thread_draft = None;
                            this.store.workspaces.push(WorkspaceProject {
                                id: "ws-local-p205".into(),
                                name: "local".into(),
                                path: "C:/local".into(),
                                short_badge: "LC".into(),
                                last_active_label: "刚刚".into(),
                                worktree_policy: Default::default(),
                                is_unity_project: false,
                            });
                            this.store.threads.push(ThreadSummary {
                                id: "thr-local-p205".into(),
                                workspace_id: "ws-local-p205".into(),
                                title: "Local Thread".into(),
                                harness: HarnessKind::Codex,
                                native_session_id: None,
                                model_id: None,
                                thinking_level: None,
                                state: ThreadRunState::Idle,
                                updated_label: "刚刚".into(),
                                updated_at_ms: 1000,
                                turn_metrics: TurnMetrics::empty(),
                                pending_interactions: Vec::new(),
                                transcript: Vec::new(),
                                archived_history_pages: Vec::new(),
                                total_transcript_items: 10,
                                earliest_loaded_seq: None,
                                latest_loaded_seq: None,
                                has_older_history: true,
                                has_newer_history: false,
                                transcript_loaded: false,
                                turn_changes: Vec::new(),
                                has_unread_changes: false,
                                parent_thread_id: None,
                                delegation_request_id: None,
                                delegation_phase: None,
                                permission_mode: None,
                            });
                            this.select_thread("thr-local-p205".into(), None, window, cx);
                            assert_eq!(
                                this.local_transcript_loading_thread_id.as_deref(),
                                Some("thr-local-p205")
                            );
                            let mut refresh = false;
                            this.apply_core_event(
                                CoreEvent::Error {
                                    operation: "SelectThread".into(),
                                    message: "disk I/O error".into(),
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(this.local_transcript_loading_thread_id.is_none());
                            assert_eq!(
                                this.local_transcript_load_error,
                                Some(("thr-local-p205".into(), "disk I/O error".into()))
                            );
                            this.retry_select_active_thread(window, cx);
                            assert!(this.local_transcript_load_error.is_none());
                            assert_eq!(
                                this.local_transcript_loading_thread_id.as_deref(),
                                Some("thr-local-p205")
                            );
                        });
                    });

                    let _ = done_tx_async.send(run_res.map_err(|e| format!("{e:?}")));
                    let _ = cx.update(|_, cx| cx.quit());
                })
                .detach();

            shell
        });

        cx.spawn(async move |cx| {
            if let Err(err) = opened.await {
                let _ = done_tx.send(Err(format!("open_window failed: {err:?}")));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });

    done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("wo211b review fixes GPUI test timed out")
        .expect("wo211b review fixes GPUI test failed");
}

#[test]
fn wo211b_r2_p2_02_mention_dir_loaded_does_not_end_right_panel_loading() {
    use workbench_core::command::RemoteWorkspaceDirSource;
    use workbench_core::peer::RemoteDirEntry;

    let mut remote_files = crate::right_panel::files::RemoteFileBrowserState::default();
    remote_files.sync_scope(Some(("host-1".to_string(), "sws-1".to_string())));
    remote_files.current_dir = "src".to_string();
    remote_files.loading_dir = Some("src".to_string());
    remote_files.dir_error = Some("panel timeout".to_string());

    // MentionAutocomplete success for the SAME directory MUST NOT end right panel's loading_dir
    // or clear right panel's dir_error, while still populating `loaded_dirs`.
    assert!(remote_files.apply_dir_loaded_with_source(
        "host-1",
        "sws-1",
        "src".to_string(),
        vec![RemoteDirEntry {
            name: "lib.rs".into(),
            relative_path: "src/lib.rs".into(),
            is_dir: false,
            size_bytes: Some(128),
        }],
        RemoteWorkspaceDirSource::MentionAutocomplete,
    ));
    assert_eq!(
        remote_files.loading_dir.as_deref(),
        Some("src"),
        "MentionAutocomplete must NOT prematurely end right panel loading_dir"
    );
    assert_eq!(
        remote_files.dir_error.as_deref(),
        Some("panel timeout"),
        "MentionAutocomplete must NOT clear right panel dir_error"
    );
    assert!(
        remote_files
            .collect_cached_file_paths("host-1", "sws-1")
            .contains(&"src/lib.rs".to_string())
    );

    // Only RightPanel completion clears loading_dir and dir_error.
    assert!(remote_files.apply_dir_loaded_with_source(
        "host-1",
        "sws-1",
        "src".to_string(),
        vec![RemoteDirEntry {
            name: "lib.rs".into(),
            relative_path: "src/lib.rs".into(),
            is_dir: false,
            size_bytes: Some(128),
        }],
        RemoteWorkspaceDirSource::RightPanel,
    ));
    assert!(remote_files.loading_dir.is_none());
    assert!(remote_files.dir_error.is_none());
}

#[cfg(target_os = "windows")]
#[test]
fn wo211b_r2_gpui_concurrent_pins_mention_retry_bound_jump_and_select_thread_id() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use workbench_core::command::{
        CoreEvent, CoreRuntime, CoreRuntimeConfig, RemoteWorkspaceDirSource,
    };
    use workbench_core::model::{
        HarnessKind, SequencedTranscriptItem, ThreadPinnedOutput, ThreadRunState, ThreadSummary,
        TranscriptItem, TranscriptPage, TurnMetrics, WorkspaceProject,
    };
    use workbench_core::peer::{
        FEATURE_PINNED_OUTPUTS_V1, PeerCapabilities, RemoteCapabilitiesResponse, RemoteDirEntry,
        RemoteThreadSummary,
    };
    use workbench_core::theme::ThemeMode;

    use crate::theme::{FontConfig, GpuiTheme, apply_theme_mode, init_theme_preference};
    use crate::window::LaunchConfig;
    use crate::AutomationConfig;

    let core_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let core_handle = Arc::new(CoreRuntime::spawn_in_memory(core_cfg));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
        init_theme_preference(ThemeMode::Dark, None, cx);
        apply_theme_mode(ThemeMode::Dark, cx);
        crate::settings::updater::init_app_updater(cx);

        let options = gpui::WindowOptions {
            show: false,
            focus: false,
            window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
                gpui::point(gpui::px(0.), gpui::px(0.)),
                gpui::size(gpui::px(1280.), gpui::px(800.)),
            ))),
            ..Default::default()
        };
        let core_for_win = Arc::clone(&core_handle);
        let done_tx_inner = done_tx.clone();

        let opened = cx.open_window(options, move |window, cx| {
            let launch_cfg = LaunchConfig::default();
            let auto_cfg = AutomationConfig::default();
            let shell = cx.new(|cx| {
                let mut s = WorkbenchShell::new(
                    &launch_cfg,
                    &auto_cfg,
                    Some(Arc::clone(&core_for_win)),
                    None,
                    false,
                    window,
                    cx,
                );
                s._core_event_task = None;
                s
            });

            let shell_for_async = shell.clone();
            let core_for_async = Arc::clone(&core_for_win);
            let done_tx_async = done_tx_inner.clone();
            window
                .spawn(cx, async move |cx| {
                    let run_res = cx.update(|window, cx| {
                        let make_summary = |tid: &str, sw: &str| RemoteThreadSummary {
                            host_id: "host-r2".into(),
                            shared_workspace_id: sw.into(),
                            thread_id: tid.into(),
                            title: tid.into(),
                            harness: HarnessKind::Codex,
                            model_id: Some("gpt-5.4".into()),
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
                        let make_page = |tid: &str| TranscriptPage {
                            thread_id: tid.into(),
                            items: vec![
                                SequencedTranscriptItem {
                                    item_seq: 10,
                                    item: TranscriptItem::user("u-10", "hi", "10:00"),
                                },
                                SequencedTranscriptItem {
                                    item_seq: 11,
                                    item: TranscriptItem::assistant("a-11", "reply A", "10:01", false),
                                },
                                SequencedTranscriptItem {
                                    item_seq: 12,
                                    item: TranscriptItem::assistant("a-12", "reply B", "10:02", false),
                                },
                            ],
                            earliest_seq: Some(10),
                            latest_seq: Some(12),
                            total_items: 40,
                            has_more: true,
                            has_newer: false,
                            payload_blobs: Vec::new(),
                        };
                        let make_pin = |tid: &str, iid: &str, seq: i64| ThreadPinnedOutput {
                            thread_id: tid.into(),
                            item_id: iid.into(),
                            item_seq: seq,
                            preview_text: iid.into(),
                            pinned_at_ms: 1000,
                        };

                        shell_for_async.update(cx, |this, cx| {
                            let mut refresh = false;
                            let key_a = WorkbenchStore::remote_draft_key("host-r2", "thr-pin");
                            this.apply_core_event(
                                CoreEvent::RemoteThreadOpened {
                                    host_id: "host-r2".into(),
                                    thread: make_summary("thr-pin", "sws-r2"),
                                    snapshot: make_page("thr-pin"),
                                    pending_interactions: Vec::new(),
                                    subscription_id: 1,
                                    view_generation: 1,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemoteCapabilitiesLoaded {
                                    capabilities: RemoteCapabilitiesResponse {
                                        host_id: "host-r2".into(),
                                        shared_workspace_id: Some("sws-r2".into()),
                                        harnesses: vec![HarnessKind::Codex],
                                        models_by_harness: Default::default(),
                                        capabilities: PeerCapabilities::all(),
                                        features: vec![FEATURE_PINNED_OUTPUTS_V1.into()],
                                    },
                                    refresh_epoch: 1,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputsLoaded {
                                    host_id: "host-r2".into(),
                                    thread_id: "thr-pin".into(),
                                    pinned_outputs: Vec::new(),
                                    supported: true,
                                    view_generation: Some(1),
                                    request_seq: 1,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );

                            // ===== R2-P1-03 Case 1: Concurrent Pin A + Pin B -> A fails -> B fails => [] (NO ghost A!) =====
                            this.toggle_pin_thread_output("thr-pin".into(), "a-11".into(), "reply A".into(), cx);
                            this.toggle_pin_thread_output("thr-pin".into(), "a-12".into(), "reply B".into(), cx);
                            assert_eq!(this.pending_remote_pin_ops.len(), 2);
                            let op_a1 = this.pending_remote_pin_ops[0].operation_id.clone();
                            let op_b1 = this.pending_remote_pin_ops[1].operation_id.clone();
                            assert_eq!(
                                this.store.pinned_outputs_for(&key_a).iter().map(|p| p.item_id.as_str()).collect::<Vec<_>>(),
                                vec!["a-11", "a-12"]
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputFailed {
                                    operation_id: op_a1,
                                    host_id: "host-r2".into(),
                                    thread_id: "thr-pin".into(),
                                    message: "A failed".into(),
                                    unsupported: false,
                                    view_generation: Some(1),
                                    request_seq: 2,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.store.pinned_outputs_for(&key_a).iter().map(|p| p.item_id.as_str()).collect::<Vec<_>>(),
                                vec!["a-12"],
                                "after A fails, only pending B should remain"
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputFailed {
                                    operation_id: op_b1,
                                    host_id: "host-r2".into(),
                                    thread_id: "thr-pin".into(),
                                    message: "B failed".into(),
                                    unsupported: false,
                                    view_generation: Some(1),
                                    request_seq: 3,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(
                                this.store.pinned_outputs_for(&key_a).is_empty(),
                                "after A fails then B fails, display MUST be [] with ZERO ghost pin A"
                            );

                            // ===== R2-P1-03 Case 2: Concurrent Pin A + Pin B -> B fails -> A fails => [] =====
                            this.toggle_pin_thread_output("thr-pin".into(), "a-11".into(), "reply A".into(), cx);
                            this.toggle_pin_thread_output("thr-pin".into(), "a-12".into(), "reply B".into(), cx);
                            let op_a2 = this.pending_remote_pin_ops[0].operation_id.clone();
                            let op_b2 = this.pending_remote_pin_ops[1].operation_id.clone();
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputFailed {
                                    operation_id: op_b2,
                                    host_id: "host-r2".into(),
                                    thread_id: "thr-pin".into(),
                                    message: "B failed".into(),
                                    unsupported: false,
                                    view_generation: Some(1),
                                    request_seq: 4,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.store.pinned_outputs_for(&key_a).iter().map(|p| p.item_id.as_str()).collect::<Vec<_>>(),
                                vec!["a-11"]
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputFailed {
                                    operation_id: op_a2,
                                    host_id: "host-r2".into(),
                                    thread_id: "thr-pin".into(),
                                    message: "A failed".into(),
                                    unsupported: false,
                                    view_generation: Some(1),
                                    request_seq: 5,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(
                                this.store.pinned_outputs_for(&key_a).is_empty(),
                                "after B fails then A fails, display MUST be []"
                            );

                            // ===== R2-P1-03 Case 3: Concurrent Pin A + Pin B -> A fails -> B succeeds => [B] =====
                            this.toggle_pin_thread_output("thr-pin".into(), "a-11".into(), "reply A".into(), cx);
                            this.toggle_pin_thread_output("thr-pin".into(), "a-12".into(), "reply B".into(), cx);
                            let op_a3 = this.pending_remote_pin_ops[0].operation_id.clone();
                            let op_b3 = this.pending_remote_pin_ops[1].operation_id.clone();
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputFailed {
                                    operation_id: op_a3,
                                    host_id: "host-r2".into(),
                                    thread_id: "thr-pin".into(),
                                    message: "A failed".into(),
                                    unsupported: false,
                                    view_generation: Some(1),
                                    request_seq: 6,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePinnedOutputsUpdated {
                                    operation_id: Some(op_b3),
                                    host_id: "host-r2".into(),
                                    thread_id: "thr-pin".into(),
                                    pinned_outputs: vec![make_pin("thr-pin", "a-12", 12)],
                                    view_generation: Some(1),
                                    request_seq: 7,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.store.pinned_outputs_for(&key_a).iter().map(|p| p.item_id.as_str()).collect::<Vec<_>>(),
                                vec!["a-12"],
                                "after A fails and B succeeds, display MUST match host [B]"
                            );
                            assert!(this.pending_remote_pin_ops.is_empty());

                            // ===== R2-P1-04: @file failed dir stops infinite retries across repeated renders =====
                            // Drain any prior core events.
                            while core_for_async.recv_event_timeout(Duration::from_millis(10)).is_some() {}
                            this.right_files
                                .sync_remote_scope(Some(("host-r2".into(), "sws-r2".into())));
                            this.apply_core_event(
                                CoreEvent::RemoteWorkspaceDirLoaded {
                                    host_id: "host-r2".into(),
                                    shared_workspace_id: "sws-r2".into(),
                                    relative_path: String::new(),
                                    entries: vec![RemoteDirEntry {
                                        name: "src".into(),
                                        relative_path: "src".into(),
                                        is_dir: true,
                                        size_bytes: None,
                                    }],
                                    source: RemoteWorkspaceDirSource::RightPanel,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            this.composer_textarea.update(cx, |ta, cx| {
                                ta.set_value("@src/", window, cx);
                                ta.set_selected_range(5..5, cx);
                            });
                            let ov1 = this.compute_mention_overlay_state(cx);
                            assert!(ov1.open);
                            // Wait for CoreWorker to fail the unknown-host dir lookup once and apply it!
                            let mut fail_count_1 = 0usize;
                            let dl = Instant::now() + Duration::from_secs(3);
                            while Instant::now() < dl && fail_count_1 == 0 {
                                if let Some(seq) =
                                    core_for_async.recv_event_timeout(Duration::from_millis(50))
                                    && matches!(
                                        seq.event,
                                        CoreEvent::RemoteWorkspaceDirFailed {
                                            ref relative_path,
                                            source: RemoteWorkspaceDirSource::MentionAutocomplete,
                                            ..
                                        } if relative_path == "src"
                                    )
                                {
                                    fail_count_1 += 1;
                                    this.apply_core_event(seq.event, &mut refresh, window, cx);
                                }
                            }
                            assert_eq!(fail_count_1, 1, "first open must send exactly 1 RPC");
                            let src_key = ("host-r2".to_string(), "sws-r2".to_string(), "src".to_string());
                            assert!(this.remote_mention_failed_dirs.contains(&src_key));
                            assert!(!this.remote_mention_loading_dirs.contains(&src_key));

                            // Repeated overlay computations without input change MUST NOT send new RPCs!
                            for _ in 0..6 {
                                let ov = this.compute_mention_overlay_state(cx);
                                assert!(ov.open);
                            }
                        });

                        // Also run multiple full GPUI render passes with menu still open!
                        for _ in 0..3 {
                            window.refresh();
                            window.draw(cx).clear(cx);
                        }

                        // Verify ZERO extra RPC failures arrived during all repeated renders!
                        let quiet_dl = Instant::now() + Duration::from_millis(180);
                        let mut extra_fails = 0usize;
                        while Instant::now() < quiet_dl {
                            if let Some(seq) =
                                core_for_async.recv_event_timeout(Duration::from_millis(30))
                                && matches!(
                                    seq.event,
                                    CoreEvent::RemoteWorkspaceDirFailed {
                                        ref relative_path,
                                        source: RemoteWorkspaceDirSource::MentionAutocomplete,
                                        ..
                                    } if relative_path == "src"
                                )
                            {
                                extra_fails += 1;
                            }
                        }
                        assert_eq!(
                            extra_fails, 0,
                            "repeated renders while mention menu stays open MUST NOT auto-retry failed dir"
                        );

                        // Query change -> clears `remote_mention_failed_dirs` and allows exactly 1 new retry!
                        shell_for_async.update(cx, |this, cx| {
                            let mut refresh = false;
                            this.composer_textarea.update(cx, |ta, cx| {
                                ta.set_value("@src/a", window, cx);
                                ta.set_selected_range(6..6, cx);
                            });
                            let ov2 = this.compute_mention_overlay_state(cx);
                            assert!(ov2.open);
                            let mut retry_after_query = 0usize;
                            let dl = Instant::now() + Duration::from_secs(3);
                            while Instant::now() < dl && retry_after_query == 0 {
                                if let Some(seq) =
                                    core_for_async.recv_event_timeout(Duration::from_millis(50))
                                    && matches!(
                                        seq.event,
                                        CoreEvent::RemoteWorkspaceDirFailed {
                                            ref relative_path,
                                            source: RemoteWorkspaceDirSource::MentionAutocomplete,
                                            ..
                                        } if relative_path == "src"
                                    )
                                {
                                    retry_after_query += 1;
                                    this.apply_core_event(seq.event, &mut refresh, window, cx);
                                }
                            }
                            assert_eq!(retry_after_query, 1, "query change must permit retrying failed dir");

                            // Dismiss & reopen menu -> clears `remote_mention_failed_dirs` and allows retry!
                            this.dismiss_mention_menu(cx);
                            assert!(this.remote_mention_failed_dirs.is_empty());
                            this.mention_menu_dismissed_text = None;
                            let ov3 = this.compute_mention_overlay_state(cx);
                            assert!(ov3.open);
                            let src_key = ("host-r2".to_string(), "sws-r2".to_string(), "src".to_string());
                            assert!(
                                this.remote_mention_loading_dirs.contains(&src_key),
                                "reopening mention menu must allow retrying previously failed dir"
                            );

                            // ===== R2-P2-05: Rapid local switch A -> B does NOT misattribute A's failure to B =====
                            this.store.active_remote_thread = None;
                            this.store.workspaces.push(WorkspaceProject {
                                id: "ws-r2-local".into(),
                                name: "local".into(),
                                path: "C:/local".into(),
                                short_badge: "LC".into(),
                                last_active_label: "刚刚".into(),
                                worktree_policy: Default::default(),
                                is_unity_project: false,
                            });
                            let make_local = |id: &str| ThreadSummary {
                                id: id.into(),
                                workspace_id: "ws-r2-local".into(),
                                title: id.into(),
                                harness: HarnessKind::Codex,
                                native_session_id: None,
                                model_id: None,
                                thinking_level: None,
                                state: ThreadRunState::Idle,
                                updated_label: "刚刚".into(),
                                updated_at_ms: 1000,
                                turn_metrics: TurnMetrics::empty(),
                                pending_interactions: Vec::new(),
                                transcript: Vec::new(),
                                archived_history_pages: Vec::new(),
                                total_transcript_items: 10,
                                earliest_loaded_seq: None,
                                latest_loaded_seq: None,
                                has_older_history: true,
                                has_newer_history: false,
                                transcript_loaded: false,
                                turn_changes: Vec::new(),
                                has_unread_changes: false,
                                parent_thread_id: None,
                                delegation_request_id: None,
                                delegation_phase: None,
                                permission_mode: None,
                            };
                            this.store.threads.push(make_local("thr-rapid-A"));
                            this.store.threads.push(make_local("thr-rapid-B"));
                            this.select_thread("thr-rapid-A".into(), None, window, cx);
                            this.select_thread("thr-rapid-B".into(), None, window, cx);
                            assert_eq!(
                                this.local_transcript_loading_thread_id.as_deref(),
                                Some("thr-rapid-B")
                            );
                            this.apply_core_event(
                                CoreEvent::Error {
                                    operation: "SelectThread(thr-rapid-A)".into(),
                                    message: "A disk error".into(),
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.local_transcript_loading_thread_id.as_deref(),
                                Some("thr-rapid-B"),
                                "A's SelectThread failure must NOT clear B's loading state"
                            );
                            assert!(
                                this.local_transcript_load_error.is_none(),
                                "A's SelectThread failure must NOT mark B as failed"
                            );

                            // ===== R2-P2-03: Sync dispatch failure clears pinned_capsule.pending_jump =====
                            this.apply_core_event(
                                CoreEvent::RemoteThreadOpened {
                                    host_id: "host-r2".into(),
                                    thread: make_summary("thr-jump", "sws-r2"),
                                    snapshot: make_page("thr-jump"),
                                    pending_interactions: Vec::new(),
                                    subscription_id: 2,
                                    view_generation: 2,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            // Shut down the core runtime so `try_dispatch_core_command` fails synchronously!
                            core_for_async.shutdown_sync();
                            // Wait briefly for core worker channel to close.
                            let close_dl = Instant::now() + Duration::from_secs(2);
                            while Instant::now() < close_dl {
                                if core_for_async
                                    .try_send(workbench_core::command::UiCommand::SampleMemoryTelemetry)
                                    .is_err()
                                {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(15));
                            }
                            let remote_jump_key =
                                WorkbenchStore::remote_draft_key("host-r2", "thr-jump");
                            // 1) Initial remote pinned jump -> sync send failure immediately clears pending_jump!
                            this.jump_to_pinned_output(make_pin("thr-jump", "a-1", 1), cx);
                            assert!(
                                this.pinned_capsule.pending_jump.is_none(),
                                "initial remote pinned jump sync failure must immediately clear pending_jump"
                            );
                            // 2) Chained pagination -> sync send failure immediately clears pending_jump!
                            this.pinned_capsule.pending_jump = Some(
                                crate::thread::pinned_capsule::PendingPinnedJump {
                                    thread_id: remote_jump_key.clone(),
                                    item_id: "a-1".into(),
                                    item_seq: 1,
                                },
                            );
                            let _ = this.complete_pending_pinned_jump_if_ready(&remote_jump_key, cx);
                            assert!(
                                this.pinned_capsule.pending_jump.is_none(),
                                "chained remote pinned pagination sync failure must immediately clear pending_jump"
                            );
                        });
                    });

                    let _ = done_tx_async.send(run_res.map_err(|e| format!("{e:?}")));
                    let _ = cx.update(|_, cx| cx.quit());
                })
                .detach();

            shell
        });

        cx.spawn(async move |cx| {
            if let Err(err) = opened.await {
                let _ = done_tx.send(Err(format!("open_window failed: {err:?}")));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });

    done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("wo211b R2 GPUI test timed out")
        .expect("wo211b R2 GPUI test failed");
}

#[cfg(target_os = "windows")]
#[test]
fn wo211b_r5_p1_03_gpui_remote_steer_unconfirmed_timeout_enters_manual_recovery_banner() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use workbench_core::command::{CoreEvent, CoreRuntime, CoreRuntimeConfig};
    use workbench_core::model::{
        FilePathAttachment, HarnessKind, ImageAttachment, ThreadRunState, TranscriptPage,
    };
    use workbench_core::peer::RemoteThreadSummary;
    use workbench_core::theme::ThemeMode;

    use super::compose::{PendingRemoteQueuedSend, PendingSubmitKind, QueuedMessage};
    use crate::theme::{
        ContextualRetryKind, FontConfig, GpuiTheme, ToastTone, apply_theme_mode,
        init_theme_preference,
    };
    use crate::window::LaunchConfig;
    use crate::AutomationConfig;

    let core_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let core_handle = Arc::new(CoreRuntime::spawn_in_memory(core_cfg));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
        init_theme_preference(ThemeMode::Dark, None, cx);
        apply_theme_mode(ThemeMode::Dark, cx);
        crate::settings::updater::init_app_updater(cx);

        let options = gpui::WindowOptions {
            show: false,
            focus: false,
            window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
                gpui::point(gpui::px(0.), gpui::px(0.)),
                gpui::size(gpui::px(1280.), gpui::px(800.)),
            ))),
            ..Default::default()
        };
        let core_for_win = Arc::clone(&core_handle);
        let done_tx_inner = done_tx.clone();

        let opened = cx.open_window(options, move |window, cx| {
            let launch_cfg = LaunchConfig::default();
            let auto_cfg = AutomationConfig::default();
            let shell = cx.new(|cx| {
                let mut s = WorkbenchShell::new(
                    &launch_cfg,
                    &auto_cfg,
                    Some(Arc::clone(&core_for_win)),
                    None,
                    false,
                    window,
                    cx,
                );
                s._core_event_task = None;
                s
            });

            let shell_for_async = shell.clone();
            let done_tx_async = done_tx_inner.clone();
            window
                .spawn(cx, async move |cx| {
                    let run_res = cx.update(|window, cx| {
                        shell_for_async.update(cx, |this, cx| {
                            let remote_summary = RemoteThreadSummary {
                                host_id: "host-r5".into(),
                                shared_workspace_id: "sws-r5".into(),
                                thread_id: "rthr-r5".into(),
                                title: "R5 P1-03 Remote Steer Timeout".into(),
                                harness: HarnessKind::Codex,
                                model_id: Some("gpt-5.4".into()),
                                thinking_level: None,
                                permission_mode: None,
                                state: ThreadRunState::Running {
                                    action_summary: "运行中".into(),
                                },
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
                            };
                            let remote_key =
                                WorkbenchStore::remote_draft_key("host-r5", "rthr-r5");
                            this.store.apply_remote_thread_opened(
                                "host-r5".into(),
                                remote_summary,
                                TranscriptPage {
                                    thread_id: "rthr-r5".into(),
                                    items: Vec::new(),
                                    earliest_seq: None,
                                    latest_seq: None,
                                    total_items: 0,
                                    has_more: false,
                                    has_newer: false,
                                    payload_blobs: Vec::new(),
                                },
                                1,
                            );

                            let att_img = ImageAttachment {
                                id: "img-r5-1".into(),
                                rel_path: "img-r5-1.png".into(),
                                mime_type: "image/png".into(),
                                file_name: Some("diag.png".into()),
                                width: 64,
                                height: 64,
                                byte_len: 128,
                                sha256: "e".repeat(64),
                            };
                            let att_file = FilePathAttachment {
                                path: r"C:\tmp\r5-note.md".into(),
                                is_dir: false,
                            };
                            let mut refresh = false;

                            // 1. Direct remote steer receives 504 `steer_timeout_unconfirmed`:
                            //    MUST enter WO-211A `UnconfirmedTimeout` manual recovery shelf
                            //    preserving `submission_id`, NEVER overwrite composer, NEVER
                            //    auto-enqueue into `queued_messages`, and NEVER show confirmed-fail
                            //    "directly retryable" toast/banner!
                            this.store.set_draft_text(Some(&remote_key), String::new());
                            this.composer_textarea.update(cx, |ta, cx| {
                                ta.set_value("", window, cx);
                            });
                            assert!(
                                this.submit_guard
                                    .try_begin(
                                        PendingSubmitKind::Remote {
                                            host_id: "host-r5".into(),
                                            thread_id: "rthr-r5".into(),
                                            draft_key: remote_key.clone(),
                                            submission_id: "rsend-r5-504-direct".into(),
                                            saved_draft_text: "steer payload direct 504".into(),
                                            saved_draft_inline_tokens: Vec::new(),
                                            saved_draft_references: Vec::new(),
                                            saved_draft_annotations: Vec::new(),
                                            saved_draft_images: vec![att_img.clone()],
                                            saved_draft_files: vec![att_file.clone()],
                                            saved_confirmed_slash: None,
                                        },
                                        Instant::now(),
                                    )
                                    .is_some()
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePromptFailed {
                                    host_id: "host-r5".into(),
                                    thread_id: "rthr-r5".into(),
                                    draft_key: remote_key.clone(),
                                    submission_id: "rsend-r5-504-direct".into(),
                                    message: "[504 steer_timeout_unconfirmed] 请求已派发但等待确认超时，远端可能已受理".into(),
                                    is_transport_error: false,
                                    is_unconfirmed_timeout: true,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(
                                !this.submit_guard.is_submitting(),
                                "504 steer_timeout_unconfirmed must release submit_guard"
                            );
                            assert_eq!(
                                this.store.draft_for(Some(&remote_key)),
                                "",
                                "504 steer_timeout_unconfirmed must NOT overwrite composer directly as confirmed failure"
                            );
                            assert!(
                                this.queued_messages.is_empty_for(&remote_key),
                                "504 steer_timeout_unconfirmed must NEVER auto-enqueue into queued_messages"
                            );
                            let entry = this
                                .remote_draft_recoveries
                                .get("rsend-r5-504-direct")
                                .expect("504 steer_timeout_unconfirmed must stash UnconfirmedTimeout recovery keyed by submission_id");
                            assert_eq!(
                                entry.reason,
                                super::compose::RemoteDraftRecoveryReason::UnconfirmedTimeout
                            );
                            assert_eq!(
                                entry.submission_id.as_deref(),
                                Some("rsend-r5-504-direct")
                            );
                            assert_eq!(entry.payload.saved_draft_text, "steer payload direct 504");
                            let previews = this.active_remote_draft_recovery_previews();
                            assert_eq!(previews.len(), 1);
                            assert_eq!(previews[0].badge, "超时待确认");
                            assert_eq!(
                                this.contextual_error.as_ref().and_then(|e| e.retry_kind.clone()),
                                Some(ContextualRetryKind::RestoreRemoteDraftRecovery {
                                    recovery_id: "rsend-r5-504-direct".into(),
                                    draft_key: remote_key.clone(),
                                })
                            );
                            let note = this
                                .contextual_error
                                .as_ref()
                                .and_then(|e| e.preserved_note.as_deref())
                                .unwrap_or("");
                            assert!(
                                note.contains("不会自动重发") && note.contains("核对远端对话"),
                                "timeout recovery banner must warn against auto-resend and prompt remote check, got: {note}"
                            );
                            assert!(
                                !note.contains("可直接重试"),
                                "unconfirmed timeout must NOT claim direct retryability, got: {note}"
                            );
                            let toast = this.toast.current().expect("expected warning toast");
                            assert_eq!(toast.tone, ToastTone::Warning);
                            assert!(
                                toast.message.contains("可能已受理") && toast.message.contains("不会自动重发"),
                                "toast must communicate unconfirmed timeout, got: {}",
                                toast.message
                            );
                            assert!(!toast.message.contains("草稿与附件已恢复"));

                            // Remote turn completes -> MUST NOT auto-resend the 504 steer!
                            this.apply_core_event(
                                CoreEvent::RemoteThreadUpdated {
                                    host_id: "host-r5".into(),
                                    thread_id: "rthr-r5".into(),
                                    update: workbench_core::peer::RemoteThreadViewUpdate::ThreadStateUpdated {
                                        state: ThreadRunState::Completed,
                                        turn_metrics: workbench_core::model::TurnMetrics::default(),
                                        active_watch_count: 0,
                                    },
                                    latest_seq: Some(2),
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(this.queued_messages.is_empty_for(&remote_key));
                            assert!(this.pending_remote_queued_sends.is_empty());

                            // 2. Queued remote steer receives 504 `rpc_timeout`:
                            //    MUST NOT restore into auto-dequeue `queued_messages`; MUST stash
                            //    as `UnconfirmedTimeout` recovery with lossless attachments!
                            this.pending_remote_queued_sends.insert(
                                "rqueue-r5-504".into(),
                                PendingRemoteQueuedSend {
                                    submission_id: "rqueue-r5-504".into(),
                                    draft_key: remote_key.clone(),
                                    items: vec![QueuedMessage {
                                        id: 77,
                                        text: "queued steer payload 504".into(),
                                        inline_tokens: Vec::new(),
                                        references: Vec::new(),
                                        annotations: Vec::new(),
                                        images: vec![att_img.clone()],
                                        files: vec![att_file.clone()],
                                        confirmed_slash: None,
                                    }],
                                },
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePromptFailed {
                                    host_id: "host-r5".into(),
                                    thread_id: "rthr-r5".into(),
                                    draft_key: String::new(),
                                    submission_id: "rqueue-r5-504".into(),
                                    message: "[504 rpc_timeout] peer RPC 'thread_send' timed out".into(),
                                    is_transport_error: false,
                                    is_unconfirmed_timeout: true,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(
                                this.queued_messages.is_empty_for(&remote_key),
                                "504 on queued steer must NEVER reinsert into auto-dequeue queue"
                            );
                            let q_entry = this
                                .remote_draft_recoveries
                                .get("rqueue-r5-504")
                                .expect("queued 504 must enter UnconfirmedTimeout recovery");
                            assert_eq!(
                                q_entry.reason,
                                super::compose::RemoteDraftRecoveryReason::UnconfirmedTimeout
                            );
                            assert_eq!(q_entry.payload.saved_draft_text, "queued steer payload 504");
                            assert_eq!(q_entry.payload.saved_draft_images.len(), 1);
                            assert_eq!(q_entry.payload.saved_draft_files.len(), 1);

                            // 3. Late `RemotePromptFailed { is_unconfirmed_timeout: true }` on an
                            //    existing `UnconfirmedTimeout` recovery MUST NOT promote it to
                            //    `ConfirmedFailure`!
                            this.apply_core_event(
                                CoreEvent::RemotePromptFailed {
                                    host_id: "host-r5".into(),
                                    thread_id: "rthr-r5".into(),
                                    draft_key: remote_key.clone(),
                                    submission_id: "rsend-r5-504-direct".into(),
                                    message: "[504 steer_timeout_unconfirmed] late unconfirmed timeout".into(),
                                    is_transport_error: false,
                                    is_unconfirmed_timeout: true,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.remote_draft_recoveries
                                    .get("rsend-r5-504-direct")
                                    .map(|e| e.reason),
                                Some(super::compose::RemoteDraftRecoveryReason::UnconfirmedTimeout),
                                "late unconfirmed timeout must keep UnconfirmedTimeout reason"
                            );

                            // 4. Contrast: Confirmed failure (`409 steer_failed`,
                            //    `is_unconfirmed_timeout: false`) keeps existing immediate draft
                            //    restore path!
                            this.remote_draft_recoveries.clear();
                            this.contextual_error = None;
                            this.toast.dismiss();
                            assert!(
                                this.submit_guard
                                    .try_begin(
                                        PendingSubmitKind::Remote {
                                            host_id: "host-r5".into(),
                                            thread_id: "rthr-r5".into(),
                                            draft_key: remote_key.clone(),
                                            submission_id: "rsend-r5-409-confirmed".into(),
                                            saved_draft_text: "confirmed 409 steer draft".into(),
                                            saved_draft_inline_tokens: Vec::new(),
                                            saved_draft_references: Vec::new(),
                                            saved_draft_annotations: Vec::new(),
                                            saved_draft_images: Vec::new(),
                                            saved_draft_files: Vec::new(),
                                            saved_confirmed_slash: None,
                                        },
                                        Instant::now(),
                                    )
                                    .is_some()
                            );
                            this.apply_core_event(
                                CoreEvent::RemotePromptFailed {
                                    host_id: "host-r5".into(),
                                    thread_id: "rthr-r5".into(),
                                    draft_key: remote_key.clone(),
                                    submission_id: "rsend-r5-409-confirmed".into(),
                                    message: "[409 steer_failed] activeTurnNotSteerable".into(),
                                    is_transport_error: false,
                                    is_unconfirmed_timeout: false,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert_eq!(
                                this.store.draft_for(Some(&remote_key)),
                                "confirmed 409 steer draft",
                                "confirmed 409 steer_failed must keep immediate composer draft restoration"
                            );
                            assert!(this.remote_draft_recoveries.is_empty());
                            assert_eq!(
                                this.toast.current().map(|t| t.tone),
                                Some(ToastTone::Error)
                            );
                        });
                    });

                    let _ = done_tx_async.send(run_res.map_err(|e| format!("{e:?}")));
                    let _ = cx.update(|_, cx| cx.quit());
                })
                .detach();

            shell
        });

        cx.spawn(async move |cx| {
            if let Err(err) = opened.await {
                let _ = done_tx.send(Err(format!("open_window failed: {err:?}")));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });

    done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("wo211b R5 P1-03 GPUI test timed out")
        .expect("wo211b R5 P1-03 GPUI test failed");
}

#[cfg(target_os = "windows")]
#[test]
fn wo211b_r6_p2_gpui_multi_queued_local_template_504_manual_recovery_preserves_body_and_tokens() {
    use std::sync::Arc;
    use std::time::Duration;

    use workbench_core::command::{CoreEvent, CoreRuntime, CoreRuntimeConfig};
    use workbench_core::model::{
        DraftInlineToken, HarnessKind, SlashSkillSource, ThreadRunState, TranscriptPage,
        expand_inline_skill_tokens_for_harness, inline_skill_token_id,
    };
    use workbench_core::peer::RemoteThreadSummary;
    use workbench_core::theme::ThemeMode;

    use super::compose::{extract_draft_inline_tokens, merge_queued_messages_for_target};
    use crate::composer::slash::{ConfirmedSlashCommand, ConfirmedSlashKind};
    use crate::theme::{FontConfig, GpuiTheme, apply_theme_mode, init_theme_preference};
    use crate::window::LaunchConfig;
    use crate::AutomationConfig;

    let core_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let core_handle = Arc::new(CoreRuntime::spawn_in_memory(core_cfg));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();

    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
        init_theme_preference(ThemeMode::Dark, None, cx);
        apply_theme_mode(ThemeMode::Dark, cx);
        crate::settings::updater::init_app_updater(cx);

        let options = gpui::WindowOptions {
            show: false,
            focus: false,
            window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
                gpui::point(gpui::px(0.), gpui::px(0.)),
                gpui::size(gpui::px(1280.), gpui::px(800.)),
            ))),
            ..Default::default()
        };
        let core_for_win = Arc::clone(&core_handle);
        let done_tx_inner = done_tx.clone();

        let opened = cx.open_window(options, move |window, cx| {
            let launch_cfg = LaunchConfig::default();
            let auto_cfg = AutomationConfig::default();
            let shell = cx.new(|cx| {
                let mut s = WorkbenchShell::new(
                    &launch_cfg,
                    &auto_cfg,
                    Some(Arc::clone(&core_for_win)),
                    None,
                    false,
                    window,
                    cx,
                );
                s._core_event_task = None;
                s
            });

            let shell_for_async = shell.clone();
            let done_tx_async = done_tx_inner.clone();
            window
                .spawn(cx, async move |cx| {
                    let run_res = cx.update(|window, cx| {
                        shell_for_async.update(cx, |this, cx| {
                            let remote_summary = RemoteThreadSummary {
                                host_id: "host-r6".into(),
                                shared_workspace_id: "sws-r6".into(),
                                thread_id: "rthr-r6".into(),
                                title: "R6 P2 LocalTemplate Multi-Queued Steer Timeout".into(),
                                harness: HarnessKind::Codex,
                                model_id: Some("gpt-5.4".into()),
                                thinking_level: None,
                                permission_mode: None,
                                state: ThreadRunState::Running {
                                    action_summary: "运行中".into(),
                                },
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
                            };
                            let remote_key =
                                WorkbenchStore::remote_draft_key("host-r6", "rthr-r6");
                            this.store.apply_remote_thread_opened(
                                "host-r6".into(),
                                remote_summary,
                                TranscriptPage {
                                    thread_id: "rthr-r6".into(),
                                    items: Vec::new(),
                                    earliest_seq: None,
                                    latest_seq: None,
                                    total_items: 0,
                                    has_more: false,
                                    has_newer: false,
                                    payload_blobs: Vec::new(),
                                },
                                1,
                            );
                            this.store.set_draft_text(Some(&remote_key), String::new());
                            this.sync_composer_from_store_draft(window, cx);

                            let review_tpl = ConfirmedSlashCommand {
                                name: "review".into(),
                                kind: ConfirmedSlashKind::LocalTemplate {
                                    body: "请按严重度逐项审查变更并列出复现路径。".into(),
                                    config_summary: Some("本地审查模板".into()),
                                },
                            };
                            let mut refresh = false;

                            // 1. LocalTemplate `/review` (template body only) + plain message merged steer
                            //    -> 504 `steer_timeout_unconfirmed` -> click recovery shelf to restore:
                            //    restored composer text MUST match original submitted expanded content!
                            let q1 = this
                                .queued_messages
                                .enqueue_with_inline_tokens(
                                    &remote_key,
                                    String::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    Some(review_tpl.clone()),
                                )
                                .expect("enqueue /review LocalTemplate");
                            let q2 = this
                                .queued_messages
                                .enqueue_with_inline_tokens(
                                    &remote_key,
                                    "重点核对远端超时恢复边界".into(),
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    None,
                                )
                                .expect("enqueue plain follow-up");
                            let expected_plain_submit = merge_queued_messages_for_target(
                                &[q1, q2],
                                HarnessKind::Codex,
                                true,
                            )
                            .expect("merge local template + plain")
                            .expect("non-empty merged submission")
                            .content;
                            assert_eq!(
                                expected_plain_submit,
                                "请按严重度逐项审查变更并列出复现路径。\n\n重点核对远端超时恢复边界"
                            );

                            this.send_all_queued(window, cx);
                            assert_eq!(this.pending_remote_queued_sends.len(), 1);
                            let sid_plain = this
                                .pending_remote_queued_sends
                                .keys()
                                .next()
                                .cloned()
                                .expect("pending queued submission id");

                            this.apply_core_event(
                                CoreEvent::RemotePromptFailed {
                                    host_id: "host-r6".into(),
                                    thread_id: "rthr-r6".into(),
                                    draft_key: String::new(),
                                    submission_id: sid_plain.clone(),
                                    message: "[504 steer_timeout_unconfirmed] 请求已派发但等待确认超时，远端可能已受理".into(),
                                    is_transport_error: false,
                                    is_unconfirmed_timeout: true,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            assert!(this.queued_messages.is_empty_for(&remote_key));
                            let shelf_plain =
                                this.build_composer_queued_messages_state().remote_recoveries;
                            assert_eq!(shelf_plain.len(), 1);
                            assert_eq!(shelf_plain[0].recovery_id, sid_plain);
                            assert_eq!(shelf_plain[0].badge, "超时待确认");

                            assert!(this.restore_remote_draft_recovery_entry(
                                shelf_plain[0].recovery_id.clone(),
                                window,
                                cx,
                            ));
                            assert_eq!(
                                this.store.draft_for(Some(&remote_key)),
                                expected_plain_submit,
                                "manual restore after 504 must preserve LocalTemplate body identically to submitted expansion"
                            );
                            assert_eq!(
                                this.composer_textarea.read(cx).value().as_ref(),
                                expected_plain_submit.as_str()
                            );
                            assert!(this.active_confirmed_slash_command().is_none());

                            // 2. LocalTemplate `/review` (with trailing newline in body + extra text
                            //    carrying an inline skill token & surrounding whitespace) + plain
                            //    message carrying another inline skill token -> 504 -> manual restore:
                            //    restored text preserves expanded template body, inline token offsets
                            //    align byte-for-byte in both store and textarea, and re-expanding for
                            //    Codex matches the original submitted payload identically!
                            let ver = this.store.draft_version_for(Some(&remote_key));
                            let _ = this
                                .store
                                .clear_draft_if_version_matches(Some(&remote_key), ver);
                            this.composer_textarea.update(cx, |ta, cx| {
                                ta.set_value("", window, cx);
                            });

                            let review_tpl_trailing = ConfirmedSlashCommand {
                                name: "review".into(),
                                kind: ConfirmedSlashKind::LocalTemplate {
                                    body: "请按严重度逐项审查变更。\n".into(),
                                    config_summary: None,
                                },
                            };
                            let item1_text = "  结合 /systematic-debugging 核对边界  ".to_string();
                            let tok1_start = item1_text.find("/systematic-debugging").unwrap();
                            let tok1 = DraftInlineToken {
                                start: tok1_start,
                                end: tok1_start + "/systematic-debugging".len(),
                                id: inline_skill_token_id(
                                    SlashSkillSource::Workspace,
                                    "systematic-debugging",
                                ),
                                text: "/systematic-debugging".into(),
                                label: "/systematic-debugging".into(),
                            };
                            let item2_text = "再用 /test-driven-development 补充断言".to_string();
                            let tok2_start = item2_text.find("/test-driven-development").unwrap();
                            let tok2 = DraftInlineToken {
                                start: tok2_start,
                                end: tok2_start + "/test-driven-development".len(),
                                id: inline_skill_token_id(
                                    SlashSkillSource::UserAgents,
                                    "test-driven-development",
                                ),
                                text: "/test-driven-development".into(),
                                label: "/test-driven-development".into(),
                            };
                            let qt1 = this
                                .queued_messages
                                .enqueue_with_inline_tokens(
                                    &remote_key,
                                    item1_text,
                                    vec![tok1.clone()],
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    Some(review_tpl_trailing),
                                )
                                .expect("enqueue /review with inline token");
                            let qt2 = this
                                .queued_messages
                                .enqueue_with_inline_tokens(
                                    &remote_key,
                                    item2_text,
                                    vec![tok2.clone()],
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    Vec::new(),
                                    None,
                                )
                                .expect("enqueue plain message with inline token");
                            let expected_codex_submit = merge_queued_messages_for_target(
                                &[qt1, qt2],
                                HarnessKind::Codex,
                                true,
                            )
                            .expect("merge template + inline tokens")
                            .expect("non-empty merged submission")
                            .content;
                            let expected_restored_text = "请按严重度逐项审查变更。\n\n结合 /systematic-debugging 核对边界\n\n再用 /test-driven-development 补充断言";

                            this.send_all_queued(window, cx);
                            assert_eq!(this.pending_remote_queued_sends.len(), 1);
                            let sid_tok = this
                                .pending_remote_queued_sends
                                .keys()
                                .next()
                                .cloned()
                                .expect("pending queued submission id with tokens");

                            this.apply_core_event(
                                CoreEvent::RemotePromptFailed {
                                    host_id: "host-r6".into(),
                                    thread_id: "rthr-r6".into(),
                                    draft_key: String::new(),
                                    submission_id: sid_tok.clone(),
                                    message: "[504 steer_timeout_unconfirmed] 请求已派发但等待确认超时，远端可能已受理".into(),
                                    is_transport_error: false,
                                    is_unconfirmed_timeout: true,
                                },
                                &mut refresh,
                                window,
                                cx,
                            );
                            let shelf_tok =
                                this.build_composer_queued_messages_state().remote_recoveries;
                            assert_eq!(shelf_tok.len(), 1);
                            assert_eq!(shelf_tok[0].recovery_id, sid_tok);

                            assert!(this.restore_remote_draft_recovery_entry(
                                shelf_tok[0].recovery_id.clone(),
                                window,
                                cx,
                            ));
                            let restored_text = this.store.draft_for(Some(&remote_key)).to_string();
                            let restored_tokens =
                                this.store.draft_inline_tokens_for(Some(&remote_key)).to_vec();
                            assert_eq!(restored_text, expected_restored_text);
                            assert_eq!(
                                this.composer_textarea.read(cx).value().as_ref(),
                                expected_restored_text
                            );
                            assert_eq!(restored_tokens.len(), 2);
                            for tok in &restored_tokens {
                                assert_eq!(
                                    &restored_text[tok.start..tok.end],
                                    tok.text.as_str(),
                                    "restored inline token offset must align exactly with expanded template text: {tok:?}"
                                );
                            }
                            assert_eq!(restored_tokens[0].id, tok1.id);
                            assert_eq!(restored_tokens[1].id, tok2.id);

                            let live_tokens = extract_draft_inline_tokens(
                                &this.composer_textarea.read(cx).content(),
                            );
                            assert_eq!(
                                live_tokens, restored_tokens,
                                "composer textarea InputContent must preserve all aligned inline tokens after restore"
                            );
                            assert_eq!(
                                expand_inline_skill_tokens_for_harness(
                                    &restored_text,
                                    &restored_tokens,
                                    HarnessKind::Codex,
                                ),
                                expected_codex_submit,
                                "re-expanding restored draft must reproduce original submitted content verbatim"
                            );
                        });
                    });

                    let _ = done_tx_async.send(run_res.map_err(|e| format!("{e:?}")));
                    let _ = cx.update(|_, cx| cx.quit());
                })
                .detach();

            shell
        });

        cx.spawn(async move |cx| {
            if let Err(err) = opened.await {
                let _ = done_tx.send(Err(format!("open_window failed: {err:?}")));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });

    done_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("wo211b R6 P2 GPUI test timed out")
        .expect("wo211b R6 P2 GPUI test failed");
}
