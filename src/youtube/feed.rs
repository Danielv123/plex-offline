//! A chronological inbox of uploads and a separate, locally ranked feed.
//! Subscription membership comes from Google or a local follow. Public Atom
//! feeds cost no Data API quota and never receive OAuth tokens.
use super::{bounded, history, now, valid_channel, valid_id, Api, Clip};
use crate::db::Db;
use anyhow::{ensure, Context, Result};
use futures::{stream, StreamExt};
use roxmltree::Node;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub(super) const OWNER: &str = "yt.feed.owner";
const NAME: &str = "yt.feed.name";
const MEMBERS: &str = "yt.feed.members";
const CHART: &str = "yt.feed.chart";
const HOUR: i64 = 3_600_000;
const RETRY: i64 = 5 * 60_000;
const EXPIRY: i64 = 30 * 24 * HOUR;
const BATCH: usize = 36;

pub fn init(db: &Db) -> Result<()> {
    db.with(|c| {
        c.execute_batch(
            "
    CREATE TABLE IF NOT EXISTS yt_channels(
        owner TEXT NOT NULL, id TEXT NOT NULL, name TEXT NOT NULL,
        checked INTEGER NOT NULL DEFAULT 0, attempted INTEGER NOT NULL DEFAULT 0,
        etag TEXT NOT NULL DEFAULT '', PRIMARY KEY(owner,id));
    CREATE TABLE IF NOT EXISTS yt_catalog(
        owner TEXT NOT NULL, id TEXT NOT NULL, title TEXT NOT NULL, channel TEXT NOT NULL,
        author TEXT NOT NULL, published INTEGER NOT NULL, description TEXT NOT NULL,
        origin TEXT NOT NULL, fetched INTEGER NOT NULL, PRIMARY KEY(owner,id,origin));
    CREATE INDEX IF NOT EXISTS yt_channel_videos ON yt_catalog(owner,channel,origin);
    CREATE INDEX IF NOT EXISTS yt_publication ON yt_catalog(published DESC);
    ",
        )
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub local: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub author: String,
    #[serde(default)]
    pub published: i64,
    #[serde(default)]
    pub description: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Card {
    #[serde(flatten)]
    pub video: Video,
    pub public: bool,
    pub subscribed: bool,
    pub position: i64,
    pub duration: i64,
    pub watched: bool,
    pub seen: i64,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    Subscriptions,
    Recommended,
    Continue,
    History,
}

#[derive(Default, Serialize)]
pub struct Refresh {
    pub updated: usize,
    pub failed: usize,
    pub remaining: usize,
    pub account_error: bool,
    pub youtube_updated: bool,
}

pub fn account(db: &Db) -> Result<Option<(String, String)>> {
    let account = db.with(|c| {
        c.query_row(
            "SELECT value, COALESCE((SELECT value FROM kv WHERE key=?2),'') FROM kv WHERE key=?1",
            params![OWNER, NAME],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
    })?;
    Ok(account.filter(|(id, _)| valid_channel(id)))
}

pub fn connect(db: &Db, id: &str, name: &str) -> Result<()> {
    ensure!(valid_channel(id), "Invalid YouTube channel");
    let connected = db.with(|c| {
        let tx = c.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO kv(key,value) VALUES(?1,?2)",
            params![OWNER, id],
        )?;
        let updated = tx.execute(
            "INSERT OR REPLACE INTO kv(key,value) SELECT ?1,?2
             WHERE EXISTS(SELECT 1 FROM kv WHERE key=?3 AND value=?4)",
            params![NAME, name, OWNER, id],
        )?;
        tx.commit()?;
        Ok(updated > 0)
    })?;
    ensure!(connected, "Disconnect the previous account first");
    Ok(())
}

pub fn disconnect(db: &Db) -> Result<()> {
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        super::innertube::disconnect(&tx)?;
        tx.execute("DELETE FROM yt_channels WHERE owner<>''", [])?;
        tx.execute("DELETE FROM yt_catalog WHERE owner<>''", [])?;
        tx.execute("DELETE FROM yt_thumbnails", [])?;
        tx.execute("DELETE FROM kv WHERE key LIKE 'yt.feed.%'", [])?;
        tx.commit()
    })
}

pub fn channels(db: &Db) -> Result<Vec<Channel>> {
    db.with(|c| {
        let mut q = c.prepare(
            "SELECT id,name,owner='' FROM yt_channels ch
            WHERE owner='' OR (owner=(SELECT value FROM kv WHERE key=?1) AND
            NOT EXISTS(SELECT 1 FROM yt_channels local WHERE local.owner='' AND local.id=ch.id) AND
            (SELECT CAST(value AS INTEGER) FROM kv WHERE key=?2)>?3)
            ORDER BY name COLLATE NOCASE,owner",
        )?;
        let rows = q.query_map(params![OWNER, MEMBERS, now() - EXPIRY], |r| {
            Ok(Channel {
                id: r.get(0)?,
                name: r.get(1)?,
                local: r.get(2)?,
            })
        })?;
        rows.collect()
    })
}

fn label(s: &str, max: usize) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// Google Takeout exports channel ID, URL, title in that order. The header
/// may be localized. URLs from the file are never requested.
pub fn takeout(bytes: &[u8]) -> Result<Vec<Channel>> {
    ensure!(
        bytes.len() <= 2 * 1024 * 1024,
        "Choose a subscriptions CSV under 2 MiB"
    );
    let mut csv = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(bytes);
    let mut channels = Vec::new();
    let mut seen = HashSet::new();
    for item in csv.records() {
        let item = item.context("Invalid subscriptions CSV")?;
        let id = item.get(0).unwrap_or_default();
        if !valid_channel(id) || !seen.insert(id.to_owned()) {
            continue;
        }
        let name = label(item.get(2).unwrap_or_default(), 100);
        channels.push(Channel {
            id: id.into(),
            name: if name.is_empty() { id.into() } else { name },
            local: true,
        });
        ensure!(channels.len() <= 5000, "Import at most 5,000 channels");
    }
    ensure!(!channels.is_empty(), "No YouTube channels in this CSV");
    Ok(channels)
}

pub fn import(db: &Db, channels: &[Channel]) -> Result<usize> {
    ensure!(
        channels.iter().all(|c| c.local && valid_channel(&c.id)),
        "Invalid channel"
    );
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        let mut added = 0;
        for channel in channels {
            added += tx.execute(
                "INSERT OR IGNORE INTO yt_channels(owner,id,name) VALUES('',?1,?2)",
                params![channel.id, channel.name],
            )?;
        }
        tx.commit()?;
        Ok(added)
    })
}

