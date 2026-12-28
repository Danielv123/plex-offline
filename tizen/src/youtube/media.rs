//! The resolver has no Google credentials. A short-lived, loopback-only range
//! endpoint keeps the signed CDN URL out of decoder logs and off disk.
use super::{Clip, valid_id};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use plex_offline_core::app::App;
use reqwest::{Client, Url};
use serde::Deserialize;
use std::{path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{net::TcpListener, process::Command};
use tokio_util::sync::CancellationToken;

/// Safe to display. Never retain the underlying signed upstream URL.
#[derive(Debug)]
pub struct Interrupted(pub &'static str);

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Interrupted {}

#[derive(Deserialize)]
pub struct Resolved {
    pub id: String,
    pub title: String,
    pub duration: i64,
    pub tracks: Vec<Track>,
}

impl From<plex_offline_core::youtube::innertube::Stream> for Resolved {
    fn from(video: plex_offline_core::youtube::innertube::Stream) -> Self {
        Self {
            id: video.id,
            title: video.title,
            duration: video.duration / 1000,
            tracks: vec![Track {
                url: video.url,
                format: video.format,
                agent: video.agent.into(),
                size: video.size,
                ext: "mp4".into(),
            }],
        }
    }
}

// Intentionally neither Debug nor Serialize. Never store a resolved URL.
#[derive(Clone, Deserialize)]
pub struct Track {
    pub url: String,
    pub format: String,
    pub agent: String,
    pub size: Option<u64>,
    pub ext: String,
}

fn cdn(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url
            .host_str()
            .is_some_and(|h| h.ends_with(".googlevideo.com"))
}

pub fn client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|r| {
            if r.previous().len() < 4 && cdn(r.url()) {
                r.follow()
            } else {
                r.stop()
            }
        }))
        .connect_timeout(Duration::from_secs(12))
        .read_timeout(Duration::from_secs(30))
        .no_gzip()
        .build()?)
}

fn tool(root: &Path, name: &str) -> Command {
    let mut cmd = Command::new(root.join("bin").join(name));
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .env_clear()
        .env("PATH", root.join("bin"))
        .env("LANG", "C.UTF-8");
    cmd
}

fn resolver(root: &Path) -> Command {
    let mut cmd = tool(root, "python3");
    cmd.args(["-I", "-B", "-S"]).arg(root.join("resolve.py"));
    cmd
}

#[derive(Deserialize)]
struct RuntimeInfo {
    version: String,
    roots: usize,
    quickjs: bool,
}

pub async fn check(root: &Path) -> Result<()> {
    let check = resolver(root)
        .arg("--check")
        .output()
        .await
        .context("Cannot start the video runtime")?;
    ensure!(check.status.success(), "Python or yt-dlp test failed");
    let info: RuntimeInfo =
        serde_json::from_slice(&check.stdout).context("Could not verify the video runtime")?;
    ensure!(info.version == "2026.12.12", "Unexpected yt-dlp version");
    ensure!(info.quickjs, "QuickJS test failed");
    ensure!(info.roots > 0, "Missing trusted certificates");
    let ffmpeg = tool(root, "ffmpeg")
        .arg("-version")
        .output()
        .await
        .context("Cannot start FFmpeg")?;
    ensure!(
        ffmpeg.status.success() && ffmpeg.stdout.starts_with(b"ffmpeg version 8.1.4"),
        "FFmpeg test failed"
    );
    Ok(())
}

pub async fn resolve(root: &Path, id: &str, height: u16, save: bool) -> Result<Resolved> {
    ensure!(
        valid_id(id) && matches!(height, 360 | 720 | 1080),
        "Invalid video request"
    );
    let mut cmd = resolver(root);
    cmd.arg(id)
        .arg(height.to_string())
        .arg(if save { "save" } else { "stream" });
    let output = tokio::time::timeout(Duration::from_secs(120), cmd.output())
        .await
        .map_err(|_| Interrupted("Video lookup timed out"))?
        .context("TV video runtime unavailable")?;
    if output.status.code() == Some(2) {
        return Err(Interrupted("Video lookup interrupted").into());
    }
    ensure!(
        output.status.success() && output.stdout.len() <= 131072,
        "No compatible public MP4 found. Try the YouTube player."
    );
    let result: Resolved =
        serde_json::from_slice(&output.stdout).context("Cannot read the video details")?;
    ensure!(
        result.id == id && (result.tracks.len() == 1 || save && result.tracks.len() == 2),
        "Unexpected video details"
    );
    for (i, track) in result.tracks.iter().enumerate() {
        ensure!(
            Url::parse(&track.url).is_ok_and(|u| cdn(&u))
                && track.ext == if i == 0 { "mp4" } else { "m4a" }
                && !track.format.is_empty()
                && track.format.len() <= 64
                && track
                    .format
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                && track.agent.len() <= 1024
                && !track.agent.chars().any(char::is_control),
            "Unsupported video source"
        );
    }
    Ok(result)
}

