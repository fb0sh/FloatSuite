//! Winc-style Quick Open (`Mod+P`) and Go to Line (`Ctrl+G`) floating top-center overlays.
//!
//! Quick Open searches workspace files (with `:line:col`), global `~/.floatsuite` files,
//! built-in modules (`stream.proxy`, `history.flow`, `data.db`, `Plugins`, `Settings`),
//! enabled plugin pages, and loaded SQLite tables with zero disk IO per frame.

use std::collections::HashSet;
use std::hash::Hasher as _;
use std::path::PathBuf;
use std::sync::Arc;

use cpui::accesskit::Role;
use cpui::{Color, IconName, Key, Sizing, Tone, Ui};
use floatsuite_core::search::{fuzzy_match_path, parse_quick_open_input};

use crate::state::{FloatSuiteApp, QuickOpenEntry, QuickOpenModule, QuickOpenTarget};
use crate::views::sidebar::icon_for_file;
use crate::views::{active_tab_bg, card_border, chrome_icon};

#[derive(Default)]
struct QuickOpenRankCache {
    query: String,
    entries_len: usize,
    entries_sig: u64,
    open_paths_hash: u64,
    valid: bool,
    ranked: Arc<Vec<(i32, usize)>>,
}

fn hash_u64<T: std::hash::Hash>(val: &T) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    val.hash(&mut h);
    h.finish()
}

fn entries_signature(entries: &[QuickOpenEntry]) -> u64 {
    let mut sig = hash_u64(&(entries.as_ptr() as usize, entries.len()));
    if let Some(first) = entries.first() {
        sig ^= hash_u64(&first.match_key).rotate_left(7);
    }
    if entries.len() > 2 {
        sig ^= hash_u64(&entries[entries.len() / 2].match_key).rotate_left(17);
    }
    if entries.len() > 1
        && let Some(last) = entries.last()
    {
        sig ^= hash_u64(&last.match_key).rotate_left(29);
    }
    sig
}

fn open_paths_signature(app: &FloatSuiteApp) -> u64 {
    let mut acc: u64 = (app.files.len() as u64).wrapping_mul(0x9e3779b97f4a7c15);
    for f in app.files.values() {
        acc ^= hash_u64(&f.path).rotate_left(11);
    }
    acc
}

/// Zero-allocation ASCII subsequence scorer matching `fuzzy_match_path` semantics, falling back
/// to `fuzzy_match_path` only when either query or path contains non-ASCII characters.
fn fuzzy_score_path_fast(
    q_ascii: Option<&[u8]>,
    raw_query: &str,
    relative_path: &str,
) -> Option<i32> {
    if let Some(qb) = q_ascii {
        if qb.is_empty() {
            return Some(0);
        }
        if relative_path.is_ascii() {
            return score_ascii_subsequence(qb, relative_path.as_bytes());
        }
    }
    fuzzy_match_path(raw_query, relative_path).map(|(score, _)| score)
}

fn score_ascii_subsequence(q_lower: &[u8], path: &[u8]) -> Option<i32> {
    let basename_start = path
        .iter()
        .rposition(|&b| b == b'/' || b == b'\\')
        .map_or(0, |i| i + 1);

    // Check if subsequence matches inside basename first, else from index 0.
    let start_pos = if has_ascii_subseq(q_lower, path, basename_start) {
        basename_start
    } else if basename_start > 0 && has_ascii_subseq(q_lower, path, 0) {
        0
    } else {
        return None;
    };

    let mut score: i32 = 0;
    let mut prev_idx: Option<usize> = None;
    let mut qi = 0usize;
    for (idx, &raw_b) in path.iter().enumerate().skip(start_pos) {
        if raw_b.to_ascii_lowercase() == q_lower[qi] {
            score += 10;
            if idx >= basename_start {
                score += 18;
            }
            if idx == basename_start {
                score += 30;
            }
            if let Some(prev) = prev_idx {
                if idx == prev + 1 {
                    score += 22;
                } else {
                    score -= ((idx - prev) as i32).min(12);
                }
            }
            if idx == 0 {
                score += 18;
            } else {
                let prev_b = path[idx - 1];
                if matches!(prev_b, b'/' | b'\\' | b'_' | b'-' | b'.' | b' ') {
                    score += 24;
                } else if prev_b.is_ascii_lowercase() && raw_b.is_ascii_uppercase() {
                    score += 16;
                }
            }
            prev_idx = Some(idx);
            qi += 1;
            if qi == q_lower.len() {
                break;
            }
        }
    }

    let basename = &path[basename_start..];
    if basename.len() == q_lower.len()
        && basename
            .iter()
            .zip(q_lower.iter())
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    {
        score += 200;
    } else if basename.len() >= q_lower.len()
        && basename[..q_lower.len()]
            .iter()
            .zip(q_lower.iter())
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    {
        score += 80;
    }
    score -= (path.len() as i32).min(120) / 3;
    Some(score)
}

