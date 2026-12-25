//! Dual-mode `渲染 | 源码` Winc host for `.plugin` (and plugin-directory `.js`) files.
//!
//! - `源码` mode renders the full Winc JavaScript syntax-highlighted code editor.
//! - `渲染` mode renders either the plugin's declarative `render(ctx)` component tree (evaluated
//!   asynchronously on the QuickJS worker pool, never blocking `App::ui`) or a clean built-in
//!   overview dashboard for hook-only plugins.

use std::collections::HashMap;

use cpui::{Color, IconName, Tone, Ui};
use floatsuite_plugin::{
    ActionTarget, MAX_PLUGIN_TABLE_ROWS, MAX_PLUGIN_UI_MENU_DEPTH, PluginInfo, PluginLogLevel,
    PluginOrigin, PluginStatus, PluginUiBoxDirection, PluginUiButtonVariant, PluginUiHttpMode,
    PluginUiItemContext, PluginUiJustify, PluginUiMenuItem, PluginUiNode, PluginUiPage,
    PluginUiPageLayout, PluginUiSplitDirection, PluginUiTone, ResolvedPluginMenuAction,
};

use crate::state::{
    FloatSuiteApp, PluginEditMode, PluginPageState, build_curl_from_request_ref,
    flatten_json_headers, url_from_request_ref,
};
use crate::views::file_editor::show_code_canvas;
use crate::views::markdown::{MarkdownAction, show_markdown};
use crate::views::plugin_menu::show_plugin_menu_items;
use crate::views::syntax::{HighlightSpan, SyntaxLang, highlight_line, token_style};
use crate::views::{show_quiet_empty, with_chrome_icons};

enum PluginPageAction {
    ToggleEnabled(String),
    Refresh(String),
    ClearState(String),
    ClearLogs(String),
    Save,
    SwitchMode(PluginEditMode),
    FixWithAi(String),
    DispatchEvent {
        plugin_id: String,
        event_id: String,
        payload: serde_json::Value,
    },
    CopyText(String),
    SendContextToRepeater(PluginUiItemContext),
    SendContextToAi(PluginUiItemContext),
    SendContextToTerminal(PluginUiItemContext),
    FilterHistoryByContext(PluginUiItemContext),
    CopyContextCurl(PluginUiItemContext),
    InvokeOtherPluginAction {
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
        context: PluginUiItemContext,
    },
}

fn tone_to_cpui(tone: PluginUiTone) -> Tone {
    match tone {
        PluginUiTone::Default | PluginUiTone::Neutral => Tone::Neutral,
        PluginUiTone::Accent | PluginUiTone::Info => Tone::Accent,
        PluginUiTone::Success => Tone::Success,
        PluginUiTone::Warning => Tone::Warning,
        PluginUiTone::Danger => Tone::Danger,
    }
}

fn tone_color(tone: PluginUiTone, ui: &Ui<'_>) -> Color {
    let t = ui.theme();
    match tone {
        PluginUiTone::Default => t.foreground,
        PluginUiTone::Neutral => t.muted_foreground,
        PluginUiTone::Accent | PluginUiTone::Info => t.accent,
        PluginUiTone::Success => t.success,
        PluginUiTone::Warning => t.warning,
        PluginUiTone::Danger => t.danger,
    }
}

fn syntax_lang_from_str(lang: Option<&str>) -> SyntaxLang {
    match lang
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "js" | "javascript" | "ts" | "typescript" | "plugin" => SyntaxLang::JavaScript,
        "json" | "jsonc" => SyntaxLang::Json,
        "toml" => SyntaxLang::Toml,
        "rs" | "rust" => SyntaxLang::Rust,
        "py" | "python" => SyntaxLang::Python,
        "yml" | "yaml" => SyntaxLang::Yaml,
        "sh" | "bash" | "zsh" | "shell" => SyntaxLang::Shell,
        "md" | "markdown" => SyntaxLang::Markdown,
        "http" => SyntaxLang::Http,
        _ => SyntaxLang::Plain,
    }
}

