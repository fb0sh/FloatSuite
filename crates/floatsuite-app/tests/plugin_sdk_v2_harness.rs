use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpui_test::{Harness, Role, Setup};
use floatsuite_app::FloatSuiteApp;
use floatsuite_core::proxy_rules::{ProxyRuntimeRules, UpstreamProxyKind, UpstreamProxyRule};
use floatsuite_core::storage::HistoryStore;
use floatsuite_plugin::{
    ActionContext, ActionRequestData, ActionTarget, PluginHostEvent, PluginManager,
    PluginUiContext,
};

fn pump_until<F>(h: &mut Harness<FloatSuiteApp>, timeout: Duration, mut pred: F)
where
    F: FnMut(&Harness<FloatSuiteApp>) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        h.app.poll_backend();
        h.frame();
        if pred(h) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        thread::sleep(Duration::from_millis(12));
    }
}

fn read_http_req(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let mut head_end = None;
    let mut cl = 0usize;
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if head_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    head_end = Some(pos + 4);
                    let h = String::from_utf8_lossy(&buf[..pos]);
                    for line in h.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            cl = v.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = head_end
                    && buf.len() >= end + cl
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn write_plugin_bundle(ws_root: &std::path::Path, dir_name: &str, code: &str) {
    let dir = ws_root.join(".floatsuite").join("plugins").join(dir_name);
    fs::create_dir_all(&dir).expect("mkdir plugin bundle");
    fs::write(dir.join("index.js"), code).expect("write index.js");
}

#[test]
fn http_v2_reliability_lenient_idle_proxy_modes_and_async_fetch() {
    // 1) Local mock HTTP server testing:
    //    - /close-delimited: omits Content-Length and holds socket open (keep-alive hang test)
    //    - /dup-cl: sends comma-separated identical Content-Length: 5, 5
    //    - /inspect: echoes request line, headers, and body as JSON
    //    - /flaky: closes socket on attempt 1, returns 200 on attempt 2 (retries test)
    //    - /html: returns HTML with <title> and multiple Set-Cookie headers
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let flaky_hits = Arc::new(AtomicUsize::new(0));
    let flaky_c = Arc::clone(&flaky_hits);
    let raw_conn_header_seen = Arc::new(Mutex::new(String::new()));
    let raw_conn_c = Arc::clone(&raw_conn_header_seen);

    let srv = thread::spawn(move || {
        while !stop_c.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let flaky_n = Arc::clone(&flaky_c);
                    let raw_cap = Arc::clone(&raw_conn_c);
                    thread::spawn(move || {
                        let _ = s.set_nonblocking(false);
                        let req = read_http_req(&mut s);
                        let first = req.lines().next().unwrap_or("");
                        if first.contains("/close-delimited") {
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nSTALLED-OK",
                            );
                            let _ = s.flush();
                            // Hold open longer than readIdleTimeoutMs (120ms)
                            thread::sleep(Duration::from_millis(800));
                        } else if first.contains("/dup-cl") {
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\nConnection: close\r\n\r\nhello",
                            );
                        } else if first.contains("/raw-auto-close") {
                            *raw_cap.lock().expect("lock") = req.clone();
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nRAW-OK",
                            );
                        } else if first.contains("/flaky") {
                            let n = flaky_n.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                // Drop immediately without response
                                return;
                            }
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nRETRY-WIN",
                            );
                        } else if first.contains("/html") {
                            let body = "<html><head><title>  FloatSuite &amp; SDK v2 </title></head><body>hi</body></html>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nSet-Cookie: sid=abc123; Path=/\r\nSet-Cookie: role=admin; HttpOnly\r\nX-Custom-Header: Alpha\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = s.write_all(resp.as_bytes());
                        } else if first.contains("/inspect") {
                            let (head, body) = req.split_once("\r\n\r\n").unwrap_or((&req, ""));
                            let payload = serde_json::json!({
                                "first": first,
                                "head": head,
                                "body": body,
                            })
                            .to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                payload.len()
                            );
                            let _ = s.write_all(resp.as_bytes());
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // 2) Mock external HTTP proxy verifying plain HTTP absolute-URI + Proxy-Authorization (NO CONNECT!)
    let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock proxy");
    let proxy_port = proxy_listener.local_addr().expect("proxy addr").port();
    let proxy_seen = Arc::new(Mutex::new(String::new()));
    let proxy_seen_c = Arc::clone(&proxy_seen);
    let proxy_srv = thread::spawn(move || {
        // Expect 2 requests: (1) external proxy with Basic auth, (2) "self" proxy with 0.0.0.0 normalized
        for _ in 0..2 {
            if let Ok((mut s, _)) = proxy_listener.accept() {
                let req = read_http_req(&mut s);
                proxy_seen_c.lock().expect("lock").push_str(&req);
                proxy_seen_c.lock().expect("lock").push_str("\n---\n");
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nPROXY-OK",
                );
            }
        }
    });

    // 3) Mock SOCKS5 proxy (RFC 1928 + RFC 1929 user/pass auth) tunneling to our mock HTTP server
    let socks_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock socks5");
    let socks_port = socks_listener.local_addr().expect("socks addr").port();
    let socks_auth_ok = Arc::new(AtomicBool::new(false));
    let socks_auth_c = Arc::clone(&socks_auth_ok);
    let socks_srv = thread::spawn(move || {
        if let Ok((mut client, _)) = socks_listener.accept() {
            let mut greet = [0u8; 4];
            client.read_exact(&mut greet).expect("socks greet");
            assert_eq!(greet[0], 0x05);
            // Select username/password auth (0x02)
            client.write_all(&[0x05, 0x02]).expect("select auth");
            let mut ver_ulen = [0u8; 2];
            client.read_exact(&mut ver_ulen).expect("auth hdr");
            let mut user = vec![0u8; ver_ulen[1] as usize];
            client.read_exact(&mut user).expect("user");
            let mut plen = [0u8; 1];
            client.read_exact(&mut plen).expect("plen");
            let mut pass = vec![0u8; plen[0] as usize];
            client.read_exact(&mut pass).expect("pass");
            if user == b"alice" && pass == b"s3cr3t" {
                socks_auth_c.store(true, Ordering::Release);
                client.write_all(&[0x01, 0x00]).expect("auth ok");
            } else {
                client.write_all(&[0x01, 0x01]).expect("auth fail");
                return;
            }
            // Read CONNECT request (IPv4 127.0.0.1:port)
            let mut req_hdr = [0u8; 4];
            client.read_exact(&mut req_hdr).expect("connect hdr");
            assert_eq!(req_hdr[1], 0x01); // CONNECT
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip).expect("ip");
            let mut pbytes = [0u8; 2];
            client.read_exact(&mut pbytes).expect("port");
            let target_port = u16::from_be_bytes(pbytes);
            let mut upstream =
                TcpStream::connect((std::net::Ipv4Addr::from(ip), target_port)).expect("dial");
            // Reply success
            client
                .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                .expect("socks reply");
            // Forward one HTTP request/response
            let raw_req = read_http_req(&mut client);
            upstream.write_all(raw_req.as_bytes()).expect("up write");
            let _ = upstream.flush();
            let mut resp = Vec::new();
            let _ = upstream.read_to_end(&mut resp);
            let _ = client.write_all(&resp);
        }
    });

    let ws_dir = tempfile::tempdir().expect("ws");
    let global_dir = tempfile::tempdir().expect("global");
    let data_dir = ws_dir.path().join(".floatsuite").join("data");
    let history = Arc::new(HistoryStore::open(&ws_dir.path().join("h.db")).expect("history"));
    let host_events = Arc::new(Mutex::new(Vec::<PluginHostEvent>::new()));
    let ev_ref = Arc::clone(&host_events);

    let plugin_code = format!(
        r#"
export const manifest = {{
  id: "sdk-v2-net",
  name: "SDK v2 Net Test",
  scopes: ["*"],
  actions: [{{ id: "check_async", title: "Async Check", targets: ["history"] }}]
}};

export async function onAction(actionId, ctx) {{
  if (actionId !== "check_async") return;
  // Verify hook req helpers
  if (ctx.request.header("x-seed") !== "42") throw new Error("req.header failed");
  if (ctx.request.params.foo !== "bar") throw new Error("req.params failed");
  if (ctx.request.cookies.session !== "xyz") throw new Error("req.cookies failed");
  if (ctx.request.json(null)?.hello !== "world") throw new Error("req.json failed");
  const curl = ctx.request.toCurl();
  if (!curl.includes("curl") || !curl.includes("X-Seed: 42")) throw new Error("toCurl failed: " + curl);
  ctx.notify("hook-ctx-notify", "success");
  ctx.copy("copied-from-ctx");
  ctx.setBadge(7, "warning");
  ctx.request.openInRepeater({{ headers: {{ "X-Added": "1" }} }});

  // Verify async/await + fetch() draining!
  const f = await fetch("http://127.0.0.1:{port}/inspect?via=fetch", {{ proxy: "direct" }});
  const j = await f.json();
  if (!f.ok || !j.first.includes("/inspect?via=fetch")) throw new Error("async fetch failed");
  return {{ notify: "async-action-ok:" + j.first }};
}}

export async function onEvent(eventId, payload, ctx) {{
  if (eventId === "run_all") {{
    // 1) Close-delimited server must NOT hang; readIdleTimeoutMs returns partial body with truncated=true
    const t0 = Date.now();
    const stalled = floatsuite.http.get("http://127.0.0.1:{port}/close-delimited", {{
      proxy: "direct",
      timeoutMs: 5000,
      readIdleTimeoutMs: 120
    }});
    const elapsed = Date.now() - t0;
    if (stalled.status !== 200 || stalled.body !== "STALLED-OK" || !stalled.truncated) {{
      throw new Error("stalled response failed: " + JSON.stringify(stalled));
    }}
    if (elapsed > 2000) throw new Error("stalled took too long: " + elapsed);

    // 2) Duplicate comma Content-Length tolerated in plugin HTTP client
    const dup = floatsuite.http.get("http://127.0.0.1:{port}/dup-cl", {{ proxy: "direct" }});
    if (dup.body !== "hello" || dup.truncated) throw new Error("dup-cl failed");

    // 3) http.raw auto-injects Connection: close when omitted
    const rawRes = floatsuite.http.raw({{
      scheme: "http",
      host: "127.0.0.1",
      port: {port},
      proxy: "direct",
      raw: "GET /raw-auto-close HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    }});
    if (rawRes.body !== "RAW-OK") throw new Error("rawRes failed");

    // 4) Enriched HttpResponse + request sugar (params, form, cookies, auth, retries, Accept: */*)
    const htmlRes = floatsuite.http.get("http://127.0.0.1:{port}/html", {{ proxy: "direct" }});
    if (htmlRes.header("x-custom-header") !== "Alpha") throw new Error("header() CI failed");
    if (htmlRes.headersAll("set-cookie").length !== 2) throw new Error("headersAll failed");
    if (htmlRes.cookies.sid !== "abc123" || htmlRes.cookies.role !== "admin") throw new Error("res.cookies failed");
    if (htmlRes.contentType !== "text/html") throw new Error("contentType failed: " + htmlRes.contentType);
    if (htmlRes.title !== "FloatSuite & SDK v2") throw new Error("title failed: " + htmlRes.title);
    if (!htmlRes.raw.includes("HTTP/1.1 200 OK") || htmlRes.bytes.length === 0) throw new Error("raw/bytes failed");
    if (htmlRes.json("fallback-ok") !== "fallback-ok") throw new Error("json(fallback) failed");

    const sugarRes = floatsuite.http.post("http://127.0.0.1:{port}/inspect", null, {{
      proxy: "direct",
      params: {{ q: "a b", tag: ["x", "y"] }},
      form: {{ user: "bob", active: true }},
      cookies: {{ k1: "v1", k2: "v2" }},
      auth: {{ bearer: "tok-999" }},
    }});
    const sj = sugarRes.json();
    if (!sj.first.includes("q=a%20b") || !sj.first.includes("tag=x&tag=y")) throw new Error("params failed: " + sj.first);
    if (!sj.head.includes("Authorization: Bearer tok-999")) throw new Error("bearer auth failed");
    if (!sj.head.includes("Cookie: k1=v1; k2=v2")) throw new Error("cookies failed");
    if (!sj.head.includes("Accept: */*")) throw new Error("default Accept header missing");
    if (!sj.body.includes("user=bob") || !sj.body.includes("active=true")) throw new Error("form failed: " + sj.body);

    // 5) Retries recover from transient disconnect
    const retryRes = floatsuite.http.get("http://127.0.0.1:{port}/flaky", {{
      proxy: "direct",
      retries: 2,
      retryDelayMs: 20,
    }});
    if (retryRes.body !== "RETRY-WIN") throw new Error("retries failed: " + retryRes.body);

    // 6) tryGet / throwOnError: false does not throw on unreachable port
    const badRes = floatsuite.http.tryGet("http://127.0.0.1:1/nope", {{ proxy: "direct", timeoutMs: 250 }});
    if (badRes.ok || badRes.status !== 0 || !badRes.error) throw new Error("tryGet should return error object");

    // 7) proxy: "direct" & proxy: false bypass broken global proxy.toml upstream!
    //    (Global upstream points to dead port 1; default/upstream fails, direct/false succeeds!)
    const blocked = floatsuite.http.tryGet("http://127.0.0.1:{port}/dup-cl", {{ proxy: "upstream", timeoutMs: 300 }});
    if (blocked.ok) throw new Error("upstream mode should hit broken upstream proxy");
    const directBool = floatsuite.http.get("http://127.0.0.1:{port}/dup-cl", {{ proxy: false }});
    if (directBool.body !== "hello") throw new Error("proxy: false must bypass upstream");

    // 8) External HTTP proxy with Basic auth (plain HTTP without CONNECT) + proxy: "self" (0.0.0.0 normalized)
    const viaExt = floatsuite.http.get("http://example.test/from-ext", {{
      proxy: "http://proxyuser:proxypass@127.0.0.1:{proxy_port}"
    }});
    if (viaExt.body !== "PROXY-OK") throw new Error("external http proxy failed");

    const viaSelf = floatsuite.http.get("http://example.test/from-self", {{ proxy: "self" }});
    if (viaSelf.body !== "PROXY-OK") throw new Error("self proxy failed");

    // 9) SOCKS5 proxy with RFC 1929 auth
    const viaSocks = floatsuite.http.get("http://127.0.0.1:{port}/dup-cl", {{
      proxy: "socks5://alice:s3cr3t@127.0.0.1:{socks_port}"
    }});
    if (viaSocks.body !== "hello") throw new Error("socks5 proxy failed");

    // 10) parseRaw / buildRaw / replay
    const parsed = floatsuite.http.parseRaw("POST /x?a=1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Orig: 1\r\n\r\nhello");
    const rebuilt = floatsuite.http.buildRaw({{ method: parsed.method, path: parsed.path, query: parsed.query, headers: parsed.headers, body: parsed.body }});
    if (!rebuilt.includes("POST /x?a=1 HTTP/1.1")) throw new Error("buildRaw failed");
    const repRes = floatsuite.http.replay(
      {{ scheme: "http", host: "127.0.0.1", port: {port}, method: "GET", path: "/inspect", headers: {{ "X-Keep": "yes", "X-Drop": "no" }} }},
      {{ method: "POST", json: {{ replayed: true }}, headers: {{ "X-Drop": null, "X-Added": "ok" }}, proxy: "direct" }}
    );
    const rj = repRes.json();
    if (!rj.head.includes("X-Keep: yes") || rj.head.includes("X-Drop") || !rj.head.includes("X-Added: ok") || !rj.body.includes('"replayed":true')) {{
      throw new Error("replay failed: " + JSON.stringify(rj));
    }}

    // 11) floatsuite.data JSON / JSONL / file storage in .floatsuite/data/<plugin-id>/
    floatsuite.data.writeJson("cfg.json", {{ count: 10 }});
    const v0 = floatsuite.data.readJson("cfg.json");
    floatsuite.data.writeJson("cfg.json", {{ count: v0.count + 5 }});
    const v1 = floatsuite.data.readJson("cfg.json");
    floatsuite.data.appendJsonl("hits.jsonl", {{ n: 3 }});
    floatsuite.data.appendJsonl("hits.jsonl", {{ n: 1 }});
    const hits = floatsuite.data.readJsonl("hits.jsonl");
    if (v0.count !== 10 || v1.count !== 15 || hits.length !== 2 || hits[0].n + hits[1].n !== 4) {{
      throw new Error("data json/jsonl helpers failed");
    }}

    // 12) floatsuite.data.sqlite() per-plugin SQLite with free table names
    const db = floatsuite.data.sqlite("findings.db");
    db.exec("CREATE TABLE IF NOT EXISTS findings (id TEXT PRIMARY KEY, host TEXT NOT NULL, score INTEGER NOT NULL)");
    db.exec("INSERT INTO findings (id, host, score) VALUES (?, ?, ?)", ["f1", "a.test", 50]);
    db.exec("INSERT OR REPLACE INTO findings (id, host, score) VALUES (?, ?, ?)", ["f1", "a.test", 80]);
    db.exec("INSERT INTO findings (id, host, score) VALUES (?, ?, ?)", ["f2", "b.test", 95]);
    db.exec("UPDATE findings SET score = ? WHERE id = ?", [99, "f2"]);
    if (db.queryOne("SELECT COUNT(*) AS c FROM findings").c !== 2) throw new Error("sqlite count failed");
    const top = db.query("SELECT * FROM findings ORDER BY score DESC LIMIT 1");
    if (top[0].id !== "f2" || top[0].score !== 99) throw new Error("sqlite query failed");
    const one = db.queryOne("SELECT * FROM findings WHERE host = ?", ["a.test"]);
    if (!one || one.score !== 80) throw new Error("sqlite queryOne failed");
    const rawQ = db.query("SELECT COUNT(*) AS c FROM findings WHERE score >= ?", [90]);
    if (rawQ[0].c !== 1) throw new Error("sqlite filter query failed");
    db.exec("DELETE FROM findings WHERE id = ?", ["f1"]);
    if (db.queryOne("SELECT COUNT(*) AS c FROM findings").c !== 1) throw new Error("sqlite delete failed");
    db.exec("DELETE FROM findings");
    if (db.queryOne("SELECT COUNT(*) AS c FROM findings").c !== 0) throw new Error("sqlite clear failed");

    // 13) upgraded repeater.open with url + params + cookies + json + multi-value headers
    floatsuite.repeater.open({{
      url: "https://target.local/api",
      method: "POST",
      params: {{ v: "2" }},
      cookies: {{ c: "1" }},
      json: {{ ok: true }},
      headers: {{ "X-Multi": ["a", "b"] }}
    }});

    // 14) async/await + fetch() inside onEvent
    const af = await fetch("http://127.0.0.1:{port}/dup-cl", {{ proxy: "direct" }});
    const at = await af.text();
    if (at !== "hello") throw new Error("async onEvent fetch failed");

    return {{ notify: "ALL-V2-PASSED" }};
  }}
}}
"#
    );
    write_plugin_bundle(ws_dir.path(), "sdk-v2-net.plugin", &plugin_code);

    let mgr = PluginManager::new(global_dir.path().to_path_buf());
    mgr.set_workspace_data_dir(Some(data_dir));
    mgr.set_history_store(Some(history));
    mgr.set_host_event_sink(Some(Arc::new(move |ev| {
        ev_ref.lock().expect("lock").push(ev);
    })));
    // Set wildcard local proxy addr to verify 0.0.0.0 -> 127.0.0.1 normalization!
    mgr.set_proxy_addr(Some(format!("0.0.0.0:{proxy_port}")));
    // Install a broken global upstream proxy rule to verify `proxy: "direct"` / `false` bypasses it!
    mgr.set_network_rules(ProxyRuntimeRules {
        upstream_proxies: vec![UpstreamProxyRule {
            enabled: true,
            destination_host: "*".to_owned(),
            kind: UpstreamProxyKind::Http,
            proxy_host: "127.0.0.1".to_owned(),
            proxy_port: 1,
            username: String::new(),
            password: String::new(),
        }],
        ..ProxyRuntimeRules::default()
    });

    let plugins_dir = ws_dir.path().join(".floatsuite").join("plugins");
    let report = mgr.reload(Some(&plugins_dir), &[]);
    assert_eq!(report.loaded, 1);
    assert_eq!(report.errors, 0);

    // Test onAction (async + fetch + hook req/ctx helpers)
    let action_effects = mgr
        .run_action(
            "sdk-v2-net",
            "check_async",
            ActionContext {
                target: ActionTarget::History,
                history: None,
                request: Some(ActionRequestData {
                    scheme: "http".to_owned(),
                    host: "127.0.0.1".to_owned(),
                    port,
                    method: "POST".to_owned(),
                    path: "/orig".to_owned(),
                    query: "foo=bar".to_owned(),
                    headers: vec![
                        ("X-Seed".to_owned(), "42".to_owned()),
                        ("Cookie".to_owned(), "session=xyz".to_owned()),
                    ],
                    body: Arc::from(br#"{"hello":"world"}"#.as_slice()),
                }),
                response: None,
                file: None,
                folder: None,
                selection: None,
            },
        )
        .expect("onAction must resolve async Promise");
    assert!(
        action_effects
            .notify
            .as_deref()
            .is_some_and(|s| s.starts_with("async-action-ok:")),
        "unexpected action notify: {:?}",
        action_effects.notify
    );

    // Test onEvent (all P0/P1/P2 network, proxy, replay, db.table, state, repeater.open)
    let outcome = mgr
        .dispatch_plugin_event(
            "sdk-v2-net",
            "run_all",
            serde_json::Value::Null,
            PluginUiContext::default(),
        )
        .expect("run_all event should pass completely");
    assert_eq!(outcome.effects.notify.as_deref(), Some("ALL-V2-PASSED"));

    // Verify raw request received Connection: close automatically
    let raw_req = raw_conn_header_seen.lock().expect("lock").clone();
    assert!(
        raw_req.to_ascii_lowercase().contains("connection: close"),
        "http.raw must auto-inject Connection: close when absent: {raw_req}"
    );

    // Verify external HTTP proxy received absolute-URI + Proxy-Authorization (NOT CONNECT!)
    // and self proxy received X-FloatSuite-Plugin-Internal: 1 via normalized 127.0.0.1
    let p_seen = proxy_seen.lock().expect("lock").clone();
    assert!(
        p_seen.contains("GET http://example.test:80/from-ext HTTP/1.1"),
        "plain HTTP over HTTP proxy must use absolute-URI, not CONNECT: {p_seen}"
    );
    assert!(
        p_seen.contains("Proxy-Authorization: Basic "),
        "external HTTP proxy must send Basic Proxy-Authorization: {p_seen}"
    );
    assert!(
        p_seen.contains("X-FloatSuite-Plugin-Internal: 1"),
        "proxy: self must inject internal bypass header: {p_seen}"
    );
    assert!(socks_auth_ok.load(Ordering::Acquire), "SOCKS5 RFC 1929 auth must succeed");

    // Verify upgraded repeater.open preserved multi-value headers, params, cookies, and json
    let evs = host_events.lock().expect("lock");
    let rep_spec = evs
        .iter()
        .rev()
        .find_map(|e| match e {
            PluginHostEvent::OpenRepeater(s) if s.host == "target.local" => Some(s),
            _ => None,
        })
        .expect("repeater.open event emitted");
    assert_eq!(rep_spec.scheme, "https");
    assert_eq!(rep_spec.port, 443);
    assert_eq!(rep_spec.query, "v=2");
    assert_eq!(
        rep_spec
            .headers
            .iter()
            .filter(|(k, _)| k == "X-Multi")
            .count(),
        2,
        "multi-value headers must not be dropped"
    );
    assert!(
        rep_spec
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("cookie") && v.contains("c=1"))
    );
    assert!(
        String::from_utf8_lossy(&rep_spec.body).contains(r#""ok":true"#),
        "json body should be serialized"
    );

    stop.store(true, Ordering::Release);
    let _ = srv.join();
    let _ = proxy_srv.join();
    let _ = socks_srv.join();
}

#[test]
fn http_v2_client_cookie_jar_batch_task_and_async_on_task() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind client mock");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        while !stop_c.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    thread::spawn(move || {
                        let _ = s.set_nonblocking(false);
                        let req = read_http_req(&mut s);
                        let first = req.lines().next().unwrap_or("");
                        if first.contains("/login") {
                            let _ = s.write_all(
                                b"HTTP/1.1 302 Found\r\nSet-Cookie: auth_sid=SECRET77; Path=/\r\nLocation: /profile\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        } else if first.contains("/profile") {
                            let ok = req.contains("auth_sid=SECRET77");
                            let body = if ok {
                                r#"{"authed":true}"#
                            } else {
                                r#"{"authed":false}"#
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = s.write_all(resp.as_bytes());
                        } else if first.contains("/item/") {
                            let ok_hdr = req.contains("X-Batch-Def: yes");
                            let body = if ok_hdr { "OK" } else { "NO-HDR" };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = s.write_all(resp.as_bytes());
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let ws_dir = tempfile::tempdir().expect("ws");
    let global_dir = tempfile::tempdir().expect("global");
    let plugin_code = format!(
        r#"
export const manifest = {{ id: "sdk-v2-client", name: "Client & Task Test" }};

export async function onTask(name, payload, task) {{
  if (name !== "scan") return;

  // 1) Stateful http.client with automatic Cookie Jar across 302 login redirect!
  const api = floatsuite.http.client({{
    baseUrl: "http://127.0.0.1:{port}",
    headers: {{ "X-Batch-Def": "yes" }},
    followRedirects: true,
    proxy: "direct",
  }});
  const loginRes = api.post("/login", {{ user: "admin" }});
  if (!loginRes.json().authed) {{
    throw new Error("cookie jar did not forward 302 Set-Cookie to /profile: " + loginRes.body);
  }}
  if (api.jar.get("auth_sid") !== "SECRET77") {{
    throw new Error("jar.get missing auth_sid");
  }}
  // Follow-up request automatically sends Cookie from jar
  const me = api.tryGet("/profile");
  if (!me.ok || !me.json().authed) throw new Error("subsequent client.tryGet missing jar cookie");

  api.jar.clear();
  const afterClear = api.tryGet("/profile");
  if (afterClear.json().authed) throw new Error("jar.clear failed");

  // 2) batch with defaults + onProgress + task auto-progress
  let progressCalls = 0;
  const batchRes = floatsuite.http.batch(["/item/1", "/item/2", "/item/3"], {{
    concurrency: 2,
    defaults: {{ baseUrl: "http://127.0.0.1:{port}", headers: {{ "X-Batch-Def": "yes" }}, proxy: "direct" }},
    task,
    onProgress(done, total, item) {{
      if (item.body === "OK" && total === 3) progressCalls++;
    }}
  }});
  if (batchRes.length !== 3 || progressCalls !== 3) {{
    throw new Error("batch defaults/onProgress failed: " + progressCalls);
  }}

  // 3) async/await + fetch() inside onTask
  const f = await fetch("http://127.0.0.1:{port}/item/9", {{
    headers: {{ "X-Batch-Def": "yes" }},
    proxy: "direct"
  }});
  const txt = await f.text();
  if (txt !== "OK") throw new Error("async fetch in onTask failed: " + txt);

  return {{ passed: true, progressCalls }};
}}

export function onEvent(id) {{
  if (id === "start") {{
    return {{ notify: floatsuite.task.spawn("scan", {{}}, {{ title: "V2 Scan" }}).id }};
  }}
}}
"#
    );
    write_plugin_bundle(ws_dir.path(), "sdk-v2-client.plugin", &plugin_code);

    let mgr = PluginManager::new(global_dir.path().to_path_buf());
    let plugins_dir = ws_dir.path().join(".floatsuite").join("plugins");
    let rep = mgr.reload(Some(&plugins_dir), &[]);
    assert_eq!(rep.loaded, 1);

    let out = mgr
        .dispatch_plugin_event(
            "sdk-v2-client",
            "start",
            serde_json::Value::Null,
            PluginUiContext::default(),
        )
        .expect("spawn task");
    let task_id = out.effects.notify.expect("task id");

    let deadline = Instant::now() + Duration::from_secs(8);
    let final_task = loop {
        let tasks = mgr.tasks_for_plugin("sdk-v2-client");
        if let Some(t) = tasks.into_iter().find(|t| t.id == task_id)
            && !matches!(
                t.status,
                floatsuite_plugin::PluginTaskStatus::Queued
                    | floatsuite_plugin::PluginTaskStatus::Running
            )
        {
            break t;
        }
        assert!(Instant::now() < deadline, "timed out waiting for async onTask");
        thread::sleep(Duration::from_millis(15));
    };

    assert_eq!(
        final_task.status,
        floatsuite_plugin::PluginTaskStatus::Done,
        "task failed: {:?}",
        final_task.error
    );
    assert_eq!(final_task.progress, 3);
    assert_eq!(final_task.total, 3);
    assert_eq!(
        final_task.result,
        Some(serde_json::json!({ "passed": true, "progressCalls": 3 }))
    );

    stop.store(true, Ordering::Release);
    let _ = srv.join();
}

#[test]
fn plugin_page_ui_v2_dsl_lenient_table_confirm_actions_change_event_and_task_list() {
    let dir = tempfile::tempdir().expect("temp workspace");
    let plugin_code = r#"
const ui = floatsuite.ui;

export const manifest = {
  id: "ui-v2-demo",
  name: "UI v2 Demo"
};

export function onTask(name, payload, task) {
  task.progress(1, 2, "running-demo");
  for (let i = 0; i < 40; i++) {
    if (task.isCancelled()) return { cancelled: true };
    floatsuite.sleep(50);
  }
  task.progress(2, 2, "done-demo");
  return { ok: true };
}

function loadUiState() {
  return floatsuite.data.readJson("ui.json", { wiped: 0, lastAction: "none", filter: "" });
}
function saveUiState(st) {
  floatsuite.data.writeJson("ui.json", st);
}

export function onEvent(eventId, payload, ctx) {
  const st = loadUiState();
  if (eventId === "wipe_all") {
    st.wiped = (st.wiped || 0) + 1;
    saveUiState(st);
  } else if (eventId === "row_inspect") {
    st.lastAction = "inspect:" + payload.id;
    saveUiState(st);
  } else if (eventId === "row_remove") {
    st.lastAction = "remove:" + payload.id;
    saveUiState(st);
  } else if (eventId === "live_filter") {
    st.filter = payload.value || "";
    saveUiState(st);
  } else if (eventId === "spawn_job") {
    floatsuite.task.spawn("demo_job", {}, { title: "Demo Job" });
  }
}

export function render(ctx) {
  const st = loadUiState();
  const wiped = st.wiped || 0;
  const lastAction = st.lastAction || "none";
  const filter = String(st.filter || "").toLowerCase();
  const allRows = [
    {
      id: 101, // numeric id must auto-stringify!
      cells: { host: "alpha.test", status: 200, active: true }, // numeric/bool cells!
      actions: [
        { id: "row_inspect", label: "检视", payload: { id: 101 } },
        { id: "row_remove", label: "移除", variant: "danger", payload: { id: 101 } }
      ],
      context: ui.requestContext({ scheme: "https", host: "alpha.test", port: 443, path: "/" })
    },
    {
      id: 102,
      cells: { host: "beta.test", status: 404, active: false },
      actions: [
        { id: "row_inspect", label: "查看Beta", payload: { id: 102 } }
      ]
    }
  ];
  const visibleRows = filter
    ? allRows.filter((r) => r.cells.host.includes(filter))
    : allRows;

  return ui.page({
    title: "UI v2 页面",
    layout: "centered",
    body: [
      ui.row([
        ui.stat("已清空次数", wiped, { tone: "accent" }),
        ui.stat("最近动作", lastAction),
      ]),
      ui.row([
        ui.button("wipe_all", "危险清空", {
          variant: "danger",
          confirm: "确定执行危险清空吗？"
        }),
        ui.button("spawn_job", "启动演示任务", { variant: "primary" }),
      ]),
      ui.input("search_box", {
        label: "实时过滤",
        placeholder: "输入域名过滤",
        changeEvent: "live_filter"
      }),
      ui.table(
        [
          { key: "host", title: "Host", width: 180, mono: true },
          { key: "status", title: "Status", width: 80, mono: true },
          { key: "active", title: "Active", width: 80 }
        ],
        visibleRows,
        { id: "v2_tbl", emptyText: "无匹配行" }
      ),
      ui.taskList({ title: "插件任务列表" }),
    ]
  });
}
"#;
    write_plugin_bundle(dir.path(), "ui-v2-demo.plugin", plugin_code);

    let mut h = Harness::with(
        Setup::new().size(1280, 900),
        FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    let bundle_path = dir
        .path()
        .join(".floatsuite")
        .join("plugins")
        .join("ui-v2-demo.plugin");
    h.app.open_plugin_bundle_tab(bundle_path);

    // 1) Lenient numeric TableRow.id & cells render without error!
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "alpha.test").is_some()
            && h.find(Role::Label, "200").is_some()
            && h.find(Role::Label, "true").is_some()
    });

    // 2) button.confirm popover: initial click opens prompt without firing event; clicking 取消 does not fire
    h.click(Role::Button, "危险清空");
    assert!(
        h.find(Role::Label, "确定执行危险清空吗？").is_some(),
        "confirm popover must appear"
    );
    assert!(h.find(Role::Label, "0").is_some(), "event must not fire before confirmation");
    h.click(Role::Button, "取消");
    h.frame();
    assert!(h.find(Role::Label, "确定执行危险清空吗？").is_none());

    // Now click 危险清空 -> 确认 -> counter increments to 1
    h.click(Role::Button, "危险清空");
    assert!(h.find(Role::Label, "确定执行危险清空吗？").is_some());
    h.click(Role::Button, "确认");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "1").is_some()
    });

    // 3) Multiple RowAction[] buttons on table rows work independently
    h.click(Role::Button, "移除");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "remove:101").is_some()
    });
    h.click(Role::Button, "检视");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "inspect:101").is_some()
    });

    // 4) input.changeEvent fires live filter event
    h.click(Role::TextInput, "实时过滤");
    h.type_text("beta");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "beta.test").is_some() && h.find(Role::Label, "alpha.test").is_none()
    });

    // 5) taskList node renders spawned background task, supports Cancel and Clear Finished!
    h.click(Role::Button, "启动演示任务");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "Demo Job").is_some()
            && h.find(Role::Button, "取消任务 Demo Job").is_some()
    });
    h.click(Role::Button, "取消任务 Demo Job");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Button, "清理已完成后台任务").is_some()
    });
    h.click(Role::Button, "清理已完成后台任务");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "Demo Job").is_none()
            && h.find(Role::Label, "暂无后台任务").is_some()
    });
}

