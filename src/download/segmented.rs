//! Multi-connection (segmented) transfer.
//!
//! N workers fetch segments (`Range: bytes=a-b`) and write what they receive straight to its
//! offset in `<final>.part` (positioned writes, at most `WRITE_CHUNK` buffered per
//! connection), so progress reaches the disk continuously instead of per segment. A syncer
//! fsyncs regularly and then records the durable state: the contiguous prefix (the classic
//! `bytes_done` checkpoint) plus the completed ranges beyond it
//! (`Observer::checkpoint_ranges`). A resume continues every partially filled segment from
//! its durable byte. On a graceful stop (pause, preempt, shutdown) workers write out what they
//! hold and a final fsync + checkpoint records it, so nothing received is thrown away.
//!
//! Normally out-of-order writes never go further than `connections * segment_size` past the
//! contiguous written prefix, so `.part length - TransferConfig::resume_window()` stays a
//! valid resume offset (what the single stream and the no-ranges fallback rely on).
//!
//! **Playback order** (the item is being played, see `live`): segments are picked where the
//! player needs them: next to the player's read position (the newest reader waiting for
//! bytes, else the newest reader), then the file's head and tail (container indexes), then
//! sequentially from the playhead, then the remaining gaps. A jump of the player to a missing
//! region moves the connections there at once (in-flight segments elsewhere are cut short;
//! what they received is kept). Such writes go anywhere in the file, so before the first one
//! the job is marked sparse (`Observer::mark_sparse`, durable): from then on a resume trusts
//! only the recorded durable ranges, never the `.part` length.
//!
//! Every write is published to the live file (`LiveFile::wrote`) for the range server.
//!
//! Segment size adapts to the measured per-connection speed (~`SEGMENT_TARGET` per segment;
//! ~`PLAY_SEGMENT_TARGET` in playback order so bytes reach the playhead early), validators are
//! checked on every response, and a 200 answer to a Range request makes the transfer fall
//! back to the single stream.
use super::limiter::RateLimiter;
use super::live::{self, Engine, LiveFile};
use super::ranges::Ranges;
use super::transfer::*;
use bytes::BytesMut;
use futures::StreamExt;
use reqwest::header::{CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use crate::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Received data is written to the file in pieces of at most this size per connection.
pub(super) const WRITE_CHUNK: usize = 256 * 1024;
/// Segment size is adapted so one segment takes about this long per connection.
const SEGMENT_TARGET: Duration = Duration::from_secs(10);
/// In playback order: short segments, so the bytes right at the playhead arrive early.
const PLAY_SEGMENT_TARGET: Duration = Duration::from_secs(3);
const PLAY_MAX_SEGMENT: u64 = 2 << 20;
const MIN_SEGMENT: u64 = 256 * 1024;
/// While the file is being played, hand received bytes to the file (and the player) at least
/// this often, not only per WRITE_CHUNK: on a slow link a chunk can take many seconds.
const LIVE_FLUSH_EVERY: Duration = Duration::from_millis(250);

type Validators = (Option<String>, Option<String>);

enum Fatal {
    Err(TransferError),
    /// The remote file changed: restart from 0 with these validators.
    Changed(Validators),
    /// Server doesn't do segment ranges properly: use the single stream.
    Fallback(String),
}

/// A segment being fetched.
struct InFlight {
    end: u64,
    /// Cut the fetch short (keeps what was received) to move the connection elsewhere.
    preempt: CancellationToken,
    /// Head/tail segments are never cut short.
    pinned: bool,
}

struct State {
    /// Bytes not yet assigned to a worker.
    todo: Ranges,
    /// Bytes written to the file (not necessarily fsync'ed yet), including the resume prefix.
    written: Ranges,
    /// Current segment size (adapted to the speed).
    seg: u64,
    /// Segment size in playback order.
    play_seg: u64,
    /// Segments being fetched, by start offset.
    inflight: BTreeMap<u64, InFlight>,
    /// Last `live::Plan::seek_seq` acted on.
    seen_seek: u64,
    /// `written.total()` at the last checkpoint snapshot.
    synced_total: u64,
    fatal: Option<Fatal>,
    validators: Validators,
    validators_checked: bool,
    failures_without_progress: u32,
}

struct Shared<'a> {
    job: &'a TransferJob,
    cfg: &'a TransferConfig,
    http: &'a reqwest::Client,
    limiter: &'a RateLimiter,
    obs: &'a dyn Observer,
    file: Arc<std::fs::File>,
    total: u64,
    /// Bytes already present when this session started.
    start_have: u64,
    fresh_start: bool,
    max_seg: u64,
    window: u64,
    workers: u32,
    st: Mutex<State>,
    /// Data written / fatal error: wakes the syncer.
    wake: Notify,
    /// Prefix advanced: wakes workers waiting for the read-ahead window.
    wake_workers: Notify,
    /// A checkpoint finished: wakes workers held back by the unsynced-data bound.
    synced: Notify,
    received: AtomicU64,
    stop: CancellationToken,
    live: Option<Arc<LiveFile>>,
    /// The job may hold writes far beyond the prefix (see `Observer::mark_sparse`).
    sparse: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared<'_> {
    fn set_fatal(&self, f: Fatal) {
        let mut st = lock(&self.st);
        if st.fatal.is_none() {
            st.fatal = Some(f);
        }
        drop(st);
        self.wake.notify_one();
    }

    /// Bytes written since the last checkpoint snapshot.
    fn unsynced(&self) -> u64 {
        let st = lock(&self.st);
        st.written.total().saturating_sub(st.synced_total)
    }

    /// Give `[a, b)` back to the queue.
    fn requeue(&self, a: u64, b: u64) {
        if a < b {
            lock(&self.st).todo.insert(a, b);
        }
    }

    /// fsync, then record what is durable: the contiguous prefix plus completed ranges.
    async fn checkpoint(&self) -> Result<u64, TransferError> {
        // Snapshot first: everything in it was written before the sync below.
        let snap = {
            let mut st = lock(&self.st);
            st.synced_total = st.written.total();
            st.written.clone()
        };
        sync_file(&self.file).await?;
        let prefix = snap.contiguous_end(0);
        self.obs
            .checkpoint_ranges(prefix, self.total, &snap.above(prefix));
        self.synced.notify_waiters();
        Ok(prefix)
    }
}

