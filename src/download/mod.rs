//! Resumable download engine.
//!
//! - `transfer`: one HTTP file into `<final>.part` with Range resume, validator checks,
//!   periodic fsync, atomic rename. Independent of App/Plex (tested against a mock PMS).
//! - `naming`: Windows-safe Plex-style file layout.
//! - `limiter`: global bandwidth token bucket.
//! - this file: `DownloadManager` – queue/priority, scheduler loop, retries with per-server and
//!   per-item backoff, pause/resume/remove, startup reconciliation.
//!
//! Durability model: the `.part` file on disk is the source of truth for resume. The db holds
//! state + the last fsync'ed byte count (display, and a power-loss guard, see `TransferJob`).
pub mod limiter;
pub mod naming;
pub mod route;
mod segmented;
#[cfg(test)]
mod tests;
pub mod transfer;

use crate::app::App;
use crate::model::*;
use anyhow::{Context, Result};
use futures::future::BoxFuture;
use limiter::RateLimiter;
use rusqlite::{params, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use transfer::{Observer, TransferConfig, TransferError, TransferJob};

/// Error text prefix of downloads paused because of low disk space / disk full (auto-resumed).
pub const LOW_SPACE_PREFIX: &str = "Paused: ";

/// Priority layout: `group * GROUP + season * 10000 + episode`. A group is a show (all its
/// queued episodes share it) or a single movie/manual item; groups are in insertion order.
pub const GROUP: i64 = 10_000_000;

/// Where to fetch a part from.
#[derive(Clone, Debug)]
pub struct Endpoint {
    pub base_url: String,
    pub token: String,
    pub client_id: String,
}

/// What the manager needs from Plex. The real implementation uses `app.plex`; tests inject a
/// mock (see `DownloadManager::set_backend`).
pub trait Backend: Send + Sync {
    fn endpoint<'a>(
        &'a self,
        app: &'a Arc<App>,
        server_id: &'a str,
    ) -> BoxFuture<'a, Result<Endpoint>>;
    /// Fresh item metadata (part key, size, ...).
    fn details<'a>(&'a self, app: &'a Arc<App>, r: &'a ItemRef) -> BoxFuture<'a, Result<Item>>;
    /// Forget the cached connection so the next `endpoint` re-probes (another URI may win).
    fn invalidate(&self, app: &Arc<App>, server_id: &str);
    /// Small resource (thumb).
    fn fetch_bytes<'a>(
        &'a self,
        app: &'a Arc<App>,
        server_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u8>>>;
    /// Ask the server whether the item's file exists on its disk (diagnostics for 404s).
    fn part_status<'a>(
        &'a self,
        _app: &'a Arc<App>,
        _r: &'a ItemRef,
    ) -> BoxFuture<'a, Result<Option<PartStatus>>> {
        Box::pin(async { Ok(None) })
    }
}

/// Server-side view of a media part (`/library/metadata/{rk}?checkFiles=1`).
#[derive(Clone, Debug, Default)]
pub struct PartStatus {
    pub exists: Option<bool>,
    pub accessible: Option<bool>,
    /// Path of the file on the server's disk.
    pub file: Option<String>,
}

impl PartStatus {
    /// Parse the first Media/Part of a metadata response.
    pub fn from_metadata_json(bytes: &[u8]) -> Option<PartStatus> {
        let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let p = v
            .get("MediaContainer")?
            .get("Metadata")?
            .get(0)?
            .get("Media")?
            .get(0)?
            .get("Part")?
            .get(0)?;
        let flag = |k: &str| match p.get(k)? {
            serde_json::Value::Bool(b) => Some(*b),
            serde_json::Value::Number(n) => n.as_i64().map(|n| n != 0),
            serde_json::Value::String(s) => Some(s == "1" || s == "true"),
            _ => None,
        };
        Some(PartStatus {
            exists: flag("exists"),
            accessible: flag("accessible"),
            file: p.get("file").and_then(|f| f.as_str()).map(String::from),
        })
    }
}

struct PlexBackend;

impl Backend for PlexBackend {
    fn endpoint<'a>(
        &'a self,
        app: &'a Arc<App>,
        server_id: &'a str,
    ) -> BoxFuture<'a, Result<Endpoint>> {
        Box::pin(async move {
            let c = app.plex.connect(server_id).await?;
            Ok(Endpoint {
                base_url: c.base_url,
                token: c.token,
                client_id: c.client_id,
            })
        })
    }
    fn details<'a>(&'a self, app: &'a Arc<App>, r: &'a ItemRef) -> BoxFuture<'a, Result<Item>> {
        Box::pin(async move {
            let c = app.plex.connect(&r.server_id).await?;
            Ok(c.details(&r.rating_key).await?.item)
        })
    }
    fn invalidate(&self, app: &Arc<App>, server_id: &str) {
        app.plex.invalidate(server_id);
    }
    fn fetch_bytes<'a>(
        &'a self,
        app: &'a Arc<App>,
        server_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            let c = app.plex.connect(server_id).await?;
            c.get_bytes(path).await
        })
    }
    fn part_status<'a>(
        &'a self,
        app: &'a Arc<App>,
        r: &'a ItemRef,
    ) -> BoxFuture<'a, Result<Option<PartStatus>>> {
        Box::pin(async move {
            let c = app.plex.connect(&r.server_id).await?;
            let b = c
                .get_bytes(&format!("/library/metadata/{}?checkFiles=1", r.rating_key))
                .await?;
            Ok(PartStatus::from_metadata_json(&b))
        })
    }
}

/// User-facing explanation for a part the server answers 404/410 for.
async fn missing_file_message(
    app: &Arc<App>,
    backend: &Arc<dyn Backend>,
    r: &ItemRef,
    e: &TransferError,
) -> String {
    let server = app.db.server(&r.server_id).ok().flatten();
    let name = server
        .as_ref()
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "the server".into());
    let owned = server.as_ref().map(|s| s.owned).unwrap_or(false);
    let status = backend.part_status(app, r).await.ok().flatten();
    let detail = match &status {
        Some(PartStatus {
            exists: Some(false),
            file,
            ..
        })
        | Some(PartStatus {
            accessible: Some(false),
            file,
            ..
        }) => {
            let base = file
                .as_deref()
                .map(|f| f.rsplit(['/', '\\']).next().unwrap_or(f).to_string())
                .map(|f| format!(" (\"{f}\")"))
                .unwrap_or_default();
            format!("{name} still lists this item, but its video file{base} is missing on the server's disk")
        }
        _ => format!("{name} no longer serves this item's video file"),
    };
    let advice = if owned {
        "Check that the media drive/folder is available to your Plex server and rescan the library, then retry."
            .to_string()
    } else {
        format!("{name} is shared with you: ask the server owner to fix the file or rescan the library, then retry.")
    };
    format!("File is no longer available on the server ({e}): {detail}. {advice}")
}

