//! A durable single-worker USB queue. Only the format IDs and lengths survive a
//! restart. Expiring URLs and headers are fetched again for each attempt.
use super::{
    Clip, Service, history,
    media::{self, Interrupted, Track},
};
use crate::{
    storage::{self, Drive},
    videos::Video,
};
use anyhow::{Context, Result, bail, ensure};
use plex_offline_core::{
    app::{App, system},
    db::Db,
    download::network,
};
use rusqlite::{OptionalExtension, params};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug)]
pub struct Job {
    pub clip: Clip,
    pub state: String,
    pub bytes: u64,
    pub total: u64,
    pub height: u16,
    pub error: String,
    key: String,
    identity: String,
    attempts: u32,
    pub waiting: bool,
}

pub fn init(db: &Db) -> Result<()> {
    db.with(|c| {
        c.execute_batch(
            "
        CREATE TABLE IF NOT EXISTS tv_video_jobs (
            id TEXT PRIMARY KEY, title TEXT NOT NULL, state TEXT NOT NULL,
            bytes INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0,
            height INTEGER NOT NULL, error TEXT NOT NULL DEFAULT '',
            file_key TEXT NOT NULL UNIQUE, identity TEXT NOT NULL DEFAULT '',
            retry_at INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0
        );
        UPDATE tv_video_jobs SET state='queued' WHERE state='active';
        UPDATE tv_video_jobs SET state='paused' WHERE state='pausing';",
        )?;
        if !c.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tv_video_jobs') WHERE name='retry_at')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            let tx = c.unchecked_transaction()?;
            tx.execute_batch(
                "ALTER TABLE tv_video_jobs ADD COLUMN retry_at INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE tv_video_jobs ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;",
            )?;
            tx.commit()?;
        }
        Ok(())
    })
}

pub fn list(db: &Db) -> Result<Vec<Job>> {
    db.with(|c| {
        let mut s = c.prepare(
            "SELECT id,title,state,bytes,total,height,error,file_key,identity,attempts,
                retry_at BETWEEN unixepoch()+1 AND unixepoch()+900
            FROM tv_video_jobs ORDER BY rowid",
        )?;
        s.query_map([], |r| {
            Ok(Job {
                clip: Clip {
                    id: r.get(0)?,
                    title: r.get(1)?,
                },
                state: r.get(2)?,
                bytes: r.get::<_, i64>(3)?.max(0) as u64,
                total: r.get::<_, i64>(4)?.max(0) as u64,
                height: r.get(5)?,
                error: r.get(6)?,
                key: r.get(7)?,
                identity: r.get(8)?,
                attempts: r.get(9)?,
                waiting: r.get(10)?,
            })
        })?
        .collect()
    })
}

pub fn has_jobs(db: &Db) -> Result<bool> {
    db.with(|c| {
        c.query_row("SELECT EXISTS(SELECT 1 FROM tv_video_jobs)", [], |r| {
            r.get(0)
        })
    })
}

pub fn enqueue(app: &App, clip: &Clip, height: u16) -> Result<()> {
    ensure!(
        app.platform.media_available(),
        "Select a writable USB drive first"
    );
    ensure!(
        super::valid_id(&clip.id) && matches!(height, 360 | 720 | 1080),
        "Invalid video"
    );
    let changed = app.db.with(|c| {
        c.execute(
            "INSERT OR IGNORE INTO tv_video_jobs
        (id,title,state,height,file_key) VALUES(?1,?2,'queued',?3,?4)",
            params![
                clip.id,
                clip.title,
                height,
                Uuid::new_v4().simple().to_string()
            ],
        )
    })?;
    ensure!(changed == 1, "Already in downloads");
    Ok(())
}

pub fn pause(db: &Db, id: &str, pause: bool) -> Result<()> {
    let sql = if pause {
        "UPDATE tv_video_jobs SET state=CASE state WHEN 'active' THEN 'pausing' ELSE 'paused' END
            WHERE id=?1 AND state IN ('active','queued')"
    } else {
        "UPDATE tv_video_jobs SET state='queued',error='',attempts=0,retry_at=0
            WHERE id=?1 AND state IN ('paused','failed')"
    };
    ensure!(
        db.with(|c| c.execute(sql, [id]))? == 1,
        "Download changed. Refresh the list."
    );
    Ok(())
}