pub fn follow(db: &Db, id: &str, name: &str, on: bool) -> Result<()> {
    ensure!(valid_channel(id), "Invalid channel ID");
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        if on {
            tx.execute(
                "INSERT OR IGNORE INTO yt_channels(owner,id,name) VALUES('',?1,?2)",
                params![id, label(name, 100)],
            )?;
        } else {
            tx.execute("DELETE FROM yt_channels WHERE owner='' AND id=?1", [id])?;
            tx.execute(
                "DELETE FROM yt_catalog WHERE owner='' AND channel=?1 AND origin='upload'",
                [id],
            )?;
        }
        tx.commit()
    })
}

fn store(
    c: &Connection,
    owner: &str,
    origin: &str,
    videos: &[Video],
    fetched: i64,
) -> rusqlite::Result<()> {
    let mut stmt=c.prepare("INSERT OR REPLACE INTO yt_catalog(owner,id,title,channel,author,published,description,origin,fetched)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")?;
    for v in videos {
        if valid_id(&v.id) && !v.title.trim().is_empty() && valid_channel(&v.channel) {
            stmt.execute(params![
                owner,
                v.id,
                label(&v.title, 200),
                v.channel,
                label(&v.author, 100),
                v.published,
                label(&v.description, 320),
                origin,
                fetched
            ])?;
        }
    }
    Ok(())
}

/// Keep a small offline pool from explicit public searches and related videos.
pub fn remember_search(db: &Db, videos: &[Video]) -> Result<()> {
    ensure!(videos.len() <= 50, "Too many results");
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        store(&tx, "", "search", videos, now())?;
        tx.execute(
            "DELETE FROM yt_catalog WHERE origin='search' AND rowid NOT IN
            (SELECT rowid FROM yt_catalog WHERE origin='search' ORDER BY rowid DESC LIMIT 200)",
            [],
        )?;
        tx.commit()
    })
}

fn due(db: &Db, key: &str, age: i64) -> Result<bool> {
    let t = db.kv_get(key)?.and_then(|s| s.parse().ok()).unwrap_or(0);
    Ok(!(0..age).contains(&(now() - t)))
}

