use std::borrow::Cow;
use std::fs;
use std::path::Path;
use std::time::Duration;

use cpui_test::{Harness, Role, Setup};
use floatsuite_app::state::{AiChatMessage, AiRole, ThemeMode};
use floatsuite_app::views::markdown::{
    MarkdownAction, MdAlert, MdInline, MdListKind, ParsedBlock, TableAlign,
    compute_table_column_widths, parse_gfm_blocks, parse_inlines, parse_table_delimiter,
    plain_inline_text, show_markdown_streaming, split_table_cells,
};
use floatsuite_app::views::markdown_doc::{MdDocBlock, parse_markdown_doc};
use floatsuite_app::{FloatSuiteApp, build_theme};

fn make_assistant_msg(id: u64, content: &str) -> AiChatMessage {
    AiChatMessage {
        id,
        role: AiRole::Assistant,
        content: content.to_owned(),
        reasoning: String::new(),
        thinking_secs: None,
        reasoning_expanded: false,
        context_label: None,
        wire_content: content.to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        interrupted: false,
        compacted_count: 0,
        compact_tokens_before: 0,
        compact_tokens_after: 0,
        compact_auto: false,
        compact_expanded: false,
        created_at: None,
    }
}

fn make_user_msg(id: u64, content: &str) -> AiChatMessage {
    AiChatMessage {
        id,
        role: AiRole::User,
        content: content.to_owned(),
        reasoning: String::new(),
        thinking_secs: None,
        reasoning_expanded: false,
        context_label: Some("POST /v1/auth/login".to_owned()),
        wire_content: content.to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        interrupted: false,
        compacted_count: 0,
        compact_tokens_before: 0,
        compact_tokens_after: 0,
        compact_auto: false,
        compact_expanded: false,
        created_at: None,
    }
}

// ---------------------------------------------------------------------------
// 1. Shared GFM Parser Unit Tests
// ---------------------------------------------------------------------------

#[test]
fn parser_gfm_tables_one_dash_aligns_escapes_backticks_and_streaming_partial_rows() {
    // 1) 1-dash and 2-dash GFM delimiters + alignments
    assert_eq!(
        parse_table_delimiter("|-|"),
        Some(vec![TableAlign::None])
    );
    assert_eq!(
        parse_table_delimiter("|:--|:-:|--:|"),
        Some(vec![TableAlign::Left, TableAlign::Center, TableAlign::Right])
    );

    // 2) Escaped pipes (`\|`), escaped backslash before pipe (`\\|`), and multi-backtick pipes
    assert_eq!(
        split_table_cells(r"| a \| b | c \\| ``d|e`` |"),
        vec!["a | b", r"c \\", "``d|e``"]
    );
    assert_eq!(
        split_table_cells(r"| trailing escaped \|"),
        vec!["trailing escaped |"]
    );
    assert_eq!(
        split_table_cells(r"| trailing slash \\|"),
        vec![r"trailing slash \\"]
    );
    assert_eq!(
        split_table_cells("| `a|b` | ``x | `|` | y`` |"),
        vec!["`a|b`", "``x | `|` | y``"]
    );

    // 3) Header / delimiter column count mismatch MUST NOT parse as a table
    let non_table = "foo | bar\n---\n";
    let nt_blocks = parse_gfm_blocks(non_table);
    assert!(
        !nt_blocks
            .iter()
            .any(|b| matches!(b, ParsedBlock::Table { .. })),
        "header/delimiter column count mismatch must not become a table: {nt_blocks:?}"
    );
    assert!(matches!(nt_blocks[0], ParsedBlock::Paragraph { .. }));
    assert!(matches!(nt_blocks[1], ParsedBlock::Rule { .. }));

    // 4) Full GFM table with 1-dash delimiter, escapes, backtick pipes, and streaming partial row
    let md = "\
| 字段 | 含义 | 值 |
| - | :--: | --: |
| `X-Sig` | 签名 \\| 摘要 | ``a|b`` |
| `Trace` | 流式未完成行";

    let blocks = parse_gfm_blocks(md);
    assert_eq!(blocks.len(), 1);
    match &blocks[0] {
        ParsedBlock::Table {
            aligns,
            header_line,
            header,
            rows,
            start_line,
            end_line,
        } => {
            assert_eq!(*header_line, 1);
            assert_eq!(*start_line, 1);
            assert_eq!(*end_line, 4);
            assert_eq!(
                aligns,
                &vec![TableAlign::None, TableAlign::Center, TableAlign::Right]
            );
            assert_eq!(header, &vec!["字段", "含义", "值"]);
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0], (3, vec!["`X-Sig`".into(), "签名 | 摘要".into(), "``a|b``".into()]));
            // Streaming partial row padded cleanly to 3 columns!
            assert_eq!(rows[1], (4, vec!["`Trace`".into(), "流式未完成行".into(), "".into()]));
        }
        other => panic!("expected Table, got {other:?}"),
    }
}

