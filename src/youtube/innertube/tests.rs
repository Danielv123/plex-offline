use super::*;
use crate::{
    db::Db,
    youtube::{self, history, Clip},
};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const ACCOUNT: &str = "UC0000000000000000000000";
const AUTHOR: &str = "UC1111111111111111111111";
const A: &str = "v12345678_A";
const B: &str = "v12345678_B";
const C: &str = "v12345678_C";

#[tokio::test]
#[ignore = "Live public metadata check, no account or media"]
async fn public_web_protocol() -> Result<()> {
    let client = InnerTube::new()?;
    let found = client
        .search("Rust programming RustConf 2025 async rust")
        .await?;
    ensure!(found.len() >= 3 && found.iter().all(|v| valid_id(&v.id) && !v.title.is_empty()));
    ensure!(found.iter().any(|v| youtube::valid_channel(&v.channel)));
    let related = client.related(&found[0].id).await?;
    ensure!(related.len() >= 2 && related.iter().all(|v| v.id != found[0].id));
    let uploads = client.uploads("UC_x5XG1OV2P6uZZ5FSM9Ttw").await?;
    ensure!(uploads.len() >= 3 && uploads.iter().all(|v| v.author == "Google for Developers"));
    let info = client.player(&found[0].id, None).await?;
    ensure!(player::duration(&info)? > 0);
    println!(
        "{} results, {} related videos, {} channel uploads, player status {}",
        found.len(),
        related.len(),
        uploads.len(),
        info["playabilityStatus"]["status"]
    );
    Ok(())
}

fn legacy(id: &str, pct: i64) -> Value {
    json!({"videoRenderer":{"videoId":id,"title":{"runs":[{"text":"Example "},{"text":id}]},
        "ownerText":{"runs":[{"text":"A creator","navigationEndpoint":{"browseEndpoint":{"browseId":AUTHOR}}}]},
        "publishedTimeText":{"simpleText":"3 hours ago"},"lengthText":{"simpleText":"1:40"},
        "thumbnailOverlays":[{"thumbnailOverlayResumePlaybackRenderer":{"percentDurationWatched":pct}}]}})
}

fn lockup(id: &str) -> Value {
    json!({"lockupViewModel":{"contentId":id,"contentType":"LOCKUP_CONTENT_TYPE_VIDEO",
        "metadata":{"lockupMetadataViewModel":{"title":{"content":"Lecture"},
            "image":{"decoratedAvatarViewModel":{"rendererContext":{"commandContext":{"onTap":{
                "innertubeCommand":{"browseEndpoint":{"browseId":AUTHOR}}
            }}}}},
            "metadata":{"contentMetadataViewModel":{"metadataRows":[{"metadataParts":[{"text":{"content":"Speaker"}}]},
                {"metadataParts":[{"text":{"content":"2w ago"}}]}]}}}},
        "contentImage":{"thumbnailViewModel":{"overlays":[{"thumbnailBottomOverlayViewModel":{
            "badges":[{"thumbnailBadgeViewModel":{"text":"1:02:03"}}],
            "progressBar":{"thumbnailOverlayProgressBarViewModel":{"startPercent":25}}}}]}}}})
}

fn signed(mut data: Value) -> Value {
    data["responseContext"] = json!({"mainAppWebResponseContext":{"loggedOut":false}});
    data
}

#[test]
fn progress_prefers_a_matching_time_and_fractional_values_cannot_invent_completion() -> Result<()> {
    let mut item = lockup(A);
    let modern = &mut item["lockupViewModel"];
    modern["contentImage"]["thumbnailViewModel"]["overlays"][0]
        ["thumbnailBottomOverlayViewModel"]["progressBar"] = json!({"startPercent":99.9});
    modern["rendererContext"] = json!({"commandContext":{"onTap":{"innertubeCommand":{"watchEndpoint":{
        "videoId":A,"startTimeSeconds":"37"}}}}});
    let mut disabled = legacy(B, 100);
    disabled["videoRenderer"]["isPlayable"] = json!(false);
    let mut wrong = item.clone();
    wrong["lockupViewModel"]["contentId"] = json!(C);
    let parsed = parse::page(
        &page(json!([item, wrong, disabled])),
        Shelf::History,
        false,
        now(),
    )?;
    assert_eq!(parsed.items.len(), 2);
    assert_eq!(parsed.items[0].position, 37_000);
    assert!(!parsed.items[1].watched);
    assert_eq!(parsed.items[1].position, 3_723_000 * 99 / 100);
    Ok(())
}

