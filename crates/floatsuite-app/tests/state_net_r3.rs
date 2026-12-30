//! Focused regression tests for Round 3 state, network, performance & layout fixes.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::backend::{
    BackendEvent, BrowserConsoleEntry, BrowserConsoleSource, build_cdp_fetch_request_from_wire,
    cdp_fetch_result_to_repeater_outcome,
};
use floatsuite_app::state::{
    FloatSuiteApp, MAX_REPEATER_HISTORY_BYTES, MAX_REPEATER_HISTORY_ITEMS, PayloadViewMode,
    RepeaterHistoryItem, RepeaterTabState, TabKind,
};
use floatsuite_core::browser_cdp::{CdpHttpFetchResult, CdpHttpTransport, CdpTarget};
use floatsuite_core::http_file::HttpFileDoc;
use floatsuite_core::http_wire::{
    RawHttpResponse, RequestBody, TargetEndpoint, parse_response_head,
};
use floatsuite_core::storage::{HistoryDetail, HistorySummary};

fn sample_repeater_tab() -> RepeaterTabState {
    RepeaterTabState::from_doc(
        None,
        HttpFileDoc {
            target: TargetEndpoint {
                scheme: "https".to_owned(),
                host: "api.example.com".to_owned(),
                port: 443,
            },
            head_text: "GET /v1/ping HTTP/1.1\nHost: api.example.com".to_owned(),
            body: RequestBody::Utf8(String::new()),
            auto_content_length: true,
        },
    )
}

#[test]
fn deleting_dirty_repeater_http_file_never_resurrects_it_on_disk() {
    let ws = tempfile::tempdir().expect("ws tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws.path().to_path_buf()));

    let req_dir = ws.path().join(".floatsuite").join("requests");
    fs::create_dir_all(&req_dir).expect("mkdir requests");
    let http_path = req_dir.join("dirty_delete_test.http");
    let initial = "### target: https://example.com:443\nGET /orig HTTP/1.1\nHost: example.com\n";
    fs::write(&http_path, initial).expect("write .http");
    app.refresh_file_tree();

    app.open_path(http_path.clone());
    let rep_id = app
        .tabs
        .iter()
        .find_map(|t| match t.kind {
            TabKind::Repeater(rid) => Some(rid),
            _ => None,
        })
        .expect("repeater tab opened");

    {
        let rep = app.repeaters.get_mut(&rep_id).expect("repeater state");
        rep.raw_editor = "GET /edited HTTP/1.1\nHost: example.com".to_owned();
        rep.dirty = true;
    }

    app.sidebar_delete_many(std::slice::from_ref(&http_path))
        .expect("sidebar_delete_many");
    assert!(
        !http_path.exists(),
        "deleting a dirty .http Repeater file must NOT resurrect it on disk"
    );
    assert!(
        !app.repeaters.contains_key(&rep_id),
        "deleted .http Repeater tab must be closed"
    );
}

#[test]
fn cdp_fetch_wire_roundtrip_preserves_binary_bytes_ipv6_and_clean_raw_head() {
    let binary_req_body: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x00, 0xFF, 0xFE, 0x01];
    let mut raw_wire = b"POST /upload HTTP/1.1\r\nHost: [::1]:8080\r\nContent-Type: application/octet-stream\r\n\r\n".to_vec();
    raw_wire.extend_from_slice(binary_req_body);

    let ipv6_target = TargetEndpoint {
        scheme: "http".to_owned(),
        host: "::1".to_owned(),
        port: 8080,
    };
    let spec = build_cdp_fetch_request_from_wire(&ipv6_target, &raw_wire)
        .expect("build_cdp_fetch_request_from_wire");
    assert_eq!(spec.url, "http://[::1]:8080/upload");
    assert_eq!(spec.method, "POST");
    assert!(
        spec.body.is_none(),
        "non-UTF-8 request body must use body_base64 instead of lossy UTF-8"
    );
    let req_b64 = spec.body_base64.as_deref().expect("body_base64 populated");
    let decoded_req = base64::engine::general_purpose::STANDARD
        .decode(req_b64)
        .expect("valid base64");
    assert_eq!(decoded_req.as_slice(), binary_req_body);

    // Default port IPv6 (no :80 suffix, still bracketed)
    let ipv6_default = TargetEndpoint {
        scheme: "http".to_owned(),
        host: "::1".to_owned(),
        port: 80,
    };
    let spec_default =
        build_cdp_fetch_request_from_wire(&ipv6_default, b"GET /ok HTTP/1.1\r\n\r\n")
            .expect("default port ipv6");
    assert_eq!(spec_default.url, "http://[::1]/ok");

    // Binary response round-trip + raw_head without trailing `\r\n\r\n`
    let binary_resp_body: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x00, 0xFF];
    let resp_b64 = base64::engine::general_purpose::STANDARD.encode(binary_resp_body);
    let outcome = cdp_fetch_result_to_repeater_outcome(
        CdpHttpFetchResult {
            ok: true,
            status: 200,
            status_text: "OK".to_owned(),
            url: "http://[::1]:8080/upload".to_owned(),
            headers: vec![("Content-Type".to_owned(), "image/png".to_owned())],
            body: "\u{fffd}PNG\0\u{fffd}".to_owned(),
            body_base64: Some(resp_b64),
            skipped_headers: Vec::new(),
            console_logs: Vec::new(),
            elapsed_ms: 17,
            error: None,
        },
        CdpHttpTransport::Fetch,
    );
    assert_eq!(outcome.response.body.as_slice(), binary_resp_body);
    assert!(
        !outcome.response.raw_head.ends_with(b"\r\n\r\n"),
        "RawHttpResponse.raw_head must not include trailing blank line"
    );
    let parsed_head = parse_response_head(&outcome.response.raw_head, "POST")
        .expect("raw_head must parse cleanly via parse_response_head");
    assert_eq!(parsed_head.status_code, 200);
}

