//! The release and asset names are a contract with .github/workflows/build.yml.
use super::{is_newer, ReleaseInfo, Target, REPO};
use anyhow::{bail, ensure, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use std::time::Duration;

const LATEST: &str = "https://api.github.com/repos/Danielv123/plex-offline/releases/latest";
pub(super) const RELEASES: &str =
    "https://api.github.com/repos/Danielv123/plex-offline/releases?per_page=100";
const SUMS: &str = "SHA256SUMS";
const MAX_SUMS: u64 = 64 * 1024;
const MAX_PACKAGE: u64 = 512 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    name: Option<String>,
    published_at: Option<String>,
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Clone, Deserialize)]
pub(super) struct Asset {
    pub name: String,
    #[serde(rename = "browser_download_url")]
    pub url: String,
    pub size: u64,
    digest: Option<String>,
}

#[derive(Clone)]
pub(super) struct Package {
    pub asset: Asset,
    pub version: String,
    sums: Asset,
}

pub(super) fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("plex-offline/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}

async fn small_response(client: &Client, url: &str, limit: u64) -> Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .context("Could not reach GitHub")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND && url == LATEST {
        bail!("No release has been published yet");
    }
    if response.status() == reqwest::StatusCode::FORBIDDEN
        || response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        bail!("GitHub rejected the request. Try again later.");
    }
    response = response.error_for_status()?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            (data.len() + chunk.len()) as u64 <= limit,
            "Release metadata is too large"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

pub(super) fn endpoint() -> String {
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var("PLEX_OFFLINE_UPDATE_URL") {
        return url;
    }
    LATEST.to_string()
}

pub(super) async fn fetch(
    url: &str,
    target: Target,
    current: &str,
) -> Result<(ReleaseInfo, Option<Package>)> {
    let bytes = small_response(&client()?, url, 1024 * 1024).await?;
    let release: Release = serde_json::from_slice(&bytes).context("Invalid GitHub release")?;
    release.select(target, current, url == LATEST)
}

pub(super) async fn fetch_prerelease(
    url: &str,
    target: Target,
    current: &str,
) -> Result<Option<(ReleaseInfo, Package)>> {
    let bytes = small_response(&client()?, url, 4 * 1024 * 1024).await?;
    let releases: Vec<Release> =
        serde_json::from_slice(&bytes).context("Invalid GitHub releases")?;
    select_prerelease(releases, target, current, url == RELEASES)
}

// Keep the original tag for GitHub URLs, but use only the numeric app version
// for comparisons, file names and Android's versionCode check.
fn valid_version(version: &str) -> bool {
    version.split('.').count() == 3
        && version
            .split('.')
            .all(|s| s.parse::<u32>().is_ok_and(|n| n.to_string() == s))
}

fn prerelease_version(tag: &str, target: Target) -> Option<&str> {
    let tag = match target {
        Target::Android | Target::AndroidPreview => tag.strip_prefix("android-").unwrap_or(tag),
        _ => tag,
    };
    let version = tag.strip_prefix('v')?;
    let core = match version.split_once('-') {
        Some((core, suffix)) => {
            if !suffix.split('.').all(|part| {
                !part.is_empty() && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            }) {
                return None;
            }
            core
        }
        None => version,
    };
    valid_version(core).then_some(core)
}

fn select_prerelease(
    releases: Vec<Release>,
    target: Target,
    current: &str,
    github: bool,
) -> Result<Option<(ReleaseInfo, Package)>> {
    let Some(name) = target.asset_name() else {
        return Ok(None);
    };
    let mut best: Option<(Release, String)> = None;
    for release in releases {
        if release.draft || !release.prerelease || !release.assets.iter().any(|a| a.name == name) {
            continue;
        }
        let Some(version) = prerelease_version(&release.tag_name, target) else {
            continue;
        };
        if is_newer(version, current)
            && best.as_ref().is_none_or(|(previous, v)| {
                is_newer(version, v)
                    || (version == v && release.published_at > previous.published_at)
            })
        {
            let version = version.to_owned();
            best = Some((release, version));
        }
    }
    let Some((release, version)) = best else {
        return Ok(None);
    };
    let (info, package) = release.for_version(target, version, github)?;
    Ok(package.map(|p| (info, p)))
}

impl Release {
    fn asset(&self, name: &str, max: u64, github: bool) -> Result<Option<Asset>> {
        let mut matches = self.assets.iter().filter(|a| a.name == name);
        let Some(asset) = matches.next() else {
            return Ok(None);
        };
        ensure!(matches.next().is_none(), "Duplicate release asset {name}");
        ensure!((1..=max).contains(&asset.size), "Invalid size for {name}");
        if github {
            let expected = format!(
                "https://github.com/{REPO}/releases/download/{}/{name}",
                self.tag_name
            );
            ensure!(
                asset.url == expected,
                "Unexpected download location for {name}"
            );
        }
        Ok(Some(asset.clone()))
    }

