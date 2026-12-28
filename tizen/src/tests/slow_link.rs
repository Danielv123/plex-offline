//! Exercise a real Plex metadata request, the two-connection downloader and
//! offline playback handoff on ARM without needing a Plex account or decoder.
use super::*;
use axum::{
    Router,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use plex_offline_core::{
    download::{DownloadManager, naming, transfer::TransferConfig},
    model::{ItemRef, ServerInfo},
    player::native::{NativeEndReason, NativePlayerEvent},
};
use std::{os::unix::fs::FileExt, sync::Mutex, time::Instant};

// A sparse prefix exercises offsets above the 32-bit limit. Only the last
// 2 MiB travel over HTTP or occupy any appreciable space on disk.
const PREFIX: u64 = (1 << 32) + 13;
const TOTAL: u64 = PREFIX + 2 * 1024 * 1024 + 17;
const TEST_PART: &str = "/library/parts/1/1/video.mkv";
const SEGMENT: u64 = 256 * 1024;
const IDENTITY: &str = r#"{"MediaContainer":{"machineIdentifier":"server"}}"#;
const METADATA: &str = r#"{"MediaContainer":{"Metadata":[{
    "ratingKey":"1","type":"movie","title":"Test","duration":3900000,
    "Media":[{"container":"mkv","Part":[{"key":"/library/parts/1/1/video.mkv","size":SIZE}]}]
}]}}"#;

fn pattern(at: u64) -> u8 {
    (at ^ (at >> 9) ^ (at >> 18)) as u8
}

fn part(headers: HeaderMap, starts: &Mutex<Vec<u64>>) -> Response {
    if headers.get("x-plex-token").and_then(|t| t.to_str().ok()) != Some("fixture") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some((from, to)) = headers
        .get(header::RANGE)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("bytes="))
        .and_then(|h| h.split_once('-'))
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let start = from.parse::<u64>().unwrap();
    let end = if to.is_empty() {
        TOTAL - 1
    } else {
        to.parse().unwrap()
    };
    starts.lock().unwrap().push(start);
    if start < PREFIX || start > end || end >= TOTAL {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    (
        StatusCode::PARTIAL_CONTENT,
        [
            (
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{TOTAL}"),
            ),
            (header::ETAG, "\"tv\"".into()),
        ],
        (start..=end).map(pattern).collect::<Vec<_>>(),
    )
        .into_response()
}

fn start_queue(app: &Arc<App>) {
    app.downloads.set_config(TransferConfig {
        segment_size: SEGMENT,
        sync_interval: Duration::from_millis(250),
        ..Default::default()
    });
    DownloadManager::start(app.clone());
}

