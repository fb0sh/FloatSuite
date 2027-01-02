//! Interactive Winc-style PTY terminal canvas view shared between Terminal tabs and the
//! floating bottom terminal panel.
//!
//! Features:
//! - Winc Light/Dark ANSI 16 + 256 + 24-bit TrueColor palettes with bold/dim/italic/underline/wide
//!   character rendering and batched paint coalescing
//! - Native mouse text selection (click-drag, double-click word, triple-click line, Shift-extend),
//!   I-beam cursor, and selection-aware copy
//! - Zero-resize overlay scrollbar (draggable) and floating "jump to bottom" pill
//! - Full terminal protocol support: bracketed paste, application cursor keys, alternate-screen
//!   wheel-to-arrow translation, full Ctrl+A..Z, word-editing chords, and F1..F12

use std::sync::Arc;
use std::time::Duration;

use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, KeyCode, Rect, Sizing, Ui};
use floatsuite_terminal::{TerminalCell, TerminalColor, TerminalSnapshot};

use crate::actions::Cmd;
use crate::backend::BackendBridge;
use crate::clipboard::Clipboard;
use crate::state::{TerminalSelection, TerminalTabState};

const TERMINAL_FONT_SIZE: f32 = 13.0;
const TERMINAL_LINE_HEIGHT: f32 = 20.0;
const PADDING_X: f32 = 14.0;
const PADDING_Y: f32 = 8.0;
const PADDING_RIGHT: f32 = 8.0;
const SCROLLBAR_TRACK_W: f32 = 12.0;
const FALLBACK_CHAR_W: f32 = 7.8;
const SCROLL_PIXELS_PER_LINE: f32 = 20.0;
const MAX_COALESCED_SPACES: usize = 4;
/// Exponential smoothing time constant (seconds) for notched mouse-wheel easing, matching cpui's
/// native smooth wheel glide feel instead of snapping whole lines like Up/Down arrow keys.
const WHEEL_SMOOTH_TAU_SECS: f32 = 0.045;

#[derive(Debug, Clone, Copy)]
struct CachedBgSpan {
    row: u16,
    start_col: u16,
    len: u16,
    bg: Color,
}

#[derive(Debug, Clone, Copy)]
struct CachedTextRun {
    row: u16,
    start_col: u16,
    span_cols: u16,
    fg: Color,
    bold: bool,
    italic: bool,
    underline: bool,
    text_start: u32,
    text_end: u32,
}

