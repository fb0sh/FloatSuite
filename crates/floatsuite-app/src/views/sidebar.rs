//! Left collapsible Winc-style sidebar: top bar, project selector, file tree / modules,
//! and collapsible bottom Proxy summary card.

use std::path::PathBuf;

use cpui::{FileDialog, IconName, Rect, Ui};
use floatsuite_core::workspace::FileTreeNode;

use crate::state::{CaExportFormat, FloatSuiteApp, SidebarMode, file_label};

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

/// Renders the left collapsible sidebar pane.
pub fn show_sidebar(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let mut action: Option<SidebarAction> = None;

    ui.column().fill().bg(t.surface).children(|ui| {
        // Top bar: collapse + Files/Modules switcher
        ui.row()
            .w_fill()
            .h(36)
            .px(8)
            .gap(4)
            .items_center()
            .children(|ui| {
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

        ui.separator();

        // Project header row: [FS] Project ▾ + ···
        let ws_name = app
            .workspace
            .as_ref()
            .map(|ws| ws.name.as_str())
            .unwrap_or("Project");
        ui.row()
            .w_fill()
            .h(38)
            .px(8)
            .gap(6)
            .items_center()
            .children(|ui| {
                ui.row()
                    .size(22, 22)
                    .center()
                    .rounded_sm()
                    .bg(t.accent)
                    .children(|ui| {
                        ui.text("FS").text_sm().text_color(t.accent_foreground);
                    });

                let proj_btn = ui
                    .button(format_args!("{ws_name}"))
                    .icon_end(IconName::ChevronDown)
                    .ghost()
                    .small()
                    .aria_label("切换项目文件夹")
                    .response();
                ui.dropdown_menu(&proj_btn).children(|ui| {
                    for path in &app.recent_workspaces {
                        let label = file_label(path);
                        ui.key(path, |ui| {
                            if ui
                                .menu_item(format_args!("{label}"))
                                .icon(IconName::Folder)
                                .clicked()
                            {
                                action = Some(SidebarAction::OpenWorkspace(path.clone()));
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

                ui.spacer();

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
                    if app.file_tree.is_empty() {
                        ui.column().w_fill().p(12).children(|ui| {
                            ui.text("目录为空").text_sm().muted();
                        });
                    } else {
                        let nodes = &app.file_tree;
                        ui.tree(&mut app.tree_selected)
                            .expanded(&mut app.tree_expanded)
                            .children(|tree| {
                                render_tree_nodes(tree, nodes, &mut action);
                            });
                    }
                }
                SidebarMode::Modules => {
                    let queue_len = app.proxy.queue.len();
                    let history_count = app.history.total_count;
                    let mut http_files = Vec::new();
                    collect_http_files(&app.file_tree, &mut http_files);

                    ui.column().w_fill().gap(4).children(|ui| {
                        let proxy_label = if queue_len > 0 {
                            format!("Proxy •{queue_len}")
                        } else {
                            "Proxy".to_owned()
                        };
                        if ui
                            .button(format_args!("{proxy_label}"))
                            .icon(IconName::Zap)
                            .ghost()
                            .w_fill()
                            .aria_label("Proxy 模块")
                            .clicked()
                        {
                            action = Some(SidebarAction::OpenProxy);
                        }

                        if ui
                            .button(format_args!("History ({history_count})"))
                            .icon(IconName::History)
                            .ghost()
                            .w_fill()
                            .aria_label("History 模块")
                            .clicked()
                        {
                            action = Some(SidebarAction::OpenHistory);
                        }

                        ui.separator();
                        ui.text("Repeater 请求").text_sm().muted();
                        for path in &http_files {
                            let label = file_label(path);
                            ui.key(path, |ui| {
                                if ui
                                    .button(format_args!("{label}"))
                                    .icon(IconName::Send)
                                    .ghost()
                                    .w_fill()
                                    .aria_label(format_args!("打开 Repeater {label}"))
                                    .clicked()
                                {
                                    action = Some(SidebarAction::OpenPath(path.clone()));
                                }
                            });
                        }

                        ui.separator();
                        if ui
                            .button("导出 CA 证书 (PEM)")
                            .icon(IconName::Shield)
                            .ghost()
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

        // Bottom collapsible Proxy summary card
        ui.column().w_fill().px(8).py(6).gap(6).children(|ui| {
            let addr = app
                .proxy
                .bound_addr
                .as_deref()
                .unwrap_or(app.proxy.listen_addr_input.as_str())
                .to_owned();
            let running = app.proxy.running;
            let mut intercept_on = app.proxy.intercept_enabled;
            let dot_color = if running {
                t.success
            } else {
                t.muted_foreground
            };

            ui.collapsible("Proxy")
                .open(&mut app.proxy.summary_expanded)
                .children(|ui| {
                    ui.column().w_fill().gap(6).pt(4).children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.canvas(8, 8).pointer_events_none().paint(|p| {
                                p.rounded(Rect::new(0.0, 0.0, 8.0, 8.0), 4.0, dot_color);
                            });
                            ui.text(format_args!("{addr}")).text_sm().mono().truncate();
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
    action: &mut Option<SidebarAction>,
) {
    for node in nodes {
        if node.is_dir {
            tree.item(node.path.clone(), format_args!("{}", node.name))
                .icon(IconName::Folder)
                .children(|child_tree| {
                    render_tree_nodes(child_tree, &node.children, action);
                });
        } else {
            let icon = if node.is_http_file {
                IconName::Send
            } else {
                IconName::FileText
            };
            let resp = tree
                .item(node.path.clone(), format_args!("{}", node.name))
                .icon(icon)
                .show();
            if resp.clicked() || resp.changed() || resp.submitted() {
                *action = Some(SidebarAction::OpenPath(node.path.clone()));
            }
        }
    }
}

fn collect_http_files(nodes: &[FileTreeNode], out: &mut Vec<PathBuf>) {
    for node in nodes {
        if node.is_dir {
            collect_http_files(&node.children, out);
        } else if node.is_http_file {
            out.push(node.path.clone());
        }
    }
}
