//! One mpv playback session: an mpv instance plus the OS thread running its event loop.
//! The session is decoupled from `App` through the `Reporter` trait so it can be tested alone.
use super::logic::{self, Source, SubSpec};
use super::mpv::{EndReason, Event, Format, Mpv, MpvLib, PropValue};
use super::PlayerStatus;
use crate::model::{Item, ItemRef};
use anyhow::Result;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Report progress at least this often while playing.
const REPORT_EVERY: Duration = Duration::from_secs(10);
/// Emit UI state events at most this often while playing (changes are emitted immediately).
const EMIT_EVERY: Duration = Duration::from_secs(2);
const WAIT_TIMEOUT_S: f64 = 0.25;
/// Start working out the next episode this long before the end.
const PREFETCH_BEFORE_END_S: f64 = 60.0;

/// What to play.
#[derive(Debug, Clone)]
pub struct PlayRequest {
    pub item: Item,
    /// Local file path or stream URL (or an mpv URL such as `av://lavfi:...` in tests).
    pub path: String,
    pub source: Source,
    /// `http-header-fields` value for streams (carries the server token; never in the URL).
    pub headers: Option<String>,
    pub start_ms: i64,
    /// External subtitles (local files or server URLs) to add once the file is loaded.
    pub subs: Vec<SubSpec>,
    /// Preferred subtitle languages (from settings), used to select a sidecar subtitle.
    pub sub_prefs: Vec<String>,
    /// OSD message to show once loaded (e.g. "Next: S01E03 - ...").
    pub osd: Option<String>,
}

/// Where the session sends its observations.
pub trait Reporter: Send + Sync + 'static {
    fn progress(&self, r: &ItemRef, pos_ms: i64, dur_ms: i64, paused: bool);
    fn stopped(&self, r: &ItemRef, pos_ms: i64, dur_ms: i64);
    fn state(&self, st: &PlayerStatus);
    fn notice(&self, level: &str, msg: String);
    /// What to play after `finished` ended at EOF (autoplay), if anything.
    fn next(&self, finished: &PlayRequest) -> Option<PlayRequest>;
    /// Hint ~1 min before the end: start working out `next` in the background.
    fn prefetch(&self, _current: &PlayRequest) {}
    fn shutting_down(&self) -> bool;
    /// Called once when the session thread exits (after the last `stopped`).
    fn finished(&self, session_id: u64);
}

/// Handle to a running session.
pub struct Active {
    pub id: u64,
    pub mpv: Arc<Mpv>,
    pub status: Arc<Mutex<PlayerStatus>>,
    done: Mutex<Receiver<()>>,
}

impl Active {
    /// Ask mpv to quit (the session reports the stop position and exits).
    pub fn quit(&self) {
        let _ = self.mpv.command(&["quit"]);
        self.mpv.wakeup();
    }
    /// Wait for the session thread to exit. True if it did within `timeout`.
    pub fn wait(&self, timeout: Duration) -> bool {
        let rx = self.done.lock().unwrap();
        !matches!(rx.recv_timeout(timeout), Err(RecvTimeoutError::Timeout))
    }
}

/// Create an mpv instance with `options`, load the request and spawn the event-loop thread.
pub fn start(
    lib: &Arc<MpvLib>,
    options: &[(String, String)],
    req: PlayRequest,
    reporter: Arc<dyn Reporter>,
    id: u64,
    rt: Option<tokio::runtime::Handle>,
) -> Result<Active> {
    let mpv = Mpv::create(lib)?;
    for (k, v) in options {
        if let Err(e) = mpv.set_option(k, v) {
            // Unknown/invalid options must not prevent playback (older/newer mpv builds).
            tracing::warn!("mpv: {e:#}");
        }
    }
    mpv.initialize()?;
    mpv.request_log_messages("warn")?;
    mpv.observe(1, "time-pos", Format::Double)?;
    mpv.observe(2, "duration", Format::Double)?;
    mpv.observe(3, "pause", Format::Flag)?;
    load(&mpv, &req)?;
    let mpv = Arc::new(mpv);
    let status = Arc::new(Mutex::new(PlayerStatus {
        active: true,
        backend: Some("mpv".into()),
        source: Some(req.source.as_str().into()),
        playing: Some(req.item.item_ref()),
        title: Some(req.item.display_name()),
        position_ms: req.start_ms,
        duration_ms: req.item.duration_ms.unwrap_or(0),
        paused: false,
    }));
    let (tx, done) = mpsc::channel::<()>();
    let mut sess = Session {
        mpv: mpv.clone(),
        status: status.clone(),
        rep: reporter,
        cur: Some(Current::new(req)),
        quitting: false,
        last_report: Instant::now(),
        last_emit: Instant::now(),
    };
    let run = move || {
        sess.run();
        let rep = sess.rep.clone();
        drop(sess);
        rep.finished(id);
        drop(tx);
    };
    match rt {
        Some(h) => {
            h.spawn_blocking(run);
        }
        None => {
            std::thread::Builder::new()
                .name(format!("mpv-session-{id}"))
                .spawn(run)?;
        }
    }
    Ok(Active {
        id,
        mpv,
        status,
        done: Mutex::new(done),
    })
}

