//! Pure rule-window computation: which episodes should be downloaded, in order.

/// One episode of a show with its effective (local merged with remote) watch state.
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeState {
    pub rating_key: String,
    pub season: i32,
    pub episode: i32,
    /// Fully watched (Plex viewCount > 0 / local watched flag).
    pub watched: bool,
    /// Resume point (in progress when > 0 and not watched).
    pub view_offset_ms: i64,
}

/// Sort episodes in (season, episode) order and drop specials (season 0) unless included.
/// `always_keep` keeps one specific episode even if it is a special (e.g. the On Deck item).
pub fn prepare(
    mut eps: Vec<EpisodeState>,
    include_specials: bool,
    always_keep: Option<&str>,
) -> Vec<EpisodeState> {
    eps.retain(|e| include_specials || e.season != 0 || Some(e.rating_key.as_str()) == always_keep);
    eps.sort_by_key(|e| (e.season, e.episode));
    eps
}

/// The next `keep` unwatched episodes, strictly in order, starting after the last watched
/// episode at or after `min_start` (index into `eps`, which must be `prepare`d).
///
/// Design: "after the last watched" (like Plex On Deck) rather than "first unwatched": if
/// someone watched S1E1-E5 and S1E8, the window starts at S1E9; skipped E6/E7 are not
/// downloaded. An in-progress episode (unwatched with a resume point) counts as unwatched, so
/// when it is the next one after the last watched it is the first item of the window.
/// A rewatch in progress (watched with offset) counts as watched.
///
/// Fallback: when nothing unwatched remains after the last watched episode (e.g. the finale or
/// the newest video of a channel was watched first) but earlier episodes are still unwatched,
/// the window starts at the earliest unwatched episode instead of being empty.
pub fn window_from(eps: &[EpisodeState], min_start: usize, keep: usize) -> Vec<String> {
    if keep == 0 || min_start >= eps.len() {
        return Vec::new();
    }
    let start = eps[min_start..]
        .iter()
        .rposition(|e| e.watched)
        .map(|i| min_start + i + 1)
        .unwrap_or(min_start);
    let pick = |from: usize| -> Vec<String> {
        eps[from..]
            .iter()
            .filter(|e| !e.watched)
            .take(keep)
            .map(|e| e.rating_key.clone())
            .collect()
    };
    let v = pick(start);
    if v.is_empty() && start > min_start {
        return pick(min_start);
    }
    v
}

/// Show rule window: next `keep` unwatched episodes of the whole show.
pub fn show_window(eps: Vec<EpisodeState>, keep: usize, include_specials: bool) -> Vec<String> {
    let eps = prepare(eps, include_specials, None);
    window_from(&eps, 0, keep)
}

