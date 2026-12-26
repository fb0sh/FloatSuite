//! Left collapsible Winc-style floating sidebar card: integrated titlebar row + pill switcher,
//! compact project selector, Winc file-type icons, full context menu, drag-and-drop move,
//! copy/cut/paste/rename/delete dialogs.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use cpui::{Color, FileDialog, Font, IconName, Key, Place, Rect, Sizing, Ui};
use floatsuite_core::workspace::FileTreeNode;
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction, bundle_dir_for_entry};

use crate::actions::{Cmd, cmd_shortcut_label};
use crate::file_dialog::DialogPurpose;
use crate::state::{
    CaExportFormat, FloatSuiteApp, NoticeTone, RenderableDirKind, SidebarBadge, SidebarModal,
    SidebarMode, TabKind, resolve_renderable_dir,
};
use crate::views::plugin_menu::{PluginMenuInvocation, show_plugin_menu_items};
use crate::views::{
    CARD_RADIUS, TopBarChrome, card_border, card_shadow, path_name_cow, sidebar_bg,
    with_chrome_icons, with_top_chrome_icons,
};

/// Drag-and-drop payload representing one or more workspace files/directories dragged from the sidebar.
#[derive(Debug, Clone)]
pub struct DraggedTreePaths(pub Vec<PathBuf>);

/// Drag-and-drop payload representing a top-level pinned item being manually reordered inside
/// the pinned section (distinct from [`DraggedTreePaths`] so built-in files like `history.flow`
/// can be reordered freely without triggering filesystem moves).
#[derive(Debug, Clone)]
pub struct DraggedPinnedItem(pub PathBuf);

enum SidebarAction {
    Collapse,
    SetMode(SidebarMode),
    OpenWorkspace(PathBuf),
    OpenFolderDialog,
    NewRepeater,
    ToggleDir(PathBuf),
    PromptNewFile { parent_dir: PathBuf, is_http: bool },
    PromptNewFolder { parent_dir: PathBuf },
    PromptRename { target: PathBuf },
    PromptDelete { targets: Vec<PathBuf> },
    ConfirmDelete,
    CopyEntries { paths: Vec<PathBuf>, cut: bool },
    PasteInto { dest_dir: PathBuf },
    DuplicateEntry { path: PathBuf },
    MoveEntries { srcs: Vec<PathBuf>, dest_dir: PathBuf },
    CopyPathText { text: String, relative: bool },
    RefreshTree,
    ExportCa(CaExportFormat),
    OpenPath(PathBuf),
    TogglePin(PathBuf),
    ReorderPin {
        src: PathBuf,
        target: PathBuf,
        after: bool,
    },
    MovePinBy {
        path: PathBuf,
        delta: isize,
    },
    TogglePinnedDir(PathBuf),
    RestoreDirExpanded(PathBuf, bool),
    RestorePinnedDirExpanded(PathBuf, bool),
    OpenProxy,
    OpenHistory,
    OpenPlugins,
    EnableGlobalPlugin(PathBuf),
    DisableGlobalPlugin(String),
    RunFilePluginAction {
        path: PathBuf,
        inv: PluginMenuInvocation,
    },
    RunFolderPluginAction {
        path: PathBuf,
        inv: PluginMenuInvocation,
    },
}

