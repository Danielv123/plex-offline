//! Minimal safe wrapper over the libmpv client API (client API 2.x), loaded at runtime with
//! `libloading` so the app has no link-time dependency on mpv.
//!
//! Struct layouts follow `mpv/client.h` (64-bit):
//! - `mpv_event { int event_id; int error; uint64_t reply_userdata; void *data; }`
//! - `mpv_event_property { const char *name; int format; void *data; }`
//! - `mpv_event_end_file { int reason; int error; int64_t playlist_entry_id;
//!    int64_t playlist_insert_id; int playlist_insert_num_entries; }`
//! - `mpv_event_log_message { const char *prefix; const char *level; const char *text; int log_level; }`
use anyhow::{anyhow, bail, Context, Result};
use libloading::Library;
use std::ffi::{c_char, c_double, c_int, c_ulong, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// DLL names shipped by the common Windows builds (shinchiro: libmpv-2.dll; others: mpv-2.dll).
pub const DLL_NAMES: [&str; 2] = ["libmpv-2.dll", "mpv-2.dll"];

// mpv_format
const FORMAT_NONE: c_int = 0;
const FORMAT_STRING: c_int = 1;
const FORMAT_FLAG: c_int = 3;
const FORMAT_INT64: c_int = 4;
const FORMAT_DOUBLE: c_int = 5;

// mpv_event_id
const EVENT_NONE: c_int = 0;
const EVENT_SHUTDOWN: c_int = 1;
const EVENT_LOG_MESSAGE: c_int = 2;
const EVENT_START_FILE: c_int = 6;
const EVENT_END_FILE: c_int = 7;
const EVENT_FILE_LOADED: c_int = 8;
const EVENT_SEEK: c_int = 20;
const EVENT_PLAYBACK_RESTART: c_int = 21;
const EVENT_PROPERTY_CHANGE: c_int = 22;

#[repr(C)]
struct RawEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct RawEventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct RawEventEndFile {
    reason: c_int,
    error: c_int,
    playlist_entry_id: i64,
    playlist_insert_id: i64,
    playlist_insert_num_entries: c_int,
}

#[repr(C)]
struct RawLogMessage {
    prefix: *const c_char,
    level: *const c_char,
    text: *const c_char,
    log_level: c_int,
}

type Handle = *mut c_void;

/// Function table of a loaded libmpv.
pub struct MpvLib {
    _lib: Library,
    pub path: PathBuf,
    pub api_version: u64,
    create: unsafe extern "C" fn() -> Handle,
    initialize: unsafe extern "C" fn(Handle) -> c_int,
    terminate_destroy: unsafe extern "C" fn(Handle),
    set_option_string: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    set_property_string: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    command: unsafe extern "C" fn(Handle, *mut *const c_char) -> c_int,
    command_async: unsafe extern "C" fn(Handle, u64, *mut *const c_char) -> c_int,
    get_property: unsafe extern "C" fn(Handle, *const c_char, c_int, *mut c_void) -> c_int,
    observe_property: unsafe extern "C" fn(Handle, u64, *const c_char, c_int) -> c_int,
    wait_event: unsafe extern "C" fn(Handle, c_double) -> *mut RawEvent,
    wakeup: unsafe extern "C" fn(Handle),
    free: unsafe extern "C" fn(*mut c_void),
    error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    request_log_messages: unsafe extern "C" fn(Handle, *const c_char) -> c_int,
}

impl std::fmt::Debug for MpvLib {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MpvLib")
            .field("path", &self.path)
            .field("api_version", &self.api_version)
            .finish()
    }
}