#[derive(Clone, Copy, Debug)]
struct Backoff {
    failures: u32,
    until: Instant,
}

struct Running {
    cancel: CancellationToken,
    /// Cancelled when the task has fully exited.
    finished: CancellationToken,
    priority: i64,
    server_id: String,
}

/// The base URL chosen for byte transfers from one server.
#[derive(Clone, Debug)]
struct RouteEntry {
    base: String,
    /// Benchmarked single-stream throughput (0 = unknown).
    bps: u64,
    at: Instant,
}

/// How long a benchmark result is trusted.
const ROUTE_TTL: Duration = Duration::from_secs(20 * 60);

struct Inner {
    notify: Notify,
    running: Mutex<HashMap<i64, Running>>,
    server_backoff: Mutex<HashMap<String, Backoff>>,
    item_backoff: Mutex<HashMap<i64, Backoff>>,
    limiter: RateLimiter,
    min_free: AtomicU64,
    cfg: Mutex<TransferConfig>,
    backend: Mutex<Arc<dyn Backend>>,
    http: reqwest::Client,
    routes: Mutex<HashMap<String, RouteEntry>>,
    bench_lock: tokio::sync::Mutex<()>,
    bench_cfg: Mutex<route::BenchConfig>,
}

pub struct DownloadManager {
    inner: Arc<Inner>,
}

