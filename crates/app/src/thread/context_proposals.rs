//! Non-blocking in-thread context retention approval cards & archived fact/guide edit state
//! machines (`WO-164`).
//!
//! Strict UI & product invariants:
//! - Non-blocking: rendered inside the active thread dock above the composer without ever blocking
//!   composer input or running agent turns.
//! - Font gate (`wo_003`): every rendered text label, badge, button, input, and textarea in this
//!   module uses `wo164_ui_font_px(theme)` (`>= 15.0 px`).
//! - Optimistic concurrency: computes `ExpectedContextTarget` from the currently visible archived
//!   facts / credential guides and never silently overwrites a changed target.

use std::collections::BTreeMap;

use gpui::{
    Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, Pixels,
    SharedString, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit_assets::IconName;
use workbench_core::command::ThreadContextInspectorSnapshot;
use workbench_core::context::{
    ContextProposal, ContextProposalDecision, ContextProposalPayload, CredentialGuideSummary,
    ExpectedContextTarget, FactKind, FactScopeKind, PinnedFact, normalize_topic_key,
};
use workbench_core::model::HarnessKind;
use workbench_core::theme::MIN_FONT_SIZE_DIP;

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Hard minimum UI font size enforced by `wo_003` across all WO-164 surfaces (`>= 15.0 px`).
pub const WO164_MIN_UI_FONT_PX: f32 = MIN_FONT_SIZE_DIP;

/// Returns the effective WO-164 UI font size in pixels, guaranteed `>= 15.0 px`.
pub fn wo164_ui_font_px(theme: &GpuiTheme) -> Pixels {
    px(theme.typo.ui_size.max(WO164_MIN_UI_FONT_PX))
}

/// Pure GPUI-local transient UI mode for a single pending proposal card (`WO-164` §8.1).
/// Never persisted to SQLite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalCardUiMode {
    Collapsed,
    Expanded,
    Editing,
    Saving { operation_id: String },
}

/// Editable draft held while a user directly corrects a pending proposal card before approving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalCardDraft {
    pub proposal_id: String,
    pub proposal_seq: i64,
    pub original_merge_key: String,
    pub is_credential_guide: bool,
    pub scope: FactScopeKind,
    pub topic_key: String,
    pub fact_kind: FactKind,
    pub content: String,
    pub alias: String,
    pub purpose: String,
    pub allowed_actions_csv: String,
    pub usage_hint: String,
    pub require_approval: bool,
}

impl ProposalCardDraft {
    pub fn from_proposal(proposal: &ContextProposal) -> Self {
        match &proposal.payload {
            ContextProposalPayload::Fact {
                topic_key,
                fact_kind,
                content,
                suggested_scope,
            } => Self {
                proposal_id: proposal.proposal_id.clone(),
                proposal_seq: proposal.proposal_seq,
                original_merge_key: topic_key.clone(),
                is_credential_guide: false,
                scope: *suggested_scope,
                topic_key: topic_key.clone(),
                fact_kind: *fact_kind,
                content: content.clone(),
                alias: String::new(),
                purpose: String::new(),
                allowed_actions_csv: String::new(),
                usage_hint: String::new(),
                require_approval: true,
            },
            ContextProposalPayload::CredentialGuide {
                alias,
                purpose,
                allowed_actions,
                usage_hint,
                require_approval,
            } => Self {
                proposal_id: proposal.proposal_id.clone(),
                proposal_seq: proposal.proposal_seq,
                original_merge_key: alias.clone(),
                is_credential_guide: true,
                scope: FactScopeKind::Project,
                topic_key: String::new(),
                fact_kind: FactKind::TaskConstraint,
                content: String::new(),
                alias: alias.clone(),
                purpose: purpose.clone(),
                allowed_actions_csv: allowed_actions.join(", "),
                usage_hint: usage_hint.clone(),
                require_approval: *require_approval,
            },
        }
    }

    /// Resolves the [`ExpectedContextTarget`] currently visible in the user's inspector snapshot
    /// for the draft's final destination key and scope.
    pub fn resolve_expected_target(
        &self,
        active_facts: &[PinnedFact],
        guides: &[CredentialGuideSummary],
    ) -> ExpectedContextTarget {
        if self.is_credential_guide {
            let trimmed_alias = self.alias.trim();
            if let Some(existing) = guides
                .iter()
                .find(|g| g.revoked_at_ms.is_none() && g.alias == trimmed_alias)
            {
                return ExpectedContextTarget::Existing {
                    record_id: existing.guide_id.clone(),
                    revision: existing.revision,
                };
            }
            return ExpectedContextTarget::Missing;
        }

        let norm_key = normalize_topic_key(&self.topic_key).unwrap_or_default();
        if !norm_key.is_empty()
            && let Some(existing) = active_facts.iter().find(|f| {
                f.scope_kind == self.scope
                    && f.topic_key.as_deref() == Some(norm_key.as_str())
            })
        {
            return ExpectedContextTarget::Existing {
                record_id: existing.fact_id.clone(),
                revision: existing.revision,
            };
        }
        ExpectedContextTarget::Missing
    }

    /// Produces a concise human-readable preview of whether confirming this draft creates a new
    /// record or supersedes an existing archived record.
    pub fn conflict_preview_label(
        &self,
        active_facts: &[PinnedFact],
        guides: &[CredentialGuideSummary],
    ) -> String {
        match self.resolve_expected_target(active_facts, guides) {
            ExpectedContextTarget::Missing => {
                if self.is_credential_guide {
                    "目标预览：将新增项目凭证用途指引（v1）".to_string()
                } else {
                    let scope = match self.scope {
                        FactScopeKind::Thread => "会话",
                        FactScopeKind::Project => "项目",
                    };
                    format!("目标预览：将新增{scope}固定事实（v1）")
                }
            }
            ExpectedContextTarget::Existing {
                record_id,
                revision,
            } => {
                if self.is_credential_guide {
                    format!(
                        "目标预览：将原地更新现有凭证指引 {}（v{} → v{}）",
                        self.alias.trim(),
                        revision,
                        revision + 1
                    )
                } else {
                    let snippet = active_facts
                        .iter()
                        .find(|f| f.fact_id == record_id)
                        .map(|f| {
                            let mut s: String = f.content.chars().take(28).collect();
                            if f.content.chars().count() > 28 {
                                s.push('…');
                            }
                            s
                        })
                        .unwrap_or_default();
                    format!(
                        "目标预览：将替换同主题现有记录（v{} → v{}）：{}",
                        revision,
                        revision + 1,
                        snippet
                    )
                }
            }
        }
    }

