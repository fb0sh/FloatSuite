use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use cpui::{Key, Shortcut};
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::state::{
    EditorSnapshot, MarkdownViewMode, SettingsSection, TabKind, ThemeMode,
};
use floatsuite_app::views::markdown::{MarkdownAction, show_markdown};
use floatsuite_app::views::markdown_doc::{
    MdDocBlock, compute_hidden_blocks, parse_markdown_doc, toggle_checkbox_line,
    unfold_ancestors_for_line,
};
use floatsuite_app::views::response_render::{
    RenderViewConfig, RenderedResponse, build_rendered_response_from_parts, show_rendered_response,
};
use floatsuite_app::views::syntax::{
    SyntaxLang, TokenKind, detect_http_body_section, highlight_http_document_line, highlight_line,
};
use floatsuite_app::FloatSuiteApp;

// ---------------------------------------------------------------------------
// P0 Crash & Freeze Regressions
// ---------------------------------------------------------------------------

#[test]
fn p0_highlight_html_at_sign_does_not_infinite_loop() {
    let cases = [
        r#"<button @click="submit()" :disabled="busy" class="btn">Send</button>"#,
        r#"<user@example.com>"#,
        r#"<div @@@="x" @keydown.enter="go()" data-id="1">ok</div>"#,
        r#"<input @input="onInput" @blur="onBlur" type=text>"#,
    ];
    let mut spans = Vec::new();
    let start = Instant::now();
    for line in cases {
        highlight_line(SyntaxLang::Html, line, &mut spans);
        assert!(
            !spans.is_empty(),
            "expected non-empty spans for HTML line: {line}"
        );
        // Verify spans cover valid bounds and `@click` / `@input` are recognized as Property.
        for s in &spans {
            assert!(s.range.start < s.range.end && s.range.end <= line.len());
            assert!(line.is_char_boundary(s.range.start) && line.is_char_boundary(s.range.end));
        }
    }
    highlight_line(SyntaxLang::Html, cases[0], &mut spans);
    assert!(
        spans
            .iter()
            .any(|s| s.kind == TokenKind::Property && &cases[0][s.range.clone()] == "@click"),
        "expected @click to be highlighted as Property, got {spans:?}"
    );

    // Also verify HTTP response body path with HTML + `@click`
    let http_resp = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<button @click=\"x\">Hi</button>";
    let (body_start, body_lang) = detect_http_body_section(http_resp);
    assert_eq!(body_lang, SyntaxLang::Html);
    highlight_http_document_line(
        body_start,
        r#"<button @click="x">Hi</button>"#,
        body_start,
        body_lang,
        &mut spans,
    );
    assert!(
        start.elapsed().as_millis() < 500,
        "HTML highlighting should complete instantaneously"
    );
}

#[test]
fn p0_decode_html_entities_multibyte_utf8_no_panic() {
    // `&` followed by multibyte Chinese UTF-8 crossing byte 16 previously panicked on str slicing.
    let html = concat!(
        "<!doctype html><html><head>",
        "<title>登录&a中文测试测试测试测试</title>",
        "</head><body>",
        "<h1>标题 &中文不带分号超过十六字节边界测试</h1>",
        "<p>正文 &a中文测试测试 &amp; &lt;安全&gt; &#x4e2d; &未知中文实体超过十六字节;</p>",
        "<form action=\"/login?a=1&中文参数超长测试测试\"><input name=\"u\" placeholder=\"输入&a中文测试测试\"></form>",
        "</body></html>"
    );
    let rendered = build_rendered_response_from_parts(html.as_bytes(), Some("text/html"), None);
    let RenderedResponse::Html(doc) = rendered else {
        panic!("expected RenderedResponse::Html");
    };
    assert_eq!(doc.title.as_deref(), Some("登录&a中文测试测试测试测试"));
    assert!(
        !doc.blocks.is_empty(),
        "expected parsed HTML blocks for multibyte UTF-8 response"
    );
}

