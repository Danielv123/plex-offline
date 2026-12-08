//! Built-in player: libmpv loaded at runtime (`libmpv-2.dll` / `mpv-2.dll`), one playback at a
//! time on a dedicated thread, progress reported to `app.sync`. Plays downloaded files, or streams
//! the original file from the Plex server when the item isn't downloaded. Without libmpv, local
//! files open in the system default player (no progress tracking).
pub mod install;
mod logic;
pub mod mpv;
pub mod native;
mod session;

use crate::app::{App, Paths};
use crate::model::{now_ms, AppEvent, Item, ItemKind, ItemRef, Settings, Subtitle, WatchState};
use crate::plex::{ItemDetails, ServerConn};
use anyhow::{anyhow, bail, Result};
use logic::{Source, SubSpec};
use mpv::MpvLib;
use serde::Serialize;
use session::{Active, PlayRequest, Reporter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use install::{InstallState, InstallStatus};

/// How long `stop`/`play` wait for the previous session to report its position and exit.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// Don't retry loading a missing libmpv more often than this.
const LIB_RETRY: Duration = Duration::from_secs(10);
/// Max time to wait for the server when starting a stream.
const STREAM_SETUP_TIMEOUT: Duration = Duration::from_secs(60);
/// Max time per server request for the next-episode lookup when it wasn't prefetched.
const NEXT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
/// Same, for the background prefetch (off the critical path, so more patient).
const PREFETCH_LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);
/// How long `next` waits for a prefetch still in flight before giving up on it.
const PREFETCH_WAIT: Duration = Duration::from_secs(5);

/// Current playback state, for the UI.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PlayerStatus {
    /// True while the built-in player is running.
    pub active: bool,
    /// "mpv" (built-in) or "external" (system default player, not tracked); None when idle.
    pub backend: Option<String>,
    /// "local" (downloaded file) or "stream" (from the Plex server); None when idle.
    pub source: Option<String>,
    pub playing: Option<ItemRef>,
    pub title: Option<String>,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub paused: bool,
}

/// libmpv availability, for the UI (settings / "install player" button).
#[derive(Debug, Clone, Serialize)]
pub struct LibmpvStatus {
    pub available: bool,
    /// Loaded DLL path.
    pub path: Option<String>,
    /// Why loading failed (when unavailable).
    pub error: Option<String>,
    /// Where `install_libmpv` puts the DLL.
    pub install_dir: String,
    pub install: InstallStatus,
}

#[derive(Default)]
pub struct Player {
    lib: Mutex<Option<Arc<MpvLib>>>,
    lib_error: Mutex<Option<(Instant, String)>>,
    current: Mutex<Option<Arc<Active>>>,
    /// Session on the platform player (Android), when the platform provides one.
    native: Mutex<Option<Arc<native::NativeSession>>>,
    play_lock: Mutex<()>,
    next_id: AtomicU64,
    rt: Mutex<Option<tokio::runtime::Handle>>,
    install: Arc<Mutex<InstallStatus>>,
    installing: AtomicBool,
}

impl Player {
    pub fn new() -> Self {
        Self::default()
    }

    /// Play an item: the downloaded file if there is one, otherwise stream it from the server.
    /// Resumes from the watch state unless `from_start`. Replaces any current playback (its
    /// position is reported first). Blocking (stopping the previous session, contacting the
    /// server): call from `spawn_blocking` in async code.
    pub fn play(&self, app: &Arc<App>, r: &ItemRef, from_start: bool) -> Result<()> {
        self.play_with(app, r, from_start, Mode::Auto, &[])
    }

    /// Stream an item from its Plex server (original file, no transcoding), even if downloaded.
    /// Upserts the item's metadata into the db (without local_path) so progress sync works.
    /// Resumes from the newer of local / remote watch state. Blocking like `play`.
    #[allow(dead_code)]
    pub fn stream(&self, app: &Arc<App>, r: &ItemRef, from_start: bool) -> Result<()> {
        self.play_with(app, r, from_start, Mode::Stream, &[])
    }

