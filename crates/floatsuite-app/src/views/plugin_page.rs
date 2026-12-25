//! Dual-mode `渲染 | 源码` Winc host for `.plugin` (and plugin-directory `.js`) files.
//!
//! - `源码` mode renders the full Winc JavaScript syntax-highlighted code editor.
//! - `渲染` mode renders either the plugin's declarative `render(ctx)` component tree (evaluated
//!   asynchronously on the QuickJS worker pool, never blocking `App::ui`) or a clean built-in
//!   overview dashboard for hook-only plugins.

use std::collections::HashMap;

use cpui::{Color, IconName, Tone, Ui};
use floatsuite_plugin::{
    MAX_PLUGIN_TABLE_ROWS, PluginInfo, PluginLogLevel, PluginOrigin, PluginStatus,
    PluginUiButtonVariant, PluginUiJustify, PluginUiNode, PluginUiPage, PluginUiTone,
};

use crate::state::{FloatSuiteApp, PluginEditMode};
use crate::views::file_editor::show_code_canvas;
use crate::views::markdown::{MarkdownAction, show_markdown};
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
                                let state_snapshot = app.plugin_pages.get(pid).cloned();
                                let values_entry =
                                    &mut app.plugin_pages.entry(pid.to_owned()).or_default().values;
                                match state_snapshot {
                                    Some(st) if st.error.is_some() => {
                                        let err = st.error.as_deref().unwrap_or("渲染错误");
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
                                                        page_action = Some(
                                                            PluginPageAction::Refresh(
                                                                pid.to_owned(),
                                                            ),
                                                        );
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
                                                            PluginPageAction::FixWithAi(
                                                                err.to_owned(),
                                                            ),
                                                        );
                                                    }
                                                });
                                            });
                                        });
                                    }
                                    Some(st) if st.page.is_some() => {
                                        if let Some(page) = st.page.as_ref() {
                                            show_declarative_page(
                                                pid,
                                                page,
                                                values_entry,
                                                ui,
                                                &mut page_action,
                                            );
                                        }
                                    }
                                    _ => {
                                        ui.column().fill().center().gap(8).children(|ui| {
                                            ui.spinner();
                                            ui.text("正在渲染插件页面…").text_sm().muted();
                                        });
                                    }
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
    values: &mut HashMap<String, serde_json::Value>,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    ui.scroll()
        .fill()
        .min_w(0)
        .px(24)
        .py(20)
        .scrollbar_gutter()
        .children(|ui| {
            ui.column().w_fill().min_w(0).max_w(980).gap(14).children(|ui| {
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

            if page.body.is_empty() {
                show_quiet_empty(ui, IconName::Plug, "插件页面暂无内容");
            } else {
                for (idx, node) in page.body.iter().enumerate() {
                    ui.key(("pnode", plugin_id, idx), |ui| {
                        render_node(plugin_id, idx as u64, node, values, ui, out_action);
                    });
                }
            }
        });
    });
}

