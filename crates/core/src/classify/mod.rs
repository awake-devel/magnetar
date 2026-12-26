//! Category and adult tagging from a torrent's name and file list (ARCHITECTURE.md D52, D69;
//! docs/DHT.md §6). Pure, no dependencies, no feature: DHT torrents are classified with it in
//! the server, and Nostr ingest uses its adult signal for the blocklist's context tier.
//!
//! **Nothing here logs** (D53: classification runs before the blocklist decision, on names
//! that may be about to be blocked).
//!
//! Order:
//! 1. bytes per extension class (video, audio, book, application, game image, picture, disc
//!    image, archive, other); a class holding more than half of the known bytes wins;
//! 2. **adult** ([`adult_signal`] on the name and every path, with video + picture bytes at
//!    least half of the total, or no sizes at all) → [`Category::Porn`];
//! 3. **game**: a console image majority, a repack/scene game tag in the name, or an
//!    installer set (`setup.exe` with `.bin`/`.cab` data parts) → [`Category::Game`];
//! 4. the winning class; video with the fansub shape `[Group] Title - 05 [1080p]` →
//!    [`Category::Anime`] (the server confirms more cases with anitomy-ng);
//! 5. no winner, a disc image or an archive majority: hints in the name (release attributes
//!    of `core::release`, software/audio/book words).

use std::collections::HashSet;
use std::sync::OnceLock;

use crate::blocklist::{ngrams, normalize};
use crate::model::{Category, TorrentFile};
use crate::release;

/// Rows stored under an older version are classified again.
/// 0 = stored before any classifier (stage 2).
/// 1: first version (stage 3). 2: CJK adult words, JAV code shape, game data files and words,
/// CJK book hints, adult archives (tuned on the stage 3 live sample, docs/DHT.md §15).
/// 3: a code must end at its digits (quality tags are not codes). It is enough on its own with a
/// known label ([`JAV_LABELS`], labels.txt), or in a video whose name has the form of an adult
/// release ([`product_code`]); any other unknown code is a weak signal.
pub const CLASSIFIER_VERSION: i16 = 3;

const ADULT_LIST: &str = include_str!("adult.txt");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    Video,
    Audio,
    Book,
    Application,
    /// Console/emulator images (nsp, xci, wbfs, …).
    GameImage,
    Picture,
    /// iso, img, bin/cue, …: video discs, games and operating systems alike.
    Disc,
    Archive,
    Other,
}

const CLASSES: [Class; 9] = [
    Class::Video,
    Class::Audio,
    Class::Book,
    Class::Application,
    Class::GameImage,
    Class::Picture,
    Class::Disc,
    Class::Archive,
    Class::Other,
];