fn load(mpv: &Mpv, req: &PlayRequest) -> Result<()> {
    let start = if req.start_ms > 0 {
        format!("{:.3}", req.start_ms as f64 / 1000.0)
    } else {
        "0".into()
    };
    for (k, v) in logic::load_props(req.source, req.headers.as_deref()) {
        if let Err(e) = mpv.set_property(&k, &v) {
            tracing::warn!("mpv: {e:#}");
        }
    }
    mpv.set_property("start", &start)?;
    let title = req.item.display_name();
    let _ = mpv.set_property("force-media-title", &title);
    let _ = mpv.set_property("title", &format!("{title} - Plex Offline"));
    mpv.command(&["loadfile", &req.path])
}

struct Current {
    req: PlayRequest,
    loaded: bool,
    pos_known: bool,
    pos_s: f64,
    dur_s: f64,
    paused: bool,
    prefetched: bool,
}

impl Current {
    fn new(req: PlayRequest) -> Self {
        let dur_s = req.item.duration_ms.unwrap_or(0) as f64 / 1000.0;
        let pos_s = req.start_ms as f64 / 1000.0;
        Current {
            req,
            loaded: false,
            pos_known: false,
            pos_s,
            dur_s,
            paused: false,
            prefetched: false,
        }
    }
    fn pos_ms(&self) -> i64 {
        (self.pos_s * 1000.0).round().max(0.0) as i64
    }
    fn dur_ms(&self) -> i64 {
        (self.dur_s * 1000.0).round().max(0.0) as i64
    }
}

struct Session {
    mpv: Arc<Mpv>,
    status: Arc<Mutex<PlayerStatus>>,
    rep: Arc<dyn Reporter>,
    cur: Option<Current>,
    quitting: bool,
    last_report: Instant,
    last_emit: Instant,
}

impl Session {
    fn run(&mut self) {
        self.emit();
        loop {
            if !self.quitting && self.rep.shutting_down() {
                tracing::info!("player: app shutting down, stopping playback");
                self.quit();
            }
            match self.mpv.wait_event(WAIT_TIMEOUT_S) {
                Event::Shutdown => break,
                Event::None => self.tick(),
                Event::PropertyChange { name, value, .. } => self.on_property(&name, value),
                Event::FileLoaded => self.on_loaded(),
                Event::PlaybackRestart => {
                    // Initial start or a seek has settled.
                    if self.cur.as_ref().is_some_and(|c| c.loaded) {
                        self.refresh_pos();
                        self.report_progress();
                        self.emit();
                    }
                }
                Event::EndFile { reason, error } => self.on_end(reason, error),
                Event::Log {
                    prefix,
                    level,
                    text,
                } => match level.as_str() {
                    "fatal" | "error" => tracing::error!(target: "mpv", "[{prefix}] {text}"),
                    _ => tracing::warn!(target: "mpv", "[{prefix}] {text}"),
                },
                _ => {}
            }
        }
        // mpv shut down without an end-file for the current item (shouldn't happen): report anyway.
        if let Some(c) = self.cur.take() {
            if c.loaded && c.pos_known {
                self.rep
                    .stopped(&c.req.item.item_ref(), c.pos_ms(), c.dur_ms());
            }
        }
        {
            let mut st = self.status.lock().unwrap();
            *st = PlayerStatus::default();
        }
        self.emit();
    }

    fn quit(&mut self) {
        self.quitting = true;
        let _ = self.mpv.command(&["quit"]);
    }

    fn tick(&mut self) {
        let Some(c) = &mut self.cur else { return };
        if !c.loaded {
            return;
        }
        if !c.prefetched && c.dur_s > 0.0 && c.dur_s - c.pos_s <= PREFETCH_BEFORE_END_S {
            c.prefetched = true;
            self.rep.prefetch(&c.req);
        }
        if c.paused {
            return;
        }
        if self.last_report.elapsed() >= REPORT_EVERY {
            self.report_progress();
        }
        if self.last_emit.elapsed() >= EMIT_EVERY {
            self.emit();
        }
    }

    fn on_property(&mut self, name: &str, value: PropValue) {
        let Some(c) = &mut self.cur else { return };
        match (name, value) {
            ("time-pos", PropValue::Double(v)) => {
                c.pos_s = v.max(0.0);
                c.pos_known = true;
                self.tick();
            }
            ("duration", PropValue::Double(v)) if v > 0.0 => c.dur_s = v,
            ("pause", PropValue::Flag(p)) => {
                if p != c.paused {
                    c.paused = p;
                    if c.loaded {
                        self.refresh_pos();
                        self.report_progress();
                    }
                    self.emit();
                }
            }
            // Unavailable values (e.g. while unloading) keep the last known value.
            _ => {}
        }
    }

