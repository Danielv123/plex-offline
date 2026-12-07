//! Lenient JSON helpers and mapping from Plex `MediaContainer` JSON to our types.
//! Plex fields are frequently missing, and numbers are sometimes sent as strings
//! (`"score":"4524"`, `"perfectMatch":"1"`), so everything goes through `serde_json::Value`.
use super::{Entry, ItemDetails, RemoteWatch, Section, StreamInfo, SubtitleCandidate};
use crate::model::*;
use anyhow::{anyhow, Result};
use serde_json::Value;

// ---------- lenient accessors ----------

/// Integer from a number, a numeric string, or a bool.
pub fn v_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => {
            let s = s.trim();
            s.parse::<i64>()
                .ok()
                .or_else(|| s.parse::<f64>().ok().map(|f| f as i64))
        }
        Value::Bool(b) => Some(*b as i64),
        _ => None,
    }
}

pub fn v_i32(v: Option<&Value>) -> Option<i32> {
    v_i64(v).and_then(|x| i32::try_from(x).ok())
}

/// String from a string or a number. Empty strings are treated as missing.
pub fn v_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Bool from true/false, 0/1, "0"/"1", "true"/"false". Missing = false.
pub fn v_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        }
        _ => false,
    }
}

/// An array field (missing / non-array = empty).
pub fn v_arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    match v.get(key) {
        Some(Value::Array(a)) => a.as_slice(),
        _ => &[],
    }
}

/// The `MediaContainer` object of a response (or the value itself if not wrapped).
pub fn container(v: &Value) -> &Value {
    v.get("MediaContainer").unwrap_or(v)
}

/// Plex timestamps are unix seconds; convert to millis.
fn secs_to_ms(v: Option<&Value>) -> Option<Millis> {
    v_i64(v).filter(|s| *s > 0).map(|s| s * 1000)
}

// ---------- mapping ----------

pub fn map_section(v: &Value) -> Option<Section> {
    Some(Section {
        key: v_str(v.get("key"))?,
        title: v_str(v.get("title")).unwrap_or_default(),
        kind: v_str(v.get("type")).unwrap_or_default(),
    })
}

/// First Media's first Part, if any.
fn first_part(v: &Value) -> Option<&Value> {
    v_arr(v, "Media")
        .first()
        .and_then(|m| v_arr(m, "Part").first())
}

/// Thumb with fallbacks: episodes use their own thumb, else the season/show poster.
fn thumb_for(v: &Value, kind: &str) -> Option<String> {
    let own = v_str(v.get("thumb"));
    match kind {
        "episode" => own
            .or_else(|| v_str(v.get("grandparentThumb")))
            .or_else(|| v_str(v.get("parentThumb"))),
        "season" => own.or_else(|| v_str(v.get("parentThumb"))),
        _ => own,
    }
}

/// Map one `Metadata` element into a browse entry. Returns None without ratingKey.
pub fn map_entry(server_id: &str, v: &Value) -> Option<Entry> {
    let rating_key = v_str(v.get("ratingKey"))?;
    let kind = v_str(v.get("type")).unwrap_or_default();
    let (show_title, show_rating_key, season_index, episode_index) = match kind.as_str() {
        "episode" => (
            v_str(v.get("grandparentTitle")),
            v_str(v.get("grandparentRatingKey")),
            v_i32(v.get("parentIndex")),
            v_i32(v.get("index")),
        ),
        "season" => (
            v_str(v.get("parentTitle")),
            v_str(v.get("parentRatingKey")),
            v_i32(v.get("index")),
            None,
        ),
        _ => (None, None, None, None),
    };
    Some(Entry {
        server_id: server_id.to_string(),
        rating_key,
        title: v_str(v.get("title")).unwrap_or_default(),
        year: v_i32(v.get("year")),
        summary: v_str(v.get("summary")),
        thumb: thumb_for(v, &kind),
        show_title,
        show_rating_key,
        season_index,
        episode_index,
        duration_ms: v_i64(v.get("duration")),
        view_offset_ms: v_i64(v.get("viewOffset")),
        view_count: v_i64(v.get("viewCount")),
        last_viewed_at: secs_to_ms(v.get("lastViewedAt")),
        leaf_count: v_i64(v.get("leafCount")),
        viewed_leaf_count: v_i64(v.get("viewedLeafCount")),
        size_bytes: first_part(v).and_then(|p| v_i64(p.get("size"))),
        kind,
    })
}

/// All entries of a container's `Metadata` array.
pub fn map_entries(server_id: &str, body: &Value) -> Vec<Entry> {
    v_arr(container(body), "Metadata")
        .iter()
        .filter_map(|m| map_entry(server_id, m))
        .collect()
}

