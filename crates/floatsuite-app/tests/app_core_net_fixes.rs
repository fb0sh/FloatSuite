//! Regression tests and performance microbenchmarks for core-app & network-view fixes.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cpui_test::{Harness, Role, Setup};
use floatsuite_app::actions::Cmd;
use floatsuite_app::ai_tools::{AiWorkspaceContext, execute_tool};
use floatsuite_app::state::{
    AiChatMessage, AiImageAttachment, AiRole, AiToolCallStep, FileTabState, FloatSuiteApp,
    PayloadViewMode, ProxyRequestViewMode, RepeaterHistoryItem, RepeaterTabState, TabKind,
};
use floatsuite_core::http_file::HttpFileDoc;
use floatsuite_core::http_wire::{
    MAX_INLINE_EDIT_BYTES, RawHttpResponse, RequestBody, TargetEndpoint,
};
use floatsuite_core::storage::{HistoryDetail, HistorySummary};
use floatsuite_plugin::{ActionEffects, OpenHistorySpec, RepeaterMutation};
use floatsuite_proxy::{InterceptDirection, InterceptedRequest};

/// Encodes `data` into a valid RFC 1952 gzip stream using an uncompressed RFC 1951 deflate block.
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    assert!(data.len() <= u16::MAX as usize);
    let mut crc: u32 = 0xffff_ffff;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc = !crc;
    let len = data.len() as u16;
    let nlen = !len;
    let mut out = Vec::with_capacity(10 + 5 + data.len() + 8);
    // GZIP header (ID1, ID2, CM=deflate, FLG=0, MTIME=0, XFL=0, OS=255)
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);
    // Deflate final stored block (BFINAL=1, BTYPE=00)
    out.push(0x01);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&nlen.to_le_bytes());
    out.extend_from_slice(data);
    // GZIP trailer (CRC32 + ISIZE)
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

fn sample_intercepted_request(
    id: u64,
    direction: InterceptDirection,
    head_text: &str,
    body: RequestBody,
    original_wire: Vec<u8>,
) -> InterceptedRequest {
    InterceptedRequest {
        id,
        direction,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
        },
        head_text: head_text.to_owned(),
        body,
        original_wire,
        was_chunked: false,
        received_at_ms: 1_700_000_000_000 + id as i64 * 1000,
        status_code: (direction == InterceptDirection::Response).then_some(200),
        request_summary: (direction == InterceptDirection::Response)
            .then(|| "GET /api/items HTTP/1.1".to_owned()),
        associated_request: (direction == InterceptDirection::Response)
            .then(|| "POST /api/items HTTP/1.1\nHost: api.example.com\nContent-Type: application/json\n\n{\"a\":1,\"b\":2}".to_owned()),
        body_decompressed: false,
    }
}

