//! Live view of a file that is being downloaded, shared by the transfer engine, the playback
//! range server (`web::media`) and the scheduler ("play while downloading").
//!
//! - The engine publishes every byte range it has written to the `.part` file
//!   ([`LiveFile::wrote`]), not only the fsync'ed ones: the range server may serve anything
//!   that is in the file, but never a byte that was not written (sparse holes read as zeros).
//! - Readers ([`LiveReader`]) block on missing bytes until they arrive. Their positions are the
//!   engine's playback hints: the download fetches the region the player is waiting for first.
//! - When the file is complete and renamed, readers keep their open handle (the rename keeps
//!   the file; on Windows our handles allow it) and new readers open the final path.
//! - A changed file on the server (restart from 0) ends every open reader with
//!   [`ReadError::Changed`].
use super::ranges::Ranges;
use crate::model::ItemRef;
use bytes::Bytes;
use rand::RngCore;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{watch, Notify};
use tokio_util::sync::CancellationToken;

/// Bytes at the start of the file fetched early while playing (headers, MP4 moov at the front).
pub const HEAD_BYTES: u64 = 4 << 20;

/// Bytes at the end of the file fetched early while playing: MKV Cues and an MP4 `moov` at
/// the end are read by players on open and on every seek.
pub fn tail_bytes(total: u64) -> u64 {
    (total / 100).clamp(1 << 20, 16 << 20).min(total)
}

/// Which transfer engine is writing the file right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Engine {
    #[default]
    Idle,
    /// Single stream: writes in order only, can't follow the player.
    Single,
    /// Segmented: follows playback hints.
    Segmented,
}

#[derive(Debug, Clone, Copy)]
struct ReaderPos {
    pos: u64,
    waiting: bool,
}

#[derive(Debug, Default)]
struct State {
    total: Option<u64>,
    /// Bytes present in the file at `path` (written, not necessarily fsync'ed).
    written: Ranges,
    path: Option<PathBuf>,
    complete: bool,
    /// Bumped when the file starts over (contents changed): open readers fail.
    version: u64,
    /// Bumped whenever `written` loses bytes: readers re-check what they just read.
    epoch: u64,
    invalid: Option<String>,
    readers: BTreeMap<u64, ReaderPos>,
    next_reader: u64,
    /// Where the player reads (byte offset): the engine fetches from here first.
    focus: Option<u64>,
    /// Bumped when a reader jumps to (or waits at) a missing position: the engine may move
    /// connections there at once.
    seek_seq: u64,
    seek_target: Option<u64>,
    /// Playback of this item is active (download for playback, see `DownloadManager::watch`).
    watched: bool,
    engine: Engine,
    speed_bps: u64,
}

/// Playback hints for the engine.
///
/// Only the newest reader counts: a player reads through one connection at a time and opens a
/// new one on a seek. An older request may linger for a while (a client that went away is
/// only noticed on the next write) and must not pull the download back to where it was.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub watched: bool,
    /// Byte the player needs next (the newest reader's position, else the explicit focus).
    pub focus: Option<u64>,
    pub seek_seq: u64,
    /// The newest reader's position if it waits for missing bytes.
    pub waiting: Vec<u64>,
}

pub struct LiveFile {
    pub r: ItemRef,
    st: Mutex<State>,
    /// Change counter: readers wait on it for new data / state changes.
    tx: watch::Sender<u64>,
    /// The playback focus moved (seek, reader waiting): wakes the engine's workers.
    focus_changed: Notify,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl std::fmt::Debug for LiveFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveFile").field("r", &self.r).finish()
    }
}

impl LiveFile {
    pub fn new(
        r: ItemRef,
        total: Option<u64>,
        path: Option<PathBuf>,
        written: Ranges,
        complete: bool,
    ) -> Arc<LiveFile> {
        let (tx, _) = watch::channel(0);
        Arc::new(LiveFile {
            r,
            st: Mutex::new(State {
                total,
                written,
                path,
                complete,
                ..Default::default()
            }),
            tx,
            focus_changed: Notify::new(),
        })
    }

    fn bump(&self) {
        self.tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }

    pub fn total(&self) -> Option<u64> {
        lock(&self.st).total
    }

    pub fn path(&self) -> Option<PathBuf> {
        lock(&self.st).path.clone()
    }

