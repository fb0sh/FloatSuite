//! Winc-style Plugins management tab: active workspace plugins (local & symlinked global),
//! read-only global plugin catalog (`~/.floatsuite/plugins`) with 1-click symlink opt-in,
//! workspace trust controls, execution metrics, error diagnostics, and live `fs.log` console.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;

use cpui::{FileDialog, IconName, Tone, Ui};
use floatsuite_plugin::{
    PluginLogLevel, PluginOrigin, PluginStatus, RegistryIndexEntry, builtin_templates,
    bundle_dir_for_entry,
};

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

fn short_commit_slice(commit: &str) -> &str {
    let mut end = commit.len().min(7);
    while end > 0 && !commit.is_char_boundary(end) {
        end -= 1;
    }
    &commit[..end]
}

fn hash_str_u64(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

use crate::file_dialog::DialogPurpose;
use crate::state::{FloatSuiteApp, PluginsTabView, SettingsSection};
use crate::views::{active_tab_bg, show_quiet_empty, with_chrome_icons};

enum PluginsUiAction {
    SetView(PluginsTabView),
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
    OpenPluginHome(String),
    ClearLogs,
    StoreRefresh,
    StoreSelectCategory(String),
    StoreInstallEntry(Box<RegistryIndexEntry>),
    StoreUninstall(String),
    StoreCancelInstall,
    StoreOpenGithubDialog,
    StoreCloseGithubDialog,
    StoreSubmitGithubInstall,
    StoreOpenSettings,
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
    let active_view = app.plugins.store.view;
    let updates_available = app.store_updates_available_count();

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
                // View switcher: 已安装 | 插件商店
                ui.row()
                    .p(2)
                    .gap(2)
                    .rounded(6)
                    .border(1.0, t.border)
                    .items_center()
                    .children(|ui| {
                        let installed_btn = ui
                            .button("已安装")
                            .small()
                            .aria_label("切换到已安装插件")
                            .ghost();
                        if active_view == PluginsTabView::Installed {
                            if installed_btn.primary().clicked() {
                                action = Some(PluginsUiAction::SetView(PluginsTabView::Installed));
                            }
                        } else if installed_btn.clicked() {
                            action = Some(PluginsUiAction::SetView(PluginsTabView::Installed));
                        }

                        let store_clicked = if updates_available > 0 {
                            let store_btn = ui
                                .button(format_args!("插件商店 ({updates_available})"))
                                .small()
                                .aria_label("切换到插件商店")
                                .ghost();
                            if active_view == PluginsTabView::Store {
                                store_btn.primary().clicked()
                            } else {
                                store_btn.clicked()
                            }
                        } else {
                            let store_btn = ui
                                .button("插件商店")
                                .small()
                                .aria_label("切换到插件商店")
                                .ghost();
                            if active_view == PluginsTabView::Store {
                                store_btn.primary().clicked()
                            } else {
                                store_btn.clicked()
                            }
                        };
                        if store_clicked {
                            action = Some(PluginsUiAction::SetView(PluginsTabView::Store));
                        }
                    });

                if active_view == PluginsTabView::Store {
                    if ui
                        .button("从 GitHub 安装")
                        .icon(IconName::Download)
                        .small()
                        .primary()
                        .aria_label("从 GitHub 仓库安装插件")
                        .tooltip("输入任意 GitHub 插件仓库 URL（1 Repo = 1 插件），安装前强制通过 QuickJS-NG 沙箱验真")
                        .clicked()
                    {
                        action = Some(PluginsUiAction::StoreOpenGithubDialog);
                    }

                    if ui
                        .button("刷新商店")
                        .icon(IconName::Refresh)
                        .small()
                        .outline()
                        .disabled(app.plugins.store.loading)
                        .aria_label("刷新插件商店")
                        .clicked()
                    {
                        action = Some(PluginsUiAction::StoreRefresh);
                    }

                    if ui
                        .button("配置商店源")
                        .icon(IconName::Settings)
                        .small()
                        .ghost()
                        .aria_label("配置插件商店源")
                        .clicked()
                    {
                        action = Some(PluginsUiAction::StoreOpenSettings);
                    }

                    if toolbar_w >= 760.0 {
                        ui.spacer();
                    }

                    ui.badge("1 Repo = 1 插件 · 沙箱验真").tone(Tone::Accent);
                } else {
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
                }
            });

        ui.separator();

        if active_view == PluginsTabView::Store {
            show_plugin_store_body(app, ui, &mut action);
        } else if app.plugins.list.is_empty() && app.plugins.global_catalog.is_empty() {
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
                        let home_dir = app.global_dir.plugin_home_for(&plugin.manifest.id);
                        let pid_for_home = plugin.manifest.id.clone();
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
                                    .overflow_hidden()
                                    .children(|ui| {
                                        ui.text(format_args!(
                                            "插件家目录: {}",
                                            home_dir.display()
                                        ))
                                        .text_size(11.5)
                                        .mono()
                                        .muted()
                                        .truncate();
                                    });
                                if ui
                                    .button("打开家目录")
                                    .icon(IconName::FolderOpen)
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("打开插件家目录 {pid_for_home}"))
                                    .tooltip("打开该插件跨工作区持久化家目录（~/.floatsuite/plugin-home/<id>，可存放外部工具、字典与共享数据）")
                                    .clicked()
                                {
                                    action = Some(PluginsUiAction::OpenPluginHome(pid_for_home));
                                }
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

    show_github_install_dialog(app, ui, &mut action);

    if let Some(act) = action {
        match act {
            PluginsUiAction::SetView(view) => {
                app.plugins.store.view = view;
                if view == PluginsTabView::Store {
                    app.refresh_installed_plugin_provenance();
                    if app.plugins.store.index.is_none() && !app.plugins.store.loading {
                        app.refresh_plugin_store_index();
                    }
                }
            }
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
            PluginsUiAction::OpenPluginHome(plugin_id) => {
                app.open_plugin_home_dir(&plugin_id);
            }
            PluginsUiAction::ClearLogs => app.clear_selected_plugin_logs(),
            PluginsUiAction::StoreRefresh => app.refresh_plugin_store_index(),
            PluginsUiAction::StoreSelectCategory(cat) => {
                app.plugins.store.selected_category = cat;
            }
            PluginsUiAction::StoreInstallEntry(entry) => {
                let auto_enable = app.workspace.is_some() && app.workspace_trusted;
                app.install_registry_plugin_entry(*entry, auto_enable);
            }
            PluginsUiAction::StoreUninstall(id) => app.uninstall_store_plugin(&id),
            PluginsUiAction::StoreCancelInstall => {
                if let Some(cancel) = app.plugins.store.install_cancel.as_ref() {
                    cancel.store(true, std::sync::atomic::Ordering::Release);
                }
            }
            PluginsUiAction::StoreOpenGithubDialog => {
                app.plugins.store.github_dialog_open = true;
                app.plugins.store.github_error = None;
                ui.open_dialog("plugin_store_github_install_modal");
            }
            PluginsUiAction::StoreCloseGithubDialog => {
                app.plugins.store.github_dialog_open = false;
                app.plugins.store.github_error = None;
                ui.close_dialog("plugin_store_github_install_modal");
            }
            PluginsUiAction::StoreSubmitGithubInstall => {
                let raw = app.plugins.store.github_url_input.clone();
                let auto_enable = app.plugins.store.github_auto_enable;
                app.install_plugin_from_github_url(&raw, auto_enable);
            }
            PluginsUiAction::StoreOpenSettings => {
                app.open_settings_tab(SettingsSection::Plugins);
            }
        }
    }
}

