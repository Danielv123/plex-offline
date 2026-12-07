//! Pure conflict resolution between the local watch state and the state Plex reports.
//!
//! Rules (in order):
//! 1. No local row: adopt the remote state (not dirty).
//! 2. Local is *not* dirty: Plex is the source of truth. Adopt the remote state whenever any
//!    watch-relevant field differs (watched / view count / offset / last viewed). This also covers
//!    remote progress changes that did not bump `lastViewedAt`.
//! 3. Local is dirty (unpushed local change made at `local_updated_at`):
//!    - The remote only wins if it shows *evidence of a newer view*: `lastViewedAt` (converted
//!      from seconds to ms) strictly greater than our `local_updated_at`. Remote offset or count
//!      changes without a newer `lastViewedAt` never beat a pending local change ("latest action
//!      wins", and Plex's second granularity gives ties to the local side).
//!    - Exception when the remote is newer: if the local side holds a completed view the remote
//!      does not know about (`local.watched && local.view_count > remote.view_count`), that view is
//!      kept (it is a fact that happened offline) and pushed, while the newer remote resume point
//!      is adopted. Otherwise the remote state is adopted and the local change dropped (so a view
//!      that the remote already counted later is never counted twice).
//!    - Otherwise the local state wins and must be pushed.
use crate::model::{Millis, WatchState};
use crate::plex::RemoteWatch;

/// Plex reports `lastViewedAt` in seconds. Contract says ms; accept both defensively.
/// Anything below 10^11 is treated as seconds (10^11 ms = 1973, 10^11 s = year 5138).
pub fn ts_to_ms(v: i64) -> Millis {
    if v.abs() < 100_000_000_000 {
        v * 1000
    } else {
        v
    }
}

/// Result of merging one item.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Local and remote agree; nothing to do.
    Unchanged,
    /// Store this state (not dirty): the remote wins.
    Adopt(WatchState),
    /// Local wins: store this state (dirty, may equal the local one) and push it to Plex.
    Push(WatchState),
}

/// Convert a remote state to a local row.
pub fn from_remote(server_id: &str, remote: &RemoteWatch, now: Millis) -> WatchState {
    WatchState {
        server_id: server_id.to_string(),
        rating_key: remote.rating_key.clone(),
        view_offset_ms: remote.view_offset_ms.max(0),
        watched: remote.view_count > 0,
        view_count: remote.view_count.max(0),
        last_viewed_at: remote.last_viewed_at.map(ts_to_ms),
        local_updated_at: now,
        dirty: false,
    }
}

fn same_watch(a: &WatchState, b: &WatchState) -> bool {
    a.watched == b.watched
        && a.view_count == b.view_count
        && a.view_offset_ms == b.view_offset_ms
        && a.last_viewed_at == b.last_viewed_at
}

/// Merge the local state (if any) of an item on `server_id` with what Plex reports.
///
/// `unwatch_intent`: the user explicitly marked the item unwatched locally and that has not
/// been pushed yet. Only then may the local side lower Plex's watched flag / view count.
/// A local `watched == false` from mere playback progress is *not* an intent: it is usually just
/// stale (e.g. the item was watched on another device while we were offline), so when the
/// remote is watched the winning local state keeps `watched` and the larger view count.
pub fn merge(
    server_id: &str,
    local: Option<&WatchState>,
    remote: &RemoteWatch,
    now: Millis,
    unwatch_intent: bool,
) -> Decision {
    let adopted = from_remote(server_id, remote, now);
    let Some(local) = local else {
        return Decision::Adopt(adopted);
    };
    if !local.dirty {
        return if same_watch(local, &adopted) {
            Decision::Unchanged
        } else {
            Decision::Adopt(adopted)
        };
    }
    let remote_lva = remote.last_viewed_at.map(ts_to_ms);
    let remote_newer = matches!(remote_lva, Some(r) if r > local.local_updated_at);
    let mut ws = local.clone();
    if !remote_newer {
        if remote.view_count > 0 && !(unwatch_intent && !local.watched) {
            // Never lower the remote watched flag / view count without an explicit unwatch.
            ws.watched = true;
            ws.view_count = ws.view_count.max(remote.view_count);
        }
        return Decision::Push(ws);
    }
    if local.watched && local.view_count > remote.view_count {
        // Keep the unpushed offline view, take the newer remote resume point.
        ws.view_offset_ms = remote.view_offset_ms.max(0);
        ws.last_viewed_at = match (local.last_viewed_at, remote_lva) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        ws.dirty = true;
        return Decision::Push(ws);
    }
    Decision::Adopt(adopted)
}

