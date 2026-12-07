//! Multi-connection (segmented) transfer with the same durability model as the single stream.
//!
//! N workers fetch consecutive segments (`Range: bytes=a-b`) ahead of the write position. One
//! writer appends finished segments to `<final>.part` strictly in order, so the `.part` length
//! is always a valid resume offset. Segments that arrive early wait in memory; workers never
//! fetch beyond `write_pos + connections * segment_size`, which bounds buffered + in-flight data.
//! A failed segment keeps whatever arrived (written in order like any other piece) and its
//! remainder goes back to a retry queue that any worker picks up first.
//! Validators are checked on every response; a 200 answer to a Range request makes the whole
//! transfer fall back to the single stream.
use super::limiter::RateLimiter;
use super::transfer::*;
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use reqwest::header::{CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE};
use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

type Validators = (Option<String>, Option<String>);

enum Fatal {
    Err(TransferError),
    /// The remote file changed: restart from 0 with these validators.
    Changed(Validators),
    /// Server doesn't do segment ranges properly: use the single stream.
    Fallback(String),
}

struct State {
    /// Next byte not yet assigned to a worker.
    next: u64,
    /// Ranges to fetch again (start -> inclusive end), lowest first.
    retry: BTreeMap<u64, u64>,
    /// Fetched pieces waiting for the writer (start -> data).
    done: BTreeMap<u64, Bytes>,
    write_pos: u64,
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
    total: u64,
    start_offset: u64,
    seg: u64,
    window: u64,
    workers: u32,
    st: Mutex<State>,
    wake_writer: Notify,
    received: AtomicU64,
    stop: CancellationToken,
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
        self.wake_writer.notify_one();
    }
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
    let mut restarts = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        if restarts > 3 {
            return Err(TransferError::Retry("remote file keeps changing".into()));
        }
        let part_len = file_len(&job.part_path).await?;
        let mut offset = resume_offset(part_len, hint.take(), cfg.resume_window());
        if offset > total {
            obs.restarted("partial file larger than remote file");
            offset = 0;
        } else if offset == total && total > 0 {
            if part_len != total {
                truncate(&job.part_path, total).await?;
            }
            return finalize(job, total).await;
        }
        check_space(&dir, cfg.min_free_bytes, total - offset).await?;

        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&job.part_path)
            .await
            .map_err(io_err)?;
        file.set_len(offset).await.map_err(io_err)?;
        let mut file = file;
        file.seek(SeekFrom::Start(offset)).await.map_err(io_err)?;
        let mut w = BufWriter::with_capacity(1 << 20, file);
        obs.started(offset, total);

        let n = cfg.connections.max(1);
        let seg = cfg.segment_size.max(64 * 1024);
        let shared = Shared {
            job,
            cfg,
            http,
            limiter,
            obs,
            total,
            start_offset: offset,
            seg,
            window: seg * n as u64,
            workers: n,
            st: Mutex::new(State {
                next: offset,
                retry: BTreeMap::new(),
                done: BTreeMap::new(),
                write_pos: offset,
                fatal: None,
                validators: stored.clone(),
                validators_checked: false,
                failures_without_progress: 0,
            }),
            wake_writer: Notify::new(),
            received: AtomicU64::new(0),
            stop: cancel.child_token(),
        };
        let workers = futures::future::join_all((0..n).map(|_| worker(&shared)));
        let writer = async {
            let r = write_loop(&shared, &mut w, offset).await;
            shared.stop.cancel();
            r
        };
        let (res, _) = tokio::join!(writer, workers);
        drop(w);
        stored = lock(&shared.st).validators.clone();
        match res {
            Ok(()) => return finalize(job, total).await,
            Err(Fatal::Changed(v)) => {
                obs.restarted("remote file changed");
                obs.validators(v.0.as_deref(), v.1.as_deref());
                stored = v;
                truncate(&job.part_path, 0).await?;
                restarts += 1;
            }
            Err(Fatal::Fallback(reason)) => {
                tracing::info!("segmented download not possible ({reason}); using a single stream");
                let mut j = job.clone();
                j.durable_hint = None; // everything written so far was just fsync'ed
                j.etag = stored.0.clone();
                j.last_modified = stored.1.clone();
                return run_single(http, &j, cfg, limiter, cancel, obs).await;
            }
            Err(Fatal::Err(e)) => return Err(e),
        }
    }
}

