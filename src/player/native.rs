//! Platform player seam: a player implemented by the OS shell (Android: Media3/ExoPlayer in
//! Kotlin) instead of libmpv. See ARCHITECTURE.md, "Player seam".
//!
//! Flow: [`Player::play`](super::Player::play) builds the same [`PlayRequest`] as for mpv
//! (resume offset, subtitles, stream URL + token headers), converts it to a
//! [`NativePlayRequest`] and calls [`NativePlayer::play`]. The platform player then reports
//! [`NativePlayerEvent`]s back through [`Player::native_event`](super::Player::native_event).
//! [`NativeSession`] turns those into exactly the calls the mpv session makes on its
//! [`Reporter`] (progress every 10 s and on pause, stop position, watched at the real end,
//! autoplay of the next episode), so watch-state sync behaves the same on every platform.
use super::logic::{self, Source, SubSpec};
pub use super::logic::{clock, lang_rank};
use super::session::{PlayRequest, Reporter};
use super::PlayerStatus;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Report progress at least this often while playing (same as the mpv session).
const REPORT_EVERY: Duration = Duration::from_secs(10);
/// Emit UI state events at most this often while playing.
const EMIT_EVERY: Duration = Duration::from_secs(2);
/// Start working out the next episode this long before the end.
const PREFETCH_BEFORE_END_MS: i64 = 60_000;

/// One subtitle the platform player should offer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NativeSubtitle {
    /// Absolute local file path (downloaded sidecar) or http(s) URL on the Plex server
    /// (send the request's `headers` with it).
    pub uri: String,
    /// ISO 639 code as stored by Plex / the subtitle file name (e.g. "en", "eng", "nb").
    pub language: Option<String>,
    pub title: String,
    pub forced: bool,
    pub hearing_impaired: bool,
    /// Select this track at start (the preferred-language pick; at most one is selected).
    pub selected: bool,
    /// Format ("srt", "ass", "ssa", "vtt", ...): Plex's codec, else the file extension.
    /// Needed for URLs without an extension (`/library/streams/123`).
    #[serde(default)]
    pub codec: Option<String>,
}

/// What to play. Serialised as JSON for the Kotlin side.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NativePlayRequest {
    /// Echo this in every event. A new request may reuse the id (autoplay of the next episode
    /// within the same session).
    pub session_id: u64,
    pub server_id: String,
    pub rating_key: String,
    pub title: String,
    /// "local" (downloaded file), "partial" (still downloading: read through the app's local
    /// range server, which holds requests for missing bytes until they arrive, so never time
    /// out reading it) or "stream" (original file from the Plex server).
    pub source: String,
    /// Absolute file path for "local", http(s) URL for "stream" and "partial".
    pub uri: String,
    /// HTTP headers for the stream and remote subtitles (carry the server token; never put
    /// them in URLs or logs).
    pub headers: BTreeMap<String, String>,
    /// Start here (resume point; 0 = from the start).
    pub start_ms: i64,
    /// Duration known from Plex (0 = unknown).
    pub duration_ms: i64,
    pub subtitles: Vec<NativeSubtitle>,
    /// Preferred languages in order (settings), for the player's own track selection
    /// (embedded audio/subtitle tracks).
    pub audio_languages: Vec<String>,
    pub subtitle_languages: Vec<String>,
    /// Short message to show once playback starts (e.g. "Next: S01E03 - ...").
    pub message: Option<String>,
}

/// Why playback ended.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NativeEndReason {
    /// Reached the end of the media (ExoPlayer STATE_ENDED).
    Eof,
    /// The user closed the player / `NativePlayer::stop` was called.
    Stopped,
    /// Playback error (the player gave up; `error` says why).
    Error,
}

/// Callbacks from the platform player.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NativePlayerEvent {
    /// Media prepared; the real duration is known.
    Loaded { duration_ms: i64 },
    /// Position update: send at least every few seconds while playing, after seeks, and
    /// immediately on every pause/resume.
    Progress {
        position_ms: i64,
        duration_ms: i64,
        paused: bool,
    },
    /// Playback of the current request ended. Exactly once per `play` (also after `stop`).
    Ended {
        position_ms: i64,
        duration_ms: i64,
        reason: NativeEndReason,
        #[serde(default)]
        error: Option<String>,
    },
}

