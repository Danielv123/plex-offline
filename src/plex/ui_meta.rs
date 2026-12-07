//! Metadata lookup for the web UI (show/season headers). Owned by the web module.
use super::{json, Entry, ServerConn};
use anyhow::{anyhow, Result};

impl ServerConn {
    /// Metadata of any item (show, season, movie, episode) as a browse entry.
    pub async fn metadata_entry(&self, rating_key: &str) -> Result<Entry> {
        let bytes = self
            .get_bytes(&format!(
                "/library/metadata/{}",
                urlencoding::encode(rating_key)
            ))
            .await?;
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| anyhow!("invalid metadata JSON: {e}"))?;
        json::map_entries(&self.server_id, &body)
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("item {rating_key} not found"))
    }
}
