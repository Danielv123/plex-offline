//! Plex API client: plex.tv account (sign-in, PIN link, server discovery, watchlist)
//! and Plex Media Server access (connection selection, library browsing, metadata,
//! downloads, timeline/scrobble, subtitles).
//!
//! Layout: `mod.rs` (types, plex.tv account/servers, connection selection, watchlist),
//! `server.rs` (`ServerConn`: PMS library/metadata/download/watch/subtitles),
//! `json.rs` (lenient JSON mapping), `live_tests.rs` (`#[ignore]` tests against the real account).
use crate::db::Db;
use crate::model::*;
use anyhow::{anyhow, bail, Context, Result};
use futures::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod errors;
mod extra;
pub mod json;
#[cfg(test)]
mod live_tests;
mod server;
mod ui_meta;
mod watchlist;

#[allow(unused_imports)] // API for other modules
pub use errors::{
    is_stale_connection_error, user_message, FriendlyError, RequestError, UnreachableError,
};
use errors::{request_error, send_retry};

use json::{v_arr, v_bool, v_i64, v_str};

/// Product name sent in X-Plex-Product.
pub const PRODUCT: &str = "Plex Offline";

const PLEX_TV: &str = "https://plex.tv";
const DISCOVER: &str = "https://discover.provider.plex.tv";
/// Timeout for ordinary metadata / API requests.
pub(crate) const META_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout of the quick `/identity` probe of the remembered best URI.
const BEST_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Timeout of each probe in the parallel connection race.
const RACE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// After the first successful probe, wait this long for a better-class connection.
const RACE_GRACE: Duration = Duration::from_millis(500);
/// How long a chosen connection is reused without re-probing.
const CONN_TTL: Duration = Duration::from_secs(600);
/// After a failed connect, further connects fail fast for this long (avoids probe storms offline).
const FAIL_TTL: Duration = Duration::from_secs(10);

/// Account-level client. Cheap to share (`&Plex` from App).
pub struct Plex {
    pub db: Db,
    pub client_id: String,
    pub http: reqwest::Client,
    // Serialize account changes with the publication of discovery/probe results.
    // Never hold this lock across the actual network requests.
    account_generation: Mutex<u64>,
    conns: Mutex<HashMap<String, (ServerConn, Instant)>>,
    fails: Mutex<HashMap<String, (Instant, UnreachableError)>>,
    connect_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    watchlist_cache: watchlist::SharedWatchlistCache,
}

/// A connected handle to one server (base URL chosen by probing). Cheap to clone.
#[derive(Clone, Debug)]
pub struct ServerConn {
    pub server_id: String,
    pub server_name: String,
    pub base_url: String,
    pub token: String,
    pub http: reqwest::Client,
    pub client_id: String,
}

/// PIN for the plex.tv/link sign-in flow.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pin {
    pub id: i64,
    pub code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub username: String,
    pub email: Option<String>,
    pub thumb: Option<String>,
    pub plex_pass: bool,
}

/// A library section (as shown in the browser UI).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Section {
    pub key: String,
    pub title: String,
    /// "movie" | "show" | other (ignored)
    pub kind: String,
}

/// Generic browse entry for UI listings (movies, shows, seasons, episodes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub server_id: String,
    pub rating_key: String,
    /// "movie" | "show" | "season" | "episode"
    pub kind: String,
    pub title: String,
    pub year: Option<i32>,
    pub summary: Option<String>,
    pub thumb: Option<String>,
    pub show_title: Option<String>,
    pub show_rating_key: Option<String>,
    pub season_index: Option<i32>,
    pub episode_index: Option<i32>,
    pub duration_ms: Option<i64>,
    pub view_offset_ms: Option<i64>,
    pub view_count: Option<i64>,
    pub last_viewed_at: Option<Millis>,
    /// For shows/seasons: counts.
    pub leaf_count: Option<i64>,
    pub viewed_leaf_count: Option<i64>,
    pub size_bytes: Option<i64>,
}

