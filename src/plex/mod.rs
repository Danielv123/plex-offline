//! Plex API client: plex.tv account (sign-in, PIN link, server discovery, watchlist)
//! and Plex Media Server access (connection selection, library browsing, metadata,
//! downloads, timeline/scrobble, subtitles).
//!
//! STUB: signatures are the contract used by other modules. Implementation pending.
use crate::db::Db;
use crate::model::*;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

/// Product name sent in X-Plex-Product.
pub const PRODUCT: &str = "Plex Offline";

/// Account-level client. Cheap to share (`&Plex` from App).
pub struct Plex {
    pub db: Db,
    pub client_id: String,
    pub http: reqwest::Client,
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
    Playing,
    Paused,
    Stopped,
}

impl Plex {
    pub fn new(db: Db, client_id: String) -> Result<Plex> {
        let http = reqwest::Client::builder().build()?;
        Ok(Plex { db, client_id, http })
    }

    // ----- account -----
    /// Sign in with username/email + password (+ optional 2FA code). Stores the token.
    pub async fn sign_in(&self, _login: &str, _password: &str, _otp: Option<&str>) -> Result<Account> {
        bail!("not implemented")
    }
    /// Start a plex.tv/link PIN flow.
    pub async fn pin_start(&self) -> Result<Pin> {
        bail!("not implemented")
    }
    /// Poll a PIN; on success stores the token and returns the account.
    pub async fn pin_check(&self, _id: i64) -> Result<Option<Account>> {
        bail!("not implemented")
    }
    pub async fn account(&self) -> Result<Option<Account>> {
        bail!("not implemented")
    }
    pub fn sign_out(&self) -> Result<()> {
        self.db.set_account_token(None)
    }

    // ----- servers -----
    /// Refresh the server list from plex.tv (stores into db). Falls back to db when offline.
    pub async fn refresh_servers(&self) -> Result<Vec<ServerInfo>> {
        bail!("not implemented")
    }
    /// Connect to a server: tries best_uri first, then probes all connections in parallel
    /// (local first, relay last), remembers the winner. Errors if unreachable.
    pub async fn connect(&self, _server_id: &str) -> Result<ServerConn> {
        bail!("not implemented")
    }
    /// Forget the cached connection for a server so the next connect re-probes.
    pub fn invalidate(&self, _server_id: &str) {}

    /// Items on the user's plex.tv Watchlist, resolved to items on the given server.
    pub async fn watchlist(&self, _conn: &ServerConn) -> Result<Vec<Entry>> {
        bail!("not implemented")
    }
}

impl ServerConn {
    pub async fn sections(&self) -> Result<Vec<Section>> {
        bail!("not implemented")
    }
    /// Browse a section. `start`/`size` page; `sort` like "titleSort" or "addedAt:desc"; optional `unwatched` filter.
    pub async fn browse(&self, _section: &str, _start: usize, _size: usize, _sort: Option<&str>, _unwatched: bool) -> Result<(Vec<Entry>, usize)> {
        bail!("not implemented")
    }
    pub async fn search(&self, _query: &str) -> Result<Vec<Entry>> {
        bail!("not implemented")
    }
    /// Children: show -> seasons, season -> episodes.
    pub async fn children(&self, _rating_key: &str) -> Result<Vec<Entry>> {
        bail!("not implemented")
    }
    /// All episodes of a show in (season, episode) order, including watch state.
    pub async fn show_episodes(&self, _show_rating_key: &str) -> Result<Vec<Entry>> {
        bail!("not implemented")
    }
    pub async fn on_deck(&self) -> Result<Vec<Entry>> {
        bail!("not implemented")
    }
    /// Full details for a movie/episode (part key, size, streams, watch state).
    pub async fn details(&self, _rating_key: &str) -> Result<ItemDetails> {
        bail!("not implemented")
    }
    /// Watch state for many items (batched `/library/metadata/a,b,c`).
    pub async fn watch_states(&self, _rating_keys: &[String]) -> Result<Vec<RemoteWatch>> {
        bail!("not implemented")
    }
    /// GET a server path with optional Range header (start byte). Returns the raw response
    /// (status 200 or 206) so the caller can stream it.
    pub async fn get_stream(&self, _path: &str, _range_start: Option<u64>) -> Result<reqwest::Response> {
        bail!("not implemented")
    }
    /// Download a small resource fully (thumbs, subtitle files).
    pub async fn get_bytes(&self, _path: &str) -> Result<Vec<u8>> {
        bail!("not implemented")
    }
    /// Report playback progress (`/:/timeline`).
    pub async fn timeline(&self, _rating_key: &str, _state: PlayState, _time_ms: i64, _duration_ms: i64) -> Result<()> {
        bail!("not implemented")
    }
    /// Set the resume point without playback session (`/:/progress`).
    pub async fn set_progress(&self, _rating_key: &str, _time_ms: i64) -> Result<()> {
        bail!("not implemented")
    }
    pub async fn scrobble(&self, _rating_key: &str) -> Result<()> {
        bail!("not implemented")
    }
    pub async fn unscrobble(&self, _rating_key: &str) -> Result<()> {
        bail!("not implemented")
    }
    /// Server-side subtitle search (uses the server's configured agents, e.g. OpenSubtitles).
    pub async fn search_subtitles(&self, _rating_key: &str, _language: &str) -> Result<Vec<SubtitleCandidate>> {
        bail!("not implemented")
    }
    /// Select a search result so the server downloads it, then return the new external
    /// stream (with `key`) so it can be downloaded with `get_bytes`.
    pub async fn select_subtitle(&self, _rating_key: &str, _cand: &SubtitleCandidate) -> Result<StreamInfo> {
        bail!("not implemented")
    }
}
