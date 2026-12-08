//! Player tests. The `#[ignore]` smoke tests need libmpv-2.dll (run tools/fetch-libmpv.ps1) and
//! play lavfi test sources with vo=null/ao=null, so no window or media files are needed:
//! `cargo test player -- --ignored --test-threads=1`
use super::session::{self, PlayRequest, Reporter};
use super::*;
use crate::model::ItemKind;

const HEADLESS: &[(&str, &str)] = &[
    ("vo", "null"),
    ("ao", "null"),
    ("force-window", "no"),
    ("osc", "no"),
    ("config", "no"),
];

fn headless_opts() -> Vec<(String, String)> {
    HEADLESS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn item(key: &str, path: &str, dur_ms: i64, ep: i32) -> Item {
    Item {
        server_id: "srv".into(),
        rating_key: key.into(),
        kind: ItemKind::Episode,
        title: format!("Episode {ep}"),
        year: None,
        summary: None,
        duration_ms: Some(dur_ms),
        thumb: None,
        show_title: Some("Test Show".into()),
        show_rating_key: Some("show1".into()),
        season_index: Some(1),
        episode_index: Some(ep),
        part_key: None,
        part_size: None,
        container: None,
        local_path: Some(path.into()),
        local_thumb: None,
        updated_at: 0,
    }
}

fn lavfi(secs: u32) -> String {
    format!("av://lavfi:testsrc=duration={secs}:size=160x120:rate=25")
}

fn req(it: Item) -> PlayRequest {
    PlayRequest {
        path: it.local_path.clone().unwrap(),
        item: it,
        source: Source::Local,
        headers: None,
        start_ms: 0,
        subs: vec![],
        sub_prefs: vec!["en".into()],
        osd: None,
        watched_threshold: 0.9,
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Progress(String, i64, i64, bool),
    Stopped(String, i64, i64),
    Notice(String),
    Finished,
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<Call>>,
    next: Mutex<Vec<PlayRequest>>,
    states: AtomicU64,
    prefetches: AtomicU64,
    shutdown: AtomicBool,
    /// How long `next()` takes (a slow network lookup).
    next_delay_ms: AtomicU64,
}

impl Recorder {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

impl Reporter for Recorder {
    fn progress(&self, r: &ItemRef, pos_ms: i64, dur_ms: i64, paused: bool) {
        self.calls.lock().unwrap().push(Call::Progress(
            r.rating_key.clone(),
            pos_ms,
            dur_ms,
            paused,
        ));
    }
    fn stopped(&self, r: &ItemRef, pos_ms: i64, dur_ms: i64) {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Stopped(r.rating_key.clone(), pos_ms, dur_ms));
    }
    fn state(&self, _st: &PlayerStatus) {
        self.states.fetch_add(1, Ordering::SeqCst);
    }
    fn notice(&self, _level: &str, msg: String) {
        self.calls.lock().unwrap().push(Call::Notice(msg));
    }
    fn next(&self, _finished: &PlayRequest) -> Option<PlayRequest> {
        std::thread::sleep(Duration::from_millis(self.next_delay_ms.load(Ordering::SeqCst)));
        self.next.lock().unwrap().pop()
    }
    fn prefetch(&self, _current: &PlayRequest) {
        self.prefetches.fetch_add(1, Ordering::SeqCst);
    }
    fn shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }
    fn finished(&self, _id: u64) {
        self.calls.lock().unwrap().push(Call::Finished);
    }
}

fn load_lib() -> Arc<MpvLib> {
    let tmp = tempfile::tempdir().unwrap();
    MpvLib::find(&lib_search_dirs(&Paths::for_dir(tmp.path().to_path_buf())))
        .expect("libmpv-2.dll not found: run tools/fetch-libmpv.ps1")
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn options_include_language_variants() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::for_dir(tmp.path().to_path_buf());
    let s = Settings {
        subtitle_languages: vec!["no".into(), "en".into()],
        audio_languages: vec!["eng".into()],
        ..Default::default()
    };
    let o = base_options(&paths, &s);
    let get = |k: &str| o.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!(get("slang"), Some("no,nor,nb,nob,nn,nno,en,eng"));
    assert_eq!(get("alang"), Some("eng,en"));
    assert_eq!(get("save-position-on-quit"), Some("no"));
    assert_eq!(get("config"), Some("yes"));
    assert!(tmp.path().join("mpv").join("mpv.conf").is_file());
    let s = Settings {
        subtitle_languages: vec![],
        audio_languages: vec![],
        ..Default::default()
    };
    let o = base_options(&paths, &s);
    assert!(!o.iter().any(|(k, _)| k == "slang" || k == "alang"));
}

#[test]
fn unavailable_without_dll_and_idle_status() {
    let p = Player::new();
    let st = p.status();
    assert!(!st.active && st.playing.is_none());
    assert!(!p.stop());
    assert!(p.toggle_pause().is_err());
}

/// Load → playback events → time-pos → end-file (EOF) → autoplay next → EOF → quit.
#[test]
#[ignore]
fn smoke_session_eof_and_autoplay() {
    let lib = load_lib();
    let rec = Arc::new(Recorder::default());
    let mut second = req(item("2", &lavfi(2), 2000, 2));
    second.start_ms = 500;
    rec.next.lock().unwrap().push(second);
    let a = session::start(
        &lib,
        &headless_opts(),
        req(item("1", &lavfi(2), 2000, 1)),
        rec.clone(),
        1,
        None,
    )
    .unwrap();
    assert!(a.wait(Duration::from_secs(20)), "session did not finish");
    let calls = rec.calls();
    println!("{calls:#?}");
    // (lavfi sources report an estimated duration, so allow some slack around 2000 ms)
    let eof_stop = |key: &str| {
        calls.iter().any(|c| matches!(c, Call::Stopped(k, p, d) if k == key && p == d && (1800..=2100).contains(d)))
    };
    assert!(calls
        .iter()
        .any(|c| matches!(c, Call::Progress(k, _, _, false) if k == "1")));
    assert!(eof_stop("1"), "EOF reports the full duration as position");
    // The autoplayed item started at its resume point.
    let first_p2 = calls.iter().find_map(|c| match c {
        Call::Progress(k, p, _, _) if k == "2" => Some(*p),
        _ => None,
    });
    assert!(
        first_p2.is_some_and(|p| (400..=1000).contains(&p)),
        "resume start: {first_p2:?}"
    );
    assert!(eof_stop("2"));
    assert_eq!(calls.last(), Some(&Call::Finished));
    assert!(rec.states.load(Ordering::SeqCst) >= 3);
    // Both clips are shorter than the prefetch window: one prefetch hint per item.
    assert_eq!(rec.prefetches.load(Ordering::SeqCst), 2);
}

/// Sidecar subtitle is added (and selected) via sub-add; quitting mid-file reports the position.
#[test]
#[ignore]
fn smoke_session_subtitle_and_quit() {
    let lib = load_lib();
    let tmp = tempfile::tempdir().unwrap();
    let srt = tmp.path().join("test.en.srt");
    std::fs::write(
        &srt,
        "1\n00:00:00,000 --> 00:00:30,000\nHello subtitles\n\n",
    )
    .unwrap();
    let mut r = req(item("1", &lavfi(30), 30_000, 1));
    r.subs.push(SubSpec {
        url: srt.to_string_lossy().into_owned(),
        title: Some("English".into()),
        language: Some("eng".into()),
        forced: false,
        hearing_impaired: false,
        codec: None,
    });
    r.start_ms = 3000;
    let rec = Arc::new(Recorder::default());
    let a = session::start(&lib, &headless_opts(), r, rec.clone(), 1, None).unwrap();
    let mpv = a.mpv.clone();
    let has_sub = wait_until(Duration::from_secs(10), || {
        let n = mpv.get_i64("track-list/count").unwrap_or(0);
        (0..n).any(|i| {
            mpv.get_string(&format!("track-list/{i}/type")).as_deref() == Some("sub")
                && mpv.get_string(&format!("track-list/{i}/lang")).as_deref() == Some("eng")
                && mpv.get_flag(&format!("track-list/{i}/selected")) == Some(true)
        })
    });
    assert!(has_sub, "subtitle track not added/selected");
    assert!(wait_until(Duration::from_secs(5), || mpv
        .get_f64("time-pos")
        .is_some_and(|p| p > 3.5)));
    // pause → progress report with paused=true
    mpv.set_property("pause", "yes").unwrap();
    assert!(wait_until(Duration::from_secs(5), || rec
        .calls()
        .iter()
        .any(|c| matches!(c, Call::Progress(_, _, _, true)))));
    drop(mpv);
    a.quit();
    assert!(a.wait(Duration::from_secs(10)));
    let calls = rec.calls();
    println!("{calls:#?}");
    let stop = calls.iter().find_map(|c| match c {
        Call::Stopped(_, p, d) => Some((*p, *d)),
        _ => None,
    });
    let (p, d) = stop.expect("stop reported");
    assert!((3000..10_000).contains(&p), "stop position {p}");
    assert!(d >= p, "duration {d}");
}

/// A file that can't be opened produces a notice and no position report.
#[test]
#[ignore]
fn smoke_session_error() {
    let lib = load_lib();
    let rec = Arc::new(Recorder::default());
    let a = session::start(
        &lib,
        &headless_opts(),
        req(item("1", "C:/does/not/exist.mkv", 1000, 1)),
        rec.clone(),
        1,
        None,
    )
    .unwrap();
    assert!(a.wait(Duration::from_secs(10)));
    let calls = rec.calls();
    assert!(
        calls.iter().any(|c| matches!(c, Call::Notice(_))),
        "{calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, Call::Stopped(..) | Call::Progress(..))),
        "{calls:?}"
    );
}

fn test_app() -> (tempfile::TempDir, Arc<App>) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::for_dir(tmp.path().to_path_buf());
    paths.ensure().unwrap();
    let db = crate::db::Db::open(&paths.db_file()).unwrap();
    let app = App::new(db, paths).unwrap();
    (tmp, app)
}

