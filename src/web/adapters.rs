//! Thin adapters between the web/tray layer and the service modules.
//!
//! Every function marked `ADAPTER:` uses only the minimal contract that exists today and is
//! the single place to wire a richer service API at integration time.
use crate::app::App;
use crate::model::*;
use crate::plex::{ServerConn, StreamInfo, SubtitleCandidate};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Connect to a server with an overall timeout so UI requests never hang.
pub async fn connect(app: &Arc<App>, server_id: &str, timeout: Duration) -> Result<ServerConn> {
    match tokio::time::timeout(timeout, app.plex.connect(server_id)).await {
        Ok(r) => r,
        Err(_) => bail!("server not reachable (timeout)"),
    }
}

/// ADAPTER: pause every queued/active download.
/// Wire to `DownloadManager::pause_all` if one appears.
pub fn pause_all(app: &Arc<App>) -> Result<usize> {
    let mut n = 0;
    for d in app.db.downloads()? {
        if matches!(d.state, DownloadState::Queued | DownloadState::Downloading) {
            app.downloads.pause(app, d.id)?;
            n += 1;
        }
    }
    Ok(n)
}

/// ADAPTER: resume every paused (and retry every failed) download.
/// Wire to `DownloadManager::resume_all` if one appears.
pub fn resume_all(app: &Arc<App>) -> Result<usize> {
    let mut n = 0;
    for d in app.db.downloads()? {
        if matches!(d.state, DownloadState::Paused | DownloadState::Failed) {
            app.downloads.resume(app, d.id)?;
            n += 1;
        }
    }
    app.downloads.kick();
    Ok(n)
}

/// ADAPTER: move a download to the front of the queue.
/// Wire to `DownloadManager::move_to_top` if one appears (it may want to preempt).
pub fn move_to_top(app: &Arc<App>, id: i64) -> Result<()> {
    let all = app.db.downloads()?;
    if !all.iter().any(|d| d.id == id) {
        bail!("no such download");
    }
    let min = all
        .iter()
        .filter(|d| d.id != id)
        .map(|d| d.priority)
        .min()
        .unwrap_or(0);
    app.db.set_download_priority(id, min - 1)?;
    app.downloads.kick();
    Ok(())
}

/// ADAPTER: stop playback. Wire to `Player::stop`.
pub fn player_stop(_app: &Arc<App>) -> Result<()> {
    bail!("stopping playback from the UI is not supported by this player build")
}

/// ADAPTER: install libmpv (download player component). Wire to `Player::install`.
pub async fn player_install(_app: &Arc<App>) -> Result<()> {
    bail!("player component installer not available yet; place libmpv-2.dll next to the exe")
}

/// ADAPTER: player/libmpv status. Wire to a richer `Player::status` (version, dll path).
pub fn player_info(app: &Arc<App>) -> serde_json::Value {
    serde_json::json!({
        "available": app.player.available(app),
        "lib_dir": app.paths.lib_dir(),
        "exe_dir": app.paths.exe_dir,
    })
}

/// ADAPTER: OpenSubtitles search (fallback provider). Wire to the subs module's search.
pub async fn opensubtitles_search(
    _app: &Arc<App>,
    _r: &ItemRef,
    _language: &str,
) -> Result<Vec<SubtitleCandidate>> {
    Ok(vec![])
}

/// ADAPTER: download a chosen subtitle search result and store it next to the media file.
/// Wire to `SubtitleService::fetch_candidate` if one appears; this fallback uses the
/// Plex server-side select flow only.
pub async fn fetch_subtitle_candidate(
    app: &Arc<App>,
    r: &ItemRef,
    cand: &SubtitleCandidate,
) -> Result<i64> {
    let item = app.db.item(r)?.context("item not known locally")?;
    let media = item
        .local_path
        .clone()
        .context("item is not downloaded yet")?;
    let conn = connect(app, &r.server_id, Duration::from_secs(20)).await?;
    let stream = conn.select_subtitle(&r.rating_key, cand).await?;
    let key = stream
        .key
        .clone()
        .context("server returned a subtitle without a download key")?;
    let bytes = conn.get_bytes(&key).await?;
    let lang = stream
        .language_code
        .clone()
        .or_else(|| cand.language_code.clone());
    let codec = stream.codec.clone().or_else(|| cand.codec.clone());
    let sub = store_subtitle_bytes(
        Path::new(&media),
        &bytes,
        lang.as_deref(),
        codec.as_deref(),
        stream.forced || cand.forced,
        stream.hearing_impaired || cand.hearing_impaired,
    )?;
    let id = app.db.add_subtitle(&Subtitle {
        id: 0,
        server_id: r.server_id.clone(),
        rating_key: r.rating_key.clone(),
        language: lang.clone(),
        codec,
        source: "plex_search".into(),
        forced: stream.forced || cand.forced,
        hearing_impaired: stream.hearing_impaired || cand.hearing_impaired,
        title: cand.title.clone().or(stream.display_title.clone()),
        local_path: sub.to_string_lossy().into_owned(),
        created_at: now_ms(),
    })?;
    if let Some(l) = lang {
        let _ = app.db.update_subtitle_want(r, &l, "done", None);
    }
    app.emit(AppEvent::SubtitlesChanged {
        server_id: r.server_id.clone(),
        rating_key: r.rating_key.clone(),
    });
    Ok(id)
}

