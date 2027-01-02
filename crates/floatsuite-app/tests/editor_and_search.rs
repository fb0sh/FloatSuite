use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cpui::{Key, Shortcut};
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::actions::Cmd;
use floatsuite_app::state::{SidebarMode, TabKind, ThemeMode};
use floatsuite_app::{FloatSuiteApp, build_theme};
use floatsuite_core::storage::{HistoryStore, NewHistoryEntry};

fn active_file_id(app: &FloatSuiteApp) -> u64 {
    match app
        .active_tab_id
        .and_then(|id| app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected active File tab, got {other:?}"),
    }
}

fn replace_in_file_shortcut() -> Shortcut {
    if cfg!(target_os = "macos") {
        Shortcut::parse("alt-cmd-f").expect("alt-cmd-f")
    } else {
        Shortcut::parse("ctrl-h").expect("ctrl-h")
    }
}

fn wait_for_global_search(h: &mut Harness<FloatSuiteApp>) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        h.app.poll_backend();
        h.frame();
        if !h.app.global_search.running && h.app.global_search.debounce_deadline.is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!(
        "global search did not finish in time (running={}, deadline={:?})",
        h.app.global_search.running, h.app.global_search.debounce_deadline
    );
}

// ---------------------------------------------------------------------------
// 1. In-File Find & Replace + Atomic Undo
// ---------------------------------------------------------------------------

#[test]
fn in_file_find_and_replace_workflow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("demo.rs");
    let original = "let alpha = 1;\nlet Alpha = 2;\nlet alpha_1 = 3;\nlet alpha = 4;\n";
    fs::write(&path, original).expect("write demo.rs");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(path.clone());
    h.frame();
    let fid = active_file_id(&h.app);

    // Put caret inside `"alpha"` on line 1 (byte 5) and press Mod+F -> smart-seeds `"alpha"`.
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.anchor = 5;
        f.cursor = 5;
    }
    h.click(Role::MultilineTextInput, "文件内容 demo.rs");
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.anchor = 5;
        f.cursor = 5;
    }
    h.shortcut(Shortcut::parse("mod-f").expect("mod-f"));
    h.frame();

    assert!(h.find(Role::TextInput, "文件内查找").is_some());
    {
        let f = h.app.files.get(&fid).unwrap();
        assert!(f.find.open);
        assert_eq!(f.find.query, "alpha");
        assert_eq!(f.find.matches.len(), 4);
        assert_eq!(f.find.current, Some(0));
    }
    assert!(h.find(Role::Label, "1/4").is_some());

    // Enter cycles forward, Shift+Enter cycles backward, updating caret & selection.
    h.key(Key::Enter);
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().find.current, Some(1));
    assert!(h.find(Role::Label, "2/4").is_some());
    {
        let f = h.app.files.get(&fid).unwrap();
        let (s, e) = (f.anchor.min(f.cursor), f.anchor.max(f.cursor));
        assert_eq!(&f.content[s..e], "Alpha");
    }

    h.shortcut(Shortcut::parse("shift-enter").expect("shift-enter"));
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().find.current, Some(0));
    assert!(h.find(Role::Label, "1/4").is_some());

    // Toggle Aa (case sensitive) -> 3 matches (`alpha`, `alpha_1`, `alpha`).
    h.click(Role::Button, "区分大小写");
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().find.matches.len(), 3);
    assert!(h.find(Role::Label, "1/3").is_some());

    // Toggle ab (whole word) -> 2 matches (`alpha` x2, excluding `alpha_1`).
    h.click(Role::Button, "全字匹配");
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().find.matches.len(), 2);
    assert!(h.find(Role::Label, "1/2").is_some());

    // Toggle regex `.*` and test capture replacement `$1`.
    h.click(Role::Button, "全字匹配");
    h.click(Role::Button, "正则表达式");
    h.frame();
    h.click(Role::TextInput, "文件内查找");
    h.shortcut(Shortcut::parse("mod-a").expect("mod-a"));
    h.type_text(r"alpha_(\d+)");
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().find.matches.len(), 1);
    assert!(h.find(Role::Label, "1/1").is_some());

    // Open Replace via shortcut and replace `alpha_1` -> `beta_1`.
    h.shortcut(replace_in_file_shortcut());
    h.frame();
    assert!(h.find(Role::TextInput, "文件内替换").is_some());
    h.click(Role::TextInput, "文件内替换");
    h.type_text("beta_$1");
    h.click(Role::Button, "替换当前匹配");
    h.frame();
    {
        let f = h.app.files.get(&fid).unwrap();
        assert!(f.content.contains("let beta_1 = 3;"));
        assert!(f.dirty);
    }

    // Turn off regex, search `alpha`, Replace All -> 2 matches replaced, atomic Undo restores all.
    h.click(Role::Button, "正则表达式");
    h.click(Role::TextInput, "文件内查找");
    h.shortcut(Shortcut::parse("mod-a").expect("mod-a"));
    h.type_text("alpha");
    h.click(Role::TextInput, "文件内替换");
    h.shortcut(Shortcut::parse("mod-a").expect("mod-a"));
    h.type_text("omega");
    h.frame();
    let before_replace_all = h.app.files.get(&fid).unwrap().content.clone();
    assert_eq!(h.app.files.get(&fid).unwrap().find.matches.len(), 2);

    h.click(Role::Button, "全部替换");
    h.frame();
    {
        let f = h.app.files.get(&fid).unwrap();
        assert_eq!(f.content.matches("omega").count(), 2);
        assert!(!f.content.contains("alpha"));
        assert!(f.dirty);
    }

    // Esc closes Find bar and returns focus to editor; single Mod+Z atomically undoes Replace All.
    h.click(Role::TextInput, "文件内查找");
    h.key(Key::Escape);
    h.frame();
    assert!(!h.app.files.get(&fid).unwrap().find.open);
    assert!(h.find(Role::TextInput, "文件内查找").is_none());

    h.shortcut(Shortcut::parse("mod-z").expect("mod-z"));
    h.frame();
    assert_eq!(
        h.app.files.get(&fid).unwrap().content,
        before_replace_all,
        "single Undo must atomically restore entire Replace All"
    );
}

// ---------------------------------------------------------------------------
// 2. Read-Only HTTP Pane Find (History / Repeater Response)
// ---------------------------------------------------------------------------

#[test]
fn in_file_find_readonly_http_pane() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // Seed one History entry with a JSON response body containing repeated tokens.
    let db_path = h.app.workspace.as_ref().unwrap().history_db_path();
    let store = HistoryStore::open(&db_path).expect("open history store");
    let summary = store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_000_000,
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
            method: "GET".to_owned(),
            path: "/v1/tokens".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "application/json".to_owned(),
            duration_ms: 18,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: b"GET /v1/tokens HTTP/1.1\r\nHost: api.example.com\r\n\r\n".to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"token\":\"abc\",\"next_token\":\"def\"}".to_vec(),
            response_content_encoding: None,
        })
        .expect("insert history");
    drop(store);

    h.app.open_history_tab();
    h.app.select_history_row(summary.id);
    for _ in 0..20 {
        h.app.poll_backend();
        h.frame();
        if !h.app.history.resp_inspector_text.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(h.app.history.resp_inspector_text.contains("next_token"));

    // Focus read-only Response pane and press Mod+F.
    h.click(Role::MultilineTextInput, "Response 报文");
    h.shortcut(Shortcut::parse("mod-f").expect("mod-f"));
    h.frame();

    assert!(h.find(Role::TextInput, "文件内查找").is_some());
    // Replace controls MUST be hidden on read-only HTTP response pane.
    assert!(h.find(Role::Button, "切换替换").is_none());
    assert!(h.find(Role::TextInput, "文件内替换").is_none());

    h.click(Role::TextInput, "文件内查找");
    h.shortcut(Shortcut::parse("mod-a").expect("mod-a"));
    h.type_text("token");
    h.frame();
    assert!(
        h.app.history.resp_canvas.find.matches.len() >= 2,
        "expected >=2 matches for `token` in response pane"
    );
    let first_cur = h.app.history.resp_canvas.find.current;
    h.key(Key::Enter);
    h.frame();
    assert_ne!(h.app.history.resp_canvas.find.current, first_cur);

    // Even invoking ReplaceInFile shortcut on a read-only pane must keep Replace hidden.
    h.shortcut(replace_in_file_shortcut());
    h.frame();
    assert!(h.find(Role::TextInput, "文件内替换").is_none());
    assert!(h.find(Role::Button, "全部替换").is_none());
}

// ---------------------------------------------------------------------------
// 3. Global Workspace Search + .gitignore + Binary + Dirty Buffer + Jump + Global Replace
// ---------------------------------------------------------------------------

#[test]
fn global_workspace_search_and_jump() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::write(root.join(".gitignore"), "ignored.txt\n").expect("write .gitignore");
    fs::write(
        root.join("src/app.rs"),
        "fn first() {}\nfn target_fn() {\n    let needle = 42;\n}\n",
    )
    .expect("write app.rs");
    fs::write(root.join("src/dirty.rs"), "let on_disk = 1;\n").expect("write dirty.rs");
    fs::write(root.join("ignored.txt"), "needle in gitignore\n").expect("write ignored.txt");
    fs::write(root.join("bin.dat"), b"needle\0binary\0data").expect("write bin.dat");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(root.to_path_buf())),
    );

    // Open `src/dirty.rs` and modify its buffer in-memory without saving to disk.
    let dirty_path = root.join("src/dirty.rs");
    h.app.open_path(dirty_path.clone());
    h.frame();
    let dirty_fid = active_file_id(&h.app);
    {
        let f = h.app.files.get_mut(&dirty_fid).unwrap();
        f.content = "let unsaved_needle_only = \"needle\";\n".to_owned();
        f.dirty = true;
    }
    h.app.sidebar_visible = false;
    h.frame();

    // Mod+Shift+F expands sidebar, switches to Search mode, and focuses "全局搜索".
    h.shortcut(Shortcut::parse("mod-shift-f").expect("mod-shift-f"));
    h.frame();
    assert!(h.app.sidebar_visible);
    assert_eq!(h.app.sidebar_mode, SidebarMode::Search);
    assert!(h.find(Role::TextInput, "全局搜索").is_some());

    // Type query and trigger immediate search with Enter.
    h.click(Role::TextInput, "全局搜索");
    h.type_text("needle");
    h.key(Key::Enter);
    wait_for_global_search(&mut h);

    let rels: Vec<&str> = h
        .app
        .global_search
        .results
        .iter()
        .map(|r| r.relative.as_str())
        .collect();
    assert!(
        rels.contains(&"src/app.rs"),
        "expected src/app.rs in search results, got {rels:?}"
    );
    assert!(
        rels.contains(&"src/dirty.rs"),
        "expected dirty unsaved src/dirty.rs in search results, got {rels:?}"
    );
    assert!(
        !rels.contains(&"ignored.txt"),
        "gitignored file must be skipped, got {rels:?}"
    );
    assert!(
        !rels.contains(&"bin.dat"),
        "binary file must be skipped, got {rels:?}"
    );

    // Click the match row for `src/app.rs:3` -> opens `src/app.rs`, jumps to line 3 & selects `needle`.
    h.click(Role::Button, "匹配 src/app.rs:3 let needle = 42;");
    h.frame();
    let app_fid = active_file_id(&h.app);
    {
        let f = h.app.files.get(&app_fid).unwrap();
        assert_eq!(f.path, root.join("src/app.rs"));
        assert_eq!(f.cursor_line_col().0, 3);
        let (s, e) = (f.anchor.min(f.cursor), f.anchor.max(f.cursor));
        assert_eq!(&f.content[s..e], "needle");
    }

    // Close `src/app.rs` so it is replaced on DISK while `src/dirty.rs` stays OPEN & DIRTY.
    let app_tab_id = h.app.active_tab_id.unwrap();
    h.app.close_tab(app_tab_id);
    h.frame();

    // Mod+Shift+H expands Replace row; replace `needle` -> `beacon` with alert_dialog confirmation.
    h.shortcut(Shortcut::parse("mod-shift-h").expect("mod-shift-h"));
    h.frame();
    assert!(h.app.global_search.replace_open);
    h.click(Role::TextInput, "全局替换");
    h.type_text("beacon");
    h.click(Role::Button, "全局全部替换");
    h.frame();
    h.click(Role::Button, "确认替换");
    h.frame();

    // Poll until background disk replacement + re-search finishes.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        h.app.poll_backend();
        h.frame();
        if fs::read_to_string(root.join("src/app.rs"))
            .unwrap()
            .contains("beacon")
            && !h.app.global_search.running
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    // Verify BOTH open dirty buffer AND disk file were updated!
    assert_eq!(
        h.app.files.get(&dirty_fid).unwrap().content,
        "let unsaved_beacon_only = \"beacon\";\n"
    );
    assert!(
        fs::read_to_string(root.join("src/app.rs"))
            .unwrap()
            .contains("let beacon = 42;")
    );
    // Binary & gitignored files remained untouched.
    assert_eq!(
        fs::read(root.join("bin.dat")).unwrap(),
        b"needle\0binary\0data"
    );
    assert!(
        fs::read_to_string(root.join("ignored.txt"))
            .unwrap()
            .contains("needle")
    );
}