/// Display helper (used outside sync) without access to the persisted unwatch intent: a dirty,
/// unwatched local state with no resume point is what an explicit "mark unwatched" produces,
/// so it is treated as one. Sync itself uses [`effective_with_intent`].
pub fn effective(
    server_id: &str,
    local: Option<&WatchState>,
    remote: Option<&RemoteWatch>,
    now: Millis,
) -> Option<WatchState> {
    let intent = local.is_some_and(|l| l.dirty && !l.watched && l.view_offset_ms == 0);
    effective_with_intent(server_id, local, remote, now, intent)
}

/// The state to use for planning: the local view merged with the remote one, without
/// touching the database (offline-watched episodes advance windows immediately).
pub fn effective_with_intent(
    server_id: &str,
    local: Option<&WatchState>,
    remote: Option<&RemoteWatch>,
    now: Millis,
    unwatch_intent: bool,
) -> Option<WatchState> {
    match (local, remote) {
        (None, None) => None,
        (Some(l), None) => Some(l.clone()),
        (l, Some(r)) => Some(match merge(server_id, l, r, now, unwatch_intent) {
            Decision::Unchanged => l.cloned().unwrap_or_else(|| from_remote(server_id, r, now)),
            Decision::Adopt(ws) | Decision::Push(ws) => ws,
        }),
    }
}

/// Plex ignores `/:/progress` (and timeline) offsets below about 60 s (verified live: 11 s and
/// 45 s ignored, 90 s stored). Smaller local offsets are not pushed: the push still counts as
/// done (dirty cleared), and the next pull adopts whatever Plex has, once, so there is no
/// re-push loop and no flapping. A < 60 s resume point is therefore not synced (same as Plex
/// clients).
pub const PLEX_MIN_PROGRESS_MS: i64 = 60_000;

/// What has to be sent to Plex to make it match a winning local state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PushPlan {
    pub scrobble: bool,
    pub unscrobble: bool,
    /// Resume point to set afterwards (None = leave as is).
    pub progress_ms: Option<i64>,
}

