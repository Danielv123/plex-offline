//! Download libmpv (shinchiro/mpv-winbuild-cmake "mpv-dev-x86_64" release) and extract
//! `libmpv-2.dll`.
use anyhow::{anyhow, bail, Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const RELEASES_URL: &str =
    "https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest";
const USER_AGENT: &str = "plex-offline";
pub const DLL_NAME: &str = "libmpv-2.dll";

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum InstallState {
    #[default]
    Idle,
    Downloading,
    Extracting,
    Done,
    Failed,
}

/// Progress of `install_libmpv`, for the UI.
#[derive(Debug, Clone, Default, Serialize)]
pub struct InstallStatus {
    pub state: InstallState,
    pub asset: Option<String>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub error: Option<String>,
    pub path: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize, Clone)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
}

/// Pick the generic x86_64 dev package (not the `-v3` AVX2 build, which fails on older CPUs).
fn pick_asset(assets: &[Asset]) -> Option<&Asset> {
    let ok = |a: &&Asset| a.name.starts_with("mpv-dev-x86_64-") && a.name.ends_with(".7z");
    assets
        .iter()
        .filter(ok)
        .find(|a| !a.name.starts_with("mpv-dev-x86_64-v3-"))
        .or_else(|| assets.iter().find(ok))
}

/// Download the latest release and extract `libmpv-2.dll` into `dest_dir`. `work_dir` holds the
/// temporary archive. Returns the DLL path.
pub async fn download_libmpv(
    dest_dir: &Path,
    work_dir: &Path,
    status: Arc<Mutex<InstallStatus>>,
) -> Result<PathBuf> {
    let set = |f: &dyn Fn(&mut InstallStatus)| f(&mut status.lock().unwrap());
    set(&|s| {
        *s = InstallStatus {
            state: InstallState::Downloading,
            ..Default::default()
        }
    });
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(std::time::Duration::from_secs(20))
        .build()?;
    let rel: Release = client
        .get(RELEASES_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("contacting GitHub")?
        .error_for_status()?
        .json()
        .await?;
    let asset = pick_asset(&rel.assets)
        .ok_or_else(|| anyhow!("release {} has no mpv-dev-x86_64 7z asset", rel.tag_name))?
        .clone();
    tracing::info!("libmpv: downloading {} ({})", asset.name, rel.tag_name);
    set(&|s| {
        s.asset = Some(asset.name.clone());
        s.bytes_total = asset.size;
    });

    std::fs::create_dir_all(work_dir)?;
    let archive = work_dir.join(&asset.name);
    let part = work_dir.join(format!("{}.part", asset.name));
    let resp = client
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?;
    if let Some(len) = resp.content_length() {
        set(&|s| s.bytes_total = Some(len));
    }
    let mut file =
        std::fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
    let mut stream = resp.bytes_stream();
    let mut done = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("downloading libmpv")?;
        file.write_all(&chunk)?;
        done += chunk.len() as u64;
        set(&|s| s.bytes_done = done);
    }
    file.flush()?;
    drop(file);
    std::fs::rename(&part, &archive)?;

    set(&|s| s.state = InstallState::Extracting);
    let dest_dir = dest_dir.to_path_buf();
    let archive2 = archive.clone();
    let dll = tokio::task::spawn_blocking(move || extract_dll(&archive2, &dest_dir)).await??;
    let _ = std::fs::remove_file(&archive);
    let p = dll.to_string_lossy().into_owned();
    set(&|s| {
        s.state = InstallState::Done;
        s.path = Some(p.clone());
    });
    Ok(dll)
}

/// Extract `libmpv-2.dll` from a shinchiro mpv-dev 7z archive into `dest_dir`.
pub fn extract_dll(archive: &Path, dest_dir: &Path) -> Result<PathBuf> {
    let mut reader = sevenz_rust2::ArchiveReader::open(archive, sevenz_rust2::Password::empty())
        .with_context(|| format!("opening {}", archive.display()))?;
    let name = reader
        .archive()
        .files
        .iter()
        .map(|f| f.name().to_string())
        .find(|n| {
            n.rsplit(['/', '\\'])
                .next()
                .is_some_and(|b| b.eq_ignore_ascii_case(DLL_NAME))
        })
        .ok_or_else(|| anyhow!("{DLL_NAME} not found in {}", archive.display()))?;
    let data = reader
        .read_file(&name)
        .with_context(|| format!("extracting {name}"))?;
    if data.len() < 1024 || &data[..2] != b"MZ" {
        bail!("extracted {name} is not a DLL");
    }
    std::fs::create_dir_all(dest_dir)?;
    let dest = dest_dir.join(DLL_NAME);
    let tmp = dest_dir.join(format!("{DLL_NAME}.tmp"));
    std::fs::write(&tmp, &data)?;
    std::fs::rename(&tmp, &dest).with_context(|| {
        format!(
            "replacing {} (is it in use? restart the app and try again)",
            dest.display()
        )
    })?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_generic_x86_64_asset() {
        let a = |n: &str| Asset {
            name: n.into(),
            browser_download_url: String::new(),
            size: None,
        };
        let assets = vec![
            a("mpv-x86_64-20251207-git-abc.7z"),
            a("mpv-dev-x86_64-v3-20251207-git-abc.7z"),
            a("mpv-dev-aarch64-20251207-git-abc.7z"),
            a("mpv-dev-x86_64-20251207-git-abc.7z"),
        ];
        assert_eq!(
            pick_asset(&assets).unwrap().name,
            "mpv-dev-x86_64-20251207-git-abc.7z"
        );
        assert_eq!(
            pick_asset(&assets[..3]).unwrap().name,
            "mpv-dev-x86_64-v3-20251207-git-abc.7z"
        );
        assert!(pick_asset(&assets[..1]).is_none());
    }

    /// Downloads libmpv for development. Destination: `PLEX_OFFLINE_LIBMPV_DEST` or target/debug.
    /// Used by tools/fetch-libmpv.ps1.
    #[tokio::test]
    #[ignore]
    async fn fetch_libmpv_for_dev() {
        let dest = std::env::var("PLEX_OFFLINE_LIBMPV_DEST")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let exe = std::env::current_exe().unwrap();
                exe.parent().unwrap().parent().unwrap().to_path_buf() // target/debug/deps -> target/debug
            });
        let work = std::env::temp_dir().join(format!("plex-offline-libmpv-{}", std::process::id()));
        let status = Arc::new(Mutex::new(InstallStatus::default()));
        let dll = download_libmpv(&dest, &work, status.clone()).await.unwrap();
        let _ = std::fs::remove_dir_all(&work);
        println!("installed {}", dll.display());
        assert_eq!(status.lock().unwrap().state, InstallState::Done);
        assert!(dll.is_file());
    }
}
