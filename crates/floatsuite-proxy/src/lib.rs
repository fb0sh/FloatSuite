//! Async HTTP/HTTPS MITM proxy with FIFO Intercept queue and raw tunnel fallbacks.

pub mod intercept;
pub mod server;

pub use intercept::{InterceptController, InterceptDecision, InterceptedRequest};
pub use server::{ProxyConfig, ProxyError, ProxyEvent, ProxyHandle, start_proxy};
