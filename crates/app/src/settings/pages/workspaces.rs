use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, Textarea};
use gpui_kit_assets::IconName;
use workbench_core::context::{FactKind, MAX_PROJECT_CONVENTIONS_BYTES};
use workbench_core::model::{
    HarnessKind, WorkspaceProject, WorktreePolicy, is_uncategorized_workspace_id,
};
use workbench_core::theme::SignalPriority;

use crate::settings::SettingsWindow;
use crate::sidebar::peer_panel::small_copy_button;
use crate::theme::GpuiTheme;
use crate::thread::context_proposals::wo164_ui_font_px;

use super::{render_choice_pill, render_inspector_section, render_segmented_tray};

/// Canonical 3-tier Worktree policy options exposed inline on every ordinary workspace row (`WO-118`).
///
/// Strictly contains only `Allow` / `Prefer` / `Forbid` (no ask option).
pub const WORKSPACE_WORKTREE_POLICY_OPTIONS: [(WorktreePolicy, &str); 3] = [
    (WorktreePolicy::Allow, "允许"),
    (WorktreePolicy::Prefer, "优先"),
    (WorktreePolicy::Forbid, "禁用"),
];

const HARNESS_PREF_OPTIONS: [(Option<HarnessKind>, &str); 9] = [
    (None, "跟随全局"),
    (Some(HarnessKind::Codex), "Codex"),
    (Some(HarnessKind::Pi), "Pi"),
    (Some(HarnessKind::Agy), "agy"),
    (Some(HarnessKind::OpenCode), "OpenCode"),
    (Some(HarnessKind::QwenCode), "Qwen Code"),
    (Some(HarnessKind::Kilo), "Kilo"),
    (Some(HarnessKind::Omp), "OMP"),
    (Some(HarnessKind::Cline), "Cline"),
];

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let workspace_input = window_view.workspace_path_input();
    let has_path_input = !workspace_input.read(cx).value().trim().is_empty();
    let copied_key = window_view.copied_key();

    div()
        .flex()
        .flex_col()
        .gap(px(20.))
        .child(render_add_workspace_section(
            theme,
            workspace_input,
            has_path_input,
            snap.workspaces.len(),
            cx,
        ))
        .child(render_workspaces_list_section(
            theme,
            window_view,
            &snap.workspaces,
            snap.active_workspace_id.as_deref(),
            &snap.project_default_harnesses,
            &snap.shared_workspaces,
            copied_key,
            cx,
        ))
}

fn render_add_workspace_section(
    theme: &GpuiTheme,
    workspace_input: &gpui::Entity<gpui_component::input::InputState>,
    has_path_input: bool,
    total_count: usize,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let desc = format!("共 {total_count} 个已登记目录 · 在此调整策略不打断主窗口当前会话");
    render_inspector_section(theme, "添加本地工作区", Some(&desc)).child(
        div()
            .pt(px(12.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .child(Input::new(workspace_input).text_size(px(theme.typo.ui_size))),
            )
            .child(
                div()
                    .id("settings-btn-submit-workspace-path")
                    .h(theme.space_control_h)
                    .px(px(11.))
                    .rounded(theme.r_control)
                    .bg(if has_path_input {
                        theme.panel
                    } else {
                        theme.inset
                    })
                    .border_1()
                    .border_color(if has_path_input {
                        theme.line_strong
                    } else {
                        theme.line
                    })
                    .when(has_path_input, |btn| {
                        btn.cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_workspace_path(window, cx);
                            }))
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(if has_path_input {
                                theme.text
                            } else {
                                theme.text_ghost
                            })
                            .child("添加"),
                    ),
            )
            .child(
                div()
                    .id("settings-btn-browse-workspace")
                    .h(theme.space_control_h)
                    .px(px(12.))
                    .rounded(theme.r_control)
                    .bg(theme.brand)
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.9))
                    .active(|s| s.bg(theme.brand_press))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.prompt_add_local_workspace(window, cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::FolderPlus.path())
                            .size(px(13.))
                            .text_color(theme.brand_fg),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.brand_fg)
                            .child("添加本地目录…"),
                    ),
            ),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_workspaces_list_section(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    workspaces: &[WorkspaceProject],
    main_active_id: Option<&str>,
    default_harnesses: &std::collections::BTreeMap<String, HarnessKind>,
    shared_workspaces: &[workbench_core::peer::SharedWorkspaceRecord],
    copied_key: Option<&str>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let mut section = render_inspector_section(
        theme,
        "已登记工作区与独立 Worktree 策略",
        Some("大型项目建议设为禁用 · 移除工作区时历史会话自动迁移到「未分类」"),
    );

    if workspaces.is_empty() {
        return section.child(
            div()
                .py(px(18.))
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("暂无已登记工作区。点击上方「添加本地目录…」或输入本地路径即可打开新项目。"),
        );
    }

    let total = workspaces.len();
    for (idx, ws) in workspaces.iter().enumerate() {
        let is_last = idx + 1 == total;
        let is_main_active = main_active_id == Some(ws.id.as_str());
        let default_harness = default_harnesses.get(&ws.id).copied();
        let shared_record = shared_workspaces.iter().find(|sw| sw.project_id == ws.id);
        section = section.child(render_workspace_inspector_row(
            theme,
            window_view,
            idx,
            ws,
            is_main_active,
            default_harness,
            shared_record,
            copied_key,
            is_last,
            cx,
        ));
    }

    section
}