#[test]
fn browser_console_stale_gen_events_never_resurrect_or_clobber_session() {
    let mut app = FloatSuiteApp::new_headless_for_test(None);

    // 1) Simulate disconnect bumping session_gen, then a stale Connect(Ok) from gen 1 arrives.
    app.browser_console.connecting = true;
    app.browser_console_disconnect();
    let gen_after_disconnect = app.browser_console.session_gen;
    assert!(gen_after_disconnect >= 1);

    app.backend
        .push_backend_event(BackendEvent::BrowserConsoleConnected {
            session_gen: gen_after_disconnect - 1,
            cdp_http_url: "http://127.0.0.1:9222".to_owned(),
            engine_label: "Moli".to_owned(),
            managed_moli: true,
            browser_product: Ok("Moli/1.0".to_owned()),
            targets: vec![CdpTarget {
                id: "t1".to_owned(),
                target_type: "page".to_owned(),
                title: "Stale".to_owned(),
                url: "https://stale.example/".to_owned(),
                ws_debugger_url: "ws://127.0.0.1:9222/devtools/page/t1".to_owned(),
            }],
        });
    app.process_backend_events();
    assert!(
        !app.browser_console.connected,
        "stale BrowserConsoleConnected(Ok) must not resurrect disconnected session"
    );
    assert!(app.browser_console.targets.is_empty());

    // 2) Connect on current gen, then stale Connect(Err) & NavFinished from older gen arrive.
    let active_gen = gen_after_disconnect;
    app.backend
        .push_backend_event(BackendEvent::BrowserConsoleConnected {
            session_gen: active_gen,
            cdp_http_url: "http://127.0.0.1:9333".to_owned(),
            engine_label: "Chrome".to_owned(),
            managed_moli: false,
            browser_product: Ok("Chrome/130".to_owned()),
            targets: vec![CdpTarget {
                id: "live-1".to_owned(),
                target_type: "page".to_owned(),
                title: "Live".to_owned(),
                url: "https://live.example/app".to_owned(),
                ws_debugger_url: "ws://127.0.0.1:9333/devtools/page/live-1".to_owned(),
            }],
        });
    app.process_backend_events();
    assert!(app.browser_console.connected);
    assert_eq!(app.browser_console.nav_url_input, "https://live.example/app");

    app.backend
        .push_backend_event(BackendEvent::BrowserConsoleConnected {
            session_gen: active_gen - 1,
            cdp_http_url: "http://127.0.0.1:9222".to_owned(),
            engine_label: "Old".to_owned(),
            managed_moli: false,
            browser_product: Err("stale timeout".to_owned()),
            targets: Vec::new(),
        });
    app.backend
        .push_backend_event(BackendEvent::BrowserConsoleNavFinished {
            session_gen: active_gen - 1,
            url: "https://stale.example/".to_owned(),
            result: Ok("https://stale.example/".to_owned()),
        });
    app.process_backend_events();

    assert!(
        app.browser_console.connected,
        "stale BrowserConsoleConnected(Err) must not clobber active connection"
    );
    assert!(app.browser_console.last_error.is_none());
    assert_eq!(
        app.browser_console.nav_url_input, "https://live.example/app",
        "stale BrowserConsoleNavFinished must not overwrite active nav_url_input"
    );
}

#[test]
fn plugin_hot_reload_during_inflight_render_triggers_fresh_render() {
    let ws = tempfile::tempdir().expect("ws tempdir");
    let plugin_dir = ws.path().join(".floatsuite").join("plugins").join("demo.plugin");
    fs::create_dir_all(&plugin_dir).expect("mkdir plugin");
    let entry_js = plugin_dir.join("index.js");
    fs::write(
        &entry_js,
        r#"
export const manifest = {
  id: "demo-hot-reload",
  name: "Demo Hot Reload",
  version: "1.0.0"
};
export function render(ctx) {
  return { title: "v1", body: [{ type: "text", text: "hello" }] };
}
"#,
    )
    .expect("write plugin");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws.path().to_path_buf()));
    app.trust_current_workspace();

    // Wait briefly for initial plugin reload to populate `app.plugins.list`.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        app.process_backend_events();
        if app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "demo-hot-reload")
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        app.plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "demo-hot-reload"),
        "demo plugin must load"
    );

    // Open the plugin bundle render tab so it becomes the active tab.
    app.open_path(plugin_dir.clone());
    app.process_backend_events();

    // Simulate render dispatched at reload_id = 10, followed by hot-reload bumping last_reload_id = 11
    // BEFORE the reload-10 render finishes.
    app.plugins.last_reload_id = 10;
    app.request_plugin_page_render("demo-hot-reload");
    let old_render_id = app.plugin_pages["demo-hot-reload"].in_flight_render_id;
    assert_eq!(app.plugin_pages["demo-hot-reload"].in_flight_reload_gen, 10);

    // Hot-reload arrives while render is still in flight.
    app.plugins.last_reload_id = 11;

    // Drain any real background render so only our controlled event is processed next.
    app.backend.drain_events();
    let ws_gen = app.backend.workspace_gen();
    app.backend
        .push_backend_event(BackendEvent::PluginPageRendered {
            workspace_gen: ws_gen,
            render_id: old_render_id,
            plugin_id: "demo-hot-reload".to_owned(),
            state_rev: 0,
            result: Ok(None),
        });
    app.process_backend_events();

    let st = &app.plugin_pages["demo-hot-reload"];
    assert_eq!(
        st.rendered_reload_gen, 10,
        "completing a reload-10 render must stamp rendered_reload_gen=10, not 11"
    );
    assert!(
        st.loading && st.in_flight_render_id > old_render_id && st.in_flight_reload_gen == 11,
        "ensure_active_plugin_page_fresh must immediately dispatch a fresh reload-11 render"
    );
}