/// Full path through App: play → events + sync calls → replace by another play → shutdown.
#[test]
#[ignore]
fn smoke_app_play_replace_shutdown() {
    let (_tmp, app) = test_app();
    let mut rx = app.events.subscribe();
    let a = item("1", &lavfi(30), 30_000, 1);
    let b = item("2", &lavfi(30), 30_000, 2);
    app.db.upsert_item(&a).unwrap();
    app.db.upsert_item(&b).unwrap();

    app.player
        .play_with(&app, &a.item_ref(), false, Mode::Auto, HEADLESS)
        .unwrap();
    assert!(app.player.available(&app));
    assert!(wait_until(Duration::from_secs(10), || app
        .player
        .status()
        .position_ms
        > 1000));
    let st = app.player.status();
    assert!(st.active);
    assert_eq!(
        st.playing.as_ref().map(|r| r.rating_key.as_str()),
        Some("1")
    );
    app.player.toggle_pause().unwrap();
    assert!(wait_until(Duration::from_secs(5), || app
        .player
        .status()
        .paused));
    app.player.seek_to(10_000).unwrap();
    assert!(wait_until(Duration::from_secs(5), || app
        .player
        .status()
        .position_ms
        >= 10_000));

    // Replace with item 2: item 1 must be stopped first.
    app.player
        .play_with(&app, &b.item_ref(), false, Mode::Auto, HEADLESS)
        .unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        app.player
            .status()
            .playing
            .as_ref()
            .is_some_and(|r| r.rating_key == "2")
            && app.player.status().position_ms > 500
    }));

    // App shutdown stops playback by itself.
    app.shutdown.cancel();
    assert!(wait_until(Duration::from_secs(5), || !app
        .player
        .status()
        .active));

    let mut seen = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let AppEvent::PlayerStateChanged {
            playing,
            position_ms,
            paused,
        } = ev
        {
            seen.push((playing.map(|r| r.rating_key), position_ms, paused));
        }
    }
    println!("{seen:?}");
    assert!(seen.iter().any(|(k, _, p)| k.as_deref() == Some("1") && *p));
    assert!(seen.iter().any(|(k, _, _)| k.as_deref() == Some("2")));
    assert_eq!(seen.last().map(|s| s.0.clone()), Some(None));
    // If the sync service is implemented, local watch state reflects the reported position.
    if let Some(ws) = app.db.watch_state(&a.item_ref()).unwrap() {
        println!("watch state 1: {ws:?}");
        // (lavfi reports an estimated duration, so the sync service may count it as watched)
        assert!(ws.watched || ws.view_offset_ms >= 9_000, "{ws:?}");
    }
}

