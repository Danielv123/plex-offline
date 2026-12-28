//! OS integration seam. The core never calls OS-specific APIs for user-facing integration
//! directly: it goes through the [`Platform`] object injected into [`App`](super::App).
//!
//! - Windows desktop: [`DesktopPlatform`] (tray balloons, folder picker, Run-key autostart,
//!   Explorer/browser via `open`). Keep-awake stays on its own thread (`system::spawn_keep_awake`)
//!   because `SetThreadExecutionState` is per thread.
//! - Android: implemented by the app shell in `android/` (foreground job/service, notifications,
//!   Custom Tab sign-in, native player).
//! - Anything else (tests on non-Windows hosts, headless): [`HeadlessPlatform`].
//!
//! Low-level file system differences (free space, no-replace rename, positioned writes) are
//! plain `cfg` functions instead (see `system::free_space`, `download::transfer`).
use crate::player::native::NativePlayer;
use anyhow::Result;
use serde::Serialize;
use std::path::Path;
use std::sync::Arc;

/// Which optional features exist on this platform (the UI hides the others).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Features {
    /// A tray icon with a menu exists.
    pub tray: bool,
    /// `POST /api/pick-folder` opens a native folder picker.
    pub folder_picker: bool,
    /// "Start with Windows".
    pub autostart: bool,
    /// The built-in libmpv player can be downloaded/installed from Settings.
    pub libmpv_install: bool,
    /// "Keep the PC awake while downloading".
    pub keep_awake: bool,
    /// "Open media folder" / "Open log folder" work.
    pub open_folders: bool,
    /// The media folder may be changed freely.
    pub choose_media_dir: bool,
    /// "Download on Wi-Fi only" is meaningful (the platform reports metered networks).
    pub wifi_only: bool,
    /// "Open the UI in the browser at startup".
    pub open_ui_on_start: bool,
    /// The web UI port is user-configurable (desktop: bookmarkable URL).
    pub web_port: bool,
    /// Links to external sites (plex.tv sign-in) must be opened through `POST /api/open-url`
    /// (the UI runs inside an app webview, not a browser tab).
    pub open_url_via_api: bool,
    /// Downloads/sync also run from OS-scheduled background jobs: the settings
    /// `background_sync_hours` and `background_charging_only` are meaningful.
    pub background_jobs: bool,
    /// `POST /api/battery-settings` can open the OS battery-optimization page and
    /// `/api/platform` reports `power`.
    pub battery_settings: bool,
    /// Settings → App updates can install a newer CI build (`app::update`).
    pub self_update: bool,
}

/// Power/background restrictions that affect background downloads (Android).
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct PowerStatus {
    /// The app is exempt from battery optimizations (it may start its foreground download
    /// service from the background and is less affected by Doze/App Standby).
    pub ignoring_battery_optimizations: bool,
    /// The user restricted the app's background activity (Android 9+ "Restricted"): background
    /// jobs barely run.
    pub background_restricted: bool,
    /// Battery saver is on.
    pub power_save_mode: bool,
    /// The device is in Doze (idle) right now.
    pub device_idle: bool,
}

/// Snapshot of download activity, pushed to the platform (foreground service notification).
#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct DownloadActivity {
    /// Something is downloading or waiting to download (the background job should run).
    pub active: bool,
    pub downloading: u32,
    pub queued: u32,
    /// 1-based index of the current download within this batch ("Downloading 2 of 5").
    pub batch_index: u32,
    pub batch_total: u32,
    /// Title of the (first) running download.
    pub title: Option<String>,
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub speed_bps: u64,
    /// Why nothing is transferring although downloads are waiting (e.g. "Waiting for Wi-Fi").
    pub blocked: Option<String>,
    /// Nothing is transferring and nothing can start until the network changes (no network, or
    /// Wi-Fi only on a metered one): the platform should not keep foreground work (wake/Wi-Fi
    /// locks) alive for it, but wait for a suitable network instead.
    pub waiting_network: bool,
    /// Nothing is transferring and every queued download waits for a retry backoff (server
    /// offline, errors): seconds until the earliest may start.
    pub retry_in_secs: Option<u64>,
}

/// A user notification (download finished/failed, subtitles ready).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Notification {
    pub title: String,
    pub text: String,
    pub warning: bool,
}