    /// Converts the edited draft into the typed [`ContextProposalDecision`] sent to `CoreWorker`.
    pub fn to_decision(&self) -> ContextProposalDecision {
        if self.is_credential_guide {
            let allowed_actions: Vec<String> = self
                .allowed_actions_csv
                .split([',', '，'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            ContextProposalDecision::RegisterCredentialGuide {
                alias: self.alias.trim().to_string(),
                purpose: self.purpose.trim().to_string(),
                allowed_actions,
                usage_hint: self.usage_hint.trim().to_string(),
                require_approval: self.require_approval,
            }
        } else {
            ContextProposalDecision::KeepFact {
                scope: self.scope,
                topic_key: self.topic_key.trim().to_string(),
                fact_kind: self.fact_kind,
                content: self.content.trim().to_string(),
            }
        }
    }
}

/// Resolves the [`ExpectedContextTarget`] for quick-approving a proposal without entering edit mode.
pub fn resolve_quick_proposal_target(
    proposal: &ContextProposal,
    override_scope: Option<FactScopeKind>,
    active_facts: &[PinnedFact],
    guides: &[CredentialGuideSummary],
) -> ExpectedContextTarget {
    let mut draft = ProposalCardDraft::from_proposal(proposal);
    if let Some(scope) = override_scope {
        draft.scope = scope;
    }
    draft.resolve_expected_target(active_facts, guides)
}

/// Pure GPUI state machine governing all in-thread context approval cards for the active thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadProposalTrayState {
    pub tray_collapsed: bool,
    pub card_modes: BTreeMap<String, ProposalCardUiMode>,
    pub active_edit: Option<ProposalCardDraft>,
    pub card_errors: BTreeMap<String, String>,
    pub superseded_notice: Option<String>,
}

impl ThreadProposalTrayState {
    pub fn mode_for(&self, proposal_id: &str) -> ProposalCardUiMode {
        self.card_modes
            .get(proposal_id)
            .cloned()
            .unwrap_or(ProposalCardUiMode::Expanded)
    }

    pub fn toggle_tray_collapsed(&mut self) {
        self.tray_collapsed = !self.tray_collapsed;
    }

    pub fn toggle_card_expanded(&mut self, proposal_id: &str) {
        let next = match self.mode_for(proposal_id) {
            ProposalCardUiMode::Collapsed => ProposalCardUiMode::Expanded,
            ProposalCardUiMode::Expanded => ProposalCardUiMode::Collapsed,
            other => other,
        };
        self.card_modes.insert(proposal_id.to_string(), next);
    }

    pub fn begin_edit(&mut self, proposal: &ContextProposal) -> ProposalCardDraft {
        let draft = ProposalCardDraft::from_proposal(proposal);
        self.tray_collapsed = false;
        self.superseded_notice = None;
        self.card_errors.remove(&proposal.proposal_id);
        // If another card was in Editing mode, revert it to Expanded.
        for mode in self.card_modes.values_mut() {
            if *mode == ProposalCardUiMode::Editing {
                *mode = ProposalCardUiMode::Expanded;
            }
        }
        self.card_modes
            .insert(proposal.proposal_id.clone(), ProposalCardUiMode::Editing);
        self.active_edit = Some(draft.clone());
        draft
    }

    pub fn cancel_edit(&mut self) {
        if let Some(draft) = self.active_edit.take() {
            self.card_modes
                .insert(draft.proposal_id, ProposalCardUiMode::Expanded);
        }
    }

    pub fn mark_saving(&mut self, proposal_id: &str, operation_id: String) {
        self.card_errors.remove(proposal_id);
        self.card_modes.insert(
            proposal_id.to_string(),
            ProposalCardUiMode::Saving { operation_id },
        );
    }

    /// Processes a correlated [`workbench_core::command::CoreEvent::ContextMutationResult`].
    /// Returns `true` if `operation_id` matched a card in this tray.
    pub fn on_mutation_result(
        &mut self,
        operation_id: &str,
        ok: bool,
        message: Option<&str>,
    ) -> bool {
        let matched_pid = self.card_modes.iter().find_map(|(pid, mode)| match mode {
            ProposalCardUiMode::Saving {
                operation_id: saved_op,
            } if saved_op == operation_id => Some(pid.clone()),
            _ => None,
        });
        let Some(pid) = matched_pid else {
            return false;
        };
        if ok {
            self.card_modes.remove(&pid);
            self.card_errors.remove(&pid);
            if self
                .active_edit
                .as_ref()
                .is_some_and(|d| d.proposal_id == pid)
            {
                self.active_edit = None;
            }
        } else {
            let still_editing = self
                .active_edit
                .as_ref()
                .is_some_and(|d| d.proposal_id == pid);
            self.card_modes.insert(
                pid.clone(),
                if still_editing {
                    ProposalCardUiMode::Editing
                } else {
                    ProposalCardUiMode::Expanded
                },
            );
            self.card_errors.insert(
                pid,
                message
                    .unwrap_or("保存失败，请检查内容后重试")
                    .to_string(),
            );
        }
        true
    }

