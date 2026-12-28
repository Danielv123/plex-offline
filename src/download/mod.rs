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
pub mod live;
pub mod naming;
pub mod network;
mod ranges;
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
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use crate::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use live::LiveFile;
pub use ranges::Ranges;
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
    r: ItemRef,
}

/// The base URL chosen for byte transfers from one server.
#[derive(Clone, Debug)]
struct RouteEntry {
    base: String,
    /// Benchmarked single-stream throughput (0 = unknown).
    bps: u64,
    /// Valid until `at + ROUTE_TTL`.
    at: Instant,
    /// When this server was last benchmarked (None = from the persisted hint).
    benched_at: Option<Instant>,
}

/// How long a benchmark result is trusted.
const ROUTE_TTL: Duration = Duration::from_secs(20 * 60);

struct Inner {
    notify: Notify,
    running: Mutex<HashMap<i64, Running>>,
    server_backoff: Mutex<HashMap<String, Backoff>>,
    item_backoff: Mutex<HashMap<i64, Backoff>>,
    limiter: RateLimiter,
    min_free: Arc<AtomicU64>,
    cfg: Mutex<TransferConfig>,
    backend: Mutex<Arc<dyn Backend>>,
    http: reqwest::Client,
    routes: Mutex<HashMap<String, RouteEntry>>,
    /// Route base URL -> when it last failed to connect / answer a benchmark.
    bad_routes: Mutex<HashMap<String, Instant>>,
    bench_lock: tokio::sync::Mutex<()>,
    bench_cfg: Mutex<route::BenchConfig>,
    /// Live progress of running transfers: id -> (bytes received incl. in-memory, speed).
    live: Mutex<HashMap<i64, (u64, u64)>>,
    /// Settings::yield_to_browsing (kept current by the scheduler loop).
    yield_enabled: std::sync::atomic::AtomicBool,
    low_space: Mutex<LowSpaceGate>,
    /// Default network reported by the platform (Wi-Fi-only gating).
    network: Mutex<network::NetworkState>,
    /// Platform hold between background windows (see `set_held`).
    held: std::sync::atomic::AtomicBool,
    /// Live views of files being downloaded / played (see `live`).
    files: Mutex<HashMap<ItemRef, Arc<LiveFile>>>,
    /// Items being played (by playback session): their downloads run first and exclusively
    /// (see `watch`).
    watched: Mutex<HashMap<ItemRef, HashSet<u64>>>,
    /// "Download the rest over mobile data while you watch?" answers (this app run).
    metered: Mutex<HashMap<ItemRef, bool>>,
    /// Per-session tokens of the playback range server.
    tokens: live::MediaTokens,
}

impl Inner {
    fn any_watched(&self) -> bool {
        !lock(&self.watched).is_empty()
    }
}

/// Damps low-space pause/resume cycles: a download that pauses again soon after an automatic
/// resume waits increasingly long before the next one, and the warning notice isn't repeated
/// for every pause.
#[derive(Default)]
struct LowSpaceGate {
    /// id -> (last automatic resume, consecutive quick re-pauses, no resume before).
    items: HashMap<i64, (Option<Instant>, u32, Option<Instant>)>,
    last_notice: Option<Instant>,
}

impl LowSpaceGate {
    const QUICK: Duration = Duration::from_secs(120);
    const NOTICE_EVERY: Duration = Duration::from_secs(600);

    /// Records a low-space pause; returns whether to show a notice.
    fn paused(&mut self, id: i64, now: Instant) -> bool {
        let e = self.items.entry(id).or_insert((None, 0, None));
        let quick = e.0.is_some_and(|t| now.duration_since(t) < Self::QUICK);
        e.1 = if quick { e.1 + 1 } else { 0 };
        e.0 = None;
        e.2 = (e.1 > 0).then(|| {
            now + Duration::from_secs(60)
                .saturating_mul(1 << (e.1 - 1).min(5))
                .min(Duration::from_secs(1800))
        });
        let notice = !quick
            && self
                .last_notice
                .is_none_or(|t| now.duration_since(t) >= Self::NOTICE_EVERY);
        if notice {
            self.last_notice = Some(now);
        }
        notice
    }

    fn may_resume(&self, id: i64, now: Instant) -> bool {
        self.items
            .get(&id)
            .and_then(|e| e.2)
            .is_none_or(|t| now >= t)
    }

    fn resumed(&mut self, id: i64, now: Instant) {
        self.items.entry(id).or_insert((None, 0, None)).0 = Some(now);
    }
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
                min_free: Arc::new(AtomicU64::new(0)),
                cfg: Mutex::new(TransferConfig::default()),
                backend: Mutex::new(Arc::new(PlexBackend)),
                http,
                routes: Mutex::new(HashMap::new()),
                bad_routes: Mutex::new(HashMap::new()),
                bench_lock: tokio::sync::Mutex::new(()),
                bench_cfg: Mutex::new(route::BenchConfig::default()),
                live: Mutex::new(HashMap::new()),
                yield_enabled: std::sync::atomic::AtomicBool::new(true),
                low_space: Mutex::new(LowSpaceGate::default()),
                network: Mutex::new(network::NetworkState::default()),
                held: std::sync::atomic::AtomicBool::new(false),
                files: Mutex::new(HashMap::new()),
                watched: Mutex::new(HashMap::new()),
                metered: Mutex::new(HashMap::new()),
                tokens: live::MediaTokens::default(),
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
///
/// A download with an unpersisted state (see `Db::set_download_override`) is in that state:
/// the transition applies if it is in `from`, and then also overwrites the stale row. A
/// successful write makes the row authoritative again.
fn set_state_if(
    app: &App,
    id: i64,
    from: &[DownloadState],
    to: DownloadState,
    error: Option<&str>,
) -> bool {
    let mut from = from.to_vec();
    if let Some((state, _)) = app.db.download_override(id) {
        if !from.contains(&state) {
            return false;
        }
        // The row still says what it said when the write failed (any state).
        from = DownloadState::ALL.to_vec();
    }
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
        Ok(n) => {
            if n > 0 {
                app.db.clear_download_override(id);
            }
            n > 0
        }
        Err(e) => {
            tracing::warn!("download {id}: state update failed: {e:#}");
            false
        }
    }
}

/// Write unpersisted states (see `Db::set_download_override`) once the database accepts
/// writes again (space was freed).
fn persist_overrides(app: &App) {
    for (id, (state, error)) in app.db.download_overrides() {
        if set_state_if(app, id, &[state], state, error.as_deref()) {
            tracing::info!("download {id}: {} state saved", state.as_str());
        }
    }
}

fn path_key(r: &ItemRef) -> String {
    format!("download.path.{}.{}", r.server_id, r.rating_key)
}

/// kv key of the durable ranges a segmented transfer recorded beyond `bytes_done`.
fn ranges_key(r: &ItemRef) -> String {
    format!("download.ranges.{}.{}", r.server_id, r.rating_key)
}

