//! Player tests. The `#[ignore]` smoke tests need libmpv-2.dll (run tools/fetch-libmpv.ps1) and
//! play lavfi test sources with vo=null/ao=null, so no window or media files are needed:
//! `cargo test player -- --ignored --test-threads=1`
use super::session::{self, PlayRequest, Reporter};
use super::*;
use crate::model::{ItemKind, Subtitle};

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
        start_ms: 0,
        subs: vec![],
        sub_prefs: vec!["en".into()],
        osd: None,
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
    shutdown: AtomicBool,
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
    fn next(&self, _finished: &Item) -> Option<PlayRequest> {
        self.next.lock().unwrap().pop()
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
    r.subs.push(Subtitle {
        id: 1,
        server_id: "srv".into(),
        rating_key: "1".into(),
        language: Some("eng".into()),
        codec: Some("srt".into()),
        source: "manual".into(),
        forced: false,
        hearing_impaired: false,
        title: Some("English".into()),
        local_path: srt.to_string_lossy().into_owned(),
        created_at: 0,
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
        .play_with(&app, &a.item_ref(), false, HEADLESS)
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
        .play_with(&app, &b.item_ref(), false, HEADLESS)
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

/// External fallback is not exercised automatically (it would launch the default program);
/// this checks that missing files / unknown items are rejected before anything is opened.
#[test]
fn play_rejects_missing_file() {
    let (_tmp, app) = test_app();
    let mut a = item("1", "C:/definitely/missing/file.mkv", 1000, 1);
    app.db.upsert_item(&a).unwrap();
    assert!(app.player.play(&app, &a.item_ref(), false).is_err());
    a.rating_key = "unknown".into();
    assert!(app.player.play(&app, &a.item_ref(), false).is_err());
}
