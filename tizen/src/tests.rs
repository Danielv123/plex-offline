//! Host and ARM tests for the native shell without a Samsung display or Plex account.
use super::*;
mod slow_link;
use crate::catalog::{Action, Page};
use crate::storage::Drive;
use plex_offline_core::model::{DownloadState, Item, ItemKind};
use std::{
    fs,
    io::{Read, Write},
    net::TcpStream,
    sync::atomic::Ordering,
};

pub fn fixture() -> anyhow::Result<(Arc<App>, Arc<AtomicBool>, tempfile::TempDir)> {
    let root = tempfile::tempdir()?;
    let paths = Paths::for_dir(root.path().join("data"));
    paths.ensure()?;
    let mounted = Arc::new(AtomicBool::new(false));
    let platform = playback::TvPlatform {
        mounted: mounted.clone(),
        commands: mpsc::channel().0,
    };
    let db = Db::open(&paths.db_file())?;
    first_run_settings(&db)?;
    let app = App::with_platform(db, paths, Arc::new(platform))?;
    Ok((app, mounted, root))
}

pub fn episode() -> Item {
    Item {
        server_id: "server".into(),
        rating_key: "1".into(),
        kind: ItemKind::Episode,
        title: "Crossing the fjord".into(),
        show_title: Some("The North Coast".into()),
        year: Some(2026),
        summary: Some("A ferry follows the winter route through the islands.".into()),
        duration_ms: Some(3_900_000),
        thumb: None,
        show_rating_key: Some("show".into()),
        season_index: Some(1),
        episode_index: Some(4),
        part_key: Some("/library/parts/1/video.mkv".into()),
        part_size: Some(1 << 33),
        container: Some("mkv".into()),
        local_path: None,
        local_thumb: None,
        updated_at: 0,
    }
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
}

#[test]
fn tv_queue_and_removable_storage() -> anyhow::Result<()> {
    let (app, mounted, root) = fixture()?;
    let rt = runtime()?;
    let rows = rt.block_on(catalog::load(&app, &Page::Home, "Home", &[]))?;
    assert!(matches!(rows[0].action, Action::Open(Page::SignIn)));
    assert!(matches!(rows[1].action, Action::Open(Page::Drives)));
    assert!(matches!(rows[2].action, Action::Open(Page::YouTube)));
    let volume = [Drive {
        root: root.path().to_owned(),
        writable: true,
        free: Some(30_000_000_000),
    }];
    storage::select(&app.db, root.path(), &volume)?;
    mounted.store(true, Ordering::Release);
    let item = episode();
    let r = item.item_ref();
    app.db.upsert_item(&item)?;
    let id = app.db.enqueue_download(&r, 1, None)?;
    let total = item.part_size.unwrap();
    app.db.set_download_progress(id, total / 2, Some(total))?;
    let queue = rt.block_on(catalog::load(&app, &Page::Queue, "Downloads", &volume))?;
    assert_eq!(queue[0].progress, 0.5);
    assert!(queue[0].note.contains("4.3 GB / 8.6 GB"));
    let Action::Open(page) = &queue[0].action else {
        panic!("expected details")
    };
    let rows = rt.block_on(catalog::load(&app, page, "", &volume))?;
    assert!(rows.iter().any(|r| matches!(r.action, Action::Pause(_))));
    rt.block_on(catalog::perform(&app, Action::Pause(id)))?;
    assert_eq!(app.db.download(id)?.unwrap().state, DownloadState::Paused);
    rt.block_on(catalog::perform(&app, Action::Resume(id)))?;
    assert_eq!(app.db.download(id)?.unwrap().state, DownloadState::Queued);
    let other = tempfile::tempdir()?;
    let other_disk = [Drive {
        root: other.path().into(),
        writable: true,
        free: None,
    }];
    assert!(storage::select(&app.db, other.path(), &other_disk).is_err());
    assert!(!other.path().join("Plex Offline TV").exists());
    mounted.store(false, Ordering::Release);
    assert!(
        rt.block_on(catalog::perform(&app, Action::Remove(id)))
            .is_err()
    );
    assert!(app.db.download(id)?.is_some());
    let rows = rt.block_on(catalog::load(&app, page, "", &[]))?;
    assert!(
        !rows
            .iter()
            .any(|r| matches!(r.action, Action::Open(Page::Remove(..))))
    );
    assert!(matches!(rows[0].action, Action::Open(Page::Drives)));
    app.shutdown.cancel();
    Ok(())
}

