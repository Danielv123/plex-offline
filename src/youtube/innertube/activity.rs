//! Opt-in reporting of actual native playback. Never infer elapsed watch time
//! from a seek, a manually edited bookmark, an import or another device.
//! Only the observed interval belongs on disk, never a player URL or a grant.
use super::{library, now, player, InnerTube, Item, Shelf};
use crate::{
    db::Db,
    youtube::{feed, valid_channel, valid_id},
};
use anyhow::{ensure, Context, Result};
use reqwest::Url;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use uuid::Uuid;

const ENABLED: &str = "yt.inner.report";
const ERROR: &str = "yt.inner.report.error";
const CONFIRMED: &str = "yt.inner.confirmed";
const DAY: i64 = 86_400_000;

pub(super) fn init(db: &Db) -> Result<()> {
    db.with(|c| {
        c.execute_batch(
            "
        CREATE TABLE IF NOT EXISTS yt_inner_sample(
            slot INTEGER PRIMARY KEY,owner TEXT NOT NULL,id TEXT NOT NULL,
            pos INTEGER NOT NULL,duration INTEGER NOT NULL,observed INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS yt_inner_progress(
            owner TEXT NOT NULL,id TEXT NOT NULL,start INTEGER NOT NULL,stop INTEGER NOT NULL,
            duration INTEGER NOT NULL,changed INTEGER NOT NULL,revision TEXT NOT NULL,
            attempted INTEGER NOT NULL DEFAULT 0,sent INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(owner,id));",
        )
    })
}

pub fn reporting(db: &Db, owner: &str) -> Result<bool> {
    Ok(valid_channel(owner) && db.kv_get(ENABLED)?.as_deref() == Some(owner))
}

pub fn enable_reporting(db: &Db, owner: &str) -> Result<()> {
    ensure!(valid_channel(owner), "Connect YouTube first");
    let enabled = db.with(|c| {
        if !library::connected(c, owner)? {
            return Ok(false);
        }
        Ok(c.execute(
            "INSERT OR REPLACE INTO kv(key,value)
            SELECT ?1,?2 WHERE EXISTS(SELECT 1 FROM kv WHERE key='yt.inner.history' AND value=?2)",
            params![ENABLED, owner],
        )? > 0)
    })?;
    ensure!(enabled, "Enable YouTube history first");
    Ok(())
}

pub(super) fn stop(c: &Connection) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM kv WHERE key IN (?1,?2,?3)",
        params![ENABLED, ERROR, CONFIRMED],
    )?;
    c.execute("DELETE FROM yt_inner_sample", [])?;
    c.execute("DELETE FROM yt_inner_progress", [])?;
    Ok(())
}

pub fn disable_reporting(db: &Db) -> Result<()> {
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        stop(&tx)?;
        tx.commit()
    })
}

/// Split watch intervals at explicit seeks and new decoder sessions. The
/// latest actual interval remains queued until it is sent or discarded.
pub fn begin_interval(db: &Db, id: &str, position: i64, duration: i64) -> Result<()> {
    ensure!(valid_id(id), "Invalid video");
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        tx.execute("DELETE FROM yt_inner_sample", [])?;
        checkpoint(&tx, id, position, duration, true, false)?;
        tx.commit()
    })
}

