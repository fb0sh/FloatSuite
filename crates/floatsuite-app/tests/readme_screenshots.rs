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
use std::process::Command;
use std::time::{Duration, Instant};

use cpui::FontSpec;
use cpui_test::{Harness, Role, Setup};
use floatsuite_app::state::{
    AiChatMessage, AiRole, AiToolCallStep, FuzzRunStatus, FuzzViewStage, SettingsSection,
};
use floatsuite_app::{
    BrowserConsoleEditorTab, BrowserConsoleEntry, BrowserConsoleLayoutMode,
    BrowserConsoleOutputTab, BrowserConsoleSource, FileTabState, FloatSuiteApp, FuzzerSendMode,
    PayloadViewMode, RepeaterHistoryItem, RepeaterMode, RepeaterSendMode, ThemeMode, build_theme,
};
use floatsuite_core::browser_cdp::{
    CdpCompletionItem, CdpCompletionKind, CdpHttpTransport, CdpTarget,
};
use floatsuite_core::builtin_plugins::{builtin_plugins, extract_builtin_plugin};
use floatsuite_core::fuzzer::{AttackMode, FuzzResultItem};
use floatsuite_core::http_wire::{RawHttpResponse, RequestBody, TargetEndpoint};
use floatsuite_core::storage::NewHistoryEntry;
use floatsuite_proxy::{InterceptDirection, InterceptedRequest};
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
        concat!(
            "\"\"\"Out-of-Band Browser Tunnel client example.\"\"\"\n",
            "import json\n",
            "import requests\n",
            "\n",
            "TUNNEL = {\"https\": \"http://127.0.0.1:8081\"}\n",
            "\n",
            "def fetch_profile() -> dict:\n",
            "    \"\"\"Relay request through the authenticated Chrome tab without page injection.\"\"\"\n",
            "    resp = requests.get(\n",
            "        \"https://api.acme.test/v2/users/me\",\n",
            "        params={\"include\": \"permissions\"},\n",
            "        proxies=TUNNEL,\n",
            "        verify=False,\n",
            "        timeout=10,\n",
            "    )\n",
            "    resp.raise_for_status()\n",
            "    return resp.json()\n",
            "\n",
            "if __name__ == \"__main__\":\n",
            "    print(json.dumps(fetch_profile(), indent=2, ensure_ascii=False))\n",
        ),
    )
    .expect("write tunnel_test.py");

    seed_plugin_demo_databases(&ws);

    ws
}

