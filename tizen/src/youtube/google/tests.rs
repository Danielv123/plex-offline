use super::*;
use axum::{
    Form, Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use plex_offline_core::youtube::playlist::DESCRIPTION;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::{net::TcpListener, sync::Notify, time::timeout};

const CHANNEL: &str = "UC0000000000000000000000";
#[derive(Default)]
struct Mock {
    scope: std::sync::Mutex<String>,
    deny_drive: AtomicBool,
    inserted: AtomicUsize,
    acknowledged: AtomicBool,
    private: AtomicBool,
    created: AtomicUsize,
    hold_query: AtomicBool,
    started: Notify,
    release: Notify,
}

async fn query(
    Query(args): Query<HashMap<String, String>>,
    headers: HeaderMap,
    State(m): State<Arc<Mock>>,
) -> Json<Value> {
    assert_eq!(headers["authorization"], "Bearer local-test");
    if args.contains_key("videoId") {
        if m.hold_query.load(Ordering::SeqCst) {
            m.started.notify_one();
            m.release.notified().await;
        }
        assert_eq!(args["playlistId"], "PL-local");
        assert_eq!(args["videoId"], "v12345678_A");
        if m.inserted.load(Ordering::SeqCst) > 0 {
            return Json(json!({"items":[{"id":"already-here"}]}));
        }
        Json(json!({"items":[]}))
    } else if args.contains_key("mine") {
        if !args.contains_key("pageToken") {
            return Json(
                json!({"items":[{"id":"PL-other","snippet":{"channelId":CHANNEL,"title":NAME,"description":"Another playlist"}}],"nextPageToken":"second"}),
            );
        }
        assert_eq!(args["pageToken"], "second");
        if m.created.load(Ordering::SeqCst) == 0 {
            return Json(json!({"items":[]}));
        }
        Json(
            json!({"items":[{"id":"PL-local","snippet":{"channelId":CHANNEL,"title":NAME,"description":DESCRIPTION},"status":{"privacyStatus":"private"}}]}),
        )
    } else {
        let privacy = if m.private.load(Ordering::SeqCst) {
            "private"
        } else {
            "public"
        };
        Json(
            json!({"items":[{"id":"PL-local","snippet":{"channelId":CHANNEL},"status":{"privacyStatus":privacy}}]}),
        )
    }
}

async fn insert(State(m): State<Arc<Mock>>, Json(v): Json<Value>) -> (StatusCode, Json<Value>) {
    assert_eq!(v["snippet"]["playlistId"], "PL-local");
    assert_eq!(v["snippet"]["resourceId"]["videoId"], "v12345678_A");
    m.inserted.fetch_add(1, Ordering::SeqCst);
    if !m.acknowledged.load(Ordering::SeqCst) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
    }
    (StatusCode::OK, Json(json!({"id":"done"})))
}

