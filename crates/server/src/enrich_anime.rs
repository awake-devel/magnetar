//! Offline anime identification on the server (D41, docs/ENRICHMENT-ANIME.md).
//!
//! The downloads and the parsing; the tables, the import and the loop are
//! `crate::db::enrich_anime`.
//!
//! 1. **Datasets**: anime-offline-database (AOD, cedya77 weekly release, `.jsonl.zst`) and Fribb
//!    `anime-list-full.json` are fetched with conditional GET (ETag / Last-Modified), validated
//!    (size, entry count, header) and imported into the private `anime_*` tables in one
//!    transaction; a failed or suspicious download keeps the previous import. Checked weekly.
//! 2. **Matching**: torrents in the anime category (not live-action / music / books / AMV) are
//!    parsed with `parse-torrent-title` and `anitomy-ng` (both titles kept as candidates, plus
//!    alternative titles in brackets), then identified by [`AnimeIndex::identify`]: MAL / AniList
//!    / AniDB ids from `i` tags or description links first, else the offline title match with
//!    the Fribb season remap. DHT-style input (no description, maybe no usable name) falls back
//!    to the largest video file's name.
//! 3. **Results** go to the shared `media` (kind `anime`) and `torrent_media` tables. A `manual`
//!    row is never touched; another matcher's row is replaced only by a more confident match.
//!
//! Enriched data stays on this server: it is never published to Nostr (AOD is ODbL share-alike,
//! Fribb has no licence file).

use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

use anitomy_ng::ElementKind;
use magnetar_core::enrich_anime::{
    self as anime, AnimeIndex, AnimeMatch, AodEntry, FribbPair, Release,
};
use magnetar_core::error::{Error, Result};
use magnetar_core::model::TorrentFile;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::FromRow;

use crate::config::Config;

/// Latest weekly release of the maintained continuation (manami-project was archived
/// 2026-07-04). GitHub redirects `latest` to `download/<year>-<week>/…`, which is recorded as
/// the imported version; a `…/download/2026-43/…` URL pins one release.
pub const DEFAULT_AOD_URL: &str = "https://github.com/cedya77/anime-offline-database/releases/latest/download/anime-offline-database.jsonl.zst";
pub const DEFAULT_FRIBB_URL: &str =
    "https://raw.githubusercontent.com/Fribb/anime-lists/master/anime-list-full.json";

/// Datasets are re-checked (conditional GET) this often.
pub const REFRESH_SECS: i64 = 7 * 24 * 3600;
/// How often the loop looks at the dataset age and for new torrents to match.
pub const LOOP_EVERY: Duration = Duration::from_secs(10 * 60);
/// Pause before the first pass so startup (migrations, first crawl) is not slowed down.
pub const STARTUP_DELAY: Duration = Duration::from_secs(30);
/// Torrents per matching transaction.
pub const BATCH: i64 = 500;
/// Title matches below this are not written (measured precision < 75 %, see the doc).
pub const MIN_CONFIDENCE: f32 = 0.6;
/// Download cap (the compressed AOD is ~6 MB, Fribb ~8 MB, the plain AOD ~61 MB).
pub const MAX_DOWNLOAD: usize = 128 << 20;
/// The AOD release is compressed with `--long` (128 MiB window, above ruzstd's 100 MiB
/// default). The decoder buffer never exceeds the ~61 MB of decompressed JSONL.
pub const MAX_ZSTD_WINDOW: u64 = 256 << 20;
/// Sanity floors: a truncated or wrong file must not replace a good import.
pub const MIN_AOD_ENTRIES: usize = 10_000;
pub const MIN_FRIBB_ENTRIES: usize = 10_000;
/// `category_path` values inside the anime category that are not anime video.
pub const EXCLUDED_PATHS: &[&str] = &[
    "live-action",
    "literature",
    "audio",
    "lossless",
    "pictures",
    "amv",
    "manga",
    "music",
];
/// AOD tags kept as `media.genres`.
const GENRES: &[&str] = &[
    "action",
    "adventure",
    "comedy",
    "drama",
    "ecchi",
    "fantasy",
    "harem",
    "horror",
    "isekai",
    "josei",
    "mahou shoujo",
    "mecha",
    "music",
    "mystery",
    "psychological",
    "romance",
    "sci-fi",
    "science fiction",
    "seinen",
    "shoujo",
    "shounen",
    "slice of life",
    "sports",
    "supernatural",
    "thriller",
];