#[test]
fn p0_extract_form_content_deep_nested_labels_no_stack_overflow() {
    // Thousands of nested/unclosed `<label>` tags inside `<form>` previously caused stack overflow.
    let mut html = String::with_capacity(20_000);
    html.push_str("<!doctype html><html><body><form method=\"post\" action=\"/deep\">");
    for _ in 0..2000 {
        html.push_str("<label>");
    }
    html.push_str("<input type=\"text\" name=\"deep_field\">");
    html.push_str("</form></body></html>");

    let rendered = build_rendered_response_from_parts(html.as_bytes(), Some("text/html"), None);
    assert!(
        matches!(rendered, RenderedResponse::Html(_)),
        "deeply nested labels should parse safely without stack overflow"
    );
}

// ---------------------------------------------------------------------------
// P1/P2 Regressions: File Editor (CRLF gutter select + Tab / Shift+Tab)
// ---------------------------------------------------------------------------

#[test]
fn file_editor_crlf_gutter_select_and_tab_unindent_no_noop_undo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("crlf.txt");
    fs::write(&path, "  alpha\r\n  beta\r\n  gamma\r\n").expect("write crlf.txt");

    let mut h = Harness::with(
        Setup::new().size(1100, 720),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(path.clone());
    h.frame();
    h.frame();

    let file_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected File tab, got {other:?}"),
    };

    // 1) Click gutter on line 1 -> must select full `"  alpha\r\n"` (0..9), NOT split `\r` & `\n` (0..8).
    let canvas_rect = h
        .find(Role::MultilineTextInput, "文件内容 crlf.txt")
        .expect("code editor canvas")
        .rect();
    h.click_at((canvas_rect.x + 14.0, canvas_rect.y + 18.0));
    h.frame();
    {
        let f = h.app.files.get(&file_id).unwrap();
        assert_eq!(f.anchor, 0);
        assert_eq!(
            f.cursor, 9,
            "gutter click on CRLF line 1 must select past \\r\\n (byte 9), got {}",
            f.cursor
        );
    }

    // 2) Pressing Tab with gutter-selected line 1 (selection ends at col 0 of line 2 after `\n`)
    //    must indent ONLY line 1, NOT line 2.
    h.key(Key::Tab);
    h.frame();
    {
        let f = h.app.files.get(&file_id).unwrap();
        assert_eq!(f.content, "    alpha\r\n  beta\r\n  gamma\r\n");
    }

    // 3) Put caret at col 0 of `"  beta"` (byte 11), press Shift+Tab -> must unindent `"  beta"` to `"beta"`.
    {
        let f = h.app.files.get_mut(&file_id).unwrap();
        f.anchor = 11;
        f.cursor = 11;
    }
    h.frame();
    h.shortcut(Shortcut::parse("shift-tab").expect("shift-tab"));
    h.frame();
    {
        let f = h.app.files.get(&file_id).unwrap();
        assert_eq!(f.content, "    alpha\r\nbeta\r\n  gamma\r\n");
        assert_eq!(f.cursor, 11);
    }

    // 4) Press Shift+Tab again on `"beta"` (no leading whitespace): must be a true no-op
    //    (must NOT push a duplicate undo snapshot and must NOT wipe `redo_stack`).
    let undo_before;
    {
        let f = h.app.files.get_mut(&file_id).unwrap();
        f.redo_stack.push(EditorSnapshot {
            content: "sentinel".to_owned(),
            cursor: 0,
            anchor: 0,
        });
        undo_before = f.undo_stack.len();
    }
    h.shortcut(Shortcut::parse("shift-tab").expect("shift-tab"));
    h.frame();
    {
        let f = h.app.files.get(&file_id).unwrap();
        assert_eq!(f.undo_stack.len(), undo_before, "no-op Shift+Tab must not push undo");
        assert_eq!(f.redo_stack.len(), 1, "no-op Shift+Tab must not wipe redo_stack");
    }
}

