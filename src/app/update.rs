//! App updates from the project's GitHub releases, which CI publishes for every push to master
//! (`.github/workflows/build.yml`: tag `v<major>.<minor>.<run number>`, assets
//! `plex-offline.exe`, `plex-offline-windows-x64.zip`, `plex-offline-<abi>.apk`, `SHA256SUMS`).
//!
//! The user starts everything from Settings → App updates:
//! - `check`: `GET /releases/latest`, newer than `CARGO_PKG_VERSION`? Which asset is ours?
//! - `install`: download that asset into `cache/updates/`, verify its SHA-256 against the
//!   release's `SHA256SUMS`, then
//!   - Windows: swap `plex-offline.exe` (rename the running exe to `.old`, move the new one in)
//!     and restart (`--wait-pid <pid> --updated`: the new process waits for this one to finish
//!     its graceful shutdown, then opens the UI); `.old` is deleted on the next start.
//!   - Android: hand the APK to the system installer (`Platform::install_package`); Android
//!     checks it is signed with the same key and asks the user.
//!
//! Debug builds may point the check at a test server with `PLEX_OFFLINE_UPDATE_URL` (the
//! `releases/latest` JSON URL); release builds always use GitHub.
use super::App;
use anyhow::{anyhow, bail, Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const REPO: &str = "Danielv123/plex-offline";
const LATEST_URL: &str = "https://api.github.com/repos/Danielv123/plex-offline/releases/latest";
const SUMS_ASSET: &str = "SHA256SUMS";
const USER_AGENT: &str = concat!("plex-offline/", env!("CARGO_PKG_VERSION"));

/// The release asset this build updates itself from, if it can.
pub fn asset_name() -> Option<&'static str> {
    if cfg!(windows) {
        Some("plex-offline.exe")
    } else if cfg!(all(target_os = "android", target_arch = "aarch64")) {
        Some("plex-offline-arm64-v8a.apk")
    } else if cfg!(all(target_os = "android", target_arch = "x86_64")) {
        Some("plex-offline-x86_64.apk")
    } else {
        None
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    Downloading,
    /// Windows: the new exe is in place and the app is restarting.
    Restarting,
    /// Android: the system installer was opened.
    InstallerOpened,
    Failed,
}

/// A published release, as shown in the UI.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ReleaseInfo {
    pub version: String,
    pub name: String,
    pub url: String,
    pub published_at: Option<String>,
    pub notes: String,
    /// Our asset in it (None: this release has nothing for this platform).
    pub asset: Option<String>,
    pub size: Option<u64>,
}

/// `GET /api/update`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UpdateStatus {
    pub current: String,
    /// This build/platform can update itself.
    pub supported: bool,
    pub state: UpdateState,
    /// Unix seconds of the last successful check.
    pub checked_at: Option<i64>,
    pub latest: Option<ReleaseInfo>,
    /// `latest` is newer than this build and has an asset for it.
    pub available: bool,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub error: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    name: Option<String>,
    html_url: String,
    published_at: Option<String>,
    body: Option<String>,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize, Clone)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
}

pub struct Updater {
    status: Mutex<UpdateStatus>,
    /// The release found by the last check (with download URLs).
    release: Mutex<Option<Release>>,
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

impl Updater {
    pub fn new() -> Updater {
        Updater {
            status: Mutex::new(UpdateStatus {
                current: env!("CARGO_PKG_VERSION").into(),
                ..Default::default()
            }),
            release: Mutex::new(None),
        }
    }

    pub fn status(&self, app: &App) -> UpdateStatus {
        let mut s = self.status.lock().unwrap().clone();
        s.supported = supported(app);
        s
    }

    fn set(&self, f: impl FnOnce(&mut UpdateStatus)) {
        f(&mut self.status.lock().unwrap());
    }

    /// Ask GitHub for the latest release.
    pub async fn check(&self, app: &App) -> Result<UpdateStatus> {
        {
            let mut s = self.status.lock().unwrap();
            if matches!(
                s.state,
                UpdateState::Checking | UpdateState::Downloading | UpdateState::Restarting
            ) {
                drop(s);
                return Ok(self.status(app));
            }
            s.state = UpdateState::Checking;
            s.error = None;
        }
        let r = fetch_latest().await;
        match r {
            Ok(rel) => {
                let info = release_info(&rel, asset_name());
                let available = info.asset.is_some() && is_newer(&info.version, env!("CARGO_PKG_VERSION"));
                tracing::info!(
                    "update check: latest {} ({}), current {}",
                    info.version,
                    if available { "newer" } else { "not newer" },
                    env!("CARGO_PKG_VERSION")
                );
                *self.release.lock().unwrap() = Some(rel);
                self.set(|s| {
                    s.state = UpdateState::Idle;
                    s.checked_at = Some(chrono::Utc::now().timestamp());
                    s.latest = Some(info);
                    s.available = available;
                });
            }
            Err(e) => {
                tracing::warn!("update check failed: {e:#}");
                self.set(|s| {
                    s.state = UpdateState::Failed;
                    s.error = Some(format!("Could not check for updates: {e:#}"));
                });
            }
        }
        Ok(self.status(app))
    }

