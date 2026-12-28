//! SQLite persistence. All state that must survive restarts / power loss lives here.
//! Operations are short; a single connection behind a mutex is enough.
use crate::model::*;
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// A download state that could not be written (see [`Db::set_download_override`]).
type StateOverride = (DownloadState, Option<String>);

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    /// Download states that are true but not yet persisted (the disk, database included, was
    /// full). Every download read applies them, so all readers see the real state.
    overrides: Arc<Mutex<HashMap<i64, StateOverride>>>,
}

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS kv (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS servers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    access_token TEXT NOT NULL,
    owned INTEGER NOT NULL DEFAULT 0,
    connections_json TEXT NOT NULL DEFAULT '[]',
    best_uri TEXT,
    last_seen INTEGER
);
CREATE TABLE IF NOT EXISTS items (
    server_id TEXT NOT NULL,
    rating_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    year INTEGER,
    summary TEXT,
    duration_ms INTEGER,
    thumb TEXT,
    show_title TEXT,
    show_rating_key TEXT,
    season_index INTEGER,
    episode_index INTEGER,
    part_key TEXT,
    part_size INTEGER,
    container TEXT,
    local_path TEXT,
    local_thumb TEXT,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (server_id, rating_key)
);
CREATE INDEX IF NOT EXISTS items_show ON items(server_id, show_rating_key, season_index, episode_index);
CREATE TABLE IF NOT EXISTS downloads (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    server_id TEXT NOT NULL,
    rating_key TEXT NOT NULL,
    state TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 0,
    bytes_done INTEGER NOT NULL DEFAULT 0,
    bytes_total INTEGER,
    etag TEXT,
    last_modified TEXT,
    error TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    rule_id INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    completed_at INTEGER,
    UNIQUE (server_id, rating_key)
);
CREATE TABLE IF NOT EXISTS watch_state (
    server_id TEXT NOT NULL,
    rating_key TEXT NOT NULL,
    view_offset_ms INTEGER NOT NULL DEFAULT 0,
    watched INTEGER NOT NULL DEFAULT 0,
    view_count INTEGER NOT NULL DEFAULT 0,
    last_viewed_at INTEGER,
    local_updated_at INTEGER NOT NULL,
    dirty INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (server_id, rating_key)
);
CREATE TABLE IF NOT EXISTS rules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    server_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    target_rating_key TEXT,
    title TEXT NOT NULL,
    keep_unwatched INTEGER NOT NULL DEFAULT 3,
    delete_watched INTEGER NOT NULL DEFAULT 0,
    delete_after_hours INTEGER NOT NULL DEFAULT 24,
    include_specials INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS subtitles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    server_id TEXT NOT NULL,
    rating_key TEXT NOT NULL,
    language TEXT,
    codec TEXT,
    source TEXT NOT NULL,
    forced INTEGER NOT NULL DEFAULT 0,
    hearing_impaired INTEGER NOT NULL DEFAULT 0,
    title TEXT,
    local_path TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE (server_id, rating_key, local_path)
);
-- Pending subtitle work, retried whenever connectivity allows (weak-connection friendly).
CREATE TABLE IF NOT EXISTS subtitle_wants (
    server_id TEXT NOT NULL,
    rating_key TEXT NOT NULL,
    language TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',  -- pending | done | not_found
    attempts INTEGER NOT NULL DEFAULT 0,
    last_try INTEGER,
    last_error TEXT,
    PRIMARY KEY (server_id, rating_key, language)
);
"#;

