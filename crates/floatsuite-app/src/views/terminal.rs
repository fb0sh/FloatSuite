//! Interactive PTY terminal canvas view shared between Terminal tabs and the bottom drawer.

use cpui::accesskit::Role;
use cpui::{Color, Font, FontWeight, IconName, Key, KeyCode, Rect, Sizing, Ui};
use floatsuite_terminal::{TerminalCell, TerminalColor};
#[cfg(test)]
use floatsuite_terminal::TerminalSnapshot;

use crate::actions::Cmd;
use crate::backend::BackendBridge;
use crate::clipboard::Clipboard;
use crate::state::TerminalTabState;

const TERMINAL_FONT_SIZE: f32 = 12.5;
const PADDING_X: f32 = 10.0;
const PADDING_Y: f32 = 6.0;
const FALLBACK_CHAR_W: f32 = 7.5;
const SCROLL_PIXELS_PER_LINE: f32 = 20.0;
const MAX_COALESCED_SPACES: usize = 4;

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
            ui.text(format_args!("{err}")).text_sm();
            if ui.button("重试").outline().small().clicked() {
                events.respawn = true;
            }
        });
        return events;
    }

    let Some(session) = term.session.as_ref() else {
        ui.column().fill().center().gap(10).children(|ui| {
            ui.text("终端会话未启动").text_sm().muted();
            if ui.button("启动终端").outline().small().clicked() {
                events.respawn = true;
            }
        });
        return events;
    };

    // Skip rebuilding `TerminalSnapshot` when the PTY revision has not advanced.
    let rev = session.revision();
    if term.cached_snapshot.is_none() || term.cached_revision != rev {
        term.cached_snapshot = Some(session.snapshot());
        term.cached_revision = rev;
        term.snapshot_builds = term.snapshot_builds.saturating_add(1);
    }

    let t = ui.theme();
    let is_dark = t.is_dark();
    let default_bg = if is_dark {
        Color::hex(0x1b1f27)
    } else {
        Color::hex(0xffffff)
    };
    let default_fg = if is_dark {
        Color::hex(0xe2e8f0)
    } else {
        Color::hex(0x1e293b)
    };

    let scrollback_offset = term.scrollback_offset;
    let snapshot = term
        .cached_snapshot
        .as_ref()
        .expect("terminal snapshot populated above");
    let scrollback_len = snapshot.scrollback_len;
    let exited = snapshot.exited;

    let mut measured_grid: Option<(u16, u16)> = None;
    let mut scroll_bottom = false;
    let mut canvas_res: Option<cpui::Response> = None;

    ui.column().fill().bg(default_bg).children(|ui| {
        if scrollback_offset > 0 {
            ui.row()
                .w_fill()
                .h(28)
                .px(10)
                .gap(8)
                .items_center()
                .bg(t.surface)
                .children(|ui| {
                    ui.badge(format_args!("历史回看 -{scrollback_offset} 行"))
                        .primary();
                    ui.spacer();
                    if ui
                        .button("回到底部")
                        .icon(IconName::ArrowDown)
                        .small()
                        .ghost()
                        .clicked()
                    {
                        scroll_bottom = true;
                    }
                });
            ui.separator();
        }

        let res = ui
            .canvas(Sizing::FILL, Sizing::FILL)
            .focusable()
            .keys(&[Key::Tab, Key::Escape, Key::PageUp, Key::PageDown])
            .ime()
            .aria_role(Role::Document)
            .aria_label("终端画布")
            .paint(|p| {
                p.opaque();
                let (w, h) = p.size();
                p.rect(Rect::new(0.0, 0.0, w, h), default_bg);

                let base_font = Font::mono(TERMINAL_FONT_SIZE);
                let mut bold_font = base_font;
                bold_font.weight = FontWeight::BOLD;
                let char_w = p.measure(base_font, "M").max(FALLBACK_CHAR_W);
                let line_h = (TERMINAL_FONT_SIZE * 1.35).ceil();

                let avail_w = (w - PADDING_X * 2.0).max(0.0);
                let avail_h = (h - PADDING_Y * 2.0).max(0.0);
                let cols = (avail_w / char_w).floor().max(1.0) as u16;
                let rows = (avail_h / line_h).floor().max(1.0) as u16;
                if w > 0.0 && h > 0.0 {
                    measured_grid = Some((rows, cols));
                }

                // Batch-render each row by coalescing contiguous same-color background spans
                // and contiguous same-style ASCII text runs, cutting paint calls by ~50x-100x.
                let snap_cols = usize::from(snapshot.cols);
                let mut run_buf = String::with_capacity(snap_cols.min(256));
                for row in 0..snapshot.rows {
                    let y = PADDING_Y + f32::from(row) * line_h;
                    let row_start = usize::from(row) * snap_cols;
                    let row_end = (row_start + snap_cols).min(snapshot.cells.len());
                    let row_cells = &snapshot.cells[row_start..row_end];

                    emit_row_bg_spans(row_cells, default_fg, default_bg, is_dark, |start_col, len, bg| {
                        let x = PADDING_X + f32::from(start_col) * char_w;
                        let span_w = f32::from(len) * char_w + 0.5;
                        p.rect(Rect::new(x, y, span_w, line_h), bg);
                    });

                    emit_row_text_runs(
                        row_cells,
                        default_fg,
                        default_bg,
                        is_dark,
                        &mut run_buf,
                        |start_col, fg, bold, text| {
                            let x = PADDING_X + f32::from(start_col) * char_w;
                            let font = if bold { bold_font } else { base_font };
                            p.text(font, (x, y + 1.0), text, fg);
                        },
                    );
                }

                if snapshot.cursor_visible && !snapshot.exited {
                    let (cur_row, cur_col) = snapshot.cursor;
                    let cx = PADDING_X + f32::from(cur_col) * char_w;
                    let cy = PADDING_Y + f32::from(cur_row) * line_h;
                    let cursor_color = if is_dark {
                        Color::hex(0x60a5fa)
                    } else {
                        Color::hex(0x2563eb)
                    };
                    let preedit = p.ime().map(|ime| ime.preedit()).unwrap_or("");
                    if !preedit.is_empty() {
                        let preedit_w = p.measure(base_font, preedit).max(char_w);
                        let preedit_bg = if is_dark {
                            Color::hex(0x1e293b)
                        } else {
                            Color::hex(0xeff6ff)
                        };
                        p.rect(Rect::new(cx, cy, preedit_w + 2.0, line_h), preedit_bg);
                        p.text(base_font, (cx + 1.0, cy + 1.0), preedit, default_fg);
                        p.line(
                            (cx, cy + line_h - 1.0),
                            (cx + preedit_w + 2.0, cy + line_h - 1.0),
                            1.5,
                            cursor_color,
                        );
                        p.ime_caret(Rect::new(cx + preedit_w + 2.0, cy, 2.0, line_h));
                    } else {
                        p.rect(Rect::new(cx, cy + 1.0, 2.0, line_h - 2.0), cursor_color);
                        p.ime_caret(Rect::new(cx, cy, 2.0, line_h));
                    }
                }
            });
        canvas_res = Some(res);

        if exited {
            ui.separator();
            ui.row()
                .w_fill()
                .h(36)
                .px(12)
                .gap(8)
                .items_center()
                .bg(t.surface)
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

    // Resize PTY only when layout grid dimensions change.
    if let Some((rows, cols)) = measured_grid
        && (rows, cols) != term.last_grid_size
        && let Some(session) = &term.session
        && session.resize(rows, cols).is_ok()
    {
        term.last_grid_size = (rows, cols);
    }

    // Handle smooth trackpad & mouse wheel scrollback with fractional line accumulator.
    if res.hovered() && ui.input().scroll.abs() > f32::EPSILON {
        let lines = accumulate_scroll_lines(&mut term.scroll_accum, ui.input().scroll);
        if lines != 0 {
            let next = if lines < 0 {
                term.scrollback_offset
                    .saturating_add(lines.unsigned_abs())
                    .min(scrollback_len)
            } else {
                term.scrollback_offset.saturating_sub(lines as usize)
            };
            if next != term.scrollback_offset {
                term.scrollback_offset = next;
                if let Some(session) = &term.session {
                    session.set_scrollback_offset(next);
                }
            } else {
                term.scroll_accum = 0.0;
            }
        }
    }

    let mut copy_screen = false;
    let mut paste_clip = false;

    // Handle keyboard / IME / Winc-aligned terminal shortcuts when focused.
    events.focused = res.focused();
    if res.focused() {
        let mut to_send: Vec<u8> = Vec::new();
        let mut ime_pasted = false;
        if let Some(ime) = ui.ime_on(&res) {
            ime_pasted = ime.pasted();
            if !ime.text().is_empty() {
                to_send.extend_from_slice(ime.text().as_bytes());
            }
        }

        if ui.take_key(Key::Tab) {
            to_send.push(b'\t');
        }

        for (key, bytes) in [
            (Key::Enter, b"\r".as_slice()),
            (Key::Backspace, b"\x7f".as_slice()),
            (Key::Escape, b"\x1b".as_slice()),
            (Key::Up, b"\x1b[A".as_slice()),
            (Key::Down, b"\x1b[B".as_slice()),
            (Key::Right, b"\x1b[C".as_slice()),
            (Key::Left, b"\x1b[D".as_slice()),
            (Key::Home, b"\x1b[H".as_slice()),
            (Key::End, b"\x1b[F".as_slice()),
            (Key::Delete, b"\x1b[3~".as_slice()),
            (Key::PageUp, b"\x1b[5~".as_slice()),
            (Key::PageDown, b"\x1b[6~".as_slice()),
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
            // Winc COMMON terminal shortcuts: Ctrl+Insert copy, Shift+Insert paste.
            if matches!(shortcut.key, KeyCode::Named(Key::Insert)) {
                if m.ctrl && !m.shift && !m.alt && !m.cmd {
                    copy_screen = true;
                    continue;
                }
                if m.shift && !m.ctrl && !m.alt && !m.cmd && !ime_pasted {
                    paste_clip = true;
                    continue;
                }
            }

            if let KeyCode::Char(ch) = shortcut.key {
                let lower = ch.to_ascii_lowercase();
                let is_mac_cmd = cfg!(target_os = "macos") && m.cmd && !m.ctrl && !m.alt && !m.shift;
                let is_pc_ctrl_shift =
                    !cfg!(target_os = "macos") && m.ctrl && m.shift && !m.alt && !m.cmd;
                let is_plain_ctrl = m.ctrl && !m.shift && !m.alt && !m.cmd;

                if is_mac_cmd || is_pc_ctrl_shift {
                    match lower {
                        'c' => copy_screen = true,
                        'v' if !ime_pasted => paste_clip = true,
                        'k' => to_send.push(0x0c),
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
                    match lower {
                        'a' => to_send.push(0x01),
                        'b' => to_send.push(0x02),
                        'c' => to_send.push(0x03),
                        'd' => to_send.push(0x04),
                        'e' => to_send.push(0x05),
                        'k' => to_send.push(0x0b),
                        'l' => to_send.push(0x0c),
                        'r' => to_send.push(0x12),
                        'u' => to_send.push(0x15),
                        'w' => to_send.push(0x17),
                        'z' => to_send.push(0x1a),
                        _ => {}
                    }
                }
            }
        }

        if !to_send.is_empty() && !exited && term.session.is_some() {
            reset_scrollback(term);
            if let Some(session) = &term.session {
                let _ = session.write_bytes(&to_send);
            }
        }
    }

    ui.context_menu(&res).children(|ui| {
        if ui.menu_item("复制整屏文本").clicked() {
            copy_screen = true;
        }
        if ui.menu_item("粘贴").clicked() {
            paste_clip = true;
        }
        if ui.menu_item("回到底部").clicked() {
            scroll_bottom = true;
        }
        ui.menu_separator();
        if ui.menu_item("重启终端").clicked() {
            events.respawn = true;
        }
    });

    if copy_screen && let Some(session) = &term.session {
        let text = session.plain_text();
        clipboard.write_text(ui, &text);
    }
    if paste_clip
        && !exited
        && let Some(text) = clipboard.read_text(ui)
        && !text.is_empty()
        && term.session.is_some()
    {
        reset_scrollback(term);
        if let Some(session) = &term.session {
            let _ = session.write_bytes(text.as_bytes());
        }
    }
    if scroll_bottom && term.session.is_some() {
        reset_scrollback(term);
    }

    events
}

fn reset_scrollback(term: &mut TerminalTabState) {
    term.scroll_accum = 0.0;
    if term.scrollback_offset > 0 {
        term.scrollback_offset = 0;
        if let Some(session) = &term.session {
            session.set_scrollback_offset(0);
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
            map_terminal_color(cell.fg, default_fg, is_dark)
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
/// glyphs at their exact cell columns so monospace alignment never drifts.
fn emit_row_text_runs(
    row_cells: &[TerminalCell],
    default_fg: Color,
    default_bg: Color,
    is_dark: bool,
    run_buf: &mut String,
    mut emit: impl FnMut(u16, Color, bool, &str),
) {
    run_buf.clear();
    let mut run_start: u16 = 0;
    let mut run_fg = default_fg;
    let mut run_bold = false;
    let mut pending_spaces: usize = 0;

    for (col_idx, cell) in row_cells.iter().enumerate() {
        if cell.ch == ' ' {
            if !run_buf.is_empty() {
                pending_spaces += 1;
                if pending_spaces > MAX_COALESCED_SPACES {
                    emit(run_start, run_fg, run_bold, run_buf.as_str());
                    run_buf.clear();
                    pending_spaces = 0;
                }
            }
            continue;
        }

        let fg = if cell.inverse {
            map_terminal_color(cell.bg, default_bg, is_dark)
        } else {
            map_terminal_color(cell.fg, default_fg, is_dark)
        };
        let bold = cell.bold;

        if cell.ch.is_ascii_graphic() {
            if !run_buf.is_empty() && run_fg == fg && run_bold == bold {
                for _ in 0..pending_spaces {
                    run_buf.push(' ');
                }
                pending_spaces = 0;
                run_buf.push(cell.ch);
            } else {
                if !run_buf.is_empty() {
                    emit(run_start, run_fg, run_bold, run_buf.as_str());
                    run_buf.clear();
                }
                pending_spaces = 0;
                run_start = col_idx as u16;
                run_fg = fg;
                run_bold = bold;
                run_buf.push(cell.ch);
            }
        } else {
            if !run_buf.is_empty() {
                emit(run_start, run_fg, run_bold, run_buf.as_str());
                run_buf.clear();
            }
            pending_spaces = 0;
            let mut utf8 = [0u8; 4];
            let s = cell.ch.encode_utf8(&mut utf8);
            emit(col_idx as u16, fg, bold, s);
        }
    }

    if !run_buf.is_empty() {
        emit(run_start, run_fg, run_bold, run_buf.as_str());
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
        Color::hex(0x1b1f27)
    } else {
        Color::hex(0xffffff)
    };
    let default_fg = if is_dark {
        Color::hex(0xe2e8f0)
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
            |_, _, _, _| {
                text_count += 1;
            },
        );
    }
    (bg_count, text_count)
}

fn color_rgb(r: u8, g: u8, b: u8) -> Color {
    Color::hex((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))
}

fn map_terminal_color(color: TerminalColor, default: Color, is_dark: bool) -> Color {
    match color {
        TerminalColor::Default => default,
        TerminalColor::Rgb(r, g, b) => color_rgb(r, g, b),
        TerminalColor::Indexed(idx) => xterm_256_color(idx, is_dark),
    }
}

fn xterm_256_color(idx: u8, is_dark: bool) -> Color {
    const DARK_ANSI: [u32; 16] = [
        0x1e293b, 0xf87171, 0x4ade80, 0xfacc15, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xe2e8f0, 0x64748b,
        0xfca5a5, 0x86efac, 0xfde047, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xf8fafc,
    ];
    const LIGHT_ANSI: [u32; 16] = [
        0x0f172a, 0xdc2626, 0x16a34a, 0xca8a04, 0x2563eb, 0x9333ea, 0x0891b2, 0x475569, 0x64748b,
        0xef4444, 0x22c55e, 0xeab308, 0x3b82f6, 0xa855f7, 0x06b6d4, 0x0f172a,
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
                    inverse: false,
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
                inverse: false,
            };
        }

        let snap = TerminalSnapshot {
            rows,
            cols,
            cells,
            cursor: (20, 0),
            cursor_visible: true,
            scrollback_len: 0,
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
        row[5].ch = '文';
        for (i, ch) in "ok".chars().enumerate() {
            row[7 + i].ch = ch;
        }
        // Large gap (> MAX_COALESCED_SPACES) then "end"
        for (i, ch) in "end".chars().enumerate() {
            row[20 + i].ch = ch;
        }

        let mut buf = String::new();
        let mut emitted: Vec<(u16, String)> = Vec::new();
        emit_row_text_runs(&row, default_fg, default_bg, false, &mut buf, |col, _, _, text| {
            emitted.push((col, text.to_owned()));
        });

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
}