impl Default for DownloadManager {
    fn default() -> Self {
        let http = reqwest::Client::builder()
            .no_gzip()
            .connect_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        DownloadManager {
            inner: Arc::new(Inner {
                notify: Notify::new(),
                running: Mutex::new(HashMap::new()),
                server_backoff: Mutex::new(HashMap::new()),
                item_backoff: Mutex::new(HashMap::new()),
                limiter: RateLimiter::default(),
                min_free: AtomicU64::new(0),
                cfg: Mutex::new(TransferConfig::default()),
                backend: Mutex::new(Arc::new(PlexBackend)),
                http,
                routes: Mutex::new(HashMap::new()),
                bench_lock: tokio::sync::Mutex::new(()),
                bench_cfg: Mutex::new(route::BenchConfig::default()),
            }),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn emit_state(app: &App, d: &Download) {
    app.emit(AppEvent::DownloadStateChanged {
        id: d.id,
        server_id: d.server_id.clone(),
        rating_key: d.rating_key.clone(),
        state: d.state,
        error: d.error.clone(),
    });
}

fn emit_state_id(app: &App, id: i64) {
    if let Ok(Some(d)) = app.db.download(id) {
        emit_state(app, &d);
    }
}

/// Conditional state transition (avoids races between the scheduler, transfers and the UI).
fn set_state_if(
    app: &App,
    id: i64,
    from: &[DownloadState],
    to: DownloadState,
    error: Option<&str>,
) -> bool {
    let from_list = from
        .iter()
        .map(|s| format!("'{}'", s.as_str()))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "UPDATE downloads SET state=?2, error=?3, updated_at=?4,
           completed_at=CASE WHEN ?2='completed' THEN ?4 ELSE completed_at END
         WHERE id=?1 AND state IN ({from_list})"
    );
    match app
        .db
        .with(|c| c.execute(&sql, params![id, to.as_str(), error, now_ms()]))
    {
        Ok(n) => n > 0,
        Err(e) => {
            tracing::warn!("download {id}: state update failed: {e:#}");
            false
        }
    }
}

fn path_key(r: &ItemRef) -> String {
    format!("download.path.{}.{}", r.server_id, r.rating_key)
}

fn group_of(priority: i64) -> i64 {
    priority.div_euclid(GROUP)
}

/// Position of an item inside its group (episodes ordered by season/episode).
pub fn within_group(item: &Item) -> i64 {
    match item.kind {
        ItemKind::Episode => {
            let s = item.season_index.unwrap_or(0).clamp(0, 999) as i64;
            let e = item.episode_index.unwrap_or(0).clamp(0, 9999) as i64;
            s * 10_000 + e
        }
        ItemKind::Movie => 0,
    }
}

impl DownloadManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the Plex backend (tests / alternative sources).
    #[allow(dead_code)]
    pub fn set_backend(&self, b: Arc<dyn Backend>) {
        *lock(&self.inner.backend) = b;
    }

    /// Override route benchmark tuning. Mainly for tests.
    #[allow(dead_code)]
    pub fn set_bench_config(&self, cfg: route::BenchConfig) {
        *lock(&self.inner.bench_cfg) = cfg;
    }

    /// Base URL currently used for byte transfers from a server, with its benchmark (bytes/s).
    pub fn route_for(&self, server_id: &str) -> Option<(String, u64)> {
        lock(&self.inner.routes)
            .get(server_id)
            .map(|e| (e.base.clone(), e.bps))
    }

    /// Override transfer tuning (timeouts, sync interval, backoff). Mainly for tests.
    #[allow(dead_code)]
    pub fn set_config(&self, cfg: TransferConfig) {
        *lock(&self.inner.cfg) = cfg;
    }

    fn backend(&self) -> Arc<dyn Backend> {
        lock(&self.inner.backend).clone()
    }

    /// Spawn the scheduler loop.
    pub fn start(app: Arc<App>) {
        let inner = app.downloads.inner.clone();
        tokio::spawn(async move {
            let a = app.clone();
            match tokio::task::spawn_blocking(move || reconcile(&a)).await {
                Ok(Ok(n)) if n > 0 => tracing::info!("download reconcile: {n} downloads fixed up"),
                Ok(Err(e)) => tracing::warn!("download reconcile failed: {e:#}"),
                _ => {}
            }
            scheduler(app, inner).await;
        });
    }

    /// Fetch details for an item, store item metadata and enqueue it. Returns download id.
    pub async fn enqueue(&self, app: &Arc<App>, r: &ItemRef, rule_id: Option<i64>) -> Result<i64> {
        let item = match self.backend().details(app, r).await {
            Ok(i) => {
                app.db.upsert_item(&i)?;
                app.db.item(r)?.unwrap_or(i)
            }
            Err(e) => match app.db.item(r)? {
                // Offline but we know the item already: queue it anyway, it starts when online.
                Some(i) if i.part_key.is_some() => i,
                _ => return Err(e.context("fetch item details")),
            },
        };
        let prio = self.priority_for(app, &item)?;
        let id = app.db.enqueue_download(r, prio, rule_id)?;
        emit_state_id(app, id);
        self.kick();
        Ok(id)
    }

    /// Priority for an item: reuse the group of its existing download or of a queued episode of
    /// the same show; otherwise a new group after all existing ones.
    pub fn priority_for(&self, app: &App, item: &Item) -> Result<i64> {
        let r = item.item_ref();
        let within = within_group(item);
        let existing = app.db.download_for(&r)?;
        if let Some(d) = existing.filter(|d| d.state != DownloadState::Completed) {
            return Ok(group_of(d.priority) * GROUP + within);
        }
        if let (ItemKind::Episode, Some(show)) = (item.kind, item.show_rating_key.as_deref()) {
            let p: Option<i64> = app.db.with(|c| {
                c.query_row(
                    "SELECT MIN(d.priority) FROM downloads d JOIN items i
                       ON i.server_id=d.server_id AND i.rating_key=d.rating_key
                     WHERE i.server_id=?1 AND i.show_rating_key=?2 AND d.state!='completed'",
                    params![item.server_id, show],
                    |row| row.get(0),
                )
            })?;
            if let Some(p) = p {
                return Ok(group_of(p) * GROUP + within);
            }
        }
        let max: Option<i64> = app
            .db
            .with(|c| c.query_row("SELECT MAX(priority) FROM downloads", [], |row| row.get(0)))?;
        let group = max.map(|m| group_of(m) + 1).unwrap_or(1);
        Ok(group * GROUP + within)
    }

    /// Set a raw priority (lower = earlier).
    pub fn set_priority(&self, app: &Arc<App>, id: i64, priority: i64) -> Result<()> {
        app.db.set_download_priority(id, priority)?;
        emit_state_id(app, id);
        self.kick();
        Ok(())
    }

    /// Move the download's group (its whole show, keeping episode order) to the front.
    pub fn move_to_top(&self, app: &Arc<App>, id: i64) -> Result<()> {
        self.move_group(app, id, Move::Top)
    }
    pub fn move_to_bottom(&self, app: &Arc<App>, id: i64) -> Result<()> {
        self.move_group(app, id, Move::Bottom)
    }
    /// Swap the download's group with the previous one.
    pub fn move_up(&self, app: &Arc<App>, id: i64) -> Result<()> {
        self.move_group(app, id, Move::Up)
    }
    pub fn move_down(&self, app: &Arc<App>, id: i64) -> Result<()> {
        self.move_group(app, id, Move::Down)
    }

    fn move_group(&self, app: &Arc<App>, id: i64, mv: Move) -> Result<()> {
        let all = app.db.downloads()?;
        let Some(me) = all.iter().find(|d| d.id == id) else {
            return Ok(());
        };
        let g = group_of(me.priority);
        let mut groups: Vec<i64> = all
            .iter()
            .filter(|d| d.state != DownloadState::Completed)
            .map(|d| group_of(d.priority))
            .collect();
        groups.sort();
        groups.dedup();
        let pos = groups.iter().position(|x| *x == g);
        // (from group, to group) moves; Up/Down swap with the neighbour.
        let mapping: Vec<(i64, i64)> = match (mv, pos) {
            (Move::Top, _) => match groups.first() {
                Some(min) if *min != g => vec![(g, min - 1)],
                _ => return Ok(()),
            },
            (Move::Bottom, _) => match groups.last() {
                Some(max) if *max != g => vec![(g, max + 1)],
                _ => return Ok(()),
            },
            (Move::Up, Some(p)) if p > 0 => vec![(g, groups[p - 1]), (groups[p - 1], g)],
            (Move::Down, Some(p)) if p + 1 < groups.len() => {
                vec![(g, groups[p + 1]), (groups[p + 1], g)]
            }
            _ => return Ok(()),
        };
        let updates: Vec<(i64, i64)> = all
            .iter()
            .filter_map(|d| {
                let dg = group_of(d.priority);
                mapping
                    .iter()
                    .find(|(from, _)| *from == dg)
                    .map(|(_, to)| (d.id, d.priority - dg * GROUP + to * GROUP))
            })
            .collect();
        app.db.with(|c| {
            let tx = c.unchecked_transaction()?;
            for (id, p) in &updates {
                tx.execute(
                    "UPDATE downloads SET priority=?2 WHERE id=?1",
                    params![id, p],
                )?;
            }
            tx.commit()
        })?;
        for (id, _) in &updates {
            emit_state_id(app, *id);
        }
        self.kick();
        Ok(())
    }

    /// Pause: stops an in-flight transfer promptly (the .part is kept).
    pub fn pause(&self, app: &Arc<App>, id: i64) -> Result<()> {
        set_state_if(
            app,
            id,
            &[
                DownloadState::Queued,
                DownloadState::Downloading,
                DownloadState::Failed,
                DownloadState::Paused,
            ],
            DownloadState::Paused,
            None,
        );
        if let Some(r) = lock(&self.inner.running).get(&id) {
            r.cancel.cancel();
        }
        emit_state_id(app, id);
        Ok(())
    }

    /// Resume a paused or failed download (retries immediately).
    pub fn resume(&self, app: &Arc<App>, id: i64) -> Result<()> {
        if set_state_if(
            app,
            id,
            &[DownloadState::Paused, DownloadState::Failed],
            DownloadState::Queued,
            None,
        ) {
            app.db.reset_download_attempts(id)?;
        }
        lock(&self.inner.item_backoff).remove(&id);
        if let Some(d) = app.db.download(id)? {
            lock(&self.inner.server_backoff).remove(&d.server_id);
            emit_state(app, &d);
        }
        self.kick();
        Ok(())
    }

    /// Remove a download; if `delete_files`, also delete the local file, .part and subtitles.
    pub async fn remove(&self, app: &Arc<App>, id: i64, delete_files: bool) -> Result<()> {
        let Some(d) = app.db.download(id)? else {
            return Ok(());
        };
        let r = ItemRef {
            server_id: d.server_id.clone(),
            rating_key: d.rating_key.clone(),
        };
        // Stop the transfer and wait until it has released the files.
        set_state_if(
            app,
            id,
            &[DownloadState::Queued, DownloadState::Downloading],
            DownloadState::Paused,
            None,
        );
        let finished = lock(&self.inner.running).get(&id).map(|run| {
            run.cancel.cancel();
            run.finished.clone()
        });
        if let Some(f) = finished {
            let _ = tokio::time::timeout(Duration::from_secs(15), f.cancelled()).await;
        }
        if delete_files {
            let item = app.db.item(&r)?;
            let mut finals: Vec<PathBuf> = Vec::new();
            if let Some(p) = item.as_ref().and_then(|i| i.local_path.clone()) {
                finals.push(p.into());
            }
            if let Some(p) = app.db.kv_get(&path_key(&r))? {
                finals.push(p.into());
            }
            if let Some(i) = &item {
                finals.push(naming::final_path(Path::new(&app.settings().media_dir), i));
            }
            finals.dedup();
            let mut files: Vec<PathBuf> = Vec::new();
            for f in &finals {
                files.push(f.clone());
                files.push(naming::part_path(f));
            }
            if let Some(t) = item.as_ref().and_then(|i| i.local_thumb.clone()) {
                files.push(t.into());
            }
            for s in app.db.subtitles(&r)? {
                files.push(s.local_path.into());
            }
            let media_dir = PathBuf::from(app.settings().media_dir);
            let finals2 = finals.clone();
            tokio::task::spawn_blocking(move || {
                for f in &files {
                    match std::fs::remove_file(f) {
                        Ok(()) => tracing::info!("deleted {}", f.display()),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => tracing::warn!("could not delete {}: {e}", f.display()),
                    }
                }
                // Remove now-empty season/show/movie folders (never above media_dir).
                for f in &finals2 {
                    let mut dir = f.parent();
                    while let Some(d) = dir {
                        if !d.starts_with(&media_dir)
                            || d == media_dir
                            || std::fs::remove_dir(d).is_err()
                        {
                            break;
                        }
                        dir = d.parent();
                    }
                }
            })
            .await?;
            app.db.forget_local(&r)?;
            app.db.set_item_local_thumb(&r, None)?;
        } else {
            app.db.delete_download(id)?;
        }
        app.db.kv_delete(&path_key(&r))?;
        lock(&self.inner.item_backoff).remove(&id);
        app.emit(AppEvent::DownloadStateChanged {
            id,
            server_id: r.server_id,
            rating_key: r.rating_key,
            state: DownloadState::Failed,
            error: Some("removed".into()),
        });
        self.kick();
        Ok(())
    }

    /// Wake the scheduler (e.g. after enqueue or connectivity change).
    pub fn kick(&self) {
        self.inner.notify.notify_one();
    }

    /// Clear all server/item backoffs and wake the scheduler (e.g. network came back).
    pub fn retry_now(&self) {
        lock(&self.inner.server_backoff).clear();
        lock(&self.inner.item_backoff).clear();
        self.kick();
    }

    /// Ids of downloads with a transfer in flight.
    pub fn active_ids(&self) -> Vec<i64> {
        lock(&self.inner.running).keys().copied().collect()
    }
}

#[derive(Clone, Copy)]
enum Move {
    Top,
    Bottom,
    Up,
    Down,
}

// ---------------------------------------------------------------- startup reconcile

/// Fix db/disk disagreements after a restart:
/// - completed downloads whose file is gone are re-queued;
/// - unfinished downloads whose final file exists with the right size are marked completed.
fn reconcile(app: &Arc<App>) -> Result<usize> {
    let media_dir = PathBuf::from(app.settings().media_dir);
    let mut fixed = 0;
    for d in app.db.downloads()? {
        let r = ItemRef {
            server_id: d.server_id.clone(),
            rating_key: d.rating_key.clone(),
        };
        let item = app.db.item(&r)?;
        if d.state == DownloadState::Completed {
            let ok = item
                .as_ref()
                .and_then(|i| i.local_path.as_deref())
                .map(|p| Path::new(p).is_file())
                .unwrap_or(false);
            if !ok {
                tracing::warn!("download {}: local file missing, downloading again", d.id);
                app.db.set_item_local_path(&r, None)?;
                app.db.set_download_progress(d.id, 0, None)?;
                app.db.set_download_state(
                    d.id,
                    DownloadState::Queued,
                    Some("Local file was missing; downloading again"),
                )?;
                fixed += 1;
            }
            continue;
        }
        let Some(item) = item else { continue };
        let Some(size) = item.part_size else { continue };
        let fin = match app.db.kv_get(&path_key(&r))? {
            Some(p) => PathBuf::from(p),
            None => naming::final_path(&media_dir, &item),
        };
        let fin_ok = std::fs::metadata(&fin)
            .map(|m| m.is_file() && m.len() as i64 == size)
            .unwrap_or(false);
        if fin_ok && !naming::part_path(&fin).exists() {
            app.db
                .set_item_local_path(&r, Some(&fin.to_string_lossy()))?;
            app.db.set_download_progress(d.id, size, Some(size))?;
            app.db
                .set_download_state(d.id, DownloadState::Completed, None)?;
            fixed += 1;
        }
    }
    Ok(fixed)
}

// ---------------------------------------------------------------- scheduler

async fn scheduler(app: Arc<App>, inner: Arc<Inner>) {
    let mut events = app.events.subscribe();
    let mut last_space_check: Option<Instant> = None;
    loop {
        if app.shutdown.is_cancelled() {
            break;
        }
        let s = app.settings();
        inner
            .limiter
            .set_rate(s.bandwidth_limit_kbps.saturating_mul(1024));
        inner.min_free.store(
            s.min_free_space_mb.saturating_mul(1024 * 1024),
            Ordering::Relaxed,
        );
        if last_space_check
            .map(|t| t.elapsed() >= Duration::from_secs(15))
            .unwrap_or(true)
        {
            last_space_check = Some(Instant::now());
            resume_low_space(&app, &s);
        }
        let next_wake = match schedule(&app, &inner, &s) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("download scheduler: {e:#}");
                Duration::from_secs(5)
            }
        };
        let deadline = tokio::time::Instant::now()
            + next_wake.clamp(Duration::from_millis(50), Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = app.shutdown.cancelled() => break,
                _ = inner.notify.notified() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                ev = events.recv() => match ev {
                    Ok(AppEvent::ConnectivityChanged { server_id, online: true }) => {
                        lock(&inner.server_backoff).remove(&server_id);
                        break;
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        tokio::time::sleep_until(deadline).await;
                        break;
                    }
                },
            }
        }
    }
    // Child tokens of app.shutdown stop the transfers; they requeue themselves.
}