fn bool_i(b: bool) -> i64 {
    b as i64
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("open db {}", path.display()))?;
        Self::init(conn)
    }

    #[allow(dead_code)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        // WAL + synchronous=NORMAL: durable across app crashes, fast; FULL on power loss for safety.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(SCHEMA)?;
        conn.execute(
            "INSERT OR IGNORE INTO kv(key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )?;
        Ok(Db {
            conn: Arc::new(Mutex::new(conn)),
            overrides: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    // ---------- download state overrides ----------

    /// Record download `id`'s real state when writing it failed (disk full: the database is on
    /// the same partition). Download reads report it until [`clear_download_override`] (after
    /// a successful state write).
    ///
    /// [`clear_download_override`]: Db::clear_download_override
    pub fn set_download_override(&self, id: i64, state: DownloadState, error: Option<String>) {
        self.lock_overrides().insert(id, (state, error));
    }
    pub fn download_override(&self, id: i64) -> Option<StateOverride> {
        self.lock_overrides().get(&id).cloned()
    }
    pub fn clear_download_override(&self, id: i64) {
        self.lock_overrides().remove(&id);
    }
    /// Ids with an unpersisted state.
    pub fn download_overrides(&self) -> Vec<(i64, StateOverride)> {
        self.lock_overrides()
            .iter()
            .map(|(id, o)| (*id, o.clone()))
            .collect()
    }
    fn lock_overrides(&self) -> std::sync::MutexGuard<'_, HashMap<i64, StateOverride>> {
        self.overrides.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn apply_override(&self, mut d: Download) -> Download {
        if let Some((state, error)) = self.lock_overrides().get(&d.id) {
            d.state = *state;
            d.error = error.clone();
        }
        d
    }

    /// Run a closure with the connection. Keep closures short.
    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(f(&conn)?)
    }

    // ---------- kv / settings / auth ----------

    pub fn kv_get(&self, key: &str) -> Result<Option<String>> {
        self.with(|c| {
            c.query_row("SELECT value FROM kv WHERE key=?1", [key], |r| r.get(0))
                .optional()
        })
    }
    pub fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        self.with(|c| {
            c.execute("INSERT INTO kv(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key, value])
                .map(|_| ())
        })
    }
    pub fn kv_delete(&self, key: &str) -> Result<()> {
        self.with(|c| c.execute("DELETE FROM kv WHERE key=?1", [key]).map(|_| ()))
    }

    pub fn settings(&self) -> Result<Settings> {
        Ok(match self.kv_get("settings")? {
            Some(s) => serde_json::from_str(&s).unwrap_or_default(),
            None => Settings::default(),
        })
    }
    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        self.kv_set("settings", &serde_json::to_string(s)?)
    }

    /// The plex.tv account token, if signed in.
    pub fn account_token(&self) -> Result<Option<String>> {
        self.kv_get("account_token")
    }
    pub fn set_account_token(&self, token: Option<&str>) -> Result<()> {
        match token {
            Some(t) => self.kv_set("account_token", t),
            None => self.kv_delete("account_token"),
        }
    }

    /// Clear both kinds of credentials together. Keep media, queues and watch history.
    pub(crate) fn forget_account(&self) -> Result<()> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute("DELETE FROM kv WHERE key='account_token'", [])?;
            tx.execute("DELETE FROM servers", [])?;
            tx.commit()
        })
    }

    /// Stable client identifier for this installation (X-Plex-Client-Identifier).
    pub fn client_id(&self) -> Result<String> {
        if let Some(id) = self.kv_get("client_id")? {
            return Ok(id);
        }
        let id = format!("plex-offline-{}", uuid::Uuid::new_v4());
        self.kv_set("client_id", &id)?;
        Ok(id)
    }

    // ---------- servers ----------

    pub fn upsert_server(&self, s: &ServerInfo) -> Result<()> {
        let conns = serde_json::to_string(&s.connections)?;
        self.with(|c| {
            c.execute(
                "INSERT INTO servers(id,name,access_token,owned,connections_json,best_uri,last_seen)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name, access_token=excluded.access_token,
                   owned=excluded.owned, connections_json=excluded.connections_json,
                   best_uri=COALESCE(excluded.best_uri, servers.best_uri),
                   last_seen=COALESCE(excluded.last_seen, servers.last_seen)",
                params![s.id, s.name, s.access_token, bool_i(s.owned), conns, s.best_uri, s.last_seen],
            )
            .map(|_| ())
        })
    }
    pub fn set_server_best_uri(&self, id: &str, uri: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE servers SET best_uri=?2, last_seen=?3 WHERE id=?1",
                params![id, uri, now_ms()],
            )
            .map(|_| ())
        })
    }
    pub fn servers(&self) -> Result<Vec<ServerInfo>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id,name,access_token,owned,connections_json,best_uri,last_seen FROM servers ORDER BY owned DESC, name")?;
            let rows = st.query_map([], |r| {
                let conns: String = r.get(4)?;
                Ok(ServerInfo {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    access_token: r.get(2)?,
                    owned: r.get::<_, i64>(3)? != 0,
                    connections: serde_json::from_str(&conns).unwrap_or_default(),
                    best_uri: r.get(5)?,
                    last_seen: r.get(6)?,
                })
            })?;
            rows.collect()
        })
    }
    pub fn server(&self, id: &str) -> Result<Option<ServerInfo>> {
        Ok(self.servers()?.into_iter().find(|s| s.id == id))
    }
    #[allow(dead_code)]
    pub fn delete_server(&self, id: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM servers WHERE id=?1", [id])
                .map(|_| ())
        })
    }

    // ---------- items ----------

    const ITEM_COLS: &'static str = "server_id,rating_key,kind,title,year,summary,duration_ms,thumb,show_title,show_rating_key,season_index,episode_index,part_key,part_size,container,local_path,local_thumb,updated_at";

    fn row_item(r: &Row) -> rusqlite::Result<Item> {
        let kind: String = r.get(2)?;
        Ok(Item {
            server_id: r.get(0)?,
            rating_key: r.get(1)?,
            kind: ItemKind::parse(&kind).unwrap_or(ItemKind::Movie),
            title: r.get(3)?,
            year: r.get(4)?,
            summary: r.get(5)?,
            duration_ms: r.get(6)?,
            thumb: r.get(7)?,
            show_title: r.get(8)?,
            show_rating_key: r.get(9)?,
            season_index: r.get(10)?,
            episode_index: r.get(11)?,
            part_key: r.get(12)?,
            part_size: r.get(13)?,
            container: r.get(14)?,
            local_path: r.get(15)?,
            local_thumb: r.get(16)?,
            updated_at: r.get(17)?,
        })
    }

    /// Insert or update item metadata. Never overwrites local_path/local_thumb with NULL.
    pub fn upsert_item(&self, i: &Item) -> Result<()> {
        self.with(|c| {
            c.execute(
                &format!(
                    "INSERT INTO items({}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)
                     ON CONFLICT(server_id,rating_key) DO UPDATE SET kind=excluded.kind,title=excluded.title,year=excluded.year,
                       summary=excluded.summary,duration_ms=excluded.duration_ms,thumb=excluded.thumb,show_title=excluded.show_title,
                       show_rating_key=excluded.show_rating_key,season_index=excluded.season_index,episode_index=excluded.episode_index,
                       part_key=COALESCE(excluded.part_key, items.part_key),part_size=COALESCE(excluded.part_size, items.part_size),
                       container=COALESCE(excluded.container, items.container),
                       local_path=COALESCE(excluded.local_path, items.local_path),
                       local_thumb=COALESCE(excluded.local_thumb, items.local_thumb),updated_at=excluded.updated_at",
                    Self::ITEM_COLS
                ),
                params![
                    i.server_id, i.rating_key, i.kind.as_str(), i.title, i.year, i.summary, i.duration_ms, i.thumb,
                    i.show_title, i.show_rating_key, i.season_index, i.episode_index, i.part_key, i.part_size,
                    i.container, i.local_path, i.local_thumb, i.updated_at
                ],
            )
            .map(|_| ())
        })
    }
    pub fn item(&self, r: &ItemRef) -> Result<Option<Item>> {
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {} FROM items WHERE server_id=?1 AND rating_key=?2",
                    Self::ITEM_COLS
                ),
                params![r.server_id, r.rating_key],
                Self::row_item,
            )
            .optional()
        })
    }
    pub fn set_item_local_path(&self, r: &ItemRef, path: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE items SET local_path=?3 WHERE server_id=?1 AND rating_key=?2",
                params![r.server_id, r.rating_key, path],
            )
            .map(|_| ())
        })
    }
    pub fn set_item_local_thumb(&self, r: &ItemRef, path: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE items SET local_thumb=?3 WHERE server_id=?1 AND rating_key=?2",
                params![r.server_id, r.rating_key, path],
            )
            .map(|_| ())
        })
    }
    /// All items that have a finished local file, ordered show/season/episode then title.
    pub fn local_items(&self) -> Result<Vec<Item>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM items WHERE local_path IS NOT NULL
                 ORDER BY COALESCE(show_title, title), season_index, episode_index",
                Self::ITEM_COLS
            ))?;
            let rows = st.query_map([], Self::row_item)?;
            rows.collect()
        })
    }
    /// Locally known episodes of a show, in order.
    pub fn show_items(&self, server_id: &str, show_rating_key: &str) -> Result<Vec<Item>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM items WHERE server_id=?1 AND show_rating_key=?2 ORDER BY season_index, episode_index",
                Self::ITEM_COLS
            ))?;
            let rows = st.query_map(params![server_id, show_rating_key], Self::row_item)?;
            rows.collect()
        })
    }

    // ---------- downloads ----------

    const DL_COLS: &'static str = "id,server_id,rating_key,state,priority,bytes_done,bytes_total,etag,last_modified,error,attempts,rule_id,created_at,updated_at,completed_at";

    fn row_dl(r: &Row) -> rusqlite::Result<Download> {
        let st: String = r.get(3)?;
        Ok(Download {
            id: r.get(0)?,
            server_id: r.get(1)?,
            rating_key: r.get(2)?,
            state: DownloadState::parse(&st).unwrap_or(DownloadState::Queued),
            priority: r.get(4)?,
            bytes_done: r.get(5)?,
            bytes_total: r.get(6)?,
            etag: r.get(7)?,
            last_modified: r.get(8)?,
            error: r.get(9)?,
            attempts: r.get(10)?,
            rule_id: r.get(11)?,
            created_at: r.get(12)?,
            updated_at: r.get(13)?,
            completed_at: r.get(14)?,
        })
    }

    /// Enqueue a download if not already present. Returns the download id.
    /// If it exists in Failed state it is re-queued; other states are left alone.
    pub fn enqueue_download(
        &self,
        r: &ItemRef,
        priority: i64,
        rule_id: Option<i64>,
    ) -> Result<i64> {
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "INSERT INTO downloads(server_id,rating_key,state,priority,rule_id,created_at,updated_at)
                 VALUES(?1,?2,'queued',?3,?4,?5,?5)
                 ON CONFLICT(server_id,rating_key) DO UPDATE SET
                   state=CASE WHEN downloads.state='failed' THEN 'queued' ELSE downloads.state END,
                   priority=excluded.priority,
                   rule_id=COALESCE(downloads.rule_id, excluded.rule_id),
                   updated_at=excluded.updated_at",
                params![r.server_id, r.rating_key, priority, rule_id, now],
            )?;
            c.query_row("SELECT id FROM downloads WHERE server_id=?1 AND rating_key=?2", params![r.server_id, r.rating_key], |r| r.get(0))
        })
    }
    pub fn download(&self, id: i64) -> Result<Option<Download>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {} FROM downloads WHERE id=?1", Self::DL_COLS),
                [id],
                Self::row_dl,
            )
            .optional()
        })
        .map(|d| d.map(|d| self.apply_override(d)))
    }
    pub fn download_for(&self, r: &ItemRef) -> Result<Option<Download>> {
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {} FROM downloads WHERE server_id=?1 AND rating_key=?2",
                    Self::DL_COLS
                ),
                params![r.server_id, r.rating_key],
                Self::row_dl,
            )
            .optional()
        })
        .map(|d| d.map(|d| self.apply_override(d)))
    }
    /// All downloads ordered by priority then creation.
    pub fn downloads(&self) -> Result<Vec<Download>> {
        let rows: Vec<Download> = self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM downloads ORDER BY priority, created_at, id",
                Self::DL_COLS
            ))?;
            let rows = st.query_map([], Self::row_dl)?;
            rows.collect()
        })?;
        Ok(rows.into_iter().map(|d| self.apply_override(d)).collect())
    }
    /// Next queued downloads in priority order (excluding the given ids).
    pub fn next_queued(&self, limit: usize) -> Result<Vec<Download>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM downloads WHERE state='queued' ORDER BY priority, created_at, id LIMIT ?1",
                Self::DL_COLS
            ))?;
            let rows = st.query_map([limit as i64], Self::row_dl)?;
            rows.collect()
        })
    }
    pub fn set_download_state(
        &self,
        id: i64,
        state: DownloadState,
        error: Option<&str>,
    ) -> Result<()> {
        let now = now_ms();
        self.with(|c| {
            c.execute(
                "UPDATE downloads SET state=?2, error=?3, updated_at=?4,
                   completed_at=CASE WHEN ?2='completed' THEN ?4 ELSE completed_at END
                 WHERE id=?1",
                params![id, state.as_str(), error, now],
            )
            .map(|_| ())
        })
    }
    pub fn set_download_progress(
        &self,
        id: i64,
        bytes_done: i64,
        bytes_total: Option<i64>,
    ) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE downloads SET bytes_done=?2, bytes_total=COALESCE(?3, bytes_total), updated_at=?4 WHERE id=?1",
                params![id, bytes_done, bytes_total, now_ms()],
            )
            .map(|_| ())
        })
    }
    pub fn set_download_validators(
        &self,
        id: i64,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE downloads SET etag=?2, last_modified=?3 WHERE id=?1",
                params![id, etag, last_modified],
            )
            .map(|_| ())
        })
    }
    pub fn bump_download_attempts(&self, id: i64) -> Result<i64> {
        self.with(|c| {
            c.execute("UPDATE downloads SET attempts=attempts+1 WHERE id=?1", [id])?;
            c.query_row("SELECT attempts FROM downloads WHERE id=?1", [id], |r| {
                r.get(0)
            })
        })
    }
    pub fn reset_download_attempts(&self, id: i64) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE downloads SET attempts=0 WHERE id=?1", [id])
                .map(|_| ())
        })
    }
    pub fn set_download_priority(&self, id: i64, priority: i64) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE downloads SET priority=?2 WHERE id=?1",
                params![id, priority],
            )
            .map(|_| ())
        })
    }
    pub fn delete_download(&self, id: i64) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM downloads WHERE id=?1", [id])
                .map(|_| ())
        })
    }
    /// On startup: anything left 'downloading' by a crash/power loss goes back to queued.
    pub fn requeue_interrupted(&self) -> Result<usize> {
        self.with(|c| {
            c.execute(
                "UPDATE downloads SET state='queued' WHERE state='downloading'",
                [],
            )
        })
    }

    // ---------- watch state ----------

    fn row_ws(r: &Row) -> rusqlite::Result<WatchState> {
        Ok(WatchState {
            server_id: r.get(0)?,
            rating_key: r.get(1)?,
            view_offset_ms: r.get(2)?,
            watched: r.get::<_, i64>(3)? != 0,
            view_count: r.get(4)?,
            last_viewed_at: r.get(5)?,
            local_updated_at: r.get(6)?,
            dirty: r.get::<_, i64>(7)? != 0,
        })
    }
    const WS_COLS: &'static str = "server_id,rating_key,view_offset_ms,watched,view_count,last_viewed_at,local_updated_at,dirty";

    pub fn watch_state(&self, r: &ItemRef) -> Result<Option<WatchState>> {
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {} FROM watch_state WHERE server_id=?1 AND rating_key=?2",
                    Self::WS_COLS
                ),
                params![r.server_id, r.rating_key],
                Self::row_ws,
            )
            .optional()
        })
    }
    pub fn put_watch_state(&self, w: &WatchState) -> Result<()> {
        self.with(|c| {
            c.execute(
                &format!(
                    "INSERT INTO watch_state({}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                     ON CONFLICT(server_id,rating_key) DO UPDATE SET view_offset_ms=excluded.view_offset_ms,
                       watched=excluded.watched, view_count=excluded.view_count, last_viewed_at=excluded.last_viewed_at,
                       local_updated_at=excluded.local_updated_at, dirty=excluded.dirty",
                    Self::WS_COLS
                ),
                params![
                    w.server_id, w.rating_key, w.view_offset_ms, bool_i(w.watched), w.view_count, w.last_viewed_at,
                    w.local_updated_at, bool_i(w.dirty)
                ],
            )
            .map(|_| ())
        })
    }
    pub fn dirty_watch_states(&self) -> Result<Vec<WatchState>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM watch_state WHERE dirty=1 ORDER BY local_updated_at",
                Self::WS_COLS
            ))?;
            let rows = st.query_map([], Self::row_ws)?;
            rows.collect()
        })
    }
    /// Clear the dirty flag only if the state hasn't changed since `as_of` (avoids losing concurrent updates).
    pub fn clear_dirty(&self, r: &ItemRef, as_of: Millis) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE watch_state SET dirty=0 WHERE server_id=?1 AND rating_key=?2 AND local_updated_at<=?3",
                params![r.server_id, r.rating_key, as_of],
            )
            .map(|_| ())
        })
    }
    pub fn all_watch_states(&self) -> Result<Vec<WatchState>> {
        self.with(|c| {
            let mut st = c.prepare(&format!("SELECT {} FROM watch_state", Self::WS_COLS))?;
            let rows = st.query_map([], Self::row_ws)?;
            rows.collect()
        })
    }

    // ---------- rules ----------

    fn row_rule(r: &Row) -> rusqlite::Result<Rule> {
        let kind: String = r.get(2)?;
        Ok(Rule {
            id: r.get(0)?,
            server_id: r.get(1)?,
            kind: serde_json::from_value(serde_json::Value::String(kind)).unwrap_or(RuleKind::Show),
            target_rating_key: r.get(3)?,
            title: r.get(4)?,
            keep_unwatched: r.get(5)?,
            delete_watched: r.get::<_, i64>(6)? != 0,
            delete_after_hours: r.get(7)?,
            include_specials: r.get::<_, i64>(8)? != 0,
            enabled: r.get::<_, i64>(9)? != 0,
            created_at: r.get(10)?,
        })
    }
    const RULE_COLS: &'static str =
        "id,server_id,kind,target_rating_key,title,keep_unwatched,delete_watched,delete_after_hours,include_specials,enabled,created_at";

    fn rule_kind_str(k: RuleKind) -> String {
        serde_json::to_value(k)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default()
    }

    pub fn rules(&self) -> Result<Vec<Rule>> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM rules ORDER BY id",
                Self::RULE_COLS
            ))?;
            let rows = st.query_map([], Self::row_rule)?;
            rows.collect()
        })
    }
    pub fn rule(&self, id: i64) -> Result<Option<Rule>> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {} FROM rules WHERE id=?1", Self::RULE_COLS),
                [id],
                Self::row_rule,
            )
            .optional()
        })
    }
    /// Insert (id <= 0) or update a rule. Returns the id.
    pub fn save_rule(&self, r: &Rule) -> Result<i64> {
        let kind = Self::rule_kind_str(r.kind);
        self.with(|c| {
            if r.id > 0 {
                c.execute(
                    "UPDATE rules SET server_id=?2,kind=?3,target_rating_key=?4,title=?5,keep_unwatched=?6,delete_watched=?7,
                       delete_after_hours=?8,include_specials=?9,enabled=?10 WHERE id=?1",
                    params![r.id, r.server_id, kind, r.target_rating_key, r.title, r.keep_unwatched, bool_i(r.delete_watched),
                        r.delete_after_hours, bool_i(r.include_specials), bool_i(r.enabled)],
                )?;
                Ok(r.id)
            } else {
                c.execute(
                    "INSERT INTO rules(server_id,kind,target_rating_key,title,keep_unwatched,delete_watched,delete_after_hours,
                       include_specials,enabled,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                    params![r.server_id, kind, r.target_rating_key, r.title, r.keep_unwatched, bool_i(r.delete_watched),
                        r.delete_after_hours, bool_i(r.include_specials), bool_i(r.enabled), now_ms()],
                )?;
                Ok(c.last_insert_rowid())
            }
        })
    }
    pub fn delete_rule(&self, id: i64) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE downloads SET rule_id=NULL WHERE rule_id=?1", [id])?;
            c.execute("DELETE FROM rules WHERE id=?1", [id]).map(|_| ())
        })
    }

    // ---------- subtitles ----------

    fn row_sub(r: &Row) -> rusqlite::Result<Subtitle> {
        Ok(Subtitle {
            id: r.get(0)?,
            server_id: r.get(1)?,
            rating_key: r.get(2)?,
            language: r.get(3)?,
            codec: r.get(4)?,
            source: r.get(5)?,
            forced: r.get::<_, i64>(6)? != 0,
            hearing_impaired: r.get::<_, i64>(7)? != 0,
            title: r.get(8)?,
            local_path: r.get(9)?,
            created_at: r.get(10)?,
        })
    }
    pub fn subtitles(&self, r: &ItemRef) -> Result<Vec<Subtitle>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id,server_id,rating_key,language,codec,source,forced,hearing_impaired,title,local_path,created_at
                 FROM subtitles WHERE server_id=?1 AND rating_key=?2 ORDER BY id",
            )?;
            let rows = st.query_map(params![r.server_id, r.rating_key], Self::row_sub)?;
            rows.collect()
        })
    }
    pub fn add_subtitle(&self, s: &Subtitle) -> Result<i64> {
        self.with(|c| {
            c.execute(
                "INSERT INTO subtitles(server_id,rating_key,language,codec,source,forced,hearing_impaired,title,local_path,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                 ON CONFLICT(server_id,rating_key,local_path) DO UPDATE SET language=excluded.language, codec=excluded.codec,
                   source=excluded.source, forced=excluded.forced, hearing_impaired=excluded.hearing_impaired, title=excluded.title",
                params![s.server_id, s.rating_key, s.language, s.codec, s.source, bool_i(s.forced), bool_i(s.hearing_impaired),
                    s.title, s.local_path, now_ms()],
            )?;
            c.query_row(
                "SELECT id FROM subtitles WHERE server_id=?1 AND rating_key=?2 AND local_path=?3",
                params![s.server_id, s.rating_key, s.local_path],
                |r| r.get(0),
            )
        })
    }
    pub fn delete_subtitle(&self, id: i64) -> Result<Option<Subtitle>> {
        self.with(|c| {
            let s = c
                .query_row(
                    "SELECT id,server_id,rating_key,language,codec,source,forced,hearing_impaired,title,local_path,created_at
                     FROM subtitles WHERE id=?1",
                    [id],
                    Self::row_sub,
                )
                .optional()?;
            c.execute("DELETE FROM subtitles WHERE id=?1", [id])?;
            Ok(s)
        })
    }

    /// Record that we want a subtitle language for an item (no-op if already present).
    pub fn want_subtitle(&self, r: &ItemRef, language: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO subtitle_wants(server_id,rating_key,language) VALUES(?1,?2,?3)",
                params![r.server_id, r.rating_key, language],
            )
            .map(|_| ())
        })
    }
    /// Force a want back to pending (e.g. user pressed "search again").
    pub fn reset_subtitle_want(&self, r: &ItemRef, language: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO subtitle_wants(server_id,rating_key,language,state,attempts) VALUES(?1,?2,?3,'pending',0)
                 ON CONFLICT(server_id,rating_key,language) DO UPDATE SET state='pending', attempts=0, last_error=NULL",
                params![r.server_id, r.rating_key, language],
            )
            .map(|_| ())
        })
    }
    /// Pending wants: (item, language, attempts, last_try)
    pub fn pending_subtitle_wants(&self) -> Result<Vec<(ItemRef, String, i64, Option<Millis>)>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT server_id,rating_key,language,attempts,last_try FROM subtitle_wants WHERE state='pending' ORDER BY attempts, last_try",
            )?;
            let rows = st.query_map([], |r| {
                Ok((ItemRef { server_id: r.get(0)?, rating_key: r.get(1)? }, r.get(2)?, r.get(3)?, r.get(4)?))
            })?;
            rows.collect()
        })
    }
    pub fn subtitle_wants_for(&self, r: &ItemRef) -> Result<Vec<(String, String, Option<String>)>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT language,state,last_error FROM subtitle_wants WHERE server_id=?1 AND rating_key=?2")?;
            let rows = st.query_map(params![r.server_id, r.rating_key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect()
        })
    }
    /// state: 'pending' (retry later), 'done', 'not_found'
    pub fn update_subtitle_want(
        &self,
        r: &ItemRef,
        language: &str,
        state: &str,
        error: Option<&str>,
    ) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE subtitle_wants SET state=?4, attempts=attempts+1, last_try=?5, last_error=?6
                 WHERE server_id=?1 AND rating_key=?2 AND language=?3",
                params![r.server_id, r.rating_key, language, state, now_ms(), error],
            )
            .map(|_| ())
        })
    }

    /// Remove all local records for an item (used when deleting a download).
    pub fn forget_local(&self, r: &ItemRef) -> Result<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM subtitles WHERE server_id=?1 AND rating_key=?2",
                params![r.server_id, r.rating_key],
            )?;
            c.execute(
                "DELETE FROM subtitle_wants WHERE server_id=?1 AND rating_key=?2",
                params![r.server_id, r.rating_key],
            )?;
            c.execute(
                "DELETE FROM downloads WHERE server_id=?1 AND rating_key=?2",
                params![r.server_id, r.rating_key],
            )?;
            c.execute(
                "UPDATE items SET local_path=NULL WHERE server_id=?1 AND rating_key=?2",
                params![r.server_id, r.rating_key],
            )
            .map(|_| ())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_enqueue_and_requeue() {
        let db = Db::open_in_memory().unwrap();
        let r = ItemRef {
            server_id: "s".into(),
            rating_key: "1".into(),
        };
        let id = db.enqueue_download(&r, 5, None).unwrap();
        assert_eq!(db.enqueue_download(&r, 5, None).unwrap(), id);
        db.set_download_state(id, DownloadState::Downloading, None)
            .unwrap();
        assert_eq!(db.requeue_interrupted().unwrap(), 1);
        assert_eq!(
            db.download(id).unwrap().unwrap().state,
            DownloadState::Queued
        );
    }

    #[test]
    fn dirty_clear_respects_newer_updates() {
        let db = Db::open_in_memory().unwrap();
        let mut w = WatchState {
            server_id: "s".into(),
            rating_key: "1".into(),
            view_offset_ms: 10,
            watched: false,
            view_count: 0,
            last_viewed_at: None,
            local_updated_at: 100,
            dirty: true,
        };
        db.put_watch_state(&w).unwrap();
        w.local_updated_at = 200;
        db.put_watch_state(&w).unwrap();
        db.clear_dirty(&w_ref(&w), 150).unwrap();
        assert!(db.watch_state(&w_ref(&w)).unwrap().unwrap().dirty);
        db.clear_dirty(&w_ref(&w), 200).unwrap();
        assert!(!db.watch_state(&w_ref(&w)).unwrap().unwrap().dirty);
    }

    fn w_ref(w: &WatchState) -> ItemRef {
        ItemRef {
            server_id: w.server_id.clone(),
            rating_key: w.rating_key.clone(),
        }
    }
}