#[test]
fn parser_recursive_inlines_cjk_nested_word_boundary_escapes_and_autolinks() {
    // 1) Nested bold + code: **`Authorization`**
    let nested_code = parse_inlines("**`Authorization`**");
    assert_eq!(
        nested_code,
        vec![MdInline::Bold(vec![MdInline::Code("Authorization")])]
    );

    // 2) Bold + italic combinations (`***...***`, `**bold *italic***`, `*italic **bold***`)
    assert_eq!(
        parse_inlines("***bold italic***"),
        vec![MdInline::Bold(vec![MdInline::Italic(vec![MdInline::Text(
            Cow::Borrowed("bold italic")
        )])])]
    );
    assert_eq!(
        parse_inlines("**bold *italic***"),
        vec![MdInline::Bold(vec![
            MdInline::Text(Cow::Borrowed("bold ")),
            MdInline::Italic(vec![MdInline::Text(Cow::Borrowed("italic"))]),
        ])]
    );
    assert_eq!(
        parse_inlines("*italic **bold***"),
        vec![MdInline::Italic(vec![
            MdInline::Text(Cow::Borrowed("italic ")),
            MdInline::Bold(vec![MdInline::Text(Cow::Borrowed("bold"))]),
        ])]
    );

    // 3) CJK bold with CJK punctuation boundaries: 中文**「探测超时」**继续
    let cjk = parse_inlines("中文**「探测超时」**继续");
    assert_eq!(
        cjk,
        vec![
            MdInline::Text(Cow::Borrowed("中文")),
            MdInline::Bold(vec![MdInline::Text(Cow::Borrowed("「探测超时」"))]),
            MdInline::Text(Cow::Borrowed("继续")),
        ]
    );

    // 4) Code-formatted link & balanced parens in URL
    let code_link = parse_inlines("[`src/app.rs`](https://en.wikipedia.org/wiki/HTTP_(protocol))");
    assert_eq!(
        code_link,
        vec![MdInline::Link {
            children: vec![MdInline::Code("src/app.rs")],
            url: "https://en.wikipedia.org/wiki/HTTP_(protocol)",
        }]
    );

    // 5) Bold inside link
    let bold_link = parse_inlines("[**文档**](README.md)");
    assert_eq!(
        bold_link,
        vec![MdInline::Link {
            children: vec![MdInline::Bold(vec![MdInline::Text(Cow::Borrowed("文档"))])],
            url: "README.md",
        }]
    );

    // 6) Strikethrough
    assert_eq!(
        parse_inlines("旧接口 ~~v1/login~~ 已废弃"),
        vec![
            MdInline::Text(Cow::Borrowed("旧接口 ")),
            MdInline::Strike(vec![MdInline::Text(Cow::Borrowed("v1/login"))]),
            MdInline::Text(Cow::Borrowed(" 已废弃")),
        ]
    );

    // 7) Underscore emphasis respects ASCII word boundaries (`foo_bar_baz` stays plain!)
    let snake = parse_inlines("变量 foo_bar_baz 和 my__var__name 不应倾斜，但 _italic_ 与 __bold__ 生效");
    assert!(
        snake.iter().any(|n| matches!(n, MdInline::Text(s) if s.contains("foo_bar_baz"))),
        "snake_case must stay plain text: {snake:?}"
    );
    assert!(
        snake.iter().any(|n| matches!(n, MdInline::Text(s) if s.contains("my__var__name"))),
        "double_underscore identifier must stay plain text: {snake:?}"
    );
    assert!(snake.contains(&MdInline::Italic(vec![MdInline::Text(Cow::Borrowed(
        "italic"
    ))])));
    assert!(snake.contains(&MdInline::Bold(vec![MdInline::Text(Cow::Borrowed(
        "bold"
    ))])));

    // 8) Backslash escapes and multi-backtick code spans
    let escaped = parse_inlines(r"字面量 \*非斜体\* 与 \`非代码\` 与 ``a `b` c``");
    assert!(
        !escaped
            .iter()
            .any(|n| matches!(n, MdInline::Italic(_) | MdInline::Bold(_))),
        "escaped asterisks must not create emphasis: {escaped:?}"
    );
    assert!(escaped.contains(&MdInline::Code("a `b` c")));
    assert_eq!(
        plain_inline_text(r"字面量 \*非斜体\* 与 \`非代码\` 与 ``a `b` c``"),
        "字面量 *非斜体* 与 `非代码` 与 a `b` c"
    );

    // 9) Bold delimiter does NOT match across inline code span (`**a `b**c`**`)
    let across_code = parse_inlines("**a `b**c`**");
    assert_eq!(
        across_code,
        vec![MdInline::Bold(vec![
            MdInline::Text(Cow::Borrowed("a ")),
            MdInline::Code("b**c"),
        ])]
    );

    // 10) `*foo * bar` must NOT italicize
    let bad_star = parse_inlines("*foo * bar");
    assert!(
        !bad_star.iter().any(|n| matches!(n, MdInline::Italic(_))),
        "trailing space before closing `*` must not italicize: {bad_star:?}"
    );

    // 11) Bare `https://` autolink + image + safe unclosed streaming fallback
    let auto = parse_inlines("参考 https://api.example.com/v1/docs_(zh)。以及 ![架构](img.png)");
    assert!(auto.contains(&MdInline::Link {
        children: vec![MdInline::Text(Cow::Borrowed(
            "https://api.example.com/v1/docs_(zh)"
        ))],
        url: "https://api.example.com/v1/docs_(zh)",
    }));
    assert!(auto.contains(&MdInline::Image {
        alt: "架构",
        url: "img.png",
    }));

    let streaming_unclosed = parse_inlines("正在生成 **未闭合加粗 与 `未闭合代码");
    assert_eq!(
        plain_inline_text("正在生成 **未闭合加粗 与 `未闭合代码"),
        "正在生成 **未闭合加粗 与 `未闭合代码"
    );
    assert!(
        !streaming_unclosed
            .iter()
            .any(|n| matches!(n, MdInline::Bold(_) | MdInline::Code(_)))
    );
}

#[test]
fn parser_blocks_h1_h6_unified_nested_task_lists_recursive_alerts_fences_and_comments() {
    let md = "\
<!-- single line comment -->
<!--
multi-line comment
should be ignored
-->
# H1 Title
#### H4 Heading
###### H6 Heading

1. 第一步主任务
   多行续行说明
   - 嵌套无序项
   + 加号无序项
   - [ ] 待排查 Cookie
   - [x] 已验证 TLS
2) 第二步括号序号

> [!WARNING]
> ### 告警子标题
> - 检查 `Authorization`
> - 检查重放签名

````markdown
```js
const nested = true;
```
````

~~~html
<div class=\"ok\">hello</div>
~~~

```js
// plugin: live-stream.plugin
```foo
export const manifest = { id: \"live\" };";

    let blocks = parse_gfm_blocks(md);

    // Headings H1, H4, H6
    assert!(matches!(&blocks[0], ParsedBlock::Heading { level: 1, text, .. } if text == "H1 Title"));
    assert!(matches!(&blocks[1], ParsedBlock::Heading { level: 4, text, .. } if text == "H4 Heading"));
    assert!(matches!(&blocks[2], ParsedBlock::Heading { level: 6, text, .. } if text == "H6 Heading"));

    // Unified nested/mixed list with continuation + task checkboxes + `2)` marker
    match &blocks[3] {
        ParsedBlock::List { items, .. } => {
            assert_eq!(items.len(), 6);
            assert_eq!(items[0].kind, MdListKind::Ordered("1.".into()));
            assert!(items[0].text.contains("多行续行说明"));
            assert_eq!(items[1].indent_level, 1);
            assert_eq!(items[1].kind, MdListKind::Bullet);
            assert_eq!(items[2].kind, MdListKind::Bullet);
            assert_eq!(items[3].checked, Some(false));
            assert_eq!(items[4].checked, Some(true));
            assert_eq!(items[5].kind, MdListKind::Ordered("2)".into()));
        }
        other => panic!("expected unified List, got {other:?}"),
    }

    // Recursive GitHub Alert blockquote with inner Heading + List
    match &blocks[4] {
        ParsedBlock::Blockquote {
            alert,
            blocks: inner,
            ..
        } => {
            assert_eq!(*alert, Some(MdAlert::Warning));
            assert_eq!(inner.len(), 2);
            assert!(matches!(&inner[0], ParsedBlock::Heading { level: 3, .. }));
            assert!(matches!(&inner[1], ParsedBlock::List { items, .. } if items.len() == 2));
        }
        other => panic!("expected Blockquote with Alert, got {other:?}"),
    }

    // 4-backtick fence preserves inner 3-backtick fence!
    match &blocks[5] {
        ParsedBlock::CodeBlock {
            lang, code, closed, ..
        } => {
            assert_eq!(lang, "markdown");
            assert!(*closed);
            assert!(code.contains("```js"));
            assert!(code.contains("const nested = true;"));
        }
        other => panic!("expected 4-tick CodeBlock, got {other:?}"),
    }

    // Tilde `~~~html` fence
    match &blocks[6] {
        ParsedBlock::CodeBlock {
            lang, code, closed, ..
        } => {
            assert_eq!(lang, "html");
            assert!(*closed);
            assert!(code.contains("<div"));
        }
        other => panic!("expected tilde CodeBlock, got {other:?}"),
    }

    // Streaming unclosed fence does NOT prematurely close on ```foo and sets `closed = false`
    match &blocks[7] {
        ParsedBlock::CodeBlock {
            lang,
            code,
            closed,
            plugin_file,
            ..
        } => {
            assert_eq!(lang, "js");
            assert!(!*closed, "unclosed streaming fence must have closed=false");
            assert!(code.contains("```foo"));
            assert!(code.contains("export const manifest"));
            assert_eq!(plugin_file.as_deref(), Some("live-stream.plugin"));
        }
        other => panic!("expected unclosed streaming CodeBlock, got {other:?}"),
    }
}

