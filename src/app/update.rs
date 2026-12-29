//! User-initiated updates from GitHub Releases. Desktop and regular Android
//! builds install in place. Preview can explicitly install the regular app
//! alongside it. The native TV app can only prepare the signed-installer handoff.
mod release;
#[cfg(test)]
mod transfer_tests;

use super::App;
use crate::download::network;
use anyhow::{anyhow, bail, ensure, Context, Result};
use release::Package;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

pub const REPO: &str = "Danielv123/plex-offline";
pub const TV_KIT: &str = "plex-offline-samsung-s95c.zip";

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    #[default]
    Unsupported,
    Windows,
    Android,
    AndroidPreview,
    Samsung,
}

impl Target {
    fn asset_name(self) -> Option<&'static str> {
        match self {
            Self::Windows => Some("plex-offline.exe"),
            Self::Android | Self::AndroidPreview => match std::env::consts::ARCH {
                "aarch64" => Some("plex-offline-arm64-v8a.apk"),
                "x86_64" => Some("plex-offline-x86_64.apk"),
                _ => None,
            },
            Self::Samsung => Some(TV_KIT),
            Self::Unsupported => None,
        }
    }
}

/// Separate actions keep an old client or an accidental tap on "Update now"
/// from requesting another app or writing to a removable drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    InstallRegular,
    SaveKit,
}