    pub fn is_complete(&self) -> bool {
        lock(&self.st).complete
    }

    pub fn written(&self) -> Ranges {
        lock(&self.st).written.clone()
    }

    pub fn version(&self) -> u64 {
        lock(&self.st).version
    }

    pub fn engine(&self) -> Engine {
        lock(&self.st).engine
    }

    pub fn invalid(&self) -> Option<String> {
        lock(&self.st).invalid.clone()
    }

    pub fn speed(&self) -> u64 {
        lock(&self.st).speed_bps
    }

    pub fn readers(&self) -> usize {
        lock(&self.st).readers.len()
    }

    // ------------------------------------------------------------ engine side

    /// A transfer session starts writing `path` and trusts exactly `trusted`. Call before the
    /// file is truncated to what is trusted: readers that relied on more re-check.
    pub fn begin(&self, engine: Engine, total: u64, path: &Path, trusted: &Ranges) {
        let mut st = lock(&self.st);
        if !st.written.is_subset_of(trusted) {
            st.epoch += 1;
        }
        st.written = trusted.clone();
        st.total = Some(total);
        st.path = Some(path.to_path_buf());
        st.complete = false;
        st.engine = engine;
        st.invalid = None;
        drop(st);
        self.bump();
    }

    /// `[a, b)` was written to the file.
    pub fn wrote(&self, a: u64, b: u64) {
        lock(&self.st).written.insert(a, b);
        self.bump();
    }

    /// The file was cut down to `keep` (e.g. falling back to a single stream).
    pub fn shrink_to(&self, keep: &Ranges) {
        let mut st = lock(&self.st);
        if !st.written.is_subset_of(keep) {
            st.epoch += 1;
        }
        st.written = keep.clone();
        drop(st);
        self.bump();
    }

    /// The download starts over from 0 (the file changed on the server). Open readers fail.
    pub fn restarted(&self) {
        let mut st = lock(&self.st);
        st.version += 1;
        st.epoch += 1;
        st.written = Ranges::default();
        st.complete = false;
        drop(st);
        self.bump();
    }

    /// The file is complete and now lives at `final_path`.
    pub fn finalized(&self, final_path: &Path) {
        let mut st = lock(&self.st);
        st.path = Some(final_path.to_path_buf());
        st.complete = true;
        if let Some(t) = st.total {
            st.written = Ranges::from_slice(&[(0, t)]);
        }
        st.engine = Engine::Idle;
        drop(st);
        self.bump();
    }

    /// The transfer session ended (the file stays as it is).
    pub fn ended(&self) {
        let mut st = lock(&self.st);
        st.engine = Engine::Idle;
        st.speed_bps = 0;
        drop(st);
        self.bump();
    }

    pub fn set_path(&self, p: &Path) {
        lock(&self.st).path = Some(p.to_path_buf());
        self.bump();
    }

    pub fn set_speed(&self, bps: u64) {
        lock(&self.st).speed_bps = bps;
    }

    /// The file is gone (download removed): readers fail with `why`.
    pub fn invalidate(&self, why: &str) {
        lock(&self.st).invalid = Some(why.to_string());
        self.bump();
    }

    pub fn plan(&self) -> Plan {
        let st = lock(&self.st);
        let newest = st.readers.values().next_back();
        Plan {
            watched: st.watched || !st.readers.is_empty(),
            focus: newest.map(|r| r.pos).or(st.focus),
            seek_seq: st.seek_seq,
            waiting: newest.filter(|r| r.waiting).map(|r| r.pos).into_iter().collect(),
        }
    }

    /// Resolves when the playback focus moved (or after `max`).
    pub async fn focus_changed(&self, max: Duration) {
        let _ = tokio::time::timeout(max, self.focus_changed.notified()).await;
    }

    // ------------------------------------------------------------ playback side

    pub fn set_watched(&self, on: bool) {
        lock(&self.st).watched = on;
        self.focus_changed.notify_waiters();
        self.bump();
    }

    pub fn is_watched(&self) -> bool {
        let st = lock(&self.st);
        st.watched || !st.readers.is_empty()
    }

    /// Set the focus explicitly (e.g. the resume position before the player opens the file).
    pub fn set_focus(&self, pos: u64) {
        let mut st = lock(&self.st);
        st.focus = Some(pos);
        drop(st);
        self.focus_changed.notify_waiters();
    }

