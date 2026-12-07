//! Subtitle file handling: naming next to the video, charset decoding, format sniffing,
//! line-ending normalisation and atomic writes.
use super::lang;
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Text subtitle formats we keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Srt,
    Ass,
    Ssa,
    Vtt,
}

impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Format::Srt => "srt",
            Format::Ass => "ass",
            Format::Ssa => "ssa",
            Format::Vtt => "vtt",
        }
    }
}

/// Codecs that are text based and worth fetching as sidecars.
pub fn is_text_codec(codec: Option<&str>) -> bool {
    match codec.map(|c| c.to_ascii_lowercase()) {
        None => true, // unknown: try and validate
        Some(c) => matches!(
            c.as_str(),
            "srt" | "subrip" | "ass" | "ssa" | "vtt" | "webvtt" | "txt" | "text" | "mov_text"
        ),
    }
}

/// `<video basename>.<lang>[.forced][.sdh].<ext>` next to the video. `variant` > 0 inserts a
/// counter before the language (`Movie.2.en.srt`) so the language stays the last tag.
pub fn build_path(
    video: &Path,
    language: Option<&str>,
    forced: bool,
    sdh: bool,
    ext: &str,
    variant: u32,
) -> PathBuf {
    let dir = video.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = video
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".into());
    dir.join(build_name(&stem, language, forced, sdh, ext, variant))
}

pub fn build_name(
    stem: &str,
    language: Option<&str>,
    forced: bool,
    sdh: bool,
    ext: &str,
    variant: u32,
) -> String {
    let mut name = stem.to_string();
    if variant > 0 {
        name.push_str(&format!(".{}", variant + 1));
    }
    name.push('.');
    name.push_str(&language.map(lang::file_tag).unwrap_or_else(|| "und".into()));
    if forced {
        name.push_str(".forced");
    }
    if sdh {
        name.push_str(".sdh");
    }
    name.push('.');
    name.push_str(ext);
    name
}

/// Parsed tags of a subtitle file name relative to its video (for imports / discovery).
#[derive(Debug, Default, PartialEq)]
pub struct NameTags {
    pub language: Option<String>,
    pub forced: bool,
    pub sdh: bool,
}

/// Guess language/forced/sdh from a file name like `Show.S01E01.en.forced.srt`.
pub fn parse_name_tags(file_name: &str) -> NameTags {
    let mut tags = NameTags::default();
    let mut parts: Vec<&str> = file_name.split('.').collect();
    if parts.len() > 1 {
        parts.pop(); // extension
    }
    // Look at up to the last 3 dot-components.
    for p in parts.iter().rev().take(3) {
        let l = p.trim().to_ascii_lowercase();
        match l.as_str() {
            "forced" | "foreign" => tags.forced = true,
            "sdh" | "hi" | "cc" | "hearing" => tags.sdh = true,
            "default" => {}
            _ => {
                if tags.language.is_none() {
                    if let Some(found) = lang::lookup(&l) {
                        tags.language = Some(found.code3.to_string());
                    }
                }
            }
        }
    }
    tags
}

/// Decode subtitle bytes to text: BOM (UTF-8/UTF-16), BOM-less UTF-16 heuristics, strict UTF-8,
/// then the legacy code page typical for `language` (Windows-1252 by default).
pub fn decode(bytes: &[u8], language: Option<&str>) -> String {
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (text, _) = enc.decode_without_bom_handling(&bytes[bom_len..]);
        return text.into_owned();
    }
    if let Some(enc) = sniff_utf16(bytes) {
        let (text, _) = enc.decode_without_bom_handling(bytes);
        return text.into_owned();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let label = lang::legacy_encoding(language);
    let enc = encoding_rs::Encoding::for_label(label.as_bytes())
        .filter(|e| *e != encoding_rs::UTF_8)
        .unwrap_or(encoding_rs::WINDOWS_1252);
    let (text, _, _) = enc.decode(bytes);
    text.into_owned()
}

/// UTF-16 without BOM: ASCII-heavy text has a NUL in every other byte.
fn sniff_utf16(bytes: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    let n = bytes.len().min(4096) & !1;
    if n < 8 {
        return None;
    }
    let (mut even, mut odd) = (0usize, 0usize);
    for (i, b) in bytes[..n].iter().enumerate() {
        if *b == 0 {
            if i % 2 == 0 {
                even += 1
            } else {
                odd += 1
            }
        }
    }
    let half = n / 2;
    if odd * 10 >= half * 6 && even * 10 < half {
        Some(encoding_rs::UTF_16LE)
    } else if even * 10 >= half * 6 && odd * 10 < half {
        Some(encoding_rs::UTF_16BE)
    } else {
        None
    }
}

