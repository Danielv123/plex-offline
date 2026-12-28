//! Resumable single-file HTTP transfer into `<final>.part`, renamed atomically on success.
//!
//! Independent of `App`/Plex so it can be tested against a mock server: give it a full URL,
//! headers, target paths and the stored validators.
use super::limiter::RateLimiter;
use futures::StreamExt;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE};
use std::fmt;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio_util::sync::CancellationToken;

/// Upper bound of `connections` (the setting is clamped to this).
pub const MAX_CONNECTIONS: u32 = 16;

#[derive(Clone, Debug)]
pub struct TransferConfig {
    /// Max time without receiving any body bytes before the connection is considered stalled.
    pub read_timeout: Duration,
    /// Max time to wait for response headers.
    pub response_timeout: Duration,
    /// Flush + fsync after this many bytes...
    pub sync_bytes: u64,
    /// ...or after this much time, whichever comes first.
    pub sync_interval: Duration,
    /// Minimum interval between progress callbacks.
    pub progress_interval: Duration,
    /// Keep at least this many bytes free on the target volume (0 = no check).
    pub min_free_bytes: u64,
    /// Retry backoff (used by the scheduler).
    pub backoff_base: Duration,
    pub backoff_cap: Duration,
    /// Parallel Range connections per file (1 = single stream).
    pub connections: u32,
    /// Size of one Range segment when `connections > 1`.
    pub segment_size: u64,
    /// Abort with `TransferError::Slow` when the average speed over `slow_window` stays below
    /// this (0 = off). Used to trigger a route re-benchmark.
    pub min_speed_bps: u64,
    pub slow_window: Duration,
    /// Combined rate the route is expected to deliver (benchmark). While the bandwidth limiter
    /// (user cap or yielding to browsing) holds the rate below this, the speed guard doesn't
    /// count time: throttling is never mistaken for a slow route. 0 = any limit pauses it.
    pub expected_bps: u64,
    /// How often the scheduler checks whether low-space pauses can resume.
    pub space_check_interval: Duration,
    /// Live free-space reserve (the setting, updated while transfers run); overrides
    /// `min_free_bytes` when set.
    pub min_free_live: Option<std::sync::Arc<crate::atomic::AtomicU64>>,
    /// Backoff for slow-to-heal conditions (scheduler `LongRetry`): base doubling to cap.
    pub long_backoff_base: Duration,
    pub long_backoff_cap: Duration,
}

impl Default for TransferConfig {
    fn default() -> Self {
        TransferConfig {
            read_timeout: Duration::from_secs(30),
            response_timeout: Duration::from_secs(30),
            sync_bytes: 8 * 1024 * 1024,
            sync_interval: Duration::from_secs(2),
            progress_interval: Duration::from_millis(500),
            min_free_bytes: 0,
            backoff_base: Duration::from_secs(2),
            backoff_cap: Duration::from_secs(60),
            connections: 1,
            segment_size: 4 * 1024 * 1024,
            min_speed_bps: 0,
            slow_window: Duration::from_secs(60),
            expected_bps: 0,
            space_check_interval: Duration::from_secs(15),
            min_free_live: None,
            long_backoff_base: Duration::from_secs(5 * 60),
            long_backoff_cap: Duration::from_secs(6 * 3600),
        }
    }
}

impl TransferConfig {
    /// How far below the `.part` length the last fsync'ed checkpoint may legitimately be:
    /// unsynced data is bounded by one sync interval worth of bytes plus one piece/buffer.
    /// Within this window we resume from the checkpoint (power-loss safety).
    pub fn resume_window(&self) -> u64 {
        // Segmented: out-of-order writes stay within `connections * segment_size` past the
        // contiguous written prefix, which itself is at most ~sync_bytes past the checkpoint.
        // Sized for the most connections a previous session may have used, so a .part left by
        // a segmented session is safe whatever engine/setting resumes it.
        let seg = self.segment_size;
        self.sync_bytes
            .saturating_add(seg.saturating_mul(MAX_CONNECTIONS as u64))
            + seg
            + (1 << 20)
    }