// ---------------------------------------------------------------------------
// 4. Quick Open (`Mod+P`) `file:line` & Go to Line (`Ctrl+G`) `line:col` + Esc restore
// ---------------------------------------------------------------------------

#[test]
fn quick_open_and_goto_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    fs::create_dir_all(root.join("src")).expect("create src");
    let mut foo_content = String::new();
    for i in 1..=60 {
        foo_content.push_str(&format!("line_{i:02} abcdefghij\n"));
    }
    let foo_path = root.join("src/foo.rs");
    fs::write(&foo_path, &foo_content).expect("write foo.rs");
    fs::write(root.join("src/other.rs"), "fn other() {}\n").expect("write other.rs");

    let mut h = Harness::with(
        Setup::new().size(1280, 720),
        FloatSuiteApp::new_headless_for_test(Some(root.to_path_buf())),
    );
    h.frame();

    // Mod+P opens Quick Open -> typing `foo.rs:12` + Enter opens foo.rs at line 12.
    h.shortcut(Shortcut::parse("mod-p").expect("mod-p"));
    h.frame();
    assert!(h.app.quick_open.open);
    assert!(h.find(Role::TextInput, "快速打开文件").is_some());

    h.type_text("foo.rs:12");
    h.key(Key::Enter);
    h.frame();
    h.frame();

    assert!(!h.app.quick_open.open);
    let fid = active_file_id(&h.app);
    assert_eq!(h.app.files.get(&fid).unwrap().path, foo_path);
    assert_eq!(h.app.files.get(&fid).unwrap().cursor_line_col().0, 12);

    // Reset scroll to 0, open Go to Line (`Ctrl+G`), type `55` for live scroll preview,
    // then press `Esc` and verify scroll position is restored!
    h.app.files.get_mut(&fid).unwrap().scroll_y = 0.0;
    h.frame();
    let origin_scroll = h.app.files.get(&fid).unwrap().scroll_y;

    h.shortcut(Shortcut::parse("ctrl-g").expect("ctrl-g"));
    h.frame();
    assert!(h.app.goto_line.open);
    assert!(h.find(Role::TextInput, "跳转到行").is_some());

    h.type_text("55");
    h.frame();
    let preview_scroll = h.app.files.get(&fid).unwrap().scroll_y;
    assert!(
        preview_scroll > origin_scroll + 100.0,
        "expected live scroll preview while typing 55, got {preview_scroll} vs {origin_scroll}"
    );

    h.key(Key::Escape);
    h.frame();
    assert!(!h.app.goto_line.open);
    assert!(
        (h.app.files.get(&fid).unwrap().scroll_y - origin_scroll).abs() < 1.0,
        "Esc must restore prior scroll position ({origin_scroll}), got {}",
        h.app.files.get(&fid).unwrap().scroll_y
    );

    // Ctrl+G -> `5:3` + Enter commits caret to line 5, col 3.
    h.shortcut(Shortcut::parse("ctrl-g").expect("ctrl-g"));
    h.frame();
    h.type_text("5:3");
    h.key(Key::Enter);
    h.frame();
    assert!(!h.app.goto_line.open);
    assert_eq!(h.app.files.get(&fid).unwrap().cursor_line_col(), (5, 3));
}

// ---------------------------------------------------------------------------
// 5. Editor Ergonomics & Shortcut Arbitration
// ---------------------------------------------------------------------------

#[test]
fn editor_ergonomics_and_shortcut_arbitration() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("script.rs");
    fs::write(&path, "let a = 1;\nlet b = 2;\nlet c = 3;\n").expect("write script.rs");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(path.clone());
    h.frame();
    let fid = active_file_id(&h.app);

    // Focus editor at line 1 start (byte 0).
    h.click(Role::MultilineTextInput, "文件内容 script.rs");
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.anchor = 0;
        f.cursor = 0;
    }
    h.frame();

    // 1) Mod+/ toggles line comment on and off.
    h.shortcut(Shortcut::parse("mod-/").expect("mod-/"));
    h.frame();
    assert!(
        h.app.files.get(&fid).unwrap().content.starts_with("// let a = 1;\n"),
        "Mod+/ should comment line 1, got: {:?}",
        h.app.files.get(&fid).unwrap().content
    );
    h.shortcut(Shortcut::parse("mod-/").expect("mod-/"));
    h.frame();
    assert_eq!(
        h.app.files.get(&fid).unwrap().content,
        "let a = 1;\nlet b = 2;\nlet c = 3;\n"
    );

    // 2) Alt+Down moves line 1 down below line 2.
    h.shortcut(Shortcut::parse("alt-down").expect("alt-down"));
    h.frame();
    assert_eq!(
        h.app.files.get(&fid).unwrap().content,
        "let b = 2;\nlet a = 1;\nlet c = 3;\n"
    );

    // 3) Mod+D duplicates current line (`let a = 1;`).
    h.shortcut(Shortcut::parse("mod-d").expect("mod-d"));
    h.frame();
    assert_eq!(
        h.app.files.get(&fid).unwrap().content,
        "let b = 2;\nlet a = 1;\nlet a = 1;\nlet c = 3;\n"
    );

    // 4) Mod+Shift+K deletes duplicated line.
    h.shortcut(Shortcut::parse("mod-shift-k").expect("mod-shift-k"));
    h.frame();
    assert_eq!(
        h.app.files.get(&fid).unwrap().content,
        "let b = 2;\nlet a = 1;\nlet c = 3;\n"
    );

    // 5) Auto-pair `(` -> `()`, skip-over `)`, and Backspace pair deletion.
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.content = "fn f".to_owned();
        f.anchor = 4;
        f.cursor = 4;
    }
    h.frame();
    h.type_text("(");
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().content, "fn f()");
    assert_eq!(h.app.files.get(&fid).unwrap().cursor, 5);

    // Backspace inside empty `()` deletes both `(` and `)`.
    h.key(Key::Backspace);
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().content, "fn f");
    assert_eq!(h.app.files.get(&fid).unwrap().cursor, 4);

    // Type `(` then `)` -> skips over existing `)` without duplicating it.
    h.type_text("(");
    h.frame();
    h.type_text(")");
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().content, "fn f()");
    assert_eq!(h.app.files.get(&fid).unwrap().cursor, 6);

    // 6) Shortcut arbitration:
    // - Mod+R still toggles AI panel.
    assert!(!h.app.ai_panel_visible);
    h.shortcut(Shortcut::parse("mod-r").expect("mod-r"));
    h.frame();
    assert!(h.app.ai_panel_visible, "Mod+R must still toggle AI panel");

    // - Mod+F in focused terminal yields on Win/Linux (`active_in_terminal == false`).
    assert!(!Cmd::FindInFile.active_in_terminal());
    assert!(!Cmd::ReplaceInFile.active_in_terminal());
    assert!(!Cmd::GoToLine.active_in_terminal());
    assert!(Cmd::FindInFiles.active_in_terminal());
    assert!(Cmd::QuickOpen.active_in_terminal());

    // - Mod+Enter while AI composer is focused must NOT trigger Repeater send.
    h.app.new_repeater_tab();
    h.frame();
    let rep_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::Repeater(rid)) => rid,
        other => panic!("expected Repeater tab, got {other:?}"),
    };
    h.app.ai.input_focused = true;
    h.shortcut(Shortcut::parse("mod-enter").expect("mod-enter"));
    h.frame();
    assert!(
        !h.app.repeaters.get(&rep_id).unwrap().sending,
        "Mod+Enter while AI input is focused must not send Repeater request"
    );
}

// ---------------------------------------------------------------------------
// 6. Headless Light & Dark Visual Screenshot Verification Helper
// ---------------------------------------------------------------------------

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

fn save_png(h: &Harness<FloatSuiteApp>, path: &std::path::Path) {
    let snap = h.snapshot();
    let mut rgba = Vec::with_capacity(snap.pixels.len() * 4);
    for &p in &snap.pixels {
        rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 0xFF]);
    }
    fs::write(path, encode_png_rgba(snap.width, snap.height, &rgba)).expect("write png");
}