#[derive(Debug, Default)]
struct CachedTerminalPaint {
    bg_spans: Vec<CachedBgSpan>,
    text_runs: Vec<CachedTextRun>,
    /// Pre-coalesced spans & runs for `snapshot.peek_top_row` (1 line above row 0 during sub-row scroll).
    peek_bg_spans: Vec<CachedBgSpan>,
    peek_text_runs: Vec<CachedTextRun>,
    text_arena: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TerminalPaintCacheKey {
    revision: u64,
    scrollback_offset: usize,
    is_dark: bool,
    rows: u16,
    cols: u16,
    valid: bool,
}

#[derive(Debug, Default)]
struct TerminalPaintCacheState {
    key: TerminalPaintCacheKey,
    paint: Arc<CachedTerminalPaint>,
    run_buf: String,
}

fn rebuild_terminal_paint_cache(
    cache: &mut TerminalPaintCacheState,
    key: TerminalPaintCacheKey,
    snapshot: &TerminalSnapshot,
    default_fg: Color,
    default_bg: Color,
    is_dark: bool,
) {
    let dst = if let Some(inner) = Arc::get_mut(&mut cache.paint) {
        inner.bg_spans.clear();
        inner.text_runs.clear();
        inner.peek_bg_spans.clear();
        inner.peek_text_runs.clear();
        inner.text_arena.clear();
        inner
    } else {
        cache.paint = Arc::new(CachedTerminalPaint::default());
        Arc::get_mut(&mut cache.paint).expect("fresh Arc is unique")
    };

    let snap_cols_u = usize::from(snapshot.cols);
    if cache.run_buf.capacity() < snap_cols_u.min(256) {
        cache.run_buf.reserve(snap_cols_u.min(256));
    }

    for row in 0..snapshot.rows {
        let row_start = usize::from(row) * snap_cols_u;
        let row_end = (row_start + snap_cols_u).min(snapshot.cells.len());
        let row_cells = &snapshot.cells[row_start..row_end];

        emit_row_bg_spans(
            row_cells,
            default_fg,
            default_bg,
            is_dark,
            |start_col, len, bg| {
                dst.bg_spans.push(CachedBgSpan {
                    row,
                    start_col,
                    len,
                    bg,
                });
            },
        );

        emit_row_text_runs(
            row_cells,
            default_fg,
            default_bg,
            is_dark,
            &mut cache.run_buf,
            |start_col, span_cols, fg, bold, italic, underline, text| {
                let text_start = dst.text_arena.len() as u32;
                dst.text_arena.push_str(text);
                let text_end = dst.text_arena.len() as u32;
                dst.text_runs.push(CachedTextRun {
                    row,
                    start_col,
                    span_cols,
                    fg,
                    bold,
                    italic,
                    underline,
                    text_start,
                    text_end,
                });
            },
        );
    }

    if !snapshot.peek_top_row.is_empty() {
        emit_row_bg_spans(
            &snapshot.peek_top_row,
            default_fg,
            default_bg,
            is_dark,
            |start_col, len, bg| {
                dst.peek_bg_spans.push(CachedBgSpan {
                    row: 0,
                    start_col,
                    len,
                    bg,
                });
            },
        );
        emit_row_text_runs(
            &snapshot.peek_top_row,
            default_fg,
            default_bg,
            is_dark,
            &mut cache.run_buf,
            |start_col, span_cols, fg, bold, italic, underline, text| {
                let text_start = dst.text_arena.len() as u32;
                dst.text_arena.push_str(text);
                let text_end = dst.text_arena.len() as u32;
                dst.peek_text_runs.push(CachedTextRun {
                    row: 0,
                    start_col,
                    span_cols,
                    fg,
                    bold,
                    italic,
                    underline,
                    text_start,
                    text_end,
                });
            },
        );
    }

    cache.key = key;
}

/// Interaction events reported by a rendered terminal pane.
#[derive(Debug, Default, Clone, Copy)]
pub struct TerminalPaneEvents {
    pub respawn: bool,
    pub close: bool,
    pub new_terminal: bool,
    pub focused: bool,
}

/// Renders a terminal pane backed by `term.session`.
pub fn show_terminal_pane(
    term: &mut TerminalTabState,
    _backend: &BackendBridge,
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
) -> TerminalPaneEvents {
    let mut events = TerminalPaneEvents::default();

    if let Some(err) = term.error.as_deref() {
        ui.column().fill().center().gap(10).p(16).children(|ui| {
            ui.text(format_args!("{err}")).text_sm().muted();
            if ui.button("重试").outline().small().clicked() {
                events.respawn = true;
            }
        });
        return events;
    }

    if term.session.is_none() {
        ui.column().fill().center().gap(10).children(|ui| {
            ui.text("终端会话未启动").text_sm().muted();
            if ui.button("启动终端").outline().small().clicked() {
                events.respawn = true;
            }
        });
        return events;
    }

    // Reuse `TerminalSnapshot`'s `cells` Vec in-place via `snapshot_into` when PTY revision advances.
    term.refresh_snapshot();

    // Advance pixel-smooth scrollback & mouse-wheel easing BEFORE building the paint cache so
    // `scroll_px`, `frac_px`, `scrollback_offset`, and `peek_top_row` stay 100% frame-coherent
    // with zero 1-frame snap or row-boundary flicker.
    let pointer_now = ui.pointer();
    let line_h_now = term.last_cell_metrics.1.max(1.0);
    let now_elapsed = ui.elapsed();
    // Only advance `dt_secs` when the frame clock actually progressed so cpui's same-frame
    // multi-pass convergence (identical `ui.elapsed()`) never double-steps smooth wheel easing.
    let same_frame_pass = term.scroll_last_frame == Some(now_elapsed);
    let dt_secs = if same_frame_pass {
        0.0
    } else {
        let prev = term.scroll_last_frame.replace(now_elapsed);
        prev.map(|p| now_elapsed.saturating_sub(p).as_secs_f32())
            .unwrap_or(1.0 / 60.0)
    };

    let (init_sb_len, init_alt, init_mouse_rep, init_mouse_sgr, init_app_cursor, init_exited, init_rows, init_cols) =
        term.cached_snapshot
            .as_ref()
            .map(|s| {
                (
                    s.scrollback_len,
                    s.alternate_screen,
                    s.mouse_reporting,
                    s.mouse_sgr,
                    s.application_cursor,
                    s.exited,
                    s.rows,
                    s.cols,
                )
            })
            .unwrap_or((0, false, false, false, false, false, 24, 80));

    let max_scroll_px = (init_sb_len as f32) * line_h_now;
    let hovered_canvas = term.last_canvas_rect.is_some_and(|r| {
        pointer_now
            .is_some_and(|(px, py)| px >= r.x && px <= r.x + r.w && py >= r.y && py <= r.y + r.h)
    });

    if hovered_canvas && ui.input().scroll.abs() > f32::EPSILON {
        let raw_scroll = ui.input().scroll;
        let is_notched = ui.input().scroll_notches;
        if (init_mouse_rep || init_alt) && !init_exited {
            // TUI apps with mouse reporting enabled (vim, tmux, htop, pi, claude, lazygit) receive
            // native SGR/X10 wheel events at the hovered cell; non-mouse alternate-screen apps
            // (less, man) fall back to Up/Down arrows.
            let lines = accumulate_scroll_lines(&mut term.scroll_accum, raw_scroll);
            if lines != 0 {
                let count = lines.unsigned_abs().min(8);
                let mut buf = Vec::with_capacity(count * 16);
                if init_mouse_rep {
                    let (cell_r, cell_c) = term
                        .last_canvas_rect
                        .zip(pointer_now)
                        .map(|(r, (px, py))| {
                            let cw = term.last_cell_metrics.0.max(1.0);
                            let col = ((px - r.x - PADDING_X).max(0.0) / cw)
                                .floor()
                                .clamp(0.0, f32::from(init_cols.saturating_sub(1)))
                                as u16;
                            let row = ((py - r.y - PADDING_Y).max(0.0) / line_h_now)
                                .floor()
                                .clamp(0.0, f32::from(init_rows.saturating_sub(1)))
                                as u16;
                            (row, col)
                        })
                        .unwrap_or((0, 0));
                    encode_mouse_wheel_sequence(
                        &mut buf,
                        lines < 0,
                        count,
                        cell_r,
                        cell_c,
                        init_mouse_sgr,
                    );
                } else {
                    let seq = if lines < 0 {
                        if init_app_cursor { b"\x1bOA" } else { b"\x1b[A" }
                    } else if init_app_cursor {
                        b"\x1bOB"
                    } else {
                        b"\x1b[B"
                    };
                    for _ in 0..count {
                        buf.extend_from_slice(seq);
                    }
                }
                if let Some(session) = &term.session {
                    let _ = session.write_bytes(&buf);
                }
            }
        } else if max_scroll_px > 0.0 {
            // Primary screen: continuous sub-pixel scrollback.
            // Trackpad gestures track 1:1 with zero latency; notched mouse wheels ease smoothly
            // toward `scroll_target_px` matching cpui/Winc's native wheel glide.
            let delta_up = -raw_scroll;
            term.scroll_target_px = (term.scroll_target_px + delta_up).clamp(0.0, max_scroll_px);
            if !is_notched || !ui.theme().motion_effects.scroll {
                term.scroll_px = term.scroll_target_px;
            } else {
                if !same_frame_pass {
                    step_smooth_scroll(&mut term.scroll_px, term.scroll_target_px, dt_secs);
                }
                if (term.scroll_target_px - term.scroll_px).abs() > 0.25 {
                    ui.request_repaint_after(Duration::from_millis(16));
                }
            }
            if term.scroll_px > 0.0 {
                term.selection = None;
            }
        } else {
            term.scroll_px = 0.0;
            term.scroll_target_px = 0.0;
        }
    } else if !init_alt && max_scroll_px > 0.0 {
        term.scroll_target_px = term.scroll_target_px.clamp(0.0, max_scroll_px);
        term.scroll_px = term.scroll_px.clamp(0.0, max_scroll_px);
        if (term.scroll_target_px - term.scroll_px).abs() > 0.25 {
            if !ui.theme().motion_effects.scroll {
                term.scroll_px = term.scroll_target_px;
            } else {
                if !same_frame_pass {
                    step_smooth_scroll(&mut term.scroll_px, term.scroll_target_px, dt_secs);
                }
                if (term.scroll_target_px - term.scroll_px).abs() > 0.25 {
                    ui.request_repaint_after(Duration::from_millis(16));
                }
            }
        }
    } else {
        term.scroll_px = 0.0;
        term.scroll_target_px = 0.0;
    }

    // Sync integer base row into vt100 immediately before painting so `snapshot` + `peek_top_row`
    // match `frac_px` on this exact frame.
    let target_base_offset = if init_alt || max_scroll_px <= 0.0 {
        0
    } else {
        ((term.scroll_px / line_h_now).floor().max(0.0) as usize).min(init_sb_len)
    };
    if target_base_offset != term.scrollback_offset {
        set_scrollback(term, target_base_offset);
        term.refresh_snapshot();
    }
    let scroll_frac_px = if init_alt || max_scroll_px <= 0.0 {
        0.0
    } else {
        (term.scroll_px - (term.scrollback_offset as f32) * line_h_now).clamp(0.0, line_h_now)
    };
    let scroll_px_for_bar = term.scroll_px.clamp(0.0, max_scroll_px);

    let t = ui.theme();
    let is_dark = t.is_dark();
    let default_bg = if is_dark {
        Color::hex(0x181c23)
    } else {
        Color::hex(0xffffff)
    };
    let default_fg = if is_dark {
        Color::hex(0xdfe1e5)
    } else {
        Color::hex(0x1e293b)
    };
    let selection_fill = t.accent.alpha(if is_dark { 0.30 } else { 0.20 });

    let scrollback_offset = term.scrollback_offset;
    let selection = term.selection;
    let scrollbar_drag = term.scrollbar_drag;
    let snapshot = term
        .cached_snapshot
        .as_ref()
        .expect("terminal snapshot populated above");
    let scrollback_len = snapshot.scrollback_len;
    let alternate_screen = snapshot.alternate_screen;
    let bracketed_paste = snapshot.bracketed_paste;
    let application_cursor = snapshot.application_cursor;
    let snap_rows = snapshot.rows;
    let snap_cols = snapshot.cols;
    let exited = snapshot.exited;

    // Cache pre-coalesced `(bg_spans, text_runs)` keyed by `(cached_revision, scrollback_offset,
    // is_dark, rows, cols)` so cursor blink / hover / selection drag / sibling resize repaints
    // skip re-scanning all `rows * cols` cells and reuse `run_buf` + arenas in-place.
    let cache_key = TerminalPaintCacheKey {
        revision: term.cached_revision,
        scrollback_offset,
        is_dark,
        rows: snap_rows,
        cols: snap_cols,
        valid: true,
    };
    let mut cached_paint: Option<Arc<CachedTerminalPaint>> = None;
    ui.local_mut(
        ("term_paint_cache", term.id),
        TerminalPaintCacheState::default,
        |state| {
            if state.key != cache_key {
                rebuild_terminal_paint_cache(
                    state,
                    cache_key,
                    snapshot,
                    default_fg,
                    default_bg,
                    is_dark,
                );
            }
            cached_paint = Some(Arc::clone(&state.paint));
        },
    );
    let paint_cache = cached_paint.expect("terminal paint cache populated");

    let mut measured_grid: Option<(u16, u16)> = None;
    let mut measured_metrics: Option<(f32, f32)> = None;
    let mut scroll_bottom = false;
    let mut canvas_res: Option<cpui::Response> = None;

    ui.column().fill().bg(default_bg).children(|ui| {
        ui.stack().fill().children(|ui| {
            // Suppress cpui's outer blue focus ring on the terminal canvas: focus is already
            // communicated cleanly by the terminal block cursor itself.
            let mut canvas_theme = ui.theme();
            canvas_theme.ring = canvas_theme.ring.alpha(0.0);
            let res = ui.with_theme(canvas_theme, |ui| {
                ui.canvas(Sizing::FILL, Sizing::FILL)
                    .focusable()
                .keys(&[
                    Key::Tab,
                    Key::Escape,
                    Key::PageUp,
                    Key::PageDown,
                    Key::Home,
                    Key::End,
                    Key::Up,
                    Key::Down,
                    Key::Left,
                    Key::Right,
                    Key::WordLeft,
                    Key::WordRight,
                    Key::Delete,
                    Key::F1,
                    Key::F2,
                    Key::F3,
                    Key::F4,
                    Key::F5,
                    Key::F6,
                    Key::F7,
                    Key::F8,
                    Key::F9,
                    Key::F10,
                    Key::F11,
                    Key::F12,
                ])
                .ime()
                .aria_role(Role::Document)
                .aria_label("终端画布")
                .paint(|p| {
                    p.opaque();
                    let (w, h) = p.size();
                    p.rect(Rect::new(0.0, 0.0, w, h), default_bg);

                    let base_font = Font::mono(TERMINAL_FONT_SIZE);
                    let char_w = p.measure(base_font, "M").max(FALLBACK_CHAR_W);
                    let line_h = TERMINAL_LINE_HEIGHT;
                    measured_metrics = Some((char_w, line_h));

                    let right_pad = PADDING_RIGHT + SCROLLBAR_TRACK_W * 0.5;
                    let avail_w = (w - PADDING_X - right_pad).max(0.0);
                    let avail_h = (h - PADDING_Y * 2.0).max(0.0);
                    let cols = (avail_w / char_w).floor().max(1.0) as u16;
                    let rows = (avail_h / line_h).floor().max(1.0) as u16;
                    if w > 0.0 && h > 0.0 {
                        measured_grid = Some((rows, cols));
                    }

                    let snap_cols_u = usize::from(snapshot.cols);
                    let sel_range = selection.filter(|s| !s.is_empty()).map(|s| s.normalized());
                    let text_y_offset = ((line_h - TERMINAL_FONT_SIZE) * 0.42).floor();
                    let y_shift = scroll_frac_px;

                    // 1) Coalesced cell backgrounds (peek row above row 0 + visible grid shifted by +y_shift)
                    if y_shift > 0.01 {
                        let peek_y = PADDING_Y - line_h + y_shift;
                        for span in &paint_cache.peek_bg_spans {
                            let x = PADDING_X + f32::from(span.start_col) * char_w;
                            let span_w = f32::from(span.len) * char_w + 0.5;
                            p.rect(Rect::new(x, peek_y, span_w, line_h), span.bg);
                        }
                    }
                    for span in &paint_cache.bg_spans {
                        let y = PADDING_Y + f32::from(span.row) * line_h + y_shift;
                        let x = PADDING_X + f32::from(span.start_col) * char_w;
                        let span_w = f32::from(span.len) * char_w + 0.5;
                        p.rect(Rect::new(x, y, span_w, line_h), span.bg);
                    }

                    // 2) Active text selection highlight
                    if let Some(((sr, sc), (er, ec))) = sel_range {
                        let start_row = sr.min(snapshot.rows);
                        let end_row = er.min(snapshot.rows.saturating_sub(1));
                        for row in start_row..=end_row {
                            if row >= snapshot.rows {
                                break;
                            }
                            let c0 = if row == sr { sc } else { 0 };
                            let c1 = if row == er {
                                ec.min(snapshot.cols)
                            } else {
                                snapshot.cols
                            };
                            if c1 > c0 {
                                let y = PADDING_Y + f32::from(row) * line_h + y_shift;
                                let x = PADDING_X + f32::from(c0) * char_w;
                                let sel_w = f32::from(c1 - c0) * char_w;
                                p.rect(Rect::new(x, y, sel_w, line_h), selection_fill);
                            }
                        }
                    }

                    // 3) Coalesced styled text runs + underlines (peek row + visible grid)
                    if y_shift > 0.01 {
                        let peek_y = PADDING_Y - line_h + y_shift;
                        for run in &paint_cache.peek_text_runs {
                            let x = PADDING_X + f32::from(run.start_col) * char_w;
                            let mut font = base_font;
                            if run.bold {
                                font.weight = FontWeight::BOLD;
                            }
                            if run.italic {
                                font.italic = true;
                            }
                            let text = &paint_cache.text_arena
                                [run.text_start as usize..run.text_end as usize];
                            p.text(font, (x, peek_y + text_y_offset), text, run.fg);
                            if run.underline {
                                let uw = f32::from(run.span_cols) * char_w;
                                p.line(
                                    (x, peek_y + line_h - 2.0),
                                    (x + uw, peek_y + line_h - 2.0),
                                    1.0,
                                    run.fg.alpha(0.85),
                                );
                            }
                        }
                    }
                    for run in &paint_cache.text_runs {
                        let y = PADDING_Y + f32::from(run.row) * line_h + y_shift;
                        let x = PADDING_X + f32::from(run.start_col) * char_w;
                        let mut font = base_font;
                        if run.bold {
                            font.weight = FontWeight::BOLD;
                        }
                        if run.italic {
                            font.italic = true;
                        }
                        let text = &paint_cache.text_arena
                            [run.text_start as usize..run.text_end as usize];
                        p.text(font, (x, y + text_y_offset), text, run.fg);
                        if run.underline {
                            let uw = f32::from(run.span_cols) * char_w;
                            p.line(
                                (x, y + line_h - 2.0),
                                (x + uw, y + line_h - 2.0),
                                1.0,
                                run.fg.alpha(0.85),
                            );
                        }
                    }

                    // 4) Winc-style cursor & IME preedit (hidden while smoothly scrolled away from bottom)
                    if snapshot.cursor_visible && !snapshot.exited && y_shift < 0.5 {
                        let (cur_row, cur_col) = snapshot.cursor;
                        let cx = PADDING_X + f32::from(cur_col) * char_w;
                        let cy = PADDING_Y + f32::from(cur_row) * line_h;
                        let caret_color = if is_dark {
                            Color::hex(0xcbd5e1)
                        } else {
                            Color::hex(0x000000)
                        };
                        let focused = p.response().focused();
                        let preedit = p.ime().map(|ime| ime.preedit()).unwrap_or("");
                        if !preedit.is_empty() {
                            let preedit_w = p.measure(base_font, preedit).max(char_w);
                            let preedit_bg = if is_dark {
                                Color::hex(0x252c38)
                            } else {
                                Color::hex(0xeef3ff)
                            };
                            p.rounded(Rect::new(cx, cy + 1.0, preedit_w + 4.0, line_h - 2.0), 3.0, preedit_bg);
                            p.text(base_font, (cx + 2.0, cy + text_y_offset), preedit, default_fg);
                            p.line(
                                (cx, cy + line_h - 1.5),
                                (cx + preedit_w + 4.0, cy + line_h - 1.5),
                                1.5,
                                caret_color,
                            );
                            p.ime_caret(Rect::new(cx + preedit_w + 4.0, cy, 2.0, line_h));
                        } else if focused {
                            p.rect(
                                Rect::new(cx, cy + 1.0, char_w, line_h - 2.0),
                                caret_color,
                            );
                            if let Some(cell) = snapshot
                                .cells
                                .get(usize::from(cur_row) * snap_cols_u + usize::from(cur_col))
                                && !cell.ch.is_whitespace()
                                && !cell.wide_continuation
                            {
                                let mut glyph_buf = [0u8; 4];
                                let glyph = cell.ch.encode_utf8(&mut glyph_buf);
                                let mut glyph_font = base_font;
                                if cell.bold {
                                    glyph_font.weight = FontWeight::BOLD;
                                }
                                if cell.italic {
                                    glyph_font.italic = true;
                                }
                                p.text(
                                    glyph_font,
                                    (cx, cy + text_y_offset),
                                    glyph,
                                    default_bg,
                                );
                            }
                            p.ime_caret(Rect::new(cx, cy, 2.0, line_h));
                        } else {
                            let outline = caret_color.alpha(0.55);
                            let r = Rect::new(cx, cy + 2.0, char_w, line_h - 4.0);
                            p.line((r.x, r.y), (r.x + r.w, r.y), 1.0, outline);
                            p.line((r.x, r.y + r.h), (r.x + r.w, r.y + r.h), 1.0, outline);
                            p.line((r.x, r.y), (r.x, r.y + r.h), 1.0, outline);
                            p.line((r.x + r.w, r.y), (r.x + r.w, r.y + r.h), 1.0, outline);
                        }
                    }

                    // Mask top & bottom padding strips so sub-row scrolled lines glide cleanly
                    // behind the viewport padding with zero visual bleed.
                    if y_shift > 0.01 {
                        p.rect(Rect::new(0.0, 0.0, w, PADDING_Y), default_bg);
                        if h > PADDING_Y {
                            p.rect(Rect::new(0.0, h - PADDING_Y, w, PADDING_Y), default_bg);
                        }
                    }

                    // 5) Sleek Winc overlay scrollbar when scrollback history exists
                    if scrollback_len > 0 && h > 24.0 && !alternate_screen {
                        let canvas_rect = p.response().rect();
                        let over_sb = pointer_now.is_some_and(|(px, _)| {
                            px >= canvas_rect.x + w - SCROLLBAR_TRACK_W
                                && px <= canvas_rect.x + w
                        });
                        let active_sb = scrollbar_drag || over_sb;
                        let thumb_w = if active_sb { 6.0 } else { 4.0 };
                        let track_top = 6.0;
                        let track_h = (h - 12.0).max(16.0);
                        let total_lines = (scrollback_len + usize::from(snapshot.rows)) as f32;
                        let visible_frac = (f32::from(snapshot.rows) / total_lines).clamp(0.08, 1.0);
                        let thumb_h = (track_h * visible_frac).max(24.0).min(track_h);
                        let max_px = (scrollback_len as f32) * line_h;
                        let ratio = if max_px > 0.0 {
                            1.0 - (scroll_px_for_bar / max_px).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        let thumb_y = track_top + ratio * (track_h - thumb_h);
                        let thumb_x = w - thumb_w - 3.0;
                        let thumb_color = if active_sb {
                            t.muted_foreground.alpha(if is_dark { 0.55 } else { 0.45 })
                        } else {
                            t.muted_foreground.alpha(if is_dark { 0.28 } else { 0.22 })
                        };
                        p.rounded(
                            Rect::new(thumb_x, thumb_y, thumb_w, thumb_h),
                            thumb_w * 0.5,
                            thumb_color,
                        );
                    }
                })
            });
            ui.grab(&res);
            canvas_res = Some(res);

            // Floating overlay "jump to bottom" pill when scrolled up — zero layout shift / zero PTY resize!
            if scrollback_offset > 0 && !alternate_screen {
                ui.column()
                    .fill()
                    .p(12)
                    .justify_end()
                    .items_end()
                    .children(|ui| {
                        ui.row()
                            .rounded(14)
                            .bg(t.background.alpha(0.95))
                            .border(1.0, t.border_strong)
                            .shadow_sm()
                            .px(4)
                            .py(1)
                            .children(|ui| {
                                if ui
                                    .button(format_args!("回到底部 (-{scrollback_offset})"))
                                    .icon(IconName::ArrowDown)
                                    .small()
                                    .ghost()
                                    .clicked()
                                {
                                    scroll_bottom = true;
                                }
                            });
                    });
            }
        });

        if exited {
            ui.separator();
            ui.row()
                .w_fill()
                .h(34)
                .px(12)
                .gap(8)
                .items_center()
                .bg(t.background)
                .children(|ui| {
                    ui.badge("已退出").warning();
                    ui.text("终端进程已退出").text_sm().muted();
                    ui.spacer();
                    if ui
                        .button("重启终端")
                        .icon(IconName::Refresh)
                        .small()
                        .outline()
                        .clicked()
                    {
                        events.respawn = true;
                    }
                });
        }
    });

    let Some(res) = canvas_res else {
        return events;
    };

    if let Some(metrics) = measured_metrics {
        term.last_cell_metrics = metrics;
    }

    // Resize PTY only when layout grid dimensions actually change.
    if let Some((rows, cols)) = measured_grid
        && (rows, cols) != term.last_grid_size
        && let Some(session) = &term.session
        && session.resize(rows, cols).is_ok()
    {
        term.last_grid_size = (rows, cols);
    }

    // Pointer cursor, scrollbar dragging, and Winc-style mouse text selection.
    let rect = res.rect();
    term.last_canvas_rect = Some(rect);
    let (char_w, line_h) = term.last_cell_metrics;
    let in_scrollbar = |px: f32| {
        scrollback_len > 0
            && !alternate_screen
            && rect.w > SCROLLBAR_TRACK_W
            && px >= rect.x + rect.w - SCROLLBAR_TRACK_W
            && px <= rect.x + rect.w
    };

    if term.scrollbar_drag {
        let input = ui.input();
        if !input.down || input.released || input.cancel {
            term.scrollbar_drag = false;
        } else if let Some((_, py)) = ui.pointer()
            && scrollback_len > 0
            && rect.h > 12.0
        {
            let frac = ((py - rect.y - 6.0) / (rect.h - 12.0)).clamp(0.0, 1.0);
            let next_px = ((1.0 - frac) * (scrollback_len as f32) * line_h)
                .clamp(0.0, (scrollback_len as f32) * line_h);
            term.scroll_px = next_px;
            term.scroll_target_px = next_px;
            let next_offset = ((next_px / line_h).floor().max(0.0) as usize).min(scrollback_len);
            set_scrollback(term, next_offset);
        }
    } else if res.hovered()
        && let Some((px, _)) = ui.pointer()
    {
        if in_scrollbar(px) {
            ui.set_cursor(CursorIcon::Default);
        } else {
            ui.set_cursor(CursorIcon::Text);
        }
    }

    let point_to_cell = |px: f32, py: f32, between: bool| -> (u16, u16) {
        let rel_x = (px - rect.x - PADDING_X).max(0.0);
        let rel_y = (py - rect.y - PADDING_Y).max(0.0);
        let max_row = snap_rows.saturating_sub(1);
        let row = (rel_y / line_h).floor().clamp(0.0, f32::from(max_row)) as u16;
        let col_f = rel_x / char_w.max(1.0);
        let col = if between {
            col_f.round()
        } else {
            col_f.floor()
        }
        .clamp(0.0, f32::from(snap_cols)) as u16;
        (row, col)
    };

    // Begin scrollbar drag or text selection on press.
    if res.pressed()
        && ui.input().pressed
        && let Some((px, py)) = ui.pointer()
    {
        if in_scrollbar(px) {
            term.scrollbar_drag = true;
            if scrollback_len > 0 && rect.h > 12.0 {
                let frac = ((py - rect.y - 6.0) / (rect.h - 12.0)).clamp(0.0, 1.0);
                let next_px = ((1.0 - frac) * (scrollback_len as f32) * line_h)
                    .clamp(0.0, (scrollback_len as f32) * line_h);
                term.scroll_px = next_px;
                term.scroll_target_px = next_px;
                let next_offset =
                    ((next_px / line_h).floor().max(0.0) as usize).min(scrollback_len);
                set_scrollback(term, next_offset);
            }
        } else if ui.input().shift {
            let head = point_to_cell(px, py, true);
            let anchor = term.selection.map_or((0, 0), |s| s.anchor);
            term.selection = Some(TerminalSelection {
                anchor,
                head,
                dragging: true,
            });
        } else {
            let cell = point_to_cell(px, py, true);
            term.selection = Some(TerminalSelection {
                anchor: cell,
                head: cell,
                dragging: true,
            });
        }
    }

    // Continue active text selection drag smoothly even outside canvas bounds while mouse held.
    if let Some(mut sel) = term.selection
        && sel.dragging
    {
        let input = ui.input();
        if !input.down || input.released || input.cancel {
            sel.dragging = false;
            term.selection = if sel.is_empty() { None } else { Some(sel) };
        } else if let Some((px, py)) = ui.pointer() {
            ui.set_cursor(CursorIcon::Text);
            sel.head = point_to_cell(px, py, true);
            term.selection = Some(sel);
        }
    }

    // Double-click selects word; triple-click selects entire line (exact Winc behavior).
    if res.clicks() >= 2
        && let Some((px, py)) = ui.pointer()
        && !in_scrollbar(px)
        && let Some(snap) = term.cached_snapshot.as_ref()
    {
        let (row, col) = point_to_cell(px, py, false);
        if res.clicks() >= 3 {
            term.selection = Some(TerminalSelection {
                anchor: (row, 0),
                head: (row, snap.cols),
                dragging: false,
            });
        } else if let Some((c0, c1)) = word_bounds_at(snap, row, col) {
            term.selection = Some(TerminalSelection {
                anchor: (row, c0),
                head: (row, c1),
                dragging: false,
            });
        }
    }

    let mut copy_selection_or_all = false;
    let mut copy_all_screen = false;
    let mut paste_clip = false;
    let mut select_all = false;
    let mut clear_screen = false;

    // Handle keyboard / IME / Winc-aligned terminal shortcuts when focused.
    let mut just_focused = false;
    if term.pending_focus {
        ui.focus(&res);
        term.pending_focus = false;
        just_focused = true;
    }
    events.focused = res.focused() || just_focused;
    if res.focused() {
        let mut to_send: Vec<u8> = Vec::new();
        let mut ime_pasted = false;
        if let Some(ime) = ui.ime_on(&res) {
            ime_pasted = ime.pasted();
            if !ime.text().is_empty() {
                if ime_pasted && bracketed_paste {
                    append_bracketed_paste(&mut to_send, ime.text());
                } else {
                    to_send.extend_from_slice(ime.text().as_bytes());
                }
            }
        }

        if ui.take_key(Key::Tab) {
            to_send.push(b'\t');
        }

        let up = if application_cursor { b"\x1bOA".as_slice() } else { b"\x1b[A".as_slice() };
        let down = if application_cursor { b"\x1bOB".as_slice() } else { b"\x1b[B".as_slice() };
        let right = if application_cursor { b"\x1bOC".as_slice() } else { b"\x1b[C".as_slice() };
        let left = if application_cursor { b"\x1bOD".as_slice() } else { b"\x1b[D".as_slice() };

        for (key, bytes) in [
            (Key::Enter, b"\r".as_slice()),
            (Key::Backspace, b"\x7f".as_slice()),
            (Key::Escape, b"\x1b".as_slice()),
            (Key::Up, up),
            (Key::Down, down),
            (Key::Right, right),
            (Key::Left, left),
            (Key::WordLeft, b"\x1bb".as_slice()),
            (Key::WordRight, b"\x1bf".as_slice()),
            (Key::Home, b"\x1b[H".as_slice()),
            (Key::End, b"\x1b[F".as_slice()),
            (Key::Delete, b"\x1b[3~".as_slice()),
            (Key::PageUp, b"\x1b[5~".as_slice()),
            (Key::PageDown, b"\x1b[6~".as_slice()),
            (Key::F1, b"\x1bOP".as_slice()),
            (Key::F2, b"\x1bOQ".as_slice()),
            (Key::F3, b"\x1bOR".as_slice()),
            (Key::F4, b"\x1bOS".as_slice()),
            (Key::F5, b"\x1b[15~".as_slice()),
            (Key::F6, b"\x1b[17~".as_slice()),
            (Key::F7, b"\x1b[18~".as_slice()),
            (Key::F8, b"\x1b[19~".as_slice()),
            (Key::F9, b"\x1b[20~".as_slice()),
            (Key::F10, b"\x1b[21~".as_slice()),
            (Key::F11, b"\x1b[23~".as_slice()),
            (Key::F12, b"\x1b[24~".as_slice()),
        ] {
            if ui.key_pressed_on(&res, key) {
                to_send.extend_from_slice(bytes);
            }
        }

        let keymap = ui.keymap();
        for shortcut in &ui.input().shortcuts {
            let claimed_by_workbench = Cmd::DISPATCH_ALL.iter().any(|&cmd| {
                cmd.active_in_terminal() && keymap.keys(cmd).any(|bound| bound == *shortcut)
            });
            if claimed_by_workbench {
                continue;
            }

            let m = shortcut.mods;
            // Word / line deletion chords (Alt+Backspace -> \x1b\x7f, macOS Cmd+Backspace -> \x15).
            if matches!(shortcut.key, KeyCode::Named(Key::Backspace)) {
                if m.alt && !m.ctrl && !m.cmd {
                    to_send.extend_from_slice(b"\x1b\x7f");
                    continue;
                }
                if cfg!(target_os = "macos") && m.cmd && !m.ctrl && !m.alt {
                    to_send.push(0x15);
                    continue;
                }
            }
            if cfg!(target_os = "macos") && m.cmd && !m.ctrl && !m.alt && !m.shift {
                match shortcut.key {
                    KeyCode::Named(Key::Left) => {
                        to_send.push(0x01);
                        continue;
                    }
                    KeyCode::Named(Key::Right) => {
                        to_send.push(0x05);
                        continue;
                    }
                    _ => {}
                }
            }

            // Winc COMMON terminal shortcuts: Ctrl+Insert copy, Shift+Insert paste.
            if matches!(shortcut.key, KeyCode::Named(Key::Insert)) {
                if m.ctrl && !m.shift && !m.alt && !m.cmd {
                    copy_selection_or_all = true;
                    continue;
                }
                if m.shift && !m.ctrl && !m.alt && !m.cmd && !ime_pasted {
                    paste_clip = true;
                    continue;
                }
            }

            if let KeyCode::Char(ch) = shortcut.key {
                let lower = ch.to_ascii_lowercase();
                let is_mac_cmd =
                    cfg!(target_os = "macos") && m.cmd && !m.ctrl && !m.alt && !m.shift;
                let is_pc_ctrl_shift =
                    !cfg!(target_os = "macos") && m.ctrl && m.shift && !m.alt && !m.cmd;
                let is_plain_ctrl = m.ctrl && !m.shift && !m.alt && !m.cmd;

                if is_mac_cmd || is_pc_ctrl_shift {
                    match lower {
                        'c' => copy_selection_or_all = true,
                        'v' if !ime_pasted => paste_clip = true,
                        'a' => select_all = true,
                        'k' => clear_screen = true,
                        'w' => events.close = true,
                        't' => events.new_terminal = true,
                        _ => {}
                    }
                } else if is_plain_ctrl {
                    // On Windows, Winc binds Ctrl+V to TerminalPaste (Linux leaves Ctrl+V to PTY).
                    if cfg!(target_os = "windows") && lower == 'v' && !ime_pasted {
                        paste_clip = true;
                        continue;
                    }
                    // Full Ctrl+A..Z control byte mapping (0x01..=0x1a) plus Ctrl+\ / Ctrl+] / Ctrl+_.
                    match lower {
                        'a'..='z' => to_send.push((lower as u8) - b'a' + 1),
                        '\\' => to_send.push(0x1c),
                        ']' => to_send.push(0x1d),
                        '_' => to_send.push(0x1f),
                        _ => {}
                    }
                }
            }
        }

        if !to_send.is_empty() && !exited && term.session.is_some() {
            term.selection = None;
            reset_scrollback(term);
            if let Some(session) = &term.session {
                let _ = session.write_bytes(&to_send);
            }
        }
    }

    let has_selection = term.selection.is_some_and(|s| !s.is_empty());
    ui.context_menu(&res).children(|ui| {
        if ui
            .menu_item("复制")
            .icon(IconName::Copy)
            .disabled(!has_selection)
            .clicked()
        {
            copy_selection_or_all = true;
        }
        if ui
            .menu_item("粘贴")
            .icon(IconName::Clipboard)
            .clicked()
        {
            paste_clip = true;
        }
        if ui.menu_item("全选").clicked() {
            select_all = true;
        }
        if ui.menu_item("复制整屏文本").clicked() {
            copy_all_screen = true;
        }
        ui.menu_separator();
        if ui.menu_item("清屏").icon(IconName::Trash).clicked() {
            clear_screen = true;
        }
        if scrollback_offset > 0
            && ui
                .menu_item("回到底部")
                .icon(IconName::ArrowDown)
                .clicked()
        {
            scroll_bottom = true;
        }
        ui.menu_separator();
        if ui
            .menu_item("重启终端")
            .icon(IconName::Refresh)
            .clicked()
        {
            events.respawn = true;
        }
    });

    if select_all {
        term.selection = Some(TerminalSelection {
            anchor: (0, 0),
            head: (snap_rows.saturating_sub(1), snap_cols),
            dragging: false,
        });
    }
    if copy_selection_or_all
        && let Some(session) = &term.session
        && let Some(sel) = term.selection.filter(|s| !s.is_empty())
    {
        let (raw_start, raw_end) = sel.normalized();
        let max_row = snap_rows.saturating_sub(1);
        let start = (raw_start.0.min(max_row), raw_start.1.min(snap_cols));
        let end = (raw_end.0.min(max_row), raw_end.1.min(snap_cols));
        let extracted = session.text_between(start, end);
        term.selection = None;
        clipboard.write_text(ui, &extracted);
    }
    if copy_all_screen && let Some(session) = &term.session {
        let text = session.plain_text();
        clipboard.write_text(ui, &text);
    }
    if paste_clip
        && !exited
        && let Some(text) = clipboard.read_text(ui)
        && !text.is_empty()
        && term.session.is_some()
    {
        term.selection = None;
        reset_scrollback(term);
        let mut payload = Vec::with_capacity(text.len() + 16);
        if bracketed_paste {
            append_bracketed_paste(&mut payload, &text);
        } else {
            payload.extend_from_slice(text.as_bytes());
        }
        if let Some(session) = &term.session {
            let _ = session.write_bytes(&payload);
        }
    }
    if clear_screen && term.session.is_some() {
        term.selection = None;
        reset_scrollback(term);
        if let Some(session) = &term.session {
            session.clear_scrollback();
            if !exited {
                let _ = session.write_bytes(b"\x0c");
            }
        }
    }
    if scroll_bottom && term.session.is_some() {
        reset_scrollback(term);
    }

    events
}

fn append_bracketed_paste(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(b"\x1b[200~");
    // Strip any embedded bracketed-paste terminator so pasted payloads cannot break out.
    let sanitized = text.replace("\x1b[201~", "");
    out.extend_from_slice(sanitized.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':' | '~' | '@' | '+' | '%')
}

fn word_bounds_at(
    snapshot: &floatsuite_terminal::TerminalSnapshot,
    row: u16,
    col: u16,
) -> Option<(u16, u16)> {
    let cols = usize::from(snapshot.cols);
    let row_start = usize::from(row).checked_mul(cols)?;
    let row_end = (row_start + cols).min(snapshot.cells.len());
    let row_cells = snapshot.cells.get(row_start..row_end)?;
    if row_cells.is_empty() {
        return None;
    }
    let mut idx = usize::from(col).min(row_cells.len() - 1);
    if row_cells[idx].wide_continuation && idx > 0 {
        idx -= 1;
    }
    let target = row_cells[idx].ch;
    if target == ' ' {
        return None;
    }
    let want_word = is_word_char(target);
    let mut start = idx;
    while start > 0 {
        let prev = row_cells[start - 1];
        if prev.wide_continuation || (prev.ch != ' ' && is_word_char(prev.ch) == want_word) {
            start -= 1;
        } else {
            break;
        }
    }
    let mut end = idx + 1;
    while end < row_cells.len() {
        let cur = row_cells[end];
        if cur.wide_continuation || (cur.ch != ' ' && is_word_char(cur.ch) == want_word) {
            end += 1;
        } else {
            break;
        }
    }
    Some((start as u16, end as u16))
}

fn set_scrollback(term: &mut TerminalTabState, offset: usize) {
    term.scrollback_offset = offset;
    if let Some(session) = &term.session {
        session.set_scrollback_offset(offset);
    }
}

fn reset_scrollback(term: &mut TerminalTabState) {
    term.scroll_accum = 0.0;
    term.scroll_px = 0.0;
    term.scroll_target_px = 0.0;
    if term.scrollback_offset > 0 {
        set_scrollback(term, 0);
    }
}

/// Exponentially eases `current` toward `target` over `dt_secs`, snapping cleanly once within 0.35px.
fn step_smooth_scroll(current: &mut f32, target: f32, dt_secs: f32) {
    let dt = dt_secs.clamp(0.001, 0.05);
    let alpha = 1.0 - (-dt / WHEEL_SMOOTH_TAU_SECS).exp();
    *current += (target - *current) * alpha;
    if (target - *current).abs() <= 0.35 {
        *current = target;
    }
}

/// Encodes `count` terminal mouse wheel events (up/down) at 0-based `(row, col)` using either
/// SGR (`\x1b[<64;col;rowM`) or legacy X10/VT200 (`\x1b[M...`) encoding.
fn encode_mouse_wheel_sequence(
    out: &mut Vec<u8>,
    wheel_up: bool,
    count: usize,
    row: u16,
    col: u16,
    sgr: bool,
) {
    let btn: u8 = if wheel_up { 64 } else { 65 };
    let col1 = usize::from(col) + 1;
    let row1 = usize::from(row) + 1;
    for _ in 0..count {
        if sgr {
            use std::io::Write as _;
            let _ = write!(out, "\x1b[<{btn};{col1};{row1}M");
        } else {
            let cb = 32u8.saturating_add(btn);
            let cx = 32u8.saturating_add(col1.min(223) as u8);
            let cy = 32u8.saturating_add(row1.min(223) as u8);
            out.extend_from_slice(&[0x1b, b'[', b'M', cb, cx, cy]);
        }
    }
}

/// Accumulates fractional trackpad scroll deltas until at least one whole line is crossed.
fn accumulate_scroll_lines(accum: &mut f32, delta_px: f32) -> isize {
    *accum += delta_px;
    let lines = (*accum / SCROLL_PIXELS_PER_LINE).trunc() as isize;
    if lines != 0 {
        *accum -= (lines as f32) * SCROLL_PIXELS_PER_LINE;
    }
    lines
}

/// Coalesces contiguous non-default background cells in a single row into horizontal spans.
fn emit_row_bg_spans(
    row_cells: &[TerminalCell],
    default_fg: Color,
    default_bg: Color,
    is_dark: bool,
    mut emit: impl FnMut(u16, u16, Color),
) {
    let mut span_start: u16 = 0;
    let mut span_len: u16 = 0;
    let mut span_color = default_bg;

    for (col_idx, cell) in row_cells.iter().enumerate() {
        let bg = if cell.inverse {
            map_terminal_fg(cell.fg, cell.bold, cell.dim, default_fg, is_dark)
        } else {
            map_terminal_color(cell.bg, default_bg, is_dark)
        };
        if bg == default_bg {
            if span_len > 0 {
                emit(span_start, span_len, span_color);
                span_len = 0;
            }
            continue;
        }
        if span_len > 0 && span_color == bg {
            span_len += 1;
        } else {
            if span_len > 0 {
                emit(span_start, span_len, span_color);
            }
            span_start = col_idx as u16;
            span_len = 1;
            span_color = bg;
        }
    }
    if span_len > 0 {
        emit(span_start, span_len, span_color);
    }
}

/// Coalesces contiguous same-style ASCII text runs in a single row while placing non-ASCII
/// and wide glyphs at their exact cell columns so monospace alignment never drifts.
fn emit_row_text_runs(
    row_cells: &[TerminalCell],
    default_fg: Color,
    default_bg: Color,
    is_dark: bool,
    run_buf: &mut String,
    mut emit: impl FnMut(u16, u16, Color, bool, bool, bool, &str),
) {
    run_buf.clear();
    let mut run_start: u16 = 0;
    let mut run_fg = default_fg;
    let mut run_bold = false;
    let mut run_italic = false;
    let mut run_underline = false;
    let mut pending_spaces: usize = 0;

    for (col_idx, cell) in row_cells.iter().enumerate() {
        if cell.wide_continuation {
            continue;
        }
        if cell.ch == ' ' && !cell.underline {
            if !run_buf.is_empty() {
                pending_spaces += 1;
                if pending_spaces > MAX_COALESCED_SPACES {
                    emit(
                        run_start,
                        run_buf.len() as u16,
                        run_fg,
                        run_bold,
                        run_italic,
                        run_underline,
                        run_buf.as_str(),
                    );
                    run_buf.clear();
                    pending_spaces = 0;
                }
            }
            continue;
        }

        let fg = if cell.inverse {
            map_terminal_color(cell.bg, default_bg, is_dark)
        } else {
            map_terminal_fg(cell.fg, cell.bold, cell.dim, default_fg, is_dark)
        };
        let bold = cell.bold;
        let italic = cell.italic;
        let underline = cell.underline;

        if cell.ch.is_ascii_graphic() || (cell.ch == ' ' && underline) {
            if !run_buf.is_empty()
                && run_fg == fg
                && run_bold == bold
                && run_italic == italic
                && run_underline == underline
            {
                for _ in 0..pending_spaces {
                    run_buf.push(' ');
                }
                pending_spaces = 0;
                run_buf.push(cell.ch);
            } else {
                if !run_buf.is_empty() {
                    emit(
                        run_start,
                        run_buf.len() as u16,
                        run_fg,
                        run_bold,
                        run_italic,
                        run_underline,
                        run_buf.as_str(),
                    );
                    run_buf.clear();
                }
                pending_spaces = 0;
                run_start = col_idx as u16;
                run_fg = fg;
                run_bold = bold;
                run_italic = italic;
                run_underline = underline;
                run_buf.push(cell.ch);
            }
        } else {
            if !run_buf.is_empty() {
                emit(
                    run_start,
                    run_buf.len() as u16,
                    run_fg,
                    run_bold,
                    run_italic,
                    run_underline,
                    run_buf.as_str(),
                );
                run_buf.clear();
            }
            pending_spaces = 0;
            let mut utf8 = [0u8; 4];
            let s = cell.ch.encode_utf8(&mut utf8);
            let span = if cell.wide { 2 } else { 1 };
            emit(col_idx as u16, span, fg, bold, italic, underline, s);
        }
    }

    if !run_buf.is_empty() {
        emit(
            run_start,
            run_buf.len() as u16,
            run_fg,
            run_bold,
            run_italic,
            run_underline,
            run_buf.as_str(),
        );
        run_buf.clear();
    }
}

/// Counts how many batched `(bg_spans, text_runs)` draw commands a snapshot emits.
#[cfg(test)]
pub(crate) fn count_batched_paint_commands(
    snapshot: &TerminalSnapshot,
    is_dark: bool,
) -> (usize, usize) {
    let default_bg = if is_dark {
        Color::hex(0x181c23)
    } else {
        Color::hex(0xffffff)
    };
    let default_fg = if is_dark {
        Color::hex(0xdfe1e5)
    } else {
        Color::hex(0x1e293b)
    };
    let snap_cols = usize::from(snapshot.cols);
    let mut bg_count = 0usize;
    let mut text_count = 0usize;
    let mut run_buf = String::with_capacity(snap_cols);
    for row in 0..snapshot.rows {
        let start = usize::from(row) * snap_cols;
        let end = (start + snap_cols).min(snapshot.cells.len());
        let row_cells = &snapshot.cells[start..end];
        emit_row_bg_spans(row_cells, default_fg, default_bg, is_dark, |_, _, _| {
            bg_count += 1;
        });
        emit_row_text_runs(
            row_cells,
            default_fg,
            default_bg,
            is_dark,
            &mut run_buf,
            |_, _, _, _, _, _, _| {
                text_count += 1;
            },
        );
    }
    (bg_count, text_count)
}

fn color_rgb(r: u8, g: u8, b: u8) -> Color {
    Color::hex((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))
}

fn map_terminal_fg(
    color: TerminalColor,
    bold: bool,
    dim: bool,
    default: Color,
    is_dark: bool,
) -> Color {
    let effective = match color {
        TerminalColor::Indexed(idx @ 0..=7) if bold => TerminalColor::Indexed(idx + 8),
        other => other,
    };
    let base = map_terminal_color(effective, default, is_dark);
    if dim { base.alpha(0.62) } else { base }
}

fn map_terminal_color(color: TerminalColor, default: Color, is_dark: bool) -> Color {
    match color {
        TerminalColor::Default => default,
        TerminalColor::Rgb(r, g, b) => color_rgb(r, g, b),
        TerminalColor::Indexed(idx) => xterm_256_color(idx, is_dark),
    }
}

/// Winc-aligned high-contrast Light & Dark ANSI 16 palettes + standard xterm-256 cube & grays.
fn xterm_256_color(idx: u8, is_dark: bool) -> Color {
    const DARK_ANSI: [u32; 16] = [
        0x2b2d30, 0xf75464, 0x5fb865, 0xd6ae58, 0x548af7, 0xc77dbb, 0x2aacb8, 0xdfe1e5, 0x6f737a,
        0xff7a86, 0x73bd79, 0xf2c55c, 0x6ba0ff, 0xd896cb, 0x4cc3ce, 0xffffff,
    ];
    const LIGHT_ANSI: [u32; 16] = [
        0x000000, 0xc7222d, 0x067d17, 0x9e7b0a, 0x1750eb, 0x871094, 0x00627a, 0x6c707e, 0x5e6066,
        0xe55765, 0x3e8f48, 0xc27d04, 0x3574f0, 0xa33eb5, 0x0e8c9e, 0xa8adbd,
    ];

    match idx {
        0..=15 => {
            let table = if is_dark { DARK_ANSI } else { LIGHT_ANSI };
            Color::hex(table[idx as usize])
        }
        16..=231 => {
            let n = idx - 16;
            let r = cube_component(n / 36);
            let g = cube_component((n / 6) % 6);
            let b = cube_component(n % 6);
            color_rgb(r, g, b)
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            color_rgb(v, v, v)
        }
    }
}

fn cube_component(v: u8) -> u8 {
    match v {
        0 => 0,
        1 => 95,
        2 => 135,
        3 => 175,
        4 => 215,
        _ => 255,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_bg_spans_and_text_runs_dramatically_on_40x120_grid() {
        let rows: u16 = 40;
        let cols: u16 = 120;
        let mut cells = vec![TerminalCell::default(); usize::from(rows) * usize::from(cols)];

        // Populate 20 realistic shell output lines + 1 full-width status bar.
        let line = "$ curl -x http://127.0.0.1:8080 -k https://api.example.com/v1/login";
        for row in 0..20usize {
            let base = row * usize::from(cols);
            for (c, ch) in line.chars().enumerate() {
                cells[base + c] = TerminalCell {
                    ch,
                    fg: if c < 2 {
                        TerminalColor::Indexed(2)
                    } else {
                        TerminalColor::Default
                    },
                    bg: TerminalColor::Default,
                    bold: c < 2,
                    ..TerminalCell::default()
                };
            }
        }
        // Row 39: full-width highlighted status bar
        let status_base = 39 * usize::from(cols);
        for c in 0..usize::from(cols) {
            cells[status_base + c] = TerminalCell {
                ch: if c < 5 { b"READY"[c] as char } else { ' ' },
                fg: TerminalColor::Indexed(15),
                bg: TerminalColor::Indexed(4),
                bold: true,
                ..TerminalCell::default()
            };
        }

        let snap = TerminalSnapshot {
            rows,
            cols,
            cells,
            peek_top_row: Vec::new(),
            cursor: (20, 0),
            cursor_visible: true,
            scrollback_len: 0,
            scrollback_offset: 0,
            alternate_screen: false,
            bracketed_paste: false,
            application_cursor: false,
            mouse_reporting: false,
            mouse_sgr: false,
            title: String::new(),
            exited: false,
        };

        let (bg_cmds, text_cmds) = count_batched_paint_commands(&snap, true);
        // 120 highlighted status bar cells coalesce into 1 single background rect!
        assert_eq!(bg_cmds, 1);
        // 20 lines * 2 runs (prompt + command) + 1 status word = 41 text calls instead of 1,345!
        assert_eq!(text_cmds, 41);
        assert!(bg_cmds + text_cmds < 50);
    }

    #[test]
    fn text_run_coalescer_preserves_exact_columns_for_non_ascii_and_large_gaps() {
        let default_bg = Color::hex(0xffffff);
        let default_fg = Color::hex(0x0f172a);
        let mut row = vec![TerminalCell::default(); 30];
        for (i, ch) in "hi ".chars().enumerate() {
            row[i].ch = ch;
        }
        row[3].ch = '中';
        row[3].wide = true;
        row[4].wide_continuation = true;
        row[5].ch = '文';
        row[5].wide = true;
        row[6].wide_continuation = true;
        for (i, ch) in "ok".chars().enumerate() {
            row[7 + i].ch = ch;
        }
        // Large gap (> MAX_COALESCED_SPACES) then "end"
        for (i, ch) in "end".chars().enumerate() {
            row[20 + i].ch = ch;
        }

        let mut buf = String::new();
        let mut emitted: Vec<(u16, String)> = Vec::new();
        emit_row_text_runs(
            &row,
            default_fg,
            default_bg,
            false,
            &mut buf,
            |col, _, _, _, _, _, text| {
                emitted.push((col, text.to_owned()));
            },
        );

        assert_eq!(
            emitted,
            vec![
                (0, "hi".to_owned()),
                (3, "中".to_owned()),
                (5, "文".to_owned()),
                (7, "ok".to_owned()),
                (20, "end".to_owned()),
            ]
        );
    }

    #[test]
    fn fractional_trackpad_scroll_accumulates_across_small_deltas() {
        let mut accum = 0.0f32;
        assert_eq!(accumulate_scroll_lines(&mut accum, -6.0), 0);
        assert_eq!(accumulate_scroll_lines(&mut accum, -6.0), 0);
        assert_eq!(accumulate_scroll_lines(&mut accum, -6.0), 0);
        assert_eq!(accumulate_scroll_lines(&mut accum, -6.0), -1);
        assert!((accum - (-4.0)).abs() < 1e-5);
        assert_eq!(accumulate_scroll_lines(&mut accum, 24.0), 1);
        assert!(accum.abs() < 1e-5);
    }

    #[test]
    fn word_bounds_selects_identifiers_and_urls() {
        let cols: u16 = 40;
        let mut cells = vec![TerminalCell::default(); usize::from(cols)];
        for (i, ch) in "curl https://api.test/v1 ok".chars().enumerate() {
            cells[i].ch = ch;
        }
        let snap = TerminalSnapshot {
            rows: 1,
            cols,
            cells,
            peek_top_row: Vec::new(),
            cursor: (0, 0),
            cursor_visible: true,
            scrollback_len: 0,
            scrollback_offset: 0,
            alternate_screen: false,
            bracketed_paste: false,
            application_cursor: false,
            mouse_reporting: false,
            mouse_sgr: false,
            title: String::new(),
            exited: false,
        };
        assert_eq!(word_bounds_at(&snap, 0, 8), Some((5, 24)));
        assert_eq!(word_bounds_at(&snap, 0, 1), Some((0, 4)));
        assert_eq!(word_bounds_at(&snap, 0, 4), None);
    }

    #[test]
    fn smooth_wheel_easing_converges_without_instant_row_snap() {
        let mut cur = 0.0f32;
        let target = 60.0f32;
        step_smooth_scroll(&mut cur, target, 1.0 / 60.0);
        assert!(cur > 10.0 && cur < 35.0, "first frame must ease smoothly, got {cur}");
        for _ in 0..30 {
            step_smooth_scroll(&mut cur, target, 1.0 / 60.0);
        }
        assert!((cur - target).abs() < 0.01, "must converge cleanly to target, got {cur}");
    }

    #[test]
    fn mouse_wheel_encodes_sgr_and_x10_sequences() {
        let mut sgr = Vec::new();
        encode_mouse_wheel_sequence(&mut sgr, true, 2, 4, 9, true);
        assert_eq!(sgr, b"\x1b[<64;10;5M\x1b[<64;10;5M");

        let mut x10 = Vec::new();
        encode_mouse_wheel_sequence(&mut x10, false, 1, 0, 0, false);
        assert_eq!(x10, &[0x1b, b'[', b'M', 97, 33, 33]);
    }
}