async fn sync_file(f: &Arc<std::fs::File>) -> Result<(), TransferError> {
    let f = f.clone();
    tokio::task::spawn_blocking(move || f.sync_data())
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        .map_err(io_err)
}

async fn write_at(f: &Arc<std::fs::File>, pos: u64, data: bytes::Bytes) -> std::io::Result<()> {
    let f = f.clone();
    tokio::task::spawn_blocking(move || write_all_at(&f, pos, &data))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
}

#[cfg(windows)]
fn write_all_at(f: &std::fs::File, mut pos: u64, mut buf: &[u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, pos)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        pos += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(f: &std::fs::File, pos: u64, buf: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, pos)
}

async fn open_part(p: &Path, len: u64) -> Result<std::fs::File, TransferError> {
    let p = p.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&p)?;
        f.set_len(len)?;
        Ok(f)
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)))
    .map_err(io_err)
}

/// Requires `job.expected_size`.
pub(super) async fn run_segmented(
    http: &reqwest::Client,
    job: &TransferJob,
    cfg: &TransferConfig,
    limiter: &RateLimiter,
    cancel: &CancellationToken,
    obs: &dyn Observer,
) -> Result<u64, TransferError> {
    let Some(total) = job.expected_size else {
        return run_single(http, job, cfg, limiter, cancel, obs).await;
    };
    let dir = job
        .part_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    tokio::fs::create_dir_all(&dir).await.map_err(io_err)?;
    let mut stored: Validators = (job.etag.clone(), job.last_modified.clone());
    let mut hint = job.durable_hint;
    let mut recorded = job.durable_ranges.clone();
    let mut restarts = 0u32;
    let live = obs.live();
    let _session = LiveSession(live.clone());
    let mut sparse = job.sparse;
    loop {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        if restarts > 3 {
            return Err(TransferError::Retry("remote file keeps changing".into()));
        }
        let part_len = file_len(&job.part_path).await?;
        let mut offset = if sparse {
            // Writes may be anywhere: only the fsync'ed, recorded state is trusted.
            hint.take().unwrap_or(0).min(part_len)
        } else {
            resume_offset(part_len, hint.take(), cfg.resume_window())
        };
        if offset > total {
            if let Some(l) = &live {
                l.restarted();
            }
            // (The file is cut to what is trusted below, before anything is written.)
            obs.restarted("partial file larger than remote file");
            offset = 0;
            recorded.clear();
            // Durably marked again before the next write out of order.
            sparse = false;
        }
        // What we have: the resume prefix plus recorded durable ranges the file still holds.
        let mut written = Ranges::default();
        written.insert(0, offset);
        let had_recorded = !recorded.is_empty();
        for (a, b) in std::mem::take(&mut recorded) {
            written.insert(a.max(offset), b.min(part_len).min(total));
        }
        let prefix = written.contiguous_end(0);
        if prefix >= total {
            if part_len != total {
                truncate(&job.part_path, total).await?;
            }
            obs.checkpoint(total, total);
            return finalize(job, total, obs).await;
        }
        check_space(&dir, cfg.min_free(), total - written.total().min(total)).await?;

        if let Some(l) = &live {
            // Before the file is cut to what is trusted.
            l.begin(Engine::Segmented, total, &job.part_path, &written);
        }

        // Anything past what we know is good (e.g. an unsynced tail) is cut off.
        let file = Arc::new(open_part(&job.part_path, written.last_end()).await?);
        let extra = written.above(prefix);
        if had_recorded || !extra.is_empty() {
            sync_file(&file).await?;
        }
        // (No await in between: an abrupt stop can't leave the ranges unrecorded.)
        obs.started(prefix, total);
        if had_recorded || !extra.is_empty() {
            // Re-record exactly what is trusted now (drops entries the file no longer holds).
            obs.checkpoint_ranges(prefix, total, &extra);
        }
        let mut todo = Ranges::default();
        todo.insert(0, total);
        for (a, b) in written.iter() {
            todo.remove(a, b);
        }

        let n = cfg.connections.clamp(1, MAX_CONNECTIONS);
        let max_seg = cfg.segment_size.max(64 * 1024);
        let have = written.total();
        let shared = Shared {
            job,
            cfg,
            http,
            limiter,
            obs,
            file,
            total,
            start_have: have,
            fresh_start: have == 0,
            max_seg,
            window: max_seg * n as u64,
            workers: n,
            st: Mutex::new(State {
                todo,
                written,
                seg: max_seg.min(1 << 20),
                play_seg: MIN_SEGMENT * 2,
                inflight: BTreeMap::new(),
                seen_seek: live.as_ref().map(|l| l.plan().seek_seq).unwrap_or(0),
                synced_total: have,
                fatal: None,
                validators: stored.clone(),
                validators_checked: false,
                failures_without_progress: 0,
            }),
            wake: Notify::new(),
            wake_workers: Notify::new(),
            synced: Notify::new(),
            received: AtomicU64::new(0),
            stop: cancel.child_token(),
            live: live.clone(),
            sparse: AtomicBool::new(sparse),
        };
        let workers = futures::future::join_all((0..n).map(|_| worker(&shared)));
        let syncer = async {
            let r = sync_loop(&shared, &dir).await;
            shared.stop.cancel();
            r
        };
        // Workers write out what they hold before returning, even when stopped.
        let (res, _, _) = tokio::join!(syncer, workers, planner(&shared));
        stored = lock(&shared.st).validators.clone();
        match res {
            Ok(()) => {
                shared.checkpoint().await?;
                drop(shared);
                return finalize(job, total, obs).await;
            }
            Err(Fatal::Changed(v)) => {
                drop(shared);
                if let Some(l) = &live {
                    // Readers fail before the file is emptied.
                    l.restarted();
                }
                // Empty the file before its durable description (sparse flag, ranges,
                // validators) is reset: a crash in between must not leave old or missing bytes
                // that the next run would trust.
                truncate(&job.part_path, 0).await?;
                obs.restarted("remote file changed");
                obs.validators(v.0.as_deref(), v.1.as_deref());
                stored = v;
                // Durably marked again before the next write out of order.
                sparse = false;
                restarts += 1;
            }
            Err(Fatal::Fallback(reason)) => {
                tracing::info!("segmented download not possible ({reason}); using a single stream");
                let prefix = shared.checkpoint().await?;
                drop(shared);
                if let Some(l) = &live {
                    l.shrink_to(&Ranges::from_slice(&[(0, prefix)]));
                }
                // The single stream only understands a contiguous file.
                truncate(&job.part_path, prefix).await?;
                obs.checkpoint(prefix, total);
                let mut j = job.clone();
                j.durable_hint = Some(prefix);
                j.durable_ranges.clear();
                j.etag = stored.0.clone();
                j.last_modified = stored.1.clone();
                return run_single(http, &j, cfg, limiter, cancel, obs).await;
            }
            Err(Fatal::Err(e)) => {
                // Record everything received (also on pause / shutdown).
                let _ = shared.checkpoint().await;
                return Err(e);
            }
        }
    }
}

