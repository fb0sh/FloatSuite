//! Winc-style Plugins management tab: discovered Global/Workspace `.plugin` & `.js` plugins, enable/disable
//! toggles, execution metrics, error diagnostics, live `fs.log` console, template creator, and import.

use std::path::PathBuf;

use cpui::{FileDialog, IconName, Tone, Ui};
use floatsuite_plugin::{BUILTIN_TEMPLATES, PluginLogLevel, PluginOrigin, PluginStatus};

use crate::file_dialog::DialogPurpose;
use crate::state::{FloatSuiteApp, PluginEditMode};
use crate::views::{active_tab_bg, show_quiet_empty};

enum PluginsUiAction {
    Reload,
    OpenImportDialog,
    CreateTemplate(usize),
    Select(String),
    ToggleEnabled(String),
    OpenPage(PathBuf),
    EditSource(PathBuf),
    ClearLogs,
}

/// Renders the Plugins management tab.
pub fn show_plugins_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let selected_fill = active_tab_bg(is_dark);
    let mut action: Option<PluginsUiAction> = None;

    let total_count = app.plugins.list.len();
    let enabled_count = app.plugins.list.iter().filter(|p| p.enabled).count();
    let total_hits: u64 = app.plugins.list.iter().map(|p| p.hits).sum();
    let selected_id = app.plugins.selected_id.clone();

    ui.column().fill().bg(t.background).children(|ui| {
        // Slim Winc toolbar
        ui.flow()
            .w_fill()
            .px(10)
            .py(6)
            .gap(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                let new_btn = ui
                    .button("新建插件模板")
                    .icon(IconName::Plus)
                    .small()
                    .primary()
                    .aria_label("新建插件模板")
                    .response();
                ui.dropdown_menu(&new_btn).children(|ui| {
                    for (idx, tpl) in BUILTIN_TEMPLATES.iter().enumerate() {
                        if ui
                            .menu_item(tpl.title)
                            .icon(IconName::FileCode)
                            .clicked()
                        {
                            action = Some(PluginsUiAction::CreateTemplate(idx));
                        }
                    }
                });

                if ui
                    .button("导入插件")
                    .icon(IconName::Upload)
                    .small()
                    .outline()
                    .clicked()
                {
                    action = Some(PluginsUiAction::OpenImportDialog);
                }

                if ui
                    .button("重新加载")
                    .icon(IconName::Refresh)
                    .small()
                    .ghost()
                    .clicked()
                {
                    action = Some(PluginsUiAction::Reload);
                }

                ui.spacer();

                ui.text(format_args!(
                    "已启用 {enabled_count}/{total_count} · 累计命中 {total_hits} 次"
                ))
                .text_sm()
                .muted()
                .tabular_nums(true);
            });

        ui.separator();

        if app.plugins.list.is_empty() {
            ui.column()
                .fill()
                .center()
                .p(24)
                .gap(10)
                .bg(t.background)
                .children(|ui| {
                    show_quiet_empty(
                        ui,
                        IconName::Plug,
                        "暂无已加载插件：点击「新建插件模板」或将 .plugin/ 目录包（含 index.js）放入 .floatsuite/plugins/ 即可生效",
                    );
                    ui.row().gap(8).items_center().children(|ui| {
                        for (idx, tpl) in BUILTIN_TEMPLATES.iter().enumerate() {
                            if ui
                                .button(format_args!("创建：{}", tpl.title))
                                .icon(IconName::FileCode)
                                .small()
                                .outline()
                                .clicked()
                            {
                                action = Some(PluginsUiAction::CreateTemplate(idx));
                            }
                        }
                    });
                });
        } else {
            ui.row().fill().gap(1).bg(t.border).children(|ui| {
                // Left: plugin list
                ui.scroll()
                    .w(360)
                    .h_fill()
                    .bg(t.background)
                    .p(8)
                    .children(|ui| {
                        ui.column().w_fill().gap(6).children(|ui| {
                            for plugin in &app.plugins.list {
                                let pid = plugin.manifest.id.clone();
                                let is_sel = selected_id.as_deref() == Some(pid.as_str());
                                let is_err = matches!(plugin.status, PluginStatus::Error(_));
                                let mut enabled_val = plugin.enabled;
                                let origin_label = match plugin.origin {
                                    PluginOrigin::Workspace => "工作区",
                                    PluginOrigin::Global => "全局",
                                };
                                let avg_us = plugin.total_us.checked_div(plugin.hits).unwrap_or(0);
                                let scope_text = if plugin.manifest.scopes.is_empty() {
                                    "仅右键动作".to_owned()
                                } else {
                                    plugin.manifest.scopes.join(", ")
                                };

                                ui.key(&pid, |ui| {
                                    ui.column()
                                        .w_fill()
                                        .p(8)
                                        .gap(4)
                                        .rounded(7)
                                        .bg(if is_sel { selected_fill } else { t.surface })
                                        .border(1.0, if is_sel { t.accent.alpha(0.45) } else { t.border })
                                        .children(|ui| {
                                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                                if ui
                                                    .button(format_args!("{}", plugin.manifest.name))
                                                    .icon(IconName::Plug)
                                                    .ghost()
                                                    .small()
                                                    .aria_label(format_args!("选择插件 {}", plugin.manifest.name))
                                                    .clicked()
                                                {
                                                    action = Some(PluginsUiAction::Select(pid.clone()));
                                                }
                                                ui.spacer();
                                                ui.badge(origin_label).tone(if plugin.origin == PluginOrigin::Workspace {
                                                    Tone::Accent
                                                } else {
                                                    Tone::Neutral
                                                });
                                                if ui
                                                    .switch(&mut enabled_val, "")
                                                    .aria_label(format_args!("启用插件 {}", plugin.manifest.id))
                                                    .changed()
                                                {
                                                    action = Some(PluginsUiAction::ToggleEnabled(pid.clone()));
                                                }
                                            });

                                            ui.row().w_fill().gap(4).items_center().children(|ui| {
                                                if is_err {
                                                    ui.badge("加载失败").danger();
                                                } else {
                                                    if plugin.has_render_hook {
                                                        ui.badge("UI").tone(Tone::Accent);
                                                    }
                                                    if plugin.has_request_hook {
                                                        ui.badge("Req").tone(Tone::Accent);
                                                    }
                                                    if plugin.has_response_hook {
                                                        ui.badge("Resp").tone(Tone::Success);
                                                    }
                                                    if plugin.has_action_hook && !plugin.manifest.actions.is_empty() {
                                                        ui.badge(format_args!(
                                                            "Act({})",
                                                            plugin.manifest.actions.len()
                                                        ))
                                                        .tone(Tone::Warning);
                                                    }
                                                }
                                                ui.spacer();
                                                ui.text(format_args!(
                                                    "{} 次 · {}µs",
                                                    plugin.hits, avg_us
                                                ))
                                                .text_size(11)
                                                .muted()
                                                .tabular_nums(true);
                                            });

                                            ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                                                ui.text(format_args!("Scope: {scope_text}"))
                                                    .text_size(11)
                                                    .muted()
                                                    .truncate();
                                            });
                                        });
                                });
                            }
                        });
                    });

                // Right: selected plugin details + error diagnostics + live fs.log console
                ui.column()
                    .fill()
                    .bg(t.background)
                    .p(12)
                    .gap(8)
                    .children(|ui| {
                        let selected = selected_id
                            .as_deref()
                            .and_then(|id| app.plugins.list.iter().find(|p| p.manifest.id == id));
                        let Some(plugin) = selected else {
                            ui.column().fill().center().children(|ui| {
                                show_quiet_empty(
                                    ui,
                                    IconName::Plug,
                                    "选择一个插件查看详情与运行日志",
                                );
                            });
                            return;
                        };

                        let path_clone = plugin.path.clone();
                        let path_for_source = plugin.path.clone();
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(format_args!(
                                "{}  ({})",
                                plugin.manifest.name, plugin.manifest.id
                            ))
                            .text_sm();
                            if !plugin.manifest.version.is_empty() {
                                ui.badge(format_args!("v{}", plugin.manifest.version));
                            }
                            ui.spacer();
                            if ui
                                .button("打开页面")
                                .icon(IconName::Eye)
                                .small()
                                .primary()
                                .clicked()
                            {
                                action = Some(PluginsUiAction::OpenPage(path_clone));
                            }
                            if ui
                                .button("编辑源码")
                                .icon(IconName::FileCode)
                                .small()
                                .outline()
                                .clicked()
                            {
                                action = Some(PluginsUiAction::EditSource(path_for_source));
                            }
                        });

                        if !plugin.manifest.description.is_empty() {
                            ui.text(format_args!("{}", plugin.manifest.description))
                                .text_sm()
                                .muted();
                        }

                        ui.text(format_args!("文件位置: {}", plugin.path.display()))
                            .text_size(11.5)
                            .mono()
                            .muted()
                            .truncate();

                        if let PluginStatus::Error(err) = &plugin.status {
                            ui.alert(format_args!("{err}"))
                                .title("插件编译/加载错误")
                                .danger();
                        } else if let Some(last_err) = &plugin.last_error {
                            ui.alert(format_args!("{last_err}"))
                                .title("最近运行错误")
                                .warning();
                        }

                        if !plugin.manifest.actions.is_empty() {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.text("右键动作:").text_size(11.5).muted();
                                for act in &plugin.manifest.actions {
                                    ui.badge(format_args!("{}", act.title));
                                }
                            });
                        }

                        ui.separator();

                        ui.row().w_fill().items_center().children(|ui| {
                            ui.text(format_args!("运行日志 ({})", app.plugins.logs.len()))
                                .text_sm();
                            ui.spacer();
                            if ui
                                .button("清空日志")
                                .icon(IconName::Trash)
                                .small()
                                .ghost()
                                .disabled(app.plugins.logs.is_empty())
                                .clicked()
                            {
                                action = Some(PluginsUiAction::ClearLogs);
                            }
                        });

                        ui.scroll()
                            .w_fill()
                            .h_fill()
                            .bg(t.surface)
                            .border(1.0, t.border)
                            .rounded(6)
                            .p(8)
                            .children(|ui| {
                                if app.plugins.logs.is_empty() {
                                    ui.text("暂无日志输出（在插件内调用 fs.log.info(...) 将显示在这里）")
                                        .text_size(11.5)
                                        .muted();
                                } else {
                                    ui.column().w_fill().gap(3).children(|ui| {
                                        for (idx, log) in app.plugins.logs.iter().enumerate() {
                                            let (lvl_label, color) = match log.level {
                                                PluginLogLevel::Info => ("INFO", t.muted_foreground),
                                                PluginLogLevel::Warn => ("WARN", t.warning),
                                                PluginLogLevel::Error => ("ERR ", t.danger),
                                            };
                                            ui.key(idx, |ui| {
                                                ui.row().w_fill().gap(6).children(|ui| {
                                                    ui.text(lvl_label)
                                                        .text_size(11.5)
                                                        .mono()
                                                        .text_color(color);
                                                    ui.text(format_args!("{}", log.message))
                                                        .text_size(11.5)
                                                        .mono();
                                                });
                                            });
                                        }
                                    });
                                }
                            });
                    });
            });
        }
    });

    if let Some(act) = action {
        match act {
            PluginsUiAction::Reload => app.reload_plugins(),
            PluginsUiAction::OpenImportDialog => {
                app.show_file_dialog(
                    ui,
                    DialogPurpose::ImportPlugin,
                    FileDialog::open_file()
                        .title("导入 FloatSuite 插件 (.plugin / .js)")
                        .filter("FloatSuite Plugin", &["plugin", "js"]),
                );
            }
            PluginsUiAction::CreateTemplate(idx) => app.create_plugin_from_template(idx),
            PluginsUiAction::Select(id) => {
                app.plugins.selected_id = Some(id);
                app.refresh_selected_plugin_logs();
            }
            PluginsUiAction::ToggleEnabled(id) => app.toggle_plugin_enabled(&id),
            PluginsUiAction::OpenPage(path) => {
                app.open_plugin_file_with_mode(path, PluginEditMode::Render);
            }
            PluginsUiAction::EditSource(path) => {
                app.open_plugin_file_with_mode(path, PluginEditMode::Source);
            }
            PluginsUiAction::ClearLogs => app.clear_selected_plugin_logs(),
        }
    }
}
