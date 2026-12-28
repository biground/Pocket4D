//! Host-level dual-route delegation resolution (`Execute` / `Review`), capability profile
//! definitions, two-hash idempotency intent hashing, and bounded workspace content fingerprinting
//! (`WO-160`).

use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ring::digest::{Context as DigestContext, SHA256};
use serde::{Deserialize, Serialize};

use crate::model::{HarnessDefaultConfig, HarnessKind, ThinkingLevel};
use crate::peer::sha256_hex;

/// Default timeout for background workspace content fingerprinting (10 seconds).
pub const WORKSPACE_FINGERPRINT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default upper bound on total hashed workspace diff / untracked file bytes (64 MiB).
pub const WORKSPACE_FINGERPRINT_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Delegation route kind chosen by caller (`--route execute|review`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationRouteKind {
    #[default]
    Execute,
    Review,
}

impl DelegationRouteKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Execute => "execute",
            Self::Review => "review",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "execute" | "exec" => Some(Self::Execute),
            "review" | "verify" => Some(Self::Review),
            _ => None,
        }
    }
}

/// Global/project setting controlling whether `--route review` requires manual human confirmation
/// or launches an independent strictly read-only Codex review session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationReviewMode {
    /// Human operator reviews directly; `--route review` returns 409 `review_requires_manual_confirmation`.
    #[default]
    Manual,
    /// Launches an independent read-only review session (Phase 1: Codex only, fail-closed for Pi/Agy).
    IndependentReadOnly,
}

impl DelegationReviewMode {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::IndependentReadOnly => "independent_read_only",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "manual" => Some(Self::Manual),
            "independent_read_only" | "independent" | "readonly" => Some(Self::IndependentReadOnly),
            _ => None,
        }
    }
}

/// Persisted thread-level security capability profile (`threads.capability_profile`).
///
/// Strictly overrides `threads.permission_mode` whenever set to `ReadOnlyReview`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityProfile {
    #[default]
    Standard,
    ReadOnlyReview,
}

impl CapabilityProfile {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::ReadOnlyReview => "readonly_review",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" => Some(Self::Standard),
            "readonly_review" => Some(Self::ReadOnlyReview),
            _ => None,
        }
    }

    pub const fn is_readonly_review(self) -> bool {
        matches!(self, Self::ReadOnlyReview)
    }
}

/// Optional target engine/model/thinking specification for one delegation route.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationRouteSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
}

impl DelegationRouteSpec {
    pub fn is_empty(&self) -> bool {
        self.harness.is_none()
            && self
                .model_id
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
            && self.thinking_level.is_none()
    }
}

/// Global delegation routing preferences stored in `app_preferences` (`PREF_DELEGATION_ROUTES_JSON`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalDelegationRoutes {
    #[serde(default)]
    pub execute: DelegationRouteSpec,
    #[serde(default)]
    pub review_mode: DelegationReviewMode,
    #[serde(default)]
    pub review: DelegationRouteSpec,
    #[serde(default)]
    pub require_distinct_review_model: bool,
}

/// Optional per-project delegation routing overrides stored in `project_context_profiles`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDelegationOverride {
    #[serde(default)]
    pub override_delegation_routes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execute: Option<DelegationRouteSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_mode: Option<DelegationReviewMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<DelegationRouteSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_distinct_review_model: Option<bool>,
}

/// Provenance layer that determined the resolved delegation target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationResolvedSource {
    Explicit,
    ProjectRoute,
    GlobalRoute,
    HarnessDefault,
}

impl DelegationResolvedSource {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::ProjectRoute => "project_route",
            Self::GlobalRoute => "global_route",
            Self::HarnessDefault => "harness_default",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "explicit" => Some(Self::Explicit),
            "project_route" => Some(Self::ProjectRoute),
            "global_route" => Some(Self::GlobalRoute),
            "harness_default" => Some(Self::HarnessDefault),
            _ => None,
        }
    }
}

