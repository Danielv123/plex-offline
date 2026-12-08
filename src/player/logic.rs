//! Pure player logic: resume offsets, next-episode selection, language options, stream
//! URLs and per-file mpv properties.
use crate::model::{Item, ItemKind, Subtitle, WatchState};
use crate::plex::StreamInfo;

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

/// The episode after `current` in a server episode list (strict (season, episode) order).
pub fn next_entry<'a>(
    eps: &'a [crate::plex::Entry],
    current: &Item,
) -> Option<&'a crate::plex::Entry> {
    let cur = episode_key(current);
    eps.iter()
        .filter(|e| e.kind == "episode" && e.rating_key != current.rating_key)
        .filter_map(|e| Some(((e.season_index?, e.episode_index?), e)))
        .filter(|(k, _)| *k > cur)
        .min_by_key(|(k, _)| *k)
        .map(|(_, e)| e)
}

/// For offline autoplay: the next downloaded episode, plus the immediate successor in order if
/// that one was skipped because it isn't downloaded.
pub fn offline_next<'a>(
    items: &'a [Item],
    current: &Item,
    exists: impl Fn(&str) -> bool,
) -> Option<(&'a Item, Option<&'a Item>)> {
    let next = next_episode(items, current, &exists)?;
    let cur = episode_key(current);
    let skipped = items
        .iter()
        .filter(|i| i.kind == ItemKind::Episode && i.rating_key != current.rating_key)
        .filter(|i| episode_key(i) > cur)
        .min_by_key(|i| episode_key(i))
        .filter(|s| s.rating_key != next.rating_key);
    Some((next, skipped))
}

/// Slack at the end within which an end-of-file counts as the real end (credits, rounding).
const END_SLACK_MS: i64 = 10_000;

/// Did an end-of-file really reach the end, or did the file/connection end early?
/// `dur_ms` is the expected full duration (0 = unknown: trust the EOF).
pub fn reached_real_end(pos_ms: i64, dur_ms: i64, watched_threshold: f64) -> bool {
    if dur_ms <= 0 {
        return true;
    }
    pos_ms >= dur_ms - END_SLACK_MS || pos_ms as f64 / dur_ms as f64 >= watched_threshold
}

/// "m:ss" or "h:mm:ss".
pub fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// "S01E04".
pub fn episode_code(i: &Item) -> String {
    format!(
        "S{:02}E{:02}",
        i.season_index.unwrap_or(0),
        i.episode_index.unwrap_or(0)
    )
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
pub fn pick_subtitle(subs: &[SubSpec], prefs: &[String]) -> Option<usize> {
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

/// Where a request's media comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Local,
    Stream,
}

impl Source {
    pub fn as_str(&self) -> &'static str {
        match self {
            Source::Local => "local",
            Source::Stream => "stream",
        }
    }
}

/// An external subtitle to add with `sub-add`: a local file or a URL on the Plex server.
#[derive(Debug, Clone, PartialEq)]
pub struct SubSpec {
    pub url: String,
    pub title: Option<String>,
    pub language: Option<String>,
    pub forced: bool,
    pub hearing_impaired: bool,
    /// Format as Plex/our db knows it ("srt", "ass", "vtt", ...), if known.
    pub codec: Option<String>,
}

impl SubSpec {
    pub fn is_remote(&self) -> bool {
        self.url.starts_with("http://") || self.url.starts_with("https://")
    }

    pub fn from_local(s: &Subtitle) -> SubSpec {
        SubSpec {
            url: s.local_path.clone(),
            title: s.title.clone(),
            language: s.language.clone(),
            forced: s.forced,
            hearing_impaired: s.hearing_impaired,
            codec: s.codec.clone(),
        }
    }

    /// Track title shown in mpv's menu.
    pub fn display_title(&self) -> String {
        let mut t = self
            .title
            .clone()
            .or_else(|| self.language.clone())
            .unwrap_or_else(|| "External".into());
        if self.forced && !t.to_lowercase().contains("forced") {
            t.push_str(" (forced)");
        }
        if self.hearing_impaired && !t.to_lowercase().contains("sdh") {
            t.push_str(" (SDH)");
        }
        t
    }
}

/// Join the server base URL and a server path.
pub fn server_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

/// URL mpv streams the original file from (`download=0`: no "download" accounting on the server).
pub fn stream_url(base: &str, part_key: &str) -> String {
    let sep = if part_key.contains('?') { '&' } else { '?' };
    format!("{}{sep}download=0", server_url(base, part_key))
}

/// Plex sidecar subtitle streams (those with a `key`) as URLs on the server.
pub fn plex_sub_specs(base: &str, streams: &[StreamInfo]) -> Vec<SubSpec> {
    streams
        .iter()
        .filter(|s| s.stream_type == 3)
        .filter_map(|s| {
            let key = s.key.as_deref()?;
            Some(SubSpec {
                url: server_url(base, key),
                title: s.display_title.clone().or_else(|| s.title.clone()),
                language: s.language_code.clone(),
                forced: s.forced,
                hearing_impaired: s.hearing_impaired,
                codec: s.codec.clone(),
            })
        })
        .collect()
}

/// Value of mpv's `http-header-fields` (comma-separated list) for authenticated requests.
pub fn http_header_fields(token: &str, client_id: &str, product: &str) -> String {
    // Commas separate list entries; strip them (and newlines) from values to keep the list intact.
    let clean = |v: &str| v.replace([',', '\r', '\n'], "");
    format!(
        "X-Plex-Token: {},X-Plex-Client-Identifier: {},X-Plex-Product: {}",
        clean(token),
        clean(client_id),
        clean(product)
    )
}