/// A missing local file / unknown item falls back to streaming, which fails cleanly here (no
/// known server). The external-player fallback isn't exercised (it would launch a program).
#[test]
fn play_rejects_missing_file() {
    let (_tmp, app) = test_app();
    let mut a = item("1", "C:/definitely/missing/file.mkv", 1000, 1);
    app.db.upsert_item(&a).unwrap();
    assert!(app.player.play(&app, &a.item_ref(), false).is_err());
    a.rating_key = "unknown".into();
    assert!(app.player.play(&app, &a.item_ref(), false).is_err());
}

// ---------- streaming ----------

#[test]
fn next_entry_strict_order() {
    let e = |rk: &str, s: i32, ep: i32| crate::plex::Entry {
        server_id: "srv".into(),
        rating_key: rk.into(),
        kind: "episode".into(),
        title: rk.into(),
        year: None,
        summary: None,
        thumb: None,
        show_title: None,
        show_rating_key: Some("show1".into()),
        season_index: Some(s),
        episode_index: Some(ep),
        duration_ms: None,
        view_offset_ms: None,
        view_count: None,
        last_viewed_at: None,
        leaf_count: None,
        viewed_leaf_count: None,
        size_bytes: None,
    };
    let eps = vec![e("a", 1, 1), e("b", 1, 2), e("c", 2, 1)];
    let cur = item("a", "x", 1, 1);
    assert_eq!(logic::next_entry(&eps, &cur).unwrap().rating_key, "b");
    let cur = item("b", "x", 1, 2);
    assert_eq!(logic::next_entry(&eps, &cur).unwrap().rating_key, "c");
    let cur = item("c", "x", 1, 1);
    let mut cur = cur;
    cur.season_index = Some(2);
    assert!(logic::next_entry(&eps, &cur).is_none());
}

/// A valid 16-bit mono PCM WAV of `secs` seconds (a quiet tone), playable by mpv.
fn wav(secs: u32) -> Vec<u8> {
    let rate = 8000u32;
    let n = rate * secs;
    let mut v = Vec::with_capacity(44 + n as usize * 2);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + n * 2).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes()); // PCM
    v.extend_from_slice(&1u16.to_le_bytes()); // mono
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * 2).to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(n * 2).to_le_bytes());
    for i in 0..n {
        let s = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 2000.0) as i16;
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