/// Unresolved original caller intent used strictly to compute stable `intent_hash` BEFORE
/// resolving mutable project/global defaults (`T-24`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationIntent {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_host_id: Option<String>,
    pub route: DelegationRouteKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_harness: Option<HarnessKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_thinking_level: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_delegation_id: Option<String>,
    #[serde(default)]
    pub use_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_base_ref: Option<String>,
}

impl DelegationIntent {
    /// Computes the deterministic SHA-256 intent hash from caller-supplied fields ONLY.
    /// Mutating global/project default routes NEVER alters this hash, preserving idempotency
    /// for retries with the same `request_id`.
    pub fn compute_intent_hash(&self) -> String {
        let encoded = serde_json::to_vec(self).unwrap_or_default();
        sha256_hex(&encoded)
    }

    /// Returns `true` when this intent carries only pre-v23 legacy `execute` semantics
    /// (safe for strict v22 idempotency deduplication when `intent_hash IS NULL`).
    pub fn is_pure_legacy_execute(&self) -> bool {
        self.route == DelegationRouteKind::Execute
            && self.brief_id.is_none()
            && self.execution_delegation_id.is_none()
    }
}

/// Frozen immutable execution snapshot stored on `delegation_requests.resolved_execution_snapshot_json`
/// and consumed uniformly by both local dispatch and remote `RemoteDelegateStartParams`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedExecutionSnapshot {
    pub route_kind: DelegationRouteKind,
    pub resolved_source: DelegationResolvedSource,
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
    pub capability_profile: CapabilityProfile,
    /// `true` when strict read-only isolation was requested (`route_kind == Review`).
    /// Note: `read_only_enforced` is NEVER set here; it is only flipped to `true` after
    /// Codex `thread/start` returns verifiable `sandbox == readOnly && approvalPolicy == never`.
    pub read_only_requested: bool,
    pub require_distinct_model: bool,
    pub effective_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_delegation_id: Option<String>,
    #[serde(default)]
    pub use_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_base_ref: Option<String>,
}

/// Structured fail-closed errors returned by [`resolve_delegation_route`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteResolveError {
    /// Review mode is `Manual`; automatic review delegation is disallowed (409).
    ReviewRequiresManualConfirmation,
    /// Selected review harness does not provide provable read-only isolation in Phase 1 (400).
    ReadOnlyUnsupportedForHarness(HarnessKind),
    /// `--route review` cannot create a separate worktree; it must inspect the execution cwd (400).
    ReviewCannotCreateWorktree,
    /// Caller supplied neither prompt nor brief_id (400).
    MissingPromptAndBrief,
    /// A locked explicit/route model ID is not present in the harness's available model catalog (409).
    LockedModelUnavailable {
        harness: HarnessKind,
        model_id: String,
    },
}

impl RouteResolveError {
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::ReviewRequiresManualConfirmation => 409,
            Self::ReadOnlyUnsupportedForHarness(_) => 400,
            Self::ReviewCannotCreateWorktree => 400,
            Self::MissingPromptAndBrief => 400,
            Self::LockedModelUnavailable { .. } => 409,
        }
    }

    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::ReviewRequiresManualConfirmation => "review_requires_manual_confirmation",
            Self::ReadOnlyUnsupportedForHarness(_) => "readonly_unsupported_for_harness",
            Self::ReviewCannotCreateWorktree => "review_cannot_create_worktree",
            Self::MissingPromptAndBrief => "invalid_arguments",
            Self::LockedModelUnavailable { .. } => "locked_model_unavailable",
        }
    }
}

impl fmt::Display for RouteResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReviewRequiresManualConfirmation => write!(
                f,
                "当前验收模式为「本人确认」，已拒绝自动派发独立验收会话；请在设置中切换为「独立只读会话」或由本人直接确认"
            ),
            Self::ReadOnlyUnsupportedForHarness(h) => write!(
                f,
                "引擎 {} 暂不支持不可升级的强只读沙箱隔离，一期独立只读验收仅支持 Codex",
                h.label()
            ),
            Self::ReviewCannotCreateWorktree => write!(
                f,
                "独立验收路线（--route review）禁止传入 --worktree，必须直接检验执行会话的真实工作目录"
            ),
            Self::MissingPromptAndBrief => write!(
                f,
                "delegate start 至少需要提供 --prompt 或 --brief 其中之一"
            ),
            Self::LockedModelUnavailable { harness, model_id } => write!(
                f,
                "已锁定模型 '{model_id}' 在引擎 {} 当前可用模型列表中不存在（fail-closed 已拒绝降级）",
                harness.label()
            ),
        }
    }
}