/// Renders a `.plugin` (or plugin-directory `.js`) file tab with `渲染 | 源码` dual-mode chrome.
pub fn show_plugin_file_tab(
    app: &mut FloatSuiteApp,
    tab_id: u64,
    file_id: u64,
    title: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    let (file_path, mode, is_dirty, load_failed, load_err) = match app.files.get(&file_id) {
        Some(f) => (
            f.path.clone(),
            f.plugin_mode,
            f.dirty,
            f.load_failed,
            f.error.clone(),
        ),
        None => return,
    };

    if load_failed {
        let msg = load_err
            .as_deref()
            .unwrap_or("文件读取失败，已阻止编辑与保存以避免覆盖原文件");
        ui.column().fill().bg(t.background).p(16).children(|ui| {
            ui.alert(format_args!("{msg}"))
                .title("无法读取插件文件")
                .danger();
        });
        return;
    }

    // Ensure background render is kicked off whenever viewing a render-capable plugin.
    if mode == PluginEditMode::Render {
        app.ensure_active_plugin_page_fresh();
    }

    let plugin_info = app.plugin_info_for_path(&file_path).cloned();
    let plugin_id = plugin_info.as_ref().map(|p| p.manifest.id.clone());

    let bar_bg = if is_dark {
        Color::hex(0x1c2029)
    } else {
        Color::hex(0xfafbfc)
    };
    let seg_bg = if is_dark {
        Color::hex(0x252a36)
    } else {
        Color::hex(0xedeff3)
    };
    let seg_active_bg = if is_dark {
        Color::hex(0x323949)
    } else {
        Color::hex(0xffffff)
    };

    let mut page_action: Option<PluginPageAction> = None;
    let mut dirty_update: Option<bool> = None;
    let mut want_save = false;
    let mut editor_plugin_act: Option<(
        crate::views::plugin_menu::PluginMenuInvocation,
        Option<String>,
    )> = None;
    let editor_plugin_actions = if mode == PluginEditMode::Source {
        app.plugin_actions_for_target(floatsuite_plugin::ActionTarget::Editor)
    } else {
        Vec::new()
    };

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Slim Winc dual-mode header strip matching toml_editor.rs
        ui.row()
            .w_fill()
            .min_w(0)
            .h(34)
            .px(12)
            .gap(8)
            .items_center()
            .bg(bar_bg)
            .children(|ui| {
                let icon_color = match plugin_info.as_ref() {
                    Some(p) if matches!(p.status, PluginStatus::Error(_)) => t.danger,
                    Some(p) if p.enabled => t.accent,
                    _ => t.muted_foreground,
                };
                ui.icon(IconName::Plug).text_color(icon_color);
                let header_name = plugin_info
                    .as_ref()
                    .map(|p| p.manifest.name.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(title);
                ui.text(format_args!("{header_name}")).text_size(12.5);

                if let Some(p) = plugin_info.as_ref() {
                    if matches!(p.status, PluginStatus::Error(_)) {
                        ui.badge("加载失败").danger();
                    } else if p.enabled {
                        ui.badge("已启用").tone(Tone::Success);
                    } else {
                        ui.badge("代理已暂停").tone(Tone::Neutral);
                    }
                    if p.hits > 0 {
                        ui.text(format_args!("{} 次命中", p.hits))
                            .text_size(11.0)
                            .tabular_nums(true)
                            .muted();
                    }
                }
                if is_dirty {
                    ui.badge("未保存").warning();
                }

                ui.spacer();

                if let Some(p) = plugin_info.as_ref() {
                    let mut enabled_val = p.enabled;
                    if ui
                        .switch(&mut enabled_val, "")
                        .aria_label(format_args!("插件页启停开关 {}", p.manifest.id))
                        .changed()
                    {
                        page_action = Some(PluginPageAction::ToggleEnabled(p.manifest.id.clone()));
                    }
                    if mode == PluginEditMode::Render && p.has_render_hook {
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("刷新")
                                .icon(IconName::Refresh)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("刷新插件页面")
                                .tooltip("重新执行 render(ctx)")
                                .clicked()
                            {
                                page_action =
                                    Some(PluginPageAction::Refresh(p.manifest.id.clone()));
                            }
                            if ui
                                .button("清空状态")
                                .icon(IconName::Trash)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("清空插件状态")
                                .tooltip("清空该插件的 fs.state 会话状态")
                                .clicked()
                            {
                                page_action =
                                    Some(PluginPageAction::ClearState(p.manifest.id.clone()));
                            }
                        });
                    }
                }

                // Segmented pill: 渲染 | 源码
                ui.row()
                    .p(2)
                    .gap(2)
                    .rounded(7)
                    .bg(seg_bg)
                    .items_center()
                    .children(|ui| {
                        let render_active = mode == PluginEditMode::Render;
                        let src_active = mode == PluginEditMode::Source;

                        ui.row()
                            .rounded(5)
                            .when(render_active, |r| r.bg(seg_active_bg))
                            .children(|ui| {
                                if ui
                                    .button("渲染")
                                    .small()
                                    .ghost()
                                    .aria_label("插件渲染模式")
                                    .clicked()
                                {
                                    page_action =
                                        Some(PluginPageAction::SwitchMode(PluginEditMode::Render));
                                }
                            });

                        ui.row()
                            .rounded(5)
                            .when(src_active, |r| r.bg(seg_active_bg))
                            .children(|ui| {
                                if ui
                                    .button("源码")
                                    .small()
                                    .ghost()
                                    .aria_label("插件源码模式")
                                    .clicked()
                                {
                                    page_action =
                                        Some(PluginPageAction::SwitchMode(PluginEditMode::Source));
                                }
                            });
                    });

                let save_btn = if is_dirty {
                    ui.button("保存")
                        .icon(IconName::Save)
                        .small()
                        .primary()
                        .aria_label(format_args!("保存 {title}"))
                } else {
                    ui.button("保存")
                        .icon(IconName::Save)
                        .small()
                        .ghost()
                        .disabled(true)
                        .aria_label(format_args!("保存 {title}"))
                };
                if save_btn.clicked() {
                    want_save = true;
                }
            });

        ui.separator();

        match mode {
            PluginEditMode::Source => {
                if let Some(file) = app.files.get_mut(&file_id) {
                    let out = show_code_canvas(
                        file,
                        title,
                        &app.clipboard,
                        &editor_plugin_actions,
                        ui,
                    );
                    if out.dirty_changed.is_some() {
                        dirty_update = out.dirty_changed;
                    }
                    if out.save_clicked {
                        want_save = true;
                    }
                    if out.plugin_action.is_some() {
                        editor_plugin_act = out.plugin_action;
                    }
                }
            }
            PluginEditMode::Render => {
                if is_dirty {
                    ui.row()
                        .w_fill()
                        .px(14)
                        .py(6)
                        .gap(8)
                        .items_center()
                        .bg(t.warning.alpha(if is_dark { 0.14 } else { 0.10 }))
                        .children(|ui| {
                            ui.text("源码存在未保存修改，保存 (⌘S / Ctrl+S) 后自动热重载并刷新页面")
                                .text_size(11.5)
                                .w_fill();
                            if ui
                                .button("保存并刷新")
                                .small()
                                .outline()
                                .aria_label("保存并刷新插件")
                                .clicked()
                            {
                                page_action = Some(PluginPageAction::Save);
                            }
                        });
                    ui.separator();
                }

                match plugin_info.as_ref() {
                    None => {
                        ui.column().fill().center().p(24).gap(12).children(|ui| {
                            show_quiet_empty(
                                ui,
                                IconName::Plug,
                                "仅 .floatsuite/plugins/ 或全局插件目录中的插件会被自动加载运行",
                            );
                            if ui
                                .button("切换到源码查看")
                                .icon(IconName::FileCode)
                                .small()
                                .outline()
                                .clicked()
                            {
                                page_action =
                                    Some(PluginPageAction::SwitchMode(PluginEditMode::Source));
                            }
                        });
                    }
                    Some(info) => match &info.status {
                        PluginStatus::Error(err) => {
                            ui.column().fill().center().p(24).gap(12).children(|ui| {
                                ui.column().w_fill().max_w(540).gap(10).children(|ui| {
                                    ui.alert(format_args!("{err}"))
                                        .title("插件加载或编译失败")
                                        .danger();
                                    ui.row().gap(8).children(|ui| {
                                        if ui
                                            .button("切换到源码修复")
                                            .icon(IconName::FileCode)
                                            .small()
                                            .outline()
                                            .aria_label("切换到源码修复插件")
                                            .clicked()
                                        {
                                            page_action = Some(PluginPageAction::SwitchMode(
                                                PluginEditMode::Source,
                                            ));
                                        }
                                        if ui
                                            .button("交给 AI 修复")
                                            .icon(IconName::MessageSquare)
                                            .primary()
                                            .small()
                                            .aria_label("交给 AI 修复插件")
                                            .clicked()
                                        {
                                            page_action =
                                                Some(PluginPageAction::FixWithAi(err.clone()));
                                        }
                                    });
                                });
                            });
                        }
                        PluginStatus::Loaded => {
                            if !info.has_render_hook {
                                let logs = app
                                    .backend
                                    .plugin_manager()
                                    .logs_for_plugin(&info.manifest.id);
                                show_default_plugin_overview(info, &logs, ui, &mut page_action);
                            } else if let Some(pid) = plugin_id.as_deref() {
                                let other_plugin_actions: Vec<ResolvedPluginMenuAction> = app
                                    .plugin_actions_for_target(ActionTarget::History)
                                    .into_iter()
                                    .filter(|a| a.plugin_id != pid)
                                    .collect();
                                let page_error = app
                                    .plugin_pages
                                    .get(pid)
                                    .and_then(|st| st.error.clone());
                                let page_snapshot = app
                                    .plugin_pages
                                    .get(pid)
                                    .and_then(|st| st.page.clone());
                                if let Some(err) = page_error {
                                    ui.column().fill().center().p(24).gap(12).children(|ui| {
                                        ui.column().w_fill().max_w(540).gap(10).children(|ui| {
                                            ui.alert(format_args!("{err}"))
                                                .title("插件页面渲染失败")
                                                .danger();
                                            ui.row().gap(8).children(|ui| {
                                                if ui
                                                    .button("重试渲染")
                                                    .icon(IconName::Refresh)
                                                    .small()
                                                    .outline()
                                                    .clicked()
                                                {
                                                    page_action = Some(PluginPageAction::Refresh(
                                                        pid.to_owned(),
                                                    ));
                                                }
                                                if ui
                                                    .button("切换到源码修复")
                                                    .icon(IconName::FileCode)
                                                    .small()
                                                    .outline()
                                                    .clicked()
                                                {
                                                    page_action =
                                                        Some(PluginPageAction::SwitchMode(
                                                            PluginEditMode::Source,
                                                        ));
                                                }
                                                if ui
                                                    .button("交给 AI 修复")
                                                    .icon(IconName::MessageSquare)
                                                    .small()
                                                    .primary()
                                                    .aria_label("交给 AI 修复插件")
                                                    .clicked()
                                                {
                                                    page_action = Some(
                                                        PluginPageAction::FixWithAi(err.clone()),
                                                    );
                                                }
                                            });
                                        });
                                    });
                                } else if let Some(page) = page_snapshot.as_ref() {
                                    let page_state =
                                        app.plugin_pages.entry(pid.to_owned()).or_default();
                                    show_declarative_page(
                                        pid,
                                        page,
                                        page_state,
                                        &other_plugin_actions,
                                        ui,
                                        &mut page_action,
                                    );
                                } else {
                                    ui.column().fill().center().gap(8).children(|ui| {
                                        ui.spinner();
                                        ui.text("正在渲染插件页面…").text_sm().muted();
                                    });
                                }
                            }
                        }
                    },
                }
            }
        }
    });

    if let Some(dirty) = dirty_update {
        app.set_tab_dirty(tab_id, dirty);
    }
    if want_save {
        app.save_active_tab();
    }
    if let Some((inv, selection)) = editor_plugin_act {
        app.trigger_editor_plugin_action(
            file_id,
            selection,
            inv.plugin_id,
            inv.plugin_name,
            inv.action_id,
            inv.action_title,
        );
    }
    if let Some(act) = page_action {
        match act {
            PluginPageAction::ToggleEnabled(pid) => {
                app.toggle_plugin_enabled(&pid);
                if app
                    .plugins
                    .list
                    .iter()
                    .any(|p| p.manifest.id == pid && p.has_render_hook)
                {
                    app.request_plugin_page_render(&pid);
                }
            }
            PluginPageAction::Refresh(pid) => app.request_plugin_page_render(&pid),
            PluginPageAction::ClearState(pid) => app.clear_plugin_page_state(&pid),
            PluginPageAction::ClearLogs(pid) => {
                app.backend.clear_plugin_logs(&pid);
                app.refresh_selected_plugin_logs();
            }
            PluginPageAction::Save => app.save_active_tab(),
            PluginPageAction::SwitchMode(next_mode) => {
                if let Some(f) = app.files.get_mut(&file_id) {
                    f.plugin_mode = next_mode;
                }
                if next_mode == PluginEditMode::Render {
                    app.ensure_active_plugin_page_fresh();
                }
            }
            PluginPageAction::FixWithAi(err) => {
                app.ask_ai_to_fix_plugin(&file_path, &err);
            }
            PluginPageAction::DispatchEvent {
                plugin_id,
                event_id,
                payload,
            } => {
                app.dispatch_plugin_page_event(&plugin_id, &event_id, payload);
            }
            PluginPageAction::CopyText(text) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some("已复制到剪贴板".to_owned());
            }
            PluginPageAction::SendContextToRepeater(ctx) => {
                app.open_plugin_context_in_repeater(ctx);
            }
            PluginPageAction::SendContextToAi(ctx) => {
                app.send_plugin_context_to_ai(ctx);
            }
            PluginPageAction::SendContextToTerminal(ctx) => {
                app.send_plugin_context_to_terminal(ctx);
            }
            PluginPageAction::FilterHistoryByContext(ctx) => {
                app.filter_history_by_plugin_context(ctx);
            }
            PluginPageAction::CopyContextCurl(ctx) => {
                if let Some(req) = ctx.request.as_ref() {
                    let curl = build_curl_from_request_ref(req);
                    app.clipboard.write_text(ui, &curl);
                    app.status_message = Some("已复制为 cURL 命令".to_owned());
                }
            }
            PluginPageAction::InvokeOtherPluginAction {
                plugin_id,
                plugin_name,
                action_id,
                action_title,
                context,
            } => {
                app.trigger_plugin_page_cross_action(
                    plugin_id,
                    plugin_name,
                    action_id,
                    action_title,
                    context,
                );
            }
        }
    }
}

