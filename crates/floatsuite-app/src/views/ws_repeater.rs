//! File-first WebSocket Repeater view (`requests/*.ws`): editable Upgrade handshake, live
//! full-duplex RFC 6455 session, Text/Binary/Ping composer, saved message presets, and frame inspector.

use std::fmt::Write as _;
use std::path::PathBuf;

use cpui::{Align, IconName, TableColumn, Tone, Ui};
use floatsuite_core::ws_wire::{WsDirection, WsOpcode, parse_close_payload};

use crate::actions::Cmd;
use crate::state::{
    FloatSuiteApp, TimeHmsMs, WsComposerKind, WsDirectionFilter, WsFramePayloadMode,
};
use crate::views::{cmd_shortcut_label, show_quiet_empty, with_toolbar_controls};

const WS_SCHEME_OPTIONS: [(&str, &str); 2] = [("wss", "wss"), ("ws", "ws")];

enum WsRepeaterAction {
    Connect,
    Disconnect,
    Reconnect,
    SendMessage,
    Save,
    OpenAsSource(PathBuf),
    SavePreset,
    RemovePreset(usize),
    FillFromPreset(usize),
    FillComposerFromFrame(usize),
    ClearFrames,
    CopyText(String, &'static str),
}

/// Formats a WebSocket frame payload in Text, Pretty JSON, or Hex dump representation.
pub fn format_ws_payload(opcode: WsOpcode, payload: &[u8], mode: WsFramePayloadMode) -> String {
    if opcode == WsOpcode::Close {
        let (code, reason) = parse_close_payload(payload);
        return match (code, reason.is_empty()) {
            (Some(c), false) => format!("Close {c}: {reason}"),
            (Some(c), true) => format!("Close {c}"),
            (None, _) => "Close (empty)".to_owned(),
        };
    }
    match mode {
        WsFramePayloadMode::Hex => format_hex_dump(payload),
        WsFramePayloadMode::Pretty => {
            if let Ok(text) = std::str::from_utf8(payload)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(text.trim())
                && let Ok(pretty) = serde_json::to_string_pretty(&val)
            {
                return pretty;
            }
            if opcode == WsOpcode::Binary && std::str::from_utf8(payload).is_err() {
                format_hex_dump(payload)
            } else {
                String::from_utf8_lossy(payload).into_owned()
            }
        }
        WsFramePayloadMode::Text => {
            if opcode == WsOpcode::Binary && std::str::from_utf8(payload).is_err() {
                format_hex_dump(payload)
            } else {
                String::from_utf8_lossy(payload).into_owned()
            }
        }
    }
}

fn format_hex_dump(bytes: &[u8]) -> String {
    const MAX_HEX_BYTES: usize = 64 * 1024;
    let slice = &bytes[..bytes.len().min(MAX_HEX_BYTES)];
    let rows = slice.len().div_ceil(16);
    let mut out = String::with_capacity(rows * 80 + 64);
    for (row_idx, chunk) in slice.chunks(16).enumerate() {
        let offset = row_idx * 16;
        let _ = write!(out, "{offset:08x}  ");
        for i in 0..16 {
            if i < chunk.len() {
                let _ = write!(out, "{:02x} ", chunk[i]);
            } else {
                out.push_str("   ");
            }
            if i == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for &b in chunk {
            let ch = if (0x20..=0x7E).contains(&b) {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push_str("|\n");
    }
    if bytes.len() > MAX_HEX_BYTES {
        let _ = write!(
            out,
            "\n… 仅展示前 {} 字节（总长度 {} 字节）",
            MAX_HEX_BYTES,
            bytes.len()
        );
    }
    out
}

fn preview_frame_line(opcode: WsOpcode, payload: &[u8]) -> String {
    if opcode == WsOpcode::Close {
        let (code, reason) = parse_close_payload(payload);
        return match (code, reason.is_empty()) {
            (Some(c), false) => format!("Close {c}: {reason}"),
            (Some(c), true) => format!("Close {c}"),
            (None, _) => "Close".to_owned(),
        };
    }
    if opcode == WsOpcode::Binary && std::str::from_utf8(payload).is_err() {
        let mut out = String::with_capacity(96);
        let _ = write!(out, "[Binary {}B] ", payload.len());
        for (idx, &b) in payload.iter().take(24).enumerate() {
            if idx > 0 {
                out.push(' ');
            }
            let _ = write!(out, "{b:02x}");
        }
        if payload.len() > 24 {
            out.push('…');
        }
        return out;
    }
    let sample = &payload[..payload.len().min(384)];
    let text = String::from_utf8_lossy(sample);
    let mut out = String::with_capacity(144);
    let mut prev_ws = false;
    let mut count = 0usize;
    for ch in text.chars() {
        let mapped = if ch == '\r' || ch == '\n' || ch == '\t' {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if prev_ws || out.is_empty() {
                continue;
            }
            prev_ws = true;
        } else {
            prev_ws = false;
        }
        if count >= 140 {
            out.push('…');
            break;
        }
        out.push(mapped);
        count += 1;
    }
    out
}

fn format_preset_button_label(is_binary: bool, payload: &str) -> String {
    let mut out = String::with_capacity(36);
    if is_binary {
        out.push_str("HEX: ");
    }
    let mut truncated = false;
    for (count, ch) in payload.chars().enumerate() {
        if count >= 28 {
            truncated = true;
            break;
        }
        let mapped = if ch == '\r' || ch == '\n' || ch == '\t' {
            ' '
        } else {
            ch
        };
        out.push(mapped);
    }
    if truncated {
        out.push('…');
    }
    out
}

/// Renders a single `.ws` WebSocket Repeater tab.
pub fn show_ws_repeater_view(app: &mut FloatSuiteApp, ws_id: u64, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let send_key = cmd_shortcut_label(ui, Cmd::SendRepeater);
    let Some(ws) = app.ws_repeaters.get_mut(&ws_id) else {
        ui.column().fill().center().children(|ui| {
            show_quiet_empty(ui, IconName::Globe, "WebSocket Repeater 标签状态不可用");
        });
        return;
    };

    let mut action: Option<WsRepeaterAction> = None;
    let mut edited = false;

    let connected = ws.connected;
    let connecting = ws.connecting;
    let dirty = ws.dirty;
    let source_path = ws.path.clone();

    ui.column()
        .fill()
        .min_w(0)
        .min_h(0)
        .bg(t.background)
        .children(|ui| {
            // Top bar: scheme + host:port + Connect/Disconnect/Reconnect + status + Save/Source
            // Uses `ui.flow()` on narrow panes so Save/Source controls never clip.
            let avail_w = ui.available_width();
            let mut render_top_bar = |ui: &mut Ui<'_>, use_spacer: bool| {
                with_toolbar_controls(ui, |ui| {
                    let mut scheme_val = if ws.scheme.eq_ignore_ascii_case("ws") {
                        "ws"
                    } else {
                        "wss"
                    };
                    if ui
                        .select(&mut scheme_val, &WS_SCHEME_OPTIONS)
                        .small()
                        .w(76)
                        .disabled(connecting)
                        .aria_label("WebSocket Scheme")
                        .changed()
                    {
                        ws.scheme = scheme_val.to_owned();
                        edited = true;
                    }

                    let host_w = if avail_w >= 860.0 { 190.0 } else { 130.0 };
                    ui.row()
                        .h(28)
                        .px(8)
                        .gap(2)
                        .items_center()
                        .rounded(7)
                        .bg(t.background)
                        .border(1.0, t.border)
                        .children(|ui| {
                            if ui
                                .text_input(&mut ws.host)
                                .placeholder("ws.example.com")
                                .unframed()
                                .mono()
                                .small()
                                .w(host_w)
                                .aria_label("WebSocket 目标 Host")
                                .changed()
                            {
                                edited = true;
                            }
                            ui.text(":")
                                .mono()
                                .text_size(12.0)
                                .text_color(t.muted_foreground.alpha(0.75));
                            let port_ph = if scheme_val == "ws" { "80" } else { "443" };
                            if ui
                                .text_input(&mut ws.port)
                                .placeholder(port_ph)
                                .unframed()
                                .mono()
                                .small()
                                .w(46)
                                .aria_label("WebSocket 目标 Port")
                                .changed()
                            {
                                edited = true;
                            }
                        });

                    if connected {
                        if ui
                            .button("断开")
                            .icon(IconName::Close)
                            .small()
                            .danger()
                            .clicked()
                        {
                            action = Some(WsRepeaterAction::Disconnect);
                        }
                        if ui
                            .button("重连")
                            .icon(IconName::Refresh)
                            .small()
                            .outline()
                            .clicked()
                        {
                            action = Some(WsRepeaterAction::Reconnect);
                        }
                        ui.badge("已连接").tone(Tone::Success);
                    } else if connecting {
                        if ui
                            .button("取消连接")
                            .icon(IconName::Close)
                            .small()
                            .danger()
                            .clicked()
                        {
                            action = Some(WsRepeaterAction::Disconnect);
                        }
                        ui.badge("连接中…").tone(Tone::Accent);
                    } else {
                        if ui
                            .button("连接")
                            .icon(IconName::Send)
                            .small()
                            .primary()
                            .clicked()
                        {
                            action = Some(WsRepeaterAction::Connect);
                        }
                        ui.text("未连接").text_size(11.5).muted();
                    }

                    if use_spacer {
                        ui.spacer();
                    }

                    if dirty
                        && ui
                            .button("保存")
                            .icon(IconName::Save)
                            .small()
                            .outline()
                            .clicked()
                    {
                        action = Some(WsRepeaterAction::Save);
                    }
                    if let Some(p) = &source_path
                        && ui
                            .button("源码")
                            .icon(IconName::FileCode)
                            .small()
                            .ghost()
                            .clicked()
                    {
                        action = Some(WsRepeaterAction::OpenAsSource(p.clone()));
                    }
                });
            };
            if avail_w >= 640.0 {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .h(38)
                    .px(10)
                    .gap(8)
                    .items_center()
                    .overflow_hidden()
                    .bg(t.background)
                    .children(|ui| render_top_bar(ui, true));
            } else {
                ui.flow()
                    .w_fill()
                    .min_w(0)
                    .min_h(38)
                    .px(10)
                    .py(5)
                    .gap_x(8)
                    .gap_y(6)
                    .items_center()
                    .bg(t.background)
                    .children(|ui| render_top_bar(ui, false));
            }
            ui.separator();

            if let Some(err) = &ws.error {
                ui.row().w_fill().px(10).py(6).children(|ui| {
                    ui.alert(format_args!("{err}")).danger();
                });
            }

            // Main horizontal split: Left (Handshake + Composer) | Right (Frames + Inspector)
            let body_w = ui.available_width().max(320.0);
            let mut left_w = (body_w * ws.split_ratio).clamp(240.0, (body_w - 260.0).max(240.0));
            let before_left_w = left_w;

            ui.resizable(&mut left_w)
                .min(240)
                .max((body_w - 260.0).max(260.0))
                .min_rest(260)
                .first(|ui| {
                    let mut composer_h = ws.composer_height;
                    ui.resizable(&mut composer_h)
                        .vertical()
                        .size_second()
                        .min(140)
                        .max(460)
                        .min_rest(120)
                        .first(|ui| {
                            // Top-left: Editable HTTP/1.1 Upgrade Handshake
                            ui.column()
                                .fill()
                                .min_w(0)
                                .min_h(0)
                                .bg(t.background)
                                .children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .h(30)
                                        .px(10)
                                        .gap(6)
                                        .items_center()
                                        .overflow_hidden()
                                        .bg(t.background)
                                        .children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .gap(6)
                                                .items_center()
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text("Handshake (HTTP/1.1 Upgrade)")
                                                        .text_size(12.0)
                                                        .truncate();
                                                    if let Some(code) = ws.handshake_status {
                                                        ui.badge(format_args!("{code}"))
                                                            .tone(Tone::Success);
                                                    }
                                                });
                                            ui.text("重连后生效").text_size(11.0).muted();
                                        });
                                    ui.separator();
                                    ui.column().fill().p(8).children(|ui| {
                                        if ui
                                            .textarea(&mut ws.head_text)
                                            .mono()
                                            .w_fill()
                                            .h_fill()
                                            .aria_label("WebSocket 握手请求头")
                                            .changed()
                                        {
                                            edited = true;
                                        }
                                    });
                                });
                        })
                        .second(|ui| {
                            // Bottom-left: Message Composer + Saved Presets
                            let comp_w = ui.available_width();
                            ui.column()
                                .fill()
                                .min_w(0)
                                .min_h(0)
                                .bg(t.background)
                                .children(|ui| {
                                    let mut render_comp_bar = |ui: &mut Ui<'_>, use_spacer: bool| {
                                        ui.text("发送帧").text_size(12.0);
                                        ui.segmented(&mut ws.composer_kind)
                                            .small()
                                            .aria_label("WebSocket 发送帧类型")
                                            .children(|g| {
                                                g.item(WsComposerKind::Text, "Text");
                                                g.item(WsComposerKind::BinaryHex, "Binary Hex");
                                                g.item(WsComposerKind::Ping, "Ping");
                                            });
                                        if use_spacer {
                                            ui.spacer();
                                        }
                                        if ui
                                            .button("存为预设")
                                            .small()
                                            .ghost()
                                            .disabled(ws.composer_text.trim().is_empty())
                                            .clicked()
                                        {
                                            action = Some(WsRepeaterAction::SavePreset);
                                        }
                                        if ui
                                            .button("发送")
                                            .icon(IconName::Send)
                                            .small()
                                            .primary()
                                            .disabled(!connected)
                                            .tooltip(format_args!("发送消息 ({send_key})"))
                                            .clicked()
                                        {
                                            action = Some(WsRepeaterAction::SendMessage);
                                        }
                                    };
                                    if comp_w >= 410.0 {
                                        ui.row()
                                            .w_fill()
                                            .min_w(0)
                                            .h(32)
                                            .px(10)
                                            .gap(6)
                                            .items_center()
                                            .overflow_hidden()
                                            .bg(t.background)
                                            .children(|ui| render_comp_bar(ui, true));
                                    } else {
                                        ui.flow()
                                            .w_fill()
                                            .min_w(0)
                                            .min_h(32)
                                            .px(10)
                                            .py(4)
                                            .gap_x(6)
                                            .gap_y(4)
                                            .items_center()
                                            .bg(t.background)
                                            .children(|ui| render_comp_bar(ui, false));
                                    }
                                    ui.separator();

                                    if !ws.saved_messages.is_empty() {
                                        ui.flow()
                                            .w_fill()
                                            .px(8)
                                            .py(5)
                                            .gap_x(6)
                                            .gap_y(4)
                                            .items_center()
                                            .children(|ui| {
                                                for (i, msg) in
                                                    ws.saved_messages.iter().enumerate()
                                                {
                                                    let stable_key = ws.preset_ui_id(i);
                                                    let label = format_preset_button_label(
                                                        msg.is_binary,
                                                        &msg.payload,
                                                    );
                                                    ui.key(("ws_preset", stable_key), |ui| {
                                                        ui.row()
                                                            .gap(2)
                                                            .items_center()
                                                            .children(|ui| {
                                                                if ui
                                                                    .button(label.as_str())
                                                                    .small()
                                                                    .outline()
                                                                    .tooltip(msg.payload.as_str())
                                                                    .clicked()
                                                                {
                                                                    action = Some(
                                                                        WsRepeaterAction::FillFromPreset(
                                                                            i,
                                                                        ),
                                                                    );
                                                                }
                                                                if ui
                                                                    .button("×")
                                                                    .small()
                                                                    .ghost()
                                                                    .aria_label("删除预设消息")
                                                                    .clicked()
                                                                {
                                                                    action = Some(
                                                                        WsRepeaterAction::RemovePreset(
                                                                            i,
                                                                        ),
                                                                    );
                                                                }
                                                            });
                                                    });
                                                }
                                            });
                                        ui.separator();
                                    }

                                    let placeholder = match ws.composer_kind {
                                        WsComposerKind::Text => {
                                            "输入要发送的 WebSocket 文本或 JSON 消息…"
                                        }
                                        WsComposerKind::BinaryHex => {
                                            "输入十六进制字节（如 01 02 ff a0）…"
                                        }
                                        WsComposerKind::Ping => "可选 Ping 载荷（可留空）…",
                                    };
                                    ui.column().fill().p(8).children(|ui| {
                                        ui.textarea(&mut ws.composer_text)
                                            .placeholder(placeholder)
                                            .mono()
                                            .w_fill()
                                            .h_fill()
                                            .aria_label("WebSocket 发送消息内容");
                                    });
                                });
                        });
                    ws.composer_height = composer_h;
                })
                .second(|ui| {
                    // Right pane: Live bidirectional frame timeline + selected frame inspector
                    let right_w = ui.available_width();
                    ui.column()
                        .fill()
                        .min_w(0)
                        .min_h(0)
                        .bg(t.background)
                        .children(|ui| {
                            // Timeline toolbar (responsive `ui.flow()` on narrow panes)
                            let mut render_timeline_bar = |ui: &mut Ui<'_>, use_spacer: bool| {
                                with_toolbar_controls(ui, |ui| {
                                    ui.text(format_args!("帧记录 ({})", ws.frames.len()))
                                        .text_size(12.0)
                                        .tabular_nums(true);
                                    ui.segmented(&mut ws.dir_filter)
                                        .small()
                                        .aria_label("WebSocket 帧方向筛选")
                                        .children(|g| {
                                            g.item(WsDirectionFilter::All, "全部");
                                            g.item(WsDirectionFilter::ClientToServer, "↑ C→S");
                                            g.item(WsDirectionFilter::ServerToClient, "↓ S→C");
                                        });
                                    ui.text_input(&mut ws.filter)
                                        .placeholder("过滤帧载荷…")
                                        .small()
                                        .w(140)
                                        .aria_label("过滤 WebSocket 帧");
                                    if use_spacer {
                                        ui.spacer();
                                    }
                                    if !ws.frames.is_empty()
                                        && ui.button("清空").small().ghost().clicked()
                                    {
                                        action = Some(WsRepeaterAction::ClearFrames);
                                    }
                                });
                            };
                            if right_w >= 500.0 {
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .h(32)
                                    .px(10)
                                    .gap(6)
                                    .items_center()
                                    .overflow_hidden()
                                    .bg(t.background)
                                    .children(|ui| render_timeline_bar(ui, true));
                            } else {
                                ui.flow()
                                    .w_fill()
                                    .min_w(0)
                                    .min_h(32)
                                    .px(10)
                                    .py(4)
                                    .gap_x(6)
                                    .gap_y(4)
                                    .items_center()
                                    .bg(t.background)
                                    .children(|ui| render_timeline_bar(ui, false));
                            }
                            ui.separator();

                            // Refresh cached filtered_indices after toolbar may have edited filter/dir_filter.
                            ws.ensure_filtered_indices();

                            let mut detail_h = ws.detail_height;
                            ui.resizable(&mut detail_h)
                                .vertical()
                                .size_second()
                                .min(110)
                                .max(420)
                                .min_rest(110)
                                .first(|ui| {
                                    let filtered_len = ws.filtered_indices().len();
                                    if filtered_len == 0 {
                                        ui.column().fill().center().children(|ui| {
                                            let msg = if connected {
                                                "已连接，发送消息或等待服务端推送 WebSocket 帧…"
                                            } else {
                                                "点击左上角「连接」建立 WebSocket 会话"
                                            };
                                            show_quiet_empty(ui, IconName::Globe, msg);
                                        });
                                        return;
                                    }

                                    let cols = [
                                        TableColumn::new("#").w(42).align(Align::End),
                                        TableColumn::new("时间").w(106),
                                        TableColumn::new("方向").w(62),
                                        TableColumn::new("类型").w(62),
                                        TableColumn::new("长度").w(64).align(Align::End),
                                        TableColumn::new("载荷预览").w_fill(),
                                    ];
                                    let frames_ref = &ws.frames;
                                    let filtered_ref = ws.filtered_indices();
                                    let mut sel_row = ws.selected_seq.and_then(|seq| {
                                        filtered_ref
                                            .binary_search_by_key(&seq, |&idx| frames_ref[idx].seq)
                                            .ok()
                                    });
                                    let tbl_resp = ui
                                        .table(&cols, filtered_len)
                                        .row_height(26.0)
                                        .selected(&mut sel_row)
                                        .h_fill()
                                        .show(|row, i| {
                                            let f = &frames_ref[filtered_ref[i]];
                                            row.text(format_args!("{}", f.seq))
                                                .mono()
                                                .muted()
                                                .tabular_nums(true);
                                            row.text(TimeHmsMs(f.timestamp_ms))
                                                .mono()
                                                .muted()
                                                .tabular_nums(true);
                                            let (dir_lbl, dir_col) = match f.direction {
                                                WsDirection::ClientToServer => ("↑ C→S", t.accent),
                                                WsDirection::ServerToClient => ("↓ S→C", t.success),
                                            };
                                            row.cell(|ui| {
                                                ui.text(dir_lbl)
                                                    .mono()
                                                    .text_size(11.5)
                                                    .text_color(dir_col);
                                            });
                                            row.text(f.opcode.label()).mono().muted();
                                            row.text(format_args!("{}B", f.payload.len()))
                                                .mono()
                                                .muted()
                                                .tabular_nums(true);
                                            row.cell(|ui| {
                                                ui.row()
                                                    .w_fill()
                                                    .h_fill()
                                                    .min_w(0)
                                                    .items_center()
                                                    .overflow_hidden()
                                                    .children(|ui| {
                                                        ui.text(f.preview.as_str())
                                                            .mono()
                                                            .truncate();
                                                    });
                                            });
                                        });
                                    if tbl_resp.changed()
                                        && let Some(r) = sel_row
                                        && let Some(&idx) = filtered_ref.get(r)
                                    {
                                        ws.selected_seq = Some(frames_ref[idx].seq);
                                    }
                                })
                                .second(|ui| {
                                    // Copy lightweight metadata only — zero `WsSessionFrame` clone!
                                    let selected_meta = ws
                                        .selected_seq
                                        .and_then(|seq| ws.frame_by_seq(seq))
                                        .or_else(|| ws.frames.last())
                                        .map(|f| (f.seq, f.direction, f.opcode, f.payload.len()));
                                    ui.column()
                                        .fill()
                                        .min_w(0)
                                        .min_h(0)
                                        .bg(t.background)
                                        .children(|ui| {
                                            let Some((seq, direction, opcode, payload_len)) =
                                                selected_meta
                                            else {
                                                ui.column().fill().center().children(|ui| {
                                                    show_quiet_empty(
                                                        ui,
                                                        IconName::Eye,
                                                        "点击上方任意帧查看完整载荷",
                                                    );
                                                });
                                                return;
                                            };

                                            let mut copy_clicked = false;
                                            let mut fill_clicked = false;
                                            let insp_w = ui.available_width();
                                            let mut render_insp_bar =
                                                |ui: &mut Ui<'_>, use_spacer: bool| {
                                                    ui.row()
                                                        .when(use_spacer, |r| r.w_fill())
                                                        .min_w(0)
                                                        .items_center()
                                                        .overflow_hidden()
                                                        .children(|ui| {
                                                            ui.text(format_args!(
                                                                "#{seq} · {} · {} · {payload_len}B",
                                                                direction.short_label(),
                                                                opcode.label(),
                                                            ))
                                                            .mono()
                                                            .text_size(11.5)
                                                            .truncate();
                                                        });
                                                    ui.segmented(&mut ws.inspector_mode)
                                                        .small()
                                                        .aria_label("WS 帧载荷视图")
                                                        .children(|g| {
                                                            g.item(
                                                                WsFramePayloadMode::Pretty,
                                                                "Pretty",
                                                            );
                                                            g.item(
                                                                WsFramePayloadMode::Text,
                                                                "Text",
                                                            );
                                                            g.item(WsFramePayloadMode::Hex, "Hex");
                                                        });
                                                    if ui
                                                        .button("填回发送框")
                                                        .small()
                                                        .ghost()
                                                        .clicked()
                                                    {
                                                        fill_clicked = true;
                                                    }
                                                    if ui
                                                        .button("复制")
                                                        .icon(IconName::Copy)
                                                        .small()
                                                        .ghost()
                                                        .clicked()
                                                    {
                                                        copy_clicked = true;
                                                    }
                                                };
                                            if insp_w >= 470.0 {
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .h(30)
                                                    .px(10)
                                                    .gap(8)
                                                    .items_center()
                                                    .overflow_hidden()
                                                    .bg(t.background)
                                                    .children(|ui| render_insp_bar(ui, true));
                                            } else {
                                                ui.flow()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .min_h(30)
                                                    .px(10)
                                                    .py(4)
                                                    .gap_x(6)
                                                    .gap_y(4)
                                                    .items_center()
                                                    .bg(t.background)
                                                    .children(|ui| render_insp_bar(ui, false));
                                            }
                                            ui.separator();

                                            let mode = ws.inspector_mode;
                                            let formatted = ws.ensure_inspector_text(seq, mode);
                                            if copy_clicked {
                                                action = Some(WsRepeaterAction::CopyText(
                                                    formatted.to_owned(),
                                                    "已复制 WebSocket 帧载荷",
                                                ));
                                            }
                                            if fill_clicked {
                                                action =
                                                    Some(WsRepeaterAction::FillComposerFromFrame(seq));
                                            }
                                            ui.scroll().fill().children(|ui| {
                                                ui.column().w_fill().p(10).children(|ui| {
                                                    ui.text(formatted).mono().text_size(12.0);
                                                });
                                            });
                                        });
                                });
                            ws.detail_height = detail_h;
                        });
                });

            if (left_w - before_left_w).abs() > 0.5 && body_w > 1.0 {
                ws.split_ratio = (left_w / body_w).clamp(0.22, 0.72);
            }
        });

    if edited {
        if let Some(ws) = app.ws_repeaters.get_mut(&ws_id) {
            ws.dirty = true;
        }
        app.set_tab_dirty(ws_id, true);
    }

    if let Some(act) = action {
        match act {
            WsRepeaterAction::Connect | WsRepeaterAction::Reconnect => {
                app.connect_ws_repeater_tab(ws_id);
            }
            WsRepeaterAction::Disconnect => {
                app.disconnect_ws_repeater_tab(ws_id);
            }
            WsRepeaterAction::SendMessage => {
                app.send_ws_repeater_tab_message(ws_id);
            }
            WsRepeaterAction::Save => {
                app.save_ws_repeater_tab(ws_id);
            }
            WsRepeaterAction::OpenAsSource(path) => {
                app.open_file_tab(path);
            }
            WsRepeaterAction::SavePreset => {
                let mut marked = false;
                if let Some(ws) = app.ws_repeaters.get_mut(&ws_id) {
                    let payload = ws.composer_text.trim().to_owned();
                    if !payload.is_empty() {
                        let is_binary = ws.composer_kind == WsComposerKind::BinaryHex;
                        ws.add_saved_preset(is_binary, payload);
                        marked = true;
                    }
                }
                if marked {
                    app.set_tab_dirty(ws_id, true);
                }
            }
            WsRepeaterAction::RemovePreset(idx) => {
                let mut marked = false;
                if let Some(ws) = app.ws_repeaters.get_mut(&ws_id)
                    && ws.remove_saved_preset(idx)
                {
                    marked = true;
                }
                if marked {
                    app.set_tab_dirty(ws_id, true);
                }
            }
            WsRepeaterAction::FillFromPreset(idx) => {
                if let Some(ws) = app.ws_repeaters.get_mut(&ws_id)
                    && let Some(msg) = ws.saved_messages.get(idx).cloned()
                {
                    ws.composer_kind = if msg.is_binary {
                        WsComposerKind::BinaryHex
                    } else {
                        WsComposerKind::Text
                    };
                    ws.composer_text = msg.payload;
                }
            }
            WsRepeaterAction::FillComposerFromFrame(seq) => {
                if let Some(ws) = app.ws_repeaters.get_mut(&ws_id) {
                    let filled = ws.frame_by_seq(seq).map(|frame| {
                        if frame.opcode == WsOpcode::Binary {
                            let mut hex =
                                String::with_capacity(frame.payload.len().saturating_mul(3));
                            for (i, &b) in frame.payload.iter().enumerate() {
                                if i > 0 {
                                    hex.push(' ');
                                }
                                let _ = write!(hex, "{b:02x}");
                            }
                            (WsComposerKind::BinaryHex, hex)
                        } else {
                            (
                                WsComposerKind::Text,
                                String::from_utf8_lossy(&frame.payload).into_owned(),
                            )
                        }
                    });
                    if let Some((kind, text)) = filled {
                        ws.composer_kind = kind;
                        ws.composer_text = text;
                    }
                }
            }
            WsRepeaterAction::ClearFrames => {
                if let Some(ws) = app.ws_repeaters.get_mut(&ws_id) {
                    ws.clear_frames();
                }
            }
            WsRepeaterAction::CopyText(text, msg) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some(msg.to_owned());
            }
        }
    }
}

/// Builds a concise single-line preview for a live WebSocket Repeater frame.
pub fn ws_frame_preview(opcode: WsOpcode, payload: &[u8]) -> String {
    preview_frame_line(opcode, payload)
}
