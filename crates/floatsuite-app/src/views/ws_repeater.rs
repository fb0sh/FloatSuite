//! File-first WebSocket Repeater view (`requests/*.ws`): editable Upgrade handshake, live
//! full-duplex RFC 6455 session, Text/Binary/Ping composer, saved message presets, and frame inspector.

use std::path::PathBuf;

use cpui::{Align, IconName, TableColumn, Tone, Ui};
use floatsuite_core::ws_wire::{WsDirection, WsOpcode, parse_close_payload};

use crate::state::{
    FloatSuiteApp, WsComposerKind, WsDirectionFilter, WsFramePayloadMode, format_time_hms_ms,
};
use crate::views::{show_quiet_empty, with_toolbar_controls};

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
    let mut out = String::new();
    for (row_idx, chunk) in slice.chunks(16).enumerate() {
        let offset = row_idx * 16;
        out.push_str(&format!("{offset:08x}  "));
        for i in 0..16 {
            if i < chunk.len() {
                out.push_str(&format!("{:02x} ", chunk[i]));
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
        out.push_str(&format!(
            "\n… 仅展示前 {} 字节（总长度 {} 字节）",
            MAX_HEX_BYTES,
            bytes.len()
        ));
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
        let hex_prefix: String = payload
            .iter()
            .take(24)
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        return if payload.len() > 24 {
            format!("[Binary {}B] {hex_prefix}…", payload.len())
        } else {
            format!("[Binary {}B] {hex_prefix}", payload.len())
        };
    }
    let sample = &payload[..payload.len().min(384)];
    let text = String::from_utf8_lossy(sample);
    let mut out = String::new();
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

/// Renders a single `.ws` WebSocket Repeater tab.
pub fn show_ws_repeater_view(app: &mut FloatSuiteApp, ws_id: u64, ui: &mut Ui<'_>) {
    let t = ui.theme();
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
            let avail_w = ui.available_width();
            ui.row()
                .w_fill()
                .min_w(0)
                .h(38)
                .px(10)
                .gap(8)
                .items_center()
                .overflow_hidden()
                .bg(t.background)
                .children(|ui| {
                    with_toolbar_controls(ui, |ui| {
                        let mut scheme_val = if ws.scheme.eq_ignore_ascii_case("ws") {
                            "ws"
                        } else {
                            "wss"
                        };
                        if ui
                            .select(&mut scheme_val, &WS_SCHEME_OPTIONS)
                            .small()
                            .w(68)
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

                        ui.spacer();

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
                });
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
                                        .h(30)
                                        .px(10)
                                        .gap(6)
                                        .items_center()
                                        .bg(t.background)
                                        .children(|ui| {
                                            ui.text("Handshake (HTTP/1.1 Upgrade)").text_size(12.0);
                                            if let Some(code) = ws.handshake_status {
                                                ui.badge(format_args!("{code}"))
                                                    .tone(Tone::Success);
                                            }
                                            ui.spacer();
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
                            ui.column()
                                .fill()
                                .min_w(0)
                                .min_h(0)
                                .bg(t.background)
                                .children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .h(32)
                                        .px(10)
                                        .gap(6)
                                        .items_center()
                                        .bg(t.background)
                                        .children(|ui| {
                                            ui.text("发送帧").text_size(12.0);
                                            ui.segmented(&mut ws.composer_kind)
                                                .small()
                                                .aria_label("WebSocket 发送帧类型")
                                                .children(|g| {
                                                    g.item(WsComposerKind::Text, "Text");
                                                    g.item(WsComposerKind::BinaryHex, "Binary Hex");
                                                    g.item(WsComposerKind::Ping, "Ping");
                                                });
                                            ui.spacer();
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
                                                .clicked()
                                            {
                                                action = Some(WsRepeaterAction::SendMessage);
                                            }
                                        });
                                    ui.separator();

                                    if !ws.saved_messages.is_empty() {
                                        let preset_labels: Vec<(String, bool)> = ws
                                            .saved_messages
                                            .iter()
                                            .map(|m| {
                                                let s = m.payload.replace('\n', " ");
                                                let short: String = s.chars().take(28).collect();
                                                (short, m.is_binary)
                                            })
                                            .collect();
                                        ui.flow()
                                            .w_fill()
                                            .px(8)
                                            .py(5)
                                            .gap_x(6)
                                            .gap_y(4)
                                            .items_center()
                                            .children(|ui| {
                                                for (i, (label, is_bin)) in
                                                    preset_labels.iter().enumerate()
                                                {
                                                    let is_bin = *is_bin;
                                                    ui.key(i, |ui| {
                                                        ui.row()
                                                            .gap(2)
                                                            .items_center()
                                                            .children(|ui| {
                                                                let tag = if is_bin {
                                                                    format!("HEX: {label}")
                                                                } else {
                                                                    label.clone()
                                                                };
                                                                if ui
                                                                    .button(tag.as_str())
                                                                    .small()
                                                                    .outline()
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
                    let needle = ws.filter.trim().to_ascii_lowercase();
                    let dir_filter = ws.dir_filter;
                    let filtered_indices: Vec<usize> = ws
                        .frames
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| {
                            let dir_ok = match dir_filter {
                                WsDirectionFilter::All => true,
                                WsDirectionFilter::ClientToServer => {
                                    f.direction == WsDirection::ClientToServer
                                }
                                WsDirectionFilter::ServerToClient => {
                                    f.direction == WsDirection::ServerToClient
                                }
                            };
                            if !dir_ok {
                                return false;
                            }
                            if needle.is_empty() {
                                return true;
                            }
                            f.preview.to_ascii_lowercase().contains(&needle)
                                || f.opcode.label().to_ascii_lowercase().contains(&needle)
                        })
                        .map(|(i, _)| i)
                        .collect();

                    ui.column()
                        .fill()
                        .min_w(0)
                        .min_h(0)
                        .bg(t.background)
                        .children(|ui| {
                            // Timeline toolbar
                            ui.row()
                                .w_fill()
                                .h(32)
                                .px(10)
                                .gap(6)
                                .items_center()
                                .overflow_hidden()
                                .bg(t.background)
                                .children(|ui| {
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
                                        ui.spacer();
                                        if !ws.frames.is_empty()
                                            && ui
                                                .button("清空")
                                                .small()
                                                .ghost()
                                                .clicked()
                                        {
                                            action = Some(WsRepeaterAction::ClearFrames);
                                        }
                                    });
                                });
                            ui.separator();

                            let mut detail_h = ws.detail_height;
                            ui.resizable(&mut detail_h)
                                .vertical()
                                .size_second()
                                .min(110)
                                .max(420)
                                .min_rest(110)
                                .first(|ui| {
                                    if filtered_indices.is_empty() {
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
                                    let mut sel_row = ws.selected_seq.and_then(|seq| {
                                        filtered_indices
                                            .iter()
                                            .position(|&idx| ws.frames[idx].seq == seq)
                                    });
                                    let frames_ref = &ws.frames;
                                    let tbl_resp = ui
                                        .table(&cols, filtered_indices.len())
                                        .row_height(26.0)
                                        .selected(&mut sel_row)
                                        .h_fill()
                                        .show(|row, i| {
                                            let f = &frames_ref[filtered_indices[i]];
                                            row.text(format_args!("{}", f.seq))
                                                .mono()
                                                .muted()
                                                .tabular_nums(true);
                                            let ts = format_time_hms_ms(f.timestamp_ms);
                                            row.text(ts.as_str())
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
                                            row.text(f.preview.as_str()).mono().truncate();
                                        });
                                    if tbl_resp.changed()
                                        && let Some(r) = sel_row
                                        && let Some(&idx) = filtered_indices.get(r)
                                    {
                                        ws.selected_seq = Some(ws.frames[idx].seq);
                                    }
                                })
                                .second(|ui| {
                                    let selected = ws
                                        .selected_seq
                                        .and_then(|seq| ws.frames.iter().find(|f| f.seq == seq))
                                        .or_else(|| ws.frames.last())
                                        .cloned();
                                    ui.column()
                                        .fill()
                                        .min_w(0)
                                        .min_h(0)
                                        .bg(t.background)
                                        .children(|ui| {
                                            let Some(frame) = selected else {
                                                ui.column().fill().center().children(|ui| {
                                                    show_quiet_empty(
                                                        ui,
                                                        IconName::Eye,
                                                        "点击上方任意帧查看完整载荷",
                                                    );
                                                });
                                                return;
                                            };
                                            let formatted = format_ws_payload(
                                                frame.opcode,
                                                &frame.payload,
                                                ws.inspector_mode,
                                            );
                                            ui.row()
                                                .w_fill()
                                                .h(30)
                                                .px(10)
                                                .gap(8)
                                                .items_center()
                                                .bg(t.background)
                                                .children(|ui| {
                                                    ui.text(format_args!(
                                                        "#{} · {} · {} · {}B",
                                                        frame.seq,
                                                        frame.direction.short_label(),
                                                        frame.opcode.label(),
                                                        frame.payload.len()
                                                    ))
                                                    .mono()
                                                    .text_size(11.5);
                                                    ui.spacer();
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
                                                        if frame.opcode == WsOpcode::Binary {
                                                            ws.composer_kind =
                                                                WsComposerKind::BinaryHex;
                                                            ws.composer_text = frame
                                                                .payload
                                                                .iter()
                                                                .map(|b| format!("{b:02x}"))
                                                                .collect::<Vec<_>>()
                                                                .join(" ");
                                                        } else {
                                                            ws.composer_kind = WsComposerKind::Text;
                                                            ws.composer_text =
                                                                String::from_utf8_lossy(
                                                                    &frame.payload,
                                                                )
                                                                .into_owned();
                                                        }
                                                    }
                                                    if ui
                                                        .button("复制")
                                                        .icon(IconName::Copy)
                                                        .small()
                                                        .ghost()
                                                        .clicked()
                                                    {
                                                        action = Some(WsRepeaterAction::CopyText(
                                                            formatted.clone(),
                                                            "已复制 WebSocket 帧载荷",
                                                        ));
                                                    }
                                                });
                                            ui.separator();
                                            ui.scroll().fill().children(|ui| {
                                                ui.column().w_fill().p(10).children(|ui| {
                                                    ui.text(formatted.as_str())
                                                        .mono()
                                                        .text_size(12.0);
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

    if edited && let Some(ws) = app.ws_repeaters.get_mut(&ws_id) {
        ws.dirty = true;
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
                if let Some(ws) = app.ws_repeaters.get_mut(&ws_id) {
                    let payload = ws.composer_text.trim().to_owned();
                    if !payload.is_empty() {
                        ws.saved_messages
                            .push(floatsuite_core::ws_file::WsSavedMessage {
                                is_binary: ws.composer_kind == WsComposerKind::BinaryHex,
                                payload,
                            });
                        ws.dirty = true;
                    }
                }
            }
            WsRepeaterAction::RemovePreset(idx) => {
                if let Some(ws) = app.ws_repeaters.get_mut(&ws_id)
                    && idx < ws.saved_messages.len()
                {
                    ws.saved_messages.remove(idx);
                    ws.dirty = true;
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
            WsRepeaterAction::ClearFrames => {
                if let Some(ws) = app.ws_repeaters.get_mut(&ws_id) {
                    ws.frames.clear();
                    ws.selected_seq = None;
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
