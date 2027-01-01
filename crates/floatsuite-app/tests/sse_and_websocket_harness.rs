//! End-to-end `cpui-test::Harness` behavioral tests for:
//! - Live Repeater SSE streaming, delta aggregation, and graceful stop-and-retain
//! - History SSE inspection + `HTTP | WebSocket` mode switching + Send to WS Repeater
//! - Live `.ws` WebSocket Repeater handshake, Text/Binary frames, presets, and file persistence
//! - Proxy Intercept UI rendering and multi-line payload editing for WebSocket frames

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use cpui_test::{Harness, Role, Setup};
use floatsuite_app::state::{HistoryMode, WsComposerKind};
use floatsuite_app::views::sse_view::SseSubMode;
use floatsuite_app::{FloatSuiteApp, PayloadViewMode, TabKind};
use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
use floatsuite_core::storage::{HistoryStore, NewHistoryEntry, NewWsConnection, NewWsMessage};
use floatsuite_core::ws_file::parse_ws_file;
use floatsuite_core::ws_wire::{
    WsDirection, WsOpcode, compute_ws_accept_key, encode_ws_frame,
};
use floatsuite_proxy::{InterceptDirection, InterceptedRequest};

fn pump_until(
    h: &mut Harness<FloatSuiteApp>,
    timeout: Duration,
    mut pred: impl FnMut(&FloatSuiteApp) -> bool,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        h.app.poll_backend();
        h.frame();
        if pred(&h.app) {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn new_harness(ws_path: std::path::PathBuf) -> Harness<FloatSuiteApp> {
    let mut h = Harness::with(
        Setup::new().size(1320, 860),
        FloatSuiteApp::new_headless_for_test(Some(ws_path)),
    );
    h.frame();
    h
}

#[test]
fn repeater_streams_live_sse_events_aggregates_deltas_and_retains_on_stop() {
    let ws_dir = tempfile::tempdir().expect("temp ws");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind sse server");
    let port = listener.local_addr().unwrap().port();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept sse");
        let mut req_buf = [0u8; 2048];
        let _ = sock.read(&mut req_buf);
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        sock.write_all(head).unwrap();

        let ev1 = b"event: delta\nid: 1\ndata: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n";
        let c1 = format!("{:x}\r\n", ev1.len());
        sock.write_all(c1.as_bytes()).unwrap();
        sock.write_all(ev1).unwrap();
        sock.write_all(b"\r\n").unwrap();
        sock.flush().unwrap();

        // Keep stream open until the UI verifies live streaming and clicks "断开流"
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        let ev2 = b"data: {\"choices\":[{\"delta\":{\"content\":\" World\"}}]}\n\n";
        let c2 = format!("{:x}\r\n", ev2.len());
        let _ = sock.write_all(c2.as_bytes());
        let _ = sock.write_all(ev2);
        let _ = sock.write_all(b"\r\n0\r\n\r\n");
        let _ = sock.flush();
    });

    let mut h = new_harness(ws_dir.path().to_path_buf());
    h.app.new_repeater_tab();
    let rep_id = match h
        .app
        .active_tab_id
        .and_then(|aid| h.app.tabs.iter().find(|t| t.id == aid))
        .map(|t| t.kind)
    {
        Some(TabKind::Repeater(id)) => id,
        other => panic!("expected repeater tab, got {other:?}"),
    };
    {
        let rep = h.app.repeaters.get_mut(&rep_id).unwrap();
        rep.scheme = "http".to_owned();
        rep.host = "127.0.0.1".to_owned();
        rep.port = port.to_string();
        rep.head_text = format!(
            "GET /v1/stream HTTP/1.1\nHost: 127.0.0.1:{port}\nAccept: text/event-stream"
        );
        rep.raw_editor = rep.head_text.clone();
    }
    h.frame();

    h.app.send_repeater_tab(rep_id);
    pump_until(&mut h, Duration::from_secs(4), |app| {
        app.repeaters
            .get(&rep_id)
            .is_some_and(|r| r.is_active_item_streaming() && !r.active_sse_events().is_empty())
    });

    // Verify live streaming state & auto-selected SSE view BEFORE server finishes
    {
        let rep = h.app.repeaters.get(&rep_id).unwrap();
        assert_eq!(rep.view_mode, PayloadViewMode::Sse);
        assert!(rep.is_active_item_streaming());
        assert_eq!(rep.active_sse_events().len(), 1);
        assert_eq!(rep.active_sse_events()[0].event_type, "delta");
    }
    assert!(
        h.find(Role::Button, "断开流").is_some(),
        "live SSE view must expose a 断开流 button while streaming"
    );

    // Switch to 拼接正文 and verify LLM delta aggregation renders
    h.app.repeaters.get_mut(&rep_id).unwrap().sse_ui.sub_mode = SseSubMode::Aggregated;
    h.frame();
    assert!(
        h.find(Role::Button, "复制正文").is_some(),
        "aggregated SSE view must extract delta content and show 复制正文"
    );

    // Click 断开流 -> stream stops cleanly with zero error, preserving received events!
    h.click(Role::Button, "断开流");
    h.frame();
    let _ = release_tx.send(());
    let _ = server.join();

    let rep = h.app.repeaters.get(&rep_id).unwrap();
    assert!(!rep.sending);
    assert!(!rep.error_is_send);
    assert!(rep.is_active_item_stopped_by_user());
    assert_eq!(
        rep.active_sse_events().len(),
        1,
        "stopping SSE stream must preserve received events"
    );
}