    /// Current free-space reserve: the live setting when attached, else `min_free_bytes`.
    pub fn min_free(&self) -> u64 {
        self.min_free_live
            .as_ref()
            .map(|a| a.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(self.min_free_bytes)
    }

    /// Long backoff (minutes -> hours) for the n-th consecutive slow-to-heal failure.
    pub fn long_backoff(&self, failures: u32) -> Duration {
        let exp = failures.saturating_sub(1).min(20);
        self.long_backoff_base
            .saturating_mul(1u32 << exp)
            .min(self.long_backoff_cap)
    }

    /// Exponential backoff for the n-th consecutive failure (1-based), with +-20% jitter.
    pub fn backoff(&self, failures: u32) -> Duration {
        let exp = failures.saturating_sub(1).min(20);
        let d = self
            .backoff_base
            .saturating_mul(1u32 << exp)
            .min(self.backoff_cap);
        let jitter = 0.8 + rand::random::<f64>() * 0.4;
        d.mul_f64(jitter).min(self.backoff_cap)
    }
}

/// One file to fetch.
#[derive(Clone, Debug)]
pub struct TransferJob {
    /// Full URL of the remote file.
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub part_path: PathBuf,
    pub final_path: PathBuf,
    /// Size from metadata, if known. The server's reported total must match.
    pub expected_size: Option<u64>,
    /// Validators stored from a previous attempt (None = unknown).
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Last offset known to be fsync'ed (persisted in db). The .part length is the upper bound
    /// of the resume offset; this hint lets us re-fetch the not-yet-synced tail after a power
    /// loss (where the file length may include unwritten blocks). Never trusted above the
    /// .part length.
    pub durable_hint: Option<u64>,
    /// Segmented transfers: byte ranges `[a, b)` beyond `durable_hint` that were fsync'ed
    /// (recorded via `Observer::checkpoint_ranges` for these validators and size). Only
    /// trusted below the `.part` length and at or above the resume offset.
    pub durable_ranges: Vec<(u64, u64)>,
    /// A previous session wrote far beyond the contiguous prefix (playback-first order, see
    /// `Observer::mark_sparse`): the `.part` length says nothing about what was written, so
    /// resume trusts only `durable_hint` + `durable_ranges`. Such jobs always use the
    /// segmented engine.
    pub sparse: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferError {
    /// Cancelled via the token (pause/remove/shutdown). The .part is flushed and kept.
    Cancelled,
    /// Could not reach the server at all (connection refused, DNS, TLS, connect timeout).
    Connect(String),
    /// Transient failure mid-way (dropped connection, stall, 5xx). Progress is kept; retry.
    Retry(String),
    /// Non-retryable HTTP status (4xx).
    Http { status: u16, message: String },
    /// Remote size differs from the expected size (file replaced on the server).
    SizeMismatch { expected: u64, remote: u64 },
    /// Disk full / below the free space minimum.
    DiskFull(String),
    /// Local filesystem error.
    Io(String),
    /// Sustained speed far below what the route promised: re-pick the route and continue.
    Slow(String),
    /// The download is complete, but a file we don't own appeared at the final path; it is
    /// never replaced. The complete `.part` is left in place.
    TargetExists(PathBuf),
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransferError::Cancelled => write!(f, "cancelled"),
            TransferError::Connect(m) => write!(f, "server unreachable: {m}"),
            TransferError::Retry(m) => write!(f, "{m}"),
            TransferError::Http { status, message } => write!(f, "HTTP {status}: {message}"),
            TransferError::SizeMismatch { expected, remote } => {
                write!(
                    f,
                    "remote file size changed (expected {expected} bytes, server has {remote})"
                )
            }
            TransferError::DiskFull(m) => write!(f, "{m}"),
            TransferError::Io(m) => write!(f, "file error: {m}"),
            TransferError::Slow(m) => write!(f, "{m}"),
            TransferError::TargetExists(p) => {
                write!(f, "a different file already exists at {}", p.display())
            }
        }
    }
}

impl std::error::Error for TransferError {}

/// Callbacks from a running transfer (all cheap; called on the transfer task).
pub trait Observer: Send + Sync {
    /// The server's validators (store them; they are compared on the next resume).
    fn validators(&self, _etag: Option<&str>, _last_modified: Option<&str>) {}
    /// Data is about to flow from `offset` of `total`. Previously recorded ranges no longer
    /// apply until the next `checkpoint_ranges`.
    fn started(&self, _offset: u64, _total: u64) {}
    /// Throttled progress (every `progress_interval`). `done` is written to disk in order;
    /// `received` also counts fetched data still in memory (segmented transfers).
    fn progress(&self, _done: u64, _received: u64, _total: u64, _speed_bps: u64) {}
    /// Everything up to `durable` is flushed and fsync'ed (and no ranges beyond it are).
    fn checkpoint(&self, _durable: u64, _total: u64) {}
    /// Everything up to `durable` and every range in `extra` (`[a, b)`, beyond `durable`) is
    /// flushed and fsync'ed. Persist both (pass `extra` back as `TransferJob::durable_ranges`).
    fn checkpoint_ranges(&self, durable: u64, total: u64, _extra: &[(u64, u64)]) {
        self.checkpoint(durable, total);
    }
    /// The partial file was discarded and the transfer restarts from 0.
    fn restarted(&self, _reason: &str) {}
    /// Live view of the file (play while downloading): the engine publishes every written
    /// range there and takes playback hints from it.
    fn live(&self) -> Option<std::sync::Arc<super::live::LiveFile>> {
        None
    }
    /// The engine is about to write far beyond the contiguous prefix (playback-first order).
    /// Persist that the `.part` length can't be trusted on resume (see `TransferJob::sparse`)
    /// before returning: it must be durable before such data reaches the file.
    fn mark_sparse(&self) {}
}

