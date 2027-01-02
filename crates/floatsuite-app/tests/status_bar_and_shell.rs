use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use cpui::{Key, Shortcut};
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::state::{NoticeTone, SettingsSection};
use floatsuite_app::{CaExportFormat, FloatSuiteApp, TabKind, ThemeMode, build_theme};
use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
use floatsuite_core::storage::NewHistoryEntry;
use floatsuite_proxy::{InterceptDirection, InterceptedRequest};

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
        raw.push(0);
        raw.extend_from_slice(&rgba[y * stride..(y + 1) * stride]);
    }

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
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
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
fn status_bar_proxy_right_click_toggles_proxy_copies_addr_and_opens_views() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    // Bind an ephemeral port so proxy startup never collides with a running local proxy.
    app.proxy.listen_addr_input = "127.0.0.1:0".to_owned();
    app.proxy.sync_proxy_cmd_display();

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        app,
    );

    assert!(!h.app.proxy.running);

    // 1) Right-click `Proxy ...` pill when stopped -> shows `启动代理`, starts proxy cleanly.
    h.secondary_click(Role::Button, "打开 Proxy 状态");
    assert!(h.find(Role::MenuItem, "启动代理").is_some());
    assert!(h.find(Role::MenuItem, "停止代理").is_none());
    assert!(h.find(Role::MenuItem, "开启 Intercept").is_some());
    assert!(h.find(Role::MenuItem, "复制代理地址").is_some());
    assert!(h.find(Role::MenuItem, "复制 HTTPS_PROXY 命令").is_some());
    assert!(h.find(Role::MenuItem, "打开 stream.proxy").is_some());
    assert!(h.find(Role::MenuItem, "代理设置").is_some());

    h.click(Role::MenuItem, "启动代理");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.proxy.running && h.app.proxy.bound_addr.is_some()
    });
    let bound_addr = h
        .app
        .proxy
        .bound_addr
        .clone()
        .expect("bound proxy address");
    let expected_cmd = h.app.proxy.proxy_cmd_display.clone();

    // 2) Copy proxy address via right-click menu populates clipboard.
    h.secondary_click(Role::Button, "打开 Proxy 状态");
    assert!(h.find(Role::MenuItem, "停止代理").is_some());
    let copy_addr_out = h.click(Role::MenuItem, "复制代理地址");
    assert_eq!(copy_addr_out.clipboard.as_deref(), Some(bound_addr.as_str()));

    // 3) Copy HTTPS_PROXY command populates clipboard.
    h.secondary_click(Role::Button, "打开 Proxy 状态");
    let copy_cmd_out = h.click(Role::MenuItem, "复制 HTTPS_PROXY 命令");
    assert_eq!(copy_cmd_out.clipboard.as_deref(), Some(expected_cmd.as_str()));

    // 4) Open proxy settings from menu switches to Settings -> Proxy.
    h.secondary_click(Role::Button, "打开 Proxy 状态");
    h.click(Role::MenuItem, "代理设置");
    assert_eq!(h.app.settings_section, SettingsSection::Proxy);
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::Settings)
    );

    // 5) Open stream.proxy from menu activates Proxy tab.
    h.secondary_click(Role::Button, "打开 Proxy 状态");
    h.click(Role::MenuItem, "打开 stream.proxy");
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::Proxy)
    );

    // 6) Stop proxy via right-click menu stops listener cleanly.
    h.secondary_click(Role::Button, "打开 Proxy 状态");
    h.click(Role::MenuItem, "停止代理");
    h.frame();
    assert!(!h.app.proxy.running);
}