#[cfg(unix)]
#[test]
fn ai_tools_blocks_dangling_and_internal_symlink_escapes() {
    use std::os::unix::fs::symlink;

    let ws_dir = tempfile::tempdir().expect("ws tempdir");
    let outside_dir = tempfile::tempdir().expect("outside tempdir");
    fs::create_dir_all(ws_dir.path().join(".floatsuite")).expect("mkdir .floatsuite");
    fs::write(ws_dir.path().join(".floatsuite/data.db"), "PROTECTED_DB").expect("write data.db");
    fs::write(
        ws_dir.path().join(".floatsuite/history.flow"),
        "PROTECTED_HIST",
    )
    .expect("write history.flow");
    fs::write(ws_dir.path().join("legit.txt"), "hello").expect("write legit");

    let outside_target = outside_dir.path().join("escaped-file.txt");
    let dangling_file = ws_dir.path().join("dangling.txt");
    symlink(&outside_target, &dangling_file).expect("symlink dangling file");

    let outside_missing_dir = outside_dir.path().join("escaped-subdir");
    let dangling_dir = ws_dir.path().join("dangling-dir");
    symlink(&outside_missing_dir, &dangling_dir).expect("symlink dangling dir");

    let internal_db_link = ws_dir.path().join("alias-db.txt");
    symlink(ws_dir.path().join(".floatsuite/data.db"), &internal_db_link)
        .expect("symlink internal data.db");

    let internal_hist_link = ws_dir.path().join("alias-hist.txt");
    symlink(
        ws_dir.path().join(".floatsuite/history.flow"),
        &internal_hist_link,
    )
    .expect("symlink internal history.flow");

    let ctx = AiWorkspaceContext {
        workspace_root: ws_dir.path().to_path_buf(),
        global_root: None,
        active_tab_summary: String::new(),
        plugin_manager: None,
        plugin_render_errors: HashMap::new(),
        global_write_approver: None,
    };

    // 1) Dangling file symlink outside workspace must be blocked for write/edit/read.
    let w1 = execute_tool(
        &ctx,
        "write_file",
        r#"{"path": "dangling.txt", "content": "pwned"}"#,
    );
    assert!(!w1.ok, "dangling symlink write must fail: {}", w1.tool_result);
    assert!(
        !outside_target.exists(),
        "outside target must never be created through dangling symlink"
    );

    let r1 = execute_tool(&ctx, "read_file", r#"{"path": "dangling.txt"}"#);
    assert!(!r1.ok, "dangling symlink read must fail");

    // 2) Dangling directory symlink outside workspace must be blocked.
    let w2 = execute_tool(
        &ctx,
        "write_file",
        r#"{"path": "dangling-dir/sub.txt", "content": "pwned"}"#,
    );
    assert!(
        !w2.ok,
        "dangling dir symlink write must fail: {}",
        w2.tool_result
    );
    assert!(!outside_missing_dir.exists());

    // 3) Internal symlinks aliasing `.floatsuite/data.db` or `history.flow` must be blocked on write/edit.
    let w3 = execute_tool(
        &ctx,
        "write_file",
        r#"{"path": "alias-db.txt", "content": "corrupted"}"#,
    );
    assert!(!w3.ok, "internal symlink to data.db must fail write");
    assert_eq!(
        fs::read_to_string(ws_dir.path().join(".floatsuite/data.db")).unwrap(),
        "PROTECTED_DB"
    );

    let e3 = execute_tool(
        &ctx,
        "edit_file",
        r#"{"path": "alias-hist.txt", "target": "PROTECTED_HIST", "replacement": "CORRUPTED"}"#,
    );
    assert!(!e3.ok, "internal symlink to history.flow must fail edit");
    assert_eq!(
        fs::read_to_string(ws_dir.path().join(".floatsuite/history.flow")).unwrap(),
        "PROTECTED_HIST"
    );

    // 4) Normal file inside workspace still works.
    let r_ok = execute_tool(&ctx, "read_file", r#"{"path": "legit.txt"}"#);
    assert!(r_ok.ok);
    assert!(r_ok.tool_result.contains("hello"));
}

#[test]
fn proxy_pretty_decompresses_gzip_guards_large_and_binary_and_caches_live_hex() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));

    // 1) Gzipped JSON response: verify `(content_type, content_encoding)` arg order is fixed.
    let gz_body = gzip_stored(br#"{"status":"ok","items":[1,2]}"#);
    let resp_head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip";
    let mut wire = format!("{resp_head}\r\n\r\n").into_bytes();
    wire.extend_from_slice(&gz_body);

    let item = sample_intercepted_request(
        10,
        InterceptDirection::Response,
        resp_head,
        RequestBody::RawBytes(gz_body),
        wire,
    );
    app.proxy.queue.push(item);
    app.select_intercept(10);
    app.proxy.sync_pretty_preview();
    assert!(
        app.proxy.pretty_text.contains("\"status\": \"ok\""),
        "gzip JSON should decompress and pretty-print, got:\n{}",
        app.proxy.pretty_text
    );
    assert!(app.proxy.pretty_notice.is_none());

    // Assoc request Pretty mode also formats JSON cleanly (swapped args fixed).
    app.proxy.assoc_req_view = PayloadViewMode::Pretty;
    app.proxy.sync_assoc_req_display();
    assert!(
        app.proxy.assoc_req_display.contains("\"a\": 1"),
        "assoc_req_display should pretty-print JSON, got:\n{}",
        app.proxy.assoc_req_display
    );

    // 2) >512 KiB body in Pretty view triggers truncation guard + notice instead of formatting MBs.
    let big_body = "x".repeat(MAX_INLINE_EDIT_BYTES + 4096);
    let big_head = "POST /upload HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: text/plain";
    let big_item = sample_intercepted_request(
        11,
        InterceptDirection::Request,
        big_head,
        RequestBody::Utf8(big_body),
        format!("{big_head}\r\n\r\n...").into_bytes(),
    );
    app.proxy.queue.push(big_item);
    app.select_intercept(11);
    app.proxy.sync_pretty_preview();
    assert!(
        app.proxy.pretty_notice.is_some(),
        "oversized >512 KiB body must set pretty_notice"
    );
    assert!(
        app.proxy.pretty_text.len() < 128 * 1024,
        "oversized pretty preview must be capped"
    );

    // 3) Binary body in Pretty view triggers hex preview + notice.
    let bin_item = sample_intercepted_request(
        12,
        InterceptDirection::Request,
        "POST /bin HTTP/1.1\r\nHost: api.example.com",
        RequestBody::RawBytes(vec![0x00, 0xde, 0xad, 0xbe, 0xef]),
        b"POST /bin HTTP/1.1\r\nHost: api.example.com\r\n\r\n\x00\xde\xad\xbe\xef".to_vec(),
    );
    app.proxy.queue.push(bin_item);
    app.select_intercept(12);
    app.proxy.sync_pretty_preview();
    assert!(app.proxy.pretty_notice.is_some());
    assert!(app.proxy.pretty_text.contains("de ad be ef"));

    // 4) Live Hex view caches and reflects live edits.
    let small_req = sample_intercepted_request(
        13,
        InterceptDirection::Request,
        "GET /orig HTTP/1.1\r\nHost: api.example.com",
        RequestBody::Utf8(String::new()),
        b"GET /orig HTTP/1.1\r\nHost: api.example.com\r\n\r\n".to_vec(),
    );
    app.proxy.queue.push(small_req);
    app.select_intercept(13);
    app.proxy.sync_hex_preview();
    assert!(app.proxy.hex_text.contains("|GET /orig HTTP/1|"));
    assert!(!app.proxy.hex_dirty);

    // Mutate live editor and verify hex updates once `hex_dirty` is set.
    app.proxy.editor_unified = "GET /live HTTP/1.1\nHost: api.example.com".to_owned();
    app.proxy.editor_dirty = true;
    app.proxy.hex_dirty = true;
    app.proxy.sync_hex_preview();
    assert!(
        app.proxy.hex_text.contains("|GET /live HTTP/1|"),
        "hex dump must reflect live edits, got:\n{}",
        app.proxy.hex_text
    );

    // 5) `replace_proxy` plugin effect marks pretty_dirty / hex_dirty / resp_rendered_dirty.
    app.proxy.pretty_dirty = false;
    app.proxy.hex_dirty = false;
    app.proxy.resp_rendered_dirty = false;
    app.apply_plugin_action_effects(
        "test-plugin",
        "Mutate",
        None,
        Some(13),
        ActionEffects {
            replace_proxy: Some(RepeaterMutation {
                scheme: None,
                host: None,
                port: None,
                method: Some("POST".to_owned()),
                path: Some("/mutated".to_owned()),
                query: None,
                headers: None,
                body: Some(b"{\"k\":1}".to_vec()),
                auto_content_length: Some(true),
            }),
            ..Default::default()
        },
    );
    assert!(app.proxy.pretty_dirty);
    assert!(app.proxy.hex_dirty);
    assert!(app.proxy.resp_rendered_dirty);
}