    /// Download, verify and install the release found by the last `check`. Runs until the
    /// installer was handed the file (Android) or the restart was started (Windows).
    pub async fn install(&self, app: &Arc<App>) -> Result<()> {
        if !supported(app) {
            bail!("this version of the app cannot update itself");
        }
        {
            // Claim the updater atomically (a double tap must not start two downloads).
            let mut s = self.status.lock().unwrap();
            if matches!(
                s.state,
                UpdateState::Checking | UpdateState::Downloading | UpdateState::Restarting
            ) {
                bail!("an update is already in progress");
            }
            s.state = UpdateState::Downloading;
            s.error = None;
        }
        let r = self.install_inner(app).await;
        if let Err(e) = &r {
            tracing::warn!("update failed: {e:#}");
            self.set(|s| {
                s.state = UpdateState::Failed;
                s.error = Some(format!("{e:#}"));
            });
        }
        r
    }

    async fn install_inner(&self, app: &Arc<App>) -> Result<()> {
        let name = asset_name().ok_or_else(|| anyhow!("no update package for this platform"))?;
        let (asset, sums, version) = {
            let rel = self.release.lock().unwrap();
            let rel = rel.as_ref().ok_or_else(|| anyhow!("check for updates first"))?;
            let find = |n: &str| rel.assets.iter().find(|a| a.name == n).cloned();
            (
                find(name).ok_or_else(|| anyhow!("the latest release has no {name}"))?,
                find(SUMS_ASSET).ok_or_else(|| anyhow!("the latest release has no {SUMS_ASSET}"))?,
                version_of_tag(&rel.tag_name),
            )
        };
        self.set(|s| {
            s.state = UpdateState::Downloading;
            s.error = None;
            s.bytes_done = 0;
            s.bytes_total = asset.size;
        });
        let client = client()?;
        let sums_text = client
            .get(&sums.browser_download_url)
            .send()
            .await
            .context("downloading the checksums")?
            .error_for_status()?
            .text()
            .await?;
        let want = sha256_for(&sums_text, name)
            .ok_or_else(|| anyhow!("{SUMS_ASSET} has no entry for {name}"))?;

        let dir = app.paths.cache_dir().join("updates");
        // Only the newest download is kept.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let file = dir.join(format!("{}-{name}", version));
        download_verified(&client, &asset.browser_download_url, &file, &want, |done, total| {
            self.set(|s| {
                s.bytes_done = done;
                if total.is_some() {
                    s.bytes_total = total;
                }
            })
        })
        .await?;
        tracing::info!("update {version}: downloaded and verified {}", file.display());
        install_file(app, &file).await?;
        self.set(|s| {
            s.state = if cfg!(windows) {
                UpdateState::Restarting
            } else {
                UpdateState::InstallerOpened
            }
        });
        Ok(())
    }
}

fn supported(app: &App) -> bool {
    asset_name().is_some() && app.platform.features().self_update
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()?)
}

fn latest_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(u) = std::env::var("PLEX_OFFLINE_UPDATE_URL") {
        return u;
    }
    LATEST_URL.to_string()
}

async fn fetch_latest() -> Result<Release> {
    let resp = client()?
        .get(latest_url())
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("contacting GitHub")?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("no release has been published yet");
    }
    Ok(resp.error_for_status()?.json().await?)
}

fn release_info(rel: &Release, asset: Option<&str>) -> ReleaseInfo {
    let a = asset.and_then(|n| rel.assets.iter().find(|a| a.name == n));
    ReleaseInfo {
        version: version_of_tag(&rel.tag_name),
        name: rel.name.clone().unwrap_or_else(|| rel.tag_name.clone()),
        url: rel.html_url.clone(),
        published_at: rel.published_at.clone(),
        notes: rel.body.clone().unwrap_or_default(),
        asset: a.map(|a| a.name.clone()),
        size: a.and_then(|a| a.size),
    }
}

