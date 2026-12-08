//! Handler tests (tower oneshot, in-memory db, temp data dir).
use super::*;
use crate::app::{App, Paths};
use crate::db::Db;
use crate::model::{ItemKind, ItemRef, Subtitle, WatchState};
use axum::body::Body;
use axum::http::Request as HttpRequest;
use tower::ServiceExt;

const PORT: u16 = 40999;

fn ctx() -> (Ctx, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::for_dir(dir.path().to_path_buf());
    paths.ensure().unwrap();
    let app = App::new(Db::open_in_memory().unwrap(), paths).unwrap();
    (
        Ctx {
            app,
            port: PORT,
            live: Arc::new(Live::default()),
        },
        dir,
    )
}

fn req(method: &str, uri: &str) -> axum::http::request::Builder {
    HttpRequest::builder()
        .method(method)
        .uri(uri)
        .header("host", format!("127.0.0.1:{PORT}"))
}

async fn send(ctx: &Ctx, r: HttpRequest<Body>) -> (StatusCode, serde_json::Value) {
    let resp = router(ctx.clone()).oneshot(r).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 10 << 20)
        .await
        .unwrap();
    let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, v)
}

fn json_req(method: &str, uri: &str, v: serde_json::Value) -> HttpRequest<Body> {
    req(method, uri)
        .header("content-type", "application/json")
        .header(CSRF_HEADER, CSRF_VALUE)
        .body(Body::from(v.to_string()))
        .unwrap()
}

