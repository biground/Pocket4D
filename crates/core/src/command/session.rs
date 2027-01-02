//! Session control-plane calls, delegation lifecycle tracking, and thread lineage helpers.

use super::*;

impl CoreWorker {
    pub(super) fn handle_control_call(&mut self, call: ControlCall) {
        let now = unix_epoch_ms();
        let ControlCall { request, reply_tx } = call;
        let response: Result<ControlResponse, ControlError> = match request {
            ControlRequest::RegisterDelegation(req) => register_delegation(&mut self.db, &req, now)
                .map(ControlResponse::DelegationRegistered)
                .map_err(ControlError::from),
            ControlRequest::GetDelegation { delegation_id } => {
                get_delegation(&self.db, &delegation_id)
                    .map(ControlResponse::Delegation)
                    .map_err(ControlError::from)
            }
            ControlRequest::GetDelegationByKey {
                caller_principal,
                request_id,
            } => get_delegation_by_key(&self.db, &caller_principal, &request_id)
                .map(ControlResponse::Delegation)
                .map_err(ControlError::from),
            ControlRequest::ListDelegations { filter } => list_delegations(&self.db, &filter)
                .map(ControlResponse::Delegations)
                .map_err(ControlError::from),
            ControlRequest::MarkDelegationDispatching {
                delegation_id,
                child_thread_id,
            } => mark_dispatching(&mut self.db, &delegation_id, child_thread_id.as_deref(), now)
                .map(ControlResponse::DelegationUpdated)
                .map_err(ControlError::from),
            ControlRequest::MarkDelegationAccepted {
                delegation_id,
                child_thread_id,
                evidence,
            } => mark_accepted(
                &mut self.db,
                &delegation_id,
                child_thread_id.as_deref(),
                &evidence,
                now,
            )
            .map(ControlResponse::DelegationUpdated)
            .map_err(ControlError::from),
            ControlRequest::MarkDelegationTerminal {
                delegation_id,
                phase,
                result_cursor_seq,
                error_message,
            } => mark_terminal(
                &mut self.db,
                &delegation_id,
                phase,
                result_cursor_seq,
                error_message.as_deref(),
                now,
            )
            .map(ControlResponse::DelegationUpdated)
            .map_err(ControlError::from),
            ControlRequest::CancelDelegation {
                delegation_id,
                reason,
            } => {
                let res = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Cancelled,
                    None,
                    reason.as_deref(),
                    now,
                )
                .map_err(ControlError::from);
                if let Ok(ref rec) = res
                    && let Some(ref child_tid) = rec.child_thread_id
                {
                    let cancel_reason = reason.as_deref().unwrap_or("委派已主动取消");
                    self.settle_target_watches_unconditionally(
                        child_tid,
                        WatchTerminalOutcome::Cancelled,
                        Some(cancel_reason),
                        now,
                    );
                }
                res.map(ControlResponse::DelegationUpdated)
            }
            ControlRequest::ReconcileInFlightDelegations { reason } => {
                reconcile_in_flight_delegations(&mut self.db, &reason, now)
                    .map(ControlResponse::ReconciledDelegations)
                    .map_err(ControlError::from)
            }
            ControlRequest::CreateManualRetryAttempt(req) => {
                create_manual_retry_attempt(&mut self.db, &req, now)
                    .map(ControlResponse::DelegationRegistered)
                    .map_err(ControlError::from)
            }
            ControlRequest::RegisterWatch(req) => self
                .register_watch_and_maybe_drain(&req, now)
                .map(ControlResponse::WatchRegistered)
                .map_err(ControlError::from),
            ControlRequest::GetWatch { watch_id } => get_watch(&self.db, &watch_id)
                .map(ControlResponse::Watch)
                .map_err(ControlError::from),
            ControlRequest::ListWatches { filter } => list_watches(&self.db, &filter)
                .map(ControlResponse::Watches)
                .map_err(ControlError::from),
            ControlRequest::CancelWatchesForTarget {
                target_thread_id,
                reason,
            } => {
                let res = cancel_undelivered_watches_for_target(
                    &mut self.db,
                    &target_thread_id,
                    reason.as_deref().unwrap_or("目标会话监听已主动取消"),
                    now,
                );
                if let Ok(ref cancelled) = res {
                    let mut parents = HashSet::new();
                    for w in cancelled {
                        if parents.insert(w.notify_thread_id.clone()) {
                            self.emit_thread_watch_count_updated(&w.notify_thread_id);
                        }
                    }
                }
                res.map(ControlResponse::WatchesUpdated)
                    .map_err(ControlError::from)
            }
            ControlRequest::RegisterThreadTimer(req) => self
                .register_thread_timer_and_notify(&req, now)
                .map(ControlResponse::ThreadTimerRegistered)
                .map_err(ControlError::from),
            ControlRequest::ListThreadTimers { filter } => self
                .db
                .list_thread_timers(&filter)
                .map(ControlResponse::ThreadTimers)
                .map_err(ControlError::from),
            ControlRequest::CancelThreadTimer {
                timer_id,
                thread_id,
                reason,
            } => {
                let res = self.db.cancel_thread_timer(
                    &timer_id,
                    thread_id.as_deref(),
                    reason.as_deref(),
                    now,
                );
                if let Ok(Some(ref cancelled)) = res {
                    self.emit_thread_timers_updated(&cancelled.thread_id);
                }
                res.map(ControlResponse::ThreadTimerCancelled)
                    .map_err(ControlError::from)
            }
            ControlRequest::ExecuteSessionTool {
                caller_thread_id,
                harness,
                caller_principal,
                command,
                arguments,
            } => {
                if let Some(reply_tx) = self.try_dispatch_remote_session_tool(
                    &caller_thread_id,
                    &caller_principal,
                    command,
                    &arguments,
                    reply_tx,
                    now,
                ) {
                    let reply = self.handle_session_control_tool(
                        &caller_thread_id,
                        harness,
                        &caller_principal,
                        command,
                        &arguments,
                        now,
                    );
                    let _ = reply_tx.send(Ok(ControlResponse::SessionToolResult(reply)));
                }
                return;
            }
            ControlRequest::PeerRpcCall {
                caller_host_id,
                caller_fp,
                conn_id,
                method,
                params,
            } => {
                let ctx = crate::peer::PeerContext {
                    caller_host_id,
                    caller_fp,
                    conn_id,
                };
                self.handle_peer_rpc_control_call(&ctx, &method, params, reply_tx, now);
                return;
            }
            ControlRequest::HasActivePeerInvite => Ok(ControlResponse::HasActivePeerInvite(
                self.db.has_active_peer_invite(now).unwrap_or(false),
            )),
            ControlRequest::RedeemPeerInviteEnrollment {
                invite_id,
                secret,
                peer_host_id,
                peer_cert_fp,
                peer_display_name,
            } => Ok(ControlResponse::PeerInviteRedeemed(
                self.handle_redeem_peer_invite_enrollment(
                    invite_id,
                    secret,
                    peer_host_id,
                    peer_cert_fp,
                    peer_display_name,
                    now,
                ),
            )),
            ControlRequest::McpBridgeCall(action) => Ok(ControlResponse::McpBridgeResult(
                self.handle_mcp_bridge_action(action, now),
            )),
            #[cfg(test)]
            ControlRequest::InspectAgyCurrentMode { thread_id } => Ok(
                ControlResponse::AgyCurrentMode(self.agy_current_modes.get(&thread_id).cloned()),
            ),
            #[cfg(test)]
            ControlRequest::InspectAgyConfigOptions { thread_id } => Ok(
                ControlResponse::AgyConfigOptions(
                    self.agy_config_options.get(&thread_id).cloned(),
                ),
            ),
            #[cfg(test)]
            ControlRequest::InspectAgyHasLiveClient { thread_id } => Ok(
                ControlResponse::AgyHasLiveClient(self.agy_clients.contains_key(&thread_id)),
            ),
            #[cfg(test)]
            ControlRequest::ShutdownAgyClientForColdResumeTest { thread_id } => {
                self.shutdown_agy_client_for_permission_restart(&thread_id);
                Ok(ControlResponse::AgyHasLiveClient(
                    self.agy_clients.contains_key(&thread_id),
                ))
            }
            #[cfg(test)]
            ControlRequest::InspectAgySessionId { thread_id } => Ok(
                ControlResponse::AgyOptionalString(self.agy_session_ids.get(&thread_id).cloned()),
            ),
            #[cfg(test)]
            ControlRequest::InspectAgyPendingModeRestore { thread_id } => Ok(
                ControlResponse::AgyOptionalString(
                    self.agy_pending_mode_restore.get(&thread_id).cloned(),
                ),
            ),
            #[cfg(test)]
            ControlRequest::SetAgyPendingModeRestoreTest { thread_id, mode_id } => {
                match mode_id {
                    Some(mode) => {
                        self.agy_pending_mode_restore.insert(thread_id.clone(), mode);
                    }
                    None => {
                        self.agy_pending_mode_restore.remove(&thread_id);
                    }
                }
                Ok(ControlResponse::AgyOptionalString(
                    self.agy_pending_mode_restore.get(&thread_id).cloned(),
                ))
            }
            #[cfg(test)]
            ControlRequest::InspectAgyPendingInteractionCount { thread_id } => {
                let count = self
                    .pending_agy_interactions
                    .values()
                    .filter(|p| p.local_thread_id == thread_id)
                    .count();
                Ok(ControlResponse::AgyPendingInteractionCount(count))
            }
            #[cfg(test)]
            ControlRequest::InspectAgyLiveOpenedModelFamily { thread_id } => {
                let family = self
                    .agy_clients
                    .get(&thread_id)
                    .and_then(|c| c.opened_model_family())
                    .map(|f| f.code().to_string());
                Ok(ControlResponse::AgyOptionalString(family))
            }
            #[cfg(test)]
            ControlRequest::InspectAgyBackgroundCounts { thread_id } => {
                let tracker = self.agy_background_trackers.get(&thread_id);
                let detached_task_count =
                    tracker.map_or(0, AgyBackgroundTracker::active_task_count);
                let running_subagent_count =
                    tracker.map_or(0, AgyBackgroundTracker::running_subagent_count);
                let wake_observing = self
                    .agy_wake_observers
                    .get(&thread_id)
                    .is_some_and(AgyWakeObserver::is_observing);
                Ok(ControlResponse::AgyBackgroundCounts {
                    detached_task_count,
                    running_subagent_count,
                    wake_observing,
                })
            }
            #[cfg(test)]
            ControlRequest::InspectAgyPendingRecycle { thread_id } => Ok(
                ControlResponse::AgyPendingRecycle(
                    self.agy_pending_recycle_threads.contains_key(&thread_id),
                ),
            ),
        };
        let _ = reply_tx.send(response);
    }

    fn handle_redeem_peer_invite_enrollment(
        &mut self,
        invite_id: String,
        secret: String,
        peer_host_id: String,
        peer_cert_fp: String,
        peer_display_name: String,
        now: i64,
    ) -> crate::peer::PeerInviteRedeemResponse {
        use crate::peer::{PeerInviteRedeemResponse, constant_time_eq_ascii};

        let invite_id = invite_id.trim().to_string();
        if invite_id.is_empty() {
            return PeerInviteRedeemResponse::err(
                "invalid_request",
                "invite_id must not be empty",
            );
        }
        let peer_display_name = peer_display_name.trim().to_string();
        if peer_display_name.is_empty() {
            return PeerInviteRedeemResponse::err(
                "invalid_request",
                "peer_display_name must not be empty",
            );
        }

        let invite = match self.db.get_peer_invite(&invite_id) {
            Ok(Some(inv)) => inv,
            Ok(None) => {
                return PeerInviteRedeemResponse::err(
                    "invite_not_found",
                    format!("peer invite '{invite_id}' not found"),
                );
            }
            Err(err) => {
                return PeerInviteRedeemResponse::err("store_error", err.to_string());
            }
        };

        if invite.issuer_host_id != self.host_identity.host_id()
            || !constant_time_eq_ascii(&invite.issuer_fp, self.host_identity.cert_sha256())
        {
            return PeerInviteRedeemResponse::err(
                "issuer_mismatch",
                "invite does not belong to this host identity",
            );
        }

        let redeem_params = crate::store::RedeemPeerInviteParams {
            invite_id: invite.invite_id.clone(),
            secret,
            grant_digest: invite.grant_digest.clone(),
            peer_host_id: peer_host_id.clone(),
            peer_display_name,
            peer_fp: peer_cert_fp.clone(),
            peer_endpoints: Vec::new(),
            peer_relay_url: None,
        };

        let grant = match self.db.redeem_peer_invite_tx(&redeem_params, now) {
            Ok(grant) => grant,
            Err(err) => {
                let msg = err.to_string();
                let code = if msg.contains("invite_expired") {
                    "invite_expired"
                } else if msg.contains("invite_cancelled") {
                    "invite_cancelled"
                } else if msg.contains("invite_already_redeemed") {
                    "invite_already_redeemed"
                } else if msg.contains("invite_secret_mismatch") {
                    "secret_mismatch"
                } else if msg.contains("peer_revoked") {
                    "peer_revoked"
                } else if msg.contains("peer_fingerprint_mismatch") {
                    "peer_fingerprint_mismatch"
                } else if msg.contains("peer_fingerprint_conflict") {
                    "peer_fingerprint_conflict"
                } else if msg.contains("self_pairing_forbidden") {
                    "self_pairing_forbidden"
                } else if msg.contains("grant_digest_mismatch") {
                    "grant_digest_mismatch"
                } else if msg.contains("workspace_not_shared") {
                    "workspace_not_shared"
                } else if msg.contains("invite_not_found") {
                    "invite_not_found"
                } else {
                    "redeem_failed"
                };
                return PeerInviteRedeemResponse::err(code, msg);
            }
        };

        let _ = self.peer_trust_store.sync_from_db(&self.db);
        if let Ok(peers) = self.db.list_paired_peers(true)
            && let Some(peer) = peers.iter().find(|p| p.host_id == peer_host_id).cloned()
        {
            self.emit(CoreEvent::PeerPaired { peer, peers });
        }
        self.emit(CoreEvent::PeerGrantUpdated {
            grant: grant.clone(),
        });

        let issuer_name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.host_identity.host_id().to_string());

        PeerInviteRedeemResponse::ok(
            invite.invite_id,
            peer_host_id,
            peer_cert_fp,
            grant.version,
            grant.digest_hex(),
            self.host_identity.host_id().to_string(),
            issuer_name,
        )
    }

    pub(super) fn build_session_control_env(
        &self,
        local_tid: &str,
        harness: HarnessKind,
    ) -> Vec<(String, String)> {
        let pid = std::process::id().to_string();
        let mut env = vec![(ENV_P4D_PARENT_PID.to_string(), pid)];
        if let Some(ref pipe_name) = self.control_pipe_name
            && let Ok(cred) = self.session_credentials.issue(local_tid, harness, None)
        {
            env.push((ENV_P4D_CONTROL_PIPE.to_string(), pipe_name.clone()));
            env.push((ENV_P4D_SESSION_TOKEN.to_string(), cred.token));
            if let Some(cli_path) = discover_workbench_cli_binary() {
                let cli_path_str = cli_path.to_string_lossy().into_owned();
                env.push((ENV_P4D_CLI_PATH.to_string(), cli_path_str));
            }
        }
        env
    }

    pub(super) fn extract_thread_reference_excerpt(
        &self,
        target_draft_key: String,
        reference: &ThreadReference,
        max_bytes: usize,
        now: i64,
    ) -> ThreadReferenceExcerpt {
        let budget = if max_bytes == 0 {
            DEFAULT_MANUAL_EXCERPT_MAX_BYTES
        } else {
            max_bytes.min(MAX_MANUAL_EXCERPT_BYTES)
        };
        let canonical_uri = reference.canonical_uri();

        if reference.is_remote() {
            return ThreadReferenceExcerpt {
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
                    "远端主机 '{}' 离线或未连通，暂无法拉取会话摘录",
                    reference.host_id.as_deref().unwrap_or("remote")
                )),
            };
        }

        let target_tid = if !reference.thread_id.trim().is_empty() {
            reference.thread_id.trim().to_string()
        } else {
            match parse_thread_reference_target(&reference.uri) {
                Ok(parsed) if parsed.host_id.is_none() => parsed.thread_id,
                _ => {
                    return ThreadReferenceExcerpt {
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
                        unavailable_reason: Some("无效的引用会话标识".to_string()),
                    };
                }
            }
        };

        let meta = self.db.get_thread_metadata(&target_tid, now).ok().flatten();
        let title = meta
            .as_ref()
            .map(|m| m.title.clone())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| reference.title.clone());
        let harness = meta.as_ref().map(|m| m.harness).unwrap_or(reference.harness);

        if let Ok(result_view) = self.db.read_thread_result(&target_tid, budget)
            && let Some(item) = result_view.result
        {
            return ThreadReferenceExcerpt {
                target_draft_key,
                thread_id: target_tid,
                uri: canonical_uri,
                title,
                harness,
                excerpt: item.content,
                item_seq: Some(item.item_seq),
                byte_len: item.byte_len,
                truncated: item.truncated,
                available: true,
                unavailable_reason: None,
            };
        }

        if let Ok(msg_view) = self
            .db
            .read_thread_messages(&target_tid, None, None, 1, budget)
            && let Some(last_msg) = msg_view.messages.into_iter().last()
        {
            return ThreadReferenceExcerpt {
                target_draft_key,
                thread_id: target_tid,
                uri: canonical_uri,
                title,
                harness,
                excerpt: last_msg.content,
                item_seq: Some(last_msg.item_seq),
                byte_len: last_msg.byte_len,
                truncated: last_msg.truncated,
                available: true,
                unavailable_reason: None,
            };
        }

        ThreadReferenceExcerpt {
            target_draft_key,
            thread_id: target_tid,
            uri: canonical_uri,
            title,
            harness,
            excerpt: String::new(),
            item_seq: None,
            byte_len: 0,
            truncated: false,
            available: false,
            unavailable_reason: Some("该引用会话尚无可摘录的已提交消息".to_string()),
        }
    }

    pub(super) fn has_harness_factory(&self, harness: HarnessKind) -> bool {
        match harness {
            HarnessKind::Codex => self.codex_factory.is_some(),
            HarnessKind::Pi => self.pi_factory.is_some(),
            h if h.is_acp() => self.acp_factory_for(h).is_some(),
            _ => false,
        }
    }

    /// After a brand-new local `delegate_start` is registered, automatically creates the child
    /// thread with `SubmitOrigin::Delegation` (zero focus steal, zero draft clear), transitions
    /// `delegation_requests` to `Dispatching`, dispatches to the target Harness, and returns the
    /// refreshed tool response containing `child_thread_id` and latest phase (`M4-10`).
    pub(super) fn maybe_dispatch_registered_delegation(
        &mut self,
        caller: &VerifiedToolCaller,
        arguments: &serde_json::Value,
        resp: CodexDynamicToolCallResponse,
        now: i64,
    ) -> CodexDynamicToolCallResponse {
        if !resp.success {
            return resp;
        }
        let Some(mut body) = resp
            .content_items
            .first()
            .and_then(|item| match item {
                CodexDynamicToolOutputItem::InputText { text } => {
                    serde_json::from_str::<serde_json::Value>(text).ok()
                }
            })
        else {
            return resp;
        };
        let watch_opt = parse_delegate_watch_option(arguments).ok();
        let watch_enabled = watch_opt.is_some_and(|opt| opt.enabled);
        if body
            .get("deduplicated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            if watch_enabled
                && let Some(delegation_val) = body.get("delegation")
                && let Some(child_tid) = delegation_val
                    .get("child_thread_id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            {
                let del_id = delegation_val
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let req = RegisterWatchRequest {
                    delegation_request_id: del_id,
                    target_thread_id: child_tid.to_string(),
                    target_host_id: delegation_val
                        .get("target_host_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    notify_thread_id: caller.thread_id.clone(),
                    timeout_ms: None,
                };
                match self.register_watch_and_maybe_drain(&req, now) {
                    Ok(outcome) => {
                        if let Ok(wval) = serde_json::to_value(outcome.record()) {
                            body["watch"] = wval;
                            return CodexDynamicToolCallResponse::ok_json(&body);
                        }
                    }
                    Err(err) => {
                        body["watch"] = serde_json::json!({
                            "not_registered": true,
                            "reason": err.to_string(),
                        });
                        return CodexDynamicToolCallResponse::ok_json(&body);
                    }
                }
            }
            return resp;
        }
        let Some(delegation_val) = body.get("delegation") else {
            return resp;
        };
        if delegation_val
            .get("phase")
            .and_then(serde_json::Value::as_str)
            != Some("registered")
        {
            return resp;
        }
        if delegation_val
            .get("target_host_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|h| !h.trim().is_empty())
        {
            return resp;
        }
        let Some(delegation_id) = delegation_val
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        else {
            return resp;
        };
        let Some(workspace_id) = delegation_val
            .get("workspace_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        else {
            return resp;
        };
        let Some(target_harness) = delegation_val
            .get("harness")
            .and_then(serde_json::Value::as_str)
            .and_then(HarnessKind::from_code)
        else {
            return resp;
        };
        let frozen_snapshot = delegation_val
            .get("resolved_execution_snapshot_json")
            .and_then(serde_json::Value::as_str)
            .and_then(|raw| {
                serde_json::from_str::<crate::context::ResolvedExecutionSnapshot>(raw).ok()
            });
        let route_kind = frozen_snapshot
            .as_ref()
            .map(|s| s.route_kind)
            .unwrap_or(crate::context::DelegationRouteKind::Execute);
        let is_review_route = route_kind == crate::context::DelegationRouteKind::Review;
        let brief_id = frozen_snapshot
            .as_ref()
            .and_then(|s| s.brief_id.clone())
            .or_else(|| {
                delegation_val
                    .get("brief_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            });

        if is_review_route {
            if target_harness != HarnessKind::Codex
                || !self.has_codex_factory_for_role(CodexClientRole::ReadOnlyReview)
            {
                let msg = "独立只读验收仅支持 Codex 且需启用隔离只读验收客户端";
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "readonly_unsupported_for_harness",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            }
        } else if !self.has_harness_factory(target_harness) {
            return resp;
        }

        let Some(mut prompt) = frozen_snapshot
            .as_ref()
            .map(|s| s.effective_prompt.clone())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                arguments
                    .get("prompt")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        else {
            return resp;
        };
        let (model_id, thinking_level) = match frozen_snapshot.as_ref() {
            Some(snap) => (snap.model_id.clone(), snap.thinking_level),
            None => parse_delegate_model_and_thinking(arguments).unwrap_or((None, None)),
        };

        // WO-160 (R3-P1-05): Phase 1 baseline verification for `--route review` BEFORE spawning
        // the read-only review child session.
        let mut created_verification_id: Option<String> = None;
        let mut review_locked_cwd: Option<(String, Option<String>)> = None;
        if is_review_route {
            let Some(exec_del_id) = frozen_snapshot
                .as_ref()
                .and_then(|s| s.execution_delegation_id.clone())
                .filter(|s| !s.trim().is_empty())
            else {
                let msg = "独立验收路线（--route review）必须提供已结算的 execution_delegation_id";
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "missing_execution_delegation_id",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            };
            let Ok(Some(exec_del)) = get_delegation(&self.db, &exec_del_id) else {
                let msg = format!("执行委派 '{exec_del_id}' 不存在");
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 404,
                    "error": "execution_delegation_not_found",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            };
            // WO-160 (P1-08): Defense-in-depth authorization, route, and workspace checks.
            let owned = exec_del.caller_principal == caller.caller_principal
                || exec_del.parent_thread_id.as_deref() == Some(caller.thread_id.as_str());
            if !owned {
                let msg = format!("无权验收不属于当前调用方的执行委派 '{exec_del_id}'");
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 403,
                    "error": "forbidden",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            }
            if !exec_del
                .route_kind
                .eq_ignore_ascii_case(crate::context::DelegationRouteKind::Execute.code())
            {
                let msg = format!(
                    "执行委派 '{exec_del_id}' 属于 '{}' 路线，验收委派仅允许指向 execute 路线",
                    exec_del.route_kind
                );
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_execution_delegation_route",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            }
            if exec_del.workspace_id != workspace_id {
                let msg = format!(
                    "验收委派所属项目 '{workspace_id}' 与执行委派所属项目 '{}' 不一致，已拒绝",
                    exec_del.workspace_id
                );
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "review_workspace_mismatch",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            }
            if exec_del.phase != DelegationPhase::Succeeded {
                let msg = format!(
                    "执行委派 '{exec_del_id}' 尚未达到 Succeeded 终态（当前为 {}），禁止启动验收",
                    exec_del.phase.code()
                );
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 409,
                    "error": "execution_not_settled",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            }
            let (Some(exec_tid), Some(cursor_seq), Some(item_id), Some(result_sha)) = (
                exec_del.child_thread_id.clone(),
                exec_del.result_cursor_seq,
                exec_del.settled_result_item_id.clone(),
                exec_del.settled_result_sha256.clone(),
            ) else {
                let msg = format!(
                    "执行委派 '{exec_del_id}' 缺少精确结果锚点（cursor_seq / item_id / sha256），无法证明验收对象归属"
                );
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 409,
                    "error": "execution_result_unverifiable",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            };
            let exec_is_running = self
                .db
                .get_thread_metadata(&exec_tid, now)
                .ok()
                .flatten()
                .is_some_and(|m| matches!(m.state, ThreadRunState::Running { .. }));
            let has_later = self
                .db
                .has_later_execution_turns_or_delegations(&exec_tid, cursor_seq, &exec_del_id)
                .unwrap_or(true);
            if exec_is_running || has_later {
                let msg = format!(
                    "执行会话 '{exec_tid}' 正在运行或已产生超越游标 {cursor_seq} 的后续执行回合，原执行委派 '{exec_del_id}' 已被覆盖，拒绝误验新结果"
                );
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 409,
                    "error": "execution_superseded_by_later_turn",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            }
            let exact_res = self
                .db
                .read_thread_result_at_cursor(&exec_tid, cursor_seq, &item_id)
                .ok()
                .flatten();
            if exact_res.as_ref().is_none_or(|(_, sha)| sha != &result_sha) {
                let msg = format!(
                    "执行委派 '{exec_del_id}' 的锚定结果在游标 {cursor_seq} 处已漂移或缺失，拒绝启动验收"
                );
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 409,
                    "error": "execution_result_unverifiable",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            }
            let Some(exec_cwd) = self
                .db
                .get_thread_working_dir(&exec_tid)
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty())
            else {
                let msg = format!("无法锁定执行会话 '{exec_tid}' 的真实工作目录（execution_cwd）");
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 409,
                    "error": "execution_cwd_missing",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            };
            let exec_wt_branch = self
                .db
                .get_thread_worktree(&exec_tid)
                .ok()
                .flatten()
                .map(|w| w.branch);
            // Collect bounded start workspace content fingerprint on a dedicated worker thread
            // so SQLite & main stack stay clean (`10s / 64 MiB`).
            let cwd_for_fp = PathBuf::from(&exec_cwd);
            let fp_res = thread::Builder::new()
                .name("p4d-review-start-fp".to_string())
                .spawn(move || {
                    crate::context::compute_workspace_content_fingerprint(
                        &cwd_for_fp,
                        crate::context::WORKSPACE_FINGERPRINT_TIMEOUT,
                        crate::context::WORKSPACE_FINGERPRINT_MAX_BYTES,
                    )
                })
                .ok()
                .and_then(|h| h.join().ok())
                .unwrap_or_else(|| Err("failed to join start fingerprint thread".to_string()));
            let start_fingerprint = match fp_res {
                Ok(fp) => fp,
                Err(fp_err) => {
                    let msg = format!(
                        "采集执行目录 '{exec_cwd}' 开始工作区指纹失败（{fp_err}），已拒绝启动独立验收"
                    );
                    let _ = mark_terminal(
                        &mut self.db,
                        &delegation_id,
                        DelegationPhase::Failed,
                        None,
                        Some(&msg),
                        now,
                    );
                    return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": 500,
                        "error": "workspace_fingerprint_failed",
                        "message": msg,
                        "caller_thread_id": caller.thread_id,
                        "delegation_id": delegation_id,
                    }));
                }
            };
            let req_rev = self
                .db
                .get_thread_context_state(&exec_tid)
                .ok()
                .flatten()
                .map_or(0, |s| s.thread_facts_revision);
            let effective_brief_id = brief_id.clone().or(exec_del.brief_id.clone());
            let brief_digest = effective_brief_id.as_deref().and_then(|bid| {
                self.db
                    .get_delegation_brief(bid)
                    .ok()
                    .flatten()
                    .map(|b| b.content_sha256)
            });
            let exec_actual_model = exec_del
                .actual_model_id
                .clone()
                .or(exec_del.requested_model_id.clone())
                .or_else(|| {
                    self.db
                        .get_thread_metadata(&exec_tid, now)
                        .ok()
                        .flatten()
                        .and_then(|m| m.model_id)
                });
            let require_distinct = frozen_snapshot
                .as_ref()
                .is_some_and(|s| s.require_distinct_model);
            match self.db.create_delegation_verification_baseline(
                &crate::store::CreateVerificationBaselineParams {
                    execution_delegation_id: exec_del_id.clone(),
                    execution_thread_id: exec_tid.clone(),
                    execution_cwd: exec_cwd.clone(),
                    execution_worktree_branch: exec_wt_branch.clone(),
                    execution_result_cursor_seq: cursor_seq,
                    execution_result_item_id: item_id,
                    execution_result_sha256: result_sha,
                    execution_turn_ref: exec_del.settled_turn_ref.clone(),
                    requirements_revision: req_rev,
                    brief_id: effective_brief_id,
                    brief_digest,
                    workspace_content_fingerprint: start_fingerprint,
                    actual_execution_model: exec_actual_model,
                    require_distinct_model: require_distinct,
                },
                now,
            ) {
                Ok(ver) => {
                    body["verification_id"] = serde_json::json!(ver.verification_id);
                    prompt = format!(
                        "{prompt}\n\n[独立只读验收上下文]\nverification_id: {}\nexecution_delegation_id: {}\nexecution_thread_id: {}\nexecution_result_cursor_seq: {}\n请在完成只读核查后，务必在本回合内调用 `review_submit_verdict` 提交候选裁决（status: passed|failed, summary）。",
                        ver.verification_id, exec_del_id, exec_tid, cursor_seq
                    );
                    created_verification_id = Some(ver.verification_id);
                    review_locked_cwd = Some((exec_cwd, exec_wt_branch));
                }
                Err(err) => {
                    let msg = format!("创建验收基线失败：{err}");
                    let _ = mark_terminal(
                        &mut self.db,
                        &delegation_id,
                        DelegationPhase::Failed,
                        None,
                        Some(&msg),
                        now,
                    );
                    return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": 500,
                        "error": "verification_baseline_failed",
                        "message": msg,
                        "caller_thread_id": caller.thread_id,
                        "delegation_id": delegation_id,
                    }));
                }
            }
        }
        let worktree_spec = match parse_delegate_worktree_spec(arguments) {
            Ok(spec) => spec,
            Err(err) => {
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&err.to_string()),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": err.status_code(),
                    "error": err.error_code(),
                    "message": err.to_string(),
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            }
        };

        let provisioned_worktree = if let Some(ref spec) = worktree_spec {
            if let Err(err) = ensure_worktree_allowed(&self.db, &workspace_id) {
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&err.to_string()),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": err.status_code(),
                    "error": err.error_code(),
                    "message": err.to_string(),
                    "caller_thread_id": caller.thread_id,
                    "workspace_id": workspace_id,
                    "delegation_id": delegation_id,
                }));
            }
            let Some(project_path) = self.db.get_project_path(&workspace_id).ok().flatten() else {
                let msg = format!("workspace '{workspace_id}' path not found for worktree provisioning");
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&msg),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 404,
                    "error": "workspace_not_found",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                    "delegation_id": delegation_id,
                }));
            };
            if let Err(err) =
                crate::delegation::ensure_worktree_allowed_for_path(&self.db, &project_path)
            {
                let _ = mark_terminal(
                    &mut self.db,
                    &delegation_id,
                    DelegationPhase::Failed,
                    None,
                    Some(&err.to_string()),
                    now,
                );
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": err.status_code(),
                    "error": err.error_code(),
                    "message": err.to_string(),
                    "caller_thread_id": caller.thread_id,
                    "workspace_id": workspace_id,
                    "delegation_id": delegation_id,
                }));
            }
            match provision_managed_worktree(std::path::Path::new(&project_path), spec) {
                Ok(wt) => Some(wt),
                Err(err) => {
                    let _ = mark_terminal(
                        &mut self.db,
                        &delegation_id,
                        DelegationPhase::Failed,
                        None,
                        Some(&err.to_string()),
                        now,
                    );
                    return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": err.status_code(),
                        "error": err.error_code(),
                        "message": err.to_string(),
                        "caller_thread_id": caller.thread_id,
                        "workspace_id": workspace_id,
                        "delegation_id": delegation_id,
                    }));
                }
            }
        } else {
            None
        };

        let parent_meta = self
            .db
            .get_thread_metadata(&caller.thread_id, now)
            .ok()
            .flatten();
        let parent_harness = parent_meta.as_ref().map(|m| m.harness);
        let inherited_permission_mode = match parent_harness {
            Some(HarnessKind::Codex) => {
                let parent_mode = self
                    .db
                    .get_thread_permission_mode(&caller.thread_id)
                    .ok()
                    .flatten()
                    .or_else(|| parent_meta.and_then(|m| m.permission_mode));
                parent_mode.as_deref().and_then(|mode| {
                    // B3: Codex parent inherits ONLY on canonical/legacy full-access;
                    // dirty bare `"auto"` or `"codex-auto"` MUST NEVER escalate.
                    if !crate::model::is_codex_full_access_mode(mode) {
                        return None;
                    }
                    match target_harness {
                        HarnessKind::Codex => {
                            Some(crate::model::CODEX_MODE_FULL_ACCESS.to_string())
                        }
                        HarnessKind::Agy => {
                            Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string())
                        }
                        HarnessKind::Pi
                        | HarnessKind::OpenCode
                        | HarnessKind::QwenCode
                        | HarnessKind::Kilo
                        | HarnessKind::Omp
                        | HarnessKind::Cline => None,
                    }
                })
            }
            Some(HarnessKind::Agy) => {
                let parent_mode = self
                    .agy_current_modes
                    .get(&caller.thread_id)
                    .cloned()
                    .or_else(|| {
                        self.db
                            .get_thread_permission_mode(&caller.thread_id)
                            .ok()
                            .flatten()
                    })
                    .or_else(|| parent_meta.and_then(|m| m.permission_mode))
                    .map(|m| crate::model::AgyModeOption::normalize_mode_id(&m))
                    .filter(|m| !m.is_empty());
                parent_mode.as_deref().and_then(|mode| {
                    if !crate::model::AgyModeOption::is_skip_permissions_delegation_mode(mode) {
                        return None;
                    }
                    match target_harness {
                        HarnessKind::Codex => {
                            Some(crate::model::CODEX_MODE_FULL_ACCESS.to_string())
                        }
                        HarnessKind::Agy => Some(mode.to_string()),
                        HarnessKind::Pi
                        | HarnessKind::OpenCode
                        | HarnessKind::QwenCode
                        | HarnessKind::Kilo
                        | HarnessKind::Omp
                        | HarnessKind::Cline => None,
                    }
                })
            }
            Some(
                HarnessKind::Pi
                | HarnessKind::OpenCode
                | HarnessKind::QwenCode
                | HarnessKind::Kilo
                | HarnessKind::Omp
                | HarnessKind::Cline,
            )
            | None => None,
        };

        let origin = SubmitOrigin::Delegation {
            request_id: delegation_id.clone(),
            parent_thread_id: caller.thread_id.clone(),
        };
        let (mut child_thread, user_item, created_new_thread) = if is_review_route {
            // WO-160 (P1-09): Create `readonly_review` child thread, lock strict read-only
            // permission mode, bind locked worktree, bind `delegation_verifications`, and attach
            // optional brief atomically inside ONE SQLite `IMMEDIATE` transaction; any failure
            // rolls back completely and blocks dispatch!
            let locked_wt = review_locked_cwd
                .as_ref()
                .and_then(|(cwd, branch)| branch.as_deref().map(|b| (cwd.as_str(), b)));
            match self.db.create_readonly_review_child_thread_atomic(
                &workspace_id,
                &prompt,
                target_harness,
                model_id.as_deref(),
                thinking_level,
                &origin,
                locked_wt,
                created_verification_id.as_deref(),
                &delegation_id,
                brief_id.as_deref(),
                now,
            ) {
                Ok(created) => created,
                Err(err) => {
                    let msg = format!("原子初始化只读验收子线程失败（已回滚并禁止派发）：{err}");
                    if let Some(ref ver_id) = created_verification_id {
                        let _ = self
                            .db
                            .finalize_verification_unchecked_by_id(ver_id, &msg, now);
                    }
                    let _ = mark_terminal(
                        &mut self.db,
                        &delegation_id,
                        DelegationPhase::Failed,
                        None,
                        Some(&msg),
                        now,
                    );
                    return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": 500,
                        "error": "review_thread_init_failed",
                        "message": msg,
                        "caller_thread_id": caller.thread_id,
                        "delegation_id": delegation_id,
                    }));
                }
            }
        } else {
            let created = match self.db.submit_prompt(
                &workspace_id,
                None,
                &prompt,
                target_harness,
                model_id.as_deref(),
                thinking_level,
                &origin,
                now,
            ) {
                Ok(c) => c,
                Err(err) => {
                    let msg = format!("创建执行子线程失败：{err}");
                    let _ = mark_terminal(
                        &mut self.db,
                        &delegation_id,
                        DelegationPhase::Failed,
                        None,
                        Some(&msg),
                        now,
                    );
                    return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": 500,
                        "error": "child_thread_init_failed",
                        "message": msg,
                        "caller_thread_id": caller.thread_id,
                        "delegation_id": delegation_id,
                    }));
                }
            };
            let (mut ct, ui, is_new) = created;
            if let Some(ref mode) = inherited_permission_mode {
                let _ = self
                    .db
                    .update_thread_permission_mode(&ct.id, Some(mode), now);
                ct.permission_mode = Some(mode.clone());
            }
            if let Some(ref bid) = brief_id {
                let _ = self
                    .db
                    .attach_brief_child_thread(bid, &delegation_id, &ct.id, now);
            }
            (ct, ui, is_new)
        };

        if let Some(ref wt) = provisioned_worktree {
            let _ = self.db.set_thread_worktree(
                &child_thread.id,
                &wt.path,
                &wt.branch,
                wt.base_ref.as_deref(),
                now,
            );
            let _ = set_delegation_worktree_path(&mut self.db, &delegation_id, &wt.path, now);
            body["worktree_path"] = serde_json::json!(wt.path);
            body["worktree_branch"] = serde_json::json!(wt.branch);
            body["worktree_base_ref"] = serde_json::json!(wt.base_ref);
        }

        if let Ok(dispatched) = mark_dispatching(
            &mut self.db,
            &delegation_id,
            Some(&child_thread.id),
            now,
        ) {
            child_thread.parent_thread_id = dispatched.parent_thread_id.clone();
            child_thread.delegation_request_id = Some(dispatched.id.clone());
            child_thread.delegation_phase = Some(dispatched.phase);
            self.active_delegations_by_child
                .insert(child_thread.id.clone(), delegation_id.clone());
        }

        self.emit(CoreEvent::PromptSubmitted {
            thread: child_thread.clone(),
            user_item,
            created_new_thread,
            origin,
        });
        if let Some(ref wt) = provisioned_worktree {
            self.emit(CoreEvent::ThreadWorktreeUpdated {
                thread_id: child_thread.id.clone(),
                worktree: wt.to_thread_info(),
            });
        }

        // M5-02: Register durable watch BEFORE dispatching child prompt so instant completions
        // never race ahead of watch arming; watch failure never invalidates the delegation.
        let mut attached_watch_json: Option<serde_json::Value> = None;
        if watch_enabled {
            let watch_req = RegisterWatchRequest {
                delegation_request_id: Some(delegation_id.clone()),
                target_thread_id: child_thread.id.clone(),
                target_host_id: None,
                notify_thread_id: caller.thread_id.clone(),
                timeout_ms: None,
            };
            match register_watch(&mut self.db, &watch_req, None, now) {
                Ok(outcome) => {
                    self.emit_thread_watch_count_updated(&caller.thread_id);
                    attached_watch_json = serde_json::to_value(outcome.record()).ok();
                }
                Err(err) => {
                    attached_watch_json = Some(serde_json::json!({
                        "not_registered": true,
                        "reason": err.to_string(),
                    }));
                }
            }
        }

        self.enqueue_and_dispatch_prompt(child_thread, prompt, model_id, thinking_level, now);

        if let Some(wjson) = attached_watch_json {
            body["watch"] = wjson;
        }
        if let Ok(Some(latest_record)) = get_delegation(&self.db, &delegation_id)
            && let Ok(val) = serde_json::to_value(&latest_record)
        {
            body["delegation"] = val;
            return CodexDynamicToolCallResponse::ok_json(&body);
        }
        if body.get("watch").is_some() {
            return CodexDynamicToolCallResponse::ok_json(&body);
        }
        resp
    }

    pub(super) fn resolve_active_delegation_id(&self, child_thread_id: &str) -> Option<String> {
        if let Some(id) = self.active_delegations_by_child.get(child_thread_id) {
            return Some(id.clone());
        }
        let (_, del_id) = self.thread_lineage(child_thread_id);
        del_id.filter(|id| {
            get_delegation(&self.db, id)
                .ok()
                .flatten()
                .is_some_and(|rec| {
                    matches!(
                        rec.phase,
                        DelegationPhase::Registered
                            | DelegationPhase::Dispatching
                            | DelegationPhase::Accepted
                    )
                })
        })
    }

    fn emit_delegation_summary(&self, child_thread_id: &str, now: i64) {
        // ThreadStateUpdated carries no phase. Reuse the lightweight summary merge
        // without changing selection or replacing the active transcript.
        if let Ok(Some(thread)) = self.db.get_thread_metadata(child_thread_id, now) {
            self.emit(CoreEvent::PinnedThreadsHydrated {
                threads: vec![thread],
            });
        }
    }

    pub(super) fn record_delegation_accepted_for_child(
        &mut self,
        child_thread_id: &str,
        evidence: NativeAcceptanceEvidence,
        now: i64,
    ) {
        let Some(delegation_id) = self.resolve_active_delegation_id(child_thread_id) else {
            return;
        };
        if let Ok(Some(existing)) = get_delegation(&self.db, &delegation_id)
            && existing.phase == DelegationPhase::Dispatching
            && mark_accepted(
                &mut self.db,
                &delegation_id,
                Some(child_thread_id),
                &evidence,
                now,
            )
            .is_ok()
        {
            self.emit_delegation_summary(child_thread_id, now);
        }
    }

    pub(super) fn record_delegation_unknown_dispatch_for_child(
        &mut self,
        child_thread_id: &str,
        reason: &str,
        now: i64,
    ) {
        let Some(delegation_id) = self.resolve_active_delegation_id(child_thread_id) else {
            return;
        };
        if let Ok(Some(existing)) = get_delegation(&self.db, &delegation_id)
            && existing.phase == DelegationPhase::Dispatching
            && existing.native_acceptance.is_none()
            && mark_unknown_dispatch(&mut self.db, &delegation_id, reason, now).is_ok()
        {
            self.active_delegations_by_child.remove(child_thread_id);
            self.emit_delegation_summary(child_thread_id, now);
        }
    }

    pub(super) fn record_delegation_terminal_for_child(
        &mut self,
        child_thread_id: &str,
        phase: DelegationPhase,
        error_message: Option<&str>,
        now: i64,
    ) {
        let Some(delegation_id) = self.resolve_active_delegation_id(child_thread_id) else {
            return;
        };
        // Only success requires Accepted. Failure and cancellation can settle directly
        // from Dispatching, even if the harness never produced native evidence.
        if phase == DelegationPhase::Succeeded
            && let Ok(Some(existing)) = get_delegation(&self.db, &delegation_id)
            && existing.phase == DelegationPhase::Dispatching
            && existing.harness == HarnessKind::Pi
            && let Some(evidence) = self.pi_acceptance_evidence(child_thread_id, now)
        {
            self.record_delegation_accepted_for_child(child_thread_id, evidence, now);
        }
        let result_view = self.db.read_thread_result(child_thread_id, 64).ok();
        let result_cursor_seq = result_view
            .as_ref()
            .and_then(|v| v.result.as_ref().map(|r| r.item_seq).or(v.latest_seq));
        let (settled_item_id, settled_sha256) = if phase == DelegationPhase::Succeeded
            && let Some(seq) = result_cursor_seq
            && let Ok(pinned) = self.db.read_thread_item_at_seq(child_thread_id, seq, 64)
            && let Some(it) = pinned.item
            && it.role == "assistant"
        {
            (Some(it.item_id), Some(it.content_sha256))
        } else {
            (None, None)
        };
        let settled_turn_ref = self.last_completed_turn_ids.get(child_thread_id).cloned();
        let actual_model_id = self
            .db
            .get_thread_metadata(child_thread_id, now)
            .ok()
            .flatten()
            .and_then(|m| m.model_id);
        match mark_terminal_with_settled_result(
            &mut self.db,
            &delegation_id,
            phase,
            result_cursor_seq,
            settled_item_id.as_deref(),
            settled_sha256.as_deref(),
            settled_turn_ref.as_deref(),
            actual_model_id.as_deref(),
            error_message,
            now,
        ) {
            Ok(_) => {
                self.active_delegations_by_child.remove(child_thread_id);
                self.emit_delegation_summary(child_thread_id, now);
            }
            Err(err) => self.emit(CoreEvent::Error {
                operation: "MarkDelegationTerminal".into(),
                message: format!("委派 {delegation_id} 终态写入失败：{err}"),
            }),
        }
    }

    /// Reconciles a child delegation stuck in `UnknownDispatch` (or still in `Dispatching` /
    /// `Accepted`) directly to its real terminal phase after native read-only inspection confirms
    /// the Harness accepted the turn (`WO-151` / WO-B).
    pub(super) fn reconcile_delegation_terminal_from_native_evidence(
        &mut self,
        child_thread_id: &str,
        evidence: NativeAcceptanceEvidence,
        phase: DelegationPhase,
        error_message: Option<&str>,
        now: i64,
    ) {
        let (_, del_id_opt) = self.thread_lineage(child_thread_id);
        let Some(delegation_id) = del_id_opt.or_else(|| {
            list_delegations(
                &self.db,
                &DelegationListFilter {
                    parent_thread_id: None,
                    child_thread_id: Some(child_thread_id.to_string()),
                    phase: None,
                    limit: Some(1),
                },
            )
            .ok()
            .and_then(|mut list| list.pop().map(|r| r.id))
        }) else {
            return;
        };
        let Ok(Some(existing)) = get_delegation(&self.db, &delegation_id) else {
            return;
        };
        if existing.phase.is_terminal() {
            return;
        }
        let result_cursor_seq = self
            .db
            .read_thread_result(child_thread_id, 64)
            .ok()
            .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq));
        let update_res = if existing.phase == DelegationPhase::UnknownDispatch {
            reconcile_unknown_dispatch_from_native_evidence(
                &mut self.db,
                &delegation_id,
                Some(child_thread_id),
                &evidence,
                phase,
                result_cursor_seq,
                error_message,
                now,
            )
        } else {
            if existing.phase == DelegationPhase::Dispatching {
                let _ = mark_accepted(
                    &mut self.db,
                    &delegation_id,
                    Some(child_thread_id),
                    &evidence,
                    now,
                );
            }
            mark_terminal(
                &mut self.db,
                &delegation_id,
                phase,
                result_cursor_seq,
                error_message,
                now,
            )
        };
        match update_res {
            Ok(_) => {
                if phase == DelegationPhase::Succeeded
                    && let Some(seq) = result_cursor_seq
                    && let Ok(pinned) = self.db.read_thread_item_at_seq(child_thread_id, seq, 64)
                    && let Some(it) = pinned.item
                    && it.role == "assistant"
                {
                    let turn_ref = self.last_completed_turn_ids.get(child_thread_id).cloned();
                    let actual_model = self
                        .db
                        .get_thread_metadata(child_thread_id, now)
                        .ok()
                        .flatten()
                        .and_then(|m| m.model_id);
                    let _ = record_delegation_settled_result_metadata(
                        &mut self.db,
                        &delegation_id,
                        Some(&it.item_id),
                        Some(&it.content_sha256),
                        turn_ref.as_deref(),
                        actual_model.as_deref(),
                        now,
                    );
                }
                self.active_delegations_by_child.remove(child_thread_id);
                self.emit_delegation_summary(child_thread_id, now);
            }
            Err(err) => self.emit(CoreEvent::Error {
                operation: "ReconcileDelegationFromNative".into(),
                message: format!("委派 {delegation_id} 原生核对终态写入失败：{err}"),
            }),
        }
    }

    pub(super) fn thread_lineage(&self, thread_id: &str) -> (Option<String>, Option<String>) {
        self.db
            .conn()
            .query_row(
                "SELECT parent_thread_id, delegation_request_id FROM threads WHERE id = ?1",
                rusqlite::params![thread_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .unwrap_or((None, None))
    }

    /// Returns `true` when `candidate_ancestor_id` appears along `descendant_thread_id`'s
    /// persisted `parent_thread_id` delegation chain (`WO-169`).
    ///
    /// Tracks visited thread IDs so malformed cyclic `parent_thread_id` links terminate
    /// cleanly without looping forever.
    pub(super) fn is_ancestor_thread(
        &self,
        descendant_thread_id: &str,
        candidate_ancestor_id: &str,
    ) -> bool {
        let mut visited = HashSet::new();
        visited.insert(descendant_thread_id.to_string());
        let mut current = descendant_thread_id.to_string();
        while let Some(parent_id) = self
            .thread_lineage(&current)
            .0
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
        {
            if parent_id.as_str() == candidate_ancestor_id {
                return true;
            }
            if !visited.insert(parent_id.clone()) {
                break;
            }
            current = parent_id;
        }
        false
    }

    pub(super) fn is_caller_authorized_for_thread(
        &self,
        caller_thread_id: &str,
        caller_principal: &str,
        target_thread_id: &str,
    ) -> bool {
        if caller_thread_id == target_thread_id {
            return true;
        }
        let (parent_thread_id, _) = self.thread_lineage(target_thread_id);
        if parent_thread_id.as_deref() == Some(caller_thread_id) {
            return true;
        }
        if let Ok(delegations) = list_delegations(
            &self.db,
            &DelegationListFilter {
                parent_thread_id: None,
                child_thread_id: Some(target_thread_id.to_string()),
                phase: None,
                limit: Some(50),
            },
        ) {
            return delegations.iter().any(|rec| {
                rec.caller_principal == caller_principal
                    || rec.parent_thread_id.as_deref() == Some(caller_thread_id)
            });
        }
        false
    }

    pub(super) fn handle_session_control_tool(
        &mut self,
        caller_thread_id: &str,
        harness: HarnessKind,
        caller_principal: &str,
        command: SessionControlCommand,
        arguments: &serde_json::Value,
        now: i64,
    ) -> SessionToolReply {
        if matches!(
            command,
            SessionControlCommand::ScheduleTrigger
                | SessionControlCommand::ScheduleCreate
                | SessionControlCommand::ScheduleUpdate
                | SessionControlCommand::ScheduleEnable
                | SessionControlCommand::ScheduleDisable
                | SessionControlCommand::ScheduleDelete
                | SessionControlCommand::ScheduleRun
                | SessionControlCommand::ScheduleList
                | SessionControlCommand::ScheduleStatus
                | SessionControlCommand::ScheduleSync
        ) {
            return self.handle_schedule_control_tool(
                caller_thread_id,
                harness,
                caller_principal,
                command,
                arguments,
                now,
            );
        }
        let Some(caller_meta) = self
            .db
            .get_thread_metadata(caller_thread_id, now)
            .ok()
            .flatten()
        else {
            return SessionToolReply::err(
                404,
                serde_json::json!({
                    "ok": false,
                    "status_code": 404,
                    "error": "caller_thread_missing",
                    "message": format!("caller thread '{caller_thread_id}' not found"),
                    "caller_thread_id": caller_thread_id,
                    "caller_principal": caller_principal,
                }),
            );
        };

        let caller = VerifiedToolCaller::for_session(
            caller_thread_id.to_string(),
            caller_meta.workspace_id.clone(),
            caller_principal.to_string(),
        );

        // Remote calls have already been dispatched. Never resolve a remaining remote
        // reference (notably thread_status) against a same-named local thread.
        let has_arg = |key: &str| {
            arguments
                .get(key)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        };
        let needs_target = match command {
            SessionControlCommand::ThreadSend
            | SessionControlCommand::ThreadStatus
            | SessionControlCommand::ThreadWatches => true,
            SessionControlCommand::ThreadCancel => {
                !has_arg("delegation_id") && !has_arg("request_id")
            }
            _ => false,
        };
        let local_target = if needs_target
            && ["thread_id", "target_thread_id", "uri"]
                .into_iter()
                .any(has_arg)
        {
            let target = match resolve_thread_target_with_optional_host(arguments) {
                Ok(target) => target,
                Err(message) => {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false, "status_code": 400, "error": "invalid_arguments",
                            "message": message, "caller_thread_id": caller_thread_id,
                        }),
                    );
                }
            };
            if let Some(host) = target.host_id
                && host != self.host_identity.host_id()
            {
                return SessionToolReply::err(
                    501,
                    serde_json::json!({
                        "ok": false, "status_code": 501, "error": "remote_host_offline",
                        "message": format!("remote host '{host}' is unavailable locally"),
                        "host_id": host, "thread_id": target.thread_id, "caller_thread_id": caller_thread_id,
                    }),
                );
            }
            Some(target.thread_id)
        } else {
            None
        };

        let reply = match command {
            SessionControlCommand::DelegateStart => {
                let resp = execute_dynamic_tool_call(
                    &mut self.db,
                    &caller,
                    "delegate_start",
                    arguments,
                    now,
                );
                let resp = self.maybe_dispatch_registered_delegation(&caller, arguments, resp, now);
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::ThreadRead => {
                let resp = execute_dynamic_tool_call(
                    &mut self.db,
                    &caller,
                    "thread_read",
                    arguments,
                    now,
                );
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::ThreadWatch => {
                let resp = self.handle_thread_watch_tool(&caller, arguments, now);
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::ThreadWatches => {
                let mut normalized;
                let arguments = if let Some(id) = local_target {
                    normalized = arguments.clone();
                    normalized["target_thread_id"] = id.into();
                    &normalized
                } else {
                    arguments
                };
                let resp = execute_dynamic_tool_call(
                    &mut self.db,
                    &caller,
                    "thread_watches",
                    arguments,
                    now,
                );
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::BriefRead => {
                let resp = execute_dynamic_tool_call(
                    &mut self.db,
                    &caller,
                    "brief_read",
                    arguments,
                    now,
                );
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::ReviewSubmitVerdict => {
                let (turn_id_opt, conn_gen_opt) = self
                    .active_turns
                    .get(caller_thread_id)
                    .map(|t| {
                        (
                            (!t.turn_id.trim().is_empty()).then(|| t.turn_id.clone()),
                            Some(t.connection_generation as i64),
                        )
                    })
                    .unwrap_or((None, None));
                let resp = crate::delegation::tools::execute_dynamic_tool_call_with_review_binding(
                    &mut self.db,
                    &caller,
                    "review_submit_verdict",
                    arguments,
                    turn_id_opt.as_deref(),
                    conn_gen_opt,
                    now,
                );
                session_reply_from_dynamic_tool_response(resp)
            }
            SessionControlCommand::ContextPropose => {
                self.handle_context_propose(&caller, arguments, now)
            }
            SessionControlCommand::ThreadStatus => {
                if let Some(target_tid) = local_target.as_deref() {
                    let Some(meta) = self.db.get_thread_metadata(target_tid, now).ok().flatten()
                    else {
                        return SessionToolReply::err(
                            404,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 404,
                                "error": "not_found",
                                "message": format!("thread '{target_tid}' not found"),
                                "caller_thread_id": caller_thread_id,
                                "caller_principal": caller_principal,
                            }),
                        );
                    };
                    if !self.is_caller_authorized_for_thread(
                        caller_thread_id,
                        caller_principal,
                        target_tid,
                    ) {
                        return SessionToolReply::err(
                            403,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 403,
                                "error": "forbidden",
                                "message": format!(
                                    "caller '{caller_thread_id}' is not authorized to inspect thread '{target_tid}'"
                                ),
                                "caller_thread_id": caller_thread_id,
                                "caller_principal": caller_principal,
                            }),
                        );
                    }
                    let (parent_thread_id, delegation_request_id) = self.thread_lineage(&meta.id);
                    let worktree = self.db.get_thread_worktree(&meta.id).ok().flatten();
                    let delegations = list_delegations(
                        &self.db,
                        &DelegationListFilter {
                            parent_thread_id: None,
                            child_thread_id: Some(target_tid.to_string()),
                            phase: None,
                            limit: Some(20),
                        },
                    )
                    .unwrap_or_default();
                    SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "thread": {
                            "id": meta.id,
                            "title": meta.title,
                            "workspace_id": meta.workspace_id,
                            "harness": meta.harness.code(),
                            "parent_thread_id": parent_thread_id,
                            "delegation_request_id": delegation_request_id,
                            "worktree": worktree,
                            "state": meta.state,
                            "updated_at_ms": meta.updated_at_ms,
                        },
                        "delegations": delegations,
                    }))
                } else {
                    let resp = execute_dynamic_tool_call(
                        &mut self.db,
                        &caller,
                        "delegate_status",
                        arguments,
                        now,
                    );
                    session_reply_from_dynamic_tool_response(resp)
                }
            }
            SessionControlCommand::ThreadSend => {
                // WO-160 / WO-169: Enforce fail-closed `readonly_review` isolation before any
                // argument or target lookup so read-only review sessions can never execute
                // `thread_send` or probe target threads.
                match self.try_codex_role_for_thread(caller_thread_id) {
                    Ok(CodexClientRole::Standard) => {}
                    Ok(CodexClientRole::ReadOnlyReview) => {
                        return SessionToolReply::err(
                            403,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 403,
                                "error": "readonly_review_tool_forbidden",
                                "message": "只读验收会话（readonly_review）禁止调用 thread_send",
                                "caller_thread_id": caller_thread_id,
                                "caller_principal": caller_principal,
                            }),
                        );
                    }
                    Err(reason) => {
                        return SessionToolReply::err(
                            403,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 403,
                                "error": "readonly_isolation_unverified",
                                "message": reason,
                                "caller_thread_id": caller_thread_id,
                                "caller_principal": caller_principal,
                            }),
                        );
                    }
                }

                let target_tid = local_target.as_deref();
                let message = arguments
                    .get("message")
                    .or_else(|| arguments.get("prompt"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let (Some(target_tid), Some(message)) = (target_tid, message) else {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": "thread_send requires non-empty 'thread_id' and 'message'",
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                };

                let Some(target_meta) =
                    self.db.get_thread_metadata(target_tid, now).ok().flatten()
                else {
                    return SessionToolReply::err(
                        404,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 404,
                            "error": "not_found",
                            "message": format!("thread '{target_tid}' not found"),
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                };

                // WO-169: Allow cross-session `thread_send` (peers, cross-workspace roots,
                // parent -> child), while strictly rejecting self-send and child -> parent/ancestor
                // sends along the `parent_thread_id` delegation chain.
                if caller_thread_id == target_tid {
                    return SessionToolReply::err(
                        403,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 403,
                            "error": "self_send_forbidden",
                            "message": format!(
                                "禁止向当前会话自身（'{caller_thread_id}'）发送消息"
                            ),
                            "caller_thread_id": caller_thread_id,
                            "caller_principal": caller_principal,
                        }),
                    );
                }

                if self.is_ancestor_thread(caller_thread_id, target_tid) {
                    return SessionToolReply::err(
                        403,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 403,
                            "error": "ancestor_send_forbidden",
                            "message": "子会话不能主动向父/祖先会话发消息，请由父会话通过 thread watch 监听完成事件",
                            "caller_thread_id": caller_thread_id,
                            "caller_principal": caller_principal,
                        }),
                    );
                }

                let target_is_busy = matches!(target_meta.state, ThreadRunState::Running { .. })
                    || target_meta.has_pending_interactions()
                    || self.is_thread_busy_for_watch_wake(&target_meta.id, target_meta.harness);
                if self.is_long_session_enabled_for_thread(&target_meta.id) && target_is_busy {
                    let sender_label = if caller_meta.title.trim().is_empty() {
                        caller_thread_id.to_string()
                    } else {
                        format!("{} ({caller_thread_id})", caller_meta.title.trim())
                    };
                    let outcome = self.thread_mailbox.enqueue(
                        target_meta.id.clone(),
                        sender_label,
                        message.to_string(),
                        now,
                    );
                    let latest_seq = self
                        .db
                        .load_transcript_tail(&target_meta.id, 1)
                        .ok()
                        .and_then(|p| p.latest_seq);
                    SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "queued": true,
                        "mailbox_queue_len": outcome.queue_len,
                        "evicted_oldest": outcome.evicted_oldest,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "thread_id": target_meta.id,
                        "harness": target_meta.harness.code(),
                        "latest_seq": latest_seq,
                    }))
                } else {
                    self.handle_command(UiCommand::SubmitPrompt {
                        request_next_prompts: false,
                        workspace_id: target_meta.workspace_id.clone(),
                        thread_id: Some(target_meta.id.clone()),
                        content: message.to_string(),
                        harness: target_meta.harness,
                        model_id: target_meta.model_id.clone(),
                        thinking_level: target_meta.thinking_level,
                        origin: SubmitOrigin::Delegation {
                            request_id: target_meta
                                .delegation_request_id
                                .clone()
                                .unwrap_or_else(|| format!("thread-send-{caller_thread_id}-{now}")),
                            parent_thread_id: caller_thread_id.to_string(),
                        },
                        references: Vec::new(),
                    });
                    let latest_seq = self
                        .db
                        .load_transcript_tail(&target_meta.id, 1)
                        .ok()
                        .and_then(|p| p.latest_seq);
                    SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "thread_id": target_meta.id,
                        "harness": target_meta.harness.code(),
                        "latest_seq": latest_seq,
                    }))
                }
            }
            SessionControlCommand::ThreadCancel => {
                let reason = arguments
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let delegation_id = arguments
                    .get("delegation_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let request_id = arguments
                    .get("request_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let thread_id = local_target.as_deref();

                if delegation_id.is_none() && request_id.is_none() && thread_id.is_none() {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": "thread_cancel requires 'delegation_id', 'request_id', or 'thread_id'",
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                }

                if let Some(del_id) = delegation_id {
                    match get_delegation(&self.db, del_id) {
                        Ok(Some(rec)) => {
                            let authorized = rec.caller_principal == caller_principal
                                || rec.parent_thread_id.as_deref() == Some(caller_thread_id);
                            if !authorized {
                                return SessionToolReply::err(
                                    403,
                                    serde_json::json!({
                                        "ok": false,
                                        "status_code": 403,
                                        "error": "forbidden",
                                        "message": "delegation belongs to a different caller thread",
                                        "caller_thread_id": caller_thread_id,
                                    }),
                                );
                            }
                            if let Some(ref child_tid) = rec.child_thread_id {
                                self.stop_thread_turn_with_reason(
                                    child_tid,
                                    reason.as_deref(),
                                    now,
                                );
                            }
                            if let Ok(Some(done)) = get_delegation(&self.db, &rec.id)
                                && done.phase == DelegationPhase::Cancelled
                            {
                                SessionToolReply::ok(serde_json::json!({
                                    "ok": true,
                                    "caller_thread_id": caller_thread_id,
                                    "caller_principal": caller_principal,
                                    "delegation": done,
                                }))
                            } else {
                                match mark_terminal(
                                    &mut self.db,
                                    &rec.id,
                                    DelegationPhase::Cancelled,
                                    None,
                                    reason.as_deref(),
                                    now,
                                ) {
                                    Ok(updated) => SessionToolReply::ok(serde_json::json!({
                                        "ok": true,
                                        "caller_thread_id": caller_thread_id,
                                        "caller_principal": caller_principal,
                                        "delegation": updated,
                                    })),
                                    Err(err) => SessionToolReply::err(
                                        err.status_code(),
                                        serde_json::json!({
                                            "ok": false,
                                            "status_code": err.status_code(),
                                            "error": err.to_string(),
                                            "caller_thread_id": caller_thread_id,
                                        }),
                                    ),
                                }
                            }
                        }
                        Ok(None) => SessionToolReply::err(
                            404,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 404,
                                "error": "not_found",
                                "message": format!("delegation '{del_id}' not found"),
                                "caller_thread_id": caller_thread_id,
                            }),
                        ),
                        Err(err) => SessionToolReply::err(
                            err.status_code(),
                            serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code(),
                                "error": err.to_string(),
                                "caller_thread_id": caller_thread_id,
                            }),
                        ),
                    }
                } else if let Some(req_id) = request_id {
                    match get_delegation_by_key(&self.db, caller_principal, req_id) {
                        Ok(Some(rec)) => {
                            if let Some(ref child_tid) = rec.child_thread_id {
                                self.stop_thread_turn_with_reason(
                                    child_tid,
                                    reason.as_deref(),
                                    now,
                                );
                            }
                            if let Ok(Some(done)) = get_delegation(&self.db, &rec.id)
                                && done.phase == DelegationPhase::Cancelled
                            {
                                SessionToolReply::ok(serde_json::json!({
                                    "ok": true,
                                    "caller_thread_id": caller_thread_id,
                                    "caller_principal": caller_principal,
                                    "delegation": done,
                                }))
                            } else {
                                match mark_terminal(
                                    &mut self.db,
                                    &rec.id,
                                    DelegationPhase::Cancelled,
                                    None,
                                    reason.as_deref(),
                                    now,
                                ) {
                                    Ok(updated) => SessionToolReply::ok(serde_json::json!({
                                        "ok": true,
                                        "caller_thread_id": caller_thread_id,
                                        "caller_principal": caller_principal,
                                        "delegation": updated,
                                    })),
                                    Err(err) => SessionToolReply::err(
                                        err.status_code(),
                                        serde_json::json!({
                                            "ok": false,
                                            "status_code": err.status_code(),
                                            "error": err.to_string(),
                                            "caller_thread_id": caller_thread_id,
                                        }),
                                    ),
                                }
                            }
                        }
                        Ok(None) => SessionToolReply::err(
                            404,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 404,
                                "error": "not_found",
                                "message": format!("delegation for request_id '{req_id}' not found"),
                                "caller_thread_id": caller_thread_id,
                            }),
                        ),
                        Err(err) => SessionToolReply::err(
                            err.status_code(),
                            serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code(),
                                "error": err.to_string(),
                                "caller_thread_id": caller_thread_id,
                            }),
                        ),
                    }
                } else {
                    let target_tid = thread_id.unwrap_or_default();
                    if self
                        .db
                        .get_thread_metadata(target_tid, now)
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        return SessionToolReply::err(
                            404,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 404,
                                "error": "not_found",
                                "message": format!("thread '{target_tid}' not found"),
                                "caller_thread_id": caller_thread_id,
                            }),
                        );
                    }
                    if !self.is_caller_authorized_for_thread(
                        caller_thread_id,
                        caller_principal,
                        target_tid,
                    ) {
                        return SessionToolReply::err(
                            403,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 403,
                                "error": "forbidden",
                                "message": format!(
                                    "caller '{caller_thread_id}' is not authorized to cancel thread '{target_tid}'"
                                ),
                                "caller_thread_id": caller_thread_id,
                            }),
                        );
                    }
                    self.stop_thread_turn_with_reason(target_tid, reason.as_deref(), now);
                    let mut cancelled_delegations = Vec::new();
                    if let Ok(records) = list_delegations(
                        &self.db,
                        &DelegationListFilter {
                            parent_thread_id: None,
                            child_thread_id: Some(target_tid.to_string()),
                            phase: None,
                            limit: Some(50),
                        },
                    ) {
                        for rec in records {
                            if (rec.caller_principal == caller_principal
                                || rec.parent_thread_id.as_deref() == Some(caller_thread_id))
                                && !rec.phase.is_terminal()
                                && rec.phase != DelegationPhase::UnknownDispatch
                                && let Ok(updated) = mark_terminal(
                                    &mut self.db,
                                    &rec.id,
                                    DelegationPhase::Cancelled,
                                    None,
                                    reason.as_deref(),
                                    now,
                                )
                            {
                                cancelled_delegations.push(updated);
                            }
                        }
                    }
                    SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "thread_id": target_tid,
                        "cancelled_delegations": cancelled_delegations,
                    }))
                }
            }
            SessionControlCommand::ScheduleWake => self.handle_schedule_wake_tool(
                caller_thread_id,
                caller_principal,
                arguments,
                now,
            ),
            SessionControlCommand::ScheduleWakeList => self.handle_schedule_wake_list_tool(
                caller_thread_id,
                caller_principal,
                arguments,
                now,
            ),
            SessionControlCommand::ScheduleCancel => self.handle_schedule_cancel_tool(
                caller_thread_id,
                caller_principal,
                arguments,
                now,
            ),
            SessionControlCommand::ScheduleTrigger
            | SessionControlCommand::ScheduleCreate
            | SessionControlCommand::ScheduleUpdate
            | SessionControlCommand::ScheduleEnable
            | SessionControlCommand::ScheduleDisable
            | SessionControlCommand::ScheduleDelete
            | SessionControlCommand::ScheduleRun
            | SessionControlCommand::ScheduleList
            | SessionControlCommand::ScheduleStatus
            | SessionControlCommand::ScheduleSync => self.handle_schedule_control_tool(
                caller_thread_id,
                harness,
                caller_principal,
                command,
                arguments,
                now,
            ),
        };

        let _ = self.db.append_journal_event(
            Some(caller_thread_id),
            "pipe.control.handled",
            &serde_json::json!({
                "harness": harness.code(),
                "caller_principal": caller_principal,
                "command": command,
                "ok": reply.ok,
                "status_code": reply.status_code,
            })
            .to_string(),
            now,
        );

        reply
    }
}
