//! Unified outbound TCP dialer shared across the entire FloatSuite app (Proxy, Repeater,
//! AI Assistant, and Plugin active network APIs).
//!
//! Honors [`ProxyRuntimeRules`] configured in `~/.floatsuite/config/proxy.toml`:
//! 1. First matching enabled [`UpstreamProxyRule`] (`Http` CONNECT with optional Basic auth,
//!    `Socks5` RFC 1928 + RFC 1929 username/password auth, or `Direct`).
//! 2. When connecting directly, applies any matching [`HostOverrideRule`] IP override while
//!    preserving the original target hostname for TLS SNI and HTTP `Host` headers.

use std::io;
use std::net::IpAddr;

use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::proxy_rules::{ProxyRuntimeRules, UpstreamProxyKind, UpstreamProxyRule};

/// Establishes a raw TCP stream to `(target_host, target_port)` honoring `rules`.
pub async fn connect_raw_tcp(
    target_host: &str,
    target_port: u16,
    rules: &ProxyRuntimeRules,
) -> io::Result<TcpStream> {
    let clean_host = strip_ipv6_brackets(target_host);
    if let Some(rule) = rules.resolve_upstream(clean_host) {
        return match rule.kind {
            UpstreamProxyKind::Http => connect_via_http_proxy(clean_host, target_port, rule).await,
            UpstreamProxyKind::Socks5 => connect_via_socks5(clean_host, target_port, rule).await,
            UpstreamProxyKind::Direct => connect_direct(clean_host, target_port, rules).await,
        };
    }
    connect_direct(clean_host, target_port, rules).await
}

/// Formats a `Basic <base64(user:pass)>` `Proxy-Authorization` header value when credentials
/// are non-empty.
pub fn format_proxy_authorization_basic(username: &str, password: &str) -> Option<String> {
    if username.is_empty() && password.is_empty() {
        return None;
    }
    let creds = format!("{username}:{password}");
    let encoded = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
    Some(format!("Basic {encoded}"))
}

/// Establishes a raw TCP stream directly to `(target_host, target_port)`, bypassing any
/// `upstream_proxies` rules while optionally honoring `host_overrides` when `rules` is `Some`.
pub async fn connect_direct_with_overrides(
    target_host: &str,
    target_port: u16,
    rules: Option<&ProxyRuntimeRules>,
) -> io::Result<TcpStream> {
    let clean_host = strip_ipv6_brackets(target_host);
    let dial_host = rules
        .and_then(|r| r.resolve_host_override(clean_host))
        .map(strip_ipv6_brackets)
        .unwrap_or(clean_host);
    let tcp = TcpStream::connect((dial_host, target_port))
        .await
        .map_err(|e| io::Error::new(e.kind(), format!("{dial_host}:{target_port}: {e}")))?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

async fn connect_direct(
    target_host: &str,
    target_port: u16,
    rules: &ProxyRuntimeRules,
) -> io::Result<TcpStream> {
    connect_direct_with_overrides(target_host, target_port, Some(rules)).await
}

fn validate_connect_target_host(host: &str) -> io::Result<()> {
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '[' || c == ']')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid HTTP CONNECT target host: {host:?}"),
        ));
    }
    Ok(())
}

/// Establishes a tunneled TCP connection through an HTTP proxy using `CONNECT` with optional
/// Basic authentication, reading the proxy response header byte-by-byte so tunneled protocol
/// bytes are never over-read or lost.
pub async fn connect_via_http_proxy_direct(
    target_host: &str,
    target_port: u16,
    proxy_host: &str,
    proxy_port: u16,
    username: &str,
    password: &str,
) -> io::Result<TcpStream> {
    let clean_target = strip_ipv6_brackets(target_host);
    validate_connect_target_host(clean_target)?;
    let clean_proxy = strip_ipv6_brackets(proxy_host.trim());
    let mut tcp = TcpStream::connect((clean_proxy, proxy_port))
        .await
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("HTTP upstream proxy {clean_proxy}:{proxy_port}: {e}"),
            )
        })?;
    let _ = tcp.set_nodelay(true);

    let authority = format_authority(clean_target, target_port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth_val) = format_proxy_authorization_basic(username, password) {
        req.push_str(&format!("Proxy-Authorization: {auth_val}\r\n"));
    }
    req.push_str("\r\n");

    tcp.write_all(req.as_bytes()).await?;
    tcp.flush().await?;

    // Read response header byte-by-byte up to `\r\n\r\n` so we never over-read payload bytes
    // belonging to the tunneled protocol (TLS ClientHello / HTTP response).
    let mut resp = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while resp.len() < 16 * 1024 {
        let n = tcp.read(&mut byte).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "HTTP upstream proxy closed connection during CONNECT",
            ));
        }
        resp.push(byte[0]);
        if resp.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if !resp.ends_with(b"\r\n\r\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP upstream proxy response header too large or malformed",
        ));
    }

    let status_line = resp
        .split(|&b| b == b'\n')
        .next()
        .map(|s| String::from_utf8_lossy(s).trim().to_owned())
        .unwrap_or_default();
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status_code) {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("HTTP upstream proxy rejected CONNECT to {authority}: {status_line}"),
        ));
    }

    Ok(tcp)
}

