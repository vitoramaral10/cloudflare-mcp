//! cloudflare-mcp: MCP server (streamable HTTP) exposing the Cloudflare API.

use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use cloudflare_mcp::client::{BASE_URL, Client};
use cloudflare_mcp::find::Index;
use cloudflare_mcp::server::Server;
use cloudflare_mcp::{catalog, http};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,rmcp=warn"));
    tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(std::io::stderr).init();

    let var = |name: &str, default: &str| env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or(default.to_owned());
    let token = var("CLOUDFLARE_API_TOKEN", "");
    anyhow::ensure!(!token.is_empty(), "CLOUDFLARE_API_TOKEN not set");
    let client = Client::new(BASE_URL, &token, &var("CLOUDFLARE_ACCOUNT_ID", ""))?;

    let cache = Some(var("CACHE_DIR", "")).filter(|d| !d.is_empty()).map(PathBuf::from);
    let index = Arc::new(Index::new(catalog::load()?, &var("EMBED_URL", ""), &var("EMBED_MODEL", "bge-m3"), cache)?);
    tokio::spawn(Arc::clone(&index).build());
    let server = Server::new(client, index);
    tracing::info!("{} tools", server.tools().len());

    let listener = listen(&var("ADDR", ":8080")).await?;
    let addr = listener.local_addr()?;
    let app = http::router(server, &var("MCP_BEARER", ""), addr.ip().is_loopback());
    tracing::info!("cloudflare-mcp {} listening on {addr}", env!("CARGO_PKG_VERSION"));
    axum::serve(listener, app).with_graceful_shutdown(shutdown()).await?;
    Ok(())
}

/// Binds `host:port`; an empty host means every interface, IPv6 included where it exists.
async fn listen(addr: &str) -> Result<TcpListener> {
    let bound = match addr.strip_prefix(':') {
        Some(port) => match TcpListener::bind(format!("[::]:{port}")).await {
            Ok(listener) => Ok(listener),
            Err(_) => TcpListener::bind(format!("0.0.0.0:{port}")).await,
        },
        None => TcpListener::bind(addr).await,
    };
    bound.with_context(|| format!("listen on {addr}"))
}

/// Resolves on Ctrl+C or, in a container, on SIGTERM.
async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler at startup");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
