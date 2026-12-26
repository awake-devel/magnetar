//! IMDb non-commercial datasets (D40): the conditional download and the parsing of the files
//! into COPY text. The tables, the import and the lookups are `crate::db::enrich_imdb`.
//!
//! Files (datasets.imdbws.com, refreshed daily upstream, here every
//! `MAGNETAR_IMDB_REFRESH_HOURS`): `title.basics`, `title.ratings`, `title.episode`, and
//! `title.akas` only with `MAGNETAR_IMDB_AKAS=true`. Each download sends `If-Modified-Since`
//! (the stored `Last-Modified`, else the file's mtime), so an unchanged file costs one 304.
//!
//! Ratings are read into memory, then title.basics is streamed (gzip → TSV → COPY text);
//! episodes (and akas) follow. Licence: personal non-commercial use only; nothing here is
//! republished.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, bail};
use magnetar_core::enrich::imdb_match::{NameSource, TitleType, name_keys};
use serde::Serialize;
use sqlx::PgConnection;
use tokio::sync::mpsc;

pub const BASE_URL: &str = "https://datasets.imdbws.com";
pub const BASICS: &str = "title.basics";
pub const RATINGS: &str = "title.ratings";
pub const EPISODE: &str = "title.episode";
pub const AKAS: &str = "title.akas";
/// Whole-download timeout (title.akas is over 500 MB).
pub(crate) const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(3600);
/// COPY chunk size.
const CHUNK: usize = 1 << 20;

#[derive(Clone, Debug)]
pub struct ImdbConfig {
    pub dir: PathBuf,
    pub akas: bool,
    pub base_url: String,
    /// An import with fewer titles is refused (truncated download); [`MIN_TITLES`] normally.
    pub min_titles: u64,
}

/// title.basics had 1,563,990 kept titles on 2026-10-25.
pub const MIN_TITLES: u64 = 500_000;

impl ImdbConfig {
    pub fn datasets(&self) -> Vec<&'static str> {
        let mut v = vec![BASICS, RATINGS, EPISODE];
        if self.akas {
            v.push(AKAS);
        }
        v
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.tsv.gz"))
    }
}

/// Result of one conditional GET.
#[derive(Clone, Debug, Serialize)]
pub struct Fetched {
    pub name: String,
    /// `Last-Modified` of the local copy (from the server, or the file mtime).
    pub version: String,
    pub bytes: u64,
    /// false: 304 Not Modified (or offline with a local copy).
    pub downloaded: bool,
}

fn sidecar(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".last-modified");
    PathBuf::from(p)
}

/// The version string of a local file: its sidecar, else its mtime as an HTTP date.
fn local_version(path: &Path) -> Option<String> {
    if let Ok(s) = std::fs::read_to_string(sidecar(path))
        && !s.trim().is_empty()
    {
        return Some(s.trim().to_string());
    }
    let mtime = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(httpdate::fmt_http_date(mtime))
}

/// Conditional download of `<name>.tsv.gz` into `cfg.dir`. A network error with a local copy
/// present keeps the local copy (offline servers keep working).
pub async fn fetch(
    client: &reqwest::Client,
    cfg: &ImdbConfig,
    name: &str,
) -> anyhow::Result<Fetched> {
    std::fs::create_dir_all(&cfg.dir).with_context(|| format!("create {}", cfg.dir.display()))?;
    let path = cfg.path(name);
    let local = path.exists().then(|| local_version(&path)).flatten();
    let url = format!("{}/{name}.tsv.gz", cfg.base_url.trim_end_matches('/'));
    let mut req = client.get(&url);
    if let Some(v) = &local {
        req = req.header(reqwest::header::IF_MODIFIED_SINCE, v.as_str());
    }
    let keep_local = |why: String| -> anyhow::Result<Fetched> {
        let Some(v) = local.clone() else {
            bail!("{url}: {why} and no local copy");
        };
        tracing::warn!("imdb: {url}: {why}; using the local copy");
        Ok(Fetched {
            name: name.into(),
            version: v,
            bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
            downloaded: false,
        })
    };
    let mut resp = match req.send().await {
        Ok(r) => r,
        Err(e) => return keep_local(e.to_string()),
    };
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED && local.is_some() {
        return Ok(Fetched {
            name: name.into(),
            version: local.unwrap_or_default(),
            bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
            downloaded: false,
        });
    }
    if !resp.status().is_success() {
        return keep_local(format!("HTTP {}", resp.status()));
    }
    let last_modified = resp
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let expected = resp.content_length();
    let part = path.with_extension("gz.part");
    let mut file = tokio::fs::File::create(&part)
        .await
        .with_context(|| format!("create {}", part.display()))?;
    let mut bytes = 0u64;
    let started = Instant::now();
    loop {
        match resp.chunk().await {
            Ok(Some(c)) => {
                bytes += c.len() as u64;
                tokio::io::AsyncWriteExt::write_all(&mut file, &c).await?;
            }
            Ok(None) => break,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&part).await;
                return keep_local(format!("download interrupted: {e}"));
            }
        }
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    file.sync_all().await?;
    drop(file);
    if expected.is_some_and(|n| n != bytes) {
        let _ = tokio::fs::remove_file(&part).await;
        return keep_local(format!("short download ({bytes} of {expected:?} bytes)"));
    }
    tokio::fs::rename(&part, &path).await?;
    let version = match last_modified {
        Some(lm) => {
            std::fs::write(sidecar(&path), &lm)?;
            if let Ok(t) = httpdate::parse_http_date(&lm)
                && let Ok(f) = std::fs::File::options().write(true).open(&path)
            {
                let _ = f.set_modified(t);
            }
            lm
        }
        None => {
            let _ = std::fs::remove_file(sidecar(&path));
            httpdate::fmt_http_date(SystemTime::now())
        }
    };
    tracing::info!(
        "imdb: downloaded {name} ({bytes} bytes in {} s)",
        started.elapsed().as_secs()
    );
    Ok(Fetched {
        name: name.into(),
        version,
        bytes,
        downloaded: true,
    })
}

