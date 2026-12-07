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
pub fn merge(
    server_id: &str,
    local: Option<&WatchState>,
    remote: &RemoteWatch,
    now: Millis,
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
    if !remote_newer {
        return Decision::Push(local.clone());
    }
    if local.watched && local.view_count > remote.view_count {
        // Keep the unpushed offline view, take the newer remote resume point.
        let mut ws = local.clone();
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

/// The state to use for planning: the local view merged with the remote one, without
/// touching the database (offline-watched episodes advance windows immediately).
pub fn effective(
    server_id: &str,
    local: Option<&WatchState>,
    remote: Option<&RemoteWatch>,
    now: Millis,
) -> Option<WatchState> {
    match (local, remote) {
        (None, None) => None,
        (Some(l), None) => Some(l.clone()),
        (l, Some(r)) => Some(match merge(server_id, l, r, now) {
            Decision::Unchanged => l.cloned().unwrap_or_else(|| from_remote(server_id, r, now)),
            Decision::Adopt(ws) | Decision::Push(ws) => ws,
        }),
    }
}

/// What has to be sent to Plex to make it match a winning local state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PushPlan {
    pub scrobble: bool,
    pub unscrobble: bool,
    /// Resume point to set afterwards (None = leave as is).
    pub progress_ms: Option<i64>,
}

/// Decide the Plex calls for a winning local state given the current remote state.
pub fn push_plan(local: &WatchState, remote: Option<&RemoteWatch>) -> PushPlan {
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
        p.scrobble = !remote_watched
            || (local.view_count > r_count && r_lva.map_or(true, |r| r < local_view_at));
        if local.view_offset_ms > 0 && (p.scrobble || local.view_offset_ms != r_offset) {
            p.progress_ms = Some(local.view_offset_ms);
        }
    } else {
        // Plex /:/unscrobble clears viewCount, the resume point and lastViewedAt. It is used
        // for "unwatched" and to clear a remote resume point; a local resume point is then
        // set again afterwards (the caller runs unscrobble before progress).
        p.unscrobble = remote_watched || (local.view_offset_ms == 0 && r_offset > 0);
        if local.view_offset_ms > 0 && (p.unscrobble || local.view_offset_ms != r_offset) {
            p.progress_ms = Some(local.view_offset_ms);
        }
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
        let d = merge(S, None, &remote(5000, 1, Some(1_700_000_000)), 42);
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
            merge(S, Some(&l), &remote(5000, 0, Some(1_700_000_000)), 99),
            Decision::Unchanged
        );
    }

    #[test]
    fn clean_local_adopts_remote_progress_without_lva_change() {
        let l = local(5000, false, 0, Some(1_700_000_000_000), 1, false);
        match merge(S, Some(&l), &remote(9000, 0, Some(1_700_000_000)), 99) {
            Decision::Adopt(ws) => assert_eq!(ws.view_offset_ms, 9000),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn clean_local_adopts_remote_unwatch() {
        let l = local(0, true, 2, Some(1_700_000_000_000), 1, false);
        match merge(S, Some(&l), &remote(0, 0, Some(1_700_000_000)), 99) {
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
            merge(S, Some(&l), &remote(30_000, 0, Some(1_700_000_000)), 0),
            Decision::Push(l)
        );
    }

    #[test]
    fn dirty_local_wins_against_remote_without_lva() {
        let l = local(0, true, 1, Some(5), 5, true);
        assert_eq!(
            merge(S, Some(&l), &remote(0, 0, None), 0),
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
            merge(S, Some(&l), &remote(1, 0, Some(1_700_000_000)), 0),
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
            merge(S, Some(&l), &remote(500_000, 0, Some(1_700_000_050)), 0),
            Decision::Push(_)
        ));
    }

    #[test]
    fn newer_remote_view_beats_dirty_local_no_double_count() {
        // Local watched offline (count 1 -> 2) but remote later counted a newer view too (count 2).
        let l = local(0, true, 2, Some(1_700_000_000_000), 1_700_000_000_000, true);
        match merge(S, Some(&l), &remote(0, 2, Some(1_700_000_500)), 7) {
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
        match merge(S, Some(&l), &remote(70_000, 0, Some(1_700_000_900)), 7) {
            Decision::Adopt(ws) => assert_eq!(ws.view_offset_ms, 70_000),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn offline_view_kept_when_remote_newer_but_lacks_it() {
        // Watched offline at t=1000s; someone else started it on TV at t=2000s (5 min in).
        let l = local(0, true, 1, Some(1_000_000), 1_000_000, true);
        match merge(S, Some(&l), &remote(300_000, 0, Some(2000)), 7) {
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
        let e = effective(S, Some(&l), Some(&remote(0, 0, Some(1_700_000_000))), 0).unwrap();
        assert!(e.watched);
        let e = effective(S, None, Some(&remote(0, 1, Some(1_700_000_000))), 0).unwrap();
        assert!(e.watched);
    }

    #[test]
    fn push_plan_scrobbles_new_view() {
        let l = local(0, true, 1, Some(1_700_000_100_000), 1_700_000_100_000, true);
        let p = push_plan(&l, Some(&remote(30_000, 0, Some(1_700_000_000))));
        assert_eq!(
            p,
            PushPlan {
                scrobble: true,
                unscrobble: false,
                progress_ms: None
            }
        );
    }

    #[test]
    fn push_plan_no_double_scrobble() {
        let l = local(0, true, 1, Some(1_700_000_000_000), 1_700_000_000_000, true);
        let p = push_plan(&l, Some(&remote(0, 1, Some(1_700_000_200))));
        assert!(!p.scrobble);
    }

    #[test]
    fn push_plan_rewatch_counts_again() {
        let l = local(0, true, 2, Some(1_700_000_900_000), 1_700_000_900_000, true);
        assert!(push_plan(&l, Some(&remote(0, 1, Some(1_700_000_000)))).scrobble);
    }

    #[test]
    fn push_plan_unwatch_and_progress() {
        let l = local(0, false, 0, None, 1, true);
        assert_eq!(
            push_plan(&l, Some(&remote(0, 3, Some(1)))),
            PushPlan {
                scrobble: false,
                unscrobble: true,
                progress_ms: None
            }
        );
        let l = local(60_000, false, 0, None, 1, true);
        assert_eq!(
            push_plan(&l, Some(&remote(1000, 0, Some(1)))),
            PushPlan {
                scrobble: false,
                unscrobble: false,
                progress_ms: Some(60_000)
            }
        );
        // Offset reset locally clears the remote resume point.
        let l = local(0, false, 0, None, 1, true);
        assert!(push_plan(&l, Some(&remote(1000, 0, Some(1)))).unscrobble);
        // Unwatched with a resume point while the remote is watched: unscrobble (which also
        // clears the remote resume point and lastViewedAt) first, then set the progress.
        let l2 = local(60_000, false, 0, None, 1, true);
        assert_eq!(
            push_plan(&l2, Some(&remote(0, 2, Some(1)))),
            PushPlan {
                scrobble: false,
                unscrobble: true,
                progress_ms: Some(60_000)
            }
        );
        // Nothing to do.
        assert_eq!(
            push_plan(&l, Some(&remote(0, 0, None))),
            PushPlan::default()
        );
    }
}
