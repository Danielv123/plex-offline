//! Google device authorization for TV. API access never authenticates the
//! embedded player and is never sent to the media resolver.
use super::{Service, history};
use crate::storage::Drive;
use anyhow::{Context, Result, bail, ensure};
use plex_offline_core::{
    db::Db,
    model::AppEvent,
    youtube::{
        Api, drive, feed,
        innertube::{self, Shelf},
        playlist,
    },
};
use reqwest::{Client, Response, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, io::Read, sync::Arc, time::Duration};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep},
};
#[cfg(test)]
mod tests;

const ACCOUNT: &str = "yt.account";
const READ: &str = "https://www.googleapis.com/auth/youtube.readonly";
const WRITE: &str = "https://www.googleapis.com/auth/youtube";
pub const CONFIG_FILE: &str = "Plex Offline YouTube.json";
pub use plex_offline_core::youtube::playlist::{NAME, STATUS};

#[derive(Clone, Deserialize, Serialize)]
struct ClientInfo {
    client_id: String,
    client_secret: String,
}

#[derive(Deserialize)]
struct Config {
    installed: ClientInfo,
}

#[derive(Deserialize, Serialize)]
pub struct Account {
    client: ClientInfo,
    refresh: String,
    pub channel: String,
    pub name: String,
    pub write: bool,
    #[serde(default)]
    pub drive: bool,
}

pub fn account(db: &Db) -> Result<Option<Account>> {
    db.kv_get(ACCOUNT)?
        .map(|text| {
            serde_json::from_str(&text)
                .map_err(|_| anyhow::anyhow!("Reconnect your YouTube account"))
        })
        .transpose()
}

fn config(drives: &[Drive]) -> Result<ClientInfo> {
    for drive in drives {
        let path = drive.root.join(CONFIG_FILE);
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        ensure!(
            meta.is_file() && meta.len() <= 16384 && path.canonicalize()? == path,
            "Invalid YouTube client file"
        );
        let parsed: Config = serde_json::from_reader(fs::File::open(path)?.take(16384))
            .map_err(|_| anyhow::anyhow!("Use a Google TV OAuth client file"))?;
        let c = parsed.installed;
        ensure!(
            c.client_id.ends_with(".apps.googleusercontent.com")
                && c.client_id.len() < 256
                && (1..=256).contains(&c.client_secret.len()),
            "Invalid Google TV client"
        );
        return Ok(c);
    }
    bail!("Add {CONFIG_FILE} to the top level of a USB drive")
}

#[derive(Deserialize)]
pub struct Pair {
    pub verification_url: String,
    pub user_code: String,
    device_code: String,
    interval: u64,
    expires_in: u64,
}

pub struct Challenge {
    pub pair: Pair,
    client: ClientInfo,
    write: bool,
    drive: bool,
}

struct Access {
    channel: String,
    write: bool,
    drive: bool,
    token: String,
    expires: Instant,
}

pub struct Google {
    db: Db,
    http: Client,
    api: String,
    oauth: String,
    access: Mutex<Option<Access>>,
    writes: Mutex<()>,
    syncing: Mutex<()>,
    shared: Api,
    refreshing: Mutex<()>,
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Incomplete response from YouTube")
}

async fn body(mut response: Response) -> Result<Value> {
    let mut buf = vec![];
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("Connection interrupted"))?
    {
        ensure!(
            buf.len() + chunk.len() <= 2 * 1024 * 1024,
            "YouTube response too large"
        );
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|_| anyhow::anyhow!("Unreadable response from Google"))
}

fn google_verification(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.port().is_none()
            && matches!(
                u.host_str(),
                Some(
                    "www.google.com"
                        | "google.com"
                        | "accounts.google.com"
                        | "www.youtube.com"
                        | "youtube.com"
                )
            )
    })
}