#[test]
fn proxy_toggle_method_protects_binary_and_oversized_bodies() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));

    let raw_bytes = vec![0x89, 0x50, 0x4e, 0x47, 0x00, 0x01, 0x02];
    let bin_req = sample_intercepted_request(
        20,
        InterceptDirection::Request,
        "POST /upload HTTP/1.1\r\nHost: api.example.com",
        RequestBody::RawBytes(raw_bytes.clone()),
        b"POST /upload HTTP/1.1\r\nHost: api.example.com\r\n\r\n\x89PNG\x00\x01\x02".to_vec(),
    );
    app.proxy.queue.push(bin_req);
    app.toggle_intercept_request_method(20);
    assert_eq!(app.proxy.editor_body, RequestBody::RawBytes(raw_bytes));
    assert!(
        app.status_message
            .as_deref()
            .is_some_and(|s| s.contains("不支持")),
        "binary toggle must report rejection notice"
    );

    let big_str = "a=1&b=".to_owned() + &"z".repeat(MAX_INLINE_EDIT_BYTES + 128);
    let big_req = sample_intercepted_request(
        21,
        InterceptDirection::Request,
        "POST /huge HTTP/1.1\r\nHost: api.example.com",
        RequestBody::Utf8(big_str.clone()),
        b"POST /huge HTTP/1.1\r\nHost: api.example.com\r\n\r\n...".to_vec(),
    );
    app.proxy.queue.push(big_req);
    app.toggle_intercept_request_method(21);
    assert_eq!(app.proxy.editor_body, RequestBody::Utf8(big_str));
    assert!(app.proxy.editor_head.starts_with("POST /huge"));

    // Small UTF-8 POST still toggles cleanly to GET and normalizes `\r\n` to `\n`.
    let small_req = sample_intercepted_request(
        22,
        InterceptDirection::Request,
        "POST /form HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: application/x-www-form-urlencoded",
        RequestBody::Utf8("foo=bar".to_owned()),
        b"POST /form HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\nfoo=bar".to_vec(),
    );
    app.proxy.queue.push(small_req);
    app.toggle_intercept_request_method(22);
    assert!(app.proxy.editor_head.starts_with("GET /form?foo=bar"));
    assert!(
        !app.proxy.editor_unified.contains('\r'),
        "editor_unified must normalize CRLF to LF"
    );
}

