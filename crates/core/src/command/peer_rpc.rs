//! Symmetric Peer RPC server/client routing, transport selection, and cross-host watch callbacks.

use std::collections::BTreeSet;

use super::*;
use crate::model::InteractionPayload;
use crate::peer::{
    METHOD_RESOLVE_INTERACTION, PeerCapabilityKind, PeerContext, PeerPermissionGrant,
    RemoteInteractionAction, RemotePendingInteraction, RemoteResolveInteractionParams,
    RemoteResolveInteractionResponse, constant_time_eq_ascii,
};

const PEER_CAPABILITIES_REFRESH_OVERALL_TIMEOUT: Duration = Duration::from_secs(4);
const PEER_CAPABILITIES_CODEX_REFRESH_TIMEOUT: Duration = Duration::from_secs(2);
const PEER_CAPABILITIES_OPENCODE_REFRESH_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PI_MODELS_JSON_BYTES: u64 = 2 * 1024 * 1024;

/// Parses a Pi `models.json` document (`~/.pi/agent/models.json`) into deduplicated canonical
/// `provider/model_id` references (`WO-206`).
///
/// Supports both array-shaped (`"models": [{ "id": "..." }]`) and object-shaped
/// (`"models": { "<model_id>": { ... } }`) provider entries.
pub(crate) fn parse_pi_models_json(raw: &str) -> Vec<String> {
    let Ok(root) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(providers) = root.get("providers").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push_model = |provider: &str, raw_id: &str| {
        let p = provider.trim();
        let id = raw_id.trim();
        if p.is_empty() || id.is_empty() {
            return;
        }
        let canonical = if id
            .get(..p.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(p))
            && id.as_bytes().get(p.len()) == Some(&b'/')
        {
            id.to_string()
        } else {
            format!("{p}/{id}")
        };
        if !out.iter().any(|existing| existing == &canonical) {
            out.push(canonical);
        }
    };

    for (provider_name, provider_val) in providers {
        let Some(models_val) = provider_val.get("models") else {
            continue;
        };
        if let Some(arr) = models_val.as_array() {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push_model(provider_name, s);
                } else if let Some(id) = item.get("id").and_then(serde_json::Value::as_str) {
                    push_model(provider_name, id);
                }
            }
        } else if let Some(obj) = models_val.as_object() {
            for model_id in obj.keys() {
                push_model(provider_name, model_id);
            }
        }
    }
    out
}

