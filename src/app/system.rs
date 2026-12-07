//! OS integration: single instance, autostart, logging, free disk space.
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// Name of the per-user single-instance mutex.
pub const SINGLETON_NAME: &str = "Local\\PlexOfflineSingleton";
/// Registry value name under HKCU\...\Run.
const RUN_VALUE: &str = "PlexOffline";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
/// File in data_dir holding the UI URL of the running instance.
const INSTANCE_FILE: &str = "instance-url.txt";

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Free bytes (available to the current user) on the volume containing `path`.
/// `path` does not need to exist; the closest existing ancestor is used.
#[cfg(windows)]
pub fn free_space(path: &Path) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut p: PathBuf = path.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    let w = wide(&p.to_string_lossy());
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: valid NUL-terminated wide string and valid out pointers.
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) };
    (ok != 0).then_some(avail)
}
#[cfg(not(windows))]
pub fn free_space(_path: &Path) -> Option<u64> {
    None
}

/// Enable/disable start with Windows (HKCU Run key). The current exe path is written with
/// `--autostart` so the app starts quietly (no browser window).
#[cfg(windows)]
pub fn set_autostart(enabled: bool) -> Result<()> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::*;
    let key_name = wide(RUN_KEY);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: plain Win32 registry calls with valid buffers; key closed below.
    unsafe {
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key_name.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_QUERY_VALUE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        );
        if rc != ERROR_SUCCESS {
            bail!("RegCreateKeyExW failed: {rc}");
        }
        let name = wide(RUN_VALUE);
        let rc = if enabled {
            let exe = std::env::current_exe().context("current_exe")?;
            let cmd = format!("\"{}\" --autostart", exe.display());
            let data = wide(&cmd);
            RegSetValueExW(
                hkey,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                (data.len() * 2) as u32,
            )
        } else {
            match RegDeleteValueW(hkey, name.as_ptr()) {
                ERROR_FILE_NOT_FOUND => ERROR_SUCCESS,
                rc => rc,
            }
        };
        RegCloseKey(hkey);
        if rc != ERROR_SUCCESS {
            bail!("registry update failed: {rc}");
        }
    }
    Ok(())
}
#[cfg(not(windows))]
pub fn set_autostart(_enabled: bool) -> Result<()> {
    Ok(())
}

/// Holds the single-instance mutex for the lifetime of the process.
pub struct InstanceGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    url_file: PathBuf,
}

// The raw handle is only closed on drop; safe to move between threads.
unsafe impl Send for InstanceGuard {}

impl InstanceGuard {
    /// Remember the UI URL so a second launch can open it.
    pub fn publish_url(&self, url: &str) {
        if let Err(e) = std::fs::write(&self.url_file, url) {
            tracing::warn!("cannot write {}: {e}", self.url_file.display());
        }
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.url_file);
        #[cfg(windows)]
        // SAFETY: handle came from CreateMutexW and is closed once.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

/// Try to become the single running instance for `data_dir`.
/// Returns `Ok(Err(url))` if another instance runs (with its UI URL if known).
/// `mutex_name` is normally [`SINGLETON_NAME`]; a custom data dir uses a suffixed name so a
/// test instance can run next to the real one.
#[cfg(windows)]
pub fn single_instance(
    mutex_name: &str,
    data_dir: &Path,
) -> Result<std::result::Result<InstanceGuard, Option<String>>> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let url_file = data_dir.join(INSTANCE_FILE);
    let name = wide(mutex_name);
    // SAFETY: valid NUL-terminated name.
    let (handle, err) = unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        (h, GetLastError())
    };
    if handle.is_null() {
        bail!("CreateMutexW failed: {err}");
    }
    if err == ERROR_ALREADY_EXISTS {
        // SAFETY: we own this handle reference.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
        let url = std::fs::read_to_string(&url_file)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        return Ok(Err(url));
    }
    Ok(Ok(InstanceGuard { handle, url_file }))
}
#[cfg(not(windows))]
pub fn single_instance(
    _mutex_name: &str,
    data_dir: &Path,
) -> Result<std::result::Result<InstanceGuard, Option<String>>> {
    Ok(Ok(InstanceGuard {
        url_file: data_dir.join(INSTANCE_FILE),
    }))
}