pub fn map_remote_watch(v: &Value) -> Option<RemoteWatch> {
    Some(RemoteWatch {
        rating_key: v_str(v.get("ratingKey"))?,
        view_offset_ms: v_i64(v.get("viewOffset")).unwrap_or(0),
        view_count: v_i64(v.get("viewCount")).unwrap_or(0),
        last_viewed_at: secs_to_ms(v.get("lastViewedAt")),
        duration_ms: v_i64(v.get("duration")),
    })
}

pub fn map_stream(v: &Value) -> Option<StreamInfo> {
    Some(StreamInfo {
        id: v_i64(v.get("id"))?,
        stream_type: v_i32(v.get("streamType")).unwrap_or(0),
        codec: v_str(v.get("codec")),
        language_code: v_str(v.get("languageCode")).or_else(|| v_str(v.get("languageTag"))),
        display_title: v_str(v.get("displayTitle")),
        title: v_str(v.get("title")),
        forced: v_bool(v.get("forced")),
        hearing_impaired: v_bool(v.get("hearingImpaired")),
        key: v_str(v.get("key")),
        selected: v_bool(v.get("selected")),
    })
}

/// Basename of a server-side path; handles both `/` and Windows `\` separators.
pub fn basename(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Build `ItemDetails` from a `/library/metadata/{key}` response body (or one Metadata element).
pub fn map_details(server_id: &str, body: &Value) -> Result<ItemDetails> {
    let v = match v_arr(container(body), "Metadata").first() {
        Some(m) => m,
        None if body.get("ratingKey").is_some() => body,
        None => return Err(anyhow!("metadata response contains no item")),
    };
    let rating_key =
        v_str(v.get("ratingKey")).ok_or_else(|| anyhow!("metadata without ratingKey"))?;
    let type_str = v_str(v.get("type")).unwrap_or_default();
    let kind = ItemKind::parse(&type_str)
        .ok_or_else(|| anyhow!("item {rating_key} is a '{type_str}', not a movie or episode"))?;
    let media = v_arr(v, "Media").first();
    let part = first_part(v);
    let is_ep = kind == ItemKind::Episode;
    let item = Item {
        server_id: server_id.to_string(),
        rating_key: rating_key.clone(),
        kind,
        title: v_str(v.get("title")).unwrap_or_default(),
        year: v_i32(v.get("year")),
        summary: v_str(v.get("summary")),
        duration_ms: v_i64(v.get("duration"))
            .or_else(|| media.and_then(|m| v_i64(m.get("duration")))),
        thumb: thumb_for(v, &type_str),
        show_title: if is_ep {
            v_str(v.get("grandparentTitle"))
        } else {
            None
        },
        show_rating_key: if is_ep {
            v_str(v.get("grandparentRatingKey"))
        } else {
            None
        },
        season_index: if is_ep {
            v_i32(v.get("parentIndex"))
        } else {
            None
        },
        episode_index: if is_ep { v_i32(v.get("index")) } else { None },
        part_key: part.and_then(|p| v_str(p.get("key"))),
        part_size: part.and_then(|p| v_i64(p.get("size"))),
        container: part
            .and_then(|p| v_str(p.get("container")))
            .or_else(|| media.and_then(|m| v_str(m.get("container")))),
        local_path: None,
        local_thumb: None,
        updated_at: now_ms(),
    };
    let streams = part
        .map(|p| v_arr(p, "Stream").iter().filter_map(map_stream).collect())
        .unwrap_or_default();
    let remote_watch = map_remote_watch(v).ok_or_else(|| anyhow!("metadata without ratingKey"))?;
    let guids = v_arr(v, "Guid")
        .iter()
        .filter_map(|g| v_str(g.get("id")))
        .collect();
    let remote_file_name = part
        .and_then(|p| v_str(p.get("file")))
        .and_then(|f| basename(&f));
    Ok(ItemDetails {
        item,
        streams,
        remote_watch,
        guids,
        remote_file_name,
    })
}

pub fn map_subtitle_candidate(v: &Value) -> Option<SubtitleCandidate> {
    Some(SubtitleCandidate {
        key: v_str(v.get("key"))?,
        language_code: v_str(v.get("languageCode")).or_else(|| v_str(v.get("languageTag"))),
        codec: v_str(v.get("codec")).or_else(|| v_str(v.get("format"))),
        title: v_str(v.get("title")).or_else(|| v_str(v.get("displayTitle"))),
        provider: v_str(v.get("providerTitle")),
        score: v_i64(v.get("score")),
        perfect_match: v_bool(v.get("perfectMatch")),
        hearing_impaired: v_bool(v.get("hearingImpaired")),
        forced: v_bool(v.get("forced")),
    })
}

/// Server entries (provides contains "server") from a plex.tv `/api/v2/resources` response.
pub fn map_resources(body: &Value) -> Vec<ServerInfo> {
    let list: &[Value] = match body {
        Value::Array(a) => a.as_slice(),
        other => v_arr(other, "MediaContainer"),
    };
    list.iter()
        .filter(|r| {
            v_str(r.get("provides"))
                .map(|p| p.split(',').any(|x| x.trim() == "server"))
                .unwrap_or(false)
        })
        .filter_map(|r| {
            let id = v_str(r.get("clientIdentifier"))?;
            let connections = v_arr(r, "connections")
                .iter()
                .filter_map(|c| {
                    Some(ServerConnection {
                        uri: v_str(c.get("uri"))?.trim_end_matches('/').to_string(),
                        local: v_bool(c.get("local")),
                        relay: v_bool(c.get("relay")),
                    })
                })
                .collect();
            Some(ServerInfo {
                name: v_str(r.get("name")).unwrap_or_else(|| id.clone()),
                id,
                access_token: v_str(r.get("accessToken")).unwrap_or_default(),
                owned: v_bool(r.get("owned")),
                connections,
                best_uri: None,
                last_seen: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn episode_fixture() -> Value {
        // Parsed from text: the json! macro hits the recursion limit on this nesting depth.
        serde_json::from_str(
            r#"{"MediaContainer": {"size": 1, "Metadata": [{
            "ratingKey": "126433", "type": "episode", "title": "Memoriam",
            "grandparentTitle": "Criminal Minds", "grandparentRatingKey": "126404",
            "parentIndex": 4, "index": "7", "year": 2008, "duration": 2498496,
            "lastViewedAt": 1624580281, "viewOffset": "1000",
            "parentThumb": "/library/metadata/126425/thumb/1", "grandparentThumb": "/library/metadata/126404/thumb/2",
            "Guid": [{"id": "imdb://tt1256104"}, {"id": "tvdb://401766"}],
            "Media": [{"id": 235024, "container": "mkv", "Part": [{
                "id": 249392, "key": "/library/parts/249392/1575855587/file.mkv",
                "file": "X:\\Series\\Criminal minds\\Season 4\\Criminal.Minds.S04E07.mkv",
                "size": 1459798631, "container": "mkv",
                "Stream": [
                    {"id": 704671, "streamType": 1, "codec": "h264"},
                    {"id": 704673, "streamType": 2, "codec": "ac3", "languageCode": "eng", "selected": true},
                    {"id": 741522, "key": "/library/streams/741522", "streamType": 3, "codec": "srt",
                     "languageTag": "eng", "hearingImpaired": "1", "forced": false}
                ]}]}]
        }]}}"#,
        )
        .unwrap()
    }

    #[test]
    fn details_episode() {
        let d = map_details("srv", &episode_fixture()).unwrap();
        assert_eq!(d.item.kind, ItemKind::Episode);
        assert_eq!(d.item.show_title.as_deref(), Some("Criminal Minds"));
        assert_eq!(d.item.show_rating_key.as_deref(), Some("126404"));
        assert_eq!(
            (d.item.season_index, d.item.episode_index),
            (Some(4), Some(7))
        );
        assert_eq!(
            d.item.part_key.as_deref(),
            Some("/library/parts/249392/1575855587/file.mkv")
        );
        assert_eq!(d.item.part_size, Some(1459798631));
        assert_eq!(d.item.container.as_deref(), Some("mkv"));
        // own thumb missing -> grandparent (show) poster
        assert_eq!(
            d.item.thumb.as_deref(),
            Some("/library/metadata/126404/thumb/2")
        );
        assert_eq!(d.streams.len(), 3);
        let sub = &d.streams[2];
        assert_eq!(sub.stream_type, 3);
        assert_eq!(sub.language_code.as_deref(), Some("eng"));
        assert!(sub.hearing_impaired && !sub.forced);
        assert_eq!(sub.key.as_deref(), Some("/library/streams/741522"));
        assert!(d.streams[1].selected);
        assert_eq!(d.remote_watch.view_count, 0);
        assert_eq!(d.remote_watch.view_offset_ms, 1000);
        assert_eq!(d.remote_watch.last_viewed_at, Some(1624580281000));
        assert_eq!(d.guids, vec!["imdb://tt1256104", "tvdb://401766"]);
        assert_eq!(
            d.remote_file_name.as_deref(),
            Some("Criminal.Minds.S04E07.mkv")
        );
        assert_eq!(d.item.display_name(), "Criminal Minds - S04E07 - Memoriam");
    }

    #[test]
    fn details_movie_and_errors() {
        let body = json!({"MediaContainer": {"Metadata": [{
            "ratingKey": 5, "type": "movie", "title": "Contact", "year": "1997",
            "thumb": "/t", "viewCount": 2,
            "Media": [{"container": "mp4", "Part": [{"key": "/library/parts/1/2/file.mp4", "file": "/mnt/movies/Contact (1997).mp4"}]}]
        }]}});
        let d = map_details("s", &body).unwrap();
        assert_eq!(d.item.kind, ItemKind::Movie);
        assert_eq!(d.item.rating_key, "5");
        assert_eq!(d.item.year, Some(1997));
        assert_eq!(d.item.show_title, None);
        assert_eq!(d.item.container.as_deref(), Some("mp4"));
        assert_eq!(d.item.part_size, None);
        assert_eq!(d.remote_watch.view_count, 2);
        assert_eq!(d.remote_file_name.as_deref(), Some("Contact (1997).mp4"));
        assert!(d.streams.is_empty());

        assert!(map_details("s", &json!({"MediaContainer": {"size": 0}})).is_err());
        assert!(map_details(
            "s",
            &json!({"MediaContainer": {"Metadata": [{"ratingKey": "1", "type": "show"}]}})
        )
        .is_err());
    }

    #[test]
    fn entries() {
        let body = json!({"MediaContainer": {"totalSize": "2", "Metadata": [
            {"ratingKey": "126453", "type": "season", "title": "Season 1", "parentTitle": "Criminal Minds",
             "parentRatingKey": "126404", "index": 1, "leafCount": 22, "viewedLeafCount": "22", "parentThumb": "/p"},
            {"ratingKey": "126454", "type": "episode", "title": "Extreme Aggressor", "grandparentTitle": "Criminal Minds",
             "grandparentRatingKey": "126404", "parentIndex": 1, "index": 1, "viewCount": 3, "thumb": "/own",
             "grandparentThumb": "/gp", "Media": [{"Part": [{"size": 123}]}]},
            {"type": "movie", "title": "no key"}
        ]}});
        let e = map_entries("s", &body);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].kind, "season");
        assert_eq!(e[0].season_index, Some(1));
        assert_eq!(e[0].show_title.as_deref(), Some("Criminal Minds"));
        assert_eq!(e[0].viewed_leaf_count, Some(22));
        assert_eq!(e[0].thumb.as_deref(), Some("/p"));
        assert_eq!(e[1].thumb.as_deref(), Some("/own"));
        assert_eq!((e[1].season_index, e[1].episode_index), (Some(1), Some(1)));
        assert_eq!(e[1].view_count, Some(3));
        assert_eq!(e[1].size_bytes, Some(123));
    }

    #[test]
    fn subtitle_candidates() {
        let v = json!({"id": 741513, "key": "/library/streams/741513", "streamType": 3, "codec": "srt",
            "languageTag": "eng", "languageCode": "eng", "perfectMatch": "1", "providerTitle": "OpenSubtitles",
            "score": "4524", "title": "Criminal Minds - 04x07", "hearingImpaired": true});
        let c = map_subtitle_candidate(&v).unwrap();
        assert_eq!(c.key, "/library/streams/741513");
        assert_eq!(c.score, Some(4524));
        assert!(c.perfect_match && c.hearing_impaired && !c.forced);
        assert_eq!(c.provider.as_deref(), Some("OpenSubtitles"));
        assert_eq!(c.language_code.as_deref(), Some("eng"));
    }

    #[test]
    fn resources() {
        let body = json!([
            {"name": "vm", "provides": "server", "clientIdentifier": "abc", "accessToken": "t", "owned": true,
             "connections": [{"uri": "https://1-2-3-4.x.plex.direct:32400/", "local": true, "relay": false},
                             {"uri": "https://relay:8443", "local": false, "relay": true}]},
            {"name": "TV", "provides": "client,player", "clientIdentifier": "tv"},
            {"name": "Friend", "provides": "server", "clientIdentifier": "def", "owned": "0"}
        ]);
        let s = map_resources(&body);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].connections.len(), 2);
        assert_eq!(
            s[0].connections[0].uri,
            "https://1-2-3-4.x.plex.direct:32400"
        );
        assert!(s[0].connections[0].local && s[0].connections[1].relay);
        assert!(s[0].owned && !s[1].owned);
    }

    #[test]
    fn lenient_values() {
        assert_eq!(v_i64(Some(&json!("12"))), Some(12));
        assert_eq!(v_i64(Some(&json!(12.7))), Some(12));
        assert_eq!(v_i64(Some(&json!("x"))), None);
        assert!(v_bool(Some(&json!("1"))));
        assert!(!v_bool(Some(&json!(0))));
        assert_eq!(v_str(Some(&json!(5))), Some("5".into()));
        assert_eq!(v_str(Some(&json!(""))), None);
        assert_eq!(basename("C:\\a\\b c.mkv").as_deref(), Some("b c.mkv"));
        assert_eq!(basename("/a/b.mkv").as_deref(), Some("b.mkv"));
        assert_eq!(basename("plain.mkv").as_deref(), Some("plain.mkv"));
    }
}