/// Built-in Winc overview page rendered automatically for hook-only plugins that do not export `render()`.
fn show_default_plugin_overview(
    info: &PluginInfo,
    logs: &[floatsuite_plugin::PluginLogEntry],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let avg_us = info.total_us.checked_div(info.hits).unwrap_or(0);
    let origin_label = match info.origin {
        PluginOrigin::Workspace => "工作区插件",
        PluginOrigin::Global => "全局插件",
    };
    let scope_text = if info.manifest.scopes.is_empty() {
        "未配置代理拦截域名（仅右键动作）".to_owned()
    } else {
        info.manifest.scopes.join(", ")
    };

    ui.scroll()
        .fill()
        .min_w(0)
        .px(24)
        .py(20)
        .scrollbar_gutter()
        .children(|ui| {
            ui.column().w_fill().min_w(0).max_w(980).gap(16).children(|ui| {
            ui.column().w_fill().gap(4).children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text(format_args!("{}", info.manifest.name))
                        .text_size(16.0);
                    if !info.manifest.version.is_empty() {
                        ui.badge(format_args!("v{}", info.manifest.version));
                    }
                    ui.badge(origin_label).tone(Tone::Neutral);
                });
                if !info.manifest.description.is_empty() {
                    ui.text(format_args!("{}", info.manifest.description))
                        .text_size(12.5)
                        .muted();
                }
            });

            // 3 metric cards
            ui.grid_cols(3)
                .w_fill()
                .min_w(0)
                .items_stretch()
                .gap(10)
                .children(|ui| {
                show_stat_card(ui, "累计命中", &info.hits.to_string(), None, PluginUiTone::Accent);
                show_stat_card(ui, "平均耗时", &format!("{avg_us} µs"), None, PluginUiTone::Default);
                show_stat_card(
                    ui,
                    "右键动作",
                    &info.manifest.actions.len().to_string(),
                    None,
                    PluginUiTone::Default,
                );
            });

            // Metadata card
            ui.column()
                .w_fill()
                .p(14)
                .gap(8)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .children(|ui| {
                    ui.text("运行契约").text_size(13.0);
                    ui.row().w_fill().justify_between().children(|ui| {
                        ui.text("插件 ID").text_size(12.0).muted();
                        ui.text(format_args!("{}", info.manifest.id))
                            .text_size(12.0)
                            .mono();
                    });
                    ui.row().w_fill().justify_between().children(|ui| {
                        ui.text("生效域名 (scopes)").text_size(12.0).muted();
                        ui.text(format_args!("{scope_text}"))
                            .text_size(12.0)
                            .mono();
                    });
                    let mut hooks = Vec::new();
                    if info.has_request_hook {
                        hooks.push("onRequest");
                    }
                    if info.has_response_hook {
                        hooks.push("onResponse");
                    }
                    if info.has_action_hook {
                        hooks.push("onAction");
                    }
                    ui.row().w_fill().justify_between().children(|ui| {
                        ui.text("已导出钩子").text_size(12.0).muted();
                        ui.text(if hooks.is_empty() {
                            "无".to_owned()
                        } else {
                            hooks.join(" · ")
                        })
                        .text_size(12.0)
                        .mono();
                    });
                });

            // Live fs.log card
            ui.column()
                .w_fill()
                .p(14)
                .gap(8)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .children(|ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text(format_args!("运行日志 ({})", logs.len()))
                            .text_size(13.0);
                        ui.spacer();
                        if !logs.is_empty()
                            && ui
                                .button("清空日志")
                                .small()
                                .ghost()
                                .clicked()
                        {
                            *out_action =
                                Some(PluginPageAction::ClearLogs(info.manifest.id.clone()));
                        }
                    });
                    if logs.is_empty() {
                        ui.text("暂无日志输出，可在插件中调用 fs.log.info(...) 记录运行信息")
                            .text_size(12.0)
                            .muted();
                    } else {
                        ui.column().w_fill().gap(4).children(|ui| {
                            for (i, entry) in logs.iter().rev().take(40).enumerate() {
                                ui.key(("plog", i, entry.timestamp_ms), |ui| {
                                    let color = match entry.level {
                                        PluginLogLevel::Info => t.muted_foreground,
                                        PluginLogLevel::Warn => t.warning,
                                        PluginLogLevel::Error => t.danger,
                                    };
                                    let lvl = match entry.level {
                                        PluginLogLevel::Info => "INFO",
                                        PluginLogLevel::Warn => "WARN",
                                        PluginLogLevel::Error => "ERR ",
                                    };
                                    ui.row().w_fill().gap(8).items_start().children(|ui| {
                                        ui.text(lvl).text_size(11.0).mono().text_color(color);
                                        ui.text(format_args!("{}", entry.message))
                                            .text_size(11.5)
                                            .mono()
                                            .w_fill();
                                    });
                                });
                            }
                        });
                    }
                });

            ui.text("提示：在源码中导出 `export function render(ctx)` 与 `onEvent(eventId, payload, ctx)` 即可自定义此插件的交互式可视化页面。")
                .text_size(11.5)
                .muted();
        });
    });
}

fn show_stat_card(
    ui: &mut Ui<'_>,
    label: &str,
    value: &str,
    hint: Option<&str>,
    tone: PluginUiTone,
) {
    let t = ui.theme();
    let val_color = tone_color(tone, ui);
    ui.column()
        .w_fill()
        .h_fill()
        .min_w(0)
        .p(12)
        .gap(4)
        .rounded(9)
        .bg(t.surface)
        .border(1, t.border)
        .children(|ui| {
            ui.text(label).text_size(11.5).muted().truncate();
            ui.text(value)
                .text_size(18.0)
                .tabular_nums(true)
                .text_color(val_color)
                .truncate();
            if let Some(h) = hint {
                ui.text(h).text_size(11.0).muted().truncate();
            }
        });
}

