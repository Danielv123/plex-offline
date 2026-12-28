//! Direct YouTube web protocol for host-independent discovery, watch lists and
//! progress. Account requests use the user's own OAuth grant. No browser state,
//! client secrets, media signatures or third-party account credentials.
mod activity;
mod library;
mod parse;
mod player;
#[cfg(test)]
mod tests;

use super::{
    bounded,
    feed::{self, Video},
    now, valid_channel, valid_id,
};
use anyhow::{bail, ensure, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, time::Duration};

pub(crate) use activity::checkpoint;
pub use activity::{
    begin_interval, disable_reporting, enable_reporting, pending, report_status, reporting,
    ReportStatus,
};
pub(crate) use library::{card, clear_history, disconnect, init, subscriptions};
pub use library::{history_enabled, list, set_history, status};
pub use player::Stream;

const BASE: &str = "https://youtubei.googleapis.com/youtubei/v1";
const WEB_VERSION: &str = "2.20261222.00.00";
// The public Videos tab's browseEndpoint.params. This is the same selector
// across channels and avoids downloading the channel's entire Home page first.
const VIDEOS_TAB: &str = "EgZ2aWRlb3PyBgQKAjoA";
pub const AGENT: &str = concat!(
    "PlexOffline/",
    env!("CARGO_PKG_VERSION"),
    " (personal media client)"
);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Shelf {
    Home,
    Subscriptions,
    History,
    WatchLater,
    Liked,
    Uploads,
    Search,
    Related,
}

