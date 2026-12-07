//! Pure player logic: resume offsets, next-episode selection, language options.
use crate::model::{Item, ItemKind, Subtitle, WatchState};

/// Offsets this close to the end (fraction of duration) restart from the beginning.
const NEAR_END_FRACTION: f64 = 0.98;

/// Where to start playback (ms). 0 when starting over.
pub fn resume_offset_ms(
    ws: Option<&WatchState>,
    duration_ms: Option<i64>,
    from_start: bool,
) -> i64 {
    let Some(ws) = ws else { return 0 };
    if from_start || ws.watched || ws.view_offset_ms <= 0 {
        return 0;
    }
    if let Some(d) = duration_ms.filter(|d| *d > 0) {
        if ws.view_offset_ms as f64 >= d as f64 * NEAR_END_FRACTION {
            return 0;
        }
    }
    ws.view_offset_ms
}

fn episode_key(i: &Item) -> (i32, i32) {
    (i.season_index.unwrap_or(0), i.episode_index.unwrap_or(0))
}

/// The next downloaded episode after `current` in (season, episode) order.
/// `exists` checks that a local file is really there.
pub fn next_episode<'a>(
    items: &'a [Item],
    current: &Item,
    exists: impl Fn(&str) -> bool,
) -> Option<&'a Item> {
    if current.kind != ItemKind::Episode {
        return None;
    }
    let cur = episode_key(current);
    items
        .iter()
        .filter(|i| i.kind == ItemKind::Episode && i.rating_key != current.rating_key)
        .filter(|i| episode_key(i) > cur)
        .filter(|i| i.local_path.as_deref().is_some_and(&exists))
        .min_by_key(|i| episode_key(i))
}

/// "S01E03 - Title" for OSD messages.
pub fn short_episode_name(i: &Item) -> String {
    match i.kind {
        ItemKind::Episode => format!(
            "S{:02}E{:02} - {}",
            i.season_index.unwrap_or(0),
            i.episode_index.unwrap_or(0),
            i.title
        ),
        ItemKind::Movie => i.title.clone(),
    }
}

/// Groups of equivalent language codes (ISO 639-1, 639-2/B, 639-2/T, common aliases).
const LANG_GROUPS: &[&[&str]] = &[
    &["en", "eng"],
    &["no", "nor", "nb", "nob", "nn", "nno"],
    &["sv", "swe"],
    &["da", "dan"],
    &["de", "ger", "deu"],
    &["fr", "fre", "fra"],
    &["es", "spa"],
    &["it", "ita"],
    &["nl", "dut", "nld"],
    &["fi", "fin"],
    &["pt", "por"],
    &["ru", "rus"],
    &["ja", "jpn"],
    &["zh", "chi", "zho"],
    &["ko", "kor"],
    &["pl", "pol"],
    &["cs", "cze", "ces"],
    &["el", "gre", "ell"],
    &["he", "heb"],
    &["ar", "ara"],
    &["tr", "tur"],
    &["hu", "hun"],
    &["ro", "rum", "ron"],
    &["is", "ice", "isl"],
    &["uk", "ukr"],
    &["hi", "hin"],
    &["th", "tha"],
    &["vi", "vie"],
    &["id", "ind"],
    &["et", "est"],
    &["lv", "lav"],
    &["lt", "lit"],
    &["hr", "hrv"],
    &["sr", "srp"],
    &["sk", "slo", "slk"],
    &["sl", "slv"],
    &["bg", "bul"],
];

/// The code itself followed by its equivalent codes (lowercase, no duplicates).
pub fn lang_variants(code: &str) -> Vec<String> {
    let c = code.trim().to_ascii_lowercase();
    if c.is_empty() {
        return vec![];
    }
    let mut out = vec![c.clone()];
    if let Some(g) = LANG_GROUPS.iter().find(|g| g.contains(&c.as_str())) {
        for v in g.iter() {
            if !out.iter().any(|o| o == v) {
                out.push(v.to_string());
            }
        }
    }
    out
}