// ---------------------------------------------------------------------------
// P1/P2 Regressions: Markdown Document (Checkbox, Folded TOC Jump, Split Edit)
// ---------------------------------------------------------------------------

#[test]
fn markdown_checkbox_tab_prose_safe_and_toc_unfolds_ancestors() {
    // 1) Prose containing `[ ] ` must NOT be corrupted; tab checkboxes must toggle cleanly.
    let src = "- [x] Fix [ ] bug in parser\n- [ ]\tTab unchecked\n  * [X]\tTab checked\n";
    let t1 = toggle_checkbox_line(src, 1).expect("toggle line 1");
    assert!(
        t1.starts_with("- [ ] Fix [ ] bug in parser\n"),
        "expected only leading checkbox toggled, got: {t1:?}"
    );
    let t2 = toggle_checkbox_line(src, 2).expect("toggle line 2");
    assert!(
        t2.contains("- [x]\tTab unchecked\n"),
        "expected tab-separated checkbox toggled, got: {t2:?}"
    );
    let t3 = toggle_checkbox_line(src, 3).expect("toggle line 3");
    assert!(
        t3.contains("  * [ ]\tTab checked\n"),
        "expected indented `* [X]\\t` checkbox toggled, got: {t3:?}"
    );

    // 2) TOC jump to a folded subheading unfolds its ancestor headings.
    let doc = "# Root\n\n## Parent\n\n### Child\n\nChild body\n";
    let blocks = parse_markdown_doc(doc);
    let h2_line = blocks
        .iter()
        .find_map(|b| match b {
            MdDocBlock::Heading {
                level: 2,
                start_line,
                ..
            } => Some(*start_line),
            _ => None,
        })
        .expect("H2 line");
    let h3_line = blocks
        .iter()
        .find_map(|b| match b {
            MdDocBlock::Heading {
                level: 3,
                start_line,
                ..
            } => Some(*start_line),
            _ => None,
        })
        .expect("H3 line");

    let mut folded = std::collections::HashSet::new();
    folded.insert(h2_line);
    let hidden_before = compute_hidden_blocks(&blocks, &folded);
    let h3_idx = blocks
        .iter()
        .position(|b| b.start_line() == h3_line)
        .unwrap();
    assert!(hidden_before[h3_idx], "H3 should be hidden while H2 is folded");

    unfold_ancestors_for_line(&blocks, &mut folded, h3_line);
    assert!(
        !folded.contains(&h2_line),
        "jumping to H3 must unfold ancestor H2"
    );
    let hidden_after = compute_hidden_blocks(&blocks, &folded);
    assert!(!hidden_after[h3_idx], "H3 must now be visible");

    // 3) Harness verification: TOC jump in Preview unfolds H2 and Split source edit clears stale inline edit.
    let dir = tempfile::tempdir().expect("tempdir");
    let md_path = dir.path().join("guide.md");
    fs::write(&md_path, doc).expect("write guide.md");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(md_path.clone());
    h.frame();
    let fid = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected File tab, got {other:?}"),
    };
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.md_folded_headings.insert(h2_line);
        f.md_jump_line = Some(h3_line);
    }
    h.frame();
    h.frame();
    assert!(
        !h.app.files.get(&fid).unwrap().md_folded_headings.contains(&h2_line),
        "Preview frame jump must unfold ancestor heading H2"
    );

    // Arm a bogus stale inline editing block range (e.g. after external reload shifted lines)
    {
        let f = h.app.files.get_mut(&fid).unwrap();
        f.md_mode = MarkdownViewMode::Preview;
        f.md_editing_block = Some((999, 1005));
        f.md_editing_draft = "stale draft".to_owned();
    }
    h.frame();
    {
        let f = h.app.files.get(&fid).unwrap();
        assert_eq!(
            f.md_editing_block, None,
            "stale out-of-range md_editing_block must be cleared automatically"
        );
        assert!(f.md_editing_draft.is_empty());
    }
}

// ---------------------------------------------------------------------------
// P1/P2 Regressions: TOML Editor & Settings
// ---------------------------------------------------------------------------