/// (path+query, X-Plex-Token header) of every request the mock received.
type Hits = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// Minimal PMS: /identity, /library/metadata/1, the media part (with Range) and a sidecar srt.
async fn mock_pms() -> (String, Hits) {
    use axum::body::Body;
    use axum::http::{header, HeaderMap, StatusCode, Uri};
    use axum::response::Response;
    let hits: Hits = Arc::default();
    let media = Arc::new(wav(12));
    let h2 = hits.clone();
    let handler = move |uri: Uri, headers: HeaderMap| {
        let hits = h2.clone();
        let media = media.clone();
        async move {
            let token = headers
                .get("x-plex-token")
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            hits.lock().unwrap().push((uri.to_string(), token));
            let json = |v: serde_json::Value| {
                Response::builder()
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(v.to_string()))
                    .unwrap()
            };
            match uri.path() {
                "/identity" => {
                    json(serde_json::json!({"MediaContainer": {"machineIdentifier": "srv"}}))
                }
                "/library/metadata/1" => json(serde_json::json!({"MediaContainer": {"Metadata": [{
                    "ratingKey": "1", "type": "episode", "title": "Pilot",
                    "grandparentTitle": "Mock Show", "grandparentRatingKey": "show1",
                    "parentIndex": 1, "index": 1, "duration": 12000, "viewOffset": 3000,
                    "Media": [{"duration": 12000, "Part": [{
                        "key": "/library/parts/1/2/file.wav", "size": media.len(), "container": "wav",
                        "file": "/data/Mock Show/S01E01.wav",
                        "Stream": [
                            {"id": 4, "streamType": 2, "codec": "pcm", "languageCode": "eng"},
                            {"id": 5, "streamType": 3, "codec": "srt", "languageCode": "eng",
                             "displayTitle": "English (SRT External)", "key": "/library/streams/5"}
                        ]}]}]
                }]}})),
                "/library/parts/1/2/file.wav" => {
                    let start = headers
                        .get(header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|r| r.strip_prefix("bytes="))
                        .and_then(|r| r.split('-').next())
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0)
                        .min(media.len());
                    let total = media.len();
                    let mut b = Response::builder()
                        .header(header::CONTENT_TYPE, "audio/wav")
                        .header(header::ACCEPT_RANGES, "bytes");
                    if headers.contains_key(header::RANGE) {
                        b = b.status(StatusCode::PARTIAL_CONTENT).header(
                            header::CONTENT_RANGE,
                            format!("bytes {start}-{}/{total}", total - 1),
                        );
                    }
                    b.body(Body::from(media[start..].to_vec())).unwrap()
                }
                "/library/streams/5" => Response::builder()
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from(
                        "1\n00:00:00,000 --> 00:00:20,000\nStreamed subtitle\n\n",
                    ))
                    .unwrap(),
                _ => Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Body::empty())
                    .unwrap(),
            }
        }
    };
    let router = axum::Router::new().fallback(handler);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), hits)
}

/// play() on an item that isn't downloaded streams it from the (mock) server: token sent as a
/// header (never in the URL), remote resume point used, sidecar subtitle fetched from the server,
/// progress recorded locally, item metadata upserted without local_path.
#[test]
#[ignore]
fn smoke_stream_from_mock_server() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _enter = rt.enter();
    let (base, hits) = rt.block_on(mock_pms());
    let (_tmp, app) = test_app();
    app.db
        .upsert_server(&crate::model::ServerInfo {
            id: "srv".into(),
            name: "Mock".into(),
            access_token: "secret-token".into(),
            owned: true,
            connections: vec![crate::model::ServerConnection {
                uri: base.clone(),
                local: true,
                relay: false,
            }],
            best_uri: None,
            last_seen: None,
        })
        .unwrap();
    let r = ItemRef {
        server_id: "srv".into(),
        rating_key: "1".into(),
    };
    assert!(app.db.item(&r).unwrap().is_none());

    app.player
        .play_with(&app, &r, false, Mode::Auto, HEADLESS)
        .unwrap();
    let st = app.player.status();
    assert_eq!(st.source.as_deref(), Some("stream"));
    assert!(st.active);
    // Resumed from the server's viewOffset (3 s) and advancing.
    assert!(wait_until(Duration::from_secs(15), || app
        .player
        .status()
        .position_ms
        > 4000));

    let mpv = app.player.active().unwrap().mpv.clone();
    let has_sub = wait_until(Duration::from_secs(10), || {
        let n = mpv.get_i64("track-list/count").unwrap_or(0);
        (0..n).any(|i| {
            mpv.get_string(&format!("track-list/{i}/type")).as_deref() == Some("sub")
                && mpv.get_flag(&format!("track-list/{i}/selected")) == Some(true)
        })
    });
    assert!(has_sub, "streamed subtitle not added/selected");
    drop(mpv);
    assert!(app.player.stop());

    let hits = hits.lock().unwrap().clone();
    println!("{hits:#?}");
    let media: Vec<_> = hits
        .iter()
        .filter(|(u, _)| u.starts_with("/library/parts/"))
        .collect();
    assert!(!media.is_empty(), "media never requested");
    for (u, t) in &media {
        assert_eq!(t.as_deref(), Some("secret-token"), "token header on {u}");
        assert!(
            !u.contains("secret-token") && u.contains("download=0"),
            "{u}"
        );
    }
    assert!(hits
        .iter()
        .any(|(u, t)| u == "/library/streams/5" && t.as_deref() == Some("secret-token")));

    let item = app.db.item(&r).unwrap().expect("item upserted");
    assert!(item.local_path.is_none());
    assert_eq!(item.title, "Pilot");
    let ws = app.db.watch_state(&r).unwrap().expect("progress recorded");
    println!("{ws:?}");
    assert!(ws.view_offset_ms >= 4000 && !ws.watched, "{ws:?}");
}

