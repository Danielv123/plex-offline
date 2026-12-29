//! Data for the remote-controlled screens. No Slint objects or Tizen handles
//! cross into the asynchronous Plex jobs.
use crate::{
    playback::fraction,
    storage::{self, Drive},
    videos::Video,
    youtube::{browse, media::Stream},
};
use anyhow::{Context, Result, ensure};
use plex_offline_core::{
    app::App,
    model::{Download, DownloadState as State, Item, ItemRef, Rule, RuleKind},
    player::{self, native::clock},
    plex::Entry,
    web::adapters,
};
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Clone, Debug, PartialEq)]
pub enum Page {
    Home,
    Browse,
    Queue,
    YouTube,
    Tube(browse::Page),
    Settings,
    Updates,
    Drives,
    Rules,
    SignIn,
    Disconnect,
    PictureOff,
    Server(String),
    Deck(String),
    Search(String, String),
    Section {
        server: String,
        section: String,
        start: usize,
    },
    Children(ItemRef, bool),
    Detail(Arc<Film>),
    Remove(i64, String),
}

impl Page {
    pub fn local(&self) -> bool {
        matches!(self, Self::Tube(page) if page.local())
            || matches!(
                self,
                Self::Home
                    | Self::Browse
                    | Self::Queue
                    | Self::YouTube
                    | Self::Settings
                    | Self::Updates
                    | Self::Drives
                    | Self::Rules
                    | Self::Disconnect
                    | Self::PictureOff
                    | Self::Detail(_)
                    | Self::Remove(..)
            )
    }

    pub fn pairing(&self) -> bool {
        matches!(
            self,
            Self::SignIn | Self::Tube(browse::Page::Connect(..) | browse::Page::Phone(..))
        )
    }

    pub fn youtube(&self) -> bool {
        matches!(self, Self::YouTube | Self::Tube(_))
    }
}

