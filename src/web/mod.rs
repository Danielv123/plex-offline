//! Local web UI + JSON API (axum), bound to 127.0.0.1 only.
//!
//! Security model:
//! - the server only listens on loopback and rejects requests whose `Host` header is not
//!   `127.0.0.1:<port>`/`localhost:<port>` (DNS rebinding);
//! - every request (UI files included) needs the per-launch secret cookie (see [`auth`]):
//!   other local processes (other Android apps, other Windows users) can reach the port but
//!   get only a landing page and 401s. A UI window gets the cookie from a single-use
//!   bootstrap URL minted in-process ([`bootstrap_url`]);
//! - every mutating request needs `X-Requested-With: plex-offline` (plus a matching `Origin`
//!   when present): other web sites cannot set custom headers cross-origin without a CORS
//!   preflight, which we never answer. API requests labelled cross-site by the browser
//!   (`Sec-Fetch-Site`) are rejected.
pub mod adapters;
mod api;
pub mod auth;
pub mod media;
#[cfg(test)]
mod tests;

use crate::app::App;
use crate::model::{now_ms, AppEvent, Millis};
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};

pub use auth::{Auth, DEV_SECRET_ENV, DEV_SECRET_FILE};

/// Header every mutating request must carry (value [`CSRF_VALUE`]).
pub const CSRF_HEADER: &str = "x-requested-with";
pub const CSRF_VALUE: &str = "plex-offline";

/// Shared state for all handlers.
#[derive(Clone)]
pub struct Ctx {
    pub app: Arc<App>,
    /// The port we are actually bound to (used for Host/Origin checks).
    pub port: u16,
    pub live: Arc<Live>,
    /// Per-launch secret and bootstrap codes.
    pub auth: Arc<Auth>,
}

/// Live download speeds derived from progress events (the only state the services do not
/// already expose).
#[derive(Default)]
pub struct Live {
    /// download id -> (speed bytes/s, when)
    pub speeds: Mutex<HashMap<i64, (u64, Millis)>>,
    /// server id -> limits concurrent image fetches through that server's photo transcoder.
    img_limits: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
    /// image cache key -> when fetching it last failed.
    img_failures: Mutex<HashMap<String, Millis>>,
}

/// Don't retry a failed image fetch for this long.
const IMG_FAIL_TTL_MS: i64 = 5 * 60 * 1000;

/// Concurrent upstream image fetches per server.
const IMG_CONCURRENCY: usize = 4;

impl Live {
    /// Current speed of a download (0 if no recent progress event).
    pub fn speed(&self, id: i64) -> u64 {
        match self.speeds.lock().unwrap().get(&id) {
            Some((s, at)) if now_ms() - at < 10_000 => *s,
            _ => 0,
        }
    }
    pub fn total_speed(&self) -> u64 {
        let now = now_ms();
        self.speeds
            .lock()
            .unwrap()
            .values()
            .filter(|(_, at)| now - at < 10_000)
            .map(|(s, _)| s)
            .sum()
    }
    pub fn img_limit(&self, server_id: &str) -> Arc<tokio::sync::Semaphore> {
        self.img_limits
            .lock()
            .unwrap()
            .entry(server_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(IMG_CONCURRENCY)))
            .clone()
    }
    pub fn img_failed(&self, key: &str) {
        let mut m = self.img_failures.lock().unwrap();
        let now = now_ms();
        m.retain(|_, t| now - *t < IMG_FAIL_TTL_MS);
        m.insert(key.to_string(), now);
    }
    pub fn img_recently_failed(&self, key: &str) -> bool {
        self.img_failures
            .lock()
            .unwrap()
            .get(key)
            .is_some_and(|t| now_ms() - t < IMG_FAIL_TTL_MS)
    }
    fn apply(&self, ev: &AppEvent) {
        match ev {
            AppEvent::DownloadProgress { id, speed_bps, .. } => {
                self.speeds
                    .lock()
                    .unwrap()
                    .insert(*id, (*speed_bps, now_ms()));
            }
            AppEvent::DownloadStateChanged { id, .. } => {
                self.speeds.lock().unwrap().remove(id);
            }
            _ => {}
        }
    }
}

static LIVE: std::sync::OnceLock<Arc<Live>> = std::sync::OnceLock::new();

