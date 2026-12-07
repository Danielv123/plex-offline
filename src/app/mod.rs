//! Application context shared by all services, plus process-level concerns
//! (paths, logging, single instance, autostart, tray).
pub mod paths;
pub mod system;
pub mod tray;

use crate::db::Db;
use crate::model::AppEvent;
use crate::{download, player, plex, subs, sync};
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub use paths::Paths;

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
    /// Cancelled when the app is exiting. Every background task must watch it.
    pub shutdown: CancellationToken,
}

impl App {
    pub fn new(db: Db, paths: Paths) -> anyhow::Result<Arc<App>> {
        let (events, _) = broadcast::channel(1024);
        let client_id = db.client_id()?;
        Ok(Arc::new(App {
            plex: plex::Plex::new(db.clone(), client_id)?,
            downloads: download::DownloadManager::new(),
            sync: sync::SyncService::new(),
            subs: subs::SubtitleService::new(),
            player: player::Player::new(),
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

/// Start all background services. Called once from main inside the tokio runtime.
pub fn start_services(app: &Arc<App>) {
    download::DownloadManager::start(app.clone());
    sync::SyncService::start(app.clone());
    subs::SubtitleService::start(app.clone());
}
