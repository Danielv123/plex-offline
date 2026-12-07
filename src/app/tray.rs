//! System tray (runs the tao event loop on the main thread).
use crate::app::App;
use crate::web::adapters;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::run_return::EventLoopExtRunReturn;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

enum UserEvent {
    Tray(TrayIconEvent),
    Menu(MenuEvent),
}

/// Plex orange.
const ORANGE: [u8; 3] = [0xe5, 0xa0, 0x0d];

/// Draw the tray icon: an orange rounded square with a dark down-arrow into a tray line.
pub fn icon_rgba(size: u32) -> Vec<u8> {
    let s = size as f32;
    let mut px = vec![0u8; (size * size * 4) as usize];
    const SS: u32 = 4; // supersampling for anti-aliasing
    let inside_bg = |x: f32, y: f32| {
        let r = s * 0.22;
        let (cx, cy) = (x.clamp(r, s - r), y.clamp(r, s - r));
        (x - cx).powi(2) + (y - cy).powi(2) <= r * r
    };
    let inside_glyph = |x: f32, y: f32| {
        let (u, v) = (x / s, y / s);
        let shaft = (0.42..=0.58).contains(&u) && (0.16..=0.50).contains(&v);
        // arrow head: triangle pointing down, apex at v=0.70
        let head = v >= 0.44 && v <= 0.70 && (u - 0.5).abs() <= (0.70 - v) * 1.0;
        let tray = (0.20..=0.80).contains(&u) && (0.76..=0.85).contains(&v);
        shaft || head || tray
    };
    for py in 0..size {
        for pxl in 0..size {
            let (mut bg, mut fg) = (0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = pxl as f32 + (sx as f32 + 0.5) / SS as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SS as f32;
                    if inside_bg(x, y) {
                        bg += 1;
                        if inside_glyph(x, y) {
                            fg += 1;
                        }
                    }
                }
            }
            let n = (SS * SS) as f32;
            let a = bg as f32 / n;
            let g = if bg > 0 { fg as f32 / bg as f32 } else { 0.0 };
            let dark = [0x1f, 0x1f, 0x1f];
            let i = ((py * size + pxl) * 4) as usize;
            for c in 0..3 {
                px[i + c] = (ORANGE[c] as f32 * (1.0 - g) + dark[c] as f32 * g) as u8;
            }
            px[i + 3] = (a * 255.0) as u8;
        }
    }
    px
}

fn open_ui(url: &str, last: &mut Option<Instant>) {
    if last.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
        return;
    }
    *last = Some(Instant::now());
    if let Err(e) = open::that_detached(url) {
        tracing::warn!("cannot open browser: {e}");
    }
}

