use super::*;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, patch, post},
    Json, Router,
};
use feed::{Video, View};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Arc, Mutex,
    },
};
use tokio::{net::TcpListener, sync::Notify, time::timeout};

const OWNER: &str = "UC0000000000000000000000";
const A: &str = "UC1111111111111111111111";
const B: &str = "UC2222222222222222222222";
const FIRST: &str = "v12345678_A";
const SECOND: &str = "v12345678_B";
const THIRD: &str = "v12345678_C";

#[test]
fn takeout_handles_utf8_localized_headers_and_quoted_names() -> Result<()> {
    let d = db()?;
    let csv=format!("\u{feff}Kanal-ID,Kanaladresse,Tittel\r\n{A},ignored,\"Mat, is og snø\"\r\n{A},ignored,Duplicate\r\n{B},ignored,Workshop\r\nnot-an-id,ignored,Invalid");
    let channels = feed::takeout(csv.as_bytes())?;
    assert_eq!(channels.len(), 2);
    assert_eq!(channels[0].name, "Mat, is og snø");
    assert_eq!(feed::import(&d, &channels)?, 2);
    assert_eq!(feed::import(&d, &channels)?, 0);
    assert_eq!(feed::channels(&d)?, channels);
    assert!(feed::takeout(b"Channel id,URL,Name\n").is_err());
    assert!(feed::takeout(&vec![b' '; 2 * 1024 * 1024 + 1]).is_err());
    Ok(())
}

#[derive(Default)]
struct Mock {
    files: Mutex<HashMap<String, (String, Value, usize)>>,
    lose_upload: AtomicBool,
    hold_update: AtomicBool,
    update_started: Notify,
    release_update: Notify,
    broken_page: AtomicBool,
    broken_feed: AtomicBool,
    no_subs: AtomicBool,
    gets: AtomicUsize,
    feed_requests: AtomicUsize,
    pages: AtomicUsize,
}

fn check(h: &HeaderMap) {
    assert_eq!(h["authorization"], "Bearer mock");
}

type Args = Query<HashMap<String, String>>;
type Server = State<Arc<Mock>>;

async fn upload(State(m): Server, h: HeaderMap, body: String) -> (StatusCode, Json<Value>) {
    check(&h);
    let boundary = h["content-type"]
        .to_str()
        .unwrap()
        .split("boundary=")
        .nth(1)
        .unwrap();
    let parts: Vec<_> = body.split(&format!("--{boundary}")).collect();
    let read = |i: usize| -> Value {
        serde_json::from_str(parts[i].split_once("\r\n\r\n").unwrap().1.trim()).unwrap()
    };
    let metadata = read(1);
    assert_eq!(metadata["parents"][0], "appDataFolder");
    let mut files = m.files.lock().unwrap();
    let id = format!("file{}", files.len());
    files.insert(
        id.clone(),
        (metadata["name"].as_str().unwrap().into(), read(2), 1),
    );
    let code = if m.lose_upload.swap(false, SeqCst) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (code, Json(json!({"id":id})))
}

async fn update(
    Path(id): Path<String>,
    State(m): Server,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    check(&h);
    if m.hold_update.swap(false, SeqCst) {
        m.update_started.notify_one();
        m.release_update.notified().await;
    }
    let mut files = m.files.lock().unwrap();
    let f = files.get_mut(&id).unwrap();
    f.1 = body;
    f.2 += 1;
    Json(json!({"id":id}))
}

async fn list_files(State(m): Server, Query(q): Args, h: HeaderMap) -> Json<Value> {
    check(&h);
    assert_eq!(q["spaces"], "appDataFolder");
    let files: Vec<_> = m
        .files
        .lock()
        .unwrap()
        .iter()
        .map(|(id, (name, _, ver))| json!({"id":id,"name":name,"version":ver.to_string()}))
        .collect();
    Json(json!({"files":files}))
}

async fn download(State(m): Server, Path(id): Path<String>, h: HeaderMap) -> Json<Value> {
    check(&h);
    m.gets.fetch_add(1, SeqCst);
    Json(m.files.lock().unwrap().get(&id).unwrap().1.clone())
}

