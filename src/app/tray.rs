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
            tray.take();
            *control_flow = ControlFlow::Exit;
            return;
        }
        match event {
            Event::NewEvents(StartCause::Init) => {
                // Create the tray icon once the loop runs (required on some platforms).
                let menu = menu_holder.take().expect("menu");
                match TrayIconBuilder::new()
                    .with_menu(Box::new(menu))
                    .with_menu_on_left_click(false)
                    .with_tooltip("Plex Offline")
                    .with_icon(icon.clone())
                    .build()
                {
                    Ok(t) => tray = Some(t),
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
                        let _ = t.set_tooltip(Some(&tip));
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
                    if let Err(e) = adapters::open_media_folder(&app) {
                        tracing::warn!("{e:#}");
                    }
                } else if id == *m_quit.id() {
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
}
