use super::*;

fn pc(key: &str, lang: &str, perfect: bool, hi: bool, forced: bool, score: i64) -> SubtitleCandidate {
    SubtitleCandidate {
        key: key.into(),
        language_code: Some(lang.into()),
        codec: Some("srt".into()),
        title: None,
        provider: Some("OpenSubtitles".into()),
        score: Some(score),
        perfect_match: perfect,
        hearing_impaired: hi,
        forced,
    }
}

fn found(id: i64, lang: &str, hash: bool, hi: bool, dl: i64) -> opensubtitles::Found {
    opensubtitles::Found {
        file_id: id,
        file_name: None,
        language: Some(lang.into()),
        release: None,
        download_count: dl,
        hearing_impaired: hi,
        foreign_parts_only: false,
        ai_translated: false,
        moviehash_match: hash,
        from_trusted: false,
        season: None,
        episode: None,
    }
}

fn r() -> ItemRef {
    ItemRef {
        server_id: "srv".into(),
        rating_key: "42".into(),
    }
}

fn sub(path: &Path, language: &str, source: &str, forced: bool) -> Subtitle {
    Subtitle {
        id: 0,
        server_id: "srv".into(),
        rating_key: "42".into(),
        language: Some(language.into()),
        codec: Some("srt".into()),
        source: source.into(),
        forced,
        hearing_impaired: false,
        title: None,
        local_path: path.to_string_lossy().into_owned(),
        created_at: 0,
    }
}

#[test]
fn plex_ranking() {
    let cands = vec![
        pc("a", "eng", false, false, false, 90),
        pc("b", "eng", true, true, false, 50),
        pc("c", "eng", true, false, false, 10),
        pc("d", "en", true, false, true, 100),   // forced: dropped
        pc("e", "nor", true, false, false, 100), // other language: dropped
        pc("f", "eng", false, false, false, 95),
        pc("g", "eng", false, true, false, 99),
    ];
    let keys: Vec<String> = rank_plex(cands, "eng").into_iter().map(|c| c.key).collect();
    assert_eq!(keys, vec!["c", "b", "f", "a", "g"]);
    // hearing impaired is used when it is the only option
    let only_hi = rank_plex(vec![pc("x", "eng", false, true, false, 1)], "en");
    assert_eq!(only_hi.len(), 1);
    // only forced -> nothing to pick automatically
    assert!(rank_plex(vec![pc("y", "eng", true, false, true, 1)], "eng").is_empty());
}

#[test]
fn os_ranking() {
    let mut ai = found(5, "en", true, false, 10_000);
    ai.ai_translated = true;
    let list = vec![
        found(1, "en", false, false, 500),
        found(2, "en", true, true, 10),
        found(3, "en", true, false, 1),
        found(4, "no", true, false, 1),
        ai,
    ];
    let ids: Vec<i64> = rank_os(list.clone(), "eng", true).into_iter().map(|f| f.file_id).collect();
    assert_eq!(ids, vec![3, 2, 1]);
    let ids: Vec<i64> = rank_os(list, "eng", false).into_iter().map(|f| f.file_id).collect();
    assert_eq!(ids, vec![3, 5, 2, 1]);
}

#[test]
fn merged_ranking() {
    let mut c = vec![
        candidate_from_os(found(1, "en", false, false, 1000)),
        candidate_from_plex(pc("p1", "eng", false, false, false, 80)),
        candidate_from_plex(pc("p2", "eng", true, false, false, 70)),
        candidate_from_os(found(2, "en", true, false, 5)),
        candidate_from_plex(pc("p3", "eng", true, false, true, 100)),
        candidate_from_plex(pc("p4", "eng", true, true, false, 100)),
    ];
    rank_candidates(&mut c, "eng");
    let ids: Vec<&str> = c.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["p2", "2", "p4", "p1", "1", "p3"]);
    assert_eq!(c[0].language.as_deref(), Some("eng"));
    assert_eq!(c[0].language_name.as_deref(), Some("English"));
    // JSON round trip (UI passes candidates back to fetch)
    let json = serde_json::to_string(&c[0]).unwrap();
    let back: Candidate = serde_json::from_str(&json).unwrap();
    assert_eq!(back.id, "p2");
    assert_eq!(back.source, CAND_PLEX);
}

