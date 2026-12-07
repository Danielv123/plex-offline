//! Subtitle acquisition: sidecar streams from Plex, server-side search (Plex -> its
//! OpenSubtitles agent), OpenSubtitles.com fallback, all queued in `subtitle_wants` and retried
//! with backoff so it works on weak / intermittent connections, also for items downloaded long ago.
//!
//! Files are saved next to the video as `<video basename>.<lang>[.forced][.sdh].<ext>` so any
//! player picks them up, and registered in the `subtitles` table.
pub mod files;
pub mod hash;
pub mod lang;
pub mod matching;
pub mod opensubtitles;

use crate::app::App;
use crate::db::Db;
use crate::model::*;
use crate::plex::{ItemDetails, ServerConn, StreamInfo, SubtitleCandidate};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

pub const SOURCE_PLEX_EXTERNAL: &str = "plex_external";
pub const SOURCE_PLEX_SEARCH: &str = "plex_search";
pub const SOURCE_OPENSUBTITLES: &str = "opensubtitles";
pub const SOURCE_MANUAL: &str = "manual";

/// Candidate sources (see [`Candidate::source`]).
pub const CAND_PLEX: &str = "plex";
pub const CAND_PLEX_STREAM: &str = "plex_stream";
pub const CAND_OPENSUBTITLES: &str = "opensubtitles";

/// After this many searches where every provider answered "nothing", a want becomes not_found.
pub const NOT_FOUND_LIMIT: i64 = 5;
const NO_RESULTS_PREFIX: &str = "No subtitles found (";
const UNCERTAIN_PREFIX: &str = "Only uncertain matches found (";
const PASS_INTERVAL: Duration = Duration::from_secs(60);
const MAX_IMPORT_BYTES: u64 = 20 * 1024 * 1024;

// Per-request timeouts: short so a dead link fails fast; the want is retried later.
const T_CONNECT: u64 = 45;
const T_META: u64 = 30;
const T_SEARCH: u64 = 45;
const T_SELECT: u64 = 90;
const T_FETCH: u64 = 60;

#[derive(Default)]
pub struct SubtitleService {
    notify: Notify,
    busy: Mutex<HashSet<ItemRef>>,
    os: opensubtitles::Client,
}

// ---------------------------------------------------------------------------------------------
// Public types (serialized for the web UI)
// ---------------------------------------------------------------------------------------------

/// A subtitle track inside the video file (from Plex metadata: subtitle stream without `key`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EmbeddedTrack {
    pub language: Option<String>,
    pub language_name: Option<String>,
    pub codec: Option<String>,
    pub title: Option<String>,
    pub forced: bool,
    pub hearing_impaired: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalSubtitle {
    #[serde(flatten)]
    pub subtitle: Subtitle,
    pub language_name: Option<String>,
    /// False if the file has disappeared from disk.
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WantStatus {
    pub language: String,
    pub language_name: String,
    /// pending | done | not_found
    pub state: String,
    pub attempts: Option<i64>,
    pub last_try: Option<Millis>,
    /// Earliest time the worker retries a pending want.
    pub next_try: Option<Millis>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubtitleStatus {
    pub server_id: String,
    pub rating_key: String,
    /// Preferred languages from settings (canonical ISO 639-2 codes).
    pub preferred: Vec<String>,
    pub local: Vec<LocalSubtitle>,
    pub embedded: Vec<EmbeddedTrack>,
    /// False until the item's metadata has been fetched once (embedded tracks unknown).
    pub embedded_known: bool,
    pub wants: Vec<WantStatus>,
    /// Preferred languages with neither a local file nor a (non-forced) embedded track.
    pub missing: Vec<String>,
    /// True while a fetch for this item is in progress.
    pub busy: bool,
}

/// A subtitle that can be fetched with [`SubtitleService::fetch`]. Pass it back unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    /// "plex" (server search result), "plex_stream" (sidecar already on the server),
    /// "opensubtitles" (direct OpenSubtitles.com).
    pub source: String,
    /// Plex candidate key / Plex stream key / OpenSubtitles file_id.
    pub id: String,
    /// Canonical language (ISO 639-2) if known.
    pub language: Option<String>,
    pub language_name: Option<String>,
    /// Language as reported by the provider.
    #[serde(default)]
    pub raw_language: Option<String>,
    /// Release / display name.
    pub title: Option<String>,
    pub provider: Option<String>,
    pub codec: Option<String>,
    pub score: Option<i64>,
    /// Plex perfectMatch, or OpenSubtitles moviehash match (synced to this exact file).
    pub perfect_match: bool,
    pub hearing_impaired: bool,
    pub forced: bool,
    pub ai_translated: bool,
    pub downloads: Option<i64>,
    pub file_name: Option<String>,
    /// How well the release name fits this item: "confirmed" | "uncertain" | "mismatch".
    /// The worker only auto-picks confirmed ones (or uncertain + perfect_match).
    #[serde(default)]
    pub confidence: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResults {
    /// Best first.
    pub candidates: Vec<Candidate>,
    /// Per-provider problems ("Plex: server unreachable", ...); results may still be present.
    pub errors: Vec<String>,
}

/// Cached per-item metadata (kv table), so status/wants work offline.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ItemMeta {
    scanned_at: Millis,
    embedded: Vec<EmbeddedTrack>,
    guids: Vec<String>,
    /// Plex stream id -> local path, for sidecars already downloaded.
    sidecars: BTreeMap<i64, String>,
}

enum Outcome {
    Saved,
    NoResults,
    /// Only candidates we can't be sure about (or that failed the content check): leave the
    /// choice to the user.
    Uncertain,
    /// Provider/network failure: keep retrying with backoff.
    Failed(String),
    /// Provider not reachable at all: retry next pass without counting an attempt.
    Unreachable(String),
}

struct BusyGuard<'a> {
    set: &'a Mutex<HashSet<ItemRef>>,
    r: ItemRef,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.r);
    }
}

struct SaveSpec<'a> {
    language: Option<String>,
    forced: bool,
    hearing_impaired: bool,
    source: &'a str,
    title: Option<String>,
    /// Automatic pick: reject content whose length doesn't fit the item's duration.
    check_duration: bool,
}

// ---------------------------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------------------------