#[derive(Clone, Debug)]
pub enum Action {
    Open(Page),
    CheckUpdates,
    CheckPrereleases,
    SaveUpdate,
    SavePrerelease(String),
    CancelUpdate,
    Search(String),
    Reload,
    RefreshServers,
    Disconnect,
    PictureOff,
    Back,
    Exit,
    Samsung,
    YouTube,
    Tube(browse::Action),
    Video(Video),
    Select(PathBuf),
    Play(ItemRef, bool),
    Enqueue(ItemRef),
    Pause(i64),
    Resume(i64),
    Next(i64),
    Remove(i64),
    Watch(ItemRef, bool),
    Keep(ItemRef, String),
    ToggleRule(i64),
    Bandwidth,
    Autoplay,
    Audio,
    Subtitles,
    Sync,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Art {
    GitHubRelease,
    Local(PathBuf),
    Remote(String, String),
    YouTube(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Film {
    pub id: ItemRef,
    pub title: String,
    pub meta: String,
    pub bytes: Option<i64>,
    pub description: String,
    pub art: Option<Art>,
    pub progress: f32,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub title: String,
    pub note: String,
    pub action: Action,
    pub film: Option<Arc<Film>>,
    pub progress: f32,
    pub description: String,
}

impl Row {
    pub fn new(title: impl Into<String>, note: impl Into<String>, action: Action) -> Self {
        Self {
            title: title.into(),
            note: note.into(),
            action,
            film: None,
            progress: 0.,
            description: String::new(),
        }
    }

    fn film(f: Arc<Film>, action: Action) -> Self {
        Self {
            title: f.title.clone(),
            note: f.meta.clone(),
            progress: f.progress,
            action,
            film: Some(f),
            description: String::new(),
        }
    }

    pub fn describe(mut self, text: impl Into<String>) -> Self {
        self.description = text.into();
        self
    }
}

pub fn size(bytes: i64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else if (1..1_000_000).contains(&bytes) {
        format!("{} kB", (bytes + 999) / 1000)
    } else {
        format!("{} MB", bytes.max(0) / 1_000_000)
    }
}

fn metadata(year: Option<i32>, duration: Option<i64>, bytes: Option<i64>) -> String {
    let mut tags = vec![];
    if let Some(y) = year {
        tags.push(y.to_string());
    }
    if let Some(ms) = duration.filter(|&ms| ms > 0) {
        tags.push(clock(ms));
    }
    if let Some(b) = bytes.filter(|&b| b > 0) {
        tags.push(size(b));
    }
    tags.join("   ·   ")
}

impl Film {
    fn local(app: &App, item: Item) -> Arc<Self> {
        let id = item.item_ref();
        let mut meta = metadata(item.year, item.duration_ms, item.part_size);
        let mut progress = 0.;
        if let Some(state) = app.sync.effective_watch(app, &id) {
            if state.watched {
                meta = format!("Watched   ·   {meta}");
            } else if state.view_offset_ms > 0 {
                progress = fraction(state.view_offset_ms, item.duration_ms.unwrap_or(0));
                meta = format!("Resume {}   ·   {meta}", clock(state.view_offset_ms));
            }
        }
        Arc::new(Self {
            id,
            title: item.display_name(),
            meta,
            bytes: item.part_size,
            progress,
            description: item.summary.unwrap_or_default(),
            art: item.local_thumb.map(|p| Art::Local(p.into())),
        })
    }

    fn entry(e: Entry) -> Row {
        let id = ItemRef {
            server_id: e.server_id,
            rating_key: e.rating_key,
        };
        let title = match e.show_title.filter(|_| e.kind == "episode") {
            Some(show) => format!(
                "{show}   S{:02}E{:02}   {}",
                e.season_index.unwrap_or(0),
                e.episode_index.unwrap_or(0),
                e.title
            ),
            None => e.title,
        };
        let mut meta = metadata(e.year, e.duration_ms, e.size_bytes);
        if let Some(n) = e.leaf_count {
            meta = format!("{} / {n} watched", e.viewed_leaf_count.unwrap_or(0));
        } else if e.view_count.unwrap_or(0) > 0 {
            meta = format!("Watched   ·   {meta}");
        }
        let f = Arc::new(Self {
            id: id.clone(),
            title,
            meta,
            bytes: e.size_bytes,
            description: e.summary.unwrap_or_default(),
            art: e.thumb.map(|path| Art::Remote(id.server_id.clone(), path)),
            progress: fraction(e.view_offset_ms.unwrap_or(0), e.duration_ms.unwrap_or(0)),
        });
        let next = match e.kind.as_str() {
            "show" | "season" => Page::Children(id, e.kind == "show"),
            _ => Page::Detail(f.clone()),
        };
        Row::film(f, Action::Open(next))
    }
}

pub fn free_label(d: &Drive) -> String {
    if !d.writable {
        return "Read-only".into();
    }
    d.free
        .map(|b| format!("{} free", size(b as i64)))
        .unwrap_or_else(|| "Connected".into())
}

fn drive_prompt() -> Row {
    Row::new(
        "Choose USB drive",
        "Download storage",
        Action::Open(Page::Drives),
    )
    .describe("Connect an external drive with room for your original Plex files.")
}

fn auth_prompt() -> Row {
    Row::new(
        "Sign in to Plex",
        "Scan with your phone",
        Action::Open(Page::SignIn),
    )
}

fn picture_off() -> Row {
    Row::new(
        "Picture off…",
        "Keep the TV running",
        Action::Open(Page::PictureOff),
    )
}

fn queue_progress(app: &App, d: &Download) -> (String, f32) {
    let (done, rate) = app
        .downloads
        .live_progress(d.id)
        .unwrap_or((d.bytes_done.max(0) as u64, 0));
    let total = d.bytes_total.unwrap_or(0);
    let progress = fraction(done as i64, total);
    let label = match d.state {
        State::Queued => "Queued",
        State::Downloading => "Downloading",
        State::Paused => "Paused",
        State::Completed => "Ready",
        State::Failed => "Failed",
    };
    let amount = if total > 0 {
        format!(
            "{:.0}%   ·   {} / {}",
            progress * 100.,
            size(done as i64),
            size(total)
        )
    } else {
        size(done as i64)
    };
    let eta = if rate > 0 && total > done as i64 {
        format!(
            "   ·   {} left",
            clock((total - done as i64) / rate as i64 * 1000)
        )
    } else {
        String::new()
    };
    (format!("{label}   ·   {amount}{eta}"), progress)
}

fn playback_note(app: &App, r: &ItemRef, resume: i64) -> String {
    let Some(estimate) = app.downloads.readiness(app, r, resume) else {
        return "While downloading".into();
    };
    if estimate.ready {
        return "Ready to play".into();
    }
    match estimate.wait_secs {
        Some(seconds) => format!("Smooth playback in ~{} min", seconds.div_ceil(60).max(1)),
        None => "Buffering time unknown".into(),
    }
}

// Before transfer there is no measured speed. Show the time at the configured
// cap, without guessing a rate when unlimited or extrapolating from other files.
fn download_note(bytes: Option<i64>, limit: u64) -> String {
    let Some(bytes) = bytes.filter(|&b| b > 0 && limit > 0) else {
        return "Original quality".into();
    };
    let minutes = (bytes as u64).div_ceil(limit.saturating_mul(60 * 1024));
    let time = match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    };
    format!("Original   ·   {time} at {}", speed(limit))
}

#[test]
fn transfer_estimates_use_the_size_and_limit_only_when_known() {
    assert_eq!(download_note(None, 320), "Original quality");
    assert_eq!(download_note(Some(1), 0), "Original quality");
    assert_eq!(download_note(Some(-1), 320), "Original quality");
    assert_eq!(
        download_note(Some(1_000_000_000), 320),
        "Original   ·   51 min at 320 KiB/s"
    );
    assert_eq!(
        download_note(Some(5_000_000_000), 320),
        "Original   ·   4 h 15 min at 320 KiB/s"
    );
    assert_eq!(
        download_note(Some(256 * 1024 * 3600), 256),
        "Original   ·   1 h at 256 KiB/s"
    );
}

fn details(app: &Arc<App>, film: &Arc<Film>) -> Result<Vec<Row>> {
    let r = &film.id;
    let mut rows = vec![];
    let item = app.db.item(r)?;
    let download = app.db.download_for(r)?;
    let ready = item.as_ref().is_some_and(|i| i.local_path.is_some());
    let film = item
        .as_ref()
        .filter(|i| i.local_thumb.is_some())
        .map_or_else(|| film.clone(), |i| Film::local(app, i.clone()));
    let state = app.sync.effective_watch(app, r);
    let watched = state.as_ref().is_some_and(|s| s.watched);
    let resume = state.map_or(0, |s| if s.watched { 0 } else { s.view_offset_ms });
    if !app.platform.media_available() {
        rows.push(drive_prompt());
    } else if ready
        || (app.db.account_token()?.is_some()
            && item.as_ref().is_some_and(|i| player::has_partial(app, i))
            && download
                .as_ref()
                .is_some_and(|d| matches!(d.state, State::Downloading | State::Queued)))
    {
        let text = if resume > 0 {
            format!("Resume at {}", clock(resume))
        } else {
            "Play".into()
        };
        rows.push(Row::new(
            text,
            if ready {
                "Offline".into()
            } else {
                playback_note(app, r, resume)
            },
            Action::Play(r.clone(), false),
        ));
        if resume > 0 {
            rows.push(Row::new(
                "Play from start",
                "",
                Action::Play(r.clone(), true),
            ));
        }
    }
    if let Some(d) = &download {
        let (note, progress) = queue_progress(app, d);
        let mut action = match d.state {
            State::Downloading | State::Queued => {
                Some(Row::new("Pause download", note, Action::Pause(d.id)))
            }
            State::Paused | State::Failed => {
                Some(Row::new("Resume download", note, Action::Resume(d.id)))
            }
            State::Completed => None,
        };
        if let Some(mut row) = action.take() {
            row.progress = progress;
            row.description = d.error.clone().unwrap_or_default();
            rows.push(row);
            rows.push(Row::new("Download first", "", Action::Next(d.id)));
        }
    } else if app.platform.media_available() && !ready {
        rows.push(Row::new(
            "Download",
            download_note(film.bytes, app.settings().bandwidth_limit_kbps),
            Action::Enqueue(r.clone()),
        ));
    }
    if item.is_some() {
        rows.push(Row::new(
            if watched {
                "Mark unwatched"
            } else {
                "Mark watched"
            },
            "",
            Action::Watch(r.clone(), !watched),
        ));
    }
    if let Some(d) = download
        && app.platform.media_available()
    {
        rows.push(Row::new(
            "Remove download…",
            "From this TV",
            Action::Open(Page::Remove(d.id, film.title.clone())),
        ));
    }
    for row in &mut rows {
        row.film = Some(film.clone());
    }
    Ok(rows)
}

fn library(app: &Arc<App>) -> Result<Vec<Row>> {
    let mut rows = vec![];
    let signed_in = app.db.account_token()?.is_some();
    if !signed_in {
        rows.push(auth_prompt());
    }
    if !app.platform.media_available() {
        rows.push(drive_prompt());
    }
    let mut local = app
        .db
        .local_items()?
        .into_iter()
        .map(|i| Film::local(app, i))
        .collect::<Vec<_>>();
    local.sort_by_key(|f| f.progress <= 0.);
    if local.is_empty() && signed_in {
        rows.push(Row::new(
            "Browse Plex",
            "Find something to download",
            Action::Open(Page::Browse),
        ));
    }
    if local.is_empty() {
        rows.push(Row::new("YouTube", "", Action::Open(Page::YouTube)));
    }
    for film in local {
        rows.push(Row::film(film.clone(), Action::Open(Page::Detail(film))));
    }
    Ok(rows)
}

fn speed(limit: u64) -> String {
    if limit == 0 {
        "Unlimited".into()
    } else {
        format!("{limit} KiB/s")
    }
}

fn languages(langs: &[String]) -> String {
    if langs.is_empty() {
        "Default".into()
    } else {
        langs.join(", ").to_uppercase()
    }
}

fn settings(app: &App) -> Result<Vec<Row>> {
    let s = app.settings();
    let mut rows = vec![
        Row::new("USB storage", "", Action::Open(Page::Drives)),
        Row::new(
            "App updates",
            env!("CARGO_PKG_VERSION"),
            Action::Open(Page::Updates),
        ),
        Row::new("Automatic downloads", "", Action::Open(Page::Rules)),
        Row::new(
            "Download limit",
            speed(s.bandwidth_limit_kbps),
            Action::Bandwidth,
        ),
        Row::new(
            "Autoplay next episode",
            if s.autoplay_next { "On" } else { "Off" },
            Action::Autoplay,
        ),
        Row::new(
            "Audio languages",
            languages(&s.audio_languages),
            Action::Audio,
        ),
        Row::new(
            "Subtitle languages",
            languages(&s.subtitle_languages),
            Action::Subtitles,
        ),
    ];
    if app.db.account_token()?.is_none() {
        rows.push(auth_prompt());
    } else {
        rows.push(Row::new("Sync with Plex", "", Action::Sync));
        rows.push(Row::new(
            "Disconnect Plex…",
            "",
            Action::Open(Page::Disconnect),
        ));
    }
    rows.push(picture_off());
    rows.push(Row::new(
        "Test video runtime",
        "Offline",
        Action::Tube(browse::Action::Check),
    ));
    rows.push(Row::new("Samsung Home", "", Action::Samsung));
    rows.push(Row::new("Exit Plex Offline", "", Action::Exit));
    Ok(rows)
}

/// Read remote pages only when opened. Returning to a page reuses the list
/// so pressing Back on a slow connection never needs another Plex round trip.
pub async fn load(app: &Arc<App>, page: &Page, title: &str, drives: &[Drive]) -> Result<Vec<Row>> {
    let mut rows = vec![];
    match page {
        Page::Home => return library(app),
        Page::YouTube => return browse::home(app, drives),
        Page::Tube(_) => anyhow::bail!("YouTube page requires a TV session"),
        Page::Settings => return settings(app),
        Page::Updates => {
            return Ok(crate::updates::rows(
                &app.updates.status(),
                app.platform.media_available(),
            ));
        }
        Page::Detail(film) => return details(app, film),
        Page::Browse => {
            if app.db.account_token()?.is_none() {
                return Ok(vec![auth_prompt()]);
            }
            for server in app.db.servers()? {
                rows.push(Row::new(
                    server.name,
                    "Plex server",
                    Action::Open(Page::Server(server.id)),
                ));
            }
            rows.push(Row::new("Refresh servers", "", Action::RefreshServers));
        }
        Page::Queue => {
            if !app.platform.media_available() {
                rows.push(drive_prompt());
            }
            for d in app.db.downloads()? {
                if d.state == State::Completed {
                    continue;
                }
                let key = ItemRef {
                    server_id: d.server_id.clone(),
                    rating_key: d.rating_key.clone(),
                };
                let Some(i) = app.db.item(&key)? else {
                    continue;
                };
                let f = Film::local(app, i);
                let mut row = Row::film(f.clone(), Action::Open(Page::Detail(f)));
                (row.note, row.progress) = queue_progress(app, &d);
                row.description = d.error.unwrap_or_default();
                rows.push(row);
            }
            rows.extend(browse::downloads(&app.db, false)?);
            if rows.is_empty() {
                rows.push(Row::new(
                    "Browse Plex",
                    "Queue is empty",
                    Action::Open(Page::Browse),
                ));
            } else if app.platform.media_available() {
                rows.push(picture_off());
            }
        }
        Page::Drives => {
            let active = storage::active(&app.db, drives)?;
            for d in drives {
                let name = d.root.file_name().unwrap_or_default().to_string_lossy();
                let selected = active == Some(d);
                let label = if selected {
                    format!("Selected   ·   {name}")
                } else {
                    format!("Use {name}")
                };
                rows.push(
                    Row::new(label, free_label(d), Action::Select(d.root.clone()))
                        .describe(format!("{}/Plex Offline TV", d.root.display())),
                );
            }
            rows.push(Row::new(
                "Rescan USB",
                if drives.is_empty() {
                    "No USB drives found"
                } else {
                    ""
                },
                Action::Reload,
            ));
        }
        Page::Rules => {
            for rule in app.db.rules()? {
                let note = if rule.enabled {
                    format!("Next {} unwatched", rule.keep_unwatched)
                } else {
                    "Off".into()
                };
                rows.push(Row::new(rule.title, note, Action::ToggleRule(rule.id)));
            }
            if rows.is_empty() {
                rows.push(Row::new(
                    "Browse shows",
                    "Choose a show to download automatically",
                    Action::Open(Page::Browse),
                ));
            }
        }
        Page::Remove(id, name) => {
            rows.push(Row::new("Keep download", name, Action::Back));
            rows.push(Row::new("Remove from USB", name, Action::Remove(*id)));
        }
        Page::SignIn => rows.push(Row::new("Cancel", "", Action::Back)),
        Page::PictureOff => {
            rows.push(Row::new("Keep picture on", "", Action::Back));
            rows.push(Row::new("Turn picture off", "Press a direction key to wake", Action::PictureOff)
                .describe("The TV stays on for downloads. Its sleep timer and power settings still apply."));
        }
        Page::Disconnect => {
            rows.push(Row::new("Stay signed in", "", Action::Back));
            rows.push(Row::new("Disconnect Plex", "Pause downloads and sync", Action::Disconnect)
                .describe("Saved videos and viewing history stay on this TV. Reconnect with the same Plex account to resume syncing."));
        }
        remote => {
            let sid = match remote {
                Page::Server(s) | Page::Deck(s) | Page::Search(s, _) => s,
                Page::Section { server, .. } => server,
                Page::Children(id, _) => &id.server_id,
                _ => unreachable!(),
            };
            app.downloads.ui_activity();
            let conn = adapters::connect(app, sid, Duration::from_secs(15)).await?;
            let entries = match remote {
                Page::Server(_) => {
                    rows.push(Row::new("Search", "", Action::Search(sid.clone())));
                    rows.push(Row::new(
                        "Continue watching",
                        "",
                        Action::Open(Page::Deck(sid.clone())),
                    ));
                    for s in conn.sections().await? {
                        if !matches!(s.kind.as_str(), "show" | "movie") {
                            continue;
                        }
                        let page = Page::Section {
                            server: sid.clone(),
                            section: s.key,
                            start: 0,
                        };
                        rows.push(Row::new(s.title, "", Action::Open(page)));
                    }
                    return Ok(rows);
                }
                Page::Section {
                    server,
                    section,
                    start,
                } => {
                    let (items, total) = conn
                        .browse(section, *start, 60, Some("titleSort"), false)
                        .await?;
                    let next = start + items.len();
                    rows.extend(items.into_iter().map(Film::entry));
                    if next > *start && next < total {
                        let page = Page::Section {
                            server: server.clone(),
                            section: section.clone(),
                            start: next,
                        };
                        rows.push(Row::new(
                            "Next page",
                            format!("{next} / {total}"),
                            Action::Open(page),
                        ));
                    }
                    return Ok(rows);
                }
                Page::Deck(_) => conn.on_deck().await?,
                Page::Search(_, text) => conn.search(text).await?,
                Page::Children(id, is_show) => {
                    if *is_show {
                        let rule = app.db.rules()?.into_iter().find(|r| {
                            r.kind == RuleKind::Show
                                && r.server_id == id.server_id
                                && r.target_rating_key.as_ref() == Some(&id.rating_key)
                        });
                        let action = rule.as_ref().map_or_else(
                            || Action::Keep(id.clone(), title.into()),
                            |r| Action::ToggleRule(r.id),
                        );
                        let label = if rule.is_some_and(|r| r.enabled) {
                            "Stop automatic downloads"
                        } else {
                            "Download next 3 unwatched"
                        };
                        rows.push(Row::new(label, "Keep watched episodes", action));
                    }
                    conn.children(&id.rating_key).await?
                }
                _ => unreachable!(),
            };
            rows.extend(entries.into_iter().map(Film::entry));
        }
    }
    Ok(rows)
}

pub enum Outcome {
    Refresh(&'static str),
    Removed,
    Selected,
    Disconnected,
    Playing,
    Video(Video),
    Stream(Stream),
    YouTubeBack(&'static str),
    YouTubeRoot(&'static str),
}

fn change_languages(values: &mut Vec<String>) {
    *values = match values.first().map(String::as_str) {
        None => vec!["en".into()],
        Some("en") => vec!["no".into(), "en".into()],
        _ => vec![],
    };
}

pub async fn perform(app: &Arc<App>, action: Action) -> Result<Outcome> {
    use Outcome::Refresh;
    let downloads = &app.downloads;
    let result = match action {
        Action::CheckUpdates => {
            app.updates.check().await;
            Refresh("")
        }
        Action::CheckPrereleases => {
            app.updates.check_prerelease().await;
            Refresh("")
        }
        Action::SaveUpdate => {
            app.updates
                .start(app, plex_offline_core::app::update::Action::SaveKit)?;
            Refresh("")
        }
        Action::SavePrerelease(tag) => {
            app.updates
                .start_prerelease(app, plex_offline_core::app::update::Action::SaveKit, &tag)?;
            Refresh("")
        }
        Action::CancelUpdate => {
            app.updates.cancel();
            Refresh("")
        }
        Action::Disconnect => {
            downloads.hold_and_checkpoint(Duration::from_secs(3)).await;
            app.plex.disconnect()?;
            app.emit(plex_offline_core::model::AppEvent::AuthChanged);
            Outcome::Disconnected
        }
        Action::Video(video) => {
            video.check(&storage::drives()?)?;
            Outcome::Video(video)
        }
        Action::Select(path) => {
            let fresh = storage::drives()?;
            storage::select(&app.db, &path, &fresh)?;
            Outcome::Selected
        }
        Action::RefreshServers => {
            app.plex.refresh_servers().await?;
            Refresh("Servers refreshed")
        }
        Action::Sync => {
            app.sync.trigger();
            downloads.retry_now();
            Refresh("Sync started")
        }
        Action::Play(r, from_start) => {
            let core = app.clone();
            tokio::task::spawn_blocking(move || {
                ensure!(core.platform.media_available(), "Reconnect the USB drive");
                let i = core.db.item(&r)?.context("Title unavailable")?;
                ensure!(
                    i.local_path
                        .as_deref()
                        .is_some_and(|p| std::path::Path::new(p).is_file())
                        || player::has_partial(&core, &i),
                    "Media file unavailable"
                );
                core.player.play(&core, &r, from_start)
            })
            .await??;
            Outcome::Playing
        }
        Action::Enqueue(r) => {
            ensure!(app.platform.media_available(), "Select a USB drive first");
            downloads.enqueue(app, &r, None).await?;
            Refresh("Added to downloads")
        }
        Action::Pause(id) => {
            downloads.pause(app, id)?;
            Refresh("Paused")
        }
        Action::Resume(id) => {
            downloads.resume(app, id)?;
            Refresh("Queued")
        }
        Action::Next(id) => {
            downloads.move_to_top(app, id)?;
            Refresh("Moved to front")
        }
        Action::Remove(id) => {
            downloads.remove(app, id, true).await?;
            Outcome::Removed
        }
        Action::Watch(r, watched) => {
            app.sync.set_watched(app, &r, watched)?;
            Refresh("")
        }
        Action::Keep(id, title) => {
            ensure!(app.platform.media_available(), "Select a USB drive first");
            let rule = Rule {
                id: 0,
                server_id: id.server_id,
                kind: RuleKind::Show,
                target_rating_key: Some(id.rating_key),
                title,
                keep_unwatched: 3,
                delete_watched: false,
                delete_after_hours: 0,
                include_specials: false,
                enabled: true,
                created_at: 0,
            };
            app.db.save_rule(&rule)?;
            app.sync.trigger();
            Refresh("Automatic downloads on")
        }
        Action::ToggleRule(id) => {
            let mut rule = app.db.rule(id)?.context("Rule unavailable")?;
            rule.enabled = !rule.enabled;
            app.db.save_rule(&rule)?;
            app.sync.trigger();
            Refresh(if rule.enabled {
                "Automatic downloads on"
            } else {
                "Automatic downloads off"
            })
        }
        Action::Autoplay | Action::Bandwidth | Action::Audio | Action::Subtitles => {
            let mut s = app.db.settings()?;
            match action {
                Action::Autoplay => s.autoplay_next = !s.autoplay_next,
                Action::Bandwidth => {
                    s.bandwidth_limit_kbps = match s.bandwidth_limit_kbps {
                        0 => 128,
                        128 => 256,
                        256 => 320,
                        _ => 0,
                    }
                }
                Action::Audio => change_languages(&mut s.audio_languages),
                Action::Subtitles => {
                    change_languages(&mut s.subtitle_languages);
                    s.auto_subtitles = !s.subtitle_languages.is_empty();
                }
                _ => unreachable!(),
            }
            app.db.save_settings(&s)?;
            downloads.kick();
            app.subs.kick();
            Refresh("")
        }
        _ => anyhow::bail!("Unavailable action"),
    };
    Ok(result)
}
