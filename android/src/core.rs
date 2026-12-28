//! Starting and stopping `plex_offline_core` inside the Android process.
//!
//! The core is started once per process and outlives the activity: closing the UI does not
//! stop downloads. It is started either by Tauri (first activity) or headless by the download
//! job/service when Android restarts them in a fresh process (after the process was killed, or
//! after a reboot for the persisted job); a later activity then just attaches its webview.
use crate::platform::AndroidPlatform;
use anyhow::{Context, Result};
use plex_offline_core::app::{self, App, Paths};
use plex_offline_core::download::network::NetworkState;
use plex_offline_core::{db, web};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{AppHandle, Manager, Runtime};

pub struct Started {
    pub port: u16,
}

/// Where the core keeps its files.
pub struct Dirs {
    pub data: PathBuf,
    pub cache: PathBuf,
    /// App-specific external storage root (`getExternalFilesDir(null)`), if mounted.
    pub external: Option<PathBuf>,
}

struct Core {
    app: Arc<App>,
    rt: tokio::runtime::Runtime,
    port: u16,
    _log_guard: Option<tracing_appender::non_blocking::WorkerGuard>,
}

static CORE: OnceLock<Core> = OnceLock::new();
static STARTING: Mutex<()> = Mutex::new(());

/// A fresh single-use URL that logs a UI window into the local web UI (sets its session
/// cookie). Mint one per window; None before the core runs.
pub fn bootstrap_url() -> Option<String> {
    CORE.get().and_then(|c| web::bootstrap_url(&c.app))
}

/// Start the core from Tauri (idempotent) and return the local UI port.
pub fn start<R: Runtime>(handle: &AppHandle<R>) -> Result<Started> {
    if let Some(c) = CORE.get() {
        tracing::info!("activity attached to the running core");
        return Ok(Started { port: c.port });
    }
    let path = handle.path();
    let dirs = Dirs {
        data: path.app_data_dir().context("app data dir")?,
        cache: path.app_cache_dir().context("app cache dir")?,
        external: crate::bridge::external_files_dir(),
    };
    start_with(dirs)
}

/// Start the core with explicit directories (idempotent).
pub fn start_with(dirs: Dirs) -> Result<Started> {
    let _g = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = CORE.get() {
        return Ok(Started { port: c.port });
    }
    // App-specific external storage (Android/data/<pkg>/files/media): no permission needed,
    // visible to file managers / USB, removed with the app.
    let no_external = dirs.external.is_none();
    let media_dir = dirs
        .external
        .map(|d| d.join("media"))
        .unwrap_or_else(|| dirs.data.join("media"));
    let paths = Paths::for_mobile(dirs.data, dirs.cache, media_dir);
    paths.ensure()?;
    let log_guard = crate::logcat::init(&paths.log_dir());
    tracing::info!(
        "Plex Offline (Android) {} starting; data {}, cache {}, media {}",
        env!("CARGO_PKG_VERSION"),
        paths.data_dir.display(),
        paths.cache_dir().display(),
        paths.default_media_dir().display()
    );
    if no_external {
        tracing::warn!(
            "external storage unavailable: downloads go to internal storage ({}), not visible              to file managers",
            paths.default_media_dir().display()
        );
    }
    std::fs::create_dir_all(paths.default_media_dir()).ok();
    // Keep downloaded videos and their posters/thumbnails out of the gallery / Google Photos
    // (the media scanner indexes Android/data on Android 8-10).
    let nomedia = paths.default_media_dir().join(".nomedia");
    if !nomedia.exists() {
        if let Err(e) = std::fs::write(&nomedia, b"") {
            tracing::warn!("cannot create {}: {e}", nomedia.display());
        }
    }

    let db = db::Db::open(&paths.db_file())?;
    plex_offline_core::youtube::init(&db)?;
    db.requeue_interrupted()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("plexoffline-core")
        .build()?;
    let platform = Arc::new(AndroidPlatform);
    let app = rt.block_on(async { App::with_platform(db, paths, platform) })?;
    // Until NetworkMonitor reports (right below, in bridge::init) the network is unknown:
    // treat it as absent so "Wi-Fi only" can't be bypassed by downloads starting first.
    app.downloads.set_network(
        &app,
        NetworkState {
            known: true,
            connected: false,
            metered: true,
        },
    );
    // Before the services start: Kotlin's callbacks (network, background policy, download
    // activity) need the bridge, and their first reports must not be lost.
    crate::bridge::init(app.clone(), rt.handle().clone());
    let addr = rt.block_on(async {
        app::start_services(&app);
        app::notify::spawn_notifier(app.clone());
        web::serve(app.clone()).await
    })?;
    let port = addr.port();
    let core = Core {
        app: app.clone(),
        rt,
        port,
        _log_guard: log_guard,
    };
    if CORE.set(core).is_err() {
        anyhow::bail!("core started twice");
    }
    tracing::info!("core running; UI at http://127.0.0.1:{port}/");
    Ok(Started { port })
}

/// Graceful stop (Tauri exit): let downloads checkpoint, stop playback.
pub fn shutdown() {
    let Some(c) = CORE.get() else { return };
    tracing::info!("shutting down");
    c.app.shutdown.cancel();
    c.rt
        .block_on(c.app.downloads.wait_stopped(std::time::Duration::from_secs(5)));
    c.app.player.shutdown();
}
