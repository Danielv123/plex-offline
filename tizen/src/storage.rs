//! A mount path is not a drive identity. Only an explicit remote action may
//! create the media folder. A replacement disk must never inherit the queue.
use anyhow::{Context, Result, ensure};
use plex_offline_core::db::Db;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tizenforge_system::{StorageManager, StorageState, StorageType};

const FOLDER: &str = "Plex Offline TV";
const MARKER: &str = ".plex-offline-volume";

#[derive(Clone, Debug, PartialEq)]
pub struct Drive {
    pub root: PathBuf,
    pub free: Option<u64>,
    pub writable: bool,
}

pub fn drives() -> Result<Vec<Drive>> {
    let mut volumes = Vec::new();
    for disk in StorageManager::storages()? {
        if disk.kind == StorageType::External
            && matches!(
                disk.state,
                StorageState::Mounted | StorageState::MountedReadOnly
            )
            && let Ok(root) = disk.root_directory.canonicalize()
            && root.parent().is_some()
            && root.is_dir()
            && root.to_str().is_some()
        {
            volumes.push(Drive {
                root,
                free: disk.available_space().ok(),
                writable: disk.state == StorageState::Mounted,
            });
        }
    }
    volumes.sort_by(|a, b| a.root.cmp(&b.root));
    Ok(volumes)
}

fn matches_disk(dir: &Path, id: &str) -> bool {
    let marker = dir.join(MARKER);
    let mut contents = String::new();
    dir.symlink_metadata().is_ok_and(|m| m.is_dir())
        && marker
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == id.len() as u64)
        && fs::File::open(marker)
            .and_then(|f| f.take(256).read_to_string(&mut contents))
            .is_ok()
        && contents == id
}

pub fn active<'a>(db: &Db, volumes: &'a [Drive]) -> Result<Option<&'a Drive>> {
    let path = PathBuf::from(db.settings()?.media_dir);
    let id = db.client_id()?;
    Ok(volumes
        .iter()
        .find(|d| d.root.join(FOLDER) == path && matches_disk(&path, &id)))
}

pub fn update_drive(db: &Db, volumes: &[Drive]) -> Result<PathBuf> {
    let drive = active(db, volumes)?.context("Connect the selected USB drive")?;
    ensure!(drive.writable, "USB drive is read-only");
    Ok(drive.root.join(FOLDER))
}

pub fn select(db: &Db, wanted: &Path, volumes: &[Drive]) -> Result<()> {
    let disk = volumes
        .iter()
        .find(|d| d.root == wanted)
        .context("Reconnect this USB drive")?;
    ensure!(disk.writable, "USB drive is read-only");
    let dir = disk.root.join(FOLDER);
    let mut settings = db.settings()?;
    let id = db.client_id()?;
    let paired = matches_disk(&dir, &id);
    if !settings.media_dir.is_empty()
        && (!db.downloads()?.is_empty() || crate::youtube::queue::has_jobs(db)?)
    {
        ensure!(
            Path::new(&settings.media_dir) == dir && paired,
            "Reconnect the original drive to the same USB port"
        );
    }
    if !paired {
        // Refuse to adopt an unknown folder, including an existing symlink.
        fs::create_dir(&dir).context("Cannot create a new Plex Offline TV folder on this drive")?;
        let mut marker = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(MARKER))?;
        marker.write_all(id.as_bytes())?;
        marker.sync_all()?;
    }
    settings.media_dir = dir.to_str().context("Invalid USB path")?.into();
    db.save_settings(&settings)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_at_the_same_mount_does_not_inherit_a_queue() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let db = Db::open_in_memory()?;
        let disk = Drive {
            root: folder.path().to_owned(),
            free: None,
            writable: true,
        };
        let disks = [disk.clone()];
        assert!(active(&db, &disks)?.is_none());
        assert!(select(&db, &disk.root, &[]).is_err());
        select(&db, &disk.root, &disks)?;
        assert_eq!(active(&db, &disks)?, Some(&disk));
        assert_eq!(update_drive(&db, &disks)?, disk.root.join(FOLDER));
        assert!(update_drive(&db, &[]).is_err());
        assert!(
            update_drive(
                &db,
                &[Drive {
                    writable: false,
                    ..disk.clone()
                }]
            )
            .is_err()
        );
        assert!(active(&db, &[])?.is_none());
        let marker = disk.root.join(FOLDER).join(MARKER);
        fs::write(&marker, "another disk")?;
        assert!(active(&db, &disks)?.is_none());
        assert!(update_drive(&db, &disks).is_err());
        assert!(select(&db, &disk.root, &disks).is_err());
        assert_eq!(fs::read_to_string(marker)?, "another disk");
        Ok(())
    }

    #[test]
    fn never_claim_a_link_or_read_only_volume() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Db::open_in_memory()?;
        let mut disk = Drive {
            root: temp.path().to_owned(),
            free: None,
            writable: false,
        };
        assert!(select(&db, temp.path(), &[disk.clone()]).is_err());
        disk.writable = true;
        std::os::unix::fs::symlink(temp.path(), temp.path().join(FOLDER))?;
        assert!(select(&db, temp.path(), &[disk]).is_err());
        assert!(!temp.path().join(MARKER).exists());
        Ok(())
    }
}