/// Extension (lowercase, without the dot) of a path's last component, if it has a short one.
pub fn extension(path: &str) -> Option<String> {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let (stem, ext) = file.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() || ext.len() > 8 {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

pub fn class_of(ext: &str) -> Class {
    match ext {
        "mkv" | "mp4" | "avi" | "m4v" | "ts" | "m2ts" | "mts" | "wmv" | "mov" | "mpg" | "mpeg"
        | "webm" | "flv" | "vob" | "divx" | "ogm" | "ogv" | "rmvb" | "rm" | "3gp" | "f4v"
        | "asf" | "m2v" | "evo" => Class::Video,
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "oga" | "opus" | "m4a" | "m4b" | "ape"
        | "alac" | "wma" | "dsf" | "dff" | "wv" | "aiff" | "aif" | "mka" | "mpc" | "tta"
        | "ac3" | "dts" | "mid" | "midi" => Class::Audio,
        "epub" | "pdf" | "mobi" | "azw" | "azw3" | "azw4" | "kfx" | "djvu" | "djv" | "fb2"
        | "cbz" | "cbr" | "cb7" | "cbt" | "chm" | "lit" | "doc" | "docx" | "rtf" | "odt"
        | "pdb" => Class::Book,
        "exe" | "msi" | "dmg" | "pkg" | "apk" | "xapk" | "apks" | "deb" | "rpm" | "appimage"
        | "jar" | "msix" | "msixbundle" | "appx" | "ipa" | "run" | "dll" | "flatpak" | "snap"
        | "vsix" => Class::Application,
        "nsp" | "nsz" | "xci" | "xcz" | "wbfs" | "rvz" | "wua" | "gcm" | "cia" | "3ds" | "nds"
        | "gba" | "gbc" | "gb" | "sfc" | "smc" | "n64" | "z64" | "v64" | "nes" | "vpk" | "pbp"
        | "cso" | "chd" | "xex"
        // Game data archives (Unreal/id/Blizzard/Bethesda engines).
        | "pak" | "mpq" | "gpk" | "upk" | "bsa" | "ba2" | "forge" | "vpp" => Class::GameImage,
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "heic" | "heif" | "tif" | "tiff"
        | "cr2" | "cr3" | "nef" | "arw" | "dng" | "orf" | "rw2" | "raf" | "psd" | "avif"
        | "jxl" => Class::Picture,
        "iso" | "img" | "bin" | "cue" | "mdf" | "mds" | "nrg" | "ccd" | "cdi" | "vhd" | "vhdx"
        | "vmdk" | "ova" | "qcow2" | "wim" | "esd" => Class::Disc,
        "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "xz" | "bz2" | "zst" | "lz" | "lzma"
        | "cab" | "arj" | "lzh" | "sitx" => Class::Archive,
        e if e.len() == 3 && e.starts_with('r') && e[1..].bytes().all(|b| b.is_ascii_digit()) => {
            Class::Archive // rar volumes .r00 … .r99
        }
        e if e.len() == 3 && e.bytes().all(|b| b.is_ascii_digit()) => Class::Archive, // .001
        _ => Class::Other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Classification {
    pub category: Category,
    /// Adult words, studios or release codes in the name or paths, whatever the file types: wider
    /// than `category == Porn` (D53).
    pub adult_signal: bool,
    /// The name holds a code shape for screening ([`screen_shape`], looser than [`jav_shape`]).
    pub code_shape: bool,
    /// Which step decided, for stats and tests (never the text).
    pub rule: Rule,
}

impl Classification {
    /// Adult for the D52 filter.
    pub fn adult(&self) -> bool {
        self.category == Category::Porn || self.adult_signal
    }

    /// Whether the blocklist's context tier applies. Wider than [`Self::adult`]: an unknown
    /// code is too weak to hide a torrent, not to screen it less strictly.
    pub fn screen_adult(&self) -> bool {
        self.adult() || self.code_shape
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rule {
    Adult,
    GameTag,
    GameFiles,
    Anime,
    Bytes,
    NameHint,
    Unknown,
}

impl Rule {
    pub fn as_str(self) -> &'static str {
        match self {
            Rule::Adult => "adult",
            Rule::GameTag => "game_tag",
            Rule::GameFiles => "game_files",
            Rule::Anime => "anime",
            Rule::Bytes => "bytes",
            Rule::NameHint => "name_hint",
            Rule::Unknown => "unknown",
        }
    }
}

struct AdultList {
    strong: HashSet<String>,
    weak: HashSet<String>,
    prefixes: Vec<String>,
    /// CJK words, found as substrings (those scripts have no spaces).
    cjk: Vec<String>,
    cjk_weak: Vec<String>,
}

fn adult_list() -> &'static AdultList {
    static L: OnceLock<AdultList> = OnceLock::new();
    L.get_or_init(|| {
        let mut l = AdultList {
            strong: HashSet::new(),
            weak: HashSet::new(),
            prefixes: Vec::new(),
            cjk: Vec::new(),
            cjk_weak: Vec::new(),
        };
        for line in ADULT_LIST.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((kind, phrase)) = line.split_once(' ') else {
                continue;
            };
            let toks = normalize(phrase).swap_remove(0).join(" ");
            match kind {
                "strong" => {
                    l.strong.insert(toks);
                }
                "weak" => {
                    l.weak.insert(toks);
                }
                "prefix" => l.prefixes.push(toks),
                "cjk" => l.cjk.push(phrase.trim().to_lowercase()),
                "cjkweak" => l.cjk_weak.push(phrase.trim().to_lowercase()),
                _ => {}
            }
        }
        l
    })
}

/// JAV studio labels: `LABEL-123` / `LABEL123` as two or one token(s), a strong adult signal.
const JAV_LABELS: &[&str] = &[
    "ssis", "ssni", "snis", "ipx", "ipz", "ipzz", "midv", "mide", "miaa", "mird", "abp", "abw",
    "abf", "stars", "sdde", "sdmu", "sdab", "pred", "jul", "juy", "jufe", "meyd", "cawd", "kawd",
    "pppd", "hnd", "dasd", "dass", "waaa", "adn", "ebod", "mxgs", "soe", "rbd", "nhdta", "dvdes",
    "hunta", "gvh", "docp", "ure", "atid", "shkd", "mudr", "eyan", "hmn", "nsps", "venx", "vec",
    "fsdss", "sone", "start", "achj", "roe", "mkmp", "ofje", "huntb", "nacr", "jufd", "mvsd",
    "cjod", "dldss", "fset", "nnpj", "sqte", "tppn", "xvsr", "aukg", "bban", "gvg", "hmpd", "kire",
];

/// Console disc serials (`SLUS-21269`) share the JAV shape: never an adult code.
const SERIAL_PREFIXES: &[&str] = &[
    "slus", "sles", "scus", "sces", "slps", "slpm", "scps", "ulus", "ules", "ucus", "uces", "npub",
    "npeb", "npjb", "cusa", "ppsa", "bles", "blus", "bcus", "bces", "bljm", "ntr", "ctr", "rvl",
];

/// Words that come before a number with a hyphen in ordinary names.
const CODE_STOP: &[&str] = &[
    "web", "dl", "cd", "dvd", "bd", "vol", "part", "ep", "no", "op", "ed", "ova", "sp", "the",
    "aac", "dd", "ac", "nf", "mp", "dts", "dtshd", "ddp", "flac", "sha", "md", "crc", "utf", "iso",
    "win", "id", "rev", "build", "ver", "covid", "top", "best", "hits", "track", "disc", "page",
    "chapter", "issue", "case", "file", "pack", "set", "vr", "ps", "gt", "mk", "rx", "fx", "gtx",
    "rtx", "tx", "sm", "lg", "av", "tv", "tt", "bwv", "kv", "hob",
    // Source, quality and codec tags (`Bluray-1080`, `HDTV-720`).
    "bluray", "bdrip", "brrip", "remux", "webdl", "webrip", "webcap", "hdtv", "pdtv", "sdtv",
    "hdrip", "dvdrip", "hevc", "avc", "xvid", "divx", "hd", "fhd", "uhd", "hdr",
];

/// Letters a release may glue to the number of a code with an unknown label (part, subtitles,
/// uncensored, quality). A known label takes any letters.
const CODE_SUFFIXES: &[&str] = &["a", "b", "c", "ch", "u", "uc", "hd", "fhd"];

/// Numbers that are a picture height when `p` or `i` follows: `1080p`, `576i`.
const RESOLUTIONS: &[&str] = &[
    "240", "360", "480", "540", "576", "720", "1080", "1440", "2160", "4320",
];

/// More studio labels, trusted in the form `ABCD-123` only (not `abcd 123`, not `abcd123`): learned
/// from names whose label came with other adult signals; the file says how.
const LABEL_LIST: &str = include_str!("labels.txt");

fn known_label(label: &str) -> bool {
    static L: OnceLock<HashSet<&'static str>> = OnceLock::new();
    L.get_or_init(|| {
        LABEL_LIST
            .lines()
            .filter(|l| !l.starts_with('#'))
            .flat_map(str::split_whitespace)
            .chain(JAV_LABELS.iter().copied())
            .collect()
    })
    .contains(label)
}

/// What the code shapes of a name say.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Code {
    None,
    /// An unknown label with letters outside [`CODE_SUFFIXES`] glued on (`ABCD-123RM`): for
    /// screening only.
    Screen,
    /// The shape with a label that is not a [`known_label`]: also course codes and titles.
    Unknown,
    Known,
}

/// A JAV-style product code in the raw name: 2–6 letters, `-`, 3–5 digits (not a year), as a
/// whole word: `ABCD-123`, `[FHD]ABCD-123-C`, `site.com ABCD-123`. Letters may be glued to the
/// number: any for a [`known_label`], else only a [`CODE_SUFFIXES`] ending; never a
/// resolution (`-1080p`). The shape alone proves nothing (`AZ-104`): see [`adult_signal`].
pub fn jav_shape(name: &str) -> bool {
    code_in(name) >= Code::Unknown
}

/// [`jav_shape`] for the blocklist's context tier: an unknown label takes any glued letters
/// too. Too loose to count towards a category, and never narrower than [`product_code`].
pub fn screen_shape(name: &str) -> bool {
    code_in(name) != Code::None || product_code(name)
}

fn code_in(name: &str) -> Code {
    let n = name.to_ascii_lowercase();
    let b = n.as_bytes();
    let mut found = Code::None;
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_lowercase() || (i > 0 && b[i - 1].is_ascii_alphanumeric()) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && b[i].is_ascii_lowercase() {
            i += 1;
        }
        let letters = &n[start..i];
        if !(2..=6).contains(&letters.len()) || i >= b.len() || b[i] != b'-' {
            continue;
        }
        let d0 = i + 1;
        let mut j = d0;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        let digits = &n[d0..j];
        let mut end = j;
        while end < b.len() && b[end].is_ascii_alphanumeric() {
            end += 1;
        }
        let suffix = &n[j..end];
        let resolution = suffix.starts_with(['p', 'i']) && RESOLUTIONS.contains(&digits);
        if (3..=5).contains(&digits.len())
            && suffix
                .bytes()
                .next()
                .is_none_or(|c| c.is_ascii_alphabetic())
            && !resolution
            && !is_year(digits)
            && !CODE_STOP.contains(&letters)
            && !SERIAL_PREFIXES.contains(&letters)
        {
            if known_label(letters) {
                return Code::Known;
            }
            found = found.max(if suffix.is_empty() || CODE_SUFFIXES.contains(&suffix) {
                Code::Unknown
            } else {
                Code::Screen
            });
        }
        i = j.max(i + 1);
    }
    found
}

/// Whether the **form** of a name says that it is an adult release, whatever the label. Only for
/// names of videos ([`classify`] checks the files): measured in ARCHITECTURE.md D196.
/// 1. The code is the whole name once site tags, extension and part or quality marks are off:
///    `ABCD-123`, `[site.com]ABCD-123-C.mp4`, `user@ABCD-123_4K`.
/// 2. The code comes first and Chinese, Japanese or Korean text follows, or the number has four or
///    five digits: `ABCD-123 日本語`, `AB-12345 Some Name`. Not when the rest reads like a film
///    release (`AB-1234 (1971) 1080p BluRay`).
/// 3. The name starts with `site.tld@`.
/// 4. Three digits before the label: `123ABCD-456`.
/// 5. A date code with its site: `010120-001-carib`, `010120_001-1pon`.
/// 6. A code with a three-digit number alone in brackets, anywhere: `Some Name [ABCD-123]`.
fn product_code(name: &str) -> bool {
    let n = clip(name).trim().to_ascii_lowercase();
    site_at(&n).is_some()
        || number_first(&n)
        || date_code(&n)
        || leading_code(&n)
        || bracket_code(&n)
}

/// Ends of a domain name before an at sign. No ordinary words: `Some.Band.Live@Some.Place`.
const AT_TLDS: &[&str] = &["com", "net", "org", "cc", "xyz", "la", "vip", "info", "hk"];
/// Ends of a domain name in a tag before a code.
const SITE_TLDS: &[&str] = &[
    "com", "net", "org", "cc", "xyz", "me", "la", "tv", "vip", "info", "top", "club", "live",
    "app", "pw", "co", "in", "to", "one", "fun", "site", "icu", "link", "us", "cn", "wang", "tw",
    "jp", "io", "hk", "pro", "biz", "ws", "im", "eu", "ru",
];

/// Exams and certificates: `AZ-104`, `CCNA-200`. Their numbers have three digits and no leading
/// zero; studios that use the same letters write `MD-0123`.
const EXAMS: &[&str] = &[
    "az", "sc", "ms", "dp", "pl", "ai", "mb", "md", "ab", "ccna", "ccnp", "ccie", "lpic", "jn",
    "nse", "clf", "saa", "sap", "soa", "dva", "dop", "ans", "mls", "xk", "xo", "cs", "cas", "pt",
    "sy", "fc", "sk", "tk", "ds", "ex", "cis", "iia", "cism",
];

/// Ordinary words before a number, and codes that are titles: never an adult code when they stand
/// alone.
const PLAIN_LABELS: &[&str] = &[
    "area", "boeing", "airbus", "flight", "agent", "lesson", "class", "course", "unit", "module",
    "week", "day", "days", "ufc", "wwe", "nba", "nfl", "nhl", "mlb", "ncaa", "rfc", "iso", "ieee",
    "ansi", "clip", "video", "movie", "film", "scene", "img", "dsc", "mvi", "mov", "gopr", "rec",
    "cam", "photo", "rmvb", "blink", "test", "sample", "level", "stage", "round", "game", "book",
    "song", "mix",
    // Fiction, music, broadcasters, aircraft and space (`SCP-096`, `MH-370`, `NGC-1300`), and a
    // long numbered series of sermons.
    "scp", "nct", "cctv", "mh", "tu", "sts", "ngc", "apollo", "soyuz", "vas",
];
const PLAIN_CODES: &[(&str, &str)] = &[("room", "237"), ("thx", "1138")];

/// `site.tld@rest` (also `[site.tld]@rest`) → `rest`.
fn site_at(n: &str) -> Option<&str> {
    let t = n.trim_start_matches(['[', '(', '【', ' ']);
    let end = t.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))?;
    if !is_domain(&t[..end], AT_TLDS) {
        return None;
    }
    t[end..]
        .trim_start_matches([']', ')', '】', ' '])
        .strip_prefix('@')
}