/// Remote watch state of one item as reported by the server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteWatch {
    pub rating_key: String,
    pub view_offset_ms: i64,
    pub view_count: i64,
    pub last_viewed_at: Option<Millis>,
    /// Plex `updatedAt` (seconds) is about metadata, not watch state; not used for conflicts.
    pub duration_ms: Option<i64>,
}

/// One stream of a media part (video/audio/subtitle).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamInfo {
    pub id: i64,
    /// 1 video, 2 audio, 3 subtitle
    pub stream_type: i32,
    pub codec: Option<String>,
    pub language_code: Option<String>,
    pub display_title: Option<String>,
    pub title: Option<String>,
    pub forced: bool,
    pub hearing_impaired: bool,
    /// Present for external (sidecar) streams: download path like /library/streams/123
    pub key: Option<String>,
    pub selected: bool,
}

/// Full metadata needed to download and play an item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemDetails {
    pub item: Item,
    pub streams: Vec<StreamInfo>,
    pub remote_watch: RemoteWatch,
    /// Other identifiers (e.g. "imdb://tt123", "tvdb://..."), used for subtitle search.
    pub guids: Vec<String>,
    /// Remote file name (basename) used for subtitle hashing heuristics.
    pub remote_file_name: Option<String>,
}

/// Candidate from a server-side subtitle search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleCandidate {
    /// Opaque key to pass to `select_subtitle`.
    pub key: String,
    pub language_code: Option<String>,
    pub codec: Option<String>,
    pub title: Option<String>,
    pub provider: Option<String>,
    pub score: Option<i64>,
    pub perfect_match: bool,
    pub hearing_impaired: bool,
    pub forced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    #[allow(dead_code)]
    Playing,
    #[allow(dead_code)]
    Paused,
    Stopped,
}

impl PlayState {
    pub fn as_str(&self) -> &'static str {
        match self {
            PlayState::Playing => "playing",
            PlayState::Paused => "paused",
            PlayState::Stopped => "stopped",
        }
    }
}

/// Non-2xx HTTP response from Plex. Wrapped in `anyhow::Error`; use [`http_status`] to inspect.
#[derive(Debug, thiserror::Error)]
#[error("HTTP {status} for {what}{}", .message.as_deref().map(|m| format!(": {m}")).unwrap_or_default())]
pub struct HttpStatusError {
    pub status: u16,
    /// Request description (method + path, never contains tokens).
    pub what: String,
    pub message: Option<String>,
}

/// The HTTP status if this error came from a non-2xx Plex response.
pub fn http_status(e: &anyhow::Error) -> Option<u16> {
    e.chain()
        .find_map(|c| c.downcast_ref::<HttpStatusError>())
        .map(|h| h.status)
}

/// True if the error is a network-level failure (DNS, connect, timeout, connection reset),
/// i.e. "offline / unreachable" rather than an API-level error.
pub fn is_network_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        if let Some(r) = c.downcast_ref::<reqwest::Error>() {
            return r.is_connect() || r.is_timeout() || r.is_request() || r.is_body();
        }
        c.is::<std::io::Error>() || c.is::<UnreachableError>()
    })
}

/// Computer name for X-Plex-Device-Name.
pub fn device_name() -> String {
    if cfg!(feature = "tizen") {
        return "Samsung TV".to_string();
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Windows PC".to_string())
}

/// Add the standard X-Plex headers (+ token when given) to a request.
pub(crate) fn plex_headers(
    rb: reqwest::RequestBuilder,
    client_id: &str,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    let (platform, device) = if cfg!(feature = "tizen") {
        ("Tizen", "TV")
    } else {
        ("Windows", "Windows")
    };
    let mut rb = rb
        .header("X-Plex-Client-Identifier", client_id)
        .header("X-Plex-Product", PRODUCT)
        .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
        .header("X-Plex-Platform", platform)
        .header("X-Plex-Device", device)
        .header("X-Plex-Device-Name", device_name())
        .header("Accept", "application/json");
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        rb = rb.header("X-Plex-Token", t);
    }
    rb
}

