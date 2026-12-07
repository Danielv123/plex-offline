//! Conservative checks used before *automatically* attaching a subtitle: does the candidate's
//! release/file name plausibly belong to this item, and does the downloaded content's length fit
//! the item's duration. (Manual picks from the UI are not restricted.)
use crate::model::{Item, ItemKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameMatch {
    /// Name clearly refers to this item (right SxxEyy + show title / title + year).
    Confirmed,
    /// Name gives no reliable evidence either way.
    Unknown,
    /// Name refers to something else (other episode numbers, other show/movie, other year).
    Contradicted,
}

impl NameMatch {
    pub fn as_str(self) -> &'static str {
        match self {
            NameMatch::Confirmed => "confirmed",
            NameMatch::Unknown => "uncertain",
            NameMatch::Contradicted => "mismatch",
        }
    }
}

const STOP: &[&str] = &["the", "a", "an", "and", "of", "us", "uk"];

fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

fn title_tokens(title: &str) -> Vec<String> {
    // Drop parenthesised parts: "Shameless (US)", "Doctor Who (2005)".
    let mut clean = String::new();
    let mut depth = 0;
    for c in title.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = (depth - 1).max(0),
            _ if depth == 0 => clean.push(c),
            _ => {}
        }
    }
    let t: Vec<String> = tokens(&clean);
    let filtered: Vec<String> = t
        .iter()
        .filter(|w| !STOP.contains(&w.as_str()))
        .cloned()
        .collect();
    if filtered.is_empty() {
        t
    } else {
        filtered
    }
}