/// Renders the left collapsible floating Winc sidebar card.
pub fn show_sidebar(app: &mut FloatSuiteApp, chrome: TopBarChrome, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let border = card_border(is_dark);
    let shadow = card_shadow(is_dark);
    let sb_bg = sidebar_bg(is_dark);
    let mut action: Option<SidebarAction> = None;

    let active_tab_kind = app
        .active_tab_id
        .and_then(|id| app.tabs.iter().find(|tab| tab.id == id))
        .map(|tab| tab.kind);
    let active_repeater_path: Option<PathBuf> = match active_tab_kind {
        Some(TabKind::Repeater(rep_id)) => app.repeaters.get(&rep_id).and_then(|r| r.path.clone()),
        _ => None,
    };

    let ws_root = app.workspace.as_ref().map(|ws| ws.root.clone());
    let ws_plugins_dir = app.workspace.as_ref().map(|ws| ws.plugins_dir());
    let ws_repeater_dir = app.workspace.as_ref().map(|ws| ws.repeater_dir());
    let ws_history_db = app.workspace.as_ref().map(|ws| ws.history_db_path());
    let global_root = app.global_dir.root.clone();
    let global_config_dir = app.global_dir.config_dir();
    let global_plugins_dir = app.global_dir.plugins_dir();
    let mut protected_paths: Vec<PathBuf> = app.global_dir.protected_paths();
    if let Some(ws) = app.workspace.as_ref() {
        protected_paths.extend([
            ws.root.clone(),
            ws.floatsuite_dir(),
            ws.plugins_dir(),
            ws.repeater_dir(),
            ws.history_db_path(),
            ws.data_db_path(),
            ws.stream_proxy_path(),
        ]);
    }
    let inline_in_global = app.sidebar_modal.as_ref().is_some_and(|m| match m {
        SidebarModal::NewFile { parent_dir, .. } | SidebarModal::NewFolder { parent_dir } => {
            parent_dir.starts_with(&global_root)
        }
        SidebarModal::Rename { target } => target.starts_with(&global_root),
    });
    let mut inline_submit = false;
    let mut inline_cancel = false;
    let has_clipboard = app.file_clipboard.is_some();
    let selected_snapshot = app.tree_selection.clone();
    let pinned_order: Vec<PathBuf> = app.tree_pinned.iter().map(|i| i.path.clone()).collect();
    let pinned_snapshot: BTreeSet<PathBuf> = pinned_order.iter().cloned().collect();
    let linked_global_bundles: BTreeSet<PathBuf> = app
        .plugins
        .global_catalog
        .iter()
        .filter(|g| g.linked_in_workspace)
        .map(|g| g.bundle_dir.clone())
        .collect();
    let file_plugin_actions = app.plugin_actions_for_target(ActionTarget::File);
    let folder_plugin_actions = app.plugin_actions_for_target(ActionTarget::Folder);

    // Floating drag preview pill following cursor while reordering a pinned item.
    if let Some(DraggedPinnedItem(pinned_path)) = ui.drag_payload::<DraggedPinnedItem>().cloned() {
        let label = path_name_cow(&pinned_path).into_owned();
        let icon = if pinned_path.is_dir() {
            if pinned_path == global_root {
                IconName::Globe
            } else if let Some(kind) = resolve_renderable_dir(
                &pinned_path,
                ws_plugins_dir.as_deref(),
                Some(global_config_dir.as_path()),
                Some(global_plugins_dir.as_path()),
            ) {
                renderable_dir_icon(kind)
            } else {
                IconName::Folder
            }
        } else {
            icon_for_file(&pinned_path, ws_history_db.as_deref())
        };
        ui.drag_preview(|ui| {
            ui.row()
                .px(8)
                .py(4)
                .gap(5)
                .items_center()
                .rounded(6)
                .bg(t.background)
                .border(1.0, t.accent)
                .shadow_sm()
                .children(|ui| {
                    ui.icon(icon).size(13).text_color(t.accent);
                    ui.text(format_args!("{label}")).text_sm();
                });
        });
    }

    // Floating drag preview pill following cursor while dragging one or more sidebar entries.
    if let Some(DraggedTreePaths(dragged)) = ui.drag_payload::<DraggedTreePaths>().cloned()
        && let Some(first) = dragged.first()
    {
        let label = if dragged.len() == 1 {
            path_name_cow(first).into_owned()
        } else {
            format!("{} 个项目", dragged.len())
        };
        let icon = if dragged.len() > 1 {
            IconName::Files
        } else if first.is_dir() {
            if first == &global_root {
                IconName::Globe
            } else if let Some(kind) = resolve_renderable_dir(
                first,
                ws_plugins_dir.as_deref(),
                Some(global_config_dir.as_path()),
                Some(global_plugins_dir.as_path()),
            ) {
                renderable_dir_icon(kind)
            } else {
                IconName::Folder
            }
        } else {
            icon_for_file(first, ws_history_db.as_deref())
        };
        ui.drag_preview(|ui| {
            ui.row()
                .px(8)
                .py(4)
                .gap(5)
                .items_center()
                .rounded(6)
                .bg(t.background)
                .border(1.0, t.accent)
                .shadow_sm()
                .children(|ui| {
                    ui.icon(icon).size(13).text_color(t.accent);
                    ui.text(format_args!("{label}")).text_sm();
                });
        });
    }

    ui.column()
        .fill()
        .bg(sb_bg)
        .rounded(CARD_RADIUS)
        .shadow(3.0, 0.5, shadow)
        .when(is_dark, |c| c.border(1.0, border))
        .overflow_hidden()
        .children(|ui| {
            // Top bar: macOS traffic lights aligned + collapse icon + Winc pill mode switcher
            ui.row()
                .w_fill()
                .h(chrome.height)
                .pl(chrome.left_pad)
                .pr(8)
                .gap(4)
                .items_center()
                .drag_window()
                .children(|ui| {
                    let toggle_key = cmd_shortcut_label(ui, Cmd::ToggleSidebar);
                    with_top_chrome_icons(ui, |ui| {
                        let collapse = ui
                            .button("折叠侧栏")
                            .icon(IconName::Sidebar)
                            .icon_only()
                            .ghost()
                            .aria_label("折叠侧栏")
                            .tooltip(format_args!("折叠侧栏 ({toggle_key})"));
                        if collapse.clicked() {
                            action = Some(SidebarAction::Collapse);
                        }
                    });

                    ui.spacer();

                    // Winc-style pill segmented bar (`[Files | Modules]`)
                    with_top_chrome_icons(ui, |ui| {
                        ui.row()
                            .p(2)
                            .gap(2)
                            .items_center()
                            .rounded(8)
                            .bg(t.muted)
                            .children(|ui| {
                                let files_active = app.sidebar_mode == SidebarMode::Files;
                                ui.row()
                                    .rounded(6)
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
                                            action =
                                                Some(SidebarAction::SetMode(SidebarMode::Files));
                                        }
                                    });

                                let modules_active = app.sidebar_mode == SidebarMode::Modules;
                                ui.row()
                                    .rounded(6)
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
                                            action =
                                                Some(SidebarAction::SetMode(SidebarMode::Modules));
                                        }
                                    });

                            });
                    });
                });

            // Project header row (Winc-aligned):
            // - Open workspace: [FS] + `<name> ∨` + quick tools
            // - No folder open: `未打开目录 ∨` dropdown (matching Winc empty sidebar)
            let has_workspace = app.workspace.is_some();
            let ws_name = app
                .workspace
                .as_ref()
                .map(|ws| ws.name.as_str())
                .unwrap_or("未打开目录");
            let (_, header_resp) = ui
                .row()
                .w_fill()
                .h(30)
                .pl(if has_workspace { 14 } else { 8 })
                .pr(8)
                .gap(6)
                .items_center()
                .children_with_response(|ui| {
                    if has_workspace {
                        ui.row()
                            .size(20, 20)
                            .center()
                            .rounded(5)
                            .bg(t.accent)
                            .children(|ui| {
                                ui.text("FS")
                                    .text_size(10.5)
                                    .text_color(t.accent_foreground);
                            });
                    }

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
                                    .menu_item("打开目录...")
                                    .icon(IconName::FolderOpen)
                                    .clicked()
                                {
                                    action = Some(SidebarAction::OpenFolderDialog);
                                }
                            });
                        });

                    if has_workspace {
                        with_chrome_icons(ui, |ui| {
                            ui.row().gap(2).items_center().children(|ui| {
                                if let Some(root) = ws_root.as_ref() {
                                    let new_btn = ui
                                        .button("新建文件")
                                        .icon(IconName::FilePlus)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label("新建文件")
                                        .tooltip("在工作区根目录新建文件");
                                    if new_btn.clicked() {
                                        action = Some(SidebarAction::PromptNewFile {
                                            parent_dir: root.clone(),
                                            is_http: false,
                                        });
                                    }

                                    let new_dir_btn = ui
                                        .button("新建文件夹")
                                        .icon(IconName::FolderPlus)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label("新建文件夹")
                                        .tooltip("在工作区根目录新建文件夹");
                                    if new_dir_btn.clicked() {
                                        action = Some(SidebarAction::PromptNewFolder {
                                            parent_dir: root.clone(),
                                        });
                                    }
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
                                    if let Some(root) = ws_root.as_ref() {
                                        if ui
                                            .menu_item("在根目录新建文件")
                                            .icon(IconName::FilePlus)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::PromptNewFile {
                                                parent_dir: root.clone(),
                                                is_http: false,
                                            });
                                        }
                                        if ui
                                            .menu_item("在根目录新建文件夹")
                                            .icon(IconName::FolderPlus)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::PromptNewFolder {
                                                parent_dir: root.clone(),
                                            });
                                        }
                                        if has_clipboard
                                            && ui
                                                .menu_item("粘贴到根目录")
                                                .icon(IconName::Clipboard)
                                                .clicked()
                                        {
                                            action = Some(SidebarAction::PasteInto {
                                                dest_dir: root.clone(),
                                            });
                                        }
                                        ui.menu_separator();
                                    }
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
                        });
                    }
                });

            // Dropping dragged files onto the project header moves them to workspace root.
            if let Some(root) = ws_root.as_ref() {
                let mut root_drop = ui.drop_target::<DraggedTreePaths>(&header_resp);
                if let Some(DraggedTreePaths(srcs)) = root_drop.drop() {
                    action = Some(SidebarAction::MoveEntries {
                        srcs,
                        dest_dir: root.clone(),
                    });
                }
            }

            // Main scrollable tree or module list
            let open_folder_key = cmd_shortcut_label(ui, Cmd::OpenFolder);
            let sidebar_badges = collect_sidebar_badges(app);
            let pinned_clip = ui.local("sb_pinned_clip", || Option::<Rect>::None);
            let main_clip = ui.local("sb_main_clip", || Option::<Rect>::None);
            let global_clip = ui.local("sb_global_clip", || Option::<Rect>::None);
            let expanded_snapshot = app.tree_expanded.clone();
            let ctx = TreeRenderCtx {
                ws_root: ws_root.as_deref(),
                plugins_dir: ws_plugins_dir.as_deref(),
                repeater_dir: ws_repeater_dir.as_deref(),
                global_root: global_root.as_path(),
                global_config_dir: global_config_dir.as_path(),
                global_plugins_dir: global_plugins_dir.as_path(),
                history_db: ws_history_db.as_deref(),
                protected_paths: &protected_paths,
                has_clipboard,
                selected_paths: &selected_snapshot,
                expanded_paths: &expanded_snapshot,
                pinned_paths: &pinned_snapshot,
                pinned_order: &pinned_order,
                linked_global_bundles: &linked_global_bundles,
                file_plugin_actions: &file_plugin_actions,
                folder_plugin_actions: &folder_plugin_actions,
                badges: &sidebar_badges,
                clip_rect: main_clip,
                in_pinned_section: false,
            };

            match app.sidebar_mode {
                SidebarMode::Files => {
                    // Pinned workspace entries rendered with the exact same `ui.tree` widget as
                    // `.floatsuite` below: identical chevron gutter, icon alignment line, guide
                    // lines, and recursive folder expansion.
                    if ws_root.is_some() && !app.tree_pinned.is_empty() {
                        let pinned_nodes: Vec<FileTreeNode> = app
                            .tree_pinned
                            .iter()
                            .map(|item| {
                                find_node_in_tree(&app.floatsuite_tree, &item.path)
                                    .or_else(|| find_node_in_tree(&app.global_tree, &item.path))
                                    .or_else(|| find_node_in_tree(&app.file_tree, &item.path))
                                    .cloned()
                                    .unwrap_or_else(|| FileTreeNode {
                                        name: path_name_cow(&item.path).into_owned(),
                                        path: item.path.clone(),
                                        is_dir: item.is_dir,
                                        is_http_file: !item.is_dir
                                            && item
                                                .path
                                                .extension()
                                                .and_then(|e| e.to_str())
                                                .is_some_and(|e| e.eq_ignore_ascii_case("http")),
                                        is_symlink: false,
                                        children: Vec::new(),
                                    })
                            })
                            .collect();
                        let pinned_expanded_snapshot = app.pinned_tree_expanded.clone();
                        let pinned_ctx = TreeRenderCtx {
                            expanded_paths: &pinned_expanded_snapshot,
                            clip_rect: if pinned_expanded_snapshot.is_empty() && pinned_nodes.len() <= 6 {
                                None
                            } else {
                                pinned_clip
                            },
                            in_pinned_section: true,
                            ..ctx
                        };
                        let needs_scroll =
                            !pinned_expanded_snapshot.is_empty() || pinned_nodes.len() > 6;
                        ui.column()
                            .w_fill()
                            .px(6)
                            .pt(2)
                            .pb(4)
                            .gap(2)
                            .children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .px(6)
                                    .pt(2)
                                    .items_center()
                                    .children(|ui| {
                                        ui.text("置顶").text_size(10.5).muted();
                                    });
                                if needs_scroll {
                                    let (_, sp_resp) = ui
                                        .scroll()
                                        .w_fill()
                                        .max_h(260)
                                        .children_with_response(|ui| {
                                            ui.key("sidebar_pinned_tree", |ui| {
                                                ui.tree(&mut app.tree_selected)
                                                    .selection(&mut app.tree_selection)
                                                    .expanded(&mut app.pinned_tree_expanded)
                                                    .children(|tree| {
                                                        render_tree_nodes(
                                                            tree,
                                                            &pinned_nodes,
                                                            &pinned_ctx,
                                                            0,
                                                            &mut action,
                                                        );
                                                    });
                                            });
                                        });
                                    let r = sp_resp.rect();
                                    if r.h > 0.0 {
                                        ui.local_mut("sb_pinned_clip", || Option::<Rect>::None, |c| {
                                            *c = Some(r);
                                        });
                                    }
                                } else {
                                    ui.key("sidebar_pinned_tree", |ui| {
                                        ui.tree(&mut app.tree_selected)
                                            .selection(&mut app.tree_selection)
                                            .expanded(&mut app.pinned_tree_expanded)
                                            .children(|tree| {
                                                render_tree_nodes(
                                                    tree,
                                                    &pinned_nodes,
                                                    &pinned_ctx,
                                                    0,
                                                    &mut action,
                                                );
                                            });
                                    });
                                }
                            });
                        ui.separator();
                    }

                    // Upper main scroll area: active workspace file tree (or welcome global view
                    // when no workspace folder is open).
                    let (_, main_scroll_resp) = ui
                        .scroll()
                        .w_fill()
                        .h_fill()
                        .px(6)
                        .py(4)
                        .children_with_response(|ui| {
                        ui.column().w_fill().gap(4).children(|ui| {
                            if ws_root.is_none() {
                                ui.column().w_fill().px(2).py(2).gap(4).children(|ui| {
                                    let open_hint = ui
                                        .button(format_args!("{open_folder_key} 打开目录"))
                                        .ghost()
                                        .small()
                                        .aria_label("侧栏打开目录");
                                    if open_hint.clicked() {
                                        action = Some(SidebarAction::OpenFolderDialog);
                                    }
                                });
                                if !app.global_tree.is_empty() {
                                    ui.separator();
                                    ui.row().w_fill().px(6).pt(2).children(|ui| {
                                        ui.text("全局").text_size(10.5).muted();
                                    });
                                    if inline_in_global {
                                        render_inline_entry_input(
                                            app,
                                            ui,
                                            is_dark,
                                            ws_root.as_deref(),
                                            global_root.as_path(),
                                            ws_history_db.as_deref(),
                                            &mut inline_submit,
                                            &mut inline_cancel,
                                        );
                                    }
                                    let global_nodes = &app.global_tree;
                                    ui.key("global_floatsuite_tree", |ui| {
                                        ui.tree(&mut app.tree_selected)
                                            .selection(&mut app.tree_selection)
                                            .expanded(&mut app.tree_expanded)
                                            .children(|tree| {
                                                render_tree_nodes(
                                                    tree,
                                                    global_nodes,
                                                    &ctx,
                                                    0,
                                                    &mut action,
                                                );
                                            });
                                    });
                                }
                                return;
                            }

                            if app.sidebar_modal.is_some() && !inline_in_global {
                                render_inline_entry_input(
                                    app,
                                    ui,
                                    is_dark,
                                    ws_root.as_deref(),
                                    global_root.as_path(),
                                    ws_history_db.as_deref(),
                                    &mut inline_submit,
                                    &mut inline_cancel,
                                );
                            }

                            if !app.floatsuite_tree.is_empty() {
                                let fs_nodes = &app.floatsuite_tree;
                                ui.key("floatsuite_meta_tree", |ui| {
                                    ui.tree(&mut app.tree_selected)
                                        .selection(&mut app.tree_selection)
                                        .expanded(&mut app.tree_expanded)
                                        .children(|tree| {
                                            render_tree_nodes(tree, fs_nodes, &ctx, 0, &mut action);
                                        });
                                });
                            }

                            if !app.file_tree.is_empty() {
                                if !app.floatsuite_tree.is_empty() {
                                    ui.separator();
                                }
                                let nodes = &app.file_tree;
                                ui.key("project_files_tree", |ui| {
                                    ui.tree(&mut app.tree_selected)
                                        .selection(&mut app.tree_selection)
                                        .expanded(&mut app.tree_expanded)
                                        .children(|tree| {
                                            render_tree_nodes(tree, nodes, &ctx, 0, &mut action);
                                        });
                                });
                            }

                            // Invisible interactive empty canvas below the tree: double-click to
                            // create a new file in the workspace root (matching Winc), or
                            // right-click for workspace root actions.
                            if let Some(root) = ws_root.as_ref() {
                                ui.stack().w_fill().h(180).children(|ui| {
                                    let empty_resp = ui
                                        .canvas(Sizing::FILL, Sizing::FILL)
                                        .track_pointer()
                                        .aria_role(cpui::accesskit::Role::Canvas)
                                        .aria_label("侧栏空白区")
                                        .paint(|_| {});
                                    if empty_resp.double_clicked() {
                                        action = Some(SidebarAction::PromptNewFile {
                                            parent_dir: root.clone(),
                                            is_http: false,
                                        });
                                    }
                                    let mut empty_drop =
                                        ui.drop_target::<DraggedTreePaths>(&empty_resp);
                                    if let Some(DraggedTreePaths(srcs)) = empty_drop.drop() {
                                        action = Some(SidebarAction::MoveEntries {
                                            srcs,
                                            dest_dir: root.clone(),
                                        });
                                    }
                                    ui.context_menu(&empty_resp).children(|ui| {
                                        if ui
                                            .menu_item("新建文件")
                                            .icon(IconName::FilePlus)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::PromptNewFile {
                                                parent_dir: root.clone(),
                                                is_http: false,
                                            });
                                        }
                                        if ui
                                            .menu_item("新建文件夹")
                                            .icon(IconName::FolderPlus)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::PromptNewFolder {
                                                parent_dir: root.clone(),
                                            });
                                        }
                                        if has_clipboard
                                            && ui
                                                .menu_item("粘贴")
                                                .icon(IconName::Clipboard)
                                                .clicked()
                                        {
                                            action = Some(SidebarAction::PasteInto {
                                                dest_dir: root.clone(),
                                            });
                                        }
                                        ui.menu_separator();
                                        if ui
                                            .menu_item("刷新文件树")
                                            .icon(IconName::Refresh)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::RefreshTree);
                                        }
                                    });
                                });
                            }
                        });
                    });
                    let mr = main_scroll_resp.rect();
                    if mr.h > 0.0 {
                        ui.local_mut("sb_main_clip", || Option::<Rect>::None, |c| {
                            *c = Some(mr);
                        });
                    }

                    // Bottom collapsible Global dock (`~/.floatsuite`): matches Winc's bottom
                    // `> 大纲` panel — pure seamless sidebar background (`sb_bg`), crisp hairline
                    // top divider, single compact collapsible row without a grey background band
                    // or redundant second header line.
                    if ws_root.is_some() && !app.global_tree.is_empty() {
                        let global_expanded = app.tree_expanded.contains(&global_root);
                        let global_ctx = TreeRenderCtx {
                            clip_rect: if global_expanded { global_clip } else { None },
                            ..ctx
                        };
                        ui.separator();
                        ui.column()
                            .w_fill()
                            .children(|ui| {
                                if inline_in_global {
                                    ui.column().w_fill().px(6).pt(4).pb(2).children(|ui| {
                                        render_inline_entry_input(
                                            app,
                                            ui,
                                            is_dark,
                                            ws_root.as_deref(),
                                            global_root.as_path(),
                                            ws_history_db.as_deref(),
                                            &mut inline_submit,
                                            &mut inline_cancel,
                                        );
                                    });
                                }
                                let global_nodes = &app.global_tree;
                                if global_expanded {
                                    let (_, gs_resp) = ui
                                        .scroll()
                                        .w_fill()
                                        .max_h(220)
                                        .px(6)
                                        .py(4)
                                        .children_with_response(|ui| {
                                            ui.key("global_floatsuite_tree", |ui| {
                                                ui.tree(&mut app.tree_selected)
                                                    .selection(&mut app.tree_selection)
                                                    .expanded(&mut app.tree_expanded)
                                                    .children(|tree| {
                                                        render_tree_nodes(
                                                            tree,
                                                            global_nodes,
                                                            &global_ctx,
                                                            0,
                                                            &mut action,
                                                        );
                                                    });
                                            });
                                        });
                                    let gr = gs_resp.rect();
                                    if gr.h > 0.0 {
                                        ui.local_mut("sb_global_clip", || Option::<Rect>::None, |c| {
                                            *c = Some(gr);
                                        });
                                    }
                                } else {
                                    ui.column().w_fill().px(6).py(4).children(|ui| {
                                        ui.key("global_floatsuite_tree", |ui| {
                                            ui.tree(&mut app.tree_selected)
                                                .selection(&mut app.tree_selection)
                                                .expanded(&mut app.tree_expanded)
                                                .children(|tree| {
                                                    render_tree_nodes(
                                                        tree,
                                                        global_nodes,
                                                        &global_ctx,
                                                        0,
                                                        &mut action,
                                                    );
                                                });
                                        });
                                    });
                                }
                            });
                    }
                }
                SidebarMode::Modules => {
                    ui.scroll().w_fill().h_fill().px(6).py(4).children(|ui| {
                        // Selection mirrors the active tab so the left list stays in sync with
                        // the workspace, just like the Files tree tracks the active file.
                        let mut selected_module: Option<String> = match active_tab_kind {
                            Some(TabKind::Proxy) => Some("module:proxy".to_owned()),
                            Some(TabKind::History) => Some("module:history".to_owned()),
                            Some(TabKind::Plugins) => Some("module:plugins".to_owned()),
                            _ => None,
                        };

                        ui.column().w_fill().gap(4).children(|ui| {
                            // Flat Winc-style left-aligned rows (same visual language as the file
                            // tree): icon + label, hover/selection fill, full-row hit target.
                            ui.key("sidebar_modules_tree", |ui| {
                                ui.tree(&mut selected_module).children(|tree| {
                                    let resp = tree
                                        .item("module:proxy".to_owned(), "Proxy")
                                        .icon(IconName::Zap)
                                        .show();
                                    if resp.clicked() || resp.submitted() {
                                        action = Some(SidebarAction::OpenProxy);
                                    }

                                    let resp = tree
                                        .item("module:history".to_owned(), "History")
                                        .icon(IconName::History)
                                        .show();
                                    if resp.clicked() || resp.submitted() {
                                        action = Some(SidebarAction::OpenHistory);
                                    }

                                    let resp = tree
                                        .item("module:plugins".to_owned(), "Plugins")
                                        .icon(IconName::Plug)
                                        .show();
                                    if resp.clicked() || resp.submitted() {
                                        action = Some(SidebarAction::OpenPlugins);
                                    }
                                });
                            });

                            ui.separator();
                            ui.row().w_fill().px(8).py(2).items_center().children(|ui| {
                                ui.text("Repeater 请求").text_size(11.5).muted();
                                ui.spacer();
                                ui.text(format_args!("{}", app.http_files_cache.len()))
                                    .text_size(11.5)
                                    .muted()
                                    .tabular_nums(true);
                            });
                            if app.http_files_cache.is_empty() {
                                ui.column().w_fill().px(8).py(4).gap(6).children(|ui| {
                                    ui.text("暂无 .http 请求文件").text_size(11.5).muted();
                                    if ui
                                        .button("新建 Repeater")
                                        .icon(IconName::Plus)
                                        .small()
                                        .outline()
                                        .clicked()
                                    {
                                        action = Some(SidebarAction::NewRepeater);
                                    }
                                });
                            } else {
                                let mut selected_http: Option<String> = active_repeater_path
                                    .as_deref()
                                    .map(|path| format!("http:{}", path.display()));
                                ui.key("sidebar_http_tree", |ui| {
                                    ui.tree(&mut selected_http).children(|tree| {
                                        for path in &app.http_files_cache {
                                            let label = path_name_cow(path);
                                            let key = format!("http:{}", path.display());
                                            let resp = tree
                                                .item(key, format_args!("{label}"))
                                                .icon(IconName::Send)
                                                .show();
                                            if resp.clicked() || resp.submitted() {
                                                action = Some(SidebarAction::OpenPath(path.clone()));
                                            }
                                        }
                                    });
                                });
                            }
                        });
                    });
                }
            }
        });

    // Process inline New File / New Folder / Rename commit or cancel
    if inline_cancel {
        app.sidebar_modal = None;
        app.sidebar_modal_error = None;
        app.sidebar_inline_focus_pending = false;
    } else if inline_submit
        && let Some(modal) = app.sidebar_modal.clone()
    {
        let input_name = app.sidebar_modal_input.trim().to_owned();
        if input_name.is_empty() {
            app.sidebar_modal = None;
            app.sidebar_modal_error = None;
            app.sidebar_inline_focus_pending = false;
        } else {
            let res = match modal {
                SidebarModal::NewFile {
                    parent_dir,
                    is_http,
                } => {
                    let final_name = if is_http
                        && !input_name.to_ascii_lowercase().ends_with(".http")
                    {
                        format!("{input_name}.http")
                    } else {
                        input_name
                    };
                    app.sidebar_create_file(&parent_dir, &final_name).map(|_| ())
                }
                SidebarModal::NewFolder { parent_dir } => {
                    app.sidebar_create_dir(&parent_dir, &input_name).map(|_| ())
                }
                SidebarModal::Rename { target } => {
                    app.sidebar_rename(&target, &input_name).map(|_| ())
                }
            };
            match res {
                Ok(()) => {
                    app.sidebar_modal = None;
                    app.sidebar_modal_error = None;
                    app.sidebar_inline_focus_pending = false;
                }
                Err(err) => {
                    app.sidebar_modal_error = Some(err);
                    app.sidebar_inline_focus_pending = true;
                }
            }
        }
    }

    // Destructive Delete confirmation dialog
    show_sidebar_dialogs(app, ui, &mut action);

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
                app.show_file_dialog(
                    ui,
                    DialogPurpose::OpenFolder,
                    FileDialog::open_folder().title("打开目录"),
                );
            }
            SidebarAction::NewRepeater => app.new_repeater_tab(),
            SidebarAction::ToggleDir(dir_path) => {
                if !app.tree_expanded.remove(&dir_path) {
                    app.tree_expanded.insert(dir_path);
                }
            }
            SidebarAction::PromptNewFile {
                parent_dir,
                is_http,
            } => {
                if parent_dir.starts_with(&app.global_dir.root) {
                    app.tree_expanded.insert(app.global_dir.root.clone());
                }
                app.sidebar_modal = Some(SidebarModal::NewFile {
                    parent_dir,
                    is_http,
                });
                app.sidebar_modal_input = if is_http {
                    "request.http".to_owned()
                } else {
                    String::new()
                };
                app.sidebar_modal_error = None;
                app.sidebar_inline_focus_pending = true;
            }
            SidebarAction::PromptNewFolder { parent_dir } => {
                if parent_dir.starts_with(&app.global_dir.root) {
                    app.tree_expanded.insert(app.global_dir.root.clone());
                }
                app.sidebar_modal = Some(SidebarModal::NewFolder { parent_dir });
                app.sidebar_modal_input.clear();
                app.sidebar_modal_error = None;
                app.sidebar_inline_focus_pending = true;
            }
            SidebarAction::PromptRename { target } => {
                if target.starts_with(&app.global_dir.root) {
                    app.tree_expanded.insert(app.global_dir.root.clone());
                }
                let current_name = path_name_cow(&target).into_owned();
                app.sidebar_modal = Some(SidebarModal::Rename { target });
                app.sidebar_modal_input = current_name;
                app.sidebar_modal_error = None;
                app.sidebar_inline_focus_pending = true;
            }
            SidebarAction::PromptDelete { targets } => {
                app.pending_delete_paths = targets;
                ui.open_dialog("delete_tree_entry");
            }
            SidebarAction::ConfirmDelete => {
                let targets = std::mem::take(&mut app.pending_delete_paths);
                if !targets.is_empty()
                    && let Err(err) = app.sidebar_delete_many(&targets)
                {
                    app.status_message = Some(err);
                }
            }
            SidebarAction::CopyEntries { paths, cut } => {
                app.sidebar_set_clipboard(paths, cut);
            }
            SidebarAction::PasteInto { dest_dir } => {
                if let Err(err) = app.sidebar_paste_into(&dest_dir) {
                    app.status_message = Some(err);
                }
            }
            SidebarAction::DuplicateEntry { path } => {
                if let Err(err) = app.sidebar_duplicate(&path) {
                    app.status_message = Some(err);
                }
            }
            SidebarAction::MoveEntries { srcs, dest_dir } => {
                if let Err(err) = app.sidebar_move_many(&srcs, &dest_dir) {
                    app.status_message = Some(err);
                }
            }
            SidebarAction::CopyPathText { text, relative } => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some(if relative {
                    "已复制相对路径".to_owned()
                } else {
                    "已复制完整路径".to_owned()
                });
            }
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
                app.show_file_dialog(
                    ui,
                    DialogPurpose::ExportCa,
                    FileDialog::save_file()
                        .title(title)
                        .file_name(file_name)
                        .filter(filter_name, ext),
                );
            }
            SidebarAction::OpenPath(path) => app.open_path(path),
            SidebarAction::TogglePin(path) => app.toggle_sidebar_pin(path),
            SidebarAction::ReorderPin { src, target, after } => {
                app.reorder_sidebar_pin(&src, &target, after);
            }
            SidebarAction::MovePinBy { path, delta } => {
                app.move_sidebar_pin_by(&path, delta);
            }
            SidebarAction::TogglePinnedDir(dir) => {
                if !app.pinned_tree_expanded.remove(&dir) {
                    app.pinned_tree_expanded.insert(dir);
                }
            }
            SidebarAction::RestoreDirExpanded(dir_path, was_open) => {
                if was_open {
                    app.tree_expanded.insert(dir_path);
                } else {
                    app.tree_expanded.remove(&dir_path);
                }
            }
            SidebarAction::RestorePinnedDirExpanded(dir_path, was_open) => {
                if was_open {
                    app.pinned_tree_expanded.insert(dir_path);
                } else {
                    app.pinned_tree_expanded.remove(&dir_path);
                }
            }
            SidebarAction::OpenProxy => app.open_proxy_tab(),
            SidebarAction::OpenHistory => app.open_history_tab(),
            SidebarAction::OpenPlugins => app.open_plugins_tab(),
            SidebarAction::EnableGlobalPlugin(bundle_dir) => {
                if let Err(err) = app.enable_global_plugin_in_workspace(&bundle_dir) {
                    app.status_message = Some(err);
                }
            }
            SidebarAction::DisableGlobalPlugin(bundle_name) => {
                if let Err(err) = app.disable_global_plugin_in_workspace(&bundle_name) {
                    app.status_message = Some(err);
                }
            }
            SidebarAction::RunFilePluginAction { path, inv } => app.trigger_file_plugin_action(
                path,
                inv.plugin_id,
                inv.plugin_name,
                inv.action_id,
                inv.action_title,
            ),
            SidebarAction::RunFolderPluginAction { path, inv } => app
                .trigger_folder_plugin_action(
                    path,
                    inv.plugin_id,
                    inv.plugin_name,
                    inv.action_id,
                    inv.action_title,
                ),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_inline_entry_input(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    is_dark: bool,
    ws_root: Option<&Path>,
    global_root: &Path,
    history_db: Option<&Path>,
    submit: &mut bool,
    cancel: &mut bool,
) {
    let Some(modal) = app.sidebar_modal.as_ref() else {
        return;
    };
    let t = ui.theme();
    let pill_bg = if is_dark {
        Color::hex(0x282e3b)
    } else {
        Color::hex(0xebedf2)
    };
    let (icon, placeholder, prefix_opt): (IconName, &'static str, Option<String>) = match modal {
        SidebarModal::NewFile {
            parent_dir,
            is_http,
        } => {
            let prefix = inline_parent_prefix(parent_dir, ws_root, global_root);
            if *is_http {
                (IconName::Send, "请求名称，如 login.http", prefix)
            } else {
                (IconName::File, "名称，可用 / 创建子目录", prefix)
            }
        }
        SidebarModal::NewFolder { parent_dir } => {
            let prefix = inline_parent_prefix(parent_dir, ws_root, global_root);
            (IconName::Folder, "目录名称，可用 / 创建子目录", prefix)
        }
        SidebarModal::Rename { target } => {
            let icon = if target.is_dir() {
                IconName::Folder
            } else {
                icon_for_file(target, history_db)
            };
            (icon, "输入新名称", None)
        }
    };

    ui.column().w_fill().gap(3).children(|ui| {
        ui.row()
            .w_fill()
            .h(28)
            .px(8)
            .gap(6)
            .items_center()
            .rounded(6)
            .bg(pill_bg)
            .when(app.sidebar_modal_error.is_some(), |r| {
                r.border(1.0, t.danger)
            })
            .children(|ui| {
                ui.icon(icon).size(14).text_color(t.muted_foreground);
                if let Some(prefix) = prefix_opt.as_deref() {
                    ui.text(prefix).text_size(11.5).muted();
                }
                let input = ui
                    .text_input(&mut app.sidebar_modal_input)
                    .unframed()
                    .placeholder(placeholder)
                    .w_fill()
                    .aria_label("侧栏名称输入")
                    .response();
                if app.sidebar_inline_focus_pending {
                    ui.focus(&input);
                    app.sidebar_inline_focus_pending = false;
                }
                if input.submitted() {
                    *submit = true;
                } else if (input.focused() && ui.take_key(Key::Escape)) || input.lost_focus() {
                    *cancel = true;
                }
            });
        if let Some(err) = app.sidebar_modal_error.as_deref() {
            ui.text(err).text_size(11.0).text_color(t.danger).mx(6);
        }
    });
}

