//! Decode thumbnails on a worker with bounded file, response and pixel sizes.
//! QR images are generated in memory, with no remote image service.
use crate::catalog::Art;
use anyhow::{Result, ensure};
use image::{ImageReader, Limits};
use plex_offline_core::{app::App, web::adapters};
use qrcode::{Color, QrCode};
use slint::{Rgb8Pixel, SharedPixelBuffer};
use std::{
    io::{Cursor, Read},
    sync::Arc,
    time::Duration,
};

pub type Pixels = SharedPixelBuffer<Rgb8Pixel>;
const LIMIT: usize = 4 * 1024 * 1024;

pub fn pairing(url: &str) -> Result<Pixels> {
    let qr = QrCode::new(url)?;
    let side = qr.width() + 8;
    let mut pixels = Pixels::new(side as u32, side as u32);
    let data = pixels.make_mut_slice();
    data.fill(Rgb8Pixel::new(255, 255, 255));
    for y in 0..qr.width() {
        for x in 0..qr.width() {
            if qr[(x, y)] == Color::Dark {
                data[(y + 4) * side + x + 4] = Rgb8Pixel::new(0, 0, 0);
            }
        }
    }
    Ok(pixels)
}

fn decode(bytes: Vec<u8>) -> Result<Pixels> {
    ensure!(bytes.len() <= LIMIT, "Image too large");
    let mut limits = Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(24 * 1024 * 1024);
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    reader.limits(limits);
    let d = reader.decode()?;
    let small = if d.width() > 600 || d.height() > 720 {
        d.thumbnail(600, 720)
    } else {
        d
    };
    let rgb = small.to_rgb8();
    Ok(Pixels::clone_from_slice(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
    ))
}

pub async fn thumbnail(core: &App, id: &str) -> Result<Pixels> {
    let bytes = plex_offline_core::youtube::thumb::load(core, id).await?;
    tokio::task::spawn_blocking(move || decode(bytes)).await?
}

pub async fn load(core: Arc<App>, art: Art) -> Result<Pixels> {
    // Avoid a new transcode for each row traversed while holding a key.
    tokio::time::sleep(Duration::from_millis(270)).await;
    let mut bytes = Vec::new();
    match art {
        Art::GitHubRelease => {
            return pairing(&format!(
                "https://github.com/{}/releases/latest",
                plex_offline_core::app::update::REPO
            ));
        }
        Art::YouTube(id) => return thumbnail(&core, &id).await,
        Art::Local(path) => {
            ensure!(core.platform.media_available(), "USB unavailable");
            return tokio::task::spawn_blocking(move || {
                ensure!(
                    path.symlink_metadata()?.is_file(),
                    "Expected a thumbnail file"
                );
                std::fs::File::open(path)?
                    .take((LIMIT + 1) as u64)
                    .read_to_end(&mut bytes)?;
                decode(bytes)
            })
            .await?;
        }
        Art::Remote(sid, path) => {
            ensure!(
                path.starts_with("/library/") && !path.contains(".."),
                "Invalid Plex image"
            );
            let url = format!(
                "/photo/:/transcode?width=560&height=720&upscale=0&url={}",
                urlencoding::encode(&path)
            );
            let conn = adapters::connect(&core, &sid, Duration::from_secs(8)).await?;
            let mut response = conn.get_stream(&url, None).await?;
            while let Some(chunk) = response.chunk().await? {
                ensure!(chunk.len() <= LIMIT - bytes.len(), "Image too large");
                bytes.extend_from_slice(&chunk);
            }
        }
    }
    tokio::task::spawn_blocking(move || decode(bytes)).await?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qr_has_quiet_zone_and_finder_patterns() -> Result<()> {
        let qr = pairing("https://app.plex.tv/auth#?code=EXAMPLE")?;
        let w = qr.width() as usize;
        assert_eq!(w, qr.height() as usize);
        let data = qr.as_slice();
        assert!(data[..4 * w].iter().all(|p| p.r == 255));
        assert!(data[4 * w + 4..4 * w + 11].iter().all(|p| p.r == 0));
        Ok(())
    }
    #[test]
    fn valid_and_invalid_thumbnail() -> Result<()> {
        let p = decode(include_bytes!("../icon.png").to_vec())?;
        assert!(p.width() > 0 && p.height() <= 720);
        assert!(decode(vec![0; 32]).is_err());
        assert!(decode(vec![0; LIMIT + 1]).is_err());
        Ok(())
    }
}