/// Auto-resume downloads paused for low disk space once space is available again.
fn resume_low_space(app: &Arc<App>, s: &Settings) {
    let Ok(all) = app.db.downloads() else { return };
    let min_free = s.min_free_space_mb.saturating_mul(1024 * 1024);
    for d in all {
        if d.state != DownloadState::Paused
            || !d
                .error
                .as_deref()
                .unwrap_or("")
                .starts_with(LOW_SPACE_PREFIX)
        {
            continue;
        }
        let ok = match crate::app::system::free_space(Path::new(&s.media_dir)) {
            Some(free) => {
                let remaining = d
                    .bytes_total
                    .map(|t| (t - d.bytes_done).max(0) as u64)
                    .unwrap_or(0);
                free > min_free.saturating_add(remaining.min(64 * 1024 * 1024))
            }
            // Free space unknown: retry every few minutes (a write error re-pauses it).
            None => now_ms() - d.updated_at > 5 * 60 * 1000,
        };
        if ok
            && set_state_if(
                app,
                d.id,
                &[DownloadState::Paused],
                DownloadState::Queued,
                None,
            )
        {
            tracing::info!("download {}: disk space available again, resuming", d.id);
            emit_state_id(app, d.id);
        }
    }
}

/// Start queued downloads up to the concurrency limit. Returns how long until the next
/// backoff expires (so the loop wakes in time).
fn schedule(app: &Arc<App>, inner: &Arc<Inner>, s: &Settings) -> Result<Duration> {
    let max = s.max_concurrent_downloads.max(1) as usize;
    let now = Instant::now();
    let mut next_wake = Duration::from_secs(5);
    let candidates = app.db.next_queued(500)?;
    for d in candidates {
        if lock(&inner.running).contains_key(&d.id) {
            continue;
        }
        let blocked_until = [
            lock(&inner.server_backoff)
                .get(&d.server_id)
                .map(|b| b.until),
            lock(&inner.item_backoff).get(&d.id).map(|b| b.until),
        ]
        .into_iter()
        .flatten()
        .filter(|u| *u > now)
        .max();
        if let Some(u) = blocked_until {
            next_wake = next_wake.min(u - now);
            continue;
        }
        let active = lock(&inner.running).len();
        if active >= max {
            // Preempt a lower-priority transfer so the queue runs in order (its .part is kept).
            // Only for candidates without recent failures, so a flaky/dead server can't thrash
            // healthy transfers.
            let has_history = lock(&inner.server_backoff).contains_key(&d.server_id)
                || lock(&inner.item_backoff).contains_key(&d.id);
            if has_history {
                break;
            }
            let victim = {
                let running = lock(&inner.running);
                running
                    .iter()
                    .filter(|(_, r)| r.priority > d.priority)
                    .max_by_key(|(_, r)| r.priority)
                    .map(|(id, r)| (*id, r.cancel.clone()))
            };
            if let Some((vid, cancel)) = victim {
                if set_state_if(
                    app,
                    vid,
                    &[DownloadState::Downloading],
                    DownloadState::Queued,
                    None,
                ) {
                    tracing::info!(
                        "download {vid}: preempted by higher-priority download {}",
                        d.id
                    );
                    cancel.cancel();
                    emit_state_id(app, vid);
                }
            }
            break;
        }
        if !set_state_if(
            app,
            d.id,
            &[DownloadState::Queued],
            DownloadState::Downloading,
            None,
        ) {
            continue;
        }
        emit_state_id(app, d.id);
        let cancel = app.shutdown.child_token();
        let finished = CancellationToken::new();
        lock(&inner.running).insert(
            d.id,
            Running {
                cancel: cancel.clone(),
                finished: finished.clone(),
                priority: d.priority,
                server_id: d.server_id.clone(),
            },
        );
        let (app2, inner2) = (app.clone(), inner.clone());
        tokio::spawn(async move {
            let id = d.id;
            let outcome = process(&app2, &inner2, d, &cancel).await;
            handle_outcome(&app2, &inner2, id, outcome, &cancel);
            lock(&inner2.running).remove(&id);
            finished.cancel();
            inner2.notify.notify_one();
        });
    }
    Ok(next_wake)
}