/// Value for mpv's `slang` / `alang`: preferences in order, each with its variants.
pub fn lang_option(prefs: &[String]) -> String {
    let mut out: Vec<String> = Vec::new();
    for p in prefs {
        for v in lang_variants(p) {
            if !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out.join(",")
}

/// Index into `prefs` of the best matching preference, if any.
pub fn lang_rank(lang: Option<&str>, prefs: &[String]) -> Option<usize> {
    let lang = lang?.trim().to_ascii_lowercase();
    if lang.is_empty() {
        return None;
    }
    prefs.iter().position(|p| lang_variants(p).contains(&lang))
}

/// Pick which sidecar subtitle (index into `subs`) should be selected when mpv selected none:
/// best language preference first, then regular over SDH over forced.
pub fn pick_subtitle(subs: &[Subtitle], prefs: &[String]) -> Option<usize> {
    subs.iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let rank = lang_rank(s.language.as_deref(), prefs)?;
            let kind = if s.forced {
                2
            } else if s.hearing_impaired {
                1
            } else {
                0
            };
            Some(((rank, kind, i), i))
        })
        .min_by_key(|(k, _)| *k)
        .map(|(_, i)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(key: &str, s: i32, e: i32, local: bool) -> Item {
        Item {
            server_id: "srv".into(),
            rating_key: key.into(),
            kind: ItemKind::Episode,
            title: format!("Ep {key}"),
            year: None,
            summary: None,
            duration_ms: Some(1_000_000),
            thumb: None,
            show_title: Some("Show".into()),
            show_rating_key: Some("show".into()),
            season_index: Some(s),
            episode_index: Some(e),
            part_key: None,
            part_size: None,
            container: None,
            local_path: local.then(|| format!("C:/media/{key}.mkv")),
            local_thumb: None,
            updated_at: 0,
        }
    }

    fn ws(offset: i64, watched: bool) -> WatchState {
        WatchState {
            server_id: "srv".into(),
            rating_key: "1".into(),
            view_offset_ms: offset,
            watched,
            view_count: 0,
            last_viewed_at: None,
            local_updated_at: 0,
            dirty: false,
        }
    }

    #[test]
    fn resume_offsets() {
        assert_eq!(resume_offset_ms(None, Some(1000), false), 0);
        assert_eq!(
            resume_offset_ms(Some(&ws(500, false)), Some(1000), false),
            500
        );
        assert_eq!(resume_offset_ms(Some(&ws(500, false)), Some(1000), true), 0);
        assert_eq!(resume_offset_ms(Some(&ws(500, true)), Some(1000), false), 0);
        // within the last 2%: start over
        assert_eq!(
            resume_offset_ms(Some(&ws(985, false)), Some(1000), false),
            0
        );
        assert_eq!(
            resume_offset_ms(Some(&ws(979, false)), Some(1000), false),
            979
        );
        // unknown duration: trust the offset
        assert_eq!(resume_offset_ms(Some(&ws(123, false)), None, false), 123);
        assert_eq!(resume_offset_ms(Some(&ws(-5, false)), None, false), 0);
    }

    #[test]
    fn next_episode_in_order_skipping_missing() {
        let items = vec![
            ep("s0e1", 0, 1, true),
            ep("a", 1, 1, true),
            ep("b", 1, 2, false),
            ep("d", 2, 1, true),
            ep("c", 1, 3, true),
        ];
        let all = |_: &str| true;
        assert_eq!(
            next_episode(&items, &items[1], all).unwrap().rating_key,
            "c"
        );
        assert_eq!(
            next_episode(&items, &items[4], all).unwrap().rating_key,
            "d"
        );
        assert!(next_episode(&items, &items[3], all).is_none());
        // specials continue into season 1
        assert_eq!(
            next_episode(&items, &items[0], all).unwrap().rating_key,
            "a"
        );
        // missing file on disk is skipped
        let not_c = |p: &str| !p.contains("/c.mkv");
        assert_eq!(
            next_episode(&items, &items[1], not_c).unwrap().rating_key,
            "d"
        );
        // movies never autoplay
        let mut m = ep("m", 1, 1, true);
        m.kind = ItemKind::Movie;
        assert!(next_episode(&items, &m, all).is_none());
    }

    #[test]
    fn language_options() {
        assert_eq!(lang_variants("EN"), vec!["en", "eng"]);
        assert_eq!(lang_variants("ger"), vec!["ger", "de", "deu"]);
        assert_eq!(lang_variants("xx"), vec!["xx"]);
        assert!(lang_variants(" ").is_empty());
        let prefs = vec!["en".to_string(), "no".to_string()];
        assert_eq!(lang_option(&prefs), "en,eng,no,nor,nb,nob,nn,nno");
        assert_eq!(lang_option(&[]), "");
        assert_eq!(lang_rank(Some("nob"), &prefs), Some(1));
        assert_eq!(lang_rank(Some("eng"), &prefs), Some(0));
        assert_eq!(lang_rank(Some("swe"), &prefs), None);
        assert_eq!(lang_rank(None, &prefs), None);
    }

    #[test]
    fn subtitle_pick() {
        let sub = |lang: &str, forced: bool, hi: bool| Subtitle {
            id: 0,
            server_id: "s".into(),
            rating_key: "1".into(),
            language: Some(lang.into()),
            codec: None,
            source: "manual".into(),
            forced,
            hearing_impaired: hi,
            title: None,
            local_path: "x.srt".into(),
            created_at: 0,
        };
        let prefs = vec!["no".to_string(), "en".to_string()];
        let subs = vec![
            sub("eng", false, false),
            sub("nor", true, false),
            sub("nor", false, true),
        ];
        assert_eq!(pick_subtitle(&subs, &prefs), Some(2));
        assert_eq!(pick_subtitle(&subs[..2], &prefs), Some(1));
        assert_eq!(pick_subtitle(&[sub("swe", false, false)], &prefs), None);
    }
}
