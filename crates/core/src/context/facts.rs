//! Durable pinned facts, effective context set hashing, and final-byte-budget rendering (`WO-160`).
//!
//! Hard invariants:
//! - The 4096 B dynamic context budget is measured against the **final rendered UTF-8 byte length**
//!   (including wrapper headers, policy deltas, and revocation notices).
//! - Active pinned fact verbatim text is **NEVER** silently truncated; adding/editing beyond the
//!   rendered budget returns `FactBlockRenderOutcome::Overflow` with exact overage bytes.
//! - Revocation operations are **NEVER** blocked by a full budget: if rendered revocations push
//!   an otherwise-fitting active set over `max_bytes`, revocation notices automatically compact to
//!   `[已撤销: id1, id2]` or evict oldest already-confirmed notices.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::context::proposals::{
    CONTEXT_APPROVAL_FIXED_RULE_TEXT, CONTEXT_APPROVAL_STOP_NOTICE_TEXT,
};
use crate::peer::sha256_hex;

/// Ownership scope of a durable pinned fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactScopeKind {
    Thread,
    Project,
}

impl FactScopeKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::Project => "project",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "thread" => Some(Self::Thread),
            "project" => Some(Self::Project),
            _ => None,
        }
    }
}

/// Semantic category of a pinned fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactKind {
    UserVerbatim,
    TaskConstraint,
    AcceptanceCriteria,
    ProgressCheckpoint,
}

impl FactKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::UserVerbatim => "user_verbatim",
            Self::TaskConstraint => "task_constraint",
            Self::AcceptanceCriteria => "acceptance_criteria",
            Self::ProgressCheckpoint => "progress_checkpoint",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user_verbatim" => Some(Self::UserVerbatim),
            "task_constraint" => Some(Self::TaskConstraint),
            "acceptance_criteria" => Some(Self::AcceptanceCriteria),
            "progress_checkpoint" => Some(Self::ProgressCheckpoint),
            _ => None,
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::UserVerbatim => "原话",
            Self::TaskConstraint => "约束",
            Self::AcceptanceCriteria => "验收标准",
            Self::ProgressCheckpoint => "进度检查点",
        }
    }
}

/// Lifecycle state of a pinned fact row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactStatus {
    Active,
    Superseded,
    Revoked,
}

impl FactStatus {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded => "superseded",
            Self::Revoked => "revoked",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Some(Self::Active),
            "superseded" => Some(Self::Superseded),
            "revoked" => Some(Self::Revoked),
            _ => None,
        }
    }
}

/// Persisted pinned fact row (`pinned_facts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedFact {
    pub fact_id: String,
    pub scope_kind: FactScopeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_key: Option<String>,
    #[serde(default)]
    pub content_seq: i64,
    pub revision: i64,
    pub fact_kind: FactKind,
    pub content: String,
    pub byte_len: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_item_seq: Option<i64>,
    pub status: FactStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by_fact_id: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Lightweight revocation marker emitted in dynamic context blocks so the model explicitly drops
/// revoked requirements without echoing their revoked body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokedFactNotice {
    pub fact_id: String,
    pub scope_kind: FactScopeKind,
    pub updated_at_ms: i64,
    /// `true` when an earlier delivery already confirmed this revocation; eligible for eviction
    /// first if the dynamic budget is tight.
    #[serde(default)]
    pub already_confirmed: bool,
}

fn default_guide_revision() -> i64 {
    1
}

/// Metadata-only credential usage guide projected dynamically (NEVER carries plaintext secret values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialGuideSummary {
    pub guide_id: String,
    pub alias: String,
    pub purpose: String,
    #[serde(default)]
    pub allowed_actions: Vec<String>,
    #[serde(default)]
    pub usage_hint: String,
    pub require_approval: bool,
    #[serde(default = "default_guide_revision")]
    pub revision: i64,
    #[serde(default)]
    pub content_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at_ms: Option<i64>,
}

