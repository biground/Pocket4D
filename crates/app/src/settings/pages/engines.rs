use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, Textarea};
use gpui_kit_assets::IconName;
use workbench_core::context::DelegationReviewMode;
use workbench_core::model::{HarnessKind, ModelOption, ThinkingLevel};
use workbench_core::theme::SignalPriority;

use crate::settings::SettingsWindow;
use crate::theme::{DefaultApprovalMode, GpuiTheme, NewSessionModelPolicy, current_ui_preferences};

use super::{
    render_choice_pill, render_field_label, render_inspector_row, render_inspector_section,
    render_kv_row, render_section_card, render_segmented_tray,
};

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let prefs = current_ui_preferences(cx);
    let default_harness = prefs.default_harness;

    let mut engine_cards = render_section_card(theme, "引擎发现状态与自定义可执行路径")
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("基于真实环境探测本机所有已接入引擎的可执行文件；留空则按优先级自动探测。"),
                )
                .child(
                    div()
                        .id("settings-engines-reprobe")
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line_strong)
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_engine_probes(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text)
                                .child("重新探测"),
                        ),
                ),
        );

    for harness in HarnessKind::ALL {
        engine_cards = engine_cards.child(render_engine_probe_row(
            harness,
            theme,
            window_view,
            cx,
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(18.))
        .child(
            render_inspector_section(
                theme,
                "新会话默认引擎",
                Some("仅对后续新建任务生效，不影响当前运行中任务"),
            )
            .child(render_inspector_row(
                theme,
                "默认新建会话引擎",
                Some(SharedString::from(format!(
                    "当前主窗选中引擎：{}",
                    snap.active_harness.label()
                ))),
                render_segmented_tray(theme).children(
                    HarnessKind::ALL
                        .into_iter()
                        .enumerate()
                        .map(|(idx, harness)| {
                            render_choice_pill(
                                ("settings-default-harness", idx),
                                harness.label(),
                                default_harness == harness,
                                theme,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_default_harness(harness, cx);
                            }))
                        }),
                ),
                true,
            )),
        )
        .child(render_composer_prediction_card(theme, window_view, cx))
        .child(render_default_approval_mode_section(theme, cx))
        .child(render_delegation_routes_section(theme, window_view, cx))
        .child(render_new_session_default_model_card(theme, window_view, cx))
        .child(engine_cards)
        .child(render_slash_template_manager_card(theme, window_view, cx))
}

/// Resolves which Harness's model catalog to display in the composer-prediction picker (`WO-166`).
pub(crate) fn effective_prediction_picker_harness(
    configured: Option<HarnessKind>,
    active_harness: HarnessKind,
    pi_discovered: bool,
) -> HarnessKind {
    if let Some(explicit) = configured {
        return explicit;
    }
    if pi_discovered {
        HarnessKind::Pi
    } else {
        active_harness
    }
}