fn compact(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Does `text` mention `title` (fuzzy: most title tokens present, or the compacted title appears)?
pub fn mentions_title(text: &str, title: &str) -> bool {
    let want = title_tokens(title);
    if want.is_empty() {
        return false;
    }
    let ct = compact(title);
    if ct.len() >= 4 && compact(text).contains(&ct) {
        return true;
    }
    let have = tokens(text);
    let hits = want.iter().filter(|w| have.contains(w)).count();
    // All tokens for 1-2 word titles, otherwise at least two thirds.
    if want.len() <= 2 {
        hits == want.len()
    } else {
        hits * 3 >= want.len() * 2
    }
}

/// Episode markers found in a name: (season, episode, byte offset of the marker).
/// Recognises S01E02, S01E02E03, S01 E02, S01.E02, 1x02, "Season 1 Episode 2".
pub fn episode_markers(name: &str) -> Vec<(i32, i32, usize)> {
    let lower = name.to_lowercase();
    let b = lower.as_bytes();
    let mut out = Vec::new();
    let num = |i: usize| -> (Option<i32>, usize) {
        let mut j = i;
        while j < b.len() && b[j].is_ascii_digit() && j - i < 4 {
            j += 1;
        }
        if j == i {
            (None, i)
        } else {
            (lower[i..j].parse().ok(), j)
        }
    };
    let boundary_before = |i: usize| i == 0 || !b[i - 1].is_ascii_alphanumeric();
    let mut i = 0;
    while i < b.len() {
        // SxxEyy
        if b[i] == b's' && boundary_before(i) {
            if let (Some(s), j) = num(i + 1) {
                let mut k = j;
                while k < b.len() && matches!(b[k], b' ' | b'.' | b'_' | b'-') && k - j < 3 {
                    k += 1;
                }
                let mut found = false;
                while k < b.len() && b[k] == b'e' {
                    if let (Some(e), m) = num(k + 1) {
                        out.push((s, e, i));
                        found = true;
                        k = m;
                        if k < b.len() && b[k] == b'-' {
                            k += 1;
                        }
                    } else {
                        break;
                    }
                }
                if found {
                    i = k;
                    continue;
                }
            }
        }
        // 1x02
        if b[i].is_ascii_digit() && boundary_before(i) {
            if let (Some(s), j) = num(i) {
                if j < b.len() && b[j] == b'x' && j - i <= 2 {
                    if let (Some(e), k) = num(j + 1) {
                        if k - (j + 1) >= 2 && (k == b.len() || !b[k].is_ascii_alphanumeric()) {
                            out.push((s, e, i));
                            i = k;
                            continue;
                        }
                    }
                }
            }
        }
        // "season 1 episode 2"
        if b[i..].starts_with(b"season") && boundary_before(i) {
            let rest = &lower[i + 6..];
            let t: Vec<&str> = rest
                .split(|c: char| !c.is_alphanumeric())
                .filter(|x| !x.is_empty())
                .take(3)
                .collect();
            if t.len() == 3 && t[1] == "episode" {
                if let (Ok(s), Ok(e)) = (t[0].parse(), t[2].parse()) {
                    out.push((s, e, i));
                }
            }
        }
        i += 1;
    }
    out
}

fn years(name: &str) -> Vec<i32> {
    tokens(name)
        .iter()
        .filter(|t| t.len() == 4)
        .filter_map(|t| t.parse::<i32>().ok())
        .filter(|y| (1900..=2100).contains(y))
        .collect()
}

/// Judge one candidate name against the item.
pub fn assess_name(item: &Item, name: &str) -> NameMatch {
    match item.kind {
        ItemKind::Episode => {
            let (Some(season), Some(episode)) = (item.season_index, item.episode_index) else {
                return NameMatch::Unknown;
            };
            let show = item.show_title.as_deref().unwrap_or("");
            let markers = episode_markers(name);
            if markers.is_empty() {
                return NameMatch::Unknown;
            }
            let Some(&(_, _, pos)) = markers.iter().find(|m| m.0 == season && m.1 == episode)
            else {
                return NameMatch::Contradicted;
            };
            let first = markers.iter().map(|m| m.2).min().unwrap_or(pos);
            // Marker offsets index the lowercased name.
            let lower = name.to_lowercase();
            let prefix = lower.get(..first).unwrap_or("");
            if !show.is_empty() && mentions_title(name, show) {
                return NameMatch::Confirmed;
            }
            // Something names a show before the marker, and it isn't ours: another show.
            let prefix_words = tokens(prefix)
                .into_iter()
                .filter(|t| t.chars().any(|c| c.is_alphabetic()))
                .count();
            if prefix_words > 0 && !show.is_empty() {
                return NameMatch::Contradicted;
            }
            NameMatch::Unknown
        }
        ItemKind::Movie => {
            let ys = years(name);
            if let Some(y) = item.year {
                if !ys.is_empty() && !ys.iter().any(|x| (x - y).abs() <= 1) {
                    return NameMatch::Contradicted;
                }
            }
            if !episode_markers(name).is_empty() {
                return NameMatch::Contradicted;
            }
            if mentions_title(name, &item.title) {
                NameMatch::Confirmed
            } else {
                NameMatch::Unknown
            }
        }
    }
}

/// Combine several names (release, file name, provider metadata): any contradiction wins,
/// then any confirmation.
pub fn assess(item: &Item, names: &[&str]) -> NameMatch {
    let mut best = NameMatch::Unknown;
    for n in names.iter().filter(|n| !n.trim().is_empty()) {
        match assess_name(item, n) {
            NameMatch::Contradicted => return NameMatch::Contradicted,
            NameMatch::Confirmed => best = NameMatch::Confirmed,
            NameMatch::Unknown => {}
        }
    }
    best
}

/// Automatic picking: confirmed by name, or a hash/perfect match the name doesn't contradict.
pub fn auto_acceptable(m: NameMatch, perfect_match: bool) -> bool {
    match m {
        NameMatch::Confirmed => true,
        NameMatch::Unknown => perfect_match,
        NameMatch::Contradicted => false,
    }
}

/// End time (ms) of the last cue in SRT/VTT/ASS/SSA text.
pub fn last_cue_end_ms(text: &str) -> Option<i64> {
    let mut max: Option<i64> = None;
    for line in text.lines() {
        let end = if let Some((_, b)) = line.split_once("-->") {
            b.split_whitespace().next().and_then(parse_ts)
        } else if let Some(rest) = line.trim_start().strip_prefix("Dialogue:") {
            // Dialogue: Layer/Marked, Start, End, ...
            rest.split(',').nth(2).and_then(|s| parse_ts(s.trim()))
        } else {
            None
        };
        if let Some(e) = end {
            max = Some(max.map_or(e, |m: i64| m.max(e)));
        }
    }
    max
}

/// `01:02:03,456`, `1:02:03.45`, `02:03.456` -> ms
fn parse_ts(s: &str) -> Option<i64> {
    let (hms, frac) = match s.rsplit_once([',', '.']) {
        Some((a, f)) => (a, f),
        None => (s, "0"),
    };
    if frac.is_empty() || frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms_frac: i64 = frac.parse::<i64>().ok()? * 10i64.pow(3 - frac.len() as u32);
    let parts: Vec<i64> = hms
        .split(':')
        .map(|p| p.trim().parse::<i64>())
        .collect::<Result<_, _>>()
        .ok()?;
    let secs = match parts.as_slice() {
        [h, m, s] => h * 3600 + m * 60 + s,
        [m, s] => m * 60 + s,
        _ => return None,
    };
    Some(secs * 1000 + ms_frac)
}

/// Reject content whose length doesn't fit the item (wrong episode / movie / cut).
/// Ok when the duration is unknown.
pub fn check_duration(text: &str, duration_ms: Option<i64>) -> Result<(), String> {
    let Some(d) = duration_ms.filter(|d| *d > 60_000) else {
        return Ok(());
    };
    let Some(last) = last_cue_end_ms(text) else {
        return Err("no timed cues found".into());
    };
    let fmt = |ms: i64| format!("{}:{:02}", ms / 60_000, (ms / 1000) % 60);
    if last > d + 5 * 60_000 {
        return Err(format!(
            "last subtitle at {} but the video is only {} long",
            fmt(last),
            fmt(d)
        ));
    }
    if last < d / 2 {
        return Err(format!(
            "subtitles end at {} but the video is {} long",
            fmt(last),
            fmt(d)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn episode(show: &str, s: i32, e: i32) -> Item {
        Item {
            server_id: "s".into(),
            rating_key: "1".into(),
            kind: ItemKind::Episode,
            title: "Some Title".into(),
            year: Some(2021),
            summary: None,
            duration_ms: Some(22 * 60_000),
            thumb: None,
            show_title: Some(show.into()),
            show_rating_key: None,
            season_index: Some(s),
            episode_index: Some(e),
            part_key: None,
            part_size: None,
            container: None,
            local_path: None,
            local_thumb: None,
            updated_at: 0,
        }
    }

    fn movie(title: &str, year: i32) -> Item {
        Item {
            kind: ItemKind::Movie,
            title: title.into(),
            year: Some(year),
            show_title: None,
            season_index: None,
            episode_index: None,
            ..episode("", 0, 0)
        }
    }

    #[test]
    fn markers() {
        assert_eq!(
            episode_markers("Show.S01E02.720p")
                .iter()
                .map(|m| (m.0, m.1))
                .collect::<Vec<_>>(),
            vec![(1, 2)]
        );
        assert_eq!(
            episode_markers("Show S01 E02")
                .iter()
                .map(|m| (m.0, m.1))
                .collect::<Vec<_>>(),
            vec![(1, 2)]
        );
        assert_eq!(
            episode_markers("show.s01.e02")
                .iter()
                .map(|m| (m.0, m.1))
                .collect::<Vec<_>>(),
            vec![(1, 2)]
        );
        assert_eq!(
            episode_markers("Show.S01E02E03")
                .iter()
                .map(|m| (m.0, m.1))
                .collect::<Vec<_>>(),
            vec![(1, 2), (1, 3)]
        );
        assert_eq!(
            episode_markers("Show.S01E02-E03")
                .iter()
                .map(|m| (m.0, m.1))
                .collect::<Vec<_>>(),
            vec![(1, 2), (1, 3)]
        );
        assert_eq!(
            episode_markers("Criminal Minds - 04x07 - Memoriam")
                .iter()
                .map(|m| (m.0, m.1))
                .collect::<Vec<_>>(),
            vec![(4, 7)]
        );
        assert_eq!(
            episode_markers("Show Season 2 Episode 10")
                .iter()
                .map(|m| (m.0, m.1))
                .collect::<Vec<_>>(),
            vec![(2, 10)]
        );
        assert!(
            episode_markers("Movie.1920x1080.x264").is_empty()
                || episode_markers("Movie.1920x1080.x264")
                    .iter()
                    .all(|m| m.0 > 100)
        );
        assert!(episode_markers("Show.720p.x264-GROUP").is_empty());
        assert!(episode_markers("Movie (2001) 1080p").is_empty());
    }

    #[test]
    fn episode_matching() {
        let mustard = episode("Mustard", 1, 14);
        // The incident: a Simpsons S06E14 subtitle must never be auto-picked for Mustard S01E14.
        assert_eq!(
            assess_name(&mustard, "The.Simpsons.S06E14.DVDRip.XviD"),
            NameMatch::Contradicted
        );
        assert_eq!(
            assess_name(&mustard, "The.Simpsons.S01E14.DVDRip"),
            NameMatch::Contradicted
        );
        assert_eq!(
            assess_name(&mustard, "The Simpsons 1x14"),
            NameMatch::Contradicted
        );
        assert!(!auto_acceptable(
            assess(&mustard, &["The.Simpsons.S06E14"]),
            true
        ));
        assert_eq!(
            assess_name(&mustard, "Mustard.S01E14.1080p.WEB.h264-GRP"),
            NameMatch::Confirmed
        );
        assert_eq!(
            assess_name(&mustard, "mustard s01 e14"),
            NameMatch::Confirmed
        );
        assert_eq!(assess_name(&mustard, "S01E14.WEB"), NameMatch::Unknown);
        assert_eq!(
            assess_name(&mustard, "Mustard.S01E15"),
            NameMatch::Contradicted
        );
        assert_eq!(
            assess_name(&mustard, "Mustard complete season"),
            NameMatch::Unknown
        );

        let cm = episode("Criminal Minds", 4, 7);
        assert_eq!(
            assess_name(
                &cm,
                "Criminal Minds - 04x07 - Memoriam.SAiNTS.English.orig.Addic7ed.com"
            ),
            NameMatch::Confirmed
        );
        assert_eq!(
            assess_name(&cm, "Criminal.Minds.S04E07.HDTV.XviD-LOL"),
            NameMatch::Confirmed
        );
        assert_eq!(
            assess_name(&cm, "CriminalMinds.S04E07"),
            NameMatch::Confirmed
        );
        assert_eq!(
            assess_name(&cm, "Criminal.Minds.Beyond.Borders.S01E07"),
            NameMatch::Contradicted
        );
        let shameless = episode("Shameless (US)", 2, 3);
        assert_eq!(
            assess_name(&shameless, "Shameless.US.S02E03.720p"),
            NameMatch::Confirmed
        );

        assert!(auto_acceptable(NameMatch::Unknown, true));
        assert!(!auto_acceptable(NameMatch::Unknown, false));
        assert!(auto_acceptable(NameMatch::Confirmed, false));
        assert!(!auto_acceptable(NameMatch::Contradicted, true));
        assert_eq!(
            assess(&cm, &["", "S04E07", "Criminal.Minds.S04E07"]),
            NameMatch::Confirmed
        );
        assert_eq!(
            assess(&cm, &["Criminal.Minds.S04E07", "Criminal.Minds.S04E08"]),
            NameMatch::Contradicted
        );
    }

    #[test]
    fn movie_matching() {
        let m = movie("The Matrix", 1999);
        assert_eq!(
            assess_name(&m, "The.Matrix.1999.1080p.BluRay"),
            NameMatch::Confirmed
        );
        assert_eq!(
            assess_name(&m, "The.Matrix.2000.REMASTERED"),
            NameMatch::Confirmed
        ); // ±1
        assert_eq!(
            assess_name(&m, "The.Matrix.Resurrections.2021.1080p"),
            NameMatch::Contradicted
        );
        assert_eq!(assess_name(&m, "Matrix"), NameMatch::Confirmed);
        assert_eq!(assess_name(&m, "Inception.2010"), NameMatch::Contradicted);
        assert_eq!(assess_name(&m, "Inception 1080p"), NameMatch::Unknown);
        assert_eq!(
            assess_name(&m, "The.Matrix.S01E01"),
            NameMatch::Contradicted
        );
        let lotr = movie("The Lord of the Rings: The Fellowship of the Ring", 2001);
        assert_eq!(
            assess_name(
                &lotr,
                "Lord.of.the.Rings.Fellowship.of.the.Ring.2001.EXTENDED"
            ),
            NameMatch::Confirmed
        );
        assert_eq!(
            assess_name(&lotr, "Lord.of.the.Rings.The.Two.Towers.2002"),
            NameMatch::Unknown
        );
    }

    #[test]
    fn cue_end_and_duration() {
        let srt = "1\r\n00:00:01,000 --> 00:00:02,000\r\nA\r\n\r\n2\r\n00:20:30,500 --> 00:20:35,250\r\nB\r\n";
        assert_eq!(last_cue_end_ms(srt), Some(20 * 60_000 + 35_250));
        let vtt = "WEBVTT\n\n01:02.000 --> 01:05.500\nx\n";
        assert_eq!(last_cue_end_ms(vtt), Some(65_500));
        let ass =
            "[Events]\nDialogue: 0,0:00:01.00,0:41:10.50,Default,,0,0,0,,Hi, there\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,x\n";
        assert_eq!(last_cue_end_ms(ass), Some(41 * 60_000 + 10_500));
        assert_eq!(last_cue_end_ms("nothing"), None);

        let d = Some(22 * 60_000);
        assert!(check_duration(srt, d).is_ok());
        assert!(check_duration(srt, None).is_ok());
        // a 43-minute episode's subtitle on a 22-minute episode
        let long = "1\n00:42:00,000 --> 00:42:30,000\nx\n";
        assert!(check_duration(long, d).is_err());
        assert!(check_duration(long, Some(44 * 60_000)).is_ok());
        // ends within the 5 minute grace
        assert!(check_duration("1\n00:26:00,000 --> 00:26:30,000\nx\n", d).is_ok());
        // ends far too early (less than half)
        assert!(check_duration("1\n00:05:00,000 --> 00:10:00,000\nx\n", d).is_err());
        assert!(check_duration("no cues", d).is_err());
    }
}
