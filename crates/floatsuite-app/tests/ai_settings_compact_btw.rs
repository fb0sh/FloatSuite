//! Regression & `cpui-test::Harness` behavior tests covering:
//! 1. AI model recognition (date/preview suffix stripping, built-in offline fallback, live
//!    Settings autofill, and `AiConnectionTested` not clobbering Browser Console state).
//! 2. Pi-aligned context compaction UI (inline muted gray token stats, smooth live animation,
//!    zero dismiss `×` button, mid-loop `compact_context` tool-call integration).
//! 3. Ephemeral `/btw` side-question floating modal (works even while main chat is busy, streams
//!    into modal without polluting main chat history).

use cpui_test::{Harness, Role, Setup};
use floatsuite_app::backend::{AiModelInfo, BackendEvent, lookup_builtin_fallback_model_info};
use floatsuite_app::state::{AiChatMessage, AiRole, SettingsSection};
use floatsuite_app::{FloatSuiteApp, ThemeMode, build_theme};

fn test_harness(app: FloatSuiteApp) -> Harness<FloatSuiteApp> {
    Harness::with(
        Setup::new()
            .size(1280, 820)
            .fonts(cpui_test::fonts())
            .theme(build_theme(ThemeMode::Light)),
        app,
    )
}

#[test]
fn builtin_fallback_recognizes_dated_prefixed_and_mainstream_models() {
    let claude = lookup_builtin_fallback_model_info("anthropic/claude-sonnet-4-5-20250929")
        .expect("dated claude sonnet 4.5");
    assert_eq!(claude.limit_context, Some(200_000));
    assert_eq!(claude.limit_output, Some(64_000));
    assert!(claude.reasoning);
    assert!(claude.reasoning_options.contains(&"high".to_owned()));

    let gpt5 = lookup_builtin_fallback_model_info("openai/gpt-5.4@500k").expect("gpt-5.4@500k");
    assert_eq!(gpt5.limit_context, Some(500_000));
    assert_eq!(gpt5.limit_output, Some(128_000));
    assert!(gpt5.reasoning);

    let gemini = lookup_builtin_fallback_model_info("gemini-2.5-pro-preview-06-05")
        .expect("dated gemini 2.5 preview");
    assert_eq!(gemini.limit_context, Some(1_048_576));
    assert_eq!(gemini.limit_output, Some(65_536));

    let ds = lookup_builtin_fallback_model_info("auto/deepseek-v4.1-flash:thinking")
        .expect("gateway deepseek v4");
    assert_eq!(ds.limit_context, Some(1_000_000));
    assert_eq!(ds.limit_output, Some(64_000));

    let kimi = lookup_builtin_fallback_model_info("kimi-k2-0711-preview").expect("kimi k2");
    assert_eq!(kimi.limit_context, Some(256_000));
}

#[test]
fn ai_connection_tested_preserves_browser_console_and_settings_autofill_syncs_toml() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(tmp.path().to_path_buf()));

    // Pre-populate Browser Console state that previously got wiped by AiConnectionTested!
    app.browser_console.pre_request_js = "return { 'X-Keep': 'alive' };".to_owned();
    app.browser_console.pre_request_enabled = true;
    app.browser_console.tunnel_running = true;

    app.ai.settings_draft.test_request_id = 42;
    app.backend.push_backend_event(BackendEvent::AiConnectionTested {
        request_id: 42,
        result: Ok((vec!["gpt-5.4".to_owned(), "claude-sonnet-4-5".to_owned()], 85)),
    });
    app.poll_backend();

    assert_eq!(
        app.browser_console.pre_request_js, "return { 'X-Keep': 'alive' };",
        "AiConnectionTested must NEVER wipe Browser Console pre-request script"
    );
    assert!(app.browser_console.pre_request_enabled);
    assert!(app.browser_console.tunnel_running);
    assert_eq!(app.ai.models.len(), 2);

    // Open Settings -> AI and inject recognized model metadata, then click "自动填入下方参数".
    app.open_settings_tab(SettingsSection::Ai);
    app.ai.model_info = Some(AiModelInfo {
        provider: "Anthropic".to_owned(),
        id: "claude-sonnet-4-5".to_owned(),
        name: "Claude Sonnet 4.5".to_owned(),
        reasoning: true,
        reasoning_options: vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()],
        temperature: false,
        tool_call: true,
        limit_context: Some(200_000),
        limit_output: Some(64_000),
        cost_input: Some(3.0),
        cost_output: Some(15.0),
        modalities_input: vec!["text".to_owned(), "image".to_owned()],
        modalities_output: vec!["text".to_owned()],
    });
    let mut h = test_harness(app);
    h.frame();

    assert!(
        h.find(Role::Button, "自动填入识别到的模型参数").is_some(),
        "Settings AI model card must expose one-click autofill button"
    );
    h.click(Role::Button, "自动填入识别到的模型参数");
    h.frame();

    assert_eq!(h.app.global_dir.config.ai_context_window, 200_000);
    assert_eq!(h.app.global_dir.config.ai_max_tokens, 64_000);
    assert_eq!(h.app.global_dir.config.ai_reasoning_effort, "medium");

    // And "恢复自动 (0)" restores context_window & max_tokens back to 0 cleanly.
    assert!(
        h.find(Role::Button, "恢复模型参数为自动识别").is_some(),
        "Settings AI model card should show reset-to-auto button when explicit limits are set"
    );
    h.click(Role::Button, "恢复模型参数为自动识别");
    h.frame();
    assert_eq!(h.app.global_dir.config.ai_context_window, 0);
    assert_eq!(h.app.global_dir.config.ai_max_tokens, 0);
}

