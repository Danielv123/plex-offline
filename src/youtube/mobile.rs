//! Android JNI contract. The UI and WorkManager use the same library even
//! when a shared link starts the process without a Tauri window.
use super::{
    drive, feed, history,
    innertube::{self, Shelf},
    player_html, playlist, valid_id, Api, Clip,
};
use crate::db::Db;
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    State,
    Status,
    Page {
        view: feed::View,
    },
    Reader {
        view: feed::View,
        videos: Vec<DisplayedVideo>,
    },
    Channel {
        id: String,
    },
    RefreshChannel {
        id: String,
        force: bool,
    },
    Follow {
        id: String,
        name: String,
        on: bool,
    },
    Search {
        videos: Vec<feed::Video>,
    },
    Find {
        query: String,
    },
    Related {
        id: String,
    },
    Stream {
        id: String,
        height: u16,
    },
    SavedShelf {
        shelf: Shelf,
    },
    RefreshShelf {
        shelf: Shelf,
        force: bool,
    },
    #[serde(rename = "youtube_history")]
    YouTubeHistory {
        on: bool,
    },
    EnableReport,
    DisableReport,
    #[serde(rename = "sync_youtube")]
    SyncYouTube {
        force: bool,
    },
    Import {
        csv: String,
    },
    Position {
        id: String,
    },
    BeginInterval {
        id: String,
        position: i64,
        duration: i64,
    },
    Saved {
        ids: Vec<String>,
    },
    Record {
        clip: Clip,
        position: i64,
        duration: i64,
        ended: bool,
        native: bool,
    },
    Mark {
        clip: Clip,
        watched: bool,
    },
    Embed {
        id: String,
        position: i64,
        package: String,
    },
    Connect {
        devices: bool,
    },
    Disable,
    EnablePlaylist,
    DisablePlaylist,
    SyncPlaylist,
    Disconnect,
    Clear,
    Refresh {
        force: bool,
    },
    Sync,
}

/// Only fields displayed on a YouTube video card can cross from the reader.
/// Keep these out of the public search index, the watch log and sync queues.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayedVideo {
    id: String,
    title: String,
    author: String,
    channel: String,
    duration: u64,
    percent: u8,
}

fn reader_cards(db: &Db, view: feed::View, videos: Vec<DisplayedVideo>) -> Result<Vec<feed::Card>> {
    let reason = match view {
        feed::View::Recommended => "YouTube Home",
        feed::View::Subscriptions => "YouTube subscriptions",
        feed::View::History => "YouTube history",
        feed::View::Continue => anyhow::bail!("Invalid YouTube feed"),
    };
    ensure!(videos.len() <= 120, "Too many YouTube videos");
    let mut seen = std::collections::HashSet::new();
    let mut cards = Vec::with_capacity(videos.len());
    for v in videos {
        ensure!(
            valid_id(&v.id)
                && (v.channel.is_empty() || super::valid_channel(&v.channel))
                && !v.title.trim().is_empty()
                && v.title.chars().count() <= 240
                && v.author.chars().count() <= 120
                && !v
                    .title
                    .chars()
                    .chain(v.author.chars())
                    .any(char::is_control)
                && v.percent <= 100
                && v.duration <= 604_800_000,
            "Invalid YouTube card"
        );
        if !seen.insert(v.id.clone()) {
            continue;
        }
        // A percentage can only approximate a playhead. Exact bookmarks, including
        // an explicit reset, take precedence. No inference from a history entry alone.
        let local = history::lookup(db, &v.id)?.filter(|h| !h.remote && h.seen == 0);
        let duration = local
            .as_ref()
            .map(|h| h.duration)
            .filter(|d| *d > 0)
            .unwrap_or(v.duration as i64);
        let watched = local.as_ref().map_or(v.percent == 100, |h| h.watched);
        let position = local.as_ref().map_or_else(
            || {
                if watched {
                    0
                } else {
                    duration * i64::from(v.percent) / 100
                }
            },
            |h| h.position,
        );
        cards.push(feed::Card {
            video: feed::Video {
                id: v.id,
                title: v.title,
                channel: v.channel,
                author: v.author,
                published: 0,
                description: String::new(),
            },
            // Like a pasted video ID, eligible for an anonymous public lookup only.
            public: true,
            subscribed: view == feed::View::Subscriptions,
            position,
            duration,
            watched,
            seen: 0,
            reason: reason.into(),
        });
    }
    Ok(cards)
}