#[test]
fn waterfill_table_widths_fit_and_hscroll_fallback() {
    // 2-col table at 320px sidebar fits 100% without h-scroll
    let (w2, hscroll2) = compute_table_column_widths(&[64.0, 108.0], &[84.0, 220.0], 296.0);
    assert!(!hscroll2, "2-col table should fit inside 296px without h-scroll");
    let sum2: f32 = w2.iter().sum();
    assert!((sum2 - 294.0).abs() < 1.0, "expected full budget fill, got {sum2}");
    assert!(w2[1] > w2[0], "wider column should receive more water-filled width");

    // 5-col wide table at 320px triggers horizontal scroll with readable column widths
    let mins5 = [72.0, 96.0, 108.0, 108.0, 108.0];
    let maxs5 = [90.0, 120.0, 220.0, 200.0, 240.0];
    let (w5, hscroll5) = compute_table_column_widths(&mins5, &maxs5, 296.0);
    assert!(hscroll5, "5-col wide table at 296px must activate h-scroll");
    for (i, &w) in w5.iter().enumerate() {
        assert!(
            w >= mins5[i],
            "col {i} width {w} must never be crushed below min {}",
            mins5[i]
        );
    }
}

// ---------------------------------------------------------------------------
// 2. cpui-test::Harness Tests (320px & 420px, Light & Dark, Interactive Flows)
// ---------------------------------------------------------------------------

const RICH_AI_REPLY: &str = "\
## 探测结果汇总

中文**「探测超时」**继续排查，核心鉴权头为 **`Authorization`**，详情见 [README.md](README.md) 或 https://docs.floatsuite.dev/guide。

| 状态 | 路径 | 耗时 |
| :-: | - | --: |
| 200 | `/v1/auth/login` | 42ms |
| 401 | `/v1/users/me` | 18ms |

| ID | Method | Endpoint | Status | Diagnostic Notes |
| --- | :---: | :--- | :---: | :--- |
| 101 | `POST` | `/api/v2/checkout/confirm` | 200 | **签名校验通过**，响应体正常 |
| 102 | `GET` | `/api/v2/orders/history?limit=50` | 504 | Upstream timeout on `edge-hk-03` |

> [!WARNING]
> 检测到未携带 `X-CSRF-Token` 请求头：
> 1. 确认 Cookie 中的 `csrf_nonce`
>    - [x] 已抓包定位请求来源
>    - [ ] 待在 Repeater 中重放验证

```js
// plugin: auth-header.plugin
export const manifest = { id: \"auth-header\", name: \"Auth Header Injector\" };
export function onRequest(req) {
  req.headers[\"X-Debug-Trace-Long-Header-Key\"] = \"trace_9f8e7d6c5b4a3210_abcdefghijklmnopqrstuvwxyz_0123456789\";
  return req;
}
```
";

#[test]
fn harness_sidebar_320px_and_420px_light_and_dark_no_raw_pipes_and_no_right_overflow() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("README.md"), "# Workspace Readme\n").expect("write README.md");

    for theme_mode in [ThemeMode::Light, ThemeMode::Dark] {
        for sidebar_w in [320.0_f32, 420.0_f32] {
            let mut h = Harness::with(
                Setup::new()
                    .size(1280, 820)
                    .theme(build_theme(theme_mode)),
                FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
            );
            h.app.theme_mode = theme_mode;
            h.app.ai_panel_visible = true;
            h.app.ai_panel_width = sidebar_w;
            h.app.ai.messages = vec![
                make_user_msg(1, "帮我总结刚才抓到的接口超时与鉴权异常，并给出表格和插件示例"),
                make_assistant_msg(2, RICH_AI_REPLY),
            ];
            h.frame();
            h.frame();

            // 1) ZERO raw GFM table delimiter pipes (`| --- |` or `| :-: |`) in rendered labels!
            for el in h.all(Role::Label) {
                if let Some(name) = el.name() {
                    assert!(
                        !name.contains("| --- |") && !name.contains("| :-: |"),
                        "raw table delimiter leaked into UI at width={sidebar_w} theme={theme_mode:?}: {name:?}"
                    );
                }
            }

            // 2) Verify key rendered elements exist and have positive non-collapsed bounds
            assert!(
                h.all(Role::Link)
                    .into_iter()
                    .any(|el| el.name() == Some("README.md")),
                "README.md link should render as Role::Link at width={sidebar_w}"
            );
            assert!(
                h.all(Role::Label)
                    .into_iter()
                    .any(|el| el.name() == Some("Warning")),
                "GitHub alert title Warning should render at width={sidebar_w}"
            );
            let copy_btn = h
                .find(Role::Button, "复制代码")
                .expect("code block Copy button should be visible (no auto-height collapse!)");
            assert!(copy_btn.rect().h > 10.0 && copy_btn.rect().w > 10.0);
            let save_btn = h
                .find(Role::Button, "保存 AI 插件")
                .expect("closed plugin code block should show 保存插件");
            assert!(save_btn.rect().h > 10.0);

            // 3) No interactive control or panel overflows past the right window edge (1280px)
            for role in [Role::Button, Role::Link] {
                for el in h.all(role) {
                    let r = el.rect();
                    assert!(
                        r.x + r.w <= 1281.0,
                        "element {:?} ({:?}) overflowed right window edge at width={sidebar_w}: {r:?}",
                        role,
                        el.name()
                    );
                }
            }
        }
    }
}

#[test]
fn harness_clickable_links_copy_feedback_and_streaming_plugin_save_gate() {
    // Part A: Full FloatSuiteApp AI sidebar link click -> invokes `app.open_markdown_link`!
    {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("README.md"), "# Guide\nHello from AI link\n")
            .expect("write README.md");

        let mut h = Harness::with(
            Setup::new().size(1280, 800),
            FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
        );
        h.app.ai_panel_visible = true;
        h.app.ai_panel_width = 360.0;
        h.app.ai.messages = vec![make_assistant_msg(
            10,
            "请查阅 [README.md](README.md) 获取详细配置说明。",
        )];
        h.frame();
        h.frame();

        let link_center = h
            .all(Role::Link)
            .into_iter()
            .find(|el| el.name() == Some("README.md"))
            .expect("AI sidebar README.md link")
            .center();
        h.click_at(link_center);
        h.frame();

        assert!(
            h.app.tabs.iter().any(|t| t.title == "README.md"),
            "clicking a workspace link in AI sidebar must open README.md tab via open_markdown_link"
        );
    }

    // Part B: Standalone `show_markdown_streaming` verifying OpenLink, CopyCode + 2s `已复制`
    // feedback, and streaming unclosed fence gating `保存插件`.
    {
        struct MdTestApp {
            src: String,
            is_streaming: bool,
            actions: Vec<MarkdownAction>,
        }
        impl cpui::App for MdTestApp {
            fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
                let mut act = None;
                ui.column().fill().p(12).children(|ui| {
                    show_markdown_streaming(ui, 77, &self.src, self.is_streaming, &mut act);
                });
                if let Some(a) = act {
                    self.actions.push(a);
                }
            }
        }

        let unclosed_src = "\
查看 [官方文档](https://example.com/docs)