#[test]
fn ai_compaction_renders_inline_tool_style_without_dismiss_button_and_records_in_loop_step() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(tmp.path().to_path_buf()));
    app.ai_panel_visible = true;
    app.ai.messages.push(AiChatMessage {
        id: 1,
        role: AiRole::User,
        content: "检查代理请求头".to_owned(),
        reasoning: String::new(),
        thinking_secs: None,
        reasoning_expanded: false,
        context_label: None,
        wire_content: "检查代理请求头".to_owned(),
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
        id: 2,
        role: AiRole::Assistant,
        content: "已排查完成".to_owned(),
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
    app.ai.next_msg_id = 2;

    // 1) Live compacting state renders muted tool-like animation row with no close button.
    app.ai.compacting = true;
    app.ai.compacting_tokens_before = 84_200;
    app.ai.compacting_msg_count = 14;
    app.ai.compact_request_id = 9;
    let session_gen = app.ai.session_gen;

    let mut h = test_harness(app);
    h.frame();
    assert!(
        h.find(Role::Button, "关闭压缩提示").is_none(),
        "Compaction UI must NOT render an intrusive dismiss close button"
    );

    // 2) Delivering AiContextCompacted inserts an inline Pi-style AiRole::Compact checkpoint
    //    with exact before/after token counts and no dismissible notice bar.
    h.app
        .backend
        .push_backend_event(BackendEvent::AiContextCompacted {
            request_id: 9,
            session_gen,
            auto: true,
            compacted_count: 14,
            keep_tail: 0,
            tokens_before: 84_200,
            result: Ok("## 目标\n排查代理请求头\n## 进展\n- 已完成验证".to_owned()),
        });
    h.app.poll_backend();
    h.frame();

    assert!(!h.app.ai.compacting);
    assert!(h.app.ai.compact_notice.is_none());
    assert!(h.find(Role::Button, "关闭压缩提示").is_none());

    let compact_msg = h
        .app
        .ai
        .messages
        .iter()
        .find(|m| m.role == AiRole::Compact)
        .expect("compact checkpoint inserted");
    assert_eq!(compact_msg.compact_tokens_before, 84_200);
    assert!(compact_msg.compact_tokens_after > 0);
    assert!(compact_msg.compact_auto);
    assert!(!compact_msg.compact_expanded);

    // Clicking the inline toggle expands the structured summary.
    assert!(
        h.find(Role::Button, "切换上下文摘要").is_some(),
        "Inline Pi-style compaction disclosure toggle must be rendered"
    );
    h.click(Role::Button, "切换上下文摘要");
    h.frame();
    assert!(
        h.app
            .ai
            .messages
            .iter()
            .find(|m| m.role == AiRole::Compact)
            .unwrap()
            .compact_expanded
    );

    // 3) Mid-loop compaction records a native `compact_context` tool call step on the assistant turn.
    h.app.ai.request_id = 77;
    h.app.ai.messages.push(AiChatMessage {
        id: 10,
        role: AiRole::Assistant,
        content: String::new(),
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
    h.app
        .backend
        .push_backend_event(BackendEvent::AiChatInLoopCompacted {
            request_id: 77,
            tokens_before: 92_000,
            tokens_after: 4_000,
            freed_tokens: 88_000,
            compacted_messages: 12,
        });
    h.app.poll_backend();
    let last_asst = h.app.ai.messages.last().expect("assistant turn");
    assert!(
        last_asst
            .tool_calls
            .iter()
            .any(|tc| tc.name == "compact_context" && tc.summary.contains("92K")),
        "Mid-loop compaction must appear as a compact_context tool step: {:?}",
        last_asst.tool_calls
    );
}

#[test]
fn ai_btw_slash_command_opens_modal_while_busy_without_polluting_chat_history() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(tmp.path().to_path_buf()));
    app.ai_panel_visible = true;
    app.ai.messages.push(AiChatMessage {
        id: 1,
        role: AiRole::User,
        content: "帮我重构插件引擎".to_owned(),
        reasoning: String::new(),
        thinking_secs: None,
        reasoning_expanded: false,
        context_label: None,
        wire_content: "帮我重构插件引擎".to_owned(),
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
    app.ai.next_msg_id = 1;
    // Main agent is actively streaming — `/btw` must STILL open immediately instead of queueing!
    app.ai.sending = true;
    app.ai.input = "/btw 刚刚提到的默认端口是多少？".to_owned();
    app.send_ai_message();

    assert!(app.ai.btw.open);
    assert_eq!(app.ai.btw.question, "刚刚提到的默认端口是多少？");
    assert_eq!(
        app.ai.messages.len(),
        1,
        "/btw must NEVER append to main conversation history"
    );
    assert!(app.ai.queued_prompts.is_empty());

    let btw_req_id = app.ai.btw.request_id;
    let mut h = test_harness(app);
    h.frame();

    // Stream answer into the floating modal.
    h.app.backend.push_backend_event(BackendEvent::AiBtwDelta {
        request_id: btw_req_id,
        text_delta: "主代理默认端口是 `8080`，Browser Tunnel 默认端口是 `8081`。".to_owned(),
        reasoning_delta: String::new(),
    });
    h.app.backend.push_backend_event(BackendEvent::AiBtwFinished {
        request_id: btw_req_id,
        cancelled: false,
        result: Ok(()),
    });
    h.app.poll_backend();
    h.frame();

    assert!(!h.app.ai.btw.loading);
    assert!(h.app.ai.btw.answer.contains("8080"));
    assert!(
        h.find(Role::Button, "复制临时提问回答").is_some(),
        "Modal must show Copy Answer button once streamed"
    );
    assert!(
        h.find(Role::Button, "关闭临时提问弹窗").is_some(),
        "Modal must show Close button"
    );

    h.click(Role::Button, "关闭临时提问弹窗");
    h.frame();
    assert!(!h.app.ai.btw.open);
    assert_eq!(
        h.app.ai.messages.len(),
        1,
        "Closing /btw modal must leave main conversation history untouched"
    );
}

#[test]
fn ai_infinite_retry_backoff_schedule_and_live_retry_banner_ui() {
    use floatsuite_app::backend::ai_retry_backoff_secs;

    // 1) Exact backoff ladder: 1s, 3s, 5s, 10s, 15s, 30s, 1m, 2m, 3m, 3m, 3m, 3m, 3m...
    let ladder: Vec<u64> = (1..=13).map(ai_retry_backoff_secs).collect();
    assert_eq!(
        ladder,
        vec![1, 3, 5, 10, 15, 30, 60, 120, 180, 180, 180, 180, 180]
    );

    // 2) Live retry banner surfaces exact error + countdown + "立即重试" button, and clears on delta.
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut app = FloatSuiteApp::new_headless_for_test(Some(tmp.path().to_path_buf()));
    app.ai_panel_visible = true;
    app.ai.sending = true;
    app.ai.request_id = 88;
    app.ai.messages.push(AiChatMessage {
        id: 1,
        role: AiRole::Assistant,
        content: "我先查看当前插件状态。".to_owned(),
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
    app.backend.push_backend_event(BackendEvent::AiChatRetrying {
        request_id: 88,
        attempt: 7,
        delay_secs: 60,
        error: "Command Code: the reply ended before it was complete".to_owned(),
    });
    app.poll_backend();

    let mut h = test_harness(app);
    h.frame();
    assert!(h.app.ai.retry_notice.is_some());
    assert!(
        h.find(Role::Button, "跳过倒计时立即重试").is_some(),
        "Retry banner must expose immediate retry button while counting down"
    );

    // Next delta clears the retry banner automatically.
    h.app.backend.push_backend_event(BackendEvent::AiChatDelta {
        request_id: 88,
        content: "已恢复继续执行。".to_owned(),
        reasoning: String::new(),
        tool_est_tokens: 0.0,
    });
    h.app.poll_backend();
    h.frame();
    assert!(h.app.ai.retry_notice.is_none());
}
