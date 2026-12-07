//! Language normalisation for subtitles.
//!
//! Plex reports ISO 639-2/B codes (`eng`, `nor`, `ger`), users type ISO 639-1 (`en`, `no`) or
//! names (`English`, `Norsk`), OpenSubtitles uses 639-1 with a few regional variants (`pt-BR`).
//! Everything is normalised to one canonical key (639-2/B where known) for storage and matching.

#[derive(Debug, PartialEq, Eq)]
pub struct Lang {
    /// Canonical key: ISO 639-2/B (or an OpenSubtitles-style code for regional variants).
    pub code3: &'static str,
    /// ISO 639-1 (or BCP-47 for regional variants), used in file names and OpenSubtitles.
    pub code1: Option<&'static str>,
    /// English display name.
    pub name: &'static str,
    /// Other accepted spellings: 639-2/T codes, legacy codes, native and English names.
    pub alt: &'static [&'static str],
    /// Legacy (pre-Unicode) encoding most likely used by subtitle files in this language.
    pub legacy_encoding: &'static str,
}

macro_rules! lang {
    ($c3:expr, $c1:expr, $name:expr, $enc:expr, [$($alt:expr),*]) => {
        Lang { code3: $c3, code1: $c1, name: $name, alt: &[$($alt),*], legacy_encoding: $enc }
    };
}

const W1252: &str = "windows-1252";
const W1250: &str = "windows-1250";
const W1251: &str = "windows-1251";

