//! On-demand remote host thread listing, remote prompt sending, reference excerpt extraction, and view streaming.

use super::*;
use crate::peer::{
    RemoteInteractionAction, RemoteResolveInteractionParams, RemoteThreadViewUpdate,
};

impl CoreWorker {
    pub(super) fn dispatch_load_remote_host_threads(
        &mut self,
        host_id: &str,
        shared_workspace_id: Option<String>,
        search: Option<String>,
        cursor: Option<String>,
        limit: usize,
    ) {
        let host = host_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("LoadRemoteHostThreads({host})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let search_text = search.clone().unwrap_or_default();
        let sw_clone = shared_workspace_id.clone();
        let is_append = cursor.as_deref().is_some_and(|c| !c.trim().is_empty());
        if !is_append {
            self.ensure_remote_thread_index_subscription(&host);
        }
        let params = ListRemoteThreadsParams {
            shared_workspace_id,
            search,
            cursor,
            limit: Some(limit.clamp(1, 100)),
            top_level_only: None,
        };
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let connected = match connect_peer_with_fallback(&connector, &dial_target).await {
                Ok(c) => c,
                Err(err) => {
                    let _ = tx.send(WorkerAsyncResult::RemoteHostThreadsLoaded {
                        host_id: host,
                        shared_workspace_id: sw_clone,
                        search: search_text,
                        is_append,
                        shared_workspaces: None,
                        result: Err(err),
                    });
                    return;
                }
            };
            let transport = connected.transport;
            let _ = tx.send(WorkerAsyncResult::PeerTransportObserved {
                host_id: dial_target.host_id.clone(),
                transport,
            });
            let client = connected.client;
            let threads_resp = match client.list_threads(&params).await {
                Ok(resp) => resp,
                Err(err)
                    if err.status_code == 403
                        && err.code == "permission_denied"
                        && err
                            .message
                            .contains(crate::peer::PeerCapabilityKind::ListThreads.code()) =>
                {
                    // Connected mTLS host has an active grant that intentionally disables
                    // `allow_list_threads`: verify reachability via `list_shared_workspaces` +
                    // `get_capabilities` instead of misreporting it as Offline (`WO-162`).
                    if let Ok(ws_resp) = client.list_shared_workspaces().await
                        && ws_resp.host_id.trim() == host
                        && let Ok(capabilities) = client
                            .get_capabilities(&RemoteGetCapabilitiesParams {
                                shared_workspace_id: None,
                                refresh: false,
                            })
                            .await
                    {
                        let _ = tx.send(WorkerAsyncResult::PeerHostProbed {
                            host_id: host,
                            result: Ok(PeerHostProbeSuccess {
                                transport,
                                shared_workspaces: ws_resp.workspaces,
                                capabilities,
                                threads_page: None,
                            }),
                        });
                        return;
                    }
                    let _ = tx.send(WorkerAsyncResult::RemoteHostThreadsLoaded {
                        host_id: host,
                        shared_workspace_id: sw_clone,
                        search: search_text,
                        is_append,
                        shared_workspaces: None,
                        result: Err(err),
                    });
                    return;
                }
                Err(err) => {
                    let _ = tx.send(WorkerAsyncResult::RemoteHostThreadsLoaded {
                        host_id: host,
                        shared_workspace_id: sw_clone,
                        search: search_text,
                        is_append,
                        shared_workspaces: None,
                        result: Err(err),
                    });
                    return;
                }
            };

            // On head refreshes (`!is_append`), also fetch the peer's authorized shared
            // workspace list over the same mTLS session so 0-thread empty shared workspaces
            // appear in the sidebar (`WO-018`).
            let shared_workspaces = if !is_append {
                client
                    .list_shared_workspaces()
                    .await
                    .ok()
                    .map(|ws_resp| ws_resp.workspaces)
            } else {
                None
            };
            let resp_host_id = threads_resp.host_id.clone();
            let pending_interactions = threads_resp.pending_interactions.clone();
            let _ = tx.send(WorkerAsyncResult::RemoteHostThreadsLoaded {
                host_id: host,
                shared_workspace_id: sw_clone,
                search: search_text,
                is_append,
                shared_workspaces,
                result: Ok(threads_resp),
            });
            let _ = tx.send(WorkerAsyncResult::RemoteViewStream(
                RemoteViewStreamSignal::HostPendingInteractionsSynced {
                    host_id: resp_host_id,
                    is_append,
                    pending_interactions,
                },
            ));
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_send_remote_thread_prompt(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        content: String,
        references: Vec<ThreadReference>,
        annotations: Vec<crate::model::DraftAnnotation>,
        draft_key: String,
        draft_version: u64,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("SendRemoteThreadPrompt({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let local_host_id = self.host_identity.host_id().to_string();
        let normalized_refs =
            normalize_references_for_remote_host(references, &local_host_id, &host);
        let rpc_params = RemoteThreadSendParams {
            shared_workspace_id,
            thread_id: tid.clone(),
            message: content,
            references: normalized_refs,
            annotations,
            steer: false,
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                send_remote_thread_prompt_with_fallback(&client, &rpc_params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemotePromptSent {
                host_id: host,
                thread_id: tid,
                draft_key,
                draft_version,
                result,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_create_remote_thread(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        first_prompt: String,
        references: Vec<ThreadReference>,
        annotations: Vec<crate::model::DraftAnnotation>,
    ) {
        let host = host_id.trim().to_string();
        let sw_id = shared_workspace_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("CreateRemoteThread({host}/{sw_id})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let local_host_id = self.host_identity.host_id().to_string();
        let normalized_refs =
            normalize_references_for_remote_host(references, &local_host_id, &host);
        let op_id = self.next_notice_id("rcreate");
        let base_params = RemoteCreateThreadParams {
            shared_workspace_id: sw_id.clone(),
            harness,
            model_id,
            thinking_level,
            first_prompt,
            client_op_id: Some(op_id),
            references: normalized_refs,
            annotations,
            creation_intent: None,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        let sw_for_rpc = sw_id.clone();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                let caps = client
                    .get_capabilities(&RemoteGetCapabilitiesParams {
                        shared_workspace_id: Some(sw_for_rpc),
                        refresh: false,
                    })
                    .await
                    .ok();
                let supports_creation_intent = caps.as_ref().is_some_and(|c| {
                    c.features
                        .iter()
                        .any(|f| f == crate::peer::FEATURE_CREATION_INTENT_V1)
                });
                let supports_thread_references = caps.as_ref().map(|c| {
                    c.features
                        .iter()
                        .any(|f| f == crate::peer::FEATURE_THREAD_REFERENCES_V1)
                });
                let mut params = base_params;
                if supports_creation_intent {
                    params.creation_intent = Some("interactive".to_string());
                }
                create_remote_thread_with_fallback(&client, &params, supports_thread_references)
                    .await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadCreated {
                host_id: host,
                shared_workspace_id: sw_id,
                result,
            });
        });
    }

    pub(super) fn dispatch_stop_remote_thread(&mut self, host_id: &str, thread_id: &str) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("StopRemoteThread({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let shared_workspace_id = self
            .remote_views
            .active_view()
            .filter(|v| v.host_id == host && v.thread_id == tid)
            .map(|v| v.shared_workspace_id.clone());
        let params = RemoteThreadCancelParams {
            shared_workspace_id,
            delegation_id: None,
            request_id: None,
            thread_id: Some(tid.clone()),
            reason: Some("manual_stop".to_string()),
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.thread_cancel(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadStopped {
                host_id: host,
                thread_id: tid,
                result,
            });
        });
    }

    pub(super) fn dispatch_load_remote_capabilities(
        &mut self,
        host_id: &str,
        shared_workspace_id: Option<String>,
    ) {
        let host = host_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("LoadRemoteCapabilities({host})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteGetCapabilitiesParams {
            shared_workspace_id,
            refresh: false,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.get_capabilities(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteCapabilitiesLoaded {
                host_id: host,
                result,
            });
        });
    }

    pub(super) fn dispatch_update_remote_thread_config(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("UpdateRemoteThreadConfig({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteUpdateThreadConfigParams {
            shared_workspace_id,
            thread_id: tid.clone(),
            model_id,
            thinking_level,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.update_thread_config(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadConfigUpdated {
                host_id: host,
                thread_id: tid,
                result,
            });
        });
    }

    pub(super) fn dispatch_load_remote_transcript_page(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        before_seq: Option<i64>,
        after_seq: Option<i64>,
        limit: usize,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        if before_seq.is_some() && after_seq.is_some() {
            self.emit(CoreEvent::Error {
                operation: format!("LoadRemoteTranscriptPage({host}/{tid})"),
                message: "before_seq and after_seq cannot be specified together".to_string(),
            });
            return;
        }
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("LoadRemoteTranscriptPage({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let is_older = before_seq.is_some();
        let is_newer = after_seq.is_some();
        let params = ThreadTranscriptSnapshotParams {
            shared_workspace_id,
            thread_id: tid.clone(),
            after_seq,
            before_seq,
            limit: Some(limit.clamp(1, 500)),
            ack_subscription_id: None,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.thread_transcript_snapshot(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteTranscriptPageLoaded {
                host_id: host,
                thread_id: tid,
                is_older,
                is_newer,
                result,
            });
        });
    }

    pub(super) fn dispatch_load_remote_workspace_dir(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: Option<String>,
    ) {
        let host = host_id.trim().to_string();
        let sw_id = shared_workspace_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("LoadRemoteWorkspaceDir({host}/{sw_id})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteListDirParams {
            shared_workspace_id: sw_id.clone(),
            relative_path,
            limit: Some(200),
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.list_dir(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteWorkspaceDirLoaded {
                host_id: host,
                shared_workspace_id: sw_id,
                result,
            });
        });
    }

    pub(super) fn dispatch_read_remote_workspace_file(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        relative_path: &str,
    ) {
        let host = host_id.trim().to_string();
        let sw_id = shared_workspace_id.trim().to_string();
        let rel = relative_path.to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("ReadRemoteWorkspaceFile({host}/{sw_id})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteReadFileParams {
            shared_workspace_id: sw_id.clone(),
            relative_path: rel,
            max_bytes: Some(256 * 1024),
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.read_file(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteWorkspaceFileLoaded {
                host_id: host,
                shared_workspace_id: sw_id,
                result,
            });
        });
    }

    pub(super) fn dispatch_load_remote_thread_changes(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("LoadRemoteThreadChanges({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteListChangesParams {
            thread_id: tid.clone(),
            shared_workspace_id,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.list_changes(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadChangesLoaded {
                host_id: host,
                thread_id: tid,
                result,
            });
        });
    }

