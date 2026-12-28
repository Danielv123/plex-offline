//! Optional watch-state exchange via Google's private app-data folder. Each
//! installation writes only its own file, so overlapping offline edits never
//! need a read/modify/write of someone else's file.
use super::{now, valid_channel, valid_id, Api};
use crate::db::Db;
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

pub const SCOPE: &str = "https://www.googleapis.com/auth/drive.appdata";
pub const ENABLED: &str = "yt.drive.channel";
pub const STATUS: &str = "yt.drive.status";
const DEVICE: &str = "yt.drive.device";
const DIRTY: &str = "yt.drive.dirty";
const CONFIRMED: &str = "yt.drive.confirmed";
const LIMIT: usize = 500;
const MAX_VIDEO_MS: i64 = 604_800_000;

pub fn enabled(db: &Db, channel: &str) -> Result<bool> {
    Ok(valid_channel(channel) && db.kv_get(ENABLED)?.as_deref() == Some(channel))
}

pub fn pending(db: &Db) -> Result<bool> {
    Ok(db.kv_get(DIRTY)?.is_some())
}

/// Fresh consent starts at the next play. Earlier local-only history stays local.
pub fn enable(db: &Db, channel: &str) -> Result<()> {
    ensure!(valid_channel(channel), "Invalid YouTube channel");
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO kv(key,value) VALUES(?1,?2)",
            params![DEVICE, Uuid::new_v4().to_string()],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO kv(key,value) VALUES(?1,?2)",
            params![ENABLED, channel],
        )?;
        tx.commit()
    })?;
    ensure!(
        enabled(db, channel)?,
        "Disconnect the previous account first"
    );
    Ok(())
}

pub(super) fn stop(c: &Connection) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM kv WHERE key IN (?1,?2,?3,?4)",
        params![ENABLED, DIRTY, STATUS, CONFIRMED],
    )?;
    c.execute("DELETE FROM yt_drive_seen", [])?;
    c.execute("UPDATE yt_watch_clock SET channel='' WHERE imported=0", [])?;
    Ok(())
}

pub fn disable(db: &Db, disconnect: bool) -> Result<()> {
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        stop(&tx)?;
        if disconnect {
            tx.execute("DELETE FROM tv_video_history WHERE id IN (SELECT id FROM yt_watch_clock WHERE imported=1)", [])?;
            tx.execute("DELETE FROM yt_watch_clock WHERE imported=1", [])?;
            tx.execute("INSERT OR REPLACE INTO tv_video_history(id,title,position,duration,watched)
                SELECT id,title,position,duration,watched FROM yt_local_bookmarks", [])?;
            tx.execute("INSERT OR REPLACE INTO yt_watch_clock(id,changed,device,channel,imported)
                SELECT id,changed,'','',0 FROM yt_local_bookmarks", [])?;
            tx.execute("DELETE FROM yt_local_bookmarks", [])?;
        }
        tx.commit()
    })
}

pub(super) fn checkpoint(tx: &Connection, id: &str) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO yt_watch_clock(id,changed,device,channel,imported)
        SELECT ?1,MAX(?2,COALESCE((SELECT changed+1 FROM yt_watch_clock WHERE id=?1),0)),
        COALESCE((SELECT value FROM kv WHERE key=?3),''),
        COALESCE((SELECT value FROM kv WHERE key=?4),''),0",
        params![id, now(), DEVICE, ENABLED],
    )?;
    if id != "tv_test_001" {
        tx.execute(
            "INSERT OR REPLACE INTO kv(key,value)
            SELECT ?1,?2 WHERE EXISTS(SELECT 1 FROM kv WHERE key=?3)",
            params![DIRTY, Uuid::new_v4().to_string(), ENABLED],
        )?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone)]
struct Progress {
    id: String,
    title: String,
    position: i64,
    duration: i64,
    watched: bool,
    changed: i64,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u8,
    channel: String,
    device: String,
    entries: Vec<Progress>,
}

impl Snapshot {
    fn matches(&self, channel: &str, device: &str) -> bool {
        self.version == 1
            && self.channel == channel
            && self.device == device
            && self.entries.len() <= LIMIT
    }

    // Re-enabling sync should preserve this installation's already published
    // rows. Only new opt-in checkpoints can contribute fresh records.
    fn retain_published(&mut self, previous: Snapshot) {
        self.entries
            .extend(previous.entries.into_iter().filter(Progress::valid));
        self.entries
            .sort_unstable_by(|a, b| b.changed.cmp(&a.changed).then_with(|| a.id.cmp(&b.id)));
        let mut seen = std::collections::HashSet::new();
        self.entries.retain(|e| seen.insert(e.id.clone()));
        self.entries.truncate(LIMIT);
    }
}

