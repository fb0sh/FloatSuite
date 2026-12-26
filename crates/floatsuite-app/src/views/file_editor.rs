//! Winc-style frameless code & text editor view:
//! - Seamless full-bleed surface (zero textarea box border, zero blue focus ring)
//! - Right-aligned line-number gutter with active-line highlight
//! - Soft current-line background tint (`#F5F8FE` light / `#222733` dark)
//! - Winc Light & Dark syntax highlighting (TOML, JSON, JS/TS, Rust, Python, YAML, Shell, MD, HTTP)
//! - Full native editing: mouse drag/word/line selection, Undo/Redo, auto-indent, Tab/Shift+Tab,
//!   word/line navigation, IME preedit, virtualized viewport, and thin overlay scrollbar

use std::ops::Range;

use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, IconName, Key, KeyCode, Rect, Sizing, Ui};
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction};

use crate::clipboard::Clipboard;
use crate::state::{EditorSnapshot, FileTabState};
use crate::views::plugin_menu::{PluginMenuInvocation, show_plugin_menu_items};
use crate::views::syntax::{
    HighlightSpan, SyntaxLang, detect_http_body_section, highlight_http_document_line,
    highlight_line, token_style,
};

/// Result emitted by [`show_file_editor`] and [`show_code_canvas`].
#[derive(Debug, Default)]
pub struct EditorCanvasOutcome {
    pub dirty_changed: Option<bool>,
    pub edited: bool,
    pub save_clicked: bool,
    pub plugin_action: Option<(PluginMenuInvocation, Option<String>)>,
    pub markdown_link: Option<String>,
}

const EDITOR_FONT_SIZE: f32 = 13.0;
const EDITOR_LINE_HEIGHT: f32 = 20.0;
const TOP_PAD: f32 = 10.0;
const BOTTOM_PAD: f32 = 40.0;
const GUTTER_RIGHT_PAD: f32 = 14.0;
const GUTTER_LEFT_PAD: f32 = 12.0;
const TEXT_LEFT_GAP: f32 = 4.0;
const SCROLLBAR_TRACK_W: f32 = 12.0;
const FALLBACK_CHAR_W: f32 = 7.8;
const MAX_UNDO_HISTORY: usize = 200;

/// Renders a Winc-style code/text file editor (or dual-mode visual/source editor for `.toml`).
pub fn show_file_editor(
    file: &mut FileTabState,
    title: &str,
    clipboard: &Clipboard,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    let t = ui.theme();
    if file.load_failed {
        let msg = file
            .error
            .as_deref()
            .unwrap_or("文件读取失败，已阻止编辑与保存以避免覆盖原文件");
        ui.column().fill().bg(t.background).p(16).children(|ui| {
            ui.alert(format_args!("{msg}"))
                .title("无法读取文件")
                .danger();
        });
        return EditorCanvasOutcome::default();
    }

    if file.uses_visual_toml_editor() {
        return super::toml_editor::show_toml_editor(
            file,
            title,
            clipboard,
            editor_plugin_actions,
            ui,
        );
    }

    if file.is_markdown() {
        return super::markdown_doc::show_markdown_editor(
            file,
            title,
            clipboard,
            editor_plugin_actions,
            ui,
        );
    }

    show_code_canvas(file, title, clipboard, editor_plugin_actions, ui)
}

/// Renders a syntax-highlighted HTTP message canvas (editable for Repeater Request, read-only
/// for Repeater Response) with HTTP start-line, header, and content-type-aware body coloring.
#[allow(clippy::too_many_arguments)]
pub(crate) fn show_http_pane_canvas(
    editor: &mut FileTabState,
    text: &mut String,
    aria_label: &str,
    read_only: bool,
    copy_all_label: &str,
    plugin_target: ActionTarget,
    plugin_actions: &[ResolvedPluginMenuAction],
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    std::mem::swap(&mut editor.content, text);
    let outcome = show_code_canvas_core(
        editor,
        aria_label,
        read_only,
        true,
        false,
        copy_all_label,
        plugin_target,
        plugin_actions,
        clipboard,
        ui,
    );
    std::mem::swap(&mut editor.content, text);
    outcome
}

/// Renders the Winc-style frameless syntax-highlighted code canvas directly.
pub(crate) fn show_code_canvas(
    file: &mut FileTabState,
    title: &str,
    clipboard: &Clipboard,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    let label = format!("文件内容 {title}");
    show_code_canvas_core(
        file,
        &label,
        false,
        false,
        true,
        "复制",
        ActionTarget::Editor,
        editor_plugin_actions,
        clipboard,
        ui,
    )
}