```js
// plugin: demo.plugin
export const manifest = { id: \"demo\" };";

        let mut h = Harness::with(
            Setup::new().size(320, 600),
            MdTestApp {
                src: unclosed_src.to_owned(),
                is_streaming: true,
                actions: Vec::new(),
            },
        );
        h.frame();
        h.frame();

        // 1) Streaming unclosed fence MUST hide `保存插件`
        assert!(
            h.find(Role::Button, "保存 AI 插件").is_none(),
            "unclosed streaming JS plugin fence must hide 保存插件"
        );

        // 2) Clicking external link emits MarkdownAction::OpenLink
        let ext_center = h
            .all(Role::Link)
            .into_iter()
            .find(|el| el.name() == Some("官方文档"))
            .expect("external link")
            .center();
        h.click_at(ext_center);
        h.frame();
        assert!(
            h.app
                .actions
                .contains(&MarkdownAction::OpenLink("https://example.com/docs".to_owned())),
            "expected OpenLink action, got {:?}",
            h.app.actions
        );

        // 3) Clicking Copy emits CopyCode and shows 2s `已复制` feedback
        h.click(Role::Button, "复制代码");
        h.frame();
        assert!(
            h.app
                .actions
                .iter()
                .any(|a| matches!(a, MarkdownAction::CopyCode(c) if c.contains("export const manifest"))),
            "expected CopyCode action, got {:?}",
            h.app.actions
        );
        assert!(
            h.find(Role::Button, "已复制代码").is_some(),
            "copy button should display 已复制 feedback immediately after click"
        );
        h.advance(Duration::from_secs(3));
        h.frame();
        assert!(
            h.find(Role::Button, "复制代码").is_some(),
            "copy button should revert to 复制 after 2s"
        );

        // 4) Closing the fence reveals `保存插件` even while `is_streaming` is still true!
        h.app.src.push_str("\n```\n");
        h.frame();
        h.frame();
        h.click(Role::Button, "保存 AI 插件");
        h.frame();
        assert!(
            h.app.actions.iter().any(|a| matches!(
                a,
                MarkdownAction::SavePlugin { file_name, .. } if file_name == "demo.plugin"
            )),
            "expected SavePlugin action once fence closes, got {:?}",
            h.app.actions
        );
    }
}

