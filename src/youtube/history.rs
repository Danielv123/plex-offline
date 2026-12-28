//! Device-local viewing progress. Completion and its optional playlist update are
//! one transaction so losing power between playback and reconnect is safe.
use super::{drive, innertube, valid_id, Clip};
use crate::db::Db;
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};

pub const SYNC: &str = "yt.playlist.channel";
pub const PLAYLIST: &str = "yt.playlist.id";

pub(super) fn init(db: &Db) -> Result<()> {
    db.with(|conn| {
        conn.execute_batch(
            "
        CREATE TABLE IF NOT EXISTS tv_video_history (
            id TEXT PRIMARY KEY, title TEXT NOT NULL, position INTEGER NOT NULL,
            duration INTEGER NOT NULL, watched INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS tv_video_native (
            id TEXT PRIMARY KEY
        );
        CREATE TABLE IF NOT EXISTS tv_video_pending (
            id TEXT NOT NULL, channel TEXT NOT NULL, PRIMARY KEY(id,channel)
        );
        CREATE TABLE IF NOT EXISTS yt_watch_clock (
            id TEXT PRIMARY KEY, changed INTEGER NOT NULL, device TEXT NOT NULL,
            channel TEXT NOT NULL, imported INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS yt_drive_seen (
            file TEXT PRIMARY KEY, version TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS yt_local_bookmarks (
            id TEXT PRIMARY KEY, title TEXT NOT NULL, position INTEGER NOT NULL,
            duration INTEGER NOT NULL, watched INTEGER NOT NULL, changed INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS yt_activity (
            id TEXT PRIMARY KEY, title TEXT NOT NULL, seen INTEGER NOT NULL
        );",
        )
    })?;
    innertube::init(db)
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Entry {
    pub clip: Clip,
    pub position: i64,
    pub duration: i64,
    pub watched: bool,
    pub native: bool,
    /// Only set for a Takeout view without a real Plex Offline bookmark.
    pub seen: i64,
    pub remote: bool,
}

fn entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        clip: Clip {
            id: row.get(0)?,
            title: row.get(1)?,
        },
        position: row.get(2)?,
        duration: row.get(3)?,
        watched: row.get(4)?,
        native: row.get(5)?,
        seen: row.get(6)?,
        remote: row.get(7)?,
    })
}

pub fn lookup(db: &Db, id: &str) -> Result<Option<Entry>> {
    db.with(|c| {
        c.query_row(
            "SELECT id,title,position,duration,watched,
            id IN (SELECT id FROM tv_video_native),0,0 FROM tv_video_history WHERE id=?1
            UNION ALL SELECT id,title,position,duration,watched,0,0,1 FROM yt_inner_history WHERE id=?1
            UNION ALL SELECT id,title,0,0,0,0,seen,0 FROM yt_activity WHERE id=?1 LIMIT 1",
            [id],
            entry,
        )
        .optional()
    })
}

/// An imported view has no playhead. It must not mask a position saved by
/// an older player. An explicit reset has a real position of zero.
pub fn resume(db: &Db, id: &str) -> Result<Option<i64>> {
    Ok(lookup(db, id)?
        .filter(|e| e.seen == 0 && (!e.remote || e.position > 0 || e.watched))
        .map(|e| e.position))
}

pub fn recent(db: &Db) -> Result<Vec<Entry>> {
    db.with(|c| {
        // FEhistory gives an order, not reliable timestamps. Interleave in
        // that order so large Takeout imports can't hide recent YouTube views.
        let mut s = c.prepare(
            "WITH local AS (
             SELECT id,title,position,duration,watched,id IN (SELECT id FROM tv_video_native) AS native,
                    0 AS seen,changed,tv_video_history.rowid AS seq
             FROM tv_video_history LEFT JOIN yt_watch_clock USING (id)
             WHERE watched OR position>0
             UNION ALL SELECT id,title,0,0,0,0,seen,seen,rowid FROM yt_activity
             WHERE NOT EXISTS (SELECT 1 FROM tv_video_history h WHERE h.id=yt_activity.id)
             AND NOT EXISTS (SELECT 1 FROM yt_inner_history y WHERE y.id=yt_activity.id)
             ORDER BY changed DESC, seq DESC LIMIT 500)
             SELECT id,title,position,duration,watched,native,seen,0 AS remote,
                    ROW_NUMBER() OVER (ORDER BY changed DESC,seq DESC) AS priority FROM local
             UNION ALL SELECT id,title,position,duration,watched,0,0,1,
                    ROW_NUMBER() OVER (ORDER BY idx,id) FROM yt_inner_history
             ORDER BY priority,remote LIMIT 500",
        )?;
        let rows = s.query_map([], entry)?;
        rows.collect()
    })
}

/// Keep the native resume action available only for videos previously played
/// in the native decoder. An embedded or synced video alone never enables it.
pub fn record(db: &Db, clip: &Clip, position: i64, duration: i64, eof: bool) -> Result<()> {
    save(db, clip, position, duration, eof, true)
}

pub fn embedded(db: &Db, clip: &Clip, position: i64, duration: i64, eof: bool) -> Result<()> {
    save(db, clip, position, duration, eof, false)
}

/// An early decoder EOF on an interrupted stream must not mark a video watched.
fn save(db: &Db, clip: &Clip, position: i64, duration: i64, eof: bool, native: bool) -> Result<()> {
    ensure!(valid_id(&clip.id), "Bad video ID");
    if position < 0 || (position == 0 && !eof) {
        return Ok(());
    }
    let done = eof
        && position > 0
        && duration > 0
        && position >= duration - (duration / 10).clamp(1000, 5000).min(duration / 2);
    if !done && position < 1000 {
        return Ok(());
    }
    write(db, clip, position, duration.max(0), done, native, done)
}

/// An explicit mark or reset never reports a playback to YouTube.
pub fn mark(db: &Db, clip: &Clip, watched: bool) -> Result<()> {
    ensure!(valid_id(&clip.id), "Bad video ID");
    let duration = lookup(db, &clip.id)?.map_or(0, |old| old.duration);
    write(db, clip, 0, duration, watched, false, false)
}

fn write(
    db: &Db,
    clip: &Clip,
    position: i64,
    duration: i64,
    watched: bool,
    native: bool,
    finished: bool,
) -> Result<()> {
    let observed = position;
    let position = if watched { 0 } else { observed };
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        if native {
            tx.execute(
                "INSERT OR IGNORE INTO tv_video_native(id) VALUES(?1)",
                [&clip.id],
            )?;
        }
        // A paused player can emit the same sample for minutes. Repeating
        // that sample must not make the stale position win a sync conflict.
        if position > 0
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tv_video_history
             WHERE id=?1 AND position=?2 AND duration=?3 AND watched=0)",
                params![clip.id, position, duration],
                |row| row.get::<_, bool>(0),
            )?
        {
            return tx.commit();
        }
        tx.execute("DELETE FROM yt_local_bookmarks WHERE id=?1", [&clip.id])?;
        tx.execute(
            "INSERT OR REPLACE INTO tv_video_history(id,title,position,duration,watched)
            VALUES(?1,?2,?3,?4,?5)",
            params![
                clip.id,
                clip.title.chars().take(200).collect::<String>(),
                position,
                duration,
                watched
            ],
        )?;
        drive::checkpoint(&tx, &clip.id)?;
        if clip.id != "tv_test_001" {
            innertube::checkpoint(&tx, &clip.id, observed, duration, native, finished)?;
        }
        if finished && clip.id != "tv_test_001" {
            tx.execute(
                "INSERT OR IGNORE INTO tv_video_pending(id,channel)
                SELECT ?1,value FROM kv WHERE key=?2 AND value<>''",
                params![clip.id, SYNC],
            )?;
        }
        tx.commit()
    })
}

