//! Local web UI + JSON API (axum), bound to 127.0.0.1. STUB.
use crate::app::App;
use std::sync::Arc;

/// Serve until shutdown. Returns the bound address.
pub async fn serve(_app: Arc<App>) -> anyhow::Result<std::net::SocketAddr> {
    anyhow::bail!("not implemented")
}
