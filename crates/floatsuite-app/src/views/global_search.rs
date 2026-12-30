//! Winc-style unified multi-source Global Search & Replace panel (`SidebarMode::Search`).
//!
//! Searches across:
//! - Workspace text files (+ optional `~/.floatsuite` global config/plugins)
//! - `history.flow` captured HTTP traffic (via FTS5 trigram index)
//! - `stream.proxy` live intercept queue
//! - `data.db` SQLite tables (plugin records / custom plugin tables)
//! - Loaded Plugins (metadata, recent logs, and optional `onSearch(query, ctx)` hook)
//!
//! Renders framelessly directly on `sb_bg` (zero grey bars) with a virtualized collapsible
//! result list (`ui.list`) and file-only `ui.alert_dialog` Replace All safety.

use std::hash::Hasher as _;
use std::path::PathBuf;
use std::sync::Arc;

use cpui::accesskit::Role;
use cpui::{Color, IconName, Sizing, Ui};
use floatsuite_core::storage::HistorySearchSection;

use crate::state::{FloatSuiteApp, GlobalSearchScope};
use crate::views::find_bar::show_search_toggle_pill;
use crate::views::sidebar::icon_for_file;
use crate::views::{
    chrome_icon, path_name_cow, show_quiet_empty, with_chrome_icons, with_toolbar_controls,
};

const GROUP_HISTORY: &str = "mod:history";
const GROUP_PROXY: &str = "mod:proxy";
const GROUP_SQLITE: &str = "mod:sqlite";
const GROUP_PLUGINS: &str = "mod:plugins";
const MAX_PREVIEW_BEFORE_CHARS: usize = 16;

#[derive(Clone, Copy)]
enum FlatSearchRow {
    ModuleHeader {
        key: &'static str,
        icon: IconName,
        title: &'static str,
        count: usize,
    },
    HistoryHit(usize),
    ProxyHit(usize),
    SqliteHit(usize),
    PluginHit(usize),
    FileHeader(usize),
    MatchLine(usize, usize),
}

type FlatRowsCacheKey = (
    u64,
    GlobalSearchScope,
    (usize, usize, usize, usize, usize, usize),
    u64,
    u64,
);

#[derive(Default)]
struct FlatRowsCache {
    key: Option<FlatRowsCacheKey>,
    collapsed_rev: u64,
    rows: Arc<Vec<FlatSearchRow>>,
}

#[inline]
fn hash_val<T: std::hash::Hash>(val: &T) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    val.hash(&mut h);
    h.finish()
}

fn collapsed_signature(app: &FloatSuiteApp) -> u64 {
    let mut acc: u64 = ((app.global_search.collapsed_files.len() as u64) << 16)
        ^ (app.global_search.collapsed_groups.len() as u64);
    for g in &app.global_search.collapsed_groups {
        acc ^= hash_val(g).rotate_left(7);
    }
    for f in &app.global_search.collapsed_files {
        acc ^= hash_val(f).rotate_left(19);
    }
    acc
}

/// Safely slices `preview` around `range` on UTF-8 char boundaries and truncates overly long
/// leading context so the highlighted match is always visible inside narrow sidebar rows.
fn slice_highlight_window(
    preview: &str,
    range: std::ops::Range<usize>,
) -> (bool, &str, &str, &str) {
    let len = preview.len();
    let mut hl_s = range.start.min(len);
    while hl_s > 0 && !preview.is_char_boundary(hl_s) {
        hl_s -= 1;
    }
    let mut hl_e = range.end.clamp(hl_s, len);
    while hl_e < len && !preview.is_char_boundary(hl_e) {
        hl_e += 1;
    }
    let raw_before = &preview[..hl_s];
    let matched = &preview[hl_s..hl_e];
    let after = &preview[hl_e..];

    let (truncated_before, before) =
        if let Some((cut, _)) = raw_before.char_indices().rev().nth(MAX_PREVIEW_BEFORE_CHARS) {
            // `nth(MAX_PREVIEW_BEFORE_CHARS)` exists => strictly more than MAX_PREVIEW_BEFORE_CHARS chars.
            let next_start = raw_before[cut..]
                .char_indices()
                .nth(1)
                .map_or(raw_before.len(), |(off, _)| cut + off);
            (true, &raw_before[next_start..])
        } else {
            (false, raw_before)
        };

    (truncated_before, before, matched, after)
}

fn format_replace_preview_token(s: &str, max_chars: usize) -> String {
    if s.is_empty() {
        return "(空)".to_owned();
    }
    let count = s.chars().count();
    if count <= max_chars {
        format!("「{s}」")
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("「{head}…」")
    }
}