#[derive(Debug)]
enum Outcome {
    Done,
    Cancelled,
    /// Retry later. `server` = the server is unreachable (back off the whole server).
    Retry {
        server: bool,
        msg: String,
    },
    Failed(String),
    LowSpace(String),
}

fn bump_backoff<K: std::hash::Hash + Eq>(
    map: &Mutex<HashMap<K, Backoff>>,
    key: K,
    cfg: &TransferConfig,
) -> Duration {
    let mut m = lock(map);
    let failures = m.get(&key).map(|b| b.failures).unwrap_or(0) + 1;
    let d = cfg.backoff(failures);
    m.insert(
        key,
        Backoff {
            failures,
            until: Instant::now() + d,
        },
    );
    d
}

fn handle_outcome(
    app: &Arc<App>,
    inner: &Arc<Inner>,
    id: i64,
    outcome: Outcome,
    cancel: &CancellationToken,
) {
    let cfg = lock(&inner.cfg).clone();
    match outcome {
        Outcome::Done => {
            lock(&inner.item_backoff).remove(&id);
        }
        Outcome::Cancelled => {
            // Pause/remove/preempt already set the state; on shutdown go back to queued.
            if set_state_if(
                app,
                id,
                &[DownloadState::Downloading],
                DownloadState::Queued,
                None,
            ) {
                emit_state_id(app, id);
            }
        }
        Outcome::Retry { server, msg } => {
            if cancel.is_cancelled() {
                set_state_if(
                    app,
                    id,
                    &[DownloadState::Downloading],
                    DownloadState::Queued,
                    None,
                );
                return;
            }
            let _ = app.db.bump_download_attempts(id);
            let delay = match (server, app.db.download(id)) {
                (true, Ok(Some(d))) => bump_backoff(&inner.server_backoff, d.server_id, &cfg),
                _ => bump_backoff(&inner.item_backoff, id, &cfg),
            };
            let text = format!("{msg} (retrying in {}s)", delay.as_secs().max(1));
            tracing::info!("download {id}: {text}");
            if set_state_if(
                app,
                id,
                &[DownloadState::Downloading],
                DownloadState::Queued,
                Some(&text),
            ) {
                emit_state_id(app, id);
            }
        }
        Outcome::Failed(msg) => {
            tracing::warn!("download {id} failed: {msg}");
            if set_state_if(
                app,
                id,
                &[DownloadState::Downloading],
                DownloadState::Failed,
                Some(&msg),
            ) {
                emit_state_id(app, id);
                app.notice("error", format!("Download failed: {msg}"));
            }
        }
        Outcome::LowSpace(msg) => {
            let text = format!("{LOW_SPACE_PREFIX}{msg}");
            tracing::warn!("download {id}: {text}");
            if set_state_if(
                app,
                id,
                &[DownloadState::Downloading],
                DownloadState::Paused,
                Some(&text),
            ) {
                emit_state_id(app, id);
                app.notice(
                    "warning",
                    format!(
                        "Downloads paused: {msg}. They resume automatically when space is freed."
                    ),
                );
            }
        }
    }
}