impl super::innertube::InnerTube {
    /// On-demand public channel browsing works independently of subscription
    /// membership. A failed request leaves the last offline list in place.
    pub async fn refresh_channel(&self, db: &Db, id: &str, force: bool) -> Result<bool> {
        ensure!(valid_channel(id), "Invalid channel");
        let checked = now();
        if !force
            && db.with(|c| {
                c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM yt_catalog WHERE owner=''
            AND origin='channel' AND channel=?1 AND fetched BETWEEN ?2 AND ?3)",
                    params![id, checked - HOUR / 4, checked],
                    |row| row.get::<_, bool>(0),
                )
            })?
        {
            return Ok(false);
        }
        let videos = self.uploads(id).await?;
        db.with(|c|{
            let tx=c.unchecked_transaction()?;
            tx.execute("DELETE FROM yt_catalog WHERE owner='' AND origin='channel' AND channel=?1",[id])?;
            store(&tx,"","channel",&videos,checked)?;
            tx.execute("DELETE FROM yt_catalog WHERE origin='channel' AND rowid NOT IN
                (SELECT rowid FROM yt_catalog WHERE origin='channel' ORDER BY rowid DESC LIMIT 500)",[])?;
            tx.commit()
        })?;
        Ok(true)
    }
}

fn timestamp(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

fn child<'a, 'b>(node: Node<'a, 'b>, name: &str) -> Option<Node<'a, 'b>> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
}

fn field<'a, 'b>(node: Node<'a, 'b>, name: &str) -> &'a str {
    child(node, name).and_then(|n| n.text()).unwrap_or("")
}

fn parse_feed(id: &str, bytes: &[u8]) -> Result<(String, Vec<Video>)> {
    let doc = roxmltree::Document::parse_with_options(
        std::str::from_utf8(bytes)?,
        roxmltree::ParsingOptions {
            nodes_limit: 20_000,
            ..Default::default()
        },
    )?;
    let root = doc.root_element();
    // Some YouTube feeds omit UC in the root channelId, but not in entries.
    ensure!(
        root.tag_name().name() == "feed" && [id, &id[2..]].contains(&field(root, "channelId")),
        "Wrong channel feed"
    );
    let author = label(field(root, "title"), 100);
    ensure!(!author.is_empty(), "Missing channel name");
    let mut seen = HashSet::new();
    let mut videos = vec![];
    for e in root
        .children()
        .filter(|e| e.is_element() && e.tag_name().name() == "entry")
        .take(50)
    {
        let video = field(e, "videoId");
        let title = label(field(e, "title"), 200);
        let published = timestamp(field(e, "published"));
        if !valid_id(video)
            || title.is_empty()
            || published <= 0
            || field(e, "channelId") != id
            || !seen.insert(video)
        {
            continue;
        }
        let description = child(e, "group")
            .map(|g| label(field(g, "description"), 320))
            .unwrap_or_default();
        videos.push(Video {
            id: video.into(),
            title,
            channel: id.into(),
            author: author.clone(),
            published,
            description,
        });
    }
    Ok((author, videos))
}

struct Target {
    owner: String,
    id: String,
    etag: String,
}

fn targets(db: &Db, force: bool) -> Result<Vec<Target>> {
    let t = now();
    db.with(|c| {
        // Leave later batches due, including when the app closes mid-refresh.
        if force {
            c.execute("UPDATE yt_channels SET attempted=0", [])?;
        }
        let mut q = c.prepare(
            "SELECT owner,id,etag FROM yt_channels ch
            WHERE (owner='' OR (owner=(SELECT value FROM kv WHERE key=?1) AND
            NOT EXISTS(SELECT 1 FROM yt_channels local WHERE local.owner='' AND local.id=ch.id) AND
            (SELECT CAST(value AS INTEGER) FROM kv WHERE key=?2)>?3))
            AND (attempted<?4 OR attempted>?5 OR (checked<attempted AND attempted<?6))
            ORDER BY attempted,id,owner",
        )?;
        let rows = q.query_map(
            params![OWNER, MEMBERS, t - EXPIRY, t - HOUR, t, t - RETRY],
            |r| {
                Ok(Target {
                    owner: r.get(0)?,
                    id: r.get(1)?,
                    etag: r.get(2)?,
                })
            },
        )?;
        rows.collect()
    })
}