#[allow(clippy::too_many_arguments)]
fn show_code_canvas_core(
    file: &mut FileTabState,
    aria_label: &str,
    read_only: bool,
    is_http_message: bool,
    show_save_item: bool,
    copy_all_label: &str,
    plugin_target: ActionTarget,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    let t = ui.theme();
    let is_dark = t.is_dark();

    file.clamp_offsets();
    let lang = if is_http_message {
        SyntaxLang::Http
    } else {
        SyntaxLang::from_path(&file.path)
    };
    let (http_body_start_line, http_body_lang) = if is_http_message {
        detect_http_body_section(&file.content)
    } else {
        (usize::MAX, SyntaxLang::Plain)
    };
    let bg_color = if is_dark {
        Color::hex(0x181c23)
    } else {
        Color::hex(0xffffff)
    };
    let current_line_bg = if is_dark {
        Color::hex(0x222733)
    } else {
        Color::hex(0xf5f8fe)
    };
    let gutter_fg = if is_dark {
        Color::hex(0x4b5059)
    } else {
        Color::hex(0xaeb3c2)
    };
    let gutter_active_fg = if is_dark {
        Color::hex(0xa1a3ab)
    } else {
        Color::hex(0x767a8a)
    };
    let caret_color = if is_dark {
        Color::hex(0xdfe1e5)
    } else {
        Color::hex(0x1e1f22)
    };
    let selection_bg = if is_dark {
        Color::hex(0x214283).alpha(0.85)
    } else {
        Color::hex(0xa6d2ff).alpha(0.50)
    };

    let mut save_clicked = false;
    let mut dirty_update: Option<bool> = None;

    // Precompute line start byte offsets (single linear pass, O(N) over bytes).
    let line_starts = compute_line_starts(&file.content);
    let line_count = line_starts.len().max(1);
    let digits = line_count.to_string().len().max(2);

    let (cursor_line_idx, _) = byte_to_line_col(&file.content, &line_starts, file.cursor);
    let sel_range = ordered_selection(file.anchor, file.cursor);
    let mut measured_metrics: Option<(f32, f32)> = None;
    let mut measured_viewport: (f32, f32) = (0.0, 0.0);
    let mut canvas_res: Option<cpui::Response> = None;
    let pointer_now = ui.pointer();
    let scroll_x = file.scroll_x;
    let scroll_y = file.scroll_y;
    let scrollbar_drag = file.scrollbar_drag_y;

    ui.column().fill().bg(bg_color).children(|ui| {
        if let Some(err) = &file.error {
            ui.row().w_fill().px(14).py(6).children(|ui| {
                ui.alert(format_args!("{err}")).danger();
            });
        }

        let mut canvas_theme = ui.theme();
        canvas_theme.ring = canvas_theme.ring.alpha(0.0);
        let res = ui.with_theme(canvas_theme, |ui| {
            ui.canvas(Sizing::FILL, Sizing::FILL)
                .focusable()
                .keys(&[
                    Key::Tab,
                    Key::Enter,
                    Key::Backspace,
                    Key::Delete,
                    Key::Left,
                    Key::Right,
                    Key::Up,
                    Key::Down,
                    Key::WordLeft,
                    Key::WordRight,
                    Key::Home,
                    Key::End,
                    Key::PageUp,
                    Key::PageDown,
                    Key::SelectAll,
                    Key::Copy,
                    Key::Cut,
                    Key::Undo,
                    Key::Redo,
                ])
                .ime()
                .aria_role(Role::MultilineTextInput)
                .aria_label(aria_label)
                .paint(|p| {
                p.opaque();
                let (w, h) = p.size();
                measured_viewport = (w, h);
                p.rect(Rect::new(0.0, 0.0, w, h), bg_color);

                let base_font = Font::mono(EDITOR_FONT_SIZE);
                let char_w = p.measure(base_font, "M").max(FALLBACK_CHAR_W);
                let line_h = EDITOR_LINE_HEIGHT;
                measured_metrics = Some((char_w, line_h));

                let gutter_w = gutter_width(digits, char_w);
                let text_origin_x = gutter_w + TEXT_LEFT_GAP;
                let text_y_off = ((line_h - EDITOR_FONT_SIZE) * 0.42).floor();

                let first_vis = ((scroll_y - TOP_PAD).max(0.0) / line_h).floor() as usize;
                let vis_rows = (h / line_h).ceil() as usize + 2;
                let last_vis = (first_vis + vis_rows).min(line_count);
                let focused = p.response().focused();
                let preedit = if focused {
                    p.ime().map(|ime| ime.preedit()).unwrap_or("")
                } else {
                    ""
                };

                let mut spans: Vec<HighlightSpan> = Vec::with_capacity(32);

                // 1) Current line subtle rounded pill highlight (exact Winc `#F5F8FE` / `#222733`)
                const LINE_HL_INSET: f32 = 6.0;
                if cursor_line_idx >= first_vis && cursor_line_idx < last_vis {
                    let cy = TOP_PAD + (cursor_line_idx as f32) * line_h - scroll_y;
                    if cy + line_h > 0.0 && cy < h {
                        p.rounded(
                            Rect::new(
                                LINE_HL_INSET,
                                cy,
                                (w - LINE_HL_INSET * 2.0).max(0.0),
                                line_h,
                            ),
                            4.0,
                            current_line_bg,
                        );
                    }
                }

                // 2) Visible lines: selection fill, syntax-highlighted text, and right-aligned gutter
                for line_idx in first_vis..last_vis {
                    let y = TOP_PAD + (line_idx as f32) * line_h - scroll_y;
                    if y + line_h < 0.0 || y > h {
                        continue;
                    }
                    let (ls, le) = line_byte_bounds(&file.content, &line_starts, line_idx);
                    let line_str = &file.content[ls..le];

                    // Selection highlight on this line
                    if let Some(ref sel) = sel_range
                        && sel.end > ls
                        && sel.start <= le
                    {
                        let s_in_line = sel.start.saturating_sub(ls).min(line_str.len());
                        let e_in_line = sel.end.saturating_sub(ls).min(line_str.len());
                        let x0 = text_origin_x + measure_prefix(p, base_font, &line_str[..s_in_line]) - scroll_x;
                        let mut x1 = text_origin_x + measure_prefix(p, base_font, &line_str[..e_in_line]) - scroll_x;
                        if sel.end > le {
                            x1 += char_w * 0.6;
                        }
                        let draw_x0 = x0.max(gutter_w);
                        let draw_x1 = x1.max(draw_x0);
                        if draw_x1 > draw_x0 {
                            p.rect(Rect::new(draw_x0, y, draw_x1 - draw_x0, line_h), selection_bg);
                        }
                    }

                    // Syntax-highlighted spans
                    if is_http_message {
                        highlight_http_document_line(
                            line_idx,
                            line_str,
                            http_body_start_line,
                            http_body_lang,
                            &mut spans,
                        );
                    } else {
                        highlight_line(lang, line_str, &mut spans);
                    }
                    let mut pen_x = text_origin_x - scroll_x;
                    for span in &spans {
                        let slice = &line_str[span.range.clone()];
                        let adv = measure_prefix(p, base_font, slice);
                        if pen_x + adv > gutter_w && pen_x < w {
                            let (color, italic) = token_style(span.kind, is_dark);
                            let mut font = base_font;
                            font.italic = italic;
                            p.text(font, (pen_x, y + text_y_off), slice, color);
                        }
                        pen_x += adv;
                    }

                    // Repaint gutter background behind line numbers so scrolled text never bleeds into gutter
                    p.rect(Rect::new(0.0, y, gutter_w, line_h), bg_color);
                    if line_idx == cursor_line_idx && gutter_w > LINE_HL_INSET + 4.0 {
                        // Preserve the 6px rounded left edge of Winc's active-line highlight pill
                        p.rounded(
                            Rect::new(LINE_HL_INSET, y, gutter_w - LINE_HL_INSET, line_h),
                            4.0,
                            current_line_bg,
                        );
                        p.rect(Rect::new(gutter_w - 4.0, y, 4.0, line_h), current_line_bg);
                    }

                    let num_str = (line_idx + 1).to_string();
                    let num_w = p.measure(base_font, &num_str);
                    let num_x = (gutter_w - GUTTER_RIGHT_PAD - num_w).max(GUTTER_LEFT_PAD * 0.5);
                    let num_color = if line_idx == cursor_line_idx {
                        gutter_active_fg
                    } else {
                        gutter_fg
                    };
                    p.text(base_font, (num_x, y + text_y_off), num_str, num_color);
                }

                // 3) Caret & IME preedit on active line (editable mode only)
                if focused && !read_only {
                    let cy = TOP_PAD + (cursor_line_idx as f32) * line_h - scroll_y;
                    if cy + line_h > 0.0 && cy < h {
                        let (ls, le) = line_byte_bounds(&file.content, &line_starts, cursor_line_idx);
                        let col_bytes = file.cursor.saturating_sub(ls).min(le - ls);
                        let cx = text_origin_x
                            + measure_prefix(p, base_font, &file.content[ls..ls + col_bytes])
                            - scroll_x;
                        if cx >= gutter_w - 2.0 && cx <= w {
                            if !preedit.is_empty() {
                                let pw = p.measure(base_font, preedit).max(char_w);
                                let pre_bg = if is_dark {
                                    Color::hex(0x283040)
                                } else {
                                    Color::hex(0xeef4ff)
                                };
                                p.rounded(Rect::new(cx, cy + 1.0, pw + 4.0, line_h - 2.0), 3.0, pre_bg);
                                p.text(base_font, (cx + 2.0, cy + text_y_off), preedit, caret_color);
                                p.line(
                                    (cx, cy + line_h - 1.5),
                                    (cx + pw + 4.0, cy + line_h - 1.5),
                                    1.5,
                                    t.accent,
                                );
                                p.ime_caret(Rect::new(cx + pw + 4.0, cy, 2.0, line_h));
                            } else {
                                p.rect(Rect::new(cx, cy + 2.0, 1.5, line_h - 4.0), caret_color);
                                p.ime_caret(Rect::new(cx, cy, 2.0, line_h));
                            }
                        }
                    }
                }

                // 4) Thin Winc overlay vertical scrollbar when content exceeds viewport height
                let content_h = TOP_PAD + (line_count as f32) * line_h + BOTTOM_PAD;
                if content_h > h + 1.0 && h > 24.0 {
                    let canvas_rect = p.response().rect();
                    let over_sb = pointer_now.is_some_and(|(px, _)| {
                        px >= canvas_rect.x + w - SCROLLBAR_TRACK_W && px <= canvas_rect.x + w
                    });
                    let active_sb = scrollbar_drag || over_sb;
                    let thumb_w = if active_sb { 6.0 } else { 4.0 };
                    let track_top = 6.0;
                    let track_h = (h - 12.0).max(16.0);
                    let thumb_h = (track_h * (h / content_h)).max(26.0).min(track_h);
                    let max_scroll = (content_h - h).max(1.0);
                    let ratio = (scroll_y / max_scroll).clamp(0.0, 1.0);
                    let thumb_y = track_top + ratio * (track_h - thumb_h);
                    let thumb_x = w - thumb_w - 3.0;
                    let thumb_color = if active_sb {
                        t.muted_foreground.alpha(if is_dark { 0.55 } else { 0.45 })
                    } else {
                        t.muted_foreground.alpha(if is_dark { 0.25 } else { 0.20 })
                    };
                    p.rounded(
                        Rect::new(thumb_x, thumb_y, thumb_w, thumb_h),
                        thumb_w * 0.5,
                        thumb_color,
                    );
                }

                // 5) Thin Winc overlay horizontal scrollbar when longest line overflows viewport
                let visible_text_w = (w - text_origin_x - SCROLLBAR_TRACK_W).max(0.0);
                let max_line_w = max_content_line_width(&file.content, char_w);
                if max_line_w > visible_text_w + 1.0 && visible_text_w > 32.0 {
                    let total_w = max_line_w + char_w * 3.0;
                    let max_sx = (total_w - visible_text_w).max(1.0);
                    let track_left = text_origin_x;
                    let track_w = (w - track_left - SCROLLBAR_TRACK_W).max(24.0);
                    let thumb_w = (track_w * (visible_text_w / total_w))
                        .max(28.0)
                        .min(track_w);
                    let ratio = (scroll_x / max_sx).clamp(0.0, 1.0);
                    let thumb_x = track_left + ratio * (track_w - thumb_w);
                    let thumb_h = 4.0;
                    let thumb_y = h - thumb_h - 3.0;
                    let thumb_color = t.muted_foreground.alpha(if is_dark { 0.25 } else { 0.20 });
                    p.rounded(
                        Rect::new(thumb_x, thumb_y, thumb_w, thumb_h),
                        thumb_h * 0.5,
                        thumb_color,
                    );
                }
            })
        });
        ui.grab(&res);
        canvas_res = Some(res);
    });

    let Some(res) = canvas_res else {
        return EditorCanvasOutcome::default();
    };

    if let Some(m) = measured_metrics {
        file.last_metrics = m;
    }
    let (char_w, line_h) = file.last_metrics;
    let rect = res.rect();
    let (vw, vh) = if measured_viewport.0 > 0.0 {
        measured_viewport
    } else {
        (rect.w, rect.h)
    };
    let gutter_w = gutter_width(digits, char_w);
    let text_origin_x = gutter_w + TEXT_LEFT_GAP;
    let content_h = TOP_PAD + (line_count as f32) * line_h + BOTTOM_PAD;
    let max_scroll_y = (content_h - vh).max(0.0);
    let visible_text_w = (vw - text_origin_x - SCROLLBAR_TRACK_W).max(0.0);
    let max_line_w = max_content_line_width(&file.content, char_w);
    let max_scroll_x = if max_line_w > visible_text_w + 1.0 {
        (max_line_w - visible_text_w + char_w * 3.0).max(0.0)
    } else {
        0.0
    };
    file.scroll_y = file.scroll_y.clamp(0.0, max_scroll_y);
    file.scroll_x = file.scroll_x.clamp(0.0, max_scroll_x);

    // Pointer cursor, scrollbar drag, and mouse selection
    let in_scrollbar = |px: f32| {
        max_scroll_y > 0.0
            && vw > SCROLLBAR_TRACK_W
            && px >= rect.x + vw - SCROLLBAR_TRACK_W
            && px <= rect.x + vw
    };

    if file.scrollbar_drag_y {
        let input = ui.input();
        if !input.down || input.released || input.cancel {
            file.scrollbar_drag_y = false;
        } else if let Some((_, py)) = ui.pointer()
            && vh > 12.0
        {
            let frac = ((py - rect.y - 6.0) / (vh - 12.0)).clamp(0.0, 1.0);
            file.scroll_y = (frac * max_scroll_y).round();
        }
    } else if res.hovered()
        && let Some((px, _)) = ui.pointer()
    {
        if in_scrollbar(px) || px < rect.x + gutter_w {
            ui.set_cursor(CursorIcon::Default);
        } else {
            ui.set_cursor(CursorIcon::Text);
        }
    }

    let point_to_byte =
        |px: f32, py: f32, scroll_x: f32, scroll_y: f32, content: &str, starts: &[usize]| -> usize {
            let rel_y = py - rect.y + scroll_y - TOP_PAD;
            let max_line = starts.len().saturating_sub(1);
            let raw_line = (rel_y / line_h).floor();
            if raw_line > max_line as f32 {
                // Clicking below the last line places caret at EOF (matches Winc & tests).
                return content.len();
            }
            let line_idx = raw_line.clamp(0.0, max_line as f32) as usize;
            let (ls, le) = line_byte_bounds(content, starts, line_idx);
            let line_str = &content[ls..le];
            let rel_x = (px - rect.x - text_origin_x + scroll_x).max(0.0);
            ls + byte_offset_for_x(line_str, rel_x, char_w)
        };

    // Press handling (scrollbar, gutter line select, Shift extend, or start caret/drag)
    if res.pressed()
        && ui.input().pressed
        && let Some((px, py)) = ui.pointer()
    {
        if in_scrollbar(px) {
            file.scrollbar_drag_y = true;
            if vh > 12.0 {
                let frac = ((py - rect.y - 6.0) / (vh - 12.0)).clamp(0.0, 1.0);
                file.scroll_y = (frac * max_scroll_y).round();
            }
        } else if px < rect.x + gutter_w {
            let rel_y = (py - rect.y + file.scroll_y - TOP_PAD).max(0.0);
            let line_idx = (rel_y / line_h)
                .floor()
                .clamp(0.0, line_starts.len().saturating_sub(1) as f32)
                as usize;
            let (ls, le) = line_byte_bounds(&file.content, &line_starts, line_idx);
            let next_start = if le < file.content.len() { le + 1 } else { le };
            file.anchor = ls;
            file.cursor = next_start;
            file.dragging = false;
            file.preferred_col = None;
        } else {
            let byte_pos = point_to_byte(
                px,
                py,
                file.scroll_x,
                file.scroll_y,
                &file.content,
                &line_starts,
            );
            file.cursor = byte_pos;
            if !ui.input().shift {
                file.anchor = byte_pos;
            }
            file.dragging = true;
            file.preferred_col = None;
        }
    }

    if file.dragging {
        let input = ui.input();
        if !input.down || input.released || input.cancel {
            file.dragging = false;
        } else if let Some((px, py)) = ui.pointer() {
            ui.set_cursor(CursorIcon::Text);
            file.cursor = point_to_byte(
                px,
                py,
                file.scroll_x,
                file.scroll_y,
                &file.content,
                &line_starts,
            );
            file.preferred_col = None;
        }
    }

    // Double-click selects word; triple-click selects entire line.
    if res.clicks() >= 2
        && let Some((px, py)) = ui.pointer()
        && !in_scrollbar(px)
        && px >= rect.x + gutter_w
    {
        let byte_pos = point_to_byte(
            px,
            py,
            file.scroll_x,
            file.scroll_y,
            &file.content,
            &line_starts,
        );
        let (line_idx, _) = byte_to_line_col(&file.content, &line_starts, byte_pos);
        let (ls, le) = line_byte_bounds(&file.content, &line_starts, line_idx);
        if res.clicks() >= 3 {
            file.anchor = ls;
            file.cursor = if le < file.content.len() { le + 1 } else { le };
        } else {
            let (ws, we) = word_range_in_line(&file.content[ls..le], byte_pos.saturating_sub(ls));
            file.anchor = ls + ws;
            file.cursor = ls + we;
        }
        file.dragging = false;
        file.preferred_col = None;
    }

    // Smooth wheel / trackpad scrolling (cpui: scroll > 0 = down, scroll_x > 0 = right)
    if res.hovered() {
        let sy = ui.input().scroll;
        let sx = ui.input().scroll_x;
        if sy.abs() > f32::EPSILON && max_scroll_y > 0.0 {
            file.scroll_y = (file.scroll_y + sy).clamp(0.0, max_scroll_y);
        }
        if sx.abs() > f32::EPSILON && max_scroll_x > 0.0 {
            file.scroll_x = (file.scroll_x + sx).clamp(0.0, max_scroll_x);
        }
    }

    // Keyboard / IME / Context Menu actions
    let mut edited = false;
    let mut moved = false;
    let mut want_copy = false;
    let mut want_cut = false;
    let mut want_paste = false;
    let mut want_select_all = false;
    let mut want_undo = false;
    let mut want_redo = false;

    if res.focused() {
        let mut ime_pasted = false;
        if !read_only
            && let Some(ime) = ui.ime_on(&res)
        {
            ime_pasted = ime.pasted();
            if !ime.text().is_empty() {
                let normalized = ime.text().replace("\r\n", "\n").replace('\r', "\n");
                push_undo(file);
                replace_selection(file, &normalized);
                edited = true;
                moved = true;
            }
        }

        let shift = ui.input().shift;
        if !read_only && ui.take_key(Key::Tab) {
            push_undo(file);
            if shift {
                unindent_selected_lines(file);
            } else if ordered_selection(file.anchor, file.cursor)
                .is_some_and(|r| file.content[r].contains('\n'))
            {
                indent_selected_lines(file);
            } else {
                replace_selection(file, "  ");
            }
            edited = true;
            moved = true;
        }

        if !read_only && ui.key_pressed_on(&res, Key::Enter) {
            push_undo(file);
            let indent = current_line_indent(&file.content, file.cursor.min(file.anchor));
            let mut insertion = String::with_capacity(1 + indent.len());
            insertion.push('\n');
            insertion.push_str(indent);
            replace_selection(file, &insertion);
            edited = true;
            moved = true;
        }

        if !read_only && ui.key_pressed_on(&res, Key::Backspace) {
            let word_del = ui.input().command || ui.input().shortcuts.iter().any(|s| {
                matches!(s.key, KeyCode::Named(Key::Backspace)) && (s.mods.alt || s.mods.ctrl)
            });
            if word_del && cfg!(target_os = "macos") && ui.input().command {
                // Cmd+Backspace deletes to line start
                let starts = compute_line_starts(&file.content);
                let (li, _) = byte_to_line_col(&file.content, &starts, file.cursor);
                let ls = starts[li];
                if file.cursor > ls || file.anchor != file.cursor {
                    push_undo(file);
                    if file.anchor == file.cursor {
                        file.anchor = ls;
                    }
                    replace_selection(file, "");
                    edited = true;
                    moved = true;
                }
            } else if ordered_selection(file.anchor, file.cursor).is_some() {
                push_undo(file);
                replace_selection(file, "");
                edited = true;
                moved = true;
            } else if file.cursor > 0 {
                push_undo(file);
                let prev = if word_del {
                    prev_word_boundary(&file.content, file.cursor)
                } else {
                    prev_char_boundary(&file.content, file.cursor)
                };
                file.anchor = prev;
                replace_selection(file, "");
                edited = true;
                moved = true;
            }
        }

        if !read_only && ui.key_pressed_on(&res, Key::Delete) {
            if ordered_selection(file.anchor, file.cursor).is_some() {
                push_undo(file);
                replace_selection(file, "");
                edited = true;
                moved = true;
            } else if file.cursor < file.content.len() {
                push_undo(file);
                let next = next_char_boundary(&file.content, file.cursor);
                file.anchor = next;
                replace_selection(file, "");
                edited = true;
                moved = true;
            }
        }

        if ui.key_pressed_on(&res, Key::Left) {
            if !shift && let Some(sel) = ordered_selection(file.anchor, file.cursor) {
                file.cursor = sel.start;
                file.anchor = sel.start;
            } else {
                file.cursor = prev_char_boundary(&file.content, file.cursor);
                if !shift {
                    file.anchor = file.cursor;
                }
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::Right) {
            if !shift && let Some(sel) = ordered_selection(file.anchor, file.cursor) {
                file.cursor = sel.end;
                file.anchor = sel.end;
            } else {
                file.cursor = next_char_boundary(&file.content, file.cursor);
                if !shift {
                    file.anchor = file.cursor;
                }
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::WordLeft) {
            file.cursor = prev_word_boundary(&file.content, file.cursor);
            if !shift {
                file.anchor = file.cursor;
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::WordRight) {
            file.cursor = next_word_boundary(&file.content, file.cursor);
            if !shift {
                file.anchor = file.cursor;
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::Home) {
            let starts = compute_line_starts(&file.content);
            let (li, _) = byte_to_line_col(&file.content, &starts, file.cursor);
            let (ls, le) = line_byte_bounds(&file.content, &starts, li);
            let first_non_ws = ls
                + file.content[ls..le]
                    .bytes()
                    .position(|b| !b.is_ascii_whitespace())
                    .unwrap_or(0);
            file.cursor = if file.cursor == first_non_ws { ls } else { first_non_ws };
            if !shift {
                file.anchor = file.cursor;
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::End) {
            let starts = compute_line_starts(&file.content);
            let (li, _) = byte_to_line_col(&file.content, &starts, file.cursor);
            let (_, le) = line_byte_bounds(&file.content, &starts, li);
            file.cursor = le;
            if !shift {
                file.anchor = file.cursor;
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::Up) {
            move_vertical(file, -1, shift);
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::Down) {
            move_vertical(file, 1, shift);
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::PageUp) {
            let step = ((vh / line_h).floor() as isize).max(1);
            move_vertical(file, -step, shift);
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::PageDown) {
            let step = ((vh / line_h).floor() as isize).max(1);
            move_vertical(file, step, shift);
            moved = true;
        }

        if ui.key_pressed_on(&res, Key::SelectAll) {
            want_select_all = true;
        }
        if ui.key_pressed_on(&res, Key::Copy) {
            want_copy = true;
        }
        if !read_only && ui.key_pressed_on(&res, Key::Cut) {
            want_cut = true;
        }
        if !read_only && ui.key_pressed_on(&res, Key::Undo) {
            want_undo = true;
        }
        if !read_only && ui.key_pressed_on(&res, Key::Redo) {
            want_redo = true;
        }

        for sc in &ui.input().shortcuts {
            let cmd = if cfg!(target_os = "macos") {
                sc.mods.cmd && !sc.mods.ctrl && !sc.mods.alt
            } else {
                sc.mods.ctrl && !sc.mods.cmd && !sc.mods.alt
            };
            if !cmd {
                continue;
            }
            if let KeyCode::Char(c) = sc.key {
                match (c.to_ascii_lowercase(), sc.mods.shift) {
                    ('a', false) => want_select_all = true,
                    ('c', false) => want_copy = true,
                    ('x', false) if !read_only => want_cut = true,
                    ('v', false) if !read_only && !ime_pasted => want_paste = true,
                    ('z', false) if !read_only => want_undo = true,
                    ('z', true) | ('y', false) if !read_only => want_redo = true,
                    _ => {}
                }
            }
        }
    }

    let selected_text =
        ordered_selection(file.anchor, file.cursor).map(|r| file.content[r].to_owned());
    let has_sel = selected_text.is_some();
    let can_undo = !read_only && !file.undo_stack.is_empty();
    let can_redo = !read_only && !file.redo_stack.is_empty();
    let mut plugin_action: Option<(PluginMenuInvocation, Option<String>)> = None;
    ui.context_menu(&res).children(|ui| {
        if !read_only {
            if ui.menu_item("撤销").disabled(!can_undo).clicked() {
                want_undo = true;
            }
            if ui.menu_item("重做").disabled(!can_redo).clicked() {
                want_redo = true;
            }
            ui.menu_separator();
            if ui
                .menu_item("剪切")
                .icon(IconName::Scissors)
                .disabled(!has_sel)
                .clicked()
            {
                want_cut = true;
            }
        }
        let copy_label = if has_sel {
            "复制选中内容"
        } else {
            copy_all_label
        };
        if ui.menu_item(copy_label).icon(IconName::Copy).clicked() {
            want_copy = true;
        }
        if !read_only && ui.menu_item("粘贴").icon(IconName::Clipboard).clicked() {
            want_paste = true;
        }
        if ui.menu_item("全选").clicked() {
            want_select_all = true;
        }
        if let Some(inv) = show_plugin_menu_items(
            ui,
            plugin_target,
            editor_plugin_actions,
            has_sel,
            true,
        ) {
            plugin_action = Some((inv, selected_text.clone()));
        }
        if show_save_item {
            ui.menu_separator();
            if ui
                .menu_item("保存")
                .icon(IconName::Save)
                .disabled(!file.dirty)
                .clicked()
            {
                save_clicked = true;
            }
        }
    });

    if want_select_all {
        file.anchor = 0;
        file.cursor = file.content.len();
        file.preferred_col = None;
    }
    if want_copy {
        if let Some(sel) = ordered_selection(file.anchor, file.cursor) {
            clipboard.write_text(ui, &file.content[sel]);
        } else if is_http_message {
            clipboard.write_text(ui, &file.content);
        } else {
            // Winc/VSCode convention: copy current line when no selection.
            let starts = compute_line_starts(&file.content);
            let (li, _) = byte_to_line_col(&file.content, &starts, file.cursor);
            let (ls, le) = line_byte_bounds(&file.content, &starts, li);
            let mut line_copy = file.content[ls..le].to_owned();
            line_copy.push('\n');
            clipboard.write_text(ui, &line_copy);
        }
    }
    if want_cut && let Some(sel) = ordered_selection(file.anchor, file.cursor) {
        clipboard.write_text(ui, &file.content[sel]);
        push_undo(file);
        replace_selection(file, "");
        edited = true;
        moved = true;
    }
    if want_paste
        && let Some(text) = clipboard.read_text(ui)
        && !text.is_empty()
    {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        push_undo(file);
        replace_selection(file, &normalized);
        edited = true;
        moved = true;
    }
    if want_undo && let Some(prev) = file.undo_stack.pop() {
        file.redo_stack.push(EditorSnapshot {
            content: file.content.clone(),
            cursor: file.cursor,
            anchor: file.anchor,
        });
        file.content = prev.content;
        file.cursor = prev.cursor;
        file.anchor = prev.anchor;
        file.clamp_offsets();
        file.preferred_col = None;
        edited = true;
        moved = true;
    }
    if want_redo && let Some(next) = file.redo_stack.pop() {
        file.undo_stack.push(EditorSnapshot {
            content: file.content.clone(),
            cursor: file.cursor,
            anchor: file.anchor,
        });
        file.content = next.content;
        file.cursor = next.cursor;
        file.anchor = next.anchor;
        file.clamp_offsets();
        file.preferred_col = None;
        edited = true;
        moved = true;
    }

    if edited {
        let now_dirty = file.content != file.saved_content;
        if now_dirty != file.dirty {
            file.dirty = now_dirty;
            dirty_update = Some(now_dirty);
        }
    }

    if moved && vh > 0.0 && vw > 0.0 {
        ensure_caret_visible(file, vw, vh, char_w, line_h);
    }

    EditorCanvasOutcome {
        dirty_changed: dirty_update,
        edited,
        save_clicked,
        plugin_action,
        markdown_link: None,
    }
}

fn gutter_width(digits: usize, char_w: f32) -> f32 {
    (GUTTER_LEFT_PAD + (digits as f32) * char_w + GUTTER_RIGHT_PAD).max(46.0)
}

fn measure_prefix(p: &cpui::Painter<'_>, font: Font, s: &str) -> f32 {
    if s.is_empty() {
        0.0
    } else {
        p.measure(font, s)
    }
}

fn compute_line_starts(content: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in content.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn line_byte_bounds(content: &str, starts: &[usize], line_idx: usize) -> (usize, usize) {
    let start = starts[line_idx];
    let mut end = if line_idx + 1 < starts.len() {
        starts[line_idx + 1].saturating_sub(1)
    } else {
        content.len()
    };
    if end > start && content.as_bytes().get(end - 1) == Some(&b'\r') {
        end -= 1;
    }
    (start, end)
}

fn byte_to_line_col(content: &str, starts: &[usize], byte_pos: usize) -> (usize, usize) {
    let pos = byte_pos.min(content.len());
    let line_idx = match starts.binary_search(&pos) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    };
    let ls = starts[line_idx];
    let col = content[ls..pos].chars().count();
    (line_idx, col)
}

fn ordered_selection(anchor: usize, cursor: usize) -> Option<Range<usize>> {
    if anchor == cursor {
        None
    } else if anchor < cursor {
        Some(anchor..cursor)
    } else {
        Some(cursor..anchor)
    }
}

fn line_visual_width(line: &str, char_w: f32) -> f32 {
    if line.is_ascii() && !line.contains('\t') {
        return (line.len() as f32) * char_w;
    }
    let mut acc = 0.0f32;
    for ch in line.chars() {
        acc += if ch == '\t' {
            char_w * 2.0
        } else if ch.is_ascii() {
            char_w
        } else {
            char_w * 1.9
        };
    }
    acc
}

fn max_content_line_width(content: &str, char_w: f32) -> f32 {
    let mut max_w = 0.0f32;
    for raw in content.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let w = line_visual_width(line, char_w);
        if w > max_w {
            max_w = w;
        }
    }
    max_w
}

fn byte_offset_for_x(line: &str, rel_x: f32, char_w: f32) -> usize {
    let mut acc = 0.0f32;
    for (idx, ch) in line.char_indices() {
        let w = if ch == '\t' {
            char_w * 2.0
        } else if ch.is_ascii() {
            char_w
        } else {
            char_w * 1.9
        };
        if rel_x < acc + w * 0.5 {
            return idx;
        }
        acc += w;
    }
    line.len()
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn word_range_in_line(line: &str, byte_in_line: usize) -> (usize, usize) {
    if line.is_empty() {
        return (0, 0);
    }
    let pos = byte_in_line.min(line.len());
    let mut cur = pos;
    if cur == line.len() {
        cur = prev_char_boundary(line, cur);
    }
    let Some(ch) = line[cur..].chars().next() else {
        return (pos, pos);
    };
    let want_word = is_word_char(ch);
    let mut start = cur;
    while start > 0 {
        let prev = prev_char_boundary(line, start);
        if line[prev..start]
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && is_word_char(c) == want_word)
        {
            start = prev;
        } else {
            break;
        }
    }
    let mut end = next_char_boundary(line, cur);
    while end < line.len() {
        if line[end..]
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && is_word_char(c) == want_word)
        {
            end = next_char_boundary(line, end);
        } else {
            break;
        }
    }
    (start, end)
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    if i == 0 {
        return 0;
    }
    i -= 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    if i >= s.len() {
        return s.len();
    }
    i += 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn prev_word_boundary(s: &str, idx: usize) -> usize {
    let mut i = prev_char_boundary(s, idx);
    while i > 0 && s[i..].chars().next().is_some_and(char::is_whitespace) {
        i = prev_char_boundary(s, i);
    }
    let want_word = s[i..].chars().next().is_some_and(is_word_char);
    while i > 0 {
        let p = prev_char_boundary(s, i);
        if s[p..i]
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && is_word_char(c) == want_word)
        {
            i = p;
        } else {
            break;
        }
    }
    i
}

fn next_word_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i < s.len() && s[i..].chars().next().is_some_and(char::is_whitespace) {
        i = next_char_boundary(s, i);
    }
    let want_word = s[i..].chars().next().is_some_and(is_word_char);
    while i < s.len() {
        if s[i..]
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && is_word_char(c) == want_word)
        {
            i = next_char_boundary(s, i);
        } else {
            break;
        }
    }
    i
}

fn push_undo(file: &mut FileTabState) {
    if file.undo_stack.len() >= MAX_UNDO_HISTORY {
        file.undo_stack.remove(0);
    }
    file.undo_stack.push(EditorSnapshot {
        content: file.content.clone(),
        cursor: file.cursor,
        anchor: file.anchor,
    });
    file.redo_stack.clear();
}

fn replace_selection(file: &mut FileTabState, replacement: &str) {
    let (start, end) = if file.anchor <= file.cursor {
        (file.anchor, file.cursor)
    } else {
        (file.cursor, file.anchor)
    };
    file.content.replace_range(start..end, replacement);
    let next = start + replacement.len();
    file.cursor = next;
    file.anchor = next;
    file.preferred_col = None;
}

fn current_line_indent(content: &str, pos: usize) -> &str {
    let clamped = pos.min(content.len());
    let ls = content[..clamped].rfind('\n').map_or(0, |i| i + 1);
    let rest = &content[ls..clamped];
    let ws_len = rest
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &rest[..ws_len]
}

fn indent_selected_lines(file: &mut FileTabState) {
    let (sel_start, sel_end) = if file.anchor <= file.cursor {
        (file.anchor, file.cursor)
    } else {
        (file.cursor, file.anchor)
    };
    let line_start = file.content[..sel_start].rfind('\n').map_or(0, |i| i + 1);
    let mut out = String::with_capacity(file.content.len() + 32);
    out.push_str(&file.content[..line_start]);
    let mut added_before_start = 0usize;
    let mut total_added = 0usize;
    for (idx, seg) in file.content[line_start..sel_end].split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("  ");
        out.push_str(seg);
        if idx == 0 {
            added_before_start = 2;
        }
        total_added += 2;
    }
    out.push_str(&file.content[sel_end..]);
    file.content = out;
    file.anchor = sel_start + added_before_start;
    file.cursor = sel_end + total_added;
}

fn unindent_selected_lines(file: &mut FileTabState) {
    let (sel_start, sel_end) = if file.anchor <= file.cursor {
        (file.anchor, file.cursor)
    } else {
        (file.cursor, file.anchor)
    };
    let line_start = file.content[..sel_start].rfind('\n').map_or(0, |i| i + 1);
    let mut out = String::with_capacity(file.content.len());
    out.push_str(&file.content[..line_start]);
    let mut removed_first = 0usize;
    let mut total_removed = 0usize;
    for (idx, seg) in file.content[line_start..sel_end].split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let strip = if seg.starts_with("  ") {
            2
        } else if seg.starts_with(' ') || seg.starts_with('\t') {
            1
        } else {
            0
        };
        out.push_str(&seg[strip..]);
        if idx == 0 {
            removed_first = strip;
        }
        total_removed += strip;
    }
    out.push_str(&file.content[sel_end..]);
    file.content = out;
    file.anchor = sel_start.saturating_sub(removed_first).max(line_start);
    file.cursor = sel_end.saturating_sub(total_removed).max(line_start);
}

