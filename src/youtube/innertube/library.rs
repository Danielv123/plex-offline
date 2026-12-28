//! Preserve YouTube's order and a small snapshot per channel. Any late reply
//! from a previous connection, even to the same channel, must be discarded.
use super::{activity, feed, now, InnerTube, Item, Shelf};
use crate::{
    db::Db,
    youtube::{
        feed::{Card, Video},
        valid_channel,
    },
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashSet;
use uuid::Uuid;

const HISTORY: &str = "yt.inner.history";
const GENERATION: &str = "yt.inner.generation";
const MINUTE: i64 = 60_000;
const EXPIRE: i64 = 30 * 24 * 60 * MINUTE;

pub fn init(db: &Db) -> Result<()> {
    db.with(|c| {
        c.execute_batch("
        CREATE TABLE IF NOT EXISTS yt_inner_cards(
            owner TEXT NOT NULL,shelf TEXT NOT NULL,id TEXT NOT NULL,idx INTEGER NOT NULL,
            title TEXT NOT NULL,channel TEXT NOT NULL,author TEXT NOT NULL,
            published INTEGER NOT NULL,description TEXT NOT NULL,duration INTEGER NOT NULL,
            position INTEGER NOT NULL,watched INTEGER NOT NULL,fetched INTEGER NOT NULL,
            PRIMARY KEY(owner,shelf,id));
        CREATE INDEX IF NOT EXISTS yt_inner_order ON yt_inner_cards(owner,shelf,idx);
        CREATE TABLE IF NOT EXISTS yt_inner_refresh(
            owner TEXT NOT NULL,shelf TEXT NOT NULL,checked INTEGER NOT NULL,
            updated INTEGER NOT NULL,problem TEXT NOT NULL,PRIMARY KEY(owner,shelf));
        CREATE VIEW IF NOT EXISTS yt_inner_history AS
            SELECT id,title,position,duration,watched,idx FROM (
            SELECT r.id,r.title,r.position,r.duration,r.watched,
                CASE WHEN r.shelf='FEhistory' THEN r.idx ELSE 500+r.idx END AS idx,
                ROW_NUMBER() OVER (PARTITION BY r.id ORDER BY (r.position>0 OR r.watched) DESC,
                    r.shelf='FEhistory' DESC,r.fetched DESC,r.shelf) AS priority FROM yt_inner_cards r
            WHERE (r.shelf='FEhistory' OR r.position>0 OR r.watched)
            AND r.owner=(SELECT value FROM kv WHERE key='yt.feed.owner')
            AND r.owner=(SELECT value FROM kv WHERE key='yt.inner.history')
            AND r.fetched >= (strftime('%s','now')-2592000)*1000
            AND NOT EXISTS (SELECT 1 FROM tv_video_history h WHERE h.id=r.id))
            WHERE priority=1;
        ")
    })?;
    activity::init(db)
}

pub fn history_enabled(db: &Db, owner: &str) -> Result<bool> {
    Ok(valid_channel(owner) && db.kv_get(HISTORY)?.as_deref() == Some(owner))
}

pub fn set_history(db: &Db, owner: &str, on: bool) -> Result<()> {
    ensure!(valid_channel(owner), "Connect YouTube first");
    let changed = db.with(|c| {
        let tx = c.unchecked_transaction()?;
        if !connected(&tx, owner)? {
            return Ok(false);
        }
        if on {
            rotate(&tx)?;
            tx.execute(
                "INSERT OR REPLACE INTO kv(key,value) VALUES(?1,?2)",
                params![HISTORY, owner],
            )?;
        } else {
            clear_history(&tx)?;
        }
        tx.commit()?;
        Ok(true)
    })?;
    ensure!(changed, "YouTube account changed");
    Ok(())
}

pub(super) fn connected(c: &Connection, owner: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM kv WHERE key=?1 AND value=?2)",
        params![feed::OWNER, owner],
        |r| r.get(0),
    )
}

fn rotate(c: &Connection) -> rusqlite::Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO kv(key,value) VALUES(?1,?2)",
        params![GENERATION, Uuid::new_v4().to_string()],
    )?;
    Ok(())
}

pub fn clear_history(c: &Connection) -> rusqlite::Result<()> {
    activity::stop(c)?;
    c.execute("DELETE FROM kv WHERE key=?1", [HISTORY])?;
    c.execute("DELETE FROM yt_inner_cards WHERE shelf='FEhistory'", [])?;
    c.execute("UPDATE yt_inner_cards SET position=0,watched=0", [])?;
    c.execute("DELETE FROM yt_inner_refresh WHERE shelf='FEhistory'", [])?;
    rotate(c)
}

pub fn disconnect(c: &Connection) -> rusqlite::Result<()> {
    activity::stop(c)?;
    c.execute("DELETE FROM yt_inner_cards", [])?;
    c.execute("DELETE FROM yt_inner_refresh", [])?;
    c.execute("DELETE FROM kv WHERE key LIKE 'yt.inner.%'", [])?;
    Ok(())
}