/// Filters `models` by case-insensitive substring match on `id` or `label` (`WO-166`).
pub(crate) fn filter_prediction_model_options<'a>(
    models: &'a [ModelOption],
    query: &str,
) -> Vec<&'a ModelOption> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return models.iter().collect();
    }
    models
        .iter()
        .filter(|opt| {
            opt.id.to_ascii_lowercase().contains(&q) || opt.label.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

/// Human-readable status summary for the sideband composer-prediction route (`WO-166`).
pub(crate) fn prediction_route_summary_label(
    enabled: bool,
    harness: Option<HarnessKind>,
    model: Option<&str>,
) -> String {
    if !enabled {
        return "已关闭".to_string();
    }
    let harness_label = match harness {
        Some(h) => h.label(),
        None => "自动（优先 Pi）",
    };
    let model_label = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("默认最轻模型");
    format!("已开启 · {harness_label} / {model_label}")
}

fn render_composer_prediction_card(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let prefs = current_ui_preferences(cx);
    let enabled = prefs.prompt_prediction_enabled;
    let configured_harness = prefs.prompt_prediction_harness;
    let configured_model = prefs.prompt_prediction_model.clone();
    let pi_discovered = window_view
        .engine_probe(HarnessKind::Pi)
        .is_some_and(|p| p.found_path.is_some());
    let picker_harness =
        effective_prediction_picker_harness(configured_harness, snap.active_harness, pi_discovered);
    let models = snap.models_for_harness(picker_harness);
    let search_query = window_view
        .prediction_model_search_input()
        .read(cx)
        .value()
        .to_string();
    // If search box exactly equals the currently saved model ID and user hasn't typed a different filter,
    // display the full model catalog for easy switching.
    let filter_query = if configured_model
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case(search_query.trim()))
    {
        ""
    } else {
        search_query.as_str()
    };
    let filtered_models = filter_prediction_model_options(&models, filter_query);
    let dropdown_open = window_view.is_prediction_model_dropdown_open()
        || !filter_query.trim().is_empty();
    let font_px = theme.typo.ui_size.max(15.);
    let model_saved = window_view.is_inline_checked("settings-prediction-model-apply");
    let success_sig = theme.signal(SignalPriority::Success);
    let route_summary = prediction_route_summary_label(
        enabled,
        configured_harness,
        configured_model.as_deref(),
    );

    let harness_options: &[(Option<HarnessKind>, &str, &str)] = &[
        (None, "自动（优先 Pi）", "settings-prediction-harness-auto"),
        (Some(HarnessKind::Pi), "Pi", "settings-prediction-harness-pi"),
        (
            Some(HarnessKind::Codex),
            "Codex",
            "settings-prediction-harness-codex",
        ),
        (
            Some(HarnessKind::Agy),
            "agy",
            "settings-prediction-harness-agy",
        ),
        (
            Some(HarnessKind::OpenCode),
            "OpenCode",
            "settings-prediction-harness-opencode",
        ),
        (
            Some(HarnessKind::QwenCode),
            "Qwen Code",
            "settings-prediction-harness-qwen",
        ),
        (
            Some(HarnessKind::Kilo),
            "Kilo",
            "settings-prediction-harness-kilo",
        ),
        (
            Some(HarnessKind::Omp),
            "OMP",
            "settings-prediction-harness-omp",
        ),
        (
            Some(HarnessKind::Cline),
            "Cline",
            "settings-prediction-harness-cline",
        ),
    ];

    let mut card = render_inspector_section(
        theme,
        "输入框下一句预测",
        Some("dsh-predict 风格独立旁路单轮预测（零工具 / 关闭思考 / 20s 超时 / 不污染主会话），用量在「诊断 → 用量统计」单独列账"),
    )
    .child(render_inspector_row(
        theme,
        "输入框下一句预测",
        Some(SharedString::from(format!("当前状态：{route_summary}"))),
        render_segmented_tray(theme)
            .child(
                render_choice_pill(
                    "settings-composer-prediction-on",
                    "开启",
                    enabled,
                    theme,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.select_composer_prediction_enabled(true, window, cx);
                })),
            )
            .child(
                render_choice_pill(
                    "settings-composer-prediction-off",
                    "关闭",
                    !enabled,
                    theme,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.select_composer_prediction_enabled(false, window, cx);
                })),
            ),
        false,
    ))
    .child(render_inspector_row(
        theme,
        "预测引擎（Harness）",
        Some(SharedString::from(format!(
            "当前模型目录来源：{}（已同步 {} 个模型）",
            picker_harness.label(),
            models.len()
        ))),
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(render_segmented_tray(theme).children(
                harness_options.iter().map(|&(target, label, id)| {
                    render_choice_pill(id, label, configured_harness == target, theme).on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.select_composer_prediction_harness(target, window, cx);
                        }),
                    )
                }),
            ))
            .child(
                div()
                    .id("settings-prediction-sync-models")
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(theme.r_control)
                    .cursor_pointer()
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line_strong)
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .flex_shrink_0()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.refresh_harness_models_from_settings(picker_harness, cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::RotateCcw.path())
                            .size(px(12.))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .text_size(px(font_px))
                            .text_color(theme.text)
                            .child(format!("同步 {} 模型", picker_harness.label())),
                    ),
            ),
        false,
    ));

    let mut model_box = div()
        .pt(px(10.))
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
                        .text_size(px(font_px))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("预测模型（支持搜索下拉或直接指定模型 ID）"),
                )
                .child(
                    div()
                        .id("settings-prediction-model-dropdown-toggle")
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line_strong)
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_prediction_model_dropdown(cx);
                        }))
                        .child(
                            div()
                                .text_size(px(font_px))
                                .text_color(theme.text_muted)
                                .child(if dropdown_open {
                                    "收起模型列表"
                                } else {
                                    "展开模型列表"
                                }),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div().flex_1().min_w(px(0.)).child(
                        Input::new(window_view.prediction_model_search_input())
                            .text_size(px(font_px)),
                    ),
                )
                .child(
                    div()
                        .id("settings-prediction-model-apply")
                        .h(px(30.))
                        .px(px(12.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(if model_saved {
                            success_sig.bg
                        } else {
                            theme.ink
                        })
                        .when(model_saved, |b| {
                            b.border_1().border_color(success_sig.border)
                        })
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.apply_composer_prediction_model_from_input(window, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(font_px))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(if model_saved {
                                    success_sig.ink
                                } else {
                                    theme.ink_fg
                                })
                                .child(if model_saved { "已应用" } else { "应用模型" }),
                        ),
                )
                .when(configured_model.is_some(), |row| {
                    row.child(
                        div()
                            .id("settings-prediction-model-clear")
                            .h(px(30.))
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.select_composer_prediction_model(None, window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(font_px))
                                    .text_color(theme.text_muted)
                                    .child("默认最轻"),
                            ),
                    )
                }),
        );

    if dropdown_open {
        let mut list = div()
            .id("settings-prediction-model-list")
            .w_full()
            .max_h(px(220.))
            .overflow_y_scroll()
            .p(px(6.))
            .rounded(theme.r_control)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .id("settings-prediction-model-default")
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(theme.r_chip)
                    .cursor_pointer()
                    .bg(if configured_model.is_none() {
                        theme.active
                    } else {
                        gpui::transparent_black()
                    })
                    .hover(|s| s.bg(theme.hover))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.select_composer_prediction_model(None, window, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(font_px))
                            .font_weight(if configured_model.is_none() {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(theme.text)
                            .child(format!(
                                "{} 默认 / 最轻模型（不显式传 --model）",
                                picker_harness.label()
                            )),
                    ),
            );

        if filtered_models.is_empty() {
            list = list.child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .text_size(px(font_px))
                    .text_color(theme.text_faint)
                    .child(if models.is_empty() {
                        format!(
                            "尚未同步 {} 模型列表，可点击上方「同步 {} 模型」或直接输入模型 ID 应用",
                            picker_harness.label(),
                            picker_harness.label()
                        )
                    } else {
                        "无匹配模型，可直接点击「应用模型」使用输入的自定义模型 ID".to_string()
                    }),
            );
        } else {
            for (idx, opt) in filtered_models.iter().enumerate() {
                let opt_id = opt.id.clone();
                let is_selected = configured_model
                    .as_deref()
                    .is_some_and(|cur| cur.eq_ignore_ascii_case(&opt.id));
                let display = if opt.label.eq_ignore_ascii_case(&opt.id) {
                    opt.label.clone()
                } else {
                    format!("{} ({})", opt.label, opt.id)
                };
                list = list.child(
                    div()
                        .id(("settings-prediction-model-opt", idx))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .bg(if is_selected {
                            theme.active
                        } else {
                            gpui::transparent_black()
                        })
                        .hover(|s| s.bg(theme.hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_composer_prediction_model(
                                Some(opt_id.clone()),
                                window,
                                cx,
                            );
                        }))
                        .child(
                            div()
                                .text_size(px(font_px))
                                .font_weight(if is_selected {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(theme.text)
                                .truncate()
                                .child(display),
                        ),
                );
            }
        }
        model_box = model_box.child(list);
    }

    card = card.child(model_box);
    card
}