fn show_declarative_page(
    plugin_id: &str,
    page: &PluginUiPage,
    page_state: &mut PluginPageState,
    other_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    match page.layout {
        PluginUiPageLayout::Centered => {
            let pad = page.padding.unwrap_or(20.0).clamp(0.0, 48.0);
            ui.scroll()
                .fill()
                .min_w(0)
                .px(pad.max(16.0))
                .py(pad)
                .scrollbar_gutter()
                .children(|ui| {
                    ui.column()
                        .w_fill()
                        .min_w(0)
                        .max_w(980)
                        .gap(14)
                        .children(|ui| {
                            render_page_header(page, ui);
                            if page.body.is_empty() {
                                show_quiet_empty(ui, IconName::Plug, "插件页面暂无内容");
                            } else {
                                for (idx, node) in page.body.iter().enumerate() {
                                    ui.key(("pnode", plugin_id, idx), |ui| {
                                        render_node(
                                            plugin_id,
                                            idx as u64,
                                            node,
                                            page_state,
                                            other_plugin_actions,
                                            ui,
                                            out_action,
                                        );
                                    });
                                }
                            }
                        });
                });
        }
        PluginUiPageLayout::Full => {
            let pad = page.padding.unwrap_or(12.0).clamp(0.0, 48.0);
            ui.column()
                .fill()
                .min_w(0)
                .min_h(0)
                .p(pad)
                .gap(10)
                .children(|ui| {
                    render_page_header(page, ui);
                    if page.body.is_empty() {
                        ui.column().fill().center().children(|ui| {
                            show_quiet_empty(ui, IconName::Plug, "插件页面暂无内容");
                        });
                    } else {
                        for (idx, node) in page.body.iter().enumerate() {
                            ui.key(("pnode_full", plugin_id, idx), |ui| {
                                render_node(
                                    plugin_id,
                                    idx as u64,
                                    node,
                                    page_state,
                                    other_plugin_actions,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    }
                });
        }
    }
}

fn render_page_header(page: &PluginUiPage, ui: &mut Ui<'_>) {
    if page.title.is_some() || page.subtitle.is_some() {
        ui.column().w_fill().gap(3).children(|ui| {
            if let Some(title) = page.title.as_deref() {
                ui.text(title).text_size(16.0);
            }
            if let Some(sub) = page.subtitle.as_deref() {
                ui.text(sub).text_size(12.0).muted();
            }
        });
        ui.separator();
    }
}

fn render_custom_menu_items(
    plugin_id: &str,
    items: &[PluginUiMenuItem],
    depth: usize,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    if depth > MAX_PLUGIN_UI_MENU_DEPTH {
        return;
    }
    for (idx, item) in items.iter().enumerate() {
        if item.separator_before && idx > 0 {
            ui.menu_separator();
        }
        if !item.children.is_empty() && depth < MAX_PLUGIN_UI_MENU_DEPTH {
            ui.submenu(item.label.as_str()).children(|ui| {
                render_custom_menu_items(plugin_id, &item.children, depth + 1, ui, out_action);
            });
        } else {
            let mut mi = ui.menu_item(item.label.as_str());
            if item.danger {
                mi = mi.danger();
            }
            if item.disabled {
                mi = mi.disabled(true);
            }
            if mi.clicked() && !item.disabled {
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: item.id.clone(),
                    payload: item.payload.clone(),
                });
            }
        }
    }
}

fn has_context_menu(
    custom_items: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
) -> bool {
    !custom_items.is_empty() || context.is_some_and(|c| !c.is_empty())
}

fn render_plugin_page_context_menu(
    plugin_id: &str,
    resp: &cpui::Response,
    custom_items: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
    other_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    if !has_context_menu(custom_items, context) {
        return;
    }
    let has_ctx = context.is_some_and(|c| !c.is_empty());
    ui.context_menu(resp).children(|ui| {
        if !custom_items.is_empty() {
            render_custom_menu_items(plugin_id, custom_items, 1, ui, out_action);
        }
        if has_ctx && let Some(ctx) = context {
            if !custom_items.is_empty() {
                ui.menu_separator();
            }
            if let Some(req) = ctx.request.as_ref() {
                if ui
                    .menu_item("发送到 Repeater")
                    .icon(IconName::Send)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToRepeater(ctx.clone()));
                }
                if ui
                    .menu_item("发送到 AI 助手")
                    .icon(IconName::MessageSquare)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToAi(ctx.clone()));
                }
                if ui
                    .menu_item("发送 cURL 到终端")
                    .icon(IconName::Terminal)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToTerminal(ctx.clone()));
                }
                if ui
                    .menu_item("在 History 中筛选")
                    .icon(IconName::History)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::FilterHistoryByContext(ctx.clone()));
                }
                ui.menu_separator();
                if ui.menu_item("复制为 cURL").icon(IconName::Copy).clicked() {
                    *out_action = Some(PluginPageAction::CopyContextCurl(ctx.clone()));
                }
                if ui.menu_item("复制 URL").icon(IconName::Link).clicked() {
                    let url = ctx
                        .url
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| url_from_request_ref(req));
                    *out_action = Some(PluginPageAction::CopyText(url));
                }
                if let Some(inv) = show_plugin_menu_items(
                    ui,
                    ActionTarget::History,
                    other_plugin_actions,
                    false,
                    true,
                ) {
                    *out_action = Some(PluginPageAction::InvokeOtherPluginAction {
                        plugin_id: inv.plugin_id,
                        plugin_name: inv.plugin_name,
                        action_id: inv.action_id,
                        action_title: inv.action_title,
                        context: ctx.clone(),
                    });
                }
            } else {
                if ui
                    .menu_item("发送到 AI 助手")
                    .icon(IconName::MessageSquare)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToAi(ctx.clone()));
                }
                if (ctx.host.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || ctx.url.as_deref().is_some_and(|s| !s.trim().is_empty()))
                    && ui
                        .menu_item("在 History 中筛选")
                        .icon(IconName::History)
                        .clicked()
                {
                    *out_action = Some(PluginPageAction::FilterHistoryByContext(ctx.clone()));
                }
                if (ctx.text.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || ctx.url.as_deref().is_some_and(|s| !s.trim().is_empty()))
                    && ui
                        .menu_item("发送到终端")
                        .icon(IconName::Terminal)
                        .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToTerminal(ctx.clone()));
                }
                let copy_val = ctx
                    .text
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| ctx.url.clone().filter(|s| !s.trim().is_empty()))
                    .or_else(|| ctx.host.clone().filter(|s| !s.trim().is_empty()));
                if let Some(val) = copy_val
                    && ui.menu_item("复制内容").icon(IconName::Copy).clicked()
                {
                    *out_action = Some(PluginPageAction::CopyText(val));
                }
            }
        }
    });
}

