//! Local file naming: Plex-style library layout with Windows-safe names.
//!
//! - `<media>/TV Shows/<Show>/Season NN/<Show> - SxxEyy - <Title>.<ext>`
//! - `<media>/Movies/<Title> (<Year>)/<Title> (<Year>).<ext>`
use crate::model::{Item, ItemKind};
use std::path::{Path, PathBuf};

/// Max chars of a single folder name.
const MAX_DIR: usize = 100;
/// Max chars of a file name stem (without extension).
const MAX_STEM: usize = 140;

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Make one path component safe on Windows: no invalid chars / control chars,
/// no trailing dots or spaces, no reserved device names, at most `max` chars.
pub fn sanitize_component(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            ':' => out.push_str(" -"),
            '/' | '\\' | '|' => out.push('-'),
            '"' => out.push('\''),
            '<' | '>' | '?' | '*' => {}
            c if (c as u32) < 32 || c == '\u{7f}' => out.push(' '),
            c => out.push(c),
        }
    }
    // Collapse runs of whitespace.
    let mut collapsed = String::with_capacity(out.len());
    let mut prev_space = false;
    for c in out.chars() {
        if c.is_whitespace() {
            if !prev_space {
                collapsed.push(' ');
            }
            prev_space = true;
        } else {
            collapsed.push(c);
            prev_space = false;
        }
    }
    let mut s: String = collapsed.trim().chars().take(max.max(1)).collect();
    loop {
        let t = s.trim_end_matches(['.', ' ']).trim_start();
        if t.len() == s.len() {
            break;
        }
        s = t.to_string();
    }
    if s.is_empty() {
        s = "Unknown".into();
    }
    let base = s
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if RESERVED.contains(&base.as_str()) {
        s.insert(0, '_');
    }
    s
}

/// File extension for an item: from the part key's file name, else the container, else mkv.
pub fn extension(item: &Item) -> String {
    let from_key = item
        .part_key
        .as_deref()
        .map(|k| k.split('?').next().unwrap_or(k))
        .and_then(|k| k.rsplit('/').next())
        .and_then(|f| f.rsplit_once('.').map(|(_, e)| e.to_string()));
    let cand = from_key
        .or_else(|| item.container.clone())
        .unwrap_or_default();
    let clean: String = cand
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    if clean.is_empty() {
        "mkv".into()
    } else {
        clean
    }
}

/// Final path of the finished file for an item below `media_dir`.
pub fn final_path(media_dir: &Path, item: &Item) -> PathBuf {
    let ext = extension(item);
    match item.kind {
        ItemKind::Episode => {
            let show = sanitize_component(
                item.show_title.as_deref().unwrap_or("Unknown Show"),
                MAX_DIR,
            );
            let season = item.season_index.unwrap_or(0).max(0);
            let ep = item.episode_index.unwrap_or(0).max(0);
            let title = sanitize_component(&item.title, MAX_STEM);
            let stem = sanitize_component(
                &format!("{show} - S{season:02}E{ep:02} - {title}"),
                MAX_STEM,
            );
            media_dir
                .join("TV Shows")
                .join(&show)
                .join(format!("Season {season:02}"))
                .join(format!("{stem}.{ext}"))
        }
        ItemKind::Movie => {
            let name = match item.year {
                Some(y) => format!("{} ({})", item.title, y),
                None => item.title.clone(),
            };
            let dir = sanitize_component(&name, MAX_DIR);
            let stem = sanitize_component(&name, MAX_STEM);
            media_dir
                .join("Movies")
                .join(dir)
                .join(format!("{stem}.{ext}"))
        }
    }
}

/// `<final>.part`
pub fn part_path(final_path: &Path) -> PathBuf {
    let mut s = final_path.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Where the offline poster/thumb is stored for an item.
pub fn thumb_path(final_path: &Path, kind: ItemKind) -> PathBuf {
    match kind {
        ItemKind::Movie => final_path.with_file_name("poster.jpg"),
        ItemKind::Episode => final_path.with_extension("jpg"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(show: &str, s: i32, e: i32, title: &str) -> Item {
        Item {
            server_id: "s".into(),
            rating_key: "1".into(),
            kind: ItemKind::Episode,
            title: title.into(),
            year: None,
            summary: None,
            duration_ms: None,
            thumb: None,
            show_title: Some(show.into()),
            show_rating_key: Some("9".into()),
            season_index: Some(s),
            episode_index: Some(e),
            part_key: Some("/library/parts/1/2/file.MKV".into()),
            part_size: Some(10),
            container: Some("mkv".into()),
            local_path: None,
            local_thumb: None,
            updated_at: 0,
        }
    }

    #[test]
    fn download_naming_sanitize() {
        assert_eq!(
            sanitize_component("Star Wars: A New Hope", 100),
            "Star Wars - A New Hope"
        );
        assert_eq!(sanitize_component("What?*<>", 100), "What");
        assert_eq!(sanitize_component("Trailing... ", 100), "Trailing");
        assert_eq!(sanitize_component("CON", 100), "_CON");
        assert_eq!(sanitize_component("nul.txt", 100), "_nul.txt");
        assert_eq!(sanitize_component("a/b\\c|d", 100), "a-b-c-d");
        assert_eq!(sanitize_component("  \t ", 100), "Unknown");
        assert_eq!(sanitize_component("x\u{1}y", 100), "x y");
        assert_eq!(sanitize_component("abcdef. ", 4), "abcd");
        assert_eq!(sanitize_component("ab. cdef", 4), "ab");
        assert_eq!(
            sanitize_component(&"é".repeat(300), 100).chars().count(),
            100
        );
    }

    #[test]
    fn download_naming_paths() {
        let p = final_path(
            Path::new("M"),
            &ep("Doctor Who", 1, 2, "The End of the World?"),
        );
        assert_eq!(
            p,
            Path::new("M")
                .join("TV Shows")
                .join("Doctor Who")
                .join("Season 01")
                .join("Doctor Who - S01E02 - The End of the World.mkv")
        );
        assert_eq!(
            part_path(&p).file_name().unwrap().to_string_lossy(),
            "Doctor Who - S01E02 - The End of the World.mkv.part"
        );
        let mut m = ep("x", 0, 0, "Alien: Covenant");
        m.kind = ItemKind::Movie;
        m.year = Some(2017);
        m.part_key = Some("/library/parts/5/6/file.mp4".into());
        let p = final_path(Path::new("M"), &m);
        assert_eq!(
            p,
            Path::new("M")
                .join("Movies")
                .join("Alien - Covenant (2017)")
                .join("Alien - Covenant (2017).mp4")
        );
        assert_eq!(
            thumb_path(&p, ItemKind::Movie)
                .file_name()
                .unwrap()
                .to_string_lossy(),
            "poster.jpg"
        );
    }
}