enum GlobalSearchAction {
    ToggleFile(PathBuf),
    ToggleGroup(&'static str),
    JumpToFile {
        path: PathBuf,
        line: usize,
        byte_range: std::ops::Range<usize>,
    },
    JumpToHistory(usize),
    JumpToProxy(usize),
    JumpToSqlite(usize),
    JumpToPlugin(usize),
    SetScope(GlobalSearchScope),
    Refresh,
    Clear,
    ToggleCollapseAll,
    ScheduleSearch { immediate: bool },
    OpenReplaceConfirm,
    ConfirmReplaceAll,
}

/// Renders the Unified Multi-Source Global Search panel inside the left floating sidebar card.
pub fn show_global_search(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    if app.workspace.is_none() {
        ui.column().fill().min_w(0).px(10).pt(2).pb(8).gap(6).children(|ui| {
            ui.row().w_fill().h(26).gap(2).items_center().children(|ui| {
                ui.text("搜索").text_size(12.0).muted();
            });
            ui.separator();
            ui.column().fill().center().children(|ui| {
                show_quiet_empty(ui, IconName::Search, "打开工作区后即可使用全局搜索");
            });
        });
        return;
    }

    let ws_history_db = app.workspace.as_ref().map(|ws| ws.history_db_path());
    let mut action: Option<GlobalSearchAction> = None;

    let has_any_results = app.global_search.has_any_results();
    let all_collapsed = has_any_results
        && app
            .global_search
            .results
            .iter()
            .all(|f| app.global_search.collapsed_files.contains(&f.path))
        && (app.global_search.history_hits.is_empty()
            || app.global_search.collapsed_groups.contains(GROUP_HISTORY))
        && (app.global_search.proxy_hits.is_empty()
            || app.global_search.collapsed_groups.contains(GROUP_PROXY))
        && (app.global_search.sqlite_hits.is_empty()
            || app.global_search.collapsed_groups.contains(GROUP_SQLITE))
        && (app.global_search.plugin_hits.is_empty()
            || app.global_search.collapsed_groups.contains(GROUP_PLUGINS));
    let filters_active = !app.global_search.include_glob.trim().is_empty()
        || !app.global_search.exclude_glob.trim().is_empty()
        || app.global_search.include_ignored
        || app.global_search.include_global;

    let sidebar_w = ui.available_width();
    let narrow_sidebar = sidebar_w < 230.0;
    let subrow_indent = if narrow_sidebar { 0.0 } else { 24.0 };

    ui.column().fill().min_w(0).px(10).pt(2).pb(8).gap(6).children(|ui| {
        // Frameless header row: title + quick actions (directly on `sb_bg`, zero grey bar).
        ui.row().w_fill().h(26).gap(2).items_center().children(|ui| {
            ui.text("搜索").text_size(12.0).muted();
            ui.spacer();
            with_chrome_icons(ui, |ui| {
                if ui
                    .button("重新搜索")
                    .icon(IconName::Refresh)
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("重新搜索")
                    .tooltip("重新搜索")
                    .clicked()
                {
                    action = Some(GlobalSearchAction::Refresh);
                }
                if ui
                    .button("折叠或展开全部")
                    .icon(if all_collapsed {
                        IconName::Expand
                    } else {
                        IconName::CollapseDown
                    })
                    .icon_only()
                    .small()
                    .ghost()
                    .disabled(!has_any_results)
                    .aria_label("折叠或展开全部搜索结果")
                    .tooltip(if all_collapsed {
                        "展开全部分组"
                    } else {
                        "折叠全部分组"
                    })
                    .clicked()
                {
                    action = Some(GlobalSearchAction::ToggleCollapseAll);
                }
                if ui
                    .button("清空搜索")
                    .icon(IconName::Close)
                    .icon_only()
                    .small()
                    .ghost()
                    .disabled(app.global_search.query.is_empty() && !has_any_results)
                    .aria_label("清空全局搜索")
                    .tooltip("清空搜索结果")
                    .clicked()
                {
                    action = Some(GlobalSearchAction::Clear);
                }
                let mut filter_t = ui.theme();
                if app.global_search.filters_open || filters_active {
                    filter_t.foreground = t.accent;
                }
                ui.with_theme(filter_t, |ui| {
                    if ui
                        .button("筛选文件")
                        .icon(IconName::Filter)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label("切换文件筛选")
                        .tooltip("包含 / 排除文件与全局范围筛选")
                        .clicked()
                    {
                        app.global_search.filters_open = !app.global_search.filters_open;
                    }
                });
            });
        });

        // Search input row: [▸/▾] [Query input]
        ui.row().w_fill().min_w(0).gap(4).items_center().children(|ui| {
            let mut chev_t = t;
            chev_t.control_height_sm = 22.0;
            chev_t.foreground = chrome_icon(is_dark);
            if ui.with_theme(chev_t, |ui| {
                ui.button("展开全局替换")
                    .icon(if app.global_search.replace_open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("展开或收起全局替换")
                    .tooltip("展开或收起全局替换")
                    .clicked()
            }) {
                app.global_search.replace_open = !app.global_search.replace_open;
            }

            let q_resp = ui.row().w_fill().min_w(0).children(|ui| {
                ui.text_input(&mut app.global_search.query)
                    .placeholder("搜索文件、History、Proxy、数据与插件")
                    .small()
                    .w_fill()
                    .aria_label("全局搜索")
                    .response()
            });
            if app.global_search.pending_focus_query {
                app.global_search.pending_focus_query = false;
                ui.focus(&q_resp);
                if !app.global_search.query.is_empty() {
                    ui.select_text(&q_resp, 0..app.global_search.query.len());
                }
            }
            if q_resp.changed() {
                action = Some(GlobalSearchAction::ScheduleSearch { immediate: false });
            }
            if q_resp.submitted() {
                action = Some(GlobalSearchAction::ScheduleSearch { immediate: true });
            }
        });

        // Compact search option pills row (`[Aa] [ab] [.*]`)
        ui.row()
            .w_fill()
            .min_w(0)
            .pl(subrow_indent)
            .gap(4)
            .items_center()
            .children(|ui| {
            if show_search_toggle_pill(
                ui,
                &mut app.global_search.case_sensitive,
                "Aa",
                "全局搜索区分大小写",
                "区分大小写",
            ) {
                action = Some(GlobalSearchAction::ScheduleSearch { immediate: true });
            }
            if show_search_toggle_pill(
                ui,
                &mut app.global_search.whole_word,
                "ab",
                "全局搜索全字匹配",
                "全字匹配",
            ) {
                action = Some(GlobalSearchAction::ScheduleSearch { immediate: true });
            }
            if show_search_toggle_pill(
                ui,
                &mut app.global_search.regex,
                ".*",
                "全局搜索正则表达式",
                "使用正则表达式",
            ) {
                action = Some(GlobalSearchAction::ScheduleSearch { immediate: true });
            }
            ui.spacer();
            if app.global_search.running {
                ui.spinner();
            }
        });

        // Frameless multi-source scope selector chips (directly on `sb_bg`, zero grey bar)
        let active_scope = app.global_search.scope;
        let chip_hover_bg = if is_dark {
            Color::hex(0x283040)
        } else {
            Color::hex(0xeff2f8)
        };
        let chip_active_bg = t.accent.alpha(if is_dark { 0.18 } else { 0.11 });
        ui.flow().w_fill().gap(3).children(|ui| {
            for (scope_val, label) in GlobalSearchScope::ALL_OPTIONS {
                let is_active = active_scope == scope_val;
                let mut chip_t = t;
                chip_t.control_height_sm = 20.0;
                chip_t.font_size_sm = 11.0;
                if is_active {
                    chip_t.foreground = t.accent;
                } else {
                    chip_t.foreground = t.muted_foreground;
                }
                let clicked = ui.with_theme(chip_t, |ui| {
                    ui.row()
                        .rounded(5)
                        .bg(if is_active {
                            chip_active_bg
                        } else {
                            t.background.alpha(0.0)
                        })
                        .hover(|s| {
                            s.bg(if is_active {
                                chip_active_bg
                            } else {
                                chip_hover_bg
                            })
                        })
                        .children(|ui| {
                            ui.button(label)
                                .small()
                                .ghost()
                                .aria_label(format_args!("搜索范围 {label}"))
                                .clicked()
                        })
                });
                if clicked {
                    action = Some(GlobalSearchAction::SetScope(scope_val));
                }
            }
        });

        // Collapsible Replace row (strictly targets editable workspace files)
        if app.global_search.replace_open {
            ui.row()
                .w_fill()
                .min_w(0)
                .pl(subrow_indent)
                .gap(4)
                .items_center()
                .children(|ui| {
                let rep_resp = ui.row().w_fill().min_w(0).children(|ui| {
                    ui.text_input(&mut app.global_search.replace)
                        .placeholder("替换文件中的匹配项")
                        .small()
                        .w_fill()
                        .aria_label("全局替换")
                        .response()
                });
                if app.global_search.pending_focus_replace {
                    app.global_search.pending_focus_replace = false;
                    ui.focus(&rep_resp);
                }
                let can_replace =
                    !app.global_search.running && !app.global_search.results.is_empty();
                if rep_resp.submitted() && can_replace {
                    action = Some(GlobalSearchAction::OpenReplaceConfirm);
                }
                if ui
                    .button("全部替换")
                    .small()
                    .outline()
                    .disabled(!can_replace)
                    .aria_label("全局全部替换")
                    .tooltip("仅替换可编辑工作区文件中的匹配项（不影响 History / Proxy / 数据库）")
                    .clicked()
                {
                    action = Some(GlobalSearchAction::OpenReplaceConfirm);
                }
            });
        }

        // Collapsible Include / Exclude glob, `.gitignore`, and `~/.floatsuite` filters
        if app.global_search.filters_open {
            ui.column()
                .w_fill()
                .min_w(0)
                .pl(subrow_indent)
                .gap(4)
                .children(|ui| {
                let inc = ui
                    .text_input(&mut app.global_search.include_glob)
                    .placeholder("包含文件（如 *.rs, *.js, *.chat）")
                    .small()
                    .w_fill()
                    .aria_label("包含文件")
                    .response();
                if inc.changed() {
                    action = Some(GlobalSearchAction::ScheduleSearch { immediate: false });
                }
                if inc.submitted() {
                    action = Some(GlobalSearchAction::ScheduleSearch { immediate: true });
                }

                let exc = ui
                    .text_input(&mut app.global_search.exclude_glob)
                    .placeholder("排除文件（如 dist/**）")
                    .small()
                    .w_fill()
                    .aria_label("排除文件")
                    .response();
                if exc.changed() {
                    action = Some(GlobalSearchAction::ScheduleSearch { immediate: false });
                }
                if exc.submitted() {
                    action = Some(GlobalSearchAction::ScheduleSearch { immediate: true });
                }

                with_toolbar_controls(ui, |ui| {
                    ui.flow().w_fill().gap(8).children(|ui| {
                        if ui
                            .checkbox(&mut app.global_search.include_ignored, "含忽略文件")
                            .aria_label("含忽略文件")
                            .changed()
                        {
                            action = Some(GlobalSearchAction::ScheduleSearch { immediate: true });
                        }
                        if ui
                            .checkbox(&mut app.global_search.include_global, "含 ~/.floatsuite")
                            .aria_label("含全局目录")
                            .changed()
                        {
                            action = Some(GlobalSearchAction::ScheduleSearch { immediate: true });
                        }
                    });
                });
            });
        }

        // Summary / status line
        ui.row()
            .w_fill()
            .min_w(0)
            .px(2)
            .items_center()
            .overflow_hidden()
            .children(|ui| {
            if let Some(err) = &app.global_search.error {
                ui.text(format_args!("{err}"))
                    .text_size(11.5)
                    .text_color(t.danger)
                    .truncate();
            } else if app.global_search.running {
                let found = app.global_search.total_all_matches();
                ui.text(format_args!(
                    "正在搜索… 已扫描 {} 个文件，已命中 {found} 条",
                    app.global_search.scanned_files
                ))
                .text_size(11.5)
                .muted()
                .tabular_nums(true)
                .truncate();
            } else if app.global_search.query.is_empty() {
                ui.text("输入关键词搜索整个工作区与各模块")
                    .text_size(11.5)
                    .muted()
                    .truncate();
            } else if !has_any_results {
                ui.text("未找到匹配结果").text_size(11.5).muted().truncate();
            } else {
                let total = app.global_search.total_all_matches();
                let files = app.global_search.results.len();
                let mod_hits = app.global_search.history_hits.len()
                    + app.global_search.proxy_hits.len()
                    + app.global_search.sqlite_hits.len()
                    + app.global_search.plugin_hits.len();
                let suffix = if app.global_search.truncated {
                    "（已达上限）"
                } else {
                    ""
                };
                if mod_hits > 0 && files > 0 {
                    ui.text(format_args!(
                        "共 {total} 条（{files} 个文件 + {mod_hits} 条模块记录）{suffix}"
                    ))
                    .text_size(11.5)
                    .muted()
                    .tabular_nums(true)
                    .truncate();
                } else if mod_hits > 0 {
                    ui.text(format_args!("模块中共有 {mod_hits} 个结果{suffix}"))
                        .text_size(11.5)
                        .muted()
                        .tabular_nums(true)
                        .truncate();
                } else {
                    ui.text(format_args!("{files} 个文件中有 {total} 个结果{suffix}"))
                        .text_size(11.5)
                        .muted()
                        .tabular_nums(true)
                        .truncate();
                }
            }
        });

        ui.separator();

        // Cache flattened grouped module + file rows in `ui.local_mut` so scroll/hover frames
        // never rebuild thousands of rows.
        let counts = (
            app.global_search.results.len(),
            app.global_search.total_matches,
            app.global_search.history_hits.len(),
            app.global_search.proxy_hits.len(),
            app.global_search.sqlite_hits.len(),
            app.global_search.plugin_hits.len(),
        );
        let collapsed_sig = collapsed_signature(app);
        let flat_rows: Arc<Vec<FlatSearchRow>> = ui.local_mut(
            ("global_search_flat_rows", 0u8),
            FlatRowsCache::default,
            |cache| {
                let cache_key: FlatRowsCacheKey = (
                    app.global_search.active_search_id,
                    app.global_search.scope,
                    counts,
                    cache.collapsed_rev,
                    collapsed_sig,
                );
                if cache.key != Some(cache_key) {
                    let mut rows: Vec<FlatSearchRow> = Vec::with_capacity(
                        app.global_search.results.len()
                            + app.global_search.total_all_matches().min(4096)
                            + 8,
                    );
                    if !app.global_search.proxy_hits.is_empty() {
                        rows.push(FlatSearchRow::ModuleHeader {
                            key: GROUP_PROXY,
                            icon: IconName::Zap,
                            title: "Proxy 拦截队列",
                            count: app.global_search.proxy_hits.len(),
                        });
                        if !app.global_search.collapsed_groups.contains(GROUP_PROXY) {
                            for i in 0..app.global_search.proxy_hits.len() {
                                rows.push(FlatSearchRow::ProxyHit(i));
                            }
                        }
                    }
                    if !app.global_search.history_hits.is_empty() {
                        rows.push(FlatSearchRow::ModuleHeader {
                            key: GROUP_HISTORY,
                            icon: IconName::History,
                            title: "History 抓包历史",
                            count: app.global_search.history_hits.len(),
                        });
                        if !app.global_search.collapsed_groups.contains(GROUP_HISTORY) {
                            for i in 0..app.global_search.history_hits.len() {
                                rows.push(FlatSearchRow::HistoryHit(i));
                            }
                        }
                    }
                    if !app.global_search.sqlite_hits.is_empty() {
                        rows.push(FlatSearchRow::ModuleHeader {
                            key: GROUP_SQLITE,
                            icon: IconName::Database,
                            title: "SQLite 数据库",
                            count: app.global_search.sqlite_hits.len(),
                        });
                        if !app.global_search.collapsed_groups.contains(GROUP_SQLITE) {
                            for i in 0..app.global_search.sqlite_hits.len() {
                                rows.push(FlatSearchRow::SqliteHit(i));
                            }
                        }
                    }
                    if !app.global_search.plugin_hits.is_empty() {
                        rows.push(FlatSearchRow::ModuleHeader {
                            key: GROUP_PLUGINS,
                            icon: IconName::Plug,
                            title: "插件与扩展结果",
                            count: app.global_search.plugin_hits.len(),
                        });
                        if !app.global_search.collapsed_groups.contains(GROUP_PLUGINS) {
                            for i in 0..app.global_search.plugin_hits.len() {
                                rows.push(FlatSearchRow::PluginHit(i));
                            }
                        }
                    }
                    for (fi, file_res) in app.global_search.results.iter().enumerate() {
                        rows.push(FlatSearchRow::FileHeader(fi));
                        if !app.global_search.collapsed_files.contains(&file_res.path) {
                            for mi in 0..file_res.matches.len() {
                                rows.push(FlatSearchRow::MatchLine(fi, mi));
                            }
                        }
                    }
                    cache.key = Some(cache_key);
                    cache.rows = Arc::new(rows);
                }
                Arc::clone(&cache.rows)
            },
        );

        let match_hl_bg = if is_dark {
            Color::hex(0xe8b34a).alpha(0.28)
        } else {
            Color::hex(0xf5c542).alpha(0.36)
        };
        let badge_bg = if is_dark {
            Color::hex(0x2d3545)
        } else {
            Color::hex(0xe6ebf3)
        };
        let row_hover_bg = if is_dark {
            Color::hex(0x262d3b)
        } else {
            Color::hex(0xedf1f7)
        };

        if !flat_rows.is_empty() {
            ui.list(flat_rows.len())
                .row_height(24.0)
                .fill()
                .scrollbar_gutter()
                .show(|ui, idx| match flat_rows[idx] {
                    FlatSearchRow::ModuleHeader {
                        key,
                        icon,
                        title,
                        count,
                    } => {
                        let collapsed = app.global_search.collapsed_groups.contains(key);
                        ui.key(("gs_mod", key), |ui| {
                            let (_, row_resp) = ui
                                .row()
                                .w_fill()
                                .min_w(0)
                                .h(24)
                                .px(4)
                                .gap(4)
                                .items_center()
                                .rounded(5)
                                .overflow_hidden()
                                .hover(|s| s.bg(row_hover_bg))
                                .children_with_response(|ui| {
                                    ui.icon(if collapsed {
                                        IconName::ChevronRight
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .size(12)
                                    .text_color(chrome_icon(is_dark));
                                    ui.icon(icon).size(13).text_color(t.accent);
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .items_center()
                                        .overflow_hidden()
                                        .children(|ui| {
                                            ui.text(title).text_size(12.0).truncate();
                                        });
                                    ui.row()
                                        .px(5)
                                        .h(16)
                                        .center()
                                        .rounded_full()
                                        .bg(badge_bg)
                                        .children(|ui| {
                                            ui.text(format_args!("{count}"))
                                                .text_size(10.5)
                                                .muted()
                                                .tabular_nums(true);
                                        });
                                });
                            if row_resp.clicked() {
                                action = Some(GlobalSearchAction::ToggleGroup(key));
                            }
                        });
                    }
                    FlatSearchRow::HistoryHit(hi) => {
                        let hit = &app.global_search.history_hits[hi];
                        let sec_tag = match hit.section {
                            HistorySearchSection::Meta => "URL",
                            HistorySearchSection::Request => "Req",
                            HistorySearchSection::Response => "Res",
                        };
                        let label_prefix = format!("#{} {}", hit.id, sec_tag);
                        let aria = format!(
                            "History #{} {} {}{} {}",
                            hit.id, hit.method, hit.host, hit.path, hit.preview
                        );
                        if show_snippet_hit_row(
                            ui,
                            ("gs_hist", hit.id, hi),
                            &label_prefix,
                            &hit.preview,
                            hit.highlight.clone(),
                            &aria,
                            match_hl_bg,
                            row_hover_bg,
                        ) {
                            action = Some(GlobalSearchAction::JumpToHistory(hi));
                        }
                    }
                    FlatSearchRow::ProxyHit(pi) => {
                        let hit = &app.global_search.proxy_hits[pi];
                        let tag = if hit.is_response { "Res" } else { "Req" };
                        let label_prefix = format!("#{} {tag}", hit.id);
                        let aria = format!("Proxy {} {}", hit.target_label, hit.preview);
                        if show_snippet_hit_row(
                            ui,
                            ("gs_proxy", hit.id, pi),
                            &label_prefix,
                            &hit.preview,
                            hit.highlight.clone(),
                            &aria,
                            match_hl_bg,
                            row_hover_bg,
                        ) {
                            action = Some(GlobalSearchAction::JumpToProxy(pi));
                        }
                    }
                    FlatSearchRow::SqliteHit(si) => {
                        let hit = &app.global_search.sqlite_hits[si];
                        let label_prefix = format!("{}.{}", hit.table, hit.column);
                        let aria =
                            format!("数据 {}.{} {}", hit.table, hit.column, hit.preview);
                        let stable_key = (
                            "gs_sql",
                            &hit.db_path,
                            hit.table.as_str(),
                            hit.column.as_str(),
                            hit.row_rowid,
                            hit.highlight.start,
                            hash_val(&hit.preview),
                        );
                        if show_snippet_hit_row(
                            ui,
                            stable_key,
                            &label_prefix,
                            &hit.preview,
                            hit.highlight.clone(),
                            &aria,
                            match_hl_bg,
                            row_hover_bg,
                        ) {
                            action = Some(GlobalSearchAction::JumpToSqlite(si));
                        }
                    }
                    FlatSearchRow::PluginHit(pi) => {
                        let hit = &app.global_search.plugin_hits[pi];
                        let aria = format!("插件 {} {}", hit.title, hit.snippet);
                        let stable_key = (
                            "gs_plug",
                            hit.plugin_id.as_str(),
                            hit.event_id.as_deref(),
                            hit.history_id,
                            hit.file_path.as_deref(),
                            hit.title.as_str(),
                            hit.highlight.start,
                            hash_val(&hit.snippet),
                        );
                        if show_snippet_hit_row(
                            ui,
                            stable_key,
                            &hit.title,
                            &hit.snippet,
                            hit.highlight.clone(),
                            &aria,
                            match_hl_bg,
                            row_hover_bg,
                        ) {
                            action = Some(GlobalSearchAction::JumpToPlugin(pi));
                        }
                    }
                    FlatSearchRow::FileHeader(fi) => {
                        let file_res = &app.global_search.results[fi];
                        let collapsed =
                            app.global_search.collapsed_files.contains(&file_res.path);
                        let file_name = path_name_cow(&file_res.path);
                        let parent_dir = file_res
                            .relative
                            .rsplit_once('/')
                            .map(|(dir, _)| dir)
                            .unwrap_or("");
                        let count = file_res.matches.len();
                        let icon = icon_for_file(&file_res.path, ws_history_db.as_deref());

                        ui.key(("gs_file", &file_res.path), |ui| {
                            let (_, row_resp) = ui
                                .row()
                                .w_fill()
                                .min_w(0)
                                .h(24)
                                .px(4)
                                .gap(4)
                                .items_center()
                                .rounded(5)
                                .overflow_hidden()
                                .hover(|s| s.bg(row_hover_bg))
                                .children_with_response(|ui| {
                                    ui.icon(if collapsed {
                                        IconName::ChevronRight
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .size(12)
                                    .text_color(chrome_icon(is_dark));
                                    ui.icon(icon).size(13).text_color(chrome_icon(is_dark));
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .gap(4)
                                        .items_center()
                                        .overflow_hidden()
                                        .children(|ui| {
                                            ui.text(format_args!("{file_name}"))
                                                .text_size(12.0)
                                                .truncate();
                                            if !parent_dir.is_empty() {
                                                ui.text(format_args!("{parent_dir}"))
                                                    .text_size(11.0)
                                                    .muted()
                                                    .truncate();
                                            }
                                        });
                                    ui.row()
                                        .px(5)
                                        .h(16)
                                        .center()
                                        .rounded_full()
                                        .bg(badge_bg)
                                        .children(|ui| {
                                            ui.text(format_args!("{count}"))
                                                .text_size(10.5)
                                                .muted()
                                                .tabular_nums(true);
                                        });
                                });
                            if row_resp.clicked() {
                                action = Some(GlobalSearchAction::ToggleFile(
                                    file_res.path.clone(),
                                ));
                            }
                        });
                    }
                    FlatSearchRow::MatchLine(fi, mi) => {
                        let file_res = &app.global_search.results[fi];
                        let m = &file_res.matches[mi];
                        let line_1 = m.line + 1;
                        let preview = m.preview.as_str();
                        let (trunc_before, before, matched, after) =
                            slice_highlight_window(preview, m.highlight.clone());

                        ui.key(("gs_match", &file_res.path, m.byte_range.start), |ui| {
                            let mut hit_clicked = false;
                            ui.stack()
                                .w_fill()
                                .h(24)
                                .rounded(5)
                                .overflow_hidden()
                                .hover(|s| s.bg(row_hover_bg))
                                .children(|ui| {
                                    ui.row()
                                        .fill()
                                        .pl(20)
                                        .pr(6)
                                        .gap(6)
                                        .items_center()
                                        .overflow_hidden()
                                        .children(|ui| {
                                            ui.row().w(26).justify_end().children(|ui| {
                                                ui.text(format_args!("{line_1}"))
                                                    .text_size(11.0)
                                                    .muted()
                                                    .tabular_nums(true);
                                            });
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .overflow_hidden()
                                                .items_center()
                                                .children(|ui| {
                                                    if trunc_before {
                                                        ui.text(format_args!("…{before}"))
                                                            .text_size(11.5)
                                                            .mono()
                                                            .muted();
                                                    } else if !before.is_empty() {
                                                        ui.text(format_args!("{before}"))
                                                            .text_size(11.5)
                                                            .mono()
                                                            .muted();
                                                    }
                                                    if !matched.is_empty() {
                                                        ui.row()
                                                            .px(2)
                                                            .rounded(3)
                                                            .bg(match_hl_bg)
                                                            .children(|ui| {
                                                                ui.text(format_args!("{matched}"))
                                                                    .text_size(11.5)
                                                                    .mono();
                                                            });
                                                    }
                                                    if !after.is_empty() {
                                                        ui.text(format_args!("{after}"))
                                                            .text_size(11.5)
                                                            .mono()
                                                            .muted()
                                                            .truncate();
                                                    }
                                                });
                                        });
                                    let hit = ui
                                        .canvas(Sizing::FILL, Sizing::FILL)
                                        .aria_role(Role::Button)
                                        .aria_label(format_args!(
                                            "匹配 {}:{} {}",
                                            file_res.relative, line_1, preview
                                        ))
                                        .paint(|_| {});
                                    if hit.clicked() {
                                        hit_clicked = true;
                                    }
                                });
                            if hit_clicked {
                                action = Some(GlobalSearchAction::JumpToFile {
                                    path: file_res.path.clone(),
                                    line: m.line,
                                    byte_range: m.byte_range.clone(),
                                });
                            }
                        });
                    }
                });
        }
    });

    // Global Replace confirmation dialog (strictly scoped to editable files)
    let file_cnt = app.global_search.results.len();
    let match_cnt = app.global_search.total_matches;
    let query_disp = format_replace_preview_token(&app.global_search.query, 40);
    let replace_disp = format_replace_preview_token(&app.global_search.replace, 40);
    if ui
        .alert_dialog("global_replace_confirm", "确认全局替换")
        .description(format_args!(
            "将 {query_disp} → {replace_disp}，仅在 {file_cnt} 个可编辑文件中替换 {match_cnt} 处匹配（不影响 History / Proxy / 数据库）。已打开标签页将保留撤销历史，未打开文件将直接写入磁盘。"
        ))
        .confirm("确认替换")
        .danger()
        .confirmed()
    {
        action = Some(GlobalSearchAction::ConfirmReplaceAll);
    }

    if let Some(act) = action {
        let mut bump_collapsed_rev = false;
        match act {
            GlobalSearchAction::ToggleFile(path) => {
                if !app.global_search.collapsed_files.remove(&path) {
                    app.global_search.collapsed_files.insert(path);
                }
                bump_collapsed_rev = true;
            }
            GlobalSearchAction::ToggleGroup(key) => {
                if !app.global_search.collapsed_groups.remove(key) {
                    app.global_search.collapsed_groups.insert(key.to_owned());
                }
                bump_collapsed_rev = true;
            }
            GlobalSearchAction::JumpToFile {
                path,
                line,
                byte_range,
            } => {
                app.open_file_at_range(path, line, Some(byte_range));
            }
            GlobalSearchAction::JumpToHistory(hi) => {
                if let Some(hit) = app.global_search.history_hits.get(hi).cloned() {
                    app.jump_to_history_search_hit(&hit);
                }
            }
            GlobalSearchAction::JumpToProxy(pi) => {
                if let Some(hit) = app.global_search.proxy_hits.get(pi).cloned() {
                    app.jump_to_proxy_search_hit(&hit);
                }
            }
            GlobalSearchAction::JumpToSqlite(si) => {
                if let Some(hit) = app.global_search.sqlite_hits.get(si).cloned() {
                    app.jump_to_sqlite_search_hit(&hit);
                }
            }
            GlobalSearchAction::JumpToPlugin(pi) => {
                if let Some(hit) = app.global_search.plugin_hits.get(pi).cloned() {
                    app.jump_to_plugin_search_hit(&hit);
                }
            }
            GlobalSearchAction::SetScope(scope) => {
                if app.global_search.scope != scope {
                    app.global_search.scope = scope;
                    if !app.global_search.query.is_empty() {
                        app.start_global_search();
                    }
                    bump_collapsed_rev = true;
                }
            }
            GlobalSearchAction::Refresh => {
                app.start_global_search();
                bump_collapsed_rev = true;
            }
            GlobalSearchAction::Clear => {
                app.clear_global_search();
                bump_collapsed_rev = true;
            }
            GlobalSearchAction::ToggleCollapseAll => {
                if all_collapsed {
                    app.global_search.collapsed_files.clear();
                    app.global_search.collapsed_groups.clear();
                } else {
                    for f in &app.global_search.results {
                        app.global_search.collapsed_files.insert(f.path.clone());
                    }
                    for g in [GROUP_HISTORY, GROUP_PROXY, GROUP_SQLITE, GROUP_PLUGINS] {
                        app.global_search.collapsed_groups.insert(g.to_owned());
                    }
                }
                bump_collapsed_rev = true;
            }
            GlobalSearchAction::ScheduleSearch { immediate } => {
                app.schedule_global_search(immediate);
            }
            GlobalSearchAction::OpenReplaceConfirm => {
                ui.open_dialog("global_replace_confirm");
            }
            GlobalSearchAction::ConfirmReplaceAll => {
                app.execute_global_replace();
                bump_collapsed_rev = true;
            }
        }
        if bump_collapsed_rev {
            ui.local_mut(
                ("global_search_flat_rows", 0u8),
                FlatRowsCache::default,
                |cache| {
                    cache.collapsed_rev = cache.collapsed_rev.wrapping_add(1);
                },
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn show_snippet_hit_row<K: std::hash::Hash>(
    ui: &mut Ui<'_>,
    key: K,
    tag_prefix: &str,
    preview: &str,
    highlight: std::ops::Range<usize>,
    aria_label: &str,
    match_hl_bg: Color,
    row_hover_bg: Color,
) -> bool {
    let (trunc_before, before, matched, after) = slice_highlight_window(preview, highlight);
    let mut clicked = false;

    ui.key(key, |ui| {
        ui.stack()
            .w_fill()
            .h(24)
            .rounded(5)
            .overflow_hidden()
            .hover(|s| s.bg(row_hover_bg))
            .children(|ui| {
                ui.row()
                    .fill()
                    .pl(20)
                    .pr(6)
                    .gap(6)
                    .items_center()
                    .overflow_hidden()
                    .children(|ui| {
                        ui.text(format_args!("{tag_prefix}"))
                            .text_size(10.5)
                            .muted()
                            .tabular_nums(true);
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .overflow_hidden()
                            .items_center()
                            .children(|ui| {
                                if trunc_before {
                                    ui.text(format_args!("…{before}"))
                                        .text_size(11.5)
                                        .mono()
                                        .muted();
                                } else if !before.is_empty() {
                                    ui.text(format_args!("{before}"))
                                        .text_size(11.5)
                                        .mono()
                                        .muted();
                                }
                                if !matched.is_empty() {
                                    ui.row()
                                        .px(2)
                                        .rounded(3)
                                        .bg(match_hl_bg)
                                        .children(|ui| {
                                            ui.text(format_args!("{matched}"))
                                                .text_size(11.5)
                                                .mono();
                                        });
                                }
                                if !after.is_empty() {
                                    ui.text(format_args!("{after}"))
                                        .text_size(11.5)
                                        .mono()
                                        .muted()
                                        .truncate();
                                }
                            });
                    });
                let hit = ui
                    .canvas(Sizing::FILL, Sizing::FILL)
                    .aria_role(Role::Button)
                    .aria_label(format_args!("{aria_label}"))
                    .paint(|_| {});
                if hit.clicked() {
                    clicked = true;
                }
            });
    });

    clicked
}
