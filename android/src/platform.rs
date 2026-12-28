//! `Platform` implementation for Android. Most calls go to Kotlin through [`crate::bridge`].
use crate::bridge;
use anyhow::Result;
use plex_offline_core::app::platform::{
    DownloadActivity, Features, Notification, Platform, PowerStatus,
};
use plex_offline_core::player::native::{NativePlayRequest, NativePlayer};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use tauri::AppHandle;

/// Set once Tauri runs (the core may start earlier, headless, from the download job).
static HANDLE: OnceLock<AppHandle> = OnceLock::new();

pub fn set_handle(h: AppHandle) {
    let _ = HANDLE.set(h);
}

pub struct AndroidPlatform;

/// Open an https URL in the system browser: the Tauri opener when the UI runs, else (or if it
/// fails) a plain VIEW intent from the application context.
pub fn open_external(url: &str) {
    use tauri_plugin_opener::OpenerExt;
    if let Some(h) = HANDLE.get() {
        match h.opener().open_url(url, None::<&str>) {
            Ok(()) => return,
            Err(e) => tracing::warn!("opener failed ({e}); using an intent"),
        }
    }
    if let Err(e) = bridge::open_url(url) {
        tracing::warn!("cannot open {url}: {e:#}");
    }
}

impl Platform for AndroidPlatform {
    fn update_target(&self) -> plex_offline_core::app::update::Target {
        use plex_offline_core::app::update::Target;
        if !cfg!(debug_assertions) {
            Target::Android
        } else if option_env!("PLEX_OFFLINE_PREVIEW") == Some("1") {
            Target::AndroidPreview
        } else {
            // Regular debug builds share the app ID but use a different signing key.
            Target::Unsupported
        }
    }
    fn regular_version(&self) -> Option<String> {
        bridge::regular_version()
    }
    fn kind(&self) -> &'static str {
        "android"
    }
    fn features(&self) -> Features {
        Features {
            tray: false,
            folder_picker: false,
            autostart: false,
            libmpv_install: false,
            keep_awake: false,
            open_folders: false,
            choose_media_dir: false,
            wifi_only: true,
            open_ui_on_start: false,
            web_port: false,
            open_url_via_api: true,
            background_jobs: true,
            battery_settings: true,
            self_update: self.update_target() == plex_offline_core::app::update::Target::Android,
        }
    }
    fn notify(&self, n: &Notification) -> bool {
        bridge::notify(n)
    }
    fn wants_activity(&self) -> bool {
        true
    }
    fn download_activity(&self, a: &DownloadActivity) -> bool {
        bridge::download_activity(a)
    }
    fn open_url(&self, url: &str) -> Result<()> {
        open_external(url);
        Ok(())
    }
    fn open_video_library(&self) -> Result<()> {
        bridge::open_video_library()
    }
    fn open_path(&self, path: &Path) -> Result<()> {
        anyhow::bail!(
            "opening {} is not supported on Android (use a file manager: Android/data/app.plexoffline)",
            path.display()
        )
    }
    fn native_player(&self) -> Option<Arc<dyn NativePlayer>> {
        Some(Arc::new(AndroidPlayer))
    }
    fn video_diagnostics(&self) -> Option<String> {
        bridge::video_diagnostics()
    }
    fn settings_changed(&self, s: &plex_offline_core::model::Settings) {
        bridge::background_config_changed(&bridge::background_config_json(s));
    }
    fn power_status(&self) -> Option<PowerStatus> {
        bridge::power_status()
    }
    fn open_battery_settings(&self) -> Result<()> {
        bridge::open_battery_settings()
    }
    fn install_package(&self, path: &Path) -> Result<()> {
        bridge::install_apk(
            path,
            self.update_target() == plex_offline_core::app::update::Target::AndroidPreview,
        )
    }
}

/// The Media3 (ExoPlayer) player lives in Kotlin (`NativeBridge.player*` → `PlayerBridge`,
/// `PlayerActivity`); its events come back through `bridge::nativeOnPlayerEvent`.
pub struct AndroidPlayer;

impl NativePlayer for AndroidPlayer {
    fn name(&self) -> &'static str {
        "media3"
    }
    fn available(&self) -> Result<()> {
        match bridge::player_unavailable_reason() {
            None => Ok(()),
            Some(why) => anyhow::bail!("{why}"),
        }
    }
    fn play(&self, req: &NativePlayRequest) -> Result<()> {
        bridge::player_play(&serde_json::to_string(req)?)
    }
    fn stop(&self, session_id: u64) {
        if let Err(e) = bridge::player_command(session_id, "stop", 0) {
            tracing::warn!("player stop: {e:#}");
        }
    }
    fn set_paused(&self, session_id: u64, paused: bool) -> Result<()> {
        bridge::player_command(session_id, if paused { "pause" } else { "resume" }, 0)
    }
    fn seek(&self, session_id: u64, position_ms: i64) -> Result<()> {
        bridge::player_command(session_id, "seek", position_ms)
    }
    fn closed(&self, session_id: u64) {
        if let Err(e) = bridge::player_command(session_id, "close", 0) {
            tracing::warn!("player close: {e:#}");
        }
    }
}