/// Implemented by the platform (Android: Kotlin Media3 player behind JNI).
pub trait NativePlayer: Send + Sync + 'static {
    /// "media3", "stub", ...
    fn name(&self) -> &'static str;
    /// Ok if playback can start; Err explains why not (shown to the user).
    fn available(&self) -> Result<()>;
    /// Start playing `req`, replacing whatever this session played before. Must return quickly;
    /// playback runs on the platform's own thread/activity.
    fn play(&self, req: &NativePlayRequest) -> Result<()>;
    /// Stop playback of the session; the player then sends `Ended { reason: Stopped }`.
    fn stop(&self, session_id: u64);
    fn set_paused(&self, session_id: u64, paused: bool) -> Result<()>;
    fn seek(&self, session_id: u64, position_ms: i64) -> Result<()>;
    /// The session is over (its last `Ended` was handled and no next episode follows):
    /// the player may close its UI. Not called between autoplayed episodes.
    fn closed(&self, _session_id: u64) {}
}

/// The subtitle's format: the known codec, else the extension of the file/URL path.
fn sub_codec(s: &SubSpec) -> Option<String> {
    if let Some(c) = s.codec.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        return Some(c.to_ascii_lowercase());
    }
    let path = s.url.split(['?', '#']).next().unwrap_or("");
    let name = path.rsplit(['/', '\\']).next().unwrap_or("");
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty() && ext.len() <= 5).then(|| ext.to_ascii_lowercase())
}

/// Parse mpv's `http-header-fields` list ("A: 1,B: 2") into a map.
pub fn parse_header_fields(fields: &str) -> BTreeMap<String, String> {
    fields
        .split(',')
        .filter_map(|kv| {
            let (k, v) = kv.split_once(':')?;
            let k = k.trim();
            (!k.is_empty()).then(|| (k.to_string(), v.trim().to_string()))
        })
        .collect()
}

/// Build the platform request for `req`.
pub fn to_native(
    req: &PlayRequest,
    session_id: u64,
    audio_languages: &[String],
) -> NativePlayRequest {
    // Missing local files are skipped before choosing, so a usable track gets selected.
    let subs: Vec<SubSpec> = req
        .subs
        .iter()
        .filter(|s| s.is_remote() || std::path::Path::new(&s.url).is_file())
        .cloned()
        .collect();
    let chosen = logic::pick_subtitle(&subs, &req.sub_prefs);
    NativePlayRequest {
        session_id,
        server_id: req.item.server_id.clone(),
        rating_key: req.item.rating_key.clone(),
        title: req.item.display_name(),
        source: req.source.as_str().into(),
        uri: req.path.clone(),
        headers: req
            .headers
            .as_deref()
            .map(parse_header_fields)
            .unwrap_or_default(),
        start_ms: req.start_ms,
        duration_ms: req.item.duration_ms.unwrap_or(0),
        subtitles: subs
            .iter()
            .enumerate()
            .map(|(i, s)| NativeSubtitle {
                uri: s.url.clone(),
                language: s.language.clone(),
                title: s.display_title(),
                forced: s.forced,
                hearing_impaired: s.hearing_impaired,
                selected: chosen == Some(i),
                codec: sub_codec(s),
            })
            .collect(),
        audio_languages: audio_languages.to_vec(),
        subtitle_languages: req.sub_prefs.clone(),
        message: req.osd.clone(),
    }
}

struct State {
    req: PlayRequest,
    loaded: bool,
    pos_known: bool,
    pos_ms: i64,
    dur_ms: i64,
    paused: bool,
    prefetched: bool,
    last_report: Instant,
    last_emit: Instant,
    ended: bool,
}

impl State {
    fn new(req: PlayRequest) -> State {
        State {
            pos_ms: req.start_ms,
            dur_ms: req.item.duration_ms.unwrap_or(0),
            req,
            loaded: false,
            pos_known: false,
            paused: false,
            prefetched: false,
            last_report: Instant::now(),
            last_emit: Instant::now(),
            ended: false,
        }
    }
    /// The larger of the player's and Plex's duration (a truncated file must not look complete).
    fn dur(&self) -> i64 {
        self.dur_ms.max(self.req.item.duration_ms.unwrap_or(0))
    }
}

/// One playback session on a platform player: maps its events onto the [`Reporter`].
pub struct NativeSession {
    pub id: u64,
    backend: Arc<dyn NativePlayer>,
    rep: Arc<dyn Reporter>,
    audio_languages: Vec<String>,
    st: Mutex<State>,
    status: Mutex<PlayerStatus>,
    done: (Mutex<bool>, Condvar),
    /// Set by [`Self::stop`]. Autoplay checks it, under this lock, right before it starts the
    /// next episode: a stop that lands while the next one is being looked up (after the
    /// player already sent `ended`) must not open a new item nobody tracks any more.
    cancelled: Mutex<bool>,
}

