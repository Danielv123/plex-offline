//! Shared YouTube library. Public feeds, Google API calls and the media
//! resolvers have separate clients. No player receives OAuth credentials.
pub mod drive;
pub mod feed;
pub mod history;
pub mod innertube;
#[cfg(any(target_os = "android", test))]
pub mod mobile;
pub mod playlist;
pub mod takeout;
#[cfg(test)]
mod tests;
pub mod thumb;

use crate::db::Db;
use anyhow::{ensure, Result};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub id: String,
    pub title: String,
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Clip {
    pub fn from_id(id: &str) -> Result<Self> {
        ensure!(
            valid_id(id),
            "Enter a YouTube video link or 11-character ID"
        );
        Ok(Self {
            id: id.into(),
            title: id.into(),
        })
    }

    pub fn parse(input: &str) -> Result<Self> {
        let raw = input.trim();
        if valid_id(raw) {
            return Self::from_id(raw);
        }
        let raw = if !raw.contains("://") {
            format!("https://{raw}")
        } else {
            raw.to_owned()
        };
        let Ok(u) = Url::parse(&raw) else {
            anyhow::bail!("Invalid YouTube link")
        };
        ensure!(
            matches!(u.scheme(), "http" | "https")
                && u.username().is_empty()
                && u.password().is_none()
                && u.port().is_none(),
            "Invalid YouTube link"
        );
        let path = u.path().trim_end_matches('/');
        match u.host_str() {
            Some("youtu.be" | "www.youtu.be") => Self::from_id(path.trim_start_matches('/')),
            Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com") => {
                if path == "/watch" {
                    let ids: Vec<_> = u.query_pairs().filter(|(k, _)| k == "v").collect();
                    if ids.len() == 1 {
                        return Self::from_id(&ids[0].1);
                    }
                }
                for prefix in ["/shorts/", "/embed/", "/live/"] {
                    if let Some(id) = path.strip_prefix(prefix) {
                        return Self::from_id(id);
                    }
                }
                anyhow::bail!("Enter one video, not a playlist")
            }
            _ => anyhow::bail!("Enter a YouTube link or video ID"),
        }
    }

    pub fn url(&self, start_ms: i64) -> String {
        let mut url = format!("https://www.youtube.com/watch?v={}", self.id);
        if start_ms >= 1000 {
            url.push_str(&format!("&t={}s", start_ms / 1000));
        }
        url
    }
}

pub fn init(db: &Db) -> Result<()> {
    history::init(db)?;
    thumb::init(db)?;
    feed::init(db)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Only fixed Google endpoints receive an access token. Never follow a
/// redirect or pass a raw response body to UI or logs.
pub struct Api {
    pub inner: innertube::InnerTube,
    http: reqwest::Client,
    youtube: String,
    drive: String,
    atom: String,
}

impl Api {
    pub fn new() -> Result<Self> {
        Ok(Self {
            inner: innertube::InnerTube::new()?,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(18))
                .build()?,
            youtube: "https://youtube.googleapis.com/youtube/v3".into(),
            drive: "https://www.googleapis.com".into(),
            atom: "https://www.youtube.com/feeds/videos.xml".into(),
        })
    }

    async fn send(&self, request: reqwest::RequestBuilder, token: &str) -> Result<Value> {
        ensure!(!token.is_empty(), "Connect your YouTube account");
        let r = request
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Cannot reach Google"))?;
        match r.status().as_u16() {
            200..=299 => {}
            401 => anyhow::bail!("Reconnect your YouTube account"),
            403 if r.url().as_str().starts_with(&format!("{}/", self.youtube)) => {
                // A Google error message may include the caller's project or credentials.
                // Only use known machine-readable reasons from a bounded response.
                let bytes = bounded(r, 64 * 1024).await.unwrap_or_default();
                anyhow::bail!(youtube_denial(&bytes))
            }
            403 => anyhow::bail!("Check Google API access and quota"),
            429 => anyhow::bail!("Google is busy. Try again later."),
            _ => anyhow::bail!("Google request failed"),
        }
        serde_json::from_slice(&bounded(r, 2 * 1024 * 1024).await?)
            .map_err(|_| anyhow::anyhow!("Invalid Google response"))
    }

    async fn get(&self, path: &str, args: &[(&str, &str)], token: &str) -> Result<Value> {
        self.send(
            self.http
                .get(format!("{}/{path}", self.youtube))
                .query(args),
            token,
        )
        .await
    }

    pub async fn identity(&self, token: &str) -> Result<(String, String)> {
        let mine = self
            .get(
                "channels",
                &[
                    ("part", "snippet"),
                    ("mine", "true"),
                    ("maxResults", "1"),
                    ("fields", "items(id,snippet/title)"),
                ],
                token,
            )
            .await?;
        let channel = &mine["items"][0];
        let id = channel["id"].as_str().unwrap_or("");
        ensure!(valid_channel(id), "Choose a YouTube channel");
        Ok((
            id.into(),
            channel["snippet"]["title"]
                .as_str()
                .unwrap_or(id)
                .chars()
                .take(100)
                .collect(),
        ))
    }
}

fn youtube_denial(bytes: &[u8]) -> &'static str {
    let response = serde_json::from_slice::<Value>(bytes).unwrap_or_default();
    for list in ["errors", "details"] {
        for item in response["error"][list].as_array().into_iter().flatten() {
            match item["reason"].as_str().unwrap_or_default() {
                "accessNotConfigured" | "SERVICE_DISABLED" => return "YouTube Data API disabled",
                "quotaExceeded" | "dailyLimitExceeded" | "QUOTA_EXCEEDED" => {
                    return "YouTube quota exceeded"
                }
                "youtubeSignupRequired" => return "Choose a YouTube channel",
                _ => {}
            }
        }
    }
    "Check Google API access and quota"
}

async fn bounded(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("Connection interrupted"))?
    {
        ensure!(chunk.len() <= max - bytes.len(), "Response too large");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub fn valid_channel(id: &str) -> bool {
    id.len() == 24
        && id.starts_with("UC")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The package ID is the documented embed origin for installed apps.
pub fn player_html(id: &str, start_ms: i64, package: &str) -> Result<String> {
    ensure!(
        valid_id(id)
            && matches!(
                package,
                "app.plexoffline.tv" | "app.plexoffline" | "app.plexoffline.preview"
            ),
        "Invalid player request"
    );
    Ok(include_str!("player.html")
        .replace("__VIDEO_ID__", id)
        .replace("__APP_ID__", package)
        .replace(
            "__START_SECONDS__",
            &(start_ms.clamp(0, 604_800_000) / 1000).to_string(),
        ))
}