/// Live: stream Criminal Minds S04E07 (126433) from vm-plex-win10 headless for ~10 s. Uses a test
/// Reporter and an in-memory db, so nothing is reported to the real server.
#[test]
#[ignore]
fn live_stream_real_server() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let secrets = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dev-secrets");
    let token = std::fs::read_to_string(secrets.join("account_token.txt")).expect("cached token");
    let db = crate::db::Db::open_in_memory().unwrap();
    db.kv_set("client_id", "plex-offline-devtest").unwrap();
    db.set_account_token(Some(token.trim())).unwrap();
    let plex = crate::plex::Plex::new(db.clone(), db.client_id().unwrap()).unwrap();
    let (conn, details) = rt.block_on(async {
        let servers = plex.refresh_servers().await.unwrap();
        let s = servers
            .iter()
            .find(|s| s.name == "vm-plex-win10")
            .expect("server");
        let conn = plex.connect(&s.id).await.unwrap();
        let d = conn.details("126433").await.unwrap();
        (conn, d)
    });
    println!(
        "streaming {} via {}",
        details.item.display_name(),
        conn.base_url
    );
    let req = stream_request_parts(&conn, details, None, &[], &["en".into()], true).unwrap();
    assert!(!req.path.contains(&conn.token));
    let rec = Arc::new(Recorder::default());
    let a = session::start(&load_lib(), &headless_opts(), req, rec.clone(), 1, None).unwrap();
    let mpv = a.mpv.clone();
    assert!(
        wait_until(Duration::from_secs(30), || mpv
            .get_f64("time-pos")
            .is_some_and(|p| p > 0.5)),
        "stream did not start"
    );
    let t0 = mpv.get_f64("time-pos").unwrap();
    std::thread::sleep(Duration::from_secs(10));
    let t1 = mpv.get_f64("time-pos").unwrap();
    println!(
        "time-pos {t0:.1} -> {t1:.1}, duration {:?}",
        mpv.get_f64("duration")
    );
    assert!(t1 - t0 > 5.0, "playback did not advance");
    drop(mpv);
    a.quit();
    assert!(a.wait(Duration::from_secs(10)));
    println!("{:?}", rec.calls());
}

// ---------- early end-of-file (truncated file / lost connection) ----------

/// A local file that ends long before its known duration: real position recorded, warning
/// notice, no autoplay.
#[test]
#[ignore]
fn smoke_local_truncated_file() {
    let lib = load_lib();
    let rec = Arc::new(Recorder::default());
    rec.next
        .lock()
        .unwrap()
        .push(req(item("2", &lavfi(2), 2000, 2)));
    // Plex says 30 s; the "file" ends after 3 s.
    let a = session::start(
        &lib,
        &headless_opts(),
        req(item("1", &lavfi(3), 30_000, 1)),
        rec.clone(),
        1,
        None,
    )
    .unwrap();
    assert!(a.wait(Duration::from_secs(20)));
    let calls = rec.calls();
    println!("{calls:#?}");
    let (p, _) = calls
        .iter()
        .find_map(|c| match c {
            Call::Stopped(k, p, d) if k == "1" => Some((*p, *d)),
            _ => None,
        })
        .expect("stop reported");
    assert!(
        (2000..=3500).contains(&p),
        "actual position recorded, not the duration: {p}"
    );
    assert!(calls
        .iter()
        .any(|c| matches!(c, Call::Notice(m) if m.contains("ended early"))));
    assert_eq!(
        rec.next.lock().unwrap().len(),
        1,
        "no autoplay after an early end"
    );
}