fn capability_badge_label(cap: &str) -> (&'static str, Tone) {
    match cap {
        "ui" => ("原生 UI", Tone::Accent),
        "proxy" => ("流量钩子", Tone::Warning),
        "actions" => ("右键动作", Tone::Neutral),
        "http" => ("HTTP 发包", Tone::Warning),
        "ws" => ("WebSocket", Tone::Accent),
        "ai" => ("AI 能力", Tone::Accent),
        "browser" => ("浏览器联动", Tone::Accent),
        "sqlite" => ("SQLite", Tone::Neutral),
        "workspace" => ("工作区文件", Tone::Warning),
        "home" => ("插件家目录", Tone::Neutral),
        "exec" => ("本机命令 · 慎用", Tone::Danger),
        "tasks" => ("后台任务", Tone::Neutral),
        _ => ("扩展", Tone::Neutral),
    }
}

#[derive(Default)]
struct StoreCategoriesCache {
    index_ptr: usize,
    index_len: usize,
    generated_at: String,
    categories: Arc<Vec<String>>,
}

#[derive(Default)]
struct StoreFilterCache {
    index_ptr: usize,
    index_len: usize,
    generated_at: String,
    search: String,
    selected_category: String,
    valid: bool,
    filtered_indices: Arc<Vec<usize>>,
}