    pub(super) fn dispatch_resolve_remote_interaction(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        interaction_id: &str,
        action: RemoteInteractionAction,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let iid = interaction_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("ResolveRemoteInteraction({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteResolveInteractionParams {
            shared_workspace_id,
            thread_id: tid.clone(),
            interaction_id: iid.clone(),
            action,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.resolve_interaction(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteViewStream(
                RemoteViewStreamSignal::InteractionResolved {
                    host_id: host,
                    thread_id: tid,
                    interaction_id: iid,
                    result,
                },
            ));
        });
    }

    pub(super) fn dispatch_extract_remote_thread_reference_excerpt(
        &mut self,
        target_draft_key: String,
        reference: ThreadReference,
        max_bytes: usize,
    ) {
        let budget = if max_bytes == 0 {
            DEFAULT_MANUAL_EXCERPT_MAX_BYTES
        } else {
            max_bytes.min(MAX_MANUAL_EXCERPT_BYTES)
        };
        let host = reference
            .host_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                let fallback = self.build_cached_remote_excerpt_fallback(
                    target_draft_key,
                    &reference,
                    budget,
                    err.to_string(),
                );
                self.emit(CoreEvent::ThreadReferenceExcerptReady(fallback));
                return;
            }
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let tid = reference.thread_id.clone();
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                let res_params = ReadRemoteThreadParams {
                    shared_workspace_id: None,
                    thread_id: tid.clone(),
                    view: "result".into(),
                    at_seq: None,
                    cursor_seq: None,
                    expected_sha256: None,
                    before_seq: None,
                    after_seq: None,
                    limit: None,
                    max_bytes: Some(budget),
                };
                let first = client.read_thread(&res_params).await?;
                if first.get("result").is_some_and(|v| !v.is_null()) {
                    return Ok(first);
                }
                let msg_params = ReadRemoteThreadParams {
                    shared_workspace_id: None,
                    thread_id: tid,
                    view: "messages".into(),
                    at_seq: None,
                    cursor_seq: None,
                    expected_sha256: None,
                    before_seq: None,
                    after_seq: None,
                    limit: Some(1),
                    max_bytes: Some(budget),
                };
                client.read_thread(&msg_params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteReferenceExcerptLoaded {
                target_draft_key,
                reference,
                max_bytes: budget,
                result,
            });
        });
    }

    pub(super) fn finish_remote_thread_reference_excerpt(
        &self,
        target_draft_key: String,
        reference: &ThreadReference,
        budget: usize,
        result: Result<serde_json::Value, PeerRpcError>,
    ) -> ThreadReferenceExcerpt {
        let canonical_uri = reference.canonical_uri();
        match result {
            Ok(val) => {
                let title = val
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| reference.title.clone());
                let harness = val
                    .get("harness")
                    .and_then(serde_json::Value::as_str)
                    .and_then(HarnessKind::from_code)
                    .unwrap_or(reference.harness);

                if let Some(res_obj) = val.get("result").and_then(serde_json::Value::as_object)
                    && let Some(content) = res_obj
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .filter(|c| !c.trim().is_empty())
                {
                    let (snippet, clipped) = truncate_utf8_bytes(content, budget);
                    let truncated = clipped
                        || res_obj
                            .get("truncated")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                    let item_seq = res_obj
                        .get("item_seq")
                        .and_then(serde_json::Value::as_i64);
                    return ThreadReferenceExcerpt {
                        target_draft_key,
                        thread_id: reference.thread_id.clone(),
                        uri: canonical_uri,
                        title,
                        harness,
                        excerpt: snippet.to_string(),
                        item_seq,
                        byte_len: snippet.len(),
                        truncated,
                        available: true,
                        unavailable_reason: None,
                    };
                }

                if let Some(last_msg) = val
                    .get("messages")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|arr| arr.last())
                    .and_then(serde_json::Value::as_object)
                    && let Some(content) = last_msg
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .filter(|c| !c.trim().is_empty())
                {
                    let (snippet, clipped) = truncate_utf8_bytes(content, budget);
                    let truncated = clipped
                        || last_msg
                            .get("truncated")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                    let item_seq = last_msg
                        .get("item_seq")
                        .and_then(serde_json::Value::as_i64);
                    return ThreadReferenceExcerpt {
                        target_draft_key,
                        thread_id: reference.thread_id.clone(),
                        uri: canonical_uri,
                        title,
                        harness,
                        excerpt: snippet.to_string(),
                        item_seq,
                        byte_len: snippet.len(),
                        truncated,
                        available: true,
                        unavailable_reason: None,
                    };
                }

                self.build_cached_remote_excerpt_fallback(
                    target_draft_key,
                    reference,
                    budget,
                    "远端会话尚无可摘录的已提交消息".to_string(),
                )
            }
            Err(err) => self.build_cached_remote_excerpt_fallback(
                target_draft_key,
                reference,
                budget,
                err.to_string(),
            ),
        }
    }

    fn build_cached_remote_excerpt_fallback(
        &self,
        target_draft_key: String,
        reference: &ThreadReference,
        budget: usize,
        remote_err: String,
    ) -> ThreadReferenceExcerpt {
        let canonical_uri = reference.canonical_uri();
        let host = reference.host_id.as_deref().map(str::trim).unwrap_or("");
        if let Some(active) = self.remote_views.active_view()
            && active.host_id == host
            && active.thread_id == reference.thread_id
            && let Some((snippet, item_seq, truncated)) = active.extract_cached_excerpt(budget)
        {
            return ThreadReferenceExcerpt {
                target_draft_key,
                thread_id: reference.thread_id.clone(),
                uri: canonical_uri,
                title: active.summary.title.clone(),
                harness: active.summary.harness,
                byte_len: snippet.len(),
                excerpt: snippet,
                item_seq,
                truncated,
                available: true,
                unavailable_reason: Some(format!(
                    "对端离线（{remote_err}），已从本地缓存视图插入受限摘录"
                )),
            };
        }

        ThreadReferenceExcerpt {
            target_draft_key,
            thread_id: reference.thread_id.clone(),
            uri: canonical_uri,
            title: reference.title.clone(),
            harness: reference.harness,
            excerpt: String::new(),
            item_seq: None,
            byte_len: 0,
            truncated: false,
            available: false,
            unavailable_reason: Some(format!(
                "远端主机 '{}' 离线或不可达（{remote_err}），且本地无该会话缓存摘录",
                if host.is_empty() { "remote" } else { host }
            )),
        }
    }

    pub(super) fn dispatch_open_remote_thread(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        tail_limit: usize,
        stream_queue_capacity: Option<usize>,
    ) {
        // Switching to a new remote thread immediately unsubscribes & evicts any prior remote view.
        self.close_active_remote_thread_view();

        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("OpenRemoteThread({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };

        self.remote_stream_gen = self.remote_stream_gen.saturating_add(1);
        let stream_gen = self.remote_stream_gen;
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let rt = self.peer_net.handle();
        let handle = spawn_remote_thread_stream_task(
            &rt,
            stream_gen,
            connector,
            dial_target,
            shared_workspace_id,
            tid,
            tail_limit.clamp(MIN_INITIAL_TRANSCRIPT_ITEMS, 500),
            stream_queue_capacity,
            move |signal| {
                let _ = tx.send(WorkerAsyncResult::RemoteViewStream(signal));
            },
        );
        self.active_remote_stream = Some(handle);
    }

    pub(super) fn close_active_remote_thread_view(&mut self) {
        let had_stream = self.active_remote_stream.take();
        if let Some(stream) = had_stream {
            stream.cancel();
        }
        let closed = self.remote_views.close_active_view();
        self.peer_shared
            .set_remote_view_cached_items(self.remote_views.cached_active_item_count());
        if let Some(sub_ref) = closed {
            self.emit(CoreEvent::RemoteThreadClosed {
                host_id: sub_ref.host_id,
                thread_id: sub_ref.thread_id,
            });
        }
    }

    pub(super) fn handle_remote_view_stream_signal(&mut self, signal: RemoteViewStreamSignal) {
        let active_gen = self.active_remote_stream.as_ref().map(|s| s.generation);
        match signal {
            RemoteViewStreamSignal::Opened {
                generation,
                transport,
                response,
            } => {
                if active_gen != Some(generation) {
                    return;
                }
                let host_id = response.host_id.clone();
                if self
                    .peer_shared
                    .set_peer_active_transport(&host_id, transport)
                {
                    self.emit(CoreEvent::PeerTransportUpdated {
                        host_id: host_id.clone(),
                        transport,
                    });
                }
                let thread = response.thread.clone();
                let snapshot = response.snapshot.clone();
                let pending_interactions = response.pending_interactions.clone();
                let subscription_id = response.subscription_id;
                let _ = self.remote_views.open_active_view(response);
                self.peer_shared
                    .set_remote_view_cached_items(self.remote_views.cached_active_item_count());
                self.emit(CoreEvent::RemoteThreadOpened {
                    host_id,
                    thread,
                    snapshot,
                    pending_interactions,
                    subscription_id,
                });
            }
            RemoteViewStreamSignal::Push { generation, event } => {
                if active_gen != Some(generation) {
                    return;
                }
                if let Some(RemoteViewPushOutcome::Updated {
                    host_id,
                    thread_id,
                    update,
                    latest_seq,
                }) = self.remote_views.apply_push_event(&event)
                {
                    self.peer_shared
                        .set_remote_view_cached_items(self.remote_views.cached_active_item_count());
                    self.emit(CoreEvent::RemoteThreadUpdated {
                        host_id,
                        thread_id,
                        update,
                        latest_seq,
                    });
                }
            }
            RemoteViewStreamSignal::Resynced {
                generation,
                host_id,
                thread_id,
                transport,
                new_subscription_id,
                thread,
                pending_interactions,
                snapshot,
                reason,
            } => {
                if active_gen != Some(generation) {
                    return;
                }
                if let Some(t) = transport
                    && self.peer_shared.set_peer_active_transport(&host_id, t)
                {
                    self.emit(CoreEvent::PeerTransportUpdated {
                        host_id: host_id.clone(),
                        transport: t,
                    });
                }
                if let Some((items, latest_seq, synced_summary, synced_pending)) =
                    self.remote_views.apply_resync_snapshot_with_meta(
                        &host_id,
                        &thread_id,
                        new_subscription_id,
                        snapshot,
                        thread,
                        pending_interactions,
                    )
                {
                    self.peer_shared
                        .set_remote_view_cached_items(self.remote_views.cached_active_item_count());
                    self.emit(CoreEvent::RemoteThreadResynced {
                        host_id,
                        thread_id,
                        items,
                        latest_seq,
                        thread: Some(synced_summary),
                        pending_interactions: synced_pending,
                        reason,
                    });
                }
            }
            RemoteViewStreamSignal::Error {
                generation,
                host_id,
                thread_id,
                message,
            } => {
                if active_gen != Some(generation) {
                    return;
                }
                self.emit(CoreEvent::Error {
                    operation: format!("RemoteThreadStream({host_id}/{thread_id})"),
                    message,
                });
            }
            RemoteViewStreamSignal::HostPendingInteractionsSynced {
                host_id,
                is_append,
                pending_interactions,
            } => {
                self.emit(CoreEvent::RemoteHostPendingInteractionsSynced {
                    host_id,
                    is_append,
                    pending_interactions,
                });
            }
            RemoteViewStreamSignal::InteractionResolved {
                host_id,
                thread_id,
                interaction_id: _,
                result,
            } => match result {
                Ok(resp) => {
                    if let Some(ref resolution) = resp.resolution {
                        let update = RemoteThreadViewUpdate::InteractionResolved {
                            interaction_id: resp.interaction_id.clone(),
                            resolution: resolution.clone(),
                            state: resp.state.clone(),
                            pending_interactions: resp.pending_interactions.clone(),
                        };
                        self.remote_views.apply_direct_update(
                            &resp.host_id,
                            &resp.thread_id,
                            &update,
                        );
                    }
                    self.emit(CoreEvent::RemoteInteractionResolved {
                        host_id: resp.host_id,
                        thread_id: resp.thread_id,
                        interaction_id: resp.interaction_id,
                        resolved: resp.resolved,
                        already_resolved: resp.already_resolved,
                        resolution: resp.resolution,
                        state: resp.state,
                        pending_interactions: resp.pending_interactions,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("ResolveRemoteInteraction({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
        }
    }

    pub(super) fn ensure_remote_thread_index_subscription(&mut self, host_id: &str) {
        let host = host_id.trim().to_string();
        if host.is_empty() || self.remote_index_subscriptions.contains_key(&host) {
            return;
        }
        let Ok(dial_target) = self.peer_dial_target_for_host(&host) else {
            return;
        };
        self.remote_index_sub_gen = self.remote_index_sub_gen.saturating_add(1);
        let sub_gen = self.remote_index_sub_gen;
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let rt = self.peer_net.handle();
        let handle = spawn_remote_thread_index_watch_task(
            &rt,
            sub_gen,
            connector,
            dial_target,
            move |signal| {
                let _ = tx.send(WorkerAsyncResult::RemoteIndexWatch(signal));
            },
        );
        self.remote_index_subscriptions.insert(host, handle);
    }

    pub(super) fn stop_remote_thread_index_subscription(&mut self, host_id: &str) {
        if let Some(handle) = self.remote_index_subscriptions.remove(host_id.trim()) {
            handle.cancel();
        }
    }

    pub(super) fn stop_all_remote_thread_index_subscriptions(&mut self) {
        for (_, handle) in self.remote_index_subscriptions.drain() {
            handle.cancel();
        }
    }

    pub(super) fn handle_remote_index_watch_signal(&mut self, signal: RemoteIndexWatchSignal) {
        match signal {
            RemoteIndexWatchSignal::Refreshed {
                host_id,
                transport,
                shared_workspaces,
                threads_page,
            } => {
                if !self.remote_index_subscriptions.contains_key(&host_id) {
                    return;
                }
                if self
                    .peer_shared
                    .set_peer_active_transport(&host_id, transport)
                {
                    self.emit(CoreEvent::PeerTransportUpdated {
                        host_id: host_id.clone(),
                        transport,
                    });
                }
                if let Some(resp) = threads_page {
                    let resp_host_id = resp.host_id.clone();
                    let pending_interactions = resp.pending_interactions.clone();
                    let page = RemoteHostThreadsPage {
                        host_id: resp.host_id,
                        shared_workspace_id: None,
                        search: String::new(),
                        threads: resp.threads,
                        next_cursor: resp.next_cursor,
                        has_more: resp.has_more,
                        is_append: false,
                        shared_workspaces,
                    };
                    self.remote_views.record_host_threads_page(page.clone());
                    self.emit(CoreEvent::RemoteHostThreadsLoaded(page));
                    self.emit(CoreEvent::RemoteHostPendingInteractionsSynced {
                        host_id: resp_host_id,
                        is_append: false,
                        pending_interactions,
                    });
                } else if let Some(workspaces) = shared_workspaces {
                    let page = RemoteHostThreadsPage {
                        host_id: host_id.clone(),
                        shared_workspace_id: None,
                        search: String::new(),
                        threads: Vec::new(),
                        next_cursor: None,
                        has_more: false,
                        is_append: false,
                        shared_workspaces: Some(workspaces),
                    };
                    self.remote_views.record_host_threads_page(page.clone());
                    self.emit(CoreEvent::RemoteHostThreadsLoaded(page));
                }
            }
            RemoteIndexWatchSignal::Stopped {
                host_id,
                generation,
            } => {
                if self
                    .remote_index_subscriptions
                    .get(&host_id)
                    .is_some_and(|h| h.generation == generation)
                {
                    self.remote_index_subscriptions.remove(&host_id);
                }
            }
        }
    }

    pub(super) fn dispatch_remote_rename_thread(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        title: String,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("RemoteRenameThread({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteRenameThreadParams {
            shared_workspace_id,
            thread_id: tid.clone(),
            title,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.rename_thread(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadRenamed {
                host_id: host,
                thread_id: tid,
                result,
            });
        });
    }

    pub(super) fn dispatch_remote_archive_thread(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("RemoteArchiveThread({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteArchiveThreadParams {
            shared_workspace_id,
            thread_id: tid.clone(),
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.archive_thread(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadArchived {
                host_id: host,
                thread_id: tid,
                result,
            });
        });
    }

    pub(super) fn dispatch_remote_unarchive_thread(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        include_descendants: bool,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("RemoteUnarchiveThread({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteUnarchiveThreadParams {
            shared_workspace_id,
            thread_id: tid.clone(),
            include_descendants,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.unarchive_thread(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadUnarchived {
                host_id: host,
                thread_id: tid,
                result,
            });
        });
    }

    pub(super) fn dispatch_remote_set_thread_pinned(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        pinned: bool,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("RemoteSetThreadPinned({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteSetThreadPinnedParams {
            shared_workspace_id,
            thread_id: tid.clone(),
            pinned,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.set_thread_pinned(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadPinnedUpdated {
                host_id: host,
                thread_id: tid,
                result,
            });
        });
    }

    pub(super) fn dispatch_remote_fork_thread(
        &mut self,
        host_id: &str,
        source_thread_id: &str,
        shared_workspace_id: Option<String>,
        fork_from_item_seq: Option<i64>,
        fork_from_item_id: Option<String>,
    ) {
        let host = host_id.trim().to_string();
        let tid = source_thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("RemoteForkThread({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteForkThreadParams {
            shared_workspace_id,
            source_thread_id: tid.clone(),
            fork_from_item_seq,
            fork_from_item_id,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.fork_thread(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadForked {
                host_id: host,
                source_thread_id: tid,
                result,
            });
        });
    }

    pub(super) fn dispatch_load_remote_scheduled_tasks(
        &mut self,
        host_id: &str,
        shared_workspace_id: Option<String>,
    ) {
        let host = host_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("LoadRemoteScheduledTasks({host})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteListScheduledTasksParams {
            shared_workspace_id,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.list_scheduled_tasks(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteScheduledTasksLoaded {
                host_id: host,
                result,
            });
        });
    }

    pub(super) fn dispatch_remote_run_scheduled_task(
        &mut self,
        host_id: &str,
        task_id: &str,
        shared_workspace_id: Option<String>,
    ) {
        let host = host_id.trim().to_string();
        let tid = task_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("RemoteRunScheduledTask({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteRunScheduledTaskParams {
            shared_workspace_id,
            task_id: tid.clone(),
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.run_scheduled_task(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteScheduledTaskTriggered {
                host_id: host,
                task_id: tid,
                result,
            });
        });
    }

    pub(super) fn dispatch_remote_toggle_scheduled_task(
        &mut self,
        host_id: &str,
        task_id: &str,
        shared_workspace_id: Option<String>,
        enabled: bool,
    ) {
        let host = host_id.trim().to_string();
        let tid = task_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("RemoteToggleScheduledTask({host}/{tid})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteToggleScheduledTaskParams {
            shared_workspace_id,
            task_id: tid.clone(),
            enabled,
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                client.toggle_scheduled_task(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteScheduledTaskToggled {
                host_id: host,
                task_id: tid,
                result,
            });
        });
    }
}