#[test]
fn render_editor_find_and_global_search_light_dark_screenshots() {
    let out_dir = match std::env::var("FLOATSUITE_CAPTURE_SCREENSHOT_DIR") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => return,
    };
    fs::create_dir_all(&out_dir).expect("create screenshot dir");

    let ws_dir = tempfile::tempdir().expect("tempdir");
    let root = ws_dir.path();
    fs::create_dir_all(root.join("src")).expect("create src");
    let mut code = String::new();
    code.push_str("// FloatSuite HTTP proxy router & token inspector\n");
    code.push_str("pub fn inspect_request(token: &str, headers: &[(&str, &str)]) -> bool {\n");
    code.push_str("  if token.starts_with(\"Bearer \") {\n");
    code.push_str("    for (name, value) in headers {\n");
    code.push_str("      if name.eq_ignore_ascii_case(\"authorization\") {\n");
    code.push_str("        return value.contains(token);\n");
    code.push_str("      }\n");
    code.push_str("    }\n");
    code.push_str("  }\n");
    code.push_str("  false\n");
    code.push_str("}\n\n");
    for i in 1..=35 {
        code.push_str(&format!(
            "pub fn check_token_{i:02}(token: &str) -> usize {{\n  token.len() + {i}\n}}\n"
        ));
    }
    let router_path = root.join("src/router.rs");
    fs::write(&router_path, &code).expect("write router.rs");
    fs::write(
        root.join("src/auth.js"),
        "export function attachToken(req, token) {\n  req.headers['Authorization'] = `Bearer ${token}`;\n}\n",
    )
    .expect("write auth.js");

    for (mode, suffix) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
        let mut h = Harness::with(
            Setup::new().size(1280, 800).theme(build_theme(mode)),
            FloatSuiteApp::new_headless_for_test(Some(root.to_path_buf())),
        );
        h.app.theme_mode = mode;
        h.app.open_path(router_path.clone());
        h.frame();
        let fid = active_file_id(&h.app);

        // Open Find & Replace bar with `token` matches highlighted + scrollbar ruler ticks
        {
            let f = h.app.files.get_mut(&fid).unwrap();
            f.find.open = true;
            f.find.replace_open = true;
            f.find.query = "token".to_owned();
            f.find.replacement = "auth_token".to_owned();
            f.find.cache_valid = false;
            f.cursor = 72;
            f.anchor = 72;
        }
        h.frame();
        h.frame();
        save_png(&h, &out_dir.join(format!("editor_find_{suffix}.png")));

        // Open Global Workspace Search sidebar with grouped results
        h.app.sidebar_visible = true;
        h.app.sidebar_mode = SidebarMode::Search;
        h.app.global_search.query = "token".to_owned();
        h.app.global_search.replace_open = true;
        h.app.global_search.replace = "auth_token".to_owned();
        h.app.start_global_search();
        wait_for_global_search(&mut h);
        h.frame();
        save_png(&h, &out_dir.join(format!("global_search_{suffix}.png")));
    }
}

fn active_tab_kind(h: &Harness<FloatSuiteApp>) -> Option<TabKind> {
    h.app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
}

#[test]
fn unified_multi_source_search_hits_files_history_proxy_sqlite_plugins_and_quick_open_modules() {
    use floatsuite_core::chat_store::{
        ChatFileDocument, ChatFileMessage, ChatFileMeta, write_chat_file,
    };
    use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
    use floatsuite_core::plugin_storage::{PluginSqlParams, PluginSqlValue, PluginStorageManager};
    use floatsuite_proxy::{InterceptDirection, InterceptedRequest};

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().to_path_buf();
    fs::write(
        root.join("notes.txt"),
        "found shiro_multi_needle in workspace file\n",
    )
    .expect("write notes");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(root.clone())),
    );
    h.app.trust_current_workspace();

    // 1. Seed `.floatsuite/chat/*.chat` JSONL conversation
    let ws = h.app.workspace.clone().expect("workspace");
    let chat_path = ws.chat_dir().join("探测记录.chat");
    write_chat_file(
        &chat_path,
        &ChatFileDocument {
            meta: ChatFileMeta {
                id: "chat-test-1".to_owned(),
                title: "探测记录".to_owned(),
                created_at: 100,
                updated_at: 200,
                model: None,
                reasoning_effort: None,
            },
            messages: vec![ChatFileMessage {
                role: "assistant".to_owned(),
                content: "确认发现 shiro_multi_needle 特征".to_owned(),
                reasoning: String::new(),
                thinking_secs: None,
                context_label: None,
                wire_content: String::new(),
                images_json: "[]".to_owned(),
                tools_json: "[]".to_owned(),
                interrupted: false,
                compacted_count: 0,
                compact_tokens_before: 0,
                compact_tokens_after: 0,
                compact_auto: false,
                created_at: None,
            }],
        },
    )
    .expect("write chat");

    // 2. Seed `history.flow` SQLite FTS5
    let hist_store = h.app.backend.history_store().expect("history store");
    let hist_summary = hist_store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_000_000,
            scheme: "http".to_owned(),
            host: "10.66.66.2".to_owned(),
            port: 8080,
            method: "GET".to_owned(),
            path: "/login".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "text/html".to_owned(),
            duration_ms: 12,
            tls: false,
            edited: false,
            truncated: false,
            tags: vec!["shiro".to_owned()],
            note: String::new(),
            request_raw: b"GET /login HTTP/1.1\r\nHost: 10.66.66.2\r\n\r\n".to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\nshiro_multi_needle_resp".to_vec(),
            response_content_encoding: None,
        })
        .expect("insert history");

    // 3. Seed per-plugin SQLite DB inside `.floatsuite/data/shiro-probe/findings.db`
    {
        let storage = PluginStorageManager::for_root(ws.data_dir());
        storage
            .sqlite_exec(
                "shiro-probe",
                "findings.db",
                "CREATE TABLE findings (id INTEGER PRIMARY KEY, host TEXT, path TEXT, title TEXT, summary TEXT)",
                &PluginSqlParams::Positional(Vec::new()),
            )
            .expect("create findings table");
        storage
            .sqlite_exec(
                "shiro-probe",
                "findings.db",
                "INSERT INTO findings (host, path, title, summary) VALUES (?, ?, ?, ?)",
                &PluginSqlParams::Positional(vec![
                    PluginSqlValue::Text("10.66.66.2".to_owned()),
                    PluginSqlValue::Text("/login".to_owned()),
                    PluginSqlValue::Text("Shiro Hit".to_owned()),
                    PluginSqlValue::Text("cookie has shiro_multi_needle_db".to_owned()),
                ]),
            )
            .expect("insert finding");
    }

    // 4. Seed live Proxy intercept queue item
    h.app.proxy.queue.push(InterceptedRequest {
        id: 77,
        direction: InterceptDirection::Request,
        received_at_ms: 1_700_000_000_000,
        target: TargetEndpoint {
            scheme: "http".to_owned(),
            host: "10.66.66.2".to_owned(),
            port: 8080,
        },
        head_text: "POST /api HTTP/1.1\r\nHost: 10.66.66.2\r\nX-Tag: shiro_multi_needle_proxy"
            .to_owned(),
        body: RequestBody::Utf8("payload=1".to_owned()),
        original_wire: Vec::new(),
        was_chunked: false,
        request_summary: None,
        associated_request: None,
        status_code: None,
        body_decompressed: false,
        ws_connection_id: None,
        ws_opcode: None,
        ws_path: None,
    });

    // 5. Seed a plugin bundle exporting `onSearch(query, ctx)`
    let bundle_dir = ws.plugins_dir().join("search-ext.plugin");
    fs::create_dir_all(&bundle_dir).expect("mkdir plugin");
    fs::write(
        bundle_dir.join("index.js"),
        r#"
export const manifest = { id: "search-ext", name: "Search Ext", version: "1.0.0", description: "Custom search plugin", scopes: [] };
export function onSearch(query, ctx) {
  if (query.includes("shiro_multi_needle")) {
    return [{ title: "Custom Hit", subtitle: "from onSearch", snippet: "plugin hit shiro_multi_needle_ext" }];
  }
  return [];
}
export function render() {
  return { title: "Search Ext", body: [{ type: "text", text: "ok" }] };
}
"#,
    )
    .expect("write plugin");
    h.app.reload_plugins();
    let reload_start = Instant::now();
    while reload_start.elapsed() < Duration::from_secs(5) {
        h.app.poll_backend();
        h.frame();
        if h.app.plugins.list.iter().any(|p| p.manifest.id == "search-ext") {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        h.app.plugins.list.iter().any(|p| p.manifest.id == "search-ext" && p.has_search_hook),
        "search-ext plugin with onSearch hook must load: {:?}",
        h.app.plugins.list
    );
    h.app.refresh_file_tree();

    // Run unified Global Search across ALL sources
    h.app.sidebar_visible = true;
    h.app.sidebar_mode = SidebarMode::Search;
    h.app.global_search.query = "shiro_multi_needle".to_owned();
    h.app.start_global_search();
    wait_for_global_search(&mut h);
    h.frame();

    assert!(
        h.app
            .global_search
            .results
            .iter()
            .any(|f| f.relative.ends_with("notes.txt")),
        "workspace file must match"
    );
    assert!(
        h.app
            .global_search
            .results
            .iter()
            .any(|f| f.relative.ends_with("探测记录.chat")),
        ".floatsuite/chat/*.chat JSONL file must match"
    );
    assert_eq!(
        h.app.global_search.history_hits.len(),
        1,
        "History FTS5 hit expected"
    );
    assert_eq!(h.app.global_search.history_hits[0].id, hist_summary.id);
    assert_eq!(
        h.app.global_search.proxy_hits.len(),
        1,
        "Proxy queue hit expected"
    );
    assert_eq!(h.app.global_search.proxy_hits[0].id, 77);
    assert!(
        !h.app.global_search.sqlite_hits.is_empty(),
        "per-plugin SQLite hit expected"
    );
    assert!(
        h.app
            .global_search
            .plugin_hits
            .iter()
            .any(|p| p.title == "Custom Hit"),
        "Plugin onSearch() hit expected: {:?}",
        h.app.global_search.plugin_hits
    );

    // Click-to-jump verification across all 4 module hit types
    let h_hit = h.app.global_search.history_hits[0].clone();
    h.app.jump_to_history_search_hit(&h_hit);
    assert!(matches!(active_tab_kind(&h), Some(TabKind::History)));
    assert_eq!(h.app.history.selected_id, Some(hist_summary.id));
    assert!(h.app.history.resp_canvas.find.open);

    let p_hit = h.app.global_search.proxy_hits[0].clone();
    h.app.jump_to_proxy_search_hit(&p_hit);
    assert!(matches!(active_tab_kind(&h), Some(TabKind::Proxy)));
    assert_eq!(h.app.proxy.selected_id, Some(77));

    let s_hit = h.app.global_search.sqlite_hits[0].clone();
    h.app.jump_to_sqlite_search_hit(&s_hit);
    assert!(matches!(active_tab_kind(&h), Some(TabKind::Database(_))));

    let pl_hit = h
        .app
        .global_search
        .plugin_hits
        .iter()
        .find(|p| p.title == "Custom Hit")
        .expect("custom hit")
        .clone();
    h.app.jump_to_plugin_search_hit(&pl_hit);
    assert!(matches!(active_tab_kind(&h), Some(TabKind::Plugin(_))));

    // Quick Open (`Mod+P`) resolves built-in modules too
    h.app.open_quick_open();
    assert!(
        h.app
            .quick_open
            .entries
            .iter()
            .any(|e| e.title == "history.flow" && e.badge == Some("模块"))
    );
    assert!(
        h.app
            .quick_open
            .entries
            .iter()
            .any(|e| e.title == "Settings" && e.badge == Some("模块"))
    );
    assert!(
        h.app
            .quick_open
            .entries
            .iter()
            .any(|e| e.title == "Search Ext" && e.badge == Some("插件"))
    );
    h.app.open_quick_open_target(
        floatsuite_app::state::QuickOpenTarget::Module(
            floatsuite_app::state::QuickOpenModule::Settings,
        ),
        None,
        None,
    );
    assert!(matches!(active_tab_kind(&h), Some(TabKind::Settings)));
}

