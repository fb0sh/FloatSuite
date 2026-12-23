use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpui::{Key, Shortcut};
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::{FloatSuiteApp, TabKind};
use floatsuite_core::storage::NewHistoryEntry;

#[test]
fn welcome_screen_shows_when_no_workspace_open() {
    let h = Harness::new(FloatSuiteApp::new_headless_for_test(None));
    assert!(h.find(Role::Button, "打开文件夹").is_some());
}

#[test]
fn sidebar_opens_http_and_text_files_toggles_collapse_and_bottom_terminal() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let repeater_dir = dir.path().join("repeater");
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

    // 1) Click notes.md in tree -> opens File tab, edit & Save (mod-s) writes to disk
    assert!(h.find(Role::TreeItem, "notes.md").is_some());
    h.click(Role::TreeItem, "notes.md");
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
    assert!(h.find(Role::MultilineTextInput, "Repeater 请求报文").is_some());

    // 2) Click Toggle Sidebar button -> sidebar hides; click again -> shows
    h.click(Role::Button, "折叠侧栏");
    assert!(h.find(Role::TreeItem, "notes.md").is_none());
    h.click(Role::Button, "展开侧栏");
    assert!(h.find(Role::TreeItem, "notes.md").is_some());

    // 3) Click Bottom Terminal toggle -> terminal canvas appears
    assert!(h.find(Role::Document, "终端画布").is_none());
    h.click(Role::Button, "切换底部终端");
    assert!(h.find(Role::Document, "终端画布").is_some());
    // Toggle off via mod-` shortcut
    h.shortcut(Shortcut::parse("mod-`").expect("parse mod-`"));
    assert!(h.find(Role::Document, "终端画布").is_none());

    // 4) Switch Sidebar to Modules mode -> Proxy/History entries visible
    h.click(Role::Button, "功能模块模式");
    assert!(h.find(Role::Button, "Proxy 模块").is_some());
    assert!(h.find(Role::Button, "History 模块").is_some());
}

#[test]
fn terminal_tab_keeps_focus_and_settings_listen_addr_saves_on_submit() {
    let dir = tempfile::tempdir().expect("create temp workspace");
    let config_path = dir.path().join(".floatsuite/config.toml");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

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

    // Typing listen_addr in Settings popover must not flush config.toml until submit/blur.
    let initial_cfg = fs::read_to_string(&config_path).expect("read initial config.toml");
    assert!(initial_cfg.contains("127.0.0.1:8080"));
    h.click(Role::Button, "设置");
    h.click(Role::TextInput, "默认监听地址");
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
    h.click(Role::Switch, "隐藏静态资源");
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
    h.click(Role::Button, "发送到 Repeater");
    let repeater_dir = dir.path().join("repeater");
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
    h.click(Role::Button, "History");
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
    assert!(h.find(Role::Button, "Proxy •1").is_some());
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
    assert!(h.find(Role::Button, "Proxy •1").is_none());
    assert!(h.find(Role::Label, "队列: 0").is_some());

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
    let repeater_dir = dir.path().join("repeater");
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
        "Repeater 请求报文",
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

    let repeater_dir = dir.path().join("repeater");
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

    // 1) Unreadable/non-UTF-8 file shows danger alert banner and omits editable textarea.
    h.click(Role::TreeItem, "raw.bin");
    assert!(h.find(Role::MultilineTextInput, "文件内容 raw.bin").is_none());
    assert!(
        h.all(Role::Alert)
            .iter()
            .any(|el| el.name().is_some_and(|n| n.contains("无法读取文件")))
    );
    let file_state = h.app.files.values().next().expect("file tab state");
    assert!(file_state.load_failed);
    assert!(
        file_state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("读取文件失败"))
    );
    h.shortcut(Shortcut::command('s'));
    assert_eq!(fs::read(&bin_path).expect("read raw.bin"), original);

    // 2) Repeater refuses to send when port input is invalid ("abc").
    h.click(Role::TreeItem, "bad-port.http");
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