pub static LANGS: &[Lang] = &[
    lang!("eng", Some("en"), "English", W1252, ["english"]),
    lang!(
        "nor",
        Some("no"),
        "Norwegian",
        W1252,
        [
            "nob",
            "nb",
            "norwegian",
            "norsk",
            "bokmal",
            "bokmål",
            "norwegian bokmal",
            "norwegian bokmål",
            "norsk bokmål"
        ]
    ),
    lang!(
        "nno",
        Some("nn"),
        "Norwegian Nynorsk",
        W1252,
        ["nynorsk", "norwegian nynorsk", "norsk nynorsk"]
    ),
    lang!("swe", Some("sv"), "Swedish", W1252, ["swedish", "svenska"]),
    lang!("dan", Some("da"), "Danish", W1252, ["danish", "dansk"]),
    lang!("fin", Some("fi"), "Finnish", W1252, ["finnish", "suomi"]),
    lang!(
        "ice",
        Some("is"),
        "Icelandic",
        W1252,
        ["isl", "icelandic", "íslenska"]
    ),
    lang!(
        "ger",
        Some("de"),
        "German",
        W1252,
        ["deu", "german", "deutsch"]
    ),
    lang!(
        "dut",
        Some("nl"),
        "Dutch",
        W1252,
        ["nld", "dutch", "nederlands", "flemish"]
    ),
    lang!(
        "fre",
        Some("fr"),
        "French",
        W1252,
        ["fra", "french", "français", "francais"]
    ),
    lang!(
        "spa",
        Some("es"),
        "Spanish",
        W1252,
        ["spanish", "español", "espanol", "castilian"]
    ),
    lang!("ita", Some("it"), "Italian", W1252, ["italian", "italiano"]),
    lang!(
        "por",
        Some("pt"),
        "Portuguese",
        W1252,
        ["portuguese", "português", "portugues", "pt-pt"]
    ),
    lang!(
        "pob",
        Some("pt-BR"),
        "Portuguese (Brazil)",
        W1252,
        [
            "pt-br",
            "pb",
            "brazilian",
            "brazilian portuguese",
            "portuguese (brazil)"
        ]
    ),
    lang!("cat", Some("ca"), "Catalan", W1252, ["catalan", "català"]),
    lang!(
        "baq",
        Some("eu"),
        "Basque",
        W1252,
        ["eus", "basque", "euskara"]
    ),
    lang!("glg", Some("gl"), "Galician", W1252, ["galician", "galego"]),
    lang!("gle", Some("ga"), "Irish", W1252, ["irish", "gaeilge"]),
    lang!(
        "wel",
        Some("cy"),
        "Welsh",
        W1252,
        ["cym", "welsh", "cymraeg"]
    ),
    lang!(
        "alb",
        Some("sq"),
        "Albanian",
        W1250,
        ["sqi", "albanian", "shqip"]
    ),
    lang!("pol", Some("pl"), "Polish", W1250, ["polish", "polski"]),
    lang!(
        "cze",
        Some("cs"),
        "Czech",
        W1250,
        ["ces", "czech", "čeština", "cestina"]
    ),
    lang!(
        "slo",
        Some("sk"),
        "Slovak",
        W1250,
        ["slk", "slovak", "slovenčina"]
    ),
    lang!(
        "slv",
        Some("sl"),
        "Slovenian",
        W1250,
        ["slovenian", "slovene", "slovenščina"]
    ),
    lang!(
        "hun",
        Some("hu"),
        "Hungarian",
        W1250,
        ["hungarian", "magyar"]
    ),
    lang!(
        "rum",
        Some("ro"),
        "Romanian",
        W1250,
        ["ron", "romanian", "română", "romana", "moldavian"]
    ),
    lang!(
        "hrv",
        Some("hr"),
        "Croatian",
        W1250,
        ["scr", "croatian", "hrvatski"]
    ),
    lang!("bos", Some("bs"), "Bosnian", W1250, ["bosnian", "bosanski"]),
    lang!(
        "srp",
        Some("sr"),
        "Serbian",
        W1251,
        ["scc", "serbian", "srpski", "српски"]
    ),
    lang!(
        "mac",
        Some("mk"),
        "Macedonian",
        W1251,
        ["mkd", "macedonian", "македонски"]
    ),
    lang!(
        "bul",
        Some("bg"),
        "Bulgarian",
        W1251,
        ["bulgarian", "български"]
    ),
    lang!("rus", Some("ru"), "Russian", W1251, ["russian", "русский"]),
    lang!(
        "ukr",
        Some("uk"),
        "Ukrainian",
        W1251,
        ["ukrainian", "українська"]
    ),
    lang!(
        "bel",
        Some("be"),
        "Belarusian",
        W1251,
        ["belarusian", "беларуская"]
    ),
    lang!(
        "est",
        Some("et"),
        "Estonian",
        "windows-1257",
        ["estonian", "eesti"]
    ),
    lang!(
        "lav",
        Some("lv"),
        "Latvian",
        "windows-1257",
        ["latvian", "latviešu"]
    ),
    lang!(
        "lit",
        Some("lt"),
        "Lithuanian",
        "windows-1257",
        ["lithuanian", "lietuvių"]
    ),
    lang!(
        "gre",
        Some("el"),
        "Greek",
        "windows-1253",
        ["ell", "greek", "ελληνικά"]
    ),
    lang!(
        "tur",
        Some("tr"),
        "Turkish",
        "windows-1254",
        ["turkish", "türkçe", "turkce"]
    ),
    lang!(
        "heb",
        Some("he"),
        "Hebrew",
        "windows-1255",
        ["iw", "hebrew", "עברית"]
    ),
    lang!(
        "ara",
        Some("ar"),
        "Arabic",
        "windows-1256",
        ["arabic", "العربية"]
    ),
    lang!(
        "per",
        Some("fa"),
        "Persian",
        "windows-1256",
        ["fas", "persian", "farsi", "فارسی"]
    ),
    lang!("urd", Some("ur"), "Urdu", "windows-1256", ["urdu"]),
    lang!("hin", Some("hi"), "Hindi", "utf-8", ["hindi", "हिन्दी"]),
    lang!("ben", Some("bn"), "Bengali", "utf-8", ["bengali", "bangla"]),
    lang!("tam", Some("ta"), "Tamil", "utf-8", ["tamil"]),
    lang!("tel", Some("te"), "Telugu", "utf-8", ["telugu"]),
    lang!("tha", Some("th"), "Thai", "windows-874", ["thai", "ไทย"]),
    lang!(
        "vie",
        Some("vi"),
        "Vietnamese",
        "windows-1258",
        ["vietnamese", "tiếng việt"]
    ),
    lang!(
        "ind",
        Some("id"),
        "Indonesian",
        W1252,
        ["indonesian", "bahasa indonesia"]
    ),
    lang!(
        "may",
        Some("ms"),
        "Malay",
        W1252,
        ["msa", "malay", "bahasa melayu"]
    ),
    lang!(
        "tgl",
        Some("tl"),
        "Tagalog",
        W1252,
        ["fil", "tagalog", "filipino"]
    ),
    lang!(
        "chi",
        Some("zh"),
        "Chinese",
        "gbk",
        [
            "zho",
            "chinese",
            "zh-cn",
            "zh-hans",
            "chs",
            "simplified chinese",
            "中文"
        ]
    ),
    lang!(
        "zht",
        Some("zh-TW"),
        "Chinese (Traditional)",
        "big5",
        [
            "zh-tw",
            "zh-hant",
            "zh-hk",
            "cht",
            "traditional chinese",
            "chinese (traditional)"
        ]
    ),
    lang!(
        "jpn",
        Some("ja"),
        "Japanese",
        "shift_jis",
        ["japanese", "日本語"]
    ),
    lang!("kor", Some("ko"), "Korean", "euc-kr", ["korean", "한국어"]),
    lang!("arm", Some("hy"), "Armenian", "utf-8", ["hye", "armenian"]),
    lang!("geo", Some("ka"), "Georgian", "utf-8", ["kat", "georgian"]),
    lang!("kaz", Some("kk"), "Kazakh", W1251, ["kazakh"]),
    lang!("afr", Some("af"), "Afrikaans", W1252, ["afrikaans"]),
    lang!("swa", Some("sw"), "Swahili", W1252, ["swahili"]),
    lang!("epo", Some("eo"), "Esperanto", "iso-8859-3", ["esperanto"]),
    lang!("lat", Some("la"), "Latin", W1252, ["latin"]),
];