/// Computed real-time effective dynamic context set for a single thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveContextSet {
    pub thread_id: String,
    pub project_id: String,
    pub thread_facts_revision: i64,
    pub project_facts_revision: i64,
    pub project_profile_revision: i64,
    /// Host-generated fixed approval rule active iff long-session optimization is enabled (`WO-164`).
    #[serde(default)]
    pub approval_rule_enabled: bool,
    /// Monotonic version of the active fixed approval rule (`0` when disabled).
    #[serde(default)]
    pub approval_rule_version: i64,
    /// One-shot stop notice emitted once after disabling long-session optimization (`WO-164`).
    #[serde(default)]
    pub approval_stop_notice: bool,
    pub active_facts: Vec<PinnedFact>,
    #[serde(default)]
    pub revoked_fact_notices: Vec<RevokedFactNotice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_conventions_delta: Option<String>,
    #[serde(default)]
    pub credential_guides: Vec<CredentialGuideSummary>,
    #[serde(default)]
    pub worktree_forbid_delta: Vec<String>,
    #[serde(default)]
    pub project_deleted_notice: bool,
    /// `true` when every previously active fact was revoked and `active_facts` is now empty
    /// while `thread_facts_revision > 0 || project_facts_revision > 0`.
    #[serde(default)]
    pub revoked_all: bool,
    /// Deterministic SHA-256 over the full effective set + monotonic revisions.
    pub effective_digest: String,
}

/// Cross-scope timeline merge for a single thread's visible project + thread facts (`WO-164` §5.8).
///
/// Guarantees:
/// - For any non-empty `topic_key`, project and thread facts compete strictly by their monotonic
///   journal timeline order `(content_seq, updated_at_ms, fact_id)` — at most ONE authoritative
///   version enters `active_facts`.
/// - `FactStatus::Revoked` rows participate as tombstones at their preserved `content_seq` so
///   revoking a newer override never resurrects an older contradictory fact from the other scope,
///   and revoking an already-shadowed older fact never clobbers a newer override.
/// - `FactStatus::Superseded` rows are ignored (replaced within their own scope).
/// - Legacy v23 facts with `topic_key == None` are retained independently when `Active`.
pub fn resolve_effective_facts(
    all_project_facts: &[PinnedFact],
    all_thread_facts: &[PinnedFact],
) -> Vec<PinnedFact> {
    let mut legacy_project: Vec<PinnedFact> = Vec::new();
    let mut legacy_thread: Vec<PinnedFact> = Vec::new();
    let mut latest_by_topic: BTreeMap<String, &PinnedFact> = BTreeMap::new();

    for fact in all_project_facts.iter().chain(all_thread_facts.iter()) {
        if fact.status == FactStatus::Superseded {
            continue;
        }
        match fact
            .topic_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            None => {
                if fact.status == FactStatus::Active {
                    match fact.scope_kind {
                        FactScopeKind::Project => legacy_project.push(fact.clone()),
                        FactScopeKind::Thread => legacy_thread.push(fact.clone()),
                    }
                }
            }
            Some(topic_key) => {
                let candidate_order = (fact.content_seq, fact.updated_at_ms, fact.fact_id.as_str());
                match latest_by_topic.get(topic_key) {
                    Some(existing) => {
                        let existing_order = (
                            existing.content_seq,
                            existing.updated_at_ms,
                            existing.fact_id.as_str(),
                        );
                        if candidate_order > existing_order {
                            latest_by_topic.insert(topic_key.to_string(), fact);
                        }
                    }
                    None => {
                        latest_by_topic.insert(topic_key.to_string(), fact);
                    }
                }
            }
        }
    }

    let mut project_winners = legacy_project;
    let mut thread_winners = legacy_thread;
    for winner in latest_by_topic.into_values() {
        if winner.status == FactStatus::Active {
            match winner.scope_kind {
                FactScopeKind::Project => project_winners.push(winner.clone()),
                FactScopeKind::Thread => thread_winners.push(winner.clone()),
            }
        }
    }
    project_winners.sort_by(|a, b| {
        a.created_at_ms
            .cmp(&b.created_at_ms)
            .then_with(|| a.fact_id.cmp(&b.fact_id))
    });
    thread_winners.sort_by(|a, b| {
        a.created_at_ms
            .cmp(&b.created_at_ms)
            .then_with(|| a.fact_id.cmp(&b.fact_id))
    });
    project_winners.extend(thread_winners);
    project_winners
}