    fn refresh_pos(&mut self) {
        if let Some(c) = &mut self.cur {
            if let Some(p) = self.mpv.get_f64("time-pos") {
                c.pos_s = p.max(0.0);
                c.pos_known = true;
            }
        }
    }

    fn on_loaded(&mut self) {
        let Some(c) = &mut self.cur else { return };
        c.loaded = true;
        if let Some(d) = self.mpv.get_f64("duration").filter(|d| *d > 0.0) {
            c.dur_s = d;
        }
        let subs = c.req.subs.clone();
        let prefs = c.req.sub_prefs.clone();
        let osd = c.req.osd.take();
        self.add_subtitles(&subs, &prefs);
        if let Some(msg) = osd {
            let _ = self.mpv.command(&["show-text", &msg, "5000"]);
        }
        self.emit();
    }

    /// Add registered sidecar subtitles that mpv didn't already pick up (sub-auto), selecting the
    /// preferred one if mpv selected no subtitle by itself.
    fn add_subtitles(&self, subs: &[SubSpec], prefs: &[String]) {
        if subs.is_empty() {
            return;
        }
        let norm = |p: &str| p.replace('/', "\\").to_lowercase();
        let n = self.mpv.get_i64("track-list/count").unwrap_or(0);
        let mut loaded = Vec::new();
        for i in 0..n {
            if let Some(f) = self
                .mpv
                .get_string(&format!("track-list/{i}/external-filename"))
            {
                loaded.push(norm(&f));
            }
        }
        let sid = self.mpv.get_string("sid").unwrap_or_else(|| "no".into());
        let none_selected = sid == "no" || sid.is_empty();
        let chosen = if none_selected {
            logic::pick_subtitle(subs, prefs)
        } else {
            None
        };
        for (idx, s) in subs.iter().enumerate() {
            if !s.is_remote() && !std::path::Path::new(&s.url).is_file() {
                tracing::warn!("player: subtitle file missing: {}", s.url);
                continue;
            }
            if loaded.contains(&norm(&s.url)) {
                continue;
            }
            let lang = s.language.clone().unwrap_or_default();
            let title = s.display_title();
            let flag = if chosen == Some(idx) {
                "select"
            } else {
                "auto"
            };
            let args = ["sub-add", s.url.as_str(), flag, &title, &lang];
            let res = if s.is_remote() {
                self.mpv.command_async(100 + idx as u64, &args)
            } else {
                self.mpv.command(&args)
            };
            if let Err(e) = res {
                tracing::warn!("player: {e:#}");
            }
        }
    }

    fn on_end(&mut self, reason: EndReason, error: Option<String>) {
        let Some(c) = self.cur.take() else {
            if !self.quitting {
                self.quit();
            }
            return;
        };
        let r = c.req.item.item_ref();
        if c.loaded && c.pos_known {
            let pos = if reason == EndReason::Eof && c.dur_ms() > 0 {
                c.dur_ms()
            } else {
                c.pos_ms()
            };
            self.rep.stopped(&r, pos, c.dur_ms());
        } else if reason == EndReason::Error {
            let msg = format!(
                "Could not play {}: {}",
                c.req.item.display_name(),
                error.unwrap_or_else(|| "unknown error".into())
            );
            tracing::warn!("player: {msg}");
            self.rep.notice("error", msg);
        }
        if reason == EndReason::Eof && !self.quitting {
            if let Some(mut next) = self.rep.next(&c.req) {
                if next.osd.is_none() {
                    next.osd = Some(format!("Next: {}", logic::short_episode_name(&next.item)));
                }
                match load(&self.mpv, &next) {
                    Ok(()) => {
                        tracing::info!("player: autoplay {}", next.item.display_name());
                        {
                            let mut st = self.status.lock().unwrap();
                            st.playing = Some(next.item.item_ref());
                            st.source = Some(next.source.as_str().into());
                            st.title = Some(next.item.display_name());
                            st.position_ms = next.start_ms;
                            st.duration_ms = next.item.duration_ms.unwrap_or(0);
                            st.paused = false;
                        }
                        self.cur = Some(Current::new(next));
                        self.last_report = Instant::now();
                        self.emit();
                        return;
                    }
                    Err(e) => self.rep.notice("error", format!("Autoplay failed: {e:#}")),
                }
            }
        }
        if !self.quitting {
            self.quit();
        }
    }

    fn report_progress(&mut self) {
        let Some(c) = &self.cur else { return };
        if !c.loaded || !c.pos_known {
            return;
        }
        self.last_report = Instant::now();
        self.rep
            .progress(&c.req.item.item_ref(), c.pos_ms(), c.dur_ms(), c.paused);
    }

    fn emit(&mut self) {
        self.last_emit = Instant::now();
        let snapshot = {
            let mut st = self.status.lock().unwrap();
            if let Some(c) = &self.cur {
                st.position_ms = c.pos_ms();
                st.duration_ms = c.dur_ms();
                st.paused = c.paused;
            }
            st.clone()
        };
        self.rep.state(&snapshot);
    }
}
