//! Minimal OpenSubtitles.com REST API v1 client (fallback provider).
//! Docs: https://opensubtitles.stoplight.io/docs/opensubtitles-api
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::time::{Duration, Instant};

const DEFAULT_BASE: &str = "https://api.opensubtitles.com/api/v1";
const USER_AGENT: &str = concat!("PlexOffline v", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Creds {
    pub api_key: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Query {
    /// OpenSubtitles language codes (639-1, `pt-br`, ...).
    pub languages: Vec<String>,
    pub moviehash: Option<String>,
    /// Numeric IMDb id (no `tt`, no leading zeros).
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<String>,
    pub query: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub year: Option<i32>,
    /// "movie" | "episode"
    pub kind: Option<&'static str>,
}

/// One downloadable subtitle file from a search.
#[derive(Debug, Clone)]
pub struct Found {
    pub file_id: i64,
    pub file_name: Option<String>,
    pub language: Option<String>,
    pub release: Option<String>,
    pub download_count: i64,
    pub hearing_impaired: bool,
    pub foreign_parts_only: bool,
    pub ai_translated: bool,
    pub moviehash_match: bool,
    pub from_trusted: bool,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    /// Provider metadata as a name (`Show S01E02` / `Movie 1999`), for plausibility checks.
    pub feature_name: Option<String>,
}

struct Session {
    creds: Creds,
    token: Option<String>,
    base: String,
    at: Instant,
}

pub struct Client {
    http: reqwest::Client,
    session: tokio::sync::Mutex<Option<Session>>,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    pub fn new() -> Client {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(40))
            .user_agent(USER_AGENT)
            .build()
            .unwrap_or_default();
        Client {
            http,
            session: tokio::sync::Mutex::new(None),
        }
    }

    /// Base URL + optional bearer token. Logs in (once per day) when username/password are set;
    /// login failures fall back to anonymous use.
    async fn session(&self, creds: &Creds) -> (String, Option<String>) {
        let mut guard = self.session.lock().await;
        if let Some(s) = guard.as_ref() {
            if s.creds == *creds && s.at.elapsed() < Duration::from_secs(20 * 3600) {
                return (s.base.clone(), s.token.clone());
            }
        }
        let (mut base, mut token) = (DEFAULT_BASE.to_string(), None);
        if let (Some(u), Some(p)) = (creds.username.as_deref(), creds.password.as_deref()) {
            if !u.trim().is_empty() && !p.is_empty() {
                match self.login(creds, u, p).await {
                    Ok((t, b)) => {
                        token = Some(t);
                        if let Some(b) = b {
                            base = b;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("OpenSubtitles login failed, continuing anonymously: {e:#}")
                    }
                }
            }
        }
        *guard = Some(Session {
            creds: creds.clone(),
            token: token.clone(),
            base: base.clone(),
            at: Instant::now(),
        });
        (base, token)
    }

    async fn forget_session(&self) {
        *self.session.lock().await = None;
    }

    async fn login(
        &self,
        creds: &Creds,
        user: &str,
        pass: &str,
    ) -> Result<(String, Option<String>)> {
        #[derive(Deserialize)]
        struct LoginResp {
            token: String,
            base_url: Option<String>,
        }
        let resp = self
            .http
            .post(format!("{DEFAULT_BASE}/login"))
            .header("Api-Key", &creds.api_key)
            .header("Accept", "application/json")
            .json(&serde_json::json!({ "username": user, "password": pass }))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            bail!("login HTTP {status}");
        }
        let r: LoginResp = resp.json().await?;
        let base = r.base_url.filter(|b| !b.trim().is_empty()).map(|b| {
            let b = b.trim().trim_end_matches('/');
            let b = if b.starts_with("http") {
                b.to_string()
            } else {
                format!("https://{b}")
            };
            if b.ends_with("/api/v1") {
                b
            } else {
                format!("{b}/api/v1")
            }
        });
        Ok((r.token, base))
    }

    pub async fn search(&self, creds: &Creds, q: &Query) -> Result<Vec<Found>> {
        let (base, _token) = self.session(creds).await;
        let url = format!("{base}/subtitles?{}", search_params(q));
        let resp = self
            .http
            .get(&url)
            .header("Api-Key", &creds.api_key)
            .header("Accept", "application/json")
            .send()
            .await
            .context("OpenSubtitles search")?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            self.forget_session().await;
            bail!("OpenSubtitles rejected the API key (HTTP {status})");
        }
        if !status.is_success() {
            bail!("OpenSubtitles search HTTP {status}");
        }
        let body: SearchResp = resp.json().await.context("OpenSubtitles search response")?;
        Ok(body
            .data
            .into_iter()
            .filter_map(Found::from_entry)
            .collect())
    }

    /// Request a download link for `file_id` and fetch the file.
    pub async fn download(&self, creds: &Creds, file_id: i64) -> Result<Vec<u8>> {
        #[derive(Deserialize)]
        struct DlResp {
            link: Option<String>,
            message: Option<String>,
        }
        let (base, token) = self.session(creds).await;
        let mut req = self
            .http
            .post(format!("{base}/download"))
            .header("Api-Key", &creds.api_key)
            .header("Accept", "application/json")
            .json(&serde_json::json!({ "file_id": file_id }));
        if let Some(t) = &token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.context("OpenSubtitles download request")?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            self.forget_session().await;
        }
        let text = resp.text().await.unwrap_or_default();
        let parsed: Option<DlResp> = serde_json::from_str(&text).ok();
        if !status.is_success() {
            let msg = parsed
                .and_then(|p| p.message)
                .unwrap_or_else(|| text.chars().take(200).collect());
            bail!("OpenSubtitles download HTTP {status}: {msg}");
        }
        let link = parsed
            .and_then(|p| p.link)
            .ok_or_else(|| anyhow!("OpenSubtitles download: no link in response"))?;
        let file = self
            .http
            .get(&link)
            .send()
            .await
            .context("OpenSubtitles file fetch")?;
        let st = file.status();
        if !st.is_success() {
            bail!("OpenSubtitles file fetch HTTP {st}");
        }
        Ok(file.bytes().await?.to_vec())
    }
}

