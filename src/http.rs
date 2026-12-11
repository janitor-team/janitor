//! Shared HTTP client factory.
//!
//! All outbound HTTP from Rust services should go through [`client`]
//! (or [`client_from`] when you need to layer middleware on an
//! existing [`reqwest::Client`]). The returned [`ClientWithMiddleware`]
//! wraps each request in a span and injects the W3C `traceparent`
//! header so downstream services can continue the trace.

use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_tracing::TracingMiddleware;

/// A middleware-wrapped reqwest client with tracing and context
/// propagation enabled.
pub fn client() -> ClientWithMiddleware {
    client_from(reqwest::Client::new())
}

/// Like [`client`] but reuses an existing [`reqwest::Client`] — use
/// this when the caller needs to set timeouts, custom certificates,
/// or similar on the underlying client.
pub fn client_from(inner: reqwest::Client) -> ClientWithMiddleware {
    ClientBuilder::new(inner)
        .with(TracingMiddleware::default())
        .build()
}