fn move_vertical(file: &mut FileTabState, delta: isize, extend: bool) {
    let starts = compute_line_starts(&file.content);
    let (cur_line, cur_col) = byte_to_line_col(&file.content, &starts, file.cursor);
    let target_col = file.preferred_col.unwrap_or(cur_col);
    file.preferred_col = Some(target_col);
    let max_line = starts.len().saturating_sub(1) as isize;
    let next_line = (cur_line as isize + delta).clamp(0, max_line) as usize;
    let (ls, le) = line_byte_bounds(&file.content, &starts, next_line);
    let line_str = &file.content[ls..le];
    let byte_off = line_str
        .char_indices()
        .nth(target_col)
        .map_or(line_str.len(), |(idx, _)| idx);
    file.cursor = ls + byte_off;
    if !extend {
        file.anchor = file.cursor;
    }
}

fn ensure_caret_visible(file: &mut FileTabState, vw: f32, vh: f32, char_w: f32, line_h: f32) {
    let starts = compute_line_starts(&file.content);
    let line_count = starts.len().max(1);
    let (li, _) = byte_to_line_col(&file.content, &starts, file.cursor);
    let cy = TOP_PAD + (li as f32) * line_h;
    if cy < file.scroll_y + TOP_PAD {
        file.scroll_y = (cy - TOP_PAD).max(0.0);
    } else if cy + line_h > file.scroll_y + vh - 8.0 {
        let max_scroll = (TOP_PAD + (line_count as f32) * line_h + BOTTOM_PAD - vh).max(0.0);
        file.scroll_y = (cy + line_h - vh + 12.0).clamp(0.0, max_scroll);
    }

    let gutter_w = gutter_width(line_count.to_string().len().max(2), char_w);
    let text_w = (vw - gutter_w - TEXT_LEFT_GAP - SCROLLBAR_TRACK_W).max(40.0);
    let (ls, le) = line_byte_bounds(&file.content, &starts, li);
    let col_bytes = file.cursor.saturating_sub(ls).min(le - ls);
    let cx = line_visual_width(&file.content[ls..ls + col_bytes], char_w);
    let max_line_w = max_content_line_width(&file.content, char_w);
    let max_scroll_x = if max_line_w > text_w + 1.0 {
        (max_line_w - text_w + char_w * 3.0).max(0.0)
    } else {
        0.0
    };
    if cx < file.scroll_x {
        file.scroll_x = (cx - char_w * 4.0).clamp(0.0, max_scroll_x);
    } else if cx > file.scroll_x + text_w - char_w * 2.0 {
        file.scroll_x = (cx - text_w + char_w * 6.0).clamp(0.0, max_scroll_x);
    } else {
        file.scroll_x = file.scroll_x.clamp(0.0, max_scroll_x);
    }
}
