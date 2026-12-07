//! Bidirectional watch-state sync with Plex + download rules (planner) + cleanup.
//!
//! - `record_progress` / `record_stop` / `set_watched` update the local `WatchState` (dirty) and
//!   wake the push worker, which pushes when the server is reachable (backoff when offline).
//! - A periodic full run (start + every `sync_interval_secs` + `trigger()` + connectivity return):
//!   refresh servers (<= every 30 min), pull/merge/push watch states for locally known items, run
//!   the rule planner (enqueue in order, with priorities) and clean up watched rule downloads.
//! - Conflict resolution is the pure function [`merge::merge`]; window computation is the pure
//!   module [`window`].
mod engine;
pub mod merge;
pub mod window;

use crate::app::App;
use crate::model::{now_ms, AppEvent, ItemRef, Millis, WatchState};
use crate::plex::RemoteWatch;
use anyhow::Result;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

pub use engine::PlannedItem;

/// Throttle for opportunistic pushes while playing (pause/stop/watched push immediately).
const PLAYING_PUSH_EVERY: Duration = Duration::from_secs(60);
/// A playback session with no update for this long is considered finished.
const SESSION_STALE: Duration = Duration::from_secs(30 * 60);
/// An item counts as "being played" if it reported progress within this window.
const PLAYING_GRACE: Duration = Duration::from_secs(120);
/// Upper bound for "playing" reported by player events without a stop (crash safety).
const PLAYING_MAX: Duration = Duration::from_secs(6 * 3600);

/// Connectivity/health of one server as seen by the sync service.
#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub id: String,
    pub name: String,
    pub online: bool,
    pub last_checked: Millis,
    pub last_error: Option<String>,
}

/// Snapshot for the UI.
#[derive(Debug, Clone, Serialize, Default)]
pub struct SyncStatus {
    /// A full sync run is in progress.
    pub running: bool,
    pub last_sync_at: Option<Millis>,
    pub last_ok: Option<bool>,
    pub last_error: Option<String>,
    pub last_push_at: Option<Millis>,
    pub last_push_error: Option<String>,
    /// Unpushed local changes dropped because the item no longer exists on its server
    /// (since app start).
    pub dropped_missing: usize,
    /// Local watch-state changes not yet pushed to Plex.
    pub pending_pushes: usize,
    pub servers: Vec<ServerStatus>,
}

struct Session {
    /// The view of this playback session was already counted (watched threshold crossed).
    counted: bool,
    last_seen: Instant,
    last_push_request: Option<Instant>,
}

#[derive(Default)]
struct Inner {
    status: SyncStatus,
    servers: HashMap<String, ServerStatus>,
    sessions: HashMap<ItemRef, Session>,
    remote_cache: HashMap<ItemRef, RemoteWatch>,
    playing: Option<(ItemRef, Instant)>,
    last_server_refresh: Option<Instant>,
}

#[derive(Default)]
pub struct SyncService {
    trigger: Notify,
    push_notify: Notify,
    /// Serializes pull/merge/push so an item is never pushed twice concurrently.
    push_lock: tokio::sync::Mutex<()>,
    /// One full run at a time.
    run_lock: tokio::sync::Mutex<()>,
    /// Guards read-modify-write of watch_state rows (never held across await).
    ws_lock: Mutex<()>,
    inner: Mutex<Inner>,
}

enum ProgressKind {
    Playing,
    Paused,
    Stopped,
}

