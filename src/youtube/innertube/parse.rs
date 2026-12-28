//! Normalize the desktop web renderers. Only descend through video lists.
//! Menus, ads, comment threads, player overlays and tracking data are not videos.
use super::{Item, Page, Shelf};
use crate::youtube::{feed::Video, valid_channel, valid_id};
use anyhow::{bail, ensure, Result};
use serde_json::Value;
use std::collections::HashSet;

const DAY: i64 = 86_400_000;

pub(super) fn label(s: &str, max: usize) -> String {
    s.chars()
        .take(4 * max)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

fn text(v: &Value) -> String {
    if let Some(simple) = v
        .as_str()
        .or(v["simpleText"].as_str())
        .or(v["content"].as_str())
    {
        return label(simple, 320);
    }
    let s = v["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .take(32)
        .filter_map(|r| r["text"].as_str())
        .map(|s| s.chars().take(320).collect::<String>())
        .collect::<String>();
    label(&s, 320)
}

fn millis(s: &str) -> Option<i64> {
    let parts = s.trim().split(':').collect::<Vec<_>>();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut seconds = 0;
    for (i, part) in parts.iter().enumerate() {
        if part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n = part.parse::<i64>().ok()?;
        if i > 0 && (part.len() != 2 || n > 59) {
            return None;
        }
        seconds = seconds * 60 + n;
    }
    (1..=604800).contains(&seconds).then_some(seconds * 1000)
}

// The request fixes hl=en. The UI and date sorting need only an approximate
// publication time. A missing label must not be treated as a new upload.
fn published(s: &str, now: i64) -> Option<i64> {
    let s = s
        .trim_start_matches("Streamed ")
        .trim_start_matches("Premiered ")
        .strip_suffix(" ago")?;
    let cut = s.find(|c: char| !c.is_ascii_digit())?;
    let n = s[..cut].parse::<i64>().ok()?;
    let unit = match s[cut..].trim().trim_end_matches('s') {
        "sec" | "second" | "" => 1000,
        "m" | "min" | "minute" => 60_000,
        "h" | "hr" | "hour" => 3_600_000,
        "d" | "day" => DAY,
        "w" | "wk" | "week" => 7 * DAY,
        "mo" | "month" => 30 * DAY,
        "y" | "yr" | "year" => 365 * DAY,
        _ => return None,
    };
    let time = now.checked_sub(n.checked_mul(unit)?)?;
    (time > 0).then_some(time)
}

fn channel_at<'a>(v: &'a Value, paths: &[&str]) -> Option<&'a str> {
    paths
        .iter()
        .filter_map(|p| v.pointer(p)?.as_str())
        .find(|s| valid_channel(s))
}

