//! Right-side AI assistant floating panel: chat transcript, model picker backed by
//! `GET {base_url}/models`, models.dev metadata/reasoning-level auto-fill, message composer,
//! and one-click saving of AI-generated FloatSuite plugin code blocks into `.floatsuite/plugins/`.

use cpui::{IconName, Ui};

use crate::state::{AiRole, FloatSuiteApp};
use crate::views::{
    CARD_RADIUS, TopBarChrome, card_border, card_shadow, sidebar_bg, with_chrome_icons,
};

/// User actions emitted by the AI panel and dispatched by the workbench host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiSidebarAction {
    Send,
    Clear,
    SavePlugin,
    OpenConfig,
    Close,
    RefreshModels,
    RefreshModelInfo,
    SelectModel(String),
    SetReasoning(String),
}

fn format_token_count(n: u64) -> String {
    if n >= 1_000_000 {
        let millions = n as f64 / 1_000_000.0;
        if (millions.fract()).abs() < 0.005 {
            format!("{}M", millions.round() as u64)
        } else {
            format!("{millions:.1}M")
        }
    } else if n >= 1000 {
        format!("{}K", n / 1000)
    } else {
        n.to_string()
    }
}

fn reasoning_label(level: &str) -> &str {
    match level {
        "none" => "关闭",
        "minimal" => "极低",
        "low" => "低",
        "medium" => "中",
        "high" => "高",
        "max" => "最高",
        other => other,
    }
}