pub fn aod_source(cfg: &Config) -> String {
    cfg.anime_aod_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_AOD_URL.into())
}

pub fn fribb_source(cfg: &Config) -> String {
    cfg.anime_fribb_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_FRIBB_URL.into())
}

/// `MAGNETAR_ANIME_FRIBB_URL=none` runs on AOD alone (no season remap, no IMDb/TMDB/TVDB ids).
pub fn fribb_enabled(cfg: &Config) -> bool {
    !fribb_source(cfg).eq_ignore_ascii_case("none")
}

// ---------------------------------------------------------------- release names

fn push_title(titles: &mut Vec<String>, t: &str) {
    for piece in std::iter::once(t).chain(t.split(" | ")) {
        let piece = piece.trim();
        if !piece.is_empty() && !titles.iter().any(|x| x == piece) {
            titles.push(piece.to_string());
        }
    }
}

/// Parse a release name: `parse-torrent-title` first (season ranges, years), `anitomy-ng` as a
/// second title candidate and gap filler (it reads fansub names like `[Yameii] X - S01E02
/// [English Dub]` better), then the alternative titles found in brackets.
pub fn parse_release(name: &str) -> Release {
    let p = parse_torrent_title::parse(name);
    let els = anitomy_ng::parse(name, anitomy_ng::Options::default());
    let get = |k: ElementKind| {
        els.iter()
            .find(|e| e.kind == k)
            .map(|e| e.value.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let num = |k: ElementKind| get(k).and_then(|v| v.parse::<i32>().ok());
    let mut titles = Vec::new();
    push_title(&mut titles, p.title());
    if let Some(t) = get(ElementKind::Title) {
        push_title(&mut titles, &t);
    }
    for t in anime::alt_titles(name) {
        push_title(&mut titles, &t);
    }
    let int = |v: Option<i64>| v.and_then(|v| i32::try_from(v).ok());
    // `X Season 3 - 10` reads as seasons 3..=10 to parse-torrent-title; anitomy-ng sees
    // season 3, episode 10. A real range (`S01-S03`) gives anitomy no single season.
    let seasons = p.seasons().unwrap_or_default();
    let season = match (seasons.len(), num(ElementKind::Season)) {
        (n, Some(s)) if n > 1 && p.episode().is_none() && num(ElementKind::Episode).is_some() => {
            Some(s)
        }
        _ => int(seasons.iter().max().copied()),
    };
    Release {
        titles,
        season: season.or_else(|| num(ElementKind::Season)),
        episode: int(p.episode()).or_else(|| num(ElementKind::Episode)),
        year: int(p.year().and_then(|y| y.as_int())).or_else(|| num(ElementKind::Year)),
    }
}

/// Identify one torrent: strong ids, then the name, then (DHT input, odd names) the largest
/// video file's name.
pub fn identify(
    ix: &AnimeIndex,
    title: &str,
    description: &str,
    files: &[TorrentFile],
    external_ids: &[(String, String)],
) -> Option<AnimeMatch> {
    let ids = anime::extract_ids(description, external_ids);
    let name = anime::release_name(title, files);
    let release = parse_release(name);
    if let Some(m) = ix.identify(&ids, &release) {
        return Some(m);
    }
    let file = anime::release_name("", files);
    if !file.is_empty() && file != name {
        return ix.match_release(&parse_release(file));
    }
    None
}

// ---------------------------------------------------------------- datasets

#[derive(Clone, Debug, FromRow)]
pub struct DatasetRow {
    pub name: String,
    pub source: String,
    pub version: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub sha256: String,
    pub rows: i32,
    pub imported_at: i64,
    pub checked_at: i64,
}

pub(crate) enum Fetched {
    NotModified,
    Body {
        bytes: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
        final_url: String,
    },
}

fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

pub(crate) async fn fetch(
    client: &reqwest::Client,
    src: &str,
    prev: Option<&DatasetRow>,
) -> Result<Fetched> {
    if !is_url(src) {
        let path = src.strip_prefix("file://").unwrap_or(src);
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|e| Error::Other(format!("read {path}: {e}")))?;
        if bytes.len() > MAX_DOWNLOAD {
            return Err(Error::Invalid(format!(
                "{path}: larger than {MAX_DOWNLOAD} bytes"
            )));
        }
        return Ok(Fetched::Body {
            bytes,
            etag: None,
            last_modified: None,
            final_url: src.to_string(),
        });
    }
    let mut req = client.get(src);
    if let Some(p) = prev.filter(|p| p.source == src) {
        if let Some(e) = &p.etag {
            req = req.header(reqwest::header::IF_NONE_MATCH, e);
        }
        if let Some(l) = &p.last_modified {
            req = req.header(reqwest::header::IF_MODIFIED_SINCE, l);
        }
    }
    let mut resp = req.send().await?;
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(Fetched::NotModified);
    }
    if !resp.status().is_success() {
        return Err(Error::Server {
            status: resp.status().as_u16(),
            msg: format!("GET {src}"),
        });
    }
    let header = |r: &reqwest::Response, h| {
        r.headers()
            .get(h)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let etag = header(&resp, reqwest::header::ETAG);
    let last_modified = header(&resp, reqwest::header::LAST_MODIFIED);
    let final_url = resp.url().to_string();
    if resp
        .content_length()
        .is_some_and(|n| n as usize > MAX_DOWNLOAD)
    {
        return Err(Error::Invalid(format!(
            "{src}: larger than {MAX_DOWNLOAD} bytes"
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if bytes.len() + chunk.len() > MAX_DOWNLOAD {
            return Err(Error::Invalid(format!(
                "{src}: larger than {MAX_DOWNLOAD} bytes"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Fetched::Body {
        bytes,
        etag,
        last_modified,
        final_url,
    })
}

pub(crate) fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// `2026-43` from `…/releases/download/2026-43/…`.
pub fn release_tag(url: &str) -> Option<String> {
    let rest = url.split_once("/releases/download/")?.1;
    let tag = rest.split('/').next()?;
    (!tag.is_empty()).then(|| tag.to_string())
}

/// Decode AOD bytes (zstd-compressed or plain JSONL), streaming line by line.
pub fn decode_aod(bytes: &[u8]) -> Result<(Option<anime::AodHeader>, Vec<AodEntry>, usize)> {
    const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
    let reader: Box<dyn Read + '_> = if bytes.starts_with(&ZSTD_MAGIC) {
        Box::new(
            ruzstd::decoding::StreamingDecoder::new_with_max_window_size(bytes, MAX_ZSTD_WINDOW)
                .map_err(|e| Error::Invalid(format!("aod zstd: {e}")))?,
        )
    } else {
        Box::new(bytes)
    };
    let mut header = None;
    let mut entries = Vec::new();
    let mut bad = 0;
    for (i, line) in BufReader::new(reader).lines().enumerate() {
        let line = line.map_err(|e| Error::Invalid(format!("aod line {i}: {e}")))?;
        if i == 0 && line.contains("\"$schema\"") {
            header = anime::parse_aod_header(&line);
            continue;
        }
        match anime::parse_aod_line(&line) {
            Ok(Some(e)) => entries.push(e),
            Ok(None) => {}
            Err(_) => bad += 1,
        }
    }
    Ok((header, entries, bad))
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DatasetReport {
    pub name: String,
    /// "imported" | "unchanged" | "fresh" (not due) | "failed"
    pub outcome: String,
    pub version: Option<String>,
    pub rows: usize,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RefreshReport {
    pub datasets: Vec<DatasetReport>,
    pub changed: bool,
}

pub(crate) fn opt_i32(v: Option<u32>) -> Option<i32> {
    v.and_then(|v| i32::try_from(v).ok())
}

pub(crate) fn opt_u32(v: Option<i32>) -> Option<u32> {
    v.and_then(|v| u32::try_from(v).ok())
}

pub(crate) fn pair(tvdb: Option<i32>, tmdb: Option<i32>) -> Option<FribbPair> {
    (tvdb.is_some() || tmdb.is_some()).then_some(FribbPair { tvdb, tmdb })
}

pub(crate) fn genres(tags: &[String]) -> Vec<String> {
    let mut g: Vec<String> = Vec::new();
    for t in tags {
        let t = t.to_lowercase();
        if !GENRES.contains(&t.as_str()) {
            continue;
        }
        let t = if t == "science fiction" {
            "sci-fi".to_string()
        } else {
            t
        };
        if !g.contains(&t) {
            g.push(t);
        }
    }
    g
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fansub_names() {
        let r = parse_release(
            "[Yameii] Rent-a-Girlfriend - S05E04 [English Dub] [CR WEB-DL 720p H264 AAC] [F7D24D3B] (Kanojo, Okarishimasu Season 5 | S5)",
        );
        assert_eq!(r.titles[0], "Rent-a-Girlfriend");
        assert!(
            r.titles
                .iter()
                .any(|t| t == "Kanojo, Okarishimasu Season 5")
        );
        assert_eq!((r.season, r.episode), (Some(5), Some(4)));
        let r = parse_release(
            "[Erai-raws] Fumetsu no Anata e Season 3 - 10 [1080p CR WEB-DL AVC AAC][MultiSub][7ECB6534]",
        );
        assert_eq!((r.season, r.episode), (Some(3), Some(10)));
        let r = parse_release("[SubsPlease] Golden Kamuy - 38 (1080p) [F1434F11].mkv");
        assert_eq!(r.titles[0], "Golden Kamuy");
        assert_eq!((r.season, r.episode), (None, Some(38)));
        let r = parse_release("[Buzz-Subs] Black Clover (2017) S01E158-S01E170 (BD 1080p AV1 AAC)");
        assert_eq!(r.year, Some(2017));
        assert_eq!(r.season, Some(1));
        let r = parse_release(
            "Sousou no Frieren TV-2 | Фрирен [ТВ-2] | Frieren: Beyond Journey's End 2 [2026] [03 of 10]",
        );
        assert!(
            r.titles
                .iter()
                .any(|t| t == "Frieren: Beyond Journey's End 2")
        );
    }

    #[test]
    fn release_tags() {
        assert_eq!(
            release_tag("https://github.com/x/y/releases/download/2026-43/a.jsonl.zst").as_deref(),
            Some("2026-43")
        );
        assert_eq!(release_tag(DEFAULT_FRIBB_URL), None);
    }

    #[test]
    fn decodes_plain_and_zstd_aod() {
        let doc = concat!(
            r#"{"$schema":"x","license":{"name":"ODbL"},"lastUpdate":"2026-10-25"}"#,
            "\n",
            r#"{"sources":["https://myanimelist.net/anime/1"],"title":"Cowboy Bebop","type":"TV","episodes":26}"#,
            "\n"
        );
        let (h, e, bad) = decode_aod(doc.as_bytes()).unwrap();
        assert_eq!(h.unwrap().last_update.as_deref(), Some("2026-10-25"));
        assert_eq!((e.len(), bad), (1, 0));
        // zstd frame of the same document, produced by `zstd -19` (ruzstd only decodes).
        let z = include_bytes!("../tests/data/aod-sample.jsonl.zst");
        let (h, e, bad) = decode_aod(z).unwrap();
        assert!(h.is_some());
        assert_eq!(e[0].title, "Cowboy Bebop");
        assert_eq!(bad, 0);
    }

    #[test]
    fn genre_filter() {
        let tags = ["Action", "female protagonist", "science fiction", "action"]
            .map(String::from)
            .to_vec();
        assert_eq!(genres(&tags), vec!["action", "sci-fi"]);
    }

    #[test]
    fn sources_default_and_override() {
        use clap::Parser;
        let cli = crate::config::Cli::try_parse_from(["magnetar-server", "serve"]).unwrap();
        assert!(cli.config.anime_db);
        assert_eq!(aod_source(&cli.config), DEFAULT_AOD_URL);
        assert_eq!(fribb_source(&cli.config), DEFAULT_FRIBB_URL);
        assert!(fribb_enabled(&cli.config));
        let cli = crate::config::Cli::try_parse_from([
            "magnetar-server",
            "--anime-db",
            "false",
            "--anime-aod-url",
            "/data/aod.jsonl.zst",
            "--anime-fribb-url",
            "None",
            "serve",
        ])
        .unwrap();
        assert!(!cli.config.anime_db);
        assert_eq!(aod_source(&cli.config), "/data/aod.jsonl.zst");
        assert!(!fribb_enabled(&cli.config));
    }
}