fn render_node(
    plugin_id: &str,
    path_hash: u64,
    node: &PluginUiNode,
    values: &mut HashMap<String, serde_json::Value>,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    match node {
        PluginUiNode::Column { gap, children } => {
            ui.column()
                .w_fill()
                .gap(gap.unwrap_or(10.0))
                .children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = path_hash.wrapping_mul(31).wrapping_add(i as u64 + 1);
                        ui.key(("pcol", sub), |ui| {
                            render_node(plugin_id, sub, child, values, ui, out_action);
                        });
                    }
                });
        }
        PluginUiNode::Row {
            gap,
            justify,
            children,
        } => {
            let row = ui.row().w_fill().gap(gap.unwrap_or(8.0)).items_center();
            let row = match justify {
                PluginUiJustify::Start => row,
                PluginUiJustify::Between => row.justify_between(),
                PluginUiJustify::End => row.justify_end(),
            };
            row.children(|ui| {
                for (i, child) in children.iter().enumerate() {
                    let sub = path_hash.wrapping_mul(31).wrapping_add(i as u64 + 1);
                    ui.key(("prow", sub), |ui| {
                        render_node(plugin_id, sub, child, values, ui, out_action);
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
                            render_node(plugin_id, sub, child, values, ui, out_action);
                        });
                    }
                });
        }
        PluginUiNode::Card {
            title,
            subtitle,
            children,
        } => {
            ui.column()
                .w_fill()
                .min_w(0)
                .p(14)
                .gap(10)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .children(|ui| {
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
                            render_node(plugin_id, sub, child, values, ui, out_action);
                        });
                    }
                });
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
            ui.column()
                .w_fill()
                .rounded(8)
                .bg(code_bg)
                .border(1, t.border)
                .children(|ui| {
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
                });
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
        } => {
            let tbl_key = id.as_deref().unwrap_or("table");
            let hdr_bg = if is_dark {
                Color::hex(0x222733)
            } else {
                Color::hex(0xf4f6fa)
            };
            let has_actions = rows.iter().any(|r| r.action.is_some());
            // When a plugin declares many fixed-width columns whose sum could overflow a narrow
            // split pane (e.g. sidebar + AI panel open), cap each fixed column with `max_w` +
            // `w_fill().min_w(0)` so columns stay proportional without blowing out the pane width.
            let fixed_sum: f32 = columns.iter().filter_map(|c| c.width).sum();
            let compress_widths = fixed_sum > 420.0 || columns.len() >= 5;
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
                        ui.column().w_fill().py(22).px(12).items_center().children(|ui| {
                            ui.text(empty_text.as_deref().unwrap_or("暂无记录"))
                                .text_size(12.0)
                                .muted();
                        });
                    } else {
                        for (idx, row) in rows.iter().take(MAX_PLUGIN_TABLE_ROWS).enumerate() {
                            let row_id = row.id.as_deref().unwrap_or("");
                            ui.key(("ptbl", tbl_key, idx, row_id), |ui| {
                                ui.separator();
                                let row_tint = match row.tone {
                                    PluginUiTone::Danger => {
                                        Some(t.danger.alpha(if is_dark { 0.10 } else { 0.06 }))
                                    }
                                    PluginUiTone::Warning => {
                                        Some(t.warning.alpha(if is_dark { 0.10 } else { 0.06 }))
                                    }
                                    PluginUiTone::Success => {
                                        Some(t.success.alpha(if is_dark { 0.10 } else { 0.06 }))
                                    }
                                    _ => None,
                                };
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .px(10)
                                    .py(7)
                                    .gap(8)
                                    .items_center()
                                    .when_some(row_tint, |r, c| r.bg(c))
                                    .children(|ui| {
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
                                                let mut txt = ui
                                                    .text(val)
                                                    .text_size(12.0)
                                                    .truncate();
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
                                                        *out_action =
                                                            Some(PluginPageAction::DispatchEvent {
                                                                plugin_id: plugin_id.to_owned(),
                                                                event_id: act.id.clone(),
                                                                payload: act.payload.clone(),
                                                            });
                                                    }
                                                }
                                            });
                                        }
                                    });
                            });
                        }
                    }
                });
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
            let mut text = values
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
                    values.insert(id.clone(), serde_json::Value::String(text.clone()));
                }
                if multiline.is_none()
                    && resp.submitted()
                    && let Some(ev) = submit_event.as_deref()
                {
                    values.insert(id.clone(), serde_json::Value::String(text.clone()));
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
            let mut val = values
                .get(id)
                .and_then(|v| v.as_bool())
                .unwrap_or(*checked);
            if ui
                .switch(&mut val, label.as_str())
                .aria_label(label.as_str())
                .changed()
            {
                values.insert(id.clone(), serde_json::Value::Bool(val));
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
            let mut picked = values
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
                    values.insert(id.clone(), serde_json::Value::String(picked.clone()));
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
            let mut picked = values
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
                values.insert(id.clone(), serde_json::Value::String(picked.clone()));
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: event.clone().unwrap_or_else(|| id.clone()),
                    payload: serde_json::json!({ "id": id, "value": picked }),
                });
            }
        }
    }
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