async fn sync_loop(sh: &Shared<'_>, dir: &Path) -> Result<(), Fatal> {
    let total = sh.total;
    let mut last_sync = Instant::now();
    let mut last_progress = Instant::now();
    let mut last_recv = 0u64;
    let mut speed = 0.0f64;
    let mut guard = SpeedGuard::new(sh.cfg);
    loop {
        let (done, complete, fatal) = {
            let mut st = lock(&sh.st);
            (
                st.written.total(),
                st.written.contiguous_end(0) >= total,
                st.fatal.take(),
            )
        };
        if let Some(f) = fatal {
            return Err(f);
        }
        if complete {
            sh.obs.progress(total, total, total, speed as u64);
            return Ok(());
        }
        let unsynced = sh.unsynced();
        if unsynced >= sh.cfg.sync_bytes
            || (unsynced > 0 && last_sync.elapsed() >= sh.cfg.sync_interval)
        {
            sh.checkpoint().await.map_err(Fatal::Err)?;
            last_sync = Instant::now();
            check_space(dir, sh.cfg.min_free(), 0)
                .await
                .map_err(Fatal::Err)?;
        }
        let el = last_progress.elapsed();
        if el >= sh.cfg.progress_interval {
            let recv = sh.received.load(Ordering::Relaxed);
            let inst = (recv - last_recv) as f64 / el.as_secs_f64();
            speed = if speed == 0.0 {
                inst
            } else {
                speed * 0.6 + inst * 0.4
            };
            let received = (sh.start_have + recv).max(done).min(total);
            sh.obs.progress(done, received, total, speed as u64);
            last_progress = Instant::now();
            last_recv = recv;
            if speed > 0.0 {
                // ~SEGMENT_TARGET per segment per connection.
                let per_conn = speed / sh.workers as f64;
                let want = (per_conn * SEGMENT_TARGET.as_secs_f64()) as u64 & !0xFFFF;
                let play = (per_conn * PLAY_SEGMENT_TARGET.as_secs_f64()) as u64 & !0xFFFF;
                let mut st = lock(&sh.st);
                st.seg = want.clamp(MIN_SEGMENT.min(sh.max_seg), sh.max_seg);
                st.play_seg = play.clamp(MIN_SEGMENT, PLAY_MAX_SEGMENT);
            }
            if let Some(l) = &sh.live {
                l.set_speed(speed as u64);
            }
            if let Some(m) = guard.check(recv, sh.limiter) {
                return Err(Fatal::Err(TransferError::Slow(m)));
            }
        }
        tokio::select! {
            biased;
            _ = sh.stop.cancelled() => return Err(Fatal::Err(TransferError::Cancelled)),
            _ = sh.wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

enum Pick {
    Range { a: u64, b: u64, pinned: bool },
    Wait,
    Finished,
    /// The pick would write far beyond the prefix: mark the job sparse first.
    NeedSparse,
}

/// The region right after the playhead that is fetched in short segments.
fn near_zone(sh: &Shared<'_>, st: &State) -> u64 {
    st.play_seg * 2 * sh.workers as u64
}

/// If the player jumped to a missing region, cut short the segments fetched elsewhere so
/// their connections move there. (Caller holds the state lock.)
fn preempt_for_seek(sh: &Shared<'_>, st: &mut State, plan: &live::Plan) {
    if plan.seek_seq == st.seen_seek {
        return;
    }
    st.seen_seek = plan.seek_seq;
    let Some(target) = plan.waiting.first().copied().or(plan.focus) else {
        return;
    };
    if st.written.contains(target) {
        return;
    }
    let covered = st
        .inflight
        .range(..=target)
        .next_back()
        .is_some_and(|(a, f)| *a <= target && target < f.end);
    if covered {
        return;
    }
    let zone = near_zone(sh, st);
    let mut n = 0;
    for (a, f) in st.inflight.iter() {
        let near = *a >= target && *a < target + zone;
        if !f.pinned && !near && !f.preempt.is_cancelled() {
            f.preempt.cancel();
            n += 1;
        }
    }
    if n > 0 {
        tracing::debug!("playback moved to byte {target}: {n} connection(s) follow");
    }
}

/// Choose the next segment. (Caller holds the state lock.)
fn pick(sh: &Shared<'_>, st: &mut State, plan: Option<&live::Plan>) -> Pick {
    let Some((first_a, first_e)) = st.todo.first() else {
        return Pick::Finished;
    };
    // Stay within the window past the contiguous prefix (see module docs) unless sparse.
    let limit = st.written.contiguous_end(0) + sh.window;
    let sparse = sh.sparse.load(Ordering::SeqCst);
    let Some(plan) = plan.filter(|p| p.watched) else {
        if first_a >= limit && !sparse {
            return Pick::Wait;
        }
        let mut b = (first_a + st.seg).min(first_e);
        if !sparse {
            b = b.min(limit);
        }
        return Pick::Range { a: first_a, b, pinned: false };
    };
    preempt_for_seek(sh, st, plan);
    let total = sh.total;
    let focus = plan.waiting.first().copied().or(plan.focus).unwrap_or(0).min(total);
    let zone = near_zone(sh, st);
    let (play_seg, seg) = (st.play_seg, st.seg.max(st.play_seg));
    let head = live::HEAD_BYTES.min(total);
    let tail = total - live::tail_bytes(total);
    let choice = if let Some((a, e)) = st.todo.first_from(focus).filter(|(a, _)| *a < focus + zone) {
        // Right at the playhead: short segments, in order.
        (a, (a + play_seg).min(e), false)
    } else if let Some((a, e)) = st.todo.first_in(0, head) {
        (a, (a + play_seg).min(e), true)
    } else if let Some((a, e)) = st.todo.first_in(tail, total) {
        (a, (a + play_seg).min(e), true)
    } else if let Some((a, e)) = st.todo.first_from(focus) {
        // Sequentially on from the playhead...
        (a, (a + seg).min(e), false)
    } else {
        // ...then the gaps before it.
        (first_a, (first_a + seg).min(first_e), false)
    };
    let (a, b, pinned) = choice;
    if b > limit && !sparse {
        return Pick::NeedSparse;
    }
    Pick::Range { a, b, pinned }
}

/// Watches the playback focus during a session: a seek cuts short segments elsewhere even
/// while every connection is busy.
async fn planner(sh: &Shared<'_>) {
    let Some(l) = &sh.live else { return };
    loop {
        tokio::select! {
            _ = sh.stop.cancelled() => return,
            _ = l.focus_changed(Duration::from_millis(500)) => {}
        }
        let plan = l.plan();
        if plan.watched {
            let mut st = lock(&sh.st);
            if st.todo.is_empty() && st.inflight.is_empty() {
                return;
            }
            preempt_for_seek(sh, &mut st, &plan);
        }
        // Workers waiting for the window may now pick in playback order.
        sh.wake_workers.notify_waiters();
    }
}

async fn worker(sh: &Shared<'_>) {
    let mut fails = 0u32;
    loop {
        if sh.stop.is_cancelled() {
            return;
        }
        let plan = sh.live.as_ref().map(|l| l.plan());
        let pick = {
            let mut st = lock(&sh.st);
            if st.fatal.is_some() {
                return;
            }
            match pick(sh, &mut st, plan.as_ref()) {
                Pick::Range { a, b, pinned } => {
                    st.todo.remove(a, b);
                    let preempt = CancellationToken::new();
                    st.inflight.insert(
                        a,
                        InFlight {
                            end: b,
                            preempt: preempt.clone(),
                            pinned,
                        },
                    );
                    Some((a, b, preempt))
                }
                Pick::Finished => return,
                Pick::Wait => None,
                Pick::NeedSparse => {
                    drop(st);
                    if !sh.sparse.swap(true, Ordering::SeqCst) {
                        tracing::info!("download: switching to playback order (sparse file)");
                        sh.obs.mark_sparse();
                    }
                    continue;
                }
            }
        };
        let Some((a, b, preempt)) = pick else {
            tokio::select! {
                _ = sh.stop.cancelled() => return,
                _ = sh.wake_workers.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(30)) => {}
            }
            continue;
        };
        let res = fetch(sh, a, b, &preempt).await;
        lock(&sh.st).inflight.remove(&a);
        match res {
            Fetch::Ok => {
                fails = 0;
                lock(&sh.st).failures_without_progress = 0;
            }
            Fetch::Preempted => {}
            Fetch::Stopped => return,
            Fetch::Fatal(f) => {
                sh.set_fatal(f);
                return;
            }
            Fetch::Failed { got, msg, connect } => {
                if got > 0 {
                    fails = 0;
                    lock(&sh.st).failures_without_progress = 0;
                } else {
                    fails += 1;
                    let n = {
                        let mut st = lock(&sh.st);
                        st.failures_without_progress += 1;
                        st.failures_without_progress
                    };
                    // Every connection keeps failing: hand back to the scheduler (backoff + re-route).
                    if n >= 2 * sh.workers + 2 {
                        sh.set_fatal(Fatal::Err(if connect {
                            TransferError::Connect(msg)
                        } else {
                            TransferError::Retry(msg)
                        }));
                        return;
                    }
                }
                if fails > 0 {
                    let d = sh.cfg.backoff(fails).min(Duration::from_secs(10));
                    tokio::select! {
                        _ = sh.stop.cancelled() => return,
                        _ = tokio::time::sleep(d) => {}
                    }
                }
            }
        }
    }
}

enum Fetch {
    Ok,
    /// Cut short to move to the playhead; received data was kept, the rest re-queued.
    Preempted,
    Stopped,
    Fatal(Fatal),
    /// Transient failure; `got` bytes were written and the remainder re-queued.
    Failed {
        got: u64,
        msg: String,
        connect: bool,
    },
}

fn header(resp: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}

/// Write `buf` at `*pos` and record it.
async fn flush(sh: &Shared<'_>, pos: &mut u64, buf: &mut BytesMut) -> Result<(), TransferError> {
    if buf.is_empty() {
        return Ok(());
    }
    // Keep unsynced data bounded (~sync_bytes + one chunk per connection): the resume window
    // relies on it after a power loss. When stopping, write regardless (a final sync follows).
    while sh.unsynced() >= sh.cfg.sync_bytes && !sh.stop.is_cancelled() {
        sh.wake.notify_one();
        tokio::select! {
            _ = sh.synced.notified() => {}
            _ = sh.stop.cancelled() => {}
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
    let data = buf.split().freeze();
    let n = data.len() as u64;
    write_at(&sh.file, *pos, data).await.map_err(io_err)?;
    lock(&sh.st).written.insert(*pos, *pos + n);
    if let Some(l) = &sh.live {
        // In the file now: the range server may hand it out.
        l.wrote(*pos, *pos + n);
    }
    *pos += n;
    sh.wake.notify_one();
    sh.wake_workers.notify_waiters();
    Ok(())
}

/// Fetch `[a, b)`, writing it as it arrives.
async fn fetch(sh: &Shared<'_>, a: u64, b: u64, preempt: &CancellationToken) -> Fetch {
    let mut req = sh.http.get(&sh.job.url);
    for (k, v) in &sh.job.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req = req.header(RANGE, format!("bytes={a}-{}", b - 1));
    let failed = |msg: String, connect: bool| {
        sh.requeue(a, b);
        Fetch::Failed {
            got: 0,
            msg,
            connect,
        }
    };
    let resp = tokio::select! {
        biased;
        _ = sh.stop.cancelled() => {
            sh.requeue(a, b);
            return Fetch::Stopped;
        }
        _ = preempt.cancelled() => {
            sh.requeue(a, b);
            return Fetch::Preempted;
        }
        r = tokio::time::timeout(sh.cfg.response_timeout, req.send()) => match r {
            Err(_) => return failed("server did not respond in time".into(), false),
            Ok(Err(e)) => return failed(format!("request failed: {e}"), e.is_connect()),
            Ok(Ok(r)) => r,
        },
    };
    let status = resp.status().as_u16();
    // Exclusive end of what the server sends.
    let end = match status {
        206 => match header(&resp, CONTENT_RANGE).and_then(|v| parse_content_range(&v)) {
            Some((start, end, total)) if start == a && end >= a => {
                if let Some(t) = total {
                    if t != sh.total {
                        return Fetch::Fatal(Fatal::Err(TransferError::SizeMismatch {
                            expected: sh.total,
                            remote: t,
                        }));
                    }
                }
                (end + 1).min(b)
            }
            _ => {
                return Fetch::Fatal(Fatal::Fallback(
                    "server returned an unexpected range".into(),
                ))
            }
        },
        200 => return Fetch::Fatal(Fatal::Fallback("server ignored the range request".into())),
        // Range not satisfiable: the file shrank (size mismatch -> metadata refresh), or
        // something odd is going on; the single stream handles that by restarting cleanly.
        416 => {
            let remote = header(&resp, CONTENT_RANGE).and_then(|v| unsatisfied_total(&v));
            return Fetch::Fatal(match remote {
                Some(t) if t != sh.total => Fatal::Err(TransferError::SizeMismatch {
                    expected: sh.total,
                    remote: t,
                }),
                _ => Fatal::Fallback("server rejected a range request".into()),
            });
        }
        s if (400..500).contains(&s) && s != 408 && s != 429 => {
            let reason = resp
                .status()
                .canonical_reason()
                .unwrap_or("client error")
                .to_string();
            return Fetch::Fatal(Fatal::Err(TransferError::Http {
                status: s,
                message: reason,
            }));
        }
        s => return failed(format!("server answered HTTP {s}"), false),
    };
    // Validators: every response must describe the same file.
    let new: Validators = (header(&resp, ETAG), header(&resp, LAST_MODIFIED));
    {
        let mut st = lock(&sh.st);
        if validators_changed(&st.validators, &new) {
            let fresh = !st.validators_checked && sh.fresh_start && st.written.total() == 0;
            if !fresh {
                return Fetch::Fatal(Fatal::Changed(new));
            }
            st.validators = new.clone();
            st.validators_checked = true;
            drop(st);
            sh.obs.validators(new.0.as_deref(), new.1.as_deref());
        } else if !st.validators_checked {
            st.validators_checked = true;
            let merged = (
                new.0.clone().or(st.validators.0.clone()),
                new.1.clone().or(st.validators.1.clone()),
            );
            if merged != st.validators {
                st.validators = merged.clone();
                drop(st);
                sh.obs.validators(merged.0.as_deref(), merged.1.as_deref());
            }
        }
    }

    let mut pos = a;
    let mut buf = BytesMut::with_capacity(WRITE_CHUNK);
    let mut stopped = false;
    let mut preempted = false;
    let mut last_flush = Instant::now();
    let mut stream = resp.bytes_stream();
    let err: Option<String> = loop {
        if pos + buf.len() as u64 >= end {
            break None;
        }
        let next = tokio::select! {
            biased;
            _ = sh.stop.cancelled() => {
                stopped = true;
                break None;
            }
            _ = preempt.cancelled() => {
                preempted = true;
                break None;
            }
            r = tokio::time::timeout(sh.cfg.read_timeout, stream.next()) => r,
        };
        match next {
            Err(_) => {
                break Some(format!(
                    "connection stalled (no data for {}s)",
                    sh.cfg.read_timeout.as_secs_f32()
                ))
            }
            Ok(None) => break None,
            Ok(Some(Err(e))) => break Some(format!("connection lost: {e}")),
            Ok(Some(Ok(c))) => {
                let room = end - pos - buf.len() as u64;
                let take = room.min(c.len() as u64) as usize;
                let go_on = sh.limiter.acquire(take, &sh.stop).await;
                // Received is kept, even when stopping. Written in pieces of at most
                // WRITE_CHUNK (network chunks can be larger).
                sh.received.fetch_add(take as u64, Ordering::Relaxed);
                let mut rest = &c[..take];
                while !rest.is_empty() {
                    let k = rest.len().min(WRITE_CHUNK - buf.len());
                    buf.extend_from_slice(&rest[..k]);
                    rest = &rest[k..];
                    if buf.len() >= WRITE_CHUNK {
                        if let Err(e) = flush(sh, &mut pos, &mut buf).await {
                            return Fetch::Fatal(Fatal::Err(e));
                        }
                        last_flush = Instant::now();
                    }
                }
                if !buf.is_empty()
                    && last_flush.elapsed() >= LIVE_FLUSH_EVERY
                    && sh.live.as_ref().is_some_and(|l| l.plan().watched)
                {
                    if let Err(e) = flush(sh, &mut pos, &mut buf).await {
                        return Fetch::Fatal(Fatal::Err(e));
                    }
                    last_flush = Instant::now();
                }
                if !go_on {
                    stopped = true;
                    break None;
                }
            }
        }
    };
    if let Err(e) = flush(sh, &mut pos, &mut buf).await {
        return Fetch::Fatal(Fatal::Err(e));
    }
    sh.requeue(pos, b);
    let got = pos - a;
    if stopped {
        return Fetch::Stopped;
    }
    if preempted {
        return Fetch::Preempted;
    }
    match err {
        None if pos >= end => Fetch::Ok,
        Some(m) => Fetch::Failed {
            got,
            msg: m,
            connect: false,
        },
        None => Fetch::Failed {
            got,
            msg: format!("connection closed early ({got} of {} bytes)", end - a),
            connect: false,
        },
    }
}

/// Total from a 416 response's `Content-Range: bytes */N`.
fn unsatisfied_total(v: &str) -> Option<u64> {
    v.trim()
        .strip_prefix("bytes")?
        .trim()
        .strip_prefix("*/")?
        .trim()
        .parse()
        .ok()
}