fn render_node(
    plugin_id: &str,
    path_hash: u64,
    node: &PluginUiNode,
    page_state: &mut PluginPageState,
    other_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    match node {
        PluginUiNode::Column { gap, children } => {
            ui.column()
                .w_fill()
                .min_w(0)
                .gap(gap.unwrap_or(10.0))
                .children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = path_hash.wrapping_mul(31).wrapping_add(i as u64 + 1);
                        ui.key(("pcol", sub), |ui| {
                            render_node(
                                plugin_id,
                                sub,
                                child,
                                page_state,
                                other_plugin_actions,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
        }
        PluginUiNode::Row {
            gap,
            justify,
            children,
        } => {
            let row = ui
                .row()
                .w_fill()
                .min_w(0)
                .gap(gap.unwrap_or(8.0))
                .items_center();
            let row = match justify {
                PluginUiJustify::Start => row,
                PluginUiJustify::Between => row.justify_between(),
                PluginUiJustify::End => row.justify_end(),
            };
            row.children(|ui| {
                for (i, child) in children.iter().enumerate() {
                    let sub = path_hash.wrapping_mul(31).wrapping_add(i as u64 + 1);
                    ui.key(("prow", sub), |ui| {
                        render_node(
                            plugin_id,
                            sub,
                            child,
                            page_state,
                            other_plugin_actions,
                            ui,
                            out_action,
                        );
                    });
                }
            });
        }
        PluginUiNode::Grid {
            cols,
            gap,
            children,
        } => {
            let n = (*cols).clamp(1, 4) as u32;
            ui.grid_cols(n)
                .w_fill()
                .min_w(0)
                .items_stretch()
                .gap(gap.unwrap_or(10.0))
                .children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = path_hash.wrapping_mul(31).wrapping_add(i as u64 + 1);
                        ui.key(("pgrid", sub), |ui| {
                            render_node(
                                plugin_id,
                                sub,
                                child,
                                page_state,
                                other_plugin_actions,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
        }
        PluginUiNode::Card {
            title,
            subtitle,
            children,
            context_menu,
            context,
        } => {
            let (_, resp) = ui
                .column()
                .w_fill()
                .min_w(0)
                .p(14)
                .gap(10)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .children_with_response(|ui| {
                    if title.is_some() || subtitle.is_some() {
                        ui.column().w_fill().gap(2).children(|ui| {
                            if let Some(title_text) = title.as_deref() {
                                ui.text(title_text).text_size(13.5);
                            }
                            if let Some(sub_text) = subtitle.as_deref() {
                                ui.text(sub_text).text_size(11.5).muted();
                            }
                        });
                    }
                    for (i, child) in children.iter().enumerate() {
                        let sub = path_hash.wrapping_mul(31).wrapping_add(i as u64 + 1);
                        ui.key(("pcard", sub), |ui| {
                            render_node(
                                plugin_id,
                                sub,
                                child,
                                page_state,
                                other_plugin_actions,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
            render_plugin_page_context_menu(
                plugin_id,
                &resp,
                context_menu,
                context.as_ref(),
                other_plugin_actions,
                ui,
                out_action,
            );
        }
        PluginUiNode::Split {
            id,
            direction,
            size,
            min,
            max,
            first,
            second,
        } => {
            let split_key = id
                .clone()
                .unwrap_or_else(|| format!("split_{path_hash}"));
            let default_size = size.unwrap_or(280.0);
            let min_v = min.unwrap_or(100.0).max(60.0);
            let max_v = max.unwrap_or(900.0).max(min_v + 40.0);
            let mut cur = *page_state
                .split_sizes
                .entry(split_key.clone())
                .or_insert_with(|| default_size.clamp(min_v, max_v));
            let res = ui.resizable(&mut cur);
            let res = match direction {
                PluginUiSplitDirection::Vertical => res.vertical(),
                PluginUiSplitDirection::Horizontal => res,
            };
            res.min(min_v)
                .max(max_v)
                .min_rest(100.0)
                .first(|ui| {
                    ui.column()
                        .fill()
                        .min_w(0)
                        .min_h(0)
                        .gap(8)
                        .children(|ui| {
                            for (i, child) in first.iter().enumerate() {
                                let sub = path_hash.wrapping_mul(37).wrapping_add(i as u64 + 1);
                                ui.key(("psplit1", sub), |ui| {
                                    render_node(
                                        plugin_id,
                                        sub,
                                        child,
                                        page_state,
                                        other_plugin_actions,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        });
                })
                .second(|ui| {
                    ui.column()
                        .fill()
                        .min_w(0)
                        .min_h(0)
                        .gap(8)
                        .children(|ui| {
                            for (i, child) in second.iter().enumerate() {
                                let sub = path_hash.wrapping_mul(41).wrapping_add(i as u64 + 1);
                                ui.key(("psplit2", sub), |ui| {
                                    render_node(
                                        plugin_id,
                                        sub,
                                        child,
                                        page_state,
                                        other_plugin_actions,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        });
                });
            page_state.split_sizes.insert(split_key, cur);
        }
        PluginUiNode::Tabs {
            id,
            active,
            event,
            items,
        } => {
            if items.is_empty() {
                return;
            }
            let current_active = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .filter(|cur| items.iter().any(|it| it.id == *cur))
                .or_else(|| {
                    active
                        .clone()
                        .filter(|cur| items.iter().any(|it| it.id == *cur))
                })
                .unwrap_or_else(|| items[0].id.clone());
            let mut next_active: Option<String> = None;

            ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                ui.row()
                    .w_fill()
                    .gap(4)
                    .items_center()
                    .pb(4)
                    .children(|ui| {
                        for tab in items {
                            let is_sel = tab.id == current_active;
                            ui.key(("ptab_btn", id.as_str(), tab.id.as_str()), |ui| {
                                let label = match tab.badge.as_deref() {
                                    Some(b) if !b.is_empty() => format!("{} ({b})", tab.label),
                                    _ => tab.label.clone(),
                                };
                                let btn = ui.button(label.as_str()).small();
                                let clicked = if is_sel {
                                    btn.primary().clicked()
                                } else {
                                    btn.ghost().clicked()
                                };
                                if clicked && !is_sel {
                                    next_active = Some(tab.id.clone());
                                }
                            });
                        }
                    });
                ui.separator();
                if let Some(active_tab) = items.iter().find(|it| it.id == current_active) {
                    ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                        for (i, child) in active_tab.children.iter().enumerate() {
                            let sub = path_hash.wrapping_mul(43).wrapping_add(i as u64 + 1);
                            ui.key(("ptab_body", active_tab.id.as_str(), sub), |ui| {
                                render_node(
                                    plugin_id,
                                    sub,
                                    child,
                                    page_state,
                                    other_plugin_actions,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    });
                }
            });

            if let Some(new_id) = next_active {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::String(new_id.clone()));
                if let Some(ev) = event.as_deref().filter(|s| !s.trim().is_empty()) {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload: serde_json::json!({ "id": id, "value": new_id }),
                    });
                }
            }
        }
        PluginUiNode::Scroll { height, children } => {
            let mut sc = ui.scroll().w_fill().min_w(0).scrollbar_gutter();
            if let Some(h) = *height {
                sc = sc.h(h.clamp(60.0, 1200.0));
            } else {
                sc = sc.fill().min_h(0);
            }
            sc.children(|ui| {
                ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = path_hash.wrapping_mul(47).wrapping_add(i as u64 + 1);
                        ui.key(("pscroll", sub), |ui| {
                            render_node(
                                plugin_id,
                                sub,
                                child,
                                page_state,
                                other_plugin_actions,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
            });
        }
        PluginUiNode::Container {
            id: _,
            direction,
            gap,
            padding,
            bordered,
            surface,
            fill,
            min_height,
            max_height,
            children,
            context_menu,
            context,
        } => {
            let (_, resp) = match direction {
                PluginUiBoxDirection::Column => {
                    let mut el = ui.column().w_fill().min_w(0).gap(gap.unwrap_or(8.0));
                    if *fill {
                        el = el.fill().min_h(0);
                    }
                    if let Some(p) = *padding {
                        el = el.p(p.clamp(0.0, 48.0));
                    }
                    if *surface {
                        el = el.bg(t.surface).rounded(8);
                    }
                    if *bordered {
                        el = el.border(1, t.border).rounded(8);
                    }
                    if let Some(mh) = *min_height {
                        el = el.min_h(mh.max(0.0));
                    }
                    if let Some(mh) = *max_height {
                        el = el.max_h(mh.max(24.0));
                    }
                    el.children_with_response(|ui| {
                        for (i, child) in children.iter().enumerate() {
                            let sub = path_hash.wrapping_mul(53).wrapping_add(i as u64 + 1);
                            ui.key(("pboxc", sub), |ui| {
                                render_node(
                                    plugin_id,
                                    sub,
                                    child,
                                    page_state,
                                    other_plugin_actions,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    })
                }
                PluginUiBoxDirection::Row => {
                    let mut el = ui
                        .row()
                        .w_fill()
                        .min_w(0)
                        .gap(gap.unwrap_or(8.0))
                        .items_center();
                    if *fill {
                        el = el.fill().min_h(0);
                    }
                    if let Some(p) = *padding {
                        el = el.p(p.clamp(0.0, 48.0));
                    }
                    if *surface {
                        el = el.bg(t.surface).rounded(8);
                    }
                    if *bordered {
                        el = el.border(1, t.border).rounded(8);
                    }
                    if let Some(mh) = *min_height {
                        el = el.min_h(mh.max(0.0));
                    }
                    if let Some(mh) = *max_height {
                        el = el.max_h(mh.max(24.0));
                    }
                    el.children_with_response(|ui| {
                        for (i, child) in children.iter().enumerate() {
                            let sub = path_hash.wrapping_mul(53).wrapping_add(i as u64 + 1);
                            ui.key(("pboxr", sub), |ui| {
                                render_node(
                                    plugin_id,
                                    sub,
                                    child,
                                    page_state,
                                    other_plugin_actions,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    })
                }
            };
            render_plugin_page_context_menu(
                plugin_id,
                &resp,
                context_menu,
                context.as_ref(),
                other_plugin_actions,
                ui,
                out_action,
            );
        }
        PluginUiNode::Collapse {
            id,
            title,
            subtitle,
            default_open,
            children,
        } => {
            let open = *page_state
                .collapse_open
                .entry(id.clone())
                .or_insert(*default_open);
            let mut toggle = false;
            ui.column()
                .w_fill()
                .min_w(0)
                .rounded(8)
                .bg(t.surface)
                .border(1, t.border)
                .children(|ui| {
                    let (_, hdr) = ui
                        .row()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .gap(6)
                        .items_center()
                        .children_with_response(|ui| {
                            ui.icon(if open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(13)
                            .text_color(t.muted_foreground);
                            ui.text(title.as_str()).text_size(12.5);
                            if let Some(sub) = subtitle.as_deref() {
                                ui.text(sub).text_size(11.5).muted().truncate();
                            }
                        });
                    if hdr.clicked() {
                        toggle = true;
                    }
                    if open {
                        ui.separator();
                        ui.column().w_fill().min_w(0).p(10).gap(8).children(|ui| {
                            for (i, child) in children.iter().enumerate() {
                                let sub = path_hash.wrapping_mul(59).wrapping_add(i as u64 + 1);
                                ui.key(("pcoll", id.as_str(), sub), |ui| {
                                    render_node(
                                        plugin_id,
                                        sub,
                                        child,
                                        page_state,
                                        other_plugin_actions,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        });
                    }
                });
            if toggle {
                page_state.collapse_open.insert(id.clone(), !open);
            }
        }
        PluginUiNode::Divider => {
            ui.separator();
        }
        PluginUiNode::Heading { text, level } => {
            let sz = match level {
                1 => 15.5,
                2 => 14.0,
                _ => 13.0,
            };
            ui.text(text.as_str()).text_size(sz);
        }
        PluginUiNode::Text {
            text,
            muted,
            mono,
            tone,
        } => {
            let color = (*tone != PluginUiTone::Default && !*muted).then(|| tone_color(*tone, ui));
            let mut el = ui.text(text.as_str()).text_size(12.5);
            if *mono {
                el = el.mono();
            }
            if *muted {
                el = el.muted();
            } else if let Some(c) = color {
                el = el.text_color(c);
            }
            drop(el);
        }
        PluginUiNode::Badge { text, tone } => {
            ui.badge(text.as_str()).tone(tone_to_cpui(*tone));
        }
        PluginUiNode::Tags { items } => {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                for (i, item) in items.iter().enumerate() {
                    ui.key(("ptag", path_hash, i), |ui| {
                        ui.badge(item.text.as_str()).tone(tone_to_cpui(item.tone));
                    });
                }
            });
        }
        PluginUiNode::Progress {
            value,
            label,
            hint,
            tone,
        } => {
            let pct = value.clamp(0.0, 100.0);
            let label_color = (*tone != PluginUiTone::Default).then(|| tone_color(*tone, ui));
            ui.column().w_fill().gap(4).children(|ui| {
                if label.is_some() || hint.is_some() {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        if let Some(l) = label.as_deref() {
                            let mut lbl = ui.text(l).text_size(12.0);
                            if let Some(c) = label_color {
                                lbl = lbl.text_color(c);
                            }
                            let _ = lbl;
                        }
                        let right = hint
                            .clone()
                            .unwrap_or_else(|| format!("{pct:.0}%"));
                        ui.text(right.as_str())
                            .text_size(11.5)
                            .tabular_nums(true)
                            .muted();
                    });
                }
                ui.progress(f64::from(pct / 100.0));
            });
        }
        PluginUiNode::Stat {
            label,
            value,
            hint,
            tone,
        } => {
            show_stat_card(ui, label, value, hint.as_deref(), *tone);
        }
        PluginUiNode::Alert { title, text, tone } => {
            let mut alert = ui.alert(text.as_str());
            if let Some(tl) = title.as_deref() {
                alert = alert.title(tl);
            }
            match tone {
                PluginUiTone::Danger => {
                    alert.danger();
                }
                PluginUiTone::Warning => {
                    alert.warning();
                }
                PluginUiTone::Success => {
                    alert.success();
                }
                _ => {
                    let _ = alert;
                }
            }
        }
        PluginUiNode::Code {
            code,
            lang,
            title,
            copyable,
            context_menu,
            context,
        } => {
            let header_bg = if is_dark {
                Color::hex(0x232936)
            } else {
                Color::hex(0xf0f2f6)
            };
            let code_bg = if is_dark {
                Color::hex(0x161a22)
            } else {
                Color::hex(0xf7f8fb)
            };
            let syn_lang = syntax_lang_from_str(lang.as_deref());
            let label = title
                .as_deref()
                .or(lang.as_deref())
                .unwrap_or("code");
            let (_, resp) = ui
                .column()
                .w_fill()
                .rounded(8)
                .bg(code_bg)
                .border(1, t.border)
                .children_with_response(|ui| {
                    ui.row()
                        .w_fill()
                        .h(28)
                        .px(9)
                        .gap(6)
                        .items_center()
                        .rounded(7)
                        .bg(header_bg)
                        .children(|ui| {
                            ui.text(label).text_size(11.0).mono().muted().truncate();
                            ui.spacer();
                            if *copyable {
                                with_chrome_icons(ui, |ui| {
                                    if ui
                                        .button("复制")
                                        .icon(IconName::Copy)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label(format_args!("复制代码 {label}"))
                                        .tooltip("复制内容")
                                        .clicked()
                                    {
                                        *out_action = Some(PluginPageAction::CopyText(code.clone()));
                                    }
                                });
                            }
                        });
                    render_highlighted_code_block(ui, code, syn_lang, is_dark);
                });
            render_plugin_page_context_menu(
                plugin_id,
                &resp,
                context_menu,
                context.as_ref(),
                other_plugin_actions,
                ui,
                out_action,
            );
        }
        PluginUiNode::HttpView {
            id,
            title,
            raw,
            method,
            path,
            status,
            headers,
            body,
            mode,
            max_height,
            context_menu,
            context,
        } => {
            render_http_view_node(
                plugin_id,
                path_hash,
                id.as_deref(),
                title.as_deref(),
                raw.as_deref(),
                method.as_deref(),
                path.as_deref(),
                *status,
                headers,
                body.as_deref(),
                *mode,
                *max_height,
                context_menu,
                context.as_ref(),
                page_state,
                other_plugin_actions,
                ui,
                out_action,
            );
        }
        PluginUiNode::Markdown { content } => {
            let mut md_act: Option<MarkdownAction> = None;
            show_markdown(ui, path_hash, content, &mut md_act);
            if let Some(MarkdownAction::CopyCode(code)) = md_act {
                *out_action = Some(PluginPageAction::CopyText(code));
            }
        }
        PluginUiNode::Kv { items } => {
            ui.column().w_fill().gap(6).children(|ui| {
                for (i, item) in items.iter().enumerate() {
                    ui.key(("pkv", path_hash, i), |ui| {
                        ui.row()
                            .w_fill()
                            .gap(10)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.text(item.key.as_str()).text_size(12.0).muted();
                                ui.row().gap(6).items_center().children(|ui| {
                                    let mut val_el = ui.text(item.value.as_str()).text_size(12.0);
                                    if item.mono {
                                        val_el = val_el.mono();
                                    }
                                    drop(val_el);
                                    if item.copyable {
                                        with_chrome_icons(ui, |ui| {
                                            if ui
                                                .button("复制")
                                                .icon(IconName::Copy)
                                                .icon_only()
                                                .small()
                                                .ghost()
                                                .aria_label(format_args!("复制 {}", item.key))
                                                .tooltip("复制值")
                                                .clicked()
                                            {
                                                *out_action = Some(PluginPageAction::CopyText(
                                                    item.value.clone(),
                                                ));
                                            }
                                        });
                                    }
                                });
                            });
                    });
                }
            });
        }
        PluginUiNode::Table {
            id,
            columns,
            rows,
            empty_text,
            selected_id,
            select_event,
            max_height,
        } => {
            let tbl_key = id.as_deref().unwrap_or("table");
            let active_selected = selected_id
                .as_deref()
                .or_else(|| page_state.selected_rows.get(tbl_key).map(String::as_str))
                .map(str::to_owned);
            let hdr_bg = if is_dark {
                Color::hex(0x222733)
            } else {
                Color::hex(0xf4f6fa)
            };
            let has_actions = rows.iter().any(|r| r.action.is_some());
            let fixed_sum: f32 = columns.iter().filter_map(|c| c.width).sum();
            let compress_widths = fixed_sum > 420.0 || columns.len() >= 5;
            let mut newly_selected: Option<(String, serde_json::Value)> = None;

            ui.column()
                .w_fill()
                .min_w(0)
                .rounded(8)
                .bg(t.background)
                .border(1, t.border)
                .children(|ui| {
                    // Header row
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(30)
                        .px(10)
                        .gap(8)
                        .items_center()
                        .rounded(7)
                        .bg(hdr_bg)
                        .children(|ui| {
                            for col in columns {
                                let cell = if let Some(w) = col.width {
                                    if compress_widths {
                                        ui.row().w_fill().min_w(0).max_w(w).overflow_hidden()
                                    } else {
                                        ui.row().w(w).min_w(0).overflow_hidden()
                                    }
                                } else {
                                    ui.row().w_fill().min_w(0).overflow_hidden()
                                };
                                cell.children(|ui| {
                                    ui.text(col.title.as_str())
                                        .text_size(11.5)
                                        .muted()
                                        .truncate();
                                });
                            }
                            if has_actions {
                                ui.row().w(96).justify_end().children(|ui| {
                                    ui.text("操作").text_size(11.5).muted();
                                });
                            }
                        });

                    if rows.is_empty() {
                        ui.separator();
                        ui.column()
                            .w_fill()
                            .py(22)
                            .px(12)
                            .items_center()
                            .children(|ui| {
                                ui.text(empty_text.as_deref().unwrap_or("暂无记录"))
                                    .text_size(12.0)
                                    .muted();
                            });
                    } else {
                        let render_rows = |ui: &mut Ui<'_>,
                                           newly_selected: &mut Option<(String, serde_json::Value)>,
                                           out_action: &mut Option<PluginPageAction>| {
                            for (idx, row) in rows.iter().take(MAX_PLUGIN_TABLE_ROWS).enumerate() {
                                let row_id = row
                                    .id
                                    .clone()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| idx.to_string());
                                let is_selected = active_selected.as_deref() == Some(row_id.as_str());
                                let row_interactive = select_event.is_some()
                                    || has_context_menu(&row.context_menu, row.context.as_ref());

                                ui.key(("ptbl", tbl_key, idx, row_id.as_str()), |ui| {
                                    ui.separator();
                                    let row_hovered = row_interactive
                                        && ui.local(
                                            ("ptbl_hover", plugin_id, tbl_key, idx),
                                            || false,
                                        );
                                    let row_tint = if is_selected {
                                        Some(t.accent.alpha(if is_dark { 0.18 } else { 0.10 }))
                                    } else if row_hovered {
                                        Some(t.muted)
                                    } else {
                                        match row.tone {
                                            PluginUiTone::Danger => Some(
                                                t.danger.alpha(if is_dark { 0.10 } else { 0.06 }),
                                            ),
                                            PluginUiTone::Warning => Some(
                                                t.warning.alpha(if is_dark { 0.10 } else { 0.06 }),
                                            ),
                                            PluginUiTone::Success => Some(
                                                t.success.alpha(if is_dark { 0.10 } else { 0.06 }),
                                            ),
                                            _ => None,
                                        }
                                    };
                                    let (_, resp) = ui
                                        .row()
                                        .w_fill()
                                        .min_w(0)
                                        .px(10)
                                        .py(7)
                                        .gap(8)
                                        .items_center()
                                        .when_some(row_tint, |r, c| r.bg(c))
                                        .children_with_response(|ui| {
                                        for col in columns {
                                            let val = row
                                                .cells
                                                .get(&col.key)
                                                .map(String::as_str)
                                                .unwrap_or("");
                                            let cell = if let Some(w) = col.width {
                                                if compress_widths {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .max_w(w)
                                                        .overflow_hidden()
                                                } else {
                                                    ui.row().w(w).min_w(0).overflow_hidden()
                                                }
                                            } else {
                                                ui.row().w_fill().min_w(0).overflow_hidden()
                                            };
                                            cell.children(|ui| {
                                                let mut txt =
                                                    ui.text(val).text_size(12.0).truncate();
                                                if col.mono {
                                                    txt = txt.mono();
                                                }
                                                let _ = txt;
                                            });
                                        }
                                        if has_actions {
                                            ui.row().w(96).justify_end().children(|ui| {
                                                if let Some(act) = row.action.as_ref() {
                                                    let btn = styled_plugin_button(
                                                        ui,
                                                        &act.label,
                                                        act.variant,
                                                        false,
                                                    );
                                                    if btn.clicked() {
                                                        *out_action = Some(
                                                            PluginPageAction::DispatchEvent {
                                                                plugin_id: plugin_id.to_owned(),
                                                                event_id: act.id.clone(),
                                                                payload: act.payload.clone(),
                                                            },
                                                        );
                                                    }
                                                }
                                            });
                                        }
                                    });

                                    if row_interactive {
                                        ui.local_mut(
                                            ("ptbl_hover", plugin_id, tbl_key, idx),
                                            || false,
                                            |h| *h = resp.hovered(),
                                        );
                                    }
                                    if select_event.is_some() && resp.clicked() {
                                        *newly_selected = Some((
                                            row_id.clone(),
                                            serde_json::json!({
                                                "id": row_id,
                                                "row": row.cells,
                                                "payload": row.payload,
                                            }),
                                        ));
                                    }
                                    render_plugin_page_context_menu(
                                        plugin_id,
                                        &resp,
                                        &row.context_menu,
                                        row.context.as_ref(),
                                        other_plugin_actions,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        };

                        if let Some(mh) = *max_height {
                            ui.scroll()
                                .w_fill()
                                .max_h(mh.clamp(80.0, 1000.0))
                                .scrollbar_gutter()
                                .children(|ui| {
                                    ui.column().w_fill().min_w(0).children(|ui| {
                                        render_rows(ui, &mut newly_selected, out_action);
                                    });
                                });
                        } else {
                            render_rows(ui, &mut newly_selected, out_action);
                        }
                    }
                });

            if let Some((row_id, payload)) = newly_selected {
                page_state
                    .selected_rows
                    .insert(tbl_key.to_owned(), row_id.clone());
                page_state
                    .values
                    .insert(tbl_key.to_owned(), serde_json::Value::String(row_id));
                if let Some(ev) = select_event.as_deref().filter(|s| !s.trim().is_empty()) {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload,
                    });
                }
            }
        }
        PluginUiNode::Empty { title, subtitle } => {
            ui.column().w_fill().py(24).gap(4).items_center().children(|ui| {
                show_quiet_empty(ui, IconName::Plug, title);
                if let Some(sub) = subtitle.as_deref() {
                    ui.text(sub).text_size(11.5).muted();
                }
            });
        }
        PluginUiNode::Button {
            id,
            label,
            variant,
            payload,
            disabled,
        } => {
            if styled_plugin_button(ui, label, *variant, *disabled).clicked() {
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: id.clone(),
                    payload: payload.clone(),
                });
            }
        }
        PluginUiNode::Input {
            id,
            label,
            value,
            placeholder,
            multiline,
            mono,
            submit_event,
        } => {
            let mut text = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| value.clone().unwrap_or_default());
            ui.column().w_fill().gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref() {
                    ui.text(lbl).text_size(12.0).muted();
                }
                let mut inp = ui
                    .text_input(&mut text)
                    .small()
                    .w_fill()
                    .aria_label(label.as_deref().unwrap_or(id.as_str()));
                if let Some(ph) = placeholder.as_deref() {
                    inp = inp.placeholder(ph);
                }
                if let Some(rows) = *multiline {
                    inp = inp.multiline(rows.clamp(2, 12));
                }
                if *mono {
                    inp = inp.mono();
                }
                let resp = inp.response();
                if resp.changed() {
                    page_state
                        .values
                        .insert(id.clone(), serde_json::Value::String(text.clone()));
                }
                if multiline.is_none()
                    && resp.submitted()
                    && let Some(ev) = submit_event.as_deref()
                {
                    page_state
                        .values
                        .insert(id.clone(), serde_json::Value::String(text.clone()));
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload: serde_json::json!({ "id": id, "value": text }),
                    });
                }
            });
        }
        PluginUiNode::Switch {
            id,
            label,
            checked,
            event,
        } => {
            let mut val = page_state
                .values
                .get(id)
                .and_then(|v| v.as_bool())
                .unwrap_or(*checked);
            if ui
                .switch(&mut val, label.as_str())
                .aria_label(label.as_str())
                .changed()
            {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::Bool(val));
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: event.clone().unwrap_or_else(|| id.clone()),
                    payload: serde_json::json!({ "id": id, "value": val }),
                });
            }
        }
        PluginUiNode::Select {
            id,
            label,
            value,
            options,
            event,
        } => {
            let mut picked = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| value.clone())
                .or_else(|| options.first().map(|o| o.value.clone()))
                .unwrap_or_default();
            let pairs: Vec<(String, String)> = options
                .iter()
                .map(|o| (o.value.clone(), o.label.clone()))
                .collect();
            ui.column().gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref() {
                    ui.text(lbl).text_size(12.0).muted();
                }
                if !pairs.is_empty()
                    && ui
                        .select(&mut picked, &pairs)
                        .small()
                        .aria_label(label.as_deref().unwrap_or(id.as_str()))
                        .changed()
                {
                    page_state
                        .values
                        .insert(id.clone(), serde_json::Value::String(picked.clone()));
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: event.clone().unwrap_or_else(|| id.clone()),
                        payload: serde_json::json!({ "id": id, "value": picked }),
                    });
                }
            });
        }
        PluginUiNode::Segmented {
            id,
            value,
            options,
            event,
        } => {
            if options.is_empty() {
                return;
            }
            let mut picked = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| value.clone())
                .unwrap_or_else(|| options[0].value.clone());
            if ui
                .segmented(&mut picked)
                .small()
                .aria_label(id.as_str())
                .children(|s| {
                    for opt in options {
                        s.item(opt.value.clone(), opt.label.as_str());
                    }
                })
            {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::String(picked.clone()));
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: event.clone().unwrap_or_else(|| id.clone()),
                    payload: serde_json::json!({ "id": id, "value": picked }),
                });
            }
        }
    }
}

fn render_highlighted_code_block(
    ui: &mut Ui<'_>,
    code: &str,
    syn_lang: SyntaxLang,
    is_dark: bool,
) {
    ui.column().w_fill().px(10).py(8).children(|ui| {
        let mut spans = Vec::<HighlightSpan>::new();
        ui.rich_text::<()>(|rt| {
            for (line_idx, line) in code.split('\n').enumerate() {
                if line_idx > 0 {
                    rt.text("\n").mono();
                }
                if line.is_empty() {
                    continue;
                }
                spans.clear();
                highlight_line(syn_lang, line, &mut spans);
                let mut cursor = 0usize;
                for span in &spans {
                    let s = span.range.start.min(line.len());
                    let e = span.range.end.min(line.len());
                    if s > cursor {
                        rt.text(&line[cursor..s]).mono();
                    }
                    if e > s {
                        let (color, italic) = token_style(span.kind, is_dark);
                        let run = rt.text(&line[s..e]).mono().text_color(color);
                        if italic {
                            run.italic();
                        }
                    }
                    cursor = cursor.max(e);
                }
                if cursor < line.len() {
                    rt.text(&line[cursor..]).mono();
                }
            }
        })
        .w_fill()
        .text_size(11.5)
        .line_height(17.5)
        .selectable();
    });
}

#[allow(clippy::too_many_arguments)]
fn render_http_view_node(
    plugin_id: &str,
    path_hash: u64,
    id: Option<&str>,
    title: Option<&str>,
    raw: Option<&str>,
    method: Option<&str>,
    path: Option<&str>,
    status: Option<u16>,
    headers: &HashMap<String, serde_json::Value>,
    body: Option<&str>,
    default_mode: PluginUiHttpMode,
    max_height: Option<f32>,
    context_menu: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
    page_state: &mut PluginPageState,
    other_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let header_bg = if is_dark {
        Color::hex(0x232936)
    } else {
        Color::hex(0xf0f2f6)
    };
    let body_bg = if is_dark {
        Color::hex(0x161a22)
    } else {
        Color::hex(0xf7f8fb)
    };

    let view_key = id
        .map(str::to_owned)
        .unwrap_or_else(|| format!("http_{path_hash}"));
    let mut mode = *page_state
        .http_modes
        .entry(view_key.clone())
        .or_insert(default_mode);

    let flat_headers = flatten_json_headers(headers);
    let raw_text = if let Some(r) = raw.filter(|s| !s.is_empty()) {
        r.to_owned()
    } else {
        let mut s = String::new();
        if let Some(st) = status {
            s.push_str(&format!("HTTP/1.1 {st}\n"));
        } else if method.is_some() || path.is_some() {
            s.push_str(&format!(
                "{} {} HTTP/1.1\n",
                method.unwrap_or("GET"),
                path.unwrap_or("/")
            ));
        }
        for (k, v) in &flat_headers {
            s.push_str(&format!("{k}: {v}\n"));
        }
        if let Some(b) = body.filter(|b| !b.is_empty()) {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(b);
        }
        s
    };

    let (parsed_headers, body_str) = if flat_headers.is_empty() && raw.is_some() {
        let normalized = raw_text.replace("\r\n", "\n");
        let (head, b) = normalized
            .split_once("\n\n")
            .unwrap_or((normalized.as_str(), ""));
        let pairs: Vec<(String, String)> = head
            .lines()
            .skip(1)
            .filter_map(|line| {
                let (k, v) = line.split_once(':')?;
                Some((k.trim().to_owned(), v.trim().to_owned()))
            })
            .collect();
        (pairs, b.to_owned())
    } else {
        (flat_headers, body.unwrap_or("").to_owned())
    };

    let label = title.unwrap_or(if status.is_some() {
        "HTTP 响应"
    } else {
        "HTTP 请求"
    });
    let (_, resp) = ui
        .column()
        .w_fill()
        .min_w(0)
        .rounded(8)
        .bg(body_bg)
        .border(1, t.border)
        .children_with_response(|ui| {
        ui.row()
            .w_fill()
            .h(30)
            .px(10)
            .gap(8)
            .items_center()
            .rounded(7)
            .bg(header_bg)
            .children(|ui| {
                ui.text(label).text_size(11.5).muted().truncate();
                ui.spacer();
                ui.segmented(&mut mode)
                    .small()
                    .aria_label(format_args!("HTTP 视图模式 {label}"))
                    .children(|s| {
                        s.item(PluginUiHttpMode::Raw, "Raw");
                        s.item(PluginUiHttpMode::Pretty, "Pretty");
                        s.item(PluginUiHttpMode::Headers, "Headers");
                    });
                with_chrome_icons(ui, |ui| {
                    if ui
                        .button("复制")
                        .icon(IconName::Copy)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label(format_args!("复制报文 {label}"))
                        .tooltip("复制完整报文")
                        .clicked()
                    {
                        *out_action = Some(PluginPageAction::CopyText(raw_text.clone()));
                    }
                });
            });

        let mh = max_height.unwrap_or(280.0).clamp(80.0, 1000.0);
        ui.scroll()
            .w_fill()
            .max_h(mh)
            .scrollbar_gutter()
            .children(|ui| match mode {
                PluginUiHttpMode::Raw => {
                    render_highlighted_code_block(ui, &raw_text, SyntaxLang::Http, is_dark);
                }
                PluginUiHttpMode::Pretty => {
                    let trimmed = body_str.trim();
                    if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(trimmed)
                        && let Ok(pretty) = serde_json::to_string_pretty(&json_val)
                    {
                        render_highlighted_code_block(ui, &pretty, SyntaxLang::Json, is_dark);
                    } else if !body_str.is_empty() {
                        render_highlighted_code_block(ui, &body_str, SyntaxLang::Plain, is_dark);
                    } else {
                        render_highlighted_code_block(ui, &raw_text, SyntaxLang::Http, is_dark);
                    }
                }
                PluginUiHttpMode::Headers => {
                    if parsed_headers.is_empty() {
                        ui.column().w_fill().p(12).children(|ui| {
                            ui.text("无请求/响应头").text_size(12.0).muted();
                        });
                    } else {
                        ui.column().w_fill().p(10).gap(4).children(|ui| {
                            for (idx, (k, v)) in parsed_headers.iter().enumerate() {
                                ui.key(("phttp_hdr", path_hash, idx), |ui| {
                                    ui.row().w_fill().gap(8).items_start().children(|ui| {
                                        ui.text(k.as_str())
                                            .text_size(11.5)
                                            .mono()
                                            .text_color(t.accent);
                                        ui.text(v.as_str())
                                            .text_size(11.5)
                                            .mono()
                                            .w_fill();
                                    });
                                });
                            }
                        });
                    }
                }
            });
    });

    page_state.http_modes.insert(view_key, mode);
    render_plugin_page_context_menu(
        plugin_id,
        &resp,
        context_menu,
        context,
        other_plugin_actions,
        ui,
        out_action,
    );
}

fn styled_plugin_button(
    ui: &mut Ui<'_>,
    label: &str,
    variant: PluginUiButtonVariant,
    disabled: bool,
) -> cpui::Response {
    let btn = ui.button(label).small().disabled(disabled);
    match variant {
        PluginUiButtonVariant::Primary => btn.primary().response(),
        PluginUiButtonVariant::Outline => btn.outline().response(),
        PluginUiButtonVariant::Ghost => btn.ghost().response(),
        PluginUiButtonVariant::Danger => btn.danger().response(),
    }
}