fn is_domain(t: &str, tlds: &[&str]) -> bool {
    t.rsplit_once('.').is_some_and(|(host, tld)| {
        tlds.contains(&tld)
            && !host.is_empty()
            && host.split('.').count() <= 3
            && host.split('.').all(|p| !p.is_empty())
    })
}

/// Length of the run of `b` from `i` for which `f` holds.
fn run(b: &[u8], i: usize, f: fn(&u8) -> bool) -> usize {
    b[i.min(b.len())..].iter().take_while(|c| f(c)).count()
}

/// `123ABCD-456` as a whole word.
fn number_first(n: &str) -> bool {
    let b = n.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let d = run(b, i, u8::is_ascii_digit);
        if d == 0 {
            i += 1;
            continue;
        }
        let at = i;
        i += d;
        if d != 3 || (at > 0 && b[at - 1].is_ascii_alphanumeric()) {
            continue;
        }
        let l = run(b, i, u8::is_ascii_lowercase);
        let num = i + l + 1;
        if !(2..=6).contains(&l) || b.get(i + l) != Some(&b'-') {
            continue;
        }
        let k = run(b, num, u8::is_ascii_digit);
        let label = &n[i..i + l];
        if (3..=4).contains(&k)
            && !is_year(&n[num..num + k])
            && !RESOLUTIONS.contains(&&n[num..num + k])
            && !matches!(
                label,
                "kbps" | "khz" | "hz" | "mb" | "gb" | "fps" | "min" | "px" | "dpi"
            )
            && !CODE_STOP.contains(&label)
        {
            return true;
        }
    }
    false
}

/// `010120-001-carib`, `010120_001-1pon`.
fn date_code(n: &str) -> bool {
    const SITES: &[&str] = &["carib", "1pon", "10mu", "paco", "mura"];
    let b = n.as_bytes();
    let sep = |i: usize| matches!(b.get(i), Some(b'-' | b'_'));
    let mut i = 0;
    while i < b.len() {
        let d = run(b, i, u8::is_ascii_digit);
        if d == 6 && sep(i + 6) {
            let k = run(b, i + 7, u8::is_ascii_digit);
            if (2..=3).contains(&k)
                && sep(i + 7 + k)
                && SITES
                    .iter()
                    .any(|s| b[i + 8 + k..].starts_with(s.as_bytes()))
            {
                return true;
            }
        }
        i += d.max(1);
    }
    false
}

/// `n` without the tags uploaders put first (`[site]`, `【x】`, `(x)`, `user@`, `site.com `), and
/// whether one of them named a site. A tag that is all there is stays.
fn strip_tags(n: &str) -> (&str, bool) {
    const EDGE: [char; 5] = [' ', '-', '_', '.', '@'];
    let mut t = n.trim_matches(EDGE);
    let mut site = false;
    for _ in 0..6 {
        let close = [('[', ']'), ('【', '】'), ('(', ')')]
            .into_iter()
            .find_map(|(a, b)| t.strip_prefix(a).map(|r| (r, b)));
        let (tag, rest) = if let Some((r, b)) = close {
            let Some((tag, rest)) = r.split_once(b) else {
                break;
            };
            (tag, rest)
        } else if let Some((tag, rest)) = t.split_once('@')
            && !tag.contains([' ', '[', ']'])
        {
            site = true;
            (tag, rest)
        } else {
            // `site.com ABCD-123`, `www.site.com-ABCD-123`: the domain ends at its last known end.
            let end = t
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
                .unwrap_or(t.len());
            let Some(cut) = t[..end]
                .match_indices(['-', ' '])
                .map(|(i, _)| i)
                .chain([end])
                .find(|i| is_domain(&t[..*i], SITE_TLDS))
            else {
                break;
            };
            t.split_at(cut)
        };
        let rest = rest.trim_matches(EDGE);
        if tag.chars().count() > 40 {
            break;
        }
        if rest.is_empty() {
            t = tag.trim_matches(EDGE);
            continue;
        }
        site |= is_domain(tag.trim_matches(EDGE), SITE_TLDS);
        t = rest;
    }
    (t, site)
}

/// Marks that may follow a code that is the whole name: one or two characters (part, subtitles),
/// a short word with a digit (`4k60fps`, `cd1`, `1080p`), or one of these.
fn is_tail(w: &str) -> bool {
    const WORDS: &[&str] = &[
        "uncen",
        "uncensored",
        "unc",
        "leak",
        "leaked",
        "fhd",
        "uhd",
        "sub",
        "subs",
        "eng",
        "dvd",
        "avi",
        "wmv",
        "mkv",
        "hevc",
        "avc",
        "aac",
        "xvid",
        "full",
        "jav",
        "restored",
        "ltx",
    ];
    let len = w.chars().count();
    len <= 2 || WORDS.contains(&w) || (len <= 8 && w.bytes().any(|c| c.is_ascii_digit()))
}

