//! One UI thread handles the TV surface, keys and lifecycle. Requests, image
//! decode, USB I/O and core callbacks run elsewhere. Stale replies are ignored.
use crate::{
    Home, art,
    catalog::{self, Action, Art, Outcome, Page, Row},
    navigation::Navigation,
    playback::{Command, Playback},
    storage::{self, Drive},
    youtube::{
        self, Clip,
        browse::{self, Action as TubeAction, Page as TubePage, Source},
        embed::Embedded,
        google, queue,
    },
};
use anyhow::{Result, bail};
use plex_offline_core::{
    app::{self, App},
    download::network::NetworkState,
    model::AppEvent,
    web::adapters,
};
use slint::Image;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};
use tizenforge_app::{AppControl, AppControlResult, Application, Event};
use tizenforge_media::MediaEvent;
use tizenforge_system::{ConnectionType, Display, SystemEvent};
use tizenforge_window::key;
use tokio::{runtime::Handle, sync::broadcast, task::JoinHandle};

enum Reply {
    Thumbnail(String, Option<art::Pixels>),
    Rows(u64, Result<Vec<Row>>),
    Counts(i32, i32),
    Art(Art, art::Pixels),
    Code(u64, art::Pixels),
    GoogleCode(u64, art::Pixels, String, String),
    GoogleAccount(u64, Result<google::Account>),
    SignedIn(u64, Result<()>),
    Done(u64, Result<Outcome>),
    Drives(u64, Result<(Vec<Drive>, Option<Drive>)>),
}

pub struct Controller {
    application: Application,
    core: Arc<App>,
    youtube: Arc<youtube::Service>,
    embedded: Option<Embedded>,
    rt: Handle,
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    events: broadcast::Receiver<AppEvent>,
    mounted: Arc<AtomicBool>,
    signed_in: bool,
    drives: Vec<Drive>,
    plex_drive: Option<std::path::PathBuf>,
    last_scan: Instant,
    scan: u64,
    scanning: bool,
    commands: Receiver<Command>,
    player: Playback,
    hidden: bool,
    nav: Navigation,
    revision: u64,
    request: Option<JoinHandle<()>>,
    pending_action: Option<u64>,
    lookup: Option<JoinHandle<()>>,
    artwork: Option<Art>,
    artwork_job: Option<JoinHandle<()>>,
    thumbnails: std::collections::VecDeque<(String, Image)>,
    thumbnail_jobs: Vec<(String, JoinHandle<()>)>,
    thumbnail_slots: Arc<tokio::sync::Semaphore>,
    toast_until: Option<Instant>,
    dirty: bool,
    last_refresh: Instant,
}

impl Controller {
    pub fn new(
        application: &Application,
        youtube: Arc<youtube::Service>,
        rt: Handle,
        mounted: Arc<AtomicBool>,
        commands: Receiver<Command>,
        surface: u32,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let core = youtube.app.clone();
        Self {
            signed_in: core.db.account_token().ok().flatten().is_some(),
            application: application.clone(),
            player: Playback::new(application, surface, core.clone(), rt.clone()),
            youtube,
            embedded: None,
            mounted,
            commands,
            rt,
            tx,
            rx,
            events: core.events.subscribe(),
            core,
            hidden: false,
            nav: Navigation::default(),
            revision: 0,
            request: None,
            pending_action: None,
            lookup: None,
            artwork: None,
            artwork_job: None,
            thumbnails: Default::default(),
            thumbnail_jobs: vec![],
            thumbnail_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            toast_until: None,
            dirty: false,
            last_refresh: Instant::now(),
            drives: vec![],
            plex_drive: None,
            last_scan: Instant::now(),
            scan: 0,
            scanning: false,
        }
    }

    pub fn start(&mut self, ui: &Home) {
        ui.set_disk("Checking…".into());
        self.scan_drives();
        self.root(ui, 0);
    }

    fn scan_drives(&mut self) {
        self.scan += 1;
        self.scanning = true;
        self.last_scan = Instant::now();
        let (tx, core, scan) = (self.tx.clone(), self.core.clone(), self.scan);
        self.rt.spawn_blocking(move || {
            let result = (|| {
                let drives = storage::drives()?;
                let selected = storage::active(&core.db, &drives)?.cloned();
                Ok((drives, selected))
            })();
            let _ = tx.send(Reply::Drives(scan, result));
        });
    }