// ---------------------------------------------------------------- one download attempt

struct DbObserver {
    app: Arc<App>,
    inner: Arc<Inner>,
    id: i64,
    r: ItemRef,
    start_done: AtomicU64,
    progressed: std::sync::atomic::AtomicBool,
}

impl Observer for DbObserver {
    fn validators(&self, etag: Option<&str>, last_modified: Option<&str>) {
        if let Err(e) = self
            .app
            .db
            .set_download_validators(self.id, etag, last_modified)
        {
            tracing::warn!("download {}: store validators: {e:#}", self.id);
        }
    }
    fn started(&self, offset: u64, total: u64) {
        self.start_done.store(offset, Ordering::Relaxed);
        let _ = self
            .app
            .db
            .set_download_progress(self.id, offset as i64, Some(total as i64));
        if offset > 0 {
            tracing::info!("download {}: resuming at {offset} of {total}", self.id);
        }
    }
    fn progress(&self, done: u64, total: u64, speed_bps: u64) {
        self.app.emit(AppEvent::DownloadProgress {
            id: self.id,
            server_id: self.r.server_id.clone(),
            rating_key: self.r.rating_key.clone(),
            bytes_done: done as i64,
            bytes_total: Some(total as i64),
            speed_bps,
        });
    }
    fn checkpoint(&self, durable: u64, total: u64) {
        let _ = self
            .app
            .db
            .set_download_progress(self.id, durable as i64, Some(total as i64));
        if durable > self.start_done.load(Ordering::Relaxed)
            && !self.progressed.swap(true, Ordering::Relaxed)
        {
            // Data is flowing: the connection is healthy, forget earlier failures.
            lock(&self.inner.item_backoff).remove(&self.id);
            lock(&self.inner.server_backoff).remove(&self.r.server_id);
            let _ = self.app.db.reset_download_attempts(self.id);
        }
    }
    fn restarted(&self, reason: &str) {
        tracing::warn!("download {}: restarting from 0: {reason}", self.id);
        let _ = self.app.db.set_download_progress(self.id, 0, None);
    }
}

use route::part_url;

fn route_key(server_id: &str) -> String {
    format!("download.route.{server_id}")
}

/// Candidate base URLs for byte transfers: the metadata connection first, then every
/// connection plex.tv reported for the server (local, public, relay).
fn route_candidates(app: &App, server_id: &str, metadata_base: &str) -> Vec<String> {
    let mut v = vec![metadata_base.trim_end_matches('/').to_string()];
    if let Ok(Some(s)) = app.db.server(server_id) {
        for c in s.connections {
            let u = c.uri.trim_end_matches('/').to_string();
            if !v.contains(&u) {
                v.push(u);
            }
        }
    }
    v
}

/// Benchmark all candidates on a sample of `part_key`, cache + persist the winner.
async fn benchmark_routes(
    app: &Arc<App>,
    inner: &Arc<Inner>,
    ep: &Endpoint,
    server_id: &str,
    part_key: &str,
    part_size: Option<u64>,
) -> Option<RouteEntry> {
    let candidates = route_candidates(app, server_id, &ep.base_url);
    let headers = vec![
        ("X-Plex-Token".to_string(), ep.token.clone()),
        ("X-Plex-Client-Identifier".to_string(), ep.client_id.clone()),
        (
            "X-Plex-Product".to_string(),
            crate::plex::PRODUCT.to_string(),
        ),
    ];
    let bcfg = lock(&inner.bench_cfg).clone();
    // Sample from the middle of the file (avoids only measuring a cached file start).
    let offset = part_size
        .map(|s| {
            (s / 2)
                .saturating_sub(bcfg.sample_bytes)
                .min(s.saturating_sub(bcfg.sample_bytes))
        })
        .unwrap_or(0);
    let samples =
        route::benchmark(&inner.http, &candidates, part_key, &headers, offset, &bcfg).await;
    let summary: Vec<String> = samples
        .iter()
        .map(|s| match (s.bps, &s.error) {
            (Some(b), _) => format!("{} {} KiB/s", route::host_of(&s.base), b / 1024),
            (None, e) => format!(
                "{} failed ({})",
                route::host_of(&s.base),
                e.as_deref().unwrap_or("?")
            ),
        })
        .collect();
    let best = route::best(&samples)?;
    let entry = RouteEntry {
        base: best.base.clone(),
        bps: best.bps.unwrap_or(0),
        at: Instant::now(),
    };
    tracing::info!(
        "download route for {server_id}: {} ({} KiB/s); measured: {}",
        route::host_of(&entry.base),
        entry.bps / 1024,
        summary.join(", ")
    );
    lock(&inner.routes).insert(server_id.to_string(), entry.clone());
    let _ = app.db.kv_set(
        &route_key(server_id),
        &serde_json::json!({ "uri": entry.base, "bps": entry.bps }).to_string(),
    );
    Some(entry)
}

/// Pick the base URL for transferring bytes from a server (see `route`).
async fn choose_route(
    app: &Arc<App>,
    inner: &Arc<Inner>,
    ep: &Endpoint,
    server_id: &str,
    part_key: &str,
    part_size: Option<u64>,
) -> RouteEntry {
    let fresh = |inner: &Inner| {
        lock(&inner.routes)
            .get(server_id)
            .filter(|e| e.at.elapsed() < ROUTE_TTL)
            .cloned()
    };
    if let Some(e) = fresh(inner) {
        return e;
    }
    let _g = inner.bench_lock.lock().await;
    if let Some(e) = fresh(inner) {
        return e;
    }
    let candidates = route_candidates(app, server_id, &ep.base_url);
    let fallback = RouteEntry {
        base: ep.base_url.clone(),
        bps: 0,
        at: Instant::now(),
    };
    if candidates.len() <= 1 {
        lock(&inner.routes).insert(server_id.to_string(), fallback.clone());
        return fallback;
    }
    // After a restart: use the persisted winner right away and re-check in the background.
    let never_measured = !lock(&inner.routes).contains_key(server_id);
    if never_measured {
        let hint = app
            .db
            .kv_get(&route_key(server_id))
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok())
            .and_then(|v| {
                Some((
                    v.get("uri")?.as_str()?.to_string(),
                    v.get("bps")?.as_u64().unwrap_or(0),
                ))
            });
        if let Some((uri, bps)) = hint.filter(|(u, _)| candidates.contains(u)) {
            // Valid only briefly: the background benchmark replaces it.
            let e = RouteEntry {
                base: uri,
                bps,
                at: Instant::now() - ROUTE_TTL + Duration::from_secs(120),
            };
            lock(&inner.routes).insert(server_id.to_string(), e.clone());
            let (app2, inner2, ep2) = (app.clone(), inner.clone(), ep.clone());
            let (sid, pk) = (server_id.to_string(), part_key.to_string());
            tokio::spawn(async move {
                let _g = inner2.bench_lock.lock().await;
                benchmark_routes(&app2, &inner2, &ep2, &sid, &pk, part_size).await;
            });
            return e;
        }
    }
    match benchmark_routes(app, inner, ep, server_id, part_key, part_size).await {
        Some(e) => e,
        None => {
            lock(&inner.routes).insert(server_id.to_string(), fallback.clone());
            fallback
        }
    }
}

