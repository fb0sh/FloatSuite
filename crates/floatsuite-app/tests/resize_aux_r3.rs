use std::fs;
use std::time::{Duration, Instant};

use cpui::{Key, Shortcut};
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::FloatSuiteApp;
use floatsuite_app::state::{MarkdownViewMode, SidebarMode, TabKind};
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
// 1. Find Bar bounds at narrow (~380px) and wide editor panes (#136 #1)
// ---------------------------------------------------------------------------

#[test]
fn find_bar_narrow_380px_no_clipping_and_replace_visible() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("narrow.rs");
    fs::write(
        &path,
        "let alpha = 1;\nlet alpha = 2;\nlet alpha = 3;\nlet beta = 4;\n",
    )
    .expect("write narrow.rs");

    // 392x620 with sidebar collapsed => editor pane avail_w ≈ 380px (bar_w ≈ 352px < 430px -> narrow mode).
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.sidebar_visible = false;
    let mut h = Harness::with(Setup::new().size(392, 620), app);
    h.app.open_path(path);
    h.frame();
    h.frame();

    let fid = active_file_id(&h.app);
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.find.open = true;
        f.find.replace_open = true;
        f.find.query = "alpha".to_owned();
        f.find.cache_valid = false;
    }
    h.frame();
    h.frame();

    let editor_rect = h
        .find(Role::MultilineTextInput, "文件内容 narrow.rs")
        .expect("editor canvas")
        .rect();
    let editor_right = editor_rect.x + editor_rect.w;
    assert!(
        (360.0..=400.0).contains(&editor_rect.w),
        "expected ~380px editor pane, got w={}",
        editor_rect.w
    );

    let find_input = h
        .find(Role::TextInput, "文件内查找")
        .expect("find input")
        .rect();
    let close_btn = h
        .find(Role::Button, "关闭查找")
        .expect("close button")
        .rect();
    let prev_btn = h
        .find(Role::Button, "上一个匹配")
        .expect("prev button")
        .rect();
    let next_btn = h
        .find(Role::Button, "下一个匹配")
        .expect("next button")
        .rect();
    let case_btn = h
        .find(Role::Button, "区分大小写")
        .expect("case toggle")
        .rect();
    let replace_input = h
        .find(Role::TextInput, "文件内替换")
        .expect("replace input")
        .rect();
    let replace_one = h
        .find(Role::Button, "替换当前匹配")
        .expect("replace one")
        .rect();
    let replace_all = h
        .find(Role::Button, "全部替换")
        .expect("replace all")
        .rect();

    // Narrow 2-row mode must place option pills & prev/next BELOW row 1 (`关闭查找`).
    assert!(
        next_btn.y > close_btn.y + 10.0,
        "at ~380px editor width, find bar must wrap nav controls onto row 2 (close.y={}, next.y={})",
        close_btn.y,
        next_btn.y
    );
    assert!(
        case_btn.y > find_input.y + 10.0,
        "option pills must wrap onto row 2 in narrow mode"
    );

    // Every single control must stay strictly within the editor right edge with usable width.
    for (name, r) in [
        ("文件内查找", find_input),
        ("关闭查找", close_btn),
        ("上一个匹配", prev_btn),
        ("下一个匹配", next_btn),
        ("区分大小写", case_btn),
        ("文件内替换", replace_input),
        ("替换当前匹配", replace_one),
        ("全部替换", replace_all),
    ] {
        assert!(
            r.w > 10.0 && r.h > 10.0,
            "{name} must have non-collapsed size, got {r:?}"
        );
        assert!(
            r.x >= editor_rect.x - 1.0 && r.x + r.w <= editor_right + 1.0,
            "{name} ({r:?}) clipped outside editor bounds [{}, {}]",
            editor_rect.x,
            editor_right
        );
    }

    // Interactive check: clicking Next and Close still work cleanly in narrow mode.
    h.click(Role::Button, "下一个匹配");
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().find.current, Some(1));

    h.click(Role::Button, "关闭查找");
    h.frame();
    assert!(!h.app.files.get(&fid).unwrap().find.open);
}

#[test]
fn find_bar_wide_stays_single_row() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wide.rs");
    fs::write(&path, "let alpha = 1;\nlet alpha = 2;\n").expect("write wide.rs");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.sidebar_visible = false;
    let mut h = Harness::with(Setup::new().size(900, 620), app);
    h.app.open_path(path);
    h.frame();

    let fid = active_file_id(&h.app);
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.find.open = true;
        f.find.query = "alpha".to_owned();
        f.find.cache_valid = false;
    }
    h.frame();
    h.frame();

    let close_btn = h.find(Role::Button, "关闭查找").expect("close").rect();
    let next_btn = h.find(Role::Button, "下一个匹配").expect("next").rect();
    assert!(
        (close_btn.y - next_btn.y).abs() <= 4.0,
        "wide find bar should keep nav and close on the same row (close.y={}, next.y={})",
        close_btn.y,
        next_btn.y
    );
}

// ---------------------------------------------------------------------------
// 2. Markdown Split & Floating TOC bounds on narrow / short panes (#136 #14)
// ---------------------------------------------------------------------------

