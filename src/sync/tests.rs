//! Service-level tests (local state updates) + live `#[ignore]` test.
use super::window::{self, EpisodeState};
use super::*;
use crate::app::{App, Paths};
use crate::db::Db;

fn test_app() -> (Arc<App>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    let app = App::new(db, Paths::for_dir(dir.path().to_path_buf())).unwrap();
    (app, dir)
}

fn r(k: &str) -> ItemRef {
    ItemRef {
        server_id: "srv".into(),
        rating_key: k.into(),
    }
}

#[test]
fn progress_marks_dirty_and_counts_view_once() {
    let (app, _d) = test_app();
    let s = &app.sync;
    s.record_progress(&app, &r("1"), 100_000, 1_000_000, false)
        .unwrap();
    let w = app.db.watch_state(&r("1")).unwrap().unwrap();
    assert_eq!(w.view_offset_ms, 100_000);
    assert!(!w.watched && w.dirty && w.last_viewed_at.is_some());

    // Cross the 90% threshold: watched, count 1, offset reset.
    s.record_progress(&app, &r("1"), 920_000, 1_000_000, false)
        .unwrap();
    s.record_progress(&app, &r("1"), 950_000, 1_000_000, false)
        .unwrap();
    s.record_stop(&app, &r("1"), 990_000, 1_000_000).unwrap();
    let w = app.db.watch_state(&r("1")).unwrap().unwrap();
    assert!(w.watched);
    assert_eq!(w.view_count, 1);
    assert_eq!(w.view_offset_ms, 0);

    // A new viewing (rewatch) counts again.
    s.record_progress(&app, &r("1"), 10_000, 1_000_000, false)
        .unwrap();
    let w = app.db.watch_state(&r("1")).unwrap().unwrap();
    assert!(w.watched);
    assert_eq!(w.view_offset_ms, 10_000);
    s.record_stop(&app, &r("1"), 999_000, 1_000_000).unwrap();
    assert_eq!(app.db.watch_state(&r("1")).unwrap().unwrap().view_count, 2);
}

#[test]
fn local_updated_at_strictly_increases() {
    let (app, _d) = test_app();
    for i in 1..5 {
        app.sync
            .record_progress(&app, &r("2"), i * 1000, 1_000_000, true)
            .unwrap();
    }
    let a = app
        .db
        .watch_state(&r("2"))
        .unwrap()
        .unwrap()
        .local_updated_at;
    app.sync
        .record_progress(&app, &r("2"), 9000, 1_000_000, true)
        .unwrap();
    let b = app
        .db
        .watch_state(&r("2"))
        .unwrap()
        .unwrap()
        .local_updated_at;
    assert!(b > a);
}

#[test]
fn set_watched_and_unwatched() {
    let (app, _d) = test_app();
    app.sync.set_watched(&app, &r("3"), true).unwrap();
    let w = app.db.watch_state(&r("3")).unwrap().unwrap();
    assert!(w.watched && w.dirty);
    assert_eq!(w.view_count, 1);
    // Marking again is a no-op (no double count).
    app.sync.set_watched(&app, &r("3"), true).unwrap();
    assert_eq!(app.db.watch_state(&r("3")).unwrap().unwrap().view_count, 1);
    app.sync.set_watched(&app, &r("3"), false).unwrap();
    let w = app.db.watch_state(&r("3")).unwrap().unwrap();
    assert!(!w.watched && w.dirty);
    assert_eq!((w.view_count, w.view_offset_ms), (0, 0));
}

#[test]
fn unwatch_intent_only_from_explicit_unwatch() {
    let (app, _d) = test_app();
    // Progress alone never records an unwatch intent.
    app.sync
        .record_progress(&app, &r("5"), 120_000, 1_000_000, true)
        .unwrap();
    assert!(!has_unwatch_intent(&app.db, &r("5")));
    // Explicit unwatch does (even if the local copy already said unwatched)...
    app.sync.set_watched(&app, &r("5"), false).unwrap();
    assert!(has_unwatch_intent(&app.db, &r("5")));
    // ...and watched again clears it.
    app.sync.set_watched(&app, &r("5"), true).unwrap();
    assert!(!has_unwatch_intent(&app.db, &r("5")));
    // Crossing the threshold during playback clears it too.
    app.sync.set_watched(&app, &r("6"), false).unwrap();
    app.sync
        .record_stop(&app, &r("6"), 990_000, 1_000_000)
        .unwrap();
    assert!(!has_unwatch_intent(&app.db, &r("6")));
}