    /// Reconciles transient card states against a fresh authoritative
    /// [`ThreadContextInspectorSnapshot`] from `CoreWorker`.
    pub fn reconcile_with_snapshot(&mut self, snapshot: &ThreadContextInspectorSnapshot) {
        let live_ids: std::collections::HashSet<&str> = snapshot
            .pending_proposals
            .iter()
            .map(|p| p.proposal_id.as_str())
            .collect();
        self.card_modes
            .retain(|pid, _| live_ids.contains(pid.as_str()));
        self.card_errors
            .retain(|pid, _| live_ids.contains(pid.as_str()));

        if let Some(ref draft) = self.active_edit
            && !live_ids.contains(draft.proposal_id.as_str())
        {
            let replacement = snapshot.pending_proposals.iter().find(|p| {
                p.payload.merge_key() == draft.original_merge_key
                    && p.proposal_seq > draft.proposal_seq
            });
            if replacement.is_some() {
                self.superseded_notice = Some(format!(
                    "原待审卡片（{}）已被同主题新提议替代，已切换展示最新版本",
                    draft.original_merge_key
                ));
            }
            self.active_edit = None;
        }
    }
}

/// Transient GPUI state for editing an active archived `PinnedFact` in place (`WO-164` §7.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedFactEditState {
    pub fact_id: String,
    pub expected_revision: i64,
    pub scope_kind: FactScopeKind,
    pub topic_key: String,
    pub fact_kind: FactKind,
    pub content: String,
    pub saving_op_id: Option<String>,
    pub error_message: Option<String>,
}

impl ArchivedFactEditState {
    pub fn from_fact(fact: &PinnedFact) -> Self {
        Self {
            fact_id: fact.fact_id.clone(),
            expected_revision: fact.revision,
            scope_kind: fact.scope_kind,
            topic_key: fact.topic_key.clone().unwrap_or_default(),
            fact_kind: fact.fact_kind,
            content: fact.content.clone(),
            saving_op_id: None,
            error_message: None,
        }
    }

    pub fn mark_saving(&mut self, operation_id: String) {
        self.saving_op_id = Some(operation_id);
        self.error_message = None;
    }

    /// Returns `Some(true)` if the save succeeded and editor should close,
    /// `Some(false)` if the save failed (keeps editor open with inline error),
    /// or `None` if `operation_id` does not belong to this editor.
    pub fn on_mutation_result(
        &mut self,
        operation_id: &str,
        ok: bool,
        message: Option<&str>,
    ) -> Option<bool> {
        if self.saving_op_id.as_deref() != Some(operation_id) {
            return None;
        }
        self.saving_op_id = None;
        if ok {
            self.error_message = None;
            Some(true)
        } else {
            self.error_message = Some(
                message
                    .unwrap_or("保存固定事实失败，请刷新后重试")
                    .to_string(),
            );
            Some(false)
        }
    }
}

/// Transient GPUI state for editing an active archived `CredentialGuideSummary` in place (`WO-164`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedGuideEditState {
    pub guide_id: String,
    pub expected_revision: i64,
    pub project_id: String,
    pub alias: String,
    pub purpose: String,
    pub allowed_actions_csv: String,
    pub usage_hint: String,
    pub require_approval: bool,
    pub saving_op_id: Option<String>,
    pub error_message: Option<String>,
}

impl ArchivedGuideEditState {
    pub fn from_guide(project_id: impl Into<String>, guide: &CredentialGuideSummary) -> Self {
        Self {
            guide_id: guide.guide_id.clone(),
            expected_revision: guide.revision,
            project_id: project_id.into(),
            alias: guide.alias.clone(),
            purpose: guide.purpose.clone(),
            allowed_actions_csv: guide.allowed_actions.join(", "),
            usage_hint: guide.usage_hint.clone(),
            require_approval: guide.require_approval,
            saving_op_id: None,
            error_message: None,
        }
    }

    pub fn mark_saving(&mut self, operation_id: String) {
        self.saving_op_id = Some(operation_id);
        self.error_message = None;
    }

    pub fn on_mutation_result(
        &mut self,
        operation_id: &str,
        ok: bool,
        message: Option<&str>,
    ) -> Option<bool> {
        if self.saving_op_id.as_deref() != Some(operation_id) {
            return None;
        }
        self.saving_op_id = None;
        if ok {
            self.error_message = None;
            Some(true)
        } else {
            self.error_message = Some(
                message
                    .unwrap_or("保存凭证用途指引失败，请刷新后重试")
                    .to_string(),
            );
            Some(false)
        }
    }
}

/// Handles referencing the live GPUI `InputState` / `TextareaState` entities owned by
/// `WorkbenchShell` for inline editing of a pending proposal card.
pub struct ProposalEditorInputs<'a> {
    pub key_input: &'a Entity<InputState>,
    pub content_textarea: &'a Entity<TextareaState>,
    pub actions_input: &'a Entity<InputState>,
    pub hint_input: &'a Entity<InputState>,
}

/// Per-render GPUI global synchronizing the active local thread's approval tray state & editor
/// entity handles for `render_thread_sheet` without re-entrant shell borrows (`WO-164`).
#[derive(Clone)]
pub struct ActiveThreadProposalTrayGlobal {
    pub visible: bool,
    pub inspector: ThreadContextInspectorSnapshot,
    pub tray: ThreadProposalTrayState,
    pub key_input: Entity<InputState>,
    pub content_textarea: Entity<TextareaState>,
    pub actions_input: Entity<InputState>,
    pub hint_input: Entity<InputState>,
}

impl gpui::Global for ActiveThreadProposalTrayGlobal {}

/// Per-render GPUI global synchronizing the inline archived-fact editor state & entity handles
/// for `render_context_facts_popover_body` (`WO-164`).
#[derive(Clone)]
pub struct ArchivedFactEditorGlobal {
    pub active_edit: Option<ArchivedFactEditState>,
    pub topic_input: Entity<InputState>,
    pub content_textarea: Entity<TextareaState>,
}

impl gpui::Global for ArchivedFactEditorGlobal {}

const FACT_KIND_OPTIONS: [(FactKind, &str); 4] = [
    (FactKind::TaskConstraint, "约束"),
    (FactKind::UserVerbatim, "原话"),
    (FactKind::AcceptanceCriteria, "验收标准"),
    (FactKind::ProgressCheckpoint, "检查点"),
];