#[test]
fn status_bar_intercept_ca_history_and_right_buttons_context_menus_work() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // 1) Intercept right-click toggles intercept & disables `全部放行` when queue is empty.
    assert!(!h.app.proxy.intercept_enabled);
    h.secondary_click(Role::Button, "切换拦截状态");
    assert!(h.find(Role::MenuItem, "开启拦截").is_some());
    assert!(h.find(Role::MenuItem, "全部放行").is_some());
    assert!(h.find(Role::MenuItem, "打开 stream.proxy").is_some());
    h.click(Role::MenuItem, "开启拦截");
    assert!(h.app.proxy.intercept_enabled);

    // Seed a queued intercept item and forward all via right-click menu.
    h.app.proxy.queue.push(InterceptedRequest {
        id: 77,
        direction: InterceptDirection::Request,
        received_at_ms: 1_700_000_000_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "example.test".to_owned(),
            port: 443,
        },
        head_text: "GET /ping HTTP/1.1\nHost: example.test".to_owned(),
        body: RequestBody::Utf8(String::new()),
        was_chunked: false,
        original_wire: b"GET /ping HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec(),
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.frame();
    h.secondary_click(Role::Button, "切换拦截状态");
    h.click(Role::MenuItem, "全部放行");
    assert!(h.app.proxy.queue.is_empty());

    h.secondary_click(Role::Button, "切换拦截状态");
    h.click(Role::MenuItem, "关闭拦截");
    assert!(!h.app.proxy.intercept_enabled);

    // 2) CA 证书 right-click menu exposes PEM & DER export options.
    h.secondary_click(Role::Button, "导出 CA 证书");
    assert!(h.find(Role::MenuItem, "导出 PEM 证书").is_some());
    assert!(h.find(Role::MenuItem, "导出 DER 证书").is_some());
    h.click(Role::MenuItem, "导出 DER 证书");
    assert_eq!(h.app.pending_ca_export_format, Some(CaExportFormat::Der));
    h.key(Key::Escape);

    // 3) `{N} 条` history button right-click opens history.flow & refreshes history.
    let store = h.app.backend.history_store().expect("history store");
    store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_001_000,
            scheme: "https".to_owned(),
            host: "api.example.test".to_owned(),
            port: 443,
            method: "GET".to_owned(),
            path: "/v1/health".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "application/json".to_owned(),
            duration_ms: 12,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: b"GET /v1/health HTTP/1.1\r\nHost: api.example.test\r\n\r\n".to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            response_content_encoding: None,
        })
        .expect("insert history row");
    h.secondary_click(Role::Button, "历史流量统计");
    assert!(h.find(Role::MenuItem, "打开 history.flow").is_some());
    assert!(h.find(Role::MenuItem, "刷新历史").is_some());
    h.click(Role::MenuItem, "刷新历史");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.app.history.total_count == 1 && h.app.history.rows.len() == 1
    });

    // 4) Bottom-right `终端` right-click creates a new bottom terminal tab.
    assert_eq!(h.app.bottom_terminals.len(), 0);
    h.secondary_click(Role::Button, "切换底部终端");
    h.click(Role::MenuItem, "新建终端标签页");
    assert!(h.app.bottom_terminal_open);
    assert_eq!(h.app.bottom_terminals.len(), 1);

    // 5) Bottom-right `AI 助手` right-click opens AI settings.
    h.secondary_click(Role::Button, "切换 AI 面板");
    h.click(Role::MenuItem, "打开 AI 设置");
    assert_eq!(h.app.settings_section, SettingsSection::Ai);
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::Settings)
    );

    // 6) Bottom-right `设置` right-click jumps directly to Workbench settings.
    // (Disambiguate from the newly opened top tab button also named "设置" by picking the footer y.)
    let settings_footer_pt = h
        .all(Role::Button)
        .into_iter()
        .filter(|el| el.name() == Some("设置"))
        .max_by(|a, b| a.rect().y.total_cmp(&b.rect().y))
        .expect("status bar settings button")
        .center();
    h.secondary_click_at(settings_footer_pt);
    h.click(Role::MenuItem, "工作台与快捷键");
    assert_eq!(h.app.settings_section, SettingsSection::Workbench);

    // 7) Bottom-right `通知` right-click marks all read & clears notifications.
    h.app.push_notice_item(
        None,
        None,
        None,
        "测试".to_owned(),
        "测试通知".to_owned(),
        "状态栏右键菜单验证".to_owned(),
        NoticeTone::Info,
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
    h.secondary_click(Role::Button, "通知中心");
    h.click(Role::MenuItem, "全部标为已读");
    assert_eq!(h.app.notices.unread_count(), 0);
    assert_eq!(h.app.notices.items.len(), 1);

    h.secondary_click(Role::Button, "通知中心");
    h.click(Role::MenuItem, "清空通知");
    assert!(h.app.notices.items.is_empty());
}

