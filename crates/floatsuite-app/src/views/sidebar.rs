//! Left collapsible Winc-style floating sidebar card: integrated titlebar row + pill switcher,
//! compact project selector, Winc file-type icons, full context menu, drag-and-drop move,
//! copy/cut/paste/rename/delete dialogs.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use cpui::{Color, FileDialog, Font, IconName, Key, Place, Rect, Sizing, Ui};
use floatsuite_core::workspace::FileTreeNode;
use floatsuite_plugin::{
    ActionTarget, GlobalPluginCatalogItem, PluginManager, bundle_dir_for_entry,
};

use crate::actions::{Cmd, cmd_shortcut_label};
use crate::file_dialog::DialogPurpose;
use crate::state::{
    CaExportFormat, FloatSuiteApp, NoticeTone, PinnedTreeItem, RenderableDirKind, SidebarBadge,
    SidebarModal, SidebarMode, resolve_renderable_dir,
};
use crate::views::plugin_menu::{PluginMenuInvocation, show_plugin_menu_items};
use crate::views::{
    CARD_RADIUS, TopBarChrome, card_border, card_shadow, path_name_cow, sidebar_bg,
    with_chrome_icons, with_top_chrome_icons,
};

struct SidebarPathsCache {
    ws_root: Option<PathBuf>,
    ws_floatsuite_dir: Option<PathBuf>,
    ws_plugins_dir: Option<PathBuf>,
    ws_repeater_dir: Option<PathBuf>,
    ws_chat_dir: Option<PathBuf>,
    ws_conf_dir: Option<PathBuf>,
    ws_data_dir: Option<PathBuf>,
    ws_site_dir: Option<PathBuf>,
    ws_history_db: Option<PathBuf>,
    ws_stream_proxy: Option<PathBuf>,
    ws_console_browser: Option<PathBuf>,
    global_root: PathBuf,
    global_config_dir: PathBuf,
    global_plugins_dir: PathBuf,
    protected_paths: HashSet<PathBuf>,
}

impl SidebarPathsCache {
    fn build(app: &FloatSuiteApp) -> Self {
        let mut protected_paths: HashSet<PathBuf> =
            app.global_dir.protected_paths().into_iter().collect();
        let (
            ws_root,
            ws_floatsuite_dir,
            ws_plugins_dir,
            ws_repeater_dir,
            ws_chat_dir,
            ws_conf_dir,
            ws_data_dir,
            ws_site_dir,
            ws_history_db,
            ws_stream_proxy,
            ws_console_browser,
        ) = if let Some(ws) = app.workspace.as_ref() {
            let fs_dir = ws.floatsuite_dir();
            let plugins_dir = ws.plugins_dir();
            let repeater_dir = ws.repeater_dir();
            let chat_dir = ws.chat_dir();
            let conf_dir = ws.conf_dir();
            let data_dir = ws.data_dir();
            let site_dir = ws.site_dir();
            let site_scope = ws.site_scope_path();
            let history_db = ws.history_db_path();
            let stream_proxy = ws.stream_proxy_path();
            let console_browser = ws.console_browser_path();
            protected_paths.extend([
                ws.root.clone(),
                fs_dir.clone(),
                plugins_dir.clone(),
                repeater_dir.clone(),
                chat_dir.clone(),
                conf_dir.clone(),
                history_db.clone(),
                data_dir.clone(),
                site_dir.clone(),
                site_scope,
                stream_proxy.clone(),
                console_browser.clone(),
            ]);
            (
                Some(ws.root.clone()),
                Some(fs_dir),
                Some(plugins_dir),
                Some(repeater_dir),
                Some(chat_dir),
                Some(conf_dir),
                Some(data_dir),
                Some(site_dir),
                Some(history_db),
                Some(stream_proxy),
                Some(console_browser),
            )
        } else {
            (
                None, None, None, None, None, None, None, None, None, None, None,
            )
        };
        Self {
            ws_root,
            ws_floatsuite_dir,
            ws_plugins_dir,
            ws_repeater_dir,
            ws_chat_dir,
            ws_conf_dir,
            ws_data_dir,
            ws_site_dir,
            ws_history_db,
            ws_stream_proxy,
            ws_console_browser,
            global_root: app.global_dir.root.clone(),
            global_config_dir: app.global_dir.config_dir(),
            global_plugins_dir: app.global_dir.plugins_dir(),
            protected_paths,
        }
    }

