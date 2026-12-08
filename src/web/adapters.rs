//! Small helpers shared by the web API and the tray.
use crate::app::App;
use crate::model::*;
use crate::plex::ServerConn;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Connect to a server with an overall timeout so UI requests never hang.
pub async fn connect(app: &Arc<App>, server_id: &str, timeout: Duration) -> Result<ServerConn> {
    match tokio::time::timeout(timeout, app.plex.connect(server_id)).await {
        Ok(r) => r,
        Err(_) => bail!("server not reachable (timeout)"),
    }
}

/// Pause every queued/active download.
pub fn pause_all(app: &Arc<App>) -> Result<usize> {
    let mut n = 0;
    for d in app.db.downloads()? {
        if matches!(d.state, DownloadState::Queued | DownloadState::Downloading) {
            app.downloads.pause(app, d.id)?;
            n += 1;
        }
    }
    Ok(n)
}

/// Resume every paused and retry every failed download (clears backoffs).
pub fn resume_all(app: &Arc<App>) -> Result<usize> {
    let mut n = 0;
    for d in app.db.downloads()? {
        if matches!(d.state, DownloadState::Paused | DownloadState::Failed) {
            app.downloads.resume(app, d.id)?;
            n += 1;
        }
    }
    app.downloads.retry_now();
    Ok(n)
}

/// Open the media folder in Explorer.
pub fn open_media_folder(app: &Arc<App>) -> Result<()> {
    let dir = PathBuf::from(app.settings().media_dir);
    std::fs::create_dir_all(&dir).ok();
    app.platform
        .open_path(&dir)
        .context("opening media folder")?;
    Ok(())
}

/// After sign-in: refresh servers, kick sync and downloads (in the background).
pub fn after_sign_in(app: &Arc<App>) {
    app.emit(AppEvent::AuthChanged);
    let app = app.clone();
    tokio::spawn(async move {
        if let Err(e) = app.plex.refresh_servers().await {
            tracing::warn!("refresh servers after sign-in: {e:#}");
        }
        app.sync.trigger();
        app.downloads.retry_now();
        app.subs.kick();
    });
}

/// Short human status for the tray tooltip.
pub fn tray_status(app: &App, total_speed: u64) -> String {
    let Ok(dls) = app.db.downloads() else {
        return "Plex Offline".into();
    };
    let active = dls
        .iter()
        .filter(|d| d.state == DownloadState::Downloading)
        .count();
    let queued = dls
        .iter()
        .filter(|d| d.state == DownloadState::Queued)
        .count();
    let paused = dls
        .iter()
        .filter(|d| d.state == DownloadState::Paused)
        .count();
    let failed = dls
        .iter()
        .filter(|d| d.state == DownloadState::Failed)
        .count();
    if active + queued + paused + failed == 0 {
        return "Plex Offline - all downloads complete".into();
    }
    let mut s = format!("Plex Offline - {active} downloading, {queued} queued");
    if total_speed > 0 {
        s.push_str(&format!(" ({:.1} MB/s)", total_speed as f64 / 1_048_576.0));
    }
    if paused > 0 {
        s.push_str(&format!(", {paused} paused"));
    }
    if failed > 0 {
        s.push_str(&format!(", {failed} failed"));
    }
    s
}