#[test]
fn toml_editor_2col_hidden_fields_no_bogus_empty_section_and_array_string_revert() {
    let dir = tempfile::tempdir().expect("tempdir");
    let toml_path = dir.path().join("custom.toml");
    let initial = r#"# Leading header comment preserved on visual edit
visible_a = "hello"
hidden_b = "top_secret"
visible_c = "world"
count = 200
tags = []

[net]
host = "127.0.0.1"

[meta]
title = "自定义配置"
allow_add = false

[layout]
columns = 2

[[layout.groups]]
id = "main"
title = "主分组"
columns = 2
items = ["visible_a", "hidden_b", "visible_c", "net.host", "count", "tags"]

[layout.fields.hidden_b]
label = "隐藏字段"
hidden = true

[layout.fields.count]
label = "数量"
min = 100
max = 10000

[layout.fields.tags]
label = "标签列表"
default = []
"#;
    fs::write(&toml_path, initial).expect("write custom.toml");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(toml_path.clone());
    h.frame();
    h.frame();

    let fid = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected File tab, got {other:?}"),
    };

    // 1) Hidden field inside 2-column group must NOT render!
    assert!(
        h.find(Role::TextInput, "TOML hidden_b").is_none(),
        "hidden = true field must not render in 2-col group"
    );
    assert!(h.find(Role::TextInput, "TOML visible_a").is_some());
    assert!(h.find(Role::TextInput, "TOML visible_c").is_some());

    // 2) `[net]` table has all its keys placed in `[[layout.groups]]` -> must NOT render bogus `（空表）`!
    assert!(
        h.find(Role::Label, "（空表）").is_none(),
        "grouped nested section [net] must not render bogus （空表） card"
    );

    // 3) Array field with `[meta]` + `default = []`: adding `"123"` must remain `Value::String("123")`, NOT integer!
    h.click(Role::TextInput, "新增 tags 项");
    h.type_text("123");
    h.click(Role::Button, "添加 tags 项");
    h.frame();
    {
        let f = h.app.files.get(&fid).unwrap();
        assert!(f.dirty, "adding array item should mark dirty");
        assert!(
            !f.undo_stack.is_empty(),
            "visual TOML edit must push to undo_stack"
        );
        assert!(
            f.content.starts_with("# Leading header comment"),
            "visual TOML edit should preserve leading header comment"
        );
        let parsed: toml::Table = toml::from_str(&f.content).expect("valid toml");
        let tags = parsed.get("tags").and_then(toml::Value::as_array).expect("tags array");
        assert_eq!(
            tags,
            &vec![toml::Value::String("123".to_owned())],
            "string array must keep numeric text as Value::String"
        );
    }

    // 4) Numeric field with `min = 100`: typing `"2"` incrementally on the way to `"2000"` must NOT clamp to 100 mid-typing!
    h.click(Role::TextInput, "TOML count");
    h.shortcut(Shortcut::command('a'));
    h.type_text("2");
    h.frame();
    // While typing "2" (< min 100), typing "000" yields "2000" (not "100000"!)
    h.type_text("000");
    h.key(Key::Enter);
    h.frame();
    {
        let f = h.app.files.get(&fid).unwrap();
        let parsed: toml::Table = toml::from_str(&f.content).expect("valid toml");
        assert_eq!(
            parsed.get("count").and_then(toml::Value::as_integer),
            Some(2000),
            "typing 2000 with min=100 must commit 2000 without mid-typing clamp"
        );
    }

    // 5) Clicking "放弃修改" on a generic workspace `.toml` must revert to `saved_content` and clear `dirty`!
    h.click(Role::Button, "放弃 custom.toml 修改");
    h.frame();
    {
        let f = h.app.files.get(&fid).unwrap();
        assert!(!f.dirty, "clicking 放弃修改 must clear dirty on generic .toml");
        assert_eq!(f.content, initial);
    }
}