/// Find the table entry for a user/Plex/OpenSubtitles language string.
pub fn lookup(s: &str) -> Option<&'static Lang> {
    let s = s.trim().to_lowercase().replace('_', "-");
    if s.is_empty() {
        return None;
    }
    let find = |key: &str| {
        LANGS.iter().find(|l| {
            l.code3 == key
                || l.code1.is_some_and(|c| c.eq_ignore_ascii_case(key))
                || l.name.eq_ignore_ascii_case(key)
                || l.alt.iter().any(|a| *a == key)
        })
    };
    if let Some(l) = find(&s) {
        return Some(l);
    }
    // Region / script subtags: "en-US" -> "en", "nb-NO" -> "nb".
    if let Some((primary, _)) = s.split_once('-') {
        return find(primary);
    }
    None
}

/// Canonical language key (ISO 639-2/B where known; lowercase input otherwise).
/// Returns None for empty / "undetermined" values.
pub fn canonical(s: &str) -> Option<String> {
    let t = s.trim().to_lowercase();
    if t.is_empty()
        || matches!(
            t.as_str(),
            "und" | "unknown" | "xx" | "zxx" | "mul" | "none"
        )
    {
        return None;
    }
    Some(match lookup(&t) {
        Some(l) => l.code3.to_string(),
        None => t,
    })
}