/// Turn a non-2xx response into an `HttpStatusError` (with a short message from the body).
pub(crate) async fn check_status(resp: reqwest::Response, what: &str) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    Err(HttpStatusError {
        status: status.as_u16(),
        what: what.to_string(),
        message: error_message(&body),
    }
    .into())
}

/// Extract a human-readable error message from a Plex error body (JSON or HTML/plain).
fn error_message(body: &str) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(m) = v_arr(&v, "errors")
            .first()
            .and_then(|e| v_str(e.get("message")))
        {
            return Some(m);
        }
        if let Some(m) = v_str(v.get("error")) {
            return Some(m);
        }
    }
    let t = body.trim();
    if t.is_empty() || t.starts_with('<') {
        return None;
    }
    Some(t.chars().take(200).collect())
}

/// Friendly sign-in errors on top of the `HttpStatusError` (kept for programmatic checks).
fn sign_in_error(e: anyhow::Error, had_otp: bool) -> anyhow::Error {
    let Some(h) = e.downcast_ref::<HttpStatusError>() else {
        return e;
    };
    let msg = h.message.clone().unwrap_or_default().to_ascii_lowercase();
    let friendly = match h.status {
        _ if msg.contains("verification code")
            || msg.contains("two-factor")
            || msg.contains("2fa") =>
        {
            if had_otp {
                "Wrong two-factor code — try the current 6-digit code"
            } else {
                "This account uses two-factor authentication — enter the 6-digit code"
            }
        }
        401 | 422 => "Wrong email/username or password",
        429 => "Too many sign-in attempts — wait a minute and try again",
        _ => return e,
    };
    e.context(FriendlyError(friendly.to_string()))
}

fn map_account(v: &Value) -> Account {
    Account {
        username: v_str(v.get("username"))
            .or_else(|| v_str(v.get("title")))
            .or_else(|| v_str(v.get("friendlyName")))
            .unwrap_or_default(),
        email: v_str(v.get("email")),
        thumb: v_str(v.get("thumb")),
        plex_pass: v
            .get("subscription")
            .map(|s| v_bool(s.get("active")))
            .unwrap_or(false),
    }
}

/// Connection preference class: 0 local direct, 1 remote direct, 2 relay.
fn conn_class(c: &ServerConnection) -> usize {
    if c.relay {
        2
    } else if c.local {
        0
    } else {
        1
    }
}