fn directory(db: &Db, drives: &[Drive], create: bool) -> Result<(PathBuf, PathBuf)> {
    let disk = storage::active(db, drives)?.context("Reconnect the selected USB drive")?;
    let dir = PathBuf::from(db.settings()?.media_dir).join("YouTube");
    if create {
        ensure!(disk.writable, "USB drive is read-only");
        if !dir.try_exists()? {
            fs::create_dir(&dir)?;
        }
    }
    ensure!(
        dir.symlink_metadata()?.is_dir() && dir.canonicalize()? == dir,
        "The video directory is unavailable"
    );
    Ok((disk.root.clone(), dir))
}

fn length(path: &Path) -> Result<u64> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => Ok(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        _ => bail!("Unexpected USB file"),
    }
}

fn check_drive(db: &Db, dir: &Path) -> Result<()> {
    ensure!(
        directory(db, &storage::drives()?, false)?.1 == dir,
        "Reconnect USB"
    );
    Ok(())
}

fn remove_file(path: &Path) -> Result<()> {
    length(path)?;
    match fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => Ok(other?),
    }
}

impl Job {
    fn path(&self, dir: &Path, suffix: &str) -> Result<PathBuf> {
        ensure!(
            self.key.len() == 32 && self.key.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid download"
        );
        Ok(dir.join(format!("{}.{suffix}", self.key)))
    }

    pub fn video(&self, db: &Db, drives: &[Drive]) -> Result<Video> {
        let (drive, dir) = directory(db, drives, false)?;
        let path = self.path(&dir, "mp4")?;
        let size = length(&path)?;
        ensure!(
            self.ready() && size > 0 && size == self.bytes,
            "USB video unavailable"
        );
        Ok(Video {
            path,
            drive,
            title: self.clip.title.clone(),
            id: self.clip.id.clone(),
            size: size.try_into()?,
            position: history::lookup(db, &self.clip.id)?.map_or(0, |e| e.position),
        })
    }

    pub fn ready(&self) -> bool {
        self.state == "ready"
    }

    pub fn remove(&self, db: &Db, drives: &[Drive]) -> Result<()> {
        ensure!(
            matches!(self.state.as_str(), "paused" | "ready" | "failed"),
            "Pause the download first"
        );
        let (_, dir) = directory(db, drives, true)?;
        for suffix in ["v.part", "a.part", "merge.part", "mp4"] {
            remove_file(&self.path(&dir, suffix)?)?;
        }
        db.with(|c| c.execute("DELETE FROM tv_video_jobs WHERE file_key=?1", [&self.key]))?;
        Ok(())
    }
}

fn space(app: &App, path: &Path, need: u64) -> Result<()> {
    let reserve = app.settings().min_free_space_mb.saturating_mul(1024 * 1024);
    let free = system::free_space(path).context("Cannot check USB space")?;
    ensure!(free >= need.saturating_add(reserve), "Not enough USB space");
    Ok(())
}

fn checkpoint(db: &Db, job: &Job, done: u64) -> Result<()> {
    let done = i64::try_from(done)?;
    db.with(|c| {
        c.execute(
            "UPDATE tv_video_jobs SET bytes=?2 WHERE file_key=?1",
            params![job.key, done],
        )
    })?;
    Ok(())
}