#[test]
fn backoff_schedule() {
    assert_eq!(next_try(0, None, None), 0);
    assert_eq!(next_try(1, Some(1000), Some("timeout")), 1000 + 60_000);
    assert_eq!(next_try(3, Some(0), Some("timeout")), 4 * 60_000);
    assert_eq!(next_try(50, Some(0), None), 4 * 3_600_000);
    let e1 = no_results_message(1);
    assert_eq!(no_results_count(Some(&e1)), 1);
    assert_eq!(no_results_count(Some(&no_results_message(4))), 4);
    assert_eq!(no_results_count(Some("connection refused")), 0);
    assert_eq!(no_results_count(None), 0);
    assert_eq!(next_try(1, Some(0), Some(&e1)), 6 * 3_600_000);
    assert_eq!(next_try(2, Some(0), Some(&no_results_message(2))), 12 * 3_600_000);
    assert_eq!(next_try(9, Some(0), Some(&no_results_message(4))), 48 * 3_600_000);
}

fn want_state(db: &Db, l: &str) -> Option<(String, Option<String>)> {
    db.subtitle_wants_for(&r())
        .unwrap()
        .into_iter()
        .find(|w| w.0 == l)
        .map(|w| (w.1, w.2))
}

#[test]
fn record_transitions() {
    let db = Db::open_in_memory().unwrap();
    db.want_subtitle(&r(), "eng").unwrap();
    // network failure keeps it pending and doesn't count as "no results"
    record(&db, &r(), "eng", &[Outcome::Failed("timeout".into())], None).unwrap();
    assert_eq!(want_state(&db, "eng").unwrap().0, "pending");
    // unreachable only: untouched
    record(&db, &r(), "eng", &[Outcome::Unreachable("down".into())], Some("timeout")).unwrap();
    assert_eq!(want_state(&db, "eng").unwrap().1.as_deref(), Some("timeout"));
    // failure + no results from another provider => still a failure (retry)
    record(&db, &r(), "eng", &[Outcome::NoResults, Outcome::Failed("x".into())], None).unwrap();
    assert_eq!(want_state(&db, "eng").unwrap().1.as_deref(), Some("x"));
    // N times no results => not_found
    let mut prev = want_state(&db, "eng").unwrap().1;
    for i in 1..NOT_FOUND_LIMIT {
        record(
            &db,
            &r(),
            "eng",
            &[Outcome::Unreachable("down".into()), Outcome::NoResults],
            prev.as_deref(),
        )
        .unwrap();
        let (state, err) = want_state(&db, "eng").unwrap();
        assert_eq!(state, "pending");
        assert_eq!(no_results_count(err.as_deref()), i);
        prev = err;
    }
    record(&db, &r(), "eng", &[Outcome::NoResults], prev.as_deref()).unwrap();
    assert_eq!(want_state(&db, "eng").unwrap().0, "not_found");
    // saved => done
    db.want_subtitle(&r(), "nor").unwrap();
    assert!(record(&db, &r(), "nor", &[Outcome::NoResults, Outcome::Saved], None).unwrap());
    assert_eq!(want_state(&db, "nor").unwrap().0, "done");
}

#[test]
fn wants_follow_local_and_embedded() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    let prefs = lang::normalize_list(&["en".into(), "no".into(), "de".into()]);
    let meta = ItemMeta {
        embedded: vec![
            EmbeddedTrack {
                language: Some("ger".into()),
                language_name: None,
                codec: None,
                title: None,
                forced: false,
                hearing_impaired: false,
            },
            EmbeddedTrack {
                language: Some("nor".into()),
                language_name: None,
                codec: None,
                title: None,
                forced: true,
                hearing_impaired: false,
            },
        ],
        ..Default::default()
    };
    assert!(evaluate_wants(&db, &r(), &meta, &prefs, true).unwrap());
    let mut langs: Vec<String> = db.subtitle_wants_for(&r()).unwrap().into_iter().map(|w| w.0).collect();
    langs.sort();
    assert_eq!(langs, vec!["eng", "nor"]); // German is embedded; forced Norwegian doesn't count
                                           // a local English file appears -> want done
    let p = dir.path().join("v.en.srt");
    std::fs::write(&p, "x").unwrap();
    db.add_subtitle(&sub(&p, "eng", SOURCE_MANUAL, false)).unwrap();
    assert!(evaluate_wants(&db, &r(), &meta, &prefs, true).unwrap());
    assert_eq!(want_state(&db, "eng").unwrap().0, "done");
    // user deletes the file: done want is not resurrected automatically
    std::fs::remove_file(&p).unwrap();
    assert!(!evaluate_wants(&db, &r(), &meta, &prefs, true).unwrap());
    assert_eq!(want_state(&db, "eng").unwrap().0, "done");
    // auto disabled: nothing new
    let db2 = Db::open_in_memory().unwrap();
    assert!(!evaluate_wants(&db2, &r(), &meta, &prefs, false).unwrap());
    assert!(db2.subtitle_wants_for(&r()).unwrap().is_empty());
}

