use super::*;

fn pc(
    key: &str,
    lang: &str,
    perfect: bool,
    hi: bool,
    forced: bool,
    score: i64,
) -> SubtitleCandidate {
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
        feature_name: None,
    }
}

fn ep_item(show: &str, s: i32, e: i32) -> Item {
    Item {
        server_id: "srv".into(),
        rating_key: "42".into(),
        kind: ItemKind::Episode,
        title: "Ep".into(),
        year: None,
        summary: None,
        duration_ms: Some(22 * 60_000),
        thumb: None,
        show_title: Some(show.into()),
        show_rating_key: None,
        season_index: Some(s),
        episode_index: Some(e),
        part_key: Some("/library/parts/99/123/file.mkv".into()),
        part_size: None,
        container: None,
        local_path: None,
        local_thumb: None,
        updated_at: 0,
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
        pc("d", "en", true, false, true, 100), // forced: dropped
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
    let ids: Vec<i64> = rank_os(list.clone(), "eng", true)
        .into_iter()
        .map(|f| f.file_id)
        .collect();
    assert_eq!(ids, vec![3, 2, 1]);
    let ids: Vec<i64> = rank_os(list, "eng", false)
        .into_iter()
        .map(|f| f.file_id)
        .collect();
    assert_eq!(ids, vec![3, 5, 2, 1]);
}

#[test]
fn merged_ranking() {
    let it = ep_item("Show", 1, 2);
    let mut c = vec![
        candidate_from_os(found(1, "en", false, false, 1000), &it),
        candidate_from_plex(pc("p1", "eng", false, false, false, 80), &it),
        candidate_from_plex(pc("p2", "eng", true, false, false, 70), &it),
        candidate_from_os(found(2, "en", true, false, 5), &it),
        candidate_from_plex(pc("p3", "eng", true, false, true, 100), &it),
        candidate_from_plex(pc("p4", "eng", true, true, false, 100), &it),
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
    // a mismatching release name sinks below everything else of the same language
    let mut bad = pc("bad", "eng", true, false, false, 999);
    bad.title = Some("Other.Show.S05E02".into());
    let mut good = pc("good", "eng", false, false, false, 1);
    good.title = Some("Show.S01E02.WEB".into());
    let mut c = vec![
        candidate_from_plex(bad, &it),
        candidate_from_plex(good, &it),
    ];
    assert_eq!(c[0].confidence, "mismatch");
    assert_eq!(c[1].confidence, "confirmed");
    rank_candidates(&mut c, "eng");
    assert_eq!(c[0].id, "good");
}

#[test]
fn uncertain_then_needs_manual() {
    let db = Db::open_in_memory().unwrap();
    db.want_subtitle(&r(), "nor").unwrap();
    let mut prev: Option<String> = None;
    for i in 1..NOT_FOUND_LIMIT {
        record(
            &db,
            &r(),
            "nor",
            &[Outcome::Uncertain, Outcome::NoResults],
            prev.as_deref(),
        )
        .unwrap();
        let (state, err) = want_state(&db, "nor").unwrap();
        assert_eq!(state, "pending");
        assert!(
            err.as_deref().unwrap().starts_with(UNCERTAIN_PREFIX),
            "{err:?}"
        );
        assert_eq!(no_results_count(err.as_deref()), i);
        // long backoff like "no results"
        assert!(next_try(i, Some(0), err.as_deref()) >= 6 * 3_600_000);
        prev = err;
    }
    record(&db, &r(), "nor", &[Outcome::Uncertain], prev.as_deref()).unwrap();
    let (state, err) = want_state(&db, "nor").unwrap();
    assert_eq!(state, "needs_manual");
    assert!(err.unwrap().contains("pick one manually"));
    // needs_manual is not picked up by the worker
    assert!(db.pending_subtitle_wants().unwrap().is_empty());
}

#[test]
fn part_ids() {
    assert_eq!(
        part_id_from_key("/library/parts/249392/1575855587/file.mkv"),
        Some(249392)
    );
    assert_eq!(part_id_from_key("/library/streams/1"), None);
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
    assert_eq!(
        next_try(2, Some(0), Some(&no_results_message(2))),
        12 * 3_600_000
    );
    assert_eq!(
        next_try(9, Some(0), Some(&no_results_message(4))),
        48 * 3_600_000
    );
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
    record(
        &db,
        &r(),
        "eng",
        &[Outcome::Unreachable("down".into())],
        Some("timeout"),
    )
    .unwrap();
    assert_eq!(
        want_state(&db, "eng").unwrap().1.as_deref(),
        Some("timeout")
    );
    // failure + no results from another provider => still a failure (retry)
    record(
        &db,
        &r(),
        "eng",
        &[Outcome::NoResults, Outcome::Failed("x".into())],
        None,
    )
    .unwrap();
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
    assert!(record(
        &db,
        &r(),
        "nor",
        &[Outcome::NoResults, Outcome::Saved],
        None
    )
    .unwrap());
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
    let mut langs: Vec<String> = db
        .subtitle_wants_for(&r())
        .unwrap()
        .into_iter()
        .map(|w| w.0)
        .collect();
    langs.sort();
    assert_eq!(langs, vec!["eng", "nor"]); // German is embedded; forced Norwegian doesn't count
                                           // a local English file appears -> want done
    let p = dir.path().join("v.en.srt");
    std::fs::write(&p, "x").unwrap();
    db.add_subtitle(&sub(&p, "eng", SOURCE_MANUAL, false))
        .unwrap();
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
    let p0 = choose_path(
        &video,
        &[],
        Some("eng"),
        false,
        false,
        "srt",
        SOURCE_OPENSUBTITLES,
        Some("rel"),
    );
    assert_eq!(p0, dir.path().join("Movie (2001).en.srt"));
    std::fs::write(&p0, "x").unwrap();
    // unmanaged file in the way -> variant
    let p1 = choose_path(
        &video,
        &[],
        Some("eng"),
        false,
        false,
        "srt",
        SOURCE_OPENSUBTITLES,
        Some("rel"),
    );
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
    let p3 = choose_path(
        &video,
        &[s],
        Some("eng"),
        false,
        false,
        "srt",
        SOURCE_OPENSUBTITLES,
        Some("other"),
    );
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

/// Live: owned server, Criminal Minds S04E07 (ratingKey 126433; no English text subs of its own).
/// Searches English through the server, checks the auto-pick rules accept a confirmed match,
/// selects + downloads it via `plex_select_fetch`, runs the content checks, and verifies the
/// item's subtitle selection on the server is exactly what it was before.
/// Run: cargo test subs::tests::live_plex -- --ignored --nocapture
/// (secrets dir override: PLEX_OFFLINE_DEV_SECRETS)
#[tokio::test]
#[ignore]
async fn live_plex_search_select_fetch() {
    let root = std::env::var_os("PLEX_OFFLINE_DEV_SECRETS")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("dev-secrets"));
    let token = std::fs::read_to_string(root.join("account_token.txt"))
        .expect("dev-secrets/account_token.txt");
    let data = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    db.set_account_token(Some(token.trim())).unwrap();
    let app =
        crate::app::App::new(db, crate::app::Paths::for_dir(data.path().to_path_buf())).unwrap();
    let servers = app.plex.refresh_servers().await.expect("refresh servers");
    let owned = servers
        .iter()
        .find(|s| s.owned && s.name == "vm-plex-win10")
        .expect("owned server vm-plex-win10");
    let conn = app.plex.connect(&owned.id).await.expect("connect");
    let rk = "126433";
    let d = conn.details(rk).await.expect("details");
    let selected = |d: &ItemDetails| {
        d.streams
            .iter()
            .find(|s| s.stream_type == 3 && s.selected)
            .map(|s| s.id)
    };
    let before = selected(&d);
    println!(
        "{}: selected subtitle stream before = {before:?}",
        d.item.display_name()
    );
    let cands = conn
        .search_subtitles(rk, &lang::search_code("eng"))
        .await
        .expect("search");
    println!("candidates: {}", cands.len());
    for c in &cands {
        println!(
            "  {:?} perfect={} -> {:?}",
            c.title,
            c.perfect_match,
            matching::assess(&d.item, &[c.title.as_deref().unwrap_or("")])
        );
    }
    let ok: Vec<_> = rank_plex(cands, "eng")
        .into_iter()
        .filter(|c| {
            matching::auto_acceptable(
                matching::assess(&d.item, &[c.title.as_deref().unwrap_or("")]),
                c.perfect_match,
            )
        })
        .collect();
    assert!(!ok.is_empty(), "no auto-acceptable English candidate");
    let c = &ok[0];
    println!("selecting: {:?}", c.title);
    let (stream, bytes) = app
        .subs
        .plex_select_fetch(&app, &conn, &d.item, &d, c)
        .await
        .expect("select+fetch");
    println!("stream {} ({} bytes)", stream.id, bytes.len());
    assert!(
        cleanups_load(&app.db).is_empty(),
        "cleanup record should be confirmed and removed"
    );
    let (text, format) = files::prepare(&bytes, Some("eng")).expect("valid subtitle");
    assert_eq!(format, files::Format::Srt);
    println!(
        "duration {:?}, last cue {:?}",
        d.item.duration_ms,
        matching::last_cue_end_ms(&text)
    );
    matching::check_duration(&text, d.item.duration_ms).expect("duration check");
    let p = files::build_path(
        &data.path().join("Criminal Minds - S04E07.mkv"),
        Some("eng"),
        false,
        c.hearing_impaired,
        format.ext(),
        0,
    );
    files::write_atomic(&p, text.as_bytes()).unwrap();
    assert_eq!(
        files::detect_format(&std::fs::read_to_string(&p).unwrap()),
        Some(files::Format::Srt)
    );
    let after = selected(&conn.details(rk).await.expect("details after"));
    println!("selected subtitle stream after = {after:?}");
    assert_eq!(after, before, "subtitle selection was not restored");
    let ids_after: Vec<i64> = conn
        .details(rk)
        .await
        .unwrap()
        .streams
        .iter()
        .filter(|s| s.stream_type == 3)
        .map(|s| s.id)
        .collect();
    let ids_before: Vec<i64> = d
        .streams
        .iter()
        .filter(|s| s.stream_type == 3)
        .map(|s| s.id)
        .collect();
    assert_eq!(ids_after, ids_before, "attached stream not removed");
    app.shutdown.cancel();
}

const PK: &str = "/library/parts/7/123/file.mkv";

fn cleanup_rec(prev: Option<i64>, before: &[i64]) -> Cleanup {
    Cleanup {
        id: "c1".into(),
        server_id: "srv".into(),
        rating_key: "42".into(),
        part_id: 7,
        part_key: Some(PK.into()),
        prev_selected: prev,
        before: before.to_vec(),
        language: Some("eng".into()),
        codec: Some("srt".into()),
        attached: None,
        created_at: 0,
        attempts: 0,
        last_try: None,
    }
}

fn sv(id: i64, selected: bool, external: bool, lang: &str) -> StreamView {
    StreamView {
        id,
        selected,
        external,
        language: Some(lang.into()),
        codec: Some("srt".into()),
    }
}

fn act(set: Option<Option<i64>>, delete: Vec<i64>) -> CleanupPlan {
    CleanupPlan::Act { set, delete }
}

#[test]
fn cleanup_planning() {
    let soon = 60_000; // 1 min after the PUT
                       // nothing selected before; our stream 9 attached + selected -> deselect + delete 9
    let rec = cleanup_rec(None, &[1]);
    let embedded = sv(1, false, false, "eng");
    assert_eq!(
        cleanup_plan(
            &rec,
            soon,
            Some(PK),
            &[embedded.clone(), sv(9, true, true, "eng")]
        ),
        act(Some(None), vec![9])
    );
    assert_eq!(
        cleanup_plan(&rec, soon, Some(PK), &[embedded.clone()]),
        CleanupPlan::Done
    );
    // embedded 1 was selected before: restore it
    let rec = cleanup_rec(Some(1), &[1, 2]);
    assert_eq!(
        cleanup_plan(
            &rec,
            soon,
            Some(PK),
            &[
                sv(1, false, false, "eng"),
                sv(2, false, true, "nor"),
                sv(9, true, true, "eng")
            ]
        ),
        act(Some(Some(1)), vec![9])
    );
    // PUT timed out but the stream showed up later, unselected: only delete it
    assert_eq!(
        cleanup_plan(
            &rec,
            soon,
            Some(PK),
            &[
                sv(1, true, false, "eng"),
                sv(2, false, true, "nor"),
                sv(10, false, true, "eng")
            ]
        ),
        act(None, vec![10])
    );
    // unidentified newer stream in another language / not external / older id: not ours
    let rec = cleanup_rec(None, &[5]);
    assert_eq!(
        cleanup_plan(
            &rec,
            soon,
            Some(PK),
            &[sv(5, false, true, "eng"), sv(9, false, true, "nor")]
        ),
        CleanupPlan::Done
    );
    assert_eq!(
        cleanup_plan(&rec, soon, Some(PK), &[sv(9, false, false, "eng")]),
        CleanupPlan::Done
    );
    assert_eq!(
        cleanup_plan(&rec, soon, Some(PK), &[sv(3, false, true, "eng")]),
        CleanupPlan::Done
    );
    let mut ass = sv(9, false, true, "eng");
    ass.codec = Some("ass".into());
    assert_eq!(
        cleanup_plan(&rec, soon, Some(PK), &[ass]),
        CleanupPlan::Done
    );
}

#[test]
fn cleanup_never_deletes_foreign_streams() {
    let days = 3 * 24 * 3_600_000;
    // Reviewer scenario: record pending for days, then an admin/Bazarr adds Movie.en.srt
    // (new id, same language). Unidentified + outside the window: never deleted.
    let rec = cleanup_rec(None, &[1]);
    assert_eq!(
        cleanup_plan(
            &rec,
            days,
            Some(PK),
            &[sv(1, false, false, "eng"), sv(20, false, true, "eng")]
        ),
        CleanupPlan::Done
    );
    // If such a matching stream is selected, only the selection is restored; it is not deleted.
    assert_eq!(
        cleanup_plan(
            &rec,
            days,
            Some(PK),
            &[sv(1, false, false, "eng"), sv(20, true, true, "eng")]
        ),
        act(Some(None), vec![])
    );
    // Identified: only that id, whatever else appears, at any age.
    let mut rec = cleanup_rec(None, &[1]);
    rec.attached = Some(9);
    assert_eq!(
        cleanup_plan(
            &rec,
            days,
            Some(PK),
            &[
                sv(9, true, true, "eng"),
                sv(20, false, true, "eng"),
                sv(21, false, true, "eng")
            ]
        ),
        act(Some(None), vec![9])
    );
    assert_eq!(
        cleanup_plan(&rec, days, Some(PK), &[sv(20, true, true, "eng")]),
        CleanupPlan::Done,
        "user's own selection untouched"
    );
    // File replaced in place (Sonarr/Tdarr): part key changes -> drop, touch nothing.
    let other = "/library/parts/8/999/file.mkv";
    assert!(matches!(
        cleanup_plan(&rec, 0, Some(other), &[sv(30, true, true, "eng")]),
        CleanupPlan::Drop(_)
    ));
    assert!(matches!(
        cleanup_plan(&rec, 0, None, &[]),
        CleanupPlan::Drop(_)
    ));
    // Old records without part_key: compare the part id.
    rec.part_key = None;
    assert!(matches!(
        cleanup_plan(&rec, 0, Some(other), &[]),
        CleanupPlan::Drop(_)
    ));
    assert_eq!(cleanup_plan(&rec, 0, Some(PK), &[]), CleanupPlan::Done);
    // Expiry
    let mut rec = cleanup_rec(None, &[1]);
    assert!(!cleanup_expired(&rec, 60_000));
    rec.attempts = CLEANUP_MAX_ATTEMPTS;
    assert!(cleanup_expired(&rec, 60_000));
    rec.attempts = 0;
    assert!(cleanup_expired(&rec, CLEANUP_MAX_AGE_MS + 1));
    // Records written by the previous version (no new fields) still load.
    let old: Cleanup = serde_json::from_str(
        r#"{"id":"x","server_id":"s","rating_key":"1","part_id":7,"prev_selected":null,"before":[1],"created_at":0,"attempts":0,"last_try":null}"#,
    )
    .unwrap();
    assert_eq!(old.attached, None);
}

#[tokio::test]
async fn inflight_cleanups_are_skipped_and_fetch_is_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    let app = offline_app(dir.path());
    let rec = cleanup_rec(None, &[1]);
    app.subs.cleanup_add(&app.db, rec.clone()).unwrap();
    {
        let _g = InflightGuard::new(&app.subs.inflight, &rec.id);
        app.subs.process_cleanups(&app).await;
        let left = cleanups_load(&app.db);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].attempts, 0, "in-flight record must not be touched");
    }
    assert!(app.subs.inflight.lock().unwrap().is_empty());
    // expired records are dropped by the worker
    app.subs.cleanup_remove(&app.db, &rec.id).unwrap();
    let mut old = cleanup_rec(None, &[1]);
    old.attempts = CLEANUP_MAX_ATTEMPTS;
    app.subs.cleanup_add(&app.db, old).unwrap();
    app.subs.process_cleanups(&app).await;
    assert!(cleanups_load(&app.db).is_empty());
    // fetch() refuses while the worker holds the item
    let mut item = ep_item("Show", 1, 2);
    let video = dir.path().join("v.mkv");
    std::fs::write(&video, "v").unwrap();
    item.local_path = Some(video.to_string_lossy().into_owned());
    app.db.upsert_item(&item).unwrap();
    let cand = candidate_from_plex(pc("k", "eng", true, false, false, 1), &item);
    let _busy = app.subs.try_busy(&r()).unwrap();
    let err = app.subs.fetch(&app, &r(), &cand).await.unwrap_err();
    assert!(format!("{err:#}").contains("being fetched"), "{err:#}");
    app.shutdown.cancel();
}