#[test]
fn ai_workspace_switch_monotonic_ids_and_tool_call_finalization() {
    let ws1 = tempfile::tempdir().expect("ws1");
    let ws2 = tempfile::tempdir().expect("ws2");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws1.path().to_path_buf()));

    let req_id_1 = app.ai.request_id;
    let sess_gen_1 = app.ai.session_gen;

    // Simulate an in-flight assistant turn with an incomplete tool call (`done: false`).
    app.ai.sending = true;
    app.ai.messages.push(AiChatMessage {
        id: 1,
        role: AiRole::User,
        content: "check plugin".to_owned(),
        reasoning: String::new(),
        thinking_secs: None,
        reasoning_expanded: false,
        context_label: None,
        wire_content: "check plugin".to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        interrupted: false,
    });
    app.ai.messages.push(AiChatMessage {
        id: 2,
        role: AiRole::Assistant,
        content: "running tool...".to_owned(),
        reasoning: String::new(),
        thinking_secs: None,
        reasoning_expanded: false,
        context_label: None,
        wire_content: String::new(),
        images: Vec::new(),
        tool_calls: vec![AiToolCallStep {
            id: "tc_1".to_owned(),
            name: "check_plugin".to_owned(),
            summary: "校验插件".to_owned(),
            output_preview: String::new(),
            ok: true,
            done: false,
        }],
        interrupted: false,
    });

    app.stop_ai_chat();
    let tc = &app.ai.messages[1].tool_calls[0];
    assert!(tc.done, "stop_ai_chat must finalize incomplete tool calls");
    assert!(!tc.ok, "interrupted tool call must have ok=false");
    assert!(!tc.output_preview.is_empty());

    // Wait for async session save to complete and ensure only 1 session row is created.
    let deadline = Instant::now() + Duration::from_secs(2);
    while app.ai.save_in_flight && Instant::now() < deadline {
        app.poll_backend();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.ai.save_in_flight);
    let req_id_after_stop = app.ai.request_id;
    assert!(req_id_after_stop > req_id_1);

    // Switch to ws2: request_id & session_gen MUST remain strictly monotonic (never reset to 0).
    app.open_workspace(ws2.path().to_path_buf())
        .expect("open ws2");
    assert!(
        app.ai.request_id > req_id_after_stop,
        "ai.request_id must stay monotonic across workspace switch ({} <= {})",
        app.ai.request_id,
        req_id_after_stop
    );
    assert!(
        app.ai.session_gen > sess_gen_1,
        "ai.session_gen must bump across workspace switch"
    );
}