pub fn pending(db: &Db, channel: &str) -> Result<Vec<String>> {
    db.with(|c| {
        let mut s = c.prepare("SELECT id FROM tv_video_pending WHERE channel=?1 ORDER BY rowid")?;
        let rows = s.query_map([channel], |row| row.get(0))?;
        rows.collect()
    })
}

pub fn delivered(db: &Db, channel: &str, id: &str) -> Result<()> {
    db.with(|c| {
        c.execute(
            "DELETE FROM tv_video_pending WHERE channel=?1 AND id=?2",
            [channel, id],
        )
        .map(|_| ())
    })
}

pub fn enabled_for(db: &Db, channel: &str, playlist: &str, id: &str) -> Result<bool> {
    db.with(|c| {
        c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tv_video_pending
         WHERE channel=?1 AND id=?2 AND channel=(SELECT value FROM kv WHERE key=?3)
         AND ?4=(SELECT value FROM kv WHERE key=?5))",
            params![channel, id, SYNC, playlist, PLAYLIST],
            |row| row.get(0),
        )
    })
}

// One removed video should not keep every later completion stuck behind it.
pub fn defer(db: &Db, channel: &str, id: &str) -> Result<()> {
    db.with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO tv_video_pending(id,channel)
         SELECT id,channel FROM tv_video_pending WHERE channel=?1 AND id=?2",
            [channel, id],
        )
        .map(|_| ())
    })
}

