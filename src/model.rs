//! Shared data types. These are the contract between modules: change with care.
use serde::{Deserialize, Serialize};

/// Milliseconds since unix epoch (UTC).
pub type Millis = i64;

pub fn now_ms() -> Millis {
    chrono::Utc::now().timestamp_millis()
}

/// Identifies one library item on one server.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ItemRef {
    /// Plex server machine identifier (`clientIdentifier` from plex.tv resources).
    pub server_id: String,
    /// Plex `ratingKey`.
    pub rating_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    Movie,
    Episode,
}

impl ItemKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ItemKind::Movie => "movie",
            ItemKind::Episode => "episode",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "movie" => Some(ItemKind::Movie),
            "episode" => Some(ItemKind::Episode),
            _ => None,
        }
    }
}

/// A server known to the account (from plex.tv resources), persisted for offline use.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInfo {
    pub id: String,
    pub name: String,
    pub access_token: String,
    pub owned: bool,
    /// All candidate connection URIs (local, remote, relay), as reported by plex.tv.
    pub connections: Vec<ServerConnection>,
    /// The URI that most recently worked best, if any.
    pub best_uri: Option<String>,
    pub last_seen: Option<Millis>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConnection {
    pub uri: String,
    pub local: bool,
    pub relay: bool,
}

/// Locally stored metadata for a downloadable item (movie or episode).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub server_id: String,
    pub rating_key: String,
    pub kind: ItemKind,
    pub title: String,
    pub year: Option<i32>,
    pub summary: Option<String>,
    pub duration_ms: Option<i64>,
    /// Plex thumb path (relative to server), e.g. /library/metadata/1/thumb/123.
    pub thumb: Option<String>,
    /// For episodes: show info.
    pub show_title: Option<String>,
    pub show_rating_key: Option<String>,
    pub season_index: Option<i32>,
    pub episode_index: Option<i32>,
    /// Plex part download key, e.g. /library/parts/249392/1575855587/file.mkv
    pub part_key: Option<String>,
    pub part_size: Option<i64>,
    pub container: Option<String>,
    /// Absolute path of the finished local file (set when download completes).
    pub local_path: Option<String>,
    /// Path of local poster/thumb image cached for offline UI, if any.
    pub local_thumb: Option<String>,
    pub updated_at: Millis,
}