#[test]
fn chat_jsonl_main_area_tabs_and_global_agents_md_rules() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().to_path_buf();

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(root.clone())),
    );
    h.frame();

    // 1. `~/.floatsuite/agents/AGENTS.md` is seeded on startup and read dynamically (user edits persist)
    let agents_path = h.app.global_dir.agents_md_path();
    assert!(
        agents_path.is_file() && agents_path.ends_with("agents/AGENTS.md"),
        "AGENTS.md must be seeded at ~/.floatsuite/agents/AGENTS.md"
    );
    assert!(
        h.app.global_dir.agents_skills_dir().is_dir(),
        "~/.floatsuite/agents/skills/ must be seeded"
    );
    assert!(
        h.app.global_dir.agents_mcp_path().is_file(),
        "~/.floatsuite/agents/mcp.json must be seeded"
    );
    let custom_rule = "CUSTOM_USER_RULE_998877: 始终先检查认证绕过。";
    fs::write(&agents_path, custom_rule).expect("write custom AGENTS.md");
    let prompt = h.app.active_ai_system_prompt();
    assert!(
        prompt.contains("CUSTOM_USER_RULE_998877"),
        "active_ai_system_prompt must dynamically read ~/.floatsuite/agents/AGENTS.md"
    );

    // Optional project root `AGENTS.md` and `.floatsuite/AGENTS.md` are both auto-loaded cleanly
    let ws = h.app.workspace.clone().expect("ws");
    fs::write(ws.root.join("AGENTS.md"), "PROJECT_ROOT_RULE_77").expect("write root AGENTS.md");
    fs::write(
        ws.floatsuite_dir().join("AGENTS.md"),
        "PROJECT_EXTRA_RULE_42",
    )
    .expect("write project AGENTS.md");
    let prompt_with_ws = h.app.active_ai_system_prompt();
    assert!(prompt_with_ws.contains("CUSTOM_USER_RULE_998877"));
    assert!(prompt_with_ws.contains("PROJECT_ROOT_RULE_77"));
    assert!(prompt_with_ws.contains("PROJECT_EXTRA_RULE_42"));

    // Opening AGENTS.md opens it in an editor tab
    h.app.open_agents_md();
    assert!(matches!(active_tab_kind(&h), Some(TabKind::File(_))));

    // 2. `.floatsuite/chat/` directory exists and creating a new `.chat` opens a main AiChat tab
    assert!(ws.chat_dir().is_dir(), ".floatsuite/chat/ must be created");
    h.app.new_chat_file_in_workspace();
    h.frame();
    assert!(matches!(active_tab_kind(&h), Some(TabKind::AiChat(_))));
    let chat_tab_id = h.app.active_tab_id.expect("chat tab id");
    let created_path = h
        .app
        .ai_chat_tabs
        .get(&chat_tab_id)
        .and_then(|p| p.clone())
        .expect("chat path recorded");
    assert!(created_path.is_file());
    assert_eq!(
        created_path.extension().and_then(|e| e.to_str()),
        Some("chat")
    );

    // Demote main AI tab -> closes tab and opens right AI sidebar
    h.app.demote_ai_tab_to_sidebar(chat_tab_id);
    h.frame();
    assert!(h.app.ai_panel_visible);
    assert!(!h.app.ai_chat_tabs.contains_key(&chat_tab_id));

    // Promote right AI sidebar back to main tab -> hides right panel & opens TabKind::AiChat
    h.app.promote_ai_to_main_tab();
    h.frame();
    assert!(!h.app.ai_panel_visible);
    assert!(matches!(active_tab_kind(&h), Some(TabKind::AiChat(_))));

    // Clicking `.chat` via `open_path` opens TabKind::AiChat, while `open_file_tab` opens JSONL source
    h.app.open_path(created_path.clone());
    assert!(matches!(active_tab_kind(&h), Some(TabKind::AiChat(_))));
    h.app.open_file_tab(created_path.clone());
    assert!(matches!(active_tab_kind(&h), Some(TabKind::File(_))));

    // Clicking `.floatsuite/chat` row in the sidebar tree directly opens the latest session
    // in the main tab area without expanding the directory (expanding only happens on chevron click).
    h.app.tree_expanded.remove(&ws.chat_dir());
    h.frame();
    let chat_rect = h
        .all(Role::TreeItem)
        .into_iter()
        .find(|el| el.name() == Some("chat"))
        .expect("chat tree item in sidebar")
        .rect();
    h.click_at((
        chat_rect.x + chat_rect.w * 0.6,
        chat_rect.y + chat_rect.h * 0.5,
    ));
    h.frame();
    assert!(matches!(active_tab_kind(&h), Some(TabKind::AiChat(_))));
    assert!(
        !h.app.tree_expanded.contains(&ws.chat_dir()),
        "clicking .floatsuite/chat row should open the latest chat tab without forcing expand"
    );
    assert_eq!(h.app.ai.active_chat_path.as_deref(), Some(created_path.as_path()));

    // Verify main-area AI Chat composer:
    // 1) Full model name renders untruncated (e.g. `deepseek-reasoner ▾`) on wide main tab;
    // 2) Focus stays intact across frames even while right `ai_panel_visible == false`;
    // 3) Bare Enter on empty composer does NOT insert `\n`;
    // 4) Enter with text sends instead of inserting `\n`.
    h.app.global_dir.config.ai_model = "deepseek-reasoner".to_owned();
    h.app.global_dir.config.ai_api_key = String::new();
    h.app.global_dir.config.ai_base_url = "http://127.0.0.1:1/v1".to_owned();
    h.app.ai_panel_visible = false;
    h.frame();
    let model_btn = h
        .find(Role::Button, "AI 模型选择")
        .expect("model selector button must render in main AI chat tab");
    assert!(
        model_btn.rect().w > 110.0,
        "wide main-area AI tab must render full model name without truncation (got width={})",
        model_btn.rect().w
    );

    h.click(Role::MultilineTextInput, "AI 输入框");
    h.frame();
    assert!(
        h.app.ai.input_focused,
        "main-area AI chat input must stay focused when ai_panel_visible is false"
    );

    // Pressing Enter while empty must not fill input with newlines
    h.key(Key::Enter);
    h.frame();
    assert!(
        h.app.ai.input.is_empty(),
        "empty composer Enter must not insert newline, got {:?}",
        h.app.ai.input
    );

    // Typing text and pressing Enter sends immediately (never appends a newline)
    h.type_text("ping main tab");
    h.frame();
    h.key(Key::Enter);
    h.frame();
    assert!(
        h.app.ai.input.is_empty(),
        "Enter in main-area AI chat must send and clear input instead of inserting newline, got {:?}",
        h.app.ai.input
    );
    assert!(
        h.app.ai.messages.iter().any(|m| m.content == "ping main tab"),
        "Enter in main-area AI chat must append user message"
    );
    h.app.stop_ai_chat();
}

#[test]
fn plugin_runtime_pool_settings_render_hot_reload_and_upgrade_legacy_plugins_toml() {
    use floatsuite_app::state::SettingsSection;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("mkdir ws");

    // 1) Verify upgrading a pre-runtime `plugins.toml` preserves `disabled` and backfills `[runtime]`
    let legacy_global_dir = tmp.path().join("legacy_global");
    fs::create_dir_all(legacy_global_dir.join("config")).expect("mkdir cfg");
    let legacy_plugins_toml = r#"disabled = ["demo-disabled"]

[meta]
title = "插件控制"
locked = true
auto_save = true

[layout]
columns = 1
group_order = ["installed", "disabled_raw"]

[layout.groups.installed]
title = "工作区与全局插件"
items = ["@slot:plugins.list"]

[layout.groups.disabled_raw]
title = "已禁用插件 ID 列表"
items = ["disabled"]
"#;
    fs::write(
        legacy_global_dir.join("config/plugins.toml"),
        legacy_plugins_toml,
    )
    .expect("write legacy plugins.toml");
    let upgraded_global =
        floatsuite_core::workspace::GlobalConfigDir::open(legacy_global_dir).expect("open global");
    assert_eq!(upgraded_global.config.disabled_plugins, vec!["demo-disabled"]);
    assert_eq!(upgraded_global.config.plugin_runtime.task_worker_threads, 4);
    let upgraded_raw =
        fs::read_to_string(upgraded_global.plugins_config_path()).expect("read upgraded");
    assert!(
        upgraded_raw.contains("runtime_pools") && upgraded_raw.contains("task_worker_threads = 4"),
        "upgraded plugins.toml must backfill [runtime] and layout groups: {upgraded_raw}"
    );

    // 2) Open Settings -> 插件控制 via Harness and verify runtime pool/timeout controls render & hot-reload
    let mut h = Harness::with(
        Setup::new().size(1280, 900),
        FloatSuiteApp::new_headless_for_test(Some(root)),
    );
    h.app.open_settings_tab(SettingsSection::Plugins);
    h.frame();

    assert!(
        h.find(Role::TextInput, "TOML runtime.task_worker_threads")
            .is_some(),
        "Settings -> 插件控制 must expose runtime.task_worker_threads input"
    );
    assert!(
        h.find(Role::TextInput, "TOML runtime.proxy_hook_timeout_ms")
            .is_some(),
        "Settings -> 插件控制 must expose runtime.proxy_hook_timeout_ms input"
    );
    assert_eq!(h.app.backend.plugin_manager().task_worker_target_count(), 4);

    // Edit `runtime.task_worker_threads` from 4 -> 12 directly through the Settings UI
    h.click(Role::TextInput, "TOML runtime.task_worker_threads");
    h.shortcut(Shortcut::parse("mod-a").expect("mod-a"));
    h.type_text("12");
    h.key(Key::Enter);
    h.frame();

    assert_eq!(
        h.app.global_dir.config.plugin_runtime.task_worker_threads,
        12,
        "editing Settings UI must persist runtime.task_worker_threads to global config"
    );
    assert_eq!(
        h.app.backend.plugin_manager().task_worker_target_count(),
        12,
        "editing Settings UI must live-resize the background onTask worker pool"
    );
    assert_eq!(
        h.app
            .backend
            .plugin_manager()
            .runtime_config()
            .task_worker_threads,
        12
    );
}

