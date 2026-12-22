//! `/mcp` (optionally behind a bearer token) and `/healthz`.

use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use subtle::ConstantTimeEq;

use crate::server::Server;

/// `loopback` keeps the Host check that protects a local server from DNS rebinding.
pub fn router(server: Server, bearer: &str, loopback: bool) -> Router {
    // Stateless: the server never sends anything on its own, and a restart loses no session.
    let mut config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(32 << 20);
    if !loopback {
        config = config.disable_allowed_hosts();
    }
    let service =
        StreamableHttpService::new(move || Ok(server.clone()), Arc::new(NeverSessionManager::default()), config);
    let mut mcp = Router::new().route_service("/mcp", service).layer(middleware::from_fn(accept_any));
    if bearer.is_empty() {
        tracing::warn!("MCP_BEARER empty, /mcp is open to anyone who can reach the port");
    } else {
        let want: Arc<str> = format!("Bearer {bearer}").into();
        mcp = mcp.layer(middleware::from_fn(move |req: Request, next: Next| authorize(Arc::clone(&want), req, next)));
    }
    mcp.route("/healthz", get(|| async { "ok" }))
}

/// rmcp wants both types spelled out and answers 406 to `*/*`, the default of curl and many HTTP libraries.
async fn accept_any(mut req: Request, next: Next) -> Response {
    let accept = req.headers().get(header::ACCEPT).and_then(|v| v.to_str().ok()).unwrap_or_default();
    if accept.contains("*/*") {
        req.headers_mut().insert(header::ACCEPT, HeaderValue::from_static("application/json, text/event-stream"));
    }
    next.run(req).await
}

async fn authorize(want: Arc<str>, req: Request, next: Next) -> Response {
    let given = req.headers().get(header::AUTHORIZATION).map_or(&b""[..], |v| v.as_bytes());
    if bool::from(given.ct_eq(want.as_bytes())) {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, "unauthorized\n").into_response()
    }
}