/// Marks the live file idle when a transfer session ends, whichever way it ends.
pub(super) struct LiveSession(pub Option<std::sync::Arc<super::live::LiveFile>>);

impl Drop for LiveSession {
    fn drop(&mut self) {
        if let Some(l) = &self.0 {
            l.ended();
        }
    }
}

pub(super) fn io_err(e: std::io::Error) -> TransferError {
    if is_disk_full(&e) {
        TransferError::DiskFull(format!("Disk full: {e}"))
    } else {
        TransferError::Io(e.to_string())
    }
}

pub fn is_disk_full(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::StorageFull || e.kind() == std::io::ErrorKind::QuotaExceeded
    {
        return true;
    }
    // Windows: ERROR_HANDLE_DISK_FULL (39), ERROR_DISK_FULL (112); unix ENOSPC (28).
    matches!(e.raw_os_error(), Some(39) | Some(112)) || (cfg!(unix) && e.raw_os_error() == Some(28))
}

pub(super) async fn file_len(p: &Path) -> Result<u64, TransferError> {
    match tokio::fs::metadata(p).await {
        Ok(m) => Ok(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(io_err(e)),
    }
}

pub(super) async fn truncate(p: &Path, len: u64) -> Result<(), TransferError> {
    let f = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(p)
        .await
        .map_err(io_err)?;
    f.set_len(len).await.map_err(io_err)?;
    f.sync_all().await.map_err(io_err)?;
    Ok(())
}

/// Resume offset: the .part length, lowered to the last fsync'ed offset if that is within one
/// sync window below it (power-loss safety). Never above the .part length.
pub fn resume_offset(part_len: u64, durable_hint: Option<u64>, window: u64) -> u64 {
    match durable_hint {
        Some(h) if h <= part_len => h.max(part_len.saturating_sub(window)),
        _ => part_len,
    }
}

/// Parse `bytes a-b/total` (total may be `*`).
pub(super) fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let v = v.trim().strip_prefix("bytes")?.trim();
    let (range, total) = v.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse().ok()?)
    };
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?, total))
}

pub(super) fn header_str(
    resp: &reqwest::Response,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// True when the remote file is known to differ from the stored validators.
pub(super) fn validators_changed(
    stored: &(Option<String>, Option<String>),
    new: &(Option<String>, Option<String>),
) -> bool {
    // Weak/strong prefix differences (W/"x" vs "x") are not a content change.
    fn norm(s: &str) -> &str {
        s.trim().trim_start_matches("W/")
    }
    if let (Some(a), Some(b)) = (&stored.0, &new.0) {
        if norm(a) != norm(b) {
            return true;
        }
    }
    if let (Some(a), Some(b)) = (&stored.1, &new.1) {
        if a.trim() != b.trim() {
            return true;
        }
    }
    false
}

/// Free bytes on the volume of `dir`, without blocking the runtime: the Win32 call (which can
/// hang for a long time on a sleeping SMB/USB drive) runs on the blocking pool with a timeout,
/// and results are cached for 15 s. None = unknown.
pub async fn free_space_cached(dir: &Path) -> Option<u64> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    #[cfg(test)]
    if let Some(v) = test_free_space(dir) {
        return v;
    }
    static CACHE: Mutex<Option<HashMap<PathBuf, (Instant, Option<u64>)>>> = Mutex::new(None);
    let key = dir.to_path_buf();
    if let Some((t, v)) = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .get(&key)
    {
        if t.elapsed() < Duration::from_secs(15) {
            return *v;
        }
    }
    let k2 = key.clone();
    let v = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || crate::app::system::free_space(&k2)),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .flatten();
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(key, (Instant::now(), v));
    v
}

#[cfg(test)]
static TEST_FREE: std::sync::Mutex<Vec<(PathBuf, Option<u64>)>> = std::sync::Mutex::new(Vec::new());

