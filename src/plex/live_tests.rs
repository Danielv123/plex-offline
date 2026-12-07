//! Live tests against the real Plex account. All `#[ignore]`; run with
//! `cargo test plex -- --ignored --nocapture --test-threads=1`.
//! Credentials come from `dev-secrets/plex.env`; a cached token from `dev-secrets/account_token.txt`.
//! Never print passwords or tokens.
use super::*;
use std::path::PathBuf;

const OWNED: &str = "vm-plex-win10";
const SHARED: &str = "Plextreme";
const SHOW_KEY: &str = "126404"; // Criminal Minds
const EPISODE_KEY: &str = "126433"; // Criminal Minds S04E07

fn secrets_dir() -> PathBuf {
    match std::env::var_os("PLEX_DEV_SECRETS") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dev-secrets"),
    }
}

fn creds() -> (String, String) {
    let text =
        std::fs::read_to_string(secrets_dir().join("plex.env")).expect("dev-secrets/plex.env");
    let mut login = String::new();
    let mut pass = String::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
        match k.trim() {
            "PLEX_LOGIN" => login = v,
            "PLEX_PASSWORD" => pass = v,
            _ => {}
        }
    }
    (login, pass)
}

fn new_plex() -> Plex {
    let db = Db::open_in_memory().unwrap();
    // Fixed client id so test runs do not register a new device every time.
    db.kv_set("client_id", "plex-offline-devtest").unwrap();
    let cid = db.client_id().unwrap();
    Plex::new(db, cid).unwrap()
}

/// Signed-in client using the cached token (falls back to password sign-in).
async fn signed_in() -> Plex {
    let plex = new_plex();
    if let Ok(t) = std::fs::read_to_string(secrets_dir().join("account_token.txt")) {
        let t = t.trim();
        if !t.is_empty() {
            plex.db.set_account_token(Some(t)).unwrap();
            if plex.account().await.unwrap().is_some() {
                return plex;
            }
        }
    }
    let (l, p) = creds();
    plex.sign_in(&l, &p, None).await.expect("sign in");
    plex
}

async fn conn_by_name(plex: &Plex, name: &str) -> ServerConn {
    let servers = plex.refresh_servers().await.unwrap();
    let s = servers
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("server {name} not found"));
    plex.connect(&s.id).await.unwrap()
}

#[tokio::test]
#[ignore]
async fn live_plex_sign_in_password() {
    let plex = new_plex();
    let (l, p) = creds();
    let a = plex.sign_in(&l, &p, None).await.unwrap();
    println!("signed in as {} plex_pass={}", a.username, a.plex_pass);
    assert!(!a.username.is_empty());
    assert!(plex.db.account_token().unwrap().is_some());
    let a2 = plex.account().await.unwrap().unwrap();
    assert_eq!(a.username, a2.username);
    // Wrong password -> clean error
    let err = plex
        .sign_in(&l, "definitely-wrong-password", None)
        .await
        .unwrap_err();
    println!("wrong password error: {err:#}");
    assert_eq!(http_status(&err), Some(401));
    assert_eq!(user_message(&err), "Wrong email/username or password");
}

#[tokio::test]
#[ignore]
async fn live_plex_pin() {
    let plex = new_plex();
    let pin = plex.pin_start().await.unwrap();
    assert!(pin.id > 0 && !pin.code.is_empty());
    println!(
        "pin id={} code len={} url={}",
        pin.id,
        pin.code.len(),
        plex.pin_auth_url(&pin).replace(&pin.code, "<code>")
    );
    assert!(plex.pin_check(pin.id).await.unwrap().is_none());
}