    pub fn focus(&self) -> Option<u64> {
        lock(&self.st).focus
    }

    /// Where the player reads now (its newest connection), else the last focus.
    pub fn read_pos(&self) -> Option<u64> {
        let st = lock(&self.st);
        st.readers.values().next_back().map(|r| r.pos).or(st.focus)
    }

    fn seek_to(st: &mut State, pos: u64) -> bool {
        st.focus = Some(pos);
        if st.written.contains(pos) || st.seek_target == Some(pos) {
            return false;
        }
        st.seek_target = Some(pos);
        st.seek_seq += 1;
        true
    }

    fn reader_add(&self, pos: u64) -> u64 {
        let mut st = lock(&self.st);
        st.next_reader += 1;
        let id = st.next_reader;
        st.readers.insert(id, ReaderPos { pos, waiting: false });
        let seek = Self::seek_to(&mut st, pos);
        drop(st);
        if seek {
            self.focus_changed.notify_waiters();
        }
        id
    }

    fn reader_at(&self, id: u64, pos: u64, waiting: bool) {
        let mut st = lock(&self.st);
        let newest = st.readers.keys().next_back().copied() == Some(id);
        let was_waiting = match st.readers.get_mut(&id) {
            Some(r) => {
                let w = r.waiting;
                r.pos = pos;
                r.waiting = waiting;
                w
            }
            None => return,
        };
        let mut notify = false;
        if newest {
            if waiting && !was_waiting {
                // Blocked at a gap: that is where the next bytes must come from.
                notify = Self::seek_to(&mut st, pos);
            } else {
                st.focus = Some(pos);
            }
        }
        drop(st);
        if notify {
            self.focus_changed.notify_waiters();
        }
    }

    fn reader_remove(&self, id: u64) {
        lock(&self.st).readers.remove(&id);
    }

    /// A reader for the range server. Dropping it unregisters its position.
    pub fn reader(self: &Arc<Self>, pos: u64) -> LiveReader {
        let version = self.version();
        let id = self.reader_add(pos);
        LiveReader {
            rx: self.subscribe(),
            file: self.clone(),
            id,
            version,
            handle: None,
        }
    }
}

