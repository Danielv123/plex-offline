//! JSON API handlers.
use super::adapters::{self, connect};
use super::{ApiError, ApiResult, Ctx};
use crate::model::*;
use crate::plex::{Entry, ServerConn};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PASSWORD_MASK: &str = "********";

pub fn routes() -> Router<Ctx> {
    Router::new()
        // auth
        .route("/api/auth", get(auth_get))
        .route("/api/auth/signin", post(auth_signin))
        .route("/api/auth/pin", post(auth_pin_start))
        .route("/api/auth/pin/{id}", get(auth_pin_check))
        .route("/api/auth/pin/pending", get(auth_pin_pending))
        .route("/api/auth/signout", post(auth_signout))
        // servers + browse
        .route("/api/servers", get(servers_list))
        .route("/api/servers/refresh", post(servers_refresh))
        .route("/api/servers/{sid}/sections", get(browse_sections))
        .route("/api/servers/{sid}/sections/{key}/items", get(browse_items))
        .route("/api/servers/{sid}/search", get(browse_search))
        .route(
            "/api/servers/{sid}/items/{rk}/children",
            get(browse_children),
        )
        .route(
            "/api/servers/{sid}/items/{rk}/episodes",
            get(browse_show_episodes),
        )
        .route("/api/servers/{sid}/items/{rk}/meta", get(browse_meta))
        .route("/api/servers/{sid}/items/{rk}", get(browse_details))
        .route("/api/servers/{sid}/ondeck", get(browse_ondeck))
        .route("/api/servers/{sid}/watchlist", get(browse_watchlist))
        // images
        .route("/api/img", get(image_proxy))
        .route("/api/poster/{sid}/{rk}", get(poster))
        .route("/api/local-thumb/{sid}/{rk}", get(local_thumb))
        // offline library
        .route("/api/library", get(library))
        // downloads
        .route("/api/downloads", get(downloads_list).post(downloads_add))
        .route("/api/downloads/pause-all", post(downloads_pause_all))
        .route("/api/downloads/resume-all", post(downloads_resume_all))
        .route("/api/downloads/retry-now", post(downloads_retry_now))
        .route("/api/downloads/{id}/{action}", post(download_action))
        .route("/api/downloads/{id}", delete(download_delete))
        // rules
        .route("/api/rules", get(rules_list).post(rules_create))
        .route(
            "/api/rules/{id}",
            get(rule_get).put(rules_update).delete(rules_delete),
        )
        // watch + play
        .route("/api/items/{sid}/{rk}/watched", post(item_watched))
        .route("/api/play", post(play))
        .route("/api/player", get(player_get))
        .route("/api/player/stop", post(player_stop))
        .route("/api/player/pause", post(player_pause))
        .route("/api/player/seek", post(player_seek))
        .route(
            "/api/player/install",
            get(player_install_status).post(player_install),
        )
        // subtitles
        .route("/api/items/{sid}/{rk}/subtitles", get(subs_get))
        .route("/api/items/{sid}/{rk}/subtitles/search", post(subs_search))
        .route("/api/items/{sid}/{rk}/subtitles/fetch", post(subs_fetch))
        .route("/api/items/{sid}/{rk}/subtitles/want", post(subs_want))
        .route("/api/items/{sid}/{rk}/subtitles/retry", post(subs_retry))
        .route("/api/items/{sid}/{rk}/subtitles/import", post(subs_import))
        .route("/api/subtitles/{id}", delete(subs_delete))
        // settings + status
        .route("/api/settings", get(settings_get).put(settings_put))
        .route("/api/status", get(status))
        .route("/api/sync", post(sync_now))
        .route("/api/open-media-folder", post(open_media_folder))
        .route("/api/open-log-folder", post(open_log_folder))
        .route("/api/diagnostics", get(diagnostics))
        .route("/api/onboarding/ondeck", post(onboarding_ondeck))
        .route("/api/onboarding/ondeck/preview", get(onboarding_preview))
        .route("/api/check-dir", post(check_dir_api))
        .route("/api/rules/preview", post(rules_preview))
        .route("/api/pick-folder", post(pick_folder))
        .route("/api/languages", get(languages_api))
        .route("/api/platform", get(platform_info))
        .route("/api/open-url", post(open_url))
        .route("/api/videos/open", post(open_video_library))
        .route("/api/battery-settings", post(battery_settings))
        .route("/api/update", get(update_get))
        .route("/api/update/check", post(update_check))
        .route("/api/update/check-prerelease", post(update_check_prerelease))
        .route("/api/update/install", post(update_install))
        .route("/api/update/install-regular", post(update_install_regular))
        .route("/api/update/install-prerelease", post(update_install_prerelease))
        .route("/api/update/cancel", post(update_cancel))
        .route("/api/events", get(events))
}

fn item_ref(sid: String, rk: String) -> ItemRef {
    ItemRef {
        server_id: sid,
        rating_key: rk,
    }
}

/// Run blocking work (db + file system) off the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::from(anyhow::anyhow!("task failed: {e}")))?
        .map_err(ApiError::from)
}

// ======================= auth =======================

async fn auth_get(State(ctx): State<Ctx>) -> ApiResult {
    let token = ctx.app.db.account_token()?;
    if token.is_none() {
        return Ok(Json(json!({ "signed_in": false })));
    }
    match tokio::time::timeout(Duration::from_secs(10), ctx.app.plex.account()).await {
        Ok(Ok(Some(a))) => Ok(Json(json!({ "signed_in": true, "account": a }))),
        Ok(Ok(None)) => Ok(Json(json!({ "signed_in": false }))),
        // A stored token while offline still counts as signed in.
        Ok(Err(e)) => Ok(Json(
            json!({ "signed_in": true, "account": null, "offline": true, "error": format!("{e:#}") }),
        )),
        Err(_) => Ok(Json(
            json!({ "signed_in": true, "account": null, "offline": true, "error": "plex.tv timeout" }),
        )),
    }
}

#[derive(Deserialize)]
struct SignIn {
    login: String,
    password: String,
    #[serde(default)]
    otp: Option<String>,
}

async fn auth_signin(State(ctx): State<Ctx>, Json(b): Json<SignIn>) -> ApiResult {
    if b.login.trim().is_empty() || b.password.is_empty() {
        return Err(ApiError::bad("login and password are required"));
    }
    let otp = b.otp.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let acc = ctx
        .app
        .plex
        .sign_in(b.login.trim(), &b.password, otp)
        .await
        .map_err(|e| match crate::plex::http_status(&e) {
            Some(401) | Some(422) => ApiError::new(
                StatusCode::UNAUTHORIZED,
                if otp.is_some() {
                    "Wrong email/username, password or 2FA code"
                } else {
                    "Wrong email/username or password (add the 2FA code if your account uses one)"
                },
            ),
            Some(429) => ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many sign-in attempts; wait a minute and try again",
            ),
            _ => upstream(e),
        })?;
    adapters::after_sign_in(&ctx.app);
    Ok(Json(json!({ "signed_in": true, "account": acc })))
}

/// kv key of the plex.tv PIN sign-in that is waiting for approval. Kept in the database so the
/// sign-in completes even if the page reloads or the process restarts (Android may kill the app
/// while the user approves in the browser).
const PENDING_PIN_KEY: &str = "auth.pending_pin";
/// plex.tv PINs expire after 15 minutes; stop checking then.
const PIN_LIFETIME_MS: i64 = 15 * 60 * 1000;

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct PendingPin {
    id: i64,
    code: String,
    url: String,
    created_ms: i64,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn pending_pin(app: &std::sync::Arc<crate::app::App>) -> Option<PendingPin> {
    let raw = app.db.kv_get(PENDING_PIN_KEY).ok().flatten()?;
    let p: PendingPin = serde_json::from_str(&raw).ok()?;
    if now_ms() - p.created_ms > PIN_LIFETIME_MS {
        let _ = app.db.kv_delete(PENDING_PIN_KEY);
        return None;
    }
    Some(p)
}

fn clear_pending_pin(app: &std::sync::Arc<crate::app::App>, id: i64) {
    if pending_pin(app).map(|p| p.id) == Some(id) {
        let _ = app.db.kv_delete(PENDING_PIN_KEY);
    }
}

/// Id of the PIN the background checker is polling (0 = none).
static PIN_POLLER: crate::atomic::AtomicI64 = crate::atomic::AtomicI64::new(0);

/// Check the pending PIN in the background until it is approved, replaced or expired, so the
/// sign-in finishes without the sign-in page staying open.
fn ensure_pin_poller(app: &std::sync::Arc<crate::app::App>) {
    use std::sync::atomic::Ordering;
    let Some(p) = pending_pin(app) else { return };
    if PIN_POLLER.swap(p.id, Ordering::SeqCst) == p.id {
        return; // already polling this PIN
    }
    let app = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if app.shutdown.is_cancelled() || PIN_POLLER.load(Ordering::SeqCst) != p.id {
                return;
            }
            if pending_pin(&app).map(|q| q.id) != Some(p.id) {
                break; // finished, replaced or expired
            }
            if app.db.account_token().ok().flatten().is_some() {
                clear_pending_pin(&app, p.id);
                break;
            }
            match app.plex.pin_check(p.id).await {
                Ok(Some(acc)) => {
                    clear_pending_pin(&app, p.id);
                    tracing::info!("signed in as {} via plex.tv", acc.username);
                    adapters::after_sign_in(&app);
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    // Expired or unknown PINs end the attempt; network errors are retried.
                    if format!("{e:#}").contains("PIN expired") {
                        clear_pending_pin(&app, p.id);
                        break;
                    }
                    tracing::debug!("PIN check: {e:#}");
                }
            }
        }
        let _ = PIN_POLLER.compare_exchange(p.id, 0, Ordering::SeqCst, Ordering::SeqCst);
    });
}

async fn auth_pin_start(State(ctx): State<Ctx>) -> ApiResult {
    let pin = ctx
        .app
        .plex
        .pin_start()
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    let url = ctx.app.plex.pin_auth_url(&pin);
    let pending = PendingPin { id: pin.id, code: pin.code.clone(), url: url.clone(), created_ms: now_ms() };
    if let Ok(raw) = serde_json::to_string(&pending) {
        let _ = ctx.app.db.kv_set(PENDING_PIN_KEY, &raw);
    }
    ensure_pin_poller(&ctx.app);
    Ok(Json(json!({ "id": pin.id, "code": pin.code, "url": url })))
}

/// The plex.tv sign-in waiting for approval, if any, so a reloaded page can show it again.
async fn auth_pin_pending(State(ctx): State<Ctx>) -> ApiResult {
    if ctx.app.db.account_token().ok().flatten().is_some() {
        return Ok(Json(json!({ "pending": null })));
    }
    ensure_pin_poller(&ctx.app);
    Ok(Json(json!({ "pending": pending_pin(&ctx.app).map(|p| json!({
        "id": p.id, "code": p.code, "url": p.url,
        "expires_in_secs": (PIN_LIFETIME_MS - (now_ms() - p.created_ms)).max(0) / 1000,
    })) })))
}

