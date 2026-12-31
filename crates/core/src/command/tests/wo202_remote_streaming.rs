use super::super::*;
use super::prediction::user_turn;
use crate::model::{ActiveRemoteThreadState, StreamApplyResult};
use crate::peer::runtime::compute_resync_after_seq;
use crate::peer::{
    ActiveRemoteThreadView, RemoteThreadSummary, RemoteThreadViewUpdate,
    SubscribeThreadViewResponse, matches_remote_thread_view_filter,
};

fn make_remote_views(
    worker: &CoreWorker,
    thread: &ThreadSummary,
) -> (ActiveRemoteThreadView, ActiveRemoteThreadState) {
    let snapshot = worker.db.load_transcript_tail(&thread.id, 20).unwrap();
    let summary = RemoteThreadSummary::from_local_summary("host", "space", thread);
    let peer_view = ActiveRemoteThreadView::from_subscribe_response(SubscribeThreadViewResponse {
        host_id: "host".into(),
        subscription_id: 1,
        thread: summary.clone(),
        snapshot: snapshot.clone(),
        pending_interactions: Vec::new(),
    });
    let ui_state = ActiveRemoteThreadState::from_opened(
        "host".into(),
        "Host".into(),
        summary,
        snapshot,
        1,
    );
    (peer_view, ui_state)
}

fn apply_core_events_to_remote(
    thread_id: &str,
    events: &[SequencedEvent],
    peer_view: &mut ActiveRemoteThreadView,
    ui_state: &mut ActiveRemoteThreadState,
) -> Vec<&'static str> {
    let mut kinds = Vec::new();
    for seq in events {
        if !matches_remote_thread_view_filter(thread_id, "peer", seq) {
            continue;
        }
        let update = match &seq.event {
            CoreEvent::TranscriptItemUpserted { item, .. } => {
                kinds.push("upsert");
                Some(RemoteThreadViewUpdate::TranscriptItemUpserted {
                    item: Box::new(item.clone()),
                })
            }
            CoreEvent::StreamTextDelta { item_id, delta, .. } => {
                kinds.push("text_delta");
                Some(RemoteThreadViewUpdate::StreamTextDelta {
                    item_id: item_id.clone(),
                    delta: delta.clone(),
                })
            }
            CoreEvent::ReasoningDelta {
                item_id,
                delta,
                is_summary,
                ..
            } => {
                kinds.push("reasoning_delta");
                Some(RemoteThreadViewUpdate::ReasoningDelta {
                    item_id: item_id.clone(),
                    delta: delta.clone(),
                    is_summary: *is_summary,
                })
            }
            CoreEvent::ThreadStateUpdated {
                state,
                turn_metrics,
                ..
            } => {
                kinds.push("state");
                Some(RemoteThreadViewUpdate::ThreadStateUpdated {
                    state: state.clone(),
                    turn_metrics: turn_metrics.clone(),
                    active_watch_count: 0,
                })
            }
            _ => None,
        };
        if let Some(upd) = update {
            peer_view.apply_update(&upd);
            let _ = ui_state.apply_update(&upd);
        }
    }
    kinds
}