#[test]
fn ai_global_plugin_write_approval_modal_handles_deny_allow_once_and_allow_session() {
    use floatsuite_app::ai_tools::{
        AiApprovalKind, AiWriteApprovalDecision, AiWriteApprovalRequest,
    };
    use floatsuite_app::state::PendingAiWriteApproval;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("mkdir ws");

    let mut h = Harness::with(
        Setup::new().size(1280, 860),
        FloatSuiteApp::new_headless_for_test(Some(root)),
    );
    h.frame();

    // 1) Open approval modal -> click "拒绝" -> sends Deny and closes dialog
    let (tx1, rx1) = crossbeam_channel::bounded(1);
    h.app.ai.sending = true;
    h.app.ai.pending_write_approval = Some(PendingAiWriteApproval {
        request_id: h.app.ai.request_id,
        request: AiWriteApprovalRequest {
            kind: AiApprovalKind::GlobalPluginWrite,
            tool_name: "edit_file".to_owned(),
            display_path: "~/.floatsuite/plugins/demo.plugin/index.js".to_owned(),
            via_workspace_symlink: true,
            action_summary: "替换 1 处内容（结果 120 B）".to_owned(),
            preview: "--- 替换前 ---\nold\n+++ 替换后 +++\nnew".to_owned(),
        },
        reply_tx: tx1,
    });
    h.app.ai.write_approval_dialog_open_pending = true;
    h.frame();

    assert!(h.find(Role::Button, "拒绝写入全局插件").is_some());
    assert!(h.find(Role::Button, "仅允许本次写入全局插件").is_some());
    assert!(h.find(Role::Button, "本会话允许写入全局插件").is_some());

    h.click(Role::Button, "拒绝写入全局插件");
    h.frame();
    assert_eq!(rx1.try_recv().ok(), Some(AiWriteApprovalDecision::Deny));
    assert!(h.app.ai.pending_write_approval.is_none());
    assert!(!h.app.ai.global_write_approved_for_session);

    // 2) Open approval modal -> click "本会话允许" -> sends AllowSession and enables session-wide approval
    let (tx2, rx2) = crossbeam_channel::bounded(1);
    h.app.ai.pending_write_approval = Some(PendingAiWriteApproval {
        request_id: h.app.ai.request_id,
        request: AiWriteApprovalRequest {
            kind: AiApprovalKind::GlobalPluginWrite,
            tool_name: "write_file".to_owned(),
            display_path: "~/.floatsuite/plugins/demo.plugin/index.js".to_owned(),
            via_workspace_symlink: false,
            action_summary: "覆写文件（10 行，200 B）".to_owned(),
            preview: "export const manifest = ...".to_owned(),
        },
        reply_tx: tx2,
    });
    h.app.ai.write_approval_dialog_open_pending = true;
    h.frame();

    h.click(Role::Button, "本会话允许写入全局插件");
    h.frame();
    assert_eq!(
        rx2.try_recv().ok(),
        Some(AiWriteApprovalDecision::AllowSession)
    );
    assert!(h.app.ai.global_write_approved_for_session);

    // Starting a new AI session resets session-wide global write approval back to read-only default.
    h.app.new_ai_session();
    assert!(!h.app.ai.global_write_approved_for_session);
}

#[test]
fn editor_crlf_move_undo_coalescing_hscroll_and_narrow_find_bar() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("crlf_demo.rs");
    let long_line = format!("let x = \"{}\";", "a".repeat(240));
    let crlf_content = format!("first\r\nsecond\r\n{long_line}\r\n");
    fs::write(&path, &crlf_content).expect("write crlf_demo.rs");

    let mut h = Harness::with(
        Setup::new().size(900, 700),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(path);
    h.frame();
    let fid = active_file_id(&h.app);

    // 1) Alt+Down on CRLF file preserves `\r\n` on every line.
    h.click(Role::MultilineTextInput, "文件内容 crlf_demo.rs");
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.anchor = 0;
        f.cursor = 0;
    }
    h.frame();
    h.shortcut(Shortcut::parse("alt-down").expect("alt-down"));
    h.frame();
    let moved = h.app.files.get(&fid).unwrap().content.clone();
    assert_eq!(moved, format!("second\r\nfirst\r\n{long_line}\r\n"));

    // 2) Rapid typing burst coalesces undo snapshots (<300ms) so single Mod+Z undoes the whole word.
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.undo_stack.clear();
        f.content = "hello".to_owned();
        f.anchor = 5;
        f.cursor = 5;
    }
    h.frame();
    for ch in ["_", "w", "o", "r", "l", "d"] {
        h.type_text(ch);
        h.advance(Duration::from_millis(30));
    }
    h.frame();
    {
        let f = h.app.files.get(&fid).unwrap();
        assert_eq!(f.content, "hello_world");
        assert_eq!(
            f.undo_stack.len(),
            1,
            "rapid single-char typing within 300ms should coalesce into 1 undo snapshot"
        );
    }
    h.shortcut(Shortcut::parse("mod-z").expect("mod-z"));
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().content, "hello");

    // 3) Interactive horizontal scrollbar drag scrolls wide lines smoothly.
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.content = format!("{long_line}\n");
        f.scroll_x = 0.0;
        f.anchor = 0;
        f.cursor = 0;
    }
    h.frame();
    let editor_rect = h
        .find(Role::MultilineTextInput, "文件内容 crlf_demo.rs")
        .expect("editor canvas")
        .rect();
    let hbar_y = editor_rect.y + editor_rect.h - 5.0;
    let hbar_x_start = editor_rect.x + 80.0;
    let hbar_x_end = editor_rect.x + editor_rect.w - 60.0;
    h.drag_at((hbar_x_start, hbar_y), (hbar_x_end, hbar_y));
    h.frame();
    assert!(
        h.app.files.get(&fid).unwrap().scroll_x > 50.0,
        "dragging horizontal scrollbar must advance scroll_x, got {}",
        h.app.files.get(&fid).unwrap().scroll_x
    );

    // 4) Narrow Find bar wraps option pills and displays invalid regex indicator cleanly.
    let mut h_narrow = Harness::with(
        Setup::new().size(350, 500),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h_narrow.app.sidebar_visible = false;
    h_narrow.app.open_path(dir.path().join("crlf_demo.rs"));
    h_narrow.frame();
    let nfid = active_file_id(&h_narrow.app);
    {
        let f = h_narrow.app.files.get_mut(&nfid).unwrap();
        f.find.open = true;
        f.find.regex = true;
        f.find.query = "[unclosed".to_owned();
        f.find.cache_valid = false;
    }
    h_narrow.frame();
    h_narrow.frame();
    let find_input = h_narrow
        .find(Role::TextInput, "文件内查找")
        .expect("narrow find input visible");
    assert!(
        find_input.rect().w >= 120.0,
        "narrow find bar must wrap pills onto row 2 so query input stays usable: {:?}",
        find_input.rect()
    );
    assert!(
        h_narrow.find(Role::Button, "无效正则").is_some(),
        "invalid regex badge button with error tooltip must render"
    );
    h_narrow.key(Key::Escape);
    h_narrow.frame();
    assert!(!h_narrow.app.files.get(&nfid).unwrap().find.open);
}

#[test]
fn quick_open_backdrop_nav_and_global_search_empty_utf8_replace_enter() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    for i in 0..18 {
        fs::write(
            root.join(format!("item_{i:02}.txt")),
            format!("前导很长的一段中文说明文本用于测试截断显示 needle_{i:02} 尾部内容\n"),
        )
        .expect("write item");
    }

    // 1) Global Search with no workspace shows clean empty-workspace prompt.
    {
        let mut h_empty = Harness::with(
            Setup::new().size(1000, 700),
            FloatSuiteApp::new_headless_for_test(None),
        );
        h_empty.app.sidebar_visible = true;
        h_empty.app.sidebar_mode = SidebarMode::Search;
        h_empty.frame();
        assert!(
            h_empty
                .find(Role::Label, "打开工作区后即可使用全局搜索")
                .is_some(),
            "empty workspace global search must show clean prompt"
        );
    }

    // 2) Quick Open: Down arrow navigates past visible rows + clicking outside backdrop dismisses.
    let mut h = Harness::with(
        Setup::new().size(1200, 720),
        FloatSuiteApp::new_headless_for_test(Some(root.to_path_buf())),
    );
    h.frame();
    h.shortcut(Shortcut::parse("mod-p").expect("mod-p"));
    h.frame();
    assert!(h.app.quick_open.open);
    for _ in 0..12 {
        h.key(Key::Down);
        h.frame();
    }
    assert_eq!(h.app.quick_open.selected, 12);
    // Click outside overlay card (bottom-left corner) -> dismisses Quick Open.
    h.click_at((20.0, 680.0));
    h.frame();
    assert!(
        !h.app.quick_open.open,
        "clicking outside Quick Open card must dismiss overlay via backdrop"
    );

    // 3) Go to Line outside-click dismisses cleanly.
    h.app.open_path(root.join("item_00.txt"));
    h.frame();
    h.shortcut(Shortcut::parse("ctrl-g").expect("ctrl-g"));
    h.frame();
    assert!(h.app.goto_line.open);
    h.click_at((20.0, 680.0));
    h.frame();
    assert!(
        !h.app.goto_line.open,
        "clicking outside Go to Line card must dismiss overlay via backdrop"
    );

    // 4) Global Search: non-UTF-8-boundary highlight range never panics, and Replace input Enter
    //    opens Replace All confirmation showing `query → replacement`.
    h.app.sidebar_visible = true;
    h.app.sidebar_mode = SidebarMode::Search;
    h.app.global_search.query = "needle_00".to_owned();
    h.app.global_search.replace_open = true;
    h.app.global_search.replace = "beacon_00".to_owned();
    h.app.start_global_search();
    wait_for_global_search(&mut h);
    assert!(!h.app.global_search.results.is_empty());

    // Deliberately inject a mid-UTF-8-char highlight range on a Chinese preview to verify safety.
    if let Some(m) = h
        .app
        .global_search
        .results
        .first_mut()
        .and_then(|r| r.matches.first_mut())
    {
        m.highlight = 1..5;
    }
    h.frame();

    // Press Enter in Replace input -> opens Replace All confirmation dialog with `query → replace`.
    h.click(Role::TextInput, "全局替换");
    h.key(Key::Enter);
    h.frame();
    assert!(
        h.find(Role::Button, "确认替换").is_some(),
        "Enter in Global Replace input must open confirmation dialog"
    );
    assert!(
        h.all(Role::Label).into_iter().any(|el| {
            el.name()
                .is_some_and(|n| n.contains("「needle_00」 → 「beacon_00」"))
        }),
        "Global Replace confirmation dialog must show query → replacement preview"
    );
}