fn inline_parent_prefix(
    parent_dir: &Path,
    ws_root: Option<&Path>,
    global_root: &Path,
) -> Option<String> {
    if ws_root.is_some_and(|root| parent_dir == root) || parent_dir == global_root {
        return None;
    }
    if let Ok(rel) = parent_dir.strip_prefix(global_root) {
        let s = rel.display().to_string();
        if !s.is_empty() {
            return Some(format!("{s}/"));
        }
    }
    if let Some(rel) = ws_root.and_then(|root| parent_dir.strip_prefix(root).ok()) {
        let s = rel.display().to_string();
        if !s.is_empty() {
            let short = s.strip_prefix(".floatsuite/").unwrap_or(&s);
            return Some(format!("{short}/"));
        }
    }
    None
}

fn show_sidebar_dialogs(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    action: &mut Option<SidebarAction>,
) {
    // Delete confirmation modal (single or multi-select)
    let all_pending_symlinks = !app.pending_delete_paths.is_empty()
        && app
            .pending_delete_paths
            .iter()
            .all(|p| is_symlink_in_cached_trees(app, p));
    let (delete_title, delete_confirm_label, delete_desc) = match app.pending_delete_paths.as_slice()
    {
        [] => ("确认删除？", "删除", None),
        [p] => {
            let name = path_name_cow(p);
            if all_pending_symlinks {
                (
                    "确认移除软链接？",
                    "移除软链",
                    Some(format!(
                        "确定要移除软链接「{name}」吗？仅会从当前工作区取消启用，不会删除 ~/.floatsuite 中的全局源插件。"
                    )),
                )
            } else if is_dir_in_cached_trees(app, p) {
                (
                    "确认删除？",
                    "删除",
                    Some(format!(
                        "确定要永久删除文件夹「{name}」及其中的所有文件吗？此操作无法撤销。"
                    )),
                )
            } else {
                (
                    "确认删除？",
                    "删除",
                    Some(format!("确定要永久删除「{name}」吗？此操作无法撤销。")),
                )
            }
        }
        many => {
            if all_pending_symlinks {
                (
                    "确认移除软链接？",
                    "移除软链",
                    Some(format!(
                        "确定要移除所选的 {} 个软链接吗？不会删除全局源插件文件。",
                        many.len()
                    )),
                )
            } else {
                (
                    "确认删除？",
                    "删除",
                    Some(format!(
                        "确定要永久删除所选的 {} 个项目吗？此操作无法撤销。",
                        many.len()
                    )),
                )
            }
        }
    };
    let confirmed_delete = ui
        .alert_dialog("delete_tree_entry", delete_title)
        .description(
            delete_desc
                .as_deref()
                .unwrap_or("此操作将永久删除所选文件或文件夹。"),
        )
        .cancel("取消")
        .confirm(delete_confirm_label)
        .danger()
        .confirmed();
    if confirmed_delete {
        *action = Some(SidebarAction::ConfirmDelete);
    }
}

