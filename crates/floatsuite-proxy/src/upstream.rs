//! Delegates raw upstream TCP dialing (Direct + Host Overrides + HTTP CONNECT + SOCKS5)
//! to [`floatsuite_core::upstream::connect_raw_tcp`] so Proxy, Repeater, AI Assistant, and
//! Plugins all share one unified outbound transport layer.

use floatsuite_core::proxy_rules::ProxyRuntimeRules;
use tokio::net::TcpStream;

/// Establishes a raw TCP stream honoring `rules`, returning a human-readable error string.
pub async fn connect_raw_tcp(
    target_host: &str,
    target_port: u16,
    rules: &ProxyRuntimeRules,
) -> Result<TcpStream, String> {
    floatsuite_core::upstream::connect_raw_tcp(target_host, target_port, rules)
        .await
        .map_err(|e| e.to_string())
}