impl SubtitleService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawn the worker: scans all local items, then processes wants whenever woken
    /// (kick, connectivity regained) or every minute.
    pub fn start(app: Arc<App>) {
        tokio::spawn(async move {
            worker(app).await;
        });
    }

    /// Called by the downloader when a file finished. Non-blocking: fetches metadata,
    /// downloads sidecar subtitles and queues wants for missing preferred languages.
    pub fn on_downloaded(&self, app: &Arc<App>, r: &ItemRef) {
        let app = app.clone();
        let r = r.clone();
        tokio::spawn(async move {
            if let Err(e) = app.subs.scan_item(&app, &r, None).await {
                tracing::info!(
                    "subtitle scan for {}/{} deferred: {e:#}",
                    r.server_id,
                    r.rating_key
                );
            }
            app.subs.kick();
        });
    }

    /// Wake the worker.
    pub fn kick(&self) {
        self.notify.notify_one();
    }

    fn try_busy(&self, r: &ItemRef) -> Option<BusyGuard<'_>> {
        let mut set = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(r.clone()) {
            return None;
        }
        Some(BusyGuard {
            set: &self.busy,
            r: r.clone(),
        })
    }

    fn is_busy(&self, r: &ItemRef) -> bool {
        self.busy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(r)
    }

    /// For every local item: items never scanned get their metadata fetched (sidecars downloaded,
    /// embedded languages recorded); for all items, wants are created for missing preferred
    /// languages. Servers that can't be reached are skipped (retried on the next pass).
    /// Returns the number of items scanned over the network.
    pub async fn scan_all(&self, app: &Arc<App>) -> Result<usize> {
        let settings = app.settings();
        let prefs = lang::normalize_list(&settings.subtitle_languages);
        let items = app.db.local_items()?;
        let mut conns: HashMap<String, ServerConn> = HashMap::new();
        let mut down: HashSet<String> = HashSet::new();
        let mut scanned = 0;
        for item in items {
            if app.shutdown.is_cancelled() {
                break;
            }
            if video_path(&item).is_none() {
                continue;
            }
            let r = item.item_ref();
            match load_meta(&app.db, &r) {
                Some(meta) => {
                    if evaluate_wants(&app.db, &r, &meta, &prefs, settings.auto_subtitles)? {
                        app.emit(changed(&r));
                    }
                }
                None => {
                    if down.contains(&r.server_id) || self.is_busy(&r) {
                        continue;
                    }
                    let conn = match conns.get(&r.server_id) {
                        Some(c) => c.clone(),
                        None => match connect(app, &r.server_id).await {
                            Ok(c) => {
                                conns.insert(r.server_id.clone(), c.clone());
                                c
                            }
                            Err(e) => {
                                tracing::debug!(
                                    "subtitle scan: server {} unreachable: {e:#}",
                                    r.server_id
                                );
                                down.insert(r.server_id.clone());
                                continue;
                            }
                        },
                    };
                    match self.scan_item(app, &r, Some(conn)).await {
                        Ok(()) => scanned += 1,
                        Err(e) => tracing::info!(
                            "subtitle scan {}/{} failed: {e:#}",
                            r.server_id,
                            r.rating_key
                        ),
                    }
                }
            }
        }
        Ok(scanned)
    }

    /// Fetch metadata for one local item, download its sidecar subtitles (preferred languages,
    /// unknown language, and forced ones), cache embedded tracks and create wants.
    async fn scan_item(&self, app: &Arc<App>, r: &ItemRef, conn: Option<ServerConn>) -> Result<()> {
        let Some(_guard) = self.try_busy(r) else {
            return Ok(());
        };
        let item = app.db.item(r)?.ok_or_else(|| anyhow!("unknown item"))?;
        if video_path(&item).is_none() {
            return Ok(());
        }
        let settings = app.settings();
        let prefs = lang::normalize_list(&settings.subtitle_languages);
        let conn = match conn {
            Some(c) => c,
            None => connect(app, &r.server_id).await?,
        };
        let details = timed(app, T_META, "metadata", conn.details(&r.rating_key)).await?;
        let mut meta = load_meta(&app.db, r).unwrap_or_default();
        apply_details(&mut meta, &details);
        let mut any = false;
        for s in details
            .streams
            .iter()
            .filter(|s| s.stream_type == 3 && s.key.is_some())
        {
            let language = s.language_code.as_deref().and_then(lang::canonical);
            let wanted = match &language {
                Some(l) => prefs.contains(l),
                None => true,
            };
            if !wanted || !files::is_text_codec(s.codec.as_deref()) || sidecar_present(&meta, s.id)
            {
                continue;
            }
            match self
                .fetch_stream(app, &conn, &item, s, SOURCE_PLEX_EXTERNAL)
                .await
            {
                Ok(sub) => {
                    meta.sidecars.insert(s.id, sub.local_path);
                    any = true;
                }
                Err(e) => tracing::warn!(
                    "sidecar subtitle {} for {}: {e:#}",
                    s.id,
                    item.display_name()
                ),
            }
        }
        save_meta(&app.db, r, &meta)?;
        if evaluate_wants(&app.db, r, &meta, &prefs, settings.auto_subtitles)? || any {
            app.emit(changed(r));
        }
        Ok(())
    }

    // ----- UI API -----

    /// Everything the UI needs to show subtitle state for an item (works offline).
    pub fn status(&self, app: &Arc<App>, r: &ItemRef) -> Result<SubtitleStatus> {
        let prefs = lang::normalize_list(&app.settings().subtitle_languages);
        let subs = app.db.subtitles(r)?;
        let meta = load_meta(&app.db, r);
        let pending: HashMap<String, (i64, Option<Millis>)> = app
            .db
            .pending_subtitle_wants()?
            .into_iter()
            .filter(|(wr, ..)| wr == r)
            .map(|(_, l, a, t)| (l, (a, t)))
            .collect();
        let wants = app
            .db
            .subtitle_wants_for(r)?
            .into_iter()
            .map(|(language, state, last_error)| {
                let (attempts, last_try) = match pending.get(&language) {
                    Some((a, t)) => (Some(*a), *t),
                    None => (None, None),
                };
                let next_try = if state == "pending" {
                    Some(next_try(
                        attempts.unwrap_or(0),
                        last_try,
                        last_error.as_deref(),
                    ))
                } else {
                    None
                };
                WantStatus {
                    language_name: lang::display_name(&language),
                    language,
                    state,
                    attempts,
                    last_try,
                    next_try,
                    last_error,
                }
            })
            .collect();
        let embedded = meta
            .as_ref()
            .map(|m| m.embedded.clone())
            .unwrap_or_default();
        let missing = prefs
            .iter()
            .filter(|l| !satisfied(&subs, meta.as_ref(), l))
            .cloned()
            .collect();
        let local = subs
            .into_iter()
            .map(|s| LocalSubtitle {
                language_name: s.language.as_deref().map(lang::display_name),
                exists: Path::new(&s.local_path).is_file(),
                subtitle: s,
            })
            .collect();
        Ok(SubtitleStatus {
            server_id: r.server_id.clone(),
            rating_key: r.rating_key.clone(),
            preferred: prefs,
            local,
            embedded,
            embedded_known: meta.is_some(),
            wants,
            missing,
            busy: self.is_busy(r),
        })
    }

    /// Manual search in one language: Plex sidecars already on the server, Plex server-side
    /// search and OpenSubtitles.com (if an API key is configured), merged best-first.
    pub async fn search(
        &self,
        app: &Arc<App>,
        r: &ItemRef,
        language: &str,
    ) -> Result<SearchResults> {
        let code =
            lang::canonical(language).ok_or_else(|| anyhow!("unknown language {language:?}"))?;
        let item = app.db.item(r)?.ok_or_else(|| anyhow!("unknown item"))?;
        let settings = app.settings();
        let plex = async {
            let conn = connect(app, &r.server_id).await?;
            let mut out = Vec::new();
            if let Ok(d) = timed(app, T_META, "metadata", conn.details(&r.rating_key)).await {
                let mut meta = load_meta(&app.db, r).unwrap_or_default();
                apply_details(&mut meta, &d);
                let _ = save_meta(&app.db, r, &meta);
                out.extend(
                    d.streams
                        .iter()
                        .filter(|s| s.stream_type == 3 && s.key.is_some())
                        .filter(|s| {
                            s.language_code
                                .as_deref()
                                .is_some_and(|l| lang::same(l, &code))
                        })
                        .map(candidate_from_stream),
                );
            }
            let found = timed(
                app,
                T_SEARCH,
                "Plex subtitle search",
                conn.search_subtitles(&r.rating_key, &lang::search_code(&code)),
            )
            .await?;
            out.extend(found.into_iter().map(|c| candidate_from_plex(c, &item)));
            anyhow::Ok(out)
        };
        let os = async {
            match os_creds(&settings) {
                Some(creds) => {
                    let meta = load_meta(&app.db, r).unwrap_or_default();
                    let found = self.os_search(app, &creds, &item, &meta, &code).await?;
                    anyhow::Ok(
                        found
                            .into_iter()
                            .map(|f| candidate_from_os(f, &item))
                            .collect::<Vec<_>>(),
                    )
                }
                None => Ok(Vec::new()),
            }
        };
        let (p, o) = tokio::join!(plex, os);
        let mut candidates = Vec::new();
        let mut errors = Vec::new();
        match p {
            Ok(c) => candidates.extend(c),
            Err(e) => errors.push(format!("Plex: {e:#}")),
        }
        match o {
            Ok(c) => candidates.extend(c),
            Err(e) => errors.push(format!("OpenSubtitles: {e:#}")),
        }
        if errors.len() == 2 && candidates.is_empty() {
            bail!("{}", errors.join("; "));
        }
        rank_candidates(&mut candidates, &code);
        Ok(SearchResults { candidates, errors })
    }

    /// Download a candidate returned by [`search`](Self::search) and save it next to the video.
    pub async fn fetch(&self, app: &Arc<App>, r: &ItemRef, cand: &Candidate) -> Result<Subtitle> {
        let item = app.db.item(r)?.ok_or_else(|| anyhow!("unknown item"))?;
        video_path(&item).ok_or_else(|| anyhow!("item is not downloaded"))?;
        let language = cand
            .language
            .clone()
            .or_else(|| cand.raw_language.as_deref().and_then(lang::canonical));
        let sub = match cand.source.as_str() {
            CAND_PLEX | CAND_PLEX_STREAM => {
                let conn = connect(app, &r.server_id).await?;
                if cand.source == CAND_PLEX {
                    let sc = SubtitleCandidate {
                        key: cand.id.clone(),
                        language_code: cand
                            .raw_language
                            .clone()
                            .or_else(|| language.as_deref().map(lang::search_code)),
                        codec: cand.codec.clone(),
                        title: cand.title.clone(),
                        provider: cand.provider.clone(),
                        score: cand.score,
                        perfect_match: cand.perfect_match,
                        hearing_impaired: cand.hearing_impaired,
                        forced: cand.forced,
                    };
                    let d = timed(app, T_META, "metadata", conn.details(&r.rating_key)).await?;
                    let (stream, bytes, new) =
                        self.plex_select_fetch(app, &conn, &item, &d, &sc).await?;
                    let sub = match self
                        .save(
                            app,
                            &item,
                            &bytes,
                            spec_from_candidate(cand, language.clone(), SOURCE_PLEX_SEARCH),
                        )
                        .await
                    {
                        Ok(s) => s,
                        Err(e) => {
                            if new {
                                discard_stream(app, &conn, stream.id).await;
                            }
                            return Err(e);
                        }
                    };
                    let mut meta = load_meta(&app.db, r).unwrap_or_default();
                    meta.sidecars.insert(stream.id, sub.local_path.clone());
                    save_meta(&app.db, r, &meta)?;
                    sub
                } else {
                    let key = cand.id.clone();
                    let bytes =
                        timed(app, T_FETCH, "subtitle download", conn.get_bytes(&key)).await?;
                    let sub = self
                        .save(
                            app,
                            &item,
                            &bytes,
                            spec_from_candidate(cand, language.clone(), SOURCE_PLEX_EXTERNAL),
                        )
                        .await?;
                    let mut meta = load_meta(&app.db, r).unwrap_or_default();
                    if let Some(id) = stream_id_from_key(&key) {
                        meta.sidecars.insert(id, sub.local_path.clone());
                    }
                    save_meta(&app.db, r, &meta)?;
                    sub
                }
            }
            CAND_OPENSUBTITLES => {
                let creds = os_creds(&app.settings())
                    .ok_or_else(|| anyhow!("no OpenSubtitles API key configured"))?;
                let file_id: i64 = cand.id.parse().context("bad OpenSubtitles file id")?;
                let bytes = timed(
                    app,
                    T_FETCH,
                    "OpenSubtitles download",
                    self.os.download(&creds, file_id),
                )
                .await?;
                self.save(
                    app,
                    &item,
                    &bytes,
                    spec_from_candidate(cand, language.clone(), SOURCE_OPENSUBTITLES),
                )
                .await?
            }
            other => bail!("unknown candidate source {other:?}"),
        };
        if let Some(l) = &sub.language {
            mark_want_done(&app.db, r, l)?;
        }
        app.emit(changed(r));
        Ok(sub)
    }

    /// Queue (or re-queue) a wanted language for an item; the worker fetches it when possible.
    pub fn want(&self, app: &Arc<App>, r: &ItemRef, language: &str) -> Result<()> {
        let code =
            lang::canonical(language).ok_or_else(|| anyhow!("unknown language {language:?}"))?;
        app.db.reset_subtitle_want(r, &code)?;
        app.emit(changed(r));
        self.kick();
        Ok(())
    }

    /// Retry every unfinished want of an item now (also re-scans metadata if never fetched).
    pub fn retry(&self, app: &Arc<App>, r: &ItemRef) -> Result<()> {
        for (l, state, _) in app.db.subtitle_wants_for(r)? {
            if state != "done" {
                app.db.reset_subtitle_want(r, &l)?;
            }
        }
        if load_meta(&app.db, r).is_none() {
            self.on_downloaded(app, r);
        }
        app.emit(changed(r));
        self.kick();
        Ok(())
    }

    /// Retry all unfinished wants (pending and not_found) of all local items. Returns how many.
    pub fn retry_all(&self, app: &Arc<App>) -> Result<usize> {
        let mut n = 0;
        for item in app.db.local_items()? {
            let r = item.item_ref();
            let mut any = false;
            for (l, state, _) in app.db.subtitle_wants_for(&r)? {
                if state != "done" {
                    app.db.reset_subtitle_want(&r, &l)?;
                    n += 1;
                    any = true;
                }
            }
            if any {
                app.emit(changed(&r));
            }
        }
        self.kick();
        Ok(n)
    }

    /// Import a user-provided subtitle file (copied next to the video). Language is taken from
    /// `language`, else guessed from the file name (`foo.en.srt`).
    pub async fn import_file(
        &self,
        app: &Arc<App>,
        r: &ItemRef,
        path: &Path,
        language: Option<&str>,
    ) -> Result<Subtitle> {
        let item = app.db.item(r)?.ok_or_else(|| anyhow!("unknown item"))?;
        video_path(&item).ok_or_else(|| anyhow!("item is not downloaded"))?;
        let p = path.to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            let len = std::fs::metadata(&p)
                .with_context(|| format!("open {}", p.display()))?
                .len();
            if len > MAX_IMPORT_BYTES {
                bail!("file too large for a subtitle ({len} bytes)");
            }
            Ok(std::fs::read(&p)?)
        })
        .await??;
        let tags = files::parse_name_tags(
            &path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        let language = match language {
            Some(l) => Some(lang::canonical(l).ok_or_else(|| anyhow!("unknown language {l:?}"))?),
            None => tags.language,
        };
        let spec = SaveSpec {
            language,
            forced: tags.forced,
            hearing_impaired: tags.sdh,
            source: SOURCE_MANUAL,
            title: path.file_name().map(|s| s.to_string_lossy().into_owned()),
            check_duration: false,
        };
        let sub = self.save(app, &item, &bytes, spec).await?;
        if let Some(l) = &sub.language {
            mark_want_done(&app.db, r, l)?;
        }
        app.emit(changed(r));
        Ok(sub)
    }

    /// Delete a local subtitle (file + record). Does not queue a new search; use `want`.
    pub async fn delete(&self, app: &Arc<App>, id: i64) -> Result<()> {
        let Some(sub) = app.db.delete_subtitle(id)? else {
            bail!("no such subtitle")
        };
        let path = PathBuf::from(&sub.local_path);
        tokio::task::spawn_blocking(move || match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        })
        .await??;
        let r = ItemRef {
            server_id: sub.server_id,
            rating_key: sub.rating_key,
        };
        let mut meta = load_meta(&app.db, &r);
        if let Some(m) = meta.as_mut() {
            m.sidecars.retain(|_, p| *p != sub.local_path);
            save_meta(&app.db, &r, m)?;
        }
        app.emit(changed(&r));
        Ok(())
    }

    // ----- internals -----

    async fn fetch_stream(
        &self,
        app: &Arc<App>,
        conn: &ServerConn,
        item: &Item,
        s: &StreamInfo,
        source: &str,
    ) -> Result<Subtitle> {
        let key = s
            .key
            .as_deref()
            .ok_or_else(|| anyhow!("stream has no key"))?;
        let bytes = timed(app, T_FETCH, "subtitle download", conn.get_bytes(key)).await?;
        let spec = SaveSpec {
            language: s.language_code.as_deref().and_then(lang::canonical),
            forced: s.forced,
            hearing_impaired: s.hearing_impaired,
            source,
            title: s.display_title.clone().or_else(|| s.title.clone()),
            check_duration: false,
        };
        self.save(app, item, &bytes, spec).await
    }

    /// Validate, decode, normalise and atomically write next to the video; register in db.
    async fn save(
        &self,
        app: &Arc<App>,
        item: &Item,
        bytes: &[u8],
        spec: SaveSpec<'_>,
    ) -> Result<Subtitle> {
        let video = video_path(item).ok_or_else(|| anyhow!("item is not downloaded"))?;
        let r = item.item_ref();
        let existing = app.db.subtitles(&r)?;
        let bytes = bytes.to_vec();
        let lang_c = spec.language.clone();
        let (forced, hi) = (spec.forced, spec.hearing_impaired);
        let source = spec.source.to_string();
        let title = spec.title.clone();
        let duration = if spec.check_duration {
            item.duration_ms
        } else {
            None
        };
        let (path, format) =
            tokio::task::spawn_blocking(move || -> Result<(PathBuf, files::Format)> {
                let (text, format) = files::prepare(&bytes, lang_c.as_deref())?;
                if duration.is_some() {
                    matching::check_duration(&text, duration)
                        .map_err(|e| anyhow!("content doesn't fit this video: {e}"))?;
                }
                let path = choose_path(
                    &video,
                    &existing,
                    lang_c.as_deref(),
                    forced,
                    hi,
                    format.ext(),
                    &source,
                    title.as_deref(),
                );
                files::write_atomic(&path, text.as_bytes())?;
                Ok((path, format))
            })
            .await??;
        let mut sub = Subtitle {
            id: 0,
            server_id: r.server_id.clone(),
            rating_key: r.rating_key.clone(),
            language: spec.language,
            codec: Some(format.ext().to_string()),
            source: spec.source.to_string(),
            forced,
            hearing_impaired: hi,
            title: spec.title,
            local_path: path.to_string_lossy().into_owned(),
            created_at: now_ms(),
        };
        sub.id = app.db.add_subtitle(&sub)?;
        tracing::info!("saved subtitle {} ({})", sub.local_path, sub.source);
        Ok(sub)
    }

    /// Process due pending wants, grouped per item (one metadata request per item).
    async fn process_wants(&self, app: &Arc<App>) -> Result<()> {
        let now = now_ms();
        let mut groups: Vec<(ItemRef, Vec<String>)> = Vec::new();
        for (r, l, attempts, last_try) in app.db.pending_subtitle_wants()? {
            let last_error = app
                .db
                .subtitle_wants_for(&r)?
                .into_iter()
                .find(|w| w.0 == l)
                .and_then(|w| w.2);
            if next_try(attempts, last_try, last_error.as_deref()) > now {
                continue;
            }
            match groups.iter_mut().find(|g| g.0 == r) {
                Some(g) => g.1.push(l),
                None => groups.push((r, vec![l])),
            }
        }
        let mut down: HashSet<String> = HashSet::new();
        for (r, langs) in groups {
            if app.shutdown.is_cancelled() {
                break;
            }
            let Some(_guard) = self.try_busy(&r) else {
                continue;
            };
            if let Err(e) = self.process_item_wants(app, &r, &langs, &mut down).await {
                tracing::warn!("subtitle wants for {}/{}: {e:#}", r.server_id, r.rating_key);
            }
        }
        Ok(())
    }

    async fn process_item_wants(
        &self,
        app: &Arc<App>,
        r: &ItemRef,
        langs: &[String],
        down: &mut HashSet<String>,
    ) -> Result<()> {
        let Some(item) = app.db.item(r)? else {
            for l in langs {
                app.db
                    .update_subtitle_want(r, l, "not_found", Some("item no longer known"))?;
            }
            return Ok(());
        };
        if video_path(&item).is_none() {
            return Ok(()); // not downloaded (anymore); nothing to attach to
        }
        let creds = os_creds(&app.settings());
        let mut meta = load_meta(&app.db, r).unwrap_or_default();
        let mut plex_err: Option<String> = None;
        let mut conn = None;
        if down.contains(&r.server_id) {
            plex_err = Some("Plex server unreachable".into());
        } else {
            match connect(app, &r.server_id).await {
                Ok(c) => conn = Some(c),
                Err(e) => {
                    down.insert(r.server_id.clone());
                    plex_err = Some(format!("Plex server unreachable: {e:#}"));
                }
            }
        }
        let mut details = None;
        if let Some(c) = &conn {
            match timed(app, T_META, "metadata", c.details(&r.rating_key)).await {
                Ok(d) => {
                    apply_details(&mut meta, &d);
                    save_meta(&app.db, r, &meta)?;
                    details = Some(d);
                }
                Err(e) => plex_err = Some(format!("Plex metadata: {e:#}")),
            }
        }
        for l in langs {
            if app.shutdown.is_cancelled() {
                break;
            }
            let subs = app.db.subtitles(r)?;
            if satisfied(&subs, Some(&meta), l) {
                app.db.update_subtitle_want(r, l, "done", None)?;
                continue;
            }
            let mut outcomes = Vec::new();
            match (&conn, &details) {
                (Some(c), Some(d)) => {
                    outcomes.push(self.plex_acquire(app, c, &item, d, &mut meta, l).await)
                }
                (Some(_), None) => {
                    outcomes.push(Outcome::Failed(plex_err.clone().unwrap_or_default()))
                }
                _ => outcomes.push(Outcome::Unreachable(plex_err.clone().unwrap_or_default())),
            }
            if !matches!(outcomes[0], Outcome::Saved) {
                if let Some(creds) = &creds {
                    outcomes.push(self.os_acquire(app, creds, &item, &meta, l).await);
                }
            }
            let prev = app
                .db
                .subtitle_wants_for(r)?
                .into_iter()
                .find(|w| &w.0 == l)
                .and_then(|w| w.2);
            record(&app.db, r, l, &outcomes, prev.as_deref())?;
        }
        save_meta(&app.db, r, &meta)?;
        // Files and/or want state/error text changed.
        app.emit(changed(r));
        Ok(())
    }

    /// Plex: sidecar already on the server in this language, else server-side search + select.
    async fn plex_acquire(
        &self,
        app: &Arc<App>,
        conn: &ServerConn,
        item: &Item,
        d: &ItemDetails,
        meta: &mut ItemMeta,
        l: &str,
    ) -> Outcome {
        for s in d.streams.iter().filter(|s| {
            s.stream_type == 3
                && s.key.is_some()
                && !s.forced
                && s.language_code.as_deref().is_some_and(|c| lang::same(c, l))
                && files::is_text_codec(s.codec.as_deref())
                && !sidecar_present(meta, s.id)
        }) {
            match self
                .fetch_stream(app, conn, item, s, SOURCE_PLEX_EXTERNAL)
                .await
            {
                Ok(sub) => {
                    meta.sidecars.insert(s.id, sub.local_path);
                    return Outcome::Saved;
                }
                Err(e) => tracing::warn!("sidecar {} for {}: {e:#}", s.id, item.display_name()),
            }
        }
        let rk = &item.rating_key;
        let cands = match timed(
            app,
            T_SEARCH,
            "Plex subtitle search",
            conn.search_subtitles(rk, &lang::search_code(l)),
        )
        .await
        {
            Ok(c) => c,
            Err(e) => return Outcome::Failed(format!("Plex search: {e:#}")),
        };
        let ranked = rank_plex(cands, l);
        if ranked.is_empty() {
            return Outcome::NoResults;
        }
        let mut item = item.clone();
        if item.duration_ms.is_none() {
            item.duration_ms = d.item.duration_ms;
        }
        // Conservative: only candidates whose name confirms this item (or perfect matches the
        // name doesn't contradict). Everything else is left for a manual choice.
        let (ok, rest): (Vec<_>, Vec<_>) = ranked.into_iter().partition(|c| {
            let m = matching::assess(&item, &[c.title.as_deref().unwrap_or("")]);
            matching::auto_acceptable(m, c.perfect_match)
        });
        let any_uncertain = rest.iter().any(|c| {
            matching::assess(&item, &[c.title.as_deref().unwrap_or("")])
                != matching::NameMatch::Contradicted
        });
        if ok.is_empty() {
            return if any_uncertain {
                Outcome::Uncertain
            } else {
                Outcome::NoResults
            };
        }
        for c in ok.into_iter().take(3) {
            let (stream, bytes, new) = match self.plex_select_fetch(app, conn, &item, d, &c).await {
                Ok(x) => x,
                Err(e) => return Outcome::Failed(format!("Plex: {e:#}")),
            };
            let spec = SaveSpec {
                language: Some(l.to_string()),
                forced: false,
                hearing_impaired: c.hearing_impaired || stream.hearing_impaired,
                source: SOURCE_PLEX_SEARCH,
                title: c.title.clone().or_else(|| c.provider.clone()),
                check_duration: true,
            };
            match self.save(app, &item, &bytes, spec).await {
                Ok(sub) => {
                    meta.sidecars.insert(stream.id, sub.local_path);
                    return Outcome::Saved;
                }
                Err(e) => {
                    tracing::warn!(
                        "Plex subtitle candidate {:?} rejected for {}: {e:#}",
                        c.title,
                        item.display_name()
                    );
                    if new {
                        discard_stream(app, conn, stream.id).await;
                    }
                }
            }
        }
        Outcome::Uncertain
    }

    /// Select a server-side search result (the server downloads and attaches it as a sidecar),
    /// download it, and restore the part's previous subtitle selection so the user's Plex
    /// clients are unaffected. Returns (stream, bytes, attached_by_us). A newly attached stream
    /// is removed again if anything fails before the bytes are in hand.
    async fn plex_select_fetch(
        &self,
        app: &Arc<App>,
        conn: &ServerConn,
        item: &Item,
        d: &ItemDetails,
        c: &SubtitleCandidate,
    ) -> Result<(StreamInfo, Vec<u8>, bool)> {
        let rk = &item.rating_key;
        let prev = d.streams.iter().find(|s| s.stream_type == 3 && s.selected);
        let prev_selected = prev.map(|s| s.id);
        // PMS keeps one search-attached sidecar per language and drops it when another is
        // selected: never replace a selected external subtitle of the same language.
        if let Some(p) = prev.filter(|p| p.key.is_some()) {
            let same = match (p.language_code.as_deref(), c.language_code.as_deref()) {
                (Some(a), Some(b)) => lang::same(a, b),
                _ => true,
            };
            if same {
                bail!("the server already has an external subtitle selected in this language; not replacing it");
            }
        }
        let before: HashSet<i64> = d.streams.iter().map(|s| s.id).collect();
        let part_id = d
            .item
            .part_key
            .as_deref()
            .or(item.part_key.as_deref())
            .and_then(part_id_from_key);
        let result = async {
            let stream = timed(
                app,
                T_SELECT,
                "select subtitle",
                conn.select_subtitle(rk, c),
            )
            .await?;
            let new = !before.contains(&stream.id);
            let fetched = match stream.key.clone() {
                Some(key) => timed(app, T_FETCH, "subtitle download", conn.get_bytes(&key)).await,
                None => Err(anyhow!("server did not return a downloadable stream")),
            };
            match fetched {
                Ok(bytes) => Ok((stream, bytes, new)),
                Err(e) => {
                    if new {
                        discard_stream(app, conn, stream.id).await;
                    }
                    Err(e)
                }
            }
        }
        .await;
        match part_id {
            Some(p) => {
                if let Err(e) = timed(
                    app,
                    T_META,
                    "restore subtitle selection",
                    conn.set_selected_subtitle(p, prev_selected),
                )
                .await
                {
                    tracing::warn!(
                        "could not restore subtitle selection of {}: {e:#}",
                        item.display_name()
                    );
                }
            }
            None => tracing::warn!(
                "no part id for {}; subtitle selection not restored",
                item.display_name()
            ),
        }
        result
    }

    async fn os_acquire(
        &self,
        app: &Arc<App>,
        creds: &opensubtitles::Creds,
        item: &Item,
        meta: &ItemMeta,
        l: &str,
    ) -> Outcome {
        let found = match self.os_search(app, creds, item, meta, l).await {
            Ok(f) => f,
            Err(e) => return Outcome::Failed(format!("OpenSubtitles: {e:#}")),
        };
        let ranked = rank_os(found, l, true);
        if ranked.is_empty() {
            return Outcome::NoResults;
        }
        let assess = |f: &opensubtitles::Found| {
            let names = [
                f.release.as_deref(),
                f.file_name.as_deref(),
                f.feature_name.as_deref(),
            ];
            let names: Vec<&str> = names.into_iter().flatten().collect();
            matching::assess(item, &names)
        };
        let (ok, rest): (Vec<_>, Vec<_>) = ranked
            .into_iter()
            .partition(|f| matching::auto_acceptable(assess(f), f.moviehash_match));
        if ok.is_empty() {
            let any_uncertain = rest
                .iter()
                .any(|f| assess(f) != matching::NameMatch::Contradicted);
            return if any_uncertain {
                Outcome::Uncertain
            } else {
                Outcome::NoResults
            };
        }
        for f in ok.into_iter().take(2) {
            let bytes = match timed(
                app,
                T_FETCH,
                "OpenSubtitles download",
                self.os.download(creds, f.file_id),
            )
            .await
            {
                Ok(b) => b,
                Err(e) => return Outcome::Failed(format!("OpenSubtitles: {e:#}")),
            };
            let spec = SaveSpec {
                language: Some(l.to_string()),
                forced: false,
                hearing_impaired: f.hearing_impaired,
                source: SOURCE_OPENSUBTITLES,
                title: f.release.clone().or(f.file_name.clone()),
                check_duration: true,
            };
            match self.save(app, item, &bytes, spec).await {
                Ok(_) => return Outcome::Saved,
                Err(e) => tracing::warn!("OpenSubtitles file {} rejected: {e:#}", f.file_id),
            }
        }
        Outcome::Uncertain
    }

    /// OpenSubtitles search: by local file hash + IMDb/TMDB id, falling back to a title query
    /// (with season/episode for episodes). At most two requests.
    async fn os_search(
        &self,
        app: &Arc<App>,
        creds: &opensubtitles::Creds,
        item: &Item,
        meta: &ItemMeta,
        l: &str,
    ) -> Result<Vec<opensubtitles::Found>> {
        let langs = vec![lang::search_code(l)];
        let moviehash = match video_path(item) {
            Some(p) => {
                tokio::task::spawn_blocking(move || hash::file_hash(&p).ok().map(|(h, _)| h))
                    .await
                    .ok()
                    .flatten()
            }
            None => None,
        };
        let (imdb_id, tmdb_id) = opensubtitles::ids_from_guids(&meta.guids);
        let is_episode = item.kind == ItemKind::Episode;
        let mut results = Vec::new();
        if moviehash.is_some() || imdb_id.is_some() || tmdb_id.is_some() {
            let q = opensubtitles::Query {
                languages: langs.clone(),
                moviehash,
                tmdb_id: if imdb_id.is_none() { tmdb_id } else { None },
                imdb_id,
                ..Default::default()
            };
            results = timed(
                app,
                T_SEARCH,
                "OpenSubtitles search",
                self.os.search(creds, &q),
            )
            .await?;
        }
        if results.is_empty() {
            let title = if is_episode {
                item.show_title.clone()
            } else {
                Some(item.title.clone())
            };
            if let Some(title) = title.filter(|t| !t.trim().is_empty()) {
                let q = opensubtitles::Query {
                    languages: langs,
                    query: Some(title),
                    season: if is_episode { item.season_index } else { None },
                    episode: if is_episode { item.episode_index } else { None },
                    year: if is_episode { None } else { item.year },
                    kind: Some(if is_episode { "episode" } else { "movie" }),
                    ..Default::default()
                };
                let found = timed(
                    app,
                    T_SEARCH,
                    "OpenSubtitles search",
                    self.os.search(creds, &q),
                )
                .await?;
                results = found
                    .into_iter()
                    .filter(|f| {
                        !is_episode
                            || (f.season.is_none_or(|s| Some(s) == item.season_index)
                                && f.episode.is_none_or(|e| Some(e) == item.episode_index))
                    })
                    .collect();
            }
        }
        Ok(results)
    }
}

