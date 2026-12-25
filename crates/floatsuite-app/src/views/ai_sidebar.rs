//! Right-side Winc AI assistant floating panel: slim single-row header, centered starter empty
//! state, editorial streaming conversation with collapsible reasoning and Markdown/syntax code
//! cards, and a unified floating composer with inline model/reasoning picker and HTTP context
//! attachment.

use cpui::{Align, Color, IconName, Side, Ui};

use crate::actions::{Cmd, cmd_shortcut_label};
use crate::state::{AiRole, FloatSuiteApp, SettingsSection};
use crate::views::markdown::{MarkdownAction, show_markdown};
use crate::views::{
    CARD_RADIUS, TopBarChrome, card_border, card_shadow, show_quiet_empty, sidebar_bg,
    with_chrome_icons,
};

/// User actions emitted by the AI panel and dispatched by the workbench host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiSidebarAction {
    Send,
    SendStarter { prompt: String, attach_context: bool },
    Stop,
    Clear,
    Regenerate,
    ToggleContext,
    RemoveContext,
    SavePluginCode { file_name: String, source: String },
    CopyText(String),
    ToggleReasoning(u64),
    OpenSettings(SettingsSection),
    Close,
    RefreshModels,
    RefreshModelInfo,
    SelectModel(String),
    SetReasoning(String),
}