    fn set_mounted(&mut self, ui: &Home, mounted: bool) {
        if self.mounted.swap(mounted, Ordering::AcqRel) == mounted {
            return;
        }
        self.core
            .downloads
            .set_held(!mounted || !self.signed_in || self.youtube.streaming());
        if mounted {
            self.core.subs.kick();
            self.core.sync.trigger();
        } else {
            if self.player.video_drive().is_none() && !self.player.streaming() {
                self.player.stop(ui);
            }
            self.clear_art(ui);
        }
        self.dirty = true;
    }

    fn show(&mut self, ui: &Home, message: impl Into<String>) {
        let msg = message.into();
        if msg.is_empty() {
            return;
        }
        ui.set_message(msg.into());
        self.toast_until = Some(Instant::now() + Duration::from_secs(6));
    }

    fn clear_art(&mut self, ui: &Home) {
        if let Some(job) = self.artwork_job.take() {
            job.abort();
        }
        self.artwork = None;
        ui.set_artwork(Image::default());
        ui.set_show_art(false);
    }

    fn draw(&mut self, ui: &Home) {
        let art = self.nav.draw_with(ui, |id| {
            self.thumbnails
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, image)| image.clone())
        });
        self.update_thumbnails();
        if art == self.artwork || self.nav.frame.page.pairing() {
            return;
        }
        self.clear_art(ui);
        if let Some(a) = art {
            if matches!(a, Art::Local(_)) && !self.core.platform.media_available() {
                return;
            }
            self.artwork = Some(a.clone());
            let (tx, core) = (self.tx.clone(), self.core.clone());
            self.artwork_job = Some(self.rt.spawn(async move {
                if let Ok(Ok(image)) =
                    tokio::time::timeout(Duration::from_secs(12), art::load(core, a.clone())).await
                {
                    let _ = tx.send(Reply::Art(a, image));
                }
            }));
        }
    }

    fn update_thumbnails(&mut self) {
        let visible: Vec<_> = if self.nav.frame.grid() {
            self.nav
                .frame
                .visible()
                .filter_map(|r| match browse::thumb(&r.action) {
                    Some(Art::YouTube(id)) => Some(id),
                    _ => None,
                })
                .collect()
        } else {
            vec![]
        };
        self.thumbnail_jobs.retain(|(id, job)| {
            if visible.contains(id) {
                true
            } else {
                job.abort();
                false
            }
        });
        for id in visible {
            if self.thumbnails.iter().any(|(key, _)| key == &id)
                || self.thumbnail_jobs.iter().any(|(key, _)| key == &id)
            {
                continue;
            }
            let (core, tx, slots) = (
                self.core.clone(),
                self.tx.clone(),
                self.thumbnail_slots.clone(),
            );
            let key = id.clone();
            let job = self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let Ok(_permit) = slots.acquire().await else {
                    return;
                };
                let pixels =
                    tokio::time::timeout(Duration::from_secs(11), art::thumbnail(&core, &id))
                        .await
                        .ok()
                        .and_then(Result::ok);
                let _ = tx.send(Reply::Thumbnail(id, pixels));
            });
            self.thumbnail_jobs.push((key, job));
        }
    }

    fn root(&mut self, ui: &Home, tab: i32) {
        self.nav.root(tab);
        self.load(ui, true);
    }

    // Only a read-only lookup can be superseded. A queue or account update
    // that was already confirmed must be allowed to finish.
    fn cancel_lookup(&mut self, ui: &Home) -> bool {
        let Some(job) = self.lookup.take() else {
            return false;
        };
        job.abort();
        if let Some(refresh) = self.request.take() {
            refresh.abort();
        }
        self.revision += 1;
        self.pending_action = None;
        ui.set_busy(false);
        self.dirty = true;
        true
    }

    fn load(&mut self, ui: &Home, visible: bool) {
        self.cancel_lookup(ui);
        if let Some(job) = self.request.take() {
            job.abort()
        }
        self.revision += 1;
        self.dirty = false;
        self.last_refresh = Instant::now();
        let rev = self.revision;
        let page = self.nav.frame.page.clone();
        // Opening the page only fetches metadata. Keep this request independent
        // of page navigation so Back cannot leave the updater stuck checking.
        if visible && page == Page::Updates {
            let status = self.core.updates.status();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            if status.state == app::update::UpdateState::Idle
                && status
                    .checked_at
                    .is_none_or(|last| now.saturating_sub(last) >= 3600)
            {
                let core = self.core.clone();
                self.rt.spawn(async move {
                    core.updates.check().await;
                });
            }
        }
        if visible
            && matches!(
                page,
                Page::YouTube
                    | Page::Tube(TubePage::Feed(_) | TubePage::Channels | TubePage::History)
            )
        {
            self.youtube.request_feed();
        }
        // Library pages paint their cached rows immediately. Only entering
        // the page can start a fetch, never a periodic redraw.
        if visible && let Page::Tube(p @ (TubePage::Library(_) | TubePage::Uploads(_))) = &page {
            let youtube = self.youtube.clone();
            let p = p.clone();
            self.rt.spawn(async move {
                youtube.check_shelf(&p).await;
            });
        }
        let title = self.nav.frame.title.clone();
        let login = page == Page::SignIn;
        let pairing = page.pairing();
        if ui.get_pairing() || pairing {
            self.clear_art(ui);
        }
        ui.set_pairing(pairing);
        ui.set_verification_code("".into());
        ui.set_verification_url("".into());
        ui.set_busy(visible);
        self.draw(ui);
        let (tx, app, drives) = (self.tx.clone(), self.core.clone(), self.drives.clone());
        let youtube = self.youtube.clone();
        self.request = Some(self.rt.spawn(async move {
            if let Ok(items) = app.db.downloads() {
                let complete = items
                    .iter()
                    .filter(|d| d.state == plex_offline_core::model::DownloadState::Completed)
                    .count();
                let jobs = queue::list(&app.db).unwrap_or_default();
                let saved = jobs.iter().filter(|j| j.ready()).count();
                let ready = if app.platform.media_available() {
                    complete + saved
                } else {
                    0
                };
                let _ = tx.send(Reply::Counts(
                    ready as i32,
                    (items.len() - complete + jobs.len() - saved) as i32,
                ));
            }
            let result = tokio::time::timeout(
                Duration::from_secs(if page.youtube() { 90 } else { 35 }),
                async {
                    match &page {
                        Page::Tube(p) => browse::load(&youtube, p, &drives).await,
                        _ => catalog::load(&app, &page, &title, &drives).await,
                    }
                },
            )
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Request timed out")));
            let _ = tx.send(Reply::Rows(rev, result));
            if let Page::Tube(TubePage::Connect(write, drive)) = page {
                let result = async {
                    let challenge = youtube.google.begin(&drives, write, drive).await?;
                    let pair = &challenge.pair;
                    let pixels = art::pairing(&pair.verification_url)?;
                    let _ = tx.send(Reply::GoogleCode(
                        rev,
                        pixels,
                        pair.user_code.clone(),
                        pair.verification_url.clone(),
                    ));
                    youtube.google.finish(challenge).await
                }
                .await;
                let _ = tx.send(Reply::GoogleAccount(rev, result));
            } else if let Page::Tube(TubePage::Phone(clip, ms)) = page {
                if let Ok(pixels) = art::pairing(&clip.url(ms)) {
                    let _ = tx.send(Reply::Code(rev, pixels));
                }
            } else if login {
                let result =
                    tokio::time::timeout(Duration::from_secs(240), sign_in(&app, &tx, rev))
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Sign-in expired")));
                let _ = tx.send(Reply::SignedIn(rev, result));
            }
        }));
    }

    fn open(&mut self, ui: &Home, page: Page, title: String) {
        if matches!(
            page,
            Page::Drives | Page::Updates | Page::Tube(TubePage::Saved | TubePage::Import)
        ) {
            self.scan_drives();
        }
        self.nav.open(page, title);
        self.load(ui, true);
    }

    fn back(&mut self, ui: &Home) {
        if self.cancel_lookup(ui) {
            return;
        }
        if self.nav.back() {
            if self.nav.frame.page.local() || self.nav.frame.rows.is_empty() {
                self.load(ui, false);
            } else {
                self.revision += 1;
                if let Some(job) = self.request.take() {
                    job.abort();
                }
                ui.set_busy(false);
                if ui.get_pairing() {
                    self.clear_art(ui);
                }
                ui.set_pairing(false);
                ui.set_verification_code("".into());
                ui.set_verification_url("".into());
                self.draw(ui);
            }
        } else if self.nav.tab != 0 {
            self.root(ui, 0);
        } else if !self.nav.sidebar {
            self.nav.sidebar = true;
            self.nav.selected = self.nav.tab;
            self.draw(ui);
        } else {
            let _ = slint::quit_event_loop();
        }
    }

    fn launch(&mut self, ui: &Home, id: &str) {
        if AppControl::new(id)
            .send_launch_request_async(&self.application)
            .is_err()
        {
            self.show(ui, "The TV could not launch this app");
        }
    }

    fn launch_video(&mut self, ui: &Home, clip: Clip, ms: i64) {
        let mut control = AppControl::new("com.samsung.tv.cobalt-yt");
        control.operation = Some(tizenforge_app::operations::VIEW.into());
        control.uri = Some(clip.url(ms));
        if control
            .send_launch_request_async(&self.application)
            .is_err()
        {
            self.show(ui, "Cannot open this video. Try Continue on phone.");
        }
    }

    fn close_embed(&mut self, ui: &Home) {
        if self.embedded.take().is_some() {
            ui.set_embedded(false);
            self.dirty = true;
        }
    }

    fn activate(&mut self, ui: &Home) {
        if self.nav.sidebar {
            self.root(ui, self.nav.selected);
            return;
        }
        let Some(action) = self.nav.action() else {
            return;
        };
        self.run_action(ui, action);
    }

    fn run_action(&mut self, ui: &Home, action: Action) {
        if self.lookup.is_some()
            && matches!(
                action,
                Action::Tube(TubeAction::Stream(_) | TubeAction::Check)
            )
        {
            return;
        }
        self.cancel_lookup(ui);
        match action {
            Action::Back => self.back(ui),
            Action::Exit => {
                let _ = slint::quit_event_loop();
            }
            Action::Samsung => self.launch(ui, "com.samsung.tv.csfs"),
            Action::YouTube => self.launch(ui, "com.samsung.tv.cobalt-yt"),
            Action::Open(Page::Tube(TubePage::Connect(..))) if self.pending_action.is_some() => {}
            Action::Open(Page::YouTube) => self.root(ui, crate::navigation::YOUTUBE),
            Action::Tube(TubeAction::Official(clip, ms)) => self.launch_video(ui, clip, ms),
            Action::Tube(TubeAction::Embed(clip, ms)) if self.pending_action.is_none() => {
                match Embedded::open(self.core.db.clone(), clip, ms) {
                    Ok(view) => {
                        self.embedded = Some(view);
                        ui.set_embedded(true);
                    }
                    Err(e) => self.show(ui, public_error(e)),
                }
            }
            Action::PictureOff => {
                // Only the dedicated confirmation row can turn off the panel.
                // Keep the TV's normal sleep and standby policies intact.
                if !self.hidden && self.nav.frame.page == Page::PictureOff {
                    self.back(ui);
                    if Display::turn_off().is_err() {
                        self.show(ui, "Picture off is unavailable on this TV");
                    }
                }
            }
            Action::Open(page) => {
                let title = self.nav.frame.current().unwrap().title.clone();
                self.open(ui, page, title);
            }
            Action::Search(_)
            | Action::Tube(TubeAction::Link | TubeAction::Search | TubeAction::PublicSearch) => {
                ui.set_search_heading(
                    match action {
                        Action::Tube(TubeAction::Link) => "YouTube link or video ID",
                        Action::Tube(_) => "Search YouTube",
                        _ => "Search Plex",
                    }
                    .into(),
                );
                ui.invoke_enter_search();
            }
            Action::Reload => {
                if matches!(
                    self.nav.frame.page,
                    Page::Drives | Page::YouTube | Page::Tube(TubePage::Saved)
                ) {
                    self.scan_drives()
                }
                self.load(ui, true);
            }
            action if self.pending_action.is_none() => {
                let cancellable = matches!(
                    action,
                    Action::Tube(TubeAction::Stream(_) | TubeAction::Check)
                );
                self.pending_action = Some(self.revision);
                ui.set_busy(true);
                let (tx, app, rev) = (self.tx.clone(), self.core.clone(), self.revision);
                let youtube = self.youtube.clone();
                let job = self.rt.spawn(async move {
                    let result = match action {
                        Action::Tube(a) => browse::perform(&youtube, a).await,
                        other => catalog::perform(&app, other).await,
                    };
                    let _ = tx.send(Reply::Done(rev, result));
                });
                if cancellable {
                    self.lookup = Some(job);
                }
            }
            _ => {}
        }
    }

    pub fn point(&mut self, ui: &Home, index: i32, sidebar: bool) {
        if !self.player.active()
            && self.embedded.is_none()
            && self.nav.point_at(index as usize, sidebar)
        {
            self.draw(ui);
            self.activate(ui);
        }
    }

    pub fn search(&mut self, ui: &Home, text: &str) {
        let query: String = text.trim().chars().take(150).collect();
        if query.is_empty() {
            return;
        }
        match self.nav.action() {
            Some(Action::Search(sid)) => self.open(ui, Page::Search(sid, query.clone()), query),
            Some(Action::Tube(TubeAction::PublicSearch)) => {
                self.open(ui, Page::Tube(TubePage::PublicSearch(query.clone())), query)
            }
            Some(Action::Tube(TubeAction::Search)) => self.open(
                ui,
                Page::Tube(TubePage::Search(query.clone(), String::new())),
                query,
            ),
            Some(Action::Tube(TubeAction::Link)) => match Clip::parse(text) {
                Ok(clip) => self.open(
                    ui,
                    Page::Tube(TubePage::Detail(clip.clone(), Source::Personal)),
                    clip.title,
                ),
                Err(e) => self.show(ui, public_error(e)),
            },
            _ => {}
        }
    }

    pub fn button(&mut self, ui: &Home, text: &str) {
        let Some(button) = key_name(text) else { return };
        if let Some(player) = &self.embedded {
            if matches!(button, "back" | "stop") {
                self.close_embed(ui);
            } else {
                player.key(button);
            }
            return;
        }
        if self.player.active() {
            if let Err(e) = self.player.key(ui, button) {
                log::warn!("TV playback control: {e}");
            }
            return;
        }
        if self.nav.grid_key(button) {
            self.draw(ui);
            return;
        }
        if !self.nav.sidebar
            && matches!(button, "play" | "toggle")
            && let Some(Action::Open(Page::Tube(TubePage::Detail(clip, source)))) =
                self.nav.action()
        {
            match browse::play(&self.core, &clip, &source) {
                Ok(action) => self.run_action(ui, action),
                Err(e) => self.show(ui, public_error(e)),
            }
            return;
        }
        match button {
            "back" => return self.back(ui),
            "left" if self.nav.frame.page.pairing() => return self.back(ui),
            "left" => {
                self.nav.sidebar = true;
                self.nav.selected = self.nav.tab;
            }
            "up" => self.nav.step(-1),
            "down" => self.nav.step(1),
            "right" if !self.nav.sidebar => {
                if matches!(self.nav.action(), Some(Action::Open(_))) {
                    self.activate(ui);
                }
                return;
            }
            "ok" | "right" | "play" | "toggle" => return self.activate(ui),
            _ => return,
        }
        self.draw(ui);
    }

    pub fn event(&mut self, ui: &Home, event: &Event) {
        match event {
            Event::Pause | Event::Terminate => {
                self.hidden = true;
                self.cancel_lookup(ui);
                if matches!(
                    self.nav.frame.page,
                    Page::Tube(TubePage::PublicSearch(_) | TubePage::Related(_))
                ) && self.request.is_some()
                {
                    self.back(ui);
                }
                self.close_embed(ui);
                self.player.stop(ui);
                if self.nav.frame.page.pairing() {
                    self.back(ui)
                }
            }
            Event::Resume => {
                self.hidden = false;
                self.scan_drives();
                self.core.sync.trigger();
                self.dirty = true;
            }
            Event::LaunchResult { result, .. } if *result != AppControlResult::None => {
                self.show(ui, "App unavailable on this TV");
            }
            _ => {}
        }
        if let Some(e) = MediaEvent::from_event(event) {
            self.player.event(ui, e);
        }
        match SystemEvent::from_event(event) {
            Some(SystemEvent::StorageChanged(change)) => {
                if !matches!(change.state, tizenforge_system::StorageState::Mounted) {
                    if drive_changed(&change.mount_path, self.plex_drive.as_deref()) {
                        self.set_mounted(ui, false);
                    }
                    if drive_changed(&change.mount_path, self.player.video_drive()) {
                        self.player.stop(ui);
                    }
                    self.dirty = true;
                }
                self.scan_drives();
            }
            Some(SystemEvent::ConnectionTypeChanged(kind)) => network(&self.core, *kind),
            _ => {}
        }
    }

    fn reply(&mut self, ui: &Home, reply: Reply) -> Result<()> {
        match reply {
            Reply::Thumbnail(id, Some(pixels)) => {
                self.thumbnails.retain(|(key, _)| key != &id);
                self.thumbnails.push_front((id, Image::from_rgb8(pixels)));
                self.thumbnails.truncate(24);
                if self.nav.frame.grid() {
                    self.draw(ui)
                }
            }
            Reply::Counts(ready, pending) => {
                ui.set_ready_count(ready);
                ui.set_pending_count(pending);
            }
            Reply::Rows(id, result) if id == self.revision => {
                ui.set_busy(self.pending_action == Some(id));
                if !self.nav.frame.page.pairing() {
                    self.request = None;
                }
                match result {
                    Ok(rows) => self.nav.frame.replace(rows),
                    Err(e) => {
                        self.nav.frame.replace(vec![Row::new(
                            "Try again",
                            "Could not load this page",
                            Action::Reload,
                        )]);
                        self.draw(ui);
                        return Err(e);
                    }
                }
                self.draw(ui);
            }
            Reply::Art(a, pixels) if self.artwork.as_ref() == Some(&a) => {
                ui.set_artwork(Image::from_rgb8(pixels));
                ui.set_show_art(true);
                self.artwork_job = None;
            }
            Reply::Code(id, pixels) if id == self.revision => {
                ui.set_artwork(Image::from_rgb8(pixels));
                ui.set_show_art(true);
            }
            Reply::GoogleCode(id, pixels, code, url) if id == self.revision => {
                ui.set_artwork(Image::from_rgb8(pixels));
                ui.set_show_art(true);
                ui.set_verification_code(code.into());
                ui.set_verification_url(url.into());
            }
            Reply::GoogleAccount(id, result) if id == self.revision => {
                self.request = None;
                let result = result.and_then(|account| self.youtube.google.accept(account));
                self.back(ui);
                result?;
                self.show(ui, "YouTube connected");
                self.youtube.request_feed();
                self.youtube.request_sync();
            }
            Reply::SignedIn(id, result) if id == self.revision => {
                self.request = None;
                if result.is_ok() {
                    self.signed_in = true;
                    self.core
                        .downloads
                        .set_held(!self.core.platform.media_available());
                }
                self.root(ui, if result.is_ok() { 1 } else { 0 });
                result?;
                self.show(ui, "Signed in to Plex");
            }
            Reply::Done(id, result) if self.pending_action == Some(id) => {
                self.pending_action = None;
                self.lookup = None;
                if id == self.revision {
                    ui.set_busy(false);
                } else if result.is_err() {
                    self.dirty = true;
                    return Ok(());
                }
                let outcome = result?;
                if matches!(outcome, Outcome::Selected) {
                    self.scan_drives();
                }
                if matches!(outcome, Outcome::Disconnected) {
                    self.signed_in = false;
                    self.core.downloads.set_held(true);
                    self.root(ui, 0);
                    self.show(ui, "Plex disconnected");
                    return Ok(());
                }
                if let Outcome::YouTubeRoot(message) = outcome {
                    self.thumbnails.clear();
                    for (_, job) in self.thumbnail_jobs.drain(..) {
                        job.abort();
                    }
                    self.root(ui, crate::navigation::YOUTUBE);
                    self.show(ui, message);
                    return Ok(());
                }
                if id != self.revision {
                    self.dirty = true;
                    return Ok(());
                }
                match outcome {
                    Outcome::Removed => {
                        self.nav.back();
                        self.back(ui);
                        self.show(ui, "Download removed");
                    }
                    Outcome::Refresh(message) => {
                        self.show(ui, message);
                        self.load(ui, false);
                    }
                    Outcome::Selected => {
                        self.back(ui);
                        self.show(ui, "USB drive selected");
                    }
                    Outcome::Playing => self.dirty = true,
                    Outcome::Video(video) if !self.hidden && self.embedded.is_none() => {
                        self.player.video(ui, video)?;
                        self.dirty = true;
                    }
                    Outcome::Stream(stream) if !self.hidden && self.embedded.is_none() => {
                        self.player.stream(ui, stream)?;
                        self.dirty = true;
                    }
                    Outcome::YouTubeBack(message) => {
                        self.back(ui);
                        self.show(ui, message);
                    }
                    Outcome::Video(_)
                    | Outcome::Stream(_)
                    | Outcome::Disconnected
                    | Outcome::YouTubeRoot(_) => {}
                }
            }
            Reply::Drives(id, result) if id == self.scan => {
                self.scanning = false;
                if result.is_err() {
                    self.set_mounted(ui, false);
                    if !self.player.streaming() {
                        self.player.stop(ui);
                    }
                    self.drives.clear();
                    ui.set_disk("Unavailable".into());
                }
                let (drives, active) = result?;
                let disk = active
                    .as_ref()
                    .map(catalog::free_label)
                    .unwrap_or_else(|| match drives.len() {
                        0 => "Disconnected".into(),
                        1 => "1 drive".into(),
                        n => format!("{n} drives"),
                    });
                ui.set_disk(disk.into());
                self.plex_drive = active.as_ref().map(|d| d.root.clone());
                if self
                    .player
                    .video_drive()
                    .is_some_and(|p| !drives.iter().any(|d| d.root == p))
                {
                    self.player.stop(ui);
                }
                if self.nav.frame.page.youtube()
                    && !self
                        .drives
                        .iter()
                        .map(|d| &d.root)
                        .eq(drives.iter().map(|d| &d.root))
                {
                    self.dirty = true;
                }
                self.set_mounted(ui, active.is_some_and(|d| d.writable));
                self.drives = drives;
                if self.nav.frame.page == Page::Drives {
                    self.dirty = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn tick(&mut self, ui: &Home) {
        while let Ok(cmd) = self.commands.try_recv() {
            let reject = self.hidden
                || self.embedded.is_some()
                || self.player.streaming()
                || self.lookup.is_some()
                || !self.core.platform.media_available();
            if reject && let Command::Play(req) = &cmd {
                self.player.reject(req.session_id);
            } else if let Err(e) = self.player.command(ui, cmd) {
                self.show(ui, public_error(e));
            }
        }
        self.player.tick(ui);
        if let Some(message) = self.embedded.as_mut().and_then(Embedded::tick) {
            self.close_embed(ui);
            self.show(ui, message);
        }
        let watching = self.embedded.is_some() || self.player.streaming() || self.lookup.is_some();
        if self.youtube.set_streaming(watching) {
            if !watching {
                self.youtube.request_sync();
                self.youtube.request_feed();
            }
            self.core
                .downloads
                .set_held(watching || !self.signed_in || !self.core.platform.media_available());
            self.dirty = true;
        }
        if self.player.active() {
            self.last_refresh = Instant::now();
        }
        if let Some(error) = self.player.take_failure() {
            self.show(ui, public_error(anyhow::anyhow!(error)));
        }
        while let Ok(reply) = self.rx.try_recv() {
            if let Err(e) = self.reply(ui, reply) {
                self.show(ui, public_error(e));
            }
        }
        for _ in 0..128 {
            use broadcast::error::TryRecvError;
            match self.events.try_recv() {
                Ok(AppEvent::DownloadProgress { speed_bps, .. }) => {
                    ui.set_status(format!("Downloading   ·   {} KiB/s", speed_bps / 1024).into());
                    if matches!(self.nav.frame.page, Page::Queue | Page::Detail(_)) {
                        self.dirty = true;
                    }
                }
                Ok(AppEvent::DownloadStateChanged { .. }) => {
                    ui.set_status("".into());
                    self.dirty = true;
                }
                Ok(AppEvent::Notice { level, message })
                    if level == "error" || level == "warning" =>
                {
                    self.show(ui, public_error(anyhow::anyhow!(message)));
                }
                Ok(AppEvent::NetworkChanged { connected, .. }) => {
                    if connected {
                        self.thumbnail_jobs.retain(|(_, job)| !job.is_finished());
                        self.update_thumbnails();
                    }
                    ui.set_status(if connected {
                        "".into()
                    } else {
                        "Offline".into()
                    });
                }
                Ok(AppEvent::AuthChanged) => {
                    // A Back press may have discarded the page-specific sign-in reply.
                    self.signed_in = self.core.db.account_token().ok().flatten().is_some();
                    self.core.downloads.set_held(
                        watching || !self.signed_in || !self.core.platform.media_available(),
                    );
                    self.dirty = true;
                }
                Ok(AppEvent::WatchStateChanged { .. } | AppEvent::SyncFinished { .. })
                | Err(TryRecvError::Lagged(_)) => self.dirty = true,
                Err(_) => break,
                _ => {}
            }
        }
        if self.toast_until.is_some_and(|at| at <= Instant::now()) {
            self.toast_until = None;
            ui.set_message("".into());
        }
        if !self.scanning && self.last_scan.elapsed() >= Duration::from_secs(12) {
            self.scan_drives();
        }
        if self.youtube.take_queue_change() {
            self.dirty = true;
        }
        let progress = self.youtube.downloading()
            && matches!(
                self.nav.frame.page,
                Page::Queue | Page::Tube(TubePage::Detail(..))
            );
        let account = matches!(self.nav.frame.page, Page::Tube(TubePage::Account));
        if (progress || account || self.nav.frame.page == Page::Updates)
            && self.last_refresh.elapsed() >= Duration::from_secs(2)
        {
            self.dirty = true;
        }
        if self.dirty
            && !self.hidden
            && !self.player.active()
            && self.embedded.is_none()
            && !ui.get_editing()
            && self.pending_action.is_none()
            && self.request.is_none()
            && self.nav.frame.page.local()
            && self.last_refresh.elapsed() >= Duration::from_millis(1200)
        {
            self.load(ui, false);
        }
    }

    pub fn shutdown(&mut self, ui: &Home) {
        for (_, job) in self.thumbnail_jobs.drain(..) {
            job.abort();
        }
        self.hidden = true;
        self.cancel_lookup(ui);
        if let Some(job) = self.request.take() {
            job.abort();
        }
        self.clear_art(ui);
        self.close_embed(ui);
        self.core.shutdown.cancel();
        self.player.stop(ui);
        self.player.flush();
    }
}

fn drive_changed(changed: &std::path::Path, active: Option<&std::path::Path>) -> bool {
    active.is_some_and(|root| changed.as_os_str().is_empty() || changed == root)
}

fn public_error(e: anyhow::Error) -> String {
    let text = e.to_string();
    if text.contains("://") || text.to_ascii_lowercase().contains("token") {
        return "Plex request failed. Check your connection.".into();
    }
    text.lines()
        .next()
        .unwrap_or("Request failed")
        .chars()
        .take(135)
        .collect()
}

pub fn network(app: &Arc<App>, kind: ConnectionType) {
    app::network_changed(
        app,
        NetworkState {
            known: true,
            connected: kind != ConnectionType::Disconnected,
            metered: kind == ConnectionType::Cellular,
        },
    );
}

async fn sign_in(app: &Arc<App>, tx: &Sender<Reply>, revision: u64) -> Result<()> {
    let pin = app.plex.pin_start().await?;
    let pixels = art::pairing(&app.plex.pin_auth_url(&pin))?;
    if tx.send(Reply::Code(revision, pixels)).is_err() {
        bail!("Sign-in closed")
    }
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        match app.plex.pin_sign_in(pin.id).await {
            Ok(true) => {
                adapters::after_sign_in(app);
                return Ok(());
            }
            Ok(false) => {}
            Err(e) if plex_offline_core::plex::is_network_error(&e) => continue,
            Err(e) => return Err(e),
        }
    }
}

pub const MEDIA_KEYS: &[u32] = &[
    key::PLAY,
    key::PAUSE,
    key::STOP,
    key::REWIND,
    key::FAST_FORWARD,
    key::SUBTITLE,
    key::CAPTION,
];

fn key_name(text: &str) -> Option<&'static str> {
    let keys = [
        (key::BACK, "back"),
        (key::OK, "ok"),
        (key::UP, "up"),
        (key::DOWN, "down"),
        (key::LEFT, "left"),
        (key::RIGHT, "right"),
        (key::PLAY, "play"),
        (key::PAUSE, "pause"),
        (key::STOP, "stop"),
        (key::REWIND, "left"),
        (key::FAST_FORWARD, "right"),
        (key::SUBTITLE, "down"),
        (key::CAPTION, "down"),
    ];
    keys.into_iter()
        .find(|(code, _)| tizenforge_slint::slint_key(*code).as_str() == text)
        .map(|(_, name)| name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn only_the_removed_drive_stops_the_decoder() {
        let a = Path::new("/media/a");
        let b = Path::new("/media/b");
        assert!(drive_changed(a, Some(a)));
        assert!(!drive_changed(a, Some(b)));
        assert!(!drive_changed(a, None));
        assert!(drive_changed(Path::new(""), Some(b)));
    }

    #[test]
    fn tv_keys_include_both_enter_and_back_variants() {
        for (k, name) in [
            (key::OK, "ok"),
            (key::ENTER, "ok"),
            (key::BACK, "back"),
            (key::EXIT, "back"),
            (key::SUBTITLE, "down"),
            (key::CAPTION, "down"),
            (key::REWIND, "left"),
            (key::PAUSE, "pause"),
        ] {
            assert_eq!(key_name(&tizenforge_slint::slint_key(k)), Some(name));
        }
        assert_eq!(key_name("other"), None);
    }

    #[test]
    fn errors_hide_urls_and_credentials() {
        for message in [
            "GET http://example.org/failed",
            "X-Plex-Token: example",
            "https://example.org",
        ] {
            assert_eq!(
                public_error(anyhow::anyhow!(message)),
                "Plex request failed. Check your connection."
            );
        }
    }
}