#[test]
fn history_render_copy_fallback_and_open_history_filter_sync() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    let detail = HistoryDetail {
        summary: HistorySummary {
            id: 42,
            timestamp_ms: 1_700_000_000_000,
            scheme: "https".to_owned(),
            host: "example.com".to_owned(),
            port: 443,
            method: "GET".to_owned(),
            path: "/page".to_owned(),
            query: String::new(),
            status_code: 200,
            response_len: 32,
            mime_type: "text/html".to_owned(),
            duration_ms: 12,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
        },
        request_raw: b"GET /page HTTP/1.1\r\nHost: example.com\r\n\r\n".to_vec(),
        response_raw: b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<h1>Hello</h1>".to_vec(),
        response_content_encoding: None,
    };

    // Select row directly in Render mode (where `resp_inspector_text` is empty).
    h.app.history.resp_view = PayloadViewMode::Render;
    h.app.history.rows = vec![detail.summary.clone()];
    h.app.history.total_count = 1;
    h.app.history.selected_id = Some(42);
    h.app.history.selected_detail = Some(detail);
    h.app.history.resp_inspector_text.clear();
    h.app.sync_history_inspector();
    assert!(h.app.history.resp_inspector_text.is_empty());

    let fallback = h.app.history_response_copy_text();
    assert!(
        fallback.contains("<h1>Hello</h1>"),
        "Render mode copy fallback must format response_raw, got: {fallback}"
    );

    h.frame();
    let out = h.click(Role::Button, "复制 Response");
    assert!(
        out.clipboard
            .as_deref()
            .is_some_and(|c| c.contains("<h1>Hello</h1>")),
        "clicking Copy Response in Render mode must write formatted response to clipboard, got {:?}",
        out.clipboard
    );

    // Plugin `open_history` effect syncs method_filter & status_filter dropdowns.
    h.app.apply_plugin_action_effects(
        "p",
        "filter",
        None,
        None,
        ActionEffects {
            open_history: Some(OpenHistorySpec {
                search: Some("api".to_owned()),
                method: Some("post".to_owned()),
                status_class: Some("4xx".to_owned()),
            }),
            ..Default::default()
        },
    );
    assert_eq!(h.app.history.method_filter, "POST");
    assert_eq!(h.app.history.status_filter, "4xx");
    assert_eq!(h.app.history.filter.method.as_deref(), Some("POST"));
    assert_eq!(h.app.history.filter.status_class, Some(4));
}