async fn auth_pin_check(State(ctx): State<Ctx>, Path(id): Path<i64>) -> ApiResult {
    if ctx.app.db.account_token().ok().flatten().is_some() && pending_pin(&ctx.app).is_none() {
        // The background checker already finished this sign-in.
        return Ok(Json(json!({ "done": true, "account": null })));
    }
    match ctx.app.plex.pin_check(id).await {
        Ok(Some(acc)) => {
            clear_pending_pin(&ctx.app, id);
            adapters::after_sign_in(&ctx.app);
            Ok(Json(json!({ "done": true, "account": acc })))
        }
        Ok(None) => Ok(Json(json!({ "done": false }))),
        Err(e) => Err(ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}"))),
    }
}

async fn auth_signout(State(ctx): State<Ctx>) -> ApiResult {
    ctx.app.plex.sign_out()?;
    ctx.app.emit(AppEvent::AuthChanged);
    Ok(Json(json!({ "ok": true })))
}

// ======================= servers =======================

fn server_views(ctx: &Ctx, list: &[ServerInfo]) -> Vec<Value> {
    let st = ctx.app.sync.status(&ctx.app);
    list.iter()
        .map(|s| {
            let health = st.servers.iter().find(|h| h.id == s.id);
            json!({
                "id": s.id,
                "name": s.name,
                "owned": s.owned,
                "last_seen": s.last_seen,
                "online": ctx.app.sync.server_online(&s.id),
                "last_checked": health.map(|h| h.last_checked),
                "last_error": health.and_then(|h| h.last_error.clone()),
                "connections": s.connections.len(),
            })
        })
        .collect()
}

async fn servers_list(State(ctx): State<Ctx>) -> ApiResult {
    let list = ctx.app.db.servers()?;
    Ok(Json(json!(server_views(&ctx, &list))))
}

async fn servers_refresh(State(ctx): State<Ctx>) -> ApiResult {
    let (list, error) =
        match tokio::time::timeout(Duration::from_secs(20), ctx.app.plex.refresh_servers()).await {
            Ok(Ok(l)) => (l, None),
            Ok(Err(e)) => (ctx.app.db.servers()?, Some(format!("{e:#}"))),
            Err(_) => (ctx.app.db.servers()?, Some("plex.tv timeout".to_string())),
        };
    for s in &list {
        ctx.app.plex.invalidate(&s.id);
    }
    // The sync service probes the servers and reports connectivity (ConnectivityChanged).
    ctx.app.sync.trigger();
    Ok(Json(
        json!({ "servers": server_views(&ctx, &list), "error": error }),
    ))
}

// ======================= browse =======================

async fn conn(ctx: &Ctx, sid: &str) -> Result<ServerConn, ApiError> {
    connect(&ctx.app, sid, CONNECT_TIMEOUT)
        .await
        .map_err(|e| ApiError::offline(format!("server unavailable: {e:#}")))
}

/// Map a Plex error to an HTTP status (Plex 404 -> 404, 400 -> 400, 401/403 -> 401, network
/// failures -> 503 offline, else 502) with a short friendly message; the technical text goes
/// into `detail`.
fn upstream(e: anyhow::Error) -> ApiError {
    let detail = format!("{e:#}");
    let msg = crate::plex::user_message(&e);
    let err = match crate::plex::http_status(&e) {
        Some(404) => ApiError::new(StatusCode::NOT_FOUND, msg),
        Some(400) | Some(422) => ApiError::new(StatusCode::BAD_REQUEST, msg),
        Some(401) | Some(403) => ApiError::new(StatusCode::UNAUTHORIZED, msg),
        Some(_) => ApiError::new(StatusCode::BAD_GATEWAY, msg),
        None if e.chain().any(|c| {
            c.downcast_ref::<reqwest::Error>()
                .is_some_and(|r| r.is_connect() || r.is_timeout())
        }) =>
        {
            ApiError::offline(msg)
        }
        None => ApiError::new(StatusCode::BAD_GATEWAY, msg),
    };
    err.with_detail(detail)
}

/// Add local status to browse entries: download state (with queue position), downloaded
/// flag, show rule.
fn decorate(ctx: &Ctx, sid: &str, entries: Vec<Entry>) -> Vec<Value> {
    let all = ctx.app.db.downloads().unwrap_or_default();
    let positions = queue_positions(&all);
    let dls: HashMap<String, Download> = all
        .into_iter()
        .filter(|d| d.server_id == sid)
        .map(|d| (d.rating_key.clone(), d))
        .collect();
    let local: HashSet<String> = ctx
        .app
        .db
        .with(|c| {
            let mut st = c.prepare(
                "SELECT rating_key FROM items WHERE server_id=?1 AND local_path IS NOT NULL",
            )?;
            let rows = st.query_map([sid], |r| r.get::<_, String>(0))?;
            rows.collect()
        })
        .unwrap_or_default();
    let rules: HashMap<String, Rule> = ctx
        .app
        .db
        .rules()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.server_id == sid && r.kind == RuleKind::Show)
        .filter_map(|r| r.target_rating_key.clone().map(|k| (k, r)))
        .collect();
    entries
        .into_iter()
        .map(|e| {
            let rk = e.rating_key.clone();
            let mut v = serde_json::to_value(&e).unwrap_or(Value::Null);
            if let Some(o) = v.as_object_mut() {
                if let Some(d) = dls.get(&rk) {
                    let mut b = download_brief(
                        d,
                        positions.get(&d.id).copied(),
                        ctx.app.downloads.live_progress(d.id),
                    );
                    if d.state != DownloadState::Completed {
                        b["readiness"] = readiness_json(&ctx.app, &item_ref(sid.to_string(), rk.clone()));
                    }
                    o.insert("download".into(), b);
                }
                o.insert("downloaded".into(), json!(local.contains(&rk)));
                if let Some(r) = rules.get(&rk) {
                    o.insert("rule".into(), json!(r));
                }
            }
            v
        })
        .collect()
}

/// Can a downloading item be played smoothly now (from its resume point)? `null` if unknown.
/// See `download::live::estimate`.
fn readiness_json(app: &std::sync::Arc<crate::app::App>, r: &ItemRef) -> Value {
    let start = app
        .db
        .watch_state(r)
        .ok()
        .flatten()
        .filter(|w| !w.watched)
        .map(|w| w.view_offset_ms)
        .unwrap_or(0);
    match app.downloads.readiness(app, r, start) {
        Some(x) => json!(x),
        None => Value::Null,
    }
}

/// 1-based position of each queued/downloading download in the queue (priority order).
fn queue_positions(all: &[Download]) -> HashMap<i64, usize> {
    let mut active: Vec<&Download> = all
        .iter()
        .filter(|d| matches!(d.state, DownloadState::Queued | DownloadState::Downloading))
        .collect();
    active.sort_by_key(|d| (d.state != DownloadState::Downloading, d.priority, d.id));
    active
        .iter()
        .enumerate()
        .map(|(i, d)| (d.id, i + 1))
        .collect()
}

/// Download fields for browse entries. Uses the model's own serialisation, so new fields
/// (e.g. live `bytes_received`) show up without changes here.
fn download_brief(d: &Download, queue_pos: Option<usize>, live: Option<(u64, u64)>) -> Value {
    let mut v = serde_json::to_value(d).unwrap_or_else(|_| json!({}));
    if let Some(o) = v.as_object_mut() {
        if let Some((received, speed)) = live {
            o.insert(
                "bytes_received".into(),
                json!((received as i64).max(d.bytes_done)),
            );
            o.insert("speed_bps".into(), json!(speed));
        }
        for k in ["etag", "last_modified"] {
            o.remove(k);
        }
        o.insert("queue_pos".into(), json!(queue_pos));
    }
    v
}

async fn browse_sections(State(ctx): State<Ctx>, Path(sid): Path<String>) -> ApiResult {
    let c = conn(&ctx, &sid).await?;
    let secs = c.sections().await.map_err(upstream)?;
    let secs: Vec<_> = secs
        .into_iter()
        .filter(|s| s.kind == "movie" || s.kind == "show")
        .collect();
    Ok(Json(json!(secs)))
}

#[derive(Deserialize)]
struct BrowseQ {
    #[serde(default)]
    start: usize,
    #[serde(default)]
    size: Option<usize>,
    #[serde(default)]
    sort: Option<String>,
    #[serde(default)]
    unwatched: Option<String>,
}