#[allow(clippy::too_many_arguments)]
fn render_workspace_inspector_row(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    idx: usize,
    ws: &WorkspaceProject,
    is_main_active: bool,
    default_harness: Option<HarnessKind>,
    shared_record: Option<&workbench_core::peer::SharedWorkspaceRecord>,
    copied_key: Option<&str>,
    is_last: bool,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let is_uncategorized = is_uncategorized_workspace_id(&ws.id);
    let context_drawer_open =
        !is_uncategorized && window_view.expanded_context_workspace_id() == Some(ws.id.as_str());
    let ws_id_ctx_toggle = ws.id.clone();
    let is_shared = shared_record.is_some_and(|r| r.enabled);
    let existing_shared_id = shared_record.map(|r| r.shared_workspace_id.clone());
    let copy_key = format!("settings-ws-shared-id-{}", ws.id);
    let is_copied = copied_key == Some(copy_key.as_str());
    let err_sig = theme.signal(SignalPriority::Error);
    let warn_sig = theme.signal(SignalPriority::Pending);

    let ws_id_new = ws.id.clone();
    let ws_path_open = ws.path.clone();
    let ws_id_share = ws.id.clone();
    let toggle_shared_id = existing_shared_id.clone();
    let ws_id_remove = ws.id.clone();
    let ws_name_remove = ws.name.clone();

    div()
        .id(SharedString::from(format!("settings-ws-row-{idx}")))
        .w_full()
        .py(px(12.))
        .when(!is_last, |row| row.border_b_1().border_color(theme.line))
        .flex()
        .flex_col()
        .gap(px(8.))
        // Top row: workspace identity (left) + Worktree segmented control & Remove button (right)
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(220.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            svg()
                                .path(IconName::Folder.path())
                                .size(px(15.))
                                .flex_shrink_0()
                                .text_color(if is_uncategorized {
                                    theme.text_faint
                                } else {
                                    theme.brand
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.text)
                                                .truncate()
                                                .child(ws.name.clone()),
                                        )
                                        .when(is_uncategorized, |row| {
                                            row.child(badge_chip(theme, "内置", theme.inset, theme.line, theme.text_faint))
                                        })
                                        .when(is_main_active, |row| {
                                            row.child(badge_chip(
                                                theme,
                                                "主窗当前",
                                                theme.accent_soft,
                                                theme.brand.opacity(0.35),
                                                theme.brand,
                                            ))
                                        })
                                        .when(ws.is_unity_project, |row| {
                                            row.child(badge_chip(
                                                theme,
                                                "Unity · 建议禁用",
                                                warn_sig.bg,
                                                warn_sig.border,
                                                warn_sig.ink,
                                            ))
                                        })
                                        .when(is_shared, |row| {
                                            row.child(badge_chip(
                                                theme,
                                                "已共享",
                                                theme.panel,
                                                theme.line_strong,
                                                theme.text_muted,
                                            ))
                                        }),
                                )
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .truncate()
                                        .child(ws.path.clone()),
                                ),
                        ),
                )
                .child(if is_uncategorized {
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("内置默认区 · 承接已移除工作区的历史会话")
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .flex_shrink_0()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(theme.fonts.micro_label())
                                        .text_color(theme.text_faint)
                                        .child("Worktree"),
                                )
                                .child(render_segmented_tray(theme).children(
                                    WORKSPACE_WORKTREE_POLICY_OPTIONS.into_iter().map(
                                        |(policy, label)| {
                                            let selected = ws.worktree_policy == policy;
                                            let pid = ws.id.clone();
                                            let pill_id = SharedString::from(format!(
                                                "settings-ws-wt-{idx}-{}",
                                                policy.code()
                                            ));
                                            if selected && policy == WorktreePolicy::Forbid {
                                                div()
                                                    .id(pill_id)
                                                    .h(px(26.))
                                                    .px(px(9.))
                                                    .rounded(theme.r_chip)
                                                    .cursor_pointer()
                                                    .bg(err_sig.bg)
                                                    .border_1()
                                                    .border_color(err_sig.border)
                                                    .hover(|s| s.opacity(0.9))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.set_project_worktree_policy(
                                                            pid.clone(),
                                                            policy,
                                                            cx,
                                                        );
                                                    }))
                                                    .child(
                                                        div()
                                                            .w(px(5.))
                                                            .h(px(5.))
                                                            .rounded_full()
                                                            .bg(err_sig.dot),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(err_sig.ink)
                                                            .child(label),
                                                    )
                                                    .into_any_element()
                                            } else {
                                                render_choice_pill(pill_id, label, selected, theme)
                                                    .h(px(26.))
                                                    .px(px(9.))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.set_project_worktree_policy(
                                                            pid.clone(),
                                                            policy,
                                                            cx,
                                                        );
                                                    }))
                                                    .into_any_element()
                                            }
                                        },
                                    ),
                                )),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("settings-ws-remove-{idx}")))
                                .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(gpui::transparent_black())
                                .border_1()
                                .border_color(err_sig.border)
                                .cursor_pointer()
                                .hover(move |s| s.bg(err_sig.bg))
                                .active(|s| s.bg(theme.press_danger_bg()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.request_remove_workspace(
                                        ws_id_remove.clone(),
                                        ws_name_remove.clone(),
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(err_sig.ink)
                                        .child("移除"),
                                ),
                        )
                        .into_any_element()
                }),
        )
        // Secondary compact row: quick actions, per-workspace default engine, shared whitelist
        .child(
            div()
                .pl(px(25.))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id(SharedString::from(format!("settings-ws-new-thread-{idx}")))
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_new_thread_in_main_window(ws_id_new.clone(), cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::MessageSquare.path())
                                        .size(px(11.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text)
                                        .child("新建会话"),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("settings-ws-open-dir-{idx}")))
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                                    this.open_workspace_location(
                                        &ws_path_open,
                                        cfg!(unix) && event.modifiers().shift,
                                        cx,
                                    );
                                }))
                                .child(
                                    svg()
                                        .path(IconName::FolderOpen.path())
                                        .size(px(11.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .child("打开目录"),
                                ),
                        )
                        .when(!is_uncategorized, |row| {
                            row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "settings-ws-toggle-context-{idx}"
                                    )))
                                    .h(px(26.))
                                    .px(px(8.))
                                    .rounded(theme.r_chip)
                                    .bg(if context_drawer_open {
                                        theme.accent_soft
                                    } else {
                                        theme.inset
                                    })
                                    .border_1()
                                    .border_color(if context_drawer_open {
                                        theme.brand.opacity(0.45)
                                    } else {
                                        theme.line
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.toggle_workspace_context_drawer(
                                            ws_id_ctx_toggle.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::ShieldCheck.path())
                                            .size(px(12.))
                                            .text_color(if context_drawer_open {
                                                theme.brand
                                            } else {
                                                theme.text_muted
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(if context_drawer_open {
                                                theme.brand
                                            } else {
                                                theme.text_muted
                                            })
                                            .child("上下文与凭证"),
                                    ),
                            )
                        })
                        .when(!is_uncategorized, |row| {
                            row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "settings-ws-toggle-shared-{idx}"
                                    )))
                                    .h(px(26.))
                                    .px(px(8.))
                                    .rounded(theme.r_chip)
                                    .bg(if is_shared {
                                        theme.accent_soft
                                    } else {
                                        theme.inset
                                    })
                                    .border_1()
                                    .border_color(if is_shared {
                                        theme.brand.opacity(0.4)
                                    } else {
                                        theme.line
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_shared_workspace_enabled(
                                            ws_id_share.clone(),
                                            toggle_shared_id.clone(),
                                            !is_shared,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(if is_shared {
                                                theme.brand
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(if is_shared {
                                                "停用共享"
                                            } else {
                                                "开放共享"
                                            }),
                                    ),
                            )
                        })
                        .when_some(existing_shared_id.filter(|_| is_shared), |row, sw_id| {
                            let sw_copy = sw_id.clone();
                            row.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .child(sw_id),
                                    )
                                    .child(small_copy_button(
                                        SharedString::from(format!(
                                            "settings-ws-copy-shared-{idx}"
                                        )),
                                        is_copied,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            this.copy_text_to_clipboard(
                                                copy_key.clone(),
                                                sw_copy.clone(),
                                                cx,
                                            );
                                        }),
                                    )),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("默认引擎："),
                        )
                        .children(HARNESS_PREF_OPTIONS.into_iter().enumerate().map(
                            |(h_idx, (target_kind, label))| {
                                let selected = default_harness == target_kind;
                                let pid = ws.id.clone();
                                render_choice_pill(
                                    SharedString::from(format!("settings-ws-harness-{idx}-{h_idx}")),
                                    label,
                                    selected,
                                    theme,
                                )
                                .h(px(24.))
                                .px(px(7.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_project_default_harness(pid.clone(), target_kind, cx);
                                }))
                            },
                        )),
                ),
        )
        .when(context_drawer_open, |row| {
            row.child(render_workspace_context_drawer(theme, window_view, idx, &ws.id, cx))
        })
}

