//! High-resolution (2x Retina, 2880×1800) README screenshot generator.
//!
//! Run manually with:
//! ```bash
//! FLOATSUITE_CAPTURE_DIR="$PWD/assets/screenshots" \
//! FLOATSUITE_CJK_FONT_DIR="/path/to/noto-cjk-fonts" \
//!   cargo test -p floatsuite-app --test readme_screenshots capture_readme_screenshots -- --ignored --nocapture
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cpui::FontSpec;
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::state::{AiChatMessage, AiRole, AiToolCallStep};
use floatsuite_app::{
    BrowserConsoleEditorTab, BrowserConsoleEntry, BrowserConsoleLayoutMode,
    BrowserConsoleOutputTab, BrowserConsoleSource, FileTabState, FloatSuiteApp, PayloadViewMode,
    RepeaterHistoryItem, RepeaterSendMode, ThemeMode, build_theme,
};
use floatsuite_core::browser_cdp::{CdpHttpTransport, CdpTarget};
use floatsuite_core::builtin_plugins::{builtin_plugins, extract_builtin_plugin};
use floatsuite_core::http_wire::RawHttpResponse;
use floatsuite_core::storage::NewHistoryEntry;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ColorType, ImageEncoder};

fn build_readme_fonts() -> cpui::FontSet {
    let mut fonts = cpui_test::fonts();
    if let Ok(dir) = std::env::var("FLOATSUITE_CJK_FONT_DIR") {
        let dir = PathBuf::from(dir);
        let regular = dir.join("NotoSansCJKsc-Regular.otf");
        let medium = dir.join("NotoSansCJKsc-Medium.otf");
        if regular.is_file() {
            fonts.ui.push(FontSpec::Path(regular.clone()));
            fonts.mono.push(FontSpec::Path(regular));
        }
        if medium.is_file() {
            fonts.ui.push(FontSpec::Path(medium));
        }
    }
    fonts
}

fn save_retina_png(h: &Harness<FloatSuiteApp>, path: &Path) {
    let snap = h.snapshot();
    let mut rgba = Vec::with_capacity(snap.pixels.len() * 4);
    for &p in &snap.pixels {
        rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, 0xFF]);
    }
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive);
    encoder
        .write_image(&rgba, snap.width, snap.height, ColorType::Rgba8.into())
        .expect("encode PNG");
    fs::write(path, &out).expect("write PNG screenshot");
    eprintln!(
        "saved {} ({}x{}, {:.1} KB)",
        path.display(),
        snap.width,
        snap.height,
        out.len() as f64 / 1024.0
    );
}