async fn fake(db: Db) -> Result<(Google, Arc<Mock>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let m = Arc::new(Mock::default());
    let router=Router::new()
        .route("/device/code",post(|State(m):State<Arc<Mock>>,Form(fields):Form<HashMap<String,String>>| async move {
            *m.scope.lock().unwrap()=fields["scope"].clone();
            Json(json!({"verification_url":"https://www.google.com/device","user_code":"TEST-LOCAL",
                "device_code":"local-device","interval":1,"expires_in":100}))
        }))
        .route("/token",post(|State(m):State<Arc<Mock>>,Form(fields):Form<HashMap<String,String>>| async move {
            assert_eq!(fields["client_id"],"test.apps.googleusercontent.com");
            let scope=if m.deny_drive.load(Ordering::SeqCst) { READ.to_owned() } else {m.scope.lock().unwrap().clone()};
            Json(json!({"access_token":"local-test","refresh_token":"local-refresh","expires_in":300,"scope":scope}))
        }))
        .route("/revoke",post(||async{StatusCode::OK}))
        .route("/channels",get(||async{Json(json!({"items":[{"id":CHANNEL,"snippet":{"title":"Local test"}}]}))}))
        .route("/playlistItems",get(query).post(insert))
        .route("/playlists",get(query).post(|State(m):State<Arc<Mock>>,Json(v):Json<Value>| async move {
            assert_eq!(v["status"]["privacyStatus"],"private");
            assert_eq!(v["snippet"]["title"],NAME);
            assert_eq!(v["snippet"]["description"],DESCRIPTION);
            m.created.fetch_add(1, Ordering::SeqCst);
            Json(json!({"id":"PL-local","snippet":{"channelId":CHANNEL},"status":{"privacyStatus":"private"}}))
        }))
        .with_state(m.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut g = Google::new(db)?;
    g.api = base.clone();
    g.oauth = base;
    Ok((g, m))
}

#[tokio::test]
async fn pairing_privacy_offline_retry_and_disconnect() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("test.db");
    let db = Db::open(&path)?;
    plex_offline_core::youtube::init(&db)?;
    let (g, m) = fake(db.clone()).await?;
    assert!(g.begin(&[], true, false).await.is_err());
    let usb = Drive {
        root: tmp.path().to_path_buf(),
        free: None,
        writable: false,
    };
    fs::write(tmp.path().join(CONFIG_FILE),br#"{"installed":{"client_id":"test.apps.googleusercontent.com","client_secret":"mock-client"}}"#)?;
    let challenge = g.begin(&[usb], true, false).await?;
    assert_eq!(*m.scope.lock().unwrap(), WRITE);
    let account_info = g.finish(challenge).await?;
    assert!(account(&db)?.is_none());
    g.accept(account_info)?;
    let clip = super::super::Clip::from_id("v12345678_A")?;
    history::record(&db, &clip, 30000, 30000, true)?;
    assert!(history::pending(&db, CHANNEL)?.is_empty());
    g.enable().await?;
    assert_eq!(m.created.load(Ordering::SeqCst), 1);
    g.disable().await?;
    assert!(db.kv_get(history::PLAYLIST)?.is_none());
    g.enable().await?;
    assert_eq!(m.created.load(Ordering::SeqCst), 1);
    history::record(&db, &clip, 30000, 30000, true)?;
    // Another process opening the DB sees the pending work after offline viewing.
    assert_eq!(history::pending(&Db::open(&path)?, CHANNEL)?.len(), 1);
    let mut other = account(&db)?.unwrap();
    other.channel = "UC-different".into();
    assert!(g.accept(other).is_err());
    let mut read_only = account(&db)?.unwrap();
    read_only.write = false;
    assert!(g.accept(read_only).is_err());
    let renewal = g.begin(&[], true, false).await?;
    g.accept(g.finish(renewal).await?)?;
    assert_eq!(history::pending(&db, CHANNEL)?.len(), 1);
    assert!(g.sync().await.is_err()); // Privacy changed outside this app.
    assert_eq!(m.inserted.load(Ordering::SeqCst), 0);
    m.private.store(true, Ordering::SeqCst);
    assert!(g.sync().await.is_err()); // Server committed, response lost.
    assert_eq!(history::pending(&db, CHANNEL)?.len(), 1);
    m.acknowledged.store(true, Ordering::SeqCst);
    g.sync().await?;
    assert!(history::pending(&db, CHANNEL)?.is_empty());
    assert_eq!(m.inserted.load(Ordering::SeqCst), 1);
    assert!(g.disconnect().await?);
    assert!(account(&db)?.is_none());
    assert!(db.kv_get(history::SYNC)?.is_none());
    assert!(history::lookup(&db, &clip.id)?.unwrap().watched);
    Ok(())
}

#[tokio::test]
async fn consent_is_separate_and_withdrawal_during_lookup_stops_insert() -> Result<()> {
    let db = Db::open_in_memory()?;
    plex_offline_core::youtube::init(&db)?;
    let (g, m) = fake(db.clone()).await?;
    let g = Arc::new(g);
    let clip = super::super::Clip::from_id("v12345678_A")?;
    for write in [false, true] {
        g.accept(Account {
            channel: CHANNEL.into(),
            name: "Test".into(),
            write,
            drive: false,
            refresh: "local-refresh".into(),
            client: ClientInfo {
                client_id: "test.apps.googleusercontent.com".into(),
                client_secret: "mock-client".into(),
            },
        })?;
        history::record(&db, &clip, 30000, 30000, true)?;
        assert!(history::pending(&db, CHANNEL)?.is_empty());
        if !write {
            assert!(g.enable().await.is_err());
        }
        assert_eq!(m.created.load(Ordering::SeqCst), 0);
    }
    m.private.store(true, Ordering::SeqCst);
    m.hold_query.store(true, Ordering::SeqCst);
    g.enable().await?;
    for clear in [true, false] {
        history::record(&db, &clip, 30000, 30000, true)?;
        let service = g.clone();
        let operation = tokio::spawn(async move { service.sync().await });
        timeout(Duration::from_secs(8), m.started.notified()).await?;
        if clear {
            timeout(Duration::from_secs(2), g.clear_history()).await??;
            assert!(history::lookup(&db, &clip.id)?.is_none());
        } else {
            timeout(Duration::from_secs(2), g.disable()).await??;
            assert!(history::lookup(&db, &clip.id)?.is_some());
        }
        m.release.notify_one();
        operation.await??;
        assert!(history::pending(&db, CHANNEL)?.is_empty());
        assert_eq!(m.inserted.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[test]
fn google_verification_urls_are_checked_before_showing_a_code() {
    assert!(google_verification("https://www.google.com/device"));
    for s in [
        "http://www.google.com/device",
        "https://www.google.com.fake.test/device",
        "https://user@youtube.com/activate",
        "https://127.0.0.1/",
    ] {
        assert!(!google_verification(s));
    }
}

#[tokio::test]
async fn drive_grant_requires_a_separate_confirmation_and_preserves_playlist_scope() -> Result<()> {
    let db = Db::open_in_memory()?;
    plex_offline_core::youtube::init(&db)?;
    let (g, m) = fake(db.clone()).await?;
    let tmp = tempfile::tempdir()?;
    let usb = Drive {
        root: tmp.path().to_path_buf(),
        free: None,
        writable: false,
    };
    fs::write(tmp.path().join(CONFIG_FILE),br#"{"installed":{"client_id":"test.apps.googleusercontent.com","client_secret":"mock-client"}}"#)?;
    m.deny_drive.store(true, Ordering::SeqCst);
    let challenge = g.begin(std::slice::from_ref(&usb), false, true).await?;
    assert_eq!(*m.scope.lock().unwrap(), format!("{READ} {}", drive::SCOPE));
    assert!(g.finish(challenge).await.is_err());
    assert!(account(&db)?.is_none());
    assert!(g.set_device_sync(true).await.is_err());
    m.deny_drive.store(false, Ordering::SeqCst);
    let challenge = g.begin(&[usb], false, true).await?;
    g.accept(g.finish(challenge).await?)?;
    assert!(!drive::enabled(&db, CHANNEL)?);
    assert!(g.enable().await.is_err());
    let clip = super::super::Clip::from_id("v12345678_A")?;
    history::embedded(&db, &clip, 6000, 12000, false)?;
    assert!(!drive::pending(&db)?);
    g.set_device_sync(true).await?;
    assert!(drive::enabled(&db, CHANNEL)?);
    let mut denied = account(&db)?.unwrap();
    denied.drive = false;
    assert!(g.accept(denied).is_err());
    history::embedded(&db, &clip, 7500, 12000, false)?;
    assert!(drive::pending(&db)?);
    let challenge = g.begin(&[], true, true).await?;
    assert_eq!(
        *m.scope.lock().unwrap(),
        format!("{WRITE} {}", drive::SCOPE)
    );
    g.accept(g.finish(challenge).await?)?;
    assert!(drive::pending(&db)?);
    assert!(db.kv_get(history::SYNC)?.is_none());
    g.set_device_sync(false).await?;
    assert!(!drive::pending(&db)?);
    assert!(g.disconnect().await?);
    assert!(feed::account(&db)?.is_none());
    assert_eq!(history::lookup(&db, &clip.id)?.unwrap().position, 7500);
    Ok(())
}

#[tokio::test]
async fn remote_control_requires_separate_read_and_playback_consent() -> Result<()> {
    use crate::catalog::{Action as Nav, Page as Screen};
    use crate::youtube::browse::{self, Action, Page};
    let (app, _, root) = crate::tests::fixture()?;
    let service = Service::new(app.clone(), root.path().into())?;
    let db = &app.db;
    let grant = |write| Account {
        channel: CHANNEL.into(),
        name: "Television".into(),
        write,
        drive: false,
        refresh: "example".into(),
        client: ClientInfo {
            client_id: "test.apps.googleusercontent.com".into(),
            client_secret: "mock-client".into(),
        },
    };
    assert!(
        !browse::home(&app, &[])?
            .iter()
            .any(|r| matches!(r.action, Nav::Open(Screen::Tube(Page::Library(_)))))
    );
    service.google.accept(grant(false))?;
    let home = browse::home(&app, &[])?;
    for shelf in [Shelf::WatchLater, Shelf::Liked] {
        let page = Page::Library(shelf);
        assert!(
            home.iter()
                .any(|r| matches!(&r.action,Nav::Open(Screen::Tube(p)) if p==&page))
        );
        assert!(page.local());
        let empty = browse::load(&service, &page, &[]).await?;
        assert!(matches!(empty[0].action,Nav::Tube(Action::RefreshShelf(s)) if s==shelf));
    }
    let account = browse::load(&service, &Page::Account, &[]).await?;
    assert!(
        account
            .iter()
            .any(|r| matches!(r.action, Nav::Open(Screen::Tube(Page::HistoryConsent))))
    );
    assert!(
        !account
            .iter()
            .any(|r| matches!(r.action, Nav::Open(Screen::Tube(Page::ReportConsent))))
    );
    assert!(
        browse::perform(&service, Action::ShareProgress(true))
            .await
            .is_err()
    );
    browse::perform(&service, Action::ShowHistory(true)).await?;
    let consent = browse::load(&service, &Page::ReportConsent, &[]).await?;
    assert!(matches!(consent[0].action, Nav::Back));
    assert!(matches!(
        consent[1].action,
        Nav::Open(Screen::Tube(Page::Connect(true, false)))
    ));
    assert!(
        browse::perform(&service, Action::ShareProgress(true))
            .await
            .is_err()
    );
    service.google.accept(grant(true))?;
    assert!(!innertube::reporting(db, CHANNEL)?);
    let consent = browse::load(&service, &Page::ReportConsent, &[]).await?;
    assert!(matches!(
        consent[1].action,
        Nav::Tube(Action::ShareProgress(true))
    ));
    browse::perform(&service, Action::ShareProgress(true)).await?;
    assert!(innertube::reporting(db, CHANNEL)?);
    assert!(service.google.accept(grant(false)).is_err());
    assert!(!drive::enabled(db, CHANNEL)? && db.kv_get(history::SYNC)?.is_none());
    db.with(|c|c.execute_batch("
        INSERT INTO yt_inner_cards(owner,shelf,id,idx,title,channel,author,published,description,duration,position,watched,fetched)
        SELECT value,'FEhistory','v12345678_A',0,'A lecture','','',0,'',100000,0,0,strftime('%s','now')*1000
        FROM kv WHERE key='yt.feed.owner';"))?;
    let recent = browse::load(&service, &Page::History, &[]).await?;
    assert_eq!(recent[0].note, "Viewed on YouTube");
    let Nav::Open(Screen::Tube(detail @ Page::Detail(_, browse::Source::Public))) =
        &recent[0].action
    else {
        panic!("expected native detail")
    };
    let choices = browse::load(&service, detail, &[]).await?;
    assert!(
        choices
            .iter()
            .any(|r| matches!(r.action, Nav::Tube(Action::Stream(_))))
    );
    assert!(
        choices
            .iter()
            .any(|r| matches!(r.action, Nav::Open(Screen::Tube(Page::Related(_)))))
    );
    assert!(
        !choices
            .iter()
            .any(|r| matches!(r.action, Nav::Tube(Action::Follow(..))))
    );
    assert!(!Page::Related("v12345678_A".into()).local());
    browse::perform(&service, Action::ShowHistory(false)).await?;
    assert!(!innertube::reporting(db, CHANNEL)?);
    assert!(history::recent(db)?.is_empty());
    assert!(service.google.sync_history(true).await.is_err());
    Ok(())
}