async fn write_loop(
    sh: &Shared<'_>,
    w: &mut BufWriter<tokio::fs::File>,
    offset: u64,
) -> Result<(), Fatal> {
    let total = sh.total;
    let mut done = offset;
    let mut since_sync = 0u64;
    let mut last_sync = Instant::now();
    let mut last_progress = Instant::now();
    let mut last_recv = 0u64;
    let mut speed = 0.0f64;
    let mut guard = SpeedGuard::new(sh.cfg);

    macro_rules! fail {
        ($f:expr) => {{
            let f = $f;
            if sync(w).await.is_ok() {
                sh.obs.checkpoint(done, total);
            }
            return Err(f);
        }};
    }

    loop {
        // Append every piece that continues the file.
        loop {
            let piece = lock(&sh.st).done.remove(&done);
            let Some(b) = piece else { break };
            if let Err(e) = w.write_all(&b).await {
                fail!(Fatal::Err(io_err(e)));
            }
            done += b.len() as u64;
            since_sync += b.len() as u64;
            lock(&sh.st).write_pos = done;
            // Bound unsynced data to ~sync_bytes + one piece even when many pieces are ready.
            if since_sync >= sh.cfg.sync_bytes {
                if let Err(e) = sync(w).await {
                    return Err(Fatal::Err(e));
                }
                sh.obs.checkpoint(done, total);
                since_sync = 0;
                last_sync = Instant::now();
            }
        }
        if since_sync > 0
            && (since_sync >= sh.cfg.sync_bytes || last_sync.elapsed() >= sh.cfg.sync_interval)
        {
            if let Err(e) = sync(w).await {
                return Err(Fatal::Err(e));
            }
            sh.obs.checkpoint(done, total);
            since_sync = 0;
            last_sync = Instant::now();
            if let Err(e) = check_space(
                Path::new(&sh.job.part_path)
                    .parent()
                    .unwrap_or(Path::new(".")),
                sh.cfg.min_free_bytes,
                0,
            )
            .await
            {
                fail!(Fatal::Err(e));
            }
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
            sh.obs
                .progress(done, received_upto(sh, done), total, speed as u64);
            last_progress = Instant::now();
            last_recv = recv;
            if let Some(m) = guard.check(recv, sh.limiter) {
                fail!(Fatal::Err(TransferError::Slow(m)));
            }
        }
        if done >= total {
            if let Err(e) = sync(w).await {
                return Err(Fatal::Err(e));
            }
            sh.obs.checkpoint(done, total);
            sh.obs
                .progress(done, received_upto(sh, done), total, speed as u64);
            return Ok(());
        }
        let fatal = lock(&sh.st).fatal.take();
        if let Some(f) = fatal {
            fail!(f);
        }
        tokio::select! {
            biased;
            _ = sh.stop.cancelled() => fail!(Fatal::Err(TransferError::Cancelled)),
            _ = sh.wake_writer.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

/// Bytes fetched so far (written + buffered + partial), as an absolute file offset.
fn received_upto(sh: &Shared<'_>, done: u64) -> u64 {
    (sh.start_offset + sh.received.load(Ordering::Relaxed))
        .max(done)
        .min(sh.total)
}

enum Pick {
    Range(u64, u64),
    Wait,
    Finished,
}

async fn worker(sh: &Shared<'_>) {
    let mut fails = 0u32;
    loop {
        if sh.stop.is_cancelled() {
            return;
        }
        let pick = {
            let mut st = lock(&sh.st);
            if st.fatal.is_some() {
                return;
            }
            if let Some((a, b)) = st.retry.pop_first() {
                Pick::Range(a, b)
            } else if st.next >= sh.total {
                Pick::Finished
            } else {
                let a = st.next;
                let b = (a + sh.seg).min(sh.total) - 1;
                if b + 1 > st.write_pos + sh.window {
                    Pick::Wait
                } else {
                    st.next = b + 1;
                    Pick::Range(a, b)
                }
            }
        };
        let (a, b) = match pick {
            Pick::Finished => return,
            Pick::Wait => {
                tokio::select! {
                    _ = sh.stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(30)) => {}
                }
                continue;
            }
            Pick::Range(a, b) => (a, b),
        };
        match fetch(sh, a, b).await {
            Fetch::Ok => {
                fails = 0;
                lock(&sh.st).failures_without_progress = 0;
            }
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
    Stopped,
    Fatal(Fatal),
    /// Transient failure; `got` bytes were kept and the remainder re-queued.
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

/// Keep `buf` (data for `a..`) and re-queue the rest of `a..=b`.
fn keep_partial(sh: &Shared<'_>, a: u64, b: u64, buf: BytesMut) -> u64 {
    let got = buf.len() as u64;
    let mut st = lock(&sh.st);
    if got > 0 {
        st.done.insert(a, buf.freeze());
    }
    if a + got <= b {
        st.retry.insert(a + got, b);
    }
    drop(st);
    sh.wake_writer.notify_one();
    got
}

async fn fetch(sh: &Shared<'_>, a: u64, b: u64) -> Fetch {
    let mut req = sh.http.get(&sh.job.url);
    for (k, v) in &sh.job.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req = req.header(RANGE, format!("bytes={a}-{b}"));
    let failed = |msg: String, connect: bool| {
        let got = keep_partial(sh, a, b, BytesMut::new());
        Fetch::Failed { got, msg, connect }
    };
    let resp = tokio::select! {
        biased;
        _ = sh.stop.cancelled() => {
            keep_partial(sh, a, b, BytesMut::new());
            return Fetch::Stopped;
        }
        r = tokio::time::timeout(sh.cfg.response_timeout, req.send()) => match r {
            Err(_) => return failed("server did not respond in time".into(), false),
            Ok(Err(e)) => return failed(format!("request failed: {e}"), e.is_connect()),
            Ok(Ok(r)) => r,
        },
    };
    let status = resp.status().as_u16();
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
                end.min(b)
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
            let fresh_start = !st.validators_checked
                && sh.start_offset == 0
                && st.write_pos == 0
                && st.done.is_empty();
            if !fresh_start {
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

    let want = (end - a + 1) as usize;
    let mut buf = BytesMut::with_capacity(want);
    let mut stream = resp.bytes_stream();
    let err: Option<String> = loop {
        let next = tokio::select! {
            biased;
            _ = sh.stop.cancelled() => {
                keep_partial(sh, a, b, BytesMut::new());
                return Fetch::Stopped;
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
                let take = c.len().min(want - buf.len());
                if !sh.limiter.acquire(take, &sh.stop).await {
                    keep_partial(sh, a, b, BytesMut::new());
                    return Fetch::Stopped;
                }
                buf.extend_from_slice(&c[..take]);
                sh.received.fetch_add(take as u64, Ordering::Relaxed);
                if buf.len() == want {
                    break None;
                }
            }
        }
    };
    let complete = buf.len() == want;
    let got = keep_partial(sh, a, b, buf);
    match (err, complete) {
        (None, true) => Fetch::Ok,
        (Some(m), _) => Fetch::Failed {
            got,
            msg: m,
            connect: false,
        },
        (None, false) => Fetch::Failed {
            got,
            msg: format!("connection closed early ({got} of {want} bytes)"),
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