/// Why a read can't continue.
#[derive(Debug)]
pub enum ReadError {
    /// The file changed on the server and is downloaded again from the start.
    Changed,
    /// The download was removed / the file is gone.
    Gone(String),
    Io(std::io::Error),
    /// Shutting down / the request was cancelled.
    Cancelled,
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Changed => write!(f, "the file changed on the server"),
            ReadError::Gone(w) => write!(f, "{w}"),
            ReadError::Io(e) => write!(f, "{e}"),
            ReadError::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for ReadError {}

/// Sequential reader over a [`LiveFile`] that waits for missing bytes.
pub struct LiveReader {
    file: Arc<LiveFile>,
    id: u64,
    version: u64,
    rx: watch::Receiver<u64>,
    handle: Option<Arc<std::fs::File>>,
}

impl Drop for LiveReader {
    fn drop(&mut self) {
        self.file.reader_remove(self.id);
    }
}

impl LiveReader {
    /// Up to `max` bytes at `pos`, waiting (without a time limit) until at least the byte at
    /// `pos` is present. An empty result means `pos` is at/after the end of the file.
    pub async fn read(
        &mut self,
        pos: u64,
        max: usize,
        cancel: &CancellationToken,
    ) -> Result<Bytes, ReadError> {
        loop {
            if cancel.is_cancelled() {
                return Err(ReadError::Cancelled);
            }
            let snap = {
                let st = lock(&self.file.st);
                if let Some(w) = &st.invalid {
                    return Err(ReadError::Gone(w.clone()));
                }
                if st.version != self.version {
                    return Err(ReadError::Changed);
                }
                if st.total.is_some_and(|t| pos >= t) {
                    return Ok(Bytes::new());
                }
                st.written
                    .run_end(pos)
                    .map(|end| (end, st.path.clone(), st.epoch))
            };
            let Some((end, path, epoch)) = snap else {
                self.file.reader_at(self.id, pos, true);
                tokio::select! {
                    _ = cancel.cancelled() => return Err(ReadError::Cancelled),
                    _ = self.rx.changed() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                continue;
            };
            self.file.reader_at(self.id, pos, false);
            let n = (end - pos).min(max as u64) as usize;
            let f = match &self.handle {
                Some(f) => f.clone(),
                None => match path {
                    Some(p) => match open_read(&p).await {
                        Ok(f) => {
                            let f = Arc::new(f);
                            self.handle = Some(f.clone());
                            f
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            // Renamed between the snapshot and the open: look again.
                            self.wait_change(cancel, Duration::from_millis(200)).await?;
                            continue;
                        }
                        Err(e) => return Err(ReadError::Io(e)),
                    },
                    None => {
                        self.wait_change(cancel, Duration::from_millis(200)).await?;
                        continue;
                    }
                },
            };
            let data = read_at(f, pos, n).await.map_err(ReadError::Io)?;
            // Valid only if nothing was taken back meanwhile (seqlock-style re-check). Not
            // "present again now": the bytes may have been read while they were a hole.
            let ok = {
                let st = lock(&self.file.st);
                if st.version != self.version {
                    return Err(ReadError::Changed);
                }
                st.epoch == epoch
            };
            if ok && data.len() == n {
                return Ok(data);
            }
            if ok && !data.is_empty() {
                // Short read of present bytes (shouldn't happen): hand out what we got.
                return Ok(data);
            }
            self.wait_change(cancel, Duration::from_millis(200)).await?;
        }
    }

    async fn wait_change(
        &mut self,
        cancel: &CancellationToken,
        max: Duration,
    ) -> Result<(), ReadError> {
        tokio::select! {
            _ = cancel.cancelled() => Err(ReadError::Cancelled),
            _ = self.rx.changed() => Ok(()),
            _ = tokio::time::sleep(max) => Ok(()),
        }
    }
}

async fn open_read(p: &Path) -> std::io::Result<std::fs::File> {
    let p = p.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::File::open(p))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
}

async fn read_at(f: Arc<std::fs::File>, pos: u64, n: usize) -> std::io::Result<Bytes> {
    tokio::task::spawn_blocking(move || {
        let mut buf = vec![0u8; n];
        let mut got = 0;
        while got < n {
            let k = read_some_at(&f, &mut buf[got..], pos + got as u64)?;
            if k == 0 {
                break;
            }
            got += k;
        }
        buf.truncate(got);
        Ok(Bytes::from(buf))
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)))
}

#[cfg(windows)]
fn read_some_at(f: &std::fs::File, buf: &mut [u8], pos: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    f.seek_read(buf, pos)
}

#[cfg(unix)]
fn read_some_at(f: &std::fs::File, buf: &mut [u8], pos: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    f.read_at(buf, pos)
}

// ---------------------------------------------------------------- media tokens

/// Unguessable per-session tokens for the range server: each grants reading one item's file
/// for one playback session and nothing else.
#[derive(Default)]
pub struct MediaTokens {
    m: Mutex<Tokens>,
}

