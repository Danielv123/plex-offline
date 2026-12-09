//! Background loops: full sync runs, push worker, player-event listener; reconcile (pull/merge/
//! push), rule planning/enqueueing and cleanup.
use super::merge::{self, Decision};
use super::window::{self, EpisodeState};
use super::{ServerStatus, SyncService};
use crate::app::App;
use crate::model::*;
use crate::plex::{Entry, PlayState, RemoteWatch, ServerConn};
use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const START_DELAY: Duration = Duration::from_secs(8);
const SERVER_REFRESH_EVERY: Duration = Duration::from_secs(30 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const PUSH_DEBOUNCE: Duration = Duration::from_millis(1500);
const BACKOFF_MIN: Duration = Duration::from_secs(15);
const BACKOFF_MAX: Duration = Duration::from_secs(10 * 60);
const WATCH_BATCH: usize = 50;
/// Failed rule downloads are re-enqueued at most this often.
const FAILED_RETRY_MS: i64 = 30 * 60 * 1000;

/// One item a rule wants downloaded.
#[derive(Debug, Clone, Serialize)]
pub struct PlannedItem {
    pub item_ref: ItemRef,
    pub rule_id: i64,
    /// Position within its group (0 = next to watch).
    pub rank: i64,
    /// Group within the rule (one show / movie per group for On Deck and Watchlist).
    pub group: i64,
    pub title: String,
    pub season_index: Option<i32>,
    pub episode_index: Option<i32>,
    /// File size if known (from the listing; `preview_rule` fills gaps from item details).
    pub size_bytes: Option<i64>,
}

/// Watchlist rules: total planned items are capped at `keep_unwatched * WATCHLIST_CAP_FACTOR`.
const WATCHLIST_CAP_FACTOR: usize = 3;

fn next_backoff(cur: Option<Duration>) -> Duration {
    match cur {
        None => BACKOFF_MIN,
        Some(d) => (d * 2).min(BACKOFF_MAX),
    }
}

pub(super) fn spawn_all(app: Arc<App>) {
    tokio::spawn(main_loop(app.clone()));
    tokio::spawn(push_worker(app.clone()));
    tokio::spawn(player_listener(app));
}

async fn main_loop(app: Arc<App>) {
    tokio::select! {
        _ = app.shutdown.cancelled() => return,
        _ = tokio::time::sleep(START_DELAY) => {}
        _ = app.sync.trigger.notified() => {}
    }
    let mut backoff: Option<Duration> = None;
    loop {
        let offline = run_once(&app).await;
        let interval = Duration::from_secs(app.settings().sync_interval_secs.max(30));
        let wait = if offline {
            let b = next_backoff(backoff);
            backoff = Some(b);
            b.min(interval)
        } else {
            backoff = None;
            interval
        };
        tokio::select! {
            _ = app.shutdown.cancelled() => return,
            _ = app.sync.trigger.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

async fn push_worker(app: Arc<App>) {
    let mut backoff: Option<Duration> = None;
    loop {
        let retry = backoff;
        tokio::select! {
            _ = app.shutdown.cancelled() => return,
            _ = app.sync.push_notify.notified() => {}
            _ = async move {
                match retry {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
        tokio::select! {
            _ = app.shutdown.cancelled() => return,
            _ = tokio::time::sleep(PUSH_DEBOUNCE) => {}
        }
        let failed = push_dirty(&app).await;
        backoff = if failed {
            Some(next_backoff(backoff))
        } else {
            None
        };
    }
}

/// Track the item being played from player events (used to never delete it).
async fn player_listener(app: Arc<App>) {
    let mut rx = app.events.subscribe();
    loop {
        let ev = tokio::select! {
            _ = app.shutdown.cancelled() => return,
            ev = rx.recv() => ev,
        };
        match ev {
            Ok(AppEvent::PlayerStateChanged { playing, .. }) => {
                app.sync.inner().playing = playing.map(|r| (r, Instant::now()));
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

// ---------------------------------------------------------------- connectivity

impl SyncService {
    fn set_server_status(&self, app: &App, id: &str, online: bool, error: Option<String>) {
        let name = app
            .db
            .server(id)
            .ok()
            .flatten()
            .map(|s| s.name)
            .unwrap_or_else(|| id.to_string());
        let prev = {
            let mut inner = self.inner();
            let prev = (
                inner.servers.get(id).map(|s| s.online),
                inner.status.running,
            );
            inner.servers.insert(
                id.to_string(),
                ServerStatus {
                    id: id.to_string(),
                    name,
                    online,
                    last_checked: now_ms(),
                    last_error: error,
                },
            );
            prev
        };
        let (prev, run_in_progress) = prev;
        if prev != Some(online) {
            app.emit(AppEvent::ConnectivityChanged {
                server_id: id.to_string(),
                online,
            });
            if online && prev == Some(false) {
                // Connectivity came back: wake downloads and run a full sync (unless this
                // was detected by a running full sync).
                app.downloads.kick();
                if !run_in_progress {
                    self.trigger();
                }
            }
        }
    }
}

async fn connect(app: &Arc<App>, server_id: &str) -> Result<ServerConn> {
    let res = match tokio::time::timeout(CONNECT_TIMEOUT, app.plex.connect(server_id)).await {
        Ok(r) => r,
        Err(_) => Err(anyhow!("connect timed out")),
    };
    match res {
        Ok(c) => {
            app.sync.set_server_status(app, server_id, true, None);
            Ok(c)
        }
        Err(e) => {
            app.sync
                .set_server_status(app, server_id, false, Some(format!("{e:#}")));
            Err(e)
        }
    }
}

async fn timed<T>(fut: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(REQUEST_TIMEOUT, fut).await {
        Ok(r) => r,
        Err(_) => Err(anyhow!("request timed out")),
    }
}

/// Does the error look like a network problem (as opposed to e.g. a 404 for one item)?
fn is_network_error(e: &anyhow::Error) -> bool {
    crate::plex::is_network_error(e) || e.chain().any(|c| c.to_string().contains("timed out"))
}

fn network_failure(app: &Arc<App>, server_id: &str, e: &anyhow::Error) {
    app.plex.invalidate(server_id);
    app.sync
        .set_server_status(app, server_id, false, Some(format!("{e:#}")));
}

// ---------------------------------------------------------------- push

/// Push all dirty states. Returns true if something could not be pushed for network reasons.
async fn push_dirty(app: &Arc<App>) -> bool {
    let dirty = match app.db.dirty_watch_states() {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("sync: reading dirty watch states failed: {e:#}");
            return false;
        }
    };
    if dirty.is_empty() || app.db.account_token().ok().flatten().is_none() {
        return false;
    }
    let mut by_server: BTreeMap<String, Vec<ItemRef>> = BTreeMap::new();
    for w in dirty {
        by_server
            .entry(w.server_id.clone())
            .or_default()
            .push(ItemRef {
                server_id: w.server_id,
                rating_key: w.rating_key,
            });
    }
    let mut failed = false;
    let mut errors = Vec::new();
    for (server_id, refs) in by_server {
        if app.db.server(&server_id).ok().flatten().is_none() {
            continue; // unknown server (signed out / removed); keep dirty
        }
        let conn = match connect(app, &server_id).await {
            Ok(c) => c,
            Err(e) => {
                failed = true;
                errors.push(format!("{server_id}: {e:#}"));
                continue;
            }
        };
        match reconcile(app, &conn, &refs).await {
            Ok(st) if st.network_failed => failed = true,
            Ok(_) => {}
            Err(e) => {
                if is_network_error(&e) {
                    network_failure(app, &server_id, &e);
                    failed = true;
                }
                errors.push(format!("{}: {e:#}", conn.server_name));
            }
        }
    }
    let mut inner = app.sync.inner();
    inner.status.last_push_at = Some(now_ms());
    inner.status.last_push_error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    failed
}

#[derive(Default, Debug)]
struct ReconcileStats {
    adopted: usize,
    pushed: usize,
    push_errors: usize,
    network_failed: bool,
}

/// Pull remote states of `refs` (one server), merge with local and push local winners.
/// Err = the pull itself failed (server unreachable).
async fn reconcile(app: &Arc<App>, conn: &ServerConn, refs: &[ItemRef]) -> Result<ReconcileStats> {
    let _push_guard = app.sync.push_lock.lock().await;
    let mut stats = ReconcileStats::default();
    let mut keys: Vec<String> = refs.iter().map(|r| r.rating_key.clone()).collect();
    keys.sort();
    keys.dedup();
    let mut remote: HashMap<String, RemoteWatch> = HashMap::new();
    for chunk in keys.chunks(WATCH_BATCH) {
        let got = timed(conn.watch_states(chunk))
            .await
            .context("fetching watch states")?;
        for r in got {
            remote.insert(r.rating_key.clone(), r);
        }
    }
    let now = now_ms();
    let mut to_push: Vec<(WatchState, RemoteWatch, bool, Option<Millis>)> = Vec::new();
    {
        let mut inner = app.sync.inner();
        for (k, r) in &remote {
            inner.remote_cache.insert(
                ItemRef {
                    server_id: conn.server_id.clone(),
                    rating_key: k.clone(),
                },
                r.clone(),
            );
        }
    }
    for key in &keys {
        let r = ItemRef {
            server_id: conn.server_id.clone(),
            rating_key: key.clone(),
        };
        let Some(rem) = remote.get(key) else {
            // Not returned by the server: the item no longer exists there (404 for that key).
            // A pending local change can never be pushed, so drop the dirty flag (keeps the
            // local state for display) and count it for the status.
            let dirty = app.db.watch_state(&r)?.filter(|w| w.dirty);
            if let Some(w) = dirty {
                tracing::warn!(
                    "sync: {}/{} is gone from the server; dropping its unpushed watch state",
                    r.server_id,
                    r.rating_key
                );
                app.db.clear_dirty(&r, w.local_updated_at)?;
                super::clear_unwatch_intent(&app.db, &r);
                super::clear_new_view(&app.db, &r);
                app.sync.inner().status.dropped_missing += 1;
                app.emit(AppEvent::WatchStateChanged {
                    server_id: r.server_id.clone(),
                    rating_key: r.rating_key.clone(),
                });
            }
            continue;
        };
        let changed = {
            let _g = app.sync.ws_lock.lock().unwrap_or_else(|e| e.into_inner());
            let local = app.db.watch_state(&r)?;
            let intent =
                local.as_ref().is_some_and(|l| l.dirty) && super::has_unwatch_intent(&app.db, &r);
            match merge::merge(&conn.server_id, local.as_ref(), rem, now, intent) {
                Decision::Unchanged => false,
                Decision::Adopt(ws) => {
                    if intent {
                        // A newer remote state beat the explicit unwatch.
                        super::clear_unwatch_intent(&app.db, &r);
                    }
                    super::clear_new_view(&app.db, &r);
                    app.db.put_watch_state(&ws)?;
                    stats.adopted += 1;
                    true
                }
                Decision::Push(ws) => {
                    let changed = local.as_ref() != Some(&ws);
                    if changed {
                        app.db.put_watch_state(&ws)?;
                    }
                    let new_view = super::new_view_at(&app.db, &r);
                    to_push.push((ws, rem.clone(), intent, new_view));
                    changed
                }
            }
        };
        if changed {
            app.emit(AppEvent::WatchStateChanged {
                server_id: r.server_id.clone(),
                rating_key: r.rating_key.clone(),
            });
        }
    }
    for (ws, rem, intent, new_view) in to_push {
        let r = ItemRef {
            server_id: ws.server_id.clone(),
            rating_key: ws.rating_key.clone(),
        };
        match push_one(app, conn, &ws, &rem, intent, new_view).await {
            Ok(()) => {
                app.db.clear_dirty(&r, ws.local_updated_at)?;
                // Clear the marker unless a newer view was recorded meanwhile.
                if new_view.is_some() && super::new_view_at(&app.db, &r) == new_view {
                    super::clear_new_view(&app.db, &r);
                }
                if intent {
                    // Only if no newer local change re-armed it meanwhile (value = its time).
                    let at = app
                        .db
                        .kv_get(&super::unwatch_key(&r))
                        .ok()
                        .flatten()
                        .and_then(|v| v.parse::<i64>().ok());
                    if at.is_some_and(|t| t <= ws.local_updated_at) {
                        super::clear_unwatch_intent(&app.db, &r);
                    }
                }
                stats.pushed += 1;
                app.emit(AppEvent::WatchStateChanged {
                    server_id: r.server_id.clone(),
                    rating_key: r.rating_key.clone(),
                });
            }
            Err(e) => {
                stats.push_errors += 1;
                tracing::warn!("sync: push {}/{} failed: {e:#}", r.server_id, r.rating_key);
                if is_network_error(&e) {
                    network_failure(app, &conn.server_id, &e);
                    stats.network_failed = true;
                    break;
                }
            }
        }
    }
    if stats.adopted + stats.pushed > 0 {
        tracing::info!(
            "sync: {} adopted={} pushed={} errors={}",
            conn.server_name,
            stats.adopted,
            stats.pushed,
            stats.push_errors
        );
    }
    Ok(stats)
}

async fn push_one(
    app: &Arc<App>,
    conn: &ServerConn,
    ws: &WatchState,
    rem: &RemoteWatch,
    unwatch_intent: bool,
    new_view_at: Option<Millis>,
) -> Result<()> {
    let plan = merge::push_plan(ws, Some(rem), unwatch_intent, new_view_at);
    let key = ws.rating_key.as_str();
    // Order matters: unscrobble clears the remote resume point, so progress goes last.
    if plan.unscrobble {
        timed(conn.unscrobble(key)).await.context("unscrobble")?;
    }
    if plan.scrobble {
        timed(conn.scrobble(key)).await.context("scrobble")?;
    }
    if let Some(ms) = plan.progress_ms {
        if let Err(e) = timed(conn.set_progress(key, ms)).await {
            if is_network_error(&e) {
                return Err(e.context("set progress"));
            }
            // Fall back to a stopped timeline report.
            let duration = rem
                .duration_ms
                .or_else(|| {
                    app.db
                        .item(&ItemRef {
                            server_id: ws.server_id.clone(),
                            rating_key: key.to_string(),
                        })
                        .ok()
                        .flatten()?
                        .duration_ms
                })
                .unwrap_or(ms + 1);
            timed(conn.timeline(key, PlayState::Stopped, ms, duration))
                .await
                .context("timeline")?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- full run

/// One full sync run. Returns true when some server was unreachable (retry sooner).
pub(super) async fn run_once(app: &Arc<App>) -> bool {
    let sync = &app.sync;
    let _run = sync.run_lock.lock().await;
    sync.inner().status.running = true;
    let mut errors: Vec<String> = Vec::new();
    let mut offline = false;
    let signed_in = app.db.account_token().ok().flatten().is_some();

    if signed_in {
        maybe_refresh_servers(app, &mut errors).await;
        let servers = app.db.servers().unwrap_or_default();
        let rules: Vec<Rule> = app
            .db
            .rules()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.enabled)
            .collect();
        let refs = local_refs(app);
        for server in &servers {
            let srefs = refs.get(&server.id).cloned().unwrap_or_default();
            let srules: Vec<&Rule> = rules.iter().filter(|r| r.server_id == server.id).collect();
            if srefs.is_empty() && srules.is_empty() {
                // Nothing to sync, but still probe so the UI can show online/offline.
                let _ = connect(app, &server.id).await;
                continue;
            }
            let conn = match connect(app, &server.id).await {
                Ok(c) => c,
                Err(e) => {
                    offline = true;
                    errors.push(format!("{}: offline ({e:#})", server.name));
                    continue;
                }
            };
            if !srefs.is_empty() {
                let v: Vec<ItemRef> = srefs.into_iter().collect();
                match reconcile(app, &conn, &v).await {
                    Ok(st) => {
                        if st.network_failed {
                            offline = true;
                            errors.push(format!("{}: connection lost while pushing", server.name));
                            continue;
                        }
                        if st.push_errors > 0 {
                            errors.push(format!(
                                "{}: {} watch-state pushes failed",
                                server.name, st.push_errors
                            ));
                        }
                    }
                    Err(e) => {
                        errors.push(format!("{}: {e:#}", server.name));
                        if is_network_error(&e) {
                            network_failure(app, &server.id, &e);
                            offline = true;
                            continue;
                        }
                    }
                }
            }
            if !srules.is_empty() {
                run_rules(app, &conn, &srules, &mut errors).await;
            }
        }
        for id in refs.keys() {
            if !servers.iter().any(|s| &s.id == id) {
                tracing::debug!("sync: local items for unknown server {id}");
            }
        }
    }

    // Cleanup only needs local state: runs offline too.
    if let Err(e) = cleanup(app).await {
        errors.push(format!("cleanup: {e:#}"));
    }

    let ok = errors.is_empty();
    let message = if ok {
        if signed_in {
            None
        } else {
            Some("not signed in".to_string())
        }
    } else {
        Some(errors.join("; "))
    };
    if !ok {
        tracing::warn!("sync finished with errors: {}", errors.join("; "));
    }
    {
        let mut inner = sync.inner();
        inner.status.running = false;
        inner.status.last_sync_at = Some(now_ms());
        inner.status.last_ok = Some(ok);
        inner.status.last_error = if ok { None } else { message.clone() };
    }
    app.emit(AppEvent::SyncFinished { ok, message });
    offline
}

async fn maybe_refresh_servers(app: &Arc<App>, errors: &mut Vec<String>) {
    let due = app
        .sync
        .inner()
        .last_server_refresh
        .is_none_or(|t| t.elapsed() >= SERVER_REFRESH_EVERY);
    let empty = app.db.servers().map(|s| s.is_empty()).unwrap_or(true);
    if !due && !empty {
        return;
    }
    match timed(app.plex.refresh_servers()).await {
        Ok(_) => app.sync.inner().last_server_refresh = Some(Instant::now()),
        Err(e) => {
            tracing::info!("sync: server refresh failed (using cached list): {e:#}");
            if empty {
                errors.push(format!("server list: {e:#}"));
            }
        }
    }
}

/// Locally known items per server: downloads, finished local items, unpushed states.
fn local_refs(app: &App) -> HashMap<String, HashSet<ItemRef>> {
    let mut m: HashMap<String, HashSet<ItemRef>> = HashMap::new();
    let mut add = |r: ItemRef| {
        m.entry(r.server_id.clone()).or_default().insert(r);
    };
    for d in app.db.downloads().unwrap_or_default() {
        add(ItemRef {
            server_id: d.server_id,
            rating_key: d.rating_key,
        });
    }
    for i in app.db.local_items().unwrap_or_default() {
        add(i.item_ref());
    }
    for w in app.db.dirty_watch_states().unwrap_or_default() {
        add(ItemRef {
            server_id: w.server_id,
            rating_key: w.rating_key,
        });
    }
    m
}

// ---------------------------------------------------------------- planner

fn remote_of(e: &Entry) -> RemoteWatch {
    RemoteWatch {
        rating_key: e.rating_key.clone(),
        view_offset_ms: e.view_offset_ms.unwrap_or(0),
        view_count: e.view_count.unwrap_or(0),
        last_viewed_at: e.last_viewed_at,
        duration_ms: e.duration_ms,
    }
}

/// Effective "watched"/offset for a remote entry, merged with local state.
struct Effective<'a> {
    server_id: &'a str,
    local: HashMap<String, WatchState>,
    /// Rating keys with a pending explicit unwatch.
    unwatch: HashSet<String>,
    now: Millis,
}

impl Effective<'_> {
    fn load<'a>(app: &App, server_id: &'a str) -> Effective<'a> {
        let local = app
            .db
            .all_watch_states()
            .unwrap_or_default()
            .into_iter()
            .filter(|w| w.server_id == server_id)
            .map(|w| (w.rating_key.clone(), w))
            .collect::<HashMap<String, WatchState>>();
        let unwatch = local
            .values()
            .filter(|w| w.dirty && !w.watched)
            .filter(|w| {
                super::has_unwatch_intent(
                    &app.db,
                    &ItemRef {
                        server_id: w.server_id.clone(),
                        rating_key: w.rating_key.clone(),
                    },
                )
            })
            .map(|w| w.rating_key.clone())
            .collect();
        Effective {
            server_id,
            local,
            unwatch,
            now: now_ms(),
        }
    }
    fn of(&self, e: &Entry) -> (bool, i64) {
        let rem = remote_of(e);
        match merge::effective_with_intent(
            self.server_id,
            self.local.get(&e.rating_key),
            Some(&rem),
            self.now,
            self.unwatch.contains(&e.rating_key),
        ) {
            Some(w) => (w.watched, w.view_offset_ms),
            None => (false, 0),
        }
    }
    fn episodes(&self, eps: &[Entry]) -> Vec<EpisodeState> {
        eps.iter()
            .filter(|e| e.kind == "episode")
            .map(|e| {
                let (watched, view_offset_ms) = self.of(e);
                EpisodeState {
                    rating_key: e.rating_key.clone(),
                    season: e.season_index.unwrap_or(0),
                    episode: e.episode_index.unwrap_or(0),
                    watched,
                    view_offset_ms,
                }
            })
            .collect()
    }
}

fn cache_remote(app: &App, server_id: &str, entries: &[Entry]) {
    let mut inner = app.sync.inner();
    for e in entries
        .iter()
        .filter(|e| e.kind == "episode" || e.kind == "movie")
    {
        inner.remote_cache.insert(
            ItemRef {
                server_id: server_id.to_string(),
                rating_key: e.rating_key.clone(),
            },
            remote_of(e),
        );
    }
}

async fn episodes_of(
    app: &App,
    conn: &ServerConn,
    show: &str,
    cache: &mut HashMap<String, Vec<Entry>>,
) -> Result<Vec<Entry>> {
    if let Some(v) = cache.get(show) {
        return Ok(v.clone());
    }
    let v = timed(conn.show_episodes(show))
        .await
        .with_context(|| format!("episodes of show {show}"))?;
    cache_remote(app, &conn.server_id, &v);
    cache.insert(show.to_string(), v.clone());
    Ok(v)
}

fn planned(
    rule: &Rule,
    group: usize,
    keys: &[String],
    by_key: &HashMap<String, Entry>,
) -> Vec<PlannedItem> {
    keys.iter()
        .enumerate()
        .map(|(i, k)| {
            let e = by_key.get(k);
            PlannedItem {
                item_ref: ItemRef {
                    server_id: rule.server_id.clone(),
                    rating_key: k.clone(),
                },
                rule_id: rule.id,
                rank: i as i64,
                group: group as i64,
                title: e.map(|e| e.title.clone()).unwrap_or_default(),
                season_index: e.and_then(|e| e.season_index),
                episode_index: e.and_then(|e| e.episode_index),
                size_bytes: e.and_then(|e| e.size_bytes),
            }
        })
        .collect()
}

fn index(entries: &[Entry]) -> HashMap<String, Entry> {
    entries
        .iter()
        .map(|e| (e.rating_key.clone(), e.clone()))
        .collect()
}

/// Compute the ordered download plan of one rule (does not enqueue). Works for unsaved rules
/// (any `id`, e.g. 0): only `server_id`, kind, target and the window settings are used.
pub(super) async fn plan_rule(
    app: &Arc<App>,
    conn: &ServerConn,
    rule: &Rule,
    cache: &mut HashMap<String, Vec<Entry>>,
) -> Result<Vec<PlannedItem>> {
    let mut complete = true;
    plan_rule_inner(app, conn, rule, cache, &mut complete).await
}

/// Like `plan_rule`; `complete` is set to false when part of the rule could not be evaluated
/// (e.g. one show's episode list failed), in which case nothing may be pruned for it.
async fn plan_rule_inner(
    app: &Arc<App>,
    conn: &ServerConn,
    rule: &Rule,
    cache: &mut HashMap<String, Vec<Entry>>,
    complete: &mut bool,
) -> Result<Vec<PlannedItem>> {
    let keep = rule.keep_unwatched.max(0) as usize;
    let eff = Effective::load(app, &conn.server_id);
    let mut out = Vec::new();
    match rule.kind {
        RuleKind::Show => {
            let show = rule
                .target_rating_key
                .as_deref()
                .ok_or_else(|| anyhow!("show rule without target"))?;
            let eps = episodes_of(app, conn, show, cache).await?;
            let keys = window::show_window(eff.episodes(&eps), keep, rule.include_specials);
            out.extend(planned(rule, 0, &keys, &index(&eps)));
        }
        RuleKind::OnDeck => {
            let deck = timed(conn.on_deck()).await.context("on deck")?;
            cache_remote(app, &conn.server_id, &deck);
            let mut seen_shows = HashSet::new();
            for (g, e) in deck.iter().enumerate() {
                match e.kind.as_str() {
                    "episode" => {
                        let Some(show) = e.show_rating_key.as_deref() else {
                            continue;
                        };
                        if !seen_shows.insert(show.to_string()) {
                            continue;
                        }
                        match episodes_of(app, conn, show, cache).await {
                            Ok(eps) => {
                                let keys = window::on_deck_window(
                                    eff.episodes(&eps),
                                    &e.rating_key,
                                    keep,
                                    rule.include_specials,
                                );
                                out.extend(planned(rule, g, &keys, &index(&eps)));
                            }
                            Err(err) => {
                                if is_network_error(&err) {
                                    return Err(err);
                                }
                                tracing::warn!("sync: on-deck show {show}: {err:#}");
                                *complete = false;
                            }
                        }
                    }
                    "movie" => {
                        if keep > 0 && !eff.of(e).0 {
                            out.extend(planned(
                                rule,
                                g,
                                std::slice::from_ref(&e.rating_key),
                                &index(std::slice::from_ref(e)),
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
        RuleKind::Watchlist => {
            // N = keep_unwatched = number of watchlist entries kept. A movie entry is the
            // movie (if unwatched); a show entry contributes its next N unwatched episodes
            // (same window as a Show rule). The total number of planned items is capped at
            // N * WATCHLIST_CAP_FACTOR so a few shows cannot flood the queue.
            let list = timed(app.plex.watchlist(conn)).await.context("watchlist")?;
            cache_remote(app, &conn.server_id, &list);
            let cap = keep * WATCHLIST_CAP_FACTOR;
            let mut taken = 0usize;
            for (g, e) in list.iter().enumerate() {
                if taken >= keep || out.len() >= cap {
                    break;
                }
                match e.kind.as_str() {
                    "movie" => {
                        if !eff.of(e).0 {
                            out.extend(planned(
                                rule,
                                g,
                                std::slice::from_ref(&e.rating_key),
                                &index(std::slice::from_ref(e)),
                            ));
                            taken += 1;
                        }
                    }
                    "show" => match episodes_of(app, conn, &e.rating_key, cache).await {
                        Ok(eps) => {
                            let room = keep.min(cap - out.len());
                            let keys = window::show_window(
                                eff.episodes(&eps),
                                room,
                                rule.include_specials,
                            );
                            if !keys.is_empty() {
                                out.extend(planned(rule, g, &keys, &index(&eps)));
                                taken += 1;
                            }
                        }
                        Err(err) => {
                            if is_network_error(&err) {
                                return Err(err);
                            }
                            tracing::warn!("sync: watchlist show {}: {err:#}", e.rating_key);
                            *complete = false;
                        }
                    },
                    _ => {}
                }
            }
        }
    }
    Ok(out)
}

async fn run_rules(app: &Arc<App>, conn: &ServerConn, rules: &[&Rule], errors: &mut Vec<String>) {
    let mut cache = HashMap::new();
    // Planned items in rule order (rule id), deduplicated: the first rule wanting an item owns it.
    // Queue priority is the download module's business (group per show, season/episode order,
    // user-movable groups), so we only enqueue and never touch priorities.
    let mut seen: HashSet<ItemRef> = HashSet::new();
    let mut items: Vec<PlannedItem> = Vec::new();
    let mut rules: Vec<&Rule> = rules.to_vec();
    rules.sort_by_key(|r| r.id);
    // Rules whose window is fully known: their unfinished downloads outside it get pruned.
    let mut planned_ok: HashSet<i64> = HashSet::new();
    let mut all_ok = true;
    for rule in rules {
        let mut complete = true;
        match plan_rule_inner(app, conn, rule, &mut cache, &mut complete).await {
            Ok(planned) => {
                if complete {
                    planned_ok.insert(rule.id);
                } else {
                    all_ok = false;
                }
                for it in planned {
                    if seen.insert(it.item_ref.clone()) {
                        items.push(it);
                    }
                }
            }
            Err(e) => {
                all_ok = false;
                tracing::warn!("sync: rule {} ({}) failed: {e:#}", rule.id, rule.title);
                errors.push(format!("rule '{}': {e:#}", rule.title));
                if is_network_error(&e) {
                    network_failure(app, &conn.server_id, &e);
                    return;
                }
            }
        }
    }
    // An item owned by one rule may be wanted by another one, so prune against the union, and
    // only when every rule on this server was fully evaluated.
    if all_ok {
        let downloads = app.db.downloads().unwrap_or_default();
        let stale = prune_candidates(&downloads, &conn.server_id, &planned_ok, &seen);
        for d in stale {
            remove_unfinished(app, &d, "no longer in its rule's window").await;
        }
    }
    let mut enqueued = 0;
    for it in items {
        match ensure_download(app, &it).await {
            Ok(true) => enqueued += 1,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    "sync: enqueue {}/{} failed: {e:#}",
                    it.item_ref.server_id,
                    it.item_ref.rating_key
                );
                errors.push(format!(
                    "enqueue {}: {e:#}",
                    if it.title.is_empty() {
                        &it.item_ref.rating_key
                    } else {
                        &it.title
                    }
                ));
                if is_network_error(&e) {
                    network_failure(app, &conn.server_id, &e);
                    break;
                }
            }
        }
    }
    if enqueued > 0 {
        tracing::info!(
            "sync: enqueued {enqueued} item(s) from rules on {}",
            conn.server_name
        );
    }
    app.downloads.kick();
}

/// Make sure a planned item has a download. Existing downloads are left alone (their priority
/// may have been changed by the user); failed ones are re-enqueued at most every 30 min.
/// Returns true if enqueued now.
async fn ensure_download(app: &Arc<App>, it: &PlannedItem) -> Result<bool> {
    match app.db.download_for(&it.item_ref)? {
        Some(d)
            if d.state != DownloadState::Failed || now_ms() - d.updated_at < FAILED_RETRY_MS =>
        {
            Ok(false)
        }
        _ => {
            app.downloads
                .enqueue(app, &it.item_ref, Some(it.rule_id))
                .await?;
            Ok(true)
        }
    }
}

// ---------------------------------------------------------------- pruning

/// Unfinished rule downloads on `server_id` owned by a fully planned rule but no longer wanted
/// by any rule. Completed downloads (delete_watched policy) and manual ones (rule_id None) are
/// never candidates.
fn prune_candidates(
    downloads: &[Download],
    server_id: &str,
    planned_ok: &HashSet<i64>,
    wanted: &HashSet<ItemRef>,
) -> Vec<Download> {
    downloads
        .iter()
        .filter(|d| d.server_id == server_id && d.state != DownloadState::Completed)
        .filter(|d| d.rule_id.is_some_and(|id| planned_ok.contains(&id)))
        .filter(|d| {
            !wanted.contains(&ItemRef {
                server_id: d.server_id.clone(),
                rating_key: d.rating_key.clone(),
            })
        })
        .cloned()
        .collect()
}

/// Unfinished downloads of rules that are disabled or no longer exist.
fn orphan_candidates(downloads: &[Download], enabled_rules: &HashSet<i64>) -> Vec<Download> {
    downloads
        .iter()
        .filter(|d| d.state != DownloadState::Completed)
        .filter(|d| d.rule_id.is_some_and(|id| !enabled_rules.contains(&id)))
        .cloned()
        .collect()
}

/// The item is being played (recent progress reports, the player's current item, or a played
/// file that is still downloading): its files must not be deleted now.
fn in_use(app: &App, r: &ItemRef) -> bool {
    app.sync.is_playing(r)
        || app.downloads.is_watched(r)
        || app.player.status().playing.as_ref() == Some(r)
}

/// Remove an unfinished download (and its .part). Never touches completed downloads or the
/// item being played.
async fn remove_unfinished(app: &Arc<App>, d: &Download, why: &str) -> bool {
    // Re-check: it may have completed since the list was read.
    let Ok(Some(cur)) = app.db.download(d.id) else {
        return false;
    };
    let r = ItemRef {
        server_id: cur.server_id.clone(),
        rating_key: cur.rating_key.clone(),
    };
    if cur.state == DownloadState::Completed || in_use(app, &r) {
        return false;
    }
    match app.downloads.remove(app, cur.id, true).await {
        Ok(()) => {
            tracing::info!(
                "sync: removed unfinished download {}/{} ({why})",
                r.server_id,
                r.rating_key
            );
            true
        }
        Err(e) => {
            tracing::warn!("sync: removing download {} failed: {e:#}", cur.id);
            false
        }
    }
}

/// Remove the unfinished downloads of a rule (called before the rule is deleted).
pub(super) async fn remove_rule_downloads(app: &Arc<App>, rule_id: i64) -> Result<usize> {
    let mut n = 0;
    for d in app.db.downloads()? {
        if d.rule_id == Some(rule_id)
            && d.state != DownloadState::Completed
            && remove_unfinished(app, &d, "rule deleted").await
        {
            n += 1;
        }
    }
    Ok(n)
}

/// Fill missing `size_bytes` from item details (bounded concurrency, best effort).
pub(super) async fn fill_sizes(conn: &ServerConn, items: &mut [PlannedItem]) {
    use futures::StreamExt;
    let missing: Vec<(usize, String)> = items
        .iter()
        .enumerate()
        .filter(|(_, it)| it.size_bytes.is_none())
        .map(|(i, it)| (i, it.item_ref.rating_key.clone()))
        .collect();
    let sizes: Vec<(usize, Option<i64>)> =
        futures::stream::iter(missing.into_iter().map(|(i, k)| async move {
            let size = timed(conn.details(&k))
                .await
                .ok()
                .and_then(|d| d.item.part_size);
            (i, size)
        }))
        .buffer_unordered(4)
        .collect()
        .await;
    for (i, s) in sizes {
        items[i].size_bytes = s;
    }
}

// ---------------------------------------------------------------- cleanup

/// Delete watched rule downloads after `delete_after_hours`. Never deletes unwatched items,
/// items in progress (rewatch with resume point) or the item being played.
async fn cleanup(app: &Arc<App>) -> Result<()> {
    // Unfinished downloads of disabled / vanished rules (local decision, works offline).
    let enabled: HashSet<i64> = app
        .db
        .rules()?
        .into_iter()
        .filter(|r| r.enabled)
        .map(|r| r.id)
        .collect();
    for d in orphan_candidates(&app.db.downloads()?, &enabled) {
        remove_unfinished(app, &d, "rule disabled or removed").await;
    }
    let rules: HashMap<i64, Rule> = app
        .db
        .rules()?
        .into_iter()
        .filter(|r| r.enabled && r.delete_watched)
        .map(|r| (r.id, r))
        .collect();
    if rules.is_empty() {
        return Ok(());
    }
    let now = now_ms();
    for d in app.db.downloads()? {
        let Some(rule) = d.rule_id.and_then(|id| rules.get(&id)) else {
            continue;
        };
        let r = ItemRef {
            server_id: d.server_id.clone(),
            rating_key: d.rating_key.clone(),
        };
        let Some(ws) = app.db.watch_state(&r)? else {
            continue;
        };
        // Never while it plays (also while it is still downloading): deferred to a later pass.
        if !ws.watched || ws.view_offset_ms > 0 || in_use(app, &r) {
            continue;
        }
        let since = ws.last_viewed_at.unwrap_or(ws.local_updated_at);
        if now - since < rule.delete_after_hours.max(0) * 3_600_000 {
            continue;
        }
        let name = app
            .db
            .item(&r)
            .ok()
            .flatten()
            .map(|i| i.display_name())
            .unwrap_or_else(|| r.rating_key.clone());
        match app.downloads.remove(app, d.id, true).await {
            Ok(()) => {
                tracing::info!(
                    "sync: removed watched download {name} (rule '{}')",
                    rule.title
                );
                app.notice("info", format!("Removed watched: {name}"));
            }
            Err(e) => tracing::warn!("sync: removing {name} failed: {e:#}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dl(id: i64, rk: &str, state: DownloadState, rule: Option<i64>) -> Download {
        Download {
            id,
            server_id: "srv".into(),
            rating_key: rk.into(),
            state,
            priority: 0,
            bytes_done: 0,
            bytes_total: None,
            etag: None,
            last_modified: None,
            error: None,
            attempts: 0,
            rule_id: rule,
            created_at: 0,
            updated_at: 0,
            completed_at: None,
        }
    }
    fn r(k: &str) -> ItemRef {
        ItemRef {
            server_id: "srv".into(),
            rating_key: k.into(),
        }
    }

    #[tokio::test]
    async fn cleanup_defers_while_a_downloading_file_plays() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            crate::db::Db::open_in_memory().unwrap(),
            crate::app::Paths::for_dir(dir.path().to_path_buf()),
        )
        .unwrap();
        assert!(!in_use(&app, &r("9")));
        // Played while it downloads (no progress reported yet): never deleted meanwhile.
        app.downloads.watch(&app, &r("9"), 1, true);
        assert!(in_use(&app, &r("9")));
        app.downloads.unwatch_session(&app, 1);
        assert!(!in_use(&app, &r("9")));
    }

    #[test]
    fn prune_only_unfinished_rule_items_outside_window() {
        use DownloadState::*;
        let downloads = vec![
            dl(1, "e1", Completed, Some(1)), // completed: keep (delete_watched policy)
            dl(2, "e2", Downloading, Some(1)), // still wanted
            dl(3, "e3", Queued, Some(1)),    // keep_unwatched shrank: prune
            dl(4, "e4", Paused, None),       // manual: never
            dl(5, "e5", Failed, Some(2)),    // rule 2 not fully planned: keep
            dl(6, "e6", Queued, Some(3)),    // owned by rule 3 but wanted by another rule: keep
            dl(7, "e7", Queued, Some(1)),    // outside window: prune
        ];
        let planned_ok: HashSet<i64> = [1, 3].into_iter().collect();
        let wanted: HashSet<ItemRef> = [r("e2"), r("e6")].into_iter().collect();
        let ids: Vec<i64> = prune_candidates(&downloads, "srv", &planned_ok, &wanted)
            .iter()
            .map(|d| d.id)
            .collect();
        assert_eq!(ids, vec![3, 7]);
        // Other servers are untouched.
        assert!(prune_candidates(&downloads, "other", &planned_ok, &HashSet::new()).is_empty());
    }

    #[test]
    fn orphans_are_unfinished_downloads_of_disabled_rules() {
        use DownloadState::*;
        let downloads = vec![
            dl(1, "a", Queued, Some(1)),
            dl(2, "b", Completed, Some(1)),
            dl(3, "c", Queued, Some(2)),
            dl(4, "d", Queued, None),
        ];
        let enabled: HashSet<i64> = [2].into_iter().collect();
        let ids: Vec<i64> = orphan_candidates(&downloads, &enabled)
            .iter()
            .map(|d| d.id)
            .collect();
        assert_eq!(ids, vec![1]);
    }
}