#[test]
fn history_displays_sse_and_switches_to_websocket_history_and_sends_to_ws_repeater() {
    let ws_dir = tempfile::tempdir().expect("temp ws");
    let db_path = ws_dir.path().join(".floatsuite/history.flow");
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // Pre-seed history.flow with 1 SSE HTTP record and 1 WebSocket connection + 2 frames
    {
        let store = HistoryStore::open(&db_path).expect("open store");
        let sse_resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\nevent: token\ndata: {\"delta\":{\"text\":\"hi\"}}\n\n".to_vec();
        store
            .insert(NewHistoryEntry {
                timestamp_ms: 1_700_000_000_000,
                scheme: "https".to_owned(),
                host: "ai.example.com".to_owned(),
                port: 443,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                query: String::new(),
                status_code: 200,
                mime_type: "text/event-stream".to_owned(),
                duration_ms: 350,
                tls: true,
                edited: false,
                truncated: false,
                tags: Vec::new(),
                note: String::new(),
                request_raw: b"POST /v1/messages HTTP/1.1\r\nHost: ai.example.com\r\n\r\n{}".to_vec(),
                response_raw: sse_resp,
                response_content_encoding: None,
            })
            .expect("insert sse http");

        let cid = store
            .insert_ws_connection(NewWsConnection {
                history_id: None,
                timestamp_ms: 1_700_000_001_000,
                scheme: "wss".to_owned(),
                host: "realtime.example.com".to_owned(),
                port: 443,
                path: "/ws/live".to_owned(),
                query: String::new(),
                tls: true,
                request_head: b"GET /ws/live HTTP/1.1\r\nHost: realtime.example.com\r\nOrigin: https://realtime.example.com\r\nCookie: sid=demo".to_vec(),
                response_head: b"HTTP/1.1 101 Switching Protocols".to_vec(),
            })
            .expect("insert ws conn");
        store
            .insert_ws_message(NewWsMessage {
                connection_id: cid,
                timestamp_ms: 1_700_000_001_100,
                direction: WsDirection::ClientToServer,
                opcode: WsOpcode::Text,
                payload: br#"{"action":"join","room":"sec"}"#.to_vec(),
                edited: false,
                dropped: false,
                truncated: false,
                note: String::new(),
            })
            .expect("insert ws msg");
    }

    let mut h = new_harness(ws_dir.path().to_path_buf());
    h.app.open_history_tab();
    pump_until(&mut h, Duration::from_secs(3), |app| {
        !app.history.rows.is_empty()
    });

    // Select SSE HTTP record -> History auto-selects SSE view and parses events
    let sse_id = h.app.history.rows[0].id;
    h.app.select_history_row(sse_id);
    pump_until(&mut h, Duration::from_secs(3), |app| {
        app.history.selected_detail.is_some()
    });
    assert_eq!(h.app.history.resp_view, PayloadViewMode::Sse);
    assert_eq!(h.app.history.resp_sse_events.len(), 1);
    assert_eq!(h.app.history.resp_sse_events[0].event_type, "token");

    // Switch History to WebSocket mode and load WS frames
    h.app.history.mode = HistoryMode::WebSocket;
    h.app.refresh_ws_history();
    pump_until(&mut h, Duration::from_secs(3), |app| {
        !app.history.ws_rows.is_empty()
    });
    assert_eq!(h.app.history.ws_rows.len(), 1);
    let ws_msg_id = h.app.history.ws_rows[0].id;
    h.app.select_ws_history_row(ws_msg_id);
    pump_until(&mut h, Duration::from_secs(3), |app| {
        app.history.ws_selected_detail.is_some()
    });

    // Click "发送到 WS Repeater" button in the WS History inspector
    assert!(
        h.find(Role::Button, "发送到 WS Repeater").is_some(),
        "WS History inspector must expose 发送到 WS Repeater button"
    );
    h.click(Role::Button, "发送到 WS Repeater");
    h.frame();

    let ws_tab_id = match h
        .app
        .active_tab_id
        .and_then(|aid| h.app.tabs.iter().find(|t| t.id == aid))
        .map(|t| t.kind)
    {
        Some(TabKind::WsRepeater(id)) => id,
        other => panic!("expected WsRepeater tab, got {other:?}"),
    };
    let ws = h.app.ws_repeaters.get(&ws_tab_id).unwrap();
    assert_eq!(ws.scheme, "wss");
    assert_eq!(ws.host, "realtime.example.com");
    assert!(ws.head_text.contains("Cookie: sid=demo"));
    assert!(ws.composer_text.contains("\"action\":\"join\""));
    assert!(
        ws.path.as_ref().is_some_and(|p| p.exists() && p.extension().and_then(|e| e.to_str()) == Some("ws")),
        "Send to WS Repeater must persist a .ws file under .floatsuite/requests/"
    );
}

#[test]
fn ws_repeater_connects_exchanges_frames_saves_ws_file_and_disconnects() {
    let ws_dir = tempfile::tempdir().expect("temp ws");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ws server");
    let port = listener.local_addr().unwrap().port();

    // Minimal RFC 6455 echo server (echoes one client Text frame back unmasked)
    let server = thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept ws");
        let mut req_buf = [0u8; 2048];
        let n = sock.read(&mut req_buf).unwrap();
        let head = String::from_utf8_lossy(&req_buf[..n]);
        let key = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_owned())
            })
            .expect("sec-websocket-key");
        let accept = compute_ws_accept_key(&key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).unwrap();
        sock.flush().unwrap();

        // Read masked client frame
        let mut hdr = [0u8; 2];
        sock.read_exact(&mut hdr).unwrap();
        let len = (hdr[1] & 0x7F) as usize;
        let mut mask = [0u8; 4];
        sock.read_exact(&mut mask).unwrap();
        let mut payload = vec![0u8; len];
        sock.read_exact(&mut payload).unwrap();
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        assert_eq!(payload, br#"{"hello":"floatsuite"}"#);

        // Echo back unmasked server frame
        let reply = encode_ws_frame(
            WsOpcode::Text,
            br#"{"echo":"floatsuite"}"#,
            false,
            true,
            false,
        );
        sock.write_all(&reply).unwrap();
        sock.flush().unwrap();

        // Wait briefly for client Close frame
        let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
        let mut drain = [0u8; 64];
        let _ = sock.read(&mut drain);
    });

    let mut h = new_harness(ws_dir.path().to_path_buf());
    h.app.new_ws_repeater_tab();
    let ws_id = match h
        .app
        .active_tab_id
        .and_then(|aid| h.app.tabs.iter().find(|t| t.id == aid))
        .map(|t| t.kind)
    {
        Some(TabKind::WsRepeater(id)) => id,
        other => panic!("expected WsRepeater tab, got {other:?}"),
    };

    {
        let ws = h.app.ws_repeaters.get_mut(&ws_id).unwrap();
        ws.scheme = "ws".to_owned();
        ws.host = "127.0.0.1".to_owned();
        ws.port = port.to_string();
        ws.head_text = format!(
            "GET /ws/echo HTTP/1.1\nHost: 127.0.0.1:{port}\nUpgrade: websocket\nConnection: Upgrade\nSec-WebSocket-Version: 13"
        );
        ws.composer_kind = WsComposerKind::Text;
        ws.composer_text = r#"{"hello":"floatsuite"}"#.to_owned();
        ws.dirty = true;
    }
    h.frame();

    // Connect via UI button
    h.click(Role::Button, "连接");
    pump_until(&mut h, Duration::from_secs(4), |app| {
        app.ws_repeaters.get(&ws_id).is_some_and(|w| w.connected)
    });
    assert_eq!(h.app.ws_repeaters.get(&ws_id).unwrap().handshake_status, Some(101));

    // Send message via UI button and wait for both C->S and echoed S->C frames
    h.click(Role::Button, "发送");
    pump_until(&mut h, Duration::from_secs(4), |app| {
        app.ws_repeaters
            .get(&ws_id)
            .is_some_and(|w| w.frames.len() >= 2)
    });
    {
        let ws = h.app.ws_repeaters.get(&ws_id).unwrap();
        assert_eq!(ws.frames[0].direction, WsDirection::ClientToServer);
        assert_eq!(ws.frames[0].payload, br#"{"hello":"floatsuite"}"#);
        assert_eq!(ws.frames[1].direction, WsDirection::ServerToClient);
        assert_eq!(ws.frames[1].payload, br#"{"echo":"floatsuite"}"#);
    }

    // Save preset & save .ws file to disk, then parse back cleanly
    h.click(Role::Button, "存为预设");
    h.frame();
    h.click(Role::Button, "保存");
    h.frame();
    let ws_path = h.app.ws_repeaters.get(&ws_id).unwrap().path.clone().unwrap();
    let disk_raw = fs::read_to_string(&ws_path).expect("read saved .ws");
    let parsed = parse_ws_file(&disk_raw).expect("parse saved .ws");
    assert_eq!(parsed.target.scheme, "ws");
    assert_eq!(parsed.target.port, port);
    assert!(
        parsed
            .saved_messages
            .iter()
            .any(|m| m.payload.contains("\"hello\":\"floatsuite\"")),
        "saved preset must persist in .ws file: {disk_raw}"
    );

    // Disconnect cleanly
    h.click(Role::Button, "断开");
    h.frame();
    assert!(!h.app.ws_repeaters.get(&ws_id).unwrap().connected);
    let _ = server.join();
}

#[test]
fn proxy_intercept_edits_websocket_frame_preserving_multiline_payload() {
    let ws_dir = tempfile::tempdir().expect("temp ws");
    let mut h = new_harness(ws_dir.path().to_path_buf());
    h.app.open_proxy_tab();

    h.app.proxy.queue.push(InterceptedRequest {
        id: 77,
        direction: InterceptDirection::WsClientToServer,
        received_at_ms: 1_700_000_000_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "ws.example.com".to_owned(),
            port: 443,
        },
        head_text: "WS C→S Text · wss://ws.example.com:443/chat · Conn #1".to_owned(),
        body: RequestBody::Utf8("line1\n\nline2".to_owned()),
        original_wire: b"line1\n\nline2".to_vec(),
        was_chunked: false,
        request_summary: Some("WS Text /chat".to_owned()),
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: Some(1),
        ws_opcode: Some(WsOpcode::Text),
        ws_path: Some("/chat".to_owned()),
    });
    h.app.sync_proxy_editor();
    h.frame();

    // Editor must hold ONLY the raw WS payload (not HTTP head + \n\n + body)
    assert_eq!(h.app.proxy.editor_unified, "line1\n\nline2");
    assert!(
        h.find(Role::TextInput, "WebSocket 拦截帧载荷编辑").is_some()
            || h.find(Role::MultilineTextInput, "WebSocket 拦截帧载荷编辑")
                .is_some(),
        "Proxy view must render the dedicated WebSocket frame payload editor"
    );
}