/// Test hook: pretend `dir` (and everything below it) has `free` bytes free.
#[cfg(test)]
pub(super) fn set_test_free_space(dir: &Path, free: Option<u64>) {
    let mut v = TEST_FREE.lock().unwrap_or_else(|e| e.into_inner());
    v.retain(|(d, _)| d != dir);
    v.push((dir.to_path_buf(), free));
}

#[cfg(test)]
fn test_free_space(dir: &Path) -> Option<Option<u64>> {
    let v = TEST_FREE.lock().unwrap_or_else(|e| e.into_inner());
    v.iter().find(|(d, _)| dir.starts_with(d)).map(|(_, f)| *f)
}

/// The one disk-space criterion, used both to start/resume a download and by the
/// auto-resume of low-space pauses: room for everything still to download plus the reserve.
/// Returns None when that fits, else the bytes needed free.
pub fn space_needed(free: u64, reserve: u64, remaining: u64) -> Option<u64> {
    let need = reserve.saturating_add(remaining);
    (free < need).then_some(need)
}

pub fn fmt_gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

/// Fails with `DiskFull` unless `need` bytes plus the `min_free` reserve fit (see `space_needed`).
pub(super) async fn check_space(dir: &Path, min_free: u64, need: u64) -> Result<(), TransferError> {
    if min_free == 0 {
        return Ok(());
    }
    if let Some(free) = free_space_cached(dir).await {
        if let Some(n) = space_needed(free, min_free, need) {
            return Err(TransferError::DiskFull(format!(
                "Low disk space: needs {} free ({} available)",
                fmt_gb(n),
                fmt_gb(free)
            )));
        }
    }
    Ok(())
}

pub(super) async fn sync(w: &mut BufWriter<tokio::fs::File>) -> Result<(), TransferError> {
    w.flush().await.map_err(io_err)?;
    w.get_ref().sync_data().await.map_err(io_err)?;
    Ok(())
}

/// Download `job.url` into `job.part_path` (resuming from its length) and rename it to
/// `job.final_path` once complete and verified. Returns the final size.
///
/// With `cfg.connections > 1` and a known size of at least two segments, the file is fetched
/// with parallel Range requests (see `segmented`); otherwise with one stream.
pub async fn run_transfer(
    http: &reqwest::Client,
    job: &TransferJob,
    cfg: &TransferConfig,
    limiter: &RateLimiter,
    cancel: &CancellationToken,
    obs: &dyn Observer,
) -> Result<u64, TransferError> {
    // Recorded ranges (holes to fill), sparse files and playback (which needs out-of-order
    // fetching) are only understood by the segmented engine.
    let playback = obs.live().is_some_and(|l| l.is_watched());
    if cfg.connections > 1 || !job.durable_ranges.is_empty() || job.sparse || playback {
        if let Some(exp) = job.expected_size {
            let part_len = file_len(&job.part_path).await?;
            let offset = resume_offset(part_len, job.durable_hint, cfg.resume_window());
            let remaining = exp.saturating_sub(offset.min(exp));
            if remaining >= 2 * cfg.segment_size.max(1)
                || !job.durable_ranges.is_empty()
                || job.sparse
                || playback
            {
                return super::segmented::run_segmented(http, job, cfg, limiter, cancel, obs).await;
            }
        }
    }
    run_single(http, job, cfg, limiter, cancel, obs).await
}

/// Tracks the average speed over a sliding window of unthrottled time; reports when it stays
/// below a minimum. Intervals during which the bandwidth limiter holds the rate below the
/// route's expected speed are left out entirely.
pub(super) struct SpeedGuard {
    min_bps: u64,
    expected_bps: u64,
    window: Duration,
    /// Last check: (time, received counter, throttled then).
    last: Option<(Instant, u64, bool)>,
    /// Cumulative unthrottled (seconds, bytes) so far.
    active: (f64, u64),
    samples: std::collections::VecDeque<(f64, u64)>,
}

impl SpeedGuard {
    pub(super) fn new(cfg: &TransferConfig) -> Self {
        SpeedGuard {
            min_bps: cfg.min_speed_bps,
            expected_bps: cfg.expected_bps,
            window: cfg.slow_window,
            last: None,
            active: (0.0, 0),
            samples: Default::default(),
        }
    }

    fn throttled(&self, limiter: &RateLimiter) -> bool {
        let eff = limiter.effective_rate();
        eff > 0 && (self.expected_bps == 0 || eff < self.expected_bps)
    }

    /// Feed the running byte counter; returns an error message when too slow.
    pub(super) fn check(&mut self, received: u64, limiter: &RateLimiter) -> Option<String> {
        if self.min_bps == 0 {
            return None;
        }
        self.sample(received, self.throttled(limiter), Instant::now())
    }