#[test]
fn repeater_parse_failed_readonly_cancel_keeps_prior_response_and_ai_context_uses_live_buffer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bad_http = dir.path().join(".floatsuite/repeater/broken.http");
    fs::create_dir_all(bad_http.parent().unwrap()).expect("mkdir repeater");
    fs::write(&bad_http, "NOT A VALID HTTP FILE").expect("write broken.http");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_repeater_file(bad_http.clone());
    h.frame();

    // `parse_failed` shows "以源码打开" escape hatch and clicking it opens a File tab.
    assert!(h.find(Role::Button, "以源码打开损坏的 .http 文件").is_some());
    h.click(Role::Button, "以源码打开损坏的 .http 文件");
    h.frame();
    assert!(
        h.app.files.values().any(|f| f.path == bad_http),
        "clicking open-as-source must open the .http file in the plain text editor"
    );

    // Test Repeater cancel preserving prior response + sending guard + AI context buffer pick.
    let doc = HttpFileDoc {
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "target.example".to_owned(),
            port: 443,
        },
        auto_content_length: true,
        head_text: "POST /v1 HTTP/1.1\nHost: target.example".to_owned(),
        body: RequestBody::RawBytes(vec![0, 1, 2, 3]),
    };
    let mut rep = RepeaterTabState::from_doc(None, doc);
    rep.head_text = "POST /v2-live-head HTTP/1.1\nHost: target.example".to_owned();
    rep.raw_editor = "STALE_RAW_EDITOR".to_owned();
    rep.history.push(RepeaterHistoryItem {
        status_code: 200,
        duration_ms: 15,
        response_len: 12,
        raw_response: Some(RawHttpResponse {
            status_code: 200,
            reason: "OK".to_owned(),
            raw_head: b"HTTP/1.1 200 OK".to_vec(),
            body: b"prior-result".to_vec(),
            content_type: Some("text/plain".to_owned()),
            content_encoding: None,
            is_chunked: false,
            keep_alive: false,
            is_upgrade_101: false,
            truncated: false,
        }),
        error: None,
    });
    rep.history_index = Some(0);
    rep.sync_response_view();

    let tab_id = 9999;
    h.app.repeaters.insert(tab_id, rep);
    h.app.tabs.push(floatsuite_app::state::TabEntry {
        id: tab_id,
        kind: TabKind::Repeater(tab_id),
        title: "bin.http".to_owned(),
        dirty: false,
        pinned: false,
        custom_title: false,
    });
    h.app.active_tab_id = Some(tab_id);

    // `capture_active_ai_context` must use `head_text` (not stale `raw_editor`) for binary body!
    let ctx = h
        .app
        .capture_active_ai_context()
        .expect("active repeater context");
    assert!(
        ctx.payload.contains("POST /v2-live-head HTTP/1.1"),
        "binary Repeater AI context must use live head_text, got:\n{}",
        ctx.payload
    );
    assert!(!ctx.payload.contains("STALE_RAW_EDITOR"));

    // Cancelling while a prior response exists keeps `error_is_send == false` so prior response remains visible.
    h.app.repeaters.get_mut(&tab_id).unwrap().sending = true;
    h.app.repeaters.get_mut(&tab_id).unwrap().active_send_id = 77;
    // Guard: calling `send_repeater_tab` while `sending == true` must not replace `active_send_id`.
    h.app.send_repeater_tab(tab_id);
    assert_eq!(h.app.repeaters[&tab_id].active_send_id, 77);

    h.app.cancel_repeater_tab(tab_id);
    assert!(!h.app.repeaters[&tab_id].sending);
    assert!(
        !h.app.repeaters[&tab_id].error_is_send,
        "cancelling re-send with prior response must keep prior response visible"
    );
}

