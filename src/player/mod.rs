//! Built-in player: libmpv loaded at runtime (`libmpv-2.dll` / `mpv-2.dll`), one playback at a
//! time on a dedicated thread, progress reported to `app.sync`. Without libmpv, files open in the
//! system default player (no progress tracking).
pub mod install;
mod logic;
pub mod mpv;
mod session;

use crate::app::{App, Paths};
use crate::model::{AppEvent, Item, ItemRef, Settings};
use anyhow::{anyhow, bail, Result};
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

/// Current playback state, for the UI.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PlayerStatus {
    /// True while the built-in player is running.
    pub active: bool,
    /// "mpv" (built-in) or "external" (system default player, not tracked); None when idle.
    pub backend: Option<String>,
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

    /// Play a downloaded item (resumes from local watch state unless `from_start`).
    /// Replaces any current playback (its position is reported first). Blocks briefly (up to a
    /// few seconds while the previous session stops); call from `spawn_blocking` in async code.
    pub fn play(&self, app: &Arc<App>, r: &ItemRef, from_start: bool) -> Result<()> {
        self.play_with(app, r, from_start, &[])
    }

    /// True if libmpv can be loaded.
    pub fn available(&self, app: &App) -> bool {
        self.lib(&app.paths).is_ok()
    }

    /// Current playback state.
    pub fn status(&self) -> PlayerStatus {
        match self.current.lock().unwrap().as_ref() {
            Some(a) => a.status.lock().unwrap().clone(),
            None => PlayerStatus::default(),
        }
    }

    /// Stop playback (reports the position). Returns false if nothing was playing.
    /// Blocks until the session has exited (max ~5 s).
    pub fn stop(&self) -> bool {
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

    pub fn toggle_pause(&self) -> Result<()> {
        self.active()?.mpv.command(&["cycle", "pause"])
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        self.active()?
            .mpv
            .set_property("pause", if paused { "yes" } else { "no" })
    }

    /// Seek to an absolute position.
    pub fn seek_to(&self, position_ms: i64) -> Result<()> {
        let secs = format!("{:.3}", position_ms.max(0) as f64 / 1000.0);
        self.active()?.mpv.command(&["seek", &secs, "absolute"])
    }

    /// Seek relative to the current position (negative = back).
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
        let mut cur = self.current.lock().unwrap();
        if cur.as_ref().is_some_and(|a| a.id == id) {
            *cur = None;
        }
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

    /// `play` with extra mpv options appended (used by tests for vo=null etc.).
    fn play_with(
        &self,
        app: &Arc<App>,
        r: &ItemRef,
        from_start: bool,
        extra: &[(&str, &str)],
    ) -> Result<()> {
        let _guard = self.play_lock.lock().unwrap();
        let item = app
            .db
            .item(r)?
            .ok_or_else(|| anyhow!("unknown item {}/{}", r.server_id, r.rating_key))?;
        let path = item
            .local_path
            .clone()
            .ok_or_else(|| anyhow!("{} is not downloaded", item.display_name()))?;
        if !path.contains("://") && !Path::new(&path).is_file() {
            bail!("file missing: {path}");
        }
        let settings = app.settings();
        let req = build_request(app, &settings, item, from_start)?;
        self.stop();

        let lib = match self.lib(&app.paths) {
            Ok(l) => l,
            Err(e) => {
                tracing::info!("player: libmpv unavailable ({e:#}); opening {path} externally");
                open::that_detached(&path).map_err(|e| anyhow!("opening {path}: {e}"))?;
                app.notice(
                    "warning",
                    "Opened in the system default player: playback progress won't be tracked. \
                     Install the built-in player in Settings.",
                );
                return Ok(());
            }
        };

        let mut opts = base_options(&app.paths, &settings);
        opts.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let reporter = Arc::new(AppReporter { app: app.clone() });
        tracing::info!(
            "player: playing {} from {} ms",
            req.item.display_name(),
            req.start_ms
        );
        let rt = self.runtime();
        // Hold the slot while starting so a session that ends instantly can't clear it before
        // it is stored.
        let mut cur = self.current.lock().unwrap();
        let active = session::start(&lib, &opts, req, reporter, id, rt)?;
        *cur = Some(Arc::new(active));
        Ok(())
    }
}

/// Download libmpv into `paths.lib_dir()` (see `Player::install_libmpv`).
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

/// Build what to play for `item`: resume point, sidecar subtitles, language preferences.
fn build_request(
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
    let subs = app.db.subtitles(&r).unwrap_or_default();
    Ok(PlayRequest {
        item,
        path,
        start_ms,
        subs,
        sub_prefs: settings.subtitle_languages.clone(),
        osd: None,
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
    fn next(&self, finished: &Item) -> Option<PlayRequest> {
        let settings = self.app.settings();
        if !settings.autoplay_next {
            return None;
        }
        let show = finished.show_rating_key.as_deref()?;
        let items = self.app.db.show_items(&finished.server_id, show).ok()?;
        let next = logic::next_episode(&items, finished, |p| Path::new(p).is_file())?.clone();
        match build_request(&self.app, &settings, next, false) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!("player: autoplay: {e:#}");
                None
            }
        }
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