impl SyncService {
    pub fn new() -> Self {
        Self::default()
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn start(app: Arc<App>) {
        engine::spawn_all(app);
    }

    /// Trigger a full sync soon (pull + push + rules).
    pub fn trigger(&self) {
        self.trigger.notify_one();
    }

    /// Called by the player periodically and on stop. Updates local state (dirty) and
    /// pushes to Plex opportunistically when online.
    pub fn record_progress(
        &self,
        app: &Arc<App>,
        r: &ItemRef,
        offset_ms: i64,
        duration_ms: i64,
        paused: bool,
    ) -> Result<()> {
        self.apply_progress(
            app,
            r,
            offset_ms,
            duration_ms,
            if paused {
                ProgressKind::Paused
            } else {
                ProgressKind::Playing
            },
        )
    }

    /// Playback stopped (window closed / file ended).
    pub fn record_stop(
        &self,
        app: &Arc<App>,
        r: &ItemRef,
        offset_ms: i64,
        duration_ms: i64,
    ) -> Result<()> {
        self.apply_progress(app, r, offset_ms, duration_ms, ProgressKind::Stopped)
    }

    /// User marked watched / unwatched.
    pub fn set_watched(&self, app: &Arc<App>, r: &ItemRef, watched: bool) -> Result<()> {
        {
            let _g = self.ws_lock.lock().unwrap_or_else(|e| e.into_inner());
            let cur = app.db.watch_state(r)?;
            let mut ws = cur.clone().unwrap_or_else(|| self.seed_state(r));
            let now = now_ms();
            if watched {
                clear_unwatch_intent(&app.db, r);
                if !ws.watched {
                    ws.watched = true;
                    ws.view_count += 1;
                    ws.last_viewed_at = Some(now);
                }
                ws.view_offset_ms = 0;
            } else {
                ws.watched = false;
                ws.view_count = 0;
                ws.view_offset_ms = 0;
            }
            // An explicit "unwatched" is always recorded (the local copy may be stale while
            // Plex says watched); "watched" again on a watched item is a no-op (no double count).
            if watched && cur.as_ref().is_some_and(|c| same_fields(c, &ws)) {
                return Ok(());
            }
            ws.local_updated_at = bump_time(cur.as_ref(), now);
            ws.dirty = true;
            app.db.put_watch_state(&ws)?;
            if !watched {
                set_unwatch_intent(&app.db, r, ws.local_updated_at)?;
                clear_new_view(&app.db, r);
            }
        }
        app.emit(AppEvent::WatchStateChanged {
            server_id: r.server_id.clone(),
            rating_key: r.rating_key.clone(),
        });
        self.push_notify.notify_one();
        Ok(())
    }

    fn apply_progress(
        &self,
        app: &Arc<App>,
        r: &ItemRef,
        offset_ms: i64,
        duration_ms: i64,
        kind: ProgressKind,
    ) -> Result<()> {
        let mut threshold = app.settings().watched_threshold;
        if !(0.5..=1.0).contains(&threshold) {
            threshold = 0.9;
        }
        let crossed = duration_ms > 0 && offset_ms as f64 / duration_ms as f64 >= threshold;
        let mut push_now = !matches!(kind, ProgressKind::Playing);
        let counted_before;
        {
            let mut inner = self.inner();
            let now_i = Instant::now();
            let sess = inner.sessions.entry(r.clone()).or_insert(Session {
                counted: false,
                last_seen: now_i,
                last_push_request: None,
            });
            if now_i.duration_since(sess.last_seen) > SESSION_STALE {
                *sess = Session {
                    counted: false,
                    last_seen: now_i,
                    last_push_request: None,
                };
            }
            sess.last_seen = now_i;
            counted_before = sess.counted;
            if crossed {
                sess.counted = true;
            }
            if !push_now
                && sess
                    .last_push_request
                    .is_none_or(|t| now_i.duration_since(t) >= PLAYING_PUSH_EVERY)
            {
                push_now = true;
            }
            if push_now {
                sess.last_push_request = Some(now_i);
            }
            if matches!(kind, ProgressKind::Stopped) {
                inner.sessions.remove(r);
                if inner.playing.as_ref().is_some_and(|(p, _)| p == r) {
                    inner.playing = None;
                }
            } else {
                inner.playing = Some((r.clone(), now_i));
            }
        }
        if counted_before {
            // This viewing was already counted; later positions (credits) don't change state.
            return Ok(());
        }
        {
            let _g = self.ws_lock.lock().unwrap_or_else(|e| e.into_inner());
            let cur = app.db.watch_state(r)?;
            let mut ws = cur.clone().unwrap_or_else(|| self.seed_state(r));
            if crossed {
                clear_unwatch_intent(&app.db, r);
                // Mark this as a new view so it is scrobbled even if the local count could
                // not be seeded from the remote count (see `push_plan`).
                set_new_view(&app.db, r, now_ms())?;
                ws.watched = true;
                ws.view_count += 1;
                ws.view_offset_ms = 0;
                push_now = true;
            } else {
                ws.view_offset_ms = offset_ms.max(0);
            }
            if !crossed && cur.as_ref().is_some_and(|c| same_fields(c, &ws)) {
                // e.g. repeated pause reports at the same position
                if push_now && ws.dirty {
                    self.push_notify.notify_one();
                }
                return Ok(());
            }
            let now = now_ms();
            ws.last_viewed_at = Some(now);
            ws.local_updated_at = bump_time(cur.as_ref(), now);
            ws.dirty = true;
            app.db.put_watch_state(&ws)?;
        }
        app.emit(AppEvent::WatchStateChanged {
            server_id: r.server_id.clone(),
            rating_key: r.rating_key.clone(),
        });
        if push_now {
            self.push_notify.notify_one();
        }
        Ok(())
    }

    /// First local row for an item: start from the best-known remote state (memory cache) so a
    /// view counted during playback lands above the remote view count.
    fn seed_state(&self, r: &ItemRef) -> WatchState {
        match self.remote_watch(r) {
            Some(rem) => merge::from_remote(&r.server_id, &rem, 0),
            None => empty_state(r),
        }
    }

    /// Status snapshot for the UI.
    pub fn status(&self, app: &App) -> SyncStatus {
        let mut s = {
            let inner = self.inner();
            let mut s = inner.status.clone();
            s.servers = inner.servers.values().cloned().collect();
            s
        };
        s.servers.sort_by(|a, b| a.name.cmp(&b.name));
        s.pending_pushes = app.db.dirty_watch_states().map(|v| v.len()).unwrap_or(0);
        s
    }

    /// Whether a server answered on the last attempt (None = not tried yet).
    pub fn server_online(&self, server_id: &str) -> Option<bool> {
        self.inner().servers.get(server_id).map(|s| s.online)
    }

    /// Last known remote watch state of an item seen during sync (also for items that are
    /// not downloaded, e.g. episodes shown by rules). Memory only.
    pub fn remote_watch(&self, r: &ItemRef) -> Option<RemoteWatch> {
        self.inner().remote_cache.get(r).cloned()
    }

    /// Effective watch state for display: local merged with the last known remote state.
    #[allow(dead_code)]
    pub fn effective_watch(&self, app: &App, r: &ItemRef) -> Option<WatchState> {
        let local = app.db.watch_state(r).ok().flatten();
        let remote = self.remote_watch(r);
        merge::effective_with_intent(
            &r.server_id,
            local.as_ref(),
            remote.as_ref(),
            now_ms(),
            has_unwatch_intent(&app.db, r),
        )
    }

    /// True while the item is being played (never delete it).
    pub fn is_playing(&self, r: &ItemRef) -> bool {
        // TODO: ask app.player directly once Player exposes the current item.
        let inner = self.inner();
        if inner
            .playing
            .as_ref()
            .is_some_and(|(p, t)| p == r && t.elapsed() < PLAYING_MAX)
        {
            return true;
        }
        inner
            .sessions
            .get(r)
            .is_some_and(|s| s.last_seen.elapsed() < PLAYING_GRACE)
    }

    /// Compute (without enqueuing) what a rule wants downloaded, in order, with sizes.
    /// Works for unsaved rules (`id` 0): only server, kind, target and window settings are used.
    pub async fn preview_rule(
        &self,
        app: &Arc<App>,
        rule: &crate::model::Rule,
    ) -> Result<Vec<PlannedItem>> {
        let conn = app.plex.connect(&rule.server_id).await?;
        let mut cache = HashMap::new();
        let mut items = engine::plan_rule(app, &conn, rule, &mut cache).await?;
        engine::fill_sizes(&conn, &mut items).await;
        Ok(items)
    }

    /// Call BEFORE deleting a rule row: removes the rule's unfinished downloads (and their
    /// .part files). Completed downloads are kept (they become manual once `db.delete_rule`
    /// clears their rule_id). Returns the number removed.
    pub async fn on_rule_deleted(&self, app: &Arc<App>, rule_id: i64) -> Result<usize> {
        engine::remove_rule_downloads(app, rule_id).await
    }
}

// ----- explicit "mark unwatched" intent -----
//
// Only an explicit user unwatch may lower Plex's watched flag / view count (unscrobble). The
// intent is persisted in kv (survives restarts while offline), set by `set_watched(false)`,
// cleared by watched-again, by a successful push, or when a newer remote state is adopted.

pub(crate) fn unwatch_key(r: &ItemRef) -> String {
    format!("sync.unwatch.{}.{}", r.server_id, r.rating_key)
}

pub(crate) fn has_unwatch_intent(db: &crate::db::Db, r: &ItemRef) -> bool {
    db.kv_get(&unwatch_key(r)).ok().flatten().is_some()
}

fn set_unwatch_intent(db: &crate::db::Db, r: &ItemRef, at: Millis) -> Result<()> {
    db.kv_set(&unwatch_key(r), &at.to_string())
}

pub(crate) fn clear_unwatch_intent(db: &crate::db::Db, r: &ItemRef) {
    if let Err(e) = db.kv_delete(&unwatch_key(r)) {
        tracing::warn!("sync: clearing unwatch intent failed: {e:#}");
    }
}

// ----- "new view recorded locally" marker -----
//
// Set when playback crosses the watched threshold (value = time of that view). `push_plan`
// scrobbles when this view is newer than the remote lastViewedAt, so a rewatch is counted even
// when the local row was created without knowing the remote count. Cleared after a successful
// push (no double count: after the scrobble the remote lastViewedAt is newer than the view).

pub(crate) fn new_view_key(r: &ItemRef) -> String {
    format!("sync.newview.{}.{}", r.server_id, r.rating_key)
}

pub(crate) fn new_view_at(db: &crate::db::Db, r: &ItemRef) -> Option<Millis> {
    db.kv_get(&new_view_key(r))
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
}

fn set_new_view(db: &crate::db::Db, r: &ItemRef, at: Millis) -> Result<()> {
    db.kv_set(&new_view_key(r), &at.to_string())
}

pub(crate) fn clear_new_view(db: &crate::db::Db, r: &ItemRef) {
    if let Err(e) = db.kv_delete(&new_view_key(r)) {
        tracing::warn!("sync: clearing new-view marker failed: {e:#}");
    }
}

fn empty_state(r: &ItemRef) -> WatchState {
    WatchState {
        server_id: r.server_id.clone(),
        rating_key: r.rating_key.clone(),
        view_offset_ms: 0,
        watched: false,
        view_count: 0,
        last_viewed_at: None,
        local_updated_at: 0,
        dirty: false,
    }
}

fn same_fields(a: &WatchState, b: &WatchState) -> bool {
    a.watched == b.watched && a.view_count == b.view_count && a.view_offset_ms == b.view_offset_ms
}

/// Strictly increasing local_updated_at so `clear_dirty(as_of)` never drops a newer change.
fn bump_time(cur: Option<&WatchState>, now: Millis) -> Millis {
    match cur {
        Some(c) if c.local_updated_at >= now => c.local_updated_at + 1,
        _ => now,
    }
}

#[cfg(test)]
mod tests;
