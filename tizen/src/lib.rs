//! Native S95C shell. Only the video range server listens on loopback.
mod art;
mod catalog;
mod controller;
mod navigation;
mod playback;
#[cfg(all(test, not(target_arch = "arm")))]
mod render_tests;
mod storage;
#[cfg(test)]
mod tests;
mod updates;
mod videos;
mod youtube;

use controller::Controller;
use plex_offline_core::{
    app::{self, App, Paths},
    db::Db,
    web,
};
use slint::{ComponentHandle, Timer, TimerMode};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, atomic::AtomicBool, mpsc},
    time::Duration,
};
use tizenforge_app::Application;
use tizenforge_slint::TvWindowAccessor;
use tizenforge_system::{ConnectionManager, StorageManager};
use tizenforge_window::Grab;

slint::include_modules!();
tizenforge_app::app_main!(main);

// Leave a little headroom for other traffic on a 3 Mbit/s home connection.
fn first_run_settings(db: &Db) -> anyhow::Result<()> {
    youtube::init(db)?;
    if db.kv_get("settings")?.is_none() {
        let mut settings = db.settings()?;
        settings.max_concurrent_downloads = 1;
        settings.download_connections_per_file = 2;
        settings.bandwidth_limit_kbps = 320;
        db.save_settings(&settings)?;
    }
    Ok(())
}

fn main(app: &Application) -> Result<(), Box<dyn std::error::Error>> {
    tizenforge_slint::init(app)?;
    let ui = Home::new()?;
    ui.show()?;
    let surface = ui
        .window()
        .with_tv_window(|window| {
            if let Err(e) = window.grab_keys(controller::MEDIA_KEYS, Grab::Topmost) {
                log::warn!("Optional media keys unavailable: {e}");
            }
            window.resource_id()
        })
        .ok_or("No TV window")??;

    let dirs = app.directory_info();
    let paths = Paths::for_mobile(dirs.data.clone(), dirs.cache, dirs.data.join("unselected"));
    paths.ensure()?;
    let db = Db::open(&paths.db_file())?;
    db.requeue_interrupted()?;
    first_run_settings(&db)?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .max_blocking_threads(8)
        .thread_name("plex-tv")
        .build()?;
    let mounted = Arc::new(AtomicBool::new(false));
    let (commands, receiver) = mpsc::channel();
    let platform = Arc::new(playback::TvPlatform {
        mounted: mounted.clone(),
        commands,
    });
    let core = rt.block_on(async {
        let core = App::with_platform(db, paths, platform)?;
        core.downloads.set_held(true);
        if let Err(e) = web::serve_media(core.clone()).await {
            log::warn!("Partial playback unavailable: {e}");
        }
        app::start_services(&core);
        Ok::<_, anyhow::Error>(core)
    })?;

    let _storage = StorageManager::watch(app).ok();
    let _network = ConnectionManager::new().ok().map(|mut manager| {
        if manager.watch(app).is_ok()
            && let Ok(kind) = manager.connection_type()
        {
            controller::network(&core, kind);
        }
        manager
    });

    let youtube = youtube::Service::new(core.clone(), dirs.resource.join("video"))?;
    let queue = rt.spawn(youtube::queue::run(youtube.clone()));
    let sync = rt.spawn(youtube::google::worker(youtube.clone()));
    let feed = rt.spawn(youtube::feed_worker(youtube.clone()));
    let state = Rc::new(RefCell::new(Controller::new(
        app,
        youtube,
        rt.handle().clone(),
        mounted,
        receiver,
        surface,
    )));
    state.borrow_mut().start(&ui);
    let (s, w) = (state.clone(), ui.as_weak());
    ui.on_button(move |key| {
        if let Some(ui) = w.upgrade() {
            s.borrow_mut().button(&ui, &key)
        }
    });
    let (s, w) = (state.clone(), ui.as_weak());
    ui.on_activate(move |index, sidebar| {
        if let Some(ui) = w.upgrade() {
            s.borrow_mut().point(&ui, index, sidebar)
        }
    });
    let (s, w) = (state.clone(), ui.as_weak());
    ui.on_search(move |text| {
        if let Some(ui) = w.upgrade() {
            s.borrow_mut().search(&ui, &text)
        }
    });
    let (s, w) = (Rc::downgrade(&state), ui.as_weak());
    tizenforge_slint::on_app_event(move |event| {
        if let (Some(ui), Some(s)) = (w.upgrade(), s.upgrade()) {
            s.borrow_mut().event(&ui, event)
        }
    });
    let timer = Timer::default();
    let (s, w) = (state.clone(), ui.as_weak());
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        if let Some(ui) = w.upgrade() {
            s.borrow_mut().tick(&ui)
        }
    });
    let run = slint::run_event_loop();
    timer.stop();
    state.borrow_mut().shutdown(&ui);
    // Tizen allows five seconds after Terminate. Let the decoder callback
    // report the last position and the scheduler checkpoint within that budget.
    let stopping = core.clone();
    rt.block_on(async {
        let stop = tokio::task::spawn_blocking(move || stopping.player.shutdown());
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            core.downloads.wait_stopped(Duration::from_secs(3)).await;
            let _ = stop.await;
            let _ = queue.await;
            let _ = sync.await;
            let _ = feed.await;
        })
        .await;
    });
    rt.shutdown_timeout(Duration::from_millis(400));
    run?;
    Ok(())
}