async fn connect_via_http_proxy(
    target_host: &str,
    target_port: u16,
    rule: &UpstreamProxyRule,
) -> io::Result<TcpStream> {
    connect_via_http_proxy_direct(
        target_host,
        target_port,
        &rule.proxy_host,
        rule.proxy_port,
        &rule.username,
        &rule.password,
    )
    .await
}

/// Establishes a tunneled TCP connection through a SOCKS5 proxy (RFC 1928 + RFC 1929 optional
/// username/password authentication).
pub async fn connect_via_socks5_direct(
    target_host: &str,
    target_port: u16,
    proxy_host: &str,
    proxy_port: u16,
    username: &str,
    password: &str,
) -> io::Result<TcpStream> {
    let clean_target = strip_ipv6_brackets(target_host);
    let clean_proxy = strip_ipv6_brackets(proxy_host.trim());
    let mut tcp = TcpStream::connect((clean_proxy, proxy_port))
        .await
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("SOCKS5 upstream proxy {clean_proxy}:{proxy_port}: {e}"),
            )
        })?;
    let _ = tcp.set_nodelay(true);

    let has_auth = !username.is_empty() || !password.is_empty();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    tcp.write_all(greeting).await?;
    tcp.flush().await?;

    let mut method_resp = [0u8; 2];
    tcp.read_exact(&mut method_resp).await?;
    if method_resp[0] != 0x05 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid SOCKS5 version: {}", method_resp[0]),
        ));
    }
    match method_resp[1] {
        0x00 => {}
        0x02 => {
            if !has_auth {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "SOCKS5 proxy requires username/password authentication",
                ));
            }
            let user = username.as_bytes();
            let pass = password.as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "SOCKS5 username/password exceeds 255 bytes",
                ));
            }
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.push(0x01);
            auth.push(user.len() as u8);
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            tcp.write_all(&auth).await?;
            tcp.flush().await?;
            let mut auth_resp = [0u8; 2];
            tcp.read_exact(&mut auth_resp).await?;
            if auth_resp[1] != 0x00 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "SOCKS5 username/password authentication rejected",
                ));
            }
        }
        0xff => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "SOCKS5 proxy rejected all authentication methods",
            ));
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported SOCKS5 auth method: 0x{other:02x}"),
            ));
        }
    }

    let mut req = Vec::with_capacity(7 + clean_target.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = clean_target.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let domain = clean_target.as_bytes();
        if domain.is_empty() || domain.len() > 255 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid SOCKS5 target host {clean_target:?}"),
            ));
        }
        req.push(0x03);
        req.push(domain.len() as u8);
        req.extend_from_slice(domain);
    }
    req.extend_from_slice(&target_port.to_be_bytes());

    tcp.write_all(&req).await?;
    tcp.flush().await?;

    let mut hdr = [0u8; 4];
    tcp.read_exact(&mut hdr).await?;
    if hdr[0] != 0x05 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid SOCKS5 reply version: {}", hdr[0]),
        ));
    }
    if hdr[1] != 0x00 {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!(
                "SOCKS5 proxy refused CONNECT to {clean_target}:{target_port} (code 0x{:02x})",
                hdr[1]
            ),
        ));
    }
    match hdr[3] {
        0x01 => {
            let mut rest = [0u8; 4 + 2];
            tcp.read_exact(&mut rest).await?;
        }
        0x04 => {
            let mut rest = [0u8; 16 + 2];
            tcp.read_exact(&mut rest).await?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            tcp.read_exact(&mut len).await?;
            let mut rest = vec![0u8; usize::from(len[0]) + 2];
            tcp.read_exact(&mut rest).await?;
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid SOCKS5 reply address type: 0x{other:02x}"),
            ));
        }
    }

    Ok(tcp)
}

async fn connect_via_socks5(
    target_host: &str,
    target_port: u16,
    rule: &UpstreamProxyRule,
) -> io::Result<TcpStream> {
    connect_via_socks5_direct(
        target_host,
        target_port,
        &rule.proxy_host,
        rule.proxy_port,
        &rule.username,
        &rule.password,
    )
    .await
}

fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy_rules::HostOverrideRule;

    #[tokio::test]
    async fn host_override_strips_ipv6_brackets_before_dialing() {
        let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            // Skip gracefully on environments without IPv6 loopback enabled.
            return;
        };
        let port = listener.local_addr().expect("local addr").port();
        let accept_task = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept ipv6");
        });

        let rules = ProxyRuntimeRules {
            host_overrides: vec![HostOverrideRule {
                enabled: true,
                host: "ipv6-override.test".to_owned(),
                ip: "[::1]".to_owned(),
            }],
            ..ProxyRuntimeRules::default()
        };

        let stream = connect_raw_tcp("ipv6-override.test", port, &rules)
            .await
            .expect("connect via bracketed IPv6 host override");
        drop(stream);
        accept_task.await.expect("accept task");
    }

    #[tokio::test]
    async fn http_proxy_connect_rejects_crlf_control_and_whitespace_in_target_host() {
        for bad_host in [
            "example.com\r\nX-Injected: 1",
            "example.com\nHost: evil.com",
            "example.com HTTP/1.1",
            "example.com\tbad",
            "example.com\x00null",
            "",
            "bad[host]",
        ] {
            let err = connect_via_http_proxy_direct(bad_host, 443, "127.0.0.1", 1, "", "")
                .await
                .expect_err(&format!("must reject target_host {bad_host:?}"));
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for {bad_host:?}, got {err:?}"
            );
        }
    }
}