#[test]
fn cleanup_records_persist() {
    let db = Db::open_in_memory().unwrap();
    let svc = SubtitleService::new();
    assert!(cleanups_load(&db).is_empty());
    svc.cleanup_add(&db, cleanup_rec(None, &[1])).unwrap();
    let mut second = cleanup_rec(Some(1), &[1]);
    second.id = "c2".into();
    svc.cleanup_add(&db, second).unwrap();
    svc.cleanup_bump(&db, "c1").unwrap();
    let all = cleanups_load(&db);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].attempts, 1);
    assert!(all[0].last_try.is_some());
    svc.cleanup_remove(&db, "c1").unwrap();
    svc.cleanup_remove(&db, "c2").unwrap();
    assert!(cleanups_load(&db).is_empty());
    assert_eq!(db.kv_get(CLEANUPS_KEY).unwrap(), None);
}

fn stream(id: i64, lang: Option<&str>, external: bool) -> StreamInfo {
    StreamInfo {
        id,
        stream_type: 3,
        codec: Some("srt".into()),
        language_code: lang.map(String::from),
        display_title: None,
        title: None,
        forced: false,
        hearing_impaired: false,
        key: external.then(|| format!("/library/streams/{id}")),
        selected: false,
    }
}

#[test]
fn search_select_guard() {
    // embedded English doesn't block; external English (selected or not) does
    assert!(!blocks_search_select(
        &[stream(1, Some("eng"), false)],
        Some("en")
    ));
    assert!(blocks_search_select(
        &[stream(1, Some("eng"), false), stream(2, Some("eng"), true)],
        Some("en")
    ));
    assert!(!blocks_search_select(
        &[stream(2, Some("nor"), true)],
        Some("en")
    ));
    // unknown language external: be safe
    assert!(blocks_search_select(&[stream(2, None, true)], Some("en")));
}