/// Reads Pi's local `models.json` (`$PI_CODING_AGENT_DIR/models.json` or `~/.pi/agent/models.json`)
/// with a strict 2 MiB file-size cap (`WO-206`).
fn read_pi_models_json_catalog() -> Vec<String> {
    let path = std::env::var_os("PI_CODING_AGENT_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|dir| dir.join("models.json"))
        .or_else(|| {
            std::env::home_dir().map(|home| home.join(".pi").join("agent").join("models.json"))
        });
    let Some(path) = path else {
        return Vec::new();
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_PI_MODELS_JSON_BYTES {
        return Vec::new();
    }
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    parse_pi_models_json(&raw)
}

fn fallback_live_model_id_for_harness(harness: HarnessKind) -> String {
    ModelOption::default_catalog()
        .into_iter()
        .find(|m| m.harness == harness)
        .map(|m| m.id)
        .unwrap_or_else(|| match harness {
            HarnessKind::Codex => "gpt-5.4".to_string(),
            HarnessKind::Agy => "gemini-2.5-pro".to_string(),
            HarnessKind::OpenCode => "opencode/big-pickle".to_string(),
            HarnessKind::QwenCode => "group/deepseek-flash".to_string(),
            HarnessKind::Kilo => "magpie/group/deepseek-flash".to_string(),
            HarnessKind::Omp => "magpie/group/deepseek-flash".to_string(),
            HarnessKind::Cline => "group/deepseek-flash".to_string(),
            HarnessKind::Pi => "claude-sonnet-4".to_string(),
        })
}

fn push_unique_model_id(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
        out.push(trimmed.to_string());
    }
}

fn merge_refreshed_models_into_response(
    resp: &mut RemoteCapabilitiesResponse,
    harness: HarnessKind,
    fresh_models: &[String],
) {
    let mut merged = Vec::new();
    for m in fresh_models {
        push_unique_model_id(&mut merged, m);
    }
    if merged.is_empty() {
        return;
    }
    if let Some(existing) = resp.models_by_harness.get(&harness) {
        for m in existing {
            push_unique_model_id(&mut merged, m);
        }
    }
    resp.models_by_harness.insert(harness, merged);
    if !resp.harnesses.contains(&harness) {
        let mut ordered: Vec<HarnessKind> = HarnessKind::ALL
            .into_iter()
            .filter(|h| resp.harnesses.contains(h) || *h == harness)
            .collect();
        for h in &resp.harnesses {
            if !ordered.contains(h) {
                ordered.push(*h);
            }
        }
        resp.harnesses = ordered;
    }
}

/// Trims a [`crate::model::TranscriptPage`] to fit within `budget_bytes` while preserving
/// contiguous pagination anchors (`P1-R3-03`):
/// - Forward (`after_seq`) pages pop from the tail and mark BOTH `has_more = true` and
///   `has_newer = true` so callers know more newer items follow `latest_seq`.
/// - Tail / backward (`before_seq`) pages drop oldest items from the front and mark `has_more = true`.
/// - Never collapses a non-empty page down to an anchorless empty `items` success response; if even
///   a single item cannot fit within `budget_bytes`, fails with `Err("response_too_large: ...")`.
fn trim_transcript_page_to_budget<F>(
    snapshot: &mut crate::model::TranscriptPage,
    forward_from_after_seq: bool,
    budget_bytes: usize,
    measure: F,
) -> Result<(), &'static str>
where
    F: Fn(&crate::model::TranscriptPage) -> usize,
{
    let had_items = !snapshot.items.is_empty();
    let mut encoded_len = measure(snapshot);
    if encoded_len <= budget_bytes {
        return Ok(());
    }
    while snapshot.items.len() > 1 && encoded_len > budget_bytes {
        if forward_from_after_seq {
            snapshot.items.pop();
            snapshot.has_more = true;
            snapshot.has_newer = true;
        } else {
            snapshot.items.remove(0);
            snapshot.has_more = true;
        }
        let live_item_ids: BTreeSet<&str> = snapshot
            .items
            .iter()
            .map(|entry| entry.item.id())
            .collect();
        snapshot
            .payload_blobs
            .retain(|blob| live_item_ids.contains(blob.item_id.as_str()));
        snapshot.earliest_seq = snapshot.items.first().map(|entry| entry.item_seq);
        snapshot.latest_seq = snapshot.items.last().map(|entry| entry.item_seq);
        encoded_len = measure(snapshot);
    }
    if encoded_len > budget_bytes || (had_items && snapshot.items.is_empty()) {
        return Err("response_too_large: transcript page exceeds frame size budget");
    }
    Ok(())
}

impl CoreWorker {
    // -------------------------------------------------------------------------
    // M6-04 / M6-05: Symmetric Peer RPC server/client routing, cross-host watch
    // callbacks, disconnect reconciliation, and on-demand remote view streaming
    // -------------------------------------------------------------------------

    pub(super) fn start_peer_server(
        &mut self,
        addr: SocketAddr,
        allow_loopback_for_test: bool,
    ) -> Result<SocketAddr, PeerError> {
        let acceptor = PeerMtlsAcceptor::new(
            &self.host_identity,
            Arc::new(self.peer_trust_store.clone()),
        )?;
        let backend = Arc::new(
            PeerRpcBackend::new(
                self.host_identity.host_id().to_string(),
                self.peer_control_client.clone(),
                self.subscriptions.clone(),
            )
            .with_file_bytes_semaphore(self.peer_shared.file_bytes_semaphore()),
        );
        let (bound_addr, metrics) =
            self.peer_net
                .start_server(addr, allow_loopback_for_test, acceptor, backend)?;
        self.peer_shared
            .set_server_state(Some(bound_addr), Some(metrics));
        Ok(bound_addr)
    }

    pub(super) fn stop_peer_server(&mut self) {
        self.peer_net.stop_server();
        self.peer_shared.set_server_state(None, None);
    }

    pub(super) fn stop_relay_registration(&mut self) {
        self.peer_net.stop_relay_registration();
        self.peer_shared.set_relay_state(RelayRegistrationState::Disabled);
    }

    pub(super) fn start_or_update_relay_registration(&mut self) -> Result<(), PeerError> {
        let Some(relay_url) = self
            .peer_relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            self.stop_relay_registration();
            self.emit(CoreEvent::PeerRelayStatusUpdated {
                relay_url: None,
                connected: false,
                message: "未启用".into(),
            });
            return Ok(());
        };

        let acceptor = PeerMtlsAcceptor::new(
            &self.host_identity,
            Arc::new(self.peer_trust_store.clone()),
        )?;
        let backend = Arc::new(
            PeerRpcBackend::new(
                self.host_identity.host_id().to_string(),
                self.peer_control_client.clone(),
                self.subscriptions.clone(),
            )
            .with_file_bytes_semaphore(self.peer_shared.file_bytes_semaphore()),
        );
        if self.peer_shared.server_metrics().is_none() {
            self.peer_shared
                .set_server_state(self.peer_shared.server_addr(), Some(Arc::clone(backend.metrics())));
        }
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        self.peer_net.start_relay_registration_with_token(
            relay_url,
            self.peer_relay_token.clone(),
            self.peer_relay_tls.clone(),
            self.host_identity.clone(),
            acceptor,
            backend,
            move |state| {
                peer_shared.set_relay_state(state.clone());
                let _ = tx.send(WorkerAsyncResult::PeerRelayStateChanged(state));
            },
        )?;
        Ok(())
    }

    pub(super) fn peer_mtls_connector(&self) -> PeerMtlsConnector {
        PeerMtlsConnector::new(
            self.host_identity.clone(),
            Arc::new(self.peer_trust_store.clone()),
        )
    }

    pub(super) fn peer_dial_target_for_host(&self, host_id: &str) -> Result<PeerDialTarget, PeerRpcError> {
        let trimmed = host_id.trim();
        let peer = self
            .db
            .get_paired_peer(trimmed)
            .map_err(|err| PeerRpcError::new(500, "store_error", err.to_string()))?
            .ok_or_else(|| {
                PeerRpcError::transport(format!(
                    "remote host '{trimmed}' is not paired or is offline"
                ))
            })?;
        if peer.revoked {
            return Err(PeerRpcError::new(
                403,
                "peer_revoked",
                format!("remote host '{trimmed}' has been revoked"),
            ));
        }
        let relay_url = peer
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.peer_relay_url.clone());
        let has_direct = !self.peer_disable_direct_for_test && !peer.endpoints.is_empty();
        if !has_direct && relay_url.is_none() {
            return Err(PeerRpcError::transport(format!(
                "remote host '{trimmed}' has no reachable endpoints or configured relay_url"
            )));
        }
        let relay_auth_token = crate::peer::relay_token_for_target_url(
            self.peer_relay_url.as_deref(),
            self.peer_relay_token.as_deref(),
            relay_url.as_deref(),
        );
        Ok(PeerDialTarget {
            host_id: peer.host_id,
            endpoints: peer.endpoints,
            relay_url,
            relay_auth_token,
            relay_tls: self.peer_relay_tls.clone(),
            disable_direct: self.peer_disable_direct_for_test,
        })
    }

    /// Uniform default-deny authorization guard for all inbound Peer RPC calls (`WO-119A-1`).
    ///
    /// Verifies:
    /// 1. `ctx.caller_host_id` is an active (unrevoked) paired peer whose pinned certificate
    ///    fingerprint matches `ctx.caller_fp` (from mTLS `stream.peer()`).
    /// 2. A persisted `peer_grants` record exists and is active (unrevoked, unexpired, bound to
    ///    `ctx.caller_fp`). Peers without an active grant are ALWAYS denied (strict default-deny).
    /// 3. Every capability in `required_caps` is enabled on the grant.
    fn authorize_peer_request(
        &self,
        ctx: &PeerContext,
        required_caps: &[PeerCapabilityKind],
        now: i64,
    ) -> Result<PeerPermissionGrant, Box<PeerRpcControlReply>> {
        let raw_grant = self.authorize_peer_request_raw(ctx, required_caps, now)?;
        Ok(self.effective_peer_grant(raw_grant, now))
    }

    fn authorize_peer_request_raw(
        &self,
        ctx: &PeerContext,
        required_caps: &[PeerCapabilityKind],
        now: i64,
    ) -> Result<PeerPermissionGrant, Box<PeerRpcControlReply>> {
        let norm_fp = normalize_sha256_hex(&ctx.caller_fp).map_err(|_| {
            Box::new(PeerRpcControlReply::err(
                403,
                "permission_denied",
                "invalid caller certificate fingerprint",
            ))
        })?;
        let peer = match self.db.get_paired_peer(&ctx.caller_host_id) {
            Ok(Some(p)) => p,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    403,
                    "permission_denied",
                    "caller peer is not paired",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        if peer.revoked || !constant_time_eq_ascii(&peer.cert_sha256, &norm_fp) {
            return Err(Box::new(PeerRpcControlReply::err(
                403,
                "permission_denied",
                "caller peer trust is revoked or fingerprint-mismatched",
            )));
        }

        let grant = match self.db.get_peer_grant(&ctx.caller_host_id) {
            Ok(Some(g)) => g,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    403,
                    "permission_denied",
                    "caller peer has no active permission grant",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        if !grant.is_active(now, &norm_fp) {
            return Err(Box::new(PeerRpcControlReply::err(
                403,
                "permission_denied",
                "caller peer permission grant is inactive, expired, revoked, or fingerprint-mismatched",
            )));
        }
        for cap in required_caps {
            if !grant.has_capability(*cap) {
                return Err(Box::new(PeerRpcControlReply::err(
                    403,
                    "permission_denied",
                    format!("caller peer grant lacks required capability '{}'", cap.code()),
                )));
            }
        }
        Ok(grant)
    }

    /// Returns `true` when `grant` represents an unrestricted personal-device grant
    /// (`allow_all_workspaces == true` AND includes all 3 legacy core harnesses Codex/Pi/Agy),
    /// distinguishing full personal device pairings from subset-restricted grants where the
    /// operator explicitly checked only specific harnesses (`WO-206`, `P1-1`).
    fn is_unrestricted_personal_harness_grant(grant: &PeerPermissionGrant) -> bool {
        grant.allow_all_workspaces
            && [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy]
                .iter()
                .all(|h| grant.allowed_harnesses.contains(h))
    }

    fn acp_probe_key_for_harness(harness: HarnessKind) -> String {
        if harness == HarnessKind::Agy {
            "__agy-catalog-probe__".to_string()
        } else {
            format!("__{}-catalog-probe__", harness.code())
        }
    }

    fn collect_cached_acp_models_for_harness(&self, harness: HarnessKind, now: i64) -> Vec<String> {
        let mut out = Vec::new();
        let probe_key = Self::acp_probe_key_for_harness(harness);
        let mut push_from_key = |key: &str| {
            let opts = self
                .agy_config_options
                .get(key)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let avail = self
                .agy_available_models
                .get(key)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if opts.is_empty() && avail.is_empty() {
                return;
            }
            let (projected, _, _, _) = project_acp_config_options(harness, opts, avail, None);
            for model in projected {
                push_unique_model_id(&mut out, &model.id);
            }
        };

        push_from_key(&probe_key);

        for (tid, client) in &self.agy_clients {
            if client.harness() == harness {
                push_from_key(tid);
            }
        }

        let mut candidate_keys: BTreeSet<&str> = BTreeSet::new();
        for k in self.agy_config_options.keys() {
            candidate_keys.insert(k.as_str());
        }
        for k in self.agy_available_models.keys() {
            candidate_keys.insert(k.as_str());
        }
        for key in candidate_keys {
            if key == probe_key
                || (key.starts_with("__") && key.ends_with("-catalog-probe__"))
                || self.agy_clients.contains_key(key)
            {
                continue;
            }
            if self.acp_harness_for_thread(key, now) == harness {
                push_from_key(key);
            }
        }
        out
    }

    fn is_harness_installed_or_configured(&self, harness: HarnessKind, now: i64) -> bool {
        if !self.peer_shared.live_catalog_models(harness).is_empty() {
            return true;
        }
        match harness {
            HarnessKind::Codex => {
                if self.codex_client.is_some() || !self.codex_catalog.is_empty() {
                    return true;
                }
                match &self.codex_mode {
                    CoreCodexMode::Disabled => self.codex_factory.is_some(),
                    CoreCodexMode::CustomLaunch(_) => true,
                    CoreCodexMode::AutoDiscover { override_path } => {
                        crate::process::discover_codex_binary(override_path.as_deref()).is_some()
                    }
                }
            }
            HarnessKind::Pi => {
                if !self.pi_clients.is_empty() || !self.pi_catalog.is_empty() {
                    return true;
                }
                match &self.pi_mode {
                    CorePiMode::Disabled => self.pi_factory.is_some(),
                    CorePiMode::CustomLaunch(_) => true,
                    CorePiMode::AutoDiscover { override_path } => {
                        crate::process::discover_pi_binary(override_path.as_deref()).is_some()
                    }
                }
            }
            HarnessKind::Agy => {
                if !self.collect_cached_acp_models_for_harness(HarnessKind::Agy, now).is_empty()
                    || self
                        .agy_clients
                        .values()
                        .any(|c| c.harness() == HarnessKind::Agy)
                {
                    return true;
                }
                match &self.agy_quota_mode {
                    CoreAgyMode::Disabled => self.agy_factory.is_some(),
                    CoreAgyMode::CustomLaunch(_) => true,
                    CoreAgyMode::AutoDiscover { override_path } => {
                        crate::process::discover_agy_binary(override_path.as_deref()).is_some()
                    }
                }
            }
            HarnessKind::OpenCode
            | HarnessKind::QwenCode
            | HarnessKind::Kilo
            | HarnessKind::Omp
            | HarnessKind::Cline => {
                if !self.collect_cached_acp_models_for_harness(harness, now).is_empty()
                    || self.agy_clients.values().any(|c| c.harness() == harness)
                {
                    return true;
                }
                match self.peer_shared.acp_discovery_spec(harness) {
                    Some(AcpLiveDiscoverySpec::CustomLaunch) => true,
                    Some(AcpLiveDiscoverySpec::AutoDiscover { override_path }) => {
                        crate::process::discover_acp_binary_for_harness(
                            harness,
                            override_path.as_deref(),
                        )
                        .is_some()
                    }
                    None => self.acp_factories.contains_key(&harness),
                }
            }
        }
    }

    fn collect_live_catalog_models_for_harness(&self, harness: HarnessKind, now: i64) -> Vec<String> {
        let mut models = Vec::new();
        // 1. Freshest refreshed cache shared across Peer RPC & desktop RefreshModels.
        for id in self.peer_shared.live_catalog_models(harness) {
            push_unique_model_id(&mut models, &id);
        }
        // 2. Live in-memory CoreWorker harness catalogs.
        match harness {
            HarnessKind::Codex => {
                for m in &self.codex_catalog {
                    if m.hidden {
                        continue;
                    }
                    let id = if !m.model.trim().is_empty() {
                        m.model.as_str()
                    } else {
                        m.id.as_str()
                    };
                    push_unique_model_id(&mut models, id);
                }
            }
            HarnessKind::Pi => {
                for m in &self.pi_catalog {
                    push_unique_model_id(&mut models, &m.model_ref());
                }
                if models.is_empty()
                    && (!matches!(self.pi_mode, CorePiMode::Disabled) || self.pi_factory.is_some())
                {
                    for id in read_pi_models_json_catalog() {
                        push_unique_model_id(&mut models, &id);
                    }
                }
            }
            h if h.is_acp() => {
                for id in self.collect_cached_acp_models_for_harness(h, now) {
                    push_unique_model_id(&mut models, &id);
                }
            }
            _ => {}
        }
        // 3. Persisted host default model for this harness when available.
        if let Ok(cfg) = self.db.get_harness_default_config(harness)
            && let Some(ref default_model) = cfg.model_id
        {
            push_unique_model_id(&mut models, default_model);
        }
        models
    }

    /// Computes the effective [`PeerPermissionGrant`] enforcing the WO-206 grant security boundary
    /// uniformly across every Peer RPC path via [`Self::authorize_peer_request`], backed by a
    /// short-TTL epoch-invalidated O(1) cache in [`PeerRuntimeShared`] so hot-path RPCs perform
    /// zero repeated SQLite / PATH / registry probes:
    /// - When `grant.allow_all_workspaces == false` (restricted scoped guest grant): returns `grant`
    ///   strictly unchanged with ZERO relaxation of `allowed_harnesses` or `allowed_models`.
    /// - When `grant.allow_all_workspaces == true` with a restricted harness subset (e.g., only
    ///   `Codex`): NEVER adds ungranted harnesses; only merges live models for explicitly allowed
    ///   harnesses.
    /// - When `grant.allow_all_workspaces == true` and covers all 3 legacy core harnesses
    ///   (`Codex`, `Pi`, `Agy` — unrestricted personal device pairing): dynamically merges live
    ///   discovered harnesses and freshest available models ahead of static grant snapshots.
    fn effective_peer_grant(&self, grant: PeerPermissionGrant, now: i64) -> PeerPermissionGrant {
        if !grant.allow_all_workspaces {
            return grant;
        }
        if let Some(cached) = self.peer_shared.cached_effective_peer_grant(&grant) {
            return cached;
        }
        let cache_epoch = self.peer_shared.live_catalog_epoch();
        let allow_live_harness_discovery = Self::is_unrestricted_personal_harness_grant(&grant);
        let mut merged_harnesses = Vec::new();
        let mut merged_models = BTreeMap::new();

        for harness in HarnessKind::ALL {
            let in_static = grant.allowed_harnesses.contains(&harness);
            if !in_static && !allow_live_harness_discovery {
                continue;
            }
            let live_models = self.collect_live_catalog_models_for_harness(harness, now);
            let installed =
                allow_live_harness_discovery && self.is_harness_installed_or_configured(harness, now);
            if !in_static && !installed && live_models.is_empty() {
                continue;
            }

            let mut combined = Vec::new();
            for m in &live_models {
                push_unique_model_id(&mut combined, m);
            }
            if let Some(static_models) = grant.allowed_models.get(&harness) {
                for m in static_models {
                    push_unique_model_id(&mut combined, m);
                }
            }
            if combined.is_empty() && installed {
                for opt in ModelOption::default_catalog() {
                    if opt.harness == harness {
                        push_unique_model_id(&mut combined, &opt.id);
                    }
                }
                if combined.is_empty() {
                    push_unique_model_id(&mut combined, &fallback_live_model_id_for_harness(harness));
                }
            }
            if !combined.is_empty() {
                merged_harnesses.push(harness);
                merged_models.insert(harness, combined);
            }
        }

        let effective = PeerPermissionGrant {
            allowed_harnesses: merged_harnesses,
            allowed_models: merged_models,
            ..grant.clone()
        };
        self.peer_shared
            .store_effective_peer_grant(grant, cache_epoch, effective.clone());
        effective
    }

    fn build_capabilities_response(
        &self,
        local_host_id: String,
        resolved_sw_id: Option<String>,
        grant: &PeerPermissionGrant,
    ) -> RemoteCapabilitiesResponse {
        let mut harnesses = Vec::new();
        let mut models_by_harness = BTreeMap::new();
        for harness in &grant.allowed_harnesses {
            if let Some(models) = grant.allowed_models.get(harness) {
                let mut cleaned = Vec::new();
                for m in models {
                    push_unique_model_id(&mut cleaned, m);
                }
                if !cleaned.is_empty() {
                    harnesses.push(*harness);
                    models_by_harness.insert(*harness, cleaned);
                }
            }
        }
        let mut features = vec![FEATURE_LIVE_CATALOG_REFRESH_V1.to_string()];
        if grant.has_capability(PeerCapabilityKind::ListThreads) {
            features.push(FEATURE_THREAD_INDEX_V1.to_string());
            features.push(FEATURE_THREAD_INDEX_EVENTS_V1.to_string());
        }
        if grant.has_capability(PeerCapabilityKind::CreateThread)
            && grant.has_capability(PeerCapabilityKind::Send)
        {
            features.push(FEATURE_CREATION_INTENT_V1.to_string());
        }
        if (grant.has_capability(PeerCapabilityKind::CreateThread)
            && grant.has_capability(PeerCapabilityKind::Send))
            || grant.has_capability(PeerCapabilityKind::ChangeConfig)
        {
            features.push(FEATURE_REMOTE_PERMISSION_MODE_V1.to_string());
        }
        if grant.has_capability(PeerCapabilityKind::ReadFiles) {
            features.push(FEATURE_FILE_BYTES_V1.to_string());
        }
        if grant.has_capability(PeerCapabilityKind::Send) {
            features.push(FEATURE_ATTACHMENT_UPLOAD_V1.to_string());
            features.push(FEATURE_THREAD_REFERENCES_V1.to_string());
            if grant.has_capability(PeerCapabilityKind::Steer) {
                features.push(FEATURE_REMOTE_STEER_V1.to_string());
            }
        }
        if grant.has_capability(PeerCapabilityKind::ReadThread) {
            features.push(FEATURE_CONTEXT_PROPOSALS_V1.to_string());
            features.push(FEATURE_PINNED_OUTPUTS_V1.to_string());
        }
        RemoteCapabilitiesResponse {
            host_id: local_host_id,
            shared_workspace_id: resolved_sw_id,
            harnesses,
            models_by_harness,
            capabilities: grant.capabilities.wire_compat_projection(),
            features,
        }
    }

    fn resolve_opencode_cli_refresh_target(&self, now: i64) -> Option<(PathBuf, Option<PathBuf>, Vec<(String, String)>)> {
        let (bin, extra_env) = match &self.opencode_mode {
            CoreOpenCodeMode::Disabled => return None,
            CoreOpenCodeMode::AutoDiscover { override_path } => {
                let bin = crate::process::discover_opencode_binary(override_path.as_deref())?;
                (bin, Vec::new())
            }
            CoreOpenCodeMode::CustomLaunch(cfg) => (cfg.program.clone(), cfg.env.clone()),
        };
        let cwd = self
            .db
            .list_projects(now)
            .ok()
            .and_then(|projects| {
                projects
                    .into_iter()
                    .map(|p| PathBuf::from(p.path))
                    .find(|p| p.is_dir())
            })
            .or_else(|| std::env::current_dir().ok());
        Some((bin, cwd, extra_env))
    }

    /// Control-plane Peer RPC entrypoint supporting non-blocking bounded async live catalog refresh
    /// for `get_capabilities(refresh = true)` without ever blocking or deadlocking `CoreWorker` (`WO-206`).
    pub(super) fn handle_peer_rpc_control_call(
        &mut self,
        ctx: &PeerContext,
        method: &str,
        params: serde_json::Value,
        reply_tx: ControlOneshotSender<Result<ControlResponse, ControlError>>,
        now: i64,
    ) {
        if method == METHOD_THREAD_SEND {
            if let Err(rej) = audit_remote_json_value_for_method(method, &params) {
                let _ = reply_tx.send(Ok(ControlResponse::PeerRpcResult(
                    PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason),
                )));
                return;
            }
            self.handle_peer_thread_send_control(ctx, params, reply_tx, now);
            return;
        }
        if method != METHOD_GET_CAPABILITIES {
            let reply = self.handle_peer_rpc_call(ctx, method, params, now);
            let _ = reply_tx.send(Ok(ControlResponse::PeerRpcResult(reply)));
            return;
        }
        if let Err(rej) = audit_remote_json_value_for_method(method, &params) {
            let _ = reply_tx.send(Ok(ControlResponse::PeerRpcResult(
                PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason),
            )));
            return;
        }
        let raw_grant = match self.authorize_peer_request_raw(ctx, &[], now) {
            Ok(g) => g,
            Err(reply) => {
                let _ = reply_tx.send(Ok(ControlResponse::PeerRpcResult(*reply)));
                return;
            }
        };
        let req: RemoteGetCapabilitiesParams = match parse_strict_rpc_params(params) {
            Ok(v) => v,
            Err(reply) => {
                let _ = reply_tx.send(Ok(ControlResponse::PeerRpcResult(*reply)));
                return;
            }
        };
        let resolved_sw_id = if let Some(ref sw_id) = req.shared_workspace_id {
            match self.authorize_peer_workspace(&raw_grant, sw_id) {
                Ok(ws) => Some(ws.shared_workspace_id),
                Err(reply) => {
                    let _ = reply_tx.send(Ok(ControlResponse::PeerRpcResult(*reply)));
                    return;
                }
            }
        } else {
            None
        };

        let local_host_id = self.host_identity.host_id().to_string();
        if !req.refresh || !raw_grant.allow_all_workspaces {
            let grant = self.effective_peer_grant(raw_grant, now);
            let resp = self.build_capabilities_response(local_host_id, resolved_sw_id, &grant);
            let _ = reply_tx.send(Ok(ControlResponse::PeerRpcResult(
                PeerRpcControlReply::ok(
                    serde_json::to_value(resp).unwrap_or_else(|_| serde_json::json!({})),
                ),
            )));
            return;
        }

        // Force-refresh immediately invalidates cached effective grants before re-probing live catalogs.
        self.peer_shared.bump_live_catalog_epoch();
        let allow_live_harness_discovery = Self::is_unrestricted_personal_harness_grant(&raw_grant);

        // Fast local file refresh for Pi models.json (<1ms, non-blocking) only when Pi is allowed.
        if (allow_live_harness_discovery || raw_grant.allowed_harnesses.contains(&HarnessKind::Pi))
            && (!matches!(self.pi_mode, CorePiMode::Disabled) || self.pi_factory.is_some())
        {
            let pi_json_models = read_pi_models_json_catalog();
            if !pi_json_models.is_empty() {
                self.peer_shared
                    .set_live_catalog_models(HarnessKind::Pi, pi_json_models);
            }
        }
        let grant = self.effective_peer_grant(raw_grant, now);

        let codex_allowed =
            allow_live_harness_discovery || grant.allowed_harnesses.contains(&HarnessKind::Codex);
        let opencode_allowed =
            allow_live_harness_discovery || grant.allowed_harnesses.contains(&HarnessKind::OpenCode);
        let codex_rpc = if codex_allowed && !self.codex_lifecycle.is_reclaiming() {
            self.codex_client
                .as_ref()
                .and_then(|client| client.rpc_handle().ok())
        } else {
            None
        };
        let opencode_target = if opencode_allowed {
            self.resolve_opencode_cli_refresh_target(now)
        } else {
            None
        };
        let base_resp = self.build_capabilities_response(local_host_id, resolved_sw_id, &grant);

        if codex_rpc.is_none() && opencode_target.is_none() {
            let _ = reply_tx.send(Ok(ControlResponse::PeerRpcResult(
                PeerRpcControlReply::ok(
                    serde_json::to_value(base_resp).unwrap_or_else(|_| serde_json::json!({})),
                ),
            )));
            return;
        }

        let peer_shared = Arc::clone(&self.peer_shared);
        let async_tx = self.async_result_tx.clone();
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let mut resp = base_resp;
            let codex_fut = async move {
                let Some(rpc) = codex_rpc else {
                    return None;
                };
                tokio::task::spawn_blocking(move || {
                    rpc.list_all_models_with_timeout(PEER_CAPABILITIES_CODEX_REFRESH_TIMEOUT)
                        .ok()
                })
                .await
                .ok()
                .flatten()
            };
            let opencode_fut = async move {
                let Some((bin, cwd, extra_env)) = opencode_target else {
                    return None;
                };
                tokio::task::spawn_blocking(move || {
                    list_opencode_models_via_cli(
                        &bin,
                        cwd.as_deref(),
                        &extra_env,
                        PEER_CAPABILITIES_OPENCODE_REFRESH_TIMEOUT,
                    )
                    .ok()
                })
                .await
                .ok()
                .flatten()
            };

            if let Ok((codex_res, opencode_res)) = tokio::time::timeout(
                PEER_CAPABILITIES_REFRESH_OVERALL_TIMEOUT,
                async { tokio::join!(codex_fut, opencode_fut) },
            )
            .await
            {
                if let Some(raw_codex) = codex_res {
                    let models: Vec<ModelOption> = raw_codex
                        .iter()
                        .filter(|m| !m.hidden)
                        .map(CodexModelInfo::to_model_option)
                        .collect();
                    let ids: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
                    if !ids.is_empty() {
                        peer_shared.set_live_catalog_models(HarnessKind::Codex, ids.clone());
                        merge_refreshed_models_into_response(&mut resp, HarnessKind::Codex, &ids);
                        let _ = async_tx.try_send(WorkerAsyncResult::LiveCatalogRefreshed {
                            harness: HarnessKind::Codex,
                            codex_models: Some(raw_codex),
                            models,
                        });
                    }
                }
                if let Some(oc_models) = opencode_res
                    && !oc_models.is_empty()
                {
                    let ids: Vec<String> = oc_models.iter().map(|m| m.id.clone()).collect();
                    peer_shared.set_live_catalog_models(HarnessKind::OpenCode, ids.clone());
                    merge_refreshed_models_into_response(&mut resp, HarnessKind::OpenCode, &ids);
                    let _ = async_tx.try_send(WorkerAsyncResult::LiveCatalogRefreshed {
                        harness: HarnessKind::OpenCode,
                        codex_models: None,
                        models: oc_models,
                    });
                }
            }

            let reply = PeerRpcControlReply::ok(
                serde_json::to_value(resp).unwrap_or_else(|_| serde_json::json!({})),
            );
            let _ = reply_tx.send(Ok(ControlResponse::PeerRpcResult(reply)));
        });
    }

    fn handle_peer_thread_send_control(
        &mut self,
        ctx: &PeerContext,
        params: serde_json::Value,
        reply_tx: ControlOneshotSender<Result<ControlResponse, ControlError>>,
        now: i64,
    ) {
        let mut reply_slot = Some(reply_tx);
        if let Some(reply) = self.handle_peer_thread_send_inner(ctx, params, &mut reply_slot, now)
            && let Some(tx) = reply_slot.take()
        {
            let _ = tx.send(Ok(ControlResponse::PeerRpcResult(reply)));
        }
    }

    /// Executes `METHOD_THREAD_SEND`. When `reply_slot` is `Some` and `req.steer == true`
    /// triggers an asynchronous Codex `turn/steer` or deferred ACP steer, ownership of the
    /// reply channel transfers to that async/deferred steer and this returns `None` so
    /// `CoreWorker` never blocks while still delivering the authoritative outcome (`WO-211B` R2-P1-02).
    fn handle_peer_thread_send_inner(
        &mut self,
        ctx: &PeerContext,
        params: serde_json::Value,
        reply_slot: &mut Option<ControlOneshotSender<Result<ControlResponse, ControlError>>>,
        now: i64,
    ) -> Option<PeerRpcControlReply> {
        let caller_host_id = ctx.caller_host_id.as_str();
        let local_host_id = self.host_identity.host_id().to_string();
        let caller_principal = format!("peer:{caller_host_id}");

        let grant = match self.authorize_peer_request(ctx, &[PeerCapabilityKind::Send], now) {
            Ok(g) => g,
            Err(reply) => return Some(*reply),
        };
        let req: RemoteThreadSendParams = match parse_strict_rpc_params(params) {
            Ok(v) => v,
            Err(reply) => return Some(*reply),
        };
        if req.steer && !grant.has_capability(PeerCapabilityKind::Steer) {
            return Some(PeerRpcControlReply::err(
                403,
                "permission_denied",
                "caller peer grant lacks required capability 'allow_steer'",
            ));
        }
        if req.message.trim().is_empty()
            && req.annotations.is_empty()
            && req.image_attachments.is_empty()
            && req.file_attachments.is_empty()
        {
            return Some(PeerRpcControlReply::err(
                400,
                "invalid_payload",
                "thread_send message must not be empty",
            ));
        }
        let (meta, ws) = match self.authorize_peer_thread(
            &grant,
            &req.thread_id,
            req.shared_workspace_id.as_deref(),
            now,
        ) {
            Ok(pair) => pair,
            Err(reply) => return Some(*reply),
        };
        if req.steer && !self.has_steerable_active_turn(&meta.id, meta.harness) {
            return Some(PeerRpcControlReply::err(
                409,
                "no_active_turn",
                "target thread has no active steerable turn; send a normal prompt instead",
            ));
        }
        if !req.steer
            && !grant.has_capability(PeerCapabilityKind::Steer)
            && self.has_active_or_launching_turn(&meta.id, meta.harness)
        {
            return Some(PeerRpcControlReply::err(
                403,
                "permission_denied",
                "caller peer grant lacks required capability 'allow_steer' while a turn is running",
            ));
        }
        let steer_policy = if req.steer {
            PromptSteerPolicy::RequireSteer
        } else if !grant.has_capability(PeerCapabilityKind::Steer) {
            PromptSteerPolicy::ForbidSteer
        } else {
            PromptSteerPolicy::Auto
        };
        // P1-R12-01(b/c): Before accepting a remote prompt on an ACP thread whose live
        // client is pending recycle, recycle it if background activity is now idle; if
        // background activity is still running, reject with 409 rather than sending on a
        // dirty client with diverged in-process config.
        if meta.harness.is_acp() && self.agy_pending_recycle_threads.contains_key(&meta.id) {
            self.try_recycle_pending_agy_client_if_idle(&meta.id, now);
            if self.agy_pending_recycle_threads.contains_key(&meta.id)
                && self.agy_clients.contains_key(&meta.id)
            {
                return Some(PeerRpcControlReply::err(
                    409,
                    "session_pending_recycle",
                    format!(
                        "{} 当前会话存在待回收的配置变更且仍有后台任务运行中，暂不能在未回收的会话上发送新消息，请等待后台任务结束后重试",
                        meta.harness.label()
                    ),
                ));
            }
        }
        let validated_images = match validate_remote_send_image_attachments(
            self.db.attachments_dir(),
            &req.image_attachments,
        ) {
            Ok(imgs) => imgs,
            Err(err) => {
                return Some(PeerRpcControlReply::err(
                    err.status_code,
                    err.code,
                    err.message,
                ));
            }
        };
        let validated_files = match validate_remote_send_file_attachments_for_workspace(
            self.db.attachments_dir(),
            Some(&ws.shared_workspace_id),
            &req.file_attachments,
        ) {
            Ok(files) => files,
            Err(err) => {
                return Some(PeerRpcControlReply::err(
                    err.status_code,
                    err.code,
                    err.message,
                ));
            }
        };
        let composed_content =
            crate::model::compose_prompt_with_file_paths(&req.message, &validated_files);
        let normalized_refs = normalize_incoming_peer_references(req.references, &local_host_id);
        let origin = SubmitOrigin::Delegation {
            request_id: meta
                .delegation_request_id
                .clone()
                .unwrap_or_else(|| format!("peer-send-{caller_host_id}-{now}")),
            parent_thread_id: caller_principal,
        };
        let mut pending_steer = if req.steer {
            reply_slot.take().map(|tx| {
                PendingRemoteSteerReply::new(
                    tx,
                    local_host_id.clone(),
                    meta.id.clone(),
                    meta.harness,
                )
            })
        } else {
            None
        };
        let had_async_reply_slot = pending_steer.is_some();
        let outcome = if !validated_images.is_empty() {
            self.handle_submit_prompt_inner_with_options(
                "SubmitMediaPrompt",
                meta.workspace_id.clone(),
                Some(meta.id.clone()),
                composed_content,
                meta.harness,
                meta.model_id.clone(),
                meta.thinking_level,
                origin,
                normalized_refs,
                req.annotations,
                validated_images,
                false,
                true,
                steer_policy,
                &mut pending_steer,
                now,
            )
        } else if req.annotations.is_empty() {
            self.handle_submit_prompt_inner_with_options(
                "SubmitPrompt",
                meta.workspace_id.clone(),
                Some(meta.id.clone()),
                composed_content,
                meta.harness,
                meta.model_id.clone(),
                meta.thinking_level,
                origin,
                normalized_refs,
                Vec::new(),
                Vec::new(),
                false,
                false,
                steer_policy,
                &mut pending_steer,
                now,
            )
        } else {
            self.handle_submit_prompt_inner_with_options(
                "SubmitAnnotatedPrompt",
                meta.workspace_id.clone(),
                Some(meta.id.clone()),
                composed_content,
                meta.harness,
                meta.model_id.clone(),
                meta.thinking_level,
                origin,
                normalized_refs,
                req.annotations,
                Vec::new(),
                false,
                false,
                steer_policy,
                &mut pending_steer,
                now,
            )
        };
        // Ownership transferred to async Codex `turn/steer` or deferred ACP steer queue:
        // do not reply early; that path will deliver the real success/409 steer_failed receipt.
        if had_async_reply_slot && pending_steer.is_none() && outcome.submitted && outcome.steered {
            return None;
        }
        if let Some(pending) = pending_steer.take()
            && let Some(tx) = pending.into_raw_sender()
        {
            *reply_slot = Some(tx);
        }
        if !outcome.submitted {
            return Some(PeerRpcControlReply::err(
                400,
                "submit_rejected",
                "host rejected message submission (check model vision support or thread state)",
            ));
        }
        if req.steer && !outcome.steered {
            return Some(PeerRpcControlReply::err(
                409,
                "steer_failed",
                outcome
                    .steer_error
                    .unwrap_or_else(|| "host failed to steer active turn".to_string()),
            ));
        }
        let latest_seq = self
            .db
            .load_transcript_tail(&meta.id, 1)
            .ok()
            .and_then(|p| p.latest_seq);
        Some(PeerRpcControlReply::ok(serde_json::json!({
            "ok": true,
            "host_id": local_host_id,
            "thread_id": meta.id,
            "harness": meta.harness.code(),
            "latest_seq": latest_seq,
            "steered": outcome.steered,
        })))
    }

    fn authorize_peer_workspace(
        &self,
        grant: &PeerPermissionGrant,
        shared_workspace_id: &str,
    ) -> Result<crate::peer::AuthorizedSharedWorkspace, Box<PeerRpcControlReply>> {
        let valid = validate_opaque_remote_id("shared_workspace_id", shared_workspace_id)
            .map_err(|rej| {
                Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
            })?;
        if !grant.allows_workspace(&valid) {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            )));
        }
        match self.db.resolve_authorized_shared_workspace(&valid) {
            Ok(Some(ws)) => Ok(ws),
            Ok(None) => Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            ))),
            Err(err) => Err(Box::new(PeerRpcControlReply::err(
                500,
                "store_error",
                err.to_string(),
            ))),
        }
    }

    fn authorize_peer_thread(
        &self,
        grant: &PeerPermissionGrant,
        thread_id: &str,
        expected_shared_workspace_id: Option<&str>,
        now: i64,
    ) -> Result<(ThreadSummary, crate::peer::AuthorizedSharedWorkspace), Box<PeerRpcControlReply>> {
        self.authorize_peer_thread_with_archive_option(
            grant,
            thread_id,
            expected_shared_workspace_id,
            false,
            now,
        )
    }

    fn authorize_peer_thread_with_archive_option(
        &self,
        grant: &PeerPermissionGrant,
        thread_id: &str,
        expected_shared_workspace_id: Option<&str>,
        allow_archived: bool,
        now: i64,
    ) -> Result<(ThreadSummary, crate::peer::AuthorizedSharedWorkspace), Box<PeerRpcControlReply>> {
        let tid = validate_opaque_remote_id("thread_id", thread_id).map_err(|rej| {
            Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
        })?;
        let valid_expected = if let Some(expected) = expected_shared_workspace_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(
                validate_opaque_remote_id("shared_workspace_id", expected).map_err(|rej| {
                    Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
                })?,
            )
        } else {
            None
        };
        let meta = match self.db.get_thread_metadata_strict_harness(&tid, now) {
            Ok(Some(m)) => m,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    404,
                    "not_found",
                    "resource not found",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        if !allow_archived {
            match self.db.get_thread_archived_at_ms(&tid) {
                Ok(Some(_)) => {
                    return Err(Box::new(PeerRpcControlReply::err(
                        404,
                        "not_found",
                        "resource not found",
                    )));
                }
                Ok(None) => {}
                Err(err) => {
                    return Err(Box::new(PeerRpcControlReply::err(
                        500,
                        "store_error",
                        err.to_string(),
                    )));
                }
            }
        }
        let auth_ws = match self
            .db
            .resolve_authorized_shared_workspace_for_project(&meta.workspace_id)
        {
            Ok(Some(ws)) => ws,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    404,
                    "not_found",
                    "resource not found",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        if let Some(ref expected) = valid_expected
            && &auth_ws.shared_workspace_id != expected
        {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            )));
        }
        if !grant.allows_workspace(&auth_ws.shared_workspace_id)
            || !grant.allows_harness_and_model(meta.harness, meta.model_id.as_deref())
        {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            )));
        }
        // WO-154: Peer infectious least-privilege invariant — a handoff thread carries context
        // from all earlier segments in its chain, so caller must hold grants for every participating
        // harness up to this thread; otherwise fail closed with 404.
        match self.db.list_chain_harnesses_up_to(&meta.id) {
            Ok(chain_harnesses) => {
                if chain_harnesses
                    .iter()
                    .any(|&h| !grant.allowed_harnesses.contains(&h))
                {
                    return Err(Box::new(PeerRpcControlReply::err(
                        404,
                        "not_found",
                        "resource not found",
                    )));
                }
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        }
        Ok((meta, auth_ws))
    }

    fn authorize_peer_manage_or_send(
        &self,
        ctx: &PeerContext,
        now: i64,
    ) -> Result<PeerPermissionGrant, Box<PeerRpcControlReply>> {
        let grant = self.authorize_peer_request(ctx, &[], now)?;
        if !grant.has_capability(PeerCapabilityKind::ChangeConfig)
            && !grant.has_capability(PeerCapabilityKind::Send)
        {
            return Err(Box::new(PeerRpcControlReply::err(
                403,
                "permission_denied",
                "caller peer grant lacks required management/send capability ('allow_change_config' or 'allow_send')",
            )));
        }
        Ok(grant)
    }

    fn authorize_peer_scheduled_task(
        &self,
        grant: &PeerPermissionGrant,
        task_id: &str,
        expected_shared_workspace_id: Option<&str>,
    ) -> Result<
        (
            crate::schedule::ScheduledTaskRecord,
            crate::peer::AuthorizedSharedWorkspace,
        ),
        Box<PeerRpcControlReply>,
    > {
        let valid_tid = validate_opaque_remote_id("task_id", task_id).map_err(|rej| {
            Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
        })?;
        let valid_expected = if let Some(expected) = expected_shared_workspace_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(
                validate_opaque_remote_id("shared_workspace_id", expected).map_err(|rej| {
                    Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
                })?,
            )
        } else {
            None
        };
        let task = match self.db.get_scheduled_task(&valid_tid) {
            Ok(Some(t)) => t,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    404,
                    "not_found",
                    "resource not found",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        let auth_ws = match self
            .db
            .resolve_authorized_shared_workspace_for_project(&task.workspace_id)
        {
            Ok(Some(ws)) => ws,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    404,
                    "not_found",
                    "resource not found",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        if let Some(ref expected) = valid_expected
            && &auth_ws.shared_workspace_id != expected
        {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            )));
        }
        if !grant.allows_workspace(&auth_ws.shared_workspace_id)
            || !grant.allowed_harnesses.contains(&task.harness)
        {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            )));
        }
        if let Some(ref model_id) = task
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !grant.allows_harness_and_model(task.harness, Some(model_id))
        {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            )));
        }
        Ok((task, auth_ws))
    }

    fn build_remote_scheduled_task_summary(
        &self,
        host_id: &str,
        ws: &crate::peer::AuthorizedSharedWorkspace,
        task: &crate::schedule::ScheduledTaskRecord,
    ) -> RemoteScheduledTaskSummary {
        RemoteScheduledTaskSummary {
            host_id: host_id.to_string(),
            task_id: task.id.clone(),
            shared_workspace_id: ws.shared_workspace_id.clone(),
            workspace_name: ws.project_name.clone(),
            name: task.name.clone(),
            prompt: task.prompt.clone(),
            harness: task.harness,
            model_id: task.model_id.clone(),
            thinking_level: task.thinking_level,
            spec: task.spec.clone(),
            enabled: task.enabled,
            next_run_at_ms: task.next_run_at_ms,
            last_run_id: task.last_run_id.clone(),
            last_thread_id: task.last_thread_id.clone(),
            last_run_status: task.last_run_status,
            last_run_at_ms: task.last_run_at_ms,
            last_finished_at_ms: task.last_finished_at_ms,
            last_error: task.last_error.clone(),
            last_result_summary: task.last_result_summary.clone(),
            consecutive_failures: task.consecutive_failures,
            updated_at_ms: task.updated_at_ms,
        }
    }

    fn delegation_visible_to_grant(
        &self,
        grant: &PeerPermissionGrant,
        rec: &DelegationRecord,
    ) -> bool {
        if !grant.allowed_harnesses.contains(&rec.harness) {
            return false;
        }
        let Ok(Some(ws)) = self
            .db
            .resolve_authorized_shared_workspace_for_project(&rec.workspace_id)
        else {
            return false;
        };
        grant.allows_workspace(&ws.shared_workspace_id)
    }

    pub(super) fn handle_peer_rpc_call(
        &mut self,
        ctx: &PeerContext,
        method: &str,
        params: serde_json::Value,
        now: i64,
    ) -> PeerRpcControlReply {
        if let Err(rej) = audit_remote_json_value_for_method(method, &params) {
            return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
        }
        let caller_host_id = ctx.caller_host_id.as_str();
        let _conn_id = ctx.conn_id;
        let local_host_id = self.host_identity.host_id().to_string();
        let caller_principal = format!("peer:{caller_host_id}");

        match method {
            METHOD_LIST_SHARED_WORKSPACES => {
                let grant = match self.authorize_peer_request(ctx, &[], now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                match self.db.list_authorized_shared_workspaces() {
                    Ok(rows) => {
                        let workspaces: Vec<RemoteSharedWorkspaceInfo> = rows
                            .into_iter()
                            .filter(|ws| grant.allows_workspace(&ws.shared_workspace_id))
                            .map(|ws| RemoteSharedWorkspaceInfo {
                                shared_workspace_id: ws.shared_workspace_id,
                                name: ws.project_name,
                            })
                            .collect();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(ListSharedWorkspacesResponse {
                                host_id: local_host_id,
                                workspaces,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_GET_CAPABILITIES => {
                let grant = match self.authorize_peer_request(ctx, &[], now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteGetCapabilitiesParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let resolved_sw_id = if let Some(ref sw_id) = req.shared_workspace_id {
                    match self.authorize_peer_workspace(&grant, sw_id) {
                        Ok(ws) => Some(ws.shared_workspace_id),
                        Err(reply) => return *reply,
                    }
                } else {
                    None
                };
                let resp = self.build_capabilities_response(local_host_id, resolved_sw_id, &grant);
                PeerRpcControlReply::ok(
                    serde_json::to_value(resp).unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_CREATE_THREAD => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::CreateThread, PeerCapabilityKind::Send],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteCreateThreadParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref op_id) = req.client_op_id
                    && let Err(rej) = validate_opaque_remote_id("client_op_id", op_id)
                {
                    return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                }
                if req.first_prompt.trim().is_empty()
                    && req.annotations.is_empty()
                    && req.image_attachments.is_empty()
                    && req.file_attachments.is_empty()
                {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "create_thread first_prompt must not be empty",
                    );
                }
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                let requested_model = req
                    .model_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let effective_model_id: String = if let Some(m) = requested_model {
                    if !grant.allows_harness_and_model(req.harness, Some(m)) {
                        return PeerRpcControlReply::err(
                            403,
                            "permission_denied",
                            format!(
                                "harness '{}' with model '{}' is not permitted by peer grant",
                                req.harness.code(),
                                m
                            ),
                        );
                    }
                    m.to_string()
                } else if let Some(default_model) = grant.default_model_for_harness(req.harness) {
                    default_model.to_string()
                } else {
                    return PeerRpcControlReply::err(
                        403,
                        "permission_denied",
                        format!(
                            "harness '{}' is not permitted by peer grant",
                            req.harness.code()
                        ),
                    );
                };

                let validated_permission_mode = match req
                    .permission_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw_mode) => {
                        match validate_remote_permission_mode_for_harness(
                            req.harness,
                            raw_mode,
                            true,
                        ) {
                            Ok(mode) => Some(mode),
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    err.status_code,
                                    err.code,
                                    err.message,
                                );
                            }
                        }
                    }
                    None => None,
                };

                let validated_images = match validate_remote_send_image_attachments(
                    self.db.attachments_dir(),
                    &req.image_attachments,
                ) {
                    Ok(imgs) => imgs,
                    Err(err) => {
                        return PeerRpcControlReply::err(err.status_code, err.code, err.message);
                    }
                };
                let validated_files = match validate_remote_send_file_attachments_for_workspace(
                    self.db.attachments_dir(),
                    Some(&workspace.shared_workspace_id),
                    &req.file_attachments,
                ) {
                    Ok(files) => files,
                    Err(err) => {
                        return PeerRpcControlReply::err(err.status_code, err.code, err.message);
                    }
                };

                let creation_origin = match req
                    .creation_intent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    None => ThreadCreationOrigin::Unknown,
                    Some(intent) if intent.eq_ignore_ascii_case("interactive") => {
                        ThreadCreationOrigin::UserPeer
                    }
                    Some(other) => {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            format!("unsupported creation_intent '{other}'"),
                        );
                    }
                };
                let creation_meta = crate::store::ThreadCreationMeta::from_origin(creation_origin);

                // Ordinary remote thread creation: never creates a delegation record or fake
                // parent lineage, and uses a non-User background origin so the callee desktop UI
                // does not hijack local focus away from the callee operator.
                let origin = SubmitOrigin::Delegation {
                    request_id: String::new(),
                    parent_thread_id: String::new(),
                };
                let composed_first_prompt = crate::model::compose_prompt_with_file_paths(
                    &req.first_prompt,
                    &validated_files,
                );
                let normalized_refs =
                    normalize_incoming_peer_references(req.references, &local_host_id);
                let harness_prompt =
                    crate::delegation::tools::format_prompt_with_references_and_annotations(
                        &composed_first_prompt,
                        &normalized_refs,
                        &req.annotations,
                    );
                let (mut created_thread, user_item, created_new_thread) = match self
                    .db
                    .submit_prompt_with_creation_meta(
                        &workspace.project_id,
                        None,
                        &composed_first_prompt,
                        req.harness,
                        Some(effective_model_id.as_str()),
                        req.thinking_level,
                        &origin,
                        Some(&creation_meta),
                        &normalized_refs,
                        &req.annotations,
                        &validated_images,
                        now,
                    ) {
                    Ok(triple) => triple,
                    Err(err) => {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                };

                // Persist requested permission/execution mode BEFORE harness launch so Turn 1
                // starts immediately with the chosen policy (e.g. `codex-full-access` ->
                // `approvalPolicy=never` & `danger-full-access`, `WO-211A`).
                if let Some(ref perm_mode) = validated_permission_mode {
                    if let Err(err) = self.db.update_thread_permission_mode(
                        &created_thread.id,
                        Some(perm_mode),
                        now,
                    ) {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                    let journal_kind = if req.harness == HarnessKind::Codex {
                        "codex.permission.set"
                    } else {
                        "agy.mode.initial"
                    };
                    let _ = self.db.append_journal_event(
                        Some(&created_thread.id),
                        journal_kind,
                        &serde_json::json!({ "mode_id": perm_mode }).to_string(),
                        now,
                    );
                    created_thread.permission_mode = Some(perm_mode.clone());
                }

                let response_model = created_thread
                    .model_id
                    .clone()
                    .or_else(|| Some(effective_model_id.clone()));
                let response_thinking = created_thread.thinking_level;
                let response_permission_mode = created_thread.permission_mode.clone();
                let user_item_seq = user_item.item_seq;
                let created_tid = created_thread.id.clone();

                self.emit(CoreEvent::PromptSubmitted {
                    thread: created_thread.clone(),
                    user_item,
                    created_new_thread,
                    origin,
                });
                self.enqueue_and_dispatch_prompt_with_images(
                    created_thread,
                    harness_prompt,
                    validated_images,
                    Some(effective_model_id),
                    response_thinking,
                    None,
                    now,
                );

                PeerRpcControlReply::ok(
                    serde_json::to_value(RemoteCreateThreadResponse {
                        host_id: local_host_id,
                        thread_id: created_tid,
                        shared_workspace_id: workspace.shared_workspace_id,
                        harness: req.harness,
                        model_id: response_model,
                        thinking_level: response_thinking,
                        permission_mode: response_permission_mode,
                        user_item_seq,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_UPDATE_THREAD_CONFIG => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ChangeConfig],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteUpdateThreadConfigParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (mut meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let mut target_model = if let Some(ref raw_model) = req.model_id {
                    let trimmed = raw_model.trim();
                    if trimmed.is_empty() {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            "update_thread_config model_id must not be empty",
                        );
                    }
                    if !grant.allows_harness_and_model(meta.harness, Some(trimmed)) {
                        return PeerRpcControlReply::err(
                            403,
                            "permission_denied",
                            format!(
                                "harness '{}' with model '{}' is not permitted by peer grant",
                                meta.harness.code(),
                                trimmed
                            ),
                        );
                    }
                    Some(trimmed.to_string())
                } else {
                    meta.model_id.clone()
                };
                let mut target_thinking = req.thinking_level.or(meta.thinking_level);
                let requested_permission_mode = match req
                    .permission_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw_mode) => {
                        match validate_remote_permission_mode_for_harness(
                            meta.harness,
                            raw_mode,
                            false,
                        ) {
                            Ok(mode) => Some(mode),
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    err.status_code,
                                    err.code,
                                    err.message,
                                );
                            }
                        }
                    }
                    None => None,
                };

                // Pre-validate permission_mode preconditions BEFORE applying any config mutations
                // (atomic behavior + parity with local `SetAgySessionMode` / `SetThreadPermissionMode`, P1-05).
                if let Some(ref next_mode) = requested_permission_mode {
                    match meta.harness {
                        HarnessKind::Codex => match self.try_codex_role_for_thread(&meta.id) {
                            Ok(CodexClientRole::ReadOnlyReview)
                                if next_mode != crate::model::CODEX_MODE_READ_ONLY_STRICT =>
                            {
                                return PeerRpcControlReply::err(
                                    403,
                                    "permission_denied",
                                    "只读验收会话（readonly_review）已锁定强只读权限，禁止运行期提权或切换权限模式",
                                );
                            }
                            Err(reason) => {
                                return PeerRpcControlReply::err(
                                    400,
                                    "config_update_failed",
                                    reason,
                                );
                            }
                            Ok(_) => {}
                        },
                        h if h.is_acp() => {
                            if self.acp_factory_for(h).is_none() {
                                return PeerRpcControlReply::err(
                                    400,
                                    "adapter_unavailable",
                                    format!("{} ACP 适配器未启用，无法切换执行模式", h.label()),
                                );
                            }
                        }
                        other => {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                format!("{} 不支持权限或执行模式切换", other.label()),
                            );
                        }
                    }
                }

                // P1-R2-02 + P1-R3-01 + P1-R4-01/02/03 + P1-R6-01..04 + P1-R7-01..05 + P2-R7-01 (WO-211A):
                // 1) Under strict model confirmation, immediately reject ACP `model_id` switches
                //    when a foreground turn or pending user interaction is active (Path A).
                // 2) Capture the REAL original in-memory snapshot BEFORE any ACP operation so
                //    mode-only or config failures restore exact pre-request memory (`P2-R7-01`).
                // 3) Hold `AgyConfigUpdateSuppressionGuard` across the entire synchronous update
                //    window to suppress BOTH `ConfigUpdate` and `ModeUpdate` notifications at the
                //    reader layer (`P1-R7-01`, `P1-R7-02`).
                // 4) If ANY live mutating ACP RPC (`session/set_mode` or `session/set_config_option`)
                //    was dispatched and a later confirmation/override/DB step fails, tear down the
                //    ACP client directly instead of issuing compensating RPCs (`P1-R7-03`, `P1-R7-04`).
                // 5) Commit ALL fields (`model_id`, `thinking_level`, `permission_mode`, cross-family
                //    `native_epoch` advance & `native_session_id` reset/binding — even when
                //    `permission_mode` is omitted!) in ONE SQLite `IMMEDIATE` transaction (`P1-R7-05`).
                struct AcpModeSwitchGuard {
                    spawned_new_client: bool,
                    cold_resumed: bool,
                    deferred_commit: Option<DeferredAgyEnsureCommit>,
                }
                let explicit_target_model = req
                    .model_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let will_update_config = req.model_id.is_some() || req.thinking_level.is_some();
                let will_mutate_acp_live = will_update_config || requested_permission_mode.is_some();
                // P1-R8-01 / P1-R10-03 (WO-211A): Reject ANY remote ACP update that would trigger
                // live mutations (mode-only, thinking-only, model, or combined) with 409 whenever
                // a foreground turn, pending user interaction, or confirmed background activity
                // (detached task, running subagent, wake observer, native RUNNING, active
                // delegation/watch) is active — never mutate, write DB, or recycle/interrupt an
                // active ACP session.
                if meta.harness.is_acp() && will_mutate_acp_live {
                    let has_active_foreground = self.active_agy_turns.contains_key(&meta.id)
                        || self
                            .pending_agy_interactions
                            .values()
                            .any(|p| p.local_thread_id == meta.id)
                        || self
                            .agy_clients
                            .get(&meta.id)
                            .is_some_and(|c| c.pending_server_request_count() > 0);
                    let has_active_background =
                        self.has_active_agy_background_activity(&meta.id, now);
                    if has_active_foreground || has_active_background {
                        return PeerRpcControlReply::err(
                            409,
                            "config_update_failed",
                            if has_active_background && !has_active_foreground {
                                format!(
                                    "{} 当前会话仍有后台任务、子代理或唤醒监听运行中，无法立即更新会话配置或执行模式",
                                    meta.harness.label()
                                )
                            } else {
                                format!(
                                    "{} 当前会话正在运行回合或存在待处理用户交互，无法立即更新会话配置或执行模式",
                                    meta.harness.label()
                                )
                            },
                        );
                    }
                    // P1-R12-01 / P1-R12-02 / P1-R12-03 / P1-R17-02: If the thread had a
                    // dirty/deferred-config client pending recycle from a prior
                    // background-keepalive event, recycle it cleanly now that the session is idle
                    // before applying a new remote update. Whenever pre-request recycling actually
                    // ran (or cleared the pending-recycle client, potentially consuming independent
                    // `ModeUpdate` events into SQLite), re-read authoritative `meta` from SQLite
                    // BEFORE capturing `prev_committed_mode` or sending any mutating RPC; abort
                    // with 500 on DB read error instead of continuing with a stale snapshot.
                    if self.agy_pending_recycle_threads.contains_key(&meta.id) {
                        let recycled = self.try_recycle_pending_agy_client_if_idle(&meta.id, now);
                        if self.agy_pending_recycle_threads.contains_key(&meta.id)
                            && self.agy_clients.contains_key(&meta.id)
                        {
                            return PeerRpcControlReply::err(
                                409,
                                "config_update_failed",
                                format!(
                                    "{} 当前会话存在待回收的脏配置状态且暂不可安全回收，请稍后重试",
                                    meta.harness.label()
                                ),
                            );
                        }
                        if recycled || !self.agy_pending_recycle_threads.contains_key(&meta.id) {
                            meta = match self.db.get_thread_metadata(&meta.id, now) {
                                Ok(Some(fresh)) => fresh,
                                Ok(None) => {
                                    return PeerRpcControlReply::err(
                                        404,
                                        "thread_not_found",
                                        format!("thread '{}' not found", meta.id),
                                    );
                                }
                                Err(err) => {
                                    return PeerRpcControlReply::err(
                                        500,
                                        "store_error",
                                        err.to_string(),
                                    );
                                }
                            };
                            if req.model_id.is_none() {
                                target_model = meta.model_id.clone();
                            }
                            target_thinking = req.thinking_level.or(meta.thinking_level);
                        }
                    }
                }
                // P1-R17-03: Resolve the authoritative committed execution mode into a concrete
                // string using `meta.harness` right at request entry (`OpenCode -> "build"`,
                // `Kilo -> "code"`, `Cline -> "act"`, `Agy -> "default"` when unset) so later
                // teardown/disconnect/reclaim paths NEVER query SQLite or re-infer harness kind.
                let prev_committed_mode = Self::resolve_committed_acp_mode(
                    meta.harness,
                    meta.permission_mode.as_deref(),
                );
                let prev_agy_current_mode = self.agy_current_modes.get(&meta.id).cloned();
                let prev_agy_config_options = self.agy_config_options.get(&meta.id).cloned();
                let prev_agy_available_models = self.agy_available_models.get(&meta.id).cloned();
                let prev_agy_reported_model = self
                    .agy_clients
                    .get(&meta.id)
                    .and_then(AgyClient::acp_reported_model);
                let prev_agy_reported_mode = self
                    .agy_clients
                    .get(&meta.id)
                    .and_then(AgyClient::acp_reported_mode);
                let prev_agy_opened_family = self
                    .agy_clients
                    .get(&meta.id)
                    .and_then(AgyClient::opened_model_family);

                let rollback_acp_on_failure = |this: &mut Self,
                                               spawned_new_client: bool,
                                               cold_resumed_client: bool,
                                               mutated_live_client: bool,
                                               mutated_live_mode: bool,
                                               has_drained_events: bool| {
                    let keep_reused_client_for_bg = !spawned_new_client
                        && this.agy_clients.contains_key(&meta.id)
                        && (this.has_active_agy_background_activity(&meta.id, now)
                            || this.has_queued_agy_events(&meta.id)
                            || has_drained_events);
                    if spawned_new_client || (mutated_live_client && !keep_reused_client_for_bg) {
                        this.shutdown_agy_client_for_permission_restart(&meta.id);
                        // P1-R15-03 / P1-R16-03 / P1-R17-03: Whenever `session/set_mode` mutated
                        // the preserved native session (reused client OR cold-resumed persisted
                        // SID) and this update failed without committing, record the pre-resolved
                        // concrete committed mode snapshot directly in `agy_pending_mode_restore`
                        // without re-querying SQLite or re-inferring harness.
                        if mutated_live_mode && (!spawned_new_client || cold_resumed_client) {
                            this.record_agy_pending_mode_restore(&meta.id, &prev_committed_mode);
                        }
                    } else if mutated_live_client && keep_reused_client_for_bg {
                        this.mark_agy_pending_recycle_with_committed_mode(
                            &meta.id,
                            mutated_live_mode,
                            prev_committed_mode.clone(),
                        );
                    }
                    this.restore_agy_memory_snapshot(
                        &meta.id,
                        prev_agy_current_mode.clone(),
                        prev_agy_config_options.clone(),
                        prev_agy_available_models.clone(),
                        prev_agy_reported_model.as_deref(),
                        prev_agy_reported_mode.as_deref(),
                        prev_agy_opened_family,
                    );
                };

                // P1-R8-03 / P1-R17-01 (WO-211A): Suppress ONLY when a real mutating ACP RPC is
                // about to be dispatched — mode suppression lazily right before a live
                // `session/set_mode` RPC, and config suppression lazily inside
                // `apply_agy_config_overrides_with_options` (returned in
                // `AgyConfigOverrideOutcome::config_update_suppress_guard` and held here until
                // commit/post-commit cleanup completes). Zero modifying RPCs activate zero guards.
                let mut _acp_config_update_suppress_guards: Vec<AgyConfigUpdateSuppressionGuard> =
                    Vec::new();
                let mut acp_mode_guard: Option<AcpModeSwitchGuard> = None;
                let mut sent_live_acp_mutation = false;
                let mut sent_live_acp_mode_mutation = false;
                let mut total_config_rpc_count = 0usize;
                if let Some(ref next_mode) = requested_permission_mode
                    && meta.harness.is_acp()
                {
                    let wants_skip = meta.harness.is_agy_native()
                        && crate::model::AgyModeOption::is_dangerously_skip_permissions_mode_id(
                            next_mode,
                        );
                    let ensure_target_model = if will_update_config {
                        target_model.as_deref()
                    } else {
                        None
                    };
                    let ensure = match self.ensure_agy_client_for_remote_mode_switch(
                        &meta.id,
                        &meta.workspace_id,
                        ensure_target_model,
                        None,
                        wants_skip,
                        now,
                    ) {
                        Ok(ensure) => ensure,
                        Err(err) => {
                            rollback_acp_on_failure(self, false, false, false, false, false);
                            return PeerRpcControlReply::err(
                                400,
                                "config_update_failed",
                                err.message,
                            );
                        }
                    };
                    if ensure.spawned_new_client {
                        // P1-R9 boundary guard: if cold-resuming (`session/load`) produced
                        // pending bidirectional interactions (`PermissionRequested` /
                        // `ElicitationRequested`) while the caller also requested a multi-step
                        // `model + thinking` update, reject with 409 BEFORE dispatching any
                        // mutating RPC so post-commit idle client recycling can never orphan
                        // pending bidirectional interactions.
                        let has_cold_resume_bidir = ensure
                            .deferred_commit
                            .as_ref()
                            .is_some_and(
                                DeferredAgyEnsureCommit::has_pending_bidirectional_interactions,
                            )
                            || self
                                .agy_clients
                                .get(&meta.id)
                                .is_some_and(|c| c.pending_server_request_count() > 0);
                        let non_agy_mode_uses_config_option = !meta.harness.is_agy_native()
                            && self.agy_config_options.get(&meta.id).is_some_and(|opts| {
                                opts.iter().any(|o| {
                                    o.category.as_deref() == Some("mode") || o.id == "mode"
                                })
                            });
                        let requests_multi_step_config = will_update_config
                            && ((req.model_id.is_some() && req.thinking_level.is_some())
                                || non_agy_mode_uses_config_option
                                || self.would_send_multi_step_agy_config_rpcs(
                                    &meta.id,
                                    target_model.as_deref(),
                                    target_thinking,
                                    explicit_target_model.is_some(),
                                    ensure.cold_resumed,
                                ));
                        if has_cold_resume_bidir && requests_multi_step_config {
                            rollback_acp_on_failure(
                                self,
                                ensure.spawned_new_client,
                                ensure.cold_resumed,
                                false,
                                false,
                                false,
                            );
                            return PeerRpcControlReply::err(
                                409,
                                "config_update_failed",
                                format!(
                                    "{} 冷恢复会话存在待处理用户交互，无法同时执行多步模型与思考档位配置更新",
                                    meta.harness.label()
                                ),
                            );
                        }
                    }
                    // P1-R10-01 / P1-R11-01 / P1-R17-01: Execute deferred `session_set_mode(default)`
                    // for skip-permissions cold-resume ONLY AFTER the pre-mutation 409 guard passes,
                    // activating `suppress_mode_updates()` lazily ONLY when an actual RPC will be
                    // dispatched. Any failure MUST roll back immediately.
                    let mut mode_suppress_guard_active = false;
                    if ensure.needs_reset_to_default_for_skip {
                        if let Some(client) = self.agy_clients.get(&meta.id) {
                            if client.will_send_rpc_for_session_set_mode(
                                crate::model::AGY_MODE_DEFAULT,
                            ) {
                                _acp_config_update_suppress_guards
                                    .push(client.suppress_mode_updates());
                                mode_suppress_guard_active = true;
                                sent_live_acp_mutation = true;
                                sent_live_acp_mode_mutation = true;
                            }
                        }
                        let reset_res = self
                            .agy_clients
                            .get(&meta.id)
                            .ok_or_else(|| {
                                HarnessError::new(format!(
                                    "{} ACP 会话进程未就绪",
                                    meta.harness.label()
                                ))
                            })
                            .and_then(|client| {
                                client.session_set_mode(
                                    &ensure.session_id,
                                    crate::model::AGY_MODE_DEFAULT,
                                )
                            });
                        match reset_res {
                            Ok(reset_outcome) => {
                                if reset_outcome.used_config_option_fallback {
                                    total_config_rpc_count += 1;
                                }
                            }
                            Err(err) => {
                                rollback_acp_on_failure(
                                    self,
                                    ensure.spawned_new_client,
                                    ensure.cold_resumed,
                                    sent_live_acp_mutation,
                                    sent_live_acp_mode_mutation,
                                    false,
                                );
                                return PeerRpcControlReply::err(
                                    400,
                                    "config_update_failed",
                                    err.message,
                                );
                            }
                        }
                    }
                    // P1-R18-01: Activate mode suppression and mark live mode mutation ONLY when
                    // `session_set_mode(next_mode)` will actually dispatch an ACP RPC (preserving
                    // flags already set if `needs_reset_to_default_for_skip` sent an RPC above).
                    if let Some(client) = self.agy_clients.get(&meta.id) {
                        let will_send_mode_rpc =
                            client.will_send_rpc_for_session_set_mode(next_mode);
                        if will_send_mode_rpc {
                            if !mode_suppress_guard_active {
                                _acp_config_update_suppress_guards
                                    .push(client.suppress_mode_updates());
                            }
                            sent_live_acp_mutation = true;
                            sent_live_acp_mode_mutation = true;
                        }
                    }
                    let set_mode_res = self
                        .agy_clients
                        .get(&meta.id)
                        .ok_or_else(|| {
                            HarnessError::new(format!(
                                "{} ACP 会话进程未就绪",
                                meta.harness.label()
                            ))
                        })
                        .and_then(|client| client.session_set_mode(&ensure.session_id, next_mode));
                    let mode_outcome = match set_mode_res {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            rollback_acp_on_failure(
                                self,
                                ensure.spawned_new_client,
                                ensure.cold_resumed,
                                sent_live_acp_mutation,
                                sent_live_acp_mode_mutation,
                                false,
                            );
                            return PeerRpcControlReply::err(
                                400,
                                "config_update_failed",
                                err.message,
                            );
                        }
                    };
                    // P1-R10-02: Non-Agy adapters falling back from `session/set_mode` to
                    // `session/set_config_option("mode", ...)` count toward multi-step config RPCs.
                    if mode_outcome.used_config_option_fallback {
                        total_config_rpc_count += 1;
                    }
                    acp_mode_guard = Some(AcpModeSwitchGuard {
                        spawned_new_client: ensure.spawned_new_client,
                        cold_resumed: ensure.cold_resumed,
                        deferred_commit: ensure.deferred_commit,
                    });
                }

                let mut pending_config_event: Option<CoreEvent> = None;
                let mut pending_agy_catalog_opts: Option<Vec<AgyConfigOption>> = None;
                let mut pending_agy_catalog_model: Option<String> = None;
                let mut deferred_config_family_reset: Option<DeferredAgyModelFamilyReset> = None;
                let mut drained_config_override_events: Vec<AgyEvent> = Vec::new();
                if will_update_config {
                    let spawned_temp_acp = acp_mode_guard
                        .as_ref()
                        .is_some_and(|g| g.spawned_new_client);
                    let cold_resumed_acp = acp_mode_guard
                        .as_ref()
                        .is_some_and(|g| g.cold_resumed);
                    let apply_options = ApplyThreadConfigOptions {
                        acp_fresh_session_for_target_family: spawned_temp_acp && !cold_resumed_acp,
                        forbid_immediate_family_reset: true,
                        defer_model_family_reset: acp_mode_guard.is_none(),
                        defer_db_write: true,
                        skip_live_acp_when_unrecyclable: false,
                        agy_overrides: AgyConfigOverrideOptions {
                            defer_catalog_emit: true,
                            require_confirmed_model_switch: explicit_target_model.is_some(),
                            allow_cold_resume_empty_catalog: if acp_mode_guard.is_some() {
                                cold_resumed_acp
                            } else {
                                true
                            },
                            teardown_on_live_rpc_failure: true,
                            is_fresh_spawned_client: spawned_temp_acp,
                        },
                    };
                    match self.apply_thread_config_update_with_options(
                        &meta.id,
                        target_model.clone(),
                        target_thinking,
                        apply_options,
                        &mut drained_config_override_events,
                        now,
                    ) {
                        Ok(mut outcome) => {
                            if let Some(guard) =
                                outcome.agy_override.config_update_suppress_guard.take()
                            {
                                _acp_config_update_suppress_guards.push(guard);
                            }
                            pending_config_event = outcome.event;
                            sent_live_acp_mutation |= outcome.agy_override.sent_live_mutation_rpc;
                            total_config_rpc_count += outcome.agy_override.live_config_rpc_count;
                            deferred_config_family_reset =
                                outcome.deferred_model_family_reset.take();
                            // P1-R5-02: Merge updated catalog into deferred ensure commit so we
                            // publish once with the latest post-switch options (never overwritten
                            // by the stale open-session catalog).
                            if let Some(ref mut guard) = acp_mode_guard
                                && let Some(ref mut commit) = guard.deferred_commit
                            {
                                if let Some(latest_opts) =
                                    outcome.agy_override.updated_config_options.take()
                                {
                                    commit.config_options = latest_opts;
                                }
                                if let Some(latest_model) =
                                    outcome.agy_override.updated_current_model.take()
                                {
                                    commit.current_model_id = Some(latest_model);
                                }
                            } else {
                                pending_agy_catalog_opts =
                                    outcome.agy_override.updated_config_options.take();
                                pending_agy_catalog_model =
                                    outcome.agy_override.updated_current_model.take();
                            }
                        }
                        Err(err) => {
                            let (spawned_new, cold_resumed) = acp_mode_guard
                                .take()
                                .map_or((false, false), |g| {
                                    (g.spawned_new_client, g.cold_resumed)
                                });
                            rollback_acp_on_failure(
                                self,
                                spawned_new,
                                cold_resumed,
                                sent_live_acp_mutation,
                                sent_live_acp_mode_mutation,
                                !drained_config_override_events.is_empty(),
                            );
                            if !spawned_new && self.agy_clients.contains_key(&meta.id) {
                                for ev in drained_config_override_events {
                                    self.handle_agy_event(meta.id.clone(), ev);
                                }
                            }
                            return PeerRpcControlReply::err(400, "config_update_failed", err);
                        }
                    }
                }

                // P1-R5-03 + P1-R6-04 + P1-R7-05: Verify newly spawned ACP client is still live on
                // the same session BEFORE starting the single atomic SQLite transaction so a stale
                // session never touches SQLite at all.
                let (bind_native_session_id, ensure_reset_model_family) =
                    if let Some(ref guard) = acp_mode_guard
                        && guard.spawned_new_client
                    {
                        let Some(commit) = guard.deferred_commit.as_ref() else {
                            let (spawned_new, cold_resumed) = acp_mode_guard
                                .take()
                                .map_or((false, false), |g| {
                                    (g.spawned_new_client, g.cold_resumed)
                                });
                            rollback_acp_on_failure(
                                self,
                                spawned_new,
                                cold_resumed,
                                sent_live_acp_mutation,
                                sent_live_acp_mode_mutation,
                                false,
                            );
                            return PeerRpcControlReply::err(
                                409,
                                "config_update_failed",
                                format!(
                                    "{} ACP 会话在提交前已关闭或变更，配置更新已回滚",
                                    meta.harness.label()
                                ),
                            );
                        };
                        if !self.deferred_agy_ensure_is_live(&meta.id, commit) {
                            let (spawned_new, cold_resumed) = acp_mode_guard
                                .take()
                                .map_or((false, false), |g| {
                                    (g.spawned_new_client, g.cold_resumed)
                                });
                            rollback_acp_on_failure(
                                self,
                                spawned_new,
                                cold_resumed,
                                sent_live_acp_mutation,
                                sent_live_acp_mode_mutation,
                                false,
                            );
                            return PeerRpcControlReply::err(
                                409,
                                "config_update_failed",
                                format!(
                                    "{} ACP 会话在提交前已关闭或变更，配置更新已回滚",
                                    meta.harness.label()
                                ),
                            );
                        }
                        (
                            Some(commit.session_id.as_str()),
                            commit.deferred_model_family_reset.is_some(),
                        )
                    } else {
                        (None, false)
                    };
                let reset_model_family =
                    ensure_reset_model_family || deferred_config_family_reset.is_some();

                // P1-R9 / P1-R10-02 / P1-R10-03 safety invariant: before committing a multi-step
                // config update (`>= 2` live `session/set_config_option` calls including any
                // non-Agy `session/set_mode` fallback) that will gracefully recycle the idle ACP
                // client, verify zero bidirectional interactions and zero confirmed background
                // activity arrived mid-flight so recycling can never orphan pending requests or
                // interrupt background tasks/subagents.
                let sent_multi_step_config_rpcs = total_config_rpc_count >= 2;
                if sent_multi_step_config_rpcs {
                    let has_pending_bidir = acp_mode_guard
                        .as_ref()
                        .and_then(|g| g.deferred_commit.as_ref())
                        .is_some_and(
                            DeferredAgyEnsureCommit::has_pending_bidirectional_interactions,
                        )
                        || drained_config_override_events.iter().any(|ev| {
                            matches!(
                                ev,
                                AgyEvent::PermissionRequested(_)
                                    | AgyEvent::ElicitationRequested(_)
                            )
                        })
                        || self
                            .agy_clients
                            .get(&meta.id)
                            .is_some_and(|c| c.pending_server_request_count() > 0)
                        || self
                            .pending_agy_interactions
                            .values()
                            .any(|p| p.local_thread_id == meta.id);
                    let has_active_background =
                        self.has_active_agy_background_activity(&meta.id, now);
                    if has_pending_bidir || has_active_background {
                        let (spawned_new, cold_resumed) = acp_mode_guard
                            .take()
                            .map_or((false, false), |g| (g.spawned_new_client, g.cold_resumed));
                        let has_queued_events = self.has_queued_agy_events(&meta.id)
                            || !drained_config_override_events.is_empty();
                        // P1-R11-02 / P1-R12-01 / P1-R13-03 / P1-R13-04: When active background
                        // work or unconsumed queued ACP events exist on an existing REUSED client
                        // (`!spawned_new`), NEVER tear down the client or clear its background
                        // trackers / wake observers — mark the dirty client in
                        // `agy_pending_recycle_threads` (carrying `isolate_mode_updates` when
                        // `session/set_mode` was dispatched), restore in-memory snapshots (SQLite
                        // is untouched), and return 409. Tear down only if this request spawned a
                        // fresh temp client (`spawned_new == true`) or when rejecting solely due
                        // to pending bidirectional interactions without active background activity
                        // or queued ACP events.
                        if !spawned_new && (has_active_background || has_queued_events) {
                            if sent_live_acp_mutation && self.agy_clients.contains_key(&meta.id) {
                                self.mark_agy_pending_recycle_with_committed_mode(
                                    &meta.id,
                                    sent_live_acp_mode_mutation,
                                    prev_committed_mode.clone(),
                                );
                            } else if sent_live_acp_mode_mutation {
                                self.record_agy_pending_mode_restore(
                                    &meta.id,
                                    &prev_committed_mode,
                                );
                            }
                            rollback_acp_on_failure(self, false, false, false, false, false);
                            if self.agy_clients.contains_key(&meta.id) {
                                for ev in drained_config_override_events {
                                    self.handle_agy_event(meta.id.clone(), ev);
                                }
                            }
                        } else {
                            rollback_acp_on_failure(
                                self,
                                spawned_new,
                                cold_resumed,
                                sent_live_acp_mutation,
                                sent_live_acp_mode_mutation,
                                !drained_config_override_events.is_empty(),
                            );
                        }
                        return PeerRpcControlReply::err(
                            409,
                            "config_update_failed",
                            if has_active_background && !has_pending_bidir {
                                format!(
                                    "{} 会话在多步配置更新期间检测到活跃后台任务或子代理，配置更新已回滚",
                                    meta.harness.label()
                                )
                            } else {
                                format!(
                                    "{} 会话在多步配置更新期间收到待处理用户交互，配置更新已回滚",
                                    meta.harness.label()
                                )
                            },
                        );
                    }
                }

                // P1-R6-04 + P1-R7-05: Commit `model_id`, `thinking_level`, `permission_mode`,
                // cross-family `native_epoch` advance, and `native_session_id` reset/binding in ONE
                // SQLite `IMMEDIATE` transaction — zero partial writes and zero compensating DB
                // rollbacks.
                if let Err(err) = self.db.commit_thread_config_atomically(
                    crate::store::AtomicThreadConfigCommit {
                        thread_id: &meta.id,
                        update_config: will_update_config,
                        model_id: target_model.as_deref(),
                        thinking_level: target_thinking,
                        permission_mode: requested_permission_mode.as_deref(),
                        bind_native_session_id,
                        reset_model_family,
                    },
                    now,
                ) {
                    let (spawned_new, cold_resumed) = acp_mode_guard
                        .take()
                        .map_or((false, false), |g| (g.spawned_new_client, g.cold_resumed));
                    rollback_acp_on_failure(
                        self,
                        spawned_new,
                        cold_resumed,
                        sent_live_acp_mutation,
                        sent_live_acp_mode_mutation,
                        !drained_config_override_events.is_empty(),
                    );
                    if !spawned_new && self.agy_clients.contains_key(&meta.id) {
                        for ev in drained_config_override_events {
                            self.handle_agy_event(meta.id.clone(), ev);
                        }
                    }
                    return PeerRpcControlReply::err(500, "store_error", err.to_string());
                }

                let mut effective_permission_mode = meta.permission_mode.clone();
                let mut pending_mode_event: Option<CoreEvent> = None;
                let mut emit_codex_next_turn_notice = false;
                let mut deferred_agy_events_to_replay: Vec<AgyEvent> = Vec::new();
                let mut committed_deferred_agy_ensure = false;
                if let Some(ref next_mode) = requested_permission_mode {
                    match meta.harness {
                        HarnessKind::Codex => {
                            let _ = self.db.append_journal_event(
                                Some(&meta.id),
                                "codex.permission.set",
                                &serde_json::json!({ "mode_id": next_mode }).to_string(),
                                now,
                            );
                            pending_mode_event = Some(CoreEvent::SessionModeUpdated {
                                thread_id: meta.id.clone(),
                                mode_id: next_mode.clone(),
                            });
                            emit_codex_next_turn_notice = self.active_turns.contains_key(&meta.id);
                            effective_permission_mode = Some(next_mode.clone());
                        }
                        h if h.is_acp() => {
                            if let Some(mut guard) = acp_mode_guard.take()
                                && guard.spawned_new_client
                                && let Some(deferred_commit) = guard.deferred_commit.take()
                            {
                                committed_deferred_agy_ensure = true;
                                deferred_agy_events_to_replay = self
                                    .finalize_committed_deferred_agy_ensure(
                                        &meta.id,
                                        deferred_commit,
                                        will_update_config,
                                        now,
                                    );
                            }
                            self.agy_pending_mode_restore.remove(&meta.id);
                            if self.agy_clients.contains_key(&meta.id) {
                                self.touch_agy_activity(&meta.id);
                                self.agy_current_modes
                                    .insert(meta.id.clone(), next_mode.clone());
                                if let Some(opts) = self.agy_config_options.get_mut(&meta.id)
                                    && let Some(mode_opt) = opts.iter_mut().find(|opt| {
                                        opt.category.as_deref() == Some("mode") || opt.id == "mode"
                                    })
                                {
                                    mode_opt.current_value = next_mode.clone();
                                }
                            }
                            let _ = self.db.append_journal_event(
                                Some(&meta.id),
                                "agy.mode.set",
                                &serde_json::json!({ "mode_id": next_mode }).to_string(),
                                now,
                            );
                            pending_mode_event = Some(CoreEvent::SessionModeUpdated {
                                thread_id: meta.id.clone(),
                                mode_id: next_mode.clone(),
                            });
                            effective_permission_mode = Some(next_mode.clone());
                        }
                        other => {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                format!("{} 不支持权限或执行模式切换", other.label()),
                            );
                        }
                    }
                }

                // P1-R7-05: Only after the single SQLite `IMMEDIATE` transaction succeeds, close
                // the old-family client, write `agy.session.model_family_reset` journal, and emit
                // `NativeSessionUpdated(None)` for omitted-`permission_mode` cross-family updates.
                if let Some(reset) = deferred_config_family_reset.take() {
                    self.finalize_committed_deferred_agy_model_family_reset(&meta.id, reset, now);
                }

                // P1-R5-02: Emit deferred catalog once for reused-client / non-mode ACP updates
                // ONLY after all SQLite persistence has succeeded.
                if !committed_deferred_agy_ensure
                    && let Some(latest_opts) = pending_agy_catalog_opts.take()
                {
                    let avail = self
                        .agy_available_models
                        .get(&meta.id)
                        .cloned()
                        .unwrap_or_default();
                    let _ = self.emit_acp_catalog(
                        meta.harness,
                        &latest_opts,
                        &avail,
                        pending_agy_catalog_model.as_deref(),
                    );
                }
                if let Some(ev) = pending_config_event {
                    self.emit(ev);
                }
                if let Some(ev) = pending_mode_event {
                    self.emit(ev);
                }
                // P1-R18-02: Append independent events drained right before the first real
                // `session/set_config_option` RPC after any cold-resume `deferred_events` so
                // every non-`ConfigUpdate` event (titles, interactions, and independent
                // `ModeUpdate` when no live `session/set_mode` RPC ran) replays in exact FIFO
                // order after commit.
                for ev in drained_config_override_events {
                    if sent_live_acp_mode_mutation
                        && matches!(
                            ev,
                            AgyEvent::SessionUpdate {
                                update: AgySessionUpdate::ModeUpdate { .. },
                                ..
                            }
                        )
                    {
                        continue;
                    }
                    deferred_agy_events_to_replay.push(ev);
                }
                let replayed_deferred_agy_events = !deferred_agy_events_to_replay.is_empty();
                if replayed_deferred_agy_events {
                    for ev in deferred_agy_events_to_replay {
                        self.handle_agy_event(meta.id.clone(), ev);
                    }
                }
                if !self.agy_clients.contains_key(&meta.id)
                    && will_update_config
                    && deferred_config_family_reset.is_none()
                {
                    self.sync_cached_agy_config_options_after_offline_commit(
                        &meta.id,
                        target_model.as_deref(),
                        target_thinking,
                    );
                }
                // P1-R8-02 / P1-R9 / P1-R10-02 / P1-R10-03 / P1-R10-04 / P1-R18-01: After a
                // committed multi-step ACP config update (`>= 2` live `session/set_config_option`
                // calls), non-blockingly drain & dispatch queued independent events (preserving
                // `current_mode_update` whenever no live `session/set_mode` RPC ran — including
                // RPC-free launch-arg skip mode), then gracefully recycle the idle ACP subprocess
                // while preserving SQLite persistence (`native_session_id`, config, mode) and the
                // committed in-memory config/catalog snapshots. Closing its stdout reader & event
                // channel physically prevents any late step-1 intermediate notification from
                // arriving post-commit, while single-step updates keep hot clients alive.
                let mut recycled_idle_client = false;
                if sent_multi_step_config_rpcs {
                    recycled_idle_client = self.recycle_idle_agy_client_preserving_committed_config(
                        &meta.id,
                        sent_live_acp_mode_mutation,
                        now,
                    );
                    if !recycled_idle_client && self.agy_clients.contains_key(&meta.id) {
                        // P1-R13-02 (Path B) / P1-R13-04 / P1-R16-03 / P1-R17-03 / P1-R18-01:
                        // Always mark pending recycle if post-commit recycle returned `false` on a
                        // still-live client, storing the newly committed concrete mode snapshot
                        // only when a live mode RPC was actually dispatched.
                        let committed_mode_after = Self::resolve_committed_acp_mode(
                            meta.harness,
                            effective_permission_mode.as_deref(),
                        );
                        self.mark_agy_pending_recycle_with_committed_mode(
                            &meta.id,
                            sent_live_acp_mode_mutation,
                            committed_mode_after,
                        );
                    }
                }
                if (sent_multi_step_config_rpcs || replayed_deferred_agy_events)
                    && !sent_live_acp_mode_mutation
                    && let Ok(Some(refreshed)) = self.db.get_thread_metadata(&meta.id, now)
                {
                    effective_permission_mode = refreshed.permission_mode;
                }
                if committed_deferred_agy_ensure || recycled_idle_client {
                    self.sample_and_emit_memory();
                }
                if emit_codex_next_turn_notice {
                    self.persist_and_emit_notice(
                        &meta.id,
                        "codex-permission-next-turn",
                        "Codex 权限模式已更新，将于下一条消息生效。".to_string(),
                        now,
                    );
                }

                let (response_model, response_thinking) =
                    if committed_deferred_agy_ensure
                        && !will_update_config
                        && target_model.is_none()
                        && target_thinking.is_none()
                        && let Ok(Some(refreshed)) = self.db.get_thread_metadata(&meta.id, now)
                    {
                        (refreshed.model_id, refreshed.thinking_level)
                    } else {
                        (target_model, target_thinking)
                    };

                PeerRpcControlReply::ok(
                    serde_json::to_value(RemoteUpdateThreadConfigResponse {
                        host_id: local_host_id,
                        thread_id: meta.id,
                        model_id: response_model,
                        thinking_level: response_thinking,
                        permission_mode: effective_permission_mode,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_LIST_THREADS => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ListThreads],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: ListRemoteThreadsParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref sw_id) = req.shared_workspace_id
                    && let Err(reply) = self.authorize_peer_workspace(&grant, sw_id)
                {
                    return *reply;
                }
                let limit = req.limit.unwrap_or(20).clamp(1, 100);
                if req.top_level_only == Some(true) {
                    return match self.db.list_granted_top_level_threads(
                        &local_host_id,
                        &grant,
                        req.shared_workspace_id.as_deref(),
                        req.search.as_deref(),
                        req.cursor.as_deref(),
                        limit,
                        now,
                    ) {
                        Ok(resp) => PeerRpcControlReply::ok(
                            serde_json::to_value(resp).unwrap_or_else(|_| serde_json::json!({})),
                        ),
                        Err(StoreError::InvalidInput(msg)) if msg.starts_with("invalid_cursor:") => {
                            PeerRpcControlReply::err(400, "invalid_cursor", msg)
                        }
                        Err(StoreError::InvalidInput(msg))
                            if msg.starts_with("response_too_large:") =>
                        {
                            PeerRpcControlReply::err(413, "response_too_large", msg)
                        }
                        Err(err) => {
                            PeerRpcControlReply::err(400, "invalid_payload", err.to_string())
                        }
                    };
                }
                let hydrate_ancestors = req
                    .search
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty);
                match self.db.list_granted_shared_workspace_threads(
                    &grant,
                    req.shared_workspace_id.as_deref(),
                    req.search.as_deref(),
                    req.cursor.as_deref(),
                    limit,
                    now,
                ) {
                    Ok(page) => {
                        const MAX_HYDRATED_ANCESTORS: usize = 64;
                        const RESPONSE_ENVELOPE_OVERHEAD_BYTES: usize = 512;
                        let mut pending_interactions = Vec::new();
                        let mut threads = Vec::with_capacity(page.threads.len());
                        let mut seen_ids = BTreeSet::new();
                        let mut pending_parent_ids = VecDeque::new();
                        let mut approx_bytes = RESPONSE_ENVELOPE_OVERHEAD_BYTES;
                        let mut has_more = page.has_more;
                        let mut truncated_by_budget = false;
                        let mut last_primary_cursor: Option<String> = None;

                        let active_watch_counts =
                            crate::watch::list_active_watch_counts_by_notify_thread(&self.db)
                                .unwrap_or_default();

                        for (sw_id, summary) in page.threads {
                            let thread_dto = match self
                                .db
                                .build_safe_remote_thread_summary_with_watch_counts(
                                    &local_host_id,
                                    &grant,
                                    &sw_id,
                                    &summary,
                                    &active_watch_counts,
                                ) {
                                Ok(dto) => dto,
                                Err(err) => {
                                    return PeerRpcControlReply::err(
                                        500,
                                        "store_error",
                                        err.to_string(),
                                    );
                                }
                            };
                            let mut thread_pending =
                                Vec::with_capacity(summary.pending_interactions.len());
                            for pending in &summary.pending_interactions {
                                thread_pending.push(RemotePendingInteraction {
                                    host_id: local_host_id.clone(),
                                    shared_workspace_id: sw_id.clone(),
                                    thread_id: summary.id.clone(),
                                    thread_title: summary.title.clone(),
                                    harness: summary.harness,
                                    interaction_id: pending.id.clone(),
                                    kind: pending.kind,
                                    summary: pending.summary.clone(),
                                    updated_at_ms: summary.updated_at_ms,
                                });
                            }

                            let summary_bytes = serde_json::to_vec(&thread_dto)
                                .map(|b| b.len())
                                .unwrap_or(512)
                                .saturating_add(4);
                            let mut pending_bytes = 0usize;
                            let mut exceeds_single = false;
                            for item in &thread_pending {
                                let item_bytes = serde_json::to_vec(item)
                                    .map(|b| b.len())
                                    .unwrap_or(512)
                                    .saturating_add(2);
                                if RESPONSE_ENVELOPE_OVERHEAD_BYTES
                                    .saturating_add(summary_bytes)
                                    .saturating_add(item_bytes)
                                    > crate::peer::MAX_REMOTE_THREAD_INDEX_RESPONSE_BYTES
                                {
                                    exceeds_single = true;
                                    break;
                                }
                                pending_bytes = pending_bytes.saturating_add(item_bytes);
                            }

                            let entry_bytes = summary_bytes.saturating_add(pending_bytes);
                            if exceeds_single
                                || approx_bytes.saturating_add(entry_bytes)
                                    > crate::peer::MAX_REMOTE_THREAD_INDEX_RESPONSE_BYTES
                            {
                                if threads.is_empty() {
                                    return PeerRpcControlReply::err(
                                        413,
                                        "response_too_large",
                                        "response_too_large: single thread pending interactions exceed frame size budget",
                                    );
                                }
                                truncated_by_budget = true;
                                has_more = true;
                                break;
                            }

                            seen_ids.insert(summary.id.clone());
                            if hydrate_ancestors
                                && let Some(pid) = thread_dto
                                    .parent_thread_id
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                            {
                                pending_parent_ids.push_back(pid.to_string());
                            }
                            last_primary_cursor =
                                Some(format!("{}:{}", summary.updated_at_ms, summary.id));
                            pending_interactions.extend(thread_pending);
                            threads.push(thread_dto);
                            approx_bytes = approx_bytes.saturating_add(entry_bytes);
                        }

                        let mut hydrated_ancestors = 0usize;
                        while hydrated_ancestors < MAX_HYDRATED_ANCESTORS
                            && let Some(pid) = pending_parent_ids.pop_front()
                        {
                            if !seen_ids.insert(pid.clone()) {
                                continue;
                            }
                            let Ok((meta, auth_ws)) = self.authorize_peer_thread(
                                &grant,
                                &pid,
                                req.shared_workspace_id.as_deref(),
                                now,
                            ) else {
                                continue;
                            };
                            let anc_dto = match self
                                .db
                                .build_safe_remote_thread_summary_with_watch_counts(
                                    &local_host_id,
                                    &grant,
                                    &auth_ws.shared_workspace_id,
                                    &meta,
                                    &active_watch_counts,
                                ) {
                                Ok(dto) => dto,
                                Err(_) => continue,
                            };
                            let mut anc_pending =
                                Vec::with_capacity(meta.pending_interactions.len());
                            for pending in &meta.pending_interactions {
                                anc_pending.push(RemotePendingInteraction {
                                    host_id: local_host_id.clone(),
                                    shared_workspace_id: auth_ws.shared_workspace_id.clone(),
                                    thread_id: meta.id.clone(),
                                    thread_title: meta.title.clone(),
                                    harness: meta.harness,
                                    interaction_id: pending.id.clone(),
                                    kind: pending.kind,
                                    summary: pending.summary.clone(),
                                    updated_at_ms: meta.updated_at_ms,
                                });
                            }
                            let anc_bytes = serde_json::to_vec(&anc_dto)
                                .map(|b| b.len())
                                .unwrap_or(512)
                                .saturating_add(4)
                                .saturating_add(
                                    anc_pending
                                        .iter()
                                        .map(|item| {
                                            serde_json::to_vec(item)
                                                .map(|b| b.len())
                                                .unwrap_or(512)
                                                .saturating_add(2)
                                        })
                                        .fold(0usize, usize::saturating_add),
                                );
                            if approx_bytes.saturating_add(anc_bytes)
                                > crate::peer::MAX_REMOTE_THREAD_INDEX_RESPONSE_BYTES
                            {
                                continue;
                            }
                            if let Some(grandparent_id) = anc_dto
                                .parent_thread_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                pending_parent_ids.push_back(grandparent_id.to_string());
                            }
                            pending_interactions.extend(anc_pending);
                            threads.push(anc_dto);
                            approx_bytes = approx_bytes.saturating_add(anc_bytes);
                            hydrated_ancestors += 1;
                        }

                        let next_cursor = if truncated_by_budget {
                            last_primary_cursor
                        } else {
                            page.next_cursor
                        };
                        let resp = ListRemoteThreadsResponse {
                            host_id: local_host_id,
                            threads,
                            next_cursor,
                            has_more,
                            pending_interactions,
                            thread_rollups: BTreeMap::new(),
                        };
                        let encoded_len = serde_json::to_vec(&resp).map(|b| b.len()).unwrap_or(0);
                        if encoded_len > crate::peer::MAX_REMOTE_THREAD_INDEX_RESPONSE_BYTES {
                            return PeerRpcControlReply::err(
                                413,
                                "response_too_large",
                                "response_too_large: threads response exceeds frame size budget",
                            );
                        }
                        PeerRpcControlReply::ok(
                            serde_json::to_value(resp).unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(400, "invalid_payload", err.to_string()),
                }
            }
            METHOD_LIST_THREAD_INDEX => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ListThreads],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: ListThreadIndexParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref sw_id) = req.shared_workspace_id
                    && let Err(reply) = self.authorize_peer_workspace(&grant, sw_id)
                {
                    return *reply;
                }
                if let Some(ref parent_tid) = req.parent_thread_id
                    && let Err(reply) = self.authorize_peer_thread(
                        &grant,
                        parent_tid,
                        req.shared_workspace_id.as_deref(),
                        now,
                    )
                {
                    return *reply;
                }
                match self
                    .db
                    .list_granted_thread_index(&local_host_id, &grant, &req, now)
                {
                    Ok(resp) => PeerRpcControlReply::ok(
                        serde_json::to_value(resp).unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(StoreError::InvalidInput(msg)) if msg.starts_with("invalid_cursor:") => {
                        PeerRpcControlReply::err(400, "invalid_cursor", msg)
                    }
                    Err(StoreError::InvalidInput(msg))
                        if msg.starts_with("response_too_large:") =>
                    {
                        PeerRpcControlReply::err(413, "response_too_large", msg)
                    }
                    Err(StoreError::InvalidInput(msg)) => {
                        PeerRpcControlReply::err(400, "invalid_payload", msg)
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_GET_THREAD_PATH => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ListThreads],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: GetThreadPathParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref sw_id) = req.shared_workspace_id
                    && let Err(reply) = self.authorize_peer_workspace(&grant, sw_id)
                {
                    return *reply;
                }
                let (mut cur_meta, mut cur_ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };

                const MAX_THREAD_PATH_DEPTH: usize = 64;
                let mut visited = BTreeSet::new();
                let mut reversed_nodes = Vec::new();
                let complete;
                loop {
                    visited.insert(cur_meta.id.clone());
                    reversed_nodes.push(RemoteThreadPathNode {
                        thread_id: cur_meta.id.clone(),
                        shared_workspace_id: cur_ws.shared_workspace_id.clone(),
                        title: cur_meta.title.clone(),
                    });
                    let Some(parent_id) = cur_meta
                        .parent_thread_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                    else {
                        match self.db.is_thread_delegated_child(&cur_meta.id) {
                            Ok(is_broken_delegated) => {
                                complete = !is_broken_delegated;
                            }
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "store_error",
                                    err.to_string(),
                                );
                            }
                        }
                        break;
                    };
                    if reversed_nodes.len() >= MAX_THREAD_PATH_DEPTH
                        || visited.contains(&parent_id)
                    {
                        complete = false;
                        break;
                    }
                    match self.authorize_peer_thread(
                        &grant,
                        &parent_id,
                        req.shared_workspace_id.as_deref(),
                        now,
                    ) {
                        Ok((parent_meta, parent_ws)) => {
                            cur_meta = parent_meta;
                            cur_ws = parent_ws;
                        }
                        Err(_) => {
                            complete = false;
                            break;
                        }
                    }
                }
                reversed_nodes.reverse();
                PeerRpcControlReply::ok(
                    serde_json::to_value(GetThreadPathResponse {
                        host_id: local_host_id,
                        nodes: reversed_nodes,
                        complete,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_AUTHORIZE_THREAD_INDEX => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ListThreads],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                match self.db.compute_granted_thread_index_snapshot(&grant) {
                    Ok((visible_thread_ids, visible_digest)) => PeerRpcControlReply::ok(
                        serde_json::to_value(AuthorizedThreadIndexSnapshot {
                            host_id: local_host_id,
                            grant_id: grant.grant_id.clone(),
                            grant_version: grant.version,
                            grant_expires_at_ms: grant.expires_at_ms,
                            visible_thread_ids,
                            visible_digest,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_CHECK_THREAD_INDEX_VISIBILITY => {
                let req: ThreadIndexVisibilityCheckParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ListThreads],
                    now,
                ) {
                    Ok(g) => g,
                    Err(_) => {
                        return PeerRpcControlReply::ok(
                            serde_json::to_value(ThreadIndexVisibilityCheckResponse {
                                authorized: false,
                                grant_id: None,
                                grant_version: None,
                                grant_expires_at_ms: None,
                                visible_thread_ids: Vec::new(),
                                visible_digest: None,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        );
                    }
                };
                let check_res: Result<(Vec<String>, Option<String>), crate::store::StoreError> =
                    if req.full_refresh {
                        self.db
                            .compute_granted_thread_index_snapshot(&grant)
                            .map(|(ids, digest)| (ids, Some(digest)))
                    } else {
                        self.db
                            .filter_granted_visible_thread_ids(&grant, &req.candidate_thread_ids)
                            .and_then(|ids| {
                                if req.include_digest || !ids.is_empty() {
                                    let (_, digest) =
                                        self.db.compute_granted_thread_index_snapshot(&grant)?;
                                    Ok((ids, Some(digest)))
                                } else {
                                    Ok((ids, None))
                                }
                            })
                    };
                match check_res {
                    Ok((visible_thread_ids, visible_digest)) => PeerRpcControlReply::ok(
                        serde_json::to_value(ThreadIndexVisibilityCheckResponse {
                            authorized: true,
                            grant_id: Some(grant.grant_id.clone()),
                            grant_version: Some(grant.version),
                            grant_expires_at_ms: grant.expires_at_ms,
                            visible_thread_ids,
                            visible_digest,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_READ_THREAD => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: ReadRemoteThreadParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let view = req.view.trim().to_ascii_lowercase();
                let canonical_uri = format!("thread://{local_host_id}/{}", meta.id);
                if view != "result" && view != "messages" {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        format!("unsupported thread_read view '{}'", req.view),
                    );
                }
                if let (Some(a), Some(c)) = (req.at_seq, req.cursor_seq)
                    && a != c
                {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        format!("conflicting at_seq ({a}) and cursor_seq ({c})"),
                    );
                }
                let pinned_seq = req.at_seq.or(req.cursor_seq);
                let expected_sha256 = match req.expected_sha256.as_deref() {
                    None => None,
                    Some(raw) => match normalize_sha256_hex(raw) {
                        Ok(norm) => Some(norm),
                        Err(_) => {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                format!(
                                    "invalid expected_sha256 '{}' (expected 64-character hex SHA-256 digest)",
                                    raw.trim()
                                ),
                            );
                        }
                    },
                };

                if let Some(target_seq) = pinned_seq {
                    if req.before_seq.is_some() || req.after_seq.is_some() {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            "at_seq/cursor_seq cannot be combined with before_seq or after_seq",
                        );
                    }
                    let (default_budget, hard_cap) = if view == "messages" {
                        (
                            DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES,
                            MAX_THREAD_READ_MESSAGES_MAX_BYTES,
                        )
                    } else {
                        (
                            DEFAULT_THREAD_READ_RESULT_MAX_BYTES,
                            MAX_THREAD_READ_RESULT_MAX_BYTES,
                        )
                    };
                    let max_bytes = req.max_bytes.unwrap_or(default_budget).clamp(1, hard_cap);
                    let pinned_view =
                        match self.db.read_thread_item_at_seq(&meta.id, target_seq, max_bytes) {
                            Ok(v) => v,
                            Err(StoreError::InvalidInput(msg)) => {
                                return PeerRpcControlReply::err(409, "item_not_readable", msg);
                            }
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "store_error",
                                    err.to_string(),
                                );
                            }
                        };
                    let Some(item) = pinned_view.item else {
                        return PeerRpcControlReply::err(
                            404,
                            "not_found",
                            format!("item_seq {target_seq} not found in thread '{}'", meta.id),
                        );
                    };
                    if let Some(ref expected) = expected_sha256
                        && expected != &item.content_sha256
                    {
                        return PeerRpcControlReply::err(
                            409,
                            "content_drift_detected",
                            format!(
                                "content drift detected at item_seq {}: expected sha256 {}, actual {}",
                                item.item_seq, expected, item.content_sha256
                            ),
                        );
                    }
                    let checksum_verified = expected_sha256.is_some();
                    if view == "messages" {
                        let item_seq = item.item_seq;
                        let content_sha256 = item.content_sha256.clone();
                        let total_bytes = item.byte_len;
                        let truncated = item.truncated;
                        return PeerRpcControlReply::ok(serde_json::json!({
                            "ok": true,
                            "view": "messages",
                            "host_id": local_host_id,
                            "thread_id": meta.id,
                            "uri": canonical_uri,
                            "title": meta.title,
                            "harness": meta.harness.code(),
                            "pinned_seq": target_seq,
                            "item_seq": item_seq,
                            "content_sha256": content_sha256,
                            "checksum_verified": checksum_verified,
                            "drifted": false,
                            "earliest_seq": Some(item_seq),
                            "latest_seq": pinned_view.latest_seq,
                            "next_before_seq": serde_json::Value::Null,
                            "next_after_seq": Some(item_seq),
                            "has_more": false,
                            "total_bytes": total_bytes,
                            "max_bytes": pinned_view.max_bytes,
                            "truncated": truncated,
                            "messages": [item],
                        }));
                    }
                    return PeerRpcControlReply::ok(serde_json::json!({
                        "ok": true,
                        "view": "result",
                        "host_id": local_host_id,
                        "thread_id": meta.id,
                        "uri": canonical_uri,
                        "title": meta.title,
                        "harness": meta.harness.code(),
                        "pinned_seq": target_seq,
                        "item_seq": item.item_seq,
                        "content_sha256": item.content_sha256,
                        "checksum_verified": checksum_verified,
                        "drifted": false,
                        "latest_seq": pinned_view.latest_seq,
                        "max_bytes": pinned_view.max_bytes,
                        "result": item,
                    }));
                }

                if view == "result" {
                    let max_bytes = req
                        .max_bytes
                        .unwrap_or(DEFAULT_THREAD_READ_RESULT_MAX_BYTES)
                        .clamp(1, MAX_THREAD_READ_RESULT_MAX_BYTES);
                    match self.db.read_thread_result(&meta.id, max_bytes) {
                        Ok(rv) => {
                            if let Some(ref expected) = expected_sha256 {
                                match rv.result.as_ref() {
                                    None => {
                                        return PeerRpcControlReply::err(
                                            409,
                                            "content_drift_detected",
                                            format!(
                                                "no finalized assistant result in thread '{}' to match expected sha256 {expected}",
                                                meta.id
                                            ),
                                        );
                                    }
                                    Some(res) if &res.content_sha256 != expected => {
                                        return PeerRpcControlReply::err(
                                            409,
                                            "content_drift_detected",
                                            format!(
                                                "content drift detected at item_seq {}: expected sha256 {}, actual {}",
                                                res.item_seq, expected, res.content_sha256
                                            ),
                                        );
                                    }
                                    Some(_) => {}
                                }
                            }
                            let item_seq = rv.result.as_ref().map(|r| r.item_seq);
                            let content_sha256 =
                                rv.result.as_ref().map(|r| r.content_sha256.clone());
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "view": "result",
                                "host_id": local_host_id,
                                "thread_id": meta.id,
                                "uri": canonical_uri,
                                "title": meta.title,
                                "harness": meta.harness.code(),
                                "item_seq": item_seq,
                                "content_sha256": content_sha256,
                                "checksum_verified": expected_sha256.is_some(),
                                "drifted": false,
                                "latest_seq": rv.latest_seq,
                                "max_bytes": rv.max_bytes,
                                "result": rv.result,
                            }))
                        }
                        Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                    }
                } else {
                    if expected_sha256.is_some() {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            "expected_sha256 in 'messages' view requires at_seq or cursor_seq",
                        );
                    }
                    if req.before_seq.is_some() && req.after_seq.is_some() {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            "before_seq and after_seq cannot be specified together",
                        );
                    }
                    let limit = req.limit.unwrap_or(20).clamp(1, 100);
                    let max_bytes = req
                        .max_bytes
                        .unwrap_or(DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES)
                        .clamp(1, MAX_THREAD_READ_MESSAGES_MAX_BYTES);
                    match self.db.read_thread_messages(
                        &meta.id,
                        req.before_seq,
                        req.after_seq,
                        limit,
                        max_bytes,
                    ) {
                        Ok(page) => PeerRpcControlReply::ok(serde_json::json!({
                            "ok": true,
                            "view": "messages",
                            "host_id": local_host_id,
                            "thread_id": meta.id,
                            "uri": canonical_uri,
                            "title": meta.title,
                            "harness": meta.harness.code(),
                            "earliest_seq": page.earliest_seq,
                            "latest_seq": page.latest_seq,
                            "next_before_seq": page.next_before_seq,
                            "next_after_seq": page.next_after_seq,
                            "has_more": page.has_more,
                            "total_bytes": page.total_bytes,
                            "max_bytes": page.max_bytes,
                            "truncated": page.truncated,
                            "messages": page.messages,
                        })),
                        Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                    }
                }
            }
            METHOD_DELEGATE_START => {
                let req: RemoteDelegateStartParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let mut required_caps = vec![
                    PeerCapabilityKind::Delegate,
                    PeerCapabilityKind::CreateThread,
                    PeerCapabilityKind::Send,
                ];
                if req.watch {
                    required_caps.push(PeerCapabilityKind::Watch);
                }
                let grant = match self.authorize_peer_request(ctx, &required_caps, now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let request_id = match validate_opaque_remote_id("request_id", &req.request_id) {
                    Ok(v) => v,
                    Err(rej) => {
                        return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                    }
                };
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                let shared_ws_id = workspace.shared_workspace_id.clone();
                let parent_tid = match req.parent_thread_id {
                    Some(ref p) => match validate_opaque_remote_id("parent_thread_id", p) {
                        Ok(v) => Some(v),
                        Err(rej) => {
                            return PeerRpcControlReply::err(
                                rej.status_code,
                                rej.code,
                                rej.reason,
                            );
                        }
                    },
                    None => None,
                };
                if req.prompt.trim().is_empty() {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "delegate_start prompt must not be empty",
                    );
                }
                let worktree_spec = match validate_worktree_spec_parts(
                    req.worktree_branch.as_deref(),
                    req.worktree_base_ref.as_deref(),
                ) {
                    Ok(spec) => spec,
                    Err(err) => {
                        return PeerRpcControlReply::err(
                            err.status_code(),
                            err.error_code(),
                            err.to_string(),
                        );
                    }
                };
                let requested_model = req
                    .model_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let effective_model_id: String = if let Some(m) = requested_model {
                    if !grant.allows_harness_and_model(req.harness, Some(m)) {
                        return PeerRpcControlReply::err(
                            403,
                            "permission_denied",
                            format!(
                                "harness '{}' with model '{}' is not permitted by peer grant",
                                req.harness.code(),
                                m
                            ),
                        );
                    }
                    m.to_string()
                } else if let Some(default_model) = grant.default_model_for_harness(req.harness) {
                    default_model.to_string()
                } else {
                    return PeerRpcControlReply::err(
                        403,
                        "permission_denied",
                        format!(
                            "harness '{}' is not permitted by peer grant",
                            req.harness.code()
                        ),
                    );
                };
                if worktree_spec.is_some()
                    && let Err(err) = ensure_worktree_allowed(&self.db, &workspace.project_id)
                {
                    return PeerRpcControlReply::err(
                        err.status_code(),
                        err.error_code(),
                        err.to_string(),
                    );
                }

                let worktree_branch = worktree_spec.as_ref().map(|s| s.branch.clone());
                let worktree_base_ref = worktree_spec.as_ref().and_then(|s| s.base_ref.clone());
                let computed_hash = canonical_remote_delegate_payload_hash_with_worktree(
                    &shared_ws_id,
                    req.harness,
                    &req.prompt,
                    req.model_id.as_deref(),
                    req.thinking_level,
                    worktree_branch.as_deref(),
                    worktree_base_ref.as_deref(),
                );
                let payload_hash = req
                    .payload_hash
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or(computed_hash);

                let reg_req = RegisterDelegationRequest {
                    caller_principal: caller_principal.clone(),
                    request_id,
                    payload_hash,
                    parent_thread_id: None,
                    target_host_id: None,
                    workspace_id: workspace.project_id.clone(),
                    harness: req.harness,
                    worktree_branch: worktree_branch.clone(),
                    worktree_base_ref: worktree_base_ref.clone(),
                };
                let outcome = match register_delegation(&mut self.db, &reg_req, now) {
                    Ok(o) => o,
                    Err(err) => {
                        let code = if err.status_code() == 409 {
                            "idempotency_conflict"
                        } else {
                            "delegation_error"
                        };
                        return PeerRpcControlReply::err(err.status_code(), code, err.to_string());
                    }
                };

                match outcome {
                    RegisterDelegationOutcome::Deduplicated(existing) => {
                        let child_tid = existing.child_thread_id.clone();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteDelegateStartResponse {
                                host_id: local_host_id,
                                deduplicated: true,
                                delegation: existing,
                                child_thread_id: child_tid,
                                watch_id: None,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    RegisterDelegationOutcome::Created(created) => {
                        let provisioned_worktree = if let Some(ref spec) = worktree_spec {
                            match provision_managed_worktree(
                                std::path::Path::new(&workspace.local_path),
                                spec,
                            ) {
                                Ok(wt) => Some(wt),
                                Err(err) => {
                                    let _ = mark_terminal(
                                        &mut self.db,
                                        &created.id,
                                        DelegationPhase::Failed,
                                        None,
                                        Some(&err.to_string()),
                                        now,
                                    );
                                    return PeerRpcControlReply::err(
                                        err.status_code(),
                                        err.error_code(),
                                        err.to_string(),
                                    );
                                }
                            }
                        } else {
                            None
                        };

                        let effective_prompt =
                            format_prompt_with_thread_references(&req.prompt, &req.references);
                        let origin = SubmitOrigin::Delegation {
                            request_id: created.id.clone(),
                            // Remote parent thread lives on the caller host, not in local SQLite `threads`.
                            parent_thread_id: String::new(),
                        };
                        let (mut child_thread, user_item, created_new_thread) = match self
                            .db
                            .submit_prompt_with_references(
                                &workspace.project_id,
                                None,
                                &req.prompt,
                                req.harness,
                                Some(effective_model_id.as_str()),
                                req.thinking_level,
                                &origin,
                                &req.references,
                                now,
                            ) {
                            Ok(triple) => triple,
                            Err(err) => {
                                let _ = mark_terminal(
                                    &mut self.db,
                                    &created.id,
                                    DelegationPhase::Failed,
                                    None,
                                    Some(&err.to_string()),
                                    now,
                                );
                                return PeerRpcControlReply::err(
                                    500,
                                    "dispatch_failed",
                                    err.to_string(),
                                );
                            }
                        };

                        if let Some(ref wt) = provisioned_worktree {
                            let _ = self.db.set_thread_worktree(
                                &child_thread.id,
                                &wt.path,
                                &wt.branch,
                                wt.base_ref.as_deref(),
                                now,
                            );
                            let _ = set_delegation_worktree_path(
                                &mut self.db,
                                &created.id,
                                &wt.path,
                                now,
                            );
                        }

                        if let Ok(dispatched) = mark_dispatching(
                            &mut self.db,
                            &created.id,
                            Some(&child_thread.id),
                            now,
                        ) {
                            child_thread.delegation_request_id = Some(dispatched.id.clone());
                            child_thread.delegation_phase = Some(dispatched.phase);
                            self.active_delegations_by_child
                                .insert(child_thread.id.clone(), created.id.clone());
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

                        let watch_id = if req.watch {
                            let wid = self.next_notice_id("rwatch");
                            let sub = RemoteWatchSubscriber {
                                caller_host_id: caller_host_id.to_string(),
                                target_thread_id: child_thread.id.clone(),
                                notify_thread_id: parent_tid.unwrap_or_default(),
                                delegation_request_id: Some(created.id.clone()),
                            };
                            self.remote_watch_subscribers
                                .entry(child_thread.id.clone())
                                .or_default()
                                .push(sub);
                            Some(wid)
                        } else {
                            None
                        };

                        self.enqueue_and_dispatch_prompt(
                            child_thread.clone(),
                            effective_prompt,
                            Some(effective_model_id),
                            req.thinking_level,
                            now,
                        );

                        let latest_rec = get_delegation(&self.db, &created.id)
                            .ok()
                            .flatten()
                            .unwrap_or(created);
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteDelegateStartResponse {
                                host_id: local_host_id,
                                deduplicated: false,
                                delegation: latest_rec,
                                child_thread_id: Some(child_thread.id),
                                watch_id,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                }
            }
            METHOD_DELEGATE_RECONCILE => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Delegate],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteDelegateReconcileParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let request_id = match validate_opaque_remote_id("request_id", &req.request_id) {
                    Ok(v) => v,
                    Err(rej) => {
                        return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                    }
                };
                match get_delegation_by_key(&self.db, &caller_principal, &request_id) {
                    Ok(Some(existing)) if self.delegation_visible_to_grant(&grant, &existing) => {
                        if existing.payload_hash != req.payload_hash.trim() {
                            return PeerRpcControlReply::err(
                                409,
                                "idempotency_conflict",
                                format!(
                                    "409 Conflict: ({caller_principal}, {request_id}) exists with a different payload_hash"
                                ),
                            );
                        }
                        let child_tid = existing.child_thread_id.clone();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteDelegateReconcileResponse {
                                host_id: local_host_id,
                                found: true,
                                delegation: Some(existing),
                                child_thread_id: child_tid,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Ok(Some(_)) | Ok(None) => PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteDelegateReconcileResponse {
                            host_id: local_host_id,
                            found: false,
                            delegation: None,
                            child_thread_id: None,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => {
                        PeerRpcControlReply::err(err.status_code(), "store_error", err.to_string())
                    }
                }
            }
            METHOD_DELEGATE_STATUS => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Delegate],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteDelegateStatusParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref del_id) = req.delegation_id {
                    match get_delegation(&self.db, del_id) {
                        Ok(Some(rec))
                            if rec.caller_principal == caller_principal
                                && self.delegation_visible_to_grant(&grant, &rec) =>
                        {
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": rec,
                            }))
                        }
                        Ok(Some(_)) | Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else if let Some(ref req_id) = req.request_id {
                    match get_delegation_by_key(&self.db, &caller_principal, req_id) {
                        Ok(Some(rec)) if self.delegation_visible_to_grant(&grant, &rec) => {
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": rec,
                            }))
                        }
                        Ok(Some(_)) | Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else {
                    let limit = req.limit.unwrap_or(20).clamp(1, 100);
                    match list_delegations(
                        &self.db,
                        &DelegationListFilter {
                            parent_thread_id: None,
                            child_thread_id: None,
                            phase: None,
                            limit: Some(limit * 4),
                        },
                    ) {
                        Ok(all) => {
                            let mine: Vec<DelegationRecord> = all
                                .into_iter()
                                .filter(|r| {
                                    r.caller_principal == caller_principal
                                        && self.delegation_visible_to_grant(&grant, r)
                                })
                                .take(limit)
                                .collect();
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegations": mine,
                            }))
                        }
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                }
            }
            METHOD_UPLOAD_ATTACHMENT_BEGIN => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Send],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteUploadAttachmentBeginParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                match self.remote_uploads.begin(
                    self.db.attachments_dir(),
                    caller_host_id,
                    &workspace.shared_workspace_id,
                    req.purpose,
                    &req.file_name,
                    req.mime_type,
                    req.total_bytes,
                    now,
                ) {
                    Ok((upload_id, safe_file_name)) => PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteUploadAttachmentBeginResponse {
                            host_id: local_host_id,
                            shared_workspace_id: workspace.shared_workspace_id,
                            upload_id,
                            safe_file_name,
                            max_chunk_bytes: MAX_REMOTE_UPLOAD_CHUNK_BYTES,
                            max_total_bytes: req.purpose.max_total_bytes(),
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => PeerRpcControlReply::err(err.status_code, err.code, err.message),
                }
            }
            METHOD_UPLOAD_ATTACHMENT_CHUNK => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Send],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteUploadAttachmentChunkParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let upload_id = match validate_opaque_remote_id("upload_id", &req.upload_id) {
                    Ok(id) => id,
                    Err(rej) => {
                        return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                    }
                };
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                match self.remote_uploads.append_chunk(
                    caller_host_id,
                    &workspace.shared_workspace_id,
                    &upload_id,
                    req.offset,
                    &req.data_base64,
                    now,
                ) {
                    Ok((received_bytes, total_bytes)) => PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteUploadAttachmentChunkResponse {
                            host_id: local_host_id,
                            upload_id,
                            received_bytes,
                            total_bytes,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => PeerRpcControlReply::err(err.status_code, err.code, err.message),
                }
            }
            METHOD_UPLOAD_ATTACHMENT_COMMIT => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Send],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteUploadAttachmentCommitParams = match parse_strict_rpc_params(params)
                {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let upload_id = match validate_opaque_remote_id("upload_id", &req.upload_id) {
                    Ok(id) => id,
                    Err(rej) => {
                        return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                    }
                };
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                match self.remote_uploads.commit(
                    self.db.attachments_dir(),
                    caller_host_id,
                    &workspace.shared_workspace_id,
                    &upload_id,
                    &req.expected_sha256,
                    now,
                ) {
                    Ok(committed) => PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteUploadAttachmentCommitResponse {
                            host_id: local_host_id,
                            shared_workspace_id: committed.shared_workspace_id,
                            upload_id: committed.upload_id,
                            purpose: committed.purpose,
                            sha256: committed.sha256,
                            byte_len: committed.byte_len,
                            image_attachment: committed.image_attachment,
                            file_attachment: committed.file_attachment,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => PeerRpcControlReply::err(err.status_code, err.code, err.message),
                }
            }
            METHOD_THREAD_SEND => {
                let mut no_reply = None;
                self.handle_peer_thread_send_inner(ctx, params, &mut no_reply, now)
                    .unwrap_or_else(|| {
                        PeerRpcControlReply::err(
                            500,
                            "internal_error",
                            "unexpected deferred reply without control channel",
                        )
                    })
            }
            METHOD_THREAD_CANCEL => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Stop],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteThreadCancelParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref del_id) = req.delegation_id {
                    match get_delegation(&self.db, del_id) {
                        Ok(Some(rec))
                            if rec.caller_principal == caller_principal
                                && self.delegation_visible_to_grant(&grant, &rec) =>
                        {
                            if let Some(ref child_tid) = rec.child_thread_id {
                                if let Err(reply) = self.authorize_peer_thread(
                                    &grant,
                                    child_tid,
                                    req.shared_workspace_id.as_deref(),
                                    now,
                                ) {
                                    return *reply;
                                }
                                self.handle_command(UiCommand::StopTurn {
                                    thread_id: child_tid.clone(),
                                });
                                self.remote_watch_subscribers.remove(child_tid);
                            }
                            let updated = mark_terminal(
                                &mut self.db,
                                &rec.id,
                                DelegationPhase::Cancelled,
                                None,
                                req.reason.as_deref(),
                                now,
                            )
                            .unwrap_or(rec);
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": updated,
                            }))
                        }
                        Ok(Some(_)) | Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else if let Some(ref req_id) = req.request_id {
                    match get_delegation_by_key(&self.db, &caller_principal, req_id) {
                        Ok(Some(rec)) if self.delegation_visible_to_grant(&grant, &rec) => {
                            if let Some(ref child_tid) = rec.child_thread_id {
                                if let Err(reply) = self.authorize_peer_thread(
                                    &grant,
                                    child_tid,
                                    req.shared_workspace_id.as_deref(),
                                    now,
                                ) {
                                    return *reply;
                                }
                                self.handle_command(UiCommand::StopTurn {
                                    thread_id: child_tid.clone(),
                                });
                                self.remote_watch_subscribers.remove(child_tid);
                            }
                            let updated = mark_terminal(
                                &mut self.db,
                                &rec.id,
                                DelegationPhase::Cancelled,
                                None,
                                req.reason.as_deref(),
                                now,
                            )
                            .unwrap_or(rec);
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": updated,
                            }))
                        }
                        Ok(Some(_)) | Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else if let Some(ref tid) = req.thread_id {
                    let (meta, _ws) = match self.authorize_peer_thread(
                        &grant,
                        tid,
                        req.shared_workspace_id.as_deref(),
                        now,
                    ) {
                        Ok(pair) => pair,
                        Err(reply) => return *reply,
                    };
                    self.handle_command(UiCommand::StopTurn {
                        thread_id: meta.id.clone(),
                    });
                    self.remote_watch_subscribers.remove(&meta.id);
                    PeerRpcControlReply::ok(serde_json::json!({
                        "ok": true,
                        "host_id": local_host_id,
                        "thread_id": meta.id,
                        "cancelled": true,
                    }))
                } else {
                    PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "thread_cancel requires delegation_id, request_id, or thread_id",
                    )
                }
            }
            METHOD_WATCH_REGISTER => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Watch, PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteWatchRegisterParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.target_thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let wid = self.next_notice_id("rwatch");
                if let Some(snap) = self.evaluate_initial_terminal_for_watch(&meta.id, now) {
                    PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteWatchRegisterResponse {
                            host_id: local_host_id,
                            watch_id: wid,
                            target_thread_id: meta.id,
                            already_terminal: true,
                            outcome: Some(snap.outcome),
                            result_cursor_seq: snap.result_cursor_seq,
                            failure_reason: snap.failure_reason,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    )
                } else {
                    let sub = RemoteWatchSubscriber {
                        caller_host_id: caller_host_id.to_string(),
                        target_thread_id: meta.id.clone(),
                        notify_thread_id: req.notify_thread_id,
                        delegation_request_id: req.delegation_request_id,
                    };
                    self.remote_watch_subscribers
                        .entry(meta.id.clone())
                        .or_default()
                        .push(sub);
                    PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteWatchRegisterResponse {
                            host_id: local_host_id,
                            watch_id: wid,
                            target_thread_id: meta.id,
                            already_terminal: false,
                            outcome: None,
                            result_cursor_seq: None,
                            failure_reason: None,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    )
                }
            }
            METHOD_WATCH_TERMINAL_CALLBACK => {
                let cb: WatchTerminalCallbackParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let norm_fp = match normalize_sha256_hex(&ctx.caller_fp) {
                    Ok(fp) => fp,
                    Err(_) => {
                        return PeerRpcControlReply::err(
                            403,
                            "permission_denied",
                            "invalid caller certificate fingerprint",
                        );
                    }
                };
                let peer_ok = self
                    .db
                    .get_paired_peer(caller_host_id)
                    .ok()
                    .flatten()
                    .is_some_and(|p| !p.revoked && constant_time_eq_ascii(&p.cert_sha256, &norm_fp));
                if !peer_ok {
                    return PeerRpcControlReply::err(
                        403,
                        "permission_denied",
                        "caller peer trust is revoked or fingerprint-mismatched",
                    );
                }
                let has_outbound_watch = list_watches(
                    &self.db,
                    &WatchListFilter {
                        target_thread_id: Some(cb.target_thread_id.clone()),
                        include_terminal: false,
                        limit: Some(20),
                        ..Default::default()
                    },
                )
                .ok()
                .is_some_and(|ws| {
                    ws.iter()
                        .any(|w| w.target_host_id.as_deref() == Some(caller_host_id))
                });
                let has_outbound_del = list_delegations(
                    &self.db,
                    &DelegationListFilter {
                        parent_thread_id: None,
                        child_thread_id: Some(cb.target_thread_id.clone()),
                        phase: Some(DelegationPhase::Accepted),
                        limit: Some(20),
                    },
                )
                .ok()
                .is_some_and(|dels| {
                    dels.iter()
                        .any(|d| d.target_host_id.as_deref() == Some(caller_host_id))
                });
                if !has_outbound_watch
                    && !has_outbound_del
                    && let Err(reply) =
                        self.authorize_peer_request(ctx, &[PeerCapabilityKind::Watch], now)
                {
                    return *reply;
                }
                self.handle_incoming_watch_terminal_callback(caller_host_id, cb, now)
            }
            METHOD_THREAD_TRANSCRIPT_SNAPSHOT => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: ThreadTranscriptSnapshotParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                if req.after_seq.is_some() && req.before_seq.is_some() {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "after_seq and before_seq cannot be specified together",
                    );
                }
                let limit = req.limit.unwrap_or(100).clamp(1, 500);
                let page_res = if let Some(after) = req.after_seq {
                    self.db.load_transcript_after(&meta.id, after, limit)
                } else if let Some(before) = req.before_seq {
                    self.db.load_transcript_before(&meta.id, before, limit)
                } else {
                    self.db.load_transcript_tail(&meta.id, limit)
                };
                match page_res {
                    Ok(mut page) => {
                        if let Err(msg) = trim_transcript_page_to_budget(
                            &mut page,
                            req.after_seq.is_some(),
                            crate::peer::MAX_REMOTE_THREAD_INDEX_RESPONSE_BYTES,
                            |p| serde_json::to_vec(p).map(|b| b.len()).unwrap_or(usize::MAX),
                        ) {
                            return PeerRpcControlReply::err(413, "response_too_large", msg);
                        }
                        PeerRpcControlReply::ok(
                            serde_json::to_value(page).unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_AUTHORIZE_THREAD_VIEW => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: SubscribeThreadViewParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let limit = req
                    .tail_limit
                    .unwrap_or(DEFAULT_TRANSCRIPT_PAGE_SIZE)
                    .clamp(1, 500);
                let snapshot_res = if let Some(after) = req.after_seq {
                    self.db.load_transcript_after(&meta.id, after, limit)
                } else {
                    self.db.load_transcript_tail_to_latest_user(
                        &meta.id,
                        limit,
                        MAX_INITIAL_USER_BACKFILL_ITEMS,
                    )
                };
                match snapshot_res {
                    Ok(mut snapshot) => {
                        let pending_interactions = meta.pending_interactions.clone();
                        let summary = match self.db.build_safe_remote_thread_summary(
                            &local_host_id,
                            &grant,
                            &ws.shared_workspace_id,
                            &meta,
                        ) {
                            Ok(s) => s,
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "store_error",
                                    err.to_string(),
                                );
                            }
                        };
                        if let Err(msg) = trim_transcript_page_to_budget(
                            &mut snapshot,
                            req.after_seq.is_some(),
                            crate::peer::MAX_REMOTE_THREAD_INDEX_RESPONSE_BYTES,
                            |snap| {
                                serde_json::to_vec(&crate::peer::SubscribeThreadViewResponse {
                                    host_id: local_host_id.clone(),
                                    subscription_id: u64::MAX,
                                    thread: summary.clone(),
                                    snapshot: snap.clone(),
                                    pending_interactions: pending_interactions.clone(),
                                })
                                .map(|b| b.len())
                                .unwrap_or(usize::MAX)
                            },
                        ) {
                            return PeerRpcControlReply::err(413, "response_too_large", msg);
                        }
                        let initial_proposal_sig: Vec<(String, i64)> = self
                            .db
                            .list_pending_context_proposals_for_thread(&meta.id)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|p| (p.proposal_id, p.proposal_seq))
                            .collect();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(AuthorizedThreadViewSnapshot {
                                host_id: local_host_id,
                                project_id: ws.project_id,
                                grant_expires_at_ms: grant.expires_at_ms,
                                thread: summary,
                                snapshot,
                                pending_interactions,
                                initial_proposal_sig,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_RESOLVE_INTERACTION => {
                let grant = match self.authorize_peer_request(ctx, &[], now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteResolveInteractionParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let interaction_id =
                    match validate_opaque_remote_id("interaction_id", &req.interaction_id) {
                        Ok(v) => v,
                        Err(rej) => {
                            return PeerRpcControlReply::err(
                                rej.status_code,
                                rej.code,
                                rej.reason,
                            );
                        }
                    };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let card = match self.find_thread_interaction_card(&meta.id, &interaction_id) {
                    Ok(Some(c)) => c,
                    Ok(None) => {
                        return PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        );
                    }
                    Err(err) => {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                };
                let required_cap = match &card.payload {
                    InteractionPayload::Approval(_) => PeerCapabilityKind::ResolveApproval,
                    InteractionPayload::Question(_) => PeerCapabilityKind::AnswerQuestion,
                };
                if !grant.has_capability(required_cap) {
                    return PeerRpcControlReply::err(
                        403,
                        "permission_denied",
                        format!(
                            "caller peer grant lacks required capability '{}'",
                            required_cap.code()
                        ),
                    );
                }
                if card.is_resolved() {
                    return PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteResolveInteractionResponse {
                            host_id: local_host_id,
                            thread_id: meta.id,
                            interaction_id,
                            resolved: false,
                            already_resolved: true,
                            resolution: card.resolution,
                            state: meta.state,
                            pending_interaction_count: meta.pending_interactions.len(),
                            pending_interactions: meta.pending_interactions,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    );
                }

                let resolve_action = match (&card.payload, req.action) {
                    (
                        InteractionPayload::Approval(_),
                        RemoteInteractionAction::Approval { approved, note },
                    ) => InteractionResolveAction::Approval { approved, note },
                    (
                        InteractionPayload::Question(_),
                        RemoteInteractionAction::Question { cancel: true, .. },
                    ) => InteractionResolveAction::CancelQuestion,
                    (
                        InteractionPayload::Question(detail),
                        RemoteInteractionAction::Question {
                            selected_options,
                            free_text,
                            cancel: false,
                        },
                    ) => {
                        let has_valid_option = selected_options
                            .iter()
                            .any(|opt_id| detail.options.iter().any(|o| o.id == *opt_id));
                        let has_valid_text = detail.allow_free_text
                            && free_text.as_deref().is_some_and(|s| !s.trim().is_empty());
                        if !has_valid_option && !has_valid_text {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                "question resolution requires at least one valid option, free_text, or cancel=true",
                            );
                        }
                        InteractionResolveAction::Question {
                            selected_options,
                            free_text,
                        }
                    }
                    (
                        InteractionPayload::Question(_),
                        RemoteInteractionAction::MultiQuestion { cancel: true, .. },
                    ) => InteractionResolveAction::CancelQuestion,
                    (
                        InteractionPayload::Question(detail),
                        RemoteInteractionAction::MultiQuestion {
                            answers,
                            cancel: false,
                        },
                    ) => {
                        let mut preview = detail.clone();
                        if preview.validate_and_apply_multi_answers(&answers).is_none() {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                "multi-question resolution requires valid answers for every question or cancel=true",
                            );
                        }
                        InteractionResolveAction::MultiQuestion { answers }
                    }
                    (
                        InteractionPayload::Approval(_),
                        RemoteInteractionAction::Question { .. }
                        | RemoteInteractionAction::MultiQuestion { .. },
                    ) => {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            format!(
                                "interaction '{interaction_id}' is an approval card, not a question"
                            ),
                        );
                    }
                    (InteractionPayload::Question(_), RemoteInteractionAction::Approval { .. }) => {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            format!(
                                "interaction '{interaction_id}' is a question card, not an approval"
                            ),
                        );
                    }
                };

                self.handle_resolve_interaction_command(
                    "PeerResolveInteraction",
                    meta.id.clone(),
                    interaction_id.clone(),
                    resolve_action,
                    now,
                );

                let updated_meta = self
                    .db
                    .get_thread_metadata(&meta.id, now)
                    .ok()
                    .flatten()
                    .unwrap_or(meta);
                let final_resolution = self
                    .find_thread_interaction_card(&updated_meta.id, &interaction_id)
                    .ok()
                    .flatten()
                    .and_then(|c| c.resolution);

                PeerRpcControlReply::ok(
                    serde_json::to_value(RemoteResolveInteractionResponse {
                        host_id: local_host_id,
                        thread_id: updated_meta.id,
                        interaction_id,
                        resolved: final_resolution.is_some(),
                        already_resolved: false,
                        resolution: final_resolution,
                        state: updated_meta.state,
                        pending_interaction_count: updated_meta.pending_interactions.len(),
                        pending_interactions: updated_meta.pending_interactions,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_LIST_CONTEXT_PROPOSALS => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteListContextProposalsParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                match self.db.list_pending_context_proposals_for_thread(&meta.id) {
                    Ok(pending_proposals) => PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteListContextProposalsResponse {
                            host_id: local_host_id,
                            thread_id: meta.id,
                            pending_proposals,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_RESOLVE_CONTEXT_PROPOSAL => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ResolveApproval],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteResolveContextProposalParams = match parse_strict_rpc_params(params)
                {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let proposal_id =
                    match validate_opaque_remote_id("proposal_id", &req.proposal_id) {
                        Ok(v) => v,
                        Err(rej) => {
                            return PeerRpcControlReply::err(
                                rej.status_code,
                                rej.code,
                                rej.reason,
                            );
                        }
                    };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let proposal = match self.db.get_context_proposal(&proposal_id) {
                    Ok(Some(p)) if p.thread_id == meta.id => p,
                    Ok(_) => {
                        return PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        );
                    }
                    Err(err) => {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                };
                if proposal.status.is_terminal() {
                    let pending_proposals = self
                        .db
                        .list_pending_context_proposals_for_thread(&meta.id)
                        .unwrap_or_default();
                    return PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteResolveContextProposalResponse {
                            host_id: local_host_id,
                            thread_id: meta.id,
                            proposal_id,
                            resolved: false,
                            already_resolved: true,
                            pending_proposals,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    );
                }

                let decision = match req.decision {
                    RemoteContextProposalDecision::ApproveFact {
                        scope,
                        topic_key,
                        fact_kind,
                        content,
                    } => crate::context::ContextProposalDecision::KeepFact {
                        scope,
                        topic_key,
                        fact_kind,
                        content,
                    },
                    RemoteContextProposalDecision::ApproveCredentialGuide {
                        alias,
                        purpose,
                        allowed_actions,
                        usage_hint,
                        require_approval,
                    } => crate::context::ContextProposalDecision::RegisterCredentialGuide {
                        alias,
                        purpose,
                        allowed_actions,
                        usage_hint,
                        require_approval,
                    },
                    RemoteContextProposalDecision::Ignore => {
                        crate::context::ContextProposalDecision::Ignore
                    }
                };

                let expected_target = match self.compute_expected_context_target_for_decision(
                    &meta.id,
                    &meta.workspace_id,
                    &decision,
                ) {
                    Ok(target) => target,
                    Err(err) => {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                };

                match self.execute_resolve_context_proposal(
                    &meta.id,
                    proposal_id.clone(),
                    proposal.proposal_seq,
                    expected_target,
                    decision,
                    now,
                ) {
                    Ok(_) => {
                        let pending_proposals = self
                            .db
                            .list_pending_context_proposals_for_thread(&meta.id)
                            .unwrap_or_default();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteResolveContextProposalResponse {
                                host_id: local_host_id,
                                thread_id: meta.id,
                                proposal_id,
                                resolved: true,
                                already_resolved: false,
                                pending_proposals,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(
                        err.status_code(),
                        err.error_code(),
                        err.to_string(),
                    ),
                }
            }
            METHOD_LIST_PINNED_OUTPUTS => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteListPinnedOutputsParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                match self.db.list_thread_pinned_outputs(&meta.id) {
                    Ok(pinned_outputs) => PeerRpcControlReply::ok(
                        serde_json::to_value(RemotePinnedOutputsResponse {
                            host_id: local_host_id,
                            thread_id: meta.id,
                            pinned_outputs,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_SET_PINNED_OUTPUT => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Send],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteSetPinnedOutputParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let updated_pinned = match req.action {
                    RemotePinnedOutputAction::Pin {
                        item_id,
                        item_seq,
                        preview_text,
                    } => {
                        let trimmed_item_id = item_id.trim();
                        if trimmed_item_id.is_empty() || trimmed_item_id.len() > 256 {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                "item_id must be a non-empty string within 256 bytes",
                            );
                        }
                        if item_seq <= 0 {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                "item_seq must be a positive integer",
                            );
                        }
                        let actual_seq = match self
                            .db
                            .get_transcript_item_seq_by_id(&meta.id, trimmed_item_id)
                        {
                            Ok(Some(seq)) => seq,
                            Ok(None) => {
                                return PeerRpcControlReply::err(
                                    404,
                                    "not_found",
                                    "transcript item not found",
                                );
                            }
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "store_error",
                                    err.to_string(),
                                );
                            }
                        };
                        match self.db.pin_thread_output(
                            &meta.id,
                            trimmed_item_id,
                            actual_seq,
                            &preview_text,
                            now,
                        ) {
                            Ok(list) => list,
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "store_error",
                                    err.to_string(),
                                );
                            }
                        }
                    }
                    RemotePinnedOutputAction::Unpin { item_id } => {
                        let trimmed_item_id = item_id.trim();
                        if trimmed_item_id.is_empty() || trimmed_item_id.len() > 256 {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                "item_id must be a non-empty string within 256 bytes",
                            );
                        }
                        match self.db.unpin_thread_output(&meta.id, trimmed_item_id) {
                            Ok(list) => list,
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "store_error",
                                    err.to_string(),
                                );
                            }
                        }
                    }
                    RemotePinnedOutputAction::Clear => {
                        match self.db.clear_thread_pinned_outputs(&meta.id) {
                            Ok(_) => Vec::new(),
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "store_error",
                                    err.to_string(),
                                );
                            }
                        }
                    }
                };
                self.emit(CoreEvent::ThreadPinnedOutputsUpdated {
                    thread_id: meta.id.clone(),
                    pinned_outputs: updated_pinned.clone(),
                });
                PeerRpcControlReply::ok(
                    serde_json::to_value(RemotePinnedOutputsResponse {
                        host_id: local_host_id,
                        thread_id: meta.id,
                        pinned_outputs: updated_pinned,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_LIST_DIR => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadFiles],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteListDirParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                let limit = req.limit.unwrap_or(200).clamp(1, 500);
                let rel = req.relative_path.as_deref().unwrap_or("");
                match crate::peer::list_scoped_dir_entries(
                    std::path::Path::new(&workspace.local_path),
                    rel,
                    limit,
                ) {
                    Ok(listing) => {
                        let entries: Vec<RemoteDirEntry> = listing
                            .entries
                            .into_iter()
                            .map(|e| RemoteDirEntry {
                                name: e.name,
                                relative_path: e.relative_path,
                                is_dir: e.is_dir,
                                size_bytes: e.size_bytes,
                            })
                            .collect();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteListDirResponse {
                                host_id: local_host_id,
                                shared_workspace_id: workspace.shared_workspace_id,
                                relative_path: listing.relative_path,
                                entries,
                                truncated: listing.truncated,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => scoped_fs_error_reply(err),
                }
            }
            METHOD_READ_FILE => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadFiles],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteReadFileParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                let max_bytes = req.max_bytes.unwrap_or(256 * 1024).clamp(1, 512 * 1024);
                match crate::peer::read_scoped_file_bounded(
                    std::path::Path::new(&workspace.local_path),
                    &req.relative_path,
                    max_bytes,
                ) {
                    Ok(read) => {
                        let (content, is_binary) =
                            decode_scoped_file_preview(&read.relative_path, &read.bytes);
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteReadFileResponse {
                                host_id: local_host_id,
                                shared_workspace_id: workspace.shared_workspace_id,
                                relative_path: read.relative_path,
                                content,
                                total_bytes: read.total_bytes,
                                truncated: if is_binary { false } else { read.truncated },
                                is_binary,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => scoped_fs_error_reply(err),
                }
            }
            METHOD_AUTHORIZE_FILE_BYTES => {
                let req: RemoteReadFileBytesParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if crate::model::is_thread_attachment_virtual_request(&req.relative_path) {
                    match self.authorize_thread_attachment_file_bytes_scope(
                        ctx,
                        &req,
                        &local_host_id,
                        now,
                    ) {
                        Ok(scope) => PeerRpcControlReply::ok(
                            serde_json::to_value(scope).unwrap_or_else(|_| serde_json::json!({})),
                        ),
                        Err(reply) => *reply,
                    }
                } else {
                    let grant = match self.authorize_peer_request(
                        ctx,
                        &[PeerCapabilityKind::ReadFiles],
                        now,
                    ) {
                        Ok(g) => g,
                        Err(reply) => return *reply,
                    };
                    match self.authorize_file_bytes_scope(
                        &grant,
                        &req.shared_workspace_id,
                        &local_host_id,
                    ) {
                        Ok(scope) => PeerRpcControlReply::ok(
                            serde_json::to_value(scope).unwrap_or_else(|_| serde_json::json!({})),
                        ),
                        Err(reply) => *reply,
                    }
                }
            }
            METHOD_VERIFY_FILE_BYTES_GRANT => {
                let req: VerifyFileBytesGrantParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let authorized = if let (Some(att_tid), Some(att_disk_rel)) = (
                    req.attachment_thread_id.as_deref(),
                    req.attachment_disk_rel_path.as_deref(),
                ) {
                    self.verify_thread_attachment_file_bytes_grant(
                        ctx,
                        &req.shared_workspace_id,
                        &req.grant_id,
                        req.grant_version,
                        &req.root_identity,
                        att_tid,
                        att_disk_rel,
                        now,
                    )
                } else {
                    self.authorize_peer_request(ctx, &[PeerCapabilityKind::ReadFiles], now)
                        .ok()
                        .filter(|g| g.grant_id == req.grant_id && g.version == req.grant_version)
                        .and_then(|g| {
                            self.authorize_file_bytes_scope(
                                &g,
                                &req.shared_workspace_id,
                                &local_host_id,
                            )
                            .ok()
                        })
                        .is_some_and(|scope| {
                            constant_time_eq_ascii(&scope.root_identity, &req.root_identity)
                        })
                };
                PeerRpcControlReply::ok(
                    serde_json::to_value(VerifyFileBytesGrantResponse { authorized })
                        .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_READ_FILE_BYTES => {
                let req: RemoteReadFileBytesParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let length = req.length.unwrap_or(DEFAULT_REMOTE_FILE_CHUNK_BYTES);
                if length == 0 || length > MAX_REMOTE_FILE_CHUNK_BYTES {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_range",
                        format!(
                            "chunk length must be between 1 and {MAX_REMOTE_FILE_CHUNK_BYTES} bytes"
                        ),
                    );
                }
                if req.offset > 0
                    && req
                        .expected_revision
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "non-zero offset requires expected_revision",
                    );
                }
                let scope = if crate::model::is_thread_attachment_virtual_request(&req.relative_path)
                {
                    match self.authorize_thread_attachment_file_bytes_scope(
                        ctx,
                        &req,
                        &local_host_id,
                        now,
                    ) {
                        Ok(s) => s,
                        Err(reply) => return *reply,
                    }
                } else {
                    let grant = match self.authorize_peer_request(
                        ctx,
                        &[PeerCapabilityKind::ReadFiles],
                        now,
                    ) {
                        Ok(g) => g,
                        Err(reply) => return *reply,
                    };
                    match self.authorize_file_bytes_scope(
                        &grant,
                        &req.shared_workspace_id,
                        &local_host_id,
                    ) {
                        Ok(s) => s,
                        Err(reply) => return *reply,
                    }
                };
                let disk_rel_path = scope
                    .disk_relative_path
                    .as_deref()
                    .unwrap_or(&req.relative_path);
                let chunk_req = ScopedFileChunkRequest {
                    workspace_root: std::path::Path::new(&scope.local_root),
                    relative_path: disk_rel_path,
                    offset: req.offset,
                    length,
                    expected_revision: req.expected_revision.as_deref(),
                    max_total_bytes: MAX_REMOTE_FILE_BYTES_TOTAL,
                    grant_id: &scope.grant_id,
                    grant_version: scope.grant_version,
                    root_identity: &scope.root_identity,
                };
                match read_scoped_file_chunk(&chunk_req) {
                    Ok(chunk) => {
                        use base64::Engine as _;
                        let bytes_read = chunk.bytes.len();
                        let data_base64 =
                            base64::engine::general_purpose::STANDARD.encode(&chunk.bytes);
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteReadFileBytesResponse {
                                host_id: scope.host_id,
                                shared_workspace_id: scope.shared_workspace_id,
                                relative_path: scope
                                    .response_relative_path
                                    .unwrap_or(chunk.relative_path),
                                revision: chunk.revision,
                                offset: chunk.offset,
                                bytes_read,
                                total_bytes: chunk.total_bytes,
                                eof: chunk.eof,
                                mime_hint: chunk.mime_hint,
                                content_sha256: chunk.content_sha256,
                                data_base64,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => scoped_fs_file_bytes_error_reply(err),
                }
            }
            METHOD_LIST_CHANGES => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadDiff],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteListChangesParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, workspace) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let confirmed_files = match self.collect_persisted_confirmed_changes(&meta.id) {
                    Ok(files) => files,
                    Err(err) => {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                };
                let changes: Vec<RemoteChangeSummary> = confirmed_files
                    .iter()
                    .filter_map(|f| sanitize_remote_change_summary(&workspace.local_path, f))
                    .collect();
                PeerRpcControlReply::ok(
                    serde_json::to_value(RemoteListChangesResponse {
                        host_id: local_host_id,
                        shared_workspace_id: workspace.shared_workspace_id,
                        thread_id: meta.id,
                        changes,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_RENAME_THREAD => {
                let grant = match self.authorize_peer_manage_or_send(ctx, now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteRenameThreadParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                match self.db.rename_thread(&meta.id, &req.title, now) {
                    Ok(Some(final_title)) => {
                        if meta.harness == HarnessKind::Codex {
                            let _ = self.best_effort_codex_rename_thread(
                                &meta.id,
                                meta.native_session_id.as_deref(),
                                &final_title,
                            );
                        }
                        self.emit(CoreEvent::ThreadTitleUpdated {
                            thread_id: meta.id.clone(),
                            title: final_title.clone(),
                        });
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteRenameThreadResponse {
                                host_id: local_host_id,
                                shared_workspace_id: ws.shared_workspace_id,
                                thread_id: meta.id,
                                title: final_title,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Ok(None) => PeerRpcControlReply::err(404, "not_found", "resource not found"),
                    Err(StoreError::InvalidInput(msg)) => {
                        PeerRpcControlReply::err(400, "invalid_payload", msg)
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_ARCHIVE_THREAD => {
                let grant = match self.authorize_peer_manage_or_send(ctx, now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteArchiveThreadParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                match self.execute_archive_thread_cascade(&meta.id, now) {
                    Ok(ev) => {
                        let archived_ids = match &ev {
                            CoreEvent::ThreadArchived {
                                archived_thread_ids,
                                ..
                            } => archived_thread_ids.clone(),
                            _ => vec![meta.id.clone()],
                        };
                        self.emit(ev);
                        let visible_archived_ids: Vec<String> = archived_ids
                            .into_iter()
                            .filter(|tid| {
                                tid == &meta.id
                                    || self
                                        .authorize_peer_thread_with_archive_option(
                                            &grant,
                                            tid,
                                            None,
                                            true,
                                            now,
                                        )
                                        .is_ok()
                            })
                            .collect();
                        let archived_at_ms = self
                            .db
                            .get_thread_archived_at_ms(&meta.id)
                            .ok()
                            .flatten()
                            .unwrap_or(now);
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteArchiveThreadResponse {
                                host_id: local_host_id,
                                shared_workspace_id: ws.shared_workspace_id,
                                root_thread_id: meta.id,
                                archived_thread_ids: visible_archived_ids,
                                archived_at_ms,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "archive_failed", err),
                }
            }
            METHOD_UNARCHIVE_THREAD => {
                let grant = match self.authorize_peer_manage_or_send(ctx, now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteUnarchiveThreadParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, ws) = match self.authorize_peer_thread_with_archive_option(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    true,
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                match self.execute_unarchive_thread(&meta.id, req.include_descendants, now) {
                    Ok(ev) => {
                        let restored_local = match &ev {
                            CoreEvent::ThreadUnarchived {
                                restored_threads, ..
                            } => restored_threads.clone(),
                            _ => Vec::new(),
                        };
                        self.emit(ev);
                        let active_watch_counts =
                            crate::watch::list_active_watch_counts_by_notify_thread(&self.db)
                                .unwrap_or_default();
                        let mut restored_summaries = Vec::with_capacity(restored_local.len());
                        for restored in &restored_local {
                            if let Ok((restored_meta, restored_ws)) =
                                self.authorize_peer_thread(&grant, &restored.id, None, now)
                                && let Ok(dto) = self
                                    .db
                                    .build_safe_remote_thread_summary_with_watch_counts(
                                        &local_host_id,
                                        &grant,
                                        &restored_ws.shared_workspace_id,
                                        &restored_meta,
                                        &active_watch_counts,
                                    )
                            {
                                restored_summaries.push(dto);
                            }
                        }
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteUnarchiveThreadResponse {
                                host_id: local_host_id,
                                shared_workspace_id: ws.shared_workspace_id,
                                root_thread_id: meta.id,
                                restored_threads: restored_summaries,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "unarchive_failed", err),
                }
            }
            METHOD_SET_THREAD_PINNED => {
                let grant = match self.authorize_peer_manage_or_send(ctx, now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteSetThreadPinnedParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                match self.db.set_thread_pinned(&meta.id, req.pinned, now) {
                    Ok(is_pinned) => {
                        self.emit(CoreEvent::ThreadPinnedUpdated {
                            thread_id: meta.id.clone(),
                            is_pinned,
                        });
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteSetThreadPinnedResponse {
                                host_id: local_host_id,
                                shared_workspace_id: ws.shared_workspace_id,
                                thread_id: meta.id,
                                is_pinned,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_FORK_THREAD => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::CreateThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteForkThreadParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.source_thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                match self.handle_fork_thread(
                    meta.id.clone(),
                    req.fork_from_item_seq,
                    req.fork_from_item_id,
                    None,
                    now,
                ) {
                    Ok(Some(ev)) => {
                        let (new_thread, fork_info, excerpt_draft_text) = match &ev {
                            CoreEvent::ThreadForked {
                                thread,
                                fork_info,
                                excerpt_draft_text,
                                ..
                            } => (thread.clone(), fork_info.clone(), excerpt_draft_text.clone()),
                            _ => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "internal_error",
                                    "unexpected event returned by fork_thread",
                                );
                            }
                        };
                        self.emit(ev);
                        let summary = match self.db.build_safe_remote_thread_summary(
                            &local_host_id,
                            &grant,
                            &ws.shared_workspace_id,
                            &new_thread,
                        ) {
                            Ok(s) => s,
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "store_error",
                                    err.to_string(),
                                );
                            }
                        };
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteForkThreadResponse {
                                host_id: local_host_id,
                                shared_workspace_id: ws.shared_workspace_id,
                                thread: summary,
                                fork_info,
                                excerpt_draft_text,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Ok(None) => PeerRpcControlReply::err(
                        500,
                        "fork_failed",
                        "fork_thread produced no forked thread",
                    ),
                    Err(err) => PeerRpcControlReply::err(400, "fork_failed", err),
                }
            }
            METHOD_LIST_SCHEDULED_TASKS => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ListThreads],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteListScheduledTasksParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let filter_sw = if let Some(ref sw_id) = req.shared_workspace_id
                    && !sw_id.trim().is_empty()
                {
                    match self.authorize_peer_workspace(&grant, sw_id) {
                        Ok(ws) => Some(ws.shared_workspace_id),
                        Err(reply) => return *reply,
                    }
                } else {
                    None
                };
                match self.db.list_scheduled_tasks() {
                    Ok(all_tasks) => {
                        let mut tasks = Vec::new();
                        for task in &all_tasks {
                            let Ok(Some(ws)) = self
                                .db
                                .resolve_authorized_shared_workspace_for_project(&task.workspace_id)
                            else {
                                continue;
                            };
                            if !grant.allows_workspace(&ws.shared_workspace_id) {
                                continue;
                            }
                            if let Some(ref only_sw) = filter_sw
                                && &ws.shared_workspace_id != only_sw
                            {
                                continue;
                            }
                            if !grant.allowed_harnesses.contains(&task.harness) {
                                continue;
                            }
                            if let Some(ref model_id) = task
                                .model_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                && !grant.allows_harness_and_model(task.harness, Some(model_id))
                            {
                                continue;
                            }
                            tasks.push(self.build_remote_scheduled_task_summary(
                                &local_host_id,
                                &ws,
                                task,
                            ));
                        }
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteListScheduledTasksResponse {
                                host_id: local_host_id,
                                tasks,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_RUN_SCHEDULED_TASK => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::CreateThread, PeerCapabilityKind::Send],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteRunScheduledTaskParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (task, ws) = match self.authorize_peer_scheduled_task(
                    &grant,
                    &req.task_id,
                    req.shared_workspace_id.as_deref(),
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                match self.trigger_scheduled_task(&task.id, "peer_manual", None, true, now) {
                    Ok(run) => {
                        let latest_task = self
                            .db
                            .get_scheduled_task(&task.id)
                            .ok()
                            .flatten()
                            .unwrap_or(task);
                        let summary =
                            self.build_remote_scheduled_task_summary(&local_host_id, &ws, &latest_task);
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteRunScheduledTaskResponse {
                                host_id: local_host_id,
                                task: summary,
                                run_id: run.run_id,
                                thread_id: run.thread_id,
                                status: run.status,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(400, "schedule_run_failed", err),
                }
            }
            METHOD_TOGGLE_SCHEDULED_TASK => {
                let grant = match self.authorize_peer_manage_or_send(ctx, now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteToggleScheduledTaskParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (task, ws) = match self.authorize_peer_scheduled_task(
                    &grant,
                    &req.task_id,
                    req.shared_workspace_id.as_deref(),
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                match self.handle_set_scheduled_task_enabled(&task.id, req.enabled, now) {
                    Ok(updated_task) => {
                        let summary = self.build_remote_scheduled_task_summary(
                            &local_host_id,
                            &ws,
                            &updated_task,
                        );
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteToggleScheduledTaskResponse {
                                host_id: local_host_id,
                                task: summary,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(400, "schedule_toggle_failed", err),
                }
            }
            other => PeerRpcControlReply::err(
                404,
                "unknown_method",
                format!("unsupported Peer RPC method '{other}'"),
            ),
        }
    }

    fn authorize_file_bytes_scope(
        &self,
        grant: &PeerPermissionGrant,
        shared_workspace_id: &str,
        local_host_id: &str,
    ) -> Result<AuthorizedFileBytesScope, Box<PeerRpcControlReply>> {
        let workspace = self.authorize_peer_workspace(grant, shared_workspace_id)?;
        let stored_root_identity = match self
            .db
            .get_peer_grant_workspace_binding(&grant.grant_id, &workspace.shared_workspace_id)
        {
            Ok(Some((bound_project_id, root_identity))) => {
                if bound_project_id != workspace.project_id || root_identity.trim().is_empty() {
                    return Err(Box::new(PeerRpcControlReply::err(
                        403,
                        "permission_denied",
                        "workspace binding mismatch; re-authorization on host is required",
                    )));
                }
                root_identity
            }
            Ok(None) if grant.allow_all_workspaces => {
                match crate::peer::compute_workspace_root_identity(std::path::Path::new(
                    &workspace.local_path,
                )) {
                    Ok(root_id) if !root_id.trim().is_empty() => root_id,
                    _ => {
                        return Err(Box::new(PeerRpcControlReply::err(
                            403,
                            "permission_denied",
                            "workspace root identity could not be verified",
                        )));
                    }
                }
            }
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    404,
                    "not_found",
                    "resource not found",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        // NOTE (`P2-06`): Live disk `root_identity` verification runs off CoreWorker inside the
        // semaphore-bounded `spawn_blocking` file-I/O worker (`PeerRpcServer` + `scoped_fs`).
        Ok(AuthorizedFileBytesScope {
            host_id: local_host_id.to_string(),
            shared_workspace_id: workspace.shared_workspace_id,
            local_root: workspace.local_path,
            root_identity: stored_root_identity,
            grant_id: grant.grant_id.clone(),
            grant_version: grant.version,
            grant_expires_at_ms: grant.expires_at_ms,
            disk_relative_path: None,
            response_relative_path: None,
            attachment_thread_id: None,
        })
    }

    /// Authorizes reading a single recorded [`ImageAttachment`] (original or bounded thumbnail)
    /// belonging strictly to an authorized thread via `read_file_bytes` (`WO-208`).
    ///
    /// Security invariants:
    /// - Requires `ReadThread` + `authorize_peer_thread` (workspace-scoped grant verification).
    /// - Rejects every traversal, absolute, UNC, ADS, NUL, or non-recorded path before disk I/O.
    /// - Strictly confines disk reads to `self.db.attachments_dir()` pinned by live OS root
    ///   identity, and ONLY allows exact matches against `message_attachments` recorded for the
    ///   authorized `thread_id` (zero cross-thread or arbitrary `attachments_dir` reads).
    fn authorize_thread_attachment_file_bytes_scope(
        &self,
        ctx: &PeerContext,
        req: &RemoteReadFileBytesParams,
        local_host_id: &str,
        now: i64,
    ) -> Result<AuthorizedFileBytesScope, Box<PeerRpcControlReply>> {
        let canonical_virtual = match crate::peer::normalize_scoped_relative_path(&req.relative_path)
        {
            Ok(p) => p,
            Err(err) => return Err(Box::new(scoped_fs_file_bytes_error_reply(err))),
        };
        let Some((thread_id, inner_rel)) =
            crate::model::parse_thread_attachment_virtual_path(&canonical_virtual)
        else {
            return Err(Box::new(PeerRpcControlReply::err(
                400,
                "invalid_path",
                "invalid thread attachment path",
            )));
        };

        let grant = self.authorize_peer_request(ctx, &[PeerCapabilityKind::ReadThread], now)?;
        let (meta, workspace) = self.authorize_peer_thread(
            &grant,
            thread_id,
            Some(&req.shared_workspace_id),
            now,
        )?;

        let attachments = match self.db.list_thread_message_attachments(&meta.id) {
            Ok(list) => list,
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };

        let matched = attachments.into_iter().find_map(|att| {
            if att.rel_path == inner_rel {
                Some((att, false))
            } else if att.thumbnail_rel_path() == inner_rel {
                Some((att, true))
            } else {
                None
            }
        });
        let Some((matched_att, is_thumb)) = matched else {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "not_found: requested thread image attachment does not exist",
            )));
        };

        let attachments_root = self.db.attachments_dir();
        if is_thumb {
            let thumb_disk = crate::model::resolve_attachment_path(attachments_root, inner_rel);
            if thumb_disk.as_ref().is_ok_and(|p| !p.is_file()) {
                let _ = crate::model::load_thumbnail_png_bytes(attachments_root, &matched_att);
            }
        }

        let root_identity = match crate::peer::compute_workspace_root_identity(attachments_root) {
            Ok(id) if !id.trim().is_empty() => id,
            Err(err) => return Err(Box::new(scoped_fs_file_bytes_error_reply(err))),
            Ok(_) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    403,
                    "permission_denied",
                    "attachments root identity could not be verified",
                )));
            }
        };

        Ok(AuthorizedFileBytesScope {
            host_id: local_host_id.to_string(),
            shared_workspace_id: workspace.shared_workspace_id,
            local_root: attachments_root.to_string_lossy().to_string(),
            root_identity,
            grant_id: grant.grant_id,
            grant_version: grant.version,
            grant_expires_at_ms: grant.expires_at_ms,
            disk_relative_path: Some(inner_rel.to_string()),
            response_relative_path: Some(canonical_virtual),
            attachment_thread_id: Some(meta.id),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_thread_attachment_file_bytes_grant(
        &self,
        ctx: &PeerContext,
        shared_workspace_id: &str,
        grant_id: &str,
        grant_version: i64,
        expected_root_identity: &str,
        thread_id: &str,
        disk_rel_path: &str,
        now: i64,
    ) -> bool {
        let Ok(grant) = self.authorize_peer_request(ctx, &[PeerCapabilityKind::ReadThread], now)
        else {
            return false;
        };
        if grant.grant_id != grant_id || grant.version != grant_version {
            return false;
        }
        let Ok((meta, _ws)) =
            self.authorize_peer_thread(&grant, thread_id, Some(shared_workspace_id), now)
        else {
            return false;
        };
        let Ok(attachments) = self.db.list_thread_message_attachments(&meta.id) else {
            return false;
        };
        let still_owned = attachments
            .iter()
            .any(|att| att.rel_path == disk_rel_path || att.thumbnail_rel_path() == disk_rel_path);
        if !still_owned {
            return false;
        }
        crate::peer::compute_workspace_root_identity(self.db.attachments_dir())
            .ok()
            .is_some_and(|root_id| constant_time_eq_ascii(&root_id, expected_root_identity))
    }

    fn collect_persisted_confirmed_changes(
        &self,
        thread_id: &str,
    ) -> Result<Vec<UnifiedDiffFile>, crate::store::StoreError> {
        let turn_changes = self.db.load_thread_turn_changes(thread_id)?;
        if !turn_changes.is_empty() {
            return Ok(turn_changes);
        }
        const MAX_CHANGE_SCAN_PAGES: usize = 20;
        let mut pages: Vec<Vec<ToolCallRecord>> = Vec::new();
        let mut before_seq: Option<i64> = None;
        for _ in 0..MAX_CHANGE_SCAN_PAGES {
            let page = match before_seq {
                None => self.db.load_transcript_tail(thread_id, 500)?,
                Some(seq) => self.db.load_transcript_before(thread_id, seq, 500)?,
            };
            let tools: Vec<ToolCallRecord> = page
                .items
                .into_iter()
                .filter_map(|entry| match entry.item {
                    TranscriptItem::ToolCall(rec) => Some(rec),
                    _ => None,
                })
                .collect();
            pages.push(tools);
            if !page.has_more {
                break;
            }
            match page.earliest_seq {
                Some(seq) if before_seq.is_none_or(|prev| seq < prev) => {
                    before_seq = Some(seq);
                }
                _ => break,
            }
        }
        pages.reverse();
        let all_tools: Vec<ToolCallRecord> = pages.into_iter().flatten().collect();
        Ok(crate::model::aggregate_confirmed_file_changes(
            all_tools.iter(),
        ))
    }

    fn find_thread_interaction_card(
        &self,
        thread_id: &str,
        interaction_id: &str,
    ) -> Result<Option<crate::model::InteractionCard>, crate::store::StoreError> {
        let mut before_seq: Option<i64> = None;
        loop {
            let page = match before_seq {
                None => self.db.load_transcript_tail(thread_id, 500)?,
                Some(seq) => self.db.load_transcript_before(thread_id, seq, 500)?,
            };
            for entry in page.items.iter().rev() {
                if let TranscriptItem::Interaction { card, .. } = &entry.item
                    && card.id == interaction_id
                {
                    return Ok(Some(card.clone()));
                }
            }
            if !page.has_more {
                return Ok(None);
            }
            match page.earliest_seq {
                Some(seq) if before_seq.is_none_or(|prev| seq < prev) => {
                    before_seq = Some(seq);
                }
                _ => return Ok(None),
            }
        }
    }

    pub(super) fn has_remote_watch_for_target(&self, target_thread_id: &str) -> bool {
        self.remote_watch_subscribers
            .get(target_thread_id)
            .is_some_and(|subs| !subs.is_empty())
    }

    pub(super) fn dispatch_remote_watch_terminal_callbacks(
        &mut self,
        target_thread_id: &str,
        outcome: WatchTerminalOutcome,
        result_cursor_seq: Option<i64>,
        reason: Option<&str>,
        _now: i64,
    ) {
        let Some(subs) = self.remote_watch_subscribers.remove(target_thread_id) else {
            return;
        };
        let rt = self.peer_net.handle();
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        for sub in subs {
            let Ok(dial_target) = self.peer_dial_target_for_host(&sub.caller_host_id) else {
                continue;
            };
            let callback = WatchTerminalCallbackParams {
                target_thread_id: sub.target_thread_id,
                notify_thread_id: sub.notify_thread_id,
                delegation_request_id: sub.delegation_request_id,
                outcome,
                result_cursor_seq,
                failure_reason: reason.map(str::to_string),
            };
            let conn = connector.clone();
            let tx_c = tx.clone();
            let host_id = dial_target.host_id.clone();
            rt.spawn(async move {
                if let Ok(transport) =
                    send_watch_terminal_callback(conn, dial_target, callback).await
                {
                    let _ = tx_c.send(WorkerAsyncResult::PeerTransportObserved { host_id, transport });
                }
            });
        }
    }

    fn handle_incoming_watch_terminal_callback(
        &mut self,
        remote_host_id: &str,
        cb: WatchTerminalCallbackParams,
        now: i64,
    ) -> PeerRpcControlReply {
        // Synchronize matching local Accepted remote delegation to terminal phase if present.
        let terminal_phase = match cb.outcome {
            WatchTerminalOutcome::Succeeded => DelegationPhase::Succeeded,
            WatchTerminalOutcome::Failed | WatchTerminalOutcome::TimedOut => {
                DelegationPhase::Failed
            }
            WatchTerminalOutcome::Cancelled | WatchTerminalOutcome::Interrupted => {
                DelegationPhase::Cancelled
            }
        };
        if let Ok(accepted_dels) = list_delegations(
            &self.db,
            &DelegationListFilter {
                parent_thread_id: None,
                child_thread_id: Some(cb.target_thread_id.clone()),
                phase: Some(DelegationPhase::Accepted),
                limit: Some(20),
            },
        ) {
            for del in accepted_dels {
                if del.target_host_id.as_deref() == Some(remote_host_id) {
                    let _ = mark_terminal(
                        &mut self.db,
                        &del.id,
                        terminal_phase,
                        cb.result_cursor_seq,
                        cb.failure_reason.as_deref(),
                        now,
                    );
                }
            }
        }

        let settled = match settle_armed_watches_for_remote_target(
            &mut self.db,
            remote_host_id,
            &cb.target_thread_id,
            cb.outcome,
            cb.result_cursor_seq,
            cb.failure_reason.as_deref(),
            now,
        ) {
            Ok(list) => list,
            Err(err) => {
                return PeerRpcControlReply::err(err.status_code(), "watch_error", err.to_string());
            }
        };

        let mut parents: Vec<String> = Vec::new();
        for w in &settled {
            if !parents.contains(&w.notify_thread_id) {
                parents.push(w.notify_thread_id.clone());
            }
        }
        for parent_tid in parents {
            self.emit_thread_watch_count_updated(&parent_tid);
            self.drain_pending_watches_for_parent(&parent_tid, now);
        }

        PeerRpcControlReply::ok(serde_json::json!({
            "ok": true,
            "settled_watches": settled.len(),
            "remote_host_id": remote_host_id,
            "target_thread_id": cb.target_thread_id,
        }))
    }
}

fn scoped_fs_error_reply(err: crate::peer::ScopedFsError) -> PeerRpcControlReply {
    let status = match &err {
        crate::peer::ScopedFsError::NotFound => 404,
        crate::peer::ScopedFsError::PathEscapesRoot
        | crate::peer::ScopedFsError::RootIdentityMismatch
        | crate::peer::ScopedFsError::SymlinkOrReparseForbidden => 403,
        crate::peer::ScopedFsError::InvalidPath { .. }
        | crate::peer::ScopedFsError::InvalidRange { .. }
        | crate::peer::ScopedFsError::NotAFile
        | crate::peer::ScopedFsError::NotADirectory
        | crate::peer::ScopedFsError::TooLarge { .. } => 400,
        crate::peer::ScopedFsError::FileChanged => 409,
        crate::peer::ScopedFsError::IoError => 500,
    };
    PeerRpcControlReply::err(status, err.error_code(), err.remote_message())
}

fn scoped_fs_file_bytes_error_reply(err: crate::peer::ScopedFsError) -> PeerRpcControlReply {
    PeerRpcControlReply::err(
        err.file_bytes_http_status(),
        err.error_code(),
        err.remote_message(),
    )
}

fn decode_scoped_file_preview(relative_path: &str, bytes: &[u8]) -> (String, bool) {
    if crate::model::files::is_known_binary_extension(std::path::Path::new(relative_path))
        || crate::model::files::looks_like_binary_bytes(bytes)
    {
        return (String::new(), true);
    }
    match crate::model::files::decode_bounded_utf8(bytes) {
        Some(text) => (text, false),
        None => (String::new(), true),
    }
}

fn sanitize_remote_change_path(project_root: &str, raw_path: &str) -> Option<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let norm_raw = trimmed
        .strip_prefix(r"\\?\")
        .unwrap_or(trimmed)
        .replace('\\', "/");
    let norm_root = project_root
        .trim()
        .strip_prefix(r"\\?\")
        .unwrap_or(project_root.trim())
        .replace('\\', "/");
    let norm_root = norm_root.trim_end_matches('/');

    let candidate = if !norm_root.is_empty() {
        let root_with_slash = format!("{norm_root}/");
        if norm_raw.len() > root_with_slash.len()
            && norm_raw
                .get(..root_with_slash.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&root_with_slash))
        {
            &norm_raw[root_with_slash.len()..]
        } else {
            norm_raw.as_str()
        }
    } else {
        norm_raw.as_str()
    };

    let cleaned = candidate.trim_start_matches("./");
    if cleaned.is_empty()
        || cleaned.starts_with('/')
        || cleaned.contains(':')
        || cleaned.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let mut parts = Vec::new();
    for seg in cleaned.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn sanitize_remote_change_summary(
    project_root: &str,
    file: &UnifiedDiffFile,
) -> Option<RemoteChangeSummary> {
    if !file.confirmed {
        return None;
    }
    let relative_path = sanitize_remote_change_path(project_root, &file.path)?;
    const MAX_REMOTE_DIFF_PREVIEW_BYTES: usize = 32 * 1024;
    let diff_preview = if file.hunks.is_empty() {
        None
    } else {
        let mut raw = String::new();
        for hunk in &file.hunks {
            if !raw.is_empty() {
                raw.push('\n');
            }
            raw.push_str(&hunk.header);
            for line in &hunk.lines {
                raw.push('\n');
                let prefix = match line.kind {
                    crate::model::DiffLineKind::Added => '+',
                    crate::model::DiffLineKind::Removed => '-',
                    crate::model::DiffLineKind::Context => ' ',
                };
                raw.push(prefix);
                raw.push_str(&line.content);
            }
            if raw.len() >= MAX_REMOTE_DIFF_PREVIEW_BYTES {
                break;
            }
        }
        let norm_root_slash = project_root
            .trim()
            .strip_prefix(r"\\?\")
            .unwrap_or(project_root.trim())
            .replace('\\', "/");
        let sanitized = if !project_root.trim().is_empty() {
            raw.replace(project_root.trim(), "")
                .replace(norm_root_slash.as_str(), "")
        } else {
            raw
        };
        let (bounded, _) = truncate_utf8_bytes(&sanitized, MAX_REMOTE_DIFF_PREVIEW_BYTES);
        (!bounded.trim().is_empty()).then(|| bounded.to_string())
    };
    Some(RemoteChangeSummary {
        relative_path,
        additions: file.additions,
        deletions: file.deletions,
        diff_preview,
    })
}

fn parse_strict_rpc_params<T: serde::de::DeserializeOwned>(
    params: serde_json::Value,
) -> Result<T, Box<PeerRpcControlReply>> {
    serde_json::from_value(params).map_err(|err| {
        let msg = err.to_string();
        if msg.contains("unknown field") {
            Box::new(PeerRpcControlReply::err(400, "unknown_field", msg))
        } else {
            Box::new(PeerRpcControlReply::err(400, "invalid_payload", msg))
        }
    })
}

/// Validates and canonicalizes a remote `permission_mode` against the target `harness` (`WO-211A`).
///
/// - `Codex`: allows ONLY `codex-ask` / `codex-auto` / `codex-full-access` (rejecting bare `"auto"`
///   and unknown strings).
/// - `Agy`: allows valid agy modes (`default`, `plan`, `accept-edits`, `dangerously-skip-permissions`,
///   plus `auto` on existing threads).
/// - Non-`Agy` ACP (`OpenCode`, `QwenCode`, `Kilo`, `Omp`, `Cline`): allows valid modes from
///   `acp_mode_catalog(harness)` and strictly rejects `dangerously-skip-permissions`.
/// - `Pi`: rejected (`Pi` has no permission/execution mode selector).
pub(crate) fn validate_remote_permission_mode_for_harness(
    harness: HarnessKind,
    raw: &str,
    is_new_thread: bool,
) -> Result<String, PeerRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PeerRpcError::new(
            400,
            "invalid_payload",
            "permission_mode must not be empty",
        ));
    }
    match harness {
        HarnessKind::Codex => {
            let Some(normalized) = crate::model::normalize_codex_permission_mode(trimmed) else {
                return Err(PeerRpcError::new(
                    400,
                    "invalid_payload",
                    format!("unsupported Codex permission_mode '{trimmed}'"),
                ));
            };
            if !matches!(
                normalized.as_str(),
                crate::model::CODEX_MODE_ASK
                    | crate::model::CODEX_MODE_AUTO
                    | crate::model::CODEX_MODE_FULL_ACCESS
            ) {
                return Err(PeerRpcError::new(
                    400,
                    "invalid_payload",
                    format!("Codex permission_mode '{trimmed}' is not permitted via remote RPC"),
                ));
            }
            Ok(normalized)
        }
        HarnessKind::Agy => {
            let normalized = crate::model::AgyModeOption::normalize_mode_id(trimmed);
            let catalog = crate::model::AgyModeOption::default_catalog();
            let Some(canonical) = catalog
                .iter()
                .find(|opt| opt.id.eq_ignore_ascii_case(&normalized))
                .map(|opt| opt.id.clone())
            else {
                return Err(PeerRpcError::new(
                    400,
                    "invalid_payload",
                    format!("unsupported agy permission_mode '{trimmed}'"),
                ));
            };
            if is_new_thread && !crate::model::AgyModeOption::is_safe_initial_mode_id(&canonical) {
                return Err(PeerRpcError::new(
                    400,
                    "invalid_payload",
                    format!("agy permission_mode '{canonical}' is not allowed before ACP confirmation on create_thread"),
                ));
            }
            Ok(canonical)
        }
        h if h.is_acp() => {
            if crate::model::AgyModeOption::is_dangerously_skip_permissions_mode_id(trimmed) {
                return Err(PeerRpcError::new(
                    400,
                    "invalid_payload",
                    format!(
                        "{} does not support agy-exclusive dangerously-skip-permissions mode",
                        h.label()
                    ),
                ));
            }
            let catalog = crate::model::acp_mode_catalog(h);
            let Some(canonical) = catalog
                .iter()
                .find(|opt| opt.id.eq_ignore_ascii_case(trimmed))
                .map(|opt| opt.id.clone())
            else {
                return Err(PeerRpcError::new(
                    400,
                    "invalid_payload",
                    format!("unsupported {} permission_mode '{trimmed}'", h.label()),
                ));
            };
            Ok(canonical)
        }
        other => Err(PeerRpcError::new(
            400,
            "invalid_payload",
            format!("{} does not support permission_mode", other.label()),
        )),
    }
}

/// Normalizes incoming Peer RPC `ThreadReference` entries from the receiving host's perspective
/// (`WO-210`): references pointing to `local_host_id` become local references (preserving
/// `pinned_item_seq`) so the host harness reads them locally instead of dialing itself.
fn normalize_incoming_peer_references(
    references: Vec<ThreadReference>,
    local_host_id: &str,
) -> Vec<ThreadReference> {
    let local = local_host_id.trim();
    if local.is_empty() {
        return references;
    }
    references
        .into_iter()
        .map(|r| {
            if r.host_id.as_deref().map(str::trim) == Some(local) {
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

pub(super) async fn connect_peer_and_report_transport(
    connector: &PeerMtlsConnector,
    target: &PeerDialTarget,
    _peer_shared: &Arc<PeerRuntimeShared>,
    async_result_tx: &Sender<WorkerAsyncResult>,
) -> Result<PeerRpcClient, PeerRpcError> {
    let connected = connect_peer_with_fallback(connector, target).await?;
    let _ = async_result_tx.send(WorkerAsyncResult::PeerTransportObserved {
        host_id: target.host_id.clone(),
        transport: connected.transport,
    });
    Ok(connected.client)
}

const PAIR_ENROLLMENT_OVERALL_TIMEOUT: Duration = Duration::from_secs(60);
const PEER_ONLINE_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

fn classify_outbound_trust_store_error(err: &StoreError) -> (&'static str, String) {
    let raw = err.to_string();
    if raw.contains("self_pairing_forbidden") {
        (
            "self_pairing_forbidden",
            "不能使用本机生成的配对码连接自己".to_string(),
        )
    } else if raw.contains("peer_fingerprint_mismatch") || raw.contains("peer_fingerprint_conflict")
    {
        (
            "peer_fingerprint_conflict",
            "对方证书与已保存的信任记录不一致，已拒绝覆盖原信任".to_string(),
        )
    } else if raw.contains("peer_revoked") {
        (
            "peer_revoked",
            "该远程主机已被本机吊销，请先在已配对设备列表中恢复信任后再配对".to_string(),
        )
    } else {
        ("store_error", format!("本地信任校验失败：{raw}"))
    }
}

pub(super) fn classify_peer_invite_redeem_error(
    err: &PeerInviteRedeemError,
) -> (&'static str, String, bool) {
    match err {
        PeerInviteRedeemError::InvalidInput(msg) => (
            "invalid_input",
            format!("配对请求参数无效：{msg}"),
            false,
        ),
        PeerInviteRedeemError::TrustRejected(msg) => {
            if msg.contains("401") || msg.contains("中继鉴权失败") {
                (
                    "relay_auth_failed",
                    "中继鉴权失败，请导入对应的 Relay 连接链接或检查 Token".to_string(),
                    false,
                )
            } else {
                (
                    "cert_fingerprint_mismatch",
                    "对方证书指纹与配对码不一致，已终止连接".to_string(),
                    false,
                )
            }
        }
        PeerInviteRedeemError::PreSendTransport(msg) => {
            if msg.contains("sb-pair/1 transport failed during handshake") {
                (
                    "handshake_rejected_or_unreachable",
                    "无法完成配对握手：邀请可能已失效、已取消，或对方主机暂不可达，请确认后重试"
                        .to_string(),
                    false,
                )
            } else {
                (
                    "host_unreachable",
                    "无法连接对方主机，请检查对方设备访问、网络连通性与中继状态".to_string(),
                    false,
                )
            }
        }
        PeerInviteRedeemError::PostSendUnknown(_) => (
            "redeem_outcome_uncertain",
            "兑换请求已发送但未收到对方确认，对方可能已接受本次配对。为避免重复消费已停止重试，请确认对方设备列表或重新生成配对码"
                .to_string(),
            true,
        ),
    }
}

pub(super) fn classify_redeem_validation_error(
    err: &PeerInviteRedeemValidationError,
) -> (String, String) {
    match err {
        PeerInviteRedeemValidationError::GrantDigestMismatch => (
            "grant_digest_mismatch".to_string(),
            "对方返回的授权摘要与配对码不一致，已停止配对；如对方已消耗本次邀请，请让对方重新签发"
                .to_string(),
        ),
        PeerInviteRedeemValidationError::InvalidGrantVersion => (
            "invalid_grant_version".to_string(),
            "对方返回的授权版本无效，已拒绝写入本地信任".to_string(),
        ),
        PeerInviteRedeemValidationError::IdentityMismatch(detail) => (
            "response_identity_mismatch".to_string(),
            format!("对方返回的配对身份校验失败（{detail}），已拒绝写入本地信任"),
        ),
        PeerInviteRedeemValidationError::RemoteRejected {
            error_code,
            message,
        } => {
            let friendly = match error_code.as_str() {
                "invite_expired" => "配对码已过期，请向对方重新获取".to_string(),
                "invite_cancelled" | "invite_already_redeemed" | "invite_not_found" => {
                    "邀请已失效或已兑换，请向对方重新生成".to_string()
                }
                "secret_mismatch" => {
                    "配对码校验失败，请确认粘贴完整后重试".to_string()
                }
                "self_pairing_forbidden" => "不能使用本机生成的配对码连接自己".to_string(),
                "peer_revoked" => {
                    "对方主机已吊销本机信任，请联系对方恢复后再配对".to_string()
                }
                "peer_fingerprint_mismatch" | "peer_fingerprint_conflict" => {
                    "对方证书与已保存的信任记录不一致".to_string()
                }
                "grant_digest_mismatch" => {
                    "对方返回的授权摘要与配对码不一致，已停止配对".to_string()
                }
                "workspace_not_shared" => {
                    "对方已关闭部分授权工作区共享，请让对方重新生成配对码".to_string()
                }
                _ => format!("对方主机拒绝了本次配对（{error_code}）：{message}"),
            };
            (error_code.clone(), friendly)
        }
    }
}

fn format_probe_offline_error(err: &PeerRpcError) -> String {
    if err.message.contains("401") || err.message.contains("中继鉴权失败") {
        "中继鉴权失败，请导入对应的 Relay 连接链接或检查 Token".to_string()
    } else if err.code == "probe_timeout" {
        "配对已保存，暂时无法连接（探测超时），可点击刷新重试".to_string()
    } else {
        format!("配对已保存，暂时无法连接（{}），可点击刷新重试", err.message)
    }
}

impl CoreWorker {
    pub(super) fn abort_active_pairing_attempts(&mut self) {
        self.active_pairing_dedup_keys.clear();
        for (_, attempt) in self.active_pairing_attempts.drain() {
            attempt.task_handle.abort();
        }
    }

    pub(super) fn dispatch_consume_permissioned_pairing_code(
        &mut self,
        request_id: String,
        code: RedactedPairingCode,
        now: i64,
    ) {
        let request_id = {
            let trimmed = request_id.trim();
            if trimmed.is_empty() {
                self.next_notice_id("pairv2")
            } else {
                trimmed.to_string()
            }
        };

        if self.active_pairing_attempts.contains_key(&request_id) {
            self.emit(CoreEvent::PermissionedPairingFinished {
                request_id,
                invite_id: None,
                issuer_host_id: None,
                outcome: PermissionedPairingOutcome::Failed {
                    error_code: "duplicate_request".to_string(),
                    message: "该配对请求正在进行中，请勿重复提交".to_string(),
                    outcome_uncertain: false,
                },
            });
            return;
        }

        let invite = match crate::peer::decode_pairing_v2_code(code.as_str()) {
            Ok(payload) => payload,
            Err(err) => {
                self.emit(CoreEvent::PermissionedPairingFinished {
                    request_id,
                    invite_id: None,
                    issuer_host_id: None,
                    outcome: PermissionedPairingOutcome::Failed {
                        error_code: "invalid_pairing_code".to_string(),
                        message: format!("配对码格式无效：{err}"),
                        outcome_uncertain: false,
                    },
                });
                return;
            }
        };

        if now >= invite.expires_at_ms {
            self.emit(CoreEvent::PermissionedPairingFinished {
                request_id,
                invite_id: Some(invite.invite_id),
                issuer_host_id: Some(invite.issuer_host_id),
                outcome: PermissionedPairingOutcome::Failed {
                    error_code: "invite_expired".to_string(),
                    message: "配对码已过期，请向对方重新获取".to_string(),
                    outcome_uncertain: false,
                },
            });
            return;
        }

        let has_direct = !self.peer_disable_direct_for_test
            && invite.endpoints.iter().any(|e| !e.trim().is_empty());
        let has_relay = invite
            .relay_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        if !has_direct && !has_relay {
            self.emit(CoreEvent::PermissionedPairingFinished {
                request_id,
                invite_id: Some(invite.invite_id),
                issuer_host_id: Some(invite.issuer_host_id),
                outcome: PermissionedPairingOutcome::Failed {
                    error_code: "no_reachable_address".to_string(),
                    message: "配对码缺少可用连接地址（直连端点或中继地址），请让对方检查共享配置后重新生成"
                        .to_string(),
                    outcome_uncertain: false,
                },
            });
            return;
        }

        if let Err(err) = self.db.check_outbound_enrollment_trust(
            self.host_identity.host_id(),
            self.host_identity.cert_sha256(),
            &invite.issuer_host_id,
            &invite.issuer_fp,
        ) {
            let (error_code, message) = classify_outbound_trust_store_error(&err);
            self.emit(CoreEvent::PermissionedPairingFinished {
                request_id,
                invite_id: Some(invite.invite_id),
                issuer_host_id: Some(invite.issuer_host_id),
                outcome: PermissionedPairingOutcome::Failed {
                    error_code: error_code.to_string(),
                    message,
                    outcome_uncertain: false,
                },
            });
            return;
        }

        let dedup_key = (invite.issuer_host_id.clone(), invite.invite_id.clone());
        if self.active_pairing_dedup_keys.contains_key(&dedup_key) {
            self.emit(CoreEvent::PermissionedPairingFinished {
                request_id,
                invite_id: Some(invite.invite_id),
                issuer_host_id: Some(invite.issuer_host_id),
                outcome: PermissionedPairingOutcome::Failed {
                    error_code: "duplicate_in_flight".to_string(),
                    message: "该邀请码正在配对中，请等待当前连接完成".to_string(),
                    outcome_uncertain: false,
                },
            });
            return;
        }

        let device_name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.host_identity.host_id().to_string());

        let relay_token = crate::peer::relay_token_for_target_url(
            self.peer_relay_url.as_deref(),
            self.peer_relay_token.as_deref(),
            invite.relay_url.as_deref(),
        );

        let request_sent = Arc::new(AtomicBool::new(false));
        let request_sent_task = Arc::clone(&request_sent);
        let identity = self.host_identity.clone();
        let invite_for_task = invite.clone();
        let relay_tls = self.peer_relay_tls.clone();
        let disable_direct = self.peer_disable_direct_for_test;
        let tx = self.async_result_tx.clone();
        let req_id_for_task = request_id.clone();

        let task_handle = self.peer_net.handle().spawn(async move {
            let result = match tokio::time::timeout(
                PAIR_ENROLLMENT_OVERALL_TIMEOUT,
                crate::peer::redeem_peer_invite_over_tls_detailed(
                    &identity,
                    &invite_for_task,
                    &device_name,
                    &relay_tls,
                    relay_token.as_deref(),
                    disable_direct,
                    Some(request_sent_task.as_ref()),
                ),
            )
            .await
            {
                Ok(inner) => inner,
                Err(_) => {
                    if request_sent_task.load(Ordering::Acquire) {
                        Err(PeerInviteRedeemError::PostSendUnknown(
                            "overall enrollment timeout elapsed after request send".into(),
                        ))
                    } else {
                        Err(PeerInviteRedeemError::PreSendTransport(
                            "overall enrollment timeout elapsed before request send".into(),
                        ))
                    }
                }
            };
            let _ = tx.send(WorkerAsyncResult::PeerInviteRedeemed {
                request_id: req_id_for_task,
                invite: invite_for_task,
                result,
            });
        });

        self.active_pairing_dedup_keys
            .insert(dedup_key.clone(), request_id.clone());
        self.active_pairing_attempts.insert(
            request_id.clone(),
            ActivePairingAttempt {
                request_id,
                issuer_host_id: invite.issuer_host_id,
                invite_id: invite.invite_id,
                dedup_key,
                request_sent,
                task_handle,
            },
        );
    }

    pub(super) fn handle_cancel_pairing_attempt(&mut self, request_id: &str) {
        let trimmed = request_id.trim();
        let Some(attempt) = self.active_pairing_attempts.remove(trimmed) else {
            return;
        };
        self.active_pairing_dedup_keys.remove(&attempt.dedup_key);
        let already_sent = attempt.request_sent.load(Ordering::Acquire);
        attempt.task_handle.abort();

        let message = if already_sent {
            "兑换请求已发送，取消等待不会回滚对方已提交的配对；如对方已接受，请刷新设备状态或向对方重新获取配对码"
                .to_string()
        } else {
            "已取消本次配对连接".to_string()
        };

        self.emit(CoreEvent::PermissionedPairingFinished {
            request_id: attempt.request_id,
            invite_id: Some(attempt.invite_id),
            issuer_host_id: Some(attempt.issuer_host_id),
            outcome: PermissionedPairingOutcome::Cancelled {
                request_already_sent: already_sent,
                message,
            },
        });
    }

    pub(super) fn finish_peer_invite_redeemed(
        &mut self,
        request_id: String,
        invite: PairingV2Payload,
        result: Result<(PeerInviteRedeemResponse, PeerTransportKind), PeerInviteRedeemError>,
        now: i64,
    ) {
        let Some(attempt) = self.active_pairing_attempts.remove(&request_id) else {
            // Cancelled or already finalized; discard late completion.
            return;
        };
        self.active_pairing_dedup_keys.remove(&attempt.dedup_key);

        let (resp, transport) = match result {
            Ok(pair) => pair,
            Err(err) => {
                let (error_code, message, outcome_uncertain) =
                    classify_peer_invite_redeem_error(&err);
                self.emit(CoreEvent::PermissionedPairingFinished {
                    request_id,
                    invite_id: Some(invite.invite_id),
                    issuer_host_id: Some(invite.issuer_host_id),
                    outcome: PermissionedPairingOutcome::Failed {
                        error_code: error_code.to_string(),
                        message,
                        outcome_uncertain,
                    },
                });
                return;
            }
        };

        let validated = match crate::peer::validate_peer_invite_redeem_response(
            &invite,
            &resp,
            self.host_identity.host_id(),
            self.host_identity.cert_sha256(),
        ) {
            Ok(v) => v,
            Err(err) => {
                let (error_code, message) = classify_redeem_validation_error(&err);
                self.emit(CoreEvent::PermissionedPairingFinished {
                    request_id,
                    invite_id: Some(invite.invite_id),
                    issuer_host_id: Some(invite.issuer_host_id),
                    outcome: PermissionedPairingOutcome::Failed {
                        error_code,
                        message,
                        outcome_uncertain: false,
                    },
                });
                return;
            }
        };

        let peer_record = PairedPeerRecord {
            host_id: validated.issuer_host_id.clone(),
            display_name: validated.issuer_name.clone(),
            cert_sha256: validated.issuer_fp.clone(),
            endpoints: invite.endpoints.clone(),
            relay_url: invite.relay_url.clone(),
            paired_at_ms: now,
            revoked: false,
            updated_at_ms: now,
        };

        let saved_peer = match self.db.upsert_enrolled_peer(
            self.host_identity.host_id(),
            self.host_identity.cert_sha256(),
            &peer_record,
        ) {
            Ok(saved) => saved,
            Err(err) => {
                let (error_code, detail) = classify_outbound_trust_store_error(&err);
                self.emit(CoreEvent::PermissionedPairingFinished {
                    request_id,
                    invite_id: Some(validated.invite_id),
                    issuer_host_id: Some(validated.issuer_host_id),
                    outcome: PermissionedPairingOutcome::Failed {
                        error_code: error_code.to_string(),
                        message: format!(
                            "对方已接受配对，但本机保存失败（{detail}）；请勿重复兑换同一配对码"
                        ),
                        outcome_uncertain: true,
                    },
                });
                return;
            }
        };

        if let Err(err) = self.peer_trust_store.sync_from_db(&self.db) {
            self.emit(CoreEvent::PermissionedPairingFinished {
                request_id,
                invite_id: Some(validated.invite_id),
                issuer_host_id: Some(saved_peer.host_id),
                outcome: PermissionedPairingOutcome::Failed {
                    error_code: "trust_store_sync_failed".to_string(),
                    message: format!("对方已接受配对，但刷新本机 mTLS 信任库失败（{err}）"),
                    outcome_uncertain: true,
                },
            });
            return;
        }

        let peers = self
            .db
            .list_paired_peers(true)
            .unwrap_or_else(|_| vec![saved_peer.clone()]);

        self.emit(CoreEvent::PeerPaired {
            peer: saved_peer.clone(),
            peers,
        });
        if self
            .peer_shared
            .set_peer_active_transport(&saved_peer.host_id, transport)
        {
            self.emit(CoreEvent::PeerTransportUpdated {
                host_id: saved_peer.host_id.clone(),
                transport,
            });
        }
        self.emit(CoreEvent::PermissionedPairingFinished {
            request_id,
            invite_id: Some(validated.invite_id),
            issuer_host_id: Some(saved_peer.host_id.clone()),
            outcome: PermissionedPairingOutcome::Succeeded {
                peer: saved_peer.clone(),
                grant_version: validated.grant_version,
                transport,
            },
        });
        self.emit(CoreEvent::PeerHostStatusUpdated {
            host_id: saved_peer.host_id.clone(),
            status: PeerConnectionStatus::Reconnecting,
            last_error: None,
        });

        self.dispatch_probe_enrolled_peer(&saved_peer.host_id);
    }

    pub(super) fn dispatch_probe_enrolled_peer(&mut self, host_id: &str) {
        let host = host_id.trim().to_string();
        if host.is_empty() {
            return;
        }
        let dial_target = match self.peer_dial_target_for_host(&host) {
            Ok(target) => target,
            Err(err) => {
                self.emit(CoreEvent::PeerHostStatusUpdated {
                    host_id: host,
                    status: PeerConnectionStatus::Offline,
                    last_error: Some(format_probe_offline_error(&err)),
                });
                return;
            }
        };

        let capabilities_refresh_epoch = {
            let entry = self
                .capabilities_refresh_epoch
                .entry(host.clone())
                .or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let expected_host = host.clone();
        self.peer_net.handle().spawn(async move {
            let probe_res = match tokio::time::timeout(PEER_ONLINE_PROBE_TIMEOUT, async {
                let connected = connect_peer_with_fallback(&connector, &dial_target).await?;
                let transport = connected.transport;
                let client = connected.client;

                let ws_resp = client.list_shared_workspaces().await?;
                if ws_resp.host_id.trim() != expected_host {
                    return Err(PeerRpcError::new(
                        502,
                        "host_id_mismatch",
                        format!(
                            "remote host identity mismatch during probe: expected '{expected_host}', got '{}'",
                            ws_resp.host_id
                        ),
                    ));
                }

                let capabilities = client
                    .get_capabilities(&RemoteGetCapabilitiesParams {
                        shared_workspace_id: None,
                        refresh: false,
                    })
                    .await?;

                let threads_page = if capabilities.capabilities.allow_list_threads {
                    let params = ListRemoteThreadsParams {
                        shared_workspace_id: None,
                        search: None,
                        cursor: None,
                        limit: Some(20),
                        top_level_only: None,
                    };
                    match client.list_threads(&params).await {
                        Ok(resp) => Some(resp),
                        Err(err) if err.status_code == 403 && err.code == "permission_denied" => {
                            None
                        }
                        Err(err) => return Err(err),
                    }
                } else {
                    None
                };

                Ok(PeerHostProbeSuccess {
                    transport,
                    shared_workspaces: ws_resp.workspaces,
                    capabilities,
                    threads_page,
                })
            })
            .await
            {
                Ok(inner) => inner,
                Err(_) => Err(PeerRpcError::new(
                    504,
                    "probe_timeout",
                    "在线探测超时",
                )),
            };

            let _ = tx.send(WorkerAsyncResult::PeerHostProbed {
                host_id: host,
                capabilities_refresh_epoch,
                result: probe_res,
            });
        });
    }

    pub(super) fn finish_peer_host_probed(
        &mut self,
        host_id: String,
        capabilities_refresh_epoch: u64,
        result: Result<PeerHostProbeSuccess, PeerRpcError>,
    ) {
        let is_active = self
            .db
            .get_paired_peer(&host_id)
            .ok()
            .flatten()
            .is_some_and(|p| !p.revoked);
        if !is_active {
            return;
        }

        match result {
            Ok(probe) => {
                if self
                    .peer_shared
                    .set_peer_active_transport(&host_id, probe.transport)
                {
                    self.emit(CoreEvent::PeerTransportUpdated {
                        host_id: host_id.clone(),
                        transport: probe.transport,
                    });
                }

                let current_caps_epoch = self
                    .capabilities_refresh_epoch
                    .get(&host_id)
                    .copied()
                    .unwrap_or(0);
                if capabilities_refresh_epoch >= current_caps_epoch {
                    self.emit(CoreEvent::RemoteCapabilitiesLoaded {
                        capabilities: probe.capabilities,
                        refresh_epoch: capabilities_refresh_epoch,
                    });
                }

                if let Some(threads_resp) = probe.threads_page {
                    let resp_host_id = threads_resp.host_id;
                    let pending_interactions = threads_resp.pending_interactions;
                    let page = RemoteHostThreadsPage {
                        host_id: resp_host_id.clone(),
                        shared_workspace_id: None,
                        search: String::new(),
                        threads: threads_resp.threads,
                        next_cursor: threads_resp.next_cursor,
                        has_more: threads_resp.has_more,
                        is_append: false,
                        shared_workspaces: Some(probe.shared_workspaces),
                    };
                    self.remote_views.record_host_threads_page(page.clone());
                    self.emit(CoreEvent::RemoteHostThreadsLoaded(page));
                    self.emit(CoreEvent::RemoteHostPendingInteractionsSynced {
                        host_id: resp_host_id,
                        is_append: false,
                        pending_interactions,
                    });
                } else {
                    let _ = probe.shared_workspaces;
                }

                self.emit(CoreEvent::PeerHostStatusUpdated {
                    host_id: host_id.clone(),
                    status: PeerConnectionStatus::Online,
                    last_error: None,
                });
                self.ensure_remote_thread_index_subscription(&host_id);
            }
            Err(err) => {
                self.emit(CoreEvent::PeerHostStatusUpdated {
                    host_id,
                    status: PeerConnectionStatus::Offline,
                    last_error: Some(format_probe_offline_error(&err)),
                });
            }
        }
    }
}