fn save_members(db: &Db, owner: &str, channels: &[(String, String)]) -> Result<()> {
    db.with(|c|{
        let tx=c.unchecked_transaction()?;
        let active:Option<String>=tx.query_row("SELECT value FROM kv WHERE key=?1",[OWNER],|r|r.get(0)).optional()?;
        if active.as_deref()!=Some(owner){return Ok(())}
        tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS yt_current(id TEXT PRIMARY KEY);
            DELETE FROM yt_current;")?;
        for (id,name) in channels {
            tx.execute("INSERT OR IGNORE INTO yt_current VALUES(?1)",[id])?;
            tx.execute("INSERT INTO yt_channels(owner,id,name) VALUES(?1,?2,?3)
                ON CONFLICT(owner,id) DO UPDATE SET name=excluded.name",params![owner,id,name])?;
        }
        tx.execute("DELETE FROM yt_channels WHERE owner=?1 AND id NOT IN (SELECT id FROM yt_current)",[owner])?;
        tx.execute("DELETE FROM yt_catalog WHERE owner=?1 AND origin='upload' AND channel NOT IN (SELECT id FROM yt_current)",[owner])?;
        tx.execute("DELETE FROM yt_current",[])?;
        tx.execute("INSERT OR REPLACE INTO kv(key,value) VALUES(?1,?2)",params![MEMBERS,now().to_string()])?;
        tx.commit()
    })
}

impl Api {
    /// Native clients prefer the ordered YouTube shelves. The Data API and
    /// public channel feeds independently maintain the local/offline library.
    pub async fn refresh_library(
        &self,
        db: &Db,
        grant: Option<(&str, &str)>,
        force: bool,
        changed: impl Fn(),
    ) -> Result<Refresh> {
        let Some((owner, token)) = grant else {
            return self.refresh(db, None, force).await;
        };
        let (online, local) = tokio::join!(
            self.inner.refresh_feeds(db, owner, token, force, changed),
            self.refresh(db, grant, force)
        );
        let mut result = local?;
        result.youtube_updated = online.unwrap_or(false);
        Ok(result)
    }

    async fn memberships(&self, db: &Db, owner: &str, token: &str) -> Result<()> {
        let mut pages = HashSet::new();
        let mut members = vec![];
        let mut next = String::new();
        loop {
            let mut args = vec![
                ("part", "snippet"),
                ("mine", "true"),
                ("maxResults", "50"),
                ("order", "alphabetical"),
                (
                    "fields",
                    "nextPageToken,items(snippet(title,resourceId/channelId))",
                ),
            ];
            if !next.is_empty() {
                args.push(("pageToken", &next))
            }
            let result = self.get("subscriptions", &args, token).await?;
            for s in result["items"]
                .as_array()
                .context("No subscription data")?
                .iter()
                .map(|i| &i["snippet"])
            {
                let id = s["resourceId"]["channelId"].as_str().unwrap_or("");
                if valid_channel(id) {
                    members.push((id.into(), label(s["title"].as_str().unwrap_or(id), 100)));
                }
            }
            let Some(p) = result["nextPageToken"].as_str().filter(|s| !s.is_empty()) else {
                break;
            };
            ensure!(
                pages.len() < 100 && p.len() < 4096 && pages.insert(p.to_owned()),
                "Invalid subscriptions page"
            );
            next = p.into();
        }
        // A dropped connection on page two must not unsubscribe the rest.
        save_members(db, owner, &members)
    }

    async fn chart(&self, db: &Db, owner: &str, token: &str) -> Result<()> {
        let result = self
            .get(
                "videos",
                &[
                    ("part", "snippet"),
                    ("chart", "mostPopular"),
                    ("maxResults", "40"),
                    (
                        "fields",
                        "items(id,snippet(title,channelId,channelTitle,publishedAt,description))",
                    ),
                ],
                token,
            )
            .await?;
        let mut videos = vec![];
        for item in result["items"]
            .as_array()
            .context("Missing popular videos")?
        {
            let s = &item["snippet"];
            videos.push(Video {
                id: item["id"].as_str().unwrap_or("").into(),
                title: s["title"].as_str().unwrap_or("").into(),
                channel: s["channelId"].as_str().unwrap_or("").into(),
                author: s["channelTitle"].as_str().unwrap_or("").into(),
                published: timestamp(s["publishedAt"].as_str().unwrap_or("")),
                description: s["description"].as_str().unwrap_or("").into(),
            });
        }
        db.with(|c| {
            let tx = c.unchecked_transaction()?;
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM kv WHERE key=?1 AND value=?2)",
                params![OWNER, owner],
                |r| r.get::<_, bool>(0),
            )? {
                tx.execute("DELETE FROM yt_catalog WHERE origin='chart'", [])?;
                store(&tx, owner, "chart", &videos, now())?;
                tx.execute(
                    "INSERT OR REPLACE INTO kv(key,value) VALUES(?1,?2)",
                    params![CHART, now().to_string()],
                )?;
            }
            tx.commit()
        })
    }

    async fn uploads(&self, db: &Db, t: Target) -> Result<()> {
        ensure!(valid_channel(&t.id), "Invalid channel");
        let mut request = self.http.get(&self.atom).query(&[("channel_id", &t.id)]);
        if !t.etag.is_empty() {
            request = request.header("If-None-Match", &t.etag);
        }
        let response = request
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Channel unavailable"))?;
        let checked = now();
        if response.status() == reqwest::StatusCode::NOT_MODIFIED && !t.etag.is_empty() {
            db.with(|c|{
                let tx=c.unchecked_transaction()?;
                tx.execute("UPDATE yt_channels SET checked=?3 WHERE owner=?1 AND id=?2",params![t.owner,t.id,checked])?;
                tx.execute("UPDATE yt_catalog SET fetched=?3 WHERE owner=?1 AND channel=?2 AND origin='upload'",params![t.owner,t.id,checked])?;
                tx.commit()
            })?;
            return Ok(());
        }
        ensure!(response.status().is_success(), "Channel unavailable");
        let etag = response
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .filter(|s| s.len() < 256)
            .unwrap_or("")
            .to_owned();
        let bytes = bounded(response, 512 * 1024).await?;
        let (name, videos) = parse_feed(&t.id, &bytes)?;
        db.with(|c| {
            let tx = c.unchecked_transaction()?;
            if tx.execute(
                "UPDATE yt_channels SET name=?3,checked=?4,etag=?5 WHERE owner=?1 AND id=?2",
                params![t.owner, t.id, name, checked, etag],
            )? > 0
            {
                tx.execute(
                    "DELETE FROM yt_catalog WHERE owner=?1 AND channel=?2 AND origin='upload'",
                    params![t.owner, t.id],
                )?;
                store(&tx, &t.owner, "upload", &videos, checked)?;
            }
            tx.commit()
        })
    }

    /// Always carry the channel that authorized the token through every page.
    /// Account changes must never put a late response in a different inbox.
    pub async fn refresh(
        &self,
        db: &Db,
        grant: Option<(&str, &str)>,
        force: bool,
    ) -> Result<Refresh> {
        let mut stats = Refresh::default();
        let active = account(db)?.map(|(owner, _)| owner);
        if let Some((owner, token)) = grant {
            ensure!(active.as_deref() == Some(owner), "YouTube account changed");
            if (force || due(db, MEMBERS, 6 * HOUR)?)
                && self.memberships(db, owner, token).await.is_err()
            {
                stats.account_error = true;
            }
            if due(db, CHART, 12 * HOUR)? {
                // Recommendations can always fall back to cached uploads.
                let _ = self.chart(db, owner, token).await;
            }
            ensure!(
                account(db)?.as_ref().map(|a| &a.0) == active.as_ref(),
                "YouTube account changed"
            );
        } else if active.is_some() && due(db, MEMBERS, 6 * HOUR)? {
            stats.account_error = true;
        }
        let todo = targets(db, force)?;
        stats.remaining = todo.len().saturating_sub(BATCH);
        let results = stream::iter(todo.into_iter().take(BATCH))
            .map(|t| async move {
                db.with(|c| {
                    c.execute(
                        "UPDATE yt_channels SET attempted=?3 WHERE owner=?1 AND id=?2",
                        params![t.owner, t.id, now()],
                    )
                })?;
                self.uploads(db, t).await
            })
            .buffer_unordered(3);
        futures::pin_mut!(results);
        while let Some(result) = results.next().await {
            if result.is_ok() {
                stats.updated += 1
            } else {
                stats.failed += 1
            }
        }
        db.with(|c| c.execute("DELETE FROM yt_catalog WHERE fetched<?1", [now() - EXPIRY]))?;
        Ok(stats)
    }
}