    fn sample(&mut self, received: u64, throttled: bool, now: Instant) -> Option<String> {
        if let Some((t, r, was)) = self.last {
            if !was && !throttled {
                self.active.0 += now.duration_since(t).as_secs_f64();
                self.active.1 += received.saturating_sub(r);
            }
        }
        self.last = Some((now, received, throttled));
        if self.samples.back() != Some(&self.active) {
            self.samples.push_back(self.active);
        }
        let win = self.window.as_secs_f64();
        // Keep the sample just before the window starts until its successor
        // also spans the window. Otherwise a little timer jitter can leave
        // every sample too young for slow-route detection.
        while self.samples.len() > 2 && self.active.0 - self.samples[1].0 >= win {
            self.samples.pop_front();
        }
        if self.active.0 < win {
            return None;
        }
        let (t0, b0) = *self.samples.front()?;
        let age = self.active.0 - t0;
        if age <= 0.0 || age < win {
            return None;
        }
        let bps = (self.active.1 - b0) as f64 / age;
        if bps < self.min_bps as f64 {
            Some(format!(
                "route too slow ({} KiB/s, expected at least {} KiB/s)",
                bps as u64 / 1024,
                self.min_bps / 1024
            ))
        } else {
            None
        }
    }
}

#[test]
fn slow_route_meter_spans_jittered_samples_and_ignores_throttling() {
    let mut meter = SpeedGuard::new(&TransferConfig {
        min_speed_bps: 1024, slow_window: Duration::from_millis(400), ..Default::default()
    });
    let t = Instant::now();
    for n in 0..4 {
        assert!(meter.sample(n, false, t + Duration::from_millis(n * 101)).is_none());
    }
    for n in 4..20 {
        assert!(meter.sample(n, true, t + Duration::from_millis(n * 101)).is_none());
    }
    assert_eq!(meter.samples.len(), 4);
    assert!(meter.sample(20, false, t + Duration::from_millis(2020)).is_none());
    assert!(meter.sample(21, false, t + Duration::from_millis(2121)).is_some());
    assert!(meter.sample(4096, false, t + Duration::from_millis(2222)).is_none());
}

