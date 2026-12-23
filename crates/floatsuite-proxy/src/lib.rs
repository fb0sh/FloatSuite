//! Async HTTP/HTTPS MITM proxy with FIFO Intercept queue, plugin hooks, and raw tunnel fallbacks.

pub mod intercept;
pub mod plugin_hook;
pub mod server;

pub use intercept::{InterceptController, InterceptDecision, InterceptedRequest};
pub use plugin_hook::{
    ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
    ProxyRequestMutation, ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
};
pub use server::{ProxyConfig, ProxyError, ProxyEvent, ProxyHandle, start_proxy};