    fn matches(&self, app: &FloatSuiteApp) -> bool {
        self.ws_root.as_deref() == app.workspace.as_ref().map(|ws| ws.root.as_path())
            && self.global_root.as_path() == app.global_dir.root.as_path()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BadgeSection {
    Pinned,
    Main,
    Global,
}

#[derive(Clone, Copy)]
enum BadgeText<'a> {
    Count(usize),
    Text(&'a str),
}

impl BadgeText<'_> {
    fn to_owned_string(self) -> String {
        match self {
            Self::Count(n) => format_badge_count(n),
            Self::Text(s) => s.to_owned(),
        }
    }
}

struct PendingBadge {
    section: BadgeSection,
    path: PathBuf,
    item_name: String,
    depth: usize,
    row_rect: Rect,
    row_selected: bool,
    row_hovered: bool,
    text: String,
    tone: NoticeTone,
}

/// Estimates badge pill width with wider CJK/non-ASCII glyph weight so Chinese labels never clip.
pub(crate) fn estimate_badge_pill_width(text: &str) -> f32 {
    let text_w: f32 = text
        .chars()
        .map(|ch| if ch.is_ascii() { 6.4 } else { 11.5 })
        .sum();
    (text_w + 10.0).clamp(18.0, 96.0).round()
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct SidebarTreeSliceFp {
    ptr: usize,
    len: usize,
    first_path_ptr: usize,
    first_children_ptr: usize,
    first_children_len: usize,
    last_path_ptr: usize,
    last_children_ptr: usize,
    last_children_len: usize,
}

impl SidebarTreeSliceFp {
    fn of(nodes: &[FileTreeNode]) -> Self {
        let first = nodes.first();
        let last = nodes.last();
        Self {
            ptr: nodes.as_ptr() as usize,
            len: nodes.len(),
            first_path_ptr: first
                .map_or(0, |n| n.path.as_os_str().as_encoded_bytes().as_ptr() as usize),
            first_children_ptr: first.map_or(0, |n| n.children.as_ptr() as usize),
            first_children_len: first.map_or(0, |n| n.children.len()),
            last_path_ptr: last
                .map_or(0, |n| n.path.as_os_str().as_encoded_bytes().as_ptr() as usize),
            last_children_ptr: last.map_or(0, |n| n.children.as_ptr() as usize),
            last_children_len: last.map_or(0, |n| n.children.len()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct SidebarTreesFingerprint {
    has_workspace: bool,
    ws_root_ptr: usize,
    ws_root_len: usize,
    floatsuite: SidebarTreeSliceFp,
    global: SidebarTreeSliceFp,
    file: SidebarTreeSliceFp,
    repeater_http_count: usize,
    site_host_count: usize,
}

impl SidebarTreesFingerprint {
    fn of(ws_root: Option<&Path>, app: &FloatSuiteApp) -> Self {
        let (ws_root_ptr, ws_root_len) = ws_root.map_or((0, 0), |p| {
            let b = p.as_os_str().as_encoded_bytes();
            (b.as_ptr() as usize, b.len())
        });
        Self {
            has_workspace: ws_root.is_some(),
            ws_root_ptr,
            ws_root_len,
            floatsuite: SidebarTreeSliceFp::of(&app.floatsuite_tree),
            global: SidebarTreeSliceFp::of(&app.global_tree),
            file: SidebarTreeSliceFp::of(&app.file_tree),
            repeater_http_count: app.cached_repeater_http_count,
            site_host_count: app.cached_site_host_count,
        }
    }
}

struct SidebarTreeSetsCache {
    last_trees_fp: SidebarTreesFingerprint,
    expanded_dirty: bool,
    pinned_expanded_dirty: bool,
    expanded: Rc<BTreeSet<PathBuf>>,
    expanded_rev: u64,
    pinned_expanded: Rc<BTreeSet<PathBuf>>,
    pinned_expanded_rev: u64,
    multi_selected: Option<Rc<BTreeSet<PathBuf>>>,
}

impl Default for SidebarTreeSetsCache {
    fn default() -> Self {
        Self {
            last_trees_fp: SidebarTreesFingerprint::default(),
            expanded_dirty: true,
            pinned_expanded_dirty: true,
            expanded: Rc::new(BTreeSet::new()),
            expanded_rev: 0,
            pinned_expanded: Rc::new(BTreeSet::new()),
            pinned_expanded_rev: 0,
            multi_selected: None,
        }
    }
}

fn btreeset_paths_changed(
    cached: &BTreeSet<PathBuf>,
    live: &BTreeSet<PathBuf>,
    force_exact: bool,
) -> bool {
    if cached.len() != live.len()
        || cached.first() != live.first()
        || cached.last() != live.last()
    {
        return true;
    }
    if force_exact || live.len() <= 32 {
        cached != live
    } else {
        false
    }
}

#[derive(Clone, Copy)]
enum TreeRootKind {
    Floatsuite,
    Global,
    Workspace,
}

enum CachedPinnedTarget {
    TreePath {
        root: TreeRootKind,
        indices: Vec<usize>,
    },
    Fallback(FileTreeNode),
}

#[derive(Default)]
struct SidebarPinnedCache {
    initialized: bool,
    has_workspace: bool,
    trees_fp: SidebarTreesFingerprint,
    pinned_keys: Vec<(PathBuf, bool)>,
    resolved: Rc<Vec<CachedPinnedTarget>>,
    rev: u64,
}

#[derive(Default)]
struct SidebarVisibleCountsCache {
    pinned_key: Option<(u64, u64)>,
    pinned_visible_base: usize,
    global_key: Option<(SidebarTreeSliceFp, u64, bool)>,
    global_visible_base: usize,
    fs_key: Option<(SidebarTreeSliceFp, u64, bool)>,
    fs_visible_base: usize,
    file_key: Option<(SidebarTreeSliceFp, u64)>,
    file_visible_base: usize,
}

/// Drag-and-drop payload representing one or more workspace files/directories dragged from the sidebar.
#[derive(Debug, Clone)]
pub struct DraggedTreePaths(pub Vec<PathBuf>);

/// Drag-and-drop payload representing a top-level pinned item being manually reordered inside
/// the pinned section (distinct from [`DraggedTreePaths`] so built-in files like `history.flow`
/// can be reordered freely without triggering filesystem moves).
#[derive(Debug, Clone)]
pub struct DraggedPinnedItem(pub PathBuf);

enum SidebarAction {
    SetMode(SidebarMode),
    OpenWorkspace(PathBuf),
    OpenFolderDialog,
    NewChat,
    NewWsRepeater,
    OpenPathAsSource(PathBuf),
    SendHttpFileToRepeater(PathBuf),
    ToggleDir(PathBuf),
    PromptNewFile {
        parent_dir: PathBuf,
        is_http: bool,
        in_pinned: bool,
    },
    PromptNewFolder {
        parent_dir: PathBuf,
        in_pinned: bool,
    },
    PromptRename {
        target: PathBuf,
        in_pinned: bool,
    },
    PromptDelete { targets: Vec<PathBuf> },
    ConfirmDelete,
    CopyEntries { paths: Vec<PathBuf>, cut: bool },
    PasteInto { dest_dir: PathBuf },
    DuplicateEntry { path: PathBuf },
    MoveEntries { srcs: Vec<PathBuf>, dest_dir: PathBuf },
    CopyPathText { text: String, label: &'static str },
    OpenInTerminal(PathBuf),
    FindInFolder(PathBuf),
    RevealInFileManager(PathBuf),
    OpenWithDefaultApp(PathBuf),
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
    SetDirExpandedRecursive {
        path: PathBuf,
        expanded: bool,
        in_pinned: bool,
    },
    RestoreDirExpanded(PathBuf, bool),
    RestorePinnedDirExpanded(PathBuf, bool),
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
    let mut menu_open = false;

    let paths_cache: Rc<SidebarPathsCache> = ui.local_mut(
        "sb_paths_cache",
        || Rc::new(SidebarPathsCache::build(app)),
        |slot| {
            if !slot.matches(app) {
                *slot = Rc::new(SidebarPathsCache::build(app));
            }
            Rc::clone(slot)
        },
    );
    let ws_root = paths_cache.ws_root.as_deref();
    let ws_floatsuite_dir = paths_cache.ws_floatsuite_dir.as_deref();
    let ws_plugins_dir = paths_cache.ws_plugins_dir.as_deref();
    let ws_repeater_dir = paths_cache.ws_repeater_dir.as_deref();
    let ws_chat_dir = paths_cache.ws_chat_dir.as_deref();
    let ws_conf_dir = paths_cache.ws_conf_dir.as_deref();
    let ws_data_dir = paths_cache.ws_data_dir.as_deref();
    let ws_site_dir = paths_cache.ws_site_dir.as_deref();
    let ws_history_db = paths_cache.ws_history_db.as_deref();
    let global_root = paths_cache.global_root.as_path();
    let global_config_dir = paths_cache.global_config_dir.as_path();
    let global_plugins_dir = paths_cache.global_plugins_dir.as_path();
    let rename_target_is_dir = match app.sidebar_modal.as_ref() {
        Some(SidebarModal::Rename { target, .. }) => is_dir_in_cached_trees(app, target),
        _ => false,
    };
    let mut inline_submit = false;
    let mut inline_cancel = false;
    let has_clipboard = app.file_clipboard.is_some();

    // Floating drag preview pill following cursor while reordering a pinned item.
    if let Some(DraggedPinnedItem(pinned_path)) = ui.drag_payload::<DraggedPinnedItem>().cloned() {
        let label = path_name_cow(&pinned_path).into_owned();
        let is_dir = is_dir_in_cached_trees(app, &pinned_path)
            || app
                .tree_pinned
                .iter()
                .any(|p| p.path == pinned_path && p.is_dir);
        let icon = if is_dir {
            let kind = resolve_renderable_dir(
                &pinned_path,
                ws_plugins_dir,
                ws_chat_dir,
                ws_site_dir,
                Some(global_config_dir),
                Some(global_plugins_dir),
            );
            icon_for_dir(
                &pinned_path,
                global_root,
                ws_chat_dir,
                ws_conf_dir,
                ws_data_dir,
                ws_site_dir,
                kind,
                false,
            )
        } else {
            icon_for_file(&pinned_path, ws_history_db)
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
        } else if is_dir_in_cached_trees(app, first) {
            let kind = resolve_renderable_dir(
                first,
                ws_plugins_dir,
                ws_chat_dir,
                ws_site_dir,
                Some(global_config_dir),
                Some(global_plugins_dir),
            );
            icon_for_dir(
                first,
                global_root,
                ws_chat_dir,
                ws_conf_dir,
                ws_data_dir,
                ws_site_dir,
                kind,
                false,
            )
        } else {
            icon_for_file(first, ws_history_db)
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
            // Top bar: macOS traffic lights aligned + reserved slot for the stationary sidebar
            // toggle overlay button + Winc 2-segment pill mode switcher (`[Files | Search]`).
            // Capturing its response also gives the sidebar card's exact `(x, y)` origin on the
            // same layout pass as the tree rows (zero padding/margin between card and top bar).
            let (_, top_bar_resp) = ui
                .row()
                .w_fill()
                .h(chrome.height)
                .pl(chrome.left_pad)
                .pr(8)
                .gap(4)
                .items_center()
                .drag_window()
                .children_with_response(|ui| {
                    // Reserve 28pt for the stationary top-left sidebar toggle icon overlay so
                    // collapsing/expanding slides the sidebar cleanly without moving or duplicating
                    // the toggle button.
                    ui.row().w(28).h(28).children(|_| {});

                    ui.spacer();

                    // Winc-style 2-segment pill switcher (`[Files | Search]`)
                    with_top_chrome_icons(ui, |ui| {
                        let search_key = cmd_shortcut_label(ui, Cmd::FindInFiles);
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
                                        if is_dark {
                                            r.bg(t.background).border(1.0, border)
                                        } else {
                                            r.bg(t.background).shadow_sm()
                                        }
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

                                let search_active = app.sidebar_mode == SidebarMode::Search;
                                ui.row()
                                    .rounded(6)
                                    .when(search_active, |r| {
                                        if is_dark {
                                            r.bg(t.background).border(1.0, border)
                                        } else {
                                            r.bg(t.background).shadow_sm()
                                        }
                                    })
                                    .children(|ui| {
                                        let search_btn = ui
                                            .button("全局搜索模式")
                                            .icon(IconName::Search)
                                            .icon_only()
                                            .small()
                                            .ghost()
                                            .aria_label("全局搜索模式")
                                            .tooltip(format_args!("全局搜索 ({search_key})"));
                                        if search_btn.clicked() {
                                            action =
                                                Some(SidebarAction::SetMode(SidebarMode::Search));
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
                                menu_open = true;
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
                                if let Some(root) = ws_root {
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
                                            parent_dir: root.to_path_buf(),
                                            is_http: false,
                                            in_pinned: false,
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
                                            parent_dir: root.to_path_buf(),
                                            in_pinned: false,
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
                                    menu_open = true;
                                    if let Some(root) = ws_root {
                                        if ui
                                            .menu_item("在根目录新建文件")
                                            .icon(IconName::FilePlus)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::PromptNewFile {
                                                parent_dir: root.to_path_buf(),
                                                is_http: false,
                                                in_pinned: false,
                                            });
                                        }
                                        if ui
                                            .menu_item("在根目录新建文件夹")
                                            .icon(IconName::FolderPlus)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::PromptNewFolder {
                                                parent_dir: root.to_path_buf(),
                                                in_pinned: false,
                                            });
                                        }
                                        if has_clipboard
                                            && ui
                                                .menu_item("粘贴到根目录")
                                                .icon(IconName::Clipboard)
                                                .clicked()
                                        {
                                            action = Some(SidebarAction::PasteInto {
                                                dest_dir: root.to_path_buf(),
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
            if let Some(root) = ws_root {
                let mut root_drop = ui.drop_target::<DraggedTreePaths>(&header_resp);
                if let Some(DraggedTreePaths(srcs)) = root_drop.drop() {
                    action = Some(SidebarAction::MoveEntries {
                        srcs,
                        dest_dir: root.to_path_buf(),
                    });
                }
            }

            // Main scrollable tree or module list
            match app.sidebar_mode {
                SidebarMode::Files => {
                    let open_folder_key = cmd_shortcut_label(ui, Cmd::OpenFolder);
                    let sidebar_badges = collect_sidebar_badges(
                        app.proxy.queue.len(),
                        app.browser_console.connected,
                        app.history.total_count,
                        app.cached_repeater_http_count,
                        app.cached_site_host_count,
                        &app.plugins.list,
                        &app.plugin_badges,
                        &paths_cache,
                    );
                    let primary_selected_snapshot = app.tree_selected.clone();
                    let need_pinned_exp = ws_root.is_some()
                        && !app.tree_pinned.is_empty()
                        && !app.pinned_tree_expanded.is_empty();
                    let need_multi_sel = app.tree_selection.len() > 1;
                    let trees_fp = SidebarTreesFingerprint::of(ws_root, app);
                    // Copy-on-change `Rc<BTreeSet<PathBuf>>` snapshots with O(1) idle fast-paths
                    // and revision counters so steady frames do zero BTreeSet clones or walks.
                    let (
                        expanded_snapshot,
                        pinned_expanded_snapshot,
                        multi_selected_snapshot,
                        expanded_rev,
                        pinned_expanded_rev,
                    ) = ui.local_mut(
                        "sb_tree_sets_cache",
                        SidebarTreeSetsCache::default,
                        |slot| {
                            let trees_changed = slot.last_trees_fp != trees_fp;
                            if btreeset_paths_changed(
                                slot.expanded.as_ref(),
                                &app.tree_expanded,
                                slot.expanded_dirty || trees_changed,
                            ) {
                                slot.expanded = Rc::new(app.tree_expanded.clone());
                                slot.expanded_rev = slot.expanded_rev.wrapping_add(1);
                            }
                            slot.expanded_dirty = false;

                            if need_pinned_exp {
                                if btreeset_paths_changed(
                                    slot.pinned_expanded.as_ref(),
                                    &app.pinned_tree_expanded,
                                    slot.pinned_expanded_dirty || trees_changed,
                                ) {
                                    slot.pinned_expanded =
                                        Rc::new(app.pinned_tree_expanded.clone());
                                    slot.pinned_expanded_rev =
                                        slot.pinned_expanded_rev.wrapping_add(1);
                                }
                            } else if !slot.pinned_expanded.is_empty() {
                                slot.pinned_expanded = Rc::new(BTreeSet::new());
                                slot.pinned_expanded_rev =
                                    slot.pinned_expanded_rev.wrapping_add(1);
                            }
                            slot.pinned_expanded_dirty = false;

                            if need_multi_sel {
                                if slot.multi_selected.as_deref().is_none_or(|cached| {
                                    btreeset_paths_changed(
                                        cached,
                                        &app.tree_selection,
                                        trees_changed,
                                    )
                                }) {
                                    slot.multi_selected = Some(Rc::new(app.tree_selection.clone()));
                                }
                            } else if slot.multi_selected.is_some() {
                                slot.multi_selected = None;
                            }
                            slot.last_trees_fp = trees_fp;
                            (
                                Rc::clone(&slot.expanded),
                                Rc::clone(&slot.pinned_expanded),
                                slot.multi_selected.as_ref().map(Rc::clone),
                                slot.expanded_rev,
                                slot.pinned_expanded_rev,
                            )
                        },
                    );
                    let alt_held = crate::macos_titlebar::is_alt_modifier_held(ui);
                    let ctx = TreeRenderCtx {
                        ws_root,
                        plugins_dir: ws_plugins_dir,
                        repeater_dir: ws_repeater_dir,
                        chat_dir: ws_chat_dir,
                        conf_dir: ws_conf_dir,
                        data_dir: ws_data_dir,
                        site_dir: ws_site_dir,
                        global_root,
                        global_config_dir,
                        global_plugins_dir,
                        history_db: ws_history_db,
                        protected_paths: &paths_cache.protected_paths,
                        has_clipboard,
                        alt_held,
                        primary_selected: primary_selected_snapshot.as_deref(),
                        selected_paths: multi_selected_snapshot.as_deref(),
                        expanded_paths: expanded_snapshot.as_ref(),
                        pinned_items: &app.tree_pinned,
                        global_catalog: &app.plugins.global_catalog,
                        plugin_manager: app.backend.plugin_manager(),
                        badges: &sidebar_badges,
                        badge_section: BadgeSection::Main,
                        in_pinned_section: false,
                    };

                    let mut pending_badges: Vec<PendingBadge> = Vec::new();
                    let mut pinned_clip: Option<Rect> = None;
                    let mut main_clip: Option<Rect> = None;
                    let mut global_clip: Option<Rect> = None;

                    // Pinned workspace entries rendered with the exact same `ui.tree` widget as
                    // `.floatsuite` below: identical chevron gutter, icon alignment line, guide
                    // lines, and recursive folder expansion. Index paths into the cached trees
                    // are memoized per `(trees_fp, tree_pinned)` so idle frames do zero DFS walks
                    // and zero `FileTreeNode` / fallback allocations.
                    let (pinned_resolved, pinned_rev): (Rc<Vec<CachedPinnedTarget>>, u64) = ui
                        .local_mut(
                            "sb_pinned_cache",
                            SidebarPinnedCache::default,
                            |cache| {
                                let has_ws = ws_root.is_some();
                                let hit = cache.initialized
                                    && cache.has_workspace == has_ws
                                    && cache.trees_fp == trees_fp
                                    && cache.pinned_keys.len() == app.tree_pinned.len()
                                    && cache.pinned_keys.iter().zip(&app.tree_pinned).all(
                                        |((p, d), item)| p == &item.path && *d == item.is_dir,
                                    );
                                if !hit {
                                    cache.initialized = true;
                                    cache.has_workspace = has_ws;
                                    cache.trees_fp = trees_fp;
                                    cache.pinned_keys.clear();
                                    let resolved = if has_ws && !app.tree_pinned.is_empty() {
                                        cache.pinned_keys.extend(
                                            app.tree_pinned
                                                .iter()
                                                .map(|item| (item.path.clone(), item.is_dir)),
                                        );
                                        app.tree_pinned
                                            .iter()
                                            .map(|item| {
                                                find_node_path_in_all_trees(
                                                    &app.floatsuite_tree,
                                                    &app.global_tree,
                                                    &app.file_tree,
                                                    ws_floatsuite_dir,
                                                    global_root,
                                                    &item.path,
                                                )
                                                .map(|(root, indices)| {
                                                    CachedPinnedTarget::TreePath { root, indices }
                                                })
                                                .unwrap_or_else(|| {
                                                    CachedPinnedTarget::Fallback(FileTreeNode {
                                                        name: path_name_cow(&item.path)
                                                            .into_owned(),
                                                        path: item.path.clone(),
                                                        is_dir: item.is_dir,
                                                        is_http_file: !item.is_dir
                                                            && item
                                                                .path
                                                                .extension()
                                                                .and_then(|e| e.to_str())
                                                                .is_some_and(|e| {
                                                                    e.eq_ignore_ascii_case("http")
                                                                }),
                                                        is_symlink: false,
                                                        children: Vec::new(),
                                                    })
                                                })
                                            })
                                            .collect()
                                    } else {
                                        Vec::new()
                                    };
                                    cache.resolved = Rc::new(resolved);
                                    cache.rev = cache.rev.wrapping_add(1);
                                }
                                (Rc::clone(&cache.resolved), cache.rev)
                            },
                        );
                    let (_, win_h) = ui.window_size();
                    let global_expanded = ws_root.is_some()
                        && !app.global_tree.is_empty()
                        && app.tree_expanded.contains(global_root);
                    let floatsuite_is_pinned = ws_floatsuite_dir
                        .is_some_and(|dir| app.tree_pinned.iter().any(|p| p.path == dir));
                    let show_floatsuite_below =
                        !app.floatsuite_tree.is_empty() && !floatsuite_is_pinned;
                    let inline_extra_pinned = usize::from(app.sidebar_modal.as_ref().is_some_and(
                        |m| {
                            matches!(
                                m,
                                SidebarModal::NewFile {
                                    in_pinned: true,
                                    ..
                                } | SidebarModal::NewFolder { in_pinned: true, .. }
                            )
                        },
                    ));
                    let inline_extra_global = usize::from(app.sidebar_modal.as_ref().is_some_and(
                        |m| match m {
                            SidebarModal::NewFile {
                                parent_dir,
                                in_pinned: false,
                                ..
                            }
                            | SidebarModal::NewFolder {
                                parent_dir,
                                in_pinned: false,
                            } => parent_dir.starts_with(global_root),
                            _ => false,
                        },
                    ));
                    let (
                        pinned_visible_base,
                        global_visible_base,
                        fs_below_rows,
                        file_tree_rows,
                    ) = ui.local_mut(
                        "sb_visible_counts_cache",
                        SidebarVisibleCountsCache::default,
                        |cache| {
                            let p_key = Some((pinned_rev, pinned_expanded_rev));
                            if cache.pinned_key != p_key {
                                cache.pinned_visible_base = count_visible_cached_pinned(
                                    &pinned_resolved,
                                    &app.floatsuite_tree,
                                    &app.global_tree,
                                    &app.file_tree,
                                    &app.pinned_tree_expanded,
                                );
                                cache.pinned_key = p_key;
                            }
                            let g_key = Some((trees_fp.global, expanded_rev, global_expanded));
                            if cache.global_key != g_key {
                                cache.global_visible_base = if global_expanded {
                                    count_visible_nodes(&app.global_tree, &app.tree_expanded)
                                } else {
                                    0
                                };
                                cache.global_key = g_key;
                            }
                            let fs_key = Some((
                                trees_fp.floatsuite,
                                expanded_rev,
                                show_floatsuite_below,
                            ));
                            if cache.fs_key != fs_key {
                                cache.fs_visible_base = if show_floatsuite_below {
                                    count_visible_nodes(&app.floatsuite_tree, &app.tree_expanded)
                                } else {
                                    0
                                };
                                cache.fs_key = fs_key;
                            }
                            let f_key = Some((trees_fp.file, expanded_rev));
                            if cache.file_key != f_key {
                                cache.file_visible_base =
                                    count_visible_nodes(&app.file_tree, &app.tree_expanded);
                                cache.file_key = f_key;
                            }
                            (
                                cache.pinned_visible_base,
                                cache.global_visible_base,
                                cache.fs_visible_base,
                                cache.file_visible_base,
                            )
                        },
                    );
                    let pinned_visible_rows = pinned_visible_base + inline_extra_pinned;
                    let global_visible_rows = if global_expanded {
                        global_visible_base + inline_extra_global
                    } else {
                        0
                    };
                    let (pinned_max_h, global_max_h) = compute_sidebar_section_caps(
                        win_h,
                        pinned_visible_rows,
                        global_visible_rows,
                        global_expanded,
                    );

                    let mut inline_slot = app.sidebar_modal.as_ref().map(|modal| InlineEditSlot {
                        modal,
                        input: &mut app.sidebar_modal_input,
                        error: app.sidebar_modal_error.as_deref(),
                        focus_pending: &mut app.sidebar_inline_focus_pending,
                        is_dark,
                        submit: &mut inline_submit,
                        cancel: &mut inline_cancel,
                        rendered: false,
                        rename_anchor: None,
                        rename_waiting_layout: false,
                    });

                    if !pinned_resolved.is_empty() {
                        let needs_scroll =
                            !app.pinned_tree_expanded.is_empty() || pinned_resolved.len() > 6;
                        let pinned_ctx = TreeRenderCtx {
                            expanded_paths: &pinned_expanded_snapshot,
                            badge_section: BadgeSection::Pinned,
                            in_pinned_section: true,
                            ..ctx
                        };
                        ui.column()
                            .w_fill()
                            .px(6)
                            .pt(6)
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
                                let render_pinned_slots =
                                    |ui: &mut Ui<'_>,
                                     tree_selected: &mut Option<PathBuf>,
                                     tree_selection: &mut BTreeSet<PathBuf>,
                                     pinned_expanded: &mut BTreeSet<PathBuf>,
                                     action: &mut Option<SidebarAction>,
                                     pending_badges: &mut Vec<PendingBadge>,
                                     menu_open: &mut bool,
                                     inline_slot: &mut Option<InlineEditSlot>| {
                                        ui.column().w_fill().children(|ui| {
                                            for (target, item) in
                                                pinned_resolved.iter().zip(&app.tree_pinned)
                                            {
                                                let Some(node) = resolve_cached_pinned_node(
                                                    target,
                                                    &item.path,
                                                    &app.floatsuite_tree,
                                                    &app.global_tree,
                                                    &app.file_tree,
                                                    ws_floatsuite_dir,
                                                    global_root,
                                                ) else {
                                                    continue;
                                                };
                                                // Isolate each top-level pinned root in its own
                                                // `ui.tree` scope so expanding a pinned parent
                                                // folder (e.g. `.floatsuite`) whose child (e.g.
                                                // `requests` / `stream.proxy`) is also pinned
                                                // never triggers duplicate tree keys in `cpui`.
                                                ui.key(("sidebar_pinned_slot", &node.path), |ui| {
                                                    ui.tree(tree_selected)
                                                        .selection(tree_selection)
                                                        .expanded(pinned_expanded)
                                                        .children(|tree| {
                                                            render_tree_node(
                                                                tree,
                                                                node,
                                                                &pinned_ctx,
                                                                0,
                                                                action,
                                                                pending_badges,
                                                                menu_open,
                                                                inline_slot,
                                                            );
                                                        });
                                                });
                                            }
                                        });
                                    };
                                if needs_scroll {
                                    let (_, sp_resp) = ui
                                        .scroll()
                                        .w_fill()
                                        .max_h(pinned_max_h)
                                        .children_with_response(|ui| {
                                            render_pinned_slots(
                                                ui,
                                                &mut app.tree_selected,
                                                &mut app.tree_selection,
                                                &mut app.pinned_tree_expanded,
                                                &mut action,
                                                &mut pending_badges,
                                                &mut menu_open,
                                                &mut inline_slot,
                                            );
                                        });
                                    let r = sp_resp.rect();
                                    if r.h > 0.0 {
                                        pinned_clip = Some(r);
                                    }
                                } else {
                                    render_pinned_slots(
                                        ui,
                                        &mut app.tree_selected,
                                        &mut app.tree_selection,
                                        &mut app.pinned_tree_expanded,
                                        &mut action,
                                        &mut pending_badges,
                                        &mut menu_open,
                                        &mut inline_slot,
                                    );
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
                                                    &mut pending_badges,
                                                    &mut menu_open,
                                                    &mut inline_slot,
                                                );
                                            });
                                    });
                                }
                                return;
                            }

                            let new_in_ws_root = inline_slot.as_ref().is_some_and(|slot| {
                                !slot.rendered
                                    && ws_root.is_some_and(|r| slot.matches_new_in(r, false))
                            });
                            if new_in_ws_root {
                                // Keep `.floatsuite` strictly at absolute #1 even while an
                                // inline new-file input is open in workspace root.
                                ui.column().w_fill().children(|ui| {
                                    if show_floatsuite_below {
                                        let fs_nodes = &app.floatsuite_tree;
                                        ui.key("floatsuite_meta_tree", |ui| {
                                            ui.tree(&mut app.tree_selected)
                                                .selection(&mut app.tree_selection)
                                                .expanded(&mut app.tree_expanded)
                                                .children(|tree| {
                                                    render_tree_nodes(
                                                        tree,
                                                        fs_nodes,
                                                        &ctx,
                                                        0,
                                                        &mut action,
                                                        &mut pending_badges,
                                                        &mut menu_open,
                                                        &mut inline_slot,
                                                    );
                                                });
                                        });
                                    }
                                    if let Some(slot) = inline_slot.as_mut() {
                                        render_inline_tree_row(ui, 0, slot, ws_history_db);
                                        slot.rendered = true;
                                    }
                                    if !app.file_tree.is_empty() {
                                        let nodes = &app.file_tree;
                                        ui.key("project_files_tree", |ui| {
                                            ui.tree(&mut app.tree_selected)
                                                .selection(&mut app.tree_selection)
                                                .expanded(&mut app.tree_expanded)
                                                .children(|tree| {
                                                    render_tree_nodes(
                                                        tree,
                                                        nodes,
                                                        &ctx,
                                                        0,
                                                        &mut action,
                                                        &mut pending_badges,
                                                        &mut menu_open,
                                                        &mut inline_slot,
                                                    );
                                                });
                                        });
                                    }
                                });
                            } else if show_floatsuite_below || !app.file_tree.is_empty() {
                                let fs_nodes = &app.floatsuite_tree;
                                let nodes = &app.file_tree;
                                ui.key("project_files_tree", |ui| {
                                    ui.tree(&mut app.tree_selected)
                                        .selection(&mut app.tree_selection)
                                        .expanded(&mut app.tree_expanded)
                                        .children(|tree| {
                                            // `.floatsuite` lives inside the unified workspace
                                            // file tree at absolute position #1 (no divider).
                                            if show_floatsuite_below {
                                                render_tree_nodes(
                                                    tree,
                                                    fs_nodes,
                                                    &ctx,
                                                    0,
                                                    &mut action,
                                                    &mut pending_badges,
                                                    &mut menu_open,
                                                    &mut inline_slot,
                                                );
                                            }
                                            if !nodes.is_empty() {
                                                render_tree_nodes(
                                                    tree,
                                                    nodes,
                                                    &ctx,
                                                    0,
                                                    &mut action,
                                                    &mut pending_badges,
                                                    &mut menu_open,
                                                    &mut inline_slot,
                                                );
                                            }
                                        });
                                });
                            }

                            // Invisible interactive empty canvas below the tree: fills remaining
                            // viewport height (with a 72pt floor when scrolled) so right-clicking
                            // or double-clicking anywhere in the blank sidebar area works just
                            // like Winc (`tree_menu(None)`).
                            if let Some(root) = ws_root {
                                let main_tree_rows = fs_below_rows + file_tree_rows;
                                let pinned_est = if pinned_resolved.is_empty() {
                                    0.0
                                } else {
                                    (pinned_visible_rows as f32 * 28.0 + 36.0).min(pinned_max_h + 36.0)
                                };
                                let global_est = if global_expanded {
                                    (global_visible_rows as f32 * 28.0 + 16.0).min(global_max_h + 16.0)
                                } else {
                                    40.0
                                };
                                let blank_h = (win_h
                                    - 120.0
                                    - pinned_est
                                    - global_est
                                    - (main_tree_rows as f32) * 28.0)
                                    .max(72.0);
                                let reveal_label = reveal_in_file_manager_label();
                                ui.stack().w_fill().h(blank_h).children(|ui| {
                                    let empty_resp = ui
                                        .canvas(Sizing::FILL, Sizing::FILL)
                                        .track_pointer()
                                        .aria_role(cpui::accesskit::Role::Canvas)
                                        .aria_label("侧栏空白区")
                                        .paint(|_| {});
                                    if empty_resp.double_clicked() {
                                        action = Some(SidebarAction::PromptNewFile {
                                            parent_dir: root.to_path_buf(),
                                            is_http: false,
                                            in_pinned: false,
                                        });
                                    }
                                    let mut empty_drop =
                                        ui.drop_target::<DraggedTreePaths>(&empty_resp);
                                    if let Some(DraggedTreePaths(srcs)) = empty_drop.drop() {
                                        action = Some(SidebarAction::MoveEntries {
                                            srcs,
                                            dest_dir: root.to_path_buf(),
                                        });
                                    }
                                    ui.context_menu(&empty_resp).children(|ui| {
                                        menu_open = true;
                                        if ui
                                            .menu_item("新建文件")
                                            .icon(IconName::FilePlus)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::PromptNewFile {
                                                parent_dir: root.to_path_buf(),
                                                is_http: false,
                                                in_pinned: false,
                                            });
                                        }
                                        if ui
                                            .menu_item("新建文件夹")
                                            .icon(IconName::FolderPlus)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::PromptNewFolder {
                                                parent_dir: root.to_path_buf(),
                                                in_pinned: false,
                                            });
                                        }
                                        ui.menu_separator();
                                        if ui
                                            .menu_item(reveal_label)
                                            .icon(IconName::FolderOpen)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::RevealInFileManager(
                                                root.to_path_buf(),
                                            ));
                                        }
                                        if ui
                                            .menu_item("在终端中打开")
                                            .icon(IconName::Terminal)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::OpenInTerminal(
                                                root.to_path_buf(),
                                            ));
                                        }
                                        if ui
                                            .menu_item("在目录中查找")
                                            .icon(IconName::Search)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::FindInFolder(
                                                root.to_path_buf(),
                                            ));
                                        }
                                        ui.menu_separator();
                                        if ui
                                            .menu_item("粘贴")
                                            .icon(IconName::Clipboard)
                                            .disabled(!has_clipboard)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::PasteInto {
                                                dest_dir: root.to_path_buf(),
                                            });
                                        }
                                        ui.menu_separator();
                                        if ui
                                            .menu_item("复制路径")
                                            .icon(IconName::Link)
                                            .clicked()
                                        {
                                            action = Some(SidebarAction::CopyPathText {
                                                text: root.display().to_string(),
                                                label: "已复制完整路径",
                                            });
                                        }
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
                        main_clip = Some(mr);
                    }

                    // Bottom collapsible Global dock (`~/.floatsuite`): matches Winc's bottom
                    // `> 大纲` panel — pure seamless sidebar background (`sb_bg`), crisp hairline
                    // top divider, single compact collapsible row without a grey background band
                    // or redundant second header line.
                    if ws_root.is_some() && !app.global_tree.is_empty() {
                        let global_ctx = TreeRenderCtx {
                            badge_section: BadgeSection::Global,
                            ..ctx
                        };
                        ui.separator();
                        ui.column()
                            .w_fill()
                            .children(|ui| {
                                let global_nodes = &app.global_tree;
                                if global_expanded {
                                    let (_, gs_resp) = ui
                                        .scroll()
                                        .w_fill()
                                        .max_h(global_max_h)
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
                                                            &mut pending_badges,
                                                            &mut menu_open,
                                                            &mut inline_slot,
                                                        );
                                                    });
                                            });
                                        });
                                    let gr = gs_resp.rect();
                                    if gr.h > 0.0 {
                                        global_clip = Some(gr);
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
                                                        &mut pending_badges,
                                                        &mut menu_open,
                                                        &mut inline_slot,
                                                    );
                                                });
                                        });
                                    });
                                }
                            });
                    }

                    // Render collected trailing badges inside the sidebar card's own non-overlay
                    // layer (NOT `ui.overlay`): strictly below every `ui.context_menu`,
                    // `ui.dropdown_menu`, tooltip, and modal dialog, clipped by the card's
                    // `.overflow_hidden()`, and 100% click-through via `.pointer_events_none()`.
                    let card_origin = top_bar_resp.rect();
                    let scale = ui.subtree_scale().max(0.01);
                    if card_origin.w > 0.0 && !pending_badges.is_empty() {
                        for (badge_idx, badge) in pending_badges.into_iter().enumerate() {
                            let clip_rect = match badge.section {
                                BadgeSection::Pinned => pinned_clip,
                                BadgeSection::Main => main_clip,
                                BadgeSection::Global => global_clip,
                            };
                            render_trailing_badge_in_card(
                                ui,
                                badge_idx,
                                card_origin,
                                scale,
                                clip_rect,
                                badge,
                                &t,
                                is_dark,
                            );
                        }
                    }

                    // Render in-place Rename input directly over the target row's exact rect inside
                    // the sidebar card's non-overlay layer (preserving tree layout, indentation,
                    // guide lines, icon, and z-order below context menus / dialogs).
                    if let Some(slot) = inline_slot.as_mut() {
                        if let Some(anchor) = slot.rename_anchor.take()
                            && card_origin.w > 0.0
                        {
                            let clip_rect = match anchor.section {
                                BadgeSection::Pinned => pinned_clip,
                                BadgeSection::Main => main_clip,
                                BadgeSection::Global => global_clip,
                            };
                            render_inline_rename_overlay_in_card(
                                ui,
                                card_origin,
                                scale,
                                clip_rect,
                                anchor,
                                slot,
                            );
                            slot.rendered = true;
                        } else if !slot.rendered && !slot.rename_waiting_layout {
                            // Safety fallback if the target directory/item is absent from every
                            // visible tree section so an active inline edit can never vanish.
                            ui.column().w_fill().px(6).py(4).children(|ui| {
                                render_inline_entry_input(
                                    slot.modal,
                                    rename_target_is_dir,
                                    slot.input,
                                    slot.error,
                                    slot.focus_pending,
                                    ui,
                                    slot.is_dark,
                                    ws_root,
                                    global_root,
                                    ws_history_db,
                                    slot.submit,
                                    slot.cancel,
                                );
                            });
                            slot.rendered = true;
                        }
                    }
                }
                SidebarMode::Search => {
                    crate::views::global_search::show_global_search(app, ui);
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
                    ..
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
                SidebarModal::NewFolder { parent_dir, .. } => {
                    app.sidebar_create_dir(&parent_dir, &input_name).map(|_| ())
                }
                SidebarModal::Rename { target, .. } => {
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
    if menu_open {
        app.preview_webview_obscured = true;
    }

    show_sidebar_dialogs(app, ui, &mut action);

    if let Some(act) = action {
        match act {
            SidebarAction::SetMode(mode) => {
                app.sidebar_mode = mode;
                if mode == SidebarMode::Search {
                    app.global_search.pending_focus_query = true;
                }
            }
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
            SidebarAction::NewChat => app.new_chat_file_in_workspace(),
            SidebarAction::NewWsRepeater => app.new_ws_repeater_tab(),
            SidebarAction::OpenPathAsSource(path) => app.open_file_tab(path),
            SidebarAction::ToggleDir(dir_path) => {
                if !app.tree_expanded.remove(&dir_path) {
                    app.tree_expanded.insert(dir_path);
                }
            }
            SidebarAction::PromptNewFile {
                parent_dir,
                is_http,
                in_pinned,
            } => {
                let actual_in_pinned = expand_parent_for_inline_new(app, &parent_dir, in_pinned);
                app.sidebar_modal = Some(SidebarModal::NewFile {
                    parent_dir,
                    is_http,
                    in_pinned: actual_in_pinned,
                });
                app.sidebar_modal_input = if is_http {
                    "request.http".to_owned()
                } else {
                    String::new()
                };
                app.sidebar_modal_error = None;
                app.sidebar_inline_focus_pending = true;
            }
            SidebarAction::PromptNewFolder {
                parent_dir,
                in_pinned,
            } => {
                let actual_in_pinned = expand_parent_for_inline_new(app, &parent_dir, in_pinned);
                app.sidebar_modal = Some(SidebarModal::NewFolder {
                    parent_dir,
                    in_pinned: actual_in_pinned,
                });
                app.sidebar_modal_input.clear();
                app.sidebar_modal_error = None;
                app.sidebar_inline_focus_pending = true;
            }
            SidebarAction::PromptRename { target, in_pinned } => {
                expand_ancestors_for_inline_rename(app, &target, in_pinned);
                let current_name = path_name_cow(&target).into_owned();
                app.sidebar_modal = Some(SidebarModal::Rename { target, in_pinned });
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
            SidebarAction::CopyPathText { text, label } => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some(label.to_owned());
            }
            SidebarAction::OpenInTerminal(dir) => app.open_terminal_in_dir(dir),
            SidebarAction::FindInFolder(dir) => app.find_in_folder(dir),
            SidebarAction::RevealInFileManager(path) => app.reveal_in_file_manager(path),
            SidebarAction::OpenWithDefaultApp(path) => app.open_with_default_app(path),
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
            SidebarAction::SetDirExpandedRecursive {
                path,
                expanded,
                in_pinned,
            } => {
                let ws_fs = app.workspace.as_ref().map(|ws| ws.floatsuite_dir());
                let global_root = app.global_dir.root.as_path();
                let mut dirs = Vec::new();
                if let Some(node) = find_node_in_all_trees(
                    &app.floatsuite_tree,
                    &app.global_tree,
                    &app.file_tree,
                    ws_fs.as_deref(),
                    global_root,
                    &path,
                ) {
                    collect_dir_paths_recursive(node, &mut dirs);
                } else {
                    dirs.push(path);
                }
                let set = if in_pinned {
                    &mut app.pinned_tree_expanded
                } else {
                    &mut app.tree_expanded
                };
                if expanded {
                    for d in dirs {
                        set.insert(d);
                    }
                } else {
                    for d in dirs {
                        set.remove(&d);
                    }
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
            SidebarAction::SendHttpFileToRepeater(p) => app.send_http_path_to_repeater(p),
            SidebarAction::RunFolderPluginAction { path, inv } => app
                .trigger_folder_plugin_action(
                    path,
                    inv.plugin_id,
                    inv.plugin_name,
                    inv.action_id,
                    inv.action_title,
                ),
        }
        // Any sidebar action may mutate `tree_expanded` or `pinned_tree_expanded`; force an
        // exact check on the next frame/pass without penalizing idle frames.
        ui.local_mut(
            "sb_tree_sets_cache",
            SidebarTreeSetsCache::default,
            |slot| {
                slot.expanded_dirty = true;
                slot.pinned_expanded_dirty = true;
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_inline_entry_input(
    modal: &SidebarModal,
    rename_target_is_dir: bool,
    modal_input: &mut String,
    modal_error: Option<&str>,
    focus_pending: &mut bool,
    ui: &mut Ui<'_>,
    is_dark: bool,
    ws_root: Option<&Path>,
    global_root: &Path,
    history_db: Option<&Path>,
    submit: &mut bool,
    cancel: &mut bool,
) {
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
            ..
        } => {
            let prefix = inline_parent_prefix(parent_dir, ws_root, global_root);
            if *is_http {
                (IconName::Send, "请求名称，如 login.http", prefix)
            } else {
                (IconName::File, "名称，可用 / 创建子目录", prefix)
            }
        }
        SidebarModal::NewFolder { parent_dir, .. } => {
            let prefix = inline_parent_prefix(parent_dir, ws_root, global_root);
            (IconName::Folder, "目录名称，可用 / 创建子目录", prefix)
        }
        SidebarModal::Rename { target, .. } => {
            let icon = if rename_target_is_dir {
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
            .when(modal_error.is_some(), |r| r.border(1.0, t.danger))
            .children(|ui| {
                ui.icon(icon).size(14).text_color(t.muted_foreground);
                if let Some(prefix) = prefix_opt.as_deref() {
                    ui.text(prefix).text_size(11.5).muted();
                }
                let input = ui
                    .text_input(modal_input)
                    .unframed()
                    .placeholder(placeholder)
                    .w_fill()
                    .aria_label("侧栏名称输入")
                    .response();
                if *focus_pending {
                    ui.focus(&input);
                    ui.scroll_into_view(&input);
                    *focus_pending = false;
                }
                if input.submitted() {
                    *submit = true;
                } else if (input.focused() && ui.take_key(Key::Escape)) || input.lost_focus() {
                    *cancel = true;
                }
            });
        if let Some(err) = modal_error {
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
    } else if !app.pending_delete_paths.is_empty() && !ui.is_dialog_open("delete_tree_entry") {
        app.pending_delete_paths.clear();
    }
}

fn find_node_in_tree<'a>(nodes: &'a [FileTreeNode], target: &Path) -> Option<&'a FileTreeNode> {
    for n in nodes {
        if n.path == target {
            return Some(n);
        }
        if !n.children.is_empty()
            && target.starts_with(&n.path)
            && let Some(found) = find_node_in_tree(&n.children, target)
        {
            return Some(found);
        }
    }
    None
}

fn find_node_path_in_tree(
    nodes: &[FileTreeNode],
    target: &Path,
    path_out: &mut Vec<usize>,
) -> bool {
    for (idx, n) in nodes.iter().enumerate() {
        if n.path == target {
            path_out.push(idx);
            return true;
        }
        if !n.children.is_empty() && target.starts_with(&n.path) {
            path_out.push(idx);
            if find_node_path_in_tree(&n.children, target, path_out) {
                return true;
            }
            path_out.pop();
        }
    }
    false
}

fn find_node_path_in_all_trees(
    floatsuite_tree: &[FileTreeNode],
    global_tree: &[FileTreeNode],
    file_tree: &[FileTreeNode],
    ws_floatsuite_dir: Option<&Path>,
    global_root: &Path,
    target: &Path,
) -> Option<(TreeRootKind, Vec<usize>)> {
    let order: [(TreeRootKind, &[FileTreeNode]); 3] = if target.starts_with(global_root) {
        [
            (TreeRootKind::Global, global_tree),
            (TreeRootKind::Floatsuite, floatsuite_tree),
            (TreeRootKind::Workspace, file_tree),
        ]
    } else if ws_floatsuite_dir.is_some_and(|dir| target.starts_with(dir)) {
        [
            (TreeRootKind::Floatsuite, floatsuite_tree),
            (TreeRootKind::Workspace, file_tree),
            (TreeRootKind::Global, global_tree),
        ]
    } else {
        [
            (TreeRootKind::Workspace, file_tree),
            (TreeRootKind::Floatsuite, floatsuite_tree),
            (TreeRootKind::Global, global_tree),
        ]
    };
    let mut indices = Vec::with_capacity(4);
    for (root, tree) in order {
        indices.clear();
        if find_node_path_in_tree(tree, target, &mut indices) {
            return Some((root, indices));
        }
    }
    None
}

fn get_node_by_indices<'a>(
    nodes: &'a [FileTreeNode],
    indices: &[usize],
) -> Option<&'a FileTreeNode> {
    let (&first, rest) = indices.split_first()?;
    let mut cur = nodes.get(first)?;
    for &idx in rest {
        cur = cur.children.get(idx)?;
    }
    Some(cur)
}

fn resolve_cached_pinned_node<'a>(
    target: &'a CachedPinnedTarget,
    expected_path: &Path,
    floatsuite_tree: &'a [FileTreeNode],
    global_tree: &'a [FileTreeNode],
    file_tree: &'a [FileTreeNode],
    ws_floatsuite_dir: Option<&Path>,
    global_root: &Path,
) -> Option<&'a FileTreeNode> {
    match target {
        CachedPinnedTarget::TreePath { root, indices } => {
            let slice = match root {
                TreeRootKind::Floatsuite => floatsuite_tree,
                TreeRootKind::Global => global_tree,
                TreeRootKind::Workspace => file_tree,
            };
            if let Some(node) = get_node_by_indices(slice, indices)
                && node.path == expected_path
            {
                return Some(node);
            }
            find_node_in_all_trees(
                floatsuite_tree,
                global_tree,
                file_tree,
                ws_floatsuite_dir,
                global_root,
                expected_path,
            )
            .or_else(|| get_node_by_indices(slice, indices))
        }
        CachedPinnedTarget::Fallback(node) => Some(node),
    }
}

fn find_node_in_all_trees<'a>(
    floatsuite_tree: &'a [FileTreeNode],
    global_tree: &'a [FileTreeNode],
    file_tree: &'a [FileTreeNode],
    ws_floatsuite_dir: Option<&Path>,
    global_root: &Path,
    target: &Path,
) -> Option<&'a FileTreeNode> {
    if target.starts_with(global_root) {
        return find_node_in_tree(global_tree, target)
            .or_else(|| find_node_in_tree(floatsuite_tree, target))
            .or_else(|| find_node_in_tree(file_tree, target));
    }
    if ws_floatsuite_dir.is_some_and(|dir| target.starts_with(dir)) {
        return find_node_in_tree(floatsuite_tree, target)
            .or_else(|| find_node_in_tree(file_tree, target))
            .or_else(|| find_node_in_tree(global_tree, target));
    }
    find_node_in_tree(file_tree, target)
        .or_else(|| find_node_in_tree(floatsuite_tree, target))
        .or_else(|| find_node_in_tree(global_tree, target))
}