async fn wait_for(app: &App, id: i64, enough: u64) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        let d = app.db.download(id)?.unwrap();
        if d.bytes_done >= enough as i64 && (enough < TOTAL || d.state == DownloadState::Completed)
        {
            return Ok(());
        }
        anyhow::ensure!(Instant::now() < deadline, "Transfer timed out: {d:?}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_download_restarts_above_four_gib_and_plays_offline() -> anyhow::Result<()> {
    let (app, mounted, root) = fixture()?;
    let disk = [Drive {
        root: root.path().to_owned(),
        writable: true,
        free: None,
    }];
    storage::select(&app.db, root.path(), &disk)?;
    mounted.store(true, Ordering::Release);
    let mut settings = app.db.settings()?;
    assert_eq!(settings.max_concurrent_downloads, 1);
    assert_eq!(settings.download_connections_per_file, 2);
    assert_eq!(settings.bandwidth_limit_kbps, 320);
    settings.min_free_space_mb = 0;
    app.db.save_settings(&settings)?;

    let starts = Arc::new(Mutex::new(vec![]));
    let log = starts.clone();
    let router = Router::new()
        .route("/identity", get(|| async { IDENTITY }))
        .route(
            "/library/metadata/1",
            get(|| async { METADATA.replace("SIZE", &TOTAL.to_string()) }),
        )
        .route(
            TEST_PART,
            get(move |headers: HeaderMap| async move { part(headers, &log) }),
        );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", socket.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    app.db.upsert_server(&ServerInfo {
        id: "server".into(),
        name: "Loopback".into(),
        access_token: "fixture".into(),
        owned: true,
        connections: vec![],
        best_uri: Some(base),
        last_seen: None,
    })?;
    let key = ItemRef {
        server_id: "server".into(),
        rating_key: "1".into(),
    };
    catalog::perform(&app, Action::Enqueue(key.clone())).await?;
    let id = app.db.download_for(&key)?.unwrap().id;
    assert_eq!(app.db.item(&key)?.unwrap().part_size, Some(TOTAL as i64));
    let dest = app.downloads.reserve_path(&app, &key)?;
    fs::create_dir_all(dest.parent().unwrap())?;
    let partial = naming::part_path(&dest);
    let file = fs::File::create_new(&partial)?;
    file.write_all_at(b"left", PREFIX - 4)?;
    file.sync_data()?;
    drop(file);
    app.db
        .set_download_progress(id, PREFIX as i64, Some(TOTAL as i64))?;
    app.db.set_download_validators(id, Some("\"tv\""), None)?;
    start_queue(&app);
    wait_for(&app, id, PREFIX + SEGMENT).await?;
    catalog::perform(&app, Action::Pause(id)).await?;
    app.downloads.wait_stopped(Duration::from_secs(5)).await;
    let paused = app.db.download(id)?.unwrap();
    assert_eq!(paused.state, DownloadState::Paused);
    let checkpoint = paused.bytes_done as u64;
    assert!((PREFIX + SEGMENT..TOTAL).contains(&checkpoint));
    assert!(starts.lock().unwrap().contains(&PREFIX));
    app.shutdown.cancel();
    let paths = app.paths.clone();
    drop(app);

    let db = Db::open(&paths.db_file())?;
    assert!(storage::active(&db, &disk)?.is_some());
    db.requeue_interrupted()?;
    assert_eq!(db.download(id)?.unwrap().state, DownloadState::Paused);
    let (commands, rx) = mpsc::channel();
    let app = App::with_platform(
        db,
        paths,
        Arc::new(playback::TvPlatform { mounted, commands }),
    )?;
    starts.lock().unwrap().clear();
    start_queue(&app);
    catalog::perform(&app, Action::Resume(id)).await?;
    wait_for(&app, id, TOTAL).await?;
    let first = starts.lock().unwrap().iter().copied().min().unwrap();
    assert_eq!(first, checkpoint);
    assert!(!partial.exists());
    let saved = fs::File::open(&dest)?;
    assert_eq!(saved.metadata()?.len(), TOTAL);
    let mut bytes = vec![0; (TOTAL - PREFIX + 4) as usize];
    saved.read_exact_at(&mut bytes, PREFIX - 4)?;
    assert_eq!(&bytes[..4], b"left");
    assert!(
        bytes[4..]
            .iter()
            .zip(PREFIX..TOTAL)
            .all(|(&actual, pos)| actual == pattern(pos))
    );

    server.abort();
    let _ = server.await;
    app.plex.disconnect()?;
    catalog::perform(&app, Action::Play(key.clone(), false)).await?;
    let playback::Command::Play(req) = rx.recv_timeout(Duration::from_secs(3))? else {
        anyhow::bail!("No local playback request");
    };
    assert_eq!(req.source, "local");
    assert_eq!(req.uri, dest.to_string_lossy());
    assert!(req.headers.is_empty());
    app.player.native_event(
        req.session_id,
        NativePlayerEvent::Loaded {
            duration_ms: req.duration_ms,
        },
    );
    app.player.native_event(
        req.session_id,
        NativePlayerEvent::Ended {
            position_ms: 91_000,
            duration_ms: req.duration_ms,
            reason: NativeEndReason::Stopped,
            error: None,
        },
    );
    assert_eq!(
        app.sync.effective_watch(&app, &key).unwrap().view_offset_ms,
        91_000
    );
    catalog::perform(&app, Action::Play(key, false)).await?;
    let playback::Command::Play(resumed) = rx.recv_timeout(Duration::from_secs(3))? else {
        anyhow::bail!("No offline resume request");
    };
    assert_eq!(resumed.start_ms, 91_000);
    app.player.native_event(
        resumed.session_id,
        NativePlayerEvent::Ended {
            position_ms: 91_000,
            duration_ms: resumed.duration_ms,
            reason: NativeEndReason::Stopped,
            error: None,
        },
    );
    app.shutdown.cancel();
    Ok(())
}
