//! Consent-gated delivery of real, locally completed plays. This is a
//! private YouTube playlist, independent of both Watch History and Drive.
use super::{history, valid_id};
use crate::db::Db;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::future::Future;
use tokio::sync::Mutex;

pub const STATUS: &str = "yt.playlist.status";
pub const NAME: &str = "Plex Offline · Watched";
pub const DESCRIPTION: &str = "Videos finished in Plex Offline.";
const LEGACY: &str = "Videos finished in Plex Offline on this TV.";

/// The TV refreshes its device grant internally. Android supplies a new
/// short-lived grant for each batch. Neither path gives tokens to the player.
pub trait Transport: Sync {
    fn list(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> impl Future<Output = Result<Value>> + Send;
    fn add(
        &self,
        path: &str,
        part: &str,
        body: Value,
    ) -> impl Future<Output = Result<Value>> + Send;
}

pub struct Watched<'a, T> {
    db: &'a Db,
    writes: &'a Mutex<()>,
    client: &'a T,
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Incomplete response from YouTube")
}

impl<'a, T: Transport> Watched<'a, T> {
    pub fn new(db: &'a Db, writes: &'a Mutex<()>, client: &'a T) -> Self {
        Self { db, writes, client }
    }

    // Recover a playlist after a lost creation response or a new device grant.
    // A same-name personal playlist is never sufficient evidence of a match.
    async fn find_playlist(&self, channel: &str) -> Result<Option<String>> {
        let mut token = String::new();
        let mut found = None;
        let mut pages = std::collections::HashSet::new();
        loop {
            let mut params = vec![
                ("part", "snippet,status"),
                ("mine", "true"),
                ("maxResults", "50"),
            ];
            if !token.is_empty() {
                params.push(("pageToken", token.as_str()));
            }
            let result = self.client.list("playlists", &params).await?;
            for item in result["items"]
                .as_array()
                .context("Missing playlist data")?
            {
                let snippet = &item["snippet"];
                if snippet["channelId"] == channel
                    && snippet["title"] == NAME
                    && (snippet["description"] == DESCRIPTION || snippet["description"] == LEGACY)
                {
                    ensure!(
                        item["status"]["privacyStatus"] == "private",
                        "Make the watched playlist private first"
                    );
                    ensure!(
                        found.is_none(),
                        "Rename duplicate watched playlists before enabling sync"
                    );
                    found = Some(field(item, "id")?.to_owned());
                }
            }
            let Some(next) = result["nextPageToken"].as_str().filter(|p| !p.is_empty()) else {
                return Ok(found);
            };
            ensure!(
                pages.len() < 100 && next.len() < 4096 && pages.insert(next.to_owned()),
                "Invalid playlist page"
            );
            token = next.to_owned();
        }
    }

    /// Called under the shell’s consent lock after it verifies the connected channel.
    pub async fn enable(&self, channel: &str) -> Result<()> {
        ensure!(super::valid_channel(channel), "Invalid channel");
        let playlist = if let Some(id) = self.db.kv_get(history::PLAYLIST)? {
            self.check_private(&id, channel).await?;
            id
        } else if let Some(id) = self.find_playlist(channel).await? {
            id
        } else {
            let response = self
                .client
                .add(
                    "playlists",
                    "snippet,status",
                    json!({
                        "snippet":{"title": NAME, "description":DESCRIPTION},
                        "status":{"privacyStatus":"private"}
                    }),
                )
                .await?;
            ensure!(
                response["status"]["privacyStatus"] == "private"
                    && response["snippet"]["channelId"] == channel,
                "Private playlist could not be verified"
            );
            field(&response, "id")?.to_owned()
        };
        self.db.kv_set(history::PLAYLIST, &playlist)?;
        self.db.kv_set(history::SYNC, channel)?;
        self.db.kv_delete(STATUS)
    }

    async fn check_private(&self, id: &str, channel: &str) -> Result<()> {
        let list = self
            .client
            .list("playlists", &[("part", "snippet,status"), ("id", id)])
            .await?;
        let item = &list["items"][0];
        ensure!(
            item["id"] == id
                && item["snippet"]["channelId"] == channel
                && item["status"]["privacyStatus"] == "private",
            "Check the watched playlist and its privacy"
        );
        Ok(())
    }

    async fn send_one(&self, playlist: &str, channel: &str, id: &str) -> Result<()> {
        ensure!(valid_id(id) && id != "tv_test_001", "Invalid saved video");
        // Check membership before each insert. The previous request may have
        // succeeded on YouTube even if the device never received the response.
        let result = self
            .client
            .list(
                "playlistItems",
                &[("part", "id"), ("playlistId", playlist), ("videoId", id)],
            )
            .await?;
        let missing = result["items"]
            .as_array()
            .context("Missing playlist data")?
            .is_empty();
        if missing {
            self.check_private(playlist, channel).await?;
        }
        let _guard = self.writes.lock().await;
        if !history::enabled_for(self.db, channel, playlist, id)? {
            return Ok(());
        }
        if missing {
            let reply = self.client.add("playlistItems", "snippet", json!({
                "snippet":{"playlistId": playlist, "resourceId":{"kind":"youtube#video","videoId":id}}
            })).await?;
            field(&reply, "id")?;
        }
        history::delivered(self.db, channel, id)
    }

    pub async fn sync(&self, channel: &str) -> Result<()> {
        ensure!(
            self.db.kv_get(history::SYNC)?.as_deref() == Some(channel),
            "Check your YouTube account"
        );
        let pending = history::pending(self.db, channel)?;
        if pending.is_empty() {
            return Ok(());
        }
        let playlist = self
            .db
            .kv_get(history::PLAYLIST)?
            .context("Reconnect your playlist")?;
        // Release the write lock between videos. Disable, disconnect and clear
        // can take effect while membership and privacy checks are in flight.
        for id in pending.into_iter().take(10) {
            if !history::enabled_for(self.db, channel, &playlist, &id)? {
                break;
            }
            if let Err(e) = self.send_one(&playlist, channel, &id).await {
                let _guard = self.writes.lock().await;
                if history::enabled_for(self.db, channel, &playlist, &id)? {
                    history::defer(self.db, channel, &id)?;
                    self.db.kv_set(STATUS,"Playlist update pending. Check the playlist, privacy and Google connection.")?;
                    return Err(e);
                }
                break;
            }
        }
        self.db.kv_delete(STATUS)
    }
}

pub fn disable(db: &Db) -> Result<()> {
    history::disable(db)?;
    db.kv_delete(history::PLAYLIST)?;
    db.kv_delete(STATUS)
}