/// Run the tray event loop on the main thread. Returns when the user quits or
/// `app.shutdown` is cancelled elsewhere (e.g. Ctrl+C).
pub fn run(app: Arc<App>, rt: tokio::runtime::Handle, ui_url: String) -> anyhow::Result<()> {
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();

    let proxy = Mutex::new(event_loop.create_proxy());
    TrayIconEvent::set_event_handler(Some(move |e| {
        let _ = proxy.lock().unwrap().send_event(UserEvent::Tray(e));
    }));
    let proxy = Mutex::new(event_loop.create_proxy());
    MenuEvent::set_event_handler(Some(Arc::new(move |e| {
        let _ = proxy.lock().unwrap().send_event(UserEvent::Menu(e));
    })));

    let m_open = MenuItem::new("Open Plex Offline", true, None);
    let m_pause = MenuItem::new("Pause all downloads", true, None);
    let m_resume = MenuItem::new("Resume all downloads", true, None);
    let m_sync = MenuItem::new("Sync now", true, None);
    let m_folder = MenuItem::new("Open media folder", true, None);
    let m_quit = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &m_open,
        &PredefinedMenuItem::separator(),
        &m_pause,
        &m_resume,
        &m_sync,
        &m_folder,
        &PredefinedMenuItem::separator(),
        &m_quit,
    ])?;

    let icon = Icon::from_rgba(icon_rgba(32), 32, 32)?;
    let mut tray = None;
    let mut menu_holder = Some(menu);
    let mut last_open: Option<Instant> = None;
    let mut last_tip = String::new();

    event_loop.run_return(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_secs(2));
        if app.shutdown.is_cancelled() {
            clear_notify_target();
            tray.take();
            *control_flow = ControlFlow::Exit;
            return;
        }
        match event {
            Event::NewEvents(StartCause::Init) => {
                // Create the tray icon once the loop runs (required on some platforms).
                let menu = menu_holder.take().expect("menu");
                let build = |guid: Option<u128>| {
                    let mut b = TrayIconBuilder::new()
                        .with_menu(Box::new(menu.clone()))
                        .with_menu_on_left_click(false)
                        .with_tooltip("Plex Offline")
                        .with_icon(icon.clone());
                    if let Some(g) = guid {
                        b = b.with_guid(g);
                    }
                    b.build()
                };
                // A GUID lets us address the icon for notification balloons.
                let guid = tray_guid();
                let built = match build(Some(guid)) {
                    Ok(t) => Ok((t, true)),
                    Err(e) => {
                        tracing::warn!("tray icon with GUID failed ({e}); notifications disabled");
                        build(None).map(|t| (t, false))
                    }
                };
                match built {
                    Ok((t, with_guid)) => {
                        if with_guid {
                            set_notify_target(t.window_handle() as isize, guid);
                        }
                        // Set the real tooltip right away (Windows records the first one).
                        let speed = crate::web::live().map(|l| l.total_speed()).unwrap_or(0);
                        let tip = adapters::tray_status(&app, speed);
                        if !set_tip(&t, &tip) {
                            tracing::warn!("setting the tray tooltip failed");
                        }
                        last_tip = tip;
                        tray = Some(t);
                    }
                    Err(e) => {
                        tracing::error!("tray icon failed: {e}; running without tray until Ctrl+C");
                    }
                }
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                if let Some(t) = &tray {
                    let speed = crate::web::live().map(|l| l.total_speed()).unwrap_or(0);
                    let tip = adapters::tray_status(&app, speed);
                    if tip != last_tip {
                        set_tip(t, &tip);
                        last_tip = tip;
                    }
                }
            }
            Event::UserEvent(UserEvent::Tray(e)) => match e {
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => open_ui(&ui_url, &mut last_open),
                _ => {}
            },
            Event::UserEvent(UserEvent::Menu(e)) => {
                let id = e.id;
                if id == *m_open.id() {
                    last_open = None;
                    open_ui(&ui_url, &mut last_open);
                } else if id == *m_pause.id() {
                    let app = app.clone();
                    rt.spawn(async move {
                        match adapters::pause_all(&app) {
                            Ok(n) => app.notice("info", format!("Paused {n} downloads")),
                            Err(e) => tracing::warn!("pause all: {e:#}"),
                        }
                    });
                } else if id == *m_resume.id() {
                    let app = app.clone();
                    rt.spawn(async move {
                        match adapters::resume_all(&app) {
                            Ok(n) => app.notice("info", format!("Resumed {n} downloads")),
                            Err(e) => tracing::warn!("resume all: {e:#}"),
                        }
                    });
                } else if id == *m_sync.id() {
                    app.sync.trigger();
                    app.downloads.kick();
                    app.subs.kick();
                } else if id == *m_folder.id() {
                    // Off the UI thread: a sleeping network/USB drive can block for a long time.
                    let app = app.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = adapters::open_media_folder(&app) {
                            tracing::warn!("{e:#}");
                        }
                    });
                } else if id == *m_quit.id() {
                    clear_notify_target();
                    app.shutdown.cancel();
                    tray.take();
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Desktop notifications (balloons on our tray icon; Windows shows them as toasts)
// ---------------------------------------------------------------------------------------------

/// (tray window handle, icon GUID) once the tray icon exists.
static NOTIFY_TARGET: Mutex<Option<(isize, u128)>> = Mutex::new(None);

fn set_notify_target(hwnd: isize, guid: u128) {
    *NOTIFY_TARGET.lock().unwrap() = Some((hwnd, guid));
}
fn clear_notify_target() {
    *NOTIFY_TARGET.lock().unwrap() = None;
}

/// Stable per exe location: Windows binds a notify-icon GUID to the exe path, so a portable
/// exe that moves must not reuse the old GUID.
fn tray_guid() -> u128 {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let h = |seed: u64| {
        exe.bytes()
            .fold(seed, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
    };
    let v = ((h(0xcbf29ce484222325) as u128) << 64) | h(0x84222325cbf29ce4) as u128;
    // Make it a well-formed version-4 style GUID.
    (v & !(0xf000u128 << 64) | (0x4000u128 << 64)) & !(0xc000u128 << 48) | (0x8000u128 << 48)
}

fn to_wide_fixed<const N: usize>(s: &str) -> [u16; N] {
    let mut out = [0u16; N];
    for (i, c) in s.encode_utf16().take(N - 1).enumerate() {
        out[i] = c;
    }
    out
}

/// Update the tray tooltip. tray-icon's `set_tooltip` addresses the icon by hWnd+uID, which
/// Windows rejects for icons registered with a GUID, so do it by GUID when we have one.
fn set_tip(t: &tray_icon::TrayIcon, tip: &str) -> bool {
    #[cfg(windows)]
    if let Some((hwnd, guid)) = *NOTIFY_TARGET.lock().unwrap() {
        use windows_sys::Win32::UI::Shell::{
            Shell_NotifyIconW, NIF_GUID, NIF_TIP, NIM_MODIFY, NOTIFYICONDATAW,
        };
        // SAFETY: zero-initialised POD struct with valid values; hwnd belongs to the live icon.
        let ok = unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd as _;
            nid.uFlags = NIF_TIP | NIF_GUID;
            nid.guidItem = windows_sys::core::GUID::from_u128(guid);
            nid.szTip = to_wide_fixed::<128>(tip);
            Shell_NotifyIconW(NIM_MODIFY, &nid) != 0
        };
        // Keep tray-icon's own copy in sync too (ignore its NIM_MODIFY result).
        let _ = t.set_tooltip(Some(tip));
        return ok;
    }
    t.set_tooltip(Some(tip)).is_ok()
}

/// Show a notification balloon on the tray icon. Returns false when there is no tray icon.
#[cfg(windows)]
pub fn show_notification(title: &str, text: &str, warning: bool) -> bool {
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_GUID, NIF_INFO, NIIF_INFO, NIIF_WARNING, NIM_MODIFY, NOTIFYICONDATAW,
    };
    let Some((hwnd, guid)) = *NOTIFY_TARGET.lock().unwrap() else {
        return false;
    };
    // SAFETY: zero-initialised POD struct, filled with valid values; the hwnd belongs to the
    // live tray icon (cleared before the icon is dropped).
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd as _;
        nid.uFlags = NIF_INFO | NIF_GUID;
        nid.guidItem = windows_sys::core::GUID::from_u128(guid);
        nid.szInfoTitle = to_wide_fixed::<64>(title);
        nid.szInfo = to_wide_fixed::<256>(text);
        nid.dwInfoFlags = if warning { NIIF_WARNING } else { NIIF_INFO };
        Shell_NotifyIconW(NIM_MODIFY, &nid) != 0
    }
}
#[cfg(not(windows))]
pub fn show_notification(_title: &str, _text: &str, _warning: bool) -> bool {
    false
}