impl std::error::Error for RouteResolveError {}

fn clean_opt(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolves a delegation intent according to strict precedence:
/// `Explicit > Project > Global > HarnessDefault`.
///
/// Guarantees (`T-13`):
/// - Cross-harness override at a higher layer clears lower-layer `model_id` and `thinking_level`.
/// - `Manual` review mode rejects `DelegationRouteKind::Review` (`409`).
/// - `IndependentReadOnly` rejects `Pi` and `Agy` fail-closed (`400`).
/// - When `available_models` is `Some(list)` and non-empty, a locked model missing from `list`
///   fails closed (`409`).
/// - Resolver NEVER marks `read_only_enforced = true`; only `read_only_requested` is set here.
#[allow(clippy::too_many_arguments)]
pub fn resolve_delegation_route(
    intent: &DelegationIntent,
    global_routes: &GlobalDelegationRoutes,
    project_override: Option<&ProjectDelegationOverride>,
    harness_defaults: &[(HarnessKind, HarnessDefaultConfig)],
    fallback_harness: HarnessKind,
    available_models_for_harness: Option<&[String]>,
    effective_prompt: String,
) -> Result<ResolvedExecutionSnapshot, RouteResolveError> {
    if effective_prompt.trim().is_empty() && intent.brief_id.is_none() {
        return Err(RouteResolveError::MissingPromptAndBrief);
    }

    let use_project = project_override.is_some_and(|o| o.override_delegation_routes);

    if intent.route == DelegationRouteKind::Review {
        if intent.use_worktree
            || intent.worktree_branch.is_some()
            || intent.worktree_base_ref.is_some()
        {
            return Err(RouteResolveError::ReviewCannotCreateWorktree);
        }
        let review_mode = if use_project {
            project_override
                .and_then(|o| o.review_mode)
                .unwrap_or(global_routes.review_mode)
        } else {
            global_routes.review_mode
        };
        if review_mode == DelegationReviewMode::Manual {
            return Err(RouteResolveError::ReviewRequiresManualConfirmation);
        }
    }

    let global_spec = match intent.route {
        DelegationRouteKind::Execute => &global_routes.execute,
        DelegationRouteKind::Review => &global_routes.review,
    };
    let project_spec = if use_project {
        project_override.and_then(|o| match intent.route {
            DelegationRouteKind::Execute => o.execute.as_ref(),
            DelegationRouteKind::Review => o.review.as_ref(),
        })
    } else {
        None
    };

    let explicit_spec = DelegationRouteSpec {
        harness: intent.explicit_harness,
        model_id: clean_opt(intent.explicit_model_id.as_deref()),
        thinking_level: intent.explicit_thinking_level,
    };

    // Resolve harness and provenance layer strictly in order: Explicit > Project > Global > HarnessDefault.
    let (harness, mut source, mut model_id, mut thinking_level, mut model_is_locked) =
        if let Some(h) = explicit_spec.harness {
            let proj_same = project_spec.filter(|p| p.harness.is_none() || p.harness == Some(h));
            let glob_same = (global_spec.harness.is_none() || global_spec.harness == Some(h))
                .then_some(global_spec);
            let m = explicit_spec
                .model_id
                .clone()
                .or_else(|| proj_same.and_then(|p| clean_opt(p.model_id.as_deref())))
                .or_else(|| glob_same.and_then(|g| clean_opt(g.model_id.as_deref())));
            let t = explicit_spec
                .thinking_level
                .or_else(|| proj_same.and_then(|p| p.thinking_level))
                .or_else(|| glob_same.and_then(|g| g.thinking_level));
            let locked = explicit_spec.model_id.is_some()
                || proj_same.is_some_and(|p| clean_opt(p.model_id.as_deref()).is_some())
                || glob_same.is_some_and(|g| clean_opt(g.model_id.as_deref()).is_some());
            (h, DelegationResolvedSource::Explicit, m, t, locked)
        } else if let Some(p) = project_spec.filter(|p| !p.is_empty()) {
            let h = p
                .harness
                .or(global_spec.harness)
                .unwrap_or(if intent.route == DelegationRouteKind::Review {
                    HarnessKind::Codex
                } else {
                    fallback_harness
                });
            let glob_same = (global_spec.harness.is_none() || global_spec.harness == Some(h))
                .then_some(global_spec);
            let p_model = clean_opt(p.model_id.as_deref());
            let m = explicit_spec
                .model_id
                .clone()
                .or_else(|| p_model.clone())
                .or_else(|| {
                    if p.harness.is_some() && global_spec.harness != p.harness {
                        None
                    } else {
                        glob_same.and_then(|g| clean_opt(g.model_id.as_deref()))
                    }
                });
            let t = explicit_spec
                .thinking_level
                .or(p.thinking_level)
                .or_else(|| {
                    if p.harness.is_some() && global_spec.harness != p.harness {
                        None
                    } else {
                        glob_same.and_then(|g| g.thinking_level)
                    }
                });
            let src = if explicit_spec.model_id.is_some() || explicit_spec.thinking_level.is_some()
            {
                DelegationResolvedSource::Explicit
            } else {
                DelegationResolvedSource::ProjectRoute
            };
            let locked = m.is_some();
            (h, src, m, t, locked)
        } else if !global_spec.is_empty() {
            let h = global_spec.harness.unwrap_or(
                if intent.route == DelegationRouteKind::Review {
                    HarnessKind::Codex
                } else {
                    fallback_harness
                },
            );
            let m = explicit_spec
                .model_id
                .clone()
                .or_else(|| clean_opt(global_spec.model_id.as_deref()));
            let t = explicit_spec.thinking_level.or(global_spec.thinking_level);
            let src = if explicit_spec.model_id.is_some() || explicit_spec.thinking_level.is_some()
            {
                DelegationResolvedSource::Explicit
            } else {
                DelegationResolvedSource::GlobalRoute
            };
            let locked = m.is_some();
            (h, src, m, t, locked)
        } else {
            let h = if intent.route == DelegationRouteKind::Review {
                HarnessKind::Codex
            } else {
                fallback_harness
            };
            let src = if explicit_spec.model_id.is_some() || explicit_spec.thinking_level.is_some()
            {
                DelegationResolvedSource::Explicit
            } else {
                DelegationResolvedSource::HarnessDefault
            };
            let locked = explicit_spec.model_id.is_some();
            (
                h,
                src,
                explicit_spec.model_id.clone(),
                explicit_spec.thinking_level,
                locked,
            )
        };

    // Phase 1 hard boundary: only Codex supports provable read-only isolation for IndependentReadOnly.
    if intent.route == DelegationRouteKind::Review && harness != HarnessKind::Codex {
        return Err(RouteResolveError::ReadOnlyUnsupportedForHarness(harness));
    }

    // Fill missing model_id / thinking_level from per-harness defaults.
    if let Some((_, def)) = harness_defaults.iter().find(|(k, _)| *k == harness) {
        if model_id.is_none() {
            model_id = clean_opt(def.model_id.as_deref());
            if model_id.is_some() && source == DelegationResolvedSource::HarnessDefault {
                model_is_locked = false;
            }
        }
        if thinking_level.is_none() {
            thinking_level = def.thinking_level;
        }
    }

    // Fail-closed check for locked models when an available-model catalog is supplied.
    if model_is_locked
        && let Some(ref locked_model) = model_id
        && let Some(avail) = available_models_for_harness
        && !avail.is_empty()
        && !avail.iter().any(|m| m.eq_ignore_ascii_case(locked_model))
    {
        return Err(RouteResolveError::LockedModelUnavailable {
            harness,
            model_id: locked_model.clone(),
        });
    }

    if intent.explicit_harness.is_some()
        || explicit_spec.model_id.is_some()
        || explicit_spec.thinking_level.is_some()
    {
        source = DelegationResolvedSource::Explicit;
    }

    let require_distinct_model = if intent.route == DelegationRouteKind::Review {
        if use_project {
            project_override
                .and_then(|o| o.require_distinct_review_model)
                .unwrap_or(global_routes.require_distinct_review_model)
        } else {
            global_routes.require_distinct_review_model
        }
    } else {
        false
    };

    let (capability_profile, read_only_requested) = match intent.route {
        DelegationRouteKind::Execute => (CapabilityProfile::Standard, false),
        DelegationRouteKind::Review => (CapabilityProfile::ReadOnlyReview, true),
    };

    Ok(ResolvedExecutionSnapshot {
        route_kind: intent.route,
        resolved_source: source,
        harness,
        model_id,
        thinking_level,
        capability_profile,
        read_only_requested,
        require_distinct_model,
        effective_prompt,
        brief_id: intent.brief_id.clone(),
        execution_delegation_id: intent.execution_delegation_id.clone(),
        use_worktree: intent.use_worktree,
        worktree_branch: intent.worktree_branch.clone(),
        worktree_base_ref: intent.worktree_base_ref.clone(),
    })
}

fn spawn_hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn run_git_capture_bounded(
    cwd: &Path,
    args: &[&str],
    deadline: Instant,
    remaining_bytes: &mut usize,
) -> Result<Vec<u8>, String> {
    let mut child = spawn_hidden_command("git")
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("spawn git {:?}: {err}", args))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing git stdout pipe".to_string())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "missing git stderr pipe".to_string())?;

    let cap = (*remaining_bytes).saturating_add(1);
    let out_reader = std::thread::spawn(move || -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = stdout
                .read(&mut chunk)
                .map_err(|err| format!("read git stdout: {err}"))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > cap {
                return Err("workspace fingerprint exceeded maximum byte budget".to_string());
            }
        }
        Ok(buf)
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.take(4096).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("workspace content fingerprint timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                return Err(format!("wait git {:?}: {err}", args));
            }
        }
    };

    let bytes = out_reader
        .join()
        .map_err(|_| "git stdout reader thread panicked".to_string())??;
    let err_text = err_reader.join().unwrap_or_default();
    if !status.success() {
        return Err(format!(
            "git {:?} failed ({status}): {}",
            args,
            err_text.trim()
        ));
    }
    if bytes.len() > *remaining_bytes {
        return Err("workspace fingerprint exceeded maximum byte budget".to_string());
    }
    *remaining_bytes -= bytes.len();
    Ok(bytes)
}

