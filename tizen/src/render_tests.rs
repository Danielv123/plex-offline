//! Hardware-free layout smoke test using Slint's software backend.
use super::*;
use navigation::Navigation;
use slint::{
    PhysicalSize, Rgb8Pixel,
    platform::{Platform, PlatformError, WindowAdapter, software_renderer::MinimalSoftwareWindow},
};

struct Screen(Rc<MinimalSoftwareWindow>);
impl Platform for Screen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn render_home_and_remote_focus() -> anyhow::Result<()> {
    let screen = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(Screen(screen.clone()))).unwrap();
    let ui = Home::new()?;
    screen.set_size(PhysicalSize::new(1920, 1080));
    let mut nav = Navigation::default();
    let (core, mounted, _temp) = tests::fixture()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let rows = rt.block_on(catalog::load(&core, &catalog::Page::Home, "Home", &[]))?;
    nav.frame.replace(rows);
    nav.draw(&ui);
    ui.set_disk("Disconnected".into());
    ui.show()?;
    let mut pixels = vec![Rgb8Pixel::default(); 1920 * 1080];
    let mut draw = |name: &str| -> anyhow::Result<()> {
        screen.request_redraw();
        assert!(screen.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, 1920);
        }));
        if name == "playback" {
            assert_eq!(pixels[988 * 1920 + 500], Rgb8Pixel::new(255, 178, 52));
        } else {
            assert!(
                pixels
                    .iter()
                    .filter(|p| p.r >= 240 && p.g > 140 && p.b < 95)
                    .count()
                    > 8000
            );
            let hot = match name {
                "feed" => (433, 199),
                "sidebar" => (52, 533),
                "settings" => (433, 510),
                _ => (433, 252),
            };
            assert_eq!(pixels[hot.1 * 1920 + hot.0], Rgb8Pixel::new(255, 178, 52));
            assert_eq!(pixels[100 * 1920 + 10], Rgb8Pixel::new(14, 18, 25));
        }
        if let Some(path) = std::env::var_os("PLEX_TV_SNAPSHOTS") {
            let bytes: Vec<_> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
            image::save_buffer(
                std::path::Path::new(&path).join(format!("{name}.png")),
                &bytes,
                1920,
                1080,
                image::ColorType::Rgb8,
            )?;
        }
        Ok(())
    };
    draw("home")?;
    nav.root(4);
    nav.frame.replace(rt.block_on(catalog::load(
        &core,
        &catalog::Page::Settings,
        "Settings",
        &[],
    ))?);
    nav.step(3);
    nav.draw(&ui);
    draw("settings")?;
    let row = nav
        .frame
        .rows
        .iter()
        .find(|r| matches!(r.action, catalog::Action::Open(catalog::Page::Updates)))
        .unwrap();
    assert_eq!(row.note, core.updates.status().current);
    nav.open(catalog::Page::Updates, row.title.clone());
    use plex_offline_core::app::update::{ReleaseInfo, TV_KIT, UpdateState};
    let mut staged = core.updates.status();
    staged.available = true;
    staged.latest = Some(ReleaseInfo {
        tag: "v0.3.42".into(),
        version: "0.3.42".into(),
        name: "Plex Offline".into(),
        published_at: None,
        notes: String::new(),
        size: Some(33_277_952),
        url: "https://github.com/Danielv123/plex-offline/releases/tag/v0.3.42".into(),
        asset: Some(TV_KIT.into()),
    });
    nav.frame.replace(updates::rows(&staged, true));
    let qr = nav.draw(&ui).unwrap();
    assert_eq!(qr, catalog::Art::GitHubRelease);
    ui.set_disk("78.4 GB free".into());
    ui.set_artwork(slint::Image::from_rgb8(
        rt.block_on(art::load(core.clone(), qr))?,
    ));
    ui.set_show_art(true);
    draw("updates")?;
    nav.step(1);
    staged.state = UpdateState::Downloading;
    staged.bytes_total = Some(33_277_952);
    staged.bytes_done = 11_240_000;
    nav.frame.replace(updates::rows(&staged, true));
    assert_eq!(nav.frame.cursor, 0);
    nav.draw(&ui);
    draw("updating")?;
    nav.step(1);
    staged.state = UpdateState::KitSaved;
    nav.frame.replace(updates::rows(&staged, true));
    assert_eq!(nav.frame.cursor, 0);
    nav.draw(&ui);
    draw("kit")?;
    ui.set_show_art(false);
    assert!(nav.back());
    nav.sidebar = true;
    nav.selected = navigation::YOUTUBE;
    nav.draw(&ui);
    draw("sidebar")?;
    nav.root(navigation::YOUTUBE);
    nav.frame.replace(rt.block_on(catalog::load(
        &core,
        &catalog::Page::YouTube,
        "YouTube",
        &[],
    ))?);
    nav.draw(&ui);
    assert!(ui.get_youtube_preview());
    draw("youtube")?;
    mounted.store(true, std::sync::atomic::Ordering::Release);
    let youtube = youtube::Service::new(core.clone(), _temp.path().into())?;
    let clip = youtube::Clip {
        id: "v12345678_A".into(),
        title: "Winter on the fjord".into(),
    };
    youtube::history::record(&core.db, &clip, 104_000, 430_000, false)?;
    let detail = youtube::browse::Page::Detail(clip.clone(), youtube::browse::Source::Personal);
    nav.open(catalog::Page::Tube(detail.clone()), clip.title);
    nav.frame
        .replace(rt.block_on(youtube::browse::load(&youtube, &detail, &[]))?);
    nav.draw(&ui);
    ui.set_disk("78.4 GB free".into());
    draw("video")?;
    let feed_page =
        youtube::browse::Page::Feed(plex_offline_core::youtube::feed::View::Recommended);
    nav.open(catalog::Page::Tube(feed_page.clone()), "Recommended".into());
    let live = std::env::var_os("PLEX_TV_PUBLIC_PREVIEW").is_some();
    let mut thumbs = std::collections::HashMap::new();
    if live {
        use plex_offline_core::youtube::{Api, feed};
        feed::follow(
            &core.db,
            "UC_x5XG1OV2P6uZZ5FSM9Ttw",
            "Google for Developers",
            true,
        )?;
        assert_eq!(
            rt.block_on(Api::new()?.refresh(&core.db, None, true))?
                .updated,
            1
        );
        let rows = rt.block_on(youtube::browse::load(&youtube, &feed_page, &[]))?;
        for row in rows.iter().take(6) {
            if let Some(catalog::Art::YouTube(id)) = youtube::browse::thumb(&row.action) {
                let pixels = rt.block_on(art::thumbnail(&core, &id))?;
                thumbs.insert(id, slint::Image::from_rgb8(pixels));
            }
        }
        assert_eq!(thumbs.len(), 6);
        nav.frame.replace(rows);
    } else {
        let rows = (0..10)
            .map(|i| {
                let clip = youtube::Clip {
                    id: format!("v12345678_{i}"),
                    title: format!("Video {i}"),
                };
                let page = youtube::browse::Page::Detail(clip, youtube::browse::Source::Public);
                catalog::Row::new(
                    format!("Video {i}"),
                    "Studio  ·  1h ago",
                    catalog::Action::Open(catalog::Page::Tube(page)),
                )
            })
            .collect();
        nav.frame.replace(rows);
    }
    nav.draw_with(&ui, |id| thumbs.get(id).cloned());
    assert!(ui.get_video_grid() && ui.get_show_shortcuts());
    draw("feed")?;
    for key in ["right", "right", "right", "down", "down"] {
        assert!(nav.grid_key(key));
    }
    assert_eq!(nav.frame.cursor, 8);
    assert!(nav.point_at(0, false));
    assert_eq!(nav.frame.cursor, 3);
    assert!(nav.grid_key("left") && nav.sidebar);
    mounted.store(false, std::sync::atomic::Ordering::Release);
    ui.set_disk("Disconnected".into());
    nav.root(0);
    nav.open(catalog::Page::SignIn, "Sign in to Plex".into());
    nav.frame
        .replace(rt.block_on(catalog::load(&core, &catalog::Page::SignIn, "", &[]))?);
    nav.draw(&ui);
    ui.set_artwork(slint::Image::from_rgb8(art::pairing(
        "https://example.org/fixture",
    )?));
    ui.set_pairing(true);
    ui.set_show_art(true);
    draw("pairing")?;
    ui.set_show_art(false);
    ui.set_pairing(false);
    mounted.store(true, std::sync::atomic::Ordering::Release);
    let item = tests::episode();
    core.db.upsert_item(&item)?;
    let id = core.db.enqueue_download(&item.item_ref(), 1, None)?;
    core.db.set_download_progress(id, 1 << 32, item.part_size)?;
    ui.set_pending_count(1);
    ui.set_disk("78.4 GB free".into());
    nav.root(2);
    nav.frame
        .replace(rt.block_on(catalog::load(&core, &catalog::Page::Queue, "", &[]))?);
    nav.draw(&ui);
    draw("downloads")?;
    ui.set_playing(true);
    ui.set_overlay(true);
    ui.set_movie_title(item.display_name().into());
    ui.set_playback_state("Paused    24:10  /  1:05:00".into());
    ui.set_timeline(0.37);
    ui.set_caption("Five minutes until the next ferry.".into());
    draw("playback")?;
    ui.hide()?;
    Ok(())
}
