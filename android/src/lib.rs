//! Plex Offline for Android: a Tauri 2 shell around `plex_offline_core`.
//!
//! On start the core runs exactly as on desktop (db, download/sync/subtitle services, the axum
//! web UI on 127.0.0.1) and the app's webview simply loads that local UI. Android integration
//! (background job + notifications, network callbacks, external browser, player) lives in
//! Kotlin under `gen/android/app/src/main/java/app/plexoffline/` and is reached through
//! [`bridge`] (JNI) and [`platform::AndroidPlatform`].
mod bridge;
mod core;
mod logcat;
mod platform;

use tauri::{RunEvent, WebviewUrl, WebviewWindowBuilder};

/// Registers the Kotlin `PlexOfflinePlugin` (lifecycle hooks: permission prompt, starting the
/// background job when the app becomes visible).
fn shell_plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("plexoffline")
        .setup(|_app, _api| {
            #[cfg(target_os = "android")]
            _api.register_android_plugin("app.plexoffline", "PlexOfflinePlugin")?;
            Ok(())
        })
        .build()
}

/// True for URLs of our own local UI (everything else opens in the system browser).
fn is_local_ui(url: &url::Url, port: u16) -> bool {
    url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1") | Some("localhost"))
        && url.port() == Some(port)
}

/// Port of the local UI (set once the core runs).
static PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

/// Open the UI window; `activity_id` attaches it to an activity Android created on its own
/// (app relaunched while the process, kept alive by the download job, still runs).
fn open_window(
    app: &tauri::AppHandle,
    port: u16,
    activity_id: Option<i32>,
) -> tauri::Result<()> {
    use tauri::Manager;
    // Every window (also one re-attached to a new activity) logs in with a fresh single-use
    // bootstrap URL: the core turns it into the session cookie and redirects to `/`. The
    // cookie then survives reloads and configuration changes (same webview).
    let url: url::Url = core::bootstrap_url()
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}/"))
        .parse()
        .expect("valid local URL");
    let label = match activity_id {
        Some(id) if app.get_webview_window("main").is_some() => format!("main-{id}"),
        _ => "main".to_string(),
    };
    #[allow(unused_mut)]
    let mut b = WebviewWindowBuilder::new(app, label, WebviewUrl::External(url))
        .title("Plex Offline")
        .on_navigation(move |u| {
            if is_local_ui(u, port) || u.scheme() == "about" || u.scheme() == "data" {
                return true;
            }
            // Links to plex.tv etc. (e.g. PIN sign-in) go to the system browser, never into
            // the app's webview.
            if u.scheme() == "https" {
                platform::open_external(u.as_str());
            } else {
                tracing::warn!("blocked navigation to {u}");
            }
            false
        });
    #[cfg(target_os = "android")]
    if let Some(id) = activity_id {
        b = b.activity_id(id);
    }
    #[cfg(not(target_os = "android"))]
    let _ = activity_id;
    b.build()?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(shell_plugin())
        .setup(|app| {
            let handle = app.handle().clone();
            platform::set_handle(handle.clone());
            let port = core::start(&handle)?.port;
            let _ = PORT.set(port);
            open_window(&handle, port, None)?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Plex Offline");
    app.run(|handle, event| match event {
        // Closing the activity must not end the process: downloads keep running under the
        // background job while Android lets the process live.
        RunEvent::ExitRequested { api, code, .. } if code.is_none() => {
            tracing::info!("exit requested (window closed); keeping the core running");
            api.prevent_exit();
        }
        #[cfg(target_os = "android")]
        RunEvent::ActivityRequested { activity_id, .. } => {
            tracing::info!("new activity {activity_id}: reopening the UI");
            if let Some(port) = PORT.get() {
                if let Err(e) = open_window(handle, *port, Some(activity_id)) {
                    tracing::error!("cannot open the UI window: {e}");
                }
            }
        }
        RunEvent::Exit => core::shutdown(),
        _ => {
            let _ = handle;
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn local_ui_urls() {
        let u = |s: &str| s.parse::<url::Url>().unwrap();
        assert!(super::is_local_ui(&u("http://127.0.0.1:32480/#/browse"), 32480));
        assert!(super::is_local_ui(&u("http://localhost:32480/"), 32480));
        assert!(!super::is_local_ui(&u("http://127.0.0.1:32481/"), 32480));
        assert!(!super::is_local_ui(&u("https://127.0.0.1:32480/"), 32480));
        assert!(!super::is_local_ui(&u("http://evil.example:32480/"), 32480));
    }
}
