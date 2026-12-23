//! Left collapsible Winc-style floating sidebar card: integrated titlebar row + pill switcher,
//! compact project selector, crisp file tree / modules list, and quiet bottom Proxy footer.

use std::path::PathBuf;

use cpui::{ButtonVariant, FileDialog, IconName, Rect, Ui};
use floatsuite_core::workspace::FileTreeNode;

use crate::state::{CaExportFormat, FloatSuiteApp, SidebarMode, TabKind};
use crate::views::{card_border, path_name_cow};

enum SidebarAction {
    Collapse,
    SetMode(SidebarMode),
    OpenWorkspace(PathBuf),
    OpenFolderDialog,
    NewRepeater,
    RefreshTree,
    ExportCa(CaExportFormat),
    OpenPath(PathBuf),
    OpenProxy,
    OpenHistory,
    ToggleProxy,
    ToggleIntercept,
}

/// Renders the left collapsible floating Winc sidebar card.
pub fn show_sidebar(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let border = card_border(t.is_dark());
    let insets = ui.title_bar_insets();
    let left_inset = (insets.left - 6.0).max(0.0);
    let mut action: Option<SidebarAction> = None;
    let active_tab_kind = app
        .active_tab_id
        .and_then(|id| app.tabs.iter().find(|tab| tab.id == id))
        .map(|tab| tab.kind);
    let active_repeater_path = match active_tab_kind {
        Some(TabKind::Repeater(rep_id)) => {
            app.repeaters.get(&rep_id).and_then(|r| r.path.as_deref())
        }
        _ => None,
    };

    ui.column()
        .fill()
        .bg(t.background)
        .border(1.0, border)
        .rounded(10)
        .overflow_hidden()
        .children(|ui| {
            // Top bar: macOS traffic lights inset + collapse icon + Winc pill mode switcher
            ui.row()
                .w_fill()
                .h(38)
                .px(10)
                .gap(4)
                .items_center()
                .drag_window()
                .children(|ui| {
                    if left_inset > 0.0 {
                        ui.row().w(left_inset).h(1).children(|_| {});
                    }
                    let collapse = ui
                        .button("折叠侧栏")
                        .icon(IconName::Sidebar)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label("折叠侧栏")
                        .tooltip("折叠侧栏 (Mod+B)");
                    if collapse.clicked() {
                        action = Some(SidebarAction::Collapse);
                    }

                    ui.spacer();

                    // Winc-style pill segmented bar (`[Files | Modules]`)
                    ui.row()
                        .p(2)
                        .gap(2)
                        .items_center()
                        .rounded(7)
                        .bg(t.muted)
                        .children(|ui| {
                            let files_active = app.sidebar_mode == SidebarMode::Files;
                            ui.row()
                                .rounded(5)
                                .when(files_active, |r| {
                                    r.bg(t.background).border(1.0, border)
                                })
                                .children(|ui| {
                                    let files_btn = ui
                                        .button("文件树模式")
                                        .icon(IconName::Files)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label("文件树模式")
                                        .tooltip("文件树模式");
                                    if files_btn.clicked() {
                                        action = Some(SidebarAction::SetMode(SidebarMode::Files));
                                    }
                                });

                            let modules_active = app.sidebar_mode == SidebarMode::Modules;
                            ui.row()
                                .rounded(5)
                                .when(modules_active, |r| {
                                    r.bg(t.background).border(1.0, border)
                                })
                                .children(|ui| {
                                    let modules_btn = ui
                                        .button("功能模块模式")
                                        .icon(IconName::Modules)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label("功能模块模式")
                                        .tooltip("功能模块模式");
                                    if modules_btn.clicked() {
                                        action = Some(SidebarAction::SetMode(SidebarMode::Modules));
                                    }
                                });
                        });
                });

            // Project header row (no divider above — seamless Winc flow): [FS] Project ▾  +  ···
            let ws_name = app
                .workspace
                .as_ref()
                .map(|ws| ws.name.as_str())
                .unwrap_or("Project");
            ui.row()
                .w_fill()
                .h(30)
                .px(10)
                .gap(5)
                .items_center()
                .children(|ui| {
                    ui.row()
                        .size(18, 18)
                        .center()
                        .rounded(5)
                        .bg(t.accent)
                        .children(|ui| {
                            ui.text("FS")
                                .text_size(10)
                                .text_color(t.accent_foreground);
                        });

                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .overflow_hidden()
                        .items_center()
                        .children(|ui| {
                            let proj_btn = ui
                                .button(format_args!("{ws_name}"))
                                .icon_end(IconName::ChevronDown)
                                .ghost()
                                .small()
                                .aria_label("切换项目文件夹")
                                .tooltip(format_args!("{ws_name}"))
                                .response();
                            ui.dropdown_menu(&proj_btn).children(|ui| {
                                for path in &app.recent_workspaces {
                                    let label = path_name_cow(path);
                                    ui.key(path, |ui| {
                                        if ui
                                            .menu_item(format_args!("{label}"))
                                            .icon(IconName::Folder)
                                            .clicked()
                                        {
                                            action =
                                                Some(SidebarAction::OpenWorkspace(path.clone()));
                                        }
                                    });
                                }
                                if !app.recent_workspaces.is_empty() {
                                    ui.menu_separator();
                                }
                                if ui
                                    .menu_item("打开文件夹...")
                                    .icon(IconName::FolderOpen)
                                    .clicked()
                                {
                                    action = Some(SidebarAction::OpenFolderDialog);
                                }
                            });
                        });

                    let new_btn = ui
                        .button("新建 Repeater 请求")
                        .icon(IconName::Plus)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label("新建 Repeater 请求")
                        .tooltip("新建 Repeater 请求 (Mod+N)");
                    if new_btn.clicked() {
                        action = Some(SidebarAction::NewRepeater);
                    }

                    let more_btn = ui
                        .button("工作区操作")
                        .icon(IconName::More)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label("工作区操作")
                        .tooltip("更多工作区操作")
                        .response();
                    ui.dropdown_menu(&more_btn).children(|ui| {
                        if ui
                            .menu_item("刷新文件树")
                            .icon(IconName::Refresh)
                            .clicked()
                        {
                            action = Some(SidebarAction::RefreshTree);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("导出 CA 证书 (PEM)")
                            .icon(IconName::Shield)
                            .clicked()
                        {
                            action = Some(SidebarAction::ExportCa(CaExportFormat::Pem));
                        }
                        if ui
                            .menu_item("导出 CA 证书 (DER)")
                            .icon(IconName::ShieldCheck)
                            .clicked()
                        {
                            action = Some(SidebarAction::ExportCa(CaExportFormat::Der));
                        }
                    });
                });

            // Main scrollable tree or module list
            ui.scroll().w_fill().h_fill().px(6).py(4).children(|ui| {
                match app.sidebar_mode {
                    SidebarMode::Files => {
                        let history_db_path = app
                            .workspace
                            .as_ref()
                            .map(|ws| ws.history_db_path());
                        ui.column().w_fill().gap(4).children(|ui| {
                            if !app.floatsuite_tree.is_empty() {
                                let fs_nodes = &app.floatsuite_tree;
                                ui.key("floatsuite_meta_tree", |ui| {
                                    ui.tree(&mut app.tree_selected)
                                        .expanded(&mut app.tree_expanded)
                                        .children(|tree| {
                                            render_tree_nodes(
                                                tree,
                                                fs_nodes,
                                                history_db_path.as_deref(),
                                                &mut action,
                                            );
                                        });
                                });
                                ui.separator();
                            }

                            if app.file_tree.is_empty() {
                                ui.column().w_fill().px(8).py(6).children(|ui| {
                                    ui.text("项目目录为空").text_sm().muted();
                                });
                            } else {
                                let nodes = &app.file_tree;
                                ui.key("project_files_tree", |ui| {
                                    ui.tree(&mut app.tree_selected)
                                        .expanded(&mut app.tree_expanded)
                                        .children(|tree| {
                                            render_tree_nodes(
                                                tree,
                                                nodes,
                                                history_db_path.as_deref(),
                                                &mut action,
                                            );
                                        });
                                });
                            }
                        });
                    }
                    SidebarMode::Modules => {
                        let queue_len = app.proxy.queue.len();
                        let history_count = app.history.total_count;
                        let proxy_variant = if active_tab_kind == Some(TabKind::Proxy) {
                            ButtonVariant::Secondary
                        } else {
                            ButtonVariant::Ghost
                        };
                        let history_variant = if active_tab_kind == Some(TabKind::History) {
                            ButtonVariant::Secondary
                        } else {
                            ButtonVariant::Ghost
                        };

                        ui.column().w_fill().gap(2).children(|ui| {
                            let proxy_clicked = if queue_len > 0 {
                                ui.button(format_args!("Proxy •{queue_len}"))
                                    .icon(IconName::Zap)
                                    .variant(proxy_variant)
                                    .small()
                                    .w_fill()
                                    .aria_label("Proxy 模块")
                                    .clicked()
                            } else {
                                ui.button("Proxy")
                                    .icon(IconName::Zap)
                                    .variant(proxy_variant)
                                    .small()
                                    .w_fill()
                                    .aria_label("Proxy 模块")
                                    .clicked()
                            };
                            if proxy_clicked {
                                action = Some(SidebarAction::OpenProxy);
                            }

                            if ui
                                .button(format_args!("History ({history_count})"))
                                .icon(IconName::History)
                                .variant(history_variant)
                                .small()
                                .w_fill()
                                .aria_label("History 模块")
                                .clicked()
                            {
                                action = Some(SidebarAction::OpenHistory);
                            }

                            ui.separator();
                            ui.row().w_fill().px(6).py(2).items_center().children(|ui| {
                                ui.text("Repeater 请求").text_size(11.5).muted();
                                ui.spacer();
                                ui.text(format_args!("{}", app.http_files_cache.len()))
                                    .text_size(11.5)
                                    .muted()
                                    .tabular_nums(true);
                            });
                            if app.http_files_cache.is_empty() {
                                ui.column().w_fill().px(6).py(4).gap(6).children(|ui| {
                                    ui.text("暂无 .http 请求文件").text_size(11.5).muted();
                                    if ui
                                        .button("新建 Repeater")
                                        .icon(IconName::Plus)
                                        .small()
                                        .outline()
                                        .w_fill()
                                        .clicked()
                                    {
                                        action = Some(SidebarAction::NewRepeater);
                                    }
                                });
                            } else {
                                for path in &app.http_files_cache {
                                    let label = path_name_cow(path);
                                    let item_variant =
                                        if active_repeater_path == Some(path.as_path()) {
                                            ButtonVariant::Secondary
                                        } else {
                                            ButtonVariant::Ghost
                                        };
                                    ui.key(path, |ui| {
                                        if ui
                                            .button(format_args!("{label}"))
                                            .icon(IconName::Send)
                                            .variant(item_variant)
                                            .small()
                                            .w_fill()
                                            .aria_label(format_args!("打开 Repeater {label}"))
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::OpenPath(path.clone()));
                                        }
                                    });
                                }
                            }

                            ui.separator();
                            if ui
                                .button("导出 CA 证书 (PEM)")
                                .icon(IconName::Shield)
                                .ghost()
                                .small()
                                .w_fill()
                                .clicked()
                            {
                                action = Some(SidebarAction::ExportCa(CaExportFormat::Pem));
                            }
                        });
                    }
                }
            });

            ui.separator();

            // Quiet Winc-style bottom collapsible section (matching `> 大纲`)
            ui.column().w_fill().px(10).py(6).gap(4).children(|ui| {
                let running = app.proxy.running;
                let mut intercept_on = app.proxy.intercept_enabled;
                let dot_color = if running {
                    t.success
                } else {
                    t.muted_foreground.alpha(0.6)
                };
                let addr_str = app
                    .proxy
                    .bound_addr
                    .as_deref()
                    .unwrap_or(app.proxy.listen_addr_input.as_str());

                ui.collapsible("Proxy")
                    .open(&mut app.proxy.summary_expanded)
                    .children(|ui| {
                        ui.column().w_fill().gap(6).pt(4).children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.canvas(6, 6).pointer_events_none().paint(|p| {
                                    p.rounded(Rect::new(0.0, 0.0, 6.0, 6.0), 3.0, dot_color);
                                });
                                ui.text(format_args!("{addr_str}"))
                                    .text_size(11.5)
                                    .mono()
                                    .muted()
                                    .truncate();
                            });
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                let label = if running { "停止" } else { "启动" };
                                if ui
                                    .button(label)
                                    .small()
                                    .outline()
                                    .aria_label("侧栏代理启停")
                                    .clicked()
                                {
                                    action = Some(SidebarAction::ToggleProxy);
                                }
                                ui.spacer();
                                if ui
                                    .switch(&mut intercept_on, "Intercept")
                                    .aria_label("侧栏拦截开关")
                                    .changed()
                                {
                                    action = Some(SidebarAction::ToggleIntercept);
                                }
                            });
                        });
                    });
            });
        });

    if let Some(act) = action {
        match act {
            SidebarAction::Collapse => app.sidebar_visible = false,
            SidebarAction::SetMode(mode) => app.sidebar_mode = mode,
            SidebarAction::OpenWorkspace(path) => {
                if let Err(err) = app.open_workspace(path) {
                    app.status_message = Some(err);
                }
            }
            SidebarAction::OpenFolderDialog => {
                ui.show_file_dialog(
                    "open_folder",
                    FileDialog::open_folder().title("打开项目文件夹"),
                );
            }
            SidebarAction::NewRepeater => app.new_repeater_tab(),
            SidebarAction::RefreshTree => app.refresh_file_tree(),
            SidebarAction::ExportCa(fmt) => {
                app.pending_ca_export_format = Some(fmt);
                let (title, file_name, filter_name, ext) = match fmt {
                    CaExportFormat::Pem => (
                        "导出 Root CA 证书 (PEM)",
                        "floatsuite-ca.crt",
                        "PEM Certificate",
                        &["crt", "pem"][..],
                    ),
                    CaExportFormat::Der => (
                        "导出 Root CA 证书 (DER)",
                        "floatsuite-ca.der",
                        "DER Certificate",
                        &["der", "cer"][..],
                    ),
                };
                ui.show_file_dialog(
                    "export_ca",
                    FileDialog::save_file()
                        .title(title)
                        .file_name(file_name)
                        .filter(filter_name, ext),
                );
            }
            SidebarAction::OpenPath(path) => app.open_path(path),
            SidebarAction::OpenProxy => app.open_proxy_tab(),
            SidebarAction::OpenHistory => app.open_history_tab(),
            SidebarAction::ToggleProxy => app.toggle_proxy(),
            SidebarAction::ToggleIntercept => app.toggle_intercept(),
        }
    }
}

fn render_tree_nodes(
    tree: &mut cpui::TreeUi<'_, '_, PathBuf>,
    nodes: &[FileTreeNode],
    history_db_path: Option<&std::path::Path>,
    action: &mut Option<SidebarAction>,
) {
    for node in nodes {
        if node.is_dir {
            tree.item(node.path.clone(), format_args!("{}", node.name))
                .icon(IconName::Folder)
                .children(|child_tree| {
                    render_tree_nodes(child_tree, &node.children, history_db_path, action);
                });
        } else {
            let icon = if history_db_path == Some(node.path.as_path()) {
                IconName::History
            } else if node.is_http_file {
                IconName::Send
            } else {
                IconName::FileText
            };
            let resp = tree
                .item(node.path.clone(), format_args!("{}", node.name))
                .icon(icon)
                .show();
            // Open only on explicit click or Enter/double-click (`submitted`), so
            // arrow-key navigation browses selection without opening every file.
            if resp.clicked() || resp.submitted() {
                *action = Some(SidebarAction::OpenPath(node.path.clone()));
            }
        }
    }
}
