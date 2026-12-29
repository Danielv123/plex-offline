//! End-to-end release checks against a loopback fixture. No real installer is launched.
use super::*;
use crate::app::{
    platform::{Features, HeadlessPlatform, Notification, Platform},
    Paths,
};
use crate::db::Db;
use axum::{routing::get, Json, Router};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

const BODY: &[u8] = b"verified data in the release";

struct Device {
    target: Target,
    drive: PathBuf,
    connected: AtomicBool,
    opened: AtomicUsize,
    installed: Mutex<Option<String>>,
}
impl Platform for Device {
    fn kind(&self) -> &'static str {
        "test"
    }
    fn features(&self) -> Features {
        HeadlessPlatform.features()
    }
    fn update_target(&self) -> Target {
        self.target
    }
    fn regular_version(&self) -> Option<String> {
        self.installed.lock().unwrap().clone()
    }
    fn notify(&self, _: &Notification) -> bool {
        false
    }
    fn open_url(&self, _: &str) -> Result<()> {
        unreachable!()
    }
    fn open_path(&self, _: &Path) -> Result<()> {
        unreachable!()
    }
    fn update_drive(&self, _: &Db) -> Result<PathBuf> {
        ensure!(self.connected.load(Ordering::Acquire), "USB removed");
        Ok(self.drive.clone())
    }
    fn install_package(&self, file: &Path) -> Result<()> {
        assert!(matches!(
            self.target,
            Target::Android | Target::AndroidPreview
        ));
        assert_eq!(std::fs::read(file)?, BODY);
        self.opened.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    app: Arc<App>,
    device: Arc<Device>,
    url: String,
    requests: Arc<AtomicUsize>,
    resume: Arc<tokio::sync::Notify>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    Corrupt,
    BadDigest,
    WrongLength,
    Stall,
}