impl Google {
    pub fn new(db: Db) -> Result<Self> {
        if let Some(a) = account(&db)? {
            feed::connect(&db, &a.channel, &a.name)?;
        }
        Ok(Self {
            db,
            http: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(18))
                .build()?,
            api: "https://youtube.googleapis.com/youtube/v3".into(),
            oauth: "https://oauth2.googleapis.com".into(),
            access: Mutex::new(None),
            writes: Mutex::new(()),
            syncing: Mutex::new(()),
            shared: Api::new()?,
            refreshing: Mutex::new(()),
        })
    }

    async fn form(&self, path: &str, fields: &[(&str, &str)]) -> Result<Value> {
        let r = self
            .http
            .post(format!("{}/{path}", self.oauth))
            .form(fields)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Cannot reach Google"))?;
        body(r).await
    }

    pub async fn begin(&self, drives: &[Drive], write: bool, drive: bool) -> Result<Challenge> {
        let client = match account(&self.db)? {
            Some(a) => a.client,
            None => config(drives)?,
        };
        let mut scope = if write { WRITE } else { READ }.to_owned();
        if drive {
            scope.push(' ');
            scope.push_str(drive::SCOPE);
        }
        let reply = self
            .form(
                "device/code",
                &[("client_id", &client.client_id), ("scope", &scope)],
            )
            .await?;
        let pair: Pair = serde_json::from_value(reply).map_err(|_| {
            anyhow::anyhow!(
                "Google refused the TV client. Check your project and consent settings."
            )
        })?;
        ensure!(
            google_verification(&pair.verification_url)
                && (3..=32).contains(&pair.user_code.len())
                && pair
                    .user_code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && (1..=3600).contains(&pair.expires_in),
            "Invalid Google verification response"
        );
        Ok(Challenge {
            pair,
            client,
            write,
            drive,
        })
    }

    pub async fn finish(&self, challenge: Challenge) -> Result<Account> {
        let Challenge {
            client,
            pair,
            write,
            drive,
        } = challenge;
        let expiry = Instant::now() + Duration::from_secs(pair.expires_in);
        let mut interval = pair.interval.max(1);
        let data = loop {
            ensure!(
                expiry.saturating_duration_since(Instant::now()) > Duration::from_secs(interval),
                "Google sign-in expired"
            );
            sleep(Duration::from_secs(interval)).await;
            let reply = self
                .form(
                    "token",
                    &[
                        ("client_id", &client.client_id),
                        ("client_secret", &client.client_secret),
                        ("device_code", &pair.device_code),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ],
                )
                .await?;
            match reply["error"].as_str() {
                Some("authorization_pending") => continue,
                Some("slow_down") => {
                    interval = interval.saturating_add(5);
                    continue;
                }
                Some("access_denied") => bail!("Google sign-in cancelled"),
                Some("expired_token") => bail!("Google sign-in expired"),
                Some(_) => bail!("Google did not complete sign-in"),
                None => break reply,
            }
        };
        if let Some(scope) = data["scope"].as_str() {
            ensure!(
                scope
                    .split_whitespace()
                    .any(|s| s == WRITE || (!write && s == READ)),
                "YouTube permission was not granted"
            );
            ensure!(
                !drive || scope.split_whitespace().any(|s| s == drive::SCOPE),
                "Drive app data permission was not granted"
            );
        }
        let token = field(&data, "access_token")?;
        let mine = self
            .get_with(
                token,
                "channels",
                &[("part", "snippet"), ("mine", "true"), ("maxResults", "1")],
            )
            .await?;
        let channel = field(&mine["items"][0], "id")?.to_owned();
        let name = field(&mine["items"][0]["snippet"], "title")?.to_owned();
        if let Some(previous) = account(&self.db)? {
            ensure!(
                channel == previous.channel,
                "Select the same channel or disconnect first"
            );
        }
        let refresh = field(&data, "refresh_token")
            .context("Reconnect Google to enable offline access")?
            .to_owned();
        Ok(Account {
            client,
            refresh,
            name,
            channel,
            write,
            drive,
        })
    }

    /// Only accept a completed sign-in while its own page is still visible.
    pub fn accept(&self, a: Account) -> Result<()> {
        if let Some(current) = account(&self.db)? {
            ensure!(
                current.channel == a.channel,
                "Select the same channel or disconnect first"
            );
        }
        if let Some(sync) = self.db.kv_get(history::SYNC)? {
            ensure!(
                a.write && sync == a.channel,
                "Reconnect the same channel with playlist access"
            );
        }
        ensure!(
            a.drive || !drive::enabled(&self.db, &a.channel)?,
            "Reconnect with device sync access"
        );
        ensure!(
            a.write || !innertube::reporting(&self.db, &a.channel)?,
            "Reconnect with YouTube management access"
        );
        feed::connect(&self.db, &a.channel, &a.name)?;
        self.db.kv_set(ACCOUNT, &serde_json::to_string(&a)?)?;
        if let Ok(mut cache) = self.access.try_lock() {
            *cache = None;
        }
        Ok(())
    }

    async fn grant(&self) -> Result<(String, String)> {
        let mut cache = self.access.lock().await;
        let a = account(&self.db)?.context("Connect YouTube first")?;
        if let Some(c) = &*cache
            && c.channel == a.channel
            && c.write == a.write
            && c.drive == a.drive
            && Instant::now() < c.expires
        {
            return Ok((c.channel.clone(), c.token.clone()));
        }
        let data = self
            .form(
                "token",
                &[
                    ("client_id", &a.client.client_id),
                    ("client_secret", &a.client.client_secret),
                    ("refresh_token", &a.refresh),
                    ("grant_type", "refresh_token"),
                ],
            )
            .await?;
        let token = field(&data, "access_token")
            .context("Reconnect your YouTube account")?
            .to_owned();
        let secs = data["expires_in"]
            .as_u64()
            .unwrap_or(3600)
            .min(86400)
            .saturating_sub(90);
        ensure!(
            account(&self.db)?.is_some_and(|current| current.refresh == a.refresh
                && current.channel == a.channel
                && current.write == a.write
                && current.drive == a.drive),
            "YouTube account changed"
        );
        *cache = Some(Access {
            token: token.clone(),
            channel: a.channel.clone(),
            write: a.write,
            drive: a.drive,
            expires: Instant::now() + Duration::from_secs(secs),
        });
        Ok((a.channel, token))
    }

    async fn token(&self) -> Result<String> {
        Ok(self.grant().await?.1)
    }

    async fn response(&self, r: reqwest::Result<Response>) -> Result<Value> {
        let r = r.map_err(|_| anyhow::anyhow!("YouTube connection failed"))?;
        match r.status().as_u16() {
            200..=299 => body(r).await,
            401 => {
                *self.access.lock().await = None;
                bail!("Reconnect your YouTube account")
            }
            403 => bail!("Check YouTube API permissions and quota"),
            429 => bail!("YouTube is busy. Try again later."),
            _ => bail!("YouTube request failed"),
        }
    }

    async fn get_with(&self, token: &str, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        let request = self
            .http
            .get(format!("{}/{path}", self.api))
            .bearer_auth(token)
            .query(params);
        self.response(request.send().await).await
    }

    pub async fn get(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        self.get_with(&self.token().await?, path, params).await
    }

    async fn insert(&self, path: &str, part: &str, data: Value) -> Result<Value> {
        let request = self
            .http
            .post(format!("{}/{path}", self.api))
            .query(&[("part", part)])
            .bearer_auth(self.token().await?)
            .json(&data);
        self.response(request.send().await).await
    }

    pub async fn disconnect(&self) -> Result<bool> {
        let _guard = self.writes.lock().await;
        let old = account(&self.db).ok().flatten();
        playlist::disable(&self.db)?;
        drive::disable(&self.db, true)?;
        feed::disconnect(&self.db)?;
        self.db.kv_delete("yt.tv.feed.status")?;
        self.db.kv_delete(ACCOUNT)?;
        *self.access.lock().await = None;
        let Some(a) = old else { return Ok(false) };
        Ok(self
            .http
            .post(format!("{}/revoke", self.oauth))
            .form(&[("token", a.refresh)])
            .send()
            .await
            .is_ok_and(|r| r.status().is_success()))
    }

    pub async fn disable(&self) -> Result<()> {
        let _guard = self.writes.lock().await;
        playlist::disable(&self.db)
    }

    pub async fn clear_history(&self) -> Result<()> {
        let _guard = self.writes.lock().await;
        history::clear(&self.db)?;
        self.db.kv_delete(STATUS)
    }

    pub async fn refresh(&self, force: bool, changed: impl Fn()) -> Result<feed::Refresh> {
        let _guard = self
            .refreshing
            .try_lock()
            .map_err(|_| anyhow::anyhow!("Already refreshing videos"))?;
        let connected = account(&self.db)?.is_some();
        let grant = if connected {
            self.grant().await.ok()
        } else {
            None
        };
        let mut report = self
            .shared
            .refresh_library(
                &self.db,
                grant
                    .as_ref()
                    .map(|(owner, token)| (owner.as_str(), token.as_str())),
                force,
                changed,
            )
            .await?;
        report.account_error |= connected && grant.is_none();
        Ok(report)
    }

    pub fn inner(&self) -> &innertube::InnerTube {
        &self.shared.inner
    }

    pub async fn refresh_shelf(&self, shelf: Shelf, force: bool) -> Result<bool> {
        let (owner, token) = self.grant().await?;
        self.inner()
            .refresh_shelf(&self.db, &owner, &token, shelf, force)
            .await
    }

    pub async fn set_history(&self, on: bool) -> Result<()> {
        let _guard = self.writes.lock().await;
        let a = account(&self.db)?.context("Connect YouTube")?;
        innertube::set_history(&self.db, &a.channel, on)
    }

    pub async fn set_reporting(&self, on: bool) -> Result<()> {
        let _guard = self.writes.lock().await;
        if !on {
            return innertube::disable_reporting(&self.db);
        }
        let a = account(&self.db)?.context("Connect YouTube")?;
        ensure!(a.write, "Allow YouTube management first");
        innertube::enable_reporting(&self.db, &a.channel)
    }

    pub async fn sync_history(&self, force: bool) -> Result<innertube::ReportStatus> {
        // A slow player response must not prevent someone from turning off
        // sharing. The shared client rechecks consent before each send.
        let a = account(&self.db)?.context("Connect YouTube")?;
        ensure!(
            innertube::history_enabled(&self.db, &a.channel)?,
            "YouTube history is off"
        );
        if !innertube::reporting(&self.db, &a.channel)? {
            self.refresh_shelf(Shelf::History, force).await?;
            return innertube::report_status(&self.db);
        }
        ensure!(a.write, "Reconnect with YouTube management access");
        let (owner, token) = self.grant().await?;
        ensure!(a.channel == owner, "YouTube account changed");
        self.inner()
            .sync_progress(&self.db, &owner, &token, force)
            .await
    }

    pub async fn set_device_sync(&self, on: bool) -> Result<()> {
        let _guard = self.writes.lock().await;
        if on {
            let a = account(&self.db)?.context("Connect YouTube")?;
            ensure!(a.drive, "Allow Drive app data first");
            drive::enable(&self.db, &a.channel)
        } else {
            drive::disable(&self.db, false)
        }
    }

    pub async fn devices(&self) -> Result<usize> {
        let _guard = self.writes.lock().await;
        let Some(channel) = self.db.kv_get(drive::ENABLED)? else {
            return Ok(0);
        };
        let a = account(&self.db)?.context("Reconnect Google")?;
        ensure!(
            channel == a.channel && a.drive,
            "Reconnect with device sync access"
        );
        let result = tokio::time::timeout(Duration::from_secs(45), async {
            drive::sync(&self.db, &self.shared, &channel, &self.token().await?).await
        })
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Sync timed out")));
        if let Err(e) = &result {
            self.db.kv_set(drive::STATUS, &super::safe_error(e))?;
        }
        result
    }

    fn watched(&self) -> playlist::Watched<'_, Self> {
        playlist::Watched::new(&self.db, &self.writes, self)
    }

    pub async fn enable(&self) -> Result<()> {
        let _guard = self.writes.lock().await;
        let account = account(&self.db)?.context("Connect YouTube first")?;
        ensure!(account.write, "Grant playlist permission first");
        self.watched().enable(&account.channel).await
    }

    pub async fn sync(&self) -> Result<()> {
        let _sync = self.syncing.lock().await;
        let Some(channel) = self.db.kv_get(history::SYNC)? else {
            return Ok(());
        };
        let a = account(&self.db)?.context("Reconnect YouTube")?;
        ensure!(
            a.channel == channel && a.write,
            "Check your YouTube account"
        );
        self.watched().sync(&channel).await
    }
}