pub fn age(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    match (now() - ms).max(0) / 60_000 {
        0 => "Just now".into(),
        m @ 1..60 => format!("{m}m ago"),
        m @ 60..1440 => format!("{}h ago", m / 60),
        m @ 1440..10080 => format!("{}d ago", m / 1440),
        _ => chrono::DateTime::from_timestamp_millis(ms)
            .map(|d| d.format("%e %b %Y").to_string().trim().to_owned())
            .unwrap_or_default(),
    }
}

fn catalog(db: &Db, channel: Option<&str>, id: Option<&str>) -> Result<Vec<Card>> {
    db.with(|c|{
        let mut q=c.prepare("WITH pool AS (
            SELECT * FROM (SELECT * FROM yt_catalog WHERE origin='upload' AND fetched>=?3
                AND (?1 IS NULL OR channel=?1) AND (?2 IS NULL OR id=?2)
                ORDER BY published DESC LIMIT 3000)
            UNION ALL SELECT * FROM yt_catalog WHERE origin IN ('chart','search')
                OR (origin='channel' AND (?1 IS NOT NULL OR ?2 IS NOT NULL)))
            SELECT v.id,v.title,v.channel,v.author,v.published,v.description,
            v.owner='',v.origin='upload',COALESCE(h.position,y.position,0),COALESCE(h.duration,y.duration,0),COALESCE(h.watched,y.watched,0),v.origin,COALESCE(a.seen,0)
            FROM pool v LEFT JOIN tv_video_history h ON v.id=h.id
            LEFT JOIN yt_inner_history y ON y.id=v.id
            LEFT JOIN yt_activity a ON h.id IS NULL AND y.id IS NULL AND a.id=v.id
            WHERE (?1 IS NULL OR v.channel=?1) AND (?2 IS NULL OR v.id=?2) AND v.fetched>=?3
            AND (v.owner='' OR (v.owner=(SELECT value FROM kv WHERE key=?4)
            AND (v.origin='chart' OR (SELECT CAST(value AS INTEGER) FROM kv WHERE key=?5)>=?3)))
            ORDER BY v.origin='channel' DESC,v.origin='upload' DESC, v.published DESC,v.owner,v.id")?;
        let rows=q.query_map(params![channel,id,now()-EXPIRY,OWNER,MEMBERS],|r| {
            let origin:String=r.get(11)?;
            Ok(Card{video:Video{id:r.get(0)?,title:r.get(1)?,channel:r.get(2)?,author:r.get(3)?,published:r.get(4)?,description:r.get(5)?},
                public:r.get(6)?,subscribed:r.get(7)?,position:r.get(8)?,duration:r.get(9)?,watched:r.get(10)?,seen:r.get(12)?,
                reason:match origin.as_str(){"chart"=>"Popular on YouTube","search"=>"From your searches","channel"=>"Channel",_=>"Subscribed"}.into()})
        })?;
        let mut seen=HashSet::new();
        let mut out=vec![];
        for row in rows {
            let card=row?;
            if seen.insert(card.video.id.clone()){out.push(card)}
        }
        Ok(out)
    })
}