#[inline]
fn has_ascii_subseq(q_lower: &[u8], path: &[u8], start: usize) -> bool {
    let mut qi = 0usize;
    for &b in &path[start..] {
        if b.to_ascii_lowercase() == q_lower[qi] {
            qi += 1;
            if qi == q_lower.len() {
                return true;
            }
        }
    }
    false
}

/// Renders any active top-center navigation overlay (Quick Open or Go to Line) inside the root
/// workbench `ui.stack()`.
pub fn show_navigation_overlays(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    if app.quick_open.open {
        show_quick_open(app, ui);
    }
    if app.goto_line.open {
        show_goto_line(app, ui);
    }
}

fn show_quick_open(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let (win_w, win_h) = ui.window_size();
    let card_w = 520.0_f32.min((win_w - 32.0).max(280.0));
    let left_x = ((win_w - card_w) * 0.5).max(16.0).round();
    let popup_bg = if is_dark {
        Color::hex(0x23272e)
    } else {
        Color::hex(0xffffff)
    };
    let border_col = card_border(is_dark);
    let sel_bg = active_tab_bg(is_dark);
    let hover_bg = if is_dark {
        Color::hex(0x28303e)
    } else {
        Color::hex(0xf2f5fa)
    };
    let badge_bg = if is_dark {
        Color::hex(0x2d3545)
    } else {
        Color::hex(0xe6ebf3)
    };
    let ws_history_db = app.workspace.as_ref().map(|ws| ws.history_db_path());

    // Cache ranked results in `ui.local_mut` so idle/arrow/hover frames do zero O(N log N) work.
    let (path_query, jump_line_1, jump_col_1) = parse_quick_open_input(&app.quick_open.query);
    let entries_len = app.quick_open.entries.len();
    let entries_sig = entries_signature(&app.quick_open.entries);
    let open_hash = open_paths_signature(app);

    let ranked: Arc<Vec<(i32, usize)>> = ui.local_mut(
        ("quick_open_rank_cache", 0u8),
        QuickOpenRankCache::default,
        |cache| {
            let hit = cache.valid
                && cache.entries_len == entries_len
                && cache.entries_sig == entries_sig
                && cache.open_paths_hash == open_hash
                && cache.query == path_query;
            if !hit {
                let open_paths: HashSet<&PathBuf> = app.files.values().map(|f| &f.path).collect();
                let q_ascii: Option<Vec<u8>> = if path_query.is_ascii() {
                    Some(
                        path_query
                            .bytes()
                            .filter(|b| !b.is_ascii_whitespace())
                            .map(|b| b.to_ascii_lowercase())
                            .collect(),
                    )
                } else {
                    None
                };
                let mut rows: Vec<(i32, usize)> = app
                    .quick_open
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, entry)| {
                        let mut score = fuzzy_score_path_fast(
                            q_ascii.as_deref(),
                            path_query,
                            &entry.match_key,
                        )?;
                        score += entry.priority_boost;
                        if let QuickOpenTarget::File(p) = &entry.target
                            && open_paths.contains(p)
                        {
                            score += 40;
                        }
                        Some((score, idx))
                    })
                    .collect();
                rows.sort_by(|a, b| {
                    b.0.cmp(&a.0).then_with(|| {
                        app.quick_open.entries[a.1]
                            .match_key
                            .cmp(&app.quick_open.entries[b.1].match_key)
                    })
                });
                cache.query.clear();
                cache.query.push_str(path_query);
                cache.entries_len = entries_len;
                cache.entries_sig = entries_sig;
                cache.open_paths_hash = open_hash;
                cache.valid = true;
                cache.ranked = Arc::new(rows);
            }
            Arc::clone(&cache.ranked)
        },
    );

    if ranked.is_empty() {
        app.quick_open.selected = 0;
    } else if app.quick_open.selected >= ranked.len() {
        app.quick_open.selected = ranked.len() - 1;
    }

    let mut chosen: Option<QuickOpenTarget> = None;
    let mut want_close = false;
    let mut want_commit = false;
    let mut nav_moved = false;

    if ui.take_key(Key::Escape) {
        want_close = true;
    }
    if !ranked.is_empty() && ui.take_key(Key::Down) {
        app.quick_open.selected = (app.quick_open.selected + 1) % ranked.len();
        nav_moved = true;
    }
    if !ranked.is_empty() && ui.take_key(Key::Up) {
        app.quick_open.selected = (app.quick_open.selected + ranked.len() - 1) % ranked.len();
        nav_moved = true;
    }

    // Full-window transparent backdrop catcher so clicking outside dismisses Quick Open cleanly
    // without interacting with the workbench underneath.
    ui.row().absolute().inset(0).children(|ui| {
        let backdrop = ui
            .canvas(Sizing::FILL, Sizing::FILL)
            .aria_label("关闭快速打开")
            .paint(|_| {});
        if backdrop.pressed() || backdrop.clicked() {
            want_close = true;
        }
    });

    let top_y = if win_h < 360.0 { 36.0 } else { 52.0 };
    // Reserve top offset + card chrome (~58px) + bottom status bar (26px) + breathing margin (12px).
    let list_budget_h = (win_h - top_y - 96.0).max(28.0);
    let max_rows = ((list_budget_h / 28.0).floor().max(1.0) as usize).clamp(1, 10);
    let visible_rows = ranked.len().min(max_rows);
    let list_h = (visible_rows as f32) * 28.0;

    ui.column()
        .absolute()
        .top(top_y)
        .left(left_x)
        .w(card_w)
        .p(8)
        .gap(6)
        .rounded(10)
        .bg(popup_bg)
        .border(1.0, border_col)
        .overflow_hidden()
        .shadow_lg()
        .children(|ui| {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.icon(IconName::Search)
                    .size(14)
                    .text_color(chrome_icon(is_dark));
                let resp = ui
                    .text_input(&mut app.quick_open.query)
                    .placeholder("快速打开文件、模块、插件或表（支持 file:line:col）")
                    .w_fill()
                    .aria_label("快速打开文件")
                    .response();
                if app.quick_open.pending_focus {
                    app.quick_open.pending_focus = false;
                    ui.focus(&resp);
                }
                if resp.changed() {
                    app.quick_open.selected = 0;
                }
                if resp.submitted() {
                    want_commit = true;
                }
                if let Some(line) = jump_line_1 {
                    let badge = match jump_col_1 {
                        Some(col) => format!(":{line}:{col}"),
                        None => format!(":{line}"),
                    };
                    ui.badge(badge).tone(Tone::Accent);
                }
            });

            ui.separator();

            if ranked.is_empty() {
                ui.row().w_fill().h(36).center().children(|ui| {
                    ui.text("没有匹配的文件或模块").text_sm().muted();
                });
            } else {
                let list_resp = ui
                    .list(ranked.len())
                    .row_height(28.0)
                    .h(list_h)
                    .show(|ui, row_idx| {
                        let (_, entry_idx) = ranked[row_idx];
                        let entry = &app.quick_open.entries[entry_idx];
                        let is_sel = row_idx == app.quick_open.selected;
                        let icon = match &entry.target {
                            QuickOpenTarget::File(full) => {
                                icon_for_file(full, ws_history_db.as_deref())
                            }
                            QuickOpenTarget::Module(QuickOpenModule::Proxy) => IconName::Zap,
                            QuickOpenTarget::Module(QuickOpenModule::History) => IconName::History,
                            QuickOpenTarget::Module(QuickOpenModule::Plugins) => IconName::Plug,
                            QuickOpenTarget::Module(QuickOpenModule::Settings) => {
                                IconName::Settings
                            }
                            QuickOpenTarget::PluginBundle(_) => IconName::Plug,
                            QuickOpenTarget::DatabaseTable { .. } => IconName::Table,
                        };

                        ui.key(("qo_entry", entry_idx), |ui| {
                            let mut hit_clicked = false;
                            ui.stack()
                                .w_fill()
                                .min_w(0)
                                .h(28)
                                .rounded(6)
                                .overflow_hidden()
                                .bg(if is_sel {
                                    sel_bg
                                } else {
                                    popup_bg.alpha(0.0)
                                })
                                .hover(|s| s.bg(if is_sel { sel_bg } else { hover_bg }))
                                .children(|ui| {
                                    ui.row()
                                        .fill()
                                        .min_w(0)
                                        .overflow_hidden()
                                        .px(8)
                                        .gap(6)
                                        .items_center()
                                        .children(|ui| {
                                            ui.icon(icon).size(14).text_color(chrome_icon(is_dark));
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .gap(6)
                                                .items_center()
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text(format_args!("{}", entry.title))
                                                        .text_size(12.5)
                                                        .truncate();
                                                    if !entry.subtitle.is_empty() {
                                                        ui.row()
                                                            .w_fill()
                                                            .min_w(0)
                                                            .overflow_hidden()
                                                            .children(|ui| {
                                                                ui.text(format_args!(
                                                                    "{}",
                                                                    entry.subtitle
                                                                ))
                                                                .text_size(11.5)
                                                                .muted()
                                                                .truncate();
                                                            });
                                                    }
                                                });
                                            if let Some(badge) = entry.badge {
                                                ui.row()
                                                    .px(5)
                                                    .h(16)
                                                    .center()
                                                    .rounded_full()
                                                    .bg(badge_bg)
                                                    .children(|ui| {
                                                        ui.text(badge).text_size(10.0).muted();
                                                    });
                                            }
                                        });
                                    let hit = ui
                                        .canvas(Sizing::FILL, Sizing::FILL)
                                        .aria_role(Role::Button)
                                        .aria_label(format_args!("打开 {}", entry.title))
                                        .paint(|_| {});
                                    if hit.clicked() {
                                        hit_clicked = true;
                                    }
                                });
                            if hit_clicked {
                                chosen = Some(entry.target.clone());
                            }
                        });
                    });
                if nav_moved {
                    ui.scroll_to_row(&list_resp, app.quick_open.selected);
                }
            }
        });

    if want_commit
        && let Some(&(_, entry_idx)) = ranked.get(app.quick_open.selected)
    {
        chosen = Some(app.quick_open.entries[entry_idx].target.clone());
    }

    if let Some(target) = chosen {
        app.close_quick_open();
        app.open_quick_open_target(target, jump_line_1, jump_col_1);
    } else if want_close {
        app.close_quick_open();
    }
}