#[test]
fn state_misc_fixes_markdown_save_plugin_clear_actions_and_cached_cursor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let md_path = dir.path().join("doc.md");
    fs::write(&md_path, "# Title\n\nOld paragraph\n").expect("write md");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.open_file_tab(md_path.clone());
    let fid = match app.tabs.last().unwrap().kind {
        TabKind::File(id) => id,
        _ => panic!("expected file tab"),
    };
    {
        let file = app.files.get_mut(&fid).unwrap();
        file.md_editing_block = Some((3, 3));
        file.md_editing_draft = "Committed inline edit".to_owned();
    }
    app.save_active_tab();
    let on_disk = fs::read_to_string(&md_path).expect("read saved md");
    assert!(
        on_disk.contains("Committed inline edit"),
        "save_active_tab must commit pending md_editing_block, got:\n{on_disk}"
    );
    assert!(app.files[&fid].md_editing_block.is_none());

    // `clear_plugin_page_state` clears local values, selections, and collapse state.
    {
        let entry = app.plugin_pages.entry("demo".to_owned()).or_default();
        entry
            .values
            .insert("filter".to_owned(), serde_json::json!("abc"));
        entry
            .selected_rows
            .insert("tbl".to_owned(), "row-1".to_owned());
        entry.collapse_open.insert("sec".to_owned(), true);
    }
    app.clear_plugin_page_state("demo");
    let cleared = &app.plugin_pages["demo"];
    assert!(cleared.values.is_empty());
    assert!(cleared.selected_rows.is_empty());
    assert!(cleared.collapse_open.is_empty());

    // Narrowed `Cmd::active_in_terminal()` prevents shell shortcut collisions.
    assert!(!Cmd::NextTab.active_in_terminal());
    assert!(!Cmd::PrevTab.active_in_terminal());
    assert!(!Cmd::FocusTab1.active_in_terminal());
    assert!(!Cmd::FocusTab9.active_in_terminal());
    assert!(!Cmd::NewTerminal.active_in_terminal());
    assert!(Cmd::ToggleSidebar.active_in_terminal());
    assert!(Cmd::ToggleBottomTerminal.active_in_terminal());
    assert!(Cmd::OpenSettings.active_in_terminal());
    assert!(Cmd::ToggleIntercept.active_in_terminal());

    // Cached `FileTabState::cursor_line_col` & `line_ending_label` correctness on LF and CRLF.
    let mut big = String::with_capacity(1_100_000);
    for i in 0..20_000 {
        big.push_str(&format!("line {i:05}: 0123456789abcdef0123456789abcdef\n"));
    }
    let mut f = FileTabState::new(PathBuf::from("big.txt"), big, None, false);
    assert_eq!(f.line_ending_label(), "LF");
    f.cursor = f.content.len() - 5;
    let (line_a, col_a) = f.cursor_line_col();
    assert_eq!(line_a, 20_000);
    assert!(col_a > 1);
    let t0 = Instant::now();
    for _ in 0..10_000 {
        assert_eq!(f.cursor_line_col(), (line_a, col_a));
        assert_eq!(f.line_ending_label(), "LF");
    }
    let elapsed = t0.elapsed();
    eprintln!(
        "[bench] FileTabState 1MiB 10,000x cursor_line_col+line_ending_label: {:.2}ms",
        elapsed.as_secs_f64() * 1000.0
    );
    assert!(
        elapsed < Duration::from_millis(200),
        "cached FileTabState metadata should be O(1), took {elapsed:?}"
    );
    f.content = "a\r\nb\r\n".to_owned();
    f.cursor = 4;
    assert_eq!(f.line_ending_label(), "CRLF");
    assert_eq!(f.cursor_line_col(), (2, 2));
}