fn find_node_in_tree<'a>(nodes: &'a [FileTreeNode], target: &Path) -> Option<&'a FileTreeNode> {
    for n in nodes {
        if n.path == target {
            return Some(n);
        }
        if !n.children.is_empty()
            && let Some(found) = find_node_in_tree(&n.children, target)
        {
            return Some(found);
        }
    }
    None
}

fn is_symlink_in_cached_trees(app: &FloatSuiteApp, target: &Path) -> bool {
    find_node_in_tree(&app.floatsuite_tree, target)
        .or_else(|| find_node_in_tree(&app.global_tree, target))
        .or_else(|| find_node_in_tree(&app.file_tree, target))
        .is_some_and(|n| n.is_symlink)
}

fn is_dir_in_cached_trees(app: &FloatSuiteApp, target: &Path) -> bool {
    find_node_in_tree(&app.floatsuite_tree, target)
        .or_else(|| find_node_in_tree(&app.global_tree, target))
        .or_else(|| find_node_in_tree(&app.file_tree, target))
        .is_some_and(|n| n.is_dir)
}

fn renderable_dir_icon(kind: RenderableDirKind) -> IconName {
    match kind {
        RenderableDirKind::Config => IconName::Settings,
        RenderableDirKind::PluginsRoot | RenderableDirKind::PluginBundle => IconName::Plug,
    }
}

