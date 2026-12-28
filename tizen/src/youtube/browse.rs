//! Native TV browsing. Account feeds, public media lookup and the embedded
//! player keep their own credentials and playback paths.
use super::{Clip, Service, google, history, media, queue, valid_id};
use crate::{
    catalog::{Action as Nav, Art, Outcome, Page as Screen, Row, size},
    playback::fraction,
    storage::{self, Drive},
    videos::{self, Video},
};
use anyhow::{Context, Result, bail};
use plex_offline_core::youtube::{
    drive,
    feed::{self, View},
    innertube::{self, Shelf},
    takeout, valid_channel,
};
use plex_offline_core::{app::App, db::Db, player::native::clock};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum Page {
    Feed(View),
    Channels,
    Uploads(String),
    Import,
    ImportHistory,
    Devices,
    PublicSearch(String),
    Related(String),
    Library(Shelf),
    Search(String, String),
    Subscriptions(String),
    Channel(String),
    Playlist(String, String),
    Detail(Clip, Source),
    Saved,
    History,
    HistoryConsent,
    ReportConsent,
    Account,
    Connect(bool, bool),
    Consent,
    Disable,
    Disconnect,
    Clear,
    Remove(Clip),
    Phone(Clip, i64),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Public,
    Online,
    Personal,
    Managed,
    Usb(Video),
    History,
}

impl Page {
    pub fn local(&self) -> bool {
        !matches!(
            self,
            Self::Search(..)
                | Self::PublicSearch(_)
                | Self::Related(_)
                | Self::Subscriptions(_)
                | Self::Channel(_)
                | Self::Playlist(..)
                | Self::Connect(..)
                | Self::ImportHistory
                | Self::Import
                | Self::Phone(..)
        )
    }
}

#[derive(Clone, Debug)]
pub enum Action {
    Import(Arc<[feed::Channel]>),
    ImportHistory(Arc<takeout::Activity>),
    Follow(String, String, bool),
    Mark(Clip, bool),
    RefreshFeed,
    RefreshShelf(Shelf),
    RefreshChannel(String),
    ShowHistory(bool),
    ShareProgress(bool),
    SyncHistory,
    DeviceSync(bool),
    SyncNow,
    Check,
    PublicSearch,
    Search,
    Link,
    Embed(Clip, i64),
    Official(Clip, i64),
    Stream(Clip),
    Save(Clip),
    Play(String),
    Pause(String, bool),
    Remove(String),
    Quality,
    Enable,
    Disable,
    Sync,
    Disconnect,
    Clear,
}

fn open(page: Page) -> Nav {
    Nav::Open(Screen::Tube(page))
}
fn row(title: impl Into<String>, note: impl Into<String>, action: Action) -> Row {
    Row::new(title, note, Nav::Tube(action))
}

pub fn thumb(action: &Nav) -> Option<Art> {
    match action {
        Nav::Open(Screen::Tube(Page::Detail(c, _))) if c.id != "tv_test_001" => {
            Some(Art::YouTube(c.id.clone()))
        }
        _ => None,
    }
}

fn height(db: &Db) -> u16 {
    match db.kv_get("yt.height").ok().flatten().as_deref() {
        Some("360") => 360,
        Some("1080") => 1080,
        _ => 720,
    }
}

pub fn home(app: &App, drives: &[Drive]) -> Result<Vec<Row>> {
    let db = &app.db;
    let account = google::account(db)?;
    let saved =
        queue::list(db)?.iter().filter(|j| j.ready()).count() + videos::list(db, drives)?.len();
    let following = feed::channels(db)?.len();
    let home = innertube::status(db, Shelf::Home)?;
    let subscriptions = innertube::status(db, Shelf::Subscriptions)?;
    let history = innertube::status(db, Shelf::History)?;
    let resume = history::recent(db)?
        .iter()
        .filter(|e| !e.watched && e.position > 0)
        .count();
    let mut rows = vec![
        Row::new(
            "Subscriptions",
            if subscriptions.count > 0 {
                subscriptions.label("YouTube", "")
            } else if following > 0 {
                format!("{following} channels")
            } else {
                "Follow a channel or connect YouTube".into()
            },
            open(Page::Feed(View::Subscriptions)),
        )
        .describe(subscriptions.problem),
        Row::new(
            if home.count > 0 {
                "YouTube Home"
            } else {
                "Recommended"
            },
            home.label("For you", "Picked on this device"),
            open(Page::Feed(View::Recommended)),
        )
        .describe(home.problem),
        Row::new(
            "Continue watching",
            format!("{resume} in progress"),
            open(Page::Feed(View::Continue)),
        ),
        row("Search YouTube", "Public videos", Action::PublicSearch),
        Row::new("Saved videos", format!("{saved} on USB"), open(Page::Saved)),
        Row::new("Channels", "Following", open(Page::Channels)),
        Row::new(
            "Import subscriptions…",
            "Google Takeout · USB",
            open(Page::Import),
        )
        .describe("Place subscriptions.csv at the top level of a USB drive."),
        row("Open video link", "Link or video ID", Action::Link),
        Row::new(
            "Watch history",
            history.label("YouTube + this TV", "Plex Offline"),
            open(Page::History),
        )
        .describe(history.problem),
        Row::new(
            "Import watch history…",
            "Google Takeout · USB",
            open(Page::ImportHistory),
        )
        .describe("Place watch-history.json at the top level of a USB drive."),
        row(
            "Refresh videos",
            db.kv_get("yt.tv.feed.status")?.unwrap_or_default(),
            Action::RefreshFeed,
        ),
    ];
    if account.is_some() {
        for (idx, (name, shelf)) in [
            ("Watch later", Shelf::WatchLater),
            ("Liked videos", Shelf::Liked),
        ]
        .into_iter()
        .enumerate()
        {
            let status = innertube::status(db, shelf)?;
            rows.insert(
                5 + idx,
                Row::new(
                    name,
                    status.label(&format!("{} videos", status.count), "YouTube"),
                    open(Page::Library(shelf)),
                )
                .describe(status.problem),
            );
        }
    }
    rows.push(Row::new(
        "YouTube account",
        account.map(|a| a.name).unwrap_or_else(|| "Connect".into()),
        open(Page::Account),
    ));
    rows.push(Row::new(
        "Open YouTube app",
        "Samsung · Premium",
        Nav::YouTube,
    ));
    Ok(rows)
}