/// True if two language strings denote the same language.
pub fn same(a: &str, b: &str) -> bool {
    match (canonical(a), canonical(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Tag used in subtitle file names (`Movie.en.srt`): ISO 639-1 where known.
pub fn file_tag(code: &str) -> String {
    match lookup(code) {
        Some(l) => l.code1.unwrap_or(l.code3).to_string(),
        None => sanitize_tag(code),
    }
}

/// Code for search APIs (Plex `language=`, OpenSubtitles `languages=`): 639-1 lowercase.
pub fn search_code(code: &str) -> String {
    match lookup(code) {
        Some(l) => l.code1.unwrap_or(l.code3).to_lowercase(),
        None => code.trim().to_lowercase(),
    }
}

pub fn display_name(code: &str) -> String {
    match lookup(code) {
        Some(l) => l.name.to_string(),
        None => code.to_string(),
    }
}

pub fn legacy_encoding(code: Option<&str>) -> &'static str {
    code.and_then(lookup)
        .map(|l| l.legacy_encoding)
        .unwrap_or(W1252)
}

/// Normalise a settings list (dedupe, keep order).
pub fn normalize_list(list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in list {
        if let Some(c) = canonical(s) {
            if !out.contains(&c) {
                out.push(c);
            }
        }
    }
    out
}

fn sanitize_tag(s: &str) -> String {
    let t: String = s
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(12)
        .collect();
    if t.is_empty() {
        "und".into()
    } else {
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_common_forms() {
        for s in ["en", "eng", "English", "ENGLISH", " en-US ", "en_GB"] {
            assert_eq!(canonical(s).as_deref(), Some("eng"), "{s}");
        }
        for s in [
            "no",
            "nor",
            "nob",
            "nb",
            "Norwegian",
            "norsk",
            "Norsk bokmål",
            "nb-NO",
        ] {
            assert_eq!(canonical(s).as_deref(), Some("nor"), "{s}");
        }
        assert_eq!(canonical("nn").as_deref(), Some("nno"));
        assert_eq!(canonical("de").as_deref(), Some("ger"));
        assert_eq!(canonical("deu").as_deref(), Some("ger"));
        assert_eq!(canonical("fra").as_deref(), Some("fre"));
        assert_eq!(canonical("pt-BR").as_deref(), Some("pob"));
        assert_eq!(canonical("pt").as_deref(), Some("por"));
        assert_eq!(canonical("zh-TW").as_deref(), Some("zht"));
        assert_eq!(canonical("zh-CN").as_deref(), Some("chi"));
        assert_eq!(canonical("und"), None);
        assert_eq!(canonical(""), None);
        assert_eq!(canonical("klingon").as_deref(), Some("klingon"));
        assert!(same("en", "English"));
        assert!(same("nob", "no"));
        assert!(!same("en", "no"));
    }

    #[test]
    fn tags_and_codes() {
        assert_eq!(file_tag("eng"), "en");
        assert_eq!(file_tag("nob"), "no");
        assert_eq!(file_tag("pob"), "pt-BR");
        assert_eq!(file_tag("weird/../x"), "weirdx");
        assert_eq!(search_code("nor"), "no");
        assert_eq!(search_code("pob"), "pt-br");
        assert_eq!(display_name("ger"), "German");
        assert_eq!(
            normalize_list(&["en".into(), "eng".into(), "no".into(), "und".into()]),
            vec!["eng", "nor"]
        );
    }

    #[test]
    fn table_is_consistent() {
        let mut seen = std::collections::HashSet::new();
        for l in LANGS {
            assert!(seen.insert(l.code3), "duplicate {}", l.code3);
            assert_eq!(lookup(l.code3).unwrap().code3, l.code3);
            if let Some(c1) = l.code1 {
                assert_eq!(lookup(c1).unwrap().code3, l.code3, "{c1}");
            }
            for a in l.alt {
                assert_eq!(*a, a.to_lowercase(), "alt must be lowercase: {a}");
                assert_eq!(lookup(a).unwrap().code3, l.code3, "{a}");
            }
            assert!(
                encoding_rs::Encoding::for_label(l.legacy_encoding.as_bytes()).is_some(),
                "{}",
                l.legacy_encoding
            );
        }
    }
}
