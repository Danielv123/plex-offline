//! `ServerConn`: Plex Media Server API (library browsing, metadata, downloads,
//! timeline/scrobble, subtitles).
use super::errors::{request_error, send_retry, with_retry};
use super::json::{self, container, v_arr, v_i32, v_i64, v_str};
use super::*;
use anyhow::{anyhow, Result};
use reqwest::Method;
use serde_json::Value;
use std::time::Duration;

const LIBRARY_ID: &str = "com.plexapp.plugins.library";
/// Subtitle search makes the server query online providers: allow more time.
const SUBTITLE_TIMEOUT: Duration = Duration::from_secs(90);
/// Timeout for `get_bytes` (subtitles, thumbs).
const BYTES_TIMEOUT: Duration = Duration::from_secs(60);

impl ServerConn {
    /// Build a connection handle directly (used by `Plex::connect`; handy for tests against a mock PMS).
    pub fn new(
        server_id: &str,
        server_name: &str,
        base_url: &str,
        token: &str,
        http: reqwest::Client,
        client_id: &str,
    ) -> Self {
        ServerConn {
            server_id: server_id.to_string(),
            server_name: server_name.to_string(),
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http,
            client_id: client_id.to_string(),
        }
    }

    /// Absolute URL for a server path (absolute URLs are passed through).
    pub fn url(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else if path.starts_with('/') {
            format!("{}{}", self.base_url.trim_end_matches('/'), path)
        } else {
            format!("{}/{}", self.base_url.trim_end_matches('/'), path)
        }
    }

    /// A request with standard headers. The server token is only sent to this server.
    fn req(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let url = self.url(path);
        let ours = url.starts_with(self.base_url.trim_end_matches('/'));
        super::plex_headers(
            self.http.request(method, &url),
            &self.client_id,
            ours.then_some(self.token.as_str()),
        )
    }

    /// Send + status check. `retries`: extra attempts on stale pooled connections
    /// (only for idempotent requests).
    async fn send(
        &self,
        rb: reqwest::RequestBuilder,
        what: String,
        retries: u32,
    ) -> Result<reqwest::Response> {
        let resp = send_retry(rb, retries)
            .await
            .map_err(|e| request_error(e, &self.server_name, &what))?;
        super::check_status(resp, &what).await
    }

    /// Idempotent GET returning the full body; the request and the body read are retried
    /// together on stale-connection errors.
    async fn get_body(
        &self,
        path: &str,
        query: &[(&str, String)],
        timeout: Duration,
    ) -> Result<bytes::Bytes> {
        let bare = path.split('?').next().unwrap_or(path).to_string();
        let what = format!("GET {bare}");
        with_retry(2, || async {
            let rb = self.req(Method::GET, path).query(query).timeout(timeout);
            let resp = self.send(rb, what.clone(), 0).await?;
            resp.bytes()
                .await
                .map_err(|e| request_error(e, &self.server_name, &what))
        })
        .await
    }

