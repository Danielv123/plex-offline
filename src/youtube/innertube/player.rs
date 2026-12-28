//! Accept only the direct public H.264/AAC formats that the phone and TV
//! already support. Signed media URLs are transient and never enter a feed.
use super::{parse::label, InnerTube};
use crate::youtube::valid_id;
use anyhow::{ensure, Context, Result};
use reqwest::Url;
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Serialize)]
pub struct Stream {
    pub id: String,
    pub title: String,
    pub duration: i64,
    pub url: String,
    pub format: String,
    pub size: Option<u64>,
    pub agent: &'static str,
}

impl InnerTube {
    pub(super) async fn player(&self, id: &str, access: Option<&str>) -> Result<Value> {
        ensure!(valid_id(id) && id != "tv_test_001", "Invalid video");
        let response = self
            .post(
                "player",
                json!({"videoId":id,
            "playbackContext":{"contentPlaybackContext":{"html5Preference":"HTML5_PREF_WANTS"}}}),
                access,
            )
            .await?;
        ensure!(
            response["videoDetails"]["videoId"] == id,
            "YouTube returned a different video"
        );
        Ok(response)
    }

    pub async fn stream(&self, id: &str, height: u16) -> Result<Stream> {
        ensure!(
            matches!(height, 360 | 720 | 1080),
            "Invalid playback quality"
        );
        let response = self.player(id, None).await?;
        select(&response, id, height)
    }
}

pub(super) fn duration(response: &Value) -> Result<i64> {
    response["videoDetails"]["lengthSeconds"]
        .as_str()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|n| (1..=604800).contains(n))
        .map(|n| n * 1000)
        .context("Unknown video length")
}

pub(super) fn playable(response: &Value, id: &str) -> bool {
    response["playabilityStatus"]["status"] == "OK"
        && response["videoDetails"]["videoId"] == id
        && response["videoDetails"]["isLive"] != true
        && response["videoDetails"]["isUpcoming"] != true
        && response["videoDetails"]["isPrivate"] != true
        && response["streamingData"].get("licenseInfos").is_none()
}

fn direct_url(value: &str) -> bool {
    value.len() <= 16384
        && Url::parse(value).is_ok_and(|u| {
            u.scheme() == "https"
                && u.port().is_none()
                && u.username().is_empty()
                && u.password().is_none()
                && u.fragment().is_none()
                && u.host_str()
                    .is_some_and(|host| host.ends_with(".googlevideo.com"))
        })
}

fn select(response: &Value, id: &str, height: u16) -> Result<Stream> {
    ensure!(playable(response, id), "No direct public stream");
    let duration = duration(response)?;
    let title = label(
        response["videoDetails"]["title"].as_str().unwrap_or(id),
        200,
    );
    let formats = response["streamingData"]["formats"]
        .as_array()
        .context("No direct public MP4")?;
    let (_, stream) = formats
        .iter()
        .filter_map(|f| {
            let h = f["height"].as_u64()?;
            let mime = f["mimeType"].as_str()?;
            let url = f["url"].as_str()?;
            if h == 0
                || h > u64::from(height)
                || !direct_url(url)
                || !mime.starts_with("video/mp4;")
                || !mime.contains("avc1.")
                || !mime.contains("mp4a.")
                || ["signatureCipher", "cipher", "drmFamilies", "licenseInfos"]
                    .iter()
                    .any(|k| f.get(*k).is_some())
            {
                return None;
            }
            Some((
                h,
                Stream {
                    id: id.into(),
                    title: title.clone(),
                    duration,
                    url: url.into(),
                    format: f["itag"].as_u64()?.to_string(),
                    size: f["contentLength"]
                        .as_str()
                        .and_then(|s| s.parse::<u64>().ok())
                        .filter(|n| *n > 0),
                    agent: super::AGENT,
                },
            ))
        })
        .max_by_key(|(h, _)| *h)
        .context("No compatible direct public MP4")?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_direct_compatible_formats_only() {
        let id = "v12345678_A";
        let f = |h: u16| {
            json!({"height":h,"itag":h,"url":"https://r1.googlevideo.com/videoplayback",
            "mimeType":"video/mp4; codecs=\"avc1.4d401e, mp4a.40.2\"","contentLength":"1234"})
        };
        let mut value = json!({"playabilityStatus":{"status":"OK"},
            "videoDetails":{"videoId":id,"title":"A talk","lengthSeconds":"120"},
            "streamingData":{"formats":[f(360),f(720)]}});
        assert_eq!(select(&value, id, 360).unwrap().format, "360");
        assert_eq!(select(&value, id, 1080).unwrap().format, "720");
        assert!(select(&value, "v12345678_B", 1080).is_err());
        for key in ["drmFamilies", "signatureCipher", "cipher", "licenseInfos"] {
            let mut changed = value.clone();
            changed["streamingData"]["formats"][0][key] = json!(["x"]);
            assert!(select(&changed, id, 360).is_err());
        }
        for url in [
            "http://a.googlevideo.com/v",
            "https://a.googlevideo.com.host.test/",
            "https://me@r.googlevideo.com/v",
            "https://example.com/",
        ] {
            assert!(!direct_url(url));
        }
        value["playabilityStatus"]["status"] = json!("LOGIN_REQUIRED");
        assert!(select(&value, id, 360).is_err());
    }
}