fn truthy(s: &Option<String>) -> bool {
    matches!(
        s.as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

async fn browse_items(
    State(ctx): State<Ctx>,
    Path((sid, key)): Path<(String, String)>,
    Query(q): Query<BrowseQ>,
) -> ApiResult {
    let c = conn(&ctx, &sid).await?;
    let size = q.size.unwrap_or(60).clamp(1, 500);
    let sort = q.sort.as_deref().filter(|s| !s.is_empty());
    let (items, total) = c
        .browse(&key, q.start, size, sort, truthy(&q.unwatched))
        .await
        .map_err(upstream)?;
    Ok(Json(
        json!({ "items": decorate(&ctx, &sid, items), "total": total, "start": q.start, "size": size }),
    ))
}

#[derive(Deserialize)]
struct SearchQ {
    q: String,
}

async fn browse_search(
    State(ctx): State<Ctx>,
    Path(sid): Path<String>,
    Query(q): Query<SearchQ>,
) -> ApiResult {
    if q.q.trim().is_empty() {
        return Ok(Json(json!([])));
    }
    let c = conn(&ctx, &sid).await?;
    let items = c.search(q.q.trim()).await.map_err(upstream)?;
    Ok(Json(json!(decorate(&ctx, &sid, items))))
}

async fn browse_children(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
) -> ApiResult {
    let c = conn(&ctx, &sid).await?;
    let items = c.children(&rk).await.map_err(upstream)?;
    Ok(Json(json!(decorate(&ctx, &sid, items))))
}

async fn browse_show_episodes(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
) -> ApiResult {
    let c = conn(&ctx, &sid).await?;
    let items = c.show_episodes(&rk).await.map_err(upstream)?;
    Ok(Json(json!(decorate(&ctx, &sid, items))))
}

async fn browse_details(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
) -> ApiResult {
    let c = conn(&ctx, &sid).await?;
    let d = c.details(&rk).await.map_err(upstream)?;
    let r = item_ref(sid, rk);
    let mut v = serde_json::to_value(&d).map_err(|e| ApiError::from(anyhow::Error::from(e)))?;
    if let Some(o) = v.as_object_mut() {
        let positions = queue_positions(&ctx.app.db.downloads()?);
        let dl = ctx.app.db.download_for(&r)?;
        o.insert(
            "download".into(),
            dl.map(|d| {
                download_brief(
                    &d,
                    positions.get(&d.id).copied(),
                    ctx.app.downloads.live_progress(d.id),
                )
            })
            .unwrap_or(Value::Null),
        );
        o.insert(
            "local".into(),
            json!(ctx.app.db.item(&r)?.and_then(|i| i.local_path)),
        );
        o.insert("watch".into(), json!(ctx.app.db.watch_state(&r)?));
    }
    Ok(Json(v))
}

async fn browse_ondeck(State(ctx): State<Ctx>, Path(sid): Path<String>) -> ApiResult {
    let c = conn(&ctx, &sid).await?;
    let items = c.on_deck().await.map_err(upstream)?;
    Ok(Json(json!(decorate(&ctx, &sid, items))))
}

/// Header data (title, summary, poster) for any item incl. shows and seasons.
async fn browse_meta(State(ctx): State<Ctx>, Path((sid, rk)): Path<(String, String)>) -> ApiResult {
    let c = conn(&ctx, &sid).await?;
    let e = c.metadata_entry(&rk).await.map_err(upstream)?;
    let v = decorate(&ctx, &sid, vec![e]).pop().unwrap_or(Value::Null);
    Ok(Json(v))
}

async fn browse_watchlist(State(ctx): State<Ctx>, Path(sid): Path<String>) -> ApiResult {
    let c = conn(&ctx, &sid).await?;
    let items = ctx.app.plex.watchlist(&c).await.map_err(upstream)?;
    Ok(Json(json!(decorate(&ctx, &sid, items))))
}

// ======================= images =======================

#[derive(Deserialize)]
struct ImgQ {
    sid: String,
    path: String,
    #[serde(default)]
    w: Option<u32>,
    #[serde(default)]
    h: Option<u32>,
}

fn fnv64(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for p in parts {
        for b in p.bytes().chain(std::iter::once(0)) {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

fn image_type(b: &[u8]) -> &'static str {
    if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        "image/webp"
    } else if b.starts_with(b"GIF8") {
        "image/gif"
    } else {
        "image/jpeg"
    }
}

fn image_response(bytes: Vec<u8>) -> Response {
    let ct = image_type(&bytes);
    (
        [
            (header::CONTENT_TYPE, ct),
            (header::CACHE_CONTROL, "private, max-age=86400"),
        ],
        Body::from(bytes),
    )
        .into_response()
}

/// Fetch a (resized) image through the server's photo transcoder, cached on disk so
/// artwork keeps working offline. At most a few fetches per server run at once; recent
/// failures are remembered briefly so a grid of missing posters does not pile up.
pub async fn cached_image(
    ctx: &Ctx,
    sid: &str,
    path: &str,
    w: u32,
    h: u32,
) -> Result<Vec<u8>, ApiError> {
    if !image_path_allowed(path) {
        return Err(ApiError::bad("invalid image path"));
    }
    let (w, h) = (w.clamp(16, 2000), h.clamp(16, 2000));
    let key = format!(
        "{:016x}",
        fnv64(&[sid, path, &w.to_string(), &h.to_string()])
    );
    let dir = ctx.app.paths.cache_dir().join("img").join(&key[..2]);
    let file = dir.join(format!("{key}.img"));
    let read_cached = || async {
        match tokio::fs::read(&file).await {
            Ok(b) if !b.is_empty() => Some(b),
            _ => None,
        }
    };
    if let Some(b) = read_cached().await {
        let f = file.clone();
        tokio::task::spawn_blocking(move || touch(&f));
        return Ok(b);
    }
    if ctx.live.img_recently_failed(&key) {
        return Err(ApiError::not_found("image unavailable (recently failed)"));
    }
    let _permit = ctx
        .live
        .img_limit(sid)
        .acquire_owned()
        .await
        .map_err(|_| ApiError::not_found("shutting down"))?;
    // Another request may have fetched it while we waited.
    if let Some(b) = read_cached().await {
        return Ok(b);
    }
    let fetch = async {
        let c = connect(&ctx.app, sid, Duration::from_secs(6)).await?;
        let url = format!(
            "/photo/:/transcode?width={w}&height={h}&minSize=1&upscale=1&url={}",
            urlencoding::encode(path)
        );
        c.get_bytes(&url).await
    };
    let bytes = match tokio::time::timeout(Duration::from_secs(10), fetch).await {
        Ok(Ok(b)) if !b.is_empty() => b,
        Ok(Ok(_)) => {
            ctx.live.img_failed(&key);
            return Err(ApiError::not_found("empty image"));
        }
        Ok(Err(e)) => {
            ctx.live.img_failed(&key);
            return Err(ApiError::not_found(format!("image unavailable: {e:#}")));
        }
        Err(_) => {
            ctx.live.img_failed(&key);
            return Err(ApiError::not_found("image timeout"));
        }
    };
    let tmp = dir.join(format!("{key}.tmp"));
    let _ = tokio::fs::create_dir_all(&dir).await;
    if tokio::fs::write(&tmp, &bytes).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, &file).await;
    }
    // Keep the cache bounded: prune now and then (cheap directory walk).
    if IMG_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 100 == 99 {
        let root = ctx.app.paths.cache_dir().join("img");
        tokio::task::spawn_blocking(move || prune_image_cache(&root, IMG_CACHE_MAX_BYTES));
    }
    Ok(bytes)
}

pub const IMG_CACHE_MAX_BYTES: u64 = 500 * 1024 * 1024;
static IMG_WRITES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Only server-relative Plex artwork paths. Absolute URLs would make the server's photo
/// transcoder fetch arbitrary (LAN) URLs; watchlist entries are resolved to server items,
/// so nothing in the UI needs them.
pub fn image_path_allowed(path: &str) -> bool {
    const PREFIXES: [&str; 3] = ["/library/metadata/", "/library/collections/", "/photo/"];
    path.len() <= 1024
        && PREFIXES.iter().any(|p| path.starts_with(p))
        && !path.contains("://")
        && !path.contains("..")
        && !path.contains(char::from(92))
        && !path.contains("//")
        && !path.contains('@')
        && !path.to_ascii_lowercase().contains("url=")
        && path.chars().all(|c| c.is_ascii_graphic())
}

/// Delete least recently used cache files (by mtime) until the cache is at most 90% of
/// `max_bytes`; also removes leftover temp files. Returns the number of files removed.
pub fn prune_image_cache(root: &std::path::Path, max_bytes: u64) -> usize {
    let mut files = Vec::new();
    let mut total = 0u64;
    let mut removed = 0;
    for sub in std::fs::read_dir(root).into_iter().flatten().flatten() {
        for f in std::fs::read_dir(sub.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = f.path();
            let Ok(md) = f.metadata() else { continue };
            if !md.is_file() {
                continue;
            }
            let mtime = md.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if path.extension().is_some_and(|e| e == "tmp") {
                let old = mtime
                    .elapsed()
                    .map(|d| d > Duration::from_secs(3600))
                    .unwrap_or(false);
                if old && std::fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
                continue;
            }
            total += md.len();
            files.push((mtime, md.len(), path));
        }
    }
    if total <= max_bytes {
        return removed;
    }
    files.sort_by_key(|f| f.0);
    let target = max_bytes / 10 * 9;
    for (_, len, path) in files {
        if total <= target {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
            removed += 1;
        }
    }
    tracing::info!("image cache pruned: {removed} files removed");
    removed
}

/// Mark a cache hit as recently used (best effort, at most once an hour per file).
fn touch(file: &std::path::Path) {
    let Ok(md) = std::fs::metadata(file) else {
        return;
    };
    let stale = md
        .modified()
        .ok()
        .and_then(|m| m.elapsed().ok())
        .is_some_and(|d| d > Duration::from_secs(3600));
    if stale {
        if let Ok(f) = std::fs::File::options().write(true).open(file) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }
}

async fn image_proxy(State(ctx): State<Ctx>, Query(q): Query<ImgQ>) -> Result<Response, ApiError> {
    let b = cached_image(
        &ctx,
        &q.sid,
        &q.path,
        q.w.unwrap_or(300),
        q.h.unwrap_or(450),
    )
    .await;
    image_or_placeholder(b)
}

/// 1x1 transparent GIF: missing artwork answers 200 with this (the UI shows its title
/// placeholder for 1px images) instead of a 404 that browsers log as a console error.
const PLACEHOLDER_GIF: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b,
];

fn image_or_placeholder(r: Result<Vec<u8>, ApiError>) -> Result<Response, ApiError> {
    match r {
        Ok(b) => Ok(image_response(b)),
        Err(e) if e.status == StatusCode::BAD_REQUEST => Err(e),
        Err(_) => Ok((
            [
                (header::CONTENT_TYPE, "image/gif"),
                (header::CACHE_CONTROL, "no-store"),
                (header::HeaderName::from_static("x-placeholder"), "1"),
            ],
            Body::from(PLACEHOLDER_GIF),
        )
            .into_response()),
    }
}

async fn local_thumb(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let r = item_ref(sid.clone(), rk.clone());
    let item = ctx.app.db.item(&r)?;
    if let Some(p) = item.as_ref().and_then(|i| i.local_thumb.clone()) {
        if let Ok(b) = tokio::fs::read(&p).await {
            return Ok(image_response(b));
        }
    }
    match &item {
        Some(i) => {
            let (w, h) = if i.kind == ItemKind::Episode {
                (400, 225)
            } else {
                (300, 450)
            };
            let path = i
                .thumb
                .clone()
                .unwrap_or_else(|| format!("/library/metadata/{rk}/thumb"));
            image_or_placeholder(cached_image(&ctx, &sid, &path, w, h).await)
        }
        // Not an item of its own: a show (or season). Use its poster with fallbacks, else
        // the first downloaded episode's thumbnail (works offline).
        None => {
            if let Ok(b) = poster_image(&ctx, &sid, &rk, 300, 450).await {
                return Ok(image_response(b));
            }
            let thumb: Option<String> = ctx
                .app
                .db
                .with(|c| {
                    use rusqlite::OptionalExtension;
                    c.query_row(
                        "SELECT local_thumb FROM items WHERE server_id=?1 AND show_rating_key=?2 \
                         AND local_thumb IS NOT NULL ORDER BY season_index, episode_index LIMIT 1",
                        [&sid, &rk],
                        |r| r.get(0),
                    )
                    .optional()
                })
                .unwrap_or(None);
            if let Some(p) = thumb {
                if let Ok(b) = tokio::fs::read(&p).await {
                    return Ok(image_response(b));
                }
            }
            image_or_placeholder(Err(ApiError::not_found("no artwork")))
        }
    }
}

/// Poster for any item with fallbacks (own thumb, art, parent thumbs, first episode).
/// The working path is remembered (kv) so it is found again offline from the cache.
pub async fn poster_image(
    ctx: &Ctx,
    sid: &str,
    rk: &str,
    w: u32,
    h: u32,
) -> Result<Vec<u8>, ApiError> {
    let key = format!("poster.{sid}.{rk}");
    let known = ctx.app.db.kv_get(&key).ok().flatten();
    if let Some(p) = &known {
        if let Ok(b) = cached_image(ctx, sid, p, w, h).await {
            return Ok(b);
        }
    }
    let candidates = {
        let resolved = async {
            let c = connect(&ctx.app, sid, Duration::from_secs(6)).await?;
            c.poster_candidates(rk).await
        };
        match tokio::time::timeout(Duration::from_secs(10), resolved).await {
            Ok(Ok(v)) => v,
            _ => vec![format!("/library/metadata/{rk}/thumb")],
        }
    };
    for p in candidates.iter().filter(|p| Some(*p) != known.as_ref()) {
        if !image_path_allowed(p) {
            continue;
        }
        if let Ok(b) = cached_image(ctx, sid, p, w, h).await {
            let _ = ctx.app.db.kv_set(&key, p);
            return Ok(b);
        }
    }
    Err(ApiError::not_found("no artwork"))
}