fn render_default_approval_mode_section(
    theme: &GpuiTheme,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let prefs = current_ui_preferences(cx);
    let active_mode = prefs.default_approval_mode;
    let err_sig = theme.signal(SignalPriority::Error);

    render_inspector_section(
        theme,
        "权限与审批（新会话默认）",
        Some("统一映射至 Codex 权限策略与 agy ACP 执行模式，下次新建会话生效"),
    )
    .child(render_inspector_row(
        theme,
        "默认审批 / 执行模式",
        Some(SharedString::from(active_mode.desc())),
        render_segmented_tray(theme).children(
            DefaultApprovalMode::ALL.into_iter().enumerate().map(|(idx, mode)| {
                let selected = active_mode == mode;
                if mode.is_dangerous() {
                    div()
                        .id(("settings-approval-mode", idx))
                        .h(theme.space_control_h)
                        .px(px(10.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .bg(if selected {
                            err_sig.bg
                        } else {
                            theme.signal_error.opacity(0.08)
                        })
                        .border_1()
                        .border_color(if selected {
                            err_sig.dot
                        } else {
                            err_sig.border
                        })
                        .hover(|s| s.bg(err_sig.bg))
                        .active(|s| s.bg(theme.press_danger_bg()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(6.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_default_approval_mode(mode, cx);
                        }))
                        .child(
                            div()
                                .w(px(5.))
                                .h(px(5.))
                                .rounded_full()
                                .bg(err_sig.dot)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(if selected {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::MEDIUM
                                })
                                .text_color(err_sig.ink)
                                .child(mode.label()),
                        )
                        .into_any_element()
                } else {
                    render_choice_pill(
                        ("settings-approval-mode", idx),
                        mode.label(),
                        selected,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_default_approval_mode(mode, cx);
                    }))
                    .into_any_element()
                }
            }),
        ),
        !active_mode.is_dangerous(),
    ))
    .when(active_mode.is_dangerous(), |sec| {
        sec.child(
            div()
                .mt(px(8.))
                .px(px(10.))
                .py(px(8.))
                .rounded(theme.r_control)
                .bg(err_sig.bg)
                .border_1()
                .border_color(err_sig.border)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    svg()
                        .path(IconName::ShieldAlert.path())
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(err_sig.ink),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(err_sig.ink)
                        .child("高危警告：完全自动（危险）将跳过所有权限与沙箱确认（agy 使用 dangerously-skip-permissions，Codex 使用 codex-full-access），命令与文件写入将直接执行。"),
                ),
        )
    })
}

