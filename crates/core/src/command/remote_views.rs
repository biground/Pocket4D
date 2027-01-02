//! On-demand remote host thread listing, remote prompt sending, reference excerpt extraction, and view streaming.

use super::*;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use crate::peer::{
    FEATURE_ATTACHMENT_UPLOAD_V1, FEATURE_CONTEXT_PROPOSALS_V1, FEATURE_PINNED_OUTPUTS_V1,
    FEATURE_REMOTE_PERMISSION_MODE_V1, FEATURE_REMOTE_STEER_V1, MAX_REMOTE_FILE_BYTES_TOTAL,
    RemoteInteractionAction, RemoteResolveInteractionParams, RemoteThreadViewUpdate,
    RemoteUploadPurpose, decode_standard_base64_strict,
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
        let capabilities_refresh_epoch = self
            .capabilities_refresh_epoch
            .get(&host)
            .copied()
            .unwrap_or(0);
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
                            capabilities_refresh_epoch,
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
        local_images: Vec<crate::model::ImageAttachment>,
        local_files: Vec<crate::model::FilePathAttachment>,
        steer: bool,
        draft_key: String,
        draft_version: u64,
        submission_id: String,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                let is_transport_error = err.code == "transport" || err.status_code == 503;
                self.emit(CoreEvent::RemotePromptFailed {
                    host_id: host,
                    thread_id: tid,
                    draft_key,
                    submission_id,
                    message: err.to_string(),
                    is_transport_error,
                    is_unconfirmed_timeout: false,
                });
                return;
            }
        };
        let resolved_sw_id = shared_workspace_id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.remote_views
                    .active_view()
                    .filter(|v| v.host_id == host && v.thread_id == tid)
                    .map(|v| v.shared_workspace_id.clone())
            });
        let local_host_id = self.host_identity.host_id().to_string();
        let normalized_refs =
            normalize_references_for_remote_host(references, &local_host_id, &host);
        let base_params = RemoteThreadSendParams {
            shared_workspace_id: resolved_sw_id.clone(),
            thread_id: tid.clone(),
            message: content,
            references: normalized_refs,
            annotations,
            steer,
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        };
        let attachments_dir = self.db.attachments_dir().to_path_buf();
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let mut thread_send_attempted = false;
            let result = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                let mut cached_caps = None;
                if steer {
                    let caps = match client
                        .get_capabilities(&RemoteGetCapabilitiesParams {
                            shared_workspace_id: resolved_sw_id.clone(),
                            refresh: false,
                        })
                        .await
                    {
                        Ok(c) => c,
                        Err(err) if err.is_unsupported_method() => {
                            return Err(PeerRpcError::new(
                                501,
                                "remote_steer_unsupported",
                                "对端主机版本过旧，不支持显式远程插话（缺少 get_capabilities / remote_steer_v1 能力），请升级对端主机或等待当前回合完成后再发送",
                            ));
                        }
                        Err(err) => {
                            return Err(PeerRpcError::new(
                                err.status_code,
                                err.code,
                                format!(
                                    "无法确认对端主机远程插话能力（remote_steer_v1），已中止插话并保留消息：{}",
                                    err.message
                                ),
                            ));
                        }
                    };
                    if !caps.capabilities.allow_steer {
                        return Err(PeerRpcError::new(
                            403,
                            "permission_denied",
                            "对端主机授权未开启「引导执行（allow_steer）」权限，无法远程插话",
                        ));
                    }
                    if !caps.features.iter().any(|f| f == FEATURE_REMOTE_STEER_V1) {
                        return Err(PeerRpcError::new(
                            501,
                            "remote_steer_unsupported",
                            "对端主机版本过旧，不支持显式远程插话（缺少 remote_steer_v1 能力），请升级对端主机或等待当前回合完成后再发送",
                        ));
                    }
                    cached_caps = Some(caps);
                }
                let mut rpc_params = base_params;
                if !local_images.is_empty() || !local_files.is_empty() {
                    let sw_id = resolved_sw_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            PeerRpcError::new(
                                400,
                                "missing_shared_workspace_id",
                                "无法上传远端附件：缺少 shared_workspace_id",
                            )
                        })?;
                    let (uploaded_images, uploaded_files) = upload_local_attachments_to_remote(
                        &client,
                        sw_id,
                        &attachments_dir,
                        &local_images,
                        &local_files,
                        cached_caps.as_ref(),
                    )
                    .await?;
                    rpc_params.image_attachments = uploaded_images;
                    rpc_params.file_attachments = uploaded_files;
                }
                thread_send_attempted = true;
                send_remote_thread_prompt_with_fallback(&client, &rpc_params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemotePromptSent {
                host_id: host,
                thread_id: tid,
                draft_key,
                draft_version,
                submission_id,
                thread_send_attempted,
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
        permission_mode: Option<String>,
        first_prompt: String,
        references: Vec<ThreadReference>,
        annotations: Vec<crate::model::DraftAnnotation>,
        local_images: Vec<crate::model::ImageAttachment>,
        local_files: Vec<crate::model::FilePathAttachment>,
        submission_id: String,
    ) {
        let host = host_id.trim().to_string();
        let sw_id = shared_workspace_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                let is_transport_error = err.code == "transport" || err.status_code == 503;
                self.emit(CoreEvent::RemoteThreadCreateFailed {
                    host_id: host,
                    shared_workspace_id: sw_id,
                    submission_id,
                    message: err.to_string(),
                    is_transport_error,
                });
                return;
            }
        };
        let local_host_id = self.host_identity.host_id().to_string();
        let normalized_refs =
            normalize_references_for_remote_host(references, &local_host_id, &host);
        let op_id = self.next_notice_id("rcreate");
        let cleaned_perm_mode = permission_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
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
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: cleaned_perm_mode,
        };
        let attachments_dir = self.db.attachments_dir().to_path_buf();
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        let sw_for_rpc = sw_id.clone();
        rt.spawn(async move {
            let outcome = async {
                let client = connect_peer_and_report_transport(
                    &connector,
                    &dial_target,
                    &peer_shared,
                    &tx,
                )
                .await?;
                let caps = client
                    .get_capabilities(&RemoteGetCapabilitiesParams {
                        shared_workspace_id: Some(sw_for_rpc.clone()),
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
                let supports_permission_mode = caps.as_ref().map(|c| {
                    c.features
                        .iter()
                        .any(|f| f == FEATURE_REMOTE_PERMISSION_MODE_V1)
                });
                let mut params = base_params;
                if supports_creation_intent {
                    params.creation_intent = Some("interactive".to_string());
                }
                if !local_images.is_empty() || !local_files.is_empty() {
                    let (uploaded_images, uploaded_files) = upload_local_attachments_to_remote(
                        &client,
                        &sw_for_rpc,
                        &attachments_dir,
                        &local_images,
                        &local_files,
                        caps.as_ref(),
                    )
                    .await?;
                    params.image_attachments = uploaded_images;
                    params.file_attachments = uploaded_files;
                }
                create_remote_thread_with_fallback(
                    &client,
                    &params,
                    supports_thread_references,
                    supports_permission_mode,
                )
                .await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadCreated {
                host_id: host,
                shared_workspace_id: sw_id,
                submission_id,
                result: outcome,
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
        refresh: bool,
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
        let is_host_level = shared_workspace_id
            .as_deref()
            .is_none_or(|s| s.trim().is_empty());
        let refresh_epoch = if is_host_level || refresh {
            let entry = self
                .capabilities_refresh_epoch
                .entry(host.clone())
                .or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        } else {
            self.capabilities_refresh_epoch
                .get(&host)
                .copied()
                .unwrap_or(0)
        };
        let params = RemoteGetCapabilitiesParams {
            shared_workspace_id,
            refresh,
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
                match client.get_capabilities(&params).await {
                    Ok(resp) => Ok(resp),
                    Err(err)
                        if params.refresh
                            && is_legacy_unknown_refresh_field_error(&err) =>
                    {
                        let fallback = RemoteGetCapabilitiesParams {
                            shared_workspace_id: params.shared_workspace_id,
                            refresh: false,
                        };
                        client.get_capabilities(&fallback).await
                    }
                    Err(err) => Err(err),
                }
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteCapabilitiesLoaded {
                host_id: host,
                refresh_epoch,
                result,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_update_remote_thread_config(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        permission_mode: Option<String>,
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
        let cleaned_perm = permission_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let has_perm = cleaned_perm.is_some();
        let params = RemoteUpdateThreadConfigParams {
            shared_workspace_id,
            thread_id: tid.clone(),
            model_id,
            thinking_level,
            permission_mode: cleaned_perm,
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
                match client.update_thread_config(&params).await {
                    Ok(resp) => Ok(resp),
                    Err(err) if has_perm && is_legacy_unknown_permission_mode_field_error(&err) => {
                        Err(PeerRpcError::new(
                            501,
                            "remote_permission_mode_unsupported",
                            "对端主机版本过旧，不支持远程切换权限或执行模式（缺少 remote_permission_mode_v1 能力），请升级对端版本",
                        ))
                    }
                    Err(err) => Err(err),
                }
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadConfigUpdated {
                host_id: host,
                thread_id: tid,
                result,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_load_remote_thread_attachment_bytes(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
        thread_id: &str,
        attachment_rel_path: String,
        thumbnail: bool,
        request_rel_path: String,
        expected_sha256: Option<String>,
        expected_byte_len: Option<u64>,
    ) {
        let host = host_id.trim().to_string();
        let sw_id = shared_workspace_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::RemoteThreadAttachmentBytesLoaded {
                    host_id: host,
                    thread_id: tid,
                    attachment_rel_path,
                    thumbnail,
                    mime_type: String::new(),
                    bytes: None,
                    error: Some(err.to_string()),
                });
                return;
            }
        };
        let virtual_path =
            match crate::model::build_thread_attachment_virtual_path(&tid, &request_rel_path) {
                Ok(vp) => vp,
                Err(err) => {
                    self.emit(CoreEvent::RemoteThreadAttachmentBytesLoaded {
                        host_id: host,
                        thread_id: tid,
                        attachment_rel_path,
                        thumbnail,
                        mime_type: String::new(),
                        bytes: None,
                        error: Some(err),
                    });
                    return;
                }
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
                fetch_remote_thread_attachment_bytes_chunked(
                    &client,
                    &sw_id,
                    &virtual_path,
                    thumbnail,
                    expected_sha256.as_deref(),
                    expected_byte_len,
                )
                .await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteThreadAttachmentBytesLoaded {
                host_id: host,
                thread_id: tid,
                attachment_rel_path,
                thumbnail,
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
        source: RemoteWorkspaceDirSource,
    ) {
        let host = host_id.trim().to_string();
        let sw_id = shared_workspace_id.trim().to_string();
        let rel_path_norm = relative_path
            .as_deref()
            .unwrap_or("")
            .trim()
            .trim_matches('/')
            .to_string();
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::RemoteWorkspaceDirFailed {
                    host_id: host,
                    shared_workspace_id: sw_id,
                    relative_path: rel_path_norm,
                    source,
                    message: err.to_string(),
                });
                return;
            }
        };
        let params = RemoteListDirParams {
            shared_workspace_id: sw_id.clone(),
            relative_path: (!rel_path_norm.is_empty()).then_some(rel_path_norm.clone()),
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
                relative_path: rel_path_norm,
                source,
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

    pub(super) fn active_remote_stream_generation_for(
        &self,
        host_id: &str,
        thread_id: &str,
    ) -> Option<u64> {
        self.active_remote_stream
            .as_ref()
            .filter(|s| s.host_id == host_id && s.thread_id == thread_id)
            .map(|s| s.generation)
    }

    pub(super) fn remote_view_generation_matches(
        &self,
        host_id: &str,
        thread_id: &str,
        expected_generation: Option<u64>,
    ) -> bool {
        match expected_generation {
            Some(expected) => {
                self.active_remote_stream_generation_for(host_id, thread_id) == Some(expected)
            }
            None => true,
        }
    }

    pub(super) fn alloc_remote_ext_seq(&mut self, caller_seq: u64) -> u64 {
        alloc_atomic_remote_ext_seq(&self.remote_ext_op_seq, caller_seq)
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
        self.remote_proposals_latest_seq = 0;
        self.remote_pins_latest_seq = 0;
        let stream_gen = self.remote_stream_gen;
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let rt = self.peer_net.handle();
        let handle = spawn_remote_thread_stream_task(
            &rt,
            stream_gen,
            Arc::clone(&self.remote_ext_op_seq),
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
        self.remote_proposals_latest_seq = 0;
        self.remote_pins_latest_seq = 0;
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
                    view_generation: generation,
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
                    match &update {
                        RemoteThreadViewUpdate::ContextProposalsUpdated { .. } => {
                            let seq = self.alloc_remote_ext_seq(0);
                            self.remote_proposals_latest_seq = seq;
                        }
                        RemoteThreadViewUpdate::PinnedOutputsUpdated { .. } => {
                            let seq = self.alloc_remote_ext_seq(0);
                            self.remote_pins_latest_seq = seq;
                        }
                        _ => {}
                    }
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
            RemoteViewStreamSignal::ContextProposalsSynced {
                generation,
                host_id,
                thread_id,
                pending_proposals,
                supported,
                sync_seq,
            } => {
                if active_gen != Some(generation) {
                    return;
                }
                if sync_seq < self.remote_proposals_latest_seq {
                    return;
                }
                self.remote_proposals_latest_seq =
                    self.remote_proposals_latest_seq.max(sync_seq);
                self.emit(CoreEvent::RemoteContextProposalsLoaded {
                    host_id,
                    thread_id,
                    pending_proposals,
                    supported,
                    view_generation: Some(generation),
                    request_seq: sync_seq,
                });
            }
            RemoteViewStreamSignal::PinnedOutputsSynced {
                generation,
                host_id,
                thread_id,
                pinned_outputs,
                supported,
                sync_seq,
            } => {
                if active_gen != Some(generation) {
                    return;
                }
                if sync_seq < self.remote_pins_latest_seq {
                    return;
                }
                self.remote_pins_latest_seq = self.remote_pins_latest_seq.max(sync_seq);
                self.emit(CoreEvent::RemotePinnedOutputsLoaded {
                    host_id,
                    thread_id,
                    pinned_outputs,
                    supported,
                    view_generation: Some(generation),
                    request_seq: sync_seq,
                });
            }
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

    pub(super) fn dispatch_load_remote_context_proposals(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        requested_view_generation: Option<u64>,
        caller_request_seq: u64,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        if requested_view_generation.is_some()
            && !self.remote_view_generation_matches(&host, &tid, requested_view_generation)
        {
            return;
        }
        let view_generation = requested_view_generation
            .or_else(|| self.active_remote_stream_generation_for(&host, &tid));
        let request_seq = self.alloc_remote_ext_seq(caller_request_seq);
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(_) => {
                self.emit(CoreEvent::RemoteContextProposalsLoaded {
                    host_id: host,
                    thread_id: tid,
                    pending_proposals: Vec::new(),
                    supported: false,
                    view_generation,
                    request_seq,
                });
                return;
            }
        };
        let sw_opt = shared_workspace_id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.remote_views
                    .active_view()
                    .filter(|v| v.host_id == host && v.thread_id == tid)
                    .map(|v| v.shared_workspace_id.clone())
            });
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        let tid_rpc = tid.clone();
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
                        shared_workspace_id: sw_opt.clone(),
                        refresh: false,
                    })
                    .await
                    .ok();
                let advertised = caps.as_ref().is_some_and(|c| {
                    c.features
                        .iter()
                        .any(|f| f == FEATURE_CONTEXT_PROPOSALS_V1)
                });
                if !advertised {
                    return Ok((Vec::new(), false));
                }
                match client
                    .list_context_proposals(&RemoteListContextProposalsParams {
                        shared_workspace_id: sw_opt,
                        thread_id: tid_rpc,
                    })
                    .await
                {
                    Ok(resp) => Ok((resp.pending_proposals, true)),
                    Err(err) if err.is_unsupported_method() || err.status_code == 403 => {
                        Ok((Vec::new(), false))
                    }
                    Err(err) => Err(err),
                }
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteContextProposalsLoaded {
                host_id: host,
                thread_id: tid,
                view_generation,
                request_seq,
                result,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_resolve_remote_context_proposal(
        &mut self,
        operation_id: String,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        proposal_id: &str,
        decision: RemoteContextProposalDecision,
        requested_view_generation: Option<u64>,
        caller_request_seq: u64,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        let pid = proposal_id.trim().to_string();
        if requested_view_generation.is_some()
            && !self.remote_view_generation_matches(&host, &tid, requested_view_generation)
        {
            return;
        }
        let view_generation = requested_view_generation
            .or_else(|| self.active_remote_stream_generation_for(&host, &tid));
        let request_seq = self.alloc_remote_ext_seq(caller_request_seq);
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::RemoteContextProposalResolved {
                    operation_id,
                    host_id: host,
                    thread_id: tid,
                    proposal_id: pid,
                    ok: false,
                    already_resolved: false,
                    pending_proposals: Vec::new(),
                    error_message: Some(err.to_string()),
                    view_generation,
                    request_seq,
                });
                return;
            }
        };
        let sw_opt = shared_workspace_id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.remote_views
                    .active_view()
                    .filter(|v| v.host_id == host && v.thread_id == tid)
                    .map(|v| v.shared_workspace_id.clone())
            });
        let params = RemoteResolveContextProposalParams {
            shared_workspace_id: sw_opt,
            thread_id: tid.clone(),
            proposal_id: pid.clone(),
            decision,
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
                client.resolve_context_proposal(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemoteContextProposalResolved {
                operation_id,
                host_id: host,
                thread_id: tid,
                proposal_id: pid,
                view_generation,
                request_seq,
                result,
            });
        });
    }

    pub(super) fn dispatch_load_remote_pinned_outputs(
        &mut self,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        requested_view_generation: Option<u64>,
        caller_request_seq: u64,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        if requested_view_generation.is_some()
            && !self.remote_view_generation_matches(&host, &tid, requested_view_generation)
        {
            return;
        }
        let view_generation = requested_view_generation
            .or_else(|| self.active_remote_stream_generation_for(&host, &tid));
        let request_seq = self.alloc_remote_ext_seq(caller_request_seq);
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(_) => {
                self.emit(CoreEvent::RemotePinnedOutputsLoaded {
                    host_id: host,
                    thread_id: tid,
                    pinned_outputs: Vec::new(),
                    supported: false,
                    view_generation,
                    request_seq,
                });
                return;
            }
        };
        let sw_opt = shared_workspace_id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.remote_views
                    .active_view()
                    .filter(|v| v.host_id == host && v.thread_id == tid)
                    .map(|v| v.shared_workspace_id.clone())
            });
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        let tid_rpc = tid.clone();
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
                        shared_workspace_id: sw_opt.clone(),
                        refresh: false,
                    })
                    .await
                    .ok();
                let advertised = caps
                    .as_ref()
                    .is_some_and(|c| c.features.iter().any(|f| f == FEATURE_PINNED_OUTPUTS_V1));
                if !advertised {
                    return Ok((Vec::new(), false));
                }
                match client
                    .list_pinned_outputs(&RemoteListPinnedOutputsParams {
                        shared_workspace_id: sw_opt,
                        thread_id: tid_rpc,
                    })
                    .await
                {
                    Ok(resp) => Ok((resp.pinned_outputs, true)),
                    Err(err) if err.is_unsupported_method() || err.status_code == 403 => {
                        Ok((Vec::new(), false))
                    }
                    Err(err) => Err(err),
                }
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemotePinnedOutputsLoaded {
                host_id: host,
                thread_id: tid,
                view_generation,
                request_seq,
                result,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_set_remote_pinned_output(
        &mut self,
        operation_id: String,
        host_id: &str,
        thread_id: &str,
        shared_workspace_id: Option<String>,
        action: RemotePinnedOutputAction,
        requested_view_generation: Option<u64>,
        caller_request_seq: u64,
    ) {
        let host = host_id.trim().to_string();
        let tid = thread_id.trim().to_string();
        if requested_view_generation.is_some()
            && !self.remote_view_generation_matches(&host, &tid, requested_view_generation)
        {
            return;
        }
        let view_generation = requested_view_generation
            .or_else(|| self.active_remote_stream_generation_for(&host, &tid));
        let request_seq = self.alloc_remote_ext_seq(caller_request_seq);
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::RemotePinnedOutputFailed {
                    operation_id,
                    host_id: host,
                    thread_id: tid,
                    message: err.to_string(),
                    unsupported: false,
                    view_generation,
                    request_seq,
                });
                return;
            }
        };
        let sw_opt = shared_workspace_id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.remote_views
                    .active_view()
                    .filter(|v| v.host_id == host && v.thread_id == tid)
                    .map(|v| v.shared_workspace_id.clone())
            });
        let params = RemoteSetPinnedOutputParams {
            shared_workspace_id: sw_opt,
            thread_id: tid.clone(),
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
                client.set_pinned_output(&params).await
            }
            .await;
            let _ = tx.send(WorkerAsyncResult::RemotePinnedOutputUpdated {
                operation_id,
                host_id: host,
                thread_id: tid,
                view_generation,
                request_seq,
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
/// `refresh` field on `get_capabilities` (`WO-206` / `WO-211B`).
pub(crate) fn is_legacy_unknown_refresh_field_error(err: &PeerRpcError) -> bool {
    if err.status_code != 400 {
        return false;
    }
    let code = err.code.trim().to_ascii_lowercase();
    let msg = err.message.to_ascii_lowercase();
    (code == "unknown_field" || code == "invalid_payload")
        && msg.contains("refresh")
        && (code == "unknown_field" || msg.contains("unknown field"))
}

/// Returns `true` when an older host with `#[serde(deny_unknown_fields)]` rejected the
/// `steer` field on `thread_send` (`WO-211B`).
pub(crate) fn is_legacy_unknown_steer_field_error(err: &PeerRpcError) -> bool {
    if err.status_code != 400 {
        return false;
    }
    let code = err.code.trim().to_ascii_lowercase();
    let msg = err.message.to_ascii_lowercase();
    (code == "unknown_field" || code == "invalid_payload")
        && msg.contains("steer")
        && (code == "unknown_field" || msg.contains("unknown field"))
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

/// Returns `true` when an older host rejected `permission_mode` via `deny_unknown_fields` or
/// legacy `forbidden_field` (`WO-211A`).
pub(crate) fn is_legacy_unknown_permission_mode_field_error(err: &PeerRpcError) -> bool {
    let code = err.code.trim().to_ascii_lowercase();
    let msg = err.message.to_ascii_lowercase();
    let mentions_perm = msg.contains("permission_mode") || msg.contains("permissionmode");
    if !mentions_perm {
        return false;
    }
    (err.status_code == 400
        && (code == "unknown_field"
            || (code == "invalid_payload" && msg.contains("unknown field"))))
        || (err.status_code == 403 && code == "forbidden_field")
}

/// Returns `true` when an older host rejected `image_attachments` or `file_attachments` on
/// `create_thread` (`WO-211A`).
pub(crate) fn is_legacy_unknown_create_attachments_field_error(err: &PeerRpcError) -> bool {
    if err.status_code != 400 {
        return false;
    }
    let code = err.code.trim().to_ascii_lowercase();
    let msg = err.message.to_ascii_lowercase();
    (code == "unknown_field" || (code == "invalid_payload" && msg.contains("unknown field")))
        && (msg.contains("image_attachments") || msg.contains("file_attachments"))
}

async fn upload_single_attachment_chunked(
    client: &PeerRpcClient,
    shared_workspace_id: &str,
    purpose: RemoteUploadPurpose,
    file_name: String,
    mime_type: Option<String>,
    bytes: &[u8],
    expected_sha256: &str,
) -> Result<RemoteUploadAttachmentCommitResponse, PeerRpcError> {
    let total_bytes = bytes.len() as u64;
    let begin_resp = client
        .upload_attachment_begin(&RemoteUploadAttachmentBeginParams {
            shared_workspace_id: shared_workspace_id.to_string(),
            purpose,
            file_name,
            mime_type,
            total_bytes,
        })
        .await
        .map_err(|err| {
            if err.is_unsupported_method() {
                PeerRpcError::new(
                    501,
                    "attachment_upload_unsupported",
                    "对端主机版本过旧，不支持跨电脑上传图片或文件附件，请升级对端版本",
                )
            } else {
                err
            }
        })?;
    let chunk_size = begin_resp
        .max_chunk_bytes
        .clamp(1, MAX_REMOTE_UPLOAD_CHUNK_BYTES);
    let mut offset = 0usize;
    while offset < bytes.len() {
        let end = (offset + chunk_size).min(bytes.len());
        let encoded = BASE64_STANDARD.encode(&bytes[offset..end]);
        client
            .upload_attachment_chunk(&RemoteUploadAttachmentChunkParams {
                shared_workspace_id: shared_workspace_id.to_string(),
                upload_id: begin_resp.upload_id.clone(),
                offset: offset as u64,
                data_base64: encoded,
            })
            .await?;
        offset = end;
    }
    let commit = client
        .upload_attachment_commit(&RemoteUploadAttachmentCommitParams {
            shared_workspace_id: shared_workspace_id.to_string(),
            upload_id: begin_resp.upload_id,
            expected_sha256: expected_sha256.to_string(),
        })
        .await?;
    if !commit.sha256.eq_ignore_ascii_case(expected_sha256) {
        return Err(PeerRpcError::new(
            502,
            "sha256_mismatch",
            "远端附件上传校验失败：服务端返回的 SHA-256 与本地文件不一致",
        ));
    }
    Ok(commit)
}

/// Uploads local image & file attachments to the remote host using WO-195 chunked upload RPCs
/// (`begin` -> `chunk` in 192 KiB slices -> `commit` with SHA-256 verification, `WO-211A`).
/// Fails cleanly if the remote host lacks `attachment_upload_v1` (NEVER silently drops attachments).
pub(crate) async fn upload_local_attachments_to_remote(
    client: &PeerRpcClient,
    shared_workspace_id: &str,
    attachments_dir: &std::path::Path,
    local_images: &[crate::model::ImageAttachment],
    local_files: &[crate::model::FilePathAttachment],
    cached_caps: Option<&RemoteCapabilitiesResponse>,
) -> Result<
    (
        Vec<crate::model::ImageAttachment>,
        Vec<crate::model::FilePathAttachment>,
    ),
    PeerRpcError,
> {
    if local_images.is_empty() && local_files.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    if local_images.len() > crate::model::MAX_IMAGES_PER_MESSAGE {
        return Err(PeerRpcError::new(
            400,
            "too_many_images",
            format!(
                "单条消息最多附加 {} 张图片",
                crate::model::MAX_IMAGES_PER_MESSAGE
            ),
        ));
    }
    if local_files.len() > crate::peer::upload::MAX_REMOTE_FILE_ATTACHMENTS_PER_MESSAGE {
        return Err(PeerRpcError::new(
            400,
            "too_many_files",
            format!(
                "单条远端消息最多上传 {} 个文件",
                crate::peer::upload::MAX_REMOTE_FILE_ATTACHMENTS_PER_MESSAGE
            ),
        ));
    }

    let fetched_caps;
    let caps = match cached_caps {
        Some(c) => Some(c),
        None => {
            fetched_caps = client
                .get_capabilities(&RemoteGetCapabilitiesParams {
                    shared_workspace_id: Some(shared_workspace_id.to_string()),
                    refresh: false,
                })
                .await
                .ok();
            fetched_caps.as_ref()
        }
    };
    if let Some(c) = caps
        && !c.features.iter().any(|f| f == FEATURE_ATTACHMENT_UPLOAD_V1)
    {
        return Err(PeerRpcError::new(
            501,
            "attachment_upload_unsupported",
            "对端主机版本过旧，不支持跨电脑上传图片或文件附件（缺少 attachment_upload_v1 能力），请升级对端版本",
        ));
    }

    let mut uploaded_images = Vec::with_capacity(local_images.len());
    for img in local_images {
        let local_path = crate::model::resolve_attachment_path(attachments_dir, &img.rel_path)
            .map_err(|e| PeerRpcError::new(400, "invalid_attachment", e))?;
        let path_for_read = local_path.clone();
        let display_name = img.display_name();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(&path_for_read))
            .await
            .map_err(|err| {
                PeerRpcError::new(
                    500,
                    "attachment_read_failed",
                    format!("读取本地图片附件任务异常（{display_name}）：{err}"),
                )
            })?
            .map_err(|err| {
                PeerRpcError::new(
                    400,
                    "attachment_read_failed",
                    format!("读取本地图片附件失败（{display_name}）：{err}"),
                )
            })?;
        if bytes.is_empty() || (bytes.len() as u64) > crate::peer::upload::MAX_REMOTE_UPLOAD_IMAGE_BYTES {
            return Err(PeerRpcError::new(
                413,
                "payload_too_large",
                format!(
                    "图片附件 '{}' 体积超出远端上传上限（{}）",
                    img.display_name(),
                    crate::model::format_byte_size(
                        crate::peer::upload::MAX_REMOTE_UPLOAD_IMAGE_BYTES
                    )
                ),
            ));
        }
        let actual_sha = crate::model::sha256_hex(&bytes);
        if !img.sha256.trim().is_empty() && !actual_sha.eq_ignore_ascii_case(img.sha256.trim()) {
            return Err(PeerRpcError::new(
                400,
                "sha256_mismatch",
                format!("本地图片附件 '{}' 校验失败，内容已变更或损坏", img.display_name()),
            ));
        }
        let commit = upload_single_attachment_chunked(
            client,
            shared_workspace_id,
            RemoteUploadPurpose::Image,
            img.display_name(),
            Some(img.mime_type.clone()),
            &bytes,
            &actual_sha,
        )
        .await?;
        let host_img = commit.image_attachment.ok_or_else(|| {
            PeerRpcError::new(
                502,
                "invalid_upload_response",
                "对端上传图片成功但未返回有效图片描述符",
            )
        })?;
        uploaded_images.push(host_img);
    }

    let mut uploaded_files = Vec::with_capacity(local_files.len());
    for file in local_files {
        let local_path_buf = std::path::PathBuf::from(&file.path);
        let display_name = file.display_name();
        let path_for_meta = local_path_buf.clone();
        let display_for_meta = display_name.clone();
        let (is_dir_disk, meta_len) = tokio::task::spawn_blocking(move || {
            let meta = std::fs::metadata(&path_for_meta)?;
            Ok::<(bool, u64), std::io::Error>((meta.is_dir(), meta.len()))
        })
        .await
        .map_err(|err| {
            PeerRpcError::new(
                500,
                "attachment_read_failed",
                format!("读取本地文件元信息任务异常（{display_for_meta}）：{err}"),
            )
        })?
        .map_err(|err| {
            PeerRpcError::new(
                400,
                "attachment_read_failed",
                format!("读取本地文件失败（{display_name}）：{err}"),
            )
        })?;
        if file.is_dir || is_dir_disk {
            return Err(PeerRpcError::new(
                400,
                "directory_upload_unsupported",
                format!(
                    "远端会话暂不支持上传文件夹（{display_name}），请仅附加具体文件"
                ),
            ));
        }
        if meta_len == 0 {
            return Err(PeerRpcError::new(
                400,
                "empty_file",
                format!("本地文件 '{display_name}' 为空，无法上传到远端"),
            ));
        }
        if meta_len > crate::peer::upload::MAX_REMOTE_UPLOAD_FILE_BYTES {
            return Err(PeerRpcError::new(
                413,
                "payload_too_large",
                format!(
                    "文件 '{display_name}' 体积（{}）超出远端单文件上传上限（{}）",
                    crate::model::format_byte_size(meta_len),
                    crate::model::format_byte_size(
                        crate::peer::upload::MAX_REMOTE_UPLOAD_FILE_BYTES
                    )
                ),
            ));
        }
        let path_for_read = local_path_buf;
        let display_for_read = display_name.clone();
        let bytes = tokio::task::spawn_blocking(move || std::fs::read(&path_for_read))
            .await
            .map_err(|err| {
                PeerRpcError::new(
                    500,
                    "attachment_read_failed",
                    format!("读取本地文件任务异常（{display_for_read}）：{err}"),
                )
            })?
            .map_err(|err| {
                PeerRpcError::new(
                    400,
                    "attachment_read_failed",
                    format!("读取本地文件失败（{display_name}）：{err}"),
                )
            })?;
        if bytes.is_empty() || (bytes.len() as u64) > crate::peer::upload::MAX_REMOTE_UPLOAD_FILE_BYTES {
            return Err(PeerRpcError::new(
                413,
                "payload_too_large",
                format!(
                    "文件 '{}' 体积超出远端单文件上传上限（{}）",
                    file.display_name(),
                    crate::model::format_byte_size(
                        crate::peer::upload::MAX_REMOTE_UPLOAD_FILE_BYTES
                    )
                ),
            ));
        }
        let actual_sha = crate::model::sha256_hex(&bytes);
        let commit = upload_single_attachment_chunked(
            client,
            shared_workspace_id,
            RemoteUploadPurpose::File,
            file.display_name(),
            None,
            &bytes,
            &actual_sha,
        )
        .await?;
        let host_file = commit.file_attachment.ok_or_else(|| {
            PeerRpcError::new(
                502,
                "invalid_upload_response",
                "对端上传文件成功但未返回有效文件描述符",
            )
        })?;
        uploaded_files.push(host_file);
    }

    Ok((uploaded_images, uploaded_files))
}

/// Fetches a remote thread's attachment thumbnail or full-res original bytes via chunked
/// `read_file_bytes` on `.p4d-thread-attachments/<thread_id>/<rel_path>` with revision locking
/// and SHA-256 verification (`WO-211A`).
pub(crate) async fn fetch_remote_thread_attachment_bytes_chunked(
    client: &PeerRpcClient,
    shared_workspace_id: &str,
    virtual_path: &str,
    thumbnail: bool,
    expected_sha256: Option<&str>,
    expected_byte_len: Option<u64>,
) -> Result<(String, Vec<u8>), PeerRpcError> {
    let mut offset: u64 = 0;
    let mut expected_revision: Option<String> = None;
    let mut total_bytes: Option<u64> = None;
    let mut server_sha256: Option<String> = None;
    let mut mime_hint = String::new();
    let mut out: Vec<u8> = Vec::new();

    loop {
        let resp = client
            .read_file_bytes(&RemoteReadFileBytesParams {
                shared_workspace_id: shared_workspace_id.to_string(),
                relative_path: virtual_path.to_string(),
                offset,
                length: Some(DEFAULT_REMOTE_FILE_CHUNK_BYTES),
                expected_revision: expected_revision.clone(),
            })
            .await?;

        if offset == 0 {
            if resp.total_bytes == 0 {
                return Err(PeerRpcError::new(
                    502,
                    "empty_attachment",
                    "远端图片附件内容为空",
                ));
            }
            if resp.total_bytes > MAX_REMOTE_FILE_BYTES_TOTAL {
                return Err(PeerRpcError::new(
                    413,
                    "payload_too_large",
                    format!(
                        "远端图片体积（{}）超出读取上限（{}）",
                        crate::model::format_byte_size(resp.total_bytes),
                        crate::model::format_byte_size(MAX_REMOTE_FILE_BYTES_TOTAL)
                    ),
                ));
            }
            expected_revision = Some(resp.revision.clone());
            total_bytes = Some(resp.total_bytes);
            server_sha256 = resp.content_sha256.clone();
            mime_hint = resp.mime_hint.clone();
            out.reserve(usize::try_from(resp.total_bytes).unwrap_or(0));
        }

        let chunk = decode_standard_base64_strict(&resp.data_base64)
            .map_err(|err| PeerRpcError::new(502, "invalid_base64", err))?;
        if chunk.len() != resp.bytes_read {
            return Err(PeerRpcError::new(
                502,
                "chunk_length_mismatch",
                "远端图片分片长度校验失败",
            ));
        }
        let target_total = total_bytes.unwrap_or(resp.total_bytes);
        let next_len = (out.len() as u64).saturating_add(chunk.len() as u64);
        if next_len > target_total || next_len > MAX_REMOTE_FILE_BYTES_TOTAL {
            return Err(PeerRpcError::new(
                502,
                "chunk_overflow",
                "远端图片分片累计字节超出声明大小",
            ));
        }
        out.extend_from_slice(&chunk);
        offset = offset.saturating_add(chunk.len() as u64);

        if resp.eof {
            break;
        }
        if chunk.is_empty() {
            return Err(PeerRpcError::new(
                502,
                "stalled_chunk_read",
                "远端图片分片读取提前中断",
            ));
        }
    }

    if let Some(expected_total) = total_bytes
        && (out.len() as u64) != expected_total
    {
        return Err(PeerRpcError::new(
            502,
            "incomplete_read",
            format!(
                "远端图片读取不完整（收到 {} / {} 字节）",
                out.len(),
                expected_total
            ),
        ));
    }

    let actual_sha256 = crate::model::sha256_hex(&out);
    if let Some(ref srv_sha) = server_sha256
        && !srv_sha.trim().is_empty()
        && !actual_sha256.eq_ignore_ascii_case(srv_sha.trim())
    {
        return Err(PeerRpcError::new(
            502,
            "sha256_mismatch",
            "远端图片 SHA-256 传输完整性校验失败",
        ));
    }
    if !thumbnail {
        if let Some(exp_len) = expected_byte_len
            && (out.len() as u64) != exp_len
        {
            return Err(PeerRpcError::new(
                502,
                "byte_len_mismatch",
                format!(
                    "远端原图体积与元数据不一致（实际 {} / 预期 {} 字节）",
                    out.len(),
                    exp_len
                ),
            ));
        }
        if let Some(exp_sha) = expected_sha256.map(str::trim).filter(|s| !s.is_empty())
            && !actual_sha256.eq_ignore_ascii_case(exp_sha)
        {
            return Err(PeerRpcError::new(
                502,
                "sha256_mismatch",
                "远端原图 SHA-256 校验失败，可能已被篡改或损坏",
            ));
        }
    }

    Ok((mime_hint, out))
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
    let verify_steer_reply = |resp: serde_json::Value| -> Result<serde_json::Value, PeerRpcError> {
        if params.steer
            && resp
                .get("steered")
                .and_then(serde_json::Value::as_bool)
                != Some(true)
        {
            return Err(PeerRpcError::new(
                409,
                "steer_failed",
                "对端主机未能向运行中的回合注入插话（steered != true），已保留当前消息草稿",
            ));
        }
        Ok(resp)
    };
    match client.thread_send(params).await {
        Ok(resp) => verify_steer_reply(resp),
        Err(err) if params.steer && is_legacy_unknown_steer_field_error(&err) => {
            Err(PeerRpcError::new(
                501,
                "remote_steer_unsupported",
                "对端主机版本过旧，不支持显式远程插话（steer），请升级对端主机或等待当前回合完成后再发送",
            ))
        }
        Err(err)
            if !params.references.is_empty()
                && is_legacy_unknown_references_field_error(&err) =>
        {
            let fallback = build_legacy_thread_send_params_with_inlined_references(params);
            match client.thread_send(&fallback).await {
                Ok(resp) => verify_steer_reply(resp),
                Err(e2) if fallback.steer && is_legacy_unknown_steer_field_error(&e2) => {
                    Err(PeerRpcError::new(
                        501,
                        "remote_steer_unsupported",
                        "对端主机版本过旧，不支持显式远程插话（steer），请升级对端主机或等待当前回合完成后再发送",
                    ))
                }
                Err(e2) => Err(e2),
            }
        }
        Err(err) => Err(err),
    }
}

pub(crate) async fn create_remote_thread_with_fallback(
    client: &PeerRpcClient,
    params: &RemoteCreateThreadParams,
    supports_thread_references: Option<bool>,
    supports_permission_mode: Option<bool>,
) -> Result<RemoteCreateThreadResponse, PeerRpcError> {
    let mut active = params.clone();
    if !active.references.is_empty() && supports_thread_references == Some(false) {
        active = build_legacy_create_thread_params_with_inlined_references(&active);
    }
    // P1-04 (WO-211A): NEVER silently strip an explicitly selected permission/execution mode on a
    // legacy host and execute Turn 1 under an unexpected host default mode. Fail fast before Turn 1
    // so the UI preserves/restores the draft and lets the user upgrade or explicitly revert to default.
    if active.permission_mode.is_some() && supports_permission_mode == Some(false) {
        return Err(PeerRpcError::new(
            501,
            "create_thread_permission_mode_unsupported",
            "对端主机版本过旧，不支持在新建远端会话时预设权限/执行模式；请升级对端主机，或切换回默认模式后再发送",
        ));
    }

    for _attempt in 0..3 {
        match client.create_thread(&active).await {
            Ok(resp) => return Ok(resp),
            Err(err)
                if (!active.image_attachments.is_empty() || !active.file_attachments.is_empty())
                    && is_legacy_unknown_create_attachments_field_error(&err) =>
            {
                return Err(PeerRpcError::new(
                    501,
                    "create_thread_attachments_unsupported",
                    "对端主机版本过旧，不支持在新建远端会话时附带图片或文件，请升级对端版本后重试",
                ));
            }
            Err(err)
                if active.permission_mode.is_some()
                    && is_legacy_unknown_permission_mode_field_error(&err) =>
            {
                return Err(PeerRpcError::new(
                    501,
                    "create_thread_permission_mode_unsupported",
                    "对端主机版本过旧，不支持在新建远端会话时预设权限/执行模式；请升级对端主机，或切换回默认模式后再发送",
                ));
            }
            Err(err)
                if !active.references.is_empty()
                    && is_legacy_unknown_references_field_error(&err) =>
            {
                active = build_legacy_create_thread_params_with_inlined_references(&active);
            }
            Err(err) => return Err(err),
        }
    }
    Err(PeerRpcError::new(
        500,
        "create_thread_fallback_exhausted",
        "create_thread legacy compatibility retries exhausted",
    ))
}