#[derive(Deserialize)]
struct SizeQ {
    #[serde(default)]
    w: Option<u32>,
    #[serde(default)]
    h: Option<u32>,
}

async fn poster(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
    Query(q): Query<SizeQ>,
) -> Result<Response, ApiError> {
    if rk.is_empty() || rk.len() > 32 || !rk.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(ApiError::bad("invalid rating key"));
    }
    image_or_placeholder(
        poster_image(&ctx, &sid, &rk, q.w.unwrap_or(300), q.h.unwrap_or(450)).await,
    )
}

/// Warm the image cache for an item (and its show) so the offline library has artwork.
fn prefetch_art(ctx: &Ctx, sid: &str, rks: Vec<String>) {
    let ctx = ctx.clone();
    let sid = sid.to_string();
    tokio::spawn(async move {
        for rk in rks {
            if ctx.app.shutdown.is_cancelled() {
                break;
            }
            let r = item_ref(sid.clone(), rk.clone());
            let item = ctx.app.db.item(&r).ok().flatten();
            let (path, w, h) = match &item {
                Some(i) if i.kind == ItemKind::Episode => (
                    i.thumb
                        .clone()
                        .unwrap_or_else(|| format!("/library/metadata/{rk}/thumb")),
                    400,
                    225,
                ),
                Some(i) => (
                    i.thumb
                        .clone()
                        .unwrap_or_else(|| format!("/library/metadata/{rk}/thumb")),
                    300,
                    450,
                ),
                None => {
                    // Shows/seasons: resolve a poster with fallbacks and cache it.
                    let _ = poster_image(&ctx, &sid, &rk, 300, 450).await;
                    continue;
                }
            };
            let _ = cached_image(&ctx, &sid, &path, w, h).await;
        }
    });
}

// ======================= offline library =======================

#[derive(serde::Serialize)]
struct LibItem {
    server_id: String,
    rating_key: String,
    kind: ItemKind,
    title: String,
    display_name: String,
    year: Option<i32>,
    summary: Option<String>,
    duration_ms: Option<i64>,
    season_index: Option<i32>,
    episode_index: Option<i32>,
    show_title: Option<String>,
    show_rating_key: Option<String>,
    size_bytes: Option<i64>,
    file_exists: bool,
    local_path: Option<String>,
    watched: bool,
    view_offset_ms: i64,
    last_viewed_at: Option<Millis>,
    subtitles: Vec<String>,
    subtitle_wants: Vec<Value>,
    added_at: Millis,
    download_id: Option<i64>,
}

#[derive(serde::Serialize)]
struct LibSeason {
    index: i32,
    episodes: Vec<LibItem>,
}

#[derive(serde::Serialize)]
struct LibShow {
    server_id: String,
    show_rating_key: String,
    title: String,
    episode_count: usize,
    unwatched_count: usize,
    size_bytes: i64,
    rule: Option<Rule>,
    last_added: Millis,
    seasons: Vec<LibSeason>,
    /// Episodes of this show that are still downloading (playable while they download).
    partial: Vec<Value>,
}

/// Group all downloaded items: shows -> seasons -> episodes, plus movies.
pub fn build_library(db: &crate::db::Db) -> anyhow::Result<Value> {
    let items = db.local_items()?;
    let watch: HashMap<(String, String), WatchState> = db
        .all_watch_states()?
        .into_iter()
        .map(|w| ((w.server_id.clone(), w.rating_key.clone()), w))
        .collect();
    let subs: Vec<(String, String, Option<String>)> = db.with(|c| {
        let mut st =
            c.prepare("SELECT server_id, rating_key, language FROM subtitles ORDER BY id")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect()
    })?;
    let mut sub_map: HashMap<(String, String), Vec<String>> = HashMap::new();
    for (s, rk, l) in subs {
        let v = sub_map.entry((s, rk)).or_default();
        let l = l.unwrap_or_else(|| "und".into());
        if !v.contains(&l) {
            v.push(l);
        }
    }
    let wants: Vec<(String, String, String, String)> = db.with(|c| {
        let mut st =
            c.prepare("SELECT server_id, rating_key, language, state FROM subtitle_wants")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect()
    })?;
    let mut want_map: HashMap<(String, String), Vec<Value>> = HashMap::new();
    for (s, rk, l, st) in wants {
        want_map
            .entry((s, rk))
            .or_default()
            .push(json!({ "language": l, "state": st }));
    }
    let completed: HashMap<(String, String), (i64, Millis)> = db
        .downloads()?
        .into_iter()
        .map(|d| {
            (
                (d.server_id.clone(), d.rating_key.clone()),
                (d.id, d.completed_at.unwrap_or(d.updated_at)),
            )
        })
        .collect();
    let rules: HashMap<(String, String), Rule> = db
        .rules()?
        .into_iter()
        .filter(|r| r.kind == RuleKind::Show)
        .filter_map(|r| {
            r.target_rating_key
                .clone()
                .map(|k| ((r.server_id.clone(), k), r))
        })
        .collect();

    let mut shows: Vec<LibShow> = Vec::new();
    let mut show_idx: HashMap<(String, String), usize> = HashMap::new();
    let mut movies = Vec::new();
    let mut total: i64 = 0;
    for it in items {
        let key = (it.server_id.clone(), it.rating_key.clone());
        let meta = it
            .local_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok());
        let size = meta.as_ref().map(|m| m.len() as i64).or(it.part_size);
        total += size.unwrap_or(0);
        let w = watch.get(&key);
        let li = LibItem {
            display_name: it.display_name(),
            server_id: it.server_id.clone(),
            rating_key: it.rating_key.clone(),
            kind: it.kind,
            title: it.title.clone(),
            year: it.year,
            summary: it.summary.clone(),
            duration_ms: it.duration_ms,
            season_index: it.season_index,
            episode_index: it.episode_index,
            show_title: it.show_title.clone(),
            show_rating_key: it.show_rating_key.clone(),
            size_bytes: size,
            file_exists: meta.is_some(),
            local_path: it.local_path.clone(),
            watched: w.map(|w| w.watched).unwrap_or(false),
            view_offset_ms: w.map(|w| w.view_offset_ms).unwrap_or(0),
            last_viewed_at: w.and_then(|w| w.last_viewed_at.or(Some(w.local_updated_at))),
            subtitles: sub_map.remove(&key).unwrap_or_default(),
            subtitle_wants: want_map.remove(&key).unwrap_or_default(),
            added_at: completed.get(&key).map(|c| c.1).unwrap_or(it.updated_at),
            download_id: completed.get(&key).map(|c| c.0),
        };
        match (it.kind, it.show_rating_key.clone()) {
            (ItemKind::Episode, Some(show_rk)) => {
                let sk = (it.server_id.clone(), show_rk.clone());
                let idx = *show_idx.entry(sk.clone()).or_insert_with(|| {
                    shows.push(LibShow {
                        server_id: it.server_id.clone(),
                        show_rating_key: show_rk.clone(),
                        title: it
                            .show_title
                            .clone()
                            .unwrap_or_else(|| "Unknown show".into()),
                        episode_count: 0,
                        unwatched_count: 0,
                        size_bytes: 0,
                        rule: rules.get(&sk).cloned(),
                        last_added: 0,
                        seasons: vec![],
                        partial: vec![],
                    });
                    shows.len() - 1
                });
                let show = &mut shows[idx];
                show.episode_count += 1;
                if !li.watched {
                    show.unwatched_count += 1;
                }
                show.size_bytes += li.size_bytes.unwrap_or(0);
                show.last_added = show.last_added.max(li.added_at);
                let si = li.season_index.unwrap_or(0);
                match show.seasons.iter_mut().find(|s| s.index == si) {
                    Some(s) => s.episodes.push(li),
                    None => show.seasons.push(LibSeason {
                        index: si,
                        episodes: vec![li],
                    }),
                }
            }
            _ => movies.push(li),
        }
    }
    // Unfinished downloads of shows in the library: "Play next" may offer them.
    let local_keys: HashSet<(String, String)> = shows
        .iter()
        .flat_map(|s| s.seasons.iter().flat_map(|se| se.episodes.iter()))
        .map(|e| (e.server_id.clone(), e.rating_key.clone()))
        .collect();
    for d in db.downloads()? {
        if d.state == DownloadState::Completed {
            continue;
        }
        let r = ItemRef {
            server_id: d.server_id.clone(),
            rating_key: d.rating_key.clone(),
        };
        if local_keys.contains(&(r.server_id.clone(), r.rating_key.clone())) {
            continue;
        }
        let Some(it) = db.item(&r)? else { continue };
        let (ItemKind::Episode, Some(show_rk)) = (it.kind, it.show_rating_key.clone()) else {
            continue;
        };
        let Some(idx) = show_idx.get(&(it.server_id.clone(), show_rk)) else {
            continue;
        };
        let w = watch.get(&(r.server_id.clone(), r.rating_key.clone()));
        let total = d.bytes_total.or(it.part_size).unwrap_or(0);
        shows[*idx].partial.push(json!({
            "server_id": it.server_id,
            "rating_key": it.rating_key,
            "kind": it.kind,
            "title": it.title,
            "display_name": it.display_name(),
            "show_title": it.show_title,
            "show_rating_key": it.show_rating_key,
            "season_index": it.season_index,
            "episode_index": it.episode_index,
            "duration_ms": it.duration_ms,
            "watched": w.map(|w| w.watched).unwrap_or(false),
            "view_offset_ms": w.map(|w| w.view_offset_ms).unwrap_or(0),
            "partial": true,
            "file_exists": false,
            "download_id": d.id,
            "download_state": d.state,
            "progress": if total > 0 { (d.bytes_done as f64 / total as f64).min(1.0) } else { 0.0 },
        }));
    }
    for s in &mut shows {
        s.seasons.sort_by_key(|s| s.index);
        for se in &mut s.seasons {
            se.episodes.sort_by_key(|e| e.episode_index.unwrap_or(0));
        }
    }
    shows.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    movies.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    Ok(json!({ "shows": shows, "movies": movies, "total_size": total }))
}

async fn library(State(ctx): State<Ctx>) -> ApiResult {
    let app = ctx.app.clone();
    Ok(Json(
        blocking(move || {
            let mut v = build_library(&app.db)?;
            // Readiness of episodes that are still downloading.
            if let Some(shows) = v["shows"].as_array_mut() {
                for s in shows {
                    if let Some(parts) = s["partial"].as_array_mut() {
                        for p in parts {
                            let r = item_ref(
                                p["server_id"].as_str().unwrap_or("").into(),
                                p["rating_key"].as_str().unwrap_or("").into(),
                            );
                            p["readiness"] = readiness_json(&app, &r);
                        }
                    }
                }
            }
            Ok(v)
        })
        .await?,
    ))
}

// ======================= downloads =======================