    async fn get_json(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        let bytes = self.get_body(path, query, META_TIMEOUT).await?;
        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|e| anyhow!("invalid JSON from {path}: {e}"))
    }

    async fn simple(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        retries: u32,
    ) -> Result<()> {
        let rb = self
            .req(method.clone(), path)
            .query(query)
            .timeout(META_TIMEOUT);
        self.send(rb, format!("{method} {path}"), retries)
            .await
            .map(|_| ())
    }

    /// Quick reachability check (`/identity`), verifying the machine identifier.
    pub async fn probe(&self, timeout: Duration) -> Result<()> {
        let rb = self.req(Method::GET, "/identity").timeout(timeout);
        let resp = rb.send().await.map_err(|e| anyhow!(e.without_url()))?;
        let resp = super::check_status(resp, "GET /identity").await?;
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if let Some(mid) = v_str(container(&v).get("machineIdentifier")) {
            if mid != self.server_id {
                return Err(anyhow!("different server answered ({mid})"));
            }
        }
        Ok(())
    }

    pub async fn sections(&self) -> Result<Vec<Section>> {
        let v = self.get_json("/library/sections", &[]).await?;
        Ok(v_arr(container(&v), "Directory")
            .iter()
            .filter_map(json::map_section)
            .collect())
    }

    /// Browse a section. `start`/`size` page; `sort` like "titleSort" or "addedAt:desc"; optional `unwatched` filter.
    pub async fn browse(
        &self,
        section: &str,
        start: usize,
        size: usize,
        sort: Option<&str>,
        unwatched: bool,
    ) -> Result<(Vec<Entry>, usize)> {
        let mut q: Vec<(&str, String)> = vec![
            ("X-Plex-Container-Start", start.to_string()),
            ("X-Plex-Container-Size", size.to_string()),
        ];
        if let Some(s) = sort.filter(|s| !s.is_empty()) {
            q.push(("sort", s.to_string()));
        }
        if unwatched {
            // Shows: "has unwatched episodes" is `unwatchedLeaves=1` (`unwatched=1` means "never
            // touched" for shows, and `unwatchedLeaves` matches nothing in movie sections).
            let kind = self
                .sections()
                .await?
                .into_iter()
                .find(|s| s.key == section)
                .map(|s| s.kind);
            if kind.as_deref() == Some("show") {
                q.push(("unwatchedLeaves", "1".into()));
            } else {
                q.push(("unwatched", "1".into()));
            }
        }
        let v = self
            .get_json(&format!("/library/sections/{section}/all"), &q)
            .await?;
        let entries = json::map_entries(&self.server_id, &v);
        let c = container(&v);
        let total = v_i64(c.get("totalSize"))
            .or_else(|| v_i64(c.get("size")))
            .map(|t| t as usize)
            .unwrap_or(start + entries.len());
        Ok((entries, total))
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Entry>> {
        let v = self
            .get_json(
                "/hubs/search",
                &[("query", query.to_string()), ("limit", "30".into())],
            )
            .await?;
        let mut out = Vec::new();
        for hub in v_arr(container(&v), "Hub") {
            let t = v_str(hub.get("type")).unwrap_or_default();
            if !matches!(t.as_str(), "movie" | "show" | "season" | "episode") {
                continue;
            }
            out.extend(
                v_arr(hub, "Metadata")
                    .iter()
                    .filter_map(|m| json::map_entry(&self.server_id, m)),
            );
        }
        Ok(out)
    }

    /// Children: show -> seasons, season -> episodes.
    pub async fn children(&self, rating_key: &str) -> Result<Vec<Entry>> {
        let v = self
            .get_json(&format!("/library/metadata/{rating_key}/children"), &[])
            .await?;
        Ok(json::map_entries(&self.server_id, &v))
    }

    /// All episodes of a show in (season, episode) order, including watch state.
    pub async fn show_episodes(&self, show_rating_key: &str) -> Result<Vec<Entry>> {
        let v = self
            .get_json(
                &format!("/library/metadata/{show_rating_key}/allLeaves"),
                &[],
            )
            .await?;
        let mut eps: Vec<Entry> = json::map_entries(&self.server_id, &v)
            .into_iter()
            .filter(|e| e.kind == "episode")
            .collect();
        eps.sort_by_key(|e| {
            (
                e.season_index.unwrap_or(i32::MAX),
                e.episode_index.unwrap_or(i32::MAX),
            )
        });
        Ok(eps)
    }

    pub async fn on_deck(&self) -> Result<Vec<Entry>> {
        let v = self.get_json("/library/onDeck", &[]).await?;
        Ok(json::map_entries(&self.server_id, &v))
    }

    /// Full details for a movie/episode (part key, size, streams, watch state).
    pub async fn details(&self, rating_key: &str) -> Result<ItemDetails> {
        let v = self
            .get_json(&format!("/library/metadata/{rating_key}"), &[])
            .await?;
        json::map_details(&self.server_id, &v)
    }

    /// Watch state for many items (batched `/library/metadata/a,b,c`). Missing items are omitted.
    pub async fn watch_states(&self, rating_keys: &[String]) -> Result<Vec<RemoteWatch>> {
        Ok(self
            .metadata_batch(rating_keys)
            .await?
            .iter()
            .filter_map(json::map_remote_watch)
            .collect())
    }

    /// Browse entries for many items (batched), in the order of `rating_keys`.
    /// Items that no longer exist are omitted.
    pub async fn metadata_entries(&self, rating_keys: &[String]) -> Result<Vec<Entry>> {
        let mut by_key: std::collections::HashMap<String, Entry> = self
            .metadata_batch(rating_keys)
            .await?
            .iter()
            .filter_map(|m| json::map_entry(&self.server_id, m))
            .map(|e| (e.rating_key.clone(), e))
            .collect();
        Ok(rating_keys
            .iter()
            .filter_map(|k| by_key.remove(k.trim()))
            .collect())
    }

    /// `Metadata` elements for many keys via `/library/metadata/a,b,c` (chunks of 50).
    async fn metadata_batch(&self, rating_keys: &[String]) -> Result<Vec<Value>> {
        let mut out: Vec<Value> = Vec::with_capacity(rating_keys.len());
        for chunk in rating_keys.chunks(50) {
            let keys: Vec<&str> = chunk
                .iter()
                .map(|k| k.trim())
                .filter(|k| !k.is_empty())
                .collect();
            if keys.is_empty() {
                continue;
            }
            let path = format!("/library/metadata/{}", keys.join(","));
            let v = match self.get_json(&path, &[]).await {
                Ok(v) => v,
                // A single deleted item makes the whole batch 404: fall back to one by one.
                Err(e) if http_status(&e) == Some(404) && keys.len() > 1 => {
                    for k in keys {
                        match self.get_json(&format!("/library/metadata/{k}"), &[]).await {
                            Ok(v) => out.extend(v_arr(container(&v), "Metadata").iter().cloned()),
                            Err(e) if http_status(&e) == Some(404) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    continue;
                }
                Err(e) if http_status(&e) == Some(404) => continue,
                Err(e) => return Err(e),
            };
            out.extend(v_arr(container(&v), "Metadata").iter().cloned());
        }
        Ok(out)
    }

    /// GET a server path with optional Range header (start byte). Returns the raw response
    /// (status 200 or 206) so the caller can stream it.
    #[allow(dead_code)]
    pub async fn get_stream(
        &self,
        path: &str,
        range_start: Option<u64>,
    ) -> Result<reqwest::Response> {
        let mut rb = self
            .req(Method::GET, path)
            .header("Accept-Encoding", "identity");
        let bare = path.split('?').next().unwrap_or(path);
        if bare.contains("/library/parts/") && !path.contains("download=1") {
            rb = rb.query(&[("download", "1")]);
        }
        if let Some(start) = range_start {
            rb = rb.header("Range", format!("bytes={start}-"));
        }
        // No total timeout (huge files); the client's read timeout catches stalls.
        self.send(rb, format!("GET {bare}"), 2).await
    }

    /// Download a small resource fully (thumbs, subtitle files).
    pub async fn get_bytes(&self, path: &str) -> Result<Vec<u8>> {
        Ok(self.get_body(path, &[], BYTES_TIMEOUT).await?.to_vec())
    }

    /// Report playback progress (`/:/timeline`).
    pub async fn timeline(
        &self,
        rating_key: &str,
        state: PlayState,
        time_ms: i64,
        duration_ms: i64,
    ) -> Result<()> {
        let q = [
            ("ratingKey", rating_key.to_string()),
            ("key", format!("/library/metadata/{rating_key}")),
            ("identifier", LIBRARY_ID.to_string()),
            ("state", state.as_str().to_string()),
            ("time", time_ms.max(0).to_string()),
            ("duration", duration_ms.max(0).to_string()),
        ];
        self.simple(Method::GET, "/:/timeline", &q, 1).await
    }

    /// Set the resume point without playback session (`/:/progress`).
    pub async fn set_progress(&self, rating_key: &str, time_ms: i64) -> Result<()> {
        let q = [
            ("key", rating_key.to_string()),
            ("identifier", LIBRARY_ID.to_string()),
            ("time", time_ms.max(0).to_string()),
            ("state", "stopped".to_string()),
        ];
        self.simple(Method::GET, "/:/progress", &q, 1).await
    }

    pub async fn scrobble(&self, rating_key: &str) -> Result<()> {
        self.simple(
            Method::GET,
            "/:/scrobble",
            &[
                ("identifier", LIBRARY_ID.into()),
                ("key", rating_key.to_string()),
            ],
            // Not idempotent (increments viewCount): never retried.
            0,
        )
        .await
    }

    pub async fn unscrobble(&self, rating_key: &str) -> Result<()> {
        self.simple(
            Method::GET,
            "/:/unscrobble",
            &[
                ("identifier", LIBRARY_ID.into()),
                ("key", rating_key.to_string()),
            ],
            1,
        )
        .await
    }

    /// Server-side subtitle search (uses the server's configured agents, e.g. OpenSubtitles).
    pub async fn search_subtitles(
        &self,
        rating_key: &str,
        language: &str,
    ) -> Result<Vec<SubtitleCandidate>> {
        let path = format!("/library/metadata/{rating_key}/subtitles");
        let body = self
            .get_body(
                &path,
                &[("language", language.to_string())],
                SUBTITLE_TIMEOUT,
            )
            .await?;
        let v: Value =
            serde_json::from_slice(&body).map_err(|e| anyhow!("invalid JSON from {path}: {e}"))?;
        let mut c: Vec<SubtitleCandidate> = v_arr(container(&v), "Stream")
            .iter()
            .filter(|s| v_i32(s.get("streamType")).map_or(true, |t| t == 3))
            .filter_map(json::map_subtitle_candidate)
            .collect();
        // Best first: perfect matches, then score.
        c.sort_by_key(|x| {
            (
                std::cmp::Reverse(x.perfect_match),
                std::cmp::Reverse(x.score.unwrap_or(0)),
            )
        });
        Ok(c)
    }

    /// Select a search result so the server downloads it, then return the new external
    /// stream (with `key`) so it can be downloaded with `get_bytes`.
    #[allow(dead_code)]
    pub async fn select_subtitle(
        &self,
        rating_key: &str,
        cand: &SubtitleCandidate,
    ) -> Result<StreamInfo> {
        let before: Vec<i64> = self
            .details(rating_key)
            .await?
            .streams
            .iter()
            .map(|s| s.id)
            .collect();
        let b = |x: bool| if x { "1" } else { "0" }.to_string();
        let mut q: Vec<(&str, String)> = vec![
            ("key", cand.key.clone()),
            ("hearingImpaired", b(cand.hearing_impaired)),
            ("forced", b(cand.forced)),
        ];
        if let Some(c) = &cand.codec {
            q.push(("codec", c.clone()));
        }
        if let Some(l) = &cand.language_code {
            q.push(("language", l.clone()));
        }
        if let Some(p) = &cand.provider {
            q.push(("providerTitle", p.clone()));
        }
        let path = format!("/library/metadata/{rating_key}/subtitles");
        let rb = self
            .req(Method::PUT, &path)
            .query(&q)
            .timeout(SUBTITLE_TIMEOUT);
        self.send(rb, format!("PUT {path}"), 0).await?;

        // The server attaches the subtitle as a sidecar stream; it normally shows up at once.
        let lang = cand.language_code.as_deref().map(str::to_ascii_lowercase);
        for attempt in 0..6 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
            }
            let d = self.details(rating_key).await?;
            let subs: Vec<&StreamInfo> = d
                .streams
                .iter()
                .filter(|s| s.stream_type == 3 && s.key.is_some())
                .filter(|s| match (&lang, &s.language_code) {
                    (Some(l), Some(sl)) => sl.eq_ignore_ascii_case(l),
                    _ => true,
                })
                .collect();
            let fresh = subs
                .iter()
                .filter(|s| !before.contains(&s.id))
                .max_by_key(|s| s.id);
            let titled = || {
                subs.iter()
                    .filter(|s| s.title.is_some() && s.title == cand.title)
                    .max_by_key(|s| s.id)
            };
            if let Some(s) = fresh.or_else(titled) {
                return Ok((*s).clone());
            }
            if attempt == 5 {
                if let Some(s) = subs.iter().max_by_key(|s| s.id) {
                    return Ok((*s).clone());
                }
            }
        }
        Err(anyhow!("server did not attach the selected subtitle"))
    }

    /// Find an item on this server by plex.tv guid (`plex://movie/...`), falling back to a
    /// title(/year) search. `kind` is "movie" or "show".
    pub async fn resolve(
        &self,
        guid: Option<&str>,
        kind: &str,
        title: &str,
        year: Option<i32>,
    ) -> Result<Option<Entry>> {
        if let Some(g) = guid.filter(|g| !g.is_empty()) {
            let v = self
                .get_json("/library/all", &[("guid", g.to_string())])
                .await?;
            let found = json::map_entries(&self.server_id, &v)
                .into_iter()
                .find(|e| kind.is_empty() || e.kind == kind);
            if found.is_some() {
                return Ok(found);
            }
        }
        if title.is_empty() {
            return Ok(None);
        }
        let norm = |s: &str| {
            s.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        };
        let want = norm(title);
        Ok(self.search(title).await?.into_iter().find(|e| {
            (kind.is_empty() || e.kind == kind)
                && norm(&e.title) == want
                && match (year, e.year) {
                    (Some(a), Some(b)) => (a - b).abs() <= 1,
                    _ => true,
                }
        }))
    }
}
