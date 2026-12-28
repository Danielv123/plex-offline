//! Tizen's decoder and its Wayland surface belong to the Slint thread. Core
//! callbacks can look up the next episode, so run those on a separate worker.
use crate::{
    Home,
    videos::Video,
    youtube::{Clip, history, media::Stream},
};
use anyhow::{Result, bail, ensure};
use plex_offline_core::{
    app::{
        App, Platform,
        platform::{Features, Notification},
    },
    player::native::{
        NativeEndReason as End, NativePlayRequest as Request, NativePlayer,
        NativePlayerEvent as Report, clock, lang_rank,
    },
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    time::{Duration, Instant},
};
use tizenforge_app::Application;
use tizenforge_media::{
    AudioStreamFocusState, AudioStreamPolicy, AudioStreamType, MediaEvent, Player,
    PlayerDisplayMode, TrackKind, behavior, focus,
};
use tizenforge_window::screensaver::Hold;

pub enum Command {
    Play(Box<Request>),
    Pause(u64, bool),
    Seek(u64, i64),
    Stop(u64),
}

pub struct TvPlatform {
    pub mounted: Arc<AtomicBool>,
    pub commands: Sender<Command>,
}

impl Platform for TvPlatform {
    fn update_target(&self) -> plex_offline_core::app::update::Target {
        plex_offline_core::app::update::Target::Samsung
    }
    fn update_drive(&self, db: &plex_offline_core::db::Db) -> Result<std::path::PathBuf> {
        crate::storage::update_drive(db, &crate::storage::drives()?)
    }
    fn kind(&self) -> &'static str {
        "tizen"
    }
    fn features(&self) -> Features {
        Features {
            tray: false,
            folder_picker: false,
            autostart: false,
            libmpv_install: false,
            keep_awake: false,
            open_folders: false,
            choose_media_dir: false,
            wifi_only: false,
            open_ui_on_start: false,
            web_port: false,
            open_url_via_api: false,
            background_jobs: false,
            battery_settings: false,
            self_update: false,
        }
    }
    fn media_available(&self) -> bool {
        self.mounted.load(Ordering::Acquire)
    }
    fn notify(&self, _: &Notification) -> bool {
        false
    }
    fn open_path(&self, _: &Path) -> Result<()> {
        bail!("Use the TV library")
    }
    fn open_url(&self, _: &str) -> Result<()> {
        bail!("Use the QR code on your phone")
    }
    fn native_player(&self) -> Option<Arc<dyn NativePlayer>> {
        Some(Arc::new(Bridge(self.commands.clone())))
    }
}

struct Bridge(Sender<Command>);
impl NativePlayer for Bridge {
    fn name(&self) -> &'static str {
        "tizen"
    }
    fn available(&self) -> Result<()> {
        Ok(())
    }
    fn play(&self, req: &Request) -> Result<()> {
        // The Tizen player does not support arbitrary HTTP headers. The range
        // server uses a session URL, so never forward Plex credentials here.
        ensure!(
            req.headers.is_empty()
                && match req.source.as_str() {
                    "local" => Path::new(&req.uri).is_absolute(),
                    "partial" => partial_uri(&req.uri),
                    _ => false,
                },
            "Queue this title for download before playing it"
        );
        self.0
            .send(Command::Play(Box::new(req.clone())))
            .map_err(|_| anyhow::anyhow!("TV player closed"))
    }
    fn stop(&self, id: u64) {
        let _ = self.0.send(Command::Stop(id));
    }
    fn set_paused(&self, id: u64, paused: bool) -> Result<()> {
        self.0
            .send(Command::Pause(id, paused))
            .map_err(|_| anyhow::anyhow!("TV player closed"))
    }
    fn seek(&self, id: u64, ms: i64) -> Result<()> {
        self.0
            .send(Command::Seek(id, ms))
            .map_err(|_| anyhow::anyhow!("TV player closed"))
    }
}

// The core issues exactly /media/<session token>/<encoded file name>.
// No remote address, query or credentials may reach the TV decoder.
fn partial_uri(uri: &str) -> bool {
    let Some(tail) = uri.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let Some((port, resource)) = tail.split_once("/media/") else {
        return false;
    };
    let Some((token, name)) = resource.split_once('/') else {
        return false;
    };
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
        && token.len() == 32
        && token.bytes().all(|b| b.is_ascii_hexdigit())
        && !name.is_empty()
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', '?', '#'])
        && !name.contains(char::is_control)
}

enum Media {
    Plex(Box<Request>),
    Usb(Video),
    Stream(Stream),
}