/// Query string with parameters sorted alphabetically and lowercased (the API redirects
/// otherwise, costing a round trip on weak connections).
pub fn search_params(q: &Query) -> String {
    let mut p: Vec<(&str, String)> = Vec::new();
    if let Some(e) = q.episode {
        p.push(("episode_number", e.to_string()));
    }
    if let Some(id) = &q.imdb_id {
        p.push(("imdb_id", id.clone()));
    }
    if !q.languages.is_empty() {
        let mut l: Vec<String> = q.languages.iter().map(|s| s.to_lowercase()).collect();
        l.sort();
        l.dedup();
        p.push(("languages", l.join(",")));
    }
    if let Some(h) = &q.moviehash {
        p.push(("moviehash", h.to_lowercase()));
    }
    if let Some(s) = &q.query {
        p.push(("query", s.to_lowercase()));
    }
    if let Some(s) = q.season {
        p.push(("season_number", s.to_string()));
    }
    if let Some(id) = &q.tmdb_id {
        p.push(("tmdb_id", id.clone()));
    }
    if let Some(k) = q.kind {
        p.push(("type", k.to_string()));
    }
    if let Some(y) = q.year {
        p.push(("year", y.to_string()));
    }
    p.sort_by(|a, b| a.0.cmp(b.0));
    p.iter()
        .map(|(k, v)| format!("{k}={}", urlencoding::encode(v).replace("%20", "+")))
        .collect::<Vec<_>>()
        .join("&")
}

/// `imdb://tt0012345` -> `12345`; `tmdb://123` -> tmdb `123`.
pub fn ids_from_guids(guids: &[String]) -> (Option<String>, Option<String>) {
    let mut imdb = None;
    let mut tmdb = None;
    for g in guids {
        if let Some(v) = g.strip_prefix("imdb://") {
            let digits: String = v
                .trim_start_matches("tt")
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            let trimmed = digits.trim_start_matches('0');
            if !trimmed.is_empty() {
                imdb.get_or_insert_with(|| trimmed.to_string());
            }
        } else if let Some(v) = g.strip_prefix("tmdb://") {
            if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
                tmdb.get_or_insert_with(|| v.to_string());
            }
        }
    }
    (imdb, tmdb)
}

