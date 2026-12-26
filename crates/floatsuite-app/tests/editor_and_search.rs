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