/// "v0.1.42" → "0.1.42".
fn version_of_tag(tag: &str) -> String {
    tag.trim().trim_start_matches(['v', 'V']).to_string()
}

fn parse_version(v: &str) -> Option<Vec<u64>> {
    let core = v.split(['-', '+']).next()?;
    core.split('.').map(|p| p.parse().ok()).collect()
}

/// `candidate` is a strictly newer version than `current` (numeric, dot-separated).
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => {
            let n = a.len().max(b.len());
            let at = |v: &Vec<u64>, i: usize| v.get(i).copied().unwrap_or(0);
            (0..n).map(|i| (at(&a, i), at(&b, i))).find(|(x, y)| x != y).is_some_and(|(x, y)| x > y)
        }
        _ => false,
    }
}

/// The lower-case hex SHA-256 for `name` in a `sha256sum` style file ("<hex>  <name>" or
/// "<hex> *<name>").
fn sha256_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.trim().split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

/// Download `url` to `dest` (via `dest.part`), failing unless its SHA-256 is `want`.
async fn download_verified(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    want: &str,
    progress: impl Fn(u64, Option<u64>),
) -> Result<()> {
    let resp = client
        .get(url)
        .send()
        .await
        .context("downloading the update")?
        .error_for_status()?;
    let total = resp.content_length();
    progress(0, total);
    let part = dest.with_extension("part");
    let mut f = std::fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("downloading the update")?;
        f.write_all(&chunk)
            .with_context(|| format!("writing {}", part.display()))?;
        hasher.update(&chunk);
        done += chunk.len() as u64;
        progress(done, total);
    }
    f.sync_all()?;
    drop(f);
    let got = format!("{:x}", hasher.finalize());
    if got != want {
        let _ = std::fs::remove_file(&part);
        bail!("the downloaded file is damaged (checksum mismatch); try again");
    }
    std::fs::rename(&part, dest)?;
    Ok(())
}

#[cfg(windows)]
async fn install_file(app: &Arc<App>, file: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("locating the running exe")?;
    let file = file.to_path_buf();
    let exe2 = exe.clone();
    tokio::task::spawn_blocking(move || replace_exe(&exe2, &file)).await??;
    restart(app, &exe)
}

#[cfg(not(windows))]
async fn install_file(app: &Arc<App>, file: &Path) -> Result<()> {
    app.platform.install_package(file)
}

/// `foo.exe` → `foo.exe.old`.
pub fn old_exe_path(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_owned();
    s.push(".old");
    PathBuf::from(s)
}

/// Put `new` in place of the (running) `exe`. Windows lets a running exe be renamed, not
/// overwritten: exe → exe.old, new → exe; if the second step fails the first is undone.
pub fn replace_exe(exe: &Path, new: &Path) -> Result<()> {
    let data = std::fs::read(new)?;
    if data.len() < 4096 || &data[..2] != b"MZ" {
        bail!("the downloaded file is not a Windows program");
    }
    let dir = exe.parent().ok_or_else(|| anyhow!("exe has no folder"))?;
    let staged = {
        let mut s = exe.as_os_str().to_owned();
        s.push(".new");
        PathBuf::from(s)
    };
    let old = old_exe_path(exe);
    std::fs::write(&staged, &data).with_context(|| {
        format!(
            "cannot write to {} (move the app to a folder you can write to, or download the new version manually)",
            dir.display()
        )
    })?;
    if old.exists() {
        // Left over from the last update (normally deleted at startup).
        std::fs::remove_file(&old).with_context(|| format!("removing {}", old.display()))?;
    }
    std::fs::rename(exe, &old).with_context(|| format!("renaming {}", exe.display()))?;
    if let Err(e) = std::fs::rename(&staged, exe) {
        let _ = std::fs::rename(&old, exe);
        let _ = std::fs::remove_file(&staged);
        return Err(anyhow!(e).context(format!("replacing {}", exe.display())));
    }
    Ok(())
}

/// Delete `<exe>.old` left by an update (the old process has exited by now). Best effort.
pub fn cleanup_old_exe() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = old_exe_path(&exe);
    if !old.exists() {
        return;
    }
    for _ in 0..10 {
        match std::fs::remove_file(&old) {
            Ok(()) => {
                tracing::info!("removed {}", old.display());
                return;
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(500)),
        }
    }
    tracing::warn!("could not remove {}", old.display());
}

