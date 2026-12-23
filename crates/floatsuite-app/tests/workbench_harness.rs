use std::fs;

use cpui::{Key, Shortcut};
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::FloatSuiteApp;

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
    assert!(h.find(Role::Heading, "Repeater: login.http").is_some());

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