impl Item {
    pub fn item_ref(&self) -> ItemRef {
        ItemRef {
            server_id: self.server_id.clone(),
            rating_key: self.rating_key.clone(),
        }
    }
    /// "Show - S01E02 - Title" or "Movie (Year)".
    pub fn display_name(&self) -> String {
        match self.kind {
            ItemKind::Episode => format!(
                "{} - S{:02}E{:02} - {}",
                self.show_title.as_deref().unwrap_or("Unknown"),
                self.season_index.unwrap_or(0),
                self.episode_index.unwrap_or(0),
                self.title
            ),
            ItemKind::Movie => match self.year {
                Some(y) => format!("{} ({})", self.title, y),
                None => self.title.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadState {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed,
}

impl DownloadState {
    pub const ALL: [DownloadState; 5] = [
        DownloadState::Queued,
        DownloadState::Downloading,
        DownloadState::Paused,
        DownloadState::Completed,
        DownloadState::Failed,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            DownloadState::Queued => "queued",
            DownloadState::Downloading => "downloading",
            DownloadState::Paused => "paused",
            DownloadState::Completed => "completed",
            DownloadState::Failed => "failed",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "queued" => DownloadState::Queued,
            "downloading" => DownloadState::Downloading,
            "paused" => DownloadState::Paused,
            "completed" => DownloadState::Completed,
            "failed" => DownloadState::Failed,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Download {
    pub id: i64,
    pub server_id: String,
    pub rating_key: String,
    pub state: DownloadState,
    /// Lower = earlier. Episodes are ordered by (show, season, episode) via this value.
    pub priority: i64,
    pub bytes_done: i64,
    pub bytes_total: Option<i64>,
    /// Validators of the remote file, used to detect a changed file before resuming.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub error: Option<String>,
    pub attempts: i64,
    /// Which rule (if any) created this download. None = added manually.
    pub rule_id: Option<i64>,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub completed_at: Option<Millis>,
}

/// Per-item watch state, kept locally and synced both ways with Plex.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WatchState {
    pub server_id: String,
    pub rating_key: String,
    pub view_offset_ms: i64,
    pub watched: bool,
    pub view_count: i64,
    pub last_viewed_at: Option<Millis>,
    /// When the local state last changed (by local playback or user action).
    pub local_updated_at: Millis,
    /// True when local changes have not yet been pushed to Plex.
    pub dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    /// Keep the next N unwatched episodes of a show downloaded, in order.
    Show,
    /// Keep everything on the user's Plex "Continue Watching"/On Deck downloaded (next N per show).
    OnDeck,
    /// Keep the next N unwatched items of the user's Plex Watchlist.
    Watchlist,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rule {
    pub id: i64,
    pub server_id: String,
    pub kind: RuleKind,
    /// For Show rules: the show's ratingKey.
    pub target_rating_key: Option<String>,
    pub title: String,
    /// How many unwatched items to keep downloaded.
    pub keep_unwatched: i64,
    /// Delete local files once watched (after `delete_after_hours`).
    pub delete_watched: bool,
    pub delete_after_hours: i64,
    pub include_specials: bool,
    pub enabled: bool,
    pub created_at: Millis,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subtitle {
    pub id: i64,
    pub server_id: String,
    pub rating_key: String,
    /// ISO 639-2 code where known (eng, nor, ...).
    pub language: Option<String>,
    pub codec: Option<String>,
    /// "plex_external" | "plex_search" | "opensubtitles" | "manual"
    pub source: String,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub title: Option<String>,
    pub local_path: String,
    pub created_at: Millis,
}

/// Persisted user settings (stored as JSON in the settings table).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Root folder for downloaded media.
    pub media_dir: String,
    /// Max simultaneous downloads.
    pub max_concurrent_downloads: u32,
    /// Bandwidth limit in KiB/s for all downloads combined (0 = unlimited).
    pub bandwidth_limit_kbps: u64,
    /// Parallel HTTP connections (Range segments) per file. Total connections =
    /// max_concurrent_downloads x this. 1 = single stream.
    pub download_connections_per_file: u32,
    /// Leave ~25% of the measured download bandwidth free for ~5 s after UI activity, so
    /// browsing stays responsive while downloads saturate the link.
    pub yield_to_browsing: bool,
    /// Preferred subtitle languages, ISO 639-1 or 639-2 (e.g. ["en", "no"]).
    pub subtitle_languages: Vec<String>,
    /// Preferred audio languages for the player.
    pub audio_languages: Vec<String>,
    /// Automatically fetch subtitles for downloaded items lacking them.
    pub auto_subtitles: bool,
    /// Optional OpenSubtitles.com API key (fallback provider).
    pub opensubtitles_api_key: Option<String>,
    pub opensubtitles_username: Option<String>,
    pub opensubtitles_password: Option<String>,
    /// Local web UI port.
    pub web_port: u16,
    /// Mark as watched when playback passes this fraction (Plex uses 0.9).
    pub watched_threshold: f64,
    /// Auto play next episode when one ends.
    pub autoplay_next: bool,
    /// Start with Windows.
    pub start_with_windows: bool,
    /// Minimum free disk space to keep (MiB). Downloads pause below this.
    pub min_free_space_mb: u64,
    /// How often to sync rules/watch-state with Plex (seconds).
    pub sync_interval_secs: u64,
    /// Open the web UI on startup.
    pub open_ui_on_start: bool,
    /// Keep the PC awake (no sleep) while a download is running.
    pub prevent_sleep_while_downloading: bool,
    /// Desktop notifications (download finished/failed, subtitles arrived).
    pub notifications: bool,
    /// Only download on unmetered networks (Wi-Fi/Ethernet). Only meaningful where the
    /// platform reports metered networks (Android); default on there, off elsewhere.
    pub wifi_only: bool,
    /// Android: how often the background job syncs and downloads while the app is closed
    /// (hours, 1..=24).
    pub background_sync_hours: u32,
    /// Android: background jobs only run while charging.
    pub background_charging_only: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            media_dir: String::new(),
            max_concurrent_downloads: 2,
            bandwidth_limit_kbps: 0,
            download_connections_per_file: 4,
            yield_to_browsing: true,
            subtitle_languages: vec!["en".into()],
            audio_languages: vec![],
            auto_subtitles: true,
            opensubtitles_api_key: None,
            opensubtitles_username: None,
            opensubtitles_password: None,
            web_port: 32480,
            watched_threshold: 0.9,
            autoplay_next: true,
            start_with_windows: false,
            min_free_space_mb: 2048,
            sync_interval_secs: 300,
            open_ui_on_start: true,
            prevent_sleep_while_downloading: true,
            notifications: true,
            wifi_only: cfg!(target_os = "android"),
            background_sync_hours: 2,
            background_charging_only: false,
        }
    }
}

/// Events broadcast to the UI (server-sent events) and between services.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppEvent {
    DownloadProgress {
        id: i64,
        server_id: String,
        rating_key: String,
        bytes_done: i64,
        bytes_total: Option<i64>,
        speed_bps: u64,
        /// Bytes fetched so far, including segments still in memory (>= bytes_done, which
        /// only counts data written to disk in order). Use this for live progress bars.
        bytes_received: i64,
    },
    DownloadStateChanged {
        id: i64,
        server_id: String,
        rating_key: String,
        state: DownloadState,
        error: Option<String>,
    },
    WatchStateChanged {
        server_id: String,
        rating_key: String,
    },
    SubtitlesChanged {
        server_id: String,
        rating_key: String,
    },
    ConnectivityChanged {
        server_id: String,
        online: bool,
    },
    /// The device's network changed (platform report; see `download::network`).
    NetworkChanged {
        connected: bool,
        metered: bool,
        /// Why downloads are held back now, if they are.
        blocked: Option<String>,
    },
    SyncFinished {
        ok: bool,
        message: Option<String>,
    },
    PlayerStateChanged {
        playing: Option<ItemRef>,
        position_ms: i64,
        paused: bool,
    },
    Notice {
        level: String,
        message: String,
    },
    AuthChanged,
}