type SearchHit = plex_offline_core::youtube::feed::Video;

pub async fn public_search(root: &Path, query: &str) -> Result<Vec<SearchHit>> {
    let mut cmd = resolver(root);
    cmd.args(["--search", query]);
    let result = cmd.output().await.context("Cannot start TV search")?;
    ensure!(
        result.status.success() && result.stdout.len() < 131072,
        "Public search unavailable. Try a video ID or connect YouTube."
    );
    serde_json::from_slice(&result.stdout).context("No public search results")
}

pub async fn merge(root: &Path, video: &Path, audio: &Path, out: &Path) -> Result<()> {
    let mut cmd = tool(root, "ffmpeg");
    cmd.args(["-nostdin", "-v", "error", "-n", "-i"])
        .arg(video)
        .arg("-i")
        .arg(audio)
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy", "-f", "mp4"])
        .arg(out);
    let status = tokio::time::timeout(Duration::from_secs(3600), cmd.status())
        .await
        .context("MP4 merge timed out")?
        .context("Could not start FFmpeg")?;
    ensure!(status.success(), "Unable to merge the video and audio");
    Ok(())
}

impl Track {
    pub async fn range(
        &self,
        http: &Client,
        start: u64,
        end: u64,
    ) -> Result<(reqwest::Response, u64)> {
        let mut req = http
            .get(&self.url)
            .header(header::ACCEPT_ENCODING, "identity")
            .header(header::RANGE, format!("bytes={start}-{end}"));
        if !self.agent.is_empty() {
            req = req.header(header::USER_AGENT, &self.agent);
        }
        let response = req
            .send()
            .await
            .map_err(|_| Interrupted("Cannot reach the video server"))?;
        if response.status().is_server_error()
            || matches!(response.status().as_u16(), 403 | 408 | 429)
        {
            return Err(Interrupted("Video server temporarily unavailable").into());
        }
        ensure!(
            response.status() == StatusCode::PARTIAL_CONTENT,
            "Video server declined the range request"
        );
        let range = response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|h| h.to_str().ok())
            .context("Missing video byte range")?;
        let (segment, total) = range.split_once('/').context("Invalid video range")?;
        let size: u64 = total.parse().context("Invalid video size")?;
        ensure!(
            start <= end
                && end < size
                && segment == format!("bytes {start}-{end}")
                && self.size.is_none_or(|s| s == size)
                && response
                    .content_length()
                    .is_none_or(|n| n == end - start + 1),
            "The video changed during transfer"
        );
        Ok((response, size))
    }

    pub async fn measure(&mut self, http: &Client) -> Result<u64> {
        let (_, size) = self.range(http, 0, 0).await?;
        self.size = Some(size);
        Ok(size)
    }
}