#[test]
fn mod_enter_in_focused_ai_input_never_triggers_send_repeater() {
    let hit_count = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http server");
    let addr = listener.local_addr().expect("mock server addr");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");

    let stop = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hit_count);
    let stop_bg = Arc::clone(&stop);
    let server = thread::spawn(move || {
        while stop_bg.load(Ordering::Relaxed) == 0 {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let repeater_dir = dir.path().join(".floatsuite").join("requests");
    fs::create_dir_all(&repeater_dir).expect("create repeater dir");
    fs::write(
        repeater_dir.join("danger.http"),
        format!(
            "# @target http://127.0.0.1:{}\n# @auto-content-length true\nPOST /v1/delete-all HTTP/1.1\nHost: 127.0.0.1:{}\n\n",
            addr.port(),
            addr.port()
        ),
    )
    .expect("write danger.http");

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // Open the Repeater tab and make it active.
    h.click(Role::TreeItem, "danger.http");
    let rep_id = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .and_then(|t| match t.kind {
            TabKind::Repeater(rid) => Some(rid),
            _ => None,
        })
        .expect("active repeater tab");

    // Open the AI assistant panel and focus the AI composer.
    h.click(Role::Button, "切换 AI 面板");
    h.click(Role::MultilineTextInput, "AI 输入框");
    assert!(h.app.ai.input_focused, "AI input must be focused");

    // Press Mod+Enter while AI composer is focused -> must NOT fire SendRepeater!
    let mod_enter = Shortcut::parse("mod-enter").expect("parse mod-enter");
    h.shortcut(mod_enter);
    h.app.poll_backend();
    h.frame();
    thread::sleep(Duration::from_millis(80));
    h.app.poll_backend();
    h.frame();

    // Also verify `ai.input` text is accepted while `Mod+Enter` in focused AI input
    // never fires `Cmd::SendRepeater`.
    assert!(
        !h.app.repeaters[&rep_id].sending,
        "Mod+Enter in focused AI input must not start Repeater send"
    );
    assert_eq!(
        hit_count.load(Ordering::SeqCst),
        0,
        "Mod+Enter in focused AI input must send 0 HTTP requests to Repeater target"
    );

    // Now clear focus from the AI composer (click non-focusable Repeater pane header) and
    // press Mod+Enter -> `Cmd::SendRepeater` is re-enabled and fires the HTTP request normally.
    let target_scheme_rect = h.get(Role::ComboBox, "目标 Scheme").rect();
    h.click_at((target_scheme_rect.x - 4.0, target_scheme_rect.y + 4.0));
    assert!(!h.app.ai.input_focused);
    h.shortcut(mod_enter);
    pump_until(&mut h, Duration::from_secs(5), |_| {
        hit_count.load(Ordering::SeqCst) == 1
    });

    stop.store(1, Ordering::Relaxed);
    let _ = server.join();
}

#[test]
fn status_bar_pills_do_not_clip_and_breadcrumb_updates_for_open_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("src");
    fs::create_dir_all(&src_dir).expect("create src dir");
    fs::write(src_dir.join("main.rs"), "fn main() {}\n").expect("write main.rs");

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    h.app.proxy.intercept_enabled = true;
    h.app.status_message = None;
    h.app.open_path(src_dir.join("main.rs"));
    h.click(Role::Button, "切换底部终端");
    h.click(Role::Button, "切换 AI 面板");
    h.frame();

    // Every status bar button fits cleanly inside the 26px footer (height <= 22.5px, bottom <= 800).
    for label in [
        "打开 Proxy 状态",
        "切换拦截状态",
        "导出 CA 证书",
        "历史流量统计",
        "切换底部终端",
        "切换 AI 面板",
        "设置",
    ] {
        let rect = h.get(Role::Button, label).rect();
        assert!(
            rect.h <= 22.5,
            "status bar button {label:?} height {} exceeds 22px pill budget",
            rect.h
        );
        assert!(
            rect.y >= 774.0 && rect.y + rect.h <= 800.0,
            "status bar button {label:?} rect {rect:?} clips outside 26px footer"
        );
    }

    // Breadcrumb displays workspace root + relative path.
    let expected_suffix = "  ›  src  ›  main.rs";
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name().is_some_and(|n| n.ends_with(expected_suffix))),
        "expected status bar breadcrumb ending with {expected_suffix:?}"
    );
}