/// Decide the Plex calls for a winning local state given the current remote state.
///
/// - `unscrobble` only for an explicit user "mark unwatched" (`unwatch_intent`); it is the only
///   call that lowers Plex's view count. Plex's unscrobble also clears the resume point and
///   lastViewedAt, so a local resume point is set again afterwards (caller order: unscrobble,
///   scrobble, progress).
/// - `scrobble` only for a view the remote does not show yet; never lowers the count.
/// - progress only when >= [`PLEX_MIN_PROGRESS_MS`] and different from the remote (or after an
///   unscrobble/scrobble reset it). Plex keeps a viewOffset on watched items (rewatch).
///
/// `new_view_at`: time of a view counted by local playback that has not been pushed yet. It is
/// scrobbled if newer than the remote lastViewedAt, even when the local view count does not
/// exceed the remote one (local row created without knowing the remote count). After a
/// successful scrobble the remote lastViewedAt is newer than the view, so a retried push never
/// counts it twice.
pub fn push_plan(
    local: &WatchState,
    remote: Option<&RemoteWatch>,
    unwatch_intent: bool,
    new_view_at: Option<Millis>,
) -> PushPlan {
    let (r_count, r_offset, r_lva) = match remote {
        Some(r) => (
            r.view_count,
            r.view_offset_ms,
            r.last_viewed_at.map(ts_to_ms),
        ),
        None => (0, 0, None),
    };
    let remote_watched = r_count > 0;
    let mut p = PushPlan::default();
    if local.watched {
        let local_view_at = local.last_viewed_at.unwrap_or(local.local_updated_at);
        // Scrobble unless the remote already shows this (or a newer) view.
        let newer_than_remote = |t: Millis| r_lva.map_or(true, |r| r < t);
        p.scrobble = !remote_watched
            || new_view_at.is_some_and(newer_than_remote)
            || (local.view_count > r_count && newer_than_remote(local_view_at));
    } else if unwatch_intent {
        p.unscrobble = remote_watched || r_offset > 0;
    }
    let reset = p.scrobble || p.unscrobble;
    let off = local.view_offset_ms;
    if off >= PLEX_MIN_PROGRESS_MS && (reset || off != r_offset) {
        p.progress_ms = Some(off);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: &str = "srv";

    fn local(
        offset: i64,
        watched: bool,
        count: i64,
        lva: Option<Millis>,
        updated: Millis,
        dirty: bool,
    ) -> WatchState {
        WatchState {
            server_id: S.into(),
            rating_key: "1".into(),
            view_offset_ms: offset,
            watched,
            view_count: count,
            last_viewed_at: lva,
            local_updated_at: updated,
            dirty,
        }
    }
    fn remote(offset: i64, count: i64, lva_secs: Option<i64>) -> RemoteWatch {
        RemoteWatch {
            rating_key: "1".into(),
            view_offset_ms: offset,
            view_count: count,
            last_viewed_at: lva_secs,
            duration_ms: Some(1_000_000),
        }
    }

    #[test]
    fn seconds_are_converted() {
        assert_eq!(ts_to_ms(1_700_000_000), 1_700_000_000_000);
        assert_eq!(ts_to_ms(1_700_000_000_000), 1_700_000_000_000);
    }

    #[test]
    fn no_local_adopts_remote() {
        let d = merge(S, None, &remote(5000, 1, Some(1_700_000_000)), 42, false);
        match d {
            Decision::Adopt(ws) => {
                assert!(ws.watched);
                assert_eq!(ws.view_count, 1);
                assert_eq!(ws.view_offset_ms, 5000);
                assert_eq!(ws.last_viewed_at, Some(1_700_000_000_000));
                assert!(!ws.dirty);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn clean_local_equal_is_unchanged() {
        let l = local(5000, false, 0, Some(1_700_000_000_000), 1, false);
        assert_eq!(
            merge(
                S,
                Some(&l),
                &remote(5000, 0, Some(1_700_000_000)),
                99,
                false
            ),
            Decision::Unchanged
        );
    }

    #[test]
    fn clean_local_adopts_remote_progress_without_lva_change() {
        let l = local(5000, false, 0, Some(1_700_000_000_000), 1, false);
        match merge(
            S,
            Some(&l),
            &remote(9000, 0, Some(1_700_000_000)),
            99,
            false,
        ) {
            Decision::Adopt(ws) => assert_eq!(ws.view_offset_ms, 9000),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn clean_local_adopts_remote_unwatch() {
        let l = local(0, true, 2, Some(1_700_000_000_000), 1, false);
        match merge(S, Some(&l), &remote(0, 0, Some(1_700_000_000)), 99, false) {
            Decision::Adopt(ws) => {
                assert!(!ws.watched);
                assert_eq!(ws.view_count, 0)
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn dirty_local_newer_wins() {
        // Local change at 1_700_000_100 s, remote last viewed at 1_700_000_000 s.
        let l = local(
            120_000,
            false,
            0,
            Some(1_700_000_100_000),
            1_700_000_100_000,
            true,
        );
        assert_eq!(
            merge(
                S,
                Some(&l),
                &remote(30_000, 0, Some(1_700_000_000)),
                0,
                false
            ),
            Decision::Push(l)
        );
    }

    #[test]
    fn dirty_local_wins_against_remote_without_lva() {
        let l = local(0, true, 1, Some(5), 5, true);
        assert_eq!(
            merge(S, Some(&l), &remote(0, 0, None), 0, false),
            Decision::Push(l)
        );
    }

    #[test]
    fn dirty_local_wins_same_second_tie() {
        // Remote lva truncated to the same second as our local update: local wins.
        let l = local(
            10_000,
            false,
            0,
            Some(1_700_000_000_500),
            1_700_000_000_500,
            true,
        );
        assert!(matches!(
            merge(S, Some(&l), &remote(1, 0, Some(1_700_000_000)), 0, false),
            Decision::Push(_)
        ));
    }

    #[test]
    fn remote_progress_change_does_not_beat_dirty_local() {
        let l = local(
            10_000,
            false,
            0,
            Some(1_700_000_100_000),
            1_700_000_100_000,
            true,
        );
        // Remote offset changed but lastViewedAt is older than our change.
        assert!(matches!(
            merge(
                S,
                Some(&l),
                &remote(500_000, 0, Some(1_700_000_050)),
                0,
                false
            ),
            Decision::Push(_)
        ));
    }

    #[test]
    fn newer_remote_view_beats_dirty_local_no_double_count() {
        // Local watched offline (count 1 -> 2) but remote later counted a newer view too (count 2).
        let l = local(0, true, 2, Some(1_700_000_000_000), 1_700_000_000_000, true);
        match merge(S, Some(&l), &remote(0, 2, Some(1_700_000_500)), 7, false) {
            Decision::Adopt(ws) => {
                assert_eq!(ws.view_count, 2);
                assert!(!ws.dirty);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn newer_remote_unwatch_beats_older_local_progress() {
        let l = local(10_000, false, 0, None, 1_700_000_000_000, true);
        match merge(
            S,
            Some(&l),
            &remote(70_000, 0, Some(1_700_000_900)),
            7,
            false,
        ) {
            Decision::Adopt(ws) => assert_eq!(ws.view_offset_ms, 70_000),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn offline_view_kept_when_remote_newer_but_lacks_it() {
        // Watched offline at t=1000s; someone else started it on TV at t=2000s (5 min in).
        let l = local(0, true, 1, Some(1_000_000), 1_000_000, true);
        match merge(S, Some(&l), &remote(300_000, 0, Some(2000)), 7, false) {
            Decision::Push(ws) => {
                assert!(ws.watched);
                assert_eq!(ws.view_count, 1);
                assert_eq!(ws.view_offset_ms, 300_000);
                assert_eq!(ws.last_viewed_at, Some(2_000_000));
                assert!(ws.dirty);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn effective_prefers_dirty_local() {
        let l = local(0, true, 1, Some(1_700_000_100_000), 1_700_000_100_000, true);
        let e = effective_with_intent(
            S,
            Some(&l),
            Some(&remote(0, 0, Some(1_700_000_000))),
            0,
            false,
        )
        .unwrap();
        assert!(e.watched);
        let e = effective_with_intent(S, None, Some(&remote(0, 1, Some(1_700_000_000))), 0, false)
            .unwrap();
        assert!(e.watched);
    }

    fn plan(scrobble: bool, unscrobble: bool, progress_ms: Option<i64>) -> PushPlan {
        PushPlan {
            scrobble,
            unscrobble,
            progress_ms,
        }
    }

    #[test]
    fn push_plan_scrobbles_new_view() {
        let l = local(0, true, 1, Some(1_700_000_100_000), 1_700_000_100_000, true);
        let p = push_plan(
            &l,
            Some(&remote(30_000, 0, Some(1_700_000_000))),
            false,
            None,
        );
        assert_eq!(p, plan(true, false, None));
    }

    #[test]
    fn push_plan_no_double_scrobble() {
        let l = local(0, true, 1, Some(1_700_000_000_000), 1_700_000_000_000, true);
        assert!(!push_plan(&l, Some(&remote(0, 1, Some(1_700_000_200))), false, None).scrobble);
    }

    #[test]
    fn push_plan_rewatch_counts_again() {
        let l = local(0, true, 2, Some(1_700_000_900_000), 1_700_000_900_000, true);
        assert!(push_plan(&l, Some(&remote(0, 1, Some(1_700_000_000))), false, None).scrobble);
    }

    /// Reviewer scenario: synced while unwatched, watched fully on the TV while the laptop was
    /// offline, then 2 minutes played offline on the laptop. Must NOT unscrobble.
    #[test]
    fn offline_partial_play_of_item_watched_elsewhere_keeps_remote_watched() {
        let tv_watched_at_s = 1_700_000_000; // TV finished it
        let laptop_change = 1_700_000_500_000; // later, offline, 2 min in
        let l = local(120_000, false, 0, Some(laptop_change), laptop_change, true);
        let rem = remote(0, 1, Some(tv_watched_at_s));
        let ws = match merge(S, Some(&l), &rem, laptop_change + 10, false) {
            Decision::Push(ws) => ws,
            other => panic!("{other:?}"),
        };
        assert!(ws.watched, "stays watched");
        assert_eq!(ws.view_count, 1);
        assert_eq!(ws.view_offset_ms, 120_000);
        let p = push_plan(&ws, Some(&rem), false, None);
        // Rewatch in progress: only the resume point is pushed, count untouched.
        assert_eq!(p, plan(false, false, Some(120_000)));
        // The planner sees it as watched (no re-download).
        assert!(
            effective_with_intent(S, Some(&l), Some(&rem), 0, false)
                .unwrap()
                .watched
        );
        // Even the raw stale local state never produces an unscrobble without intent.
        assert!(!push_plan(&l, Some(&rem), false, None).unscrobble);
    }

    #[test]
    fn local_watched_never_lowers_remote_count() {
        // Local watched with count 1, remote already has 3 views (older lva).
        let l = local(0, true, 1, Some(1_700_000_900_000), 1_700_000_900_000, true);
        let rem = remote(0, 3, Some(1_700_000_000));
        let Decision::Push(ws) = merge(S, Some(&l), &rem, 0, false) else {
            panic!()
        };
        assert_eq!(ws.view_count, 3);
        let p = push_plan(&ws, Some(&rem), false, None);
        assert!(!p.unscrobble);
    }

    #[test]
    fn explicit_unwatch_still_unscrobbles() {
        let l = local(0, false, 0, None, 1_700_000_900_000, true);
        let rem = remote(0, 3, Some(1_700_000_000));
        let Decision::Push(ws) = merge(S, Some(&l), &rem, 0, true) else {
            panic!()
        };
        assert!(!ws.watched);
        assert_eq!(ws.view_count, 0);
        assert_eq!(
            push_plan(&ws, Some(&rem), true, None),
            plan(false, true, None)
        );
        assert!(
            !effective_with_intent(S, Some(&l), Some(&rem), 0, true)
                .unwrap()
                .watched
        );
        // Explicit unwatch, then 5 min played: unscrobble first, then progress.
        let l2 = local(300_000, false, 0, None, 1_700_000_900_000, true);
        assert_eq!(
            push_plan(&l2, Some(&rem), true, None),
            plan(false, true, Some(300_000))
        );
        // Explicit unwatch of an unwatched item with a remote resume point clears it.
        assert!(push_plan(&ws, Some(&remote(500_000, 0, Some(1))), true, None).unscrobble);
    }

    #[test]
    fn progress_push_rules() {
        let l = local(90_000, false, 0, None, 1, true);
        assert_eq!(
            push_plan(&l, Some(&remote(1000, 0, Some(1))), false, None),
            plan(false, false, Some(90_000))
        );
        // Same offset already remote: nothing.
        assert_eq!(
            push_plan(&l, Some(&remote(90_000, 0, Some(1))), false, None),
            PushPlan::default()
        );
        // Below Plex's ~60 s minimum: not pushed (dirty cleared; next pull adopts remote).
        let small = local(45_000, false, 0, None, 1, true);
        assert_eq!(
            push_plan(&small, Some(&remote(0, 0, None)), false, None),
            PushPlan::default()
        );
        let Decision::Adopt(a) = merge(
            S,
            Some(&WatchState {
                dirty: false,
                ..small.clone()
            }),
            &remote(0, 0, None),
            5,
            false,
        ) else {
            panic!()
        };
        assert_eq!(a.view_offset_ms, 0);
        // ...and after adoption it is stable (no flapping).
        assert_eq!(
            merge(S, Some(&a), &remote(0, 0, None), 6, false),
            Decision::Unchanged
        );
        // No unscrobble for a local offset reset without intent.
        let zero = local(0, false, 0, None, 1, true);
        assert_eq!(
            push_plan(&zero, Some(&remote(1000, 0, Some(1))), false, None),
            PushPlan::default()
        );
    }

    /// Streamed rewatch of an item already watched on Plex, with no local row and no cached
    /// remote state: local count ends equal to the remote count, but the view is still counted.
    #[test]
    fn rewatch_without_local_row_is_scrobbled_once() {
        let view_at = 1_700_000_900_000;
        let l = local(0, true, 1, Some(view_at), view_at, true);
        let rem = remote(0, 1, Some(1_700_000_000));
        let Decision::Push(ws) = merge(S, Some(&l), &rem, view_at + 1, false) else {
            panic!()
        };
        assert!(
            !push_plan(&ws, Some(&rem), false, None).scrobble,
            "count rule alone misses it"
        );
        assert!(push_plan(&ws, Some(&rem), false, Some(view_at)).scrobble);
        // Retried push after the scrobble already landed (remote lva now newer): no double count.
        let after = remote(0, 2, Some(1_700_000_905));
        assert!(!push_plan(&ws, Some(&after), false, Some(view_at)).scrobble);
        // Progress-only change on a watched item (no new view): no scrobble.
        let p = local(300_000, true, 1, Some(view_at), view_at, true);
        assert!(!push_plan(&p, Some(&rem), false, None).scrobble);
    }
}