#[test]
fn repeater_history_enforces_item_count_and_byte_caps_with_safe_preview_keys() {
    let mut rep = sample_repeater_tab();
    rep.view_mode = PayloadViewMode::Raw;

    // 1) Item count cap (MAX_REPEATER_HISTORY_ITEMS = 50)
    for i in 0..(MAX_REPEATER_HISTORY_ITEMS + 15) {
        let body = format!("payload-{i}").into_bytes();
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain".to_vec();
        let len = head.len() + body.len();
        rep.push_history_item(RepeaterHistoryItem {
            status_code: 200,
            duration_ms: 5,
            response_len: len,
            raw_response: Some(RawHttpResponse {
                raw_head: head,
                body,
                status_code: 200,
                reason: "OK".to_owned(),
                content_type: Some("text/plain".to_owned()),
                content_encoding: None,
                is_chunked: false,
                keep_alive: true,
                is_upgrade_101: false,
                truncated: false,
            }),
            error: None,
        });
        rep.sync_response_view();
    }
    assert_eq!(rep.history.len(), MAX_REPEATER_HISTORY_ITEMS);
    assert_eq!(rep.history_index, Some(MAX_REPEATER_HISTORY_ITEMS - 1));
    assert!(
        rep.resp_view_text
            .contains(&format!("payload-{}", MAX_REPEATER_HISTORY_ITEMS + 14)),
        "latest response preview must match latest item, got: {}",
        rep.resp_view_text
    );
    // Index 0 after eviction must render payload-15 (NOT stale cached payload-0!)
    rep.history_index = Some(0);
    rep.sync_response_view();
    assert!(
        rep.resp_view_text.contains("payload-15"),
        "eviction must not reuse stale preview cache for index 0; got: {}",
        rep.resp_view_text
    );

    // 2) Total body byte cap (MAX_REPEATER_HISTORY_BYTES = 64 MiB)
    let mut big_rep = sample_repeater_tab();
    let chunk = vec![b'A'; 10 * 1024 * 1024]; // 10 MiB each
    for _ in 0..10 {
        let head = b"HTTP/1.1 200 OK".to_vec();
        let len = head.len() + chunk.len();
        big_rep.push_history_item(RepeaterHistoryItem {
            status_code: 200,
            duration_ms: 10,
            response_len: len,
            raw_response: Some(RawHttpResponse {
                raw_head: head,
                body: chunk.clone(),
                status_code: 200,
                reason: "OK".to_owned(),
                content_type: Some("application/octet-stream".to_owned()),
                content_encoding: None,
                is_chunked: false,
                keep_alive: true,
                is_upgrade_101: false,
                truncated: false,
            }),
            error: None,
        });
    }
    assert!(
        big_rep.history_total_bytes() <= MAX_REPEATER_HISTORY_BYTES,
        "history_total_bytes {} exceeded cap {}",
        big_rep.history_total_bytes(),
        MAX_REPEATER_HISTORY_BYTES
    );
    assert_eq!(big_rep.history_index, Some(big_rep.history.len() - 1));
}