#[test]
#[ignore]
fn capture_status_bar_proxy_menu_screenshot() {
    let out_path = std::path::PathBuf::from(
        std::env::var("FLOATSUITE_STATUS_BAR_SCREENSHOT")
            .expect("FLOATSUITE_STATUS_BAR_SCREENSHOT env var"),
    );
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).expect("create screenshot parent dir");
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let repeater_dir = dir.path().join(".floatsuite").join("requests");
    fs::create_dir_all(&repeater_dir).expect("create repeater dir");
    fs::write(
        repeater_dir.join("login.http"),
        "# @target https://api.example.com:443\n# @auto-content-length true\nPOST /v1/auth/login HTTP/1.1\nHost: api.example.com\nContent-Type: application/json\n\n{\"email\":\"alice@example.com\"}\n",
    )
    .expect("write login.http");

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    h.app.proxy.running = true;
    h.app.proxy.bound_addr = Some("127.0.0.1:8080".to_owned());
    h.app.proxy.intercept_enabled = true;
    h.app.proxy.sync_proxy_cmd_display();
    h.app.history.total_count = 42;
    h.app.status_message = None;
    h.click(Role::TreeItem, "login.http");
    h.click(Role::Button, "切换底部终端");
    h.click(Role::Button, "切换 AI 面板");
    h.frame();

    // Open the right-click context menu on the bottom status bar `Proxy` pill.
    h.secondary_click(Role::Button, "打开 Proxy 状态");
    h.frame();
    assert!(h.find(Role::MenuItem, "停止代理").is_some());

    save_harness_png(&h, &out_path);
}

#[test]
fn esc_z_order_and_notice_backdrop_prevent_leaking_to_lower_layers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sample_path = dir.path().join("sample.txt");
    fs::write(&sample_path, "alpha\nbeta\ngamma\n").expect("write sample.txt");

    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // Close any default startup tabs so the Welcome view renders, and verify single-click hint.
    h.app.tabs.clear();
    h.app.active_tab_id = None;
    h.frame();
    assert!(
        h.find(Role::Label, "单击侧栏文件").is_some(),
        "Welcome view must say 单击侧栏文件"
    );
    assert!(h.find(Role::Label, "双击侧栏文件").is_none());

    // Open a file and its Find Bar, then open Notice Center -> Esc closes ONLY Notice Center.
    h.app.open_path(sample_path);
    h.frame();
    let fid = *h.app.files.keys().next().expect("file id");
    h.app.files.get_mut(&fid).unwrap().find.open = true;
    h.app.notices.panel_open = true;
    h.frame();

    h.key(Key::Escape);
    h.frame();
    assert!(!h.app.notices.panel_open, "Esc must close Notice Center");
    assert!(
        h.app.files[&fid].find.open,
        "Esc closing Notice Center must NOT leak to Find Bar underneath"
    );

    // Clicking outside Notice Center panel closes it via transparent backdrop.
    h.app.notices.panel_open = true;
    h.frame();
    h.click_at((300.0, 200.0));
    h.frame();
    assert!(
        !h.app.notices.panel_open,
        "clicking outside Notice Center must dismiss panel"
    );

    // Open Quick Open while Find Bar is open -> Esc closes ONLY Quick Open.
    h.app.open_quick_open();
    h.frame();
    assert!(h.app.quick_open.open);
    h.key(Key::Escape);
    h.frame();
    assert!(!h.app.quick_open.open, "Esc must close Quick Open");
    assert!(
        h.app.files[&fid].find.open,
        "Esc closing Quick Open must NOT leak to Find Bar underneath"
    );
}