/// Normalizes `ThreadReference` entries from `local_host_id`'s perspective into `target_host_id`'s
/// perspective (`WO-210`):
/// - Local references (`!is_remote()`) become remote references pointing back to `local_host_id`
///   (preserving `pinned_item_seq`).
/// - Remote references whose `host_id` matches `target_host_id` become local references on the
///   target host (preserving `pinned_item_seq`) so the target host's harness reads them locally.
/// - Third-party remote references are preserved verbatim.
pub(crate) fn normalize_references_for_remote_host(
    references: Vec<ThreadReference>,
    local_host_id: &str,
    target_host_id: &str,
) -> Vec<ThreadReference> {
    let local = local_host_id.trim();
    let target = target_host_id.trim();
    references
        .into_iter()
        .map(|r| {
            if !r.is_remote() {
                if !local.is_empty() && local != target {
                    match r.pinned_item_seq {
                        Some(seq) => ThreadReference::remote_pinned(
                            local.to_string(),
                            r.thread_id,
                            r.title,
                            r.harness,
                            seq,
                        ),
                        None => ThreadReference::remote(
                            local.to_string(),
                            r.thread_id,
                            r.title,
                            r.harness,
                        ),
                    }
                } else {
                    r
                }
            } else if r.host_id.as_deref().map(str::trim) == Some(target) && !target.is_empty() {
                match r.pinned_item_seq {
                    Some(seq) => {
                        ThreadReference::local_pinned(r.thread_id, r.title, r.harness, seq)
                    }
                    None => ThreadReference::local(r.thread_id, r.title, r.harness),
                }
            } else {
                r
            }
        })
        .collect()
}

