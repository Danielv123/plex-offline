//! Read-only access to individual videos exported by the Android app.
//! These are never Plex items and never participate in Plex sync or cleanup.
use crate::storage::Drive;
use anyhow::{Result, ensure};
use plex_offline_core::db::Db;
use std::path::{Path, PathBuf};

pub const FOLDER: &str = "Plex Videos";

#[derive(Clone, Debug, PartialEq)]
pub struct Video {
    pub drive: PathBuf,
    pub path: PathBuf,
    pub title: String,
    pub size: i64,
    pub id: String,
    pub position: i64,
}

fn parse(name: &str) -> Option<(&str, &str)> {
    let (stem, ext) = name.rsplit_once('.')?;
    if !matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "mkv" | "webm" | "mov"
    ) {
        return None;
    }
    // Some Android document providers append a number on repeated exports.
    let stem = stem
        .rsplit_once(" (")
        .and_then(|(s, suffix)| {
            suffix.strip_suffix(')')?.parse::<u32>().ok()?;
            Some(s)
        })
        .unwrap_or(stem);
    let (title, id) = stem.strip_suffix(']')?.rsplit_once('[')?;
    if !crate::youtube::valid_id(id) {
        return None;
    }
    let title = title.trim();
    Some((if title.is_empty() { id } else { title }, id))
}

fn regular(dir: &Path, path: &Path) -> Option<i64> {
    if path.parent()? != dir || !dir.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let file = path.symlink_metadata().ok()?;
    if !file.is_file() || file.len() == 0 || path.canonicalize().ok()? != path {
        return None;
    }
    file.len().try_into().ok()
}

pub fn list(db: &Db, drives: &[Drive]) -> Result<Vec<Video>> {
    let mut videos = vec![];
    for drive in drives {
        let dir = drive.root.join(FOLDER);
        if !dir.symlink_metadata().is_ok_and(|d| d.is_dir()) {
            continue;
        }
        let Ok(entries) = dir.read_dir() else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some((title, id)) = path.file_name().and_then(|n| n.to_str()).and_then(parse)
            else {
                continue;
            };
            let Some(size) = regular(&dir, &path) else {
                continue;
            };
            let key = format!("usb-video.{id}.{size}");
            let legacy = db
                .kv_get(&key)?
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                .max(0);
            let position = crate::youtube::history::resume(db, id)?.unwrap_or(legacy);
            videos.push(Video {
                drive: drive.root.clone(),
                title: title.to_owned(),
                id: id.to_owned(),
                path,
                position,
                size,
            });
        }
    }
    videos.sort_by_cached_key(|v| v.title.to_lowercase());
    Ok(videos)
}

impl Video {
    pub fn check(&self, drives: &[Drive]) -> Result<()> {
        ensure!(
            drives.iter().any(|d| d.root == self.drive)
                && regular(&self.drive.join(FOLDER), &self.path) == Some(self.size),
            "Reconnect the USB drive or refresh the video list"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn exported_names_include_a_single_valid_id() {
        for name in [
            "Example [-A1_b2C3d4E].mp4",
            "Example [-A1_b2C3d4E] (1).webm",
        ] {
            assert_eq!(parse(name), Some(("Example", "-A1_b2C3d4E")));
        }
        assert_eq!(
            parse("[4e4740c1-ff].MKV"),
            Some(("4e4740c1-ff", "4e4740c1-ff"))
        );
        for name in [
            "[a..aaaaab01].mp4",
            "Private.mp4",
            "[4e4740c1-ff].mp4.part",
            "[short].mov",
        ] {
            assert!(parse(name).is_none());
        }
    }

    #[test]
    fn only_direct_exported_files_and_no_plex_history() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = Db::open_in_memory()?;
        crate::youtube::init(&db)?;
        let folder = root.path().join(FOLDER);
        let volume = [Drive {
            root: root.path().to_owned(),
            writable: false,
            free: None,
        }];
        assert!(list(&db, &volume)?.is_empty());
        assert!(!folder.exists());
        fs::create_dir(&folder)?;
        let file = folder.join("Offline test pattern [4e4740c1-ff].mp4");
        fs::write(&file, "synthetic")?;
        fs::write(folder.join("unrelated.mp4"), "other")?;
        fs::write(root.path().join("[4e4740c1-ff].mp4"), "outside")?;
        std::os::unix::fs::symlink(&file, folder.join("link [4e4740c1-ff].mp4"))?;
        let mut all = list(&db, &volume)?;
        assert_eq!(all.len(), 1);
        let v = all.pop().unwrap();
        assert_eq!(v.title, "Offline test pattern");
        assert!(v.check(&[]).is_err());
        v.check(&volume)?;
        db.kv_set(&format!("usb-video.{}.{}", v.id, v.size), "8321")?;
        assert_eq!(list(&db, &volume)?[0].position, 8321);
        let clip = crate::youtube::Clip::from_id(&v.id)?;
        crate::youtube::history::record(&db, &clip, 12500, 30000, false)?;
        assert_eq!(list(&db, &volume)?[0].position, 12500);
        crate::youtube::history::record(&db, &clip, 30000, 30000, true)?;
        assert_eq!(list(&db, &volume)?[0].position, 0);
        assert!(db.local_items()?.is_empty() && db.downloads()?.is_empty());
        fs::write(&file, "changed length")?;
        assert!(v.check(&volume).is_err());
        Ok(())
    }
}