pub struct Library {
    /// Runs on a background thread after a YouTube account shelf changes.
    pub feeds_changed: fn(),
    db: Db,
    api: Api,
    account: Mutex<()>,
    refreshing: Mutex<()>,
    playlists: Mutex<()>,
}

struct Grant<'a> {
    api: &'a Api,
    token: &'a str,
}

impl playlist::Transport for Grant<'_> {
    async fn list(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        self.api.get(path, params, self.token).await
    }

    async fn add(&self, path: &str, part: &str, body: Value) -> Result<Value> {
        self.api
            .send(
                self.api
                    .http
                    .post(format!("{}/{path}", self.api.youtube))
                    .query(&[("part", part)])
                    .json(&body),
                self.token,
            )
            .await
    }
}

impl Library {
    pub fn new(db: Db) -> Result<Self> {
        Ok(Self {
            feeds_changed: || {},
            db,
            api: Api::new()?,
            account: Mutex::new(()),
            refreshing: Mutex::new(()),
            playlists: Mutex::new(()),
        })
    }

    pub async fn handle(&self, input: &str, access: Option<&str>) -> String {
        let request = serde_json::from_str::<Request>(input);
        let result = match request {
            Ok(r) => self.request(r, access).await,
            Err(_) => Err(anyhow::anyhow!("Invalid video request")),
        };
        match result {
            Ok(data) => data.to_string(),
            Err(e) => {
                let msg = e.to_string();
                let safe = if msg.len() > 120
                    || msg.contains("://")
                    || msg.contains('\n')
                    || access.is_some_and(|t| !t.is_empty() && msg.contains(t))
                {
                    "Video library unavailable"
                } else {
                    &msg
                };
                json!({"error":safe}).to_string()
            }
        }
    }

    async fn verified(&self, token: Option<&str>) -> Result<String> {
        let (owner, _) = feed::account(&self.db)?.context("Connect YouTube first")?;
        let (id, _) = self
            .api
            .identity(token.context("Reconnect your Google account")?)
            .await?;
        ensure!(owner == id, "Select the connected YouTube account");
        Ok(id)
    }