pub fn downloads(db: &Db, ready: bool) -> Result<Vec<Row>> {
    let mut rows = vec![];
    for j in queue::list(db)?.into_iter().filter(|j| j.ready() == ready) {
        let status = match &*j.state {
            "active" if j.total == 0 => "Finding video",
            "active" if j.total == j.bytes => "Finishing",
            "active" => "Downloading",
            "failed" => "Failed",
            "paused" => "Paused",
            "pausing" => "Pausing",
            "queued" if j.waiting => "Retry scheduled",
            "queued" => "Queued",
            _ => "USB",
        };
        let note = if ready {
            format!(
                "{}   ·   USB   ·   {}",
                position(db, &j.clip.id)?,
                size(j.bytes as i64)
            )
            .trim_start_matches("   ·   ")
            .to_string()
        } else if j.total > 0 {
            format!(
                "{status}   ·   {} / {}",
                size(j.bytes as i64),
                size(j.total as i64)
            )
        } else {
            status.to_owned()
        };
        let mut r = Row::new(
            j.clip.title.clone(),
            note,
            open(Page::Detail(j.clip, Source::Managed)),
        )
        .describe(j.error);
        if !ready {
            r.progress = fraction(j.bytes as i64, j.total as i64);
        }
        rows.push(r);
    }
    Ok(rows)
}

fn position(db: &Db, id: &str) -> Result<String> {
    Ok(match history::lookup(db, id)? {
        Some(e) if e.watched => "Watched".into(),
        Some(e) if e.seen > 0 || (e.remote && e.position == 0) => "Viewed on YouTube".into(),
        Some(e) if e.position > 0 => format!("Resume {}", clock(e.position)),
        _ => String::new(),
    })
}

pub fn play(app: &App, clip: &Clip, source: &Source) -> Result<Nav> {
    let db = &app.db;
    if queue::list(db)?
        .iter()
        .any(|j| j.ready() && j.clip.id == clip.id)
        && app.platform.media_available()
    {
        return Ok(Nav::Tube(Action::Play(clip.id.clone())));
    }
    let resume = history::resume(db, &clip.id)?;
    match source {
        Source::Usb(v) => {
            let mut v = v.clone();
            v.position = resume.unwrap_or(v.position);
            Ok(Nav::Video(v))
        }
        Source::Public | Source::Personal | Source::Managed => {
            Ok(Nav::Tube(Action::Stream(clip.clone())))
        }
        _ => Ok(Nav::Tube(Action::Embed(
            clip.clone(),
            resume.unwrap_or_default(),
        ))),
    }
}

fn detail(app: &App, clip: &Clip, source: &Source) -> Result<Vec<Row>> {
    let db = &app.db;
    let job = queue::list(db)?.into_iter().find(|j| j.clip.id == clip.id);
    let resume = history::resume(db, &clip.id)?.unwrap_or(match source {
        Source::Usb(v) => v.position,
        _ => 0,
    });
    let mut rows = vec![];
    let play = if resume > 0 {
        format!("Resume at {}", clock(resume))
    } else {
        "Play".into()
    };
    let mut title = clip.clone();
    if let Some(j) = &job {
        title.title = j.clip.title.clone();
        if j.ready() {
            rows.push(row(&play, "Offline · USB", Action::Play(clip.id.clone())));
        } else {
            let paused = matches!(j.state.as_str(), "paused" | "failed");
            let label = match j.state.as_str() {
                "failed" => "Retry download",
                "paused" => "Resume download",
                "pausing" => "Pausing…",
                _ => "Pause download",
            };
            let note = if j.total > 0 {
                format!("{} / {}", size(j.bytes as i64), size(j.total as i64))
            } else {
                format!("Up to {}p", j.height)
            };
            let mut r = if j.state == "pausing" {
                Row::new(label, note, Nav::Reload)
            } else {
                row(label, note, Action::Pause(clip.id.clone(), !paused))
            };
            r.description = j.error.clone();
            r.progress = fraction(j.bytes as i64, j.total as i64);
            rows.push(r);
        }
    }
    if let Source::Usb(v) = source {
        let mut video = v.clone();
        video.position = resume;
        rows.push(Row::new(&play, "USB export", Nav::Video(video)));
    }
    if clip.id != "tv_test_001" {
        let embedded = row(
            format!("{play} in YouTube"),
            "In-app player",
            Action::Embed(title.clone(), resume),
        );
        if matches!(source, Source::Personal | Source::Public | Source::Managed) {
            let note = "Only for public videos you have permission to access this way.";
            rows.push(
                row(
                    "Stream in player",
                    if resume > 0 {
                        format!("Resume at {} · MP4", clock(resume))
                    } else {
                        "TV player · MP4".into()
                    },
                    Action::Stream(clip.clone()),
                )
                .describe(note),
            );
            rows.push(embedded);
            if job.is_none() {
                if app.platform.media_available() {
                    rows.push(
                        row(
                            "Save to USB",
                            format!("Up to {}p", height(db)),
                            Action::Save(clip.clone()),
                        )
                        .describe(note),
                    );
                } else {
                    rows.push(Row::new(
                        "Choose USB drive",
                        "Download storage",
                        Nav::Open(Screen::Drives),
                    ));
                }
                rows.push(row(
                    "Download quality",
                    format!("Up to {}p", height(db)),
                    Action::Quality,
                ));
            }
        } else {
            rows.push(embedded);
        }
        let start = if resume >= 1000 {
            format!("From {}", clock(resume))
        } else {
            "".into()
        };
        let watched = history::lookup(db, &clip.id)?.is_some_and(|e| e.watched);
        if let Some(card) = feed::video(db, &clip.id)? {
            let v = card.video;
            if let Some(first) = rows.first_mut() {
                first.description = if first.description.is_empty() {
                    v.description
                } else {
                    first.description.clone()
                };
            }
            if valid_channel(&v.channel)
                && !v.author.is_empty()
                && (matches!(source, Source::Public)
                    || (matches!(source, Source::Usb(_)) && card.public))
            {
                let local = feed::channels(db)?
                    .iter()
                    .any(|c| c.id == v.channel && c.local);
                rows.push(row(
                    if local {
                        "Unfollow on this TV"
                    } else {
                        "Follow on this TV"
                    },
                    &v.author,
                    Action::Follow(v.channel.clone(), v.author.clone(), !local),
                ));
            }
            if (card.subscribed || card.public) && valid_channel(&v.channel) && !v.author.is_empty()
            {
                rows.push(Row::new(
                    v.author,
                    "Channel",
                    open(Page::Uploads(v.channel)),
                ));
            }
        }
        rows.push(Row::new(
            "Related videos",
            "YouTube",
            open(Page::Related(clip.id.clone())),
        ));
        rows.push(row(
            if watched {
                "Mark unwatched"
            } else {
                "Mark watched"
            },
            "Plex Offline",
            Action::Mark(title.clone(), !watched),
        ));
        if !watched && resume > 0 {
            rows.push(row(
                "Reset progress",
                "Start over",
                Action::Mark(title.clone(), false),
            ));
        }
        rows.push(row(
            "Open in YouTube app",
            if start.is_empty() {
                "Samsung · Premium"
            } else {
                &start
            },
            Action::Official(title.clone(), resume),
        ));
        rows.push(Row::new(
            "Continue on phone",
            start,
            open(Page::Phone(title.clone(), resume)),
        ));
    }
    if let Some(job) = job
        && matches!(&*job.state, "ready" | "failed" | "paused")
    {
        rows.push(Row::new("Remove download…", "", open(Page::Remove(title))));
    }
    Ok(rows)
}