// ---------------------------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------------------------

async fn worker(app: Arc<App>) {
    let mut events = app.events.subscribe();
    let mut interval = tokio::time::interval(PASS_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.reset(); // first tick one period from now, not immediately
                      // Let other services settle before the first (network) pass.
    tokio::select! {
        _ = app.shutdown.cancelled() => return,
        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
    }
    loop {
        if app.shutdown.is_cancelled() {
            break;
        }
        if let Err(e) = app.subs.scan_all(&app).await {
            tracing::warn!("subtitle scan: {e:#}");
        }
        if let Err(e) = app.subs.process_wants(&app).await {
            tracing::warn!("subtitle worker: {e:#}");
        }
        // Wait for a reason to run again.
        loop {
            tokio::select! {
                _ = app.shutdown.cancelled() => return,
                _ = app.subs.notify.notified() => break,
                _ = interval.tick() => break,
                ev = events.recv() => match ev {
                    Ok(AppEvent::ConnectivityChanged { online: true, .. }) => break,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        events = app.events.subscribe();
                        continue;
                    }
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn changed(r: &ItemRef) -> AppEvent {
    AppEvent::SubtitlesChanged {
        server_id: r.server_id.clone(),
        rating_key: r.rating_key.clone(),
    }
}

/// Run a request with a timeout, aborting on shutdown.
async fn timed<T>(
    app: &App,
    secs: u64,
    what: &str,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        _ = app.shutdown.cancelled() => bail!("shutting down"),
        r = tokio::time::timeout(Duration::from_secs(secs), fut) => match r {
            Ok(r) => r,
            Err(_) => bail!("{what}: timed out after {secs}s"),
        },
    }
}

async fn connect(app: &App, server_id: &str) -> Result<ServerConn> {
    timed(app, T_CONNECT, "connect", app.plex.connect(server_id)).await
}

fn video_path(item: &Item) -> Option<PathBuf> {
    let p = PathBuf::from(item.local_path.as_deref()?);
    p.is_file().then_some(p)
}

fn os_creds(s: &Settings) -> Option<opensubtitles::Creds> {
    let key = s.opensubtitles_api_key.as_deref()?.trim();
    if key.is_empty() {
        return None;
    }
    Some(opensubtitles::Creds {
        api_key: key.to_string(),
        username: s
            .opensubtitles_username
            .clone()
            .filter(|u| !u.trim().is_empty()),
        password: s.opensubtitles_password.clone().filter(|p| !p.is_empty()),
    })
}

fn meta_key(r: &ItemRef) -> String {
    format!("subs.meta:{}:{}", r.server_id, r.rating_key)
}

fn load_meta(db: &Db, r: &ItemRef) -> Option<ItemMeta> {
    db.kv_get(&meta_key(r))
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn save_meta(db: &Db, r: &ItemRef, m: &ItemMeta) -> Result<()> {
    db.kv_set(&meta_key(r), &serde_json::to_string(m)?)
}

fn apply_details(meta: &mut ItemMeta, d: &ItemDetails) {
    meta.scanned_at = now_ms();
    meta.guids = d.guids.clone();
    meta.embedded = d
        .streams
        .iter()
        .filter(|s| s.stream_type == 3 && s.key.is_none())
        .map(|s| {
            let language = s.language_code.as_deref().and_then(lang::canonical);
            EmbeddedTrack {
                language_name: language.as_deref().map(lang::display_name),
                language,
                codec: s.codec.clone(),
                title: s.display_title.clone().or_else(|| s.title.clone()),
                forced: s.forced,
                hearing_impaired: s.hearing_impaired,
            }
        })
        .collect();
}

fn sidecar_present(meta: &ItemMeta, stream_id: i64) -> bool {
    meta.sidecars
        .get(&stream_id)
        .is_some_and(|p| Path::new(p).is_file())
}

/// `/library/streams/123` -> 123
fn stream_id_from_key(key: &str) -> Option<i64> {
    key.trim_end_matches('/').rsplit('/').next()?.parse().ok()
}

/// A preferred language counts as covered by a local (existing, non-forced) file or a
/// non-forced embedded track.
fn satisfied(subs: &[Subtitle], meta: Option<&ItemMeta>, l: &str) -> bool {
    let local = subs.iter().any(|s| {
        !s.forced
            && s.language.as_deref().is_some_and(|x| lang::same(x, l))
            && Path::new(&s.local_path).is_file()
    });
    let embedded = meta.is_some_and(|m| {
        m.embedded
            .iter()
            .any(|e| !e.forced && e.language.as_deref().is_some_and(|x| lang::same(x, l)))
    });
    local || embedded
}

/// Create wants for missing preferred languages; mark pending wants done if now covered.
/// Existing wants (done/not_found) are left alone so a user's delete isn't undone.
/// Returns true if anything changed.
fn evaluate_wants(
    db: &Db,
    r: &ItemRef,
    meta: &ItemMeta,
    prefs: &[String],
    auto: bool,
) -> Result<bool> {
    let subs = db.subtitles(r)?;
    let wants = db.subtitle_wants_for(r)?;
    let mut changed = false;
    for l in prefs {
        let existing = wants.iter().find(|w| lang::same(&w.0, l));
        if satisfied(&subs, Some(meta), l) {
            if let Some(w) = existing.filter(|w| w.1 == "pending") {
                db.update_subtitle_want(r, &w.0, "done", None)?;
                changed = true;
            }
        } else if existing.is_none() && auto {
            db.want_subtitle(r, l)?;
            changed = true;
        }
    }
    Ok(changed)
}

fn mark_want_done(db: &Db, r: &ItemRef, l: &str) -> Result<()> {
    for (wl, state, _) in db.subtitle_wants_for(r)? {
        if state != "done" && lang::same(&wl, l) {
            db.update_subtitle_want(r, &wl, "done", None)?;
        }
    }
    Ok(())
}

/// Persist the result of one attempt. Returns true if a subtitle was saved.
fn record(
    db: &Db,
    r: &ItemRef,
    l: &str,
    outcomes: &[Outcome],
    prev_error: Option<&str>,
) -> Result<bool> {
    if outcomes.iter().any(|o| matches!(o, Outcome::Saved)) {
        db.update_subtitle_want(r, l, "done", None)?;
        return Ok(true);
    }
    if let Some(Outcome::Failed(e)) = outcomes.iter().find(|o| matches!(o, Outcome::Failed(_))) {
        db.update_subtitle_want(r, l, "pending", Some(e))?;
        return Ok(false);
    }
    let uncertain = outcomes.iter().any(|o| matches!(o, Outcome::Uncertain));
    if !uncertain && !outcomes.iter().any(|o| matches!(o, Outcome::NoResults)) {
        // Nothing reachable: don't count an attempt; the next pass retries.
        for o in outcomes {
            if let Outcome::Unreachable(e) = o {
                tracing::debug!("subtitle want {}/{} {l}: {e}", r.server_id, r.rating_key);
            }
        }
        return Ok(false);
    }
    let n = no_results_count(prev_error) + 1;
    if n >= NOT_FOUND_LIMIT {
        if uncertain {
            db.update_subtitle_want(
                r,
                l,
                "needs_manual",
                Some(&format!(
                    "{UNCERTAIN_PREFIX}after {n} searches) — pick one manually"
                )),
            )?;
        } else {
            db.update_subtitle_want(
                r,
                l,
                "not_found",
                Some(&format!("No subtitles found after {n} searches")),
            )?;
        }
    } else if uncertain {
        db.update_subtitle_want(r, l, "pending", Some(&uncertain_message(n)))?;
    } else {
        db.update_subtitle_want(r, l, "pending", Some(&no_results_message(n)))?;
    }
    Ok(false)
}

fn no_results_message(n: i64) -> String {
    format!("{NO_RESULTS_PREFIX}{n}/{NOT_FOUND_LIMIT} searches), will search again later")
}

fn uncertain_message(n: i64) -> String {
    format!("{UNCERTAIN_PREFIX}{n}/{NOT_FOUND_LIMIT} searches) — pick one manually, or wait for a better match")
}

/// Number of consecutive "nothing usable" searches recorded in a want's last_error.
fn no_results_count(err: Option<&str>) -> i64 {
    err.and_then(|e| {
        e.strip_prefix(NO_RESULTS_PREFIX)
            .or_else(|| e.strip_prefix(UNCERTAIN_PREFIX))
    })
    .map(|rest| {
        rest.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
    })
    .and_then(|d| d.parse().ok())
    .unwrap_or(0)
}

/// `/library/parts/249392/1575855587/file.mkv` -> 249392
fn part_id_from_key(part_key: &str) -> Option<i64> {
    part_key
        .strip_prefix("/library/parts/")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

/// Remove a sidecar stream we attached on the server (best effort). Usually PMS has already
/// dropped it when the previous selection was restored, so a failure here is expected.
async fn discard_stream(app: &App, conn: &ServerConn, stream_id: i64) {
    match timed(app, T_META, "delete stream", conn.delete_stream(stream_id)).await {
        Ok(()) => tracing::info!("removed rejected subtitle stream {stream_id} from the server"),
        Err(e) => tracing::debug!(
            "subtitle stream {stream_id} not deleted (probably already gone): {e:#}"
        ),
    }
}

/// When a pending want is due again. Network failures: 1 min doubling up to 4 h.
/// "No results": 6 h doubling up to 2 days (new uploads appear over time).
fn next_try(attempts: i64, last_try: Option<Millis>, last_error: Option<&str>) -> Millis {
    let Some(last) = last_try else { return 0 };
    if attempts <= 0 {
        return 0;
    }
    let nores = no_results_count(last_error);
    let delay_ms: i64 = if nores > 0 {
        let h = 6i64.saturating_mul(1 << (nores - 1).min(4));
        h.min(48) * 3_600_000
    } else {
        let m = 1i64 << (attempts - 1).min(8);
        (m * 60_000).min(4 * 3_600_000)
    };
    last + delay_ms
}

/// Choose the target path: the canonical name if free (or if it holds the same subtitle from
/// the same source, which is then replaced), otherwise a numbered variant.
#[allow(clippy::too_many_arguments)]
fn choose_path(
    video: &Path,
    existing: &[Subtitle],
    language: Option<&str>,
    forced: bool,
    sdh: bool,
    ext: &str,
    source: &str,
    title: Option<&str>,
) -> PathBuf {
    for variant in 0..100 {
        let p = files::build_path(video, language, forced, sdh, ext, variant);
        let ps = p.to_string_lossy();
        let reg = existing.iter().find(|s| s.local_path == ps);
        match reg {
            Some(s) if s.source == source && s.title.as_deref() == title => return p,
            Some(_) => continue,
            None if !p.exists() => return p,
            None => continue, // a file we don't manage: never clobber it
        }
    }
    files::build_path(
        video,
        language,
        forced,
        sdh,
        ext,
        100 + (now_ms() % 1000) as u32,
    )
}

fn spec_from_candidate<'a>(
    c: &Candidate,
    language: Option<String>,
    source: &'a str,
) -> SaveSpec<'a> {
    SaveSpec {
        language,
        forced: c.forced,
        hearing_impaired: c.hearing_impaired,
        source,
        title: c
            .title
            .clone()
            .or_else(|| c.file_name.clone())
            .or_else(|| c.provider.clone()),
        check_duration: false,
    }
}

/// Best-first Plex candidates for automatic picking: same language, not forced; perfect match
/// first, then non-hearing-impaired, then score.
fn rank_plex(mut cands: Vec<SubtitleCandidate>, l: &str) -> Vec<SubtitleCandidate> {
    cands.retain(|c| !c.forced && c.language_code.as_deref().is_none_or(|x| lang::same(x, l)));
    cands.sort_by_key(|c| {
        (
            !c.perfect_match,
            c.hearing_impaired,
            std::cmp::Reverse(c.score.unwrap_or(0)),
        )
    });
    cands
}

/// Best-first OpenSubtitles results. `auto` drops forced-only / machine-translated entries.
fn rank_os(mut found: Vec<opensubtitles::Found>, l: &str, auto: bool) -> Vec<opensubtitles::Found> {
    found.retain(|f| f.language.as_deref().is_none_or(|x| lang::same(x, l)));
    if auto {
        found.retain(|f| !f.foreign_parts_only && !f.ai_translated);
    }
    found.sort_by_key(|f| {
        (
            !f.moviehash_match,
            f.hearing_impaired,
            f.foreign_parts_only,
            f.ai_translated,
            !f.from_trusted,
            std::cmp::Reverse(f.download_count),
        )
    });
    found
}

/// Order merged candidates for the UI: wanted language, not forced, exact match, not HI,
/// not machine translated, server sidecar > Plex search > OpenSubtitles, then score/downloads.
fn rank_candidates(c: &mut [Candidate], l: &str) {
    c.sort_by_key(|x| {
        let src = match x.source.as_str() {
            CAND_PLEX_STREAM => 0,
            CAND_PLEX => 1,
            _ => 2,
        };
        (
            !x.language.as_deref().is_none_or(|y| lang::same(y, l)),
            x.forced,
            x.confidence == matching::NameMatch::Contradicted.as_str(),
            !x.perfect_match,
            x.hearing_impaired,
            x.ai_translated,
            src,
            std::cmp::Reverse(x.score.unwrap_or(0)),
            std::cmp::Reverse(x.downloads.unwrap_or(0)),
        )
    });
}

fn candidate_from_plex(c: SubtitleCandidate, item: &Item) -> Candidate {
    let language = c.language_code.as_deref().and_then(lang::canonical);
    let confidence = matching::assess(item, &[c.title.as_deref().unwrap_or("")])
        .as_str()
        .to_string();
    Candidate {
        confidence,
        source: CAND_PLEX.into(),
        id: c.key,
        language_name: language.as_deref().map(lang::display_name),
        language,
        raw_language: c.language_code,
        title: c.title,
        provider: c.provider,
        codec: c.codec,
        score: c.score,
        perfect_match: c.perfect_match,
        hearing_impaired: c.hearing_impaired,
        forced: c.forced,
        ai_translated: false,
        downloads: None,
        file_name: None,
    }
}

fn candidate_from_stream(s: &StreamInfo) -> Candidate {
    let language = s.language_code.as_deref().and_then(lang::canonical);
    Candidate {
        source: CAND_PLEX_STREAM.into(),
        id: s.key.clone().unwrap_or_default(),
        language_name: language.as_deref().map(lang::display_name),
        language,
        raw_language: s.language_code.clone(),
        title: s.display_title.clone().or_else(|| s.title.clone()),
        provider: Some("Plex server".into()),
        confidence: matching::NameMatch::Confirmed.as_str().into(),
        codec: s.codec.clone(),
        score: None,
        perfect_match: true,
        hearing_impaired: s.hearing_impaired,
        forced: s.forced,
        ai_translated: false,
        downloads: None,
        file_name: None,
    }
}

fn candidate_from_os(f: opensubtitles::Found, item: &Item) -> Candidate {
    let language = f.language.as_deref().and_then(lang::canonical);
    let names: Vec<&str> = [
        f.release.as_deref(),
        f.file_name.as_deref(),
        f.feature_name.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let confidence = matching::assess(item, &names).as_str().to_string();
    Candidate {
        confidence,
        source: CAND_OPENSUBTITLES.into(),
        id: f.file_id.to_string(),
        language_name: language.as_deref().map(lang::display_name),
        language,
        raw_language: f.language,
        title: f.release,
        provider: Some("OpenSubtitles.com".into()),
        codec: Some("srt".into()),
        score: None,
        perfect_match: f.moviehash_match,
        hearing_impaired: f.hearing_impaired,
        forced: f.foreign_parts_only,
        ai_translated: f.ai_translated,
        downloads: Some(f.download_count),
        file_name: f.file_name,
    }
}

#[cfg(test)]
mod tests;
