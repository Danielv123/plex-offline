//! A native TPK needs the owner's author certificate. The TV prepares the
//! complete laptop kit and never claims that saving it installed the update.
use crate::catalog::{Action, Page, Row, size};
use plex_offline_core::app::update::{Channel, UpdateState, UpdateStatus};

pub fn rows(s: &UpdateStatus, writable: bool) -> Vec<Row> {
    let installed = format!("Installed {}", s.current);
    let testing = s.channel == Channel::Prerelease;
    let (release, available) = if testing {
        (s.prerelease.as_ref(), s.prerelease.is_some())
    } else {
        (s.latest.as_ref(), s.available)
    };
    let version = release.map_or("", |r| {
        if testing {
            r.tag.as_str()
        } else {
            r.version.as_str()
        }
    });
    let summary = match s.state {
        UpdateState::Checking => "Checking GitHub…".into(),
        UpdateState::Downloading => format!("Downloading {version}"),
        UpdateState::KitSaved => format!("Version {version} saved to USB"),
        UpdateState::Failed => "Try again".into(),
        _ if testing && available => format!("Prerelease {version} available"),
        _ if testing => "No newer prerelease for this TV".into(),
        _ if available => format!("Version {version} available"),
        _ if release.is_some_and(|r| r.asset.is_none()) => {
            format!("No TV kit in release {version}")
        }
        _ if release.is_some() => "Up to date".into(),
        _ => "Check for updates".into(),
    };
    let note = if testing && !s.state.busy() {
        format!("{installed}  ·  Check for stable updates")
    } else if s.state.busy() || release.is_none() {
        installed
    } else {
        format!("{installed}  ·  Check for updates")
    };
    let description = if s.state == UpdateState::KitSaved {
        "On a Linux laptop, extract the ZIP from Plex Offline TV. Run bash install-tv.sh with the same signing certificate."
    } else if let Some(message) = s.error.as_deref() {
        message
    } else if s.state == UpdateState::Downloading {
        "Keep the USB drive connected while the TV downloads and verifies the kit."
    } else if available {
        "Save the kit to USB. Finish the update on a Linux laptop with TizenForge and the same signing certificate."
    } else {
        ""
    };
    let mut rows = vec![Row::new(summary, note, Action::CheckUpdates).describe(description)];
    if s.state == UpdateState::Downloading {
        let done = size(s.bytes_done as i64);
        let total = s.bytes_total.unwrap_or(0);
        let label = if total > 0 {
            rows[0].progress = (s.bytes_done as f32 / total as f32).min(1.);
            format!("{done} of {}", size(total as i64))
        } else {
            done
        };
        rows.push(Row::new("Cancel download", label, Action::CancelUpdate));
    } else if available && s.state != UpdateState::KitSaved && !s.state.busy() {
        if writable {
            let size = release
                .and_then(|r| r.size)
                .map(|b| size(b as i64))
                .unwrap_or_default();
            let (label, action) = if let Some(p) = release.filter(|_| testing) {
                (
                    "Save prerelease kit to USB",
                    Action::SavePrerelease(p.tag.clone()),
                )
            } else {
                ("Save update kit to USB", Action::SaveUpdate)
            };
            rows.push(Row::new(label, size, action)
                .describe("The ZIP goes in Plex Offline TV on the selected drive. Use the included installer on a Linux laptop."));
        } else {
            rows.push(Row::new(
                "Choose USB drive",
                "A writable drive is required",
                Action::Open(Page::Drives),
            ));
        }
    }
    if !s.state.busy() {
        rows.push(Row::new(
            "Check for prereleases",
            "",
            Action::CheckPrereleases,
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use plex_offline_core::app::update::{ReleaseInfo, Target};

    #[test]
    fn available_offline_and_finished_update_actions() {
        let mut status = UpdateStatus {
            current: "0.3.0".into(),
            target: Target::Samsung,
            latest: Some(ReleaseInfo {
                tag: "v0.3.12".into(),
                version: "0.3.12".into(),
                asset: None,
                name: "Plex Offline".into(),
                size: Some(32 * 1024 * 1024),
                notes: String::new(),
                published_at: None,
                url: "https://github.com/Danielv123/plex-offline/releases/tag/v0.3.12".into(),
            }),
            ..Default::default()
        };
        let missing = rows(&status, true);
        assert!(missing[0].title.contains("No TV kit"));
        assert!(matches!(missing[1].action, Action::CheckPrereleases));
        status.latest.as_mut().unwrap().asset = Some(plex_offline_core::app::update::TV_KIT.into());
        status.available = true;
        assert!(matches!(
            rows(&status, false)[1].action,
            Action::Open(Page::Drives)
        ));
        assert!(matches!(rows(&status, true)[1].action, Action::SaveUpdate));
        status.channel = Channel::Prerelease;
        let empty = rows(&status, true);
        assert!(empty[0].title.contains("No newer prerelease"));
        assert!(matches!(empty[1].action, Action::CheckPrereleases));
        status.prerelease = status.latest.clone();
        status.prerelease.as_mut().unwrap().tag = "v0.3.12-rc1".into();
        let offer = rows(&status, true);
        assert!(offer[0].title.contains("v0.3.12-rc1"));
        assert!(matches!(&offer[1].action, Action::SavePrerelease(tag) if tag == "v0.3.12-rc1"));
        status.channel = Channel::Stable;
        status.state = UpdateState::Downloading;
        status.bytes_done = 100;
        status.bytes_total = Some(400);
        let progress = rows(&status, true);
        assert_eq!(progress[0].progress, 0.25);
        assert!(matches!(progress[1].action, Action::CancelUpdate));
        status.state = UpdateState::KitSaved;
        let saved = rows(&status, true);
        assert!(saved[0].title.contains("saved to USB"));
        assert!(saved[0].description.contains("install-tv.sh"));
        assert!(!saved.iter().any(|r| matches!(r.action, Action::SaveUpdate)));
        status.state = UpdateState::Failed;
        status.error = Some("No connection".into());
        status.available = false;
        status.latest = None;
        let offline = rows(&status, false);
        assert_eq!(offline[0].description, "No connection");
        assert!(matches!(offline[0].action, Action::CheckUpdates));
        assert!(matches!(offline[1].action, Action::CheckPrereleases));
    }
}