fn account(db: &Db) -> Result<Vec<Row>> {
    let Some(a) = google::account(db)? else {
        return Ok(vec![
            Row::new(
                "Connect YouTube",
                "Home, subscriptions and playlists",
                open(Page::Connect(false, false)),
            )
            .describe(format!(
                "Use a Google TV OAuth client file named {} on USB. Sign in on your phone.",
                google::CONFIG_FILE
            )),
            Row::new("Open YouTube app", "Samsung · Premium", Nav::YouTube),
        ]);
    };
    let mut rows = vec![
        Row::new(
            "Subscriptions",
            &a.name,
            open(Page::Subscriptions(String::new())),
        ),
        row("Search with account", "YouTube player", Action::Search),
    ];
    if innertube::history_enabled(db, &a.channel)? {
        let shelf = innertube::status(db, Shelf::History)?;
        let status = innertube::report_status(db)?;
        let state = if status.queued > 0 {
            format!("{} pending", status.queued)
        } else if status.unconfirmed > 0 {
            format!("{} unconfirmed", status.unconfirmed)
        } else if !shelf.problem.is_empty() {
            shelf.label("History", "Unavailable")
        } else if shelf.updated > 0 {
            feed::age(shelf.updated)
        } else {
            "Check now".into()
        };
        let detail = if !status.problem.is_empty() {
            status.problem
        } else if !shelf.problem.is_empty() {
            shelf.problem
        } else if status.confirmed > 0 {
            format!(
                "Progress matched on YouTube {}",
                feed::age(status.confirmed)
            )
        } else {
            String::new()
        };
        rows.push(row("Sync YouTube history", state, Action::SyncHistory).describe(detail));
        let sharing = innertube::reporting(db, &a.channel)?;
        rows.push(Row::new(
            if sharing {
                "Stop sharing playback…"
            } else {
                "Share playback with YouTube…"
            },
            if sharing { "On" } else { "Off" },
            open(Page::ReportConsent),
        ));
        rows.push(Row::new(
            "Hide YouTube history…",
            "This TV",
            open(Page::HistoryConsent),
        ));
    } else {
        rows.push(Row::new(
            "Show YouTube history…",
            "Off",
            open(Page::HistoryConsent),
        ));
    }
    if drive::enabled(db, &a.channel)? {
        let status = db
            .kv_get(drive::STATUS)?
            .map(|s| s.parse::<i64>().map(feed::age).unwrap_or(s))
            .unwrap_or_else(|| "Waiting for connection".into());
        let label = if drive::pending(db)? {
            "Changes pending"
        } else {
            &status
        };
        rows.push(row("Sync with Android", label, Action::SyncNow).describe(&status));
        rows.push(Row::new("Turn off device sync…", "", open(Page::Devices)));
    } else {
        rows.push(Row::new("Sync with Android…", "Off", open(Page::Devices)));
    }
    if db.kv_get(history::SYNC)?.as_deref() == Some(&a.channel) {
        let n = history::pending(db, &a.channel)?.len();
        let status = db.kv_get(google::STATUS)?.unwrap_or_default();
        rows.push(
            row(
                "Sync watched playlist",
                format!("{n} pending"),
                Action::Sync,
            )
            .describe(status),
        );
        if let Some(id) = db.kv_get(history::PLAYLIST)? {
            rows.push(Row::new(
                google::NAME,
                "Private playlist",
                open(Page::Playlist(id, String::new())),
            ));
        }
        rows.push(Row::new("Turn off playlist sync…", "", open(Page::Disable)));
    } else {
        rows.push(Row::new("Sync finished videos…","Off",open(Page::Consent))
            .describe("Add finished videos to a private YouTube playlist. YouTube Watch History and resume times are separate."));
    }
    rows.push(
        Row::new(
            "Reconnect YouTube",
            &a.name,
            open(Page::Connect(a.write, a.drive)),
        )
        .describe("Renew access for this channel. Pending playlist updates are kept."),
    );
    rows.push(Row::new(
        "Disconnect YouTube…",
        &a.name,
        open(Page::Disconnect),
    ));
    Ok(rows)
}

fn video_row(db: &Db, id: &str, title: &str, channel: &str, source: Source) -> Result<Option<Row>> {
    if !valid_id(id) {
        return Ok(None);
    }
    let title = title.chars().take(160).collect::<String>();
    let resume = position(db, id)?;
    let note = if resume.is_empty() {
        channel.to_owned()
    } else {
        format!("{resume}   ·   {channel}")
    };
    let clip = Clip {
        id: id.into(),
        title: title.clone(),
    };
    Ok(Some(Row::new(
        title,
        note,
        open(Page::Detail(clip, source)),
    )))
}