#[test]
fn sidecar_failures_retry_with_backoff() {
    let mut meta = ItemMeta::default();
    assert!(!failed_sidecars_due(&meta, 0));
    record_sidecar_failure(&mut meta, 5, 1_000);
    assert_eq!(meta.failed_sidecars[&5], (1, 1_000));
    assert!(!failed_sidecars_due(&meta, 1_000 + 30_000));
    assert!(failed_sidecars_due(&meta, 1_000 + 60_000));
    record_sidecar_failure(&mut meta, 5, 100_000);
    assert!(!failed_sidecars_due(&meta, 100_000 + 60_000));
    assert!(failed_sidecars_due(&meta, 100_000 + 120_000));
    for _ in 0..SIDECAR_MAX_ATTEMPTS {
        record_sidecar_failure(&mut meta, 5, 0);
    }
    assert!(
        !failed_sidecars_due(&meta, i64::MAX / 2),
        "gives up after max attempts"
    );
    // old metadata JSON without the new field still loads
    let old: ItemMeta =
        serde_json::from_str(r#"{"scanned_at":1,"embedded":[],"guids":[],"sidecars":{}}"#).unwrap();
    assert!(old.failed_sidecars.is_empty());
}

#[test]
fn language_picker() {
    let l = languages();
    assert!(l.len() >= 40);
    assert_eq!(
        l[0],
        ("eng".to_string(), "en".to_string(), "English".to_string())
    );
    assert!(l.contains(&("nor".to_string(), "no".to_string(), "Norwegian".to_string())));
    // every listed form is accepted back
    for (c3, c1, name) in &l {
        assert_eq!(lang::canonical(c1).as_deref(), Some(c3.as_str()));
        assert_eq!(lang::canonical(name).as_deref(), Some(c3.as_str()));
    }
}

#[test]
fn ranking_by_confidence_then_score() {
    let it = ep_item("Show", 1, 2);
    let named = |key: &str, title: &str, perfect: bool, score: i64| {
        let mut c = pc(key, "eng", perfect, false, false, score);
        c.title = Some(title.into());
        candidate_from_plex(c, &it)
    };
    let mut c = vec![
        named("uncertain_perfect", "S01E02.WEB", true, 900),
        named("mismatch", "Other.S03E04", true, 999),
        named("confirmed_low", "Show.S01E02.HDTV", false, 10),
        named("confirmed_high", "Show.S01E02.WEB", false, 50),
        named("uncertain_low", "S01E02.x264", false, 5),
    ];
    rank_candidates(&mut c, "en");
    let ids: Vec<&str> = c.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "confirmed_high",
            "confirmed_low",
            "uncertain_perfect",
            "uncertain_low",
            "mismatch"
        ]
    );
    let labels: Vec<&str> = c.iter().map(|c| c.confidence.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "confirmed",
            "confirmed",
            "uncertain",
            "uncertain",
            "mismatch"
        ]
    );
}

