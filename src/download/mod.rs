//! Resumable download engine. STUB: contract only.
//!
//! Requirements (see ARCHITECTURE.md): survives crashes/power loss/network drops,
//! resumes with HTTP Range into `<final>.part`, validates with ETag/size, strict
//! priority order, bandwidth limit, concurrency limit, low-disk pause.
use crate::app::App;
use anyhow::Result;
use std::sync::Arc;

#[derive(Default)]
pub struct DownloadManager {}

impl DownloadManager {
    pub fn new() -> Self {
        Self::default()
    }
    /// Spawn the scheduler loop.
    pub fn start(_app: Arc<App>) {}
    /// Fetch details for an item, store item metadata and enqueue it. Returns download id.
    pub async fn enqueue(&self, _app: &Arc<App>, _r: &crate::model::ItemRef, _rule_id: Option<i64>) -> Result<i64> {
        anyhow::bail!("not implemented")
    }
    pub fn pause(&self, _app: &Arc<App>, _id: i64) -> Result<()> {
        Ok(())
    }
    pub fn resume(&self, _app: &Arc<App>, _id: i64) -> Result<()> {
        Ok(())
    }
    /// Remove a download; if `delete_files`, also delete the local file, .part and subtitles.
    pub async fn remove(&self, _app: &Arc<App>, _id: i64, _delete_files: bool) -> Result<()> {
        Ok(())
    }
    /// Wake the scheduler (e.g. after enqueue or connectivity change).
    pub fn kick(&self) {}
}