#[test]
fn playing_tracking() {
    let (app, _d) = test_app();
    app.sync
        .record_progress(&app, &r("4"), 1000, 1_000_000, false)
        .unwrap();
    assert!(app.sync.is_playing(&r("4")));
    app.sync
        .record_stop(&app, &r("4"), 2000, 1_000_000)
        .unwrap();
    assert!(!app.sync.is_playing(&r("4")));
}

/// Live: compute the Show-rule window for "Criminal Minds" on the owned server. Read-only.
#[tokio::test]
#[ignore]
async fn live_criminal_minds_window() {
    // Secrets dir can be overridden (e.g. when building from a copy of the tree).
    let dir = std::env::var("PLEX_OFFLINE_SECRETS_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("dev-secrets"));
    let token = std::fs::read_to_string(dir.join("account_token.txt")).expect("token file");
    let db = Db::open_in_memory().unwrap();
    db.set_account_token(Some(token.trim())).unwrap();
    let plex = crate::plex::Plex::new(db.clone(), "plex-offline-sync-live-test".into()).unwrap();
    let servers = plex.refresh_servers().await.expect("servers");
    let owned = servers.iter().find(|s| s.owned).expect("owned server");
    println!("server: {}", owned.name);
    let conn = plex.connect(&owned.id).await.expect("connect");
    let hits = conn.search("Criminal Minds").await.expect("search");
    let show = hits
        .iter()
        .find(|e| e.kind == "show")
        .expect("show not found");
    let eps = conn
        .show_episodes(&show.rating_key)
        .await
        .expect("episodes");
    let states: Vec<EpisodeState> = eps
        .iter()
        .map(|e| EpisodeState {
            rating_key: e.rating_key.clone(),
            season: e.season_index.unwrap_or(0),
            episode: e.episode_index.unwrap_or(0),
            watched: e.view_count.unwrap_or(0) > 0,
            view_offset_ms: e.view_offset_ms.unwrap_or(0),
        })
        .collect();
    let watched = states.iter().filter(|s| s.watched).count();
    println!("{} episodes, {} watched", states.len(), watched);
    if let Some(last) = window::prepare(states.clone(), false, None)
        .iter()
        .rev()
        .find(|s| s.watched)
    {
        println!("last watched: S{:02}E{:02}", last.season, last.episode);
    }
    let keys = window::show_window(states, 5, false);
    println!("window (keep 5):");
    for k in &keys {
        let e = eps.iter().find(|e| &e.rating_key == k).unwrap();
        println!(
            "  S{:02}E{:02} {} (key {}, offset {:?}, views {:?})",
            e.season_index.unwrap_or(0),
            e.episode_index.unwrap_or(0),
            e.title,
            k,
            e.view_offset_ms,
            e.view_count
        );
    }
    assert!(keys.len() <= 5);
}

#[test]
fn first_row_seeded_from_remote_and_new_view_marked() {
    let (app, _d) = test_app();
    app.sync.inner().remote_cache.insert(
        r("7"),
        RemoteWatch {
            rating_key: "7".into(),
            view_offset_ms: 0,
            view_count: 2,
            last_viewed_at: Some(1_700_000_000_000),
            duration_ms: Some(1_000_000),
        },
    );
    app.sync
        .record_stop(&app, &r("7"), 995_000, 1_000_000)
        .unwrap();
    let w = app.db.watch_state(&r("7")).unwrap().unwrap();
    assert!(w.watched && w.dirty);
    assert_eq!(w.view_count, 3, "counted above the remote count");
    assert!(new_view_at(&app.db, &r("7")).is_some());
    // No cache: still marked as a new view, so push_plan scrobbles it.
    app.sync
        .record_stop(&app, &r("8"), 995_000, 1_000_000)
        .unwrap();
    assert!(new_view_at(&app.db, &r("8")).is_some());
    // Explicit unwatch drops the marker.
    app.sync.set_watched(&app, &r("8"), false).unwrap();
    assert!(new_view_at(&app.db, &r("8")).is_none());
}