/// Whether `label-digits` (and the letters glued to it) may be a studio's code at all: not a year,
/// a picture height, an exam, a disc serial or an ordinary word.
fn studio_code(label: &str, digits: &str, glued: &str) -> bool {
    (3..=5).contains(&digits.len())
        && !is_year(digits)
        && !(glued.starts_with(['p', 'i']) && RESOLUTIONS.contains(&digits))
        && !SERIAL_PREFIXES.contains(&label)
        && !PLAIN_LABELS.contains(&label)
        && !PLAIN_CODES.contains(&(label, digits))
        && if EXAMS.contains(&label) {
            digits.len() > 3 || digits.starts_with('0')
        } else {
            !CODE_STOP.contains(&label)
        }
}

/// Form 6 of [`product_code`].
fn bracket_code(n: &str) -> bool {
    n.split(['[', '(', '【'])
        .skip(1)
        .filter_map(|p| p.split_once([']', ')', '】']))
        .filter_map(|(code, _)| code.split_once('-'))
        .any(|(label, number)| {
            let digits = number.trim_end_matches(|c: char| c.is_ascii_lowercase());
            (2..=6).contains(&label.len())
                && label.bytes().all(|c| c.is_ascii_lowercase())
                && digits.len() == 3
                && digits.bytes().all(|c| c.is_ascii_digit())
                && number.len() <= 4
                && studio_code(label, digits, &number[3..])
        })
}

/// Forms 1 and 2 of [`product_code`].
fn leading_code(n: &str) -> bool {
    let n = match extension(n).map(|e| class_of(&e)) {
        Some(Class::Video | Class::Disc | Class::Archive) => strip_ext(n),
        _ => n,
    };
    let (t, site) = strip_tags(n);
    let b = t.as_bytes();
    let l = run(b, 0, u8::is_ascii_lowercase);
    let hyphen = b.get(l) == Some(&b'-');
    // Without the hyphen (`abcd123`) only after a site tag: cameras write `dsc01234`.
    if !(2..=6).contains(&l) || !(hyphen || site) {
        return false;
    }
    let at = l + usize::from(hyphen);
    let d = run(b, at, u8::is_ascii_digit);
    let end = at + d + run(b, at + d, u8::is_ascii_lowercase);
    if b.get(end).is_some_and(u8::is_ascii_digit)
        || end - at - d > 3
        || !studio_code(&t[..l], &t[at..at + d], &t[at + d..end])
    {
        return false;
    }
    let rest = &t[end..];
    if film_title(rest) {
        return false;
    }
    if rest.chars().any(crate::blocklist::is_cjk) || (hyphen && d > 3) {
        return true;
    }
    // `ABCD-123.[4K]@user`: what follows the last `@` names the uploader.
    let marks = match rest.split_once('@') {
        Some((m, user)) if !user.contains(' ') => m,
        _ => rest,
    };
    marks
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .all(is_tail)
}

/// Whether what follows a code reads like a film release: the year comes next (`ABC-1234 (1971)`),
/// or a year and a source or codec tag are in it.
fn film_title(rest: &str) -> bool {
    const TAGS: &[&str] = &[
        "bluray", "blu", "web", "webrip", "webdl", "bdrip", "brrip", "dvdrip", "hdrip", "hdtv",
        "remux", "x264", "x265", "h264", "h265", "hevc", "xvid",
    ];
    let year = |w: &str| w.len() == 4 && is_year(w);
    let mut words = rest
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .peekable();
    if words.peek().is_some_and(|w| year(w)) {
        return true;
    }
    let (mut dated, mut tagged) = (false, false);
    for w in words {
        dated |= year(w);
        tagged |= TAGS.contains(&w);
    }
    dated && tagged
}

fn is_year(digits: &str) -> bool {
    digits
        .parse::<u32>()
        .is_ok_and(|y| (1900..2100).contains(&y))
}

fn jav_code(toks: &[String]) -> bool {
    // A year is not a code number (`Jul 2021`).
    let digits = |t: &str| {
        (3..=5).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit()) && !is_year(t)
    };
    for (i, t) in toks.iter().enumerate() {
        if JAV_LABELS.contains(&t.as_str()) && toks.get(i + 1).is_some_and(|n| digits(n)) {
            return true;
        }
        // Glued `ssis123`.
        let alpha: String = t.chars().take_while(|c| c.is_ascii_lowercase()).collect();
        if !alpha.is_empty()
            && alpha.len() < t.len()
            && JAV_LABELS.contains(&alpha.as_str())
            && digits(&t[alpha.len()..])
        {
            return true;
        }
    }
    false
}

/// A path without its file extension (so `Movie.ass` subtitles do not read as a word).
fn strip_ext(path: &str) -> &str {
    match extension(path) {
        Some(e) => &path[..path.len() - e.len() - 1],
        None => path,
    }
}