    fn select(
        self,
        target: Target,
        current: &str,
        github: bool,
    ) -> Result<(ReleaseInfo, Option<Package>)> {
        ensure!(!self.draft && !self.prerelease, "Expected a stable release");
        // Versions become part of file names on the USB drive and in private cache.
        let version = self
            .tag_name
            .strip_prefix('v')
            .context("Expected a vMAJOR.MINOR.PATCH release")?;
        ensure!(valid_version(version), "Invalid release version");
        let version = version.to_owned();
        let (info, package) = self.for_version(target, version, github)?;
        Ok((info, package.filter(|p| is_newer(&p.version, current))))
    }

    fn for_version(
        self,
        target: Target,
        version: String,
        github: bool,
    ) -> Result<(ReleaseInfo, Option<Package>)> {
        let mut package = None;
        if let Some(name) = target.asset_name() {
            if let Some(asset) = self.asset(name, MAX_PACKAGE, github)? {
                let sums = self
                    .asset(SUMS, MAX_SUMS, github)?
                    .context("Release is missing SHA256SUMS")?;
                package = Some(Package {
                    asset,
                    version: version.clone(),
                    sums,
                });
            }
        }
        let info = ReleaseInfo {
            version,
            name: self.name.unwrap_or_else(|| self.tag_name.clone()),
            url: format!("https://github.com/{REPO}/releases/tag/{}", self.tag_name),
            tag: self.tag_name,
            published_at: self.published_at,
            notes: self.body.unwrap_or_default(),
            asset: package.as_ref().map(|p| p.asset.name.clone()),
            size: package.as_ref().map(|p| p.asset.size),
        };
        Ok((info, package))
    }
}

impl Package {
    pub async fn checksum(&self, client: &Client) -> Result<String> {
        let bytes = small_response(client, &self.sums.url, MAX_SUMS)
            .await
            .context("Downloading SHA256SUMS")?;
        ensure!(
            bytes.len() as u64 == self.sums.size,
            "Incomplete SHA256SUMS"
        );
        let hash = sha256_for(std::str::from_utf8(&bytes)?, &self.asset.name)
            .context("Missing or ambiguous package checksum")?;
        if let Some(digest) = &self.asset.digest {
            ensure!(
                digest == &format!("sha256:{hash}"),
                "GitHub and SHA256SUMS disagree"
            );
        }
        Ok(hash)
    }
}