/// Normalise line endings to CRLF and strip a stray BOM / NULs.
pub fn normalize(text: &str) -> String {
    let t = text.trim_start_matches('\u{feff}').replace('\0', "");
    let t = t.replace("\r\n", "\n").replace('\r', "\n");
    let t = t.trim_end_matches('\n');
    let mut out = String::with_capacity(t.len() + t.len() / 20 + 2);
    for line in t.split('\n') {
        out.push_str(line);
        out.push_str("\r\n");
    }
    out
}

/// Recognise the subtitle format of decoded text. None = not a subtitle we understand
/// (HTML error page, binary, empty, ...).
pub fn detect_format(text: &str) -> Option<Format> {
    let head = text.trim_start_matches('\u{feff}').trim_start();
    if head.is_empty() {
        return None;
    }
    if head.starts_with("WEBVTT") {
        return Some(Format::Vtt);
    }
    let lower_head: String = head
        .chars()
        .take(4096)
        .collect::<String>()
        .to_ascii_lowercase();
    if lower_head.contains("[script info]")
        || lower_head.contains("[v4+ styles]")
        || lower_head.contains("[v4 styles]")
    {
        let ass = lower_head.contains("[v4+ styles]") || lower_head.contains("scripttype: v4.00+");
        let has_events =
            text.contains("Dialogue:") || text.to_ascii_lowercase().contains("[events]");
        if has_events {
            return Some(if ass { Format::Ass } else { Format::Ssa });
        }
        return None;
    }
    if lower_head.starts_with("<!doctype")
        || lower_head.starts_with("<html")
        || lower_head.starts_with('{')
    {
        return None;
    }
    let cues = text.lines().filter(|l| is_srt_timing(l)).take(2).count();
    if cues >= 1 {
        return Some(Format::Srt);
    }
    None
}

/// `00:01:02,345 --> 00:01:04,000` (also tolerates `.` and missing hour padding).
fn is_srt_timing(line: &str) -> bool {
    let Some((a, b)) = line.split_once("-->") else {
        return false;
    };
    let b = b.split_whitespace().next().unwrap_or("");
    is_timestamp(a.trim()) && is_timestamp(b)
}