fn renderable_dir_open_label(kind: RenderableDirKind) -> &'static str {
    match kind {
        RenderableDirKind::Config => "打开设置",
        RenderableDirKind::PluginsRoot => "打开插件管理",
        RenderableDirKind::PluginBundle => "打开插件页面",
    }
}

#[derive(Clone, Copy)]
struct TreeRenderCtx<'a> {
    ws_root: Option<&'a Path>,
    plugins_dir: Option<&'a Path>,
    repeater_dir: Option<&'a Path>,
    global_root: &'a Path,
    global_config_dir: &'a Path,
    global_plugins_dir: &'a Path,
    history_db: Option<&'a Path>,
    protected_paths: &'a [PathBuf],
    has_clipboard: bool,
    selected_paths: &'a BTreeSet<PathBuf>,
    expanded_paths: &'a BTreeSet<PathBuf>,
    pinned_paths: &'a BTreeSet<PathBuf>,
    pinned_order: &'a [PathBuf],
    linked_global_bundles: &'a BTreeSet<PathBuf>,
    file_plugin_actions: &'a [ResolvedPluginMenuAction],
    folder_plugin_actions: &'a [ResolvedPluginMenuAction],
    badges: &'a HashMap<PathBuf, SidebarBadge>,
    clip_rect: Option<Rect>,
    in_pinned_section: bool,
}

