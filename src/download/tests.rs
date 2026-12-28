//! Downloader tests against a mock Plex Media Server (axum on 127.0.0.1:0) with fault injection.
use super::transfer::*;
use super::*;
use crate::app::Paths;
use crate::db::Db;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures::StreamExt;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::AtomicUsize;

const MIB: u64 = 1024 * 1024;
const TOKEN: &str = "test-token";

mod play;

// ------------------------------------------------------------------ mock PMS

#[derive(Clone, Debug)]
enum Fault {
    /// Close the connection after N body bytes of this response.
    DropAfter(u64),
    /// Stop sending (but keep the connection open) after N body bytes.
    StallAfter(u64),
    /// Answer a Range request with 200 + the whole file.
    IgnoreRange,
    /// Answer with this status and no body.
    Status(u16),
}

struct MockFile {
    data: Arc<Vec<u8>>,
    etag: String,
}

#[derive(Default)]
struct MockState {
    files: Mutex<HashMap<String, MockFile>>,
    faults: Mutex<VecDeque<Fault>>,
    /// (path, requested range start, status)
    log: Mutex<Vec<(String, Option<u64>, u16)>>,
    /// Optional per-chunk delay to make transfers slow and observable.
    chunk_delay_ms: AtomicU64,
    /// Replace a file (path, data, etag) once this many requests have been logged.
    swap_after: Mutex<Option<(usize, String, Vec<u8>, String)>>,
}

struct Mock {
    base: String,
    st: Arc<MockState>,
}

impl Mock {
    async fn start() -> Mock {
        let st = Arc::new(MockState::default());
        let app = axum::Router::new()
            .fallback(mock_handler)
            .with_state(st.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Mock {
            base: format!("http://{addr}"),
            st,
        }
    }
    fn add(&self, path: &str, data: Vec<u8>, etag: &str) -> Arc<Vec<u8>> {
        let data = Arc::new(data);
        lock(&self.st.files).insert(
            path.into(),
            MockFile {
                data: data.clone(),
                etag: etag.into(),
            },
        );
        data
    }
    fn remove(&self, path: &str) {
        lock(&self.st.files).remove(path);
    }
    fn faults(&self, f: Vec<Fault>) {
        lock(&self.st.faults).extend(f);
    }
    fn log(&self) -> Vec<(String, Option<u64>, u16)> {
        lock(&self.st.log).clone()
    }
    fn url(&self, path: &str) -> String {
        part_url(&self.base, path)
    }
}

async fn mock_handler(State(st): State<Arc<MockState>>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let range_start: Option<u64> = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split('-').next())
        .and_then(|v| v.parse().ok());
    let range_end: Option<u64> = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split('-').nth(1))
        .and_then(|v| v.trim().parse().ok());
    {
        let n = lock(&st.log).len();
        let mut sw = lock(&st.swap_after);
        if sw.as_ref().is_some_and(|x| n >= x.0) {
            let (_, p, d, e) = sw.take().unwrap();
            lock(&st.files).insert(
                p,
                MockFile {
                    data: Arc::new(d),
                    etag: e,
                },
            );
        }
    }
    let reply = |status: u16| {
        lock(&st.log).push((path.clone(), range_start, status));
        Response::builder()
            .status(status)
            .body(Body::empty())
            .unwrap()
    };
    if req
        .headers()
        .get("X-Plex-Token")
        .and_then(|v| v.to_str().ok())
        != Some(TOKEN)
    {
        return reply(401);
    }
    let Some((data, etag)) = lock(&st.files)
        .get(&path)
        .map(|f| (f.data.clone(), f.etag.clone()))
    else {
        return reply(404);
    };
    let len = data.len() as u64;
    let unsatisfiable = || {
        lock(&st.log).push((path.clone(), range_start, 416));
        Response::builder()
            .status(416)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .body(Body::empty())
            .unwrap()
    };
    let fault = lock(&st.faults).pop_front();
    let (mut drop_after, mut stall_after, mut ignore_range) = (None, None, false);
    match fault {
        Some(Fault::Status(416)) => return unsatisfiable(),
        Some(Fault::Status(s)) => return reply(s),
        Some(Fault::DropAfter(n)) => drop_after = Some(n),
        Some(Fault::StallAfter(n)) => stall_after = Some(n),
        Some(Fault::IgnoreRange) => ignore_range = true,
        None => {}
    }
    let start = if ignore_range {
        0
    } else {
        range_start.unwrap_or(0)
    };
    if range_start.is_some() && !ignore_range && start >= len {
        return unsatisfiable();
    }
    let status = if range_start.is_some() && !ignore_range {
        206
    } else {
        200
    };
    lock(&st.log).push((path.clone(), range_start, status));
    let delay = st.chunk_delay_ms.load(Ordering::Relaxed);
    // Exclusive end of the body.
    let stop = if status == 206 {
        range_end.map(|e| e.min(len - 1) + 1).unwrap_or(len)
    } else {
        len
    };
    let stream = async_stream::stream! {
        let mut pos = start;
        let mut sent = 0u64;
        while pos < stop {
            if let Some(n) = drop_after {
                if sent >= n {
                    yield Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "injected drop"));
                    return;
                }
            }
            if let Some(n) = stall_after {
                if sent >= n {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                }
            }
            let mut n = (64 * 1024).min(stop - pos);
            if let Some(lim) = drop_after.or(stall_after) {
                if sent < lim {
                    n = n.min(lim - sent);
                }
            }
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            yield Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&data[pos as usize..(pos + n) as usize]));
            pos += n;
            sent += n;
        }
    };
    let mut b = Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header(header::CONTENT_LENGTH, (stop - start).to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, format!("\"{etag}\""))
        .header(
            header::LAST_MODIFIED,
            format!("Mon, 01 Jan 2024 00:00:{:02} GMT", etag.len() % 60),
        );
    if status == 206 {
        b = b.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{len}", stop - 1),
        );
    }
    b.body(Body::from_stream(stream)).unwrap()
}

/// Deterministic pseudo-random bytes.
fn gen(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut v = Vec::with_capacity(len + 8);
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    v
}

fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x100000001b3)
    })
}

fn assert_same_file(path: &Path, expected: &[u8]) {
    let got = std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    assert_eq!(got.len(), expected.len(), "size of {}", path.display());
    assert_eq!(
        fnv(&got),
        fnv(expected),
        "content hash of {}",
        path.display()
    );
    assert!(got == expected);
}

// ------------------------------------------------------------------ core transfer tests

/// Records what the manager would persist in the db.
#[derive(Default)]
struct Rec {
    etag: Mutex<Option<String>>,
    lm: Mutex<Option<String>>,
    durable: AtomicU64,
    restarts: AtomicUsize,
    progress_calls: AtomicUsize,
    cancel_at: Mutex<Option<(u64, CancellationToken)>>,
    checkpoints: Mutex<Vec<u64>>,
    /// Durable ranges beyond `durable` (segmented transfers).
    ranges: Mutex<Vec<(u64, u64)>>,
    /// Latest `received` reported by progress.
    received: AtomicU64,
}

impl Rec {
    /// Durable bytes in total (prefix + recorded ranges).
    fn durable_total(&self) -> u64 {
        self.durable.load(Ordering::Relaxed)
            + lock(&self.ranges).iter().map(|(a, b)| b - a).sum::<u64>()
    }
}

impl Observer for Rec {
    fn validators(&self, etag: Option<&str>, lm: Option<&str>) {
        *lock(&self.etag) = etag.map(String::from);
        *lock(&self.lm) = lm.map(String::from);
    }
    fn progress(&self, _d: u64, r: u64, _t: u64, _s: u64) {
        self.received.store(r, Ordering::Relaxed);
        self.progress_calls.fetch_add(1, Ordering::Relaxed);
    }
    fn started(&self, _o: u64, _t: u64) {
        lock(&self.ranges).clear();
    }
    fn checkpoint_ranges(&self, durable: u64, t: u64, extra: &[(u64, u64)]) {
        *lock(&self.ranges) = extra.to_vec();
        self.record(durable, t);
    }
    fn checkpoint(&self, durable: u64, t: u64) {
        lock(&self.ranges).clear();
        self.record(durable, t);
    }
    fn restarted(&self, _r: &str) {
        self.restarts.fetch_add(1, Ordering::Relaxed);
        self.durable.store(0, Ordering::Relaxed);
        lock(&self.ranges).clear();
    }
}

impl Rec {
    fn record(&self, durable: u64, _t: u64) {
        self.durable.store(durable, Ordering::Relaxed);
        // Durable bytes overall (prefix + recorded ranges).
        lock(&self.checkpoints).push(self.durable_total());
        if let Some((at, tok)) = &*lock(&self.cancel_at) {
            if durable >= *at {
                tok.cancel();
            }
        }
    }
}

fn test_cfg() -> TransferConfig {
    TransferConfig {
        read_timeout: Duration::from_secs(5),
        response_timeout: Duration::from_secs(5),
        sync_bytes: MIB,
        sync_interval: Duration::from_millis(200),
        progress_interval: Duration::from_millis(100),
        min_free_bytes: 0,
        backoff_base: Duration::from_millis(50),
        backoff_cap: Duration::from_millis(300),
        connections: 1,
        segment_size: 256 * 1024,
        min_speed_bps: 0,
        slow_window: Duration::from_secs(60),
        expected_bps: 0,
        space_check_interval: Duration::from_millis(100),
        min_free_live: None,
        long_backoff_base: Duration::from_secs(2),
        long_backoff_cap: Duration::from_secs(4),
    }
}

fn seg_cfg(n: u32) -> TransferConfig {
    TransferConfig {
        connections: n,
        segment_size: 512 * 1024,
        ..test_cfg()
    }
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_gzip().build().unwrap()
}

fn job(mock: &Mock, path: &str, dir: &Path, size: Option<u64>, rec: &Rec) -> TransferJob {
    let fin = dir.join("out").join("Show - S01E01 - Pilot.mkv");
    TransferJob {
        url: mock.url(path),
        headers: vec![("X-Plex-Token".into(), TOKEN.into())],
        part_path: naming::part_path(&fin),
        final_path: fin,
        expected_size: size,
        etag: lock(&rec.etag).clone(),
        last_modified: lock(&rec.lm).clone(),
        durable_hint: Some(rec.durable.load(Ordering::Relaxed)),
        durable_ranges: lock(&rec.ranges).clone(),
        sparse: false,
    }
}