#[test]
fn markdown_split_narrow_pane_balanced_from_frame_one_no_table_overflow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("split_narrow.md");
    let doc = concat!(
        "# Architecture Overview\n\n",
        "| Service | Endpoint | Timeout | Owner |\n",
        "| --- | --- | --- | --- |\n",
        "| proxy-core | /api/v1/intercept/stream | 3000ms | networking |\n",
        "| history-db | /api/v1/history/search | 1500ms | storage |\n",
    );
    fs::write(&path, doc).expect("write split_narrow.md");

    // 460x640 with sidebar collapsed => split container ≈ 448px.
    // Previously `md_split_w` started stale at 720px, crushing preview to ~96px on frame 1.
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.sidebar_visible = false;
    let mut h = Harness::with(Setup::new().size(460, 640), app);
    h.app.open_path(path);
    let fid = active_file_id(&h.app);
    h.app.files.get_mut(&fid).unwrap().md_mode = MarkdownViewMode::Split;

    // Single frame check — `ui.available_width()` must converge immediately without 1-frame lag.
    h.frame();

    let src_rect = h
        .find(Role::MultilineTextInput, "文件内容 split_narrow.md")
        .expect("split source canvas")
        .rect();
    let divider_rect = h
        .find(Role::Image, "调整 Markdown 分栏宽度")
        .expect("split divider")
        .rect();

    // Left source pane must NOT be stuck at 720 * 0.48 = 346px; both panes stay ~200-230px.
    assert!(
        src_rect.w >= 140.0 && src_rect.w <= 250.0,
        "narrow split left pane must be balanced on frame 1, got w={}",
        src_rect.w
    );
    let preview_w = 455.0 - (divider_rect.x + divider_rect.w);
    assert!(
        preview_w >= 180.0,
        "narrow split right preview pane must not be crushed, got preview_w={preview_w} (divider={divider_rect:?})"
    );
    assert!(
        divider_rect.x + divider_rect.w < 460.0,
        "split divider must lie inside viewport, got {divider_rect:?}"
    );
}

#[test]
fn markdown_toc_clamps_height_on_short_viewport_and_truncates_long_headings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("long_toc.md");
    let long_heading = "Section 01 — Extremely Long Markdown Heading Title That Must Truncate Cleanly Inside 232px Floating TOC Card";
    let mut doc = format!("# {long_heading}\n\nIntro paragraph.\n\n");
    for i in 2..=24 {
        doc.push_str(&format!(
            "## Heading Item {i:02} With Detailed Subtitle Text\n\nBody paragraph {i}.\n\n"
        ));
    }
    fs::write(&path, doc).expect("write long_toc.md");

    // Wide enough to show TOC bars (>= 560px) but short (320px tall, e.g. bottom terminal open).
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.sidebar_visible = false;
    let mut h = Harness::with(Setup::new().size(860, 320), app);
    h.app.open_path(path);
    h.frame();
    h.frame();

    // Open floating TOC.
    h.click(Role::Button, "展开目录大纲");
    h.frame();
    h.frame();

    let toc_title = h.find(Role::Label, "目录大纲").expect("TOC title").rect();
    let close_toc = h.find(Role::Button, "收起目录").expect("close TOC").rect();
    assert!(
        close_toc.x + close_toc.w <= toc_title.x + 232.0 + 4.0,
        "TOC close button must remain inside 232px TOC card"
    );

    // Long heading TOC item must stay constrained inside the 232px TOC card (not overflow to 500px+).
    let long_item = h
        .find(Role::Button, long_heading)
        .expect("long TOC heading button")
        .rect();
    assert!(
        long_item.w <= 225.0,
        "TOC heading item must be constrained within 232px TOC card, got w={}",
        long_item.w
    );
    assert!(
        long_item.x + long_item.w <= 260.0,
        "TOC heading item must not overflow right edge of TOC card, got {long_item:?}"
    );

    // Verify the TOC card does not clip below the 320px viewport: all rendered/scrollable bounds
    // respect the clamped `max_h` (`<= pane_h - 40`), and Escape still dismisses cleanly.
    assert!(
        toc_title.y >= 0.0 && close_toc.y + close_toc.h < 320.0,
        "TOC header must stay within short viewport"
    );

    // Clicking the long heading item triggers jump_line (sets active heading).
    let fid = active_file_id(&h.app);
    h.click(Role::Button, long_heading);
    h.frame();
    assert_eq!(h.app.files.get(&fid).unwrap().md_active_heading, Some(1));

    // Escape closes TOC.
    h.key(Key::Escape);
    h.frame();
    assert!(h.find(Role::Label, "目录大纲").is_none());
}

// ---------------------------------------------------------------------------
// 3. Global Search Replace & Count Badges at 196px Sidebar Width (#136 #16)
// ---------------------------------------------------------------------------