#[derive(Default)]
struct Tokens {
    live: HashMap<String, (ItemRef, u64)>,
    /// Sessions whose tokens were revoked: none are issued for them any more (a late
    /// next-episode lookup of an ended session must not leave a token behind).
    ended: HashSet<u64>,
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl MediaTokens {
    /// A fresh 128-bit token for `r` in playback session `session`.
    pub fn issue(&self, r: &ItemRef, session: u64) -> String {
        let mut b = [0u8; 16];
        rand::rng().fill_bytes(&mut b);
        let t: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let mut m = lock(&self.m);
        if !m.ended.contains(&session) {
            m.live.insert(t.clone(), (r.clone(), session));
        }
        t
    }

    /// The item a token grants (constant-time comparison against every live token).
    pub fn resolve(&self, token: &str) -> Option<ItemRef> {
        let m = lock(&self.m);
        let mut hit = None;
        for (k, (r, _)) in m.live.iter() {
            if ct_eq(k.as_bytes(), token.as_bytes()) {
                hit = Some(r.clone());
            }
        }
        hit
    }

    /// Revoke every token of a playback session.
    pub fn revoke_session(&self, session: u64) {
        let mut m = lock(&self.m);
        m.ended.insert(session);
        m.live.retain(|_, (_, s)| *s != session);
    }

    /// Items with a live token (being played).
    pub fn items(&self) -> Vec<ItemRef> {
        lock(&self.m).live.values().map(|(r, _)| r.clone()).collect()
    }
}

// ---------------------------------------------------------------- readiness

/// Can playback start now without stalling? See [`estimate`].
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Readiness {
    /// Playing now should not stall (at the current speed).
    pub ready: bool,
    /// Seconds to wait before playing so it doesn't stall (None = unknown: no speed yet).
    pub wait_secs: Option<u64>,
    /// Average bitrate of the file (bytes/s).
    pub bitrate_bps: u64,
    /// Download speed the estimate assumes (bytes/s).
    pub speed_bps: u64,
    pub have_bytes: u64,
    pub total_bytes: u64,
}

/// Head room on the measured speed (it fluctuates) and a fixed start-up allowance.
const SPEED_MARGIN: f64 = 0.85;
const STARTUP_SECS: f64 = 4.0;

/// Estimate how long to wait before playing from `start_ms` so that playback (consuming the
/// file at its average bitrate `total / duration`) never catches up with a download that
/// fetches the missing ranges in order from there at `speed_bps` (head and tail first).
pub fn estimate(
    total: u64,
    duration_ms: i64,
    start_ms: i64,
    have: &Ranges,
    speed_bps: u64,
) -> Option<Readiness> {
    if total == 0 || duration_ms <= 0 {
        return None;
    }
    let dur_s = duration_ms as f64 / 1000.0;
    let bitrate = total as f64 / dur_s;
    let have_bytes = have.total_in(0, total);
    let mut r = Readiness {
        ready: false,
        wait_secs: None,
        bitrate_bps: bitrate as u64,
        speed_bps,
        have_bytes,
        total_bytes: total,
    };
    let s0 = ((start_ms.max(0) as f64 / duration_ms as f64).min(1.0) * total as f64) as u64;
    if have.covers(s0, total) {
        r.ready = true;
        r.wait_secs = Some(0);
        return Some(r);
    }
    if speed_bps == 0 {
        return Some(r);
    }
    let v = speed_bps as f64 * SPEED_MARGIN;
    // Before playback can run from s0, the player needs the tail (MKV Cues / MP4 moov) and, when
    // resuming, the head (the header); the engine fetches those first.
    let tail = tail_bytes(total);
    let head = HEAD_BYTES.min(total).min(s0);
    let mut missing =
        (head - have.total_in(0, head)) + (tail - have.total_in(total - tail, total));
    let in_tail = |a: u64, b: u64| b.max(total - tail).saturating_sub(a.max(total - tail));
    // Playback starts `wait` seconds from now and byte x (>= s0) plays at wait + (x - s0) /
    // bitrate; it is downloaded (in order from s0) at missing-before-x / v. The worst lag over
    // every missing run (checked at both ends; it is linear in between) is the wait.
    let mut worst: f64 = 0.0;
    let mut pos = s0;
    while pos < total {
        let run_start = have.contiguous_end(pos).max(pos);
        if run_start >= total {
            break;
        }
        let run_end = have
            .first_from(run_start)
            .map(|(a, _)| a)
            .unwrap_or(total)
            .min(total);
        let lag = |missing: u64, x: u64| missing as f64 / v - (x - s0) as f64 / bitrate;
        worst = worst.max(lag(missing, run_start));
        missing += (run_end - run_start) - in_tail(run_start, run_end).min(run_end - run_start);
        worst = worst.max(lag(missing, run_end));
        pos = run_end;
    }
    // A few seconds of start-up are normal for any stream.
    r.ready = worst <= STARTUP_SECS;
    r.wait_secs = Some(if r.ready { 0 } else { worst.ceil() as u64 });
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r() -> ItemRef {
        ItemRef {
            server_id: "s".into(),
            rating_key: "1".into(),
        }
    }

    #[test]
    fn download_readiness_estimate() {
        let mb = 1u64 << 20;
        // 600 MB, 600 s: 1 MB/s average.
        let total = 600 * mb;
        let none = Ranges::default();
        // Download twice as fast as playback: ready now.
        let e = estimate(total, 600_000, 0, &none, 2 * mb).unwrap();
        assert!(e.ready, "{e:?}");
        assert_eq!(e.wait_secs, Some(0));
        // Half the playback speed: must wait about half the duration (plus margins).
        let e = estimate(total, 600_000, 0, &none, mb / 2).unwrap();
        assert!(!e.ready);
        let w = e.wait_secs.unwrap();
        assert!((600..1000).contains(&w), "wait {w}");
        // Most of it already there: much shorter wait.
        let have = Ranges::from_slice(&[(0, 500 * mb)]);
        let e = estimate(total, 600_000, 0, &have, mb / 2).unwrap();
        assert!(e.wait_secs.unwrap() < w / 2, "{e:?}");
        // Complete from the resume point on: ready.
        let have = Ranges::from_slice(&[(300 * mb, total)]);
        let e = estimate(total, 600_000, 300_000, &have, 0).unwrap();
        assert!(e.ready);
        // No speed known: unknown wait.
        let e = estimate(total, 600_000, 0, &none, 0).unwrap();
        assert!(!e.ready && e.wait_secs.is_none());
        assert!(estimate(total, 0, 0, &none, mb).is_none());
        // A short file slower than its bitrate is not ready, even though the head and tail are
        // a large share of it (12 MB, 75 s: 160 KB/s; downloading at 120 KB/s).
        let small = 12_000_000;
        let e = estimate(small, 75_000, 0, &none, 120_000).unwrap();
        assert!(!e.ready, "{e:?}");
        assert!((30..60).contains(&e.wait_secs.unwrap()), "{e:?}");
        let e = estimate(small, 75_000, 0, &none, 400_000).unwrap();
        assert!(e.ready, "{e:?}");
    }

    #[test]
    fn download_media_tokens_are_scoped() {
        let t = MediaTokens::default();
        let a = t.issue(&r(), 1);
        let b = t.issue(&r(), 2);
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert_eq!(t.resolve(&a), Some(r()));
        assert_eq!(t.resolve("nope"), None);
        assert_eq!(t.resolve(&a[..31]), None);
        t.revoke_session(1);
        assert_eq!(t.resolve(&a), None);
        assert_eq!(t.resolve(&b), Some(r()));
        // Nothing is issued for an ended session.
        let late = t.issue(&r(), 1);
        assert_eq!(t.resolve(&late), None);
    }

    #[test]
    fn download_live_focus_follows_readers() {
        let f = LiveFile::new(r(), Some(1000), None, Ranges::from_slice(&[(0, 100)]), false);
        let p = f.plan();
        assert!(!p.watched && p.focus.is_none());
        let rd = f.reader(0);
        let p = f.plan();
        assert!(p.watched);
        assert_eq!(p.focus, Some(0));
        assert_eq!(p.seek_seq, 0, "start inside present data is no seek");
        // A second reader far ahead (a seek into missing data).
        let rd2 = f.reader(700);
        let p = f.plan();
        assert_eq!((p.focus, p.seek_seq), (Some(700), 1));
        f.reader_at(rd2.id, 700, true);
        assert_eq!(f.plan().waiting, vec![700]);
        drop(rd2);
        drop(rd);
        assert!(!f.plan().watched);
    }

    #[tokio::test]
    async fn download_live_reader_waits_and_never_reads_holes() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f.part");
        // Sparse file: a hole of zeros between the two written parts.
        std::fs::write(&p, vec![7u8; 300]).unwrap();
        let f = LiveFile::new(r(), Some(300), Some(p.clone()), Ranges::from_slice(&[(0, 100), (200, 300)]), false);
        let cancel = CancellationToken::new();
        let mut rd = f.reader(0);
        assert_eq!(rd.read(0, 1000, &cancel).await.unwrap().len(), 100);
        // 100..200 is a hole: the read waits.
        let pending = tokio::time::timeout(Duration::from_millis(300), rd.read(100, 1000, &cancel)).await;
        assert!(pending.is_err(), "must block on a hole");
        assert_eq!(f.plan().waiting, vec![100]);
        let f2 = f.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            f2.wrote(100, 150);
        });
        let got = rd.read(100, 1000, &cancel).await.unwrap();
        assert_eq!(got.len(), 50);
        assert_eq!(rd.read(300, 10, &cancel).await.unwrap().len(), 0, "EOF");
        // A restart from 0 ends the reader.
        f.restarted();
        assert!(matches!(rd.read(0, 10, &cancel).await, Err(ReadError::Changed)));
    }
}