fn pump_until(
    h: &mut Harness<FloatSuiteApp>,
    timeout: Duration,
    mut pred: impl FnMut(&FloatSuiteApp) -> bool,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        h.app.poll_backend();
        h.frame();
        if pred(&h.app) {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn setup_demo_workspace(root: &Path) -> PathBuf {
    let ws = root.join("acme-audit");
    let requests_dir = ws.join(".floatsuite").join("requests");
    let plugins_dir = ws.join(".floatsuite").join("plugins");
    fs::create_dir_all(&requests_dir).expect("create requests dir");
    fs::create_dir_all(&plugins_dir).expect("create plugins dir");

    for spec in builtin_plugins() {
        let dest = plugins_dir.join(&spec.bundle_name);
        extract_builtin_plugin(spec, &dest, None).expect("extract builtin plugin");
    }

    fs::write(
        requests_dir.join("checkout.http"),
        concat!(
            "# @target https://app.acme.test:443\n",
            "# @auto-content-length true\n",
            "POST /v2/orders/checkout HTTP/1.1\n",
            "Host: app.acme.test\n",
            "Origin: https://app.acme.test\n",
            "Content-Type: application/json\n",
            "X-Client-Version: 4.18.0\n",
            "X-Trace-Id: trc_8f42b1c9d03e\n",
            "\n",
            "{\n",
            "  \"cart_id\": \"cart_90421\",\n",
            "  \"coupon\": \"SPRING20\",\n",
            "  \"currency\": \"USD\",\n",
            "  \"items\": [\n",
            "    { \"sku\": \"FS-PRO-ANNUAL\", \"qty\": 1, \"price\": 19900 }\n",
            "  ]\n",
            "}\n"
        ),
    )
    .expect("write checkout.http");

    fs::write(
        requests_dir.join("login.http"),
        concat!(
            "# @target https://api.acme.test:443\n",
            "# @auto-content-length true\n",
            "POST /v2/auth/login HTTP/1.1\n",
            "Host: api.acme.test\n",
            "Content-Type: application/json\n",
            "\n",
            "{\"email\":\"alice@acme.test\",\"otp\":\"492018\"}\n"
        ),
    )
    .expect("write login.http");

    fs::write(
        ws.join("notes.md"),
        "# ACME API Audit\n\n- Verify dynamic `X-Signature` header via Browser Tunnel\n- Check coupon replay on `/v2/orders/checkout`\n",
    )
    .expect("write notes.md");
    fs::write(
        ws.join("tunnel_test.py"),
        "import requests\n\nproxies = {\"https\": \"http://127.0.0.1:8081\"}\nr = requests.get(\"https://api.acme.test/v2/users/me\", proxies=proxies, verify=False)\nprint(r.status_code, r.json())\n",
    )
    .expect("write tunnel_test.py");

    ws
}

struct DemoFlow<'a> {
    method: &'a str,
    host: &'a str,
    full_path: &'a str,
    status: u16,
    mime: &'a str,
    ms: u64,
    req_body: &'a str,
    resp_body: &'a str,
}

fn populate_demo_history(h: &mut Harness<FloatSuiteApp>) {
    let store = h.app.backend.history_store().expect("history store");
    let entries = [
        DemoFlow {
            method: "GET",
            host: "app.acme.test",
            full_path: "/dashboard",
            status: 200,
            mime: "text/html",
            ms: 28,
            req_body: "",
            resp_body: "<!doctype html><html><head><title>ACME Console</title></head><body><div id=\"app\"></div></body></html>",
        },
        DemoFlow {
            method: "GET",
            host: "app.acme.test",
            full_path: "/assets/chunk-auth.7e4a9c.js",
            status: 200,
            mime: "application/javascript",
            ms: 19,
            req_body: "",
            resp_body: "export async function signPayload(p){const n=Date.now();return {sig:await window.__acmeSign(p,n),nonce:n};}",
        },
        DemoFlow {
            method: "POST",
            host: "api.acme.test",
            full_path: "/v2/auth/login",
            status: 200,
            mime: "application/json",
            ms: 46,
            req_body: r#"{"email":"alice@acme.test","otp":"492018","device":"web-chrome"}"#,
            resp_body: r#"{"ok":true,"user":{"id":1042,"name":"Alice Chen","role":"security_analyst"},"session":{"expires_in":3600,"mfa_verified":true}}"#,
        },
        DemoFlow {
            method: "GET",
            host: "api.acme.test",
            full_path: "/v2/users/me?include=permissions",
            status: 200,
            mime: "application/json",
            ms: 21,
            req_body: "",
            resp_body: r#"{"id":1042,"email":"alice@acme.test","org":"ACME Corp","scopes":["orders:read","orders:write","billing:view"]}"#,
        },
        DemoFlow {
            method: "POST",
            host: "api.acme.test",
            full_path: "/v2/orders/checkout",
            status: 200,
            mime: "application/json",
            ms: 64,
            req_body: r#"{"cart_id":"cart_90421","coupon":"SPRING20","currency":"USD","items":[{"sku":"FS-PRO-ANNUAL","qty":1,"price":19900}]}"#,
            resp_body: r#"{"order_id":"ord_20261230_8841","status":"confirmed","subtotal":19900,"discount":3980,"total":15920,"signature_verified":true,"trace_id":"trc_8f42b1c9d03e"}"#,
        },
        DemoFlow {
            method: "GET",
            host: "api.acme.test",
            full_path: "/v2/orders/ord_20261230_8841",
            status: 200,
            mime: "application/json",
            ms: 17,
            req_body: "",
            resp_body: r#"{"order_id":"ord_20261230_8841","state":"paid","items":1,"total":15920}"#,
        },
        DemoFlow {
            method: "GET",
            host: "api.acme.test",
            full_path: "/v2/sso/redirect?next=%2Fbilling",
            status: 302,
            mime: "text/html",
            ms: 12,
            req_body: "",
            resp_body: "<html>Redirecting to https://sso.acme.test/authorize...</html>",
        },
        DemoFlow {
            method: "POST",
            host: "api.acme.test",
            full_path: "/v2/tokens/refresh",
            status: 200,
            mime: "application/json",
            ms: 31,
            req_body: r#"{"grant_type":"refresh_token"}"#,
            resp_body: r#"{"ok":true,"token_type":"Bearer","expires_in":3600}"#,
        },
        DemoFlow {
            method: "DELETE",
            host: "api.acme.test",
            full_path: "/v2/sessions/99",
            status: 403,
            mime: "application/json",
            ms: 24,
            req_body: "",
            resp_body: r#"{"error":"forbidden","message":"Missing X-Signature header or expired nonce"}"#,
        },
        DemoFlow {
            method: "POST",
            host: "api.acme.test",
            full_path: "/v2/billing/webhook",
            status: 500,
            mime: "application/json",
            ms: 142,
            req_body: r#"{"event":"invoice.paid","id":"evt_4910"}"#,
            resp_body: r#"{"error":"upstream_timeout","retryable":true}"#,
        },
    ];

    for (i, flow) in entries.iter().enumerate() {
        let DemoFlow {
            method,
            host,
            full_path,
            status,
            mime,
            ms,
            req_body: req_b,
            resp_body: resp_b,
        } = *flow;
        let (path, query) = match full_path.split_once('?') {
            Some((p, q)) => (p, q),
            None => (full_path, ""),
        };
        let req_raw = if req_b.is_empty() {
            format!(
                "{method} {full_path} HTTP/1.1\r\nHost: {host}\r\nAccept: application/json\r\nOrigin: https://app.acme.test\r\nCookie: sid=live_9f4a8c10; csrf=7b2e19\r\nUser-Agent: Mozilla/5.0 Chrome/134.0.0.0\r\n\r\n"
            )
        } else {
            format!(
                "{method} {full_path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: {mime}\r\nOrigin: https://app.acme.test\r\nX-Signature: v2.a94f0c2e8b11d7039a5f42\r\nX-Nonce: 1767141920418\r\nCookie: sid=live_9f4a8c10; csrf=7b2e19\r\nContent-Length: {}\r\n\r\n{req_b}",
                req_b.len()
            )
        };
        let reason = match status {
            200 => "OK",
            302 => "Found",
            403 => "Forbidden",
            500 => "Internal Server Error",
            _ => "OK",
        };
        let resp_raw = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {mime}; charset=utf-8\r\nX-Request-Id: req_{:04x}\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n{resp_b}",
            0x8840 + i,
            resp_b.len()
        );
        store
            .insert(NewHistoryEntry {
                timestamp_ms: 1_767_141_900_000 + (i as i64) * 3_500,
                scheme: "https".to_owned(),
                host: host.to_owned(),
                port: 443,
                method: method.to_owned(),
                path: path.to_owned(),
                query: query.to_owned(),
                status_code: status,
                mime_type: mime.to_owned(),
                duration_ms: ms,
                tls: true,
                edited: false,
                truncated: false,
                tags: Vec::new(),
                note: String::new(),
                request_raw: req_raw.into_bytes(),
                response_raw: resp_raw.into_bytes(),
                response_content_encoding: None,
            })
            .expect("insert demo history");
    }

    h.app.refresh_history_query();
    h.app.backend.refresh_history_count();
    pump_until(h, Duration::from_secs(5), |app| app.history.rows.len() == 10);
}