pub(crate) fn checkpoint(
    c: &Connection,
    id: &str,
    pos: i64,
    duration: i64,
    native: bool,
    ended: bool,
) -> rusqlite::Result<()> {
    let Some(owner) = c
        .query_row(
            "SELECT value FROM kv WHERE key=?1 AND value=(SELECT value FROM kv WHERE key=?2)",
            params![ENABLED, feed::OWNER],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    if !native
        || !valid_id(id)
        || id == "tv_test_001"
        || !(1000..=604800000).contains(&duration)
        || !(0..=duration + 1000).contains(&pos)
    {
        c.execute("DELETE FROM yt_inner_sample WHERE id=?1", [id])?;
        if !native && pos == 0 {
            c.execute(
                "DELETE FROM yt_inner_progress WHERE owner=?1 AND id=?2",
                params![owner, id],
            )?;
        }
        return Ok(());
    }
    observe(c, &owner, id, pos.min(duration), duration, ended, now())
}

fn observe(
    c: &Connection,
    owner: &str,
    id: &str,
    pos: i64,
    duration: i64,
    ended: bool,
    stamp: i64,
) -> rusqlite::Result<()> {
    let old = c
        .query_row(
            "SELECT pos,observed FROM yt_inner_sample
         WHERE slot=1 AND owner=?1 AND id=?2 AND duration=?3",
            params![owner, id, duration],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?;
    if ended {
        c.execute("DELETE FROM yt_inner_sample", [])?;
    } else {
        c.execute(
            "INSERT OR REPLACE INTO yt_inner_sample(slot,owner,id,pos,duration,observed)
        VALUES(1,?1,?2,?3,?4,?5)",
            params![owner, id, pos, duration, stamp],
        )?;
    }
    let Some((start, t)) = old else { return Ok(()) };
    let elapsed = stamp.saturating_sub(t);
    let advanced = pos.saturating_sub(start);
    if !(250..=15_000).contains(&elapsed) || !(250..=elapsed + 1000).contains(&advanced) {
        return Ok(());
    }
    // Coalesce contiguous samples. A discontinuity starts a new range, never
    // reporting the skipped time. An in-flight send cannot erase a newer range.
    c.execute(
        "INSERT INTO yt_inner_progress(owner,id,start,stop,duration,changed,revision)
        VALUES(?1,?2,?3,?4,?5,?6,?7)
        ON CONFLICT(owner,id) DO UPDATE SET
        start=CASE WHEN sent=0 AND attempted=0 AND stop=excluded.start AND duration=excluded.duration
                   THEN start ELSE excluded.start END,
        stop=excluded.stop,duration=excluded.duration,changed=excluded.changed,
        revision=excluded.revision,sent=0,attempted=0",
        params![owner, id, start, pos, duration, stamp, Uuid::new_v4().to_string()],
    )?;
    c.execute(
        "DELETE FROM yt_inner_progress WHERE rowid IN
        (SELECT rowid FROM yt_inner_progress ORDER BY changed DESC LIMIT -1 OFFSET 500)",
        [],
    )?;
    Ok(())
}

#[derive(Default, Serialize)]
pub struct ReportStatus {
    pub queued: usize,
    pub unconfirmed: usize,
    pub confirmed: i64,
    pub problem: String,
}

pub fn pending(db: &Db) -> Result<usize> {
    db.with(|c| {
        c.query_row(
            "SELECT COUNT(*) FROM yt_inner_progress
             WHERE sent=0 AND owner=(SELECT value FROM kv WHERE key=?1)",
            [ENABLED],
            |r| Ok(r.get::<_, u32>(0)? as usize),
        )
    })
}

pub fn report_status(db: &Db) -> Result<ReportStatus> {
    db.with(|c| {
        c.query_row(
            "SELECT COUNT(*) FILTER (WHERE sent=0), COUNT(*) FILTER (WHERE sent>0),
                    (SELECT value FROM kv WHERE key=?2), (SELECT value FROM kv WHERE key=?3)
             FROM yt_inner_progress WHERE owner=(SELECT value FROM kv WHERE key=?1)",
            params![ENABLED, CONFIRMED, ERROR],
            |r| {
                Ok(ReportStatus {
                    queued: r.get::<_, u32>(0)? as usize,
                    unconfirmed: r.get::<_, u32>(1)? as usize,
                    confirmed: r
                        .get::<_, Option<String>>(2)?
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0),
                    problem: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                })
            },
        )
    })
}

// A successful HTTP response is not proof of a history change. Wait until
// the account's history actually contains a matching position or completion.
pub(super) fn confirm(
    c: &Connection,
    owner: &str,
    items: &[Item],
    stamp: i64,
) -> rusqlite::Result<()> {
    let mut matches = 0;
    for item in items {
        if item.duration <= 0 || (item.position == 0 && !item.watched) {
            continue;
        }
        let target = if item.watched {
            item.duration
        } else {
            item.position
        };
        matches += c.execute(
            "DELETE FROM yt_inner_progress WHERE owner=?1 AND id=?2 AND sent>0 AND sent<=?3
            AND abs(duration-?4)<=2000 AND abs(stop-?5)<=?6",
            params![
                owner,
                item.video.id,
                stamp,
                item.duration,
                target,
                (item.duration / 100).clamp(1000, 30_000)
            ],
        )?;
    }
    if matches > 0 {
        c.execute(
            "INSERT OR REPLACE INTO kv(key,value) VALUES(?1,?2)",
            params![CONFIRMED, stamp.to_string()],
        )?;
    }
    c.execute(
        "DELETE FROM yt_inner_progress WHERE changed<?1",
        [stamp - 30 * DAY],
    )?;
    Ok(())
}

struct Progress {
    id: String,
    from: i64,
    to: i64,
    duration: i64,
    revision: String,
}

fn target(raw: &str, p: &Progress) -> Result<Url> {
    ensure!(raw.len() <= 8192, "Invalid progress destination");
    let mut u = Url::parse(raw).map_err(|_| anyhow::anyhow!("Invalid progress destination"))?;
    ensure!(
        u.scheme() == "https"
            && matches!(u.host_str(), Some("s.youtube.com" | "www.youtube.com"))
            && u.path() == "/api/stats/watchtime"
            && u.port().is_none()
            && u.username().is_empty()
            && u.password().is_none()
            && u.fragment().is_none(),
        "Invalid progress destination"
    );
    let mut matched = false;
    for (k, v) in u.query_pairs() {
        if k == "docid" {
            ensure!(!matched && v == p.id, "Wrong progress video");
            matched = true;
        }
        ensure!(
            !matches!(
                k.as_ref(),
                "st" | "et" | "cmt" | "access_token" | "oauth_token"
            ),
            "Unexpected progress parameters"
        );
    }
    ensure!(matched, "Missing progress video");
    let seconds = |ms: i64| format!("{}.{:03}", ms / 1000, ms % 1000);
    u.query_pairs_mut()
        .append_pair("st", &seconds(p.from))
        .append_pair("et", &seconds(p.to))
        .append_pair("cmt", &seconds(p.to));
    Ok(u)
}

impl InnerTube {
    async fn report_one(&self, db: &Db, owner: &str, token: &str, p: &Progress) -> Result<()> {
        ensure!(
            p.from >= 0 && p.from < p.to && p.to <= p.duration && p.duration <= 604800000,
            "Invalid watch range"
        );
        let reply = self.player(&p.id, Some(token)).await?;
        ensure!(
            player::playable(&reply, &p.id)
                && (player::duration(&reply)? - p.duration).abs() <= 2000,
            "YouTube did not offer progress reporting"
        );
        let raw = reply
            .pointer("/playbackTracking/videostatsWatchtimeUrl/baseUrl")
            .and_then(serde_json::Value::as_str)
            .context("No YouTube progress destination")?;
        let url = target(raw, p)?;
        let current = db.with(|c| {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM yt_inner_progress
                 WHERE owner=?1 AND id=?2 AND revision=?3 AND sent=0
                 AND owner=(SELECT value FROM kv WHERE key=?4)
                 AND owner=(SELECT value FROM kv WHERE key=?5))",
                params![owner, p.id, p.revision, ENABLED, feed::OWNER],
                |r| r.get::<_, bool>(0),
            )
        })?;
        ensure!(current, "Playback changed");
        #[cfg(test)]
        let url = if self.base.starts_with("http://127.0.0.1:") {
            let mut local = Url::parse(&format!("{}/watchtime", self.base))?;
            local.set_query(url.query());
            local
        } else {
            url
        };
        let response = self
            .http
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Progress report interrupted"))?;
        ensure!(
            matches!(response.status().as_u16(), 200 | 204),
            "YouTube declined the progress report"
        );
        Ok(())
    }

    /// API clients must check the active channel and write grant first.
    pub async fn sync_progress(
        &self,
        db: &Db,
        owner: &str,
        token: &str,
        force: bool,
    ) -> Result<ReportStatus> {
        let _guard = self.sending.lock().await;
        ensure!(
            reporting(db, owner)? && library::history_enabled(db, owner)?,
            "YouTube progress sharing is off"
        );
        let time = now();
        let batch = db.with(|c| {
            c.execute(
                "DELETE FROM yt_inner_progress WHERE changed<?1",
                [time - 30 * DAY],
            )?;
            let mut q = c.prepare(
                "SELECT id,start,stop,duration,revision FROM yt_inner_progress
                WHERE owner=?1 AND sent=0 AND (attempted<?2 OR attempted>?3 OR ?4) AND changed>=?5
                ORDER BY attempted,changed LIMIT 4",
            )?;
            let rows = q.query_map(
                params![owner, time - 300000, time, force, time - 30 * DAY],
                |r| {
                    Ok(Progress {
                        id: r.get(0)?,
                        from: r.get(1)?,
                        to: r.get(2)?,
                        duration: r.get(3)?,
                        revision: r.get(4)?,
                    })
                },
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        for p in batch {
            if !reporting(db, owner)? {
                break;
            }
            let current = db.with(|c| {
                c.execute(
                    "UPDATE yt_inner_progress SET attempted=?3
                     WHERE owner=?1 AND revision=?2 AND sent=0",
                    params![owner, p.revision, now()],
                )
            })?;
            if current == 0 {
                continue;
            }
            let result = self.report_one(db, owner, token, &p).await;
            db.with(|c| {
                let tx = c.unchecked_transaction()?;
                if tx.execute(
                    "UPDATE yt_inner_progress SET sent=?3 WHERE owner=?1 AND revision=?2",
                    params![owner, p.revision, if result.is_ok() { now() } else { 0 }],
                )? > 0
                {
                    match &result {
                        Ok(_) => {
                            tx.execute("DELETE FROM kv WHERE key=?1", [ERROR])?;
                        }
                        Err(e) => {
                            tx.execute(
                                "INSERT OR REPLACE INTO kv(key,value) VALUES(?1,?2)",
                                params![ERROR, e.to_string()],
                            )?;
                        }
                    }
                }
                tx.commit()
            })?;
            if result.is_err() {
                break;
            }
        }
        let status = report_status(db)?;
        if force || status.unconfirmed > 0 {
            self.refresh_shelf(db, owner, token, Shelf::History, force)
                .await?;
        }
        report_status(db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_destination_is_bound_to_the_reported_video() {
        let p = Progress {
            id: "v12345678_A".into(),
            from: 1456,
            to: 2789,
            duration: 5000,
            revision: "example".into(),
        };
        let url = "https://s.youtube.com/api/stats/watchtime?docid=v12345678_A";
        assert_eq!(
            target(url, &p).unwrap().query().unwrap(),
            "docid=v12345678_A&st=1.456&et=2.789&cmt=2.789"
        );
        for bad in [
            url.replace("https:", "http:"),
            url.replace("s.youtube.com", "s.youtube.com.test"),
            url.replace("s.youtube.com", "a@s.youtube.com"),
            url.replace("s.youtube.com", "s.youtube.com:8443"),
            url.replace("watchtime", "playback"),
            url.replace("78_A", "78_B"),
            url.replace("docid", "other"),
            format!("{url}&docid={}", p.id),
            format!("{url}#anchor"),
            format!("{url}&st=1"),
            format!("{url}&et=2"),
            format!("{url}&access_token=test"),
            format!("{url}&cmt=3"),
        ] {
            assert!(target(&bad, &p).is_err(), "{bad}");
        }
    }
}