/// Serves a 40 s WAV. The first `cut_requests` media requests end after 4 s of audio (claiming
/// that's the whole file, like a dropped connection would look); later requests get everything.
/// Requests starting past the cut while cutting get 416. Returns (base url, media request count).
async fn mock_flaky_media(cut_requests: usize) -> (String, Arc<AtomicU64>) {
    use axum::body::Body;
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::Response;
    let media = Arc::new(wav(40));
    let cut = 44 + 4 * 16_000;
    let count = Arc::new(AtomicU64::new(0));
    let c2 = count.clone();
    let handler = move |headers: HeaderMap| {
        let media = media.clone();
        let count = c2.clone();
        async move {
            let n = count.fetch_add(1, Ordering::SeqCst) as usize;
            let end = if n < cut_requests { cut } else { media.len() };
            let start = headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|r| r.strip_prefix("bytes="))
                .and_then(|r| r.split('-').next())
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            if start >= end {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{end}"))
                    .body(Body::empty())
                    .unwrap();
            }
            let mut b = Response::builder()
                .header(header::CONTENT_TYPE, "audio/wav")
                .header(header::ACCEPT_RANGES, "bytes");
            if headers.contains_key(header::RANGE) {
                b = b.status(StatusCode::PARTIAL_CONTENT).header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{}/{end}", end - 1),
                );
            }
            b.body(Body::from(media[start..end].to_vec())).unwrap()
        }
    };
    let router =
        axum::Router::new().route("/library/parts/1/2/file.wav", axum::routing::get(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), count)
}

/// Headless and 4x speed (the 40 s test file plays in ~10 s).
fn fast_opts() -> Vec<(String, String)> {
    let mut o = headless_opts();
    o.push(("speed".into(), "4".into()));
    o
}

fn stream_req(base: &str) -> PlayRequest {
    let mut r = req(item(
        "1",
        &format!("{base}/library/parts/1/2/file.wav?download=0"),
        40_000,
        1,
    ));
    r.source = Source::Stream;
    r.headers = Some(logic::http_header_fields("tok", "cid", "Plex Offline"));
    r
}

/// The connection never recovers: reconnect attempts, then the real position is recorded
/// (not "watched"), a "Connection lost at 0:0x" notice, and no autoplay.
#[test]
#[ignore]
fn smoke_stream_connection_lost() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, count) = rt.block_on(mock_flaky_media(usize::MAX));
    let rec = Arc::new(Recorder::default());
    rec.next
        .lock()
        .unwrap()
        .push(req(item("2", &lavfi(2), 2000, 2)));
    let a = session::start(
        &load_lib(),
        &fast_opts(),
        stream_req(&base),
        rec.clone(),
        1,
        None,
    )
    .unwrap();
    assert!(a.wait(Duration::from_secs(60)), "session did not finish");
    let calls = rec.calls();
    println!(
        "{calls:#?} media requests: {}",
        count.load(Ordering::SeqCst)
    );
    let stops: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            Call::Stopped(_, p, _) => Some(*p),
            _ => None,
        })
        .collect();
    assert_eq!(stops.len(), 1, "one stop, after giving up: {stops:?}");
    assert!(
        (1500..=5000).contains(&stops[0]),
        "real position, not the duration: {stops:?}"
    );
    assert!(calls
        .iter()
        .any(|c| matches!(c, Call::Notice(m) if m.contains("Connection lost at 0:0"))));
    assert_eq!(
        rec.next.lock().unwrap().len(),
        1,
        "no autoplay after a lost connection"
    );
    assert!(
        count.load(Ordering::SeqCst) >= 3,
        "reconnects were attempted"
    );
}

/// The connection drops once and comes back: playback resumes from where it stopped and
/// reaches the real end (counted as watched, autoplay proceeds).
#[test]
#[ignore]
fn smoke_stream_reconnects() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (base, _count) = rt.block_on(mock_flaky_media(1));
    let rec = Arc::new(Recorder::default());
    rec.next
        .lock()
        .unwrap()
        .push(req(item("2", &lavfi(1), 1000, 2)));
    let a = session::start(
        &load_lib(),
        &fast_opts(),
        stream_req(&base),
        rec.clone(),
        1,
        None,
    )
    .unwrap();
    assert!(a.wait(Duration::from_secs(60)), "session did not finish");
    let calls = rec.calls();
    println!("{calls:#?}");
    // While reconnecting, progress was saved at the drop point (~4 s); no stop for item 1 then.
    assert!(calls
        .iter()
        .any(|c| matches!(c, Call::Progress(k, p, _, _) if k == "1" && (1500..=5000).contains(p))));
    let stops1: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            Call::Stopped(k, p, d) if k == "1" => Some((*p, *d)),
            _ => None,
        })
        .collect();
    assert_eq!(stops1.len(), 1, "{stops1:?}");
    assert!(
        stops1[0].0 >= 39_000,
        "reached the real end after reconnecting: {stops1:?}"
    );
    assert!(rec.next.lock().unwrap().is_empty(), "autoplay proceeded");
    assert!(
        !calls.iter().any(|c| matches!(c, Call::Notice(_))),
        "{calls:?}"
    );
}

// ---------------------------------------------------------------- platform player seam

use super::native::{
    NativeEndReason, NativePlayRequest, NativePlayer, NativePlayerEvent as Ev, NativeSession,
};