/// What one import did (logged, and printed by `magnetar-server enrich`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct ImportReport {
    pub titles: u64,
    pub names: u64,
    pub episodes: u64,
    pub akas: u64,
    pub media_refreshed: u64,
    pub seconds: f64,
    /// Total size of the imdb_* tables and their indexes after the swap.
    pub db_bytes: i64,
}

/// COPY text escaping (backslash, tab, newline, CR).
fn esc(out: &mut Vec<u8>, s: &str) {
    for b in s.bytes() {
        match b {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            _ => out.push(b),
        }
    }
}

fn opt_num(out: &mut Vec<u8>, v: &str) {
    if v == "\\N" || v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        out.extend_from_slice(b"\\N");
    } else {
        out.extend_from_slice(v.as_bytes());
    }
}

fn tconst(s: &str) -> Option<u32> {
    s.strip_prefix("tt")?.parse().ok()
}

fn hash_key(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn gz_lines(
    path: &Path,
) -> anyhow::Result<std::io::Lines<BufReader<flate2::read::MultiGzDecoder<std::fs::File>>>> {
    let f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut lines = BufReader::with_capacity(1 << 16, flate2::read::MultiGzDecoder::new(f)).lines();
    // Header row.
    lines.next().transpose()?;
    Ok(lines)
}

/// Sends full chunks to a COPY consumer from a blocking thread.
pub(crate) struct Sink {
    tx: mpsc::Sender<Vec<u8>>,
    buf: Vec<u8>,
    pub(crate) rows: u64,
}

impl Sink {
    pub(crate) fn new(tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(CHUNK + 4096),
            rows: 0,
        }
    }

    fn row_done(&mut self) -> anyhow::Result<()> {
        self.buf.push(b'\n');
        self.rows += 1;
        if self.buf.len() >= CHUNK {
            let full = std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK + 4096));
            self.tx
                .blocking_send(full)
                .map_err(|_| anyhow::anyhow!("COPY consumer stopped"))?;
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> anyhow::Result<u64> {
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            self.tx
                .blocking_send(rest)
                .map_err(|_| anyhow::anyhow!("COPY consumer stopped"))?;
        }
        Ok(self.rows)
    }
}

/// Run `COPY <table> FROM STDIN` fed by `rx` until the producer hangs up.
pub(crate) async fn copy_from(
    conn: &mut PgConnection,
    table: &'static str,
    mut rx: mpsc::Receiver<Vec<u8>>,
) -> anyhow::Result<u64> {
    let mut copy = conn
        .copy_in_raw(&format!("COPY {table} FROM STDIN"))
        .await
        .with_context(|| format!("COPY {table}"))?;
    while let Some(buf) = rx.recv().await {
        if let Err(e) = copy.send(buf).await {
            let _ = copy.abort("send failed").await;
            return Err(e).with_context(|| format!("COPY {table}"));
        }
    }
    Ok(copy.finish().await?)
}