/// Set while the `.part` of `r` may hold writes anywhere (playback order): a resume then
/// trusts only the recorded durable state, never the file length.
fn sparse_key(r: &ItemRef) -> String {
    format!("download.sparse.{}.{}", r.server_id, r.rating_key)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RecordedRanges {
    etag: Option<String>,
    last_modified: Option<String>,
    total: u64,
    ranges: Vec<(u64, u64)>,
}

/// Recorded ranges, if they were recorded for exactly this file version (validators + size).
fn load_ranges(
    app: &App,
    r: &ItemRef,
    etag: &Option<String>,
    last_modified: &Option<String>,
    total: Option<u64>,
) -> Vec<(u64, u64)> {
    let Some(rec) = app
        .db
        .kv_get(&ranges_key(r))
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str::<RecordedRanges>(&v).ok())
    else {
        return Vec::new();
    };
    let known = rec.etag.is_some() || rec.last_modified.is_some();
    if known && rec.etag == *etag && rec.last_modified == *last_modified && Some(rec.total) == total
    {
        rec.ranges
    } else {
        Vec::new()
    }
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

/// Download status of a file being played (player buffer display, now-playing bar).
#[derive(Debug, Clone, serde::Serialize)]
pub struct PlaybackInfo {
    pub complete: bool,
    pub total_bytes: u64,
    /// Bytes present in the file.
    pub have_bytes: u64,
    /// Bytes present right after the player's read position.
    pub ahead_bytes: u64,
    pub focus_bytes: u64,
    pub speed_bps: u64,
    pub state: Option<DownloadState>,
    /// Why the download doesn't progress (paused for low space, waiting for Wi-Fi, ...).
    pub message: Option<String>,
    /// Present ranges as fractions of the file (at most 64).
    pub ranges: Vec<(f64, f64)>,
}

/// Bytes ready ahead of the playhead (`play`, estimated from the average bitrate). The player
/// reads ahead of the playhead (`read`) and keeps what it read in its cache, so count from
/// there too: right behind the playhead's estimate there may be a hole the player already read.
/// Only when what lies between them is (nearly) all present, though: right after a seek the
/// reader is already at the target while the playhead isn't (or the other way round).
fn ahead_of(written: &Ranges, play: u64, read: Option<u64>) -> u64 {
    let from_play = written.contiguous_end(play) - play;
    let from_read = read
        .filter(|&r| {
            let (a, b) = (play.min(r), play.max(r));
            written.total_in(a, b) * 10 >= (b - a) * 9
        })
        .map(|r| written.contiguous_end(r) - play.min(r))
        .unwrap_or(0);
    from_play.max(from_read)
}

impl DownloadManager {
    /// App updates and TV videos share the Plex bandwidth limit, even when signed out.
    pub fn bandwidth_limiter(&self) -> &limiter::RateLimiter {
        &self.inner.limiter
    }

    /// Wait (bounded) until every running transfer has exited. Called at shutdown after the
    /// app's shutdown token is cancelled, so the transfers' graceful path (flush buffered data,
    /// final fsync, record durable ranges) can complete before the runtime is torn down.
    pub async fn wait_stopped(&self, timeout: Duration) {
        let tokens: Vec<CancellationToken> = lock(&self.inner.running)
            .values()
            .map(|r| r.finished.clone())
            .collect();
        if tokens.is_empty() {
            return;
        }
        tracing::info!("waiting for {} download(s) to save their progress", tokens.len());
        let all = async {
            for t in tokens {
                t.cancelled().await;
            }
        };
        if tokio::time::timeout(timeout, all).await.is_err() {
            tracing::warn!("some downloads did not stop within {timeout:?}");
        }
    }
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
    #[allow(dead_code)]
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
            let reconciled = run_reconcile(&app).await;
            scheduler(app, inner, reconciled).await;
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
    #[allow(dead_code)]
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
        anyhow::ensure!(!delete_files || app.platform.media_available(), "Reconnect the media drive");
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
        if let Some(f) = lock(&self.inner.files).remove(&r) {
            // Readers end (the player stops with this message).
            f.invalidate("The download was removed");
        }
        if self.is_watched(&r) {
            app.player.source_changed(app, &r, "The download was removed.");
        }
        if delete_files {
            anyhow::ensure!(app.platform.media_available(), "Reconnect the media drive");
            let item = app.db.item(&r)?;
            // Only paths recorded for THIS item: never a recomputed name, which may belong to
            // another item after disambiguation.
            let mut finals: Vec<PathBuf> = Vec::new();
            if let Some(p) = item.as_ref().and_then(|i| i.local_path.clone()) {
                finals.push(p.into());
            }
            if let Some(p) = app.db.kv_get(&path_key(&r))? {
                finals.push(p.into());
            }
            finals.dedup();
            let mut files: Vec<PathBuf> = Vec::new();
            for f in &finals {
                if path_referenced_elsewhere(app, &r, f)? {
                    tracing::warn!("not deleting {}: used by another item", f.display());
                    continue;
                }
                files.push(f.clone());
                files.push(naming::part_path(f));
            }
            if let Some(t) = item.as_ref().and_then(|i| i.local_thumb.clone()) {
                if !path_referenced_elsewhere(app, &r, Path::new(&t))? {
                    files.push(t.into());
                }
            }
            for s in app.db.subtitles(&r)? {
                files.push(s.local_path.into());
            }
            let media_dir = PathBuf::from(app.settings().media_dir);
            let finals2 = finals.clone();
            let failed = tokio::task::spawn_blocking(move || {
                let failed = delete_files_now(&files);
                // Remove now-empty season/show/movie folders (never above media_dir).
                for f in &finals2 {
                    remove_empty_parents(f, &media_dir);
                }
                failed
            })
            .await?;
            if !failed.is_empty() {
                // E.g. open in a player or Explorer preview: keep trying later (and at reboot).
                add_pending_deletes(app, &failed);
                app.notice(
                    "warning",
                    format!(
                        "{} file(s) are in use and will be deleted as soon as possible.",
                        failed.len()
                    ),
                );
            }
            app.db.forget_local(&r)?;
            app.db.set_item_local_thumb(&r, None)?;
        } else {
            app.db.delete_download(id)?;
        }
        app.db.kv_delete(&path_key(&r))?;
        app.db.kv_delete(&ranges_key(&r))?;
        app.db.kv_delete(&sparse_key(&r))?;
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

    /// Record the device's default network (from the platform). Returns true if it changed.
    /// When downloads become allowed again, backoffs are cleared so they start right away.
    pub fn set_network(&self, app: &App, net: network::NetworkState) -> bool {
        let old = std::mem::replace(&mut *lock(&self.inner.network), net);
        if old == net {
            return false;
        }
        let wifi_only = app.settings().wifi_only;
        let (before, after) = (
            network::block_reason(wifi_only, old),
            network::block_reason(wifi_only, net),
        );
        tracing::info!("network: {net:?} (downloads blocked: {after:?})");
        if after.is_none() && (before.is_some() || net.connected) {
            self.retry_now();
        } else {
            self.kick();
        }
        true
    }

    /// Current network as last reported by the platform.
    pub fn network(&self) -> network::NetworkState {
        *lock(&self.inner.network)
    }

    /// Hold all transfers (platform: the app may not run downloads now, e.g. an Android
    /// background window ended). Running transfers stop gracefully at the next scheduler pass
    /// and keep their byte-exact resume point. Returns true if it changed.
    pub fn set_held(&self, held: bool) -> bool {
        if self.inner.held.swap(held, Ordering::SeqCst) == held {
            return false;
        }
        tracing::info!(
            "downloads {}",
            if held { "held (background window ended)" } else { "may run" }
        );
        if held {
            self.kick();
        } else {
            self.retry_now();
        }
        true
    }

    pub fn is_held(&self) -> bool {
        self.inner.held.load(Ordering::SeqCst)
    }

    /// Hold transfers and wait (bounded) until running ones have saved their progress.
    pub async fn hold_and_checkpoint(&self, timeout: Duration) {
        self.set_held(true);
        // The scheduler cancels running transfers on its next pass (woken by the kick).
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            let held_off = lock(&self.inner.running)
                .values()
                .all(|r| r.cancel.is_cancelled());
            if held_off {
                break;
            }
            self.kick();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.wait_stopped(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .await;
    }

    /// Why downloads can't run right now (Wi-Fi only on a metered network, no network, held
    /// by the platform between background windows).
    pub fn blocked_reason(&self, app: &App) -> Option<&'static str> {
        network::gate(app.settings().wifi_only, self.network(), self.is_held())
    }

    /// How long `d` still waits for a retry backoff (its server's or its own), if it does.
    pub fn backoff_remaining(&self, d: &Download) -> Option<Duration> {
        let now = Instant::now();
        [
            lock(&self.inner.server_backoff)
                .get(&d.server_id)
                .map(|b| b.until),
            lock(&self.inner.item_backoff).get(&d.id).map(|b| b.until),
        ]
        .into_iter()
        .flatten()
        .filter(|u| *u > now)
        .max()
        .map(|u| u - now)
    }

    /// Clear all server/item backoffs and wake the scheduler (e.g. network came back).
    pub fn retry_now(&self) {
        lock(&self.inner.server_backoff).clear();
        lock(&self.inner.item_backoff).clear();
        self.kick();
    }

    /// Live progress of a running download: (bytes received so far, including segments still
    /// in memory; current speed in bytes/s). None when it isn't transferring.
    /// `Download.bytes_done` only counts bytes written to disk in order (the resume point).
    pub fn live_progress(&self, id: i64) -> Option<(u64, u64)> {
        lock(&self.inner.live).get(&id).copied()
    }

    /// Hint from the UI layer: the user is browsing. For ~5 s downloads use at most ~75% of
    /// the throughput they recently achieved, so interactive requests stay fast
    /// (Settings::yield_to_browsing). Cheap; call on every API request.
    pub fn ui_activity(&self) {
        // Never while a file is being played: its download must not slow down.
        if self.inner.yield_enabled.load(Ordering::Relaxed) && !self.inner.any_watched() {
            self.inner.limiter.yield_for(Duration::from_secs(5), 0.75);
        }
    }

    // ------------------------------------------------------------ play while downloading

    /// Tokens of the playback range server (`web::media`).
    pub fn tokens(&self) -> &live::MediaTokens {
        &self.inner.tokens
    }

    /// The live view of `r`'s file: the running transfer's, else one built from the durable
    /// state (recorded prefix + ranges of a `.part`, or the finished file). None when there is
    /// neither a download nor a local file.
    pub fn live_file(&self, app: &App, r: &ItemRef) -> Result<Option<Arc<LiveFile>>> {
        if let Some(f) = lock(&self.inner.files).get(r) {
            return Ok(Some(f.clone()));
        }
        let Some(item) = app.db.item(r)? else {
            return Ok(None);
        };
        let d = app.db.download_for(r)?;
        let finished = item
            .local_path
            .as_deref()
            .filter(|p| Path::new(p).is_file())
            .filter(|_| d.as_ref().is_none_or(|d| d.state == DownloadState::Completed));
        let f = if let Some(p) = finished {
            let len = std::fs::metadata(p)?.len();
            LiveFile::new(
                r.clone(),
                Some(len),
                Some(PathBuf::from(p)),
                Ranges::from_slice(&[(0, len)]),
                true,
            )
        } else {
            let Some(d) = d else { return Ok(None) };
            let total = item
                .part_size
                .filter(|s| *s > 0)
                .or(d.bytes_total.filter(|s| *s > 0))
                .map(|s| s as u64);
            let part = app
                .db
                .kv_get(&path_key(r))?
                .map(|p| naming::part_path(Path::new(&p)));
            let mut written = Ranges::new();
            if let Some(len) = part
                .as_ref()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
            {
                // Only what was fsync'ed and recorded (sparse files hold holes).
                written.insert(0, (d.bytes_done.max(0) as u64).min(len));
                for (a, b) in load_ranges(app, r, &d.etag, &d.last_modified, total) {
                    written.insert(a, b.min(len));
                }
            }
            LiveFile::new(r.clone(), total, part, written, false)
        };
        Ok(Some(
            lock(&self.inner.files)
                .entry(r.clone())
                .or_insert(f)
                .clone(),
        ))
    }

    /// The live file a running transfer of `r` publishes to (created if needed).
    pub(crate) fn live_for_transfer(&self, r: &ItemRef) -> Arc<LiveFile> {
        lock(&self.inner.files)
            .entry(r.clone())
            .or_insert_with(|| LiveFile::new(r.clone(), None, None, Ranges::new(), false))
            .clone()
    }

    /// Reserve (or look up) the final path of `r`'s download, e.g. to store sidecar subtitles
    /// next to it before the file exists.
    pub fn reserve_path(&self, app: &App, r: &ItemRef) -> Result<PathBuf> {
        let item = app.db.item(r)?.context("unknown item")?;
        target_path(app, &item)
    }

    /// Playback session `session` starts/stops playing `r`, which may still be downloading:
    /// while any session plays it, its download runs before (and instead of) every other one,
    /// in playback order, at full speed (no yield to browsing, whatever the player does;
    /// paused playback builds buffer).
    pub fn watch(&self, app: &App, r: &ItemRef, session: u64, on: bool) {
        if on {
            lock(&self.inner.watched)
                .entry(r.clone())
                .or_default()
                .insert(session);
            if let Ok(Some(f)) = self.live_file(app, r) {
                f.set_watched(true);
                if f.engine() == live::Engine::Single {
                    // A single stream can't follow the player: restart it segmented.
                    self.restart_transfer(app, r, "switching to playback order");
                }
            }
            if let Ok(Some(d)) = app.db.download_for(r) {
                // Playing it means the bytes are wanted now: no waiting for a retry backoff, and
                // a download the user paused continues (a low-space pause stays).
                lock(&self.inner.item_backoff).remove(&d.id);
                lock(&self.inner.server_backoff).remove(&d.server_id);
                let low_space = d
                    .error
                    .as_deref()
                    .is_some_and(|e| e.starts_with(LOW_SPACE_PREFIX));
                if (d.state == DownloadState::Paused && !low_space)
                    || d.state == DownloadState::Failed
                {
                    let _ = self.resume_id(app, d.id);
                }
            }
        } else {
            let still = {
                let mut w = lock(&self.inner.watched);
                match w.get_mut(r) {
                    Some(set) => {
                        set.remove(&session);
                        if set.is_empty() {
                            w.remove(r);
                            false
                        } else {
                            true
                        }
                    }
                    None => return,
                }
            };
            if !still {
                if let Some(f) = lock(&self.inner.files).get(r) {
                    f.set_watched(false);
                }
            }
        }
        self.kick();
    }

    /// A playback session ended: none of its items is played any more.
    pub fn unwatch_session(&self, app: &App, session: u64) {
        let items: Vec<ItemRef> = lock(&self.inner.watched)
            .iter()
            .filter(|(_, s)| s.contains(&session))
            .map(|(r, _)| r.clone())
            .collect();
        for r in items {
            self.watch(app, &r, session, false);
        }
    }

    fn resume_id(&self, app: &App, id: i64) -> Result<()> {
        if set_state_if(
            app,
            id,
            &[DownloadState::Paused, DownloadState::Failed],
            DownloadState::Queued,
            None,
        ) {
            app.db.reset_download_attempts(id)?;
            emit_state_id(app, id);
        }
        Ok(())
    }

    /// Stop `r`'s running transfer and queue it again (it restarts at once).
    fn restart_transfer(&self, app: &App, r: &ItemRef, why: &str) {
        let hit = lock(&self.inner.running)
            .iter()
            .find(|(_, x)| x.r == *r)
            .map(|(id, x)| (*id, x.cancel.clone()));
        if let Some((id, cancel)) = hit {
            if set_state_if(
                app,
                id,
                &[DownloadState::Downloading],
                DownloadState::Queued,
                None,
            ) {
                tracing::info!("download {id}: restarting ({why})");
                cancel.cancel();
                emit_state_id(app, id);
            }
        }
    }

    pub fn is_watched(&self, r: &ItemRef) -> bool {
        lock(&self.inner.watched).contains_key(r)
    }

    /// Items being played.
    pub fn watched(&self) -> Vec<ItemRef> {
        lock(&self.inner.watched).keys().cloned().collect()
    }

    /// The user's answer to "download the rest over mobile data while you watch?" for `r`.
    pub fn metered_answer(&self, r: &ItemRef) -> Option<bool> {
        lock(&self.inner.metered).get(r).copied()
    }

    pub fn set_metered_answer(&self, r: &ItemRef, yes: bool) {
        lock(&self.inner.metered).insert(r.clone(), yes);
        self.kick();
    }

    /// Playing `r` now would need the "download over mobile data?" question: Wi-Fi only is on,
    /// the network is metered, the file isn't complete and the user hasn't answered yet.
    pub fn needs_metered_question(&self, app: &App, r: &ItemRef) -> bool {
        let blocked = network::block_reason(app.settings().wifi_only, self.network())
            == Some(network::WAITING_FOR_WIFI);
        blocked
            && self.metered_answer(r).is_none()
            && !self
                .live_file(app, r)
                .ok()
                .flatten()
                .is_some_and(|f| f.is_complete())
    }

    /// Download speed to expect for `r` (bytes/s): the running transfer's, else the route's
    /// benchmark, else what the limiter recently measured.
    fn expected_speed(&self, r: &ItemRef) -> u64 {
        let id = lock(&self.inner.running)
            .iter()
            .find(|(_, x)| x.r == *r)
            .map(|(id, _)| *id);
        let live = id
            .and_then(|id| self.live_progress(id))
            .map(|x| x.1)
            .unwrap_or(0);
        if live > 0 {
            return live;
        }
        let route = lock(&self.inner.routes)
            .get(&r.server_id)
            .map(|e| e.bps)
            .unwrap_or(0);
        let mut v = if route > 0 {
            route
        } else {
            self.inner.limiter.measured_bps()
        };
        let cap = self.inner.limiter.rate();
        if cap > 0 {
            v = v.min(cap);
        }
        v
    }

    /// Can `r` be played smoothly from `start_ms` now (see `live::estimate`)?
    pub fn readiness(&self, app: &App, r: &ItemRef, start_ms: i64) -> Option<live::Readiness> {
        let item = app.db.item(r).ok().flatten()?;
        let f = self.live_file(app, r).ok().flatten()?;
        let total = f.total()?;
        live::estimate(
            total,
            item.duration_ms.unwrap_or(0),
            start_ms,
            &f.written(),
            self.expected_speed(r),
        )
    }

    /// Download status of a file being played, for the player's buffer display. `at` =
    /// (playback position, duration) in ms: "ahead" is counted from the playhead, else from
    /// where the player reads.
    pub fn playback_info(
        &self,
        app: &App,
        r: &ItemRef,
        at: Option<(i64, i64)>,
    ) -> Option<PlaybackInfo> {
        let f = lock(&self.inner.files).get(r).cloned()?;
        let total = f.total().unwrap_or(0);
        let written = f.written();
        let focus = match at {
            Some((pos, dur)) if dur > 0 && total > 0 => {
                ((pos.max(0) as f64 / dur as f64).min(1.0) * total as f64) as u64
            }
            _ => f.focus().unwrap_or(0),
        };
        let complete = f.is_complete();
        let d = app.db.download_for(r).ok().flatten();
        let message = if complete {
            None
        } else {
            self.stall_reason(app, r, d.as_ref())
        };
        let ranges = if total > 0 {
            written
                .iter()
                .take(64)
                .map(|(a, b)| (a as f64 / total as f64, b as f64 / total as f64))
                .collect()
        } else {
            Vec::new()
        };
        Some(PlaybackInfo {
            complete,
            total_bytes: total,
            have_bytes: written.total_in(0, total.max(1)),
            ahead_bytes: ahead_of(&written, focus, f.read_pos()),
            focus_bytes: focus,
            speed_bps: if complete { 0 } else { f.speed() },
            state: d.map(|d| d.state),
            message,
            ranges,
        })
    }

    /// Why the download of a played file isn't progressing, if it isn't.
    fn stall_reason(&self, app: &App, r: &ItemRef, d: Option<&Download>) -> Option<String> {
        let Some(d) = d else {
            return Some("Not downloading".into());
        };
        match d.state {
            DownloadState::Paused => {
                return Some(match d.error.as_deref() {
                    Some(e) if e.starts_with(LOW_SPACE_PREFIX) => {
                        format!("Download paused: {}", &e[LOW_SPACE_PREFIX.len()..])
                    }
                    _ => "Download paused".into(),
                })
            }
            DownloadState::Failed => {
                return Some(format!(
                    "Download failed: {}",
                    d.error.as_deref().unwrap_or("unknown error")
                ))
            }
            _ => {}
        }
        if let Some(why) = self.blocked_reason(app) {
            let exempt = why == network::WAITING_FOR_WIFI && self.metered_answer(r) == Some(true);
            if !exempt {
                return Some(why.to_string());
            }
        }
        if d.state == DownloadState::Queued {
            if let Some(w) = self.backoff_remaining(d) {
                return Some(format!(
                    "{} (retrying in {})",
                    d.error.as_deref().unwrap_or("Connection problem"),
                    fmt_delay(w)
                ));
            }
        }
        None
    }

    /// Drop live views nobody uses (no transfer, no reader, not played).
    fn prune_live(&self) {
        let watched: HashSet<ItemRef> = lock(&self.inner.watched).keys().cloned().collect();
        let running: HashSet<ItemRef> = lock(&self.inner.running)
            .values()
            .map(|x| x.r.clone())
            .collect();
        lock(&self.inner.files).retain(|r, f| {
            watched.contains(r)
                || running.contains(r)
                || f.readers() > 0
                || f.engine() != live::Engine::Idle
                || Arc::strong_count(f) > 1
        });
    }

    /// Ids of downloads with a transfer in flight.
    #[allow(dead_code)]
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
///
/// Returns None (do nothing, try again later) when the media folder is not reachable, e.g. a
/// NAS or USB drive that is not mounted yet: a missing drive is not a deleted file. A file is
/// only considered deleted when its folder is reachable.
fn reconcile(app: &Arc<App>) -> Result<Option<usize>> {
    if !app.platform.media_available() {
        return Ok(None);
    }
    let media_dir = PathBuf::from(app.settings().media_dir);
    if !media_dir.is_dir() {
        return Ok(None);
    }
    let mut fixed = 0;
    let mut deferred = false;
    for d in app.db.downloads()? {
        if !app.platform.media_available() {
            return Ok(None);
        }
        let r = ItemRef {
            server_id: d.server_id.clone(),
            rating_key: d.rating_key.clone(),
        };
        let item = app.db.item(&r)?;
        if d.state == DownloadState::Completed {
            let Some(lp) = item.as_ref().and_then(|i| i.local_path.clone()) else {
                continue;
            };
            let lp = PathBuf::from(lp);
            if lp.is_file() {
                continue;
            }
            if !lp.parent().is_some_and(|p| p.is_dir()) && !media_dir_contains(&media_dir, &lp) {
                // Folder (drive) not reachable: can't tell whether it was deleted.
                deferred = true;
                continue;
            }
            tracing::warn!("download {}: local file missing, downloading again", d.id);
            app.db.set_item_local_path(&r, None)?;
            app.db.set_download_progress(d.id, 0, None)?;
            app.db.set_download_state(
                d.id,
                DownloadState::Queued,
                Some("Local file was missing; downloading again"),
            )?;
            fixed += 1;
            continue;
        }
        let Some(item) = item else { continue };
        let Some(size) = item.part_size else { continue };
        // Only a path reserved for this item (never a recomputed one: it may be another's).
        let Some(fin) = app.db.kv_get(&path_key(&r))?.map(PathBuf::from) else {
            continue;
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
            let _ = app.db.kv_delete(&path_key(&r));
            let _ = app.db.kv_delete(&ranges_key(&r));
            fixed += 1;
        }
    }
    // Deferred items are re-checked later (everything here is idempotent).
    Ok(if deferred { None } else { Some(fixed) })
}

/// A file below the media folder whose folder is missing (e.g. a deleted season folder) while
/// the media folder itself is reachable: that is a real deletion.
fn media_dir_contains(media_dir: &Path, p: &Path) -> bool {
    p.starts_with(media_dir) && media_dir.is_dir()
}

/// Run reconcile off the runtime. Returns true when it completed (false = retry later).
async fn run_reconcile(app: &Arc<App>) -> bool {
    let a = app.clone();
    match tokio::task::spawn_blocking(move || reconcile(&a)).await {
        Ok(Ok(Some(n))) => {
            if n > 0 {
                tracing::info!("download reconcile: {n} downloads fixed up");
            }
            true
        }
        Ok(Ok(None)) => {
            tracing::info!("download reconcile postponed: media folder not reachable yet");
            false
        }
        Ok(Err(e)) => {
            tracing::warn!("download reconcile failed: {e:#}");
            true
        }
        Err(_) => true,
    }
}

// ---------------------------------------------------------------- file deletion

const PENDING_DELETE_KEY: &str = "download.pending_delete";

/// Delete files; returns those that exist but could not be deleted.
fn delete_files_now(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut failed = Vec::new();
    for f in files {
        match std::fs::remove_file(f) {
            Ok(()) => tracing::info!("deleted {}", f.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!("could not delete {}: {e}", f.display());
                failed.push(f.clone());
            }
        }
    }
    failed
}

fn remove_empty_parents(f: &Path, media_dir: &Path) {
    let mut dir = f.parent();
    while let Some(d) = dir {
        if !d.starts_with(media_dir) || d == media_dir || std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

fn pending_deletes(app: &App) -> Vec<String> {
    app.db
        .kv_get(PENDING_DELETE_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

fn add_pending_deletes(app: &App, files: &[PathBuf]) {
    let mut list = pending_deletes(app);
    for f in files {
        let s = f.to_string_lossy().into_owned();
        if !list.contains(&s) {
            list.push(s);
        }
    }
    let _ = app.db.kv_set(
        PENDING_DELETE_KEY,
        &serde_json::to_string(&list).unwrap_or_default(),
    );
}

/// Retry deleting files that were in use. Never deletes a path another item now uses.
async fn retry_pending_deletes(app: &Arc<App>) {
    let list = pending_deletes(app);
    if list.is_empty() {
        return;
    }
    let mut todo = Vec::new();
    for p in &list {
        let none = ItemRef {
            server_id: String::new(),
            rating_key: String::new(),
        };
        if !path_referenced_elsewhere(app, &none, Path::new(p)).unwrap_or(true) {
            todo.push(PathBuf::from(p));
        }
    }
    let media_dir = PathBuf::from(app.settings().media_dir);
    let left = tokio::task::spawn_blocking(move || {
        let failed = delete_files_now(&todo);
        for f in &todo {
            if !failed.contains(f) {
                remove_empty_parents(f, &media_dir);
            }
        }
        failed
    })
    .await
    .unwrap_or_default();
    let left: Vec<String> = left
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let _ = app.db.kv_set(
        PENDING_DELETE_KEY,
        &serde_json::to_string(&left).unwrap_or_default(),
    );
}

// No delete-on-reboot registration (MOVEFILE_DELAY_UNTIL_REBOOT): it can't be cancelled, so
// a file re-downloaded to that path later would be deleted at the next reboot. Pending
// deletes are retried periodically instead, and their paths count as taken meanwhile.

/// Normalized key for comparing paths the way NTFS does (case-insensitive).
fn path_cmp_key(p: &str) -> String {
    p.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// All paths reserved/used by items other than `r` (local files + in-progress reservations).
fn paths_of_others(c: &rusqlite::Connection, r: &ItemRef) -> rusqlite::Result<HashSet<String>> {
    let mine = path_key(r);
    let mut set = HashSet::new();
    let mut st = c.prepare("SELECT key, value FROM kv WHERE key LIKE 'download.path.%'")?;
    for row in st.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (k, v) = row?;
        if k != mine {
            set.insert(path_cmp_key(&v));
        }
    }
    let mut st = c.prepare(
        "SELECT local_path FROM items WHERE local_path IS NOT NULL AND NOT (server_id=?1 AND rating_key=?2)",
    )?;
    for row in st.query_map(params![r.server_id, r.rating_key], |row| {
        row.get::<_, String>(0)
    })? {
        set.insert(path_cmp_key(&row?));
    }
    let mut st = c.prepare(
        "SELECT local_thumb FROM items WHERE local_thumb IS NOT NULL AND NOT (server_id=?1 AND rating_key=?2)",
    )?;
    for row in st.query_map(params![r.server_id, r.rating_key], |row| {
        row.get::<_, String>(0)
    })? {
        set.insert(path_cmp_key(&row?));
    }
    Ok(set)
}

/// Whether `p` belongs to an item other than `r`: as its file, its reserved path, or the
/// `.part` of either (`p` may itself be a `.part`).
fn path_referenced_elsewhere(app: &App, r: &ItemRef, p: &Path) -> Result<bool> {
    let key = path_cmp_key(&p.to_string_lossy());
    let others = app.db.with(|c| paths_of_others(c, r))?;
    let part_key = path_cmp_key(&naming::part_path(p).to_string_lossy());
    let stripped = key.strip_suffix(".part");
    Ok(others.contains(&key)
        || others.contains(&part_key)
        || stripped.is_some_and(|k| others.contains(k)))
}

// ---------------------------------------------------------------- scheduler

/// Failed downloads are retried automatically after this long (servers come back, files get
/// restored, permissions get fixed).
const FAILED_AUTO_RETRY_MS: i64 = 3 * 3600 * 1000;

async fn scheduler(app: Arc<App>, inner: Arc<Inner>, mut reconciled: bool) {
    let mut events = app.events.subscribe();
    let mut last_space_check: Option<Instant> = None;
    let mut last_reconcile = Instant::now();
    let mut last_maintenance: Option<Instant> = None;
    loop {
        if app.shutdown.is_cancelled() {
            break;
        }
        let s = app.settings();
        inner
            .limiter
            .set_rate(s.bandwidth_limit_kbps.saturating_mul(1024));
        inner
            .yield_enabled
            .store(s.yield_to_browsing, Ordering::Relaxed);
        inner.min_free.store(
            s.min_free_space_mb.saturating_mul(1024 * 1024),
            Ordering::Relaxed,
        );
        let space_every = lock(&inner.cfg).space_check_interval;
        if last_space_check
            .map(|t| t.elapsed() >= space_every)
            .unwrap_or(true)
        {
            last_space_check = Some(Instant::now());
            resume_low_space(&app, &inner, &s).await;
        }
        if !reconciled && last_reconcile.elapsed() >= Duration::from_secs(60) {
            last_reconcile = Instant::now();
            reconciled = run_reconcile(&app).await;
        }
        if last_maintenance
            .map(|t| t.elapsed() >= Duration::from_secs(300))
            .unwrap_or(true)
        {
            last_maintenance = Some(Instant::now());
            if app.platform.media_available() {
                retry_pending_deletes(&app).await;
            }
            retry_failed(&app);
        }
        app.downloads.prune_live();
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

/// Re-queue downloads that failed long enough ago.
fn retry_failed(app: &Arc<App>) {
    let Ok(all) = app.db.downloads() else { return };
    for d in all {
        if d.state == DownloadState::Failed && now_ms() - d.updated_at >= FAILED_AUTO_RETRY_MS {
            tracing::info!("download {}: retrying after earlier failure", d.id);
            if set_state_if(
                app,
                d.id,
                &[DownloadState::Failed],
                DownloadState::Queued,
                d.error.as_deref(),
            ) {
                emit_state_id(app, d.id);
            }
        }
    }
}

/// Auto-resume downloads paused for low disk space once space is available again (also those
/// whose pause could not be written: the database was on the full disk).
async fn resume_low_space(app: &Arc<App>, inner: &Arc<Inner>, s: &Settings) {
    persist_overrides(app);
    let Ok(all) = app.db.downloads() else { return };
    if !all.iter().any(|d| {
        d.state == DownloadState::Paused
            && d.error
                .as_deref()
                .unwrap_or("")
                .starts_with(LOW_SPACE_PREFIX)
    }) {
        return;
    }
    let min_free = s.min_free_space_mb.saturating_mul(1024 * 1024);
    let free_now = transfer::free_space_cached(Path::new(&s.media_dir)).await;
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
        // Same criterion as starting a download (transfer::check_space): room for the whole
        // remaining size plus the reserve, so a resume doesn't immediately pause again.
        let ok = match free_now {
            Some(free) => {
                let remaining = d
                    .bytes_total
                    .map(|t| (t - d.bytes_done).max(0) as u64)
                    .unwrap_or(0);
                transfer::space_needed(free, min_free, remaining).is_none()
            }
            // Free space unknown: retry every few minutes (a write error re-pauses it).
            None => now_ms() - d.updated_at > 5 * 60 * 1000,
        };
        let now = Instant::now();
        if ok
            && lock(&inner.low_space).may_resume(d.id, now)
            && set_state_if(
                app,
                d.id,
                &[DownloadState::Paused],
                DownloadState::Queued,
                None,
            )
        {
            tracing::info!("download {}: disk space available again, resuming", d.id);
            lock(&inner.low_space).resumed(d.id, now);
            emit_state_id(app, d.id);
        }
    }
}

/// Start queued downloads up to the concurrency limit. Returns how long until the next
/// backoff expires (so the loop wakes in time).
fn schedule(app: &Arc<App>, inner: &Arc<Inner>, s: &Settings) -> Result<Duration> {
    let held = inner.held.load(Ordering::SeqCst) || !app.platform.media_available();
    let watched: HashSet<ItemRef> = lock(&inner.watched).keys().cloned().collect();
    let gate = network::gate(s.wifi_only, *lock(&inner.network), held);
    // Only the played file may run on a metered network, and only if the user said so.
    let only: Option<HashSet<ItemRef>> = gate.map(|why| {
        if why == network::WAITING_FOR_WIFI {
            let m = lock(&inner.metered);
            watched
                .iter()
                .filter(|r| m.get(*r) == Some(&true))
                .cloned()
                .collect()
        } else {
            HashSet::new()
        }
    });
    if let (Some(why), Some(only)) = (gate, &only) {
        // Stop running transfers (they keep their .part and resume later) and start nothing.
        let running: Vec<(i64, CancellationToken)> = lock(&inner.running)
            .iter()
            .filter(|(_, r)| !only.contains(&r.r))
            .map(|(id, r)| (*id, r.cancel.clone()))
            .collect();
        for (id, cancel) in running {
            if set_state_if(
                app,
                id,
                &[DownloadState::Downloading],
                DownloadState::Queued,
                None,
            ) {
                tracing::info!("download {id}: paused ({why})");
                cancel.cancel();
                emit_state_id(app, id);
            }
        }
        if only.is_empty() {
            return Ok(Duration::from_secs(5));
        }
    }
    let max = s.max_concurrent_downloads.max(1) as usize;
    let now = Instant::now();
    let mut next_wake = Duration::from_secs(5);
    let mut candidates = app.db.next_queued(500)?;
    let blocked_until = |d: &Download| {
        [
            lock(&inner.server_backoff)
                .get(&d.server_id)
                .map(|b| b.until),
            lock(&inner.item_backoff).get(&d.id).map(|b| b.until),
        ]
        .into_iter()
        .flatten()
        .filter(|u| *u > now)
        .max()
    };
    // Played files first, and while one of them downloads (or can start), nothing else.
    let is_watched = |d: &Download| {
        watched.contains(&ItemRef {
            server_id: d.server_id.clone(),
            rating_key: d.rating_key.clone(),
        })
    };
    if !watched.is_empty() {
        for r in &watched {
            if let Some(d) = app.db.download_for(r)? {
                if d.state == DownloadState::Queued && !candidates.iter().any(|c| c.id == d.id) {
                    candidates.push(d);
                }
            }
        }
        candidates.sort_by_key(|d| !is_watched(d));
        let playing_running = lock(&inner.running).values().any(|x| watched.contains(&x.r));
        let playing_startable = candidates
            .iter()
            .any(|d| is_watched(d) && blocked_until(d).is_none());
        if playing_running || playing_startable {
            candidates.retain(|d| is_watched(d));
            let others: Vec<(i64, CancellationToken)> = lock(&inner.running)
                .iter()
                .filter(|(_, x)| !watched.contains(&x.r))
                .map(|(id, x)| (*id, x.cancel.clone()))
                .collect();
            for (id, cancel) in others {
                if set_state_if(
                    app,
                    id,
                    &[DownloadState::Downloading],
                    DownloadState::Queued,
                    None,
                ) {
                    tracing::info!("download {id}: waiting while a downloading file is played");
                    cancel.cancel();
                    emit_state_id(app, id);
                }
            }
        }
    }
    if let Some(only) = &only {
        candidates.retain(|d| {
            only.contains(&ItemRef {
                server_id: d.server_id.clone(),
                rating_key: d.rating_key.clone(),
            })
        });
    }
    for d in candidates {
        if lock(&inner.running).contains_key(&d.id) {
            continue;
        }
        let playing = is_watched(&d);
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
        // One file per show/group at a time: E01 gets all the bandwidth and is watchable
        // first. An earlier episode arriving while a later one runs takes its place.
        let group = group_of(d.priority);
        let same_group = {
            let running = lock(&inner.running);
            running
                .iter()
                .filter(|_| !playing)
                .filter(|(_, r)| group_of(r.priority) == group)
                .map(|(id, r)| (*id, r.priority, r.cancel.clone()))
                .max_by_key(|x| x.1)
        };
        if let Some((vid, vprio, vcancel)) = same_group {
            let has_history = lock(&inner.server_backoff).contains_key(&d.server_id)
                || lock(&inner.item_backoff).contains_key(&d.id);
            if vprio > d.priority
                && !has_history
                && set_state_if(
                    app,
                    vid,
                    &[DownloadState::Downloading],
                    DownloadState::Queued,
                    None,
                )
            {
                tracing::info!("download {vid}: yielding to earlier episode {}", d.id);
                vcancel.cancel();
                emit_state_id(app, vid);
            }
            // Start it once the other file of its group has stopped; meanwhile the slot goes
            // to the next group.
            continue;
        }
        let active = lock(&inner.running).len();
        if active >= max && !playing {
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
        // Register the cancel token BEFORE the state change, so a pause/remove racing with
        // us either prevents the start (state no longer queued) or finds the token.
        let cancel = app.shutdown.child_token();
        let finished = CancellationToken::new();
        lock(&inner.running).insert(
            d.id,
            Running {
                cancel: cancel.clone(),
                finished: finished.clone(),
                priority: d.priority,
                server_id: d.server_id.clone(),
                r: ItemRef {
                    server_id: d.server_id.clone(),
                    rating_key: d.rating_key.clone(),
                },
            },
        );
        if !set_state_if(
            app,
            d.id,
            &[DownloadState::Queued],
            DownloadState::Downloading,
            None,
        ) || cancel.is_cancelled()
        {
            lock(&inner.running).remove(&d.id);
            finished.cancel();
            continue;
        }
        emit_state_id(app, d.id);
        let (app2, inner2) = (app.clone(), inner.clone());
        tokio::spawn(async move {
            let id = d.id;
            let outcome = process(&app2, &inner2, d, &cancel).await;
            handle_outcome(&app2, &inner2, id, outcome, &cancel);
            lock(&inner2.running).remove(&id);
            lock(&inner2.live).remove(&id);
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
    /// Probably-transient but slow-to-heal condition (file missing on a sleeping server disk,
    /// access denied during token rotation, file locked by antivirus): retry after minutes to
    /// hours instead of failing for good.
    LongRetry(String),
    Failed(String),
    LowSpace(String),
}

fn fmt_delay(d: Duration) -> String {
    let s = d.as_secs().max(1);
    if s < 120 {
        format!("{s}s")
    } else if s < 7200 {
        format!("{} min", s / 60)
    } else {
        format!("{} h", s / 3600)
    }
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
        Outcome::LongRetry(msg) => {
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
            let delay = {
                let mut m = lock(&inner.item_backoff);
                let failures = m.get(&id).map(|b| b.failures).unwrap_or(0) + 1;
                let d = cfg.long_backoff(failures);
                m.insert(
                    id,
                    Backoff {
                        failures,
                        until: Instant::now() + d,
                    },
                );
                d
            };
            let text = format!("{msg} (retrying in {})", fmt_delay(delay));
            tracing::warn!("download {id}: {text}");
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
            let mut paused = set_state_if(
                app,
                id,
                &[DownloadState::Downloading],
                DownloadState::Paused,
                Some(&text),
            );
            if !paused
                && app
                    .db
                    .download(id)
                    .ok()
                    .flatten()
                    .is_some_and(|d| d.state == DownloadState::Downloading)
            {
                // The disk is completely full and the database lives on it: the pause can't be
                // written. Keep it in memory (all readers see it; the auto-resume checks it and
                // writes it once space is back) instead of leaving a stuck "downloading" row.
                tracing::warn!("download {id}: low-space pause kept in memory until it can be saved");
                app.db
                    .set_download_override(id, DownloadState::Paused, Some(text.clone()));
                paused = true;
            }
            if paused {
                emit_state_id(app, id);
                if lock(&inner.low_space).paused(id, Instant::now()) {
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
}

// ---------------------------------------------------------------- one download attempt

struct DbObserver {
    app: Arc<App>,
    inner: Arc<Inner>,
    id: i64,
    r: ItemRef,
    start_done: AtomicU64,
    progressed: std::sync::atomic::AtomicBool,
    /// Validators of the data being written (stored with recorded ranges).
    vals: Mutex<(Option<String>, Option<String>)>,
    live: Arc<LiveFile>,
}

impl DbObserver {
    fn set_ranges(&self, total: u64, extra: &[(u64, u64)]) {
        let key = ranges_key(&self.r);
        if extra.is_empty() {
            let _ = self.app.db.kv_delete(&key);
            return;
        }
        let (etag, last_modified) = lock(&self.vals).clone();
        let rec = RecordedRanges {
            etag,
            last_modified,
            total,
            ranges: extra.to_vec(),
        };
        if let Ok(v) = serde_json::to_string(&rec) {
            let _ = self.app.db.kv_set(&key, &v);
        }
    }
}

impl Observer for DbObserver {
    fn validators(&self, etag: Option<&str>, last_modified: Option<&str>) {
        *lock(&self.vals) = (etag.map(String::from), last_modified.map(String::from));
        if let Err(e) = self
            .app
            .db
            .set_download_validators(self.id, etag, last_modified)
        {
            tracing::warn!("download {}: store validators: {e:#}", self.id);
        }
    }
    fn started(&self, offset: u64, total: u64) {
        // Data may now be written anywhere past `offset`: old ranges are void until re-recorded.
        let _ = self.app.db.kv_delete(&ranges_key(&self.r));
        self.start_done.store(offset, Ordering::Relaxed);
        let _ = self
            .app
            .db
            .set_download_progress(self.id, offset as i64, Some(total as i64));
        if offset > 0 {
            tracing::info!("download {}: resuming at {offset} of {total}", self.id);
        }
    }
    fn progress(&self, done: u64, received: u64, total: u64, speed_bps: u64) {
        lock(&self.inner.live).insert(self.id, (received, speed_bps));
        self.app.emit(AppEvent::DownloadProgress {
            id: self.id,
            server_id: self.r.server_id.clone(),
            rating_key: self.r.rating_key.clone(),
            bytes_done: done as i64,
            bytes_total: Some(total as i64),
            speed_bps,
            bytes_received: received as i64,
        });
    }
    fn checkpoint(&self, durable: u64, total: u64) {
        self.checkpoint_ranges(durable, total, &[]);
    }
    fn checkpoint_ranges(&self, durable: u64, total: u64, extra: &[(u64, u64)]) {
        self.set_ranges(total, extra);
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
        let _ = self.app.db.kv_delete(&ranges_key(&self.r));
        let _ = self.app.db.kv_delete(&sparse_key(&self.r));
        let _ = self.app.db.set_download_progress(self.id, 0, None);
        if self.app.downloads.is_watched(&self.r) {
            self.app.player.source_changed(
                &self.app,
                &self.r,
                "The file changed on the server; it is downloaded again from the start.",
            );
        }
    }
    fn live(&self) -> Option<Arc<LiveFile>> {
        Some(self.live.clone())
    }
    fn mark_sparse(&self) {
        // Must be durable before the first out-of-order write (WAL + synchronous=FULL).
        if let Err(e) = self.app.db.kv_set(&sparse_key(&self.r), "1") {
            tracing::warn!("download {}: record sparse state: {e:#}", self.id);
        }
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
    // Leave out routes that failed recently (unless nothing else is left).
    let all = route_candidates(app, server_id, &ep.base_url);
    let ttl = lock(&inner.bench_cfg).bad_route_ttl;
    let candidates: Vec<String> = {
        let bad = lock(&inner.bad_routes);
        let ok: Vec<String> = all
            .iter()
            .filter(|b| bad.get(*b).is_none_or(|t| t.elapsed() >= ttl))
            .cloned()
            .collect();
        if ok.is_empty() {
            all
        } else {
            ok
        }
    };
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
    {
        let mut bad = lock(&inner.bad_routes);
        for smp in &samples {
            if smp.bps.is_none() {
                bad.insert(smp.base.clone(), Instant::now());
            } else {
                bad.remove(&smp.base);
            }
        }
    }
    let best = route::best(&samples)?;
    let entry = RouteEntry {
        base: best.base.clone(),
        bps: best.bps.unwrap_or(0),
        at: Instant::now(),
        benched_at: Some(Instant::now()),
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
        benched_at: Some(Instant::now()),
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
                benched_at: None,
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
/// Mark the server's route stale so the next transfer re-benchmarks. Soft failures (drops,
/// stalls, slowness) re-benchmark at most every `BenchConfig::min_rebench_interval`; when `failed_base` could
/// not be connected to at all, re-pick right away and avoid that route for a while.
fn forget_route(inner: &Inner, server_id: &str, failed_base: Option<&str>) {
    if let Some(b) = failed_base {
        lock(&inner.bad_routes).insert(b.to_string(), Instant::now());
    }
    if let Some(e) = lock(&inner.routes).get_mut(server_id) {
        let min = lock(&inner.bench_cfg).min_rebench_interval;
        let recently = e.benched_at.is_some_and(|t| t.elapsed() < min);
        if failed_base.is_some() || !recently {
            e.at = Instant::now()
                .checked_sub(ROUTE_TTL + Duration::from_secs(1))
                .unwrap_or(e.at);
        }
    }
}

/// Final path for an item: reserved on the first attempt (so metadata or media_dir changes
/// don't orphan a .part) and unique among all items, completed or in progress. The check and
/// the reservation happen in one transaction, comparing case-insensitively like NTFS. Two
/// items with the same name (same movie on two servers, "Movies" + "4K Movies") get
/// " [<ratingKey>]" (then also a short server id) appended.
fn target_path(app: &App, item: &Item) -> Result<PathBuf> {
    anyhow::ensure!(app.platform.media_available(), "Reconnect the media drive");
    let r = item.item_ref();
    if let Some(p) = &item.local_path {
        return Ok(PathBuf::from(p));
    }
    let base = naming::final_path(Path::new(&app.settings().media_dir), item);
    let key = path_key(&r);
    let path = app.db.with(|c| {
        let tx = c.unchecked_transaction()?;
        let mut taken = paths_of_others(&tx, &r)?;
        let pending: Option<String> = tx
            .query_row(
                "SELECT value FROM kv WHERE key=?1",
                [PENDING_DELETE_KEY],
                |row| row.get(0),
            )
            .optional()?;
        let pending: Vec<String> = pending
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default();
        taken.extend(pending.iter().map(|p| path_cmp_key(p)));
        let mine: Option<String> = tx
            .query_row("SELECT value FROM kv WHERE key=?1", [&key], |row| row.get(0))
            .optional()?;
        if let Some(m) = &mine {
            if !taken.contains(&path_cmp_key(m)) {
                return Ok(m.clone());
            }
            tracing::warn!("download path {m} is also used by another item; choosing a new one");
        }
        // Files on disk that aren't ours (a user's file, leftovers) are never reused.
        let on_disk = |p: &Path| {
            p.symlink_metadata().is_ok() || naming::part_path(p).symlink_metadata().is_ok()
        };
        let chosen = unique_path(&base, item, &taken, &on_disk);
        tx.execute(
            "INSERT INTO kv(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, chosen],
        )?;
        tx.commit()?;
        Ok(chosen)
    })?;
    Ok(PathBuf::from(path))
}

/// First of `base`, `base [rk]`, `base [rk-server]`, `base [rk-server-N]` not in `taken` and
/// not existing on disk.
fn unique_path(
    base: &Path,
    item: &Item,
    taken: &HashSet<String>,
    on_disk: &dyn Fn(&Path) -> bool,
) -> String {
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = naming::extension(item);
    let rk = naming::sanitize_component(&item.rating_key, 20);
    let sid: String = item
        .server_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    let free = |p: &Path| !taken.contains(&path_cmp_key(&p.to_string_lossy())) && !on_disk(p);
    if free(base) {
        return base.to_string_lossy().into_owned();
    }
    for n in 0.. {
        let suffix = match n {
            0 => format!(" [{rk}]"),
            1 => format!(" [{rk}-{sid}]"),
            n => format!(" [{rk}-{sid}-{n}]"),
        };
        let p = base.with_file_name(format!("{stem}{suffix}.{ext}"));
        if free(&p) {
            return p.to_string_lossy().into_owned();
        }
    }
    unreachable!()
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
    let mut relocations = 0u32;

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
        // (Blocking: checks the filesystem for existing files.)
        let fin = {
            let (a, it) = (app.clone(), item.clone());
            tokio::task::spawn_blocking(move || target_path(&a, &it))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
        };
        let fin = match fin {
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
            if m.len() == exp && !tokio::fs::try_exists(&part).await.unwrap_or(false) {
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
        // A .part we have no validators for, longer than what this download checkpointed,
        // was not written by this download (e.g. a name collision from an older version):
        // never resume it.
        if cur.etag.is_none() && cur.last_modified.is_none() {
            let done = cur.bytes_done.max(0) as u64;
            if let Ok(m) = tokio::fs::metadata(&part).await {
                if m.len() > done {
                    tracing::warn!(
                        "download {}: discarding unverifiable partial file {}",
                        d.id,
                        part.display()
                    );
                    let f = tokio::fs::OpenOptions::new().write(true).open(&part).await;
                    if let Ok(f) = f {
                        let _ = f.set_len(done).await;
                        let _ = f.sync_all().await;
                    }
                }
            }
        }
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
            durable_ranges: load_ranges(app, &r, &cur.etag, &cur.last_modified, expected),
            sparse: app.db.kv_get(&sparse_key(&r)).ok().flatten().is_some(),
        };
        let mut cfg = lock(&inner.cfg).clone();
        cfg.min_free_bytes = inner.min_free.load(Ordering::Relaxed);
        // Running transfers follow changes of the setting in their periodic space checks.
        cfg.min_free_live = Some(inner.min_free.clone());
        cfg.connections = app
            .settings()
            .download_connections_per_file
            .clamp(1, transfer::MAX_CONNECTIONS);
        // Re-route when the sustained speed falls far below what the route benchmarked
        // (shared fairly between this server's running files), unless a bandwidth limit
        // below that is what slows us down.
        let same_server = lock(&inner.running)
            .values()
            .filter(|x| x.server_id == r.server_id)
            .count()
            .max(1) as u64;
        // The guard itself ignores time during which the limiter (cap or yield) holds the
        // rate below the route's speed; a static cap below it disables the guard outright.
        let limit = inner.limiter.rate();
        cfg.expected_bps = route.bps;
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
            vals: Mutex::new((job.etag.clone(), job.last_modified.clone())),
            live: app.downloads.live_for_transfer(&r),
        };
        let res =
            transfer::run_transfer(&inner.http, &job, &cfg, &inner.limiter, cancel, &obs).await;
        match res {
            Ok(size) => return finish(app, inner, &d, &item, &fin, size).await,
            Err(TransferError::Cancelled) => return Outcome::Cancelled,
            Err(TransferError::Slow(m)) => {
                tracing::info!("download {}: {m}; re-checking routes", d.id);
                forget_route(inner, &r.server_id, None);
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
                // This route could not even be connected to: re-pick now, avoid it for a while.
                forget_route(inner, &r.server_id, Some(&route.base));
                backend.invalidate(app, &r.server_id);
                return Outcome::Retry {
                    server: true,
                    msg: format!("server unreachable: {m}"),
                };
            }
            Err(TransferError::Retry(m)) => {
                forget_route(inner, &r.server_id, None);
                backend.invalidate(app, &r.server_id);
                return Outcome::Retry {
                    server: false,
                    msg: m,
                };
            }
            Err(TransferError::DiskFull(m)) => return Outcome::LowSpace(m),
            Err(TransferError::TargetExists(p)) => {
                relocations += 1;
                let ours = item
                    .local_path
                    .as_deref()
                    .is_some_and(|lp| path_cmp_key(lp) == path_cmp_key(&p.to_string_lossy()));
                if relocations > 3 {
                    return Outcome::Retry {
                        server: false,
                        msg: format!("could not place the finished file at {}", p.display()),
                    };
                }
                if ours {
                    // Our own older copy of this item (being replaced by a re-download).
                    if let Err(e) = tokio::fs::remove_file(&p).await {
                        return Outcome::Retry {
                            server: false,
                            msg: format!("could not replace {}: {e}", p.display()),
                        };
                    }
                    continue;
                }
                // Someone else's file appeared there: keep it, pick another name and move the
                // finished .part there.
                tracing::warn!(
                    "download {}: {} appeared meanwhile and is not ours; choosing another name",
                    d.id,
                    p.display()
                );
                let _ = app.db.kv_delete(&path_key(&r));
                let new = {
                    let (a, it) = (app.clone(), item.clone());
                    tokio::task::spawn_blocking(move || target_path(&a, &it))
                        .await
                        .unwrap_or_else(|e| Err(anyhow::anyhow!("{e}")))
                };
                let moved = match new {
                    Ok(n) => {
                        if let Some(dir) = n.parent() {
                            let _ = tokio::fs::create_dir_all(dir).await;
                        }
                        transfer::rename_no_replace(&part, &naming::part_path(&n)).await
                    }
                    Err(e) => Err(std::io::Error::other(e.to_string())),
                };
                if let Err(e) = moved {
                    return Outcome::Retry {
                        server: false,
                        msg: format!("could not move the finished file: {e}"),
                    };
                }
                continue;
            }
            Err(TransferError::Io(m)) => {
                let attempts = app
                    .db
                    .download(d.id)
                    .ok()
                    .flatten()
                    .map(|x| x.attempts)
                    .unwrap_or(0);
                if attempts >= 10 {
                    return Outcome::LongRetry(format!(
                        "Cannot write file {}: {m}",
                        part.display()
                    ));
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
                    return Outcome::LongRetry(format!("Access denied by server ({e})"));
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
                    return if is_gone {
                        // May be a sleeping/unmounted server disk: keep retrying, slowly.
                        Outcome::LongRetry(missing_file_message(app, &backend, &r, &e).await)
                    } else {
                        Outcome::Failed(e.to_string())
                    };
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
                    return if is_gone {
                        Outcome::LongRetry(missing_file_message(app, &backend, &r, &e).await)
                    } else {
                        Outcome::Failed(e.to_string())
                    };
                }
                if size_changed {
                    tracing::warn!("download {}: remote file changed, restarting", d.id);
                    if let Some(f) = lock(&inner.files).get(&r) {
                        f.restarted();
                    }
                    if app.downloads.is_watched(&r) {
                        app.player.source_changed(
                            app,
                            &r,
                            "The file changed on the server; it is downloaded again from the start.",
                        );
                    }
                    // The file goes first: while it exists, the sparse flag must stay (a
                    // sparse file trusts only bytes_done, set to 0 below).
                    let removed = match tokio::fs::remove_file(&part).await {
                        Ok(()) => true,
                        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                    };
                    let _ = app.db.kv_delete(&ranges_key(&r));
                    if removed {
                        let _ = app.db.kv_delete(&sparse_key(&r));
                    }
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
    let _ = app.db.kv_delete(&ranges_key(&r));
    let _ = app.db.kv_delete(&sparse_key(&r));
    if let Some(f) = lock(&inner.files).get(&r) {
        f.finalized(fin);
    }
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
    anyhow::ensure!(app.platform.media_available(), "Reconnect the media drive");
    tokio::fs::write(&tmp, &bytes).await?;
    tokio::fs::rename(&tmp, dest).await?;
    app.db
        .set_item_local_thumb(r, Some(&dest.to_string_lossy()))?;
    Ok(())
}