#[derive(Serialize, Default)]
pub struct Status {
    pub updated: i64,
    pub problem: String,
    pub count: usize,
}
impl Status {
    pub fn label(&self, live: &str, fallback: &str) -> String {
        if self.count == 0 {
            return fallback.into();
        }
        if self.problem.is_empty() {
            live.to_owned()
        } else {
            format!("{live} · Cached")
        }
    }
}

pub fn status(db: &Db, shelf: Shelf) -> Result<Status> {
    let name = shelf.browse_id()?;
    db.with(|c| {
        let status = c.query_row(
            "SELECT r.updated, r.problem,
            (SELECT COUNT(*) FROM yt_inner_cards v
             WHERE v.owner=r.owner AND v.shelf=r.shelf AND v.fetched>=?3)
            FROM yt_inner_refresh r WHERE r.owner=(SELECT value FROM kv WHERE key=?1) AND r.shelf=?2",
            params![feed::OWNER, name, now() - EXPIRE],
            |row| Ok(Status {
                updated: row.get(0)?,
                problem: row.get(1)?,
                count: row.get::<_, u32>(2)? as usize,
            }),
        ).optional()?;
        Ok(status.unwrap_or_default())
    })
}

fn due(c: &Connection, owner: &str, name: &str, age: i64) -> rusqlite::Result<bool> {
    let prev = c
        .query_row(
            "SELECT checked,problem FROM yt_inner_refresh WHERE owner=?1 AND shelf=?2",
            params![owner, name],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    Ok(!prev.is_some_and(|(checked, error)| {
        let delay = if error.is_empty() { age } else { 5 * MINUTE };
        (0..delay).contains(&now().saturating_sub(checked))
    }))
}

fn persist(
    c: &Connection,
    owner: &str,
    name: &str,
    items: &[Item],
    stamp: i64,
    with_history: bool,
) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM yt_inner_cards WHERE owner=?1 AND shelf=?2",
        params![owner, name],
    )?;
    let mut insert = c.prepare(
        "INSERT INTO yt_inner_cards
        (owner,shelf,id,idx,title,channel,author,published,description,duration,position,watched,fetched)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
    )?;
    for (idx, item) in items.iter().enumerate() {
        let v = &item.video;
        let pos = if with_history { item.position } else { 0 };
        insert.execute(params![
            owner,
            name,
            v.id,
            idx as i64,
            v.title,
            v.channel,
            v.author,
            v.published,
            v.description,
            item.duration,
            pos,
            with_history && item.watched,
            stamp
        ])?;
    }
    Ok(())
}

impl InnerTube {
    /// No public fallback under an account cache key. An error is attached
    /// to that shelf only and preserves the previous successful snapshot.
    pub async fn refresh_shelf(
        &self,
        db: &Db,
        owner: &str,
        token: &str,
        shelf: Shelf,
        force: bool,
    ) -> Result<bool> {
        let name = shelf.browse_id()?;
        ensure!(valid_channel(owner), "Connect YouTube first");
        let age = match shelf {
            Shelf::Home => 30 * MINUTE,
            Shelf::History => 5 * MINUTE,
            _ => 15 * MINUTE,
        };
        let generation = db
            .with(|c| {
                if !connected(c, owner)? {
                    return Ok(None);
                }
                c.execute(
                    "INSERT OR IGNORE INTO kv(key,value) VALUES(?1,?2)",
                    params![GENERATION, Uuid::new_v4().to_string()],
                )?;
                c.query_row("SELECT value FROM kv WHERE key=?1", [GENERATION], |r| {
                    r.get::<_, String>(0)
                })
                .optional()
            })?
            .context("YouTube account changed")?;
        let with_history = history_enabled(db, owner)?;
        ensure!(
            shelf != Shelf::History || with_history,
            "Enable YouTube history first"
        );
        // Reconnecting may wake both the feed refresh and the sync worker.
        // Share the refresh window so only one of them downloads history.
        let _history_guard = if shelf == Shelf::History {
            Some(self.history_refresh.lock().await)
        } else {
            None
        };
        if !force && !db.with(|c| due(c, owner, name, age))? {
            return Ok(false);
        }
        let stamp = now();
        let pages = if force { 3 } else { 1 };
        let response = self
            .fetch(shelf, "", Some(token), pages, || {
                Ok(db.kv_get(GENERATION)?.as_deref() == Some(generation.as_str()))
            })
            .await;
        let accepted = db.with(|c| {
            let tx = c.unchecked_transaction()?;
            let same_generation = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM kv WHERE key=?1 AND value=?2)",
                params![GENERATION, generation],
                |r| r.get::<_, bool>(0),
            )?;
            if !same_generation || !connected(&tx, owner)? {
                return Ok(false);
            }
            let superseded = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM yt_inner_refresh
                 WHERE owner=?1 AND shelf=?2 AND checked>?3)",
                params![owner, name, stamp],
                |r| r.get::<_, bool>(0),
            )?;
            if superseded {
                return Ok(false);
            }
            tx.execute("DELETE FROM yt_inner_cards WHERE fetched<?1", [stamp - EXPIRE])?;
            let (updated, problem) = match &response {
                Ok(items) => {
                    persist(&tx, owner, name, items, stamp, with_history)?;
                    if shelf == Shelf::History {
                        activity::confirm(&tx, owner, items, stamp)?;
                    }
                    (stamp, String::new())
                }
                Err(e) => (0, e.to_string()),
            };
            tx.execute(
                "INSERT INTO yt_inner_refresh(owner,shelf,checked,updated,problem)
                VALUES(?1,?2,?3,?4,?5) ON CONFLICT(owner,shelf) DO UPDATE SET checked=excluded.checked,
                updated=CASE WHEN excluded.updated>0 THEN excluded.updated ELSE updated END,problem=excluded.problem",
                params![owner, name, stamp, updated, problem],
            )?;
            tx.commit()?;
            Ok(true)
        })?;
        ensure!(accepted, "YouTube account changed");
        response.map(|_| true)
    }

    pub async fn refresh_feeds(
        &self,
        db: &Db,
        owner: &str,
        token: &str,
        force: bool,
        changed: impl Fn(),
    ) -> Result<bool> {
        let _guard = self.refresh.lock().await;
        let history_enabled = history_enabled(db, owner)?;
        let changed = &changed;
        let refresh = |shelf| async move {
            if shelf == Shelf::History && !history_enabled {
                return false;
            }
            let result = self.refresh_shelf(db, owner, token, shelf, force).await;
            // A single slow or rejected request must not delay the other
            // shelves. Also wake the UI when it should display a cached label.
            if !matches!(result, Ok(false)) {
                changed();
            }
            result.unwrap_or(false)
        };
        let (home, subs, history) = tokio::join!(
            refresh(Shelf::Home),
            refresh(Shelf::Subscriptions),
            refresh(Shelf::History)
        );
        Ok(home || subs || history)
    }
}