fn render_workspace_context_drawer(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    idx: usize,
    project_id: &str,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let font_px = wo164_ui_font_px(theme);
    let ctx_state = window_view.snapshot().project_contexts.get(project_id);
    let override_enabled = ctx_state
        .map(|c| c.profile.delegation_override.override_delegation_routes)
        .unwrap_or(false);
    let override_exec_harness = ctx_state
        .and_then(|c| c.profile.delegation_override.execute.as_ref())
        .and_then(|s| s.harness)
        .unwrap_or(HarnessKind::Codex);
    let guides = ctx_state
        .map(|c| c.credential_guides.clone())
        .unwrap_or_default();
    let project_facts = ctx_state
        .map(|c| c.project_facts.clone())
        .unwrap_or_default();
    let editing_guide = window_view
        .ws_editing_guide()
        .filter(|g| g.project_id == project_id)
        .cloned();
    let editing_fact = window_view.ws_editing_fact().cloned();
    let conv_bytes = window_view
        .ws_conventions_textarea()
        .read(cx)
        .value()
        .trim()
        .len();
    let conv_over = conv_bytes > MAX_PROJECT_CONVENTIONS_BYTES;
    let require_approval = window_view.ws_guide_require_approval();

    let pid_save = project_id.to_string();
    let pid_ov = project_id.to_string();
    let pid_guide = project_id.to_string();
    let pid_add_fact = project_id.to_string();

    div()
        .id(SharedString::from(format!("settings-ws-context-drawer-{idx}")))
        .mt(px(4.))
        .p(px(12.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line_strong)
        .flex()
        .flex_col()
        .gap(px(12.))
        // 1. Project conventions short rules (<= 2048 B, secret-scanned)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(font_px)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("项目上下文短约定"),
                        )
                        .child(
                            div()
                                .text_size(font_px)
                                .text_color(if conv_over {
                                    theme.signal_error_ink
                                } else {
                                    theme.text_faint
                                })
                                .child(format!("{conv_bytes} / {MAX_PROJECT_CONVENTIONS_BYTES} B")),
                        ),
                )
                .child(
                    Textarea::new(window_view.ws_conventions_textarea()).text_size(font_px),
                )
                .child(
                    div()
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
                                .child("仅存放规范与约束，自动拦截明文凭据；修改后待下一轮同步（新会话冻结生效）"),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("settings-ws-save-conv-{idx}")))
                                .h(theme.space_control_h)
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(theme.brand)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.9))
                                .flex()
                                .items_center()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.save_workspace_context_conventions(pid_save.clone(), cx);
                                }))
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.brand_fg)
                                        .child("保存约定"),
                                ),
                        ),
                ),
        )
        // 2. Per-project delegation override toggle
        .child(
            div()
                .pt(px(8.))
                .border_t_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    render_choice_pill(
                        SharedString::from(format!("settings-ws-override-del-{idx}")),
                        if override_enabled {
                            "✓ 覆盖全局委派路线"
                        } else {
                            "覆盖全局委派路线（未启用）"
                        },
                        override_enabled,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_workspace_delegation_override(pid_ov.clone(), cx);
                    })),
                )
                .when(override_enabled, |bar| {
                    let pid_h = project_id.to_string();
                    bar.child(
                        render_segmented_tray(theme).children(
                            HarnessKind::ALL
                                .into_iter()
                                .enumerate()
                                .map(|(h_i, h)| {
                                    let pid_btn = pid_h.clone();
                                    render_choice_pill(
                                        SharedString::from(format!(
                                            "settings-ws-ov-harness-{idx}-{h_i}"
                                        )),
                                        h.label(),
                                        override_exec_harness == h,
                                        theme,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_workspace_override_execute_harness(
                                            pid_btn.clone(),
                                            h,
                                            cx,
                                        );
                                    }))
                                }),
                        ),
                    )
                }),
        )
        // 3. Project-scoped pinned facts management & in-place human correction (`WO-164`)
        .child(
            div()
                .pt(px(8.))
                .border_t_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(font_px)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(format!("项目固定事实（{} 条，支持原地编辑）", project_facts.len())),
                )
                .children(project_facts.into_iter().enumerate().map(|(f_idx, f)| {
                    let pid_rev = project_id.to_string();
                    let fid_rev = f.fact_id.clone();
                    let is_editing = editing_fact
                        .as_ref()
                        .is_some_and(|e| e.fact_id == f.fact_id);
                    if is_editing && let Some(ref edit_state) = editing_fact {
                        let is_saving = edit_state.saving_op_id.is_some();
                        let current_kind = edit_state.fact_kind;
                        let err_opt = edit_state.error_message.clone();
                        return div()
                            .id(SharedString::from(format!(
                                "settings-ws-fact-edit-{idx}-{f_idx}"
                            )))
                            .p(px(10.))
                            .rounded(theme.r_control)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.brand)
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(font_px)
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(format!(
                                        "编辑项目固定事实（v{} → v{}）",
                                        edit_state.expected_revision,
                                        edit_state.expected_revision + 1
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap(px(6.))
                                    .children(
                                        [
                                            (FactKind::TaskConstraint, "约束"),
                                            (FactKind::UserVerbatim, "原话"),
                                            (FactKind::AcceptanceCriteria, "验收标准"),
                                            (FactKind::ProgressCheckpoint, "检查点"),
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        .map(|(k_i, (k, lbl))| {
                                            let active = current_kind == k;
                                            div()
                                                .id(SharedString::from(format!(
                                                    "settings-ws-fact-kind-{idx}-{f_idx}-{k_i}"
                                                )))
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
                                                    this.set_workspace_fact_edit_kind(k, cx);
                                                }))
                                                .child(
                                                    div()
                                                        .text_size(font_px)
                                                        .text_color(if active {
                                                            theme.brand
                                                        } else {
                                                            theme.text_muted
                                                        })
                                                        .child(lbl),
                                                )
                                        }),
                                    ),
                            )
                            .child(Input::new(window_view.ws_fact_topic_input()).text_size(font_px))
                            .child(
                                Textarea::new(window_view.ws_fact_content_textarea())
                                    .text_size(font_px),
                            )
                            .when_some(err_opt, |col, err| {
                                col.child(
                                    div()
                                        .text_size(font_px)
                                        .text_color(theme.signal_error_ink)
                                        .child(err),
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
                                            .id(SharedString::from(format!(
                                                "settings-ws-fact-save-{idx}-{f_idx}"
                                            )))
                                            .h(px(32.))
                                            .px(px(10.))
                                            .rounded(theme.r_control)
                                            .bg(theme.brand)
                                            .when(!is_saving, |b| {
                                                b.cursor_pointer().hover(|s| s.opacity(0.9))
                                            })
                                            .flex()
                                            .items_center()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if !is_saving {
                                                    this.commit_edit_workspace_fact(cx);
                                                }
                                            }))
                                            .child(
                                                div()
                                                    .text_size(font_px)
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.brand_fg)
                                                    .child(if is_saving { "保存中…" } else { "保存" }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "settings-ws-fact-cancel-{idx}-{f_idx}"
                                            )))
                                            .h(px(32.))
                                            .px(px(10.))
                                            .rounded(theme.r_control)
                                            .bg(theme.inset)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .flex()
                                            .items_center()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cancel_edit_workspace_fact(cx);
                                            }))
                                            .child(
                                                div()
                                                    .text_size(font_px)
                                                    .text_color(theme.text)
                                                    .child("取消"),
                                            ),
                                    ),
                            );
                    }

                    let fact_edit = f.clone();
                    let label = match f
                        .topic_key
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        Some(tk) => format!(
                            "[{tk} · {} · v{}]",
                            f.fact_kind.short_label(),
                            f.revision
                        ),
                        None => format!("[{} · v{}]", f.fact_kind.short_label(), f.revision),
                    };
                    div()
                        .id(SharedString::from(format!("settings-ws-fact-{idx}-{f_idx}")))
                        .p(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_start()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .text_color(theme.text)
                                        .child(f.content),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "settings-ws-fact-btn-edit-{idx}-{f_idx}"
                                        )))
                                        .h(px(30.))
                                        .px(px(8.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.begin_edit_workspace_fact(
                                                fact_edit.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::Pencil.path())
                                                .size(px(14.))
                                                .text_color(theme.text),
                                        )
                                        .child(
                                            div()
                                                .text_size(font_px)
                                                .text_color(theme.text)
                                                .child("编辑"),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "settings-ws-fact-btn-revoke-{idx}-{f_idx}"
                                        )))
                                        .h(px(30.))
                                        .px(px(8.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.revoke_workspace_project_fact(
                                                pid_rev.clone(),
                                                fid_rev.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(font_px)
                                                .text_color(theme.signal_error_ink)
                                                .child("撤销"),
                                        ),
                                ),
                        )
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            Textarea::new(window_view.ws_new_fact_content_textarea())
                                .text_size(font_px),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "settings-ws-fact-add-{idx}"
                                        )))
                                        .h(theme.space_control_h)
                                        .px(px(10.))
                                        .rounded(theme.r_control)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.line_strong)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.add_workspace_project_fact(
                                                pid_add_fact.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(font_px)
                                                .text_color(theme.text)
                                                .child("新增项目固定事实"),
                                        ),
                                ),
                        ),
                ),
        )
        // 4. Metadata-only credential usage guide cards (ZERO plaintext secret fields!)
        .child(
            div()
                .pt(px(8.))
                .border_t_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(font_px)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("凭证用途卡（仅元数据指引，严禁录入明文密钥，支持原地纠正）"),
                )
                .children(guides.into_iter().enumerate().map(|(g_idx, g)| {
                    let pid_rev = project_id.to_string();
                    let pid_edit = project_id.to_string();
                    let gid_rev = g.guide_id.clone();
                    let guide_for_edit = g.clone();
                    let is_editing_this = editing_guide
                        .as_ref()
                        .is_some_and(|e| e.guide_id == g.guide_id);
                    div()
                        .id(SharedString::from(format!("settings-ws-guide-{idx}-{g_idx}")))
                        .p(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(if is_editing_this {
                            theme.brand
                        } else {
                            theme.line
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(format!(
                                            "{} · v{}{}",
                                            g.alias,
                                            g.revision,
                                            if g.require_approval { " · 需审批" } else { "" }
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .text_color(theme.text_muted)
                                        .child(format!("用途：{} · {}", g.purpose, g.usage_hint)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "settings-ws-guide-edit-{idx}-{g_idx}"
                                        )))
                                        .h(px(30.))
                                        .px(px(8.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.begin_edit_workspace_credential_guide(
                                                pid_edit.clone(),
                                                guide_for_edit.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(font_px)
                                                .text_color(theme.text)
                                                .child("纠正"),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "settings-ws-guide-revoke-{idx}-{g_idx}"
                                        )))
                                        .h(px(30.))
                                        .px(px(8.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.revoke_workspace_credential_guide(
                                                pid_rev.clone(),
                                                gid_rev.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(font_px)
                                                .text_color(theme.signal_error_ink)
                                                .child("撤销"),
                                        ),
                                ),
                        )
                }))
                .when_some(editing_guide.as_ref(), |col, edit| {
                    col.child(
                        div()
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(theme.r_chip)
                            .bg(theme.accent_soft)
                            .text_size(font_px)
                            .text_color(theme.brand)
                            .child(format!(
                                "正在原地纠正凭证指引 {}（v{} → v{}，保留原记录 ID）",
                                edit.alias,
                                edit.expected_revision,
                                edit.expected_revision + 1
                            )),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(6.))
                                .child(
                                    div().flex_1().min_w(px(0.)).child(
                                        Input::new(window_view.ws_guide_alias_input())
                                            .text_size(font_px),
                                    ),
                                )
                                .child(
                                    div().flex_1().min_w(px(0.)).child(
                                        Input::new(window_view.ws_guide_purpose_input())
                                            .text_size(font_px),
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(6.))
                                .child(
                                    div().flex_1().min_w(px(0.)).child(
                                        Input::new(window_view.ws_guide_actions_input())
                                            .text_size(font_px),
                                    ),
                                )
                                .child(
                                    div().flex_1().min_w(px(0.)).child(
                                        Input::new(window_view.ws_guide_hint_input())
                                            .text_size(font_px),
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "settings-ws-guide-approval-{idx}"
                                        )))
                                        .h(theme.space_control_h)
                                        .px(px(10.))
                                        .rounded(theme.r_chip)
                                        .cursor_pointer()
                                        .bg(if require_approval {
                                            theme.active
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if require_approval {
                                            theme.line_strong
                                        } else {
                                            theme.line
                                        })
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_ws_guide_require_approval(cx);
                                        }))
                                        .child(
                                            div()
                                                .text_size(font_px)
                                                .font_weight(if require_approval {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::MEDIUM
                                                })
                                                .text_color(if require_approval {
                                                    theme.text
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(if require_approval {
                                                    "✓ 调用前需用户审批"
                                                } else {
                                                    "免审批指引"
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .when(editing_guide.is_some(), |row| {
                                            row.child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "settings-ws-guide-cancel-{idx}"
                                                    )))
                                                    .h(theme.space_control_h)
                                                    .px(px(10.))
                                                    .rounded(theme.r_control)
                                                    .bg(theme.inset)
                                                    .border_1()
                                                    .border_color(theme.line)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .flex()
                                                    .items_center()
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.cancel_edit_workspace_credential_guide(
                                                            window, cx,
                                                        );
                                                    }))
                                                    .child(
                                                        div()
                                                            .text_size(font_px)
                                                            .text_color(theme.text)
                                                            .child("取消编辑"),
                                                    ),
                                            )
                                        })
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "settings-ws-guide-add-{idx}"
                                                )))
                                                .h(theme.space_control_h)
                                                .px(px(10.))
                                                .rounded(theme.r_control)
                                                .bg(if editing_guide.is_some() {
                                                    theme.brand
                                                } else {
                                                    theme.panel
                                                })
                                                .border_1()
                                                .border_color(theme.line_strong)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .flex()
                                                .items_center()
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.submit_workspace_credential_guide(
                                                        pid_guide.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }))
                                                .child(
                                                    div()
                                                        .text_size(font_px)
                                                        .text_color(if editing_guide.is_some() {
                                                            theme.brand_fg
                                                        } else {
                                                            theme.text
                                                        })
                                                        .child(if editing_guide.is_some() {
                                                            "保存凭证纠正"
                                                        } else {
                                                            "新增用途卡"
                                                        }),
                                                ),
                                        ),
                                ),
                        ),
                ),
        )
}

fn badge_chip(
    theme: &GpuiTheme,
    label: &'static str,
    bg: gpui::Hsla,
    border: gpui::Hsla,
    fg: gpui::Hsla,
) -> impl IntoElement {
    div()
        .px(px(6.))
        .h(px(20.))
        .rounded(theme.r_chip)
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .child(
            div()
                .text_size(theme.fonts.micro_label())
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(fg)
                .child(label),
        )
}