impl Action {
    fn accepts(self, target: Target) -> bool {
        matches!(
            (self, target),
            (Self::Install, Target::Windows | Target::Android)
                | (Self::InstallRegular, Target::AndroidPreview)
                | (Self::SaveKit, Target::Samsung)
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    Downloading,
    Restarting,
    InstallerOpened,
    KitSaved,
    Failed,
}

impl UpdateState {
    pub fn busy(&self) -> bool {
        matches!(self, Self::Checking | Self::Downloading | Self::Restarting)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub name: String,
    pub url: String,
    pub published_at: Option<String>,
    pub notes: String,
    pub asset: Option<String>,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    #[default]
    Stable,
    Prerelease,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UpdateStatus {
    pub current: String,
    pub target: Target,
    pub regular_version: Option<String>,
    /// This build can install an in-place update.
    pub supported: bool,
    pub state: UpdateState,
    /// The current operation only. Automatic checks always use Stable.
    pub channel: Channel,
    /// The stable offer and its timestamp survive a one-off prerelease check.
    pub checked_at: Option<i64>,
    pub latest: Option<ReleaseInfo>,
    pub available: bool,
    /// Only populated for a newer, compatible prerelease.
    pub prerelease: Option<ReleaseInfo>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub error: Option<String>,
}

struct Inner {
    status: UpdateStatus,
    package: Option<Package>,
    prerelease: Option<Package>,
    cancel: Option<CancellationToken>,
}

pub struct Updater(Mutex<Inner>);

impl Updater {
    pub fn new(target: Target) -> Self {
        Self(Mutex::new(Inner {
            status: UpdateStatus {
                current: env!("CARGO_PKG_VERSION").into(),
                target,
                supported: target.asset_name().is_some() && Action::Install.accepts(target),
                ..Default::default()
            },
            package: None,
            prerelease: None,
            cancel: None,
        }))
    }

    pub fn status(&self) -> UpdateStatus {
        self.0.lock().unwrap().status.clone()
    }

    pub fn status_for(&self, app: &App) -> UpdateStatus {
        let mut status = self.status();
        if status.target == Target::AndroidPreview {
            status.regular_version = app.platform.regular_version();
            if let Some(installed) = &status.regular_version {
                if let Some(latest) = &status.latest {
                    status.available &= is_newer(&latest.version, installed);
                }
                status.prerelease = status
                    .prerelease
                    .filter(|p| is_newer(&p.version, installed));
            }
        }
        status
    }

    pub async fn check(&self) {
        self.check_at(&release::endpoint(), Channel::Stable).await;
    }

    pub async fn check_prerelease(&self) {
        self.check_at(release::RELEASES, Channel::Prerelease).await;
    }

    async fn check_at(&self, url: &str, channel: Channel) -> UpdateStatus {
        let (target, current) = {
            let mut inner = self.0.lock().unwrap();
            let s = &mut inner.status;
            if s.state.busy() {
                return s.clone();
            }
            s.state = UpdateState::Checking;
            s.channel = channel;
            s.error = None;
            if channel == Channel::Stable {
                s.available = false;
            }
            s.prerelease = None;
            s.bytes_done = 0;
            s.bytes_total = None;
            (s.target, s.current.clone())
        };
        let result = match channel {
            Channel::Stable => release::fetch(url, target, &current)
                .await
                .map(|(info, package)| (Some(info), package)),
            Channel::Prerelease => release::fetch_prerelease(url, target, &current)
                .await
                .map(Option::unzip),
        };
        let mut inner = self.0.lock().unwrap();
        inner.prerelease = None;
        match result {
            Ok((info, package)) => {
                inner.status.state = UpdateState::Idle;
                if channel == Channel::Stable {
                    inner.status.checked_at = Some(chrono::Utc::now().timestamp());
                    inner.status.latest = info;
                    inner.status.available = package.is_some();
                    inner.package = package;
                } else {
                    inner.status.prerelease = info;
                    inner.prerelease = package;
                }
            }
            Err(e) => {
                tracing::warn!("update check failed: {e:#}");
                inner.status.state = UpdateState::Failed;
                inner.status.error = Some(format!("Could not check for updates: {e}"));
                if channel == Channel::Stable {
                    inner.status.latest = None;
                    inner.package = None;
                }
            }
        }
        inner.status.clone()
    }

    pub fn start(&self, app: &Arc<App>, action: Action) -> Result<()> {
        self.start_selected(app, action, None)
    }

    /// A prerelease requires an explicit request for the exact tag shown to the user.
    pub fn start_prerelease(&self, app: &Arc<App>, action: Action, tag: &str) -> Result<()> {
        self.start_selected(app, action, Some(tag))
    }

    /// Claim the package synchronously so a second tap cannot race the worker.
    fn start_selected(&self, app: &Arc<App>, action: Action, tag: Option<&str>) -> Result<()> {
        let status = self.status_for(app);
        let offer = if let Some(tag) = tag {
            status.prerelease.as_ref().filter(|p| p.tag == tag)
        } else {
            status.latest.as_ref().filter(|_| status.available)
        }
        .context("Check for a newer release first")?;
        if let Some(reason) =
            network::block_reason(app.settings().wifi_only, app.downloads.network())
        {
            bail!("{reason}. Try again when connected.");
        }
        let (package, cancel) = {
            let mut inner = self.0.lock().unwrap();
            ensure!(
                action.accepts(inner.status.target),
                "Wrong installer for this build"
            );
            ensure!(
                !inner.status.state.busy(),
                "An update is already in progress"
            );
            let (channel, latest, package) = if tag.is_some() {
                (
                    Channel::Prerelease,
                    &inner.status.prerelease,
                    &inner.prerelease,
                )
            } else {
                (Channel::Stable, &inner.status.latest, &inner.package)
            };
            ensure!(
                latest.as_ref() == Some(offer),
                "Release changed. Check for updates again."
            );
            let package = package.clone().context("Check for a newer release first")?;
            let cancel = app.shutdown.child_token();
            inner.cancel = Some(cancel.clone());
            inner.status.channel = channel;
            inner.status.state = UpdateState::Downloading;
            inner.status.bytes_done = 0;
            inner.status.bytes_total = Some(package.asset.size);
            inner.status.error = None;
            (package, cancel)
        };
        let app = app.clone();
        tokio::spawn(async move {
            let result = app.updates.download(&app, &package, action, &cancel).await;
            let mut inner = app.updates.0.lock().unwrap();
            inner.cancel = None;
            inner.status.state = match result {
                Ok(state) => state,
                Err(_) if cancel.is_cancelled() => UpdateState::Idle,
                Err(e) => {
                    tracing::warn!("update failed: {e:#}");
                    inner.status.error = Some(e.to_string());
                    UpdateState::Failed
                }
            };
        });
        Ok(())
    }

    pub fn cancel(&self) {
        if let Some(token) = &self.0.lock().unwrap().cancel {
            token.cancel();
        }
    }

    async fn download(
        &self,
        app: &Arc<App>,
        package: &Package,
        action: Action,
        cancel: &CancellationToken,
    ) -> Result<UpdateState> {
        let usb = action == Action::SaveKit;
        let dir = if usb {
            app.platform.update_drive(&app.db)?
        } else {
            let dir = app.paths.cache_dir().join("updates");
            tokio::fs::create_dir_all(&dir)
                .await
                .context("Cannot create update cache")?;
            dir
        };
        let file = dir.join(format!("v{}-{}", package.version, package.asset.name));
        let client = release::client()?;
        let hash = tokio::select! {
            _ = cancel.cancelled() => bail!("Cancelled"),
            result = package.checksum(&client) => result?,
        };
        let size = package.asset.size;
        let check_drive = || -> Result<()> {
            if usb {
                ensure!(
                    app.platform.update_drive(&app.db)? == dir,
                    "Reconnect the original USB drive"
                );
            }
            Ok(())
        };
        check_drive()?;
        // An Android installer permission prompt often requires a second attempt.
        // Rehash a complete file before reusing it, including after an app restart.
        if !verified_file(&file, size, &hash).await? {
            if usb {
                ensure!(
                    file.symlink_metadata().is_err(),
                    "A different file with this name already exists on USB"
                );
            } else {
                clean_cache(&dir).await?;
            }
            if let Some(free) = super::system::free_space(&dir) {
                ensure!(free >= size, "Not enough space for this update");
            }
            let part = dir.join(format!(".{}.part", uuid::Uuid::new_v4()));
            let mut output = tokio::fs::File::create_new(&part)
                .await
                .context("Cannot create update file")?;
            let result = tokio::select! {
                _ = cancel.cancelled() => Err(anyhow!("Cancelled")),
                result = self.transfer(app, &client, package, &hash, &mut output, cancel) => result,
            };
            drop(output);
            let published = async {
                result?;
                ensure!(!cancel.is_cancelled(), "Cancelled");
                check_drive()?;
                crate::download::transfer::rename_no_replace(&part, &file)
                    .await
                    .context("Cannot save the verified package")
            }
            .await;
            if published.is_err() {
                let _ = tokio::fs::remove_file(&part).await;
            }
            published?;
        }
        ensure!(!cancel.is_cancelled(), "Cancelled");
        self.0.lock().unwrap().status.bytes_done = size;
        if usb {
            check_drive()?;
            return Ok(UpdateState::KitSaved);
        }
        #[cfg(windows)]
        if app.platform.update_target() == Target::Windows {
            install_file(app, &file).await?;
            return Ok(UpdateState::Restarting);
        }
        let platform = app.platform.clone();
        tokio::task::spawn_blocking(move || platform.install_package(&file)).await??;
        Ok(UpdateState::InstallerOpened)
    }

    async fn transfer(
        &self,
        app: &App,
        client: &reqwest::Client,
        package: &Package,
        hash: &str,
        file: &mut tokio::fs::File,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut response = client
            .get(&package.asset.url)
            .send()
            .await
            .context("Cannot download the update")?
            .error_for_status()
            .context("GitHub package unavailable")?;
        let size = package.asset.size;
        ensure!(
            response.content_length().is_none_or(|len| len == size),
            "Unexpected package size"
        );
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        let wifi_only = app.settings().wifi_only;
        while let Some(chunk) = response
            .chunk()
            .await
            .context("Update interrupted. Try again.")?
        {
            if let Some(reason) = network::block_reason(wifi_only, app.downloads.network()) {
                bail!("{reason}. Try again when connected.");
            }
            done += chunk.len() as u64;
            ensure!(done <= size, "Update exceeds the published size");
            ensure!(
                app.downloads
                    .bandwidth_limiter()
                    .acquire(chunk.len(), cancel)
                    .await,
                "Cancelled"
            );
            file.write_all(&chunk)
                .await
                .context("Cannot write the update file")?;
            hasher.update(&chunk);
            self.0.lock().unwrap().status.bytes_done = done;
        }
        ensure!(done == size, "Incomplete update");
        ensure!(
            format!("{:x}", hasher.finalize()) == hash,
            "Update checksum mismatch. Try again."
        );
        file.flush().await?;
        file.sync_all().await?;
        Ok(())
    }
}

async fn verified_file(path: &Path, size: u64, expected: &str) -> Result<bool> {
    let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
        return Ok(false);
    };
    if !meta.is_file() || meta.len() != size {
        return Ok(false);
    }
    let mut file = tokio::fs::File::open(path).await?;
    let mut buffer = vec![0; 64 * 1024];
    let mut digest = Sha256::new();
    loop {
        let n = file.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(format!("{:x}", digest.finalize()) == expected)
}

/// Only the private update cache is ours to clean. Never prune a USB directory.
async fn clean_cache(dir: &Path) -> Result<()> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_file() {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
    Ok(())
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
            (0..n)
                .map(|i| (at(&a, i), at(&b, i)))
                .find(|(x, y)| x != y)
                .is_some_and(|(x, y)| x > y)
        }
        _ => false,
    }
}

#[cfg(windows)]
async fn install_file(app: &Arc<App>, file: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("locating the running exe")?;
    let file = file.to_path_buf();
    let exe2 = exe.clone();
    tokio::task::spawn_blocking(move || replace_exe(&exe2, &file)).await??;
    restart(app, &exe)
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
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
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
    out.extend([
        "--wait-pid".to_string(),
        pid.to_string(),
        "--updated".to_string(),
    ]);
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
    }

    #[test]
    fn restart_args_drop_one_shot_flags() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            restart_args(
                &a(&[
                    "--autostart",
                    "--data-dir",
                    "D:\\x",
                    "--wait-pid",
                    "5",
                    "--updated"
                ]),
                42
            ),
            a(&["--data-dir", "D:\\x", "--wait-pid", "42", "--updated"])
        );
        assert_eq!(
            restart_args(&a(&["--headless"]), 1),
            a(&["--headless", "--wait-pid", "1", "--updated"])
        );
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
}