    /// True if libmpv can be loaded.
    #[allow(dead_code)]
    pub fn available(&self, app: &App) -> bool {
        self.lib(&app.paths).is_ok()
    }

    /// Current playback state.
    pub fn status(&self) -> PlayerStatus {
        if let Some(n) = self.native.lock().unwrap().as_ref() {
            return n.status();
        }
        match self.current.lock().unwrap().as_ref() {
            Some(a) => a.status.lock().unwrap().clone(),
            None => PlayerStatus::default(),
        }
    }

    /// Stop playback (reports the position). Returns false if nothing was playing.
    /// Blocks until the session has exited (max ~5 s).
    pub fn stop(&self) -> bool {
        let native = self.native.lock().unwrap().clone();
        if let Some(n) = native {
            n.stop(STOP_WAIT);
            self.clear_session(n.id);
            return true;
        }
        let cur = self.current.lock().unwrap().clone();
        let Some(a) = cur else { return false };
        a.quit();
        if !a.wait(STOP_WAIT) {
            tracing::warn!("player: session {} did not stop in time", a.id);
        }
        self.clear_session(a.id);
        true
    }

    /// Stop playback cleanly when the app exits. Safe to call when idle.
    pub fn shutdown(&self) {
        self.stop();
    }

    #[allow(dead_code)]
    pub fn toggle_pause(&self) -> Result<()> {
        self.active()?.mpv.command(&["cycle", "pause"])
    }

    #[allow(dead_code)]
    pub fn set_paused(&self, paused: bool) -> Result<()> {
        self.active()?
            .mpv
            .set_property("pause", if paused { "yes" } else { "no" })
    }

    /// Seek to an absolute position.
    #[allow(dead_code)]
    pub fn seek_to(&self, position_ms: i64) -> Result<()> {
        let secs = format!("{:.3}", position_ms.max(0) as f64 / 1000.0);
        self.active()?.mpv.command(&["seek", &secs, "absolute"])
    }

    /// Seek relative to the current position (negative = back).
    #[allow(dead_code)]
    pub fn seek_by(&self, delta_ms: i64) -> Result<()> {
        let secs = format!("{:.3}", delta_ms as f64 / 1000.0);
        self.active()?.mpv.command(&["seek", &secs, "relative"])
    }

    /// libmpv status + installer progress.
    pub fn libmpv_status(&self, app: &App) -> LibmpvStatus {
        let lib = self.lib(&app.paths);
        LibmpvStatus {
            available: lib.is_ok(),
            path: lib
                .as_ref()
                .ok()
                .map(|l| l.path.to_string_lossy().into_owned()),
            error: lib.err().map(|e| format!("{e:#}")),
            install_dir: app.paths.lib_dir().to_string_lossy().into_owned(),
            install: self.install_status(),
        }
    }

    /// Progress of a running/finished `install_libmpv`.
    pub fn install_status(&self) -> InstallStatus {
        self.install.lock().unwrap().clone()
    }

    /// Download the latest libmpv (shinchiro mpv-winbuild-cmake) into `paths.lib_dir()`.
    /// Progress via `install_status()`; emits a Notice when done.
    pub async fn install_libmpv(&self, app: &Arc<App>) -> Result<PathBuf> {
        if self.installing.swap(true, Ordering::SeqCst) {
            bail!("libmpv download already in progress");
        }
        let res = install::download_libmpv(
            &app.paths.lib_dir(),
            &app.paths.cache_dir(),
            self.install.clone(),
        )
        .await;
        self.installing.store(false, Ordering::SeqCst);
        match &res {
            Ok(p) => {
                *self.lib_error.lock().unwrap() = None;
                tracing::info!("libmpv installed to {}", p.display());
                app.notice("info", "Built-in player installed.");
            }
            Err(e) => {
                let msg = format!("{e:#}");
                {
                    let mut st = self.install.lock().unwrap();
                    st.state = InstallState::Failed;
                    st.error = Some(msg.clone());
                }
                tracing::warn!("libmpv install failed: {msg}");
                app.notice(
                    "error",
                    format!("Installing the built-in player failed: {msg}"),
                );
            }
        }
        res
    }