/// SHA-256 output may use a space or '*' before the file name.
fn sha256_for(sums: &str, name: &str) -> Option<String> {
    let mut hashes = sums.lines().filter_map(|line| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        let file = file
            .trim_start()
            .strip_prefix('*')
            .unwrap_or(file.trim_start());
        (file == name).then_some(hash)
    });
    let hash = hashes.next()?;
    (hashes.next().is_none() && hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::update::TV_KIT;
    use serde_json::{json, Value};

    fn example() -> Value {
        let asset = |name: &str| {
            json!({
                "name":name, "size":1024,
                "browser_download_url":format!("https://github.com/{REPO}/releases/download/v0.3.10/{name}")
            })
        };
        json!({
            "tag_name":"v0.3.10", "body":"Changes", "name":"Plex Offline 0.3.10",
            "assets":[asset("plex-offline.exe"), asset(TV_KIT), asset(SUMS),
                      asset("plex-offline-arm64-v8a.apk"), asset("plex-offline-x86_64.apk")]
        })
    }

    fn select(
        value: Value,
        target: Target,
        version: &str,
    ) -> Result<(ReleaseInfo, Option<Package>)> {
        serde_json::from_value::<Release>(value)?.select(target, version, true)
    }

    fn candidate(tag: &str) -> Release {
        let mut r: Release = serde_json::from_value(example()).unwrap();
        r.prerelease = true;
        r.tag_name = tag.into();
        for asset in &mut r.assets {
            asset.url = asset.url.replace("v0.3.10", tag);
        }
        r
    }

    #[test]
    fn android_release_candidate_uses_real_tag_but_numeric_installer_version() -> Result<()> {
        let tag = "android-v0.4.7-rc1";
        let lookup =
            |target, current: &str| select_prerelease(vec![candidate(tag)], target, current, true);
        for target in [Target::Android, Target::AndroidPreview] {
            if target.asset_name().is_none() {
                continue;
            }
            let (info, package) = lookup(target, "0.4.6")?.unwrap();
            assert_eq!(info.version, "0.4.7");
            assert_eq!(info.tag, tag);
            assert_eq!(package.version, info.version);
            assert!(package.asset.url.contains("/android-v0.4.7-rc1/"));
            for installed in ["0.4.7", "0.4.8"] {
                assert!(lookup(target, installed)?.is_none());
            }
        }
        for target in [Target::Windows, Target::Samsung, Target::Unsupported] {
            assert!(lookup(target, "0.4.6")?.is_none());
        }
        Ok(())
    }

    #[test]
    fn prereleases_require_an_explicit_flag_safe_tag_and_compatible_asset() -> Result<()> {
        let mut stable = candidate("v0.5.0");
        stable.prerelease = false;
        let mut draft = candidate("v0.6.0-rc1");
        draft.draft = true;
        let mut other_target = candidate("v0.4.12");
        other_target.assets.retain(|a| a.name != TV_KIT);
        let mut releases = vec![stable, draft, other_target];
        for tag in [
            "v0.4.13-",
            "v1.2.3-../x",
            "v1.2.3-rc#1",
            "v01.2.3",
            "v1.2.3-rc..1",
        ] {
            releases.push(candidate(tag));
        }
        assert!(select_prerelease(releases, Target::Samsung, "0.4.6", true)?.is_none());
        let mut later = candidate("v0.4.10-rc.2");
        later.published_at = Some("2026-12-30T10:00:00Z".into());
        let mut earlier = candidate("v0.4.10-rc.1");
        earlier.published_at = Some("2026-12-29T10:00:00Z".into());
        let releases = vec![
            candidate("v0.4.8"),
            earlier,
            later,
            candidate("v0.4.9-beta"),
        ];
        let (info, _) = select_prerelease(releases, Target::Samsung, "0.4.6", true)?.unwrap();
        assert_eq!(info.tag, "v0.4.10-rc.2");
        Ok(())
    }

    #[test]
    fn prerelease_uses_the_same_url_size_and_checksum_requirements() {
        let invalid =
            |r| assert!(select_prerelease(vec![r], Target::Samsung, "0.4.6", true).is_err());
        let mut no_sums = candidate("v0.4.9");
        no_sums.assets.retain(|a| a.name != SUMS);
        invalid(no_sums);
        for i in [1, 2] {
            let mut moved = candidate("v0.4.9-rc1");
            moved.assets[i].url = moved.assets[i].url.replace("-rc1", "-rc2");
            invalid(moved);
            let mut empty = candidate("v0.4.9");
            empty.assets[i].size = 0;
            invalid(empty);
            let mut duplicate = candidate("v0.4.9");
            duplicate.assets.push(duplicate.assets[i].clone());
            invalid(duplicate);
        }
    }

    #[test]
    fn targets_require_the_exact_asset_and_a_newer_tag() {
        for target in [
            Target::Windows,
            Target::Samsung,
            Target::Android,
            Target::AndroidPreview,
        ] {
            let Some(name) = target.asset_name() else {
                continue;
            };
            let (info, package) = select(example(), target, "0.3.9").unwrap();
            assert_eq!(info.asset.as_deref(), Some(name));
            assert_eq!(
                info.url,
                format!("https://github.com/{REPO}/releases/tag/v0.3.10")
            );
            assert_eq!(package.unwrap().asset.name, name);
            for current in ["0.3.10", "0.4.0"] {
                assert!(select(example(), target, current).unwrap().1.is_none());
            }
        }
        let mut missing = example();
        missing["assets"].as_array_mut().unwrap().remove(1);
        let (info, package) = select(missing, Target::Samsung, "0.1.0").unwrap();
        assert!(info.asset.is_none() && package.is_none());
    }

    #[test]
    fn reject_nonrelease_metadata_and_ambiguous_packages() {
        let invalid = |value| assert!(select(value, Target::Samsung, "0.1.0").is_err());
        for tag in [
            "v0.4.1-alpha",
            "v1.2.3+../../x",
            "v1.2.03",
            "v1.0",
            "v9.9.9/extra",
        ] {
            let mut release = example();
            release["tag_name"] = json!(tag);
            invalid(release);
        }
        for flag in ["draft", "prerelease"] {
            let mut release = example();
            release[flag] = json!(true);
            invalid(release);
        }
        let mut no_sums = example();
        no_sums["assets"].as_array_mut().unwrap().remove(2);
        invalid(no_sums);
        for index in [1, 2] {
            let mut release = example();
            release["assets"][index]["browser_download_url"] = json!("https://example.com/other");
            invalid(release);
            let mut release = example();
            release["assets"][index]["size"] = json!(MAX_PACKAGE + 1);
            invalid(release);
            let mut release = example();
            let copy = release["assets"][index].clone();
            release["assets"].as_array_mut().unwrap().push(copy);
            invalid(release);
        }
    }

    #[test]
    fn checksums_require_a_single_exact_name() {
        let h = "a".repeat(64);
        let g = "B".repeat(64);
        let sums = format!("{h}  plex-offline.exe\n{g} *{TV_KIT}\r\nzz  short\n");
        assert_eq!(sha256_for(&sums, "plex-offline.exe"), Some(h));
        assert_eq!(sha256_for(&sums, TV_KIT), Some("b".repeat(64)));
        assert_eq!(sha256_for(&sums, "plex-offline"), None);
        assert_eq!(sha256_for(&sums, "short"), None);
        assert_eq!(sha256_for(&sums.repeat(2), TV_KIT), None);
    }
}
