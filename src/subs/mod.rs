//! Subtitle acquisition: sidecar streams from Plex, server-side search, OpenSubtitles fallback,
//! all queued and retried for weak connections. STUB.
use crate::app::App;
use anyhow::Result;
use std::sync::Arc;

#[derive(Default)]
pub struct SubtitleService {}

impl SubtitleService {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn start(_app: Arc<App>) {}
    /// Called by the downloader when a file finished (or for already-downloaded items).
    pub fn on_downloaded(&self, _app: &Arc<App>, _r: &crate::model::ItemRef) {}
    pub fn kick(&self) {}
}