/// Running web servers (normally one per process) by app, for [`bootstrap_url`].
struct Server {
    app: Weak<App>,
    port: u16,
    ui: Option<Arc<Auth>>,
}
static SERVERS: Mutex<Vec<Server>> = Mutex::new(Vec::new());

/// A fresh single-use URL (`http://127.0.0.1:<port>/?k=<code>`, valid for 60 s) that logs a
/// browser/webview into the UI served for `app` by [`serve`]: opening it sets the session
/// cookie and redirects to `/`. Mint one each time a UI window is opened; never store or log
/// it. `None` if [`serve`] has not been called for this app.
pub fn bootstrap_url(app: &Arc<App>) -> Option<String> {
    let mut servers = SERVERS.lock().unwrap();
    servers.retain(|s| s.app.strong_count() > 0);
    servers
        .iter()
        .rev()
        .find(|s| std::ptr::eq(s.app.as_ptr(), Arc::as_ptr(app)))
        .and_then(|s| s.ui.as_ref().map(|a| a.bootstrap_url()))
}

/// Port of the UI or media-only server running for `app`.
pub fn server_port(app: &Arc<App>) -> Option<u16> {
    let mut servers = SERVERS.lock().unwrap();
    servers.retain(|s| s.app.strong_count() > 0);
    servers
        .iter()
        .rev()
        .find(|s| std::ptr::eq(s.app.as_ptr(), Arc::as_ptr(app)))
        .map(|s| s.port)
}

/// Live status of the running web server (for the tray tooltip).
pub fn live() -> Option<Arc<Live>> {
    LIVE.get().cloned()
}

/// Follow the event bus and keep `live` up to date until shutdown.
fn spawn_tracker(app: Arc<App>, live: Arc<Live>) {
    let mut rx = app.events.subscribe();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = app.shutdown.cancelled() => break,
                r = rx.recv() => match r {
                    Ok(ev) => live.apply(&ev),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        }
    });
}

/// JSON error: `{"error": "...", "offline": bool}`.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    pub offline: bool,
    /// Technical detail (shown as a tooltip / "details" in the UI).
    pub detail: Option<String>,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        ApiError {
            status,
            message: message.into(),
            offline: false,
            detail: None,
        }
    }
    pub fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }
    pub fn offline(message: impl Into<String>) -> Self {
        ApiError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: message.into(),
            offline: true,
            detail: None,
        }
    }
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        let d = detail.into();
        if d != self.message {
            self.detail = Some(d);
        }
        self
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::debug!("api error {}: {}", self.status, self.message);
        }
        (
            self.status,
            Json(serde_json::json!({ "error": self.message, "offline": self.offline, "detail": self.detail })),
        )
            .into_response()
    }
}

pub type ApiResult<T = serde_json::Value> = Result<Json<T>, ApiError>;

// ---------- embedded UI ----------

const INDEX_HTML: &str = include_str!("../../assets/ui/index.html");
const APP_JS: &str = include_str!("../../assets/ui/app.js");
const APP_CSS: &str = include_str!("../../assets/ui/app.css");
const ICON_SVG: &str = include_str!("../../assets/ui/icon.svg");

fn static_file(name: &str, body: &'static str, ctype: &'static str) -> Response {
    let headers = [
        (header::CONTENT_TYPE, ctype),
        (header::CACHE_CONTROL, "no-cache"),
    ];
    // Debug builds only: serve the UI from disk (PLEX_OFFLINE_UI_DIR) for quick UI iteration.
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("PLEX_OFFLINE_UI_DIR") {
        if let Ok(bytes) = std::fs::read(std::path::Path::new(&dir).join(name)) {
            return (headers, bytes).into_response();
        }
    }
    let _ = name;
    (headers, body).into_response()
}