pub fn video(db: &Db, id: &str) -> Result<Option<Card>> {
    if let Some(card) = super::innertube::card(db, id)? {
        return Ok(Some(card));
    }
    Ok(catalog(db, None, Some(id))?.into_iter().next())
}

pub fn channel(db: &Db, id: &str) -> Result<Vec<Card>> {
    ensure!(valid_channel(id), "Invalid channel");
    catalog(db, Some(id), None)
}

fn words(title: &str) -> HashSet<String> {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4)
        .map(str::to_lowercase)
        .filter(|w| {
            !matches!(
                w.as_str(),
                "this"
                    | "that"
                    | "with"
                    | "from"
                    | "your"
                    | "have"
                    | "what"
                    | "when"
                    | "video"
                    | "official"
                    | "about"
                    | "into"
                    | "they"
                    | "will"
                    | "some"
                    | "just"
            )
        })
        .take(24)
        .collect()
}

fn rank(cards: Vec<Card>, plays: Vec<history::Entry>) -> Vec<Card> {
    let mut topics = HashMap::new();
    let mut authors = HashMap::new();
    let by_id: HashMap<_, _> = cards
        .iter()
        .map(|c| (c.video.id.as_str(), &c.video.channel))
        .collect();
    for (i, p) in plays
        .iter()
        .filter(|p| p.watched || p.seen > 0 || p.position >= 15_000)
        .take(60)
        .enumerate()
    {
        let weight = if i < 10 { 3 } else { 1 };
        if let Some(channel) = by_id.get(p.clip.id.as_str()) {
            *authors.entry((*channel).clone()).or_insert(0) += weight;
        }
        for word in words(&p.clip.title) {
            *topics.entry(word).or_insert(0) += weight;
        }
    }
    let time = now();
    let mut scored: Vec<_> = cards
        .into_iter()
        .filter(|c| !c.watched && c.position == 0 && c.seen == 0)
        .map(|mut c| {
            let v = &c.video;
            let affinity = authors.get(&v.channel).copied().unwrap_or(0).min(8);
            let overlap = words(&v.title)
                .iter()
                .filter_map(|w| topics.get(w))
                .sum::<i32>()
                .min(9);
            let fresh = if v.published > 0 {
                (18 - ((time - v.published).max(0) / (12 * HOUR)).min(18)) as i32
            } else {
                0
            };
            if affinity > 0 {
                c.reason = format!("More from {}", v.author)
            } else if overlap > 0 {
                c.reason = "Related to your history".into()
            }
            let score = affinity * 4 + overlap * 3 + fresh + if c.subscribed { 12 } else { 0 };
            (score, c)
        })
        .collect();
    // A busy channel should not crowd out the rest of a small subscription list.
    let mut selected = Vec::new();
    let mut counts = HashMap::new();
    while !scored.is_empty() && selected.len() < 60 {
        let best = scored
            .iter()
            .enumerate()
            .max_by_key(|(_, (score, c))| {
                let count = counts.get(&c.video.channel).copied().unwrap_or(0);
                let repeated = selected
                    .last()
                    .is_some_and(|last: &Card| last.video.channel == c.video.channel);
                (
                    score - count * 12 - if repeated { 20 } else { 0 },
                    c.video.published,
                )
            })
            .unwrap()
            .0;
        let (_, card) = scored.remove(best);
        *counts.entry(card.video.channel.clone()).or_insert(0) += 1;
        selected.push(card);
    }
    selected
}