#[test]
fn bench_proxy_10mb_and_ai_sidebar_50_msgs() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1) Proxy view with a 10 MiB selected InterceptedRequest + 200 queued rows (virtualized list).
    let mut h_proxy = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h_proxy.app.open_proxy_tab();
    let ten_mb_body = vec![0x41u8; 10 * 1024 * 1024];
    let head = "POST /big-upload HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: application/octet-stream";
    let mut big_wire = format!("{head}\r\n\r\n").into_bytes();
    big_wire.extend_from_slice(&ten_mb_body);
    h_proxy.app.proxy.queue.push(sample_intercepted_request(
        1,
        InterceptDirection::Request,
        head,
        RequestBody::RawBytes(ten_mb_body),
        big_wire,
    ));
    for id in 2..=200u64 {
        let h_str = format!("GET /item/{id} HTTP/1.1\r\nHost: api.example.com");
        let wire = format!("{h_str}\r\n\r\n").into_bytes();
        h_proxy.app.proxy.queue.push(sample_intercepted_request(
            id,
            InterceptDirection::Request,
            &h_str,
            RequestBody::Utf8(String::new()),
            wire,
        ));
    }
    h_proxy.app.select_intercept(1);
    h_proxy.app.proxy.request_view = ProxyRequestViewMode::Hex;
    h_proxy.frame(); // warm up

    let proxy_frames = 50u32;
    let t_proxy = Instant::now();
    for _ in 0..proxy_frames {
        h_proxy.frame();
    }
    let proxy_elapsed = t_proxy.elapsed();
    let proxy_ms_per_frame = proxy_elapsed.as_secs_f64() * 1000.0 / proxy_frames as f64;
    eprintln!(
        "[bench] Proxy 10MiB selected + 200 queued rows ({proxy_frames} frames): total={:.2}ms, {:.3}ms/frame",
        proxy_elapsed.as_secs_f64() * 1000.0,
        proxy_ms_per_frame
    );

    // 2) AI sidebar with 50 messages + base64 image attachments + 5 MiB selected History detail.
    let mut h_ai = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h_ai.app.ai_panel_visible = true;
    h_ai.app.history.selected_detail = Some(HistoryDetail {
        summary: HistorySummary {
            id: 1,
            timestamp_ms: 1_700_000_000_000,
            scheme: "https".to_owned(),
            host: "large.example.com".to_owned(),
            port: 443,
            method: "POST".to_owned(),
            path: "/5mb".to_owned(),
            query: String::new(),
            status_code: 200,
            response_len: 5 * 1024 * 1024,
            mime_type: "application/json".to_owned(),
            duration_ms: 42,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
        },
        request_raw: vec![b'A'; 1024 * 1024],
        response_raw: vec![b'B'; 4 * 1024 * 1024],
        response_content_encoding: None,
    });
    let big_data_url = format!("data:image/png;base64,{}", "A".repeat(256 * 1024));
    for i in 0..50u64 {
        let is_user = i % 2 == 0;
        h_ai.app.ai.messages.push(AiChatMessage {
            id: i + 1,
            role: if is_user {
                AiRole::User
            } else {
                AiRole::Assistant
            },
            content: if is_user {
                format!("第 {i} 条问题：请帮我分析这条请求的鉴权头与参数签名。")
            } else {
                format!("第 {i} 条回复：请求使用了 Bearer Token，建议检查 `Authorization` 头与时间戳防重放。")
            },
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: format!("wire-{i}"),
            images: if is_user && i < 6 {
                vec![AiImageAttachment {
                    id: i + 100,
                    label: "shot.png".to_owned(),
                    mime: "image/png".to_owned(),
                    width: 640,
                    height: 360,
                    size_bytes: 192 * 1024,
                    data_url: big_data_url.clone(),
                    bitmap: None,
                }]
            } else {
                Vec::new()
            },
            tool_calls: Vec::new(),
            interrupted: false,
        });
    }
    h_ai.frame(); // warm up

    let ai_frames = 50u32;
    let t_ai = Instant::now();
    for _ in 0..ai_frames {
        h_ai.frame();
    }
    let ai_elapsed = t_ai.elapsed();
    let ai_ms_per_frame = ai_elapsed.as_secs_f64() * 1000.0 / ai_frames as f64;
    eprintln!(
        "[bench] AI Sidebar 50 msgs + 5MiB selected History ({ai_frames} frames): total={:.2}ms, {:.3}ms/frame",
        ai_elapsed.as_secs_f64() * 1000.0,
        ai_ms_per_frame
    );
}
