use std::fs;
use std::ops::Range;
use std::sync::Arc;

use cpui::{App, Key, Ui};
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::state::{AiChatMessage, AiRole, SettingsSection, TabKind, TomlEditMode};
use floatsuite_app::views::file_editor::for_each_bounded_ruler_tick;
use floatsuite_app::views::markdown::{
    MarkdownAction, debug_verify_streaming_cache_parity, show_markdown_streaming,
};
use floatsuite_app::views::response_render::{
    RenderViewConfig, RenderedResponse, build_rendered_response_from_parts, show_rendered_response,
};
use floatsuite_app::views::webview_host::PreviewWebViewSlot;
use floatsuite_app::FloatSuiteApp;
use floatsuite_core::agent_resources::{AgentSkill, SkillSource};

// ---------------------------------------------------------------------------
// 1. Streaming Markdown Prefix-Block Cache + Open CodeBlock Incremental Lexing
// ---------------------------------------------------------------------------

#[test]
fn streaming_markdown_prefix_cache_matches_full_parse_across_all_block_types_and_edge_cases() {
    let doc = concat!(
        "# 标题一\n\n",
        "第一段正文，包含 **粗体**、`code` 和 [链接](https://example.com)。\n",
        "---x 不是分割线，而是续行\n\n",
        "---\n\n",
        "| 字段 | 含义 | 值 |\n",
        "| - | :--: | --: |\n",
        "| `X-Auth` | 令牌 | 123 |\n",
        "| `X-Trace` | 追踪 | 456 |\n\n",
        "> [!WARNING]\n",
        "> 注意检查 **TLS** 与重定向。\n\n",
        "- 项目一\n",
        "  - 子项目 `nested`\n",
        "- [x] 已完成任务\n\n",
        "```rust\r\n",
        "fn main() {\r\n",
        "    let x = 42;\r\n",
        "\r\n",
        "    println!(\"{x}\");\r\n",
        "}\r\n",
        "```\r\n\n",
        "```js\n",
        "// plugin: auto-sign.plugin\n",
        "export const manifest = { id: \"auto-sign\", name: \"Auto Sign\" };\n",
        "export function onRequest(req) {\n",
        "    req.headers[\"X-Sign\"] = \"ok\";\n",
        "}\n",
        "```\n\n",
        "最后一段包含未触发的 #x 与 ```inline``` 代码。\n"
    );

    // 1) Stream in small 7-byte chunks (respecting UTF-8 char boundaries)
    let mut small_chunks: Vec<&str> = Vec::new();
    let mut pos = 0usize;
    while pos < doc.len() {
        let mut end = (pos + 7).min(doc.len());
        while end < doc.len() && !doc.is_char_boundary(end) {
            end += 1;
        }
        small_chunks.push(&doc[pos..end]);
        pos = end;
    }
    let (stable_end, frozen_count) =
        debug_verify_streaming_cache_parity(&small_chunks).expect("7-byte chunk streaming parity");
    assert!(
        stable_end > doc.len() / 2,
        "expected majority of prefix to freeze during streaming, got stable_end={stable_end} / {}",
        doc.len()
    );
    assert!(
        frozen_count >= 6,
        "expected at least 6 frozen top-level blocks, got {frozen_count}"
    );

    // 2) Adversarial boundary chunks: `---` -> `---x`, `#` -> `#x`, ```` ``` ```` -> ```` ```a` ````,
    //    table delimiter mismatch, CRLF split between `\r` and `\n`, open code block extended line-by-line
    let tricky_chunks = [
        "alpha\n",
        "---",
        "x\n\n",
        "beta\n",
        "#",
        "x\n\n",
        "gamma\n",
        "```",
        "foo`\n\n",
        "delta | col2\n",
        "| - | - |",
        " - |\n\n",
        "```rust\n",
        "let a = 1;\r",
        "\n",
        "let b",
        " = 2;\n",
        "\n",
        "let c = a + b;\n",
        "``",
        "`\n",
        "done",
    ];
    let (tricky_stable, tricky_frozen) = debug_verify_streaming_cache_parity(&tricky_chunks)
        .expect("adversarial boundary streaming parity");
    assert!(tricky_stable > 0);
    assert!(tricky_frozen >= 4);
}