/// Renders the right-side AI assistant floating card (same Winc card chrome as the left sidebar).
pub fn show_ai_panel(
    app: &mut FloatSuiteApp,
    chrome: TopBarChrome,
    ui: &mut Ui<'_>,
) -> Option<AiSidebarAction> {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let border = card_border(is_dark);
    let shadow = card_shadow(is_dark);
    let mut action: Option<AiSidebarAction> = None;

    let (has_workspace, base_url, api_key, model, reasoning_effort) = match app.workspace.as_ref() {
        Some(ws) => (
            true,
            ws.config.ai_base_url.clone(),
            ws.config.ai_api_key.clone(),
            ws.config.ai_model.clone(),
            ws.config.ai_reasoning_effort.clone(),
        ),
        None => (
            false,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ),
    };
    let sending = app.ai.sending;
    let input_ready = !app.ai.input.trim().is_empty();
    let messages = app.ai.messages.clone();
    let last_error = app.ai.last_error.clone();
    let plugin_draft = app.ai.plugin_draft.clone();
    let models = app.ai.models.clone();
    let models_loading = app.ai.models_loading;
    let models_error = app.ai.models_error.clone();
    let model_info = app.ai.model_info.clone();
    let model_info_loading = app.ai.model_info_loading;
    let model_info_error = app.ai.model_info_error.clone();
    let model_info_not_found = app.ai.model_info_not_found;

    ui.column()
        .fill()
        .bg(sidebar_bg(is_dark))
        .rounded(CARD_RADIUS)
        .shadow(3.0, 0.5, shadow)
        .when(is_dark, |c| c.border(1.0, border))
        .overflow_hidden()
        .children(|ui| {
            // Top row aligned with the left sidebar card chrome: title + model + clear + close.
            ui.row()
                .w_fill()
                .h(chrome.height)
                .pl(12)
                .pr(8)
                .gap(6)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::MessageSquare).text_color(t.accent);
                    ui.text("AI 助手").text_size(12.5);
                    if !model.is_empty() {
                        ui.text(format_args!("{model}"))
                            .text_size(10.5)
                            .mono()
                            .muted()
                            .truncate();
                    }
                    ui.spacer();
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("清空 AI 对话")
                            .icon(IconName::Trash)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("清空 AI 对话")
                            .tooltip("清空对话")
                            .clicked()
                        {
                            action = Some(AiSidebarAction::Clear);
                        }
                        if ui
                            .button("收起 AI 面板")
                            .icon(IconName::CollapseRight)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("收起 AI 面板")
                            .tooltip("收起 AI 面板")
                            .clicked()
                        {
                            action = Some(AiSidebarAction::Close);
                        }
                    });
                });
            ui.separator();

            if !has_workspace {
                ui.column().w_fill().px(10).py(8).children(|ui| {
                    ui.text("打开一个工作区后即可使用 AI 助手与插件生成")
                        .text_size(11.5)
                        .muted();
                });
            } else if api_key.is_empty() && base_url.contains("api.openai.com") {
                ui.row()
                    .w_fill()
                    .px(10)
                    .py(5)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.text("尚未配置 API Key").text_size(11.5).muted();
                        ui.spacer();
                        if ui
                            .button("配置 ai.toml")
                            .small()
                            .outline()
                            .aria_label("打开 AI 配置")
                            .clicked()
                        {
                            action = Some(AiSidebarAction::OpenConfig);
                        }
                    });
            }

            // Model picker from GET {base_url}/models + manual refresh.
            if has_workspace {
                ui.column().w_fill().px(10).py(6).gap(4).children(|ui| {
                    ui.row().w_fill().gap(4).items_center().children(|ui| {
                        let mut options: Vec<(String, String)> = models
                            .iter()
                            .map(|id| (id.clone(), id.clone()))
                            .collect();
                        let mut picked = model.clone();
                        if !picked.is_empty() && !options.iter().any(|(value, _)| value == &picked) {
                            options.insert(0, (picked.clone(), picked.clone()));
                        }
                        if options.is_empty() {
                            ui.text(format_args!(
                                "模型: {}",
                                if picked.is_empty() { "未设置" } else { picked.as_str() }
                            ))
                            .text_size(11.5)
                            .mono()
                            .truncate();
                        } else if ui
                            .select(&mut picked, &options)
                            .small()
                            .w_fill()
                            .aria_label("AI 模型选择")
                            .changed()
                        {
                            action = Some(AiSidebarAction::SelectModel(picked.clone()));
                        }
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("刷新模型列表")
                                .icon(IconName::Refresh)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("刷新模型列表")
                                .tooltip("从 API URL 获取模型列表 (GET /models)")
                                .clicked()
                            {
                                action = Some(AiSidebarAction::RefreshModels);
                            }
                        });
                    });
                    if models_loading {
                        ui.text("正在从 API 获取模型列表…")
                            .text_size(11.0)
                            .muted();
                    } else if let Some(err) = models_error.as_deref() {
                        ui.row().w_fill().gap(4).items_center().children(|ui| {
                            ui.text(format_args!("{err}"))
                                .text_size(11.0)
                                .text_color(t.danger)
                                .truncate();
                            with_chrome_icons(ui, |ui| {
                                if ui
                                    .button("重试获取模型")
                                    .small()
                                    .ghost()
                                    .aria_label("重试获取模型")
                                    .clicked()
                                {
                                    action = Some(AiSidebarAction::RefreshModels);
                                }
                            });
                        });
                    }
                });

                // models.dev metadata card: parameters + reasoning tier selector.
                if let Some(info) = model_info.as_ref() {
                    ui.column().w_fill().px(10).pb(6).gap(4).children(|ui| {
                        ui.row().w_fill().gap(4).items_center().children(|ui| {
                            ui.icon(IconName::Info).text_color(t.muted_foreground);
                            ui.text(format_args!("{} · {}", info.provider, info.name))
                                .text_size(11.0)
                                .muted()
                                .truncate();
                            ui.spacer();
                            with_chrome_icons(ui, |ui| {
                                if ui
                                    .button("刷新模型参数")
                                    .icon(IconName::Refresh)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("刷新模型参数")
                                    .tooltip("重新从 models.dev 匹配模型参数")
                                    .clicked()
                                {
                                    action = Some(AiSidebarAction::RefreshModelInfo);
                                }
                            });
                        });
                        let mut metrics: Vec<String> = Vec::new();
                        if let Some(context) = info.limit_context {
                            metrics.push(format!("上下文 {}", format_token_count(context)));
                        }
                        if let Some(output) = info.limit_output {
                            metrics.push(format!("输出 {}", format_token_count(output)));
                        }
                        if let (Some(cost_in), Some(cost_out)) =
                            (info.cost_input, info.cost_output)
                        {
                            metrics.push(format!("${cost_in:.2}/${cost_out:.2} 每 1M"));
                        }
                        if !metrics.is_empty() {
                            ui.text(format_args!("{}", metrics.join(" · ")))
                                .text_size(10.5)
                                .muted();
                        }
                        let mut caps: Vec<String> = Vec::new();
                        if !info.modalities_input.is_empty() {
                            caps.push(format!(
                                "输入 {}",
                                info.modalities_input.join("/")
                            ));
                        }
                        if info.temperature {
                            caps.push("温度可调".to_owned());
                        }
                        if info.tool_call {
                            caps.push("工具调用".to_owned());
                        }
                        if info.reasoning {
                            caps.push("推理模型".to_owned());
                        }
                        if !caps.is_empty() {
                            ui.text(format_args!("{}", caps.join(" · ")))
                                .text_size(10.5)
                                .muted();
                        }
                        if !info.reasoning_options.is_empty() {
                            ui.row().w_fill().gap(4).items_center().children(|ui| {
                                ui.text("推理档位").text_size(11.0).muted();
                                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                    for level in &info.reasoning_options {
                                        let active = reasoning_effort == *level;
                                        let btn = if active {
                                            ui.button(reasoning_label(level)).small().outline()
                                        } else {
                                            ui.button(reasoning_label(level)).small().ghost()
                                        };
                                        if btn.clicked() {
                                            action = Some(AiSidebarAction::SetReasoning(
                                                level.clone(),
                                            ));
                                        }
                                    }
                                });
                            });
                        }
                    });
                } else if model_info_loading {
                    ui.row().w_fill().px(10).pb(6).gap(6).items_center().children(|ui| {
                        ui.text("正在从 models.dev 匹配模型参数与推理档位…")
                            .text_size(11.0)
                            .muted();
                    });
                } else if let Some(err) = model_info_error.as_deref() {
                    ui.row().w_fill().px(10).pb(6).gap(4).items_center().children(|ui| {
                        ui.text(format_args!("models.dev: {err}"))
                            .text_size(11.0)
                            .text_color(t.danger)
                            .truncate();
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("重试匹配参数")
                                .small()
                                .ghost()
                                .aria_label("重试匹配参数")
                                .clicked()
                            {
                                action = Some(AiSidebarAction::RefreshModelInfo);
                            }
                        });
                    });
                } else if model_info_not_found {
                    ui.row().w_fill().px(10).pb(6).gap(4).items_center().children(|ui| {
                        ui.text("models.dev 未收录该模型，可在 ai.toml 手动填写参数")
                            .text_size(11.0)
                            .muted();
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("重试匹配参数")
                                .small()
                                .ghost()
                                .aria_label("重试匹配参数")
                                .clicked()
                            {
                                action = Some(AiSidebarAction::RefreshModelInfo);
                            }
                        });
                    });
                }
            }

            // Scrollable transcript
            ui.scroll().w_fill().h_fill().px(10).py(8).children(|ui| {
                ui.column().w_fill().gap(10).children(|ui| {
                    if messages.is_empty() {
                        ui.column().w_fill().py(8).gap(6).children(|ui| {
                            ui.text("可以和我聊 HTTP 调试，也可以让我写一个 FloatSuite 插件。")
                                .text_size(12.0)
                                .muted();
                            ui.text("生成的插件代码会出现在这里，一键保存到 .floatsuite/plugins/ 后立即热重载。")
                                .text_size(12.0)
                                .muted();
                        });
                    } else {
                        for (idx, msg) in messages.iter().enumerate() {
                            let is_user = msg.role == AiRole::User;
                            let bubble_bg = if is_user {
                                t.accent.alpha(if is_dark { 0.24 } else { 0.10 })
                            } else {
                                t.muted
                            };
                            ui.key(("ai_chat_msg", idx), |ui| {
                                ui.column().w_fill().gap(3).children(|ui| {
                                    ui.text(if is_user { "你" } else { "AI" })
                                        .text_size(10.5)
                                        .muted();
                                    ui.column()
                                        .w_fill()
                                        .px(9)
                                        .py(7)
                                        .rounded(8)
                                        .bg(bubble_bg)
                                        .children(|ui| {
                                            ui.text(format_args!("{}", msg.content))
                                                .text_size(12.5)
                                                .line_height(19.0);
                                        });
                                });
                            });
                        }
                    }
                    if sending {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.text("AI 正在思考…").text_size(12.0).muted();
                        });
                    }
                });
            });

            if let Some(err) = last_error.as_deref() {
                ui.row().w_fill().px(10).py(5).children(|ui| {
                    ui.text(format_args!("{err}"))
                        .text_size(11.5)
                        .text_color(t.danger);
                });
            }

            if let Some(draft) = plugin_draft.as_ref() {
                ui.column()
                    .w_fill()
                    .px(10)
                    .py(5)
                    .gap(5)
                    .children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::FileCode).text_color(t.accent);
                            ui.text(format_args!("插件代码：{}", draft.file_name))
                                .text_size(11.5)
                                .truncate();
                        });
                        if ui
                            .button("保存为插件并热重载")
                            .icon(IconName::Plug)
                            .small()
                            .primary()
                            .w_fill()
                            .aria_label("保存 AI 插件")
                            .clicked()
                        {
                            action = Some(AiSidebarAction::SavePlugin);
                        }
                    });
            }

            ui.separator();

            // Composer
            ui.column().w_fill().px(10).py(8).gap(6).children(|ui| {
                ui.text_input(&mut app.ai.input)
                    .placeholder("和 AI 聊聊，或让它写个插件…")
                    .multiline(3)
                    .max_rows(6)
                    .w_fill()
                    .aria_label("AI 输入框");
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    if has_workspace {
                        ui.text(format_args!("{base_url}"))
                            .text_size(10.5)
                            .muted()
                            .truncate();
                    }
                    ui.spacer();
                    if ui
                        .button(if sending { "思考中…" } else { "发送" })
                        .icon(IconName::Send)
                        .small()
                        .primary()
                        .disabled(sending || !input_ready)
                        .aria_label("发送 AI 消息")
                        .clicked()
                    {
                        action = Some(AiSidebarAction::Send);
                    }
                });
            });
        });

    action
}