async fn downloads_list(State(ctx): State<Ctx>) -> ApiResult {
    let db = ctx.app.db.clone();
    let live = ctx.live.clone();
    let app = ctx.app.clone();
    let v = blocking(move || {
        let dls = db.downloads()?;
        let mut out = Vec::with_capacity(dls.len());
        let mut readiness_budget = 100usize;
        for d in dls {
            let r = ItemRef { server_id: d.server_id.clone(), rating_key: d.rating_key.clone() };
            let item = db.item(&r)?;
            let lp = if d.state == DownloadState::Downloading { app.downloads.live_progress(d.id) } else { None };
            let speed = match lp {
                Some((_, s)) if s > 0 => s,
                _ if d.state == DownloadState::Downloading => live.speed(d.id),
                _ => 0,
            };
            let received = lp.map(|(r, _)| r as i64).unwrap_or(d.bytes_done).max(d.bytes_done);
            let total = d.bytes_total.or(item.as_ref().and_then(|i| i.part_size));
            let eta = match (total, speed) {
                (Some(t), s) if s > 0 && t > received => Some((t - received) as u64 / s),
                _ => None,
            };
            let progress = match total {
                Some(t) if t > 0 => (received as f64 / t as f64).min(1.0),
                _ => 0.0,
            };
            out.push(json!({
                "id": d.id,
                "server_id": d.server_id,
                "rating_key": d.rating_key,
                "state": d.state,
                "priority": d.priority,
                "bytes_done": d.bytes_done,
                "bytes_received": received,
                "bytes_total": total,
                "progress": progress,
                "speed_bps": speed,
                "eta_secs": eta,
                "error": d.error,
                "attempts": d.attempts,
                "rule_id": d.rule_id,
                "created_at": d.created_at,
                "completed_at": d.completed_at,
                "name": item.as_ref().map(|i| i.display_name()).unwrap_or_else(|| format!("Item {}", d.rating_key)),
                "kind": item.as_ref().map(|i| i.kind),
                "show_title": item.as_ref().and_then(|i| i.show_title.clone()),
                "show_rating_key": item.as_ref().and_then(|i| i.show_rating_key.clone()),
                "playing": app.downloads.is_watched(&r),
            }));
            // Play while downloading: how soon it plays smoothly (first ones in the queue).
            if d.state != DownloadState::Completed && readiness_budget > 0 {
                readiness_budget -= 1;
                if let Some(o) = out.last_mut().and_then(|v| v.as_object_mut()) {
                    o.insert("readiness".into(), readiness_json(&app, &r));
                }
            }
            // Any further model fields (e.g. live `bytes_received`) pass through unchanged.
            if let (Some(o), Value::Object(raw)) = (out.last_mut().and_then(|v| v.as_object_mut()), serde_json::to_value(&d)?) {
                for (k, v) in raw {
                    if k != "etag" && k != "last_modified" {
                        o.entry(k).or_insert(v);
                    }
                }
            }
        }
        Ok(json!(out))
    })
    .await?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct AddDownload {
    server_id: String,
    #[serde(default)]
    rating_key: Option<String>,
    #[serde(default)]
    show_rating_key: Option<String>,
    #[serde(default)]
    season_rating_key: Option<String>,
    /// Only episodes not yet watched on Plex.
    #[serde(default)]
    unwatched_only: bool,
    /// Max number of episodes to enqueue (e.g. "next N unwatched").
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    include_specials: bool,
}

async fn downloads_add(State(ctx): State<Ctx>, Json(b): Json<AddDownload>) -> ApiResult {
    let app = ctx.app.clone();
    if let Some(rk) = b.rating_key.clone().filter(|s| !s.is_empty()) {
        let r = item_ref(b.server_id.clone(), rk.clone());
        let id = app
            .downloads
            .enqueue(&app, &r, None)
            .await
            .map_err(upstream)?;
        app.downloads.kick();
        let mut art = vec![rk];
        if let Some(show) = app.db.item(&r)?.and_then(|i| i.show_rating_key) {
            art.push(show);
        }
        prefetch_art(&ctx, &b.server_id, art);
        return Ok(Json(json!({ "ids": [id], "errors": [] })));
    }
    let c = conn(&ctx, &b.server_id).await?;
    let mut eps = if let Some(season) = b.season_rating_key.clone().filter(|s| !s.is_empty()) {
        let mut v = c.children(&season).await.map_err(upstream)?;
        v.sort_by_key(|e| (e.season_index.unwrap_or(0), e.episode_index.unwrap_or(0)));
        v
    } else if let Some(show) = b.show_rating_key.clone().filter(|s| !s.is_empty()) {
        let v = c.show_episodes(&show).await.map_err(upstream)?;
        if b.include_specials {
            v
        } else {
            v.into_iter()
                .filter(|e| e.season_index.unwrap_or(1) != 0)
                .collect()
        }
    } else {
        return Err(ApiError::bad(
            "rating_key, show_rating_key or season_rating_key required",
        ));
    };
    eps.retain(|e| e.kind == "episode" || e.kind == "movie");
    if b.unwatched_only {
        eps.retain(|e| e.view_count.unwrap_or(0) == 0);
    }
    if let Some(n) = b.limit {
        eps.truncate(n);
    }
    let mut ids = Vec::new();
    let mut errors = Vec::new();
    for e in &eps {
        let r = item_ref(b.server_id.clone(), e.rating_key.clone());
        match app.downloads.enqueue(&app, &r, None).await {
            Ok(id) => ids.push(id),
            Err(err) => errors.push(json!({ "rating_key": e.rating_key, "title": e.title, "error": format!("{err:#}") })),
        }
    }
    app.downloads.kick();
    let mut art: Vec<String> = eps.iter().take(30).map(|e| e.rating_key.clone()).collect();
    if let Some(show) = b
        .show_rating_key
        .clone()
        .or_else(|| eps.first().and_then(|e| e.show_rating_key.clone()))
    {
        art.insert(0, show);
    }
    prefetch_art(&ctx, &b.server_id, art);
    if ids.is_empty() && !errors.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            errors[0]["error"]
                .as_str()
                .unwrap_or("enqueue failed")
                .to_string(),
        ));
    }
    Ok(Json(json!({ "ids": ids, "errors": errors })))
}

async fn downloads_pause_all(State(ctx): State<Ctx>) -> ApiResult {
    let n = adapters::pause_all(&ctx.app)?;
    Ok(Json(json!({ "ok": true, "count": n })))
}

async fn downloads_resume_all(State(ctx): State<Ctx>) -> ApiResult {
    let n = adapters::resume_all(&ctx.app)?;
    Ok(Json(json!({ "ok": true, "count": n })))
}

async fn downloads_retry_now(State(ctx): State<Ctx>) -> ApiResult {
    ctx.app.downloads.retry_now();
    Ok(Json(json!({ "ok": true })))
}