#[test]
fn harness_markdown_doc_shared_parser_one_dash_table_and_cjk_bold() {
    let doc = "\
# 接口表

中文**「探测超时」**与 **`Authorization`** 检查。

| 列A | 列B | 列C |
| - | :-: | --: |
| ``a|b`` | 值 \\\\| 尾巴 |
";
    let blocks = parse_markdown_doc(doc);
    let table = blocks
        .iter()
        .find_map(|b| match b {
            MdDocBlock::Table {
                aligns,
                header,
                rows,
                ..
            } => Some((aligns, header, rows)),
            _ => None,
        })
        .expect("markdown_doc must parse 1-dash GFM table via shared parser");
    assert_eq!(
        table.0,
        &vec![TableAlign::None, TableAlign::Center, TableAlign::Right]
    );
    assert_eq!(table.1, &vec!["列A", "列B", "列C"]);
    assert_eq!(table.2.len(), 1);
    assert_eq!(table.2[0].1[0], "``a|b``");
    assert_eq!(table.2[0].1[1], r"值 \\");
    assert_eq!(table.2[0].1[2], "尾巴");

    // Verify Preview renders cleanly in FloatSuiteApp without raw pipes
    let dir = tempfile::tempdir().expect("tempdir");
    let md_path = dir.path().join("shared_table.md");
    fs::write(&md_path, doc).expect("write shared_table.md");
    let mut h = Harness::with(
        Setup::new().size(1100, 760),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(md_path);
    h.frame();
    h.frame();
    for el in h.all(Role::Label) {
        if let Some(name) = el.name() {
            assert!(
                !name.contains("| - | :-: |"),
                "markdown_doc preview must not render raw 1-dash table delimiter: {name:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Headless PNG Screenshot Capture (Light & Dark AI Sidebar)
// ---------------------------------------------------------------------------

fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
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

fn save_harness_png(h: &Harness<FloatSuiteApp>, path: &Path) {
    let snap = h.snapshot();
    let mut rgba = Vec::with_capacity(snap.pixels.len() * 4);
    for &p in &snap.pixels {
        rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 0xFF]);
    }
    let png = encode_png_rgba(snap.width, snap.height, &rgba);
    fs::write(path, png).expect("write png screenshot");
}

#[test]
#[ignore]
fn capture_ai_markdown_screenshots() {
    let out_dir = std::path::PathBuf::from(
        std::env::var("FLOATSUITE_CAPTURE_DIR")
            .unwrap_or_else(|_| "/tmp/floatsuite-ai-markdown-shots".to_owned()),
    );
    fs::create_dir_all(&out_dir).expect("create capture dir");

    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("README.md"), "# FloatSuite\n").expect("write README.md");

    for (mode, suffix) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
        let mut h = Harness::with(
            Setup::new().size(1280, 920).theme(build_theme(mode)),
            FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
        );
        h.app.theme_mode = mode;
        h.app.ai_panel_visible = true;
        h.app.ai_panel_width = 400.0;
        h.app.ai.messages = vec![
            make_user_msg(1, "Analyze the captured API timeout & auth failures, and show a plugin"),
            make_assistant_msg(2, RICH_AI_REPLY),
        ];
        h.frame();
        h.advance(Duration::from_millis(450));
        h.frame();
        save_harness_png(&h, &out_dir.join(format!("ai_markdown_{suffix}.png")));
    }
}

#[test]
fn harness_ai_narrow_composer_model_filter_clear_confirm_and_dual_focus() {
    use cpui::Key;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.ai_panel_visible = true;
    h.app.ai_panel_width = 280.0;
    h.app.ai.messages = vec![
        make_user_msg(1, "测试消息"),
        make_assistant_msg(2, "测试回复"),
    ];
    h.app.ai.input = "继续追问".to_owned();
    h.app.ai.sending = true;
    h.app.ai.models = vec!["gpt-4o-mini".to_owned(), "deepseek-chat".to_owned()];
    h.app.ai.model_filter = "stale_filter".to_owned();
    h.frame();
    h.frame();

    // 1) Narrow 280pt sidebar streaming buttons must NEVER clip past the right window edge (1280px).
    for label in ["立即打断并插入发送", "加入待发送队列", "停止 AI 生成"] {
        let btn = h
            .find(Role::Button, label)
            .unwrap_or_else(|| panic!("narrow composer missing button {label}"));
        let r = btn.rect();
        assert!(
            r.x + r.w <= 1281.0 && r.w > 10.0,
            "button {label} clipped at 280px sidebar: {r:?}"
        );
    }

    // 2) Stale model_filter on small provider (<=6 models) still shows filter input and clears on close.
    h.click(Role::Button, "AI 模型选择");
    h.frame();
    assert!(
        h.find(Role::TextInput, "筛选模型").is_some(),
        "non-empty stale model_filter must keep filter input visible even with <=6 models"
    );
    h.key(Key::Escape);
    h.frame();
    h.frame();
    assert!(
        h.app.ai.model_filter.is_empty(),
        "closing model picker popover must clear stale model_filter"
    );

    // 3) Destructive Clear requires inline confirmation (cancel keeps messages, confirm clears).
    h.app.ai.sending = false;
    h.frame();
    h.click(Role::Button, "清空 AI 对话");
    h.frame();
    assert_eq!(
        h.app.ai.messages.len(),
        2,
        "first click on 清空 AI 对话 must arm inline confirmation without deleting messages"
    );
    assert!(h.find(Role::Button, "确认清空对话").is_some());
    h.click(Role::Button, "取消清空对话");
    h.frame();
    assert_eq!(h.app.ai.messages.len(), 2);
    assert!(h.find(Role::Button, "确认清空对话").is_none());

    h.click(Role::Button, "清空 AI 对话");
    h.frame();
    h.click(Role::Button, "确认清空对话");
    h.frame();
    assert!(
        h.app.ai.messages.is_empty(),
        "confirming inline Clear must empty messages"
    );

    // 4) Dual surfaces (AiChat main tab + right AI sidebar): focusing main tab composer must NOT
    //    be overwritten to false by right sidebar rendering afterward.
    h.app.open_ai_chat_tab(None);
    h.app.ai_panel_visible = true;
    h.frame();
    let inputs = h.all(Role::MultilineTextInput);
    assert!(
        inputs.len() >= 2,
        "expected both main-tab and sidebar AI composers, got {}",
        inputs.len()
    );
    // Click the left-most (main tab) AI composer.
    let main_input = inputs
        .into_iter()
        .min_by(|a, b| a.rect().x.total_cmp(&b.rect().x))
        .unwrap();
    h.click_at(main_input.center());
    h.frame();
    assert!(
        h.app.ai.input_focused,
        "focusing main AiChat tab composer must keep app.ai.input_focused == true with sidebar open"
    );
}

#[test]
fn harness_markdown_doc_empty_dblclick_copy_timer_toc_dismiss_and_wide_table() {
    use cpui::Key;

    let dir = tempfile::tempdir().expect("tempdir");

    // 1) Empty Markdown document double-click enters inline editing and commits text.
    let empty_path = dir.path().join("empty.md");
    fs::write(&empty_path, "").expect("write empty.md");
    let mut h = Harness::with(
        Setup::new().size(1100, 760),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_path(empty_path);
    h.frame();
    h.frame();
    let empty_lbl = h
        .find(
            Role::Label,
            "空白 Markdown 文档（双击或切换顶部源码按钮开始编辑）",
        )
        .expect("empty markdown hint");
    let pos = empty_lbl.center();
    h.click_at(pos);
    h.click_at(pos);
    h.frame();
    assert!(
        h.find(Role::TextInput, "Markdown 行内编辑").is_some(),
        "double-clicking empty Markdown preview must open inline editor"
    );
    h.type_text("# Hello MD");
    h.key(Key::Enter);
    h.frame();
    assert!(
        h.app
            .files
            .values()
            .any(|f| f.content.contains("# Hello MD")),
        "committing empty-doc inline edit must update buffer"
    );

    // 2) Code block copy timer reverts after 2s, floating TOC closes on Esc & outside click,
    //    and wide 6-column table does not overflow right window edge.
    let rich_path = dir.path().join("rich.md");
    let rich_md = "\
# 第一章

## 第二章

| Col1 | Col2 | Col3 | Col4 | Col5 | Col6 |
| --- | --- | --- | --- | --- | --- |
| value_alpha_long | value_beta_long | value_gamma_long | value_delta_long | value_eps_long | value_zeta_long |

```rs
fn demo() {}
```
";
    fs::write(&rich_path, rich_md).expect("write rich.md");
    h.app.open_path(rich_path);
    h.frame();
    h.frame();

    // Copy code block -> shows `已复制` -> reverts after 3s.
    h.click(Role::Button, "复制代码块");
    h.frame();
    assert!(
        h.find(Role::Label, "已复制").is_some(),
        "copying code block in markdown_doc must show 已复制 pill"
    );
    h.advance(Duration::from_secs(3));
    h.frame();
    assert!(
        h.find(Role::Button, "复制代码块").is_some(),
        "markdown_doc copy pill must automatically revert after 2s"
    );

    // Open floating TOC -> Esc closes it.
    h.click(Role::Button, "展开目录大纲");
    h.frame();
    assert!(h.find(Role::Label, "目录大纲").is_some());
    h.key(Key::Escape);
    h.frame();
    assert!(
        h.find(Role::Label, "目录大纲").is_none(),
        "Esc must dismiss floating TOC"
    );

    // Open floating TOC again -> clicking outside closes it.
    h.click(Role::Button, "展开目录大纲");
    h.frame();
    assert!(h.find(Role::Label, "目录大纲").is_some());
    h.click_at((1000.0, 600.0));
    h.frame();
    assert!(
        h.find(Role::Label, "目录大纲").is_none(),
        "clicking outside floating TOC must dismiss it"
    );
}

#[test]
fn harness_ai_agent_activity_preserved_across_tab_switch_and_reopen() {
    use floatsuite_app::TabKind;
    use floatsuite_app::state::AiToolCallStep;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    let history_tab_id = h.app.active_tab_id.expect("history tab");

    // Open a main-area AiChat tab with a live streaming agent turn + tool call.
    h.app.open_ai_chat_tab(None);
    let chat_tab_id = h.app.active_tab_id.expect("chat tab");
    let mut assistant = make_assistant_msg(2, "正在按新版 SDK 重写插件核心模块…");
    assistant.tool_calls.push(AiToolCallStep {
        id: "tc-live-1".to_owned(),
        name: "read_file".to_owned(),
        summary: "读取 framework-fingerprint.plugin/index.js".to_owned(),
        output_preview: "320 行".to_owned(),
        output_detail: "File: framework-fingerprint.plugin/index.js\n1: export const manifest = {};".to_owned(),
        ok: true,
        done: true,
    });
    h.app.ai.messages = vec![make_user_msg(1, "升级了SDK 你重写吧"), assistant];
    h.app.ai.sending = true;
    h.frame();
    h.frame();

    assert!(
        h.find(Role::Button, "停止 AI 生成").is_some(),
        "active AiChat tab must show live Stop button while agent is running"
    );

    // Switch away to History tab -> AiChat tab pill shows live running dot (`●`).
    h.app.activate_tab(history_tab_id);
    h.frame();
    assert!(
        h.find(Role::Button, "AI 对话 ●").is_some(),
        "AiChat tab must show live running indicator while viewing another tab"
    );

    // Click the AiChat tab pill to return -> agent activity & Stop button must still be visible!
    h.click(Role::Button, "AI 对话 ●");
    h.frame();
    h.frame();
    assert!(h.app.ai.sending, "returning to AiChat tab must not cancel running agent");
    assert!(
        h.find(Role::Button, "停止 AI 生成").is_some(),
        "returning to AiChat tab must still render live Stop button"
    );
    assert!(
        h.app
            .ai
            .messages
            .last()
            .is_some_and(|m| m.tool_calls.len() == 1 && m.content.contains("重写插件核心模块")),
        "returning to AiChat tab must preserve tool calls and streamed text"
    );

    // Close the AiChat tab while running, then reopen via `open_latest_ai_chat_tab` -> still live!
    h.app.close_tab(chat_tab_id);
    h.frame();
    assert!(
        h.app.has_any_ai_busy(),
        "closing AiChat tab must keep agent running in the background"
    );
    h.app.open_latest_ai_chat_tab();
    h.frame();
    h.frame();
    let reopened_is_ai = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .is_some_and(|t| matches!(t.kind, TabKind::AiChat(_)));
    assert!(reopened_is_ai, "open_latest_ai_chat_tab must reopen the running AI tab");
    assert!(
        h.find(Role::Button, "停止 AI 生成").is_some(),
        "reopened AiChat tab must still show live running agent UI"
    );
}

#[test]
fn harness_ai_quiet_collapsible_execution_trace_auto_collapses_and_toggles() {
    use floatsuite_app::state::AiToolCallStep;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_ai_chat_tab(None);
    let mut assistant = make_assistant_msg(2, "已完成 SDK 升级与插件重写。");
    assistant.reasoning = "先读新版 SDK 文档和当前插件代码，确认接口变化。".to_owned();
    assistant.thinking_secs = Some(4.5);
    assistant.tool_calls = vec![
        AiToolCallStep {
            id: "tc-1".to_owned(),
            name: "read_file".to_owned(),
            summary: "读取 .floatsuite/plugins/demo.plugin/index.js".to_owned(),
            output_preview: "300 / 1551 行".to_owned(),
            output_detail: "File: .floatsuite/plugins/demo.plugin/index.js (lines 1-300 of 1551)\n1: export const manifest = { id: \"demo\" };".to_owned(),
            ok: true,
            done: true,
        },
        AiToolCallStep {
            id: "tc-2".to_owned(),
            name: "edit_file".to_owned(),
            summary: "编辑 .floatsuite/plugins/demo.plugin/index.js".to_owned(),
            output_preview: "已替换 1 处".to_owned(),
            output_detail: "Edited '.floatsuite/plugins/demo.plugin/index.js' (1 replacement).".to_owned(),
            ok: true,
            done: true,
        },
        AiToolCallStep {
            id: "tc-3".to_owned(),
            name: "check_plugin".to_owned(),
            summary: "校验插件 .floatsuite/plugins/demo.plugin/index.js".to_owned(),
            output_preview: "语法与沙箱通过".to_owned(),
            output_detail: "Plugin check OK".to_owned(),
            ok: true,
            done: true,
        },
    ];
    h.app.ai.messages = vec![make_user_msg(1, "继续"), assistant];
    h.app.ai.sending = false;
    h.frame();
    h.frame();

    // 1) Completed reply auto-collapses the execution trace to a single quiet toggle button.
    assert!(
        h.find(Role::Button, "切换执行过程").is_some(),
        "completed turn with tool calls must show unified collapsible trace toggle"
    );
    let count_target_labels = |h: &Harness<FloatSuiteApp>| {
        h.all(Role::Label)
            .into_iter()
            .filter(|n| n.name() == Some(".floatsuite/plugins/demo.plugin/index.js"))
            .count()
    };
    assert_eq!(
        count_target_labels(&h),
        0,
        "collapsed trace must hide individual tool rows until expanded"
    );

    // 2) Clicking toggle expands the quiet borderless trace rows.
    h.click(Role::Button, "切换执行过程");
    h.frame();
    assert_eq!(
        count_target_labels(&h),
        3,
        "expanded trace must reveal all 3 tool call target rows"
    );
    assert!(
        h.find(Role::Label, "300 / 1551 行").is_some(),
        "expanded trace must show subtle right-aligned metadata"
    );

    // 3) Clicking toggle again collapses it back.
    h.click(Role::Button, "切换执行过程");
    h.frame();
    assert_eq!(
        count_target_labels(&h),
        0,
        "clicking trace toggle again must collapse rows"
    );

    // 4) User message also exposes quiet copy button.
    assert!(
        h.find(Role::Button, "复制用户消息").is_some(),
        "user bubble must expose quiet copy button"
    );
}

#[test]
fn ai_markdown_merges_contiguous_paragraphs_and_lists_into_single_selectable_block() {
    struct ProseApp {
        src: String,
    }
    impl cpui::App for ProseApp {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            let mut act = None;
            ui.column().fill().p(12).children(|ui| {
                show_markdown_streaming(ui, 99, &self.src, false, &mut act);
            });
        }
    }

    let md = "\
第一段说明，包含 `res.headers` 摘要。

**SDK 侧改进建议**
1. 跨池内存共享：`floatsuite.cache` 四池直通。
2. 响应头摘要：`res.headerHash` 零循环。";

    let mut h = Harness::with(
        Setup::new().size(560, 420),
        ProseApp { src: md.to_owned() },
    );
    h.frame();
    h.frame();

    // All 4 prose lines (paragraph + bold intro + 2 numbered list items) must live inside ONE
    // selectable rich-text element so dragging selects freely across paragraphs & list items!
    let merged = h
        .all(Role::Label)
        .into_iter()
        .chain(h.all(Role::Paragraph))
        .chain(h.all(Role::Document))
        .find(|el| {
            let text = el.name().or_else(|| el.node.value()).unwrap_or("");
            text.contains("第一段说明")
                && text.contains("SDK 侧改进建议")
                && text.contains("floatsuite.cache")
                && text.contains("res.headerHash")
        });
    assert!(
        merged.is_some(),
        "contiguous paragraphs and lists must merge into one selectable RichText element"
    );
}

#[test]
fn ai_reply_open_in_editor_creates_editable_scratch_buffer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.ai_panel_visible = true;
    h.app.ai_panel_width = 380.0;
    let reply_text = "# 诊断结论\n\n- 根因：缺少只读文档作用域。\n- 建议：放行 `~/.floatsuite/docs`。";
    h.app.ai.messages = vec![make_assistant_msg(42, reply_text)];
    h.frame();
    h.frame();

    // Click the "在编辑器里打开" button next to Copy / Regenerate on the AI reply.
    h.click(Role::Button, "在编辑器里打开");
    h.frame();

    let active_tab = h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .expect("active scratch tab");
    assert!(
        active_tab.title.starts_with("AI 回复") && active_tab.title.ends_with(".md"),
        "expected scratch buffer title like 'AI 回复 1.md', got {:?}",
        active_tab.title
    );
    let floatsuite_app::state::TabKind::File(fid) = active_tab.kind else {
        panic!("expected File tab for scratch buffer, got {:?}", active_tab.kind);
    };
    let file = h.app.files.get(&fid).expect("scratch FileTabState");
    assert!(file.is_scratch, "opened buffer must be marked as scratch");
    assert_eq!(file.content, reply_text);
    assert_eq!(
        file.md_mode,
        floatsuite_app::state::MarkdownViewMode::Source,
        "scratch reply buffer must open in Source mode for immediate editing"
    );

    // Saving a scratch buffer queues a Save As dialog rather than writing to a synthetic path;
    // saving to a real destination writes the file and promotes it to a regular file tab.
    h.app.save_active_tab();
    assert!(
        h.app.pending_save_scratch_dialog.is_some(),
        "saving a scratch buffer must request a Save As file dialog"
    );
    let dest = dir.path().join("notes/ai-diagnosis.md");
    h.app.pending_save_scratch_dialog = None;
    h.app.save_scratch_file_tab_to(fid, dest.clone());
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), reply_text);
    assert!(!h.app.files[&fid].is_scratch);
    assert_eq!(h.app.files[&fid].path, dest);
}