/// Events collected into one notification.
#[derive(Default, Debug, PartialEq)]
pub struct Batch {
    pub done: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub subs: Vec<String>,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.done.is_empty() && self.failed.is_empty() && self.subs.is_empty()
    }

    /// (title, text, warning) for one balloon.
    pub fn render(&self) -> (String, String, bool) {
        let plural = |n: usize, one: &str, many: &str| {
            if n == 1 {
                one.to_string()
            } else {
                format!("{n} {many}")
            }
        };
        let mut parts = Vec::new();
        if !self.done.is_empty() {
            parts.push(plural(
                self.done.len(),
                "Download finished",
                "downloads finished",
            ));
        }
        if !self.failed.is_empty() {
            parts.push(plural(
                self.failed.len(),
                "Download failed",
                "downloads failed",
            ));
        }
        if !self.subs.is_empty() {
            parts.push(plural(
                self.subs.len(),
                "Subtitles ready",
                "subtitles ready",
            ));
        }
        let title = parts.join(", ");
        let mut lines: Vec<String> = Vec::new();
        let list = |v: &[String]| {
            let mut s = v.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            if v.len() > 3 {
                s.push_str(&format!(" and {} more", v.len() - 3));
            }
            s
        };
        if !self.done.is_empty() {
            lines.push(list(&self.done));
        }
        for (name, err) in self.failed.iter().take(2) {
            lines.push(format!("Failed: {name} ({err})"));
        }
        if !self.subs.is_empty() {
            lines.push(format!("Subtitles: {}", list(&self.subs)));
        }
        let mut text = lines.join("\n");
        if text.chars().count() > 250 {
            text = text.chars().take(247).collect::<String>() + "...";
        }
        (title, text, !self.failed.is_empty())
    }
}