#[test]
fn wo202_agy_first_visible_deltas_emit_initial_upsert_before_delta_without_duplication() {
    let (mut worker, thread, _, mut agy_turn, now) = user_turn(HarnessKind::Agy);
    let tid = thread.id.clone();
    agy_turn.prediction = TurnPrediction::default();
    worker.active_agy_turns.insert(tid.clone(), agy_turn);

    let (mut peer_view, mut ui_state) = make_remote_views(&worker, &thread);
    let events = CoreEventReceiver {
        subscription: worker.subscriptions.subscribe(128),
    };

    // Whitespace-only thought delta must not allocate or emit an empty thought card.
    worker.handle_agy_event(
        tid.clone(),
        AgyEvent::SessionUpdate {
            session_id: "native".into(),
            update: AgySessionUpdate::AgentThought {
                text: "   ".into(),
                message_id: None,
            },
        },
    );
    let drained = events.drain_ready();
    assert!(apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state).is_empty());
    assert_eq!(peer_view.cached_item_count(), 1);

    // First visible thought delta emits TranscriptItemUpserted (empty detail, Running) BEFORE ReasoningDelta.
    worker.handle_agy_event(
        tid.clone(),
        AgyEvent::SessionUpdate {
            session_id: "native".into(),
            update: AgySessionUpdate::AgentThought {
                text: "分析根因".into(),
                message_id: None,
            },
        },
    );
    let drained = events.drain_ready();
    let kinds = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    let upsert_pos = kinds.iter().position(|k| *k == "upsert").expect("initial thought upsert");
    let delta_pos = kinds
        .iter()
        .position(|k| *k == "reasoning_delta")
        .expect("initial reasoning delta");
    assert!(upsert_pos < delta_pos, "upsert must precede first reasoning delta: {kinds:?}");
    assert_eq!(peer_view.cached_item_count(), 2);
    let thought_seq = peer_view.items()[1].item_seq;
    assert!(matches!(
        &peer_view.items()[1].item,
        TranscriptItem::ToolCall(rec)
            if rec.status == ToolStatus::Running
                && matches!(&rec.payload, ToolPayload::Text { detail } if detail == "   分析根因")
    ));

    // Second thought delta emits ONLY ReasoningDelta (no duplicate upsert) and appends cleanly.
    worker.handle_agy_event(
        tid.clone(),
        AgyEvent::SessionUpdate {
            session_id: "native".into(),
            update: AgySessionUpdate::AgentThought {
                text: "与修复点".into(),
                message_id: None,
            },
        },
    );
    let drained = events.drain_ready();
    let kinds = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    assert!(!kinds.contains(&"upsert"));
    assert!(kinds.contains(&"reasoning_delta"));
    assert!(matches!(
        &peer_view.items()[1].item,
        TranscriptItem::ToolCall(rec)
            if matches!(&rec.payload, ToolPayload::Text { detail } if detail == "   分析根因与修复点")
    ));

    // First visible assistant text flushes thought to Succeeded, upserts streaming AssistantMessage
    // BEFORE StreamTextDelta, and updates running summary away from thinking.
    worker.handle_agy_event(
        tid.clone(),
        AgyEvent::SessionUpdate {
            session_id: "native".into(),
            update: AgySessionUpdate::AgentText {
                text: "修复方案".into(),
                message_id: Some("agy-native-1".into()),
            },
        },
    );
    let drained = events.drain_ready();
    let kinds = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    let last_upsert_pos = kinds.iter().rposition(|k| *k == "upsert").expect("assistant upsert");
    let text_delta_pos = kinds
        .iter()
        .position(|k| *k == "text_delta")
        .expect("assistant text delta");
    assert!(
        last_upsert_pos < text_delta_pos,
        "assistant upsert must precede first text delta: {kinds:?}"
    );
    assert_eq!(peer_view.cached_item_count(), 3);
    assert_eq!(peer_view.items()[1].item_seq, thought_seq);
    assert!(matches!(
        &peer_view.items()[1].item,
        TranscriptItem::ToolCall(rec) if rec.status == ToolStatus::Succeeded
    ));
    let msg_seq = peer_view.items()[2].item_seq;
    assert!(matches!(
        &peer_view.items()[2].item,
        TranscriptItem::AssistantMessage { content, is_streaming: true, .. } if content == "修复方案"
    ));
    assert_eq!(
        peer_view.summary.state,
        ThreadRunState::Running {
            action_summary: "正在生成回复…".into()
        }
    );

    // Second assistant text delta appends once without extra upsert, then flush finalizes same seq.
    worker.handle_agy_event(
        tid.clone(),
        AgyEvent::SessionUpdate {
            session_id: "native".into(),
            update: AgySessionUpdate::AgentText {
                text: "已完成".into(),
                message_id: Some("agy-native-1".into()),
            },
        },
    );
    let drained = events.drain_ready();
    let kinds = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    assert!(!kinds.contains(&"upsert"));
    assert!(matches!(
        &peer_view.items()[2].item,
        TranscriptItem::AssistantMessage { content, is_streaming: true, .. } if content == "修复方案已完成"
    ));

    worker.flush_agy_text_block(&tid, now);
    let drained = events.drain_ready();
    let _ = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    assert_eq!(peer_view.cached_item_count(), 3);
    assert_eq!(peer_view.items()[2].item_seq, msg_seq);
    assert!(matches!(
        &peer_view.items()[2].item,
        TranscriptItem::AssistantMessage { content, is_streaming: false, .. } if content == "修复方案已完成"
    ));
    assert_eq!(ui_state.thread.transcript.len(), 3);
    assert!(matches!(
        &ui_state.thread.transcript[2],
        TranscriptItem::AssistantMessage { content, is_streaming: false, .. } if content == "修复方案已完成"
    ));
}