enum Feedback {
    Plex(u64, Report),
    Bookmark(Clip, i64, i64, bool),
    BeginInterval(String, i64, i64),
    Flush(Sender<()>),
}

impl Media {
    fn begin_interval(&self, tx: &Sender<Feedback>, position: i64, duration: i64) {
        let id = match self {
            Self::Plex(_) => return,
            Self::Usb(v) => &v.id,
            Self::Stream(s) => &s.clip.id,
        };
        let _ = tx.send(Feedback::BeginInterval(id.clone(), position, duration));
    }
    fn title(&self) -> &str {
        match self {
            Self::Plex(req) => &req.title,
            Self::Usb(video) => &video.title,
            Self::Stream(stream) => &stream.clip.title,
        }
    }
    fn session(&self) -> Option<u64> {
        match self {
            Self::Plex(req) => Some(req.session_id),
            Self::Usb(_) | Self::Stream(_) => None,
        }
    }
    fn feedback(&self, event: Report) -> Option<Feedback> {
        let clip = match self {
            Self::Plex(req) => return Some(Feedback::Plex(req.session_id, event)),
            Self::Usb(v) => Clip {
                id: v.id.clone(),
                title: v.title.clone(),
            },
            Self::Stream(s) => s.clip.clone(),
        };
        match event {
            Report::Ended {
                position_ms,
                duration_ms,
                reason,
                ..
            } => Some(Feedback::Bookmark(
                clip,
                position_ms,
                duration_ms,
                reason == End::Eof,
            )),
            Report::Progress {
                position_ms,
                duration_ms,
                paused,
            } if paused || position_ms / 1000 % 5 == 0 => {
                Some(Feedback::Bookmark(clip, position_ms, duration_ms, false))
            }
            _ => None,
        }
    }
}

struct Movie {
    decoder: Player,
    sound: AudioStreamPolicy,
    media: Media,
    ready: bool,
    paused: bool,
    buffering: Option<u8>,
    position: i64,
    duration: i64,
    last_tick: Instant,
    has_captions: bool,
    captions: bool,
    caption_end: Option<Instant>,
    controls_until: Instant,
    notice: Option<(String, Instant)>,
    awake: Option<Hold>,
}

impl Movie {
    fn open(app: &Application, surface: u32, media: Media) -> Result<Self> {
        let sound = AudioStreamPolicy::new(app, AudioStreamType::Media)?;
        let decoder = Player::new(app)?;
        decoder.apply_stream_policy(&sound)?;
        let (position, duration, subtitle) = match &media {
            Media::Plex(req) => {
                decoder.set_uri(&req.uri)?;
                let sub = req
                    .subtitles
                    .iter()
                    .find(|s| s.selected && Path::new(&s.uri).is_absolute());
                (req.start_ms, req.duration_ms, sub)
            }
            Media::Usb(v) => {
                decoder.set_uri(
                    v.path
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("Invalid USB path"))?,
                )?;
                (v.position, 0, None)
            }
            Media::Stream(s) => {
                decoder.set_uri(&s.uri)?;
                (s.position, s.duration, None)
            }
        };
        decoder.set_display(surface, 0, 0, 1920, 1080)?;
        decoder.set_display_mode(PlayerDisplayMode::LetterBox)?;
        let has_captions = subtitle.is_some_and(|sub| match decoder.set_subtitle_file(&sub.uri) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("Sidecar subtitles unavailable: {e}");
                false
            }
        });
        decoder.prepare_async()?;
        Ok(Self {
            decoder,
            sound,
            position,
            duration,
            media,
            ready: false,
            paused: false,
            buffering: None,
            has_captions,
            captions: has_captions,
            last_tick: Instant::now(),
            caption_end: None,
            notice: None,
            controls_until: Instant::now() + Duration::from_secs(4),
            awake: None,
        })
    }

    fn start(&mut self) -> Result<()> {
        self.duration = self
            .decoder
            .duration()
            .map(millis)
            .unwrap_or(0)
            .max(self.duration);
        if let Media::Plex(req) = &self.media {
            let audio = TrackKind::Audio;
            let count = self.decoder.track_count(audio).unwrap_or(0);
            if let Some((_, index)) = (0..count)
                .filter_map(|n| {
                    let lang = self.decoder.track_language(audio, n).ok()?;
                    Some((lang_rank(Some(&lang), &req.audio_languages)?, n))
                })
                .min()
            {
                let _ = self.decoder.select_track(audio, index);
            }
        }
        self.sound
            .acquire_focus(focus::PLAYBACK, behavior::NONE, "")?;
        self.decoder.start()?;
        if self.position > 0 && (self.duration <= 0 || self.position < self.duration) {
            self.decoder
                .set_position(Duration::from_millis(self.position as u64), true)?;
        }
        self.ready = true;
        self.buffering = None;
        self.awake = Some(Hold::new());
        self.last_tick = Instant::now();
        Ok(())
    }

    fn sample(&mut self) {
        if self.ready
            && let Ok(t) = self.decoder.position()
        {
            let ms = millis(t);
            if ms > self.position {
                self.buffering = None;
            }
            self.position = ms;
        }
    }

    fn report(&self, channel: &Sender<Feedback>, event: Report) {
        if let Some(feedback) = self.media.feedback(event) {
            let _ = channel.send(feedback);
        }
    }

    fn progress(&self, channel: &Sender<Feedback>) {
        self.report(
            channel,
            Report::Progress {
                position_ms: self.position,
                duration_ms: self.duration,
                paused: self.paused,
            },
        );
    }

    fn notice(&mut self, text: String) {
        self.controls_until = Instant::now() + Duration::from_secs(4);
        self.notice = Some((text, self.controls_until));
    }
}