/// Arguments for the new process: ours (minus the ones that only applied to this start) plus
/// `--wait-pid <our pid> --updated`.
pub fn restart_args(args: &[String], pid: u32) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--autostart" | "--updated" => {}
            "--wait-pid" => {
                it.next();
            }
            s if s.starts_with("--wait-pid=") => {}
            _ => out.push(a.clone()),
        }
    }
    out.extend(["--wait-pid".to_string(), pid.to_string(), "--updated".to_string()]);
    out
}

/// Start the new exe (it waits for us to exit) and shut down gracefully.
#[cfg(windows)]
fn restart(app: &Arc<App>, exe: &Path) -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::Command::new(exe)
        .args(restart_args(&args, std::process::id()))
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    tracing::info!("update installed; restarting");
    let app = app.clone();
    tokio::spawn(async move {
        // Let the API answer first.
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        app.shutdown.cancel();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("0.1.10", "0.1.9"));
        assert!(is_newer("0.2.0", "0.1.99"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(is_newer("0.1.1", "0.1"));
        assert!(!is_newer("0.1.9", "0.1.10"));
        assert!(!is_newer("0.1.5", "0.1.5"));
        assert!(!is_newer("0.1", "0.1.0"));
        assert!(!is_newer("garbage", "0.1.0"));
        assert!(is_newer("0.1.3-ci", "0.1.2"));
        assert_eq!(version_of_tag("v0.1.42"), "0.1.42");
    }

    #[test]
    fn checksums_are_found_by_exact_name() {
        let h = "a".repeat(64);
        let g = "B".repeat(64);
        let sums = format!("{h}  plex-offline.exe\n{g} *plex-offline-x86_64.apk\nzz  short\n");
        assert_eq!(sha256_for(&sums, "plex-offline.exe"), Some(h.clone()));
        assert_eq!(sha256_for(&sums, "plex-offline-x86_64.apk"), Some("b".repeat(64)));
        assert_eq!(sha256_for(&sums, "plex-offline"), None);
        assert_eq!(sha256_for(&sums, "short"), None);
    }

    #[test]
    fn release_info_picks_our_asset() {
        let rel: Release = serde_json::from_value(serde_json::json!({
            "tag_name": "v0.1.7", "name": "Plex Offline 0.1.7",
            "html_url": "https://github.com/x/y/releases/tag/v0.1.7",
            "published_at": "2026-12-09T10:00:00Z", "body": "notes",
            "assets": [
                {"name": "plex-offline.exe", "browser_download_url": "https://x/exe", "size": 123},
                {"name": "SHA256SUMS", "browser_download_url": "https://x/sums", "size": 10}
            ]
        }))
        .unwrap();
        let i = release_info(&rel, Some("plex-offline.exe"));
        assert_eq!(i.version, "0.1.7");
        assert_eq!(i.asset.as_deref(), Some("plex-offline.exe"));
        assert_eq!(i.size, Some(123));
        assert_eq!(release_info(&rel, Some("plex-offline-x86_64.apk")).asset, None);
    }

    #[test]
    fn restart_args_drop_one_shot_flags() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            restart_args(&a(&["--autostart", "--data-dir", "D:\\x", "--wait-pid", "5", "--updated"]), 42),
            a(&["--data-dir", "D:\\x", "--wait-pid", "42", "--updated"])
        );
        assert_eq!(restart_args(&a(&["--headless"]), 1), a(&["--headless", "--wait-pid", "1", "--updated"]));
    }

    #[test]
    fn replace_exe_swaps_and_keeps_old() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("app.exe");
        std::fs::write(&exe, b"old").unwrap();
        let mut new = b"MZ".to_vec();
        new.resize(5000, 7);
        let src = d.path().join("dl.exe");
        std::fs::write(&src, &new).unwrap();
        replace_exe(&exe, &src).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), new);
        assert_eq!(std::fs::read(old_exe_path(&exe)).unwrap(), b"old");
        // Not a program: nothing changes.
        std::fs::write(&src, b"<html>").unwrap();
        assert!(replace_exe(&exe, &src).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), new);
    }

    #[tokio::test]
    async fn download_rejects_a_wrong_checksum() {
        use axum::{routing::get, Router};
        let body = b"hello update".to_vec();
        let good = format!("{:x}", Sha256::digest(&body));
        let b2 = body.clone();
        let router = Router::new().route("/f", get(move || async move { b2.clone() }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("f.bin");
        let url = format!("http://{addr}/f");
        let c = client().unwrap();
        assert!(download_verified(&c, &url, &dest, &"0".repeat(64), |_, _| {}).await.is_err());
        assert!(!dest.exists() && !dest.with_extension("part").exists());
        download_verified(&c, &url, &dest, &good, |_, _| {}).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
    }
}