#[test]
fn browser_console_stream_cache_does_not_thrash_above_96_entries_and_renders_empty_string() {
    let ws = tempfile::tempdir().expect("ws tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws.path().to_path_buf()));
    app.open_browser_console_tab();

    for i in 0..150u64 {
        app.browser_console_push_entry(BrowserConsoleEntry {
            id: 0,
            timestamp_ms: 1_700_000_000_000 + i,
            source: BrowserConsoleSource::Manual,
            source_label: "手动".to_owned(),
            target_title: "Example".to_owned(),
            code_or_summary: format!("expr_{i}"),
            result_text: if i == 149 {
                String::new()
            } else {
                format!("val_{i}")
            },
            value_type: "string".to_owned(),
            console_logs: Vec::new(),
            dialogs: Vec::new(),
            ok: true,
            elapsed_ms: 1,
            detail_text: None,
            replay_js: None,
            jump_target: None,
        });
    }

    let mut h = Harness::with(Setup::new().size(1100.0, 720.0), app);
    h.advance(std::time::Duration::from_millis(16));
    let wrap_len_1 = h.app.browser_console.stream_wrap_cache.len();
    let entry_len_1 = h.app.browser_console.stream_entry_cache.len();
    assert_eq!(h.app.browser_console.cached_filtered_indices.len(), 150);
    assert!(
        wrap_len_1 > 0 && wrap_len_1 < 150,
        "virtualized stream must lazily cache only visible rows on frame 1 (got {wrap_len_1})"
    );
    assert!(
        entry_len_1 > 0 && entry_len_1 < 150,
        "stream_entry_cache must lazily cache only visible rows on frame 1 (got {entry_len_1})"
    );

    // Let auto_scroll_bottom settle at the tail of the virtualized list.
    h.advance(std::time::Duration::from_millis(16));
    h.advance(std::time::Duration::from_millis(16));

    // Empty string result on entry 149 renders muted `""` just like Chrome DevTools.
    assert!(
        h.find(Role::Label, "\"\"").is_some(),
        "empty string console output at tail must display muted \"\""
    );

    // Steady frames after settling must keep cache intact with zero thrashing.
    let settled_wrap_len = h.app.browser_console.stream_wrap_cache.len();
    let settled_entry_len = h.app.browser_console.stream_entry_cache.len();
    h.advance(std::time::Duration::from_millis(16));
    h.advance(std::time::Duration::from_millis(16));
    assert_eq!(
        h.app.browser_console.stream_wrap_cache.len(),
        settled_wrap_len,
        "steady frames must not mutate or thrash stream_wrap_cache"
    );
    assert_eq!(
        h.app.browser_console.stream_entry_cache.len(),
        settled_entry_len,
        "steady frames must not mutate or thrash stream_entry_cache"
    );

    // Populating >96 cached entries at the active wrap width must not clear at the old 96 threshold
    // when a new visible row is inserted.
    let wrap_cols = h.app.browser_console.cached_wrap_cols;
    for entry in &h.app.browser_console.entries[..120] {
        h.app
            .browser_console
            .stream_wrap_cache
            .entry((entry.id, wrap_cols))
            .or_insert_with(|| entry.result_text.clone());
        h.app
            .browser_console
            .stream_entry_cache
            .entry((entry.id, wrap_cols))
            .or_insert_with(|| floatsuite_app::state::BrowserConsoleStreamEntryCache {
                is_large: false,
                code_display: entry.code_or_summary.clone(),
                compact_preview: None,
            });
    }
    let seeded_wrap_len = h.app.browser_console.stream_wrap_cache.len();
    let seeded_entry_len = h.app.browser_console.stream_entry_cache.len();
    assert!(
        seeded_wrap_len >= 120 && seeded_entry_len >= 120,
        "precondition: >96 entries seeded"
    );
    h.app.browser_console_push_entry(BrowserConsoleEntry {
        id: 0,
        timestamp_ms: 1_700_000_000_200,
        source: BrowserConsoleSource::Manual,
        source_label: "手动".to_owned(),
        target_title: "Example".to_owned(),
        code_or_summary: "expr_150".to_owned(),
        result_text: "val_150".to_owned(),
        value_type: "string".to_owned(),
        console_logs: Vec::new(),
        dialogs: Vec::new(),
        ok: true,
        elapsed_ms: 1,
        detail_text: None,
        replay_js: None,
        jump_target: None,
    });
    h.advance(std::time::Duration::from_millis(16));
    h.advance(std::time::Duration::from_millis(16));
    assert!(
        h.app.browser_console.stream_wrap_cache.len() > seeded_wrap_len,
        "inserting above 96 entries must not clear stream_wrap_cache (before={seeded_wrap_len}, after={})",
        h.app.browser_console.stream_wrap_cache.len()
    );
    assert!(
        h.app.browser_console.stream_entry_cache.len() > seeded_entry_len,
        "inserting above 96 entries must not clear stream_entry_cache (before={seeded_entry_len}, after={})",
        h.app.browser_console.stream_entry_cache.len()
    );
}

#[test]
fn history_radio_button_order_and_site_arc_snapshot_stay_intact() {
    let ws = tempfile::tempdir().expect("ws tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws.path().to_path_buf()));
    app.open_history_tab();

    let summary = HistorySummary {
        id: 1,
        timestamp_ms: 1_700_000_000_000,
        scheme: "https".to_owned(),
        host: "example.com".to_owned(),
        port: 443,
        method: "GET".to_owned(),
        path: "/api/items".to_owned(),
        query: "a=1".to_owned(),
        status_code: 200,
        response_len: 128,
        mime_type: "application/json".to_owned(),
        duration_ms: 12,
        tls: true,
        edited: false,
        truncated: false,
        note: String::new(),
        tags: vec!["tag1".to_owned()],
    };
    app.history.rows = vec![summary.clone()];
    app.history.total_count = 1;
    app.history.selected_id = Some(1);
    app.history.selected_detail = Some(HistoryDetail {
        summary,
        request_raw: b"GET /api/items?a=1 HTTP/1.1\r\nHost: example.com\r\n\r\n".to_vec(),
        response_raw: b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}"
            .to_vec(),
        response_content_encoding: None,
    });
    app.sync_history_inspector();

    let mut h = Harness::with(Setup::new().size(1100.0, 720.0), app);
    h.advance(std::time::Duration::from_millis(16));

    let radios = h.all(Role::RadioButton);
    assert_eq!(radios.len(), 5, "History must expose 5 segmented radio buttons");
    let names: Vec<String> = radios
        .iter()
        .map(|n| n.name().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        names,
        vec!["Raw", "Pretty", "Raw", "Pretty", "Render"],
        "History RadioButton order [0..4] must strictly remain [Req Raw/Pretty, Resp Raw/Pretty/Render]"
    );

    // SiteNodeTabState.snapshot must be Arc<SiteNodeSnapshot> (O(1) clone).
    let site_dir = ws.path().join(".floatsuite").join("site");
    fs::create_dir_all(&site_dir).expect("mkdir site");
    let mut st = floatsuite_app::state::SiteNodeTabState::new(PathBuf::from(&site_dir));
    assert!(st.snapshot.is_none());
    let snap = Arc::new(floatsuite_core::site::load_site_node_snapshot(
        &site_dir,
        &site_dir,
        Vec::new(),
    ));
    st.snapshot = Some(Arc::clone(&snap));
    assert_eq!(Arc::strong_count(&snap), 2);
}

#[test]
fn browser_console_split_js_editor_selection_execution_caret_completion_and_devtools_json_tree() {
    use floatsuite_app::state::{BrowserConsoleLayoutMode, BrowserConsoleOutputViewMode};

    let ws = tempfile::tempdir().expect("ws tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws.path().to_path_buf()));
    app.open_browser_console_tab();
    app.browser_console.layout_mode = BrowserConsoleLayoutMode::Split;
    app.browser_console.connected = true;
    app.browser_console.cdp_http_url = "http://127.0.0.1:9222".to_owned();
    app.browser_console.targets = vec![CdpTarget {
        id: "t-split".to_owned(),
        target_type: "page".to_owned(),
        title: "Login Page".to_owned(),
        url: "http://127.0.0.1/login".to_owned(),
        ws_debugger_url: "ws://127.0.0.1:9222/devtools/page/t-split".to_owned(),
    }];
    app.browser_console.selected_target_id = Some("t-split".to_owned());

    // Seed a multi-line JS script with caret in the middle (`document.co` on line 2 before line 3).
    let script = "const a = 1;\ndocument.co\nconst b = 2;";
    let caret_after_co = "const a = 1;\ndocument.co".len();
    app.browser_console.js_input = script.to_owned();
    app.browser_console.script_editor.cursor = caret_after_co;
    app.browser_console.script_editor.anchor = caret_after_co;

    // Seed an entry with a nested JSON object + array result to inspect in the right Output pane.
    app.browser_console_push_entry(BrowserConsoleEntry {
        id: 0,
        timestamp_ms: 1_700_000_001_000,
        source: BrowserConsoleSource::Manual,
        source_label: "手动".to_owned(),
        target_title: "Login Page".to_owned(),
        code_or_summary: "await fetch('/api/me').then(r => r.json())".to_owned(),
        result_text: r#"{"status":200,"user":{"name":"alice","roles":["admin","sec"]},"ok":true}"#
            .to_owned(),
        value_type: "object".to_owned(),
        console_logs: Vec::new(),
        dialogs: Vec::new(),
        ok: true,
        elapsed_ms: 14,
        detail_text: None,
        replay_js: None,
        jump_target: None,
    });

    let mut h = Harness::with(Setup::new().size(1280.0, 820.0), app);
    h.frame();

    // 1) Caret-aware V8 autocomplete detects `document.co` at mid-buffer caret, floats right under
    //    the caret line like VS Code / Winc (NOT docked at the bottom of the 820px pane!), and offers `cookie`.
    let cookie_rect = h
        .find(Role::Button, "补全项 cookie")
        .expect("caret-aware V8 autocomplete must offer `cookie` at mid-buffer caret")
        .rect();
    assert!(
        cookie_rect.y < 320.0,
        "VS Code / Winc completion overlay must float right beneath the caret line (got y={})",
        cookie_rect.y
    );
    h.click(Role::Button, "补全项 cookie");
    h.frame();
    assert_eq!(
        h.app.browser_console.js_input, "const a = 1;\ndocument.cookie\nconst b = 2;",
        "accepting completion at mid-buffer caret must replace only the token before caret and preserve trailing lines"
    );

    // 2) Select ONLY line 2 (`document.cookie`) -> Run button switches to `运行选中` and popup hides.
    let sel_start = "const a = 1;\n".len();
    let sel_end = "const a = 1;\ndocument.cookie".len();
    h.app.browser_console.script_editor.anchor = sel_start;
    h.app.browser_console.script_editor.cursor = sel_end;
    h.frame();

    assert_eq!(
        h.app.browser_console.selected_script_code().as_deref(),
        Some("document.cookie")
    );
    assert!(
        h.find(Role::Button, "运行全部脚本").is_some(),
        "selecting a code region must reveal the secondary 运行全部 button"
    );
    assert!(
        h.find(Role::Label, "已选 15 字符 · ⌘/Ctrl+Enter 运行选中").is_some(),
        "footer must show selected character count hint"
    );

    // Clicking primary Execute button runs ONLY the selected slice (`document.cookie`)!
    h.click(Role::Button, "执行 JavaScript");
    h.frame();
    assert_eq!(
        h.app.browser_console.js_history.last().map(String::as_str),
        Some("document.cookie"),
        "clicking 运行选中 must execute ONLY the selected region, not the entire script"
    );

    // 3) Right Output pane renders Chrome DevTools collapsible JSON tree!
    // Re-select entry #1 (the JSON object) so we inspect its tree.
    h.app.browser_console.selected_entry_id = Some(1);
    h.frame();

    assert_eq!(
        h.app.browser_console.output_view_mode,
        BrowserConsoleOutputViewMode::Tree
    );
    // Root is auto-expanded: top-level keys `status:` and `user:` are visible, while nested `name:` is collapsed.
    assert!(
        h.find(Role::Label, "status:").is_some() && h.find(Role::Label, "user:").is_some(),
        "root JSON object must auto-expand 1 level in Split Output pane"
    );
    assert!(
        h.find(Role::Label, "name:").is_none(),
        "nested `user` object must start collapsed until clicked"
    );

    // Click nested `user` object row to expand it -> reveals `name:` and `roles:`!
    h.click(Role::Button, "展开或折叠属性 user");
    h.frame();
    assert!(
        h.find(Role::Label, "name:").is_some() && h.find(Role::Label, "roles:").is_some(),
        "clicking nested object row must expand it like Chrome DevTools"
    );

    // Click nested `roles` array row -> reveals index `0:` and `length:`!
    h.click(Role::Button, "展开或折叠属性 roles");
    h.frame();
    assert!(
        h.find(Role::Label, "0:").is_some() && h.find(Role::Label, "length:").is_some(),
        "clicking nested array row must expand elements and length"
    );

    // Click `折叠` collapses tree back to root preview, and `展开` expands it again.
    h.click(Role::Button, "折叠全部结果节点");
    h.frame();
    assert!(h.find(Role::Label, "status:").is_none());

    h.click(Role::Button, "展开全部结果节点");
    h.frame();
    assert!(h.find(Role::Label, "name:").is_some() && h.find(Role::Label, "0:").is_some());

    // Verify JSON tree cache is populated and preserved across steady frames (zero per-frame re-parse).
    let cached_ptr = h
        .app
        .browser_console
        .output_json_cache
        .as_ref()
        .and_then(|(_, v)| v.as_ref().map(Arc::as_ptr))
        .expect("output_json_cache populated");
    h.frame();
    let cached_ptr_2 = h
        .app
        .browser_console
        .output_json_cache
        .as_ref()
        .and_then(|(_, v)| v.as_ref().map(Arc::as_ptr))
        .expect("output_json_cache still populated");
    assert_eq!(
        cached_ptr, cached_ptr_2,
        "parsed JSON Arc must be reused on steady frames with zero re-parsing"
    );

    // 4) In-editor Find / Replace (`⌘F`/`⌘H`) & Go-to-Line (`⌘G`) work in Split mode!
    h.app.trigger_find_in_active_pane(true);
    h.frame();
    assert!(
        h.app.browser_console.script_editor.find.open
            && h.app.browser_console.script_editor.find.replace_open,
        "⌘F / ⌘H must open the floating Winc Find & Replace bar inside Split JS editor"
    );
    assert!(
        h.find(Role::TextInput, "文件内查找").is_some()
            && h.find(Role::TextInput, "文件内替换").is_some(),
        "floating Winc Find & Replace bar inputs must render inside console.browser Split editor"
    );
    h.app.browser_console.script_editor.find.open = false;
    h.app.open_goto_line();
    assert_eq!(h.app.goto_line.total_lines, 3);
    h.app.goto_line.input = "3".to_owned();
    h.app.commit_goto_line();
    assert_eq!(
        h.app.browser_console.script_editor.cursor,
        "const a = 1;\ndocument.cookie\n".len(),
        "⌘G Go-to-Line must jump caret to line 3 of Split JS editor"
    );

    // 5) In Console stream mode, `⌘F` focuses the stream filter input!
    h.app.browser_console.layout_mode = BrowserConsoleLayoutMode::Console;
    h.app.trigger_find_in_active_pane(false);
    assert!(h.app.browser_console.focus_stream_filter);
    h.frame();
    assert!(!h.app.browser_console.focus_stream_filter);
}

#[test]
fn workspace_switch_resets_browser_tunnel_and_loads_new_console_browser_config() {
    use floatsuite_core::workspace::{BrowserConsoleWorkspaceFile, Workspace};

    let ws_a = tempfile::tempdir().expect("ws_a");
    let ws_b = tempfile::tempdir().expect("ws_b");
    let ws_c = tempfile::tempdir().expect("ws_c");

    {
        let wa = Workspace::open(ws_a.path().to_path_buf()).expect("open ws_a");
        wa.save_console_browser_config(&BrowserConsoleWorkspaceFile {
            cdp_url: "http://127.0.0.1:9331".to_owned(),
            pre_request_enabled: true,
            pre_request_js: "// WS_A_SIGNER".to_owned(),
            tunnel_addr: "127.0.0.1:9801".to_owned(),
            tunnel_transport: CdpHttpTransport::Xhr,
            tunnel_header_trigger: false,
            tunnel_use_pre_request: false,
            snippets: Vec::new(),
        })
        .expect("save ws_a console.browser");
    }
    {
        let wb = Workspace::open(ws_b.path().to_path_buf()).expect("open ws_b");
        wb.save_console_browser_config(&BrowserConsoleWorkspaceFile {
            cdp_url: "http://127.0.0.1:9332".to_owned(),
            pre_request_enabled: false,
            pre_request_js: "// WS_B_SIGNER".to_owned(),
            tunnel_addr: "127.0.0.1:9802".to_owned(),
            tunnel_transport: CdpHttpTransport::Fetch,
            tunnel_header_trigger: true,
            tunnel_use_pre_request: true,
            snippets: Vec::new(),
        })
        .expect("save ws_b console.browser");
    }

    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws_a.path().to_path_buf()));
    assert_eq!(app.browser_console.cdp_url_input, "http://127.0.0.1:9331");
    assert!(app.browser_console.pre_request_enabled);
    assert_eq!(app.browser_console.pre_request_js, "// WS_A_SIGNER");
    assert_eq!(app.browser_console.tunnel_addr_input, "127.0.0.1:9801");
    assert_eq!(app.browser_console.tunnel_transport, CdpHttpTransport::Xhr);

    // Simulate active tunnel in Workspace A before switching to Workspace B.
    app.browser_console.tunnel_running = true;
    app.browser_console.tunnel_bound_addr = Some("127.0.0.1:9801".to_owned());
    app.browser_console.tunnel_last_error = Some("stale error".to_owned());

    app.open_workspace(ws_b.path().to_path_buf())
        .expect("switch to ws_b");
    assert!(!app.browser_console.tunnel_running);
    assert!(!app.browser_console.tunnel_starting);
    assert!(app.browser_console.tunnel_bound_addr.is_none());
    assert!(app.browser_console.tunnel_last_error.is_none());
    assert_eq!(app.browser_console.cdp_url_input, "http://127.0.0.1:9332");
    assert!(!app.browser_console.pre_request_enabled);
    assert_eq!(app.browser_console.pre_request_js, "// WS_B_SIGNER");
    assert_eq!(app.browser_console.tunnel_addr_input, "127.0.0.1:9802");
    assert_eq!(app.browser_console.tunnel_transport, CdpHttpTransport::Fetch);

    // Switch to Workspace C (fresh defaults): Workspace B's cdp_url/pre_request_js must not leak.
    app.open_workspace(ws_c.path().to_path_buf())
        .expect("switch to ws_c");
    assert_eq!(app.browser_console.cdp_url_input, "http://127.0.0.1:9222");
    assert!(!app.browser_console.pre_request_enabled);
    assert_ne!(app.browser_console.pre_request_js, "// WS_B_SIGNER");
    assert_eq!(
        app.browser_console.tunnel_addr_input,
        BrowserConsoleWorkspaceFile::default().tunnel_addr
    );
}