/// What a browser without the session cookie gets for `/` (no data, no script).
fn landing(ctx: &Ctx) -> Response {
    let how = if ctx.app.platform.features().tray {
        "Open Plex Offline from its tray icon (or start it again) to get a fresh link."
    } else {
        "Close Plex Offline and open it again."
    };
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Plex Offline</title><style>body{{font:16px/1.5 system-ui,sans-serif;\
         background:#1b1b1b;color:#eee;display:grid;place-items:center;min-height:90vh;\
         margin:0;padding:24px;text-align:center}}h1{{color:#e5a00d;font-size:22px}}\
         p{{max-width:28em;color:#bbb}}</style></head><body><main><h1>Plex Offline</h1>\
         <p>This page needs to be opened from the app.</p><p>{how}</p></main></body></html>"
    );
    let mut r = (
        StatusCode::UNAUTHORIZED,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response();
    r.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
        ),
    );
    r
}

fn unauthorized() -> Response {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "not signed in to this app session: open Plex Offline from the app",
    )
    .into_response()
}

/// `GET /?k=<code>`: the code (if valid) turns into the session cookie; the URL is cleaned.
fn bootstrap(ctx: &Ctx, code: &str, has_cookie: bool) -> Response {
    if ctx.auth.take_code(code) {
        return (
            StatusCode::SEE_OTHER,
            [
                (header::LOCATION, "/".to_string()),
                (header::SET_COOKIE, ctx.auth.set_cookie()),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
        )
            .into_response();
    }
    if has_cookie {
        // A stale link in an already signed-in window: just drop the code from the URL.
        return (StatusCode::SEE_OTHER, [(header::LOCATION, "/")]).into_response();
    }
    landing(ctx)
}

/// `POST /api/instance/show` (no cookie needed): a second launch of the desktop app asks the
/// running instance to open its UI. The instance opens a fresh bootstrap URL in the default
/// browser itself; the caller learns nothing.
async fn instance_show(State(ctx): State<Ctx>) -> Response {
    if !ctx.app.platform.features().tray {
        return ApiError::not_found("no such endpoint").into_response();
    }
    if !ctx.auth.show_allowed() {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let url = ctx.auth.bootstrap_url();
    let app = ctx.app.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = app.platform.open_url(&url) {
            tracing::warn!("cannot open the UI: {e:#}");
        }
    });
    StatusCode::NO_CONTENT.into_response()
}

/// Path of the unauthenticated "open the UI" request.
pub const INSTANCE_SHOW_PATH: &str = "/api/instance/show";

async fn index() -> Response {
    let mut r = static_file("index.html", INDEX_HTML, "text/html; charset=utf-8");
    r.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'",
        ),
    );
    r
}

// ---------- security ----------

fn host_allowed(host: &str, port: u16) -> bool {
    host == format!("127.0.0.1:{port}") || host.eq_ignore_ascii_case(&format!("localhost:{port}"))
}

fn origin_allowed(origin: &str, port: u16) -> bool {
    origin
        .strip_prefix("http://")
        .map(|h| host_allowed(h, port))
        .unwrap_or(false)
}

fn forbidden(msg: &str) -> Response {
    ApiError::new(StatusCode::FORBIDDEN, msg).into_response()
}

async fn guard(State(ctx): State<Ctx>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !host_allowed(host, ctx.port) {
        return forbidden("forbidden host");
    }
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if let Some(o) = origin {
        if !origin_allowed(o, ctx.port) {
            return forbidden("cross-origin request rejected");
        }
    }
    let safe = matches!(*req.method(), Method::GET | Method::HEAD);
    // Media for the player: the per-session token in the path is the credential (players
    // can't send the session cookie); read-only.
    if req.uri().path().starts_with("/media/") {
        let site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok());
        if !safe || site.is_some_and(|s| !matches!(s, "same-origin" | "none")) {
            return forbidden("media request rejected");
        }
        return with_security_headers(next.run(req).await);
    }
    // Browsers label every request with Sec-Fetch-Site. API reads (some of which fetch and
    // cache upstream data, e.g. images) must come from our own page or be typed by the user.
    if req.uri().path().starts_with("/api/") {
        if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            if !matches!(site, "same-origin" | "none") {
                return forbidden("cross-site request rejected");
            }
        }
    }
    if !safe {
        let marker = headers.get(CSRF_HEADER).and_then(|v| v.to_str().ok());
        if marker != Some(CSRF_VALUE) {
            return forbidden("missing X-Requested-With: plex-offline header");
        }
    }
    // Per-launch secret: everything below needs the session cookie, except the bootstrap link
    // and the "show the UI" request of a second launch.
    let has_cookie = ctx.auth.cookie_ok(headers);
    let path = req.uri().path();
    if safe && path == "/" {
        if let Some(code) = req
            .uri()
            .query()
            .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("k=")))
        {
            return with_security_headers(bootstrap(&ctx, code, has_cookie));
        }
    }
    if !has_cookie {
        let open = *req.method() == Method::POST && path == INSTANCE_SHOW_PATH;
        if !open {
            let r = if safe && (path == "/" || path == "/index.html") {
                landing(&ctx)
            } else {
                unauthorized()
            };
            return with_security_headers(r);
        }
    }
    // Let downloads yield bandwidth while the user browses (cheap; not for the event stream).
    if is_browsing_request(&req) {
        ctx.app.downloads.ui_activity();
    }
    with_security_headers(next.run(req).await)
}