/// Adult words, studios or release codes in `texts`: one strong signal (a code with a known
/// label is one), or two distinct weak ones (a code with an unknown label is one). `xxx` as the
/// very first word of the name does not count (the film *xXx*). [`classify`] adds
/// [`product_code`] for videos.
pub fn adult_signal<S: AsRef<str>>(name: &str, paths: &[S]) -> bool {
    let l = adult_list();
    let mut weak: HashSet<String> = HashSet::new();
    let mut texts: Vec<&str> = vec![clip(name)];
    texts.extend(paths.iter().map(|p| clip(strip_ext(p.as_ref()))));
    for (k, text) in texts.iter().enumerate() {
        if k == 0 {
            match code_in(text) {
                Code::Known => return true,
                Code::Unknown => {
                    // No list word holds a space and a hyphen: never equal to one.
                    weak.insert("- code".to_string());
                    if weak.len() >= 2 {
                        return true;
                    }
                }
                Code::Screen | Code::None => {}
            }
        }
        if text.chars().any(crate::blocklist::is_cjk) {
            let low = text.to_lowercase();
            if l.cjk.iter().any(|w| low.contains(w.as_str())) {
                return true;
            }
            for w in &l.cjk_weak {
                if low.contains(w.as_str()) {
                    weak.insert(w.clone());
                }
            }
            if weak.len() >= 2 {
                return true;
            }
        }
        for toks in normalize(text) {
            if jav_code(&toks) {
                return true;
            }
            for t in &toks {
                if t.len() >= 4 && l.prefixes.iter().any(|p| t.starts_with(p.as_str())) {
                    return true;
                }
            }
            for g in ngrams(&toks) {
                if l.strong.contains(&g) {
                    let leading_xxx =
                        k == 0 && g == "xxx" && toks.first().map(String::as_str) == Some("xxx");
                    if !leading_xxx {
                        return true;
                    }
                }
                if l.weak.contains(&g) {
                    weak.insert(g);
                    if weak.len() >= 2 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Repack groups and scene groups that release games (whole words).
const GAME_TAGS: &[&str] = &[
    "fitgirl",
    "dodi",
    "elamigos",
    "gog",
    "codex",
    "plaza",
    "skidrow",
    "reloaded",
    "empress",
    "tenoke",
    "rune",
    "flt",
    "darksiders",
    "razor1911",
    "cpy",
    "hoodlum",
    "prophet",
    "xatab",
    "kaos",
    "chronos",
    "tinyiso",
    "simplex",
    "doge",
    "goldberg",
    "steamrip",
    "kaoskrew",
    "rg mechanics",
    "mechanics",
    "r g mechanics",
    "decepticon",
    "catalyst",
    "igg",
    "ali213",
    "3dm",
    "dinobytes",
    "anadius",
    "voksi",
    "steampunks",
    "i know",
    "masquerade",
    "fckdrm",
    "nsw",
    "switch nsp",
    "ps4",
    "ps3",
    "psp",
    "ps vita",
    "xbox360",
    "wii",
    "wiiu",
    "3ds",
    "ps2",
    "ps5",
    "psx",
    "slus",
    "sles",
    "scus",
    "sces",
    "cusa",
];

/// "Game" in the name, checked after the video hints (`Game of Thrones S01 … .rar` is video).
const GAME_WORDS: &[&str] = &["game", "games"];
const GAME_CJK: &[&str] = &["游戏", "遊戲", "ゲーム"];

/// Words of software releases.
const APP_HINTS: &[&str] = &[
    "x64",
    "x86",
    "win64",
    "win32",
    "windows",
    "macos",
    "linux",
    "portable",
    "setup",
    "installer",
    "keygen",
    "patch",
    "activator",
    "multilingual",
    "repack",
    "plugin",
    "plugins",
    "vst",
    "vst3",
    "adobe",
    "autodesk",
    "microsoft office",
    "office",
    "ubuntu",
    "debian",
    "fedora",
    "archlinux",
    "arch linux",
    "mint",
    "kali",
    "android",
    "apk",
    "build",
    "amd64",
    "arm64",
    "aarch64",
    "iso",
    "server",
];

const AUDIO_HINTS: &[&str] = &[
    "flac",
    "mp3",
    "320kbps",
    "320",
    "kbps",
    "discography",
    "album",
    "albums",
    "lossless",
    "24bit",
    "16bit",
    "vinyl",
    "lp",
    "ep",
    "ost",
    "soundtrack",
    "audiobook",
    "hi res",
    "web flac",
    "aac",
    "alac",
    "dsd",
];

const BOOK_HINTS: &[&str] = &[
    "epub",
    "pdf",
    "mobi",
    "azw3",
    "ebook",
    "ebooks",
    "comics",
    "comic",
    "manga",
    "magazine",
    "magazines",
    "cbr",
    "cbz",
    "dl版",
    "dlraw",
    "doujinshi",
];

/// CJK book words, found as substrings: doujinshi translations, manga, comics.
const BOOK_CJK: &[&str] = &[
    "中国翻訳",
    "汉化",
    "漢化",
    "翻訳",
    "同人誌",
    "漫画",
    "漫畫",
    "コミック",
    "小说",
    "小說",
];

fn has_any(grams: &HashSet<String>, words: &[&str]) -> bool {
    words.iter().any(|w| grams.contains(*w))
}

/// Longest text the classifier reads, in bytes (a name or one path; longer ones are cut at a
/// character boundary): bounds its memory on hostile info dicts. The blocklist reads
/// everything ([`crate::blocklist::Blocklist::check`]).
pub const CLASSIFY_TEXT_MAX: usize = 4096;

fn clip(s: &str) -> &str {
    if s.len() <= CLASSIFY_TEXT_MAX {
        return s;
    }
    let mut end = CLASSIFY_TEXT_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn grams_of(name: &str) -> HashSet<String> {
    let mut s = HashSet::new();
    for toks in normalize(clip(name)) {
        s.extend(ngrams(&toks));
    }
    s
}

/// The fansub shape: `[Group] Title - 05 …`, `[Group] Title [CRC32]`, `[Group] Title (Batch)`.
pub fn fansub_shape(name: &str) -> bool {
    let n = name.trim();
    let Some(rest) = n.strip_prefix('[') else {
        return false;
    };
    let Some(close) = rest.find(']') else {
        return false;
    };
    if close == 0 || close > 40 || !fansub_group(&rest[..close]) {
        return false;
    }
    let after = &rest[close + 1..];
    // ` - 05`, ` - 1080`(no), `- 12v2`, `E05`
    let bytes = after.as_bytes();
    let mut episode = false;
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b' ' && bytes[i + 1] == b'-' && bytes[i + 2] == b' ' {
            let digits = bytes[i + 3..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if (1..=4).contains(&digits) {
                let num: u32 = after[i + 3..i + 3 + digits].parse().unwrap_or(0);
                // A resolution or a year is not an episode.
                if !(num == 480
                    || num == 720
                    || num == 1080
                    || num == 2160
                    || (1900..2100).contains(&num))
                {
                    episode = true;
                    break;
                }
            }
        }
        i += 1;
    }
    let crc = after.split(['[', ']']).any(|p| {
        p.len() == 8
            && p.bytes().all(|b| b.is_ascii_hexdigit())
            && p.bytes()
                .any(|b| b.is_ascii_alphabetic() || b.is_ascii_digit())
            && !p.bytes().all(|b| b.is_ascii_digit())
    });
    let lower = after.to_lowercase();
    let batch = lower.contains("batch") || lower.contains("complete");
    episode || crc || (batch && lower.contains('['))
}

/// Western sites and taggers also put a bracket first (`[ www.site.org ]`, `[TGx]`): those
/// are not fansub groups.
pub fn fansub_group(g: &str) -> bool {
    let g = g.trim().to_lowercase();
    !g.is_empty()
        && !g.contains('.')
        && !g.contains("www")
        && !matches!(
            g.as_str(),
            "tgx"
                | "eztv"
                | "ettv"
                | "rarbg"
                | "yts"
                | "yify"
                | "1337x"
                | "rartv"
                | "mp4"
                | "mkv"
                | "hd"
                | "fhd"
                | "uhd"
                | "sd"
                | "vr"
                | "8k"
                | "hdr"
                | "4k"
                | "1080p"
                | "720p"
                | "2160p"
                | "req"
                | "request"
        )
}

/// Known anime release groups (first bracket).
const ANIME_GROUPS: &[&str] = &[
    "subsplease",
    "erai-raws",
    "horriblesubs",
    "ember",
    "judas",
    "asw",
    "tsundere-raws",
    "commie",
    "gjm",
    "coalgirls",
    "beatrice-raws",
    "anime time",
    "yameii",
    "dkb",
    "neoborn",
    "sallysubs",
    "ohys-raws",
    "leopard-raws",
    "nc-raws",
    "lilith-raws",
    "sakurato",
    "doki",
    "underwater",
    "vcb-studio",
    "moozzi2",
    "reinforce",
    "kametsu",
    "anime land",
    "toonshub",
    "varyg",
    "smol",
    "kawaiika-raws",
    "lostyears",
    "a-l",
    "seiya",
    "kaleido-subs",
    "mtbb",
    "cerberus",
    "nyanpasu",
    "golumpa",
    "animerg",
    "akatsuki",
    "bonkai77",
    "breeze",
    "hi10",
];

fn anime_group(name: &str) -> bool {
    let n = name.trim();
    n.strip_prefix('[')
        .and_then(|r| r.split_once(']'))
        .is_some_and(|(g, _)| ANIME_GROUPS.contains(&g.trim().to_lowercase().as_str()))
}

fn installer_set(files: &[TorrentFile]) -> bool {
    let mut setup = false;
    let mut parts = 0;
    for f in files {
        let file = f
            .path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&f.path)
            .to_ascii_lowercase();
        if file == "setup.exe" || file == "install.exe" {
            setup = true;
        }
        if (file.ends_with(".bin")
            && (file.starts_with("fg-") || file.starts_with("data") || file.starts_with("setup-")))
            || (file.ends_with(".cab") && file.starts_with("data"))
            || file.ends_with(".doi")
        {
            parts += 1;
        }
    }
    setup && parts > 0
}

/// Classify a torrent by its display name and files (padding files already dropped). The name
/// is cut to [`release::NAME_MAX`] first, like a stored title (D110).
pub fn classify(name: &str, files: &[TorrentFile]) -> Classification {
    let name = release::capped(name);
    let mut bytes = [0u128; CLASSES.len()];
    let sized = files.iter().any(|f| f.size.is_some_and(|s| s > 0));
    for f in files {
        let w = if sized {
            u128::from(f.size.unwrap_or(0))
        } else {
            1
        };
        let c = extension(&f.path).map_or(Class::Other, |e| class_of(&e));
        let i = CLASSES
            .iter()
            .position(|x| *x == c)
            .unwrap_or(CLASSES.len() - 1);
        bytes[i] += w;
    }
    // A single-file torrent's name carries its extension.
    if files.is_empty()
        && let Some(e) = extension(name)
    {
        let i = CLASSES.iter().position(|x| *x == class_of(&e)).unwrap_or(8);
        bytes[i] += 1;
    }
    let total: u128 = bytes.iter().sum();
    let share = |c: Class| -> u128 { bytes[CLASSES.iter().position(|x| *x == c).unwrap_or(8)] };
    let winner = (total > 0)
        .then(|| CLASSES.iter().copied().find(|c| share(*c) * 2 > total))
        .flatten();

    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    let adult_signal =
        adult_signal(name, &paths) || (matches!(winner, Some(Class::Video)) && product_code(name));
    // Pictures, videos, or containers that may hold them (archives, disc images): not an
    // audio, book or software majority, where adult words are titles (`XXX hits`).
    let visual =
        share(Class::Video) + share(Class::Picture) + share(Class::Archive) + share(Class::Disc);
    let mk = |category, rule| Classification {
        category,
        adult_signal,
        code_shape: screen_shape(name),
        rule,
    };
    if adult_signal && (total == 0 || visual * 2 >= total) {
        return mk(Category::Porn, Rule::Adult);
    }

    let grams = grams_of(name);
    if winner == Some(Class::GameImage) {
        return mk(Category::Game, Rule::GameFiles);
    }
    let not_media = !matches!(
        winner,
        Some(Class::Video | Class::Audio | Class::Book | Class::Picture)
    );
    let game_word = has_any(&grams, GAME_WORDS) || GAME_CJK.iter().any(|w| name.contains(w));
    if not_media
        && (has_any(&grams, GAME_TAGS)
            || (game_word && matches!(winner, Some(Class::Application | Class::Disc))))
    {
        return mk(Category::Game, Rule::GameTag);
    }
    if not_media && installer_set(files) {
        return mk(Category::Game, Rule::GameFiles);
    }
    match winner {
        Some(Class::Video) => {
            if fansub_shape(name) || anime_group(name) {
                return mk(Category::Anime, Rule::Anime);
            }
            return mk(Category::Video, Rule::Bytes);
        }
        Some(Class::Audio) => return mk(Category::Audio, Rule::Bytes),
        Some(Class::Book) => return mk(Category::Book, Rule::Bytes),
        Some(Class::Application) => return mk(Category::Application, Rule::Bytes),
        Some(Class::Picture) => return mk(Category::Picture, Rule::Bytes),
        _ => {}
    }

    // No media majority: what the name says.
    let attrs = release::parse_release(name, files, Category::Other);
    let video_name = attrs.resolution.is_some()
        || attrs.video_codec.is_some()
        || (attrs.source.is_some() && attrs.source.as_deref() != Some("web"))
        || attrs.episode.is_some()
        || attrs.season.is_some();
    if video_name && !has_any(&grams, APP_HINTS) {
        if fansub_shape(name) || anime_group(name) {
            return mk(Category::Anime, Rule::Anime);
        }
        return mk(Category::Video, Rule::NameHint);
    }
    if game_word {
        return mk(Category::Game, Rule::GameTag);
    }
    if has_any(&grams, AUDIO_HINTS) && share(Class::Audio) > 0 {
        return mk(Category::Audio, Rule::NameHint);
    }
    if has_any(&grams, BOOK_HINTS) || BOOK_CJK.iter().any(|w| name.contains(w)) {
        return mk(Category::Book, Rule::NameHint);
    }
    if has_any(&grams, APP_HINTS) || winner == Some(Class::Disc) && share(Class::Application) > 0 {
        return mk(Category::Application, Rule::NameHint);
    }
    if video_name {
        return mk(Category::Video, Rule::NameHint);
    }
    if has_any(&grams, AUDIO_HINTS) {
        return mk(Category::Audio, Rule::NameHint);
    }
    // Largest known media class, even without a majority (≥ 25 %).
    let best = [
        (Class::Video, Category::Video),
        (Class::Audio, Category::Audio),
        (Class::Book, Category::Book),
        (Class::Application, Category::Application),
        (Class::Picture, Category::Picture),
    ]
    .into_iter()
    .max_by_key(|(c, _)| share(*c))
    .filter(|(c, _)| share(*c) * 4 >= total && share(*c) > 0);
    if let Some((_, cat)) = best {
        return mk(cat, Rule::Bytes);
    }
    mk(Category::Other, Rule::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(path: &str, size: u64) -> TorrentFile {
        TorrentFile {
            path: path.into(),
            size: Some(size),
        }
    }
    const MB: u64 = 1 << 20;

    fn cat(name: &str, files: &[TorrentFile]) -> Category {
        classify(name, files).category
    }

    #[test]
    fn extension_classes() {
        assert_eq!(extension("a/b/Movie.2024.MKV").as_deref(), Some("mkv"));
        assert_eq!(extension(".hidden"), None);
        assert_eq!(extension("noext"), None);
        assert_eq!(class_of("r07"), Class::Archive);
        assert_eq!(class_of("001"), Class::Archive);
        assert_eq!(class_of("nsp"), Class::GameImage);
        assert_eq!(class_of("iso"), Class::Disc);
    }

    #[test]
    fn categories_from_bytes() {
        assert_eq!(
            cat(
                "Some.Movie.2023.1080p.BluRay.x264-GRP",
                &[
                    f("Some.Movie.2023.1080p.BluRay.x264-GRP.mkv", 8000 * MB),
                    f("x.nfo", 1)
                ]
            ),
            Category::Video
        );
        assert_eq!(
            cat(
                "Artist - Album (2020) [FLAC]",
                &[
                    f("01.flac", 30 * MB),
                    f("02.flac", 30 * MB),
                    f("cover.jpg", MB)
                ]
            ),
            Category::Audio
        );
        assert_eq!(
            cat("Some Book", &[f("Some Book.epub", 2 * MB)]),
            Category::Book
        );
        assert_eq!(
            cat(
                "Tool 3.2",
                &[f("tool-3.2-setup.msi", 80 * MB), f("readme.txt", 1)]
            ),
            Category::Application
        );
        assert_eq!(
            cat("Holiday photos", &[f("a.jpg", 5 * MB), f("b.cr3", 25 * MB)]),
            Category::Picture
        );
        assert_eq!(cat("x", &[f("x.dat", MB)]), Category::Other);
    }

    #[test]
    fn single_file_and_no_sizes() {
        assert_eq!(cat("Song.mp3", &[]), Category::Audio);
        let nosize = |p: &str| TorrentFile {
            path: p.into(),
            size: None,
        };
        assert_eq!(
            cat(
                "Show",
                &[nosize("e1.mkv"), nosize("e2.mkv"), nosize("e1.srt")]
            ),
            Category::Video
        );
    }

    #[test]
    fn games() {
        assert_eq!(
            cat(
                "Some Game [FitGirl Repack]",
                &[f("setup.exe", 5 * MB), f("fg-01.bin", 4000 * MB)]
            ),
            Category::Game
        );
        assert_eq!(
            cat("Some.Game-TENOKE", &[f("tenoke-some.game.iso", 9000 * MB)]),
            Category::Game
        );
        assert_eq!(
            cat(
                "Some Game",
                &[f("setup.exe", 5 * MB), f("data1.bin", 900 * MB)]
            ),
            Category::Game
        );
        assert_eq!(
            cat("Some Game [NSP]", &[f("Some Game [0100].nsp", 3000 * MB)]),
            Category::Game
        );
        // A video by a group named like a game tag stays video.
        assert_eq!(
            cat("Film.2020.1080p-CODEX", &[f("film.mkv", 4000 * MB)]),
            Category::Video
        );
    }

    #[test]
    fn anime_shape() {
        assert!(fansub_shape(
            "[SubsPlease] Some Show - 05 (1080p) [ABCD1234].mkv"
        ));
        assert!(fansub_shape("[Group] Some Show [1080p] [0A1B2C3D]"));
        assert!(fansub_shape("[Group] Some Show (Batch) [1080p]"));
        assert!(!fansub_shape("[Group] Some Film - 1080p"));
        assert!(!fansub_shape("Some.Show.S01E05.1080p.WEB.h264"));
        assert!(!fansub_shape("[] x - 05"));
        assert!(!fansub_shape("[ www.Site.org ] - Show - 05 [1080p]"));
        assert!(!fansub_shape("[TGx] Show - 05"));
        assert_eq!(
            cat(
                "[SubsPlease] Some Show - 05 (1080p) [ABCD1234].mkv",
                &[f(
                    "[SubsPlease] Some Show - 05 (1080p) [ABCD1234].mkv",
                    1400 * MB
                )]
            ),
            Category::Anime
        );
        assert_eq!(
            cat(
                "Some.Show.S01E05.1080p.WEB.h264-GRP",
                &[f("some.show.s01e05.mkv", 1400 * MB)]
            ),
            Category::Video
        );
    }

    #[test]
    fn adult_needs_a_signal_and_visual_bytes() {
        let clip = [f("clip.mp4", 900 * MB)];
        assert_eq!(
            cat("Brazzers.24.01.02.Someone.XXX.1080p", &clip),
            Category::Porn
        );
        assert_eq!(cat("Some Studio - MILF scene", &clip), Category::Porn);
        assert_eq!(cat("SSIS-123 something", &clip), Category::Porn);
        assert_eq!(cat("ssis123", &clip), Category::Porn);
        assert_eq!(
            cat("x", &[f("dir/pornstar clip.mp4", 900 * MB)]),
            Category::Porn
        );
        // Two weak words, or only one.
        assert_eq!(cat("Naked fetish party", &clip), Category::Porn);
        assert_eq!(cat("Sex.Education.S01E01.1080p", &clip), Category::Video);
        assert_eq!(
            cat(
                "Sex.Education.S01E01.1080p",
                &[
                    f("Sex.Education.S01E01.mkv", 900 * MB),
                    f("Sex.Education.S01E01.ass", 1)
                ]
            ),
            Category::Video,
            "subtitle extension is not a word"
        );
        assert_eq!(
            cat("xXx.2002.1080p.BluRay.x264", &clip),
            Category::Video,
            "the film"
        );
        assert_eq!(cat("Moby Dick 1956", &clip), Category::Video);
        // A signal with audio bytes: not porn, but the signal is kept for the blocklist.
        let c = classify("Club hits XXX", &[f("a.mp3", 50 * MB)]);
        assert_eq!(c.category, Category::Audio);
        assert!(c.adult_signal && c.adult());
        // Name only.
        assert_eq!(cat("Some studio XXX clip", &[]), Category::Porn);
    }

    #[test]
    fn version_2_rules() {
        let clip = [f("clip.mp4", 900 * MB)];
        // JAV-style codes, not years, serials or release words.
        assert!(jav_shape("ABCD-123"));
        assert!(jav_shape("[FHD]ABCD-123"));
        assert!(jav_shape("site.com 12345.com ABCD-1234 x"));
        assert!(jav_shape("ABCD-123.[4K]@x"));
        assert!(!jav_shape("Blade.Runner-2049.1080p"));
        assert!(!jav_shape("Game [SLUS-21269]"));
        assert!(!jav_shape("Show.WEB-DL.1080p"));
        assert!(!jav_shape("Track-12"));
        assert!(!jav_shape("x264-123"));
        assert_eq!(cat("SSIS-123", &clip), Category::Porn);
        assert_eq!(cat("[FHD]SSIS-123", &clip), Category::Porn, "not anime");
        // CJK words as substrings.
        assert_eq!(cat("某某性爱视频", &clip), Category::Porn);
        assert_eq!(cat("某某偷拍美女", &clip), Category::Porn, "two weak");
        assert_eq!(cat("某某美女风景", &clip), Category::Video, "one weak");
        // Adult archives.
        assert_eq!(
            cat("某某性爱视频.zip", &[f("a.zip", 300 * MB)]),
            Category::Porn
        );
        // Games: data archives and the word "game", after the video hints.
        assert_eq!(
            cat(
                "Some Game-GRP",
                &[f("data.pak", 9000 * MB), f("x.exe", 90 * MB)]
            ),
            Category::Game
        );
        assert_eq!(
            cat("某某游戏 完整版", &[f("a.exe", 900 * MB)]),
            Category::Game
        );
        assert_eq!(
            cat("Game.of.Thrones.S01.1080p.BluRay", &[f("a.rar", 4000 * MB)]),
            Category::Video
        );
        // Books: translated doujinshi and manga archives.
        assert_eq!(
            cat("[作者] 作品 [中国翻訳] [DL版].zip", &[f("a.zip", 90 * MB)]),
            Category::Book
        );
    }

    #[test]
    fn codes_are_not_quality_tags_or_ordinary_names() {
        let clip = [f("clip.mp4", 900 * MB)];
        // (name, matches the shape)
        for (name, shape) in [
            ("Some.Film.Bluray-1080p", false),
            ("Some Film (2019) WEBDL-1080p", false),
            ("Some.Show.S01.HDTV-720p", false),
            ("Some Film Bluray-2160p REMUX", false),
            ("Some Film WEBRip-480p", false),
            ("Some Film HDTV-720", false),
            ("Some Film Remux-1080", false),
            ("Spider-Man-720p", false),
            ("The-Matrix-1080p", false),
            ("Show-576i", false),
            ("Film-1080px", false),
            ("Top stars 2021", false),
            ("Concert Jul 2021", false),
            // Ordinary names with the shape: weak, never enough on their own.
            ("AZ-104", true),
            ("AZ-104 Azure Administrator", true),
            ("SC-300", true),
            ("CCNA-200", true),
            ("CCNA-200-301 Course", true),
            ("Room-237", true),
            ("Spider-Man-720", true),
        ] {
            assert_eq!(jav_shape(name), shape, "{name}");
            let c = classify(name, &clip);
            assert_eq!(c.category, Category::Video, "{name}");
            assert!(!c.adult(), "{name}");
            assert_eq!(c.screen_adult(), shape, "{name}");
        }
        // Known labels, alone: still strong.
        for name in [
            "SSIS-123",
            "ssis-123",
            "[FHD]IPX-456",
            "site.com@MIDV-789",
            "ABP-123-C",
            "SSNI-123C",
            "STARS-123ch",
            "PRED-123-UC",
            "MEYD-123.HD",
            "SSIS-123hd.1080p",
            "JUL-456 1080p",
            "SSIS 123",
            "ssis123",
            "AZ-104 SSIS-123",
        ] {
            let c = classify(name, &clip);
            assert_eq!(c.category, Category::Porn, "{name}");
            assert!(c.adult_signal, "{name}");
        }
        // A known label takes any glued letters.
        for name in [
            "SSIS-123RM",
            "SSIS-123HHB",
            "SSIS-123z",
            "SSIS-123R",
            "SSIS-123sub",
            "SSIS-123FHDC",
            "SSIS-1234K",
            "MIDV-123V",
        ] {
            assert!(jav_shape(name), "{name}");
            assert_eq!(cat(name, &clip), Category::Porn, "{name}");
        }
        // But not a resolution.
        for name in ["Stars-1080p", "Start-720p", "Stars-1080i", "Start-2160px"] {
            assert!(!jav_shape(name) && !screen_shape(name), "{name}");
            assert_eq!(cat(name, &clip), Category::Video, "{name}");
        }
        // An unknown label with other letters inside a longer name: screened strictly, not a
        // signal.
        for name in [
            "Some ABCD-123RM Film",
            "Some ABCD-123z",
            "ABCD-123FHDC Film",
        ] {
            assert!(!jav_shape(name), "{name}");
            let c = classify(name, &clip);
            assert_eq!(c.category, Category::Video, "{name}");
            assert!(!c.adult() && c.screen_adult(), "{name}");
            assert_eq!(cat(&format!("{name} naked"), &clip), Category::Video);
        }
        // An unknown label inside a longer name counts as one weak word.
        assert_eq!(cat("Some Film ABCD-123 extra", &clip), Category::Video);
        assert_eq!(cat("Some Film ABCD-123 naked", &clip), Category::Porn);
    }

    /// D196: a label nobody listed (`ABCD`, `QZX`) is adult by the form of the name.
    #[test]
    fn unlisted_codes_are_adult_by_the_form_of_the_name() {
        let clip = [f("clip.mp4", 900 * MB)];
        let adult = [
            // 1. The code is the whole name.
            "ABCD-123",
            "abcd-123.mp4",
            "QZX-969-C",
            "QZX-856-U",
            "ABCD-123RM",
            "ABCD-123_FHD_CH",
            "ABCD-123.1080p.mkv",
            "ABCD-123.[4K]@someone",
            "ABCD-123_4K60FPS",
            "QZ-398",
            "[site.com]ABCD-123",
            "[Some User] ABCD-123",
            "【site.cc】ABCD-123-C",
            "user@board@ABCD-123",
            "site.com 123456.xyz ABCD-123",
            "www.site.com-ABCD-123.avi",
            "site.com-abcd123c",
            "[ABCD-123]",
            // 2. The code comes first.
            "ABCD-123 日本語のタイトル",
            "ABCD-123-中文字幕",
            "QZX-35942 Some Name and Other Name",
            "QZX-35942 - Jan 7, 2015 - Some Name",
            // 3. The uploader's site and an at sign.
            "site.cc@QZXA123",
            "[site.cc]@QZXA123C",
            "www.site.com@some words",
            // 4. Digits before the label.
            "259ABCD-1234",
            "[site.com]300ABCD-123-C",
            // 5. Date codes.
            "010120-001-carib-1080p",
            "010120_001-1pon",
            "[site.com]010120_01-10mu-1080p",
            // 6. In brackets.
            "Some Name - Some Title [ABCD-123]",
            "(Maker)(ABCD-123)Some title",
        ];
        for name in adult {
            let c = classify(name, &clip);
            assert_eq!(c.category, Category::Porn, "{name}");
            assert!(c.adult_signal && c.screen_adult(), "{name}");
            assert!(screen_shape(name), "{name}");
            // Only for videos: a record or a book may be called so.
            let song = [f("01.flac", 90 * MB)];
            assert_eq!(cat(name, &song), Category::Audio, "{name}");
        }
    }

    #[test]
    fn ordinary_names_do_not_have_the_form_of_an_adult_release() {
        let clip = [f("clip.mkv", 900 * MB)];
        for name in [
            "Bluray-1080p",
            "[Some User] Film-1080p",
            "Man-720p.mkv",
            "AZ-104.mp4",
            "[site.com] AZ-104 日本語",
            "[site.com] - SC-300 Some Course",
            "Room-237",
            "Room-237.1080p.mkv",
            "Area-088",
            "UFC-300",
            "Boeing-747",
            "Film-1999",
            "Film-2026.mp4",
            "GOPR-0123.mp4",
            "Clip-04523.wmv",
            "dsc01234.mov",
            "[site.com] - Some.Film.2019.1080p.WEB",
            "Some.Film.2020.2160p.TrueHD.Atmos-123",
            "Some Show - S01E01 [Bluray-1080p]",
            "Some Film [1080p] [Group-1234]",
            "Some Film (Rmvb-465M)",
            "Some Course (AZ-104) Networking",
            "ABCD-123 Some Latin Title",
            "Some.Band.Live@Some.Place.2019",
            "Team.A.vs.Team.B@Place.XviD",
            "101 Dalmatians-1996",
            "320kbps-2013 clips",
            "123456-789 Some Film",
            "THX-1138_Original_Cut.mkv",
            "THX-1138 (1971) [1080p]",
            "THX-1138.1971.1080p.BluRay.x264",
            "SCP-096.mp4",
            "MH-370.mp4",
            "CCTV-10240 Docu",
            "NCT-127 한국어 제목",
            "ABCD-1234 (1971)",
            "ABCD-1234 Some Title 1971 BluRay",
            "ABCD-123 (1971) 한국어 제목",
        ] {
            assert!(!product_code(name), "{name}");
            let c = classify(name, &clip);
            assert!(!c.adult(), "{name}");
            assert_eq!(c.category, Category::Video, "{name}");
        }
    }

    /// A listed label is trusted anywhere in the name; the lists do not contradict each other.
    #[test]
    fn studio_label_list() {
        let clip = [f("clip.mp4", 900 * MB)];
        assert_eq!(cat("Some Title JUQ-123 Some Name", &clip), Category::Porn);
        assert_eq!(cat("Some Title ZZQ-123 Some Name", &clip), Category::Video);
        let labels: Vec<&str> = LABEL_LIST
            .lines()
            .filter(|l| !l.starts_with('#'))
            .flat_map(str::split_whitespace)
            .collect();
        assert!(labels.len() > 100);
        assert!(labels.is_sorted_by(|a, b| a < b), "sorted, no label twice");
        for l in labels {
            assert!((3..=6).contains(&l.len()), "{l}");
            assert!(l.bytes().all(|c| c.is_ascii_lowercase()), "{l}");
            for other in [CODE_STOP, SERIAL_PREFIXES, EXAMS, PLAIN_LABELS, JAV_LABELS] {
                assert!(!other.contains(&l), "{l}");
            }
        }
    }

    #[test]
    fn name_hints_without_a_media_majority() {
        assert_eq!(
            cat(
                "Some.Show.S02.1080p.WEB-DL.x265-GRP",
                &[f("a.rar", 2000 * MB), f("a.r00", 2000 * MB)]
            ),
            Category::Video
        );
        assert_eq!(
            cat(
                "ubuntu-24.04-desktop-amd64.iso",
                &[f("ubuntu-24.04-desktop-amd64.iso", 5000 * MB)]
            ),
            Category::Application
        );
        assert_eq!(
            cat("Some Comics Pack", &[f("a.zip", 300 * MB)]),
            Category::Book
        );
        assert_eq!(cat("random", &[f("a.zip", 300 * MB)]), Category::Other);
    }
}