    // ---------- internals ----------

    fn active(&self) -> Result<Arc<Active>> {
        self.current
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("nothing is playing"))
    }

    fn clear_session(&self, id: u64) {
        {
            let mut n = self.native.lock().unwrap();
            if n.as_ref().is_some_and(|s| s.id == id) {
                *n = None;
            }
        }
        let mut cur = self.current.lock().unwrap();
        if cur.as_ref().is_some_and(|a| a.id == id) {
            *cur = None;
        }
    }

    /// Event from the platform player (see `native`). Call it from one worker thread per app,
    /// in order, not from the OS UI thread: an end-of-episode event may block for a few
    /// seconds while the next episode is looked up. Events for other sessions are ignored.
    pub fn native_event(&self, session_id: u64, ev: native::NativePlayerEvent) {
        let s = self.native.lock().unwrap().clone();
        match s {
            Some(s) if s.id == session_id => s.on_event(ev),
            _ => tracing::debug!("player: event for inactive session {session_id}: {ev:?}"),
        }
    }

    /// Pause/resume the platform player (no-op error when nothing plays there).
    pub fn native_set_paused(&self, paused: bool) -> Result<()> {
        let s = self.native.lock().unwrap().clone();
        let s = s.ok_or_else(|| anyhow!("nothing is playing"))?;
        s.backend().set_paused(s.id, paused)
    }

    /// Play on the platform player: same request building and watch logic as mpv.
    fn play_native(
        &self,
        app: &Arc<App>,
        np: Arc<dyn native::NativePlayer>,
        r: &ItemRef,
        from_start: bool,
        mode: Mode,
    ) -> Result<()> {
        np.available()?;
        let settings = app.settings();
        let local = match mode {
            Mode::Auto => app.db.item(r)?.filter(has_local_file),
            Mode::Stream => None,
        };
        let rt = self.runtime();
        let req = match local {
            Some(item) => local_request(app, &settings, item, from_start)?,
            None => {
                let rt = rt
                    .clone()
                    .ok_or_else(|| anyhow!("no async runtime available for streaming"))?;
                fetch_stream_request(app, &rt, &settings, r, from_start)?
            }
        };
        self.stop();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let reporter = Arc::new(AppReporter {
            app: app.clone(),
            rt,
            prefetch: Mutex::new(None),
        });
        tracing::info!(
            "player: playing {} ({}) on {} from {} ms",
            req.item.display_name(),
            req.source.as_str(),
            np.name(),
            req.start_ms
        );
        let mut slot = self.native.lock().unwrap();
        let s = native::NativeSession::start(
            id,
            np,
            reporter,
            req,
            settings.audio_languages.clone(),
        )?;
        *slot = Some(s);
        Ok(())
    }

    fn lib(&self, paths: &Paths) -> Result<Arc<MpvLib>> {
        let mut lib = self.lib.lock().unwrap();
        if let Some(l) = lib.as_ref() {
            return Ok(l.clone());
        }
        if let Some((at, err)) = self.lib_error.lock().unwrap().as_ref() {
            if at.elapsed() < LIB_RETRY {
                return Err(anyhow!("{err}"));
            }
        }
        match MpvLib::find(&lib_search_dirs(paths)) {
            Ok(l) => {
                tracing::info!(
                    "libmpv loaded from {} (client API {:#x})",
                    l.path.display(),
                    l.api_version
                );
                *lib = Some(l.clone());
                Ok(l)
            }
            Err(e) => {
                *self.lib_error.lock().unwrap() = Some((Instant::now(), format!("{e:#}")));
                Err(e)
            }
        }
    }

    fn runtime(&self) -> Option<tokio::runtime::Handle> {
        let mut rt = self.rt.lock().unwrap();
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            *rt = Some(h);
        }
        rt.clone()
    }

    /// `play`/`stream` with extra mpv options appended (used by tests for vo=null etc.).
    fn play_with(
        &self,
        app: &Arc<App>,
        r: &ItemRef,
        from_start: bool,
        mode: Mode,
        extra: &[(&str, &str)],
    ) -> Result<()> {
        let _guard = self.play_lock.lock().unwrap();
        if let Some(np) = app.platform.native_player() {
            return self.play_native(app, np, r, from_start, mode);
        }
        let settings = app.settings();
        let local = match mode {
            Mode::Auto => app.db.item(r)?.filter(has_local_file),
            Mode::Stream => None,
        };
        let lib = self.lib(&app.paths);
        let rt = self.runtime();

        let req = match local {
            Some(item) => {
                let req = local_request(app, &settings, item, from_start)?;
                if let Err(e) = &lib {
                    self.stop();
                    return open_external(app, &req.path, e);
                }
                req
            }
            None => {
                if let Err(e) = &lib {
                    bail!("streaming needs the built-in player (libmpv): install it in Settings ({e:#})");
                }
                let rt = rt
                    .clone()
                    .ok_or_else(|| anyhow!("no async runtime available for streaming"))?;
                fetch_stream_request(app, &rt, &settings, r, from_start)?
            }
        };
        let lib = lib?;
        self.stop();

        let mut opts = base_options(&app.paths, &settings);
        opts.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let reporter = Arc::new(AppReporter {
            app: app.clone(),
            rt: rt.clone(),
            prefetch: Mutex::new(None),
        });
        tracing::info!(
            "player: playing {} ({}) from {} ms",
            req.item.display_name(),
            req.source.as_str(),
            req.start_ms
        );
        // Hold the slot while starting so a session that ends instantly can't clear it before
        // it is stored.
        let mut cur = self.current.lock().unwrap();
        let active = session::start(&lib, &opts, req, reporter, id, rt)?;
        *cur = Some(Arc::new(active));
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Local file if downloaded, else stream.
    Auto,
    #[allow(dead_code)]
    Stream,
}