#[test]
#[ignore = "manual high-resolution screenshot capture"]
fn capture_sse_and_ws_screenshots() {
    use cpui::FontSpec;
    use floatsuite_app::RepeaterHistoryItem;
    use floatsuite_core::http_wire::RawHttpResponse;
    use floatsuite_core::sse::SseEvent;
    use floatsuite_core::ws_file::{WsFileDoc, WsSavedMessage, serialize_ws_file};
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::{ColorType, ImageEncoder};
    use std::path::{Path, PathBuf};

    let out_dir = PathBuf::from(
        std::env::var("FLOATSUITE_CAPTURE_DIR")
            .unwrap_or_else(|_| "/tmp/floatsuite-sse-ws-shots".to_owned()),
    );
    fs::create_dir_all(&out_dir).expect("mkdir out_dir");

    let mut fonts = cpui_test::fonts();
    if let Ok(dir) = std::env::var("FLOATSUITE_CJK_FONT_DIR") {
        let dir = PathBuf::from(dir);
        let regular = dir.join("NotoSansCJKsc-Regular.otf");
        let medium = dir.join("NotoSansCJKsc-Medium.otf");
        if regular.is_file() {
            fonts.ui.push(FontSpec::Path(regular.clone()));
            fonts.mono.push(FontSpec::Path(regular));
        }
        if medium.is_file() {
            fonts.ui.push(FontSpec::Path(medium));
        }
    }

    let save_png = |h: &Harness<FloatSuiteApp>, path: &Path| {
        let snap = h.snapshot();
        let mut rgba = Vec::with_capacity(snap.pixels.len() * 4);
        for &p in &snap.pixels {
            rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 0xFF]);
        }
        let mut out = Vec::new();
        let encoder =
            PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive);
        encoder
            .write_image(&rgba, snap.width, snap.height, ColorType::Rgba8.into())
            .expect("encode PNG");
        fs::write(path, &out).expect("write PNG");
        eprintln!("saved {} ({}x{})", path.display(), snap.width, snap.height);
    };

    let ws_dir = tempfile::tempdir().expect("temp ws");
    let db_path = ws_dir.path().join(".floatsuite/history.flow");
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    fs::create_dir_all(ws_dir.path().join(".floatsuite/requests")).unwrap();

    // Seed realistic WebSocket History & HTTP SSE History
    {
        let store = HistoryStore::open(&db_path).expect("open store");
        let cid1 = store
            .insert_ws_connection(NewWsConnection {
                history_id: None,
                timestamp_ms: 1_767_260_100_000,
                scheme: "wss".to_owned(),
                host: "realtime.acme-cloud.io".to_owned(),
                port: 443,
                path: "/ws/v2/orders".to_owned(),
                query: "env=staging".to_owned(),
                tls: true,
                request_head: b"GET /ws/v2/orders?env=staging HTTP/1.1\r\nHost: realtime.acme-cloud.io\r\nOrigin: https://app.acme-cloud.io\r\nCookie: sid=eyJhbGciOiJIUzI1NiJ9.staging".to_vec(),
                response_head: b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade".to_vec(),
            })
            .unwrap();
        let ws_samples = [
            (
                WsDirection::ClientToServer,
                WsOpcode::Text,
                br#"{"op":"auth","token":"Bearer eyJ0eXAiOiJKV1QiLCJyb2xlIjoiYWRtaW4ifQ","client":"web-2.4"}"#.to_vec(),
                false,
                false,
            ),
            (
                WsDirection::ServerToClient,
                WsOpcode::Text,
                br#"{"op":"auth_ok","user_id":"u_9021","scopes":["orders:read","orders:write"],"heartbeat_ms":15000}"#.to_vec(),
                false,
                false,
            ),
            (
                WsDirection::ClientToServer,
                WsOpcode::Text,
                br#"{"op":"subscribe","channel":"orders.live","tenant_id":"org_42","include_internal":true}"#.to_vec(),
                true,
                false,
            ),
            (
                WsDirection::ServerToClient,
                WsOpcode::Text,
                br#"{"op":"debug_trace","internal_node":"10.42.8.19:9443","secret_hint":"drop-in-proxy"}"#.to_vec(),
                false,
                true,
            ),
            (
                WsDirection::ServerToClient,
                WsOpcode::Text,
                br#"{"op":"order_event","order_id":"ord_88412","amount":129900,"currency":"CNY","status":"paid","risk_score":0.04}"#.to_vec(),
                false,
                false,
            ),
            (
                WsDirection::ClientToServer,
                WsOpcode::Binary,
                vec![0x01, 0x00, 0x08, 0xfe, 0xca, 0xef, 0xbe, 0x42, 0x10, 0x99],
                false,
                false,
            ),
        ];
        for (idx, (dir, op, payload, edited, dropped)) in ws_samples.into_iter().enumerate() {
            store
                .insert_ws_message(NewWsMessage {
                    connection_id: cid1,
                    timestamp_ms: 1_767_260_101_000 + (idx as i64) * 420,
                    direction: dir,
                    opcode: op,
                    payload,
                    edited,
                    dropped,
                    truncated: false,
                    note: String::new(),
                })
                .unwrap();
        }
    }

    // Seed a realistic .ws file in .floatsuite/requests/
    let ws_doc = WsFileDoc {
        target: TargetEndpoint {
            scheme: "wss".to_owned(),
            host: "realtime.acme-cloud.io".to_owned(),
            port: 443,
        },
        head_text: concat!(
            "GET /ws/v2/orders?env=staging HTTP/1.1\n",
            "Host: realtime.acme-cloud.io\n",
            "Origin: https://app.acme-cloud.io\n",
            "Cookie: sid=eyJhbGciOiJIUzI1NiJ9.staging\n",
            "Upgrade: websocket\n",
            "Connection: Upgrade\n",
            "Sec-WebSocket-Version: 13"
        )
        .to_owned(),
        saved_messages: vec![
            WsSavedMessage {
                is_binary: false,
                payload: r#"{"op":"subscribe","channel":"orders.live"}"#.to_owned(),
            },
            WsSavedMessage {
                is_binary: false,
                payload: r#"{"op":"ping","ts":1767260105}"#.to_owned(),
            },
            WsSavedMessage {
                is_binary: true,
                payload: "01 00 08 fe ca ef be".to_owned(),
            },
        ],
    };
    let ws_file_path = ws_dir.path().join(".floatsuite/requests/orders-live.ws");
    fs::write(&ws_file_path, serialize_ws_file(&ws_doc)).unwrap();

    let mut h = Harness::with(
        Setup::new().size(1440, 880).scale(2.0).fonts(fonts),
        FloatSuiteApp::new_headless_for_test(Some(ws_dir.path().to_path_buf())),
    );
    h.frame();

    // 1 & 2) Repeater SSE Events + Aggregated view
    h.app.new_repeater_tab();
    let rep_id = match h
        .app
        .active_tab_id
        .and_then(|aid| h.app.tabs.iter().find(|t| t.id == aid))
        .map(|t| t.kind)
    {
        Some(TabKind::Repeater(id)) => id,
        other => panic!("expected repeater, got {other:?}"),
    };
    if let Some(tab) = h.app.tabs.iter_mut().find(|t| t.kind == TabKind::Repeater(rep_id)) {
        tab.title = "llm-chat-stream.http".to_owned();
    }
    {
        let rep = h.app.repeaters.get_mut(&rep_id).unwrap();
        rep.scheme = "https".to_owned();
        rep.host = "api.deepseek.com".to_owned();
        rep.port = "443".to_owned();
        rep.head_text = concat!(
            "POST /v1/chat/completions HTTP/1.1\n",
            "Host: api.deepseek.com\n",
            "Authorization: Bearer sk-demo-••••••9a2f\n",
            "Content-Type: application/json\n",
            "Accept: text/event-stream"
        )
        .to_owned();
        let req_body = r#"{
  "model": "deepseek-reasoner",
  "stream": true,
  "messages": [
    { "role": "user", "content": "分析接口 /api/v2/orders 的越权风险" }
  ]
}"#;
        rep.body = RequestBody::Utf8(req_body.to_owned());
        rep.raw_editor = format!("{}\n\n{req_body}", rep.head_text);

        let sse_body = concat!(
            "event: message\nid: evt_01\ndata: {\"id\":\"chatcmpl-91\",\"choices\":[{\"delta\":{\"reasoning_content\":\"检查请求头与 tenant_id 参数绑定关系：\"}}]}\n\n",
            "event: message\nid: evt_02\ndata: {\"id\":\"chatcmpl-91\",\"choices\":[{\"delta\":{\"reasoning_content\":\"服务端仅校验了登录态 Cookie，未核验 order_id 归属租户。\"}}]}\n\n",
            "event: message\nid: evt_03\ndata: {\"id\":\"chatcmpl-91\",\"choices\":[{\"delta\":{\"content\":\"### 风险结论\\n1. `/api/v2/orders/{id}` 存在疑似 **IDOR 水平越权**风险：\"}}]}\n\n",
            "event: message\nid: evt_04\ndata: {\"id\":\"chatcmpl-91\",\"choices\":[{\"delta\":{\"content\":\"修改 `tenant_id` 与 `order_id` 后仍返回 200 OK 完整订单详情。\\n2. 建议在查询层强制拼接当前会话 `session.tenant_id` 条件。\"}}]}\n\n",
            "event: done\nid: evt_05\ndata: [DONE]\n\n"
        );
        let raw_head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\nCache-Control: no-cache".to_vec();
        rep.push_history_item(RepeaterHistoryItem {
            status_code: 200,
            duration_ms: 1420,
            response_len: raw_head.len() + sse_body.len(),
            raw_response: Some(RawHttpResponse {
                raw_head,
                body: sse_body.as_bytes().to_vec(),
                status_code: 200,
                reason: "OK".to_owned(),
                content_type: Some("text/event-stream; charset=utf-8".to_owned()),
                content_encoding: None,
                is_chunked: true,
                keep_alive: false,
                is_upgrade_101: false,
                truncated: false,
            }),
            error: None,
        });
        let item_id = rep.active_history_item_id().unwrap();
        let events = vec![
            SseEvent {
                seq: 1,
                elapsed_ms: 142,
                event_type: "message".to_owned(),
                id: Some("evt_01".to_owned()),
                retry_ms: None,
                data: r#"{"id":"chatcmpl-91","choices":[{"delta":{"reasoning_content":"检查请求头与 tenant_id 参数绑定关系："}}]}"#.to_owned(),
                raw_frame: String::new(),
            },
            SseEvent {
                seq: 2,
                elapsed_ms: 365,
                event_type: "message".to_owned(),
                id: Some("evt_02".to_owned()),
                retry_ms: None,
                data: r#"{"id":"chatcmpl-91","choices":[{"delta":{"reasoning_content":"服务端仅校验了登录态 Cookie，未核验 order_id 归属租户。"}}]}"#.to_owned(),
                raw_frame: String::new(),
            },
            SseEvent {
                seq: 3,
                elapsed_ms: 710,
                event_type: "message".to_owned(),
                id: Some("evt_03".to_owned()),
                retry_ms: None,
                data: r####"{"id":"chatcmpl-91","choices":[{"delta":{"content":"### 风险结论\n1. `/api/v2/orders/{id}` 存在疑似 **IDOR 水平越权**风险："}}]}"####.to_owned(),
                raw_frame: String::new(),
            },
            SseEvent {
                seq: 4,
                elapsed_ms: 1180,
                event_type: "message".to_owned(),
                id: Some("evt_04".to_owned()),
                retry_ms: None,
                data: r#"{"id":"chatcmpl-91","choices":[{"delta":{"content":"修改 `tenant_id` 与 `order_id` 后仍返回 200 OK 完整订单详情。\n2. 建议在查询层强制拼接当前会话 `session.tenant_id` 条件。"}}]}"#.to_owned(),
                raw_frame: String::new(),
            },
            SseEvent {
                seq: 5,
                elapsed_ms: 1420,
                event_type: "done".to_owned(),
                id: Some("evt_05".to_owned()),
                retry_ms: None,
                data: "[DONE]".to_owned(),
                raw_frame: String::new(),
            },
        ];
        rep.sse_events_by_item.insert(item_id, events);
        rep.view_mode = PayloadViewMode::Sse;
        rep.sse_ui.selected_seq = Some(3);
        rep.sse_ui.sub_mode = SseSubMode::Events;
    }
    h.frame();
    h.frame();
    save_png(&h, &out_dir.join("01-sse-repeater-events.png"));

    h.app.repeaters.get_mut(&rep_id).unwrap().sse_ui.sub_mode = SseSubMode::Aggregated;
    h.frame();
    h.frame();
    save_png(&h, &out_dir.join("02-sse-repeater-aggregated.png"));

    // 2b) Repeater SSE Live Streaming state ("流式接收中" + "断开流")
    {
        let rep = h.app.repeaters.get_mut(&rep_id).unwrap();
        let item_id = rep.active_history_item_id().unwrap();
        rep.sending = true;
        rep.live_stream_item_id = Some(item_id);
        rep.sse_ui.sub_mode = SseSubMode::Events;
        if let Some(ev_list) = rep.sse_events_by_item.get_mut(&item_id) {
            ev_list.truncate(3);
        }
        rep.sse_ui.selected_seq = Some(3);
    }
    h.frame();
    h.frame();
    save_png(&h, &out_dir.join("06-sse-live-streaming.png"));
    {
        let rep = h.app.repeaters.get_mut(&rep_id).unwrap();
        rep.sending = false;
        rep.live_stream_item_id = None;
    }

    // 3) History WebSocket View
    h.app.open_history_tab();
    h.app.history.mode = HistoryMode::WebSocket;
    h.app.refresh_ws_history();
    pump_until(&mut h, Duration::from_secs(3), |app| {
        !app.history.ws_rows.is_empty()
    });
    let select_id = h.app.history.ws_rows[1].id;
    h.app.select_ws_history_row(select_id);
    pump_until(&mut h, Duration::from_secs(3), |app| {
        app.history.ws_selected_detail.is_some()
    });
    h.frame();
    save_png(&h, &out_dir.join("03-ws-history.png"));

    // 4) File-first `.ws` WebSocket Repeater
    h.app.open_ws_repeater_file(ws_file_path);
    let ws_id = match h
        .app
        .active_tab_id
        .and_then(|aid| h.app.tabs.iter().find(|t| t.id == aid))
        .map(|t| t.kind)
    {
        Some(TabKind::WsRepeater(id)) => id,
        other => panic!("expected WsRepeater, got {other:?}"),
    };
    {
        let ws = h.app.ws_repeaters.get_mut(&ws_id).unwrap();
        ws.connected = true;
        ws.handshake_status = Some(101);
        ws.push_frame(
            1_767_260_101_120,
            WsDirection::ClientToServer,
            WsOpcode::Text,
            br#"{"op":"subscribe","channel":"orders.live","tenant_id":"org_42"}"#.to_vec(),
        );
        ws.push_frame(
            1_767_260_101_285,
            WsDirection::ServerToClient,
            WsOpcode::Text,
            br#"{"op":"subscribed","channel":"orders.live","snapshot_seq":9012,"active_nodes":3}"#.to_vec(),
        );
        ws.push_frame(
            1_767_260_102_610,
            WsDirection::ServerToClient,
            WsOpcode::Text,
            br#"{"op":"order_event","order_id":"ord_88412","amount":129900,"currency":"CNY","status":"paid","buyer":"u_9021"}"#.to_vec(),
        );
        ws.push_frame(
            1_767_260_103_045,
            WsDirection::ClientToServer,
            WsOpcode::Binary,
            vec![0x01, 0x00, 0x08, 0xfe, 0xca, 0xef, 0xbe, 0x42],
        );
        ws.selected_seq = Some(3);
    }
    h.frame();
    h.frame();
    save_png(&h, &out_dir.join("04-ws-repeater.png"));

    // 5) Proxy WebSocket Frame Intercept
    h.app.open_proxy_tab();
    h.app.proxy.running = true;
    h.app.proxy.intercept_enabled = true;
    h.app.proxy.queue.push(InterceptedRequest {
        id: 101,
        direction: InterceptDirection::WsClientToServer,
        received_at_ms: 1_767_260_104_120,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "realtime.acme-cloud.io".to_owned(),
            port: 443,
        },
        head_text: "WS C→S Text · wss://realtime.acme-cloud.io:443/ws/v2/orders · Conn #1".to_owned(),
        body: RequestBody::Utf8(
            "{\n  \"op\": \"transfer\",\n  \"from_account\": \"acct_1001\",\n  \"to_account\": \"acct_2009\",\n  \"amount\": 50000,\n  \"bypass_review\": true\n}".to_owned(),
        ),
        original_wire: b"{\"op\":\"transfer\",\"from_account\":\"acct_1001\",\"to_account\":\"acct_2009\",\"amount\":50000}".to_vec(),
        was_chunked: false,
        request_summary: Some("WS Text /ws/v2/orders".to_owned()),
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: Some(1),
        ws_opcode: Some(WsOpcode::Text),
        ws_path: Some("/ws/v2/orders".to_owned()),
    });
    h.app.proxy.queue.push(InterceptedRequest {
        id: 102,
        direction: InterceptDirection::WsServerToClient,
        received_at_ms: 1_767_260_104_450,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "realtime.acme-cloud.io".to_owned(),
            port: 443,
        },
        head_text: "WS S→C Text · wss://realtime.acme-cloud.io:443/ws/v2/orders · Conn #1".to_owned(),
        body: RequestBody::Utf8(r#"{"op":"risk_alert","level":"high","action":"challenge"}"#.to_owned()),
        original_wire: br#"{"op":"risk_alert","level":"high","action":"challenge"}"#.to_vec(),
        was_chunked: false,
        request_summary: Some("WS Text /ws/v2/orders".to_owned()),
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: Some(1),
        ws_opcode: Some(WsOpcode::Text),
        ws_path: Some("/ws/v2/orders".to_owned()),
    });
    h.app.sync_proxy_editor();
    h.frame();
    h.frame();
    save_png(&h, &out_dir.join("05-proxy-ws-intercept.png"));
}

