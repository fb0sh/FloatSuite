//! Async HTTP/HTTPS MITM proxy with FIFO bidirectional Intercept queue, upstream HTTP/SOCKS5
//! routing, TLS pass-through, host overrides, Match & Replace, plugin hooks, and tunnel fallbacks.

pub mod browser_relay;
pub mod intercept;
pub mod plugin_hook;
pub mod server;
pub mod upstream;

pub use browser_relay::{
    BROWSER_RELAY_HEADER, BrowserRelayMode, BrowserRelayRequest, BrowserRelayResponse,
    BrowserRelayTransport, ProxyBrowserRelay,
};
pub use intercept::{
    InterceptController, InterceptDecision, InterceptDirection, InterceptedRequest,
};
pub use plugin_hook::{
    ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
    ProxyRequestMutation, ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
    ProxyWsMessageDecision, ProxyWsMessageHookInput,
};
pub use server::{
    ProxyConfig, ProxyError, ProxyEvent, ProxyHandle, start_browser_tunnel_proxy, start_proxy,
};