struct StreamingMdHarnessApp {
    src: String,
    streaming: bool,
    last_action: Option<MarkdownAction>,
}

impl App for StreamingMdHarnessApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.column().fill().p(12).children(|ui| {
            let mut act = None;
            show_markdown_streaming(ui, 42, &self.src, self.streaming, &mut act);
            if act.is_some() {
                self.last_action = act;
            }
        });
    }
}

#[test]
fn streaming_markdown_ui_updates_open_plugin_code_block_and_enables_save_on_close() {
    let mut h = Harness::with(
        Setup::new().size(480, 640),
        StreamingMdHarnessApp {
            src: "# Header\n\n```js\n// plugin: demo.plugin\nexport const manifest = { id: \"demo\" };\n"
                .to_owned(),
            streaming: true,
            last_action: None,
        },
    );
    h.frame();
    assert!(
        h.find(Role::Button, "保存 AI 插件").is_none(),
        "unclosed plugin code block must hide Save Plugin while streaming"
    );

    // Append more lines inside the open code block (hits incremental open-code path)
    h.app.src.push_str("export function onRequest(req) {}\n");
    h.frame();
    assert!(h.find(Role::Button, "保存 AI 插件").is_none());

    // Close fence -> code block closes & freezes -> Save Plugin appears
    h.app.src.push_str("```\n");
    h.frame();
    assert!(
        h.find(Role::Button, "保存 AI 插件").is_some(),
        "closed plugin code block must show Save Plugin button"
    );

    // Finish streaming -> steady state
    h.app.streaming = false;
    h.frame();
    assert!(h.find(Role::Button, "保存 AI 插件").is_some());
}

// ---------------------------------------------------------------------------
// 2. settings.rs Browser Path Draft Re-Sync After Reset + Narrow Layout
// ---------------------------------------------------------------------------

#[test]
fn settings_browser_paths_resync_after_reset_to_defaults() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(920, 700),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_settings_tab(SettingsSection::Browser);
    h.frame();
    h.frame();

    // Enter a custom browser path and save it.
    h.click(Role::TextInput, "自定义图形浏览器路径");
    h.type_text("/opt/custom-chromium");
    h.frame();
    h.click(Role::Button, "保存浏览器与 Moli 路径设置");
    h.frame();
    assert_eq!(
        h.app.global_dir.config.browser.custom_browser_path,
        "/opt/custom-chromium"
    );

    // Now reset browser.toml to defaults (simulating "恢复默认配置" or external config change).
    let browser_cfg_path = h
        .app
        .config_path_for_section(SettingsSection::Browser)
        .expect("browser config path");
    h.app
        .reset_config_path_to_defaults(&browser_cfg_path)
        .expect("reset browser config");
    assert_eq!(h.app.global_dir.config.browser.custom_browser_path, "");

    // Re-render Settings; the draft MUST re-sync to `""` instead of retaining `/opt/custom-chromium`.
    h.frame();
    h.frame();

    // Clicking "保存浏览器与 Moli 路径设置" without touching the input would overwrite config with
    // the stale draft if re-sync failed!
    h.click(Role::Button, "保存浏览器与 Moli 路径设置");
    h.frame();
    assert_eq!(
        h.app.global_dir.config.browser.custom_browser_path, "",
        "stale ui.local browser path draft must re-sync after reset"
    );

    // Verify left rail "查看当前配置文件源码" button remains clickable via Role::Button.
    assert!(
        h.find(Role::Button, "查看当前配置文件源码").is_some(),
        "left rail source button must retain Role::Button accessibility"
    );
}

// ---------------------------------------------------------------------------
// 3. ai_sidebar.rs Popovers Set preview_webview_obscured + 280px Narrow Layout
// ---------------------------------------------------------------------------