/// Mark the server's route stale so the next transfer re-benchmarks.
fn forget_route(inner: &Inner, server_id: &str) {
    if let Some(e) = lock(&inner.routes).get_mut(server_id) {
        e.at = Instant::now()
            .checked_sub(ROUTE_TTL + Duration::from_secs(1))
            .unwrap_or(e.at);
    }
}

/// Final path for an item: remembered from the first attempt (so metadata or media_dir changes
/// don't orphan a .part), else computed; disambiguated if another item already uses it.
fn target_path(app: &App, item: &Item) -> Result<PathBuf> {
    let r = item.item_ref();
    if let Some(p) = &item.local_path {
        return Ok(PathBuf::from(p));
    }
    if let Some(p) = app.db.kv_get(&path_key(&r))? {
        return Ok(PathBuf::from(p));
    }
    let mut p = naming::final_path(Path::new(&app.settings().media_dir), item);
    let taken: bool = app.db.with(|c| {
        c.query_row(
            "SELECT 1 FROM items WHERE local_path=?1 AND NOT (server_id=?2 AND rating_key=?3) LIMIT 1",
            params![p.to_string_lossy(), r.server_id, r.rating_key],
            |_| Ok(()),
        )
        .optional()
        .map(|o| o.is_some())
    })?;
    if taken {
        let stem = p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = naming::extension(item);
        p.set_file_name(format!(
            "{stem} [{}].{ext}",
            naming::sanitize_component(&r.rating_key, 20)
        ));
    }
    app.db.kv_set(&path_key(&r), &p.to_string_lossy())?;
    Ok(p)
}

async fn refresh_item(app: &Arc<App>, backend: &Arc<dyn Backend>, r: &ItemRef) -> Result<Item> {
    let fresh = backend.details(app, r).await?;
    app.db.upsert_item(&fresh)?;
    app.db.item(r)?.context("item vanished")
}