impl NativeSession {
    /// Ask the platform to play `req` and return the session.
    pub fn start(
        id: u64,
        backend: Arc<dyn NativePlayer>,
        rep: Arc<dyn Reporter>,
        req: PlayRequest,
        audio_languages: Vec<String>,
    ) -> Result<Arc<NativeSession>> {
        let native = to_native(&req, id, &audio_languages);
        let status = PlayerStatus {
            active: true,
            backend: Some(backend.name().into()),
            source: Some(req.source.as_str().into()),
            playing: Some(req.item.item_ref()),
            title: Some(req.item.display_name()),
            position_ms: req.start_ms,
            duration_ms: req.item.duration_ms.unwrap_or(0),
            paused: false,
            buffering: false,
        };
        let s = Arc::new(NativeSession {
            id,
            backend: backend.clone(),
            rep,
            audio_languages,
            st: Mutex::new(State::new(req)),
            status: Mutex::new(status),
            done: (Mutex::new(false), Condvar::new()),
            cancelled: Mutex::new(false),
        });
        backend.play(&native)?;
        s.emit();
        Ok(s)
    }

    pub fn status(&self) -> PlayerStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn backend(&self) -> &Arc<dyn NativePlayer> {
        &self.backend
    }

    /// Stop and wait (bounded) for the player's final `Ended`. If it never comes, the last
    /// known position is reported here so it isn't lost.
    pub fn stop(&self, timeout: Duration) {
        *self.cancelled.lock().unwrap() = true;
        self.backend.stop(self.id);
        if !self.wait(timeout) {
            tracing::warn!("player: native session {} did not confirm stop", self.id);
            self.on_event(NativePlayerEvent::Ended {
                position_ms: -1,
                duration_ms: 0,
                reason: NativeEndReason::Stopped,
                error: None,
            });
        }
    }

    /// Wait for the session to end. True if it did within `timeout`.
    pub fn wait(&self, timeout: Duration) -> bool {
        let (m, cv) = &self.done;
        let g = m.lock().unwrap();
        let (g, _) = cv.wait_timeout_while(g, timeout, |d| !*d).unwrap();
        *g
    }

    pub fn is_done(&self) -> bool {
        *self.done.0.lock().unwrap()
    }

    /// Handle one event from the platform player.
    pub fn on_event(&self, ev: NativePlayerEvent) {
        if self.is_done() {
            return;
        }
        match ev {
            NativePlayerEvent::Loaded { duration_ms } => {
                {
                    let mut st = self.st.lock().unwrap();
                    st.loaded = true;
                    if duration_ms > 0 {
                        st.dur_ms = duration_ms;
                    }
                }
                self.emit();
            }
            NativePlayerEvent::Progress {
                position_ms,
                duration_ms,
                paused,
            } => self.on_progress(position_ms, duration_ms, paused),
            NativePlayerEvent::Ended {
                position_ms,
                duration_ms,
                reason,
                error,
            } => self.on_end(position_ms, duration_ms, reason, error),
        }
    }

    fn on_progress(&self, pos: i64, dur: i64, paused: bool) {
        let (report, emit, prefetch) = {
            let mut st = self.st.lock().unwrap();
            st.loaded = true;
            st.pos_known = true;
            st.pos_ms = pos.max(0);
            if dur > 0 {
                st.dur_ms = dur;
            }
            let pause_changed = paused != st.paused;
            st.paused = paused;
            let report =
                pause_changed || (!paused && st.last_report.elapsed() >= REPORT_EVERY);
            let emit = pause_changed || st.last_emit.elapsed() >= EMIT_EVERY;
            let d = st.dur();
            let prefetch = !st.prefetched && d > 0 && d - st.pos_ms <= PREFETCH_BEFORE_END_MS;
            if prefetch {
                st.prefetched = true;
            }
            if report {
                st.last_report = Instant::now();
            }
            (
                report.then(|| (st.req.item.item_ref(), st.pos_ms, st.dur(), paused)),
                emit,
                prefetch.then(|| st.req.clone()),
            )
        };
        if let Some(req) = prefetch {
            self.rep.prefetch(&req);
        }
        if let Some((r, p, d, paused)) = report {
            self.rep.progress(&r, p, d, paused);
        }
        if emit {
            self.emit();
        }
    }

