//! plex.tv Watchlist resolved to server items, with caching:
//! - the resolved list per server is reused for `LIST_TTL`; older lists are returned at once
//!   while a background task refreshes them (stale-while-revalidate);
//! - guid -> ratingKey resolutions are kept for a day (misses for an hour), so a refresh is
//!   one plex.tv request + one batched metadata request in the common case.
use super::errors::{request_error, send_retry};
use super::json::{self, v_arr, v_i32, v_i64, v_str};
use super::*;
use std::collections::HashSet;

const LIST_TTL: Duration = Duration::from_secs(300);
const GUID_TTL: Duration = Duration::from_secs(24 * 3600);
const GUID_MISS_TTL: Duration = Duration::from_secs(3600);

#[derive(Default)]
pub(crate) struct WatchlistCache {
    /// server_id -> (entries, fetched at)
    lists: HashMap<String, (Vec<Entry>, Instant)>,
    /// servers with a background refresh in flight
    refreshing: HashSet<String>,
    /// (server_id, guid or title key) -> (rating key or None = not on server, resolved at)
    guids: HashMap<(String, String), (Option<String>, Instant)>,
}

pub(crate) type SharedWatchlistCache = Arc<Mutex<WatchlistCache>>;

/// Everything a (possibly background) refresh needs, owned.
struct Fetcher {
    http: reqwest::Client,
    client_id: String,
    token: String,
    cache: SharedWatchlistCache,
    conn: ServerConn,
}

fn lock(c: &SharedWatchlistCache) -> std::sync::MutexGuard<'_, WatchlistCache> {
    c.lock().unwrap_or_else(|e| e.into_inner())
}

impl Plex {
    /// Items on the user's plex.tv Watchlist, resolved to items on the given server.
    /// Items not available on the server are skipped. Order follows the watchlist.
    /// Cached per server for 5 minutes; an older cached list is returned immediately and
    /// refreshed in the background.
    pub async fn watchlist(&self, conn: &ServerConn) -> Result<Vec<Entry>> {
        let fetcher = self.watchlist_fetcher(conn)?;
        let cached = lock(&self.watchlist_cache)
            .lists
            .get(&conn.server_id)
            .cloned();
        match cached {
            Some((list, at)) if at.elapsed() < LIST_TTL => Ok(list),
            Some((list, _)) => {
                let start = lock(&self.watchlist_cache)
                    .refreshing
                    .insert(conn.server_id.clone());
                if start {
                    tokio::spawn(async move {
                        let sid = fetcher.conn.server_id.clone();
                        if let Err(e) = fetcher.run().await {
                            tracing::debug!("background watchlist refresh failed: {e:#}");
                        }
                        lock(&fetcher.cache).refreshing.remove(&sid);
                    });
                }
                Ok(list)
            }
            None => fetcher.run().await,
        }
    }

    /// Fetch the watchlist now, bypassing the list cache (guid resolutions stay cached).
    #[allow(dead_code)]
    pub async fn watchlist_refresh(&self, conn: &ServerConn) -> Result<Vec<Entry>> {
        self.watchlist_fetcher(conn)?.run().await
    }

    /// Drop all cached watchlist data (lists and guid resolutions).
    pub fn clear_watchlist_cache(&self) {
        let mut c = lock(&self.watchlist_cache);
        c.lists.clear();
        c.guids.clear();
    }

    fn watchlist_fetcher(&self, conn: &ServerConn) -> Result<Fetcher> {
        Ok(Fetcher {
            http: self.http.clone(),
            client_id: self.client_id.clone(),
            token: self.account_token()?,
            cache: self.watchlist_cache.clone(),
            conn: conn.clone(),
        })
    }
}