async fn download_action(
    State(ctx): State<Ctx>,
    Path((id, action)): Path<(i64, String)>,
) -> ApiResult {
    let app = &ctx.app;
    if app.db.download(id)?.is_none() {
        return Err(ApiError::not_found("no such download"));
    }
    let dm = &app.downloads;
    match action.as_str() {
        "pause" => dm.pause(app, id)?,
        "resume" => dm.resume(app, id)?,
        // Resume clears this item's backoff; retry_now also clears server backoffs.
        "retry" => {
            dm.resume(app, id)?;
            dm.retry_now();
        }
        "top" => dm.move_to_top(app, id)?,
        "up" => dm.move_up(app, id)?,
        "down" => dm.move_down(app, id)?,
        "bottom" => dm.move_to_bottom(app, id)?,
        _ => return Err(ApiError::not_found("unknown action")),
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct DeleteQ {
    #[serde(default)]
    delete_files: Option<String>,
}

async fn download_delete(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    Query(q): Query<DeleteQ>,
) -> ApiResult {
    if ctx.app.db.download(id)?.is_none() {
        return Err(ApiError::not_found("no such download"));
    }
    ctx.app
        .downloads
        .remove(&ctx.app, id, truthy(&q.delete_files))
        .await?;
    Ok(Json(json!({ "ok": true })))
}

// ======================= rules =======================

#[derive(Deserialize)]
struct RuleInput {
    #[serde(default)]
    server_id: Option<String>,
    #[serde(default)]
    kind: Option<RuleKind>,
    #[serde(default)]
    target_rating_key: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    keep_unwatched: Option<i64>,
    #[serde(default)]
    delete_watched: Option<bool>,
    #[serde(default)]
    delete_after_hours: Option<i64>,
    #[serde(default)]
    include_specials: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
}

impl RuleInput {
    fn apply(self, r: &mut Rule) -> Result<(), ApiError> {
        if let Some(v) = self.server_id {
            r.server_id = v;
        }
        if let Some(v) = self.kind {
            r.kind = v;
        }
        if let Some(v) = self.target_rating_key {
            r.target_rating_key = Some(v).filter(|s| !s.is_empty());
        }
        if let Some(v) = self.title {
            r.title = v;
        }
        if let Some(v) = self.keep_unwatched {
            r.keep_unwatched = v;
        }
        if let Some(v) = self.delete_watched {
            r.delete_watched = v;
        }
        if let Some(v) = self.delete_after_hours {
            r.delete_after_hours = v;
        }
        if let Some(v) = self.include_specials {
            r.include_specials = v;
        }
        if let Some(v) = self.enabled {
            r.enabled = v;
        }
        if r.server_id.is_empty() {
            return Err(ApiError::bad("server_id required"));
        }
        if r.kind == RuleKind::Show && r.target_rating_key.is_none() {
            return Err(ApiError::bad("show rules need target_rating_key"));
        }
        if !(0..=500).contains(&r.keep_unwatched) {
            return Err(ApiError::bad("keep_unwatched must be 0..500"));
        }
        if r.delete_after_hours < 0 {
            return Err(ApiError::bad("delete_after_hours must be >= 0"));
        }
        if r.title.trim().is_empty() {
            r.title = match r.kind {
                RuleKind::Show => "Show".into(),
                RuleKind::OnDeck => "Continue Watching".into(),
                RuleKind::Watchlist => "Watchlist".into(),
            };
        }
        Ok(())
    }
}

fn rules_json(ctx: &Ctx) -> anyhow::Result<Value> {
    let dls = ctx.app.db.downloads()?;
    let rules = ctx.app.db.rules()?;
    let out: Vec<Value> = rules
        .into_iter()
        .map(|r| {
            let mine: Vec<&Download> = dls.iter().filter(|d| d.rule_id == Some(r.id)).collect();
            let mut v = serde_json::to_value(&r).unwrap_or(Value::Null);
            if let Some(o) = v.as_object_mut() {
                o.insert("downloads_total".into(), json!(mine.len()));
                o.insert(
                    "downloads_completed".into(),
                    json!(mine
                        .iter()
                        .filter(|d| d.state == DownloadState::Completed)
                        .count()),
                );
            }
            v
        })
        .collect();
    Ok(json!(out))
}

async fn rules_list(State(ctx): State<Ctx>) -> ApiResult {
    Ok(Json(rules_json(&ctx)?))
}

async fn rule_get(State(ctx): State<Ctx>, Path(id): Path<i64>) -> ApiResult {
    let r = ctx
        .app
        .db
        .rule(id)?
        .ok_or_else(|| ApiError::not_found("no such rule"))?;
    Ok(Json(json!(r)))
}

async fn rules_create(State(ctx): State<Ctx>, Json(b): Json<RuleInput>) -> ApiResult {
    // A second "keep next N" for the same show updates the existing rule.
    let existing = match (
        &b.server_id,
        b.kind.unwrap_or(RuleKind::Show),
        &b.target_rating_key,
    ) {
        (Some(sid), kind, target) => ctx.app.db.rules()?.into_iter().find(|r| {
            &r.server_id == sid
                && r.kind == kind
                && (kind != RuleKind::Show || r.target_rating_key == *target)
        }),
        _ => None,
    };
    let mut r = existing.unwrap_or(Rule {
        id: 0,
        server_id: String::new(),
        kind: RuleKind::Show,
        target_rating_key: None,
        title: String::new(),
        keep_unwatched: 3,
        delete_watched: false,
        delete_after_hours: 24,
        include_specials: false,
        enabled: true,
        created_at: now_ms(),
    });
    b.apply(&mut r)?;
    let id = ctx.app.db.save_rule(&r)?;
    ctx.app.sync.trigger();
    let saved = ctx.app.db.rule(id)?;
    Ok(Json(json!(saved)))
}

async fn rules_update(
    State(ctx): State<Ctx>,
    Path(id): Path<i64>,
    Json(b): Json<RuleInput>,
) -> ApiResult {
    let mut r = ctx
        .app
        .db
        .rule(id)?
        .ok_or_else(|| ApiError::not_found("no such rule"))?;
    b.apply(&mut r)?;
    ctx.app.db.save_rule(&r)?;
    ctx.app.sync.trigger();
    Ok(Json(json!(ctx.app.db.rule(id)?)))
}

async fn rules_delete(State(ctx): State<Ctx>, Path(id): Path<i64>) -> ApiResult {
    // Drop the rule's unfinished downloads first (they would otherwise stay queued).
    let removed = ctx.app.sync.on_rule_deleted(&ctx.app, id).await?;
    ctx.app.db.delete_rule(id)?;
    ctx.app.sync.trigger();
    Ok(Json(json!({ "ok": true, "removed_downloads": removed })))
}

// ======================= watch + play =======================

#[derive(Deserialize)]
struct WatchedBody {
    watched: bool,
}

async fn item_watched(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
    Json(b): Json<WatchedBody>,
) -> ApiResult {
    let r = item_ref(sid, rk);
    ctx.app.sync.set_watched(&ctx.app, &r, b.watched)?;
    ctx.app.emit(AppEvent::WatchStateChanged {
        server_id: r.server_id.clone(),
        rating_key: r.rating_key.clone(),
    });
    Ok(Json(
        json!({ "ok": true, "watch": ctx.app.db.watch_state(&r)? }),
    ))
}

#[derive(Deserialize)]
struct PlayBody {
    server_id: String,
    rating_key: String,
    #[serde(default)]
    from_start: bool,
    /// Answer to "download the rest over mobile data while you watch?" (asked once per item
    /// and app run, when Wi-Fi only is on and the network is metered).
    #[serde(default)]
    allow_metered: Option<bool>,
}

/// Text of the mobile-data question (also in the UI).
const METERED_QUESTION: &str =
    "This file is still downloading. Download the rest over mobile data while you watch?";

async fn play(State(ctx): State<Ctx>, Json(b): Json<PlayBody>) -> ApiResult {
    // Downloaded items play from disk, downloading ones through the range server (the
    // download follows the player), others are streamed by the player (online only).
    let r = item_ref(b.server_id, b.rating_key);
    let app = ctx.app.clone();
    let (a2, r2) = (app.clone(), r.clone());
    let ask = blocking(move || {
        Ok(crate::player::plays_partial(&a2, &r2) && a2.downloads.needs_metered_question(&a2, &r2))
    })
    .await?;
    match b.allow_metered {
        Some(yes) => app.downloads.set_metered_answer(&r, yes),
        None if ask => {
            return Ok(Json(json!({
                "ok": false,
                "needs_confirm": "metered",
                "message": METERED_QUESTION,
            })))
        }
        None => {}
    }
    tokio::task::spawn_blocking(move || app.player.play(&app, &r, b.from_start))
        .await
        .map_err(|e| ApiError::from(anyhow::anyhow!("task failed: {e}")))?
        .map_err(|e| ApiError::bad(format!("{e:#}")))?;
    Ok(Json(json!({ "ok": true })))
}

fn player_json(ctx: &Ctx, with_lib: bool) -> Value {
    let mut v = json!(ctx.app.player.status());
    // Playing a file that is still downloading: buffer state for the now-playing bar.
    v["download"] = json!(ctx.app.player.download_info(&ctx.app));
    if with_lib {
        v["libmpv"] = json!(ctx.app.player.libmpv_status(&ctx.app));
    }
    v
}

async fn player_get(State(ctx): State<Ctx>) -> ApiResult {
    let c = ctx.clone();
    Ok(Json(blocking(move || Ok(player_json(&c, true))).await?))
}

async fn player_stop(State(ctx): State<Ctx>) -> ApiResult {
    let app = ctx.app.clone();
    let stopped = blocking(move || Ok(app.player.stop())).await?;
    Ok(Json(json!({ "ok": true, "stopped": stopped })))
}

#[derive(Deserialize)]
struct PauseBody {
    paused: bool,
}

async fn player_pause(State(ctx): State<Ctx>, Json(b): Json<PauseBody>) -> ApiResult {
    let app = ctx.app.clone();
    blocking(move || app.player.pause_any(b.paused)).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SeekBody {
    position_ms: i64,
}

async fn player_seek(State(ctx): State<Ctx>, Json(b): Json<SeekBody>) -> ApiResult {
    let app = ctx.app.clone();
    blocking(move || app.player.seek_any(b.position_ms)).await?;
    Ok(Json(json!({ "ok": true })))
}

/// Start downloading libmpv in the background; poll `GET /api/player/install` for progress.
async fn player_install(State(ctx): State<Ctx>) -> ApiResult {
    let app = ctx.app.clone();
    tokio::spawn(async move {
        match app.player.install_libmpv(&app).await {
            Ok(p) => app.notice(
                "info",
                format!("Player component installed ({})", p.display()),
            ),
            Err(e) => app.notice("error", format!("Player component install failed: {e:#}")),
        }
    });
    Ok(Json(
        json!({ "ok": true, "install": ctx.app.player.install_status() }),
    ))
}

async fn player_install_status(State(ctx): State<Ctx>) -> ApiResult {
    Ok(Json(json!(ctx.app.player.install_status())))
}

// ======================= subtitles =======================

async fn subs_get(State(ctx): State<Ctx>, Path((sid, rk)): Path<(String, String)>) -> ApiResult {
    let r = item_ref(sid, rk);
    let app = ctx.app.clone();
    // Items not on disk: ask the server (cached for a while) so the dialog can show what
    // exists there; falls back to offline data with `online_error`.
    let local = app.db.item(&r)?.is_some_and(|i| i.local_path.is_some());
    let online = if local {
        None
    } else {
        Some(app.subs.status_online(&app, &r).await?)
    };
    let v = blocking(move || {
        let st = match online {
            Some(st) => st,
            None => app.subs.status(&app, &r)?,
        };
        let item = app.db.item(&r)?;
        let mut v = serde_json::to_value(&st)?;
        v["item"] =
            json!(item.map(|i| json!({ "title": i.display_name(), "local_path": i.local_path })));
        Ok(v)
    })
    .await?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct LangBody {
    language: String,
}

async fn subs_search(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
    Json(b): Json<LangBody>,
) -> ApiResult {
    let lang = b.language.trim().to_string();
    if lang.is_empty() {
        return Err(ApiError::bad("language required"));
    }
    let r = item_ref(sid, rk);
    let res = ctx
        .app
        .subs
        .search(&ctx.app, &r, &lang)
        .await
        .map_err(upstream)?;
    Ok(Json(json!(res)))
}

#[derive(Deserialize)]
struct FetchBody {
    candidate: crate::subs::Candidate,
}

async fn subs_fetch(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
    Json(b): Json<FetchBody>,
) -> ApiResult {
    let r = item_ref(sid, rk);
    let sub = ctx
        .app
        .subs
        .fetch(&ctx.app, &r, &b.candidate)
        .await
        .map_err(upstream)?;
    Ok(Json(json!({ "ok": true, "subtitle": sub })))
}

async fn subs_want(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
    Json(b): Json<LangBody>,
) -> ApiResult {
    let lang = b.language.trim().to_string();
    if lang.is_empty() || lang.len() > 16 {
        return Err(ApiError::bad("invalid language"));
    }
    let r = item_ref(sid, rk);
    ctx.app
        .subs
        .want(&ctx.app, &r, &lang)
        .map_err(|e| ApiError::bad(format!("{e:#}")))?;
    Ok(Json(json!({ "ok": true })))
}

async fn subs_retry(State(ctx): State<Ctx>, Path((sid, rk)): Path<(String, String)>) -> ApiResult {
    let r = item_ref(sid, rk);
    ctx.app.subs.retry(&ctx.app, &r)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ImportBody {
    path: String,
    #[serde(default)]
    language: Option<String>,
}

async fn subs_import(
    State(ctx): State<Ctx>,
    Path((sid, rk)): Path<(String, String)>,
    Json(b): Json<ImportBody>,
) -> ApiResult {
    let r = item_ref(sid, rk);
    let path = std::path::PathBuf::from(b.path.trim().trim_matches('"'));
    let lang = b
        .language
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty());
    let sub = ctx
        .app
        .subs
        .import_file(&ctx.app, &r, &path, lang)
        .await
        .map_err(|e| ApiError::bad(format!("{e:#}")))?;
    Ok(Json(json!({ "ok": true, "subtitle": sub })))
}

async fn subs_delete(State(ctx): State<Ctx>, Path(id): Path<i64>) -> ApiResult {
    ctx.app.subs.delete(&ctx.app, id).await?;
    Ok(Json(json!({ "ok": true })))
}

// ======================= settings + status =======================

/// Secrets never leave the server: the password and API key come back as a placeholder.
fn masked(mut s: Settings) -> Settings {
    for v in [&mut s.opensubtitles_password, &mut s.opensubtitles_api_key] {
        if v.as_deref().is_some_and(|p| !p.is_empty()) {
            *v = Some(PASSWORD_MASK.into());
        }
    }
    s
}

async fn settings_get(State(ctx): State<Ctx>) -> ApiResult<Settings> {
    Ok(Json(masked(ctx.app.settings())))
}

async fn settings_put(State(ctx): State<Ctx>, Json(mut s): Json<Settings>) -> ApiResult<Settings> {
    let old = ctx.app.db.settings().unwrap_or_default();
    if s.opensubtitles_password.as_deref() == Some(PASSWORD_MASK) {
        s.opensubtitles_password = old.opensubtitles_password.clone();
    }
    if s.opensubtitles_api_key.as_deref() == Some(PASSWORD_MASK) {
        s.opensubtitles_api_key = old.opensubtitles_api_key.clone();
    }
    for o in [
        &mut s.opensubtitles_api_key,
        &mut s.opensubtitles_username,
        &mut s.opensubtitles_password,
    ] {
        if o.as_deref().is_some_and(|v| v.trim().is_empty()) {
            *o = None;
        }
    }
    if !(1..=10).contains(&s.max_concurrent_downloads) {
        return Err(ApiError::bad("max_concurrent_downloads must be 1..10"));
    }
    if !(1..=8).contains(&s.download_connections_per_file) {
        return Err(ApiError::bad("download_connections_per_file must be 1..8"));
    }
    if !(0.5..=1.0).contains(&s.watched_threshold) {
        return Err(ApiError::bad(
            "watched_threshold must be between 0.5 and 1.0",
        ));
    }
    if s.web_port < 1024 {
        return Err(ApiError::bad("web_port must be >= 1024"));
    }
    s.sync_interval_secs = s.sync_interval_secs.clamp(30, 86_400);
    s.background_sync_hours = s.background_sync_hours.clamp(1, 24);
    s.media_dir = s.media_dir.trim().to_string();
    if !s.media_dir.is_empty() {
        let p = std::path::Path::new(&s.media_dir);
        if !p.is_absolute() {
            return Err(ApiError::bad("media folder must be an absolute path"));
        }
        if s.media_dir != old.media_dir {
            check_dir_async(s.media_dir.clone())
                .await
                .map_err(|e| ApiError::bad(format!("media folder: {e}")))?;
        }
    }
    s.subtitle_languages = s
        .subtitle_languages
        .into_iter()
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    s.audio_languages = s
        .audio_languages
        .into_iter()
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    if s.start_with_windows != old.start_with_windows {
        ctx.app
            .platform
            .set_autostart(s.start_with_windows)
            .map_err(|e| ApiError::from(e.context("autostart")))?;
    }
    ctx.app.db.save_settings(&s)?;
    ctx.app.platform.settings_changed(&s);
    ctx.app.downloads.kick();
    ctx.app.sync.trigger();
    ctx.app.subs.kick();
    ctx.app.notice("info", "Settings saved");
    Ok(Json(masked(ctx.app.settings())))
}

async fn status(State(ctx): State<Ctx>) -> ApiResult {
    let app = &ctx.app;
    let settings = app.settings();
    let media_dir = settings.media_dir.clone();
    let free = blocking(move || {
        Ok(crate::app::system::free_space(std::path::Path::new(
            &media_dir,
        )))
    })
    .await?;
    let dls = app.db.downloads()?;
    let count = |s: DownloadState| dls.iter().filter(|d| d.state == s).count();
    let servers = app.db.servers()?;
    let online_any = servers
        .iter()
        .any(|s| app.sync.server_online(&s.id) == Some(true));
    let mut sync = json!(app.sync.status(app));
    if let Some(o) = sync.as_object_mut() {
        o.remove("servers"); // reported per server below
    }
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "signed_in": app.db.account_token()?.is_some(),
        "online": online_any,
        "servers": server_views(&ctx, &servers),
        "sync": sync,
        "disk_free_bytes": free,
        "min_free_bytes": settings.min_free_space_mb * 1024 * 1024,
        "media_dir": settings.media_dir,
        "data_dir": app.paths.data_dir,
        "port": ctx.port,
        "configured_port": settings.web_port,
        "downloads": {
            "downloading": count(DownloadState::Downloading),
            "queued": count(DownloadState::Queued),
            "paused": count(DownloadState::Paused),
            "failed": count(DownloadState::Failed),
            "completed": count(DownloadState::Completed),
            "speed_bps": ctx.live.total_speed(),
            "blocked": app.downloads.blocked_reason(app),
        },
        "platform": platform_json(app),
        "player": player_json(&ctx, false),
    })))
}