/// Single-stream transfer (also the fallback when a server ignores Range segments).
pub(super) async fn run_single(
    http: &reqwest::Client,
    job: &TransferJob,
    cfg: &TransferConfig,
    limiter: &RateLimiter,
    cancel: &CancellationToken,
    obs: &dyn Observer,
) -> Result<u64, TransferError> {
    let dir = job
        .part_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    tokio::fs::create_dir_all(&dir).await.map_err(io_err)?;
    let mut stored = (job.etag.clone(), job.last_modified.clone());
    let mut hint = job.durable_hint;
    let mut restarts = 0u32;
    let live = obs.live();
    let _session = LiveSession(live.clone());
    // Whatever happens to the file below is announced to readers first.
    let restart = |why: &str| {
        obs.restarted(why);
        if let Some(l) = &live {
            l.restarted();
        }
    };

    loop {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        if restarts > 3 {
            return Err(TransferError::Retry(
                "server keeps returning inconsistent ranges".into(),
            ));
        }
        let part_len = file_len(&job.part_path).await?;
        let mut offset = resume_offset(part_len, hint.take(), cfg.resume_window());
        if let Some(exp) = job.expected_size {
            if offset > exp {
                restart("partial file larger than remote file");
                offset = 0;
            } else if offset == exp && exp > 0 {
                if part_len != exp {
                    truncate(&job.part_path, exp).await?;
                }
                return finalize(job, exp, obs).await;
            }
        }
        check_space(
            &dir,
            cfg.min_free(),
            job.expected_size.map(|e| e - offset.min(e)).unwrap_or(0),
        )
        .await?;

        let mut req = http.get(&job.url);
        for (k, v) in &job.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if offset > 0 {
            req = req.header(RANGE, format!("bytes={offset}-"));
        }
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(TransferError::Cancelled),
            r = tokio::time::timeout(cfg.response_timeout, req.send()) => match r {
                Err(_) => return Err(TransferError::Retry("server did not respond in time".into())),
                Ok(Err(e)) if e.is_connect() => return Err(TransferError::Connect(e.to_string())),
                Ok(Err(e)) => return Err(TransferError::Retry(format!("request failed: {e}"))),
                Ok(Ok(r)) => r,
            },
        };
        let status = resp.status().as_u16();
        let total: Option<u64>;
        match status {
            206 => {
                let cr = header_str(&resp, CONTENT_RANGE).and_then(|v| parse_content_range(&v));
                match cr {
                    Some((start, _end, t)) if start == offset => {
                        total = t.or_else(|| job.expected_size);
                    }
                    _ => {
                        // Server answered a different range than asked: start over cleanly.
                        restart("server returned an unexpected range");
                        truncate(&job.part_path, 0).await?;
                        restarts += 1;
                        continue;
                    }
                }
            }
            200 => {
                if offset > 0 {
                    // Range ignored: the body is the whole file. Restart from 0 with this body.
                    restart("server ignored the range request");
                    offset = 0;
                }
                total = header_str(&resp, CONTENT_LENGTH)
                    .and_then(|v| v.trim().parse().ok())
                    .or(job.expected_size);
            }
            416 => {
                restart("server rejected the resume offset");
                truncate(&job.part_path, 0).await?;
                restarts += 1;
                continue;
            }
            s if (400..500).contains(&s) && s != 408 && s != 429 => {
                let reason = resp
                    .status()
                    .canonical_reason()
                    .unwrap_or("client error")
                    .to_string();
                return Err(TransferError::Http {
                    status: s,
                    message: reason,
                });
            }
            s => {
                return Err(TransferError::Retry(format!("server answered HTTP {s}")));
            }
        }
        let Some(total) = total else {
            return Err(TransferError::Http {
                status,
                message: "server did not report the file size".into(),
            });
        };
        if let Some(exp) = job.expected_size {
            if total != exp {
                return Err(TransferError::SizeMismatch {
                    expected: exp,
                    remote: total,
                });
            }
        }
        let new_validators = (header_str(&resp, ETAG), header_str(&resp, LAST_MODIFIED));
        if offset > 0 && validators_changed(&stored, &new_validators) {
            drop(resp);
            restart("remote file changed");
            obs.validators(new_validators.0.as_deref(), new_validators.1.as_deref());
            stored = new_validators;
            truncate(&job.part_path, 0).await?;
            restarts += 1;
            continue;
        }
        if new_validators != stored && (new_validators.0.is_some() || new_validators.1.is_some()) {
            obs.validators(new_validators.0.as_deref(), new_validators.1.as_deref());
        }
        if offset >= total {
            // Can only happen with a 200 for an empty file.
            truncate(&job.part_path, 0).await?;
            return finalize(job, total, obs).await;
        }

        // ---- stream the body ----
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&job.part_path)
            .await
            .map_err(io_err)?;
        if let Some(l) = &live {
            // Announced before the file is cut to `offset`.
            l.begin(
                super::live::Engine::Single,
                total,
                &job.part_path,
                &super::ranges::Ranges::from_slice(&[(0, offset)]),
            );
        }
        file.set_len(offset).await.map_err(io_err)?;
        let mut file = file;
        file.seek(SeekFrom::Start(offset)).await.map_err(io_err)?;
        let mut w = BufWriter::with_capacity(1 << 20, file);
        obs.started(offset, total);

        let mut stream = resp.bytes_stream();
        let mut done = offset;
        let mut since_sync = 0u64;
        let mut last_sync = Instant::now();
        let mut last_progress = Instant::now();
        let mut last_progress_bytes = done;
        let mut speed: f64 = 0.0;
        let mut guard = SpeedGuard::new(cfg);

        // Sync what we have and report the durable point; used on every exit path.
        macro_rules! bail_with {
            ($err:expr) => {{
                let err = $err;
                if sync(&mut w).await.is_ok() {
                    obs.checkpoint(done, total);
                    if let Some(l) = &live {
                        l.wrote(offset, done);
                    }
                }
                return Err(err);
            }};
        }

        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail_with!(TransferError::Cancelled),
                r = tokio::time::timeout(cfg.read_timeout, stream.next()) => r,
            };
            let chunk = match next {
                Err(_) => bail_with!(TransferError::Retry(format!(
                    "connection stalled (no data for {}s)",
                    cfg.read_timeout.as_secs_f32()
                ))),
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    bail_with!(TransferError::Retry(format!("connection lost: {e}")))
                }
                Ok(Some(Ok(c))) => c,
            };
            let remaining = total - done;
            let overflow = chunk.len() as u64 > remaining;
            let data = if overflow {
                &chunk[..remaining as usize]
            } else {
                &chunk[..]
            };
            if !limiter.acquire(data.len(), cancel).await {
                bail_with!(TransferError::Cancelled);
            }
            if let Err(e) = w.write_all(data).await {
                bail_with!(io_err(e));
            }
            done += data.len() as u64;
            since_sync += data.len() as u64;
            if overflow {
                bail_with!(TransferError::Retry(
                    "server sent more data than the file size".into()
                ));
            }
            if since_sync >= cfg.sync_bytes || last_sync.elapsed() >= cfg.sync_interval {
                if let Err(e) = sync(&mut w).await {
                    return Err(e);
                }
                obs.checkpoint(done, total);
                // Flushed: readers may have it (this engine only ever writes in order).
                if let Some(l) = &live {
                    l.wrote(offset, done);
                }
                since_sync = 0;
                last_sync = Instant::now();
                if let Err(e) = check_space(&dir, cfg.min_free(), 0).await {
                    return Err(e);
                }
            }
            let el = last_progress.elapsed();
            if el >= cfg.progress_interval {
                if let Some(m) = guard.check(done - offset, limiter) {
                    bail_with!(TransferError::Slow(m));
                }
                let inst = (done - last_progress_bytes) as f64 / el.as_secs_f64();
                speed = if speed == 0.0 {
                    inst
                } else {
                    speed * 0.6 + inst * 0.4
                };
                obs.progress(done, done, total, speed as u64);
                if let Some(l) = &live {
                    l.set_speed(speed as u64);
                }
                last_progress = Instant::now();
                last_progress_bytes = done;
            }
        }
        sync(&mut w).await?;
        obs.checkpoint(done, total);
        if let Some(l) = &live {
            l.wrote(offset, done);
        }
        drop(w);
        if done < total {
            return Err(TransferError::Retry(format!(
                "connection closed early ({done} of {total} bytes)"
            )));
        }
        obs.progress(done, done, total, speed as u64);
        return finalize(job, total, obs).await;
    }
}