fn response_rows(db: &Db, page: &Page, data: Value) -> Result<Vec<Row>> {
    let items = data["items"]
        .as_array()
        .context("Invalid YouTube response")?;
    let mut rows = vec![];
    for item in items {
        let snippet = &item["snippet"];
        let Some(title) = snippet["title"].as_str() else {
            continue;
        };
        if matches!(page, Page::Subscriptions(_)) {
            if let Some(id) = snippet["resourceId"]["channelId"].as_str() {
                rows.push(Row::new(title, "Channel", open(Page::Channel(id.into()))));
            }
        } else {
            let id = item["id"]["videoId"]
                .as_str()
                .or_else(|| snippet["resourceId"]["videoId"].as_str());
            let channel = snippet["videoOwnerChannelTitle"]
                .as_str()
                .or_else(|| snippet["channelTitle"].as_str())
                .unwrap_or("");
            if let Some(id) = id
                && let Some(r) = video_row(db, id, title, channel, Source::Online)?
            {
                rows.push(r);
            }
        }
    }
    if let Some(token) = data["nextPageToken"].as_str().filter(|t| !t.is_empty()) {
        let next = match page {
            Page::Search(q, _) => Page::Search(q.clone(), token.into()),
            Page::Subscriptions(_) => Page::Subscriptions(token.into()),
            Page::Playlist(id, _) => Page::Playlist(id.clone(), token.into()),
            _ => bail!("Invalid YouTube page"),
        };
        rows.push(Row::new("Next page", "", open(next)));
    }
    Ok(rows)
}

async fn playlist(service: &Service, id: &str, token: &str) -> Result<Vec<Row>> {
    let mut params = vec![
        ("part", "snippet"),
        ("playlistId", id),
        ("maxResults", "30"),
    ];
    if !token.is_empty() {
        params.push(("pageToken", token));
    }
    let data = service.google.get("playlistItems", &params).await?;
    response_rows(
        &service.app.db,
        &Page::Playlist(id.into(), token.into()),
        data,
    )
}

fn history_rows(db: &Db, drives: &[Drive], unfinished: bool) -> Result<Vec<Row>> {
    let mut rows = vec![];
    let usb = videos::list(db, drives)?;
    for e in history::recent(db)? {
        if unfinished && (e.watched || e.position <= 0) {
            continue;
        }
        let note = if e.seen > 0 {
            format!("Viewed on YouTube · {}", feed::age(e.seen))
        } else if e.watched {
            "Watched".to_string()
        } else if e.remote && e.position == 0 {
            "Viewed on YouTube".into()
        } else {
            format!("Resume {}", clock(e.position))
        };
        let source = usb
            .iter()
            .find(|v| v.id == e.clip.id)
            .cloned()
            .map(Source::Usb)
            .unwrap_or(if e.native {
                Source::Personal
            } else if e.remote {
                Source::Public
            } else {
                Source::History
            });
        let mut r = Row::new(
            e.clip.title.clone(),
            note,
            open(Page::Detail(e.clip, source)),
        );
        r.progress = fraction(e.position, e.duration);
        rows.push(r);
    }
    if rows.is_empty() {
        rows.push(Row::new(
            "Back",
            if unfinished {
                "No videos in progress"
            } else {
                "No watch history"
            },
            Nav::Back,
        ));
    }
    if !unfinished {
        rows.push(Row::new("Clear history…", "This TV", open(Page::Clear)));
    }
    Ok(rows)
}