fn items(db: &Db, shelf: Option<Shelf>, id: Option<&str>) -> Result<Vec<Card>> {
    let name = shelf.map(Shelf::browse_id).transpose()?;
    db.with(|c| {
        let mut stmt = c.prepare(
            "SELECT r.id,r.title,r.channel,r.author,r.published,r.description,
            COALESCE(h.position,y.position,r.position),COALESCE(NULLIF(h.duration,0),NULLIF(y.duration,0),r.duration),
            COALESCE(h.watched,y.watched,r.watched),r.shelf,COALESCE(a.seen,0)
            FROM yt_inner_cards r LEFT JOIN tv_video_history h ON h.id=r.id
            LEFT JOIN yt_inner_history y ON y.id=r.id
            LEFT JOIN yt_activity a ON a.id=r.id AND h.id IS NULL AND y.id IS NULL
            WHERE r.owner=(SELECT value FROM kv WHERE key=?1) AND (?2 IS NULL OR r.shelf=?2)
            AND (?3 IS NULL OR r.id=?3) AND r.fetched>=?4
            ORDER BY r.shelf='FEsubscriptions' DESC,r.idx",
        )?;
        let rows = stmt.query_map(params![feed::OWNER, name, id, now() - EXPIRE], |r| {
            let shelf: String = r.get(9)?;
            Ok(Card {
                video: Video {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    channel: r.get(2)?,
                    author: r.get(3)?,
                    published: r.get(4)?,
                    description: r.get(5)?,
                },
                public: true,
                subscribed: shelf == "FEsubscriptions",
                position: r.get(6)?,
                duration: r.get(7)?,
                watched: r.get(8)?,
                seen: r.get(10)?,
                reason: match shelf.as_str() {
                    "FEwhat_to_watch" => "YouTube Home",
                    "FEhistory" => "YouTube history",
                    "VLWL" => "Watch later",
                    "VLLL" => "Liked videos",
                    _ => "YouTube subscriptions",
                }.into(),
            })
        })?;
        rows.collect()
    })
}

pub(crate) fn card(db: &Db, id: &str) -> Result<Option<Card>> {
    Ok(items(db, None, Some(id))?.into_iter().next())
}

pub fn list(db: &Db, shelf: Shelf) -> Result<Vec<Card>> {
    items(db, Some(shelf), None)
}

pub(crate) fn subscriptions(db: &Db, mut local: Vec<Card>) -> Result<Vec<Card>> {
    let mut remote = list(db, Shelf::Subscriptions)?;
    if remote.is_empty() {
        return Ok(local);
    }
    // Keep the server order, then fill in offline/local follows.
    let mut seen: HashSet<_> = remote.iter().map(|c| c.video.id.clone()).collect();
    local.retain(|c| seen.insert(c.video.id.clone()));
    remote.extend(local);
    remote.truncate(500);
    Ok(remote)
}