#[test]
fn global_search_196px_sidebar_replace_and_count_badges_unclipped() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Disable background Site Map auto-backfill so the seeded History entry is not raced into
    // extra `.floatsuite/site/...` files while global search runs.
    let site_dir = dir.path().join(".floatsuite/site");
    fs::create_dir_all(&site_dir).expect("create site dir");
    fs::write(site_dir.join("scope.toml"), "mode = \"manual\"\n").expect("write scope.toml");

    let nested = dir
        .path()
        .join("deeply/nested/workspace/subdirectory/alpha");
    fs::create_dir_all(&nested).expect("create nested dir");
    let long_file = nested.join("very_long_configuration_filename_alpha_beta.rs");
    fs::write(
        &long_file,
        "const A: &str = \"needle_token\";\nconst B: &str = \"needle_token\";\nconst C: &str = \"needle_token\";\n",
    )
    .expect("write long_file");

    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    // Seed 1 History entry containing `needle_token` so ModuleHeader renders alongside FileHeader.
    let db_path = app.workspace.as_ref().unwrap().history_db_path();
    let store = HistoryStore::open(&db_path).expect("open history store");
    store
        .insert(NewHistoryEntry {
            timestamp_ms: 1_700_000_000_000,
            scheme: "https".to_owned(),
            host: "api.example.com".to_owned(),
            port: 443,
            method: "GET".to_owned(),
            path: "/v1/needle_token".to_owned(),
            query: String::new(),
            status_code: 200,
            mime_type: "application/json".to_owned(),
            duration_ms: 12,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: b"GET /v1/needle_token HTTP/1.1\r\nHost: api.example.com\r\n\r\n".to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}"
                .to_vec(),
            response_content_encoding: None,
        })
        .expect("insert history");
    drop(store);

    // Narrowest allowed sidebar width (196px) with Global Search + Replace open.
    app.sidebar_visible = true;
    app.sidebar_width = 196.0;
    app.sidebar_mode = SidebarMode::Search;
    app.global_search.replace_open = true;

    let mut h = Harness::with(Setup::new().size(1100, 720), app);
    h.frame();

    // Run global search for `needle_token`.
    h.click(Role::TextInput, "全局搜索");
    h.type_text("needle_token");
    h.shortcut(Shortcut::parse("enter").expect("enter"));
    wait_for_global_search(&mut h);
    h.frame();

    assert_eq!(
        h.app.global_search.results.len(),
        1,
        "query={:?}, results={:?}",
        h.app.global_search.query,
        h.app
            .global_search
            .results
            .iter()
            .map(|r| (&r.relative, r.matches.len()))
            .collect::<Vec<_>>()
    );
    assert_eq!(h.app.global_search.results[0].matches.len(), 3);
    assert_eq!(h.app.global_search.history_hits.len(), 1);

    // Measure actual sidebar right boundary from the sidebar splitter.
    let splitter = h
        .find(Role::Splitter, "侧栏宽度分隔条")
        .expect("sidebar splitter")
        .rect();
    let sidebar_right = splitter.x;
    assert!(
        sidebar_right <= 220.0,
        "expected narrow sidebar near 196px (+margin), got sidebar_right={sidebar_right}"
    );

    // 1) Replace input + `全部替换` button must both fit inside the 196px sidebar with zero clipping.
    let rep_input = h
        .find(Role::TextInput, "全局替换")
        .expect("global replace input")
        .rect();
    let rep_all_btn = h
        .find(Role::Button, "全局全部替换")
        .expect("global replace all button")
        .rect();
    assert!(
        rep_input.w >= 40.0,
        "global replace input must remain usable at 196px sidebar, got {rep_input:?}"
    );
    assert!(
        rep_all_btn.w >= 40.0 && rep_all_btn.x + rep_all_btn.w <= sidebar_right + 1.0,
        "全部替换 button ({rep_all_btn:?}) must not clip past sidebar right edge ({sidebar_right})"
    );

    // 2) Both ModuleHeader count badge (`1`) and FileHeader count badge (`3`) must stay strictly
    //    inside the sidebar card (never pushed off the right edge by long names/paths).
    let mod_header_label = h
        .find(Role::Label, "History 抓包历史")
        .expect("History module header label")
        .rect();
    let file_header_label = h
        .find(Role::Label, "very_long_configuration_filename_alpha_beta.rs")
        .expect("long file header label")
        .rect();

    let count_1 = h
        .all(Role::Label)
        .into_iter()
        .filter(|el| el.name() == Some("1"))
        .map(|el| el.rect())
        .find(|r| (r.y - mod_header_label.y).abs() < 12.0)
        .expect("ModuleHeader count badge `1` aligned with History header");
    let count_3 = h
        .all(Role::Label)
        .into_iter()
        .filter(|el| el.name() == Some("3"))
        .map(|el| el.rect())
        .find(|r| (r.y - file_header_label.y).abs() < 12.0)
        .expect("FileHeader count badge `3` aligned with long filename header");

    assert!(
        count_1.x + count_1.w <= sidebar_right - 4.0,
        "ModuleHeader count badge ({count_1:?}) clipped past sidebar right ({sidebar_right})"
    );
    assert!(
        count_3.x + count_3.w <= sidebar_right - 4.0,
        "FileHeader count badge ({count_3:?}) clipped past sidebar right ({sidebar_right})"
    );
    assert!(
        count_3.x > file_header_label.x,
        "FileHeader count badge must stay to the right of the filename"
    );
}