/// On Deck window: the on-deck episode and the next `keep - 1` after it. If the on-deck episode
/// (or later ones) were already watched locally, the window advances past them.
/// Falls back to the show window when the on-deck episode is not in the list.
pub fn on_deck_window(
    eps: Vec<EpisodeState>,
    on_deck_key: &str,
    keep: usize,
    include_specials: bool,
) -> Vec<String> {
    let eps = prepare(eps, include_specials, Some(on_deck_key));
    match eps.iter().position(|e| e.rating_key == on_deck_key) {
        Some(i) => window_from(&eps, i, keep),
        None => window_from(&eps, 0, keep),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(season: i32, episode: i32, watched: bool, offset: i64) -> EpisodeState {
        EpisodeState {
            rating_key: format!("s{season}e{episode}"),
            season,
            episode,
            watched,
            view_offset_ms: offset,
        }
    }
    fn keys(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn falls_back_to_earliest_unwatched_when_last_episodes_watched() {
        let eps = vec![
            ep(1, 1, false, 0),
            ep(1, 2, false, 0),
            ep(1, 3, false, 0),
            ep(1, 4, true, 0),
        ];
        assert_eq!(show_window(eps, 2, false), keys(&["s1e1", "s1e2"]));
    }

    #[test]
    fn fresh_show_starts_at_first_episode_and_skips_specials() {
        let eps = vec![
            ep(0, 1, false, 0),
            ep(1, 1, false, 0),
            ep(1, 2, false, 0),
            ep(2, 1, false, 0),
        ];
        assert_eq!(
            show_window(eps.clone(), 3, false),
            keys(&["s1e1", "s1e2", "s2e1"])
        );
        assert_eq!(show_window(eps, 2, true), keys(&["s0e1", "s1e1"]));
    }

    #[test]
    fn order_is_strict_even_if_input_unsorted() {
        let eps = vec![
            ep(2, 1, false, 0),
            ep(1, 2, false, 0),
            ep(1, 10, false, 0),
            ep(1, 1, true, 0),
        ];
        assert_eq!(show_window(eps, 3, false), keys(&["s1e2", "s1e10", "s2e1"]));
    }

    #[test]
    fn starts_after_last_watched_crossing_seasons() {
        let eps = vec![
            ep(1, 1, true, 0),
            ep(1, 2, false, 0),
            ep(1, 3, true, 0),
            ep(2, 1, false, 0),
            ep(2, 2, false, 0),
        ];
        assert_eq!(show_window(eps, 5, false), keys(&["s2e1", "s2e2"]));
    }

    #[test]
    fn in_progress_episode_is_first() {
        let eps = vec![
            ep(1, 1, true, 0),
            ep(1, 2, false, 600_000),
            ep(1, 3, false, 0),
            ep(1, 4, false, 0),
        ];
        assert_eq!(show_window(eps, 2, false), keys(&["s1e2", "s1e3"]));
    }

    #[test]
    fn rewatch_in_progress_counts_as_watched() {
        let eps = vec![
            ep(1, 1, true, 0),
            ep(1, 2, true, 50_000),
            ep(1, 3, false, 0),
        ];
        assert_eq!(show_window(eps, 3, false), keys(&["s1e3"]));
    }

    #[test]
    fn watched_special_does_not_move_window_when_excluded() {
        let eps = vec![ep(0, 5, true, 0), ep(1, 1, false, 0), ep(1, 2, false, 0)];
        assert_eq!(show_window(eps, 1, false), keys(&["s1e1"]));
    }

    #[test]
    fn fully_watched_or_zero_keep_is_empty() {
        let eps = vec![ep(1, 1, true, 0), ep(1, 2, true, 0)];
        assert!(show_window(eps.clone(), 3, false).is_empty());
        let eps2 = vec![ep(1, 1, false, 0)];
        assert!(show_window(eps2, 0, false).is_empty());
    }

    #[test]
    fn on_deck_window_starts_at_on_deck_item() {
        // On Deck says s1e3 (e.g. user skipped e2); keep 2 -> e3, e4.
        let eps = vec![
            ep(1, 1, true, 0),
            ep(1, 2, false, 0),
            ep(1, 3, false, 0),
            ep(1, 4, false, 0),
            ep(1, 5, false, 0),
        ];
        assert_eq!(
            on_deck_window(eps, "s1e3", 2, false),
            keys(&["s1e3", "s1e4"])
        );
    }

    #[test]
    fn on_deck_window_advances_with_offline_watched() {
        let eps = vec![
            ep(1, 1, true, 0),
            ep(1, 2, true, 0),
            ep(1, 3, false, 0),
            ep(1, 4, false, 0),
        ];
        // Plex still says s1e2 is on deck, but it was watched offline.
        assert_eq!(
            on_deck_window(eps, "s1e2", 2, false),
            keys(&["s1e3", "s1e4"])
        );
    }

    #[test]
    fn on_deck_special_is_kept() {
        let eps = vec![ep(0, 1, false, 0), ep(1, 1, false, 0)];
        assert_eq!(
            on_deck_window(eps, "s0e1", 2, false),
            keys(&["s0e1", "s1e1"])
        );
    }
}