fn with_security_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

/// Header the UI sets on refreshes it makes by itself (polling, live events): those must not
/// count as the user browsing.
pub const BACKGROUND_HEADER: &str = "x-plex-offline-background";

/// Requests that mean the user is actively browsing Plex (downloads then yield bandwidth
/// briefly): server browsing, artwork and starting playback. Status polling, the queue,
/// settings, the event stream and UI-initiated background refreshes do not count.
pub fn is_browsing_request(req: &Request) -> bool {
    if req.headers().contains_key(BACKGROUND_HEADER) {
        return false;
    }
    let path = req.uri().path();
    path.starts_with("/api/servers/")
        || path == "/api/img"
        || path.starts_with("/api/poster/")
        || path.starts_with("/api/local-thumb/")
        || path == "/api/play"
}

/// Build the full router (UI + API + security middleware).
pub fn router(ctx: Ctx) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route(
            "/app.js",
            get(|| async { static_file("app.js", APP_JS, "text/javascript; charset=utf-8") }),
        )
        .route(
            "/app.css",
            get(|| async { static_file("app.css", APP_CSS, "text/css; charset=utf-8") }),
        )
        .route(
            "/icon.svg",
            get(|| async { static_file("icon.svg", ICON_SVG, "image/svg+xml") }),
        )
        .route(
            "/favicon.ico",
            get(|| async { static_file("icon.svg", ICON_SVG, "image/svg+xml") }),
        )
        .route(INSTANCE_SHOW_PATH, axum::routing::post(instance_show))
        .route("/media/{token}/{name}", get(media::media))
        .merge(api::routes())
        .fallback(|| async { ApiError::not_found("no such endpoint") })
        .layer(axum::middleware::from_fn_with_state(ctx.clone(), guard))
        .with_state(ctx)
}

/// Bind 127.0.0.1:<settings.web_port> (or the next free port), serve until shutdown.
/// Returns the bound address.
pub async fn serve(app: Arc<App>) -> anyhow::Result<SocketAddr> {
    let dir = app.paths.cache_dir().join("img");
    tokio::task::spawn_blocking(move || api::prune_image_cache(&dir, api::IMG_CACHE_MAX_BYTES));
    let port = app.settings().web_port;
    serve_with(app, port, true).await
}

/// Native shells only need the per-session range endpoint for partial files.
/// Pick an ephemeral loopback port and leave the UI and control API unmounted.
pub async fn serve_media(app: Arc<App>) -> anyhow::Result<SocketAddr> {
    serve_with(app, 0, false).await
}

async fn serve_with(
    app: Arc<App>,
    base: u16,
    with_ui: bool,
) -> anyhow::Result<SocketAddr> {
    let mut listener = None;
    for i in 0..20u16 {
        let Some(port) = base.checked_add(i) else {
            break;
        };
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => {
                listener = Some(l);
                break;
            }
            Err(e) => tracing::info!("port {port} unavailable: {e}"),
        }
    }
    let listener = match listener {
        Some(l) => l,
        None => tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?,
    };
    let addr = listener.local_addr()?;
    let live = Arc::new(Live::default());
    if with_ui {
        let _ = LIVE.set(live.clone());
        spawn_tracker(app.clone(), live.clone());
    }
    let auth = Arc::new(Auth::new(addr.port(), &app.paths.data_dir));
    SERVERS
        .lock()
        .unwrap()
        .push(Server {
            app: Arc::downgrade(&app),
            port: addr.port(),
            ui: with_ui.then(|| auth.clone()),
        });
    let ctx = Ctx {
        app: app.clone(),
        port: addr.port(),
        live,
        auth,
    };
    let router = if with_ui {
        router(ctx)
    } else {
        Router::new()
            .route("/media/{token}/{name}", get(media::media))
            .route_layer(axum::middleware::from_fn_with_state(ctx.clone(), guard))
            .with_state(ctx)
    };
    let shutdown = app.shutdown.clone();
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
        {
            tracing::error!("web server failed: {e}");
        }
    });
    tracing::info!(with_ui, "loopback server on http://{addr}/");
    Ok(addr)
}