#[test]
fn ai_composer_at_mention_picks_workspace_file_and_injects_context() {
    use cpui::Key;

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
    std::fs::write(
        dir.path().join("src/scanner.rs"),
        "pub fn scan_target() -> &'static str { \"ok\" }\n",
    )
    .expect("write scanner.rs");
    std::fs::write(dir.path().join("README.md"), "# Demo Project\n").expect("write README.md");

    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.ai_panel_visible = true;
    h.app.ai_panel_width = 400.0;
    h.frame();
    h.frame();

    // 1) Click `@` button in the composer toolbar -> inserts `@`, KEEPS focus on AI 输入框,
    //    and shows readable workspace files (excluding binary `.db` files).
    std::fs::write(dir.path().join("cache.db"), b"SQLite format 3\0").expect("write cache.db");
    h.app.refresh_file_tree();
    for _ in 0..4 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        h.app.poll_backend();
        h.frame();
    }
    h.click(Role::Button, "引用工作区文件");
    h.frame();
    assert_eq!(h.app.ai.input, "@");
    assert!(
        h.app.ai.input_focused,
        "opening @ mention popup must NOT lose focus on AI 输入框"
    );
    assert!(
        h.find(Role::Button, "引用文件 src/scanner.rs").is_some(),
        "clicking @ must list workspace file src/scanner.rs in mention picker"
    );
    assert!(
        h.find(Role::Button, "引用文件 README.md").is_some(),
        "clicking @ must list workspace file README.md in mention picker"
    );
    assert!(
        h.find(Role::Button, "引用文件 cache.db").is_none(),
        "binary .db files must be excluded from text @ file mentions"
    );

    // 2) Arrow Down / Up navigation works while composer stays focused, and Enter attaches the
    //    highlighted item as a top chip WITHOUT leaving duplicate `@path` text in the textarea!
    h.key(Key::Down);
    h.frame();
    h.key(Key::Enter);
    h.frame();
    assert!(
        h.app.ai.input.is_empty(),
        "Down + Enter must strip temporary @ query from input once attached as chip, got {:?}",
        h.app.ai.input
    );
    assert_eq!(
        h.app.ai.attached_mentions.len(),
        1,
        "Down + Enter must attach the selected mention into ai.attached_mentions"
    );
    assert!(
        h.app.ai.input_focused,
        "composer must KEEP focus after accepting an @ mention via Enter"
    );
    assert!(
        h.app.ai.messages.is_empty(),
        "accepting an @ mention with Enter must NOT prematurely send a message"
    );
    assert!(
        h.find(Role::Button, "引用文件 src/scanner.rs").is_none(),
        "mention popup must close after attaching chip"
    );

    // Clear and also test typing `@scan` -> Enter -> chip only (clean textarea) -> type + Enter to send!
    h.app.ai.input.clear();
    h.app.ai.attached_mentions.clear();
    h.frame();
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.frame();
    h.type_text("@scan");
    h.frame();
    assert!(
        h.app.ai.input_focused,
        "typing @scan must keep AI 输入框 focused when popup opens"
    );
    assert!(h.find(Role::Button, "引用文件 src/scanner.rs").is_some());
    assert!(h.find(Role::Button, "引用文件 README.md").is_none());

    h.key(Key::Enter);
    h.frame();
    assert_eq!(
        h.app.ai.input, "",
        "pressing Enter on @ mention popup must remove '@scan' from textarea once attached as chip"
    );
    assert_eq!(h.app.ai.attached_mentions, vec!["src/scanner.rs".to_owned()]);
    assert!(
        h.app.ai.input_focused,
        "composer must KEEP focus after attaching src/scanner.rs chip"
    );
    assert!(
        h.find(Role::Button, "移除引用文件 src/scanner.rs").is_some(),
        "accepted @ mention must show a removable confirmation chip above the composer"
    );

    // 3) Continue typing and press Enter -> sends immediately AND embeds `<referenced_files>`!
    h.type_text("请审查实现");
    h.frame();
    h.key(Key::Enter);
    h.frame();
    let user_msg = h
        .app
        .ai
        .messages
        .iter()
        .find(|m| m.role == AiRole::User)
        .expect("pressing Enter after @ mention must send user message");
    assert_eq!(user_msg.content, "请审查实现");
    assert!(
        user_msg
            .context_label
            .as_deref()
            .is_some_and(|l| l.contains("@scanner.rs")),
        "sent user message should show attached mention label, got: {:?}",
        user_msg.context_label
    );
    assert!(
        user_msg
            .wire_content
            .contains("<file path=\"src/scanner.rs\">"),
        "wire_content must include referenced file block, got: {}",
        user_msg.wire_content
    );
    assert!(user_msg.wire_content.contains("pub fn scan_target()"));
    assert!(h.app.ai.attached_mentions.is_empty());

    // 4) Folder @ mention: typing `@src` offers folder `src/`, clicking attaches chip with clean
    //    textarea, and sending expands `<folder path="src/">` with tree & files!
    h.app.ai.sending = false;
    h.app.ai.messages.clear();
    h.app.ai.input.clear();
    h.frame();
    h.click(Role::MultilineTextInput, "AI 输入框");
    h.frame();
    h.type_text("@src");
    h.frame();
    assert!(
        h.find(Role::Button, "引用目录 src/").is_some(),
        "typing @src must offer folder candidate 'src/' in mention picker"
    );
    h.click(Role::Button, "引用目录 src/");
    h.frame();
    assert_eq!(h.app.ai.input, "");
    assert_eq!(h.app.ai.attached_mentions, vec!["src/".to_owned()]);
    assert!(
        h.find(Role::Button, "移除引用文件 src/").is_some(),
        "accepted folder @ mention must show a removable confirmation chip"
    );
    h.type_text("总结这个目录");
    h.frame();
    h.key(Key::Enter);
    h.frame();
    let folder_msg = h
        .app
        .ai
        .messages
        .iter()
        .find(|m| m.role == AiRole::User)
        .expect("sending after @src/ must create user message");
    assert_eq!(folder_msg.content, "总结这个目录");
    assert!(
        folder_msg.wire_content.contains("<folder path=\"src/\">")
            && folder_msg.wire_content.contains("scanner.rs")
            && folder_msg.wire_content.contains("pub fn scan_target()"),
        "wire_content must expand @src/ into <folder path=\"src/\"> with tree and inlined files, got: {}",
        folder_msg.wire_content
    );
}