impl MpvLib {
    /// Load libmpv from an explicit path (or a bare DLL name, which uses the system search order).
    pub fn load(path: &Path) -> Result<Arc<MpvLib>> {
        // SAFETY: loading libmpv runs its DllMain, which has no unusual initialisation requirements.
        let lib =
            unsafe { Library::new(path) }.with_context(|| format!("loading {}", path.display()))?;
        macro_rules! sym {
            ($name:literal) => {
                // SAFETY: the symbol types match the declarations in mpv/client.h.
                *unsafe { lib.get(concat!($name, "\0").as_bytes()) }
                    .with_context(|| format!("symbol {}", $name))?
            };
        }
        let client_api_version: unsafe extern "C" fn() -> c_ulong = sym!("mpv_client_api_version");
        // SAFETY: plain function without arguments.
        let api_version = unsafe { client_api_version() } as u64;
        if api_version >> 16 != 2 {
            bail!(
                "unsupported libmpv client API version {}.{} (need 2.x)",
                api_version >> 16,
                api_version & 0xffff
            );
        }
        Ok(Arc::new(MpvLib {
            path: path.to_path_buf(),
            api_version,
            create: sym!("mpv_create"),
            initialize: sym!("mpv_initialize"),
            terminate_destroy: sym!("mpv_terminate_destroy"),
            set_option_string: sym!("mpv_set_option_string"),
            set_property_string: sym!("mpv_set_property_string"),
            command: sym!("mpv_command"),
            command_async: sym!("mpv_command_async"),
            get_property: sym!("mpv_get_property"),
            observe_property: sym!("mpv_observe_property"),
            wait_event: sym!("mpv_wait_event"),
            wakeup: sym!("mpv_wakeup"),
            free: sym!("mpv_free"),
            error_string: sym!("mpv_error_string"),
            request_log_messages: sym!("mpv_request_log_messages"),
            _lib: lib,
        }))
    }