#[test]
fn browser_tunnel_runtime_error_preserves_running_state_unlike_start_failed() {
    let mut app = FloatSuiteApp::new_headless_for_test(None);
    app.browser_console.tunnel_gen = 7;
    app.browser_console.tunnel_starting = true;

    app.backend
        .push_backend_event(BackendEvent::BrowserTunnelStarted {
            tunnel_gen: 7,
            listen_addr: "127.0.0.1:8081".parse().expect("addr"),
        });
    app.process_backend_events();
    assert!(app.browser_console.tunnel_running);
    assert_eq!(
        app.browser_console.tunnel_bound_addr.as_deref(),
        Some("127.0.0.1:8081")
    );

    // Runtime error must NOT falsely mark active listener stopped.
    app.backend
        .push_backend_event(BackendEvent::BrowserTunnelRuntimeError {
            tunnel_gen: 7,
            error: "transient TLS accept error".to_owned(),
        });
    app.process_backend_events();
    assert!(
        app.browser_console.tunnel_running,
        "BrowserTunnelRuntimeError must preserve tunnel_running = true"
    );
    assert_eq!(
        app.browser_console.tunnel_bound_addr.as_deref(),
        Some("127.0.0.1:8081")
    );
    assert_eq!(
        app.browser_console.tunnel_last_error.as_deref(),
        Some("transient TLS accept error")
    );

    // Start failure MUST mark stopped and clear bound_addr.
    app.backend
        .push_backend_event(BackendEvent::BrowserTunnelStartFailed {
            tunnel_gen: 7,
            error: "address already in use".to_owned(),
        });
    app.process_backend_events();
    assert!(!app.browser_console.tunnel_running);
    assert!(!app.browser_console.tunnel_starting);
    assert!(app.browser_console.tunnel_bound_addr.is_none());
    assert_eq!(
        app.browser_console.tunnel_last_error.as_deref(),
        Some("address already in use")
    );
}