fn populate_demo_ai_panel(h: &mut Harness<FloatSuiteApp>) {
    h.app.ai_panel_visible = true;
    h.app.ai_panel_width = 336.0;
    h.app.global_dir.config.ai_api_key = "sk-demo-floatsuite".to_owned();
    h.app.global_dir.config.ai_model = "claude-sonnet-4".to_owned();
    h.app.global_dir.config.ai_context_window = 200_000;
    if let Some(ws) = h.app.workspace.as_mut() {
        ws.config.ai_api_key = "sk-demo-floatsuite".to_owned();
        ws.config.ai_model = "claude-sonnet-4".to_owned();
        ws.config.ai_context_window = 200_000;
    }
    h.app.ai.last_usage_tokens = Some(18_400);
    h.app.ai.last_usage_msg_count = 2;
    h.app.ai.last_prompt_tokens = Some(16_200);
    h.app.ai.last_cached_tokens = Some(13_900);
    h.app.ai.session_prompt_tokens = 16_200;
    h.app.ai.session_cached_tokens = 13_900;
    h.app.ai.messages = vec![
        AiChatMessage {
            id: 1,
            role: AiRole::User,
            content: "分析一下 POST /v2/orders/checkout 的签名校验，并告诉我怎么用 Browser Tunnel 直接重放。".to_owned(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: Some("POST api.acme.test/v2/orders/checkout · 200".to_owned()),
            wire_content: String::new(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_expanded: false,
            created_at: None,
        },
        AiChatMessage {
            id: 2,
            role: AiRole::Assistant,
            content: concat!(
                "已定位到前端签名入口，该接口同时校验 `X-Signature` 与 `X-Nonce`：\n\n",
                "1. **签名来源**：`/assets/chunk-auth.7e4a9c.js` 中的 `window.__acmeSign(payload, nonce)` 会基于页面运行时状态计算 HMAC 摘要。\n",
                "2. **零侵入重放方案**：无需逆向或注入页面，直接在 `console.browser` 开启 **Browser Tunnel (`127.0.0.1:8081`)**，外部脚本走隧道发包即可自动复用浏览器登录态与签名上下文：\n\n",
                "```bash\n",
                "curl -k -x http://127.0.0.1:8081 \\\n",
                "  -H \"Content-Type: application/json\" \\\n",
                "  -d '{\"cart_id\":\"cart_90421\",\"coupon\":\"SPRING20\"}' \\\n",
                "  https://api.acme.test/v2/orders/checkout\n",
                "```\n\n",
                "如需在 **Repeater** 中手动修改金额与优惠券测试，可将发送方式切换为 **浏览器 · XHR**。"
            )
            .to_owned(),
            reasoning: "检索 history.flow 中的 checkout 请求与前端 JS 资产，定位 window.__acmeSign 签名函数并确认同源上下文。".to_owned(),
            thinking_secs: Some(1.8),
            reasoning_expanded: false,
            context_label: None,
            wire_content: String::new(),
            images: Vec::new(),
            tool_calls: vec![
                AiToolCallStep {
                    id: "tc_1".to_owned(),
                    name: "query_history".to_owned(),
                    summary: "检索 /v2/orders/checkout 与 chunk-auth.js".to_owned(),
                    output_preview: "命中 2 条记录 (200 OK)".to_owned(),
                    output_detail: String::new(),
                    ok: true,
                    done: true,
                },
                AiToolCallStep {
                    id: "tc_2".to_owned(),
                    name: "browser_console_eval".to_owned(),
                    summary: "检查 typeof window.__acmeSign".to_owned(),
                    output_preview: "\"function\"".to_owned(),
                    output_detail: String::new(),
                    ok: true,
                    done: true,
                },
            ],
            interrupted: false,
            compacted_count: 0,
            compact_expanded: false,
            created_at: None,
        },
    ];
}

fn populate_demo_browser_console(h: &mut Harness<FloatSuiteApp>) {
    let bc = &mut h.app.browser_console;
    bc.connected = true;
    bc.engine_label = "Chrome 134 (CDP)".to_owned();
    bc.browser_product = "Chrome/134.0.6998.89".to_owned();
    bc.cdp_http_url = "http://127.0.0.1:9222".to_owned();
    bc.targets = vec![
        CdpTarget {
            id: "tgt_dashboard".to_owned(),
            title: "ACME Console — Dashboard".to_owned(),
            url: "https://app.acme.test/dashboard".to_owned(),
            target_type: "page".to_owned(),
            ws_debugger_url: "ws://127.0.0.1:9222/devtools/page/tgt_dashboard".to_owned(),
        },
        CdpTarget {
            id: "tgt_billing".to_owned(),
            title: "Billing & Invoices — ACME".to_owned(),
            url: "https://app.acme.test/billing".to_owned(),
            target_type: "page".to_owned(),
            ws_debugger_url: "ws://127.0.0.1:9222/devtools/page/tgt_billing".to_owned(),
        },
    ];
    bc.selected_target_id = Some("tgt_dashboard".to_owned());
    bc.nav_url_input = "https://app.acme.test/dashboard".to_owned();
    bc.tunnel_running = true;
    bc.tunnel_bound_addr = Some("127.0.0.1:8081".to_owned());
    bc.tunnel_transport = CdpHttpTransport::Xhr;
    bc.tunnel_header_trigger = true;
    bc.tunnel_use_pre_request = true;
    bc.tunnel_request_count = 14;
    bc.pre_request_enabled = true;

    bc.layout_mode = BrowserConsoleLayoutMode::Split;
    bc.editor_tab = BrowserConsoleEditorTab::Script;
    bc.output_tab = BrowserConsoleOutputTab::Output;
    bc.split_ratio = 0.48;

    let script = concat!(
        "// Out-of-Band CDP: 直接在已登录页面上下文调用前端签名并发送请求\n",
        "const payload = {\n",
        "  cart_id: 'cart_90421',\n",
        "  coupon: 'SPRING20',\n",
        "  currency: 'USD',\n",
        "};\n",
        "\n",
        "const nonce = Date.now();\n",
        "const sig = await window.__acmeSign(payload, nonce);\n",
        "\n",
        "const res = await fetch('https://api.acme.test/v2/orders/checkout', {\n",
        "  method: 'POST',\n",
        "  credentials: 'include',\n",
        "  headers: {\n",
        "    'Content-Type': 'application/json',\n",
        "    'X-Signature': sig,\n",
        "    'X-Nonce': String(nonce),\n",
        "  },\n",
        "  body: JSON.stringify(payload),\n",
        "});\n",
        "\n",
        "return {\n",
        "  status: res.status,\n",
        "  signature: sig,\n",
        "  data: await res.json(),\n",
        "};\n"
    );
    bc.js_input = script.to_owned();
    bc.script_editor = FileTabState::new(PathBuf::from("console.js"), script.to_owned(), None, false);

    let result_json = serde_json::json!({
        "status": 200,
        "signature": "v2.a94f0c2e8b11d7039a5f42",
        "data": {
            "order_id": "ord_20261230_8841",
            "status": "confirmed",
            "subtotal": 19900,
            "discount": 3980,
            "total": 15920,
            "signature_verified": true,
            "trace_id": "trc_8f42b1c9d03e"
        }
    });

    bc.entries = vec![
        BrowserConsoleEntry {
            id: 1,
            timestamp_ms: 1_767_141_910_000,
            source: BrowserConsoleSource::Tunnel,
            source_label: "隧道 · XHR".to_owned(),
            target_title: "ACME Console — Dashboard".to_owned(),
            code_or_summary: "GET https://api.acme.test/v2/users/me?include=permissions".to_owned(),
            result_text: r#"{"id":1042,"email":"alice@acme.test","org":"ACME Corp","scopes":["orders:read","orders:write"]}"#.to_owned(),
            value_type: "object".to_owned(),
            console_logs: Vec::new(),
            dialogs: Vec::new(),
            ok: true,
            elapsed_ms: 21,
            detail_text: None,
            replay_js: None,
            jump_target: None,
        },
        BrowserConsoleEntry {
            id: 2,
            timestamp_ms: 1_767_141_918_000,
            source: BrowserConsoleSource::Repeater,
            source_label: "Repeater · XHR".to_owned(),
            target_title: "ACME Console — Dashboard".to_owned(),
            code_or_summary: "POST https://api.acme.test/v2/orders/checkout".to_owned(),
            result_text: serde_json::to_string_pretty(&result_json).unwrap(),
            value_type: "object".to_owned(),
            console_logs: vec!["[info] __acmeSign computed v2.a94f0c2e8b11d7039a5f42".to_owned()],
            dialogs: Vec::new(),
            ok: true,
            elapsed_ms: 48,
            detail_text: Some(
                "POST https://api.acme.test/v2/orders/checkout  →  200 OK (48 ms)\nTransport: XMLHttpRequest (withCredentials: true)\nTarget: ACME Console — Dashboard (https://app.acme.test/dashboard)".to_owned(),
            ),
            replay_js: None,
            jump_target: None,
        },
    ];
    bc.next_entry_id = 3;
    bc.entries_rev = 2;
    bc.selected_entry_id = Some(2);
    bc.expanded_json_paths.insert("2:$".to_owned());
    bc.expanded_json_paths.insert("2:$.data".to_owned());
}

fn populate_demo_repeater(h: &mut Harness<FloatSuiteApp>, ws: &Path) {
    let checkout_path = ws.join(".floatsuite").join("requests").join("checkout.http");
    h.app.open_repeater_file(checkout_path);
    let rep_id = *h.app.repeaters.keys().next().expect("repeater id");
    if let Some(rep) = h.app.repeaters.get_mut(&rep_id) {
        rep.send_mode = RepeaterSendMode::BrowserConsoleXhr;
        rep.view_mode = PayloadViewMode::Pretty;
        for (status, ms, body) in [
            (
                403,
                19,
                r#"{"error":"invalid_signature","hint":"send via Browser XHR or enable pre-sign hook"}"#,
            ),
            (
                200,
                52,
                r#"{"order_id":"ord_20261230_8840","status":"confirmed","subtotal":19900,"discount":0,"total":19900,"signature_verified":true}"#,
            ),
            (
                200,
                44,
                r#"{"order_id":"ord_20261230_8841","status":"confirmed","subtotal":19900,"discount":3980,"total":15920,"signature_verified":true,"coupon_applied":"SPRING20","trace_id":"trc_8f42b1c9d03e"}"#,
            ),
        ] {
            rep.history.push(RepeaterHistoryItem {
                status_code: status,
                duration_ms: ms,
                response_len: body.len(),
                raw_response: Some(RawHttpResponse {
                    raw_head: format!(
                        "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nX-Via: FloatSuite-Browser-XHR\r\nX-Request-Id: req_8841\r\nCache-Control: no-store",
                        if status == 200 { "OK" } else { "Forbidden" }
                    )
                    .into_bytes(),
                    body: body.as_bytes().to_vec(),
                    status_code: status,
                    reason: if status == 200 { "OK" } else { "Forbidden" }.to_owned(),
                    content_type: Some("application/json; charset=utf-8".to_owned()),
                    content_encoding: None,
                    is_chunked: false,
                    keep_alive: true,
                    is_upgrade_101: false,
                    truncated: false,
                }),
                error: None,
            });
        }
        rep.history_index = Some(2);
        rep.sync_response_view();
    }
}

fn build_harness(ws: &Path, mode: ThemeMode) -> Harness<FloatSuiteApp> {
    let mut app = FloatSuiteApp::new_headless_for_test(Some(ws.to_path_buf()));
    app.theme_mode = mode;
    app.sidebar_width = 224.0;
    app.history.table_column_widths = vec![40.0, 148.0, 64.0, 252.0, 56.0, 62.0, 128.0, 62.0, 96.0];
    let mut h = Harness::with(
        Setup::new()
            .size(1560, 940)
            .scale(2.0)
            .fonts(build_readme_fonts())
            .theme(build_theme(mode)),
        app,
    );
    h.app.trust_current_workspace();
    h.app.proxy.running = true;
    h.app.proxy.bound_addr = Some("127.0.0.1:8080".to_owned());
    populate_demo_history(&mut h);
    populate_demo_browser_console(&mut h);
    populate_demo_repeater(&mut h, ws);
    populate_demo_ai_panel(&mut h);
    pump_until(&mut h, Duration::from_secs(6), |app| {
        app.plugins.list.len() >= 4
            && app
                .plugins
                .list
                .iter()
                .all(|p| matches!(p.status, floatsuite_plugin::PluginStatus::Loaded))
    });
    h
}

#[test]
#[ignore]
fn capture_readme_screenshots() {
    let out_dir = PathBuf::from(
        std::env::var("FLOATSUITE_CAPTURE_DIR").expect("FLOATSUITE_CAPTURE_DIR env var"),
    );
    fs::create_dir_all(&out_dir).expect("create capture dir");

    // 1) Hero Light (History + AI Agent panel + Active Proxy & Tunnel badges)
    {
        let root = tempfile::tempdir().expect("tempdir");
        let ws = setup_demo_workspace(root.path());
        let mut h = build_harness(&ws, ThemeMode::Light);
        h.app.open_browser_console_tab();
        h.app.open_history_tab();
        h.frame();
        h.click(Role::Label, "/v2/orders/checkout");
        pump_until(&mut h, Duration::from_secs(5), |app| {
            app.history.selected_detail.is_some()
        });
        h.app.history.resp_view = PayloadViewMode::Pretty;
        h.app.history.split_size = 320.0;
        h.frame();
        save_retina_png(&h, &out_dir.join("hero-light.png"));

        // 3) Browser Console & Browser Tunnel (Light, wide view without AI panel)
        h.app.ai_panel_visible = false;
        h.app.open_browser_console_tab();
        h.frame();
        save_retina_png(&h, &out_dir.join("browser-console.png"));

        // 4) Repeater with Browser XHR transport (Light)
        h.app.open_repeater_file(ws.join(".floatsuite").join("requests").join("checkout.http"));
        h.frame();
        save_retina_png(&h, &out_dir.join("repeater-browser.png"));

        // 5) Built-in QuickJS-NG Plugin UI (codec.plugin rendered live with decoded output)
        let codec_bundle = ws
            .join(".floatsuite")
            .join("plugins")
            .join("codec.plugin");
        h.app.open_plugin_bundle_tab(codec_bundle);
        pump_until(&mut h, Duration::from_secs(6), |app| {
            app.plugin_pages
                .get("codec")
                .is_some_and(|st| st.page.is_some() && st.error.is_none())
        });
        // Decode a realistic Base64 JSON token payload live in codec.plugin
        if h.find(Role::RadioButton, "解码").is_some() {
            h.click(Role::RadioButton, "解码");
            pump_until(&mut h, Duration::from_secs(3), |app| {
                app.plugin_pages
                    .get("codec")
                    .and_then(|st| st.values.get("mode"))
                    .and_then(|v| v.as_str())
                    == Some("decode")
            });
        }
        let sample_b64 = "eyJ1c2VyIjoiYWxpY2VAYWNtZS50ZXN0Iiwicm9sZSI6InNlY3VyaXR5X2FuYWx5c3QiLCJzY29wZXMiOlsib3JkZXJzOnJlYWQiLCJvcmRlcnM6d3JpdGUiXX0=";
        if let Some(el) = h
            .all(Role::MultilineTextInput)
            .into_iter()
            .chain(h.all(Role::TextInput))
            .next()
        {
            h.click_at(el.center());
            h.type_text(sample_b64);
            h.frame();
        }
        if h.find(Role::Button, "解码").is_some() {
            h.click(Role::Button, "解码");
        } else if h.find(Role::Button, "编码").is_some() {
            h.click(Role::Button, "编码");
        }
        pump_until(&mut h, Duration::from_secs(4), |app| {
            app.plugin_pages
                .get("codec")
                .is_some_and(|st| {
                    st.page.as_ref().is_some_and(|p| format!("{p:?}").contains("alice@acme.test"))
                })
        });
        h.frame();
        save_retina_png(&h, &out_dir.join("plugins-ui.png"));
    }

    // 2) Hero Dark (Exact mirror of Hero Light in Winc Dark theme)
    {
        let root = tempfile::tempdir().expect("tempdir");
        let ws = setup_demo_workspace(root.path());
        let mut h = build_harness(&ws, ThemeMode::Dark);
        h.app.open_browser_console_tab();
        h.app.open_history_tab();
        h.frame();
        h.click(Role::Label, "/v2/orders/checkout");
        pump_until(&mut h, Duration::from_secs(5), |app| {
            app.history.selected_detail.is_some()
        });
        h.app.history.resp_view = PayloadViewMode::Pretty;
        h.app.history.split_size = 320.0;
        h.frame();
        save_retina_png(&h, &out_dir.join("hero-dark.png"));
    }
}
