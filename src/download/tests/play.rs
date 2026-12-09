//! Play while downloading: the transfer engine in playback order, live readers, the scheduler.
use super::*;
use crate::download::live::{LiveFile, ReadError};
use std::sync::atomic::AtomicBool;

/// `Rec` plus a live file (what `DbObserver` does for the range server).
struct PRec {
    rec: Rec,
    live: Arc<LiveFile>,
    sparse: AtomicBool,
}

impl PRec {
    fn new() -> PRec {
        let r = ItemRef {
            server_id: "s".into(),
            rating_key: "1".into(),
        };
        PRec {
            rec: Rec::default(),
            live: LiveFile::new(r, None, None, Ranges::new(), false),
            sparse: AtomicBool::new(false),
        }
    }
}

impl Observer for PRec {
    fn validators(&self, e: Option<&str>, l: Option<&str>) {
        self.rec.validators(e, l)
    }
    fn progress(&self, d: u64, r: u64, t: u64, s: u64) {
        self.rec.progress(d, r, t, s)
    }
    fn started(&self, o: u64, t: u64) {
        self.rec.started(o, t)
    }
    fn checkpoint_ranges(&self, d: u64, t: u64, extra: &[(u64, u64)]) {
        self.rec.checkpoint_ranges(d, t, extra)
    }
    fn checkpoint(&self, d: u64, t: u64) {
        self.rec.checkpoint(d, t)
    }
    fn restarted(&self, r: &str) {
        // Like DbObserver: the durable sparse flag goes with the old content.
        self.sparse.store(false, Ordering::SeqCst);
        self.rec.restarted(r)
    }
    fn live(&self) -> Option<Arc<LiveFile>> {
        Some(self.live.clone())
    }
    fn mark_sparse(&self) {
        self.sparse.store(true, Ordering::SeqCst);
    }
}

fn play_job(mock: &Mock, path: &str, dir: &Path, size: u64, p: &PRec) -> TransferJob {
    let mut j = job(mock, path, dir, Some(size), &p.rec);
    j.sparse = p.sparse.load(Ordering::SeqCst);
    j
}

/// Read `[pos, pos + n)` through a live reader (waits for missing bytes).
async fn read_live(f: &Arc<LiveFile>, pos: u64, n: u64) -> Result<Vec<u8>, ReadError> {
    let cancel = CancellationToken::new();
    let mut rd = f.reader(pos);
    let mut out = Vec::new();
    let mut at = pos;
    while at < pos + n {
        let b = rd.read(at, (pos + n - at) as usize, &cancel).await?;
        if b.is_empty() {
            break;
        }
        at += b.len() as u64;
        out.extend_from_slice(&b);
    }
    Ok(out)
}