async fn transfer(
    app: &App,
    client: &reqwest::Client,
    job: &Job,
    track: &Track,
    path: &Path,
    base: u64,
    cancel: &CancellationToken,
) -> Result<()> {
    let size = track.size.context("Unknown track length")?;
    let mut offset = length(path)?;
    ensure!(offset <= size, "Partial video is larger than expected");
    let mut file = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(offset == 0 && !path.exists())
        .open(path)
        .await?;
    // Keep ownership of the file outside the cancellable section. Tokio may
    // still have a buffered write when the user presses Pause or changes apps.
    let download = async {
        // Compare the tail on a new attempt, even when the server reports the same length.
        if offset > 0 {
            let start = offset.saturating_sub(4096);
            file.seek(std::io::SeekFrom::Start(start)).await?;
            let mut tail = vec![0u8; (offset - start) as usize];
            file.read_exact(&mut tail).await?;
            let (mut remote, _) = track.range(client, start, offset - 1).await?;
            let mut i = 0;
            while let Some(chunk) = remote
                .chunk()
                .await
                .map_err(|_| Interrupted("Resume check interrupted"))?
            {
                ensure!(
                    tail.get(i..i + chunk.len()) == Some(chunk.as_ref()),
                    "Video changed. Remove the partial download."
                );
                i += chunk.len();
            }
            if i != tail.len() {
                return Err(Interrupted("Resume check interrupted").into());
            }
        }
        checkpoint(&app.db, job, base + offset)?;
        let mut last = tokio::time::Instant::now();
        while offset < size {
            let end = (offset + 2 * 1024 * 1024 - 1).min(size - 1);
            space(app, path, end - offset + 1)?;
            let (mut response, _) = track.range(client, offset, end).await?;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| Interrupted("Download interrupted"))?
            {
                ensure!(
                    chunk.len() as u64 <= end + 1 - offset,
                    "Invalid video length"
                );
                ensure!(
                    app.downloads
                        .bandwidth_limiter()
                        .acquire(chunk.len(), &app.shutdown)
                        .await,
                    "Stopping"
                );
                file.write_all(&chunk).await?;
                offset += chunk.len() as u64;
                if last.elapsed() >= Duration::from_secs(1) {
                    file.flush().await?;
                    checkpoint(&app.db, job, base + offset)?;
                    last = tokio::time::Instant::now();
                }
            }
            if offset != end + 1 {
                return Err(Interrupted("Incomplete video range").into());
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(()),
        result = download => result,
    };
    file.flush().await?;
    file.sync_all().await?;
    let bytes = file.metadata().await?.len();
    checkpoint(&app.db, job, base + bytes)?;
    result?;
    ensure!(!cancel.is_cancelled() && bytes == size, "Transfer stopped");
    Ok(())
}

async fn download(service: &Service, job: &Job, cancel: &CancellationToken) -> Result<()> {
    let app = &service.app;
    let db = &app.db;
    let (_, dir) = directory(db, &storage::drives()?, true)?;
    let output = job.path(&dir, "mp4")?;
    let video = job.path(&dir, "v.part")?;
    let audio = job.path(&dir, "a.part")?;
    let combined = job.path(&dir, "merge.part")?;
    if length(&output)? == 0 {
        let mut result = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            r = media::resolve(&service.runtime, &job.clip.id, job.height, true) => r?,
        };
        let mut total = 0u64;
        let mut identity = String::new();
        for track in &mut result.tracks {
            let size = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                r = track.measure(&service.http) => r?,
            };
            total = total.checked_add(size).context("Video too large")?;
            identity.push_str(&format!("{}:{size};", track.format));
        }
        let stored_size = i64::try_from(total)?;
        ensure!(
            job.identity.is_empty() || job.identity == identity,
            "Video format changed. Remove the partial download."
        );
        db.with(|c| {
            c.execute(
                "UPDATE tv_video_jobs SET title=?2,total=?3,identity=?4 WHERE file_key=?1",
                params![job.key, result.title, stored_size, identity],
            )
        })?;
        check_drive(db, &dir)?;
        let mut need = total
            .saturating_sub(length(&video)?)
            .saturating_sub(length(&audio)?);
        if result.tracks.len() == 2 {
            remove_file(&combined)?;
            need = need.saturating_add(total);
        }
        space(app, &dir, need)?;
        transfer(
            app,
            &service.http,
            job,
            &result.tracks[0],
            &video,
            0,
            cancel,
        )
        .await?;
        check_drive(db, &dir)?;
        if let Some(second) = result.tracks.get(1) {
            transfer(
                app,
                &service.http,
                job,
                second,
                &audio,
                length(&video)?,
                cancel,
            )
            .await?;
            check_drive(db, &dir)?;
            space(app, &dir, total)?;
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                r = media::merge(&service.runtime, &video, &audio, &combined) => r?,
            }
            check_drive(db, &dir)?;
            ensure!(length(&combined)? > 0, "Empty MP4 output");
            fs::File::open(&combined)?.sync_all()?;
            fs::rename(&combined, &output)?;
        } else {
            fs::rename(&video, &output)?;
        }
    }
    // A crash after the atomic rename only needs the DB update and part cleanup.
    let bytes = i64::try_from(length(&output)?)?;
    ensure!(
        bytes > 0 && directory(db, &storage::drives()?, false)?.1 == dir,
        "Reconnect USB"
    );
    remove_file(&video)?;
    remove_file(&audio)?;
    db.with(|c| {
        c.execute(
            "UPDATE tv_video_jobs SET state='ready',bytes=?2,total=?2,error='',attempts=0,retry_at=0 WHERE file_key=?1",
            params![job.key, bytes],
        )
    })?;
    Ok(())
}