fn render_delegation_routes_section(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let routes = window_view.snapshot().global_delegation_routes.clone();
    let exec_harness = routes.execute.harness.unwrap_or(HarnessKind::Codex);
    let exec_thinking = routes.execute.thinking_level;
    let review_mode = routes.review_mode;
    let review_thinking = routes.review.thinking_level;
    let require_distinct = routes.require_distinct_review_model;

    let routes_for_exec_h = routes.clone();
    let routes_for_exec_t = routes.clone();
    let routes_for_rev_mode = routes.clone();
    let routes_for_rev_t = routes.clone();
    let routes_for_distinct = routes.clone();

    let thinking_choices: &[(Option<ThinkingLevel>, &str)] = &[
        (None, "自动"),
        (Some(ThinkingLevel::Low), "低"),
        (Some(ThinkingLevel::Medium), "中"),
        (Some(ThinkingLevel::High), "高"),
        (Some(ThinkingLevel::XHigh), "极高"),
        (Some(ThinkingLevel::Max), "最大"),
    ];

    render_inspector_section(
        theme,
        "委派默认路线（执行 / 验收）",
        Some("控制 p4d-cli delegate start 省略参数时的默认目标 · 下次派工生效"),
    )
    // Row 1: Execute Route
    .child(render_inspector_row(
        theme,
        "执行模型（--route execute）",
        Some(SharedString::from("下次派工生效；切换引擎时自动清空下层不兼容模型")),
        render_segmented_tray(theme).children(
            HarnessKind::ALL
                .into_iter()
                .enumerate()
                .map(|(idx, harness)| {
                    let next_base = routes_for_exec_h.clone();
                    render_choice_pill(
                        ("settings-delegate-exec-harness", idx),
                        harness.label(),
                        exec_harness == harness,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let mut next = next_base.clone();
                        if next.execute.harness != Some(harness) {
                            next.execute.harness = Some(harness);
                            next.execute.model_id = None;
                            next.execute.thinking_level = None;
                        }
                        this.update_global_delegation_routes(next, cx);
                    }))
                }),
        ),
        false,
    ))
    .child(
        div()
            .py(px(8.))
            .border_b_1()
            .border_color(theme.line)
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(72.))
                            .flex_shrink_0()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child("执行模型"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                Input::new(window_view.delegate_exec_model_input())
                                    .text_size(px(theme.typo.ui_size)),
                            ),
                    )
                    .child(
                        div()
                            .id("settings-delegate-save-models")
                            .h(theme.space_control_h)
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line_strong)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_global_delegation_models_from_inputs(cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text)
                                    .child("保存模型"),
                            ),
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
                            .w(px(72.))
                            .flex_shrink_0()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child("执行思考"),
                    )
                    .children(thinking_choices.iter().enumerate().map(|(idx, &(lvl, label))| {
                        let next_base = routes_for_exec_t.clone();
                        render_choice_pill(
                            ("settings-delegate-exec-thinking", idx),
                            label,
                            exec_thinking == lvl,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let mut next = next_base.clone();
                            next.execute.thinking_level = lvl;
                            this.update_global_delegation_routes(next, cx);
                        }))
                    })),
            ),
    )
    // Row 2: Review Route
    .child(render_inspector_row(
        theme,
        "验收模式（--route review）",
        Some(SharedString::from(match review_mode {
            DelegationReviewMode::Manual => "本人确认：拒绝自动派发验收子会话，由用户直接验收",
            DelegationReviewMode::IndependentReadOnly => {
                "独立只读会话：仅 Codex 支持不可升级强只读沙箱隔离（Pi / agy 暂不可选）"
            }
        })),
        render_segmented_tray(theme)
            .child({
                let next_base = routes_for_rev_mode.clone();
                render_choice_pill(
                    "settings-delegate-review-manual",
                    "本人确认",
                    review_mode == DelegationReviewMode::Manual,
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut next = next_base.clone();
                    next.review_mode = DelegationReviewMode::Manual;
                    this.update_global_delegation_routes(next, cx);
                }))
            })
            .child({
                let next_base = routes_for_rev_mode;
                render_choice_pill(
                    "settings-delegate-review-readonly",
                    "独立只读会话",
                    review_mode == DelegationReviewMode::IndependentReadOnly,
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut next = next_base.clone();
                    next.review_mode = DelegationReviewMode::IndependentReadOnly;
                    next.review.harness = Some(HarnessKind::Codex);
                    this.update_global_delegation_routes(next, cx);
                }))
            }),
        review_mode == DelegationReviewMode::Manual,
    ))
    .when(
        review_mode == DelegationReviewMode::IndependentReadOnly,
        |sec| {
            sec.child(
                div()
                    .pt(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .w(px(72.))
                                    .flex_shrink_0()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child("验收引擎"),
                            )
                            .child(
                                render_choice_pill(
                                    "settings-delegate-rev-codex",
                                    "Codex（强只读）",
                                    true,
                                    theme,
                                ),
                            )
                            .child(
                                div()
                                    .id("settings-delegate-rev-unsupported")
                                    .px(px(8.))
                                    .h(px(26.))
                                    .rounded(theme.r_chip)
                                    .bg(theme.inset)
                                    .border_1()
                                    .border_color(theme.line)
                                    .flex()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .child("Pi / agy 暂不支持不可升级只读隔离"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .w(px(72.))
                                    .flex_shrink_0()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child("验收模型"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        Input::new(window_view.delegate_review_model_input())
                                            .text_size(px(theme.typo.ui_size)),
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
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .w(px(72.))
                                            .flex_shrink_0()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_muted)
                                            .child("验收思考"),
                                    )
                                    .children(thinking_choices.iter().enumerate().map(
                                        |(idx, &(lvl, label))| {
                                            let next_base = routes_for_rev_t.clone();
                                            render_choice_pill(
                                                ("settings-delegate-rev-thinking", idx),
                                                label,
                                                review_thinking == lvl,
                                                theme,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = next_base.clone();
                                                next.review.thinking_level = lvl;
                                                this.update_global_delegation_routes(next, cx);
                                            }))
                                        },
                                    )),
                            )
                            .child(
                                render_choice_pill(
                                    "settings-delegate-require-distinct-model",
                                    if require_distinct {
                                        "✓ 要求与执行不同模型"
                                    } else {
                                        "允许与执行同模型"
                                    },
                                    require_distinct,
                                    theme,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let mut next = routes_for_distinct.clone();
                                    next.require_distinct_review_model = !require_distinct;
                                    this.update_global_delegation_routes(next, cx);
                                })),
                            ),
                    ),
            )
        },
    )
}