impl EffectiveContextSet {
    /// Recomputes and populates `effective_digest` deterministically from all canonical fields.
    pub fn recompute_digest(&mut self) {
        #[derive(Serialize)]
        struct CanonicalDigestInput<'a> {
            thread_id: &'a str,
            project_id: &'a str,
            thread_facts_revision: i64,
            project_facts_revision: i64,
            project_profile_revision: i64,
            approval_rule_enabled: bool,
            approval_rule_version: i64,
            approval_stop_notice: bool,
            active_facts: Vec<(
                &'a str,
                &'static str,
                Option<&'a str>,
                i64,
                i64,
                &'static str,
                &'a str,
            )>,
            revoked_ids: Vec<&'a str>,
            project_conventions_delta: Option<&'a str>,
            credential_guides: Vec<(
                &'a str,
                &'a str,
                &'a [String],
                &'a str,
                bool,
                i64,
                i64,
                Option<i64>,
            )>,
            worktree_forbid_delta: &'a [String],
            project_deleted_notice: bool,
            revoked_all: bool,
        }

        let canonical = CanonicalDigestInput {
            thread_id: &self.thread_id,
            project_id: &self.project_id,
            thread_facts_revision: self.thread_facts_revision,
            project_facts_revision: self.project_facts_revision,
            project_profile_revision: self.project_profile_revision,
            approval_rule_enabled: self.approval_rule_enabled,
            approval_rule_version: self.approval_rule_version,
            approval_stop_notice: self.approval_stop_notice,
            active_facts: self
                .active_facts
                .iter()
                .map(|f| {
                    (
                        f.fact_id.as_str(),
                        f.scope_kind.code(),
                        f.topic_key.as_deref(),
                        f.content_seq,
                        f.revision,
                        f.fact_kind.code(),
                        f.content.as_str(),
                    )
                })
                .collect(),
            revoked_ids: self
                .revoked_fact_notices
                .iter()
                .map(|r| r.fact_id.as_str())
                .collect(),
            project_conventions_delta: self.project_conventions_delta.as_deref(),
            credential_guides: self
                .credential_guides
                .iter()
                .map(|g| {
                    (
                        g.alias.as_str(),
                        g.purpose.as_str(),
                        g.allowed_actions.as_slice(),
                        g.usage_hint.as_str(),
                        g.require_approval,
                        g.revision,
                        g.content_seq,
                        g.revoked_at_ms,
                    )
                })
                .collect(),
            worktree_forbid_delta: &self.worktree_forbid_delta,
            project_deleted_notice: self.project_deleted_notice,
            revoked_all: self.revoked_all,
        };
        let encoded = serde_json::to_vec(&canonical).unwrap_or_default();
        self.effective_digest = sha256_hex(&encoded);
    }

    pub fn active_fact_ids(&self) -> Vec<String> {
        self.active_facts.iter().map(|f| f.fact_id.clone()).collect()
    }

    /// Returns `true` when there is any active fact, fixed approval rule, policy delta, guide,
    /// or invalidation notice that must be communicated to the model.
    pub fn has_renderable_content(&self) -> bool {
        self.approval_rule_enabled
            || self.approval_stop_notice
            || !self.active_facts.is_empty()
            || !self.revoked_fact_notices.is_empty()
            || self.revoked_all
            || self.project_deleted_notice
            || self
                .project_conventions_delta
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || !self.credential_guides.is_empty()
            || !self.worktree_forbid_delta.is_empty()
    }
}

/// Outcome of rendering the dynamic context block under `max_bytes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactBlockRenderOutcome {
    /// No active facts or dynamic policy notices need rendering.
    Empty,
    /// Rendered cleanly within `max_bytes`.
    Rendered {
        text: String,
        byte_len: usize,
        fact_ids: Vec<String>,
    },
    /// Rendered UTF-8 bytes exceed `max_bytes`; caller MUST surface the error and NEVER truncate.
    Overflow {
        actual_bytes: usize,
        max_bytes: usize,
        over_by_bytes: usize,
    },
}