/// mpv properties set before each `loadfile`. Every load sets the same keys so nothing leaks
/// from a stream into a following local file (e.g. the token header) or vice versa.
pub fn load_props(source: Source, headers: Option<&str>) -> Vec<(String, String)> {
    let kv = |k: &str, v: &str| (k.to_string(), v.to_string());
    match source {
        Source::Stream => vec![
            kv("http-header-fields", headers.unwrap_or("")),
            kv("cache", "yes"),
            kv("demuxer-max-bytes", "512MiB"),
            kv("demuxer-readahead-secs", "60"),
            kv("network-timeout", "30"),
            kv(
                "stream-lavf-o",
                "reconnect=1,reconnect_streamed=1,reconnect_delay_max=10",
            ),
        ],
        Source::Local => vec![
            kv("http-header-fields", ""),
            kv("cache", "auto"),
            kv("demuxer-max-bytes", "150MiB"),
            kv("demuxer-readahead-secs", "1"),
            kv("network-timeout", "60"),
            kv("stream-lavf-o", ""),
        ],
    }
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
        let sub = |lang: &str, forced: bool, hi: bool| SubSpec {
            url: "x.srt".into(),
            title: None,
            language: Some(lang.into()),
            forced,
            hearing_impaired: hi,
            codec: None,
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

    #[test]
    fn stream_urls_and_props() {
        assert_eq!(
            stream_url("http://h:32400/", "/library/parts/1/2/file.mkv"),
            "http://h:32400/library/parts/1/2/file.mkv?download=0"
        );
        assert_eq!(
            stream_url("http://h", "/p?x=1"),
            "http://h/p?x=1&download=0"
        );
        assert_eq!(
            server_url("http://h/", "library/streams/5"),
            "http://h/library/streams/5"
        );
        let h = http_header_fields("to,ken", "cid", "Plex Offline");
        assert_eq!(
            h,
            "X-Plex-Token: token,X-Plex-Client-Identifier: cid,X-Plex-Product: Plex Offline"
        );
        let s = load_props(Source::Stream, Some(&h));
        let l = load_props(Source::Local, None);
        let get =
            |v: &[(String, String)], k: &str| v.iter().find(|(n, _)| n == k).unwrap().1.clone();
        assert_eq!(get(&s, "http-header-fields"), h);
        assert_eq!(get(&s, "cache"), "yes");
        assert_eq!(get(&s, "demuxer-max-bytes"), "512MiB");
        assert!(get(&s, "stream-lavf-o").contains("reconnect_streamed=1"));
        // Local loads reset every key a stream sets (no token leaks into later loads).
        let keys = |v: &[(String, String)]| v.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
        assert_eq!(keys(&s), keys(&l));
        assert_eq!(get(&l, "http-header-fields"), "");
    }

    #[test]
    fn plex_sidecar_subs() {
        let st = |id: i64, ty: i32, key: Option<&str>| StreamInfo {
            id,
            stream_type: ty,
            codec: Some("srt".into()),
            language_code: Some("eng".into()),
            display_title: Some("English (SRT External)".into()),
            title: None,
            forced: false,
            hearing_impaired: id == 3,
            key: key.map(String::from),
            selected: false,
        };
        let streams = vec![
            st(1, 1, None),
            st(2, 3, None), // embedded: in the file already
            st(3, 3, Some("/library/streams/3")),
            st(4, 2, None),
        ];
        let subs = plex_sub_specs("http://h:1/", &streams);
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].url, "http://h:1/library/streams/3");
        assert!(subs[0].is_remote());
        assert_eq!(subs[0].language.as_deref(), Some("eng"));
        assert_eq!(subs[0].display_title(), "English (SRT External) (SDH)");
    }

    #[test]
    fn offline_next_reports_skipped_episode() {
        let items = vec![
            ep("a", 1, 1, true),
            ep("b", 1, 2, false),
            ep("c", 1, 3, true),
        ];
        let all = |_: &str| true;
        let (n, sk) = offline_next(&items, &items[0], all).unwrap();
        assert_eq!(
            (n.rating_key.as_str(), sk.map(|s| s.rating_key.as_str())),
            ("c", Some("b"))
        );
        assert_eq!(episode_code(sk.unwrap()), "S01E02");
        let (n, sk) = offline_next(&items, &items[1], all).unwrap();
        assert_eq!((n.rating_key.as_str(), sk.is_none()), ("c", true));
        assert!(offline_next(&items, &items[2], all).is_none());
    }

    #[test]
    fn real_end_detection() {
        let min45 = 45 * 60_000;
        // A stream dying at 10 of 45 minutes is not the end.
        assert!(!reached_real_end(10 * 60_000, min45, 0.9));
        assert!(reached_real_end(min45 - 5_000, min45, 0.9)); // within slack
        assert!(reached_real_end((min45 as f64 * 0.92) as i64, min45, 0.9)); // in the credits
        assert!(!reached_real_end(20_000, 60_000, 0.9));
        assert!(reached_real_end(55_000, 60_000, 0.9));
        assert!(reached_real_end(1_000, 0, 0.9)); // unknown duration: trust EOF
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(61_500), "1:01");
        assert_eq!(clock(3_725_000), "1:02:05");
    }
}