#[test]
fn rename_tab_esc_clears_state_long_tab_truncates_and_proxy_action_works_without_selection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let long_name = "extremely_long_enterprise_controller_service_handler_name_for_truncation.rs";
    let long_path = dir.path().join(long_name);
    fs::write(&long_path, "fn main() {}\n").expect("write long file");

    let mut h = Harness::with(
        Setup::new()
            .size(1024, 768)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(long_path);
    h.frame();

    // Long tab label button is capped within max_w(180).
    let tab_rect = h.get(Role::Button, long_name).rect();
    assert!(
        tab_rect.w <= 182.0,
        "long main tab button width {} should be capped around 180px",
        tab_rect.w
    );

    // Double-click tab to open rename_tab_modal, then Esc -> clears rename_tab_id cleanly.
    h.double_click(Role::Button, long_name);
    h.frame();
    assert!(h.app.rename_tab_id.is_some());
    h.key(Key::Escape);
    h.frame();
    assert!(
        h.app.rename_tab_id.is_none(),
        "Esc dismissing rename_tab_modal must clear rename_tab_id so WebView is never stuck hidden"
    );

    // Proxy Action dropdown works even when selected_id is None, and toolbar buttons stay in bounds
    // in a narrow center pane (sidebar + AI panel both visible).
    h.app.open_proxy_tab();
    h.app.ai_panel_visible = true;
    h.app.proxy.queue.push(InterceptedRequest {
        id: 88,
        direction: InterceptDirection::Request,
        received_at_ms: 1_700_000_000_000,
        target: TargetEndpoint {
            scheme: "https".to_owned(),
            host: "narrow.test".to_owned(),
            port: 443,
        },
        head_text: "GET /narrow HTTP/1.1\nHost: narrow.test".to_owned(),
        body: RequestBody::Utf8(String::new()),
        was_chunked: false,
        original_wire: b"GET /narrow HTTP/1.1\r\nHost: narrow.test\r\n\r\n".to_vec(),
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });
    h.app.proxy.selected_id = None;
    h.frame();

    let toggle_btn = h.get(Role::Button, "启动代理").rect();
    assert!(
        toggle_btn.x + toggle_btn.w <= 1024.0,
        "Proxy start/stop button must not clip past narrow center pane: {toggle_btn:?}"
    );

    h.click(Role::Button, "Proxy Action 菜单");
    h.frame();
    assert!(
        h.find(Role::MenuItem, "Forward All").is_some(),
        "Action dropdown must still offer Forward All when selected_id is None"
    );
    h.click(Role::MenuItem, "Forward All");
    h.frame();
    assert!(h.app.proxy.queue.is_empty());
}