fn show_goto_line(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let (win_w, _) = ui.window_size();
    let card_w = 320.0_f32.min((win_w - 32.0).max(240.0));
    let left_x = ((win_w - card_w) * 0.5).max(16.0).round();
    let popup_bg = if is_dark {
        Color::hex(0x23272e)
    } else {
        Color::hex(0xffffff)
    };
    let border_col = card_border(is_dark);

    let mut want_preview = false;
    let mut want_commit = false;
    let mut want_cancel = false;

    if ui.take_key(Key::Escape) {
        want_cancel = true;
    }

    // Transparent full-window backdrop catcher so clicking outside dismisses Go to Line.
    ui.row().absolute().inset(0).children(|ui| {
        let backdrop = ui
            .canvas(Sizing::FILL, Sizing::FILL)
            .aria_label("关闭跳转到行")
            .paint(|_| {});
        if backdrop.pressed() || backdrop.clicked() {
            want_cancel = true;
        }
    });

    ui.row()
        .absolute()
        .top(52)
        .left(left_x)
        .w(card_w)
        .px(10)
        .py(8)
        .gap(8)
        .items_center()
        .rounded(10)
        .bg(popup_bg)
        .border(1.0, border_col)
        .shadow_lg()
        .children(|ui| {
            let resp = ui
                .text_input(&mut app.goto_line.input)
                .placeholder("行号 或 行:列")
                .small()
                .w_fill()
                .aria_label("跳转到行")
                .response();
            if app.goto_line.pending_focus {
                app.goto_line.pending_focus = false;
                ui.focus(&resp);
            }
            if resp.changed() {
                want_preview = true;
            }
            if resp.submitted() {
                want_commit = true;
            }
            ui.text(format_args!("共 {} 行", app.goto_line.total_lines))
                .text_size(11.5)
                .muted()
                .tabular_nums(true);
        });

    if want_cancel {
        app.cancel_goto_line();
    } else if want_commit {
        app.commit_goto_line();
    } else if want_preview {
        app.preview_goto_line();
    }
}
