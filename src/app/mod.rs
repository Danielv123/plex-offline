//! Application context shared by all services, plus process-level concerns
//! (paths, logging, single instance, autostart, tray) and the platform seam.
pub mod activity;
pub mod notify;
pub mod paths;
pub mod platform;
pub mod system;
#[cfg(windows)]
pub mod tray;
pub mod update;

use crate::db::Db;
use crate::model::AppEvent;
use crate::{download, player, plex, subs, sync};
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub use paths::Paths;
pub use platform::Platform;

/// Everything a service may need. Constructed once in main and shared as `Arc<App>`.
pub struct App {
    pub db: Db,
    pub paths: Paths,
    pub events: broadcast::Sender<AppEvent>,
    pub plex: plex::Plex,
    pub downloads: download::DownloadManager,
    pub sync: sync::SyncService,
    pub subs: subs::SubtitleService,
    pub player: player::Player,
    /// App updates from the GitHub releases (Settings → App updates).
    pub updates: update::Updater,
    /// OS integration (notifications, background work, browser, native player).
    pub platform: Arc<dyn Platform>,
    /// Cancelled when the app is exiting. Every background task must watch it.
    pub shutdown: CancellationToken,
}

impl App {
    /// App with this build's default platform (Windows desktop, or headless elsewhere).
    pub fn new(db: Db, paths: Paths) -> anyhow::Result<Arc<App>> {
        Self::with_platform(db, paths, platform::default_platform())
    }

    /// App with a platform supplied by the Android or Samsung TV shell.
    pub fn with_platform(
        db: Db,
        paths: Paths,
        platform: Arc<dyn Platform>,
    ) -> anyhow::Result<Arc<App>> {
        let (events, _) = broadcast::channel(1024);
        let client_id = db.client_id()?;
        Ok(Arc::new(App {
            plex: plex::Plex::new(db.clone(), client_id)?,
            downloads: download::DownloadManager::new(),
            sync: sync::SyncService::new(),
            subs: subs::SubtitleService::new(),
            player: player::Player::new(),
            updates: update::Updater::new(platform.update_target()),
            platform,
            db,
            paths,
            events,
            shutdown: CancellationToken::new(),
        }))
    }

    /// Broadcast an event to UI listeners and services. Never fails.
    pub fn emit(&self, ev: AppEvent) {
        let _ = self.events.send(ev);
    }

    pub fn notice(&self, level: &str, message: impl Into<String>) {
        self.emit(AppEvent::Notice {
            level: level.into(),
            message: message.into(),
        });
    }

    /// Effective settings, with media_dir defaulted.
    pub fn settings(&self) -> crate::model::Settings {
        let mut s = self.db.settings().unwrap_or_default();
        if s.media_dir.trim().is_empty() {
            s.media_dir = self
                .paths
                .default_media_dir()
                .to_string_lossy()
                .into_owned();
        }
        s
    }
}

/// The platform reports a new default network: gate/kick downloads, and let sync and
/// subtitles retry right away when a network appears.
pub fn network_changed(app: &Arc<App>, net: download::network::NetworkState) {
    if !app.downloads.set_network(app, net) {
        return;
    }
    app.emit(AppEvent::NetworkChanged {
        connected: net.connected,
        metered: net.metered,
        blocked: app.downloads.blocked_reason(app).map(str::to_string),
    });
    if net.connected {
        app.sync.trigger();
        app.subs.kick();
    }
}

/// The platform allows or forbids running transfers now (Android: background windows).
/// Forbidding checkpoints running transfers first (bounded by `timeout`).
pub async fn set_downloads_allowed(app: &Arc<App>, allowed: bool, timeout: std::time::Duration) {
    let changed = if allowed {
        app.downloads.set_held(false)
    } else {
        let was = app.downloads.is_held();
        app.downloads.hold_and_checkpoint(timeout).await;
        !was
    };
    if changed {
        let net = app.downloads.network();
        app.emit(AppEvent::NetworkChanged {
            connected: net.connected,
            metered: net.metered,
            blocked: app.downloads.blocked_reason(app).map(str::to_string),
        });
    }
}

/// Run one sync pass now (pull watch state, push pending changes, apply rules → enqueue) and
/// wait for it to finish (bounded). Returns whether it succeeded; None on timeout.
pub async fn sync_now(app: &Arc<App>, timeout: std::time::Duration) -> Option<bool> {
    let mut rx = app.events.subscribe();
    app.sync.trigger();
    let wait = async {
        loop {
            match rx.recv().await {
                Ok(AppEvent::SyncFinished { ok, .. }) => return Some(ok),
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return None,
            }
        }
    };
    tokio::time::timeout(timeout, wait).await.ok().flatten()
}

/// Start all background services. Called once from main inside the tokio runtime.
pub fn start_services(app: &Arc<App>) {
    download::DownloadManager::start(app.clone());
    sync::SyncService::start(app.clone());
    subs::SubtitleService::start(app.clone());
    if app.platform.wants_activity() {
        activity::spawn_monitor(app.clone());
    }
}