fn render_new_session_default_model_card(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let prefs = current_ui_preferences(cx);
    let policy = prefs.new_session_model_policy;
    let selected_harness = window_view.default_model_harness();
    let models = snap.models_for_harness(selected_harness);
    let current_manual = prefs
        .manual_default_model(selected_harness)
        .map(str::to_string);
    let current_last = prefs.last_used_model(selected_harness).map(str::to_string);
    let has_manual = current_manual.is_some();
    let manual_saved = window_view.is_inline_checked("settings-save-manual-model");
    let success_sig = theme.signal(SignalPriority::Success);

    let mut card = render_section_card(theme, "新会话默认模型与默认思考档位")
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child("按引擎独立配置默认模型与默认思考档位；除非用户在提示词或调用参数中显式指定，否则新建会话与派发子会话（delegate start）均自动继承。"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.))
                .children(NewSessionModelPolicy::ALL.into_iter().enumerate().map(
                    |(idx, candidate)| {
                        render_choice_pill(
                            ("settings-default-model-policy", idx),
                            candidate.label(),
                            policy == candidate,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_new_session_model_policy(candidate, cx);
                        }))
                    },
                )),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child(policy.desc()),
        );

    match policy {
        NewSessionModelPolicy::FollowLast => {
            let mut summary_box = div()
                .p(px(10.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(render_field_label(theme, "各引擎上一次选用模型（自动记录）"));
            for harness in HarnessKind::ALL {
                let recorded = prefs
                    .last_used_model(harness)
                    .map(str::to_string)
                    .unwrap_or_else(|| "尚未记录（回退默认首个模型）".to_string());
                summary_box = summary_box.child(render_kv_row(
                    theme,
                    harness.label(),
                    recorded,
                    prefs.last_used_model(harness).is_some(),
                ));
            }
            card = card.child(summary_box);
        }
        NewSessionModelPolicy::Manual => {
            let harness_tabs = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.))
                        .children(
                            HarnessKind::ALL
                                .into_iter()
                                .enumerate()
                                .map(|(idx, harness)| {
                                    let label = match prefs.manual_default_model(harness) {
                                        Some(id) => format!("{} · {}", harness.label(), id),
                                        None => harness.label().to_string(),
                                    };
                                    render_choice_pill(
                                        ("settings-manual-model-harness", idx),
                                        label,
                                        selected_harness == harness,
                                        theme,
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_default_model_harness(harness, window, cx);
                                    }))
                                }),
                        ),
                )
                .child(
                    div()
                        .id("settings-sync-harness-models")
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line_strong)
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .flex_shrink_0()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.refresh_harness_models_from_settings(selected_harness, cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text)
                                .child(format!("同步 {} 模型", selected_harness.label())),
                        ),
                );

            let mut model_pills = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.))
                .child(
                    render_choice_pill(
                        "settings-manual-model-none",
                        "未指定（自动回退）",
                        !has_manual,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_manual_default_model(selected_harness, None, window, cx);
                    })),
                );

            for (idx, opt) in models.iter().enumerate() {
                let opt_id = opt.id.clone();
                let is_selected = current_manual
                    .as_deref()
                    .is_some_and(|cur| cur.eq_ignore_ascii_case(&opt.id));
                let pill_label = if opt.label.eq_ignore_ascii_case(&opt.id) {
                    opt.label.clone()
                } else {
                    format!("{} ({})", opt.label, opt.id)
                };
                model_pills = model_pills.child(
                    render_choice_pill(
                        ("settings-manual-model-opt", idx),
                        pill_label,
                        is_selected,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_manual_default_model(
                            selected_harness,
                            Some(opt_id.clone()),
                            window,
                            cx,
                        );
                    })),
                );
            }

            let manual_input_row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            Input::new(window_view.manual_model_input())
                                .text_size(px(theme.typo.ui_size)),
                        ),
                )
                .child(
                    div()
                        .id("settings-save-manual-model")
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(if manual_saved {
                            success_sig.bg
                        } else {
                            theme.ink
                        })
                        .when(manual_saved, |b| {
                            b.border_1().border_color(success_sig.border)
                        })
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_manual_default_model_input(window, cx);
                        }))
                        .when(manual_saved, |b| {
                            b.child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(11.))
                                    .text_color(success_sig.ink),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(if manual_saved {
                                    success_sig.ink
                                } else {
                                    theme.ink_fg
                                })
                                .child(if manual_saved { "已应用" } else { "应用模型" }),
                        ),
                )
                .when(has_manual, |row| {
                    row.child(
                        div()
                            .id("settings-clear-manual-model")
                            .h(px(28.))
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_manual_default_model(
                                    selected_harness,
                                    None,
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child("清空"),
                            ),
                    )
                });

            card = card.child(
                div()
                    .p(px(10.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(harness_tabs)
                    .child(render_field_label(theme, "从已同步/已知模型中选择"))
                    .child(model_pills)
                    .child(render_field_label(theme, "或直接指定模型 ID（留空清空）"))
                    .child(manual_input_row)
                    .child(render_kv_row(
                        theme,
                        "该引擎最近一次选用模型",
                        current_last
                            .clone()
                            .unwrap_or_else(|| "尚未记录".to_string()),
                        current_last.is_some(),
                    )),
            );
        }
    }

    let mut thinking_box = div()
        .p(px(10.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(render_field_label(
            theme,
            "各引擎默认思考档位（新会话与 delegate start 自动继承）",
        ));

    for harness in HarnessKind::ALL {
        let current_thinking = prefs.default_thinking_level(harness);
        let effective_model_summary = prefs
            .desired_new_session_model(harness)
            .map(|id| format!("默认模型：{id}"))
            .unwrap_or_else(|| "默认模型：自动回退".to_string());
        let thinking_summary = current_thinking
            .map(|lvl| format!("当前思考：{}", lvl.label()))
            .unwrap_or_else(|| "当前思考：未指定（默认）".to_string());
        let key = harness.code();

        let mut pills = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(6.))
            .child(
                render_choice_pill(
                    SharedString::from(format!("settings-default-thinking-{key}-none")),
                    "未指定",
                    current_thinking.is_none(),
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_default_thinking_level(harness, None, cx);
                })),
            );

        for &level in ThinkingLevel::ALL {
            let level_code = level.code();
            pills = pills.child(
                render_choice_pill(
                    SharedString::from(format!("settings-default-thinking-{key}-{level_code}")),
                    level.label(),
                    current_thinking == Some(level),
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_default_thinking_level(harness, Some(level), cx);
                })),
            );
        }

        thinking_box = thinking_box.child(
            div()
                .pt(px(8.))
                .border_t_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(6.))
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
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .flex_shrink_0()
                                        .child(harness.label()),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .truncate()
                                        .child(effective_model_summary),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child(thinking_summary),
                        ),
                )
                .child(pills),
        );
    }

    card = card.child(thinking_box);

    card
}

