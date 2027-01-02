use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, unbounded};
use floatsuite_core::ca::CaAuthority;
use floatsuite_core::http_wire::{
    MAX_CAPTURE_BODY_BYTES, RequestBody, read_raw_request, read_raw_response, split_head_and_body,
};
use floatsuite_core::storage::{HistoryFilter, HistoryStore};
use floatsuite_proxy::{
    InterceptDecision, InterceptDirection, InterceptedRequest, ProxyConfig, ProxyEvent,
    ProxyHandle, ProxyPluginHook, start_proxy,
};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const TEST_TIMEOUT: Duration = Duration::from_secs(15);

struct TestEnv {
    _dir: tempfile::TempDir,
    store: Arc<HistoryStore>,
    proxy: ProxyHandle,
    events: Receiver<ProxyEvent>,
    wakes: Arc<AtomicUsize>,
}

async fn setup_proxy() -> TestEnv {
    setup_proxy_with_hook(None).await
}

async fn setup_proxy_with_hook(plugin_hook: Option<Arc<dyn ProxyPluginHook>>) -> TestEnv {
    let dir = tempfile::tempdir().expect("tempdir");
    let ca = Arc::new(CaAuthority::load_or_generate(&dir.path().join("ca")).expect("load ca"));
    let store = Arc::new(HistoryStore::open(&dir.path().join("history.sqlite")).expect("open db"));
    let (tx, rx) = unbounded();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let wake = Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::Relaxed);
    });

    let proxy = start_proxy(
        ProxyConfig {
            listen_addr: "127.0.0.1:0".to_string(),
            strict_upstream_tls: false,
            plugin_hook,
            rules: Default::default(),
            ..Default::default()
        },
        ca,
        Arc::clone(&store),
        tx,
        wake,
    )
    .await
    .expect("start proxy");

    TestEnv {
        _dir: dir,
        store,
        proxy,
        events: rx,
        wakes,
    }
}

fn setup_ca_and_store() -> (tempfile::TempDir, Arc<CaAuthority>, Arc<HistoryStore>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let ca = Arc::new(CaAuthority::load_or_generate(&dir.path().join("ca")).expect("load ca"));
    let store = Arc::new(HistoryStore::open(&dir.path().join("history.sqlite")).expect("open db"));
    (dir, ca, store)
}

struct EventLog {
    rx: Receiver<ProxyEvent>,
    seen: Vec<ProxyEvent>,
}

impl EventLog {
    fn new(rx: Receiver<ProxyEvent>) -> Self {
        Self {
            rx,
            seen: Vec::new(),
        }
    }