async fn sync_now(State(ctx): State<Ctx>) -> ApiResult {
    ctx.app.sync.trigger();
    ctx.app.downloads.kick();
    ctx.app.subs.kick();
    Ok(Json(json!({ "ok": true })))
}

async fn open_media_folder(State(ctx): State<Ctx>) -> ApiResult {
    let app = ctx.app.clone();
    blocking(move || adapters::open_media_folder(&app)).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn open_log_folder(State(ctx): State<Ctx>) -> ApiResult {
    let dir = ctx.app.paths.log_dir();
    let app = ctx.app.clone();
    blocking(move || {
        std::fs::create_dir_all(&dir).ok();
        app.platform
            .open_path(&dir)
            .map_err(|e| anyhow::anyhow!("opening log folder: {e:#}"))
    })
    .await?;
    Ok(Json(json!({ "ok": true })))
}

/// First-run helper: keep each owned server's Continue Watching downloaded (next 2 per show).
async fn onboarding_ondeck(State(ctx): State<Ctx>) -> ApiResult {
    let app = &ctx.app;
    let rules = app.db.rules()?;
    let mut created = Vec::new();
    for s in app.db.servers()?.into_iter().filter(|s| s.owned) {
        if rules
            .iter()
            .any(|r| r.server_id == s.id && r.kind == RuleKind::OnDeck)
        {
            continue;
        }
        let id = app.db.save_rule(&ondeck_rule(&s))?;
        created.push(id);
    }
    if created.is_empty() && !app.db.servers()?.iter().any(|s| s.owned) {
        return Err(ApiError::bad(
            "no owned server found (sign in and refresh servers first)",
        ));
    }
    app.sync.trigger();
    Ok(Json(json!({ "ok": true, "created": created })))
}

fn ondeck_rule(s: &ServerInfo) -> Rule {
    Rule {
        id: 0,
        server_id: s.id.clone(),
        kind: RuleKind::OnDeck,
        target_rating_key: None,
        title: format!("Continue Watching ({})", s.name),
        keep_unwatched: 2,
        delete_watched: false,
        delete_after_hours: 24,
        include_specials: false,
        enabled: true,
        created_at: now_ms(),
    }
}

/// What the onboarding rule would download (items not yet local/queued, with sizes).
async fn onboarding_preview(State(ctx): State<Ctx>) -> ApiResult {
    let app = &ctx.app;
    let mut items = Vec::new();
    let mut errors = Vec::new();
    for s in app.db.servers()?.into_iter().filter(|s| s.owned) {
        match preview_items(app, &ondeck_rule(&s)).await {
            Ok(mut v) => {
                for i in &mut v {
                    i["server"] = json!(s.name);
                }
                items.extend(v);
            }
            Err(e) => errors.push(format!("{}: {}", s.name, crate::plex::user_message(&e))),
        }
    }
    Ok(Json(preview_json(items, errors)))
}

/// Items a rule would add to the queue now (not yet downloaded or queued).
async fn preview_items(
    app: &std::sync::Arc<crate::app::App>,
    rule: &Rule,
) -> anyhow::Result<Vec<Value>> {
    let planned = tokio::time::timeout(Duration::from_secs(40), app.sync.preview_rule(app, rule))
        .await
        .map_err(|_| anyhow::anyhow!("timed out"))??;
    let dls = app.db.downloads()?;
    let mut out = Vec::new();
    for p in planned {
        let local = app
            .db
            .item(&p.item_ref)?
            .is_some_and(|i| i.local_path.is_some());
        let queued = dls.iter().any(|d| {
            d.server_id == p.item_ref.server_id
                && d.rating_key == p.item_ref.rating_key
                && d.state != DownloadState::Failed
        });
        if local || queued {
            continue;
        }
        let title = match (p.season_index, p.episode_index) {
            (Some(se), Some(ep)) => format!("{} S{se:02}E{ep:02}", p.title),
            _ => p.title.clone(),
        };
        out.push(json!({ "rating_key": p.item_ref.rating_key, "title": title, "size_bytes": p.size_bytes }));
    }
    Ok(out)
}

fn preview_json(items: Vec<Value>, errors: Vec<String>) -> Value {
    let total: i64 = items.iter().filter_map(|i| i["size_bytes"].as_i64()).sum();
    let unknown = items.iter().filter(|i| i["size_bytes"].is_null()).count();
    json!({ "items": items, "total_bytes": total, "unknown_sizes": unknown, "errors": errors })
}

/// Preview what a (not yet saved) rule would download: POST body like /api/rules.
async fn rules_preview(State(ctx): State<Ctx>, Json(b): Json<RuleInput>) -> ApiResult {
    let mut r = Rule {
        id: 0,
        server_id: String::new(),
        kind: RuleKind::Show,
        target_rating_key: None,
        title: String::new(),
        keep_unwatched: 3,
        delete_watched: false,
        delete_after_hours: 24,
        include_specials: false,
        enabled: true,
        created_at: now_ms(),
    };
    b.apply(&mut r)?;
    let items = preview_items(&ctx.app, &r).await.map_err(upstream)?;
    Ok(Json(preview_json(items, vec![])))
}

/// Check that a folder exists or can be created, and is writable.
pub fn check_dir(path: &str) -> Result<(), String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("enter a folder".into());
    }
    let p = std::path::Path::new(path);
    if !p.is_absolute() {
        return Err("use a full path, e.g. D:\\Media\\Plex Offline".into());
    }
    std::fs::create_dir_all(p).map_err(|e| format!("cannot create the folder: {e}"))?;
    let probe = p.join(format!(".plex-offline-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"ok").map_err(|e| format!("the folder is not writable: {e}"))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

#[derive(Deserialize)]
struct PathBody {
    path: String,
}

/// `check_dir` off the async runtime, with a time limit (sleeping network/USB drives can
/// hang for a long time). Returns the free space on success.
async fn check_dir_async(path: String) -> Result<Option<u64>, String> {
    let work = tokio::task::spawn_blocking(move || {
        check_dir(&path)?;
        Ok(crate::app::system::free_space(std::path::Path::new(
            path.trim(),
        )))
    });
    match tokio::time::timeout(Duration::from_secs(20), work).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => Err(format!("check failed: {e}")),
        Err(_) => Err("the folder did not respond within 20 seconds".into()),
    }
}

async fn check_dir_api(Json(b): Json<PathBody>) -> ApiResult {
    Ok(Json(match check_dir_async(b.path).await {
        Ok(free) => json!({ "ok": true, "free_bytes": free }),
        Err(e) => json!({ "ok": false, "error": e }),
    }))
}

static PICKER_OPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Native folder picker (the browser cannot provide real paths). Blocks until closed.
async fn pick_folder(State(ctx): State<Ctx>) -> ApiResult {
    let initial = ctx.app.settings().media_dir;
    let app = ctx.app.clone();
    let r = tokio::task::spawn_blocking(move || {
        let Ok(_g) = PICKER_OPEN.try_lock() else {
            return Err(anyhow::anyhow!("a folder picker is already open"));
        };
        app.platform
            .pick_folder(Some(&initial), "Choose the media folder")
    })
    .await
    .map_err(|e| ApiError::from(anyhow::anyhow!("picker failed: {e}")))?
    .map_err(|e| ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))?;
    Ok(Json(json!({ "path": r })))
}

/// What this platform supports (the UI hides the rest) and its network state.
fn platform_json(app: &crate::app::App) -> Value {
    let p = &app.platform;
    json!({
        "kind": p.kind(),
        "features": p.features(),
        "network": app.downloads.network(),
        "downloads_blocked": app.downloads.blocked_reason(app),
        "downloads_held": app.downloads.is_held(),
        "power": p.power_status(),
    })
}

