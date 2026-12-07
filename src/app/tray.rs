//! System tray (runs on the main thread event loop). STUB.
use crate::app::App;
use std::sync::Arc;

/// Run the tray event loop on the main thread. Returns when the user quits.
pub fn run(_app: Arc<App>, _rt: tokio::runtime::Handle, _ui_url: String) -> anyhow::Result<()> {
    Ok(())
}