pub async fn load(service: &Service, page: &Page, drives: &[Drive]) -> Result<Vec<Row>> {
    let db = &service.app.db;
    let mut rows = vec![];
    match page {
        Page::Feed(View::Continue) | Page::Feed(View::History) => {
            rows = history_rows(db, drives, !matches!(page, Page::Feed(View::History)))?;
        }
        Page::Feed(_) | Page::Uploads(_) | Page::Library(_) => {
            let cards = match page {
                Page::Feed(view) => feed::list(db, *view)?,
                Page::Uploads(channel) => feed::channel(db, channel)?,
                Page::Library(shelf) => innertube::list(db, *shelf)?,
                _ => unreachable!(),
            };
            let exports: std::collections::HashMap<_, _> = videos::list(db, drives)?
                .into_iter()
                .map(|v| (v.id.clone(), v))
                .collect();
            let saved: std::collections::HashSet<_> = queue::list(db)?
                .into_iter()
                .filter(|j| j.ready())
                .map(|j| j.clip.id)
                .collect();
            for card in cards {
                let mut meta = vec![];
                let export = exports.get(&card.video.id);
                if export.is_some() || saved.contains(&card.video.id) {
                    meta.push("USB".into());
                }
                if card.watched {
                    meta.push("Watched".into());
                } else if card.seen > 0 {
                    meta.push("Viewed on YouTube".into());
                } else if card.position > 0 {
                    meta.push(format!("Resume {}", clock(card.position)));
                }
                if !card.video.author.is_empty() {
                    meta.push(card.video.author.clone());
                }
                if card.video.published > 0 {
                    meta.push(feed::age(card.video.published));
                }
                if card.duration > 0 && card.position == 0 && !card.watched {
                    meta.push(clock(card.duration));
                }
                let source = if let Some(video) = export {
                    Source::Usb(video.clone())
                } else if card.public {
                    Source::Public
                } else {
                    Source::Online
                };
                let mut r = Row::new(
                    card.video.title.clone(),
                    meta.join("  ·  "),
                    open(Page::Detail(card.clip(), source)),
                );
                r.progress = fraction(card.position, card.duration);
                r.description = if matches!(page, Page::Feed(View::Recommended)) {
                    card.reason
                } else {
                    card.video.description
                };
                rows.push(r);
            }
            if let Page::Library(shelf) = page {
                let status = innertube::status(db, *shelf)?;
                let label = if !status.problem.is_empty() {
                    status.problem
                } else if status.updated == 0 {
                    "Check YouTube".into()
                } else if rows.is_empty() {
                    "No videos".into()
                } else {
                    feed::age(status.updated)
                };
                rows.push(row("Refresh", label, Action::RefreshShelf(*shelf)));
                return Ok(rows);
            }
            if rows.is_empty() {
                rows.push(row(
                    "Find videos",
                    "Search and follow a channel",
                    Action::PublicSearch,
                ));
                if matches!(page, Page::Feed(_)) {
                    rows.push(Row::new(
                        "Import subscriptions…",
                        "Google Takeout · USB",
                        open(Page::Import),
                    ));
                }
                if google::account(db)?.is_none() {
                    rows.push(Row::new(
                        "Connect YouTube",
                        "Import subscriptions",
                        open(Page::Account),
                    ));
                }
            }
            if let Page::Uploads(id) = page
                && let Some(c) = feed::channels(db)?
                    .into_iter()
                    .find(|c| c.local && c.id == *id)
            {
                rows.push(row(
                    "Unfollow on this TV",
                    c.name.clone(),
                    Action::Follow(c.id, c.name, false),
                ));
            }
            if let Page::Uploads(id) = page {
                rows.push(row(
                    "Refresh channel",
                    "Latest uploads",
                    Action::RefreshChannel(id.clone()),
                ));
            } else {
                rows.push(row(
                    "Refresh videos",
                    db.kv_get("yt.tv.feed.status")?.unwrap_or_default(),
                    Action::RefreshFeed,
                ));
            }
        }
        Page::ImportHistory => {
            let path = takeout_file(drives, "watch-history.json", takeout::MAX_BYTES)?;
            let activity = tokio::task::spawn_blocking(move || {
                takeout::Activity::read(std::fs::File::open(path)?)
            })
            .await??;
            rows.push(Row::new("Cancel", "", Nav::Back));
            rows.push(row("Import views on this TV",format!("{} videos",activity.count()),
                Action::ImportHistory(Arc::new(activity)))
                .describe("Use these views for local history and recommendations. Existing resume times stay unchanged. These views stay on this TV."));
        }
        Page::Import => {
            use std::io::Read;
            let path = takeout_file(drives, "subscriptions.csv", 2 * 1024 * 1024)?;
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take(2 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)?;
            let channels = feed::takeout(&bytes)?;
            rows.push(Row::new("Cancel", "", Nav::Back));
            rows.push(row("Import on this TV",format!("{} channels",channels.len()),Action::Import(channels.into()))
                .describe("Add missing channels to local subscriptions. Your YouTube account stays unchanged."));
        }
        Page::Channels => {
            for c in feed::channels(db)? {
                rows.push(Row::new(
                    c.name,
                    if c.local { "This TV" } else { "YouTube" },
                    open(Page::Uploads(c.id)),
                ));
            }
            rows.push(row(
                "Find videos",
                "Search and follow a channel",
                Action::PublicSearch,
            ));
        }
        Page::Devices => {
            let a = google::account(db)?.context("Connect YouTube")?;
            let on = drive::enabled(db, &a.channel)?;
            if on {
                rows.push(Row::new("Keep syncing", &a.name, Nav::Back));
                rows.push(
                    row(
                        "Turn off device sync",
                        "Discard pending changes",
                        Action::DeviceSync(false),
                    )
                    .describe("Existing progress stays in Drive. Other devices are unaffected."),
                );
            } else {
                rows.push(Row::new("Keep sync off", &a.name, Nav::Back));
                if a.drive {
                    rows.push(row("Enable device sync","Private Drive app data",Action::DeviceSync(true))
                        .describe("Share new Plex Offline plays, video titles, positions and completions with your Android devices. YouTube Watch History is separate."));
                } else {
                    rows.push(Row::new("Allow Drive app data",&a.name,open(Page::Connect(a.write,true)))
                        .describe("Grant access to Plex Offline’s private folder, then confirm device sync."));
                }
            }
        }
        Page::Search(q, token) => {
            let mut args = vec![
                ("part", "snippet"),
                ("q", q.as_str()),
                ("type", "video"),
                ("maxResults", "24"),
            ];
            if !token.is_empty() {
                args.push(("pageToken", token));
            }
            let data = service.google.get("search", &args).await?;
            rows = response_rows(db, page, data)?;
        }
        Page::PublicSearch(_) | Page::Related(_) => {
            let hits = match page {
                Page::Related(id) => service.google.inner().related(id).await?,
                Page::PublicSearch(q) => match service.google.inner().search(q).await {
                    Ok(v) => v,
                    Err(_) => media::public_search(&service.runtime, q).await?,
                },
                _ => unreachable!(),
            };
            feed::remember_search(db, &hits)?;
            for hit in hits {
                if let Some(r) = video_row(db, &hit.id, &hit.title, &hit.author, Source::Public)? {
                    rows.push(r);
                }
            }
        }
        Page::Subscriptions(token) => {
            let mut args = vec![
                ("part", "snippet"),
                ("mine", "true"),
                ("order", "alphabetical"),
                ("maxResults", "50"),
            ];
            if !token.is_empty() {
                args.push(("pageToken", token));
            }
            let data = service.google.get("subscriptions", &args).await?;
            rows = response_rows(db, page, data)?;
        }
        Page::Channel(id) => {
            let data = service
                .google
                .get("channels", &[("part", "contentDetails"), ("id", id)])
                .await?;
            let uploads = data["items"][0]["contentDetails"]["relatedPlaylists"]["uploads"]
                .as_str()
                .context("No uploads found")?;
            rows = playlist(service, uploads, "").await?;
        }
        Page::Playlist(id, token) => rows = playlist(service, id, token).await?,
        Page::Detail(clip, source) => rows = detail(&service.app, clip, source)?,
        Page::Account => rows = account(db)?,
        Page::Saved => {
            rows = downloads(db, true)?;
            for video in videos::list(db, drives)? {
                let note = if video.position > 0 {
                    format!("Resume {}   ·   USB", clock(video.position))
                } else {
                    format!("USB   ·   {}", size(video.size))
                };
                let clip = Clip {
                    id: video.id.clone(),
                    title: video.title.clone(),
                };
                rows.push(Row::new(
                    video.title.clone(),
                    note,
                    open(Page::Detail(clip, Source::Usb(video))),
                ));
            }
            rows.push(Row::new(
                "Refresh USB videos",
                if rows.is_empty() {
                    "No videos found"
                } else {
                    ""
                },
                Nav::Reload,
            ));
        }
        Page::History => rows = history_rows(db, drives, false)?,
        Page::HistoryConsent => {
            let a = google::account(db)?.context("Connect YouTube")?;
            if innertube::history_enabled(db, &a.channel)? {
                rows.push(Row::new("Keep history visible", &a.name, Nav::Back));
                rows.push(row("Hide YouTube history","Stop sharing and discard pending updates",Action::ShowHistory(false))
                    .describe("Remove YouTube history from this TV. Local bookmarks and your Google account stay unchanged."));
            } else {
                rows.push(Row::new("Keep history off", &a.name, Nav::Back));
                rows.push(row("Show YouTube history",&a.name,Action::ShowHistory(true))
                    .describe("Keep recent views and available resume points on this TV for offline use. Sharing playback is a separate setting."));
            }
        }
        Page::ReportConsent => {
            let a = google::account(db)?.context("Connect YouTube")?;
            if innertube::reporting(db, &a.channel)? {
                rows.push(Row::new("Keep sharing", &a.name, Nav::Back));
                rows.push(
                    row(
                        "Stop sharing playback",
                        "Discard pending reports",
                        Action::ShareProgress(false),
                    )
                    .describe("YouTube history on your account stays unchanged."),
                );
            } else {
                rows.push(Row::new("Keep sharing off", &a.name, Nav::Back));
                if !innertube::history_enabled(db, &a.channel)? {
                    rows.push(Row::new(
                        "Show YouTube history…",
                        &a.name,
                        open(Page::HistoryConsent),
                    ));
                } else if a.write {
                    rows.push(row("Share future playback",&a.name,Action::ShareProgress(true))
                        .describe("Send viewing progress from the TV player to YouTube, including after reconnecting. This may change your history and recommendations. YouTube may decline reports."));
                } else {
                    rows.push(
                        Row::new(
                            "Allow YouTube management",
                            &a.name,
                            open(Page::Connect(true, a.drive)),
                        )
                        .describe(
                            "Grant access on your phone, then confirm playback sharing on this TV.",
                        ),
                    );
                }
            }
        }
        Page::Connect(..) | Page::Phone(..) => rows.push(Row::new("Back", "", Nav::Back)),
        Page::Consent => {
            let a = google::account(db)?.context("Connect your account")?;
            rows.push(Row::new("Keep sync off", &a.name, Nav::Back));
            if a.write {
                rows.push(row("Enable automatic sync",google::NAME,Action::Enable)
                    .describe("Create or reuse a private playlist and add each video you finish on this TV, including after reconnecting. This does not change Watch History."));
            } else {
                rows.push(Row::new("Allow playlist access",&a.name,open(Page::Connect(true,a.drive)))
                    .describe("Google requires permission to manage YouTube for playlist updates. Confirm automatic sync separately after sign-in."));
            }
        }
        Page::Disable => {
            rows.push(Row::new("Keep syncing", "", Nav::Back));
            rows.push(
                row("Turn off sync", "Discard pending updates", Action::Disable)
                    .describe("Existing entries stay in the private playlist."),
            );
        }
        Page::Disconnect => {
            rows.push(Row::new("Stay connected", "", Nav::Back));
            rows.push(
                row(
                    "Disconnect YouTube",
                    "Stop sync and forget this account",
                    Action::Disconnect,
                )
                .describe("Local videos, TV history and the playlist on YouTube are kept."),
            );
        }
        Page::Clear => {
            rows.push(Row::new("Keep history", "", Nav::Back));
            rows.push(
                row(
                    "Clear history on this TV",
                    "Discard pending updates",
                    Action::Clear,
                )
                .describe("Removes local views and searches. Turns off device sync and YouTube history sharing. Drive files, YouTube and Plex history stay unchanged."),
            );
        }
        Page::Remove(clip) => {
            rows.push(Row::new("Keep download", &clip.title, Nav::Back));
            rows.push(row(
                "Remove from USB",
                &clip.title,
                Action::Remove(clip.id.clone()),
            ));
        }
    }
    if rows.is_empty() {
        rows.push(Row::new("Back", "No videos found", Nav::Back));
    }
    Ok(rows)
}