#[test]
fn browser_console_eval_session_gen_and_disconnect_reset_eval_busy() {
    use floatsuite_core::browser_cdp::CdpEvalResult;

    let mut app = FloatSuiteApp::new_headless_for_test(None);
    app.browser_console.connected = true;
    app.browser_console.eval_busy = true;
    app.browser_console_disconnect();
    assert!(
        !app.browser_console.eval_busy,
        "browser_console_disconnect must clear eval_busy"
    );

    let live_gen = app.browser_console.session_gen;
    app.browser_console.connected = true;
    app.browser_console.eval_busy = true;

    // Stale generation eval completion must be ignored completely.
    app.backend
        .push_backend_event(BackendEvent::BrowserConsoleEvalFinished {
            session_gen: live_gen.saturating_sub(1),
            source: BrowserConsoleSource::Manual,
            source_label: "手动".to_owned(),
            target_title: "Old Tab".to_owned(),
            code: "old()".to_owned(),
            result: Err("stale timeout".to_owned()),
        });
    app.process_backend_events();
    assert!(
        app.browser_console.eval_busy,
        "stale BrowserConsoleEvalFinished must not clear active eval_busy"
    );
    assert!(app.browser_console.entries.is_empty());
    assert!(app.browser_console.last_error.is_none());

    // Current generation eval completion clears eval_busy and appends the entry.
    app.backend
        .push_backend_event(BackendEvent::BrowserConsoleEvalFinished {
            session_gen: live_gen,
            source: BrowserConsoleSource::Manual,
            source_label: "手动".to_owned(),
            target_title: "Live Tab".to_owned(),
            code: "1 + 1".to_owned(),
            result: Ok(CdpEvalResult {
                ok: true,
                value_json: Some(serde_json::json!(2)),
                value_text: "2".to_owned(),
                value_type: "number".to_owned(),
                console_logs: Vec::new(),
                dialogs: Vec::new(),
                exception: None,
                elapsed_ms: 4,
            }),
        });
    app.process_backend_events();
    assert!(!app.browser_console.eval_busy);
    assert_eq!(app.browser_console.entries.len(), 1);
    assert_eq!(app.browser_console.entries[0].result_text, "2");
}