impl TreeRenderCtx<'_> {
    fn renderable_kind(&self, path: &Path) -> Option<RenderableDirKind> {
        resolve_renderable_dir(
            path,
            self.plugins_dir,
            Some(self.global_config_dir),
            Some(self.global_plugins_dir),
        )
    }

    fn is_protected(&self, path: &Path) -> bool {
        self.protected_paths.iter().any(|p| p.as_path() == path)
    }

    fn is_in_repeater_dir(&self, path: &Path) -> bool {
        self.repeater_dir
            .is_some_and(|rep_dir| path == rep_dir || path.starts_with(rep_dir))
    }

    fn mutable_batch_for(&self, path: &Path) -> Vec<PathBuf> {
        if self.selected_paths.len() > 1 && self.selected_paths.contains(path) {
            self.selected_paths
                .iter()
                .filter(|p| !self.is_protected(p))
                .cloned()
                .collect()
        } else if !self.is_protected(path) {
            vec![path.to_path_buf()]
        } else {
            Vec::new()
        }
    }

    fn relative_display(&self, path: &Path) -> String {
        if path == self.global_root {
            return "~/.floatsuite".to_owned();
        }
        if let Ok(rel) = path.strip_prefix(self.global_root) {
            return format!("~/.floatsuite/{}", rel.display());
        }
        self.ws_root
            .and_then(|root| path.strip_prefix(root).ok())
            .map(|rel| rel.display().to_string())
            .unwrap_or_else(|| path.display().to_string())
    }
}

fn format_badge_count(n: usize) -> String {
    if n > 999 {
        "999+".to_owned()
    } else {
        n.to_string()
    }
}

fn count_http_files_in_node(node: &FileTreeNode) -> usize {
    if !node.is_dir {
        return usize::from(node.is_http_file);
    }
    node.children.iter().map(count_http_files_in_node).sum()
}

/// Computes live trailing sidebar badges without any disk IO:
/// - `stream.proxy`: active intercept queue length (`Info` / accent blue when > 0)
/// - `history.flow`: captured history count (`Neutral` muted pill when > 0)
/// - `repeater`: `.http` request count (`Neutral` muted pill when > 0)
/// - `*.plugin/`: plugin-controlled badge via `floatsuite.badge.set/clear`
fn collect_sidebar_badges(app: &FloatSuiteApp) -> HashMap<PathBuf, SidebarBadge> {
    let mut map = HashMap::new();
    let Some(ws) = app.workspace.as_ref() else {
        return map;
    };
    let q_len = app.proxy.queue.len();
    if q_len > 0 {
        map.insert(
            ws.stream_proxy_path(),
            SidebarBadge {
                text: format_badge_count(q_len),
                tone: NoticeTone::Info,
            },
        );
    }
    if app.history.total_count > 0 {
        map.insert(
            ws.history_db_path(),
            SidebarBadge {
                text: format_badge_count(app.history.total_count),
                tone: NoticeTone::Neutral,
            },
        );
    }
    let repeater_dir = ws.repeater_dir();
    if let Some(rep_node) = find_node_in_tree(&app.floatsuite_tree, &repeater_dir) {
        let http_count = count_http_files_in_node(rep_node);
        if http_count > 0 {
            map.insert(
                repeater_dir,
                SidebarBadge {
                    text: format_badge_count(http_count),
                    tone: NoticeTone::Neutral,
                },
            );
        }
    }
    for plugin in &app.plugins.list {
        if !plugin.enabled {
            continue;
        }
        if let Some(badge) = app.plugin_badges.get(&plugin.manifest.id) {
            let bundle = bundle_dir_for_entry(&plugin.path)
                .unwrap_or_else(|| plugin.path.clone());
            map.insert(bundle, badge.clone());
        }
    }
    map
}

fn render_trailing_badge(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    item_name: &str,
    badge: &SidebarBadge,
    clip_rect: Option<Rect>,
) {
    let rect = resp.rect();
    if rect.w < 48.0 || rect.h < 14.0 {
        return;
    }
    if let Some(clip) = clip_rect
        && (rect.y + 4.0 < clip.y || rect.y + rect.h - 4.0 > clip.y + clip.h)
    {
        return;
    }
    let t = ui.theme();
    let is_dark = t.is_dark();
    let (bg, fg) = match badge.tone {
        NoticeTone::Info => (t.accent, Color::hex(0xffffff)),
        NoticeTone::Danger => (t.danger, Color::hex(0xffffff)),
        NoticeTone::Success => (
            if is_dark {
                Color::hex(0x16a34a).alpha(0.28)
            } else {
                Color::hex(0x16a34a).alpha(0.14)
            },
            if is_dark {
                Color::hex(0x4ade80)
            } else {
                Color::hex(0x15803d)
            },
        ),
        NoticeTone::Warning => (
            if is_dark {
                Color::hex(0xd97706).alpha(0.28)
            } else {
                Color::hex(0xd97706).alpha(0.15)
            },
            if is_dark {
                Color::hex(0xfbbf24)
            } else {
                Color::hex(0xb45309)
            },
        ),
        NoticeTone::Neutral => (
            if is_dark {
                Color::hex(0x2b3342)
            } else {
                Color::hex(0xe8ecf2)
            },
            t.muted_foreground,
        ),
    };
    let pill_h = 17.0_f32;
    let pill_w = (badge.text.chars().count() as f32 * 6.4 + 10.0)
        .clamp(18.0, 66.0)
        .round();
    let x = (rect.x + rect.w - pill_w - 6.0).max(rect.x + 24.0);
    let y = (rect.y + (rect.h - pill_h) * 0.5).round();
    let text = badge.text.clone();
    let label = format!("角标 {item_name}: {text}");
    ui.overlay(Place::At(x, y)).children(|ui| {
        ui.canvas(pill_w, pill_h)
            .pointer_events_none()
            .aria_label(label.as_str())
            .paint(move |p| {
                let font = Font::ui(10.5).bold();
                let tw = p.measure(font, &text);
                p.rounded(Rect::new(0.0, 0.0, pill_w, pill_h), pill_h * 0.5, bg);
                let tx = ((pill_w - tw) * 0.5).max(3.0);
                p.text(font, (tx, 2.0), &text, fg);
            });
    });
}

fn handle_pinned_reorder_dnd(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    path: &Path,
    action: &mut Option<SidebarAction>,
) {
    let drag_path = path.to_path_buf();
    ui.drag_source(resp, move || DraggedPinnedItem(drag_path));
    let (after, hovering_other, dropped) = {
        let mut pin_drop = ui.drop_target::<DraggedPinnedItem>(resp);
        let after = pin_drop
            .pointer_relative()
            .is_some_and(|(_, ry)| ry >= 0.5);
        let hovering_other = pin_drop
            .payload()
            .is_some_and(|DraggedPinnedItem(src)| src.as_path() != path);
        let dropped = pin_drop.drop();
        (after, hovering_other, dropped)
    };
    if let Some(DraggedPinnedItem(src)) = dropped
        && src.as_path() != path
    {
        *action = Some(SidebarAction::ReorderPin {
            src,
            target: path.to_path_buf(),
            after,
        });
    } else if hovering_other {
        let rect = resp.rect();
        let line_y = if after {
            rect.y + rect.h - 2.0
        } else {
            rect.y
        };
        let accent = ui.theme().accent;
        ui.overlay(Place::At(rect.x + 6.0, line_y))
            .w((rect.w - 12.0).max(20.0))
            .h(2)
            .rounded(1)
            .bg(accent)
            .children(|_| {});
    }
}