fn render_engine_probe_row(
    harness: HarnessKind,
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let probe = window_view.engine_probe(harness);
    let reclaim = snap.process_reclaim.get(&harness);
    let path_input = window_view.harness_path_input(harness);

    let (found, resolved_path, source_label, has_custom) = match probe {
        Some(p) => (
            p.found_path.is_some(),
            p.found_path
                .clone()
                .unwrap_or_else(|| "未在本机探测到可执行文件".to_string()),
            p.source_label
                .clone()
                .unwrap_or_else(|| "未发现".to_string()),
            p.custom_override.is_some(),
        ),
        None => (false, "未探测".to_string(), "未探测".to_string(), false),
    };

    let status_sig = theme.signal(if found {
        SignalPriority::Success
    } else {
        SignalPriority::Error
    });

    let runtime_status = match reclaim {
        Some(r) if r.process_running => {
            format!("运行中 · {} 子进程", r.alive_child_processes)
        }
        Some(r) => format!("待命 · {}", r.message),
        None => "待机（按需懒启动）".to_string(),
    };

    let key = harness.code();
    div()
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
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(harness.label()),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(status_sig.bg)
                                .border_1()
                                .border_color(status_sig.border)
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(status_sig.ink)
                                        .child(if found {
                                            format!("已发现 ({source_label})")
                                        } else {
                                            "未发现".to_string()
                                        }),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .font_features(theme.tabular_nums())
                        .child(runtime_status),
                ),
        )
        .child(render_kv_row(theme, "解析路径", resolved_path, true))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div().flex_1().min_w(px(0.)).child(
                        Input::new(path_input).text_size(px(theme.typo.ui_size)),
                    ),
                )
                .child({
                    let path_saved = window_view
                        .is_inline_checked(&format!("settings-save-path-{key}"));
                    let sig = theme.signal(SignalPriority::Success);
                    div()
                        .id(SharedString::from(format!("settings-save-path-{key}")))
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(if path_saved { sig.bg } else { theme.ink })
                        .when(path_saved, |b| b.border_1().border_color(sig.border))
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.save_harness_binary_path(harness, window, cx);
                        }))
                        .when(path_saved, |b| {
                            b.child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(11.))
                                    .text_color(sig.ink),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(if path_saved { sig.ink } else { theme.ink_fg })
                                .child(if path_saved { "已保存" } else { "保存路径" }),
                        )
                })
                .when(has_custom, |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!("settings-reset-path-{key}")))
                            .h(px(28.))
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.reset_harness_binary_path(harness, window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child("恢复自动"),
                            ),
                    )
                }),
        )
}