fn has_local_file(i: &Item) -> bool {
    i.local_path
        .as_deref()
        .is_some_and(|p| p.contains("://") || Path::new(p).is_file())
}

fn open_external(app: &App, path: &str, why: &anyhow::Error) -> Result<()> {
    tracing::info!("player: libmpv unavailable ({why:#}); opening {path} externally");
    app.platform
        .open_path(Path::new(path))
        .map_err(|e| anyhow!("opening {path}: {e:#}"))?;
    app.notice(
        "warning",
        "Opened in the system default player: playback progress won't be tracked. \
         Install the built-in player in Settings.",
    );
    Ok(())
}

/// Run a future on the runtime and wait for it from a blocking (non-async) context.
/// Works from any thread, including spawn_blocking threads and the tray thread.
fn run_async<T: Send + 'static>(
    rt: &tokio::runtime::Handle,
    fut: impl std::future::Future<Output = Result<T>> + Send + 'static,
    timeout: Duration,
) -> Result<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    let task = rt.spawn(async move {
        let _ = tx.send(fut.await);
    });
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => {
            task.abort();
            bail!("timed out waiting for the server")
        }
    }
}

/// Connect to the item's server, fetch details and build a stream request.
fn fetch_stream_request(
    app: &Arc<App>,
    rt: &tokio::runtime::Handle,
    settings: &Settings,
    r: &ItemRef,
    from_start: bool,
) -> Result<PlayRequest> {
    let (a, sid, rk) = (app.clone(), r.server_id.clone(), r.rating_key.clone());
    let (conn, details) = run_async(
        rt,
        async move {
            let conn = a.plex.connect(&sid).await?;
            let details = conn.details(&rk).await?;
            Ok((conn, details))
        },
        STREAM_SETUP_TIMEOUT,
    )?;
    stream_request(app, settings, &conn, details, from_start)
}