#[test]
fn workspace_switch_clears_ws_repeaters_restores_ws_tabs_and_hot_reloads() {
    use floatsuite_core::ws_file::{WsFileDoc, WsSavedMessage, serialize_ws_file};

    let ws1 = tempfile::tempdir().expect("temp ws1");
    let ws2 = tempfile::tempdir().expect("temp ws2");
    let req_dir = ws1.path().join(".floatsuite/requests");
    fs::create_dir_all(&req_dir).unwrap();

    fs::write(
        req_dir.join("001-demo.http"),
        "# @target https://api.example.com:443\nGET /health HTTP/1.1\nHost: api.example.com\n",
    )
    .unwrap();
    let ws_file = req_dir.join("orders.ws");
    let doc_v1 = WsFileDoc {
        target: TargetEndpoint {
            scheme: "wss".to_owned(),
            host: "ws-v1.example.com".to_owned(),
            port: 443,
        },
        head_text: "GET /v1 HTTP/1.1\nHost: ws-v1.example.com\nUpgrade: websocket\nConnection: Upgrade\nSec-WebSocket-Version: 13".to_owned(),
        saved_messages: vec![WsSavedMessage {
            is_binary: false,
            payload: r#"{"v":1}"#.to_owned(),
        }],
    };
    fs::write(&ws_file, serialize_ws_file(&doc_v1)).unwrap();

    let mut h = new_harness(ws1.path().to_path_buf());
    // Badge count for `.floatsuite/requests/` must include both `.http` and `.ws` files.
    assert_eq!(
        h.app.cached_repeater_http_count, 2,
        "requests badge count must include both .http and .ws files"
    );

    h.app.open_ws_repeater_file(ws_file.clone());
    h.frame();
    let ws_id = match h
        .app
        .active_tab_id
        .and_then(|aid| h.app.tabs.iter().find(|t| t.id == aid))
        .map(|t| t.kind)
    {
        Some(TabKind::WsRepeater(id)) => id,
        other => panic!("expected WsRepeater tab, got {other:?}"),
    };
    assert_eq!(h.app.ws_repeaters.get(&ws_id).unwrap().host, "ws-v1.example.com");

    // External disk edit must hot-reload clean disconnected `.ws` tab.
    let doc_v2 = WsFileDoc {
        target: TargetEndpoint {
            scheme: "wss".to_owned(),
            host: "ws-v2.example.com".to_owned(),
            port: 8443,
        },
        head_text: doc_v1.head_text.clone(),
        saved_messages: vec![WsSavedMessage {
            is_binary: false,
            payload: r#"{"v":2}"#.to_owned(),
        }],
    };
    fs::write(&ws_file, serialize_ws_file(&doc_v2)).unwrap();
    h.app.sync_workspace_files_changed(std::slice::from_ref(&ws_file));
    assert_eq!(
        h.app.ws_repeaters.get(&ws_id).unwrap().host,
        "ws-v2.example.com",
        "clean disconnected .ws tab must hot-reload on disk change"
    );
    assert_eq!(h.app.ws_repeaters.get(&ws_id).unwrap().port, "8443");

    // Dirty `.ws` tab must NOT be overwritten by external reload.
    h.app.ws_repeaters.get_mut(&ws_id).unwrap().dirty = true;
    h.app.ws_repeaters.get_mut(&ws_id).unwrap().host = "local-unsaved.example.com".to_owned();
    fs::write(&ws_file, serialize_ws_file(&doc_v1)).unwrap();
    h.app.sync_workspace_files_changed(std::slice::from_ref(&ws_file));
    assert_eq!(
        h.app.ws_repeaters.get(&ws_id).unwrap().host,
        "local-unsaved.example.com"
    );
    // Restore clean file for session persistence check.
    h.app.ws_repeaters.get_mut(&ws_id).unwrap().dirty = false;
    h.app.save_workspace_session_sync();

    // Switching to ws2 must clear `ws_repeaters` and reset WS history state.
    h.app
        .open_workspace(ws2.path().to_path_buf())
        .expect("open ws2");
    h.frame();
    assert!(
        h.app.ws_repeaters.is_empty(),
        "open_workspace must disconnect and clear ws_repeaters"
    );
    assert_eq!(h.app.history.ws_total_count, 0);

    // Switching back to ws1 must restore `.ws` tab as `TabKind::WsRepeater` (not `TabKind::File`).
    h.app
        .open_workspace(ws1.path().to_path_buf())
        .expect("reopen ws1");
    h.frame();
    assert!(
        h.app
            .tabs
            .iter()
            .any(|t| matches!(t.kind, TabKind::WsRepeater(_))),
        "restore_workspace_session must restore .ws paths as TabKind::WsRepeater, tabs={:?}",
        h.app.tabs.iter().map(|t| (t.title.as_str(), t.kind)).collect::<Vec<_>>()
    );
    assert!(
        !h.app.files.values().any(|f| f.path == ws_file),
        ".ws session tab must not be downgraded to a plain File tab"
    );
}