#[tokio::test]
#[ignore]
async fn live_plex_browse() {
    let plex = signed_in().await;
    let acct = plex.account().await.unwrap().unwrap();
    println!("account {} plex_pass={}", acct.username, acct.plex_pass);

    let servers = plex.refresh_servers().await.unwrap();
    for s in &servers {
        println!(
            "server {} owned={} conns={}",
            s.name,
            s.owned,
            s.connections.len()
        );
    }
    assert!(servers.iter().any(|s| s.name == OWNED && s.owned));
    assert!(servers.iter().any(|s| s.name == SHARED && !s.owned));

    for name in [OWNED, SHARED] {
        let id = servers.iter().find(|s| s.name == name).unwrap().id.clone();
        let t = Instant::now();
        let c = plex.connect(&id).await.unwrap();
        println!("{name}: connected via {} in {:?}", c.base_url, t.elapsed());
        assert_eq!(
            plex.db.server(&id).unwrap().unwrap().best_uri.as_deref(),
            Some(c.base_url.as_str())
        );
        let t = Instant::now();
        let c2 = plex.connect(&id).await.unwrap();
        assert_eq!(c2.base_url, c.base_url);
        assert!(t.elapsed() < Duration::from_millis(50), "cached connect");
        // Re-probe via best_uri
        plex.invalidate(&id);
        let t = Instant::now();
        let c3 = plex.connect(&id).await.unwrap();
        println!(
            "{name}: reconnect (best uri) {} in {:?}",
            c3.base_url,
            t.elapsed()
        );

        let sections = c.sections().await.unwrap();
        println!(
            "{name}: sections {:?}",
            sections
                .iter()
                .map(|s| (&s.key, &s.kind, &s.title))
                .collect::<Vec<_>>()
        );
        assert!(!sections.is_empty());
        for kind in ["movie", "show"] {
            if let Some(sec) = sections.iter().find(|s| s.kind == kind) {
                let (page, total) = c
                    .browse(&sec.key, 0, 5, Some("titleSort"), false)
                    .await
                    .unwrap();
                let (upage, utotal) = c
                    .browse(&sec.key, 0, 5, Some("addedAt:desc"), true)
                    .await
                    .unwrap();
                println!(
                    "{name}/{}: {} total, first {:?}; unwatched {} first {:?}",
                    sec.title,
                    total,
                    page.first().map(|e| &e.title),
                    utotal,
                    upage.first().map(|e| &e.title)
                );
                assert!(page.len() <= 5 && total >= page.len());
                assert!(utotal <= total);
            }
        }
    }

    let c = conn_by_name(&plex, OWNED).await;
    let found = c.search("criminal minds").await.unwrap();
    assert!(found
        .iter()
        .any(|e| e.rating_key == SHOW_KEY && e.kind == "show"));

    let seasons = c.children(SHOW_KEY).await.unwrap();
    assert!(seasons.iter().all(|s| s.kind == "season"));
    let s4 = seasons.iter().find(|s| s.season_index == Some(4)).unwrap();
    let eps = c.children(&s4.rating_key).await.unwrap();
    assert!(eps.iter().any(|e| e.rating_key == EPISODE_KEY));

    let all = c.show_episodes(SHOW_KEY).await.unwrap();
    println!("show_episodes: {} episodes", all.len());
    assert!(all.len() > 100);
    assert!(all.windows(2).all(
        |w| (w[0].season_index, w[0].episode_index) <= (w[1].season_index, w[1].episode_index)
    ));
    assert!(all
        .iter()
        .all(|e| e.show_rating_key.as_deref() == Some(SHOW_KEY)));

    let d = c.details(EPISODE_KEY).await.unwrap();
    println!(
        "details: {} part={:?} size={:?} container={:?} thumb={:?} guids={:?} file={:?} streams={}",
        d.item.display_name(),
        d.item.part_key,
        d.item.part_size,
        d.item.container,
        d.item.thumb,
        d.guids,
        d.remote_file_name,
        d.streams.len()
    );
    assert_eq!(d.item.kind, ItemKind::Episode);
    assert_eq!(d.item.show_rating_key.as_deref(), Some(SHOW_KEY));
    assert_eq!(
        (d.item.season_index, d.item.episode_index),
        (Some(4), Some(7))
    );
    assert!(d
        .item
        .part_key
        .as_deref()
        .unwrap()
        .starts_with("/library/parts/"));
    assert!(d.item.part_size.unwrap() > 1_000_000);
    assert!(d.guids.iter().any(|g| g.starts_with("imdb://")));
    assert!(d.remote_file_name.as_deref().unwrap().ends_with(".mkv"));
    assert!(!d.remote_file_name.as_deref().unwrap().contains('\\'));

    // Range request on the media part
    let part = d.item.part_key.clone().unwrap();
    let resp = c.get_stream(&part, Some(1000)).await.unwrap();
    let st = resp.status().as_u16();
    let cr = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let etag = resp.headers().get("etag").is_some();
    println!("range: status {st} content-range {cr:?} etag={etag}");
    assert_eq!(st, 206);
    assert_eq!(
        cr.unwrap(),
        format!(
            "bytes 1000-{}/{}",
            d.item.part_size.unwrap() - 1,
            d.item.part_size.unwrap()
        )
    );
    let mut resp = resp;
    let chunk = resp.chunk().await.unwrap().unwrap();
    assert!(!chunk.is_empty());
    drop(resp);
    let err = c
        .get_stream("/library/parts/1/1/doesnotexist.mkv", None)
        .await
        .unwrap_err();
    println!("missing part error: {err:#}");
    assert!(http_status(&err).is_some());

    // batched watch states (one bogus key falls back to per-item)
    let keys: Vec<String> = all.iter().take(60).map(|e| e.rating_key.clone()).collect();
    let ws = c.watch_states(&keys).await.unwrap();
    assert_eq!(ws.len(), 60);
    for (w, e) in ws.iter().zip(all.iter()) {
        assert_eq!(w.rating_key, e.rating_key);
        assert_eq!(w.view_count, e.view_count.unwrap_or(0));
    }
    let ws = c
        .watch_states(&[EPISODE_KEY.to_string(), "999999999".to_string()])
        .await
        .unwrap();
    assert_eq!(ws.len(), 1);

    let deck = c.on_deck().await.unwrap();
    println!(
        "on deck: {} items, first {:?}",
        deck.len(),
        deck.first().map(|e| (&e.show_title, &e.title))
    );

    let thumb = c.get_bytes(d.item.thumb.as_deref().unwrap()).await.unwrap();
    println!("thumb bytes: {}", thumb.len());
    assert!(thumb.len() > 1000);

    for name in [OWNED, SHARED] {
        let c = conn_by_name(&plex, name).await;
        let t = Instant::now();
        let wl = plex.watchlist(&c).await.unwrap();
        println!(
            "{name}: watchlist resolved {} items in {:?}: {:?}",
            wl.len(),
            t.elapsed(),
            wl.iter()
                .map(|e| format!("{} {} ({:?})", e.kind, e.title, e.year))
                .collect::<Vec<_>>()
        );
        // Cached: immediate and identical.
        let t = Instant::now();
        let again = plex.watchlist(&c).await.unwrap();
        println!("{name}: cached watchlist in {:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_millis(50));
        assert_eq!(
            again.iter().map(|e| &e.rating_key).collect::<Vec<_>>(),
            wl.iter().map(|e| &e.rating_key).collect::<Vec<_>>()
        );
        // Forced refresh reuses guid resolutions: one plex.tv + one metadata request.
        let t = Instant::now();
        let fresh = plex.watchlist_refresh(&c).await.unwrap();
        println!("{name}: refresh with cached guids in {:?}", t.elapsed());
        assert_eq!(fresh.len(), wl.len());
    }
}

#[tokio::test]
#[ignore]
async fn live_plex_subtitles() {
    let plex = signed_in().await;
    let c = conn_by_name(&plex, OWNED).await;
    let cands = c.search_subtitles(EPISODE_KEY, "en").await.unwrap();
    for x in &cands {
        println!(
            "cand {} {:?} {:?} score={:?} perfect={} hi={} {:?}",
            x.key, x.language_code, x.codec, x.score, x.perfect_match, x.hearing_impaired, x.title
        );
    }
    assert!(!cands.is_empty());
    let pick = cands
        .iter()
        .find(|x| !x.hearing_impaired && x.codec.as_deref() == Some("srt"))
        .unwrap_or(&cands[0]);
    let s = c.select_subtitle(EPISODE_KEY, pick).await.unwrap();
    println!(
        "selected -> stream {} key={:?} lang={:?} title={:?}",
        s.id, s.key, s.language_code, s.title
    );
    assert_eq!(s.stream_type, 3);
    let bytes = c.get_bytes(s.key.as_deref().unwrap()).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    println!(
        "subtitle: {} bytes, starts {:?}",
        bytes.len(),
        text.chars().take(60).collect::<String>()
    );
    assert!(text.contains("-->"));
}

/// Verifies progress/timeline/scrobble/unscrobble on one item and restores its state.
#[tokio::test]
#[ignore]
async fn live_plex_watch_roundtrip() {
    let plex = signed_in().await;
    let c = conn_by_name(&plex, OWNED).await;
    let key = EPISODE_KEY;
    let get = || async {
        c.watch_states(&[key.to_string()])
            .await
            .unwrap()
            .pop()
            .unwrap()
    };
    let orig = get().await;
    println!(
        "original: count={} offset={} last={:?}",
        orig.view_count, orig.view_offset_ms, orig.last_viewed_at
    );
    assert_eq!(
        orig.view_count, 0,
        "this test needs an unwatched item so it can restore it"
    );
    let dur = orig.duration_ms.unwrap();

    let result = async {
        c.set_progress(key, 61_000).await?;
        let s = get().await;
        println!("after set_progress: offset={}", s.view_offset_ms);
        anyhow::ensure!(
            (s.view_offset_ms - 61_000).abs() < 2000,
            "progress not applied"
        );

        c.timeline(key, PlayState::Playing, 120_000, dur).await?;
        c.timeline(key, PlayState::Stopped, 125_000, dur).await?;
        let s = get().await;
        println!("after timeline: offset={}", s.view_offset_ms);
        anyhow::ensure!(
            (s.view_offset_ms - 125_000).abs() < 2000,
            "timeline not applied"
        );

        c.scrobble(key).await?;
        let s = get().await;
        println!(
            "after scrobble: count={} offset={}",
            s.view_count, s.view_offset_ms
        );
        anyhow::ensure!(s.view_count == 1, "scrobble not applied");

        c.unscrobble(key).await?;
        let s = get().await;
        println!(
            "after unscrobble: count={} offset={}",
            s.view_count, s.view_offset_ms
        );
        anyhow::ensure!(s.view_count == 0, "unscrobble not applied");
        Ok(())
    }
    .await;

    // Restore: unwatched, original offset.
    let s = get().await;
    if s.view_count != 0 {
        c.unscrobble(key).await.unwrap();
    }
    if orig.view_offset_ms > 0 {
        c.set_progress(key, orig.view_offset_ms).await.unwrap();
    } else if get().await.view_offset_ms != 0 {
        // Clearing a resume point: unscrobble resets viewOffset.
        c.unscrobble(key).await.unwrap();
    }
    let fin = get().await;
    println!(
        "restored: count={} offset={}",
        fin.view_count, fin.view_offset_ms
    );
    assert_eq!(fin.view_count, orig.view_count);
    assert_eq!(fin.view_offset_ms, orig.view_offset_ms);
    result.unwrap();
}