fn seed_plugin_demo_databases(ws: &Path) {
    let fp_db = ws
        .join(".floatsuite")
        .join("data")
        .join("framework-fingerprint")
        .join("sites.db");
    let map_db = ws
        .join(".floatsuite")
        .join("data")
        .join("js-backend-mapper")
        .join("mapper.db");
    fs::create_dir_all(fp_db.parent().unwrap()).expect("mkdir fp data");
    fs::create_dir_all(map_db.parent().unwrap()).expect("mkdir mapper data");

    let py = r#"
import json, sqlite3, sys

fp_path, map_path = sys.argv[1], sys.argv[2]
now = 1767141920000

# 1) Seed framework-fingerprint sites.db
c = sqlite3.connect(fp_path)
c.executescript("""
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS assets (asset_id TEXT PRIMARY KEY, host TEXT NOT NULL, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, requests INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS services (service_id TEXT PRIMARY KEY, asset_id TEXT NOT NULL, scheme TEXT NOT NULL, host TEXT NOT NULL, port INTEGER NOT NULL, base TEXT NOT NULL, open INTEGER NOT NULL DEFAULT -1, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS apps (app_id TEXT PRIMARY KEY, asset_id TEXT NOT NULL, service_id TEXT NOT NULL, scheme TEXT NOT NULL, host TEXT NOT NULL, port INTEGER NOT NULL, base TEXT NOT NULL, prefix TEXT NOT NULL DEFAULT '', first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, requests INTEGER NOT NULL DEFAULT 0, paths TEXT NOT NULL DEFAULT '[]', state TEXT NOT NULL DEFAULT 'unknown', has_java INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS fingerprints (app_id TEXT NOT NULL, tech_id TEXT NOT NULL, tech_name TEXT NOT NULL, status TEXT NOT NULL, confidence INTEGER NOT NULL, evidence TEXT NOT NULL DEFAULT '[]', hypotheses TEXT NOT NULL DEFAULT '{}', observations INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0, last_attempt_at INTEGER, updated_at INTEGER NOT NULL, PRIMARY KEY (app_id, tech_id));
CREATE TABLE IF NOT EXISTS evidence (id INTEGER PRIMARY KEY AUTOINCREMENT, app_id TEXT NOT NULL, tech_id TEXT NOT NULL, source TEXT NOT NULL, rule_id TEXT NOT NULL, detail TEXT NOT NULL, confidence INTEGER NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS checks (app_id TEXT NOT NULL, check_id TEXT NOT NULL, kind TEXT NOT NULL, status TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', attempts INTEGER NOT NULL DEFAULT 0, last_at INTEGER NOT NULL, PRIMARY KEY (app_id, check_id));
CREATE TABLE IF NOT EXISTS findings (id INTEGER PRIMARY KEY AUTOINCREMENT, app_id TEXT NOT NULL, poc_id TEXT NOT NULL, title TEXT NOT NULL, severity TEXT NOT NULL, detail TEXT NOT NULL, evidence TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS audit (id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, app_id TEXT NOT NULL, kind TEXT NOT NULL, method TEXT NOT NULL, path TEXT NOT NULL, status INTEGER NOT NULL DEFAULT 0, note TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS tasks_log (task_key TEXT PRIMARY KEY, kind TEXT NOT NULL, app_id TEXT NOT NULL, tech_id TEXT NOT NULL DEFAULT '', state TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, error TEXT);
CREATE TABLE IF NOT EXISTS app_params (app_id TEXT NOT NULL, name TEXT NOT NULL, seen_at INTEGER NOT NULL, PRIMARY KEY (app_id, name));
CREATE TABLE IF NOT EXISTS ai_reviews (app_id TEXT PRIMARY KEY, verdict TEXT NOT NULL, risk TEXT NOT NULL DEFAULT '', reason TEXT NOT NULL DEFAULT '', fix TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL);
""")

apps = [
    ("https://auth.acme.test:443/iauth", "auth.acme.test", 443, "https://auth.acme.test", "/iauth", 42, ["/iauth/login", "/iauth/token"], "confirmed", 1,
     [("shiro", "Apache Shiro", "confirmed", 96, ["Set-Cookie: rememberMe=deleteMe", "active rememberMe probe matched"]),
      ("cms:spring-boot", "spring-boot", "confirmed", 88, ["Whitelabel Error Page signature", "X-Application-Context header"])],
     ("高风险", "high", "确认运行 Apache Shiro 1.x + Spring Boot，检测到 rememberMe=deleteMe 响应头，建议核查密钥轮换与 Actuator 暴露。", "升级至 Shiro 2.x 并关闭外部 Actuator 端点")),
    ("https://api.acme.test:443/docs", "api.acme.test", 443, "https://api.acme.test", "/docs", 84, ["/docs", "/openapi.json"], "confirmed", 0,
     [("cms:Swagger UI", "Swagger UI", "confirmed", 91, ["swagger-ui-bundle.js", "OpenAPI 3.1 schema"])],
     ("关注", "medium", "检测到 Swagger UI 接口文档公网可访问，建议生产环境禁用或加权保护。", "关闭生产 /docs 与 /openapi.json")),
    ("https://ops.acme.test:443/grafana", "ops.acme.test", 443, "https://ops.acme.test", "/grafana", 27, ["/grafana/login", "/grafana/api/health"], "confirmed", 0,
     [("cms:Grafana", "Grafana", "confirmed", 95, ["window.grafanaBootData", "favicon mmh3 match"])],
     ("关注", "medium", "监控面板公网可达，建议核对 SSO 强制策略与版本号。", "限制内网访问或接入 Zero-Trust")),
    ("https://git.acme.test:443", "git.acme.test", 443, "https://git.acme.test", "", 63, ["/users/sign_in", "/api/v4/version"], "confirmed", 0,
     [("cms:Gitlab", "Gitlab", "confirmed", 92, ["_gitlab_session cookie", "GitLab Enterprise title"])],
     ("正常", "low", "检测到 GitLab 实例，建议保持安全补丁更新与关闭匿名注册。", "开启 2FA 与外部访问白名单")),
    ("https://admin.acme.test:443/oa", "admin.acme.test", 443, "https://admin.acme.test", "/oa", 15, ["/oa/index.action"], "suspected", 1,
     [("struts2", "Apache Struts2", "suspected", 72, [".action suffix observed", "JSESSIONID cookie"])],
     ("待验证", "medium", "存在 .action 路由特征，建议开启授权主动验证核实 Struts2 版本。", "确认 OGNL 沙箱补丁与 WAF 规则")),
]

for idx, (app_id, host, port, base, prefix, reqs, paths, state, has_java, fps, review) in enumerate(apps):
    ts = now - (5 - idx) * 60000
    c.execute("INSERT INTO assets VALUES (?,?,?,?,?)", (host, host, ts, now, reqs))
    c.execute("INSERT INTO services VALUES (?,?,?,?,?,?,?,?,?,?)", (base, host, "https", host, port, base, 1, ts, now, now))
    c.execute("INSERT INTO apps VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
              (app_id, host, base, "https", host, port, base, prefix, ts, now, reqs, json.dumps(paths), state, has_java, now))
    for tid, tname, st, conf, evs in fps:
        c.execute("INSERT INTO fingerprints VALUES (?,?,?,?,?,?,?,?,?,?,?)",
                  (app_id, tid, tname, st, conf, json.dumps(evs), "{}", reqs, 1, now, now))
        for ev in evs:
            c.execute("INSERT INTO evidence(app_id,tech_id,source,rule_id,detail,confidence,created_at) VALUES (?,?,?,?,?,?,?)",
                      (app_id, tid, "passive", f"rule-{tid}", ev, conf, now))
    verdict, risk, reason, fix = review
    c.execute("INSERT INTO ai_reviews VALUES (?,?,?,?,?,?,?)", (app_id, verdict, risk, reason, fix, "claude-sonnet-4", now))
c.execute("INSERT INTO findings(app_id,poc_id,title,severity,detail,evidence,created_at) VALUES (?,?,?,?,?,?,?)",
          ("https://auth.acme.test:443/iauth", "shiro-rememberme", "Apache Shiro rememberMe 指纹确认", "medium",
           "发送 rememberMe=1 探测包返回 Set-Cookie: rememberMe=deleteMe", "HTTP/1.1 302 Found · Set-Cookie: rememberMe=deleteMe", now))
c.commit()
c.close()

# 2) Seed js-backend-mapper mapper.db
m = sqlite3.connect(map_path)
m.executescript("""
CREATE TABLE IF NOT EXISTS jobs (
  id TEXT PRIMARY KEY, name TEXT, url TEXT NOT NULL, target TEXT, host TEXT, status TEXT,
  source TEXT, params TEXT, stats TEXT, created_at INTEGER, updated_at INTEGER, started_at INTEGER, finished_at INTEGER
);
CREATE TABLE IF NOT EXISTS assets (
  id INTEGER PRIMARY KEY AUTOINCREMENT, job TEXT NOT NULL, target TEXT, url TEXT NOT NULL, filename TEXT,
  kind TEXT, via TEXT, size INTEGER, source TEXT, clue_count INTEGER DEFAULT 0, clues TEXT, fetched_at INTEGER, UNIQUE(job, url)
);
CREATE TABLE IF NOT EXISTS endpoints (
  id TEXT PRIMARY KEY, job TEXT NOT NULL, target TEXT, method TEXT, base_url TEXT, path TEXT, full_url TEXT,
  query TEXT, auth_type TEXT, params TEXT, body_example TEXT, caller_module TEXT, source_file TEXT,
  evidence TEXT, category TEXT, confidence INTEGER, probe_status INTEGER, probe_detail TEXT, created_at INTEGER, updated_at INTEGER
);
""")

job_id = "job_0001"
m.execute("INSERT INTO jobs VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)", (
    job_id, "ACME Console 前端测绘", "https://app.acme.test/dashboard", "https://app.acme.test", "app.acme.test",
    "done", "manual",
    json.dumps({"maxSteps": 12, "maxAssets": 40, "probeReadonly": True}),
    json.dumps({"assets": 4, "endpoints": 6, "steps": 5, "stopReason": "completed", "reportPath": "reports/job_0001_acme.md"}),
    now - 180000, now, now - 175000, now - 12000
))

for url, fn, kind, via, sz, clues in [
    ("https://app.acme.test/assets/chunk-auth.7e4a9c.js", "chunk-auth.7e4a9c.js", "chunk", "modulepreload", 48210, 14),
    ("https://app.acme.test/assets/chunk-orders.3b91f2.js", "chunk-orders.3b91f2.js", "chunk", "dynamic-import", 63400, 19),
    ("https://app.acme.test/assets/chunk-admin.9c12e0.js", "chunk-admin.9c12e0.js", "chunk", "webpack-chunk", 31880, 11),
    ("https://app.acme.test/assets/runtime.81a0d4.js", "runtime.81a0d4.js", "entry", "html-script", 14200, 5),
]:
    m.execute("INSERT INTO assets(job,target,url,filename,kind,via,size,source,clue_count,clues,fetched_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
              (job_id, "https://app.acme.test", url, fn, kind, via, sz, "// bundled module", clues, "[]", now))

endpoints = [
    ("ep_1", "POST", "https://api.acme.test", "/v2/orders/checkout", "cookie",
     '{"cart_id":"string","coupon":"string","currency":"USD"}',
     '{"cart_id":"cart_90421","coupon":"SPRING20","currency":"USD"}',
     "orders/checkoutApi.ts", "chunk-orders.3b91f2.js", "window.__acmeSign(payload, nonce) + fetch('/v2/orders/checkout')",
     "business", 96, 200, "200 OK (same-origin verified)"),
    ("ep_2", "GET", "https://api.acme.test", "/v2/admin/audit-logs", "bearer",
     '{"page":"number","actor":"string","export":"csv|json"}', "",
     "admin/auditClient.ts", "chunk-admin.9c12e0.js", "axios.get(`${API_BASE}/v2/admin/audit-logs`, { params })",
     "admin", 93, 403, "403 Forbidden (admin scope required)"),
    ("ep_3", "POST", "https://api.acme.test", "/v2/auth/impersonate", "bearer",
     '{"target_user_id":"number","reason":"string"}',
     '{"target_user_id":1042,"reason":"support_ticket_491"}',
     "admin/impersonate.ts", "chunk-admin.9c12e0.js", "postJson('/v2/auth/impersonate', body)",
     "privileged", 91, 0, "未验活（写操作已跳过）"),
    ("ep_4", "GET", "https://api.acme.test", "/v2/users/me", "cookie",
     '{"include":"permissions,roles"}', "",
     "auth/session.ts", "chunk-auth.7e4a9c.js", "fetch('/v2/users/me?include=permissions')",
     "auth", 98, 200, "200 OK (18ms)"),
    ("ep_5", "GET", "https://api.acme.test", "/v2/internal/feature-flags", "none",
     '{"env":"prod"}', "",
     "config/flags.ts", "runtime.81a0d4.js", "fetch('/v2/internal/feature-flags?env=prod')",
     "config", 95, 200, "200 OK (无鉴权返回全量灰度开关)"),
    ("ep_6", "DELETE", "https://api.acme.test", "/v2/webhooks/:id", "apikey",
     '{"id":"path"}', "",
     "billing/webhooks.ts", "chunk-orders.3b91f2.js", "api.delete(`/v2/webhooks/${id}`)",
     "management", 89, 0, "未验活（写操作已跳过）"),
]

for eid, method, base, path, auth, params, body, caller, src_file, ev, cat, conf, p_status, p_detail in endpoints:
    m.execute("INSERT INTO endpoints VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", (
        eid, job_id, "https://app.acme.test", method, base, path, base + path, "", auth, params, body,
        caller, src_file, ev, cat, conf, p_status, p_detail, now, now
    ))

m.commit()
m.close()
"#;

    let status = Command::new("python3")
        .arg("-c")
        .arg(py)
        .arg(&fp_db)
        .arg(&map_db)
        .status()
        .expect("run python3 to seed plugin demo dbs");
    assert!(status.success(), "python3 sqlite seeding failed");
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
    h.app
        .backend
        .set_plugin_ai_config(floatsuite_plugin::PluginAiHostConfig {
            base_url: "https://api.anthropic.com/v1".to_owned(),
            api_key: "sk-demo-floatsuite".to_owned(),
            model: "claude-sonnet-4".to_owned(),
            reasoning_effort: "medium".to_owned(),
            temperature: Some(0.2),
            max_tokens: 8192,
            context_window: 200_000,
            ..Default::default()
        });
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
            compact_tokens_before: 0,
            compact_tokens_after: 0,
            compact_auto: false,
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
            compact_tokens_before: 0,
            compact_tokens_after: 0,
            compact_auto: false,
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

    let pre_sign_js = concat!(
        "// 工作区前置签名钩子：Repeater / Fuzzer / Browser Tunnel 发包前在真实页面上下文自动执行\n",
        "async function preRequest(req) {\n",
        "  const nonce = String(Date.now());\n",
        "  const bodyObj = req.body ? JSON.parse(req.body) : {};\n",
        "  const sig = await window.__acmeSign(bodyObj, nonce);\n",
        "\n",
        "  req.headers['X-Signature'] = sig;\n",
        "  req.headers['X-Nonce'] = nonce;\n",
        "  req.headers['X-Client-Fp'] = window.__acmeConfig.fingerprint;\n",
        "  return req;\n",
        "}\n"
    );
    bc.pre_request_js = pre_sign_js.to_owned();
    bc.pre_request_editor =
        FileTabState::new(PathBuf::from("pre_request.js"), pre_sign_js.to_owned(), None, false);

    bc.completion_cache.insert(
        ("tgt_dashboard".to_owned(), "window".to_owned()),
        vec![
            CdpCompletionItem {
                label: "__acmeSign".to_owned(),
                kind: CdpCompletionKind::Function,
                detail: "async ƒ(payload, nonce)".to_owned(),
                is_own: true,
            },
            CdpCompletionItem {
                label: "__acmeConfig".to_owned(),
                kind: CdpCompletionKind::Object,
                detail: "Object { env, fingerprint }".to_owned(),
                is_own: true,
            },
            CdpCompletionItem {
                label: "__acmeAuthState".to_owned(),
                kind: CdpCompletionKind::Object,
                detail: "AuthStore".to_owned(),
                is_own: true,
            },
            CdpCompletionItem {
                label: "__acmeEncryptPayload".to_owned(),
                kind: CdpCompletionKind::Function,
                detail: "ƒ(data)".to_owned(),
                is_own: true,
            },
            CdpCompletionItem {
                label: "__acmeRefreshCsrf".to_owned(),
                kind: CdpCompletionKind::Function,
                detail: "async ƒ()".to_owned(),
                is_own: true,
            },
        ],
    );
    bc.completion_cache_rev = 1;

    bc.entries = vec![
        BrowserConsoleEntry {
            id: 1,
            timestamp_ms: 1_767_141_910_000,
            source: BrowserConsoleSource::Tunnel,
            source_label: "隧道 · XHR".to_owned(),
            target_title: "ACME Console — Dashboard".to_owned(),
            code_or_summary: "GET https://api.acme.test/v2/users/me?include=permissions".to_owned(),
            result_text: r#"{"id":1042,"email":"alice@acme.test","org":"ACME Corp","scopes":["orders:read","orders:write","billing:view"]}"#.to_owned(),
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
            timestamp_ms: 1_767_141_914_000,
            source: BrowserConsoleSource::Agent,
            source_label: "AI Agent".to_owned(),
            target_title: "ACME Console — Dashboard".to_owned(),
            code_or_summary: "Object.keys(window).filter(k => k.startsWith('__acme'))".to_owned(),
            result_text: r#"["__acmeSign", "__acmeConfig", "__acmeAuthState", "__acmeEncryptPayload", "__acmeRefreshCsrf"]"#.to_owned(),
            value_type: "object".to_owned(),
            console_logs: Vec::new(),
            dialogs: Vec::new(),
            ok: true,
            elapsed_ms: 4,
            detail_text: None,
            replay_js: None,
            jump_target: None,
        },
        BrowserConsoleEntry {
            id: 3,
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
    bc.next_entry_id = 4;
    bc.entries_rev = 3;
    bc.selected_entry_id = Some(3);
    bc.expanded_json_paths.insert("3:$".to_owned());
    bc.expanded_json_paths.insert("3:$.data".to_owned());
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

fn populate_demo_proxy_intercept(h: &mut Harness<FloatSuiteApp>) {
    h.app.proxy.running = true;
    h.app.proxy.bound_addr = Some("127.0.0.1:8080".to_owned());
    h.app.proxy.intercept_enabled = true;
    h.app.proxy.queue.clear();

    let items = [
        (
            1u64,
            "POST /v2/orders/checkout HTTP/1.1\nHost: api.acme.test\nOrigin: https://app.acme.test\nContent-Type: application/json\nX-Signature: v2.a94f0c2e8b11d7039a5f42\nX-Nonce: 1767141920418\nCookie: sid=live_9f4a8c10; csrf=7b2e19",
            "{\n  \"cart_id\": \"cart_90421\",\n  \"coupon\": \"SPRING20\",\n  \"currency\": \"USD\",\n  \"items\": [{ \"sku\": \"FS-PRO-ANNUAL\", \"qty\": 1, \"price\": 19900 }]\n}",
        ),
        (
            2u64,
            "GET /v2/users/me?include=permissions HTTP/1.1\nHost: api.acme.test\nAccept: application/json\nCookie: sid=live_9f4a8c10",
            "",
        ),
        (
            3u64,
            "DELETE /v2/sessions/99 HTTP/1.1\nHost: api.acme.test\nOrigin: https://app.acme.test\nCookie: sid=live_9f4a8c10; csrf=7b2e19",
            "",
        ),
    ];

    for (id, head, body) in items {
        let wire = format!("{}\r\n\r\n{body}", head.replace('\n', "\r\n")).into_bytes();
        h.app.proxy.queue.push(InterceptedRequest {
            id,
            direction: InterceptDirection::Request,
            received_at_ms: 1_767_141_920_000 + (id as i64) * 1200,
            target: TargetEndpoint {
                scheme: "https".to_owned(),
                host: "api.acme.test".to_owned(),
                port: 443,
            },
            head_text: head.to_owned(),
            body: RequestBody::Utf8(body.to_owned()),
            was_chunked: false,
            original_wire: wire,
            request_summary: None,
            associated_request: None,
            status_code: None,
            body_decompressed: false,
            ws_connection_id: None,
            ws_opcode: None,
            ws_path: None,
        });
    }
    h.app.proxy.selected_id = Some(1);
    h.app.sync_proxy_editor();
}

fn populate_demo_fuzzer(h: &mut Harness<FloatSuiteApp>, rep_id: u64) {
    let Some(rep) = h.app.repeaters.get_mut(&rep_id) else {
        return;
    };
    rep.mode = RepeaterMode::Fuzzer;
    rep.raw_editor = rep.raw_editor.replace("SPRING20", "§SPRING20§");
    rep.fuzz.stage = FuzzViewStage::Results;
    rep.fuzz.attack_mode = AttackMode::Sniper;
    rep.fuzz.send_mode = FuzzerSendMode::BrowserXhr;
    if let Some(set0) = rep.fuzz.payload_sets.first_mut() {
        set0.list_text = "WELCOME10\nSPRING20\nVIP50\nSTAFF100\nTEST000\nBLACKFRI\nINTERNAL99\nRATE_TEST".to_owned();
    }
    rep.fuzz.grep_pattern = "signature_verified".to_owned();
    rep.fuzz.concurrency_text = "8".to_owned();
    rep.fuzz.status = FuzzRunStatus::Completed;
    rep.fuzz.total_requests = 8;
    rep.fuzz.completed_requests = 8;
    rep.fuzz.elapsed_secs = 0.42;

    let rows: &[(&str, u16, u64, &str, bool)] = &[
        ("WELCOME10", 400, 31, r#"{"error":"coupon_expired","code":"COUPON_400"}"#, false),
        ("SPRING20", 200, 44, r#"{"order_id":"ord_8841","discount":3980,"total":15920,"coupon_applied":"SPRING20"}"#, true),
        ("VIP50", 200, 49, r#"{"order_id":"ord_8842","discount":9950,"total":9950,"coupon_applied":"VIP50","tier":"internal"}"#, true),
        ("STAFF100", 403, 27, r#"{"error":"forbidden","message":"staff_only_coupon"}"#, false),
        ("TEST000", 400, 29, r#"{"error":"coupon_not_found","code":"COUPON_404"}"#, false),
        ("BLACKFRI", 400, 33, r#"{"error":"coupon_expired","code":"COUPON_400"}"#, false),
        ("INTERNAL99", 403, 28, r#"{"error":"forbidden","message":"staff_only_coupon"}"#, false),
        ("RATE_TEST", 429, 18, r#"{"error":"too_many_requests","retry_after":30}"#, false),
    ];

    rep.fuzz.results.clear();
    for (idx, (payload, status, ms, resp_body, grep_hit)) in rows.iter().enumerate() {
        let req_raw = format!(
            "POST /v2/orders/checkout HTTP/1.1\r\nHost: app.acme.test\r\nContent-Type: application/json\r\nX-Via: FloatSuite-Browser-XHR\r\n\r\n{{\"cart_id\":\"cart_90421\",\"coupon\":\"{payload}\",\"currency\":\"USD\"}}"
        );
        let reason = match *status {
            200 => "OK",
            400 => "Bad Request",
            403 => "Forbidden",
            429 => "Too Many Requests",
            _ => "OK",
        };
        let raw_head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nX-Request-Id: fz_{:03}\r\nContent-Length: {}",
            idx + 1,
            resp_body.len()
        );
        let response_len = raw_head.len() + 4 + resp_body.len();
        rep.fuzz.results.push(FuzzResultItem {
            index: idx,
            position_index: Some(0),
            payloads: vec![(*payload).to_owned()],
            status_code: *status,
            response_len,
            word_count: resp_body.split_whitespace().count().max(1),
            line_count: 1,
            duration_ms: *ms,
            grep_matched: *grep_hit,
            error: None,
            note: if *payload == "VIP50" {
                "50% 内部折扣生效".to_owned()
            } else {
                String::new()
            },
            request_raw: req_raw.into_bytes(),
            response: Some(RawHttpResponse {
                raw_head: raw_head.into_bytes(),
                body: resp_body.as_bytes().to_vec(),
                status_code: *status,
                reason: reason.to_owned(),
                content_type: Some("application/json; charset=utf-8".to_owned()),
                content_encoding: None,
                is_chunked: false,
                keep_alive: true,
                is_upgrade_101: false,
                truncated: false,
            }),
        });
    }
    rep.fuzz.results_rev = 1;
    rep.fuzz.selected_result_index = Some(2);
    rep.fuzz.inspector_view_mode = PayloadViewMode::Pretty;
    rep.fuzz.sync_inspector();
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
        // 3a) Split mode: JS Editor + DevTools Object Tree
        h.app.ai_panel_visible = false;
        h.app.open_browser_console_tab();
        h.frame();
        save_retina_png(&h, &out_dir.join("browser-console.png"));

        // 3b) Pre-Sign Hook + Browser Tunnel Popover open
        h.app.browser_console.editor_tab = BrowserConsoleEditorTab::PreRequest;
        h.frame();
        if h.find(Role::Button, "配置与启停 Browser Tunnel 浏览器隧道").is_some() {
            h.click(Role::Button, "配置与启停 Browser Tunnel 浏览器隧道");
            h.frame();
        }
        save_retina_png(&h, &out_dir.join("browser-tunnel.png"));
        h.key(cpui::Key::Escape);
        h.frame();

        // 3c) Default DevTools Console Stream mode with live V8 autocomplete popup
        h.app.browser_console.layout_mode = BrowserConsoleLayoutMode::Console;
        h.app.browser_console.js_input = "window.__acme".to_owned();
        h.app.browser_console.completion_dismissed_for = None;
        h.app.browser_console.completion_selected_idx = 0;
        h.app.browser_console.focus_js_input = true;
        h.frame();
        h.frame();
        save_retina_png(&h, &out_dir.join("browser-console-stream.png"));

        // Restore Split mode for subsequent screenshots
        h.app.browser_console.layout_mode = BrowserConsoleLayoutMode::Split;
        h.app.browser_console.editor_tab = BrowserConsoleEditorTab::Script;
        h.frame();

        // 4) Repeater with Browser XHR transport (Light)
        h.app.open_repeater_file(ws.join(".floatsuite").join("requests").join("checkout.http"));
        h.frame();
        save_retina_png(&h, &out_dir.join("repeater-browser.png"));

        // 4b) Repeater Browser Transport & Same-Origin Tab Switcher Dropdown open
        if h.find(Role::Button, "切换 Repeater 发包通道").is_some() {
            h.click(Role::Button, "切换 Repeater 发包通道");
            h.frame();
        }
        save_retina_png(&h, &out_dir.join("repeater-transport.png"));
        h.key(cpui::Key::Escape);
        h.frame();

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

        // 6) Proxy bidirectional intercept queue (`stream.proxy`)
        populate_demo_proxy_intercept(&mut h);
        h.app.open_proxy_tab();
        h.frame();
        save_retina_png(&h, &out_dir.join("proxy-intercept.png"));

        // 7) Integrated concurrent Fuzzer (`checkout.http` — Config & Results views)
        let rep_id = *h.app.repeaters.keys().next().expect("repeater id");
        populate_demo_fuzzer(&mut h, rep_id);
        h.app.open_repeater_file(ws.join(".floatsuite").join("requests").join("checkout.http"));
        if let Some(rep) = h.app.repeaters.get_mut(&rep_id) {
            rep.fuzz.stage = FuzzViewStage::Config;
        }
        h.frame();
        save_retina_png(&h, &out_dir.join("fuzzer-config.png"));

        if let Some(rep) = h.app.repeaters.get_mut(&rep_id) {
            rep.fuzz.stage = FuzzViewStage::Results;
        }
        h.frame();
        save_retina_png(&h, &out_dir.join("fuzzer.png"));

        // 8) Built-in Security Plugin: Framework Fingerprint with live SQLite data + detail drawer
        let fp_bundle = ws
            .join(".floatsuite")
            .join("plugins")
            .join("framework-fingerprint.plugin");
        h.app.open_plugin_bundle_tab(fp_bundle);
        pump_until(&mut h, Duration::from_secs(6), |app| {
            app.plugin_pages
                .get("framework-fingerprint")
                .is_some_and(|st| st.page.as_ref().is_some_and(|p| format!("{p:?}").contains("Apache Shiro")))
        });
        if h.find(Role::Label, "https://auth.acme.test/iauth").is_some() {
            h.click(Role::Label, "https://auth.acme.test/iauth");
            pump_until(&mut h, Duration::from_secs(3), |app| {
                app.plugin_pages
                    .get("framework-fingerprint")
                    .and_then(|st| st.page.as_ref())
                    .is_some_and(|p| format!("{p:?}").contains("rememberMe=deleteMe"))
            });
        }
        h.frame();
        save_retina_png(&h, &out_dir.join("plugin-fingerprint.png"));

        // 9) Built-in Security Plugin: AI JS Backend Mapper with discovered API endpoints
        let map_bundle = ws
            .join(".floatsuite")
            .join("plugins")
            .join("js-backend-mapper.plugin");
        h.app.open_plugin_bundle_tab(map_bundle);
        pump_until(&mut h, Duration::from_secs(6), |app| {
            app.plugin_pages
                .get("js-backend-mapper")
                .is_some_and(|st| st.page.as_ref().is_some_and(|p| format!("{p:?}").contains("/v2/admin/audit-logs")))
        });
        h.frame();
        save_retina_png(&h, &out_dir.join("plugin-js-mapper.png"));

        // 10) Winc Borderless Code Editor + Floating Bottom Terminal
        h.app.open_file_tab(ws.join("tunnel_test.py"));
        h.frame();
        h.app.toggle_bottom_terminal();
        h.frame();
        if let Some(term) = h.app.active_bottom_terminal().and_then(|t| t.session.as_ref()) {
            let _ = term.write_bytes(
                b"printf '\\033[2J\\033[H\\033[1;34m~/acme-audit\\033[0m \\033[32m$\\033[0m curl -k -x http://127.0.0.1:8081 https://api.acme.test/v2/users/me\\n\\033[32mHTTP/1.1 200 OK\\033[0m\\n{\\n  \"id\": 1042,\\n  \"email\": \"alice@acme.test\",\\n  \"org\": \"ACME Corp\",\\n  \"scopes\": [\"orders:read\", \"orders:write\", \"billing:view\"]\\n}\\n\\033[1;34m~/acme-audit\\033[0m \\033[32m$\\033[0m ' && sleep 30\n",
            );
        }
        pump_until(&mut h, Duration::from_secs(4), |app| {
            app.active_bottom_terminal()
                .and_then(|t| t.session.as_ref())
                .is_some_and(|s| {
                    let text = s.plain_text();
                    text.contains("alice@acme.test") && !text.contains("printf")
                })
        });
        h.frame();
        save_retina_png(&h, &out_dir.join("terminal-editor.png"));
        h.app.toggle_bottom_terminal();
        h.frame();

        // 11) Unified WYSIWYG Settings Page (Proxy & TLS visual TOML form)
        h.app.open_settings_tab(SettingsSection::Proxy);
        h.frame();
        save_retina_png(&h, &out_dir.join("settings.png"));

        // 12) Read-only SQLite Database Viewer (`mapper.db`)
        let map_db = ws
            .join(".floatsuite")
            .join("data")
            .join("js-backend-mapper")
            .join("mapper.db");
        h.app.open_database_tab(map_db);
        pump_until(&mut h, Duration::from_secs(5), |app| {
            app.databases.values().any(|db| {
                db.schema.is_some() && db.page.as_ref().is_some_and(|p| !p.rows.is_empty())
            })
        });
        if h.find(Role::Label, "endpoints").is_some() {
            h.click(Role::Label, "endpoints");
            pump_until(&mut h, Duration::from_secs(4), |app| {
                app.databases.values().any(|db| {
                    db.selected_table.as_deref() == Some("endpoints")
                        && db.page.as_ref().is_some_and(|p| !p.rows.is_empty())
                })
            });
        }
        for db in h.app.databases.values_mut() {
            db.selected_row = Some(0);
        }
        h.frame();
        save_retina_png(&h, &out_dir.join("sqlite-viewer.png"));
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