#[test]
fn ai_composer_slash_skill_autocomplete_and_live_skill_chip() {
    use cpui::Key;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 800),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.ai_panel_visible = true;
    h.app.ai_panel_width = 460.0;
    h.frame();
    h.frame();

    // 1) Click `/` trigger button -> inserts `/`, keeps focus on AI 输入框, and opens slash picker
    //    listing the out-of-the-box `plugin-ui-design` skill and `/compact`.
    h.click(Role::Button, "调用技能或命令");
    h.frame();
    assert_eq!(h.app.ai.input, "/");
    assert!(
        h.app.ai.input_focused,
        "opening / slash popup must keep focus on AI 输入框"
    );
    assert!(
        h.find(Role::Button, "插入技能 /skill:plugin-ui-design")
            .is_some(),
        "slash popup must list built-in skill /skill:plugin-ui-design"
    );
    assert!(
        h.find(Role::Button, "插入技能 /skill:plugin-dev")
            .is_some(),
        "slash popup must list built-in skill /skill:plugin-dev"
    );
    assert!(
        h.find(Role::Button, "插入命令 /compact").is_some(),
        "slash popup must list /compact command"
    );

    // 2) Filter with `skill:ui` + Enter -> completes `/skill:plugin-ui-design `, does NOT send yet,
    //    and immediately lights up the live recognition chip above the composer!
    h.type_text("skill:ui");
    h.frame();
    assert!(
        h.find(Role::Button, "插入技能 /skill:plugin-ui-design")
            .is_some()
    );
    assert!(h.find(Role::Button, "插入命令 /compact").is_none());

    h.key(Key::Enter);
    h.frame();
    assert_eq!(h.app.ai.input, "/skill:plugin-ui-design ");
    assert!(
        h.app.ai.messages.is_empty(),
        "accepting a skill completion with Enter must NOT prematurely send"
    );
    assert!(
        h.app.ai.input_focused,
        "composer must keep focus after accepting skill completion"
    );
    assert!(
        h.find(Role::Button, "移除技能 plugin-ui-design").is_some(),
        "active /skill:plugin-ui-design must display a live confirmation chip"
    );

    // 3) Type prompt body + Enter -> sends with `技能: plugin-ui-design` context label & expanded XML!
    h.type_text("优化这个插件");
    h.frame();
    h.key(Key::Enter);
    h.frame();
    let user_msg = h
        .app
        .ai
        .messages
        .iter()
        .find(|m| m.role == AiRole::User)
        .expect("pressing Enter after skill completion must send");
    assert!(
        user_msg
            .context_label
            .as_deref()
            .is_some_and(|l| l.contains("技能: plugin-ui-design")),
        "sent user message must show invoked skill badge, got: {:?}",
        user_msg.context_label
    );
    assert!(
        user_msg
            .wire_content
            .contains("<skill name=\"plugin-ui-design\"")
            && user_msg.wire_content.contains("优化这个插件"),
        "wire_content must expand skill instructions, got: {}",
        user_msg.wire_content
    );

    // 4) Pasting multi-line `/skill:plugin-ui-design\n请审查布局` shows live chip without popup,
    //    and clicking the remove button strips only the leading skill line cleanly!
    h.app.stop_ai_chat();
    h.app.ai.input = "/skill:plugin-ui-design\n请审查布局".to_owned();
    h.frame();
    assert!(
        h.find(Role::Button, "插入技能 /skill:plugin-ui-design")
            .is_none(),
        "multi-line prompt with completed skill token must NOT keep autocomplete popup open"
    );
    assert!(
        h.find(Role::Button, "移除技能 plugin-ui-design").is_some(),
        "multi-line /skill:plugin-ui-design prompt must show live skill chip"
    );
    h.click(Role::Button, "移除技能 plugin-ui-design");
    h.frame();
    assert_eq!(h.app.ai.input, "请审查布局");

    // 5) Unknown skill name followed by newline shows warning chip so typos are caught immediately.
    h.app.ai.input = "/skill:no-such-skill\n检查一下".to_owned();
    h.frame();
    assert!(
        h.find(Role::Button, "移除技能 no-such-skill").is_some(),
        "unknown /skill: token followed by newline must show warning chip"
    );
}