pub fn list(db: &Db, view: View) -> Result<Vec<Card>> {
    if view == View::Recommended {
        let home = super::innertube::list(db, super::innertube::Shelf::Home)?;
        if !home.is_empty() {
            return Ok(home);
        }
    }
    let cards = catalog(db, None, None)?;
    if view == View::Subscriptions {
        return super::innertube::subscriptions(
            db,
            cards
                .into_iter()
                .filter(|c| c.subscribed)
                .take(500)
                .collect(),
        );
    }
    let plays = history::recent(db)?;
    if view == View::Recommended {
        return Ok(rank(cards, plays));
    }
    let mut by_id: HashMap<_, _> = cards.into_iter().map(|c| (c.video.id.clone(), c)).collect();
    for card in super::innertube::list(db, super::innertube::Shelf::History)? {
        by_id.entry(card.video.id.clone()).or_insert(card);
    }
    let mut result = vec![];
    for entry in plays {
        if view == View::Continue && (entry.watched || entry.position == 0) {
            continue;
        }
        let mut card = by_id
            .remove(&entry.clip.id)
            .unwrap_or_else(|| Card::from_history(&entry));
        card.public = entry.native || entry.remote;
        card.position = entry.position;
        card.duration = entry.duration;
        card.watched = entry.watched;
        card.reason = if entry.remote {
            "YouTube history".into()
        } else {
            String::new()
        };
        result.push(card);
    }
    Ok(result)
}

impl Card {
    fn from_history(h: &history::Entry) -> Self {
        Self {
            video: Video {
                id: h.clip.id.clone(),
                title: h.clip.title.clone(),
                channel: String::new(),
                author: String::new(),
                published: 0,
                description: String::new(),
            },
            public: h.native,
            subscribed: false,
            position: h.position,
            duration: h.duration,
            watched: h.watched,
            seen: h.seen,
            reason: String::new(),
        }
    }

    pub fn clip(&self) -> Clip {
        Clip {
            id: self.video.id.clone(),
            title: self.video.title.clone(),
        }
    }
}