#[test]
fn path_choice_never_clobbers() {
    let dir = tempfile::tempdir().unwrap();
    let video = dir.path().join("Movie (2001).mkv");
    std::fs::write(&video, "v").unwrap();
    let p0 = choose_path(&video, &[], Some("eng"), false, false, "srt", SOURCE_OPENSUBTITLES, Some("rel"));
    assert_eq!(p0, dir.path().join("Movie (2001).en.srt"));
    std::fs::write(&p0, "x").unwrap();
    // unmanaged file in the way -> variant
    let p1 = choose_path(&video, &[], Some("eng"), false, false, "srt", SOURCE_OPENSUBTITLES, Some("rel"));
    assert_eq!(p1, dir.path().join("Movie (2001).2.en.srt"));
    // same source + title registered -> overwrite in place
    let mut s = sub(&p0, "eng", SOURCE_OPENSUBTITLES, false);
    s.title = Some("rel".into());
    let p2 = choose_path(
        &video,
        std::slice::from_ref(&s),
        Some("eng"),
        false,
        false,
        "srt",
        SOURCE_OPENSUBTITLES,
        Some("rel"),
    );
    assert_eq!(p2, p0);
    // different release -> variant
    let p3 = choose_path(&video, &[s], Some("eng"), false, false, "srt", SOURCE_OPENSUBTITLES, Some("other"));
    assert_eq!(p3, p1);
}

#[test]
fn misc_helpers() {
    assert_eq!(stream_id_from_key("/library/streams/12345"), Some(12345));
    assert_eq!(stream_id_from_key("/library/streams/x"), None);
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.no.srt");
    std::fs::write(&p, "x").unwrap();
    let subs = vec![sub(&p, "nor", SOURCE_MANUAL, false)];
    assert!(satisfied(&subs, None, "nob"));
    assert!(!satisfied(&subs, None, "eng"));
    let forced = vec![sub(&p, "nor", SOURCE_MANUAL, true)];
    assert!(!satisfied(&forced, None, "no"));
}

/// Live: owned server, Criminal Minds S04E07 (ratingKey 126433) has no English text subs.
/// Searches, selects and downloads English through the server, validates it is SRT.
/// Run: cargo test subs::tests::live_plex -- --ignored --nocapture
#[tokio::test]
#[ignore]
async fn live_plex_search_select_fetch() {
    let root = std::env::var_os("PLEX_OFFLINE_DEV_SECRETS")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("dev-secrets"));
    let token = std::fs::read_to_string(root.join("account_token.txt")).expect("dev-secrets/account_token.txt");
    let db = Db::open_in_memory().unwrap();
    db.set_account_token(Some(token.trim())).unwrap();
    let plex = crate::plex::Plex::new(db.clone(), db.client_id().unwrap()).unwrap();
    let servers = plex.refresh_servers().await.expect("refresh servers");
    let owned = servers.iter().find(|s| s.owned).expect("owned server");
    let conn = plex.connect(&owned.id).await.expect("connect");
    let rk = "126433";
    let details = conn.details(rk).await.expect("details");
    let subs: Vec<_> = details.streams.iter().filter(|s| s.stream_type == 3).collect();
    println!("existing subtitle streams: {}", subs.len());
    let cands = conn.search_subtitles(rk, &lang::search_code("eng")).await.expect("search");
    println!("candidates: {}", cands.len());
    let ranked = rank_plex(cands, "eng");
    assert!(!ranked.is_empty(), "no English candidates");
    let dir = tempfile::tempdir().unwrap();
    let mut ok = false;
    for c in ranked.into_iter().take(3) {
        println!(
            "selecting: {:?} perfect={} score={:?} hi={}",
            c.title, c.perfect_match, c.score, c.hearing_impaired
        );
        let stream = conn.select_subtitle(rk, &c).await.expect("select");
        let Some(key) = stream.key.clone() else { continue };
        let bytes = conn.get_bytes(&key).await.expect("get_bytes");
        match files::prepare(&bytes, Some("eng")) {
            Ok((text, format)) => {
                let p = files::build_path(
                    &dir.path().join("Criminal Minds - S04E07.mkv"),
                    Some("eng"),
                    false,
                    c.hearing_impaired,
                    format.ext(),
                    0,
                );
                files::write_atomic(&p, text.as_bytes()).unwrap();
                let back = std::fs::read_to_string(&p).unwrap();
                assert_eq!(files::detect_format(&back), Some(files::Format::Srt));
                println!("saved {} ({} bytes, {:?})", p.display(), back.len(), format);
                ok = true;
                break;
            }
            Err(e) => println!("candidate rejected: {e:#}"),
        }
    }
    assert!(ok, "no candidate produced a valid SRT");
}