/// OS hooks used by the core. Every method must be cheap or non-blocking unless documented.
pub trait Platform: Send + Sync + 'static {
    /// "windows", "android", "headless".
    fn kind(&self) -> &'static str;
    fn features(&self) -> Features;
    /// An update may require a separate installation or an external installer.
    fn update_target(&self) -> super::update::Target {
        super::update::Target::Unsupported
    }
    /// The release app has a separate library and version alongside Android Preview.
    fn regular_version(&self) -> Option<String> {
        None
    }
    /// Recheck the paired removable drive before writing or publishing a TV kit.
    fn update_drive(&self, _db: &crate::db::Db) -> Result<std::path::PathBuf> {
        anyhow::bail!("No update drive on this platform")
    }
    /// Some shells require a particular removable volume. A different disk can
    /// reuse its mount point, so directory existence alone is insufficient.
    fn media_available(&self) -> bool {
        true
    }
    /// Show a notification. Returns false if it could not be shown.
    fn notify(&self, n: &Notification) -> bool;
    /// Called by the activity monitor when the download activity changes (at most every ~2 s)
    /// and periodically (heartbeat) if `wants_activity()` is true. Android starts/updates/stops
    /// its background job here. Returns false if the platform could not take it yet (it is
    /// sent again on the next tick).
    fn download_activity(&self, _a: &DownloadActivity) -> bool {
        true
    }
    /// Whether to run the activity monitor at all.
    fn wants_activity(&self) -> bool {
        false
    }
    /// Open an http(s) URL in the user's browser.
    fn open_url(&self, url: &str) -> Result<()>;
    /// Open the native video library. This accepts no URL or intent from the UI.
    fn open_video_library(&self) -> Result<()> {
        anyhow::bail!("Video downloads are available on Android")
    }
    /// Open a folder/file with the OS (Explorer, default player). Blocking.
    fn open_path(&self, path: &Path) -> Result<()>;
    /// Native folder picker; None when cancelled. Blocking.
    fn pick_folder(&self, _initial: Option<&str>, _title: &str) -> Result<Option<String>> {
        anyhow::bail!("a folder picker is not available on this platform")
    }
    /// Start with the OS (desktop only).
    fn set_autostart(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    /// A platform player used instead of libmpv (Android: Media3). None = use libmpv.
    fn native_player(&self) -> Option<Arc<dyn NativePlayer>> {
        None
    }
    /// Fixed diagnostic labels and status codes only. No accounts or media URLs.
    fn video_diagnostics(&self) -> Option<String> {
        None
    }
    /// Settings were saved (Android: reschedule background jobs with new constraints).
    fn settings_changed(&self, _s: &crate::model::Settings) {}
    /// Battery/background restrictions, where the platform has them.
    fn power_status(&self) -> Option<PowerStatus> {
        None
    }
    /// Open the OS page where the user can exempt the app from battery optimizations.
    fn open_battery_settings(&self) -> Result<()> {
        anyhow::bail!("not supported on this platform")
    }
    /// Hand a downloaded, checksum-verified app package to the OS installer (Android: the
    /// system package installer asks the user). Windows updates itself (`app::update`).
    fn install_package(&self, path: &Path) -> Result<()> {
        anyhow::bail!("cannot install {}: not supported on this platform", path.display())
    }
}

/// The platform for this build when the shell doesn't provide one.
pub fn default_platform() -> Arc<dyn Platform> {
    #[cfg(windows)]
    {
        Arc::new(DesktopPlatform)
    }
    #[cfg(not(windows))]
    {
        Arc::new(HeadlessPlatform)
    }
}

/// Windows desktop (tray app + browser UI).
#[cfg(windows)]
pub struct DesktopPlatform;

#[cfg(windows)]
impl Platform for DesktopPlatform {
    fn update_target(&self) -> super::update::Target {
        super::update::Target::Windows
    }
    fn kind(&self) -> &'static str {
        "windows"
    }
    fn features(&self) -> Features {
        Features {
            tray: true,
            folder_picker: true,
            autostart: true,
            libmpv_install: true,
            keep_awake: true,
            open_folders: true,
            choose_media_dir: true,
            wifi_only: false,
            open_ui_on_start: true,
            web_port: true,
            open_url_via_api: false,
            background_jobs: false,
            battery_settings: false,
            self_update: true,
        }
    }
    fn notify(&self, n: &Notification) -> bool {
        super::tray::show_notification(&n.title, &n.text, n.warning)
    }
    fn open_url(&self, url: &str) -> Result<()> {
        open::that_detached(url).map_err(|e| anyhow::anyhow!("opening {url}: {e}"))
    }
    fn open_path(&self, path: &Path) -> Result<()> {
        open::that_detached(path).map_err(|e| anyhow::anyhow!("opening {}: {e}", path.display()))
    }
    fn pick_folder(&self, initial: Option<&str>, title: &str) -> Result<Option<String>> {
        super::system::pick_folder(initial, title)
    }
    fn set_autostart(&self, enabled: bool) -> Result<()> {
        super::system::set_autostart(enabled)
    }
}

/// No OS integration (tests, headless servers on non-Windows hosts).
pub struct HeadlessPlatform;

impl Platform for HeadlessPlatform {
    fn kind(&self) -> &'static str {
        "headless"
    }
    fn features(&self) -> Features {
        Features {
            tray: false,
            folder_picker: false,
            autostart: false,
            libmpv_install: false,
            keep_awake: false,
            open_folders: false,
            choose_media_dir: true,
            wifi_only: false,
            open_ui_on_start: false,
            web_port: true,
            open_url_via_api: false,
            background_jobs: false,
            battery_settings: false,
            self_update: false,
        }
    }
    fn notify(&self, n: &Notification) -> bool {
        tracing::debug!("notification (headless): {}: {}", n.title, n.text);
        false
    }
    fn open_url(&self, url: &str) -> Result<()> {
        anyhow::bail!("cannot open {url}: no browser on this platform")
    }
    fn open_path(&self, path: &Path) -> Result<()> {
        anyhow::bail!("cannot open {}: not supported on this platform", path.display())
    }
}

/// Only plain web links may be handed to the OS through the API.
pub fn is_openable_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty()
        && !host.contains('@')
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openable_urls() {
        assert!(is_openable_url("https://app.plex.tv/auth#?code=abc"));
        assert!(is_openable_url("https://plex.tv/link"));
        assert!(!is_openable_url("http://plex.tv/"));
        assert!(!is_openable_url("file:///etc/passwd"));
        assert!(!is_openable_url("intent://x#Intent;end"));
        assert!(!is_openable_url("https://"));
        assert!(!is_openable_url("https://user@evil.example/"));
        assert!(!is_openable_url("https://a.b/ c"));
    }

    #[test]
    fn headless_has_no_desktop_features() {
        let f = HeadlessPlatform.features();
        assert!(!f.tray && !f.autostart && !f.libmpv_install && !f.wifi_only);
    }
}