/// ADAPTER: subtitle streams known on the server for this item (embedded + sidecar).
/// Wire to locally probed stream info if the subs/download module stores it.
pub async fn remote_subtitle_streams(app: &Arc<App>, r: &ItemRef) -> Result<Vec<StreamInfo>> {
    let conn = connect(app, &r.server_id, Duration::from_secs(5)).await?;
    let d = tokio::time::timeout(Duration::from_secs(8), conn.details(&r.rating_key))
        .await
        .context("timeout")??;
    Ok(d.streams
        .into_iter()
        .filter(|s| s.stream_type == 3)
        .collect())
}

pub const SUB_EXTS: &[&str] = &["srt", "ass", "ssa", "vtt", "sub", "idx", "smi", "sup"];

fn sub_ext(codec: Option<&str>) -> &'static str {
    match codec.map(|c| c.to_ascii_lowercase()).as_deref() {
        Some("ass") => "ass",
        Some("ssa") => "ssa",
        Some("vtt") | Some("webvtt") => "vtt",
        Some("smi") => "smi",
        _ => "srt",
    }
}

/// Write subtitle bytes next to the media file as `<stem>.<lang>[.forced][.sdh].<ext>`.
pub fn store_subtitle_bytes(
    media: &Path,
    bytes: &[u8],
    lang: Option<&str>,
    codec: Option<&str>,
    forced: bool,
    sdh: bool,
) -> Result<PathBuf> {
    let ext = sub_ext(codec);
    let target = subtitle_target(media, lang, ext, forced, sdh)?;
    std::fs::write(&target, bytes).with_context(|| format!("writing {}", target.display()))?;
    Ok(target)
}

/// Pick a non-existing file name for a subtitle next to `media`.
pub fn subtitle_target(
    media: &Path,
    lang: Option<&str>,
    ext: &str,
    forced: bool,
    sdh: bool,
) -> Result<PathBuf> {
    let dir = media.parent().context("media file has no folder")?;
    let stem = media
        .file_stem()
        .context("media file has no name")?
        .to_string_lossy()
        .into_owned();
    let mut base = stem;
    if let Some(l) = lang.filter(|l| !l.is_empty()) {
        let clean: String = l
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        base.push('.');
        base.push_str(&clean);
    }
    if forced {
        base.push_str(".forced");
    }
    if sdh {
        base.push_str(".sdh");
    }
    for n in 0..100 {
        let name = if n == 0 {
            format!("{base}.{ext}")
        } else {
            format!("{base}.{n}.{ext}")
        };
        let p = dir.join(name);
        if !p.exists() {
            return Ok(p);
        }
    }
    bail!("too many subtitle files")
}

/// Open the media folder in Explorer.
pub fn open_media_folder(app: &Arc<App>) -> Result<()> {
    let dir = PathBuf::from(app.settings().media_dir);
    std::fs::create_dir_all(&dir).ok();
    open::that_detached(&dir).context("opening media folder")?;
    Ok(())
}

/// After sign-in: refresh servers, kick sync and downloads (in the background).
pub fn after_sign_in(app: &Arc<App>) {
    app.emit(AppEvent::AuthChanged);
    let app = app.clone();
    tokio::spawn(async move {
        if let Err(e) = app.plex.refresh_servers().await {
            tracing::warn!("refresh servers after sign-in: {e:#}");
        }
        app.sync.trigger();
        app.downloads.kick();
        app.subs.kick();
    });
}

/// Short human status for the tray tooltip.
pub fn tray_status(app: &App, total_speed: u64) -> String {
    let Ok(dls) = app.db.downloads() else {
        return "Plex Offline".into();
    };
    let active = dls
        .iter()
        .filter(|d| d.state == DownloadState::Downloading)
        .count();
    let queued = dls
        .iter()
        .filter(|d| d.state == DownloadState::Queued)
        .count();
    let paused = dls
        .iter()
        .filter(|d| d.state == DownloadState::Paused)
        .count();
    let failed = dls
        .iter()
        .filter(|d| d.state == DownloadState::Failed)
        .count();
    if active + queued + paused + failed == 0 {
        return "Plex Offline - all downloads complete".into();
    }
    let mut s = format!("Plex Offline - {active} downloading, {queued} queued");
    if total_speed > 0 {
        s.push_str(&format!(" ({:.1} MB/s)", total_speed as f64 / 1_048_576.0));
    }
    if paused > 0 {
        s.push_str(&format!(", {paused} paused"));
    }
    if failed > 0 {
        s.push_str(&format!(", {failed} failed"));
    }
    s
}