impl Plex {
    pub fn new(db: Db, client_id: String) -> Result<Plex> {
        let http = reqwest::Client::builder()
            .use_rustls_tls()
            .connect_timeout(Duration::from_secs(10))
            // No total timeout on the client: downloads are huge. Idle reads fail after 60s so
            // stalled transfers error out and can resume. Metadata requests set their own timeout.
            .read_timeout(Duration::from_secs(60))
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(30))
            .user_agent(concat!("PlexOffline/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Plex {
            db,
            client_id,
            http,
            account_generation: Mutex::new(0),
            conns: Mutex::new(HashMap::new()),
            fails: Mutex::new(HashMap::new()),
            connect_locks: Mutex::new(HashMap::new()),
            watchlist_cache: Default::default(),
        })
    }

    /// The stored plex.tv account token, or an error if not signed in.
    pub fn account_token(&self) -> Result<String> {
        self.db
            .account_token()?
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow!("not signed in to Plex"))
    }

    fn tv(
        &self,
        method: reqwest::Method,
        url: &str,
        token: Option<&str>,
    ) -> reqwest::RequestBuilder {
        plex_headers(self.http.request(method, url), &self.client_id, token).timeout(META_TIMEOUT)
    }

    // ----- account -----
    /// Sign in with username/email + password (+ optional 2FA code). Stores the token.
    pub async fn sign_in(&self, login: &str, password: &str, otp: Option<&str>) -> Result<Account> {
        let mut form: Vec<(&str, &str)> = vec![
            ("login", login),
            ("password", password),
            ("rememberMe", "true"),
        ];
        if let Some(code) = otp.map(str::trim).filter(|c| !c.is_empty()) {
            form.push(("verificationCode", code));
        }
        let resp = self
            .tv(
                reqwest::Method::POST,
                &format!("{PLEX_TV}/api/v2/users/signin"),
                None,
            )
            .form(&form);
        let resp = send_retry(resp, 0)
            .await
            .map_err(|e| request_error(e, "plex.tv", "Plex sign-in"))?;
        let has_otp = form.iter().any(|(k, _)| *k == "verificationCode");
        let resp = check_status(resp, "Plex sign-in")
            .await
            .map_err(|e| sign_in_error(e, has_otp))?;
        let v: Value = resp.json().await.context("invalid sign-in response")?;
        let token = v_str(v.get("authToken"))
            .ok_or_else(|| anyhow!("sign-in response contained no token"))?;
        self.update_account(|db| db.set_account_token(Some(&token)))?;
        Ok(map_account(&v))
    }

    /// Start a plex.tv/link PIN flow.
    pub async fn pin_start(&self) -> Result<Pin> {
        let resp = self.tv(
            reqwest::Method::POST,
            &format!("{PLEX_TV}/api/v2/pins?strong=true"),
            None,
        );
        let resp = send_retry(resp, 0)
            .await
            .map_err(|e| request_error(e, "plex.tv", "PIN create"))?;
        let v: Value = check_status(resp, "plex.tv PIN create")
            .await?
            .json()
            .await?;
        Ok(Pin {
            id: v_i64(v.get("id")).ok_or_else(|| anyhow!("PIN response without id"))?,
            code: v_str(v.get("code")).ok_or_else(|| anyhow!("PIN response without code"))?,
        })
    }

    /// URL the user opens to approve a (strong) PIN: Plex's auth app.
    pub fn pin_auth_url(&self, pin: &Pin) -> String {
        format!(
            "https://app.plex.tv/auth#?clientID={}&code={}&context%5Bdevice%5D%5Bproduct%5D={}",
            urlencoding::encode(&self.client_id),
            urlencoding::encode(&pin.code),
            urlencoding::encode(PRODUCT)
        )
    }

    /// Poll a PIN; on success stores the token and returns the account.
    pub async fn pin_check(&self, id: i64) -> Result<Option<Account>> {
        if !self.pin_sign_in(id).await? {
            return Ok(None);
        }
        Ok(Some(self.account().await?.unwrap_or(Account {
            username: String::new(),
            email: None,
            thumb: None,
            plex_pass: false,
        })))
    }

    /// A TV only needs the approval. Do not make a second network request
    /// between saving the token and reporting that sign-in succeeded.
    pub async fn pin_sign_in(&self, id: i64) -> Result<bool> {
        let resp = self.tv(
            reqwest::Method::GET,
            &format!("{PLEX_TV}/api/v2/pins/{id}"),
            None,
        );
        let resp = send_retry(resp, 2)
            .await
            .map_err(|e| request_error(e, "plex.tv", "PIN check"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            bail!("PIN expired or unknown; start again");
        }
        let v: Value = check_status(resp, "plex.tv PIN check")
            .await?
            .json()
            .await?;
        let Some(token) = v_str(v.get("authToken")).filter(|t| !t.is_empty()) else {
            return Ok(false);
        };
        self.update_account(|db| db.set_account_token(Some(&token)))?;
        Ok(true)
    }

    /// The signed-in account (None if not signed in or the token was rejected).
    pub async fn account(&self) -> Result<Option<Account>> {
        let Some(token) = self.db.account_token()?.filter(|t| !t.is_empty()) else {
            return Ok(None);
        };
        let resp = self.tv(
            reqwest::Method::GET,
            &format!("{PLEX_TV}/api/v2/user"),
            Some(&token),
        );
        let resp = send_retry(resp, 2)
            .await
            .map_err(|e| request_error(e, "plex.tv", "GET user"))?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Ok(None);
        }
        let v: Value = check_status(resp, "plex.tv user").await?.json().await?;
        Ok(Some(map_account(&v)))
    }

    pub fn sign_out(&self) -> Result<()> {
        self.update_account(|db| db.set_account_token(None))
    }

    pub fn disconnect(&self) -> Result<()> {
        self.update_account(Db::forget_account)
    }

    fn lock_account(&self) -> std::sync::MutexGuard<'_, u64> {
        self.account_generation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn update_account(&self, change: impl FnOnce(&Db) -> Result<()>) -> Result<()> {
        let mut generation = self.lock_account();
        change(&self.db)?;
        *generation = generation.wrapping_add(1);
        self.conns.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.fails.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.clear_watchlist_cache();
        Ok(())
    }

    // ----- servers -----
    /// Refresh the server list from plex.tv (stores into db). Falls back to db when offline.
    pub async fn refresh_servers(&self) -> Result<Vec<ServerInfo>> {
        let token = self.account_token()?;
        let url = format!("{PLEX_TV}/api/v2/resources?includeHttps=1&includeRelay=1&includeIPv6=0");
        let resp = match send_retry(self.tv(reqwest::Method::GET, &url, Some(&token)), 2).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("plex.tv unreachable, using stored server list: {e}");
                return self.db.servers();
            }
        };
        if resp.status().is_server_error() {
            tracing::warn!(
                "plex.tv resources returned {}, using stored server list",
                resp.status()
            );
            return self.db.servers();
        }
        let v: Value = check_status(resp, "plex.tv resources")
            .await?
            .json()
            .await?;
        self.save_servers(&token, json::map_resources(&v))
    }

    fn save_servers(&self, token: &str, fresh: Vec<ServerInfo>) -> Result<Vec<ServerInfo>> {
        let _guard = self.lock_account();
        if self.db.account_token()?.as_deref() != Some(token) {
            bail!("Plex account changed during server discovery");
        }
        for s in &fresh {
            // Changed token/connections: drop any cached connection so it is re-probed.
            if let Some(old) = self.db.server(&s.id)? {
                let old_uris: Vec<&str> = old.connections.iter().map(|c| c.uri.as_str()).collect();
                let new_uris: Vec<&str> = s.connections.iter().map(|c| c.uri.as_str()).collect();
                if old.access_token != s.access_token || old_uris != new_uris {
                    self.invalidate(&s.id);
                }
            }
            self.db.upsert_server(s)?;
        }
        let ids: Vec<&str> = fresh.iter().map(|s| s.id.as_str()).collect();
        Ok(self
            .db
            .servers()?
            .into_iter()
            .filter(|s| ids.contains(&s.id.as_str()))
            .collect())
    }

    /// Connect to a server: tries best_uri first, then probes all connections in parallel
    /// (local first, relay last), remembers the winner. Errors if unreachable.
    pub async fn connect(&self, server_id: &str) -> Result<ServerConn> {
        if let Some(c) = self.cached(server_id) {
            return Ok(c);
        }
        // One connect per server at a time; concurrent callers wait and reuse the result.
        let lock = {
            let mut locks = self.connect_locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.entry(server_id.to_string()).or_default().clone()
        };
        let _guard = lock.lock().await;
        if let Some(c) = self.cached(server_id) {
            return Ok(c);
        }
        if let Some((at, err)) = self
            .fails
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(server_id)
        {
            if at.elapsed() < FAIL_TTL {
                return Err(err.clone().into());
            }
        }
        let generation = *self.lock_account();
        let res = self.connect_uncached(server_id).await;
        let current = self.lock_account();
        if *current != generation {
            bail!("Plex account changed while connecting");
        }
        match &res {
            Ok(conn) => {
                self.fails
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(server_id);
                self.conns
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(server_id.to_string(), (conn.clone(), Instant::now()));
                if let Err(e) = self.db.set_server_best_uri(server_id, Some(&conn.base_url)) {
                    tracing::warn!("could not persist best uri: {e:#}");
                }
            }
            Err(e) => {
                if let Some(u) = e.downcast_ref::<UnreachableError>() {
                    self.fails
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(server_id.to_string(), (Instant::now(), u.clone()));
                }
            }
        }
        res
    }

    fn cached(&self, server_id: &str) -> Option<ServerConn> {
        let map = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        map.get(server_id)
            .filter(|(_, at)| at.elapsed() < CONN_TTL)
            .map(|(c, _)| c.clone())
    }

    async fn connect_uncached(&self, server_id: &str) -> Result<ServerConn> {
        let info = self
            .db
            .server(server_id)?
            .ok_or_else(|| anyhow!("unknown server {server_id}"))?;
        let token = if info.access_token.is_empty() {
            self.account_token()?
        } else {
            info.access_token.clone()
        };
        let make = |uri: &str| {
            ServerConn::new(
                &info.id,
                &info.name,
                uri,
                &token,
                self.http.clone(),
                &self.client_id,
            )
        };

        // 1) The remembered URI (unless it was a relay: then look for something better first).
        let best = info.best_uri.clone().filter(|b| {
            !info
                .connections
                .iter()
                .any(|c| c.relay && c.uri.trim_end_matches('/') == b.trim_end_matches('/'))
        });
        if let Some(b) = &best {
            let conn = make(b);
            match conn.probe(BEST_PROBE_TIMEOUT).await {
                Ok(()) => return Ok(conn),
                Err(e) => tracing::debug!("best uri for {} failed: {e:#}", info.name),
            }
        }

        // 2) Race all connections.
        let mut cands: Vec<(usize, String)> = Vec::new();
        for c in &info.connections {
            let uri = c.uri.trim_end_matches('/').to_string();
            if Some(&uri)
                == best
                    .as_ref()
                    .map(|b| b.trim_end_matches('/').to_string())
                    .as_ref()
            {
                continue;
            }
            if !cands.iter().any(|(_, u)| *u == uri) {
                cands.push((conn_class(c), uri));
            }
        }
        if cands.is_empty() {
            return Err(UnreachableError {
                server: info.name.clone(),
                details: "no other connections known".into(),
            }
            .into());
        }
        let mut pending = [0usize; 3];
        let mut futs = FuturesUnordered::new();
        for (class, uri) in cands {
            pending[class] += 1;
            let conn = make(&uri);
            futs.push(async move {
                let r = conn.probe(RACE_PROBE_TIMEOUT).await;
                (class, conn, r)
            });
        }
        let mut winner: Option<(usize, ServerConn)> = None;
        let mut deadline: Option<tokio::time::Instant> = None;
        let mut errors: Vec<String> = Vec::new();
        loop {
            if let Some((wc, _)) = &winner {
                if pending[..*wc].iter().all(|n| *n == 0) {
                    break;
                }
            }
            let next = match deadline {
                Some(d) => match tokio::time::timeout_at(d, futs.next()).await {
                    Ok(n) => n,
                    Err(_) => break,
                },
                None => futs.next().await,
            };
            let Some((class, conn, r)) = next else { break };
            pending[class] -= 1;
            match r {
                Ok(()) => {
                    if winner.as_ref().map_or(true, |(wc, _)| class < *wc) {
                        winner = Some((class, conn));
                    }
                    deadline.get_or_insert_with(|| tokio::time::Instant::now() + RACE_GRACE);
                }
                Err(e) => errors.push(format!("{}: {e:#}", conn.base_url)),
            }
        }
        match winner {
            Some((_, conn)) => {
                tracing::info!("connected to {} via {}", info.name, conn.base_url);
                Ok(conn)
            }
            None => Err(UnreachableError {
                server: info.name.clone(),
                details: errors.join("; "),
            }
            .into()),
        }
    }

    /// Forget the cached connection for a server so the next connect re-probes.
    pub fn invalidate(&self, server_id: &str) {
        self.conns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(server_id);
        self.fails
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(server_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn late_server_discovery_cannot_restore_disconnected_credentials() -> Result<()> {
        let db = Db::open_in_memory()?;
        let plex = Plex::new(db.clone(), "test".into())?;
        let resource = ServerInfo {
            id: "old".into(),
            name: "Old server".into(),
            access_token: "server-token".into(),
            owned: true,
            connections: vec![],
            best_uri: None,
            last_seen: None,
        };
        db.set_account_token(Some("first"))?;
        assert_eq!(plex.save_servers("first", vec![resource.clone()])?.len(), 1);
        plex.disconnect()?;
        assert!(db.account_token()?.is_none());
        assert!(plex.save_servers("first", vec![resource.clone()]).is_err());
        db.set_account_token(Some("second"))?;
        assert!(plex.save_servers("first", vec![resource]).is_err());
        assert!(db.servers()?.is_empty());
        Ok(())
    }

    #[test]
    fn account_mapping() {
        let a = map_account(
            &json!({"username": "bob", "email": "b@x", "thumb": "https://t", "subscription": {"active": true}}),
        );
        assert_eq!(a.username, "bob");
        assert!(a.plex_pass);
        let a = map_account(&json!({"title": "t", "subscription": {"active": false}}));
        assert_eq!(a.username, "t");
        assert!(!a.plex_pass);
    }

    #[test]
    fn errors() {
        assert_eq!(
            error_message(
                r#"{"errors":[{"code":1029,"message":"Please enter the verification code"}]}"#
            )
            .as_deref(),
            Some("Please enter the verification code")
        );
        assert_eq!(error_message("<html>bad</html>"), None);
        let e: anyhow::Error = HttpStatusError {
            status: 404,
            what: "GET /x".into(),
            message: None,
        }
        .into();
        let e = e.context("outer");
        assert_eq!(http_status(&e), Some(404));
        assert!(!is_network_error(&e));
    }

    #[test]
    fn classes() {
        let c = |local, relay| ServerConnection {
            uri: String::new(),
            local,
            relay,
        };
        assert_eq!(conn_class(&c(true, false)), 0);
        assert_eq!(conn_class(&c(false, false)), 1);
        assert_eq!(conn_class(&c(true, true)), 2);
    }

    #[tokio::test]
    async fn connect_offline_fails_fast_and_caches_failure() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_server(&ServerInfo {
            id: "srv".into(),
            name: "Dead".into(),
            access_token: "tok".into(),
            owned: true,
            // Port 1 on localhost: connection refused immediately.
            connections: vec![
                ServerConnection {
                    uri: "http://127.0.0.1:1".into(),
                    local: true,
                    relay: false,
                },
                ServerConnection {
                    uri: "http://127.0.0.1:2".into(),
                    local: false,
                    relay: true,
                },
            ],
            best_uri: Some("http://127.0.0.1:1".into()),
            last_seen: None,
        })
        .unwrap();
        let plex = Plex::new(db, "test-client".into()).unwrap();
        let t = Instant::now();
        let err = plex.connect("srv").await.unwrap_err();
        assert!(format!("{err:#}").contains("unreachable"), "{err:#}");
        assert!(t.elapsed() < Duration::from_secs(9));
        // second call hits the failure cache
        let t = Instant::now();
        assert!(plex.connect("srv").await.is_err());
        assert!(t.elapsed() < Duration::from_millis(100));
        plex.invalidate("srv");
        assert!(plex.connect("unknown").await.is_err());
    }
}