fn render_body(
    set: &EffectiveContextSet,
    revoked_mode: RevokedRenderMode<'_>,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    // 1. Host fixed approval rule (or one-shot disable notice) — highest priority (`WO-164` §4.3).
    if set.approval_rule_enabled {
        parts.push(CONTEXT_APPROVAL_FIXED_RULE_TEXT.to_string());
    } else if set.approval_stop_notice {
        parts.push(CONTEXT_APPROVAL_STOP_NOTICE_TEXT.to_string());
    }

    // 2. Project invalidation, conventions delta, and worktree policy delta.
    if set.project_deleted_notice {
        parts.push("[项目已移除，原项目约定与凭据指引已失效]".to_string());
    }

    if let Some(conv) = set
        .project_conventions_delta
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("### 项目约定更新\n{conv}"));
    }

    if !set.worktree_forbid_delta.is_empty() {
        let joined = set.worktree_forbid_delta.join(", ");
        parts.push(format!(
            "### Worktree 策略更新\n禁止在以下目录及其子目录创建 worktree: {joined}"
        ));
    }

    // 3. Current metadata-only credential usage guides.
    let active_guides: Vec<&CredentialGuideSummary> = set
        .credential_guides
        .iter()
        .filter(|g| g.revoked_at_ms.is_none())
        .collect();
    let revoked_guides: Vec<&CredentialGuideSummary> = set
        .credential_guides
        .iter()
        .filter(|g| g.revoked_at_ms.is_some())
        .collect();
    if !active_guides.is_empty() || !revoked_guides.is_empty() {
        let mut lines = Vec::new();
        lines.push("### 凭证用途指引（仅元数据，无明文密钥）".to_string());
        for g in active_guides {
            let approval = if g.require_approval {
                "需审批"
            } else {
                "无需额外审批"
            };
            let actions = if g.allowed_actions.is_empty() {
                String::new()
            } else {
                format!("；允许动作: {}", g.allowed_actions.join(", "))
            };
            let hint = if g.usage_hint.trim().is_empty() {
                String::new()
            } else {
                format!("；用法: {}", g.usage_hint.trim())
            };
            lines.push(format!(
                "- [{}|v{}] {}（{}）{}{}",
                g.alias, g.revision, g.purpose, approval, actions, hint
            ));
        }
        if !revoked_guides.is_empty() {
            let aliases: Vec<&str> = revoked_guides.iter().map(|g| g.alias.as_str()).collect();
            lines.push(format!("- [已撤销凭证指引: {}]", aliases.join(", ")));
        }
        parts.push(lines.join("\n"));
    }

    // 4. Merged authoritative active pinned facts (`WO-164` §5.8).
    if !set.active_facts.is_empty() {
        let mut lines = Vec::with_capacity(set.active_facts.len() + 1);
        lines.push(
            "### 必留事实（当前有效最新版本，同主题以本次为准，历史冲突不再适用）".to_string(),
        );
        for fact in &set.active_facts {
            let scope = match fact.scope_kind {
                FactScopeKind::Project => "项目",
                FactScopeKind::Thread => "会话",
            };
            if let Some(topic) = fact
                .topic_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
            {
                lines.push(format!(
                    "- [{} | {} | {} | v{}] {}",
                    topic,
                    scope,
                    fact.fact_kind.short_label(),
                    fact.revision,
                    fact.content
                ));
            } else {
                lines.push(format!(
                    "- [{}|{}|{}|v{}] {}",
                    fact.fact_id,
                    scope,
                    fact.fact_kind.short_label(),
                    fact.revision,
                    fact.content
                ));
            }
        }
        parts.push(lines.join("\n"));
    } else if set.revoked_all {
        parts.push("[必留事实已清空：此前钉住的必留事实均已撤销，不再约束本轮]".to_string());
    }

    // 5. Revocation notices.
    match revoked_mode {
        RevokedRenderMode::Full(notices) if !notices.is_empty() => {
            let ids: Vec<&str> = notices.iter().map(|n| n.fact_id.as_str()).collect();
            parts.push(format!(
                "[以下必留事实已撤销，不再适用: {}]",
                ids.join(", ")
            ));
        }
        RevokedRenderMode::Compact(notices) if !notices.is_empty() => {
            let ids: Vec<&str> = notices.iter().map(|n| n.fact_id.as_str()).collect();
            parts.push(format!("[已撤销: {}]", ids.join(", ")));
        }
        RevokedRenderMode::Omit | RevokedRenderMode::Full(_) | RevokedRenderMode::Compact(_) => {}
    }

    parts.join("\n\n")
}

