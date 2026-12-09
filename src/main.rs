#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Plex Offline: reliable offline downloads + playback for Plex on Windows.
//!
//! Flags:
//!   --headless          no tray icon; run until Ctrl+C (testing / servers)
//!   --data-dir <path>   use this data directory (db, logs, cache)
//!   --autostart         started by Windows at logon: don't open the browser
//!   --wait-pid <pid>    wait for that process to exit first (restart after an app update)
//!   --updated           just updated: open the UI and say so
#[cfg(windows)]
use plex_offline_core::{app, db, web};

#[cfg(windows)]
use std::path::PathBuf;

/// The desktop shell (tray, browser UI) is Windows-only; Android has its own shell in android/.
#[cfg(not(windows))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("the desktop app is Windows-only (Android: see android/)")
}

#[cfg(windows)]
#[derive(Default)]
struct Args {
    headless: bool,
    autostart: bool,
    updated: bool,
    wait_pid: Option<u32>,
    data_dir: Option<PathBuf>,
}

#[cfg(windows)]
fn parse_args() -> anyhow::Result<Args> {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--headless" => a.headless = true,
            "--autostart" => a.autostart = true,
            "--updated" => a.updated = true,
            "--wait-pid" => {
                a.wait_pid = it.next().and_then(|p| p.parse().ok());
            }
            "--data-dir" => {
                a.data_dir = Some(PathBuf::from(
                    it.next()
                        .ok_or_else(|| anyhow::anyhow!("--data-dir needs a path"))?,
                ))
            }
            s if s.starts_with("--data-dir=") => {
                a.data_dir = Some(PathBuf::from(&s["--data-dir=".len()..]))
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }
    Ok(a)
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let args = parse_args()?;
    if let Some(pid) = args.wait_pid {
        // The previous version is still shutting down after installing this one.
        app::system::wait_for_exit(pid, std::time::Duration::from_secs(60));
    }
    let mut paths = app::Paths::detect();
    let mut mutex_name = app::system::SINGLETON_NAME.to_string();
    if let Some(d) = &args.data_dir {
        let d = std::path::absolute(d)?;
        // A custom data dir is a separate instance (e.g. for testing next to the real one).
        mutex_name = format!(
            "{mutex_name}-{:x}",
            fnv(&d.to_string_lossy().to_lowercase())
        );
        paths.data_dir = d;
    }
    paths.ensure()?;
    let _log_guard = app::system::init_logging(&paths.log_dir())?;
    tracing::info!(
        "Plex Offline {} starting, data dir {}",
        env!("CARGO_PKG_VERSION"),
        paths.data_dir.display()
    );
    if args.updated {
        app::update::cleanup_old_exe();
    }

    let instance = match app::system::single_instance(&mutex_name, &paths.data_dir)? {
        Ok(g) => g,
        Err(url) => {
            tracing::info!("already running; asking it to open its UI ({url:?})");
            if let (Some(url), false) = (url, args.headless) {
                // The running instance opens a fresh bootstrap link itself (the secret never
                // leaves it). If it cannot be reached, its plain URL shows how to get in.
                if let Err(e) = app::system::ask_instance_to_show(&url) {
                    tracing::warn!("cannot reach the running instance: {e:#}");
                    let _ = open::that_detached(url);
                }
            }
            return Ok(());
        }
    };

    let db = db::Db::open(&paths.db_file())?;
    db.requeue_interrupted()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let app = rt.block_on(async { app::App::new(db, paths) })?;

    let settings = app.settings();
    if settings.start_with_windows {
        // Keep the Run entry pointing at the current exe location (portable app may move).
        if let Err(e) = app::system::set_autostart(true) {
            tracing::warn!("autostart refresh: {e:#}");
        }
    }

    let addr = rt.block_on(async {
        app::start_services(&app);
        app::notify::spawn_notifier(app.clone());
        web::serve(app.clone()).await
    })?;
    // Plain URL (no secret): the UI itself is opened through single-use bootstrap links.
    let url = format!("http://{addr}/");
    app::system::spawn_keep_awake(app.clone());
    instance.publish_url(&url);

    // Ctrl+C (console / headless) triggers graceful shutdown.
    {
        let app = app.clone();
        rt.spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                tracing::info!("Ctrl+C: shutting down");
                app.shutdown.cancel();
            }
        });
    }

    if args.updated {
        tracing::info!("updated to {}", env!("CARGO_PKG_VERSION"));
        app.notice(
            "info",
            format!("Updated to Plex Offline {}", env!("CARGO_PKG_VERSION")),
        );
    }
    // After an update the old browser tab lost its session (new per-launch secret): open a new one.
    if (settings.open_ui_on_start || args.updated) && !args.autostart && !args.headless {
        let _ = open::that_detached(web::bootstrap_url(&app).unwrap_or_else(|| url.clone()));
    }

    if args.headless {
        println!("Plex Offline running headless at {url} (Ctrl+C to stop)");
        rt.block_on(app.shutdown.cancelled());
    } else {
        app::tray::run(app.clone(), rt.handle().clone(), url)?;
    }

    tracing::info!("shutting down");
    app.shutdown.cancel();
    // Let running downloads flush and checkpoint what they have received.
    rt.block_on(
        app.downloads
            .wait_stopped(std::time::Duration::from_secs(8)),
    );
    // Close the player window and record the final position (blocking, bounded wait).
    app.player.shutdown();
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    drop(instance);
    Ok(())
}

#[cfg(windows)]
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    })
}
