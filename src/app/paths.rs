//! Where things live on disk.
//!
//! Portable mode: if a folder named `data` exists next to the executable (or a file
//! `portable.txt`), everything is stored there. Otherwise %LOCALAPPDATA%\PlexOffline.
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Paths {
    /// Root data dir (db, logs, cache).
    pub data_dir: PathBuf,
    /// Directory containing the executable (where mpv-2.dll / libmpv-2.dll is looked up first).
    pub exe_dir: PathBuf,
    /// Platform-chosen cache dir (Android: the app cache dir). None = `data_dir/cache`.
    pub cache_override: Option<PathBuf>,
    /// Platform-chosen default media dir (Android: app-specific external storage).
    pub media_override: Option<PathBuf>,
}

impl Paths {
    pub fn detect() -> Paths {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let data_dir = if let Ok(d) = std::env::var("PLEX_OFFLINE_DATA") {
            PathBuf::from(d)
        } else if exe_dir.join("data").is_dir() || exe_dir.join("portable.txt").exists() {
            exe_dir.join("data")
        } else {
            dirs::data_local_dir()
                .unwrap_or_else(|| exe_dir.clone())
                .join("PlexOffline")
        };
        Paths {
            data_dir,
            exe_dir,
            cache_override: None,
            media_override: None,
        }
    }

    #[allow(dead_code)]
    pub fn for_dir(data_dir: PathBuf) -> Paths {
        Paths {
            exe_dir: data_dir.clone(),
            data_dir,
            cache_override: None,
            media_override: None,
        }
    }

    /// Mobile layout: everything chosen by the OS shell, no executable directory.
    pub fn for_mobile(data_dir: PathBuf, cache_dir: PathBuf, media_dir: PathBuf) -> Paths {
        Paths {
            exe_dir: data_dir.clone(),
            data_dir,
            cache_override: Some(cache_dir),
            media_override: Some(media_dir),
        }
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(self.cache_dir())?;
        std::fs::create_dir_all(self.log_dir())?;
        Ok(())
    }

    pub fn db_file(&self) -> PathBuf {
        self.data_dir.join("plex-offline.db")
    }
    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }
    /// Cached artwork etc.
    pub fn cache_dir(&self) -> PathBuf {
        if let Some(c) = &self.cache_override {
            return c.clone();
        }
        self.data_dir.join("cache")
    }
    /// Directory where the libmpv DLL may be installed if not next to the exe.
    pub fn lib_dir(&self) -> PathBuf {
        self.data_dir.join("lib")
    }
    pub fn default_media_dir(&self) -> PathBuf {
        if let Some(m) = &self.media_override {
            return m.clone();
        }
        if self.data_dir.starts_with(&self.exe_dir) {
            return self.data_dir.join("media");
        }
        dirs::video_dir()
            .unwrap_or_else(|| self.data_dir.clone())
            .join("Plex Offline")
    }
}