/// Build a stream request and record the item's metadata in the db (keeps any local_path).
fn stream_request(
    app: &App,
    settings: &Settings,
    conn: &ServerConn,
    details: ItemDetails,
    from_start: bool,
) -> Result<PlayRequest> {
    let r = details.item.item_ref();
    let mut meta = details.item.clone();
    meta.local_path = None; // upsert never clears an existing local_path
    app.db.upsert_item(&meta)?;
    let local_ws = app.db.watch_state(&r)?;
    let local_subs = app.db.subtitles(&r).unwrap_or_default();
    let mut req = stream_request_parts(
        conn,
        details,
        local_ws.as_ref(),
        &local_subs,
        &settings.subtitle_languages,
        from_start,
    )?;
    req.watched_threshold = settings.watched_threshold;
    Ok(req)
}

/// Pure part of `stream_request` (no db access; used by the live test too).
fn stream_request_parts(
    conn: &ServerConn,
    details: ItemDetails,
    local_ws: Option<&WatchState>,
    local_subs: &[Subtitle],
    sub_prefs: &[String],
    from_start: bool,
) -> Result<PlayRequest> {
    let item = details.item;
    let part_key = item
        .part_key
        .clone()
        .ok_or_else(|| anyhow!("{} has no playable file on the server", item.display_name()))?;
    // Newer of local and remote watch state (same merge rules as the sync service).
    let ws = crate::sync::merge::effective(
        &item.server_id,
        local_ws,
        Some(&details.remote_watch),
        now_ms(),
    );
    let start_ms = logic::resume_offset_ms(ws.as_ref(), item.duration_ms, from_start);
    let mut subs: Vec<SubSpec> = local_subs.iter().map(SubSpec::from_local).collect();
    subs.extend(logic::plex_sub_specs(&conn.base_url, &details.streams));
    Ok(PlayRequest {
        path: logic::stream_url(&conn.base_url, &part_key),
        source: Source::Stream,
        headers: Some(logic::http_header_fields(
            &conn.token,
            &conn.client_id,
            crate::plex::PRODUCT,
        )),
        item,
        start_ms,
        subs,
        sub_prefs: sub_prefs.to_vec(),
        osd: None,
        watched_threshold: Settings::default().watched_threshold,
    })
}

/// Download libmpv into `paths.lib_dir()` (see `Player::install_libmpv`).
#[allow(dead_code)]
pub async fn install_libmpv(app: &Arc<App>) -> Result<PathBuf> {
    app.player.install_libmpv(app).await
}

fn lib_search_dirs(paths: &Paths) -> Vec<PathBuf> {
    let mut dirs = vec![paths.exe_dir.clone(), paths.lib_dir()];
    if let Some(d) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        // Tests run from target/<profile>/deps; the dev DLL lives in target/<profile>.
        if d.file_name().is_some_and(|n| n == "deps") {
            if let Some(p) = d.parent() {
                dirs.push(p.to_path_buf());
            }
        }
        dirs.push(d);
    }
    dirs.dedup();
    dirs
}

/// Build what to play for a downloaded `item`: resume point, sidecar subtitles, languages.
fn local_request(
    app: &App,
    settings: &Settings,
    item: Item,
    from_start: bool,
) -> Result<PlayRequest> {
    let r = item.item_ref();
    let path = item
        .local_path
        .clone()
        .ok_or_else(|| anyhow!("not downloaded"))?;
    let ws = app.db.watch_state(&r)?;
    let start_ms = logic::resume_offset_ms(ws.as_ref(), item.duration_ms, from_start);
    let subs = app
        .db
        .subtitles(&r)
        .unwrap_or_default()
        .iter()
        .map(SubSpec::from_local)
        .collect();
    Ok(PlayRequest {
        item,
        path,
        source: Source::Local,
        headers: None,
        start_ms,
        subs,
        sub_prefs: settings.subtitle_languages.clone(),
        osd: None,
        watched_threshold: settings.watched_threshold,
    })
}

const DEFAULT_MPV_CONF: &str = "\
# mpv settings for the Plex Offline built-in player.
# Options: https://mpv.io/manual/stable/  (one option per line, without the leading --)
# Key bindings go in input.conf in this folder. Restart playback to apply changes.
#
#volume=80
#sub-font-size=40
#sub-scale=1.0
#hwdec=no
";