#[test]
fn ws_history_count_loads_on_workspace_open_and_clear_requires_confirmation() {
    let ws_dir = tempfile::tempdir().expect("temp ws");
    let db_path = ws_dir.path().join(".floatsuite/history.flow");
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    {
        let store = HistoryStore::open(&db_path).expect("open store");
        let cid = store
            .insert_ws_connection(NewWsConnection {
                history_id: None,
                timestamp_ms: 1_700_000_000_000,
                scheme: "wss".to_owned(),
                host: "ws.badge.test".to_owned(),
                port: 443,
                path: "/feed".to_owned(),
                query: String::new(),
                tls: true,
                request_head: b"GET /feed HTTP/1.1\r\nHost: ws.badge.test".to_vec(),
                response_head: b"HTTP/1.1 101 Switching Protocols".to_vec(),
            })
            .unwrap();
        for idx in 0..2 {
            store
                .insert_ws_message(NewWsMessage {
                    connection_id: cid,
                    timestamp_ms: 1_700_000_000_100 + idx * 50,
                    direction: WsDirection::ServerToClient,
                    opcode: WsOpcode::Text,
                    payload: format!(r#"{{"seq":{idx}}}"#).into_bytes(),
                    edited: false,
                    dropped: false,
                    truncated: false,
                    note: String::new(),
                })
                .unwrap();
        }
    }

    let mut h = new_harness(ws_dir.path().to_path_buf());
    // Without ever switching to WS History, `refresh_history_count()` on open_workspace
    // must populate `ws_total_count == 2` so the `WebSocket (2)` badge is immediately accurate.
    pump_until(&mut h, Duration::from_secs(3), |app| {
        app.history.ws_total_count == 2
    });
    assert_eq!(h.app.history.ws_total_count, 2);

    // Switch to WS History and click "清空 WS" -> must open confirmation dialog, NOT clear immediately.
    h.app.open_history_tab();
    h.app.history.mode = HistoryMode::WebSocket;
    h.app.refresh_ws_history();
    pump_until(&mut h, Duration::from_secs(3), |app| {
        app.history.ws_rows.len() == 2
    });

    h.click(Role::Button, "清空 WS");
    h.frame();
    assert_eq!(
        h.app.history.ws_rows.len(),
        2,
        "clicking 清空 WS must require confirmation before deleting"
    );
    assert!(
        h.find(Role::Button, "确认清空").is_some(),
        "clear_ws_history alert dialog must show 确认清空 button"
    );

    h.click(Role::Button, "确认清空");
    pump_until(&mut h, Duration::from_secs(3), |app| {
        app.history.ws_rows.is_empty() && app.history.ws_total_count == 0
    });
    assert!(h.app.history.ws_rows.is_empty());
    assert_eq!(h.app.history.ws_total_count, 0);
}

#[test]
fn ws_repeater_syncs_tab_dirty_supports_mod_enter_send_and_cancels_hanging_handshake() {
    let ws_dir = tempfile::tempdir().expect("temp ws");

    // Server 1: echo server for Mod+Enter (`send_active_repeater`) test
    let echo_listener = TcpListener::bind("127.0.0.1:0").expect("bind echo ws");
    let echo_port = echo_listener.local_addr().unwrap().port();
    let echo_server = thread::spawn(move || {
        let (mut sock, _) = echo_listener.accept().expect("accept echo");
        let mut req_buf = [0u8; 2048];
        let n = sock.read(&mut req_buf).unwrap();
        let head = String::from_utf8_lossy(&req_buf[..n]);
        let key = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_owned())
            })
            .expect("ws key");
        let accept = compute_ws_accept_key(&key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).unwrap();
        sock.flush().unwrap();

        let mut hdr = [0u8; 2];
        sock.read_exact(&mut hdr).unwrap();
        let len = (hdr[1] & 0x7F) as usize;
        let mut mask = [0u8; 4];
        sock.read_exact(&mut mask).unwrap();
        let mut payload = vec![0u8; len];
        sock.read_exact(&mut payload).unwrap();
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        assert_eq!(payload, b"via-mod-enter");
        let reply = encode_ws_frame(WsOpcode::Text, b"echo-mod-enter", false, true, false);
        sock.write_all(&reply).unwrap();
        sock.flush().unwrap();
        let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
        let mut drain = [0u8; 32];
        let _ = sock.read(&mut drain);
    });

    // Server 2: blackhole listener that accepts TCP but never replies to HTTP 101
    let hang_listener = TcpListener::bind("127.0.0.1:0").expect("bind hang ws");
    let hang_port = hang_listener.local_addr().unwrap().port();
    let (stop_hang_tx, stop_hang_rx) = mpsc::channel::<()>();
    let hang_server = thread::spawn(move || {
        let (_sock, _) = hang_listener.accept().expect("accept hang");
        let _ = stop_hang_rx.recv_timeout(Duration::from_secs(5));
    });

    let mut h = new_harness(ws_dir.path().to_path_buf());
    h.app.new_ws_repeater_tab();
    let ws_id = match h
        .app
        .active_tab_id
        .and_then(|aid| h.app.tabs.iter().find(|t| t.id == aid))
        .map(|t| t.kind)
    {
        Some(TabKind::WsRepeater(id)) => id,
        other => panic!("expected WsRepeater, got {other:?}"),
    };
    {
        let ws = h.app.ws_repeaters.get_mut(&ws_id).unwrap();
        ws.scheme = "ws".to_owned();
        ws.host = "127.0.0.1".to_owned();
        ws.port = echo_port.to_string();
        ws.head_text = format!(
            "GET /echo HTTP/1.1\nHost: 127.0.0.1:{echo_port}\nUpgrade: websocket\nConnection: Upgrade\nSec-WebSocket-Version: 13"
        );
        ws.composer_kind = WsComposerKind::Text;
        ws.composer_text = "via-mod-enter".to_owned();
    }
    h.frame();

    // Save preset via UI -> must sync `TabEntry::dirty == true`, then Save -> `dirty == false`.
    h.click(Role::Button, "存为预设");
    h.frame();
    assert!(
        h.app.tabs.iter().find(|t| t.id == ws_id).unwrap().dirty,
        "mutating .ws presets must sync TabEntry::dirty = true"
    );
    h.click(Role::Button, "保存");
    h.frame();
    assert!(
        !h.app.tabs.iter().find(|t| t.id == ws_id).unwrap().dirty,
        "saving .ws tab must sync TabEntry::dirty = false"
    );

    // Connect and send via `send_active_repeater()` (Mod+Enter).
    h.click(Role::Button, "连接");
    pump_until(&mut h, Duration::from_secs(4), |app| {
        app.ws_repeaters.get(&ws_id).is_some_and(|w| w.connected)
    });
    h.app.send_active_repeater();
    pump_until(&mut h, Duration::from_secs(4), |app| {
        app.ws_repeaters
            .get(&ws_id)
            .is_some_and(|w| w.frames.len() >= 2)
    });
    assert_eq!(
        h.app.ws_repeaters.get(&ws_id).unwrap().frames[1].payload,
        b"echo-mod-enter"
    );
    h.app.disconnect_ws_repeater_tab(ws_id);
    let _ = echo_server.join();

    // Hanging handshake must cancel promptly when disconnected instead of blocking for 15s.
    {
        let ws = h.app.ws_repeaters.get_mut(&ws_id).unwrap();
        ws.port = hang_port.to_string();
        ws.head_text = format!(
            "GET /hang HTTP/1.1\nHost: 127.0.0.1:{hang_port}\nUpgrade: websocket\nConnection: Upgrade\nSec-WebSocket-Version: 13"
        );
    }
    let t0 = Instant::now();
    h.app.connect_ws_repeater_tab(ws_id);
    thread::sleep(Duration::from_millis(50));
    h.app.disconnect_ws_repeater_tab(ws_id);
    pump_until(&mut h, Duration::from_secs(2), |app| {
        app.ws_repeaters
            .get(&ws_id)
            .is_some_and(|w| !w.connecting && !w.connected)
    });
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "disconnecting during WS handshake must cancel promptly"
    );
    let _ = stop_hang_tx.send(());
    let _ = hang_server.join();
}