    /// Try each candidate directory with each known DLL name, then the system search path.
    pub fn find(dirs: &[PathBuf]) -> Result<Arc<MpvLib>> {
        let mut errors = Vec::new();
        for dir in dirs {
            for name in DLL_NAMES {
                let p = dir.join(name);
                if p.is_file() {
                    match MpvLib::load(&p) {
                        Ok(l) => return Ok(l),
                        Err(e) => errors.push(format!("{e:#}")),
                    }
                }
            }
        }
        for name in DLL_NAMES {
            match MpvLib::load(Path::new(name)) {
                Ok(l) => return Ok(l),
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
        Err(anyhow!("libmpv not found ({})", errors.join("; ")))
    }

    fn err_str(&self, code: c_int) -> String {
        // SAFETY: mpv_error_string returns a static string for any code.
        unsafe { cstr_lossy((self.error_string)(code)) }.unwrap_or_else(|| format!("error {code}"))
    }
}

/// # Safety
/// `p` must be null or a valid NUL-terminated string.
unsafe fn cstr_lossy(p: *const c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        Some(CStr::from_ptr(p).to_string_lossy().into_owned())
    }
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| anyhow!("string contains NUL: {s:?}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    #[allow(dead_code)]
    String,
    Flag,
    #[allow(dead_code)]
    Int64,
    Double,
}

impl Format {
    fn raw(self) -> c_int {
        match self {
            Format::String => FORMAT_STRING,
            Format::Flag => FORMAT_FLAG,
            Format::Int64 => FORMAT_INT64,
            Format::Double => FORMAT_DOUBLE,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PropValue {
    /// Property unavailable (e.g. no file loaded).
    None,
    Str(String),
    Flag(bool),
    Int(i64),
    Double(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    Eof,
    Stop,
    Quit,
    Error,
    Redirect,
    Other(i32),
}

impl EndReason {
    fn from_raw(r: c_int) -> Self {
        match r {
            0 => EndReason::Eof,
            2 => EndReason::Stop,
            3 => EndReason::Quit,
            4 => EndReason::Error,
            5 => EndReason::Redirect,
            o => EndReason::Other(o),
        }
    }
}

/// An owned copy of an mpv event.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Timeout / nothing happened.
    None,
    Shutdown,
    Log {
        prefix: String,
        level: String,
        text: String,
    },
    StartFile,
    EndFile {
        reason: EndReason,
        error: Option<String>,
    },
    FileLoaded,
    Seek,
    PlaybackRestart,
    PropertyChange {
        id: u64,
        name: String,
        value: PropValue,
    },
    Other(i32),
}

/// One mpv instance. The client API is thread-safe, so commands may be issued from any thread,
/// but `wait_event` must only be called from one thread at a time (the session thread).
pub struct Mpv {
    lib: Arc<MpvLib>,
    h: Handle,
}

// SAFETY: the mpv client API is fully thread-safe for a given handle (except wait_event, which
// callers serialise by design: only the session thread calls it).
unsafe impl Send for Mpv {}
unsafe impl Sync for Mpv {}

impl Drop for Mpv {
    fn drop(&mut self) {
        // SAFETY: h was created by mpv_create and is destroyed exactly once.
        unsafe { (self.lib.terminate_destroy)(self.h) }
    }
}

impl Mpv {
    /// Create an uninitialised instance; set options, then call `initialize`.
    pub fn create(lib: &Arc<MpvLib>) -> Result<Mpv> {
        // SAFETY: no preconditions.
        let h = unsafe { (lib.create)() };
        if h.is_null() {
            bail!("mpv_create failed");
        }
        Ok(Mpv {
            lib: lib.clone(),
            h,
        })
    }

    fn check(&self, what: &str, code: c_int) -> Result<()> {
        if code < 0 {
            bail!("{what}: {}", self.lib.err_str(code));
        }
        Ok(())
    }

    pub fn set_option(&self, name: &str, value: &str) -> Result<()> {
        let (n, v) = (cstring(name)?, cstring(value)?);
        // SAFETY: valid handle and NUL-terminated strings.
        let r = unsafe { (self.lib.set_option_string)(self.h, n.as_ptr(), v.as_ptr()) };
        self.check(&format!("option {name}={value}"), r)
    }

    pub fn initialize(&self) -> Result<()> {
        // SAFETY: valid handle.
        let r = unsafe { (self.lib.initialize)(self.h) };
        self.check("mpv_initialize", r)
    }

    pub fn set_property(&self, name: &str, value: &str) -> Result<()> {
        let (n, v) = (cstring(name)?, cstring(value)?);
        // SAFETY: valid handle and NUL-terminated strings.
        let r = unsafe { (self.lib.set_property_string)(self.h, n.as_ptr(), v.as_ptr()) };
        self.check(&format!("property {name}={value}"), r)
    }

    /// Run a command given as an argument array (no quoting issues).
    pub fn command(&self, args: &[&str]) -> Result<()> {
        let owned: Vec<CString> = args.iter().map(|a| cstring(a)).collect::<Result<_>>()?;
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        // SAFETY: NULL-terminated array of valid strings that outlive the call.
        let r = unsafe { (self.lib.command)(self.h, ptrs.as_mut_ptr()) };
        self.check(&format!("command {args:?}"), r)
    }

    /// Run a command asynchronously (commands like `sub-add` then load on a worker thread instead
    /// of blocking playback). The result arrives as an event that we ignore.
    pub fn command_async(&self, reply_id: u64, args: &[&str]) -> Result<()> {
        let owned: Vec<CString> = args.iter().map(|a| cstring(a)).collect::<Result<_>>()?;
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        // SAFETY: NULL-terminated array of valid strings; mpv copies the arguments before returning.
        let r = unsafe { (self.lib.command_async)(self.h, reply_id, ptrs.as_mut_ptr()) };
        self.check(&format!("command {args:?}"), r)
    }

    pub fn get_f64(&self, name: &str) -> Option<f64> {
        let n = cstring(name).ok()?;
        let mut v: c_double = 0.0;
        // SAFETY: MPV_FORMAT_DOUBLE writes a double.
        let r = unsafe {
            (self.lib.get_property)(
                self.h,
                n.as_ptr(),
                FORMAT_DOUBLE,
                &mut v as *mut f64 as *mut c_void,
            )
        };
        (r >= 0).then_some(v)
    }

    pub fn get_i64(&self, name: &str) -> Option<i64> {
        let n = cstring(name).ok()?;
        let mut v: i64 = 0;
        // SAFETY: MPV_FORMAT_INT64 writes an int64_t.
        let r = unsafe {
            (self.lib.get_property)(
                self.h,
                n.as_ptr(),
                FORMAT_INT64,
                &mut v as *mut i64 as *mut c_void,
            )
        };
        (r >= 0).then_some(v)
    }

    #[allow(dead_code)]
    pub fn get_flag(&self, name: &str) -> Option<bool> {
        let n = cstring(name).ok()?;
        let mut v: c_int = 0;
        // SAFETY: MPV_FORMAT_FLAG writes an int.
        let r = unsafe {
            (self.lib.get_property)(
                self.h,
                n.as_ptr(),
                FORMAT_FLAG,
                &mut v as *mut c_int as *mut c_void,
            )
        };
        (r >= 0).then_some(v != 0)
    }

    pub fn get_string(&self, name: &str) -> Option<String> {
        let n = cstring(name).ok()?;
        let mut p: *mut c_char = std::ptr::null_mut();
        // SAFETY: MPV_FORMAT_STRING writes a char* that we must free with mpv_free.
        let r = unsafe {
            (self.lib.get_property)(
                self.h,
                n.as_ptr(),
                FORMAT_STRING,
                &mut p as *mut *mut c_char as *mut c_void,
            )
        };
        if r < 0 || p.is_null() {
            return None;
        }
        // SAFETY: p is a valid string allocated by mpv.
        let s = unsafe { cstr_lossy(p) };
        // SAFETY: p was allocated by mpv.
        unsafe { (self.lib.free)(p as *mut c_void) };
        s
    }

    pub fn observe(&self, id: u64, name: &str, format: Format) -> Result<()> {
        let n = cstring(name)?;
        // SAFETY: valid handle and string.
        let r = unsafe { (self.lib.observe_property)(self.h, id, n.as_ptr(), format.raw()) };
        self.check(&format!("observe {name}"), r)
    }

    pub fn request_log_messages(&self, level: &str) -> Result<()> {
        let l = cstring(level)?;
        // SAFETY: valid handle and string.
        let r = unsafe { (self.lib.request_log_messages)(self.h, l.as_ptr()) };
        self.check("request_log_messages", r)
    }

    /// Interrupt a concurrent `wait_event`.
    pub fn wakeup(&self) {
        // SAFETY: valid handle.
        unsafe { (self.lib.wakeup)(self.h) }
    }

    /// Wait for the next event (timeout in seconds). Only call from one thread.
    pub fn wait_event(&self, timeout: f64) -> Event {
        // SAFETY: valid handle; the returned event stays valid until the next wait_event call,
        // and we copy everything out before returning.
        unsafe {
            let ev = (self.lib.wait_event)(self.h, timeout);
            if ev.is_null() {
                return Event::None;
            }
            let ev = &*ev;
            match ev.event_id {
                EVENT_NONE => Event::None,
                EVENT_SHUTDOWN => Event::Shutdown,
                EVENT_START_FILE => Event::StartFile,
                EVENT_FILE_LOADED => Event::FileLoaded,
                EVENT_SEEK => Event::Seek,
                EVENT_PLAYBACK_RESTART => Event::PlaybackRestart,
                EVENT_END_FILE => {
                    if ev.data.is_null() {
                        return Event::EndFile {
                            reason: EndReason::Other(-1),
                            error: None,
                        };
                    }
                    let d = &*(ev.data as *const RawEventEndFile);
                    let reason = EndReason::from_raw(d.reason);
                    let error = (reason == EndReason::Error && d.error < 0)
                        .then(|| self.lib.err_str(d.error));
                    Event::EndFile { reason, error }
                }
                EVENT_LOG_MESSAGE => {
                    if ev.data.is_null() {
                        return Event::None;
                    }
                    let d = &*(ev.data as *const RawLogMessage);
                    Event::Log {
                        prefix: cstr_lossy(d.prefix).unwrap_or_default(),
                        level: cstr_lossy(d.level).unwrap_or_default(),
                        text: cstr_lossy(d.text)
                            .unwrap_or_default()
                            .trim_end()
                            .to_string(),
                    }
                }
                EVENT_PROPERTY_CHANGE => {
                    if ev.data.is_null() {
                        return Event::None;
                    }
                    let p = &*(ev.data as *const RawEventProperty);
                    let name = cstr_lossy(p.name).unwrap_or_default();
                    let value = if p.data.is_null() {
                        PropValue::None
                    } else {
                        match p.format {
                            FORMAT_NONE => PropValue::None,
                            FORMAT_STRING => PropValue::Str(
                                cstr_lossy(*(p.data as *const *const c_char)).unwrap_or_default(),
                            ),
                            FORMAT_FLAG => PropValue::Flag(*(p.data as *const c_int) != 0),
                            FORMAT_INT64 => PropValue::Int(*(p.data as *const i64)),
                            FORMAT_DOUBLE => PropValue::Double(*(p.data as *const f64)),
                            _ => PropValue::None,
                        }
                    };
                    Event::PropertyChange {
                        id: ev.reply_userdata,
                        name,
                        value,
                    }
                }
                other => Event::Other(other),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_layouts_match_client_h() {
        assert_eq!(std::mem::size_of::<RawEvent>(), 24);
        assert_eq!(std::mem::offset_of!(RawEvent, reply_userdata), 8);
        assert_eq!(std::mem::offset_of!(RawEvent, data), 16);
        assert_eq!(std::mem::size_of::<RawEventProperty>(), 24);
        assert_eq!(std::mem::offset_of!(RawEventProperty, format), 8);
        assert_eq!(std::mem::offset_of!(RawEventProperty, data), 16);
        assert_eq!(std::mem::offset_of!(RawEventEndFile, playlist_entry_id), 8);
        assert_eq!(
            std::mem::offset_of!(RawEventEndFile, playlist_insert_num_entries),
            24
        );
        assert_eq!(std::mem::offset_of!(RawLogMessage, log_level), 24);
    }
}