fn render_slash_template_manager_card(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let templates = &snap.slash_templates;
    let editing_name = window_view.tpl_editing_original_name().map(str::to_string);
    let is_editing = editing_name.is_some();
    let selected_harness = window_view.tpl_harness();
    let selected_thinking = window_view.tpl_thinking();

    render_section_card(theme, "本地 `/` 提示词模板管理（V3-10）")
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("严格支持可选 3 字段头（harness / model / thinking），保存或删除后立即同步主窗 `/` 补全菜单。"),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .flex_shrink_0()
                        .child(format!("{} 个模板", templates.len())),
                ),
        )
        .child(
            div()
                .w_full()
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                // Left list column
                .child(
                    div()
                        .w(px(196.))
                        .flex_shrink_0()
                        .border_r_1()
                        .border_color(theme.line)
                        .p(px(8.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("settings-btn-new-slash-template")
                                .h(px(28.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line_strong)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap(px(5.))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.begin_new_slash_template(window, cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::Plus.path())
                                        .size(px(12.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("新建模板"),
                                ),
                        )
                        .when(templates.is_empty(), |col| {
                            col.child(
                                div()
                                    .px(px(6.))
                                    .py(px(10.))
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_ghost)
                                    .child("暂无本地模板"),
                            )
                        })
                        .children(templates.iter().enumerate().map(|(idx, tpl)| {
                            let active = editing_name.as_deref() == Some(tpl.name.as_str());
                            let edit_tpl = tpl.clone();
                            let cfg = tpl.config_summary();
                            div()
                                .id(("settings-tpl-item", idx))
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .when(active, |r| r.bg(theme.active))
                                .when(!active, |r| r.hover(|s| s.bg(theme.hover)))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.edit_slash_template(edit_tpl.clone(), window, cx);
                                }))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(tpl.display_command()),
                                )
                                .when(!tpl.description.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_muted)
                                            .truncate()
                                            .child(tpl.description.clone()),
                                    )
                                })
                                .when_some(cfg, |row, summary| {
                                    row.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .child(summary),
                                    )
                                })
                        })),
                )
                // Right form editor
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .p(px(12.))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .w(px(150.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(render_field_label(theme, "命令名（不含 /）"))
                                        .child(
                                            Input::new(window_view.tpl_name_input())
                                                .text_size(px(theme.typo.ui_size)),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(render_field_label(theme, "简介（可选）"))
                                        .child(
                                            Input::new(window_view.tpl_desc_input())
                                                .text_size(px(theme.typo.ui_size)),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(render_field_label(theme, "1/3 · harness（可选）"))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .gap(px(5.))
                                        .children(
                                            [
                                                (None, "不指定"),
                                                (Some(HarnessKind::Codex), "Codex"),
                                                (Some(HarnessKind::Pi), "Pi"),
                                                (Some(HarnessKind::Agy), "agy"),
                                                (Some(HarnessKind::OpenCode), "OpenCode"),
                                                (Some(HarnessKind::QwenCode), "Qwen Code"),
                                                (Some(HarnessKind::Kilo), "Kilo"),
                                                (Some(HarnessKind::Omp), "OMP"),
                                                (Some(HarnessKind::Cline), "Cline"),
                                            ]
                                            .into_iter()
                                            .enumerate()
                                            .map(|(i, (val, label))| {
                                                render_choice_pill(
                                                    ("settings-tpl-harness", i),
                                                    label,
                                                    selected_harness == val,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_slash_template_harness(val, cx);
                                                }))
                                            }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(render_field_label(theme, "2/3 · model（可选模型 ID）"))
                                .child(
                                    Input::new(window_view.tpl_model_input())
                                        .text_size(px(theme.typo.ui_size)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(render_field_label(theme, "3/3 · thinking（可选思考档位）"))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .gap(px(5.))
                                        .children(
                                            std::iter::once((None, "不指定"))
                                                .chain(
                                                    ThinkingLevel::ALL
                                                        .iter()
                                                        .map(|&lvl| (Some(lvl), lvl.label())),
                                                )
                                                .enumerate()
                                                .map(|(i, (val, label))| {
                                                render_choice_pill(
                                                    ("settings-tpl-thinking", i),
                                                    label,
                                                    selected_thinking == val,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_slash_template_thinking(val, cx);
                                                }))
                                            }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(render_field_label(
                                    theme,
                                    "提示词正文（可粘贴含 --- 3 字段头的 Markdown）",
                                ))
                                .child(
                                    div()
                                        .rounded(theme.r_control)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.line)
                                        .p(px(6.))
                                        .child(
                                            Textarea::new(window_view.tpl_body_textarea())
                                                .appearance(false)
                                                .bordered(false)
                                                .text_size(px(theme.typo.ui_size)),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .pt(px(2.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div().when(is_editing, |wrap| {
                                        let del_name = editing_name.clone().unwrap_or_default();
                                        let del_sig = theme.signal(SignalPriority::Error);
                                        wrap.child(
                                            div()
                                                .id("settings-btn-delete-slash-template")
                                                .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                                .px(px(10.))
                                                .h(px(28.))
                                                .rounded(theme.r_control)
                                                .bg(del_sig.bg)
                                                .border_1()
                                                .border_color(del_sig.border)
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(del_sig.dot.opacity(0.22)))
                                                .active(|s| s.bg(theme.press_danger_bg()))
                                                .on_click(cx.listener(
                                                    move |this, _, _, cx| {
                                                        this.request_delete_slash_template(
                                                            del_name.clone(),
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .flex()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(del_sig.ink)
                                                        .child("删除模板"),
                                                ),
                                        )
                                    }),
                                )
                                .child({
                                    let tpl_saved = window_view
                                        .is_inline_checked("settings-btn-save-slash-template");
                                    let sig = theme.signal(SignalPriority::Success);
                                    div()
                                        .id("settings-btn-save-slash-template")
                                        .px(px(12.))
                                        .h(px(28.))
                                        .rounded(theme.r_control)
                                        .bg(if tpl_saved { sig.bg } else { theme.ink })
                                        .when(tpl_saved, |b| b.border_1().border_color(sig.border))
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .active(|s| s.bg(theme.press_ink_bg()))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.save_slash_template_form(window, cx);
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.))
                                        .when(tpl_saved, |b| {
                                            b.child(
                                                svg()
                                                    .path(IconName::Check.path())
                                                    .size(px(11.))
                                                    .text_color(sig.ink),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(if tpl_saved {
                                                    sig.ink
                                                } else {
                                                    theme.ink_fg
                                                })
                                                .child(if tpl_saved {
                                                    "已保存"
                                                } else if is_editing {
                                                    "保存修改"
                                                } else {
                                                    "创建模板"
                                                }),
                                        )
                                }),
                        ),
                ),
        )
}
