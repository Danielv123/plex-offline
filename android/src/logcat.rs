//! Logging on Android: logcat (tag `PlexOffline`) plus the same daily rolling file as desktop
//! (`<data>/logs/plex-offline.YYYY-MM-DD.log`, shown by "Copy diagnostics").
use std::io::Write;
use std::path::Path;
use tracing_subscriber::fmt::MakeWriter;

#[cfg(target_os = "android")]
mod sys {
    use std::os::raw::{c_char, c_int};
    #[link(name = "log")]
    extern "C" {
        pub fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }
}

/// One log line, written to logcat when dropped.
pub struct Line {
    prio: i32,
    buf: Vec<u8>,
}

impl Write for Line {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        let text = String::from_utf8_lossy(&self.buf);
        let text = text.trim_end();
        if text.is_empty() {
            return;
        }
        #[cfg(target_os = "android")]
        {
            let tag = c"PlexOffline";
            if let Ok(t) = std::ffi::CString::new(text.replace('\0', " ")) {
                // SAFETY: valid NUL-terminated strings for the duration of the call.
                unsafe { sys::__android_log_write(self.prio, tag.as_ptr(), t.as_ptr()) };
            }
        }
        #[cfg(not(target_os = "android"))]
        eprintln!("[{}] {text}", self.prio);
    }
}

pub struct Logcat;

impl<'a> MakeWriter<'a> for Logcat {
    type Writer = Line;
    fn make_writer(&'a self) -> Line {
        Line { prio: 4, buf: Vec::new() }
    }
    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Line {
        use tracing::Level;
        let prio = match *meta.level() {
            Level::ERROR => 6,
            Level::WARN => 5,
            Level::INFO => 4,
            Level::DEBUG => 3,
            Level::TRACE => 2,
        };
        Line { prio, buf: Vec::new() }
    }
}

/// Install the global subscriber. Returns the file writer guard (keep it alive).
pub fn init(log_dir: &Path) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::{fmt, EnvFilter};
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,hyper=warn,reqwest=warn"));
    let file = std::fs::create_dir_all(log_dir).ok().and_then(|_| {
        tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("plex-offline")
            .filename_suffix("log")
            .max_log_files(7)
            .build(log_dir)
            .ok()
    });
    let (file_layer, guard) = match file {
        Some(a) => {
            let (w, g) = tracing_appender::non_blocking(a);
            (Some(fmt::layer().with_ansi(false).with_writer(w)), Some(g))
        }
        None => (None, None),
    };
    tracing_subscriber::registry()
        .with(filter)
        .with(
            fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_target(false)
                .with_writer(Logcat),
        )
        .with(file_layer)
        .try_init()
        .ok();
    std::panic::set_hook(Box::new(|info| {
        tracing::error!("panic: {info}");
    }));
    guard
}