fn hash_file_bounded(
    ctx: &mut DigestContext,
    rel_label: &str,
    path: &Path,
    deadline: Instant,
    remaining_bytes: &mut usize,
) -> Result<(), String> {
    if Instant::now() >= deadline {
        return Err("workspace content fingerprint timed out".to_string());
    }
    let meta = std::fs::symlink_metadata(path)
        .map_err(|err| format!("stat '{}': {err}", path.display()))?;
    ctx.update(b"\nFILE:");
    ctx.update(rel_label.as_bytes());
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path)
            .map_err(|err| format!("readlink '{}': {err}", path.display()))?;
        ctx.update(b":SYMLINK:");
        ctx.update(target.to_string_lossy().as_bytes());
        return Ok(());
    }
    if !meta.is_file() {
        ctx.update(b":NONFILE");
        return Ok(());
    }
    let mut f = std::fs::File::open(path)
        .map_err(|err| format!("open '{}': {err}", path.display()))?;
    ctx.update(b":DATA:");
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if Instant::now() >= deadline {
            return Err("workspace content fingerprint timed out".to_string());
        }
        let n = f
            .read(&mut chunk)
            .map_err(|err| format!("read '{}': {err}", path.display()))?;
        if n == 0 {
            break;
        }
        if n > *remaining_bytes {
            return Err("workspace fingerprint exceeded maximum byte budget".to_string());
        }
        *remaining_bytes -= n;
        ctx.update(&chunk[..n]);
    }
    Ok(())
}