#[test]
fn open_browser_console_tab_preserves_unsaved_pre_request_and_tunnel_edits() {
    let ws = tempfile::tempdir().expect("ws");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws.path().to_path_buf()));

    app.browser_console.pre_request_enabled = true;
    app.browser_console.pre_request_js = "// UNSAVED_LOCAL_EDIT".to_owned();
    app.browser_console.tunnel_addr_input = "127.0.0.1:9999".to_owned();
    app.browser_console.cdp_url_input = "http://127.0.0.1:9444".to_owned();

    app.open_browser_console_tab();
    app.open_browser_console_pre_script();

    assert!(app.browser_console.pre_request_enabled);
    assert_eq!(app.browser_console.pre_request_js, "// UNSAVED_LOCAL_EDIT");
    assert_eq!(app.browser_console.tunnel_addr_input, "127.0.0.1:9999");
    assert_eq!(app.browser_console.cdp_url_input, "http://127.0.0.1:9444");
}

#[test]
fn browser_console_push_entry_evicts_stream_json_cache_and_expanded_json_paths() {
    let mut app = FloatSuiteApp::new_headless_for_test(None);

    for i in 1..=405u64 {
        app.browser_console_push_entry(BrowserConsoleEntry {
            id: 0,
            timestamp_ms: 1_700_000_000_000 + i,
            source: BrowserConsoleSource::Manual,
            source_label: "手动".to_owned(),
            target_title: "Tab".to_owned(),
            code_or_summary: format!("expr_{i}"),
            result_text: format!("{{\"i\":{i}}}"),
            value_type: "object".to_owned(),
            console_logs: Vec::new(),
            dialogs: Vec::new(),
            ok: true,
            elapsed_ms: 1,
            detail_text: None,
            replay_js: None,
            jump_target: None,
        });
        if i <= 5 || i >= 400 {
            app.browser_console
                .stream_json_cache
                .insert(i, Some(Arc::new(serde_json::json!({"i": i}))));
            app.browser_console
                .expanded_json_paths
                .insert(format!("{i}:$.nested"));
        }
    }

    assert_eq!(app.browser_console.entries.len(), 400);
    for old_id in 1..=5u64 {
        assert!(
            !app.browser_console.stream_json_cache.contains_key(&old_id),
            "drained entry {old_id} must be evicted from stream_json_cache"
        );
        assert!(
            !app.browser_console
                .expanded_json_paths
                .contains(&format!("{old_id}:$.nested")),
            "drained entry {old_id} must be evicted from expanded_json_paths"
        );
    }
    for live_id in 400..=405u64 {
        assert!(app.browser_console.stream_json_cache.contains_key(&live_id));
        assert!(
            app.browser_console
                .expanded_json_paths
                .contains(&format!("{live_id}:$.nested"))
        );
    }
}