#[test]
fn ai_compact_ui_slash_command_collapsed_earlier_and_tool_round_limit_continue() {
    use floatsuite_app::state::{AiChatMessage, AiRole};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Local OpenAI-compatible mock server:
    // - Compaction requests (system prompt mentions "上下文压缩专家") return a compact summary.
    // - Tool-enabled chat requests return `list_files` tool calls for the first 2 calls (so
    //   `max_tool_rounds = 2` hits the round limit), and return a final answer on call 3+.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ai server");
    let addr = listener.local_addr().expect("local addr");
    let tool_rounds_served = Arc::new(AtomicUsize::new(0));
    let tool_rounds_bg = Arc::clone(&tool_rounds_served);
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_len = None;
            let mut header_end = None;
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none()
                            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                        if let (Some(he), Some(cl)) = (header_end, content_len)
                            && buf.len() >= he + cl
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let body_str = header_end
                .map(|he| String::from_utf8_lossy(&buf[he..]).into_owned())
                .unwrap_or_default();

            let resp_json = if body_str.contains("上下文压缩专家") {
                serde_json::json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "## 压缩摘要\n- 目标：修复 auth 插件\n- 下一步：校验插件"
                        },
                        "finish_reason": "stop"
                    }]
                })
                .to_string()
            } else if body_str.contains("\"tools\"") {
                let n = tool_rounds_bg.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    serde_json::json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": format!("call_r{n}"),
                                    "type": "function",
                                    "function": {
                                        "name": "list_files",
                                        "arguments": "{}"
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    })
                    .to_string()
                } else {
                    serde_json::json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "已继续执行并完成所有检查。"
                            },
                            "finish_reason": "stop"
                        }]
                    })
                    .to_string()
                }
            } else {
                serde_json::json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "默认回复"
                        },
                        "finish_reason": "stop"
                    }]
                })
                .to_string()
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_json.len(),
                resp_json
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.global_dir.config.ai_base_url = format!("http://{addr}/v1");
    app.global_dir.config.ai_api_key = "sk-local-test".to_owned();
    app.global_dir.config.ai_model = "mock-model".to_owned();
    app.global_dir.config.ai_max_tool_rounds = 2;
    app.global_dir.config.ai_auto_compact_percent = 0;
    app.ai_panel_visible = true;

    // Seed 6 messages (4 verbose earlier messages + 2 concise tail messages) so manual
    // compaction keeps the 2 tail messages and collapses the 4 verbose earlier messages.
    let pad = "详细抓包分析内容与插件排查记录。".repeat(40);
    for i in 1..=6u64 {
        let role = if i % 2 == 1 {
            AiRole::User
        } else {
            AiRole::Assistant
        };
        let text = if i <= 4 {
            format!("历史消息 #{i}：{pad}")
        } else {
            format!("最近消息 #{i}：简短跟进")
        };
        app.ai.messages.push(AiChatMessage {
            id: i,
            role,
            content: text.clone(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: if role == AiRole::User {
                text
            } else {
                String::new()
            },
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
    app.ai.next_msg_id = 6;

    let mut h = Harness::with(Setup::new().size(1280, 780), app);
    h.frame();
    h.frame();

    let usage_before = h.app.ai_context_usage();

    // 1) Open context ring popover and click "压缩上下文" button.
    let ring_el = h
        .all(Role::Canvas)
        .into_iter()
        .chain(h.all(Role::Image))
        .find(|el| {
            el.name()
                .is_some_and(|n| n.contains("上下文") && n.contains("tokens"))
        })
        .expect("context usage ring must be rendered");
    let ring_rect = ring_el.rect();
    h.click_at((
        ring_rect.x + ring_rect.w * 0.5,
        ring_rect.y + ring_rect.h * 0.5,
    ));
    h.frame();
    assert!(
        h.find(Role::Button, "压缩上下文").is_some(),
        "context usage popover must expose 压缩上下文 button"
    );
    h.click(Role::Button, "压缩上下文");
    h.frame();

    let deadline = Instant::now() + Duration::from_secs(5);
    while h.app.ai.compacting {
        assert!(Instant::now() < deadline, "compaction timed out");
        h.app.poll_backend();
        h.frame();
        std::thread::sleep(Duration::from_millis(15));
    }
    h.app.poll_backend();
    h.frame();

    assert!(
        h.app.latest_compact_index().is_some(),
        "compact checkpoint must be inserted into ai.messages"
    );
    let usage_after = h.app.ai_context_usage();
    assert!(
        usage_after.history_tokens < usage_before.history_tokens,
        "history_tokens must drop after compaction: before={}, after={}",
        usage_before.history_tokens,
        usage_after.history_tokens
    );

    // 2) Verify collapsed earlier messages divider button & summary card toggle work.
    assert!(
        h.find(Role::Button, "切换已压缩较早消息").is_some(),
        "collapsed earlier messages toggle button must render"
    );
    assert!(!h.app.ai.compact_earlier_expanded);
    h.click(Role::Button, "切换已压缩较早消息");
    h.frame();
    assert!(
        h.app.ai.compact_earlier_expanded,
        "clicking earlier-messages toggle must expand earlier messages"
    );
    h.click(Role::Button, "切换已压缩较早消息");
    h.frame();
    assert!(!h.app.ai.compact_earlier_expanded);

    assert!(
        h.find(Role::Button, "切换上下文摘要").is_some(),
        "compact summary card toggle must render"
    );
    h.click(Role::Button, "切换上下文摘要");
    h.frame();
    let cidx = h.app.latest_compact_index().unwrap();
    assert!(
        h.app.ai.messages[cidx].compact_expanded,
        "clicking summary toggle must expand compact summary"
    );

    // 3) Type `/compact 重点保留插件` in AI composer and press Enter -> triggers compaction cleanly.
    let compact_count_before_slash = h
        .app
        .ai
        .messages
        .iter()
        .filter(|m| m.role == AiRole::Compact)
        .count();
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.app.ai.input = "/compact 重点保留插件".to_owned();
    h.frame();
    h.key(Key::Enter);
    h.frame();
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.app.ai.compacting {
        assert!(Instant::now() < deadline, "/compact timed out");
        h.app.poll_backend();
        h.frame();
        std::thread::sleep(Duration::from_millis(15));
    }
    h.app.poll_backend();
    h.frame();
    let compact_count_after_slash = h
        .app
        .ai
        .messages
        .iter()
        .filter(|m| m.role == AiRole::Compact)
        .count();
    assert_eq!(
        compact_count_after_slash,
        compact_count_before_slash + 1,
        "/compact slash command must insert a new compact checkpoint instead of sending a chat message"
    );
    assert!(
        !h.app
            .ai
            .messages
            .iter()
            .any(|m| m.role == AiRole::User && m.content.starts_with("/compact")),
        "/compact must not be stored as a user chat message"
    );

    // 4) Exhaust max_tool_rounds (= 2) -> verify inline notice strip + one-click "继续执行" button.
    h.app.send_ai_prompt("请递归检查工作区文件".to_owned(), None);
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.app.ai.sending {
        assert!(Instant::now() < deadline, "tool round limit turn timed out");
        h.app.poll_backend();
        h.frame();
        std::thread::sleep(Duration::from_millis(15));
    }
    h.app.poll_backend();
    h.frame();
    assert!(
        h.app.ai.hit_tool_round_limit,
        "exhausting max_tool_rounds=2 must set hit_tool_round_limit"
    );
    assert_eq!(h.app.ai.last_rounds_used, 2);
    assert!(
        h.find(Role::Button, "继续执行").is_some(),
        "hitting tool round limit must show one-click 继续执行 button"
    );

    // Click "继续执行" -> clears limit flag and completes cleanly on round 3.
    h.click(Role::Button, "继续执行");
    h.frame();
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.app.ai.sending {
        assert!(Instant::now() < deadline, "continue turn timed out");
        h.app.poll_backend();
        h.frame();
        std::thread::sleep(Duration::from_millis(15));
    }
    h.app.poll_backend();
    h.frame();
    assert!(!h.app.ai.hit_tool_round_limit);
    assert!(
        h.app
            .ai
            .messages
            .last()
            .is_some_and(|m| m.content.contains("已继续执行并完成所有检查")),
        "clicking 继续执行 must dispatch follow-up turn and receive final answer"
    );

    // 5) Auto-compaction before sending a user turn when context exceeds auto_compact_percent.
    h.app.new_ai_session();
    h.app.global_dir.config.ai_auto_compact_percent = 50;
    h.app.ai.model_info = Some(floatsuite_app::backend::AiModelInfo {
        provider: "mock".to_owned(),
        id: "mock-model".to_owned(),
        name: "Mock".to_owned(),
        reasoning: false,
        reasoning_options: Vec::new(),
        temperature: true,
        tool_call: true,
        limit_context: Some(2_000),
        limit_output: Some(1_000),
        cost_input: None,
        cost_output: None,
        modalities_input: Vec::new(),
        modalities_output: Vec::new(),
    });
    for i in 1..=6u64 {
        let role = if i % 2 == 1 {
            AiRole::User
        } else {
            AiRole::Assistant
        };
        let text = format!("长记录 #{i}：{}", "抓包分析详情。".repeat(30));
        h.app.ai.messages.push(AiChatMessage {
            id: 100 + i,
            role,
            content: text.clone(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: if role == AiRole::User { text } else { String::new() },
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
    h.app.ai.next_msg_id = 110;
    h.app.send_ai_prompt("继续排查下一个接口".to_owned(), None);
    assert!(
        h.app.ai.compacting,
        "sending above auto_compact_percent threshold with >=6 messages must auto-compact first"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.app.ai.compacting || h.app.ai.sending {
        assert!(Instant::now() < deadline, "auto-compact + send timed out");
        h.app.poll_backend();
        h.frame();
        std::thread::sleep(Duration::from_millis(15));
    }
    h.app.poll_backend();
    h.frame();
    let compact_idx = h
        .app
        .latest_compact_index()
        .expect("auto-compaction must insert compact checkpoint");
    let compact_msg = &h.app.ai.messages[compact_idx];
    assert!(
        compact_msg.compact_auto && compact_msg.compact_tokens_before > 0,
        "auto-compaction must record Pi-style token stats inline on AiRole::Compact: {compact_msg:?}"
    );
    assert!(
        h.app.ai.compact_notice.is_none(),
        "auto-compaction should render inline in timeline without a dismissible notice banner"
    );
    assert!(
        h.app
            .ai
            .messages
            .iter()
            .any(|m| m.role == AiRole::User && m.content == "继续排查下一个接口"),
        "pending user message must be dispatched seamlessly after auto-compaction"
    );
}

#[test]
fn settings_allow_exec_toggle_and_plugins_home_dir_and_exec_store_badge() {
    use floatsuite_app::state::{PluginsTabView, SettingsSection};
    use floatsuite_plugin::{RegistryIndex, RegistryIndexEntry, RegistryPluginEntry};

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("mkdir ws");

    let mut h = Harness::with(
        Setup::new().size(1280, 900),
        FloatSuiteApp::new_headless_for_test(Some(root)),
    );
    h.app.trust_current_workspace();
    h.frame();

    // 1) Settings -> 插件控制 exposes `runtime.allow_exec` (default true) and live-syncs to PluginManager
    assert!(
        h.app.backend.plugin_manager().runtime_config().allow_exec,
        "allow_exec must default to true (intentionally open)"
    );
    h.app.open_settings_tab(SettingsSection::Plugins);
    h.frame();

    assert!(
        h.find(Role::Switch, "TOML runtime.allow_exec").is_some(),
        "Settings -> 插件控制 must expose TOML runtime.allow_exec switch"
    );
    h.click(Role::Switch, "TOML runtime.allow_exec");
    h.frame();

    assert!(
        !h.app.global_dir.config.plugin_runtime.allow_exec,
        "toggling runtime.allow_exec must persist to global config"
    );
    assert!(
        !h.app.backend.plugin_manager().runtime_config().allow_exec,
        "toggling runtime.allow_exec must immediately propagate to PluginManager"
    );

    // 2) Plugins tab: selected plugin shows "打开插件家目录" button, clicking creates ~/.floatsuite/plugin-home/<id>
    h.app.open_plugins_tab();
    h.frame();
    if h.app.plugins.list.is_empty() {
        h.app.create_plugin_from_template(0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while h.app.plugins.list.is_empty() && std::time::Instant::now() < deadline {
            h.app.poll_backend();
            h.frame();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    let selected_pid = h
        .app
        .plugins
        .list
        .first()
        .map(|p| p.manifest.id.clone())
        .expect("at least one plugin loaded");
    h.app.open_plugins_tab();
    h.app.plugins.selected_id = Some(selected_pid.clone());
    h.frame();

    let open_home_label = format!("打开插件家目录 {selected_pid}");
    assert!(
        h.find(Role::Button, open_home_label.as_str()).is_some(),
        "selected plugin detail must render '{open_home_label}' button"
    );
    h.click(Role::Button, open_home_label.as_str());
    h.frame();

    let expected_home = h.app.global_dir.plugin_home_for(&selected_pid);
    assert!(
        expected_home.is_dir(),
        "clicking 打开家目录 must ensure plugin home directory exists on disk: {}",
        expected_home.display()
    );

    // 3) Plugin Store renders "本机命令 · 慎用" danger badge for plugins with `exec` capability
    h.app.plugins.store.view = PluginsTabView::Store;
    h.app.plugins.store.index = Some(RegistryIndex {
        schema_version: 1,
        generated_at: "2027-01-01T00:00:00Z".to_owned(),
        plugins: vec![RegistryIndexEntry {
            entry: RegistryPluginEntry {
                id: "cli-exec-demo".to_owned(),
                repo: "fb0sh/floatsuite-cli-exec-demo".to_owned(),
                commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                version: "1.0.0".to_owned(),
                display_name: "CLI Exec Demo".to_owned(),
                description: "Demo plugin using exec and home".to_owned(),
                author: "fb0sh".to_owned(),
                ..Default::default()
            },
            sha256: "deadbeef".to_owned(),
            capabilities: vec!["ui".to_owned(), "home".to_owned(), "exec".to_owned()],
            verified_at: "2027-01-01T00:00:00Z".to_owned(),
        }],
    });
    h.frame();

    assert!(
        h.find(Role::Label, "本机命令 · 慎用").is_some(),
        "Plugin Store card must render '本机命令 · 慎用' badge for exec capability"
    );
    assert!(
        h.find(Role::Label, "插件家目录").is_some(),
        "Plugin Store card must render '插件家目录' badge for home capability"
    );
}

#[test]
fn plugin_diff_modal_ws_repeater_handoff_and_ws_store_badge() {
    use floatsuite_app::state::PluginsTabView;
    use floatsuite_plugin::{
        NewWsRepeaterSpec, OpenDiffSpec, PluginHostEvent, RegistryIndex, RegistryIndexEntry,
        RegistryPluginEntry,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("mkdir ws");

    let mut h = Harness::with(
        Setup::new().size(1280, 900),
        FloatSuiteApp::new_headless_for_test(Some(root.clone())),
    );
    h.app.trust_current_workspace();
    h.frame();

    // 1) PluginHostEvent::OpenDiff opens the reusable workbench Diff modal and closes cleanly via button
    h.app.apply_plugin_host_event(PluginHostEvent::OpenDiff(OpenDiffSpec {
        title: Some("响应差异对比".to_owned()),
        left_title: Some("Baseline".to_owned()),
        right_title: Some("Mutated".to_owned()),
        left: "HTTP/1.1 200 OK\nrole=guest\n".to_owned(),
        right: "HTTP/1.1 200 OK\nrole=admin\n".to_owned(),
    }));
    h.frame();

    assert!(
        h.app.plugin_diff_modal.is_some(),
        "OpenDiff host event must populate plugin_diff_modal"
    );
    assert!(
        h.find(Role::Button, "关闭差异对比弹窗").is_some(),
        "plugin_diff_modal must render '关闭差异对比弹窗' button"
    );
    h.click(Role::Button, "关闭差异对比弹窗");
    h.frame();
    assert!(
        h.app.plugin_diff_modal.is_none(),
        "clicking 关闭差异对比弹窗 must dismiss plugin_diff_modal"
    );

    // 2) PluginHostEvent::OpenWsRepeater creates a .ws file on disk and opens it in a WS Repeater tab
    h.app
        .apply_plugin_host_event(PluginHostEvent::OpenWsRepeater(NewWsRepeaterSpec {
            url: "wss://api.example.test:8443/live?token=1".to_owned(),
            headers: vec![("Origin".to_owned(), "https://api.example.test".to_owned())],
            subprotocols: vec!["v1".to_owned()],
            name: Some("live-feed".to_owned()),
        }));
    h.frame();

    let ws_path = root.join(".floatsuite/requests/001-live-feed.ws");
    assert!(
        ws_path.is_file(),
        "OpenWsRepeater must persist .ws file at {}",
        ws_path.display()
    );
    let raw_ws = fs::read_to_string(&ws_path).expect("read .ws");
    let parsed_ws = floatsuite_core::ws_file::parse_ws_file(&raw_ws).expect("parse .ws");
    assert_eq!(parsed_ws.target.scheme, "wss");
    assert_eq!(parsed_ws.target.host, "api.example.test");
    assert_eq!(parsed_ws.target.port, 8443);
    assert!(parsed_ws.head_text.contains("GET /live?token=1 HTTP/1.1"));
    assert!(parsed_ws.head_text.contains("Origin: https://api.example.test"));
    assert!(parsed_ws.head_text.contains("Sec-WebSocket-Protocol: v1"));
    let active_tab_id = h.app.active_tab_id.expect("active ws tab");
    assert!(
        h.app.ws_repeaters.contains_key(&active_tab_id),
        "OpenWsRepeater must activate the newly created WS Repeater tab"
    );

    // 3) Plugin Store renders "WebSocket" badge for plugins declaring/using WS hooks/APIs
    h.app.open_plugins_tab();
    h.app.plugins.store.view = PluginsTabView::Store;
    h.app.plugins.store.index = Some(RegistryIndex {
        schema_version: 1,
        generated_at: "2027-01-01T00:00:00Z".to_owned(),
        plugins: vec![RegistryIndexEntry {
            entry: RegistryPluginEntry {
                id: "ws-inspector".to_owned(),
                repo: "fb0sh/floatsuite-ws-inspector".to_owned(),
                commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                version: "1.0.0".to_owned(),
                display_name: "WS Inspector".to_owned(),
                description: "Inspects WebSocket frames".to_owned(),
                author: "fb0sh".to_owned(),
                ..Default::default()
            },
            sha256: "deadbeef".to_owned(),
            capabilities: vec!["ui".to_owned(), "ws".to_owned()],
            verified_at: "2027-01-01T00:00:00Z".to_owned(),
        }],
    });
    h.frame();

    assert!(
        h.find(Role::Label, "WebSocket").is_some(),
        "Plugin Store card must render 'WebSocket' badge for ws capability"
    );
}

#[test]
fn winc_magpie_updater_status_bar_about_settings_and_state_transitions() {
    use floatsuite_app::state::{AppUpdateStatus, SettingsSection, TabKind};
    use floatsuite_core::updater::{
        InstallTarget, ReleaseInfo, StagedUpdate, UpdateChannel, UpdateDelivery, UpdateMode,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("mkdir ws");

    let mut h = Harness::with(
        Setup::new().size(1280, 900),
        FloatSuiteApp::new_headless_for_test(Some(root)),
    );
    h.app.trust_current_workspace();
    h.frame();

    // 1) Factory defaults: auto_check = true, mode = Download (默认后台自动下载并提醒重启), channel = Stable, interval = 6h
    assert!(h.app.global_dir.config.updates.auto_check);
    assert_eq!(h.app.global_dir.config.updates.mode, UpdateMode::Download);
    assert_eq!(h.app.global_dir.config.updates.channel, UpdateChannel::Stable);
    assert_eq!(h.app.global_dir.config.updates.check_interval, "6h");

    // 2) Status bar update pill is completely hidden when Idle / UpToDate (Winc restraint)
    assert!(
        h.find(Role::Button, "状态栏更新按钮").is_none(),
        "status bar update pill must remain hidden when Idle"
    );

    // 3) Settings -> 关于与更新 renders About card, version copy, release notes, and TOML controls
    h.app.open_settings_tab(SettingsSection::Updates);
    h.frame();
    assert!(
        h.find(Role::Button, "立即检查更新").is_some(),
        "Settings -> 关于与更新 must render '立即检查更新' button"
    );
    assert!(
        h.find(Role::Button, "复制版本信息").is_some(),
        "Settings -> 关于与更新 must render '复制版本信息' button"
    );
    h.click(Role::Button, "复制版本信息");
    h.frame();
    assert!(
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("FloatSuite v") && m.contains("GPL-3.0-only")),
        "clicking 复制版本信息 must populate status message with version + license info, got {:?}",
        h.app.status_message
    );

    // About page renders dual-license controls (GPL-3.0 + Commercial) and Root CA certificate section.
    assert!(
        h.find(Role::Button, "查看 GPL-3.0 协议").is_some(),
        "About page must render GPL-3.0 license link button"
    );
    assert!(
        h.find(Role::Button, "查看商业授权说明").is_some(),
        "About page must render Commercial License button"
    );
    assert!(
        h.find(Role::Button, "复制商业授权联系邮箱").is_some(),
        "About page must render copy commercial contact email button"
    );
    assert!(
        h.find(Role::Button, "从关于页导出 CA 证书").is_some(),
        "About page must render Export CA Certificate button"
    );
    h.click(Role::Button, "复制商业授权联系邮箱");
    h.frame();
    assert!(
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("fb0sh@outlook.com")),
        "clicking 复制邮箱 must copy commercial contact email, got {:?}",
        h.app.status_message
    );

    // Generating the local Root CA populates the cached SHA-256 fingerprint and reveals "复制 Root CA 指纹".
    h.app.backend.ensure_ca().expect("generate local root CA");
    h.frame();
    let expected_fp = h
        .app
        .backend
        .ca_cert_sha256()
        .expect("CA SHA-256 fingerprint cached after ensure_ca")
        .to_owned();
    assert_eq!(expected_fp.split(':').count(), 32);
    assert!(
        h.find(Role::Button, "复制 Root CA 指纹").is_some(),
        "About page must reveal Copy Root CA Fingerprint button once CA exists"
    );
    h.click(Role::Button, "复制 Root CA 指纹");
    h.frame();
    assert!(
        h.app
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains(&expected_fp)),
        "clicking 复制指纹 must copy cached SHA-256 fingerprint, got {:?}",
        h.app.status_message
    );

    // Clicking "打开更新日志" opens singleton TabKind::ReleaseNotes
    h.click(Role::Button, "打开更新日志");
    h.frame();
    let active_kind = h.app.active_tab_id.and_then(|id| {
        h.app.tabs.iter().find(|t| t.id == id).map(|t| t.kind)
    });
    assert_eq!(active_kind, Some(TabKind::ReleaseNotes));

    // Switch back to Settings -> 关于与更新 and test full Winc/Magpie update state transitions
    h.app.open_settings_tab(SettingsSection::Updates);
    let fake_bin = tmp.path().join("floatsuite");
    fs::write(&fake_bin, b"old").unwrap();
    h.app.updater.delivery = UpdateDelivery::SelfReplace(InstallTarget::StandaloneBinary(fake_bin.clone()));

    let release = ReleaseInfo {
        version: "9.9.9".to_owned(),
        tag: "v9.9.9".to_owned(),
        prerelease: false,
        notes: "### Highlights\n- Winc + Magpie self-update".to_owned(),
        html_url: "https://github.com/fb0sh/FloatSuite/releases/tag/v9.9.9".to_owned(),
        asset_name: "floatsuite-linux-x86_64.tar.gz".to_owned(),
        asset_url: "https://github.com/fb0sh/FloatSuite/releases/download/v9.9.9/floatsuite-linux-x86_64.tar.gz".to_owned(),
        asset_sha256: "a".repeat(64),
        asset_size: Some(10_000_000),
        published_at: None,
    };

    // 4) Available -> lights up subtle status bar pill & About "立即更新" button (even if initial
    //    check left `asset_sha256` empty, SelfReplace still triggers in-app download rather than browser)
    let mut release_no_sum = release.clone();
    release_no_sum.asset_sha256.clear();
    h.app.updater.status = AppUpdateStatus::Available(Box::new(release_no_sum));
    h.frame();
    assert!(
        h.find(Role::Button, "状态栏更新按钮").is_some(),
        "status bar must render update pill when a new version is available"
    );
    assert!(
        h.find(Role::Button, "立即更新").is_some(),
        "About card must render '立即更新' button when SelfReplace delivery is available even before SHA256SUMS retry"
    );
    h.app.updater.status = AppUpdateStatus::Available(Box::new(release.clone()));
    h.frame();

    // 5) Downloading -> displays progress & cancel returns cleanly to Available
    let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    h.app.updater.download_cancel = Some(std::sync::Arc::clone(&cancel_flag));
    h.app.updater.status = AppUpdateStatus::Downloading {
        release: Box::new(release.clone()),
        downloaded: 4_200_000,
        total: Some(10_000_000),
        stage: "正在下载更新包...".to_owned(),
    };
    h.frame();
    assert_eq!(h.app.updater.download_percent(), Some(42));
    assert!(
        h.find(Role::Button, "取消更新下载").is_some(),
        "About card must render '取消更新下载' button while downloading"
    );
    h.click(Role::Button, "取消更新下载");
    h.frame();
    assert!(
        cancel_flag.load(std::sync::atomic::Ordering::Acquire),
        "cancelling download must trip cancellation flag"
    );
    assert!(
        matches!(h.app.updater.status, AppUpdateStatus::Available(_)),
        "cancelling download must revert status cleanly to Available"
    );

    // 6) Mirror failure -> surfaces both 重试 and 直连 GitHub 重试
    h.app.updater.status = AppUpdateStatus::Failed {
        release: Box::new(release.clone()),
        error: "镜像文件校验不匹配".to_owned(),
        used_mirror: Some("https://mirror.example/".to_owned()),
    };
    h.frame();
    assert!(
        h.find(Role::Button, "重试更新下载").is_some(),
        "Failed state must offer 重试 button"
    );
    assert!(
        h.find(Role::Button, "直连 GitHub 重试").is_some(),
        "Mirror failure must offer one-click '直连 GitHub 重试' button"
    );

    // 7) ReadyToRestart -> surfaces '重启以应用更新' in About & status bar pill
    h.app.updater.status = AppUpdateStatus::ReadyToRestart {
        release: Box::new(release),
        staged: Box::new(StagedUpdate {
            version: "9.9.9".to_owned(),
            target: InstallTarget::StandaloneBinary(fake_bin),
            staging_dir: tmp.path().join(".floatsuite-update"),
            staged_payload: tmp.path().join(".floatsuite-update/floatsuite.new"),
        }),
    };
    h.frame();
    assert!(
        h.find(Role::Button, "重启以应用更新").is_some(),
        "ReadyToRestart must render '重启以应用更新' button"
    );
    assert!(
        h.find(Role::Button, "状态栏更新按钮").is_some(),
        "ReadyToRestart must keep status bar restart pill visible"
    );
}

#[test]
fn plugin_diff_modal_narrow_window_escape_and_no_duplicate_heading() {
    use floatsuite_plugin::{OpenDiffSpec, PluginHostEvent};

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("mkdir ws");

    // Narrow 520x500 window must clamp modal width/height so controls never clip off-screen.
    let mut h = Harness::with(
        Setup::new().size(520, 500),
        FloatSuiteApp::new_headless_for_test(Some(root)),
    );
    h.app.trust_current_workspace();
    h.frame();

    h.app.apply_plugin_host_event(PluginHostEvent::OpenDiff(OpenDiffSpec {
        title: None,
        left_title: Some("Before".to_owned()),
        right_title: Some("After".to_owned()),
        left: "line-1\nline-2\n".to_owned(),
        right: "line-1\nline-2-changed\n".to_owned(),
    }));
    h.frame();

    let close_rect = h
        .find(Role::Button, "关闭差异对比弹窗")
        .expect("close button must render on narrow window")
        .rect();
    assert!(
        close_rect.x + close_rect.w <= 520.5 && close_rect.y + close_rect.h <= 500.5,
        "plugin_diff_modal close button must stay within 520x500 viewport, got {close_rect:?}"
    );
    // Title must NOT be duplicated as a second inner "差异对比" label inside the diff box.
    assert!(
        h.find(Role::Label, "差异对比").is_none(),
        "plugin_diff_modal must not render a duplicate inner '差异对比' label beneath the dialog title"
    );

    // Pressing Escape must dismiss plugin_diff_modal cleanly.
    h.key(cpui::Key::Escape);
    h.frame();
    assert!(
        h.app.plugin_diff_modal.is_none(),
        "Escape must close plugin_diff_modal and clear state"
    );
}

#[test]
fn open_ws_repeater_from_plugin_handles_ipv6_fragments_crlf_and_non_ascii_slug() {
    use floatsuite_plugin::{NewWsRepeaterSpec, PluginHostEvent};

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("mkdir ws");

    let mut h = Harness::with(
        Setup::new().size(1100, 760),
        FloatSuiteApp::new_headless_for_test(Some(root.clone())),
    );
    h.app.trust_current_workspace();
    h.frame();

    // IPv6 literal at default port + URL fragment + spaces/CRLF in URL & subprotocol + Chinese slug.
    h.app
        .apply_plugin_host_event(PluginHostEvent::OpenWsRepeater(NewWsRepeaterSpec {
            url: "wss://[::1]/chat room?a=1#ignored-frag".to_owned(),
            headers: vec![("X-Test".to_owned(), "ok".to_owned())],
            subprotocols: vec!["chat".to_owned(), "bad\r\nInjected: 1".to_owned()],
            name: Some("测试连接".to_owned()),
        }));
    h.frame();

    let ws_path = root.join(".floatsuite/requests/001-ws.ws");
    assert!(
        ws_path.is_file(),
        "non-ASCII slug must normalize cleanly to 001-ws.ws, not dashes"
    );
    let raw_ws = fs::read_to_string(&ws_path).expect("read .ws");
    let parsed = floatsuite_core::ws_file::parse_ws_file(&raw_ws).expect("parse .ws");
    assert_eq!(parsed.target.scheme, "wss");
    assert_eq!(parsed.target.host, "::1");
    assert_eq!(parsed.target.port, 443);
    assert!(
        parsed.head_text.contains("GET /chat%20room?a=1 HTTP/1.1"),
        "fragment must be stripped and space percent-encoded, got:\n{}",
        parsed.head_text
    );
    assert!(
        parsed.head_text.contains("Host: [::1]"),
        "IPv6 literal at default port must remain bracketed in Host header, got:\n{}",
        parsed.head_text
    );
    assert!(
        !parsed.head_text.contains("Injected:"),
        "CRLF-bearing subprotocol must be rejected, got:\n{}",
        parsed.head_text
    );
    assert!(
        parsed.head_text.contains("Sec-WebSocket-Protocol: chat"),
        "valid subprotocol must be preserved, got:\n{}",
        parsed.head_text
    );
}

#[test]
fn updater_guards_ready_to_restart_silent_bg_errors_cancel_seq_and_narrow_pill() {
    use floatsuite_app::state::{AppUpdateStatus, SettingsSection};
    use floatsuite_core::updater::{InstallTarget, ReleaseInfo, StagedUpdate, UpdateDelivery};

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("mkdir ws");

    let mut h = Harness::with(
        Setup::new().size(860, 640),
        FloatSuiteApp::new_headless_for_test(Some(root)),
    );
    h.app.trust_current_workspace();
    h.frame();

    let fake_bin = tmp.path().join("floatsuite");
    fs::write(&fake_bin, b"old").unwrap();
    h.app.updater.delivery =
        UpdateDelivery::SelfReplace(InstallTarget::StandaloneBinary(fake_bin.clone()));

    let long_notes: String = (1..=16)
        .map(|i| format!("- Change item {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let release = ReleaseInfo {
        version: "9.9.9".to_owned(),
        tag: "v9.9.9".to_owned(),
        prerelease: false,
        notes: long_notes,
        html_url: "https://github.com/fb0sh/FloatSuite/releases/tag/v9.9.9".to_owned(),
        asset_name: "floatsuite-linux-x86_64.tar.gz".to_owned(),
        asset_url: "https://github.com/fb0sh/FloatSuite/releases/download/v9.9.9/floatsuite-linux-x86_64.tar.gz".to_owned(),
        asset_sha256: "b".repeat(64),
        asset_size: Some(20_000_000),
        published_at: None,
    };

    // 1) Background check with invalid mirror must NOT clobber Idle into CheckFailed,
    //    while manual check surfaces CheckFailed.
    h.app.global_dir.config.updates.mirror_url = "ftp://invalid.mirror".to_owned();
    h.app.start_update_check(false);
    assert_eq!(
        h.app.updater.status,
        AppUpdateStatus::Idle,
        "background auto-check validation error must stay unobtrusive"
    );
    h.app.start_update_check(true);
    assert!(
        matches!(h.app.updater.status, AppUpdateStatus::CheckFailed(_)),
        "manual check validation error must surface CheckFailed"
    );
    h.app.global_dir.config.updates.mirror_url.clear();

    // 2) cancel_update_download must increment download_seq so stale progress/finish events drop.
    let seq_before = h.app.updater.download_seq;
    h.app.updater.status = AppUpdateStatus::Downloading {
        release: Box::new(release.clone()),
        downloaded: 5_000_000,
        total: Some(20_000_000),
        stage: "正在下载...".to_owned(),
    };
    h.app.cancel_update_download();
    assert_ne!(
        h.app.updater.download_seq, seq_before,
        "cancel_update_download must advance download_seq"
    );
    assert!(matches!(h.app.updater.status, AppUpdateStatus::Available(_)));

    // 3) >12-line release notes show truncation indicator in Settings -> 关于与更新,
    //    and narrow 860px status bar pill stays inside viewport across all active update states.
    h.app.open_settings_tab(SettingsSection::Updates);
    h.frame();
    assert!(
        h.find(Role::Label, "…（点击「发布页」查看完整更新说明）")
            .is_some(),
        "notes longer than 12 lines must display explicit truncation indicator"
    );
    let pill_avail = h
        .find(Role::Button, "状态栏更新按钮")
        .expect("narrow status bar Available pill")
        .rect();
    assert!(
        pill_avail.x + pill_avail.w <= 860.5,
        "Available pill must fit inside 860px window: {pill_avail:?}"
    );

    // 4) ReadyToRestart must NOT be overwritten by start_update_check.
    h.app.updater.status = AppUpdateStatus::ReadyToRestart {
        release: Box::new(release),
        staged: Box::new(StagedUpdate {
            version: "9.9.9".to_owned(),
            target: InstallTarget::StandaloneBinary(fake_bin),
            staging_dir: tmp.path().join(".floatsuite-update"),
            staged_payload: tmp.path().join(".floatsuite-update/floatsuite.new"),
        }),
    };
    h.app.start_update_check(true);
    assert!(
        matches!(h.app.updater.status, AppUpdateStatus::ReadyToRestart { .. }),
        "start_update_check must never discard a verified ReadyToRestart staged update"
    );
    h.frame();
    let pill_ready = h
        .find(Role::Button, "状态栏更新按钮")
        .expect("narrow status bar ReadyToRestart pill")
        .rect();
    assert!(
        pill_ready.x + pill_ready.w <= 860.5,
        "ReadyToRestart pill must fit inside 860px window: {pill_ready:?}"
    );
}