/// mpv options for normal (windowed) playback.
fn base_options(paths: &Paths, settings: &Settings) -> Vec<(String, String)> {
    let config_dir = paths.data_dir.join("mpv");
    let mut config = "no";
    if std::fs::create_dir_all(&config_dir).is_ok() {
        let conf = config_dir.join("mpv.conf");
        if !conf.exists() {
            let _ = std::fs::write(&conf, DEFAULT_MPV_CONF);
        }
        config = "yes";
    }
    let screenshots = dirs::picture_dir()
        .map(|p| p.join("Plex Offline"))
        .unwrap_or_else(|| paths.data_dir.join("screenshots"));
    let mut o: Vec<(String, String)> = vec![
        (
            "config-dir".into(),
            config_dir.to_string_lossy().into_owned(),
        ),
        ("config".into(), config.into()),
        ("vo".into(), "gpu-next,gpu".into()),
        ("hwdec".into(), "auto-safe".into()),
        ("osc".into(), "yes".into()),
        ("input-default-bindings".into(), "yes".into()),
        ("input-vo-keyboard".into(), "yes".into()),
        ("input-media-keys".into(), "yes".into()),
        ("keep-open".into(), "no".into()),
        // We decide what happens after a file ends (autoplay or quit), so keep the core alive.
        ("idle".into(), "yes".into()),
        ("force-window".into(), "yes".into()),
        ("title".into(), "Plex Offline".into()),
        ("sub-auto".into(), "fuzzy".into()),
        ("save-position-on-quit".into(), "no".into()),
        ("resume-playback".into(), "no".into()),
        (
            "screenshot-directory".into(),
            screenshots.to_string_lossy().into_owned(),
        ),
        ("ytdl".into(), "no".into()),
        ("autofit-larger".into(), "90%x90%".into()),
    ];
    let slang = logic::lang_option(&settings.subtitle_languages);
    if !slang.is_empty() {
        o.push(("slang".into(), slang));
    }
    let alang = logic::lang_option(&settings.audio_languages);
    if !alang.is_empty() {
        o.push(("alang".into(), alang));
    }
    o
}

/// Connects a session to the app: sync service, events, autoplay.
struct AppReporter {
    app: Arc<App>,
    rt: Option<tokio::runtime::Handle>,
    /// Next-episode decision computed in the background: (finished rating key, result).
    prefetch: Mutex<Option<(String, std::sync::mpsc::Receiver<Option<PlayRequest>>)>>,
}

/// Decide what plays after `finished` (an episode): the next episode in server order (local file
/// if downloaded, else streamed). If the server is offline (known offline, or the lookup fails
/// within `timeout`), the next downloaded episode, with an OSD note if episodes were skipped.
fn compute_next(
    app: &Arc<App>,
    rt: Option<&tokio::runtime::Handle>,
    finished: &Item,
    timeout: Duration,
) -> Option<PlayRequest> {
    let settings = app.settings();
    if finished.kind != ItemKind::Episode {
        return None;
    }
    let show = finished.show_rating_key.clone()?;
    let known_offline = app.sync.server_online(&finished.server_id) == Some(false);
    if let (Some(rt), false) = (rt, known_offline) {
        let (a, sid, show2) = (app.clone(), finished.server_id.clone(), show.clone());
        let looked_up = run_async(
            rt,
            async move {
                let conn = a.plex.connect(&sid).await?;
                let eps = conn.show_episodes(&show2).await?;
                Ok((conn, eps))
            },
            timeout,
        );
        match looked_up {
            Ok((conn, eps)) => {
                let Some(next) = logic::next_entry(&eps, finished) else {
                    return None; // last episode of the show
                };
                let r = ItemRef {
                    server_id: finished.server_id.clone(),
                    rating_key: next.rating_key.clone(),
                };
                if let Ok(Some(item)) = app.db.item(&r) {
                    if has_local_file(&item) {
                        return local_request(app, &settings, item, false).ok();
                    }
                }
                let (c2, rk) = (conn.clone(), r.rating_key.clone());
                match run_async(rt, async move { c2.details(&rk).await }, timeout)
                    .and_then(|d| stream_request(app, &settings, &conn, d, false))
                {
                    Ok(req) => return Some(req),
                    Err(e) => {
                        tracing::warn!("player: autoplay stream failed ({e:#}); trying local")
                    }
                }
            }
            Err(e) => {
                tracing::info!("player: next-episode lookup failed ({e:#}); using local list")
            }
        }
    }
    // Offline: next downloaded episode, telling the user about skipped ones.
    let items = app.db.show_items(&finished.server_id, &show).ok()?;
    let (next, skipped) = logic::offline_next(&items, finished, |p| Path::new(p).is_file())?;
    let osd = skipped.map(|sk| {
        format!(
            "{} not downloaded \u{2014} playing {}",
            logic::episode_code(sk),
            logic::short_episode_name(next)
        )
    });
    match local_request(app, &settings, next.clone(), false) {
        Ok(mut r) => {
            r.osd = osd;
            Some(r)
        }
        Err(e) => {
            tracing::warn!("player: autoplay: {e:#}");
            None
        }
    }
}