/// Returns `true` when an older host with `#[serde(deny_unknown_fields)]` rejected the
/// `references` field on `create_thread` / `thread_send` (`WO-210`).
pub(crate) fn is_legacy_unknown_references_field_error(err: &PeerRpcError) -> bool {
    if err.status_code != 400 {
        return false;
    }
    let code = err.code.trim().to_ascii_lowercase();
    let msg = err.message.to_ascii_lowercase();
    (code == "unknown_field" || code == "invalid_payload")
        && msg.contains("references")
        && (code == "unknown_field" || msg.contains("unknown field"))
}

pub(crate) fn build_legacy_create_thread_params_with_inlined_references(
    params: &RemoteCreateThreadParams,
) -> RemoteCreateThreadParams {
    let mut fallback = params.clone();
    if !fallback.references.is_empty() {
        fallback.first_prompt =
            crate::delegation::tools::format_prompt_with_references_and_annotations(
                &params.first_prompt,
                &params.references,
                &[],
            );
        fallback.references.clear();
    }
    fallback
}

pub(crate) fn build_legacy_thread_send_params_with_inlined_references(
    params: &RemoteThreadSendParams,
) -> RemoteThreadSendParams {
    let mut fallback = params.clone();
    if !fallback.references.is_empty() {
        fallback.message =
            crate::delegation::tools::format_prompt_with_references_and_annotations(
                &params.message,
                &params.references,
                &[],
            );
        fallback.references.clear();
    }
    fallback
}