#[test]
fn wo202_pi_first_visible_deltas_emit_initial_upsert_before_delta_without_duplication() {
    let (mut worker, thread, _, _, _) = user_turn(HarnessKind::Pi);
    let tid = thread.id.clone();
    let now_inst = Instant::now();
    worker.active_pi_turns.insert(
        tid.clone(),
        ActivePiTurn {
            turn_token: 1,
            agent_started: true,
            model_id: None,
            started_at: now_inst,
            turn_started_at: now_inst,
            first_output_at: None,
            last_turn_ttft_ms: None,
            stream_meter: StreamGenerationMeter::new(),
            last_elapsed_secs: 0,
            last_action_summary: "Pi 正在思考与执行…".into(),
            turn_metrics: TurnMetrics::empty(),
            active_message_id: None,
            prediction: TurnPrediction::default(),
            in_flight_thinking: HashMap::new(),
            in_flight_tools: HashMap::new(),
            confirmed_file_changes: Vec::new(),
            had_error: false,
        },
    );

    let (mut peer_view, mut ui_state) = make_remote_views(&worker, &thread);
    let events = CoreEventReceiver {
        subscription: worker.subscriptions.subscribe(128),
    };

    worker.handle_pi_event(
        tid.clone(),
        PiEvent::MessageStart {
            message_id: "pi-msg-1".into(),
        },
    );
    let _ = events.drain_ready();

    // First visible ThinkingDelta emits initial Running reasoning upsert before ReasoningDelta.
    worker.handle_pi_event(
        tid.clone(),
        PiEvent::ThinkingDelta {
            message_id: "pi-msg-1".into(),
            delta: "核对协议".into(),
        },
    );
    let drained = events.drain_ready();
    let kinds = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    let upsert_pos = kinds.iter().position(|k| *k == "upsert").expect("pi thinking upsert");
    let delta_pos = kinds
        .iter()
        .position(|k| *k == "reasoning_delta")
        .expect("pi reasoning delta");
    assert!(upsert_pos < delta_pos, "pi thinking upsert must precede delta: {kinds:?}");
    assert_eq!(peer_view.cached_item_count(), 2);
    let think_seq = peer_view.items()[1].item_seq;
    assert!(matches!(
        &peer_view.items()[1].item,
        TranscriptItem::ToolCall(rec)
            if rec.id == "pi-msg-1-thinking"
                && rec.status == ToolStatus::Running
                && matches!(&rec.payload, ToolPayload::Text { detail } if detail == "核对协议")
    ));

    worker.handle_pi_event(
        tid.clone(),
        PiEvent::ThinkingDelta {
            message_id: "pi-msg-1".into(),
            delta: "细节".into(),
        },
    );
    let drained = events.drain_ready();
    let kinds = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    assert!(!kinds.contains(&"upsert"));
    assert!(matches!(
        &peer_view.items()[1].item,
        TranscriptItem::ToolCall(rec)
            if matches!(&rec.payload, ToolPayload::Text { detail } if detail == "核对协议细节")
    ));

    worker.handle_pi_event(
        tid.clone(),
        PiEvent::ThinkingEnd {
            message_id: "pi-msg-1".into(),
            content: Some("核对协议细节".into()),
        },
    );
    let drained = events.drain_ready();
    let _ = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    assert_eq!(peer_view.items()[1].item_seq, think_seq);
    assert!(matches!(
        &peer_view.items()[1].item,
        TranscriptItem::ToolCall(rec) if rec.status == ToolStatus::Succeeded
    ));

    // First visible TextDelta emits initial streaming AssistantMessage upsert BEFORE StreamTextDelta
    // and updates running summary to answering.
    worker.handle_pi_event(
        tid.clone(),
        PiEvent::TextDelta {
            message_id: "pi-msg-1".into(),
            delta: "Pi ".into(),
        },
    );
    let drained = events.drain_ready();
    let kinds = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    let upsert_pos = kinds.iter().position(|k| *k == "upsert").expect("pi text upsert");
    let delta_pos = kinds
        .iter()
        .position(|k| *k == "text_delta")
        .expect("pi text delta");
    assert!(upsert_pos < delta_pos, "pi text upsert must precede delta: {kinds:?}");
    assert_eq!(peer_view.cached_item_count(), 3);
    let msg_seq = peer_view.items()[2].item_seq;
    assert!(matches!(
        &peer_view.items()[2].item,
        TranscriptItem::AssistantMessage { id, content, is_streaming: true, .. }
            if id == "pi-msg-1" && content == "Pi "
    ));
    assert_eq!(
        peer_view.summary.state,
        ThreadRunState::Running {
            action_summary: "正在生成回复…".into()
        }
    );

    worker.handle_pi_event(
        tid.clone(),
        PiEvent::TextDelta {
            message_id: "pi-msg-1".into(),
            delta: "回复正文".into(),
        },
    );
    let drained = events.drain_ready();
    let kinds = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    assert!(!kinds.contains(&"upsert"));
    assert!(matches!(
        &peer_view.items()[2].item,
        TranscriptItem::AssistantMessage { content, is_streaming: true, .. } if content == "Pi 回复正文"
    ));

    worker.handle_pi_event(
        tid.clone(),
        PiEvent::MessageEnd {
            message_id: "pi-msg-1".into(),
            stop_reason: Some("stop".into()),
            error_message: None,
            text: Some("Pi 回复正文".into()),
            thinking: None,
        },
    );
    let drained = events.drain_ready();
    let _ = apply_core_events_to_remote(&tid, &drained, &mut peer_view, &mut ui_state);
    assert_eq!(peer_view.cached_item_count(), 3);
    assert_eq!(peer_view.items()[2].item_seq, msg_seq);
    assert!(matches!(
        &peer_view.items()[2].item,
        TranscriptItem::AssistantMessage { content, is_streaming: false, .. } if content == "Pi 回复正文"
    ));
}