#[test]
fn sdk_v25_http_tasks_db_table_and_declarative_ui_ergonomics() {
    // 1) Local plain-HTTP server returning 200 / 302 / 404 / 500 AND serving plain HTTP
    //    when a client tries HTTPS first (triggers rustls InvalidContentType -> tls_plain_http fallback!).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        while !stop_c.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    thread::spawn(move || {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_millis(400)));
                        let mut peek = [0u8; 4];
                        let n = s.read(&mut peek).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        // TLS ClientHello starts with 0x16 0x03 — drain remaining ClientHello
                        // bytes before replying with plain HTTP 400 + graceful shutdown so Windows
                        // Winsock does not emit TCP RST (os error 10054) before rustls reads 'H'.
                        if peek[0] == 0x16 {
                            let _ = s.set_read_timeout(Some(Duration::from_millis(20)));
                            let mut drain = [0u8; 4096];
                            let _ = s.read(&mut drain);
                            let _ = s.write_all(
                                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 10\r\nConnection: close\r\n\r\nPLAIN-HTTP",
                            );
                            let _ = s.flush();
                            let _ = s.shutdown(std::net::Shutdown::Write);
                            let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                            let _ = s.read(&mut drain);
                            return;
                        }
                        let rest = read_http_req(&mut s);
                        let req = format!("{}{rest}", String::from_utf8_lossy(&peek[..n]));
                        let first = req.lines().next().unwrap_or("");
                        if first.contains("/s302") {
                            let _ = s.write_all(
                                b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        } else if first.contains("/s404") {
                            let _ = s.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope",
                            );
                        } else if first.contains("/s500") {
                            let _ = s.write_all(
                                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 3\r\nConnection: close\r\n\r\nerr",
                            );
                        } else {
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nV25-OK!",
                            );
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // Reserve a dead port (bind & drop) so proxy/connect_refused fails fast deterministically.
    let dead_port = {
        let tmp = TcpListener::bind("127.0.0.1:0").expect("bind dead");
        tmp.local_addr().expect("addr").port()
    };

    let ws_dir = tempfile::tempdir().expect("ws");
    let global_dir = tempfile::tempdir().expect("global");
    let data_dir = ws_dir.path().join(".floatsuite").join("data");

    let net_and_db_plugin = format!(
        r#"
export const manifest = {{
  id: "sdk-v25-core",
  name: "SDK v2.5 Core",
  scopes: ["*"]
}};

function eventsDb() {{
  return floatsuite.data.sqlite("events.db");
}}

export function onTask(name, payload, task) {{
  if (task.ref !== "ref-job-1") throw new Error("unexpected task.ref: " + task.ref);
  for (let i = 0; i < 60; i++) {{
    task.log("line-" + i);
  }}
  task.progress(1, 2, "half", {{ force: true }});
  task.progress(2, 2, "done", {{ force: true }});
  return {{ got: payload.target, ref: task.ref }};
}}

export function onEvent(eventId, payload, ctx) {{
  if (eventId === "run_v25_checks") {{
    // 1) reached & statusClass across 200/302/404/500 & error
    const r200 = floatsuite.http.get("http://127.0.0.1:{port}/ok", {{ proxy: "direct" }});
    if (!r200.ok || !r200.reached || r200.statusClass !== "2xx") throw new Error("r200 failed");

    const r302 = floatsuite.http.tryGet("http://127.0.0.1:{port}/s302", {{ proxy: "direct" }});
    if (r302.ok || !r302.reached || r302.status !== 302 || r302.statusClass !== "3xx") {{
      throw new Error("r302 failed: " + JSON.stringify({{ ok: r302.ok, reached: r302.reached, sc: r302.statusClass }}));
    }}

    const r404 = floatsuite.http.tryGet("http://127.0.0.1:{port}/s404", {{ proxy: "direct" }});
    if (r404.ok || !r404.reached || r404.statusClass !== "4xx") throw new Error("r404 failed");

    const r500 = floatsuite.http.tryGet("http://127.0.0.1:{port}/s500", {{ proxy: "direct" }});
    if (r500.ok || !r500.reached || r500.statusClass !== "5xx") throw new Error("r500 failed");

    // Windows loopback TCP SYN retries take ~1-2s before WSAECONNREFUSED; give enough headroom.
    const rErr = floatsuite.http.tryGet("http://127.0.0.1:{dead_port}/x", {{ proxy: "direct", timeoutMs: 5000 }});
    if (rErr.ok || rErr.reached || rErr.statusClass !== "error" || !rErr.error || !rErr.errorDetail) {{
      throw new Error("rErr failed");
    }}
    if (rErr.errorDetail.kind !== "connect_refused") {{
      throw new Error("expected connect_refused, got: " + JSON.stringify(rErr.errorDetail));
    }}

    // 2) proxy: "auto" tries broken upstream proxy first, then automatically falls back to direct!
    // Give enough budget for Windows loopback TCP SYN retries (~2s) before the direct fallback.
    const rAutoProxy = floatsuite.http.tryGet("http://127.0.0.1:{port}/ok", {{
      proxy: "auto",
      timeoutMs: 8000
    }});
    if (!rAutoProxy.ok || !rAutoProxy.reached || rAutoProxy.body !== "V25-OK!") {{
      throw new Error("proxy:auto failed: " + JSON.stringify(rAutoProxy.errorDetail));
    }}
    if (!Array.isArray(rAutoProxy.attempts) || rAutoProxy.attempts.length !== 2) {{
      throw new Error("expected 2 attempts for proxy:auto, got: " + JSON.stringify(rAutoProxy.attempts));
    }}
    if (rAutoProxy.attempts[0].proxy !== "upstream" || rAutoProxy.attempts[0].ok !== false ||
        rAutoProxy.attempts[0].errorKind !== "proxy_error" ||
        rAutoProxy.attempts[1].proxy !== "direct" || rAutoProxy.attempts[1].ok !== true) {{
      throw new Error("unexpected proxy:auto attempts: " + JSON.stringify(rAutoProxy.attempts));
    }}

    // 3) scheme: "auto" / fallbackPlainHttp: true detects tls_plain_http and falls back to http://!
    const rTlsErr = floatsuite.http.tryGet("https://127.0.0.1:{port}/ok", {{ proxy: "direct", timeoutMs: 1000 }});
    if (rTlsErr.reached || rTlsErr.errorDetail?.kind !== "tls_plain_http") {{
      throw new Error("expected tls_plain_http, got: " + JSON.stringify(rTlsErr.errorDetail));
    }}
    const rAutoScheme = floatsuite.http.tryGet("https://127.0.0.1:{port}/ok", {{
      proxy: "direct",
      scheme: "auto",
      timeoutMs: 2000
    }});
    if (!rAutoScheme.ok || !rAutoScheme.reached || rAutoScheme.body !== "V25-OK!" || !rAutoScheme.url.startsWith("http://")) {{
      throw new Error("scheme:auto failed: " + JSON.stringify({{ url: rAutoScheme.url, err: rAutoScheme.errorDetail }}));
    }}
    if (rAutoScheme.attempts.length !== 2 ||
        rAutoScheme.attempts[0].scheme !== "https" || rAutoScheme.attempts[0].errorKind !== "tls_plain_http" ||
        rAutoScheme.attempts[1].scheme !== "http" || !rAutoScheme.attempts[1].ok) {{
      throw new Error("unexpected scheme:auto attempts: " + JSON.stringify(rAutoScheme.attempts));
    }}

    // 4) floatsuite.data.sqlite per-plugin DB with transaction & query
    const db = eventsDb();
    db.exec("CREATE TABLE IF NOT EXISTS events (id TEXT PRIMARY KEY, host TEXT NOT NULL, score INTEGER NOT NULL)");
    db.transaction(() => {{
      for (let i = 1; i <= 5; i++) {{
        db.exec("INSERT OR REPLACE INTO events (id, host, score) VALUES (?, ?, ?)", ["e" + i, "h" + i + ".test", i * 10]);
      }}
    }});
    db.exec("DELETE FROM events WHERE id IN (SELECT id FROM events ORDER BY score ASC LIMIT 2)");
    if (db.queryOne("SELECT COUNT(*) AS c FROM events").c !== 3) throw new Error("sqlite count failed");
    const projArr = db.query("SELECT id, host FROM events ORDER BY score ASC");
    if (projArr.length !== 3 || projArr[0].id !== "e3" || projArr[0].score !== undefined) {{
      throw new Error("sqlite projection failed: " + JSON.stringify(projArr));
    }}
    const projOne = db.queryOne("SELECT id, score FROM events ORDER BY score DESC LIMIT 1");
    if (!projOne || projOne.id !== "e5" || projOne.host !== undefined) {{
      throw new Error("sqlite queryOne failed: " + JSON.stringify(projOne));
    }}

    // 5) task.spawn with ref + payload + logs ring buffer
    const spawned = floatsuite.task.spawn("v25_job", {{ target: "demo-host" }}, {{
      title: "V25 Job",
      ref: "ref-job-1"
    }});
    return {{ notify: "v25-core-ok:" + spawned.id }};
  }}
}}

export function render(ctx) {{
  // Calling floatsuite.data.sqlite(...).query inside render() works cleanly without throwing!
  const rows = floatsuite.data.exists("events.db")
    ? eventsDb().query("SELECT id, host FROM events ORDER BY score DESC")
    : [];
  return {{
    title: "SDK v2.5 Core",
    subtitle: "rows=" + rows.length + " tasks=" + ctx.tasks.length,
    body: [{{ type: "text", text: "ok" }}]
  }};
}}
"#
    );
    write_plugin_bundle(ws_dir.path(), "sdk-v25-core.plugin", &net_and_db_plugin);

    let mgr = PluginManager::new(global_dir.path().to_path_buf());
    mgr.set_workspace_data_dir(Some(data_dir));
    mgr.set_workspace_root(Some(ws_dir.path().to_path_buf()));
    // Configure broken upstream proxy to verify `proxy: "auto"` fallback!
    let mut rules = ProxyRuntimeRules::default();
    rules.upstream_proxies.push(UpstreamProxyRule {
        destination_host: "*".to_owned(),
        kind: UpstreamProxyKind::Http,
        proxy_host: "127.0.0.1".to_owned(),
        proxy_port: dead_port,
        username: String::new(),
        password: String::new(),
        enabled: true,
    });
    mgr.set_network_rules(rules);
    let rep = mgr.reload(Some(&ws_dir.path().join(".floatsuite/plugins")), &[]);
    assert_eq!(rep.loaded, 1);
    assert_eq!(rep.errors, 0);

    let outcome = mgr
        .dispatch_plugin_event(
            "sdk-v25-core",
            "run_v25_checks",
            serde_json::Value::Null,
            PluginUiContext::default(),
        )
        .expect("v25 core checks");
    let notify = outcome.effects.notify.expect("notify");
    assert!(notify.starts_with("v25-core-ok:task-"), "got: {notify}");
    let task_id = notify.strip_prefix("v25-core-ok:").unwrap().to_owned();

    // Wait for background task to complete and check ref, payload, and 50-line ring buffer logs!
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let tasks = mgr.tasks_for_plugin("sdk-v25-core");
        if let Some(t) = tasks.iter().find(|t| t.id == task_id)
            && t.status == floatsuite_plugin::PluginTaskStatus::Done
        {
            assert_eq!(t.task_ref.as_deref(), Some("ref-job-1"));
            assert_eq!(t.payload, serde_json::json!({ "target": "demo-host" }));
            assert_eq!(t.logs.len(), 50);
            assert_eq!(t.logs.first().map(String::as_str), Some("line-10"));
            assert_eq!(t.logs.last().map(String::as_str), Some("line-59"));
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for v25_job");
        thread::sleep(Duration::from_millis(15));
    }

    stop.store(true, Ordering::Release);
    let _ = srv.join();

    // 2) Declarative UI ergonomics via cpui-test::Harness:
    //    - unified event aliases (onClick / onChange / onSubmit / fallback to id)
    //    - stateKey auto-hydration & auto-persistence to .floatsuite/data/<plugin-id>/.ui-state.json
    //    - trailing "操作" header auto-rendered when no manual "actions" column, suppressed when declared!
    let ui_dir = tempfile::tempdir().expect("ui_ws");
    let ui_plugin = r#"
export const manifest = {
  id: "ui-v25-demo",
  name: "UI v2.5 Demo",
  scopes: []
};

export function onEvent(eventId, payload, ctx) {
  floatsuite.data.writeJson("last-ev.json", {
    last_ev: eventId + ":" + JSON.stringify(payload?.value ?? payload ?? null)
  });
}

export function render(ctx) {
  const evDoc = floatsuite.data.readJson("last-ev.json", {});
  const uiState = floatsuite.data.readJson(".ui-state.json", {});
  const lastEv = String(evDoc.last_ev ?? "none");
  const savedFilter = String(uiState.persisted_filter ?? "unset");
  const savedEnabled = String(uiState.persisted_toggle ?? false);
  const savedTab = String(uiState.persisted_tab ?? "t1");

  return {
    title: "UI v2.5",
    body: [
      { type: "text", text: "ev=" + lastEv },
      { type: "text", text: "st_filter=" + savedFilter },
      { type: "text", text: "st_toggle=" + savedEnabled },
      { type: "text", text: "st_tab=" + savedTab },
      { type: "button", id: "btn1", label: "别名按钮", onClick: "aliased_click" },
      { type: "input", id: "inp_sk", label: "持久输入", stateKey: "persisted_filter" },
      { type: "switch", id: "sw_sk", label: "持久开关", stateKey: "persisted_toggle", onChange: "toggle_changed" },
      {
        type: "tabs",
        id: "tabs_sk",
        stateKey: "persisted_tab",
        items: [
          { id: "t1", label: "页签一", children: [{ type: "text", text: "panel-1" }] },
          { id: "t2", label: "页签二", children: [{ type: "text", text: "panel-2" }] }
        ]
      },
      {
        type: "table",
        id: "tbl_auto_hdr",
        columns: [{ key: "host", title: "Host" }, { key: "flag", title: "Flag" }],
        rows: [
          {
            id: null,
            cells: { host: "auto.test", flag: null },
            actions: [{ id: "act_auto", label: "自动动作" }]
          }
        ]
      },
      {
        type: "table",
        id: "tbl_manual_hdr",
        columns: [{ key: "host", title: "Host2" }, { key: "actions", title: "自定义列" }],
        rows: [
          {
            id: true,
            cells: { host: "manual.test" },
            actions: [{ id: "act_man", label: "手动动作" }]
          }
        ]
      }
    ]
  };
}
"#;
    write_plugin_bundle(ui_dir.path(), "ui-v25-demo.plugin", ui_plugin);

    let mut h = Harness::with(
        Setup::new().size(1280, 960),
        FloatSuiteApp::new_headless_for_test(Some(ui_dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();
    let bundle_path = ui_dir
        .path()
        .join(".floatsuite")
        .join("plugins")
        .join("ui-v25-demo.plugin");
    h.app.open_plugin_bundle_tab(bundle_path);

    // Wait for initial render and verify trailing "操作" header appears ONCE (only for tbl_auto_hdr,
    // NOT duplicated on tbl_manual_hdr which declared its own "actions" column "自定义列").
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "auto.test").is_some()
            && h.find(Role::Label, "manual.test").is_some()
            && h.find(Role::Label, "操作").is_some()
            && h.find(Role::Label, "自定义列").is_some()
    });
    assert_eq!(
        h.all(Role::Label)
            .iter()
            .filter(|el| el.name() == Some("操作"))
            .count(),
        1,
        "only the table without manual 'actions' column should auto-render '操作' header"
    );

    // 1) Button onClick alias fires "aliased_click"
    h.click(Role::Button, "别名按钮");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "ev=aliased_click:null").is_some()
    });

    // 2) Switch stateKey + onChange persists to floatsuite.state AND fires "toggle_changed"
    h.click(Role::Switch, "持久开关");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "st_toggle=true").is_some()
            && h.find(Role::Label, "ev=toggle_changed:true").is_some()
    });

    // 3) Tabs stateKey persists active tab to floatsuite.state AND falls back event to id ("tabs_sk")
    h.click(Role::Button, "页签二");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "panel-2").is_some()
            && h.find(Role::Label, "st_tab=t2").is_some()
            && h.find(Role::Label, "ev=tabs_sk:\"t2\"").is_some()
    });

    // 4) Input stateKey persists automatically to floatsuite.state even without changeEvent!
    h.click(Role::TextInput, "持久输入");
    h.type_text("hello-v25");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Label, "st_filter=hello-v25").is_some()
    });
}