#[derive(Default)]
struct GlobalCatalogMapCache {
    ptr: usize,
    len: usize,
    sig: u64,
    by_id: Arc<HashMap<String, bool>>,
}

fn show_plugin_store_body(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    action: &mut Option<PluginsUiAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let has_workspace = app.workspace.is_some();
    let workspace_trusted = app.workspace_trusted;

    // Memoize distinct store categories in `ui.local_mut` (zero per-pass dedup/String clones).
    let (index_ptr, index_len, generated_at_str) = match app.plugins.store.index.as_ref() {
        Some(idx) => (
            idx.plugins.as_ptr() as usize,
            idx.plugins.len(),
            idx.generated_at.as_str(),
        ),
        None => (0usize, 0usize, ""),
    };
    let categories: Arc<Vec<String>> = ui.local_mut(
        "plugin_store_categories_cache",
        StoreCategoriesCache::default,
        |cache| {
            if cache.index_ptr != index_ptr
                || cache.index_len != index_len
                || cache.generated_at != generated_at_str
            {
                let mut cats: Vec<String> = Vec::new();
                if let Some(ref idx) = app.plugins.store.index {
                    for item in &idx.plugins {
                        for cat in &item.entry.categories {
                            let c = cat.trim();
                            if !c.is_empty() && !cats.iter().any(|x| x.eq_ignore_ascii_case(c)) {
                                cats.push(c.to_owned());
                            }
                        }
                    }
                }
                cache.index_ptr = index_ptr;
                cache.index_len = index_len;
                cache.generated_at.clear();
                cache.generated_at.push_str(generated_at_str);
                cache.categories = Arc::new(cats);
            }
            Arc::clone(&cache.categories)
        },
    );

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Search & category filter row (Winc no-gray-bar)
        ui.flow()
            .w_fill()
            .px(12)
            .py(8)
            .gap(8)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                ui.text_input(&mut app.plugins.store.search)
                    .w(280)
                    .placeholder("搜索插件名称、ID、作者、分类或仓库...")
                    .aria_label("搜索商店插件");

                let sel_cat = app.plugins.store.selected_category.as_str();
                let all_btn = ui.button("全部").small().aria_label("筛选分类 全部").ghost();
                if sel_cat == "all" {
                    if all_btn.primary().clicked() {
                        *action = Some(PluginsUiAction::StoreSelectCategory("all".to_owned()));
                    }
                } else if all_btn.clicked() {
                    *action = Some(PluginsUiAction::StoreSelectCategory("all".to_owned()));
                }

                for cat in categories.iter() {
                    ui.key(("cat", cat.as_str()), |ui| {
                        let b = ui
                            .button(format_args!("{cat}"))
                            .small()
                            .aria_label(format_args!("筛选分类 {cat}"))
                            .ghost();
                        if sel_cat.eq_ignore_ascii_case(cat) {
                            if b.primary().clicked() {
                                *action = Some(PluginsUiAction::StoreSelectCategory(cat.clone()));
                            }
                        } else if b.clicked() {
                            *action = Some(PluginsUiAction::StoreSelectCategory(cat.clone()));
                        }
                    });
                }
            });

        ui.separator();

        // Live progress / notice / error strip
        if let Some(ref busy_key) = app.plugins.store.busy_key {
            ui.row()
                .w_fill()
                .px(14)
                .py(8)
                .gap(8)
                .items_center()
                .bg(t.accent.alpha(if is_dark { 0.14 } else { 0.08 }))
                .children(|ui| {
                    ui.icon(IconName::Download).size(14).text_color(t.accent);
                    ui.text(format_args!(
                        "[{}] {}",
                        busy_key, app.plugins.store.busy_stage
                    ))
                    .text_size(12.0);
                    ui.spacer();
                    if ui
                        .button("取消")
                        .small()
                        .ghost()
                        .aria_label("取消插件下载安装")
                        .clicked()
                    {
                        *action = Some(PluginsUiAction::StoreCancelInstall);
                    }
                });
            ui.separator();
        } else if let Some(ref err) = app.plugins.store.error {
            ui.column()
                .w_fill()
                .px(14)
                .py(8)
                .gap(4)
                .bg(t.danger.alpha(if is_dark { 0.14 } else { 0.08 }))
                .children(|ui| {
                    ui.text(format_args!("{err}"))
                        .text_size(12.0)
                        .text_color(t.danger)
                        .selectable();
                });
            ui.separator();
        } else if let Some(ref notice) = app.plugins.store.notice {
            ui.row()
                .w_fill()
                .px(14)
                .py(7)
                .gap(8)
                .items_center()
                .bg(t.success.alpha(if is_dark { 0.14 } else { 0.08 }))
                .children(|ui| {
                    ui.icon(IconName::Check).size(13).text_color(t.success);
                    ui.text(format_args!("{notice}"))
                        .text_size(12.0)
                        .text_color(t.success);
                });
            ui.separator();
        }

        if app.plugins.store.loading && app.plugins.store.index.is_none() {
            ui.column().fill().center().p(24).gap(8).children(|ui| {
                show_quiet_empty(
                    ui,
                    IconName::Refresh,
                    "正在从 registry 分支拉取插件商店索引...",
                );
            });
            return;
        }

        let query = app.plugins.store.search.trim();
        let sel_cat = app.plugins.store.selected_category.as_str();
        let filtered_indices: Arc<Vec<usize>> = ui.local_mut(
            "plugin_store_filter_cache",
            StoreFilterCache::default,
            |cache| {
                if !cache.valid
                    || cache.index_ptr != index_ptr
                    || cache.index_len != index_len
                    || cache.generated_at != generated_at_str
                    || cache.search != query
                    || cache.selected_category != sel_cat
                {
                    let indices: Vec<usize> = app
                        .plugins
                        .store
                        .index
                        .as_ref()
                        .map(|idx| {
                            idx.plugins
                                .iter()
                                .enumerate()
                                .filter(|(_, item)| {
                                    let cat_ok = sel_cat == "all"
                                        || item
                                            .entry
                                            .categories
                                            .iter()
                                            .any(|c| c.eq_ignore_ascii_case(sel_cat));
                                    if !cat_ok {
                                        return false;
                                    }
                                    if query.is_empty() {
                                        return true;
                                    }
                                    let e = &item.entry;
                                    contains_ignore_ascii_case(&e.id, query)
                                        || contains_ignore_ascii_case(&e.display_name, query)
                                        || contains_ignore_ascii_case(&e.description, query)
                                        || contains_ignore_ascii_case(&e.author, query)
                                        || contains_ignore_ascii_case(&e.repo, query)
                                        || e.categories
                                            .iter()
                                            .any(|c| contains_ignore_ascii_case(c, query))
                                })
                                .map(|(i, _)| i)
                                .collect()
                        })
                        .unwrap_or_default();
                    cache.index_ptr = index_ptr;
                    cache.index_len = index_len;
                    cache.generated_at.clear();
                    cache.generated_at.push_str(generated_at_str);
                    cache.search.clear();
                    cache.search.push_str(query);
                    cache.selected_category.clear();
                    cache.selected_category.push_str(sel_cat);
                    cache.valid = true;
                    cache.filtered_indices = Arc::new(indices);
                }
                Arc::clone(&cache.filtered_indices)
            },
        );

        if filtered_indices.is_empty() {
            ui.column()
                .fill()
                .center()
                .p(28)
                .gap(10)
                .bg(t.background)
                .children(|ui| {
                    let msg = if app.plugins.store.index.is_none() {
                        "暂未拉取到插件商店索引，请检查网络/代理设置后点击「刷新商店」，或直接通过 GitHub URL 安装"
                    } else if !query.is_empty() || sel_cat != "all" {
                        "没有匹配当前搜索或分类条件的插件"
                    } else {
                        "插件商店目前还没有收录第三方插件：你可以直接点击「从 GitHub 安装」安装任意合规插件仓库，或向 registry 分支提 PR 收录你的插件"
                    };
                    show_quiet_empty(ui, IconName::Plug, msg);
                    ui.row().gap(8).items_center().children(|ui| {
                        if ui
                            .button("从 GitHub 安装")
                            .icon(IconName::Download)
                            .small()
                            .primary()
                            .clicked()
                        {
                            *action = Some(PluginsUiAction::StoreOpenGithubDialog);
                        }
                        if ui
                            .button("刷新商店")
                            .icon(IconName::Refresh)
                            .small()
                            .outline()
                            .clicked()
                        {
                            *action = Some(PluginsUiAction::StoreRefresh);
                        }
                    });
                });
            return;
        }

        // O(1) memoized lookup table from plugin id (`dir_name` without `.plugin`) -> `linked_in_workspace`.
        let cat_ptr = app.plugins.global_catalog.as_ptr() as usize;
        let cat_len = app.plugins.global_catalog.len();
        let cat_sig = {
            let mut h = DefaultHasher::new();
            for g in &app.plugins.global_catalog {
                g.dir_name.hash(&mut h);
                g.linked_in_workspace.hash(&mut h);
            }
            h.finish()
        };
        let global_cat_by_id: Arc<HashMap<String, bool>> = ui.local_mut(
            "plugin_store_global_cat_map",
            GlobalCatalogMapCache::default,
            |cache| {
                if cache.ptr != cat_ptr || cache.len != cat_len || cache.sig != cat_sig {
                    let mut map = HashMap::with_capacity(app.plugins.global_catalog.len());
                    for g in &app.plugins.global_catalog {
                        let key = g
                            .dir_name
                            .strip_suffix(".plugin")
                            .unwrap_or(&g.dir_name);
                        map.insert(key.to_owned(), g.linked_in_workspace);
                    }
                    cache.ptr = cat_ptr;
                    cache.len = cat_len;
                    cache.sig = cat_sig;
                    cache.by_id = Arc::new(map);
                }
                Arc::clone(&cache.by_id)
            },
        );

        let busy = app.plugins.store.busy_key.is_some();
        let Some(ref store_idx) = app.plugins.store.index else {
            return;
        };
        let store_plugins = &store_idx.plugins;
        let installed_provenance = &app.plugins.store.installed_provenance;
        let total_filtered = filtered_indices.len();

        ui.column()
            .fill()
            .min_w(0)
            .min_h(0)
            .bg(t.background)
            .children(|ui| {
                ui.list(total_filtered)
                    .estimated_row_height(112.0)
                    .fill()
                    .scrollbar_gutter()
                    .row_key(|vis_idx| {
                        hash_str_u64(&store_plugins[filtered_indices[vis_idx]].entry.id)
                    })
                    .show(|ui, vis_idx| {
                        let item = &store_plugins[filtered_indices[vis_idx]];
                        let id = item.entry.id.as_str();
                        let prov = installed_provenance.get(id);
                        let global_linked = global_cat_by_id.get(id).copied();
                        let is_installed = prov.is_some() || global_linked.is_some();
                        let has_update = prov.is_some_and(|p| {
                            p.commit != item.entry.commit || p.version != item.entry.version
                        });
                        let is_linked = global_linked.unwrap_or(false);
                        let short_sha = short_commit_slice(&item.entry.commit);

                        ui.key(("store_item", id), |ui| {
                            ui.column()
                                .w_fill()
                                .min_w(0)
                                .px(14)
                                .pt(if vis_idx == 0 { 14 } else { 0 })
                                .pb(if vis_idx + 1 == total_filtered { 14 } else { 10 })
                                .children(|ui| {
                                    ui.column()
                                        .w_fill()
                                        .min_w(0)
                                        .p(12)
                                        .gap(6)
                                        .rounded(8)
                                        .bg(t.background)
                                        .border(1.0, t.border)
                                        .children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .gap(8)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.icon(IconName::Plug)
                                                        .size(15)
                                                        .text_color(t.accent);
                                                    ui.text(item.entry.display_name.as_str())
                                                        .text_size(13.5);
                                                    ui.badge(format_args!(
                                                        "v{}",
                                                        item.entry.version
                                                    ))
                                                    .tone(Tone::Neutral);
                                                    if !item.sha256.is_empty() {
                                                        ui.badge("已验证 ✓").tone(Tone::Success);
                                                    }
                                                    if is_installed && !has_update {
                                                        ui.badge("已安装").tone(Tone::Accent);
                                                    }
                                                    ui.spacer();

                                                    if has_update {
                                                        if ui
                                                            .button(format_args!(
                                                                "更新到 v{}",
                                                                item.entry.version
                                                            ))
                                                            .icon(IconName::Download)
                                                            .small()
                                                            .primary()
                                                            .disabled(busy)
                                                            .aria_label(format_args!(
                                                                "更新插件 {id}"
                                                            ))
                                                            .clicked()
                                                        {
                                                            *action = Some(
                                                                PluginsUiAction::StoreInstallEntry(
                                                                    Box::new(item.clone()),
                                                                ),
                                                            );
                                                        }
                                                    } else if !is_installed {
                                                        if ui
                                                            .button("校验并安装")
                                                            .icon(IconName::Download)
                                                            .small()
                                                            .primary()
                                                            .disabled(busy)
                                                            .aria_label(format_args!(
                                                                "安装插件 {id}"
                                                            ))
                                                            .clicked()
                                                        {
                                                            *action = Some(
                                                                PluginsUiAction::StoreInstallEntry(
                                                                    Box::new(item.clone()),
                                                                ),
                                                            );
                                                        }
                                                    } else if has_workspace
                                                        && workspace_trusted
                                                        && !is_linked
                                                        && ui
                                                            .button("启用到工作区")
                                                            .icon(IconName::Plug)
                                                            .small()
                                                            .outline()
                                                            .aria_label(format_args!(
                                                                "在当前工作区启用 {id}"
                                                            ))
                                                            .clicked()
                                                    {
                                                        let bundle_path = app
                                                            .global_dir
                                                            .plugins_dir()
                                                            .join(format!("{id}.plugin"));
                                                        *action = Some(
                                                            PluginsUiAction::EnableGlobalPlugin(
                                                                bundle_path,
                                                            ),
                                                        );
                                                    }

                                                    if prov.is_some()
                                                        && ui
                                                            .button("卸载")
                                                            .icon(IconName::Trash)
                                                            .small()
                                                            .ghost()
                                                            .disabled(busy)
                                                            .aria_label(format_args!(
                                                                "卸载插件 {id}"
                                                            ))
                                                            .clicked()
                                                    {
                                                        *action = Some(
                                                            PluginsUiAction::StoreUninstall(
                                                                id.to_owned(),
                                                            ),
                                                        );
                                                    }
                                                });

                                            ui.text(item.entry.description.as_str())
                                                .text_size(12.0)
                                                .muted();

                                            ui.flow()
                                                .w_fill()
                                                .gap(6)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.text(format_args!(
                                                        "{} · {}@{}",
                                                        item.entry.author,
                                                        item.entry.repo,
                                                        short_sha
                                                    ))
                                                    .text_size(11.0)
                                                    .mono()
                                                    .muted();

                                                    for cap in &item.capabilities {
                                                        let (lbl, tone) =
                                                            capability_badge_label(cap);
                                                        ui.badge(lbl).tone(tone);
                                                    }
                                                    for cat in &item.entry.categories {
                                                        ui.badge(format_args!("#{cat}"))
                                                            .tone(Tone::Neutral);
                                                    }
                                                });
                                        });
                                });
                        });
                    });
            });
    });
}