#[derive(Deserialize, Default)]
struct SearchResp {
    #[serde(default)]
    data: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(default)]
    attributes: Attrs,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Attrs {
    language: Option<String>,
    download_count: Option<i64>,
    hearing_impaired: Option<bool>,
    foreign_parts_only: Option<bool>,
    ai_translated: Option<bool>,
    machine_translated: Option<bool>,
    moviehash_match: Option<bool>,
    from_trusted: Option<bool>,
    release: Option<String>,
    feature_details: Option<Feature>,
    files: Vec<FileEntry>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Feature {
    season_number: Option<i32>,
    episode_number: Option<i32>,
    feature_type: Option<String>,
    title: Option<String>,
    parent_title: Option<String>,
    year: Option<i32>,
}

impl Feature {
    fn name(&self) -> Option<String> {
        let episode = self
            .feature_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("episode"))
            || self.parent_title.is_some();
        if episode {
            let show = self
                .parent_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())?;
            Some(format!(
                "{show} S{:02}E{:02}",
                self.season_number?, self.episode_number?
            ))
        } else {
            let t = self.title.as_deref().filter(|s| !s.trim().is_empty())?;
            Some(match self.year {
                Some(y) => format!("{t} {y}"),
                None => t.to_string(),
            })
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct FileEntry {
    file_id: Option<i64>,
    file_name: Option<String>,
}

impl Found {
    fn from_entry(e: Entry) -> Option<Found> {
        let a = e.attributes;
        // Multi-CD subtitles don't fit a single video file.
        if a.files.len() != 1 {
            return None;
        }
        let f = a.files.into_iter().next()?;
        Some(Found {
            file_id: f.file_id?,
            file_name: f.file_name,
            language: a.language,
            release: a.release,
            download_count: a.download_count.unwrap_or(0),
            hearing_impaired: a.hearing_impaired.unwrap_or(false),
            foreign_parts_only: a.foreign_parts_only.unwrap_or(false),
            ai_translated: a.ai_translated.unwrap_or(false)
                || a.machine_translated.unwrap_or(false),
            moviehash_match: a.moviehash_match.unwrap_or(false),
            from_trusted: a.from_trusted.unwrap_or(false),
            season: a.feature_details.as_ref().and_then(|f| f.season_number),
            episode: a.feature_details.as_ref().and_then(|f| f.episode_number),
            feature_name: a.feature_details.as_ref().and_then(Feature::name),
        })
    }
}

#[allow(dead_code)]
pub fn parse_search(json: &str) -> Result<Vec<Found>> {
    let body: SearchResp = serde_json::from_str(json)?;
    Ok(body
        .data
        .into_iter()
        .filter_map(Found::from_entry)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_sorted_and_encoded() {
        let q = Query {
            languages: vec!["no".into(), "en".into()],
            moviehash: Some("8E245D9679D31E12".into()),
            imdb_id: Some("1234".into()),
            query: Some("Criminal Minds".into()),
            season: Some(4),
            episode: Some(7),
            kind: Some("episode"),
            ..Default::default()
        };
        assert_eq!(
            search_params(&q),
            "episode_number=7&imdb_id=1234&languages=en,no&moviehash=8e245d9679d31e12&query=criminal+minds&season_number=4&type=episode"
                .replace(",", "%2C")
        );
    }

    #[test]
    fn guid_ids() {
        let g = vec![
            "imdb://tt0012345".to_string(),
            "tmdb://987".to_string(),
            "tvdb://5".to_string(),
        ];
        assert_eq!(
            ids_from_guids(&g),
            (Some("12345".into()), Some("987".into()))
        );
        assert_eq!(ids_from_guids(&[]), (None, None));
    }

    #[test]
    fn parses_search_response() {
        let json = r#"{"total_count":2,"data":[
          {"id":"1","type":"subtitle","attributes":{"language":"en","download_count":50,"hearing_impaired":false,
            "foreign_parts_only":false,"ai_translated":false,"machine_translated":false,"moviehash_match":true,
            "from_trusted":null,"release":"Show.S04E07.720p","feature_details":{"season_number":4,"episode_number":7},
            "files":[{"file_id":111,"cd_number":1,"file_name":"a.srt"}]}},
          {"id":"2","type":"subtitle","attributes":{"language":"en","files":[{"file_id":1},{"file_id":2}]}}]}"#;
        let r = parse_search(json).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].file_id, 111);
        assert!(r[0].moviehash_match);
        assert_eq!(r[0].season, Some(4));
    }
}