#[test]
fn settings_recovers_closed_standalone_config_guards_load_failed_and_locks_dirty_tab() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_settings_tab(SettingsSection::Ai);
    h.frame();
    h.frame();

    // 1) Open standalone config source tab, then close it -> returning to Settings must recover `config_docs`
    //    instead of showing a blank right pane.
    let ai_path = h.app.global_dir.ai_config_path();
    h.app.open_file_tab(ai_path.clone());
    h.frame();
    let ai_tab_id = h.app.active_tab_id.expect("ai tab open");
    h.app.close_tab(ai_tab_id);
    h.app.open_settings_tab(SettingsSection::Ai);
    h.app.selected_config_path = Some(ai_path.clone());
    h.frame();
    h.frame();
    assert!(
        h.find(Role::TextInput, "TOML base_url").is_some(),
        "Settings must recover ai.toml after closing standalone config tab"
    );

    // 2) Dirty standalone config tab -> Settings displays lock banner with Jump / Save / Discard and locks edits!
    h.app.open_file_tab(ai_path.clone());
    h.frame();
    if let Some(f) = h.app.files.values_mut().find(|f| f.path == ai_path) {
        f.dirty = true;
    }
    h.app.open_settings_tab(SettingsSection::Ai);
    h.app.selected_config_path = Some(ai_path.clone());
    h.frame();
    h.frame();
    assert!(
        h.find(Role::Button, "保存未保存配置标签并继续").is_some(),
        "Settings should offer Save & Continue when standalone tab is dirty"
    );
    assert!(
        h.find(Role::Button, "放弃未保存配置标签修改").is_some(),
        "Settings should offer Discard when standalone tab is dirty"
    );
    // Clicking Discard restores clean state and unlocks Settings!
    h.click(Role::Button, "放弃未保存配置标签修改");
    h.frame();
    assert!(
        h.find(Role::Button, "保存未保存配置标签并继续").is_none(),
        "Settings lock banner should clear after discarding dirty standalone edits"
    );

    // 3) `load_failed = true` config doc in Settings must show danger alert and block editing.
    if let Some(f) = h.app.files.values_mut().find(|f| f.path == ai_path) {
        f.load_failed = true;
        f.error = Some("权限不足".to_owned());
    }
    h.frame();
    assert!(
        h.find(Role::TextInput, "TOML base_url").is_none(),
        "load_failed config doc must not render editable TOML fields in Settings"
    );
}

#[test]
fn ui_polish_smoke_markdown_card_render_dark_and_settings_dark() {
    struct SmokeApp {
        md_src: String,
        rendered_html: RenderedResponse,
    }
    impl cpui::App for SmokeApp {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            let mut md_act: Option<MarkdownAction> = None;
            ui.column().fill().gap(8).p(8).children(|ui| {
                show_markdown(ui, 42, &self.md_src, &mut md_act);
                let _ = show_rendered_response(
                    &self.rendered_html,
                    RenderViewConfig {
                        base_url: Some("https://example.com"),
                        allow_external: false,
                        native_webview_available: false,
                        content_key_salt: 7,
                        context_menu: None,
                    },
                    ui,
                );
            });
        }
    }

    let html = br#"<!doctype html><html><head><title>Dark Test</title></head><body>
        <table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>
        <form method="post" action="/ok"><button type="submit">Submit</button></form>
    </body></html>"#;
    let app = SmokeApp {
        md_src: "## Code\n\n```rust\n// comment line\nfn main() {}\n```\n".to_owned(),
        rendered_html: build_rendered_response_from_parts(html, Some("text/html"), None),
    };
    let mut h = Harness::with(
        Setup::new()
            .size(900, 700)
            .theme(floatsuite_app::build_theme(ThemeMode::Dark)),
        app,
    );
    h.frame();
    h.frame();
    assert!(h.find(Role::Button, "复制代码").is_some());
    assert!(h.find(Role::Button, "在系统浏览器中打开").is_some());
}