    async fn request(&self, r: Request, access: Option<&str>) -> Result<Value> {
        use Request::*;
        let db = &self.db;
        match r {
            State | Status => {
                let (id, name) = feed::account(db)?.unwrap_or_default();
                let playlist =
                    !id.is_empty() && db.kv_get(history::SYNC)?.as_deref() == Some(id.as_str());
                let queue = if playlist {
                    history::pending(db, &id)?.len()
                } else {
                    0
                };
                let mut value = json!({"account":id,"name":name,"sync":drive::enabled(db,&id)?,
                    "playlist":playlist,"queue":queue,
                    "remote_history":innertube::history_enabled(db,&id)?,
                    "reporting":innertube::reporting(db,&id)?,
                    "progress":innertube::report_status(db)?,
                    "home":innertube::status(db,Shelf::Home)?,
                    "subscriptions":innertube::status(db,Shelf::Subscriptions)?,
                    "history_feed":innertube::status(db,Shelf::History)?,
                    "playlist_id":db.kv_get(history::PLAYLIST)?.unwrap_or_default(),
                    "pending":drive::pending(db)?,"last":db.kv_get(drive::STATUS)?.unwrap_or_default()});
                if matches!(r, State) {
                    value["channels"] = serde_json::to_value(feed::channels(db)?)?;
                }
                return Ok(value);
            }
            Page { view } => return Ok(json!({"videos":feed::list(db,view)?})),
            Reader { view, videos } => {
                return Ok(json!({"videos":reader_cards(db, view, videos)?}))
            }
            Find { query } => return Ok(json!({"videos":self.api.inner.search(&query).await?})),
            Related { id } => return Ok(json!({"videos":self.api.inner.related(&id).await?})),
            Stream { id, height } => {
                return Ok(serde_json::to_value(
                    self.api.inner.stream(&id, height).await?,
                )?)
            }
            SavedShelf { shelf } => {
                return Ok(json!({"videos":innertube::list(db,shelf)?,
                "status":innertube::status(db,shelf)?}))
            }
            RefreshShelf { shelf, force } => {
                let owner = self.verified(access).await?;
                let updated = self
                    .api
                    .inner
                    .refresh_shelf(
                        db,
                        &owner,
                        access.context("Reconnect Google")?,
                        shelf,
                        force,
                    )
                    .await?;
                return Ok(json!({"updated":updated}));
            }
            Channel { id } => return Ok(json!({"videos":feed::channel(db,&id)?})),
            RefreshChannel { id, force } => {
                return Ok(json!({"updated":self.api.inner.refresh_channel(db,&id,force).await?}));
            }
            Follow { id, name, on } => feed::follow(db, &id, &name, on)?,
            Import { csv } => {
                let channels = feed::takeout(csv.as_bytes())?;
                return Ok(json!({"added":feed::import(db,&channels)?}));
            }
            Search { videos } => {
                feed::remember_search(db, &videos)?;
                let mut hits = vec![];
                for video in videos.into_iter().filter(|v| valid_id(&v.id)) {
                    let h = history::lookup(db, &video.id)?;
                    hits.push(feed::Card {
                        video,
                        public: true,
                        subscribed: false,
                        watched: h.as_ref().is_some_and(|e| e.watched),
                        seen: h.as_ref().map_or(0, |e| e.seen),
                        position: h.as_ref().map_or(0, |e| e.position),
                        duration: h.map_or(0, |e| e.duration),
                        reason: String::new(),
                    });
                }
                return Ok(json!({"videos":hits}));
            }
            Position { id } => return Ok(json!({"history":history::lookup(db,&id)?})),
            BeginInterval {
                id,
                position,
                duration,
            } => innertube::begin_interval(db, &id, position, duration)?,
            Saved { ids } => {
                ensure!(
                    ids.len() <= 500 && ids.iter().all(|id| valid_id(id)),
                    "Invalid video list"
                );
                let ids = serde_json::to_string(&ids)?;
                let mut rows = json!({});
                db.with(|c| {
                    let mut query=c.prepare("WITH wanted AS (SELECT value FROM json_each(?1))
                        SELECT id,position,watched FROM tv_video_history WHERE id IN wanted
                        UNION ALL SELECT id,position,watched FROM yt_inner_history
                        WHERE id IN wanted AND (position>0 OR watched)")?;
                    let mut cursor=query.query([ids])?;
                    while let Some(row)=cursor.next()? {
                        let key:String=row.get(0)?;
                        rows[key]=json!({"position":row.get::<_,i64>(1)?,"watched":row.get::<_,bool>(2)?});
                    }
                    Ok(())
                })?;
                return Ok(rows);
            }
            Record {
                clip,
                position,
                duration,
                ended,
                native,
            } => {
                ensure!(
                    (0..=604_800_000).contains(&position) && (0..=604_800_000).contains(&duration),
                    "Invalid video time"
                );
                if native {
                    history::record(db, &clip, position, duration, ended)?
                } else {
                    history::embedded(db, &clip, position, duration, ended)?
                }
                let pending = drive::pending(db)?
                    || (ended && db.kv_get(history::SYNC)?.is_some())
                    || innertube::pending(db)? > 0;
                return Ok(json!({"pending":pending}));
            }
            Mark { clip, watched } => {
                history::mark(db, &clip, watched)?;
                return Ok(json!({"pending":drive::pending(db)?}));
            }
            Embed {
                id,
                position,
                package,
            } => return Ok(json!({"html":player_html(&id,position,&package)?})),
            Refresh { force } => {
                let _guard = self
                    .refreshing
                    .try_lock()
                    .map_err(|_| anyhow::anyhow!("Already refreshing"))?;
                let owner = match access {
                    Some(_) => self.verified(access).await.ok(),
                    None => None,
                };
                let mut stats = self
                    .api
                    .refresh_library(db, owner.as_deref().zip(access), force, self.feeds_changed)
                    .await?;
                stats.account_error |= access.is_some() && owner.is_none();
                return Ok(serde_json::to_value(stats)?);
            }
            SyncYouTube { force } => {
                let owner = self.verified(access).await?;
                return Ok(serde_json::to_value(
                    self.api
                        .inner
                        .sync_progress(db, &owner, access.context("Reconnect Google")?, force)
                        .await?,
                )?);
            }
            SyncPlaylist => {
                let _guard = self.playlists.lock().await;
                let Some(owner) = db.kv_get(history::SYNC)? else {
                    return Ok(json!({"queue":0}));
                };
                if !history::pending(db, &owner)?.is_empty() {
                    ensure!(
                        self.verified(access).await? == owner,
                        "Check your YouTube account"
                    );
                    let grant = Grant {
                        api: &self.api,
                        token: access.context("Reconnect Google")?,
                    };
                    let watched = playlist::Watched::new(db, &self.account, &grant);
                    tokio::time::timeout(Duration::from_secs(60), watched.sync(&owner))
                        .await
                        .context("Playlist sync timed out")??;
                }
                return Ok(json!({"queue":history::pending(db,&owner)?.len()}));
            }
            _ => {
                let _guard = self.account.lock().await;
                match r {
                    Connect { devices } => {
                        let (id, name) =
                            self.api.identity(access.context("Connect Google")?).await?;
                        feed::connect(db, &id, &name)?;
                        if devices {
                            drive::enable(db, &id)?;
                        }
                    }
                    Disconnect => {
                        playlist::disable(db)?;
                        drive::disable(db, true)?;
                        feed::disconnect(db)?;
                    }
                    EnablePlaylist => {
                        let owner = self.verified(access).await?;
                        let grant = Grant {
                            api: &self.api,
                            token: access.context("Reconnect Google")?,
                        };
                        let watched = playlist::Watched::new(db, &self.account, &grant);
                        tokio::time::timeout(Duration::from_secs(60), watched.enable(&owner))
                            .await
                            .context("Playlist setup timed out")??;
                    }
                    DisablePlaylist => playlist::disable(db)?,
                    YouTubeHistory { on } => {
                        let (owner, _) = feed::account(db)?.context("Connect YouTube")?;
                        innertube::set_history(db, &owner, on)?;
                    }
                    EnableReport => {
                        let owner = self.verified(access).await?;
                        innertube::enable_reporting(db, &owner)?;
                    }
                    DisableReport => innertube::disable_reporting(db)?,
                    Disable => drive::disable(db, false)?,
                    Clear => history::clear(db)?,
                    Sync => {
                        if db.kv_get(drive::ENABLED)?.is_none() {
                            return Ok(json!({"changed":0}));
                        }
                        let id = self.verified(access).await?;
                        let changes = tokio::time::timeout(
                            Duration::from_secs(45),
                            drive::sync(db, &self.api, &id, access.context("Reconnect Google")?),
                        )
                        .await
                        .context("Device sync timed out")??;
                        return Ok(json!({"changed":changes,"pending":drive::pending(db)?}));
                    }
                    _ => unreachable!(),
                }
            }
        }
        Ok(json!({}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Query, State},
        http::{HeaderMap, StatusCode},
        routing::get,
        Json, Router,
    };
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };
    use tokio::net::TcpListener;

    const OWNER: &str = "UC0000000000000000000000";
    const OTHER: &str = "UC1111111111111111111111";
    const ID: &str = "v12345678_A";

    async fn request(lib: &Library, op: Value, token: Option<&str>) -> Value {
        serde_json::from_str(&lib.handle(&op.to_string(), token).await).unwrap()
    }

    #[tokio::test]
    async fn reader_preserves_order_and_local_resets_without_importing_views() -> Result<()> {
        let db = Db::open_in_memory()?;
        crate::youtube::init(&db)?;
        let lib = Library::new(db.clone())?;
        let call = |op| request(&lib, op, None);
        let clip = json!({"id":ID,"title":"Playhead"});
        let card = |id: &str, n| {
            json!({"id":id,"title":"Clip","author":"Studio",
            "channel":OWNER,"duration":100_000,"percent":n})
        };
        let batch = |view, videos| json!({"op":"reader","view":view,"videos":videos});
        let videos = json!([
            card(ID, 36),
            card("v12345678_B", 100),
            card(ID, 51),
            card("v12345678_C", 0)
        ]);
        for view in ["recommended", "subscriptions", "history"] {
            let page = call(batch(view, videos.clone())).await;
            let rows = page["videos"].as_array().unwrap();
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0]["id"], ID);
            assert_eq!(rows[0]["position"], 36_000);
            assert_eq!(rows[0]["subscribed"], view == "subscriptions");
            assert_eq!(rows[1]["position"], 0);
            assert_eq!(rows[1]["watched"], true);
            assert_eq!(rows[2]["watched"], false);
            assert_eq!(rows[2]["position"], 0);
        }
        assert!(history::recent(&db)?.is_empty());
        assert!(feed::list(&db, feed::View::Recommended)?.is_empty());
        assert!(feed::channels(&db)?.is_empty());
        assert!(feed::account(&db)?.is_none());
        call(
            json!({"op":"record","clip":clip,"position":12345,"duration":95000,
            "ended":false,"native":true}),
        )
        .await;
        let page = call(batch("history", videos.clone())).await;
        assert_eq!(page["videos"][0]["position"], 12345);
        assert_eq!(page["videos"][0]["duration"], 95000);
        call(json!({"op":"mark","clip":clip,"watched":false})).await;
        assert_eq!(
            call(batch("history", videos)).await["videos"][0]["position"],
            0
        );
        let mut extra = card(ID, 1);
        extra["url"] = json!("discard");
        for invalid in [
            json!([extra]),
            json!([card("bad", 0)]),
            json!([card(ID, 101)]),
            json!(vec![card(ID, 1); 121]),
        ] {
            assert!(call(batch("history", invalid)).await.get("error").is_some());
        }
        assert!(call(batch("continue", json!([])))
            .await
            .get("error")
            .is_some());
        Ok(())
    }

    #[tokio::test]
    async fn connect_reports_setup_failures_without_leaking_google_errors() -> Result<()> {
        let db = Db::open_in_memory()?;
        crate::youtube::init(&db)?;
        let mut lib = Library::new(db.clone())?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        lib.api.youtube = format!("http://{}", listener.local_addr()?);
        let router = Router::new().route(
            "/channels",
            get(|headers: HeaderMap| async move {
                let reason = match headers["authorization"].to_str().unwrap() {
                    "Bearer grant-A" => json!({"details":[{"reason":"SERVICE_DISABLED"}]}),
                    "Bearer grant-B" => json!({"errors":[{"reason":"quotaExceeded"}]}),
                    _ => json!({"message":"private project and account details"}),
                };
                (StatusCode::FORBIDDEN, Json(json!({"error":reason})))
            }),
        );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        for (token, expected) in [
            ("grant-A", "YouTube Data API disabled"),
            ("grant-B", "YouTube quota exceeded"),
            ("grant-C", "Check Google API access and quota"),
        ] {
            let op = json!({"op":"connect","devices":false});
            assert_eq!(
                request(&lib, op, Some(token)).await,
                json!({"error":expected})
            );
            assert!(feed::account(&db)?.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn native_hub_contract_checks_account_history_and_explicit_consent() -> Result<()> {
        let db = Db::open_in_memory()?;
        crate::youtube::init(&db)?;
        let mut lib = Library::new(db.clone())?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        lib.api.youtube = format!("http://{}", listener.local_addr()?);
        lib.api.inner = innertube::InnerTube::mock().await?;
        let router = Router::new().route(
            "/channels",
            get(|headers: HeaderMap| async move {
                let channel = if headers["authorization"] == "Bearer example" {
                    OWNER
                } else {
                    OTHER
                };
                Json(json!({"items":[{"id":channel,"snippet":{"title":"Demo"}}]}))
            }),
        );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let call = |op| request(&lib, op, None);
        let signed = |op| request(&lib, op, Some("example"));
        let wrong = |op| request(&lib, op, Some("wrong-account"));
        let state = json!({"op":"status"});
        let show = json!({"op":"youtube_history","on":true});
        let report = json!({"op":"enable_report"});
        let sync = json!({"op":"sync_youtube","force":true});
        let shelf = |name| json!({"op":"refresh_shelf","shelf":name,"force":true});
        assert!(call(show.clone()).await.get("error").is_some());
        assert_eq!(
            call(json!({"op":"find","query":"lectures"})).await["videos"][0]["id"],
            ID
        );
        assert_eq!(
            call(json!({"op":"related","id":ID})).await["videos"][0]["id"],
            "v12345678_B"
        );
        assert_eq!(
            call(json!({"op":"stream","id":ID,"height":720})).await["duration"],
            100000
        );
        assert_eq!(
            signed(json!({"op":"connect","devices":false})).await,
            json!({})
        );
        assert!(signed(report.clone()).await.get("error").is_some());
        assert!(wrong(shelf("home")).await.get("error").is_some());
        let fallback = wrong(json!({"op":"refresh","force":true})).await;
        assert_eq!(fallback["account_error"], true);
        assert_eq!(fallback["youtube_updated"], false);
        assert_eq!(call(state.clone()).await["home"]["count"], 0);
        assert_eq!(signed(shelf("home")).await["updated"], true);
        assert_eq!(
            call(json!({"op":"page","view":"recommended"})).await["videos"][0]["id"],
            "v12345678_B"
        );
        for (name, id) in [("watch_later", "v12345678_C"), ("liked", "v12345678_B")] {
            assert_eq!(signed(shelf(name)).await["updated"], true);
            let v = call(json!({"op":"saved_shelf","shelf":name})).await;
            assert_eq!(v["status"]["count"], 1);
            assert_eq!(v["videos"][0]["id"], id);
        }
        assert_eq!(call(show).await, json!({}));
        assert!(wrong(report.clone()).await.get("error").is_some());
        assert_eq!(signed(shelf("history")).await["updated"], true);
        let saved = call(json!({"op":"saved","ids":[ID,"v12345678_B","v12345678_C"]})).await;
        assert_eq!(saved[ID]["position"], 40_000);
        assert_eq!(saved["v12345678_B"]["watched"], true);
        assert!(saved.get("v12345678_C").is_none());
        assert_eq!(signed(report).await, json!({}));
        let begin = json!({"op":"begin_interval","id":ID,"position":40000,"duration":100000});
        assert_eq!(call(begin).await, json!({}));
        db.with(|c| c.execute("UPDATE yt_inner_sample SET observed=observed-5000", []))?;
        assert_eq!(
            call(
                json!({"op":"record","clip":{"id":ID,"title":"Title"},"position":45000,
            "duration":100000,"ended":false,"native":true})
            )
            .await["pending"],
            true
        );
        assert!(wrong(sync.clone()).await.get("error").is_some());
        assert_eq!(call(state.clone()).await["progress"]["queued"], 1);
        assert_eq!(signed(sync).await["unconfirmed"], 1);
        assert_eq!(call(json!({"op":"disable_report"})).await, json!({}));
        let status = call(state.clone()).await;
        assert_eq!(status["remote_history"], true);
        assert_eq!(status["reporting"], false);
        assert_eq!(status["progress"]["unconfirmed"], 0);
        assert_eq!(call(json!({"op":"disconnect"})).await, json!({}));
        assert_eq!(call(state).await["home"]["count"], 0);
        assert_eq!(history::resume(&db, ID)?, Some(45000));
        Ok(())
    }

    #[tokio::test]
    async fn mobile_playlist_retries_only_real_local_completions_and_respects_disconnect(
    ) -> Result<()> {
        let db = Db::open_in_memory()?;
        crate::youtube::init(&db)?;
        let mut lib = Library::new(db.clone())?;
        let count = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        lib.api.youtube = format!("http://{}", listener.local_addr()?);
        let list = json!({"id":"PL-local","snippet":{"channelId":OWNER,"title":playlist::NAME,
            "description":playlist::DESCRIPTION},"status":{"privacyStatus":"private"}});
        let router = Router::new()
            .route(
                "/channels",
                get(|headers: HeaderMap| async move {
                    let account = if headers["authorization"] == "Bearer correct" {
                        OWNER
                    } else {
                        OTHER
                    };
                    Json(json!({"items":[{"id":account,"snippet":{"title":"Demo"}}]}))
                }),
            )
            .route(
                "/playlists",
                get(move |Query(q): Query<HashMap<String, String>>| async move {
                    assert!(q.contains_key("mine") || q["id"] == "PL-local");
                    Json(json!({"items":[list]}))
                }),
            )
            .route(
                "/playlistItems",
                get(
                    |State(n): State<Arc<AtomicUsize>>,
                     Query(q): Query<HashMap<String, String>>| async move {
                        assert_eq!(q["playlistId"], "PL-local");
                        assert_eq!(q["videoId"], ID);
                        if n.load(Ordering::SeqCst) > 0 {
                            Json(json!({"items":[{"id":"already-present"}]}))
                        } else {
                            Json(json!({"items":[]}))
                        }
                    },
                )
                .post(
                    |State(n): State<Arc<AtomicUsize>>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        assert_eq!(headers["authorization"], "Bearer correct");
                        assert_eq!(body["snippet"]["resourceId"]["videoId"], ID);
                        n.fetch_add(1, Ordering::SeqCst);
                        StatusCode::SERVICE_UNAVAILABLE
                    },
                ),
            )
            .with_state(count.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let token = Some("correct");
        let clip = json!({"id":ID,"title":"Sample"});
        let complete = json!({"op":"record","clip":clip,"position":10000,"duration":10000,"ended":true,"native":true});
        let status = json!({"op":"status"});
        assert_eq!(
            request(&lib, json!({"op":"connect","devices":false}), token).await,
            json!({})
        );
        assert_eq!(
            request(&lib, complete.clone(), None).await["pending"],
            false
        );
        assert!(
            request(&lib, json!({"op":"enable_playlist"}), Some("elsewhere"))
                .await
                .get("error")
                .is_some()
        );
        assert_eq!(
            request(&lib, json!({"op":"enable_playlist"}), token).await,
            json!({})
        );
        let enabled = request(&lib, status.clone(), None).await;
        assert_eq!(enabled["queue"], 0);
        assert_eq!(enabled["playlist"], true);
        assert_eq!(enabled["sync"], false);
        request(&lib, json!({"op":"mark","clip":clip,"watched":true}), None).await;
        assert_eq!(request(&lib, status.clone(), None).await["queue"], 0);
        assert_eq!(request(&lib, complete.clone(), None).await["pending"], true);
        let sync = json!({"op":"sync_playlist"});
        assert!(request(&lib, sync.clone(), Some("elsewhere"))
            .await
            .get("error")
            .is_some());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert!(request(&lib, sync.clone(), token)
            .await
            .get("error")
            .is_some());
        assert_eq!(request(&lib, status.clone(), None).await["queue"], 1);
        assert_eq!(request(&lib, sync.clone(), token).await["queue"], 0);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        request(&lib, complete, None).await;
        request(&lib, json!({"op":"disconnect"}), None).await;
        assert_eq!(request(&lib, status, None).await["playlist"], false);
        assert!(history::pending(&db, OWNER)?.is_empty());
        assert_eq!(request(&lib, sync, token).await["queue"], 0);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        Ok(())
    }
}