    fn drain(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            self.seen.push(ev);
        }
    }

    async fn wait_for<F>(&mut self, mut pred: F) -> ProxyEvent
    where
        F: FnMut(&ProxyEvent) -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            self.drain();
            if let Some(ev) = self.seen.iter().find(|ev| pred(ev)) {
                return ev.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for matching ProxyEvent; seen {} events: {:?}",
                self.seen.len(),
                self.seen
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_count<F>(&mut self, expected: usize, mut pred: F)
    where
        F: FnMut(&ProxyEvent) -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            self.drain();
            let count = self.seen.iter().filter(|ev| pred(ev)).count();
            if count >= expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {expected} matching ProxyEvents (got {count}); seen: {:?}",
                self.seen
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn client_config_trusting_ca(ca_der: &[u8]) -> Arc<ClientConfig> {
    floatsuite_core::ca::ensure_crypto_provider();
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(ca_der.to_vec()))
        .expect("add ca root");
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("safe TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

fn header_value(raw_head: &[u8], name: &str) -> Option<String> {
    let s = std::str::from_utf8(raw_head).ok()?;
    for line in s.split('\n').skip(1) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

async fn send_connect(stream: &mut BufReader<TcpStream>, target: &str) {
    let req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    stream
        .get_mut()
        .write_all(req.as_bytes())
        .await
        .expect("write CONNECT");
    stream.get_mut().flush().await.expect("flush CONNECT");

    let mut head = Vec::new();
    loop {
        let mut line = String::new();
        let n = stream.read_line(&mut line).await.expect("read CONNECT line");
        assert!(n > 0, "unexpected EOF waiting for CONNECT 200");
        if line == "\r\n" || line == "\n" {
            break;
        }
        head.push(line);
    }
    assert!(
        head.first()
            .is_some_and(|l| l.starts_with("HTTP/1.1 200 ")),
        "expected 200 Connection Established, got {head:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_http_capture_and_history_persistence() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for i in 0..2 {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut reader = BufReader::new(sock);
                let (req, truncated) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req")
                    .expect("some req");
                assert!(!truncated);
                captured.push(req);

                let body = if i == 0 {
                    br#"{"kind":"get"}"#.as_slice()
                } else {
                    br#"{"kind":"post"}"#.as_slice()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                reader
                    .get_mut()
                    .write_all(resp.as_bytes())
                    .await
                    .expect("write resp head");
                reader.get_mut().write_all(body).await.expect("write resp body");
                reader.get_mut().flush().await.expect("flush resp");
            }
            captured
        });

        let env = setup_proxy().await;
        let mut log = EventLog::new(env.events);
        let first_ev = log.wait_for(|ev| matches!(ev, ProxyEvent::Started(_))).await;
        assert_eq!(first_ev, ProxyEvent::Started(env.proxy.listen_addr));

        // Request 1: GET with absolute-form target, Proxy-Connection, and mixed-case header ordering.
        {
            let sock = TcpStream::connect(env.proxy.listen_addr)
                .await
                .expect("connect proxy");
            let mut reader = BufReader::new(sock);
            let raw = format!(
                "GET http://127.0.0.1:{mock_port}/items?a=1&b=2 HTTP/1.1\r\n\
                 X-CaSe-Test:  KeepMe \r\n\
                 Proxy-Connection: keep-alive\r\n\
                 Host: 127.0.0.1:{mock_port}\r\n\
                 Connection: close\r\n\r\n"
            );
            reader.get_mut().write_all(raw.as_bytes()).await.expect("write get");
            reader.get_mut().flush().await.expect("flush get");

            let resp = read_raw_response(&mut reader, "GET", MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read get resp");
            assert_eq!(resp.status_code, 200);
            assert_eq!(resp.body, br#"{"kind":"get"}"#);
        }

        // Wait for Request 1's async history insert before issuing Request 2 so ordering is deterministic.
        log.wait_count(1, |ev| matches!(ev, ProxyEvent::HistoryAdded(_)))
            .await;

        // Request 2: POST with body.
        {
            let sock = TcpStream::connect(env.proxy.listen_addr)
                .await
                .expect("connect proxy");
            let mut reader = BufReader::new(sock);
            let body = b"hello=world";
            let raw = format!(
                "POST http://127.0.0.1:{mock_port}/submit HTTP/1.1\r\n\
                 Host: 127.0.0.1:{mock_port}\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                body.len()
            );
            reader.get_mut().write_all(raw.as_bytes()).await.expect("write post head");
            reader.get_mut().write_all(body).await.expect("write post body");
            reader.get_mut().flush().await.expect("flush post");

            let resp = read_raw_response(&mut reader, "POST", MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read post resp");
            assert_eq!(resp.status_code, 200);
            assert_eq!(resp.body, br#"{"kind":"post"}"#);
        }

        let captured = server.await.expect("server join");
        assert_eq!(captured[0].target, "/items?a=1&b=2");
        let head0 = std::str::from_utf8(&captured[0].raw_head).expect("utf8 head0");
        assert!(head0.contains("X-CaSe-Test:  KeepMe "));
        assert!(!head0.to_ascii_lowercase().contains("proxy-connection"));
        let case_pos = head0.find("X-CaSe-Test:").expect("case header");
        let host_pos = head0.find("Host:").expect("host header");
        assert!(case_pos < host_pos, "header order must be preserved");
        assert_eq!(captured[1].target, "/submit");
        assert_eq!(captured[1].body, b"hello=world");

        log.wait_count(2, |ev| matches!(ev, ProxyEvent::HistoryAdded(_)))
            .await;
        assert!(env.wakes.load(Ordering::Relaxed) >= 2);

        let summaries = env
            .store
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query summaries");
        assert_eq!(summaries.len(), 2);
        assert!(summaries[0].id > summaries[1].id);

        let s_post = &summaries[0];
        assert_eq!(s_post.method, "POST");
        assert_eq!(s_post.path, "/submit");
        let d_post = env
            .store
            .get_detail(s_post.id)
            .expect("get detail post")
            .expect("exists");
        let (_, d_post_req_body) = split_head_and_body(&d_post.request_raw).expect("split req");
        assert_eq!(d_post_req_body, b"hello=world");

        let s_get = &summaries[1];
        assert_eq!(s_get.scheme, "http");
        assert_eq!(s_get.host, "127.0.0.1");
        assert_eq!(s_get.port, mock_port);
        assert_eq!(s_get.method, "GET");
        assert_eq!(s_get.path, "/items");
        assert_eq!(s_get.query, "a=1&b=2");
        assert_eq!(s_get.status_code, 200);
        assert!(!s_get.tls);
        assert!(!s_get.edited);
        assert!(!s_get.truncated);

        let d_get = env
            .store
            .get_detail(s_get.id)
            .expect("get detail get")
            .expect("exists");
        let (d_get_req_head, _) = split_head_and_body(&d_get.request_raw).expect("split get req");
        assert!(
            std::str::from_utf8(d_get_req_head)
                .expect("utf8")
                .contains("X-CaSe-Test:  KeepMe ")
        );
        let (_, d_get_resp_body) =
            split_head_and_body(&d_get.response_raw).expect("split get resp");
        assert_eq!(d_get_resp_body, br#"{"kind":"get"}"#);

        env.proxy.stop().await;
        log.wait_for(|ev| matches!(ev, ProxyEvent::Stopped)).await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_connect_mitm_with_dynamic_leaf_cert() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let (_dir, ca, store) = setup_ca_and_store();
        let server_ca_dir = tempfile::tempdir().expect("server ca dir");
        let server_ca = CaAuthority::load_or_generate(server_ca_dir.path()).expect("server ca");
        let acceptor = TlsAcceptor::from(
            server_ca
                .server_config_for_host("localhost")
                .expect("upstream leaf cert"),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tls mock");
        let mock_port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept tls");
            let tls = acceptor.accept(tcp).await.expect("tls accept");
            let mut reader = BufReader::new(tls);

            let (req1, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req1")
                .expect("some req1");
            assert_eq!(req1.target, "/no-content");
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 204 No Content\r\nX-Empty: yes\r\n\r\n")
                .await
                .expect("write 204");
            reader.get_mut().flush().await.expect("flush 204");

            let (req2, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req2")
                .expect("some req2");
            assert_eq!(req2.target, "/chunked");
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\n\
                      Content-Type: text/plain\r\n\
                      Transfer-Encoding: chunked\r\n\
                      Connection: close\r\n\r\n\
                      6\r\nhello \r\n8\r\nchunked!\r\n0\r\n\r\n",
                )
                .await
                .expect("write chunked");
            reader.get_mut().flush().await.expect("flush chunked");
        });

        let (tx, rx) = unbounded();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_string(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules: Default::default(),
                ..Default::default()
            },
            Arc::clone(&ca),
            Arc::clone(&store),
            tx,
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .await
        .expect("start proxy");

        let tcp = TcpStream::connect(proxy.listen_addr)
            .await
            .expect("connect proxy");
        let mut plain = BufReader::new(tcp);
        send_connect(&mut plain, &format!("localhost:{mock_port}")).await;

        let connector = TlsConnector::from(client_config_trusting_ca(ca.ca_cert_der()));
        let sni = ServerName::try_from("localhost".to_string()).expect("sni");
        let tls = connector
            .connect(sni, plain)
            .await
            .expect("client TLS handshake trusting proxy CA");
        let mut tls_reader = BufReader::new(tls);

        // Keep-alive request 1: 204 No Content.
        let r1 = format!("GET /no-content HTTP/1.1\r\nHost: localhost:{mock_port}\r\n\r\n");
        tls_reader
            .get_mut()
            .write_all(r1.as_bytes())
            .await
            .expect("write r1");
        tls_reader.get_mut().flush().await.expect("flush r1");
        let resp1 = read_raw_response(&mut tls_reader, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp1");
        assert_eq!(resp1.status_code, 204);
        assert!(resp1.body.is_empty());

        // Keep-alive request 2: chunked 200 OK.
        let r2 = format!(
            "GET /chunked HTTP/1.1\r\nHost: localhost:{mock_port}\r\nConnection: close\r\n\r\n"
        );
        tls_reader
            .get_mut()
            .write_all(r2.as_bytes())
            .await
            .expect("write r2");
        tls_reader.get_mut().flush().await.expect("flush r2");
        let resp2 = read_raw_response(&mut tls_reader, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp2");
        assert_eq!(resp2.status_code, 200);
        assert!(resp2.is_chunked);
        assert_eq!(resp2.body, b"hello chunked!");

        server.await.expect("tls mock join");

        let mut log = EventLog::new(rx);
        log.wait_count(2, |ev| matches!(ev, ProxyEvent::HistoryAdded(_)))
            .await;

        let summaries = store
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query summaries");
        assert_eq!(summaries.len(), 2);
        assert!(summaries[0].id > summaries[1].id);
        assert!(summaries.iter().all(|s| s.tls && s.scheme == "https"));
        assert_eq!(summaries[0].path, "/chunked");
        assert_eq!(summaries[0].status_code, 200);
        assert_eq!(summaries[1].host, "localhost");
        assert_eq!(summaries[1].port, mock_port);
        assert_eq!(summaries[1].path, "/no-content");
        assert_eq!(summaries[1].status_code, 204);

        let d_chunked = store
            .get_detail(summaries[0].id)
            .expect("get detail")
            .expect("exists");
        let (_, resp_body) = split_head_and_body(&d_chunked.response_raw).expect("split resp");
        assert_eq!(resp_body, b"hello chunked!");

        proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intercept_modify_forward_drop_and_auto_flush_on_disable() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            let mut seen = HashMap::new();
            for _ in 0..2 {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req")
                    .expect("some req");
                let path = req.target.clone();
                let injected = header_value(&req.raw_head, "x-injected");
                let body = req.body.clone();
                seen.insert(path.clone(), (injected, body));

                let reply = format!("ok:{path}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                reader
                    .get_mut()
                    .write_all(resp.as_bytes())
                    .await
                    .expect("write resp");
                reader.get_mut().flush().await.expect("flush resp");
            }
            seen
        });

        let env = setup_proxy().await;
        let mut log = EventLog::new(env.events);
        env.proxy.intercept.set_enabled(true);
        assert!(env.proxy.intercept.is_enabled());

        let proxy_addr = env.proxy.listen_addr;
        let spawn_client = |path: &'static str, send_chunked: bool| {
            tokio::spawn(async move {
                let sock = TcpStream::connect(proxy_addr).await.expect("connect");
                let mut reader = BufReader::new(sock);
                let raw = if send_chunked {
                    format!(
                        "POST http://127.0.0.1:{mock_port}{path} HTTP/1.1\r\n\
                         Host: 127.0.0.1:{mock_port}\r\n\
                         Transfer-Encoding: chunked\r\n\
                         Connection: close\r\n\r\n\
                         4\r\norig\r\n0\r\n\r\n"
                    )
                } else {
                    format!(
                        "GET http://127.0.0.1:{mock_port}{path} HTTP/1.1\r\n\
                         Host: 127.0.0.1:{mock_port}\r\n\
                         Connection: close\r\n\r\n"
                    )
                };
                reader
                    .get_mut()
                    .write_all(raw.as_bytes())
                    .await
                    .expect("write req");
                reader.get_mut().flush().await.expect("flush req");

                let mut resp = Vec::new();
                reader.read_to_end(&mut resp).await.expect("read to end");
                resp
            })
        };

        let c1 = spawn_client("/one", true);
        let c2 = spawn_client("/two", false);
        let c3 = spawn_client("/three", false);

        log.wait_count(3, |ev| matches!(ev, ProxyEvent::InterceptQueued(_)))
            .await;
        let mut queued: HashMap<String, InterceptedRequest> = HashMap::new();
        for ev in &log.seen {
            if let ProxyEvent::InterceptQueued(req) = ev {
                let first_line = req.head_text.lines().next().unwrap_or("").to_string();
                queued.insert(first_line, req.clone());
            }
        }
        assert_eq!(env.proxy.intercept.pending_ids().len(), 3);

        let req1 = queued
            .iter()
            .find(|(k, _)| k.contains("/one"))
            .expect("queued /one")
            .1;
        let req2 = queued
            .iter()
            .find(|(k, _)| k.contains("/two"))
            .expect("queued /two")
            .1;
        let req3 = queued
            .iter()
            .find(|(k, _)| k.contains("/three"))
            .expect("queued /three")
            .1;
        assert!(req1.was_chunked);
        assert_eq!(req1.body, RequestBody::Utf8("orig".to_string()));

        // #1: Modify header + body with auto_content_length = true (strips Transfer-Encoding: chunked).
        let modified_head = format!("{}\r\nX-Injected: yes", req1.head_text);
        assert!(env.proxy.intercept.decide(
            req1.id,
            InterceptDecision::ForwardModified {
                head_text: modified_head,
                body: RequestBody::Utf8("modified-body".to_string()),
                auto_content_length: true,
                target_override: None,
                intercept_response: false,
            },
        ));
        let r1 = c1.await.expect("c1 join");
        assert!(String::from_utf8_lossy(&r1).ends_with("ok:/one"));
        log.wait_for(|ev| *ev == ProxyEvent::InterceptResolved(req1.id))
            .await;

        // #2: Drop -> connection closed with no response bytes.
        assert!(env.proxy.intercept.decide(req2.id, InterceptDecision::Drop));
        let r2 = c2.await.expect("c2 join");
        assert!(r2.is_empty(), "dropped request should close without response, got {r2:?}");
        log.wait_for(|ev| *ev == ProxyEvent::InterceptResolved(req2.id))
            .await;

        // #3: Disable Intercept -> auto-flushes #3 immediately with ForwardOriginal.
        env.proxy.intercept.set_enabled(false);
        assert!(!env.proxy.intercept.is_enabled());
        assert!(env.proxy.intercept.pending_ids().is_empty());
        let r3 = c3.await.expect("c3 join");
        assert!(String::from_utf8_lossy(&r3).ends_with("ok:/three"));
        log.wait_for(|ev| *ev == ProxyEvent::InterceptResolved(req3.id))
            .await;

        let seen = server.await.expect("mock join");
        assert_eq!(seen.len(), 2);
        let (inj1, body1) = seen.get("/one").expect("server saw /one");
        assert_eq!(inj1.as_deref(), Some("yes"));
        assert_eq!(body1, b"modified-body");
        assert!(seen.contains_key("/three"));
        assert!(!seen.contains_key("/two"));

        log.wait_count(2, |ev| matches!(ev, ProxyEvent::HistoryAdded(_)))
            .await;
        let summaries = env
            .store
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query");
        assert_eq!(summaries.len(), 2);
        let s_one = summaries.iter().find(|s| s.path == "/one").expect("s_one");
        let s_three = summaries
            .iter()
            .find(|s| s.path == "/three")
            .expect("s_three");
        assert!(s_one.edited);
        assert!(!s_three.edited);

        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_request_bypasses_intercept_and_records_truncated() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let total_len: usize = 11 * 1024 * 1024;
        let payload: Vec<u8> = (0..total_len).map(|i| (i % 251) as u8).collect();
        let expected_cl = payload.clone();
        let expected_chunked = payload.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            for (idx, expected) in [expected_cl, expected_chunked].into_iter().enumerate() {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut reader = BufReader::new(sock);
                let (req, truncated) = read_raw_request(&mut reader, total_len + 1024)
                    .await
                    .expect("read oversized req")
                    .expect("some req");
                assert!(!truncated, "upstream must receive full body");
                assert_eq!(
                    req.body.len(),
                    total_len,
                    "request {idx} upstream body length mismatch"
                );
                assert_eq!(req.body, expected, "request {idx} upstream payload corrupted");

                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await
                    .expect("write resp");
                reader.get_mut().flush().await.expect("flush resp");
            }
        });

        let env = setup_proxy().await;
        env.proxy.intercept.set_enabled(true);

        // 1. Oversized Content-Length POST (11 MiB).
        {
            let sock = TcpStream::connect(env.proxy.listen_addr)
                .await
                .expect("connect");
            let mut reader = BufReader::new(sock);
            let head = format!(
                "POST http://127.0.0.1:{mock_port}/upload-cl HTTP/1.1\r\n\
                 Host: 127.0.0.1:{mock_port}\r\n\
                 Content-Length: {total_len}\r\n\
                 Connection: close\r\n\r\n"
            );
            reader.get_mut().write_all(head.as_bytes()).await.expect("write head");
            reader.get_mut().write_all(&payload).await.expect("write payload");
            reader.get_mut().flush().await.expect("flush");
            let resp = read_raw_response(&mut reader, "POST", MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read resp");
            assert_eq!(resp.status_code, 200);
            assert_eq!(resp.body, b"ok");
        }

        // 2. Oversized chunked POST (11 MiB split across 6 MiB + 5 MiB chunks).
        {
            let sock = TcpStream::connect(env.proxy.listen_addr)
                .await
                .expect("connect");
            let mut reader = BufReader::new(sock);
            let head = format!(
                "POST http://127.0.0.1:{mock_port}/upload-chunked HTTP/1.1\r\n\
                 Host: 127.0.0.1:{mock_port}\r\n\
                 Transfer-Encoding: chunked\r\n\
                 Connection: close\r\n\r\n"
            );
            reader.get_mut().write_all(head.as_bytes()).await.expect("write head");
            let first_chunk = &payload[..6 * 1024 * 1024];
            let second_chunk = &payload[6 * 1024 * 1024..];
            reader
                .get_mut()
                .write_all(format!("{:x}\r\n", first_chunk.len()).as_bytes())
                .await
                .expect("write c1 len");
            reader.get_mut().write_all(first_chunk).await.expect("write c1");
            reader.get_mut().write_all(b"\r\n").await.expect("write c1 crlf");
            reader
                .get_mut()
                .write_all(format!("{:x}\r\n", second_chunk.len()).as_bytes())
                .await
                .expect("write c2 len");
            reader.get_mut().write_all(second_chunk).await.expect("write c2");
            reader.get_mut().write_all(b"\r\n0\r\n\r\n").await.expect("write end chunk");
            reader.get_mut().flush().await.expect("flush");
            let resp = read_raw_response(&mut reader, "POST", MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read resp");
            assert_eq!(resp.status_code, 200);
            assert_eq!(resp.body, b"ok");
        }

        server.await.expect("server join");

        let mut log = EventLog::new(env.events);
        log.wait_count(2, |ev| matches!(ev, ProxyEvent::HistoryAdded(_)))
            .await;
        let saw_queued = log
            .seen
            .iter()
            .any(|ev| matches!(ev, ProxyEvent::InterceptQueued(_)));
        assert!(
            !saw_queued,
            "oversized requests must bypass Intercept without emitting InterceptQueued"
        );
        assert!(env.proxy.intercept.pending_ids().is_empty());

        let summaries = env
            .store
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query summaries");
        assert_eq!(summaries.len(), 2);
        assert!(summaries.iter().all(|s| s.truncated));
        for summary in &summaries {
            let detail = env
                .store
                .get_detail(summary.id)
                .expect("get detail")
                .expect("detail exists");
            assert!(detail.request_raw.len() <= MAX_CAPTURE_BODY_BYTES);
            let (_, stored_body) = split_head_and_body(&detail.request_raw).expect("split req");
            assert_eq!(stored_body, &payload[..stored_body.len()]);
        }

        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_tls_connect_and_http_101_upgrade_tunnel_transparently() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        // Sub-case A: Non-TLS CONNECT tunnel ("PING\n" -> "PONG\n").
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
        let echo_port = echo_listener.local_addr().expect("addr").port();
        let echo_server = tokio::spawn(async move {
            let (sock, _) = echo_listener.accept().await.expect("accept echo");
            let mut reader = BufReader::new(sock);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read PING");
            assert_eq!(line, "PING\n");
            reader.get_mut().write_all(b"PONG\n").await.expect("write PONG");
            reader.get_mut().flush().await.expect("flush PONG");
        });

        // Sub-case B: HTTP 101 Switching Protocols bidirectional tunnel.
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
        let ws_port = ws_listener.local_addr().expect("addr").port();
        let ws_server = tokio::spawn(async move {
            let (sock, _) = ws_listener.accept().await.expect("accept ws");
            let mut reader = BufReader::new(sock);
            let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read upgrade req")
                .expect("some req");
            assert_eq!(req.target, "/ws");
            assert_eq!(
                header_value(&req.raw_head, "upgrade").as_deref(),
                Some("websocket")
            );
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\n\
                      Upgrade: websocket\r\n\
                      Connection: Upgrade\r\n\r\n",
                )
                .await
                .expect("write 101");
            reader.get_mut().flush().await.expect("flush 101");

            let mut frame = [0u8; 7];
            reader.read_exact(&mut frame).await.expect("read raw frame");
            assert_eq!(&frame, &[0x81, 0x05, b'h', b'e', b'l', b'l', b'o']);
            reader
                .get_mut()
                .write_all(&[0x81, 0x05, b'w', b'o', b'r', b'l', b'd'])
                .await
                .expect("write raw reply frame");
            reader.get_mut().flush().await.expect("flush reply frame");
        });

        let env = setup_proxy().await;

        // Exercise A.
        {
            let sock = TcpStream::connect(env.proxy.listen_addr)
                .await
                .expect("connect proxy");
            let mut reader = BufReader::new(sock);
            send_connect(&mut reader, &format!("127.0.0.1:{echo_port}")).await;
            reader.get_mut().write_all(b"PING\n").await.expect("write PING");
            reader.get_mut().flush().await.expect("flush PING");
            let mut reply = String::new();
            reader.read_line(&mut reply).await.expect("read PONG");
            assert_eq!(reply, "PONG\n");
        }
        echo_server.await.expect("echo join");

        // Exercise B.
        {
            let sock = TcpStream::connect(env.proxy.listen_addr)
                .await
                .expect("connect proxy");
            let mut reader = BufReader::new(sock);
            let req = format!(
                "GET http://127.0.0.1:{ws_port}/ws HTTP/1.1\r\n\
                 Host: 127.0.0.1:{ws_port}\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\r\n"
            );
            reader.get_mut().write_all(req.as_bytes()).await.expect("write ws req");
            reader.get_mut().flush().await.expect("flush ws req");

            let resp = read_raw_response(&mut reader, "GET", MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read 101");
            assert_eq!(resp.status_code, 101);
            assert!(resp.is_upgrade_101);

            reader
                .get_mut()
                .write_all(&[0x81, 0x05, b'h', b'e', b'l', b'l', b'o'])
                .await
                .expect("write client frame");
            reader.get_mut().flush().await.expect("flush client frame");

            let mut reply = [0u8; 7];
            reader.read_exact(&mut reply).await.expect("read server frame");
            assert_eq!(&reply, &[0x81, 0x05, b'w', b'o', b'r', b'l', b'd']);
        }
        ws_server.await.expect("ws join");

        let mut log = EventLog::new(env.events);
        let ev = log
            .wait_for(|ev| matches!(ev, ProxyEvent::HistoryAdded(_)))
            .await;
        if let ProxyEvent::HistoryAdded(summary) = ev {
            assert_eq!(summary.status_code, 101);
            assert_eq!(summary.path, "/ws");
        } else {
            unreachable!();
        }

        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_response_streams_intact_and_records_truncated() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let total_len: usize = 11 * 1024 * 1024;
        let payload: Vec<u8> = (0..total_len).map(|i| (i % 251) as u8).collect();
        let server_payload = payload.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            for mode in ["cl", "chunked", "eof"] {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req")
                    .expect("some req");
                assert_eq!(req.target, format!("/download-{mode}"));

                match mode {
                    "cl" => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\n\
                             Content-Type: application/octet-stream\r\n\
                             Content-Length: {total_len}\r\n\
                             Connection: close\r\n\r\n"
                        );
                        reader
                            .get_mut()
                            .write_all(head.as_bytes())
                            .await
                            .expect("write cl head");
                        reader
                            .get_mut()
                            .write_all(&server_payload)
                            .await
                            .expect("write cl body");
                    }
                    "chunked" => {
                        let head = concat!(
                            "HTTP/1.1 200 OK\r\n",
                            "Content-Type: application/octet-stream\r\n",
                            "Transfer-Encoding: chunked\r\n",
                            "Connection: close\r\n\r\n",
                        );
                        reader
                            .get_mut()
                            .write_all(head.as_bytes())
                            .await
                            .expect("write chunked head");
                        let c1 = &server_payload[..6 * 1024 * 1024];
                        let c2 = &server_payload[6 * 1024 * 1024..];
                        for chunk in [c1, c2] {
                            reader
                                .get_mut()
                                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                                .await
                                .expect("write chunk len");
                            reader
                                .get_mut()
                                .write_all(chunk)
                                .await
                                .expect("write chunk body");
                            reader
                                .get_mut()
                                .write_all(b"\r\n")
                                .await
                                .expect("write chunk crlf");
                        }
                        reader
                            .get_mut()
                            .write_all(b"0\r\n\r\n")
                            .await
                            .expect("write end chunk");
                    }
                    "eof" => {
                        let head = concat!(
                            "HTTP/1.1 200 OK\r\n",
                            "Content-Type: application/octet-stream\r\n",
                            "Connection: close\r\n\r\n",
                        );
                        reader
                            .get_mut()
                            .write_all(head.as_bytes())
                            .await
                            .expect("write eof head");
                        reader
                            .get_mut()
                            .write_all(&server_payload)
                            .await
                            .expect("write eof body");
                    }
                    _ => unreachable!(),
                }
                reader.get_mut().flush().await.expect("flush resp");
            }
        });

        let env = setup_proxy().await;

        for (mode, expect_chunked) in [("cl", false), ("chunked", true), ("eof", false)] {
            let sock = TcpStream::connect(env.proxy.listen_addr)
                .await
                .expect("connect proxy");
            let mut reader = BufReader::new(sock);
            let req = format!(
                "GET http://127.0.0.1:{mock_port}/download-{mode} HTTP/1.1\r\n\
                 Host: 127.0.0.1:{mock_port}\r\n\
                 Connection: close\r\n\r\n"
            );
            reader
                .get_mut()
                .write_all(req.as_bytes())
                .await
                .expect("write req");
            reader.get_mut().flush().await.expect("flush req");

            let resp = read_raw_response(&mut reader, "GET", total_len + 1024)
                .await
                .expect("read full oversized response");
            assert_eq!(resp.status_code, 200, "mode {mode}");
            assert!(!resp.truncated, "mode {mode} client response must not truncate");
            assert_eq!(resp.is_chunked, expect_chunked, "mode {mode}");
            assert_eq!(resp.body.len(), total_len, "mode {mode} length mismatch");
            assert_eq!(resp.body, payload, "mode {mode} payload corrupted");
        }

        server.await.expect("server join");

        let mut log = EventLog::new(env.events);
        log.wait_count(3, |ev| matches!(ev, ProxyEvent::HistoryAdded(_)))
            .await;

        let summaries = env
            .store
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query summaries");
        assert_eq!(summaries.len(), 3);
        assert!(summaries.iter().all(|s| s.truncated));
        for summary in &summaries {
            let detail = env
                .store
                .get_detail(summary.id)
                .expect("get detail")
                .expect("detail exists");
            assert!(detail.response_raw.len() <= MAX_CAPTURE_BODY_BYTES);
            let (_, stored_body) = split_head_and_body(&detail.response_raw).expect("split resp");
            assert_eq!(stored_body, &payload[..stored_body.len()]);
        }

        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intercept_forward_modified_normalizes_lf_headers_with_auto_cl_disabled() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut raw = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut body_start = None;
            loop {
                let n = sock.read(&mut tmp).await.expect("read req");
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp[..n]);
                if body_start.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    body_start = Some(pos + 4);
                }
                if let Some(start) = body_start
                    && raw.len() >= start + 5
                {
                    break;
                }
            }
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            )
            .await
            .expect("write resp");
            sock.flush().await.expect("flush resp");
            raw
        });

        let env = setup_proxy().await;
        let mut log = EventLog::new(env.events);
        env.proxy.intercept.set_enabled(true);

        let proxy_addr = env.proxy.listen_addr;
        let client = tokio::spawn(async move {
            let mut sock = TcpStream::connect(proxy_addr).await.expect("connect");
            let req = format!(
                "POST http://127.0.0.1:{mock_port}/raw HTTP/1.1\r\n\
                 Host: 127.0.0.1:{mock_port}\r\n\
                 Content-Length: 5\r\n\
                 Connection: close\r\n\r\nhello"
            );
            sock.write_all(req.as_bytes()).await.expect("write req");
            sock.flush().await.expect("flush req");
            let mut resp = Vec::new();
            sock.read_to_end(&mut resp).await.expect("read resp");
            resp
        });

        let queued_ev = log
            .wait_for(|ev| matches!(ev, ProxyEvent::InterceptQueued(_)))
            .await;
        let req_id = match queued_ev {
            ProxyEvent::InterceptQueued(req) => req.id,
            _ => unreachable!(),
        };

        let lf_head = format!(
            "POST /raw HTTP/1.1\n\
             X-MiXeD-CaSe:  KeepMe \n\
             Host: 127.0.0.1:{mock_port}\n\
             content-length: 5\n\
             Connection: close\n"
        );
        assert!(env.proxy.intercept.decide(
            req_id,
            InterceptDecision::ForwardModified {
                head_text: lf_head,
                body: RequestBody::Utf8("hello".to_owned()),
                auto_content_length: false,
                target_override: None,
                intercept_response: false,
            },
        ));

        let resp = client.await.expect("client join");
        assert!(String::from_utf8_lossy(&resp).contains("200 OK"));

        let received = server.await.expect("server join");
        let expected = format!(
            "POST /raw HTTP/1.1\r\n\
             X-MiXeD-CaSe:  KeepMe \r\n\
             Host: 127.0.0.1:{mock_port}\r\n\
             content-length: 5\r\n\
             Connection: close\r\n\r\nhello"
        );
        assert_eq!(received, expected.as_bytes());

        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_once_on_stale_idle_upstream_keep_alive_connection() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_srv = Arc::clone(&accepted);

        let server = tokio::spawn(async move {
            // Connection #1: reply without `Connection: close`, then drop immediately so the
            // proxy caches a socket that becomes stale while idle.
            {
                let (sock, _) = listener.accept().await.expect("accept #1");
                accepted_srv.fetch_add(1, Ordering::Relaxed);
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req #1")
                    .expect("some req #1");
                assert_eq!(req.target, "/first");
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\none!")
                    .await
                    .expect("write resp #1");
                reader.get_mut().flush().await.expect("flush resp #1");
                let mut sock = reader.into_inner();
                let _ = sock.shutdown().await;
            }

            // Connection #2: proxy must transparently retry request #2 here.
            {
                let (sock, _) = listener.accept().await.expect("accept #2");
                accepted_srv.fetch_add(1, Ordering::Relaxed);
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req #2")
                    .expect("some req #2");
                assert_eq!(req.target, "/second");
                reader
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntwo!",
                    )
                    .await
                    .expect("write resp #2");
                reader.get_mut().flush().await.expect("flush resp #2");
            }
        });

        let env = setup_proxy().await;
        let sock = TcpStream::connect(env.proxy.listen_addr)
            .await
            .expect("connect proxy");
        let mut client = BufReader::new(sock);

        let r1 = format!(
            "GET http://127.0.0.1:{mock_port}/first HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\n\r\n"
        );
        client.get_mut().write_all(r1.as_bytes()).await.expect("write r1");
        client.get_mut().flush().await.expect("flush r1");
        let resp1 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp1");
        assert_eq!(resp1.status_code, 200);
        assert_eq!(resp1.body, b"one!");

        // Give the FIN from upstream connection #1 time to arrive before sending request #2.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let r2 = format!(
            "GET http://127.0.0.1:{mock_port}/second HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\nConnection: close\r\n\r\n"
        );
        client.get_mut().write_all(r2.as_bytes()).await.expect("write r2");
        client.get_mut().flush().await.expect("flush r2");
        let resp2 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp2");
        assert_eq!(resp2.status_code, 200);
        assert_eq!(resp2.body, b"two!");

        server.await.expect("server join");
        assert_eq!(accepted.load(Ordering::Relaxed), 2);
        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_idle_upstream_closed_before_post_reconnects_cleanly() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();
        let post_hits = Arc::new(AtomicUsize::new(0));
        let post_hits_srv = Arc::clone(&post_hits);

        let server = tokio::spawn(async move {
            // Connection #1: reply keep-alive, then immediately close while idle.
            {
                let (sock, _) = listener.accept().await.expect("accept #1");
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req1")
                    .expect("some req1");
                assert_eq!(req.target, "/warm");
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nwarm")
                    .await
                    .expect("write resp1");
                reader.get_mut().flush().await.expect("flush resp1");
                let mut sock = reader.into_inner();
                let _ = sock.shutdown().await;
            }

            // Connection #2: proxy detects dead idle socket before writing and sends POST cleanly.
            {
                let (sock, _) = listener.accept().await.expect("accept #2");
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read post")
                    .expect("some post");
                assert_eq!(req.method, "POST");
                assert_eq!(req.body, b"data=1");
                post_hits_srv.fetch_add(1, Ordering::Relaxed);
                reader
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 201 Created\r\nContent-Length: 7\r\nConnection: close\r\n\r\ncreated",
                    )
                    .await
                    .expect("write 201");
                reader.get_mut().flush().await.expect("flush 201");
            }
        });

        let env = setup_proxy().await;
        let sock = TcpStream::connect(env.proxy.listen_addr)
            .await
            .expect("connect proxy");
        let mut client = BufReader::new(sock);

        let r1 = format!(
            "GET http://127.0.0.1:{mock_port}/warm HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\n\r\n"
        );
        client.get_mut().write_all(r1.as_bytes()).await.expect("write r1");
        client.get_mut().flush().await.expect("flush r1");
        let resp1 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp1");
        assert_eq!(resp1.status_code, 200);

        tokio::time::sleep(Duration::from_millis(30)).await;

        let r2 = format!(
            "POST http://127.0.0.1:{mock_port}/create HTTP/1.1\r\n\
             Host: 127.0.0.1:{mock_port}\r\n\
             Content-Length: 6\r\n\
             Connection: close\r\n\r\n\
             data=1"
        );
        client.get_mut().write_all(r2.as_bytes()).await.expect("write r2");
        client.get_mut().flush().await.expect("flush r2");
        let resp2 = read_raw_response(&mut client, "POST", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp2");
        assert_eq!(resp2.status_code, 201);
        assert_eq!(resp2.body, b"created");

        server.await.expect("server join");
        assert_eq!(post_hits.load(Ordering::Relaxed), 1);
        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_idempotent_post_is_not_replayed_after_upstream_drops_mid_response() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();
        let post_hits = Arc::new(AtomicUsize::new(0));
        let post_hits_srv = Arc::clone(&post_hits);

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept #1");
            let mut reader = BufReader::new(sock);

            // Request 1: warm up keep-alive connection and keep socket open.
            let (req1, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req1")
                .expect("some req1");
            assert_eq!(req1.target, "/warm");
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .expect("write resp1");
            reader.get_mut().flush().await.expect("flush resp1");

            // Request 2: receive POST completely, then drop socket before writing any response.
            let (req2, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req2")
                .expect("some req2");
            assert_eq!(req2.method, "POST");
            assert_eq!(req2.body, b"amount=100");
            post_hits_srv.fetch_add(1, Ordering::Relaxed);
            drop(reader);

            // Wait briefly to catch any illegal replay attempt on a second connection.
            if let Ok(Ok((sock2, _))) =
                tokio::time::timeout(Duration::from_millis(150), listener.accept()).await
            {
                let mut r2 = BufReader::new(sock2);
                if let Ok(Some((replayed, _))) =
                    read_raw_request(&mut r2, MAX_CAPTURE_BODY_BYTES).await
                    && replayed.method == "POST"
                {
                    post_hits_srv.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        let env = setup_proxy().await;
        let sock = TcpStream::connect(env.proxy.listen_addr)
            .await
            .expect("connect proxy");
        let mut client = BufReader::new(sock);

        let r1 = format!(
            "GET http://127.0.0.1:{mock_port}/warm HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\n\r\n"
        );
        client.get_mut().write_all(r1.as_bytes()).await.expect("write r1");
        client.get_mut().flush().await.expect("flush r1");
        let resp1 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp1");
        assert_eq!(resp1.status_code, 200);

        let r2 = format!(
            "POST http://127.0.0.1:{mock_port}/charge HTTP/1.1\r\n\
             Host: 127.0.0.1:{mock_port}\r\n\
             Content-Length: 10\r\n\
             Connection: close\r\n\r\n\
             amount=100"
        );
        client.get_mut().write_all(r2.as_bytes()).await.expect("write r2");
        client.get_mut().flush().await.expect("flush r2");
        let resp2 = read_raw_response(&mut client, "POST", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read 502 resp2");
        assert_eq!(resp2.status_code, 502);

        server.await.expect("server join");
        assert_eq!(
            post_hits.load(Ordering::Relaxed),
            1,
            "non-idempotent POST must never be replayed after upstream received it"
        );
        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_io_wire_parse_error_on_reused_connection_is_not_retried() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();
        let corrupt_hits = Arc::new(AtomicUsize::new(0));
        let corrupt_hits_srv = Arc::clone(&corrupt_hits);

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept #1");
            let mut reader = BufReader::new(sock);

            let (req1, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req1")
                .expect("some req1");
            assert_eq!(req1.target, "/warm");
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .expect("write resp1");
            reader.get_mut().flush().await.expect("flush resp1");

            let (req2, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req2")
                .expect("some req2");
            assert_eq!(req2.target, "/corrupt");
            corrupt_hits_srv.fetch_add(1, Ordering::Relaxed);
            reader
                .get_mut()
                .write_all(b"NOT_HTTP_GARBAGE\r\n\r\n")
                .await
                .expect("write garbage");
            reader.get_mut().flush().await.expect("flush garbage");

            if let Ok(Ok((sock2, _))) =
                tokio::time::timeout(Duration::from_millis(150), listener.accept()).await
            {
                let mut r2 = BufReader::new(sock2);
                if let Ok(Some(_)) = read_raw_request(&mut r2, MAX_CAPTURE_BODY_BYTES).await {
                    corrupt_hits_srv.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        let env = setup_proxy().await;
        let sock = TcpStream::connect(env.proxy.listen_addr)
            .await
            .expect("connect proxy");
        let mut client = BufReader::new(sock);

        let r1 = format!(
            "GET http://127.0.0.1:{mock_port}/warm HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\n\r\n"
        );
        client.get_mut().write_all(r1.as_bytes()).await.expect("write r1");
        client.get_mut().flush().await.expect("flush r1");
        let resp1 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp1");
        assert_eq!(resp1.status_code, 200);

        let r2 = format!(
            "GET http://127.0.0.1:{mock_port}/corrupt HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\nConnection: close\r\n\r\n"
        );
        client.get_mut().write_all(r2.as_bytes()).await.expect("write r2");
        client.get_mut().flush().await.expect("flush r2");
        let resp2 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read 502 resp2");
        assert_eq!(resp2.status_code, 502);

        server.await.expect("server join");
        assert_eq!(
            corrupt_hits.load(Ordering::Relaxed),
            1,
            "WireError parse failure must never be retried"
        );
        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotent_get_retries_when_reused_upstream_drops_before_any_response_bytes() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_srv = Arc::clone(&accepted);

        let server = tokio::spawn(async move {
            // Connection #1: serves /warm, stays open so pre-check sees it alive, then drops
            // immediately upon reading /race-drop without sending any response bytes.
            {
                let (sock, _) = listener.accept().await.expect("accept #1");
                accepted_srv.fetch_add(1, Ordering::Relaxed);
                let mut reader = BufReader::new(sock);
                let (req1, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req1")
                    .expect("some req1");
                assert_eq!(req1.target, "/warm");
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nwarm")
                    .await
                    .expect("write warm");
                reader.get_mut().flush().await.expect("flush warm");

                let (req2, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req2")
                    .expect("some req2");
                assert_eq!(req2.target, "/race-drop");
                drop(reader);
            }

            // Connection #2: receives the retried GET /race-drop.
            {
                let (sock, _) = listener.accept().await.expect("accept #2");
                accepted_srv.fetch_add(1, Ordering::Relaxed);
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read retried req")
                    .expect("some retried req");
                assert_eq!(req.target, "/race-drop");
                reader
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nrecovered",
                    )
                    .await
                    .expect("write recovered");
                reader.get_mut().flush().await.expect("flush recovered");
            }
        });

        let env = setup_proxy().await;
        let sock = TcpStream::connect(env.proxy.listen_addr)
            .await
            .expect("connect proxy");
        let mut client = BufReader::new(sock);

        let r1 = format!(
            "GET http://127.0.0.1:{mock_port}/warm HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\n\r\n"
        );
        client.get_mut().write_all(r1.as_bytes()).await.expect("write r1");
        client.get_mut().flush().await.expect("flush r1");
        let resp1 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp1");
        assert_eq!(resp1.body, b"warm");

        let r2 = format!(
            "GET http://127.0.0.1:{mock_port}/race-drop HTTP/1.1\r\nHost: 127.0.0.1:{mock_port}\r\nConnection: close\r\n\r\n"
        );
        client.get_mut().write_all(r2.as_bytes()).await.expect("write r2");
        client.get_mut().flush().await.expect("flush r2");
        let resp2 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp2");
        assert_eq!(resp2.status_code, 200);
        assert_eq!(resp2.body, b"recovered");

        server.await.expect("server join");
        assert_eq!(accepted.load(Ordering::Relaxed), 2);
        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edited_chunked_request_with_auto_cl_off_rechunks_cleanly() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for _ in 0..2 {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut reader = BufReader::new(sock);
                let (req, truncated) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("upstream must parse valid chunked wire framing")
                    .expect("some req");
                assert!(!truncated);
                assert!(req.is_chunked, "Transfer-Encoding: chunked must be preserved");
                bodies.push((req.target, req.body));
                reader
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await
                    .expect("write resp");
                reader.get_mut().flush().await.expect("flush resp");
            }
            bodies
        });

        let env = setup_proxy().await;
        let mut log = EventLog::new(env.events);
        env.proxy.intercept.set_enabled(true);
        let proxy_addr = env.proxy.listen_addr;

        // Case 1: edited non-empty body with Transfer-Encoding: chunked & auto_content_length=false.
        let c1 = tokio::spawn(async move {
            let mut sock = TcpStream::connect(proxy_addr).await.expect("connect");
            let req = format!(
                "POST http://127.0.0.1:{mock_port}/chunked-nonempty HTTP/1.1\r\n\
                 Host: 127.0.0.1:{mock_port}\r\n\
                 Transfer-Encoding: chunked\r\n\
                 Connection: close\r\n\r\n\
                 4\r\norig\r\n0\r\n\r\n"
            );
            sock.write_all(req.as_bytes()).await.expect("write req1");
            sock.flush().await.expect("flush req1");
            let mut resp = Vec::new();
            sock.read_to_end(&mut resp).await.expect("read resp1");
            resp
        });

        let ev1 = log
            .wait_for(|ev| matches!(ev, ProxyEvent::InterceptQueued(_)))
            .await;
        let req1 = match ev1 {
            ProxyEvent::InterceptQueued(req) => req,
            _ => unreachable!(),
        };
        assert!(req1.was_chunked);
        assert!(env.proxy.intercept.decide(
            req1.id,
            InterceptDecision::ForwardModified {
                head_text: format!("{}\nX-Edited: chunked", req1.head_text),
                body: RequestBody::Utf8("edited-chunk-payload".to_owned()),
                auto_content_length: false,
                target_override: None,
                intercept_response: false,
            },
        ));
        let r1 = c1.await.expect("c1 join");
        assert!(String::from_utf8_lossy(&r1).contains("200 OK"));

        // Case 2: edited empty body with Transfer-Encoding: chunked & auto_content_length=false.
        let c2 = tokio::spawn(async move {
            let mut sock = TcpStream::connect(proxy_addr).await.expect("connect");
            let req = format!(
                "POST http://127.0.0.1:{mock_port}/chunked-empty HTTP/1.1\r\n\
                 Host: 127.0.0.1:{mock_port}\r\n\
                 Transfer-Encoding: chunked\r\n\
                 Connection: close\r\n\r\n\
                 4\r\norig\r\n0\r\n\r\n"
            );
            sock.write_all(req.as_bytes()).await.expect("write req2");
            sock.flush().await.expect("flush req2");
            let mut resp = Vec::new();
            sock.read_to_end(&mut resp).await.expect("read resp2");
            resp
        });

        log.wait_count(2, |ev| matches!(ev, ProxyEvent::InterceptQueued(_)))
            .await;
        let req2 = log
            .seen
            .iter()
            .filter_map(|ev| match ev {
                ProxyEvent::InterceptQueued(r) if r.id != req1.id => Some(r.clone()),
                _ => None,
            })
            .next()
            .expect("req2");
        assert!(env.proxy.intercept.decide(
            req2.id,
            InterceptDecision::ForwardModified {
                head_text: req2.head_text,
                body: RequestBody::Utf8(String::new()),
                auto_content_length: false,
                target_override: None,
                intercept_response: false,
            },
        ));
        let r2 = c2.await.expect("c2 join");
        assert!(String::from_utf8_lossy(&r2).contains("200 OK"));

        let received = server.await.expect("server join");
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].0, "/chunked-nonempty");
        assert_eq!(received[0].1, b"edited-chunk-payload");
        assert_eq!(received[1].0, "/chunked-empty");
        assert!(received[1].1.is_empty());

        log.wait_count(2, |ev| matches!(ev, ProxyEvent::HistoryAdded(_)))
            .await;
        let summaries = env
            .store
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query");
        let s1 = summaries
            .iter()
            .find(|s| s.path == "/chunked-nonempty")
            .expect("s1");
        assert!(s1.edited);
        let d1 = env
            .store
            .get_detail(s1.id)
            .expect("detail")
            .expect("exists");
        let (_, stored_body) = split_head_and_body(&d1.request_raw).expect("split req");
        assert_eq!(stored_body, b"edited-chunk-payload");

        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_keep_alive_throughput_and_latency() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        const ITERATIONS: usize = 200;
        let payload = vec![b'A'; 4096];
        let server_payload = payload.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let mock_port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            let _ = sock.set_nodelay(true);
            let mut reader = BufReader::new(sock);
            let mut resp_wire = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                server_payload.len()
            )
            .into_bytes();
            resp_wire.extend_from_slice(&server_payload);

            for _ in 0..ITERATIONS {
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req")
                    .expect("some req");
                assert_eq!(req.method, "GET");
                reader
                    .get_mut()
                    .write_all(&resp_wire)
                    .await
                    .expect("write resp");
                reader.get_mut().flush().await.expect("flush resp");
            }
        });

        let env = setup_proxy().await;
        let sock = TcpStream::connect(env.proxy.listen_addr)
            .await
            .expect("connect proxy");
        let _ = sock.set_nodelay(true);
        let mut client = BufReader::new(sock);

        let req_wire = format!(
            "GET http://127.0.0.1:{mock_port}/bench HTTP/1.1\r\n\
             Host: 127.0.0.1:{mock_port}\r\n\r\n"
        );

        let started = std::time::Instant::now();
        for _ in 0..ITERATIONS {
            client
                .get_mut()
                .write_all(req_wire.as_bytes())
                .await
                .expect("write req");
            client.get_mut().flush().await.expect("flush req");
            let resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read resp");
            assert_eq!(resp.status_code, 200);
            assert_eq!(resp.body.len(), payload.len());
        }
        let elapsed = started.elapsed();

        server.await.expect("server join");
        let avg_ms = elapsed.as_secs_f64() * 1000.0 / ITERATIONS as f64;
        assert!(
            elapsed < Duration::from_secs(5),
            "{ITERATIONS} keep-alive round-trips took too long: {elapsed:?} (avg {avg_ms:.2} ms/req)"
        );

        env.proxy.stop().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn plugin_on_request_rewrites_headers_path_query_body_and_can_drop() {
    use floatsuite_proxy::{
        ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
        ProxyRequestMutation, ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
    };

    struct TestReqHook;
    impl ProxyPluginHook for TestReqHook {
        fn has_request_hooks(&self) -> bool {
            true
        }
        fn has_response_hooks(&self) -> bool {
            false
        }
        fn matches_request(&self, _meta: &ProxyRequestMeta) -> bool {
            true
        }
        fn matches_response(&self, _meta: &ProxyResponseMeta) -> bool {
            false
        }
        fn on_request(&self, input: ProxyRequestHookInput) -> ProxyRequestDecision {
            if input.meta.path == "/drop" {
                return ProxyRequestDecision::Drop;
            }
            let mut hdrs = input.headers;
            hdrs.push(("X-Plugin-Sign".to_string(), "sig-ok".to_string()));
            ProxyRequestDecision::Modify(ProxyRequestMutation {
                method: input.meta.method,
                path: "/rewritten".to_string(),
                query: "signed=1".to_string(),
                headers: hdrs,
                body: b"plugin-body".to_vec(),
                auto_content_length: true,
            })
        }
        fn on_response(&self, _input: ProxyResponseHookInput) -> ProxyResponseDecision {
            ProxyResponseDecision::default()
        }
    }

    tokio::time::timeout(Duration::from_secs(10), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read")
                .expect("some");
            let head_str = String::from_utf8_lossy(&req.raw_head);
            assert_eq!(req.target, "/rewritten?signed=1");
            assert!(head_str.contains("X-Plugin-Sign: sig-ok"));
            assert_eq!(req.body, b"plugin-body");
            let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            reader.get_mut().write_all(resp).await.expect("write");
            reader.get_mut().flush().await.expect("flush");
        });

        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, _rx) = unbounded();
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_string(),
                strict_upstream_tls: false,
                plugin_hook: Some(Arc::new(TestReqHook)),
                rules: Default::default(),
                ..Default::default()
            },
            ca,
            Arc::clone(&store),
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start proxy");

        // 1) Normal request gets rewritten
        let sock = TcpStream::connect(proxy.listen_addr).await.expect("connect");
        let mut client = BufReader::new(sock);
        let req = format!(
            "POST http://127.0.0.1:{port}/orig HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 4\r\nConnection: close\r\n\r\norig"
        );
        client.get_mut().write_all(req.as_bytes()).await.expect("write");
        client.get_mut().flush().await.expect("flush");
        let resp = read_raw_response(&mut client, "POST", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("resp");
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, b"ok");
        server.await.expect("server");

        // 2) Dropped request closes connection cleanly
        let sock2 = TcpStream::connect(proxy.listen_addr).await.expect("connect 2");
        let mut client2 = BufReader::new(sock2);
        let drop_req = format!(
            "GET http://127.0.0.1:{port}/drop HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        client2.get_mut().write_all(drop_req.as_bytes()).await.expect("write drop");
        client2.get_mut().flush().await.expect("flush drop");
        let mut buf = Vec::new();
        client2.read_to_end(&mut buf).await.expect("eof on drop");
        assert!(buf.is_empty());

        proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn plugin_on_response_modifies_body_attaches_tags_and_skips_unmatched_oversized() {
    use floatsuite_proxy::{
        ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
        ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
    };

    struct TestRespHook;
    impl ProxyPluginHook for TestRespHook {
        fn has_request_hooks(&self) -> bool {
            false
        }
        fn has_response_hooks(&self) -> bool {
            true
        }
        fn matches_request(&self, _meta: &ProxyRequestMeta) -> bool {
            false
        }
        fn matches_response(&self, meta: &ProxyResponseMeta) -> bool {
            meta.path == "/hooked"
        }
        fn on_request(&self, _input: ProxyRequestHookInput) -> ProxyRequestDecision {
            ProxyRequestDecision::Pass
        }
        fn on_response(&self, input: ProxyResponseHookInput) -> ProxyResponseDecision {
            let mut hdrs = input.resp_headers;
            hdrs.push(("X-Plugin-Patched".to_string(), "1".to_string()));
            ProxyResponseDecision {
                status: Some(201),
                reason: Some("Patched".to_string()),
                headers: Some(hdrs),
                body: Some(b"patched-response".to_vec()),
                auto_content_length: true,
                tags: vec!["patched".to_string(), "secret".to_string()],
                note: Some("response tagged by plugin".to_string()),
            }
        }
    }

    tokio::time::timeout(Duration::from_secs(15), async {
        let big_payload = vec![b'B'; 11 * 1024 * 1024];
        let big_len = big_payload.len();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read")
                    .expect("some");
                if req.target == "/hooked" {
                    let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\norig";
                    reader.get_mut().write_all(resp).await.expect("write");
                } else {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {big_len}\r\nConnection: close\r\n\r\n"
                    );
                    reader.get_mut().write_all(head.as_bytes()).await.expect("write big head");
                    reader.get_mut().write_all(&big_payload).await.expect("write big body");
                }
                reader.get_mut().flush().await.expect("flush");
            }
        });

        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, rx) = unbounded();
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_string(),
                strict_upstream_tls: false,
                plugin_hook: Some(Arc::new(TestRespHook)),
                rules: Default::default(),
                ..Default::default()
            },
            ca,
            Arc::clone(&store),
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start proxy");

        // 1) Matched response gets modified and tagged in History
        let sock = TcpStream::connect(proxy.listen_addr).await.expect("connect");
        let mut client = BufReader::new(sock);
        let req = format!(
            "GET http://127.0.0.1:{port}/hooked HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        client.get_mut().write_all(req.as_bytes()).await.expect("write");
        client.get_mut().flush().await.expect("flush");
        let resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("resp");
        assert_eq!(resp.status_code, 201);
        assert_eq!(resp.body, b"patched-response");
        assert!(String::from_utf8_lossy(&resp.raw_head).contains("X-Plugin-Patched: 1"));

        // 2) Unmatched >10 MiB response streams intact without buffering
        let sock2 = TcpStream::connect(proxy.listen_addr).await.expect("connect 2");
        let mut client2 = BufReader::new(sock2);
        let req2 = format!(
            "GET http://127.0.0.1:{port}/big HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        client2.get_mut().write_all(req2.as_bytes()).await.expect("write 2");
        client2.get_mut().flush().await.expect("flush 2");
        let mut raw_big = Vec::new();
        client2.read_to_end(&mut raw_big).await.expect("read big");
        assert!(raw_big.len() > 11 * 1024 * 1024);

        server.await.expect("server");

        // Wait for both HistoryAdded events
        let mut summaries = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while summaries.len() < 2 && std::time::Instant::now() < deadline {
            if let Ok(ProxyEvent::HistoryAdded(s)) = rx.recv_timeout(Duration::from_millis(50)) {
                summaries.push(s);
            }
        }
        let hooked_row = summaries
            .iter()
            .find(|s| s.path == "/hooked")
            .expect("hooked history row");
        assert_eq!(hooked_row.status_code, 201);
        assert_eq!(hooked_row.tags, vec!["patched", "secret"]);
        assert_eq!(hooked_row.note, "response tagged by plugin");

        let big_row = summaries
            .iter()
            .find(|s| s.path == "/big")
            .expect("big history row");
        assert!(big_row.truncated);
        assert!(big_row.tags.is_empty());

        proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_internal_header_bypasses_intercept_and_hooks_and_is_stripped_upstream() {
    use floatsuite_proxy::{
        ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
        ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingHook(Arc<AtomicUsize>);
    impl ProxyPluginHook for CountingHook {
        fn has_request_hooks(&self) -> bool {
            true
        }
        fn has_response_hooks(&self) -> bool {
            true
        }
        fn matches_request(&self, _meta: &ProxyRequestMeta) -> bool {
            true
        }
        fn matches_response(&self, _meta: &ProxyResponseMeta) -> bool {
            true
        }
        fn on_request(&self, _input: ProxyRequestHookInput) -> ProxyRequestDecision {
            self.0.fetch_add(1, Ordering::SeqCst);
            ProxyRequestDecision::Drop
        }
        fn on_response(&self, _input: ProxyResponseHookInput) -> ProxyResponseDecision {
            self.0.fetch_add(1, Ordering::SeqCst);
            ProxyResponseDecision::default()
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let req = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req")
                .expect("some req");
            let head_str = String::from_utf8_lossy(&req.0.raw_head).to_ascii_lowercase();
            assert!(
                !head_str.contains("x-floatsuite-plugin-internal"),
                "internal bypass header must be stripped before reaching upstream: {head_str}"
            );
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nPONG")
                .await
                .expect("write resp");
            reader.get_mut().flush().await.expect("flush");
        });

        let hook_hits = Arc::new(AtomicUsize::new(0));
        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, rx) = unbounded();
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_string(),
                strict_upstream_tls: false,
                plugin_hook: Some(Arc::new(CountingHook(Arc::clone(&hook_hits)))),
                rules: Default::default(),
                ..Default::default()
            },
            ca,
            Arc::clone(&store),
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start proxy");
        // Enable manual Intercept so a non-internal request would stall forever.
        proxy.intercept.set_enabled(true);

        let sock = TcpStream::connect(proxy.listen_addr).await.expect("connect");
        let mut client = BufReader::new(sock);
        let req = format!(
            "GET http://127.0.0.1:{port}/internal-probe HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             {}: 1\r\n\
             Connection: close\r\n\r\n",
            floatsuite_proxy::server::PLUGIN_INTERNAL_HEADER
        );
        client.get_mut().write_all(req.as_bytes()).await.expect("write");
        client.get_mut().flush().await.expect("flush");

        let resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read resp");
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, b"PONG");
        assert_eq!(hook_hits.load(Ordering::SeqCst), 0);

        server.await.expect("server");

        let mut log = EventLog::new(rx);
        log.wait_count(1, |ev| matches!(ev, ProxyEvent::HistoryAdded(_)))
            .await;
        let rows = store
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "/internal-probe");

        proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn burp_do_intercept_response_auto_decompresses_edits_and_recalculates_headers() {
    use floatsuite_proxy::InterceptDirection;
    use std::io::Write as _;

    tokio::time::timeout(TEST_TIMEOUT, async {
        // Compress JSON payload with gzip like real-world HTTPS APIs.
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(br#"{"role":"user","allow":false}"#)
            .expect("gzip write");
        let gz_bytes = gz.finish().expect("gzip finish");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let gz_clone = gz_bytes.clone();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let _ = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req");
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                gz_clone.len()
            );
            reader.get_mut().write_all(head.as_bytes()).await.expect("write head");
            reader.get_mut().write_all(&gz_clone).await.expect("write gz");
            reader.get_mut().flush().await.expect("flush");
        });

        let env = setup_proxy().await;
        env.proxy.intercept.set_enabled(true);
        let mut log = EventLog::new(env.events);

        let proxy_addr = env.proxy.listen_addr;
        let client_task = tokio::spawn(async move {
            let sock = TcpStream::connect(proxy_addr).await.expect("connect");
            let mut client = BufReader::new(sock);
            let req = format!(
                "GET http://127.0.0.1:{port}/api/me HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            client.get_mut().write_all(req.as_bytes()).await.expect("write");
            client.get_mut().flush().await.expect("flush");
            read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read resp")
        });

        // 1) Request arrives in Intercept queue -> choose `Do intercept -> Response to this request`!
        let ev1 = log
            .wait_for(|ev| matches!(ev, ProxyEvent::InterceptQueued(_)))
            .await;
        let req_item = match ev1 {
            ProxyEvent::InterceptQueued(r) => r,
            _ => unreachable!(),
        };
        assert_eq!(req_item.direction, InterceptDirection::Request);
        assert!(env.proxy.intercept.decide(
            req_item.id,
            InterceptDecision::ForwardOriginalAndInterceptResponse,
        ));

        // 2) Response arrives in Intercept queue transparently decompressed as readable JSON!
        let ev2 = log
            .wait_for(|ev| {
                matches!(
                    ev,
                    ProxyEvent::InterceptQueued(r) if r.direction == InterceptDirection::Response
                )
            })
            .await;
        let resp_item = match ev2 {
            ProxyEvent::InterceptQueued(r) => r,
            _ => unreachable!(),
        };
        assert_eq!(resp_item.direction, InterceptDirection::Response);
        assert_eq!(resp_item.status_code, Some(200));
        assert!(resp_item.body_decompressed);
        assert_eq!(
            resp_item.body,
            RequestBody::Utf8(r#"{"role":"user","allow":false}"#.to_owned())
        );

        // Edit the JSON response and forward -> Content-Encoding stripped, Content-Length updated!
        assert!(env.proxy.intercept.decide(
            resp_item.id,
            InterceptDecision::ForwardModified {
                head_text: format!("{}\r\nX-Burp-Edited: yes", resp_item.head_text),
                body: RequestBody::Utf8(r#"{"role":"admin","allow":true}"#.to_owned()),
                auto_content_length: true,
                target_override: None,
                intercept_response: false,
            },
        ));

        let resp = client_task.await.expect("client join");
        assert_eq!(resp.status_code, 200);
        let resp_head_str = String::from_utf8_lossy(&resp.raw_head);
        assert!(resp_head_str.contains("X-Burp-Edited: yes"));
        assert!(!resp_head_str.to_ascii_lowercase().contains("content-encoding"));
        assert_eq!(resp.body, br#"{"role":"admin","allow":true}"#);

        server.await.expect("server");
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn burp_upstream_http_and_socks5_host_override_match_replace_and_static_filter() {
    use floatsuite_core::proxy_rules::{
        HostOverrideRule, MatchReplaceRule, MatchReplaceScope, ProxyRuntimeRules,
        UpstreamProxyKind, UpstreamProxyRule,
    };

    tokio::time::timeout(TEST_TIMEOUT, async {
        // Real target echo server
        let target_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind target");
        let target_port = target_listener.local_addr().expect("target addr").port();
        let target_task = tokio::spawn(async move {
            for _ in 0..4 {
                let (sock, _) = target_listener.accept().await.expect("accept target");
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read target")
                    .expect("req");
                let head_str = String::from_utf8_lossy(&req.raw_head);
                let marker = if head_str.contains("X-MR-Injected: ok") {
                    "mr-yes"
                } else {
                    "mr-no"
                };
                let body = format!("{}:{marker}", req.target);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nX-Strip-Me: secret\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                reader.get_mut().write_all(resp.as_bytes()).await.expect("write");
                reader.get_mut().flush().await.expect("flush");
            }
        });

        // 1) Mock HTTP CONNECT upstream proxy verifying Basic auth header.
        let http_up = TcpListener::bind("127.0.0.1:0").await.expect("bind http up");
        let http_up_port = http_up.local_addr().expect("addr").port();
        let http_up_task = tokio::spawn(async move {
            let (mut sock, _) = http_up.accept().await.expect("accept http up");
            let mut buf = Vec::new();
            let mut b = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.expect("read byte");
                buf.push(b[0]);
            }
            let txt = String::from_utf8_lossy(&buf);
            assert!(txt.starts_with(&format!("CONNECT 127.0.0.1:{target_port} HTTP/1.1")));
            assert!(
                txt.contains("Proxy-Authorization: Basic dXNlcjpwYXNz"),
                "expected Basic user:pass auth, got: {txt}"
            );
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .expect("write 200");
            let mut dst = TcpStream::connect(("127.0.0.1", target_port))
                .await
                .expect("dial target");
            let _ = tokio::io::copy_bidirectional(&mut sock, &mut dst).await;
        });

        // 2) Mock SOCKS5 upstream proxy with RFC 1929 user/pass auth.
        let socks_up = TcpListener::bind("127.0.0.1:0").await.expect("bind socks up");
        let socks_up_port = socks_up.local_addr().expect("addr").port();
        let socks_up_task = tokio::spawn(async move {
            let (mut sock, _) = socks_up.accept().await.expect("accept socks");
            let mut g = [0u8; 2];
            sock.read_exact(&mut g).await.expect("socks greeting");
            assert_eq!(g[0], 0x05);
            let mut methods = vec![0u8; usize::from(g[1])];
            sock.read_exact(&mut methods).await.expect("methods");
            assert!(methods.contains(&0x02));
            sock.write_all(&[0x05, 0x02]).await.expect("choose userpass");

            // RFC 1929 auth
            let mut ver_ulen = [0u8; 2];
            sock.read_exact(&mut ver_ulen).await.expect("auth hdr");
            let mut user = vec![0u8; usize::from(ver_ulen[1])];
            sock.read_exact(&mut user).await.expect("user");
            let mut plen = [0u8; 1];
            sock.read_exact(&mut plen).await.expect("plen");
            let mut pass = vec![0u8; usize::from(plen[0])];
            sock.read_exact(&mut pass).await.expect("pass");
            assert_eq!(user, b"alice");
            assert_eq!(pass, b"secret");
            sock.write_all(&[0x01, 0x00]).await.expect("auth ok");

            // CONNECT request (DOMAINNAME 0x03 for socks.test)
            let mut req_hdr = [0u8; 4];
            sock.read_exact(&mut req_hdr).await.expect("req hdr");
            assert_eq!(req_hdr[1], 0x01);
            assert_eq!(req_hdr[3], 0x03);
            let mut dlen = [0u8; 1];
            sock.read_exact(&mut dlen).await.expect("dlen");
            let mut domain = vec![0u8; usize::from(dlen[0])];
            sock.read_exact(&mut domain).await.expect("domain");
            assert_eq!(domain, b"socks.test");
            let mut port_be = [0u8; 2];
            sock.read_exact(&mut port_be).await.expect("port");
            let p = u16::from_be_bytes(port_be);
            assert_eq!(p, target_port);

            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                .await
                .expect("socks reply");
            let mut dst = TcpStream::connect(("127.0.0.1", target_port))
                .await
                .expect("dial target from socks");
            let _ = tokio::io::copy_bidirectional(&mut sock, &mut dst).await;
        });

        let env = setup_proxy().await;
        let rules = ProxyRuntimeRules {
            intercept: floatsuite_core::proxy_rules::InterceptPolicy {
                ignore_static_assets: true,
                ..Default::default()
            },
            upstream_proxies: vec![
                UpstreamProxyRule {
                    enabled: true,
                    destination_host: "socks.test".to_owned(),
                    kind: UpstreamProxyKind::Socks5,
                    proxy_host: "127.0.0.1".to_owned(),
                    proxy_port: socks_up_port,
                    username: "alice".to_owned(),
                    password: "secret".to_owned(),
                },
                UpstreamProxyRule {
                    enabled: true,
                    destination_host: "direct.override.test".to_owned(),
                    kind: UpstreamProxyKind::Direct,
                    ..Default::default()
                },
                UpstreamProxyRule {
                    enabled: true,
                    destination_host: "127.0.0.1".to_owned(),
                    kind: UpstreamProxyKind::Http,
                    proxy_host: "127.0.0.1".to_owned(),
                    proxy_port: http_up_port,
                    username: "user".to_owned(),
                    password: "pass".to_owned(),
                },
            ],
            host_overrides: vec![HostOverrideRule {
                enabled: true,
                host: "direct.override.test".to_owned(),
                ip: "127.0.0.1".to_owned(),
            }],
            match_replace: vec![
                MatchReplaceRule {
                    enabled: true,
                    scope: MatchReplaceScope::RequestHeader,
                    match_pattern: String::new(),
                    replace: "X-MR-Injected: ok".to_owned(),
                    case_sensitive: false,
                    comment: "inject header".to_owned(),
                },
                MatchReplaceRule {
                    enabled: true,
                    scope: MatchReplaceScope::ResponseHeader,
                    match_pattern: "X-Strip-Me:*".to_owned(),
                    replace: String::new(),
                    case_sensitive: false,
                    comment: "strip header".to_owned(),
                },
            ],
            ..Default::default()
        };
        // Live rule update without restarting the proxy!
        env.proxy.update_rules(rules);

        // Request 1: routed via HTTP CONNECT upstream proxy + Match & Replace applied.
        let sock1 = TcpStream::connect(env.proxy.listen_addr).await.expect("c1");
        let mut c1 = BufReader::new(sock1);
        let req1 = format!(
            "GET http://127.0.0.1:{target_port}/via-http HTTP/1.1\r\nHost: 127.0.0.1:{target_port}\r\nConnection: close\r\n\r\n"
        );
        c1.get_mut().write_all(req1.as_bytes()).await.expect("w1");
        c1.get_mut().flush().await.expect("f1");
        let r1 = read_raw_response(&mut c1, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r1");
        assert_eq!(r1.body, b"/via-http:mr-yes");
        assert!(!String::from_utf8_lossy(&r1.raw_head).contains("X-Strip-Me"));

        // Request 2: routed via SOCKS5 upstream proxy with RFC 1929 auth.
        let sock2 = TcpStream::connect(env.proxy.listen_addr).await.expect("c2");
        let mut c2 = BufReader::new(sock2);
        let req2 = format!(
            "GET http://socks.test:{target_port}/via-socks HTTP/1.1\r\nHost: socks.test:{target_port}\r\nConnection: close\r\n\r\n"
        );
        c2.get_mut().write_all(req2.as_bytes()).await.expect("w2");
        c2.get_mut().flush().await.expect("f2");
        let r2 = read_raw_response(&mut c2, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r2");
        assert_eq!(r2.body, b"/via-socks:mr-yes");

        // Request 3: Direct rule + Hostname Resolution override (`direct.override.test` -> 127.0.0.1).
        let sock3 = TcpStream::connect(env.proxy.listen_addr).await.expect("c3");
        let mut c3 = BufReader::new(sock3);
        let req3 = format!(
            "GET http://direct.override.test:{target_port}/via-hosts HTTP/1.1\r\nHost: direct.override.test:{target_port}\r\nConnection: close\r\n\r\n"
        );
        c3.get_mut().write_all(req3.as_bytes()).await.expect("w3");
        c3.get_mut().flush().await.expect("f3");
        let r3 = read_raw_response(&mut c3, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r3");
        assert_eq!(r3.body, b"/via-hosts:mr-yes");

        // Request 4: Enable Intercept, send a `.png` static asset -> auto-bypassed without stalling!
        env.proxy.intercept.set_enabled(true);
        let sock4 = TcpStream::connect(env.proxy.listen_addr).await.expect("c4");
        let mut c4 = BufReader::new(sock4);
        let req4 = format!(
            "GET http://direct.override.test:{target_port}/logo.png HTTP/1.1\r\nHost: direct.override.test:{target_port}\r\nConnection: close\r\n\r\n"
        );
        c4.get_mut().write_all(req4.as_bytes()).await.expect("w4");
        c4.get_mut().flush().await.expect("f4");
        let r4 = read_raw_response(&mut c4, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r4");
        assert_eq!(r4.body, b"/logo.png:mr-yes");

        http_up_task.await.expect("http up");
        socks_up_task.await.expect("socks up");
        target_task.await.expect("target");
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn response_header_match_replace_preserves_chunked_framing() {
    use floatsuite_core::proxy_rules::{MatchReplaceRule, MatchReplaceScope, ProxyRuntimeRules};

    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let _ = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req");
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Orig: 1\r\nConnection: close\r\n\r\n\
                      5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
                )
                .await
                .expect("write chunked");
            reader.get_mut().flush().await.expect("flush");
        });

        let env = setup_proxy().await;
        env.proxy.update_rules(ProxyRuntimeRules {
            match_replace: vec![MatchReplaceRule {
                enabled: true,
                scope: MatchReplaceScope::ResponseHeader,
                match_pattern: "X-Orig: 1".to_owned(),
                replace: "X-Replaced: yes".to_owned(),
                case_sensitive: false,
                comment: "replace header on chunked resp".to_owned(),
            }],
            ..Default::default()
        });

        let sock = TcpStream::connect(env.proxy.listen_addr)
            .await
            .expect("connect");
        let mut client = BufReader::new(sock);
        let req = format!(
            "GET http://127.0.0.1:{port}/chunked HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        client.get_mut().write_all(req.as_bytes()).await.expect("w");
        client.get_mut().flush().await.expect("f");

        let resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("chunked response after ResponseHeader MR must be valid HTTP/1.1");
        assert_eq!(resp.status_code, 200);
        assert!(resp.is_chunked);
        let head = String::from_utf8_lossy(&resp.raw_head);
        assert!(head.contains("X-Replaced: yes"));
        assert!(!head.contains("X-Orig: 1"));
        assert_eq!(resp.body, b"hello world");

        server.await.expect("server");
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn head_and_204_response_edits_preserve_framing_and_keep_alive() {
    use floatsuite_proxy::{
        ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
        ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
    };

    struct Status204Hook;
    impl ProxyPluginHook for Status204Hook {
        fn has_request_hooks(&self) -> bool {
            false
        }
        fn has_response_hooks(&self) -> bool {
            true
        }
        fn matches_request(&self, _meta: &ProxyRequestMeta) -> bool {
            false
        }
        fn matches_response(&self, meta: &ProxyResponseMeta) -> bool {
            meta.path == "/to204"
        }
        fn on_request(&self, _input: ProxyRequestHookInput) -> ProxyRequestDecision {
            ProxyRequestDecision::Pass
        }
        fn on_response(&self, _input: ProxyResponseHookInput) -> ProxyResponseDecision {
            // Change 200 -> 204 WITHOUT explicitly clearing body; proxy must omit CL and body.
            ProxyResponseDecision {
                status: Some(204),
                reason: Some("No Content".to_owned()),
                headers: None,
                body: None,
                auto_content_length: true,
                tags: Vec::new(),
                note: None,
            }
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);

            // Req 1: /to204 (keep-alive) -> 200 with body
            let _ = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("req1");
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: keep-alive\r\n\r\nold-body-data",
                )
                .await
                .expect("resp1");
            reader.get_mut().flush().await.expect("flush1");

            // Req 2 on SAME keep-alive connection: /after204 -> verifies zero stream desync!
            let _ = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("req2");
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: keep-alive\r\n\r\naligned",
                )
                .await
                .expect("resp2");
            reader.get_mut().flush().await.expect("flush2");

            // Req 3: HEAD /meta -> 200 with Content-Length: 12345 and no body
            let _ = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("req3");
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 12345\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("resp3");
            reader.get_mut().flush().await.expect("flush3");
        });

        let env = setup_proxy_with_hook(Some(Arc::new(Status204Hook))).await;
        let mut log = EventLog::new(env.events);
        let sock = TcpStream::connect(env.proxy.listen_addr)
            .await
            .expect("connect");
        let mut client = BufReader::new(sock);

        // 1) /to204 on keep-alive
        let req1 = format!(
            "GET http://127.0.0.1:{port}/to204 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n"
        );
        client.get_mut().write_all(req1.as_bytes()).await.unwrap();
        client.get_mut().flush().await.unwrap();
        let r1 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r1");
        assert_eq!(r1.status_code, 204);
        assert!(r1.body.is_empty());
        assert!(
            !String::from_utf8_lossy(&r1.raw_head)
                .to_ascii_lowercase()
                .contains("content-length")
        );

        // 2) Immediately send second request on the SAME keep-alive socket!
        let req2 = format!(
            "GET http://127.0.0.1:{port}/after204 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n"
        );
        client.get_mut().write_all(req2.as_bytes()).await.unwrap();
        client.get_mut().flush().await.unwrap();
        let r2 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r2 must not desync");
        assert_eq!(r2.status_code, 200);
        assert_eq!(r2.body, b"aligned");

        // 3) HEAD request with Response Intercept enabled -> Content-Length: 12345 preserved!
        env.proxy.intercept.set_enabled(true);
        let head_task = tokio::spawn(async move {
            let req3 = format!(
                "HEAD http://127.0.0.1:{port}/meta HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            client.get_mut().write_all(req3.as_bytes()).await.unwrap();
            client.get_mut().flush().await.unwrap();
            read_raw_response(&mut client, "HEAD", MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("r3")
        });

        let ev_req = log
            .wait_for(|ev| matches!(ev, ProxyEvent::InterceptQueued(r) if r.direction == InterceptDirection::Request))
            .await;
        let req_id = match ev_req {
            ProxyEvent::InterceptQueued(r) => r.id,
            _ => unreachable!(),
        };
        assert!(env.proxy.intercept.decide(
            req_id,
            InterceptDecision::ForwardOriginalAndInterceptResponse,
        ));

        let ev_resp = log
            .wait_for(|ev| matches!(ev, ProxyEvent::InterceptQueued(r) if r.direction == InterceptDirection::Response))
            .await;
        let resp_item = match ev_resp {
            ProxyEvent::InterceptQueued(r) => r,
            _ => unreachable!(),
        };
        assert!(env.proxy.intercept.decide(
            resp_item.id,
            InterceptDecision::ForwardModified {
                head_text: format!("{}\r\nX-Head-Edited: 1", resp_item.head_text),
                body: RequestBody::Utf8("ignored-body-on-head".to_owned()),
                auto_content_length: true,
                target_override: None,
                intercept_response: false,
            },
        ));

        let r3 = head_task.await.expect("head join");
        assert_eq!(r3.status_code, 200);
        assert!(r3.body.is_empty());
        let r3_head = String::from_utf8_lossy(&r3.raw_head);
        assert!(
            r3_head.contains("Content-Length: 12345"),
            "HEAD Content-Length must not be clobbered to 0: {r3_head:?}"
        );
        assert!(r3_head.contains("X-Head-Edited: 1"));

        server.await.expect("server");
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn plugin_on_request_empty_post_emits_content_length_zero() {
    use floatsuite_proxy::{
        ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
        ProxyRequestMutation, ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
    };

    struct ClearPostBodyHook;
    impl ProxyPluginHook for ClearPostBodyHook {
        fn has_request_hooks(&self) -> bool {
            true
        }
        fn has_response_hooks(&self) -> bool {
            false
        }
        fn matches_request(&self, meta: &ProxyRequestMeta) -> bool {
            meta.method == "POST"
        }
        fn matches_response(&self, _meta: &ProxyResponseMeta) -> bool {
            false
        }
        fn on_request(&self, input: ProxyRequestHookInput) -> ProxyRequestDecision {
            ProxyRequestDecision::Modify(ProxyRequestMutation {
                method: input.meta.method,
                path: input.meta.path,
                query: input.meta.query,
                headers: input.headers,
                body: Vec::new(),
                auto_content_length: true,
            })
        }
        fn on_response(&self, _input: ProxyResponseHookInput) -> ProxyResponseDecision {
            ProxyResponseDecision::default()
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req")
                .expect("req present");
            assert_eq!(req.method, "POST");
            assert_eq!(req.content_length, Some(0));
            assert!(req.body.is_empty());
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            reader.get_mut().flush().await.unwrap();
        });

        let env = setup_proxy_with_hook(Some(Arc::new(ClearPostBodyHook))).await;
        let sock = TcpStream::connect(env.proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let req = format!(
            "POST http://127.0.0.1:{port}/clear HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
        );
        client.get_mut().write_all(req.as_bytes()).await.unwrap();
        client.get_mut().flush().await.unwrap();
        let resp = read_raw_response(&mut client, "POST", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("resp");
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, b"ok");

        server.await.expect("server");
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn expect_100_continue_unblocks_client_and_relays_103_early_hints() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("read req")
                .expect("req");
            assert_eq!(req.method, "POST");
            assert_eq!(req.body, b"hello-after-100");
            // Emit 103 Early Hints interim response before final 200 OK.
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 103 Early Hints\r\nLink: </app.css>; rel=preload\r\n\r\n\
                      HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nDONE",
                )
                .await
                .unwrap();
            reader.get_mut().flush().await.unwrap();
        });

        let env = setup_proxy().await;
        let sock = TcpStream::connect(env.proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let head = format!(
            "POST http://127.0.0.1:{port}/upload HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Expect: 100-continue\r\n\
             Content-Length: 15\r\n\
             Connection: close\r\n\r\n"
        );
        client.get_mut().write_all(head.as_bytes()).await.unwrap();
        client.get_mut().flush().await.unwrap();

        // Client waits for `HTTP/1.1 100 Continue` BEFORE sending body (previously deadlocked).
        let interim_100 = floatsuite_core::http_wire::read_head_bytes(&mut client)
            .await
            .expect("read 100")
            .expect("100 head");
        assert!(
            String::from_utf8_lossy(&interim_100).starts_with("HTTP/1.1 100 Continue"),
            "expected 100 Continue, got: {:?}",
            String::from_utf8_lossy(&interim_100)
        );

        client.get_mut().write_all(b"hello-after-100").await.unwrap();
        client.get_mut().flush().await.unwrap();

        // Client must receive relayed 103 Early Hints before final 200 OK.
        let interim_103 = floatsuite_core::http_wire::read_head_bytes(&mut client)
            .await
            .expect("read 103")
            .expect("103 head");
        assert!(
            String::from_utf8_lossy(&interim_103).starts_with("HTTP/1.1 103 Early Hints"),
            "expected relayed 103 Early Hints, got: {:?}",
            String::from_utf8_lossy(&interim_103)
        );

        let final_resp = read_raw_response(&mut client, "POST", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("final resp");
        assert_eq!(final_resp.status_code, 200);
        assert_eq!(final_resp.body, b"DONE");

        server.await.expect("server");
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn plugin_internal_token_enforces_exact_match_when_configured_and_strips_header() {
    use floatsuite_proxy::{
        ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
        ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingHook(Arc<AtomicUsize>);
    impl ProxyPluginHook for CountingHook {
        fn has_request_hooks(&self) -> bool {
            true
        }
        fn has_response_hooks(&self) -> bool {
            false
        }
        fn matches_request(&self, _meta: &ProxyRequestMeta) -> bool {
            true
        }
        fn matches_response(&self, _meta: &ProxyResponseMeta) -> bool {
            false
        }
        fn on_request(&self, _input: ProxyRequestHookInput) -> ProxyRequestDecision {
            self.0.fetch_add(1, Ordering::SeqCst);
            ProxyRequestDecision::Pass
        }
        fn on_response(&self, _input: ProxyResponseHookInput) -> ProxyResponseDecision {
            ProxyResponseDecision::default()
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .expect("read req")
                    .expect("req");
                let head_low = String::from_utf8_lossy(&req.raw_head).to_ascii_lowercase();
                assert!(
                    !head_low.contains("x-floatsuite-plugin-internal"),
                    "internal header leaked upstream: {head_low}"
                );
                assert!(
                    !head_low.contains("proxy-authorization"),
                    "Proxy-Authorization leaked upstream: {head_low}"
                );
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await
                    .unwrap();
                reader.get_mut().flush().await.unwrap();
            }
        });

        let hook_hits = Arc::new(AtomicUsize::new(0));
        let env = setup_proxy_with_hook(Some(Arc::new(CountingHook(Arc::clone(&hook_hits))))).await;
        // Calling plugin_internal_token() enables strict exact-token verification.
        let secret = env.proxy.plugin_internal_token().to_owned();
        assert_eq!(secret.len(), 32);

        // 1) Spoofed static `: 1` MUST NOT bypass hooks once strict token is active.
        let sock1 = TcpStream::connect(env.proxy.listen_addr).await.unwrap();
        let mut c1 = BufReader::new(sock1);
        let spoof_req = format!(
            "GET http://127.0.0.1:{port}/spoof HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             {}: 1\r\n\
             Proxy-Authorization: Basic dXNlcjpwYXNz\r\n\
             Connection: close\r\n\r\n",
            floatsuite_proxy::server::PLUGIN_INTERNAL_HEADER
        );
        c1.get_mut().write_all(spoof_req.as_bytes()).await.unwrap();
        c1.get_mut().flush().await.unwrap();
        let r1 = read_raw_response(&mut c1, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r1");
        assert_eq!(r1.status_code, 200);
        assert_eq!(
            hook_hits.load(Ordering::SeqCst),
            1,
            "spoofed static header must not bypass hooks"
        );

        // 2) Exact per-session secret token DOES bypass hooks.
        let sock2 = TcpStream::connect(env.proxy.listen_addr).await.unwrap();
        let mut c2 = BufReader::new(sock2);
        let auth_req = format!(
            "GET http://127.0.0.1:{port}/real HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             {}: {secret}\r\n\
             Connection: close\r\n\r\n",
            floatsuite_proxy::server::PLUGIN_INTERNAL_HEADER
        );
        c2.get_mut().write_all(auth_req.as_bytes()).await.unwrap();
        c2.get_mut().flush().await.unwrap();
        let r2 = read_raw_response(&mut c2, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r2");
        assert_eq!(r2.status_code, 200);
        assert_eq!(
            hook_hits.load(Ordering::SeqCst),
            1,
            "valid session token must bypass hooks"
        );

        server.await.expect("server");
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn update_rules_invalidates_cached_keepalive_upstream_connection() {
    use floatsuite_core::proxy_rules::{HostOverrideRule, ProxyRuntimeRules};

    tokio::time::timeout(TEST_TIMEOUT, async {
        let l_a = TcpListener::bind("127.0.0.1:0").await.expect("bind A");
        let port = l_a.local_addr().unwrap().port();
        let l_b = TcpListener::bind("127.0.0.1:0").await.expect("bind B");
        let port_b = l_b.local_addr().unwrap().port();

        let srv_a = tokio::spawn(async move {
            let (sock, _) = l_a.accept().await.unwrap();
            let mut reader = BufReader::new(sock);
            // Upstream HTTP proxy receives CONNECT first, then the tunneled GET /step1.
            let _connect = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .unwrap();
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            reader.get_mut().flush().await.unwrap();
            let _req1 = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .unwrap();
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: keep-alive\r\n\r\nFROM_A",
                )
                .await
                .unwrap();
            reader.get_mut().flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let srv_b = tokio::spawn(async move {
            let (sock, _) = l_b.accept().await.unwrap();
            let mut reader = BufReader::new(sock);
            let _ = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .unwrap();
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nFROM_B",
                )
                .await
                .unwrap();
            reader.get_mut().flush().await.unwrap();
        });

        let env = setup_proxy().await;
        let mut rules1 = ProxyRuntimeRules::default();
        rules1.upstream_proxies.push(floatsuite_core::proxy_rules::UpstreamProxyRule {
            enabled: true,
            destination_host: "switch.local".to_owned(),
            kind: floatsuite_core::proxy_rules::UpstreamProxyKind::Http,
            proxy_host: "127.0.0.1".to_owned(),
            proxy_port: port,
            username: String::new(),
            password: String::new(),
        });
        env.proxy.update_rules(rules1);

        let sock = TcpStream::connect(env.proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);

        let req1 = format!(
            "GET http://switch.local:{port_b}/step1 HTTP/1.1\r\nHost: switch.local:{port_b}\r\nConnection: keep-alive\r\n\r\n"
        );
        client.get_mut().write_all(req1.as_bytes()).await.unwrap();
        client.get_mut().flush().await.unwrap();
        let r1 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r1");
        assert_eq!(r1.body, b"FROM_A");

        let mut rules2 = ProxyRuntimeRules::default();
        rules2.host_overrides.push(HostOverrideRule {
            enabled: true,
            host: "switch.local".to_owned(),
            ip: "127.0.0.1".to_owned(),
        });
        env.proxy.update_rules(rules2);

        let req2 = format!(
            "GET http://switch.local:{port_b}/step2 HTTP/1.1\r\nHost: switch.local:{port_b}\r\nConnection: close\r\n\r\n"
        );
        client.get_mut().write_all(req2.as_bytes()).await.unwrap();
        client.get_mut().flush().await.unwrap();
        let r2 = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("r2");
        assert_eq!(
            r2.body, b"FROM_B",
            "rules_version must invalidate cached keep-alive connection after update_rules"
        );

        let _ = srv_a.await;
        srv_b.await.unwrap();
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn decompressed_response_edit_forces_content_length_when_auto_cl_is_false() {
    use floatsuite_proxy::InterceptDirection;
    use std::io::Write as _;

    tokio::time::timeout(TEST_TIMEOUT, async {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(b"compressed-original-payload-with-lots-of-repetition-aaaaaaaaaaaa")
            .unwrap();
        let gz_bytes = gz.finish().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();
        let gz_c = gz_bytes.clone();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(sock);
            let _ = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                .await
                .unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                gz_c.len()
            );
            reader.get_mut().write_all(head.as_bytes()).await.unwrap();
            reader.get_mut().write_all(&gz_c).await.unwrap();
            reader.get_mut().flush().await.unwrap();
        });

        let env = setup_proxy().await;
        env.proxy.intercept.set_enabled(true);
        let mut log = EventLog::new(env.events);

        let proxy_addr = env.proxy.listen_addr;
        let client_task = tokio::spawn(async move {
            let sock = TcpStream::connect(proxy_addr).await.unwrap();
            let mut client = BufReader::new(sock);
            let req = format!(
                "GET http://127.0.0.1:{port}/gz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            client.get_mut().write_all(req.as_bytes()).await.unwrap();
            client.get_mut().flush().await.unwrap();
            read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("client resp")
        });

        let req_ev = log
            .wait_for(|ev| matches!(ev, ProxyEvent::InterceptQueued(r) if r.direction == InterceptDirection::Request))
            .await;
        let req_id = match req_ev {
            ProxyEvent::InterceptQueued(r) => r.id,
            _ => unreachable!(),
        };
        assert!(env
            .proxy
            .intercept
            .decide(req_id, InterceptDecision::ForwardOriginalAndInterceptResponse));

        let resp_ev = log
            .wait_for(|ev| matches!(ev, ProxyEvent::InterceptQueued(r) if r.direction == InterceptDirection::Response))
            .await;
        let resp_item = match resp_ev {
            ProxyEvent::InterceptQueued(r) => r,
            _ => unreachable!(),
        };
        assert!(resp_item.body_decompressed);

        let new_plain = "edited-plain-response-longer-than-gzip-bytes-012345678901234567890123456789";
        assert_ne!(new_plain.len(), gz_bytes.len());
        assert!(env.proxy.intercept.decide(
            resp_item.id,
            InterceptDecision::ForwardModified {
                head_text: resp_item.head_text,
                body: RequestBody::Utf8(new_plain.to_owned()),
                auto_content_length: false,
                target_override: None,
                intercept_response: false,
            },
        ));

        let resp = client_task.await.unwrap();
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, new_plain.as_bytes());
        let head_str = String::from_utf8_lossy(&resp.raw_head);
        assert!(!head_str.to_ascii_lowercase().contains("content-encoding"));
        assert!(
            head_str.contains(&format!("Content-Length: {}", new_plain.len())),
            "expected recalculated Content-Length even with auto_content_length=false: {head_str}"
        );

        server.await.unwrap();
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn oversized_request_still_executes_response_hooks_with_prefix() {
    use floatsuite_proxy::{
        ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
        ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
    };

    struct TagOversizedRespHook;
    impl ProxyPluginHook for TagOversizedRespHook {
        fn has_request_hooks(&self) -> bool {
            false
        }
        fn has_response_hooks(&self) -> bool {
            true
        }
        fn matches_request(&self, _meta: &ProxyRequestMeta) -> bool {
            false
        }
        fn matches_response(&self, _meta: &ProxyResponseMeta) -> bool {
            true
        }
        fn on_request(&self, _input: ProxyRequestHookInput) -> ProxyRequestDecision {
            ProxyRequestDecision::Pass
        }
        fn on_response(&self, input: ProxyResponseHookInput) -> ProxyResponseDecision {
            assert!(
                !input.req_body.is_empty(),
                "oversized request should still pass captured prefix to on_response"
            );
            ProxyResponseDecision {
                body: Some(b"HOOKED_OVERSIZED_RESP".to_vec()),
                auto_content_length: true,
                tags: vec!["oversized-hooked".to_owned()],
                ..Default::default()
            }
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let oversized_len = MAX_CAPTURE_BODY_BYTES + 4096;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(sock);
            let _head = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                .await
                .unwrap()
                .unwrap();
            let mut drained = 0usize;
            let mut buf = vec![0u8; 64 * 1024];
            while drained < oversized_len {
                let n = tokio::io::AsyncReadExt::read(&mut reader, &mut buf)
                    .await
                    .unwrap();
                assert!(n > 0);
                drained += n;
            }
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nORIG")
                .await
                .unwrap();
            reader.get_mut().flush().await.unwrap();
        });

        let env = setup_proxy_with_hook(Some(Arc::new(TagOversizedRespHook))).await;
        let sock = TcpStream::connect(env.proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let head = format!(
            "POST http://127.0.0.1:{port}/huge HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Content-Length: {oversized_len}\r\n\
             Connection: close\r\n\r\n"
        );
        client.get_mut().write_all(head.as_bytes()).await.unwrap();
        let chunk = vec![b'A'; 64 * 1024];
        let mut remaining = oversized_len;
        while remaining > 0 {
            let take = remaining.min(chunk.len());
            client.get_mut().write_all(&chunk[..take]).await.unwrap();
            remaining -= take;
        }
        client.get_mut().flush().await.unwrap();

        let resp = read_raw_response(&mut client, "POST", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("resp");
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, b"HOOKED_OVERSIZED_RESP");

        server.await.unwrap();
        env.proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_target_returns_502_without_emitting_proxy_runtime_error() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        // Reserve and immediately release a localhost port so connecting to it yields ECONNREFUSED.
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let closed_port = closed_listener.local_addr().expect("addr").port();
        drop(closed_listener);

        let env = setup_proxy().await;
        let sock = TcpStream::connect(env.proxy.listen_addr)
            .await
            .expect("connect proxy");
        let mut client = BufReader::new(sock);
        let req = format!(
            "GET http://127.0.0.1:{closed_port}/probe HTTP/1.1\r\n\
             Host: 127.0.0.1:{closed_port}\r\n\
             Connection: close\r\n\r\n"
        );
        client.get_mut().write_all(req.as_bytes()).await.unwrap();
        client.get_mut().flush().await.unwrap();

        let resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read 502 response");
        assert_eq!(resp.status_code, 502);

        env.proxy.stop().await;
        let mut proxy_errors = Vec::new();
        while let Ok(ev) = env.events.try_recv() {
            if let ProxyEvent::Error(msg) = ev {
                proxy_errors.push(msg);
            }
        }
        assert!(
            proxy_errors.is_empty(),
            "per-request target connection refusal must not emit ProxyEvent::Error, got: {proxy_errors:?}"
        );
    })
    .await
    .expect("timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_tunnel_dedicated_listener_relays_http_and_https_mitm_without_upstream_tcp_and_strips_encoding()
{
    use floatsuite_proxy::{
        BROWSER_RELAY_HEADER, BrowserRelayRequest, BrowserRelayResponse, BrowserRelayTransport,
        ProxyBrowserRelay, start_browser_tunnel_proxy,
    };
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;

    struct MockRelay {
        seen: Arc<Mutex<Vec<BrowserRelayRequest>>>,
    }

    impl ProxyBrowserRelay for MockRelay {
        fn relay(
            &self,
            req: BrowserRelayRequest,
        ) -> Pin<Box<dyn Future<Output = Result<BrowserRelayResponse, String>> + Send>> {
            let seen = Arc::clone(&self.seen);
            Box::pin(async move {
                let fail = req.origin_target == "/fail";
                let transport_label = match req.transport_override {
                    Some(BrowserRelayTransport::Xhr) => "browser-tunnel-cdp-xhr",
                    _ => "browser-tunnel-cdp",
                };
                seen.lock().unwrap().push(req);
                if fail {
                    return Err("Browser Console 未连接".to_owned());
                }
                Ok(BrowserRelayResponse {
                    status: 200,
                    status_text: "OK".to_owned(),
                    headers: vec![
                        ("Content-Type".to_owned(), "application/json".to_owned()),
                        // Deliberately stale encoding & length headers as returned by browser
                        // fetch() after transparent decompression — proxy MUST strip/recompute.
                        ("Content-Encoding".to_owned(), "gzip".to_owned()),
                        ("Content-Length".to_owned(), "9999".to_owned()),
                        ("X-From-Browser".to_owned(), "yes".to_owned()),
                    ],
                    body: br#"{"signed":true}"#.to_vec(),
                    elapsed_ms: 7,
                    transport_label,
                })
            })
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let (_dir, ca, _store) = setup_ca_and_store();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = unbounded();
        let tunnel = start_browser_tunnel_proxy(
            "127.0.0.1:0".to_owned(),
            Arc::clone(&ca),
            Arc::new(MockRelay {
                seen: Arc::clone(&seen),
            }),
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start browser tunnel");

        // 1) Plain HTTP POST to an unresolvable host — must never touch upstream TCP.
        let sock = TcpStream::connect(tunnel.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let req = "POST http://nonexistent.invalid/api/sign HTTP/1.1\r\n\
                   Host: nonexistent.invalid\r\n\
                   Content-Type: application/json\r\n\
                   Content-Length: 10\r\n\
                   Connection: close\r\n\r\n\
                   {\"a\":1234}";
        client.get_mut().write_all(req.as_bytes()).await.unwrap();
        client.get_mut().flush().await.unwrap();

        let resp = read_raw_response(&mut client, "POST", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("http tunnel response");
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, br#"{"signed":true}"#);
        let head_lower = String::from_utf8_lossy(&resp.raw_head).to_ascii_lowercase();
        assert!(head_lower.contains("x-from-browser: yes"));
        assert!(head_lower.contains("x-floatsuite-transport: browser-tunnel-cdp"));
        assert!(
            !head_lower.contains("content-encoding:"),
            "decompressed browser body must not carry stale Content-Encoding: {head_lower}"
        );
        assert!(head_lower.contains("content-length: 15"));

        // 2) HTTPS CONNECT MITM with per-request XHR override header (which must be stripped).
        let sock_tls = TcpStream::connect(tunnel.listen_addr).await.unwrap();
        let mut raw_client = BufReader::new(sock_tls);
        raw_client
            .get_mut()
            .write_all(
                b"CONNECT nonexistent.invalid:443 HTTP/1.1\r\nHost: nonexistent.invalid:443\r\n\r\n",
            )
            .await
            .unwrap();
        raw_client.get_mut().flush().await.unwrap();
        let mut connect_line = String::new();
        raw_client.read_line(&mut connect_line).await.unwrap();
        assert!(connect_line.starts_with("HTTP/1.1 200"));
        let mut blank = String::new();
        raw_client.read_line(&mut blank).await.unwrap();

        let connector = TlsConnector::from(client_config_trusting_ca(ca.ca_cert_der()));
        let server_name = ServerName::try_from("nonexistent.invalid".to_owned()).unwrap();
        let tls_stream = connector
            .connect(server_name, raw_client.into_inner())
            .await
            .expect("tls connect to browser tunnel");
        let mut tls_client = BufReader::new(tls_stream);
        let https_req = format!(
            "GET /secure/xhr HTTP/1.1\r\n\
             Host: nonexistent.invalid\r\n\
             {BROWSER_RELAY_HEADER}: xhr\r\n\
             Connection: close\r\n\r\n"
        );
        tls_client
            .get_mut()
            .write_all(https_req.as_bytes())
            .await
            .unwrap();
        tls_client.get_mut().flush().await.unwrap();
        let https_resp = read_raw_response(&mut tls_client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("https tunnel response");
        assert_eq!(https_resp.status_code, 200);
        assert_eq!(https_resp.body, br#"{"signed":true}"#);
        let https_head = String::from_utf8_lossy(&https_resp.raw_head).to_ascii_lowercase();
        assert!(https_head.contains("x-floatsuite-transport: browser-tunnel-cdp-xhr"));

        // 3) Relay error returns informative 502 Bad Gateway without emitting ProxyEvent::Error.
        let sock_err = TcpStream::connect(tunnel.listen_addr).await.unwrap();
        let mut err_client = BufReader::new(sock_err);
        err_client
            .get_mut()
            .write_all(
                b"GET http://nonexistent.invalid/fail HTTP/1.1\r\nHost: nonexistent.invalid\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        err_client.get_mut().flush().await.unwrap();
        let err_resp = read_raw_response(&mut err_client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("502 relay error response");
        assert_eq!(err_resp.status_code, 502);
        assert_eq!(
            String::from_utf8_lossy(&err_resp.body),
            "Browser Console 未连接"
        );

        let recorded = seen.lock().unwrap().clone();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].via_dedicated_tunnel);
        assert_eq!(recorded[0].target.scheme, "http");
        assert_eq!(recorded[0].body, br#"{"a":1234}"#);
        assert!(recorded[1].via_dedicated_tunnel);
        assert_eq!(recorded[1].target.scheme, "https");
        assert_eq!(recorded[1].transport_override, Some(BrowserRelayTransport::Xhr));
        assert!(
            !String::from_utf8_lossy(&recorded[1].raw_head)
                .to_ascii_lowercase()
                .contains("x-floatsuite-browser"),
            "trigger header must be stripped before reaching browser relay"
        );

        tunnel.stop().await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, ProxyEvent::Error(_)),
                "unexpected ProxyEvent::Error: {ev:?}"
            );
        }
    })
    .await
    .expect("timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_proxy_header_trigger_relays_strips_header_and_respects_live_toggle() {
    use floatsuite_proxy::{
        BROWSER_RELAY_HEADER, BrowserRelayRequest, BrowserRelayResponse, BrowserRelayTransport,
        ProxyBrowserRelay,
    };
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::AtomicBool;

    struct ToggleRelay {
        enabled: Arc<AtomicBool>,
        hits: Arc<AtomicUsize>,
    }

    impl ProxyBrowserRelay for ToggleRelay {
        fn should_relay_on_header(&self) -> bool {
            self.enabled.load(Ordering::Acquire)
        }
        fn relay(
            &self,
            req: BrowserRelayRequest,
        ) -> Pin<Box<dyn Future<Output = Result<BrowserRelayResponse, String>> + Send>> {
            let hits = Arc::clone(&self.hits);
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                assert!(!req.via_dedicated_tunnel);
                assert_eq!(req.transport_override, Some(BrowserRelayTransport::Xhr));
                assert!(
                    !String::from_utf8_lossy(&req.raw_head)
                        .to_ascii_lowercase()
                        .contains("x-floatsuite-browser")
                );
                Ok(BrowserRelayResponse {
                    status: 200,
                    status_text: "OK".to_owned(),
                    headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
                    body: b"FROM_BROWSER_XHR".to_vec(),
                    elapsed_ms: 5,
                    transport_label: "browser-tunnel-cdp-xhr",
                })
            })
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let upstream_hits = Arc::new(AtomicUsize::new(0));
        let upstream_hits_srv = Arc::clone(&upstream_hits);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (sock, _) = listener.accept().await.unwrap();
                upstream_hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(sock);
                let (req, _) = read_raw_request(&mut reader, MAX_CAPTURE_BODY_BYTES)
                    .await
                    .unwrap()
                    .unwrap();
                let head_lower = String::from_utf8_lossy(&req.raw_head).to_ascii_lowercase();
                assert!(
                    !head_lower.contains("x-floatsuite-browser"),
                    "X-FloatSuite-Browser must NEVER leak upstream even when header trigger is disabled: {head_lower}"
                );
                reader
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\nFROM_UPSTREAM",
                    )
                    .await
                    .unwrap();
                reader.get_mut().flush().await.unwrap();
            }
        });

        let relay_enabled = Arc::new(AtomicBool::new(true));
        let relay_hits = Arc::new(AtomicUsize::new(0));
        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, rx) = unbounded();
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules: Default::default(),
                browser_relay: Some(Arc::new(ToggleRelay {
                    enabled: Arc::clone(&relay_enabled),
                    hits: Arc::clone(&relay_hits),
                })),
                browser_relay_mode: floatsuite_proxy::BrowserRelayMode::HeaderTriggered,
            },
            ca,
            Arc::clone(&store),
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start main proxy");

        // 1) With header + enabled -> relayed via browser, upstream untouched.
        let sock1 = TcpStream::connect(proxy.listen_addr).await.unwrap();
        let mut c1 = BufReader::new(sock1);
        let r1 = format!(
            "GET http://127.0.0.1:{port}/via-browser HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             {BROWSER_RELAY_HEADER}: xhr\r\n\
             Connection: close\r\n\r\n"
        );
        c1.get_mut().write_all(r1.as_bytes()).await.unwrap();
        c1.get_mut().flush().await.unwrap();
        let resp1 = read_raw_response(&mut c1, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(resp1.status_code, 200);
        assert_eq!(resp1.body, b"FROM_BROWSER_XHR");
        assert_eq!(relay_hits.load(Ordering::SeqCst), 1);
        assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);

        // 2) Normal request without header -> goes straight to upstream.
        let sock2 = TcpStream::connect(proxy.listen_addr).await.unwrap();
        let mut c2 = BufReader::new(sock2);
        let r2 = format!(
            "GET http://127.0.0.1:{port}/normal HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        c2.get_mut().write_all(r2.as_bytes()).await.unwrap();
        c2.get_mut().flush().await.unwrap();
        let resp2 = read_raw_response(&mut c2, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(resp2.body, b"FROM_UPSTREAM");

        // 3) Live disable header trigger -> header request goes upstream with header stripped!
        relay_enabled.store(false, Ordering::Release);
        let sock3 = TcpStream::connect(proxy.listen_addr).await.unwrap();
        let mut c3 = BufReader::new(sock3);
        let r3 = format!(
            "GET http://127.0.0.1:{port}/disabled HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             {BROWSER_RELAY_HEADER}: fetch\r\n\
             Connection: close\r\n\r\n"
        );
        c3.get_mut().write_all(r3.as_bytes()).await.unwrap();
        c3.get_mut().flush().await.unwrap();
        let resp3 = read_raw_response(&mut c3, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(resp3.body, b"FROM_UPSTREAM");
        assert_eq!(relay_hits.load(Ordering::SeqCst), 1);
        assert_eq!(upstream_hits.load(Ordering::SeqCst), 2);

        server.await.unwrap();

        let mut tagged_tunnel = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !tagged_tunnel && std::time::Instant::now() < deadline {
            if let Ok(ProxyEvent::HistoryAdded(s)) = rx.recv_timeout(Duration::from_millis(50))
                && s.path == "/via-browser"
                && s.tags.iter().any(|t| t == "browser-tunnel")
            {
                tagged_tunnel = true;
            }
        }
        assert!(
            tagged_tunnel,
            "header-triggered browser relay should be recorded in History with browser-tunnel tag"
        );
        proxy.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dedicated_browser_tunnel_preserves_head_content_length_and_sanitizes_reason() {
    use floatsuite_proxy::{
        BrowserRelayMode, BrowserRelayRequest, BrowserRelayResponse, ProxyBrowserRelay,
    };
    use std::future::Future;
    use std::pin::Pin;

    struct HeadRelay;
    impl ProxyBrowserRelay for HeadRelay {
        fn relay(
            &self,
            req: BrowserRelayRequest,
        ) -> Pin<Box<dyn Future<Output = Result<BrowserRelayResponse, String>> + Send>> {
            Box::pin(async move {
                assert!(req.via_dedicated_tunnel);
                assert_eq!(req.method, "HEAD");
                Ok(BrowserRelayResponse {
                    status: 200,
                    status_text: "OK\r\nX-Evil: injected".to_owned(),
                    headers: vec![
                        ("Content-Type".to_owned(), "application/octet-stream".to_owned()),
                        ("Content-Length".to_owned(), "987654".to_owned()),
                    ],
                    body: Vec::new(),
                    elapsed_ms: 2,
                    transport_label: "browser-tunnel-cdp",
                })
            })
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, _rx) = unbounded();
        let tunnel = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules: Default::default(),
                browser_relay: Some(Arc::new(HeadRelay)),
                browser_relay_mode: BrowserRelayMode::Always,
            },
            ca,
            store,
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start tunnel");

        let sock = TcpStream::connect(tunnel.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        client
            .get_mut()
            .write_all(
                b"HEAD http://nonexistent.invalid/large.bin HTTP/1.1\r\n\
                  Host: nonexistent.invalid\r\n\
                  Connection: close\r\n\r\n",
            )
            .await
            .unwrap();
        client.get_mut().flush().await.unwrap();

        let resp = read_raw_response(&mut client, "HEAD", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("read HEAD response");
        assert_eq!(resp.status_code, 200);
        assert!(resp.body.is_empty());
        let head = String::from_utf8_lossy(&resp.raw_head);
        assert!(
            head.contains("Content-Length: 987654"),
            "HEAD response must preserve upstream Content-Length: {head}"
        );
        assert!(
            !head.contains("Content-Length: 0"),
            "HEAD response must not clobber Content-Length to 0: {head}"
        );
        assert!(
            !head.contains("\r\nX-Evil:"),
            "CRLF in status_text must not inject response headers: {head}"
        );

        tunnel.stop().await;
    })
    .await
    .expect("timeout");
}

#[tokio::test]
async fn mitm_proxy_streams_sse_chunks_immediately_without_buffering_even_with_response_intercept() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        // Upstream SSE server: emits first event immediately, then waits for client signal
        // before emitting the second event — proving the proxy flushed event #1 live!
        let (got_first_tx, got_first_rx) = tokio::sync::oneshot::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            sock.write_all(head).await.unwrap();
            let ev1 = b"data: hello-1\n\n";
            let c1 = format!("{:x}\r\n", ev1.len());
            sock.write_all(c1.as_bytes()).await.unwrap();
            sock.write_all(ev1).await.unwrap();
            sock.write_all(b"\r\n").await.unwrap();
            sock.flush().await.unwrap();

            // Wait until client actually received event #1 through the proxy!
            got_first_rx.await.unwrap();

            let ev2 = b"data: hello-2\n\n";
            let c2 = format!("{:x}\r\n", ev2.len());
            sock.write_all(c2.as_bytes()).await.unwrap();
            sock.write_all(ev2).await.unwrap();
            sock.write_all(b"\r\n0\r\n\r\n").await.unwrap();
            sock.flush().await.unwrap();
        });

        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, _rx) = unbounded();
        let mut rules = floatsuite_core::proxy_rules::ProxyRuntimeRules::default();
        rules.intercept.intercept_responses = true;
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules,
                browser_relay: None,
                browser_relay_mode: floatsuite_proxy::BrowserRelayMode::HeaderTriggered,
            },
            ca,
            store,
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start proxy");

        let mut client = TcpStream::connect(proxy.listen_addr).await.unwrap();
        let req = format!(
            "GET http://127.0.0.1:{}/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n",
            up_addr.port(),
            up_addr.port()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        client.flush().await.unwrap();

        let mut received = Vec::new();
        let mut tmp = [0u8; 512];
        while !String::from_utf8_lossy(&received).contains("data: hello-1") {
            let n = client.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF before first SSE event");
            received.extend_from_slice(&tmp[..n]);
        }
        let _ = got_first_tx.send(());

        while !String::from_utf8_lossy(&received).contains("data: hello-2") {
            let n = client.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF before second SSE event");
            received.extend_from_slice(&tmp[..n]);
        }

        server.await.unwrap();
        proxy.stop().await;
    })
    .await
    .expect("SSE live streaming through proxy timed out");
}

#[tokio::test]
async fn mitm_proxy_captures_and_intercepts_websocket_frames_with_modify_and_drop() {
    use floatsuite_core::storage::WsMessageFilter;
    use floatsuite_core::ws_wire::{
        MAX_WS_CAPTURE_BYTES, WsDirection, WsOpcode, compute_ws_accept_key, read_ws_frame,
        write_ws_frame,
    };

    tokio::time::timeout(TEST_TIMEOUT, async {
        // Mock WebSocket echo/push server verifying extensions were stripped + tampered C->S frame received.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let req_head = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                .await
                .unwrap()
                .unwrap();
            let head_str = String::from_utf8_lossy(&req_head);
            assert!(
                !head_str.to_ascii_lowercase().contains("sec-websocket-extensions"),
                "proxy must strip Sec-WebSocket-Extensions by default: {head_str}"
            );
            let key = head_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap();
            let accept = compute_ws_accept_key(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            reader.get_mut().flush().await.unwrap();

            // Receive tampered C->S message
            let c_msg = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                .await
                .unwrap()
                .unwrap();
            assert!(c_msg.masked, "proxy must re-mask C->S WebSocket frames");
            assert_eq!(c_msg.opcode, WsOpcode::Text);
            assert_eq!(c_msg.payload, b"tampered-from-proxy");

            // Send two S->C messages: #1 will be dropped by intercept, #2 will be forwarded!
            write_ws_frame(
                reader.get_mut(),
                WsOpcode::Text,
                b"secret-drop-me",
                false,
                true,
                false,
            )
            .await
            .unwrap();
            write_ws_frame(
                reader.get_mut(),
                WsOpcode::Text,
                b"visible-server-msg",
                false,
                true,
                false,
            )
            .await
            .unwrap();

            let _ = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES).await;
        });

        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, rx) = unbounded();
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules: Default::default(),
                browser_relay: None,
                browser_relay_mode: floatsuite_proxy::BrowserRelayMode::HeaderTriggered,
            },
            ca,
            Arc::clone(&store),
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start proxy");

        // Handshake through HTTP proxy (before enabling intercept so upgrade passes straight through)
        let sock = TcpStream::connect(proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let upgrade_req = format!(
            "GET http://127.0.0.1:{}/ws/chat HTTP/1.1\r\n\
             Host: 127.0.0.1:{}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Extensions: permessage-deflate\r\n\r\n",
            up_addr.port(),
            up_addr.port()
        );
        client
            .get_mut()
            .write_all(upgrade_req.as_bytes())
            .await
            .unwrap();
        client.get_mut().flush().await.unwrap();

        let up_resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(up_resp.status_code, 101);

        // Enable Burp-style WS interception!
        proxy.intercept.set_enabled(true);

        // Client sends frame -> proxy intercepts -> user modifies to "tampered-from-proxy"
        write_ws_frame(
            client.get_mut(),
            WsOpcode::Text,
            b"original-client-msg",
            true,
            true,
            false,
        )
        .await
        .unwrap();

        // Wait for C->S InterceptQueued event and modify it
        let mut ws_intercepted_c2s = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            while let Ok(ev) = rx.try_recv() {
                if let ProxyEvent::InterceptQueued(item) = ev
                    && item.direction == floatsuite_proxy::InterceptDirection::WsClientToServer
                {
                    ws_intercepted_c2s = Some(item);
                    break;
                }
            }
            if ws_intercepted_c2s.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let item_c2s = ws_intercepted_c2s.expect("expected C->S WS frame in intercept queue");
        assert_eq!(
            item_c2s.body,
            RequestBody::Utf8("original-client-msg".to_owned())
        );
        proxy.intercept.decide(
            item_c2s.id,
            InterceptDecision::ForwardModified {
                head_text: item_c2s.head_text,
                body: RequestBody::Utf8("tampered-from-proxy".to_owned()),
                auto_content_length: false,
                target_override: None,
                intercept_response: false,
            },
        );

        // Server sends 2 frames: intercept #1 -> Drop, intercept #2 -> ForwardOriginal
        let mut handled_s2c = 0usize;
        while handled_s2c < 2 && tokio::time::Instant::now() < deadline {
            while let Ok(ev) = rx.try_recv() {
                if let ProxyEvent::InterceptQueued(item) = ev
                    && item.direction == floatsuite_proxy::InterceptDirection::WsServerToClient
                {
                    if item.body == RequestBody::Utf8("secret-drop-me".to_owned()) {
                        proxy.intercept.decide(item.id, InterceptDecision::Drop);
                        handled_s2c += 1;
                    } else if item.body == RequestBody::Utf8("visible-server-msg".to_owned()) {
                        proxy
                            .intercept
                            .decide(item.id, InterceptDecision::ForwardOriginal);
                        handled_s2c += 1;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(handled_s2c, 2, "expected both S->C WS frames to be intercepted");

        // Client must ONLY receive "visible-server-msg" (dropped frame must never arrive, socket still open!)
        let received = read_ws_frame(&mut client, MAX_WS_CAPTURE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert!(!received.masked, "S->C frame to client must be unmasked");
        assert_eq!(received.payload, b"visible-server-msg");

        // Close cleanly
        let _ = write_ws_frame(client.get_mut(), WsOpcode::Close, &[], true, true, false).await;
        drop(client);
        server.await.unwrap();

        // Verify all 3 WS frames (1 edited C->S, 1 dropped S->C, 1 forwarded S->C) were recorded in history.flow!
        let mut msgs = Vec::new();
        for _ in 0..50 {
            msgs = store
                .query_ws_messages(&WsMessageFilter::default())
                .unwrap();
            if msgs.len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            msgs.iter().any(|m| m.direction == WsDirection::ClientToServer
                && m.edited
                && m.preview.contains("tampered-from-proxy")),
            "expected edited C->S frame in ws_messages: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.direction == WsDirection::ServerToClient
                && m.dropped
                && m.preview.contains("secret-drop-me")),
            "expected dropped S->C frame in ws_messages: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.direction == WsDirection::ServerToClient
                && !m.dropped
                && m.preview.contains("visible-server-msg")),
            "expected forwarded S->C frame in ws_messages: {msgs:?}"
        );

        proxy.stop().await;
    })
    .await
    .expect("WebSocket MITM capture & intercept test timed out");
}

#[tokio::test]
async fn mitm_proxy_ws_disconnect_cancels_paused_intercept_and_exits_half_open_session() {
    use floatsuite_core::ws_wire::{
        MAX_WS_CAPTURE_BYTES, WsOpcode, compute_ws_accept_key, write_ws_frame,
    };

    tokio::time::timeout(TEST_TIMEOUT, async {
        // Upstream accepts WS, pushes a frame to client (which pauses in Intercept), then holds socket open.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let req_head = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                .await
                .unwrap()
                .unwrap();
            let key = String::from_utf8_lossy(&req_head)
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap();
            let accept = compute_ws_accept_key(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            reader.get_mut().flush().await.unwrap();

            write_ws_frame(
                reader.get_mut(),
                WsOpcode::Text,
                b"paused-in-intercept",
                false,
                true,
                false,
            )
            .await
            .unwrap();

            // Hold upstream open (ignoring half-close) to simulate a sluggish server!
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, rx) = unbounded();
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules: Default::default(),
                browser_relay: None,
                browser_relay_mode: floatsuite_proxy::BrowserRelayMode::HeaderTriggered,
            },
            ca,
            Arc::clone(&store),
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start proxy");

        let sock = TcpStream::connect(proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let upgrade_req = format!(
            "GET http://127.0.0.1:{}/ws/hang HTTP/1.1\r\n\
             Host: 127.0.0.1:{}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            up_addr.port(),
            up_addr.port()
        );
        client
            .get_mut()
            .write_all(upgrade_req.as_bytes())
            .await
            .unwrap();
        client.get_mut().flush().await.unwrap();

        let up_resp = read_raw_response(&mut client, "GET", MAX_WS_CAPTURE_BYTES)
            .await
            .unwrap();
        assert_eq!(up_resp.status_code, 101);

        // Enable intercept so the server's S->C frame pauses inside PendingIntercept::wait().
        proxy.intercept.set_enabled(true);

        let mut log = EventLog::new(rx);
        let queued = log
            .wait_for(|ev| {
                matches!(
                    ev,
                    ProxyEvent::InterceptQueued(r)
                        if r.direction == floatsuite_proxy::InterceptDirection::WsServerToClient
                )
            })
            .await;
        let queued_id = match queued {
            ProxyEvent::InterceptQueued(r) => r.id,
            _ => unreachable!(),
        };
        assert_eq!(proxy.intercept.pending_ids(), vec![queued_id]);

        // Abruptly drop client WITHOUT resolving the S->C intercept item!
        drop(client);

        // The paused S->C half must abort immediately, auto-cancelling the Intercept entry.
        log.wait_for(|ev| matches!(ev, ProxyEvent::InterceptResolved(id) if *id == queued_id))
            .await;
        assert!(proxy.intercept.pending_ids().is_empty());

        server.abort();
        proxy.stop().await;
    })
    .await
    .expect("half-open WS disconnect cleanup timed out");
}

#[tokio::test]
async fn mitm_proxy_ws_streams_oversized_fragmented_message_verbatim_and_marks_truncated() {
    use floatsuite_core::storage::WsMessageFilter;
    use floatsuite_core::ws_wire::{
        MAX_WS_CAPTURE_BYTES, WsOpcode, compute_ws_accept_key, read_ws_frame, write_ws_frame,
    };

    tokio::time::timeout(Duration::from_secs(20), async {
        // 4 fragments x 4 MiB = 16 MiB (> 10 MiB MAX_WS_CAPTURE_BYTES), covering both the
        // threshold-crossing flush and subsequent streaming continuation frames.
        let frag_size = 4 * 1024 * 1024;
        let expected_total = frag_size * 4;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let req_head = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                .await
                .unwrap()
                .unwrap();
            let key = String::from_utf8_lossy(&req_head)
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap();
            let accept = compute_ws_accept_key(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            reader.get_mut().flush().await.unwrap();

            // Receive all streamed fragments and verify byte-for-byte integrity across all 16 MiB!
            let mut reassembled = Vec::with_capacity(expected_total);
            let mut frame_idx = 0usize;
            loop {
                let f = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                    .await
                    .unwrap()
                    .unwrap();
                if frame_idx == 0 {
                    assert_eq!(f.opcode, WsOpcode::Binary);
                } else {
                    assert_eq!(f.opcode, WsOpcode::Continuation);
                }
                reassembled.extend_from_slice(&f.payload);
                frame_idx += 1;
                if f.fin {
                    break;
                }
            }
            assert_eq!(reassembled.len(), expected_total);
            for (seg, expected_byte) in (*b"ABCD").into_iter().enumerate() {
                let start = seg * frag_size;
                assert!(
                    reassembled[start..start + frag_size]
                        .iter()
                        .all(|&b| b == expected_byte),
                    "segment {seg} corrupted!"
                );
            }

            write_ws_frame(reader.get_mut(), WsOpcode::Text, b"ack-16m", false, true, false)
                .await
                .unwrap();
            let _ = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES).await;
        });

        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, _rx) = unbounded();
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules: Default::default(),
                browser_relay: None,
                browser_relay_mode: floatsuite_proxy::BrowserRelayMode::HeaderTriggered,
            },
            ca,
            Arc::clone(&store),
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start proxy");

        let sock = TcpStream::connect(proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let upgrade_req = format!(
            "GET http://127.0.0.1:{}/ws/big HTTP/1.1\r\n\
             Host: 127.0.0.1:{}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            up_addr.port(),
            up_addr.port()
        );
        client
            .get_mut()
            .write_all(upgrade_req.as_bytes())
            .await
            .unwrap();
        client.get_mut().flush().await.unwrap();
        let up_resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(up_resp.status_code, 101);

        // Send 4 x 4 MiB fragments (total 16 MiB > 10 MiB capture cap).
        let f1 = vec![b'A'; frag_size];
        let f2 = vec![b'B'; frag_size];
        let f3 = vec![b'C'; frag_size];
        let f4 = vec![b'D'; frag_size];
        write_ws_frame(client.get_mut(), WsOpcode::Binary, &f1, true, false, false)
            .await
            .unwrap();
        write_ws_frame(
            client.get_mut(),
            WsOpcode::Continuation,
            &f2,
            true,
            false,
            false,
        )
        .await
        .unwrap();
        write_ws_frame(
            client.get_mut(),
            WsOpcode::Continuation,
            &f3,
            true,
            false,
            false,
        )
        .await
        .unwrap();
        write_ws_frame(
            client.get_mut(),
            WsOpcode::Continuation,
            &f4,
            true,
            true,
            false,
        )
        .await
        .unwrap();

        let ack = read_ws_frame(&mut client, MAX_WS_CAPTURE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack.payload, b"ack-16m");

        let _ = write_ws_frame(client.get_mut(), WsOpcode::Close, &[], true, true, false).await;
        drop(client);
        server.await.unwrap();

        // Wait for batched WS writer to persist the truncated oversized record.
        let mut msgs = Vec::new();
        for _ in 0..50 {
            msgs = store
                .query_ws_messages(&WsMessageFilter::default())
                .unwrap();
            if msgs.iter().any(|m| m.opcode == WsOpcode::Binary && m.truncated) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let big = msgs
            .iter()
            .find(|m| m.opcode == WsOpcode::Binary)
            .expect("oversized fragmented message must be recorded");
        assert!(big.truncated, "oversized fragmented message must be marked truncated");
        assert_eq!(big.payload_len, MAX_WS_CAPTURE_BYTES);

        proxy.stop().await;
    })
    .await
    .expect("oversized fragmented WS streaming test timed out");
}

#[tokio::test]
async fn mitm_proxy_ws_batched_burst_persists_all_frames() {
    use floatsuite_core::storage::WsMessageFilter;
    use floatsuite_core::ws_wire::{
        MAX_WS_CAPTURE_BYTES, WsOpcode, compute_ws_accept_key, read_ws_frame, write_ws_frame,
    };

    const BURST_COUNT: usize = 200;

    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let req_head = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                .await
                .unwrap()
                .unwrap();
            let key = String::from_utf8_lossy(&req_head)
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap();
            let accept = compute_ws_accept_key(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            reader.get_mut().flush().await.unwrap();

            for i in 0..BURST_COUNT {
                let f = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(f.payload, format!("burst-{i}").as_bytes());
            }
            write_ws_frame(reader.get_mut(), WsOpcode::Text, b"done", false, true, false)
                .await
                .unwrap();
            let _ = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES).await;
        });

        let (_dir, ca, store) = setup_ca_and_store();
        let (tx, _rx) = unbounded();
        let proxy = start_proxy(
            ProxyConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules: Default::default(),
                browser_relay: None,
                browser_relay_mode: floatsuite_proxy::BrowserRelayMode::HeaderTriggered,
            },
            ca,
            Arc::clone(&store),
            tx,
            Arc::new(|| {}),
        )
        .await
        .expect("start proxy");

        let sock = TcpStream::connect(proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let upgrade_req = format!(
            "GET http://127.0.0.1:{}/ws/burst HTTP/1.1\r\n\
             Host: 127.0.0.1:{}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            up_addr.port(),
            up_addr.port()
        );
        client
            .get_mut()
            .write_all(upgrade_req.as_bytes())
            .await
            .unwrap();
        client.get_mut().flush().await.unwrap();
        let up_resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(up_resp.status_code, 101);

        for i in 0..BURST_COUNT {
            write_ws_frame(
                client.get_mut(),
                WsOpcode::Text,
                format!("burst-{i}").as_bytes(),
                true,
                true,
                false,
            )
            .await
            .unwrap();
        }
        let done = read_ws_frame(&mut client, MAX_WS_CAPTURE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.payload, b"done");

        let _ = write_ws_frame(client.get_mut(), WsOpcode::Close, &[], true, true, false).await;
        drop(client);
        server.await.unwrap();
        proxy.stop().await;

        // After proxy.stop() joins ws_writer_task, all 200+ frames must be durably persisted!
        let msgs = store
            .query_ws_messages(&WsMessageFilter::default())
            .unwrap();
        assert!(
            msgs.len() > BURST_COUNT,
            "expected more than {BURST_COUNT} persisted WS frames, got {}",
            msgs.len()
        );
    })
    .await
    .expect("WS batched burst test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_proxy_plugin_hook_modifies_and_drops_live_frames() {
    use floatsuite_core::storage::WsMessageFilter;
    use floatsuite_core::ws_wire::{
        MAX_WS_CAPTURE_BYTES, WsDirection, WsOpcode, compute_ws_accept_key, read_ws_frame,
        write_ws_frame,
    };
    use floatsuite_proxy::{
        ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta, ProxyResponseDecision,
        ProxyResponseHookInput, ProxyResponseMeta, ProxyWsMessageDecision, ProxyWsMessageHookInput,
    };

    struct TestWsPluginHook;
    impl ProxyPluginHook for TestWsPluginHook {
        fn has_request_hooks(&self) -> bool {
            false
        }
        fn has_response_hooks(&self) -> bool {
            false
        }
        fn matches_request(&self, _: &ProxyRequestMeta) -> bool {
            false
        }
        fn matches_response(&self, _: &ProxyResponseMeta) -> bool {
            false
        }
        fn on_request(&self, _: ProxyRequestHookInput) -> ProxyRequestDecision {
            ProxyRequestDecision::Pass
        }
        fn on_response(&self, _: ProxyResponseHookInput) -> ProxyResponseDecision {
            ProxyResponseDecision::default()
        }
        fn has_ws_message_hooks(&self) -> bool {
            true
        }

        fn on_ws_message(&self, input: ProxyWsMessageHookInput) -> ProxyWsMessageDecision {
            if input.direction == WsDirection::ClientToServer {
                if input.payload == b"secret-drop" {
                    return ProxyWsMessageDecision {
                        drop: true,
                        note: Some("dropped-by-plugin".to_owned()),
                        ..Default::default()
                    };
                }
                if input.payload == b"ping" {
                    return ProxyWsMessageDecision {
                        payload: Some(b"pong-by-plugin".to_vec()),
                        note: Some("rewritten-by-plugin".to_owned()),
                        ..Default::default()
                    };
                }
            }
            ProxyWsMessageDecision::default()
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let req_head = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                .await
                .unwrap()
                .unwrap();
            let key = String::from_utf8_lossy(&req_head)
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap();
            let accept = compute_ws_accept_key(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            reader.get_mut().flush().await.unwrap();

            let f1 = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                f1.payload, b"pong-by-plugin",
                "plugin onWsMessage must rewrite 'ping' before reaching upstream"
            );
            let f2 = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                f2.payload, b"final",
                "plugin onWsMessage must drop 'secret-drop' so upstream sees 'final' next"
            );
            write_ws_frame(reader.get_mut(), WsOpcode::Text, b"ack", false, true, false)
                .await
                .unwrap();
            let _ = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES).await;
        });

        let env = setup_proxy_with_hook(Some(Arc::new(TestWsPluginHook))).await;
        let sock = TcpStream::connect(env.proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let upgrade_req = format!(
            "GET http://127.0.0.1:{}/ws/plugin HTTP/1.1\r\n\
             Host: 127.0.0.1:{}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            up_addr.port(),
            up_addr.port()
        );
        client
            .get_mut()
            .write_all(upgrade_req.as_bytes())
            .await
            .unwrap();
        client.get_mut().flush().await.unwrap();
        let up_resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(up_resp.status_code, 101);

        for msg in [&b"ping"[..], &b"secret-drop"[..], &b"final"[..]] {
            write_ws_frame(client.get_mut(), WsOpcode::Text, msg, true, true, false)
                .await
                .unwrap();
        }
        let ack = read_ws_frame(&mut client, MAX_WS_CAPTURE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack.payload, b"ack");

        let _ = write_ws_frame(client.get_mut(), WsOpcode::Close, &[], true, true, false).await;
        drop(client);
        server.await.unwrap();
        env.proxy.stop().await;

        let msgs = env
            .store
            .query_ws_messages(&WsMessageFilter::default())
            .unwrap();
        assert!(
            msgs.iter().any(|m| m.edited && m.note.contains("rewritten-by-plugin")),
            "edited WS frame and plugin note must be persisted in history: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.dropped && m.note.contains("dropped-by-plugin")),
            "dropped WS frame and plugin note must be persisted in history: {msgs:?}"
        );
    })
    .await
    .expect("WS plugin hook test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_proxy_plugin_hook_receives_query_and_preserves_plugin_edits_through_intercept() {
    use floatsuite_core::storage::WsMessageFilter;
    use floatsuite_core::ws_wire::{
        MAX_WS_CAPTURE_BYTES, WsDirection, WsOpcode, compute_ws_accept_key, read_ws_frame,
        write_ws_frame,
    };
    use floatsuite_proxy::{
        ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta, ProxyResponseDecision,
        ProxyResponseHookInput, ProxyResponseMeta, ProxyWsMessageDecision, ProxyWsMessageHookInput,
    };

    struct QueryAndNoteWsHook;
    impl ProxyPluginHook for QueryAndNoteWsHook {
        fn has_request_hooks(&self) -> bool {
            false
        }
        fn has_response_hooks(&self) -> bool {
            false
        }
        fn matches_request(&self, _: &ProxyRequestMeta) -> bool {
            false
        }
        fn matches_response(&self, _: &ProxyResponseMeta) -> bool {
            false
        }
        fn on_request(&self, _: ProxyRequestHookInput) -> ProxyRequestDecision {
            ProxyRequestDecision::Pass
        }
        fn on_response(&self, _: ProxyResponseHookInput) -> ProxyResponseDecision {
            ProxyResponseDecision::default()
        }
        fn has_ws_message_hooks(&self) -> bool {
            true
        }
        fn on_ws_message(&self, input: ProxyWsMessageHookInput) -> ProxyWsMessageDecision {
            if input.direction == WsDirection::ClientToServer && input.payload == b"hello" {
                return ProxyWsMessageDecision {
                    payload: Some(format!("q={}", input.query).into_bytes()),
                    note: Some(format!("path={}|query={}", input.path, input.query)),
                    ..Default::default()
                };
            }
            ProxyWsMessageDecision::default()
        }
    }

    tokio::time::timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let req_head = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                .await
                .unwrap()
                .unwrap();
            let key = String::from_utf8_lossy(&req_head)
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap();
            let accept = compute_ws_accept_key(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            reader.get_mut().flush().await.unwrap();

            let f1 = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                f1.payload, b"q=room=42&token=abc",
                "onWsMessage must receive full WS query string and forward plugin rewrite through intercept"
            );
            write_ws_frame(reader.get_mut(), WsOpcode::Text, b"ok", false, true, false)
                .await
                .unwrap();
            let _ = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES).await;
        });

        let env = setup_proxy_with_hook(Some(Arc::new(QueryAndNoteWsHook))).await;
        let sock = TcpStream::connect(env.proxy.listen_addr).await.unwrap();
        let mut client = BufReader::new(sock);
        let upgrade_req = format!(
            "GET http://127.0.0.1:{}/ws/chat?room=42&token=abc HTTP/1.1\r\n\
             Host: 127.0.0.1:{}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            up_addr.port(),
            up_addr.port()
        );
        client
            .get_mut()
            .write_all(upgrade_req.as_bytes())
            .await
            .unwrap();
        client.get_mut().flush().await.unwrap();
        let up_resp = read_raw_response(&mut client, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(up_resp.status_code, 101);

        // Enable WS Intercept AFTER upgrade so ForwardOriginal exercises plugin_edited + plugin_note preservation.
        env.proxy.intercept.set_enabled(true);
        write_ws_frame(client.get_mut(), WsOpcode::Text, b"hello", true, true, false)
            .await
            .unwrap();

        // Wait for the C->S WS frame to arrive in the Intercept queue and ForwardOriginal.
        let queued = loop {
            if let Ok(ProxyEvent::InterceptQueued(item)) = env.events.try_recv()
                && item.direction.is_ws()
            {
                break item;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert!(env.proxy.intercept.decide(queued.id, InterceptDecision::ForwardOriginal));
        env.proxy.intercept.set_enabled(false);

        let reply = read_ws_frame(&mut client, MAX_WS_CAPTURE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.payload, b"ok");

        let _ = write_ws_frame(client.get_mut(), WsOpcode::Close, &[], true, true, false).await;
        drop(client);
        server.await.unwrap();
        env.proxy.stop().await;

        let msgs = env
            .store
            .query_ws_messages(&WsMessageFilter::default())
            .unwrap();
        assert!(
            msgs.iter().any(|m| {
                m.edited
                    && m.note == "path=/ws/chat|query=room=42&token=abc"
                    && m.preview.contains("q=room=42&token=abc")
            }),
            "ForwardOriginal after WS plugin edit must preserve edited=true and plugin_note: {msgs:?}"
        );
    })
    .await
    .expect("WS query + intercept preservation test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mitm_proxy_streams_content_length_sse_chunks_immediately() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let _ = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                .await
                .unwrap();
            let chunk1 = b"data: first\n\n";
            let chunk2 = b"data: second\n\n";
            let total_len = chunk1.len() + chunk2.len();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n"
            );
            reader.get_mut().write_all(head.as_bytes()).await.unwrap();
            reader.get_mut().write_all(chunk1).await.unwrap();
            reader.get_mut().flush().await.unwrap();

            // Hold chunk 2 until client confirms chunk 1 arrived immediately!
            let _ = release_rx.await;
            reader.get_mut().write_all(chunk2).await.unwrap();
            reader.get_mut().flush().await.unwrap();
        });

        let env = setup_proxy_with_hook(None).await;
        let mut client = TcpStream::connect(env.proxy.listen_addr).await.unwrap();
        let req = format!(
            "GET http://127.0.0.1:{}/sse-cl HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            up_addr.port(),
            up_addr.port()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        client.flush().await.unwrap();

        let mut received = Vec::new();
        let mut buf = [0u8; 512];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
                .await
                .expect("Content-Length SSE first chunk must flush immediately without waiting for second chunk")
                .unwrap();
            assert!(n > 0);
            received.extend_from_slice(&buf[..n]);
            if String::from_utf8_lossy(&received).contains("data: first\n\n") {
                break;
            }
        }
        let _ = release_tx.send(());
        loop {
            let n = client.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
        }
        let full = String::from_utf8_lossy(&received);
        assert!(full.contains("data: first\n\n") && full.contains("data: second\n\n"));

        server.await.unwrap();
        env.proxy.stop().await;
    })
    .await
    .expect("Content-Length SSE streaming test timed out");
}