#[test]
fn plugin_page_state_caps_dynamic_maps_and_preserves_open_overlays() {
    use floatsuite_app::state::{
        MAX_PLUGIN_PAGE_MULTI_ROW_IDS, MAX_PLUGIN_PAGE_OVERLAYS, MAX_PLUGIN_PAGE_UI_MAP_ENTRIES,
        MAX_PLUGIN_PAGE_VALUES, PluginOverlayTrack, PluginPageState,
    };
    use floatsuite_plugin::PluginUiHttpMode;
    use std::collections::BTreeSet;

    let mut st = PluginPageState {
        page_render_seq: 10,
        ..PluginPageState::default()
    };
    for i in 0..700usize {
        let key = format!("k_{i:04}");
        st.values.insert(key.clone(), serde_json::json!(i));
        st.split_sizes.insert(key.clone(), 200.0);
        st.collapse_open.insert(key.clone(), true);
        st.http_modes.insert(key.clone(), PluginUiHttpMode::Raw);
        st.selected_rows.insert(key.clone(), key.clone());
        st.table_sorts.insert(key.clone(), ("col".to_owned(), true));
        st.tree_expanded.insert(key.clone(), true);
        st.selected_rows_multi
            .insert(key, BTreeSet::from([format!("r_{i}")]));
    }
    let big_set: BTreeSet<String> = (0..(MAX_PLUGIN_PAGE_MULTI_ROW_IDS + 200))
        .map(|i| format!("row_{i:06}"))
        .collect();
    st.selected_rows_multi.insert("zzz_live_table".to_owned(), big_set);

    for i in 0..(MAX_PLUGIN_PAGE_OVERLAYS + 40) {
        let is_open = i == 0 || i == 1;
        st.overlays.insert(
            format!("ov_{i:04}"),
            PluginOverlayTrack {
                host_open: is_open,
                dismissed_at_seq: (!is_open).then_some(5),
                is_drawer: true,
                node_id: format!("ov_{i:04}"),
                close_event: None,
            },
        );
    }

    st.prune_and_cap_maps();

    assert_eq!(st.values.len(), MAX_PLUGIN_PAGE_VALUES);
    assert_eq!(st.split_sizes.len(), MAX_PLUGIN_PAGE_UI_MAP_ENTRIES);
    assert_eq!(st.collapse_open.len(), MAX_PLUGIN_PAGE_UI_MAP_ENTRIES);
    assert_eq!(st.http_modes.len(), MAX_PLUGIN_PAGE_UI_MAP_ENTRIES);
    assert_eq!(st.selected_rows.len(), MAX_PLUGIN_PAGE_UI_MAP_ENTRIES);
    assert_eq!(st.table_sorts.len(), MAX_PLUGIN_PAGE_UI_MAP_ENTRIES);
    assert_eq!(st.tree_expanded.len(), MAX_PLUGIN_PAGE_UI_MAP_ENTRIES);
    assert_eq!(st.selected_rows_multi.len(), MAX_PLUGIN_PAGE_UI_MAP_ENTRIES);
    assert_eq!(
        st.selected_rows_multi["zzz_live_table"].len(),
        MAX_PLUGIN_PAGE_MULTI_ROW_IDS
    );
    assert!(st.overlays.len() <= MAX_PLUGIN_PAGE_OVERLAYS);
    assert!(
        st.overlays.get("ov_0000").is_some_and(|t| t.host_open)
            && st.overlays.get("ov_0001").is_some_and(|t| t.host_open),
        "currently open overlays must never be evicted"
    );
}

#[test]
fn ai_tool_call_event_resets_round_raw_tokens_before_next_round_calibration() {
    use floatsuite_app::backend::AiUsageReport;

    let mut app = FloatSuiteApp::new_headless_for_test(None);
    let req_id = app.ai.request_id;
    app.ai.stream_speed.round_raw_tokens = 250.0;

    // Tool-call transition clears round_raw_tokens so uncalibrated tool round cannot skew next round.
    app.backend.push_backend_event(BackendEvent::AiToolCallEvent {
        request_id: req_id,
        call_id: "c1".to_owned(),
        name: "read_file".to_owned(),
        summary: "read a.txt".to_owned(),
        output_preview: String::new(),
        output_detail: String::new(),
        ok: true,
        done: false,
    });
    app.process_backend_events();
    assert_eq!(app.ai.stream_speed.round_raw_tokens, 0.0);

    // Stream ~40 raw tokens in round 2 and calibrate once with real completion_tokens=40.
    app.ai.stream_speed.round_raw_tokens = 40.0;
    app.backend.push_backend_event(BackendEvent::AiChatUsage {
        request_id: req_id,
        usage: AiUsageReport {
            total_tokens: 1040,
            prompt_tokens: Some(1000),
            completion_tokens: Some(40),
            cached_prompt_tokens: Some(750),
            cache_write_tokens: None,
        },
    });
    app.process_backend_events();
    assert!(
        (app.ai.stream_speed.calibration_factor - 1.0).abs() < 1e-6,
        "expected calibration_factor ~1.0, got {}",
        app.ai.stream_speed.calibration_factor
    );
    assert_eq!(app.ai.session_prompt_tokens, 1000);
    assert_eq!(app.ai.session_cached_tokens, 750);
}
