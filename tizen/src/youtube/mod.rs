//! YouTube account access, official embedded playback and personal video imports
//! have distinct paths. The resolver never receives account or API data.
pub mod browse;
pub mod embed;
pub mod google;
pub use plex_offline_core::youtube::{Clip, history, valid_id};
pub mod media;
pub mod queue;

use anyhow::Result;
use plex_offline_core::{app::App, db::Db};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub fn init(db: &Db) -> Result<()> {
    plex_offline_core::youtube::init(db)?;
    queue::init(db)
}

pub struct Service {
    pub app: Arc<App>,
    pub runtime: PathBuf,
    pub google: google::Google,
    pub http: reqwest::Client,
    watching: AtomicBool,
    downloading: AtomicBool,
    queue_changed: AtomicBool,
    force_feed: AtomicBool,
    refresh: tokio::sync::Notify,
    sync_now: tokio::sync::Notify,
}

impl Service {
    pub fn new(app: Arc<App>, runtime: PathBuf) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            google: google::Google::new(app.db.clone())?,
            app,
            runtime,
            http: media::client()?,
            watching: AtomicBool::new(false),
            downloading: AtomicBool::new(false),
            queue_changed: AtomicBool::new(false),
            force_feed: AtomicBool::new(false),
            refresh: tokio::sync::Notify::new(),
            sync_now: tokio::sync::Notify::new(),
        }))
    }

    pub fn streaming(&self) -> bool {
        self.watching.load(Ordering::Acquire)
    }

    pub fn set_streaming(&self, on: bool) -> bool {
        self.watching.swap(on, Ordering::AcqRel) != on
    }

    fn set_downloading(&self, on: bool) {
        self.downloading.store(on, Ordering::Release);
        self.queue_changed.store(true, Ordering::Release);
    }

    pub fn downloading(&self) -> bool {
        self.downloading.load(Ordering::Acquire)
    }

    pub fn take_queue_change(&self) -> bool {
        self.queue_changed.swap(false, Ordering::AcqRel)
    }

    pub fn request_feed(&self) {
        self.refresh.notify_one();
    }

    fn force_refresh(&self) {
        self.force_feed.store(true, Ordering::Release);
        self.request_feed();
    }

    pub fn request_sync(&self) {
        self.sync_now.notify_one();
    }

    pub async fn check_shelf(&self, page: &browse::Page) {
        let net = self.app.downloads.network();
        if (net.known && !net.connected) || self.streaming() {
            return;
        }
        tokio::select! {
            _=self.app.shutdown.cancelled()=>{},
            changed=async {
                match page{
                    browse::Page::Library(shelf)=>self.google.refresh_shelf(*shelf,false).await,
                    browse::Page::Uploads(id)=>self.google.inner().refresh_channel(&self.app.db,id,false).await,
                    _=>Ok(false),
                }
            }=>{
                if !matches!(changed,Ok(false)){
                    self.queue_changed.store(true,Ordering::Release);
                }
            }
        }
    }

    pub async fn refresh_feed(&self, force: bool) -> Result<usize> {
        let report = self
            .google
            .refresh(force, || {
                self.queue_changed.store(true, Ordering::Release);
            })
            .await?;
        let db = &self.app.db;
        if report.account_error
            || report.failed > 0
            || report.updated > 0
            || report.youtube_updated
            || force
        {
            let mut summary = format!("{} channels updated", report.updated);
            if report.youtube_updated {
                summary = "YouTube updated".into();
            }
            if report.failed > 0 {
                summary.push_str(&format!(" · {} unavailable", report.failed));
            }
            if report.remaining > 0 {
                summary.push_str(&format!(" · {} left", report.remaining));
            }
            if report.account_error {
                summary = "Check YouTube connection".into();
            }
            db.kv_set("yt.tv.feed.status", &summary)?;
            self.queue_changed.store(true, Ordering::Release);
        }
        Ok(report.remaining)
    }
}

/// Serve cached rows immediately. Fill large inboxes in small batches without
/// blocking remote input or retrying the whole account after one channel fails.
pub async fn feed_worker(service: Arc<Service>) {
    let app = &service.app;
    loop {
        tokio::select! {
            _=app.shutdown.cancelled()=>return,
            _=service.refresh.notified()=>{},
            _=tokio::time::sleep(std::time::Duration::from_secs(15 * 60))=>{}
        }
        loop {
            let net = app.downloads.network();
            if (net.known && !net.connected) || service.streaming() {
                if service.force_feed.load(Ordering::Acquire) {
                    let _ = app.db.kv_set(
                        "yt.tv.feed.status",
                        "Waiting for connection or playback to end",
                    );
                    service.queue_changed.store(true, Ordering::Release);
                }
                break;
            }
            let force = service.force_feed.swap(false, Ordering::AcqRel);
            let result = tokio::select! {
                _=app.shutdown.cancelled()=>return,
                result=service.refresh_feed(force)=>result
            };
            if let Err(e) = &result {
                let _ = app.db.kv_set("yt.tv.feed.status", &safe_error(e));
                service.queue_changed.store(true, Ordering::Release);
            }
            if !matches!(result,Ok(n) if n>0) {
                break;
            }
            tokio::select! {
                _=app.shutdown.cancelled()=>return,
                _=tokio::time::sleep(std::time::Duration::from_secs(8))=>{}
            }
        }
    }
}

pub fn safe_error(e: &anyhow::Error) -> String {
    let message = e.to_string();
    let lower = message.to_lowercase();
    if ["://", "token", "client_secret", "authorization:"]
        .iter()
        .any(|s| lower.contains(s))
    {
        return "Video request failed. Check your connection.".into();
    }
    message
        .lines()
        .next()
        .unwrap_or("Video request failed")
        .chars()
        .take(120)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_and_media_urls_stay_out_of_queue_messages() {
        for text in [
            "Invalid client_secret",
            "Authorization: Bearer test",
            "A refresh token failed",
            "Server https://example.invalid/video",
        ] {
            assert_eq!(
                safe_error(&anyhow::anyhow!(text)),
                "Video request failed. Check your connection."
            );
        }
    }

    #[test]
    fn canonical_video_links_drop_extra_parameters() -> Result<()> {
        for text in [
            "v12345678_A",
            "youtu.be/v12345678_A?list=ignore",
            "https://m.youtube.com/watch?v=v12345678_A&feature=share",
            "https://www.youtube.com/shorts/v12345678_A",
        ] {
            let clip = Clip::parse(text)?;
            assert_eq!(
                clip.url(12899),
                "https://www.youtube.com/watch?v=v12345678_A&t=12s"
            );
        }
        for text in [
            "--help",
            "https://youtube.com.invalid/watch?v=v12345678_A",
            "https://youtube.com/watch?v=v12345678_A&v=v12345678_A",
            "https://youtube.com@localhost/watch?v=v12345678_A",
            "file:///tmp/file",
            "https://youtube.com/playlist?list=PL123456789",
        ] {
            assert!(Clip::parse(text).is_err());
        }
        Ok(())
    }
}