fn render_tree_nodes(
    tree: &mut cpui::TreeUi<'_, '_, PathBuf>,
    nodes: &[FileTreeNode],
    ctx: &TreeRenderCtx<'_>,
    depth: usize,
    action: &mut Option<SidebarAction>,
) {
    let is_top_pinned = ctx.in_pinned_section && depth == 0;
    for node in nodes {
        let path = node.path.clone();
        let protected = ctx.is_protected(&path);
        if node.is_dir {
            let dir_path = path.clone();
            let renderable_kind = ctx.renderable_kind(&dir_path);
            let was_expanded = ctx.expanded_paths.contains(&dir_path);
            let icon = if dir_path == ctx.global_root {
                IconName::Globe
            } else if node.is_symlink && renderable_kind == Some(RenderableDirKind::PluginBundle) {
                IconName::Link
            } else {
                renderable_kind
                    .map(renderable_dir_icon)
                    .unwrap_or(IconName::Folder)
            };
            let resp = tree
                .item(path.clone(), format_args!("{}", node.name))
                .icon(icon)
                .children(|child_tree| {
                    render_tree_nodes(child_tree, &node.children, ctx, depth + 1, action);
                });
            let ui = tree.ui();
            let mods = ui.input().shift || ui.input().command;
            if renderable_kind.is_some() {
                // Undo any pending double-click/Enter auto-toggle scheduled by cpui::Tree on the
                // previous frame so ONLY the leading chevron arrow (or Left/Right) expands a
                // renderable directory (`.floatsuite/config`, `.floatsuite/plugins`, `*.plugin/`).
                let mut restore_target: Option<bool> = None;
                ui.local_mut(
                    ("pkg_expand_lock", ctx.in_pinned_section, dir_path.clone()),
                    || None::<bool>,
                    |slot| {
                        restore_target = slot.take();
                    },
                );
                if let Some(prev_open) = restore_target {
                    *action = Some(if ctx.in_pinned_section {
                        SidebarAction::RestorePinnedDirExpanded(dir_path.clone(), prev_open)
                    } else {
                        SidebarAction::RestoreDirExpanded(dir_path.clone(), prev_open)
                    });
                }
                if resp.submitted() {
                    ui.local_mut(
                        ("pkg_expand_lock", ctx.in_pinned_section, dir_path.clone()),
                        || None::<bool>,
                        |slot| *slot = Some(was_expanded),
                    );
                }
                // Double-clicking a mutable renderable dir (e.g. `*.plugin/` bundle) prompts
                // rename (matching Winc); single-click selects & opens its rendered view.
                if resp.double_clicked() && !mods && !protected {
                    *action = Some(SidebarAction::PromptRename {
                        target: dir_path.clone(),
                    });
                } else if (resp.clicked() && !mods) || resp.submitted() {
                    *action = Some(SidebarAction::OpenPath(dir_path.clone()));
                }
            } else {
                // Ordinary folders: single-click expands/collapses; double-click on a non-protected
                // folder prompts rename (matching Winc) without leaving expansion flipped.
                if resp.double_clicked() && !mods && !protected {
                    *action = Some(SidebarAction::PromptRename {
                        target: dir_path.clone(),
                    });
                } else if resp.clicked() && !resp.double_clicked() && !mods {
                    *action = Some(if ctx.in_pinned_section {
                        SidebarAction::TogglePinnedDir(dir_path.clone())
                    } else {
                        SidebarAction::ToggleDir(dir_path.clone())
                    });
                }
            }
            if is_top_pinned {
                handle_pinned_reorder_dnd(ui, &resp, &dir_path, action);
            } else {
                let drag_batch = ctx.mutable_batch_for(&dir_path);
                if !drag_batch.is_empty() {
                    ui.drag_source(&resp, || DraggedTreePaths(drag_batch));
                }
            }
            let mut drop = ui.drop_target::<DraggedTreePaths>(&resp);
            if let Some(DraggedTreePaths(srcs)) = drop.drop() {
                let filtered: Vec<PathBuf> = srcs
                    .into_iter()
                    .filter(|s| s != &dir_path)
                    .collect();
                if !filtered.is_empty() {
                    *action = Some(SidebarAction::MoveEntries {
                        srcs: filtered,
                        dest_dir: dir_path.clone(),
                    });
                }
            }
            if let Some(badge) = ctx.badges.get(&dir_path) {
                render_trailing_badge(ui, &resp, &node.name, badge, ctx.clip_rect);
            }
            render_dir_context_menu(
                ui,
                &resp,
                node,
                protected,
                renderable_kind,
                is_top_pinned,
                ctx,
                action,
            );
        } else {
            let icon = icon_for_file(&path, ctx.history_db);
            let resp = tree
                .item(path.clone(), format_args!("{}", node.name))
                .icon(icon)
                .show();
            let ui = tree.ui();
            // Single-click (without Shift/Cmd multi-select modifiers) or Enter opens immediately
            // (matching Winc); double-click on any non-protected file prompts rename!
            let mods = ui.input().shift || ui.input().command;
            if resp.double_clicked() && !mods && !protected {
                *action = Some(SidebarAction::PromptRename {
                    target: path.clone(),
                });
            } else if (resp.clicked() && !mods) || resp.submitted() {
                *action = Some(SidebarAction::OpenPath(path.clone()));
            }
            if is_top_pinned {
                handle_pinned_reorder_dnd(ui, &resp, &path, action);
            } else {
                let drag_batch = ctx.mutable_batch_for(&path);
                if !drag_batch.is_empty() {
                    ui.drag_source(&resp, || DraggedTreePaths(drag_batch));
                }
            }
            if let Some(badge) = ctx.badges.get(&path) {
                render_trailing_badge(ui, &resp, &node.name, badge, ctx.clip_rect);
            }
            render_file_context_menu(ui, &resp, &path, protected, is_top_pinned, ctx, action);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_dir_context_menu(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    node: &FileTreeNode,
    protected: bool,
    renderable_kind: Option<RenderableDirKind>,
    is_top_pinned: bool,
    ctx: &TreeRenderCtx<'_>,
    action: &mut Option<SidebarAction>,
) {
    let dir_path = node.path.as_path();
    let is_symlink = node.is_symlink;
    let dir_buf = node.path.clone();
    let batch = ctx.mutable_batch_for(dir_path);
    let multi_count = batch.len();
    let abs_text = dir_path.display().to_string();
    let rel_text = ctx.relative_display(dir_path);
    let is_global_bundle = renderable_kind == Some(RenderableDirKind::PluginBundle)
        && dir_path.parent() == Some(ctx.global_plugins_dir);
    let is_ws_linked_bundle = renderable_kind == Some(RenderableDirKind::PluginBundle)
        && is_symlink
        && dir_path.parent() == ctx.plugins_dir;
    let bundle_name = dir_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    ui.context_menu(resp).children(|ui| {
        if let Some(kind) = renderable_kind {
            if ui
                .menu_item(renderable_dir_open_label(kind))
                .icon(renderable_dir_icon(kind))
                .clicked()
            {
                *action = Some(SidebarAction::OpenPath(dir_buf.clone()));
            }
            if is_global_bundle && ctx.ws_root.is_some() {
                if ctx.linked_global_bundles.contains(dir_path) {
                    if ui
                        .menu_item("在当前工作区取消启用")
                        .icon(IconName::Trash)
                        .danger()
                        .clicked()
                    {
                        *action = Some(SidebarAction::DisableGlobalPlugin(bundle_name.clone()));
                    }
                } else if ui
                    .menu_item("在当前工作区启用")
                    .icon(IconName::Link)
                    .clicked()
                {
                    *action = Some(SidebarAction::EnableGlobalPlugin(dir_buf.clone()));
                }
            } else if is_ws_linked_bundle
                && ui
                    .menu_item("取消启用（仅移除软链）")
                    .icon(IconName::Trash)
                    .danger()
                    .clicked()
            {
                *action = Some(SidebarAction::DisableGlobalPlugin(bundle_name.clone()));
            }
            ui.menu_separator();
        }
        if ctx.is_in_repeater_dir(dir_path)
            && ui
                .menu_item("新建 Repeater (.http)")
                .icon(IconName::Send)
                .clicked()
        {
            *action = Some(SidebarAction::PromptNewFile {
                parent_dir: dir_buf.clone(),
                is_http: true,
            });
        }
        if ui.menu_item("新建文件").icon(IconName::FilePlus).clicked() {
            *action = Some(SidebarAction::PromptNewFile {
                parent_dir: dir_buf.clone(),
                is_http: false,
            });
        }
        if ui
            .menu_item("新建文件夹")
            .icon(IconName::FolderPlus)
            .clicked()
        {
            *action = Some(SidebarAction::PromptNewFolder {
                parent_dir: dir_buf.clone(),
            });
        }
        if ctx.ws_root.is_some() {
            let is_pinned = ctx.pinned_paths.contains(dir_path);
            if ui
                .menu_item(if is_pinned { "取消置顶" } else { "置顶" })
                .icon(if is_pinned {
                    IconName::PinOff
                } else {
                    IconName::Pin
                })
                .clicked()
            {
                *action = Some(SidebarAction::TogglePin(dir_buf.clone()));
            }
            if is_top_pinned
                && ctx.pinned_order.len() > 1
                && let Some(pin_idx) = ctx.pinned_order.iter().position(|p| p == dir_path)
            {
                if ui
                    .menu_item("上移")
                    .icon(IconName::ArrowUp)
                    .disabled(pin_idx == 0)
                    .clicked()
                {
                    *action = Some(SidebarAction::MovePinBy {
                        path: dir_buf.clone(),
                        delta: -1,
                    });
                }
                if ui
                    .menu_item("下移")
                    .icon(IconName::ArrowDown)
                    .disabled(pin_idx + 1 >= ctx.pinned_order.len())
                    .clicked()
                {
                    *action = Some(SidebarAction::MovePinBy {
                        path: dir_buf.clone(),
                        delta: 1,
                    });
                }
            }
        }

        ui.menu_separator();

        if ui
            .menu_item("粘贴")
            .icon(IconName::Clipboard)
            .disabled(!ctx.has_clipboard)
            .clicked()
        {
            *action = Some(SidebarAction::PasteInto {
                dest_dir: dir_buf.clone(),
            });
        }
        if !batch.is_empty() {
            let copy_label = if multi_count > 1 {
                format!("复制 ({multi_count} 项)")
            } else {
                "复制".to_owned()
            };
            let cut_label = if multi_count > 1 {
                format!("剪切 ({multi_count} 项)")
            } else {
                "剪切".to_owned()
            };
            if ui.menu_item(copy_label).icon(IconName::Copy).clicked() {
                *action = Some(SidebarAction::CopyEntries {
                    paths: batch.clone(),
                    cut: false,
                });
            }
            if ui.menu_item(cut_label).icon(IconName::Scissors).clicked() {
                *action = Some(SidebarAction::CopyEntries {
                    paths: batch.clone(),
                    cut: true,
                });
            }
            if multi_count == 1
                && !protected
                && ui.menu_item("重命名").icon(IconName::Edit).clicked()
            {
                *action = Some(SidebarAction::PromptRename {
                    target: dir_buf.clone(),
                });
            }
        }

        ui.menu_separator();

        if ui.menu_item("复制路径").icon(IconName::Link).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: abs_text,
                relative: false,
            });
        }
        if ui.menu_item("复制相对路径").icon(IconName::Copy).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: rel_text,
                relative: true,
            });
        }

        if let Some(inv) = show_plugin_menu_items(
            ui,
            ActionTarget::Folder,
            ctx.folder_plugin_actions,
            false,
            true,
        ) {
            *action = Some(SidebarAction::RunFolderPluginAction {
                path: dir_buf.clone(),
                inv,
            });
        }

        if !batch.is_empty() {
            let del_label = if multi_count > 1 {
                format!("删除 ({multi_count} 项)")
            } else {
                "删除".to_owned()
            };
            ui.menu_separator();
            if ui
                .menu_item(del_label)
                .icon(IconName::Trash)
                .danger()
                .clicked()
            {
                *action = Some(SidebarAction::PromptDelete { targets: batch });
            }
        }
    });
}