/// Formats a token count cleanly (e.g., `128000` → `128K`, `1000000` → `1M`).
pub(crate) fn format_token_count(n: u64) -> String {
    if n >= 1_000_000 {
        let millions = n as f64 / 1_000_000.0;
        if millions.fract().abs() < 0.005 {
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

/// Maps OpenAI/models.dev `reasoning_effort` values to crisp Chinese labels.
pub(crate) fn reasoning_label(level: &str) -> &str {
    match level {
        "" => "默认",
        "none" => "关闭",
        "minimal" => "极低",
        "low" => "低",
        "medium" => "中",
        "high" => "高",
        "max" => "最高",
        other => other,
    }
}

fn compact_model_label(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return "选择模型".to_owned();
    }
    let short = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if short.chars().count() > 16 {
        let mut s: String = short.chars().take(15).collect();
        s.push('…');
        s
    } else {
        short.to_owned()
    }
}

fn looks_like_cloud_without_key(base_url: &str, api_key: &str) -> bool {
    if !api_key.trim().is_empty() {
        return false;
    }
    let lower = base_url.to_ascii_lowercase();
    lower.contains("api.openai.com")
        || lower.contains("api.deepseek.com")
        || lower.contains("openrouter.ai")
        || lower.contains("api.anthropic.com")
}

/// Renders the right-side Winc AI assistant floating card.
pub fn show_ai_panel(
    app: &mut FloatSuiteApp,
    chrome: TopBarChrome,
    ui: &mut Ui<'_>,
) -> Option<AiSidebarAction> {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let border = card_border(is_dark);
    let shadow = card_shadow(is_dark);
    let toggle_ai_key = cmd_shortcut_label(ui, Cmd::ToggleAiPanel);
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
    let models = app.ai.models.clone();
    let models_loading = app.ai.models_loading;
    let models_error = app.ai.models_error.clone();
    let model_info = app.ai.model_info.clone();
    let model_info_loading = app.ai.model_info_loading;
    let model_info_error = app.ai.model_info_error.clone();
    let model_info_not_found = app.ai.model_info_not_found;
    let attached_label = app.ai.attached_context.as_ref().map(|c| c.label.clone());
    let has_active_ctx = has_workspace && app.capture_active_ai_context().is_some();

    let composer_bg = if is_dark {
        Color::hex(0x1e232d)
    } else {
        Color::hex(0xffffff)
    };
    let starter_bg = if is_dark {
        Color::hex(0x212733)
    } else {
        Color::hex(0xf4f6fa)
    };
    let starter_hover = if is_dark {
        Color::hex(0x28303e)
    } else {
        Color::hex(0xebeef5)
    };

    ui.column()
        .fill()
        .bg(sidebar_bg(is_dark))
        .rounded(CARD_RADIUS)
        .shadow(3.0, 0.5, shadow)
        .when(is_dark, |c| c.border(1.0, border))
        .overflow_hidden()
        .children(|ui| {
            // 1) Slim single-row header aligned with the left sidebar & tab bar chrome.
            ui.row()
                .w_fill()
                .h(chrome.height)
                .pl(12)
                .pr(8)
                .gap(6)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::MessageSquare).size(14).text_color(t.accent);
                    ui.text("AI 助手").text_size(12.5);
                    ui.spacer();
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("清空 AI 对话")
                            .icon(IconName::Trash)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(messages.is_empty() && !sending)
                            .aria_label("清空 AI 对话")
                            .tooltip("新对话 / 清空记录")
                            .clicked()
                        {
                            action = Some(AiSidebarAction::Clear);
                        }
                        if ui
                            .button("AI 设置")
                            .icon(IconName::Settings)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("打开 AI 配置")
                            .tooltip("打开 AI 助手设置")
                            .clicked()
                        {
                            action = Some(AiSidebarAction::OpenSettings(SettingsSection::Ai));
                        }
                        if ui
                            .button("收起 AI 面板")
                            .icon(IconName::CollapseRight)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("收起 AI 面板")
                            .tooltip(format_args!("收起 AI 面板 ({toggle_ai_key})"))
                            .clicked()
                        {
                            action = Some(AiSidebarAction::Close);
                        }
                    });
                });
            ui.separator();

            // 2) Actionable banner ONLY when a cloud endpoint is missing its API key.
            if has_workspace && looks_like_cloud_without_key(&base_url, &api_key) {
                ui.row()
                    .w_fill()
                    .px(12)
                    .py(7)
                    .gap(8)
                    .items_center()
                    .bg(t.warning.alpha(if is_dark { 0.14 } else { 0.10 }))
                    .children(|ui| {
                        ui.text("尚未配置 API Key").text_size(11.5);
                        ui.spacer();
                        if ui
                            .button("去配置")
                            .small()
                            .outline()
                            .aria_label("配置 API Key")
                            .clicked()
                        {
                            action = Some(AiSidebarAction::OpenSettings(SettingsSection::Ai));
                        }
                    });
            }

            // 3) Main scrollable conversation / centered empty state.
            ui.scroll().w_fill().h_fill().px(12).py(12).children(|ui| {
                if !has_workspace {
                    ui.column().w_fill().py(48).center().children(|ui| {
                        show_quiet_empty(
                            ui,
                            IconName::MessageSquare,
                            "打开工作区后即可使用 AI 助手与插件生成",
                        );
                    });
                } else if messages.is_empty() {
                    ui.column()
                        .w_fill()
                        .pt(28)
                        .pb(16)
                        .gap(16)
                        .items_center()
                        .children(|ui| {
                            ui.column().items_center().gap(6).children(|ui| {
                                ui.row()
                                    .size(36, 36)
                                    .rounded(10)
                                    .bg(t.accent.alpha(if is_dark { 0.18 } else { 0.10 }))
                                    .center()
                                    .children(|ui| {
                                        ui.icon(IconName::MessageSquare)
                                            .size(18)
                                            .text_color(t.accent);
                                    });
                                ui.text("HTTP 调试与插件助手").text_size(14.0);
                                ui.text("分析抓包流量，或生成即时热重载的 QuickJS 插件")
                                    .text_size(11.5)
                                    .muted();
                            });

                            let starters: Vec<(&str, &str, bool)> = vec![
                                if has_active_ctx {
                                    (
                                        "分析当前选中的请求与响应",
                                        "请分析我附带的 HTTP 请求与响应，指出潜在问题、鉴权方式与可调试点。",
                                        true,
                                    )
                                } else {
                                    (
                                        "帮我排查一个 HTTP 401 / 403 请求",
                                        "我抓到一个返回 401/403 的 API 请求，应该按什么顺序排查请求头、Cookie 与签名？",
                                        false,
                                    )
                                },
                                (
                                    "写一个自动注入认证 Header 的插件",
                                    "请帮我写一个 FloatSuite 插件，对 api.example.com 的请求自动注入 X-Auth-Token 请求头。",
                                    false,
                                ),
                                (
                                    "写一个标记慢响应并打标签的插件",
                                    "请帮我写一个 FloatSuite 插件，在 onResponse 中检查响应状态码和体大小，为异常响应打标签并写备注。",
                                    false,
                                ),
                            ];

                            ui.column().w_fill().gap(6).children(|ui| {
                                for (s_idx, (label, prompt, attach)) in starters.iter().enumerate() {
                                    ui.key(("ai_starter", s_idx), |ui| {
                                        let row_resp = ui
                                            .row()
                                            .w_fill()
                                            .px(11)
                                            .py(8)
                                            .gap(8)
                                            .items_center()
                                            .rounded(8)
                                            .bg(starter_bg)
                                            .border(1, t.border)
                                            .hover(|s| s.bg(starter_hover))
                                            .children_with_response(|ui| {
                                                if *attach {
                                                    ui.icon(IconName::Zap)
                                                        .size(13)
                                                        .text_color(t.accent);
                                                }
                                                ui.text(*label)
                                                    .text_size(12.0)
                                                    .w_fill()
                                                    .truncate();
                                                ui.icon(IconName::ChevronRight)
                                                    .size(12)
                                                    .text_color(t.muted_foreground);
                                            })
                                            .1;
                                        if row_resp.clicked() {
                                            action = Some(AiSidebarAction::SendStarter {
                                                prompt: (*prompt).to_owned(),
                                                attach_context: *attach,
                                            });
                                        }
                                    });
                                }
                            });
                        });
                } else {
                    let msg_count = messages.len();
                    ui.column().w_fill().gap(16).children(|ui| {
                        for (idx, msg) in messages.iter().enumerate() {
                            let is_last = idx + 1 == msg_count;
                            ui.key(("ai_msg", msg.id), |ui| match msg.role {
                                AiRole::User => {
                                    let bubble_bg =
                                        t.accent.alpha(if is_dark { 0.22 } else { 0.10 });
                                    ui.row().w_fill().justify_end().children(|ui| {
                                        ui.column()
                                            .max_w(290)
                                            .px(11)
                                            .py(8)
                                            .gap(5)
                                            .rounded(10)
                                            .bg(bubble_bg)
                                            .children(|ui| {
                                                if let Some(ctx_label) = msg.context_label.as_deref()
                                                {
                                                    ui.row()
                                                        .gap(4)
                                                        .px(6)
                                                        .py(2)
                                                        .rounded(5)
                                                        .bg(t.accent.alpha(if is_dark {
                                                            0.24
                                                        } else {
                                                            0.12
                                                        }))
                                                        .items_center()
                                                        .children(|ui| {
                                                            ui.icon(IconName::Zap)
                                                                .size(11)
                                                                .text_color(t.accent);
                                                            ui.text(format_args!("{ctx_label}"))
                                                                .text_size(10.5)
                                                                .mono()
                                                                .truncate();
                                                        });
                                                }
                                                ui.rich_text::<()>(|rt| {
                                                    rt.text(&msg.content);
                                                })
                                                .text_size(12.5)
                                                .line_height(19.0)
                                                .selectable();
                                            });
                                    });
                                }
                                AiRole::Assistant => {
                                    let is_streaming_here = sending && is_last;
                                    ui.column().w_fill().gap(6).children(|ui| {
                                        // Collapsible reasoning / thinking block
                                        if !msg.reasoning.is_empty() {
                                            let chev = if msg.reasoning_expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            };
                                            let header_text = if is_streaming_here
                                                && msg.content.is_empty()
                                            {
                                                "正在思考…".to_owned()
                                            } else if let Some(secs) = msg.thinking_secs {
                                                format!("思考过程 ({secs:.1}s)")
                                            } else {
                                                "思考过程".to_owned()
                                            };
                                            let toggle = ui
                                                .button(format_args!("{header_text}"))
                                                .icon(chev)
                                                .small()
                                                .ghost()
                                                .aria_label("切换思考过程");
                                            if toggle.clicked() {
                                                action =
                                                    Some(AiSidebarAction::ToggleReasoning(msg.id));
                                            }
                                            if msg.reasoning_expanded {
                                                ui.row()
                                                    .w_fill()
                                                    .pl(6)
                                                    .gap(8)
                                                    .items_stretch()
                                                    .children(|ui| {
                                                        ui.column()
                                                            .w(2)
                                                            .rounded(1)
                                                            .bg(t.border_strong)
                                                            .children(|_| {});
                                                        ui.column()
                                                            .w_fill()
                                                            .min_w(0)
                                                            .children(|ui| {
                                                                ui.rich_text::<()>(|rt| {
                                                                    rt.text(&msg.reasoning);
                                                                })
                                                                .w_fill()
                                                                .text_size(11.5)
                                                                .line_height(17.5)
                                                                .muted()
                                                                .selectable();
                                                            });
                                                    });
                                            }
                                        }

                                        // Markdown editorial body + syntax-highlighted code cards
                                        if !msg.content.is_empty() {
                                            let mut md_act: Option<MarkdownAction> = None;
                                            show_markdown(ui, msg.id, &msg.content, &mut md_act);
                                            if let Some(ma) = md_act {
                                                match ma {
                                                    MarkdownAction::CopyCode(code) => {
                                                        action =
                                                            Some(AiSidebarAction::CopyText(code));
                                                    }
                                                    MarkdownAction::SavePlugin {
                                                        file_name,
                                                        source,
                                                    } => {
                                                        action = Some(
                                                            AiSidebarAction::SavePluginCode {
                                                                file_name,
                                                                source,
                                                            },
                                                        );
                                                    }
                                                }
                                            }
                                        }

                                        // Live streaming status indicator
                                        if is_streaming_here {
                                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                                ui.spinner();
                                                let hint = if msg.content.is_empty() {
                                                    "正在思考…"
                                                } else {
                                                    "生成中…"
                                                };
                                                ui.text(hint).text_size(11.5).muted();
                                            });
                                        } else if !msg.content.is_empty() {
                                            // Quiet turn action footer
                                            ui.row().w_fill().gap(4).items_center().children(|ui| {
                                                with_chrome_icons(ui, |ui| {
                                                    if ui
                                                        .button("复制")
                                                        .icon(IconName::Copy)
                                                        .icon_only()
                                                        .small()
                                                        .ghost()
                                                        .aria_label("复制 AI 回复")
                                                        .tooltip("复制回复全文")
                                                        .clicked()
                                                    {
                                                        action = Some(AiSidebarAction::CopyText(
                                                            msg.content.clone(),
                                                        ));
                                                    }
                                                    if is_last
                                                        && !sending
                                                        && ui
                                                            .button("重新生成")
                                                            .icon(IconName::Refresh)
                                                            .icon_only()
                                                            .small()
                                                            .ghost()
                                                            .aria_label("重新生成回复")
                                                            .tooltip("重新生成")
                                                            .clicked()
                                                    {
                                                        action =
                                                            Some(AiSidebarAction::Regenerate);
                                                    }
                                                });
                                            });
                                        }
                                    });
                                }
                            });
                        }
                    });
                }
            });

            // 4) Inline error strip (if last request failed)
            if let Some(err) = last_error.as_deref() {
                ui.row()
                    .w_fill()
                    .px(10)
                    .pb(4)
                    .children(|ui| {
                        ui.row()
                            .w_fill()
                            .px(9)
                            .py(6)
                            .gap(6)
                            .rounded(7)
                            .bg(t.danger.alpha(if is_dark { 0.16 } else { 0.09 }))
                            .items_center()
                            .children(|ui| {
                                ui.text(format_args!("{err}"))
                                    .text_size(11.5)
                                    .text_color(t.danger)
                                    .w_fill();
                                if !messages.is_empty()
                                    && !sending
                                    && ui
                                        .button("重试")
                                        .small()
                                        .ghost()
                                        .aria_label("重试 AI 消息")
                                        .clicked()
                                {
                                    action = Some(AiSidebarAction::Regenerate);
                                }
                            });
                    });
            }

            // 5) Unified floating Composer dock (context chip + multiline input + model/effort/send bar)
            ui.column().w_fill().px(10).pt(4).pb(10).children(|ui| {
                ui.column()
                    .w_fill()
                    .px(9)
                    .pt(8)
                    .pb(6)
                    .gap(6)
                    .rounded(10)
                    .bg(composer_bg)
                    .border(1, t.border_strong)
                    .children(|ui| {
                        // Attached HTTP flow / Repeater context chip
                        if let Some(ctx_label) = attached_label.as_deref() {
                            ui.row()
                                .w_fill()
                                .px(7)
                                .py(3)
                                .gap(5)
                                .rounded(6)
                                .bg(t.accent.alpha(if is_dark { 0.18 } else { 0.09 }))
                                .items_center()
                                .children(|ui| {
                                    ui.icon(IconName::Zap).size(12).text_color(t.accent);
                                    ui.text(format_args!("{ctx_label}"))
                                        .text_size(11.0)
                                        .mono()
                                        .w_fill()
                                        .truncate();
                                    if ui
                                        .button("移除上下文")
                                        .icon(IconName::Close)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label("移除流量上下文")
                                        .tooltip("移除附带的流量上下文")
                                        .clicked()
                                    {
                                        action = Some(AiSidebarAction::RemoveContext);
                                    }
                                });
                        }

                        // Enter sends by default; Shift+Enter falls through to TextInput to insert a newline.
                        // Never intercept Enter during IME preedit composition.
                        let was_focused = ui.local("ai_composer_was_focused", || false);
                        if was_focused
                            && !ui.input().shift
                            && ui.input().preedit.is_empty()
                            && ui.take_key(cpui::Key::Enter)
                            && !sending
                            && input_ready
                            && has_workspace
                        {
                            action = Some(AiSidebarAction::Send);
                        }

                        let input_resp = ui
                            .text_input(&mut app.ai.input)
                            .placeholder("和 AI 聊聊，或让它写个插件…（Enter 发送，Shift+Enter 换行）")
                            .multiline(4)
                            .max_rows(9)
                            .w_fill()
                            .aria_label("AI 输入框")
                            .response();

                        if app.ai.focus_input_requested {
                            ui.focus(&input_resp);
                            app.ai.focus_input_requested = false;
                        }
                        let now_focused = input_resp.focused();
                        ui.local_mut("ai_composer_was_focused", || false, |f| *f = now_focused);

                        // Inline composer bottom toolbar: [Model ⌄] [推理: 中] [🔗] ... [发送 / 停止]
                        ui.row().w_fill().gap(4).items_center().children(|ui| {
                            if has_workspace {
                                // Model picker popover trigger
                                let short_name = compact_model_label(&model);
                                let model_trig = ui
                                    .button(format_args!("{short_name}"))
                                    .icon(IconName::ChevronDown)
                                    .small()
                                    .ghost()
                                    .aria_label("AI 模型选择")
                                    .tooltip(format_args!(
                                        "当前模型: {}",
                                        if model.is_empty() { "未设置" } else { model.as_str() }
                                    ))
                                    .response();
                                ui.popover(&model_trig)
                                    .side(Side::Top)
                                    .align(Align::Start)
                                    .children(|ui| {
                                        ui.with_theme(t, |ui| {
                                            show_model_picker_popover(
                                                ui,
                                                &mut app.ai.model_filter,
                                                &model,
                                                &models,
                                                models_loading,
                                                models_error.as_deref(),
                                                model_info.as_ref(),
                                                model_info_loading,
                                                model_info_error.as_deref(),
                                                model_info_not_found,
                                                &mut action,
                                            );
                                        });
                                    });

                                // Always-available compact reasoning effort selector (works even for
                                // uncatalogued / custom gateway models not listed in models.dev).
                                let levels: Vec<(String, String)> = model_info
                                    .as_ref()
                                    .filter(|i| !i.reasoning_options.is_empty())
                                    .map(|i| {
                                        let mut opts = vec![(String::new(), "默认".to_owned())];
                                        for lvl in &i.reasoning_options {
                                            if !lvl.is_empty() {
                                                opts.push((
                                                    lvl.clone(),
                                                    reasoning_label(lvl).to_owned(),
                                                ));
                                            }
                                        }
                                        opts
                                    })
                                    .unwrap_or_else(|| {
                                        vec![
                                            (String::new(), "默认".to_owned()),
                                            ("none".to_owned(), "关闭".to_owned()),
                                            ("low".to_owned(), "低".to_owned()),
                                            ("medium".to_owned(), "中".to_owned()),
                                            ("high".to_owned(), "高".to_owned()),
                                            ("max".to_owned(), "最高".to_owned()),
                                        ]
                                    });
                                let eff_label = if reasoning_effort.is_empty() {
                                    "推理".to_owned()
                                } else {
                                    format!("推理: {}", reasoning_label(&reasoning_effort))
                                };
                                let eff_active =
                                    !reasoning_effort.is_empty() && reasoning_effort != "none";
                                let eff_trig = ui
                                    .row()
                                    .rounded(5)
                                    .when(eff_active, |r| {
                                        r.bg(t.accent.alpha(if is_dark { 0.22 } else { 0.11 }))
                                            .text_color(t.accent)
                                    })
                                    .children(|ui| {
                                        ui.button(format_args!("{eff_label}"))
                                            .small()
                                            .ghost()
                                            .aria_label("AI 推理档位")
                                            .tooltip("设置模型推理档位 (reasoning_effort)")
                                            .response()
                                    });
                                ui.popover(&eff_trig)
                                    .side(Side::Top)
                                    .align(Align::Start)
                                    .children(|ui| {
                                        ui.with_theme(t, |ui| {
                                            ui.column().w(148).p(6).gap(2).children(|ui| {
                                                ui.text("推理档位")
                                                    .text_size(11.0)
                                                    .muted()
                                                    .mx(6)
                                                    .my(2);
                                                for (val, label) in &levels {
                                                    let active = reasoning_effort == *val;
                                                    let btn = if active {
                                                        ui.button(label.as_str())
                                                            .small()
                                                            .outline()
                                                            .w_fill()
                                                    } else {
                                                        ui.button(label.as_str())
                                                            .small()
                                                            .ghost()
                                                            .w_fill()
                                                    };
                                                    if btn.clicked() {
                                                        action =
                                                            Some(AiSidebarAction::SetReasoning(
                                                                val.clone(),
                                                            ));
                                                        ui.close_popover();
                                                    }
                                                }
                                            });
                                        });
                                    });

                                // Attach active HTTP flow / Repeater context toggle
                                ui.row()
                                    .rounded(5)
                                    .when(attached_label.is_some(), |r| {
                                        r.bg(t.accent.alpha(if is_dark { 0.22 } else { 0.12 }))
                                            .text_color(t.accent)
                                    })
                                    .children(|ui| {
                                        with_chrome_icons(ui, |ui| {
                                            if ui
                                                .button("引用当前流量")
                                                .icon(IconName::Link)
                                                .icon_only()
                                                .small()
                                                .ghost()
                                                .aria_label("引用当前流量")
                                                .tooltip("附带当前 History / Proxy / Repeater 请求上下文")
                                                .clicked()
                                            {
                                                action = Some(AiSidebarAction::ToggleContext);
                                            }
                                        });
                                    });
                            }

                            ui.spacer();

                            if sending {
                                if ui
                                    .button("停止")
                                    .icon(IconName::Pause)
                                    .small()
                                    .danger()
                                    .aria_label("停止 AI 生成")
                                    .tooltip("停止当前流式输出")
                                    .clicked()
                                {
                                    action = Some(AiSidebarAction::Stop);
                                }
                            } else if ui
                                .button("发送")
                                .icon(IconName::Send)
                                .small()
                                .primary()
                                .disabled(!input_ready || !has_workspace)
                                .aria_label("发送 AI 消息")
                                .tooltip("发送消息 (Enter 发送，Shift+Enter 换行)")
                                .clicked()
                            {
                                action = Some(AiSidebarAction::Send);
                            }
                        });
                    });
            });
        });

    action
}