#[test]
fn wo202_resync_after_seq_uses_safe_one_item_overlap_and_ui_state_auto_creates_orphan_deltas() {
    assert_eq!(compute_resync_after_seq(None), None);
    assert_eq!(compute_resync_after_seq(Some(0)), Some(0));
    assert_eq!(compute_resync_after_seq(Some(1)), Some(0));
    assert_eq!(compute_resync_after_seq(Some(7)), Some(6));

    let (worker, thread, _, _, _) = user_turn(HarnessKind::Agy);
    let (_, mut ui_state) = make_remote_views(&worker, &thread);
    assert_eq!(ui_state.thread.transcript.len(), 1);
    assert_eq!(ui_state.thread.latest_loaded_seq, Some(1));

    let res = ui_state.apply_update(&RemoteThreadViewUpdate::StreamTextDelta {
        item_id: "orphan-msg".into(),
        delta: "流式首段".into(),
    });
    assert!(matches!(res, Some(StreamApplyResult::AppendedNew { index: 1 })));
    assert_eq!(ui_state.thread.latest_loaded_seq, Some(1));

    let res2 = ui_state.apply_update(&RemoteThreadViewUpdate::StreamTextDelta {
        item_id: "orphan-msg".into(),
        delta: "+尾段".into(),
    });
    assert!(matches!(
        res2,
        Some(StreamApplyResult::UpdatedExisting { index: 1 })
    ));
    assert!(matches!(
        &ui_state.thread.transcript[1],
        TranscriptItem::AssistantMessage { id, content, is_streaming: true, .. }
            if id == "orphan-msg" && content == "流式首段+尾段"
    ));

    // Final upsert replaces the provisional entry cleanly with zero duplication.
    let _ = ui_state.apply_update(&RemoteThreadViewUpdate::TranscriptItemUpserted {
        item: Box::new(SequencedTranscriptItem {
            item_seq: 2,
            item: TranscriptItem::assistant("orphan-msg", "流式首段+尾段", "刚刚", false),
        }),
    });
    assert_eq!(ui_state.thread.transcript.len(), 2);
    assert_eq!(ui_state.thread.latest_loaded_seq, Some(2));
    assert!(matches!(
        &ui_state.thread.transcript[1],
        TranscriptItem::AssistantMessage { id, content, is_streaming: false, .. }
            if id == "orphan-msg" && content == "流式首段+尾段"
    ));
}