#[tokio::test]
async fn web_rejects_foreign_host() {
    let (c, _d) = ctx();
    let r = HttpRequest::builder()
        .uri("/api/settings")
        .header("host", format!("evil.example:{PORT}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&c, r).await.0, StatusCode::FORBIDDEN);
    let r = HttpRequest::builder()
        .uri("/api/settings")
        .header("host", "127.0.0.1:1")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&c, r).await.0, StatusCode::FORBIDDEN);
    let r = HttpRequest::builder()
        .uri("/api/settings")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&c, r).await.0, StatusCode::FORBIDDEN);
    let r = HttpRequest::builder()
        .uri("/api/settings")
        .header("host", format!("localhost:{PORT}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&c, r).await.0, StatusCode::OK);
}

#[tokio::test]
async fn web_mutations_need_csrf_header_and_same_origin() {
    let (c, _d) = ctx();
    let r = req("POST", "/api/sync").body(Body::empty()).unwrap();
    assert_eq!(send(&c, r).await.0, StatusCode::FORBIDDEN);
    let r = req("POST", "/api/sync")
        .header(CSRF_HEADER, "other")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&c, r).await.0, StatusCode::FORBIDDEN);
    let r = req("POST", "/api/sync")
        .header(CSRF_HEADER, CSRF_VALUE)
        .header("origin", "http://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&c, r).await.0, StatusCode::FORBIDDEN);
    let r = req("POST", "/api/sync")
        .header(CSRF_HEADER, CSRF_VALUE)
        .header("origin", format!("http://127.0.0.1:{PORT}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&c, r).await.0, StatusCode::OK);
    let r = req("DELETE", "/api/rules/1").body(Body::empty()).unwrap();
    assert_eq!(send(&c, r).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn web_serves_ui() {
    let (c, _d) = ctx();
    let resp = router(c.clone())
        .oneshot(req("GET", "/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get("content-security-policy").is_some());
    let b = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&b).contains("/app.js"));
    let (s, v) = send(&c, req("GET", "/api/nope").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(v["error"].is_string());
}

#[tokio::test]
async fn web_settings_roundtrip_and_password_mask() {
    let (c, d) = ctx();
    let (s, v) = send(&c, req("GET", "/api/settings").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["max_concurrent_downloads"], 2);
    assert!(!v["media_dir"].as_str().unwrap().is_empty());

    let mut v2 = v.clone();
    v2["max_concurrent_downloads"] = 3.into();
    v2["opensubtitles_password"] = "secret".into();
    v2["opensubtitles_api_key"] = "APIKEY123".into();
    v2["media_dir"] = d
        .path()
        .join("media2")
        .to_string_lossy()
        .into_owned()
        .into();
    v2["subtitle_languages"] = serde_json::json!([" EN ", "no", ""]);
    let (s, out) = send(&c, json_req("PUT", "/api/settings", v2.clone())).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(out["max_concurrent_downloads"], 3);
    assert_eq!(out["opensubtitles_password"], PASSWORD_MASK_FOR_TEST);
    assert_eq!(out["opensubtitles_api_key"], PASSWORD_MASK_FOR_TEST);
    assert!(!out.to_string().contains("APIKEY123"));
    assert_eq!(out["subtitle_languages"], serde_json::json!(["en", "no"]));
    assert!(d.path().join("media2").is_dir());
    assert_eq!(
        c.app
            .db
            .settings()
            .unwrap()
            .opensubtitles_password
            .as_deref(),
        Some("secret")
    );

    // Sending the mask back keeps the stored password and API key.
    let (s, _) = send(&c, json_req("PUT", "/api/settings", out.clone())).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        c.app
            .db
            .settings()
            .unwrap()
            .opensubtitles_api_key
            .as_deref(),
        Some("APIKEY123")
    );
    let (_, got) = send(&c, req("GET", "/api/settings").body(Body::empty()).unwrap()).await;
    assert_eq!(got["opensubtitles_api_key"], PASSWORD_MASK_FOR_TEST);
    assert_eq!(
        c.app
            .db
            .settings()
            .unwrap()
            .opensubtitles_password
            .as_deref(),
        Some("secret")
    );

    // Validation.
    let mut bad = out.clone();
    bad["max_concurrent_downloads"] = 0.into();
    let (s, e) = send(&c, json_req("PUT", "/api/settings", bad)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(e["error"].as_str().unwrap().contains("max_concurrent"));
}

const PASSWORD_MASK_FOR_TEST: &str = "********";

#[test]
fn web_only_browsing_counts_as_ui_activity() {
    let r = |p: &str| HttpRequest::builder().uri(p).body(Body::empty()).unwrap();
    for p in [
        "/api/servers/abc/sections",
        "/api/servers/abc/items/12/children",
        "/api/servers/abc/search?q=x",
        "/api/img?server=a&path=/library/metadata/1/thumb",
        "/api/poster/abc/12",
        "/api/local-thumb/abc/12",
        "/api/play",
    ] {
        assert!(is_browsing_request(&r(p)), "{p}");
    }
    for p in [
        "/api/status",
        "/api/downloads",
        "/api/events",
        "/api/player/stop",
        "/api/library",
        "/api/settings",
        "/api/rules",
        "/",
        "/app.js",
    ] {
        assert!(!is_browsing_request(&r(p)), "{p}");
    }
    // UI-initiated background refreshes of browse pages don't count either.
    let bg = HttpRequest::builder()
        .uri("/api/servers/abc/sections")
        .header(BACKGROUND_HEADER, "1")
        .body(Body::empty())
        .unwrap();
    assert!(!is_browsing_request(&bg));
}

fn item(
    rk: &str,
    kind: ItemKind,
    show: Option<(&str, i32, i32)>,
    local: Option<&str>,
) -> crate::model::Item {
    crate::model::Item {
        server_id: "srv".into(),
        rating_key: rk.into(),
        kind,
        title: format!("Title {rk}"),
        year: Some(2020),
        summary: None,
        duration_ms: Some(1_000_000),
        thumb: None,
        show_title: show.map(|_| "My Show".to_string()),
        show_rating_key: show.map(|s| s.0.to_string()),
        season_index: show.map(|s| s.1),
        episode_index: show.map(|s| s.2),
        part_key: None,
        part_size: Some(1234),
        container: Some("mkv".into()),
        local_path: local.map(String::from),
        local_thumb: None,
        updated_at: now_ms(),
    }
}

#[tokio::test]
async fn web_library_groups_shows_and_movies() {
    let (c, d) = ctx();
    let db = &c.app.db;
    let f = d.path().join("ep.mkv");
    std::fs::write(&f, b"0123456789").unwrap();
    let fp = f.to_string_lossy().into_owned();
    db.upsert_item(&item(
        "e2",
        ItemKind::Episode,
        Some(("show1", 1, 2)),
        Some(&fp),
    ))
    .unwrap();
    db.upsert_item(&item(
        "e1",
        ItemKind::Episode,
        Some(("show1", 1, 1)),
        Some(&fp),
    ))
    .unwrap();
    db.upsert_item(&item(
        "e3",
        ItemKind::Episode,
        Some(("show1", 2, 1)),
        Some("C:/missing/file.mkv"),
    ))
    .unwrap();
    db.upsert_item(&item("m1", ItemKind::Movie, None, Some(&fp)))
        .unwrap();
    db.upsert_item(&item("notlocal", ItemKind::Movie, None, None))
        .unwrap();
    db.put_watch_state(&WatchState {
        server_id: "srv".into(),
        rating_key: "e1".into(),
        view_offset_ms: 0,
        watched: true,
        view_count: 1,
        last_viewed_at: None,
        local_updated_at: now_ms(),
        dirty: false,
    })
    .unwrap();
    let r1 = ItemRef {
        server_id: "srv".into(),
        rating_key: "e1".into(),
    };
    db.add_subtitle(&Subtitle {
        id: 0,
        server_id: "srv".into(),
        rating_key: "e1".into(),
        language: Some("eng".into()),
        codec: Some("srt".into()),
        source: "plex_external".into(),
        forced: false,
        hearing_impaired: false,
        title: None,
        local_path: "x.srt".into(),
        created_at: now_ms(),
    })
    .unwrap();
    db.want_subtitle(
        &ItemRef {
            server_id: "srv".into(),
            rating_key: "e2".into(),
        },
        "nor",
    )
    .unwrap();
    let dl = db.enqueue_download(&r1, 0, None).unwrap();

    let (s, v) = send(&c, req("GET", "/api/library").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let shows = v["shows"].as_array().unwrap();
    assert_eq!(shows.len(), 1);
    let show = &shows[0];
    assert_eq!(show["title"], "My Show");
    assert_eq!(show["episode_count"], 3);
    assert_eq!(show["unwatched_count"], 2);
    let seasons = show["seasons"].as_array().unwrap();
    assert_eq!(seasons.len(), 2);
    let eps = seasons[0]["episodes"].as_array().unwrap();
    assert_eq!(eps[0]["rating_key"], "e1");
    assert_eq!(eps[0]["watched"], true);
    assert_eq!(eps[0]["subtitles"], serde_json::json!(["eng"]));
    assert_eq!(eps[0]["size_bytes"], 10);
    assert_eq!(eps[0]["download_id"], dl);
    assert_eq!(eps[1]["subtitle_wants"][0]["language"], "nor");
    assert_eq!(seasons[1]["episodes"][0]["file_exists"], false);
    assert_eq!(v["movies"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn web_downloads_and_rules() {
    let (c, _d) = ctx();
    let db = &c.app.db;
    db.upsert_item(&item("e1", ItemKind::Episode, Some(("show1", 1, 1)), None))
        .unwrap();
    let r1 = ItemRef {
        server_id: "srv".into(),
        rating_key: "e1".into(),
    };
    let id = db.enqueue_download(&r1, 2 * 10_000_000 + 5, None).unwrap();
    db.set_download_progress(id, 617, Some(1234)).unwrap();
    let (s, v) = send(
        &c,
        req("GET", "/api/downloads").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v[0]["name"], "My Show - S01E01 - Title e1");
    assert!((v[0]["progress"].as_f64().unwrap() - 0.5).abs() < 0.01);

    // Move to top.
    let other = db
        .enqueue_download(
            &ItemRef {
                server_id: "srv".into(),
                rating_key: "x".into(),
            },
            10_000_000 + 1,
            None,
        )
        .unwrap();
    let (s, _) = send(
        &c,
        json_req(
            "POST",
            &format!("/api/downloads/{id}/top"),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        db.download(id).unwrap().unwrap().priority < db.download(other).unwrap().unwrap().priority
    );
    // ...and back down.
    let (s, _) = send(
        &c,
        json_req(
            "POST",
            &format!("/api/downloads/{id}/down"),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        db.download(id).unwrap().unwrap().priority > db.download(other).unwrap().unwrap().priority
    );
    let (s, _) = send(
        &c,
        json_req(
            "POST",
            &format!("/api/downloads/{id}/bogus"),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(
        &c,
        json_req("POST", "/api/downloads/99999/pause", serde_json::json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Rules: create, dedupe by show, update, delete.
    let body = serde_json::json!({ "server_id": "srv", "kind": "show", "target_rating_key": "show1", "title": "My Show", "keep_unwatched": 4 });
    let (s, r) = send(&c, json_req("POST", "/api/rules", body.clone())).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let rid = r["id"].as_i64().unwrap();
    let mut body2 = body.clone();
    body2["keep_unwatched"] = 6.into();
    let (_, r2) = send(&c, json_req("POST", "/api/rules", body2)).await;
    assert_eq!(r2["id"].as_i64().unwrap(), rid);
    assert_eq!(r2["keep_unwatched"], 6);
    let (s, r3) = send(
        &c,
        json_req(
            "PUT",
            &format!("/api/rules/{rid}"),
            serde_json::json!({ "enabled": false, "delete_watched": true }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r3["enabled"], false);
    assert_eq!(r3["keep_unwatched"], 6);
    let (s, _) = send(
        &c,
        json_req(
            "POST",
            "/api/rules",
            serde_json::json!({ "server_id": "srv", "kind": "show" }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (_, list) = send(&c, req("GET", "/api/rules").body(Body::empty()).unwrap()).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    let (s, _) = send(
        &c,
        json_req(
            "DELETE",
            &format!("/api/rules/{rid}"),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(db.rules().unwrap().is_empty());
}

#[tokio::test]
async fn web_degrades_gracefully_without_services() {
    let (c, _d) = ctx();
    // No account / unreachable servers / stub services: errors are JSON, never panics.
    let (s, v) = send(&c, req("GET", "/api/auth").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["signed_in"], false);
    let (s, v) = send(
        &c,
        req("GET", "/api/servers/nope/sections")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["offline"], true);
    let (s, v) = send(
        &c,
        req("GET", "/api/img?sid=nope&path=/x")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(s.is_client_error(), "{s} {v}");
    let (s, _) = send(
        &c,
        req("GET", "/api/img?sid=nope&path=file:///c:/x")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, v) = send(&c, req("GET", "/api/status").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["signed_in"], false);
    let (s, v) = send(
        &c,
        json_req(
            "POST",
            "/api/play",
            serde_json::json!({ "server_id": "a", "rating_key": "b" }),
        ),
    )
    .await;
    // Unknown, not downloaded and no server: a JSON error, not a panic.
    assert!(s.is_client_error() || s.is_server_error(), "{s} {v}");
    assert!(v["error"].is_string());
}

#[test]
fn web_redacts_tokens() {
    use super::api::redact;
    assert_eq!(
        redact("GET /x?X-Plex-Token=abc123&a=1"),
        "GET /x?X-Plex-Token=<redacted>&a=1"
    );
    assert_eq!(redact("token: \"s3cr3t\" ok"), "token: \"<redacted>\" ok");
    assert_eq!(redact("no tokens here"), "no tokens here");
    assert_eq!(redact("accessToken=zz"), "accessToken=<redacted>");
}

#[tokio::test]
async fn web_onboarding_and_diagnostics() {
    let (c, _d) = ctx();
    let db = &c.app.db;
    // No owned server yet.
    let (s, _) = send(
        &c,
        json_req("POST", "/api/onboarding/ondeck", serde_json::json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    for (id, owned) in [("own", true), ("shared", false)] {
        db.upsert_server(&crate::model::ServerInfo {
            id: id.into(),
            name: format!("srv-{id}"),
            access_token: "SECRET-SERVER-TOKEN".into(),
            owned,
            connections: vec![],
            best_uri: None,
            last_seen: None,
        })
        .unwrap();
    }
    let (s, v) = send(
        &c,
        json_req("POST", "/api/onboarding/ondeck", serde_json::json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["created"].as_array().unwrap().len(), 1);
    let rules = db.rules().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].kind, crate::model::RuleKind::OnDeck);
    assert_eq!(rules[0].server_id, "own");
    assert_eq!(rules[0].keep_unwatched, 2);
    // Idempotent.
    let (_, v) = send(
        &c,
        json_req("POST", "/api/onboarding/ondeck", serde_json::json!({})),
    )
    .await;
    assert_eq!(v["created"].as_array().unwrap().len(), 0);

    let mut st = c.app.settings();
    st.opensubtitles_password = Some("OS-PASSWORD".into());
    st.opensubtitles_api_key = Some("OS-KEY".into());
    db.save_settings(&st).unwrap();
    db.set_account_token(Some("ACCOUNT-TOKEN")).unwrap();
    let (s, v) = send(
        &c,
        req("GET", "/api/diagnostics").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let text = v["text"].as_str().unwrap();
    assert!(
        text.contains("srv-own") && text.contains("Signed in: true"),
        "{text}"
    );
    for secret in [
        "OS-PASSWORD",
        "OS-KEY",
        "ACCOUNT-TOKEN",
        "SECRET-SERVER-TOKEN",
    ] {
        assert!(!text.contains(secret), "{secret} leaked");
    }
}

#[test]
fn web_image_paths_are_server_relative_only() {
    use super::api::image_path_allowed as ok;
    assert!(ok("/library/metadata/123/thumb/1699999999"));
    assert!(ok("/library/metadata/123/art"));
    assert!(ok("/photo/:/transcode?width=10"));
    for bad in [
        "http://192.168.1.1/admin",
        "https://example.com/x.jpg",
        "//evil.example/x",
        "/library/metadata/1/../../../x",
        "/library//metadata/1",
        "/photo/:/transcode?url=http://10.0.0.1/",
        "/library/metadata/1@evil",
        "/:/prefs",
        "/library/sections/1/all",
        "relative/path",
        "",
    ] {
        assert!(!ok(bad), "{bad} accepted");
    }
}

#[tokio::test]
async fn web_img_rejects_urls_and_cross_site_reads() {
    let (c, _d) = ctx();
    let (s, _) = send(
        &c,
        req("GET", "/api/img?sid=x&path=http%3A%2F%2F10.0.0.1%2F")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    for (site, want) in [
        ("cross-site", StatusCode::FORBIDDEN),
        ("same-site", StatusCode::FORBIDDEN),
        ("same-origin", StatusCode::OK),
        ("none", StatusCode::OK),
    ] {
        let (s, _) = send(
            &c,
            req("GET", "/api/status")
                .header("sec-fetch-site", site)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, want, "{site}");
    }
    // The UI shell itself stays reachable (e.g. opened from the tray).
    let (s, _) = send(
        &c,
        req("GET", "/")
            .header("sec-fetch-site", "cross-site")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[test]
fn web_image_cache_is_pruned_lru() {
    let d = tempfile::tempdir().unwrap();
    let sub = d.path().join("ab");
    std::fs::create_dir_all(&sub).unwrap();
    let t0 = std::time::SystemTime::now() - std::time::Duration::from_secs(10_000);
    for i in 0..10u64 {
        let p = sub.join(format!("{i}.img"));
        std::fs::write(&p, vec![0u8; 1000]).unwrap();
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(t0 + std::time::Duration::from_secs(i * 10))
            .unwrap();
    }
    assert_eq!(super::api::prune_image_cache(d.path(), 20_000), 0);
    // Cap 5000 bytes -> prune to <= 4500: the 6 oldest go.
    assert_eq!(super::api::prune_image_cache(d.path(), 5000), 6);
    let mut left: Vec<String> = std::fs::read_dir(&sub)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["6.img", "7.img", "8.img", "9.img"]);
}

#[test]
fn web_maps_plex_errors_to_statuses() {
    let mk = |status: u16| {
        anyhow::Error::new(crate::plex::HttpStatusError {
            status,
            what: "GET /library/metadata/1".into(),
            message: None,
        })
    };
    assert_eq!(
        super::api::upstream_for_test(mk(404)).status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        super::api::upstream_for_test(mk(400)).status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        super::api::upstream_for_test(mk(401)).status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        super::api::upstream_for_test(mk(500)).status,
        StatusCode::BAD_GATEWAY
    );
    let e = super::api::upstream_for_test(mk(404));
    assert!(!e.message.is_empty());
}

#[tokio::test]
async fn web_check_dir_status_port_and_languages() {
    let (c, d) = ctx();
    let good = d.path().join("media ok");
    let (s, v) = send(
        &c,
        json_req(
            "POST",
            "/api/check-dir",
            serde_json::json!({ "path": good.to_string_lossy() }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], true, "{v}");
    assert!(good.is_dir());
    let (_, v) = send(
        &c,
        json_req(
            "POST",
            "/api/check-dir",
            serde_json::json!({ "path": "relative/dir" }),
        ),
    )
    .await;
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().unwrap().contains("full path"));
    // A file where a folder is expected cannot be used.
    let file = d.path().join("afile");
    std::fs::write(&file, b"x").unwrap();
    let (_, v) = send(
        &c,
        json_req(
            "POST",
            "/api/check-dir",
            serde_json::json!({ "path": file.to_string_lossy() }),
        ),
    )
    .await;
    assert_eq!(v["ok"], false, "{v}");

    let (_, st) = send(&c, req("GET", "/api/status").body(Body::empty()).unwrap()).await;
    assert_eq!(st["port"], PORT);
    assert!(st["configured_port"].is_number());

    let (s, langs) = send(
        &c,
        req("GET", "/api/languages").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let langs = langs.as_array().unwrap();
    assert!(
        langs
            .iter()
            .any(|l| l["code"] == "eng" && l["code1"] == "en" && l["name"] == "English"),
        "{langs:?}"
    );
}

#[tokio::test]
async fn web_details_include_queue_position() {
    let (c, _d) = ctx();
    let db = &c.app.db;
    for (rk, prio) in [("a", 10), ("b", 20), ("c", 30)] {
        db.upsert_item(&item(rk, ItemKind::Movie, None, None))
            .unwrap();
        let id = db
            .enqueue_download(
                &ItemRef {
                    server_id: "srv".into(),
                    rating_key: rk.into(),
                },
                prio,
                None,
            )
            .unwrap();
        let _ = id;
    }
    let all = db.downloads().unwrap();
    let pos = super::api::queue_positions_for_test(&all);
    let id_of = |rk: &str| all.iter().find(|d| d.rating_key == rk).unwrap().id;
    assert_eq!(pos[&id_of("a")], 1);
    assert_eq!(pos[&id_of("c")], 3);
    let (_, list) = send(
        &c,
        req("GET", "/api/downloads").body(Body::empty()).unwrap(),
    )
    .await;
    assert!(list[0]["bytes_received"].is_number(), "{list}");
}

#[tokio::test]
async fn web_show_poster_falls_back_to_local_episode_thumb() {
    let (c, d) = ctx();
    let thumb = d.path().join("ep-thumb.jpg");
    std::fs::write(&thumb, b"\xff\xd8\xff\xe0fakejpeg").unwrap();
    let mut ep = item(
        "e1",
        ItemKind::Episode,
        Some(("show1", 1, 1)),
        Some("C:/x.mkv"),
    );
    ep.local_thumb = Some(thumb.to_string_lossy().into_owned());
    c.app.db.upsert_item(&ep).unwrap();
    let resp = router(c.clone())
        .oneshot(
            req("GET", "/api/local-thumb/srv/show1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(&body[..], b"\xff\xd8\xff\xe0fakejpeg");
    // No artwork at all: a 1x1 placeholder (200), not a 404.
    let resp = router(c.clone())
        .oneshot(
            req("GET", "/api/local-thumb/srv/unknown")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("x-placeholder").unwrap(), "1");
    let (s, _) = send(
        &c,
        req("GET", "/api/poster/srv/..%2Fx")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// A mobile-like platform that records the calls the web layer makes.
#[derive(Default)]
struct FakeMobile {
    battery_opened: std::sync::atomic::AtomicU32,
    settings_seen: std::sync::Mutex<Vec<(u32, bool)>>,
}

impl crate::app::platform::Platform for FakeMobile {
    fn kind(&self) -> &'static str {
        "fake-mobile"
    }
    fn features(&self) -> crate::app::platform::Features {
        let mut f = crate::app::platform::HeadlessPlatform.features();
        f.background_jobs = true;
        f.battery_settings = true;
        f
    }
    fn notify(&self, _n: &crate::app::platform::Notification) -> bool {
        false
    }
    fn open_url(&self, _url: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn open_path(&self, _path: &std::path::Path) -> anyhow::Result<()> {
        Ok(())
    }
    fn settings_changed(&self, s: &crate::model::Settings) {
        self.settings_seen
            .lock()
            .unwrap()
            .push((s.background_sync_hours, s.background_charging_only));
    }
    fn power_status(&self) -> Option<crate::app::platform::PowerStatus> {
        Some(crate::app::platform::PowerStatus {
            ignoring_battery_optimizations: false,
            background_restricted: true,
            power_save_mode: false,
            device_idle: false,
        })
    }
    fn open_battery_settings(&self) -> anyhow::Result<()> {
        self.battery_opened
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn web_platform_power_battery_and_background_settings() {
    // Desktop/headless: no power info, battery page not supported.
    let (c, _d) = ctx();
    let (s, v) = send(&c, req("GET", "/api/platform").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["power"].is_null(), "{v}");
    assert_eq!(v["downloads_held"], false);
    assert_eq!(v["features"]["battery_settings"], false);
    let (s, _) = send(
        &c,
        json_req("POST", "/api/battery-settings", serde_json::json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_IMPLEMENTED);

    // Mobile platform.
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::for_dir(dir.path().to_path_buf());
    paths.ensure().unwrap();
    let fake = Arc::new(FakeMobile::default());
    let app = App::with_platform(Db::open_in_memory().unwrap(), paths, fake.clone()).unwrap();
    let c = Ctx {
        app: app.clone(),
        port: PORT,
        live: Arc::new(Live::default()),
    };
    let (_, v) = send(&c, req("GET", "/api/platform").body(Body::empty()).unwrap()).await;
    assert_eq!(v["kind"], "fake-mobile");
    assert_eq!(v["features"]["background_jobs"], true);
    assert_eq!(v["power"]["background_restricted"], true, "{v}");
    assert_eq!(v["power"]["ignoring_battery_optimizations"], false);
    let (s, _) = send(
        &c,
        json_req("POST", "/api/battery-settings", serde_json::json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        fake.battery_opened
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // Background settings are clamped and handed to the platform.
    let mut st = serde_json::to_value(app.settings()).unwrap();
    st["background_sync_hours"] = serde_json::json!(99);
    st["background_charging_only"] = serde_json::json!(true);
    let (s, v) = send(&c, json_req("PUT", "/api/settings", st)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["background_sync_hours"], 24);
    assert_eq!(*fake.settings_seen.lock().unwrap(), vec![(24, true)]);

    // A platform hold shows up as the blocked reason.
    app.downloads.set_held(true);
    let (_, v) = send(&c, req("GET", "/api/platform").body(Body::empty()).unwrap()).await;
    assert_eq!(v["downloads_held"], true);
    assert_eq!(
        v["downloads_blocked"],
        crate::download::network::HELD_IN_BACKGROUND
    );
}