#[test]
fn ai_streaming_wave_displays_scrolling_gray_think_ticker_and_toggles_reasoning() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1200, 780),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.ai_panel_visible = true;
    h.app.ai_panel_width = 420.0;
    let mut asst = make_assistant_msg(2, "接下来修改 `framework-fingerprint` 的特征规则...");
    asst.reasoning = "第一行旧思考内容\n- **正在比对** 目标站点的 Set-Cookie 与 Shiro rememberMe 响应特征，准备写入检测逻辑并验证边界情况".to_owned();
    asst.reasoning_expanded = false;
    h.app.ai.messages = vec![make_user_msg(1, "优化指纹识别插件"), asst];
    h.app.ai.sending = true;
    h.app.ai.stream_speed.smoothed_tps = Some(112.4);
    h.frame();
    h.advance(Duration::from_millis(66));
    h.frame();

    let expected_aria = "实时思考链：正在比对 目标站点的 Set-Cookie 与 Shiro rememberMe 响应特征，准备写入检测逻辑并验证边界情况";
    assert!(
        h.find(Role::Label, "~112 tok/s").is_some(),
        "before calibration, streaming wave row must display estimated ~112 tok/s"
    );
    // Once calibrated by API completion_tokens, displays exact `112 tok/s` without `~`.
    h.app.ai.stream_speed.calibrated_rounds = 1;
    h.frame();
    assert!(
        h.find(Role::Label, "112 tok/s").is_some(),
        "after calibration, streaming wave row must display calibrated 112 tok/s"
    );
    assert!(
        h.find(Role::Label, "·").is_some(),
        "streaming wave row must keep the middot separator between tok/s and thinking ticker"
    );
    assert!(
        h.find(Role::Label, "正在生成…").is_none() && h.find(Role::Label, "正在思考…").is_none(),
        "streaming wave row must stay clean without verbose 正在生成/正在思考 labels"
    );
    let ticker = h
        .find(Role::Button, expected_aria)
        .expect("streaming wave row must display live 1-line gray thinking ticker");
    assert!(
        ticker.rect().h <= 20.0 && ticker.rect().w > 40.0,
        "thinking ticker must stay single-line and occupy remaining row width: {:?}",
        ticker.rect()
    );

    // Clicking the scrolling gray thinking ticker expands the full reasoning block!
    h.click(Role::Button, expected_aria);
    h.frame();
    assert!(
        h.app.ai.messages[1].reasoning_expanded,
        "clicking the live thinking ticker must toggle full reasoning disclosure"
    );

    // Verify sliding-window speed calibration + prompt cache hit rate inside 上下文占用 popover!
    h.app.ai.last_usage_tokens = Some(47_310);
    h.app.ai.last_usage_msg_count = h.app.ai.messages.len();
    h.app.ai.last_prompt_tokens = Some(47_000);
    h.app.ai.last_cached_tokens = Some(39_600);
    h.app.ai.session_prompt_tokens = 120_000;
    h.app.ai.session_cached_tokens = 96_000;
    h.frame();

    let ctx_usage = h.app.ai_context_usage();
    let hit_pct = ctx_usage.last_cache_hit_rate.expect("last_cache_hit_rate");
    assert!((hit_pct - 84.255).abs() < 0.2, "got {hit_pct}");
    let sess_pct = ctx_usage
        .session_cache_hit_rate
        .expect("session_cache_hit_rate");
    assert!((sess_pct - 80.0).abs() < 0.1, "got {sess_pct}");

    // Open the context ring popover and confirm cache hit rate rows render cleanly.
    let ring = h
        .all(Role::Label)
        .into_iter()
        .find(|el| el.name().is_some_and(|n| n.contains("47K")))
        .expect("context token pill");
    h.click_at(ring.center());
    h.frame();
    assert!(
        h.find(Role::Label, "缓存命中率").is_some()
            && h.find(Role::Label, "84.3% (39K)").is_some()
            && h.find(Role::Label, "本会话累计").is_some()
            && h.find(Role::Label, "80.0% (96K)").is_some(),
        "context usage popover must show prompt cache hit rate and session cumulative hit rate"
    );
}