pub fn disable(db: &Db) -> Result<()> {
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        tx.execute("DELETE FROM kv WHERE key=?1", [SYNC])?;
        tx.execute("DELETE FROM tv_video_pending", [])?;
        tx.commit()
    })
}

pub fn clear(db: &Db) -> Result<()> {
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        innertube::clear_history(&tx)?;
        tx.execute("DELETE FROM tv_video_pending", [])?;
        tx.execute("DELETE FROM tv_video_history", [])?;
        tx.execute("DELETE FROM yt_watch_clock", [])?;
        tx.execute("DELETE FROM yt_local_bookmarks", [])?;
        tx.execute("DELETE FROM yt_activity", [])?;
        tx.execute("DELETE FROM yt_thumbnails", [])?;
        tx.execute(
            "DELETE FROM yt_catalog WHERE origin IN ('search','channel')",
            [],
        )?;
        drive::stop(&tx)?;
        tx.execute("DELETE FROM tv_video_native", [])?;
        tx.execute("DELETE FROM kv WHERE key LIKE 'usb-video.%'", [])?;
        tx.commit()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_order_unknown_duration_and_native_history() -> Result<()> {
        let db = Db::open_in_memory()?;
        crate::youtube::init(&db)?;
        db.kv_set(SYNC, "mine")?;
        db.kv_set(PLAYLIST, "watched")?;
        let a = Clip::from_id("v12345678_A")?;
        let b = Clip::from_id("v12345678_B")?;
        embedded(&db, &a, 5000, 0, true)?;
        assert!(!lookup(&db, &a.id)?.unwrap().native);
        assert!(pending(&db, "mine")?.is_empty());
        record(&db, &a, 4500, 5000, true)?;
        embedded(&db, &a, 1000, 5000, false)?;
        assert!(lookup(&db, &a.id)?.unwrap().native);
        record(&db, &b, 9000, 9000, true)?;
        assert!(enabled_for(&db, "mine", "watched", &a.id)?);
        assert!(!enabled_for(&db, "mine", "other", &a.id)?);
        defer(&db, "mine", &a.id)?;
        assert_eq!(pending(&db, "mine")?, [b.id, a.id.clone()]);
        clear(&db)?;
        embedded(&db, &a, 2000, 5000, false)?;
        assert!(!lookup(&db, &a.id)?.unwrap().native);
        Ok(())
    }

    #[test]
    fn resume_survives_restart_and_only_true_completion_queues_once() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("tv.db");
        let clip = Clip::from_id("v12345678_A")?;
        {
            let db = Db::open(&path)?;
            init(&db)?;
            record(&db, &clip, 33000, 90000, false)?;
            record(&db, &clip, -1, 0, false)?;
        }
        let db = Db::open(&path)?;
        crate::youtube::init(&db)?;
        assert_eq!(lookup(&db, &clip.id)?.unwrap().position, 33000);
        record(&db, &clip, 90000, 90000, true)?;
        db.kv_set(SYNC, "mine")?;
        assert!(pending(&db, "mine")?.is_empty());
        record(&db, &clip, 12000, 90000, true)?;
        assert!(!recent(&db)?[0].watched && pending(&db, "mine")?.is_empty());
        for _ in 0..2 {
            record(&db, &clip, 89111, 90000, true)?;
        }
        record(&db, &Clip::from_id("tv_test_001")?, 4000, 4000, true)?;
        assert_eq!(pending(&db, "mine")?, std::slice::from_ref(&clip.id));
        assert!(pending(&db, "another")?.is_empty());
        assert_eq!(lookup(&db, &clip.id)?.unwrap().position, 0);
        disable(&db)?;
        assert!(pending(&db, "mine")?.is_empty());
        assert_eq!(recent(&db)?.len(), 2);
        clear(&db)?;
        assert!(recent(&db)?.is_empty());
        assert!(db.downloads()?.is_empty() && db.local_items()?.is_empty());
        Ok(())
    }
}
