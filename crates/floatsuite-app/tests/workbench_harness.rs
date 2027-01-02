use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpui::{Key, Shortcut};
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::{FloatSuiteApp, KeymapPreset, SidebarMode, TabKind};
use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
use floatsuite_core::storage::NewHistoryEntry;
use floatsuite_proxy::InterceptedRequest;

fn tree_item_centers(h: &Harness<FloatSuiteApp>, name: &str) -> Vec<(f32, f32)> {
    let mut pts: Vec<(f32, f32)> = h
        .all(Role::TreeItem)
        .into_iter()
        .filter(|el| el.name() == Some(name))
        .map(|el| el.center())
        .collect();
    pts.sort_by(|a, b| a.1.total_cmp(&b.1));
    pts
}

fn click_first_tree_item(h: &mut Harness<FloatSuiteApp>, name: &str) {
    let pts = tree_item_centers(h, name);
    let first = *pts
        .first()
        .unwrap_or_else(|| panic!("expected at least one TreeItem named {name:?}"));
    h.click_at(first);
}

#[test]
fn welcome_screen_shows_when_no_workspace_open() {
    let h = Harness::new(FloatSuiteApp::new_headless_for_test(None));
    assert!(h.find(Role::Button, "打开文件夹").is_some());
}

#[test]
fn sidebar_opens_http_and_text_files_toggles_collapse_and_bottom_terminal() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let repeater_dir = dir.path().join(".floatsuite").join("requests");
    fs::create_dir_all(&repeater_dir).expect("create repeater dir");
    let http_path = repeater_dir.join("login.http");
    fs::write(
        &http_path,
        "# @target https://api.example.com:443\n# @auto-content-length true\nGET /v1/me HTTP/1.1\nHost: api.example.com\n\n",
    )
    .expect("write login.http");
    let notes_path = dir.path().join("notes.md");
    fs::write(&notes_path, "hello").expect("write notes.md");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Click notes.md in tree -> opens File tab (Markdown Preview by default), switch to Source
    //    mode, edit & Save (mod-s) writes to disk
    assert!(h.find(Role::TreeItem, "notes.md").is_some());
    h.click(Role::TreeItem, "notes.md");
    h.click(Role::Button, "Markdown 源码视图");
    assert!(h.find(Role::MultilineTextInput, "文件内容 notes.md").is_some());
    h.click(Role::MultilineTextInput, "文件内容 notes.md");
    h.type_text(" world");
    h.shortcut(Shortcut::command('s'));
    let saved_notes = fs::read_to_string(&notes_path).expect("read saved notes.md");
    assert_eq!(saved_notes, "hello world");

    // Clicking login.http in tree opens a Repeater tab
    assert!(h.find(Role::TreeItem, "login.http").is_some());
    h.click(Role::TreeItem, "login.http");
    assert!(h.find(Role::Button, "发送").is_some());
    assert!(h.find(Role::MultilineTextInput, "Request 请求报文").is_some());

    // 2) Click Toggle Sidebar button -> sidebar hides; click again -> shows
    // 2) Sidebar toggle button stays at the exact same fixed top-left coordinate across both
    //    expanded and collapsed states (never jumps or duplicates during collapse/expand).
    let collapse_rect = h.get(Role::Button, "折叠侧栏").rect();
    h.click(Role::Button, "折叠侧栏");
    assert!(h.find(Role::TreeItem, "notes.md").is_none());
    let expand_rect = h.get(Role::Button, "展开侧栏").rect();
    assert!(
        (collapse_rect.x - expand_rect.x).abs() < 1.0
            && (collapse_rect.y - expand_rect.y).abs() < 1.0,
        "sidebar toggle icon must stay pinned at the same top-left position across collapse/expand"
    );
    h.click(Role::Button, "展开侧栏");
    assert!(h.find(Role::TreeItem, "notes.md").is_some());

    // 3) Click Bottom Terminal toggle -> terminal canvas appears
    assert!(h.find(Role::Document, "终端画布").is_none());
    h.click(Role::Button, "切换底部终端");
    assert!(h.find(Role::Document, "终端画布").is_some());
    // Toggle off via Winc Ctrl+` shortcut
    h.shortcut(Shortcut::parse("ctrl-`").expect("parse ctrl-`"));
    assert!(h.find(Role::Document, "终端画布").is_none());

    // 4) Sidebar pill switcher only exposes `[Files | Search]` (Modules tab was removed).
    assert!(h.find(Role::Button, "功能模块模式").is_none());
    h.click(Role::Button, "全局搜索模式");
    assert_eq!(h.app.sidebar_mode, SidebarMode::Search);
    h.click(Role::Button, "文件树模式");
    assert_eq!(h.app.sidebar_mode, SidebarMode::Files);
}

#[test]
fn terminal_tab_keeps_focus_and_settings_listen_addr_saves_on_submit() {
    let dir = tempfile::tempdir().expect("create temp workspace");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    let config_path = h.app.global_dir.proxy_config_path();

    // Tab while terminal canvas is focused must keep focus inside the terminal.
    h.click(Role::Button, "切换底部终端");
    h.click(Role::Document, "终端画布");
    assert_eq!(
        h.focused().and_then(|e| e.name().map(str::to_owned)),
        Some("终端画布".to_owned())
    );
    h.key(Key::Tab);
    assert_eq!(
        h.focused().and_then(|e| e.name().map(str::to_owned)),
        Some("终端画布".to_owned())
    );

    // Typing listen_addr in Settings tab must not flush proxy.toml until submit/blur.
    let initial_cfg = fs::read_to_string(&config_path).expect("read initial config.toml");
    assert!(initial_cfg.contains("127.0.0.1:8080"));
    h.click(Role::Button, "设置");
    h.click(Role::Button, "代理与 TLS");
    h.click(Role::TextInput, "TOML listen_addr");
    h.shortcut(Shortcut::command('a'));
    h.type_text("127.0.0.1:9090");
    let mid_cfg = fs::read_to_string(&config_path).expect("read mid config.toml");
    assert_eq!(mid_cfg, initial_cfg);
    h.key(Key::Enter);
    let saved_cfg = fs::read_to_string(&config_path).expect("read saved config.toml");
    assert!(saved_cfg.contains("127.0.0.1:9090"));
}

fn pump_until<F>(h: &mut Harness<FloatSuiteApp>, timeout: Duration, mut pred: F)
where
    F: FnMut(&Harness<FloatSuiteApp>) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        h.app.poll_backend();
        h.frame();
        if pred(h) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        thread::sleep(Duration::from_millis(10));
    }
}

fn read_http_request_blocking(stream: &mut TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("set read timeout");
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = 0usize;

    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&buf[..pos]);
                    for line in head.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    buf
}

fn replace_multiline_text(h: &mut Harness<FloatSuiteApp>, label: &str, lines: &[&str]) {
    h.click(Role::MultilineTextInput, label);
    h.shortcut(Shortcut::command('a'));
    h.key(Key::Backspace);
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            h.key(Key::Enter);
        }
        if !line.is_empty() {
            h.type_text(line);
        }
    }
}

#[test]
fn history_filter_inspect_and_send_to_repeater_creates_http_file() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    let store = h.app.backend.history_store().expect("history store open");
    store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_000_000,
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
            method: "POST".to_owned(),
            path: "/v1/login".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "application/json".to_owned(),
            duration_ms: 42,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: b"POST /v1/login HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: application/json\r\nContent-Length: 35\r\n\r\n{\"user\":\"alice\",\"secret\":\"tok_123\"}"
                .to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 25\r\n\r\n{\"ok\":true,\"token\":\"xyz\"}"
                .to_vec(),
            response_content_encoding: None,
        })
        .expect("insert POST entry");
    store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_001_000,
            scheme: "https".to_owned(),
            host: "cdn.example.com".to_owned(),
            port: 443,
            method: "GET".to_owned(),
            path: "/assets/logo.png".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "image/png".to_owned(),
            duration_ms: 11,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: b"GET /assets/logo.png HTTP/1.1\r\nHost: cdn.example.com\r\n\r\n".to_vec(),
            response_raw: [
                b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 8\r\n\r\n".as_slice(),
                &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A],
            ]
            .concat(),
            response_content_encoding: None,
        })
        .expect("insert static asset entry");

    h.app.active_history_req_id = h.app.backend.query_history(h.app.history.filter.clone());
    h.app.backend.refresh_history_count();
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.rows.len() == 2 && h.app.history.total_count == 2
    });
    assert_eq!(h.app.history.rows[0].path, "/assets/logo.png");
    assert_eq!(h.app.history.rows[1].path, "/v1/login");

    assert!(h.find(Role::Label, "/v1/login").is_some());
    assert!(h.find(Role::Label, "/assets/logo.png").is_some());

    // Toggle hide static assets
    h.click(Role::CheckBox, "隐藏静态资源");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.rows.len() == 1
    });
    assert!(h.find(Role::Label, "/assets/logo.png").is_none());
    assert!(h.find(Role::Label, "/v1/login").is_some());

    // Search payload contents
    h.click(Role::CheckBox, "搜索报文内容");
    h.click(Role::TextInput, "搜索历史");
    h.type_text("tok_123");
    h.advance(Duration::from_millis(200));
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.rows.len() == 1 && h.app.history.rows[0].path == "/v1/login"
    });

    // Filter by method mismatch -> empty, then match POST -> restored
    h.click(Role::ComboBox, "Method 筛选");
    h.click(Role::ListBoxOption, "GET");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.rows.is_empty()
    });
    h.click(Role::ComboBox, "Method 筛选");
    h.click(Role::ListBoxOption, "POST");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.rows.len() == 1
    });

    // Select row and inspect Request/Response (Pretty & Raw)
    h.click(Role::Label, "/v1/login");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.selected_detail.is_some()
    });
    assert!(h.find(Role::MultilineTextInput, "Request 报文").is_some());
    assert!(h.find(Role::MultilineTextInput, "Response 报文").is_some());

    // Toggle Response between Raw and Pretty
    let radios = h.all(Role::RadioButton);
    assert!(radios.len() >= 4, "expected Request and Response Raw/Pretty controls");
    // Request: [0]=Raw, [1]=Pretty; Response: [2]=Raw, [3]=Pretty
    let pretty_resp_before = h.app.history.resp_inspector_text.clone();
    assert!(pretty_resp_before.contains("\"token\": \"xyz\""));
    let raw_btn_center = radios[2].center();
    h.click_at(raw_btn_center);
    assert!(h.app.history.resp_inspector_text.contains("{\"ok\":true,\"token\":\"xyz\"}"));
    let pretty_btn_center = h.all(Role::RadioButton)[3].center();
    h.click_at(pretty_btn_center);
    assert!(h.app.history.resp_inspector_text.contains("\"token\": \"xyz\""));

    // Send to Repeater -> creates .http file in <workspace>/repeater/ and switches tab
    h.click(Role::Button, "保存为 Request");
    let repeater_dir = dir.path().join(".floatsuite").join("requests");
    let created: Vec<_> = fs::read_dir(&repeater_dir)
        .expect("repeater dir exists")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("http"))
        .collect();
    assert_eq!(created.len(), 1);
    let disk_http = fs::read_to_string(&created[0]).expect("read created .http");
    assert!(disk_http.contains("# @target https://api.example.com:443"));
    assert!(disk_http.contains("POST /v1/login HTTP/1.1"));
    assert!(disk_http.contains("tok_123"));

    let active_id = h.app.active_tab_id.expect("active tab");
    let active_kind = h
        .app
        .tabs
        .iter()
        .find(|t| t.id == active_id)
        .expect("active tab entry")
        .kind;
    let rep_id = match active_kind {
        TabKind::Repeater(id) => id,
        other => panic!("expected Repeater tab, got {other:?}"),
    };
    let rep = h.app.repeaters.get(&rep_id).expect("repeater state");
    assert_eq!(rep.scheme, "https");
    assert_eq!(rep.host, "api.example.com");
    assert_eq!(rep.port, "443");
    assert!(rep.raw_editor.contains("POST /v1/login HTTP/1.1"));
    assert!(rep.raw_editor.contains("tok_123"));

    // Clear history via alert_dialog confirm
    h.click(Role::Button, "history.flow");
    h.click(Role::Button, "清空历史");
    h.click(Role::Button, "确认清空");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.total_count == 0 && h.app.history.rows.is_empty()
    });
}

#[test]
fn proxy_intercept_queue_forward_drop_and_binary_split_protection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let mock_port = listener.local_addr().expect("mock addr").port();
    let recorded: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_srv = Arc::clone(&recorded);
    let _server = thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let req = read_http_request_blocking(&mut stream);
            if !req.is_empty() {
                recorded_srv.lock().expect("lock").push(req);
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            );
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_proxy_tab();
    h.app.proxy.listen_addr_input = "127.0.0.1:0".to_owned();
    h.frame();

    h.click(Role::Switch, "Proxy Intercept 开关");
    h.click(Role::Button, "启动代理");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.proxy.running && h.app.proxy.bound_addr.is_some()
    });
    let proxy_addr = h.app.proxy.bound_addr.clone().expect("bound proxy addr");

    // 1) UTF-8 intercepted request: badge shows 1, edit header, Forward -> ForwardModified
    let utf8_req = format!(
        "POST http://127.0.0.1:{mock_port}/utf8 HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\nX-Orig: 1\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
    );
    let proxy_addr_1 = proxy_addr.clone();
    let client1 = thread::spawn(move || {
        let mut s = TcpStream::connect(&proxy_addr_1).expect("connect proxy 1");
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        s.write_all(utf8_req.as_bytes()).expect("write utf8 req");
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp);
        resp
    });

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.proxy.queue.len() == 1
    });
    assert!(h.find(Role::Button, "stream.proxy •1").is_some());
    assert!(h.find(Role::MultilineTextInput, "拦截请求报文").is_some());

    let host_line = format!("Host: 127.0.0.1:{mock_port}");
    replace_multiline_text(
        &mut h,
        "拦截请求报文",
        &[
            "POST /utf8 HTTP/1.1",
            &host_line,
            "X-Edited: yes",
            "Connection: close",
            "",
            "hello",
        ],
    );
    h.click(Role::Button, "Forward");
    let resp1 = client1.join().expect("client1 join");
    assert!(String::from_utf8_lossy(&resp1).contains("200 OK"));
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.proxy.queue.is_empty()
    });
    assert!(h.find(Role::Button, "stream.proxy •1").is_none());
    assert!(h.find(Role::Button, "stream.proxy").is_some());

    let req1_bytes = recorded.lock().expect("lock")[0].clone();
    let req1_str = String::from_utf8_lossy(&req1_bytes);
    assert!(req1_str.contains("X-Edited: yes"));
    assert!(req1_str.ends_with("\r\n\r\nhello"));

    // 2) Binary body intercepted request: switches to split header-only editor & preserves exact bytes
    let binary_body: Vec<u8> = vec![0xFF, 0x00, 0xFE];
    let mut bin_req = format!(
        "POST http://127.0.0.1:{mock_port}/bin HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\nContent-Type: application/octet-stream\r\nContent-Length: 3\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    bin_req.extend_from_slice(&binary_body);
    let proxy_addr_2 = proxy_addr.clone();
    let client2 = thread::spawn(move || {
        let mut s = TcpStream::connect(&proxy_addr_2).expect("connect proxy 2");
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        s.write_all(&bin_req).expect("write bin req");
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp);
        resp
    });

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.proxy.queue.len() == 1
    });
    assert!(h.find(Role::MultilineTextInput, "拦截请求报文").is_none());
    assert!(h.find(Role::MultilineTextInput, "拦截请求头").is_some());
    assert!(h.find(Role::MultilineTextInput, "只读原始 Body 预览").is_some());
    assert!(
        h.all(Role::Alert)
            .iter()
            .any(|el| el.name().is_some_and(|n| n.contains("不可变二进制 Body")))
    );

    replace_multiline_text(
        &mut h,
        "拦截请求头",
        &[
            "POST /bin HTTP/1.1",
            &host_line,
            "Content-Type: application/octet-stream",
            "X-Bin-Edited: true",
            "Connection: close",
        ],
    );
    h.click(Role::Button, "Forward");
    let resp2 = client2.join().expect("client2 join");
    assert!(String::from_utf8_lossy(&resp2).contains("200 OK"));
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.proxy.queue.is_empty()
    });

    let req2_bytes = recorded.lock().expect("lock")[1].clone();
    let sep = req2_bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header terminator");
    let req2_head = String::from_utf8_lossy(&req2_bytes[..sep]);
    let req2_body = &req2_bytes[sep + 4..];
    assert!(req2_head.contains("X-Bin-Edited: true"));
    assert_eq!(req2_body, binary_body.as_slice());

    // 3) Drop intercepted request -> connection aborted, mock server receives nothing
    let drop_req = format!(
        "GET http://127.0.0.1:{mock_port}/dropped HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\nConnection: close\r\n\r\n"
    );
    let proxy_addr_3 = proxy_addr.clone();
    let client3 = thread::spawn(move || {
        let mut s = TcpStream::connect(&proxy_addr_3).expect("connect proxy 3");
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        s.write_all(drop_req.as_bytes()).expect("write drop req");
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp);
        resp
    });

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.proxy.queue.len() == 1
    });
    h.click(Role::Button, "Drop");
    let resp3 = client3.join().expect("client3 join");
    assert!(resp3.is_empty());
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.proxy.queue.is_empty()
    });
    assert_eq!(recorded.lock().expect("lock").len(), 2);
}

#[test]
fn repeater_sends_request_to_local_mock_server_and_steps_session_history() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind repeater mock");
    let mock_port = listener.local_addr().expect("mock addr").port();
    let _server = thread::spawn(move || {
        let mut seq = 0u32;
        for stream in listener.incoming().flatten() {
            seq += 1;
            let mut stream = stream;
            let _ = read_http_request_blocking(&mut stream);
            let body = format!(r#"{{"seq":{seq}}}"#);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("create temp workspace");
    let repeater_dir = dir.path().join(".floatsuite").join("requests");
    fs::create_dir_all(&repeater_dir).expect("create repeater dir");
    let http_path = repeater_dir.join("test.http");
    fs::write(
        &http_path,
        format!(
            "# @target http://127.0.0.1:{mock_port}\n# @auto-content-length true\nGET /step HTTP/1.1\nHost: 127.0.0.1:{mock_port}\nConnection: close\n\n"
        ),
    )
    .expect("write test.http");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.click(Role::TreeItem, "test.http");
    assert!(h.find(Role::Button, "发送").is_some());

    // First send
    h.click(Role::Button, "发送");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        h.app.poll_backend();
        h.advance(Duration::from_millis(20));
        let done = h.app.repeaters.values().any(|r| r.history.len() == 1 && !r.sending);
        if done {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for first repeater response");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(h.find(Role::Label, "200").is_some());
    assert!(h.find(Role::Label, "1 / 1").is_some());
    let rep_id = *h.app.repeaters.keys().next().expect("repeater id");
    assert!(
        h.app.repeaters[&rep_id]
            .resp_view_text
            .contains("\"seq\": 1")
    );

    // Second send
    h.click(Role::Button, "发送");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        h.app.poll_backend();
        h.advance(Duration::from_millis(20));
        let done = h.app.repeaters.values().any(|r| r.history.len() == 2 && !r.sending);
        if done {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for second repeater response");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(h.find(Role::Label, "2 / 2").is_some());
    assert!(
        h.app.repeaters[&rep_id]
            .resp_view_text
            .contains("\"seq\": 2")
    );

    // Step backward to 1 / 2 and forward to 2 / 2
    h.click(Role::Button, "上一条响应");
    assert!(h.find(Role::Label, "1 / 2").is_some());
    assert!(
        h.app.repeaters[&rep_id]
            .resp_view_text
            .contains("\"seq\": 1")
    );
    h.click(Role::Button, "下一条响应");
    assert!(h.find(Role::Label, "2 / 2").is_some());

    // Edit request and save with mod-s
    let host_line = format!("Host: 127.0.0.1:{mock_port}");
    replace_multiline_text(
        &mut h,
        "Request 请求报文",
        &[
            "GET /step-updated HTTP/1.1",
            &host_line,
            "X-Saved: yes",
            "Connection: close",
        ],
    );
    h.shortcut(Shortcut::command('s'));
    let saved = fs::read_to_string(&http_path).expect("read updated .http");
    assert!(saved.contains("GET /step-updated HTTP/1.1"));
    assert!(saved.contains("X-Saved: yes"));
}

#[test]
fn unreadable_file_shows_banner_and_repeater_rejects_invalid_port_in_ui() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let bin_path = dir.path().join("raw.bin");
    let original = vec![0xFF, 0xFE, 0x00, 0x80];
    fs::write(&bin_path, &original).expect("write binary file");

    let repeater_dir = dir.path().join(".floatsuite").join("requests");
    fs::create_dir_all(&repeater_dir).expect("create repeater dir");
    let http_path = repeater_dir.join("bad-port.http");
    fs::write(
        &http_path,
        "# @target https://api.example.com:443\n# @auto-content-length true\nGET / HTTP/1.1\nHost: api.example.com\n\n",
    )
    .expect("write http file");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Non-UTF-8 binary file opens in the Winc read-only Binary Hex Inspector (omits editable
    //    textarea and refuses to overwrite disk on Cmd/Ctrl+S).
    h.click(Role::TreeItem, "raw.bin");
    assert!(h.find(Role::MultilineTextInput, "文件内容 raw.bin").is_none());
    let file_state = h.app.files.values().next().expect("file tab state");
    assert!(file_state.load_failed);
    assert!(
        file_state.rich_preview.is_some(),
        "binary file must open in rich read-only Hex preview instead of UTF-8 error"
    );
    assert!(h.find(Role::Button, "使用系统默认程序打开").is_some());
    h.shortcut(Shortcut::command('s'));
    assert_eq!(fs::read(&bin_path).expect("read raw.bin"), original);

    // 1b) Genuinely missing/unreadable file still shows the danger alert banner.
    h.app.open_file_tab(dir.path().join("does-not-exist.txt"));
    h.frame();
    assert!(
        h.all(Role::Alert)
            .iter()
            .any(|el| el.name().is_some_and(|n| n.contains("无法读取文件")))
    );

    // 2) Repeater hides manual Save button & "未保存" badge (edits auto-save silently when valid),
    //    while still refusing to send or overwrite disk when port input is invalid ("+443" / "abc").
    let orig_http = fs::read_to_string(&http_path).expect("read original bad-port.http");
    h.click(Role::TreeItem, "bad-port.http");
    assert!(
        h.find(Role::Button, "保存").is_none(),
        "Repeater must not display a manual Save button"
    );
    h.click(Role::TextInput, "目标 Port");
    h.shortcut(Shortcut::command('a'));
    h.type_text("+443");
    assert!(
        h.find(Role::Label, "未保存").is_none(),
        "Repeater must not display a noisy '未保存' badge"
    );
    h.shortcut(Shortcut::command('s'));
    assert_eq!(
        fs::read_to_string(&http_path).expect("read bad-port.http after blocked save"),
        orig_http
    );
    assert!(!h.all(Role::Alert).is_empty());

    // Valid port edit auto-saves cleanly to disk without pressing Save!
    h.click(Role::TextInput, "目标 Port");
    h.shortcut(Shortcut::command('a'));
    h.type_text("8443");
    h.advance(Duration::from_millis(400));
    h.frame();
    pump_until(&mut h, Duration::from_secs(3), |_| {
        fs::read_to_string(&http_path)
            .map(|s| s.contains("8443"))
            .unwrap_or(false)
    });

    h.click(Role::TextInput, "目标 Port");
    h.shortcut(Shortcut::command('a'));
    h.type_text("abc");
    h.click(Role::Button, "发送");
    assert!(!h.all(Role::Alert).is_empty());
    let rep_state = h.app.repeaters.values().next().expect("repeater state");
    assert!(!rep_state.sending);
    assert_eq!(rep_state.active_send_id, 0);
    assert!(
        rep_state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("无效端口号"))
    );
}

#[test]
fn history_empty_state_in_place_and_copy_curl_autoloads_unselected_row() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Empty History renders empty state cleanly in place (no squeezed table).
    assert!(
        h.find(Role::Label, "暂无抓包记录，启动 Proxy 捕获流量后将显示在这里")
            .is_some()
    );

    // Insert 2 rows so we can test filtered empty state + reset + unselected copy as curl.
    let store = h.app.backend.history_store().expect("history store");
    let id1 = store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_010_000,
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
            method: "POST".to_owned(),
            path: "/v1/items".to_owned(),
            query: "page=1".to_owned(),
            status_code: 201,
            mime_type: "application/json".to_owned(),
            duration_ms: 15,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: b"POST /v1/items?page=1 HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: application/json\r\nContent-Length: 13\r\n\r\n{\"name\":\"fs\"}"
                .to_vec(),
            response_raw: b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: 8\r\n\r\n{\"id\":1}"
                .to_vec(),
            response_content_encoding: None,
        })
        .expect("insert row 1");
    let _id2 = store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_011_000,
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
            method: "GET".to_owned(),
            path: "/v1/health".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "text/plain".to_owned(),
            duration_ms: 4,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: b"GET /v1/health HTTP/1.1\r\nHost: api.example.com\r\n\r\n".to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            response_content_encoding: None,
        })
        .expect("insert row 2");

    h.app.refresh_history_query();
    h.app.backend.refresh_history_count();
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.rows.len() == 2 && h.app.history.total_count == 2
    });

    // 2) Filter to 0 rows -> shows filtered empty state + "重置筛选" button that restores rows.
    h.click(Role::ComboBox, "Method 筛选");
    h.click(Role::ListBoxOption, "DELETE");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.rows.is_empty()
    });
    assert!(h.find(Role::Label, "暂无匹配的抓包记录").is_some());
    assert!(h.find(Role::Button, "重置筛选").is_some());
    h.click(Role::Button, "重置筛选");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.rows.len() == 2
    });

    // 3) Copy as curl on an UNSELECTED row auto-loads its detail and writes curl to clipboard.
    assert!(h.app.history.selected_id.is_none());
    h.app.history.pending_copy_curl_id = Some(id1.id);
    h.app.backend.load_history_detail(id1.id);
    let mut copied_curl: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while copied_curl.is_none() {
        h.app.poll_backend();
        let out = h.frame();
        if let Some(clip) = out.clipboard {
            copied_curl = Some(clip);
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for auto-loaded curl copy");
        thread::sleep(Duration::from_millis(10));
    }
    let curl = copied_curl.expect("curl copied");
    assert!(curl.contains("curl -X POST"), "unexpected curl: {curl}");
    assert!(curl.contains("https://api.example.com/v1/items?page=1"), "unexpected curl: {curl}");
    assert!(curl.contains("--data-raw"), "unexpected curl: {curl}");
}

#[test]
fn listen_addr_blur_without_change_skips_persisting_config_toml() {
    let dir = tempfile::tempdir().expect("create temp workspace");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    let config_path = h.app.global_dir.proxy_config_path();
    h.app.open_proxy_tab();
    h.frame();

    // Inject a sentinel comment into config.toml; an unnecessary save_config() would overwrite it.
    let mut cfg_with_sentinel = fs::read_to_string(&config_path).expect("read config.toml");
    cfg_with_sentinel.push_str("\n# unchanged-sentinel\n");
    fs::write(&config_path, &cfg_with_sentinel).expect("write sentinel config.toml");

    // Focus, submit, and blur Proxy listen_addr without editing -> sentinel must survive!
    h.click(Role::TextInput, "监听地址");
    h.key(Key::Enter);
    h.click(Role::Button, "history.flow");
    let after_proxy_blur = fs::read_to_string(&config_path).expect("read config after proxy blur");
    assert!(
        after_proxy_blur.contains("# unchanged-sentinel"),
        "Proxy blur/submit without edit must not rewrite config.toml"
    );

    // Same check in Settings tab.
    h.click(Role::Button, "设置");
    h.click(Role::Button, "代理与 TLS");
    h.click(Role::TextInput, "TOML listen_addr");
    h.key(Key::Enter);
    let after_settings_submit =
        fs::read_to_string(&config_path).expect("read config after settings submit");
    assert!(
        after_settings_submit.contains("# unchanged-sentinel"),
        "Settings submit without edit must not rewrite config.toml"
    );

    // Actually editing the address DOES persist.
    h.shortcut(Shortcut::command('a'));
    h.type_text("127.0.0.1:9191");
    h.key(Key::Enter);
    let after_edit = fs::read_to_string(&config_path).expect("read config after edit");
    assert!(after_edit.contains("127.0.0.1:9191"));
}

#[test]
fn sidebar_arrow_keys_browse_tree_without_opening_every_file() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    fs::write(dir.path().join("a.txt"), "alpha").expect("write a.txt");
    fs::write(dir.path().join("b.txt"), "beta").expect("write b.txt");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // Single-click a.txt opens a.txt tab (history.flow + a.txt = 2 tabs).
    h.click(Role::TreeItem, "a.txt");
    assert_eq!(
        h.app.tree_selected.as_deref(),
        Some(dir.path().join("a.txt").as_path())
    );
    assert_eq!(h.app.tabs.len(), 2);
    assert!(h.find(Role::MultilineTextInput, "文件内容 a.txt").is_some());

    // Arrow Down moves selection to b.txt WITHOUT opening b.txt!
    h.key(Key::Down);
    assert_eq!(
        h.app.tree_selected.as_deref(),
        Some(dir.path().join("b.txt").as_path())
    );
    assert_eq!(
        h.app.tabs.len(),
        2,
        "arrow-key browsing must not open unselected files"
    );
    assert!(h.find(Role::MultilineTextInput, "文件内容 b.txt").is_none());

    // Pressing Enter explicitly opens b.txt!
    h.key(Key::Enter);
    assert_eq!(h.app.tabs.len(), 3);
    assert!(h.find(Role::MultilineTextInput, "文件内容 b.txt").is_some());
}

#[test]
fn terminal_caches_snapshot_renders_ime_preedit_and_shows_exited_banner_with_restart() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    h.click(Role::Button, "切换底部终端");
    assert!(h.find(Role::Document, "终端画布").is_some());

    // Let initial shell prompt settle, then verify unchanged frames do not rebuild snapshots.
    thread::sleep(Duration::from_millis(120));
    h.app.poll_backend();
    h.frame();
    let term_before = h.app.active_bottom_terminal().expect("bottom terminal");
    let builds_before = term_before.snapshot_builds;
    let cached_rev_before = term_before.cached_revision;
    for _ in 0..5 {
        h.frame();
    }
    let rev_after = h
        .app
        .active_bottom_terminal()
        .and_then(|t| t.session.as_ref())
        .expect("session")
        .revision();
    let builds_after = h
        .app
        .active_bottom_terminal()
        .expect("bottom terminal")
        .snapshot_builds;
    if cached_rev_before == rev_after {
        assert_eq!(
            builds_before, builds_after,
            "unchanged frames must reuse cached TerminalSnapshot"
        );
    }

    // Focus terminal canvas, test IME preedit composition and platform copy shortcut.
    let copy_shortcut = if cfg!(target_os = "macos") {
        Shortcut::parse("cmd-c").expect("parse cmd-c")
    } else {
        Shortcut::parse("ctrl-shift-c").expect("parse ctrl-shift-c")
    };
    h.click(Role::Document, "终端画布");
    h.compose("nihao");
    h.compose("");
    // With an empty selection, copy shortcut is intentionally a no-op so it never clobbers clipboard.
    let empty_copy_out = h.shortcut(copy_shortcut);
    assert!(empty_copy_out.clipboard.is_none());
    // With an active selection, copy shortcut copies the selected text and clears selection.
    if let Some(term) = h.app.active_bottom_terminal_mut() {
        term.selection = Some(floatsuite_app::state::TerminalSelection {
            anchor: (0, 0),
            head: (0, 6),
            dragging: false,
        });
    }
    h.frame();
    let copy_out = h.shortcut(copy_shortcut);
    assert!(copy_out.clipboard.is_some());
    assert!(
        h.app
            .active_bottom_terminal()
            .is_some_and(|t| t.selection.is_none())
    );

    // Exit the shell process -> exited banner + "重启终端" button must appear.
    h.type_text("exit");
    h.key(Key::Enter);
    pump_until(&mut h, Duration::from_secs(10), |h| {
        h.find(Role::Button, "重启终端").is_some()
    });
    assert!(h.find(Role::Label, "已退出").is_some());
    assert!(h.find(Role::Label, "终端进程已退出").is_some());

    // Click "重启终端" -> spawns a fresh live shell session and hides exited banner.
    h.click(Role::Button, "重启终端");
    h.frame();
    assert!(h.find(Role::Button, "重启终端").is_none());
    assert!(
        h.app
            .active_bottom_terminal()
            .and_then(|t| t.session.as_ref())
            .is_some_and(|s| !s.is_exited())
    );
}

fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    fn adler32(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in data {
            a = (a + u32::from(byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }
    fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let stride = (width as usize) * 4;
    let mut raw = Vec::with_capacity((stride + 1) * (height as usize));
    for y in 0..height as usize {
        raw.push(0); // filter type 0 (None)
        raw.extend_from_slice(&rgba[y * stride..(y + 1) * stride]);
    }

    // Wrap raw scanlines in a valid zlib stream using uncompressed stored deflate blocks.
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut offset = 0usize;
    while offset < raw.len() {
        let end = (offset + 65535).min(raw.len());
        let len = (end - offset) as u16;
        let is_final = u8::from(end == raw.len());
        zlib.push(is_final);
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..end]);
        offset = end;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &zlib);
    push_chunk(&mut png, b"IEND", &[]);
    png
}

fn save_harness_png(h: &Harness<FloatSuiteApp>, path: &std::path::Path) {
    let snap = h.snapshot();
    let mut rgba = Vec::with_capacity(snap.pixels.len() * 4);
    for &p in &snap.pixels {
        rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 0xFF]);
    }
    let png = encode_png_rgba(snap.width, snap.height, &rgba);
    fs::write(path, png).expect("write png screenshot");
}

#[test]
fn sidebar_shows_expanded_dot_floatsuite_above_project_files_and_opens_history_flow() {
    use floatsuite_app::{ThemeMode, build_theme};

    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("src")).expect("create src");
    fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").expect("write main.rs");
    fs::write(dir.path().join("README.md"), "# Demo\n").expect("write readme");

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // Virtual global `~/.floatsuite` is mounted above project `.floatsuite` (which has `plugins`,
    // `repeater`, `history.flow`, and NO `config/` folder).
    assert!(h.find(Role::TreeItem, "~/.floatsuite").is_some());
    assert!(h.find(Role::TreeItem, ".floatsuite").is_some());
    assert!(h.find(Role::TreeItem, "config").is_none());
    assert!(h.find(Role::TreeItem, "plugins").is_some());
    assert!(h.find(Role::TreeItem, "proxy.toml").is_none());
    assert!(!tree_item_centers(&h, "requests").is_empty());
    assert!(!tree_item_centers(&h, "history.flow").is_empty());
    // Project files appear below the horizontal divider, with zero top-level `requests/` pollution.
    assert!(h.find(Role::TreeItem, "README.md").is_some());
    assert!(!dir.path().join("requests").exists());

    // Only right-clicking `.floatsuite/requests` offers `新建 Request (.http)`; ordinary folders
    // like `src` do not.
    h.secondary_click(Role::TreeItem, "src");
    assert!(
        h.find(Role::MenuItem, "新建 Request (.http)").is_none(),
        "ordinary folders must not expose 新建 Request (.http)"
    );
    h.key(cpui::Key::Escape);
    let rep_center = tree_item_centers(&h, "requests")[0];
    h.secondary_click_at(rep_center);
    h.click(Role::MenuItem, "新建 Request (.http)");
    h.key(cpui::Key::Enter);
    assert!(!dir.path().join("requests").exists());
    let created_count = fs::read_dir(dir.path().join(".floatsuite/requests"))
        .expect("read .floatsuite/requests")
        .count();
    assert_eq!(created_count, 1);

    // Clicking `history.flow` switches cleanly to the History tab instead of a binary editor.
    click_first_tree_item(&mut h, "history.flow");
    let active_kind = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind);
    assert_eq!(active_kind, Some(floatsuite_app::TabKind::History));
    assert!(h.app.files.is_empty());
}

#[test]
fn sidebar_context_menu_copy_rename_delete_drag_move_and_spring_motion() {
    use cpui::Key;
    use floatsuite_app::{ThemeMode, build_theme};

    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("scripts")).expect("create scripts");
    fs::write(dir.path().join("notes.md"), "hello floatsuite\n").expect("write notes.md");

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Right-click `notes.md` -> Duplicate (`创建副本`)
    h.secondary_click(Role::TreeItem, "notes.md");
    h.click(Role::MenuItem, "创建副本");
    assert!(dir.path().join("notes copy.md").is_file());
    assert!(h.find(Role::TreeItem, "notes copy.md").is_some());

    // 2) Right-click `notes.md` -> Copy -> right-click `scripts` -> Paste
    h.secondary_click(Role::TreeItem, "notes.md");
    h.click(Role::MenuItem, "复制");
    h.secondary_click(Role::TreeItem, "scripts");
    h.click(Role::MenuItem, "粘贴");
    assert!(dir.path().join("scripts/notes.md").is_file());

    // 3) Open `notes copy.md` tab, then right-click -> Rename to `guide.md` (tab title & path remap)
    h.click(Role::TreeItem, "notes copy.md");
    assert!(h.app.tabs.iter().any(|t| t.title == "notes copy.md"));
    h.secondary_click(Role::TreeItem, "notes copy.md");
    h.click(Role::MenuItem, "重命名");
    h.click(Role::TextInput, "侧栏名称输入");
    for _ in 0..16 {
        h.key(Key::Backspace);
    }
    h.type_text("guide.md");
    h.key(Key::Enter);
    assert!(dir.path().join("guide.md").is_file());
    assert!(!dir.path().join("notes copy.md").exists());
    assert!(h.app.tabs.iter().any(|t| t.title == "guide.md"));

    // 4) Drag `guide.md` onto `scripts` folder to move it (open tab path remaps automatically)
    let from = h.get(Role::TreeItem, "guide.md").center();
    let to = h.get(Role::TreeItem, "scripts").center();
    h.drag_at(from, to);
    assert!(dir.path().join("scripts/guide.md").is_file());
    assert!(!dir.path().join("guide.md").exists());
    assert!(
        h.app
            .files
            .values()
            .any(|f| f.path == dir.path().join("scripts/guide.md"))
    );

    // 5) Right-click `guide.md` -> Delete -> confirm alert dialog (also closes open tab)
    h.secondary_click(Role::TreeItem, "guide.md");
    h.click(Role::MenuItem, "删除");
    h.click(Role::Button, "删除");
    assert!(!dir.path().join("scripts/guide.md").exists());
    assert!(h.find(Role::TreeItem, "guide.md").is_none());
    assert!(!h.app.tabs.iter().any(|t| t.title == "guide.md"));

    // 6) Spring slide animation settles cleanly with motion enabled
    let mut h_anim = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light))
            .motion(true),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h_anim.click(Role::Button, "折叠侧栏");
    h_anim.advance(Duration::from_millis(60));
    h_anim.settle();
    assert!(!h_anim.app.sidebar_visible);
    assert!(h_anim.find(Role::Button, "展开侧栏").is_some());
    h_anim.click(Role::Button, "展开侧栏");
    h_anim.settle();
    assert!(h_anim.app.sidebar_visible);
    assert!(h_anim.find(Role::Button, "折叠侧栏").is_some());
}

#[test]
#[ignore]
fn capture_visual_screenshots() {
    use floatsuite_app::{RepeaterHistoryItem, ThemeMode, build_theme};
    use floatsuite_core::http_wire::{RawHttpResponse, RequestBody, TargetEndpoint};
    use floatsuite_proxy::InterceptedRequest;

    let out_dir = std::path::PathBuf::from(
        std::env::var("FLOATSUITE_CAPTURE_DIR").expect("FLOATSUITE_CAPTURE_DIR env var"),
    );
    fs::create_dir_all(&out_dir).expect("create capture dir");

    let dir = tempfile::tempdir().expect("temp workspace");
    let repeater_dir = dir.path().join(".floatsuite").join("requests");
    fs::create_dir_all(&repeater_dir).expect("create repeater dir");
    fs::write(
        repeater_dir.join("login.http"),
        "# @target https://api.example.com:443\n# @auto-content-length true\nPOST /v1/auth/login HTTP/1.1\nHost: api.example.com\nContent-Type: application/json\nUser-Agent: FloatSuite/0.1\n\n{\"email\":\"alice@example.com\",\"otp\":\"492018\"}\n",
    )
    .expect("write login.http");
    fs::write(
        repeater_dir.join("profile.http"),
        "# @target https://api.example.com:443\n# @auto-content-length true\nGET /v1/users/me HTTP/1.1\nHost: api.example.com\nAuthorization: Bearer tok_live_98a7c\n\n",
    )
    .expect("write profile.http");
    fs::write(dir.path().join("notes.md"), "# Audit Notes\n- Check CSRF token\n")
        .expect("write notes.md");
    fs::write(dir.path().join("poc.py"), "import requests\nprint('ok')\n")
        .expect("write poc.py");

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 0) Welcome / empty workspace screenshot (Light) matching Winc shortcut launcher
    {
        let h_welcome = Harness::with(
            Setup::new()
                .size(1280, 800)
                .theme(build_theme(ThemeMode::Light)),
            FloatSuiteApp::new_headless_for_test(None),
        );
        save_harness_png(&h_welcome, &out_dir.join("welcome_light.png"));
    }

    // 1) Empty History screenshot (Light)
    save_harness_png(&h, &out_dir.join("history_empty_light.png"));

    // Populate realistic History rows
    let store = h.app.backend.history_store().expect("history store");
    let entries = [
        ("POST", "/v1/auth/login", 200, "application/json", 42,
         r#"{"email":"alice@example.com","otp":"492018"}"#,
         r#"{"ok":true,"user":{"id":104,"role":"admin"},"token":"eyJhbGciOiJIUzI1NiJ9"}"#),
        ("GET", "/v1/users/me", 200, "application/json", 18, "",
         r#"{"id":104,"name":"Alice","plan":"enterprise"}"#),
        ("GET", "/v1/redirect/sso", 302, "text/html", 11, "", "<html>Redirecting...</html>"),
        ("DELETE", "/v1/sessions/99", 401, "application/json", 27, "",
         r#"{"error":"unauthorized","code":"TOKEN_EXPIRED"}"#),
        ("POST", "/v1/billing/webhook", 500, "application/json", 163,
         r#"{"event":"invoice.paid"}"#,
         r#"{"error":"upstream_timeout","retryable":true}"#),
    ];
    for (i, (method, path, status, mime, ms, req_b, resp_b)) in entries.iter().enumerate() {
        let req_raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n{req_b}",
            req_b.len()
        );
        let resp_raw = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n{resp_b}",
            resp_b.len()
        );
        store
            .insert(NewHistoryEntry {
                timestamp_ms: 1_700_000_000_000 + (i as i64) * 1000,
                scheme: "https".to_owned(),
                host: "api.example.com".to_owned(),
                port: 443,
                method: (*method).to_owned(),
                path: (*path).to_owned(),
                query: String::new(),
                status_code: *status,
                mime_type: (*mime).to_owned(),
                duration_ms: *ms,
                tls: true,
                edited: false,
                truncated: false,
                tags: Vec::new(),
                note: String::new(),
                request_raw: req_raw.into_bytes(),
                response_raw: resp_raw.into_bytes(),
                response_content_encoding: None,
            })
            .expect("insert history row");
    }

    h.app.refresh_history_query();
    h.app.backend.refresh_history_count();
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.rows.len() == 5
    });

    // Open stream.proxy tab (with 3 realistic queued intercepted requests matching Burp view)
    h.app.open_proxy_tab();
    h.app.proxy.running = true;
    h.app.proxy.bound_addr = Some("127.0.0.1:8080".to_owned());
    h.app.proxy.intercept_enabled = true;
    let intercept_wire_1 = b"POST /v1/orders HTTP/1.1\r\nHost: api.example.com\r\nAuthorization: Bearer tok_live_98a7c\r\nContent-Type: application/json\r\n\r\n{\"sku\":\"FS-PRO\",\"qty\":2}".to_vec();
    let intercept_wire_2 = b"GET /v1/users/me?expand=roles HTTP/1.1\r\nHost: api.example.com\r\nAuthorization: Bearer tok_live_98a7c\r\nAccept: application/json\r\n\r\n".to_vec();
    let intercept_wire_3 = b"DELETE /v1/sessions/99 HTTP/1.1\r\nHost: api.example.com\r\nAuthorization: Bearer tok_live_98a7c\r\n\r\n".to_vec();
    h.app.proxy.queue.push(InterceptedRequest {
        id: 1,
        direction: floatsuite_proxy::InterceptDirection::Request,
        received_at_ms: 1_700_039_880_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
        },
        head_text: "POST /v1/orders HTTP/1.1\nHost: api.example.com\nAuthorization: Bearer tok_live_98a7c\nContent-Type: application/json".to_owned(),
        body: RequestBody::Utf8("{\"sku\":\"FS-PRO\",\"qty\":2}".to_owned()),
        was_chunked: false,
        original_wire: intercept_wire_1,
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.proxy.queue.push(InterceptedRequest {
        id: 2,
        direction: floatsuite_proxy::InterceptDirection::Request,
        received_at_ms: 1_700_039_882_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
        },
        head_text: "GET /v1/users/me?expand=roles HTTP/1.1\nHost: api.example.com\nAuthorization: Bearer tok_live_98a7c\nAccept: application/json".to_owned(),
        body: RequestBody::Utf8(String::new()),
        was_chunked: false,
        original_wire: intercept_wire_2,
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.proxy.queue.push(InterceptedRequest {
        id: 3,
        direction: floatsuite_proxy::InterceptDirection::Request,
        received_at_ms: 1_700_039_885_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
        },
        head_text: "DELETE /v1/sessions/99 HTTP/1.1\nHost: api.example.com\nAuthorization: Bearer tok_live_98a7c".to_owned(),
        body: RequestBody::Utf8(String::new()),
        was_chunked: false,
        original_wire: intercept_wire_3,
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.sync_proxy_editor();

    h.app.open_repeater_file(repeater_dir.join("login.http"));
    let rep_id = *h.app.repeaters.keys().next().expect("rep id");
    if let Some(rep) = h.app.repeaters.get_mut(&rep_id) {
        rep.history.push(RepeaterHistoryItem {
            status_code: 200,
            duration_ms: 38,
            response_len: 184,
            raw_response: Some(RawHttpResponse {
                raw_head: b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Request-Id: req_94af2".to_vec(),
                body: br#"{"ok":true,"user":{"id":104,"name":"Alice","role":"admin"},"expires_in":3600}"#.to_vec(),
                status_code: 200,
                reason: "OK".to_owned(),
                content_type: Some("application/json".to_owned()),
                content_encoding: None,
                is_chunked: false,
                keep_alive: true,
                is_upgrade_101: false,
                truncated: false,
            }),
            error: None,
        });
        rep.history_index = Some(0);
        rep.sync_response_view();
    }

    // Activate History tab, select /v1/auth/login row, and open bottom Terminal drawer
    h.app.open_history_tab();
    h.frame();
    h.click(Role::Label, "/v1/auth/login");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.selected_detail.is_some()
    });
    h.click(Role::Button, "切换底部终端");
    if let Some(term) = h.app.active_bottom_terminal().and_then(|t| t.session.as_ref()) {
        let _ = term.write_bytes(
            b"printf '\\033[2J\\033[H\\033[32m$ curl -x http://127.0.0.1:8080 -k https://api.example.com/v1/auth/login\\033[0m\\nHTTP/1.1 200 OK\\n{\"ok\":true,\"user\":\"alice\"}\\n'\n",
        );
    }
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .active_bottom_terminal()
            .and_then(|t| t.session.as_ref())
            .is_some_and(|s| {
                let text = s.plain_text();
                text.contains("HTTP/1.1 200 OK") && !text.contains("printf")
            })
    });
    h.frame();

    // 2) History + Bottom Terminal (Light)
    save_harness_png(&h, &out_dir.join("history_terminal_light.png"));

    // 3) Repeater (Light)
    h.click(Role::Button, "login.http");
    h.frame();
    save_harness_png(&h, &out_dir.join("repeater_light.png"));

    // 3.5) Visual TOML Editor + Source Code Editor + Burp-style stream.proxy (Light)
    h.click(Role::Button, "切换底部终端");
    h.click(Role::Button, "stream.proxy •3");
    h.frame();
    save_harness_png(&h, &out_dir.join("proxy_stream_light.png"));

    h.app.tree_expanded.insert(h.app.global_dir.root.clone());
    h.app.tree_expanded.insert(h.app.global_dir.config_dir());
    h.frame();
    h.click(Role::TreeItem, "proxy.toml");
    h.frame();
    save_harness_png(&h, &out_dir.join("toml_visual_light.png"));

    h.click(Role::Button, "TOML 源码模式");
    h.frame();
    // Place caret on line 2 so current-line highlight + active gutter number + Ln:Col are visible
    h.click(Role::MultilineTextInput, "文件内容 proxy.toml");
    h.key(Key::Up);
    h.frame();
    save_harness_png(&h, &out_dir.join("code_editor_light.png"));
    h.click(Role::Button, "切换底部终端");
    h.frame();

    // Switch to Dark Theme (settle cpui's theme cross-fade animation after prior paint)
    h.click(Role::Button, "切换主题");
    h.advance(Duration::from_millis(400));
    h.frame();
    assert!(h.ctx.theme().is_dark(), "theme toggle must switch to dark theme");

    // 4) Proxy Intercept (Dark)
    h.click(Role::Button, "stream.proxy •3");
    h.frame();
    save_harness_png(&h, &out_dir.join("proxy_dark.png"));

    // 5) History + Bottom Terminal (Dark)
    h.click(Role::Button, "history.flow");
    h.frame();
    save_harness_png(&h, &out_dir.join("history_terminal_dark.png"));

    // 6) Repeater (Dark)
    h.click(Role::Button, "login.http");
    h.frame();
    save_harness_png(&h, &out_dir.join("repeater_dark.png"));

    // 7) Code Editor (Dark)
    h.click(Role::Button, "切换底部终端");
    h.click(Role::Button, "proxy.toml");
    h.frame();
    save_harness_png(&h, &out_dir.join("code_editor_dark.png"));
}

#[test]
fn plugins_tab_creates_template_toggles_and_reloads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::default().size(1280.0, 820.0),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.plugins.last_reload_summary.is_some()
    });
    h.frame();

    // Open Plugins tab by clicking the `.floatsuite/plugins` directory in the file tree.
    h.app.open_plugins_tab();
    h.frame();
    assert!(
        h.app
            .tabs
            .iter()
            .any(|t| t.kind == floatsuite_app::state::TabKind::Plugins)
    );

    // Create built-in template from toolbar "新建插件模板" dropdown
    h.click(Role::Button, "新建插件模板");
    h.frame();
    h.click(Role::MenuItem, "Codec 编解码 (codec.plugin)");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.plugins.list.iter().any(|p| p.manifest.id == "codec")
    });
    assert!(dir.path().join(".floatsuite/plugins/codec.plugin").is_dir());
    assert!(
        dir.path()
            .join(".floatsuite/plugins/codec.plugin/package.json")
            .is_file()
    );
    assert!(
        dir.path()
            .join(".floatsuite/plugins/codec.plugin/index.js")
            .is_file()
    );
    assert!(
        dir.path()
            .join(".floatsuite/plugins/codec.plugin/lib/codec.js")
            .is_file()
    );

    // Switch back to Plugins tab and disable codec via its Switch
    h.click(Role::Button, "Plugins");
    h.frame();
    h.click(Role::Switch, "启用插件 codec");
    h.frame();
    let codec_plugin = h
        .app
        .plugins
        .list
        .iter()
        .find(|p| p.manifest.id == "codec")
        .expect("codec present");
    assert!(!codec_plugin.enabled);
    let cfg_toml =
        std::fs::read_to_string(h.app.global_dir.plugins_config_path()).expect("read plugins config");
    assert!(cfg_toml.contains("codec"));

    // Delete a global built-in plugin and verify "恢复出厂插件" restores it cleanly
    let global_codec = h.app.global_dir.plugins_dir().join("codec.plugin");
    std::fs::remove_dir_all(&global_codec).expect("delete global codec.plugin");
    assert!(!global_codec.exists());
    h.click(Role::Button, "恢复出厂插件");
    h.frame();
    assert!(
        global_codec.join("lib/codec.js").is_file(),
        "恢复出厂插件 must restore deleted global built-in plugin"
    );

    // Write a broken syntax `.plugin/` bundle and click reload -> error surfaced without breaking valid plugin
    let broken_bundle = dir.path().join(".floatsuite/plugins/broken.plugin");
    std::fs::create_dir_all(&broken_bundle).expect("broken bundle dir");
    std::fs::write(
        broken_bundle.join("index.js"),
        "export const manifest = {{{ INVALID",
    )
    .expect("write broken plugin");
    h.click(Role::Button, "重新加载");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "broken")
    });
    h.frame();
    assert!(h.app.plugins.list.iter().any(|p| {
        p.manifest.id == "broken"
            && matches!(p.status, floatsuite_plugin::PluginStatus::Error(_))
    }));
    assert!(h.app.plugins.list.iter().any(|p| {
        p.manifest.id == "codec"
            && matches!(p.status, floatsuite_plugin::PluginStatus::Loaded)
    }));
}

#[test]
fn history_and_repeater_right_click_plugin_actions_execute_and_apply_effects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let demo_bundle = dir.path().join(".floatsuite/plugins/demo-actions.plugin");
    std::fs::create_dir_all(&demo_bundle).expect("demo bundle dir");
    std::fs::write(
        demo_bundle.join("index.js"),
        r#"
        export const manifest = {
            id: "demo-actions",
            name: "Demo Actions",
            actions: [
                { id: "decode_open", title: "Base64 解码打开", targets: ["history"] },
                { id: "sign_here", title: "一键加签", targets: ["repeater"] },
            ],
        };
        export function onAction(actionId, ctx) {
            if (actionId === "decode_open") {
                const decoded = fs.encoding.utf8Decode(fs.encoding.base64Decode(ctx.request.body.trim()));
                return {
                    openRepeater: {
                        scheme: ctx.request.scheme,
                        host: ctx.request.host,
                        port: ctx.request.port,
                        method: ctx.request.method,
                        path: ctx.request.path,
                        headers: ctx.request.headers,
                        body: decoded,
                        name: "from-plugin",
                    },
                    notify: "decoded-ok",
                };
            }
            if (actionId === "sign_here") {
                const sig = fs.crypto.sha256(ctx.request.body);
                return {
                    replaceRepeater: {
                        headers: { "X-Plugin-Sha": sig },
                    },
                    notify: "signed-ok",
                };
            }
        }
        "#,
    )
    .expect("write plugin");

    let mut h = Harness::with(
        Setup::default().size(1280.0, 820.0),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "demo-actions")
    });

    let store = h.app.backend.history_store().expect("store");
    let row_id = store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_050_000,
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
            method: "POST".to_owned(),
            path: "/v1/secret".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "text/plain".to_owned(),
            duration_ms: 12,
            tls: true,
            edited: false,
            truncated: false,
            tags: vec!["aws-key".to_owned()],
            note: "tagged by scanner".to_owned(),
            request_raw: b"POST /v1/secret HTTP/1.1\r\nHost: api.example.com\r\nContent-Length: 20\r\n\r\nSGVsbG8gUGx1Z2luIQ=="
                .to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            response_content_encoding: None,
        })
        .expect("insert history row")
        .id;

    h.app.refresh_history_query();
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.history.rows.len() == 1
    });
    h.frame();

    // Right-click the History row: dense host menu folds plugin actions under `插件 ▸`.
    h.secondary_click(Role::Label, "/v1/secret");
    h.frame();
    h.click(Role::MenuItem, "插件");
    h.frame();
    h.click(Role::MenuItem, "Demo Actions · Base64 解码打开");

    pump_until(&mut h, Duration::from_secs(5), |h| {
        !h.app.repeaters.is_empty()
    });
    h.frame();
    assert_eq!(h.app.status_message.as_deref(), Some("decoded-ok"));
    assert_eq!(row_id, h.app.history.rows[0].id);

    let rep_id = h.app.active_tab_id.expect("active repeater tab");
    {
        let rep = h.app.repeaters.get(&rep_id).expect("repeater exists");
        assert!(rep.raw_editor.contains("Hello Plugin!"));
    }

    // Invoke Repeater plugin action from toolbar dropdown (debug pane omits outer `插件 ▸` wrapper).
    h.click(Role::Button, "Request 插件动作");
    h.frame();
    h.click(Role::MenuItem, "Demo Actions · 一键加签");

    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.status_message.as_deref() == Some("signed-ok")
    });
    h.frame();
    let rep = h.app.repeaters.get(&rep_id).expect("repeater exists");
    assert!(rep.head_text.contains("X-Plugin-Sha:"));
    assert!(rep.dirty);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn frameless_window_controls_drive_minimize_maximize_restore_and_close() {
    // 1) Welcome shell (no workspace) renders frameless window controls at top-right.
    let mut welcome = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(None),
    );
    assert!(welcome.find(Role::Button, "最小化窗口").is_some());
    assert!(welcome.find(Role::Button, "最大化窗口").is_some());
    assert!(welcome.find(Role::Button, "关闭窗口").is_some());

    let out = welcome.click(Role::Button, "最小化窗口");
    assert!(out.minimize_window);

    let out = welcome.click(Role::Button, "最大化窗口");
    assert_eq!(out.window_maximized, Some(true));

    welcome.ctx.set_window_maximized(true);
    welcome.frame();
    assert!(welcome.find(Role::Button, "还原窗口").is_some());
    let out = welcome.click(Role::Button, "还原窗口");
    assert_eq!(out.window_maximized, Some(false));

    let out = welcome.click(Role::Button, "关闭窗口");
    assert!(out.request_close);

    // 2) Open workspace tab bar also renders frameless window controls at top-right.
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut ws = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    assert!(ws.find(Role::Button, "最小化窗口").is_some());
    assert!(ws.find(Role::Button, "最大化窗口").is_some());
    assert!(ws.find(Role::Button, "关闭窗口").is_some());

    let out = ws.click(Role::Button, "最大化窗口");
    assert_eq!(out.window_maximized, Some(true));

    let out = ws.click(Role::Button, "关闭窗口");
    assert!(out.request_close);
}

#[test]
fn sidebar_collapse_and_expand_animate_smoothly_on_welcome_and_workspace() {
    // 1) Welcome shell (no workspace) animates sidebar collapse & expand when motion is enabled,
    //    while the pinned top-left sidebar toggle icon stays stationary at the exact same `(x, y)`.
    let mut welcome = Harness::with(
        Setup::new().size(1280, 800).motion(true),
        FloatSuiteApp::new_headless_for_test(None),
    );
    let toggle_open_rect = welcome.get(Role::Button, "折叠侧栏").rect();
    let files_open_x = welcome.get(Role::Button, "文件树模式").rect().x;

    // Trigger collapse via shortcut; mid-animation the sidebar card slides left while the toggle
    // icon stays pinned in place and switches cleanly to "展开侧栏".
    welcome.shortcut(Shortcut::parse("mod-b").expect("parse mod-b"));
    assert!(!welcome.app.sidebar_visible);
    welcome.advance(Duration::from_millis(80));
    let mid_files = welcome.find(Role::Button, "文件树模式");
    assert!(
        mid_files.is_some_and(|el| el.rect().x < files_open_x),
        "welcome sidebar should slide left mid-animation rather than snap immediately"
    );
    let mid_toggle = welcome.get(Role::Button, "展开侧栏").rect();
    assert!((mid_toggle.x - toggle_open_rect.x).abs() < 1.0);

    // After full 200ms duration, sidebar finishes sliding out and disappears.
    welcome.advance(Duration::from_millis(200));
    assert!(welcome.find(Role::Button, "文件树模式").is_none());
    assert!(welcome.find(Role::Button, "展开侧栏").is_some());

    // Expand back and verify smooth slide-in.
    welcome.click(Role::Button, "展开侧栏");
    assert!(welcome.app.sidebar_visible);
    welcome.advance(Duration::from_millis(80));
    let expanding = welcome.find(Role::Button, "文件树模式");
    assert!(
        expanding.is_some_and(|el| el.rect().x < files_open_x),
        "welcome sidebar should slide in progressively"
    );
    welcome.advance(Duration::from_millis(200));
    let settled_x = welcome.get(Role::Button, "文件树模式").rect().x;
    assert!((settled_x - files_open_x).abs() < 1.5);

    // 2) Open workspace also slides sidebar smoothly to the left (without squishing or jumping toggle).
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut ws = Harness::with(
        Setup::new().size(1280, 800).motion(true),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    let ws_files_x = ws.get(Role::Button, "文件树模式").rect().x;
    ws.click(Role::Button, "折叠侧栏");
    assert!(!ws.app.sidebar_visible);
    ws.advance(Duration::from_millis(80));
    let ws_mid = ws.find(Role::Button, "文件树模式");
    assert!(
        ws_mid.is_some_and(|el| el.rect().x < ws_files_x),
        "workspace sidebar should slide left during 200ms collapse"
    );
    ws.advance(Duration::from_millis(200));
    assert!(ws.find(Role::Button, "文件树模式").is_none());
}

#[test]
fn winc_keymap_presets_tab_switching_and_terminal_focus_arbitration() {
    let dir = tempfile::tempdir().expect("create temp workspace");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    assert_eq!(h.app.keymap_preset, KeymapPreset::VsCode);

    // Default VS Code preset: open extra tabs and switch via Ctrl+Tab / Ctrl+Shift+Tab / Alt+1..9.
    h.app.open_proxy_tab();
    h.app.new_repeater_tab();
    h.frame();
    assert_eq!(h.app.tabs.len(), 3);
    let first_id = h.app.tabs[0].id;
    let second_id = h.app.tabs[1].id;
    let third_id = h.app.tabs[2].id;
    assert_eq!(h.app.active_tab_id, Some(third_id));

    // Ctrl+Tab wraps to first tab, Ctrl+Shift+Tab returns to third tab.
    h.shortcut(Shortcut::parse("ctrl-tab").expect("parse ctrl-tab"));
    assert_eq!(h.app.active_tab_id, Some(first_id));
    h.shortcut(Shortcut::parse("ctrl-shift-tab").expect("parse ctrl-shift-tab"));
    assert_eq!(h.app.active_tab_id, Some(third_id));

    // FocusTab2 (`alt-2` on PC, `ctrl-2` on macOS) activates second tab.
    let focus_2 = if cfg!(target_os = "macos") {
        "ctrl-2"
    } else {
        "alt-2"
    };
    h.shortcut(Shortcut::parse(focus_2).expect("parse focus_2"));
    assert_eq!(h.app.active_tab_id, Some(second_id));

    // Mod+Shift+F switches sidebar to Search; Mod+Shift+E switches back to Files.
    h.shortcut(Shortcut::parse("mod-shift-f").expect("parse mod-shift-f"));
    assert_eq!(h.app.sidebar_mode, SidebarMode::Search);
    h.shortcut(Shortcut::parse("mod-shift-e").expect("parse mod-shift-e"));
    assert_eq!(h.app.sidebar_mode, SidebarMode::Files);

    // Mod+J toggles bottom terminal drawer (matching Winc ToggleTerminalPanel).
    h.shortcut(Shortcut::parse("mod-j").expect("parse mod-j"));
    assert!(h.app.bottom_terminal_open);

    // Terminal focus arbitration on Windows/Linux: Ctrl+W yields to shell (does not close active
    // Repeater tab), while Ctrl+Shift+W closes the bottom terminal drawer.
    h.app.activate_tab(third_id);
    h.frame();
    h.click(Role::Document, "终端画布");
    assert!(h.app.terminal_focused);
    #[cfg(not(target_os = "macos"))]
    {
        h.shortcut(Shortcut::parse("ctrl-w").expect("parse ctrl-w"));
        assert_eq!(h.app.tabs.len(), 3, "Ctrl+W in focused terminal must not close active tab");
        h.shortcut(Shortcut::parse("ctrl-shift-w").expect("parse ctrl-shift-w"));
        assert!(
            !h.app.bottom_terminal_open,
            "Ctrl+Shift+W in focused terminal must close bottom drawer"
        );
    }
    #[cfg(target_os = "macos")]
    {
        h.shortcut(Shortcut::parse("ctrl-`").expect("parse ctrl-`"));
        assert!(!h.app.bottom_terminal_open);
    }

    // Switch keymap preset to IntelliJ IDEA (Winc default) and verify persistence + new bindings.
    h.app.set_keymap_preset(KeymapPreset::Idea);
    h.frame();
    let cfg = fs::read_to_string(h.app.global_dir.workbench_config_path())
        .expect("read workbench.toml");
    assert!(cfg.contains("keymap_preset = \"idea\""));

    // In IDEA preset, Mod+Shift+F12 toggles sidebar and Alt+F12 toggles bottom terminal.
    assert!(h.app.sidebar_visible);
    h.shortcut(Shortcut::parse("mod-shift-f12").expect("parse mod-shift-f12"));
    assert!(!h.app.sidebar_visible);
    h.shortcut(Shortcut::parse("alt-f12").expect("parse alt-f12"));
    assert!(h.app.bottom_terminal_open);
}

#[test]
fn winc_welcome_actions_work_without_folder_and_open_folder_dialog_roundtrips() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(None),
    );

    // 1) Winc-style no-folder sidebar + Welcome page actions
    assert!(h.find(Role::Button, "侧栏打开目录").is_some());
    assert!(h.find(Role::Button, "打开文件夹").is_some());

    // Clicking "新建 Request" works immediately even with no folder open (matching Winc).
    h.click(Role::Button, "新建 Request");
    assert!(h.app.workspace.is_none());
    assert_eq!(h.app.tabs.len(), 1);
    assert!(h.find(Role::Button, "发送").is_some());

    // Closing the only tab returns cleanly to the Winc Welcome view.
    let rep_tab_id = h.app.tabs[0].id;
    h.app.close_tab(rep_tab_id);
    h.frame();
    assert!(h.find(Role::Button, "打开文件夹").is_some());

    // 2) Clicking "打开文件夹" emits an OpenFolder dialog request; returning a path opens it.
    let out = h.click(Role::Button, "打开文件夹");
    let (dialog_id, dialog) = out.file_dialog.expect("expected OpenFolder file dialog request");
    assert_eq!(dialog.kind, cpui::FileDialogKind::OpenFolder);

    // Unavailable dialog reports a user-visible fallback status message instead of silent no-op.
    h.ctx.input.file_dialog_unavailable = Some(dialog_id);
    h.frame();
    assert!(
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("无法打开系统文件对话框"))
    );

    // Returning a chosen directory opens the workspace.
    h.ctx.input.file_dialog = Some((dialog_id, vec![dir.path().to_path_buf()]));
    h.frame();
    assert_eq!(
        h.app.workspace.as_ref().map(|w| w.root.as_path()),
        Some(dir.path())
    );
}

#[test]
fn file_first_double_click_open_closable_history_flow_and_all_tabs_pin_rename() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    fs::write(
        dir.path().join("probe.http"),
        "# @target https://api.example.com:443\n# @auto-content-length true\nGET /ping HTTP/1.1\nHost: api.example.com\n\n",
    )
    .expect("write root probe.http");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Initial `history.flow` tab can be closed directly via its close button.
    assert!(h.find(Role::Button, "history.flow").is_some());
    assert!(h.find(Role::Button, "关闭标签页 history.flow").is_some());
    h.click(Role::Button, "关闭标签页 history.flow");
    assert!(h.app.tabs.is_empty());

    // 2) Clicking `history.flow` or root `probe.http` opens them immediately with their
    //    file-type-specific interactive views (matching Winc).
    click_first_tree_item(&mut h, "history.flow");
    assert_eq!(h.app.tabs.len(), 1);
    assert_eq!(h.app.tabs[0].kind, TabKind::History);
    assert_eq!(h.app.tabs[0].title, "history.flow");

    h.click(Role::TreeItem, "probe.http");
    assert_eq!(h.app.tabs.len(), 2);
    assert!(
        h.find(Role::Button, "发送").is_some(),
        "any .http file anywhere in workspace must render as interactive Repeater"
    );

    // Circular close button is 18×18 centered inside the 28pt tab pill.
    let close_rect = h.get(Role::Button, "关闭标签页 probe.http").rect();
    assert!((close_rect.w - 18.0).abs() < 0.5 && (close_rect.h - 18.0).abs() < 0.5);

    // 3) Right-click `probe.http` tab -> Pin moves it to the left and protects it from closing.
    h.secondary_click(Role::Button, "probe.http");
    h.click(Role::MenuItem, "固定标签页");
    assert_eq!(h.app.tabs[0].title, "probe.http");
    assert!(h.app.tabs[0].pinned);
    assert!(h.find(Role::Button, "取消固定标签页 probe.http").is_some());
    assert!(h.find(Role::Button, "关闭标签页 probe.http").is_none());

    // Mod+W must not close a pinned tab.
    h.shortcut(Shortcut::command('w'));
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.tabs[0].title, "probe.http");

    // 4) Right-click `history.flow` tab -> Rename updates the tab title via dialog.
    h.secondary_click(Role::Button, "history.flow");
    h.click(Role::MenuItem, "重命名标签页");
    h.click(Role::TextInput, "标签页名称输入");
    h.shortcut(Shortcut::command('a'));
    h.type_text("主站流量");
    h.key(Key::Enter);
    assert!(h.app.tabs.iter().any(|t| t.title == "主站流量"));
    assert!(h.find(Role::Button, "主站流量").is_some());

    // 5) Unpinning `probe.http` restores its close button and lets it close cleanly.
    h.click(Role::Button, "取消固定标签页 probe.http");
    assert!(!h.app.tabs[0].pinned);
    h.click(Role::Button, "关闭标签页 probe.http");
    assert_eq!(h.app.tabs.len(), 1);
    assert_eq!(h.app.tabs[0].title, "主站流量");
}

#[test]
fn sidebar_splitter_matches_winc_drag_double_click_reset_and_drag_collapse() {
    use cpui::CursorIcon;
    use floatsuite_app::state::DEFAULT_SIDEBAR_WIDTH;

    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Hovering the 6px splitter gap shows horizontal resize cursor.
    let splitter = h.get(Role::Splitter, "侧栏宽度分隔条");
    let rect = splitter.rect();
    let start = splitter.center();
    assert!((rect.w - 6.0).abs() < 0.5, "expected 6px Winc island gap, got {}", rect.w);
    let hover_out = h.move_to(start);
    assert_eq!(hover_out.cursor, CursorIcon::ResizeHorizontal);

    // 2) Dragging right widens past 380px dynamically (preserving >=320px right pane).
    h.drag_at(start, (start.0 + 220.0, start.1));
    assert!(
        (h.app.sidebar_width - (DEFAULT_SIDEBAR_WIDTH + 220.0)).abs() <= 1.0,
        "expected widened sidebar (~{}), got {}",
        DEFAULT_SIDEBAR_WIDTH + 220.0,
        h.app.sidebar_width
    );

    // 3) Double-clicking the splitter resets width back to DEFAULT_SIDEBAR_WIDTH.
    h.double_click(Role::Splitter, "侧栏宽度分隔条");
    assert_eq!(h.app.sidebar_width, DEFAULT_SIDEBAR_WIDTH);

    // 4) Dragging left below min_w / 2 auto-collapses while preserving pre-drag width,
    //    and dragging back right in the same unbroken drag reopens it.
    let start2 = h.get(Role::Splitter, "侧栏宽度分隔条").center();
    let pre_drag_w = h.app.sidebar_width;
    h.press_at(start2);
    let collapse_out = h.move_to((20.0, start2.1));
    assert_eq!(collapse_out.cursor, CursorIcon::ResizeHorizontal);
    assert!(!h.app.sidebar_visible, "dragging past min/2 must auto-collapse sidebar");
    assert_eq!(
        h.app.sidebar_width, pre_drag_w,
        "auto-collapse must restore pre-drag width for later reopen"
    );

    // Dragging back right past min/2 in the same hold reopens smoothly.
    h.move_to((start2.0 + 40.0, start2.1));
    assert!(h.app.sidebar_visible, "dragging back past min/2 must reopen sidebar");
    assert!((h.app.sidebar_width - (pre_drag_w + 40.0)).abs() <= 1.0);
    h.release_at((start2.0 + 40.0, start2.1));
    assert!(h.app.sidebar_drag.is_none());

    // 5) Dragging to collapse and releasing leaves sidebar collapsed with pre-drag width preserved.
    let start3 = h.get(Role::Splitter, "侧栏宽度分隔条").center();
    let pre_drag_w3 = h.app.sidebar_width;
    h.drag_at(start3, (10.0, start3.1));
    assert!(!h.app.sidebar_visible);
    assert_eq!(h.app.sidebar_width, pre_drag_w3);
    assert!(h.app.sidebar_drag.is_none());
}

#[test]
fn sidebar_single_click_expands_folder_shift_multi_select_and_config_hot_reload() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    fs::write(dir.path().join("alpha.txt"), "a").expect("write alpha");
    fs::write(dir.path().join("beta.txt"), "b").expect("write beta");
    fs::write(dir.path().join("gamma.txt"), "c").expect("write gamma");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Clicking `.floatsuite` folder row body collapses it; clicking again expands it.
    assert!(h.find(Role::TreeItem, "plugins").is_some());
    h.click(Role::TreeItem, ".floatsuite");
    assert!(
        h.find(Role::TreeItem, "plugins").is_none(),
        "single-clicking folder row body must collapse it"
    );
    h.click(Role::TreeItem, ".floatsuite");
    assert!(
        h.find(Role::TreeItem, "plugins").is_some(),
        "single-clicking collapsed folder row body must expand it"
    );

    // 2) Shift-clicking selects a range of multiple files in the sidebar tree without opening
    //    gamma.txt, and right-click Delete removes the entire selected batch.
    h.click(Role::TreeItem, "alpha.txt");
    assert_eq!(h.app.tree_selection.len(), 1);
    h.hold_shift(true);
    h.click(Role::TreeItem, "gamma.txt");
    h.hold_shift(false);
    assert_eq!(
        h.app.tree_selection.len(),
        3,
        "Shift-click must select alpha.txt, beta.txt, and gamma.txt"
    );
    assert!(
        h.find(Role::MultilineTextInput, "文件内容 gamma.txt").is_none(),
        "Shift-click must not open the range-end file"
    );
    h.secondary_click(Role::TreeItem, "beta.txt");
    h.click(Role::MenuItem, "删除 (3 项)");
    h.click(Role::Button, "删除");
    assert!(!dir.path().join("alpha.txt").exists());
    assert!(!dir.path().join("beta.txt").exists());
    assert!(!dir.path().join("gamma.txt").exists());

    // Activate history.flow tab before testing History table Shift multi-select.
    h.click(Role::Button, "history.flow");

    // 3) Shift-clicking in History table selects multiple rows and supports batch delete.
    let store = h.app.backend.history_store().expect("history store");
    for (idx, path) in ["/one", "/two", "/three"].iter().enumerate() {
        store
            .insert(NewHistoryEntry {
                timestamp_ms: 1_700_000_000_000 + (idx as i64) * 1000,
                scheme: "https".to_owned(),
                host: "api.example.com".to_owned(),
                port: 443,
                method: "GET".to_owned(),
                path: (*path).to_owned(),
                query: String::new(),
                status_code: 200,
                mime_type: "application/json".to_owned(),
                duration_ms: 10,
                tls: true,
                edited: false,
                truncated: false,
                tags: Vec::new(),
                note: String::new(),
                request_raw: format!("GET {path} HTTP/1.1\r\nHost: api.example.com\r\n\r\n").into_bytes(),
                response_raw: b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
                response_content_encoding: None,
            })
            .expect("insert history row");
    }
    h.app.refresh_history_query();
    h.app.backend.refresh_history_count();
    pump_until(&mut h, Duration::from_secs(3), |h| h.app.history.rows.len() == 3);
    h.frame();
    h.click(Role::Label, "/three");
    h.hold_shift(true);
    h.click(Role::Label, "/two");
    h.hold_shift(false);
    assert_eq!(h.app.history.selected_ids.len(), 2);
    h.secondary_click(Role::Label, "/two");
    h.click(Role::MenuItem, "删除 (2 条)");
    assert_eq!(h.app.history.rows.len(), 1);
    assert_eq!(h.app.history.rows[0].path, "/one");

    // 4) In-app edit & save of `~/.floatsuite/config/proxy.toml` (via Source mode) hot-reloads proxy settings live.
    h.app.tree_expanded.insert(h.app.global_dir.root.clone());
    h.app.tree_expanded.insert(h.app.global_dir.config_dir());
    h.frame();
    h.click(Role::TreeItem, "proxy.toml");
    h.click(Role::Button, "TOML 源码模式");
    assert!(h.find(Role::MultilineTextInput, "文件内容 proxy.toml").is_some());
    replace_multiline_text(
        &mut h,
        "文件内容 proxy.toml",
        &[
            "listen_addr = \"127.0.0.1:9595\"",
            "intercept_on_start = true",
            "strict_upstream_tls = true",
        ],
    );
    h.shortcut(Shortcut::command('s'));
    assert_eq!(h.app.proxy.listen_addr_input, "127.0.0.1:9595");
    assert!(h.app.proxy.intercept_enabled);
    assert!(h.app.proxy.strict_upstream_tls);

    // 5) External edit to `~/.floatsuite/config/workbench.toml` hot-reloads automatically on focus gain.
    fs::write(
        h.app.global_dir.workbench_config_path(),
        "keymap_preset = \"idea\"\n",
    )
    .expect("externally edit workbench.toml");
    h.app.plugins.was_window_focused = false;
    h.frame();
    assert_eq!(h.app.keymap_preset, KeymapPreset::Idea);
}

#[test]
fn winc_floating_terminal_panel_multi_tab_maximize_promote_splitter_and_selection() {
    use cpui::CursorIcon;
    use floatsuite_app::state::DEFAULT_BOTTOM_TERMINAL_HEIGHT;

    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Open floating bottom terminal panel and verify multi-tab session management.
    h.click(Role::Button, "切换底部终端");
    assert!(h.app.bottom_terminal_open);
    assert_eq!(h.app.bottom_terminals.len(), 1);
    h.click(Role::Button, "新建底部终端");
    assert_eq!(h.app.bottom_terminals.len(), 2);
    assert_eq!(h.app.active_bottom_terminal, 1);

    // 2) Clean 6px horizontal divider resizes terminal height and double-click resets it.
    let split = h.get(Role::Splitter, "终端高度分隔条");
    let s_rect = split.rect();
    let s_start = split.center();
    assert!((s_rect.h - 6.0).abs() < 0.5);
    assert_eq!(h.move_to(s_start).cursor, CursorIcon::ResizeVertical);
    h.drag_at(s_start, (s_start.0, s_start.1 - 80.0));
    assert!((h.app.bottom_terminal_height - (DEFAULT_BOTTOM_TERMINAL_HEIGHT + 80.0)).abs() <= 1.0);
    h.double_click(Role::Splitter, "终端高度分隔条");
    assert_eq!(h.app.bottom_terminal_height, DEFAULT_BOTTOM_TERMINAL_HEIGHT);

    // 3) Maximize & restore toggle expands terminal card over main pane cleanly.
    h.click(Role::Button, "最大化终端面板");
    assert!(h.app.bottom_terminal_maximized);
    assert!(h.find(Role::Button, "history.flow").is_none());
    h.click(Role::Button, "还原终端面板");
    assert!(!h.app.bottom_terminal_maximized);
    assert!(h.find(Role::Button, "history.flow").is_some());

    // 4) Hover terminal canvas shows I-beam cursor; Select All + Copy copies text cleanly.
    let canvas_center = h.get(Role::Document, "终端画布").center();
    assert_eq!(h.move_to(canvas_center).cursor, CursorIcon::Text);
    h.click(Role::Document, "终端画布");
    let sel_all = if cfg!(target_os = "macos") {
        Shortcut::command('a')
    } else {
        Shortcut::parse("ctrl-shift-a").expect("ctrl-shift-a")
    };
    let copy_key = if cfg!(target_os = "macos") {
        Shortcut::command('c')
    } else {
        Shortcut::parse("ctrl-shift-c").expect("ctrl-shift-c")
    };
    h.shortcut(sel_all);
    assert!(
        h.app
            .active_bottom_terminal()
            .and_then(|t| t.selection)
            .is_some_and(|s| !s.is_empty())
    );
    let copy_out = h.shortcut(copy_key);
    assert!(copy_out.clipboard.is_some());

    // 5) Promote bottom terminal to main tab bar, then demote back to bottom panel.
    h.click(Role::Button, "移至主标签页");
    assert_eq!(h.app.bottom_terminals.len(), 1);
    let term_tab = h
        .app
        .tabs
        .iter()
        .find(|t| matches!(t.kind, TabKind::Terminal(_)))
        .expect("promoted terminal tab")
        .title
        .clone();
    h.secondary_click(Role::Button, &term_tab);
    h.click(Role::MenuItem, "移至底部面板");
    assert_eq!(h.app.bottom_terminals.len(), 2);
    assert!(!h.app.tabs.iter().any(|t| matches!(t.kind, TabKind::Terminal(_))));
}

#[test]
fn winc_code_editor_editing_auto_indent_tab_undo_redo_and_status_bar() {
    use cpui::CursorIcon;

    let dir = tempfile::tempdir().expect("create temp workspace");
    fs::write(
        dir.path().join(".mise.toml"),
        "[tools]\nrust = \"1.97.1\"\n",
    )
    .expect("write .mise.toml");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Single-click opens `.mise.toml`; switching to Source mode exposes frameless Winc code editor.
    h.click(Role::TreeItem, ".mise.toml");
    h.click(Role::Button, "TOML 源码模式");
    let editor = h.get(Role::MultilineTextInput, "文件内容 .mise.toml");
    let rect = editor.rect();
    assert!(h.find(Role::Label, "TOML").is_some());
    assert!(h.find(Role::Label, "UTF-8").is_some());
    assert!(h.find(Role::Label, "空格: 2").is_some());
    assert!(h.find(Role::Label, "LF").is_some());

    // Hovering editor text area shows I-beam cursor; hovering gutter shows default pointer.
    assert_eq!(
        h.move_to((rect.x + rect.w * 0.5, rect.y + 40.0)).cursor,
        CursorIcon::Text
    );
    assert_eq!(
        h.move_to((rect.x + 12.0, rect.y + 40.0)).cursor,
        CursorIcon::Default
    );

    // 2) Focus editor, navigate to EOF, indent with Tab, type, Enter auto-indents, then Shift+Tab outdents.
    h.click(Role::MultilineTextInput, "文件内容 .mise.toml");
    h.key(Key::Tab);
    h.type_text("node = \"22\"");
    h.key(Key::Enter);
    h.type_text("go = \"1.24\"");

    let fid = match h
        .app
        .tabs
        .iter()
        .find(|t| t.title == ".mise.toml")
        .expect(".mise.toml tab")
        .kind
    {
        TabKind::File(id) => id,
        _ => panic!("expected file tab"),
    };
    assert_eq!(
        h.app.files.get(&fid).expect("file").content,
        "[tools]\nrust = \"1.97.1\"\n  node = \"22\"\n  go = \"1.24\""
    );
    // Cursor is at line 4, col 14 -> status bar displays `4:14`.
    assert!(h.find(Role::Label, "4:14").is_some());

    // 3) Shift+Tab outdents current line by 2 spaces.
    h.shortcut(Shortcut::parse("shift-tab").expect("shift-tab"));
    assert_eq!(
        h.app.files.get(&fid).expect("file").content,
        "[tools]\nrust = \"1.97.1\"\n  node = \"22\"\ngo = \"1.24\""
    );

    // 4) Undo & Redo work cleanly via Mod+Z / Mod+Shift+Z.
    h.shortcut(Shortcut::command('z'));
    assert_eq!(
        h.app.files.get(&fid).expect("file").content,
        "[tools]\nrust = \"1.97.1\"\n  node = \"22\"\n  go = \"1.24\""
    );
    h.shortcut(Shortcut::parse("mod-shift-z").expect("mod-shift-z"));
    assert_eq!(
        h.app.files.get(&fid).expect("file").content,
        "[tools]\nrust = \"1.97.1\"\n  node = \"22\"\ngo = \"1.24\""
    );

    // 5) Mod+S persists edited content to disk and clears dirty state.
    h.shortcut(Shortcut::command('s'));
    assert!(!h.app.files.get(&fid).expect("file").dirty);
    let saved = fs::read_to_string(dir.path().join(".mise.toml")).expect("read saved .mise.toml");
    assert_eq!(saved, "[tools]\nrust = \"1.97.1\"\n  node = \"22\"\ngo = \"1.24\"");

    // 6) Short file must NOT scroll horizontally or vertically when content fits viewport.
    let center = h.get(Role::MultilineTextInput, "文件内容 .mise.toml").center();
    h.scroll_at(center, 120.0, 120.0);
    assert_eq!(h.app.files.get(&fid).expect("file").scroll_x, 0.0);
    assert_eq!(h.app.files.get(&fid).expect("file").scroll_y, 0.0);
    h.scroll_at(center, -120.0, -120.0);
    assert_eq!(h.app.files.get(&fid).expect("file").scroll_x, 0.0);
    assert_eq!(h.app.files.get(&fid).expect("file").scroll_y, 0.0);

    // 7) Long overflowing content scrolls in natural cpui direction (dx > 0 -> right, dy > 0 -> down)
    //    and clamps cleanly to content bounds.
    let long_line = "x".repeat(260);
    let mut big = String::new();
    for i in 0..80 {
        big.push_str(&format!("line_{i:02} = \"{long_line}\"\n"));
    }
    h.app.files.get_mut(&fid).expect("file").content = big;
    h.frame();
    let center = h.get(Role::MultilineTextInput, "文件内容 .mise.toml").center();
    h.scroll_at(center, 80.0, 100.0);
    let sx1 = h.app.files.get(&fid).expect("file").scroll_x;
    let sy1 = h.app.files.get(&fid).expect("file").scroll_y;
    assert!(sx1 > 0.0, "positive dx must scroll right, got {sx1}");
    assert!(sy1 > 0.0, "positive dy must scroll down, got {sy1}");

    h.scroll_at(center, -40.0, -50.0);
    let sx2 = h.app.files.get(&fid).expect("file").scroll_x;
    let sy2 = h.app.files.get(&fid).expect("file").scroll_y;
    assert!(sx2 < sx1 && sx2 > 0.0, "negative dx must scroll left ({sx2} vs {sx1})");
    assert!(sy2 < sy1 && sy2 > 0.0, "negative dy must scroll up ({sy2} vs {sy1})");

    // Shrinking content back below viewport clamps scroll offsets immediately to 0.
    h.app.files.get_mut(&fid).expect("file").content = "short = true\n".to_owned();
    h.frame();
    assert_eq!(h.app.files.get(&fid).expect("file").scroll_x, 0.0);
    assert_eq!(h.app.files.get(&fid).expect("file").scroll_y, 0.0);
}

#[test]
fn stream_proxy_file_opens_burp_queue_table_and_right_click_sends_to_repeater() {
    use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
    use floatsuite_proxy::InterceptedRequest;

    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) `.floatsuite/stream.proxy` is auto-created and visible in the sidebar tree.
    assert!(dir.path().join(".floatsuite/stream.proxy").is_file());
    assert!(!tree_item_centers(&h, "stream.proxy").is_empty());

    // 2) Single-clicking `stream.proxy` opens the Burp-style Proxy stream tab.
    click_first_tree_item(&mut h, "stream.proxy");
    assert!(h.find(Role::Button, "stream.proxy").is_some());

    // 3) Populate 2 queued intercepted requests, select the 2nd row, verify editor switches,
    //    then right-click the 2nd row -> "发送到 Repeater" creates a `.http` Repeater tab.
    h.app.proxy.queue.push(InterceptedRequest {
        id: 101,
        direction: floatsuite_proxy::InterceptDirection::Request,
        received_at_ms: 1_700_039_880_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "first.example.com".to_owned(),
            port: 443,
        },
        head_text: "GET /first HTTP/1.1\nHost: first.example.com".to_owned(),
        body: RequestBody::Utf8(String::new()),
        was_chunked: false,
        original_wire: b"GET /first HTTP/1.1\r\nHost: first.example.com\r\n\r\n".to_vec(),
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.proxy.queue.push(InterceptedRequest {
        id: 102,
        direction: floatsuite_proxy::InterceptDirection::Request,
        received_at_ms: 1_700_039_885_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "second.example.com".to_owned(),
            port: 443,
        },
        head_text: "POST /second HTTP/1.1\nHost: second.example.com".to_owned(),
        body: RequestBody::Utf8("{\"ok\":true}".to_owned()),
        was_chunked: false,
        original_wire:
            b"POST /second HTTP/1.1\r\nHost: second.example.com\r\n\r\n{\"ok\":true}".to_vec(),
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.sync_proxy_editor();
    h.frame();

    assert!(h.find(Role::Label, "https://first.example.com/first").is_some());
    assert!(h.find(Role::Label, "https://second.example.com/second").is_some());

    h.click(Role::Label, "https://second.example.com/second");
    assert_eq!(h.app.proxy.selected_id, Some(102));
    assert!(h.app.proxy.editor_unified.contains("POST /second HTTP/1.1"));

    // Right-click 2nd row -> Send to Repeater
    h.secondary_click(Role::Label, "https://second.example.com/second");
    h.click(Role::MenuItem, "保存为 Request");
    assert_eq!(h.app.repeaters.len(), 1);
    let rep = h.app.repeaters.values().next().expect("repeater created");
    assert_eq!(rep.host, "second.example.com");
    assert!(rep.raw_editor.contains("{\"ok\":true}"));
}

#[test]
fn stream_proxy_idle_view_renders_file_template_and_sidebar_has_no_proxy_footer() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) The old bottom-left sidebar Proxy summary footer is gone; the stream.proxy top bar
    //    and bottom status bar are the only proxy controls.
    assert!(h.find(Role::Button, "侧栏代理启停").is_none());
    assert!(h.find(Role::Switch, "侧栏拦截开关").is_none());

    // 2) Idle stream.proxy view renders `.floatsuite/stream.proxy` with placeholders replaced
    //    by live values (export command and local Root CA path).
    click_first_tree_item(&mut h, "stream.proxy");
    let expected_cmd_line = format!("#   {}", h.app.proxy.proxy_cmd_display);
    let expected_ca_line = format!("#   Root CA: {}", h.app.ca_cert_display);
    assert!(
        h.find(Role::Label, expected_cmd_line.as_str()).is_some(),
        "missing rendered command line: {expected_cmd_line}"
    );
    assert!(
        h.find(Role::Label, expected_ca_line.as_str()).is_some(),
        "missing rendered Root CA line: {expected_ca_line}"
    );
    assert!(h.find(Role::Button, "复制 HTTPS_PROXY 命令").is_some());
    assert!(h.find(Role::Switch, "Proxy Intercept 开关").is_some());
    assert!(h.find(Role::Button, "启动代理").is_some());

    // 3) Custom file content with placeholders renders verbatim.
    let dir2 = tempfile::tempdir().expect("create custom temp workspace");
    fs::create_dir_all(dir2.path().join(".floatsuite")).expect("create .floatsuite");
    fs::write(
        dir2.path().join(".floatsuite/stream.proxy"),
        "# custom guide\nproxy={{HTTPS_PROXY_CMD}}\nca={{ROOT_CA_PATH}}\n",
    )
    .expect("write custom stream.proxy");
    let mut h2 = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir2.path().to_path_buf())),
    );
    click_first_tree_item(&mut h2, "stream.proxy");
    let custom_cmd_line = format!("proxy={}", h2.app.proxy.proxy_cmd_display);
    let custom_ca_line = format!("ca={}", h2.app.ca_cert_display);
    assert!(h2.find(Role::Label, custom_cmd_line.as_str()).is_some());
    assert!(h2.find(Role::Label, custom_ca_line.as_str()).is_some());
}

#[test]
fn ai_sidebar_chats_with_openai_compatible_endpoint_and_saves_generated_plugin() {
    use std::io::Write;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock AI server");
    let mock_port = listener.local_addr().expect("mock AI addr").port();
    let recorded: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_srv = Arc::clone(&recorded);
    let plugin_reply = "好的，这是一个给请求加时间戳头的插件：\n\n```js\n// plugin: header-tagger.js\nexport const manifest = {\n  id: \"header-tagger\",\n  name: \"Header Tagger\",\n  version: \"0.1.0\",\n  description: \"由 AI 生成的示例插件\",\n  priority: 100,\n  scopes: [\"api.example.com\"],\n  actions: [{ id: \"noop\", title: \"无操作\", targets: [\"history\"] }],\n};\n\nexport function onRequest(req) {\n  return { headers: { \"X-AI-Tag\": \"1\" } };\n}\n```\n";
    let models_body = serde_json::to_string(&serde_json::json!({
        "object": "list",
        "data": [
            {"id": "mock-model", "object": "model"},
            {"id": "mock-reasoner", "object": "model"}
        ]
    }))
    .expect("serialize models");
    let models_dev_body = serde_json::to_string(&serde_json::json!({
        "mock": {
            "id": "mock",
            "name": "Mock Provider",
            "api": format!("http://127.0.0.1:{mock_port}/v1"),
            "models": {
                "mock-model": {
                    "id": "mock-model",
                    "name": "Mock Model",
                    "reasoning": false,
                    "reasoning_options": [],
                    "temperature": true,
                    "tool_call": true,
                    "limit": {"context": 128000, "output": 16384},
                    "cost": {"input": 0.1, "output": 0.4},
                    "modalities": {"input": ["text", "image"], "output": ["text"]}
                },
                "mock-reasoner": {
                    "id": "mock-reasoner",
                    "name": "Mock Reasoner",
                    "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high"]}],
                    "temperature": false,
                    "tool_call": true,
                    "limit": {"context": 1000000, "output": 131072},
                    "cost": {"input": 0.5, "output": 1.5},
                    "modalities": {"input": ["text"], "output": ["text"]}
                }
            }
        }
    }))
    .expect("serialize models.dev catalog");
    let _server = thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let req = read_http_request_blocking(&mut stream);
            if req.is_empty() {
                continue;
            }
            recorded_srv.lock().expect("lock").push(req.clone());
            let req_text = String::from_utf8_lossy(&req);
            let first_line = req_text.lines().next().unwrap_or("");
            let (status, content_type, body) = if first_line.starts_with("GET /v1/models ") {
                ("200 OK", "application/json", models_body.clone())
            } else if first_line.starts_with("GET /models-dev/api.json ") {
                (
                    "200 OK",
                    "application/json",
                    models_dev_body.clone(),
                )
            } else if first_line.starts_with("POST /v1/chat/completions ") {
                (
                    "200 OK",
                    "application/json",
                    serde_json::to_string(&serde_json::json!({
                        "id": "chatcmpl-test",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": plugin_reply},
                            "finish_reason": "stop"
                        }]
                    }))
                    .expect("serialize chat response"),
                )
            } else {
                ("404 Not Found", "application/json", "{\"error\":{\"message\":\"not found\"}}".to_owned())
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    let ai_toml_path = app.global_dir.ai_config_path();
    app.global_dir.config.ai_base_url = format!("http://127.0.0.1:{mock_port}/v1");
    app.global_dir.config.ai_api_key = "test-key".to_owned();
    app.global_dir.config.ai_model = "mock-model".to_owned();
    app.global_dir.config.ai_max_tokens = 0;
    app.global_dir.config.ai_reasoning_effort.clear();
    app.global_dir.config.ai_models_dev_url =
        format!("http://127.0.0.1:{mock_port}/models-dev/api.json");
    app.global_dir.save_ai_config().expect("save global ai.toml");
    app.reload_global_config().expect("reload global config");
    let mut h = Harness::with(Setup::new().size(1280, 800), app);

    // 1) Clicking `~/.floatsuite/config/ai.toml` standalone renders the exact same TOML-driven AI
    //    Settings view embedded inside `~/.floatsuite/config` (presets, Base URL, masked API Key, Test button, model).
    h.app.tree_expanded.insert(h.app.global_dir.root.clone());
    h.app.tree_expanded.insert(h.app.global_dir.config_dir());
    h.frame();
    h.click(Role::TreeItem, "ai.toml");
    h.frame();
    assert!(h.find(Role::Label, "AI 助手").is_some());
    assert!(h.find(Role::TextInput, "TOML base_url").is_some());
    assert!(h.find(Role::PasswordInput, "TOML api_key").is_some());
    assert!(h.find(Role::Button, "测试连接并拉取模型").is_some());
    assert!(h.find(Role::TextInput, "TOML max_tokens").is_some());
    assert!(h.find(Role::Button, "TOML 源码模式").is_some());

    // 2) Right-side AI panel opens via the status-bar toggle as a floating card on the right.
    h.click(Role::Button, "切换 AI 面板");
    h.frame();
    assert!(h.app.ai_panel_visible);
    assert_eq!(
        h.app.ai_panel_width,
        floatsuite_app::state::DEFAULT_AI_PANEL_WIDTH
    );
    assert!(h.find(Role::Splitter, "AI 面板宽度分隔条").is_some());
    assert!(h.find(Role::Button, "发送 AI 消息").is_some());
    assert!(h.find(Role::MultilineTextInput, "AI 输入框").is_some());

    // 3) Opening the panel fetches GET /models and matches models.dev metadata, auto-filling
    //    max_tokens (limit.output 16384) in ai.toml.
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.ai.models.len() == 2
            && h.app.ai.model_info.is_some()
            && h.app.global_dir.config.ai_max_tokens == 16384
    });
    assert_eq!(h.app.ai.models, vec!["mock-model", "mock-reasoner"]);
    let info = h.app.ai.model_info.clone().expect("models.dev info");
    assert_eq!(info.provider, "Mock Provider");
    assert_eq!(info.name, "Mock Model");
    assert_eq!(info.limit_context, Some(128000));
    assert_eq!(info.limit_output, Some(16384));
    assert!(info.temperature && info.tool_call && !info.reasoning);
    assert!(h.find(Role::Button, "AI 模型选择").is_some());
    let ai_toml_after_autofill = fs::read_to_string(&ai_toml_path).expect("read ai.toml");
    assert!(ai_toml_after_autofill.contains("max_tokens = 16384"));
    let initial_reqs = recorded
        .lock()
        .expect("lock")
        .iter()
        .map(|req| String::from_utf8_lossy(req).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(initial_reqs.contains("GET /v1/models HTTP/1.1\r\n"));
    assert!(initial_reqs.contains("Authorization: Bearer test-key\r\n"));
    assert!(initial_reqs.contains("GET /models-dev/api.json HTTP/1.1\r\n"));

    // 4) Switching to a reasoning model via the composer model popover persists the model and
    //    auto-fills reasoning_effort + max_tokens from that model's models.dev entry.
    h.click(Role::Button, "AI 模型选择");
    h.frame();
    assert!(h.find(Role::Button, "刷新模型列表").is_some());
    h.click(Role::Label, "mock-reasoner");
    h.frame();
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.ai.model_info.as_ref().is_some_and(|i| i.name == "Mock Reasoner")
            && h.app.global_dir.config.ai_model == "mock-reasoner"
            && h.app.global_dir.config.ai_reasoning_effort == "medium"
            && h.app.global_dir.config.ai_max_tokens == 131072
    });
    h.frame();
    // Choosing another reasoning tier via the compact left-aligned reasoning popover persists it.
    h.click(Role::Button, "AI 推理档位");
    h.frame();
    assert!(h.find(Role::Label, "中").is_some());
    assert!(h.find(Role::Label, "低").is_some());
    assert!(h.find(Role::Label, "高").is_some());
    h.click(Role::Label, "高");
    h.frame();
    assert_eq!(h.app.global_dir.config.ai_reasoning_effort, "high");
    let ai_toml_after_model_switch = fs::read_to_string(&ai_toml_path).expect("read ai.toml");
    assert!(ai_toml_after_model_switch.contains("model = \"mock-reasoner\""));
    assert!(ai_toml_after_model_switch.contains("max_tokens = 131072"));
    assert!(ai_toml_after_model_switch.contains("reasoning_effort = \"high\""));

    // 5) Send a message -> POST /v1/chat/completions carries Bearer auth, model, max_tokens and
    //    reasoning_effort.
    recorded.lock().expect("lock").clear();
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.type_text("帮我写一个给请求加时间戳头的插件");
    h.frame();
    h.click(Role::Button, "发送 AI 消息");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        !h.app.ai.sending && h.app.ai.messages.len() == 2
    });
    h.frame();

    let raw = recorded
        .lock()
        .expect("lock")
        .iter()
        .map(|req| String::from_utf8_lossy(req).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(raw.contains("POST /v1/chat/completions HTTP/1.1\r\n"));
    assert!(raw.contains("Authorization: Bearer test-key\r\n"));
    assert!(raw.contains("\"model\":\"mock-reasoner\""));
    assert!(raw.contains("\"max_tokens\":131072"));
    assert!(raw.contains("\"reasoning_effort\":\"high\""));
    assert!(raw.contains("帮我写一个给请求加时间戳头的插件"));
    assert!(raw.contains("~/.floatsuite/docs/PLUGIN_SDK.md"));
    assert!(raw.contains("核心硬规则"));
    assert_eq!(h.app.ai.messages[0].role, floatsuite_app::state::AiRole::User);
    assert_eq!(h.app.ai.messages[1].role, floatsuite_app::state::AiRole::Assistant);
    assert!(h.app.ai.last_error.is_none());

    // 6) Assistant reply with a ```js block yields a save button + normalized `.plugin` bundle name.
    let draft = h.app.ai.plugin_draft.clone().expect("extracted plugin draft");
    assert_eq!(draft.file_name, "header-tagger.plugin");
    assert!(draft.source.contains("export function onRequest(req)"));
    assert!(draft.source.starts_with("// plugin: header-tagger.js\n"));
    assert!(h.find(Role::Button, "保存 AI 插件").is_some());

    // 7) Saving writes .floatsuite/plugins/header-tagger.plugin/index.js, opens it, and hot-reloads plugins.
    h.click(Role::Button, "保存 AI 插件");
    h.frame();
    let saved_path = dir
        .path()
        .join(".floatsuite/plugins/header-tagger.plugin/index.js");
    assert!(saved_path.is_file());
    let saved_src = fs::read_to_string(&saved_path).expect("read saved plugin");
    assert!(saved_src.contains("id: \"header-tagger\""));
    assert!(h.app.ai.plugin_draft.is_none());
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "header-tagger")
    });
    assert!(
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("已保存 AI 插件"))
    );

    // 8) Clearing the chat arms inline confirmation first, then resets messages/input on confirm.
    h.click(Role::Button, "清空 AI 对话");
    h.frame();
    assert!(
        !h.app.ai.messages.is_empty(),
        "first click on 清空 AI 对话 should arm inline confirmation before clearing"
    );
    h.click(Role::Button, "确认清空对话");
    h.frame();
    assert!(h.app.ai.messages.is_empty());
    assert!(h.app.ai.plugin_draft.is_none());
}

#[test]
fn ai_right_panel_slides_resizes_and_collapses_like_left_sidebar() {
    use cpui::CursorIcon;
    use floatsuite_app::state::DEFAULT_AI_PANEL_WIDTH;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800).motion(true),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    // Keep this animation/splitter test offline: point endpoints at a closed local port.
    if let Some(ws) = h.app.workspace.as_mut() {
        ws.config.ai_base_url = "http://127.0.0.1:1/v1".to_owned();
        ws.config.ai_models_dev_url = String::new();
    }

    // 1) Toggle open -> slides in from the right like the left sidebar.
    h.click(Role::Button, "切换 AI 面板");
    assert!(h.app.ai_panel_visible);
    h.advance(Duration::from_millis(80));
    let mid_open = h.find(Role::MultilineTextInput, "AI 输入框");
    assert!(mid_open.is_some(), "AI panel should be visible mid slide-in");
    h.advance(Duration::from_millis(220));
    assert!(h.find(Role::Splitter, "AI 面板宽度分隔条").is_some());
    let settled_x = h.get(Role::MultilineTextInput, "AI 输入框").rect().x;

    // 2) Splitter is a clean 6px Winc island gap with ResizeHorizontal hover cursor.
    let splitter = h.get(Role::Splitter, "AI 面板宽度分隔条");
    let rect = splitter.rect();
    assert!((rect.w - 6.0).abs() < 0.5, "expected 6px gap, got {}", rect.w);
    let start = splitter.center();
    let hover_out = h.move_to(start);
    assert_eq!(hover_out.cursor, CursorIcon::ResizeHorizontal);

    // 3) Dragging left widens the right panel dynamically (mirrored from the left sidebar).
    h.drag_at(start, (start.0 - 60.0, start.1));
    assert!(
        (h.app.ai_panel_width - (DEFAULT_AI_PANEL_WIDTH + 60.0)).abs() <= 1.0,
        "expected widened AI panel (~{}), got {}",
        DEFAULT_AI_PANEL_WIDTH + 60.0,
        h.app.ai_panel_width
    );
    assert!(h.app.ai_panel_visible);

    // 4) Double-clicking resets to the default width.
    h.double_click(Role::Splitter, "AI 面板宽度分隔条");
    assert_eq!(h.app.ai_panel_width, DEFAULT_AI_PANEL_WIDTH);

    // 5) Dragging right past min_w/2 auto-collapses while preserving pre-drag width; dragging
    //    back left in the same hold reopens seamlessly.
    let start2 = h.get(Role::Splitter, "AI 面板宽度分隔条").center();
    let pre_drag_w = h.app.ai_panel_width;
    h.press_at(start2);
    let collapse_out = h.move_to((start2.0 + pre_drag_w, start2.1));
    assert_eq!(collapse_out.cursor, CursorIcon::ResizeHorizontal);
    assert!(!h.app.ai_panel_visible, "dragging past min/2 must auto-collapse AI panel");
    assert_eq!(h.app.ai_panel_width, pre_drag_w);
    h.move_to((start2.0 - 40.0, start2.1));
    assert!(h.app.ai_panel_visible, "dragging back must reopen AI panel");
    assert!((h.app.ai_panel_width - (pre_drag_w + 40.0)).abs() <= 1.0);
    h.release_at((start2.0 - 40.0, start2.1));
    assert!(h.app.ai_panel_drag.is_none());
    h.advance(Duration::from_millis(240));

    // 6) Collapsing via top-bar toggle slides the card out to the right (mirrored animation).
    let settled_x2 = h.get(Role::MultilineTextInput, "AI 输入框").rect().x;
    h.click(Role::Button, "切换 AI 面板");
    assert!(!h.app.ai_panel_visible);
    h.advance(Duration::from_millis(80));
    let mid_close = h.find(Role::MultilineTextInput, "AI 输入框");
    assert!(
        mid_close.is_some_and(|el| el.rect().x >= settled_x2 - 0.5),
        "AI panel should slide out to the right mid-animation"
    );
    h.advance(Duration::from_millis(240));
    assert!(h.find(Role::MultilineTextInput, "AI 输入框").is_none());
    assert!(h.find(Role::Splitter, "AI 面板宽度分隔条").is_none());
    assert!(settled_x >= 0.0);
}

#[test]
fn sidebar_modules_mode_uses_flat_winc_rows_syncs_active_tab_and_drops_export_ca() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(
        dir.path().join("demo.http"),
        "# @target https://api.example.com:443\n# @auto-content-length true\nGET / HTTP/1.1\nHost: api.example.com\n\n",
    )
    .expect("write http");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // Modules mode button was removed; file tree directly lists workspace `.http` files and
    // status bar keeps CA export cleanly.
    assert!(h.find(Role::Button, "功能模块模式").is_none());
    assert!(h.find(Role::TreeItem, "demo.http").is_some());
    assert!(h.find(Role::Button, "导出 CA 证书 (PEM)").is_none());
    assert!(h.find(Role::Button, "导出 CA 证书").is_some());

    // Clicking `demo.http` opens its Repeater tab cleanly, and pinned `history.flow` / `stream.proxy`
    // open History & Proxy directly from the file tree.
    h.click(Role::TreeItem, "demo.http");
    h.frame();
    assert!(h.app.tabs.iter().any(|t| t.title == "demo.http"));

    let hist_rect = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|e| e.name() == Some("history.flow"))
        .expect("history.flow")
        .rect();
    h.click_at((hist_rect.x + hist_rect.w * 0.5, hist_rect.y + hist_rect.h * 0.5));
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == floatsuite_app::state::TabKind::History)
    );

    let proxy_rect = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|e| e.name() == Some("stream.proxy"))
        .expect("stream.proxy")
        .rect();
    h.click_at((proxy_rect.x + proxy_rect.w * 0.5, proxy_rect.y + proxy_rect.h * 0.5));
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == floatsuite_app::state::TabKind::Proxy)
    );
}

#[test]
fn tab_bar_winc_style_hides_inactive_close_reveals_active_tab_and_overflow_menu() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    for n in 1..=8 {
        fs::write(
            dir.path().join(format!("file-{n}.md")),
            format!("# File {n}\n"),
        )
        .expect("write markdown file");
    }
    let mut h = Harness::with(
        Setup::new().size(1280, 900),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // Open 8 files so the tab strip overflows.
    for n in 1..=8 {
        h.click(Role::TreeItem, &format!("file-{n}.md"));
        h.frame();
    }
    assert_eq!(h.app.tabs.last().map(|t| t.title.as_str()), Some("file-8.md"));

    // Only the active tab exposes a close button; inactive tabs stay flat and uncluttered.
    assert!(h.find(Role::Button, "关闭标签页 file-8.md").is_some());
    assert!(h.find(Role::Button, "关闭标签页 file-1.md").is_none());

    // The active tab is scrolled into view, and overflow shows the Winc-style chevron menu
    // instead of a visible horizontal scrollbar.
    let active_rect = h.get(Role::Button, "file-8.md").rect();
    assert!(
        active_rect.x >= 0.0 && active_rect.x + active_rect.w <= 1280.0,
        "active tab must be fully revealed, got {active_rect:?}"
    );
    for _ in 0..4 {
        h.frame();
    }
    assert!(h.find(Role::Button, "全部标签页").is_some());

    // Chevron menu lists every tab and activates the chosen one (revealing it too).
    h.click(Role::Button, "全部标签页");
    h.click(Role::MenuItem, "file-1.md");
    assert_eq!(h.app.tabs.last().map(|t| t.title.as_str()), Some("file-8.md"));
    assert_eq!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.title.as_str()),
        Some("file-1.md")
    );
    h.frame();
    assert!(h.find(Role::Button, "关闭标签页 file-1.md").is_some());
    assert!(h.find(Role::Button, "关闭标签页 file-8.md").is_none());
    let first_rect = h.get(Role::Button, "file-1.md").rect();
    assert!(
        first_rect.x >= 0.0 && first_rect.x + first_rect.w <= 1280.0,
        "activated tab from overflow menu must be revealed, got {first_rect:?}"
    );

    // Closing tabs until everything fits removes the chevron overflow button again.
    for n in 2..=8 {
        h.app.close_tab(
            h.app
                .tabs
                .iter()
                .find(|t| t.title == format!("file-{n}.md"))
                .map(|t| t.id)
                .expect("tab id"),
        );
    }
    for _ in 0..4 {
        h.frame();
    }
    assert!(h.find(Role::Button, "全部标签页").is_none());
}

#[test]
fn workspace_file_watcher_live_syncs_open_file_stream_proxy_repeater_and_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("notes.md"), "v1").expect("write notes");
    fs::create_dir_all(dir.path().join(".floatsuite/requests")).expect("mkdir requests");
    fs::write(
        dir.path().join(".floatsuite/requests/demo.http"),
        "# @target https://api.example.com:443\n# @auto-content-length true\nGET /v1 HTTP/1.1\nHost: api.example.com\n\n",
    )
    .expect("write http");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // Open the file tab, .http Repeater tab, and stream.proxy tab.
    h.click(Role::TreeItem, "notes.md");
    h.click(Role::TreeItem, "demo.http");
    click_first_tree_item(&mut h, "stream.proxy");
    h.frame();

    // External edits: markdown, .http repeater, stream.proxy template, and a brand-new file.
    fs::write(dir.path().join("notes.md"), "v2-external").expect("rewrite notes");
    fs::write(
        dir.path().join(".floatsuite/stream.proxy"),
        "# live guide\n{{HTTPS_PROXY_CMD}}\nRoot CA: {{ROOT_CA_PATH}}\n",
    )
    .expect("rewrite stream.proxy");
    fs::write(
        dir.path().join(".floatsuite/requests/demo.http"),
        "# @target https://changed.example.com:8443\n# @auto-content-length true\nPOST /changed HTTP/1.1\nHost: changed.example.com\n\n",
    )
    .expect("rewrite http");
    fs::write(dir.path().join("new-file.md"), "# new").expect("write new file");

    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.files.values().any(|f| {
            f.path.ends_with("notes.md") && f.content == "v2-external" && !f.dirty
        }) && h.app.proxy.stream_proxy_template.contains("live guide")
            && h.app.repeaters.values().any(|r| {
                r.path
                    .as_deref()
                    .is_some_and(|p| p.ends_with("demo.http"))
                    && r.host == "changed.example.com"
                    && r.port == "8443"
                    && r.raw_editor.contains("POST /changed HTTP/1.1")
                    && !r.dirty
            })
            && h.find(Role::TreeItem, "new-file.md").is_some()
    });

    // Activating the notes tab shows the refreshed content; switch to Source to test dirty edits.
    h.click(Role::Button, "notes.md");
    h.frame();
    h.click(Role::Button, "Markdown 源码视图");
    h.frame();
    assert!(h.find(Role::MultilineTextInput, "文件内容 notes.md").is_some());
    assert_eq!(
        h.app
            .files
            .values()
            .find(|f| f.path.ends_with("notes.md"))
            .map(|f| f.content.as_str()),
        Some("v2-external")
    );

    // Dirty buffers (unsaved local edits) must never be clobbered by external writes.
    h.click(Role::MultilineTextInput, "文件内容 notes.md");
    h.type_text(" (local)");
    let local_before = h
        .app
        .files
        .values()
        .find(|f| f.path.ends_with("notes.md"))
        .map(|f| f.content.clone())
        .expect("notes file state");
    assert!(local_before.ends_with(" (local)"));
    if let Some(rep) = h
        .app
        .repeaters
        .values_mut()
        .find(|r| r.path.as_deref().is_some_and(|p| p.ends_with("demo.http")))
    {
        rep.dirty = true;
        rep.host = "local-dirty.example.com".to_owned();
    }
    fs::write(dir.path().join("notes.md"), "v3-external").expect("rewrite notes v3");
    fs::write(
        dir.path().join(".floatsuite/requests/demo.http"),
        "# @target https://external.example.com:9443\n# @auto-content-length true\nGET /v3 HTTP/1.1\nHost: external.example.com\n\n",
    )
    .expect("rewrite http v3");
    // Wait past a couple of watcher ticks.
    for _ in 0..15 {
        h.app.poll_backend();
        h.frame();
        thread::sleep(Duration::from_millis(25));
    }
    let notes = h
        .app
        .files
        .values()
        .find(|f| f.path.ends_with("notes.md"))
        .expect("notes file state");
    assert!(notes.dirty);
    assert_eq!(notes.content, local_before);
    let rep = h
        .app
        .repeaters
        .values()
        .find(|r| r.path.as_deref().is_some_and(|p| p.ends_with("demo.http")))
        .expect("repeater state");
    assert!(rep.dirty);
    assert_eq!(rep.host, "local-dirty.example.com");
}

#[test]
fn toml_visual_editor_edits_config_and_generic_files_with_source_toggle_and_hot_reload() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    fs::write(
        dir.path().join(".mise.toml"),
        "[tools]\nrust = \"1.97.1\"\n",
    )
    .expect("write .mise.toml");

    let mut h = Harness::with(
        Setup::new().size(1280, 960),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) `~/.floatsuite/config/proxy.toml` standalone renders the exact same TOML-driven Proxy view
    //    as embedded `~/.floatsuite/config` (`auto_save = true` + `可视化 | 源码` toggle).
    h.app.tree_expanded.insert(h.app.global_dir.root.clone());
    h.app.tree_expanded.insert(h.app.global_dir.config_dir());
    h.frame();
    h.click(Role::TreeItem, "proxy.toml");
    assert!(h.find(Role::Label, "代理与 TLS").is_some());
    assert!(h.find(Role::TextInput, "TOML listen_addr").is_some());
    assert!(h.find(Role::Switch, "TOML intercept_on_start").is_some());
    assert!(h.find(Role::Switch, "TOML strict_upstream_tls").is_some());
    assert!(h.find(Role::Button, "设置页导出 CA 证书").is_some());

    // Toggle switches visually -> persists immediately to proxy.toml while preserving `[meta]` + `[layout]`.
    h.click(Role::Switch, "TOML intercept_on_start");
    h.click(Role::Switch, "TOML strict_upstream_tls");
    h.frame();
    assert!(h.app.global_dir.config.intercept_on_start);
    assert!(h.app.proxy.strict_upstream_tls);
    let saved_proxy =
        fs::read_to_string(h.app.global_dir.proxy_config_path()).expect("read proxy.toml");
    assert!(saved_proxy.contains("intercept_on_start = true"));
    assert!(saved_proxy.contains("strict_upstream_tls = true"));
    assert!(saved_proxy.contains("[meta]"));
    assert!(saved_proxy.contains("[layout]"));

    // Switching to Source mode shows the live synchronized TOML + `[meta]` + `[layout]` text.
    h.click(Role::Button, "TOML 源码模式");
    assert!(h.find(Role::MultilineTextInput, "文件内容 proxy.toml").is_some());

    // 2) Generic project `.mise.toml` (without `[_meta]`) still opens in Visual mode with `[tools]` section & Add Key support.
    h.app.tree_expanded.remove(&h.app.global_dir.root);
    h.frame();
    h.click(Role::TreeItem, ".mise.toml");
    assert!(h.find(Role::Label, "[tools]").is_some());
    assert!(h.find(Role::TextInput, "TOML tools.rust").is_some());
    assert!(h.find(Role::Button, "TOML 源码模式").is_some());

    // Add a new top-level boolean key visually and verify live TOML sync + save.
    h.click(Role::TextInput, "新增 TOML 键名");
    h.type_text("enabled");
    h.click(Role::TextInput, "新增 TOML 值");
    h.type_text("true");
    h.click(Role::Button, "添加 TOML 配置项");
    h.click(Role::Button, "保存 .mise.toml");
    let saved_mise = fs::read_to_string(dir.path().join(".mise.toml")).expect("read .mise.toml");
    assert!(saved_mise.contains("enabled = true"));
    assert!(saved_mise.contains("rust = \"1.97.1\""));
}

#[test]
fn ai_toggle_lives_in_status_bar_and_mod_r_mod_comma_shortcuts_work() {
    use floatsuite_app::actions::Cmd;
    use floatsuite_app::state::TabKind;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    if let Some(ws) = h.app.workspace.as_mut() {
        ws.config.ai_base_url = "http://127.0.0.1:1/v1".to_owned();
        ws.config.ai_models_dev_url = String::new();
    }

    // 1) AI toggle button sits in the bottom-right status bar (y > 760 in 800px window), not top tab bar.
    let ai_btn_rect = h.get(Role::Button, "切换 AI 面板").rect();
    assert!(
        ai_btn_rect.y > 760.0,
        "AI toggle should live in the bottom status bar, got y={}",
        ai_btn_rect.y
    );

    // 2) Cross-platform terminal focus arbitration: macOS Cmd+R works in terminal, Linux/Win Ctrl+R yields.
    assert_eq!(Cmd::ToggleAiPanel.active_in_terminal(), cfg!(target_os = "macos"));
    assert!(Cmd::OpenSettings.active_in_terminal());

    // 3) Mod+R opens AI panel and focuses the composer input; pressing Mod+R again collapses it.
    assert!(!h.app.ai_panel_visible);
    h.shortcut(Shortcut::command('r'));
    h.frame();
    assert!(h.app.ai_panel_visible);
    assert_eq!(
        h.focused().and_then(|e| e.name().map(str::to_owned)),
        Some("AI 输入框".to_owned())
    );
    h.shortcut(Shortcut::command('r'));
    h.frame();
    assert!(!h.app.ai_panel_visible);

    // 4) Mod+, opens the unified Settings tab.
    h.shortcut(Shortcut::command(','));
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::Settings)
    );
    assert!(h.find(Role::Button, "AI 助手").is_some());
    assert!(h.find(Role::Button, "代理与 TLS").is_some());
    assert!(h.find(Role::Button, "工作台与快捷键").is_some());
    assert!(h.find(Role::Button, "插件控制").is_some());
}

#[test]
fn ai_sidebar_streams_sse_reasoning_markdown_stops_and_attaches_flow_context() {
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind sse mock");
    let mock_port = listener.local_addr().expect("addr").port();
    let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let call_count_bg = Arc::clone(&call_count);

    thread::spawn(move || {
        for stream in listener.incoming().take(6) {
            let Ok(mut stream) = stream else { break };
            let req = read_http_request_blocking(&mut stream);
            let req_text = String::from_utf8_lossy(&req).into_owned();
            let first_line = req_text.lines().next().unwrap_or("").to_owned();
            if first_line.starts_with("GET /v1/models") {
                let body = r#"{"data":[{"id":"sse-reasoner"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                continue;
            }
            recorded_bg.lock().expect("lock").push(req_text);
            let n = call_count_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.flush();

            let write_chunk = |s: &mut TcpStream, data: &str| {
                let frame = format!("{:x}\r\n{data}\r\n", data.len());
                let _ = s.write_all(frame.as_bytes());
                let _ = s.flush();
            };

            if n == 0 {
                // First request: stream reasoning + markdown heading + JS plugin code block.
                write_chunk(
                    &mut stream,
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"分析请求头中的 Token\"}}]}\n\n",
                );
                thread::sleep(Duration::from_millis(20));
                write_chunk(
                    &mut stream,
                    "data: {\"choices\":[{\"delta\":{\"content\":\"## 分析结论\\n\\n使用 `onRequest` 注入头：\\n\\n```js\\n// plugin: sse-demo.js\\nexport const manifest = { id: \\\"sse-demo\\\", name: \\\"SSE Demo\\\", version: \\\"1.0.0\\\", scopes: [\\\"*\\\"] };\\n```\"}}]}\n\n",
                );
                write_chunk(&mut stream, "data: [DONE]\n\n");
                let _ = stream.write_all(b"0\r\n\r\n");
                let _ = stream.flush();
            } else {
                // Second request: emit one token then hold open so the Stop button can cancel it.
                write_chunk(
                    &mut stream,
                    "data: {\"choices\":[{\"delta\":{\"content\":\"部分输出\"}}]}\n\n",
                );
                thread::sleep(Duration::from_secs(3));
                let _ = stream.write_all(b"0\r\n\r\n");
            }
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let http_path = dir.path().join(".floatsuite/requests/demo.http");
    fs::create_dir_all(http_path.parent().unwrap()).expect("rep dir");
    fs::write(
        &http_path,
        "# @target https://api.target.local:443\nGET /v1/secret HTTP/1.1\nHost: api.target.local\nX-Debug: 1\n\n",
    )
    .expect("write repeater");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.global_dir.config.ai_base_url = format!("http://127.0.0.1:{mock_port}/v1");
    app.global_dir.config.ai_api_key.clear();
    app.global_dir.config.ai_model = "sse-reasoner".to_owned();
    app.global_dir.config.ai_max_tokens = 0;
    app.global_dir.config.ai_reasoning_effort.clear();
    app.global_dir.config.ai_models_dev_url.clear();
    app.global_dir.save_ai_config().expect("save global ai.toml");
    app.reload_global_config().expect("reload global");
    let mut h = Harness::with(Setup::new().size(1280, 800), app);
    h.app.open_repeater_file(http_path);
    h.frame();

    // Open AI panel, attach active Repeater context, send message -> streams SSE + reasoning + Markdown code block.
    h.click(Role::Button, "切换 AI 面板");
    h.frame();
    h.click(Role::Button, "引用当前流量");
    h.frame();
    assert!(h.app.ai.attached_context.is_some());
    assert!(h.find(Role::Button, "移除流量上下文").is_some());

    h.click(Role::MultilineTextInput, "AI 输入框");
    h.type_text("帮我分析这个请求");
    h.click(Role::Button, "发送 AI 消息");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        !h.app.ai.sending && h.app.ai.messages.len() == 2
    });
    h.frame();

    let sent_body = recorded.lock().expect("lock")[0].clone();
    assert!(sent_body.contains("\"stream\":true"));
    assert!(sent_body.contains("GET /v1/secret HTTP/1.1"));
    assert!(sent_body.contains("X-Debug: 1"));

    let assistant_msg = &h.app.ai.messages[1];
    assert_eq!(assistant_msg.reasoning, "分析请求头中的 Token");
    assert!(!assistant_msg.reasoning_expanded, "reasoning auto-collapses once answer streams");
    assert!(assistant_msg.content.contains("## 分析结论"));
    assert!(h.find(Role::Button, "切换思考过程").is_some());
    assert!(h.find(Role::Button, "保存 AI 插件").is_some());
    assert!(h.find(Role::Button, "复制 AI 回复").is_some());

    // Toggle reasoning disclosure open
    h.click(Role::Button, "切换思考过程");
    h.frame();
    assert!(h.app.ai.messages[1].reasoning_expanded);

    // Second request: verify Stop button cancels streaming cleanly and keeps partial text.
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.type_text("继续长输出");
    h.click(Role::Button, "发送 AI 消息");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.ai.sending
            && h.app
                .ai
                .messages
                .last()
                .is_some_and(|m| m.content.contains("部分输出"))
    });
    h.frame();
    assert!(h.find(Role::Button, "停止 AI 生成").is_some());
    h.click(Role::Button, "停止 AI 生成");
    h.frame();
    assert!(!h.app.ai.sending);
    assert!(h.app.ai.last_error.is_none());
    assert!(
        h.app
            .ai
            .messages
            .last()
            .is_some_and(|m| m.content.contains("部分输出"))
    );
}

#[test]
fn unified_settings_tab_handles_provider_presets_connection_test_dirty_warning_and_no_workspace() {
    use floatsuite_app::state::{AiConnectionTestStatus, SettingsSection, ThemeMode};

    // 1) Without an open workspace, Settings opens directly into unified Settings (`~/.floatsuite/config`)
    //    with full WYSIWYG TOML forms and working theme toggle.
    let mut h_empty = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(None),
    );
    h_empty.click(Role::Button, "设置");
    h_empty.frame();
    assert!(h_empty.find(Role::Label, "~/.floatsuite/config").is_some());
    assert!(h_empty.find(Role::TextInput, "TOML base_url").is_some());
    h_empty.click(Role::Button, "工作台与快捷键");
    h_empty.frame();
    assert_eq!(h_empty.app.theme_mode, ThemeMode::Light);
    h_empty.click(Role::RadioButton, "深色");
    h_empty.frame();
    assert_eq!(h_empty.app.theme_mode, ThemeMode::Dark);

    // 2) With a workspace + local mock /models server: test provider preset key-safety,
    //    password masking toggle, connection test, and dirty .toml warning banner.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let mock_port = listener.local_addr().expect("addr").port();
    thread::spawn(move || {
        for stream in listener.incoming().take(4) {
            let Ok(mut stream) = stream else { break };
            let _ = read_http_request_blocking(&mut stream);
            let body = r#"{"data":[{"id":"gpt-test-1"},{"id":"gpt-test-2"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    let ai_toml_path = app.global_dir.ai_config_path();
    app.global_dir.config.ai_base_url = format!("http://127.0.0.1:{mock_port}/v1");
    app.global_dir.config.ai_api_key = "sk-secret-key".to_owned();
    app.global_dir.config.ai_model = "gpt-test-1".to_owned();
    app.global_dir.config.ai_max_tokens = 0;
    app.global_dir.config.ai_reasoning_effort.clear();
    app.global_dir.config.ai_models_dev_url.clear();
    app.global_dir.save_ai_config().expect("save ai.toml");
    app.reload_global_config().expect("reload global");

    let mut h = Harness::with(Setup::new().size(1280, 800), app);
    let ai_toml_before_preset = fs::read_to_string(&ai_toml_path).expect("read backfilled ai.toml");
    assert!(ai_toml_before_preset.contains("[meta]"));
    assert!(ai_toml_before_preset.contains("[layout]"));
    h.click(Role::Button, "切换 AI 面板");
    h.frame();
    h.click(Role::Button, "打开 AI 配置");
    h.frame();
    assert_eq!(h.app.settings_section, SettingsSection::Ai);

    // API key is password-masked by default; toggling shows plaintext input.
    assert!(h.find(Role::PasswordInput, "TOML api_key").is_some());
    h.click(Role::Button, "切换 api_key 显隐");
    h.frame();
    assert!(h.find(Role::TextInput, "TOML api_key").is_some());

    // Clicking DeepSeek provider preset (declared in ai.toml `presets`) ONLY edits the uncommitted
    // document (must NOT overwrite ai.toml or leak key before explicit save/test).
    h.click(Role::RadioButton, "DeepSeek");
    h.frame();
    assert_eq!(
        fs::read_to_string(&ai_toml_path).expect("read ai.toml"),
        ai_toml_before_preset,
        "switching provider preset must not write ai.toml before explicit save/test"
    );
    assert!(h.find(Role::Button, "保存 AI 连接配置").is_some());

    // Revert restores the mock endpoint draft, then explicit connection test succeeds with 2 models.
    h.click(Role::Button, "撤销 AI 连接修改");
    h.frame();
    assert!(h.find(Role::Button, "保存 AI 连接配置").is_none());
    h.click(Role::Button, "测试连接并拉取模型");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        matches!(
            h.app.ai.settings_draft.test_status,
            AiConnectionTestStatus::Ok { model_count: 2, .. }
        )
    });

    // Making an unsaved edit in ai.toml Source tab surfaces a dirty conflict warning in Settings.
    h.app.tree_expanded.insert(h.app.global_dir.root.clone());
    h.app.tree_expanded.insert(h.app.global_dir.config_dir());
    h.frame();
    h.click(Role::TreeItem, "ai.toml");
    h.frame();
    h.click(Role::Button, "TOML 源码模式");
    h.frame();
    h.click(Role::MultilineTextInput, "文件内容 ai.toml");
    h.type_text("# dirty\n");
    h.frame();
    h.shortcut(Shortcut::command(','));
    h.frame();
    assert!(h.find(Role::Button, "跳转到未保存配置标签").is_some());

    // True WYSIWYG proof: removing `presets` from ai.toml removes the preset bar from Settings
    // (nothing is hardcoded!), and adding `~/.floatsuite/config/custom.toml` adds it to Settings!
    let custom_cfg = h.app.global_dir.config_dir().join("custom.toml");
    fs::write(
        &custom_cfg,
        "flag = true\n\n[meta]\ntitle = \"自定义配置\"\n\n[layout.fields.flag]\nlabel = \"自定义开关\"\n",
    )
    .expect("write custom.toml");
    let mut ai_tbl: toml::Table =
        toml::from_str(&fs::read_to_string(&ai_toml_path).expect("read ai.toml"))
            .expect("parse ai.toml");
    if let Some(base_url_meta) = ai_tbl
        .get_mut("layout")
        .and_then(toml::Value::as_table_mut)
        .and_then(|l| l.get_mut("fields"))
        .and_then(toml::Value::as_table_mut)
        .and_then(|f| f.get_mut("base_url"))
        .and_then(toml::Value::as_table_mut)
    {
        base_url_meta.remove("presets");
        base_url_meta.remove("presets_label");
    }
    fs::write(
        &ai_toml_path,
        toml::to_string_pretty(&ai_tbl).expect("serialize stripped ai.toml"),
    )
    .expect("write ai.toml without presets");
    h.app.revert_config_doc_path(&ai_toml_path);
    h.app.reload_workspace_config().expect("reload config");
    h.app.sync_open_config_file_tab(&ai_toml_path);
    h.frame();
    assert!(
        h.find(Role::RadioButton, "DeepSeek").is_none(),
        "deleting presets from ai.toml must remove the preset bar in Settings (no hardcoded presets)"
    );
    assert!(
        h.find(Role::Button, "自定义配置").is_some(),
        "custom ~/.floatsuite/config/custom.toml must automatically appear in Settings left rail"
    );
}

#[test]
fn ai_composer_is_tall_allows_reasoning_without_models_dev_and_enter_sends_while_shift_enter_wraps() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let mock_port = listener.local_addr().expect("addr").port();
    let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    thread::spawn(move || {
        for stream in listener.incoming().take(4) {
            let Ok(mut stream) = stream else { break };
            let req = read_http_request_blocking(&mut stream);
            let req_text = String::from_utf8_lossy(&req).into_owned();
            let first_line = req_text.lines().next().unwrap_or("").to_owned();
            if first_line.starts_with("GET /v1/models") {
                let body = r#"{"data":[{"id":"auto/deepseek-v4.1-flash"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                continue;
            }
            recorded_bg.lock().expect("lock").push(req_text);
            let body = r#"{"choices":[{"message":{"content":"收到两行消息"}}],"usage":{"prompt_tokens":210,"completion_tokens":34,"total_tokens":244}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    let ai_toml_path = app.global_dir.ai_config_path();
    app.global_dir.config.ai_base_url = format!("http://127.0.0.1:{mock_port}/v1");
    app.global_dir.config.ai_api_key.clear();
    app.global_dir.config.ai_model = "auto/deepseek-v4.1-flash".to_owned();
    app.global_dir.config.ai_max_tokens = 0;
    app.global_dir.config.ai_reasoning_effort.clear();
    app.global_dir.config.ai_models_dev_url.clear();
    app.global_dir.save_ai_config().expect("save ai.toml");
    app.reload_global_config().expect("reload global");

    let mut h = Harness::with(Setup::new().size(1280, 800), app);
    h.click(Role::Button, "切换 AI 面板");
    h.frame();

    // 1) Taller 4-row composer input (>= 70pt tall).
    let input_rect = h.get(Role::MultilineTextInput, "AI 输入框").rect();
    assert!(
        input_rect.h >= 70.0,
        "AI composer input should be taller (~4 rows), got h={}",
        input_rect.h
    );

    // 2) Reasoning effort popover is compact, left-aligned, and always available even without models.dev.
    assert!(h.find(Role::Button, "AI 推理档位").is_some());
    let before_usage = h.app.ai_context_usage();
    assert!(before_usage.total_tokens > 0 && !before_usage.from_api);
    h.click(Role::Button, "AI 推理档位");
    h.frame();
    h.click(Role::Label, "高");
    h.frame();
    assert_eq!(h.app.global_dir.config.ai_reasoning_effort.as_str(), "high");
    assert!(
        fs::read_to_string(&ai_toml_path)
            .expect("read ai.toml")
            .contains("reasoning_effort = \"high\"")
    );

    // 3) Shift+Enter inserts a newline without sending; plain Enter sends immediately.
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.type_text("第一行");
    h.shortcut(Shortcut::parse("shift-enter").expect("shift-enter"));
    h.type_text("第二行");
    h.frame();
    assert!(!h.app.ai.sending, "Shift+Enter must not send");
    assert_eq!(h.app.ai.input, "第一行\n第二行");

    h.key(Key::Enter);
    pump_until(&mut h, Duration::from_secs(5), |h| {
        !h.app.ai.sending && h.app.ai.messages.len() == 2
    });
    assert_eq!(h.app.ai.messages[0].content, "第一行\n第二行");
    assert_eq!(h.app.ai.messages[1].content, "收到两行消息");
    assert!(h.app.ai.input.is_empty());
    let after_usage = h.app.ai_context_usage();
    assert_eq!(after_usage.total_tokens, 244);
    assert!(after_usage.from_api);
    let req_sent = recorded.lock().expect("lock")[0].clone();
    assert!(req_sent.contains("\"reasoning_effort\":\"high\""));
}

#[test]
fn dot_plugin_dual_mode_renders_interacts_hot_reloads_and_handles_default_and_error_pages() {
    let dir = tempfile::tempdir().expect("tempdir");
    let plugins_dir = dir.path().join(".floatsuite/plugins");
    fs::create_dir_all(&plugins_dir).expect("create plugins dir");

    // 1) Interactive `.plugin/` bundle with render(ctx), onEvent, and floatsuite.data
    let interactive_path = plugins_dir.join("jwt-tool.plugin");
    fs::create_dir_all(&interactive_path).expect("jwt-tool bundle");
    fs::write(
        interactive_path.join("index.js"),
        r#"
export const manifest = {
  id: "jwt-tool",
  name: "JWT 调试台",
  version: "1.0.0",
  description: "演示 .plugin 渲染与交互",
  scopes: [],
};

export function render(ctx) {
  const saved = floatsuite.data.readJson("state.json", { runs: 0, items: [] });
  const count = saved.runs || 0;
  const items = saved.items || [];
  const note = ctx.values.note || "";
  const out = ctx.values.out || "";
  return {
    title: "JWT 调试台",
    subtitle: "测试声明式渲染与交互",
    body: [
      {
        type: "grid",
        cols: 2,
        children: [
          { type: "stat", label: "执行次数", value: String(count), tone: "accent" },
          { type: "stat", label: "记录数", value: String(items.length) },
        ],
      },
      {
        type: "input",
        id: "note",
        label: "输入内容",
        value: note,
        placeholder: "输入待编码文本",
      },
      {
        type: "row",
        gap: 8,
        children: [
          { type: "button", id: "encode_now", label: "立即编码", variant: "primary" },
          { type: "button", id: "open_rep", label: "发往 Repeater", variant: "outline" },
        ],
      },
      ...(out ? [{ type: "code", title: "编码结果", code: out, lang: "text" }] : []),
      {
        type: "table",
        columns: [
          { key: "raw", title: "原文" },
          { key: "b64", title: "Base64", mono: true },
        ],
        rows: items.map((it, idx) => ({
          id: String(idx),
          cells: { raw: it.raw, b64: it.b64 },
        })),
        emptyText: "暂无记录",
      },
    ],
  };
}

export function onEvent(eventId, payload, ctx) {
  if (eventId === "encode_now") {
    const raw = ctx.values.note || "empty";
    const b64 = fs.encoding.base64Encode(fs.encoding.utf8Encode(raw));
    const saved = floatsuite.data.readJson("state.json", { runs: 0, items: [] });
    saved.runs = (saved.runs || 0) + 1;
    saved.items = [...(saved.items || []), { raw, b64 }].slice(-10);
    floatsuite.data.writeJson("state.json", saved);
    return {
      setValues: { out: b64 },
      copy: b64,
      notify: `已编码: ${b64}`,
    };
  }
  if (eventId === "open_rep") {
    return {
      openRepeater: {
        scheme: "https",
        host: "jwt.example.test",
        port: 443,
        method: "POST",
        path: "/verify",
        query: "",
        headers: [["Host", "jwt.example.test"]],
        body: ctx.values.out || "",
        name: "jwt-verify",
      },
      notify: "已打开到 Repeater",
    };
  }
}
"#,
    )
    .expect("write interactive plugin");

    // 2) Hook-only `.plugin/` bundle without render() -> built-in default overview page
    let hook_only_path = plugins_dir.join("hook-only.plugin");
    fs::create_dir_all(&hook_only_path).expect("hook-only bundle");
    fs::write(
        hook_only_path.join("index.js"),
        r#"
export const manifest = {
  id: "hook-only",
  name: "纯钩子插件",
  version: "0.1.0",
  description: "没有导出 render 函数",
  scopes: ["api.hook.test"],
};
export function onRequest(req) {
  return undefined;
}
"#,
    )
    .expect("write hook-only plugin");

    // 3) Broken syntax `.plugin/` bundle -> error card with [切换到源码修复]
    let broken_path = plugins_dir.join("broken-ui.plugin");
    fs::create_dir_all(&broken_path).expect("broken-ui bundle");
    fs::write(
        broken_path.join("index.js"),
        "export const manifest = {{{ SYNTAX ERROR",
    )
    .expect("write broken plugin");

    // 4) Unregistered `.plugin/` bundle outside `.floatsuite/plugins/`
    let outside_path = dir.path().join("scratch.plugin");
    fs::create_dir_all(&outside_path).expect("scratch bundle");
    fs::write(
        outside_path.join("index.js"),
        "export const manifest = { id: \"scratch\", name: \"Scratch\" };",
    )
    .expect("write outside plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "jwt-tool")
    });
    h.frame();

    // Open interactive `.plugin` -> defaults to Render mode and finishes async render
    h.app.open_path(interactive_path.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("jwt-tool")
            .and_then(|st| st.page.as_ref())
            .is_some()
    });
    h.frame();

    let active_plugin_tab_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(floatsuite_app::state::TabKind::Plugin(id)) => id,
        other => panic!("expected dedicated Plugin render tab, got {other:?}"),
    };
    assert!(h.app.plugin_tabs.contains_key(&active_plugin_tab_id));
    assert!(
        h.find(Role::Button, "插件源码模式").is_none(),
        "pure Render tab should not show redundant Render/Source toggle"
    );
    assert!(h.find(Role::Button, "立即编码").is_some());

    // Pause proxy hooks via header switch; page render + interaction must still work!
    h.click(Role::Switch, "插件页启停开关 jwt-tool");
    h.frame();
    assert!(
        !h.app
            .plugins
            .list
            .iter()
            .find(|p| p.manifest.id == "jwt-tool")
            .expect("jwt-tool")
            .enabled
    );

    // Fill declarative input and click primary button -> onEvent runs, mutates fs.state, copies, re-renders
    h.click(Role::TextInput, "输入内容");
    h.type_text("FloatSuite");
    h.frame();
    h.click(Role::Button, "立即编码");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("jwt-tool")
            .and_then(|st| st.values.get("out"))
            .and_then(|v| v.as_str())
            == Some("RmxvYXRTdWl0ZQ==")
    });
    h.frame();
    assert_eq!(
        h.app.plugins.pending_clipboard_text.as_deref(),
        None,
        "clipboard side effect is consumed on next frame or written to clipboard"
    );

    // Dispatch openRepeater action from plugin UI button
    let repeater_before = h.app.repeaters.len();
    h.click(Role::Button, "发往 Repeater");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.repeaters.len() == repeater_before + 1
    });

    // Open `jwt-tool.plugin/index.js` directly in the plain code editor, edit, save -> hot-reload updates Render tab!
    let entry_path = interactive_path.join("index.js");
    h.app.open_path(entry_path.clone());
    h.frame();
    let source_file_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(floatsuite_app::state::TabKind::File(id)) => id,
        other => panic!("expected plain File editor tab for index.js, got {other:?}"),
    };
    if let Some(f) = h.app.files.get_mut(&source_file_id) {
        f.content = f.content.replace("立即编码", "重新编码 V2");
        f.dirty = true;
    }
    h.app.save_active_tab();
    h.app.open_path(interactive_path.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "重新编码 V2").is_some()
    });

    // Hook-only `.plugin/` bundle displays built-in overview (no render() required)
    h.app.open_path(hook_only_path);
    h.frame();
    assert!(
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "hook-only" && !p.has_render_hook)
    );
    assert!(matches!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind),
        Some(floatsuite_app::state::TabKind::Plugin(_))
    ));

    // Broken `.plugin/` bundle shows error card and [打开源码修复] opens index.js in code editor
    h.app.open_path(broken_path.clone());
    h.frame();
    assert!(h.find(Role::Button, "打开源码修复插件").is_some());
    h.click(Role::Button, "打开源码修复插件");
    h.frame();
    let broken_file_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(floatsuite_app::state::TabKind::File(id)) => id,
        other => panic!("expected File tab, got {other:?}"),
    };
    assert_eq!(
        h.app.files.get(&broken_file_id).map(|f| f.path.clone()),
        Some(broken_path.join("index.js"))
    );

    // Unregistered `.plugin/` outside plugin directories shows guidance and [打开源码查看]
    h.app.open_path(outside_path);
    h.frame();
    assert!(h.find(Role::Button, "打开源码查看").is_some());

    // Plugins management tab exposes both [打开页面] (Plugin tab) and [编辑源码] (File editor tab)
    h.app.open_plugins_tab();
    h.app.plugins.selected_id = Some("jwt-tool".to_owned());
    h.frame();
    h.click(Role::Button, "编辑源码");
    h.frame();
    assert_eq!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind),
        Some(floatsuite_app::state::TabKind::File(source_file_id))
    );
    h.app.open_plugins_tab();
    h.frame();
    h.click(Role::Button, "打开页面");
    h.frame();
    assert_eq!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind),
        Some(floatsuite_app::state::TabKind::Plugin(active_plugin_tab_id))
    );
}

#[test]
fn ai_sidebar_auto_scrolls_to_bottom_and_bounds_reasoning_in_compact_scroll_box() {
    use floatsuite_app::state::{AiChatMessage, AiRole};

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 760),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.click(Role::Button, "切换 AI 面板");
    h.frame();

    // Seed several historical turns so the outer conversation scroll area overflows.
    for i in 1..=6u64 {
        h.app.ai.messages.push(AiChatMessage {
            id: i * 2 - 1,
            role: AiRole::User,
            content: format!("历史问题 #{i}：请分析这段抓包响应"),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: String::new(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_tokens_before: 0,
            compact_tokens_after: 0,
            compact_auto: false,
            compact_expanded: false,
            created_at: None,
        });
        h.app.ai.messages.push(AiChatMessage {
            id: i * 2,
            role: AiRole::Assistant,
            content: format!(
                "历史回复 #{i}\n\n第一段详细分析内容，用于占满聊天视口以验证自动滚动到底部行为。\n\n第二段补充建议与排查步骤。"
            ),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: String::new(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_tokens_before: 0,
            compact_tokens_after: 0,
            compact_auto: false,
            compact_expanded: false,
            created_at: None,
        });
    }
    h.app.ai.next_msg_id = 13;

    // Simulate an active streaming turn with very long reasoning (~35 lines).
    let long_reasoning = (1..=35)
        .map(|n| format!("思考步骤 {n}：分析请求头、指纹特征、响应体结构与插件表格列定义。"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.ai.messages.push(AiChatMessage {
        id: 13,
        role: AiRole::Assistant,
        content: String::new(),
        reasoning: long_reasoning,
        thinking_secs: None,
        reasoning_expanded: true,
        context_label: None,
        wire_content: String::new(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        interrupted: false,
        compacted_count: 0,
        compact_tokens_before: 0,
        compact_tokens_after: 0,
        compact_auto: false,
        compact_expanded: false,
        created_at: None,
    });
    h.app.ai.sending = true;
    h.app.ai.scroll_to_bottom_requested = true;
    h.frame();
    h.frame();

    // 1) Reasoning box must be compact (capped <= 128pt), so the toggle header and the streaming
    //    spinner stay close together instead of the reasoning blowing out the entire sidebar.
    let toggle_rect = h.get(Role::Button, "切换思考过程").rect();
    let input_rect = h.get(Role::MultilineTextInput, "AI 输入框").rect();
    assert!(
        toggle_rect.y >= 0.0 && toggle_rect.y + toggle_rect.h < input_rect.y,
        "streaming reasoning header should be scrolled into view above composer: toggle={toggle_rect:?}, input={input_rect:?}"
    );
    // The gap from the toggle button bottom to the composer top includes the compact <=128pt
    // reasoning box + spinner row; the toggle must not be pushed far off-screen by 35 lines.
    assert!(
        input_rect.y - (toggle_rect.y + toggle_rect.h) <= 220.0,
        "compact reasoning scroll box should keep toggle near bottom above composer: toggle={toggle_rect:?}, input={input_rect:?}"
    );

    // 2) Once the final answer finishes streaming, the outer chat auto-scrolls so the newest
    //    assistant reply's copy button is visible above the composer.
    if let Some(last) = h.app.ai.messages.last_mut() {
        last.reasoning_expanded = false;
        last.thinking_secs = Some(2.4);
        last.content = (1..=12)
            .map(|n| format!("最终结论段落 {n}：已将框架检测脚本改为表格展示站点指纹。"))
            .collect::<Vec<_>>()
            .join("\n\n");
    }
    h.app.ai.sending = false;
    h.frame();
    h.frame();

    let regen_rect = h.get(Role::Button, "重新生成回复").rect();
    assert!(
        regen_rect.y > 0.0 && regen_rect.y + regen_rect.h <= input_rect.y,
        "outer chat should auto-scroll to keep latest reply footer visible above composer: regen={regen_rect:?}, input={input_rect:?}"
    );
}

#[test]
fn plugin_page_with_wide_table_and_stats_never_clips_ai_panel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let plugins_dir = dir.path().join(".floatsuite/plugins");
    fs::create_dir_all(&plugins_dir).expect("plugins dir");
    let plugin_path = plugins_dir.join("framework-fingerprint.plugin");
    fs::create_dir_all(&plugin_path).expect("framework-fingerprint bundle");
    fs::write(
        plugin_path.join("index.js"),
        r#"
export const manifest = {
  id: "framework-fingerprint",
  name: "站点指纹 / 框架检测",
  version: "1.0.0",
  scopes: ["*"],
};

export function render(ctx) {
  return {
    title: "站点指纹",
    subtitle: "按 Host 汇总的技术栈识别结果",
    body: [
      {
        type: "grid",
        cols: 4,
        gap: 10,
        children: [
          { type: "stat", label: "已识别站点", value: "0", tone: "accent" },
          { type: "stat", label: "总命中请求", value: "0" },
          { type: "stat", label: "技术类型数", value: "0" },
          { type: "stat", label: "最高置信站点", value: "-", hint: "暂无数据" },
        ],
      },
      {
        type: "card",
        title: "站点指纹表",
        subtitle: "站点 → 主指纹 / 类型 / 服务端 / 置信度 / 命中次数 / 最近活跃",
        children: [
          {
            type: "table",
            columns: [
              { key: "host", title: "站点", width: 180 },
              { key: "fp", title: "主指纹", width: 180 },
              { key: "kind", title: "类型", width: 110 },
              { key: "server", title: "服务端", width: 120 },
              { key: "conf", title: "置信度", width: 90 },
              { key: "hits", title: "命中", width: 80 },
              { key: "last", title: "最近", width: 110 },
            ],
            rows: [],
            emptyText: "还没有数据",
          },
        ],
      },
    ],
  };
}
"#,
    )
    .expect("write plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "framework-fingerprint")
    });
    h.app.open_path(plugin_path.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("framework-fingerprint")
            .and_then(|st| st.page.as_ref())
            .is_some()
    });
    // Open right AI panel while sidebar and wide plugin page are both visible.
    h.click(Role::Button, "切换 AI 面板");
    for _ in 0..25 {
        h.advance(Duration::from_millis(20));
        h.frame();
    }

    // 1) Right AI panel must remain completely inside the 1280px window with full width.
    let close_ai = h.get(Role::Button, "收起 AI 面板").rect();
    let ai_input = h.get(Role::MultilineTextInput, "AI 输入框").rect();
    assert!(
        close_ai.x + close_ai.w <= 1280.0,
        "AI header close button must not be clipped off-screen: {close_ai:?}"
    );
    assert!(
        ai_input.x + ai_input.w <= 1280.0 && ai_input.w >= 240.0,
        "AI composer input must fit inside window with full panel width: {ai_input:?}"
    );
    let stat0 = h.get(Role::Label, "已识别站点").rect();
    let stat3 = h.get(Role::Label, "最高置信站点").rect();
    assert!(
        (stat0.y - stat3.y).abs() < 1.0,
        "stat cards in the same grid row should be top-aligned: stat0={stat0:?}, stat3={stat3:?}"
    );

    // 2) Status bar hides code-editor metrics (`JavaScript`) in Plugin Render tab and shows them when editing `index.js`.
    assert!(
        h.find(Role::Label, "JavaScript").is_none(),
        "status bar should hide code-editor language indicator in plugin Render tab"
    );
    h.app.open_path(plugin_path.join("index.js"));
    h.frame();
    assert!(
        h.find(Role::Label, "JavaScript").is_some(),
        "status bar should show JavaScript indicator when editing index.js directly"
    );
}

#[test]
fn plugin_multi_level_context_menus_work_across_proxy_folder_editor_and_selection() {
    use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
    use floatsuite_proxy::InterceptedRequest;

    let dir = tempfile::tempdir().expect("tempdir");
    let plugins_dir = dir.path().join(".floatsuite/plugins");
    fs::create_dir_all(&plugins_dir).expect("plugins dir");
    fs::create_dir_all(dir.path().join("src_dir")).expect("src_dir");
    let sample_file = dir.path().join("src_dir/note.txt");
    fs::write(&sample_file, "hello SGVsbG8= world").expect("write note.txt");

    let multi_bundle = plugins_dir.join("multi-menu.plugin");
    fs::create_dir_all(&multi_bundle).expect("multi-menu bundle");
    fs::write(
        multi_bundle.join("index.js"),
        r#"
export const manifest = {
  id: "multi-menu",
  name: "安全工具箱",
  version: "1.0.0",
  actions: [
    {
      id: "proxy_sign",
      title: "注入拦截签名头",
      group: ["签名工具"],
      targets: ["proxy"],
    },
    {
      id: "folder_scan",
      title: "记录目录路径",
      group: ["目录工具"],
      targets: ["folder"],
    },
    {
      id: "editor_decode",
      title: "解码选中文本",
      group: ["编解码"],
      requiresSelection: true,
      targets: ["editor"],
    },
  ],
};

export function onAction(actionId, ctx) {
  if (actionId === "proxy_sign") {
    return {
      replaceProxy: {
        headers: { "X-Proxy-Plugin": "signed" },
      },
      notify: "proxy-signed-ok",
    };
  }
  if (actionId === "folder_scan") {
    return {
      notify: `folder:${ctx.folder.name}:${ctx.folder.relativePath}`,
    };
  }
  if (actionId === "editor_decode") {
    const out = fs.encoding.utf8Decode(fs.encoding.base64Decode(ctx.selection.trim()));
    return {
      notify: `decoded:${out}`,
    };
  }
}
"#,
    )
    .expect("write multi-menu plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "multi-menu")
    });

    // 1) Proxy queue row right-click -> `插件 ▸ 安全工具箱 ▸ 签名工具 ▸ 注入拦截签名头` -> replaceProxy
    h.app.proxy.running = true;
    h.app.proxy.intercept_enabled = true;
    h.app.proxy.queue.push(InterceptedRequest {
        id: 1,
        direction: floatsuite_proxy::InterceptDirection::Request,
        received_at_ms: 1_700_000_000_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "pay.example.test".to_owned(),
            port: 443,
        },
        head_text: "POST /v1/pay HTTP/1.1\r\nHost: pay.example.test".to_owned(),
        body: RequestBody::Utf8("{\"a\":1}".to_owned()),
        original_wire: b"POST /v1/pay HTTP/1.1\r\nHost: pay.example.test\r\n\r\n{\"a\":1}"
            .to_vec(),
        was_chunked: false,
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.proxy.queue.push(InterceptedRequest {
        id: 2,
        direction: floatsuite_proxy::InterceptDirection::Request,
        received_at_ms: 1_700_000_001_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "other.example.test".to_owned(),
            port: 443,
        },
        head_text: "GET /v2/status HTTP/1.1\r\nHost: other.example.test".to_owned(),
        body: RequestBody::Utf8(String::new()),
        original_wire: b"GET /v2/status HTTP/1.1\r\nHost: other.example.test\r\n\r\n".to_vec(),
        was_chunked: false,
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.open_proxy_tab();
    h.app.select_intercept(1);
    h.frame();

    // Right-click unselected row #2 while row #1 is clean -> auto-selects #2 and applies replaceProxy
    h.secondary_click(Role::Label, "https://other.example.test/v2/status");
    h.frame();
    h.click(Role::MenuItem, "插件");
    h.frame();
    h.click(Role::MenuItem, "安全工具箱");
    h.frame();
    h.click(Role::MenuItem, "签名工具");
    h.frame();
    h.click(Role::MenuItem, "注入拦截签名头");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.status_message.as_deref() == Some("proxy-signed-ok")
    });
    assert_eq!(h.app.proxy.editor_req_id, Some(2));
    assert!(h.app.proxy.editor_dirty);
    assert!(h.app.proxy.editor_head.contains("X-Proxy-Plugin: signed"));

    // Dirty protection: row #2 is now dirty; right-clicking row #1 with replaceProxy must NOT clobber #2!
    h.secondary_click(Role::Label, "https://pay.example.test/v1/pay");
    h.frame();
    h.click(Role::MenuItem, "插件");
    h.frame();
    h.click(Role::MenuItem, "安全工具箱");
    h.frame();
    h.click(Role::MenuItem, "签名工具");
    h.frame();
    h.click(Role::MenuItem, "注入拦截签名头");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.status_message.as_deref().is_some_and(|s| s.contains("proxy-signed-ok"))
    });
    assert_eq!(
        h.app.proxy.editor_req_id,
        Some(2),
        "dirty editor on row #2 must not be overwritten by replaceProxy targeting row #1"
    );

    // 2) Sidebar Folder right-click -> `插件 ▸ 安全工具箱 ▸ 目录工具 ▸ 记录目录路径`
    h.secondary_click(Role::TreeItem, "src_dir");
    h.frame();
    h.click(Role::MenuItem, "插件");
    h.frame();
    h.click(Role::MenuItem, "安全工具箱");
    h.frame();
    h.click(Role::MenuItem, "目录工具");
    h.frame();
    h.click(Role::MenuItem, "记录目录路径");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.status_message.as_deref() == Some("folder:src_dir:src_dir")
    });

    // 3) Code editor right-click with selection -> passes `ctx.selection` and decodes Base64
    h.app.open_path(sample_file);
    h.frame();
    let file_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(floatsuite_app::state::TabKind::File(fid)) => fid,
        other => panic!("expected File tab, got {other:?}"),
    };
    if let Some(f) = h.app.files.get_mut(&file_id) {
        // Select "SGVsbG8=" inside "hello SGVsbG8= world"
        f.anchor = 6;
        f.cursor = 14;
    }
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "文件内容 note.txt");
    h.frame();
    h.click(Role::MenuItem, "插件");
    h.frame();
    h.click(Role::MenuItem, "安全工具箱");
    h.frame();
    h.click(Role::MenuItem, "编解码");
    h.frame();
    h.click(Role::MenuItem, "解码选中文本");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.status_message.as_deref() == Some("decoded:Hello")
    });
}

#[test]
fn plugin_sqlite_data_dir_persists_isolates_workspaces_and_previews_in_sqlite_viewer() {
    let ws_a = tempfile::tempdir().expect("ws_a");
    let ws_b = tempfile::tempdir().expect("ws_b");

    let plugin_source = r#"
export const manifest = {
  id: "sqlite-demo",
  name: "SQLite 持久化测试",
  version: "1.0.0",
};

export function render(ctx) {
  const meta = floatsuite.data.readJson("meta.json", { token: "" });
  const token = meta.token || "";
  const rows = floatsuite.data.readJsonl("findings.jsonl");
  const count = rows.length;
  let customCount = 0;
  if (floatsuite.data.exists("findings.db")) {
    const db = floatsuite.data.sqlite("findings.db");
    const hasCustom = db.tables().includes("hosts");
    customCount = hasCustom
      ? (db.queryOne("SELECT COUNT(*) AS c FROM hosts")?.c || 0)
      : 0;
  }
  return {
    title: "SQLite 持久化测试",
    body: [
      { type: "text", text: `state=${token};count=${count};custom=${customCount}` },
      { type: "button", id: "write_sample", label: "写入测试数据", variant: "primary" },
      {
        type: "table",
        columns: [
          { key: "host", title: "Host" },
          { key: "summary", title: "摘要" },
        ],
        rows: rows.map((r, idx) => ({
          id: String(idx + 1),
          cells: { host: r.host, summary: r.summary },
        })),
      },
    ],
  };
}

export function onEvent(eventId, payload, ctx) {
  if (eventId === "write_sample") {
    floatsuite.data.writeJson("meta.json", { token: "ws-a-secret" });
    floatsuite.data.appendJsonl("findings.jsonl", {
      kind: "finding",
      host: "shiro.example.test",
      path: "/login",
      title: "Shiro 指纹",
      summary: "rememberMe=deleteMe",
      tags: ["shiro", "high"],
      data: { severity: "high", cookie: "rememberMe=deleteMe" },
    });
    const db = floatsuite.data.sqlite("findings.db");
    db.exec(
      "CREATE TABLE IF NOT EXISTS hosts (host TEXT PRIMARY KEY, vuln INTEGER NOT NULL DEFAULT 0, hits INTEGER NOT NULL DEFAULT 0, summary TEXT)"
    );
    db.exec(
      "INSERT OR REPLACE INTO hosts (host, vuln, hits, summary) VALUES (?, ?, ?, ?)",
      ["custom-shiro.example.test", 1, 9, "rememberMe=deleteMe"]
    );
    return { notify: "sqlite-demo-written" };
  }
}
"#;

    let plugins_a = ws_a.path().join(".floatsuite/plugins");
    let plugin_a_path = plugins_a.join("sqlite-demo.plugin");
    fs::create_dir_all(&plugin_a_path).expect("plugin_a bundle");
    fs::write(plugin_a_path.join("index.js"), plugin_source).expect("write plugin a");

    let plugins_b = ws_b.path().join(".floatsuite/plugins");
    let plugin_b_path = plugins_b.join("sqlite-demo.plugin");
    fs::create_dir_all(&plugin_b_path).expect("plugin_b bundle");
    fs::write(plugin_b_path.join("index.js"), plugin_source).expect("write plugin b");

    // 1) Open workspace A: legacy data.db is NOT created; `.floatsuite/data` directory exists and appears in sidebar.
    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(ws_a.path().to_path_buf())),
    );
    assert!(!ws_a.path().join(".floatsuite/data.db").exists());
    assert!(ws_a.path().join(".floatsuite/data").is_dir());
    assert!(
        !tree_item_centers(&h, "data").is_empty(),
        "sidebar should list .floatsuite/data directory"
    );

    // 2) Open the plugin page and click "写入测试数据" to write JSON + JSONL + per-plugin SQLite DB.
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "sqlite-demo")
    });
    h.app.open_path(plugin_a_path.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "写入测试数据").is_some()
    });
    h.click(Role::Button, "写入测试数据");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.status_message.as_deref() == Some("sqlite-demo-written")
            && h.find(Role::Label, "state=ws-a-secret;count=1;custom=1").is_some()
    });
    let plugin_db_path = ws_a.path().join(".floatsuite/data/sqlite-demo/findings.db");
    assert!(plugin_db_path.is_file(), "per-plugin SQLite DB must exist");
    assert!(ws_a.path().join(".floatsuite/data/sqlite-demo/meta.json").is_file());
    assert!(ws_a.path().join(".floatsuite/data/sqlite-demo/findings.jsonl").is_file());
    assert!(!ws_a.path().join(".floatsuite/data.db").exists());

    // 3) Open `.floatsuite/data/sqlite-demo/findings.db` -> opens read-only Winc SQLite viewer (`TabKind::Database`).
    h.app.open_path(plugin_db_path);
    let db_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::Database(id)) => id,
        other => panic!("expected TabKind::Database, got {other:?}"),
    };
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .databases
            .get(&db_id)
            .is_some_and(|db| db.schema.is_some() && !db.page_loading && db.page.is_some())
    });
    // Opening `findings.db` auto-selects the plugin's `hosts` table (no forced prefix!) and
    // omits the empty bottom detail inspector until a row is selected.
    assert_eq!(
        h.app
            .databases
            .get(&db_id)
            .and_then(|db| db.selected_table.as_deref()),
        Some("hosts"),
        "SQLite viewer should auto-select the plugin's hosts table"
    );
    assert!(
        h.find(Role::Button, "复制整行 JSON").is_none(),
        "row detail inspector should stay hidden until a row is clicked"
    );
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name() == Some("hosts")),
        "hosts table should appear in SQLite viewer"
    );
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name() == Some("custom-shiro.example.test"))
    );

    let row_center = h
        .all(Role::Label)
        .into_iter()
        .find(|el| el.name() == Some("custom-shiro.example.test"))
        .expect("custom-shiro.example.test row label")
        .center();

    // Select row -> lower detail inspector appears -> Copy full row JSON works -> Close dismisses.
    h.click_at(row_center);
    h.frame();
    assert!(h.find(Role::Button, "复制整行 JSON").is_some());
    let copy_out = h.click(Role::Button, "复制整行 JSON");
    let copied = copy_out
        .clipboard
        .as_deref()
        .expect("copy row JSON should populate clipboard");
    let parsed_row: serde_json::Value =
        serde_json::from_str(copied).expect("copied row must be valid JSON");
    assert_eq!(parsed_row["host"], "custom-shiro.example.test");
    assert_eq!(parsed_row["summary"], "rememberMe=deleteMe");
    h.click(Role::Button, "关闭行详情");
    h.frame();
    assert!(
        h.find(Role::Button, "复制整行 JSON").is_none(),
        "closing row detail inspector should return to full-height table"
    );

    // Switch to Schema view (`结构`) and verify CREATE TABLE DDL is displayed.
    h.click(Role::Button, "SQLite 结构视图");
    h.frame();
    assert!(
        h.app
            .databases
            .get(&db_id)
            .is_some_and(|db| db.mode == floatsuite_app::state::SqliteViewMode::Schema)
    );
    assert!(
        h.app
            .databases
            .get(&db_id)
            .and_then(|db| db.schema.as_ref())
            .and_then(|s| s.tables.iter().find(|t| t.name == "hosts"))
            .is_some_and(|t| t.sql.contains("CREATE TABLE"))
    );

    // Switch back to Data view and filter via search input.
    h.click(Role::Button, "SQLite 数据视图");
    h.frame();
    h.click(Role::TextInput, "SQLite 搜索框");
    h.type_text("no-such-host");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.databases.get(&db_id).is_some_and(|db| {
            !db.page_loading && db.page.as_ref().is_some_and(|p| p.total_rows == 0)
        })
    });
    assert!(
        !h.all(Role::Label)
            .into_iter()
            .any(|el| el.name() == Some("custom-shiro.example.test"))
    );

    // 4) Corrupt `.db` file opens cleanly with an error alert instead of panicking.
    let corrupt_db = ws_a.path().join("broken.sqlite");
    fs::write(&corrupt_db, b"definitely-not-a-sqlite-header").expect("write broken.sqlite");
    h.app.open_path(corrupt_db);
    let corrupt_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::Database(id)) => id,
        other => panic!("expected TabKind::Database for broken.sqlite, got {other:?}"),
    };
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .databases
            .get(&corrupt_id)
            .is_some_and(|db| !db.schema_loading && db.error.is_some())
    });
    h.frame();
    assert!(h.find(Role::Button, "重试").is_some());

    drop(h);

    // 5) Reopen workspace A in a fresh app instance -> fs.state & fs.records survive restart.
    let mut h_reopen = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(ws_a.path().to_path_buf())),
    );
    pump_until(&mut h_reopen, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "sqlite-demo")
    });
    h_reopen.app.open_path(plugin_a_path);
    pump_until(&mut h_reopen, Duration::from_secs(3), |h| {
        h.find(Role::Label, "state=ws-a-secret;count=1;custom=1").is_some()
    });
    assert!(h_reopen.find(Role::Label, "shiro.example.test").is_some());

    // 6) Switch to workspace B -> trust it and verify workspace data is cleanly isolated (`state=;count=0;custom=0`).
    h_reopen
        .app
        .open_workspace(ws_b.path().to_path_buf())
        .expect("open ws_b");
    h_reopen.app.trust_current_workspace();
    pump_until(&mut h_reopen, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "sqlite-demo")
    });
    h_reopen.app.open_path(plugin_b_path);
    pump_until(&mut h_reopen, Duration::from_secs(3), |h| {
        h.find(Role::Label, "state=;count=0;custom=0").is_some()
    });
}

#[test]
fn ai_sidebar_supports_queue_follow_up_interrupt_steer_and_clipboard_image_paste() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex, mpsc};

    // Valid 1x1 opaque red PNG
    const RED_1X1_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
        0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
        0x00, 0x90, 0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78,
        0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xc9, 0xfe, 0x92,
        0xef, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ai");
    let addr = listener.local_addr().expect("local addr");
    let captured_bodies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&captured_bodies);

    let (release_req1_tx, release_req1_rx) = mpsc::channel::<()>();
    let (release_req2_tx, release_req2_rx) = mpsc::channel::<()>();

    let server_thread = std::thread::spawn(move || {
        let mut turn = 0usize;
        while turn < 3 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut content_len = 0usize;
            let mut header_end = None;
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && raw.len() >= end + content_len
                {
                    break;
                }
            }
            let req_line = String::from_utf8_lossy(&raw)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            if req_line.starts_with("GET ") {
                let body = r#"{"data":[{"id":"vision-demo"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                continue;
            }
            turn += 1;
            if let Some(end) = header_end
                && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw[end..])
            {
                bodies_srv.lock().expect("lock").push(val);
            }

            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.flush();

            match turn {
                1 => {
                    let c1 = "data: {\"choices\":[{\"delta\":{\"content\":\"收到图片分析\"}}]}\n\n";
                    let _ = stream.write_all(c1.as_bytes());
                    let _ = stream.flush();
                    let _ = release_req1_rx.recv_timeout(Duration::from_secs(5));
                    let _ = stream.write_all(b"data: [DONE]\n\n");
                    let _ = stream.flush();
                }
                2 => {
                    let c1 = "data: {\"choices\":[{\"delta\":{\"content\":\"旧方向半截回复\"}}]}\n\n";
                    let _ = stream.write_all(c1.as_bytes());
                    let _ = stream.flush();
                    let _ = release_req2_rx.recv_timeout(Duration::from_secs(5));
                    let _ = stream.write_all(b"data: [DONE]\n\n");
                    let _ = stream.flush();
                }
                _ => {
                    let c1 = "data: {\"choices\":[{\"delta\":{\"content\":\"已按表格重构完成\"}}]}\n\n";
                    let _ = stream.write_all(c1.as_bytes());
                    let _ = stream.write_all(b"data: [DONE]\n\n");
                    let _ = stream.flush();
                }
            }
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.global_dir.config.ai_base_url = format!("http://{addr}/v1");
    app.global_dir.config.ai_api_key = "sk-test".to_owned();
    app.global_dir.config.ai_model = "vision-demo".to_owned();
    app.global_dir.config.ai_max_tokens = 2048;
    app.global_dir.save_ai_config().expect("save ai.toml");
    app.reload_global_config().expect("reload global");

    let mut h = Harness::with(Setup::new().size(1360, 860), app);
    h.click(Role::Button, "切换 AI 面板");
    for _ in 0..25 {
        h.advance(Duration::from_millis(20));
        h.frame();
    }

    // 1) Paste a clipboard image via Cmd/Ctrl+V into the focused AI composer -> thumbnail chip appears.
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.app.clipboard.set_headless_image(Some(
        cpui::ClipboardImage::from_png(RED_1X1_PNG.to_vec()).expect("valid png"),
    ));
    h.shortcut(Shortcut::command('v'));
    h.frame();
    assert_eq!(h.app.ai.pending_images.len(), 1);
    assert!(h.find(Role::Label, "剪贴板图片 1×1").is_some());
    let pending_thumb = h.get(Role::Image, "待发图片缩略图").rect();
    assert!(
        pending_thumb.w >= 33.0 && pending_thumb.h >= 33.0,
        "pending image thumbnail must have non-zero clipped width/height: {pending_thumb:?}"
    );

    // Type text and press Enter to send the multimodal message (turn 1).
    h.type_text("分析这张报错图");
    h.key(Key::Enter);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.ai.sending
            && h.app
                .ai
                .messages
                .last()
                .is_some_and(|m| m.content.contains("收到图片分析"))
    });
    assert!(h.app.ai.pending_images.is_empty());
    let sent_thumb = h.get(Role::Image, "消息图片缩略图").rect();
    assert!(
        sent_thumb.w >= 40.0 && sent_thumb.h >= 50.0,
        "sent user bubble image thumbnail must render with non-zero width/height: {sent_thumb:?}"
    );

    // 2) While turn 1 is streaming, type a follow-up and press Enter (Option 2: queues without interrupting).
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.type_text("排队补问：顺便给个示例");
    h.key(Key::Enter);
    h.frame();
    assert!(h.app.ai.sending, "plain Enter during streaming must NOT interrupt turn 1");
    assert_eq!(h.app.ai.queued_prompts.len(), 1);
    assert!(h.find(Role::Label, "待发送队列 (1)").is_some());

    // Let turn 1 finish -> queued follow-up automatically dispatches as turn 2!
    let _ = release_req1_tx.send(());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.ai.queued_prompts.is_empty()
            && h.app.ai.sending
            && h.app
                .ai
                .messages
                .last()
                .is_some_and(|m| m.content.contains("旧方向半截回复"))
    });

    // 3) While turn 2 is streaming partial output, type a steer prompt and click "立即打断并插入发送".
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.type_text("立即改为表格");
    h.frame();
    h.click(Role::Button, "立即打断并插入发送");
    let _ = release_req2_tx.send(());

    pump_until(&mut h, Duration::from_secs(3), |h| {
        !h.app.ai.sending
            && h.app
                .ai
                .messages
                .last()
                .is_some_and(|m| m.content.contains("已按表格重构完成"))
    });
    h.frame();

    // Interrupted assistant turn keeps its partial content and displays the "已打断" badge.
    assert!(
        h.app
            .ai
            .messages
            .iter()
            .any(|m| m.content.contains("旧方向半截回复") && m.interrupted),
        "steered partial assistant reply must be marked interrupted"
    );
    assert!(h.find(Role::Label, "已打断").is_some());

    let _ = server_thread.join();

    // Verify all 3 OpenAI wire payloads:
    let bodies = captured_bodies.lock().expect("lock");
    assert_eq!(bodies.len(), 3, "expected 3 AI chat requests");

    // Turn 1 carried standard multimodal text + base64 PNG image_url
    let t1_user = bodies[0]["messages"]
        .as_array()
        .expect("t1 messages")
        .last()
        .expect("t1 user");
    let t1_parts = t1_user["content"].as_array().expect("multimodal content array");
    assert_eq!(t1_parts[0]["type"], "text");
    assert_eq!(t1_parts[0]["text"], "分析这张报错图");
    assert_eq!(t1_parts[1]["type"], "image_url");
    assert!(
        t1_parts[1]["image_url"]["url"]
            .as_str()
            .is_some_and(|u| u.starts_with("data:image/png;base64,"))
    );

    // Turn 2 carried the auto-drained queued prompt
    let t2_user = bodies[1]["messages"]
        .as_array()
        .expect("t2 messages")
        .last()
        .expect("t2 user");
    assert_eq!(t2_user["content"], "排队补问：顺便给个示例");

    // Turn 3 carried both the partial interrupted assistant output and the new steer message
    let t3_msgs = bodies[2]["messages"].as_array().expect("t3 messages");
    assert!(t3_msgs.iter().any(|m| m["role"] == "assistant" && m["content"] == "旧方向半截回复"));
    assert_eq!(t3_msgs.last().unwrap()["content"], "立即改为表格");
}

#[test]
fn ai_sessions_persist_auto_resume_and_agent_tools_read_edit_write_hot_reload() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock agent ai");
    let addr = listener.local_addr().expect("local addr");
    let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    let server_thread = std::thread::spawn(move || {
        let mut post_count = 0usize;
        // Session 1: 3 POST rounds (read_file -> edit_file -> final summary)
        // Session 2: 1 POST round (plain reply)
        while post_count < 4 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut content_len = 0usize;
            let mut header_end = None;
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && raw.len() >= end + content_len
                {
                    break;
                }
            }
            let req_line = String::from_utf8_lossy(&raw)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            if req_line.starts_with("GET ") {
                let body = r#"{"data":[{"id":"agent-model"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                continue;
            }
            post_count += 1;
            if let Some(end) = header_end
                && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw[end..])
            {
                cap_srv.lock().expect("lock").push(val);
            }

            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
            match post_count {
                1 => {
                    // Round 1: stream a split tool_call to read_file
                    let c1 = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_r1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\".floatsuite/plugins/\"}}]}}]}\n\n";
                    let c2 = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"shiro-demo.plugin/index.js\\\"}\"}}]}}]}\n\n";
                    let _ = stream.write_all(c1.as_bytes());
                    let _ = stream.write_all(c2.as_bytes());
                    let _ = stream.write_all(b"data: [DONE]\n\n");
                }
                2 => {
                    // Round 2: call edit_file to bump plugin version from 1.0.0 -> 2.0.0
                    let args = serde_json::json!({
                        "path": ".floatsuite/plugins/shiro-demo.plugin/index.js",
                        "target": "version: \"1.0.0\"",
                        "replacement": "version: \"2.0.0\""
                    })
                    .to_string();
                    let ev = serde_json::json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_e1",
                                    "type": "function",
                                    "function": {
                                        "name": "edit_file",
                                        "arguments": args
                                    }
                                }]
                            }
                        }]
                    });
                    let line = format!("data: {ev}\n\ndata: [DONE]\n\n");
                    let _ = stream.write_all(line.as_bytes());
                }
                3 => {
                    // Round 3: final assistant text
                    let _ = stream.write_all(
                        b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe5\xb7\xb2\xe5\xb0\x86 shiro-demo.plugin \xe5\x8d\x87\xe7\xba\xa7\xe5\x88\xb0 2.0.0\"}}]}\n\ndata: [DONE]\n\n",
                    );
                }
                _ => {
                    // Session 2 reply
                    let _ = stream.write_all(
                        b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe7\xac\xac\xe4\xba\x8c\xe4\xb8\xaa\xe4\xbc\x9a\xe8\xaf\x9d\xe5\xb7\xb2\xe5\x9b\x9e\xe5\xa4\x8d\"}}]}\n\ndata: [DONE]\n\n",
                    );
                }
            }
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let plugins_dir = dir.path().join(".floatsuite/plugins");
    fs::create_dir_all(&plugins_dir).expect("plugins dir");
    let plugin_bundle = plugins_dir.join("shiro-demo.plugin");
    fs::create_dir_all(&plugin_bundle).expect("shiro-demo bundle");
    let plugin_path = plugin_bundle.join("index.js");
    fs::write(
        &plugin_path,
        "export const manifest = { id: \"shiro-demo\", name: \"Shiro Demo\", version: \"1.0.0\" };\n",
    )
    .expect("write shiro-demo.plugin/index.js");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.global_dir.config.ai_base_url = format!("http://{addr}/v1");
    app.global_dir.config.ai_api_key = "sk-test".to_owned();
    app.global_dir.config.ai_model = "agent-model".to_owned();
    app.global_dir.config.ai_max_tokens = 2048;
    app.global_dir.save_ai_config().expect("save ai.toml");
    app.reload_global_config().expect("reload global");

    let mut h = Harness::with(Setup::new().size(1360, 860), app);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "shiro-demo" && p.manifest.version == "1.0.0")
    });

    h.click(Role::Button, "切换 AI 面板");
    for _ in 0..25 {
        h.advance(Duration::from_millis(20));
        h.frame();
    }

    // 1) Ask AI to update the workspace plugin -> triggers read_file -> edit_file -> hot reload!
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.type_text("把 shiro-demo 插件升级到 2.0.0");
    h.key(Key::Enter);

    pump_until(&mut h, Duration::from_secs(5), |h| {
        !h.app.ai.sending
            && h.app
                .ai
                .messages
                .last()
                .is_some_and(|m| m.content.contains("2.0.0"))
            && h.app
                .plugins
                .list
                .iter()
                .any(|p| p.manifest.id == "shiro-demo" && p.manifest.version == "2.0.0")
    });
    h.frame();

    // Verify tool calls are shown and file on disk was edited
    assert!(
        fs::read_to_string(&plugin_path)
            .expect("read updated plugin")
            .contains("version: \"2.0.0\"")
    );
    assert!(
        h.app
            .ai
            .messages
            .last()
            .is_some_and(|m| m.tool_calls.len() == 2 && m.tool_calls.iter().all(|c| c.ok && c.done))
    );
    assert!(h.find(Role::Button, "切换执行过程").is_some());
    h.click(Role::Button, "切换执行过程");
    h.frame();
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|n| n.name() == Some(".floatsuite/plugins/shiro-demo.plugin/index.js")),
        "expanded execution trace must show edited plugin path"
    );

    // Wait for Session 1 to persist to data.db
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.ai.active_session_id.is_some() && !h.app.ai.sessions.is_empty()
    });
    let session1_id = h.app.ai.active_session_id.expect("session 1 id");

    // 2) Click "+ 新建会话" and start Session 2
    h.click(Role::Button, "新建 AI 会话");
    h.frame();
    assert!(h.app.ai.messages.is_empty());
    assert!(h.app.ai.active_session_id.is_none());

    h.click(Role::MultilineTextInput, "AI 输入框");
    h.type_text("第二个新会话测试");
    h.key(Key::Enter);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        !h.app.ai.sending
            && h.app
                .ai
                .messages
                .last()
                .is_some_and(|m| m.content.contains("第二个会话已回复"))
            && h.app.ai.sessions.len() >= 2
    });
    let session2_id = h.app.ai.active_session_id.expect("session 2 id");
    assert_ne!(session1_id, session2_id);

    // 3) Open History Sessions popover and switch back to Session 1
    h.click(Role::Button, "AI 历史会话");
    h.frame();
    h.click(Role::Label, "把 shiro-demo 插件升级到 2.0.0");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.ai.active_session_id == Some(session1_id)
            && h.app
                .ai
                .messages
                .iter()
                .any(|m| m.content.contains("升级到 2.0.0") && m.tool_calls.len() == 2)
    });

    let _ = server_thread.join();
    drop(h);

    // 4) Reopen workspace in a fresh app instance -> automatically resumes the latest session (Session 2)!
    let mut h_reopen = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h_reopen, Duration::from_secs(3), |h| {
        h.app.ai.active_session_id == Some(session2_id)
            && h.app
                .ai
                .messages
                .iter()
                .any(|m| m.content.contains("第二个会话已回复"))
    });
    assert_eq!(h_reopen.app.ai.sessions.len(), 2);

    // Verify wire requests included `tools` and the `tool` role outputs from read_file & edit_file
    let cap = captured.lock().expect("lock");
    assert_eq!(cap.len(), 4);
    assert!(cap[0]["tools"].as_array().is_some_and(|t| t.len() == 22));
    assert!(
        cap[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool" && m["content"].as_str().is_some_and(|s| s.contains("version: \"1.0.0\"")))
    );
}

#[test]
fn plugin_render_error_one_click_ai_fix_loops_check_plugin_and_recovers() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock fix ai");
    let addr = listener.local_addr().expect("local addr");
    let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    let _server = std::thread::spawn(move || {
        let mut post_count = 0usize;
        // 5 rounds:
        // 1: read_file -> 2: check_plugin (fails with expected a map) -> 3: edit_file (fixes cells)
        // -> 4: check_plugin (passes!) -> 5: final summary
        while post_count < 5 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut content_len = 0usize;
            let mut header_end = None;
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && raw.len() >= end + content_len
                {
                    break;
                }
            }
            let req_line = String::from_utf8_lossy(&raw)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            if req_line.starts_with("GET ") {
                let body = r#"{"data":[{"id":"fix-model"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                continue;
            }
            post_count += 1;
            if let Some(end) = header_end
                && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw[end..])
            {
                cap_srv.lock().expect("lock").push(val);
            }
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
            let emit_call = |id: &str, name: &str, args: serde_json::Value| -> String {
                let ev = serde_json::json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": args.to_string()
                                }
                            }]
                        }
                    }]
                });
                format!("data: {ev}\n\ndata: [DONE]\n\n")
            };
            match post_count {
                1 => {
                    let s = emit_call(
                        "c1",
                        "read_file",
                        serde_json::json!({ "path": ".floatsuite/plugins/broken-table.plugin/index.js" }),
                    );
                    let _ = stream.write_all(s.as_bytes());
                }
                2 => {
                    let s = emit_call(
                        "c2",
                        "check_plugin",
                        serde_json::json!({ "path": ".floatsuite/plugins/broken-table.plugin" }),
                    );
                    let _ = stream.write_all(s.as_bytes());
                }
                3 => {
                    let s = emit_call(
                        "c3",
                        "edit_file",
                        serde_json::json!({
                            "path": ".floatsuite/plugins/broken-table.plugin/index.js",
                            "target": "cells: [\"demo.local\"]",
                            "replacement": "cells: { host: \"demo.local\" }"
                        }),
                    );
                    let _ = stream.write_all(s.as_bytes());
                }
                4 => {
                    let s = emit_call(
                        "c4",
                        "check_plugin",
                        serde_json::json!({ "path": ".floatsuite/plugins/broken-table.plugin" }),
                    );
                    let _ = stream.write_all(s.as_bytes());
                }
                _ => {
                    let _ = stream.write_all(
                        b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe5\xb7\xb2\xe4\xbf\xae\xe5\xa4\x8d table cells \xe6\xa0\xbc\xe5\xbc\x8f\xe5\xb9\xb6\xe9\x80\x9a\xe8\xbf\x87 check_plugin \xe6\xa0\xa1\xe9\xaa\x8c\"}}]}\n\ndata: [DONE]\n\n",
                    );
                }
            }
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let plugins_dir = dir.path().join(".floatsuite/plugins");
    fs::create_dir_all(&plugins_dir).expect("plugins dir");
    let plugin_path = plugins_dir.join("broken-table.plugin");
    fs::create_dir_all(&plugin_path).expect("broken-table bundle");
    fs::write(
        plugin_path.join("index.js"),
        r#"
export const manifest = {
  id: "broken-table",
  name: "Broken Table",
  version: "1.0.0",
  scopes: ["*"]
};
export function render() {
  return {
    title: "Broken Table",
    body: [{
      type: "table",
      columns: [{ key: "host", title: "Host" }],
      rows: [{ id: "1", cells: ["demo.local"] }]
    }]
  };
}
"#,
    )
    .expect("write broken-table.plugin");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.global_dir.config.ai_base_url = format!("http://{addr}/v1");
    app.global_dir.config.ai_api_key = "sk-test".to_owned();
    app.global_dir.config.ai_model = "fix-model".to_owned();
    app.global_dir.config.ai_max_tokens = 2048;
    app.global_dir.save_ai_config().expect("save ai.toml");
    app.reload_global_config().expect("reload global");

    let mut h = Harness::with(Setup::new().size(1360, 860), app);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "broken-table")
    });

    // Open the broken plugin -> render mode shows the error card + "交给 AI 修复" button
    h.app.open_path(plugin_path.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("broken-table")
            .and_then(|st| st.error.as_deref())
            .is_some_and(|e| e.contains("expected a map") && e.contains("<<<"))
    });
    assert!(
        h.find(Role::Button, "交给 AI 修复插件").is_some(),
        "render error banner should offer one-click AI fix button"
    );

    // Click "交给 AI 修复" -> opens AI panel, runs read_file -> check_plugin (fail) -> edit_file -> check_plugin (pass)
    h.click(Role::Button, "交给 AI 修复插件");
    pump_until(&mut h, Duration::from_secs(6), |h| {
        !h.app.ai.sending
            && h.app
                .ai
                .messages
                .iter()
                .any(|m| m.content.contains("通过 check_plugin 校验"))
    });
    assert!(h.app.ai_panel_visible);

    // Hot-reload + re-render automatically recovers the plugin page with zero error!
    pump_until(&mut h, Duration::from_secs(4), |h| {
        h.app
            .plugin_pages
            .get("broken-table")
            .is_some_and(|st| st.error.is_none() && st.page.is_some())
    });

    // Verify tool loop actually returned the failing check_plugin result to round 3 and passing result to round 5
    let cap = captured.lock().expect("lock");
    assert_eq!(cap.len(), 5);
    assert!(cap[2]["messages"].as_array().unwrap().iter().any(|m| {
        m["role"] == "tool"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("\"ok\": false") && s.contains("expected a map"))
    }));
    assert!(cap[4]["messages"].as_array().unwrap().iter().any(|m| {
        m["role"] == "tool"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("\"ok\": true"))
    }));
}

#[test]
fn plugin_free_layout_split_http_view_right_click_menu_and_cross_module_handoff() {
    let dir = tempfile::tempdir().expect("tempdir");
    let plugins_dir = dir.path().join(".floatsuite/plugins");
    fs::create_dir_all(&plugins_dir).expect("plugins dir");

    let scanner_path = plugins_dir.join("shiro-workbench.plugin");
    fs::create_dir_all(&scanner_path).expect("shiro-workbench bundle");
    fs::write(
        scanner_path.join("index.js"),
        r#"
export const manifest = {
  id: "shiro-workbench",
  name: "Shiro 工作台",
  version: "1.0.0",
  scopes: ["*"]
};
export function render(ctx) {
  const picked = floatsuite.data.readJson("state.json", {}).picked || "none";
  return {
    title: "Shiro 工作台",
    layout: "full",
    padding: 8,
    body: [
      {
        type: "split",
        id: "main-split",
        direction: "vertical",
        size: 240,
        first: [
          {
            type: "table",
            id: "hits",
            selectedId: picked,
            selectEvent: "select-hit",
            columns: [
              { key: "host", title: "Host", mono: true },
              { key: "url", title: "URL", mono: true }
            ],
            rows: [{
              id: "hit-1",
              cells: { host: "10.66.66.2", url: "http://10.66.66.2:32772/login" },
              payload: { host: "10.66.66.2" },
              contextMenu: [
                { id: "handoff-exploit", label: "发送到利用插件", payload: { host: "10.66.66.2" } },
                { id: "jump-history", label: "在日志中定位", payload: { host: "10.66.66.2" } },
                { id: "run-poc-term", label: "终端执行探针", payload: { host: "10.66.66.2" } }
              ],
              context: {
                request: {
                  scheme: "http",
                  host: "10.66.66.2",
                  port: 32772,
                  method: "GET",
                  path: "/login",
                  headers: { Cookie: "rememberMe=1" },
                  name: "shiro-hit"
                },
                response: {
                  status: 200,
                  headers: { "Set-Cookie": "rememberMe=deleteMe" },
                  body: "{\"shiro\":true}"
                }
              }
            }]
          }
        ],
        second: [
          {
            type: "tabs",
            id: "inspector-tabs",
            items: [
              {
                id: "req",
                label: "请求详情",
                children: [
                  { type: "text", text: "当前选中: " + picked },
                  {
                    type: "httpView",
                    id: "req-view",
                    title: "选中请求",
                    method: "GET",
                    path: "/login",
                    headers: { Cookie: "rememberMe=1" }
                  }
                ]
              },
              {
                id: "stats",
                label: "指标",
                children: [
                  { type: "progress", label: "覆盖率", value: 80, tone: "accent" },
                  { type: "tags", items: [{ text: "Shiro", tone: "danger" }] }
                ]
              }
            ]
          }
        ]
      }
    ]
  };
}
export function onEvent(eventId, payload) {
  if (eventId === "select-hit") {
    floatsuite.data.writeJson("state.json", { picked: payload.id });
    return { notify: "已选中 " + payload.id };
  }
  if (eventId === "handoff-exploit") {
    return {
      openPlugin: {
        pluginId: "exploit-helper",
        eventId: "receive-target",
        payload: { host: payload.host }
      }
    };
  }
  if (eventId === "jump-history") {
    return { openHistory: { search: payload.host } };
  }
  if (eventId === "run-poc-term") {
    return { sendToTerminal: { command: "echo shiro-" + payload.host, run: false } };
  }
}
"#,
    )
    .expect("write shiro-workbench.plugin");

    let helper_path = plugins_dir.join("exploit-helper.plugin");
    fs::create_dir_all(&helper_path).expect("exploit-helper bundle");
    fs::write(
        helper_path.join("index.js"),
        r#"
export const manifest = {
  id: "exploit-helper",
  name: "利用辅助",
  version: "1.0.0",
  scopes: [],
  actions: [
    { id: "check-key", title: "密钥爆破检查", targets: ["history"] }
  ]
};
export function onAction(actionId, ctx) {
  if (actionId === "check-key") {
    return { notify: "跨插件动作收到 " + (ctx.request ? ctx.request.host : "none") };
  }
}
export function render() {
  const target = floatsuite.data.readJson("state.json", {}).target || "(empty)";
  return {
    title: "利用辅助",
    body: [{ type: "text", text: "接收到的目标: " + target }]
  };
}
export function onEvent(eventId, payload) {
  if (eventId === "receive-target") {
    floatsuite.data.writeJson("state.json", { target: payload.host });
    return { notify: "已接收目标 " + payload.host };
  }
}
"#,
    )
    .expect("write exploit-helper.plugin");

    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "shiro-workbench")
            && h.app
                .plugins
                .list
                .iter()
                .any(|p| p.manifest.id == "exploit-helper")
    });

    // 1) Open shiro-workbench.plugin -> renders full layout + split + table + tabs + httpView
    h.app.open_path(scanner_path.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("shiro-workbench")
            .is_some_and(|st| st.error.is_none() && st.page.is_some())
    });
    h.frame();
    assert!(h.find(Role::Label, "10.66.66.2").is_some());
    assert!(h.find(Role::Label, "当前选中: none").is_some());

    // 2) Click table row -> triggers selectEvent and updates bottom pane!
    h.click(Role::Label, "10.66.66.2");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "当前选中: hit-1").is_some()
    });

    // 3) Right-click table row -> custom menu + built-in module items + other plugin menu!
    h.secondary_click(Role::Label, "10.66.66.2");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "发送到利用插件").is_some(),
        "custom plugin contextMenu item missing"
    );
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_some(),
        "built-in Send to Repeater missing"
    );
    assert!(
        h.find(Role::MenuItem, "发送到 AI 助手").is_some(),
        "built-in Send to AI missing"
    );
    assert!(
        h.find(Role::MenuItem, "发送 cURL 到终端").is_some(),
        "built-in Send to Terminal missing"
    );
    assert!(
        h.find(Role::MenuItem, "在 History 中筛选").is_some(),
        "built-in Filter History missing"
    );
    assert!(
        h.find(Role::MenuItem, "插件").is_some(),
        "other installed plugins submenu missing"
    );

    // 4) Execute another plugin's onAction directly from the plugin page row's right-click menu!
    h.click(Role::MenuItem, "插件");
    h.frame();
    h.click(Role::MenuItem, "利用辅助 · 密钥爆破检查");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .status_message
            .as_deref()
            .is_some_and(|s| s.contains("跨插件动作收到 10.66.66.2"))
    });

    // 5) Right-click row -> "发送到 Repeater" opens new Repeater tab with exact target & Cookie
    h.secondary_click(Role::Label, "10.66.66.2");
    h.frame();
    h.click(Role::MenuItem, "保存为 Request");
    h.frame();
    let active_rep = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind);
    assert!(matches!(active_rep, Some(TabKind::Repeater(_))));
    if let Some(TabKind::Repeater(rid)) = active_rep {
        let rep = h.app.repeaters.get(&rid).expect("repeater state");
        assert_eq!(rep.host, "10.66.66.2");
        assert_eq!(rep.port, "32772");
        assert!(rep.head_text.contains("Cookie: rememberMe=1"));
    }

    // 6) Return to shiro-workbench, right-click row -> "发送到 AI 助手" opens AI panel with context attached
    h.app.open_path(scanner_path.clone());
    h.frame();
    h.secondary_click(Role::Label, "10.66.66.2");
    h.frame();
    h.click(Role::MenuItem, "发送到 AI 助手");
    h.frame();
    assert!(h.app.ai_panel_visible);
    assert!(
        h.app
            .ai
            .attached_context
            .as_ref()
            .is_some_and(|c| c.payload.contains("rememberMe=1") && c.payload.contains("deleteMe"))
    );

    // 7) Right-click row -> custom "发送到利用插件" -> triggers openPlugin handoff to exploit-helper!
    h.secondary_click(Role::Label, "10.66.66.2");
    h.frame();
    h.click(Role::MenuItem, "发送到利用插件");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "接收到的目标: 10.66.66.2").is_some()
    });

    // 8) Verify sendToTerminal and openHistory via custom context menu items too
    h.app.open_path(scanner_path.clone());
    h.frame();
    h.secondary_click(Role::Label, "10.66.66.2");
    h.frame();
    h.click(Role::MenuItem, "终端执行探针");
    pump_until(&mut h, Duration::from_secs(2), |h| {
        h.app.bottom_terminal_open
    });

    h.secondary_click(Role::Label, "10.66.66.2");
    h.frame();
    h.click(Role::MenuItem, "在日志中定位");
    pump_until(&mut h, Duration::from_secs(2), |h| {
        h.app.history.filter.search == "10.66.66.2"
    });
}

#[test]
fn plugin_bundle_dir_resources_and_chevron_only_expand_in_sidebar() {
    let dir = tempfile::tempdir().expect("tempdir");
    let plugins_dir = dir.path().join(".floatsuite/plugins");
    let bundle_dir = plugins_dir.join("shiro-pack.plugin");
    fs::create_dir_all(&bundle_dir).expect("bundle dir");
    fs::write(bundle_dir.join("keys.txt"), "default-key-1\ndefault-key-2\n").expect("keys.txt");
    fs::write(
        bundle_dir.join("index.js"),
        r#"
const KEYS = fs.bundle.readText("keys.txt").trim().split("\n");
export const manifest = {
  id: "shiro-pack",
  name: "Shiro 资源包",
  version: "1.0.0",
  scopes: ["*"]
};
export function render() {
  return {
    title: "Shiro 资源包",
    body: [{ type: "text", text: "已加载密钥 " + KEYS.length + " 条" }]
  };
}
"#,
    )
    .expect("index.js");

    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("docs dir");
    fs::write(docs_dir.join("readme.md"), "# hello\n").expect("readme");

    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "shiro-pack")
    });

    // Expand .floatsuite/plugins so shiro-pack.plugin is visible in the sidebar
    h.app.tree_expanded.insert(plugins_dir.clone());
    h.frame();
    assert!(!h.app.tree_expanded.contains(&bundle_dir));
    assert!(!h.app.tree_expanded.contains(&docs_dir));

    // 1) Ordinary folder `docs`: clicking the row still toggles expand (unchanged behavior!)
    h.click(Role::TreeItem, "docs");
    h.frame();
    assert!(
        h.app.tree_expanded.contains(&docs_dir),
        "ordinary folder single-click should still expand as before"
    );

    // 2) Designated package directory `shiro-pack.plugin`:
    //    Clicking the row selects & opens the plugin Render page WITHOUT expanding the directory!
    let pkg_node = h
        .find(Role::TreeItem, "shiro-pack.plugin")
        .expect("shiro-pack.plugin tree item");
    let pkg_rect = pkg_node.rect();
    // Click near the right/center of the row (away from the leading disclosure chevron)
    h.click_at((
        pkg_rect.x + pkg_rect.w * 0.6,
        pkg_rect.y + pkg_rect.h * 0.5,
    ));
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "已加载密钥 2 条").is_some()
    });
    assert!(
        !h.app.tree_expanded.contains(&bundle_dir),
        "clicking .plugin/ bundle row must NOT expand the directory"
    );
    assert!(
        h.find(Role::TreeItem, "keys.txt").is_none(),
        "bundle internal files should stay hidden until chevron is clicked"
    );
    // Active tab title uses bundle folder name `shiro-pack.plugin`, not `index.js`
    let active_title = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.title.clone());
    assert_eq!(active_title.as_deref(), Some("shiro-pack.plugin"));

    // 3) Clicking ONLY the leading chevron arrow expands `shiro-pack.plugin` to reveal `keys.txt`!
    // Depth of `shiro-pack.plugin` is 2 (.floatsuite -> plugins -> shiro-pack.plugin).
    // Arrow sits after PAD(6) + depth(2)*INDENT(16) = 38px from the row's left edge.
    let pkg_rect = h
        .find(Role::TreeItem, "shiro-pack.plugin")
        .expect("shiro-pack.plugin")
        .rect();
    h.click_at((
        pkg_rect.x + 6.0 + 32.0 + 8.0,
        pkg_rect.y + pkg_rect.h * 0.5,
    ));
    h.frame();
    h.frame();
    assert!(
        h.app.tree_expanded.contains(&bundle_dir),
        "clicking leading chevron arrow must expand .plugin/ bundle"
    );
    assert!(
        h.find(Role::TreeItem, "keys.txt").is_some(),
        "bundled resource keys.txt should now be visible in sidebar"
    );

    // 4) Clicking bundled resource `keys.txt` opens it as a plain text file tab (not plugin Render view)
    h.click(Role::TreeItem, "keys.txt");
    h.frame();
    let active_file_path = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .and_then(|t| match t.kind {
            TabKind::File(fid) => h.app.files.get(&fid).map(|f| f.path.clone()),
            _ => None,
        });
    assert_eq!(active_file_path, Some(bundle_dir.join("keys.txt")));
    assert!(!h.app.is_plugin_file_path(&bundle_dir.join("keys.txt")));
}

#[test]
fn bottom_terminal_popup_and_hide_animate_smoothly() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let mut h = Harness::with(
        Setup::new().size(1280, 800).motion(true),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    assert!(!h.app.bottom_terminal_open);
    assert!(h.find(Role::Button, "关闭底部终端").is_none());

    // 1) Opening bottom terminal slides smoothly up from the bottom edge rather than snapping.
    h.shortcut(Shortcut::parse("mod-j").expect("parse mod-j"));
    assert!(h.app.bottom_terminal_open);
    h.advance(Duration::from_millis(60));
    let mid_open_y = h
        .find(Role::Button, "关闭底部终端")
        .expect("terminal header should be visible mid-popup")
        .rect()
        .y;
    assert!(
        h.find(Role::Splitter, "终端高度分隔条").is_none(),
        "interactive splitter waits until slide-up settles"
    );

    // After full 200ms motion, terminal settles higher at its target height with splitter active
    // AND is already auto-focused without requiring a mouse click on the canvas.
    h.advance(Duration::from_millis(200));
    let settled_y = h.get(Role::Button, "关闭底部终端").rect().y;
    assert!(
        mid_open_y > settled_y + 10.0,
        "terminal header should rise upward during pop-up (mid={mid_open_y}, settled={settled_y})"
    );
    assert!(h.find(Role::Splitter, "终端高度分隔条").is_some());
    assert!(
        h.app.terminal_focused,
        "opening bottom terminal via Mod+J should auto-focus the terminal canvas"
    );

    // 2) Hiding bottom terminal slides smoothly back down before disappearing.
    h.click(Role::Button, "关闭底部终端");
    assert!(!h.app.bottom_terminal_open);
    h.advance(Duration::from_millis(80));
    let mid_close_y = h
        .find(Role::Button, "关闭底部终端")
        .expect("terminal header should still be sliding down mid-collapse")
        .rect()
        .y;
    assert!(
        mid_close_y > settled_y + 10.0,
        "terminal header should glide downward during collapse (mid={mid_close_y}, settled={settled_y})"
    );
    assert!(
        !h.app.terminal_focused,
        "closing terminal must not claim focus during slide-down"
    );

    h.advance(Duration::from_millis(200));
    assert!(h.find(Role::Button, "关闭底部终端").is_none());
}

#[test]
fn plugin_active_http_batch_background_task_history_and_dry_run_check() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test target");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_ref = Arc::clone(&stop_srv);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&hits);
    let srv = thread::spawn(move || {
        while !stop_ref.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut sock, _)) => {
                    let hits_c = Arc::clone(&hits_ref);
                    thread::spawn(move || {
                        let _ = sock.set_nonblocking(false);
                        hits_c.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 1024];
                        let n = sock.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let is_shiro = req.contains("rememberMe=probe-hit");
                        let resp = if is_shiro {
                            "HTTP/1.1 200 OK\r\nSet-Cookie: rememberMe=deleteMe\r\nContent-Length: 9\r\nConnection: close\r\n\r\nSHIRO-YES"
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nNO"
                        };
                        let _ = sock.write_all(resp.as_bytes());
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = tempfile::tempdir().expect("temp workspace");
    let bundle = dir
        .path()
        .join(".floatsuite")
        .join("plugins")
        .join("active-probe.plugin");
    fs::create_dir_all(&bundle).expect("mkdir plugin bundle");
    let plugin_src = format!(
        r#"
export const manifest = {{
  id: "active-probe",
  name: "主动探测",
  version: "1.0.0",
  scopes: ["*"]
}};

export function onEvent(eventId) {{
  if (eventId === "run-probe") {{
    const t = fs.task.spawn("probe", {{ port: {port} }}, {{ title: "Shiro 主动探针", dedupeKey: "probe" }});
    return {{ notify: "已启动 " + t.id }};
  }}
}}

export function onTask(name, payload, task) {{
  if (name !== "probe") return;
  task.progress(1, 2, "发包中");
  const results = fs.http.batch([
    {{ url: "http://127.0.0.1:" + payload.port + "/a", headers: {{ Cookie: "rememberMe=miss" }}, recordToHistory: true }},
    {{ url: "http://127.0.0.1:" + payload.port + "/b", headers: {{ Cookie: "rememberMe=probe-hit" }}, recordToHistory: true }}
  ], {{ concurrency: 2 }});
  const matched = results.filter(r => r.body === "SHIRO-YES");
  const historyRows = fs.history.query({{ host: "127.0.0.1" }});
  floatsuite.data.writeJson("findings.json", matched.map((r, i) => ({{
    id: String(i + 1),
    url: r.url,
    historyCount: String(historyRows.length)
  }})));
  fs.file.writeText("probe-report.txt", "hits=" + matched.length + ",history=" + historyRows.length);
  task.progress(2, 2, "完成");
  fs.notify("探测完成", "success");
  return {{ hits: matched.length }};
}}

export function render(ctx) {{
  const rows = floatsuite.data.readJson("findings.json", []);
  return {{
    title: "主动探测",
    subtitle: "任务数: " + ctx.tasks.length,
    body: [
      {{ type: "button", id: "run-probe", label: "开始主动探测", variant: "primary" }},
      {{
        type: "table",
        columns: [
          {{ key: "url", title: "URL", mono: true }},
          {{ key: "historyCount", title: "历史条数" }}
        ],
        rows: rows.map(r => ({{
          id: r.id,
          cells: {{ url: r.url, historyCount: r.historyCount }}
        }})),
        emptyText: "尚未探测"
      }}
    ]
  }};
}}
"#
    );
    let entry_path = bundle.join("index.js");
    fs::write(&entry_path, &plugin_src).expect("write index.js");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    let wait_loaded = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_loaded {
        h.app.poll_backend();
        h.frame();
        if h.app.plugins.list.iter().any(|p| p.manifest.id == "active-probe") {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Open pure Render plugin tab and wait for initial render.
    h.app.open_path(bundle.clone());
    let wait_render = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_render {
        h.app.poll_backend();
        h.frame();
        if h.find(Role::Button, "开始主动探测").is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Click button -> spawns background onTask -> sends real HTTP batch -> writes report & history -> updates UI.
    h.click(Role::Button, "开始主动探测");
    let wait_done = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_done {
        h.app.poll_backend();
        h.frame();
        if h.app.status_message.as_deref() == Some("探测完成")
            && h.find(Role::Label, &format!("http://127.0.0.1:{port}/b")).is_some()
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    assert_eq!(h.app.status_message.as_deref(), Some("探测完成"));
    assert!(
        h.find(Role::Label, &format!("http://127.0.0.1:{port}/b")).is_some(),
        "background task finding should auto-refresh into plugin table UI"
    );
    let report_path = dir.path().join("probe-report.txt");
    let report_content = fs::read_to_string(&report_path).expect("probe-report.txt written");
    assert_eq!(report_content, "hits=1,history=2");
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // DryRun check_plugin_source on the exact same plugin must pass without touching the server or disk.
    fs::remove_file(&report_path).expect("remove report before dry-run");
    let before_hits = hits.load(Ordering::SeqCst);
    let check_report = floatsuite_plugin::check_plugin_source(
        entry_path,
        plugin_src,
        floatsuite_plugin::PluginCheckOptions {
            test_event: Some(floatsuite_plugin::PluginCheckEvent {
                event_id: "run-probe".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    assert!(check_report.ok, "DryRun check_plugin failed: {check_report:?}");
    assert_eq!(check_report.task_checks.len(), 1);
    assert!(check_report.task_checks[0].ok);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before_hits,
        "DryRun must not fire real HTTP requests"
    );
    assert!(
        !report_path.exists(),
        "DryRun must not write probe-report.txt to real disk"
    );

    stop_srv.store(true, Ordering::Release);
    srv.join().expect("srv join");
}

#[test]
fn plugin_http_proxy_true_bypasses_intercept_and_hooks_without_duplicate_history() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind target");
    let target_port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_ref = Arc::clone(&stop_srv);
    let srv = thread::spawn(move || {
        while !stop_ref.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut sock, _)) => {
                    let _ = sock.set_nonblocking(false);
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    assert!(
                        !req.contains("x-floatsuite-plugin-internal"),
                        "internal bypass header leaked upstream: {req}"
                    );
                    let _ = sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nPROXIEDOK",
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = tempfile::tempdir().expect("temp workspace");
    let bundle = dir
        .path()
        .join(".floatsuite")
        .join("plugins")
        .join("via-proxy.plugin");
    fs::create_dir_all(&bundle).expect("mkdir");
    fs::write(
        bundle.join("index.js"),
        format!(
            r#"
export const manifest = {{
  id: "via-proxy",
  name: "Via Proxy",
  version: "1.0.0",
  scopes: ["*"]
}};
export function onRequest(req) {{
  const st = floatsuite.data.readJson("state.json", {{ hook_hits: 0, body: "" }});
  st.hook_hits = (st.hook_hits || 0) + 1;
  floatsuite.data.writeJson("state.json", st);
  return {{ drop: true }};
}}
export function onEvent(id) {{
  if (id === "go") {{
    const r = fs.http.get("http://127.0.0.1:{target_port}/via-local", {{
      proxy: true,
      recordToHistory: true
    }});
    const st = floatsuite.data.readJson("state.json", {{ hook_hits: 0, body: "" }});
    st.body = r.body;
    floatsuite.data.writeJson("state.json", st);
    return {{ notify: r.body }};
  }}
}}
export function render() {{
  const st = floatsuite.data.readJson("state.json", {{ hook_hits: 0, body: "" }});
  return {{
    title: "Via Proxy",
    body: [
      {{ type: "button", id: "go", label: "走本地代理发包" }},
      {{ type: "text", text: "resp=" + (st.body || "") + " hooks=" + (st.hook_hits || 0) }}
    ]
  }};
}}
"#
        ),
    )
    .expect("write plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    // Start real local MITM proxy on an ephemeral port and enable manual Intercept via UI.
    h.app.open_proxy_tab();
    h.app.proxy.listen_addr_input = "127.0.0.1:0".to_owned();
    h.frame();
    h.click(Role::Switch, "Proxy Intercept 开关");
    h.click(Role::Button, "启动代理");
    let wait_proxy = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_proxy {
        h.app.poll_backend();
        h.frame();
        if h.app.proxy.running
            && h.app.proxy.bound_addr.is_some()
            && h.app.plugins.list.iter().any(|p| p.manifest.id == "via-proxy")
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(h.app.proxy.running, "local proxy failed to start");

    h.app.open_path(bundle);
    let wait_btn = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_btn {
        h.app.poll_backend();
        h.frame();
        if h.find(Role::Button, "走本地代理发包").is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    h.click(Role::Button, "走本地代理发包");
    let wait_resp = Instant::now() + Duration::from_secs(4);
    while Instant::now() < wait_resp {
        h.app.poll_backend();
        h.frame();
        if h.find(Role::Label, "resp=PROXIEDOK hooks=0").is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        h.find(Role::Label, "resp=PROXIEDOK hooks=0").is_some(),
        "proxy: true must bypass Intercept and onRequest hooks cleanly"
    );

    // Wait briefly for proxy HistoryAdded event and verify exactly 1 History row (no duplicate).
    let wait_hist = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wait_hist {
        h.app.poll_backend();
        h.frame();
        let count = h
            .app
            .backend
            .history_store()
            .and_then(|s| s.count().ok())
            .unwrap_or(0);
        if count >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let final_count = h
        .app
        .backend
        .history_store()
        .and_then(|s| s.count().ok())
        .unwrap_or(0);
    assert_eq!(
        final_count, 1,
        "proxy: true + recordToHistory: true must not create duplicate history rows"
    );

    h.app.backend.stop_proxy();
    stop_srv.store(true, Ordering::Release);
    srv.join().expect("srv join");
}

#[test]
fn floatsuite_renderable_dirs_config_and_plugins_render_on_click_and_expand_only_on_chevron() {
    let dir = tempfile::tempdir().expect("tempdir");
    let plugins_dir = dir.path().join(".floatsuite/plugins");
    let bundle_dir = plugins_dir.join("demo-tool.plugin");
    fs::create_dir_all(&bundle_dir).expect("create bundle dir");
    fs::write(
        bundle_dir.join("index.js"),
        r#"
export const manifest = { id: "demo-tool", name: "Demo Tool", version: "1.0.0", scopes: ["*"] };
export function render() {
  return { title: "Demo Tool", body: [{ type: "text", text: "渲染目录测试成功" }] };
}
"#,
    )
    .expect("write index.js");

    let docs_dir = dir.path().join("notes");
    fs::create_dir_all(&docs_dir).expect("create notes dir");
    fs::write(docs_dir.join("todo.md"), "# todo\n").expect("write todo.md");

    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    let config_dir = h.app.global_dir.config_dir();
    h.app.tree_expanded.insert(h.app.global_dir.root.clone());
    h.frame();
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "demo-tool")
    });

    // Both designated renderable directories (`~/.floatsuite/config` and `.floatsuite/plugins`) start collapsed.
    assert!(!h.app.tree_expanded.contains(&config_dir));
    assert!(!h.app.tree_expanded.contains(&plugins_dir));
    assert!(h.find(Role::TreeItem, "proxy.toml").is_none());
    assert!(h.find(Role::TreeItem, "demo-tool.plugin").is_none());

    // 1) Clicking the row body of `~/.floatsuite/config` opens Settings WITHOUT expanding `config`.
    let cfg_rect = h
        .find(Role::TreeItem, "config")
        .expect("config tree item")
        .rect();
    h.click_at((
        cfg_rect.x + cfg_rect.w * 0.6,
        cfg_rect.y + cfg_rect.h * 0.5,
    ));
    h.frame();
    assert_eq!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind),
        Some(TabKind::Settings)
    );
    assert!(
        !h.app.tree_expanded.contains(&config_dir),
        "clicking ~/.floatsuite/config row must render Settings without expanding"
    );
    assert!(h.find(Role::TreeItem, "proxy.toml").is_none());

    // 2) Clicking ONLY the leading chevron arrow of `config` (depth 1: PAD(6) + 1*INDENT(16) + 8 = 30px)
    //    expands it to reveal raw TOML config files, and clicking `proxy.toml` opens visual editor.
    let cfg_rect = h
        .find(Role::TreeItem, "config")
        .expect("config tree item")
        .rect();
    h.click_at((
        cfg_rect.x + 6.0 + 16.0 + 8.0,
        cfg_rect.y + cfg_rect.h * 0.5,
    ));
    h.frame();
    h.frame();
    assert!(
        h.app.tree_expanded.contains(&config_dir),
        "clicking leading chevron arrow must expand ~/.floatsuite/config"
    );
    assert!(h.find(Role::TreeItem, "proxy.toml").is_some());
    assert!(h.find(Role::TreeItem, "ai.toml").is_some());

    h.click(Role::TreeItem, "proxy.toml");
    h.frame();
    assert!(
        h.find(Role::Label, "代理与 TLS").is_some(),
        "built-in proxy.toml should render the same TOML-driven Proxy Settings visual page"
    );
    assert!(h.find(Role::TextInput, "TOML listen_addr").is_some());
    assert!(h.find(Role::Button, "设置页导出 CA 证书").is_some());
    assert!(h.find(Role::Button, "TOML 源码模式").is_some());

    // Collapse `~/.floatsuite` so `plugins` uniquely resolves to `.floatsuite/plugins` below.
    h.app.tree_expanded.remove(&h.app.global_dir.root);
    h.frame();

    // 3) Clicking the row body of `.floatsuite/plugins` opens Plugins management WITHOUT expanding `plugins`.
    let plugins_rect = h
        .find(Role::TreeItem, "plugins")
        .expect("plugins tree item")
        .rect();
    h.click_at((
        plugins_rect.x + plugins_rect.w * 0.6,
        plugins_rect.y + plugins_rect.h * 0.5,
    ));
    h.frame();
    assert_eq!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind),
        Some(TabKind::Plugins)
    );
    assert!(
        !h.app.tree_expanded.contains(&plugins_dir),
        "clicking .floatsuite/plugins row must open Plugins tab without expanding"
    );
    assert!(h.find(Role::TreeItem, "demo-tool.plugin").is_none());

    // 4) Clicking ONLY the leading chevron arrow of `plugins` expands it to show `demo-tool.plugin`,
    //    and clicking `demo-tool.plugin` opens its pure Render page without expanding the bundle.
    let plugins_rect = h
        .find(Role::TreeItem, "plugins")
        .expect("plugins tree item")
        .rect();
    h.click_at((
        plugins_rect.x + 6.0 + 16.0 + 8.0,
        plugins_rect.y + plugins_rect.h * 0.5,
    ));
    h.frame();
    h.frame();
    assert!(
        h.app.tree_expanded.contains(&plugins_dir),
        "clicking leading chevron arrow must expand .floatsuite/plugins"
    );
    let demo_rect = h
        .find(Role::TreeItem, "demo-tool.plugin")
        .expect("demo-tool.plugin visible after expanding plugins")
        .rect();
    h.click_at((
        demo_rect.x + demo_rect.w * 0.6,
        demo_rect.y + demo_rect.h * 0.5,
    ));
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "渲染目录测试成功").is_some()
    });
    assert!(!h.app.tree_expanded.contains(&bundle_dir));

    // 5) Ordinary folder `notes` keeps standard single-click expand/collapse behavior.
    assert!(!h.app.tree_expanded.contains(&docs_dir));
    h.click(Role::TreeItem, "notes");
    h.frame();
    assert!(h.app.tree_expanded.contains(&docs_dir));
    assert!(h.find(Role::TreeItem, "todo.md").is_some());
}

#[test]
fn toml_meta_block_drives_custom_page_copy_widgets_visibility_and_preserves_meta_on_save() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("probe.toml");
    fs::write(
        &cfg_path,
        r#"enabled = false
api_key = "top-secret-token"
mode = "passive"
timeout_ms = 5000
notes = "初始备注"
secret_internal = "keep-me"
readonly_id = "fixed-node-01"

[target]
scope = ["*.example.com"]
max_retries = 3

[internal]
rev = 9

[meta]
title = "Shiro 探测配置"
subtitle = "自定义可视化配置页"
description = "修改后按保存即可生效，支持密码遮罩、分段选择、双列排版与折叠分组。"
badge = "v2.0"
badge_tone = "success"
icon = "shield"

[meta.notice]
title = "提示"
text = "开启主动探测后会向命中站点附加探测 Cookie"
tone = "warning"

[layout]
columns = 2
general_title = "核心开关与凭据"
order = ["enabled", "mode", "api_key", "timeout_ms", "notes", "readonly_id", "target"]

[layout.sections.target]
title = "目标范围与重试"
description = "仅对白名单域名生效"
collapsible = true
collapsed = true

[layout.sections.internal]
hidden = true

[layout.fields.enabled]
label = "启用主动探测"
description = "自动对经过代理的 GET 请求注入探测载荷"

[layout.fields.api_key]
label = "告警密钥"
description = "Webhook 鉴权凭据"
widget = "password"
placeholder = "输入 Secret..."
span = 2

[layout.fields.mode]
label = "探测模式"
widget = "segmented"
options = [
  { value = "passive", label = "仅被动指纹" },
  { value = "active", label = "主动探测" },
]

[layout.fields.timeout_ms]
label = "超时时间"
unit = "ms"
min = 100
max = 30000

[layout.fields.notes]
label = "备注说明"
widget = "textarea"
rows = 3

[layout.fields.secret_internal]
hidden = true

[layout.fields.readonly_id]
label = "节点标识"
readonly = true

[layout.fields."target.scope"]
label = "域名白名单"
placeholder = "输入域名..."

[layout.fields.target.max_retries]
label = "最大重试次数"
"#,
    )
    .expect("write probe.toml");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    h.click(Role::TreeItem, "probe.toml");
    h.frame();

    // 1) Page copy, badge, notice, section headings, and field labels render from `[meta]` + `[layout]`.
    assert!(h.find(Role::Label, "Shiro 探测配置").is_some());
    assert!(h.find(Role::Label, "自定义可视化配置页").is_some());
    assert!(h.find(Role::Label, "核心开关与凭据").is_some());
    assert!(h.find(Role::Label, "启用主动探测").is_some());
    assert!(h.find(Role::Label, "目标范围与重试").is_some());
    assert!(h.find(Role::Label, "ms").is_some());

    // 2) `[meta]`, `[layout]`, hidden section `[internal]`, hidden field `secret_internal`, and Add Key bar are hidden.
    assert!(h.find(Role::Label, "[meta]").is_none());
    assert!(h.find(Role::Label, "[layout]").is_none());
    assert!(h.find(Role::Label, "[internal]").is_none());
    assert!(h.find(Role::TextInput, "TOML secret_internal").is_none());
    assert!(h.find(Role::TextInput, "新增 TOML 键名").is_none());
    assert!(h.find(Role::Button, "删除字段 enabled").is_none());

    // 3) Password field is masked by default and reveals when toggled.
    assert!(h.find(Role::PasswordInput, "TOML api_key").is_some());
    h.click(Role::Button, "切换 api_key 显隐");
    h.frame();
    assert!(h.find(Role::TextInput, "TOML api_key").is_some());

    // 4) Collapsible section `[target]` starts collapsed (`max_retries` hidden) and expands on toggle.
    assert!(h.find(Role::TextInput, "TOML target.max_retries").is_none());
    h.click(Role::Button, "折叠分组 target");
    h.frame();
    assert!(h.find(Role::Label, "最大重试次数").is_some());
    assert!(h.find(Role::TextInput, "TOML target.max_retries").is_some());

    // 5) Mutate switch & segmented option, save, and verify disk TOML preserves `[meta]` + `[layout]` & hidden data.
    h.click(Role::Switch, "TOML enabled");
    h.click(Role::RadioButton, "主动探测");
    h.frame();
    h.click(Role::Button, "保存 probe.toml");
    h.frame();

    let saved = fs::read_to_string(&cfg_path).expect("read saved probe.toml");
    let parsed: toml::Table = toml::from_str(&saved).expect("parse saved toml");
    assert_eq!(parsed.get("enabled").and_then(toml::Value::as_bool), Some(true));
    assert_eq!(parsed.get("mode").and_then(toml::Value::as_str), Some("active"));
    assert_eq!(
        parsed.get("secret_internal").and_then(toml::Value::as_str),
        Some("keep-me")
    );
    assert_eq!(
        parsed
            .get("internal")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("rev"))
            .and_then(toml::Value::as_integer),
        Some(9)
    );
    assert_eq!(
        parsed
            .get("meta")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("title"))
            .and_then(toml::Value::as_str),
        Some("Shiro 探测配置"),
        "saving visual edits must preserve the [meta] block intact"
    );
    assert_eq!(
        parsed
            .get("layout")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("columns"))
            .and_then(toml::Value::as_integer),
        Some(2),
        "saving visual edits must preserve the [layout] block intact"
    );
}

#[test]
fn config_locks_and_restore_defaults_work_for_builtin_settings_and_toml_meta() {
    let dir = tempfile::tempdir().expect("tempdir");

    let custom_toml = dir.path().join("locked-demo.toml");
    fs::write(
        &custom_toml,
        r#"timeout = 9000
note = "custom-text"

[net]
host = "0.0.0.0"

[meta]
title = "锁定与默认测试"
allow_delete = true

[layout.sections.net]
title = "网络监听"
locked = true

[layout.fields.timeout]
label = "请求超时"
locked = true
default = 5000

[layout.fields.note]
label = "备注"
default = "hello"

[layout.fields."net.host"]
label = "绑定地址"
default = "127.0.0.1"
"#,
    )
    .expect("write locked-demo.toml");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    let proxy_path = app.global_dir.proxy_config_path();
    let updated_proxy = fs::read_to_string(&proxy_path)
        .expect("read proxy.toml")
        .replace("127.0.0.1:8080", "127.0.0.1:9999")
        .replace("intercept_on_start = false", "intercept_on_start = true")
        .replace("strict_upstream_tls = false", "strict_upstream_tls = true");
    fs::write(&proxy_path, updated_proxy).expect("write custom proxy.toml");
    app.reload_global_config().expect("reload global");

    let mut h = Harness::with(Setup::new().size(1280, 900), app);

    // 1) Built-in global config files are protected (no Delete/Rename).
    h.app.tree_expanded.insert(h.app.global_dir.root.clone());
    h.app.tree_expanded.insert(h.app.global_dir.config_dir());
    h.frame();
    h.secondary_click(Role::TreeItem, "proxy.toml");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "删除").is_none(),
        "protected built-in proxy.toml must not offer Delete in sidebar context menu"
    );
    assert!(
        h.find(Role::MenuItem, "重命名").is_none(),
        "protected built-in proxy.toml must not offer Rename in sidebar context menu"
    );
    h.key(Key::Escape);
    h.frame();

    // 2) Settings page "恢复默认配置" resets proxy.toml back to factory defaults after confirmation.
    h.click(Role::TreeItem, "config");
    h.frame();
    h.click(Role::Button, "代理与 TLS");
    h.frame();
    assert_eq!(h.app.proxy.listen_addr_input, "127.0.0.1:9999");
    assert!(h.app.proxy.intercept_enabled);
    assert!(h.app.proxy.strict_upstream_tls);

    h.click(Role::Button, "恢复当前配置默认值");
    h.frame();
    h.click(Role::Button, "恢复默认");
    h.frame();
    assert_eq!(h.app.proxy.listen_addr_input, "127.0.0.1:8080");
    assert!(!h.app.proxy.intercept_enabled);
    assert!(!h.app.proxy.strict_upstream_tls);
    let proxy_disk =
        fs::read_to_string(h.app.global_dir.proxy_config_path()).expect("read proxy.toml");
    assert!(proxy_disk.contains("listen_addr = \"127.0.0.1:8080\""));
    assert!(proxy_disk.contains("intercept_on_start = false"));

    // 3) TOML `[_meta]` locked fields/sections block deletion even when `allow_delete = true`,
    //    and both per-field and page-level "恢复默认" restore declared defaults.
    h.app.tree_expanded.remove(&h.app.global_dir.root);
    h.frame();
    h.click(Role::TreeItem, "locked-demo.toml");
    h.frame();
    assert!(
        h.find(Role::Button, "删除字段 timeout").is_none(),
        "locked field must not show delete button"
    );
    assert!(
        h.find(Role::Button, "删除字段 net.host").is_none(),
        "field inside locked section must not show delete button"
    );
    assert!(
        h.find(Role::Button, "删除字段 note").is_some(),
        "unlocked field should remain deletable when allow_delete = true"
    );

    // Per-field reset on `timeout` (9000 -> 5000)
    h.click(Role::Button, "恢复默认 timeout");
    h.frame();
    assert!(
        h.find(Role::Button, "恢复默认 timeout").is_none(),
        "per-field reset button should disappear once value equals default"
    );

    // Page-level reset restores remaining non-default fields (`note` and `net.host`)
    h.click(Role::Button, "恢复全部默认 locked-demo.toml");
    h.frame();
    assert!(h.find(Role::Button, "恢复默认 note").is_none());
    assert!(h.find(Role::Button, "恢复默认 net.host").is_none());

    h.click(Role::Button, "保存 locked-demo.toml");
    h.frame();

    let saved = fs::read_to_string(&custom_toml).expect("read saved locked-demo.toml");
    let parsed: toml::Table = toml::from_str(&saved).expect("parse saved toml");
    assert_eq!(parsed.get("timeout").and_then(toml::Value::as_integer), Some(5000));
    assert_eq!(parsed.get("note").and_then(toml::Value::as_str), Some("hello"));
    assert_eq!(
        parsed
            .get("net")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("host"))
            .and_then(toml::Value::as_str),
        Some("127.0.0.1")
    );
    assert!(parsed.get("meta").is_some(), "saving must preserve [meta]");
    assert!(parsed.get("layout").is_some(), "saving must preserve [layout]");
}

#[test]
fn global_virtual_mount_visible_without_workspace_and_opens_unified_settings() {
    let app = FloatSuiteApp::new_headless_for_test(None);
    let mut h = Harness::new(app);
    h.frame();

    // Even with NO workspace open, the virtual global mount `~/.floatsuite` is visible and expanded,
    // holding ONLY `config` and `plugins` (no global `data.db` or AI logs).
    assert!(
        h.find(Role::TreeItem, "~/.floatsuite").is_some(),
        "virtual global mount must appear in sidebar even with no workspace open"
    );
    assert!(
        h.find(Role::TreeItem, "config").is_some(),
        "global config folder must be visible under ~/.floatsuite"
    );
    assert!(
        h.find(Role::TreeItem, "plugins").is_some(),
        "global plugins folder must be visible under ~/.floatsuite"
    );
    assert!(
        h.find(Role::TreeItem, "data.db").is_none(),
        "global ~/.floatsuite must not expose a data.db in the sidebar"
    );

    // Clicking global `config` opens unified Settings backed by `~/.floatsuite/config`.
    let cfg_rect = h
        .find(Role::TreeItem, "config")
        .expect("global config tree item")
        .rect();
    h.click_at((
        cfg_rect.x + cfg_rect.w * 0.6,
        cfg_rect.y + cfg_rect.h * 0.5,
    ));
    h.frame();
    assert_eq!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind),
        Some(TabKind::Settings)
    );
    assert!(
        h.find(Role::Label, "~/.floatsuite/config").is_some(),
        "Settings rail should show ~/.floatsuite/config path"
    );
    assert!(
        h.find(Role::TextInput, "TOML base_url").is_some(),
        "Settings should render full WYSIWYG ai.toml editor"
    );
}

#[test]
fn workspace_omits_config_dir_and_uses_global_config_across_projects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(None);

    // Configure global `~/.floatsuite/config/ai.toml` and `proxy.toml` before opening a workspace.
    app.global_dir.config.ai_base_url = "https://api.deepseek.com/v1".to_owned();
    app.global_dir.config.ai_api_key = "sk-global-secret".to_owned();
    app.global_dir.config.ai_model = "deepseek-reasoner".to_owned();
    app.global_dir.save_ai_config().expect("save global ai");
    app.global_dir.config.listen_addr = "127.0.0.1:9099".to_owned();
    app.global_dir.save_proxy_config().expect("save global proxy");
    app.reload_global_config().expect("reload global");

    // Open a brand-new workspace: it must NOT auto-create `.floatsuite/config/`.
    app.open_workspace(dir.path().to_path_buf())
        .expect("open workspace");
    app.trust_current_workspace();
    assert!(
        !dir.path().join(".floatsuite/config").exists(),
        "project .floatsuite/ must not auto-create a duplicate config/ folder"
    );
    let mut h = Harness::new(app);
    h.frame();

    // Workspace runtime uses global AI + proxy config directly.
    let eff = h.app.effective_config();
    assert_eq!(eff.ai_base_url, "https://api.deepseek.com/v1");
    assert_eq!(eff.ai_api_key, "sk-global-secret");
    assert_eq!(eff.ai_model, "deepseek-reasoner");
    assert_eq!(eff.listen_addr, "127.0.0.1:9099");
    assert_eq!(h.app.proxy.listen_addr_input, "127.0.0.1:9099");

    // Selecting a new model persists directly to `~/.floatsuite/config/ai.toml` without creating
    // any `.floatsuite/config/` inside the project folder.
    h.app.select_ai_model("deepseek-chat".to_owned());
    assert_eq!(h.app.effective_config().ai_model, "deepseek-chat");
    assert!(!dir.path().join(".floatsuite/config").exists());
    let global_ai_disk =
        fs::read_to_string(h.app.global_dir.ai_config_path()).expect("read global ai.toml");
    assert!(global_ai_disk.contains("deepseek-chat"));

    // Virtual `~/.floatsuite` remains visible alongside project `.floatsuite`.
    assert!(h.find(Role::TreeItem, "~/.floatsuite").is_some());
    assert!(h.find(Role::TreeItem, ".floatsuite").is_some());
}

#[test]
fn sidebar_drag_and_drop_moves_directories_and_plugins_between_workspace_and_global() {
    let dir = tempfile::tempdir().expect("tempdir");
    let custom_folder = dir.path().join("my-templates");
    fs::create_dir_all(&custom_folder).expect("create custom folder");
    fs::write(custom_folder.join("hello.txt"), "world").expect("write hello.txt");

    let ws_plugin = dir.path().join(".floatsuite/plugins/promote-me.plugin");
    fs::create_dir_all(&ws_plugin).expect("create ws plugin");
    fs::write(
        ws_plugin.join("index.js"),
        "export const manifest = { id: \"promote-me\", name: \"Promote Me\", version: \"1.0.0\" };\n",
    )
    .expect("write plugin index.js");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "promote-me")
    });

    // Active workspace `.floatsuite` is primary at the top; `~/.floatsuite` sits in the pinned
    // bottom Global dock (collapsed by default while a workspace is open).
    let ws_meta_rect = h.get(Role::TreeItem, ".floatsuite").rect();
    let global_dock_rect = h.get(Role::TreeItem, "~/.floatsuite").rect();
    assert!(
        ws_meta_rect.y < global_dock_rect.y,
        "workspace .floatsuite should sit above the bottom ~/.floatsuite global dock"
    );
    assert!(
        !h.app.tree_expanded.contains(&h.app.global_dir.root),
        "~/.floatsuite global dock should default to collapsed when a workspace is open"
    );

    // 1) Drag a project directory directly onto `~/.floatsuite` in the bottom global dock.
    let from = h.get(Role::TreeItem, "my-templates").center();
    let to = h.get(Role::TreeItem, "~/.floatsuite").center();
    h.drag_at(from, to);
    h.frame();

    let moved_folder = h.app.global_dir.root.join("my-templates");
    assert!(
        moved_folder.join("hello.txt").is_file(),
        "dragging a directory onto ~/.floatsuite must move it into global_dir; status={:?}",
        h.app.status_message
    );
    assert!(!custom_folder.exists());

    // 2) Drag a `.plugin/` bundle from `.floatsuite/plugins/` onto `~/.floatsuite/plugins/` in
    //    the expanded bottom global dock and verify plugins hot-reload with the new global path.
    h.app
        .tree_expanded
        .insert(dir.path().join(".floatsuite/plugins"));
    h.app.tree_expanded.insert(h.app.global_dir.root.clone());
    h.frame();

    let plugin_from = h.get(Role::TreeItem, "promote-me.plugin").center();
    // Bottom-most `plugins` item in the sidebar belongs to `~/.floatsuite/plugins` (global dock).
    let global_plugins_to = h
        .all(Role::TreeItem)
        .into_iter()
        .filter(|e| e.name() == Some("plugins"))
        .max_by(|a, b| a.rect().y.total_cmp(&b.rect().y))
        .expect("global plugins tree item")
        .center();
    h.drag_at(plugin_from, global_plugins_to);
    h.frame();

    let promoted_bundle = h.app.global_dir.plugins_dir().join("promote-me.plugin");
    assert!(
        promoted_bundle.join("index.js").is_file(),
        "dragging .plugin/ bundle into ~/.floatsuite/plugins must succeed; status={:?}",
        h.app.status_message
    );
    assert!(!ws_plugin.exists());
    // Moving a plugin into `~/.floatsuite/plugins/` puts it in the read-only global catalog
    // (global plugins do NOT auto-inherit until explicitly linked back into the workspace).
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.plugins.list.is_empty()
            && h.app.plugins.global_catalog.iter().any(|g| {
                g.bundle_dir == promoted_bundle && !g.linked_in_workspace
            })
    });
    // Explicitly enabling it via symlink links it into `.floatsuite/plugins/` and loads it as Global.
    h.app
        .enable_global_plugin_in_workspace(&promoted_bundle)
        .expect("enable promoted global plugin via symlink");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.plugins.list.iter().any(|p| {
            p.manifest.id == "promote-me"
                && p.origin == floatsuite_plugin::PluginOrigin::Global
                && p.is_symlink
        })
    });

    // 3) Drag the directory back from `~/.floatsuite` into the project `.floatsuite` or root via Copy+Paste.
    let back_dest = dir.path().to_path_buf();
    h.app
        .sidebar_move(&moved_folder, &back_dest)
        .expect("move directory back from global to workspace");
    assert!(dir.path().join("my-templates/hello.txt").is_file());
    assert!(!moved_folder.exists());
}

#[test]
fn notice_center_shows_bottom_right_popup_unread_badge_panel_and_plugin_action_callbacks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle_dir = dir.path().join(".floatsuite/plugins/notice-demo.plugin");
    fs::create_dir_all(&bundle_dir).expect("create bundle dir");
    fs::write(
        bundle_dir.join("index.js"),
        r#"
export const manifest = {
  id: "notice-demo",
  name: "Notice Demo",
  version: "1.0.0",
  scopes: ["*"],
  actions: []
};

export function render() {
  return {
    title: "Notice Demo",
    body: [
      { type: "button", id: "fire", label: "触发告警通知", variant: "primary" },
      { type: "button", id: "bump", label: "更新进度通知", variant: "outline" }
    ]
  };
}

export function onEvent(eventId, payload) {
  if (eventId === "fire") {
    fs.notice.push({
      key: "shiro-vuln",
      title: "发现 Shiro 默认密钥",
      message: "target.local 默认密钥可解密",
      tone: "danger",
      sticky: true,
      progress: 0.5,
      badge: "1",
      actions: [
        { id: "open-probe", label: "发到 Repeater", variant: "primary", payload: { host: "target.local" } }
      ]
    });
    return {};
  }
  if (eventId === "bump") {
    fs.notice.update("shiro-vuln", {
      message: "已确认 2 个脆弱端点",
      progress: 1.0,
      badge: "2",
      reopenPopup: true
    });
    return {};
  }
  if (eventId === "notice:open-probe") {
    const host = (payload && payload.payload && payload.payload.host) || "unknown";
    return {
      openRepeater: {
        name: "shiro-notice-probe",
        scheme: "https",
        host,
        port: 443,
        method: "GET",
        path: "/admin",
        headers: { Cookie: "rememberMe=1" },
        body: ""
      }
    };
  }
}
"#,
    )
    .expect("write notice-demo plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "notice-demo")
    });

    // Open plugin page and click "触发告警通知" -> bottom-right popup & unread badge "1" appear.
    h.app.open_plugin_bundle_tab(bundle_dir);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "触发告警通知").is_some()
    });
    h.click(Role::Button, "触发告警通知");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.notices.items.len() == 1
            && h.find(Role::Label, "发现 Shiro 默认密钥").is_some()
            && h.find(Role::Button, "发到 Repeater").is_some()
    });
    assert_eq!(h.app.notices.unread_count(), 1);
    assert!(h.find(Role::Label, "50%").is_some());

    // Update the same notice key in-place -> still 1 notice, message/progress/badge updated!
    h.click(Role::Button, "更新进度通知");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "已确认 2 个脆弱端点").is_some()
            && h.find(Role::Label, "100%").is_some()
    });
    assert_eq!(h.app.notices.items.len(), 1);
    assert_eq!(h.app.notices.items[0].badge.as_deref(), Some("2"));

    // Click interactive plugin action button directly on the bottom-right popup -> triggers
    // `onEvent("notice:open-probe")` which opens a Repeater tab for `target.local`!
    let repeaters_before = h.app.repeaters.len();
    h.click(Role::Button, "发到 Repeater");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.repeaters.len() == repeaters_before + 1
    });
    assert!(
        !h.app.notices.items[0].popup_visible,
        "clicking action with default dismiss=true must hide the floating popup"
    );
    assert_eq!(
        h.app.notices.unread_count(),
        0,
        "interacting with a notice marks it read"
    );

    // Push a second notice, then open the Notice Center panel via the bottom-right bell button.
    h.app.push_notice_item(
        None,
        None,
        None,
        "系统".to_owned(),
        "扫描完成".to_owned(),
        "共检测 12 个目标".to_owned(),
        floatsuite_app::state::NoticeTone::Success,
        None,
        None,
        Vec::new(),
        None,
        false,
        None,
        true,
    );
    h.frame();
    assert_eq!(h.app.notices.unread_count(), 1);

    h.click(Role::Button, "通知中心");
    h.frame();
    assert!(h.app.notices.panel_open);
    assert!(h.find(Role::Label, "1 未读").is_some());
    assert!(h.find(Role::Label, "扫描完成").is_some());
    assert!(h.find(Role::Label, "发现 Shiro 默认密钥").is_some());

    // Mark all read -> unread badge clears; then clear all -> empty state renders cleanly.
    h.click(Role::Button, "全部标记已读");
    h.frame();
    assert_eq!(h.app.notices.unread_count(), 0);

    h.click(Role::Button, "清空全部通知");
    h.frame();
    assert!(h.app.notices.items.is_empty());
    assert!(h.find(Role::Label, "暂无通知").is_some());

    // Toggle Do-Not-Disturb -> new notices record in history/unread without popping up.
    h.click(Role::Button, "切换免打扰");
    h.frame();
    assert!(h.app.notices.do_not_disturb);
    h.click(Role::Button, "关闭通知中心");
    h.frame();
    h.app.push_notice_item(
        None,
        None,
        None,
        "系统".to_owned(),
        "静默消息".to_owned(),
        "免打扰期间不弹浮窗".to_owned(),
        floatsuite_app::state::NoticeTone::Info,
        None,
        None,
        Vec::new(),
        None,
        true,
        None,
        true,
    );
    h.frame();
    assert_eq!(h.app.notices.unread_count(), 1);
    assert!(!h.app.notices.items[0].popup_visible);
    assert!(h.find(Role::Label, "静默消息").is_none());
}

#[test]
fn untrusted_workspace_prompts_trust_modal_blocks_plugins_and_global_plugins_require_symlink_opt_in() {
    use floatsuite_core::workspace::is_path_symlink;
    use floatsuite_plugin::PluginOrigin;

    let ws_dir = tempfile::tempdir().expect("temp ws");
    // Pre-seed a local workspace plugin BEFORE opening the untrusted workspace.
    let ws_bundle = ws_dir.path().join(".floatsuite/plugins/local-demo.plugin");
    fs::create_dir_all(&ws_bundle).expect("create ws plugin dir");
    fs::write(
        ws_bundle.join("index.js"),
        r#"
        export const manifest = { id: "local-demo", name: "Local Demo", scopes: ["*"] };
        export function render() { return { title: "Local Demo", body: [{ type: "text", text: "ok" }] }; }
        "#,
    )
    .expect("write local-demo index.js");

    let app = FloatSuiteApp::new_headless_untrusted_for_test(ws_dir.path().to_path_buf());
    // Also place a global plugin into the test app's `~/.floatsuite/plugins/`.
    let global_bundle = app.global_dir.plugins_dir().join("global-scanner.plugin");
    fs::create_dir_all(&global_bundle).expect("create global plugin dir");
    fs::write(
        global_bundle.join("index.js"),
        r#"
        export const manifest = {
            id: "global-scanner",
            name: "Global Scanner",
            description: "全局扫描插件",
            scopes: ["*"]
        };
        export function render() {
            return { title: "Global Scanner", body: [{ type: "text", text: "from-global" }] };
        }
        "#,
    )
    .expect("write global-scanner index.js");

    let mut h = Harness::with(Setup::new().size(1280, 800), app);
    h.app.reload_plugins_with_workspace_config();
    for _ in 0..20 {
        h.app.poll_backend();
        h.frame();
        thread::sleep(Duration::from_millis(15));
    }

    // 1) Untrusted workspace: trust modal appeared, workspace is untrusted, ZERO plugins loaded!
    assert!(!h.app.workspace_trusted);
    assert!(
        h.app.plugins.list.is_empty(),
        "untrusted workspace must not load local or global plugins"
    );
    assert_eq!(
        h.app.plugins.global_catalog.len(),
        5,
        "global catalog should expose 4 built-in plugins (codec, framework-fingerprint, vuln-scan, js-backend-mapper) and custom global-scanner read-only"
    );
    assert!(
        h.app
            .plugins
            .global_catalog
            .iter()
            .any(|g| g.dir_name == "codec.plugin")
            && h.app
                .plugins
                .global_catalog
                .iter()
                .any(|g| g.dir_name == "framework-fingerprint.plugin")
            && h.app
                .plugins
                .global_catalog
                .iter()
                .any(|g| g.dir_name == "global-scanner.plugin"),
        "expected built-in + custom global plugins in read-only global catalog"
    );
    assert!(
        h.find(Role::Button, "以受限模式浏览工作区").is_some(),
        "trust modal should appear immediately when opening an untrusted workspace"
    );

    // Dismissing via "以受限模式浏览" keeps restricted banner visible and plugins unloaded.
    h.click(Role::Button, "以受限模式浏览工作区");
    h.frame();
    assert!(!h.app.workspace_trusted);
    assert!(
        h.find(Role::Button, "横幅信任当前工作区").is_some(),
        "top restricted-mode banner should remain visible until trusted"
    );

    // Clicking the workspace `.plugin` folder while untrusted shows Restricted Mode gate, not execution.
    h.app.open_plugin_bundle_tab(ws_bundle.clone());
    h.frame();
    assert!(h.find(Role::Button, "信任此工作区并运行").is_some());

    // 2) Trust the workspace via the banner -> loads ONLY `local-demo` (NOT `global-scanner`!).
    h.click(Role::Button, "横幅信任当前工作区");
    for _ in 0..30 {
        h.app.poll_backend();
        h.frame();
        if !h.app.plugins.list.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(h.app.workspace_trusted);
    assert!(h.find(Role::Button, "横幅信任当前工作区").is_none());
    assert_eq!(h.app.plugins.list.len(), 1);
    assert_eq!(h.app.plugins.list[0].manifest.id, "local-demo");
    assert_eq!(h.app.plugins.list[0].origin, PluginOrigin::Workspace);
    assert!(!h.app.plugins.list[0].is_symlink);

    // 3) Open Plugins tab -> global plugin appears in the catalog -> click Enable to create symlink!
    h.app.open_plugins_tab();
    h.frame();
    assert!(
        h.find(Role::Button, "在当前工作区启用 global-scanner.plugin")
            .is_some(),
        "unlinked global plugin should appear with 1-click Enable button"
    );
    h.click(Role::Button, "在当前工作区启用 global-scanner.plugin");
    for _ in 0..30 {
        h.app.poll_backend();
        h.frame();
        if h.app.plugins.list.len() == 2 {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    let linked_ws_path = ws_dir
        .path()
        .join(".floatsuite/plugins/global-scanner.plugin");
    assert!(is_path_symlink(&linked_ws_path));
    let linked_info = h
        .app
        .plugins
        .list
        .iter()
        .find(|p| p.manifest.id == "global-scanner")
        .expect("linked global plugin must be loaded");
    assert_eq!(linked_info.origin, PluginOrigin::Global);
    assert!(linked_info.is_symlink);

    // Sidebar tree under `.floatsuite/plugins` asynchronously reloads via `FileTreeLoaded`
    // and exposes the symlinked plugin node.
    pump_until(&mut h, Duration::from_secs(2), |h| {
        h.app
            .floatsuite_tree
            .first()
            .and_then(|root| root.children.iter().find(|n| n.name == "plugins"))
            .is_some_and(|p| p.children.iter().any(|n| n.name == "global-scanner.plugin"))
    });
    let plugins_node = h.app.floatsuite_tree[0]
        .children
        .iter()
        .find(|n| n.name == "plugins")
        .expect("plugins dir in floatsuite_tree");
    let linked_node = plugins_node
        .children
        .iter()
        .find(|n| n.name == "global-scanner.plugin")
        .expect("linked plugin node in sidebar");
    assert!(linked_node.is_dir && linked_node.is_symlink);

    // 4) Unlink via "取消启用" -> removes ONLY the symlink and preserves `~/.floatsuite/plugins/global-scanner.plugin`!
    h.click(Role::Button, "取消启用全局插件 global-scanner");
    for _ in 0..30 {
        h.app.poll_backend();
        h.frame();
        if h.app.plugins.list.len() == 1 {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(fs::symlink_metadata(&linked_ws_path).is_err());
    assert!(
        global_bundle.join("index.js").is_file(),
        "unlinking must NEVER delete the global source plugin!"
    );

    // 5) Revoke workspace trust -> immediately clears active plugins and restores restricted banner.
    h.click(Role::Button, "撤销工作区信任");
    for _ in 0..20 {
        h.app.poll_backend();
        h.frame();
        thread::sleep(Duration::from_millis(15));
    }
    assert!(!h.app.workspace_trusted);
    assert!(h.app.plugins.list.is_empty());
    assert!(h.find(Role::Button, "横幅信任当前工作区").is_some());
}

#[test]
fn burp_proxy_do_intercept_response_action_menu_and_live_settings_rules() {
    use floatsuite_core::proxy_rules::UpstreamProxyKind;
    use floatsuite_proxy::InterceptDirection;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let ws_dir = tempfile::tempdir().expect("temp ws");
    let mut h = Harness::with(
        Setup::new().size(1360, 1600),
        FloatSuiteApp::new_headless_for_test(Some(ws_dir.path().to_path_buf())),
    );
    h.app.open_proxy_tab();
    h.frame();

    // 1) Click `代理设置` in stream.proxy -> opens `proxy.toml` inside `设置 -> 代理与 TLS`!
    //    Configure SOCKS5 upstream rule + Match & Replace preset + TLS Pass-Through + Host Override
    //    directly in proxy.toml's declarative visual editor and verify live persistence!
    h.click(Role::Button, "打开代理设置 proxy.toml");
    h.frame();
    h.click(Role::Button, "上游协议 SOCKS5");
    h.click(Role::Button, "添加上游代理规则");
    h.click(Role::Button, "+ 移除 CSP");
    h.app.proxy.new_tls_passthrough = "*.apple.com".to_owned();
    h.click(Role::Button, "添加 TLS 透传域名");
    h.app.proxy.new_host_override_host = "lab.target.test".to_owned();
    h.app.proxy.new_host_override_ip = "127.0.0.1".to_owned();
    h.click(Role::Button, "添加自定义 Hosts 映射");
    h.frame();

    assert_eq!(h.app.proxy.rules.upstream_proxies.len(), 1);
    assert_eq!(
        h.app.proxy.rules.upstream_proxies[0].kind,
        UpstreamProxyKind::Socks5
    );
    assert_eq!(h.app.proxy.rules.upstream_proxies[0].proxy_port, 1080);
    assert_eq!(h.app.proxy.rules.match_replace.len(), 1);
    assert_eq!(h.app.proxy.rules.tls_passthrough, vec!["*.apple.com"]);
    assert_eq!(h.app.proxy.rules.host_overrides.len(), 1);

    let saved_proxy_toml =
        fs::read_to_string(h.app.global_dir.proxy_config_path()).expect("read proxy.toml");
    assert!(saved_proxy_toml.contains("socks5"));
    assert!(saved_proxy_toml.contains("Content-Security-Policy:*"));
    assert!(saved_proxy_toml.contains("*.apple.com"));
    assert!(saved_proxy_toml.contains("lab.target.test"));

    // Verify standalone `~/.floatsuite/config/proxy.toml` renders the exact same visual sections!
    h.app.open_file_tab(h.app.global_dir.proxy_config_path());
    h.frame();
    assert!(h.find(Role::Button, "添加上游代理规则").is_some());
    assert!(h.find(Role::Button, "+ 移除 CSP").is_some());

    // Clear the dummy SOCKS5 upstream rule so our live localhost mock test dials directly.
    h.app.proxy.rules.upstream_proxies.clear();
    h.app.sync_and_persist_proxy_rules();

    // 2) Switch back to stream.proxy, start proxy on ephemeral port, and verify end-to-end
    //    `Action -> Change request method` + `Do intercept -> 拦截此请求的响应`!
    h.app.open_proxy_tab();
    h.frame();
    h.app.proxy.listen_addr_input = "127.0.0.1:0".to_owned();
    h.app.toggle_proxy();
    pump_until(&mut h, Duration::from_secs(3), |h| h.app.proxy.running);
    h.app.toggle_intercept();
    assert!(h.app.proxy.intercept_enabled);

    let proxy_addr = h
        .app
        .proxy
        .bound_addr
        .clone()
        .expect("bound proxy addr");

    // Local mock upstream echo server returning method + body + CSP header (which Match & Replace strips).
    let mock_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let mock_port = mock_listener.local_addr().expect("mock addr").port();
    let mock_thread = thread::spawn(move || {
        let (mut sock, _) = mock_listener.accept().expect("accept");
        sock.set_read_timeout(Some(Duration::from_secs(3))).ok();
        let mut buf = [0u8; 4096];
        let n = sock.read(&mut buf).expect("read req");
        let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
        let body = format!("orig-resp:{}", req_text.lines().next().unwrap_or(""));
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Security-Policy: default-src 'none'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).expect("write resp");
    });

    let client_thread = thread::spawn(move || {
        let mut s = std::net::TcpStream::connect(&proxy_addr).expect("connect proxy");
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let req = format!(
            "GET http://127.0.0.1:{mock_port}/search?q=1&p=2 HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).expect("write req");
        let mut out = String::new();
        s.read_to_string(&mut out).expect("read final resp");
        out
    });

    // Wait for request to hit Intercept queue.
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.proxy.queue.len() == 1
            && h.app.proxy.queue[0].direction == InterceptDirection::Request
    });

    // Use Burp Action menu -> Change request method (GET -> POST)!
    h.click(Role::Button, "Proxy Action 菜单");
    h.frame();
    h.click(Role::MenuItem, "切换请求方法 (GET ↔ POST)");
    h.frame();
    assert!(
        h.app.proxy.editor_unified.starts_with("POST /search HTTP/1.1"),
        "expected GET->POST conversion, got: {}",
        h.app.proxy.editor_unified
    );
    assert!(h.app.proxy.editor_unified.contains("q=1&p=2"));

    // Use Burp Action menu -> Do intercept -> 拦截此请求的响应!
    h.click(Role::Button, "Proxy Action 菜单");
    h.frame();
    h.click(Role::MenuItem, "Do intercept → 拦截此请求的响应");
    h.frame();

    // Wait for Response to arrive in the Intercept queue with `← Response` direction!
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.proxy.queue.len() == 1
            && h.app.proxy.queue[0].direction == InterceptDirection::Response
    });
    assert!(h.find(Role::Label, "← Response").is_some());
    assert!(
        !h.app
            .proxy
            .editor_unified
            .contains("Content-Security-Policy"),
        "Match & Replace preset should already have stripped CSP header"
    );

    // Dual-pane Request | Response layout: left pane preserves the exact POST request sent upstream,
    // right pane shows editable Response matching Repeater styling (`Raw | Pretty | Render`).
    assert!(
        h.app.proxy.assoc_req_raw.contains("POST /search HTTP/1.1")
            && h.app.proxy.assoc_req_raw.contains("q=1&p=2"),
        "expected left pane to retain original POST request, got: {}",
        h.app.proxy.assoc_req_raw
    );
    assert!(h.find(Role::MultilineTextInput, "拦截关联请求报文").is_some());
    assert!(h.find(Role::MultilineTextInput, "拦截响应报文").is_some());

    // Switch right Response pane to Render and verify the "浏览器打开" button is available,
    // then switch back to Raw before editing and forwarding.
    h.click(Role::RadioButton, "Render");
    h.frame();
    assert!(h.find(Role::Button, "在系统浏览器中打开").is_some());
    let raw_buttons: Vec<_> = h
        .all(Role::RadioButton)
        .into_iter()
        .filter(|el| el.name() == Some("Raw"))
        .collect();
    assert_eq!(raw_buttons.len(), 2, "expected both Request and Response Raw radio buttons");
    let resp_raw = raw_buttons
        .into_iter()
        .max_by(|a, b| a.center().0.total_cmp(&b.center().0))
        .expect("right-pane Raw button");
    h.click_at(resp_raw.center());
    h.frame();

    // Edit the intercepted response body and click Forward.
    h.app.proxy.editor_unified = h
        .app
        .proxy
        .editor_unified
        .replace("orig-resp:", "burp-edited-resp:");
    h.app.proxy.editor_dirty = true;
    h.click(Role::Button, "Forward");
    h.frame();

    let final_resp = client_thread.join().expect("client join");
    mock_thread.join().expect("mock join");
    assert!(
        final_resp.contains("burp-edited-resp:POST /search HTTP/1.1"),
        "expected client to receive edited response for POST-converted request, got: {final_resp}"
    );
    assert!(!final_resp.contains("Content-Security-Policy"));

    h.app.toggle_proxy();
}

#[test]
fn sidebar_double_click_creates_file_renames_entry_and_cmd_j_autofocuses_terminal() {
    use cpui::Key;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Double-clicking the empty space below the sidebar tree opens the Winc-style inline input
    //    row (no popup dialog) and supports `/` nested directory creation.
    h.double_click(Role::Canvas, "侧栏空白区");
    assert!(
        h.find(Role::TextInput, "侧栏名称输入").is_some(),
        "double-clicking sidebar empty space must show inline creation input"
    );
    assert!(
        h.all(Role::Dialog).is_empty(),
        "sidebar creation must be inline (no modal dialog)"
    );
    h.type_text("api/v1/poc.py");
    h.key(Key::Enter);
    assert!(
        dir.path().join("api/v1/poc.py").is_file(),
        "inline `/` path must auto-create parent dirs and poc.py"
    );
    assert!(h.find(Role::TreeItem, "poc.py").is_some());

    // Pressing Escape dismisses the inline input cleanly.
    h.double_click(Role::Canvas, "侧栏空白区");
    assert!(h.find(Role::TextInput, "侧栏名称输入").is_some());
    h.key(Key::Escape);
    assert!(h.find(Role::TextInput, "侧栏名称输入").is_none());

    // 2) Double-clicking a mutable file in the sidebar opens the inline Rename input (no dialog).
    h.double_click(Role::TreeItem, "poc.py");
    assert!(
        h.find(Role::TextInput, "侧栏名称输入").is_some(),
        "double-clicking a mutable file must show inline Rename input"
    );
    assert!(h.all(Role::Dialog).is_empty());
    h.shortcut(Shortcut::command('a'));
    h.type_text("exploit.py");
    h.key(Key::Enter);
    assert!(dir.path().join("api/v1/exploit.py").is_file());
    assert!(!dir.path().join("api/v1/poc.py").exists());
    assert!(h.find(Role::TreeItem, "exploit.py").is_some());

    // 3) Mod+J opens the bottom terminal AND auto-focuses the terminal canvas immediately without
    //    requiring any mouse click; closing and re-opening via Mod+J also re-focuses it.
    h.shortcut(Shortcut::parse("mod-j").expect("parse mod-j"));
    h.frame();
    assert!(h.app.bottom_terminal_open);
    assert!(
        h.app.terminal_focused,
        "Mod+J must auto-focus bottom terminal on initial open"
    );
    h.shortcut(Shortcut::parse("mod-j").expect("parse mod-j"));
    h.frame();
    assert!(!h.app.bottom_terminal_open);
    assert!(!h.app.terminal_focused);
    h.shortcut(Shortcut::parse("mod-j").expect("parse mod-j"));
    h.frame();
    assert!(h.app.bottom_terminal_open);
    assert!(
        h.app.terminal_focused,
        "Mod+J must re-focus bottom terminal on subsequent re-open"
    );
}

#[test]
fn repeater_render_mode_displays_html_and_opens_system_browser_preview() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock html server");
    let mock_port = listener.local_addr().expect("mock addr").port();
    let _srv = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = "<!doctype html><html><head><title>Login Portal</title></head><body><h1>Sign In</h1><form method=\"POST\" action=\"/auth\"><input type=\"text\" name=\"user\"></form></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let http_path = dir.path().join(".floatsuite/requests/portal.http");
    fs::create_dir_all(http_path.parent().unwrap()).expect("rep dir");
    fs::write(
        &http_path,
        format!(
            "# @target http://127.0.0.1:{mock_port}\n# @auto-content-length true\nGET / HTTP/1.1\nHost: 127.0.0.1:{mock_port}\nConnection: close\n\n"
        ),
    )
    .expect("write portal.http");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.click(Role::TreeItem, "portal.http");
    h.click(Role::Button, "发送");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app
            .repeaters
            .values()
            .any(|r| r.history.len() == 1 && !r.sending)
    });

    // Pretty mode formats minified HTML across multiple lines.
    let rep_id = *h.app.repeaters.keys().next().expect("repeater id");
    assert!(
        h.app.repeaters[&rep_id]
            .resp_view_text
            .contains("<!doctype html>\n<html>\n  <head>\n    <title>Login Portal</title>"),
        "Pretty mode should indent HTML response, got:\n{}",
        h.app.repeaters[&rep_id].resp_view_text
    );

    // Switch to Render mode -> renders title, form, and "浏览器打开" button.
    h.click(Role::RadioButton, "Render");
    h.frame();
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name() == Some("Login Portal")),
        "Render header should display HTML <title>"
    );
    assert!(h.find(Role::Button, "在系统浏览器中打开").is_some());

    // Clicking "浏览器打开" opens the target request URL asynchronously on the background pool.
    let expected_url = format!("http://127.0.0.1:{mock_port}/");
    h.click(Role::Button, "在系统浏览器中打开");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("已在系统浏览器打开:") && m.contains(&expected_url))
    });
}

#[test]
fn sidebar_pins_default_items_toggles_custom_pin_and_responsive_split_with_ai_panel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let custom_file = dir.path().join("notes.md");
    fs::write(&custom_file, "# Target Notes\n").expect("write notes.md");
    let custom_dir = dir.path().join("api-specs");
    fs::create_dir_all(&custom_dir).expect("create api-specs");
    fs::write(custom_dir.join("auth.json"), "{\"ok\":true}").expect("write auth.json");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // 1) Default sidebar pins (`chat`, `stream.proxy`, `console.browser`, `requests`, `site`, `history.flow`)
    //    render via `ui.tree` above `.floatsuite` in that exact order.
    let fs_y = h.get(Role::TreeItem, ".floatsuite").center().1;
    let chat_pts = tree_item_centers(&h, "chat");
    let stream_pts = tree_item_centers(&h, "stream.proxy");
    let console_pts = tree_item_centers(&h, "console.browser");
    let repeater_pts = tree_item_centers(&h, "requests");
    let site_pts = tree_item_centers(&h, "site");
    let hist_pts = tree_item_centers(&h, "history.flow");
    assert_eq!(chat_pts.len(), 2, "chat should appear in both pinned and .floatsuite trees");
    assert_eq!(stream_pts.len(), 2, "stream.proxy should appear in both pinned and .floatsuite trees");
    assert_eq!(console_pts.len(), 2, "console.browser should appear in both pinned and .floatsuite trees");
    assert_eq!(repeater_pts.len(), 2, "repeater should appear in both pinned and .floatsuite trees");
    assert_eq!(site_pts.len(), 2, "site should appear in both pinned and .floatsuite trees");
    assert_eq!(hist_pts.len(), 2, "history.flow should appear in both pinned and .floatsuite trees");
    assert!(tree_item_centers(&h, "data.db").is_empty(), "data.db must no longer exist");
    assert!(
        chat_pts[0].1 < stream_pts[0].1
            && stream_pts[0].1 < console_pts[0].1
            && console_pts[0].1 < repeater_pts[0].1
            && repeater_pts[0].1 < site_pts[0].1
            && site_pts[0].1 < hist_pts[0].1
            && hist_pts[0].1 < fs_y,
        "default pinned order must be chat -> stream.proxy -> console.browser -> requests -> site -> history.flow above .floatsuite"
    );

    // Clicking pinned stream.proxy opens the Proxy tab directly.
    h.click_at(stream_pts[0]);
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::Proxy)
    );

    // 2) Right-click project file `notes.md` -> "置顶" pins it above `.floatsuite`; right-click
    //    pinned row -> "取消置顶" removes it.
    h.secondary_click(Role::TreeItem, "notes.md");
    h.frame();
    h.click(Role::MenuItem, "置顶");
    h.frame();
    let notes_pts = tree_item_centers(&h, "notes.md");
    assert_eq!(notes_pts.len(), 2);
    assert!(notes_pts[0].1 < fs_y);

    h.secondary_click_at(notes_pts[0]);
    h.frame();
    h.click(Role::MenuItem, "取消置顶");
    h.frame();
    assert_eq!(tree_item_centers(&h, "notes.md").len(), 1);

    // 2b) Right-click folder `api-specs` -> "置顶", expand it right inside the pinned `ui.tree`,
    //     and open its child `auth.json`!
    h.secondary_click(Role::TreeItem, "api-specs");
    h.frame();
    h.click(Role::MenuItem, "置顶");
    h.frame();
    let api_pts = tree_item_centers(&h, "api-specs");
    assert_eq!(api_pts.len(), 2);
    assert!(api_pts[0].1 < fs_y);
    assert!(tree_item_centers(&h, "auth.json").is_empty());

    h.click_at(api_pts[0]);
    h.frame();
    let auth_pts = tree_item_centers(&h, "auth.json");
    assert_eq!(auth_pts.len(), 1);
    assert!(auth_pts[0].1 < h.get(Role::TreeItem, ".floatsuite").center().1);
    h.click_at(auth_pts[0]);
    h.frame();
    assert!(
        h.app
            .files
            .values()
            .any(|f| f.path.file_name().and_then(|n| n.to_str()) == Some("auth.json")),
        "clicking child file inside expanded pinned folder should open it"
    );

    // 3) With the right AI sidebar open on a 1280px window, Repeater's Request|Response split
    //    rebalances proportionally so Response's `Render` button stays fully visible inside the pane.
    h.app.new_repeater_tab();
    h.app.ai_panel_visible = true;
    h.advance(Duration::from_millis(350));
    h.frame();
    let render_btn = h
        .find(Role::RadioButton, "Render")
        .expect("Repeater Render radio button");
    let ai_input = h
        .find(Role::MultilineTextInput, "AI 输入框")
        .expect("AI panel input");
    assert!(
        render_btn.rect().x + render_btn.rect().w <= ai_input.rect().x,
        "Repeater Render button ({:?}) must stay completely left of AI panel ({:?})",
        render_btn.rect(),
        ai_input.rect()
    );
}

#[test]
fn winc_markdown_preview_modes_folding_toc_and_links() {
    let dir = tempfile::tempdir().expect("tempdir");
    let agents_dir = dir.path().join(".agents");
    fs::create_dir_all(&agents_dir).expect("create .agents");
    let arch_md = agents_dir.join("ARCHITECTURE.md");
    fs::write(&arch_md, "# 架构规范\n\n模块边界说明。\n").expect("write ARCHITECTURE.md");
    let doc_path = dir.path().join("AGENTS.md");
    fs::write(
        &doc_path,
        r#"# FloatSuite

Rust 桌面 GUI 项目，采用 `cpui`（`0.4.3`）构建 Winc 风格轻量级 HTTP/HTTPS 抓包调试 IDE。

## 主题导航（按需读取）

| 主题 | 文档位置 | 何时阅读 |
| --- | --- | --- |
| 架构、模块边界与代码禁区 | [`.agents/ARCHITECTURE.md`](.agents/ARCHITECTURE.md) | 跨 crate 改动、并发/线程通信、安全与大报文不变量 |
| 工作台、文件优先模型与编辑器 | [`.agents/specs/workbench-and-files.md`](.agents/specs/workbench-and-files.md) | 改动 `.floatsuite/` 结构、侧栏/Tab/分隔条 |

## 项目级硬规则

- **工具链与配置**：Rust `edition = "2024"`、MSRV `1.89`。
- **交付验证闭环**：执行 `cargo check --all-targets` 与 `cargo test`。
"#,
    )
    .expect("write AGENTS.md");

    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // 1) Opening AGENTS.md defaults to Winc Preview mode and shows top-right Source|Split|Preview buttons.
    h.app.open_path(doc_path.clone());
    h.frame();
    h.frame();
    let file_id = match h.app.active_tab_id.and_then(|id| h.app.tabs.iter().find(|t| t.id == id)).map(|t| t.kind) {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected File tab, got {other:?}"),
    };
    assert_eq!(
        h.app.files.get(&file_id).map(|f| f.md_mode),
        Some(floatsuite_app::state::MarkdownViewMode::Preview)
    );
    assert!(h.find(Role::Button, "Markdown 源码视图").is_some());
    assert!(h.find(Role::Button, "Markdown 分栏预览").is_some());
    assert!(h.find(Role::Button, "Markdown 实时预览").is_some());

    // Optional visual verification capture (used during development).
    if let Ok(dump_path) = std::env::var("FLOATSUITE_DUMP_MD_PNG") {
        save_harness_png(&h, std::path::Path::new(&dump_path));
    }

    // 2) Clicking the H2 fold chevron collapses the table beneath it; clicking again expands it.
    assert!(
        h.all(Role::Link)
            .into_iter()
            .any(|el| el.name() == Some(".agents/ARCHITECTURE.md")),
        "code-link pill `.agents/ARCHITECTURE.md` should render as a clickable link"
    );
    h.click(Role::Button, "折叠标题第 5 行");
    h.frame();
    assert!(
        !h.all(Role::Link)
            .into_iter()
            .any(|el| el.name() == Some(".agents/ARCHITECTURE.md")),
        "folding H2 should hide the table beneath it"
    );
    h.click(Role::Button, "展开标题第 5 行");
    h.frame();
    assert!(
        h.all(Role::Link)
            .into_iter()
            .any(|el| el.name() == Some(".agents/ARCHITECTURE.md"))
    );

    // 3) Switching modes via the Winc top-bar buttons works cleanly (Source -> Split -> Preview).
    h.click(Role::Button, "Markdown 源码视图");
    h.frame();
    assert_eq!(
        h.app.files.get(&file_id).map(|f| f.md_mode),
        Some(floatsuite_app::state::MarkdownViewMode::Source)
    );
    h.click(Role::Button, "Markdown 分栏预览");
    h.frame();
    assert_eq!(
        h.app.files.get(&file_id).map(|f| f.md_mode),
        Some(floatsuite_app::state::MarkdownViewMode::Split)
    );
    h.click(Role::Button, "Markdown 实时预览");
    h.frame();
    assert_eq!(
        h.app.files.get(&file_id).map(|f| f.md_mode),
        Some(floatsuite_app::state::MarkdownViewMode::Preview)
    );

    // 4) Clicking the floating TOC bars opens the floating outline card ("目录大纲").
    h.click(Role::Button, "展开目录大纲");
    h.frame();
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name() == Some("目录大纲")),
        "clicking floating TOC bars should expand the outline card"
    );
    // Dismiss the floating outline card via Escape before clicking links underneath its backdrop.
    h.key(Key::Escape);
    h.frame();
    assert!(
        h.all(Role::Label)
            .into_iter()
            .all(|el| el.name() != Some("目录大纲")),
        "Escape should dismiss the floating TOC outline card"
    );

    // 5) Clicking the `.agents/ARCHITECTURE.md` code-link pill opens that file directly in FloatSuite.
    let link_center = h
        .all(Role::Link)
        .into_iter()
        .find(|el| el.name() == Some(".agents/ARCHITECTURE.md"))
        .expect("architecture link")
        .center();
    h.click_at(link_center);
    h.frame();
    assert!(
        h.app.tabs.iter().any(|t| t.title == "ARCHITECTURE.md"),
        "clicking relative Markdown link should open ARCHITECTURE.md in FloatSuite"
    );
}

#[test]
fn sidebar_pinned_items_support_drag_and_context_menu_reordering() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    let pinned_names = |app: &FloatSuiteApp| -> Vec<String> {
        app.tree_pinned
            .iter()
            .filter_map(|i| i.path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect()
    };
    let top_pinned_rect = |h: &Harness<FloatSuiteApp>, name: &str| {
        h.all(Role::TreeItem)
            .into_iter()
            .filter(|el| el.name() == Some(name))
            .min_by(|a, b| a.rect().y.total_cmp(&b.rect().y))
            .expect("pinned tree item")
            .rect()
    };

    // Default order: [chat, stream.proxy, console.browser, requests, site, history.flow]; pin `notes.md` to test
    // drag & context-menu reordering.
    assert_eq!(
        pinned_names(&h.app),
        vec![
            "chat",
            "stream.proxy",
            "console.browser",
            "requests",
            "site",
            "history.flow",
        ]
    );
    fs::write(dir.path().join("notes.md"), "# notes").expect("write notes.md");
    h.app.refresh_file_tree();
    h.frame();
    h.secondary_click(Role::TreeItem, "notes.md");
    h.frame();
    h.click(Role::MenuItem, "置顶");
    h.frame();
    assert_eq!(
        pinned_names(&h.app),
        vec![
            "chat",
            "stream.proxy",
            "console.browser",
            "requests",
            "site",
            "history.flow",
            "notes.md"
        ]
    );

    // 1) Drag `notes.md` onto the upper half of `chat` -> moves `notes.md` to index 0.
    let notes_rect = top_pinned_rect(&h, "notes.md");
    let chat_rect = top_pinned_rect(&h, "chat");
    h.drag_at(
        (
            notes_rect.x + notes_rect.w * 0.5,
            notes_rect.y + notes_rect.h * 0.5,
        ),
        (chat_rect.x + chat_rect.w * 0.5, chat_rect.y + chat_rect.h * 0.2),
    );
    h.frame();
    assert_eq!(
        pinned_names(&h.app),
        vec![
            "notes.md",
            "chat",
            "stream.proxy",
            "console.browser",
            "requests",
            "site",
            "history.flow"
        ]
    );

    // 2) Drag `notes.md` onto the lower half of `history.flow` -> moves `notes.md` to the end.
    let notes_rect2 = top_pinned_rect(&h, "notes.md");
    let hist_rect = top_pinned_rect(&h, "history.flow");
    h.drag_at(
        (
            notes_rect2.x + notes_rect2.w * 0.5,
            notes_rect2.y + notes_rect2.h * 0.5,
        ),
        (
            hist_rect.x + hist_rect.w * 0.5,
            hist_rect.y + hist_rect.h * 0.85,
        ),
    );
    h.frame();
    assert_eq!(
        pinned_names(&h.app),
        vec![
            "chat",
            "stream.proxy",
            "console.browser",
            "requests",
            "site",
            "history.flow",
            "notes.md"
        ]
    );

    // 3) Right-click `chat` -> "下移", then verify persisted order survives reload.
    let chat_rect2 = top_pinned_rect(&h, "chat");
    h.secondary_click_at((
        chat_rect2.x + chat_rect2.w * 0.5,
        chat_rect2.y + chat_rect2.h * 0.5,
    ));
    h.frame();
    h.click(Role::MenuItem, "下移");
    h.frame();
    assert_eq!(
        pinned_names(&h.app),
        vec![
            "stream.proxy",
            "chat",
            "console.browser",
            "requests",
            "site",
            "history.flow",
            "notes.md"
        ]
    );

    // Order is persisted to workspace-local `.floatsuite/conf/sidebar-pins.json` (not global!)
    // and survives workspace reload.
    assert!(
        dir.path().join(".floatsuite/conf/sidebar-pins.json").is_file(),
        "sidebar-pins.json must be stored in workspace .floatsuite/conf/"
    );
    assert!(
        !h.app
            .backend
            .config_dir()
            .join("sidebar-pins.json")
            .exists(),
        "sidebar-pins.json must NOT be written into global ~/.floatsuite/"
    );
    let ws_root = dir.path().to_path_buf();
    h.app.open_workspace(ws_root).expect("reopen workspace");
    h.frame();
    assert_eq!(
        pinned_names(&h.app),
        vec![
            "stream.proxy",
            "chat",
            "console.browser",
            "requests",
            "site",
            "history.flow",
            "notes.md"
        ]
    );
}

#[test]
fn sidebar_trailing_badges_and_winc_bottom_global_dock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repeater_dir = dir.path().join(".floatsuite/requests");
    fs::create_dir_all(&repeater_dir).expect("create repeater dir");
    fs::write(
        repeater_dir.join("probe.http"),
        "# @target https://api.example.com:443\nGET /v1/health HTTP/1.1\nHost: api.example.com\n\n",
    )
    .expect("write probe.http");
    let bundle_dir = dir
        .path()
        .join(".floatsuite/plugins/badge-demo.plugin");
    fs::create_dir_all(&bundle_dir).expect("create plugin bundle dir");
    fs::write(
        bundle_dir.join("index.js"),
        r#"
export const manifest = {
  id: "badge-demo",
  name: "角标演示插件",
  version: "0.1.0",
  scopes: [],
};

export function render() {
  return {
    title: "角标演示",
    body: [
      { type: "button", id: "set_num", label: "设数字角标" },
      { type: "button", id: "set_warn", label: "设告警角标" },
      { type: "button", id: "clear_badge", label: "清空角标" },
    ],
  };
}

export function onEvent(eventId) {
  if (eventId === "set_num") {
    floatsuite.badge.set(7);
  } else if (eventId === "set_warn") {
    floatsuite.badge.set({ text: "3", tone: "warning" });
  } else if (eventId === "clear_badge") {
    floatsuite.badge.clear();
  }
}
"#,
    )
    .expect("write badge-demo plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "badge-demo")
    });

    // Pin the plugin so it appears in both "置顶" and ".floatsuite/plugins/".
    h.app.toggle_sidebar_pin(bundle_dir.clone());
    // Seed built-in counters: history total = 12, proxy queue = 1.
    h.app.history.total_count = 12;
    h.app.proxy.queue.push(InterceptedRequest {
        id: 1,
        direction: floatsuite_proxy::InterceptDirection::Request,
        received_at_ms: 1_700_039_880_000,
        target: TargetEndpoint {
            scheme: "http".to_owned(),
            host: "example.com".to_owned(),
            port: 80,
        },
        head_text: "GET /test HTTP/1.1\nHost: example.com".to_owned(),
        body: RequestBody::Utf8(String::new()),
        was_chunked: false,
        original_wire: b"GET /test HTTP/1.1\r\nHost: example.com\r\n\r\n".to_vec(),
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.frame();
    h.frame();

    // 1) Built-in badges render for stream.proxy (1), history.flow (12), repeater (1).
    let has_badge = |h: &Harness<FloatSuiteApp>, needle: &str| {
        h.all(Role::Canvas)
            .into_iter()
            .chain(h.all(Role::Image))
            .chain(h.all(Role::GenericContainer))
            .any(|el| el.name() == Some(needle))
    };
    assert!(has_badge(&h, "角标 stream.proxy: 1"));
    assert!(has_badge(&h, "角标 history.flow: 12"));
    assert!(has_badge(&h, "角标 requests: 1"));

    // Bottom global dock matches Winc's single-row `> 大纲` (no redundant "全局" label row).
    assert!(
        !h.all(Role::Label)
            .into_iter()
            .any(|el| el.name() == Some("全局")),
        "workspace bottom global dock should omit the redundant '全局' label row"
    );
    assert!(h.find(Role::TreeItem, "~/.floatsuite").is_some());

    // 2) Open plugin page and trigger floatsuite.badge.set(7) -> badge renders on pinned plugin!
    h.app.open_path(bundle_dir.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "设数字角标").is_some()
    });
    h.click(Role::Button, "设数字角标");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_badges
            .get("badge-demo")
            .is_some_and(|b| b.text == "7")
    });
    h.frame();
    assert!(has_badge(&h, "角标 badge-demo.plugin: 7"));

    if let Ok(dump_path) = std::env::var("FLOATSUITE_DUMP_BADGE_PNG") {
        save_harness_png(&h, std::path::Path::new(&dump_path));
    }

    // 3) Plugin updates badge tone/text, then clears it completely.
    h.click(Role::Button, "设告警角标");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_badges
            .get("badge-demo")
            .is_some_and(|b| b.text == "3")
    });
    h.frame();
    assert!(has_badge(&h, "角标 badge-demo.plugin: 3"));

    h.click(Role::Button, "清空角标");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        !h.app.plugin_badges.contains_key("badge-demo")
    });
    h.frame();
    assert!(!has_badge(&h, "角标 badge-demo.plugin: 3"));
}

#[test]
fn sidebar_trailing_badges_render_strictly_behind_open_context_menu() {
    use floatsuite_app::{ThemeMode, build_theme};

    let dir = tempfile::tempdir().expect("tempdir");
    let repeater_dir = dir.path().join(".floatsuite/requests");
    fs::create_dir_all(&repeater_dir).expect("create repeater dir");
    fs::write(
        repeater_dir.join("login.http"),
        "# @target https://api.example.com:443\nPOST /v1/login HTTP/1.1\nHost: api.example.com\n\n",
    )
    .expect("write login.http");
    fs::write(
        repeater_dir.join("profile.http"),
        "# @target https://api.example.com:443\nGET /v1/profile HTTP/1.1\nHost: api.example.com\n\n",
    )
    .expect("write profile.http");

    let bundle_dir = dir.path().join(".floatsuite/plugins/fw-probe.plugin");
    fs::create_dir_all(&bundle_dir).expect("create fw-probe plugin bundle dir");
    fs::write(
        bundle_dir.join("index.js"),
        r#"
export const manifest = {
  id: "fw-probe",
  name: "Firewall Probe",
  version: "0.1.0",
  scopes: [],
};

export function render() {
  return {
    title: "Firewall Probe",
    body: [{ type: "text", value: "Ready" }],
  };
}
"#,
    )
    .expect("write fw-probe plugin");

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "fw-probe")
    });

    // Pin `fw-probe.plugin` at the bottom of "置顶" directly above `.floatsuite/`.
    h.app.toggle_sidebar_pin(bundle_dir.clone());
    h.app.history.total_count = 4;
    h.app.proxy.queue.push(InterceptedRequest {
        id: 1,
        direction: floatsuite_proxy::InterceptDirection::Request,
        received_at_ms: 1_700_039_880_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
        },
        head_text: "GET /v1/probe HTTP/1.1\nHost: api.example.com".to_owned(),
        body: RequestBody::Utf8(String::new()),
        was_chunked: false,
        original_wire: b"GET /v1/probe HTTP/1.1\r\nHost: api.example.com\r\n\r\n".to_vec(),
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.frame();
    h.frame();

    let badge_rects = |h: &Harness<FloatSuiteApp>, needle: &str| -> Vec<cpui::Rect> {
        let mut rects: Vec<cpui::Rect> = h
            .all(Role::Canvas)
            .into_iter()
            .chain(h.all(Role::Image))
            .chain(h.all(Role::GenericContainer))
            .filter(|el| el.name() == Some(needle))
            .map(|el| el.rect())
            .collect();
        rects.sort_by(|a, b| a.y.total_cmp(&b.y));
        rects
    };

    let proxy_badges = badge_rects(&h, "角标 stream.proxy: 1");
    assert_eq!(
        proxy_badges.len(),
        2,
        "expected stream.proxy badge in both 置顶 and .floatsuite/"
    );
    let top_proxy_badge = proxy_badges[0];
    let bottom_proxy_badge = proxy_badges[1];

    let history_badges = badge_rects(&h, "角标 history.flow: 4");
    assert_eq!(
        history_badges.len(),
        2,
        "expected history.flow badge in both 置顶 and .floatsuite/"
    );
    let repeater_badges = badge_rects(&h, "角标 requests: 2");
    assert_eq!(
        repeater_badges.len(),
        2,
        "expected repeater: 2 badge in both 置顶 and .floatsuite/"
    );

    // 1) Badges are 100% click-through: clicking directly on the blue `1` pill opens Proxy.
    h.click_at((
        top_proxy_badge.x + top_proxy_badge.w * 0.5,
        top_proxy_badge.y + top_proxy_badge.h * 0.5,
    ));
    h.frame();
    let active_is_proxy = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .is_some_and(|t| matches!(t.kind, TabKind::Proxy));
    assert!(
        active_is_proxy,
        "clicking directly on trailing badge pill must pass through to the tree row underneath"
    );

    let count_blue_accent_pixels =
        |pixels: &[u32], width: u32, height: u32, r: cpui::Rect| -> usize {
            let x0 = (r.x.floor().max(0.0) as u32).min(width);
            let y0 = (r.y.floor().max(0.0) as u32).min(height);
            let x1 = (r.x + r.w).ceil().max(0.0).min(width as f32) as u32;
            let y1 = (r.y + r.h).ceil().max(0.0).min(height as f32) as u32;
            let mut hits = 0usize;
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = pixels[(y * width + x) as usize];
                    let red = ((p >> 16) & 0xFF) as i32;
                    let blue = (p & 0xFF) as i32;
                    if blue > red + 40 && blue > 150 {
                        hits += 1;
                    }
                }
            }
            hits
        };

    // Baseline: both upper (pinned) and lower (.floatsuite/) blue badges are visibly painted.
    let snap_before = h.snapshot();
    assert!(
        count_blue_accent_pixels(
            &snap_before.pixels,
            snap_before.width,
            snap_before.height,
            top_proxy_badge
        ) > 40,
        "expected upper stream.proxy blue badge pixels before opening context menu"
    );
    assert!(
        count_blue_accent_pixels(
            &snap_before.pixels,
            snap_before.width,
            snap_before.height,
            bottom_proxy_badge
        ) > 40,
        "expected lower stream.proxy blue badge pixels before opening context menu"
    );

    // 2) Right-click `fw-probe.plugin` near the middle-right so the context menu extends down
    // directly over `.floatsuite/stream.proxy` (blue `1`), `history.flow` (`4`), and `repeater` (`2`).
    let probe_items: Vec<cpui::Rect> = h
        .all(Role::TreeItem)
        .into_iter()
        .filter(|el| el.name() == Some("fw-probe.plugin"))
        .map(|el| el.rect())
        .collect();
    assert!(!probe_items.is_empty(), "expected fw-probe.plugin tree item");
    let probe_rect = probe_items[0];
    let click_x = (bottom_proxy_badge.x - 40.0).max(probe_rect.x + 24.0);
    let click_y = probe_rect.y + probe_rect.h * 0.5;
    h.secondary_click_at((click_x, click_y));
    h.frame();

    assert!(
        h.find(Role::MenuItem, "打开插件页面").is_some(),
        "expected context menu to open on fw-probe.plugin"
    );

    // Verify the open context menu physically overlaps the lower `stream.proxy: 1` badge rect.
    let menu_items = h.all(Role::MenuItem);
    assert!(!menu_items.is_empty(), "expected open context menu items");
    let mut menu_x0 = f32::INFINITY;
    let mut menu_y0 = f32::INFINITY;
    let mut menu_x1 = f32::NEG_INFINITY;
    let mut menu_y1 = f32::NEG_INFINITY;
    for item in &menu_items {
        let r = item.rect();
        menu_x0 = menu_x0.min(r.x);
        menu_y0 = menu_y0.min(r.y);
        menu_x1 = menu_x1.max(r.x + r.w);
        menu_y1 = menu_y1.max(r.y + r.h);
    }
    let bottom_history_badge = history_badges[1];
    let repeater_badge = repeater_badges[1];
    for (name, r) in [
        ("lower stream.proxy: 1", bottom_proxy_badge),
        ("lower history.flow: 4", bottom_history_badge),
        ("repeater: 2", repeater_badge),
    ] {
        assert!(
            r.x >= menu_x0
                && r.x + r.w <= menu_x1
                && r.y >= menu_y0
                && r.y + r.h <= menu_y1,
            "test setup invariant: open context menu ({menu_x0}..{menu_x1}, {menu_y0}..{menu_y1}) must cover {name} ({r:?})"
        );
    }

    // 3) Pixel-level z-order check:
    // - Covered lower `stream.proxy: 1` blue badge MUST have 0 blue pixels bleeding through!
    // - Uncovered upper `stream.proxy: 1` badge in "置顶" MUST stay visibly painted!
    let snap_open = h.snapshot();
    assert_eq!(
        count_blue_accent_pixels(
            &snap_open.pixels,
            snap_open.width,
            snap_open.height,
            bottom_proxy_badge
        ),
        0,
        "covered lower stream.proxy badge must render strictly BEHIND the open context menu"
    );
    assert!(
        count_blue_accent_pixels(
            &snap_open.pixels,
            snap_open.width,
            snap_open.height,
            top_proxy_badge
        ) > 40,
        "uncovered upper stream.proxy badge must stay visibly painted while context menu is open"
    );

    if let Ok(dump_path) = std::env::var("FLOATSUITE_DUMP_SIDEBAR_CTX_PNG") {
        save_harness_png(&h, std::path::Path::new(&dump_path));
    }
}

#[test]
fn plugin_bundle_package_json_submodules_node_modules_and_instant_hot_reload() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle = dir.path().join(".floatsuite/plugins/modular-ui.plugin");
    fs::create_dir_all(bundle.join("src")).expect("mkdir src");
    fs::create_dir_all(bundle.join("lib")).expect("mkdir lib");
    fs::create_dir_all(bundle.join("node_modules/tiny-cjs")).expect("mkdir tiny-cjs");

    fs::write(
        bundle.join("package.json"),
        r#"{ "name": "modular-ui", "type": "module", "main": "./src/entry.js" }"#,
    )
    .expect("package.json");
    fs::write(bundle.join("rules.json"), r#"{ "name": "Shiro" }"#).expect("rules.json");
    let helper_path = bundle.join("lib/format.js");
    fs::write(
        &helper_path,
        r#"export function banner(n) { return "HOT_V1:" + n; }"#,
    )
    .expect("format.js");
    fs::write(
        bundle.join("node_modules/tiny-cjs/package.json"),
        r#"{ "name": "tiny-cjs", "main": "index.js" }"#,
    )
    .expect("tiny-cjs pkg");
    fs::write(
        bundle.join("node_modules/tiny-cjs/index.js"),
        r#"exports.shout = function(s) { return String(s).toUpperCase(); };"#,
    )
    .expect("tiny-cjs index");
    fs::write(
        bundle.join("src/entry.js"),
        r#"
import { banner } from "../lib/format";
import rules from "../rules.json";
import { shout } from "tiny-cjs";

export const manifest = {
  id: "modular-ui",
  name: "模块化热重载测试",
  version: "1.0.0",
  scopes: []
};

export function render() {
  return {
    title: "模块化热重载测试",
    body: [{ type: "text", text: shout(banner(rules.name)) }]
  };
}
"#,
    )
    .expect("entry.js");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(4), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "modular-ui")
    });

    // 1) Sidebar hides `node_modules` inside `.plugin/` so `npm install` never bloats the tree.
    let mut stack: Vec<&floatsuite_core::workspace::FileTreeNode> =
        h.app.floatsuite_tree.iter().collect();
    while let Some(node) = stack.pop() {
        assert_ne!(
            node.name, "node_modules",
            "node_modules inside .plugin/ must be excluded from sidebar tree"
        );
        stack.extend(node.children.iter());
    }

    // 2) Open `.plugin/` bundle -> renders result composed from submodule + rules.json + CJS package.
    h.app.open_plugin_bundle_tab(bundle.clone());
    pump_until(&mut h, Duration::from_secs(4), |h| {
        h.find(Role::Label, "HOT_V1:SHIRO").is_some()
    });

    // 3) Edit submodule `lib/format.js` in FloatSuite's editor and save (`save_active_tab`) ->
    //    triggers instant hot reload; switching back to the plugin tab displays the new output!
    h.app.open_file_tab(helper_path.clone());
    h.frame();
    let file_tab_id = match h
        .app
        .active_tab_id
        .and_then(|tid| h.app.tabs.iter().find(|t| t.id == tid))
        .map(|t| t.kind)
    {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected File tab for lib/format.js, got {other:?}"),
    };
    if let Some(f) = h.app.files.get_mut(&file_tab_id) {
        f.content = r#"export function banner(n) { return "HOT_V2:" + n; }"#.to_owned();
        f.dirty = true;
    }
    h.app.save_active_tab();
    assert!(
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("已保存并热重载插件")),
        "saving a submodule inside .plugin/ must immediately trigger plugin hot-reload"
    );

    // Switch back to the plugin render tab and verify fresh HOT_V2 output renders automatically!
    h.app.open_plugin_bundle_tab(bundle);
    pump_until(&mut h, Duration::from_secs(4), |h| {
        h.find(Role::Label, "HOT_V2:SHIRO").is_some()
    });
}

#[test]
fn sidebar_trailing_badge_stays_left_of_scrollbar_gutter() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Create enough files in the workspace so the main sidebar tree scrolls vertically and renders a scrollbar.
    for i in 0..35 {
        fs::write(dir.path().join(format!("item-{i:02}.txt")), "hello").expect("write item");
    }
    let mut h = Harness::with(
        Setup::new().size(1280, 620),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.history.total_count = 7;
    h.frame();
    h.frame();

    let badges: Vec<_> = h
        .all(Role::Canvas)
        .into_iter()
        .chain(h.all(Role::Image))
        .chain(h.all(Role::GenericContainer))
        .filter(|el| el.name() == Some("角标 history.flow: 7"))
        .collect();
    assert!(
        badges.len() >= 2,
        "expected history.flow badge in both pinned and main .floatsuite tree"
    );
    let lower_badge = badges
        .into_iter()
        .max_by(|a, b| a.rect().y.total_cmp(&b.rect().y))
        .expect("lower history badge")
        .rect();
    // Main tree row sits inside the scroll container (px=6); its right edge is 6pt inside the
    // scroll viewport. The badge must stay at least 8pt left of that row right edge (i.e. >= 14pt
    // left of the scroll viewport right edge) so its opaque shield never covers the scrollbar.
    let lower_row = h
        .all(Role::TreeItem)
        .into_iter()
        .filter(|el| el.name() == Some("history.flow"))
        .max_by(|a, b| a.rect().y.total_cmp(&b.rect().y))
        .expect("lower history.flow tree row")
        .rect();
    assert!(
        lower_badge.x + lower_badge.w <= lower_row.x + lower_row.w - 6.0,
        "trailing badge ({lower_badge:?}) must stay strictly left of the scrollbar gutter (lower_row={lower_row:?})"
    );

    // Selecting `history.flow` highlights the row with blue accent fill; the transparent fade
    // area of the badge canvas must NOT punch a white cutout hole through the selection highlight.
    h.click_at((lower_row.x + 48.0, lower_row.y + lower_row.h * 0.5));
    for _ in 0..8 {
        h.frame();
    }
    let snap = h.snapshot();
    let sample_y = (lower_badge.y + lower_badge.h * 0.5).round() as u32;
    let sample_x_inside_row = (lower_badge.x - 8.0).round() as u32;
    let sample_x_inside_badge_fade = (lower_badge.x + 4.0).round() as u32;
    let px_row = snap.pixels[(sample_y * snap.width + sample_x_inside_row) as usize];
    let px_fade = snap.pixels[(sample_y * snap.width + sample_x_inside_badge_fade) as usize];
    assert_eq!(
        px_fade, px_row,
        "non-overlapping badge canvas must stay transparent over selected row highlight (fade={px_fade:#010x} vs row={px_row:#010x})"
    );
}

#[test]
fn sidebar_pinned_and_global_sections_push_dividers_past_legacy_fixed_caps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pinned_folder = dir.path().join("big-pinned");
    fs::create_dir_all(&pinned_folder).expect("mkdir big-pinned");
    for i in 0..14 {
        fs::write(pinned_folder.join(format!("p-{i:02}.js")), "export {};").expect("write p");
    }

    let mut h = Harness::with(
        Setup::new().size(1280, 840),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    // 1) Pin & expand `big-pinned` (14 children -> ~450pt total). The pinned section must grow
    //    well past the old 260pt ceiling so `p-13.js` is rendered directly without cramped clipping.
    h.app.toggle_sidebar_pin(pinned_folder.clone());
    h.app.pinned_tree_expanded.insert(pinned_folder.clone());
    h.frame();
    h.frame();

    let first_pinned = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|el| el.name() == Some("p-00.js"))
        .expect("p-00.js visible")
        .rect();
    let last_pinned = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|el| el.name() == Some("p-13.js"))
        .expect("p-13.js visible")
        .rect();
    let pinned_span = (last_pinned.y + last_pinned.h) - first_pinned.y;
    assert!(
        pinned_span > 300.0,
        "expanded pinned folder should push divider past legacy 260pt cap (span={pinned_span})"
    );
    let main_floatsuite_row = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|el| el.name() == Some(".floatsuite"))
        .expect(".floatsuite visible")
        .rect();
    assert!(
        main_floatsuite_row.y >= last_pinned.y + last_pinned.h - 2.0,
        "divider and .floatsuite ({main_floatsuite_row:?}) must be pushed cleanly below expanded pinned items ({last_pinned:?})"
    );

    // 2) Collapse pinned folder, populate global `~/.floatsuite/plugins` with 12 entries, and
    //    expand global `~/.floatsuite` -> global dock must expand well past the old 220pt cap!
    h.app.pinned_tree_expanded.clear();
    let global_root = h.app.global_dir.root.clone();
    let global_plugins = global_root.join("plugins");
    fs::create_dir_all(&global_plugins).expect("mkdir global plugins");
    for i in 0..12 {
        fs::write(global_plugins.join(format!("g-{i:02}.js")), "export {};").expect("write g");
    }
    h.app.refresh_file_tree();
    h.app.tree_expanded.insert(global_root);
    h.app.tree_expanded.insert(global_plugins);
    h.frame();
    h.frame();

    let first_global = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|el| el.name() == Some("g-00.js"))
        .expect("g-00.js visible")
        .rect();
    let last_global = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|el| el.name() == Some("g-11.js"))
        .expect("g-11.js visible")
        .rect();
    let global_span = (last_global.y + last_global.h) - first_global.y;
    assert!(
        global_span > 260.0,
        "expanded ~/.floatsuite dock should push divider up past legacy 220pt cap (span={global_span})"
    );
}

#[test]
fn ai_custom_model_profiles_configure_limits_reasoning_map_vision_and_context_breakdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.global_dir.config.ai_model = "auto/deepseek-v4.1-flash".to_owned();
    app.global_dir.config.ai_reasoning_effort = "max".to_owned();
    app.persist_ai_config().expect("persist initial ai config");

    let mut h = Harness::with(Setup::new().size(1280, 1400), app);
    h.app
        .open_settings_tab(floatsuite_app::state::SettingsSection::Ai);
    h.frame();
    h.frame();

    // 1) Click "配置当前模型" inside `@slot:ai.model_profiles` -> seeds card for active model.
    h.click(Role::Button, "配置当前模型");
    h.frame();
    assert_eq!(h.app.global_dir.config.ai_models.len(), 1);
    assert_eq!(
        h.app.global_dir.config.ai_models[0].id,
        "auto/deepseek-v4.1-flash"
    );

    // 2) Fill human-friendly `1M` context window, `384K` max output, and custom `max` API value.
    h.click(Role::TextInput, "上下文窗口 0");
    h.type_text("1M");
    h.frame();
    h.click(Role::TextInput, "最大输出 token 0");
    h.type_text("384K");
    h.frame();

    // Update the 3rd default tier (`max`) API parameter value to `max_thinking` and toggle image off.
    h.app.global_dir.config.ai_models[0].reasoning_levels[2].api_value = "max_thinking".to_owned();
    h.app.persist_ai_config().expect("persist profile");
    h.frame();

    // 3) Effective model info & built chat config immediately honor the custom profile over models.dev!
    let info = h
        .app
        .effective_ai_model_info()
        .expect("custom profile provides effective model info");
    assert_eq!(info.limit_context, Some(1_000_000));
    assert_eq!(info.limit_output, Some(384_000));
    assert!(h.app.active_ai_model_supports_image());

    let chat_cfg = h.app.build_ai_chat_config();
    assert_eq!(chat_cfg.context_limit_tokens, Some(1_000_000));
    assert_eq!(chat_cfg.max_tokens, 384_000);
    assert_eq!(chat_cfg.reasoning_effort, "max_thinking");

    // 4) Unchecking "图片" disables image attachment capability for this model.
    h.click(Role::CheckBox, "模型图片输入 0");
    h.frame();
    assert!(!h.app.active_ai_model_supports_image());

    // 5) Context usage reconciles API-reported prompt tokens via `tools_overhead_tokens` and uses 1M limit.
    h.app.ai.last_usage_tokens = Some(46_000);
    h.app.ai.last_usage_msg_count = h.app.ai.messages.len();
    let usage = h.app.ai_context_usage();
    assert_eq!(usage.limit_tokens, Some(1_000_000));
    assert_eq!(usage.total_tokens, 46_000);
    assert_eq!(
        usage.system_tokens + usage.history_tokens + usage.tools_overhead_tokens,
        46_000,
        "API-reported context breakdown must sum to 100% of total tokens"
    );
}

#[test]
fn winc_alt_click_expands_and_collapses_entire_directory_subtree_and_markdown_headings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let deep_a = dir.path().join("pkg/a/b/c");
    let deep_d = dir.path().join("pkg/d/e");
    fs::create_dir_all(&deep_a).expect("mkdir deep_a");
    fs::create_dir_all(&deep_d).expect("mkdir deep_d");
    fs::write(deep_a.join("leaf.txt"), "leaf").expect("write leaf");
    fs::write(deep_d.join("other.txt"), "other").expect("write other");
    let md_path = dir.path().join("guide.md");
    fs::write(
        &md_path,
        "# Top\n\nintro\n\n## Sub A\n\nbody A\n\n### Leaf A1\n\ndeep A1\n\n## Sub B\n\nbody B\n",
    )
    .expect("write md");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();
    h.frame();

    let pkg_dir = dir.path().join("pkg");
    let a_dir = dir.path().join("pkg/a");
    let b_dir = dir.path().join("pkg/a/b");
    let c_dir = dir.path().join("pkg/a/b/c");
    let d_dir = dir.path().join("pkg/d");
    let e_dir = dir.path().join("pkg/d/e");

    assert!(!h.app.tree_expanded.contains(&pkg_dir));

    // 1) Alt+Click on collapsed `pkg` folder row -> recursively expands ALL nested folders!
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(Some(true));
    h.click(Role::TreeItem, "pkg");
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(None);
    h.frame();
    h.frame();

    for p in [&pkg_dir, &a_dir, &b_dir, &c_dir, &d_dir, &e_dir] {
        assert!(
            h.app.tree_expanded.contains(p),
            "Alt+Click on collapsed folder must expand descendant {}",
            p.display()
        );
    }

    // 2) Alt+Click on expanded `pkg` folder row -> recursively collapses ALL nested folders!
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(Some(true));
    h.click(Role::TreeItem, "pkg");
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(None);
    h.frame();
    h.frame();

    for p in [&pkg_dir, &a_dir, &b_dir, &c_dir, &d_dir, &e_dir] {
        assert!(
            !h.app.tree_expanded.contains(p),
            "Alt+Click on expanded folder must collapse descendant {}",
            p.display()
        );
    }

    // 3) Alt+Click directly on the leading chevron arrow of `pkg` -> also expands ALL descendants!
    let pkg_rect = h.get(Role::TreeItem, "pkg").rect();
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(Some(true));
    h.click_at((pkg_rect.x + 14.0, pkg_rect.y + pkg_rect.h * 0.5));
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(None);
    h.frame();
    h.frame();

    for p in [&pkg_dir, &a_dir, &b_dir, &c_dir, &d_dir, &e_dir] {
        assert!(
            h.app.tree_expanded.contains(p),
            "Alt+Click on folder chevron arrow must expand descendant {}",
            p.display()
        );
    }

    // 4) Markdown preview: Alt+Click on `# Top` fold chevron folds ALL descendant headings,
    //    and Alt+Click again unfolds ALL of them!
    h.app.open_file_tab(md_path);
    h.frame();
    h.frame();
    let file_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected markdown file tab, got {other:?}"),
    };
    let fold_btn = h.get(Role::Button, "折叠标题第 1 行").rect();
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(Some(true));
    h.click_at((fold_btn.x + fold_btn.w * 0.5, fold_btn.y + fold_btn.h * 0.5));
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(None);
    h.frame();
    let folded_count = h.app.files[&file_id].md_folded_headings.len();
    assert!(
        folded_count >= 4,
        "Alt+Click on top Markdown heading must fold all nested headings, got {folded_count}"
    );

    let unfold_btn = h.get(Role::Button, "展开标题第 1 行").rect();
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(Some(true));
    h.click_at((
        unfold_btn.x + unfold_btn.w * 0.5,
        unfold_btn.y + unfold_btn.h * 0.5,
    ));
    floatsuite_app::macos_titlebar::set_alt_modifier_override_for_test(None);
    h.frame();
    assert!(
        h.app.files[&file_id].md_folded_headings.is_empty(),
        "Alt+Click on folded top Markdown heading must unfold all nested headings"
    );
}

#[test]
fn sidebar_inline_new_and_rename_render_in_place_at_target_row() {
    use cpui::Key;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    let repeater_dir = dir.path().join(".floatsuite/requests");
    // Ensure `repeater` starts collapsed just like the reported screenshot.
    h.app.tree_expanded.remove(&repeater_dir);
    h.frame();
    h.frame();

    // 1) Right-click collapsed `.floatsuite/repeater` (the one inside `.floatsuite`, below
    //    `.floatsuite` header, distinct from pinned `repeater`) -> `新建 Repeater (.http)`:
    //    `repeater` must auto-expand and the inline input must render directly inside `repeater`
    //    (below `repeater` and NEVER above `.floatsuite`).
    let fs_rect = h.get(Role::TreeItem, ".floatsuite").rect();
    let main_rep_rect = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|el| el.name() == Some("requests") && el.rect().y > fs_rect.y)
        .expect(".floatsuite/repeater row")
        .rect();
    h.secondary_click_at((
        main_rep_rect.x + main_rep_rect.w * 0.5,
        main_rep_rect.y + main_rep_rect.h * 0.5,
    ));
    h.click(Role::MenuItem, "新建 Request (.http)");
    for _ in 0..8 {
        h.frame();
    }
    assert!(
        h.app.tree_expanded.contains(&repeater_dir),
        "creating inside collapsed repeater dir must auto-expand repeater"
    );
    let fs_rect = h.get(Role::TreeItem, ".floatsuite").rect();
    let rep_rect = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|el| el.name() == Some("requests") && el.rect().y > fs_rect.y)
        .expect(".floatsuite/repeater row after expand")
        .rect();
    let input_rect = h.get(Role::TextInput, "侧栏名称输入").rect();
    assert!(
        input_rect.y >= rep_rect.y + rep_rect.h - 2.0,
        "new-file input must render below repeater row (rep={rep_rect:?}, input={input_rect:?})"
    );
    assert!(
        input_rect.y > fs_rect.y + fs_rect.h,
        "new-file input must NOT render above .floatsuite (fs={fs_rect:?}, input={input_rect:?})"
    );
    assert!(
        input_rect.y <= rep_rect.y + rep_rect.h + 12.0,
        "new-file input must appear directly as first child of repeater (rep={rep_rect:?}, input={input_rect:?})"
    );
    h.shortcut(Shortcut::command('a'));
    h.type_text("auth.http");
    h.key(Key::Enter);
    for _ in 0..4 {
        h.frame();
    }
    assert!(repeater_dir.join("auth.http").is_file());

    // 2) Double-click `auth.http` inside `repeater/` -> inline Rename input must render directly
    //    over `auth.http`'s own row, NEVER jumping to the top above `.floatsuite`.
    let auth_rect = h.get(Role::TreeItem, "auth.http").rect();
    h.double_click(Role::TreeItem, "auth.http");
    h.frame();
    let rename_rect = h.get(Role::TextInput, "侧栏名称输入").rect();
    assert!(
        (rename_rect.y - auth_rect.y).abs() <= 6.0,
        "rename input must overlay auth.http's exact row (auth={auth_rect:?}, rename={rename_rect:?})"
    );
    assert!(
        rename_rect.y > rep_rect.y,
        "rename input must stay inside repeater below repeater row (rep={rep_rect:?}, rename={rename_rect:?})"
    );
    h.shortcut(Shortcut::command('a'));
    h.type_text("auth2.http");
    h.key(Key::Enter);
    h.frame();
    assert!(repeater_dir.join("auth2.http").is_file());
    assert!(!repeater_dir.join("auth.http").exists());

    // 3) Double-click `侧栏空白区` (workspace root) -> inline New File input must render below
    //    `.floatsuite` (inside the workspace project files section), NOT above `.floatsuite`.
    h.double_click(Role::Canvas, "侧栏空白区");
    h.frame();
    let root_input_rect = h.get(Role::TextInput, "侧栏名称输入").rect();
    let fs_rect_after = h.get(Role::TreeItem, ".floatsuite").rect();
    let rep_rect_after = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|el| el.name() == Some("requests") && el.rect().y > fs_rect_after.y)
        .expect(".floatsuite/repeater row after")
        .rect();
    assert!(
        root_input_rect.y > rep_rect_after.y + rep_rect_after.h,
        "workspace-root new-file input must render below .floatsuite tree (fs={fs_rect_after:?}, rep={rep_rect_after:?}, input={root_input_rect:?})"
    );
    h.key(Key::Escape);
}

#[test]
fn site_folder_tree_renders_recursively_for_parent_and_leaf_with_extras_and_scope() {
    use floatsuite_core::site::{
        SiteCaptureMode, SiteIssue, SiteScopeConfig, append_site_issue,
        materialize_record_to_site, write_site_notes,
    };
    use floatsuite_core::storage::{HistoryDetail, HistorySummary};

    let dir = tempfile::tempdir().expect("tempdir");
    let ws = floatsuite_core::workspace::Workspace::open(dir.path().to_path_buf())
        .expect("open workspace");
    assert!(ws.site_dir().is_dir(), ".floatsuite/site must exist");
    assert!(
        ws.site_scope_path().is_file(),
        ".floatsuite/site/scope.toml must be seeded"
    );

    // Seed URI-ordered site tree: api.example.com/443/v1/login (GET + POST) and /v1 (GET)
    // plus notes.md, issues.jsonl, and an arbitrary user extra file `poc.py`.
    let scope = SiteScopeConfig {
        mode: SiteCaptureMode::All,
        ..Default::default()
    };
    let make_detail = |id: i64, method: &str, path: &str, status: u16| HistoryDetail {
        summary: HistorySummary {
            id,
            timestamp_ms: 1_700_000_000_000 + id,
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
            method: method.to_owned(),
            path: path.to_owned(),
            query: String::new(),
            status_code: status,
            response_len: 64,
            mime_type: "application/json".to_owned(),
            duration_ms: 18,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
        },
        request_raw: format!("{method} {path} HTTP/1.1\r\nHost: api.example.com\r\n\r\n")
            .into_bytes(),
        response_raw: format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n\r\n{{\"path\":\"{path}\"}}"
        )
        .into_bytes(),
        response_content_encoding: None,
    };

    let v1_dir = materialize_record_to_site(
        &ws.site_dir(),
        &make_detail(1, "GET", "/v1", 200),
        &scope,
        false,
    )
    .unwrap()
    .expect("v1 dir");
    let login_dir = materialize_record_to_site(
        &ws.site_dir(),
        &make_detail(2, "POST", "/v1/login", 200),
        &scope,
        false,
    )
    .unwrap()
    .expect("login dir");
    assert_eq!(login_dir, ws.site_dir().join("api.example.com/443/v1/login"));

    write_site_notes(&login_dir, "# Login Audit\nVerified token flow.").expect("notes");
    append_site_issue(
        &login_dir,
        &SiteIssue {
            title: "Weak Cookie Flag".to_owned(),
            severity: "medium".to_owned(),
            detail: "Missing HttpOnly".to_owned(),
            source: "manual".to_owned(),
            flow_id: Some(2),
            created_at_ms: 1_700_000_000_100,
        },
    )
    .expect("issue");
    std::fs::write(login_dir.join("poc.py"), "print('hi')\n").expect("write poc.py");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();
    h.frame();

    // 1) Click `site` in sidebar -> opens SiteNode root overview tab (renderable dir!)
    click_first_tree_item(&mut h, "site");
    for _ in 0..12 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        h.app.poll_backend();
        h.frame();
        if h.find(Role::Button, "进入站点目录 api.example.com").is_some() {
            break;
        }
    }
    assert!(
        h.find(Role::Button, "进入站点目录 api.example.com").is_some(),
        "clicking site root must render child host api.example.com"
    );

    // 2) Drill down parent folder `api.example.com` -> `443` -> `v1` -> `login`:
    //    parent folders render their child summaries; leaf folder renders Request/Response + extras!
    h.click(Role::Button, "进入站点目录 api.example.com");
    for _ in 0..12 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        h.app.poll_backend();
        h.frame();
        if h.find(Role::Button, "进入站点目录 443").is_some() {
            break;
        }
    }
    assert!(
        h.find(Role::Button, "进入站点目录 443").is_some(),
        "host folder must render port 443 child"
    );

    // Navigate directly to `/v1` (which is BOTH parent of `login` AND has its own `GET.http`)
    h.app.open_path(v1_dir.clone());
    for _ in 0..12 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        h.app.poll_backend();
        h.frame();
        if h.find(Role::Button, "进入站点目录 login").is_some() {
            break;
        }
    }
    assert!(
        h.find(Role::Button, "进入站点目录 login").is_some(),
        "parent path /v1 must render child login folder"
    );
    assert!(
        h.find(Role::Button, "请求与响应 (1)").is_some(),
        "parent path /v1 with own GET.http must also offer 请求与响应 tab"
    );

    // 3) Click `login` leaf -> defaults to Endpoint Request/Response view, plus Issues / Notes / Extra files!
    h.click(Role::Button, "进入站点目录 login");
    for _ in 0..12 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        h.app.poll_backend();
        h.frame();
        if h.find(Role::Button, "在 Request 中打开此端点").is_some() {
            break;
        }
    }
    assert!(
        h.find(Role::Button, "在 Request 中打开此端点").is_some(),
        "leaf endpoint folder must render Request/Response with Repeater open button"
    );
    assert!(h.find(Role::Button, "发现 (1)").is_some());
    assert!(h.find(Role::Button, "其他文件 (1)").is_some());

    // Switch to 其他文件 -> clicking `poc.py` opens it in the native editor tab!
    h.click(Role::Button, "其他文件 (1)");
    h.frame();
    h.click(Role::Button, "打开附加文件 poc.py");
    h.frame();
    assert!(
        h.app.tabs.iter().any(|t| t.title == "poc.py"),
        "clicking extra file poc.py inside site leaf must open poc.py editor tab"
    );
}

#[test]
fn ai_window_switch_autofocuses_composer_and_winc_sidebar_context_menu_works() {
    use cpui::Key;

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
    std::fs::write(dir.path().join("src/app.rs"), "pub fn run() {}\n").expect("write app.rs");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();
    h.frame();

    // 1) Switching from a file tab back to an AI Chat main tab must auto-focus the AI composer.
    h.app.open_ai_chat_tab(None);
    let ai_tab_id = h.app.active_tab_id.expect("ai tab id");
    h.frame();
    h.app.open_file_tab(dir.path().join("src/app.rs"));
    h.frame();
    assert!(!h.app.ai.input_focused);

    h.app.activate_tab(ai_tab_id);
    h.frame();
    h.frame();
    assert!(
        h.app.ai.input_focused,
        "activating an AiChat main tab must auto-focus the AI composer input"
    );
    h.type_text("hello ai");
    h.frame();
    assert_eq!(h.app.ai.input, "hello ai");
    h.app.ai.input.clear();

    // 2) Opening the right AI panel must auto-focus the AI composer after slide-in settles.
    h.app.open_file_tab(dir.path().join("src/app.rs"));
    h.frame();
    h.app.toggle_ai_panel();
    for _ in 0..20 {
        h.frame();
    }
    assert!(
        h.app.ai.input_focused,
        "opening the right AI panel must auto-focus the AI composer input after slide-in"
    );

    // 3) Winc-aligned sidebar context menus on blank area, directory, and file:
    //    - Blank area right-click -> `新建文件` creates a file in workspace root.
    h.secondary_click(Role::Canvas, "侧栏空白区");
    h.click(Role::MenuItem, "新建文件");
    h.frame();
    h.type_text("blank_created.txt");
    h.key(Key::Enter);
    h.frame();
    assert!(dir.path().join("blank_created.txt").is_file());

    //    - Directory right-click -> `在终端中打开` opens bottom terminal rooted at `src/`,
    //      and `在目录中查找` switches sidebar to Search scoped to `src/**`.
    h.secondary_click(Role::TreeItem, "src");
    h.click(Role::MenuItem, "在终端中打开");
    h.frame();
    assert!(h.app.bottom_terminal_open);
    assert_eq!(
        h.app
            .bottom_terminals
            .get(h.app.active_bottom_terminal)
            .map(|t| t.cwd.clone()),
        Some(dir.path().join("src"))
    );

    h.secondary_click(Role::TreeItem, "src");
    h.click(Role::MenuItem, "在目录中查找");
    h.frame();
    assert_eq!(h.app.sidebar_mode, floatsuite_app::state::SidebarMode::Search);
    assert_eq!(h.app.global_search.include_glob, "src/**");
}

#[test]
fn every_http_message_surface_supports_right_click_repeater_and_plugin_actions() {
    use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
    use floatsuite_core::storage::{HistoryStore, NewHistoryEntry};
    use floatsuite_proxy::{InterceptDirection, InterceptedRequest};

    let dir = tempfile::tempdir().expect("tempdir");
    let ws_root = dir.path().to_path_buf();
    let plugins_dir = ws_root.join(".floatsuite/plugins");
    std::fs::create_dir_all(&plugins_dir).expect("mkdir plugins");

    // 1) Install an HTTP-message plugin (mirroring framework-fingerprint style targets)
    //    AND a plugin page rendering a raw `http_view` WITHOUT an explicit `context` field.
    let probe_dir = plugins_dir.join("packet-probe.plugin");
    std::fs::create_dir_all(&probe_dir).expect("mkdir probe");
    std::fs::write(
        probe_dir.join("index.js"),
        r#"
export const manifest = {
  id: "packet-probe",
  name: "报文探测",
  version: "1.0.0",
  actions: [
    {
      id: "probe-pkt",
      title: "报文插件处理",
      targets: ["history.request", "history.response", "proxy.request", "proxy.response", "repeater"],
    },
  ],
};
export function onAction(actionId, ctx) {
  const host = ctx.request ? ctx.request.host : "no-req";
  const st = ctx.response ? String(ctx.response.status) : "no-resp";
  return { notify: `probe:${ctx.target}:${host}:${st}` };
}
"#,
    )
    .expect("write probe plugin");

    let page_dir = plugins_dir.join("raw-http-view.plugin");
    std::fs::create_dir_all(&page_dir).expect("mkdir raw-http-view");
    std::fs::write(
        page_dir.join("index.js"),
        r#"
export const manifest = {
  id: "raw-http-view",
  name: "报文展示页",
  version: "1.0.0",
};
export function render() {
  return {
    title: "报文展示页",
    body: [
      {
        type: "httpView",
        title: "无Context探测报文",
        raw: "POST /shiro-check HTTP/1.1\r\nHost: 10.66.66.2:32772\r\nCookie: rememberMe=1\r\n\r\nhello=1",
      },
    ],
  };
}
"#,
    )
    .expect("write raw-http-view plugin");

    // Seed one History flow BEFORE opening so Site auto-backfill + History both have a real packet.
    let history_db = ws_root.join(".floatsuite/history.flow");
    std::fs::create_dir_all(history_db.parent().unwrap()).expect("mkdir .floatsuite");
    let store = HistoryStore::open(&history_db).expect("open history db");
    let req_raw = b"POST /api/login HTTP/1.1\r\nHost: target.example.test:8443\r\nContent-Type: application/json\r\n\r\n{\"u\":\"admin\"}";
    let resp_raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}";
    let flow_id = store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_000_000,
            scheme: "https".to_owned(),
            host: "target.example.test".to_owned(),
            port: 8443,
            method: "POST".to_owned(),
            path: "/api/login".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "application/json".to_owned(),
            duration_ms: 12,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: req_raw.to_vec(),
            response_raw: resp_raw.to_vec(),
            response_content_encoding: None,
        })
        .expect("insert history row")
        .id;
    drop(store);

    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(ws_root.clone())),
    );
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "packet-probe")
            && h.app
                .plugins
                .list
                .iter()
                .any(|p| p.manifest.id == "raw-http-view")
    });

    // -------------------------------------------------------------------------
    // A) History Request & Response panes: right-click "发送到 Repeater" + plugin
    // -------------------------------------------------------------------------
    h.app.open_history_tab();
    pump_until(&mut h, Duration::from_secs(3), |h| !h.app.history.rows.is_empty());
    h.app.select_history_row(flow_id);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .history
            .selected_detail
            .as_ref()
            .is_some_and(|d| d.summary.id == flow_id)
    });
    h.frame();

    h.secondary_click(Role::MultilineTextInput, "Request 报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_some()
            && h.find(Role::MenuItem, "收录到 Site").is_some()
            && h.find(Role::MenuItem, "复制为 curl").is_some()
            && h.find(Role::MenuItem, "复制 URL").is_some(),
        "History Request canvas must share the exact same packet actions as History rows"
    );
    assert!(
        h.find(Role::MenuItem, "报文探测 · 报文插件处理").is_some(),
        "History Request canvas must offer plugin action"
    );
    h.click(Role::MenuItem, "保存为 Request");
    h.frame();
    assert!(
        matches!(
            h.app
                .active_tab_id
                .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
                .map(|t| t.kind),
            Some(TabKind::Repeater(_))
        ),
        "History Request right-click '发送到 Repeater' must open a Repeater tab"
    );

    // Also verify Request canvas right-click "保存为新 Request" forks a second Request tab!
    let rep_count_before = h.app.repeaters.len();
    h.secondary_click(Role::MultilineTextInput, "Request 请求报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "保存为新 Request").is_some(),
        "Request canvas must offer '保存为新 Request'"
    );
    assert!(
        h.find(Role::MenuItem, "报文探测 · 报文插件处理").is_some(),
        "Request canvas must offer plugin action"
    );
    h.click(Role::MenuItem, "保存为新 Request");
    h.frame();
    assert_eq!(
        h.app.repeaters.len(),
        rep_count_before + 1,
        "Request right-click '保存为新 Request' must duplicate into a new Request tab"
    );

    // Return to History and verify Response canvas right-click plugin action + Send to Repeater
    h.app.open_history_tab();
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "Response 报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_some(),
        "History Response canvas must offer '发送到 Repeater'"
    );
    h.click(Role::MenuItem, "报文探测 · 报文插件处理");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .status_message
            .as_deref()
            .is_some_and(|s| s.contains("probe:history.response:target.example.test:200"))
    });

    // -------------------------------------------------------------------------
    // B) Site Node Request & Response panes: right-click "发送到 Repeater" + plugin
    // -------------------------------------------------------------------------
    let endpoint_dir = ws_root.join(".floatsuite/site/target.example.test/8443/api/login");
    pump_until(&mut h, Duration::from_secs(5), |_| endpoint_dir.is_dir());
    h.app.open_site_node_tab(endpoint_dir.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .site_tabs
            .values()
            .any(|st| st.path == endpoint_dir && st.snapshot.is_some())
    });
    h.frame();

    h.secondary_click(Role::MultilineTextInput, "Site Request 报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_some(),
        "Site Request canvas must offer '发送到 Repeater'"
    );
    h.click(Role::MenuItem, "报文探测 · 报文插件处理");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .status_message
            .as_deref()
            .is_some_and(|s| s.contains("probe:history.request:target.example.test:200"))
    });

    let rep_count_before_site = h.app.repeaters.len();
    h.secondary_click(Role::MultilineTextInput, "Site Response 报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_some(),
        "Site Response canvas must offer '发送到 Repeater'"
    );
    assert!(
        h.find(Role::MenuItem, "报文探测 · 报文插件处理").is_some(),
        "Site Response canvas must offer plugin action"
    );
    h.click(Role::MenuItem, "保存为 Request");
    h.frame();
    assert_eq!(
        h.app.repeaters.len(),
        rep_count_before_site + 1,
        "Site Response right-click '发送到 Repeater' must open a new Repeater tab"
    );

    // -------------------------------------------------------------------------
    // C) Proxy Intercepted Response dual pane: both Request & Response canvases
    //    support "发送到 Repeater" + plugin actions (with full req + resp context!)
    // -------------------------------------------------------------------------
    h.app.open_proxy_tab();
    h.app.proxy.queue.push(InterceptedRequest {
        id: 77,
        direction: InterceptDirection::Response,
        received_at_ms: 1_700_000_001_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "proxy.example.test".to_owned(),
            port: 443,
        },
        head_text: "HTTP/1.1 200 OK\nContent-Type: application/json".to_owned(),
        body: RequestBody::Utf8("{\"intercepted\":true}".to_owned()),
        original_wire: b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"intercepted\":true}".to_vec(),
        was_chunked: false,
        request_summary: Some("POST /v2/submit".to_owned()),
        associated_request: Some(
            "POST /v2/submit HTTP/1.1\nHost: proxy.example.test\nX-Token: abc\n\n{\"a\":1}"
                .to_owned(),
        ),
        status_code: Some(200),
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.select_intercept(77);
    h.frame();

    h.secondary_click(Role::MultilineTextInput, "拦截响应报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_some()
            && h.find(Role::MenuItem, "Forward").is_some()
            && h.find(Role::MenuItem, "Drop").is_some()
            && h.find(Role::MenuItem, "复制 URL").is_some()
            && h.find(Role::MenuItem, "复制为 cURL").is_some(),
        "Proxy intercepted Response canvas must expose the same Proxy actions as queue rows"
    );
    h.click(Role::MenuItem, "报文探测 · 报文插件处理");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .status_message
            .as_deref()
            .is_some_and(|s| s.contains("probe:proxy.response:proxy.example.test:200"))
    });

    let rep_count_before_proxy = h.app.repeaters.len();
    h.secondary_click(Role::MultilineTextInput, "拦截关联请求报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_some(),
        "Proxy associated Request canvas must offer '发送到 Repeater'"
    );
    h.click(Role::MenuItem, "保存为 Request");
    h.frame();
    assert_eq!(h.app.repeaters.len(), rep_count_before_proxy + 1);
    if let Some(TabKind::Repeater(rid)) = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        let rep = h.app.repeaters.get(&rid).expect("repeater state");
        assert_eq!(rep.host, "proxy.example.test");
        assert!(rep.head_text.contains("POST /v2/submit HTTP/1.1"));
    } else {
        panic!("expected Repeater tab after Proxy associated request '发送到 Repeater'");
    }

    // -------------------------------------------------------------------------
    // D) PluginPage `http_view` WITHOUT explicit `context`: auto-synthesizes
    //    request context -> right-click offers "发送到 Repeater" & plugin menu!
    // -------------------------------------------------------------------------
    h.app.open_path(page_dir.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("raw-http-view")
            .is_some_and(|st| st.error.is_none() && st.page.is_some())
    });
    h.frame();
    h.secondary_click(Role::Label, "无Context探测报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_some(),
        "PluginPage http_view without explicit context must still offer '发送到 Repeater'"
    );
    assert!(
        h.find(Role::MenuItem, "插件").is_some(),
        "PluginPage http_view without explicit context must still offer plugin submenu"
    );
    h.click(Role::MenuItem, "保存为 Request");
    h.frame();
    if let Some(TabKind::Repeater(rid)) = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        let rep = h.app.repeaters.get(&rid).expect("repeater state");
        assert_eq!(rep.host, "10.66.66.2");
        assert_eq!(rep.port, "32772");
        assert!(rep.head_text.contains("POST /shiro-check HTTP/1.1"));
    } else {
        panic!("expected Repeater tab after PluginPage http_view '发送到 Repeater'");
    }
}

#[test]
fn plugin_replace_selection_and_raw_replace_work_in_repeater_proxy_and_editor() {
    use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
    use floatsuite_proxy::{InterceptDirection, InterceptedRequest};

    let dir = tempfile::tempdir().expect("tempdir");
    let ws_root = dir.path().to_path_buf();
    let plugins_dir = ws_root.join(".floatsuite/plugins");
    std::fs::create_dir_all(&plugins_dir).expect("mkdir plugins");
    std::fs::write(ws_root.join("notes.txt"), "prefix=hello&dup=hello\n").expect("write notes");

    let codec_dir = plugins_dir.join("inline-codec.plugin");
    std::fs::create_dir_all(&codec_dir).expect("mkdir inline-codec");
    std::fs::write(
        codec_dir.join("index.js"),
        r#"
export const manifest = {
  id: "inline-codec",
  name: "选区编解码",
  version: "1.0.0",
  actions: [
    {
      id: "upper-sel",
      title: "选中转大写替换",
      targets: ["repeater", "proxy.request", "proxy.response", "editor"],
      requiresSelection: true,
    },
    {
      id: "ctx-sel",
      title: "ctx原地替换选区",
      targets: ["editor"],
      requiresSelection: true,
    },
    {
      id: "raw-resp",
      title: "整段替换响应",
      targets: ["proxy.response"],
    },
  ],
};
export function onAction(actionId, ctx) {
  if (actionId === "upper-sel") {
    return { replaceSelection: String(ctx.selection || "").toUpperCase(), notify: "已替换" };
  }
  if (actionId === "ctx-sel") {
    ctx.replaceSelection("[" + String(ctx.selection || "") + "]");
    return { notify: "ctx替换完成" };
  }
  if (actionId === "raw-resp") {
    return { replaceProxy: { raw: "HTTP/1.1 200 OK\nX-Patched: yes\n\npatched-body" } };
  }
}
"#,
    )
    .expect("write inline-codec plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(ws_root.clone())),
    );
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "inline-codec")
    });

    // 1) Repeater Request: select second "hello" and right-click -> "选区编解码 · 选中转大写替换"
    h.app.new_repeater_tab();
    let rep_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::Repeater(rid)) => rid,
        other => panic!("expected Repeater tab, got {other:?}"),
    };
    {
        let rep = h.app.repeaters.get_mut(&rep_id).expect("rep");
        rep.raw_editor = "POST /echo HTTP/1.1\nHost: a.test\n\na=hello&b=hello".to_owned();
        let second = rep.raw_editor.rfind("hello").expect("second hello");
        rep.req_canvas.anchor = second;
        rep.req_canvas.cursor = second + 5;
    }
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "Request 请求报文");
    h.frame();
    h.click(Role::MenuItem, "选区编解码 · 选中转大写替换");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.repeaters[&rep_id]
            .raw_editor
            .ends_with("a=hello&b=HELLO")
    });
    // Pressing Undo immediately (without re-clicking the editor) must revert the replacement,
    // and Redo must restore it!
    h.frame();
    h.key(cpui::Key::Undo);
    h.frame();
    assert!(
        h.app.repeaters[&rep_id]
            .raw_editor
            .ends_with("a=hello&b=hello"),
        "Undo shortcut immediately after replaceSelection must restore Repeater buffer"
    );
    h.key(cpui::Key::Redo);
    h.frame();
    assert!(
        h.app.repeaters[&rep_id]
            .raw_editor
            .ends_with("a=hello&b=HELLO"),
        "Redo shortcut must re-apply plugin replacement in Repeater"
    );

    // 2) Code Editor: test `ctx.replaceSelection(...)` imperative helper on exact selected range
    h.app.open_file_tab(ws_root.join("notes.txt"));
    let file_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected File tab, got {other:?}"),
    };
    {
        let file = h.app.files.get_mut(&file_id).expect("file");
        let second = file.content.rfind("hello").expect("second hello");
        file.anchor = second;
        file.cursor = second + 5;
    }
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "文件内容 notes.txt");
    h.frame();
    h.click(Role::MenuItem, "插件");
    h.frame();
    h.click(Role::MenuItem, "选区编解码");
    h.frame();
    h.click(Role::MenuItem, "ctx原地替换选区");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.files[&file_id].content == "prefix=hello&dup=[hello]\n"
    });
    assert!(h.app.files[&file_id].dirty);
    assert!(!h.app.files[&file_id].undo_stack.is_empty());
    h.frame();
    h.key(cpui::Key::Undo);
    h.frame();
    assert_eq!(
        h.app.files[&file_id].content,
        "prefix=hello&dup=hello\n",
        "Undo shortcut immediately after ctx.replaceSelection must restore editor file"
    );
    assert!(!h.app.files[&file_id].dirty);

    // 3) Proxy Intercepted Response: test BOTH `replaceSelection` AND `replaceProxy: { raw }`
    h.app.open_proxy_tab();
    h.app.proxy.queue.push(InterceptedRequest {
        id: 88,
        direction: InterceptDirection::Response,
        received_at_ms: 1_700_000_002_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "resp.example.test".to_owned(),
            port: 443,
        },
        head_text: "HTTP/1.1 200 OK\nContent-Type: text/plain".to_owned(),
        body: RequestBody::Utf8("token=abc".to_owned()),
        original_wire: b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\ntoken=abc".to_vec(),
        was_chunked: false,
        request_summary: Some("GET /tok".to_owned()),
        associated_request: Some("GET /tok HTTP/1.1\nHost: resp.example.test".to_owned()),
        status_code: Some(200),
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.select_intercept(88);
    {
        let pos = h.app.proxy.editor_unified.find("abc").expect("abc");
        h.app.proxy.editor_canvas.anchor = pos;
        h.app.proxy.editor_canvas.cursor = pos + 3;
    }
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "拦截响应报文");
    h.frame();
    h.click(Role::MenuItem, "选区编解码");
    h.frame();
    h.click(Role::MenuItem, "选中转大写替换");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.proxy.editor_unified.ends_with("token=ABC")
    });
    assert!(h.app.proxy.editor_dirty);

    h.secondary_click(Role::MultilineTextInput, "拦截响应报文");
    h.frame();
    h.click(Role::MenuItem, "选区编解码");
    h.frame();
    h.click(Role::MenuItem, "整段替换响应");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.proxy.editor_head.contains("X-Patched: yes")
            && h.app.proxy.editor_unified.ends_with("patched-body")
    });
    h.frame();
    h.key(cpui::Key::Undo);
    h.frame();
    assert!(
        h.app.proxy.editor_unified.ends_with("token=ABC"),
        "Undo shortcut immediately after replaceProxy.raw must restore previous Proxy buffer"
    );
}

#[test]
fn right_click_ask_ai_works_across_packets_and_code_editor() {
    use floatsuite_core::storage::{HistoryStore, NewHistoryEntry};

    let dir = tempfile::tempdir().expect("tempdir");
    let ws_root = dir.path().to_path_buf();
    std::fs::create_dir_all(ws_root.join("src")).expect("mkdir src");
    std::fs::write(
        ws_root.join("src/auth.rs"),
        "pub fn verify(tok: &str) -> bool {\n    tok == \"secret\" // 中文图\n}\n",
    )
    .expect("write auth.rs");

    let history_db = ws_root.join(".floatsuite/history.flow");
    std::fs::create_dir_all(history_db.parent().unwrap()).expect("mkdir .floatsuite");
    let store = HistoryStore::open(&history_db).expect("open history db");
    let req_raw = b"POST /api/transfer HTTP/1.1\r\nHost: bank.example.test\r\nAuthorization: Bearer eyJ0eXAiOiJKV1QifQ\r\n\r\n{\"to\":\"bob\",\"amount\":100}";
    let resp_raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"ok\"}";
    let flow_id = store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_000_000,
            scheme: "https".to_owned(),
            host: "bank.example.test".to_owned(),
            port: 443,
            method: "POST".to_owned(),
            path: "/api/transfer".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "application/json".to_owned(),
            duration_ms: 15,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: req_raw.to_vec(),
            response_raw: resp_raw.to_vec(),
            response_content_encoding: None,
        })
        .expect("insert history")
        .id;
    drop(store);

    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(ws_root.clone())),
    );
    h.frame();

    // 1) History Request selection -> right-click "咨询 AI（选中内容）" -> "附带选中内容到对话"
    h.app.open_history_tab();
    pump_until(&mut h, Duration::from_secs(3), |h| !h.app.history.rows.is_empty());
    h.app.select_history_row(flow_id);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .history
            .selected_detail
            .as_ref()
            .is_some_and(|d| d.summary.id == flow_id)
    });
    {
        let pos = h
            .app
            .history
            .req_inspector_text
            .find("eyJ0eXAiOiJKV1QifQ")
            .expect("jwt token");
        h.app.history.req_canvas.anchor = pos;
        h.app.history.req_canvas.cursor = pos + "eyJ0eXAiOiJKV1QifQ".len();
    }
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "Request 报文");
    h.frame();
    h.click(Role::MenuItem, "咨询 AI（选中内容）");
    h.frame();
    h.click(Role::MenuItem, "附带选中内容到对话");
    h.frame();
    assert!(h.app.ai_panel_visible, "AI panel must open after '咨询 AI'");
    let ctx = h
        .app
        .ai
        .attached_context
        .as_ref()
        .expect("selected snippet + HTTP packet must attach to AI context");
    assert!(ctx.label.contains("选区"));
    assert!(ctx.payload.contains("eyJ0eXAiOiJKV1QifQ"));
    assert!(ctx.payload.contains("POST /api/transfer"));
    assert!(ctx.payload.contains("\"status\": \"ok\""));

    // 2) History Response (no selection) -> right-click "AI 分析报文" -> "安全与漏洞分析" auto-sends!
    h.app.history.req_canvas.anchor = 0;
    h.app.history.req_canvas.cursor = 0;
    h.app.ai.messages.clear();
    h.app.ai.sending = false;
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "Response 报文");
    h.frame();
    h.click(Role::MenuItem, "AI 分析报文");
    h.frame();
    h.click(Role::MenuItem, "安全与漏洞分析");
    h.frame();
    let sent = h
        .app
        .ai
        .messages
        .iter()
        .find(|m| m.role == floatsuite_app::state::AiRole::User)
        .expect("one-click '安全与漏洞分析' must auto-send a user message");
    assert!(sent.content.contains("安全与漏洞分析"));
    assert!(sent.wire_content.contains("POST /api/transfer"));
    assert!(sent.wire_content.contains("\"status\": \"ok\""));

    // 3) Code Editor selection -> right-click "咨询 AI（选中内容）" -> attaches exact `auth.rs:L2`!
    h.app.ai_panel_visible = false;
    h.app.ai.attached_context = None;
    h.app.ai.attached_mentions.clear();
    h.app.open_file_tab(ws_root.join("src/auth.rs"));
    let file_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected File tab, got {other:?}"),
    };
    {
        let file = h.app.files.get_mut(&file_id).expect("file");
        let snippet = "tok == \"secret\" // 中文图";
        let pos = file.content.find(snippet).expect("tok line");
        file.anchor = pos;
        file.cursor = pos + snippet.len();
    }
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "文件内容 auth.rs");
    h.frame();
    h.click(Role::MenuItem, "咨询 AI（选中内容）");
    h.frame();
    h.click(Role::MenuItem, "附带选中内容到对话");
    h.frame();
    assert!(h.app.ai_panel_visible, "right-click '咨询 AI（选中内容）' must open AI panel");
    let code_ctx = h
        .app
        .ai
        .attached_context
        .as_ref()
        .expect("right-click must attach selected code snippet");
    assert_eq!(code_ctx.label, "auth.rs:L2");
    assert!(code_ctx.payload.contains("tok == \"secret\""));

    // 4) Code Editor without selection -> right-click "咨询 AI" -> "附带当前文件到对话" adds chip!
    {
        let file = h.app.files.get_mut(&file_id).expect("file");
        file.anchor = 0;
        file.cursor = 0;
    }
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "文件内容 auth.rs");
    h.frame();
    h.click(Role::MenuItem, "咨询 AI");
    h.frame();
    h.click(Role::MenuItem, "附带当前文件到对话");
    h.frame();
    assert!(
        h.app
            .ai
            .attached_mentions
            .iter()
            .any(|p| p == "src/auth.rs"),
        "attaching whole editor file to AI must add a top mention chip, got: {:?}",
        h.app.ai.attached_mentions
    );
}

#[test]
fn repeater_integrated_fuzzer_marks_payloads_runs_concurrently_filters_and_opens_result() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use floatsuite_app::state::{FuzzRunStatus, RepeaterMode};
    use floatsuite_core::http_file::HttpFileDoc;
    use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};

    // Start a real local HTTP server returning 200 for `/users/admin` and 404 otherwise.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local fuzz target");
    let port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        for _ in 0..3 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let (status, body) = if req.contains("GET /users/admin ") {
                ("200 OK", "FOUND_SECRET_USER role=admin")
            } else {
                ("404 Not Found", "not found")
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1440, 900),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    let doc = HttpFileDoc {
        target: TargetEndpoint {
            scheme: "http".to_owned(),
            host: "127.0.0.1".to_owned(),
            port,
        },
        auto_content_length: true,
        head_text: format!("GET /users/guest HTTP/1.1\nHost: 127.0.0.1:{port}\nConnection: close"),
        body: RequestBody::Utf8(String::new()),
    };
    h.app.create_and_open_repeater_doc(doc);
    let rep_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::Repeater(rid)) => rid,
        other => panic!("expected Repeater tab, got {other:?}"),
    };
    h.frame();

    // 1) Switch Repeater tab into integrated Fuzzer mode via segmented button.
    h.click(Role::RadioButton, "Fuzz");
    h.frame();
    assert_eq!(h.app.repeaters[&rep_id].mode, RepeaterMode::Fuzzer);
    assert!(
        h.find(Role::Label, "动态签名、加解密等复杂场景，可直接交给 AI 编写脚本")
            .is_some(),
        "Config pane should display the quiet AI-script hint at the bottom"
    );

    // 2) Select `guest` in template and click "添加 §" -> wraps as `§guest§`.
    {
        let rep = h.app.repeaters.get_mut(&rep_id).expect("rep");
        let pos = rep.raw_editor.find("guest").expect("guest");
        rep.req_canvas.anchor = pos;
        rep.req_canvas.cursor = pos + "guest".len();
    }
    h.frame();
    h.click(Role::Button, "添加 Fuzz 标记");
    h.frame();
    assert!(
        h.app.repeaters[&rep_id]
            .raw_editor
            .contains("GET /users/§guest§ HTTP/1.1"),
        "clicking '添加 §' must wrap selection with §...§"
    );

    // 3) Configure payload list + grep pattern and click "开始 Fuzz" -> auto-switches to Results stage!
    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.stage,
        floatsuite_app::state::FuzzViewStage::Config
    );
    {
        let rep = h.app.repeaters.get_mut(&rep_id).expect("rep");
        rep.fuzz.payload_sets[0].list_text = "guest\nadmin\ntest".to_owned();
        rep.fuzz.grep_pattern = "FOUND_SECRET_USER".to_owned();
    }
    h.frame();
    h.click(Role::Button, "开始 Fuzz");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.repeaters[&rep_id].fuzz.status == FuzzRunStatus::Completed
    });
    let _ = srv.join();
    h.frame();

    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.stage,
        floatsuite_app::state::FuzzViewStage::Results,
        "starting Fuzz must transition smoothly to the full-width Results stage"
    );

    let fuzz = &h.app.repeaters[&rep_id].fuzz;
    assert_eq!(fuzz.results.len(), 3, "all 3 payloads must complete");
    let admin_idx = fuzz
        .results
        .iter()
        .position(|r| r.payloads == vec!["admin".to_owned()])
        .expect("admin result row");
    assert_eq!(fuzz.results[admin_idx].status_code, 200);
    assert!(fuzz.results[admin_idx].grep_matched);

    // 4) Status distribution pills & anomaly detection work in 1 click!
    assert!(
        h.find(Role::Button, "200 ×1").is_some() && h.find(Role::Button, "404 ×2").is_some(),
        "Results bar must render clickable status distribution pills"
    );
    assert!(
        h.find(Role::Button, "★ Grep ×1").is_some(),
        "Results bar must render Grep match pill"
    );
    h.click(Role::Button, "200 ×1");
    h.frame();
    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.filtered_sorted_indices(),
        vec![admin_idx]
    );
    h.click(Role::Button, "全部 3");
    h.frame();

    // 4b) Clickable column-header sorting + resizable column splitters work natively.
    h.click(Role::ColumnHeader, "Status");
    h.frame();
    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.sort_col,
        floatsuite_app::state::FuzzSortColumn::Status
    );
    assert!(!h.app.repeaters[&rep_id].fuzz.sort_desc);
    let asc_first = h.app.repeaters[&rep_id].fuzz.filtered_sorted_indices()[0];
    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.results[asc_first].status_code,
        200,
        "clicking Status header once must sort ascending (200 before 404)"
    );
    h.click(Role::ColumnHeader, "Status");
    h.frame();
    assert!(h.app.repeaters[&rep_id].fuzz.sort_desc);
    let desc_first = h.app.repeaters[&rep_id].fuzz.filtered_sorted_indices()[0];
    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.results[desc_first].status_code,
        404,
        "clicking Status header twice must flip to descending (404 before 200)"
    );
    // Dragging the Status column resize handle widens the column and persists in table_column_widths.
    let status_splitter = h
        .find(Role::Splitter, "Status")
        .expect("Status column must expose a resize splitter");
    let sb = status_splitter.rect();
    let sx = sb.x + sb.w * 0.5;
    let sy = sb.y + sb.h * 0.5;
    h.drag_at((sx, sy), (sx + 48.0, sy));
    h.frame();
    let widened_status_col = h.app.repeaters[&rep_id]
        .fuzz
        .table_column_widths
        .get(2)
        .copied()
        .unwrap_or(-1.0);
    assert!(
        widened_status_col > 100.0,
        "dragging Status resize handle must widen column beyond default 74px, got {widened_status_col}"
    );

    // Toggle "仅看异常 (1)" -> baseline is the two 404 responses, so only the 200 admin anomaly stays!
    h.click(Role::CheckBox, "仅看异常 (1)");
    h.frame();
    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.filtered_sorted_indices(),
        vec![admin_idx]
    );

    // 5) Select the admin hit: side-by-side Request AND Response panes both render simultaneously,
    //    and editing its Note field persists cleanly through `.floatsuite/data/fuzz/` reload!
    h.app.repeaters.get_mut(&rep_id).unwrap().fuzz.selected_result_index = Some(admin_idx);
    h.app.repeaters.get_mut(&rep_id).unwrap().fuzz.sync_inspector();
    let tabs_before = h.app.tabs.len();
    h.frame();
    assert!(
        h.find(Role::MultilineTextInput, "Fuzzer 请求报文").is_some()
            && h.find(Role::MultilineTextInput, "Fuzzer 响应报文").is_some(),
        "Results stage must show Request and Response side-by-side simultaneously"
    );
    h.click(Role::TextInput, "Fuzzer 结果 Note 备注");
    h.type_text("越权疑似命中");
    h.frame();
    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.results[admin_idx].note,
        "越权疑似命中"
    );
    h.click(Role::Button, "保存为 Request");
    h.frame();
    assert_eq!(h.app.tabs.len(), tabs_before + 1);
    let new_rep_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::Repeater(rid)) => rid,
        other => panic!("expected new Repeater tab, got {other:?}"),
    };
    let new_rep = &h.app.repeaters[&new_rep_id];
    assert!(new_rep.raw_editor.contains("GET /users/admin HTTP/1.1"));
    assert_eq!(new_rep.history.len(), 1);
    assert_eq!(new_rep.history[0].status_code, 200);
    assert!(new_rep.resp_view_text.contains("FOUND_SECRET_USER"));

    // 6) Close the workspace and reopen it in a fresh FloatSuiteApp -> Fuzz stage & ALL 3 results
    //    must restore asynchronously from `.floatsuite/.fuzz-cache/` with zero data loss!
    let ws_root = dir.path().to_path_buf();
    let ws_root_check = ws_root.clone();
    h.app.save_workspace_session_sync();
    drop(h);

    let mut h2 = Harness::with(
        Setup::new().size(1440, 900),
        FloatSuiteApp::new_headless_for_test(Some(ws_root)),
    );
    pump_until(&mut h2, Duration::from_secs(5), |h| {
        h.app
            .repeaters
            .values()
            .any(|r| r.mode == RepeaterMode::Fuzzer && r.fuzz.results.len() == 3)
    });
    let restored_fuzzer = h2
        .app
        .repeaters
        .values()
        .find(|r| r.mode == RepeaterMode::Fuzzer)
        .expect("restored fuzzer tab");
    assert_eq!(
        restored_fuzzer.fuzz.stage,
        floatsuite_app::state::FuzzViewStage::Results
    );
    assert_eq!(restored_fuzzer.fuzz.results.len(), 3);
    let restored_admin = restored_fuzzer
        .fuzz
        .results
        .iter()
        .find(|r| r.payloads == vec!["admin".to_owned()])
        .expect("restored admin row");
    assert_eq!(restored_admin.status_code, 200);
    assert!(restored_admin.grep_matched);
    assert_eq!(restored_admin.note, "越权疑似命中");
    assert!(
        restored_fuzzer
            .fuzz
            .table_column_widths
            .get(2)
            .copied()
            .unwrap_or(-1.0)
            > 100.0,
        "custom resized Fuzz column widths must persist across workspace reopen"
    );
    // Fuzz results cache must live inside `.floatsuite/data/fuzz/` cleanly alongside plugin data.
    let fuzz_data_dir = ws_root_check.join(".floatsuite/data/fuzz");
    assert!(
        fuzz_data_dir.is_dir()
            && std::fs::read_dir(&fuzz_data_dir)
                .expect("read data/fuzz")
                .count()
                >= 1,
        "Fuzz results must persist under .floatsuite/data/fuzz/"
    );
}

#[test]
fn ai_external_read_approval_modal_isolates_session_scope_and_tool_row_expands_real_detail() {
    use floatsuite_app::ai_tools::{
        AiApprovalKind, AiWriteApprovalDecision, AiWriteApprovalRequest,
    };
    use floatsuite_app::state::{AiChatMessage, AiRole, AiToolCallStep, PendingAiWriteApproval};

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_ai_chat_tab(None);
    h.app.ai.messages = vec![
        AiChatMessage {
            id: 1,
            role: AiRole::User,
            content: "读取 package.json".to_owned(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: "读取 package.json".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_tokens_before: 0,
            compact_tokens_after: 0,
            compact_auto: false,
            compact_expanded: false,
            created_at: None,
        },
        AiChatMessage {
            id: 2,
            role: AiRole::Assistant,
            content: "已读取完成。".to_owned(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: "已读取完成。".to_owned(),
            images: Vec::new(),
            tool_calls: vec![AiToolCallStep {
                id: "tc-read-pkg".to_owned(),
                name: "read_file".to_owned(),
                summary: "读取 package.json".to_owned(),
                output_preview: "26 / 26 行".to_owned(),
                output_detail: "File: package.json (lines 1-26 of 26)\n1: {\"name\": \"demo-pkg\"}"
                    .to_owned(),
                ok: true,
                done: true,
            }],
            interrupted: false,
            compacted_count: 0,
            compact_tokens_before: 0,
            compact_tokens_after: 0,
            compact_auto: false,
            compact_expanded: false,
            created_at: None,
        },
    ];
    h.app.ai.sending = false;
    h.frame();

    // 1) Expand execution trace, click the read_file row, and confirm real `output_detail` renders!
    h.click(Role::Button, "切换执行过程");
    h.frame();
    h.click(Role::Label, "package.json");
    h.frame();
    assert!(
        h.find(Role::Label, "File: package.json (lines 1-26 of 26)\n1: {\"name\": \"demo-pkg\"}")
            .is_some(),
        "expanding a tool call row must display its real output_detail, not just '26 / 26 行'"
    );

    // 2) External-read approval modal shows tailored title/buttons and keeps global write approval isolated.
    let (tx, rx) = crossbeam_channel::bounded(1);
    h.app.ai.sending = true;
    h.app.ai.pending_write_approval = Some(PendingAiWriteApproval {
        request_id: h.app.ai.request_id,
        request: AiWriteApprovalRequest {
            kind: AiApprovalKind::ExternalRead,
            tool_name: "read_file".to_owned(),
            display_path: "/tmp/external-notes.txt".to_owned(),
            via_workspace_symlink: false,
            action_summary: "读取工作区外文件".to_owned(),
            preview: "/tmp/external-notes.txt".to_owned(),
        },
        reply_tx: tx,
    });
    h.app.ai.write_approval_dialog_open_pending = true;
    h.frame();

    assert!(h.find(Role::Button, "拒绝读取工作区外路径").is_some());
    assert!(h.find(Role::Button, "仅允许本次读取工作区外路径").is_some());
    h.click(Role::Button, "本会话允许读取工作区外路径");
    h.frame();

    assert_eq!(
        rx.try_recv().ok(),
        Some(AiWriteApprovalDecision::AllowSession)
    );
    assert!(
        h.app.ai.external_read_approved_for_session,
        "approving external read for session must set external_read_approved_for_session"
    );
    assert!(
        !h.app.ai.global_write_approved_for_session,
        "approving external read MUST NOT silently approve global plugin writes"
    );
}

#[test]
fn reopening_same_workspace_restores_tabs_layout_unsaved_files_scratch_buffers_and_fuzzer_state() {
    use floatsuite_app::state::RepeaterMode;
    use floatsuite_core::http_file::HttpFileDoc;
    use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};

    let tmp = tempfile::tempdir().expect("tempdir");
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(ws_a.join("src")).expect("mkdir ws-a/src");
    std::fs::create_dir_all(&ws_b).expect("mkdir ws-b");
    let demo_rs = ws_a.join("src/demo.rs");
    std::fs::write(&demo_rs, "fn main() {\n    println!(\"on disk\");\n}\n").expect("write demo.rs");

    // --- Session 1: open ws-a, open multiple tabs, dirty file buffer, scratch buffer, Fuzzer, AI draft ---
    {
        let mut h = Harness::with(
            Setup::new().size(1360, 860),
            FloatSuiteApp::new_headless_for_test(Some(ws_a.clone())),
        );
        h.frame();

        // 1) Open Proxy tab
        h.app.open_proxy_tab();

        // 2) Open `src/demo.rs` and leave unsaved edits + cursor + scroll
        h.app.open_file_tab(demo_rs.clone());
        let demo_fid = match h
            .app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind)
        {
            Some(TabKind::File(fid)) => fid,
            other => panic!("expected File tab, got {other:?}"),
        };
        {
            let f = h.app.files.get_mut(&demo_fid).expect("demo file");
            f.content = "fn main() {\n    println!(\"UNSAVED HOT-EXIT EDIT\");\n}\n".to_owned();
            f.dirty = true;
            f.bump_content_rev();
            f.cursor = 20;
            f.anchor = 12;
            f.scroll_y = 64.0;
        }
        h.app.set_tab_dirty(demo_fid, true);

        // 3) Open an untitled scratch text buffer, pin it, and custom-rename it
        h.app
            .open_scratch_editor_tab("草稿", "md", "# 临时笔记\n尚未保存到磁盘的内容".to_owned());
        let scratch_tid = h.app.active_tab_id.expect("scratch tab");
        if let Some(tab) = h.app.tabs.iter_mut().find(|t| t.id == scratch_tid) {
            tab.pinned = true;
            tab.title = "渗透思路草稿.md".to_owned();
            tab.custom_title = true;
        }

        // 4) Open a Repeater tab, switch to Fuzzer mode, set payloads + grep + unsaved edit
        h.app.create_and_open_repeater_doc(HttpFileDoc {
            target: TargetEndpoint {
                scheme: "https".to_owned(),
                host: "api.target.test".to_owned(),
                port: 443,
            },
            auto_content_length: true,
            head_text: "GET /v1/items/§1§ HTTP/1.1\nHost: api.target.test".to_owned(),
            body: RequestBody::Utf8(String::new()),
        });
        let rep_id = match h
            .app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind)
        {
            Some(TabKind::Repeater(rid)) => rid,
            other => panic!("expected Repeater tab, got {other:?}"),
        };
        {
            let rep = h.app.repeaters.get_mut(&rep_id).expect("rep");
            rep.mode = RepeaterMode::Fuzzer;
            rep.raw_editor.push_str("\nX-Hot-Exit: 1");
            rep.dirty = true;
            rep.fuzz.payload_sets[0].list_text = "alpha\nbeta\ngamma".to_owned();
            rep.fuzz.grep_pattern = "SECRET_FLAG".to_owned();
            rep.fuzz.hide_404 = true;
        }

        // 5) Activate the scratch tab, open AI panel with unsent draft, adjust sidebar width
        h.app.activate_tab(scratch_tid);
        h.app.ai_panel_visible = true;
        h.app.ai.input = "帮我继续分析这个未发送的草稿".to_owned();
        h.app.sidebar_width = 292.0;
        h.frame();

        // Switch to ws-b -> triggers synchronous session save for ws-a!
        h.app.open_workspace(ws_b.clone()).expect("switch to ws-b");
        h.frame();
    }

    assert!(
        ws_a.join(".floatsuite/conf/session.json").is_file(),
        "session.json must be persisted inside .floatsuite/conf/"
    );

    // --- Session 2: fresh FloatSuiteApp reopens ws-a -> EVERYTHING restores cleanly! ---
    let mut h2 = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(ws_a.clone())),
    );
    h2.frame();

    // `.floatsuite/conf/` and its `session.json` are intentionally visible in the sidebar tree.
    let conf_node = h2
        .app
        .floatsuite_tree
        .iter()
        .flat_map(|n| &n.children)
        .find(|c| c.name.eq_ignore_ascii_case("conf"))
        .expect(".floatsuite/conf directory must be visible in sidebar tree");
    assert!(
        conf_node
            .children
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case("session.json")),
        ".floatsuite/conf/session.json must be visible under conf/"
    );

    // Layout & AI draft restored
    assert!(h2.app.ai_panel_visible, "AI panel visibility must restore");
    assert_eq!(h2.app.ai.input, "帮我继续分析这个未发送的草稿");
    assert!((h2.app.sidebar_width - 292.0).abs() < 0.5);

    // Exact 5 tabs restored: History, Proxy, demo.rs, scratch, Repeater(Fuzzer)
    assert_eq!(h2.app.tabs.len(), 5, "all 5 tabs must restore in order");
    assert!(matches!(h2.app.tabs[0].kind, TabKind::History));
    assert!(matches!(h2.app.tabs[1].kind, TabKind::Proxy));
    assert!(matches!(h2.app.tabs[2].kind, TabKind::File(_)));
    assert!(matches!(h2.app.tabs[3].kind, TabKind::File(_)));
    assert!(matches!(h2.app.tabs[4].kind, TabKind::Repeater(_)));

    // Active tab is the pinned, custom-renamed scratch buffer with full text intact!
    let active_tab = h2
        .app
        .active_tab_id
        .and_then(|id| h2.app.tabs.iter().find(|t| t.id == id))
        .expect("active tab");
    assert_eq!(active_tab.title, "渗透思路草稿.md");
    assert!(active_tab.pinned);
    assert!(active_tab.custom_title);
    let TabKind::File(scratch_fid2) = active_tab.kind else {
        panic!("active tab must be restored scratch File tab");
    };
    let scratch_file = &h2.app.files[&scratch_fid2];
    assert!(scratch_file.is_scratch);
    assert_eq!(scratch_file.content, "# 临时笔记\n尚未保存到磁盘的内容");

    // Unsaved edits to disk-backed `src/demo.rs` restored as dirty + cursor/scroll preserved!
    let TabKind::File(demo_fid2) = h2.app.tabs[2].kind else {
        panic!("expected demo.rs File tab");
    };
    let restored_demo = &h2.app.files[&demo_fid2];
    assert!(restored_demo.dirty, "dirty flag must restore for Hot-Exit file");
    assert!(h2.app.tabs[2].dirty);
    assert!(restored_demo.content.contains("UNSAVED HOT-EXIT EDIT"));
    assert!(restored_demo.saved_content.contains("on disk"));
    assert_eq!(restored_demo.cursor, 20);
    assert_eq!(restored_demo.anchor, 12);
    assert!((restored_demo.scroll_y - 64.0).abs() < 0.5);

    // Repeater + Fuzzer mode, unsaved template edit, payloads, grep, and hide_404 restored!
    let TabKind::Repeater(rep_id2) = h2.app.tabs[4].kind else {
        panic!("expected Repeater tab");
    };
    let restored_rep = &h2.app.repeaters[&rep_id2];
    assert_eq!(restored_rep.mode, RepeaterMode::Fuzzer);
    assert!(restored_rep.raw_editor.contains("X-Hot-Exit: 1"));
    assert_eq!(restored_rep.fuzz.payload_sets[0].list_text, "alpha\nbeta\ngamma");
    assert_eq!(restored_rep.fuzz.grep_pattern, "SECRET_FLAG");
    assert!(restored_rep.fuzz.hide_404);
}

#[test]
fn history_note_ui_and_sdk_and_running_terminal_close_confirm_and_open_default_app() {
    use floatsuite_core::storage::NewHistoryEntry;
    use floatsuite_plugin::{ActionContext, ActionHistoryData, ActionTarget};

    let dir = tempfile::tempdir().expect("tempdir");
    let sample_html = dir.path().join("sample.html");
    fs::write(&sample_html, "<h1>hello</h1>").expect("write sample.html");

    // Install a workspace plugin that exercises `ctx.historyId`, `ctx.setNote`, and `fs.history.appendNote`.
    let plugin_dir = dir.path().join(".floatsuite/plugins/note-helper.plugin");
    fs::create_dir_all(&plugin_dir).expect("mkdir plugin");
    fs::write(
        plugin_dir.join("package.json"),
        r#"{
  "name": "note-helper",
  "version": "1.0.0",
  "type": "module",
  "main": "./index.js",
  "floatsuite": {
    "displayName": "备注助手",
    "actions": [{ "id": "mark", "title": "写入备注", "targets": ["history"] }]
  }
}"#,
    )
    .expect("write package.json");
    fs::write(
        plugin_dir.join("index.js"),
        r#"
export function onAction(actionId, ctx) {
  if (actionId === "mark" && ctx.historyId != null) {
    ctx.setNote("SDK初始备注");
    floatsuite.history.appendNote(ctx.historyId, "二次追加");
    return { notify: "note:" + ctx.note };
  }
}
"#,
    )
    .expect("write index.js");

    let mut h = Harness::with(
        Setup::new().size(1440, 900),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "note-helper")
    });

    // 1) Insert a History row, select it, verify Note input works & persists to SQLite.
    let store = h.app.backend.history_store().expect("history store");
    let row = store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_000_000,
            scheme: "https".to_owned(),
            host: "note.test".to_owned(),
            port: 443,
            method: "GET".to_owned(),
            path: "/secret".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "text/plain".to_owned(),
            duration_ms: 12,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: b"GET /secret HTTP/1.1\r\nHost: note.test\r\n\r\n".to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            response_content_encoding: None,
        })
        .expect("insert history row");
    h.app.refresh_history_query();
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.history.rows.iter().any(|r| r.id == row.id)
    });
    h.app.select_history_row(row.id);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .history
            .selected_detail
            .as_ref()
            .is_some_and(|d| d.summary.id == row.id)
    });
    h.frame();

    h.click(Role::TextInput, "History 报文 Note 备注");
    h.type_text("手动备注");
    h.frame();
    h.app.flush_pending_history_note(true);
    let saved_detail = store.get_detail(row.id).expect("get_detail").expect("row");
    assert_eq!(saved_detail.summary.note, "手动备注");

    // 2) Plugin onAction receives `ctx.historyId` + `ctx.note` and updates Note via SDK `setNote` + `appendNote`.
    let fx = h
        .app
        .backend
        .plugin_manager()
        .run_action(
            "note-helper",
            "mark",
            ActionContext {
                target: ActionTarget::History,
                history: Some(ActionHistoryData {
                    id: row.id,
                    note: "手动备注".to_owned(),
                    tags: Vec::new(),
                }),
                request: None,
                response: None,
                file: None,
                folder: None,
                selection: None,
            },
        )
        .expect("run note-helper action");
    assert_eq!(fx.notify.as_deref(), Some("note:SDK初始备注"));
    let updated = store.get_detail(row.id).expect("get_detail").expect("row");
    assert_eq!(updated.summary.note, "SDK初始备注; 二次追加");
    // Refresh History query and verify inspector live-syncs the SDK-updated Note.
    h.app.refresh_history_query();
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .history
            .selected_detail
            .as_ref()
            .is_some_and(|d| d.summary.note == "SDK初始备注; 二次追加")
    });

    // 3) Right-click `sample.html` in sidebar -> "使用默认程序打开" exists & executes cleanly.
    h.secondary_click(Role::TreeItem, "sample.html");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "使用默认程序打开").is_some(),
        "sidebar file context menu must include '使用默认程序打开'"
    );
    h.click(Role::MenuItem, "使用默认程序打开");
    h.frame();
    assert!(
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("已使用默认程序打开")),
        "clicking '使用默认程序打开' must dispatch open_with_default_app"
    );

    // 4) Closing a running Terminal tab opens a confirmation modal; Cancel keeps it, Confirm closes it.
    let tabs_before_term = h.app.tabs.len();
    h.app.open_terminal_tab();
    h.frame();
    assert_eq!(h.app.tabs.len(), tabs_before_term + 1);
    let term_tab_id = h.app.active_tab_id.expect("terminal tab id");
    h.app.request_close_tab(term_tab_id);
    h.frame();
    assert!(
        h.find(Role::Button, "强制关闭").is_some(),
        "closing a running terminal tab must open a confirmation dialog"
    );
    h.click(Role::Button, "取消");
    h.frame();
    assert!(
        h.app.tabs.iter().any(|t| t.id == term_tab_id),
        "cancelling the close dialog must preserve the running terminal tab"
    );
    h.app.request_close_tab(term_tab_id);
    h.frame();
    h.click(Role::Button, "强制关闭");
    h.frame();
    assert!(
        !h.app.tabs.iter().any(|t| t.id == term_tab_id),
        "confirming '强制关闭' must close the running terminal tab"
    );
}

#[test]
fn downstream_proxy_settings_ui_context_menu_and_live_forward() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    // Spin up a real local mock HTTP downstream proxy (simulating Xray/Burp passive listener).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock downstream");
    let ds_port = listener.local_addr().expect("addr").port();
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured_bg = std::sync::Arc::clone(&captured);
    let srv = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            captured_bg
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            );
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 1280),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // Seed one History flow with non-default port so we verify both `host:port` rendering/search
    // and downstream context-menu visibility + live forwarding.
    let store = h.app.backend.history_store().expect("history store");
    let row = store
        .insert(floatsuite_core::storage::NewHistoryEntry {
            timestamp_ms: 1_700_000_000_000,
            scheme: "http".to_owned(),
            host: "10.66.66.2".to_owned(),
            port: 32778,
            method: "GET".to_owned(),
            path: "/admin/check".to_owned(),
            query: "id=7".to_owned(),
            status_code: 200,
            mime_type: "text/plain".to_owned(),
            duration_ms: 12,
            tls: false,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: b"GET /admin/check?id=7 HTTP/1.1\r\nHost: 10.66.66.2:32778\r\nUser-Agent: FloatSuite-Test\r\n\r\n".to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            response_content_encoding: None,
        })
        .expect("insert history row");

    // 1) History table renders `host:port` ("10.66.66.2:32778"), search matches port, and with no
    //    downstream configured History right-click hides "发送到下游".
    h.app.open_history_tab();
    h.app.refresh_history_query();
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.history.rows.iter().any(|r| r.id == row.id)
    });
    h.frame();
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name() == Some("10.66.66.2:32778")),
        "History Host:Port column must display `10.66.66.2:32778`"
    );
    let port_hits = store
        .query_summaries(
            &floatsuite_core::storage::HistoryFilter {
                search: "32778".to_owned(),
                ..Default::default()
            },
            None,
        )
        .expect("query by port");
    assert_eq!(port_hits.len(), 1);
    assert_eq!(port_hits[0].id, row.id);
    h.app.select_history_row(row.id);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .history
            .selected_detail
            .as_ref()
            .is_some_and(|d| d.summary.id == row.id)
    });
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "Request 报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "保存为 Request").is_some(),
        "History Request pane context menu must show '保存为 Request'"
    );
    assert!(
        h.find(Role::MenuItem, "发送到下游").is_none(),
        "when no downstream is configured, '发送到下游' must not be shown"
    );
    h.key(Key::Escape);
    h.frame();

    // 2) Open `proxy.toml` via Settings -> add two named downstreams (`xray` HTTP + `burp` SOCKS5),
    //    verify default_downstream starts as None ("不默认流转"), toggle default on/off, persist.
    h.app.open_proxy_tab();
    h.frame();
    h.click(Role::Button, "打开代理设置 proxy.toml");
    h.frame();
    assert!(
        h.find(Role::Button, "添加下游代理").is_some(),
        "proxy.toml visual editor must render @slot:proxy.downstreams"
    );

    h.app.proxy.new_downstream_name = "xray".to_owned();
    h.app.proxy.new_downstream_host = "127.0.0.1".to_owned();
    h.app.proxy.new_downstream_port = ds_port.to_string();
    h.app.proxy.new_downstream_note = "passive scan".to_owned();
    h.click(Role::Button, "添加下游代理");
    h.frame();

    h.app.proxy.new_downstream_name = "burp".to_owned();
    h.click(Role::Button, "下游协议 SOCKS5");
    h.frame();
    h.click(Role::Button, "添加下游代理");
    h.frame();

    assert_eq!(h.app.proxy.rules.downstreams.len(), 2);
    assert_eq!(h.app.proxy.rules.downstreams[0].name, "xray");
    assert_eq!(h.app.proxy.rules.downstreams[1].name, "burp");
    assert_eq!(
        h.app.proxy.rules.downstreams[1].kind,
        floatsuite_core::proxy_rules::DownstreamProxyKind::Socks5
    );
    assert_eq!(
        h.app.proxy.rules.default_downstream, None,
        "default_downstream must stay None (no auto/default forwarding) unless user explicitly picks one"
    );

    // Pin `xray` as default, then clear back to None, then pin `xray` again.
    h.click(Role::Button, "设为默认下游 xray");
    h.frame();
    assert_eq!(
        h.app.proxy.rules.default_downstream.as_deref(),
        Some("xray")
    );
    h.click(Role::Button, "取消默认下游 xray");
    h.frame();
    assert_eq!(h.app.proxy.rules.default_downstream, None);
    h.click(Role::Button, "设为默认下游 xray");
    h.frame();
    assert_eq!(
        h.app.proxy.rules.default_downstream.as_deref(),
        Some("xray")
    );

    let saved_toml =
        fs::read_to_string(h.app.global_dir.proxy_config_path()).expect("read proxy.toml");
    assert!(saved_toml.contains("default_downstream = \"xray\""));
    assert!(saved_toml.contains("name = \"xray\""));
    assert!(saved_toml.contains("name = \"burp\""));

    // 3) Return to History -> right-click Request pane -> click "发送到下游 · xray" ->
    //    verifies live asynchronous forwarding through our mock downstream proxy!
    h.app.open_history_tab();
    h.frame();
    h.secondary_click(Role::MultilineTextInput, "Request 报文");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "发送到下游 · xray").is_some(),
        "History Request pane context menu must show '发送到下游 · xray'"
    );
    h.click(Role::MenuItem, "发送到下游 · xray");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("已发送到下游「xray」") && m.contains("HTTP 200"))
    });
    let _ = srv.join();
    let seen = captured.lock().unwrap();
    assert_eq!(seen.len(), 1, "mock downstream must receive the forwarded request");
    assert!(
        seen[0].starts_with("GET http://10.66.66.2:32778/admin/check?id=7 HTTP/1.1\r\n"),
        "unexpected forwarded request to downstream: {}",
        seen[0]
    );
}

#[test]
fn plugin_ui_sdk_v27_rich_cells_sortable_table_controls_and_dialog_work_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle_dir = dir.path().join(".floatsuite/plugins/ui-v27.plugin");
    fs::create_dir_all(&bundle_dir).expect("create plugin dir");
    fs::write(
        bundle_dir.join("index.js"),
        r#"
export const manifest = {
  id: "ui-v27",
  name: "UI SDK v2.7 演示",
  version: "0.1.0",
  scopes: [],
};
const ui = floatsuite.ui;

function loadState() {
  return floatsuite.data.readJson("ui.json", {
    onlyHigh: false,
    mode: "passive",
    dlgOpen: false,
    lastEvent: "none",
    selectedTree: "",
  });
}

export function render() {
  const st = loadState();
  return ui.page({
    title: "组件库实测",
    subtitle: `last=${st.lastEvent} mode=${st.mode} high=${st.onlyHigh} tree=${st.selectedTree}`,
    body: [
      ui.flow([
        ui.checkbox("chk_high", "仅看高危", { checked: st.onlyHigh, event: "toggle_high" }),
        ui.radioGroup("rg_mode", [
          { value: "passive", label: "被动识别" },
          { value: "active", label: "主动探测" },
        ], { value: st.mode, direction: "row", event: "set_mode" }),
        ui.button("open_dlg", "打开详情弹窗", { icon: "eye", variant: "outline" }),
      ]),
      ui.grid(2, [
        ui.stat("命中数", 2, { icon: "shield", tone: "success", event: "stat_click", payload: { tag: "hits" } }),
        ui.card("可点卡片", [ui.text("点击触发卡片事件", { muted: true })], { event: "card_click", payload: { from: "card" }, hoverable: true }),
      ]),
      ui.table(
        [
          { key: "app", title: "应用", sortable: true },
          { key: "verdict", title: "结论" },
          { key: "score", title: "分数", align: "end", sortable: true },
        ],
        [
          {
            id: "a1",
            cells: {
              app: "10.66.66.2:32774",
              verdict: [ui.badge("Shiro: 85", "success"), ui.badge("Apache: 72", "info")],
              score: 85,
            },
          },
          {
            id: "a2",
            cells: {
              app: "10.66.66.2:32778",
              verdict: [ui.badge("Struts2: 90", "danger")],
              score: 90,
            },
          },
        ],
        { id: "apps_tbl", compact: true, selectable: "multi", selectEvent: "row_sel" }
      ),
      ui.tree("asset_tree", [
        {
          id: "host1",
          label: "tree:10.66.66.2:32778",
          expanded: true,
          children: [{ id: "ep_login", label: "/login", badge: "200" }],
        },
      ], { selectEvent: "tree_pick", maxHeight: 160 }),
      ui.diff("X-Powered-By: Old\nstatus=200\n", "X-Powered-By: New\nstatus=200\n", {
        title: "响应 Diff",
        leftTitle: "旧",
        rightTitle: "新",
        maxHeight: 140,
      }),
      ui.barChart([
        { label: "Shiro", value: 85, tone: "success" },
        { label: "Struts2", value: 90, tone: "danger" },
      ], { title: "置信度分布" }),
      ui.dialog("info_dlg", {
        title: "插件详情弹窗",
        open: st.dlgOpen,
        closeEvent: "close_dlg",
        body: [ui.text("弹窗正文内容")],
        footer: [ui.button("close_dlg", "我知道了", { variant: "primary" })],
      }),
    ],
  });
}

export function onEvent(eventId, payload) {
  const st = loadState();
  st.lastEvent = eventId;
  if (eventId === "toggle_high") st.onlyHigh = Boolean(payload && payload.value);
  if (eventId === "set_mode") st.mode = String((payload && payload.value) || "passive");
  if (eventId === "open_dlg") st.dlgOpen = true;
  if (eventId === "close_dlg") st.dlgOpen = false;
  if (eventId === "tree_pick" && payload) st.selectedTree = String(payload.id || "");
  floatsuite.data.writeJson("ui.json", st);
}
"#,
    )
    .expect("write ui-v27 plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 1280),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app.plugins.list.iter().any(|p| p.manifest.id == "ui-v27")
    });
    h.app.open_plugin_bundle_tab(bundle_dir);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("ui-v27")
            .is_some_and(|st| st.page.is_some() && !st.loading)
    });
    h.frame();

    // 1) Rich badge nodes inside Table cells render as real native labels/badges!
    assert!(h.find(Role::Label, "Shiro: 85").is_some());
    assert!(h.find(Role::Label, "Apache: 72").is_some());
    assert!(h.find(Role::Label, "Struts2: 90").is_some());
    // Diff & BarChart & Tree nodes render cleanly
    assert!(h.find(Role::Label, "响应 Diff").is_some());
    assert!(h.find(Role::Label, "置信度分布").is_some());
    assert!(h.find(Role::Label, "/login").is_some());

    // 2) Sortable column header click toggles ascending/descending sort cleanly.
    let y_a1_before = h.get(Role::Label, "10.66.66.2:32774").center().1;
    let y_a2_before = h.get(Role::Label, "10.66.66.2:32778").center().1;
    assert!(y_a1_before < y_a2_before);
    h.click(Role::Button, "按 分数 排序");
    h.frame();
    h.click(Role::Button, "按 分数 排序"); // descending: 90 above 85
    h.frame();
    let y_a1_desc = h.get(Role::Label, "10.66.66.2:32774").center().1;
    let y_a2_desc = h.get(Role::Label, "10.66.66.2:32778").center().1;
    assert!(
        y_a2_desc < y_a1_desc,
        "descending sort by score must place 90 (32778) above 85 (32774)"
    );

    // 3) Checkbox & RadioGroup dispatch onEvent and persist state cleanly.
    h.click(Role::CheckBox, "仅看高危");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("ui-v27")
            .and_then(|st| st.page.as_ref())
            .and_then(|p| p.subtitle.as_deref())
            .is_some_and(|s| s.contains("high=true"))
    });

    h.click(Role::RadioButton, "主动探测");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("ui-v27")
            .and_then(|st| st.page.as_ref())
            .and_then(|p| p.subtitle.as_deref())
            .is_some_and(|s| s.contains("mode=active"))
    });

    // 4) Dialog opens via button event, displays body & footer, and closes via footer button!
    h.click(Role::Button, "打开详情弹窗");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "弹窗正文内容").is_some()
    });
    h.click(Role::Button, "我知道了");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "弹窗正文内容").is_none()
    });
}

#[test]
fn pi_aligned_agents_md_skills_mcp_and_ai_sidebar_config_popover() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws_root = dir.path().to_path_buf();

    // Seed project root `AGENTS.md` and project `.agents/skills/proj-audit/SKILL.md`.
    std::fs::write(ws_root.join("AGENTS.md"), "PROJECT_ROOT_GUIDELINE_PI_101")
        .expect("write root AGENTS.md");
    let proj_skill_dir = ws_root.join(".agents/skills/proj-audit");
    std::fs::create_dir_all(&proj_skill_dir).expect("mkdir proj skill");
    std::fs::write(
        proj_skill_dir.join("SKILL.md"),
        "---\nname: proj-audit\ndescription: Audit project endpoints\n---\nInspect all auth routes.\n",
    )
    .expect("write proj skill");

    // Start untrusted: project AGENTS.md & project skills must NOT leak; global skills still work.
    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_untrusted_for_test(ws_root.clone()),
    );
    let global_skill_dir = h.app.global_dir.agents_skills_dir().join("http-triage");
    std::fs::create_dir_all(&global_skill_dir).expect("mkdir global skill");
    std::fs::write(
        global_skill_dir.join("SKILL.md"),
        "---\nname: http-triage\ndescription: Triage HTTP packets\n---\nAlways check status & headers.\n",
    )
    .expect("write global skill");
    h.frame();

    let untrusted_prompt = h.app.active_ai_system_prompt();
    assert!(!untrusted_prompt.contains("PROJECT_ROOT_GUIDELINE_PI_101"));
    assert!(!untrusted_prompt.contains("proj-audit"));
    assert!(
        untrusted_prompt.contains("<available_skills>")
            && untrusted_prompt.contains("<name>http-triage</name>")
            && untrusted_prompt.contains("~/.floatsuite/agents/skills/http-triage/SKILL.md"),
        "global skills must be injected with ~/.floatsuite/agents/skills location: {untrusted_prompt}"
    );

    // Trust workspace via the real modal button: both project AGENTS.md and project skills load automatically!
    h.click(Role::Button, "信任此工作区并启用插件");
    h.frame();
    let trusted_prompt = h.app.active_ai_system_prompt();
    assert!(trusted_prompt.contains("<project_context>"));
    assert!(trusted_prompt.contains("PROJECT_ROOT_GUIDELINE_PI_101"));
    assert!(trusted_prompt.contains("<name>proj-audit</name>"));
    assert!(trusted_prompt.contains("<name>http-triage</name>"));

    // Explicit `/skill:http-triage` command expands skill body into wire_content while keeping UI bubble concise.
    h.app.send_ai_prompt("/skill:http-triage /api/login".to_owned(), None);
    let user_msg = h
        .app
        .ai
        .messages
        .iter()
        .find(|m| m.role == floatsuite_app::state::AiRole::User)
        .expect("user message");
    assert_eq!(user_msg.content, "/skill:http-triage /api/login");
    assert!(
        user_msg
            .wire_content
            .contains("<skill name=\"http-triage\"")
            && user_msg.wire_content.contains("Always check status & headers.")
            && user_msg.wire_content.contains("/api/login"),
        "expected expanded skill XML in wire_content, got: {}",
        user_msg.wire_content
    );
    h.app.stop_ai_chat();

    // Open AI sidebar and click the new "Agent 配置" popover to open AGENTS.md & mcp.json!
    h.app.ai_panel_visible = true;
    h.frame();
    h.click(Role::Button, "Agent 配置（AGENTS.md、Skills 与 MCP）");
    h.frame();
    assert!(
        h.find(Role::Label, "/skill:http-triage").is_some(),
        "Agent 配置 popover must list loaded skills"
    );
    h.click(Role::Button, "编辑全局 AGENTS.md");
    h.frame();
    let active_agents_path = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .and_then(|t| match t.kind {
            TabKind::File(fid) => h.app.files.get(&fid).map(|f| f.path.clone()),
            _ => None,
        })
        .expect("AGENTS.md file tab must open");
    assert_eq!(active_agents_path, h.app.global_dir.agents_md_path());

    h.click(Role::Button, "Agent 配置（AGENTS.md、Skills 与 MCP）");
    h.frame();
    h.click(Role::Button, "编辑全局 mcp.json");
    h.frame();
    let active_mcp_path = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .and_then(|t| match t.kind {
            TabKind::File(fid) => h.app.files.get(&fid).map(|f| f.path.clone()),
            _ => None,
        })
        .expect("mcp.json file tab must open");
    assert_eq!(active_mcp_path, h.app.global_dir.agents_mcp_path());
}

#[test]
fn release_notes_auto_opens_on_version_change_renders_readonly_markdown_and_reopens_from_welcome_and_settings() {
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(None),
    );
    h.frame();

    // 1) Welcome screen has a clickable "查看更新日志" button that opens TabKind::ReleaseNotes.
    assert!(h.app.tabs.is_empty());
    h.click(Role::Button, "查看更新日志");
    h.frame();
    assert_eq!(h.app.tabs.len(), 1);
    assert_eq!(h.app.tabs[0].kind, TabKind::ReleaseNotes);
    assert!(h.app.tabs[0].title.contains(env!("CARGO_PKG_VERSION")));
    // Read-only Markdown renders current version heading without internal Dependencies noise.
    assert!(
        h.app
            .release_notes_doc
            .content
            .contains(&format!("v{}", env!("CARGO_PKG_VERSION")))
    );
    assert!(!h.app.release_notes_doc.content.contains("Update floatsuite-core"));

    // 2) Since current version was marked seen, startup check does NOT reopen after closing.
    let rn_id = h.app.tabs[0].id;
    h.app.request_close_tab(rn_id);
    assert!(h.app.tabs.is_empty());
    assert!(
        !h.app.maybe_open_release_notes_on_startup(),
        "same version must not auto-open release notes twice"
    );
    assert!(h.app.tabs.is_empty());

    // 3) Simulate upgrading from an older version -> startup check auto-opens ReleaseNotes once!
    floatsuite_core::release_notes::ReleaseNotesState::mark_seen_and_save(
        h.app.backend.config_dir(),
        "0.0.9-old",
    )
    .expect("seed old version");
    assert!(
        h.app.maybe_open_release_notes_on_startup(),
        "upgrade from older version must auto-open release notes"
    );
    h.frame();
    assert_eq!(h.app.tabs.len(), 1);
    assert_eq!(h.app.tabs[0].kind, TabKind::ReleaseNotes);
    // Subsequent startup check on same version stays quiet.
    assert!(!h.app.maybe_open_release_notes_on_startup());

    // 4) Settings left rail also provides a manual "查看更新日志" entry point.
    h.app.open_settings_tab(floatsuite_app::state::SettingsSection::Workbench);
    h.frame();
    let active_kind = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind);
    assert_eq!(active_kind, Some(TabKind::Settings));
    h.click(Role::Button, "查看更新日志");
    h.frame();
    let active_after = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind);
    assert_eq!(active_after, Some(TabKind::ReleaseNotes));
}

#[test]
fn ai_chat_main_tab_new_session_button_opens_new_tab_instead_of_overwriting_current_tab() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // Open an AI Chat tab in the main area with a conversation title.
    h.app.new_chat_file_in_workspace();
    let first_tab_id = h.app.active_tab_id.expect("first ai chat tab");
    let first_path = h.app.ai_chat_tabs[&first_tab_id].clone();
    if let Some(tab) = h.app.tabs.iter_mut().find(|t| t.id == first_tab_id) {
        tab.title = "框架识别 UI 讨论".to_owned();
    }
    h.frame();

    // Click the `+` ("新建 AI 会话") button inside the main AI Chat tab.
    h.click(Role::Button, "新建 AI 会话");
    h.frame();

    // Must open a SECOND AiChat tab and preserve the original tab untouched!
    let ai_tabs: Vec<_> = h
        .app
        .tabs
        .iter()
        .filter(|t| matches!(t.kind, TabKind::AiChat(_)))
        .collect();
    assert_eq!(
        ai_tabs.len(),
        2,
        "clicking '+' in a main AI Chat tab must open a new tab instead of overwriting"
    );
    let orig = ai_tabs
        .iter()
        .find(|t| t.id == first_tab_id)
        .expect("original AI chat tab must remain open");
    assert_eq!(orig.title, "框架识别 UI 讨论");
    assert_eq!(h.app.ai_chat_tabs[&first_tab_id], first_path);

    let second_tab_id = h.app.active_tab_id.expect("new active tab");
    assert_ne!(second_tab_id, first_tab_id);
    assert!(matches!(
        h.app.tabs.iter().find(|t| t.id == second_tab_id).map(|t| t.kind),
        Some(TabKind::AiChat(_))
    ));
}

#[test]
fn ai_permission_mode_picker_switches_readonly_workspace_and_full_access_modes() {
    use floatsuite_app::ai_tools::AiPermissionMode;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.ai_panel_visible = true;
    h.frame();

    // Default mode is WorkspaceWrite ("工作区内修改")
    assert_eq!(h.app.ai.permission_mode, AiPermissionMode::WorkspaceWrite);
    assert!(h.find(Role::Button, "AI 权限模式").is_some());

    // Open popover and switch to FullAccess ("完全权限")
    h.click(Role::Button, "AI 权限模式");
    h.frame();
    h.click(Role::Label, "完全权限");
    h.frame();
    assert_eq!(h.app.ai.permission_mode, AiPermissionMode::FullAccess);
    assert_eq!(
        h.app
            .build_ai_workspace_context()
            .expect("ctx")
            .permission_mode,
        AiPermissionMode::FullAccess
    );
    assert!(
        h.app
            .active_ai_system_prompt()
            .contains("full_access")
    );

    // Open popover and switch to ReadOnly ("仅可查看")
    h.click(Role::Button, "AI 权限模式");
    h.frame();
    h.click(Role::Label, "仅可查看");
    h.frame();
    assert_eq!(h.app.ai.permission_mode, AiPermissionMode::ReadOnly);
    assert!(
        h.app
            .active_ai_system_prompt()
            .contains("read_only")
    );
}

#[test]
fn rich_file_previewer_renders_png_zip_csv_table_and_binary_hex_without_utf8_error() {
    use floatsuite_app::state::CsvViewMode;
    use floatsuite_app::views::rich_preview::RichPreviewPayload;

    let dir = tempfile::tempdir().expect("tempdir");

    // 1) Valid 1x1 PNG image (minimal red pixel PNG)
    let png_path = dir.path().join("float.png");
    let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([60, 120, 240, 255]));
    img.save(&png_path).expect("save test png");

    // 2) Valid minimal ZIP archive containing `plugin/index.js`
    let zip_path = dir.path().join("plugins.zip");
    {
        let name = b"plugin/index.js";
        let data = b"export default {};";
        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name);
        zip.extend_from_slice(data);
        let cd_offset = zip.len() as u32;
        zip.extend_from_slice(b"PK\x01\x02");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(name);
        let cd_size = (zip.len() as u32) - cd_offset;
        zip.extend_from_slice(b"PK\x05\x06");
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        fs::write(&zip_path, zip).expect("write plugins.zip");
    }

    // 3) CSV export file
    let csv_path = dir.path().join("fofa_export.csv");
    fs::write(&csv_path, "Host,Port,Title\n10.66.66.2,32774,Shiro Login\n").expect("write csv");

    let mut h = Harness::with(
        Setup::new().size(1360, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // Open PNG -> renders decoded Image preview with zero error banner & zoom/Hex toggle!
    h.click(Role::TreeItem, "float.png");
    h.frame();
    assert!(h.all(Role::Alert).is_empty(), "PNG must not show error alert");
    let png_tab = h.app.files.values().find(|f| f.path == png_path).expect("png tab");
    assert!(matches!(
        png_tab.rich_preview.as_ref().map(|p| &p.payload),
        Some(RichPreviewPayload::Image { width: 4, height: 4, .. })
    ));
    assert!(h.find(Role::Button, "图片缩放 100%").is_some());
    assert!(h.find(Role::Button, "Hex").is_some());
    h.click(Role::Button, "Hex");
    h.frame();
    assert!(h.find(Role::Label, "00000000").is_some());

    // Open ZIP -> renders hierarchical archive tree (auto-expanding single root folder `plugin/` -> `index.js`)!
    h.click(Role::TreeItem, "plugins.zip");
    h.frame();
    assert!(h.all(Role::Alert).is_empty(), "ZIP must not show error alert");
    assert!(h.find(Role::Button, "归档目录 plugin/").is_some());
    assert!(h.find(Role::Button, "归档文件 plugin/index.js").is_some());
    assert!(h.find(Role::Label, "index.js").is_some());

    // Open CSV -> defaults to Winc Table view and toggles cleanly to Source editor!
    h.click(Role::TreeItem, "fofa_export.csv");
    h.frame();
    let csv_fid = h
        .app
        .files
        .iter()
        .find(|(_, f)| f.path == csv_path)
        .map(|(&id, _)| id)
        .expect("csv tab");
    assert_eq!(h.app.files[&csv_fid].csv_mode, CsvViewMode::Table);
    assert!(h.find(Role::Label, "Shiro Login").is_some());
    h.click(Role::Button, "CSV 源码视图");
    h.frame();
    assert_eq!(h.app.files[&csv_fid].csv_mode, CsvViewMode::Source);
    assert!(h.find(Role::MultilineTextInput, "文件内容 fofa_export.csv").is_some());
}

#[test]
fn archive_previewer_renders_collapsible_compacted_tree_and_search_mode() {
    fn build_stored_zip(items: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = Vec::new();
        let mut offsets = Vec::with_capacity(items.len());
        for (name, data) in items {
            let nb = name.as_bytes();
            offsets.push(zip.len() as u32);
            zip.extend_from_slice(b"PK\x03\x04");
            zip.extend_from_slice(&20u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
            zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
            zip.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(nb);
            zip.extend_from_slice(data);
        }
        let cd_offset = zip.len() as u32;
        for ((name, data), local_off) in items.iter().zip(offsets) {
            let nb = name.as_bytes();
            zip.extend_from_slice(b"PK\x01\x02");
            zip.extend_from_slice(&20u16.to_le_bytes());
            zip.extend_from_slice(&20u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
            zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
            zip.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes());
            zip.extend_from_slice(&0u32.to_le_bytes());
            zip.extend_from_slice(&local_off.to_le_bytes());
            zip.extend_from_slice(nb);
        }
        let cd_size = (zip.len() as u32) - cd_offset;
        zip.extend_from_slice(b"PK\x05\x06");
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&(items.len() as u16).to_le_bytes());
        zip.extend_from_slice(&(items.len() as u16).to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let jar_path = dir.path().join("demo.jar");
    let jar_bytes = build_stored_zip(&[
        ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n"),
        ("META-INF/", b""),
        ("org/", b""),
        ("org/yaml/", b""),
        ("org/yaml/snakeyaml/", b""),
        ("org/yaml/snakeyaml/Yaml.class", b"CAFEBABE1234"),
        ("org/yaml/snakeyaml/Dumper.class", b"CAFEBABE5678"),
    ]);
    fs::write(&jar_path, jar_bytes).expect("write demo.jar");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    h.click(Role::TreeItem, "demo.jar");
    h.frame();

    // Multi-root archive starts collapsed with compacted `org/yaml/snakeyaml` (no flat `org/` ladder!).
    assert!(h.find(Role::Button, "归档目录 META-INF/").is_some());
    assert!(
        h.find(Role::Button, "归档目录 org/yaml/snakeyaml/")
            .is_some(),
        "single-child directory chain should be compacted into org/yaml/snakeyaml/"
    );
    assert!(h.find(Role::Button, "归档目录 org/").is_none());
    assert!(
        h.find(Role::Button, "归档文件 org/yaml/snakeyaml/Yaml.class")
            .is_none(),
        "nested files should stay collapsed initially"
    );

    // Click compacted folder -> expands and reveals Yaml.class & Dumper.class
    h.click(Role::Button, "归档目录 org/yaml/snakeyaml/");
    h.frame();
    assert!(
        h.find(Role::Button, "归档文件 org/yaml/snakeyaml/Yaml.class")
            .is_some()
    );
    assert!(
        h.find(Role::Button, "归档文件 org/yaml/snakeyaml/Dumper.class")
            .is_some()
    );

    // Collapse all -> hides nested files again
    h.click(Role::Button, "全部折叠归档目录");
    h.frame();
    assert!(
        h.find(Role::Button, "归档文件 org/yaml/snakeyaml/Yaml.class")
            .is_none()
    );

    // Expand all -> reveals both META-INF/MANIFEST.MF and org/yaml/snakeyaml/Yaml.class
    h.click(Role::Button, "全部展开归档目录");
    h.frame();
    assert!(
        h.find(Role::Button, "归档文件 META-INF/MANIFEST.MF")
            .is_some()
    );
    assert!(
        h.find(Role::Button, "归档文件 org/yaml/snakeyaml/Yaml.class")
            .is_some()
    );

    // Filter search switches cleanly to matched file list
    h.click(Role::TextInput, "过滤归档内文件路径");
    h.type_text("MANIFEST");
    h.frame();
    assert!(h.find(Role::Button, "归档条目 META-INF/MANIFEST.MF").is_some());
    assert!(h.find(Role::Button, "归档条目 org/yaml/snakeyaml/Yaml.class").is_none());
}

#[test]
fn request_and_fuzz_top_bars_place_primary_action_on_left_and_mode_switch_on_right() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.new_repeater_tab();
    h.frame();

    // Repeater mode: `[发送]` < `[目标 Host]` < `[Fuzz]`
    let send_x = h.get(Role::Button, "发送").center().0;
    let host_x = h.get(Role::TextInput, "目标 Host").center().0;
    let fuzz_mode_x = h.get(Role::RadioButton, "Fuzz").center().0;
    assert!(
        send_x < host_x && host_x < fuzz_mode_x,
        "Scheme A order must be Send ({send_x}) < Host ({host_x}) < Mode ({fuzz_mode_x})"
    );

    // Switch to Fuzzer mode: `[开始 Fuzz]` < `[目标 Host]` < `[重放]`
    h.click(Role::RadioButton, "Fuzz");
    h.frame();
    let start_x = h.get(Role::Button, "开始 Fuzz").center().0;
    let fuzz_host_x = h.get(Role::TextInput, "目标 Host").center().0;
    let rep_mode_x = h.get(Role::RadioButton, "重放").center().0;
    assert!(
        start_x < fuzz_host_x && fuzz_host_x < rep_mode_x,
        "Fuzzer bar must mirror Scheme A: Start ({start_x}) < Host ({fuzz_host_x}) < Mode ({rep_mode_x})"
    );
}

#[test]
fn plugins_detail_pane_wraps_many_action_badges_without_pushing_header_buttons_offscreen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle = dir.path().join(".floatsuite/plugins/many-actions.plugin");
    fs::create_dir_all(&bundle).expect("mkdir plugin");
    let actions_json: Vec<String> = (1..=20)
        .map(|i| format!(r#"{{"id":"act-{i}","title":"编码动作-{i:02}","targets":["editor"]}}"#))
        .collect();
    fs::write(
        bundle.join("package.json"),
        format!(
            r#"{{"name":"many-actions","version":"1.0.0","main":"index.js","floatsuite":{{"id":"many-actions","name":"多动作插件","description":"这是一段很长的插件描述文本，验证不会把打开页面按钮挤出窗口右边界","actions":[{}]}}}}"#,
            actions_json.join(",")
        ),
    )
    .expect("write package.json");
    fs::write(
        bundle.join("index.js"),
        "export function render() { return { title: 'ok', body: [] }; }\n",
    )
    .expect("write index.js");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "many-actions")
    });
    h.app.open_plugins_tab();
    h.app.plugins.selected_id = Some("many-actions".to_owned());
    h.frame();

    // Header action buttons MUST stay cleanly inside the 1280px viewport (never pushed off-screen)!
    let open_btn = h.get(Role::Button, "打开页面").rect();
    let edit_btn = h.get(Role::Button, "编辑源码").rect();
    assert!(
        open_btn.x + open_btn.w <= 1280.0 && edit_btn.x + edit_btn.w <= 1280.0,
        "Plugins detail header buttons must remain inside viewport: open={open_btn:?}, edit={edit_btn:?}"
    );
    // Badges must wrap across multiple lines inside `ui.flow` rather than extending past 1280px!
    let first_badge = h.get(Role::Label, "编码动作-01").rect();
    let last_badge = h.get(Role::Label, "编码动作-20").rect();
    assert!(
        last_badge.y > first_badge.y,
        "20 action badges must wrap onto multiple rows: first={first_badge:?}, last={last_badge:?}"
    );
    assert!(
        last_badge.x + last_badge.w <= 1280.0,
        "wrapped action badges must stay inside viewport: last={last_badge:?}"
    );
}

#[test]
fn notice_click_navigates_to_plugin_page_event_history_file_and_blocks_traversal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle_dir = dir.path().join(".floatsuite/plugins/vuln-nav.plugin");
    fs::create_dir_all(&bundle_dir).expect("create bundle dir");
    fs::write(dir.path().join("notes.md"), "# target notes\n").expect("write notes");
    fs::write(
        bundle_dir.join("index.js"),
        r#"
export const manifest = {
  id: "vuln-nav",
  name: "漏洞导航测试",
  version: "1.0.0",
  scopes: ["*"],
  actions: []
};

let focused = "none";

export function render() {
  return {
    title: "漏洞导航测试",
    body: [
      { type: "text", text: "Focused: " + focused },
      { type: "button", id: "push-default", label: "默认通知", variant: "outline" },
      { type: "button", id: "push-event", label: "定位事件通知", variant: "primary" },
      { type: "button", id: "push-history", label: "历史通知", variant: "outline" },
      { type: "button", id: "push-file", label: "文件通知", variant: "outline" },
      { type: "button", id: "push-escape", label: "越权文件通知", variant: "outline" },
      { type: "button", id: "push-none", label: "禁跳通知", variant: "outline" }
    ]
  };
}

export function onEvent(eventId, payload) {
  if (eventId === "focus-finding") {
    focused = (payload && payload.id) || "missing";
    return {};
  }
  if (eventId === "push-default") {
    fs.notify("普通插件通知", "info");
    return {};
  }
  if (eventId === "push-event") {
    fs.notice.push({
      key: "finding-1",
      title: "Shiro 反序列化",
      message: "点击跳转到对应条目",
      tone: "warning",
      sticky: true,
      onClick: { type: "plugin", event: "focus-finding", payload: { id: "shiro-42" } },
      actions: [
        { label: "切到代理", target: "proxy" }
      ]
    });
    return {};
  }
  if (eventId === "push-history") {
    fs.notice.push({
      key: "hist-1",
      title: "查看登录流量",
      message: "命中 /login",
      sticky: true,
      onClick: { type: "history", search: "/login" }
    });
    return {};
  }
  if (eventId === "push-file") {
    fs.notice.push({
      key: "file-1",
      title: "查看笔记",
      message: "打开 notes.md",
      sticky: true,
      onClick: { type: "file", path: "notes.md" }
    });
    return {};
  }
  if (eventId === "push-escape") {
    fs.notice.push({
      key: "esc-1",
      title: "越权测试",
      message: "尝试逃逸",
      sticky: true,
      onClick: { type: "file", path: "../etc/passwd" }
    });
    return {};
  }
  if (eventId === "push-none") {
    fs.notice.push({
      key: "none-1",
      title: "纯提示",
      message: "点击不跳转",
      sticky: true,
      onClick: false
    });
    return {};
  }
}
"#,
    )
    .expect("write vuln-nav plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "vuln-nav")
    });

    let active_kind = |app: &FloatSuiteApp| {
        app.active_tab_id
            .and_then(|id| app.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind)
    };

    // 1) Plain `fs.notify(...)` without explicit `onClick` defaults to opening the owning plugin's page.
    h.app.open_proxy_tab();
    h.frame();
    h.app.dispatch_plugin_page_event("vuln-nav", "push-default", serde_json::Value::Null);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name() == Some("普通插件通知") && el.rect().y < 780.0)
    });
    let popup_label = h
        .all(Role::Label)
        .into_iter()
        .find(|el| el.name() == Some("普通插件通知") && el.rect().y < 780.0)
        .expect("popup notice label above status bar");
    h.click_at(popup_label.center());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        matches!(active_kind(&h.app), Some(TabKind::Plugin(_)))
            && h.find(Role::Label, "Focused: none").is_some()
    });

    // 2) `onClick: { type: "plugin", event: "focus-finding", payload: { id: "shiro-42" } }`
    //    clicked from the Notice Center panel opens the plugin page AND triggers `onEvent`!
    h.app.open_proxy_tab();
    h.frame();
    h.app.dispatch_plugin_page_event("vuln-nav", "push-event", serde_json::Value::Null);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .notices
            .items
            .iter()
            .any(|n| n.title == "Shiro 反序列化")
    });
    // First click the direct-target action button "切到代理" on the popup -> switches to Proxy.
    h.app.open_history_tab();
    h.frame();
    h.click(Role::Button, "切到代理");
    h.frame();
    assert_eq!(active_kind(&h.app), Some(TabKind::Proxy));

    // Now open Notice Center panel and click the notice card row itself -> navigates to plugin & focuses shiro-42!
    h.app.toggle_notice_panel();
    h.frame();
    h.click(Role::Label, "Shiro 反序列化");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        !h.app.notices.panel_open
            && matches!(active_kind(&h.app), Some(TabKind::Plugin(_)))
            && h.find(Role::Label, "Focused: shiro-42").is_some()
    });

    // 3) `onClick: { type: "history", search: "/login" }` navigates to History with search filter.
    h.app.dispatch_plugin_page_event("vuln-nav", "push-history", serde_json::Value::Null);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "查看登录流量").is_some()
    });
    h.click(Role::Label, "查看登录流量");
    h.frame();
    assert_eq!(active_kind(&h.app), Some(TabKind::History));
    assert_eq!(h.app.history.filter.search, "/login");

    // 4) `onClick: { type: "file", path: "notes.md" }` opens the workspace file tab.
    h.app.dispatch_plugin_page_event("vuln-nav", "push-file", serde_json::Value::Null);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "查看笔记").is_some()
    });
    h.click(Role::Label, "查看笔记");
    h.frame();
    assert!(
        matches!(active_kind(&h.app), Some(TabKind::File(_))),
        "clicking file notice must open File tab"
    );

    // 5) Path traversal `../etc/passwd` is safely rejected and does not switch tabs.
    let active_before_escape = active_kind(&h.app);
    h.app.dispatch_plugin_page_event("vuln-nav", "push-escape", serde_json::Value::Null);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "越权测试").is_some()
    });
    h.click(Role::Label, "越权测试");
    h.frame();
    assert_eq!(active_kind(&h.app), active_before_escape);
    assert!(
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("被拒绝")),
        "path traversal notice must report rejection"
    );

    // 6) `onClick: false` disables click navigation (does not switch tabs).
    h.app.open_proxy_tab();
    h.frame();
    h.app.dispatch_plugin_page_event("vuln-nav", "push-none", serde_json::Value::Null);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "纯提示").is_some()
    });
    h.app.toggle_notice_panel();
    h.frame();
    h.click(Role::Label, "纯提示");
    h.frame();
    assert_eq!(active_kind(&h.app), Some(TabKind::Proxy));
    assert!(h.app.notices.panel_open, "non-navigable notice keeps panel open");
}

#[test]
fn sidebar_places_dot_floatsuite_first_in_unified_tree_and_ai_welcome_has_skill_mcp_starters() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Create entries that sort alphabetically BEFORE `.floatsuite` (`!` and `$`).
    fs::create_dir_all(dir.path().join("$RECYCLE.BIN")).expect("mkdir $RECYCLE.BIN");
    fs::create_dir_all(dir.path().join("!aaa")).expect("mkdir !aaa");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // `.floatsuite` is NOT pulled into default `置顶` — it lives at absolute position #1 inside
    // the unified workspace file tree, directly above `!aaa` and `$RECYCLE.BIN`!
    assert!(
        !h.app
            .tree_pinned
            .iter()
            .any(|p| p.path == dir.path().join(".floatsuite")),
        ".floatsuite must not be separated into default pins"
    );
    let fs_y = h.get(Role::TreeItem, ".floatsuite").rect().y;
    let bang_y = h.get(Role::TreeItem, "!aaa").rect().y;
    let dollar_y = h.get(Role::TreeItem, "$RECYCLE.BIN").rect().y;
    assert!(
        fs_y < bang_y && fs_y < dollar_y,
        ".floatsuite (y={fs_y}) must sit at absolute #1 above !aaa (y={bang_y}) and $RECYCLE.BIN (y={dollar_y})"
    );

    // AI empty-state welcome view displays both "添加一个 Skill" and "添加一个 MCP" starters.
    h.app.open_ai_chat_tab(None);
    h.frame();
    assert!(
        h.find(Role::Label, "添加一个 Skill").is_some(),
        "AI welcome view must display '添加一个 Skill' starter"
    );
    assert!(
        h.find(Role::Label, "添加一个 MCP").is_some(),
        "AI welcome view must display '添加一个 MCP' starter"
    );
}

#[test]
fn ai_notice_popup_click_in_ui_jumps_back_to_origin_ai_chat_tab() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ai server");
    let addr = listener.local_addr().expect("addr");
    let srv = std::thread::spawn(move || {
        // Round 1: model invokes `notify_user` tool; Round 2: model returns final reply.
        let mut post_round = 0usize;
        for _ in 0..8 {
            if post_round >= 2 {
                break;
            }
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            let cl = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if raw.len() >= pos + 4 + cl {
                                break;
                            }
                        }
                    }
                }
            }
            let head_str = String::from_utf8_lossy(&raw);
            if !head_str.starts_with("POST ") {
                let body = r#"{"data":[{"id":"mock-model"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                continue;
            }
            post_round += 1;
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
            );
            if post_round == 1 {
                let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_n1\",\"type\":\"function\",\"function\":{\"name\":\"notify_user\",\"arguments\":\"{\\\"title\\\":\\\"AI 发现异常\\\",\\\"message\\\":\\\"检测到疑似越权接口\\\",\\\"tone\\\":\\\"warning\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
                let _ = stream.write_all(sse.as_bytes());
            } else {
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"分析完成：已整理 2 个可疑接口。\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let _ = stream.write_all(sse.as_bytes());
            }
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.global_dir.config.ai_base_url = format!("http://{addr}/v1");
    app.global_dir.config.ai_api_key = "test-key".to_owned();
    app.global_dir.config.ai_model = "mock-model".to_owned();
    app.global_dir.config.ai_max_tokens = 2048;
    app.global_dir.save_ai_config().expect("save ai.toml");
    app.reload_global_config().expect("reload global");
    let mut h = Harness::with(Setup::new().size(1280, 820), app);

    // Open Chat A, send prompt, and immediately switch away to Proxy tab!
    h.app.open_ai_chat_tab(None);
    let chat_a_tid = h.app.active_tab_id.expect("chat A tab");
    h.app.send_ai_prompt("帮我分析接口".to_owned(), None);
    h.app.open_proxy_tab();
    assert_ne!(h.app.active_tab_id, Some(chat_a_tid));
    h.frame();

    // Wait for both the `notify_user` notice and the completion notice to appear while on Proxy.
    pump_until(&mut h, Duration::from_secs(5), |h| {
        !h.app.ai.sending
            && h.app
                .notices
                .items
                .iter()
                .any(|n| n.title == "AI 发现异常")
            && h.app
                .notices
                .items
                .iter()
                .any(|n| n.title.starts_with("AI 任务完成"))
    });
    let _ = srv.join();

    // Click the floating bottom-right notice popup directly in the UI -> jumps straight to Chat A!
    let popup = h
        .all(Role::Label)
        .into_iter()
        .find(|el| el.name() == Some("AI 发现异常") && el.rect().y < 780.0)
        .expect("floating AI notice popup");
    h.click_at(popup.center());
    h.frame();
    assert_eq!(
        h.app.active_tab_id,
        Some(chat_a_tid),
        "clicking AI notification popup must jump directly back to Chat A tab"
    );
}

#[test]
fn plugin_page_row_align_start_tabs_split_scroll_and_dedup_header_work_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle = dir.path().join(".floatsuite/plugins/layout-audit.plugin");
    fs::create_dir_all(&bundle).expect("mkdir plugin");
    fs::write(
        bundle.join("index.js"),
        r#"
export const manifest = {
  id: "layout-audit",
  name: "漏洞检测（定向扫描）",
  version: "1.0.0",
  scopes: [],
  actions: []
};

export function render() {
  const ui = floatsuite.ui;
  const tallItems = [];
  for (let i = 1; i <= 14; i++) {
    tallItems.push(ui.input("f_" + i, { label: "配置项 " + i, value: "v" + i }));
  }
  return ui.page({
    title: "漏洞检测（定向扫描）",
    subtitle: "测试对齐、防重复标题与分栏滚动",
    layout: "full",
    body: [
      ui.tabs("t", [
        {
          id: "row-start",
          label: "横向顶对齐",
          children: [
            ui.row([
              ui.box([ui.text("左侧导航项")], { width: 180, padding: 8, bordered: true }),
              ui.col(tallItems, { gap: 8 })
            ], { align: "start", gap: 16 })
          ]
        },
        {
          id: "split-tab",
          label: "分栏配置",
          children: [
            ui.split(
              [ui.text("Shiro 导航")],
              tallItems,
              { id: "cfg_split", size: 190, min: 150, max: 260 }
            )
          ]
        }
      ], { active: "row-start" })
    ]
  });
}

export function onEvent() { return {}; }
"#,
    )
    .expect("write plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "layout-audit")
    });
    h.app.open_plugin_bundle_tab(bundle);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "左侧导航项").is_some()
    });

    // 1) Duplicate page.title matching manifest.name must NOT render a second copy below the header.
    let title_hits = h
        .all(Role::Label)
        .into_iter()
        .filter(|el| el.name() == Some("漏洞检测（定向扫描）"))
        .count();
    assert_eq!(
        title_hits, 1,
        "plugin name must only render once in the host header bar, never duplicated below"
    );

    // 2) Top-right `源码` button must remain cleanly inside the 1280px viewport (never clipped).
    let src_rect = h.get(Role::Button, "编辑插件源码").rect();
    assert!(
        src_rect.x + src_rect.w <= 1280.0,
        "源码 button must stay cleanly inside viewport: {src_rect:?}"
    );

    // 3) `ui.row(..., { align: "start" })` MUST top-align the short left nav with the tall right column!
    let nav_y = h.get(Role::Label, "左侧导航项").rect().y;
    let first_field_y = h.get(Role::Label, "配置项 1").rect().y;
    assert!(
        (nav_y - first_field_y).abs() < 24.0,
        "left nav (y={nav_y}) must align at top with first right field (y={first_field_y}), never vertically centered"
    );

    // 4) Switching to `分栏配置` renders the Split pane with full available height and clean layout.
    h.click(Role::Button, "分栏配置");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "Shiro 导航").is_some()
    });
    let shiro_rect = h.get(Role::Label, "Shiro 导航").rect();
    let cfg1_rect = h.get(Role::Label, "配置项 1").rect();
    assert!(
        (shiro_rect.y - cfg1_rect.y).abs() < 24.0 && shiro_rect.x < cfg1_rect.x,
        "split nav ({shiro_rect:?}) and detail ({cfg1_rect:?}) must align side-by-side at top"
    );
}

#[test]
fn plugin_page_renders_all_cpui_v28_widgets_and_interactive_drawer_breadcrumb_pagination() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle = dir.path().join(".floatsuite/plugins/v28-showcase.plugin");
    fs::create_dir_all(&bundle).expect("mkdir plugin");
    fs::write(
        bundle.join("index.js"),
        r##"
export const manifest = {
  id: "v28-showcase",
  name: "V28 组件全景",
  version: "1.0.0",
  scopes: [],
  actions: []
};

let drawerOpen = false;
let lastCrumb = "none";

export function render(ctx) {
  const ui = floatsuite.ui;
  return ui.page({
    layout: "full",
    body: [
      ui.row([
        ui.breadcrumb([
          { label: "根目录", event: "crumb", payload: { name: "root" } },
          { label: "当前节点" }
        ]),
        ui.spacer(),
        ui.text("Crumb: " + lastCrumb),
        ui.button("open_drawer", "打开抽屉", { variant: "primary" }),
        ui.dropdown("more_menu", "更多动作", [{ id: "m1", label: "子菜单项" }]),
        ui.popover("pop_filter", "筛选弹窗", [ui.text("气泡内容")]),
        ui.kbd(["⌘", "K"]),
      ], { wrap: true }),
      ui.steps(1, ["发现", "验证", "报告"]),
      ui.accordion("acc1", [
        { id: "s1", title: "高级选项", children: [ui.text("手风琴正文")] }
      ], { active: "s1" }),
      ui.row([
        ui.numberInput("conc", { label: "并发", value: 8, min: 1, max: 32, width: 110 }),
        ui.combobox("fw", ["Shiro", "Fastjson"], { value: "Shiro", width: 160 }),
        ui.toggleGroup("mth", [{ value: "GET", label: "GET" }, { value: "POST", label: "POST" }], { multiple: true, values: ["GET"], outline: true }),
        ui.datePicker("dt", { value: "2026-12-29", width: 140 }),
        ui.timeInput("tm", { value: "10:15", width: 110 }),
        ui.colorPicker("clr", { value: "#2563eb" }),
      ], { wrap: true }),
      ui.rangeSlider("rng", { label: "范围", low: 20, high: 80, min: 0, max: 100 }),
      ui.row([
        ui.image("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", { alt: "样本图", width: 20, height: 20 }),
        ui.avatar("FS", { tone: "accent" }),
        ui.spinner("就绪"),
        ui.skeleton({ width: 60, height: 14 }),
      ], { wrap: true }),
      ui.reorderable("ord1", [{ id: "a", label: "规则一" }, { id: "b", label: "规则二" }]),
      ui.pagination("pg1", 1, 4),
      ui.drawer("detail_drawer", {
        title: "目标详情抽屉",
        subtitle: "侧滑展示不挤压主表",
        open: drawerOpen,
        side: "right",
        size: 420,
        closeEvent: "close_drawer",
        body: [ui.text("抽屉内部证据详情")],
        footer: [ui.button("close_drawer", "关闭抽屉", { variant: "outline" })]
      })
    ]
  });
}

export function onEvent(eventId, payload) {
  if (eventId === "open_drawer") {
    drawerOpen = true;
  } else if (eventId === "close_drawer") {
    drawerOpen = false;
  } else if (eventId === "crumb") {
    lastCrumb = (payload && payload.name) || "clicked";
  }
  return {};
}
"##,
    )
    .expect("write plugin");

    let mut h = Harness::with(
        Setup::new().size(1280, 860),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "v28-showcase")
    });
    h.app.open_plugin_bundle_tab(bundle);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "打开抽屉").is_some()
            && h.find(Role::Label, "规则一").is_some()
            && h.find(Role::Label, "手风琴正文").is_some()
    });

    // 1) Pagination page 1 maps cleanly to `Page 1, current` (1-based SDK -> 0-based cpui).
    assert!(
        h.find(Role::Button, "Page 1, current").is_some(),
        "1-based page=1 must highlight Page 1 as current"
    );

    // 2) Click Breadcrumb parent item (Role::Link) -> dispatches `crumb` event cleanly!
    h.click(Role::Link, "根目录");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "Crumb: root").is_some()
    });

    // 3) Click "打开抽屉" -> native `ui.sheet` drawer slides open showing body content!
    h.click(Role::Button, "打开抽屉");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "抽屉内部证据详情").is_some()
    });
}

#[test]
fn plugin_drawer_reopens_same_id_dispatches_close_on_tab_leave_and_exposes_ctx_page() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle = dir.path().join(".floatsuite/plugins/drawer-lifecycle.plugin");
    fs::create_dir_all(&bundle).expect("mkdir plugin");
    fs::write(
        bundle.join("package.json"),
        r#"{
  "name": "drawer-lifecycle",
  "version": "1.0.0",
  "main": "index.js",
  "floatsuite": { "id": "drawer-lifecycle", "name": "抽屉生命周期验证" }
}"#,
    )
    .expect("write package.json");
    fs::write(
        bundle.join("index.js"),
        r#"
export function render(ctx) {
  const ui = floatsuite.ui;
  const pageMeta = ctx.page || { id: "", mountId: 0, isFirstRender: false };
  const sel = (ctx.values && ctx.values.sel) || null;
  const closeReasons = (ctx.values && ctx.values.closeReasons) || [];
  return ui.page({
    layout: "full",
    body: [
      ui.row([
        ui.button("pick_a", "选中 A", { variant: "outline" }),
        ui.button("pick_b", "选中 B", { variant: "outline" }),
        ui.text("mount=" + pageMeta.mountId + " first=" + pageMeta.isFirstRender),
        ui.text("closes=" + closeReasons.join(",")),
      ]),
      ui.drawer("detail_drawer", {
        title: "节点详情",
        open: !!sel,
        side: "right",
        size: 400,
        closeEvent: "clear_sel",
        body: [ui.text(sel ? ("详情内容: " + sel) : "空")],
      }),
    ],
  });
}

export function onEvent(eventId, payload, ctx) {
  if (eventId === "pick_a") {
    return { setValues: { sel: "APP_A" } };
  } else if (eventId === "pick_b") {
    return { setValues: { sel: "APP_B" } };
  } else if (eventId === "clear_sel") {
    const reasons = ((ctx && ctx.values && ctx.values.closeReasons) || []).slice();
    reasons.push((payload && payload.reason) || "unknown");
    return { setValues: { sel: null, closeReasons: reasons } };
  }
  return {};
}
"#,
    )
    .expect("write index.js");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "drawer-lifecycle")
    });

    h.app.open_plugin_bundle_tab(bundle.clone());
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "选中 A").is_some()
            && h.find(Role::Label, "mount=1 first=true").is_some()
    });

    // 1) Click "选中 A" -> drawer opens with APP_A!
    h.click(Role::Button, "选中 A");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "详情内容: APP_A").is_some()
    });

    // 2) Close drawer via built-in header ✕ button -> dispatches `closeEvent` (`reason: "dismiss"`),
    //    and subsequent render on the same mount reports `mount=1 first=false`.
    h.click(Role::Button, "关闭抽屉 节点详情");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "closes=dismiss").is_some()
            && h.find(Role::Label, "mount=1 first=false").is_some()
            && h.find(Role::Label, "详情内容: APP_A").is_none()
    });

    // 3) Click "选中 B" -> REOPENS drawer cleanly with the EXACT SAME drawer id ("detail_drawer")!
    h.click(Role::Button, "选中 B");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "详情内容: APP_B").is_some()
    });

    // 4) Close drawer via Escape key -> dispatches `closeEvent` with `reason: "escape"`,
    //    allowing subsequent reopens!
    h.key(Key::Escape);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "closes=dismiss,escape").is_some()
            && h.find(Role::Label, "详情内容: APP_B").is_none()
    });

    // 5) Open drawer again with APP_A, then switch away to History tab while drawer is open!
    h.click(Role::Button, "选中 A");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "详情内容: APP_A").is_some()
    });

    let plugin_tab_id = h.app.active_tab_id.expect("plugin tab active");
    h.app.open_history_tab();
    h.frame();
    // Wait briefly for async `page_leave` closeEvent to finish on plugin worker thread.
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("drawer-lifecycle")
            .is_some_and(|st| !st.loading)
    });

    // 6) Switch BACK to plugin tab:
    //    - `page_leave` closeEvent was dispatched when leaving -> drawer stays CLOSED (zero flash!)
    //    - `ctx.page.mountId` incremented to 2 with `isFirstRender = true`!
    h.app.active_tab_id = Some(plugin_tab_id);
    h.frame();
    assert!(
        h.find(Role::Label, "详情内容: APP_A").is_none(),
        "drawer must NOT flash open on the very first frame back to plugin tab"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        h.app.poll_backend();
        h.frame();
        if h.find(Role::Label, "mount=2 first=true").is_some()
            && h.find(Role::Label, "closes=dismiss,escape,page_leave")
                .is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let labels: Vec<String> = h
        .all(Role::Label)
        .into_iter()
        .filter_map(|n| n.name().map(str::to_owned))
        .collect();
    assert!(
        h.find(Role::Label, "mount=2 first=true").is_some()
            && h.find(Role::Label, "closes=dismiss,escape,page_leave")
                .is_some(),
        "expected mount=2 first=true and page_leave close, got labels={labels:?}, page_state={:?}",
        h.app.plugin_pages.get("drawer-lifecycle").map(|s| (s.mount_id, s.is_mounted, s.pending_first_render, s.loading, &s.error))
    );
    assert!(
        h.find(Role::Label, "详情内容: APP_A").is_none(),
        "drawer must remain closed after returning to plugin tab"
    );
}

#[test]
fn plugin_non_modal_drawer_with_top_offset_keeps_tabs_and_rows_clickable_and_emits_escape_outside_reasons() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle = dir.path().join(".floatsuite/plugins/nonmodal-drawer.plugin");
    fs::create_dir_all(&bundle).expect("mkdir plugin");
    fs::write(
        bundle.join("package.json"),
        r#"{
  "name": "nonmodal-drawer",
  "version": "1.0.0",
  "main": "index.js",
  "floatsuite": { "id": "nonmodal-drawer", "name": "非模态抽屉验证" }
}"#,
    )
    .expect("write package.json");
    fs::write(
        bundle.join("index.js"),
        r#"
export function render(ctx) {
  const ui = floatsuite.ui;
  const v = ctx.values || {};
  const sel = v.sel || "";
  const activeTab = v.tab || "discover";
  const closeOutside = Boolean(v.closeOutside);
  const reasons = v.reasons || [];
  return ui.page({
    layout: "full",
    body: [
      ui.tabs("main_tabs", [
        {
          id: "discover",
          label: "发现",
          children: [
            ui.row([
              ui.button("pick_a", "选中 A", { variant: "outline" }),
              ui.button("pick_b", "选中 B", { variant: "outline" }),
              ui.button("enable_outside", "开启外部关闭", { variant: "ghost" }),
              ui.text("reasons=" + reasons.join(",")),
            ]),
          ],
        },
        {
          id: "config",
          label: "配置",
          children: [ui.text("配置面板正文")],
        },
      ], { active: activeTab, event: "switch_tab" }),
      ui.drawer("app_drawer", {
        title: "非模态详情",
        open: Boolean(sel),
        side: "right",
        size: 380,
        mask: false,
        topOffset: 44,
        closeOnOutsideClick: closeOutside,
        closeEvent: "clear_sel",
        body: [ui.text(sel ? ("非模态内容: " + sel) : "空")],
      }),
    ],
  });
}

export function onEvent(eventId, payload, ctx) {
  const v = (ctx && ctx.values) || {};
  if (eventId === "pick_a") {
    return { setValues: { sel: "APP_A" } };
  }
  if (eventId === "pick_b") {
    return { setValues: { sel: "APP_B" } };
  }
  if (eventId === "enable_outside") {
    return { setValues: { closeOutside: true } };
  }
  if (eventId === "switch_tab") {
    return { setValues: { tab: (payload && payload.value) || "discover" } };
  }
  if (eventId === "clear_sel") {
    const reasons = (v.reasons || []).slice();
    reasons.push((payload && payload.reason) || "unknown");
    return { setValues: { sel: "", reasons } };
  }
  return {};
}
"#,
    )
    .expect("write index.js");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "nonmodal-drawer")
    });

    h.app.open_plugin_bundle_tab(bundle);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "选中 A").is_some()
    });

    // 1) Open non-modal drawer (`mask: false, topOffset: 44`) -> drawer opens while background stays interactive!
    h.click(Role::Button, "选中 A");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "非模态内容: APP_A").is_some()
    });

    // Verify `topOffset: 44` positions drawer header strictly below the top `发现` tab bar!
    let tab_btn = h.get(Role::Button, "发现");
    let drawer_close_btn = h.get(Role::Button, "关闭抽屉 非模态详情");
    assert!(
        drawer_close_btn.center().1 > tab_btn.center().1,
        "topOffset: 44 drawer must sit below top tabs (drawer y={} vs tab y={})",
        drawer_close_btn.center().1,
        tab_btn.center().1
    );

    // 2) While non-modal drawer is OPEN (closeOnOutsideClick defaults to false):
    //    clicking another background row ("选中 B") directly switches drawer content without closing!
    h.click(Role::Button, "选中 B");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "非模态内容: APP_B").is_some()
    });

    // 3) Top `ui.tabs` ("配置") remains directly clickable even while drawer is open!
    h.click(Role::Button, "配置");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "配置面板正文").is_some()
            && h.find(Role::Label, "非模态内容: APP_B").is_some()
    });
    h.click(Role::Button, "发现");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "选中 A").is_some()
    });

    // 4) Escape closes non-modal drawer with `reason: "escape"`!
    h.key(Key::Escape);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "reasons=escape").is_some()
            && h.find(Role::Label, "非模态内容: APP_B").is_none()
    });

    // 5) With `closeOnOutsideClick: true`, clicking outside the drawer emits `reason: "outside"`!
    h.click(Role::Button, "开启外部关闭");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugin_pages
            .get("nonmodal-drawer")
            .and_then(|s| s.values.get("closeOutside"))
            .and_then(|v| v.as_bool())
            == Some(true)
    });
    h.click(Role::Button, "选中 A");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "非模态内容: APP_A").is_some()
    });
    // Click on the left side of the plugin page (well outside the 380px right-side drawer)
    let tab_pt = h.get(Role::Button, "发现").center();
    h.click_at((tab_pt.0, tab_pt.1 + 120.0));
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "reasons=escape,outside").is_some()
            && h.find(Role::Label, "非模态内容: APP_A").is_none()
    });
}

#[test]
fn plugin_drawer_dynamic_below_tabs_with_subtitle_and_pagination_payload_and_code_max_height() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle = dir.path().join(".floatsuite/plugins/below-tabs-demo.plugin");
    fs::create_dir_all(&bundle).expect("mkdir plugin");
    fs::write(
        bundle.join("package.json"),
        r#"{
  "name": "below-tabs-demo",
  "version": "1.0.0",
  "main": "index.js",
  "floatsuite": { "id": "below-tabs-demo", "name": "动态避让验证" }
}"#,
    )
    .expect("write package.json");
    fs::write(
        bundle.join("index.js"),
        r#"
export function render(ctx) {
  const ui = floatsuite.ui;
  const v = ctx.values || {};
  const open = Boolean(v.open);
  const pageNum = Number(v.pageNum || 1);
  const payloadShape = String(v.payloadShape || "");
  return ui.page({
    layout: "full",
    subtitle: "这是一个占行高的页面副标题，验证 belowTabs 动态测量而不是写死 44px",
    body: [
      ui.tabs("t", [
        {
          id: "list",
          label: "发现",
          children: [
            ui.row([
              ui.button("open_btn", "打开详情", { variant: "primary" }),
              ui.text("pg=" + pageNum + " shape=" + payloadShape),
            ]),
            ui.table(
              [
                { key: "host", title: "目标", width: 180, mono: true },
                { key: "tags", title: "标签", noWrap: true },
              ],
              [
                {
                  id: "r1",
                  tone: "danger",
                  cells: { host: "10.66.66.2:8080", tags: [ui.badge("Shiro", "danger"), ui.badge("RCE", "warning")] },
                },
              ],
              { id: "tbl", selectedId: "r1", selectEvent: "pick_row" }
            ),
            ui.pagination("pager", pageNum, 4, { event: "page_changed" }),
          ],
        },
        { id: "cfg", label: "配置", children: [ui.text("配置")] },
      ]),
      ui.drawer("dyn_drawer", {
        title: "动态避让抽屉",
        open,
        mask: false,
        attach: "edge",
        belowTabs: true,
        inset: { bottom: 60 },
        size: 380,
        closeEvent: "close_drw",
        body: [
          ui.code("line1\nline2\nline3\nline4\nline5", { language: "text", maxHeight: 140 }),
        ],
      }),
    ],
  });
}

export function onEvent(eventId, payload) {
  if (eventId === "open_btn") return { setValues: { open: true } };
  if (eventId === "close_drw") return { setValues: { open: false } };
  if (eventId === "page_changed") {
    return {
      setValues: {
        pageNum: payload.page,
        payloadShape: "p=" + payload.page + ",v=" + payload.value,
      },
    };
  }
  return {};
}
"#,
    )
    .expect("write index.js");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "below-tabs-demo")
    });

    h.app.open_plugin_bundle_tab(bundle);
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "打开详情").is_some()
    });

    // 1) Open drawer with `belowTabs: true` on a page that ALSO has `subtitle` ->
    //    drawer top edge MUST dynamically clear the `发现` tab bar!
    h.click(Role::Button, "打开详情");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Button, "关闭抽屉 动态避让抽屉").is_some()
    });
    let tab_rect = h.get(Role::Button, "发现");
    let drawer_close = h.get(Role::Button, "关闭抽屉 动态避让抽屉");
    assert!(
        drawer_close.center().1 > tab_rect.center().1 + 16.0,
        "belowTabs: true with subtitle must dynamically place drawer below tabs (drawer y={}, tab y={})",
        drawer_close.center().1,
        tab_rect.center().1
    );

    // 2) Click Page 2 on `ui.pagination` -> payload contains BOTH `page: 2` and `value: 2`!
    h.click(Role::Button, "Page 2");
    pump_until(&mut h, Duration::from_secs(3), |h| {
        h.find(Role::Label, "pg=2 shape=p=2,v=2").is_some()
    });
}

#[test]
fn ai_composer_displays_and_removes_multiple_skills_and_multiple_at_mentions() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("alpha.txt"), "alpha").expect("write alpha");
    std::fs::write(dir.path().join("beta.txt"), "beta").expect("write beta");
    let s1 = dir.path().join(".floatsuite/skills/skill-alpha");
    let s2 = dir.path().join(".floatsuite/skills/skill-beta");
    std::fs::create_dir_all(&s1).expect("mkdir s1");
    std::fs::create_dir_all(&s2).expect("mkdir s2");
    std::fs::write(
        s1.join("SKILL.md"),
        "---\nname: skill-alpha\ndescription: Alpha helper\n---\nAlpha body\n",
    )
    .expect("write s1");
    std::fs::write(
        s2.join("SKILL.md"),
        "---\nname: skill-beta\ndescription: Beta helper\n---\nBeta body\n",
    )
    .expect("write s2");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.refresh_loaded_skills();
    app.ai_panel_visible = true;
    app.ai.input =
        "/skill:skill-alpha /skill:skill-beta 请对比 @alpha.txt 和 @beta.txt ".to_owned();

    let mut h = Harness::with(Setup::new().size(1280, 820), app);
    h.frame();

    // Both skill chips AND both `@` mention chips must render simultaneously!
    assert!(
        h.find(Role::Button, "移除技能 skill-alpha").is_some(),
        "first skill chip must render"
    );
    assert!(
        h.find(Role::Button, "移除技能 skill-beta").is_some(),
        "second skill chip must render"
    );
    assert!(
        h.find(Role::Button, "移除引用文件 alpha.txt").is_some(),
        "first @ mention chip must render"
    );
    assert!(
        h.find(Role::Button, "移除引用文件 beta.txt").is_some(),
        "second @ mention chip must render"
    );

    // Clicking remove on skill-alpha removes ONLY skill-alpha and preserves skill-beta!
    h.click(Role::Button, "移除技能 skill-alpha");
    h.frame();
    assert!(h.find(Role::Button, "移除技能 skill-alpha").is_none());
    assert!(h.find(Role::Button, "移除技能 skill-beta").is_some());
    assert!(h.app.ai.input.contains("/skill:skill-beta"));
    assert!(!h.app.ai.input.contains("/skill:skill-alpha"));

    // Typing a trailing `/sk` after an existing `/skill:skill-beta ` opens the slash picker!
    h.app.ai.input = "/skill:skill-beta /skill:skill-a".to_owned();
    h.frame();
    assert!(
        h.find(Role::Button, "插入技能 /skill:skill-alpha").is_some(),
        "slash autocomplete must trigger for a second /skill: token"
    );
}

#[test]
fn proxy_browser_picker_and_settings_moli_manager_render_and_select_preferred_browser() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.browser.detected = vec![
        floatsuite_core::browser::DetectedBrowser {
            id: "chrome".to_owned(),
            name: "Google Chrome".to_owned(),
            kind: floatsuite_core::browser::BrowserKind::Chromium,
            path: dir.path().join("fake-chrome"),
            version: None,
            supports_gui: true,
            supports_headless: true,
            managed: false,
        },
        floatsuite_core::browser::DetectedBrowser {
            id: "edge".to_owned(),
            name: "Microsoft Edge".to_owned(),
            kind: floatsuite_core::browser::BrowserKind::Chromium,
            path: dir.path().join("fake-edge"),
            version: None,
            supports_gui: true,
            supports_headless: true,
            managed: false,
        },
    ];
    app.open_proxy_tab();

    let mut h = Harness::with(Setup::new().size(1280, 820), app);
    h.frame();

    // 1) Proxy toolbar renders the "打开浏览器" dropdown listing every detected GUI browser + Moli download link.
    assert!(h.find(Role::Button, "打开代理浏览器菜单").is_some());
    h.click(Role::Button, "打开代理浏览器菜单");
    h.frame();
    assert!(h.find(Role::MenuItem, "Google Chrome（默认）").is_some());
    assert!(h.find(Role::MenuItem, "Microsoft Edge").is_some());
    assert!(h.find(Role::MenuItem, "下载 Moli 无头引擎（按需）...").is_some());

    // 2) Clicking the Moli item navigates directly to Settings -> Browser showing browser & Moli controls.
    h.click(Role::MenuItem, "下载 Moli 无头引擎（按需）...");
    h.frame();
    assert_eq!(
        h.app.settings_section,
        floatsuite_app::state::SettingsSection::Browser
    );
    assert!(h.find(Role::Button, "浏览器").is_some());
    assert!(h.find(Role::Button, "设 Microsoft Edge 为默认浏览器").is_some());
    assert!(h.find(Role::Button, "下载 Moli 无头引擎").is_some());

    // 3) Switching default browser to Microsoft Edge persists into `~/.floatsuite/config/browser.toml`.
    h.click(Role::Button, "设 Microsoft Edge 为默认浏览器");
    h.frame();
    assert_eq!(h.app.global_dir.config.browser.preferred_browser, "edge");
    let persisted =
        fs::read_to_string(h.app.global_dir.browser_config_path()).expect("read browser.toml");
    assert!(persisted.contains("preferred_browser = \"edge\""));
}

#[test]
fn console_browser_file_opens_interactive_tab_and_repeater_fuzzer_expose_browser_transport() {
    let dir = tempfile::tempdir().expect("tempdir");
    let req_path = dir.path().join("probe.http");
    fs::write(
        &req_path,
        "### target: https://app.example.com:443\nGET /api/me HTTP/1.1\nHost: app.example.com\n\n",
    )
    .expect("write probe.http");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // 1) `.floatsuite/console.browser` is auto-created and clicking it opens `console.browser`.
    assert!(dir.path().join(".floatsuite/console.browser").is_file());
    click_first_tree_item(&mut h, "console.browser");
    h.frame();
    assert!(h.find(Role::Button, "console.browser").is_some());
    assert!(h.find(Role::Button, "启动或切换浏览器引擎").is_some());
    assert!(h.find(Role::Button, "连接到 CDP 端点").is_some());
    assert!(h.find(Role::Button, "前置签名脚本").is_some());
    assert!(h.find(Role::Button, "Cookie").is_some());

    // 2) Clicking `前置签名脚本` switches to Split + PreRequest editor with save action,
    //    and switching back to `控制台` restores Chrome DevTools inline stream mode.
    assert_eq!(
        h.app.browser_console.layout_mode,
        floatsuite_app::BrowserConsoleLayoutMode::Console
    );
    h.click(Role::Button, "前置签名脚本");
    h.frame();
    assert!(h.app.browser_console.pre_request_expanded);
    assert_eq!(
        h.app.browser_console.layout_mode,
        floatsuite_app::BrowserConsoleLayoutMode::Split
    );
    assert!(h.find(Role::Button, "保存到 console.browser").is_some());
    h.app.browser_console.layout_mode = floatsuite_app::BrowserConsoleLayoutMode::Console;
    h.frame();

    // 3) Clicking a snippet chip while disconnected fills the JS input cleanly.
    h.click(Role::Button, "Cookie");
    h.frame();
    assert_eq!(h.app.browser_console.js_input, "document.cookie");

    // 4) Repeater tab exposes the Browser Console transport switcher and switches mode cleanly.
    h.app.open_repeater_file(req_path);
    h.frame();
    assert!(h.find(Role::Button, "切换 Repeater 发包通道").is_some());
    h.click(Role::Button, "切换 Repeater 发包通道");
    h.frame();
    h.click(
        Role::MenuItem,
        "经 Browser Console（复用页面 Cookie / JS 签名）",
    );
    h.frame();
    let rep_id = h
        .app
        .tabs
        .iter()
        .find_map(|t| match t.kind {
            floatsuite_app::TabKind::Repeater(id) => Some(id),
            _ => None,
        })
        .expect("repeater tab");
    assert_eq!(
        h.app.repeaters[&rep_id].send_mode,
        floatsuite_app::RepeaterSendMode::BrowserConsole
    );

    // 5) Fuzzer mode exposes Browser Fetch & Browser DOM-XSS transport switcher.
    h.app.repeaters.get_mut(&rep_id).unwrap().mode = floatsuite_app::RepeaterMode::Fuzzer;
    h.frame();
    assert!(h.find(Role::Button, "切换 Fuzzer 发包模式").is_some());
    h.click(Role::Button, "切换 Fuzzer 发包模式");
    h.frame();
    h.click(
        Role::MenuItem,
        "Browser DOM-XSS（临时页导航捕获 alert/JS 异常）",
    );
    h.frame();
    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.send_mode,
        floatsuite_app::FuzzerSendMode::BrowserDomXss
    );

    // 6) Ultra-long unbroken output (e.g. 1200-char `document.cookie`) in `console.browser` with
    //    overflowing tabs MUST NOT blow out the right floating card or break tab bar scrolling!
    for i in 1..=8 {
        let p = dir.path().join(format!("tab-{i}.md"));
        fs::write(&p, format!("# Tab {i}")).expect("write tab");
        h.app.open_file_tab(p);
    }
    h.app.browser_console.connected = true;
    h.app.browser_console.engine_label = "Chromium".to_owned();
    h.app.browser_console.cdp_http_url = "http://127.0.0.1:60608".to_owned();
    h.app
        .browser_console_push_entry(floatsuite_app::BrowserConsoleEntry {
            id: 0,
            timestamp_ms: 1,
            source: floatsuite_app::BrowserConsoleSource::Manual,
            source_label: "手动".to_owned(),
            target_title: "搜索 - Microsoft 必应".to_owned(),
            code_or_summary: "document.cookie".to_owned(),
            result_text: "MUID=".to_owned() + &"A1B2C3D4E5F6".repeat(120),
            value_type: "string".to_owned(),
            console_logs: Vec::new(),
            dialogs: Vec::new(),
            ok: true,
            elapsed_ms: 12,
            detail_text: None,
            replay_js: Some("document.cookie".to_owned()),
            jump_target: None,
        });
    h.app
        .browser_console_push_entry(floatsuite_app::BrowserConsoleEntry {
            id: 0,
            timestamp_ms: 2,
            source: floatsuite_app::BrowserConsoleSource::Repeater,
            source_label: "Repeater · probe.http".to_owned(),
            target_title: "Login Page".to_owned(),
            code_or_summary: "fetch(GET https://app.example.com/api/me)".to_owned(),
            result_text: "HTTP 200 OK (2608 B, 44 ms)".to_owned(),
            value_type: "http".to_owned(),
            console_logs: Vec::new(),
            dialogs: Vec::new(),
            ok: true,
            elapsed_ms: 44,
            detail_text: Some(
                "通道: Browser XHR (XMLHttpRequest)\n请求: GET https://app.example.com/api/me\n── 响应: HTTP 200 OK ──\n{\"user\":\"admin\"}"
                    .to_owned(),
            ),
            replay_js: Some("await fetch(\"https://app.example.com/api/me\")".to_owned()),
            jump_target: Some(floatsuite_app::BrowserConsoleJumpTarget::RepeaterTab {
                tab_id: rep_id,
                switch_to_fuzzer: false,
            }),
        });
    h.app.open_browser_console_tab();
    h.frame();
    h.frame();

    let copy1_rect = h.get(Role::Button, "复制第 1 条结果").rect();
    let copy2_rect = h.get(Role::Button, "复制第 2 条结果").rect();
    assert!(
        copy1_rect.x + copy1_rect.w <= 1280.0,
        "console.browser copy button must stay inside window viewport (not blown out by long cookie): {copy1_rect:?}"
    );
    assert!(
        copy2_rect.y > copy1_rect.y + 40.0,
        "console.browser log entries must render at full natural height (never squished to 16px!): row1={copy1_rect:?}, row2={copy2_rect:?}"
    );

    // 6b) Repeater entry supports expanding detail, replaying into console prompt, and jumping back to Repeater tab.
    assert!(h.find(Role::Button, "切换第 2 条输出展开").is_some());
    h.click(Role::Button, "切换第 2 条输出展开");
    h.frame();
    assert!(h.app.browser_console.expanded_entries.contains(&2));
    h.click(Role::Button, "在控制台复现第 2 条");
    h.frame();
    assert_eq!(
        h.app.browser_console.js_input,
        "await fetch(\"https://app.example.com/api/me\")"
    );
    h.click(Role::Button, "跳转到第 2 条来源");
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == floatsuite_app::TabKind::Repeater(rep_id)),
        "clicking source jump button must focus the originating Repeater tab"
    );
    assert_eq!(
        h.app.repeaters[&rep_id].mode,
        floatsuite_app::RepeaterMode::Repeater
    );
    h.app.open_browser_console_tab();
    h.frame();

    // 6c) Split mode exposes Output / History switching and virtualized History selection.
    h.app.browser_console.layout_mode = floatsuite_app::BrowserConsoleLayoutMode::Split;
    h.app.browser_console.editor_tab = floatsuite_app::BrowserConsoleEditorTab::Script;
    h.app.browser_console.output_tab = floatsuite_app::BrowserConsoleOutputTab::History;
    h.frame();
    assert!(h.find(Role::Button, "查看历史记录 #2").is_some());
    h.click(Role::Button, "查看历史记录 #2");
    h.frame();
    assert_eq!(
        h.app.browser_console.output_tab,
        floatsuite_app::BrowserConsoleOutputTab::Output
    );
    assert_eq!(h.app.browser_console.selected_entry_id, Some(2));
    assert!(h.find(Role::Button, "跳转到当前记录来源").is_some());

    // Switch back to default Console mode and verify full-row-clickable V8 autocomplete + `clear()`.
    h.app.browser_console.layout_mode = floatsuite_app::BrowserConsoleLayoutMode::Console;
    h.app.browser_console.js_input = "doc".to_owned();
    h.frame();
    assert!(h.find(Role::Button, "补全项 document").is_some());
    h.click(Role::Button, "补全项 document");
    h.frame();
    assert_eq!(h.app.browser_console.js_input, "document");
    h.app.browser_console.js_input = "document.co".to_owned();
    h.frame();
    assert!(h.find(Role::Button, "补全项 cookie").is_some());
    h.click(Role::Button, "补全项 cookie");
    h.frame();
    assert_eq!(h.app.browser_console.js_input, "document.cookie");
    h.app.browser_console_eval(
        "clear()".to_owned(),
        floatsuite_app::BrowserConsoleSource::Manual,
        "手动".to_owned(),
    );
    h.frame();
    assert!(h.app.browser_console.entries.is_empty());
    assert!(h.app.browser_console.console_cleared_notice);

    let new_tab_rect = h.get(Role::Button, "新建标签页").rect();
    assert!(
        new_tab_rect.x + new_tab_rect.w <= 1280.0,
        "tab bar right-side controls must remain inside 1280px viewport so tab scrolling stays intact: {new_tab_rect:?}"
    );
    let overflow_rect = h.get(Role::Button, "全部标签页").rect();
    assert!(
        overflow_rect.x + overflow_rect.w <= 1280.0,
        "tab bar overflow chevron must be revealed and inside viewport: {overflow_rect:?}"
    );

    // 7) Proxy toolbar displays the live connected Browser Console pill and jumps to console.browser.
    h.app.open_proxy_tab();
    h.frame();
    assert!(h.find(Role::Button, "已连接 Browser Console").is_some());
    h.click(Role::Button, "已连接 Browser Console");
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == floatsuite_app::TabKind::BrowserConsole)
    );
}

#[test]
fn plugin_wide_dialog_honors_700px_width_grid_columns_and_footer_spacer_without_clipping() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bundle_dir = dir.path().join(".floatsuite/plugins/wide-dialog.plugin");
    fs::create_dir_all(&bundle_dir).expect("mkdir bundle");
    fs::write(
        bundle_dir.join("package.json"),
        r#"{
  "name": "wide-dialog",
  "version": "1.0.0",
  "main": "index.js",
  "floatsuite": {
    "id": "wide-dialog",
    "name": "Wide Dialog Test",
    "page": { "title": "Wide Dialog Test" }
  }
}"#,
    )
    .expect("write package.json");
    let plugin_src = r#"
const ui = floatsuite.ui;
export function render(ctx) {
  const isOpen = ctx.values.closed !== true;
  return ui.page({
    layout: "full",
    body: [
      ui.text("Main page"),
      ui.dialog("new_job", {
        title: "新建测绘任务",
        open: isOpen,
        width: 700,
        closeEvent: "close_dlg",
        body: [
          ui.grid(2, [
            ui.input("url", { label: "目标 URL", placeholder: "https://app.test" }),
            ui.input("name", { label: "任务名称", placeholder: "demo" })
          ], { gap: 12 }),
          ui.grid(3, [
            ui.numberInput("steps", { label: "步数", value: 12, min: 1, max: 50, width: 150 }),
            ui.numberInput("js_max", { label: "JS 上限", value: 40, min: 1, max: 200, width: 150 }),
            ui.numberInput("kb_max", { label: "大小 KB", value: 2048, min: 64, max: 8192, width: 150 })
          ], { gap: 12 }),
          ui.collapse("adv", "高级配置", [
            ui.switch("ro_verify", "允许只读验活（GET / HEAD / OPTIONS）", { checked: true })
          ], { subtitle: "附加到阶段一抓取、补抓与验活请求（已登录态测绘）" })
        ],
        footer: [
          ui.row([
            ui.button("cancel", "取消", { variant: "ghost" }),
            ui.spacer(),
            ui.button("ok", "创建并开始测绘", { variant: "primary" })
          ], { gap: 8 })
        ]
      })
    ]
  });
}
export function onEvent(ev, payload) {
  if (ev === "close_dlg") {
    return { setValues: { closed: true } };
  }
}
"#;
    fs::write(bundle_dir.join("index.js"), plugin_src).expect("write index.js");

    // 1) Verify `check_plugin` detects fixed-height scroll inside dialog & long collapse subtitle.
    let check_src = plugin_src.replace(
        "ui.grid(2, [",
        "ui.scroll([ui.text('x')], { height: 380 }), ui.grid(2, [",
    );
    let check_rep = floatsuite_plugin::check_plugin_source(
        bundle_dir.join("index.js"),
        check_src,
        floatsuite_plugin::PluginCheckOptions::default(),
    );
    assert!(check_rep.ok, "check_plugin errors: {:?}", check_rep.errors);
    assert!(
        check_rep
            .warnings
            .iter()
            .any(|w| w.contains("ui.dialog") && w.contains("maxHeight")),
        "expected fixed-height scroll inside dialog warning, got: {:?}",
        check_rep.warnings
    );

    // 2) Render inside 1280x820 Harness and verify the 700px dialog does NOT clip footer or col 2.
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.trust_current_workspace();
    let mut h = Harness::with(Setup::new().size(1280, 820), app);
    pump_until(&mut h, Duration::from_secs(4), |h| {
        h.app
            .plugins
            .list
            .iter()
            .any(|p| p.manifest.id == "wide-dialog")
    });
    h.app.open_path(bundle_dir.clone());
    pump_until(&mut h, Duration::from_secs(4), |h| {
        h.app
            .plugin_pages
            .get("wide-dialog")
            .and_then(|st| st.page.as_ref())
            .is_some()
    });
    h.frame();

    let cancel_rect = h.get(Role::Button, "取消").rect();
    let create_rect = h.get(Role::Button, "创建并开始测绘").rect();
    // 700px dialog centered in 1280px window spans x ≈ 290..990 (width 700px > old 512px limit!).
    assert!(
        create_rect.w > 60.0 && create_rect.h > 20.0,
        "primary footer button must remain visible with non-zero size: {create_rect:?}"
    );
    let footer_span = (create_rect.x + create_rect.w) - cancel_rect.x;
    assert!(
        footer_span > 580.0 && (create_rect.x + create_rect.w) <= 1010.0,
        "700px dialog footer spacer must span ~668px (not clipped at 512px): cancel={cancel_rect:?}, create={create_rect:?}, span={footer_span}"
    );

    let url_rect = h.get(Role::TextInput, "目标 URL").rect();
    let name_rect = h.get(Role::TextInput, "任务名称").rect();
    assert!(
        name_rect.x > url_rect.x + 200.0 && (name_rect.x + name_rect.w) <= 1010.0,
        "2-col grid inputs must sit side-by-side cleanly inside 700px dialog: url={url_rect:?}, name={name_rect:?}"
    );

    // 3) Clicking close button dispatches closeEvent and closes the dialog cleanly.
    h.click(Role::Button, "关闭弹窗 新建测绘任务");
    pump_until(&mut h, Duration::from_secs(4), |h| {
        h.app
            .plugin_pages
            .get("wide-dialog")
            .and_then(|st| st.values.get("closed"))
            .and_then(|v| v.as_bool())
            == Some(true)
    });
    h.frame();
    assert!(h.find(Role::Button, "创建并开始测绘").is_none());
}

#[test]
fn repeater_and_fuzzer_browser_tab_picker_supports_auto_origin_and_single_pill_dropdown() {
    use floatsuite_app::state::{
        BrowserTargetSelection, RepeaterMode, RepeaterSendMode, normalize_url_origin,
    };
    use floatsuite_core::browser_cdp::CdpTarget;

    assert_eq!(
        normalize_url_origin("HTTP://Example.COM:80/api/v1?x=1").as_deref(),
        Some("http://example.com")
    );
    assert_eq!(
        normalize_url_origin("https://example.com:443/").as_deref(),
        Some("https://example.com")
    );
    assert_eq!(
        normalize_url_origin("http://10.66.66.2:32780/login").as_deref(),
        Some("http://10.66.66.2:32780")
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let req_path = dir.path().join("login.http");
    fs::write(
        &req_path,
        "### target: http://10.66.66.2:32780\nGET /login HTTP/1.1\nHost: 10.66.66.2:32780\n\n",
    )
    .expect("write login.http");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    // Simulate Chrome connected with Bing selected in console.browser, plus a matching target tab.
    app.browser_console.connected = true;
    app.browser_console.cdp_http_url = "http://127.0.0.1:60608".to_owned();
    app.browser_console.targets = vec![
        CdpTarget {
            id: "tab-bing".to_owned(),
            target_type: "page".to_owned(),
            title: "Microsoft Bing".to_owned(),
            url: "https://cn.bing.com/".to_owned(),
            ws_debugger_url: "ws://127.0.0.1:60608/devtools/page/tab-bing".to_owned(),
        },
        CdpTarget {
            id: "tab-app".to_owned(),
            target_type: "page".to_owned(),
            title: "Login Page".to_owned(),
            url: "http://10.66.66.2:32780/login".to_owned(),
            ws_debugger_url: "ws://127.0.0.1:60608/devtools/page/tab-app".to_owned(),
        },
    ];
    app.browser_console.selected_target_id = Some("tab-bing".to_owned());

    let mut h = Harness::with(Setup::new().size(1280, 820), app);
    h.app.open_repeater_file(req_path);
    let rep_id = *h.app.repeaters.keys().next().expect("repeater id");
    {
        let rep = h.app.repeaters.get_mut(&rep_id).unwrap();
        rep.scheme = "http".to_owned();
        rep.send_mode = RepeaterSendMode::BrowserConsole;
    }
    h.frame();

    // 1) AutoOrigin automatically resolves to the same-origin `Login Page` tab even though
    //    `console.browser` is focused on Bing.
    let resolved = h.app.resolve_browser_target_for_origin(
        &BrowserTargetSelection::AutoOrigin,
        Some("http://10.66.66.2:32780"),
    );
    assert!(resolved.origin_matched);
    assert_eq!(
        resolved.target.as_ref().map(|t| t.id.as_str()),
        Some("tab-app")
    );

    // 2) Single-pill dropdown embeds auto-origin status + open tabs and supports manual pinning.
    h.click(Role::Button, "切换 Repeater 发包通道");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "✓ 自动匹配同源（已命中：Login Page）")
            .is_some()
    );
    assert!(
        h.find(Role::MenuItem, "• Login Page · 10.66.66.2:32780 [同源]")
            .is_some()
    );
    h.click(Role::MenuItem, "Microsoft Bing · cn.bing.com");
    h.frame();
    assert_eq!(
        h.app.repeaters[&rep_id].browser_target,
        BrowserTargetSelection::Pinned("tab-bing".to_owned())
    );

    // 3) Cross-origin `Failed to fetch` renders recovery action to switch to same-origin tab.
    {
        let rep = h.app.repeaters.get_mut(&rep_id).unwrap();
        rep.error = Some("TypeError: Failed to fetch".to_owned());
        rep.error_is_send = true;
    }
    h.frame();
    assert!(h.find(Role::Button, "切到同源标签页并重发").is_some());

    // 4) Fuzzer Browser Fetch mode shares the single-pill dropdown and can restore AutoOrigin.
    {
        let rep = h.app.repeaters.get_mut(&rep_id).unwrap();
        rep.mode = RepeaterMode::Fuzzer;
        rep.fuzz.send_mode = floatsuite_app::backend::FuzzerSendMode::BrowserFetch;
    }
    h.frame();
    h.click(Role::Button, "切换 Fuzzer 发包模式");
    h.frame();
    h.click(Role::MenuItem, "自动匹配同源（可命中：Login Page）");
    h.frame();
    assert_eq!(
        h.app.repeaters[&rep_id].browser_target,
        BrowserTargetSelection::AutoOrigin
    );
}

#[test]
fn browser_console_live_devtools_autocomplete_replaces_token_and_supports_keyboard_nav() {
    use floatsuite_core::browser_cdp::{CdpCompletionItem, CdpCompletionKind, CdpTarget};

    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.browser_console.connected = true;
    app.browser_console.cdp_http_url = "http://127.0.0.1:60608".to_owned();
    app.browser_console.targets = vec![CdpTarget {
        id: "tab-1".to_owned(),
        target_type: "page".to_owned(),
        title: "Target App".to_owned(),
        url: "http://10.66.66.2:32780/login".to_owned(),
        ws_debugger_url: "ws://127.0.0.1:60608/devtools/page/tab-1".to_owned(),
    }];
    app.browser_console.selected_target_id = Some("tab-1".to_owned());
    // Seed live V8 runtime completions (simulating CDP Runtime.getProperties results).
    app.browser_console.completion_cache.insert(
        ("tab-1".to_owned(), String::new()),
        vec![
            CdpCompletionItem {
                label: "document".to_owned(),
                kind: CdpCompletionKind::Object,
                detail: "HTMLDocument".to_owned(),
                is_own: true,
            },
            CdpCompletionItem {
                label: "myCustomSign".to_owned(),
                kind: CdpCompletionKind::Function,
                detail: "ƒ()".to_owned(),
                is_own: true,
            },
        ],
    );
    app.browser_console.completion_cache.insert(
        ("tab-1".to_owned(), "document".to_owned()),
        vec![
            CdpCompletionItem {
                label: "querySelector".to_owned(),
                kind: CdpCompletionKind::Function,
                detail: "ƒ()".to_owned(),
                is_own: false,
            },
            CdpCompletionItem {
                label: "querySelectorAll".to_owned(),
                kind: CdpCompletionKind::Function,
                detail: "ƒ()".to_owned(),
                is_own: false,
            },
        ],
    );
    app.open_browser_console_tab();

    let mut h = Harness::with(Setup::new().size(1280, 820), app);
    h.frame();

    // 1) Partial token inside an expression replaces ONLY the active token (preserves `const x = `).
    h.app.browser_console.js_input = "const x = myC".to_owned();
    h.frame();
    assert!(h.find(Role::Button, "补全项 myCustomSign").is_some());
    h.click(Role::Button, "补全项 myCustomSign");
    h.frame();
    assert_eq!(h.app.browser_console.js_input, "const x = myCustomSign");

    // 2) Member chain `document.qu` displays live V8 properties and supports ↑/↓ + Tab + Esc.
    h.app.browser_console.js_input = "document.qu".to_owned();
    h.frame();
    h.click(Role::MultilineTextInput, "Browser Console JS 输入框");
    h.frame();
    assert!(h.find(Role::Button, "补全项 querySelector").is_some());
    assert!(h.find(Role::Button, "补全项 querySelectorAll").is_some());
    h.key(Key::Down);
    h.frame();
    assert_eq!(h.app.browser_console.completion_selected_idx, 1);
    assert!(h.app.browser_console.completion_navigated);
    h.key(Key::Tab);
    h.frame();
    assert_eq!(h.app.browser_console.js_input, "document.querySelectorAll");

    // 3) Esc dismisses the popup until the user edits the input again.
    h.app.browser_console.js_input = "document.qu".to_owned();
    h.frame();
    assert!(h.find(Role::Button, "补全项 querySelector").is_some());
    h.key(Key::Escape);
    h.frame();
    assert!(h.find(Role::Button, "补全项 querySelector").is_none());
}

#[test]
fn browser_xhr_mode_and_ai_workbench_tools_mutate_repeater_console_proxy_and_fuzzer_live() {
    use floatsuite_app::ai_tools::AiWorkbenchCommand;
    use floatsuite_app::state::{RepeaterMode, RepeaterSendMode};

    let dir = tempfile::tempdir().expect("tempdir");
    let app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    let mut h = Harness::with(Setup::new().size(1280, 820), app);
    h.frame();

    // 1) AI `repeater_edit` creates a live Repeater tab, patches headers/body, and switches to Browser XHR.
    let created = h
        .app
        .handle_ai_workbench_command(AiWorkbenchCommand::RepeaterEdit {
            action: "create".to_owned(),
            tab_title: None,
            scheme: Some("http".to_owned()),
            host: Some("10.66.66.2".to_owned()),
            port: Some(32780),
            raw_request: Some(
                "POST /api/check HTTP/1.1\nHost: 10.66.66.2:32780\nCookie: a=1\n\n{\"x\":1}"
                    .to_owned(),
            ),
            set_headers: vec![
                ("Cookie".to_owned(), "JSESSIONID=NEW".to_owned()),
                ("X-Sign".to_owned(), "rs_token".to_owned()),
            ],
            remove_headers: Vec::new(),
            body: Some("{\"x\":2}".to_owned()),
            send_mode: Some("browser_xhr".to_owned()),
            browser_target_id: Some("auto".to_owned()),
            auto_content_length: Some(true),
        })
        .expect("repeater_edit create");
    assert_eq!(created["send_mode"], "browser_xhr");
    let rep_id = created["rep_id"].as_u64().expect("rep_id");
    h.frame();
    assert_eq!(
        h.app.repeaters[&rep_id].send_mode,
        RepeaterSendMode::BrowserConsoleXhr
    );
    assert!(h.app.repeaters[&rep_id].raw_editor.contains("Cookie: JSESSIONID=NEW"));
    assert!(h.app.repeaters[&rep_id].raw_editor.contains("X-Sign: rs_token"));

    // 2) Repeater dropdown exposes the Browser XHR item cleanly.
    h.click(Role::Button, "切换 Repeater 发包通道");
    h.frame();
    assert!(
        h.find(
            Role::MenuItem,
            "✓ 经浏览器 XHR（触发 XMLHttpRequest Hook / 动态参数）"
        )
        .is_some()
    );
    h.key(Key::Escape);
    h.frame();

    // 3) AI `browser_console_configure` updates pre_request_js + js_input and persists `.floatsuite/console.browser`.
    let bc = h
        .app
        .handle_ai_workbench_command(AiWorkbenchCommand::BrowserConsoleConfigure {
            action: "set".to_owned(),
            pre_request_js: Some("req.headers['X-Auto'] = '1'; return req;".to_owned()),
            pre_request_enabled: Some(true),
            js_input: Some("window.__sign()".to_owned()),
            target_id: None,
            open_tab_url: None,
        })
        .expect("browser_console_configure");
    assert_eq!(bc["pre_request_enabled"], true);
    assert_eq!(h.app.browser_console.js_input, "window.__sign()");
    let bc_disk =
        fs::read_to_string(dir.path().join(".floatsuite/console.browser")).expect("read console.browser");
    assert!(bc_disk.contains("pre_request_enabled = true"));
    assert!(bc_disk.contains("X-Auto"));

    // 4) AI `proxy_intercept_control` toggles Intercept cleanly.
    assert!(!h.app.proxy.intercept_enabled);
    let p_on = h
        .app
        .handle_ai_workbench_command(AiWorkbenchCommand::ProxyInterceptControl {
            action: "toggle".to_owned(),
            intercept_enabled: Some(true),
            modified_raw: None,
        })
        .expect("proxy toggle on");
    assert_eq!(p_on["intercept_enabled"], true);
    assert!(h.app.proxy.intercept_enabled);

    // 5) AI `fuzzer_prepare` configures markers, payloads, Browser XHR mode, and switches tab to Fuzzer.
    let fz = h
        .app
        .handle_ai_workbench_command(AiWorkbenchCommand::FuzzerPrepare {
            tab_title: None,
            template: Some(
                "POST /api/check HTTP/1.1\nHost: 10.66.66.2:32780\n\n{\"id\":§1§}".to_owned(),
            ),
            attack_mode: Some("sniper".to_owned()),
            payloads: Some(vec!["1".to_owned(), "2".to_owned(), "3".to_owned()]),
            send_mode: Some("browser_xhr".to_owned()),
            grep_pattern: Some("admin".to_owned()),
            switch_to_fuzz_mode: true,
        })
        .expect("fuzzer_prepare");
    assert_eq!(fz["marker_count"], 1);
    assert_eq!(fz["payload_count"], 3);
    assert_eq!(h.app.repeaters[&rep_id].mode, RepeaterMode::Fuzzer);
    assert_eq!(
        h.app.repeaters[&rep_id].fuzz.send_mode,
        floatsuite_app::backend::FuzzerSendMode::BrowserXhr
    );
    h.frame();
    h.click(Role::Button, "切换 Fuzzer 发包模式");
    h.frame();
    assert!(
        h.find(
            Role::MenuItem,
            "✓ Browser XHR（页面内 XMLHttpRequest + 前置签名脚本）"
        )
        .is_some()
    );
}

#[test]
fn browser_console_tunnel_popover_controls_persistence_and_tunnel_source_filter() {
    let dir = tempfile::tempdir().expect("tempdir");
    let app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    let mut h = Harness::with(Setup::new().size(1280, 820), app);
    h.frame();

    h.app.open_browser_console_tab();
    h.frame();

    // 1) Open the Browser Tunnel popover from the top bar.
    assert!(h.find(Role::Button, "配置与启停 Browser Tunnel 浏览器隧道").is_some());
    h.click(Role::Button, "配置与启停 Browser Tunnel 浏览器隧道");
    h.frame();

    assert!(h.find(Role::Button, "启动 Browser Tunnel").is_some());
    assert!(h.find(Role::Button, "复制 Browser Tunnel 代理地址").is_some());
    assert!(h.find(Role::Button, "复制独立隧道 curl 示例命令").is_some());
    assert!(h.find(Role::Button, "复制主代理请求头触发 curl 示例命令").is_some());

    // 2) Switch transport to XHR, toggle header trigger, and start dedicated tunnel on an
    //    ephemeral loopback port (`127.0.0.1:0`).
    h.app.browser_console_set_tunnel_transport(
        floatsuite_core::browser_cdp::CdpHttpTransport::Xhr,
    );
    h.app.browser_console_set_tunnel_header_trigger(false);
    h.app.browser_console.tunnel_addr_input = "127.0.0.1:0".to_owned();
    h.frame();

    h.click(Role::Button, "启动 Browser Tunnel");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !h.app.browser_console.tunnel_running {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for Browser Tunnel to bind: err={:?}",
            h.app.browser_console.tunnel_last_error
        );
        h.app.poll_backend();
        h.frame();
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert!(h.app.browser_console.tunnel_bound_addr.is_some());

    // Verify settings persisted to `.floatsuite/console.browser`.
    let persisted = h
        .app
        .workspace
        .as_ref()
        .expect("workspace")
        .read_console_browser_config();
    assert_eq!(
        persisted.tunnel_transport,
        floatsuite_core::browser_cdp::CdpHttpTransport::Xhr
    );
    assert!(!persisted.tunnel_header_trigger);
    assert_eq!(persisted.tunnel_addr, "127.0.0.1:0");

    // 3) Push a Tunnel-sourced entry and verify request counter + Tunnel source filter work.
    h.app
        .browser_console_push_entry(floatsuite_app::BrowserConsoleEntry {
            id: 0,
            timestamp_ms: 1_700_000_000_123,
            source: floatsuite_app::BrowserConsoleSource::Tunnel,
            source_label: "隧道 · XHR".to_owned(),
            target_title: "Demo Portal".to_owned(),
            code_or_summary: "GET https://portal.example.test/api/me".to_owned(),
            result_text: "HTTP 200 OK (64 B · 12 ms)".to_owned(),
            value_type: "http".to_owned(),
            console_logs: Vec::new(),
            dialogs: Vec::new(),
            ok: true,
            elapsed_ms: 12,
            detail_text: Some("通道: Browser XHR".to_owned()),
            replay_js: None,
            jump_target: Some(floatsuite_app::BrowserConsoleJumpTarget::History),
        });
    assert_eq!(h.app.browser_console.tunnel_request_count, 1);

    h.app.browser_console.source_filter = Some(floatsuite_app::BrowserConsoleSource::Tunnel);
    h.frame();
    assert_eq!(h.app.browser_console.cached_filtered_indices.len(), 1);

    // 4) Stop the tunnel cleanly.
    h.app.browser_console_stop_tunnel();
    h.frame();
    assert!(!h.app.browser_console.tunnel_running);
}























