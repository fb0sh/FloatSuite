use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpui_test::{Harness, Role, Setup};
use floatsuite_app::FloatSuiteApp;
use floatsuite_core::plugin_data::PluginDataStore;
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
    let data_db = Arc::new(
        PluginDataStore::open(&ws_dir.path().join("data.db")).expect("open plugin data db"),
    );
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

    // 11) state.update / inc / getOrSet
    const v0 = floatsuite.state.getOrSet("cfg", {{ count: 10 }});
    const v1 = floatsuite.state.update("cfg", (c) => ({{ count: c.count + 5 }}));
    const n1 = floatsuite.state.inc("hits", 3);
    const n2 = floatsuite.state.inc("hits");
    if (v0.count !== 10 || v1.count !== 15 || n1 !== 3 || n2 !== 4) throw new Error("state helpers failed");

    // 12) db.table() typed CRUD
    const tbl = floatsuite.db.table("findings", {{
      columns: {{ id: "TEXT PRIMARY KEY", host: "TEXT NOT NULL", score: "INTEGER NOT NULL" }},
      indexes: ["host"]
    }});
    tbl.insert({{ id: "f1", host: "a.test", score: 50 }});
    tbl.upsert({{ id: "f1", host: "a.test", score: 80 }});
    tbl.insert({{ id: "f2", host: "b.test", score: 95 }});
    tbl.update({{ id: "f2" }}, {{ score: 99 }});
    if (tbl.count() !== 2) throw new Error("db.table count failed");
    const top = tbl.find({{ orderBy: "score DESC", limit: 1 }});
    if (top[0].id !== "f2" || top[0].score !== 99) throw new Error("db.table find failed");
    const one = tbl.findOne({{ host: "a.test" }});
    if (!one || one.score !== 80) throw new Error("db.table findOne failed");
    const rawQ = tbl.query("SELECT COUNT(*) AS c FROM $table WHERE score >= ?", [90]);
    if (rawQ[0].c !== 1) throw new Error("db.table query $table failed");
    tbl.delete({{ id: "f1" }});
    if (tbl.count() !== 1) throw new Error("db.table delete failed");
    tbl.clear();
    if (tbl.count() !== 0) throw new Error("db.table clear failed");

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
    mgr.set_workspace_data_store(Some(data_db));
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

export function onEvent(eventId, payload, ctx) {
  if (eventId === "wipe_all") {
    floatsuite.state.inc("wiped", 1);
  } else if (eventId === "row_inspect") {
    floatsuite.state.set("lastAction", "inspect:" + payload.id);
  } else if (eventId === "row_remove") {
    floatsuite.state.set("lastAction", "remove:" + payload.id);
  } else if (eventId === "live_filter") {
    floatsuite.state.set("filter", payload.value || "");
  } else if (eventId === "spawn_job") {
    floatsuite.task.spawn("demo_job", {}, { title: "Demo Job" });
  }
}

export function render(ctx) {
  const wiped = floatsuite.state.get("wiped", 0);
  const lastAction = floatsuite.state.get("lastAction", "none");
  const filter = String(floatsuite.state.get("filter", "")).toLowerCase();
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
