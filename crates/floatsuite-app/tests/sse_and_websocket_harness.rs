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