/// Renders the non-blocking in-thread context approval tray above the bottom composer dock
/// (`WO-164`). Returns `None` when there are no pending proposals and no Codex tool-upgrade notice.
pub fn render_context_proposal_tray(
    theme: &GpuiTheme,
    inspector: &ThreadContextInspectorSnapshot,
    tray: &ThreadProposalTrayState,
    inputs: ProposalEditorInputs<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> Option<gpui::AnyElement> {
    let show_codex_upgrade_banner = inspector.approval_rule_enabled
        && inspector.harness == HarnessKind::Codex
        && !inspector.context_proposal_tool_ready;
    let has_proposals = !inspector.pending_proposals.is_empty();
    if !show_codex_upgrade_banner && !has_proposals && tray.superseded_notice.is_none() {
        return None;
    }

    let font_px = wo164_ui_font_px(theme);
    let mut root = div()
        .id("wo164-context-proposal-tray")
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.));

    if show_codex_upgrade_banner {
        let tid_relay = inspector.thread_id.clone();
        root = root.child(
            div()
                .id("wo164-codex-tool-upgrade-banner")
                .p(px(12.))
                .rounded(theme.r_md)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.signal_pending)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(font_px)
                        .text_color(theme.signal_pending_ink)
                        .child("当前旧 Codex 原生会话尚未注册主动记忆审批工具，固定规则已启用；点击右侧无感换棒即可在不丢历史的前提下启用模型主动提议。"),
                )
                .child(
                    div()
                        .id("btn-wo164-codex-relay-enable-tool")
                        .h(px(32.))
                        .px(px(12.))
                        .rounded(theme.r_control)
                        .bg(theme.brand)
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.9))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.trigger_seamless_relay_for_thread(tid_relay.clone(), cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::RefreshCw.path())
                                .size(px(15.))
                                .text_color(theme.brand_fg),
                        )
                        .child(
                            div()
                                .text_size(font_px)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.brand_fg)
                                .child("换棒以启用主动审批"),
                        ),
                ),
        );
    }

    if let Some(ref notice) = tray.superseded_notice {
        root = root.child(
            div()
                .id("wo164-proposal-superseded-notice")
                .px(px(12.))
                .py(px(8.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line_strong)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(font_px)
                        .text_color(theme.text_muted)
                        .child(notice.clone()),
                )
                .child(
                    div()
                        .id("btn-wo164-dismiss-superseded-notice")
                        .h(px(28.))
                        .px(px(8.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dismiss_proposal_superseded_notice(cx);
                        }))
                        .child(
                            div()
                                .text_size(font_px)
                                .text_color(theme.text_muted)
                                .child("知道了"),
                        ),
                ),
        );
    }

    if has_proposals {
        let pending_count = inspector.pending_proposals.len();
        let tray_collapsed = tray.tray_collapsed;

        let mut container = div()
            .id("wo164-proposal-cards-box")
            .w_full()
            .p(px(12.))
            .rounded(theme.r_md)
            .bg(theme.floating)
            .border_1()
            .border_color(theme.line_strong)
            .shadow(theme.sh_floating.clone())
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                svg()
                                    .path(IconName::Sparkles.path())
                                    .size(px(16.))
                                    .text_color(theme.brand),
                            )
                            .child(
                                div()
                                    .text_size(font_px)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(format!("主动记忆待审（{pending_count} 条，非阻塞）")),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-wo164-toggle-proposal-tray")
                            .h(px(28.))
                            .px(px(10.))
                            .rounded(theme.r_chip)
                            .bg(theme.inset)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_proposal_tray_collapsed(cx);
                            }))
                            .child(
                                svg()
                                    .path(if tray_collapsed {
                                        IconName::ChevronDown.path()
                                    } else {
                                        IconName::ChevronUp.path()
                                    })
                                    .size(px(15.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(font_px)
                                    .text_color(theme.text_muted)
                                    .child(if tray_collapsed { "展开" } else { "收起" }),
                            ),
                    ),
            );

        if !tray_collapsed {
            for (idx, proposal) in inspector.pending_proposals.iter().enumerate() {
                let mode = tray.mode_for(&proposal.proposal_id);
                let err_msg = tray.card_errors.get(&proposal.proposal_id).cloned();
                let is_saving = matches!(mode, ProposalCardUiMode::Saving { .. });
                let is_editing = (mode == ProposalCardUiMode::Editing || is_saving)
                    && tray
                        .active_edit
                        .as_ref()
                        .is_some_and(|d| d.proposal_id == proposal.proposal_id);

                if is_editing && let Some(draft) = tray.active_edit.as_ref() {
                    container = container.child(render_editing_proposal_card(
                        theme,
                        idx,
                        inspector,
                        draft,
                        err_msg.as_deref(),
                        is_saving,
                        &inputs,
                        cx,
                    ));
                } else {
                    container = container.child(render_readonly_proposal_card(
                        theme,
                        idx,
                        inspector,
                        proposal,
                        mode == ProposalCardUiMode::Collapsed,
                        is_saving,
                        err_msg.as_deref(),
                        cx,
                    ));
                }
            }
        }

        root = root.child(container);
    }

    Some(root.into_any_element())
}