pub(crate) async fn send_remote_thread_prompt_with_fallback(
    client: &PeerRpcClient,
    params: &RemoteThreadSendParams,
) -> Result<serde_json::Value, PeerRpcError> {
    match client.thread_send(params).await {
        Ok(resp) => Ok(resp),
        Err(err)
            if !params.references.is_empty()
                && is_legacy_unknown_references_field_error(&err) =>
        {
            let fallback = build_legacy_thread_send_params_with_inlined_references(params);
            client.thread_send(&fallback).await
        }
        Err(err) => Err(err),
    }
}

pub(crate) async fn create_remote_thread_with_fallback(
    client: &PeerRpcClient,
    params: &RemoteCreateThreadParams,
    supports_thread_references: Option<bool>,
) -> Result<RemoteCreateThreadResponse, PeerRpcError> {
    if !params.references.is_empty() && supports_thread_references == Some(false) {
        let fallback = build_legacy_create_thread_params_with_inlined_references(params);
        return client.create_thread(&fallback).await;
    }
    match client.create_thread(params).await {
        Ok(resp) => Ok(resp),
        Err(err)
            if !params.references.is_empty()
                && is_legacy_unknown_references_field_error(&err) =>
        {
            let fallback = build_legacy_create_thread_params_with_inlined_references(params);
            client.create_thread(&fallback).await
        }
        Err(err) => Err(err),
    }
}