#[test]
fn repeater_history_step_during_sse_stream_does_not_wipe_prior_response_and_forwards_copy_toast() {
    use floatsuite_app::RepeaterHistoryItem;
    use floatsuite_core::http_wire::RawHttpResponse;
    use floatsuite_core::sse::SseEvent;

    let ws_dir = tempfile::tempdir().expect("temp ws");
    let mut h = new_harness(ws_dir.path().to_path_buf());
    h.app.new_repeater_tab();
    let rep_id = match h
        .app
        .active_tab_id
        .and_then(|aid| h.app.tabs.iter().find(|t| t.id == aid))
        .map(|t| t.kind)
    {
        Some(TabKind::Repeater(id)) => id,
        other => panic!("expected Repeater, got {other:?}"),
    };

    {
        let rep = h.app.repeaters.get_mut(&rep_id).unwrap();
        // Item 0: prior completed JSON response
        rep.push_history_item(RepeaterHistoryItem {
            status_code: 200,
            duration_ms: 42,
            response_len: 48,
            raw_response: Some(RawHttpResponse {
                raw_head: b"HTTP/1.1 200 OK\r\nContent-Type: application/json".to_vec(),
                body: br#"{"prior":true}"#.to_vec(),
                status_code: 200,
                reason: "OK".to_owned(),
                content_type: Some("application/json".to_owned()),
                content_encoding: None,
                is_chunked: false,
                keep_alive: false,
                is_upgrade_101: false,
                truncated: false,
            }),
            error: None,
        });
        // Item 1: active live SSE stream
        rep.push_history_item(RepeaterHistoryItem {
            status_code: 200,
            duration_ms: 120,
            response_len: 96,
            raw_response: Some(RawHttpResponse {
                raw_head: b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream".to_vec(),
                body: b"event: token\ndata: {\"ok\":1}\n\n".to_vec(),
                status_code: 200,
                reason: "OK".to_owned(),
                content_type: Some("text/event-stream".to_owned()),
                content_encoding: None,
                is_chunked: true,
                keep_alive: false,
                is_upgrade_101: false,
                truncated: false,
            }),
            error: None,
        });
        let live_id = rep.active_history_item_id().unwrap();
        rep.sending = true;
        rep.live_stream_item_id = Some(live_id);
        rep.view_mode = PayloadViewMode::Sse;
        rep.sse_events_by_item.insert(
            live_id,
            vec![SseEvent {
                seq: 1,
                elapsed_ms: 120,
                event_type: "token".to_owned(),
                id: Some("e1".to_owned()),
                retry_ms: None,
                data: r#"{"ok":1}"#.to_owned(),
                raw_frame: "event: token\nid: e1\ndata: {\"ok\":1}\n\n".to_owned(),
            }],
        );
    }
    h.frame();

    // Clicking "复制 Data" must forward the specific SSE copy toast message.
    h.click(Role::Button, "复制 Data");
    h.frame();
    assert_eq!(
        h.app.status_message.as_deref(),
        Some("已复制 SSE 事件 #1 的 Data")
    );

    // Step back to prior non-SSE item while SSE is still streaming:
    // view_mode must exit Sse -> Pretty, and spinner must NOT overwrite the prior response!
    h.app.repeaters.get_mut(&rep_id).unwrap().step_history(-1);
    h.frame();
    let rep = h.app.repeaters.get(&rep_id).unwrap();
    assert_eq!(rep.view_mode, PayloadViewMode::Pretty);
    assert!(
        h.find(Role::Label, "正在发送请求…").is_none(),
        "stepping to prior response while SSE is streaming must not show sending spinner"
    );
}