async fn process(
    app: &Arc<App>,
    inner: &Arc<Inner>,
    d: Download,
    cancel: &CancellationToken,
) -> Outcome {
    let backend = lock(&inner.backend).clone();
    let r = ItemRef {
        server_id: d.server_id.clone(),
        rating_key: d.rating_key.clone(),
    };
    let mut refreshed = false;
    let mut reroutes = 0u32;

    let mut item = match app.db.item(&r) {
        Ok(Some(i)) if i.part_key.is_some() => i,
        Ok(_) => match refresh_item(app, &backend, &r).await {
            Ok(i) => {
                refreshed = true;
                i
            }
            Err(e) => {
                return Outcome::Retry {
                    server: true,
                    msg: format!("could not load item details: {e:#}"),
                }
            }
        },
        Err(e) => {
            return Outcome::Retry {
                server: false,
                msg: format!("database error: {e:#}"),
            }
        }
    };

    loop {
        if cancel.is_cancelled() {
            return Outcome::Cancelled;
        }
        let Some(part_key) = item.part_key.clone() else {
            return Outcome::Failed("Item has no downloadable file on the server".into());
        };
        let fin = match target_path(app, &item) {
            Ok(p) => p,
            Err(e) => {
                return Outcome::Retry {
                    server: false,
                    msg: format!("database error: {e:#}"),
                }
            }
        };
        let part = naming::part_path(&fin);
        let expected = item.part_size.filter(|s| *s > 0).map(|s| s as u64);

        // Already there (e.g. finished just before a crash).
        if let (Some(exp), Ok(m)) = (expected, tokio::fs::metadata(&fin).await) {
            if m.len() == exp && !part.exists() {
                return finish(app, inner, &d, &item, &fin, exp).await;
            }
        }

        let ep = match backend.endpoint(app, &r.server_id).await {
            Ok(e) => e,
            Err(e) => {
                backend.invalidate(app, &r.server_id);
                return Outcome::Retry {
                    server: true,
                    msg: format!("server unreachable: {e:#}"),
                };
            }
        };
        let route = choose_route(app, inner, &ep, &r.server_id, &part_key, expected).await;
        let cur = app.db.download(d.id).ok().flatten().unwrap_or(d.clone());
        let job = TransferJob {
            url: part_url(&route.base, &part_key),
            headers: vec![
                ("X-Plex-Token".into(), ep.token.clone()),
                ("X-Plex-Client-Identifier".into(), ep.client_id.clone()),
                ("X-Plex-Product".into(), crate::plex::PRODUCT.into()),
            ],
            part_path: part.clone(),
            final_path: fin.clone(),
            expected_size: expected,
            etag: cur.etag.clone(),
            last_modified: cur.last_modified.clone(),
            durable_hint: Some(cur.bytes_done.max(0) as u64),
        };
        let mut cfg = lock(&inner.cfg).clone();
        cfg.min_free_bytes = inner.min_free.load(Ordering::Relaxed);
        cfg.connections = app.settings().download_connections_per_file.clamp(1, 16);
        // Re-route when the sustained speed falls far below what the route benchmarked
        // (shared fairly between this server's running files), unless a bandwidth limit
        // below that is what slows us down.
        let same_server = lock(&inner.running)
            .values()
            .filter(|x| x.server_id == r.server_id)
            .count()
            .max(1) as u64;
        let limit = inner.limiter.rate();
        cfg.min_speed_bps = if route.bps > 0 && (limit == 0 || limit >= route.bps) {
            route.bps * 4 / 10 / same_server
        } else {
            0
        };
        let obs = DbObserver {
            app: app.clone(),
            inner: inner.clone(),
            id: d.id,
            r: r.clone(),
            start_done: AtomicU64::new(0),
            progressed: Default::default(),
        };
        let res =
            transfer::run_transfer(&inner.http, &job, &cfg, &inner.limiter, cancel, &obs).await;
        match res {
            Ok(size) => return finish(app, inner, &d, &item, &fin, size).await,
            Err(TransferError::Cancelled) => return Outcome::Cancelled,
            Err(TransferError::Slow(m)) => {
                tracing::info!("download {}: {m}; re-checking routes", d.id);
                forget_route(inner, &r.server_id);
                reroutes += 1;
                if reroutes > 3 {
                    return Outcome::Retry {
                        server: false,
                        msg: m,
                    };
                }
                continue;
            }
            Err(TransferError::Connect(m)) => {
                forget_route(inner, &r.server_id);
                backend.invalidate(app, &r.server_id);
                return Outcome::Retry {
                    server: true,
                    msg: format!("server unreachable: {m}"),
                };
            }
            Err(TransferError::Retry(m)) => {
                forget_route(inner, &r.server_id);
                backend.invalidate(app, &r.server_id);
                return Outcome::Retry {
                    server: false,
                    msg: m,
                };
            }
            Err(TransferError::DiskFull(m)) => return Outcome::LowSpace(m),
            Err(TransferError::Io(m)) => {
                let attempts = app
                    .db
                    .download(d.id)
                    .ok()
                    .flatten()
                    .map(|x| x.attempts)
                    .unwrap_or(0);
                if attempts >= 10 {
                    return Outcome::Failed(format!("Cannot write file {}: {m}", part.display()));
                }
                return Outcome::Retry {
                    server: false,
                    msg: format!("file error: {m}"),
                };
            }
            Err(
                e @ TransferError::Http {
                    status: 401 | 403, ..
                },
            ) => {
                backend.invalidate(app, &r.server_id);
                let attempts = app
                    .db
                    .download(d.id)
                    .ok()
                    .flatten()
                    .map(|x| x.attempts)
                    .unwrap_or(0);
                if attempts >= 8 {
                    return Outcome::Failed(format!("Access denied by server ({e})"));
                }
                return Outcome::Retry {
                    server: true,
                    msg: e.to_string(),
                };
            }
            Err(e @ (TransferError::Http { .. } | TransferError::SizeMismatch { .. })) => {
                // The part key/size may change after a server re-scan: refresh once and retry.
                let is_gone = matches!(
                    e,
                    TransferError::Http {
                        status: 404 | 410,
                        ..
                    }
                );
                if refreshed {
                    return Outcome::Failed(if is_gone {
                        missing_file_message(app, &backend, &r, &e).await
                    } else {
                        e.to_string()
                    });
                }
                refreshed = true;
                let fresh = match refresh_item(app, &backend, &r).await {
                    Ok(i) => i,
                    Err(err) => {
                        return Outcome::Retry {
                            server: true,
                            msg: format!("{e}; refreshing details failed: {err:#}"),
                        }
                    }
                };
                let size_changed = fresh.part_size != item.part_size
                    || matches!(e, TransferError::SizeMismatch { .. });
                let key_changed = fresh.part_key != item.part_key;
                if !size_changed && !key_changed {
                    return Outcome::Failed(if is_gone {
                        missing_file_message(app, &backend, &r, &e).await
                    } else {
                        e.to_string()
                    });
                }
                if size_changed {
                    tracing::warn!("download {}: remote file changed, restarting", d.id);
                    let _ = tokio::fs::remove_file(&part).await;
                    let _ = app.db.set_download_validators(d.id, None, None);
                    let _ = app.db.set_download_progress(d.id, 0, fresh.part_size);
                    if let (TransferError::SizeMismatch { remote, .. }, Some(sz)) =
                        (&e, fresh.part_size)
                    {
                        if *remote as i64 != sz {
                            return Outcome::Failed(format!(
                                "Server reports inconsistent sizes ({remote} vs metadata {sz})"
                            ));
                        }
                    }
                }
                item = fresh;
            }
        }
    }
}

async fn finish(
    app: &Arc<App>,
    inner: &Arc<Inner>,
    d: &Download,
    item: &Item,
    fin: &Path,
    size: u64,
) -> Outcome {
    let r = item.item_ref();
    let path = fin.to_string_lossy().into_owned();
    let res: Result<()> = (|| {
        app.db.set_item_local_path(&r, Some(&path))?;
        app.db
            .set_download_progress(d.id, size as i64, Some(size as i64))?;
        app.db.reset_download_attempts(d.id)?;
        Ok(())
    })();
    if let Err(e) = res {
        return Outcome::Retry {
            server: false,
            msg: format!("database error: {e:#}"),
        };
    }
    // Mark completed even if paused meanwhile: the file is complete.
    set_state_if(
        app,
        d.id,
        &[
            DownloadState::Downloading,
            DownloadState::Paused,
            DownloadState::Queued,
        ],
        DownloadState::Completed,
        None,
    );
    let _ = app.db.kv_delete(&path_key(&r));
    tracing::info!("download {} completed: {path}", d.id);
    emit_state_id(app, d.id);
    app.subs.on_downloaded(app, &r);
    // Poster for offline UI (best effort, in the background).
    if item.local_thumb.is_none() {
        if let Some(thumb) = item.thumb.clone() {
            let backend = lock(&inner.backend).clone();
            let (app, dest) = (app.clone(), naming::thumb_path(fin, item.kind));
            tokio::spawn(async move {
                if let Err(e) = save_thumb(&app, &backend, &r, &thumb, &dest).await {
                    tracing::debug!("thumb for {}: {e:#}", r.rating_key);
                }
            });
        }
    }
    Outcome::Done
}

async fn save_thumb(
    app: &Arc<App>,
    backend: &Arc<dyn Backend>,
    r: &ItemRef,
    thumb: &str,
    dest: &Path,
) -> Result<()> {
    let transcode = format!(
        "/photo/:/transcode?width=480&height=720&minSize=1&upscale=0&url={}",
        urlencoding::encode(thumb)
    );
    let bytes = match backend.fetch_bytes(app, &r.server_id, &transcode).await {
        Ok(b) if !b.is_empty() => b,
        _ => backend.fetch_bytes(app, &r.server_id, thumb).await?,
    };
    let tmp = naming::part_path(dest);
    tokio::fs::write(&tmp, &bytes).await?;
    tokio::fs::rename(&tmp, dest).await?;
    app.db
        .set_item_local_thumb(r, Some(&dest.to_string_lossy()))?;
    Ok(())
}