enum RevokedRenderMode<'a> {
    Full(&'a [RevokedFactNotice]),
    Compact(&'a [RevokedFactNotice]),
    Omit,
}

/// Renders the dynamic context block and enforces `max_bytes` against final UTF-8 bytes.
///
/// Never truncates active `PinnedFact` text. If revocation notices alone cause an overflow,
/// compacts notices to `[已撤销: ...]` and evicts already-confirmed old notices first so
/// revocation never fails when the active set is at 4096 B.
pub fn render_dynamic_context_block(
    set: &EffectiveContextSet,
    max_bytes: usize,
) -> FactBlockRenderOutcome {
    if !set.has_renderable_content() {
        return FactBlockRenderOutcome::Empty;
    }

    let fact_ids = set.active_fact_ids();

    // 1. Try full rendering with all revocation notices.
    let full = render_body(set, RevokedRenderMode::Full(&set.revoked_fact_notices));
    if full.len() <= max_bytes {
        let byte_len = full.len();
        return FactBlockRenderOutcome::Rendered {
            text: full,
            byte_len,
            fact_ids,
        };
    }

    // 2. If there are revocation notices, try compacting them (`[已撤销: F1, F2]`).
    if !set.revoked_fact_notices.is_empty() {
        let compact_all = render_body(set, RevokedRenderMode::Compact(&set.revoked_fact_notices));
        if compact_all.len() <= max_bytes {
            let byte_len = compact_all.len();
            return FactBlockRenderOutcome::Rendered {
                text: compact_all,
                byte_len,
                fact_ids,
            };
        }

        // 3. Evict already-confirmed old revocation notices first, keeping unconfirmed ones.
        let unconfirmed: Vec<RevokedFactNotice> = set
            .revoked_fact_notices
            .iter()
            .filter(|n| !n.already_confirmed)
            .cloned()
            .collect();
        if !unconfirmed.is_empty() {
            let compact_unconfirmed = render_body(set, RevokedRenderMode::Compact(&unconfirmed));
            if compact_unconfirmed.len() <= max_bytes {
                let byte_len = compact_unconfirmed.len();
                return FactBlockRenderOutcome::Rendered {
                    text: compact_unconfirmed,
                    byte_len,
                    fact_ids,
                };
            }
            // Keep as many newest unconfirmed notices as fit.
            let mut newest = unconfirmed;
            newest.sort_by_key(|n| n.updated_at_ms);
            while !newest.is_empty() {
                newest.remove(0);
                let attempt = render_body(set, RevokedRenderMode::Compact(&newest));
                if attempt.len() <= max_bytes {
                    let byte_len = attempt.len();
                    return FactBlockRenderOutcome::Rendered {
                        text: attempt,
                        byte_len,
                        fact_ids,
                    };
                }
            }
        }

        // 4. Finally check if omitting revocation notices fits (active facts alone fit).
        let without_revoked = render_body(set, RevokedRenderMode::Omit);
        if without_revoked.len() <= max_bytes {
            let byte_len = without_revoked.len();
            return FactBlockRenderOutcome::Rendered {
                text: without_revoked,
                byte_len,
                fact_ids,
            };
        }
    }

    // Active facts themselves exceed max_bytes -> report exact overflow, NEVER silently truncate.
    let actual_bytes = render_body(set, RevokedRenderMode::Omit).len().max(full.len());
    FactBlockRenderOutcome::Overflow {
        actual_bytes,
        max_bytes,
        over_by_bytes: actual_bytes.saturating_sub(max_bytes),
    }
}