    fn on_end(&self, pos: i64, dur: i64, reason: NativeEndReason, error: Option<String>) {
        let (req, loaded, pos_known, pos, dur) = {
            let mut st = self.st.lock().unwrap();
            if st.ended {
                return;
            }
            st.ended = true;
            // A position only means something once the media was loaded.
            if pos >= 0 && (st.loaded || st.pos_known) {
                st.pos_ms = pos;
                st.pos_known = true;
            }
            if dur > 0 {
                st.dur_ms = dur;
            }
            (st.req.clone(), st.loaded, st.pos_known, st.pos_ms, st.dur())
        };
        let r = req.item.item_ref();
        let name = req.item.display_name();
        if !loaded && !pos_known {
            if reason == NativeEndReason::Error {
                let msg = format!(
                    "Could not play {name}: {}",
                    error.unwrap_or_else(|| "unknown error".into())
                );
                tracing::warn!("player: {msg}");
                self.rep.notice("error", msg);
            }
            self.finish();
            return;
        }
        let real_end = logic::reached_real_end(pos, dur, req.watched_threshold);
        match reason {
            NativeEndReason::Eof if real_end => {
                // Real end: report the full duration so it counts as watched, then autoplay.
                self.rep
                    .stopped(&r, if dur > 0 { dur.max(pos) } else { pos }, dur);
                if !self.rep.shutting_down() && self.autoplay(&req) {
                    return;
                }
            }
            NativeEndReason::Eof | NativeEndReason::Error => {
                self.rep.stopped(&r, pos, dur);
                let msg = if req.source != Source::Local {
                    format!(
                        "Connection lost at {} while streaming {name}. Your position was saved.",
                        logic::clock(pos)
                    )
                } else {
                    format!(
                        "Playback of {name} ended early at {} of {}: the file may be \
                         incomplete or damaged.",
                        logic::clock(pos),
                        logic::clock(dur)
                    )
                };
                tracing::warn!("player: {msg} ({reason:?} {error:?})");
                self.rep.notice("warning", msg);
            }
            NativeEndReason::Stopped => self.rep.stopped(&r, pos, dur),
        }
        self.finish();
    }

    /// Start the next episode in this session. True if it is now playing.
    fn autoplay(&self, finished: &PlayRequest) -> bool {
        let Some(mut next) = self.rep.next(finished) else {
            return false;
        };
        if next.osd.is_none() {
            next.osd = Some(format!("Next: {}", logic::short_episode_name(&next.item)));
        }
        let native = to_native(&next, self.id, &self.audio_languages);
        self.rep.playing(&next);
        // Held until the session points at the next item, so a concurrent stop() either
        // comes first (no autoplay) or stops the new item.
        let cancelled = self.cancelled.lock().unwrap();
        if *cancelled {
            tracing::info!("player: stopped during the next-episode lookup; no autoplay");
            return false;
        }
        if let Err(e) = self.backend.play(&native) {
            self.rep.notice("error", format!("Autoplay failed: {e:#}"));
            return false;
        }
        tracing::info!("player: autoplay {}", next.item.display_name());
        {
            let mut s = self.status.lock().unwrap();
            s.playing = Some(next.item.item_ref());
            s.source = Some(next.source.as_str().into());
            s.title = Some(next.item.display_name());
            s.position_ms = next.start_ms;
            s.duration_ms = next.item.duration_ms.unwrap_or(0);
            s.paused = false;
        }
        *self.st.lock().unwrap() = State::new(next);
        drop(cancelled);
        self.emit();
        true
    }

    fn finish(&self) {
        *self.status.lock().unwrap() = PlayerStatus::default();
        self.rep.state(&PlayerStatus::default());
        {
            let (m, cv) = &self.done;
            *m.lock().unwrap() = true;
            cv.notify_all();
        }
        self.rep.finished(self.id);
        self.backend.closed(self.id);
    }

    fn emit(&self) {
        let snapshot = {
            let mut st = self.st.lock().unwrap();
            st.last_emit = Instant::now();
            let mut s = self.status.lock().unwrap();
            s.position_ms = st.pos_ms;
            s.duration_ms = st.dur();
            s.paused = st.paused;
            s.clone()
        };
        self.rep.state(&snapshot);
    }
}

/// Placeholder used until the real platform player exists: every play fails with `reason`.
pub struct UnavailablePlayer {
    pub reason: String,
}

impl NativePlayer for UnavailablePlayer {
    fn name(&self) -> &'static str {
        "unavailable"
    }
    fn available(&self) -> Result<()> {
        anyhow::bail!("{}", self.reason)
    }
    fn play(&self, _req: &NativePlayRequest) -> Result<()> {
        self.available()
    }
    fn stop(&self, _session_id: u64) {}
    fn set_paused(&self, _session_id: u64, _paused: bool) -> Result<()> {
        self.available()
    }
    fn seek(&self, _session_id: u64, _position_ms: i64) -> Result<()> {
        self.available()
    }
}