fn page(items: Value) -> Value {
    signed(
        json!({"contents":{"twoColumnBrowseResultsRenderer":{"tabs":[{"tabRenderer":{
        "selected":true,"content":{"richGridRenderer":{"contents":items}}}}]}}}),
    )
}

#[test]
fn reads_the_selected_feed_and_excludes_unrelated_controls() -> Result<()> {
    let mut value = page(json!([{"adSlotRenderer":{"contents":[legacy(C,0)]}},
        {"richItemRenderer":{"content":lockup(B)}},legacy(A,40),legacy(A,0),legacy("bad",0),
        {"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"next"}}}}]));
    value["contents"]["twoColumnBrowseResultsRenderer"]["tabs"]
        .as_array_mut()
        .unwrap()
        .insert(
            0,
            json!({"tabRenderer":{"content":{"contents":[legacy(C,0)]}}}),
        );
    let t = now();
    let r = parse::page(&value, Shelf::Home, false, t)?;
    assert_eq!(r.items.len(), 2);
    assert_eq!(r.items[0].video.id, B);
    assert_eq!(r.items[0].video.channel, AUTHOR);
    assert_eq!(r.items[0].video.author, "Speaker");
    assert_eq!(r.items[0].video.published, t - 14 * 86_400_000);
    assert_eq!(r.items[0].duration, 3_723_000);
    assert_eq!(r.items[0].position, 930_750);
    assert_eq!(r.items[1].position, 40000);
    assert_eq!(r.items[1].video.title, format!("Example {A}"));
    assert_eq!(r.next.as_deref(), Some("next"));
    assert!(parse::page(
        &json!({"contents":{"unexpected":{}}}),
        Shelf::History,
        false,
        t
    )
    .is_err());
    Ok(())
}

use axum::{
    extract::{OriginalUri, Query},
    response::{IntoResponse, Response},
};
use std::collections::HashMap;
use tokio::sync::Notify;

#[derive(Default)]
struct Service {
    requests: Mutex<Vec<(String, bool, Value)>>,
    progress: Mutex<Vec<HashMap<String, String>>>,
    mode: Mutex<&'static str>,
    entered: Notify,
    resume: Notify,
}

impl Service {
    fn set(&self, mode: &'static str) {
        *self.mode.lock().unwrap() = mode
    }
    fn mode(&self) -> &'static str {
        *self.mode.lock().unwrap()
    }
    async fn pause(&self) {
        self.entered.notify_one();
        self.resume.notified().await;
    }
    fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
    fn reports(&self) -> usize {
        self.progress.lock().unwrap().len()
    }
}

async fn incoming(
    State(service): State<Arc<Service>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let path = uri.path();
    let auth = headers
        .get("authorization")
        .is_some_and(|h| h == "Bearer example");
    service
        .requests
        .lock()
        .unwrap()
        .push((path.to_owned(), auth, body.clone()));
    if body["context"]["client"]["clientName"] != "WEB"
        || body["context"]["client"]["hl"] != "en"
        || body["context"]["client"]["clientVersion"] != WEB_VERSION
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if path == "/browse" && !auth && body["browseId"] == AUTHOR && body["params"] == VIDEOS_TAB {
        let mut data = page(json!([lockup(B), legacy(C, 10)]));
        let id = if service.mode() == "different" {
            ACCOUNT
        } else {
            AUTHOR
        };
        data["metadata"] = json!({"channelMetadataRenderer":{"externalId":id,"title":"A creator"}});
        data["contents"]["twoColumnBrowseResultsRenderer"]["tabs"][0]["tabRenderer"]["title"] =
            json!("Videos");
        return Json(data).into_response();
    }
    if path == "/browse" && !auth {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let more = json!({"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"again"}}}});
    let response = match path {
        "/browse" => {
            match service.mode() {
                "blocked" if body.get("continuation").is_none() => service.pause().await,
                "slow_subscriptions" if body["browseId"] == "FEsubscriptions" => {
                    service.pause().await
                }
                "signedout" => {
                    return Json(
                        json!({"responseContext":{"mainAppWebResponseContext":{"loggedOut":true}},
                    "contents":[legacy(A,0)]}),
                    )
                    .into_response()
                }
                "missing" => return Json(json!({"contents":[legacy(A,0)]})).into_response(),
                "malformed" => return "{".into_response(),
                "unexpected" => {
                    return Json(signed(json!({"contents":{"unknown":{}}}))).into_response()
                }
                "forbidden" => {
                    return (StatusCode::FORBIDDEN, "sensitive account data").into_response()
                }
                "empty" => return Json(page(json!([]))).into_response(),
                "error" => return Json(signed(
                    json!({"alerts":[{"alertRenderer":{"type":"ERROR"}}],"contents":[legacy(A,0)]}),
                ))
                .into_response(),
                _ => {}
            }
            if body["continuation"] == "again" {
                signed(
                    json!({"onResponseReceivedActions":[{"appendContinuationItemsAction":{
                    "continuationItems":[legacy(B,0),legacy(C,0),more]}}]}),
                )
            } else {
                match body["browseId"].as_str() {
                    Some("FEwhat_to_watch") => page(json!([lockup(B), legacy(A, 40), more])),
                    Some("FEsubscriptions") => page(json!([legacy(C, 0), legacy(A, 40)])),
                    Some("FEhistory") => page(json!([
                        legacy(A, if service.mode() == "matching" { 45 } else { 40 }),
                        legacy(B, 100),
                        legacy(C, 0)
                    ])),
                    Some("VLWL") => page(json!([legacy(C, 0)])),
                    Some("VLLL") => page(json!([legacy(B, 0)])),
                    _ => return StatusCode::NOT_FOUND.into_response(),
                }
            }
        }
        "/search" => json!({"contents":{"twoColumnSearchResultsRenderer":{"primaryContents":{
            "sectionListRenderer":{"contents":[{"itemSectionRenderer":{"contents":[legacy(A,0),legacy(B,0)]}}]}}}}}),
        "/next" => json!({"contents":{"twoColumnWatchNextResults":{"results":[legacy(C,0)],
            "secondaryResults":{"secondaryResults":{"results":[legacy(A,0),lockup(B)]}}}}}),
        "/player" => {
            if service.mode() == "slow_player" {
                service.pause().await;
            }
            let id = body["videoId"].as_str().unwrap_or("");
            let dest = if service.mode() == "foreign" {
                "https://example.test/redirect".to_owned()
            } else {
                format!("https://s.youtube.com/api/stats/watchtime?docid={id}&extra=one")
            };
            signed(json!({"playabilityStatus":{"status":"OK"},
                "videoDetails":{"videoId":id,"lengthSeconds":"100","title":"Example"},
                "streamingData":{"formats":[{"itag":18,"height":360,
                    "mimeType":"video/mp4; codecs=\"avc1.4d401e, mp4a.40.2\"",
                    "url":"https://r1.googlevideo.com/videoplayback"}]},
                "playbackTracking":{"videostatsWatchtimeUrl":{"baseUrl":dest}}}))
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(response).into_response()
}

async fn watch(
    State(service): State<Arc<Service>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> StatusCode {
    if headers
        .get("authorization")
        .is_none_or(|h| h != "Bearer example")
    {
        return StatusCode::FORBIDDEN;
    }
    service.progress.lock().unwrap().push(query);
    match service.mode() {
        "refuse" => return StatusCode::FORBIDDEN,
        "slow_send" => service.pause().await,
        _ => {}
    }
    StatusCode::NO_CONTENT
}

async fn fixture() -> Result<(InnerTube, Arc<Service>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut api = InnerTube::new()?;
    api.base = format!("http://{}", listener.local_addr()?);
    let state = Arc::new(Service::default());
    let router = Router::new()
        .route("/browse", post(incoming))
        .route("/player", post(incoming))
        .route("/search", post(incoming))
        .route("/next", post(incoming))
        .route("/watchtime", get(watch))
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Ok((api, state))
}

fn library() -> Result<Db> {
    let db = Db::open_in_memory()?;
    youtube::init(&db)?;
    feed::connect(&db, ACCOUNT, "Example")?;
    Ok(db)
}

#[tokio::test]
async fn public_lookup_never_attaches_an_account_or_returns_comments() -> Result<()> {
    let (api, s) = fixture().await?;
    assert!(api.search(" \n ").await.is_err());
    assert!(api.related("bad").await.is_err());
    assert!(api.stream("tv_test_001", 360).await.is_err());
    assert_eq!(s.calls(), 0);
    assert_eq!(api.search("  search  ").await?.len(), 2);
    let related = api.related(A).await?;
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].id, B);
    let stream = api.stream(B, 720).await?;
    assert_eq!(stream.id, B);
    assert_eq!(stream.duration, 100_000);
    let requests = s.requests.lock().unwrap();
    assert!(requests.iter().all(|(_, auth, _)| !*auth));
    assert_eq!(requests[0].2["query"], "search");
    assert_eq!(requests[1].2["videoId"], A);
    assert_eq!(s.reports(), 0);
    Ok(())
}

#[tokio::test]
async fn opening_a_public_channel_neither_follows_it_nor_loses_cached_uploads() -> Result<()> {
    let (api, s) = fixture().await?;
    let db = library()?;
    assert!(api.refresh_channel(&db, "invalid", true).await.is_err());
    assert!(api.refresh_channel(&db, AUTHOR, false).await?);
    assert!(!api.refresh_channel(&db, AUTHOR, false).await?);
    assert_eq!(s.calls(), 1);
    assert!(!s.requests.lock().unwrap()[0].1);
    let cards = feed::channel(&db, AUTHOR)?;
    assert_eq!(cards.len(), 2);
    assert!(cards
        .iter()
        .all(|v| v.public && v.video.author == "A creator" && v.video.channel == AUTHOR));
    assert!(feed::channels(&db)?.is_empty());
    assert!(feed::list(&db, feed::View::Subscriptions)?.is_empty());
    s.set("different");
    assert!(api.refresh_channel(&db, AUTHOR, true).await.is_err());
    assert_eq!(feed::channel(&db, AUTHOR)?.len(), 2);
    history::clear(&db)?;
    assert!(feed::channel(&db, AUTHOR)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn concurrent_reconnect_and_sync_share_one_history_download() -> Result<()> {
    let (api, server) = fixture().await?;
    let db = library()?;
    set_history(&db, ACCOUNT, true)?;
    let refresh = || api.refresh_shelf(&db, ACCOUNT, "example", Shelf::History, false);
    let (first, second) = tokio::join!(refresh(), refresh());
    assert_ne!(first?, second?);
    assert_eq!(server.calls(), 1);
    assert_eq!(history::resume(&db, A)?, Some(40_000));
    Ok(())
}

#[tokio::test]
async fn home_becomes_visible_before_a_slow_subscription_feed() -> Result<()> {
    let (api, server) = fixture().await?;
    let db = library()?;
    let changed = Notify::new();
    server.set("slow_subscriptions");
    let (updated, check) = tokio::join!(
        api.refresh_feeds(&db, ACCOUNT, "example", false, || changed.notify_one()),
        async {
            tokio::time::timeout(Duration::from_secs(4), changed.notified()).await?;
            assert_eq!(list(&db, Shelf::Home)?.len(), 2);
            assert!(list(&db, Shelf::Subscriptions)?.is_empty());
            server.resume.notify_one();
            Ok::<_, anyhow::Error>(())
        }
    );
    check?;
    assert!(updated?);
    assert_eq!(list(&db, Shelf::Subscriptions)?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn ranked_shelves_are_private_throttled_and_resilient_to_rejected_grants() -> Result<()> {
    let (api, s) = fixture().await?;
    let db = library()?;
    assert!(api
        .refresh_shelf(&db, AUTHOR, "example", Shelf::Home, true)
        .await
        .is_err());
    assert!(api
        .refresh_shelf(&db, ACCOUNT, "example", Shelf::History, true)
        .await
        .is_err());
    assert_eq!(s.calls(), 0);
    let notifications = std::cell::Cell::new(0);
    let changed = || notifications.set(notifications.get() + 1);
    assert!(
        api.refresh_feeds(&db, ACCOUNT, "example", true, changed)
            .await?
    );
    assert_eq!(notifications.get(), 2);
    assert_eq!(s.calls(), 3);
    assert!(
        !api.refresh_feeds(&db, ACCOUNT, "example", false, changed)
            .await?
    );
    assert_eq!(notifications.get(), 2);
    assert_eq!(s.calls(), 3);
    assert!(s.requests.lock().unwrap().iter().all(|(_, auth, _)| *auth));
    let ids = |view| -> Result<Vec<String>> {
        Ok(feed::list(&db, view)?
            .into_iter()
            .map(|c| c.video.id)
            .collect())
    };
    assert_eq!(ids(feed::View::Recommended)?, [B, A, C]);
    assert_eq!(ids(feed::View::Subscriptions)?, [C, A]);
    assert!(history::recent(&db)?.is_empty());
    assert_eq!(feed::video(&db, A)?.unwrap().position, 0);
    for (shelf, id) in [(Shelf::WatchLater, C), (Shelf::Liked, B)] {
        assert!(
            api.refresh_shelf(&db, ACCOUNT, "example", shelf, true)
                .await?
        );
        assert_eq!(list(&db, shelf)?[0].video.id, id);
    }
    let prev = status(&db, Shelf::Home)?.updated;
    for bad in [
        "signedout",
        "missing",
        "unexpected",
        "malformed",
        "forbidden",
        "error",
    ] {
        s.set(bad);
        assert!(api
            .refresh_shelf(&db, ACCOUNT, "example", Shelf::Home, true)
            .await
            .is_err());
        let cached = status(&db, Shelf::Home)?;
        assert_eq!(cached.updated, prev);
        assert!(!cached.problem.is_empty() && !cached.problem.contains("sensitive"));
        assert_eq!(ids(feed::View::Recommended)?, [B, A, C]);
        assert!(cached.label("Home", "Local").contains("Cached"));
    }
    s.set("empty");
    api.refresh_shelf(&db, ACCOUNT, "example", Shelf::Home, true)
        .await?;
    assert_eq!(status(&db, Shelf::Home)?.count, 0);
    assert!(status(&db, Shelf::Home)?.problem.is_empty());
    feed::disconnect(&db)?;
    feed::connect(&db, AUTHOR, "Next")?;
    for shelf in [
        Shelf::Home,
        Shelf::Subscriptions,
        Shelf::Liked,
        Shelf::WatchLater,
    ] {
        assert!(list(&db, shelf)?.is_empty());
        assert_eq!(status(&db, shelf)?.updated, 0);
    }
    Ok(())
}

#[tokio::test]
async fn late_results_cannot_repopulate_a_disconnected_or_hidden_account() -> Result<()> {
    let (api, s) = fixture().await?;
    let db = library()?;
    for shelf in [Shelf::Home, Shelf::History] {
        set_history(&db, ACCOUNT, true)?;
        s.set("blocked");
        let (result, other) = tokio::join!(
            api.refresh_shelf(&db, ACCOUNT, "example", shelf, true),
            async {
                tokio::time::timeout(Duration::from_secs(4), s.entered.notified()).await?;
                if shelf == Shelf::Home {
                    feed::disconnect(&db)?;
                    feed::connect(&db, ACCOUNT, "Same channel")?;
                } else {
                    set_history(&db, ACCOUNT, false)?;
                }
                s.resume.notify_one();
                Ok::<_, anyhow::Error>(())
            }
        );
        other?;
        assert!(result.is_err());
        assert!(list(&db, shelf)?.is_empty());
        assert_eq!(status(&db, shelf)?.updated, 0);
    }
    assert_eq!(s.calls(), 2);
    Ok(())
}

#[tokio::test]
async fn remote_playheads_leave_bookmarks_resets_and_imports_intact() -> Result<()> {
    let (api, _) = fixture().await?;
    let db = library()?;
    db.with(|c| {
        c.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<499)
        INSERT INTO yt_activity(id,title,seen) SELECT printf('v%010d',i),'Old',i+100 FROM n",
        )
    })?;
    assert!(set_history(&db, AUTHOR, true).is_err());
    set_history(&db, ACCOUNT, true)?;
    api.refresh_shelf(&db, ACCOUNT, "example", Shelf::History, true)
        .await?;
    let recent = history::recent(&db)?;
    assert_eq!(recent.len(), 500);
    assert_eq!(recent[1].clip.id, A);
    assert_eq!(history::resume(&db, A)?, Some(40_000));
    assert_eq!(history::resume(&db, B)?, Some(0));
    assert_eq!(history::resume(&db, C)?, None);
    assert!(history::lookup(&db, C)?.unwrap().remote);
    let cards = feed::list(&db, feed::View::Continue)?;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].video.author, "A creator");
    history::record(&db, &Clip::from_id(A)?, 23000, 100_000, false)?;
    history::mark(&db, &Clip::from_id(B)?, false)?;
    api.refresh_feeds(&db, ACCOUNT, "example", true, || {})
        .await?;
    assert_eq!(history::resume(&db, A)?, Some(23_000));
    assert_eq!(history::resume(&db, B)?, Some(0));
    assert!(!history::lookup(&db, B)?.unwrap().watched);
    assert!(!history::recent(&db)?.iter().any(|e| e.clip.id == B));
    set_history(&db, ACCOUNT, false)?;
    assert_eq!(history::resume(&db, A)?, Some(23_000));
    assert!(history::lookup(&db, C)?.is_none());
    assert_eq!(status(&db, Shelf::History)?.updated, 0);
    Ok(())
}

// Advance the previous observation in the fixture rather than sleeping.
fn sample(db: &Db, clip: &Clip, to: i64) -> Result<()> {
    db.with(|c| {
        c.execute(
            "UPDATE yt_inner_sample SET observed=?1 WHERE id=?2",
            rusqlite::params![now() - 5_000, clip.id],
        )
    })?;
    history::record(db, clip, to, 100_000, to == 100_000)
}

fn queued(db: &Db) -> Result<Clip> {
    let clip = Clip::from_id(A)?;
    set_history(db, ACCOUNT, true)?;
    enable_reporting(db, ACCOUNT)?;
    history::record(db, &clip, 35_000, 100_000, false)?;
    sample(db, &clip, 40_000)?;
    sample(db, &clip, 45_000)?;
    assert_eq!(pending(db)?, 1);
    Ok(clip)
}

#[tokio::test]
async fn only_advancing_native_samples_after_consent_are_reported() -> Result<()> {
    let db = library()?;
    let clip = Clip::from_id(A)?;
    let (api, s) = fixture().await?;
    assert!(enable_reporting(&db, ACCOUNT).is_err());
    history::record(&db, &clip, 5_000, 100_000, false)?;
    sample(&db, &clip, 10_000)?;
    set_history(&db, ACCOUNT, true)?;
    assert!(enable_reporting(&db, AUTHOR).is_err());
    enable_reporting(&db, ACCOUNT)?;
    sample(&db, &clip, 15_000)?;
    sample(&db, &clip, 15_000)?;
    sample(&db, &clip, 80_000)?;
    sample(&db, &clip, 5_000)?;
    begin_interval(&db, A, 10_000, 100_000)?;
    sample(&db, &clip, 10_000)?;
    history::embedded(&db, &clip, 15000, 100_000, false)?;
    history::embedded(&db, &clip, 20000, 100_000, false)?;
    history::mark(&db, &clip, true)?;
    history::mark(&db, &clip, false)?;
    history::record(&db, &Clip::from_id("tv_test_001")?, 10_000, 100_000, false)?;
    sample(&db, &Clip::from_id("tv_test_001")?, 15_000)?;
    assert_eq!(pending(&db)?, 0);
    assert_eq!(
        api.sync_progress(&db, ACCOUNT, "example", false)
            .await?
            .queued,
        0
    );
    assert_eq!(s.calls(), 0);
    history::record(&db, &clip, 95_000, 100_000, false)?;
    sample(&db, &clip, 100_000)?;
    assert_eq!(pending(&db)?, 1);
    assert_eq!(history::resume(&db, A)?, Some(0));
    assert!(api
        .sync_progress(&db, AUTHOR, "example", true)
        .await
        .is_err());
    assert_eq!(s.calls(), 0);
    api.sync_progress(&db, ACCOUNT, "example", true).await?;
    assert_eq!(s.progress.lock().unwrap()[0]["et"], "100.000");
    history::clear(&db)?;
    assert_eq!(report_status(&db)?.unconfirmed, 0);
    assert!(!reporting(&db, ACCOUNT)?);
    assert!(!history_enabled(&db, ACCOUNT)?);
    Ok(())
}

#[tokio::test]
async fn offline_progress_retries_after_restart_and_requires_readback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("db");
    {
        let db = Db::open(&path)?;
        youtube::init(&db)?;
        feed::connect(&db, ACCOUNT, "Demo")?;
        queued(&db)?;
    }
    let db = Db::open(&path)?;
    youtube::init(&db)?;
    let (api, s) = fixture().await?;
    assert_eq!(pending(&db)?, 1);
    s.set("foreign");
    let failed = api.sync_progress(&db, ACCOUNT, "example", true).await?;
    assert!(!failed.problem.is_empty() && !failed.problem.contains("example"));
    assert_eq!(failed.queued, 1);
    assert_eq!(s.reports(), 0);
    s.set("refuse");
    assert_eq!(
        api.sync_progress(&db, ACCOUNT, "example", true)
            .await?
            .queued,
        1
    );
    assert_eq!(s.reports(), 1);
    api.sync_progress(&db, ACCOUNT, "example", false).await?;
    assert_eq!(s.reports(), 1);
    s.set("");
    let sent = api.sync_progress(&db, ACCOUNT, "example", true).await?;
    assert_eq!(s.reports(), 2);
    assert_eq!((sent.queued, sent.unconfirmed, sent.confirmed), (0, 1, 0));
    assert!(sent.problem.is_empty());
    let q = s.progress.lock().unwrap()[1].clone();
    assert_eq!(q["docid"], A);
    assert_eq!(q["st"], "35.000");
    assert_eq!(q["et"], "45.000");
    assert_eq!(q["cmt"], "45.000");
    assert_eq!(q["extra"], "one");
    assert!(!q.contains_key("access_token"));
    s.set("signedout");
    assert!(api
        .sync_progress(&db, ACCOUNT, "example", true)
        .await
        .is_err());
    assert_eq!(report_status(&db)?.unconfirmed, 1);
    s.set("matching");
    let matched = api.sync_progress(&db, ACCOUNT, "example", true).await?;
    assert!(matched.confirmed > 0 && matched.unconfirmed == 0 && matched.queued == 0);
    assert_eq!(s.reports(), 2);
    Ok(())
}

#[tokio::test]
async fn sharing_can_be_stopped_and_newer_samples_survive_an_inflight_send() -> Result<()> {
    for mode in ["slow_player", "slow_send"] {
        let (api, s) = fixture().await?;
        let db = library()?;
        let clip = queued(&db)?;
        s.set(mode);
        let (sent, changed) =
            tokio::join!(api.sync_progress(&db, ACCOUNT, "example", false), async {
                tokio::time::timeout(Duration::from_secs(4), s.entered.notified()).await?;
                if mode == "slow_player" {
                    disable_reporting(&db)?;
                } else {
                    sample(&db, &clip, 50_000)?;
                }
                s.resume.notify_one();
                Ok::<_, anyhow::Error>(())
            });
        changed?;
        let status = sent?;
        if mode == "slow_player" {
            assert_eq!(s.reports(), 0);
            assert_eq!(status.queued, 0);
            assert!(status.problem.is_empty());
        } else {
            assert_eq!(s.reports(), 1);
            assert_eq!(status.queued, 1);
            s.set("");
            api.sync_progress(&db, ACCOUNT, "example", true).await?;
            assert_eq!(s.progress.lock().unwrap()[1]["st"], "45.000");
            assert_eq!(s.progress.lock().unwrap()[1]["et"], "50.000");
            assert_eq!(report_status(&db)?.unconfirmed, 1);
            feed::disconnect(&db)?;
            assert_eq!(report_status(&db)?.unconfirmed, 0);
            assert!(!reporting(&db, ACCOUNT)?);
        }
    }
    Ok(())
}

impl InnerTube {
    pub(in crate::youtube) async fn mock() -> Result<Self> {
        Ok(fixture().await?.0)
    }
}
