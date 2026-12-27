//! Winc-style Quick Open (`Mod+P`) and Go to Line (`Ctrl+G`) floating top-center overlays.
//!
//! Quick Open searches workspace files (with `:line:col`), global `~/.floatsuite` files,
//! built-in modules (`stream.proxy`, `history.flow`, `data.db`, `Plugins`, `Settings`),
//! enabled plugin pages, and loaded SQLite tables with zero disk IO per frame.

use std::collections::HashSet;
use std::path::PathBuf;

use cpui::accesskit::Role;
use cpui::{Color, IconName, Key, Sizing, Tone, Ui};
use floatsuite_core::search::{fuzzy_match_path, parse_quick_open_input};

use crate::state::{FloatSuiteApp, QuickOpenModule, QuickOpenTarget};
use crate::views::sidebar::icon_for_file;
use crate::views::{active_tab_bg, card_border, chrome_icon};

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
    let (win_w, _) = ui.window_size();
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

    // Open files receive a small priority boost so active workspace files rank near the top.
    let open_paths: HashSet<&PathBuf> = app.files.values().map(|f| &f.path).collect();
    let (path_query, jump_line_1, jump_col_1) = parse_quick_open_input(&app.quick_open.query);

    let mut ranked: Vec<(i32, usize)> = app
        .quick_open
        .entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let (mut score, _) = fuzzy_match_path(path_query, &entry.match_key)?;
            score += entry.priority_boost;
            if let QuickOpenTarget::File(p) = &entry.target
                && open_paths.contains(p)
            {
                score += 40;
            }
            Some((score, idx))
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| {
            app.quick_open.entries[a.1]
                .match_key
                .cmp(&app.quick_open.entries[b.1].match_key)
        })
    });

    if ranked.is_empty() {
        app.quick_open.selected = 0;
    } else if app.quick_open.selected >= ranked.len() {
        app.quick_open.selected = ranked.len() - 1;
    }

    let mut chosen: Option<QuickOpenTarget> = None;
    let mut want_close = false;
    let mut want_commit = false;

    if ui.key_pressed(Key::Escape) {
        want_close = true;
    }
    if ui.key_pressed(Key::Down) && !ranked.is_empty() {
        app.quick_open.selected = (app.quick_open.selected + 1) % ranked.len();
    }
    if ui.key_pressed(Key::Up) && !ranked.is_empty() {
        app.quick_open.selected = (app.quick_open.selected + ranked.len() - 1) % ranked.len();
    }

    let visible_rows = ranked.len().min(10);
    let list_h = (visible_rows as f32) * 28.0;

    ui.column()
        .absolute()
        .top(52)
        .left(left_x)
        .w(card_w)
        .p(8)
        .gap(6)
        .rounded(10)
        .bg(popup_bg)
        .border(1.0, border_col)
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
                ui.list(ranked.len())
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
                            QuickOpenTarget::Module(QuickOpenModule::Database) => {
                                IconName::Database
                            }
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
                                .h(28)
                                .rounded(6)
                                .bg(if is_sel {
                                    sel_bg
                                } else {
                                    popup_bg.alpha(0.0)
                                })
                                .hover(|s| s.bg(if is_sel { sel_bg } else { hover_bg }))
                                .children(|ui| {
                                    ui.row()
                                        .fill()
                                        .px(8)
                                        .gap(6)
                                        .items_center()
                                        .children(|ui| {
                                            ui.icon(icon).size(14).text_color(chrome_icon(is_dark));
                                            ui.text(format_args!("{}", entry.title))
                                                .text_size(12.5);
                                            if !entry.subtitle.is_empty() {
                                                ui.text(format_args!("{}", entry.subtitle))
                                                    .text_size(11.5)
                                                    .muted()
                                                    .truncate();
                                            }
                                            if let Some(badge) = entry.badge {
                                                ui.spacer();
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

    if ui.key_pressed(Key::Escape) {
        want_cancel = true;
    }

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