fn is_symlink_in_cached_trees(app: &FloatSuiteApp, target: &Path) -> bool {
    find_node_in_tree(&app.floatsuite_tree, target)
        .or_else(|| find_node_in_tree(&app.global_tree, target))
        .or_else(|| find_node_in_tree(&app.file_tree, target))
        .is_some_and(|n| n.is_symlink)
}

pub(crate) fn is_dir_in_cached_trees(app: &FloatSuiteApp, target: &Path) -> bool {
    find_node_in_tree(&app.floatsuite_tree, target)
        .or_else(|| find_node_in_tree(&app.global_tree, target))
        .or_else(|| find_node_in_tree(&app.file_tree, target))
        .is_some_and(|n| n.is_dir)
}

fn renderable_dir_icon(kind: RenderableDirKind) -> IconName {
    match kind {
        RenderableDirKind::Config => IconName::Settings,
        RenderableDirKind::PluginsRoot | RenderableDirKind::PluginBundle => IconName::Plug,
        RenderableDirKind::ChatRoot => IconName::MessageSquare,
        RenderableDirKind::SiteRoot => IconName::Globe,
        RenderableDirKind::SiteNode => IconName::Folder,
    }
}

fn renderable_dir_open_label(kind: RenderableDirKind) -> &'static str {
    match kind {
        RenderableDirKind::Config => "打开设置",
        RenderableDirKind::PluginsRoot => "打开插件管理",
        RenderableDirKind::PluginBundle => "打开插件页面",
        RenderableDirKind::ChatRoot => "打开最近对话",
        RenderableDirKind::SiteRoot => "打开站点总览",
        RenderableDirKind::SiteNode => "打开站点视图",
    }
}

