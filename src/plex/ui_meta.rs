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

impl ServerConn {
    /// Candidate artwork paths for a poster, best first: the item's own thumb, its art
    /// (background), parent/grandparent thumbs, then the first episode's thumb (for shows
    /// and seasons without a poster, e.g. YouTube-style channels).
    pub async fn poster_candidates(&self, rating_key: &str) -> Result<Vec<String>> {
        let rk = urlencoding::encode(rating_key);
        let bytes = self.get_bytes(&format!("/library/metadata/{rk}")).await?;
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| anyhow!("invalid metadata JSON: {e}"))?;
        let mut out = Vec::new();
        let mut kind = String::new();
        if let Some(m) = json::v_arr(json::container(&body), "Metadata").first() {
            kind = json::v_str(m.get("type")).unwrap_or_default();
            for k in ["thumb", "art", "parentThumb", "grandparentThumb"] {
                if let Some(p) = json::v_str(m.get(k)) {
                    if !out.contains(&p) {
                        out.push(p);
                    }
                }
            }
        }
        if kind == "show" || kind == "season" {
            let leaves = self
                .get_bytes(&format!(
                    "/library/metadata/{rk}/allLeaves?X-Plex-Container-Start=0&X-Plex-Container-Size=1"
                ))
                .await
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
            if let Some(v) = leaves {
                if let Some(p) = json::v_arr(json::container(&v), "Metadata")
                    .first()
                    .and_then(|m| json::v_str(m.get("thumb")))
                {
                    if !out.contains(&p) {
                        out.push(p);
                    }
                }
            }
        }
        Ok(out)
    }
}