fn number(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

fn percent(overlays: &Value) -> Option<i64> {
    const PATHS:&[&str]=&[
        "/thumbnailOverlayResumePlaybackRenderer/percentDurationWatched",
        "/thumbnailOverlayResumePlaybackViewModel/percentDurationWatched",
        "/thumbnailOverlayProgressBarViewModel/startPercent",
        "/thumbnailOverlayProgressBarViewModel/percentDurationWatched",
        "/thumbnailBottomOverlayViewModel/progressBar/thumbnailOverlayProgressBarViewModel/startPercent",
        "/thumbnailBottomOverlayViewModel/progressBar/thumbnailProgressBarViewModel/startPercent",
        "/thumbnailBottomOverlayViewModel/progressBar/startPercent",
    ];
    overlays.as_array()?.iter().find_map(|o| {
        PATHS.iter().find_map(|p| {
            let value = o.pointer(p)?;
            // Truncate fractional percentages. Rounding up could invent completion.
            let pct = value.as_f64().or_else(|| value.as_str()?.parse().ok())?;
            (1.0..=100.0).contains(&pct).then_some(pct as i64)
        })
    })
}

fn read(v: &Value, modern: bool, now: i64) -> Option<Item> {
    let id = if modern {
        v["contentId"].as_str()?
    } else {
        v["videoId"].as_str()?
    };
    if !valid_id(id)
        || id == "tv_test_001"
        || v.get("upcomingEventData").is_some()
        || v["isPlayable"] == false
        || v.get("unplayableText").is_some()
    {
        return None;
    }
    let mut channel = None;
    let mut author = String::new();
    let mut time = None;
    let mut duration = None;
    let mut description = String::new();
    let (title, overlays) = if modern {
        if v["contentType"].as_str() != Some("LOCKUP_CONTENT_TYPE_VIDEO") {
            return None;
        }
        let meta = &v["metadata"]["lockupMetadataViewModel"];
        let overlays = &v["contentImage"]["thumbnailViewModel"]["overlays"];
        let rows = meta["metadata"]["contentMetadataViewModel"]["metadataRows"].as_array();
        channel=channel_at(meta,&[
            "/image/decoratedAvatarViewModel/rendererContext/commandContext/onTap/innertubeCommand/browseEndpoint/browseId",
            "/image/avatarStackViewModel/rendererContext/commandContext/onTap/innertubeCommand/browseEndpoint/browseId"
        ]);
        for (i, row) in rows.into_iter().flatten().take(6).enumerate() {
            for part in row["metadataParts"]
                .as_array()
                .into_iter()
                .flatten()
                .take(6)
            {
                let val = &part["text"];
                let name = text(val);
                let id = channel_at(
                    val,
                    &["/commandRuns/0/onTap/innertubeCommand/browseEndpoint/browseId"],
                );
                if (i == 0 && author.is_empty()) || (channel.is_none() && id.is_some()) {
                    author = label(&name, 100);
                }
                channel = channel.or(id);
                time = time
                    .or_else(|| published(&name, now))
                    .or_else(|| published(part["accessibilityLabel"].as_str()?, now));
            }
        }
        for overlay in overlays.as_array().into_iter().flatten() {
            for badge in overlay["thumbnailBottomOverlayViewModel"]["badges"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let b = &badge["thumbnailBadgeViewModel"];
                let style = b["badgeStyle"].as_str().unwrap_or("");
                if style.contains("LIVE") || style.contains("UPCOMING") {
                    return None;
                }
                duration = duration.or_else(|| millis(&text(&b["text"])));
            }
        }
        (text(&meta["title"]), overlays)
    } else {
        for key in ["ownerText", "longBylineText", "shortBylineText"] {
            if author.is_empty() {
                author = label(&text(&v[key]), 100)
            }
            channel = channel.or_else(|| {
                channel_at(
                    &v[key],
                    &["/runs/0/navigationEndpoint/browseEndpoint/browseId"],
                )
            });
        }
        duration = millis(&text(&v["lengthText"])).or_else(|| {
            number(&v["lengthSeconds"])
                .filter(|s| (1..=604800).contains(s))
                .map(|s| s * 1000)
        });
        let overlays = &v["thumbnailOverlays"];
        for o in overlays.as_array().into_iter().flatten() {
            let status = &o["thumbnailOverlayTimeStatusRenderer"];
            if matches!(status["style"].as_str(), Some("LIVE" | "UPCOMING")) {
                return None;
            }
            duration = duration.or_else(|| millis(&text(&status["text"])));
        }
        time = published(&text(&v["publishedTimeText"]), now);
        description = text(&v["descriptionSnippet"]);
        if description.is_empty() {
            description = text(&v["detailedMetadataSnippets"][0]["snippetText"])
        }
        (text(&v["title"]), overlays)
    };
    if title.is_empty() {
        return None;
    }
    let duration = duration.unwrap_or_default();
    let exact = [
        "/navigationEndpoint/watchEndpoint",
        "/rendererContext/commandContext/onTap/innertubeCommand/watchEndpoint",
    ]
    .iter()
    .filter_map(|path| v.pointer(path))
    .filter(|endpoint| endpoint["videoId"].is_null() || endpoint["videoId"] == id)
    .find_map(|endpoint| number(&endpoint["startTimeSeconds"]))
    .filter(|n| (1..=604800).contains(n))
    .map(|n| n * 1000)
    .filter(|p| duration == 0 || *p < duration);
    let pct = percent(overlays).unwrap_or(0);
    let watched = pct == 100 && exact.is_none();
    Some(Item {
        video: Video {
            id: id.to_string(),
            title: label(&title, 200),
            author,
            channel: channel.unwrap_or_default().into(),
            published: time.unwrap_or_default(),
            description,
        },
        duration,
        watched,
        position: if watched {
            0
        } else {
            exact.unwrap_or(duration * pct / 100)
        },
    })
}

struct Reader {
    items: Vec<Item>,
    seen: HashSet<String>,
    next: Option<String>,
    now: i64,
    recognized: bool,
    budget: usize,
}

impl Reader {
    fn visit(&mut self, node: &Value, depth: usize) {
        if depth > 24 || self.budget == 0 {
            return;
        }
        self.budget -= 1;
        if let Some(children) = node.as_array() {
            for child in children.iter().take(300) {
                self.visit(child, depth + 1)
            }
            return;
        }
        let Some(obj) = node.as_object() else { return };
        if obj.contains_key("adSlotRenderer") || obj.contains_key("promotedSparklesWebRenderer") {
            return;
        }
        if let Some(token) = node
            .pointer("/continuationItemRenderer/continuationEndpoint/continuationCommand/token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 8192 && !s.chars().any(char::is_control))
        {
            self.next = Some(token.into());
            return;
        }
        for key in [
            "videoRenderer",
            "compactVideoRenderer",
            "gridVideoRenderer",
            "playlistVideoRenderer",
            "videoWithContextRenderer",
            "lockupViewModel",
        ] {
            if let Some(renderer) = obj.get(key) {
                if self.items.len() < 80 {
                    if let Some(item) = read(renderer, key == "lockupViewModel", self.now) {
                        if self.seen.insert(item.video.id.clone()) {
                            self.items.push(item)
                        }
                    }
                }
                return;
            }
        }
        if let Some(tabs) = node["tabs"].as_array() {
            if let Some(selected) = tabs
                .iter()
                .map(|t| &t["tabRenderer"])
                .find(|t| t["selected"] == true)
                .or_else(|| {
                    tabs.iter()
                        .map(|t| &t["tabRenderer"])
                        .find(|t| t.get("content").is_some())
                })
            {
                self.visit(&selected["content"], depth + 1);
            }
            return;
        }
        if obj.contains_key("messageRenderer")
            || obj.contains_key("feedNudgeRenderer")
            || obj.contains_key("backgroundPromoRenderer")
            || obj.contains_key("emptyStateRenderer")
        {
            self.recognized = true;
        }
        for key in [
            "twoColumnBrowseResultsRenderer",
            "singleColumnBrowseResultsRenderer",
            "twoColumnSearchResultsRenderer",
            "primaryContents",
            "sectionListRenderer",
            "itemSectionRenderer",
            "richGridRenderer",
            "richItemRenderer",
            "gridRenderer",
            "shelfRenderer",
            "verticalListRenderer",
            "horizontalListRenderer",
            "expandedShelfContentsRenderer",
            "playlistVideoListRenderer",
            "richSectionRenderer",
            "richShelfRenderer",
            "itemSectionContinuation",
            "appendContinuationItemsAction",
            "reloadContinuationItemsCommand",
            "continuationItems",
            "contents",
            "content",
            "items",
            "results",
        ] {
            if let Some(child) = obj.get(key) {
                if matches!(key, "contents" | "continuationItems" | "items")
                    && child.as_array().is_some_and(Vec::is_empty)
                {
                    self.recognized = true;
                }
                self.visit(child, depth + 1);
            }
        }
    }
}

pub(super) fn page(value: &Value, shelf: Shelf, continuation: bool, now: i64) -> Result<Page> {
    let mut r = Reader {
        items: vec![],
        next: None,
        seen: HashSet::new(),
        now,
        recognized: false,
        budget: 5000,
    };
    if continuation {
        for key in [
            "onResponseReceivedActions",
            "onResponseReceivedCommands",
            "onResponseReceivedEndpoints",
            "continuationContents",
        ] {
            r.visit(&value[key], 0);
        }
    } else if shelf == Shelf::Related {
        // The other watch column contains comments and their continuation.
        if let Some(secondary) =
            value.pointer("/contents/twoColumnWatchNextResults/secondaryResults/secondaryResults")
        {
            r.visit(secondary, 0);
        } else {
            bail!("No related results")
        }
    } else {
        r.visit(&value["contents"], 0);
    }
    ensure!(
        !r.items.is_empty() || r.recognized,
        "YouTube returned an unfamiliar layout"
    );
    Ok(Page {
        items: r.items,
        next: r.next,
    })
}
