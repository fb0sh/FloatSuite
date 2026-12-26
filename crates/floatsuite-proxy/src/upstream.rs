//! Upstream TCP dialing supporting Direct (with optional Hostname Resolution overrides),
//! HTTP/HTTPS CONNECT proxies (with optional Basic auth), and SOCKS5 proxies (RFC 1928 + RFC 1929).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use base64::Engine as _;
use floatsuite_core::proxy_rules::{ProxyRuntimeRules, UpstreamProxyKind, UpstreamProxyRule};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Establishes a raw TCP stream to `(target_host, target_port)` honoring active
/// [`ProxyRuntimeRules`]:
/// 1. First matching enabled [`UpstreamProxyRule`] (`Http` CONNECT or `Socks5`, or `Direct`).
/// 2. When connecting directly, applies any matching [`HostOverrideRule`] IP override while
///    preserving the caller's original `target_host` for TLS SNI and `Host` headers.
pub async fn connect_raw_tcp(
    target_host: &str,
    target_port: u16,
    rules: &ProxyRuntimeRules,
) -> Result<TcpStream, String> {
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

async fn connect_direct(
    target_host: &str,
    target_port: u16,
    rules: &ProxyRuntimeRules,
) -> Result<TcpStream, String> {
    let dial_host = rules.resolve_host_override(target_host).unwrap_or(target_host);
    let tcp = TcpStream::connect((dial_host, target_port))
        .await
        .map_err(|e| format!("{dial_host}:{target_port}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

async fn connect_via_http_proxy(
    target_host: &str,
    target_port: u16,
    rule: &UpstreamProxyRule,
) -> Result<TcpStream, String> {
    let proxy_host = strip_ipv6_brackets(rule.proxy_host.trim());
    let mut tcp = TcpStream::connect((proxy_host, rule.proxy_port))
        .await
        .map_err(|e| format!("HTTP upstream proxy {proxy_host}:{}: {e}", rule.proxy_port))?;
    let _ = tcp.set_nodelay(true);

    let authority = format_authority(target_host, target_port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if !rule.username.is_empty() || !rule.password.is_empty() {
        let creds = format!("{}:{}", rule.username, rule.password);
        let encoded = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    req.push_str("\r\n");

    tcp.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("HTTP upstream proxy write failed: {e}"))?;
    tcp.flush()
        .await
        .map_err(|e| format!("HTTP upstream proxy flush failed: {e}"))?;

    // Read response header byte-by-byte up to `\r\n\r\n` so we never over-read payload bytes
    // belonging to the tunneled protocol (TLS ClientHello / HTTP response).
    let mut resp = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while resp.len() < 16 * 1024 {
        let n = tcp
            .read(&mut byte)
            .await
            .map_err(|e| format!("HTTP upstream proxy read failed: {e}"))?;
        if n == 0 {
            return Err("HTTP upstream proxy closed connection during CONNECT".to_owned());
        }
        resp.push(byte[0]);
        if resp.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if !resp.ends_with(b"\r\n\r\n") {
        return Err("HTTP upstream proxy response header too large or malformed".to_owned());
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
        return Err(format!(
            "HTTP upstream proxy rejected CONNECT to {authority}: {status_line}"
        ));
    }

    Ok(tcp)
}

async fn connect_via_socks5(
    target_host: &str,
    target_port: u16,
    rule: &UpstreamProxyRule,
) -> Result<TcpStream, String> {
    let proxy_host = strip_ipv6_brackets(rule.proxy_host.trim());
    let mut tcp = TcpStream::connect((proxy_host, rule.proxy_port))
        .await
        .map_err(|e| format!("SOCKS5 upstream proxy {proxy_host}:{}: {e}", rule.proxy_port))?;
    let _ = tcp.set_nodelay(true);

    let has_auth = !rule.username.is_empty() || !rule.password.is_empty();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    tcp.write_all(greeting)
        .await
        .map_err(|e| format!("SOCKS5 greeting write failed: {e}"))?;
    tcp.flush()
        .await
        .map_err(|e| format!("SOCKS5 greeting flush failed: {e}"))?;

    let mut method_resp = [0u8; 2];
    tcp.read_exact(&mut method_resp)
        .await
        .map_err(|e| format!("SOCKS5 greeting reply failed: {e}"))?;
    if method_resp[0] != 0x05 {
        return Err(format!("invalid SOCKS5 version: {}", method_resp[0]));
    }
    match method_resp[1] {
        0x00 => {}
        0x02 => {
            if !has_auth {
                return Err("SOCKS5 proxy requires username/password authentication".to_owned());
            }
            let user = rule.username.as_bytes();
            let pass = rule.password.as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err("SOCKS5 username/password exceeds 255 bytes".to_owned());
            }
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.push(0x01);
            auth.push(user.len() as u8);
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            tcp.write_all(&auth)
                .await
                .map_err(|e| format!("SOCKS5 auth write failed: {e}"))?;
            tcp.flush()
                .await
                .map_err(|e| format!("SOCKS5 auth flush failed: {e}"))?;
            let mut auth_resp = [0u8; 2];
            tcp.read_exact(&mut auth_resp)
                .await
                .map_err(|e| format!("SOCKS5 auth reply failed: {e}"))?;
            if auth_resp[1] != 0x00 {
                return Err("SOCKS5 username/password authentication rejected".to_owned());
            }
        }
        0xff => return Err("SOCKS5 proxy rejected all authentication methods".to_owned()),
        other => return Err(format!("unsupported SOCKS5 auth method: 0x{other:02x}")),
    }

    // Build RFC 1928 CONNECT request (preferring DOMAINNAME for hostnames so remote DNS resolves).
    let mut req = Vec::with_capacity(7 + target_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = target_host.parse::<IpAddr>() {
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
        let domain = target_host.as_bytes();
        if domain.is_empty() || domain.len() > 255 {
            return Err(format!("invalid SOCKS5 target host {target_host:?}"));
        }
        req.push(0x03);
        req.push(domain.len() as u8);
        req.extend_from_slice(domain);
    }
    req.extend_from_slice(&target_port.to_be_bytes());

    tcp.write_all(&req)
        .await
        .map_err(|e| format!("SOCKS5 CONNECT write failed: {e}"))?;
    tcp.flush()
        .await
        .map_err(|e| format!("SOCKS5 CONNECT flush failed: {e}"))?;

    let mut hdr = [0u8; 4];
    tcp.read_exact(&mut hdr)
        .await
        .map_err(|e| format!("SOCKS5 CONNECT reply header failed: {e}"))?;
    if hdr[0] != 0x05 {
        return Err(format!("invalid SOCKS5 reply version: {}", hdr[0]));
    }
    if hdr[1] != 0x00 {
        return Err(format!(
            "SOCKS5 proxy refused CONNECT to {target_host}:{target_port} (code 0x{:02x})",
            hdr[1]
        ));
    }
    // Drain BND.ADDR + BND.PORT cleanly.
    match hdr[3] {
        0x01 => {
            let mut rest = [0u8; 4 + 2];
            tcp.read_exact(&mut rest)
                .await
                .map_err(|e| format!("SOCKS5 IPv4 reply read failed: {e}"))?;
        }
        0x04 => {
            let mut rest = [0u8; 16 + 2];
            tcp.read_exact(&mut rest)
                .await
                .map_err(|e| format!("SOCKS5 IPv6 reply read failed: {e}"))?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            tcp.read_exact(&mut len)
                .await
                .map_err(|e| format!("SOCKS5 domain len read failed: {e}"))?;
            let mut rest = vec![0u8; usize::from(len[0]) + 2];
            tcp.read_exact(&mut rest)
                .await
                .map_err(|e| format!("SOCKS5 domain reply read failed: {e}"))?;
        }
        other => return Err(format!("invalid SOCKS5 reply address type: 0x{other:02x}")),
    }

    let _ = (Ipv4Addr::UNSPECIFIED, Ipv6Addr::UNSPECIFIED);
    Ok(tcp)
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
