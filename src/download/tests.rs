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
    let fault = lock(&st.faults).pop_front();
    let (mut drop_after, mut stall_after, mut ignore_range) = (None, None, false);
    match fault {
        Some(Fault::Status(s)) => return reply(s),
        Some(Fault::DropAfter(n)) => drop_after = Some(n),
        Some(Fault::StallAfter(n)) => stall_after = Some(n),
        Some(Fault::IgnoreRange) => ignore_range = true,
        None => {}
    }
    let len = data.len() as u64;
    let start = if ignore_range {
        0
    } else {
        range_start.unwrap_or(0)
    };
    if range_start.is_some() && !ignore_range && start >= len {
        return reply(416);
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
}

impl Observer for Rec {
    fn validators(&self, etag: Option<&str>, lm: Option<&str>) {
        *lock(&self.etag) = etag.map(String::from);
        *lock(&self.lm) = lm.map(String::from);
    }
    fn progress(&self, _d: u64, _t: u64, _s: u64) {
        self.progress_calls.fetch_add(1, Ordering::Relaxed);
    }
    fn checkpoint(&self, durable: u64, _t: u64) {
        self.durable.store(durable, Ordering::Relaxed);
        if let Some((at, tok)) = &*lock(&self.cancel_at) {
            if durable >= *at {
                tok.cancel();
            }
        }
    }
    fn restarted(&self, _r: &str) {
        self.restarts.fetch_add(1, Ordering::Relaxed);
        self.durable.store(0, Ordering::Relaxed);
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
    assert_eq!(min_start_after(&env.mock, requests_before), len1);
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
    let (gone, _) = env.add_episode("srv", "702", "Rescan", 1, 2, 1000);
    env.mock.remove(gone.part_key.as_deref().unwrap());
    let id2 = dm.enqueue(&env.app, &gone.item_ref(), None).await.unwrap();
    env.wait_for("failed", 10, |a| {
        a.db.download(id2).unwrap().unwrap().state == DownloadState::Failed
    })
    .await;
    let err = env.app.db.download(id2).unwrap().unwrap().error.unwrap();
    assert!(
        err.contains("no longer available")
            && err.contains("404")
            && err.contains("missing on the server's disk")
            && err.contains("702.mp4")
            && err.contains("ask the server owner"),
        "{err}"
    );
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
    let fb = naming::final_path(&media, &b);
    std::fs::create_dir_all(fb.parent().unwrap()).unwrap();
    std::fs::write(&fb, b"12345").unwrap();
    let ib = env.app.db.enqueue_download(&b.item_ref(), 2, None).unwrap();
    // 3) Queued with a wrong-size file at the final path -> untouched.
    let c = episode("srv", "3", "R", 1, 3, "/library/parts/3/1/file.mkv", 50);
    env.app.db.upsert_item(&c).unwrap();
    std::fs::write(naming::final_path(&media, &c), b"123").unwrap();
    let ic = env.app.db.enqueue_download(&c.item_ref(), 3, None).unwrap();

    assert_eq!(reconcile(&env.app).unwrap(), 2);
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
    let done = |id: i64| env.app.db.download(id).unwrap().unwrap().completed_at.unwrap();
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
    assert_eq!(log.len(), 40, "one request per 512 KiB segment");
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
    assert_eq!(rec.durable.load(Ordering::Relaxed), part_len);
    // The .part is a clean prefix of the file (written strictly in order).
    let got = std::fs::read(&part).unwrap();
    assert!(got[..] == data[..part_len as usize]);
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
    assert_eq!(min_start_after(&mock, n1), part_len);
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
    let (e2, d2) = env.add_episode("srv", "62", "Routed", 1, 2, 12 * MIB as usize);
    fast.add(e2.part_key.as_deref().unwrap(), (*d2).clone(), "etag-62");
    let i2 = env
        .app
        .downloads
        .enqueue(&env.app, &e2.item_ref(), None)
        .await
        .unwrap();
    env.wait_for("e2 progress", 10, |a| {
        a.db.download(i2).unwrap().unwrap().bytes_done > 0
    })
    .await;
    fast.st.chunk_delay_ms.store(150, Ordering::Relaxed);
    env.mock.st.chunk_delay_ms.store(0, Ordering::Relaxed);
    env.wait_for("e2", 30, |a| all_completed(a, &[i2])).await;
    assert_eq!(env.app.downloads.route_for("srv").unwrap().0, env.mock.base);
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
