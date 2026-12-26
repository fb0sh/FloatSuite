//! Winc-style Quick Open (`Mod+P`) and Go to Line (`Ctrl+G`) floating top-center overlays.

use std::collections::HashSet;
use std::path::PathBuf;

use cpui::accesskit::Role;
use cpui::{Color, IconName, Key, Sizing, Tone, Ui};
use floatsuite_core::search::{fuzzy_match_path, parse_quick_open_input};

use crate::state::FloatSuiteApp;
use crate::views::sidebar::icon_for_file;
use crate::views::{active_tab_bg, card_border, chrome_icon, path_name_cow};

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
    let ws_history_db = app.workspace.as_ref().map(|ws| ws.history_db_path());

    // Open files receive a small priority boost so active workspace files rank at the top.
    let open_paths: HashSet<&PathBuf> = app.files.values().map(|f| &f.path).collect();
    let (path_query, jump_line_1, jump_col_1) = parse_quick_open_input(&app.quick_open.query);

    let mut ranked: Vec<(i32, usize)> = app
        .quick_open
        .cached_paths
        .iter()
        .enumerate()
        .filter_map(|(idx, (full, rel))| {
            let (mut score, _) = fuzzy_match_path(path_query, rel)?;
            if open_paths.contains(full) {
                score += 40;
            }
            Some((score, idx))
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| {
            app.quick_open.cached_paths[a.1]
                .1
                .cmp(&app.quick_open.cached_paths[b.1].1)
        })
    });

    if ranked.is_empty() {
        app.quick_open.selected = 0;
    } else if app.quick_open.selected >= ranked.len() {
        app.quick_open.selected = ranked.len() - 1;
    }

    let mut chosen: Option<PathBuf> = None;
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
                    .placeholder("快速打开文件（支持 file:line 或 file:line:col）")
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
                    ui.text("没有匹配的工作区文件").text_sm().muted();
                });
            } else {
                ui.list(ranked.len())
                    .row_height(28.0)
                    .h(list_h)
                    .show(|ui, row_idx| {
                        let (_, path_idx) = ranked[row_idx];
                        let entry = &app.quick_open.cached_paths[path_idx];
                        let full = &entry.0;
                        let rel = entry.1.as_str();
                        let is_sel = row_idx == app.quick_open.selected;
                        let name = path_name_cow(full);
                        let parent = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                        let icon = icon_for_file(full, ws_history_db.as_deref());

                        ui.key(("qo_item", full), |ui| {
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
                                            ui.text(format_args!("{name}")).text_size(12.5);
                                            if !parent.is_empty() {
                                                ui.text(format_args!("{parent}"))
                                                    .text_size(11.5)
                                                    .muted()
                                                    .truncate();
                                            }
                                        });
                                    let hit = ui
                                        .canvas(Sizing::FILL, Sizing::FILL)
                                        .aria_role(Role::Button)
                                        .aria_label(format_args!("打开文件 {rel}"))
                                        .paint(|_| {});
                                    if hit.clicked() {
                                        hit_clicked = true;
                                    }
                                });
                            if hit_clicked {
                                chosen = Some(full.clone());
                            }
                        });
                    });
            }
        });

    if want_commit
        && let Some(&(_, path_idx)) = ranked.get(app.quick_open.selected)
    {
        chosen = Some(app.quick_open.cached_paths[path_idx].0.clone());
    }

    if let Some(path) = chosen {
        app.close_quick_open();
        if let Some(line_1) = jump_line_1 {
            let line_0 = line_1.saturating_sub(1);
            let col_0 = jump_col_1.map(|c| c.saturating_sub(1));
            app.open_file_at_line_col(path, line_0, col_0);
        } else {
            app.open_path(path);
        }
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