impl Fetcher {
    async fn run(&self) -> Result<Vec<Entry>> {
        let wanted = self.fetch_plex_tv().await?;
        let sid = self.conn.server_id.clone();

        // Resolve guids (cached), preserving order.
        let mut keys: Vec<String> = Vec::new();
        let mut to_resolve: Vec<(usize, String, Option<String>, String, String, Option<i32>)> =
            Vec::new();
        {
            let c = lock(&self.cache);
            for (guid, kind, title, year) in wanted.iter() {
                let ck = cache_key(guid.as_deref(), kind, title, *year);
                match c.guids.get(&(sid.clone(), ck.clone())) {
                    Some((Some(rk), at)) if at.elapsed() < GUID_TTL => keys.push(rk.clone()),
                    Some((None, at)) if at.elapsed() < GUID_MISS_TTL => {}
                    _ => {
                        keys.push(String::new()); // placeholder, filled below
                        to_resolve.push((
                            keys.len() - 1,
                            ck,
                            guid.clone(),
                            kind.clone(),
                            title.clone(),
                            *year,
                        ));
                    }
                }
            }
        }
        let conn = &self.conn;
        let results: Vec<(usize, String, Result<Option<Entry>>)> =
            futures::stream::iter(to_resolve.into_iter().map(
                |(slot, ck, guid, kind, title, year)| async move {
                    let r = conn.resolve(guid.as_deref(), &kind, &title, year).await;
                    (slot, ck, r)
                },
            ))
            .buffer_unordered(6)
            .collect()
            .await;
        for (slot, ck, r) in results {
            match r {
                Ok(found) => {
                    let rk = found.map(|e| e.rating_key);
                    if let Some(k) = &rk {
                        keys[slot] = k.clone();
                    }
                    lock(&self.cache)
                        .guids
                        .insert((sid.clone(), ck), (rk, Instant::now()));
                }
                // Offline / server down: fail the whole refresh rather than caching a short list.
                Err(e) if is_network_error(&e) => return Err(e),
                Err(e) => tracing::debug!("watchlist: could not resolve {ck}: {e:#}"),
            }
        }
        let mut seen = HashSet::new();
        keys.retain(|k| !k.is_empty() && seen.insert(k.clone()));

        // One batched request for fresh metadata + watch state.
        let entries = self.conn.metadata_entries(&keys).await?;
        if entries.len() < keys.len() {
            // Items deleted from the server: forget their resolutions.
            let present: HashSet<&str> = entries.iter().map(|e| e.rating_key.as_str()).collect();
            let mut c = lock(&self.cache);
            c.guids.retain(|(s, _), (rk, _)| {
                s != &sid || rk.as_deref().map_or(true, |k| present.contains(k))
            });
        }
        lock(&self.cache)
            .lists
            .insert(sid, (entries.clone(), Instant::now()));
        Ok(entries)
    }

    /// The raw watchlist from plex.tv: (guid, type, title, year).
    async fn fetch_plex_tv(&self) -> Result<Vec<(Option<String>, String, String, Option<i32>)>> {
        let mut out = Vec::new();
        let page = 100usize;
        loop {
            let url = format!(
                "{DISCOVER}/library/sections/watchlist/all?X-Plex-Container-Start={}&X-Plex-Container-Size={page}",
                out.len()
            );
            let rb = plex_headers(self.http.get(&url), &self.client_id, Some(&self.token))
                .timeout(META_TIMEOUT);
            let resp = send_retry(rb, 2)
                .await
                .map_err(|e| request_error(e, "plex.tv", "GET watchlist"))?;
            let v: Value = check_status(resp, "plex.tv watchlist")
                .await?
                .json()
                .await?;
            let c = json::container(&v);
            let items = v_arr(c, "Metadata");
            let n = items.len();
            out.extend(items.iter().map(|m| {
                (
                    v_str(m.get("guid")),
                    v_str(m.get("type")).unwrap_or_default(),
                    v_str(m.get("title")).unwrap_or_default(),
                    v_i32(m.get("year")),
                )
            }));
            let total = v_i64(c.get("totalSize")).map(|t| t as usize);
            if n < page || total.is_some_and(|t| out.len() >= t) || out.len() > 5000 {
                break;
            }
        }
        Ok(out)
    }
}

fn cache_key(guid: Option<&str>, kind: &str, title: &str, year: Option<i32>) -> String {
    match guid.filter(|g| !g.is_empty()) {
        Some(g) => g.to_string(),
        None => format!(
            "title:{kind}:{}:{}",
            title.to_lowercase(),
            year.unwrap_or(0)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(
            cache_key(Some("plex://movie/1"), "movie", "X", None),
            "plex://movie/1"
        );
        assert_eq!(
            cache_key(None, "movie", "Contact", Some(1997)),
            "title:movie:contact:1997"
        );
        assert_eq!(cache_key(Some(""), "show", "A", None), "title:show:a:0");
    }
}
