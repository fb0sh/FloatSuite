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
    InterceptDecision, InterceptedRequest, ProxyConfig, ProxyEvent, ProxyHandle, start_proxy,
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