impl Progress {
    fn valid(&self) -> bool {
        valid_id(&self.id)
            && self.id != "tv_test_001"
            && (1..=now() + 300_000).contains(&self.changed)
            && (0..=MAX_VIDEO_MS).contains(&self.position)
            && (0..=MAX_VIDEO_MS).contains(&self.duration)
            && (!self.watched || self.position == 0)
            && self.title.len() <= 800
    }
}

fn snapshot(db: &Db, channel: &str, device: &str) -> Result<Snapshot> {
    let entries = db.with(|c| {
        let mut q = c.prepare(
            "SELECT id,title,position,duration,watched,changed
            FROM tv_video_history JOIN yt_watch_clock USING(id)
            WHERE channel=?1 AND device=?2 AND imported=0 AND id<>'tv_test_001'
            ORDER BY changed DESC,id LIMIT ?3",
        )?;
        let rows = q.query_map(params![channel, device, LIMIT as i64], |r| {
            Ok(Progress {
                id: r.get(0)?,
                title: r.get(1)?,
                position: r.get(2)?,
                duration: r.get(3)?,
                watched: r.get(4)?,
                changed: r.get(5)?,
            })
        })?;
        rows.collect()
    })?;
    Ok(Snapshot {
        version: 1,
        channel: channel.into(),
        device: device.into(),
        entries,
    })
}

fn merge(db: &Db, channel: &str, device: &str, file: &File, data: Snapshot) -> Result<usize> {
    ensure!(data.matches(channel, device), "Invalid watch data");
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM kv WHERE key=?1 AND value=?2)", params![ENABLED,channel], |r|r.get::<_,bool>(0))? {
            return Ok(0)
        }
        let mut changed = 0;
        for e in data.entries.into_iter().filter(Progress::valid) {
            // Preserve actual local progress underneath a newer remote entry.
            // A disconnect removes the overlay, a new local play replaces it.
            // Older TV bookmarks have no clock row. Treat them as local and
            // older than any synced entry without making them uploadable.
            tx.execute("INSERT OR IGNORE INTO yt_local_bookmarks(id,title,position,duration,watched,changed)
                SELECT id,title,position,duration,watched,COALESCE(changed,0)
                FROM tv_video_history LEFT JOIN yt_watch_clock USING(id)
                WHERE id=?1 AND (changed IS NULL OR (imported=0 AND (changed,device)<(?2,?3)))",
                params![e.id,e.changed,device])?;
            // A later explicit replay/reset can move backwards. Device id breaks
            // equal-millisecond ties deterministically on both peers.
            let n = tx.execute("INSERT INTO yt_watch_clock(id,changed,device,channel,imported)
                VALUES(?1,?2,?3,?4,1) ON CONFLICT(id) DO UPDATE
                SET changed=excluded.changed,device=excluded.device,channel=excluded.channel,imported=1
                WHERE (changed,device)<(excluded.changed,excluded.device)",
                params![e.id,e.changed,device,channel])?;
            if n > 0 {
                tx.execute("INSERT OR REPLACE INTO tv_video_history(id,title,position,duration,watched)
                    VALUES(?1,?2,?3,?4,?5)", params![e.id,e.title,e.position,e.duration,e.watched])?;
                changed+=1;
            }
        }
        tx.execute("INSERT OR REPLACE INTO yt_drive_seen(file,version) VALUES(?1,?2)",params![file.id,file.version])?;
        tx.commit()?;
        Ok(changed)
    })
}

#[derive(Deserialize)]
struct File {
    id: String,
    name: String,
    version: String,
}

impl File {
    fn device(&self, prefix: &str) -> Option<String> {
        if self.id.is_empty()
            || self.id.len() > 256
            || !self
                .id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return None;
        }
        let id = self.name.strip_prefix(prefix)?.strip_suffix(".json")?;
        let uuid = Uuid::parse_str(id).ok()?.to_string();
        (id == uuid).then_some(uuid)
    }
}