/// tconst → (rating, votes).
pub(crate) fn read_ratings(path: &Path) -> anyhow::Result<HashMap<u32, (f32, u32)>> {
    let mut map = HashMap::with_capacity(1_800_000);
    for line in gz_lines(path)? {
        let line = line?;
        let mut it = line.split('\t');
        let (Some(id), Some(r), Some(v)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        if let (Some(id), Ok(r), Ok(v)) = (tconst(id), r.parse(), v.parse()) {
            map.insert(id, (r, v));
        }
    }
    Ok(map)
}

/// Kept titles: id → (type, hashes of its primary/original name keys).
/// Two hashes are enough to skip most akas that only repeat the primary/original title.
pub(crate) type Kept = HashMap<u32, (TitleType, [u64; 2])>;

/// title.basics → imdb_titles_new + imdb_names_new rows.
pub(crate) fn produce_basics(
    path: &Path,
    ratings: &HashMap<u32, (f32, u32)>,
    titles: &mut Sink,
    names: &mut Sink,
) -> anyhow::Result<Kept> {
    let mut kept: Kept = HashMap::with_capacity(1_700_000);
    for line in gz_lines(path)? {
        let line = line?;
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 9 {
            continue;
        }
        let (Some(id), Some(tt)) = (tconst(f[0]), TitleType::from_imdb(f[1])) else {
            continue;
        };
        if f[4] == "1" {
            continue; // isAdult
        }
        let primary = f[2];
        let original = (f[3] != "\\N" && f[3] != primary).then_some(f[3]);
        // id, title_type, title, original_title, year, end_year, runtime_min, genres, rating, votes
        let b = &mut titles.buf;
        b.extend_from_slice(format!("{id}\t{}\t", tt.code()).as_bytes());
        esc(b, primary);
        b.push(b'\t');
        match original {
            Some(o) => esc(b, o),
            None => b.extend_from_slice(b"\\N"),
        }
        b.push(b'\t');
        opt_num(b, f[5]);
        b.push(b'\t');
        opt_num(b, f[6]);
        b.push(b'\t');
        opt_num(b, f[7]);
        b.push(b'\t');
        if f[8] == "\\N" || f[8].is_empty() {
            b.extend_from_slice(b"{}");
        } else {
            b.push(b'{');
            for (i, g) in f[8].split(',').enumerate() {
                if i > 0 {
                    b.push(b',');
                }
                // Genre names are plain words; quote anyway for the array literal.
                b.push(b'"');
                esc(b, &g.replace(['"', '\\', '{', '}', ','], ""));
                b.push(b'"');
            }
            b.push(b'}');
        }
        b.push(b'\t');
        match ratings.get(&id) {
            Some((r, v)) => b.extend_from_slice(format!("{r}\t{v}").as_bytes()),
            None => b.extend_from_slice(b"\\N\t0"),
        }
        titles.row_done()?;

        let mut hashes = [0u64; 2];
        let mut seen: Vec<String> = Vec::with_capacity(4);
        for (src, t) in [
            (NameSource::Primary, Some(primary)),
            (NameSource::Original, original),
        ] {
            let Some(t) = t else { continue };
            for k in name_keys(t) {
                if seen.contains(&k) {
                    continue;
                }
                if let Some(slot) = hashes.iter_mut().find(|h| **h == 0) {
                    *slot = hash_key(&k);
                }
                esc(&mut names.buf, &k);
                names
                    .buf
                    .extend_from_slice(format!("\t{id}\t{}", src as i16).as_bytes());
                names.row_done()?;
                seen.push(k);
            }
        }
        kept.insert(id, (tt, hashes));
    }
    Ok(kept)
}

/// Episode record size in `imdb_episodes.data`.
pub const EPISODE_RECORD: usize = 9;

/// Packed record for one episode (see the migration).
fn episode_record(
    id: u32,
    parent: u32,
    season: Option<i16>,
    episode: Option<i16>,
) -> [u8; EPISODE_RECORD] {
    let mut r = [0u8; EPISODE_RECORD];
    r[0] = (id & 0xff) as u8;
    r[1..5].copy_from_slice(&parent.to_le_bytes());
    r[5..7].copy_from_slice(&season.unwrap_or(i16::MIN).to_le_bytes());
    r[7..9].copy_from_slice(&episode.unwrap_or(i16::MIN).to_le_bytes());
    r
}

/// Find an episode in a bucket's packed records: (parent, season, episode).
pub fn find_episode(data: &[u8], id: u32) -> Option<(u32, Option<i32>, Option<i32>)> {
    let low = (id & 0xff) as u8;
    data.as_chunks::<EPISODE_RECORD>()
        .0
        .iter()
        .find(|r| r[0] == low)
        .map(|r| {
            let parent = u32::from_le_bytes([r[1], r[2], r[3], r[4]]);
            let num = |a: u8, b: u8| {
                Some(i16::from_le_bytes([a, b]))
                    .filter(|n| *n != i16::MIN)
                    .map(i32::from)
            };
            (parent, num(r[5], r[6]), num(r[7], r[8]))
        })
}

/// title.episode → imdb_episodes_new (episodes of kept series only), packed by `id >> 8`. The
/// file is sorted as text (tt10… before tt2…), so buckets are collected first.
pub(crate) fn produce_episodes(path: &Path, kept: &Kept, out: &mut Sink) -> anyhow::Result<u64> {
    let mut buckets: HashMap<u32, Vec<u8>> = HashMap::with_capacity(200_000);
    let mut n = 0u64;
    for line in gz_lines(path)? {
        let line = line?;
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 4 {
            continue;
        }
        let (Some(id), Some(parent)) = (tconst(f[0]), tconst(f[1])) else {
            continue;
        };
        if !kept.get(&parent).is_some_and(|(t, _)| t.is_series()) {
            continue;
        }
        let rec = episode_record(id, parent, f[2].parse().ok(), f[3].trim_end().parse().ok());
        buckets.entry(id >> 8).or_default().extend_from_slice(&rec);
        n += 1;
    }
    let mut keys: Vec<u32> = buckets.keys().copied().collect();
    keys.sort_unstable();
    for k in keys {
        let data = &buckets[&k];
        // bytea hex input: \\x + hex (the backslash is escaped for COPY text).
        out.buf.extend_from_slice(format!("{k}\t\\\\x").as_bytes());
        out.buf.extend_from_slice(hex::encode(data).as_bytes());
        out.row_done()?;
    }
    Ok(n)
}

/// title.akas → extra imdb_names_new rows (source 3), minus keys the title already has.
pub(crate) fn produce_akas(path: &Path, kept: &Kept, names: &mut Sink) -> anyhow::Result<()> {
    let mut last: Option<u32> = None;
    let mut seen: HashSet<u64> = HashSet::new();
    for line in gz_lines(path)? {
        let line = line?;
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 3 {
            continue;
        }
        let Some(id) = tconst(f[0]) else { continue };
        let Some((_, own)) = kept.get(&id) else {
            continue;
        };
        if last != Some(id) {
            last = Some(id);
            seen.clear();
            seen.extend(own.iter().copied().filter(|h| *h != 0));
        }
        for k in name_keys(f[2]) {
            if seen.insert(hash_key(&k)) {
                esc(&mut names.buf, &k);
                names
                    .buf
                    .extend_from_slice(format!("\t{id}\t{}", NameSource::Aka as i16).as_bytes());
                names.row_done()?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_escaping() {
        let mut b = Vec::new();
        esc(&mut b, "a\tb\\c\nd");
        assert_eq!(b, b"a\\tb\\\\c\\nd");
        let mut b = Vec::new();
        opt_num(&mut b, "\\N");
        opt_num(&mut b, "1999");
        opt_num(&mut b, "12a");
        assert_eq!(b, b"\\N1999\\N");
        assert_eq!(tconst("tt0133093"), Some(133093));
        assert!(tconst("nm0000206").is_none());
        let mut data = Vec::new();
        data.extend_from_slice(&episode_record(0x0012_3456, 944_947, Some(1), Some(2)));
        data.extend_from_slice(&episode_record(0x0012_3457, 944_947, None, None));
        assert_eq!(
            find_episode(&data, 0x0012_3456),
            Some((944_947, Some(1), Some(2)))
        );
        assert_eq!(
            find_episode(&data, 0x0012_3457),
            Some((944_947, None, None))
        );
        assert_eq!(find_episode(&data, 0x0012_3458), None);
    }

    /// Real conditional GET against datasets.imdbws.com (title.ratings, ~9 MB).
    #[tokio::test]
    #[ignore = "network"]
    async fn conditional_download() {
        magnetar_core::http::install_crypto_provider();
        let dir =
            std::env::temp_dir().join(format!("magnetar-fetch-{:016x}", rand::random::<u64>()));
        let cfg = ImdbConfig {
            dir: dir.clone(),
            akas: false,
            base_url: BASE_URL.into(),
            min_titles: MIN_TITLES,
        };
        let client = magnetar_core::http::client(DOWNLOAD_TIMEOUT).unwrap();
        let first = fetch(&client, &cfg, RATINGS).await.unwrap();
        assert!(first.downloaded && first.bytes > 1_000_000, "{first:?}");
        let again = fetch(&client, &cfg, RATINGS).await.unwrap();
        assert!(!again.downloaded, "second fetch must be a 304: {again:?}");
        assert_eq!(again.version, first.version);
        assert!(read_ratings(&cfg.path(RATINGS)).unwrap().len() > 1_000_000);
        let _ = std::fs::remove_dir_all(dir);
    }
}