#[derive(Default)]
struct FakeNative {
    played: Mutex<Vec<NativePlayRequest>>,
    stops: AtomicU64,
    closed: AtomicU64,
}

impl NativePlayer for FakeNative {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn available(&self) -> Result<()> {
        Ok(())
    }
    fn play(&self, req: &NativePlayRequest) -> Result<()> {
        self.played.lock().unwrap().push(req.clone());
        Ok(())
    }
    fn stop(&self, _session_id: u64) {
        self.stops.fetch_add(1, Ordering::SeqCst);
    }
    fn set_paused(&self, _session_id: u64, _paused: bool) -> Result<()> {
        Ok(())
    }
    fn seek(&self, _session_id: u64, _position_ms: i64) -> Result<()> {
        Ok(())
    }
    fn closed(&self, _session_id: u64) {
        self.closed.fetch_add(1, Ordering::SeqCst);
    }
}

fn native_session(
    r: PlayRequest,
) -> (Arc<FakeNative>, Arc<Recorder>, Arc<NativeSession>) {
    let np = Arc::new(FakeNative::default());
    let rec = Arc::new(Recorder::default());
    let s = NativeSession::start(7, np.clone(), rec.clone(), r, vec!["ja".into()]).unwrap();
    (np, rec, s)
}

#[test]
fn native_request_carries_headers_subs_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let srt = dir.path().join("e1.en.srt");
    std::fs::write(&srt, "1\n00:00:01,000 --> 00:00:02,000\nhi\n").unwrap();
    let mut r = req(item("e1", "http://srv/library/parts/1/file.mkv", 60_000, 1));
    r.source = Source::Stream;
    r.headers = Some(logic::http_header_fields("tok", "cid", "Plex Offline"));
    r.start_ms = 12_000;
    r.subs = vec![
        SubSpec {
            url: dir.path().join("missing.srt").to_string_lossy().into(),
            title: None,
            language: Some("en".into()),
            forced: false,
            hearing_impaired: false,
            codec: None,
        },
        SubSpec {
            url: srt.to_string_lossy().into(),
            title: None,
            language: Some("en".into()),
            forced: false,
            hearing_impaired: false,
            codec: None,
        },
    ];
    let n = super::native::to_native(&r, 3, &["ja".into()]);
    assert_eq!(n.session_id, 3);
    assert_eq!(n.source, "stream");
    assert_eq!(n.start_ms, 12_000);
    assert_eq!(n.headers.get("X-Plex-Token").map(String::as_str), Some("tok"));
    assert_eq!(n.headers.get("X-Plex-Product").map(String::as_str), Some("Plex Offline"));
    // The missing file is dropped; the existing one is preselected (preferred language).
    assert_eq!(n.subtitles.len(), 1);
    assert!(n.subtitles[0].selected);
    assert_eq!(n.subtitles[0].codec.as_deref(), Some("srt"), "from the extension");
    // Plex sidecar URLs have no extension: the stream's codec is passed on.
    r.subs = vec![SubSpec {
        url: "http://srv/library/streams/5".into(),
        title: None,
        language: Some("en".into()),
        forced: false,
        hearing_impaired: false,
        codec: Some("ASS".into()),
    }];
    let n2 = super::native::to_native(&r, 3, &[]);
    assert_eq!(n2.subtitles[0].codec.as_deref(), Some("ass"));
    r.subs[0].codec = None;
    assert_eq!(super::native::to_native(&r, 3, &[]).subtitles[0].codec, None);
    assert_eq!(n.audio_languages, vec!["ja".to_string()]);
    let json = serde_json::to_value(&n).unwrap();
    assert_eq!(json["rating_key"], "e1");
    // Events parse from the JSON the Kotlin side sends.
    let ev: Ev = serde_json::from_str(
        r#"{"type":"ended","position_ms":5,"duration_ms":10,"reason":"eof"}"#,
    )
    .unwrap();
    assert_eq!(
        ev,
        Ev::Ended { position_ms: 5, duration_ms: 10, reason: NativeEndReason::Eof, error: None }
    );
}

#[test]
fn native_session_reports_like_mpv() {
    let (np, rec, s) = native_session(req(item("e1", "/m/e1.mkv", 100_000, 1)));
    assert_eq!(np.played.lock().unwrap().len(), 1);
    assert_eq!(s.status().backend.as_deref(), Some("fake"));
    s.on_event(Ev::Loaded { duration_ms: 100_000 });
    // First progress isn't reported until REPORT_EVERY elapsed; a pause is reported at once.
    s.on_event(Ev::Progress { position_ms: 5_000, duration_ms: 100_000, paused: false });
    s.on_event(Ev::Progress { position_ms: 6_000, duration_ms: 100_000, paused: true });
    assert_eq!(rec.calls(), vec![Call::Progress("e1".into(), 6_000, 100_000, true)]);
    s.on_event(Ev::Ended {
        position_ms: 30_000,
        duration_ms: 100_000,
        reason: NativeEndReason::Stopped,
        error: None,
    });
    assert_eq!(
        rec.calls()[1..],
        [Call::Stopped("e1".into(), 30_000, 100_000), Call::Finished]
    );
    assert!(s.is_done());
    assert!(!s.status().active);
    // Late events are ignored.
    s.on_event(Ev::Progress { position_ms: 1, duration_ms: 1, paused: false });
    assert_eq!(rec.calls().len(), 3);
}