/// The shell serializes sync, consent changes and disconnect. Network failure
/// leaves the revision dirty, including a lost response to file creation.
pub async fn sync(db: &Db, api: &Api, channel: &str, token: &str) -> Result<usize> {
    ensure!(enabled(db, channel)?, "Enable device sync first");
    let device = db.kv_get(DEVICE)?.context("Missing sync identity")?;
    let prefix = format!("plex-offline-watch-1-{channel}-");
    let query = format!("trashed = false and name contains '{prefix}'");
    let mut page = String::new();
    let mut own = None;
    let mut changes = 0;
    let mut missed = false;
    for _ in 0..10 {
        let mut args = vec![
            ("spaces", "appDataFolder"),
            ("q", query.as_str()),
            ("pageSize", "100"),
            ("fields", "nextPageToken,files(id,name,version)"),
        ];
        if !page.is_empty() {
            args.push(("pageToken", &page));
        }
        let list = api
            .send(
                api.http
                    .get(format!("{}/drive/v3/files", api.drive))
                    .query(&args),
                token,
            )
            .await?;
        let files: Vec<File> =
            serde_json::from_value(list["files"].clone()).context("Invalid Drive listing")?;
        for file in files {
            let Some(peer) = file.device(&prefix) else {
                continue;
            };
            if peer == device {
                own = Some(file.id);
                continue;
            }
            let known: Option<String> = db.with(|c| {
                c.query_row(
                    "SELECT version FROM yt_drive_seen WHERE file=?1",
                    [&file.id],
                    |r| r.get(0),
                )
                .optional()
            })?;
            if known.as_deref() == Some(&file.version) {
                continue;
            }
            let Ok(data) = read_file(api, token, &file.id).await else {
                // One interrupted or corrupt peer must not block other peers
                // or our upload. Leave its version unacknowledged for retry.
                missed = true;
                continue;
            };
            if !data.matches(channel, &peer) {
                missed = true;
                continue;
            }
            changes += merge(db, channel, &peer, &file, data)?;
        }
        let Some(next) = list["nextPageToken"].as_str().filter(|s| !s.is_empty()) else {
            page.clear();
            break;
        };
        ensure!(next != page && next.len() < 4096, "Invalid Drive listing");
        page = next.into();
    }
    ensure!(page.is_empty(), "Too many watch files");
    if let Some(dirty) = db.kv_get(DIRTY)? {
        let mut data = snapshot(db, channel, &device)?;
        if let Some(id) = &own {
            let previous = match db.kv_get(CONFIRMED)? {
                Some(json) => serde_json::from_str(&json)?,
                None => read_file(api, token, id).await?,
            };
            ensure!(
                previous.matches(channel, &device),
                "Incorrect Drive watch file"
            );
            data.retain_published(previous);
        }
        ensure!(enabled(db, channel)?, "Device sync is off");
        let request = match own {
            Some(id) => api
                .http
                .patch(format!(
                    "{}/upload/drive/v3/files/{id}?uploadType=media&fields=id",
                    api.drive
                ))
                .json(&data),
            None => {
                let boundary = Uuid::new_v4().simple().to_string();
                let meta = json!({"name":format!("{prefix}{device}.json"),"parents":["appDataFolder"],"mimeType":"application/json"});
                let body=format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{boundary}\r\nContent-Type: application/json\r\n\r\n{}\r\n--{boundary}--\r\n",serde_json::to_string(&data)?);
                api.http
                    .post(format!(
                        "{}/upload/drive/v3/files?uploadType=multipart&fields=id",
                        api.drive
                    ))
                    .header(
                        "Content-Type",
                        format!("multipart/related; boundary={boundary}"),
                    )
                    .body(body)
            }
        };
        let response: Value = api.send(request, token).await?;
        ensure!(
            response["id"].as_str().is_some_and(|v| !v.is_empty()),
            "Drive did not confirm save"
        );
        let confirmed = serde_json::to_string(&data)?;
        db.with(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO kv(key,value) VALUES(?1,?2)",
                params![CONFIRMED, confirmed],
            )?;
            tx.execute(
                "DELETE FROM kv WHERE key=?1 AND value=?2",
                params![DIRTY, dirty],
            )?;
            tx.commit()
        })?;
    }
    ensure!(!missed, "Some watch updates could not be read");
    db.kv_set(STATUS, &now().to_string())?;
    Ok(changes)
}

async fn read_file(api: &Api, token: &str, id: &str) -> Result<Snapshot> {
    let response = api
        .send(
            api.http
                .get(format!("{}/drive/v3/files/{id}?alt=media", api.drive)),
            token,
        )
        .await?;
    serde_json::from_value(response).context("Unreadable watch data")
}