#[test]
fn enriched_status_bar_browser_codec_repeater_plugins_and_rules_fit_and_work() {
    use floatsuite_app::views::quick_codec::{QuickCodecDir, QuickCodecMode};

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // Activate an upstream proxy rule so the smart rules badge appears on the left.
    h.app
        .proxy
        .rules
        .upstream_proxies
        .push(floatsuite_core::proxy_rules::UpstreamProxyRule {
            enabled: true,
            destination_host: "*".to_owned(),
            kind: floatsuite_core::proxy_rules::UpstreamProxyKind::Http,
            proxy_host: "127.0.0.1".to_owned(),
            proxy_port: 7890,
            username: String::new(),
            password: String::new(),
        });
    h.frame();

    // Every new and existing status bar pill fits cleanly inside the 26px footer.
    for aria in [
        "打开 Proxy 状态",
        "切换拦截状态",
        "Browser Console 状态",
        "活跃代理规则状态",
        "快捷编解码工具",
        "快捷新建 Repeater",
        "插件状态",
        "导出 CA 证书",
        "历史流量统计",
        "切换主题",
        "切换底部终端",
        "切换 AI 面板",
        "设置",
        "通知中心",
    ] {
        let rect = h.get(Role::Button, aria).rect();
        assert!(
            rect.h <= 22.5,
            "status bar button {aria:?} height {} exceeds 22px pill budget",
            rect.h
        );
        assert!(
            rect.y >= 774.0 && rect.y + rect.h <= 800.0 && rect.x >= 0.0 && rect.x + rect.w <= 1280.0,
            "status bar button {aria:?} rect {rect:?} clips outside 1280x800 footer"
        );
    }

    // 1) Click Browser Console status pill -> opens console.browser tab.
    h.click(Role::Button, "Browser Console 状态");
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::BrowserConsole)
    );

    // Right-click Browser Console pill -> switch tunnel transport live.
    assert_eq!(
        h.app.browser_console.tunnel_transport,
        floatsuite_core::browser_cdp::CdpHttpTransport::Fetch
    );
    h.secondary_click(Role::Button, "Browser Console 状态");
    h.frame();
    assert!(h.find(Role::MenuItem, "隧道引擎切换为 XHR").is_some());
    h.click(Role::MenuItem, "隧道引擎切换为 XHR");
    h.frame();
    assert_eq!(
        h.app.browser_console.tunnel_transport,
        floatsuite_core::browser_cdp::CdpHttpTransport::Xhr
    );

    // 2) Click Quick New Repeater -> opens a new Repeater tab.
    let rep_before = h.app.repeaters.len();
    h.click(Role::Button, "快捷新建 Repeater");
    h.frame();
    assert_eq!(h.app.repeaters.len(), rep_before + 1);

    // 3) Click Plugins status pill -> opens Plugins tab.
    h.click(Role::Button, "插件状态");
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::Plugins)
    );

    // 4) Click Quick Codec popover -> Base64 encode/decode & copy button work live.
    h.app.quick_codec.mode = QuickCodecMode::Base64;
    h.app.quick_codec.dir = QuickCodecDir::Decode;
    h.app.quick_codec.input = "RmxvYXRTdWl0ZQ==".to_owned();
    h.click(Role::Button, "快捷编解码工具");
    h.frame();
    assert!(h.find(Role::Button, "复制编解码结果").is_some());
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name() == Some("FloatSuite")),
        "Quick Codec popover should live-decode Base64 into FloatSuite"
    );
    h.click(Role::Button, "清空编解码输入");
    h.frame();
    assert!(h.app.quick_codec.input.is_empty());
}