/// Logging: stdout + daily rolling file `plex-offline.YYYY-MM-DD.log` in `log_dir` (7 kept).
/// Level from `RUST_LOG`, default `info`. Keep the returned guard alive until exit.
pub fn init_logging(log_dir: &Path) -> Result<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::{fmt, EnvFilter};
    std::fs::create_dir_all(log_dir)?;
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("plex-offline")
        .filename_suffix("log")
        .max_log_files(7)
        .build(log_dir)
        .context("log appender")?;
    let (file_writer, guard) = tracing_appender::non_blocking(appender);
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,hyper=warn,reqwest=warn"));
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stdout))
        .with(fmt::layer().with_ansi(false).with_writer(file_writer))
        .try_init()
        .ok();
    Ok(guard)
}

/// Whether the system should be kept awake right now.
pub fn should_keep_awake(app: &crate::app::App) -> bool {
    app.settings().prevent_sleep_while_downloading
        && app
            .db
            .downloads()
            .map(|d| {
                d.iter()
                    .any(|d| d.state == crate::model::DownloadState::Downloading)
            })
            .unwrap_or(false)
}

/// Keep the PC from sleeping while downloads run. Execution state is per thread, so this
/// owns a dedicated thread that re-evaluates every few seconds and exits on shutdown.
pub fn spawn_keep_awake(app: std::sync::Arc<crate::app::App>) {
    let spawned = std::thread::Builder::new()
        .name("keep-awake".into())
        .spawn(move || {
            let mut awake = false;
            while !app.shutdown.is_cancelled() {
                let want = should_keep_awake(&app);
                if want != awake {
                    set_keep_awake(want);
                    tracing::info!("keep awake while downloading: {want}");
                    awake = want;
                }
                for _ in 0..10 {
                    if app.shutdown.is_cancelled() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
            }
            if awake {
                set_keep_awake(false);
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("keep-awake thread: {e}");
    }
}

#[cfg(windows)]
fn set_keep_awake(on: bool) {
    use windows_sys::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
    };
    let flags = if on {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    // SAFETY: plain flag call affecting only this thread's execution state.
    unsafe { SetThreadExecutionState(flags) };
}
#[cfg(not(windows))]
fn set_keep_awake(_on: bool) {}

/// Show the native "choose folder" dialog. Returns None when cancelled. Blocks until closed;
/// call from a blocking thread (it initialises COM for that thread).
#[cfg(windows)]
pub fn pick_folder(initial: Option<&str>, title: &str) -> anyhow::Result<Option<String>> {
    use windows::core::HSTRING;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM,
        FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };
    const ERROR_CANCELLED_HR: u32 = 0x8007_04C7;
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balanced with the successful CoInitializeEx on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }
    // SAFETY: standard COM usage on this thread; every interface is released by Drop.
    unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok());
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let opts = dlg.GetOptions()?;
        dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)?;
        dlg.SetTitle(&HSTRING::from(title))?;
        if let Some(init) = initial.filter(|p| std::path::Path::new(p).is_dir()) {
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(init), None) {
                let _ = dlg.SetFolder(&item);
            }
        }
        if let Err(e) = dlg.Show(None) {
            if e.code().0 as u32 == ERROR_CANCELLED_HR {
                return Ok(None);
            }
            return Err(e.into());
        }
        let item = dlg.GetResult()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = p.to_string();
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(Some(path?))
    }
}
#[cfg(not(windows))]
pub fn pick_folder(_initial: Option<&str>, _title: &str) -> anyhow::Result<Option<String>> {
    anyhow::bail!("folder picker is only available on Windows")
}

#[cfg(test)]
mod tests {
    #[test]
    fn free_space_of_temp_dir() {
        let d = std::env::temp_dir();
        if cfg!(windows) {
            assert!(super::free_space(&d.join("does/not/exist")).unwrap() > 0);
        }
    }
}