async fn subscriptions(
    State(m): Server,
    Query(q): Args,
    h: HeaderMap,
) -> (StatusCode, Json<Value>) {
    check(&h);
    m.pages.fetch_add(1, SeqCst);
    assert_eq!(q["mine"], "true");
    let sub = |id: &str| json!({"snippet":{"title":"Title","resourceId":{"channelId":id}}});
    if m.no_subs.load(SeqCst) {
        return (StatusCode::OK, Json(json!({"items":[]})));
    }
    if q.contains_key("pageToken") {
        if m.broken_page.load(SeqCst) {
            return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
        }
        return (StatusCode::OK, Json(json!({"items":[sub(B),sub(A)]})));
    }
    (
        StatusCode::OK,
        Json(json!({"items":[sub(A)],"nextPageToken":"second"})),
    )
}

async fn atom(
    State(m): Server,
    Query(q): Args,
    h: HeaderMap,
) -> (StatusCode, [(&'static str, &'static str); 1], String) {
    assert!(h.get("authorization").is_none());
    m.feed_requests.fetch_add(1, SeqCst);
    let channel = &q["channel_id"];
    let headers = [("ETag", "\"one\"")];
    if m.broken_feed.load(SeqCst) && channel == A {
        return (StatusCode::BAD_GATEWAY, headers, "".into());
    }
    if h.contains_key("if-none-match") {
        return (StatusCode::NOT_MODIFIED, headers, "".into());
    }
    let (id, day) = if channel == A {
        (FIRST, 1)
    } else {
        (SECOND, 3)
    };
    let entry=format!("<entry><yt:videoId>{id}</yt:videoId><yt:channelId>{channel}</yt:channelId>
        <published>2026-12-0{day}T11:23:04+00:00</published>
        <title>Wood &amp; ice {day}</title><media:group><media:description>From the studio</media:description></media:group></entry>");
    (StatusCode::OK,headers,format!("<feed xmlns:yt='http://www.youtube.com/xml/schemas/2015' xmlns:media='http://search.yahoo.com/mrss/'>
        <yt:channelId>{}</yt:channelId><title>Studio {day}</title>{entry}{entry}</feed>",&channel[2..]))
}

async fn mock() -> Result<(Api, Arc<Mock>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let m = Arc::new(Mock::default());
    let router=Router::new()
        .route("/channels",get(||async{Json(json!({"items":[{"id":OWNER,"snippet":{"title":"Account"}}]}))}))
        .route("/subscriptions",get(subscriptions))
        .route("/atom",get(atom))
        .route("/videos",get(||async{Json(json!({"items":[{"id":THIRD,"snippet":{"channelId":OWNER,"channelTitle":"Studio","title":"Winter project"}}]}))}))
        .route("/drive/v3/files",get(list_files))
        .route("/drive/v3/files/{id}",get(download))
        .route("/upload/drive/v3/files",post(upload))
        .route("/upload/drive/v3/files/{id}",patch(update))
        .with_state(m.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Ok((
        Api {
            drive: base.clone(),
            youtube: base.clone(),
            atom: format!("{base}/atom"),
            ..Api::new()?
        },
        m,
    ))
}

fn db() -> Result<Db> {
    let db = Db::open_in_memory()?;
    init(&db)?;
    Ok(db)
}

#[tokio::test]
async fn two_devices_reconnect_lost_upload_and_replay() -> Result<()> {
    let (api, m) = mock().await?;
    let tv = db()?;
    let folder = tempfile::tempdir()?;
    let file = folder.path().join("phone.db");
    let phone = Db::open(&file)?;
    init(&phone)?;
    let a = Clip::from_id(FIRST)?;
    let b = Clip::from_id(SECOND)?;
    history::record(&phone, &b, 10_000, 90_000, false)?;
    assert!(!drive::pending(&phone)?);
    for d in [&phone, &tv] {
        drive::enable(d, OWNER)?;
    }
    history::record(&phone, &a, 14_500, 90_000, false)?;
    history::record(&phone, &Clip::from_id("tv_test_001")?, 4_000, 4_000, true)?;
    drop(phone);
    let phone = Db::open(&file)?;
    init(&phone)?;
    m.lose_upload.store(true, SeqCst);
    assert!(drive::sync(&phone, &api, OWNER, "mock").await.is_err());
    assert!(drive::pending(&phone)?);
    drive::sync(&phone, &api, OWNER, "mock").await?;
    assert!(!drive::pending(&phone)?);
    assert_eq!(m.files.lock().unwrap().len(), 1);
    assert_eq!(drive::sync(&tv, &api, OWNER, "mock").await?, 1);
    assert!(!drive::pending(&tv)?);
    let entry = history::lookup(&tv, FIRST)?.unwrap();
    assert_eq!(
        (entry.position, entry.duration, entry.native),
        (14_500, 90_000, false)
    );
    assert!(history::lookup(&tv, SECOND)?.is_none());
    assert!(history::lookup(&tv, "tv_test_001")?.is_none());
    let reads = m.gets.load(SeqCst);
    drive::sync(&tv, &api, OWNER, "mock").await?;
    assert_eq!(m.gets.load(SeqCst), reads);
    history::embedded(&tv, &a, 90_000, 90_000, true)?;
    drive::sync(&tv, &api, OWNER, "mock").await?;
    drive::sync(&phone, &api, OWNER, "mock").await?;
    let entry = history::lookup(&phone, FIRST)?.unwrap();
    assert!(entry.watched && entry.native);
    history::record(&phone, &a, 8_000, 90_000, false)?;
    drive::sync(&phone, &api, OWNER, "mock").await?;
    assert_eq!(drive::sync(&tv, &api, OWNER, "mock").await?, 1);
    assert_eq!(history::lookup(&tv, FIRST)?.unwrap().position, 8_000);
    assert!(drive::sync(&tv, &api, A, "mock").await.is_err());
    drive::disable(&tv, true)?;
    assert!(history::lookup(&tv, FIRST)?.unwrap().watched);
    assert!(drive::sync(&tv, &api, OWNER, "mock").await.is_err());
    assert_eq!(m.files.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn old_tv_bookmark_survives_remote_progress_and_disconnect() -> Result<()> {
    let (api, _) = mock().await?;
    let tv = Db::open_in_memory()?;
    // TV releases before device sync kept positions without a change clock.
    tv.with(|c| {
        c.execute_batch(
            "CREATE TABLE tv_video_history (
             id TEXT PRIMARY KEY, title TEXT NOT NULL, position INTEGER NOT NULL,
             duration INTEGER NOT NULL, watched INTEGER NOT NULL);",
        )?;
        c.execute(
            "INSERT INTO tv_video_history VALUES(?1,'USB export',12500,60000,0)",
            [FIRST],
        )
    })?;
    init(&tv)?;
    drive::enable(&tv, OWNER)?;
    assert!(!drive::pending(&tv)?);

    let phone = db()?;
    drive::enable(&phone, OWNER)?;
    history::record(&phone, &Clip::from_id(FIRST)?, 45000, 60000, false)?;
    drive::sync(&phone, &api, OWNER, "mock").await?;
    assert_eq!(drive::sync(&tv, &api, OWNER, "mock").await?, 1);
    assert_eq!(history::lookup(&tv, FIRST)?.unwrap().position, 45000);
    init(&tv)?;
    drive::disable(&tv, true)?;
    let original = history::lookup(&tv, FIRST)?.expect("missing TV bookmark");
    assert_eq!(original.clip.title, "USB export");
    assert_eq!(original.position, 12500);
    Ok(())
}

#[tokio::test]
async fn subscriptions_cache_duplicates_failures_and_account_isolation() -> Result<()> {
    let (api, m) = mock().await?;
    let d = db()?;
    let (id, name) = api.identity("mock").await?;
    feed::connect(&d, &id, &name)?;
    let stats = api.refresh(&d, Some((OWNER, "mock")), false).await?;
    assert_eq!((stats.updated, stats.failed), (2, 0));
    assert_eq!(feed::channels(&d)?.len(), 2);
    let cards = feed::list(&d, View::Subscriptions)?;
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].video.id, SECOND);
    assert_eq!(cards[0].video.title, "Wood & ice 3");
    assert!(!cards[0].public);
    assert_eq!(feed::list(&d, View::Recommended)?.len(), 3);
    api.refresh(&d, Some((OWNER, "mock")), false).await?;
    assert_eq!(m.feed_requests.load(SeqCst), 2);
    assert_eq!(m.pages.load(SeqCst), 2);
    m.broken_page.store(true, SeqCst);
    m.broken_feed.store(true, SeqCst);
    let stats = api.refresh(&d, Some((OWNER, "mock")), true).await?;
    assert!(stats.account_error && stats.updated == 1 && stats.failed == 1);
    assert_eq!(feed::list(&d, View::Subscriptions)?.len(), 2);
    feed::follow(&d, B, "local", true)?;
    api.refresh(&d, None, false).await?;
    assert_eq!(feed::channels(&d)?.len(), 2);
    assert!(feed::channels(&d)?.iter().any(|c| c.id == B && c.local));
    assert_eq!(feed::list(&d, View::Subscriptions)?.len(), 2);
    m.no_subs.store(true, SeqCst);
    api.refresh(&d, Some((OWNER, "mock")), true).await?;
    assert_eq!(feed::list(&d, View::Subscriptions)?.len(), 1);
    feed::disconnect(&d)?;
    feed::connect(&d, B, "Other account")?;
    let pages = m.pages.load(SeqCst);
    assert!(api.refresh(&d, Some((OWNER, "mock")), true).await.is_err());
    assert_eq!(m.pages.load(SeqCst), pages);
    let only = feed::list(&d, View::Recommended)?;
    assert_eq!(only.len(), 1);
    assert!(only[0].public && only[0].video.id == SECOND);
    feed::follow(&d, B, "local", false)?;
    assert!(feed::list(&d, View::Subscriptions)?.is_empty());
    Ok(())
}

#[test]
fn recommendations_use_played_topics_diversity_and_real_resume_state() -> Result<()> {
    let d = db()?;
    let videos = [
        (FIRST, A, "Timber framing"),
        (SECOND, A, "Timber masonry"),
        (THIRD, B, "Restoring windows"),
        ("v12345678_D", B, "Timber workshop"),
    ]
    .map(|(id, channel, title)| Video {
        id: id.into(),
        channel: channel.into(),
        title: title.into(),
        author: channel.into(),
        description: String::new(),
        published: now(),
    });
    feed::remember_search(&d, &videos)?;
    let clip = feed::video(&d, FIRST)?.unwrap().clip();
    history::record(&d, &clip, 29_870, 60_000, false)?;
    assert_eq!(feed::list(&d, View::Continue)?[0].position, 29_870);
    let ranked = feed::list(&d, View::Recommended)?;
    assert_eq!(ranked.len(), 3);
    assert_eq!(ranked[0].video.id, SECOND);
    assert_eq!(ranked[1].video.id, "v12345678_D");
    history::mark(&d, &clip, true)?;
    assert!(feed::list(&d, View::Continue)?.is_empty());
    assert!(feed::list(&d, View::History)?[0].watched);
    assert_eq!(feed::list(&d, View::Recommended)?.len(), 3);
    history::mark(&d, &clip, false)?;
    assert!(feed::list(&d, View::History)?.is_empty());
    assert_eq!(feed::list(&d, View::Recommended)?.len(), 4);
    history::clear(&d)?;
    assert!(feed::list(&d, View::Recommended)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn sync_opt_out_drops_unsent_changes_and_inflight_edits_retry() -> Result<()> {
    let (api, m) = mock().await?;
    let d = db()?;
    let a = Clip::from_id(FIRST)?;
    let b = Clip::from_id(SECOND)?;
    let c = Clip::from_id(THIRD)?;
    drive::enable(&d, OWNER)?;
    history::record(&d, &a, 5000, 60000, false)?;
    drive::sync(&d, &api, OWNER, "mock").await?;
    history::record(&d, &a, 5000, 60000, false)?;
    assert!(
        !drive::pending(&d)?,
        "paused sample cannot advance the clock"
    );
    history::record(&d, &a, 9000, 60000, false)?;
    drive::disable(&d, false)?;
    history::mark(&d, &b, true)?;
    drive::enable(&d, OWNER)?;
    history::record(&d, &c, 7000, 60000, false)?;
    m.hold_update.store(true, SeqCst);
    let upload = drive::sync(&d, &api, OWNER, "mock");
    let edit = async {
        timeout(Duration::from_secs(5), m.update_started.notified()).await?;
        history::record(&d, &c, 17000, 60000, false)?;
        m.release_update.notify_one();
        Ok::<_, anyhow::Error>(())
    };
    let (uploaded, saved) = tokio::join!(upload, edit);
    saved?;
    uploaded?;
    assert!(drive::pending(&d)?);
    drive::sync(&d, &api, OWNER, "mock").await?;
    assert!(!drive::pending(&d)?);
    let tv = db()?;
    drive::enable(&tv, OWNER)?;
    assert_eq!(drive::sync(&tv, &api, OWNER, "mock").await?, 2);
    assert_eq!(history::lookup(&tv, FIRST)?.unwrap().position, 5000);
    assert!(history::lookup(&tv, SECOND)?.is_none());
    assert_eq!(history::lookup(&tv, THIRD)?.unwrap().position, 17000);
    assert_eq!(history::lookup(&d, FIRST)?.unwrap().position, 9000);
    drive::disable(&tv, true)?;
    assert!(history::recent(&tv)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn simultaneous_offline_edits_reset_and_unreadable_peer() -> Result<()> {
    let (api, m) = mock().await?;
    let first = db()?;
    let second = db()?;
    let a = Clip::from_id(FIRST)?;
    let b = Clip::from_id(SECOND)?;
    let t = now() - 60_000;
    for (d, position, timestamp) in [(&first, 58000, t), (&second, 3000, t + 1000)] {
        drive::enable(d, OWNER)?;
        history::record(d, &a, position, 60_000, false)?;
        d.with(|c| c.execute("UPDATE yt_watch_clock SET changed=?1", [timestamp]))?;
    }
    drive::sync(&first, &api, OWNER, "mock").await?;
    drive::sync(&second, &api, OWNER, "mock").await?;
    drive::sync(&first, &api, OWNER, "mock").await?;
    assert_eq!(history::lookup(&first, FIRST)?.unwrap().position, 3000);
    history::mark(&first, &a, false)?;
    drive::sync(&first, &api, OWNER, "mock").await?;
    drive::sync(&second, &api, OWNER, "mock").await?;
    assert!(history::recent(&second)?.is_empty());
    let bad = uuid::Uuid::new_v4().to_string();
    let name = format!("plex-offline-watch-1-{OWNER}-{bad}.json");
    m.files
        .lock()
        .unwrap()
        .insert("broken".into(), (name.clone(), json!({"version":0}), 1));
    history::mark(&second, &b, true)?;
    assert!(drive::sync(&second, &api, OWNER, "mock").await.is_err());
    assert!(!drive::pending(&second)?);
    let false_entry = json!({"id":THIRD,"title":"Invalid","position":-100,"duration":100,"changed":now(),"watched":false});
    for channel in [B, OWNER] {
        let peer = json!({"version":1,"channel":channel,"device":bad,"entries":[false_entry]});
        m.files
            .lock()
            .unwrap()
            .insert("broken".into(), (name.clone(), peer, 2));
        let result = drive::sync(&first, &api, OWNER, "mock").await;
        assert_eq!(result.is_ok(), channel == OWNER);
        assert!(history::lookup(&first, SECOND)?.unwrap().watched);
        assert!(history::lookup(&first, THIRD)?.is_none());
    }
    Ok(())
}

#[test]
fn takeout_activity_is_not_a_completion_or_a_public_play() -> Result<()> {
    let d = db()?;
    drive::enable(&d, OWNER)?;
    d.kv_set(history::SYNC, OWNER)?;
    let file=json!([
        {"header":"YouTube","title":"Watched Recent timber framing","titleUrl":format!("https://www.youtube.com/watch?v={FIRST}"),"time":"2025-03-21T10:45:50.550Z"},
        {"header":"YouTube","title":"Watched Older","titleUrl":format!("https://youtu.be/{FIRST}"),"time":"2024-12-10T21:30:00Z"},
        {"header":"YouTube","title":"Searched for timber","titleUrl":"https://www.youtube.com/results?search_query=timber","time":"2025-01-01T00:00:00Z"},
        {"header":"YouTube","title":"Watched Different","titleUrl":format!("https://www.youtube.com/shorts/{SECOND}"),"time":"2025-03-22T10:46:50Z"},
        {"header":"YouTube","title":"Invalid","titleUrl":format!("https://invalid.example/watch?v={THIRD}"),"time":"2025-01-01T00:00:00Z"},
        {"header":"YouTube","title":"Deleted video","time":"2025-02-01T00:00:00Z"}
    ]).to_string();
    let activity = takeout::Activity::read(file.as_bytes())?;
    assert_eq!(activity.count(), 2);
    assert!(history::recent(&d)?.is_empty());
    assert_eq!(activity.import(&d)?, 2);
    assert_eq!(activity.import(&d)?, 0);
    let list = history::recent(&d)?;
    assert_eq!(list[0].clip.id, SECOND);
    assert_eq!(list[1].clip.title, "Recent timber framing");
    assert!(list
        .iter()
        .all(|e| !e.watched && !e.native && e.seen > 0 && e.position == 0));
    assert!(feed::list(&d, View::Continue)?.is_empty());
    assert!(history::pending(&d, OWNER)?.is_empty() && !drive::pending(&d)?);
    let videos =
        [(FIRST, "Recent timber framing"), (THIRD, "Timber workshop")].map(|(id, title)| Video {
            id: id.into(),
            title: title.into(),
            channel: if id == FIRST { A } else { B }.into(),
            author: "Demo".into(),
            published: 0,
            description: String::new(),
        });
    feed::remember_search(&d, &videos)?;
    let picks = feed::list(&d, View::Recommended)?;
    assert_eq!(picks.len(), 1);
    assert_eq!(picks[0].video.id, THIRD);
    assert!(picks[0].reason.contains("history"));
    history::record(&d, &list[1].clip, 3800, 12000, false)?;
    activity.import(&d)?;
    assert_eq!(history::lookup(&d, FIRST)?.unwrap().position, 3800);
    assert_eq!(feed::list(&d, View::Continue)?.len(), 1);
    assert_eq!(history::recent(&d)?.len(), 2);
    history::mark(&d, &list[1].clip, false)?;
    assert_eq!(history::recent(&d)?.len(), 1);
    history::clear(&d)?;
    assert!(history::recent(&d)?.is_empty());
    assert!(takeout::Activity::read(b"[]".as_slice()).is_err());
    assert!(takeout::Activity::read(format!("{file}garbage").as_bytes()).is_err());
    Ok(())
}

#[test]
fn large_activity_import_keeps_the_newest_five_hundred() -> Result<()> {
    let d = db()?;
    let mut rows = vec![];
    for i in (0..525).rev() {
        let t = chrono::DateTime::from_timestamp(1_700_000_000 + i, 0)
            .unwrap()
            .to_rfc3339();
        rows.push(
            json!({"header":"YouTube","title":format!("View {i}"), "time":t,
            "titleUrl":format!("https://www.youtube.com/watch?v=local{i:06}")}),
        );
    }
    let history = takeout::Activity::read(serde_json::to_vec(&rows)?.as_slice())?;
    assert_eq!(history.import(&d)?, 500);
    let items = history::recent(&d)?;
    assert_eq!(items[0].clip.title, "View 524");
    assert_eq!(items[499].clip.title, "View 25");
    Ok(())
}