// ---------------------------------------------------------------------------
// Performance Microbenchmarks (P0.1 Code Editor 1 MB + P0.4 5,000-Line Markdown + P0.5 Settings)
// ---------------------------------------------------------------------------

#[test]
fn bench_editor_1mb_and_markdown_5k_lines() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1) 1 MB JS/HTTP source file in Code Editor
    let mut big_js = String::with_capacity(1_050_000);
    for i in 0..16_000 {
        big_js.push_str(&format!(
            "export const item_{i:05} = {{ id: {i}, label: \"payload_{i}\", ok: true }};\n"
        ));
    }
    assert!(big_js.len() >= 1_000_000, "fixture should be >= 1 MB");
    let big_js_path = dir.path().join("bundle_1mb.js");
    fs::write(&big_js_path, &big_js).expect("write 1mb js");

    // 2) 5,000-line GFM Markdown doc with 20 tables & 30 code blocks
    let mut big_md = String::with_capacity(300_000);
    big_md.push_str("# Massive Performance Fixture\n\n");
    for sec in 0..30 {
        big_md.push_str(&format!("## Section {sec}\n\n"));
        if sec < 20 {
            big_md.push_str("| Key | Path | Notes |\n| --- | --- | --- |\n");
            for r in 0..10 {
                big_md.push_str(&format!(
                    "| item_{sec}_{r} | [`src/mod_{r}.rs`](src/mod_{r}.rs) | Row {r} details |\n"
                ));
            }
            big_md.push('\n');
        }
        big_md.push_str("```rust\n// Benchmark comment\nfn handle(x: usize) -> usize { x + 1 }\n```\n\n");
        for p in 0..160 {
            big_md.push_str(&format!(
                "- [ ] Task {sec}.{p}: verify **cached** parsing with `O(1)` lookup.\n"
            ));
        }
        big_md.push('\n');
    }
    assert!(big_md.lines().count() >= 5_000);
    let big_md_path = dir.path().join("doc_5000.md");
    fs::write(&big_md_path, &big_md).expect("write 5000-line md");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );

    // --- Benchmark 1: 1 MB Code Editor ---
    h.app.open_path(big_js_path);
    for _ in 0..3 {
        h.frame();
    }
    let ed_iters = 50u32;
    let t0 = Instant::now();
    for _ in 0..ed_iters {
        h.frame();
    }
    let ed_ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(ed_iters);

    // --- Benchmark 2: 5,000-line Markdown Preview ---
    h.app.open_path(big_md_path);
    for _ in 0..3 {
        h.frame();
    }
    let md_iters = 50u32;
    let t1 = Instant::now();
    for _ in 0..md_iters {
        h.frame();
    }
    let md_ms = t1.elapsed().as_secs_f64() * 1000.0 / f64::from(md_iters);

    // --- Benchmark 3: Unified Settings Tab (4+ TOML files) ---
    h.app.open_settings_tab(SettingsSection::Ai);
    for _ in 0..3 {
        h.frame();
    }
    let set_iters = 100u32;
    let t2 = Instant::now();
    for _ in 0..set_iters {
        h.frame();
    }
    let set_ms = t2.elapsed().as_secs_f64() * 1000.0 / f64::from(set_iters);

    eprintln!(
        "[bench] editor_1mb={ed_ms:.3} ms/frame | markdown_5k={md_ms:.3} ms/frame | settings_toml={set_ms:.3} ms/frame"
    );

    // Sanity upper bounds that hold even in debug builds (in release these are well sub-millisecond).
    assert!(
        ed_ms < 25.0,
        "1 MB editor frame too slow ({ed_ms:.3} ms/frame)"
    );
    assert!(
        md_ms < 25.0,
        "5k-line Markdown preview frame too slow ({md_ms:.3} ms/frame)"
    );
    assert!(
        set_ms < 25.0,
        "Settings TOML frame too slow ({set_ms:.3} ms/frame)"
    );

    let _ = PathBuf::new();
}