impl Fixture {
    async fn new(target: Target, mode: Mode) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let drive = root.path().join("Plex Offline TV");
        std::fs::create_dir(&drive)?;
        let device = Arc::new(Device {
            drive,
            target,
            connected: AtomicBool::new(true),
            opened: AtomicUsize::new(0),
            installed: Mutex::new(None),
        });
        let app = App::with_platform(
            Db::open_in_memory()?,
            Paths::for_dir(root.path().join("data")),
            device.clone(),
        )?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let name = target.asset_name().unwrap();
        let digest = format!("{:x}", Sha256::digest(BODY));
        let sums = format!("{digest}  {name}\n");
        let advertised = if mode == Mode::BadDigest {
            "0".repeat(64)
        } else {
            digest
        };
        let release = json!({
            "tag_name": "v100.1.10",
            "assets":[
                {"name": name, "size": BODY.len() + usize::from(mode == Mode::WrongLength),
                 "browser_download_url": format!("{base}/package"), "digest": format!("sha256:{advertised}")},
                {"name": "SHA256SUMS", "size": sums.len(), "browser_download_url": format!("{base}/sums")}
            ]
        });
        let mut prerelease = release.clone();
        prerelease["tag_name"] = json!("v100.1.11-rc.1");
        prerelease["prerelease"] = json!(true);
        let releases = vec![release.clone(), prerelease];
        let requests = Arc::new(AtomicUsize::new(0));
        let resume = Arc::new(tokio::sync::Notify::new());
        let (counter, gate) = (requests.clone(), resume.clone());
        let router = Router::new()
            .route("/latest", get(move || async move { Json(release) }))
            .route("/latest/list", get(move || async move { Json(releases) }))
            .route("/latest/empty", get(|| async { Json(json!([])) }))
            .route("/sums", get(move || async move { sums }))
            .route(
                "/package",
                get(move || async move {
                    counter.fetch_add(1, Ordering::AcqRel);
                    if mode == Mode::Stall {
                        gate.notified().await;
                    }
                    let mut data = BODY.to_vec();
                    if mode == Mode::Corrupt {
                        data[0] ^= 1;
                    }
                    data
                }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let url = format!("{base}/latest");
        let status = app.updates.check_at(&url, Channel::Stable).await;
        assert!(status.available, "{:?}", status.error);
        Ok(Self {
            _root: root,
            app,
            device,
            requests,
            resume,
            url,
        })
    }

    async fn check_prerelease(&self, path: &str) -> UpdateStatus {
        self.app
            .updates
            .check_at(&format!("{}/{path}", self.url), Channel::Prerelease)
            .await
    }

    async fn wait_for(&self, predicate: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !predicate() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("update did not reach expected state");
    }

    async fn settled(&self) -> UpdateStatus {
        self.wait_for(|| !self.app.updates.status().state.busy())
            .await;
        self.app.updates.status()
    }

    fn file(&self) -> PathBuf {
        self.device.drive.join(format!("v100.1.10-{TV_KIT}"))
    }
}

#[tokio::test]
async fn tv_kit_is_verified_reusable_and_never_overwrites_usb_files() -> Result<()> {
    let f = Fixture::new(Target::Samsung, Mode::Normal).await?;
    let updater = &f.app.updates;
    let user_file = f.device.drive.join("video.mp4");
    std::fs::write(&user_file, "keep me")?;
    assert!(updater.start(&f.app, Action::Install).is_err());
    updater.start(&f.app, Action::SaveKit)?;
    let saved = f.settled().await;
    assert_eq!(saved.state, UpdateState::KitSaved, "{:?}", saved.error);
    assert_eq!(saved.bytes_done, BODY.len() as u64);
    assert_eq!(std::fs::read(f.file())?, BODY);
    updater.start(&f.app, Action::SaveKit)?;
    assert_eq!(f.settled().await.state, UpdateState::KitSaved);
    assert_eq!(f.requests.load(Ordering::Acquire), 1);
    std::fs::write(f.file(), "other file")?;
    updater.start(&f.app, Action::SaveKit)?;
    assert_eq!(f.settled().await.state, UpdateState::Failed);
    assert_eq!(std::fs::read(f.file())?, b"other file");
    assert_eq!(std::fs::read(user_file)?, b"keep me");
    assert_eq!(f.device.opened.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test]
async fn reject_wrong_hash_size_or_github_digest_without_publishing_a_file() -> Result<()> {
    for mode in [Mode::Corrupt, Mode::WrongLength, Mode::BadDigest] {
        let f = Fixture::new(Target::Samsung, mode).await?;
        f.app.updates.start(&f.app, Action::SaveKit)?;
        let failed = f.settled().await;
        assert_eq!(failed.state, UpdateState::Failed);
        assert!(failed.error.is_some());
        assert_eq!(std::fs::read_dir(&f.device.drive)?.count(), 0);
        assert_eq!(
            f.requests.load(Ordering::Acquire),
            usize::from(mode != Mode::BadDigest)
        );
    }
    Ok(())
}

#[tokio::test]
async fn cancellation_and_usb_removal_do_not_publish_partial_downloads() -> Result<()> {
    for remove in [false, true] {
        let f = Fixture::new(Target::Samsung, Mode::Stall).await?;
        let updater = &f.app.updates;
        updater.start(&f.app, Action::SaveKit)?;
        f.wait_for(|| f.requests.load(Ordering::Acquire) == 1).await;
        assert!(updater.start(&f.app, Action::SaveKit).is_err());
        assert_eq!(
            updater.check_at(&f.url, Channel::Stable).await.state,
            UpdateState::Downloading
        );
        if remove {
            f.device.connected.store(false, Ordering::Release);
            f.resume.notify_one();
            assert_eq!(f.settled().await.state, UpdateState::Failed);
        } else {
            updater.cancel();
            assert_eq!(f.settled().await.state, UpdateState::Idle);
        }
        assert_eq!(std::fs::read_dir(&f.device.drive)?.count(), 0);
    }
    Ok(())
}

#[tokio::test]
async fn preview_only_opens_the_regular_installer_after_explicit_selection() -> Result<()> {
    if Target::AndroidPreview.asset_name().is_none() {
        return Ok(());
    }
    let f = Fixture::new(Target::AndroidPreview, Mode::Normal).await?;
    let updater = &f.app.updates;
    assert!(!updater.status().supported);
    assert!(updater.start(&f.app, Action::Install).is_err());
    assert!(updater.start(&f.app, Action::SaveKit).is_err());
    let mut settings = f.app.settings();
    settings.wifi_only = true;
    f.app.db.save_settings(&settings)?;
    f.app.downloads.set_network(
        &f.app,
        network::NetworkState {
            known: true,
            connected: true,
            metered: true,
        },
    );
    assert!(updater.start(&f.app, Action::InstallRegular).is_err());
    f.app
        .downloads
        .set_network(&f.app, network::NetworkState::default());
    for _ in 0..2 {
        updater.start(&f.app, Action::InstallRegular)?;
        assert_eq!(f.settled().await.state, UpdateState::InstallerOpened);
    }
    assert_eq!(f.requests.load(Ordering::Acquire), 1);
    assert_eq!(f.device.opened.load(Ordering::Acquire), 2);
    *f.device.installed.lock().unwrap() = Some("100.1.10".into());
    assert!(!updater.status_for(&f.app).available);
    assert!(updater.start(&f.app, Action::InstallRegular).is_err());
    Ok(())
}

#[tokio::test]
async fn failed_recheck_invalidates_an_old_offer() -> Result<()> {
    let f = Fixture::new(Target::Samsung, Mode::Normal).await?;
    let status = f
        .app
        .updates
        .check_at(&format!("{}/missing", f.url), Channel::Stable)
        .await;
    assert_eq!(status.state, UpdateState::Failed);
    assert!(status.latest.is_none() && !status.available);
    assert!(f.app.updates.start(&f.app, Action::SaveKit).is_err());
    Ok(())
}

#[tokio::test]
async fn prerelease_is_explicit_verified_and_separate_from_the_stable_offer() -> Result<()> {
    if Target::Android.asset_name().is_none() {
        return Ok(());
    }
    let f = Fixture::new(Target::Android, Mode::Normal).await?;
    let updater = &f.app.updates;
    let stable = updater.status();
    let status = f.check_prerelease("list").await;
    let tag = &status.prerelease.as_ref().unwrap().tag;
    assert_eq!(tag, "v100.1.11-rc.1");
    assert_eq!(status.checked_at, stable.checked_at);
    assert_eq!(status.latest, stable.latest);
    assert_eq!(f.requests.load(Ordering::Acquire), 0);
    assert!(updater
        .start_prerelease(&f.app, Action::Install, "v100.1.11-rc.2")
        .is_err());
    assert!(updater
        .start_prerelease(&f.app, Action::InstallRegular, tag)
        .is_err());
    assert!(updater
        .start_prerelease(&f.app, Action::SaveKit, tag)
        .is_err());
    updater.start(&f.app, Action::Install)?;
    assert_eq!(f.settled().await.channel, Channel::Stable);
    let cache = f.app.paths.cache_dir().join("updates");
    let asset = Target::Android.asset_name().unwrap();
    assert!(cache.join(format!("v100.1.10-{asset}")).is_file());
    for _ in 0..2 {
        updater.start_prerelease(&f.app, Action::Install, tag)?;
        let done = f.settled().await;
        assert_eq!(done.channel, Channel::Prerelease);
        assert_eq!(done.state, UpdateState::InstallerOpened);
        assert!(cache.join(format!("v100.1.11-{asset}")).is_file());
    }
    assert_eq!(f.requests.load(Ordering::Acquire), 2);
    assert_eq!(f.device.opened.load(Ordering::Acquire), 3);
    for missing in ["empty", "missing"] {
        f.check_prerelease("list").await;
        let status = f.check_prerelease(missing).await;
        assert!(status.prerelease.is_none());
        assert!(status.available);
        assert_eq!(status.error.is_some(), missing == "missing");
        assert!(updater
            .start_prerelease(&f.app, Action::Install, tag)
            .is_err());
    }
    Ok(())
}

#[tokio::test]
async fn prerelease_respects_preview_installed_version_and_verifies_downloads() -> Result<()> {
    if Target::AndroidPreview.asset_name().is_none() {
        return Ok(());
    }
    let f = Fixture::new(Target::AndroidPreview, Mode::Corrupt).await?;
    let updater = &f.app.updates;
    let tag = f.check_prerelease("list").await.prerelease.unwrap().tag;
    assert!(updater
        .start_prerelease(&f.app, Action::Install, &tag)
        .is_err());
    updater.start_prerelease(&f.app, Action::InstallRegular, &tag)?;
    let failed = f.settled().await;
    assert_eq!(failed.state, UpdateState::Failed);
    assert!(failed.error.unwrap().contains("checksum mismatch"));
    assert_eq!(f.device.opened.load(Ordering::Acquire), 0);
    *f.device.installed.lock().unwrap() = Some("100.1.11".into());
    assert!(updater.status_for(&f.app).prerelease.is_none());
    assert!(updater
        .start_prerelease(&f.app, Action::InstallRegular, &tag)
        .is_err());
    Ok(())
}

#[tokio::test]
async fn prerelease_kit_can_be_cancelled_and_does_not_allow_other_actions_while_busy() -> Result<()>
{
    let f = Fixture::new(Target::Samsung, Mode::Stall).await?;
    let updater = &f.app.updates;
    let tag = f.check_prerelease("list").await.prerelease.unwrap().tag;
    updater.start_prerelease(&f.app, Action::SaveKit, &tag)?;
    f.wait_for(|| f.requests.load(Ordering::Acquire) == 1).await;
    assert!(updater.start(&f.app, Action::SaveKit).is_err());
    assert_eq!(
        f.check_prerelease("empty").await.state,
        UpdateState::Downloading
    );
    updater.cancel();
    assert_eq!(f.settled().await.state, UpdateState::Idle);
    assert_eq!(std::fs::read_dir(&f.device.drive)?.count(), 0);
    Ok(())
}