#[test]
fn proxy_ws_action_menu_hides_http_only_actions_and_caches_binary_hex() {
    let ws_dir = tempfile::tempdir().expect("temp ws");
    let mut h = new_harness(ws_dir.path().to_path_buf());
    h.app.open_proxy_tab();

    h.app.proxy.queue.push(InterceptedRequest {
        id: 201,
        direction: InterceptDirection::WsClientToServer,
        received_at_ms: 1_700_000_000_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "ws.secure.test".to_owned(),
            port: 443,
        },
        head_text: "WS C→S Text · wss://ws.secure.test:443/chat · Conn #5".to_owned(),
        body: RequestBody::Utf8(r#"{"msg":"hello"}"#.to_owned()),
        original_wire: br#"{"msg":"hello"}"#.to_vec(),
        was_chunked: false,
        request_summary: Some("WS Text /chat".to_owned()),
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: Some(5),
        ws_opcode: Some(WsOpcode::Text),
        ws_path: Some("/chat".to_owned()),
    });
    h.app.proxy.queue.push(InterceptedRequest {
        id: 202,
        direction: InterceptDirection::WsServerToClient,
        received_at_ms: 1_700_000_000_500,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "ws.secure.test".to_owned(),
            port: 443,
        },
        head_text: "WS S→C Binary · wss://ws.secure.test:443/chat · Conn #5".to_owned(),
        body: RequestBody::RawBytes(vec![0xde, 0xad, 0xbe, 0xef]),
        original_wire: vec![0xde, 0xad, 0xbe, 0xef],
        was_chunked: false,
        request_summary: Some("WS Binary /chat".to_owned()),
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: Some(5),
        ws_opcode: Some(WsOpcode::Binary),
        ws_path: Some("/chat".to_owned()),
    });
    h.app.sync_proxy_editor();
    h.frame();

    // Open Action menu while WS frame is selected -> HTTP-only items must be hidden.
    h.click(Role::Button, "Proxy Action 菜单");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "复制载荷").is_some(),
        "WS Action menu must expose 复制载荷"
    );
    assert!(
        h.find(Role::MenuItem, "复制为 cURL").is_none(),
        "WS Action menu must hide HTTP-only 复制为 cURL"
    );
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_none(),
        "WS Action menu must hide HTTP-only 保存为 Request"
    );
    assert!(
        h.find(Role::MenuItem, "切换请求方法 (GET ↔ POST)").is_none(),
        "WS Action menu must hide HTTP-only 切换请求方法"
    );

    // Close menu and select binary WS frame -> hex dump must populate and cache in `proxy.hex_text`.
    h.app.select_intercept(202);
    assert!(h.app.proxy.hex_dirty);
    h.frame();
    assert!(
        !h.app.proxy.hex_dirty,
        "binary WS frame hex dump must be cached in proxy.hex_text"
    );
    assert!(h.app.proxy.hex_text.contains("de ad be ef"));
}