pub struct Stream {
    pub clip: Clip,
    pub uri: String,
    pub position: i64,
    pub duration: i64,
    cancel: CancellationToken,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn bounds(s: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = s.strip_prefix("bytes=")?.split_once('-')?;
    let last = size.checked_sub(1)?;
    if start.is_empty() {
        let n: u64 = end.parse().ok()?;
        return (n > 0).then_some((size.saturating_sub(n), last));
    }
    let first: u64 = start.parse().ok()?;
    let end = if end.is_empty() {
        last
    } else {
        last.min(end.parse().ok()?)
    };
    (first <= end).then_some((first, end))
}

struct Relay {
    http: Client,
    app: Arc<App>,
    track: Track,
    size: u64,
    stop: CancellationToken,
}

impl Relay {
    fn response(self: Arc<Self>, method: Method, headers: HeaderMap) -> Response {
        let size = self.size;
        let requested = headers.get(header::RANGE);
        let mut response = Response::builder()
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_TYPE, "video/mp4")
            .header(header::CACHE_CONTROL, "no-store");
        let (start, end) = if let Some(r) = requested {
            let Some((start, end)) = r.to_str().ok().and_then(|s| bounds(s, size)) else {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{size}"))],
                )
                    .into_response();
            };
            response = response
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            (start, end)
        } else {
            (0, size - 1)
        };
        let response = response.header(header::CONTENT_LENGTH, end - start + 1);
        if method == Method::HEAD {
            return response.body(Body::empty()).unwrap();
        }
        let body = async_stream::stream! {
            let mut offset = start;
            let mut retries = 0;
            while offset <= end {
                // A short dropout should not restart playback. Re-open from
                // the first byte that has not reached the decoder yet.
                if retries > 0 {
                    tokio::select! {
                        _ = self.stop.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_millis(350 * retries)) => {}
                    }
                }
                let last = offset.saturating_add(1024 * 1024 - 1).min(end);
                let result = tokio::select! {
                    _ = self.stop.cancelled() => return,
                    r = self.track.range(&self.http, offset, last) => r,
                };
                let mut remote = match result {
                    Ok((response, _)) => response,
                    Err(e) if e.is::<Interrupted>() && retries < 2 => {
                        retries += 1;
                        continue;
                    }
                    Err(_) => {
                        yield Err(std::io::Error::other("Remote video unavailable"));
                        return;
                    }
                };
                while offset <= last {
                    let chunk = tokio::select! {
                        _ = self.stop.cancelled() => return,
                        c = remote.chunk() => c,
                    };
                    let Ok(Some(bytes)) = chunk else {
                        if retries < 2 {
                            retries += 1;
                            break;
                        }
                        yield Err(std::io::Error::other("Incomplete video range"));
                        return;
                    };
                    if bytes.len() as u64 > last - offset + 1 {
                        yield Err(std::io::Error::other("Invalid video length"));
                        return;
                    }
                    if !self.app.downloads.bandwidth_limiter().acquire(bytes.len(), &self.stop).await {
                        return;
                    }
                    offset += bytes.len() as u64;
                    yield Ok(bytes);
                }
                if offset > last {
                    retries = 0;
                }
            }
        };
        response.body(Body::from_stream(body)).unwrap()
    }
}

pub async fn serve(
    app: Arc<App>,
    http: Client,
    mut resolved: Resolved,
    position: i64,
) -> Result<Stream> {
    if resolved.tracks.len() != 1 {
        bail!("A single MP4 stream with audio is required");
    }
    let mut track = resolved.tracks.remove(0);
    let size = track.measure(&http).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let path = format!("/video/{}/watch.mp4", uuid::Uuid::new_v4().simple());
    let uri = format!("http://{}{}", listener.local_addr()?, path);
    let cancel = app.shutdown.child_token();
    let relay = Arc::new(Relay {
        http,
        app,
        track,
        size,
        stop: cancel.clone(),
    });
    let route =
        Router::new().route(
            &path,
            get(move |method: Method, headers: HeaderMap| async move {
                relay.response(method, headers)
            }),
        );
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = stop.cancelled() => {},
            _ = axum::serve(listener, route) => {},
        }
    });
    Ok(Stream {
        clip: Clip {
            id: resolved.id,
            title: resolved.title,
        },
        uri,
        position,
        duration: resolved.duration.saturating_mul(1000),
        cancel,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "linux", not(target_arch = "arm")))]
    #[tokio::test]
    async fn cancelling_a_lookup_stops_its_process() -> Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let root = tempfile::tempdir()?;
        let bin = root.path().join("bin");
        fs::create_dir(&bin)?;
        let exe = bin.join("python3");
        fs::write(
            &exe,
            "#!/bin/sh\necho $$ > \"$0.pid\"\nexec /bin/sleep 30\n",
        )?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
        let runtime = root.path().to_path_buf();
        let task = tokio::spawn(async move { resolve(&runtime, "v12345678_A", 720, false).await });
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(pid) = fs::read_to_string(bin.join("python3.pid"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        task.abort();
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        tokio::time::timeout(Duration::from_secs(5), async {
            while Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }

    #[test]
    fn only_https_video_hosts_and_bounded_ranges() {
        assert!(cdn(&Url::parse("https://edge.googlevideo.com/v").unwrap()));
        for url in [
            "https://googlevideo.com.fake.org/",
            "https://edge.googlevideo.com:9443/x",
            "https://user@edge.googlevideo.com/",
            "http://127.0.0.1/",
        ] {
            assert!(!cdn(&Url::parse(url).unwrap()));
        }
        assert_eq!(bounds("bytes=4-", 10), Some((4, 9)));
        assert_eq!(bounds("bytes=4-24", 10), Some((4, 9)));
        assert_eq!(bounds("bytes=-2", 10), Some((8, 9)));
        for b in [
            "bytes=8-7",
            "bytes=1-3,6-8",
            "bytes=-0",
            "bytes=10-",
            "bytes=-",
        ] {
            assert_eq!(bounds(b, 10), None);
        }
    }
}