fn show_github_install_dialog(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    action: &mut Option<PluginsUiAction>,
) {
    const MODAL_ID: &str = "plugin_store_github_install_modal";
    if !app.plugins.store.github_dialog_open {
        if ui.is_dialog_open(MODAL_ID) {
            ui.close_dialog(MODAL_ID);
        }
        return;
    }
    let t = ui.theme();
    let busy = app.plugins.store.busy_key.is_some();
    let modal_w = (ui.window_size().0 - 64.0).clamp(300.0, 500.0);

    ui.dialog(MODAL_ID)
        .title("从 GitHub 仓库安装插件")
        .children(|ui| {
            ui.column().w(modal_w).gap(10).children(|ui| {
                ui.text(
                    "1 Repo = 1 插件：输入仓库地址后将拉取归档并在本地 QuickJS-NG 沙箱完成 5 层有效性验真",
                )
                .text_size(12.0)
                .muted();

                ui.field("GitHub 仓库地址（owner/repo、owner/repo@ref 或完整 URL）")
                    .children(|ui| {
                        let resp = ui
                            .text_input(&mut app.plugins.store.github_url_input)
                            .w_fill()
                            .placeholder("https://github.com/owner/floatsuite-my-plugin")
                            .aria_label("GitHub 插件仓库地址");
                        if resp.submitted() && !busy {
                            *action = Some(PluginsUiAction::StoreSubmitGithubInstall);
                        }
                    });

                ui.checkbox(
                    &mut app.plugins.store.github_auto_enable,
                    "安装并通过校验后，自动在当前受信任工作区启用",
                );

                if busy {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Refresh).size(13).text_color(t.accent);
                        ui.text(format_args!("{}", app.plugins.store.busy_stage))
                            .text_size(12.0)
                            .muted();
                    });
                }

                if let Some(ref err) = app.plugins.store.github_error {
                    ui.column()
                        .w_fill()
                        .p(8)
                        .rounded(6)
                        .bg(t.danger.alpha(0.08))
                        .border(1.0, t.danger.alpha(0.3))
                        .children(|ui| {
                            ui.text(format_args!("{err}"))
                                .text_size(11.5)
                                .text_color(t.danger)
                                .selectable();
                        });
                }

                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.spacer();
                    if ui.button("取消").ghost().clicked() {
                        *action = Some(PluginsUiAction::StoreCloseGithubDialog);
                    }
                    if ui
                        .button("校验并安装")
                        .icon(IconName::Download)
                        .primary()
                        .disabled(busy || app.plugins.store.github_url_input.trim().is_empty())
                        .aria_label("确认从 GitHub 校验并安装插件")
                        .clicked()
                    {
                        *action = Some(PluginsUiAction::StoreSubmitGithubInstall);
                    }
                });
            });
        });

    if !ui.is_dialog_open(MODAL_ID) {
        app.plugins.store.github_dialog_open = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_commit_slice_and_ascii_filter_handle_utf8_safely() {
        assert_eq!(
            short_commit_slice("1111111111111111111111111111111111111111"),
            "1111111"
        );
        assert_eq!(short_commit_slice("abc"), "abc");
        assert_eq!(short_commit_slice("中文提交哈希"), "中文");
        assert!(contains_ignore_ascii_case("JWT Auditor", "jwt"));
        assert!(contains_ignore_ascii_case("流量审计插件", "审计"));
    }
}