fn allowed(app: &App) -> bool {
    app.platform.media_available()
        && network::block_reason(app.settings().wifi_only, app.downloads.network()).is_none()
        && app.downloads.active_ids().is_empty()
}

fn still_running(db: &Db, job: &Job) -> Result<bool> {
    Ok(db
        .with(|c| {
            c.query_row(
                "SELECT state FROM tv_video_jobs WHERE file_key=?1",
                [&job.key],
                |r| r.get::<_, String>(0),
            )
            .optional()
        })?
        .as_deref()
        == Some("active"))
}

async fn work(service: &Service, job: &Job) -> Result<()> {
    let app = &service.app;
    let db = &app.db;
    if db.with(|c| {
        c.execute(
            "UPDATE tv_video_jobs SET state='active',retry_at=0,error='' WHERE file_key=?1 AND state='queued'",
            [&job.key],
        )
    })? == 0
    {
        return Ok(());
    }
    let cancel = app.shutdown.child_token();
    let result = {
        let task = download(service, job, &cancel);
        tokio::pin!(task);
        loop {
            tokio::select! {
                _ = app.shutdown.cancelled() => {
                    let _ = task.await;
                    break None;
                },
                r = &mut task => break r.err(),
                _ = sleep(Duration::from_millis(400)) => {
                    if !still_running(db, job)? || !allowed(app) || service.streaming() {
                        cancel.cancel();
                        let _ = task.await;
                        break None;
                    }
                }
            }
        }
    };
    finish_attempt(
        db,
        job,
        result.filter(|_| !cancel.is_cancelled() && allowed(app)),
    )
}

fn finish_attempt(db: &Db, job: &Job, result: Option<anyhow::Error>) -> Result<()> {
    let delay = if result.as_ref().is_some_and(|e| e.is::<Interrupted>()) {
        [15, 60, 300, 900]
            .get(job.attempts as usize)
            .copied()
            .unwrap_or(0)
    } else {
        0
    };
    let error = result.as_ref().map(super::safe_error).unwrap_or_default();
    db.with(|c| {
        c.execute(
            "UPDATE tv_video_jobs SET state=CASE
        WHEN state='pausing' THEN 'paused' WHEN ?2='' OR ?3>0 THEN 'queued' ELSE 'failed' END,
        retry_at=CASE WHEN ?3>0 THEN unixepoch()+?3 ELSE 0 END,
        attempts=attempts+CASE WHEN ?3>0 THEN 1 ELSE 0 END,
        error=CASE WHEN state='pausing' THEN '' ELSE ?2 END
        WHERE file_key=?1 AND state IN ('active','pausing')",
            params![job.key, error, delay],
        )
    })?;
    Ok(())
}

pub async fn run(service: Arc<Service>) {
    loop {
        let app = &service.app;
        if app.shutdown.is_cancelled() {
            break;
        }
        if !service.streaming()
            && allowed(app)
            && let Ok(jobs) = list(&app.db)
            && let Some(job) = jobs.iter().find(|j| j.state == "queued" && !j.waiting)
        {
            service.set_downloading(true);
            if work(&service, job).await.is_err() {
                log::warn!("Unable to update the video queue");
            }
            service.set_downloading(false);
        }
        tokio::select! {
            _ = app.shutdown.cancelled() => break,
            _ = sleep(Duration::from_secs(1)) => {}
        }
    }
}