#[test]
fn eight_gib_partial_file_starts_with_known_bytes_on_arm32() -> anyhow::Result<()> {
    let (app, mounted, root) = fixture()?;
    let rt = runtime()?;
    let disk = [Drive {
        root: root.path().into(),
        free: None,
        writable: true,
    }];
    storage::select(&app.db, root.path(), &disk)?;
    mounted.store(true, Ordering::Release);
    let item = episode();
    app.db.upsert_item(&item)?;
    let r = item.item_ref();
    let id = app.db.enqueue_download(&r, 10, None)?;
    let dest = app.downloads.reserve_path(&app, &r)?;
    fs::create_dir_all(dest.parent().unwrap())?;
    let part = plex_offline_core::download::naming::part_path(&dest);
    fs::write(part, b"tv-bytes")?;
    app.db.set_download_progress(id, 8, item.part_size)?;
    let addr = rt.block_on(web::serve_media(app.clone()))?;
    let url = web::media::media_url(&app, &r, 12, "video.mkv").unwrap();
    assert!(web::bootstrap_url(&app).is_none());
    let request = url.strip_prefix(&format!("http://{addr}")).unwrap();
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    tcp.set_read_timeout(Some(Duration::from_secs(8)))?;
    write!(
        tcp,
        "GET {request} HTTP/1.1\r\nHost: {addr}\r\nRange: bytes=0-\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\ntv-bytes") && response.len() < 4096 {
        let mut data = [0; 512];
        let n = tcp.read(&mut data)?;
        if n == 0 {
            break;
        }
        response.extend_from_slice(&data[..n]);
    }
    let text = String::from_utf8(response)?;
    assert!(text.starts_with("HTTP/1.1 206"));
    assert!(text.contains("bytes 0-8589934591/8589934592"));
    assert!(text.ends_with("\r\n\r\ntv-bytes"));
    app.shutdown.cancel();
    Ok(())
}

#[test]
fn tv_settings_and_rules_survive_restart() -> anyhow::Result<()> {
    let (app, mounted, _root) = fixture()?;
    let rt = runtime()?;
    let id = episode().item_ref();
    let keep = Action::Keep(id, "The North Coast".into());
    assert!(rt.block_on(catalog::perform(&app, keep.clone())).is_err());
    mounted.store(true, Ordering::Release);
    rt.block_on(catalog::perform(&app, keep))?;
    assert_eq!(app.settings().bandwidth_limit_kbps, 320);
    for limit in [0, 128, 256, 320, 0] {
        rt.block_on(catalog::perform(&app, Action::Bandwidth))?;
        assert_eq!(app.settings().bandwidth_limit_kbps, limit);
    }
    rt.block_on(catalog::perform(&app, Action::Autoplay))?;
    let reopened = Db::open(&app.paths.db_file())?;
    first_run_settings(&reopened)?;
    assert_eq!(reopened.settings()?.bandwidth_limit_kbps, 0);
    assert!(!reopened.settings()?.autoplay_next);
    let rule = &reopened.rules()?[0];
    assert_eq!(rule.keep_unwatched, 3);
    assert!(rule.enabled && !rule.delete_watched);
    rt.block_on(catalog::perform(&app, Action::ToggleRule(rule.id)))?;
    assert!(!app.db.rule(rule.id)?.unwrap().enabled);
    Ok(())
}

#[test]
fn turning_off_the_picture_requires_an_explicit_second_choice() -> anyhow::Result<()> {
    let (app, _, _root) = fixture()?;
    let rt = runtime()?;
    let settings = rt.block_on(catalog::load(&app, &Page::Settings, "", &[]))?;
    assert!(
        settings
            .iter()
            .any(|r| matches!(r.action, Action::Open(Page::PictureOff)))
    );
    assert!(
        !settings
            .iter()
            .any(|r| matches!(r.action, Action::PictureOff))
    );
    let rows = rt.block_on(catalog::load(&app, &Page::PictureOff, "", &[]))?;
    assert!(matches!(rows[0].action, Action::Back));
    assert!(matches!(rows[1].action, Action::PictureOff));
    Ok(())
}

#[test]
fn disconnect_pauses_transfers_and_keeps_the_library() -> anyhow::Result<()> {
    let (app, _, _root) = fixture()?;
    let rt = runtime()?;
    let item = episode();
    app.db.set_account_token(Some("fixture"))?;
    app.db.upsert_item(&item)?;
    let id = app.db.enqueue_download(&item.item_ref(), 1, None)?;
    let rows = rt.block_on(catalog::load(&app, &Page::Disconnect, "", &[]))?;
    assert!(matches!(rows[0].action, Action::Back));
    rt.block_on(catalog::perform(&app, Action::Disconnect))?;
    assert!(app.downloads.is_held());
    assert!(app.db.account_token()?.is_none());
    assert!(app.db.download(id)?.is_some());
    assert!(app.db.item(&item.item_ref())?.is_some());
    Ok(())
}