fn is_timestamp(s: &str) -> bool {
    let s = s.trim();
    let (hms, frac) = match s.rsplit_once([',', '.']) {
        Some((h, f)) => (h, f),
        None => (s, "0"),
    };
    if frac.is_empty() || frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let parts: Vec<&str> = hms.split(':').collect();
    (parts.len() == 3 || parts.len() == 2)
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Decode + validate + normalise. Returns (text, format).
pub fn prepare(bytes: &[u8], language: Option<&str>) -> Result<(String, Format)> {
    if bytes.is_empty() {
        bail!("empty subtitle file");
    }
    if bytes.len() > 20 * 1024 * 1024 {
        bail!("subtitle file too large ({} bytes)", bytes.len());
    }
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(&[0x1f, 0x8b]) {
        bail!("subtitle is a compressed archive");
    }
    let text = decode(bytes, language);
    let Some(format) = detect_format(&text) else {
        let preview: String = text.chars().take(60).filter(|c| !c.is_control()).collect();
        bail!("downloaded data is not a recognised subtitle (starts with {preview:?})");
    };
    Ok((normalize(&text), format))
}

/// Write via `<path>.tmp` + fsync + rename so a crash never leaves a truncated subtitle.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut f =
            std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("rename to {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRT: &str = "1\r\n00:00:01,000 --> 00:00:02,500\r\nHello there\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\nBlåbærsyltetøy\r\n";

    #[test]
    fn filenames() {
        let v = Path::new(r"C:\Media\Show\Show - S01E02 - Pilot.mkv");
        assert_eq!(
            build_path(v, Some("eng"), false, false, "srt", 0),
            Path::new(r"C:\Media\Show\Show - S01E02 - Pilot.en.srt")
        );
        assert_eq!(
            build_name("Movie (2000)", Some("nob"), true, false, "ass", 0),
            "Movie (2000).no.forced.ass"
        );
        assert_eq!(
            build_name("Movie", Some("eng"), false, true, "srt", 0),
            "Movie.en.sdh.srt"
        );
        assert_eq!(
            build_name("Movie", Some("eng"), true, true, "srt", 1),
            "Movie.2.en.forced.sdh.srt"
        );
        assert_eq!(
            build_name("Movie", None, false, false, "vtt", 0),
            "Movie.und.vtt"
        );
        assert_eq!(
            build_name("a.b.c", Some("pob"), false, false, "srt", 0),
            "a.b.c.pt-BR.srt"
        );
    }

    #[test]
    fn name_tags() {
        assert_eq!(
            parse_name_tags("Show.S01E01.en.forced.srt"),
            NameTags {
                language: Some("eng".into()),
                forced: true,
                sdh: false
            }
        );
        assert_eq!(
            parse_name_tags("Movie.nob.sdh.srt"),
            NameTags {
                language: Some("nor".into()),
                forced: false,
                sdh: true
            }
        );
        assert_eq!(
            parse_name_tags("Movie.Norwegian.srt").language.as_deref(),
            Some("nor")
        );
        assert_eq!(
            parse_name_tags("Movie.2.en.hi.srt"),
            NameTags {
                language: Some("eng".into()),
                forced: false,
                sdh: true
            }
        );
        assert_eq!(parse_name_tags("random.srt").language, None);
    }

    #[test]
    fn decoding() {
        // UTF-8 with and without BOM
        let mut b = vec![0xEF, 0xBB, 0xBF];
        b.extend_from_slice(SRT.as_bytes());
        assert_eq!(decode(&b, None), SRT);
        assert_eq!(decode(SRT.as_bytes(), None), SRT);
        // UTF-16 LE/BE with BOM
        let mut le = vec![0xFF, 0xFE];
        le.extend(SRT.encode_utf16().flat_map(|u| u.to_le_bytes()));
        assert_eq!(decode(&le, None), SRT);
        let mut be = vec![0xFE, 0xFF];
        be.extend(SRT.encode_utf16().flat_map(|u| u.to_be_bytes()));
        assert_eq!(decode(&be, None), SRT);
        // UTF-16 LE/BE without BOM
        let le: Vec<u8> = SRT.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(decode(&le, None), SRT);
        let be: Vec<u8> = SRT.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
        assert_eq!(decode(&be, None), SRT);
        // Windows-1252 (Norwegian letters) -> fallback
        let (cp, _, _) = encoding_rs::WINDOWS_1252.encode(SRT);
        assert_eq!(decode(&cp, Some("nor")), SRT);
        assert_eq!(decode(&cp, None), SRT);
        // Windows-1251 for Russian
        let ru = "1\n00:00:01,000 --> 00:00:02,000\nПривет, мир\n";
        let (cp, _, _) = encoding_rs::WINDOWS_1251.encode(ru);
        assert_eq!(decode(&cp, Some("rus")), ru);
    }

    #[test]
    fn format_detection() {
        assert_eq!(detect_format(SRT), Some(Format::Srt));
        assert_eq!(
            detect_format("\u{feff}1\n0:00:01.000 --> 0:00:02.000\nx\n"),
            Some(Format::Srt)
        );
        assert_eq!(
            detect_format("WEBVTT\n\n00:01.000 --> 00:02.000\nhi\n"),
            Some(Format::Vtt)
        );
        let ass = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n\n[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n";
        assert_eq!(detect_format(ass), Some(Format::Ass));
        let ssa =
            "[Script Info]\nScriptType: v4.00\n\n[V4 Styles]\n\n[Events]\nDialogue: Marked=0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n";
        assert_eq!(detect_format(ssa), Some(Format::Ssa));
        assert_eq!(detect_format("<!DOCTYPE html><html>404</html>"), None);
        assert_eq!(detect_format("{\"error\":\"quota\"}"), None);
        assert_eq!(detect_format("just some text"), None);
        assert_eq!(detect_format(""), None);
        assert!(prepare(b"PK\x03\x04zzzz", None).is_err());
        assert!(prepare(b"", None).is_err());
    }

    #[test]
    fn normalizes_line_endings() {
        let (t, f) = prepare(b"1\n00:00:01,000 --> 00:00:02,000\nA\r\rB\n\n\n", None).unwrap();
        assert_eq!(f, Format::Srt);
        assert_eq!(t, "1\r\n00:00:01,000 --> 00:00:02,000\r\nA\r\n\r\nB\r\n");
    }

    #[test]
    fn atomic_write_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.en.srt");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        assert!(!dir.path().join("x.en.srt.tmp").exists());
    }
}