fn collect_non_git_files_sorted(
    root: &Path,
    dir: &Path,
    deadline: Instant,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    if Instant::now() >= deadline {
        return Err("workspace content fingerprint timed out".to_string());
    }
    let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(dir)
        .map_err(|err| format!("read_dir '{}': {err}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("iterate '{}': {err}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|err| format!("stat '{}': {err}", path.display()))?;
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if meta.file_type().is_symlink() || meta.is_file() {
            out.push((rel, path));
            if out.len() > 50_000 {
                return Err("workspace fingerprint exceeded max file count (50000)".to_string());
            }
        } else if meta.is_dir() {
            collect_non_git_files_sorted(root, &path, deadline, out)?;
        }
    }
    Ok(())
}

/// Computes a deterministic SHA-256 content fingerprint of `cwd` with strict `timeout` and
/// `max_bytes` caps (meant to run on a dedicated background thread, never blocking CoreWorker).
///
/// - For Git repositories/worktrees: hashes `HEAD` commit + staged binary diff + unstaged binary
///   diff + sorted untracked non-ignored files' contents.
/// - For non-Git directories: hashes the sorted recursive file tree (excluding `.git`).
/// - Never returns a dummy/constant empty hash on failure; returns `Err` so verification falls
///   safely to `unchecked`.
pub fn compute_workspace_content_fingerprint(
    cwd: &Path,
    timeout: Duration,
    max_bytes: usize,
) -> Result<String, String> {
    if !cwd.is_dir() {
        return Err(format!(
            "execution workspace directory '{}' does not exist or is not a directory",
            cwd.display()
        ));
    }
    let deadline = Instant::now() + timeout;
    let mut remaining_bytes = max_bytes.max(1);
    let mut ctx = DigestContext::new(&SHA256);

    let is_git = run_git_capture_bounded(
        cwd,
        &["rev-parse", "--is-inside-work-tree"],
        deadline,
        &mut remaining_bytes,
    )
    .ok()
    .is_some_and(|out| String::from_utf8_lossy(&out).trim() == "true");

    if is_git {
        ctx.update(b"p4d-fp-v1:git\nHEAD:");
        // HEAD may be unborn on a brand-new repo; capture either commit SHA or explicit unborn marker.
        match run_git_capture_bounded(cwd, &["rev-parse", "HEAD"], deadline, &mut remaining_bytes) {
            Ok(head) => ctx.update(head.trim_ascii()),
            Err(_) => ctx.update(b"UNBORN"),
        }

        ctx.update(b"\nSTAGED:");
        let staged = run_git_capture_bounded(
            cwd,
            &["diff", "--cached", "--binary", "--no-ext-diff"],
            deadline,
            &mut remaining_bytes,
        )?;
        ctx.update(&staged);

        ctx.update(b"\nUNSTAGED:");
        let unstaged = run_git_capture_bounded(
            cwd,
            &["diff", "--binary", "--no-ext-diff"],
            deadline,
            &mut remaining_bytes,
        )?;
        ctx.update(&unstaged);

        ctx.update(b"\nUNTRACKED:");
        let untracked_raw = run_git_capture_bounded(
            cwd,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            deadline,
            &mut remaining_bytes,
        )?;
        let mut untracked: Vec<String> = untracked_raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        untracked.sort();
        for rel in untracked {
            let full = cwd.join(&rel);
            hash_file_bounded(&mut ctx, &rel, &full, deadline, &mut remaining_bytes)?;
        }
    } else {
        ctx.update(b"p4d-fp-v1:fs\nROOT:");
        let mut files = Vec::new();
        collect_non_git_files_sorted(cwd, cwd, deadline, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (rel, full) in files {
            hash_file_bounded(&mut ctx, &rel, &full, deadline, &mut remaining_bytes)?;
        }
    }

    let digest = ctx.finish();
    let mut hex = String::with_capacity(digest.as_ref().len() * 2);
    for b in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}
