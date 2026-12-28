//! The official IFrame player lives in a visible EWK window below the transparent
//! Slint surface. Only player state and times are read via the public player API.
use super::{Clip, history};
use anyhow::Result;
use plex_offline_core::db::Db;
use std::{
    cell::RefCell,
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};
use tizenforge_webview::{Engine, View};
use tizenforge_window::screensaver::Hold;

thread_local! {
    static VIEW: RefCell<Option<View>> = const { RefCell::new(None) };
}

enum Event {
    Time(i64, i64, i64),
    Failed,
}

fn html(clip: &Clip, ms: i64) -> Result<String> {
    plex_offline_core::youtube::player_html(&clip.id, ms, "app.plexoffline.tv")
}

pub struct Embedded {
    engine: Engine,
    clip: Clip,
    events: Receiver<Event>,
    db: Db,
    opened: Instant,
    last: Option<(i64, i64)>,
    saved: Instant,
    ready: bool,
    awake: Option<Hold>,
}

impl Embedded {
    pub fn open(db: Db, clip: Clip, start: i64) -> Result<Self> {
        let page = html(&clip, start)?;
        let engine = Engine::start(&[])
            .map_err(|_| anyhow::anyhow!("TV browser unavailable. Try the YouTube app."))?;
        let (tx, events) = mpsc::channel();
        engine.post(move |event_loop| {
            let open = || -> tizenforge_app::Result<View> {
                let web = event_loop.web()?;
                let mut view = web.view()?;
                let sender = tx.clone();
                view.on_title_changed(move |_, title| {
                    if title.starts_with("error:") {
                        let _ = sender.send(Event::Failed);
                    } else if title.len() < 80
                        && let Ok([state, pos, dur]) = serde_json::from_str::<[i64; 3]>(title)
                        && (-1..=5).contains(&state)
                        && (0..=604800000).contains(&pos)
                        && (0..=604800000).contains(&dur)
                    {
                        let _ = sender.send(Event::Time(state, pos, dur));
                    }
                })?;
                view.resize(1920, 1080)?;
                view.set_javascript(true)?;
                view.show()?;
                web.show_window_below(1920, 1080)?;
                view.set_visible(true)?;
                view.set_focus(true)?;
                // The OS package identifier is the Referer base for sideloaded apps.
                view.load_html(&page, Some("https://app.plexoffline.tv/"))?;
                Ok(view)
            };
            match open() {
                Ok(view) => VIEW.with(|v| *v.borrow_mut() = Some(view)),
                Err(_) => {
                    let _ = tx.send(Event::Failed);
                }
            }
        });
        Ok(Self {
            engine,
            clip,
            db,
            events,
            opened: Instant::now(),
            last: None,
            saved: Instant::now(),
            ready: false,
            awake: None,
        })
    }

    pub fn key(&self, key: &str) {
        let script = match key {
            "ok" | "toggle" => "remote('toggle')",
            "play" => "remote('play')",
            "pause" => "remote('pause')",
            "left" => "remote('back')",
            "right" => "remote('forward')",
            _ => return,
        };
        self.engine.post(move |_| {
            VIEW.with(|slot| {
                if let Some(view) = slot.borrow().as_ref() {
                    let _ = view.execute_script(script);
                }
            })
        });
    }

    /// Returns Some on completion or failure. The main thread then drops the view.
    pub fn tick(&mut self) -> Option<&'static str> {
        while let Ok(event) = self.events.try_recv() {
            let Event::Time(state, pos, duration) = event else {
                return Some("Embedding unavailable. Try the YouTube app.");
            };
            self.ready = true;
            if state == 1 && self.awake.is_none() {
                self.awake = Some(Hold::new());
            }
            if state == 2 {
                self.awake = None;
            }
            if state == 0 {
                // Use the last real sample if the player reset its clock at EOF.
                let previous = self.last.take().unwrap_or((0, 0));
                let _ = history::embedded(
                    &self.db,
                    &self.clip,
                    pos.max(previous.0),
                    duration.max(previous.1),
                    true,
                );
                return Some("");
            }
            if (state == 1 || state == 2) && pos > 0 {
                self.last = Some((pos, duration));
                if state == 2 || self.saved.elapsed() >= Duration::from_secs(5) {
                    let _ = history::embedded(&self.db, &self.clip, pos, duration, false);
                    self.saved = Instant::now();
                }
            }
        }
        (!self.ready && self.opened.elapsed() > Duration::from_secs(35))
            .then_some("YouTube timed out. Try the YouTube app.")
    }
}

impl Drop for Embedded {
    fn drop(&mut self) {
        self.engine.post(|_| {
            VIEW.with(|slot| {
                if let Some(view) = slot.borrow_mut().take() {
                    let _ = view.execute_script("remote('pause')");
                    let _ = view.set_visible(false);
                    let _ = view.stop();
                }
            })
        });
        if let Some((pos, duration)) = self.last {
            let _ = history::embedded(&self.db, &self.clip, pos, duration, false);
        }
    }
}

#[test]
fn player_has_a_fixed_origin_public_controls_and_sanitized_start() -> Result<()> {
    let clip = Clip {
        id: "v12345678_A".into(),
        title: "</script>".into(),
    };
    let page = html(&clip, 87950)?;
    assert!(page.contains("start: 87") && page.contains("controls: 1"));
    assert!(page.contains("https://www.youtube.com/iframe_api"));
    assert!(!page.contains("__VIDEO_ID__") && !page.contains("access_token"));
    assert!(
        html(
            &Clip {
                id: "<script>bad".into(),
                title: String::new()
            },
            0
        )
        .is_err()
    );
    Ok(())
}