/// App with an in-memory db and no servers (every connect fails fast).
fn offline_app(dir: &Path) -> Arc<App> {
    let db = Db::open_in_memory().unwrap();
    let mut s = db.settings().unwrap();
    s.subtitle_languages = vec!["en".into(), "Norwegian".into()];
    db.save_settings(&s).unwrap();
    crate::app::App::new(db, crate::app::Paths::for_dir(dir.to_path_buf())).unwrap()
}

#[tokio::test]
async fn wants_for_items_not_downloaded_yet() {
    let dir = tempfile::tempdir().unwrap();
    let app = offline_app(dir.path());
    // Browse page: item isn't even in the local library
    app.subs.want(&app, &r(), "English").unwrap();
    app.subs.want(&app, &r(), "nb-NO").unwrap();
    let mut down = HashSet::new();
    app.subs
        .process_item_wants(&app, &r(), &["eng".into(), "nor".into()], &mut down)
        .await
        .unwrap();
    let pending = app.db.pending_subtitle_wants().unwrap();
    assert_eq!(
        pending.len(),
        2,
        "wants must stay pending until the download completes"
    );
    assert!(pending.iter().all(|p| p.2 == 0), "no attempt counted");
    // known item but no file yet: same
    let mut item = ep_item("Show", 1, 2);
    item.local_path = Some(
        dir.path()
            .join("missing.mkv")
            .to_string_lossy()
            .into_owned(),
    );
    app.db.upsert_item(&item).unwrap();
    app.subs
        .process_item_wants(&app, &r(), &["eng".into()], &mut down)
        .await
        .unwrap();
    assert!(app
        .db
        .pending_subtitle_wants()
        .unwrap()
        .iter()
        .all(|p| p.2 == 0));

    let st = app.subs.status(&app, &r()).unwrap();
    assert!(!st.downloaded);
    assert_eq!(st.preferred, vec!["eng", "nor"]);
    assert_eq!(
        st.preferred_langs[1],
        LangInfo {
            language: "nor".into(),
            language_name: "Norwegian".into()
        }
    );
    assert_eq!(st.missing, vec!["eng", "nor"]);
    let mut wl: Vec<(String, String, String)> = st
        .wants
        .iter()
        .map(|w| (w.language.clone(), w.language_name.clone(), w.state.clone()))
        .collect();
    wl.sort();
    assert_eq!(
        wl,
        vec![
            ("eng".into(), "English".into(), "pending".into()),
            ("nor".into(), "Norwegian".into(), "pending".into())
        ]
    );
    // online status degrades gracefully when the server is unknown/unreachable
    let st = app.subs.status_online(&app, &r()).await.unwrap();
    assert!(st.online_error.is_some());
    assert!(!st.embedded_known);
    assert!(app.subs.want(&app, &r(), "").is_err());
    app.shutdown.cancel();
}