#[test]
fn ai_sidebar_popovers_set_preview_webview_obscured_and_narrow_280px_no_clip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.ai_panel_visible = true;
    app.ai_panel_width = 280.0;
    // Populate many skills & MCP servers to verify bounded scrollable Agent Resources popover.
    for i in 0..10 {
        app.ai.loaded_skills.push(AgentSkill {
            name: format!("very-long-security-audit-skill-name-{i}"),
            description: format!("Detailed security workflow description for skill #{i}"),
            file_path: dir.path().join(format!("skill-{i}.md")),
            base_dir: dir.path().to_path_buf(),
            disable_model_invocation: false,
            source: SkillSource::User,
        });
    }

    let mut h = Harness::with(Setup::new().size(960, 680), app);
    h.frame();
    h.frame();

    // At 280px width, AI permission mode button must remain visible & clickable (not clipped!).
    let perm_btn = h
        .find(Role::Button, "AI 权限模式")
        .expect("AI 权限模式 button must be visible at 280px panel width");
    assert!(
        perm_btn.rect().w > 20.0 && perm_btn.rect().x + perm_btn.rect().w <= 960.0,
        "AI 权限模式 button must not clip past right edge: {:?}",
        perm_btn.rect()
    );
    assert!(
        !h.app.preview_webview_obscured,
        "preview_webview_obscured should be false when no AI popover is open"
    );

    // Opening AI permission mode popover must set `preview_webview_obscured = true`.
    h.click(Role::Button, "AI 权限模式");
    h.frame();
    assert!(
        h.app.preview_webview_obscured,
        "opening AI 权限模式 popover must set preview_webview_obscured = true"
    );

    // Closing popover via Escape must restore `preview_webview_obscured = false`.
    h.key(Key::Escape);
    h.frame();
    assert!(
        !h.app.preview_webview_obscured,
        "closing popover must clear preview_webview_obscured"
    );

    // Opening Agent Resources popover must also set `preview_webview_obscured = true` and stay
    // bounded in height despite 10 skills.
    h.click(Role::Button, "Agent 配置（AGENTS.md、Skills 与 MCP）");
    h.frame();
    assert!(
        h.app.preview_webview_obscured,
        "opening Agent 配置 popover must set preview_webview_obscured = true"
    );
    h.key(Key::Escape);
    h.frame();

    // Streaming with draft text at 280px: Stop button must remain visible & within window bounds.
    h.app.ai.sending = true;
    h.app.ai.input = "follow up prompt".to_owned();
    h.frame();
    let stop_btn = h
        .find(Role::Button, "停止 AI 生成")
        .expect("Stop button must be visible while streaming at 280px");
    assert!(
        stop_btn.rect().x + stop_btn.rect().w <= 960.0,
        "Stop button must not overflow right edge at 280px: {:?}",
        stop_btn.rect()
    );
}

