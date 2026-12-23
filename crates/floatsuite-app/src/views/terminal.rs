//! Interactive PTY terminal canvas view shared between Terminal tabs and the bottom drawer.

use cpui::accesskit::Role;
use cpui::{Color, Font, FontWeight, Key, KeyCode, Rect, Sizing, Ui};
use floatsuite_terminal::TerminalColor;

use crate::backend::BackendBridge;
use crate::clipboard::Clipboard;
use crate::state::TerminalTabState;

const TERMINAL_FONT_SIZE: f32 = 13.0;
const PADDING_X: f32 = 8.0;
const PADDING_Y: f32 = 6.0;
const FALLBACK_CHAR_W: f32 = 7.8;

/// Renders a terminal pane backed by `term.session`, returning `true` if the user requested restart.
pub fn show_terminal_pane(
    term: &mut TerminalTabState,
    _backend: &BackendBridge,
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
) -> bool {
    let mut want_respawn = false;

    if let Some(err) = term.error.as_deref() {
        ui.column().fill().center().gap(10).p(16).children(|ui| {
            ui.text(format_args!("{err}")).text_sm();
            if ui.button("重试").outline().small().clicked() {
                want_respawn = true;
            }
        });
        return want_respawn;
    }

    let Some(snapshot) = term.session.as_ref().map(|s| s.snapshot()) else {
        ui.column().fill().center().gap(10).children(|ui| {
            ui.text("终端会话未启动").text_sm().muted();
            if ui.button("启动终端").outline().small().clicked() {
                want_respawn = true;
            }
        });
        return want_respawn;
    };

    let t = ui.theme();
    let is_dark = t.is_dark();
    let default_bg = if is_dark {
        Color::hex(0x0f172a)
    } else {
        Color::hex(0xffffff)
    };
    let default_fg = if is_dark {
        Color::hex(0xe2e8f0)
    } else {
        Color::hex(0x0f172a)
    };

    let mut measured_grid: Option<(u16, u16)> = None;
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
            let char_w = p.measure(base_font, "M").max(FALLBACK_CHAR_W);
            let line_h = (TERMINAL_FONT_SIZE * 1.35).ceil();

            let avail_w = (w - PADDING_X * 2.0).max(0.0);
            let avail_h = (h - PADDING_Y * 2.0).max(0.0);
            let cols = (avail_w / char_w).floor().max(1.0) as u16;
            let rows = (avail_h / line_h).floor().max(1.0) as u16;
            if w > 0.0 && h > 0.0 {
                measured_grid = Some((rows, cols));
            }

            let snap_cols = usize::from(snapshot.cols);
            for row in 0..snapshot.rows {
                let y = PADDING_Y + f32::from(row) * line_h;
                let row_start = usize::from(row) * snap_cols;
                for col in 0..snapshot.cols {
                    let cell = snapshot.cells[row_start + usize::from(col)];
                    let x = PADDING_X + f32::from(col) * char_w;
                    let mut fg = map_terminal_color(cell.fg, default_fg, is_dark);
                    let mut bg = map_terminal_color(cell.bg, default_bg, is_dark);
                    if cell.inverse {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    if bg != default_bg {
                        p.rect(Rect::new(x, y, char_w + 0.5, line_h), bg);
                    }
                    if cell.ch != ' ' {
                        let mut font = base_font;
                        if cell.bold {
                            font.weight = FontWeight::BOLD;
                        }
                        p.text(font, (x, y + 1.0), cell.ch, fg);
                    }
                }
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
                p.rect(Rect::new(cx, cy + 1.0, 2.0, line_h - 2.0), cursor_color);
                p.ime_caret(Rect::new(cx, cy, 2.0, line_h));
            }
        });

    // Resize PTY only when layout grid dimensions change.
    if let Some((rows, cols)) = measured_grid
        && (rows, cols) != term.last_grid_size
        && let Some(session) = &term.session
        && session.resize(rows, cols).is_ok()
    {
        term.last_grid_size = (rows, cols);
    }

    // Handle mouse wheel scrollback while hovering the canvas.
    if res.hovered() && ui.input().scroll.abs() > f32::EPSILON {
        let lines = (ui.input().scroll / 20.0).round() as isize;
        if lines != 0 {
            let next = if lines < 0 {
                term.scrollback_offset
                    .saturating_add(lines.unsigned_abs())
                    .min(snapshot.scrollback_len)
            } else {
                term.scrollback_offset.saturating_sub(lines as usize)
            };
            if next != term.scrollback_offset {
                term.scrollback_offset = next;
                if let Some(session) = &term.session {
                    session.set_scrollback_offset(next);
                }
            }
        }
    }

    // Handle keyboard / IME input when focused.
    if res.focused() {
        let mut to_send: Vec<u8> = Vec::new();
        if let Some(ime) = ui.ime_on(&res)
            && !ime.text().is_empty()
        {
            to_send.extend_from_slice(ime.text().as_bytes());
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

        for shortcut in &ui.input().shortcuts {
            if shortcut.mods.ctrl
                && !shortcut.mods.shift
                && !shortcut.mods.alt
                && !shortcut.mods.cmd
                && let KeyCode::Char(ch) = shortcut.key
            {
                match ch.to_ascii_lowercase() {
                    'c' => to_send.push(0x03),
                    'd' => to_send.push(0x04),
                    'l' => to_send.push(0x0c),
                    'z' => to_send.push(0x1a),
                    _ => {}
                }
            }
        }

        if !to_send.is_empty()
            && let Some(session) = &term.session
        {
            if term.scrollback_offset > 0 {
                term.scrollback_offset = 0;
                session.set_scrollback_offset(0);
            }
            let _ = session.write_bytes(&to_send);
        }
    }

    let mut copy_screen = false;
    let mut paste_clip = false;
    let mut scroll_bottom = false;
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
            want_respawn = true;
        }
    });

    if copy_screen && let Some(session) = &term.session {
        let text = session.plain_text();
        clipboard.write_text(ui, &text);
    }
    if paste_clip
        && let Some(text) = clipboard.read_text(ui)
        && let Some(session) = &term.session
    {
        let _ = session.write_bytes(text.as_bytes());
    }
    if scroll_bottom && let Some(session) = &term.session {
        term.scrollback_offset = 0;
        session.set_scrollback_offset(0);
    }

    want_respawn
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