fn spawn_transfer(
    mock: &Mock,
    path: &str,
    dir: &Path,
    size: u64,
    p: Arc<PRec>,
    cfg: TransferConfig,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<Result<u64, TransferError>> {
    let job = play_job(mock, path, dir, size, &p);
    tokio::spawn(async move {
        let lim = RateLimiter::default();
        run_transfer(&http(), &job, &cfg, &lim, &cancel, &*p).await
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn download_play_seek_moves_download_to_playhead() {
    let mock = Mock::start().await;
    let p = "/library/parts/50/1/file.mkv";
    let size = 24 * MIB;
    let data = mock.add(p, gen(size as usize, 50), "e50");
    // ~2.5 MB/s per connection.
    mock.st.chunk_delay_ms.store(25, Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let pr = Arc::new(PRec::new());
    pr.live.set_watched(true);
    let h = spawn_transfer(&mock, p, dir.path(), size, pr.clone(), seg_cfg(2), CancellationToken::new());
    // The player opens the file: the head arrives first.
    let t = Instant::now();
    let head = read_live(&pr.live, 0, 64 * 1024).await.unwrap();
    assert_eq!(head[..], data[..64 * 1024]);
    assert!(t.elapsed() < Duration::from_secs(3), "head took {:?}", t.elapsed());
    // Seek far ahead into data nobody fetched yet: the connections move there.
    let target = 18 * MIB + 12345;
    assert!(!pr.live.written().contains(target));
    let t = Instant::now();
    let got = read_live(&pr.live, target, 256 * 1024).await.unwrap();
    let took = t.elapsed();
    assert_eq!(got[..], data[target as usize..target as usize + 256 * 1024]);
    // Sequentially, 18 MiB at ~5 MB/s would take ~3.7 s.
    assert!(took < Duration::from_millis(2000), "seek target arrived after {took:?}");
    assert!(pr.sparse.load(Ordering::SeqCst), "out-of-order writes must mark the job sparse");
    // Everything still completes, byte-exact.
    mock.st.chunk_delay_ms.store(0, Ordering::Relaxed);
    let res = h.await.unwrap();
    assert_eq!(res, Ok(size));
    assert_same_file(&dir.path().join("out").join("Show - S01E01 - Pilot.mkv"), &data);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_play_fetches_head_and_tail_before_the_middle() {
    let mock = Mock::start().await;
    let p = "/library/parts/56/1/file.mkv";
    let size = 40 * MIB;
    let data = mock.add(p, gen(size as usize, 56), "e56");
    mock.st.chunk_delay_ms.store(2, Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let pr = Arc::new(PRec::new());
    pr.live.set_watched(true);
    let h = spawn_transfer(&mock, p, dir.path(), size, pr.clone(), seg_cfg(2), CancellationToken::new());
    assert_eq!(h.await.unwrap(), Ok(size));
    assert_same_file(&dir.path().join("out").join("Show - S01E01 - Pilot.mkv"), &data);
    // Container indexes (MKV Cues, MP4 moov at the end) arrive before the middle of the file.
    let tail_start = size - live::tail_bytes(size);
    let log = mock.log();
    let first_tail = log.iter().position(|l| l.1.is_some_and(|s| s >= tail_start));
    let first_middle = log
        .iter()
        .position(|l| l.1.is_some_and(|s| s >= size / 2 && s < tail_start));
    assert!(
        first_tail.is_some() && first_tail < first_middle,
        "tail {first_tail:?} middle {first_middle:?}: {log:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn download_play_readers_never_see_holes_multi_connection() {
    let mock = Mock::start().await;
    let p = "/library/parts/51/1/file.mkv";
    let size = 12 * MIB + 777;
    let data = mock.add(p, gen(size as usize, 51), "e51");
    mock.st.chunk_delay_ms.store(5, Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let pr = Arc::new(PRec::new());
    pr.live.set_watched(true);
    let h = spawn_transfer(&mock, p, dir.path(), size, pr.clone(), seg_cfg(4), CancellationToken::new());
    // Readers jump around (seeks) while the file is being filled out of order. Every byte they
    // get must be the real data: a sparse hole reads as zeros on disk and must never leak.
    let mut x = 12345u64;
    for i in 0..24 {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let pos = (x >> 11) % size;
        let n = (64 * 1024).min(size - pos);
        let got = read_live(&pr.live, pos, n).await.unwrap();
        assert_eq!(got.len() as u64, n, "read {i} at {pos}");
        assert!(
            got[..] == data[pos as usize..(pos + n) as usize],
            "read {i} at {pos}: wrong bytes"
        );
    }
    assert_eq!(h.await.unwrap(), Ok(size));
    let fin = dir.path().join("out").join("Show - S01E01 - Pilot.mkv");
    assert_same_file(&fin, &data);
    // Once complete, the live file points at the final path.
    assert!(pr.live.is_complete());
    assert_eq!(pr.live.path().as_deref(), Some(fin.as_path()));
}

#[tokio::test(flavor = "multi_thread")]
async fn download_play_stream_survives_rename_on_completion() {
    let mock = Mock::start().await;
    let p = "/library/parts/52/1/file.mkv";
    let size = 6 * MIB;
    let data = mock.add(p, gen(size as usize, 52), "e52");
    mock.st.chunk_delay_ms.store(10, Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let pr = Arc::new(PRec::new());
    pr.live.set_watched(true);
    let h = spawn_transfer(&mock, p, dir.path(), size, pr.clone(), seg_cfg(2), CancellationToken::new());
    // A reader opens the .part early and keeps reading slowly across the final rename.
    let cancel = CancellationToken::new();
    let mut rd = pr.live.reader(0);
    let first = rd.read(0, 1024, &cancel).await.unwrap();
    assert_eq!(first[..], data[..first.len()]);
    let mut pos = first.len() as u64;
    let mut out = first.to_vec();
    let mut renamed_while_open = false;
    while pos < size {
        if pr.live.is_complete() {
            renamed_while_open = true;
        }
        let b = rd.read(pos, 64 * 1024, &cancel).await.unwrap();
        assert!(!b.is_empty());
        pos += b.len() as u64;
        out.extend_from_slice(&b);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(h.await.unwrap(), Ok(size));
    assert!(renamed_while_open, "the download finished before the reader got far");
    assert!(out == *data);
    // New readers open the final file.
    let fin = dir.path().join("out").join("Show - S01E01 - Pilot.mkv");
    assert!(!naming::part_path(&fin).exists());
    assert_eq!(read_live(&pr.live, size - 10, 10).await.unwrap()[..], data[size as usize - 10..]);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_play_changed_file_ends_readers() {
    let mock = Mock::start().await;
    let p = "/library/parts/53/1/file.mkv";
    let size = 8 * MIB;
    mock.add(p, gen(size as usize, 53), "old");
    mock.st.chunk_delay_ms.store(10, Ordering::Relaxed);
    let new = gen(size as usize, 530);
    // The file is replaced on the server after a few requests.
    *lock(&mock.st.swap_after) = Some((4, p.to_string(), new.clone(), "new".into()));
    let dir = tempfile::tempdir().unwrap();
    let pr = Arc::new(PRec::new());
    pr.live.set_watched(true);
    let h = spawn_transfer(&mock, p, dir.path(), size, pr.clone(), seg_cfg(2), CancellationToken::new());
    // A reader that waits for bytes far ahead learns that the file changed.
    let v0 = {
        // Wait until the transfer has begun.
        let t = Instant::now();
        while pr.live.total().is_none() && t.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pr.live.version()
    };
    let mut rd = pr.live.reader(size / 2);
    let cancel = CancellationToken::new();
    let mut changed = false;
    let mut pos = size / 2;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(20) {
        match rd.read(pos, 64 * 1024, &cancel).await {
            Ok(b) if b.is_empty() => break,
            Ok(b) => pos += b.len() as u64,
            Err(ReadError::Changed) => {
                changed = true;
                break;
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert!(changed, "reader did not learn about the change");
    assert!(pr.live.version() > v0);
    assert_eq!(h.await.unwrap(), Ok(size));
    assert!(pr.rec.restarts.load(Ordering::Relaxed) >= 1);
    // The new content was again written out of order (head/tail first): that must have been
    // durably marked after the restart, or a kill would make the next run trust holes.
    assert!(pr.sparse.load(Ordering::SeqCst), "sparse not re-marked after the restart");
    assert_same_file(&dir.path().join("out").join("Show - S01E01 - Pilot.mkv"), &new);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_play_kill_mid_play_resumes_byte_exact() {
    let mock = Mock::start().await;
    let p = "/library/parts/54/1/file.mkv";
    let size = 16 * MIB + 4321;
    let data = mock.add(p, gen(size as usize, 54), "e54");
    mock.st.chunk_delay_ms.store(8, Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let pr = Arc::new(PRec::new());
    pr.live.set_watched(true);
    let h = spawn_transfer(&mock, p, dir.path(), size, pr.clone(), seg_cfg(3), CancellationToken::new());
    // Play from 0, then seek to 70%: data is written far beyond the prefix (sparse file).
    read_live(&pr.live, 0, 256 * 1024).await.unwrap();
    let target = size * 7 / 10;
    read_live(&pr.live, target, 512 * 1024).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    // Kill: the task is dropped mid-flight, no graceful flush or final checkpoint.
    h.abort();
    let _ = h.await;
    assert!(pr.sparse.load(Ordering::SeqCst));
    let part = naming::part_path(&dir.path().join("out").join("Show - S01E01 - Pilot.mkv"));
    let part_len = std::fs::metadata(&part).unwrap().len();
    // The .part extends far past the durable prefix: its length must not be trusted.
    assert!(part_len > pr.rec.durable.load(Ordering::Relaxed) + 4 * MIB, "part {part_len}");
    // Restart (a fresh process): only the durable state carries over, playback resumes at the
    // seek position, and the finished file is byte-exact.
    mock.st.chunk_delay_ms.store(0, Ordering::Relaxed);
    let pr2 = Arc::new(PRec::new());
    pr2.sparse.store(true, Ordering::SeqCst);
    *lock(&pr2.rec.etag) = lock(&pr.rec.etag).clone();
    *lock(&pr2.rec.lm) = lock(&pr.rec.lm).clone();
    pr2.rec.durable.store(pr.rec.durable.load(Ordering::Relaxed), Ordering::Relaxed);
    *lock(&pr2.rec.ranges) = lock(&pr.rec.ranges).clone();
    pr2.live.set_watched(true);
    pr2.live.set_focus(target);
    let h2 = spawn_transfer(&mock, p, dir.path(), size, pr2.clone(), seg_cfg(3), CancellationToken::new());
    let got = read_live(&pr2.live, target, 1024 * 1024).await.unwrap();
    assert!(got[..] == data[target as usize..target as usize + 1024 * 1024]);
    assert_eq!(h2.await.unwrap(), Ok(size));
    assert_same_file(&dir.path().join("out").join("Show - S01E01 - Pilot.mkv"), &data);
}

#[tokio::test(flavor = "multi_thread")]
async fn download_play_without_player_keeps_normal_order() {
    // Not watched: the engine stays within the read-ahead window (no sparse writes).
    let mock = Mock::start().await;
    let p = "/library/parts/55/1/file.mkv";
    let size = 6 * MIB;
    let data = mock.add(p, gen(size as usize, 55), "e55");
    let dir = tempfile::tempdir().unwrap();
    let pr = Arc::new(PRec::new());
    let h = spawn_transfer(&mock, p, dir.path(), size, pr.clone(), seg_cfg(3), CancellationToken::new());
    assert_eq!(h.await.unwrap(), Ok(size));
    assert!(!pr.sparse.load(Ordering::SeqCst));
    assert_same_file(&dir.path().join("out").join("Show - S01E01 - Pilot.mkv"), &data);
}

// ------------------------------------------------------------------ scheduler

#[tokio::test(flavor = "multi_thread")]
async fn download_play_runs_first_and_alone_then_queue_continues() {
    let env = Env::new(2, 0).await;
    env.mock.st.chunk_delay_ms.store(100, Ordering::Relaxed);
    let (a, da) = env.add_episode("srv", "601", "Show P", 1, 1, 8 * MIB as usize);
    let (b, db) = env.add_episode("srv", "701", "Show Q", 1, 1, 8 * MIB as usize);
    let (c, dc) = env.add_episode("srv", "801", "Show R", 1, 1, 3 * MIB as usize);
    let dm = &env.app.downloads;
    let ia = dm.enqueue(&env.app, &a.item_ref(), None).await.unwrap();
    let ib = dm.enqueue(&env.app, &b.item_ref(), None).await.unwrap();
    let ic = dm.enqueue(&env.app, &c.item_ref(), None).await.unwrap();
    DownloadManager::start(env.app.clone());
    env.wait_for("a and b running", 10, |app| {
        [ia, ib].iter().all(|id| app.db.download(*id).unwrap().unwrap().state == DownloadState::Downloading)
    })
    .await;
    assert_eq!(env.state(ic), DownloadState::Queued);
    // Play the last one: it starts at once and the others step aside.
    dm.watch(&env.app, &c.item_ref(), 1, true);
    env.wait_for("c running alone", 10, |app| {
        let st = |id| app.db.download(id).unwrap().unwrap().state;
        st(ic) == DownloadState::Downloading
            && st(ia) != DownloadState::Downloading
            && st(ib) != DownloadState::Downloading
    })
    .await;
    // While it plays, nothing else starts.
    env.wait_for("c completed", 30, |app| all_completed(app, &[ic])).await;
    assert_ne!(env.state(ia), DownloadState::Completed);
    // Stopped playing: the queue continues and every file is complete and byte-exact.
    dm.watch(&env.app, &c.item_ref(), 1, false);
    env.mock.st.chunk_delay_ms.store(0, Ordering::Relaxed);
    env.wait_for("all completed", 30, |app| all_completed(app, &[ia, ib, ic])).await;
    for (it, d) in [(&a, &da), (&b, &db), (&c, &dc)] {
        let p = env.app.db.item(&it.item_ref()).unwrap().unwrap().local_path.unwrap();
        assert_same_file(Path::new(&p), d);
    }
    let _ = &env.dir;
}

#[tokio::test(flavor = "multi_thread")]
async fn download_play_wifi_only_needs_consent_for_mobile_data() {
    let env = Env::new(2, 0).await;
    let mut s = env.app.settings();
    s.wifi_only = true;
    env.app.db.save_settings(&s).unwrap();
    let dm = &env.app.downloads;
    dm.set_network(
        &env.app,
        network::NetworkState {
            known: true,
            connected: true,
            metered: true,
        },
    );
    let (a, _) = env.add_episode("srv", "611", "Show W", 1, 1, MIB as usize);
    let (c, dc) = env.add_episode("srv", "811", "Show X", 1, 1, MIB as usize);
    let ia = dm.enqueue(&env.app, &a.item_ref(), None).await.unwrap();
    let ic = dm.enqueue(&env.app, &c.item_ref(), None).await.unwrap();
    DownloadManager::start(env.app.clone());
    dm.watch(&env.app, &c.item_ref(), 1, true);
    assert!(dm.needs_metered_question(&env.app, &c.item_ref()));
    // No answer / "no": nothing runs on mobile data.
    dm.set_metered_answer(&c.item_ref(), false);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(env.state(ic), DownloadState::Queued);
    assert_eq!(env.state(ia), DownloadState::Queued);
    assert!(!dm.needs_metered_question(&env.app, &c.item_ref()), "asked once");
    // "Yes": only the played file downloads.
    dm.set_metered_answer(&c.item_ref(), true);
    env.wait_for("c completed", 20, |app| all_completed(app, &[ic])).await;
    let p = env.app.db.item(&c.item_ref()).unwrap().unwrap().local_path.unwrap();
    assert_same_file(Path::new(&p), &dc);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(env.state(ia), DownloadState::Queued, "other downloads still wait for Wi-Fi");
}

#[tokio::test(flavor = "multi_thread")]
async fn download_play_live_file_from_durable_state_after_restart() {
    // After a restart, a partially downloaded file can be played from what is durable.
    let env = Env::new(1, 0).await;
    let (a, da) = env.add_episode("srv", "621", "Show D", 1, 1, 4 * MIB as usize);
    let dm = &env.app.downloads;
    let ia = dm.enqueue(&env.app, &a.item_ref(), None).await.unwrap();
    // Simulate an earlier run: 1 MiB prefix + a range near the end, durable and recorded.
    let fin = dm.reserve_path(&env.app, &a.item_ref()).unwrap();
    let part = naming::part_path(&fin);
    std::fs::create_dir_all(part.parent().unwrap()).unwrap();
    let mut buf = vec![0u8; 4 * MIB as usize];
    buf[..MIB as usize].copy_from_slice(&da[..MIB as usize]);
    buf[3 * MIB as usize..].copy_from_slice(&da[3 * MIB as usize..]);
    std::fs::write(&part, &buf).unwrap();
    env.app
        .db
        .set_download_validators(ia, Some("\"etag-621\""), None)
        .unwrap();
    env.app
        .db
        .set_download_progress(ia, MIB as i64, Some(4 * MIB as i64))
        .unwrap();
    let rec = RecordedRanges {
        etag: Some("\"etag-621\"".into()),
        last_modified: None,
        total: 4 * MIB,
        ranges: vec![(3 * MIB, 4 * MIB)],
    };
    env.app
        .db
        .kv_set(&ranges_key(&a.item_ref()), &serde_json::to_string(&rec).unwrap())
        .unwrap();
    let f = dm.live_file(&env.app, &a.item_ref()).unwrap().unwrap();
    assert!(f.written().covers(0, MIB) && f.written().covers(3 * MIB, 4 * MIB));
    assert!(!f.written().contains(2 * MIB), "the zeros in between are not data");
    assert_eq!(read_live(&f, MIB - 10, 10).await.unwrap()[..], da[MIB as usize - 10..MIB as usize]);
    assert_eq!(read_live(&f, 4 * MIB - 5, 5).await.unwrap()[..], da[4 * MIB as usize - 5..]);
    let _ = &env.dir;
}

#[test]
fn ahead_counts_what_the_player_already_read() {
    use crate::download::{ahead_of, Ranges};
    let w = Ranges::from_slice(&[(0, 100), (200, 300)]);
    // Playhead estimate at 195 (just inside a hole), the player reads at 250: 195..300 counts.
    assert_eq!(ahead_of(&w, 195, Some(250)), 105);
    // Right after a seek: playhead still at 50, reader at the target 250. The bytes between
    // are mostly missing, so only what follows the playhead counts.
    assert_eq!(ahead_of(&w, 50, Some(250)), 50);
    // Without a reader: from the playhead only.
    assert_eq!(ahead_of(&w, 50, None), 50);
    assert_eq!(ahead_of(&w, 150, None), 0);
    // A reader behind the playhead estimate (VBR): what is ahead of the reader.
    assert_eq!(ahead_of(&w, 260, Some(210)), 90);
}