/// Verify the .part size and atomically rename it to the final path.
pub(super) async fn finalize(
    job: &TransferJob,
    total: u64,
    obs: &dyn Observer,
) -> Result<u64, TransferError> {
    let len = file_len(&job.part_path).await?;
    if len != total {
        if len > total {
            obs.restarted("partial file larger than remote file");
            if let Some(l) = obs.live() {
                l.restarted();
            }
            truncate(&job.part_path, 0).await?;
        }
        return Err(TransferError::Retry(format!(
            "size check failed ({len} of {total} bytes)"
        )));
    }
    if let Some(exp) = job.expected_size {
        if exp != total {
            return Err(TransferError::SizeMismatch {
                expected: exp,
                remote: total,
            });
        }
    }
    match rename_no_replace(&job.part_path, &job.final_path).await {
        Ok(()) => {
            // Open readers keep their handle; new ones open the final file.
            if let Some(l) = obs.live() {
                l.finalized(&job.final_path);
            }
            Ok(total)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(TransferError::TargetExists(job.final_path.clone()))
        }
        Err(e) => Err(io_err(e)),
    }
}

/// Rename that fails with `AlreadyExists` instead of replacing an existing target, retried a
/// few times while another process briefly holds the file.
pub async fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0u32;
    loop {
        let (f, t) = (from.to_path_buf(), to.to_path_buf());
        let r = tokio::task::spawn_blocking(move || move_no_replace(&f, &t))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)));
        match r {
            Err(e) if is_transient_lock(&e) && attempt < 8 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(150 * attempt as u64)).await;
            }
            r => return r,
        }
    }
}

#[cfg(windows)]
fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
    let wide = |p: &Path| -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let (a, b) = (wide(from), wide(to));
    // SAFETY: valid NUL-terminated wide strings. Without MOVEFILE_REPLACE_EXISTING the call
    // fails with ERROR_ALREADY_EXISTS / ERROR_FILE_EXISTS when the target exists.
    let ok = unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Android device API level (`ro.build.version.sdk`; 0 if unknown).
#[cfg(target_os = "android")]
fn android_api_level() -> u32 {
    static LEVEL: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        let mut buf = [0u8; 92]; // PROP_VALUE_MAX
        // SAFETY: NUL-terminated name; the buffer has PROP_VALUE_MAX bytes as required.
        let n = unsafe {
            libc::__system_property_get(
                c"ro.build.version.sdk".as_ptr(),
                buf.as_mut_ptr().cast(),
            )
        };
        std::str::from_utf8(&buf[..n.clamp(0, 91) as usize])
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    })
}

/// Whether the `renameat2` syscall may be used. Android's app seccomp filter only allows it
/// from Android 11 (API 30); before that the process would be killed with SIGSYS.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn renameat2_allowed() -> bool {
    #[cfg(target_os = "android")]
    {
        android_api_level() >= 30
    }
    #[cfg(not(target_os = "android"))]
    {
        true
    }
}