#[allow(clippy::too_many_arguments)]
fn show_model_picker_popover(
    ui: &mut Ui<'_>,
    filter: &mut String,
    current_model: &str,
    models: &[String],
    models_loading: bool,
    models_error: Option<&str>,
    model_info: Option<&crate::backend::AiModelInfo>,
    model_info_loading: bool,
    model_info_error: Option<&str>,
    model_info_not_found: bool,
    action: &mut Option<AiSidebarAction>,
) {
    let t = ui.theme();
    ui.column().w(276).p(8).gap(6).children(|ui| {
        ui.row().w_fill().gap(4).items_center().children(|ui| {
            ui.text("选择模型").text_size(12.0);
            ui.spacer();
            with_chrome_icons(ui, |ui| {
                if ui
                    .button("刷新模型列表")
                    .icon(IconName::Refresh)
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("刷新模型列表")
                    .tooltip("重新从 GET /models 获取模型列表")
                    .clicked()
                {
                    *action = Some(AiSidebarAction::RefreshModels);
                }
            });
            if ui
                .button("配置")
                .small()
                .ghost()
                .aria_label("在设置中配置模型")
                .clicked()
            {
                *action = Some(AiSidebarAction::OpenSettings(SettingsSection::Ai));
                ui.close_popover();
            }
        });

        if models.len() > 6 {
            ui.text_input(filter)
                .placeholder("筛选模型…")
                .small()
                .w_fill()
                .aria_label("筛选模型");
        }

        if models_loading {
            ui.text("正在获取模型列表…").text_size(11.5).muted().mx(4);
        } else if let Some(err) = models_error {
            ui.text(format_args!("{err}"))
                .text_size(11.0)
                .text_color(t.danger)
                .mx(4);
        }

        let needle = filter.trim().to_ascii_lowercase();
        let mut items: Vec<String> = models
            .iter()
            .filter(|m| needle.is_empty() || m.to_ascii_lowercase().contains(&needle))
            .cloned()
            .collect();
        if !current_model.is_empty()
            && !items.iter().any(|m| m == current_model)
            && (needle.is_empty() || current_model.to_ascii_lowercase().contains(&needle))
        {
            items.insert(0, current_model.to_owned());
        }

        if items.is_empty() {
            ui.text("暂无可选模型，请点击刷新或在设置中测试连接")
                .text_size(11.0)
                .muted()
                .mx(4)
                .my(6);
        } else {
            ui.scroll().w_fill().max_h(200).children(|ui| {
                ui.column().w_fill().gap(2).children(|ui| {
                    for id in &items {
                        ui.key(("ai_model_opt", id.as_str()), |ui| {
                            let is_active = id == current_model;
                            let btn = if is_active {
                                ui.button(format_args!("{id}")).small().outline().w_fill()
                            } else {
                                ui.button(format_args!("{id}")).small().ghost().w_fill()
                            };
                            if btn.clicked() {
                                *action = Some(AiSidebarAction::SelectModel(id.clone()));
                                ui.close_popover();
                            }
                        });
                    }
                });
            });
        }

        ui.separator();

        // Compact models.dev summary tucked cleanly inside the model popover
        if let Some(info) = model_info {
            ui.column().w_fill().px(4).gap(3).children(|ui| {
                ui.row().w_fill().gap(4).items_center().children(|ui| {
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
                            *action = Some(AiSidebarAction::RefreshModelInfo);
                        }
                    });
                });
                let mut metrics = Vec::new();
                if let Some(ctx) = info.limit_context {
                    metrics.push(format!("上下文 {}", format_token_count(ctx)));
                }
                if let Some(out) = info.limit_output {
                    metrics.push(format!("输出 {}", format_token_count(out)));
                }
                if let (Some(c_in), Some(c_out)) = (info.cost_input, info.cost_output) {
                    metrics.push(format!("${c_in:.2}/${c_out:.2}/1M"));
                }
                if !metrics.is_empty() {
                    ui.text(format_args!("{}", metrics.join(" · ")))
                        .text_size(10.5)
                        .tabular_nums(true)
                        .muted();
                }
            });
        } else if model_info_loading {
            ui.text("正在匹配 models.dev 参数…")
                .text_size(10.5)
                .muted()
                .mx(4);
        } else if let Some(err) = model_info_error {
            ui.text(format_args!("models.dev: {err}"))
                .text_size(10.5)
                .text_color(t.danger)
                .mx(4);
        } else if model_info_not_found {
            ui.row().w_fill().px(4).items_center().children(|ui| {
                ui.text("目录未收录该模型，可在设置手动调整")
                    .text_size(10.5)
                    .muted();
                ui.spacer();
                if ui
                    .button("重试")
                    .small()
                    .ghost()
                    .aria_label("重试匹配参数")
                    .clicked()
                {
                    *action = Some(AiSidebarAction::RefreshModelInfo);
                }
            });
        }
    });
}