impl playlist::Transport for Google {
    async fn list(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        self.get(path, params).await
    }

    async fn add(&self, path: &str, part: &str, body: Value) -> Result<Value> {
        self.insert(path, part, body).await
    }
}

pub async fn worker(service: Arc<Service>) {
    let app = &service.app;
    let mut events = app.events.subscribe();
    let mut next = Instant::now();
    let mut next_devices = next;
    let mut next_progress = next;
    loop {
        let net = app.downloads.network();
        if Instant::now() >= next_progress && (!net.known || net.connected) && !service.streaming()
        {
            let pending = innertube::report_status(&app.db)
                .ok()
                .is_some_and(|r| r.queued + r.unconfirmed > 0);
            let mut delay = 60;
            if pending {
                let result = tokio::select! {
                    _=app.shutdown.cancelled()=>return,
                    result=tokio::time::timeout(Duration::from_secs(60),service.google.sync_history(false))=>result
                };
                if !matches!(result,Ok(Ok(r)) if r.problem.is_empty()) {
                    delay = 300;
                }
                service
                    .queue_changed
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            next_progress = Instant::now() + Duration::from_secs(delay);
        }
        if Instant::now() >= next_devices && (!net.known || net.connected) {
            let result = tokio::select! {
                _=app.shutdown.cancelled()=>return,
                result=service.google.devices()=>result,
            };
            if result.as_ref().is_ok_and(|n| *n > 0) {
                service
                    .queue_changed
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            next_devices =
                Instant::now() + Duration::from_secs(if result.is_err() { 300 } else { 90 });
        }
        if Instant::now() >= next && (!net.known || net.connected) {
            let result = tokio::select! {
                _=app.shutdown.cancelled()=>return,
                result=service.google.sync()=>result,
            };
            let retry = if result.is_err() { 300 } else { 30 };
            next = Instant::now() + Duration::from_secs(retry);
        }
        tokio::select! {
            _=app.shutdown.cancelled()=>break,
            _=service.sync_now.notified()=>{
                next_devices=Instant::now();
                next_progress=next_devices;
            },
            _=sleep(Duration::from_secs(5))=>{},
            ev=events.recv()=>if let Ok(AppEvent::NetworkChanged{connected:true,..})=ev {
                next=Instant::now();
                next_devices=next;
                next_progress=next;
                service.request_feed();
            }
        }
    }
}