#[test]
fn ai_sidebar_resize_widths_280_to_800_never_clip_stop_send_or_user_bubble() {
    let dir = tempfile::tempdir().expect("tempdir");
    let win_w = 1400.0_f32;
    let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
    app.ai_panel_visible = true;
    app.global_dir.config.ai_model = "deepseek-v4.1-flash".to_owned();
    app.global_dir.config.ai_reasoning_effort = "high".to_owned();
    let long_user_msg = "请你帮我详细分析这个登录接口返回的 401 鉴权失败响应，重点排查 Authorization 请求头、Cookie 域属性、时间戳签名算法以及可能存在的重定向链路问题，并给出可以直接复现的排查步骤。";
    app.ai.messages.push(AiChatMessage {
        id: 101,
        role: AiRole::User,
        content: long_user_msg.to_owned(),
        reasoning: String::new(),
        thinking_secs: None,
        reasoning_expanded: false,
        context_label: Some("POST https://api.example.com/v1/auth/login?redirect=/dashboard".to_owned()),
        wire_content: long_user_msg.to_owned(),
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
    app.ai.messages.push(AiChatMessage {
        id: 102,
        role: AiRole::Assistant,
        content: "已收到请求，下面按 **鉴权头**、Cookie 与签名顺序逐项排查：\n\n1. 检查 `Authorization: Bearer ...` 是否过期。\n2. 核对响应 `Set-Cookie` 的 `Domain` 与 `SameSite` 属性。".to_owned(),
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

    let mut h = Harness::with(Setup::new().size(win_w, 760.0), app);

    for width in [280.0_f32, 420.0, 520.0, 560.0, 620.0, 800.0] {
        h.app.ai_panel_width = width;
        // 1) Streaming with empty draft -> red Stop button must never be sliced at right border
        h.app.ai.sending = true;
        h.app.ai.input.clear();
        h.frame();
        h.frame();

        let stop_btn = h
            .find(Role::Button, "停止 AI 生成")
            .unwrap_or_else(|| panic!("Stop button missing at width {width}"));
        let sr = stop_btn.rect();
        assert!(
            sr.w >= 20.0 && sr.x + sr.w <= win_w - 8.0,
            "Stop button sliced/overflowing at width {width}: {sr:?} (win_w={win_w})"
        );

        let perm_btn = h
            .find(Role::Button, "AI 权限模式")
            .unwrap_or_else(|| panic!("AI 权限模式 missing at width {width}"));
        let pr = perm_btn.rect();
        assert!(
            pr.w >= 20.0 && pr.x + pr.w <= win_w - 8.0,
            "AI 权限模式 overflowing at width {width}: {pr:?}"
        );

        // User message bubble text must stay strictly inside the panel's right edge
        let user_node = h
            .find(Role::Label, long_user_msg)
            .or_else(|| h.find(Role::Document, long_user_msg))
            .unwrap_or_else(|| panic!("User message node missing at width {width}"));
        let ur = user_node.rect();
        assert!(
            ur.x >= win_w - 8.0 - width && ur.x + ur.w <= win_w - 14.0,
            "User bubble text clipped/overflowing at width {width}: {ur:?} (panel right={})",
            win_w - 8.0
        );

        // 2) Streaming WITH draft text (Steer + Queue + Stop) -> Stop button still unclipped
        h.app.ai.input = "顺便检查一下 CORS 头".to_owned();
        h.frame();
        h.frame();
        let stop_btn_draft = h
            .find(Role::Button, "停止 AI 生成")
            .unwrap_or_else(|| panic!("Stop button (with draft) missing at width {width}"));
        let sdr = stop_btn_draft.rect();
        assert!(
            sdr.w >= 20.0 && sdr.x + sdr.w <= win_w - 8.0,
            "Stop button (with draft) sliced/overflowing at width {width}: {sdr:?}"
        );

        // 3) Idle with draft -> Send button unclipped
        h.app.ai.sending = false;
        h.frame();
        h.frame();
        let send_btn = h
            .find(Role::Button, "发送 AI 消息")
            .unwrap_or_else(|| panic!("Send button missing at width {width}"));
        let bsr = send_btn.rect();
        assert!(
            bsr.w >= 20.0 && bsr.x + bsr.w <= win_w - 8.0,
            "Send button sliced/overflowing at width {width}: {bsr:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. toml_editor.rs Source-Mode `ai_action` Forwarding
// ---------------------------------------------------------------------------

#[test]
fn toml_editor_source_mode_forwards_ai_context_action() {
    let dir = tempfile::tempdir().expect("tempdir");
    let toml_path = dir.path().join("sample.toml");
    fs::write(&toml_path, "listen_addr = \"127.0.0.1:8080\"\n").expect("write sample.toml");

    let mut h = Harness::with(
        Setup::new().size(1100, 720),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.ai_panel_visible = false;
    h.app.open_path(toml_path);
    h.frame();
    h.frame();

    // Switch TOML editor to Source mode
    let file_id = match h
        .app
        .active_tab_id
        .and_then(|id| h.app.tabs.iter().find(|t| t.id == id))
        .map(|t| t.kind)
    {
        Some(TabKind::File(fid)) => fid,
        other => panic!("expected File tab, got {other:?}"),
    };
    h.app.files.get_mut(&file_id).unwrap().toml_mode = TomlEditMode::Source;
    h.frame();
    h.frame();

    // Right-click inside Source code canvas and trigger AI context submenu action
    let canvas_rect = h
        .find(Role::MultilineTextInput, "文件内容 sample.toml")
        .expect("TOML source editor canvas")
        .rect();
    h.secondary_click_at((canvas_rect.x + 80.0, canvas_rect.y + 18.0));
    h.frame();

    // Hover/open "咨询 AI" submenu and click "附带当前文件到对话"
    assert!(
        h.find(Role::MenuItem, "咨询 AI").is_some(),
        "expected '咨询 AI' submenu in TOML source mode"
    );
    h.hover(Role::MenuItem, "咨询 AI");
    h.frame();
    let ai_item = h
        .find(Role::MenuItem, "附带当前文件到对话")
        .expect("expected '附带当前文件到对话' menu item in TOML source mode");
    let pt = ai_item.rect();
    h.click_at((pt.x + pt.w * 0.5, pt.y + pt.h * 0.5));
    h.frame();
    h.frame();

    assert!(
        h.app.ai_panel_visible,
        "TOML Source-mode AI context action must forward ai_action and open AI panel"
    );
    assert!(
        h.app.ai.attached_mentions.iter().any(|p| p.contains("sample.toml")),
        "TOML Source-mode AI context action must attach sample.toml mention, got {:?}",
        h.app.ai.attached_mentions
    );
}

// ---------------------------------------------------------------------------
// 5. file_editor.rs Overview Ruler Bounded <=300 Iterations
// ---------------------------------------------------------------------------

#[test]
fn file_editor_overview_ruler_is_bounded_to_300_iterations_for_100k_matches() {
    let line_count = 100_000usize;
    let line_starts: Vec<usize> = (0..line_count).map(|i| i * 10).collect();
    let matches: Vec<Range<usize>> = (0..line_count).map(|i| (i * 10)..(i * 10 + 3)).collect();

    let mut ticks_600 = Vec::new();
    let iters_600 = for_each_bounded_ruler_tick(
        &matches,
        &line_starts,
        6.0,
        600.0,
        line_count as f32,
        |y| ticks_600.push(y),
    );
    assert!(
        iters_600 <= 300,
        "expected <= 300 iterations on 600px track with 100k matches, got {iters_600}"
    );
    assert!(!ticks_600.is_empty());
    for pair in ticks_600.windows(2) {
        assert!(pair[1] >= pair[0] + 2.0, "ticks must be >= 2px apart: {pair:?}");
    }

    // Even on a tall 2000px track, work stays strictly <= 300 iterations.
    let mut ticks_2000 = Vec::new();
    let iters_2000 = for_each_bounded_ruler_tick(
        &matches,
        &line_starts,
        6.0,
        2000.0,
        line_count as f32,
        |y| ticks_2000.push(y),
    );
    assert!(
        iters_2000 <= 300,
        "expected <= 300 iterations on 2000px track with 100k matches, got {iters_2000}"
    );
    assert!(!ticks_2000.is_empty());
}

// ---------------------------------------------------------------------------
// 6. response_render.rs / webview_host.rs Arc<str> Zero-Copy Sharing
// ---------------------------------------------------------------------------

struct WebViewArcHarnessApp {
    rendered: RenderedResponse,
    last_slot: Option<PreviewWebViewSlot>,
}

impl App for WebViewArcHarnessApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let out = show_rendered_response(
            &self.rendered,
            RenderViewConfig {
                base_url: Some("https://example.test/page"),
                allow_external: false,
                native_webview_available: true,
                content_key_salt: 77,
                context_menu: None,
            },
            ui,
        );
        self.last_slot = out.webview_slot;
    }
}

#[test]
fn response_render_reuses_prepared_html_arc_across_frames_zero_copy() {
    let html = format!(
        "<!doctype html><html><head><title>Big</title></head><body><p>{}</p></body></html>",
        "A".repeat(32_768)
    );
    let rendered = build_rendered_response_from_parts(html.as_bytes(), Some("text/html"), None);
    let mut h = Harness::with(
        Setup::new().size(640, 480),
        WebViewArcHarnessApp {
            rendered,
            last_slot: None,
        },
    );
    h.frame();
    let first = h.app.last_slot.clone().expect("first webview slot");
    h.frame();
    let second = h.app.last_slot.clone().expect("second webview slot");

    assert_eq!(first.content_key, second.content_key);
    assert!(
        Arc::ptr_eq(&first.prepared_html, &second.prepared_html),
        "prepared_html must reuse the same Arc<str> across frames (O(1), zero copy)"
    );
}

#[test]
fn response_render_narrow_300px_keeps_open_in_browser_button_unclipped() {
    let html = "<!doctype html><html><head><title>Very Long Response Page Title For Narrow Split Pane</title></head><body><p>Hello</p></body></html>";
    let rendered = build_rendered_response_from_parts(html.as_bytes(), Some("text/html"), None);
    let mut h = Harness::with(
        Setup::new().size(300.0, 400.0),
        WebViewArcHarnessApp {
            rendered,
            last_slot: None,
        },
    );
    h.frame();
    h.frame();
    let btn = h
        .find(Role::Button, "在系统浏览器中打开")
        .expect("open in browser button must remain accessible at 300px");
    let r = btn.rect();
    assert!(
        r.w >= 18.0 && r.x + r.w <= 300.0,
        "open in browser button must not clip at 300px: {r:?}"
    );
}

// ---------------------------------------------------------------------------
// 7. AI Conversation Visual & Motion Polish (Welcome Grid, Timeline Trace, Copy Feedback)
// ---------------------------------------------------------------------------

#[test]
fn ai_conversation_welcome_timeline_trace_streaming_wave_and_copy_feedback_render_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut h = Harness::with(
        Setup::new().size(1280, 820),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.open_ai_chat_tab(None);
    h.frame();
    h.frame();

    // 1) Main-tab empty state renders 2-col editorial hero + all starter prompts intact
    assert!(h.find(Role::Label, "HTTP 调试与插件助手").is_some());
    assert!(h.find(Role::Label, "添加一个 Skill").is_some());
    assert!(h.find(Role::Label, "添加一个 MCP").is_some());

    // 2) Live conversation with User bubble, Timeline execution trace (running + ok + failed),
    //    reasoning accordion, and streaming wave renders cleanly without clipping
    h.app.ai.messages.push(AiChatMessage {
        id: 1,
        role: AiRole::User,
        content: "帮我检查登录接口签名逻辑".to_owned(),
        wire_content: String::new(),
        reasoning: String::new(),
        reasoning_expanded: false,
        thinking_secs: None,
        context_label: Some("POST /api/login".to_owned()),
        images: Vec::new(),
        tool_calls: Vec::new(),
        interrupted: false,
        compacted_count: 0,
        compact_tokens_before: 0,
        compact_tokens_after: 0,
        compact_auto: false,
        compact_expanded: false,
        created_at: Some(1),
    });
    h.app.ai.messages.push(AiChatMessage {
        id: 2,
        role: AiRole::Assistant,
        content: "已定位到前端加签函数 `signPayload()`。".to_owned(),
        wire_content: String::new(),
        reasoning: "先检索工作区里的登录请求，再检查 JS 中的签名字段。".to_owned(),
        reasoning_expanded: true,
        thinking_secs: Some(1.6),
        context_label: None,
        images: Vec::new(),
        tool_calls: vec![
            floatsuite_app::state::AiToolCallStep {
                id: "tc-1".to_owned(),
                name: "read_file".to_owned(),
                summary: "src/login.js".to_owned(),
                output_preview: "42 行".to_owned(),
                output_detail: "function signPayload(x) { return md5(x); }".to_owned(),
                ok: true,
                done: true,
            },
            floatsuite_app::state::AiToolCallStep {
                id: "tc-2".to_owned(),
                name: "history_search".to_owned(),
                summary: "/api/login".to_owned(),
                output_preview: String::new(),
                output_detail: String::new(),
                ok: true,
                done: false,
            },
        ],
        interrupted: false,
        compacted_count: 0,
        compact_tokens_before: 0,
        compact_tokens_after: 0,
        compact_auto: false,
        compact_expanded: false,
        created_at: Some(2),
    });
    h.app.ai.sending = true;
    h.frame();
    h.frame();

    assert!(h.find(Role::Button, "切换执行过程").is_some());
    assert!(h.find(Role::Button, "复制用户消息").is_some());
    assert!(h.find(Role::Status, "AI 正在生成").is_some());
    assert!(h.find(Role::Label, "正在生成…").is_none());
    assert!(h.find(Role::Label, "正在思考…").is_none());

    // 3) Finish streaming -> copy button on assistant reply works & keeps aria_label
    h.app.ai.sending = false;
    h.app.ai.messages[1].tool_calls[1].done = true;
    h.frame();
    h.frame();
    assert!(h.find(Role::Button, "复制 AI 回复").is_some());
    h.click(Role::Button, "复制 AI 回复");
    h.frame();
    assert!(h.find(Role::Button, "复制 AI 回复").is_some());
}
