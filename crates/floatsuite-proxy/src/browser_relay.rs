//! Browser Tunnel / Relay abstraction for routing external HTTP/HTTPS client traffic through a
//! connected Browser Console CDP page context (`window.fetch` / `XMLHttpRequest`) without page
//! script injection, in-page WebSockets, or CSP mutation.

use std::future::Future;
use std::pin::Pin;

use floatsuite_core::http_wire::TargetEndpoint;

/// Optional request header that routes an individual request on the main proxy (`:8080`) through
/// the connected Browser Console.
///
/// Supported values (case-insensitive):
/// - `fetch`: force in-page `window.fetch(..., { credentials: "include" })`
/// - `xhr` / `xmlhttprequest`: force in-page `new XMLHttpRequest()` (`withCredentials = true`)
/// - `1` / `true` / `yes` / `auto`: use the active Browser Tunnel default transport
/// - `0` / `false` / `off`: do not trigger browser relay
///
/// This header is ALWAYS stripped from the forwarded request head before relaying or forwarding
/// upstream so it never leaks to remote servers and cannot trigger an infinite proxy loop when
/// the browser itself routes through the main proxy.
pub const BROWSER_RELAY_HEADER: &str = "X-FloatSuite-Browser";

/// In-page JavaScript HTTP transport override requested by the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserRelayTransport {
    Fetch,
    Xhr,
}

/// Controls when a proxy listener relays HTTP/HTTPS requests to [`ProxyBrowserRelay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowserRelayMode {
    /// Main proxy mode (`:8080`): relay only when [`BROWSER_RELAY_HEADER`] is present and
    /// [`ProxyBrowserRelay::should_relay_on_header`] returns `true`.
    #[default]
    HeaderTriggered,
    /// Dedicated Browser Tunnel mode (`:8081`): relay EVERY HTTP/HTTPS request arriving on this
    /// listener directly through the connected browser without ever opening a direct upstream
    /// TCP socket.
    Always,
}

/// Parsed HTTP/1.1 request passed to [`ProxyBrowserRelay::relay`].
#[derive(Debug, Clone)]
pub struct BrowserRelayRequest {
    pub target: TargetEndpoint,
    pub method: String,
    pub origin_target: String,
    /// Origin-form request head with hop-by-hop and [`BROWSER_RELAY_HEADER`] headers stripped.
    pub raw_head: Vec<u8>,
    pub body: Vec<u8>,
    /// Optional per-request transport override parsed from [`BROWSER_RELAY_HEADER`].
    pub transport_override: Option<BrowserRelayTransport>,
    /// `true` when received on the dedicated Browser Tunnel port; `false` when triggered via
    /// [`BROWSER_RELAY_HEADER`] on the main proxy.
    pub via_dedicated_tunnel: bool,
}

/// Decompressed HTTP response returned by [`ProxyBrowserRelay::relay`].
#[derive(Debug, Clone)]
pub struct BrowserRelayResponse {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub elapsed_ms: u64,
    /// Short transport identifier surfaced in `X-FloatSuite-Transport`.
    pub transport_label: &'static str,
}

/// Async hook implemented by the host application to execute proxied HTTP/HTTPS requests inside
/// a live Browser Console CDP tab.
pub trait ProxyBrowserRelay: Send + Sync {
    /// Returns `true` when [`BROWSER_RELAY_HEADER`] on the main proxy should trigger browser relay.
    fn should_relay_on_header(&self) -> bool {
        true
    }

    /// Executes `req` inside the browser page context and returns the decoded response.
    fn relay(
        &self,
        req: BrowserRelayRequest,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserRelayResponse, String>> + Send>>;
}