#[allow(clippy::too_many_arguments)]
fn render_readonly_proposal_card(
    theme: &GpuiTheme,
    idx: usize,
    inspector: &ThreadContextInspectorSnapshot,
    proposal: &ContextProposal,
    collapsed: bool,
    is_saving: bool,
    error_message: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let font_px = wo164_ui_font_px(theme);
    let pid_toggle = proposal.proposal_id.clone();
    let prop_for_edit = proposal.clone();
    let prop_for_ignore = proposal.clone();
    let draft_preview = ProposalCardDraft::from_proposal(proposal);
    let target_preview = draft_preview.conflict_preview_label(
        inspector.target_lookup_facts(),
        &inspector.credential_guides,
    );

    let (kind_badge, key_label, summary_body) = match &proposal.payload {
        ContextProposalPayload::Fact {
            topic_key,
            fact_kind,
            content,
            suggested_scope,
        } => {
            let scope_tag = match suggested_scope {
                FactScopeKind::Thread => "建议：会话事实",
                FactScopeKind::Project => "建议：项目事实",
            };
            (
                format!("固定事实 · {} · {}", fact_kind.short_label(), scope_tag),
                topic_key.clone(),
                content.clone(),
            )
        }
        ContextProposalPayload::CredentialGuide {
            alias,
            purpose,
            allowed_actions,
            usage_hint,
            ..
        } => {
            let mut body = format!("用途：{purpose}");
            if !allowed_actions.is_empty() {
                body.push_str(&format!("｜允许动作：{}", allowed_actions.join(", ")));
            }
            if !usage_hint.trim().is_empty() {
                body.push_str(&format!("｜指引：{}", usage_hint.trim()));
            }
            (
                "凭证用途指引（仅元数据 · 默认需审批）".to_string(),
                alias.clone(),
                body,
            )
        }
    };

    let is_cred = matches!(
        proposal.payload,
        ContextProposalPayload::CredentialGuide { .. }
    );
    let prop_for_thread = proposal.clone();
    let prop_for_project = proposal.clone();
    let prop_for_guide = proposal.clone();

    div()
        .id(SharedString::from(format!("wo164-proposal-card-{idx}")))
        .p(px(10.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .flex_wrap()
                        .child(
                            div()
                                .px(px(8.))
                                .py(px(2.))
                                .rounded(theme.r_chip)
                                .bg(theme.accent_soft)
                                .text_size(font_px)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.brand)
                                .child(key_label),
                        )
                        .child(
                            div()
                                .text_size(font_px)
                                .text_color(theme.text_muted)
                                .child(kind_badge),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("btn-wo164-card-fold-{idx}")))
                        .h(px(28.))
                        .px(px(8.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_proposal_card_expanded(pid_toggle.clone(), cx);
                        }))
                        .child(
                            div()
                                .text_size(font_px)
                                .text_color(theme.text_muted)
                                .child(if collapsed { "展开" } else { "折叠" }),
                        ),
                ),
        )
        .when(!collapsed, |card| {
            card.child(
                div()
                    .text_size(font_px)
                    .text_color(theme.text)
                    .child(summary_body),
            )
            .child(
                div()
                    .text_size(font_px)
                    .text_color(theme.text_muted)
                    .child(target_preview),
            )
            .when_some(error_message, |col, err| {
                col.child(
                    div()
                        .p(px(8.))
                        .rounded(theme.r_chip)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.signal_error)
                        .text_size(font_px)
                        .text_color(theme.signal_error_ink)
                        .child(err.to_string()),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .when(!is_cred, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!(
                                    "btn-wo164-approve-thread-{idx}"
                                )))
                                .h(px(32.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(theme.brand)
                                .when(!is_saving, |b| b.cursor_pointer().hover(|s| s.opacity(0.9)))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !is_saving {
                                        this.quick_approve_proposal_as_fact(
                                            prop_for_thread.clone(),
                                            FactScopeKind::Thread,
                                            cx,
                                        );
                                    }
                                }))
                                .child(
                                    svg()
                                        .path(IconName::Check.path())
                                        .size(px(15.))
                                        .text_color(theme.brand_fg),
                                )
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.brand_fg)
                                        .child(if is_saving { "保存中…" } else { "保留为会话事实" }),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "btn-wo164-approve-project-{idx}"
                                )))
                                .h(px(32.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line_strong)
                                .when(!is_saving, |b| b.cursor_pointer().hover(|s| s.bg(theme.hover)))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !is_saving {
                                        this.quick_approve_proposal_as_fact(
                                            prop_for_project.clone(),
                                            FactScopeKind::Project,
                                            cx,
                                        );
                                    }
                                }))
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .text_color(theme.text)
                                        .child("保留为项目事实"),
                                ),
                        )
                    })
                    .when(is_cred, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!(
                                    "btn-wo164-approve-guide-{idx}"
                                )))
                                .h(px(32.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(theme.brand)
                                .when(!is_saving, |b| b.cursor_pointer().hover(|s| s.opacity(0.9)))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !is_saving {
                                        this.quick_approve_proposal_as_credential_guide(
                                            prop_for_guide.clone(),
                                            cx,
                                        );
                                    }
                                }))
                                .child(
                                    svg()
                                        .path(IconName::ShieldCheck.path())
                                        .size(px(15.))
                                        .text_color(theme.brand_fg),
                                )
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.brand_fg)
                                        .child(if is_saving { "登记中…" } else { "登记为凭证指引" }),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-wo164-edit-proposal-{idx}")))
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
                            .when(!is_saving, |b| b.cursor_pointer().hover(|s| s.bg(theme.hover)))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if !is_saving {
                                    this.begin_edit_context_proposal(
                                        prop_for_edit.clone(),
                                        window,
                                        cx,
                                    );
                                }
                            }))
                            .child(
                                svg()
                                    .path(IconName::Pencil.path())
                                    .size(px(15.))
                                    .text_color(theme.text),
                            )
                            .child(
                                div()
                                    .text_size(font_px)
                                    .text_color(theme.text)
                                    .child("编辑纠正"),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-wo164-ignore-proposal-{idx}")))
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .when(!is_saving, |b| b.cursor_pointer().hover(|s| s.bg(theme.hover)))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !is_saving {
                                    this.ignore_context_proposal(prop_for_ignore.clone(), cx);
                                }
                            }))
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(15.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(font_px)
                                    .text_color(theme.text_muted)
                                    .child("忽略"),
                            ),
                    ),
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_editing_proposal_card(
    theme: &GpuiTheme,
    idx: usize,
    inspector: &ThreadContextInspectorSnapshot,
    draft: &ProposalCardDraft,
    error_message: Option<&str>,
    is_saving: bool,
    inputs: &ProposalEditorInputs<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let font_px = wo164_ui_font_px(theme);
    let target_preview = draft.conflict_preview_label(
        inspector.target_lookup_facts(),
        &inspector.credential_guides,
    );
    let is_cred = draft.is_credential_guide;
    let current_scope = draft.scope;
    let current_kind = draft.fact_kind;
    let require_approval = draft.require_approval;

    div()
        .id(SharedString::from(format!("wo164-proposal-editor-{idx}")))
        .p(px(12.))
        .rounded(theme.r_control)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.brand)
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(font_px)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("批准前人工直接纠正（自动过敏感扫描）"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-wo164-mode-fact-{idx}")))
                                .h(px(30.))
                                .px(px(10.))
                                .rounded(theme.r_chip)
                                .bg(if !is_cred {
                                    theme.accent_soft
                                } else {
                                    theme.inset
                                })
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_proposal_edit_is_credential_guide(false, window, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .text_color(if !is_cred {
                                            theme.brand
                                        } else {
                                            theme.text_muted
                                        })
                                        .child("存为固定事实"),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-wo164-mode-guide-{idx}")))
                                .h(px(30.))
                                .px(px(10.))
                                .rounded(theme.r_chip)
                                .bg(if is_cred {
                                    theme.accent_soft
                                } else {
                                    theme.inset
                                })
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_proposal_edit_is_credential_guide(true, window, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .text_color(if is_cred {
                                            theme.brand
                                        } else {
                                            theme.text_muted
                                        })
                                        .child("登记为凭证指引"),
                                ),
                        ),
                ),
        )
        .when(!is_cred, |col| {
            col.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-wo164-scope-thread-{idx}")))
                            .h(px(30.))
                            .px(px(10.))
                            .rounded(theme.r_chip)
                            .bg(if current_scope == FactScopeKind::Thread {
                                theme.accent_soft
                            } else {
                                theme.inset
                            })
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_proposal_edit_scope(FactScopeKind::Thread, cx);
                            }))
                            .child(
                                div()
                                    .text_size(font_px)
                                    .text_color(if current_scope == FactScopeKind::Thread {
                                        theme.brand
                                    } else {
                                        theme.text_muted
                                    })
                                    .child("会话事实"),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-wo164-scope-project-{idx}")))
                            .h(px(30.))
                            .px(px(10.))
                            .rounded(theme.r_chip)
                            .bg(if current_scope == FactScopeKind::Project {
                                theme.accent_soft
                            } else {
                                theme.inset
                            })
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_proposal_edit_scope(FactScopeKind::Project, cx);
                            }))
                            .child(
                                div()
                                    .text_size(font_px)
                                    .text_color(if current_scope == FactScopeKind::Project {
                                        theme.brand
                                    } else {
                                        theme.text_muted
                                    })
                                    .child("项目事实"),
                            ),
                    )
                    .children(FACT_KIND_OPTIONS.into_iter().enumerate().map(|(k_i, (k, lbl))| {
                        let active = current_kind == k;
                        div()
                            .id(SharedString::from(format!("btn-wo164-fkind-{idx}-{k_i}")))
                            .h(px(30.))
                            .px(px(8.))
                            .rounded(theme.r_chip)
                            .bg(if active {
                                theme.accent_soft
                            } else {
                                theme.inset
                            })
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_proposal_edit_fact_kind(k, cx);
                            }))
                            .child(
                                div()
                                    .text_size(font_px)
                                    .text_color(if active { theme.brand } else { theme.text_muted })
                                    .child(lbl),
                            )
                    })),
            )
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(font_px)
                        .text_color(theme.text_muted)
                        .child(if is_cred {
                            "凭证别名 alias（稳定复用，禁止明文密钥）"
                        } else {
                            "主题键 topic_key（同事件复用，例如 dev.api.port）"
                        }),
                )
                .child(Input::new(inputs.key_input).text_size(font_px)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(font_px)
                        .text_color(theme.text_muted)
                        .child(if is_cred {
                            "凭证用途说明 purpose"
                        } else {
                            "固定事实正文 content"
                        }),
                )
                .child(Textarea::new(inputs.content_textarea).text_size(font_px)),
        )
        .when(is_cred, |col| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(Input::new(inputs.actions_input).text_size(font_px))
                    .child(Input::new(inputs.hint_input).text_size(font_px))
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "btn-wo164-guide-approval-{idx}"
                            )))
                            .h(px(30.))
                            .px(px(10.))
                            .rounded(theme.r_chip)
                            .bg(if require_approval {
                                theme.accent_soft
                            } else {
                                theme.inset
                            })
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_proposal_edit_require_approval(cx);
                            }))
                            .child(
                                div()
                                    .text_size(font_px)
                                    .text_color(if require_approval {
                                        theme.brand
                                    } else {
                                        theme.text_muted
                                    })
                                    .child(if require_approval {
                                        "✓ 使用该凭证前需人工审批"
                                    } else {
                                        "使用该凭证免额外审批"
                                    }),
                            ),
                    ),
            )
        })
        .child(
            div()
                .text_size(font_px)
                .text_color(theme.text_muted)
                .child(target_preview),
        )
        .when_some(error_message, |col, err| {
            col.child(
                div()
                    .p(px(8.))
                    .rounded(theme.r_chip)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.signal_error)
                    .text_size(font_px)
                    .text_color(theme.signal_error_ink)
                    .child(err.to_string()),
            )
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .id(SharedString::from(format!("btn-wo164-commit-edit-{idx}")))
                        .h(px(34.))
                        .px(px(12.))
                        .rounded(theme.r_control)
                        .bg(theme.brand)
                        .when(!is_saving, |b| b.cursor_pointer().hover(|s| s.opacity(0.9)))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !is_saving {
                                this.commit_edited_context_proposal(cx);
                            }
                        }))
                        .child(
                            svg()
                                .path(IconName::Check.path())
                                .size(px(15.))
                                .text_color(theme.brand_fg),
                        )
                        .child(
                            div()
                                .text_size(font_px)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.brand_fg)
                                .child(if is_saving { "保存中…" } else { "确认纠正并批准" }),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("btn-wo164-cancel-edit-{idx}")))
                        .h(px(34.))
                        .px(px(12.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_edit_context_proposal(cx);
                        }))
                        .child(
                            div()
                                .text_size(font_px)
                                .text_color(theme.text)
                                .child("取消"),
                        ),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composer::{ComposerContextFactsState, ContextFactsPopoverTab};
    use workbench_core::context::ContextProposalStatus;
    use workbench_core::context::FactStatus;

    fn sample_fact(
        id: &str,
        scope: FactScopeKind,
        topic: Option<&str>,
        rev: i64,
        content: &str,
    ) -> PinnedFact {
        PinnedFact {
            fact_id: id.to_string(),
            scope_kind: scope,
            thread_id: (scope == FactScopeKind::Thread).then(|| "thr-1".to_string()),
            project_id: (scope == FactScopeKind::Project).then(|| "ws-1".to_string()),
            topic_key: topic.map(str::to_string),
            content_seq: rev * 10,
            revision: rev,
            fact_kind: FactKind::TaskConstraint,
            content: content.to_string(),
            byte_len: content.len(),
            source_item_id: None,
            source_item_seq: None,
            status: FactStatus::Active,
            superseded_by_fact_id: None,
            created_at_ms: 1000,
            updated_at_ms: 1000 + rev,
        }
    }

    fn sample_proposal(id: &str, seq: i64, topic: &str, content: &str) -> ContextProposal {
        ContextProposal {
            proposal_id: id.to_string(),
            thread_id: "thr-1".to_string(),
            project_id: "ws-1".to_string(),
            proposal_seq: seq,
            source_item_id: None,
            source_item_seq: None,
            payload: ContextProposalPayload::Fact {
                topic_key: topic.to_string(),
                fact_kind: FactKind::TaskConstraint,
                content: content.to_string(),
                suggested_scope: FactScopeKind::Thread,
            },
            status: ContextProposalStatus::Pending,
            created_at_ms: 2000 + seq,
        }
    }

    #[test]
    fn wo164_gpui_approval_card_state_machine_edit_supersede_and_font_gate() {
        // 1. Font gate invariant (`wo_003`): WO164 minimum UI font must be strictly >= 15.0 px.
        assert!(
            WO164_MIN_UI_FONT_PX >= 15.0,
            "WO-164 UI font minimum must satisfy wo_003 (>= 15px)"
        );

        let existing_v1 = sample_fact(
            "fact-port-1",
            FactScopeKind::Thread,
            Some("dev.api.port"),
            1,
            "开发端口为 8080",
        );
        let guide_v2 = CredentialGuideSummary {
            guide_id: "cg-1".to_string(),
            alias: "DEV_DEPLOY".to_string(),
            purpose: "开发环境发布".to_string(),
            allowed_actions: vec!["deploy".to_string()],
            usage_hint: "使用环境变量".to_string(),
            require_approval: true,
            revision: 2,
            content_seq: 20,
            revoked_at_ms: None,
        };
        let p1 = sample_proposal("cp-1", 101, "dev.api.port", "开发端口改为 8081");
        let p2 = sample_proposal("cp-2", 105, "dev.api.port", "开发端口改为 8082");

        let mut tray = ThreadProposalTrayState::default();
        assert_eq!(tray.mode_for("cp-1"), ProposalCardUiMode::Expanded);
        tray.toggle_card_expanded("cp-1");
        assert_eq!(tray.mode_for("cp-1"), ProposalCardUiMode::Collapsed);

        // 2. Begin editing `cp-1`, verify conflict target preview detects existing v1,
        //    switch scope to Project -> target becomes Missing, switch to credential guide -> Existing v2.
        let mut draft = tray.begin_edit(&p1);
        assert_eq!(tray.mode_for("cp-1"), ProposalCardUiMode::Editing);
        assert_eq!(
            draft.resolve_expected_target(std::slice::from_ref(&existing_v1), std::slice::from_ref(&guide_v2)),
            ExpectedContextTarget::Existing {
                record_id: "fact-port-1".to_string(),
                revision: 1,
            }
        );
        assert!(
            draft
                .conflict_preview_label(std::slice::from_ref(&existing_v1), std::slice::from_ref(&guide_v2))
                .contains("v1 → v2")
        );

        draft.scope = FactScopeKind::Project;
        assert_eq!(
            draft.resolve_expected_target(std::slice::from_ref(&existing_v1), std::slice::from_ref(&guide_v2)),
            ExpectedContextTarget::Missing
        );

        draft.is_credential_guide = true;
        draft.alias = "DEV_DEPLOY".to_string();
        assert_eq!(
            draft.resolve_expected_target(std::slice::from_ref(&existing_v1), std::slice::from_ref(&guide_v2)),
            ExpectedContextTarget::Existing {
                record_id: "cg-1".to_string(),
                revision: 2,
            }
        );

        // 3. Failed save returns card to Editing with error preserved; never drops draft silently.
        tray.mark_saving("cp-1", "op-1".to_string());
        assert_eq!(
            tray.mode_for("cp-1"),
            ProposalCardUiMode::Saving {
                operation_id: "op-1".to_string(),
            }
        );
        assert!(tray.on_mutation_result("op-1", false, Some("检测到疑似明文密钥")));
        assert_eq!(tray.mode_for("cp-1"), ProposalCardUiMode::Editing);
        assert_eq!(
            tray.card_errors.get("cp-1").map(String::as_str),
            Some("检测到疑似明文密钥")
        );

        // 4. Supersede while editing: incoming snapshot replaces cp-1 with cp-2 -> clears stale edit
        //    and surfaces superseded notice so user edits latest card cleanly.
        let mut snap = ThreadContextInspectorSnapshot::default();
        snap.thread_id = "thr-1".to_string();
        snap.approval_rule_enabled = true;
        snap.active_facts = vec![existing_v1.clone()];
        snap.pending_proposals = vec![p2.clone()];
        snap.credential_guides = vec![guide_v2.clone()];
        tray.reconcile_with_snapshot(&snap);
        assert!(tray.active_edit.is_none());
        assert!(
            tray.superseded_notice
                .as_deref()
                .is_some_and(|m| m.contains("dev.api.port"))
        );

        // 5. Archived fact & credential guide inline editors track saving + error + clean close.
        let mut fact_edit = ArchivedFactEditState::from_fact(&existing_v1);
        fact_edit.mark_saving("op-f1".to_string());
        assert_eq!(fact_edit.on_mutation_result("op-other", true, None), None);
        assert_eq!(
            fact_edit.on_mutation_result("op-f1", false, Some("revision_conflict")),
            Some(false)
        );
        assert_eq!(fact_edit.error_message.as_deref(), Some("revision_conflict"));
        fact_edit.mark_saving("op-f2".to_string());
        assert_eq!(fact_edit.on_mutation_result("op-f2", true, None), Some(true));

        let mut guide_edit = ArchivedGuideEditState::from_guide("ws-1", &guide_v2);
        guide_edit.mark_saving("op-g1".to_string());
        assert_eq!(guide_edit.on_mutation_result("op-g1", true, None), Some(true));

        // 6. Capsule label reflects pending proposal count while preserving WO-160 zero-pending format.
        let state_with_pending = ComposerContextFactsState {
            thread_id: Some("thr-1".to_string()),
            inspector: snap.clone(),
            active_tab: ContextFactsPopoverTab::PinnedFacts,
        };
        assert_eq!(
            state_with_pending.capsule_label(),
            "固定事实 1 · 待审 1 · 第 0 代"
        );
        snap.pending_proposals.clear();
        let state_no_pending = ComposerContextFactsState {
            thread_id: Some("thr-1".to_string()),
            inspector: snap,
            active_tab: ContextFactsPopoverTab::PinnedFacts,
        };
        assert_eq!(state_no_pending.capsule_label(), "固定事实 1 · 第 0 代");
    }

    #[test]
    fn wo164_ui_font_15px_source_gate_and_settings_event_forwarding() {
        use crate::settings::state::{
            SettingsEvent, SettingsSnapshot, filter_core_event_for_settings,
            should_forward_core_event,
        };
        use workbench_core::command::CoreEvent;
        use workbench_core::model::WorkbenchStore;
        use workbench_core::theme::ThemeMode;

        // 1. Verify `CoreEvent::ContextMutationResult` forwards to Settings window & updates state.
        let core_ev = CoreEvent::ContextMutationResult {
            operation_id: "op-ws-fact-1".to_string(),
            thread_id: None,
            project_id: Some("ws-1".to_string()),
            ok: false,
            error_code: Some("revision_conflict".to_string()),
            message: Some("已被修改至 v2".to_string()),
        };
        assert!(should_forward_core_event(&core_ev));
        let store = WorkbenchStore::with_demo_data();
        let forwarded = filter_core_event_for_settings(&core_ev, &store, ThemeMode::Dark)
            .expect("ContextMutationResult must forward to SettingsEvent");
        assert!(matches!(
            forwarded,
            SettingsEvent::ContextMutationResult {
                ref operation_id,
                ok: false,
                ..
            } if operation_id == "op-ws-fact-1"
        ));

        let mut snap = SettingsSnapshot::from_store(&store, ThemeMode::Dark);
        let apply_res = snap.apply_event(forwarded);
        assert!(apply_res.changed);
        assert_eq!(
            apply_res.context_mutation_result,
            Some(("op-ws-fact-1".to_string(), false, Some("已被修改至 v2".to_string())))
        );

        // 2. Source-level `wo_003` gate: `context_proposals.rs` production render code must NEVER
        //    use sub-15px text_size helpers (`caption`, `micro_label`, `ui_sm_size`).
        let src = include_str!("context_proposals.rs");
        let prod_src = src.split("#[cfg(test)]").next().unwrap_or(src);
        for forbidden in [
            ".fonts.caption()",
            ".fonts.micro_label()",
            ".typo.caption_size",
            ".typo.ui_sm_size",
            ".text_size(px(12",
            ".text_size(px(13",
            ".text_size(px(14",
        ] {
            assert!(
                !prod_src.contains(forbidden),
                "WO-164 approval card UI violates wo_003 >= 15px gate via `{forbidden}`"
            );
        }
    }

    #[test]
    fn wo164_gpui_shadowed_scope_target_resolution_and_preview() {
        // Thread fact F1 is shadowed in merged `active_facts` by newer same-topic Project fact F2,
        // but `scope_active_facts` retains both so approving a Thread proposal resolves F1 (not Missing).
        let f1_thread = sample_fact("f-thr-1", FactScopeKind::Thread, Some("deploy.port"), 1, "8080");
        let f2_project =
            sample_fact("f-proj-2", FactScopeKind::Project, Some("deploy.port"), 1, "9000");
        let prop_c = sample_proposal("cp-c", 30, "deploy.port", "8081");

        let mut snap = ThreadContextInspectorSnapshot::default();
        snap.active_facts = vec![f2_project.clone()];
        snap.scope_active_facts = vec![f2_project.clone(), f1_thread.clone()];

        assert_eq!(
            resolve_quick_proposal_target(
                &prop_c,
                Some(FactScopeKind::Thread),
                snap.target_lookup_facts(),
                &snap.credential_guides,
            ),
            ExpectedContextTarget::Existing {
                record_id: "f-thr-1".to_string(),
                revision: 1,
            }
        );
        let draft = ProposalCardDraft::from_proposal(&prop_c);
        assert_eq!(
            draft.resolve_expected_target(snap.target_lookup_facts(), &snap.credential_guides),
            ExpectedContextTarget::Existing {
                record_id: "f-thr-1".to_string(),
                revision: 1,
            }
        );
        assert!(
            draft
                .conflict_preview_label(snap.target_lookup_facts(), &snap.credential_guides)
                .contains("v1 → v2")
        );

        // Fallback check: when `scope_active_facts` is empty, `target_lookup_facts()` falls back to `active_facts`.
        let mut fallback_snap = ThreadContextInspectorSnapshot::default();
        fallback_snap.active_facts = vec![f1_thread];
        assert_eq!(
            draft.resolve_expected_target(
                fallback_snap.target_lookup_facts(),
                &fallback_snap.credential_guides,
            ),
            ExpectedContextTarget::Existing {
                record_id: "f-thr-1".to_string(),
                revision: 1,
            }
        );
    }
}