/// Unix: `renameat2(RENAME_NOREPLACE)` (Linux 3.15+; on Android only from API 30, see
/// [`renameat2_allowed`]), falling back to link + unlink, and finally to an existence check +
/// rename on file systems that support neither (Android's FUSE-backed shared storage may
/// refuse hard links).
#[cfg(unix)]
fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    let unsupported = |e: &Error| {
        matches!(
            e.raw_os_error(),
            Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::EPERM) | Some(libc::EOPNOTSUPP)
        )
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if renameat2_allowed() {
        use std::os::unix::ffi::OsStrExt;
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
        let (a, b) = (c(from)?, c(to)?);
        // SAFETY: valid NUL-terminated paths; raw syscall because not every libc wraps it.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let e = Error::last_os_error();
        if !unsupported(&e) {
            return Err(e);
        }
    }
    match std::fs::hard_link(from, to) {
        Ok(()) => return std::fs::remove_file(from),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(e),
        Err(e) if unsupported(&e) => {}
        Err(e) => return Err(e),
    }
    // Last resort (narrow race; only our own app writes this directory on Android).
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(Error::from(ErrorKind::AlreadyExists));
    }
    std::fs::rename(from, to)
}

#[cfg(not(any(windows, unix)))]
fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)?;
    std::fs::remove_file(from)
}

/// Windows: a file may be briefly locked by antivirus / search indexer / Explorer preview
/// (ERROR_SHARING_VIOLATION 32, ERROR_LOCK_VIOLATION 33, ERROR_ACCESS_DENIED 5).
pub fn is_transient_lock(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5) | Some(32) | Some(33))
}

/// Atomic rename (std::fs::rename replaces the target via MoveFileEx REPLACE_EXISTING),
/// retried a few times while another process briefly holds the file.
#[allow(dead_code)]
pub async fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0u32;
    loop {
        match tokio::fs::rename(from, to).await {
            Ok(()) => return Ok(()),
            Err(e) if is_transient_lock(&e) && attempt < 8 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(150 * attempt as u64)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn move_no_replace_never_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let (a, b, c) = (d.path().join("a"), d.path().join("b"), d.path().join("c"));
        std::fs::write(&a, b"new").unwrap();
        std::fs::write(&b, b"user file").unwrap();
        let e = move_no_replace(&a, &b).unwrap_err();
        assert!(
            e.kind() == std::io::ErrorKind::AlreadyExists
                || matches!(e.raw_os_error(), Some(80) | Some(183)),
            "{e:?}"
        );
        assert_eq!(std::fs::read(&b).unwrap(), b"user file");
        assert_eq!(std::fs::read(&a).unwrap(), b"new");
        move_no_replace(&a, &c).unwrap();
        assert!(!a.exists());
        assert_eq!(std::fs::read(&c).unwrap(), b"new");
    }

    #[test]
    fn download_parse_content_range() {
        assert_eq!(
            parse_content_range("bytes 10-99/100"),
            Some((10, 99, Some(100)))
        );
        assert_eq!(parse_content_range("bytes 0-0/*"), Some((0, 0, None)));
        assert_eq!(parse_content_range("garbage"), None);
    }

    #[test]
    fn download_resume_offset_rules() {
        // No hint: .part length is the truth.
        assert_eq!(resume_offset(100, None, 10), 100);
        // Hint above .part length (db ahead of disk): .part length wins.
        assert_eq!(resume_offset(100, Some(150), 10), 100);
        // Hint slightly below: re-fetch unsynced tail.
        assert_eq!(resume_offset(100, Some(95), 10), 95);
        // Stale hint: at most one sync window is re-fetched.
        assert_eq!(resume_offset(100, Some(5), 10), 90);
    }

    #[test]
    fn download_validators_change_detection() {
        let a = (Some("\"x\"".to_string()), Some("Mon".to_string()));
        assert!(!validators_changed(&a, &a.clone()));
        assert!(!validators_changed(&(None, None), &a));
        assert!(!validators_changed(&a, &(Some("W/\"x\"".into()), None)));
        assert!(validators_changed(
            &a,
            &(Some("\"y\"".into()), Some("Mon".into()))
        ));
        assert!(validators_changed(&a, &(None, Some("Tue".into()))));
    }

    #[test]
    fn download_backoff_capped() {
        let c = TransferConfig::default();
        assert!(c.backoff(1) <= Duration::from_millis(2400));
        assert!(c.backoff(30) <= Duration::from_secs(60));
        assert!(c.backoff(30) >= Duration::from_secs(47));
    }
}