#[test]
fn status_bar_responsive_breakpoints_fit_at_800_960_1120_1150_1220_and_dots_are_clickable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("src");
    fs::create_dir_all(&src_dir).expect("create src dir");
    let ts_path = src_dir.join("service.ts");
    fs::write(&ts_path, "export const value: number = 42;\n").expect("write service.ts");

    let base_aria = [
        "打开 Proxy 状态",
        "切换拦截状态",
        "Browser Console 状态",
        "快捷编解码工具",
        "快捷新建 Repeater",
        "插件状态",
        "导出 CA 证书",
        "历史流量统计",
        "切换主题",
        "切换底部终端",
        "切换 AI 面板",
        "设置",
        "通知中心",
    ];

    for (w, h_px, expect_rules_badge, expect_secondary_metrics) in [
        (800u32, 600u32, false, false),
        (960u32, 700u32, false, false),
        (1120u32, 720u32, true, false),
        (1150u32, 720u32, true, false),
        (1220u32, 760u32, true, true),
    ] {
        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
        app.proxy.running = true;
        app.proxy.bound_addr = Some("127.0.0.1:8080".to_owned());
        app.proxy.intercept_enabled = true;
        app.proxy.rules.upstream_proxies.push(
            floatsuite_core::proxy_rules::UpstreamProxyRule {
                enabled: true,
                destination_host: "*".to_owned(),
                kind: floatsuite_core::proxy_rules::UpstreamProxyKind::Http,
                proxy_host: "127.0.0.1".to_owned(),
                proxy_port: 7890,
                username: String::new(),
                password: String::new(),
            },
        );
        app.browser_console.connected = true;
        app.browser_console.tunnel_running = true;
        app.browser_console.tunnel_bound_addr = Some("127.0.0.1:8081".to_owned());
        app.history.total_count = 128;
        app.status_message = None;
        app.open_path(ts_path.clone());
        app.push_notice_item(
            None,
            None,
            None,
            "审计".to_owned(),
            "测试通知".to_owned(),
            "窄屏状态栏检查".to_owned(),
            NoticeTone::Warning,
            None,
            None,
            Vec::new(),
            None,
            false,
            None,
            true,
        );

        let mut harness = Harness::with(
            Setup::new()
                .size(w, h_px)
                .theme(build_theme(ThemeMode::Light)),
            app,
        );
        harness.frame();

        assert_eq!(
            harness.find(Role::Button, "活跃代理规则状态").is_some(),
            expect_rules_badge,
            "rules badge visibility mismatch at {w}x{h_px}"
        );
        assert_eq!(
            harness.find(Role::Label, "UTF-8").is_some(),
            expect_secondary_metrics,
            "secondary editor metrics visibility mismatch at {w}x{h_px}"
        );

        let footer_top = (h_px as f32) - 26.0;
        let max_x = w as f32;
        for aria in base_aria {
            let rect = harness.get(Role::Button, aria).rect();
            assert!(
                rect.h <= 22.5,
                "at {w}x{h_px}, button {aria:?} height {} exceeds 22px pill budget",
                rect.h
            );
            assert!(
                rect.x >= 0.0
                    && rect.x + rect.w <= max_x
                    && rect.y >= footer_top
                    && rect.y + rect.h <= h_px as f32,
                "at {w}x{h_px}, button {aria:?} rect {rect:?} clips outside footer"
            );
        }
        if expect_rules_badge {
            let rect = harness.get(Role::Button, "活跃代理规则状态").rect();
            assert!(
                rect.x >= 0.0 && rect.x + rect.w <= max_x,
                "at {w}x{h_px}, rules badge {rect:?} clips outside footer"
            );
        }
    }

    // Verify clicking directly on the status dots (left of inner button text) triggers each pill.
    let mut h = Harness::with(
        Setup::new()
            .size(1280, 800)
            .theme(build_theme(ThemeMode::Light)),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.frame();

    // 1) Click Intercept dot -> toggles intercept_enabled ON.
    assert!(!h.app.proxy.intercept_enabled);
    let intercept_rect = h.get(Role::Button, "切换拦截状态").rect();
    h.click_at((intercept_rect.x - 4.0, intercept_rect.y + intercept_rect.h * 0.5));
    h.frame();
    assert!(
        h.app.proxy.intercept_enabled,
        "clicking the status dot on Intercept pill must toggle intercept"
    );

    // 2) Click Browser dot -> opens BrowserConsole tab.
    let browser_rect = h.get(Role::Button, "Browser Console 状态").rect();
    h.click_at((browser_rect.x - 4.0, browser_rect.y + browser_rect.h * 0.5));
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::BrowserConsole),
        "clicking the status dot on Browser pill must open console.browser"
    );

    // 3) Click Proxy dot -> opens Proxy tab; right-clicking Proxy dot also opens context menu.
    let proxy_rect = h.get(Role::Button, "打开 Proxy 状态").rect();
    h.click_at((proxy_rect.x - 4.0, proxy_rect.y + proxy_rect.h * 0.5));
    h.frame();
    assert!(
        h.app
            .active_tab_id
            .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::Proxy),
        "clicking the status dot on Proxy pill must open stream.proxy"
    );
    h.secondary_click_at((proxy_rect.x - 4.0, proxy_rect.y + proxy_rect.h * 0.5));
    h.frame();
    assert!(
        h.find(Role::MenuItem, "启动代理").is_some(),
        "right-clicking the status dot on Proxy pill must open Proxy context menu"
    );
}