/// Wait this long after the first event to batch others ("3 downloads finished").
const BATCH_WINDOW: Duration = Duration::from_secs(8);
/// Minimum gap between two notifications.
const MIN_GAP: Duration = Duration::from_secs(30);

fn item_name(app: &App, r: &crate::model::ItemRef) -> String {
    app.db
        .item(r)
        .ok()
        .flatten()
        .map(|i| i.display_name())
        .unwrap_or_else(|| format!("item {}", r.rating_key))
}

fn subtitle_counts(app: &App) -> std::collections::HashMap<(String, String), i64> {
    app.db
        .with(|c| {
            let mut st =
                c.prepare("SELECT server_id, rating_key, COUNT(*) FROM subtitles GROUP BY 1, 2")?;
            let rows = st.query_map([], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?;
            rows.collect()
        })
        .unwrap_or_default()
}

/// Watch the event bus and show batched, rate-limited desktop notifications.
pub fn spawn_notifier(app: Arc<App>) {
    use crate::model::{AppEvent, DownloadState, ItemRef};
    tokio::spawn(async move {
        let mut rx = app.events.subscribe();
        let mut counts = subtitle_counts(&app);
        let mut batch = Batch::default();
        let mut flush_at: Option<tokio::time::Instant> = None;
        let mut last_shown: Option<tokio::time::Instant> = None;
        loop {
            let wait = async {
                match flush_at {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = app.shutdown.cancelled() => break,
                _ = wait => {
                    flush_at = None;
                    let b = std::mem::take(&mut batch);
                    if app.settings().notifications && !b.is_empty() {
                        let (title, text, warn) = b.render();
                        if show_notification(&title, &text, warn) {
                            last_shown = Some(tokio::time::Instant::now());
                        } else {
                            tracing::debug!("notification (no tray): {title}: {text}");
                        }
                    }
                }
                r = rx.recv() => {
                    let ev = match r {
                        Ok(ev) => ev,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    };
                    let added = match ev {
                        AppEvent::DownloadStateChanged { server_id, rating_key, state: DownloadState::Completed, .. } => {
                            batch.done.push(item_name(&app, &ItemRef { server_id, rating_key }));
                            true
                        }
                        AppEvent::DownloadStateChanged { server_id, rating_key, state: DownloadState::Failed, error, .. } => {
                            match error.as_deref() {
                                Some("removed") => false,
                                e => {
                                    let name = item_name(&app, &ItemRef { server_id, rating_key });
                                    batch.failed.push((name, e.unwrap_or("error").to_string()));
                                    true
                                }
                            }
                        }
                        AppEvent::SubtitlesChanged { server_id, rating_key } => {
                            let r = ItemRef { server_id, rating_key };
                            let downloaded = app.db.item(&r).ok().flatten().is_some_and(|i| i.local_path.is_some());
                            let n = app.db.subtitles(&r).map(|v| v.len() as i64).unwrap_or(0);
                            let key = (r.server_id.clone(), r.rating_key.clone());
                            let before = counts.insert(key, n).unwrap_or(0);
                            if downloaded && n > before {
                                batch.subs.push(item_name(&app, &r));
                                true
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if added && flush_at.is_none() {
                        let mut t = tokio::time::Instant::now() + BATCH_WINDOW;
                        if let Some(l) = last_shown {
                            t = t.max(l + MIN_GAP);
                        }
                        flush_at = Some(t);
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_has_opaque_center_and_transparent_corner() {
        let px = super::icon_rgba(32);
        assert_eq!(px.len(), 32 * 32 * 4);
        assert_eq!(px[3], 0); // top-left corner transparent
        let c = ((16 * 32 + 4) * 4) as usize;
        assert_eq!(px[c + 3], 255);
    }

    #[test]
    fn notification_batch_text() {
        let mut b = super::Batch::default();
        assert!(b.is_empty());
        b.done = vec!["A".into(), "B".into(), "C".into(), "D".into()];
        let (t, x, w) = b.render();
        assert_eq!(t, "4 downloads finished");
        assert_eq!(x, "A, B, C and 1 more");
        assert!(!w);
        b.failed.push(("E".into(), "HTTP 404".into()));
        b.subs.push("A".into());
        let (t, x, w) = b.render();
        assert_eq!(t, "4 downloads finished, Download failed, Subtitles ready");
        assert!(x.contains("Failed: E (HTTP 404)") && x.contains("Subtitles: A"));
        assert!(w);
    }

    #[test]
    fn guid_is_stable() {
        assert_eq!(super::tray_guid(), super::tray_guid());
    }
}