fn takeout_file(drives: &[Drive], name: &str, limit: u64) -> Result<std::path::PathBuf> {
    let path = drives
        .iter()
        .map(|d| d.root.join(name))
        .find(|p| {
            p.symlink_metadata().is_ok_and(|m| m.is_file())
                && p.canonicalize().is_ok_and(|actual| &actual == p)
        })
        .with_context(|| format!("Put {name} on USB and try again"))?;
    if path.metadata()?.len() > limit {
        bail!("{name} exceeds {} MiB", limit / (1024 * 1024));
    }
    Ok(path)
}

pub async fn perform(service: &Arc<Service>, action: Action) -> Result<Outcome> {
    use Outcome::{Refresh, YouTubeBack, YouTubeRoot};
    let app = &service.app;
    let db = &app.db;
    Ok(match action {
        Action::ImportHistory(activity) => {
            activity.import(db)?;
            YouTubeBack("YouTube views imported")
        }
        Action::Import(channels) => {
            feed::import(db, &channels)?;
            service.request_feed();
            YouTubeBack("Subscriptions imported")
        }
        Action::Mark(clip, watched) => {
            history::mark(db, &clip, watched)?;
            service.request_sync();
            Refresh(if watched {
                "Marked watched"
            } else {
                "Progress reset"
            })
        }
        Action::Follow(id, name, follow) => {
            feed::follow(db, &id, &name, follow)?;
            service.request_feed();
            Refresh(if follow {
                "Following on this TV"
            } else {
                "Unfollowed on this TV"
            })
        }
        Action::RefreshFeed => {
            db.kv_set("yt.tv.feed.status", "Refreshing…")?;
            service.force_refresh();
            Refresh("Refreshing videos")
        }
        Action::RefreshShelf(shelf) => {
            service.google.refresh_shelf(shelf, true).await?;
            Refresh("Videos updated")
        }
        Action::RefreshChannel(id) => {
            service
                .google
                .inner()
                .refresh_channel(db, &id, true)
                .await?;
            Refresh("Channel updated")
        }
        Action::ShowHistory(on) => {
            service.google.set_history(on).await?;
            if on {
                service.request_feed();
            }
            YouTubeBack(if on {
                "YouTube history enabled"
            } else {
                "YouTube history hidden"
            })
        }
        Action::ShareProgress(on) => {
            service.google.set_reporting(on).await?;
            YouTubeBack(if on {
                "Sharing future playback"
            } else {
                "Playback sharing off"
            })
        }
        Action::SyncHistory => {
            let r = service.google.sync_history(true).await?;
            if !r.problem.is_empty() {
                bail!("{}", r.problem)
            }
            Refresh(if r.queued > 0 {
                "Playback pending"
            } else if r.unconfirmed > 0 {
                "Waiting for YouTube to confirm progress"
            } else {
                "YouTube history checked"
            })
        }
        Action::DeviceSync(on) => {
            service.google.set_device_sync(on).await?;
            if on {
                service.request_sync();
            }
            YouTubeBack(if on {
                "Device sync enabled"
            } else {
                "Device sync off"
            })
        }
        Action::SyncNow => {
            service.google.devices().await?;
            Refresh("Watch progress synced")
        }
        Action::Check => {
            tokio::time::timeout(
                std::time::Duration::from_secs(90),
                media::check(&service.runtime),
            )
            .await
            .context("Video runtime test timed out")??;
            Refresh("Video runtime OK · yt-dlp, QuickJS, TLS and FFmpeg")
        }
        Action::Stream(clip) => {
            let start = history::lookup(db, &clip.id)?.map_or(0, |e| e.position);
            if let Ok(stream) = service.google.inner().stream(&clip.id, height(db)).await
                && let Ok(ready) =
                    media::serve(app.clone(), service.http.clone(), stream.into(), start).await
            {
                return Ok(Outcome::Stream(ready));
            }
            let video = media::resolve(&service.runtime, &clip.id, height(db), false).await?;
            Outcome::Stream(media::serve(app.clone(), service.http.clone(), video, start).await?)
        }
        Action::Save(clip) => {
            queue::enqueue(app, &clip, height(db))?;
            Refresh("Added to downloads")
        }
        Action::Play(id) => {
            let j = queue::list(db)?
                .into_iter()
                .find(|j| j.clip.id == id)
                .context("Video unavailable")?;
            Outcome::Video(j.video(db, &storage::drives()?)?)
        }
        Action::Pause(id, paused) => {
            queue::pause(db, &id, paused)?;
            Refresh(if paused { "Pausing" } else { "Queued" })
        }
        Action::Remove(id) => {
            let j = queue::list(db)?
                .into_iter()
                .find(|j| j.clip.id == id)
                .context("Video unavailable")?;
            j.remove(db, &storage::drives()?)?;
            Outcome::Removed
        }
        Action::Quality => {
            db.kv_set(
                "yt.height",
                match height(db) {
                    360 => "720",
                    720 => "1080",
                    _ => "360",
                },
            )?;
            Refresh("")
        }
        Action::Enable => {
            service.google.enable().await?;
            YouTubeBack("Private playlist sync enabled")
        }
        Action::Disable => {
            service.google.disable().await?;
            YouTubeBack("Playlist sync off")
        }
        Action::Sync => {
            service.google.sync().await?;
            Refresh("Playlist sync checked")
        }
        Action::Disconnect => {
            if service.google.disconnect().await? {
                YouTubeRoot("YouTube disconnected")
            } else {
                YouTubeRoot("Signed out locally. Revoke access in your Google account.")
            }
        }
        Action::Clear => {
            service.google.clear_history().await?;
            YouTubeRoot("TV history cleared")
        }
        _ => bail!("Unavailable video action"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn history_import_previews_the_file_and_never_queues_a_view() -> Result<()> {
        let (app, _, root) = crate::tests::fixture()?;
        let service = Service::new(app.clone(), root.path().into())?;
        let usb = [Drive {
            root: root.path().into(),
            free: None,
            writable: false,
        }];
        let path = root.path().join("watch-history.json");
        std::fs::write(
            &path,
            r#"[{"title":"Watched Demonstration","titleUrl":"https://www.youtube.com/watch?v=v12345678_A","time":"2025-01-02T10:20:00Z"}]"#,
        )?;
        let rows = load(&service, &Page::ImportHistory, &usb).await?;
        assert_eq!(rows[0].title, "Cancel");
        assert!(history::recent(&app.db)?.is_empty());
        let Nav::Tube(action @ Action::ImportHistory(_)) = rows[1].action.clone() else {
            panic!("Missing confirmation")
        };
        std::fs::write(path, "file changed after preview")?;
        perform(&service, action).await?;
        let history = load(&service, &Page::History, &usb).await?;
        assert!(history[0].note.starts_with("Viewed on YouTube"));
        assert_eq!(history[0].title, "Demonstration");
        assert!(matches!(
            history[0].action,
            Nav::Open(Screen::Tube(Page::Detail(_, Source::History)))
        ));
        assert!(matches!(
            load(&service, &Page::Feed(View::Continue), &usb).await?[0].action,
            Nav::Back
        ));
        assert!(!drive::pending(&app.db)?);
        let dir = root.path().join(videos::FOLDER);
        std::fs::create_dir(&dir)?;
        std::fs::write(dir.join("Demo [v12345678_A].mp4"), "video")?;
        app.db.kv_set("usb-video.v12345678_A.5", "9200")?;
        let saved = load(&service, &Page::Saved, &usb).await?;
        let Nav::Open(Screen::Tube(Page::Detail(clip, src))) = &saved[0].action else {
            panic!("Missing USB video");
        };
        assert!(matches!(play(&app, clip, src)?, Nav::Video(v) if v.position == 9200));
        assert!(matches!(&detail(&app, clip, src)?[0].action, Nav::Video(v) if v.position == 9200));
        history::mark(&app.db, clip, false)?;
        assert!(matches!(play(&app, clip, src)?, Nav::Video(v) if v.position == 0));
        Ok(())
    }

    #[tokio::test]
    async fn takeout_feed_quick_play_and_usb_progress() -> Result<()> {
        let (app, _, root) = crate::tests::fixture()?;
        let service = Service::new(app.clone(), root.path().into())?;
        let db = &app.db;
        let usb = [Drive {
            root: root.path().into(),
            writable: false,
            free: None,
        }];
        let id = "UC1111111111111111111111";
        let clip = Clip::from_id("v12345678_A")?;
        assert!(load(&service, &Page::Import, &usb).await.is_err());
        std::fs::write(
            root.path().join("subscriptions.csv"),
            format!("Channel ID,URL,Name\n{id},ignored,Workshop\n"),
        )?;
        let rows = load(&service, &Page::Import, &usb).await?;
        assert!(feed::channels(db)?.is_empty());
        assert!(matches!(rows[0].action, Nav::Back));
        let Nav::Tube(action @ Action::Import(_)) = rows[1].action.clone() else {
            panic!("Missing import confirmation")
        };
        perform(&service, action).await?;
        assert_eq!(feed::channels(db)?.len(), 1);
        assert!(matches!(
            load(&service, &Page::Channels, &usb).await?[0].action,
            Nav::Open(Screen::Tube(Page::Uploads(_)))
        ));
        feed::remember_search(
            db,
            &[feed::Video {
                id: clip.id.clone(),
                title: "Cutting timber".into(),
                channel: id.into(),
                author: "Workshop".into(),
                published: 0,
                description: String::new(),
            }],
        )?;
        let page = Page::Feed(View::Recommended);
        let rows = load(&service, &page, &usb).await?;
        assert!(matches!(
            &rows[0].action,
            Nav::Open(Screen::Tube(Page::Detail(_, Source::Public)))
        ));
        assert!(matches!(
            play(&app, &clip, &Source::Public)?,
            Nav::Tube(Action::Stream(_))
        ));
        history::embedded(db, &clip, 12300, 30000, false)?;
        assert!(matches!(
            play(&app, &clip, &Source::Online)?,
            Nav::Tube(Action::Embed(_, 12300))
        ));
        let resume = Page::Feed(View::Continue);
        let rows = load(&service, &resume, &usb).await?;
        assert!(rows[0].note.contains("0:12"));
        assert!(matches!(
            rows[0].action,
            Nav::Open(Screen::Tube(Page::Detail(_, Source::History)))
        ));
        let dir = root.path().join(videos::FOLDER);
        std::fs::create_dir(&dir)?;
        std::fs::write(dir.join("Demo [v12345678_A].mp4"), "fixture")?;
        let rows = load(&service, &Page::Uploads(id.into()), &usb).await?;
        let Nav::Open(Screen::Tube(Page::Detail(c, source))) = &rows[0].action else {
            panic!("Missing video")
        };
        assert!(matches!(play(&app,c,source)?,Nav::Video(v) if v.position==12300));
        perform(&service, Action::Mark(clip.clone(), true)).await?;
        assert!(matches!(
            load(&service, &resume, &usb).await?[0].action,
            Nav::Back
        ));
        assert_eq!(
            load(&service, &Page::History, &usb).await?[0].note,
            "Watched"
        );
        perform(&service, Action::Mark(clip, false)).await?;
        assert!(matches!(
            load(&service, &page, &usb).await?[0].action,
            Nav::Open(Screen::Tube(Page::Detail(_, Source::Usb(_))))
        ));
        perform(&service, Action::RefreshFeed).await?;
        assert!(
            service
                .force_feed
                .load(std::sync::atomic::Ordering::Acquire)
        );
        Ok(())
    }

    #[tokio::test]
    async fn personal_media_and_google_results_use_separate_actions() -> Result<()> {
        let (app, mounted, _root) = crate::tests::fixture()?;
        mounted.store(true, std::sync::atomic::Ordering::Release);
        let clip = Clip::from_id("v12345678_A")?;
        history::record(&app.db, &clip, 40000, 100000, false)?;
        let rows = detail(&app, &clip, &Source::Personal)?;
        assert!(
            rows.iter()
                .any(|r| matches!(r.action, Nav::Tube(Action::Save(_))))
        );
        assert!(
            rows.iter()
                .any(|r| matches!(r.action, Nav::Tube(Action::Stream(_))))
        );
        let rows = detail(&app, &clip, &Source::Online)?;
        assert!(
            rows.iter()
                .any(|r| matches!(r.action, Nav::Tube(Action::Embed(_, 40000))))
        );
        assert!(
            rows.iter()
                .any(|r| matches!(r.action, Nav::Tube(Action::Official(_, 40000))))
        );
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r.action, Nav::Tube(Action::Save(_) | Action::Stream(_))))
        );
        let json = serde_json::json!({"items":[{"snippet":{"title":"Test","resourceId":{"videoId":clip.id}}}],"nextPageToken":"more"});
        let rows = response_rows(
            &app.db,
            &Page::Playlist("PL-test".into(), String::new()),
            json,
        )?;
        assert!(matches!(
            &rows[0].action,
            Nav::Open(Screen::Tube(Page::Detail(_, Source::Online)))
        ));
        assert!(
            matches!(&rows[1].action,Nav::Open(Screen::Tube(Page::Playlist(_,token))) if token=="more")
        );
        assert_eq!(position(&app.db, &clip.id)?, "Resume 0:40");
        let service = Service::new(app.clone(), _root.path().into())?;
        let rows = load(&service, &Page::History, &[]).await?;
        assert!(matches!(
            rows[0].action,
            Nav::Open(Screen::Tube(Page::Detail(_, Source::Personal)))
        ));
        let other = Clip::from_id("v12345678_B")?;
        history::embedded(&app.db, &other, 10000, 100000, false)?;
        let rows = load(&service, &Page::History, &[]).await?;
        assert!(matches!(
            rows[0].action,
            Nav::Open(Screen::Tube(Page::Detail(_, Source::History)))
        ));
        Ok(())
    }
}