#[test]
fn all_four_builtin_plugins_render_and_interact_cleanly_in_cpui_harness() {
    use floatsuite_core::builtin_plugins::{builtin_plugins, extract_builtin_plugin};

    let ws_dir = tempfile::tempdir().expect("tempdir");
    let plugins_dir = ws_dir.path().join(".floatsuite").join("plugins");
    fs::create_dir_all(&plugins_dir).expect("mkdir plugins");

    let specs = builtin_plugins();
    assert_eq!(specs.len(), 4, "expected 4 built-in plugins");
    for spec in specs {
        let dest = plugins_dir.join(&spec.bundle_name);
        extract_builtin_plugin(spec, &dest, None).expect("extract builtin plugin");
    }

    let mut h = Harness::with(
        Setup::new().size(1280, 860),
        FloatSuiteApp::new_headless_for_test(Some(ws_dir.path().to_path_buf())),
    );
    h.app.trust_current_workspace();

    pump_until(&mut h, Duration::from_secs(8), |h| {
        h.app.plugins.list.len() == 4
            && h.app
                .plugins
                .list
                .iter()
                .all(|p| matches!(p.status, floatsuite_plugin::PluginStatus::Loaded))
    });

    // Open and render all 4 built-in plugin pages cleanly in cpui with zero render errors.
    for spec in specs {
        let bundle_path = plugins_dir.join(&spec.bundle_name);
        h.app.open_plugin_bundle_tab(bundle_path);
        let id = spec.id.clone();
        pump_until(&mut h, Duration::from_secs(8), |h| {
            h.app
                .plugin_pages
                .get(&id)
                .is_some_and(|st| st.page.is_some() && st.error.is_none())
        });
        let page_st = h.app.plugin_pages.get(&id).expect("plugin page state");
        assert!(
            page_st.error.is_none(),
            "built-in plugin {} had render error: {:?}",
            id,
            page_st.error
        );
        h.frame();
    }

    // Smoke-test interactive New Job dialog inside `js-backend-mapper` (open + close via Esc).
    h.app
        .open_plugin_bundle_tab(plugins_dir.join("js-backend-mapper.plugin"));
    h.frame();
    assert!(
        h.find(Role::Button, "新建任务").is_some(),
        "js-backend-mapper must expose 新建任务 button"
    );
    h.click(Role::Button, "新建任务");
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Button, "创建并开始测绘").is_some()
    });
    h.key(cpui::Key::Escape);
    pump_until(&mut h, Duration::from_secs(5), |h| {
        h.find(Role::Button, "创建并开始测绘").is_none()
    });
}
