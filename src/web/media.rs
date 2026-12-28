//! Range server for playback of files that may still be downloading ("play while
//! downloading"): `GET/HEAD /media/<token>/<name>`.
//!
//! - The token (see `download::live::MediaTokens`) is the only credential: players can't send
//!   the UI's session cookie. It is unguessable, grants one item's file for one playback
//!   session and is revoked when the session ends. The usual Host/Origin checks still apply
//!   and the server only listens on 127.0.0.1.
//! - Responses report the full size (`Content-Length` / `Content-Range`) and serve only bytes
//!   that are in the file (`LiveReader`): a request for missing bytes sends the headers at once
//!   and then waits, without a time limit, while the download fetches exactly that region
//!   first. Sparse holes are never sent.
//! - When the download completes and the file is renamed, open responses keep reading their
//!   handle and new requests open the final file.
use super::Ctx;
use crate::download::live::ReadError;
use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

/// Bytes per body chunk.
const CHUNK: usize = 256 * 1024;

/// A parsed `Range` header: `[start, end)` within `total`.
#[derive(Debug, PartialEq, Eq)]
pub enum RangeReq {
    Full,
    Part(u64, u64),
    Unsatisfiable,
}

/// Parse a single-range `Range: bytes=...` header (multiple ranges are answered in full).
pub fn parse_range(h: Option<&str>, total: u64) -> RangeReq {
    let Some(spec) = h.map(str::trim).and_then(|h| h.strip_prefix("bytes=")) else {
        return RangeReq::Full;
    };
    if spec.contains(',') {
        return RangeReq::Full;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return RangeReq::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    let parse = |s: &str| s.parse::<u64>().ok();
    match (a.is_empty(), b.is_empty()) {
        // bytes=-N: the last N bytes.
        (true, false) => match parse(b) {
            Some(0) | None => RangeReq::Unsatisfiable,
            _ if total == 0 => RangeReq::Unsatisfiable,
            Some(n) => RangeReq::Part(total.saturating_sub(n), total),
        },
        (false, _) => {
            let Some(start) = parse(a) else {
                return RangeReq::Full;
            };
            if start >= total {
                return RangeReq::Unsatisfiable;
            }
            let end = if b.is_empty() {
                total
            } else {
                match parse(b) {
                    Some(e) if e >= start => (e + 1).min(total),
                    _ => return RangeReq::Unsatisfiable,
                }
            };
            RangeReq::Part(start, end)
        }
        (true, true) => RangeReq::Full,
    }
}

fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mkv" => "video/x-matroska",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" => "video/mp2t",
        _ => "application/octet-stream",
    }
}

fn plain(status: StatusCode, msg: &str) -> Response {
    (status, msg.to_string()).into_response()
}

/// `GET|HEAD /media/{token}/{name}`.
pub async fn media(
    State(ctx): State<Ctx>,
    method: Method,
    UrlPath((token, name)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let app = ctx.app.clone();
    let Some(r) = app.downloads.tokens().resolve(&token) else {
        return plain(StatusCode::NOT_FOUND, "no such media");
    };
    if !app.platform.media_available() {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "media drive disconnected");
    }
    let file = {
        let (a, r) = (app.clone(), r.clone());
        tokio::task::spawn_blocking(move || a.downloads.live_file(&a, &r)).await
    };
    let file = match file {
        Ok(Ok(Some(f))) => f,
        Ok(Ok(None)) => return plain(StatusCode::NOT_FOUND, "not downloaded"),
        Ok(Err(e)) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}")),
        Err(e) => return plain(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    if let Some(why) = file.invalid() {
        return plain(StatusCode::GONE, &why);
    }
    let Some(total) = file.total() else {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "file size unknown");
    };
    let range = parse_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        total,
    );
    let (start, end, status) = match range {
        RangeReq::Full => (0, total, StatusCode::OK),
        RangeReq::Part(a, b) => (a, b, StatusCode::PARTIAL_CONTENT),
        RangeReq::Unsatisfiable => {
            let mut resp = plain(StatusCode::RANGE_NOT_SATISFIABLE, "range not satisfiable");
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return resp;
        }
    };
    let body = if method == Method::HEAD || start >= end {
        Body::empty()
    } else {
        let mut reader = file.reader(start);
        let cancel = app.shutdown.child_token();
        let r2 = r.clone();
        let stream = async_stream::stream! {
            let mut pos = start;
            while pos < end && app.platform.media_available() {
                // Bound the length before narrowing to usize on 32-bit TVs.
                let max = (end - pos).min(CHUNK as u64) as usize;
                match reader.read(pos, max, &cancel).await {
                    Ok(b) if b.is_empty() => break,
                    Ok(b) => {
                        pos += b.len() as u64;
                        yield Ok::<_, std::io::Error>(b);
                    }
                    Err(ReadError::Cancelled) => break,
                    Err(e) => {
                        tracing::info!("media {}/{}: read ended: {e}", r2.server_id, r2.rating_key);
                        // Abort the response: the player sees a broken transfer, never bad data.
                        yield Err(std::io::Error::other(e.to_string()));
                        break;
                    }
                }
            }
        };
        Body::from_stream(stream)
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type(&name)));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&(end - start).to_string()) {
        h.insert(header::CONTENT_LENGTH, v);
    }
    if status == StatusCode::PARTIAL_CONTENT {
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{}/{total}", end - 1)) {
            h.insert(header::CONTENT_RANGE, v);
        }
    }
    resp
}

/// Base URL of the range server for `app` (`http://127.0.0.1:<port>`).
pub fn base_url(app: &Arc<crate::app::App>) -> Option<String> {
    super::server_port(app).map(|p| format!("http://127.0.0.1:{p}"))
}

/// URL under which a player reads `r`'s file during playback session `session`.
pub fn media_url(app: &Arc<crate::app::App>, r: &crate::model::ItemRef, session: u64, name: &str) -> Option<String> {
    let base = base_url(app)?;
    let token = app.downloads.tokens().issue(r, session);
    Some(format!("{base}/media/{token}/{}", urlencoding::encode(name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_range_parsing() {
        let t = 1000;
        assert_eq!(parse_range(None, t), RangeReq::Full);
        assert_eq!(parse_range(Some("bytes=0-"), t), RangeReq::Part(0, 1000));
        assert_eq!(parse_range(Some("bytes=100-199"), t), RangeReq::Part(100, 200));
        assert_eq!(parse_range(Some("bytes=900-5000"), t), RangeReq::Part(900, 1000));
        assert_eq!(parse_range(Some("bytes=-100"), t), RangeReq::Part(900, 1000));
        assert_eq!(parse_range(Some("bytes=-5000"), t), RangeReq::Part(0, 1000));
        assert_eq!(parse_range(Some("bytes=1000-"), t), RangeReq::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=200-100"), t), RangeReq::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=0-1,5-6"), t), RangeReq::Full);
        assert_eq!(parse_range(Some("items=0-1"), t), RangeReq::Full);
    }
}