#[test]
fn native_session_eof_counts_as_watched_and_autoplays() {
    let (np, rec, s) = native_session(req(item("e1", "/m/e1.mkv", 100_000, 1)));
    rec.next.lock().unwrap().push(req(item("e2", "/m/e2.mkv", 90_000, 2)));
    s.on_event(Ev::Progress { position_ms: 50_000, duration_ms: 100_000, paused: false });
    assert_eq!(rec.prefetches.load(Ordering::SeqCst), 1, "prefetch near the end");
    s.on_event(Ev::Ended {
        position_ms: 99_000,
        duration_ms: 100_000,
        reason: NativeEndReason::Eof,
        error: None,
    });
    // Full duration reported (watched), then the next episode starts in the same session.
    assert_eq!(rec.calls(), vec![Call::Stopped("e1".into(), 100_000, 100_000)]);
    let played = np.played.lock().unwrap().clone();
    assert_eq!(played.len(), 2);
    assert_eq!(played[1].rating_key, "e2");
    assert_eq!(played[1].session_id, 7);
    assert!(played[1].message.as_deref().unwrap().starts_with("Next: "));
    assert!(!s.is_done());
    assert_eq!(np.closed.load(Ordering::SeqCst), 0, "player stays open for the next episode");
    assert_eq!(s.status().playing.unwrap().rating_key, "e2");
    // Early EOF of a local file: position kept, user warned, session over.
    s.on_event(Ev::Loaded { duration_ms: 90_000 });
    s.on_event(Ev::Ended {
        position_ms: 20_000,
        duration_ms: 90_000,
        reason: NativeEndReason::Eof,
        error: None,
    });
    let calls = rec.calls();
    assert_eq!(calls[1], Call::Stopped("e2".into(), 20_000, 90_000));
    assert!(matches!(&calls[2], Call::Notice(m) if m.contains("ended early")));
    assert_eq!(calls[3], Call::Finished);
    assert_eq!(np.closed.load(Ordering::SeqCst), 1, "session over: player may close");
}

/// The player sent `ended` (eof) and the core is looking up the next episode when the user
/// stops (Back on "Up next", or Player::stop giving up after its timeout): no autoplay.
#[test]
fn native_session_stop_during_next_lookup_cancels_autoplay() {
    let (np, rec, s) = native_session(req(item("e1", "/m/e1.mkv", 100_000, 1)));
    rec.next.lock().unwrap().push(req(item("e2", "/m/e2.mkv", 90_000, 2)));
    rec.next_delay_ms.store(400, Ordering::SeqCst);
    s.on_event(Ev::Progress { position_ms: 50_000, duration_ms: 100_000, paused: false });
    let worker = {
        let s = s.clone();
        std::thread::spawn(move || {
            s.on_event(Ev::Ended {
                position_ms: 100_000,
                duration_ms: 100_000,
                reason: NativeEndReason::Eof,
                error: None,
            })
        })
    };
    std::thread::sleep(Duration::from_millis(100));
    // The fake never confirms: stop() times out while the lookup is still running.
    s.stop(Duration::from_millis(50));
    worker.join().unwrap();
    assert_eq!(np.played.lock().unwrap().len(), 1, "the next episode must not start");
    assert!(s.is_done());
    assert_eq!(np.closed.load(Ordering::SeqCst), 1, "player told to close");
    assert_eq!(
        rec.calls(),
        vec![Call::Stopped("e1".into(), 100_000, 100_000), Call::Finished]
    );
}

#[test]
fn native_session_load_error_and_unconfirmed_stop() {
    let (_np, rec, s) = native_session(req(item("e1", "/m/e1.mkv", 100_000, 1)));
    s.on_event(Ev::Ended {
        position_ms: 0,
        duration_ms: 0,
        reason: NativeEndReason::Error,
        error: Some("decoder".into()),
    });
    assert!(matches!(&rec.calls()[0], Call::Notice(m) if m.contains("Could not play") && m.contains("decoder")));
    assert_eq!(rec.calls()[1], Call::Finished);

    // A player that never confirms the stop: the last known position is still reported.
    let (np, rec, s) = native_session(req(item("e1", "/m/e1.mkv", 100_000, 1)));
    s.on_event(Ev::Progress { position_ms: 42_000, duration_ms: 100_000, paused: false });
    s.stop(Duration::from_millis(50));
    assert_eq!(np.stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        rec.calls(),
        vec![Call::Stopped("e1".into(), 42_000, 100_000), Call::Finished]
    );
}