impl Drop for Movie {
    fn drop(&mut self) {
        let _ = self.decoder.stop();
        let _ = self
            .sound
            .release_focus(focus::PLAYBACK, behavior::NONE, "");
    }
}

fn millis(d: Duration) -> i64 {
    d.as_millis().min(i64::MAX as u128) as i64
}

pub struct Playback {
    app: Application,
    surface: u32,
    reports: Sender<Feedback>,
    movie: Option<Movie>,
    failure: Option<String>,
}

enum Control {
    Pause(bool),
    Seek(i64),
    Stop,
}

impl Playback {
    pub fn new(
        app: &Application,
        surface: u32,
        core: Arc<App>,
        rt: tokio::runtime::Handle,
    ) -> Self {
        let (reports, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _guard = rt.enter();
            for feedback in rx {
                match feedback {
                    Feedback::Plex(id, event) => {
                        core.player.native_event(id, event);
                    }
                    Feedback::Bookmark(clip, position, duration, eof) => {
                        if let Err(e) = history::record(&core.db, &clip, position, duration, eof) {
                            log::warn!("Could not save video position: {e}");
                        }
                    }
                    Feedback::BeginInterval(id, position, duration) => {
                        let _ = plex_offline_core::youtube::innertube::begin_interval(
                            &core.db, &id, position, duration,
                        );
                    }
                    Feedback::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self {
            app: app.clone(),
            surface,
            reports,
            movie: None,
            failure: None,
        }
    }

    pub fn active(&self) -> bool {
        self.movie.is_some()
    }
    pub fn take_failure(&mut self) -> Option<String> {
        self.failure.take()
    }
    pub fn video_drive(&self) -> Option<&Path> {
        match &self.movie.as_ref()?.media {
            Media::Usb(v) => Some(&v.drive),
            Media::Plex(_) | Media::Stream(_) => None,
        }
    }

    pub fn reject(&self, id: u64) {
        let _ = self.reports.send(Feedback::Plex(
            id,
            Report::Ended {
                position_ms: -1,
                duration_ms: 0,
                reason: End::Stopped,
                error: None,
            },
        ));
    }

    pub fn video(&mut self, ui: &Home, video: Video) -> Result<()> {
        self.open(ui, Media::Usb(video))
    }

    pub fn stream(&mut self, ui: &Home, stream: Stream) -> Result<()> {
        self.open(ui, Media::Stream(stream))
    }

    pub fn streaming(&self) -> bool {
        matches!(
            self.movie.as_ref().map(|m| &m.media),
            Some(Media::Stream(_))
        )
    }

    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        let _ = self.reports.send(Feedback::Flush(tx));
        let _ = rx.recv_timeout(Duration::from_millis(450));
    }

    fn open(&mut self, ui: &Home, media: Media) -> Result<()> {
        self.stop(ui);
        let id = media.session();
        ui.set_movie_title(media.title().into());
        match Movie::open(&self.app, self.surface, media) {
            Ok(movie) => self.movie = Some(movie),
            Err(e) => {
                if let Some(id) = id {
                    let _ = self.reports.send(Feedback::Plex(
                        id,
                        Report::Ended {
                            position_ms: -1,
                            duration_ms: 0,
                            reason: End::Error,
                            error: Some(e.to_string()),
                        },
                    ));
                }
                return Err(e);
            }
        }
        ui.set_playing(true);
        ui.set_overlay(true);
        ui.set_playback_state("Opening…".into());
        ui.set_timeline(0.0);
        Ok(())
    }

    pub fn command(&mut self, ui: &Home, command: Command) -> Result<()> {
        let session = self.movie.as_ref().and_then(|m| m.media.session());
        let control = match command {
            Command::Play(req) => return self.open(ui, Media::Plex(req)),
            Command::Stop(id) if session == Some(id) => Control::Stop,
            Command::Pause(id, paused) if session == Some(id) => Control::Pause(paused),
            Command::Seek(id, ms) if session == Some(id) => Control::Seek(ms),
            _ => return Ok(()),
        };
        self.control(ui, control)
    }

    fn control(&mut self, ui: &Home, control: Control) -> Result<()> {
        let Some(m) = &mut self.movie else {
            return Ok(());
        };
        match control {
            Control::Stop => {
                self.stop(ui);
                return Ok(());
            }
            Control::Pause(paused) if m.ready && m.paused != paused => {
                if paused {
                    m.decoder.pause()?;
                } else {
                    if m.sound.focus_state()?.0 != AudioStreamFocusState::Acquired {
                        m.sound.acquire_focus(focus::PLAYBACK, behavior::NONE, "")?;
                    }
                    m.decoder.start()?;
                }
                m.awake = (!paused).then(Hold::new);
                m.paused = paused;
                m.sample();
                if !paused {
                    m.media
                        .begin_interval(&self.reports, m.position, m.duration);
                }
            }
            Control::Seek(ms) if m.ready => {
                let ms = ms
                    .max(0)
                    .min(if m.duration > 0 { m.duration } else { i64::MAX });
                m.decoder
                    .set_position(Duration::from_millis(ms as u64), true)?;
                m.media.begin_interval(&self.reports, ms, m.duration);
                m.position = ms;
                m.caption_end = None;
                ui.set_caption("".into());
            }
            _ => return Ok(()),
        }
        m.controls_until = Instant::now() + Duration::from_secs(3);
        m.progress(&self.reports);
        self.draw(ui);
        Ok(())
    }

    pub fn key(&mut self, ui: &Home, key: &str) -> Result<()> {
        let Some(m) = &mut self.movie else {
            return Ok(());
        };
        let control = match key {
            "back" | "stop" => Control::Stop,
            "ok" | "toggle" => Control::Pause(!m.paused),
            "pause" => Control::Pause(true),
            "play" => Control::Pause(false),
            "left" => Control::Seek(m.position.saturating_sub(10_000)),
            "right" => Control::Seek(m.position.saturating_add(30_000)),
            "up" if m.ready => {
                let kind = TrackKind::Audio;
                let n = m.decoder.track_count(kind)?;
                if n > 1 {
                    let index = (m.decoder.current_track(kind)? + 1) % n;
                    m.decoder.select_track(kind, index)?;
                    let lang = m.decoder.track_language(kind, index).unwrap_or_default();
                    m.notice(format!("Audio {} / {n}   {lang}", index + 1));
                } else {
                    m.notice("One audio track".into());
                }
                self.draw(ui);
                return Ok(());
            }
            "down" if m.ready => {
                m.captions = m.has_captions && !m.captions;
                ui.set_caption("".into());
                m.caption_end = None;
                m.notice(
                    if !m.has_captions {
                        "No sidecar subtitles"
                    } else if m.captions {
                        "Subtitles on"
                    } else {
                        "Subtitles off"
                    }
                    .into(),
                );
                self.draw(ui);
                return Ok(());
            }
            _ => {
                m.controls_until = Instant::now() + Duration::from_secs(4);
                return Ok(());
            }
        };
        self.control(ui, control)
    }

    pub fn event(&mut self, ui: &Home, event: &MediaEvent) {
        let Some(m) = &mut self.movie else { return };
        let id = m.decoder.id();
        match event {
            MediaEvent::PlayerPrepared { player } if *player == id && !m.ready => {
                if let Err(e) = m.start() {
                    self.finish(ui, End::Error, Some(e.to_string()));
                } else {
                    m.media
                        .begin_interval(&self.reports, m.position, m.duration);
                    m.report(
                        &self.reports,
                        Report::Loaded {
                            duration_ms: m.duration,
                        },
                    );
                    self.draw(ui);
                }
            }
            MediaEvent::PlayerSubtitle {
                player,
                text,
                duration,
            } if *player == id && m.captions => {
                ui.set_caption(text.trim().into());
                m.caption_end = Instant::now().checked_add(*duration);
            }
            MediaEvent::PlaybackCompleted { player } if *player == id => {
                self.finish(ui, End::Eof, None)
            }
            MediaEvent::PlayerBuffering { player, percent } if *player == id => {
                m.buffering = (*percent < 100).then_some(*percent);
                if m.ready {
                    self.draw(ui);
                }
            }
            MediaEvent::AudioFocusChanged(change)
                if change.policy == m.sound.id()
                    && change.focus & focus::PLAYBACK != 0
                    && change.state == AudioStreamFocusState::Released =>
            {
                // Another app needs audio. Never resume solely because focus returns.
                if self.control(ui, Control::Pause(true)).is_err() {
                    self.stop(ui);
                }
            }
            MediaEvent::PlayerInterrupted { player } if *player == id => self.stop(ui),
            MediaEvent::PlayerError { player, code } if *player == id => {
                self.finish(ui, End::Error, Some(format!("TV decoder error {code}")));
            }
            _ => {}
        }
    }

    pub fn tick(&mut self, ui: &Home) {
        let Some(m) = &mut self.movie else { return };
        if !m.ready {
            if m.last_tick.elapsed() > Duration::from_secs(120) {
                self.finish(ui, End::Error, Some("Timed out opening media".into()));
            }
            return;
        }
        if m.caption_end.is_some_and(|at| at <= Instant::now()) {
            m.caption_end = None;
            ui.set_caption("".into());
        }
        if m.last_tick.elapsed() >= Duration::from_secs(1) {
            m.sample();
            m.last_tick = Instant::now();
            if !m.paused {
                m.progress(&self.reports);
            }
            self.draw(ui);
        }
    }

    fn draw(&self, ui: &Home) {
        let Some(m) = &self.movie else { return };
        ui.set_overlay(m.paused || m.buffering.is_some() || Instant::now() < m.controls_until);
        ui.set_timeline(fraction(m.position, m.duration));
        let title = match &m.notice {
            Some((text, until)) if *until > Instant::now() => text.as_str(),
            _ => m.media.title(),
        };
        ui.set_movie_title(title.into());
        let state = match (m.paused, m.buffering) {
            (true, _) => "Paused    ".into(),
            (false, Some(n)) => format!("Buffering {n}%    "),
            _ => String::new(),
        };
        ui.set_playback_state(
            format!("{state}{}  /  {}", clock(m.position), clock(m.duration)).into(),
        );
    }

    pub fn stop(&mut self, ui: &Home) {
        self.finish(ui, End::Stopped, None);
    }

    fn finish(&mut self, ui: &Home, reason: End, error: Option<String>) {
        let Some(mut m) = self.movie.take() else {
            return;
        };
        let before = m.position;
        m.sample();
        // Some decoders rewind on completion. Preserve the last actual sample
        // so the core can still distinguish a real end from a truncated file.
        if reason == End::Eof {
            m.position = m.position.max(before);
        }
        self.failure = error.clone();
        m.report(
            &self.reports,
            Report::Ended {
                position_ms: if m.ready { m.position } else { -1 },
                duration_ms: m.duration,
                reason,
                error,
            },
        );
        ui.set_playing(false);
        ui.set_caption("".into());
    }
}

pub fn fraction(done: i64, total: i64) -> f32 {
    if total <= 0 {
        0.
    } else {
        (done.max(0) as f64 / total as f64).min(1.) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_playback_is_a_loopback_media_request() {
        let token = "0a".repeat(16);
        assert!(partial_uri(&format!(
            "http://127.0.0.1:32123/media/{token}/episode%201.mkv"
        )));
        for url in [
            format!("http://127.0.0.1:0/media/{token}/video.mp4"),
            format!("http://127.0.0.1:3123@localhost/media/{token}/video.mp4"),
            format!("http://127.0.0.1:3123/media/{token}/video.mp4?query"),
            format!("http://example.org:3123/media/{token}/video.mp4"),
            "http://127.0.0.1:3123/media/short/video.mp4".into(),
            "http://127.0.0.1:3123/api/status".into(),
        ] {
            assert!(!partial_uri(&url));
        }
    }

    #[test]
    fn usb_bookmarks_never_reach_plex() {
        let media = Media::Usb(Video {
            drive: "/media/usb".into(),
            path: "/media/usb/video.mp4".into(),
            title: "Local video".into(),
            id: "tv_test_001".into(),
            size: 1024,
            position: 0,
        });
        assert_eq!(media.session(), None);
        assert!(
            media
                .feedback(Report::Loaded {
                    duration_ms: 90_000
                })
                .is_none()
        );
        for reason in [End::Eof, End::Stopped, End::Error] {
            let event = Report::Ended {
                position_ms: 44200,
                duration_ms: 90_000,
                reason,
                error: None,
            };
            assert!(
                matches!(media.feedback(event), Some(Feedback::Bookmark(clip, 44200, 90000, eof)) if clip.id=="tv_test_001" && eof==(reason==End::Eof))
            );
        }
    }
}