impl Reporter for AppReporter {
    fn progress(&self, r: &ItemRef, pos_ms: i64, dur_ms: i64, paused: bool) {
        if let Err(e) = self
            .app
            .sync
            .record_progress(&self.app, r, pos_ms, dur_ms, paused)
        {
            tracing::warn!("player: record_progress failed: {e:#}");
        }
    }
    fn stopped(&self, r: &ItemRef, pos_ms: i64, dur_ms: i64) {
        tracing::info!(
            "player: stopped {}/{} at {pos_ms}/{dur_ms} ms",
            r.server_id,
            r.rating_key
        );
        if let Err(e) = self.app.sync.record_stop(&self.app, r, pos_ms, dur_ms) {
            tracing::warn!("player: record_stop failed: {e:#}");
        }
    }
    fn state(&self, st: &PlayerStatus) {
        self.app.emit(AppEvent::PlayerStateChanged {
            playing: st.playing.clone(),
            position_ms: st.position_ms,
            paused: st.paused,
        });
    }
    fn notice(&self, level: &str, msg: String) {
        self.app.notice(level, msg);
    }
    fn prefetch(&self, current: &PlayRequest) {
        if !self.app.settings().autoplay_next || current.item.kind != ItemKind::Episode {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        *self.prefetch.lock().unwrap() = Some((current.item.rating_key.clone(), rx));
        let (app, rt, item) = (self.app.clone(), self.rt.clone(), current.item.clone());
        let job = move || {
            let next = compute_next(&app, rt.as_ref(), &item, PREFETCH_LOOKUP_TIMEOUT);
            tracing::debug!(
                "player: prefetched next: {:?}",
                next.as_ref().map(|n| n.item.display_name())
            );
            let _ = tx.send(next);
        };
        let spawned = match &self.rt {
            Some(h) => {
                h.spawn_blocking(job);
                true
            }
            None => std::thread::Builder::new()
                .name("player-prefetch".into())
                .spawn(job)
                .is_ok(),
        };
        if !spawned {
            *self.prefetch.lock().unwrap() = None;
        }
    }
    fn next(&self, finished: &PlayRequest) -> Option<PlayRequest> {
        if !self.app.settings().autoplay_next {
            return None;
        }
        let pre = self.prefetch.lock().unwrap().take();
        if let Some((rk, rx)) = pre {
            if rk == finished.item.rating_key {
                if let Ok(next) = rx.recv_timeout(PREFETCH_WAIT) {
                    return next;
                }
                tracing::info!("player: prefetch not ready; looking up next episode now");
            }
        }
        compute_next(
            &self.app,
            self.rt.as_ref(),
            &finished.item,
            NEXT_LOOKUP_TIMEOUT,
        )
    }
    fn shutting_down(&self) -> bool {
        self.app.shutdown.is_cancelled()
    }
    fn finished(&self, session_id: u64) {
        self.app.player.clear_session(session_id);
    }
}

#[cfg(test)]
mod tests;