#[derive(Clone, Copy)]
struct TreeRenderCtx<'a> {
    ws_root: Option<&'a Path>,
    plugins_dir: Option<&'a Path>,
    repeater_dir: Option<&'a Path>,
    chat_dir: Option<&'a Path>,
    conf_dir: Option<&'a Path>,
    data_dir: Option<&'a Path>,
    site_dir: Option<&'a Path>,
    global_root: &'a Path,
    global_config_dir: &'a Path,
    global_plugins_dir: &'a Path,
    history_db: Option<&'a Path>,
    protected_paths: &'a HashSet<PathBuf>,
    has_clipboard: bool,
    alt_held: bool,
    primary_selected: Option<&'a Path>,
    selected_paths: Option<&'a BTreeSet<PathBuf>>,
    expanded_paths: &'a BTreeSet<PathBuf>,
    pinned_items: &'a [PinnedTreeItem],
    global_catalog: &'a [GlobalPluginCatalogItem],
    plugin_manager: &'a PluginManager,
    badges: &'a SidebarBadges<'a>,
    badge_section: BadgeSection,
    in_pinned_section: bool,
}

impl TreeRenderCtx<'_> {
    fn renderable_kind(&self, path: &Path) -> Option<RenderableDirKind> {
        resolve_renderable_dir(
            path,
            self.plugins_dir,
            self.chat_dir,
            self.site_dir,
            Some(self.global_config_dir),
            Some(self.global_plugins_dir),
        )
    }

    fn is_protected(&self, path: &Path) -> bool {
        self.protected_paths.contains(path)
    }

    fn is_in_repeater_dir(&self, path: &Path) -> bool {
        self.repeater_dir
            .is_some_and(|rep_dir| path == rep_dir || path.starts_with(rep_dir))
    }

    fn is_in_chat_dir(&self, path: &Path) -> bool {
        self.chat_dir
            .is_some_and(|c_dir| path == c_dir || path.starts_with(c_dir))
    }

    fn is_pinned(&self, path: &Path) -> bool {
        self.pinned_items.iter().any(|item| item.path == path)
    }

    fn pinned_index(&self, path: &Path) -> Option<usize> {
        self.pinned_items.iter().position(|item| item.path == path)
    }

    fn is_linked_global_bundle(&self, path: &Path) -> bool {
        self.global_catalog
            .iter()
            .any(|g| g.linked_in_workspace && g.bundle_dir == path)
    }

    fn has_mutable_drag_target(&self, path: &Path) -> bool {
        if let Some(sel) = self.selected_paths
            && sel.contains(path)
        {
            sel.iter().any(|p| !self.is_protected(p))
        } else {
            !self.is_protected(path)
        }
    }

    fn mutable_batch_for(&self, path: &Path) -> Vec<PathBuf> {
        if let Some(sel) = self.selected_paths
            && sel.contains(path)
        {
            sel.iter()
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

struct SidebarBadges<'a> {
    stream_proxy: Option<(&'a Path, usize)>,
    console_browser: Option<&'a Path>,
    history_db: Option<(&'a Path, usize)>,
    repeater_dir: Option<(&'a Path, usize)>,
    site_dir: Option<(&'a Path, usize)>,
    plugin_badges: Vec<(PathBuf, &'a SidebarBadge)>,
}

impl<'a> SidebarBadges<'a> {
    fn empty() -> Self {
        Self {
            stream_proxy: None,
            console_browser: None,
            history_db: None,
            repeater_dir: None,
            site_dir: None,
            plugin_badges: Vec::new(),
        }
    }

    fn get(&self, path: &Path) -> Option<(BadgeText<'a>, NoticeTone)> {
        if let Some((p, n)) = self.stream_proxy
            && p == path
        {
            return Some((BadgeText::Count(n), NoticeTone::Info));
        }
        if let Some(p) = self.console_browser
            && p == path
        {
            return Some((BadgeText::Text("CDP"), NoticeTone::Success));
        }
        if let Some((p, n)) = self.history_db
            && p == path
        {
            return Some((BadgeText::Count(n), NoticeTone::Neutral));
        }
        if let Some((p, n)) = self.repeater_dir
            && p == path
        {
            return Some((BadgeText::Count(n), NoticeTone::Neutral));
        }
        if let Some((p, n)) = self.site_dir
            && p == path
        {
            return Some((BadgeText::Count(n), NoticeTone::Neutral));
        }
        for (bundle, badge) in &self.plugin_badges {
            if bundle.as_path() == path {
                return Some((BadgeText::Text(badge.text.as_str()), badge.tone));
            }
        }
        None
    }
}

/// Computes live trailing sidebar badges without any disk IO and zero HashMap allocations:
/// - `stream.proxy`: active intercept queue length (`Info` / accent blue when > 0)
/// - `history.flow`: captured history count (`Neutral` muted pill when > 0)
/// - `repeater`: `.http` request count (`Neutral` muted pill when > 0)
/// - `*.plugin/`: plugin-controlled badge via `floatsuite.badge.set/clear`
#[allow(clippy::too_many_arguments)]
fn collect_sidebar_badges<'a>(
    proxy_queue_len: usize,
    browser_console_connected: bool,
    history_total_count: usize,
    repeater_http_count: usize,
    site_host_count: usize,
    plugins_list: &'a [floatsuite_plugin::PluginInfo],
    plugin_badges_map: &'a std::collections::HashMap<String, SidebarBadge>,
    paths: &'a SidebarPathsCache,
) -> SidebarBadges<'a> {
    if paths.ws_root.is_none() {
        return SidebarBadges::empty();
    }
    let stream_proxy = (proxy_queue_len > 0)
        .then_some(paths.ws_stream_proxy.as_deref())
        .flatten()
        .map(|p| (p, proxy_queue_len));
    let console_browser = browser_console_connected
        .then_some(paths.ws_console_browser.as_deref())
        .flatten();
    let history_db = (history_total_count > 0)
        .then_some(paths.ws_history_db.as_deref())
        .flatten()
        .map(|p| (p, history_total_count));
    let repeater_dir = paths
        .ws_repeater_dir
        .as_deref()
        .filter(|_| repeater_http_count > 0)
        .map(|rep_dir| (rep_dir, repeater_http_count));
    let site_dir = paths
        .ws_site_dir
        .as_deref()
        .filter(|_| site_host_count > 0)
        .map(|sd| (sd, site_host_count));
    let mut plugin_badges = Vec::new();
    if !plugin_badges_map.is_empty() {
        for plugin in plugins_list {
            if !plugin.enabled {
                continue;
            }
            if let Some(badge) = plugin_badges_map.get(&plugin.manifest.id) {
                let bundle =
                    bundle_dir_for_entry(&plugin.path).unwrap_or_else(|| plugin.path.clone());
                if let Some(existing) = plugin_badges
                    .iter_mut()
                    .find(|(p, _): &&mut (PathBuf, &SidebarBadge)| *p == bundle)
                {
                    existing.1 = badge;
                } else {
                    plugin_badges.push((bundle, badge));
                }
            }
        }
    }
    SidebarBadges {
        stream_proxy,
        console_browser,
        history_db,
        repeater_dir,
        site_dir,
        plugin_badges,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_pending_badge(
    pending_badges: &mut Vec<PendingBadge>,
    resp: &cpui::Response,
    path: &Path,
    item_name: &str,
    depth: usize,
    row_selected: bool,
    badge_text: BadgeText<'_>,
    tone: NoticeTone,
    section: BadgeSection,
) {
    let row_rect = resp.rect();
    if row_rect.w < 48.0 || row_rect.h < 14.0 {
        return;
    }
    pending_badges.push(PendingBadge {
        section,
        path: path.to_path_buf(),
        item_name: item_name.to_owned(),
        depth,
        row_rect,
        row_selected,
        row_hovered: resp.hovered(),
        text: badge_text.to_owned_string(),
        tone,
    });
}

#[allow(clippy::too_many_arguments)]
fn render_trailing_badge_in_card(
    ui: &mut Ui<'_>,
    badge_idx: usize,
    card_origin: Rect,
    scale: f32,
    clip_rect: Option<Rect>,
    badge: PendingBadge,
    t: &cpui::Theme,
    is_dark: bool,
) {
    let rect = badge.row_rect;
    if let Some(clip) = clip_rect
        && (rect.y < clip.y || rect.y + rect.h > clip.y + clip.h)
    {
        return;
    }
    let sb_bg = sidebar_bg(is_dark);
    let row_bg = if badge.row_selected {
        sb_bg.mix(t.accent, 0.14)
    } else if badge.row_hovered {
        t.muted
    } else {
        sb_bg
    };
    // Keep every pill background opaque (composited against `row_bg`) so long filenames never
    // bleed through the pill, while non-overlapping rows need no rectangular backdrop at all.
    let (bg, fg) = match badge.tone {
        NoticeTone::Info => (t.accent, Color::hex(0xffffff)),
        NoticeTone::Danger => (t.danger, Color::hex(0xffffff)),
        NoticeTone::Success => (
            row_bg.mix(Color::hex(0x16a34a), if is_dark { 0.30 } else { 0.15 }),
            if is_dark {
                Color::hex(0x4ade80)
            } else {
                Color::hex(0x15803d)
            },
        ),
        NoticeTone::Warning => (
            row_bg.mix(Color::hex(0xd97706), if is_dark { 0.30 } else { 0.16 }),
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
    let pill_w = estimate_badge_pill_width(&badge.text);
    let fade_w = 10.0_f32;
    let right_pad = 2.0_f32;
    let shield_w = fade_w + pill_w + right_pad;
    let shield_h = (rect.h - 2.0).max(pill_h).round();
    // Stay strictly left of any scroll container's vertical scrollbar gutter (~12pt) so the
    // badge never overlaps the scrollbar thumb.
    let max_right = match clip_rect {
        Some(clip) => (rect.x + rect.w).min(clip.x + clip.w - 14.0),
        None => rect.x + rect.w - 4.0,
    };
    let win_x = (max_right - shield_w).max(rect.x + 24.0);
    let win_y = (rect.y + (rect.h - shield_h) * 0.5).round();
    let local_x = (win_x - card_origin.x) / scale;
    let local_y = (win_y - card_origin.y) / scale;
    let label_font_size = t.font_size;
    let row_left_x = rect.x;
    let depth = badge.depth;
    let PendingBadge {
        section,
        path,
        item_name,
        text,
        ..
    } = badge;
    ui.key(("sb_badge", badge_idx, section, &path), |ui| {
        ui.row()
            .absolute()
            .left(local_x)
            .top(local_y)
            .children(|ui| {
                let aria_text = text.as_str();
                let aria_name = item_name.as_str();
                let label_for_measure = item_name.clone();
                ui.canvas(shield_w, shield_h)
                    .pointer_events_none()
                    .aria_label(format_args!("角标 {aria_name}: {aria_text}"))
                    .paint(move |p| {
                        // Only paint the soft fade + backdrop when the row label actually extends
                        // near the badge slot; otherwise leave the canvas transparent so native
                        // tree selection / hover pills shine through seamlessly with zero cutout.
                        let label_start_x = row_left_x
                            + 8.0
                            + (depth as f32) * 16.0
                            + 16.0
                            + (label_font_size + 2.0)
                            + 6.0;
                        let label_end_x =
                            label_start_x + p.measure(Font::ui(label_font_size), &label_for_measure);
                        let pill_left_x = win_x + fade_w;
                        if label_end_x > pill_left_x - 4.0 {
                            let steps = 8usize;
                            let step = fade_w / steps as f32;
                            for s in 0..steps {
                                let alpha = (s + 1) as f32 / steps as f32;
                                p.rect(
                                    Rect::new(s as f32 * step, 0.0, step + 0.5, shield_h),
                                    row_bg.alpha(alpha),
                                );
                            }
                            p.rect(Rect::new(fade_w, 0.0, pill_w, shield_h), row_bg);
                        }
                        let py = ((shield_h - pill_h) * 0.5).round();
                        let font = Font::ui(10.5).bold();
                        let tw = p.measure(font, &text);
                        p.rounded(Rect::new(fade_w, py, pill_w, pill_h), pill_h * 0.5, bg);
                        let tx = fade_w + ((pill_w - tw) * 0.5).max(3.0);
                        p.text(font, (tx, py + 2.0), &text, fg);
                    });
            });
    });
}

fn handle_pinned_reorder_dnd(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    path: &Path,
    action: &mut Option<SidebarAction>,
) {
    ui.drag_source(resp, || DraggedPinnedItem(path.to_path_buf()));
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

struct RenameAnchor {
    rect: Rect,
    depth: usize,
    section: BadgeSection,
    is_dir: bool,
    is_expanded: bool,
    icon: IconName,
}

struct InlineEditSlot<'a> {
    modal: &'a SidebarModal,
    input: &'a mut String,
    error: Option<&'a str>,
    focus_pending: &'a mut bool,
    is_dark: bool,
    submit: &'a mut bool,
    cancel: &'a mut bool,
    rendered: bool,
    rename_anchor: Option<RenameAnchor>,
    rename_waiting_layout: bool,
}

impl InlineEditSlot<'_> {
    fn matches_new_in(&self, dir: &Path, in_pinned: bool) -> bool {
        match self.modal {
            SidebarModal::NewFile {
                parent_dir,
                in_pinned: modal_pinned,
                ..
            }
            | SidebarModal::NewFolder {
                parent_dir,
                in_pinned: modal_pinned,
            } => *modal_pinned == in_pinned && parent_dir.as_path() == dir,
            SidebarModal::Rename { .. } => false,
        }
    }

    fn matches_rename(&self, target_path: &Path, in_pinned: bool) -> bool {
        match self.modal {
            SidebarModal::Rename {
                target,
                in_pinned: modal_pinned,
            } => *modal_pinned == in_pinned && target.as_path() == target_path,
            _ => false,
        }
    }
}

fn expand_dir_and_ancestors(
    expanded: &mut BTreeSet<PathBuf>,
    dir: &Path,
    stop_root: Option<&Path>,
) {
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if stop_root.is_some_and(|root| p == root) {
            break;
        }
        expanded.insert(p.to_path_buf());
        if stop_root.is_some_and(|root| !p.starts_with(root)) {
            break;
        }
        cur = p.parent();
    }
}

/// Expands `parent_dir` and its ancestors so the in-place New File/Folder row renders right
/// beneath `parent_dir`. Returns whether the inline row should render inside the `置顶` section
/// (falls back to `false` if triggered from a pinned file whose parent directory is not pinned).
fn expand_parent_for_inline_new(
    app: &mut FloatSuiteApp,
    parent_dir: &Path,
    requested_in_pinned: bool,
) -> bool {
    if requested_in_pinned
        && let Some(pinned_root) = app
            .tree_pinned
            .iter()
            .filter(|p| p.is_dir && parent_dir.starts_with(&p.path))
            .max_by_key(|p| p.path.components().count())
            .map(|p| p.path.clone())
    {
        expand_dir_and_ancestors(
            &mut app.pinned_tree_expanded,
            parent_dir,
            pinned_root.parent(),
        );
        return true;
    }

    let global_root = app.global_dir.root.as_path();
    let ws_root = app.workspace.as_ref().map(|ws| ws.root.as_path());
    if parent_dir.starts_with(global_root) {
        expand_dir_and_ancestors(&mut app.tree_expanded, parent_dir, global_root.parent());
    } else if ws_root.is_some_and(|root| parent_dir != root && parent_dir.starts_with(root)) {
        expand_dir_and_ancestors(&mut app.tree_expanded, parent_dir, ws_root);
    }
    false
}

/// Expands `target`'s ancestor directories so the renamed row is visible before anchoring the
/// in-place rename input directly over it.
fn expand_ancestors_for_inline_rename(app: &mut FloatSuiteApp, target: &Path, in_pinned: bool) {
    if in_pinned {
        if let Some(pinned_root) = app
            .tree_pinned
            .iter()
            .filter(|p| p.is_dir && target != p.path && target.starts_with(&p.path))
            .max_by_key(|p| p.path.components().count())
            .map(|p| p.path.clone())
            && let Some(parent) = target.parent()
        {
            expand_dir_and_ancestors(
                &mut app.pinned_tree_expanded,
                parent,
                pinned_root.parent(),
            );
        }
        return;
    }

    let global_root = app.global_dir.root.as_path();
    let ws_root = app.workspace.as_ref().map(|ws| ws.root.as_path());
    if let Some(parent) = target.parent() {
        if target.starts_with(global_root) && target != global_root {
            expand_dir_and_ancestors(&mut app.tree_expanded, parent, global_root.parent());
        } else if ws_root.is_some_and(|root| parent != root && parent.starts_with(root)) {
            expand_dir_and_ancestors(&mut app.tree_expanded, parent, ws_root);
        }
    }
}

/// Renders an in-place Winc-style tree row for creating a new file or folder directly inside its
/// parent directory at `depth`, aligning vertical guide lines, arrow column, icon, and input box
/// pixel-for-pixel with `cpui::Tree`.
fn render_inline_tree_row(
    ui: &mut Ui<'_>,
    depth: usize,
    slot: &mut InlineEditSlot<'_>,
    history_db: Option<&Path>,
) {
    let t = ui.theme();
    let row_h = t.row_height;
    let icon_size = t.font_size + 2.0;
    let input_bg = if slot.is_dark {
        Color::hex(0x232936)
    } else {
        Color::hex(0xffffff)
    };
    let border_color = if slot.error.is_some() {
        t.danger
    } else {
        t.accent
    };
    let (icon, placeholder): (IconName, &'static str) = match slot.modal {
        SidebarModal::NewFile { is_http: true, .. } => (IconName::Send, "请求名称，如 login.http"),
        SidebarModal::NewFile { is_http: false, .. } => {
            (IconName::File, "名称，可用 / 创建子目录")
        }
        SidebarModal::NewFolder { .. } => (IconName::Folder, "目录名称，可用 / 创建子目录"),
        SidebarModal::Rename { target, .. } => (icon_for_file(target, history_db), "输入新名称"),
    };

    ui.key(("sb_inline_new", depth), |ui| {
        ui.column().w_fill().gap(2).children(|ui| {
            ui.row()
                .w_fill()
                .h(row_h)
                .pl(6.0)
                .pr(6.0)
                .items_center()
                .children(|ui| {
                    // Ancestor indent guides matching `cpui::Tree` (INDENT=16, ARROW/2=7).
                    for _ in 0..depth {
                        ui.row()
                            .w(16.0)
                            .h_fill()
                            .items_stretch()
                            .pl(7.0)
                            .children(|ui| {
                                ui.row().w(1.0).h_fill().bg(t.border).children(|_| {});
                            });
                    }
                    // Leading arrow column spacer (ARROW=14) so the icon aligns with siblings.
                    ui.row().w(14.0).h(1.0).children(|_| {});
                    ui.icon(icon).size(icon_size).text_color(t.muted_foreground);
                    ui.row().w(4.0).h(1.0).children(|_| {});
                    ui.row()
                        .w_fill()
                        .h((row_h - 4.0).max(20.0))
                        .px(4.0)
                        .items_center()
                        .rounded(t.radius_sm)
                        .bg(input_bg)
                        .border(1.0, border_color)
                        .children(|ui| {
                            let input = ui
                                .text_input(slot.input)
                                .unframed()
                                .placeholder(placeholder)
                                .w_fill()
                                .aria_label("侧栏名称输入")
                                .response();
                            if *slot.focus_pending {
                                ui.focus(&input);
                                ui.scroll_into_view(&input);
                                *slot.focus_pending = false;
                            }
                            if input.submitted() {
                                *slot.submit = true;
                            } else if (input.focused() && ui.take_key(Key::Escape))
                                || input.lost_focus()
                            {
                                *slot.cancel = true;
                            }
                        });
                });
            if let Some(err) = slot.error {
                let err_pl = 6.0 + (depth as f32) * 16.0 + 14.0;
                ui.text(err)
                    .text_size(11.0)
                    .text_color(t.danger)
                    .ml(err_pl)
                    .mr(6.0);
            }
        });
    });
}

/// Renders an in-place Rename input directly over the target tree row inside the sidebar card's
/// non-overlay layer, preserving the exact indentation, vertical guide lines, folder chevron,
/// item icon, and z-order below context menus and dialogs.
fn render_inline_rename_overlay_in_card(
    ui: &mut Ui<'_>,
    card_origin: Rect,
    scale: f32,
    clip_rect: Option<Rect>,
    anchor: RenameAnchor,
    slot: &mut InlineEditSlot<'_>,
) {
    let rect = anchor.rect;
    if !*slot.focus_pending
        && let Some(clip) = clip_rect
        && (rect.y + rect.h < clip.y || rect.y > clip.y + clip.h)
    {
        return;
    }

    let t = ui.theme();
    let sb_bg = sidebar_bg(slot.is_dark);
    let input_bg = if slot.is_dark {
        Color::hex(0x232936)
    } else {
        Color::hex(0xffffff)
    };
    let border_color = if slot.error.is_some() {
        t.danger
    } else {
        t.accent
    };
    let icon_size = t.font_size + 2.0;

    let max_right = match clip_rect {
        Some(clip) => (rect.x + rect.w).min(clip.x + clip.w - 6.0),
        None => rect.x + rect.w,
    };
    let local_x = (rect.x - card_origin.x) / scale;
    let local_y = (rect.y - card_origin.y) / scale;
    let local_w = ((max_right - rect.x) / scale).max(96.0);
    let local_h = (rect.h / scale).max(t.row_height);

    ui.key(("sb_inline_rename", anchor.section, anchor.depth), |ui| {
        ui.column()
            .absolute()
            .left(local_x)
            .top(local_y)
            .w(local_w)
            .gap(2)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .h(local_h)
                    .pl(6.0)
                    .pr(6.0)
                    .items_center()
                    .bg(sb_bg)
                    .children(|ui| {
                        for _ in 0..anchor.depth {
                            ui.row()
                                .w(16.0)
                                .h_fill()
                                .items_stretch()
                                .pl(7.0)
                                .children(|ui| {
                                    ui.row().w(1.0).h_fill().bg(t.border).children(|_| {});
                                });
                        }
                        if anchor.is_dir {
                            let chevron = if anchor.is_expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            };
                            ui.row()
                                .w(14.0)
                                .h_fill()
                                .items_center()
                                .justify_center()
                                .children(|ui| {
                                    ui.icon(chevron).size(12.0).text_color(t.muted_foreground);
                                });
                        } else {
                            ui.row().w(14.0).h(1.0).children(|_| {});
                        }
                        ui.icon(anchor.icon)
                            .size(icon_size)
                            .text_color(t.muted_foreground);
                        ui.row().w(4.0).h(1.0).children(|_| {});
                        ui.row()
                            .w_fill()
                            .h((local_h - 4.0).max(20.0))
                            .px(4.0)
                            .items_center()
                            .rounded(t.radius_sm)
                            .bg(input_bg)
                            .border(1.0, border_color)
                            .children(|ui| {
                                let input = ui
                                    .text_input(slot.input)
                                    .unframed()
                                    .placeholder("输入新名称")
                                    .w_fill()
                                    .aria_label("侧栏名称输入")
                                    .response();
                                if *slot.focus_pending {
                                    ui.focus(&input);
                                    *slot.focus_pending = false;
                                }
                                if input.submitted() {
                                    *slot.submit = true;
                                } else if (input.focused() && ui.take_key(Key::Escape))
                                    || input.lost_focus()
                                {
                                    *slot.cancel = true;
                                }
                            });
                    });
                if let Some(err) = slot.error {
                    let err_bg = if slot.is_dark {
                        Color::hex(0x2b1d22)
                    } else {
                        Color::hex(0xfef2f2)
                    };
                    let err_ml = (6.0 + (anchor.depth as f32) * 16.0 + 14.0).min(local_w * 0.4);
                    ui.row()
                        .ml(err_ml)
                        .px(6)
                        .py(2)
                        .rounded(4)
                        .bg(err_bg)
                        .border(1.0, t.danger)
                        .children(|ui| {
                            ui.text(err).text_size(11.0).text_color(t.danger);
                        });
                }
            });
    });
}

#[allow(clippy::too_many_arguments)]
fn render_tree_nodes(
    tree: &mut cpui::TreeUi<'_, '_, PathBuf>,
    nodes: &[FileTreeNode],
    ctx: &TreeRenderCtx<'_>,
    depth: usize,
    action: &mut Option<SidebarAction>,
    pending_badges: &mut Vec<PendingBadge>,
    menu_open: &mut bool,
    inline_slot: &mut Option<InlineEditSlot<'_>>,
) {
    for node in nodes {
        render_tree_node(
            tree,
            node,
            ctx,
            depth,
            action,
            pending_badges,
            menu_open,
            inline_slot,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_tree_node(
    tree: &mut cpui::TreeUi<'_, '_, PathBuf>,
    node: &FileTreeNode,
    ctx: &TreeRenderCtx<'_>,
    depth: usize,
    action: &mut Option<SidebarAction>,
    pending_badges: &mut Vec<PendingBadge>,
    menu_open: &mut bool,
    inline_slot: &mut Option<InlineEditSlot<'_>>,
) {
    let is_top_pinned = ctx.in_pinned_section && depth == 0;
    let path = node.path.as_path();
    let protected = ctx.is_protected(path);
    let is_row_selected = ctx.primary_selected == Some(path)
        || ctx.selected_paths.is_some_and(|sel| sel.contains(path));
    if node.is_dir {
        let dir_path = path;
        let renderable_kind = ctx.renderable_kind(dir_path);
        let was_expanded = ctx.expanded_paths.contains(dir_path);
        let icon = icon_for_dir(
            dir_path,
            ctx.global_root,
            ctx.chat_dir,
            ctx.conf_dir,
            ctx.data_dir,
            ctx.site_dir,
            renderable_kind,
            node.is_symlink,
        );
        let resp = tree
            .item(dir_path.to_path_buf(), format_args!("{}", node.name))
            .icon(icon)
            .children(|child_tree| {
                if let Some(slot) = inline_slot.as_mut()
                    && !slot.rendered
                    && slot.matches_new_in(dir_path, ctx.in_pinned_section)
                {
                    render_inline_tree_row(child_tree.ui(), depth + 1, slot, ctx.history_db);
                    slot.rendered = true;
                }
                render_tree_nodes(
                    child_tree,
                    &node.children,
                    ctx,
                    depth + 1,
                    action,
                    pending_badges,
                    menu_open,
                    inline_slot,
                );
            });
        let ui = tree.ui();
        let is_rename_target = inline_slot
            .as_ref()
            .is_some_and(|slot| slot.matches_rename(dir_path, ctx.in_pinned_section));
        if is_rename_target && let Some(slot) = inline_slot.as_mut() {
            if *slot.focus_pending {
                ui.scroll_into_view(&resp);
            }
            let r = resp.rect();
            if r.w > 0.0 && r.h > 0.0 {
                slot.rename_anchor = Some(RenameAnchor {
                    rect: r,
                    depth,
                    section: ctx.badge_section,
                    is_dir: true,
                    is_expanded: was_expanded,
                    icon,
                });
            } else {
                slot.rename_waiting_layout = true;
            }
        }
        let mods = ui.input().shift || ui.input().command;
        // Winc-style Alt+Click (Option+Click on macOS) on either the folder row or its leading
        // chevron arrow recursively expands or collapses the entire directory subtree.
        let arrow_alt_clicked = ctx.alt_held
            && !mods
            && ui.input().released
            && !ui.input().cancel
            && !resp.clicked()
            && ui.input().pointer.is_some_and(|(px, py)| {
                let r = resp.rect();
                let arrow_right = r.x + 8.0 + (depth as f32) * 16.0 + 20.0;
                px >= r.x && px <= arrow_right && py >= r.y && py <= r.y + r.h
            });
        let alt_recursive_click = (ctx.alt_held && !mods && resp.clicked()) || arrow_alt_clicked;
        if alt_recursive_click {
            *action = Some(SidebarAction::SetDirExpandedRecursive {
                path: dir_path.to_path_buf(),
                expanded: !was_expanded,
                in_pinned: ctx.in_pinned_section,
            });
        } else if renderable_kind.is_some() {
            // Undo any pending double-click/Enter auto-toggle scheduled by cpui::Tree on the
            // previous frame so ONLY the leading chevron arrow (or Left/Right) expands a
            // renderable directory (`.floatsuite/config`, `.floatsuite/plugins`, `*.plugin/`).
            let mut restore_target: Option<bool> = None;
            ui.local_mut(
                ("pkg_expand_lock", ctx.in_pinned_section, dir_path),
                || None::<bool>,
                |slot| {
                    restore_target = slot.take();
                },
            );
            if let Some(prev_open) = restore_target {
                *action = Some(if ctx.in_pinned_section {
                    SidebarAction::RestorePinnedDirExpanded(dir_path.to_path_buf(), prev_open)
                } else {
                    SidebarAction::RestoreDirExpanded(dir_path.to_path_buf(), prev_open)
                });
            }
            if resp.submitted() {
                ui.local_mut(
                    ("pkg_expand_lock", ctx.in_pinned_section, dir_path),
                    || None::<bool>,
                    |slot| *slot = Some(was_expanded),
                );
            }
            // Double-clicking a mutable renderable dir (e.g. `*.plugin/` bundle) prompts
            // rename (matching Winc); single-click selects & opens its rendered view.
            if resp.double_clicked() && !mods && !protected {
                *action = Some(SidebarAction::PromptRename {
                    target: dir_path.to_path_buf(),
                    in_pinned: ctx.in_pinned_section,
                });
            } else if (resp.clicked() && !mods) || resp.submitted() {
                *action = Some(SidebarAction::OpenPath(dir_path.to_path_buf()));
            }
        } else {
            // Ordinary folders: single-click expands/collapses; double-click on a non-protected
            // folder prompts rename (matching Winc) without leaving expansion flipped.
            if resp.double_clicked() && !mods && !protected {
                *action = Some(SidebarAction::PromptRename {
                    target: dir_path.to_path_buf(),
                    in_pinned: ctx.in_pinned_section,
                });
            } else if resp.clicked() && !resp.double_clicked() && !mods {
                *action = Some(if ctx.in_pinned_section {
                    SidebarAction::TogglePinnedDir(dir_path.to_path_buf())
                } else {
                    SidebarAction::ToggleDir(dir_path.to_path_buf())
                });
            }
        }
        if is_top_pinned {
            handle_pinned_reorder_dnd(ui, &resp, dir_path, action);
        } else if ctx.has_mutable_drag_target(dir_path) {
            ui.drag_source(&resp, || DraggedTreePaths(ctx.mutable_batch_for(dir_path)));
        }
        let mut drop = ui.drop_target::<DraggedTreePaths>(&resp);
        if let Some(DraggedTreePaths(srcs)) = drop.drop() {
            let filtered: Vec<PathBuf> = srcs
                .into_iter()
                .filter(|s| s.as_path() != dir_path)
                .collect();
            if !filtered.is_empty() {
                *action = Some(SidebarAction::MoveEntries {
                    srcs: filtered,
                    dest_dir: dir_path.to_path_buf(),
                });
            }
        }
        if !is_rename_target
            && let Some((badge_text, tone)) = ctx.badges.get(dir_path)
        {
            collect_pending_badge(
                pending_badges,
                &resp,
                dir_path,
                &node.name,
                depth,
                is_row_selected,
                badge_text,
                tone,
                ctx.badge_section,
            );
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
            menu_open,
        );
    } else {
        let icon = icon_for_file(path, ctx.history_db);
        let resp = tree
            .item(path.to_path_buf(), format_args!("{}", node.name))
            .icon(icon)
            .show();
        let ui = tree.ui();
        let is_rename_target = inline_slot
            .as_ref()
            .is_some_and(|slot| slot.matches_rename(path, ctx.in_pinned_section));
        if is_rename_target && let Some(slot) = inline_slot.as_mut() {
            if *slot.focus_pending {
                ui.scroll_into_view(&resp);
            }
            let r = resp.rect();
            if r.w > 0.0 && r.h > 0.0 {
                slot.rename_anchor = Some(RenameAnchor {
                    rect: r,
                    depth,
                    section: ctx.badge_section,
                    is_dir: false,
                    is_expanded: false,
                    icon,
                });
            } else {
                slot.rename_waiting_layout = true;
            }
        }
        // Single-click (without Shift/Cmd multi-select modifiers) or Enter opens immediately
        // (matching Winc); double-click on any non-protected file prompts rename!
        let mods = ui.input().shift || ui.input().command;
        if resp.double_clicked() && !mods && !protected {
            *action = Some(SidebarAction::PromptRename {
                target: path.to_path_buf(),
                in_pinned: ctx.in_pinned_section,
            });
        } else if (resp.clicked() && !mods) || resp.submitted() {
            *action = Some(SidebarAction::OpenPath(path.to_path_buf()));
        }
        if is_top_pinned {
            handle_pinned_reorder_dnd(ui, &resp, path, action);
        } else if ctx.has_mutable_drag_target(path) {
            ui.drag_source(&resp, || DraggedTreePaths(ctx.mutable_batch_for(path)));
        }
        if !is_rename_target
            && let Some((badge_text, tone)) = ctx.badges.get(path)
        {
            collect_pending_badge(
                pending_badges,
                &resp,
                path,
                &node.name,
                depth,
                is_row_selected,
                badge_text,
                tone,
                ctx.badge_section,
            );
        }
        render_file_context_menu(
            ui,
            &resp,
            path,
            protected,
            is_top_pinned,
            ctx,
            action,
            menu_open,
        );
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
    menu_open: &mut bool,
) {
    let dir_path = node.path.as_path();
    let is_symlink = node.is_symlink;

    ui.context_menu(resp).children(|ui| {
        *menu_open = true;
        let dir_buf = dir_path.to_path_buf();
        let batch = ctx.mutable_batch_for(dir_path);
        let multi_count = batch.len();
        let is_global_bundle = renderable_kind == Some(RenderableDirKind::PluginBundle)
            && dir_path.parent() == Some(ctx.global_plugins_dir);
        let is_ws_linked_bundle = renderable_kind == Some(RenderableDirKind::PluginBundle)
            && is_symlink
            && dir_path.parent() == ctx.plugins_dir;

        if let Some(kind) = renderable_kind {
            if ui
                .menu_item(renderable_dir_open_label(kind))
                .icon(renderable_dir_icon(kind))
                .clicked()
            {
                *action = Some(SidebarAction::OpenPath(dir_buf.clone()));
            }
            if kind == RenderableDirKind::SiteRoot
                && ui
                    .menu_item("编辑 Scope 配置 (scope.toml)")
                    .icon(IconName::FileConfig)
                    .clicked()
            {
                *action = Some(SidebarAction::OpenPath(
                    dir_buf.join(floatsuite_core::site::SITE_SCOPE_FILENAME),
                ));
            }
            if is_global_bundle && ctx.ws_root.is_some() {
                if ctx.is_linked_global_bundle(dir_path) {
                    if ui
                        .menu_item("在当前工作区取消启用")
                        .icon(IconName::Trash)
                        .danger()
                        .clicked()
                    {
                        let bundle_name = path_name_cow(dir_path).into_owned();
                        *action = Some(SidebarAction::DisableGlobalPlugin(bundle_name));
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
                let bundle_name = path_name_cow(dir_path).into_owned();
                *action = Some(SidebarAction::DisableGlobalPlugin(bundle_name));
            }
            ui.menu_separator();
        }
        if ctx.is_in_chat_dir(dir_path)
            && ui
                .menu_item("新建对话 (.chat)")
                .icon(IconName::MessageSquare)
                .clicked()
        {
            *action = Some(SidebarAction::NewChat);
        }
        if ctx.is_in_repeater_dir(dir_path) {
            if ui
                .menu_item("新建 Request (.http)")
                .icon(IconName::Send)
                .clicked()
            {
                *action = Some(SidebarAction::PromptNewFile {
                    parent_dir: dir_buf.clone(),
                    is_http: true,
                    in_pinned: ctx.in_pinned_section,
                });
            }
            if ui
                .menu_item("新建 WebSocket (.ws)")
                .icon(IconName::Globe)
                .clicked()
            {
                *action = Some(SidebarAction::NewWsRepeater);
            }
        }
        if ui.menu_item("新建文件").icon(IconName::FilePlus).clicked() {
            *action = Some(SidebarAction::PromptNewFile {
                parent_dir: dir_buf.clone(),
                is_http: false,
                in_pinned: ctx.in_pinned_section,
            });
        }
        if ui
            .menu_item("新建文件夹")
            .icon(IconName::FolderPlus)
            .clicked()
        {
            *action = Some(SidebarAction::PromptNewFolder {
                parent_dir: dir_buf.clone(),
                in_pinned: ctx.in_pinned_section,
            });
        }
        ui.menu_separator();
        if ui
            .menu_item(reveal_in_file_manager_label())
            .icon(IconName::FolderOpen)
            .clicked()
        {
            *action = Some(SidebarAction::RevealInFileManager(dir_buf.clone()));
        }
        if ui
            .menu_item("使用默认程序打开")
            .icon(IconName::ExternalLink)
            .clicked()
        {
            *action = Some(SidebarAction::OpenWithDefaultApp(dir_buf.clone()));
        }
        if ui
            .menu_item("在终端中打开")
            .icon(IconName::Terminal)
            .clicked()
        {
            *action = Some(SidebarAction::OpenInTerminal(dir_buf.clone()));
        }
        if ctx.ws_root.is_some_and(|r| dir_path.starts_with(r))
            && ui
                .menu_item("在目录中查找")
                .icon(IconName::Search)
                .clicked()
        {
            *action = Some(SidebarAction::FindInFolder(dir_buf.clone()));
        }
        if node.children.iter().any(|c| c.is_dir) {
            ui.menu_separator();
            if ui
                .menu_item("全部展开")
                .icon(IconName::ChevronDown)
                .clicked()
            {
                *action = Some(SidebarAction::SetDirExpandedRecursive {
                    path: dir_buf.clone(),
                    expanded: true,
                    in_pinned: ctx.in_pinned_section,
                });
            }
            if ui
                .menu_item("全部折叠")
                .icon(IconName::ChevronRight)
                .clicked()
            {
                *action = Some(SidebarAction::SetDirExpandedRecursive {
                    path: dir_buf.clone(),
                    expanded: false,
                    in_pinned: ctx.in_pinned_section,
                });
            }
        }
        if ctx.ws_root.is_some() {
            let is_pinned = ctx.is_pinned(dir_path);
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
                && ctx.pinned_items.len() > 1
                && let Some(pin_idx) = ctx.pinned_index(dir_path)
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
                    .disabled(pin_idx + 1 >= ctx.pinned_items.len())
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
            let copy_clicked = if multi_count > 1 {
                ui.menu_item(format_args!("复制 ({multi_count} 项)"))
                    .icon(IconName::Copy)
                    .clicked()
            } else {
                ui.menu_item("复制").icon(IconName::Copy).clicked()
            };
            if copy_clicked {
                *action = Some(SidebarAction::CopyEntries {
                    paths: batch.clone(),
                    cut: false,
                });
            }
            let cut_clicked = if multi_count > 1 {
                ui.menu_item(format_args!("剪切 ({multi_count} 项)"))
                    .icon(IconName::Scissors)
                    .clicked()
            } else {
                ui.menu_item("剪切").icon(IconName::Scissors).clicked()
            };
            if cut_clicked {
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
                    in_pinned: ctx.in_pinned_section,
                });
            }
        }

        ui.menu_separator();

        if ui.menu_item("复制路径").icon(IconName::Link).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: dir_path.display().to_string(),
                label: "已复制完整路径",
            });
        }
        if ui.menu_item("复制相对路径").icon(IconName::Copy).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: ctx.relative_display(dir_path),
                label: "已复制相对路径",
            });
        }
        if ui.menu_item("复制文件名").icon(IconName::FileText).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: path_name_cow(dir_path).into_owned(),
                label: "已复制名称",
            });
        }

        let folder_plugin_actions = ctx
            .plugin_manager
            .actions_for_target_arc(ActionTarget::Folder);
        if let Some(inv) = show_plugin_menu_items(
            ui,
            ActionTarget::Folder,
            &folder_plugin_actions,
            false,
            true,
        ) {
            *action = Some(SidebarAction::RunFolderPluginAction {
                path: dir_buf.clone(),
                inv,
            });
        }

        if !batch.is_empty() {
            ui.menu_separator();
            let del_clicked = if multi_count > 1 {
                ui.menu_item(format_args!("删除 ({multi_count} 项)"))
                    .icon(IconName::Trash)
                    .danger()
                    .clicked()
            } else {
                ui.menu_item("删除")
                    .icon(IconName::Trash)
                    .danger()
                    .clicked()
            };
            if del_clicked {
                *action = Some(SidebarAction::PromptDelete { targets: batch });
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn render_file_context_menu(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    file_path: &Path,
    protected: bool,
    is_top_pinned: bool,
    ctx: &TreeRenderCtx<'_>,
    action: &mut Option<SidebarAction>,
    menu_open: &mut bool,
) {
    ui.context_menu(resp).children(|ui| {
        *menu_open = true;
        let file_buf = file_path.to_path_buf();
        let batch = ctx.mutable_batch_for(file_path);
        let multi_count = batch.len();
        let parent_dir = file_path.parent().or(ctx.ws_root);

        let is_http_file = file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("http"));
        let is_resp_file = file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("resp"));

        if ui.menu_item("打开").icon(IconName::FileOpen).clicked() {
            *action = Some(SidebarAction::OpenPath(file_buf.clone()));
        }
        if (is_http_file || is_resp_file)
            && ui
                .menu_item("保存为 Request")
                .icon(IconName::Send)
                .clicked()
        {
            *action = Some(SidebarAction::SendHttpFileToRepeater(file_buf.clone()));
        }
        if floatsuite_core::chat_store::is_chat_file(file_path)
            && ui
                .menu_item("以源码打开 (JSONL)")
                .icon(IconName::FileCode)
                .clicked()
        {
            *action = Some(SidebarAction::OpenPathAsSource(file_buf.clone()));
        }
        if ctx.ws_root.is_some() {
            let is_pinned = ctx.is_pinned(file_path);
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
                && ctx.pinned_items.len() > 1
                && let Some(pin_idx) = ctx.pinned_index(file_path)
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
                    .disabled(pin_idx + 1 >= ctx.pinned_items.len())
                    .clicked()
                {
                    *action = Some(SidebarAction::MovePinBy {
                        path: file_buf.clone(),
                        delta: 1,
                    });
                }
            }
        }
        if let Some(parent) = parent_dir {
            if ctx.is_in_repeater_dir(parent) {
                if ui
                    .menu_item("在此目录新建 Request (.http)")
                    .icon(IconName::Send)
                    .clicked()
                {
                    *action = Some(SidebarAction::PromptNewFile {
                        parent_dir: parent.to_path_buf(),
                        is_http: true,
                        in_pinned: ctx.in_pinned_section,
                    });
                }
                if ui
                    .menu_item("新建 WebSocket (.ws)")
                    .icon(IconName::Globe)
                    .clicked()
                {
                    *action = Some(SidebarAction::NewWsRepeater);
                }
            }
            if ui
                .menu_item("在此目录新建文件")
                .icon(IconName::FilePlus)
                .clicked()
            {
                *action = Some(SidebarAction::PromptNewFile {
                    parent_dir: parent.to_path_buf(),
                    is_http: false,
                    in_pinned: ctx.in_pinned_section,
                });
            }
            if ui
                .menu_item("在此目录新建文件夹")
                .icon(IconName::FolderPlus)
                .clicked()
            {
                *action = Some(SidebarAction::PromptNewFolder {
                    parent_dir: parent.to_path_buf(),
                    in_pinned: ctx.in_pinned_section,
                });
            }
        }
        ui.menu_separator();
        if ui
            .menu_item(reveal_in_file_manager_label())
            .icon(IconName::FolderOpen)
            .clicked()
        {
            *action = Some(SidebarAction::RevealInFileManager(file_buf.clone()));
        }
        if ui
            .menu_item("使用默认程序打开")
            .icon(IconName::ExternalLink)
            .clicked()
        {
            *action = Some(SidebarAction::OpenWithDefaultApp(file_buf.clone()));
        }
        if let Some(parent) = parent_dir
            && ui
                .menu_item("在终端中打开")
                .icon(IconName::Terminal)
                .clicked()
        {
            *action = Some(SidebarAction::OpenInTerminal(parent.to_path_buf()));
        }

        ui.menu_separator();

        if !batch.is_empty() {
            let copy_clicked = if multi_count > 1 {
                ui.menu_item(format_args!("复制 ({multi_count} 项)"))
                    .icon(IconName::Copy)
                    .clicked()
            } else {
                ui.menu_item("复制").icon(IconName::Copy).clicked()
            };
            if copy_clicked {
                *action = Some(SidebarAction::CopyEntries {
                    paths: batch.clone(),
                    cut: false,
                });
            }
            let cut_clicked = if multi_count > 1 {
                ui.menu_item(format_args!("剪切 ({multi_count} 项)"))
                    .icon(IconName::Scissors)
                    .clicked()
            } else {
                ui.menu_item("剪切").icon(IconName::Scissors).clicked()
            };
            if cut_clicked {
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
            *action = Some(SidebarAction::PasteInto {
                dest_dir: parent.to_path_buf(),
            });
        }
        if multi_count == 1
            && !protected
            && ui.menu_item("重命名").icon(IconName::Edit).clicked()
        {
            *action = Some(SidebarAction::PromptRename {
                target: file_buf.clone(),
                in_pinned: ctx.in_pinned_section,
            });
        }

        ui.menu_separator();

        if ui.menu_item("复制路径").icon(IconName::Link).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: file_path.display().to_string(),
                label: "已复制完整路径",
            });
        }
        if ui.menu_item("复制相对路径").icon(IconName::Copy).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: ctx.relative_display(file_path),
                label: "已复制相对路径",
            });
        }
        if ui.menu_item("复制文件名").icon(IconName::FileText).clicked() {
            *action = Some(SidebarAction::CopyPathText {
                text: path_name_cow(file_path).into_owned(),
                label: "已复制文件名",
            });
        }

        let base_file_actions = ctx
            .plugin_manager
            .actions_for_target_arc(ActionTarget::File);
        let mut file_plugin_actions = std::borrow::Cow::Borrowed(base_file_actions.as_ref());
        if is_http_file || is_resp_file {
            let http_target = if is_http_file {
                ActionTarget::HistoryRequest
            } else {
                ActionTarget::HistoryResponse
            };
            for act in ctx.plugin_manager.actions_for_target_arc(http_target).iter() {
                if !file_plugin_actions
                    .iter()
                    .any(|e| e.plugin_id == act.plugin_id && e.action_id == act.action_id)
                {
                    file_plugin_actions.to_mut().push(act.clone());
                }
            }
        }
        if let Some(inv) =
            show_plugin_menu_items(ui, ActionTarget::File, &file_plugin_actions, false, true)
        {
            *action = Some(SidebarAction::RunFilePluginAction {
                path: file_buf.clone(),
                inv,
            });
        }

        if !batch.is_empty() {
            ui.menu_separator();
            let del_clicked = if multi_count > 1 {
                ui.menu_item(format_args!("删除 ({multi_count} 项)"))
                    .icon(IconName::Trash)
                    .danger()
                    .clicked()
            } else {
                ui.menu_item("删除")
                    .icon(IconName::Trash)
                    .danger()
                    .clicked()
            };
            if del_clicked {
                *action = Some(SidebarAction::PromptDelete { targets: batch });
            }
        }
    });
}