fn render_file_context_menu(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    file_path: &Path,
    protected: bool,
    is_top_pinned: bool,
    ctx: &TreeRenderCtx<'_>,
    action: &mut Option<SidebarAction>,
) {
    let file_buf = file_path.to_path_buf();
    let batch = ctx.mutable_batch_for(file_path);
    let multi_count = batch.len();
    let parent_dir = file_path
        .parent()
        .map(Path::to_path_buf)
        .or_else(|| ctx.ws_root.map(Path::to_path_buf));
    let abs_text = file_path.display().to_string();
    let rel_text = ctx.relative_display(file_path);

    ui.context_menu(resp).children(|ui| {
        if ui.menu_item("打开").icon(IconName::FileOpen).clicked() {
            *action = Some(SidebarAction::OpenPath(file_buf.clone()));
        }
        if ctx.ws_root.is_some() {
            let is_pinned = ctx.pinned_paths.contains(file_path);
            if ui
                .menu_item(if is_pinned { "取消置顶" } else { "置顶" })
                .icon(if is_pinned {
                    IconName::PinOff
                } else {
                    IconName::Pin
                })
                .clicked()
            {
                *action = Some(SidebarAction::TogglePin(file_buf.clone()));
            }
            if is_top_pinned
                && ctx.pinned_order.len() > 1
                && let Some(pin_idx) = ctx.pinned_order.iter().position(|p| p == file_path)
            {
                if ui
                    .menu_item("上移")
                    .icon(IconName::ArrowUp)
                    .disabled(pin_idx == 0)
                    .clicked()
                {
                    *action = Some(SidebarAction::MovePinBy {
                        path: file_buf.clone(),
                        delta: -1,
                    });
                }
                if ui
                    .menu_item("下移")
                    .icon(IconName::ArrowDown)
                    .disabled(pin_idx + 1 >= ctx.pinned_order.len())
                    .clicked()
                {
                    *action = Some(SidebarAction::MovePinBy {
                        path: file_buf.clone(),
                        delta: 1,
                    });
                }
            }
        }
        if let Some(parent) = parent_dir.as_ref() {
            if ctx.is_in_repeater_dir(parent)
                && ui
                    .menu_item("在此目录新建 Repeater (.http)")
                    .icon(IconName::Send)
                    .clicked()
            {
                *action = Some(SidebarAction::PromptNewFile {
                    parent_dir: parent.clone(),
                    is_http: true,
                });
            }
            if ui
                .menu_item("在此目录新建文件")
                .icon(IconName::FilePlus)
                .clicked()
            {
                *action = Some(SidebarAction::PromptNewFile {
                    parent_dir: parent.clone(),
                    is_http: false,
                });
            }
        }

        ui.menu_separator();

        if !batch.is_empty() {
            let copy_label = if multi_count > 1 {
                format!("复制 ({multi_count} 项)")
            } else {
                "复制".to_owned()
            };
            let cut_label = if multi_count > 1 {
                format!("剪切 ({multi_count} 项)")
            } else {
                "剪切".to_owned()
            };
            if ui.menu_item(copy_label).icon(IconName::Copy).clicked() {
                *action = Some(SidebarAction::CopyEntries {
                    paths: batch.clone(),
                    cut: false,
                });
            }
            if ui.menu_item(cut_label).icon(IconName::Scissors).clicked() {
                *action = Some(SidebarAction::CopyEntries {
                    paths: batch.clone(),
                    cut: true,
                });
            }
            if multi_count == 1
                && !protected
                && ui.menu_item("创建副本").icon(IconName::Files).clicked()
            {
                *action = Some(SidebarAction::DuplicateEntry {
                    path: file_buf.clone(),
                });
            }
        }
        if let Some(parent) = parent_dir
            && ui
                .menu_item("粘贴到所在目录")
                .icon(IconName::Clipboard)
                .disabled(!ctx.has_clipboard)
                .clicked()
        {
            *action = Some(SidebarAction::PasteInto { dest_dir: parent });
        }
        if multi_count == 1
            && !protected
            && ui.menu_item("重命名").icon(IconName::Edit).clicked()
        {
            *action = Some(SidebarAction::PromptRename {
                target: file_buf.clone(),
            });
        }

        ui.menu_separator();

        if ui.menu_item("复制路径").icon(IconName::Link).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: abs_text,
                relative: false,
            });
        }
        if ui.menu_item("复制相对路径").icon(IconName::Copy).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: rel_text,
                relative: true,
            });
        }

        if let Some(inv) = show_plugin_menu_items(
            ui,
            ActionTarget::File,
            ctx.file_plugin_actions,
            false,
            true,
        ) {
            *action = Some(SidebarAction::RunFilePluginAction {
                path: file_buf.clone(),
                inv,
            });
        }

        if !batch.is_empty() {
            let del_label = if multi_count > 1 {
                format!("删除 ({multi_count} 项)")
            } else {
                "删除".to_owned()
            };
            ui.menu_separator();
            if ui
                .menu_item(del_label)
                .icon(IconName::Trash)
                .danger()
                .clicked()
            {
                *action = Some(SidebarAction::PromptDelete { targets: batch });
            }
        }
    });
}

/// Maps filenames and extensions to Winc-consistent `cpui_icons::IconName` variants.
pub(crate) fn icon_for_file(path: &Path, history_db: Option<&Path>) -> IconName {
    if history_db == Some(path) {
        return IconName::History;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let lower_name = name.to_ascii_lowercase();
    if lower_name == "cargo.toml" || lower_name == "package.json" || lower_name == "pnpm-workspace.yaml"
    {
        return IconName::FilePackage;
    }
    if lower_name.starts_with("readme") {
        return IconName::FileInfo;
    }
    if lower_name.starts_with("license") {
        return IconName::FileLicense;
    }
    if lower_name.starts_with(".git") {
        return IconName::FileGit;
    }
    if lower_name == "dockerfile" || lower_name.starts_with("docker-compose") {
        return IconName::FileDocker;
    }

    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("http") => IconName::Send,
        Some("flow") => IconName::History,
        Some("db" | "sqlite" | "sqlite3") => IconName::Database,
        Some("proxy") => IconName::Zap,
        Some("plugin") => IconName::Plug,
        Some("lock" | "crt" | "pem" | "der" | "key") => IconName::FileLock,
        Some("md" | "markdown") => IconName::FileMarkdown,
        Some("json" | "jsonc") => IconName::FileJson,
        Some("toml" | "yaml" | "yml" | "ini" | "cfg" | "conf" | "env" | "editorconfig") => {
            IconName::FileConfig
        }
        Some("sh" | "bash" | "zsh" | "fish" | "ps1") => IconName::FileShell,
        Some("rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "go" | "c" | "cc" | "cpp" | "h" | "java" | "rb" | "php" | "html" | "css" | "sql") => {
            IconName::FileCode
        }
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico") => IconName::FileImage,
        Some("zip" | "tar" | "gz" | "xz" | "bz2" | "7z" | "rar") => IconName::FileArchive,
        Some("csv" | "parquet") => IconName::FileData,
        _ => IconName::FileText,
    }
}
