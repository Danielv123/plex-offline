//! Bidirectional watch-state sync with Plex + download rules (planner). STUB.
use crate::app::App;
use crate::model::ItemRef;
use anyhow::Result;
use std::sync::Arc;

#[derive(Default)]
pub struct SyncService {}

impl SyncService {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn start(_app: Arc<App>) {}
    /// Trigger a full sync soon (pull + push + rules).
    pub fn trigger(&self) {}
    /// Called by the player periodically and on stop. Updates local state (dirty) and
    /// pushes to Plex opportunistically when online.
    pub fn record_progress(&self, _app: &Arc<App>, _r: &ItemRef, _offset_ms: i64, _duration_ms: i64, _paused: bool) -> Result<()> {
        Ok(())
    }
    /// Playback stopped (window closed / file ended).
    pub fn record_stop(&self, _app: &Arc<App>, _r: &ItemRef, _offset_ms: i64, _duration_ms: i64) -> Result<()> {
        Ok(())
    }
    /// User marked watched / unwatched.
    pub fn set_watched(&self, _app: &Arc<App>, _r: &ItemRef, _watched: bool) -> Result<()> {
        Ok(())
    }
}