#[test]
fn browser_console_narrow_topbar_disconnected_enter_and_split_overlay_focus_gating() {
    use floatsuite_app::state::BrowserConsoleLayoutMode;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.proxy.listen_addr_input = "127.0.0.1:9090".to_owned();
    app.browser_console.tunnel_addr_input = "127.0.0.1:9191".to_owned();
    app.open_browser_console_tab();

    let mut h = Harness::with(
        Setup::new()
            .size(900, 680)
            .theme(build_theme(ThemeMode::Light)),
        app,
    );
    h.app.sidebar_visible = true;
    h.app.ai_panel_visible = true;
    h.advance(Duration::from_millis(260));

    // 1) In narrow center pane (~340px), Tunnel button and layout segmented wrap instead of clipping.
    let ai_splitter = h.get(Role::Splitter, "AI 面板宽度分隔条").rect();
    let tunnel_btn = h
        .get(Role::Button, "配置与启停 Browser Tunnel 浏览器隧道")
        .rect();
    assert!(
        tunnel_btn.x + tunnel_btn.w <= ai_splitter.x + 1.0,
        "Browser Tunnel button {tunnel_btn:?} clipped past narrow center pane (ai_splitter.x={})",
        ai_splitter.x
    );

    // 2) Tunnel popover interpolates custom main proxy port (:9090) rather than hardcoded :8080.
    h.click(Role::Button, "配置与启停 Browser Tunnel 浏览器隧道");
    h.frame();
    assert!(
        h.find(Role::CheckBox, "同时允许主代理 :9090 按头触发（可选）")
            .is_some(),
        "Tunnel popover should interpolate custom main proxy port :9090"
    );
    h.key(Key::Escape);
    h.frame();

    // 3) Disconnected Console mode Enter preserves user code instead of wiping it.
    h.app.ai_panel_visible = false;
    h.advance(Duration::from_millis(260));
    h.app.browser_console.js_input = "window.__importantSign()".to_owned();
    h.click(Role::MultilineTextInput, "Browser Console JS 输入框");
    h.frame();
    let prompt_input_rect = h
        .find(Role::MultilineTextInput, "Browser Console JS 输入框")
        .expect("console prompt textarea")
        .rect();
    let prompt_chevron_rect = h
        .all(Role::Label)
        .into_iter()
        .filter(|el| el.name() == Some("›"))
        .map(|el| el.rect())
        .min_by(|a, b| {
            (a.y - prompt_input_rect.y)
                .abs()
                .total_cmp(&(b.y - prompt_input_rect.y).abs())
        })
        .expect("inline console prompt chevron `›`");
    assert!(
        (prompt_chevron_rect.y - prompt_input_rect.y).abs() <= 1.0,
        "inline console prompt `›` ({prompt_chevron_rect:?}) must align vertically with unframed JS input ({prompt_input_rect:?})"
    );
    h.key(Key::Enter);
    h.frame();
    assert_eq!(
        h.app.browser_console.js_input, "window.__importantSign()",
        "disconnected Enter must NOT wipe user input"
    );
    assert!(h.app.browser_console.last_error.is_some());

    // `clear()` still clears input cleanly even while disconnected.
    h.app.browser_console.js_input = "clear()".to_owned();
    h.frame();
    h.key(Key::Enter);
    h.frame();
    assert!(h.app.browser_console.js_input.is_empty());

    // 4) Split mode completion overlay: hidden when unfocused, visible when focused,
    //    commits on candidate click, and dismisses when focus leaves the editor.
    h.app.browser_console.layout_mode = BrowserConsoleLayoutMode::Split;
    h.app.browser_console.js_input = "doc".to_owned();
    h.app.browser_console.script_editor.cursor = 3;
    h.app.browser_console.script_editor.anchor = 3;
    h.app.browser_console.focus_js_input = false;
    h.click(Role::TextInput, "CDP 调试端点 URL");
    h.frame();
    assert!(
        h.find(Role::Button, "补全项 document").is_none(),
        "Split completion overlay must NOT show when editor is unfocused"
    );

    // Focus the Split JS editor -> overlay appears; click candidate -> commits `document`!
    h.app.browser_console.focus_js_input = true;
    h.frame();
    assert!(
        h.find(Role::Button, "补全项 document").is_some(),
        "Split completion overlay should appear when editor is focused"
    );
    h.click(Role::Button, "补全项 document");
    h.frame();
    assert_eq!(
        h.app.browser_console.js_input, "document",
        "clicking candidate in Split completion overlay must commit cleanly"
    );

    // Trigger overlay again, then click outside (CDP URL input) -> overlay immediately hides.
    h.app.browser_console.js_input = "doc".to_owned();
    h.app.browser_console.script_editor.cursor = 3;
    h.app.browser_console.script_editor.anchor = 3;
    h.app.browser_console.focus_js_input = true;
    h.frame();
    assert!(h.find(Role::Button, "补全项 document").is_some());
    h.click(Role::TextInput, "CDP 调试端点 URL");
    h.frame();
    assert!(
        h.find(Role::Button, "补全项 document").is_none(),
        "Split completion overlay must hide when focus moves to URL input"
    );
}