/// Run like the scheduler does: retry retryable errors until done (bounded).
async fn run_until_done(
    mock: &Mock,
    path: &str,
    dir: &Path,
    size: Option<u64>,
    rec: &Rec,
    cfg: &TransferConfig,
) -> (u64, Vec<TransferError>) {
    let client = http();
    let lim = RateLimiter::default();
    let mut errors = vec![];
    for _ in 0..20 {
        let j = job(mock, path, dir, size, rec);
        match run_transfer(&client, &j, cfg, &lim, &CancellationToken::new(), rec).await {
            Ok(n) => return (n, errors),
            Err(e @ (TransferError::Retry(_) | TransferError::Connect(_))) => errors.push(e),
            Err(e) => panic!("unexpected error {e:?}"),
        }
    }
    panic!("did not finish: {errors:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn download_core_full_byte_identical() {
    let mock = Mock::start().await;
    let data = mock.add(
        "/library/parts/1/1/file.mkv",
        gen(20 * MIB as usize, 1),
        "e1",
    );
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let (n, errs) = run_until_done(
        &mock,
        "/library/parts/1/1/file.mkv",
        dir.path(),
        Some(data.len() as u64),
        &rec,
        &test_cfg(),
    )
    .await;
    assert!(errs.is_empty());
    assert_eq!(n, data.len() as u64);
    let j = job(&mock, "/x", dir.path(), None, &rec);
    assert_same_file(&j.final_path, &data);
    assert!(!j.part_path.exists());
    assert_eq!(lock(&rec.etag).as_deref(), Some("\"e1\""));
    assert!(rec.progress_calls.load(Ordering::Relaxed) >= 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_core_resumes_after_connection_drops() {
    let mock = Mock::start().await;
    let p = "/library/parts/2/1/file.mkv";
    let data = mock.add(p, gen(20 * MIB as usize, 2), "e2");
    mock.faults(vec![
        Fault::DropAfter(3 * MIB),
        Fault::DropAfter(5 * MIB + 123),
        Fault::DropAfter(1),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let (_, errs) = run_until_done(
        &mock,
        p,
        dir.path(),
        Some(data.len() as u64),
        &rec,
        &test_cfg(),
    )
    .await;
    assert_eq!(errs.len(), 3, "{errs:?}");
    let log = mock.log();
    assert_eq!(log.len(), 4);
    // Each resume continued from what reached the disk (bytes in flight when the connection
    // died are lost); never restarted from 0.
    assert_eq!(log[0].1, None);
    let a = log[1].1.unwrap();
    let b = log[2].1.unwrap();
    let c = log[3].1.unwrap();
    assert!(a > 0 && a <= 3 * MIB, "{log:?}");
    assert!(b > a && b <= a + 5 * MIB + 123, "{log:?}");
    assert!(c >= b && c <= b + 1, "{log:?}");
    assert!(log[1..].iter().all(|l| l.2 == 206));
    assert_eq!(rec.restarts.load(Ordering::Relaxed), 0);
    assert_same_file(&job(&mock, p, dir.path(), None, &rec).final_path, &data);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_core_stall_hits_read_timeout_then_resumes() {
    let mock = Mock::start().await;
    let p = "/library/parts/3/1/file.mkv";
    let data = mock.add(p, gen(6 * MIB as usize, 3), "e3");
    mock.faults(vec![Fault::StallAfter(2 * MIB)]);
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let mut cfg = test_cfg();
    cfg.read_timeout = Duration::from_millis(400);
    let t = Instant::now();
    let (_, errs) = run_until_done(&mock, p, dir.path(), Some(data.len() as u64), &rec, &cfg).await;
    assert!(t.elapsed() < Duration::from_secs(10));
    assert_eq!(errs.len(), 1);
    assert!(
        matches!(&errs[0], TransferError::Retry(m) if m.contains("stalled")),
        "{errs:?}"
    );
    assert_eq!(mock.log()[1].1, Some(2 * MIB));
    assert_same_file(&job(&mock, p, dir.path(), None, &rec).final_path, &data);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_core_200_for_range_restarts_cleanly() {
    let mock = Mock::start().await;
    let p = "/library/parts/4/1/file.mkv";
    let data = mock.add(p, gen(8 * MIB as usize, 4), "e4");
    mock.faults(vec![Fault::DropAfter(5 * MIB), Fault::IgnoreRange]);
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let (_, errs) = run_until_done(
        &mock,
        p,
        dir.path(),
        Some(data.len() as u64),
        &rec,
        &test_cfg(),
    )
    .await;
    assert_eq!(errs.len(), 1);
    let log = mock.log();
    assert!(
        log[1].1.unwrap() > 0 && log[1].1.unwrap() <= 5 * MIB && log[1].2 == 200,
        "{log:?}"
    );
    assert_eq!(log.len(), 2);
    assert_eq!(rec.restarts.load(Ordering::Relaxed), 1);
    assert_same_file(&job(&mock, p, dir.path(), None, &rec).final_path, &data);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_core_changed_etag_restarts_from_zero() {
    let mock = Mock::start().await;
    let p = "/library/parts/5/1/file.mkv";
    let old = mock.add(p, gen(8 * MIB as usize, 5), "old");
    mock.faults(vec![Fault::DropAfter(5 * MIB)]);
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let client = http();
    let lim = RateLimiter::default();
    let cfg = test_cfg();
    let r = run_transfer(
        &client,
        &job(&mock, p, dir.path(), Some(old.len() as u64), &rec),
        &cfg,
        &lim,
        &CancellationToken::new(),
        &rec,
    )
    .await;
    assert!(matches!(r, Err(TransferError::Retry(_))), "{r:?}");
    assert_eq!(lock(&rec.etag).as_deref(), Some("\"old\""));
    // File replaced on the server (same size, new content + ETag).
    let new = mock.add(p, gen(8 * MIB as usize, 55), "new");
    let (_, errs) = run_until_done(&mock, p, dir.path(), Some(new.len() as u64), &rec, &cfg).await;
    assert!(errs.is_empty());
    let log = mock.log();
    assert!(
        log[1].1.unwrap() > 0 && log[1].1.unwrap() <= 5 * MIB,
        "{log:?}"
    ); // resume attempt saw the new ETag...
    assert_eq!(log[2].1, None); // ...and restarted from 0
    assert_eq!(rec.restarts.load(Ordering::Relaxed), 1);
    assert_eq!(lock(&rec.etag).as_deref(), Some("\"new\""));
    assert_same_file(&job(&mock, p, dir.path(), None, &rec).final_path, &new);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_core_404_and_size_mismatch_are_errors() {
    let mock = Mock::start().await;
    let p = "/library/parts/6/1/file.mkv";
    let data = mock.add(p, gen(MIB as usize, 6), "e6");
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let client = http();
    let lim = RateLimiter::default();
    let cfg = test_cfg();
    let c = CancellationToken::new();
    let r = run_transfer(
        &client,
        &job(&mock, "/library/parts/missing", dir.path(), None, &rec),
        &cfg,
        &lim,
        &c,
        &rec,
    )
    .await;
    assert!(
        matches!(r, Err(TransferError::Http { status: 404, .. })),
        "{r:?}"
    );
    let r = run_transfer(
        &client,
        &job(&mock, p, dir.path(), Some(data.len() as u64 + 1), &rec),
        &cfg,
        &lim,
        &c,
        &rec,
    )
    .await;
    assert!(
        matches!(r, Err(TransferError::SizeMismatch { .. })),
        "{r:?}"
    );
    mock.faults(vec![Fault::Status(503)]);
    let r = run_transfer(
        &client,
        &job(&mock, p, dir.path(), Some(data.len() as u64), &rec),
        &cfg,
        &lim,
        &c,
        &rec,
    )
    .await;
    assert!(matches!(r, Err(TransferError::Retry(_))), "{r:?}");
    // Unreachable server -> Connect error.
    let mut j = job(&mock, p, dir.path(), None, &rec);
    j.url = "http://127.0.0.1:1/x".into();
    let r = run_transfer(&client, &j, &cfg, &lim, &c, &rec).await;
    assert!(matches!(r, Err(TransferError::Connect(_))), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn download_core_kill_midway_then_fresh_downloader_finishes() {
    let mock = Mock::start().await;
    let p = "/library/parts/7/1/file.mkv";
    let data = mock.add(p, gen(20 * MIB as usize, 7), "e7");
    mock.st.chunk_delay_ms.store(2, Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let cancel = CancellationToken::new();
    *lock(&rec.cancel_at) = Some((7 * MIB, cancel.clone()));
    let r = run_transfer(
        &http(),
        &job(&mock, p, dir.path(), Some(data.len() as u64), &rec),
        &test_cfg(),
        &RateLimiter::default(),
        &cancel,
        &rec,
    )
    .await;
    assert_eq!(r, Err(TransferError::Cancelled));
    let j = job(&mock, p, dir.path(), None, &rec);
    let part_len = std::fs::metadata(&j.part_path).unwrap().len();
    assert!(part_len >= 7 * MIB && part_len < 20 * MIB, "{part_len}");
    assert_eq!(
        rec.durable.load(Ordering::Relaxed),
        part_len,
        "cancel must flush+sync and report the durable point"
    );
    // "New process": fresh client, limiter and observer state loaded from what was persisted.
    mock.st.chunk_delay_ms.store(0, Ordering::Relaxed);
    *lock(&rec.cancel_at) = None;
    let (_, errs) = run_until_done(
        &mock,
        p,
        dir.path(),
        Some(data.len() as u64),
        &rec,
        &test_cfg(),
    )
    .await;
    assert!(errs.is_empty());
    assert_eq!(mock.log()[1].1, Some(part_len));
    assert_same_file(&j.final_path, &data);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_core_bandwidth_limit_applies() {
    let mock = Mock::start().await;
    let p = "/library/parts/8/1/file.mkv";
    let data = mock.add(p, gen(3 * MIB as usize, 8), "e8");
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let lim = RateLimiter::new(2 * MIB);
    let t = Instant::now();
    let r = run_transfer(
        &http(),
        &job(&mock, p, dir.path(), Some(data.len() as u64), &rec),
        &test_cfg(),
        &lim,
        &CancellationToken::new(),
        &rec,
    )
    .await;
    assert_eq!(r, Ok(data.len() as u64));
    let el = t.elapsed();
    assert!(
        el >= Duration::from_millis(1200),
        "3 MiB at 2 MiB/s finished in {el:?}"
    );
}

// ------------------------------------------------------------------ manager (App-level) tests

struct TestBackend {
    base: String,
    items: Mutex<HashMap<String, Item>>,
    dead: HashSet<String>,
    invalidations: AtomicUsize,
    mock_files: Option<Arc<MockState>>,
}

impl Backend for TestBackend {
    fn endpoint<'a>(
        &'a self,
        _app: &'a Arc<App>,
        server_id: &'a str,
    ) -> BoxFuture<'a, Result<Endpoint>> {
        Box::pin(async move {
            if self.dead.contains(server_id) {
                anyhow::bail!("no connection to {server_id} responded");
            }
            Ok(Endpoint {
                base_url: self.base.clone(),
                token: TOKEN.into(),
                client_id: "test".into(),
            })
        })
    }
    fn details<'a>(&'a self, _app: &'a Arc<App>, r: &'a ItemRef) -> BoxFuture<'a, Result<Item>> {
        Box::pin(async move {
            if self.dead.contains(&r.server_id) {
                anyhow::bail!("offline");
            }
            lock(&self.items)
                .get(&r.rating_key)
                .cloned()
                .context("unknown item")
        })
    }
    fn invalidate(&self, _app: &Arc<App>, _server_id: &str) {
        self.invalidations.fetch_add(1, Ordering::Relaxed);
    }
    fn fetch_bytes<'a>(
        &'a self,
        _app: &'a Arc<App>,
        _s: &'a str,
        _p: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move { Ok(b"jpegdata".to_vec()) })
    }
    fn part_status<'a>(
        &'a self,
        _app: &'a Arc<App>,
        r: &'a ItemRef,
    ) -> BoxFuture<'a, Result<Option<PartStatus>>> {
        // Like PMS `checkFiles=1`: report a file as missing on disk when the mock has no part.
        Box::pin(async move {
            let key = lock(&self.items)
                .get(&r.rating_key)
                .and_then(|i| i.part_key.clone());
            let Some(key) = key else { return Ok(None) };
            let exists = self
                .mock_files
                .as_ref()
                .map(|m| lock(&m.files).contains_key(&key));
            Ok(Some(PartStatus {
                exists,
                accessible: exists,
                file: Some(format!("/data/Media/TV/{}.mp4", r.rating_key)),
            }))
        })
    }
}

fn episode(server: &str, rk: &str, show: &str, s: i32, e: i32, part: &str, size: usize) -> Item {
    Item {
        server_id: server.into(),
        rating_key: rk.into(),
        kind: ItemKind::Episode,
        title: format!("Episode {e}"),
        year: None,
        summary: None,
        duration_ms: None,
        thumb: Some(format!("/library/metadata/{rk}/thumb/1")),
        show_title: Some(show.into()),
        show_rating_key: Some(format!("show-{show}")),
        season_index: Some(s),
        episode_index: Some(e),
        part_key: Some(part.into()),
        part_size: Some(size as i64),
        container: Some("mkv".into()),
        local_path: None,
        local_thumb: None,
        updated_at: now_ms(),
    }
}

struct Env {
    app: Arc<App>,
    backend: Arc<TestBackend>,
    mock: Mock,
    dir: tempfile::TempDir,
}

impl Env {
    async fn new(max_concurrent: u32, bandwidth_kbps: u64) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let mock = Mock::start().await;
        let db = Db::open(&dir.path().join("test.db")).unwrap();
        let env_backend = Arc::new(TestBackend {
            base: mock.base.clone(),
            items: Mutex::new(HashMap::new()),
            dead: ["dead".to_string()].into_iter().collect(),
            invalidations: AtomicUsize::new(0),
            mock_files: Some(mock.st.clone()),
        });
        let app = Self::make_app(dir.path(), db, env_backend.clone());
        app.db
            .save_settings(&Settings {
                media_dir: dir.path().join("media").to_string_lossy().into_owned(),
                max_concurrent_downloads: max_concurrent,
                bandwidth_limit_kbps: bandwidth_kbps,
                min_free_space_mb: 0,
                ..Settings::default()
            })
            .unwrap();
        Env {
            app,
            backend: env_backend,
            mock,
            dir,
        }
    }

    fn make_app(dir: &Path, db: Db, backend: Arc<TestBackend>) -> Arc<App> {
        let app = App::new(db, Paths::for_dir(dir.to_path_buf())).unwrap();
        app.downloads.set_backend(backend);
        app.downloads.set_config(test_cfg());
        app
    }

    fn add_episode(
        &self,
        server: &str,
        rk: &str,
        show: &str,
        s: i32,
        e: i32,
        size: usize,
    ) -> (Item, Arc<Vec<u8>>) {
        let part = format!("/library/parts/{rk}/1/file.mkv");
        let data = self.mock.add(
            &part,
            gen(size, rk.len() as u64 * 1000 + e as u64),
            &format!("etag-{rk}"),
        );
        let it = episode(server, rk, show, s, e, &part, size);
        lock(&self.backend.items).insert(rk.into(), it.clone());
        (it, data)
    }

    async fn wait_for(&self, what: &str, secs: u64, mut f: impl FnMut(&App) -> bool) {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(secs) {
            if f(&self.app) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!(
            "timed out waiting for {what}; downloads: {:#?}",
            self.app.db.downloads().unwrap()
        );
    }

    fn state(&self, id: i64) -> DownloadState {
        self.app.db.download(id).unwrap().unwrap().state
    }
}

/// Lowest range start among requests logged after index `n` (segments run in parallel).
fn min_start_after(mock: &Mock, n: usize) -> u64 {
    mock.log()[n..]
        .iter()
        .map(|l| l.1.unwrap_or(0))
        .min()
        .expect("no requests")
}

fn all_completed(app: &App, ids: &[i64]) -> bool {
    ids.iter().all(|id| {
        app.db
            .download(*id)
            .unwrap()
            .map(|d| d.state == DownloadState::Completed)
            .unwrap_or(false)
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_episodes_download_in_order() {
    let env = Env::new(1, 0).await;
    let (e3, d3) = env.add_episode("srv", "103", "Show A", 1, 3, 300_000);
    let (e1, d1) = env.add_episode("srv", "101", "Show A", 1, 1, 300_000);
    let (e2, d2) = env.add_episode("srv", "102", "Show A", 1, 2, 300_000);
    let (s2e1, _) = env.add_episode("srv", "201", "Show A", 2, 1, 100_000);
    let (b1, _) = env.add_episode("srv", "301", "Show B", 1, 1, 100_000);
    let dm = &env.app.downloads;
    // Show B is added first, then Show A out of order.
    let ib = dm.enqueue(&env.app, &b1.item_ref(), None).await.unwrap();
    let i3 = dm.enqueue(&env.app, &e3.item_ref(), None).await.unwrap();
    let i21 = dm.enqueue(&env.app, &s2e1.item_ref(), None).await.unwrap();
    let i1 = dm.enqueue(&env.app, &e1.item_ref(), Some(7)).await.unwrap();
    let i2 = dm.enqueue(&env.app, &e2.item_ref(), None).await.unwrap();
    let p = |id| env.app.db.download(id).unwrap().unwrap().priority;
    assert!(p(ib) < p(i1) && p(i1) < p(i2) && p(i2) < p(i3) && p(i3) < p(i21));
    // Re-enqueue keeps the position.
    assert_eq!(
        dm.enqueue(&env.app, &e3.item_ref(), None).await.unwrap(),
        i3
    );
    assert!(p(i2) < p(i3) && p(i3) < p(i21));
    // Move show A (all its episodes) before show B; episode order inside is preserved.
    dm.move_to_top(&env.app, i3).unwrap();
    assert!(p(i1) < p(i2) && p(i2) < p(i3) && p(i3) < p(i21) && p(i21) < p(ib));
    dm.move_down(&env.app, i1).unwrap();
    assert!(p(ib) < p(i1) && p(i1) < p(i2));
    dm.move_up(&env.app, i2).unwrap();
    assert!(p(i1) < p(ib));

    DownloadManager::start(env.app.clone());
    let ids = [i1, i2, i3, i21, ib];
    env.wait_for("all completed", 30, |a| all_completed(a, &ids))
        .await;
    let order: Vec<String> = env.mock.log().into_iter().map(|l| l.0).collect();
    let pos = |rk: &str| {
        order
            .iter()
            .position(|p| p.contains(&format!("/{rk}/")))
            .unwrap()
    };
    assert!(
        pos("101") < pos("102")
            && pos("102") < pos("103")
            && pos("103") < pos("201")
            && pos("201") < pos("301"),
        "{order:?}"
    );
    for (it, data) in [(&e1, &d1), (&e2, &d2), (&e3, &d3)] {
        let item = env.app.db.item(&it.item_ref()).unwrap().unwrap();
        let lp = PathBuf::from(item.local_path.unwrap());
        assert!(
            lp.ends_with(
                Path::new("TV Shows")
                    .join("Show A")
                    .join("Season 01")
                    .join(format!(
                        "Show A - S01E{:02} - Episode {}.mkv",
                        it.episode_index.unwrap(),
                        it.episode_index.unwrap()
                    ))
            )
        );
        assert_same_file(&lp, data);
    }
    // Poster saved for offline UI (best effort, async).
    env.wait_for("thumb", 5, |a| {
        a.db.item(&e1.item_ref())
            .unwrap()
            .unwrap()
            .local_thumb
            .is_some()
    })
    .await;
    env.app.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_earlier_episode_preempts_running_one() {
    // 1 MiB/s limit so the first transfer is still running when the earlier episode arrives.
    let env = Env::new(1, 1024).await;
    let (e5, d5) = env.add_episode("srv", "105", "Show", 1, 5, 3 * MIB as usize);
    let (e1, d1) = env.add_episode("srv", "101", "Show", 1, 1, 200_000);
    DownloadManager::start(env.app.clone());
    let dm = &env.app.downloads;
    let i5 = dm.enqueue(&env.app, &e5.item_ref(), None).await.unwrap();
    env.wait_for("e5 running", 10, |a| {
        a.db.download(i5).unwrap().unwrap().bytes_done > 0
    })
    .await;
    let i1 = dm.enqueue(&env.app, &e1.item_ref(), None).await.unwrap();
    env.wait_for("both done", 30, |a| all_completed(a, &[i1, i5]))
        .await;
    let d = env.app.db.download(i1).unwrap().unwrap();
    let d5row = env.app.db.download(i5).unwrap().unwrap();
    assert!(
        d.completed_at.unwrap() <= d5row.completed_at.unwrap(),
        "E1 must finish before E5 resumes and completes"
    );
    // E5 was resumed, not restarted.
    let log: Vec<_> = env
        .mock
        .log()
        .into_iter()
        .filter(|l| l.0.contains("/105/"))
        .collect();
    // Only one request ever started at byte 0: the preempted transfer resumed, not restarted.
    assert!(log.len() >= 2, "{log:?}");
    assert_eq!(
        log.iter().filter(|l| l.1.unwrap_or(0) == 0).count(),
        1,
        "{log:?}"
    );
    assert_same_file(
        Path::new(
            &env.app
                .db
                .item(&e5.item_ref())
                .unwrap()
                .unwrap()
                .local_path
                .unwrap(),
        ),
        &d5,
    );
    assert_same_file(
        Path::new(
            &env.app
                .db
                .item(&e1.item_ref())
                .unwrap()
                .unwrap()
                .local_path
                .unwrap(),
        ),
        &d1,
    );
    env.app.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_dead_server_does_not_block_others() {
    let env = Env::new(1, 0).await;
    // Item on an unreachable server, queued first with the best priority.
    let dead_item = episode(
        "dead",
        "900",
        "Dead Show",
        1,
        1,
        "/library/parts/900/1/file.mkv",
        1000,
    );
    env.app.db.upsert_item(&dead_item).unwrap();
    let idead = env
        .app
        .db
        .enqueue_download(&dead_item.item_ref(), 1, None)
        .unwrap();
    let (live, data) = env.add_episode("srv", "501", "Live", 1, 1, 2 * MIB as usize);
    DownloadManager::start(env.app.clone());
    let ilive = env
        .app
        .downloads
        .enqueue(&env.app, &live.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("live done", 20, |a| all_completed(a, &[ilive]))
        .await;
    assert_same_file(
        Path::new(
            &env.app
                .db
                .item(&live.item_ref())
                .unwrap()
                .unwrap()
                .local_path
                .unwrap(),
        ),
        &data,
    );
    let d = env.app.db.download(idead).unwrap().unwrap();
    assert!(
        matches!(d.state, DownloadState::Queued | DownloadState::Downloading),
        "{d:?}"
    );
    // Keeps retrying (never fails) with a visible reason.
    env.wait_for("dead retried", 10, |a| {
        let d = a.db.download(idead).unwrap().unwrap();
        d.attempts >= 2 && d.error.unwrap_or_default().contains("unreachable")
    })
    .await;
    assert!(env.state(idead) != DownloadState::Failed);
    assert!(env.backend.invalidations.load(Ordering::Relaxed) >= 1);
    env.app.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_pause_resume_remove() {
    let env = Env::new(2, 2048).await;
    let (it, data) = env.add_episode("srv", "601", "Pausable", 1, 1, 6 * MIB as usize);
    DownloadManager::start(env.app.clone());
    let dm = &env.app.downloads;
    let id = dm.enqueue(&env.app, &it.item_ref(), None).await.unwrap();
    env.wait_for("progress", 10, |a| {
        a.db.download(id).unwrap().unwrap().bytes_done >= MIB as i64
    })
    .await;
    dm.pause(&env.app, id).unwrap();
    env.wait_for("transfer stopped", 5, |a| {
        !a.downloads.active_ids().contains(&id)
    })
    .await;
    assert_eq!(env.state(id), DownloadState::Paused);
    let fin = naming::final_path(&env.dir.path().join("media"), &it);
    let part = naming::part_path(&fin);
    let len1 = std::fs::metadata(&part).unwrap().len();
    assert!(len1 > 0 && len1 < data.len() as u64);
    let durable1 = env.app.db.download(id).unwrap().unwrap().bytes_done as u64;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        std::fs::metadata(&part).unwrap().len(),
        len1,
        "paused transfer kept writing"
    );
    assert_eq!(env.state(id), DownloadState::Paused);
    let requests_before = env.mock.log().len();
    // Resume continues from the .part.
    dm.resume(&env.app, id).unwrap();
    env.wait_for("completed", 20, |a| all_completed(a, &[id]))
        .await;
    // Resume continues from the durable state (prefix + recorded ranges), not from 0.
    let start = min_start_after(&env.mock, requests_before);
    assert!(start >= durable1 && start > 0, "{start} vs {durable1}");
    assert_same_file(&fin, &data);
    // Subtitle sidecar gets removed with the files.
    let sub = fin.with_extension("en.srt");
    std::fs::write(&sub, "1\n00:00:01,000 --> 00:00:02,000\nhi\n").unwrap();
    env.app
        .db
        .add_subtitle(&Subtitle {
            id: 0,
            server_id: "srv".into(),
            rating_key: "601".into(),
            language: Some("eng".into()),
            codec: Some("srt".into()),
            source: "plex_external".into(),
            forced: false,
            hearing_impaired: false,
            title: None,
            local_path: sub.to_string_lossy().into_owned(),
            created_at: 0,
        })
        .unwrap();
    env.wait_for("thumb", 5, |a| {
        a.db.item(&it.item_ref())
            .unwrap()
            .unwrap()
            .local_thumb
            .is_some()
    })
    .await;
    dm.remove(&env.app, id, true).await.unwrap();
    assert!(!fin.exists() && !sub.exists() && !part.exists());
    assert!(
        !fin.parent().unwrap().exists(),
        "empty season folder removed"
    );
    assert!(env.app.db.download(id).unwrap().is_none());
    let item = env.app.db.item(&it.item_ref()).unwrap().unwrap();
    assert!(item.local_path.is_none() && item.local_thumb.is_none());
    assert!(env.app.db.subtitles(&it.item_ref()).unwrap().is_empty());

    // remove without delete only drops the queue entry.
    let (it2, _) = env.add_episode("srv", "602", "Pausable", 1, 2, 100_000);
    let id2 = dm.enqueue(&env.app, &it2.item_ref(), None).await.unwrap();
    env.wait_for("completed 2", 10, |a| all_completed(a, &[id2]))
        .await;
    dm.remove(&env.app, id2, false).await.unwrap();
    assert!(env.app.db.download(id2).unwrap().is_none());
    let lp = env
        .app
        .db
        .item(&it2.item_ref())
        .unwrap()
        .unwrap()
        .local_path
        .unwrap();
    assert!(Path::new(&lp).exists());
    env.app.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_404_refreshes_part_key() {
    let env = Env::new(1, 0).await;
    let (it, data) = env.add_episode("srv", "701", "Rescan", 1, 1, MIB as usize);
    let dm = &env.app.downloads;
    let id = dm.enqueue(&env.app, &it.item_ref(), None).await.unwrap();
    // Server re-scanned: old part key is gone, details now report a new key.
    let new_key = "/library/parts/9999/2/file.mkv";
    env.mock.remove(it.part_key.as_deref().unwrap());
    env.mock.add(new_key, (*data).clone(), "etag-new");
    lock(&env.backend.items).get_mut("701").unwrap().part_key = Some(new_key.into());
    DownloadManager::start(env.app.clone());
    env.wait_for("completed", 10, |a| all_completed(a, &[id]))
        .await;
    assert_eq!(
        env.app
            .db
            .item(&it.item_ref())
            .unwrap()
            .unwrap()
            .part_key
            .as_deref(),
        Some(new_key)
    );
    // A file that is really gone fails with a clear message (after one refresh).
    let (gone, gone_data) = env.add_episode("srv", "702", "Rescan", 1, 2, 1000);
    env.mock.remove(gone.part_key.as_deref().unwrap());
    let id2 = dm.enqueue(&env.app, &gone.item_ref(), None).await.unwrap();
    // Not terminally failed (the server disk may be asleep/unmounted): long-backoff retry.
    env.wait_for("missing-file message", 10, |a| {
        let d = a.db.download(id2).unwrap().unwrap();
        d.state == DownloadState::Queued
            && d.error.unwrap_or_default().contains("no longer available")
    })
    .await;
    let err = env.app.db.download(id2).unwrap().unwrap().error.unwrap();
    assert!(
        err.contains("no longer available")
            && err.contains("404")
            && err.contains("missing on the server's disk")
            && err.contains("702.mp4")
            && err.contains("ask the server owner")
            && err.contains("retrying in"),
        "{err}"
    );
    // The file comes back (disk woke up): the next long-backoff retry completes it.
    env.mock.add(
        gone.part_key.as_deref().unwrap(),
        (*gone_data).clone(),
        "etag-702",
    );
    env.wait_for("recovered", 15, |a| all_completed(a, &[id2]))
        .await;
    env.app.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_survives_kill_and_restart() {
    let env = Env::new(1, 4096).await;
    let (it, data) = env.add_episode("srv", "801", "Killed", 1, 1, 12 * MIB as usize);
    DownloadManager::start(env.app.clone());
    let id = env
        .app
        .downloads
        .enqueue(&env.app, &it.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("progress", 10, |a| {
        a.db.download(id).unwrap().unwrap().bytes_done >= 3 * MIB as i64
    })
    .await;
    // "Kill" the process: all tasks stop; the db row is left as it was mid-transfer.
    env.app.shutdown.cancel();
    env.wait_for("stopped", 5, |a| a.downloads.active_ids().is_empty())
        .await;
    env.app
        .db
        .set_download_state(id, DownloadState::Downloading, None)
        .unwrap();
    let fin = naming::final_path(&env.dir.path().join("media"), &it);
    let part_len = std::fs::metadata(naming::part_path(&fin)).unwrap().len();
    assert!(part_len >= 3 * MIB);

    // Fresh process on the same db file and media dir.
    let db2 = Db::open(&env.dir.path().join("test.db")).unwrap();
    assert_eq!(db2.requeue_interrupted().unwrap(), 1);
    let app2 = Env::make_app(env.dir.path(), db2, env.backend.clone());
    app2.db
        .save_settings(&Settings {
            bandwidth_limit_kbps: 0,
            ..app2.db.settings().unwrap()
        })
        .unwrap();
    let n_before = env.mock.log().len();
    DownloadManager::start(app2.clone());
    let t = Instant::now();
    while !all_completed(&app2, &[id]) {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "{:?}",
            app2.db.download(id)
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let resumed_at = min_start_after(&env.mock, n_before);
    assert!(
        resumed_at > 0 && resumed_at <= part_len,
        "resumed at {resumed_at}, part was {part_len}"
    );
    assert!(
        resumed_at + MIB >= part_len,
        "re-fetched more than one sync window"
    );
    assert_same_file(&fin, &data);
    app2.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_startup_reconcile() {
    let env = Env::new(1, 0).await;
    let media = env.dir.path().join("media");
    // 1) Completed, but the file was deleted behind our back -> requeued.
    let a = episode("srv", "1", "R", 1, 1, "/library/parts/1/1/file.mkv", 10);
    env.app.db.upsert_item(&a).unwrap();
    env.app
        .db
        .set_item_local_path(
            &a.item_ref(),
            Some(&media.join("gone.mkv").to_string_lossy()),
        )
        .unwrap();
    let ia = env.app.db.enqueue_download(&a.item_ref(), 1, None).unwrap();
    env.app
        .db
        .set_download_state(ia, DownloadState::Completed, None)
        .unwrap();
    // 2) Queued, but the final file is already there with the right size -> completed.
    let b = episode("srv", "2", "R", 1, 2, "/library/parts/2/1/file.mkv", 5);
    env.app.db.upsert_item(&b).unwrap();
    let fb = target_path(&env.app, &b).unwrap();
    assert_eq!(fb, naming::final_path(&media, &b));
    std::fs::create_dir_all(fb.parent().unwrap()).unwrap();
    std::fs::write(&fb, b"12345").unwrap();
    let ib = env.app.db.enqueue_download(&b.item_ref(), 2, None).unwrap();
    // 3) Queued with a wrong-size file at the final path -> untouched.
    let c = episode("srv", "3", "R", 1, 3, "/library/parts/3/1/file.mkv", 50);
    env.app.db.upsert_item(&c).unwrap();
    std::fs::write(target_path(&env.app, &c).unwrap(), b"123").unwrap();
    let ic = env.app.db.enqueue_download(&c.item_ref(), 3, None).unwrap();

    assert_eq!(reconcile(&env.app).unwrap(), Some(2));
    assert_eq!(env.state(ia), DownloadState::Queued);
    assert!(env
        .app
        .db
        .item(&a.item_ref())
        .unwrap()
        .unwrap()
        .local_path
        .is_none());
    assert_eq!(env.state(ib), DownloadState::Completed);
    assert_eq!(
        env.app
            .db
            .item(&b.item_ref())
            .unwrap()
            .unwrap()
            .local_path
            .unwrap(),
        fb.to_string_lossy()
    );
    assert_eq!(env.state(ic), DownloadState::Queued);
}

#[tokio::test(flavor = "multi_thread")]
async fn unavailable_volume_cannot_claim_or_remove_another_disks_files() {
    use crate::app::platform::{Features, HeadlessPlatform, Notification, Platform};
    struct Unmounted;
    impl Platform for Unmounted {
        fn kind(&self) -> &'static str { "test" }
        fn features(&self) -> Features { HeadlessPlatform.features() }
        fn media_available(&self) -> bool { false }
        fn notify(&self, _: &Notification) -> bool { false }
        fn open_url(&self, _: &str) -> anyhow::Result<()> { unreachable!() }
        fn open_path(&self, _: &Path) -> anyhow::Result<()> { unreachable!() }
    }
    let folder = tempfile::tempdir().unwrap();
    let paths = Paths::for_dir(folder.path().to_owned());
    let app = App::with_platform(Db::open_in_memory().unwrap(), paths, Arc::new(Unmounted)).unwrap();
    let media = folder.path().join("media");
    std::fs::create_dir(&media).unwrap();
    app.db.save_settings(&Settings {
        media_dir: media.to_string_lossy().into_owned(), ..Settings::default()
    }).unwrap();
    let item = episode("srv", "1", "Test", 1, 1, "/library/parts/1/1/file.mkv", 5);
    let r = item.item_ref();
    app.db.upsert_item(&item).unwrap();
    let id = app.db.enqueue_download(&r, 1, None).unwrap();
    let file = naming::final_path(&media, &item);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"other").unwrap();
    assert_eq!(reconcile(&app).unwrap(), None);
    assert!(target_path(&app, &item).is_err());
    assert!(app.db.item(&r).unwrap().unwrap().local_path.is_none());
    app.db.set_item_local_path(&r, file.to_str()).unwrap();
    assert!(app.downloads.remove(&app, id, true).await.is_err());
    assert!(app.db.download(id).unwrap().is_some());
    assert_eq!(std::fs::read(file).unwrap(), b"other");
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_reconcile_waits_for_offline_media() {
    let env = Env::new(1, 0).await;
    // Media folder on a drive that is not mounted (yet).
    let offline = env.dir.path().join("nas").join("media");
    let s = env.app.db.settings().unwrap();
    env.app
        .db
        .save_settings(&Settings {
            media_dir: offline.to_string_lossy().into_owned(),
            ..s
        })
        .unwrap();
    let a = episode("srv", "1", "R", 1, 1, "/library/parts/1/1/file.mkv", 10);
    env.app.db.upsert_item(&a).unwrap();
    let lp = offline
        .join("TV Shows")
        .join("R")
        .join("Season 01")
        .join("a.mkv");
    env.app
        .db
        .set_item_local_path(&a.item_ref(), Some(&lp.to_string_lossy()))
        .unwrap();
    let ia = env.app.db.enqueue_download(&a.item_ref(), 1, None).unwrap();
    env.app
        .db
        .set_download_state(ia, DownloadState::Completed, None)
        .unwrap();
    // A completed file on another, unreachable drive is not "deleted" either.
    let b = episode("srv", "2", "R", 1, 2, "/library/parts/2/1/file.mkv", 10);
    env.app.db.upsert_item(&b).unwrap();
    let other = env.dir.path().join("usb").join("x").join("b.mkv");
    env.app
        .db
        .set_item_local_path(&b.item_ref(), Some(&other.to_string_lossy()))
        .unwrap();
    let ib = env.app.db.enqueue_download(&b.item_ref(), 2, None).unwrap();
    env.app
        .db
        .set_download_state(ib, DownloadState::Completed, None)
        .unwrap();

    assert_eq!(
        reconcile(&env.app).unwrap(),
        None,
        "media offline: postpone"
    );
    assert_eq!(env.state(ia), DownloadState::Completed);
    assert!(env
        .app
        .db
        .item(&a.item_ref())
        .unwrap()
        .unwrap()
        .local_path
        .is_some());

    // Drive mounted, file really gone (its season folder too) -> requeued. The file on the
    // still-unreachable other drive is left alone and re-checked later.
    std::fs::create_dir_all(&offline).unwrap();
    assert_eq!(reconcile(&env.app).unwrap(), None);
    assert_eq!(env.state(ia), DownloadState::Queued);
    assert!(env
        .app
        .db
        .item(&a.item_ref())
        .unwrap()
        .unwrap()
        .local_path
        .is_none());
    assert_eq!(env.state(ib), DownloadState::Completed);
    assert!(env
        .app
        .db
        .item(&b.item_ref())
        .unwrap()
        .unwrap()
        .local_path
        .is_some());
}

#[test]
fn download_priority_layout() {
    let mut e = episode("s", "1", "x", 2, 7, "/p", 1);
    assert_eq!(within_group(&e), 20_007);
    e.season_index = Some(0);
    e.episode_index = Some(3);
    assert!(within_group(&e) < 10_000);
    e.kind = ItemKind::Movie;
    assert_eq!(within_group(&e), 0);
    assert_eq!(group_of(-1), -1);
    assert_eq!(group_of(3 * GROUP + 20_007), 3);
    assert_eq!(group_of(-GROUP + 20_007), -1);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_rule_enqueues_across_sync_runs_stay_in_order() {
    let env = Env::new(1, 0).await;
    let dm = &env.app.downloads;
    let rule = Some(3);
    let (e1, _) = env.add_episode("srv", "11", "Ruled", 1, 1, 50_000);
    let (e2, _) = env.add_episode("srv", "12", "Ruled", 1, 2, 50_000);
    let (e3, _) = env.add_episode("srv", "13", "Ruled", 1, 3, 50_000);
    let (e4, _) = env.add_episode("srv", "14", "Ruled", 1, 4, 50_000);
    let (e5, _) = env.add_episode("srv", "15", "Ruled", 2, 1, 50_000);
    let (other, _) = env.add_episode("srv", "21", "Other", 1, 1, 50_000);
    let (movie, _) = env.add_episode("srv", "31", "Film", 0, 0, 50_000);
    let p = |id| env.app.db.download(id).unwrap().unwrap().priority;

    // Sync run 1: E1, E2 one at a time; they share a group and are ordered.
    let i1 = dm.enqueue(&env.app, &e1.item_ref(), rule).await.unwrap();
    let i2 = dm.enqueue(&env.app, &e2.item_ref(), rule).await.unwrap();
    assert_eq!(group_of(p(i1)), group_of(p(i2)));
    assert!(p(i1) < p(i2));
    DownloadManager::start(env.app.clone());
    env.wait_for("run 1", 10, |a| all_completed(a, &[i1, i2]))
        .await;

    // Meanwhile other things were queued manually.
    let io = dm.enqueue(&env.app, &other.item_ref(), None).await.unwrap();
    let im = dm.enqueue(&env.app, &movie.item_ref(), None).await.unwrap();
    dm.pause(&env.app, io).unwrap();
    dm.pause(&env.app, im).unwrap();

    // Sync run 2 (E1/E2 completed): E4 first, then E3 in a later run, then S2E1.
    let i4 = dm.enqueue(&env.app, &e4.item_ref(), rule).await.unwrap();
    let i3 = dm.enqueue(&env.app, &e3.item_ref(), rule).await.unwrap();
    let i5 = dm.enqueue(&env.app, &e5.item_ref(), rule).await.unwrap();
    // A later sync run re-enqueues the same items: priorities must be stable.
    let before = (p(i3), p(i4), p(i5));
    for it in [&e5, &e3, &e4] {
        dm.enqueue(&env.app, &it.item_ref(), rule).await.unwrap();
    }
    assert_eq!(before, (p(i3), p(i4), p(i5)));
    assert_eq!(group_of(p(i3)), group_of(p(i4)));
    assert_eq!(group_of(p(i4)), group_of(p(i5)));
    assert!(p(i3) < p(i4) && p(i4) < p(i5));
    // The show's new group comes after things queued before it (FIFO between groups).
    assert!(p(io) < p(im) && p(im) < p(i3));
    // Moving the show keeps its internal order, and re-enqueueing keeps the moved position.
    dm.move_to_top(&env.app, i5).unwrap();
    assert!(p(i3) < p(i4) && p(i4) < p(i5) && p(i5) < p(io));
    dm.enqueue(&env.app, &e4.item_ref(), rule).await.unwrap();
    assert!(p(i3) < p(i4) && p(i4) < p(i5) && p(i5) < p(io));

    env.wait_for("run 2", 10, |a| all_completed(a, &[i3, i4, i5]))
        .await;
    // Completion order is the robust signal: request order can legitimately interleave when a
    // later-enqueued earlier episode preempts a running one.
    let done = |id: i64| {
        env.app
            .db
            .download(id)
            .unwrap()
            .unwrap()
            .completed_at
            .unwrap()
    };
    assert!(done(i3) <= done(i4) && done(i4) <= done(i5));
    env.app.shutdown.cancel();
}

#[test]
fn download_part_status_parsing() {
    let j = br#"{"MediaContainer":{"Metadata":[{"Media":[{"Part":[{"key":"/library/parts/1/2/file.mp4","file":"/data/x.mp4","exists":false,"accessible":false}]}]}]}}"#;
    let s = PartStatus::from_metadata_json(j).unwrap();
    assert_eq!(
        (s.exists, s.accessible, s.file.as_deref()),
        (Some(false), Some(false), Some("/data/x.mp4"))
    );
    let j = br#"{"MediaContainer":{"Metadata":[{"Media":[{"Part":[{"exists":"1"}]}]}]}}"#;
    assert_eq!(
        PartStatus::from_metadata_json(j).unwrap().exists,
        Some(true)
    );
    assert!(PartStatus::from_metadata_json(b"{}").is_none());
}

// ------------------------------------------------------------------ segmented transfers

fn final_of(dir: &Path) -> PathBuf {
    dir.join("out").join("Show - S01E01 - Pilot.mkv")
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_parallel_byte_identical() {
    let mock = Mock::start().await;
    let p = "/library/parts/40/1/file.mkv";
    let data = mock.add(p, gen(20 * MIB as usize, 40), "e40");
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let (n, errs) = run_until_done(
        &mock,
        p,
        dir.path(),
        Some(data.len() as u64),
        &rec,
        &seg_cfg(4),
    )
    .await;
    assert!(errs.is_empty(), "{errs:?}");
    assert_eq!(n, data.len() as u64);
    assert_same_file(&final_of(dir.path()), &data);
    let log = mock.log();
    // About one request per 512 KiB segment (a few are split at the read-ahead window).
    assert!((40..=56).contains(&log.len()), "{} requests", log.len());
    assert!(log.iter().all(|l| l.2 == 206));
    assert_eq!(rec.restarts.load(Ordering::Relaxed), 0);
    assert_eq!(lock(&rec.etag).as_deref(), Some("\"e40\""));
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_survives_drops_and_errors_on_some_segments() {
    let mock = Mock::start().await;
    let p = "/library/parts/41/1/file.mkv";
    let data = mock.add(p, gen(10 * MIB as usize, 41), "e41");
    mock.faults(vec![
        Fault::DropAfter(100 * 1024),
        Fault::Status(503),
        Fault::DropAfter(1),
        Fault::StallAfter(200 * 1024),
        Fault::DropAfter(300 * 1024),
        Fault::Status(500),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let mut cfg = seg_cfg(4);
    cfg.read_timeout = Duration::from_millis(400);
    let (_, errs) = run_until_done(&mock, p, dir.path(), Some(data.len() as u64), &rec, &cfg).await;
    assert!(
        errs.is_empty(),
        "segment failures are retried inside the transfer: {errs:?}"
    );
    assert_same_file(&final_of(dir.path()), &data);
    assert_eq!(rec.restarts.load(Ordering::Relaxed), 0);
    // Partial segments were kept: some retry requests start mid-segment.
    assert!(
        mock.log()
            .iter()
            .any(|l| l.1.is_some_and(|s| s % (512 * 1024) != 0)),
        "{:?}",
        mock.log()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_kill_midway_resumes_from_part_length() {
    let mock = Mock::start().await;
    let p = "/library/parts/42/1/file.mkv";
    let data = mock.add(p, gen(16 * MIB as usize, 42), "e42");
    mock.st.chunk_delay_ms.store(3, Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let cancel = CancellationToken::new();
    *lock(&rec.cancel_at) = Some((5 * MIB, cancel.clone()));
    let cfg = seg_cfg(4);
    let r = run_transfer(
        &http(),
        &job(&mock, p, dir.path(), Some(data.len() as u64), &rec),
        &cfg,
        &RateLimiter::default(),
        &cancel,
        &rec,
    )
    .await;
    assert_eq!(r, Err(TransferError::Cancelled));
    let part = naming::part_path(&final_of(dir.path()));
    let part_len = std::fs::metadata(&part).unwrap().len();
    assert!(part_len >= 5 * MIB && part_len < 16 * MIB, "{part_len}");
    // The durable prefix and every recorded range hold the right bytes; nothing was written
    // beyond the bounded window past the prefix.
    let prefix = rec.durable.load(Ordering::Relaxed);
    let ranges = lock(&rec.ranges).clone();
    let got = std::fs::read(&part).unwrap();
    assert!(got[..prefix as usize] == data[..prefix as usize]);
    for &(a, b) in &ranges {
        assert!(
            a > prefix && b <= part_len,
            "{ranges:?} / {prefix} / {part_len}"
        );
        assert!(got[a as usize..b as usize] == data[a as usize..b as usize]);
    }
    assert!(part_len <= prefix + cfg.resume_window());
    assert!(rec.durable_total() >= 5 * MIB);
    // Bounded read-ahead: nothing was requested beyond write position + window.
    let window = 4 * 512 * 1024;
    let n1 = mock.log().len();
    assert!(
        mock.log()
            .iter()
            .all(|l| l.1.unwrap_or(0) < part_len + window + 512 * 1024),
        "{:?}",
        mock.log()
    );
    // Fresh "process".
    mock.st.chunk_delay_ms.store(0, Ordering::Relaxed);
    *lock(&rec.cancel_at) = None;
    let (_, errs) = run_until_done(&mock, p, dir.path(), Some(data.len() as u64), &rec, &cfg).await;
    assert!(errs.is_empty());
    // Resume continues each hole from its durable byte: nothing recorded is fetched again.
    assert_eq!(min_start_after(&mock, n1), prefix);
    for l in &mock.log()[n1..] {
        let s = l.1.unwrap_or(0);
        assert!(
            !ranges.iter().any(|&(a, b)| s >= a && s < b),
            "{s} in {ranges:?}"
        );
    }
    assert_same_file(&final_of(dir.path()), &data);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_etag_change_midway_restarts_from_zero() {
    let mock = Mock::start().await;
    let p = "/library/parts/43/1/file.mkv";
    let old = mock.add(p, gen(8 * MIB as usize, 43), "old");
    let new = gen(8 * MIB as usize, 4343);
    *lock(&mock.st.swap_after) = Some((5, p.to_string(), new.clone(), "new".into()));
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let (_, errs) = run_until_done(
        &mock,
        p,
        dir.path(),
        Some(old.len() as u64),
        &rec,
        &seg_cfg(4),
    )
    .await;
    assert!(errs.is_empty(), "{errs:?}");
    assert!(rec.restarts.load(Ordering::Relaxed) >= 1);
    assert_eq!(lock(&rec.etag).as_deref(), Some("\"new\""));
    assert_same_file(&final_of(dir.path()), &new);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_server_answering_200_falls_back_to_single_stream() {
    let mock = Mock::start().await;
    let p = "/library/parts/44/1/file.mkv";
    let data = mock.add(p, gen(6 * MIB as usize, 44), "e44");
    mock.faults(vec![Fault::IgnoreRange; 30]);
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let (_, errs) = run_until_done(
        &mock,
        p,
        dir.path(),
        Some(data.len() as u64),
        &rec,
        &seg_cfg(4),
    )
    .await;
    assert!(errs.is_empty(), "{errs:?}");
    assert_same_file(&final_of(dir.path()), &data);
    assert!(mock.log().iter().any(|l| l.2 == 200));
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_bandwidth_limit_is_global() {
    let mock = Mock::start().await;
    let p = "/library/parts/45/1/file.mkv";
    let data = mock.add(p, gen(3 * MIB as usize, 45), "e45");
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let t = Instant::now();
    let r = run_transfer(
        &http(),
        &job(&mock, p, dir.path(), Some(data.len() as u64), &rec),
        &seg_cfg(4),
        &RateLimiter::new(2 * MIB),
        &CancellationToken::new(),
        &rec,
    )
    .await;
    assert_eq!(r, Ok(data.len() as u64));
    assert!(
        t.elapsed() >= Duration::from_millis(1200),
        "4 connections must share the limit: {:?}",
        t.elapsed()
    );
    assert_same_file(&final_of(dir.path()), &data);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_and_single_report_slow_route() {
    for n in [1, 4] {
        let mock = Mock::start().await;
        let p = "/library/parts/46/1/file.mkv";
        let data = mock.add(p, gen(8 * MIB as usize, 46), "e46");
        mock.st.chunk_delay_ms.store(40, Ordering::Relaxed);
        let dir = tempfile::tempdir().unwrap();
        let rec = Rec::default();
        let cfg = TransferConfig {
            min_speed_bps: 200 * MIB,
            slow_window: Duration::from_millis(400),
            ..seg_cfg(n)
        };
        let r = run_transfer(
            &http(),
            &job(&mock, p, dir.path(), Some(data.len() as u64), &rec),
            &cfg,
            &RateLimiter::default(),
            &CancellationToken::new(),
            &rec,
        )
        .await;
        assert!(
            matches!(r, Err(TransferError::Slow(_))),
            "connections={n}: {r:?}"
        );
        // Progress is kept for the next route.
        assert!(
            std::fs::metadata(naming::part_path(&final_of(dir.path())))
                .unwrap()
                .len()
                > 0
        );
    }
}

/// Segmented engine, 416 on resume: a file that shrank in place is a size mismatch (so the
/// manager refreshes metadata) instead of retrying forever; a 416 that still reports the
/// expected size falls back to the single stream, which restarts cleanly.
#[tokio::test(flavor = "multi_thread")]
async fn download_seg_416_shrunk_file_and_fallback() {
    let full = gen(4 * MIB as usize, 48);
    let lm = format!("Mon, 01 Jan 2024 00:00:{:02} GMT", "e48".len() % 60);
    for shrunk in [true, false] {
        let mock = Mock::start().await;
        let p = "/library/parts/48/1/file.mkv";
        let served = if shrunk {
            full[..MIB as usize].to_vec()
        } else {
            full.clone()
        };
        mock.add(p, served, "e48");
        if !shrunk {
            mock.faults(vec![Fault::Status(416)]);
        }
        let dir = tempfile::tempdir().unwrap();
        let rec = Rec::default();
        *lock(&rec.etag) = Some("\"e48\"".into());
        *lock(&rec.lm) = Some(lm.clone());
        rec.durable.store(2 * MIB, Ordering::Relaxed);
        let j = job(&mock, p, dir.path(), Some(full.len() as u64), &rec);
        std::fs::create_dir_all(j.part_path.parent().unwrap()).unwrap();
        std::fs::write(&j.part_path, &full[..2 * MIB as usize]).unwrap();
        let r = run_transfer(
            &http(),
            &j,
            &seg_cfg(4),
            &RateLimiter::default(),
            &CancellationToken::new(),
            &rec,
        )
        .await;
        if shrunk {
            assert!(
                matches!(
                    r,
                    Err(TransferError::SizeMismatch { expected, remote })
                        if expected == 4 * MIB && remote == MIB
                ),
                "{r:?}"
            );
        } else {
            assert_eq!(r.unwrap(), full.len() as u64);
            assert_same_file(&final_of(dir.path()), &full);
        }
    }
}

/// Throttling by the limiter (user cap or yielding to browsing) below the route's expected
/// speed is never reported as a slow route.
#[tokio::test(flavor = "multi_thread")]
async fn download_throttling_does_not_trip_slow_route_guard() {
    for n in [1, 4] {
        let mock = Mock::start().await;
        let p = "/library/parts/47/1/file.mkv";
        let data = mock.add(p, gen(3 * MIB as usize, 47), "e47");
        let dir = tempfile::tempdir().unwrap();
        let rec = Rec::default();
        let cfg = TransferConfig {
            min_speed_bps: 200 * MIB,
            expected_bps: 500 * MIB,
            slow_window: Duration::from_millis(300),
            ..seg_cfg(n)
        };
        // Effective rate 4 MiB/s: far below what the guard expects, but that's our own cap.
        let r = run_transfer(
            &http(),
            &job(&mock, p, dir.path(), Some(data.len() as u64), &rec),
            &cfg,
            &RateLimiter::new(4 * MIB),
            &CancellationToken::new(),
            &rec,
        )
        .await;
        assert_eq!(r.unwrap(), data.len() as u64, "connections={n}");
        assert_same_file(&final_of(dir.path()), &data);
    }
}

// ------------------------------------------------------------------ route selection

#[tokio::test(flavor = "multi_thread")]
async fn download_route_benchmark_picks_fastest() {
    let slow = Mock::start().await;
    let fast = Mock::start().await;
    let p = "/library/parts/50/1/file.mkv";
    let data = gen(4 * MIB as usize, 50);
    slow.add(p, data.clone(), "e");
    fast.add(p, data, "e");
    slow.st.chunk_delay_ms.store(40, Ordering::Relaxed);
    let bases = vec![
        slow.base.clone(),
        "http://127.0.0.1:1".to_string(),
        fast.base.clone(),
    ];
    let cfg = route::BenchConfig {
        min_rebench_interval: Duration::ZERO,
        bad_route_ttl: Duration::ZERO,
        sample_bytes: 512 * 1024,
        max_time: Duration::from_millis(500),
        connect_budget: Duration::from_secs(2),
    };
    let headers = vec![("X-Plex-Token".to_string(), TOKEN.to_string())];
    let samples = route::benchmark(&http(), &bases, p, &headers, MIB, &cfg).await;
    assert!(samples[1].bps.is_none());
    let (s, f) = (samples[0].bps.unwrap(), samples[2].bps.unwrap());
    assert!(f > 3 * s, "fast {f} vs slow {s}");
    assert_eq!(route::best(&samples).unwrap().base, fast.base);
    assert_eq!(slow.log()[0].1, Some(MIB));
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_picks_fastest_route_and_reroutes_when_slow() {
    // The metadata connection (what plex.connect picked, e.g. a hairpinned local address) is slow.
    let env = Env::new(1, 0).await;
    let fast = Mock::start().await;
    env.mock.st.chunk_delay_ms.store(40, Ordering::Relaxed);
    env.app
        .db
        .upsert_server(&ServerInfo {
            id: "srv".into(),
            name: "Test".into(),
            access_token: TOKEN.into(),
            owned: true,
            connections: vec![
                ServerConnection {
                    uri: env.mock.base.clone(),
                    local: true,
                    relay: false,
                },
                ServerConnection {
                    uri: fast.base.clone(),
                    local: false,
                    relay: true,
                },
            ],
            best_uri: None,
            last_seen: None,
        })
        .unwrap();
    env.app.downloads.set_bench_config(route::BenchConfig {
        min_rebench_interval: Duration::ZERO,
        bad_route_ttl: Duration::from_secs(600),
        sample_bytes: 256 * 1024,
        max_time: Duration::from_millis(400),
        connect_budget: Duration::from_secs(2),
    });
    env.app.downloads.set_config(TransferConfig {
        slow_window: Duration::from_millis(600),
        ..test_cfg()
    });
    let (e1, d1) = env.add_episode("srv", "61", "Routed", 1, 1, 3 * MIB as usize);
    fast.add(e1.part_key.as_deref().unwrap(), (*d1).clone(), "etag-61");
    DownloadManager::start(env.app.clone());
    let i1 = env
        .app
        .downloads
        .enqueue(&env.app, &e1.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("e1", 20, |a| all_completed(a, &[i1])).await;
    assert_same_file(
        Path::new(
            &env.app
                .db
                .item(&e1.item_ref())
                .unwrap()
                .unwrap()
                .local_path
                .unwrap(),
        ),
        &d1,
    );
    assert_eq!(env.app.downloads.route_for("srv").unwrap().0, fast.base);
    // Only the benchmark touched the slow route; the bytes came from the fast one.
    let parts = |m: &Mock| {
        m.log()
            .into_iter()
            .filter(|l| l.0.starts_with("/library/parts/"))
            .count()
    };
    assert_eq!(parts(&env.mock), 1, "{:?}", env.mock.log());
    assert!(fast.log().len() > 3);
    let kv = env.app.db.kv_get("download.route.srv").unwrap().unwrap();
    assert!(kv.contains(&fast.base));

    // Mid-download the fast route degrades badly and the other one recovers: re-benchmark + switch.
    // (Degrade before e2 starts: it starts on the cached fast route, which no longer is.
    // Waiting for progress first raced with e2 finishing at full speed.)
    let (e2, d2) = env.add_episode("srv", "62", "Routed", 1, 2, 6 * MIB as usize);
    fast.add(e2.part_key.as_deref().unwrap(), (*d2).clone(), "etag-62");
    // ~640 KB/s over 4 connections: far below its benchmark even on a loaded test machine.
    fast.st.chunk_delay_ms.store(400, Ordering::Relaxed);
    env.mock.st.chunk_delay_ms.store(0, Ordering::Relaxed);
    let fast_before = fast.log().len();
    let i2 = env
        .app
        .downloads
        .enqueue(&env.app, &e2.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("e2", 30, |a| all_completed(a, &[i2])).await;
    assert_eq!(env.app.downloads.route_for("srv").unwrap().0, env.mock.base);
    assert!(
        fast.log().len() > fast_before,
        "e2 started on the fast route"
    );
    assert_same_file(
        Path::new(
            &env.app
                .db
                .item(&e2.item_ref())
                .unwrap()
                .unwrap()
                .local_path
                .unwrap(),
        ),
        &d2,
    );
    env.app.shutdown.cancel();
}

// ------------------------------------------------------------------ review fixes

fn movie(server: &str, rk: &str, title: &str, part: &str, size: usize) -> Item {
    Item {
        kind: ItemKind::Movie,
        title: title.into(),
        year: Some(2017),
        show_title: None,
        show_rating_key: None,
        season_index: None,
        episode_index: None,
        ..episode(server, rk, "x", 0, 0, part, size)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn download_same_title_items_get_distinct_paths_and_files() {
    let env = Env::new(3, 0).await;
    let mut items = vec![];
    // Same movie on two servers + a "4K Movies" copy + a title differing only in case.
    for (server, rk, title) in [
        ("srv", "71", "Alien"),
        ("srv2", "71", "Alien"),
        ("srv", "72", "Alien"),
        ("srv", "73", "ALIEN"),
    ] {
        let part = format!("/library/parts/{server}{rk}/1/file.mkv");
        let data = env.mock.add(
            &part,
            gen(
                600_000,
                rk.parse::<u64>().unwrap() * 7 + server.len() as u64,
            ),
            &format!("e{server}{rk}"),
        );
        let it = movie(server, rk, title, &part, data.len());
        env.app.db.upsert_item(&it).unwrap();
        items.push((it, data));
    }
    // Reservations are unique (case-insensitive) even while all are in progress.
    let paths: Vec<PathBuf> = items
        .iter()
        .map(|(it, _)| target_path(&env.app, it).unwrap())
        .collect();
    let keys: HashSet<String> = paths
        .iter()
        .map(|p| path_cmp_key(&p.to_string_lossy()))
        .collect();
    assert_eq!(keys.len(), 4, "{paths:?}");
    assert!(paths[0].ends_with(
        Path::new("Movies")
            .join("Alien (2017)")
            .join("Alien (2017).mkv")
    ));
    assert!(
        paths[1]
            .to_string_lossy()
            .ends_with("Alien (2017) [71].mkv"),
        "{paths:?}"
    );
    assert!(
        paths[2]
            .to_string_lossy()
            .ends_with("Alien (2017) [72].mkv"),
        "{paths:?}"
    );
    assert!(
        paths[3]
            .to_string_lossy()
            .ends_with("ALIEN (2017) [73].mkv"),
        "{paths:?}"
    );
    // Same rating key + same title on a third server: the server id disambiguates.
    let dup = movie(
        "srv3",
        "71",
        "Alien",
        "/library/parts/srv371/1/file.mkv",
        10,
    );
    env.app.db.upsert_item(&dup).unwrap();
    let pd = target_path(&env.app, &dup).unwrap();
    assert!(
        pd.to_string_lossy().ends_with("Alien (2017) [71-srv3].mkv"),
        "{pd:?}"
    );
    env.app.db.kv_delete(&path_key(&dup.item_ref())).unwrap();
    // Stable on re-ask.
    assert_eq!(target_path(&env.app, &items[1].0).unwrap(), paths[1]);

    // Download all at once (3 concurrent) and check each file is its own content.
    let mut ids = vec![];
    for (it, _) in &items {
        ids.push(
            env.app
                .db
                .enqueue_download(&it.item_ref(), 1, None)
                .unwrap(),
        );
    }
    DownloadManager::start(env.app.clone());
    env.wait_for("all", 20, |a| all_completed(a, &ids)).await;
    for (it, data) in &items {
        let lp = env
            .app
            .db
            .item(&it.item_ref())
            .unwrap()
            .unwrap()
            .local_path
            .unwrap();
        assert_same_file(Path::new(&lp), data);
    }

    // Removing one never deletes another's file.
    let lp0 = env
        .app
        .db
        .item(&items[0].0.item_ref())
        .unwrap()
        .unwrap()
        .local_path
        .unwrap();
    env.app
        .downloads
        .remove(&env.app, ids[1], true)
        .await
        .unwrap();
    assert!(!paths[1].exists());
    assert!(Path::new(&lp0).exists() && paths[2].exists() && paths[3].exists());
    env.app.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn download_remove_skips_paths_used_by_another_item() {
    // Legacy state (older version): two items reserved the same path; one completed there.
    let env = Env::new(1, 0).await;
    let media = env.dir.path().join("media");
    let a = movie("srv", "81", "Same", "/library/parts/81/1/file.mkv", 10);
    let b = movie("srv2", "81", "Same", "/library/parts/x81/1/file.mkv", 10);
    env.app.db.upsert_item(&a).unwrap();
    env.app.db.upsert_item(&b).unwrap();
    let shared = naming::final_path(&media, &a);
    std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
    std::fs::write(&shared, b"0123456789").unwrap();
    env.app
        .db
        .set_item_local_path(&b.item_ref(), Some(&shared.to_string_lossy()))
        .unwrap();
    // Different case, same file on NTFS.
    let upper = shared.to_string_lossy().to_uppercase();
    env.app.db.kv_set(&path_key(&a.item_ref()), &upper).unwrap();
    let ia = env.app.db.enqueue_download(&a.item_ref(), 1, None).unwrap();
    env.app.downloads.remove(&env.app, ia, true).await.unwrap();
    assert!(shared.exists(), "another item's file must survive");
    // And a's next reservation moves away from b's file.
    let pa = target_path(&env.app, &a).unwrap();
    assert_ne!(
        path_cmp_key(&pa.to_string_lossy()),
        path_cmp_key(&shared.to_string_lossy())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn download_never_resumes_unverifiable_part() {
    let env = Env::new(1, 0).await;
    let (it, data) = env.add_episode("srv", "91", "Foreign", 1, 1, 2 * MIB as usize);
    // A stale .part (e.g. another item's, from a name collision) sits at our reserved path.
    let fin = target_path(&env.app, &it).unwrap();
    std::fs::create_dir_all(fin.parent().unwrap()).unwrap();
    std::fs::write(naming::part_path(&fin), vec![0xAAu8; 700_000]).unwrap();
    DownloadManager::start(env.app.clone());
    let id = env
        .app
        .downloads
        .enqueue(&env.app, &it.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("done", 15, |a| all_completed(a, &[id])).await;
    assert_same_file(&fin, &data);
    env.app.shutdown.cancel();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn download_remove_keeps_trying_files_in_use() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = Env::new(1, 0).await;
    let (it, _) = env.add_episode("srv", "95", "Locked", 1, 1, 100_000);
    DownloadManager::start(env.app.clone());
    let id = env
        .app
        .downloads
        .enqueue(&env.app, &it.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("done", 10, |a| all_completed(a, &[id])).await;
    let lp = PathBuf::from(
        env.app
            .db
            .item(&it.item_ref())
            .unwrap()
            .unwrap()
            .local_path
            .unwrap(),
    );
    // Open without FILE_SHARE_DELETE, like a player / Explorer preview.
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&lp)
        .unwrap();
    env.app.downloads.remove(&env.app, id, true).await.unwrap();
    assert!(lp.exists());
    assert!(pending_deletes(&env.app).contains(&lp.to_string_lossy().into_owned()));
    drop(handle);
    retry_pending_deletes(&env.app).await;
    assert!(!lp.exists());
    assert!(pending_deletes(&env.app).is_empty());
    env.app.shutdown.cancel();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn download_rename_retries_while_target_is_locked() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.part"), dir.path().join("b.mkv"));
    std::fs::write(&a, b"new").unwrap();
    std::fs::write(&b, b"old").unwrap();
    let h = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&b)
        .unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        drop(h);
    });
    rename_with_retry(&a, &b).await.unwrap();
    t.join().unwrap();
    assert_eq!(std::fs::read(&b).unwrap(), b"new");
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_unsynced_data_stays_bounded() {
    let mock = Mock::start().await;
    let p = "/library/parts/96/1/file.mkv";
    let data = mock.add(p, gen(12 * MIB as usize, 96), "e96");
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    // Time-based syncs effectively off: only the byte bound applies.
    let cfg = TransferConfig {
        sync_bytes: MIB,
        sync_interval: Duration::from_secs(3600),
        ..seg_cfg(6)
    };
    run_until_done(&mock, p, dir.path(), Some(data.len() as u64), &rec, &cfg).await;
    let cps = lock(&rec.checkpoints).clone();
    let mut prev = 0;
    for c in &cps {
        // Unsynced data: one sync window plus what each connection buffers.
        assert!(
            c - prev <= cfg.sync_bytes + 6 * super::segmented::WRITE_CHUNK as u64 + MIB / 2,
            "unsynced span {} in {cps:?}",
            c - prev
        );
        prev = *c;
    }
    // Resume trusts the checkpoint anywhere within the bounded window.
    assert!(cfg.resume_window() >= cfg.sync_bytes + cfg.segment_size);
    assert_eq!(
        resume_offset(10 * MIB, Some(7 * MIB), cfg.resume_window()),
        7 * MIB
    );
}

#[test]
fn download_route_rebench_is_throttled() {
    let dm = DownloadManager::new();
    let inner = &dm.inner;
    let fresh = |inner: &Inner| lock(&inner.routes).get("s").unwrap().at.elapsed() < ROUTE_TTL;
    lock(&inner.routes).insert(
        "s".into(),
        RouteEntry {
            base: "http://a".into(),
            bps: 1,
            at: Instant::now(),
            benched_at: Some(Instant::now()),
        },
    );
    // Soft failure right after a benchmark: keep the route.
    forget_route(inner, "s", None);
    assert!(fresh(inner));
    // The route can't be connected at all: re-pick now and avoid it.
    forget_route(inner, "s", Some("http://a"));
    assert!(!fresh(inner));
    assert!(lock(&inner.bad_routes).contains_key("http://a"));
    // Soft failure long after the benchmark: re-benchmark.
    lock(&inner.routes).insert(
        "s".into(),
        RouteEntry {
            base: "http://b".into(),
            bps: 1,
            at: Instant::now(),
            benched_at: Instant::now().checked_sub(Duration::from_secs(300)),
        },
    );
    forget_route(inner, "s", None);
    assert!(!fresh(inner));
}

#[test]
fn download_long_backoff_grows_to_hours() {
    let c = TransferConfig::default();
    assert_eq!(c.long_backoff(1), Duration::from_secs(300));
    assert_eq!(c.long_backoff(2), Duration::from_secs(600));
    assert_eq!(c.long_backoff(20), Duration::from_secs(6 * 3600));
}

// ------------------------------------------------------------------ UX: order, progress, yield

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_one_file_per_show_at_a_time() {
    // Two slots; show A has E1+E2 queued, show B one episode. 4 MiB/s total.
    let env = Env::new(2, 4096).await;
    let (a1, _) = env.add_episode("srv", "201", "A", 1, 1, 3 * MIB as usize);
    let (a2, _) = env.add_episode("srv", "202", "A", 1, 2, 3 * MIB as usize);
    let (b1, _) = env.add_episode("srv", "301", "B", 1, 1, 3 * MIB as usize);
    let dm = &env.app.downloads;
    let ia1 = dm.enqueue(&env.app, &a1.item_ref(), None).await.unwrap();
    let ia2 = dm.enqueue(&env.app, &a2.item_ref(), None).await.unwrap();
    let ib1 = dm.enqueue(&env.app, &b1.item_ref(), None).await.unwrap();
    DownloadManager::start(env.app.clone());
    let t = Instant::now();
    let mut saw_a1_with_b1 = false;
    let mut a2_seen = false;
    while !all_completed(&env.app, &[ia1, ia2, ib1]) {
        assert!(t.elapsed() < Duration::from_secs(30), "timeout");
        let active = dm.active_ids();
        assert!(
            !(active.contains(&ia1) && active.contains(&ia2)),
            "E1 and E2 of one show ran in parallel"
        );
        saw_a1_with_b1 |= active.contains(&ia1) && active.contains(&ib1);
        if !a2_seen && active.contains(&ia2) {
            a2_seen = true;
            assert!(
                all_completed(&env.app, &[ia1]),
                "E2 started before E1 finished"
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(saw_a1_with_b1, "the free slot goes to the next show");
    env.app.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_reports_live_received_bytes() {
    let env = Env::new(1, 2048).await;
    let (it, _) = env.add_episode("srv", "401", "Live", 1, 1, 4 * MIB as usize);
    let mut events = env.app.events.subscribe();
    DownloadManager::start(env.app.clone());
    let id = env
        .app
        .downloads
        .enqueue(&env.app, &it.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("live progress", 10, |a| {
        a.downloads
            .live_progress(id)
            .is_some_and(|(r, s)| r > 0 && s > 0)
    })
    .await;
    // The durable resume point first, then the live count (both only grow): live >= durable.
    let durable = env.app.db.download(id).unwrap().unwrap().bytes_done;
    if let Some((received, _)) = env.app.downloads.live_progress(id) {
        assert!(received as i64 >= durable);
    }
    env.wait_for("done", 20, |a| all_completed(a, &[id])).await;
    // The row is marked completed just before the transfer task drops its live counter.
    env.wait_for("live progress cleared", 5, |a| a.downloads.live_progress(id).is_none())
        .await;
    let mut n = 0;
    while let Ok(ev) = events.try_recv() {
        if let AppEvent::DownloadProgress {
            bytes_done,
            bytes_received,
            bytes_total,
            ..
        } = ev
        {
            assert!(bytes_received >= bytes_done && Some(bytes_received) <= bytes_total);
            n += 1;
        }
    }
    assert!(n > 0);
    env.app.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_ui_activity_yields_bandwidth() {
    let env = Env::new(1, 0).await;
    let (it, _) = env.add_episode("srv", "501", "Yield", 1, 1, 24 * MIB as usize);
    // Four connections each fetch 96 chunks. Keep the mock transfer running
    // beyond the one-second meter window even on high-resolution timers.
    env.mock.st.chunk_delay_ms.store(20, Ordering::Relaxed);
    let s0 = env.app.db.settings().unwrap();
    env.app
        .db
        .save_settings(&Settings {
            yield_to_browsing: false,
            ..s0.clone()
        })
        .unwrap();
    DownloadManager::start(env.app.clone());
    let id = env
        .app
        .downloads
        .enqueue(&env.app, &it.item_ref(), None)
        .await
        .unwrap();
    let lim = &env.app.downloads.inner.limiter;
    env.wait_for("traffic measured", 10, |_| lim.measured_bps() > 0)
        .await;
    env.wait_for("setting applied", 10, |a| {
        !a.downloads.inner.yield_enabled.load(Ordering::Relaxed)
    })
    .await;
    env.app.downloads.ui_activity();
    assert!(!lim.yielding(), "yield_to_browsing=false");
    env.app
        .db
        .save_settings(&Settings {
            yield_to_browsing: true,
            ..s0
        })
        .unwrap();
    env.app.downloads.kick();
    env.wait_for("setting applied", 10, |a| {
        a.downloads.inner.yield_enabled.load(Ordering::Relaxed)
    })
    .await;
    let free = lim.measured_bps();
    env.app.downloads.ui_activity();
    assert!(lim.yielding());
    let eff = lim.effective_rate();
    assert!(
        eff > 0 && (eff as f64) < free as f64 * 0.8,
        "effective {eff} vs measured {free}"
    );
    let _ = id;
    env.app.shutdown.cancel();
}

// ------------------------------------------------------------------ live (real server)

/// New engine against the real owned server: benchmark all routes, download ~30 MB segmented,
/// "kill", resume to ~60 MB, and check a resumed region byte-for-byte against a direct Range
/// request on the metadata connection.
/// Run: `cargo test download_live -- --ignored --nocapture`. Uses dev-secrets/account_token.txt.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn download_live_partial_resume_matches_server() {
    let secrets = std::env::var_os("PLEX_DEV_SECRETS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dev-secrets"));
    let token =
        std::fs::read_to_string(secrets.join("account_token.txt")).expect("account_token.txt");
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("live.db")).unwrap();
    db.kv_set("client_id", "plex-offline-devtest").unwrap();
    db.set_account_token(Some(token.trim())).unwrap();
    let app = App::new(db, Paths::for_dir(dir.path().to_path_buf())).unwrap();
    let servers = app.plex.refresh_servers().await.expect("refresh servers");
    let server = servers
        .iter()
        .find(|s| s.name == "vm-plex-win10")
        .expect("owned server")
        .clone();
    let conn = app.plex.connect(&server.id).await.expect("connect");
    let item = conn.details("126433").await.expect("details").item;
    let size = item.part_size.expect("part size") as u64;
    let part_key = item.part_key.clone().expect("part key");
    println!(
        "live: {} ({} MB); metadata connection: {}",
        item.display_name(),
        size / 1_000_000,
        route::host_of(&conn.base_url)
    );

    // Route benchmark (same code path as the manager).
    let inner = app.downloads.inner.clone();
    let ep = Endpoint {
        base_url: conn.base_url.clone(),
        token: conn.token.clone(),
        client_id: conn.client_id.clone(),
    };
    let headers = vec![
        ("X-Plex-Token".to_string(), ep.token.clone()),
        ("X-Plex-Client-Identifier".to_string(), ep.client_id.clone()),
    ];
    let cands = route_candidates(&app, &server.id, &ep.base_url);
    let samples = route::benchmark(
        &inner.http,
        &cands,
        &part_key,
        &headers,
        size / 2,
        &route::BenchConfig::default(),
    )
    .await;
    for smp in &samples {
        println!(
            "live: bench {:<45} {}",
            route::host_of(&smp.base),
            match smp.bps {
                Some(b) => format!("{} KiB/s", b / 1024),
                None => format!("failed: {}", smp.error.clone().unwrap_or_default()),
            }
        );
    }
    let chosen = choose_route(&app, &inner, &ep, &server.id, &part_key, Some(size)).await;
    println!(
        "live: chosen route {} ({} KiB/s benchmark)",
        route::host_of(&chosen.base),
        chosen.bps / 1024
    );

    let fin = dir.path().join("live.bin");
    let rec = Rec::default();
    let mk_job = |rec: &Rec| TransferJob {
        url: part_url(&chosen.base, &part_key),
        headers: headers.clone(),
        part_path: naming::part_path(&fin),
        final_path: fin.clone(),
        expected_size: Some(size),
        etag: lock(&rec.etag).clone(),
        last_modified: lock(&rec.lm).clone(),
        durable_hint: Some(rec.durable.load(Ordering::Relaxed)),
        durable_ranges: lock(&rec.ranges).clone(),
        sparse: false,
    };
    let cfg = TransferConfig {
        connections: 4,
        ..TransferConfig::default()
    };
    let mut first_resume_start = 0;
    for stop_at in [30 * MIB, 60 * MIB] {
        let before = rec.durable.load(Ordering::Relaxed);
        if before > 0 {
            first_resume_start = before;
        }
        let cancel = CancellationToken::new();
        *lock(&rec.cancel_at) = Some((stop_at, cancel.clone()));
        let t = Instant::now();
        let r = run_transfer(
            &inner.http,
            &mk_job(&rec),
            &cfg,
            &RateLimiter::default(),
            &cancel,
            &rec,
        )
        .await;
        assert_eq!(r, Err(TransferError::Cancelled));
        let after = rec.durable.load(Ordering::Relaxed);
        let secs = t.elapsed().as_secs_f64();
        println!(
            "live: {} -> {} MB in {:.1}s = {:.0} KiB/s with {} connections",
            before / MIB,
            after / MIB,
            secs,
            (after - before) as f64 / 1024.0 / secs,
            cfg.connections
        );
    }
    assert_eq!(
        rec.restarts.load(Ordering::Relaxed),
        0,
        "validators must be stable across routes/requests"
    );
    let local = std::fs::read(naming::part_path(&fin)).unwrap();
    assert!(local.len() as u64 >= 60 * MIB);
    // Compare a region written by the resumed run (incl. the resume boundary) with the server.
    let start = first_resume_start.saturating_sub(MIB);
    let resp = conn.get_stream(&part_key, Some(start)).await.unwrap();
    assert_eq!(resp.status().as_u16(), 206);
    let mut remote = Vec::new();
    let mut st = resp.bytes_stream();
    while remote.len() < 4 * MIB as usize {
        remote.extend_from_slice(&st.next().await.unwrap().unwrap());
    }
    assert!(
        remote[..4 * MIB as usize] == local[start as usize..(start + 4 * MIB) as usize],
        "resumed bytes differ from server"
    );
    println!(
        "live: bytes {}..{} (across the resume point) match the server",
        start,
        start + 4 * MIB
    );
}

/// Diagnostic: inspect an item's Media/Part on every server and probe the part with a Range GET.
/// `PROBE_RK=50895 cargo test download_live_probe -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn download_live_probe_part() {
    let rk = std::env::var("PROBE_RK").unwrap_or_else(|_| "50895".into());
    let secrets = std::env::var_os("PLEX_DEV_SECRETS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dev-secrets"));
    let token = std::fs::read_to_string(secrets.join("account_token.txt")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("probe.db")).unwrap();
    db.kv_set("client_id", "plex-offline-devtest").unwrap();
    db.set_account_token(Some(token.trim())).unwrap();
    let app = App::new(db, Paths::for_dir(dir.path().to_path_buf())).unwrap();
    for s in app.plex.refresh_servers().await.unwrap() {
        println!("== server {} owned={}", s.name, s.owned);
        let conn = match app.plex.connect(&s.id).await {
            Ok(c) => c,
            Err(e) => {
                println!("   connect failed: {e:#}");
                continue;
            }
        };
        let raw = conn
            .get_bytes(&format!("/library/metadata/{rk}?checkFiles=1"))
            .await;
        match &raw {
            Ok(b) => {
                let txt = String::from_utf8_lossy(b);
                let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                let md = &v["MediaContainer"]["Metadata"][0];
                println!(
                    "   title={} type={} show={} s{}e{}",
                    md["title"], md["type"], md["grandparentTitle"], md["parentIndex"], md["index"]
                );
                for m in md["Media"].as_array().cloned().unwrap_or_default() {
                    println!(
                        "   Media id={} container={} parts={}",
                        m["id"],
                        m["container"],
                        m["Part"].as_array().map(|a| a.len()).unwrap_or(0)
                    );
                    for p in m["Part"].as_array().cloned().unwrap_or_default() {
                        println!(
                            "     Part key={} size={} file={} accessible={} exists={}",
                            p["key"], p["size"], p["file"], p["accessible"], p["exists"]
                        );
                    }
                }
            }
            Err(e) => println!("   metadata failed: {e:#}"),
        }
        match conn.details(&rk).await {
            Ok(d) => {
                let key = d.item.part_key.clone().unwrap_or_default();
                println!("   details part_key={key} size={:?}", d.item.part_size);
                for (label, start) in [
                    ("range 0", Some(0)),
                    ("range 1000", Some(1000)),
                    ("no range", None),
                ] {
                    match conn.get_stream(&key, start).await {
                        Ok(r) => println!(
                            "   get_stream {label}: {} cr={:?}",
                            r.status(),
                            r.headers().get("content-range")
                        ),
                        Err(e) => println!("   get_stream {label}: error {e:#}"),
                    }
                }
                let url = part_url(&conn.base_url, &key);
                let r = http()
                    .get(&url)
                    .header("X-Plex-Token", conn.token.clone())
                    .header("Range", "bytes=1000-")
                    .send()
                    .await;
                match r {
                    Ok(r) => println!(
                        "   our request: {} cr={:?}",
                        r.status(),
                        r.headers().get("content-range")
                    ),
                    Err(e) => println!("   our request error: {e}"),
                }
                let backend: Arc<dyn Backend> = Arc::new(PlexBackend);
                let r = ItemRef {
                    server_id: s.id.clone(),
                    rating_key: rk.clone(),
                };
                let e = TransferError::Http {
                    status: 404,
                    message: "Not Found".into(),
                };
                println!(
                    "   404 message: {}",
                    missing_file_message(&app, &backend, &r, &e).await
                );
            }
            Err(e) => println!("   details failed: {e:#}"),
        }
    }
}

// ------------------------------------------------------------------ low disk space

/// One criterion for pausing and auto-resuming (whole remaining size + reserve), so a paused
/// download doesn't resume with room for only part of it and pause again every check.
#[tokio::test(flavor = "multi_thread")]
async fn download_low_space_single_criterion_no_flapping() {
    let env = Env::new(1, 0).await;
    let mut s = env.app.db.settings().unwrap();
    s.min_free_space_mb = 100;
    env.app.db.save_settings(&s).unwrap();
    let reserve = 100 * MIB;
    let size = 200 * MIB; // as reported by the server; never actually downloaded here
    let part = "/library/parts/501/1/file.mkv";
    env.mock.add(part, gen(MIB as usize, 501), "etag-501");
    let it = episode("srv", "501", "Space", 1, 1, part, size as usize);
    lock(&env.backend.items).insert("501".into(), it.clone());
    transfer::set_test_free_space(env.dir.path(), Some(50 * MIB));
    let mut events = env.app.events.subscribe();
    DownloadManager::start(env.app.clone());
    let id = env
        .app
        .downloads
        .enqueue(&env.app, &it.item_ref(), None)
        .await
        .unwrap();
    let low_space = |a: &App| {
        let d = a.db.download(id).unwrap().unwrap();
        d.state == DownloadState::Paused
            && d.error
                .as_deref()
                .unwrap_or("")
                .starts_with(LOW_SPACE_PREFIX)
    };
    env.wait_for("low-space pause", 10, low_space).await;
    let err = env.app.db.download(id).unwrap().unwrap().error.unwrap();
    assert!(err.contains("needs 0.3 GB free"), "{err}");
    // Room for 100 MiB of the remaining 200 MiB: the old 64 MiB rule resumed here (and the
    // start check paused it again, with a notice, every 15 s). Now it stays paused.
    transfer::set_test_free_space(env.dir.path(), Some(reserve + 100 * MIB));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        low_space(&env.app),
        "resumed without room for the whole file"
    );
    let mut notices = 0;
    while let Ok(ev) = events.try_recv() {
        if let AppEvent::Notice { message, .. } = ev {
            if message.starts_with("Downloads paused") {
                notices += 1;
            }
        }
    }
    assert_eq!(notices, 1);
    // Enough for everything: resumes.
    transfer::set_test_free_space(env.dir.path(), Some(reserve + size + MIB));
    env.wait_for("auto-resume", 10, |a| !low_space(a)).await;
    env.app.shutdown.cancel();
}

/// Disk completely full: the database (same partition) can't save the low-space pause either.
/// The pause must still take effect (no stuck "downloading" row at 0 B/s), show its notice, be
/// saved once the database accepts writes, and resume when space is freed.
#[tokio::test(flavor = "multi_thread")]
async fn download_full_disk_pause_survives_failed_db_write() {
    let env = Env::new(1, 2048).await;
    let mut s = env.app.db.settings().unwrap();
    s.min_free_space_mb = 100;
    env.app.db.save_settings(&s).unwrap();
    transfer::set_test_free_space(env.dir.path(), Some(10_000 * MIB));
    let (it, _) = env.add_episode("srv", "502", "Full", 1, 1, 16 * MIB as usize);
    let mut events = env.app.events.subscribe();
    DownloadManager::start(env.app.clone());
    let id = env
        .app
        .downloads
        .enqueue(&env.app, &it.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("transferring", 10, |a| {
        a.downloads.live_progress(id).is_some_and(|(r, _)| r > 0)
    })
    .await;
    let raw_state = |a: &App| -> String {
        a.db.with(|c| c.query_row("SELECT state FROM downloads WHERE id=?1", [id], |r| r.get(0)))
            .unwrap()
    };
    let low_space = |a: &App| {
        let d = a.db.download(id).unwrap().unwrap();
        d.state == DownloadState::Paused
            && d.error.as_deref().unwrap_or("").starts_with(LOW_SPACE_PREFIX)
    };

    // No space left, and every database write fails ("database or disk is full").
    env.app.db.with(|c| c.execute_batch("PRAGMA query_only=ON")).unwrap();
    transfer::set_test_free_space(env.dir.path(), Some(0));
    env.wait_for("low-space pause (in memory)", 10, low_space).await;
    assert_eq!(raw_state(&env.app), "downloading", "the row could not be written");
    assert!(env.app.downloads.live_progress(id).is_none(), "transfer stopped");
    let mut notices = 0;
    while let Ok(ev) = events.try_recv() {
        if let AppEvent::Notice { message, .. } = ev {
            if message.starts_with("Downloads paused") {
                notices += 1;
            }
        }
    }
    assert_eq!(notices, 1, "the low-space notice is shown even though the pause wasn't saved");

    // The database accepts writes again (some space freed, not enough to resume): saved.
    env.app.db.with(|c| c.execute_batch("PRAGMA query_only=OFF")).unwrap();
    env.wait_for("pause saved", 10, |a| raw_state(a) == "paused").await;
    assert!(low_space(&env.app));

    // Enough space: resumes from its resume point and completes.
    transfer::set_test_free_space(env.dir.path(), Some(10_000 * MIB));
    env.wait_for("auto-resume and finish", 30, |a| all_completed(a, &[id])).await;
    env.app.shutdown.cancel();
}

#[test]
fn download_low_space_gate_backs_off_quick_repauses() {
    let mut g = LowSpaceGate::default();
    let t0 = Instant::now();
    let s = Duration::from_secs;
    assert!(g.paused(1, t0), "first pause shows a notice");
    assert!(g.may_resume(1, t0));
    g.resumed(1, t0 + s(1));
    // Paused again right after resuming: no notice, wait a minute before the next resume.
    assert!(!g.paused(1, t0 + s(2)));
    assert!(!g.may_resume(1, t0 + s(30)));
    assert!(g.may_resume(1, t0 + s(63)));
    g.resumed(1, t0 + s(63));
    assert!(!g.paused(1, t0 + s(64)));
    assert!(!g.may_resume(1, t0 + s(64 + 100)), "doubles");
    assert!(g.may_resume(1, t0 + s(64 + 121)));
    // A pause long after the last resume starts over.
    g.resumed(1, t0 + s(200));
    g.paused(1, t0 + s(1000));
    assert!(g.may_resume(1, t0 + s(1000)));
    // Notices are rate-limited across downloads.
    assert!(!g.paused(2, t0 + s(300)));
    assert!(g.paused(3, t0 + s(1700)));
}

// ------------------------------------------------------------------ never clobber user files

fn kv_reserved(env: &Env, it: &Item) -> Option<PathBuf> {
    env.app
        .db
        .kv_get(&path_key(&it.item_ref()))
        .unwrap()
        .map(PathBuf::from)
}

fn local_of(env: &Env, it: &Item) -> PathBuf {
    PathBuf::from(
        env.app
            .db
            .item(&it.item_ref())
            .unwrap()
            .unwrap()
            .local_path
            .unwrap(),
    )
}

/// A file that exists on disk but isn't ours is never chosen or replaced: neither when it is
/// there before the download starts, nor when it appears while downloading.
#[tokio::test(flavor = "multi_thread")]
async fn download_never_overwrites_unmanaged_files() {
    let env = Env::new(2, 1024).await;
    let media = PathBuf::from(env.app.settings().media_dir);
    // 1) Already there.
    let (a, da) = env.add_episode("srv", "601", "Clobber", 1, 1, MIB as usize);
    let base_a = naming::final_path(&media, &a);
    std::fs::create_dir_all(base_a.parent().unwrap()).unwrap();
    std::fs::write(&base_a, b"user's own file").unwrap();
    // 2) Appears mid-download (1 MiB/s cap: ~3 s).
    let (b, db_) = env.add_episode("srv", "602", "Clobber2", 1, 1, 3 * MIB as usize);
    DownloadManager::start(env.app.clone());
    let ia = env
        .app
        .downloads
        .enqueue(&env.app, &a.item_ref(), None)
        .await
        .unwrap();
    let ib = env
        .app
        .downloads
        .enqueue(&env.app, &b.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("b downloading", 10, |x| {
        x.downloads.live_progress(ib).is_some_and(|(r, _)| r > 0)
    })
    .await;
    let fin_b = kv_reserved(&env, &b).unwrap();
    assert!(!fin_b.exists());
    std::fs::write(&fin_b, b"appeared meanwhile").unwrap();
    env.wait_for("done", 30, |x| all_completed(x, &[ia, ib]))
        .await;
    assert_eq!(std::fs::read(&base_a).unwrap(), b"user's own file");
    assert_eq!(std::fs::read(&fin_b).unwrap(), b"appeared meanwhile");
    let (la, lb) = (local_of(&env, &a), local_of(&env, &b));
    assert_ne!(la, base_a);
    assert_ne!(lb, fin_b);
    assert_same_file(&la, &da);
    assert_same_file(&lb, &db_);
    assert!(!naming::part_path(&fin_b).exists());
    env.app.shutdown.cancel();
}

/// A pending delete of an old `X.mkv.part` must not remove the `.part` of an item that has
/// since reserved `X.mkv`; pending-delete paths also count as taken for new reservations.
#[tokio::test(flavor = "multi_thread")]
async fn download_pending_deletes_spare_reused_paths() {
    let env = Env::new(1, 0).await;
    let media = PathBuf::from(env.app.settings().media_dir);
    let (b, _) = env.add_episode("srv", "611", "Pending", 1, 1, 1000);
    let fin = target_path(&env.app, &b).unwrap();
    std::fs::create_dir_all(fin.parent().unwrap()).unwrap();
    let part = naming::part_path(&fin);
    std::fs::write(&part, b"in progress").unwrap();
    let stale = media.join("stale.mkv");
    std::fs::write(&stale, b"old").unwrap();
    add_pending_deletes(&env.app, &[part.clone(), stale.clone()]);
    retry_pending_deletes(&env.app).await;
    assert!(part.exists(), "re-added item's .part was deleted");
    assert!(!stale.exists(), "unreferenced pending delete still runs");
    // A path waiting to be deleted is not handed out again.
    let (c, _) = env.add_episode("srv", "612", "Pending2", 1, 1, 1000);
    let base_c = naming::final_path(&media, &c);
    add_pending_deletes(&env.app, std::slice::from_ref(&base_c));
    assert_ne!(target_path(&env.app, &c).unwrap(), base_c);
}

// ------------------------------------------------------------------ progress under interruptions

/// Chaos regression: a slow server (~200 KB/s over 4 connections) and an interruption every
/// few seconds, both abrupt (task dropped, no cleanup) and graceful (cancel). Durable progress
/// must grow after every interruption and the file must complete byte-exact. (The old engine
/// buffered whole segments in memory and saved nothing when interrupted more often than one
/// segment took.)
async fn interrupted_until_done(abrupt: bool) {
    let mock = Mock::start().await;
    let p = if abrupt {
        "/library/parts/700/1/file.mkv"
    } else {
        "/library/parts/701/1/file.mkv"
    };
    let data = mock.add(p, gen(3 * MIB as usize / 2, 700), "e700");
    let dir = tempfile::tempdir().unwrap();
    let rec = Arc::new(Rec::default());
    let cfg = TransferConfig {
        segment_size: 4 * MIB,
        ..seg_cfg(4)
    };
    let limiter = Arc::new(RateLimiter::new(200 * 1024));
    let mut last = 0u64;
    for round in 0.. {
        assert!(round < 20, "no completion after {round} interruptions");
        let j = job(&mock, p, dir.path(), Some(data.len() as u64), &rec);
        let cancel = CancellationToken::new();
        let t = {
            let (rec, cfg, limiter, cancel) =
                (rec.clone(), cfg.clone(), limiter.clone(), cancel.clone());
            tokio::spawn(
                async move { run_transfer(&http(), &j, &cfg, &limiter, &cancel, &*rec).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(2500)).await;
        if abrupt {
            t.abort();
            let _ = t.await;
        } else {
            cancel.cancel();
            match t.await.unwrap() {
                Err(TransferError::Cancelled) => {}
                Ok(_) => {}
                r => panic!("{r:?}"),
            }
        }
        if final_of(dir.path()).exists() {
            break;
        }
        let now = rec.durable_total();
        assert!(
            now > last,
            "round {round}: durable progress {now} did not grow from {last}"
        );
        last = now;
    }
    assert_same_file(&final_of(dir.path()), &data);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_progress_survives_abrupt_interruptions() {
    interrupted_until_done(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn download_seg_progress_survives_graceful_interruptions() {
    interrupted_until_done(false).await;
}

/// A graceful stop in the middle of segments keeps everything received (less than one chunk
/// may be in flight), and the resume continues each segment from where it stopped.
#[tokio::test(flavor = "multi_thread")]
async fn download_seg_graceful_stop_keeps_received_data() {
    let mock = Mock::start().await;
    let p = "/library/parts/702/1/file.mkv";
    let data = mock.add(p, gen(8 * MIB as usize, 702), "e702");
    let dir = tempfile::tempdir().unwrap();
    let rec = Rec::default();
    let cfg = TransferConfig {
        segment_size: 4 * MIB,
        sync_interval: Duration::from_secs(3600), // only the stop's checkpoint counts
        sync_bytes: 64 * MIB,
        ..seg_cfg(4)
    };
    let limiter = RateLimiter::new(200 * 1024);
    let cancel = CancellationToken::new();
    let j = job(&mock, p, dir.path(), Some(data.len() as u64), &rec);
    let stopper = {
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(3000)).await;
            c.cancel();
        })
    };
    let r = run_transfer(&http(), &j, &cfg, &limiter, &cancel, &rec).await;
    stopper.await.unwrap();
    assert_eq!(r, Err(TransferError::Cancelled));
    let received = rec.received.load(Ordering::Relaxed);
    let durable = rec.durable_total();
    assert!(received > 300 * 1024, "received {received}");
    // No segment (1 MiB+) finished, yet nothing received was lost.
    assert!(
        durable + 64 * 1024 >= received,
        "durable {durable} vs received {received}"
    );
    let ranges = lock(&rec.ranges).clone();
    assert!(ranges.len() >= 2, "{ranges:?}");
    let n1 = mock.log().len();
    let (_, errs) = run_until_done(
        &mock,
        p,
        dir.path(),
        Some(data.len() as u64),
        &rec,
        &seg_cfg(4),
    )
    .await;
    assert!(errs.is_empty(), "{errs:?}");
    for l in &mock.log()[n1..] {
        let s = l.1.unwrap_or(0);
        assert!(
            !ranges.iter().any(|&(a, b)| s >= a && s < b),
            "{s} in {ranges:?}"
        );
    }
    assert_same_file(&final_of(dir.path()), &data);
}

/// Raising the free-space reserve affects transfers that are already running.
#[tokio::test(flavor = "multi_thread")]
async fn download_running_transfer_follows_min_free_setting() {
    for n in [1, 4] {
        let mock = Mock::start().await;
        let p = "/library/parts/703/1/file.mkv";
        let data = mock.add(p, gen(4 * MIB as usize, 703), "e703");
        let dir = tempfile::tempdir().unwrap();
        transfer::set_test_free_space(dir.path(), Some(10 * MIB));
        let rec = Rec::default();
        let live = Arc::new(AtomicU64::new(MIB));
        let cfg = TransferConfig {
            min_free_bytes: MIB,
            min_free_live: Some(live.clone()),
            ..seg_cfg(n)
        };
        let limiter = RateLimiter::new(MIB);
        let raise = {
            let live = live.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                live.store(100 * MIB, Ordering::Relaxed);
            })
        };
        let r = run_transfer(
            &http(),
            &job(&mock, p, dir.path(), Some(data.len() as u64), &rec),
            &cfg,
            &limiter,
            &CancellationToken::new(),
            &rec,
        )
        .await;
        raise.await.unwrap();
        assert!(
            matches!(r, Err(TransferError::DiskFull(_))),
            "connections={n}: {r:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn download_manager_wifi_only_waits_for_unmetered_network() {
    use super::network::{NetworkState, WAITING_FOR_WIFI};
    let env = Env::new(2, 2048).await;
    let mut s = env.app.db.settings().unwrap();
    s.wifi_only = true;
    env.app.db.save_settings(&s).unwrap();
    let metered = NetworkState {
        known: true,
        connected: true,
        metered: true,
    };
    let wifi = NetworkState {
        metered: false,
        ..metered
    };
    let (it, data) = env.add_episode("srv", "701", "Metered", 1, 1, 6 * MIB as usize);
    DownloadManager::start(env.app.clone());
    let dm = &env.app.downloads;
    // On Wi-Fi it starts...
    dm.set_network(&env.app, wifi);
    let id = dm.enqueue(&env.app, &it.item_ref(), None).await.unwrap();
    env.wait_for("progress", 10, |a| {
        a.db.download(id).unwrap().unwrap().bytes_done >= MIB as i64
    })
    .await;
    // ...switching to mobile data stops the transfer and keeps it queued.
    assert!(dm.set_network(&env.app, metered));
    assert_eq!(dm.blocked_reason(&env.app), Some(WAITING_FOR_WIFI));
    env.wait_for("transfer stopped", 10, |a| {
        !a.downloads.active_ids().contains(&id)
    })
    .await;
    assert_eq!(env.state(id), DownloadState::Queued);
    let fin = naming::final_path(&env.dir.path().join("media"), &it);
    let part = naming::part_path(&fin);
    let len1 = std::fs::metadata(&part).unwrap().len();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(std::fs::metadata(&part).unwrap().len(), len1, "kept downloading on metered");
    assert_eq!(env.state(id), DownloadState::Queued);
    // Turning the setting off allows metered downloads again (scheduler re-reads settings).
    s.wifi_only = false;
    env.app.db.save_settings(&s).unwrap();
    assert_eq!(dm.blocked_reason(&env.app), None);
    dm.kick();
    env.wait_for("completed", 20, |a| all_completed(a, &[id])).await;
    assert_same_file(&fin, &data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_manager_hold_checkpoints_and_resumes() {
    use super::network::HELD_IN_BACKGROUND;
    let env = Env::new(2, 2048).await;
    let (it, data) = env.add_episode("srv", "711", "Held", 1, 1, 8 * MIB as usize);
    DownloadManager::start(env.app.clone());
    let dm = &env.app.downloads;
    let id = dm.enqueue(&env.app, &it.item_ref(), None).await.unwrap();
    env.wait_for("progress", 10, |a| {
        a.db.download(id).unwrap().unwrap().bytes_done >= MIB as i64
    })
    .await;
    // The background window ends: transfers stop gracefully and stay queued.
    dm.hold_and_checkpoint(Duration::from_secs(10)).await;
    assert!(dm.is_held());
    assert!(dm.active_ids().is_empty(), "transfer still running after the checkpoint");
    assert_eq!(env.state(id), DownloadState::Queued);
    assert_eq!(dm.blocked_reason(&env.app), Some(HELD_IN_BACKGROUND));
    let done = env.app.db.download(id).unwrap().unwrap().bytes_done;
    assert!(done > 0, "checkpoint kept no progress");
    let fin = naming::final_path(&env.dir.path().join("media"), &it);
    let part = naming::part_path(&fin);
    let len1 = std::fs::metadata(&part).unwrap().len();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(std::fs::metadata(&part).unwrap().len(), len1, "kept downloading while held");
    // Next window: resumes and completes byte-exactly.
    assert!(dm.set_held(false));
    assert!(!dm.set_held(false));
    assert_eq!(dm.blocked_reason(&env.app), None);
    env.wait_for("completed", 20, |a| all_completed(a, &[id])).await;
    assert_same_file(&fin, &data);
}