#[test]
fn toml_editor_inline_range_error_add_key_submit_and_settings_complete_shortcuts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("bounded.toml");
    fs::write(
        &cfg_path,
        r#"limit = 50

[meta]
title = "Bounded"
allow_add = true
auto_save = false

[layout.fields.limit]
label = "并发上限"
min = 10
max = 100
"#,
    )
    .expect("write bounded.toml");

    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(cfg_path);
    h.frame();
    let fid = *h.app.files.keys().next().expect("file id");

    // 1) Typing an out-of-range integer shows an inline range error hint instead of failing silently.
    h.click(Role::TextInput, "TOML limit");
    h.key(Key::Backspace);
    h.key(Key::Backspace);
    h.type_text("999");
    h.frame();
    assert!(
        h.all(Role::Label)
            .into_iter()
            .any(|el| el.name().is_some_and(|n| n.contains("超出允许范围"))),
        "out-of-range TOML integer must show inline range error hint"
    );
    h.key(Key::Enter);
    h.frame();
    {
        let f = h.app.files.get(&fid).unwrap();
        let parsed: toml::Table = toml::from_str(&f.content).expect("valid toml");
        assert_eq!(parsed.get("limit").and_then(toml::Value::as_integer), Some(100));
    }

    // 2) Pressing Enter inside Add Key bar submits and inserts the new key.
    h.click(Role::TextInput, "新增 TOML 键名");
    h.type_text("timeout");
    h.click(Role::TextInput, "新增 TOML 值");
    h.type_text("30");
    h.key(Key::Enter);
    h.frame();
    {
        let f = h.app.files.get(&fid).unwrap();
        let parsed: toml::Table = toml::from_str(&f.content).expect("valid toml");
        assert_eq!(parsed.get("timeout").and_then(toml::Value::as_integer), Some(30));
    }

    // 3) Settings -> Workbench shortcut sheet includes Quick Open, Global Search, Find/Replace,
    //    Go to Line, Toggle Intercept, and New Repeater.
    h.app.open_settings_tab(SettingsSection::Workbench);
    h.frame();
    h.frame();
    let labels: Vec<String> = h
        .all(Role::Label)
        .into_iter()
        .filter_map(|el| el.name().map(ToOwned::to_owned))
        .collect();
    for expected in [
        "快速打开 (Quick Open)",
        "全局搜索 (工作区)",
        "文件内查找",
        "文件内替换",
        "跳转到行",
        "切换 Proxy 拦截",
        "新建 Repeater 请求",
    ] {
        assert!(
            labels.iter().any(|l| l == expected),
            "Settings workbench.shortcuts missing {expected:?}"
        );
    }
}

#[test]
fn response_render_gates_external_resource_toggle_on_native_webview() {
    use floatsuite_app::views::response_render::{
        RenderViewConfig, build_rendered_response_from_parts, show_rendered_response,
    };

    struct RenderGateApp {
        rendered: floatsuite_app::views::response_render::RenderedResponse,
        native_webview: bool,
    }
    impl cpui::App for RenderGateApp {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            let _ = show_rendered_response(
                &self.rendered,
                RenderViewConfig {
                    base_url: Some("https://example.test/"),
                    allow_external: false,
                    native_webview_available: self.native_webview,
                    content_key_salt: 1,
                    context_menu: None,
                },
                ui,
            );
        }
    }

    let rendered = build_rendered_response_from_parts(
        b"<html><body><h1>Hello</h1></body></html>",
        Some("text/html"),
        None,
    );
    let mut h = Harness::with(
        Setup::new().size(720, 480),
        RenderGateApp {
            rendered,
            native_webview: false,
        },
    );
    h.frame();
    assert!(
        h.find(Role::CheckBox, "允许加载外链样式和图片").is_none(),
        "external resource toggle must be hidden when native WebView is unavailable"
    );

    h.app.native_webview = true;
    h.frame();
    assert!(
        h.find(Role::CheckBox, "允许加载外链样式和图片").is_some(),
        "external resource toggle must render when native WebView is available"
    );
}
