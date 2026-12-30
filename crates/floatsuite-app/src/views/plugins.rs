//! Winc-style Plugins management tab: active workspace plugins (local & symlinked global),
//! read-only global plugin catalog (`~/.floatsuite/plugins`) with 1-click symlink opt-in,
//! workspace trust controls, execution metrics, error diagnostics, and live `fs.log` console.

use std::path::PathBuf;

use cpui::{FileDialog, IconName, Tone, Ui};
use floatsuite_plugin::{
    PluginLogLevel, PluginOrigin, PluginStatus, builtin_templates, bundle_dir_for_entry,
};

use crate::file_dialog::DialogPurpose;
use crate::state::FloatSuiteApp;
use crate::views::{active_tab_bg, show_quiet_empty, with_chrome_icons};

enum PluginsUiAction {
    Reload,
    RestoreBuiltins,
    OpenImportDialog,
    CreateTemplate(usize),
    Select(String),
    ToggleEnabled(String),
    EnableGlobalPlugin(PathBuf),
    DisableGlobalPlugin(String),
    TrustWorkspace,
    UntrustWorkspace,
    OpenPage(PathBuf),
    EditSource(PathBuf),
    ClearLogs,
}

/// Renders the Plugins management tab.
pub fn show_plugins_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    // Sync the live `fs.log` console only when the manager's atomic `logs_rev` or selected plugin
    // changes (zero Mutex lock / VecDeque clone on steady frames).
    let live_logs_rev = app.backend.plugin_manager().logs_rev();
    let cur_logs_len = app.plugins.logs.len();
    let needs_log_sync = ui.local_mut(
        "plugins_view_logs_sync",
        || (u64::MAX, Option::<String>::None, usize::MAX),
        |cached| {
            cached.0 != live_logs_rev
                || cached.1 != app.plugins.selected_id
                || cached.2 != cur_logs_len
        },
    );
    if needs_log_sync {
        if app.plugins.selected_id.is_some() {
            app.refresh_selected_plugin_logs();
        } else {
            app.plugins.logs.clear();
        }
        let synced_len = app.plugins.logs.len();
        ui.local_mut(
            "plugins_view_logs_sync",
            || (u64::MAX, Option::<String>::None, usize::MAX),
            |cached| {
                *cached = (live_logs_rev, app.plugins.selected_id.clone(), synced_len);
            },
        );
    }

    let t = ui.theme();
    let is_dark = t.is_dark();
    let selected_fill = active_tab_bg(is_dark);
    let mut action: Option<PluginsUiAction> = None;

    let has_workspace = app.workspace.is_some();
    let workspace_trusted = app.workspace_trusted;
    let total_count = app.plugins.list.len();
    let enabled_count = app.plugins.list.iter().filter(|p| p.enabled).count();
    let total_hits: u64 = app.plugins.list.iter().map(|p| p.hits).sum();
    let selected_id = app.plugins.selected_id.clone();
    let unlinked_global_count = app
        .plugins
        .global_catalog
        .iter()
        .filter(|g| !g.linked_in_workspace)
        .count();

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Slim Winc toolbar
        let toolbar_w = ui.available_width();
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
                    for (idx, tpl) in builtin_templates().iter().enumerate() {
                        if ui
                            .menu_item(format_args!("{} ({})", tpl.display_name, tpl.bundle_name))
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
                    .button("恢复出厂插件")
                    .icon(IconName::Refresh)
                    .small()
                    .ghost()
                    .aria_label("恢复出厂插件")
                    .tooltip("恢复被删除的全局出厂插件（不覆盖已修改文件）")
                    .clicked()
                {
                    action = Some(PluginsUiAction::RestoreBuiltins);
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

                if toolbar_w >= 760.0 {
                    ui.spacer();
                }

                if has_workspace {
                    if workspace_trusted {
                        ui.badge("工作区已信任").tone(Tone::Success);
                        if ui
                            .button("撤销信任")
                            .small()
                            .ghost()
                            .aria_label("撤销工作区信任")
                            .clicked()
                        {
                            action = Some(PluginsUiAction::UntrustWorkspace);
                        }
                    } else {
                        ui.badge("受限模式").tone(Tone::Warning);
                        if ui
                            .button("信任此工作区")
                            .icon(IconName::Shield)
                            .small()
                            .primary()
                            .aria_label("插件页信任工作区")
                            .clicked()
                        {
                            action = Some(PluginsUiAction::TrustWorkspace);
                        }
                    }
                }

                ui.text(format_args!(
                    "已启用 {enabled_count}/{total_count} · 累计命中 {total_hits} 次"
                ))
                .text_sm()
                .muted()
                .tabular_nums(true);
            });

        ui.separator();

        if app.plugins.list.is_empty() && app.plugins.global_catalog.is_empty() {
            ui.column()
                .fill()
                .center()
                .p(24)
                .gap(10)
                .bg(t.background)
                .children(|ui| {
                    let msg = if has_workspace && !workspace_trusted {
                        "当前工作区处于受限模式，插件未加载；信任此工作区后可运行 .floatsuite/plugins/ 中的插件"
                    } else {
                        "暂无已加载插件：点击「新建插件模板」或将 .plugin/ 目录包放入 .floatsuite/plugins/ 即可生效"
                    };
                    show_quiet_empty(ui, IconName::Plug, msg);
                    ui.row().gap(8).items_center().children(|ui| {
                        if has_workspace && !workspace_trusted
                            && ui
                                .button("信任此工作区")
                                .icon(IconName::Shield)
                                .small()
                                .primary()
                                .clicked()
                        {
                            action = Some(PluginsUiAction::TrustWorkspace);
                        }
                        for (idx, tpl) in builtin_templates().iter().enumerate() {
                            if ui
                                .button(format_args!("创建：{}", tpl.display_name))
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
            ui.row().fill().min_w(0).gap(1).bg(t.border).children(|ui| {
                // Left: active workspace plugins + read-only global catalog (responsive width)
                let avail_w = ui.available_width();
                let rail_w = (avail_w * 0.40).clamp(180.0, 350.0);
                ui.scroll()
                    .w(rail_w)
                    .h_fill()
                    .bg(t.background)
                    .p(8)
                    .children(|ui| {
                        ui.column().w_fill().gap(8).children(|ui| {
                            // Section 1: Active workspace plugins
                            ui.row().w_fill().px(2).items_center().children(|ui| {
                                ui.text("当前工作区插件").text_size(11.5).muted();
                                ui.spacer();
                                ui.text(format_args!("{total_count}"))
                                    .text_size(11.0)
                                    .muted()
                                    .tabular_nums(true);
                            });

                            if !has_workspace {
                                ui.text("请先打开一个工作区以运行或启用插件")
                                    .text_size(11.5)
                                    .muted()
                                    .mx(4);
                            } else if !workspace_trusted {
                                ui.column()
                                    .w_fill()
                                    .p(10)
                                    .gap(6)
                                    .rounded(7)
                                    .bg(t.surface)
                                    .border(1.0, t.warning.alpha(0.45))
                                    .children(|ui| {
                                        ui.row().gap(6).items_center().children(|ui| {
                                            ui.icon(IconName::Shield)
                                                .size(14)
                                                .text_color(t.warning);
                                            ui.text("当前工作区未信任").text_sm();
                                        });
                                        ui.text("受限模式下不会执行工作区或全局插件。")
                                            .text_size(11.5)
                                            .muted();
                                        if ui
                                            .button("信任此工作区")
                                            .icon(IconName::Shield)
                                            .small()
                                            .primary()
                                            .clicked()
                                        {
                                            action = Some(PluginsUiAction::TrustWorkspace);
                                        }
                                    });
                            } else if app.plugins.list.is_empty() {
                                ui.text("当前工作区暂无已启用插件，可从下方全局插件库一键启用")
                                    .text_size(11.5)
                                    .muted()
                                    .mx(4);
                            } else {
                                for plugin in &app.plugins.list {
                                    let pid = plugin.manifest.id.clone();
                                    let is_sel = selected_id.as_deref() == Some(pid.as_str());
                                    let is_err = matches!(plugin.status, PluginStatus::Error(_));
                                    let mut enabled_val = plugin.enabled;
                                    let is_linked_global =
                                        plugin.origin == PluginOrigin::Global && plugin.is_symlink;
                                    let bundle_name = plugin
                                        .bundle_dir
                                        .as_deref()
                                        .and_then(|d| d.file_name())
                                        .map(|n| n.to_string_lossy().into_owned());
                                    let origin_label = if is_linked_global {
                                        "全局软链"
                                    } else if plugin.is_symlink {
                                        "软链"
                                    } else {
                                        "工作区"
                                    };
                                    let avg_us =
                                        plugin.total_us.checked_div(plugin.hits).unwrap_or(0);
                                    let scope_text = if plugin.manifest.scopes.is_empty() {
                                        "仅右键动作".to_owned()
                                    } else {
                                        plugin.manifest.scopes.join(", ")
                                    };

                                    ui.key(&pid, |ui| {
                                        let (_, card_resp) = ui
                                            .column()
                                            .w_fill()
                                            .min_w(0)
                                            .p(8)
                                            .gap(4)
                                            .rounded(7)
                                            .bg(if is_sel { selected_fill } else { t.surface })
                                            .when(!is_sel, |c| c.hover(|s| s.bg(t.muted)))
                                            .border(
                                                1.0,
                                                if is_sel {
                                                    t.accent.alpha(0.45)
                                                } else {
                                                    t.border
                                                },
                                            )
                                            .children_with_response(|ui| {
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .gap(4)
                                                    .items_center()
                                                    .overflow_hidden()
                                                    .children(|ui| {
                                                        ui.row()
                                                            .w_fill()
                                                            .min_w(0)
                                                            .overflow_hidden()
                                                            .children(|ui| {
                                                                if ui
                                                                    .button(format_args!(
                                                                        "{}",
                                                                        plugin.manifest.name
                                                                    ))
                                                                    .icon(if is_linked_global {
                                                                        IconName::Link
                                                                    } else {
                                                                        IconName::Plug
                                                                    })
                                                                    .ghost()
                                                                    .small()
                                                                    .aria_label(format_args!(
                                                                        "选择插件 {}",
                                                                        plugin.manifest.name
                                                                    ))
                                                                    .clicked()
                                                                {
                                                                    action = Some(
                                                                        PluginsUiAction::Select(
                                                                            pid.clone(),
                                                                        ),
                                                                    );
                                                                }
                                                            });
                                                        ui.badge(origin_label).tone(
                                                            if is_linked_global {
                                                                Tone::Neutral
                                                            } else {
                                                                Tone::Accent
                                                            },
                                                        );
                                                        if ui
                                                            .switch(&mut enabled_val, "")
                                                            .aria_label(format_args!(
                                                                "启用插件 {}",
                                                                plugin.manifest.id
                                                            ))
                                                            .changed()
                                                        {
                                                            action = Some(
                                                                PluginsUiAction::ToggleEnabled(
                                                                    pid.clone(),
                                                                ),
                                                            );
                                                        }
                                                        if is_linked_global
                                                            && let Some(bname) = bundle_name.clone()
                                                        {
                                                            with_chrome_icons(ui, |ui| {
                                                                if ui
                                                                    .button("取消启用")
                                                                    .icon(IconName::Trash)
                                                                    .icon_only()
                                                                    .small()
                                                                    .ghost()
                                                                    .aria_label(format_args!(
                                                                        "取消启用全局插件 {}",
                                                                        plugin.manifest.id
                                                                    ))
                                                                    .tooltip("取消启用（仅移除工作区软链接，保留全局源插件）")
                                                                    .clicked()
                                                                {
                                                                    action = Some(
                                                                        PluginsUiAction::DisableGlobalPlugin(
                                                                            bname,
                                                                        ),
                                                                    );
                                                                }
                                                            });
                                                        }
                                                    });

                                                ui.row()
                                                    .w_fill()
                                                    .gap(4)
                                                    .items_center()
                                                    .children(|ui| {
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
                                                                ui.badge("Resp")
                                                                    .tone(Tone::Success);
                                                            }
                                                            if plugin.has_action_hook
                                                                && !plugin
                                                                    .manifest
                                                                    .actions
                                                                    .is_empty()
                                                            {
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

                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .overflow_hidden()
                                                    .children(|ui| {
                                                        ui.text(format_args!(
                                                            "Scope: {scope_text}"
                                                        ))
                                                        .text_size(11)
                                                        .muted()
                                                        .truncate();
                                                    });
                                            });
                                        if card_resp.clicked() && action.is_none() {
                                            action = Some(PluginsUiAction::Select(pid.clone()));
                                        }
                                    });
                                }
                            }

                            // Section 2: Global plugin library (`~/.floatsuite/plugins`)
                            if !app.plugins.global_catalog.is_empty() {
                                ui.separator();
                                ui.row().w_fill().px(2).items_center().children(|ui| {
                                    ui.text("全局插件库 (~/.floatsuite/plugins)")
                                        .text_size(11.5)
                                        .muted();
                                    ui.spacer();
                                    ui.text(format_args!(
                                        "未启用 {unlinked_global_count}/{}",
                                        app.plugins.global_catalog.len()
                                    ))
                                    .text_size(11.0)
                                    .muted()
                                    .tabular_nums(true);
                                });

                                for item in &app.plugins.global_catalog {
                                    if item.linked_in_workspace {
                                        continue;
                                    }
                                    let dir_name = item.dir_name.clone();
                                    let bundle_dir = item.bundle_dir.clone();
                                    let entry_path = item.entry_path.clone();
                                    let can_enable = has_workspace && workspace_trusted;
                                    ui.key(("global_cat", &dir_name), |ui| {
                                        ui.column()
                                            .w_fill()
                                            .min_w(0)
                                            .p(8)
                                            .gap(4)
                                            .rounded(7)
                                            .bg(t.surface)
                                            .border(1.0, t.border)
                                            .children(|ui| {
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .gap(6)
                                                    .items_center()
                                                    .overflow_hidden()
                                                    .children(|ui| {
                                                        ui.row()
                                                            .w_fill()
                                                            .min_w(0)
                                                            .gap(6)
                                                            .items_center()
                                                            .overflow_hidden()
                                                            .children(|ui| {
                                                                ui.icon(IconName::Globe)
                                                                    .size(13)
                                                                    .text_color(t.muted_foreground);
                                                                ui.text(format_args!(
                                                                    "{}",
                                                                    item.display_name
                                                                ))
                                                                .text_sm()
                                                                .truncate();
                                                            });
                                                        with_chrome_icons(ui, |ui| {
                                                            if item.has_entry
                                                                && ui
                                                                    .button("源码")
                                                                    .icon(IconName::FileCode)
                                                                    .icon_only()
                                                                    .small()
                                                                    .ghost()
                                                                    .aria_label(format_args!(
                                                                        "查看全局插件源码 {dir_name}"
                                                                    ))
                                                                    .tooltip("查看源码")
                                                                    .clicked()
                                                            {
                                                                action = Some(
                                                                    PluginsUiAction::EditSource(
                                                                        entry_path.clone(),
                                                                    ),
                                                                );
                                                            }
                                                        });
                                                        if ui
                                                            .button("启用")
                                                            .icon(IconName::Link)
                                                            .small()
                                                            .outline()
                                                            .disabled(!can_enable)
                                                            .aria_label(format_args!(
                                                                "在当前工作区启用 {dir_name}"
                                                            ))
                                                            .tooltip(if !has_workspace {
                                                                "请先打开工作区"
                                                            } else if !workspace_trusted {
                                                                "请先信任当前工作区"
                                                            } else {
                                                                "在当前工作区 .floatsuite/plugins/ 中创建软链接并启用"
                                                            })
                                                            .clicked()
                                                        {
                                                            action = Some(
                                                                PluginsUiAction::EnableGlobalPlugin(
                                                                    bundle_dir.clone(),
                                                                ),
                                                            );
                                                        }
                                                    });

                                                if !item.description.is_empty() {
                                                    ui.text(format_args!("{}", item.description))
                                                        .text_size(11.0)
                                                        .muted()
                                                        .truncate();
                                                }
                                                ui.text(format_args!("{}", item.dir_name))
                                                    .text_size(10.5)
                                                    .mono()
                                                    .muted()
                                                    .truncate();
                                            });
                                    });
                                }
                                if unlinked_global_count == 0 {
                                    ui.text("所有全局插件均已在当前工作区启用")
                                        .text_size(11.5)
                                        .muted()
                                        .mx(4);
                                }
                            }
                        });
                    });

                // Right: selected plugin details + error diagnostics + live fs.log console
                ui.column()
                    .fill()
                    .min_w(0)
                    .overflow_hidden()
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
                                    "选择一个已启用插件查看详情与运行日志",
                                );
                            });
                            return;
                        };

                        let path_clone = plugin.path.clone();
                        let path_for_source = plugin.path.clone();
                        let linked_bundle_name =
                            if plugin.origin == PluginOrigin::Global && plugin.is_symlink {
                                plugin
                                    .bundle_dir
                                    .as_deref()
                                    .and_then(|d| d.file_name())
                                    .map(|n| n.to_string_lossy().into_owned())
                            } else {
                                None
                            };
                        let detail_hdr_w = ui.available_width().max(120.0);
                        ui.flow()
                            .w_fill()
                            .min_w(0)
                            .gap_x(8)
                            .gap_y(6)
                            .items_center()
                            .children(|ui| {
                                ui.row()
                                    .min_w(0)
                                    .max_w(detail_hdr_w)
                                    .gap(6)
                                    .items_center()
                                    .overflow_hidden()
                                    .children(|ui| {
                                        ui.text(format_args!(
                                            "{}  ({})",
                                            plugin.manifest.name, plugin.manifest.id
                                        ))
                                        .text_sm()
                                        .truncate();
                                        if !plugin.manifest.version.is_empty() {
                                            ui.badge(format_args!("v{}", plugin.manifest.version));
                                        }
                                        if linked_bundle_name.is_some() {
                                            ui.badge("全局软链").tone(Tone::Neutral);
                                        }
                                    });
                                ui.spacer();
                                ui.row().gap(6).items_center().children(|ui| {
                                    if let Some(bname) = linked_bundle_name
                                        && ui
                                            .button("取消启用")
                                            .icon(IconName::Trash)
                                            .small()
                                            .ghost()
                                            .clicked()
                                    {
                                        action =
                                            Some(PluginsUiAction::DisableGlobalPlugin(bname));
                                    }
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
                                        action =
                                            Some(PluginsUiAction::EditSource(path_for_source));
                                    }
                                });
                            });

                        if !plugin.manifest.description.is_empty() {
                            ui.row().w_fill().min_w(0).children(|ui| {
                                ui.text(format_args!("{}", plugin.manifest.description))
                                    .text_sm()
                                    .muted();
                            });
                        }

                        ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                            ui.text(format_args!("文件位置: {}", plugin.path.display()))
                                .text_size(11.5)
                                .mono()
                                .muted()
                                .truncate();
                        });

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
                            ui.column().w_fill().min_w(0).gap(5).children(|ui| {
                                ui.text(format_args!(
                                    "右键动作 ({})",
                                    plugin.manifest.actions.len()
                                ))
                                .text_size(11.5)
                                .muted();
                                ui.flow()
                                    .w_fill()
                                    .min_w(0)
                                    .gap_x(6)
                                    .gap_y(5)
                                    .children(|ui| {
                                        for act in &plugin.manifest.actions {
                                            ui.badge(format_args!("{}", act.title));
                                        }
                                    });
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

                        ui.column()
                            .w_fill()
                            .h_fill()
                            .min_w(0)
                            .min_h(0)
                            .bg(t.surface)
                            .border(1.0, t.border)
                            .rounded(6)
                            .p(8)
                            .children(|ui| {
                                if app.plugins.logs.is_empty() {
                                    ui.text("暂无日志输出（在插件内调用 floatsuite.log.info(...) 将显示在这里）")
                                        .text_size(11.5)
                                        .muted();
                                } else {
                                    ui.list(app.plugins.logs.len())
                                        .estimated_row_height(18.0)
                                        .fill()
                                        .stick_to_end()
                                        .scrollbar_gutter()
                                        .row_key(|idx| app.plugins.logs[idx].seq)
                                        .show(|ui, idx| {
                                            let log = &app.plugins.logs[idx];
                                            let (lvl_label, color) = match log.level {
                                                PluginLogLevel::Info => {
                                                    ("INFO", t.muted_foreground)
                                                }
                                                PluginLogLevel::Warn => ("WARN", t.warning),
                                                PluginLogLevel::Error => ("ERR ", t.danger),
                                            };
                                            ui.key(("plog", log.seq), |ui| {
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .py(1.5)
                                                    .gap(6)
                                                    .children(|ui| {
                                                        ui.text(lvl_label)
                                                            .text_size(11.5)
                                                            .mono()
                                                            .text_color(color);
                                                        ui.text(format_args!("{}", log.message))
                                                            .text_size(11.5)
                                                            .mono()
                                                            .w_fill()
                                                            .selectable();
                                                    });
                                            });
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
            PluginsUiAction::RestoreBuiltins => app.restore_builtin_plugins(),
            PluginsUiAction::OpenImportDialog => {
                app.show_file_dialog(
                    ui,
                    DialogPurpose::ImportPlugin,
                    FileDialog::open_folder().title("导入 FloatSuite 插件包 (.plugin)"),
                );
            }
            PluginsUiAction::CreateTemplate(idx) => app.create_plugin_from_template(idx),
            PluginsUiAction::Select(id) => {
                app.plugins.selected_id = Some(id);
                app.refresh_selected_plugin_logs();
            }
            PluginsUiAction::ToggleEnabled(id) => app.toggle_plugin_enabled(&id),
            PluginsUiAction::EnableGlobalPlugin(bundle_dir) => {
                if let Err(err) = app.enable_global_plugin_in_workspace(&bundle_dir) {
                    app.status_message = Some(err);
                }
            }
            PluginsUiAction::DisableGlobalPlugin(bundle_name) => {
                if let Err(err) = app.disable_global_plugin_in_workspace(&bundle_name) {
                    app.status_message = Some(err);
                }
            }
            PluginsUiAction::TrustWorkspace => app.trust_current_workspace(),
            PluginsUiAction::UntrustWorkspace => app.untrust_current_workspace(),
            PluginsUiAction::OpenPage(path) => {
                if let Some(bundle) = bundle_dir_for_entry(&path) {
                    app.open_plugin_bundle_tab(bundle);
                } else {
                    app.open_path(path);
                }
            }
            PluginsUiAction::EditSource(path) => {
                app.open_file_tab(path);
            }
            PluginsUiAction::ClearLogs => app.clear_selected_plugin_logs(),
        }
    }
}