fn reveal_in_file_manager_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "在访达中显示"
    } else if cfg!(target_os = "windows") {
        "在资源管理器中显示"
    } else {
        "在文件管理器中显示"
    }
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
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
    if name.eq_ignore_ascii_case("cargo.toml")
        || name.eq_ignore_ascii_case("package.json")
        || name.eq_ignore_ascii_case("pnpm-workspace.yaml")
    {
        return IconName::FilePackage;
    }
    if starts_with_ignore_ascii_case(name, "readme") {
        return IconName::FileInfo;
    }
    if starts_with_ignore_ascii_case(name, "license") {
        return IconName::FileLicense;
    }
    if starts_with_ignore_ascii_case(name, ".git") {
        return IconName::FileGit;
    }
    if name.eq_ignore_ascii_case("dockerfile")
        || starts_with_ignore_ascii_case(name, "docker-compose")
    {
        return IconName::FileDocker;
    }

    let mut ext_buf = [0u8; 16];
    let ext_lower: Option<&str> = path.extension().and_then(|e| e.to_str()).and_then(|e| {
        let bytes = e.as_bytes();
        if bytes.len() > ext_buf.len() {
            return None;
        }
        for (dst, &b) in ext_buf.iter_mut().zip(bytes) {
            *dst = b.to_ascii_lowercase();
        }
        std::str::from_utf8(&ext_buf[..bytes.len()]).ok()
    });

    match ext_lower {
        Some("http") => IconName::Send,
        Some("ws") => IconName::Globe,
        Some("chat") => IconName::MessageSquare,
        Some("flow") => IconName::History,
        Some("db" | "sqlite" | "sqlite3") => IconName::Database,
        Some("proxy") => IconName::Zap,
        Some("browser") => IconName::FileCode,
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

#[allow(clippy::too_many_arguments)]
fn icon_for_dir(
    dir_path: &Path,
    global_root: &Path,
    chat_dir: Option<&Path>,
    conf_dir: Option<&Path>,
    data_dir: Option<&Path>,
    site_dir: Option<&Path>,
    renderable_kind: Option<RenderableDirKind>,
    is_symlink: bool,
) -> IconName {
    if dir_path == global_root {
        IconName::Globe
    } else if chat_dir == Some(dir_path) {
        IconName::MessageSquare
    } else if conf_dir == Some(dir_path) {
        IconName::Settings
    } else if data_dir == Some(dir_path) {
        IconName::Database
    } else if site_dir == Some(dir_path)
        || (site_dir.is_some_and(|sd| dir_path.parent() == Some(sd)))
    {
        IconName::Globe
    } else if is_symlink && renderable_kind == Some(RenderableDirKind::PluginBundle) {
        IconName::Link
    } else {
        renderable_kind
            .map(renderable_dir_icon)
            .unwrap_or(IconName::Folder)
    }
}

fn collect_dir_paths_recursive(node: &FileTreeNode, out: &mut Vec<PathBuf>) {
    if !node.is_dir {
        return;
    }
    out.push(node.path.clone());
    for child in &node.children {
        if child.is_dir {
            collect_dir_paths_recursive(child, out);
        }
    }
}

fn count_visible_nodes(nodes: &[FileTreeNode], expanded: &BTreeSet<PathBuf>) -> usize {
    let mut count = 0usize;
    for node in nodes {
        count += 1;
        if node.is_dir && expanded.contains(&node.path) {
            count += count_visible_nodes(&node.children, expanded);
        }
    }
    count
}

fn count_visible_cached_pinned(
    pinned_targets: &[CachedPinnedTarget],
    floatsuite_tree: &[FileTreeNode],
    global_tree: &[FileTreeNode],
    file_tree: &[FileTreeNode],
    expanded: &BTreeSet<PathBuf>,
) -> usize {
    let mut count = 0usize;
    for target in pinned_targets {
        let node = match target {
            CachedPinnedTarget::TreePath { root, indices } => {
                let slice = match root {
                    TreeRootKind::Floatsuite => floatsuite_tree,
                    TreeRootKind::Global => global_tree,
                    TreeRootKind::Workspace => file_tree,
                };
                match get_node_by_indices(slice, indices) {
                    Some(n) => n,
                    None => continue,
                }
            }
            CachedPinnedTarget::Fallback(n) => n,
        };
        count += 1;
        if node.is_dir && expanded.contains(&node.path) {
            count += count_visible_nodes(&node.children, expanded);
        }
    }
    count
}

/// Computes generous dynamic height caps `(pinned_max_h, global_max_h)` for the top Pinned
/// section and bottom `~/.floatsuite` dock so expanding either section pushes its divider
/// smoothly across available sidebar height instead of hitting a tiny fixed 220/260px ceiling,
/// while still preserving a minimum breathing slice (`~96pt`) for the middle workspace tree.
fn compute_sidebar_section_caps(
    win_h: f32,
    pinned_visible_rows: usize,
    global_visible_rows: usize,
    global_expanded: bool,
) -> (f32, f32) {
    const CHROME_H: f32 = 96.0;
    const MIN_MAIN_H: f32 = 96.0;
    const COLLAPSED_GLOBAL_H: f32 = 36.0;
    const ROW_H: f32 = 28.0;

    let body_h = (win_h - CHROME_H).max(320.0);
    if !global_expanded {
        let pinned_cap = (body_h - MIN_MAIN_H - COLLAPSED_GLOBAL_H).max(240.0);
        return (pinned_cap, COLLAPSED_GLOBAL_H);
    }

    let flex_budget = (body_h - MIN_MAIN_H).max(260.0);
    let pinned_desired = if pinned_visible_rows == 0 {
        0.0
    } else {
        pinned_visible_rows as f32 * ROW_H + 40.0
    };
    let global_desired = if global_visible_rows == 0 {
        COLLAPSED_GLOBAL_H
    } else {
        global_visible_rows as f32 * ROW_H + 20.0
    };

    if pinned_desired + global_desired <= flex_budget {
        let pinned_cap = (flex_budget - global_desired).max(120.0);
        let global_cap = (flex_budget - pinned_desired).max(160.0);
        return (pinned_cap, global_cap);
    }

    let half = flex_budget * 0.5;
    if pinned_desired <= half {
        (
            pinned_desired.max(96.0),
            (flex_budget - pinned_desired).max(160.0),
        )
    } else if global_desired <= half {
        (
            (flex_budget - global_desired).max(160.0),
            global_desired.max(96.0),
        )
    } else {
        (half.max(140.0), half.max(140.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_section_caps_expand_generously_and_balance_when_both_overflow() {
        // Pinned expanded while global is collapsed: divider pushes far past old 260pt ceiling.
        let (p_cap, _) = compute_sidebar_section_caps(860.0, 14, 0, false);
        assert!(
            p_cap > 550.0,
            "pinned cap should let divider push generously down, got {p_cap}"
        );

        // Global expanded deeply while pinned stays compact (3 rows): global gets unused budget
        // and pushes far past old 220pt ceiling.
        let (p_cap2, g_cap2) = compute_sidebar_section_caps(860.0, 3, 24, true);
        assert!(p_cap2 >= 120.0);
        assert!(
            g_cap2 > 480.0,
            "global cap should absorb unused pinned budget and push far past 220pt, got {g_cap2}"
        );

        // Both pinned and global overflow heavily -> split fairly 50/50 while reserving middle tree.
        let (p_both, g_both) = compute_sidebar_section_caps(860.0, 30, 30, true);
        assert!((p_both - g_both).abs() < 1.0);
        assert!(p_both > 300.0 && p_both + g_both <= 860.0 - 96.0 - 90.0);
    }

    #[test]
    fn dot_floatsuite_data_dir_renders_with_database_icon() {
        let global_root = Path::new("/home/user/.floatsuite");
        let chat_dir = Path::new("/ws/.floatsuite/chat");
        let conf_dir = Path::new("/ws/.floatsuite/conf");
        let data_dir = Path::new("/ws/.floatsuite/data");
        let site_dir = Path::new("/ws/.floatsuite/site");
        let other_dir = Path::new("/ws/.floatsuite/requests");

        assert_eq!(
            icon_for_dir(
                data_dir,
                global_root,
                Some(chat_dir),
                Some(conf_dir),
                Some(data_dir),
                Some(site_dir),
                None,
                false
            ),
            IconName::Database
        );
        assert_eq!(
            icon_for_dir(
                conf_dir,
                global_root,
                Some(chat_dir),
                Some(conf_dir),
                Some(data_dir),
                Some(site_dir),
                None,
                false
            ),
            IconName::Settings
        );
        assert_eq!(
            icon_for_dir(
                chat_dir,
                global_root,
                Some(chat_dir),
                Some(conf_dir),
                Some(data_dir),
                Some(site_dir),
                None,
                false
            ),
            IconName::MessageSquare
        );
        assert_eq!(
            icon_for_dir(
                site_dir,
                global_root,
                Some(chat_dir),
                Some(conf_dir),
                Some(data_dir),
                Some(site_dir),
                Some(RenderableDirKind::SiteRoot),
                false
            ),
            IconName::Globe
        );
        assert_eq!(
            icon_for_dir(
                other_dir,
                global_root,
                Some(chat_dir),
                Some(conf_dir),
                Some(data_dir),
                Some(site_dir),
                None,
                false
            ),
            IconName::Folder
        );
    }

    #[test]
    fn cached_pinned_path_resolution_and_visible_counts_match_tree_walks() {
        let mk_file = |name: &str, path: &str| FileTreeNode {
            name: name.to_owned(),
            path: PathBuf::from(path),
            is_dir: false,
            is_http_file: name.ends_with(".http"),
            is_symlink: false,
            children: Vec::new(),
        };
        let fs_tree = vec![FileTreeNode {
            name: ".floatsuite".to_owned(),
            path: PathBuf::from("/ws/.floatsuite"),
            is_dir: true,
            is_http_file: false,
            is_symlink: false,
            children: vec![
                mk_file("history.flow", "/ws/.floatsuite/history.flow"),
                FileTreeNode {
                    name: "requests".to_owned(),
                    path: PathBuf::from("/ws/.floatsuite/requests"),
                    is_dir: true,
                    is_http_file: false,
                    is_symlink: false,
                    children: vec![
                        mk_file("a.http", "/ws/.floatsuite/requests/a.http"),
                        mk_file("b.http", "/ws/.floatsuite/requests/b.http"),
                    ],
                },
            ],
        }];
        let global_tree = vec![FileTreeNode {
            name: ".floatsuite".to_owned(),
            path: PathBuf::from("/home/.floatsuite"),
            is_dir: true,
            is_http_file: false,
            is_symlink: false,
            children: vec![mk_file("ai.toml", "/home/.floatsuite/ai.toml")],
        }];
        let file_tree = vec![mk_file("README.md", "/ws/README.md")];
        let ws_fs = Some(Path::new("/ws/.floatsuite"));
        let global_root = Path::new("/home/.floatsuite");

        let req_path = Path::new("/ws/.floatsuite/requests");
        let (root, indices) = find_node_path_in_all_trees(
            &fs_tree,
            &global_tree,
            &file_tree,
            ws_fs,
            global_root,
            req_path,
        )
        .expect("should resolve requests dir");
        assert!(matches!(root, TreeRootKind::Floatsuite));
        assert_eq!(indices, vec![0, 1]);

        let targets = vec![
            CachedPinnedTarget::TreePath { root, indices },
            CachedPinnedTarget::Fallback(mk_file("missing.http", "/ws/missing.http")),
        ];
        let resolved = resolve_cached_pinned_node(
            &targets[0],
            req_path,
            &fs_tree,
            &global_tree,
            &file_tree,
            ws_fs,
            global_root,
        )
        .expect("should resolve via cached index path");
        assert_eq!(resolved.path, req_path);

        let mut expanded = BTreeSet::new();
        assert_eq!(
            count_visible_cached_pinned(&targets, &fs_tree, &global_tree, &file_tree, &expanded),
            2
        );
        expanded.insert(req_path.to_path_buf());
        assert_eq!(
            count_visible_cached_pinned(&targets, &fs_tree, &global_tree, &file_tree, &expanded),
            4
        );
    }
}