impl Shelf {
    fn browse_id(self) -> Result<&'static str> {
        Ok(match self {
            Self::Home => "FEwhat_to_watch",
            Self::Subscriptions => "FEsubscriptions",
            Self::History => "FEhistory",
            Self::WatchLater => "VLWL",
            Self::Liked => "VLLL",
            _ => bail!("Not a YouTube shelf"),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Item {
    video: Video,
    duration: i64,
    position: i64,
    watched: bool,
}

struct Page {
    items: Vec<Item>,
    next: Option<String>,
}

pub struct InnerTube {
    http: Client,
    base: String,
    refresh: tokio::sync::Mutex<()>,
    history_refresh: tokio::sync::Mutex<()>,
    sending: tokio::sync::Mutex<()>,
}

impl InnerTube {
    pub fn new() -> Result<Self> {
        Ok(Self {
            http: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(AGENT)
                .connect_timeout(Duration::from_secs(6))
                .timeout(Duration::from_secs(16))
                .build()?,
            base: BASE.into(),
            refresh: tokio::sync::Mutex::new(()),
            history_refresh: tokio::sync::Mutex::new(()),
            sending: tokio::sync::Mutex::new(()),
        })
    }

    async fn post(
        &self,
        path: &'static str,
        mut body: Value,
        access: Option<&str>,
    ) -> Result<Value> {
        body["context"] =
            json!({"client":{"clientName":"WEB","clientVersion":WEB_VERSION,"hl":"en"}});
        let mut req = self
            .http
            .post(format!("{}/{path}", self.base))
            .query(&[("prettyPrint", "false")])
            .json(&body);
        if let Some(token) = access {
            ensure!(!token.trim().is_empty(), "Reconnect YouTube");
            req = req.bearer_auth(token);
        }
        let response = req
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Cannot reach YouTube"))?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => bail!("YouTube declined access"),
            429 => bail!("YouTube is busy. Try again later."),
            _ => bail!("YouTube request failed"),
        }
        let bytes = bounded(response, 4 * 1024 * 1024).await?;
        let obj: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid YouTube response"))?;
        ensure!(
            obj.is_object() && obj.get("error").is_none(),
            "YouTube request failed"
        );
        if access.is_some() {
            // A rejected grant can also be returned as a successful, signed-out
            // response. Never replace a personalized cache with those results.
            ensure!(
                obj.pointer("/responseContext/mainAppWebResponseContext/loggedOut")
                    .and_then(Value::as_bool)
                    == Some(false),
                "YouTube did not recognize this sign-in"
            );
        }
        ensure!(
            !obj["alerts"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|a| a["alertRenderer"]["type"] == "ERROR"
                    || a["alertWithButtonRenderer"]["type"] == "ERROR"),
            "YouTube could not load this feed"
        );
        Ok(obj)
    }

    async fn fetch(
        &self,
        shelf: Shelf,
        value: &str,
        access: Option<&str>,
        max_pages: usize,
        current: impl Fn() -> Result<bool>,
    ) -> Result<Vec<Item>> {
        let (path, mut request) = match shelf {
            Shelf::Search => {
                let q = value.trim();
                ensure!(
                    !q.is_empty() && q.chars().count() <= 150 && !q.chars().any(char::is_control),
                    "Enter a shorter search"
                );
                ("search", json!({"query":q}))
            }
            Shelf::Related => {
                ensure!(valid_id(value) && value != "tv_test_001", "Invalid video");
                ("next", json!({"videoId":value}))
            }
            _ => {
                ensure!(
                    access.is_some() || shelf == Shelf::Home,
                    "Sign in to YouTube"
                );
                ("browse", json!({"browseId":shelf.browse_id()?}))
            }
        };
        let mut seen = HashSet::new();
        let mut visited = HashSet::new();
        let mut result = Vec::new();
        let timestamp = now();
        for page_index in 0..max_pages.min(5) {
            ensure!(current()?, "YouTube account changed");
            let attempt = self
                .post(path, request, access)
                .await
                .and_then(|v| parse::page(&v, shelf, page_index > 0, timestamp));
            let page = match attempt {
                Ok(p) => p,
                Err(_) if !result.is_empty() => break,
                Err(e) => return Err(e),
            };
            let before = result.len();
            result.extend(
                page.items
                    .into_iter()
                    .filter(|item| seen.insert(item.video.id.clone())),
            );
            if result.len() == before || result.len() >= 200 {
                break;
            }
            let Some(next) = page.next.filter(|s| visited.insert(s.clone())) else {
                break;
            };
            request = json!({"continuation":next});
        }
        result.truncate(200);
        Ok(result)
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Video>> {
        Ok(self
            .fetch(Shelf::Search, query, None, 1, || Ok(true))
            .await?
            .into_iter()
            .take(40)
            .map(|item| item.video)
            .collect())
    }

    pub async fn uploads(&self, channel: &str) -> Result<Vec<Video>> {
        ensure!(valid_channel(channel), "Invalid channel");
        let data = self
            .post(
                "browse",
                json!({"browseId":channel,"params":VIDEOS_TAB}),
                None,
            )
            .await?;
        let meta = &data["metadata"]["channelMetadataRenderer"];
        ensure!(
            meta["externalId"] == channel,
            "YouTube returned a different channel"
        );
        let title = parse::label(meta["title"].as_str().unwrap_or(channel), 100);
        let grid = data
            .pointer("/contents/twoColumnBrowseResultsRenderer/tabs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|tab| &tab["tabRenderer"])
            .any(|tab| {
                tab["selected"] == true
                    && (tab["title"] == "Videos"
                        || tab["endpoint"]["browseEndpoint"]["params"] == VIDEOS_TAB)
            });
        ensure!(grid, "No channel videos");
        let page = parse::page(&data, Shelf::Uploads, false, now())?;
        Ok(page
            .items
            .into_iter()
            .map(|card| {
                let mut v = card.video;
                // On this tab the first metadata row normally contains views and
                // age. The author is supplied by the page header instead.
                v.author = title.clone();
                v.channel = channel.into();
                v
            })
            .take(50)
            .collect())
    }

    /// This is requested only when the user chooses Related on a specific video.
    pub async fn related(&self, id: &str) -> Result<Vec<Video>> {
        Ok(self
            .fetch(Shelf::Related, id, None, 1, || Ok(true))
            .await?
            .into_iter()
            .map(|item| item.video)
            .filter(|v| v.id != id)
            .take(40)
            .collect())
    }
}