/// Open the OS battery-optimization page (Android: the "allow running in the background"
/// prompt, or the app's battery settings when already exempt).
async fn battery_settings(State(ctx): State<Ctx>) -> ApiResult {
    if !ctx.app.platform.features().battery_settings {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not supported on this platform",
        ));
    }
    let app = ctx.app.clone();
    blocking(move || app.platform.open_battery_settings()).await?;
    Ok(Json(json!({ "ok": true })))
}

// ======================= app updates (app/update.rs) =======================

async fn update_get(State(ctx): State<Ctx>) -> ApiResult {
    Ok(Json(json!(ctx.app.updates.status_for(&ctx.app))))
}

/// Ask GitHub for the latest release (waits for the answer).
async fn update_check(State(ctx): State<Ctx>) -> ApiResult {
    // Keep the shared state live if the user leaves Settings during the request.
    let app = ctx.app.clone();
    tokio::spawn(async move { app.updates.check().await })
        .await.map_err(|_| ApiError::bad("Update check interrupted"))?;
    update_get(State(ctx)).await
}

async fn update_check_prerelease(State(ctx): State<Ctx>) -> ApiResult {
    let app = ctx.app.clone();
    tokio::spawn(async move { app.updates.check_prerelease().await })
        .await.map_err(|_| ApiError::bad("Prerelease check interrupted"))?;
    update_get(State(ctx)).await
}

/// Download, verify and install the release found by the last check, in the background; poll
/// `GET /api/update` for progress. Windows restarts into the new version, Android opens the
/// system installer.
async fn update_install(State(ctx): State<Ctx>) -> ApiResult {
    ctx.app.updates.start(&ctx.app, crate::app::update::Action::Install)
        .map_err(|e| ApiError::bad(e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

async fn update_install_regular(State(ctx): State<Ctx>) -> ApiResult {
    ctx.app.updates.start(&ctx.app, crate::app::update::Action::InstallRegular)
        .map_err(|e| ApiError::bad(e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct InstallPrerelease {
    tag: String,
    separate: bool,
}

async fn update_install_prerelease(State(ctx): State<Ctx>, Json(body): Json<InstallPrerelease>) -> ApiResult {
    use crate::app::update::Action;
    let action = if body.separate { Action::InstallRegular } else { Action::Install };
    ctx.app.updates.start_prerelease(&ctx.app, action, &body.tag)
        .map_err(|e| ApiError::bad(e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

async fn update_cancel(State(ctx): State<Ctx>) -> ApiResult {
    ctx.app.updates.cancel();
    Ok(Json(json!({ "ok": true })))
}

async fn platform_info(State(ctx): State<Ctx>) -> ApiResult {
    Ok(Json(platform_json(&ctx.app)))
}

#[derive(Deserialize)]
struct OpenUrlBody {
    url: String,
}

async fn open_video_library(State(ctx): State<Ctx>) -> ApiResult {
    blocking(move || ctx.app.platform.open_video_library()).await?;
    Ok(Json(json!({ "ok": true })))
}

/// Open an https link in the user's browser (apps whose UI runs in an embedded webview).
async fn open_url(State(ctx): State<Ctx>, Json(b): Json<OpenUrlBody>) -> ApiResult {
    if !crate::app::platform::is_openable_url(&b.url) {
        return Err(ApiError::bad("only https links can be opened"));
    }
    let app = ctx.app.clone();
    blocking(move || app.platform.open_url(&b.url)).await?;
    Ok(Json(json!({ "ok": true })))
}

/// Subtitle languages for pickers: [{code, code1, name}], common ones first.
async fn languages_api() -> ApiResult {
    let v: Vec<Value> = crate::subs::languages()
        .into_iter()
        .map(|(code, code1, name)| json!({ "code": code, "code1": code1, "name": name }))
        .collect();
    Ok(Json(json!(v)))
}

/// Replace token values in a log line (`X-Plex-Token=abc`, `token: abc`, ...).
pub fn redact(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while let Some(pos) = lower[i..].find("token") {
        let start = i + pos + "token".len();
        out.push_str(&line[i..start]);
        let rest = &line[start..];
        let sep = rest.len() - rest.trim_start_matches(['=', ':', ' ', '"', '\'']).len();
        if sep == 0 {
            i = start;
            continue;
        }
        out.push_str(&rest[..sep]);
        let val = &rest[sep..];
        let end = val
            .find(|c: char| c == '&' || c == '"' || c == '\'' || c == ',' || c.is_whitespace())
            .unwrap_or(val.len());
        if end > 0 {
            out.push_str("<redacted>");
        }
        i = start + sep + end;
    }
    out.push_str(&line[i..]);
    out
}

/// Last WARN/ERROR lines of the newest log file (redacted).
fn recent_log_problems(dir: &std::path::Path, max: usize) -> Vec<String> {
    let newest = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("plex-offline"))
        })
        .max();
    let Some(file) = newest else { return vec![] };
    let Ok(bytes) = std::fs::read(&file) else {
        return vec![];
    };
    let tail = &bytes[bytes.len().saturating_sub(512 * 1024)..];
    let text = String::from_utf8_lossy(tail);
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains(" WARN ") || l.contains(" ERROR "))
        .collect();
    lines[lines.len().saturating_sub(max)..]
        .iter()
        .map(|l| redact(l))
        .collect()
}

/// Plain-text diagnostics report (no secrets) for bug reports.
pub fn diagnostics_text(app: &std::sync::Arc<crate::app::App>) -> anyhow::Result<String> {
    use std::fmt::Write;
    let mut o = String::new();
    let s = app.settings();
    writeln!(
        o,
        "Plex Offline {} diagnostics ({} {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )?;
    writeln!(o, "Generated: {}", chrono::Utc::now().to_rfc3339())?;
    writeln!(o, "Data dir: {}", app.paths.data_dir.display())?;
    writeln!(o, "Media dir: {}", s.media_dir)?;
    let free = crate::app::system::free_space(std::path::Path::new(&s.media_dir));
    writeln!(
        o,
        "Disk free: {}",
        free.map(|b| format!("{:.1} GB", b as f64 / 1e9))
            .unwrap_or_else(|| "?".into())
    )?;
    writeln!(o, "Plex signed in: {}", app.db.account_token()?.is_some())?;
    let mut sv = serde_json::to_value(&s)?;
    for k in [
        "opensubtitles_api_key",
        "opensubtitles_username",
        "opensubtitles_password",
    ] {
        if let Some(v) = sv.get_mut(k) {
            *v = json!(if v.is_null() { "<not set>" } else { "<set>" });
        }
    }
    writeln!(o, "\nSettings:\n{}", serde_json::to_string_pretty(&sv)?)?;
    let st = app.sync.status(app);
    writeln!(o, "\nServers:")?;
    for srv in app.db.servers()? {
        let h = st.servers.iter().find(|h| h.id == srv.id);
        writeln!(
            o,
            "  {} (owned: {}, connections: {}, online: {:?}, last error: {})",
            srv.name,
            srv.owned,
            srv.connections.len(),
            app.sync.server_online(&srv.id),
            h.and_then(|h| h.last_error.clone())
                .unwrap_or_else(|| "-".into())
        )?;
    }
    let mut sync = serde_json::to_value(&st)?;
    if let Some(m) = sync.as_object_mut() {
        m.remove("servers");
    }
    writeln!(o, "\nSync: {sync}")?;
    let dls = app.db.downloads()?;
    let count = |x: DownloadState| dls.iter().filter(|d| d.state == x).count();
    writeln!(
        o,
        "\nDownloads: {} downloading, {} queued, {} paused, {} failed, {} completed",
        count(DownloadState::Downloading),
        count(DownloadState::Queued),
        count(DownloadState::Paused),
        count(DownloadState::Failed),
        count(DownloadState::Completed)
    )?;
    for d in dls
        .iter()
        .filter(|d| d.error.is_some() && d.state != DownloadState::Completed)
        .take(20)
    {
        let name = app
            .db
            .item(&ItemRef {
                server_id: d.server_id.clone(),
                rating_key: d.rating_key.clone(),
            })?
            .map(|i| i.display_name());
        writeln!(
            o,
            "  [{}] {} (attempts {}): {}",
            d.state.as_str(),
            name.unwrap_or_else(|| d.rating_key.clone()),
            d.attempts,
            redact(d.error.as_deref().unwrap_or(""))
        )?;
    }
    let wants: Vec<(String, String, String, Option<String>)> = app.db.with(|c| {
        let mut q = c.prepare("SELECT rating_key, language, state, last_error FROM subtitle_wants WHERE state != 'done' LIMIT 20")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect()
    })?;
    writeln!(o, "\nSubtitle wants not done: {}", wants.len())?;
    for (rk, l, state, err) in wants {
        writeln!(
            o,
            "  {rk} {l} {state} {}",
            redact(err.as_deref().unwrap_or(""))
        )?;
    }
    if let Some(player) = app.platform.native_player() {
        let error = player.available().err().map(|e| redact(&e.to_string()));
        let status = json!({"backend": player.name(), "available": error.is_none(), "error": error});
        writeln!(o, "\nPlayer: {status}")?;
    } else {
        writeln!(
            o,
            "\nPlayer: {}",
            serde_json::to_string(&app.player.libmpv_status(app))?
        )?;
    }
    if let Some(report) = app.platform.video_diagnostics() {
        #[cfg(feature = "youtube")]
        {
            let connected = crate::youtube::feed::account(&app.db)
                .map(|a| a.is_some().to_string())
                .unwrap_or_else(|_| "unknown".into());
            writeln!(o, "YouTube API connected: {connected}")?;
        }
        writeln!(o, "{report}")?;
    }
    writeln!(o, "\nRecent warnings/errors:")?;
    for l in recent_log_problems(&app.paths.log_dir(), 40) {
        writeln!(o, "  {l}")?;
    }
    Ok(o)
}

async fn diagnostics(State(ctx): State<Ctx>) -> ApiResult {
    let app = ctx.app.clone();
    let text = blocking(move || diagnostics_text(&app)).await?;
    Ok(Json(json!({ "text": text })))
}

// ======================= events (SSE) =======================

async fn events(State(ctx): State<Ctx>) -> impl IntoResponse {
    let mut rx = ctx.app.events.subscribe();
    let shutdown = ctx.app.shutdown.clone();
    let stream = async_stream::stream! {
        yield Ok::<Event, std::convert::Infallible>(Event::default().data(r#"{"type":"hello"}"#));
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                r = rx.recv() => match r {
                    Ok(ev) => {
                        if let Ok(s) = serde_json::to_string(&ev) {
                            yield Ok(Event::default().data(s));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        yield Ok(Event::default().data(r#"{"type":"resync"}"#));
                    }
                    Err(_) => break,
                }
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

#[cfg(test)]
pub fn upstream_for_test(e: anyhow::Error) -> ApiError {
    upstream(e)
}

#[cfg(test)]
pub fn queue_positions_for_test(all: &[Download]) -> HashMap<i64, usize> {
    queue_positions(all)
}
