#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Plex Offline: reliable offline downloads + playback for Plex on Windows.
mod app;
mod db;
mod download;
mod model;
mod player;
mod plex;
mod subs;
mod sync;
mod web;

fn main() -> anyhow::Result<()> {
    let paths = app::Paths::detect();
    paths.ensure()?;
    let db = db::Db::open(&paths.db_file())?;
    db.requeue_interrupted()?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let app = rt.block_on(async { app::App::new(db, paths) })?;
    let addr = rt.block_on(async {
        app::start_services(&app);
        web::serve(app.clone()).await
    })?;
    let url = format!("http://{addr}/");
    app::tray::run(app.clone(), rt.handle().clone(), url)?;
    app.shutdown.cancel();
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    Ok(())
}
