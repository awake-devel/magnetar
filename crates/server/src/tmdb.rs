//! TMDB decoration (D42, docs/ENRICHMENT-TMDB.md): overviews, episode names and posters for
//! media already identified offline (IMDb datasets / anime lists). TMDB is only asked **by ID**
//! (`/find/{imdb}` once, then `/movie|tv/{id}`), lazily when a torrent detail is opened plus a
//! small background prefetch. Results live in `media_extra` (≤ 6 months, TMDB terms §1.C) and
//! posters on disk, content-addressed; the phone only talks to this server.
//!
//! Never republished anywhere (TMDB data is not redistributable).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use magnetar_core::error::{Error, Result};
use magnetar_core::model::{MediaInfo, MediaKind};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use sqlx::types::Json;

use crate::config::Config;

pub const API_BASE: &str = "https://api.themoviedb.org/3";
pub const IMAGE_BASE: &str = "https://image.tmdb.org/t/p";
/// Poster variant cached and served (TMDB sizes: w92 w154 w185 w342 w500 w780 original).
pub const POSTER_SIZE: &str = "w342";
/// Details and episode names older than this are refetched when viewed or prefetched.
pub const REFRESH_SECS: i64 = 90 * 86400;
/// Hard limit: anything older is deleted (TMDB API terms §1.C: no caching beyond 6 months).
pub const PURGE_SECS: i64 = 180 * 86400;
/// A `/find` that matched nothing is retried after this.
pub const NEGATIVE_SECS: i64 = 30 * 86400;
/// The same job is not queued again within this window (covers failures too).
pub(crate) const REQUEUE_SECS: u64 = 15 * 60;
const MAX_IMAGE_BYTES: usize = 2 << 20;
const MAX_ATTEMPTS: u32 = 4;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);
pub(crate) const QUEUE: usize = 256;
pub(crate) const WORKERS: usize = 2;
pub(crate) const PREFETCH_TICK: Duration = Duration::from_secs(10 * 60);
pub(crate) const PURGE_EVERY: Duration = Duration::from_secs(6 * 3600);

pub const SRC_DETAILS: &str = "tmdb";
pub const SRC_FIND: &str = "tmdb_find";
pub const SRC_IMAGE: &str = "tmdb_image";
/// D48: the IMDb id TMDB gave an IMDb-less row (`ImdbSeen`, lang ''), so the backfill does not
/// ask again before [`NEGATIVE_SECS`].
pub const SRC_IMDB: &str = "tmdb_imdb";
/// Rows per backfill query (D48).
pub const BACKFILL_BATCH: i64 = 100;
/// Pause between backfill passes (new TMDB-only rows keep appearing).
pub(crate) const BACKFILL_EVERY: Duration = Duration::from_secs(6 * 3600);
/// Wait after start before the first pass, so the enrichers and the index go first.
pub(crate) const BACKFILL_DELAY: Duration = Duration::from_secs(120);
/// A pass stops after this many failures in a row (bad token, TMDB down).
pub(crate) const BACKFILL_MAX_FAILURES: u32 = 5;

pub fn season_source(season: i32) -> String {
    format!("tmdb_season:{season}")
}

/// Everything the TMDB client needs; built from env by [`TmdbConfig::from_config`].
#[derive(Clone, Debug)]
pub struct TmdbConfig {
    pub token: String,
    /// TMDB language tags, first = preferred ("en-US", "fr-FR").
    pub langs: Vec<String>,
    pub rps: u32,
    pub image_dir: PathBuf,
    pub prefetch_per_hour: u32,
    pub api_base: String,
    pub image_base: String,
}

impl TmdbConfig {
    /// None when `MAGNETAR_TMDB_TOKEN` is unset or empty (TMDB off).
    pub fn from_config(cfg: &Config) -> Option<Self> {
        let token = cfg
            .tmdb_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())?;
        let mut langs: Vec<String> = cfg
            .tmdb_langs
            .iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        langs.dedup();
        if langs.is_empty() {
            langs.push("en-US".into());
        }
        Some(Self {
            token: token.to_string(),
            langs,
            rps: cfg.tmdb_rps.max(1),
            image_dir: cfg.image_cache_dir(),
            prefetch_per_hour: cfg.tmdb_prefetch_per_hour,
            api_base: API_BASE.into(),
            image_base: IMAGE_BASE.into(),
        })
    }
}

/// Token bucket: `rate` per second, bursts of `cap`.
struct Bucket {
    rate: f64,
    cap: f64,
    state: tokio::sync::Mutex<(f64, Instant)>,
}

impl Bucket {
    fn new(rps: u32) -> Self {
        let cap = f64::from(rps.clamp(1, 5));
        Self {
            rate: f64::from(rps.max(1)),
            cap,
            state: tokio::sync::Mutex::new((cap, Instant::now())),
        }
    }

    async fn take(&self) {
        loop {
            let wait = {
                let mut s = self.state.lock().await;
                let now = Instant::now();
                s.0 = (s.0 + now.duration_since(s.1).as_secs_f64() * self.rate).min(self.cap);
                s.1 = now;
                if s.0 >= 1.0 {
                    s.0 -= 1.0;
                    return;
                }
                Duration::from_secs_f64((1.0 - s.0) / self.rate)
            };
            tokio::time::sleep(wait).await;
        }
    }
}

/// `Retry-After` in seconds (HTTP-date form is not used by TMDB; it falls back to backoff).
fn retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = h.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    v.trim().parse::<u64>().ok().map(Duration::from_secs)
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(1 << attempt.min(5)).min(MAX_RETRY_WAIT)
}

/// One language's text for a movie or show (stored as `media_extra(source='tmdb', lang)`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TmdbText {
    /// "movie" | "tv"
    pub tmdb_kind: String,
    pub tmdb_id: u32,
    pub title: Option<String>,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Episode {
    pub episode: i32,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub air_date: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SeasonText {
    pub episodes: Vec<Episode>,
}

/// `/find` outcome (lang ''): the ids TMDB returned for the IMDb id, none = no match.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FindResult {
    pub movie: Option<u32>,
    pub tv: Option<u32>,
}

/// What TMDB said about the IMDb id of an IMDb-less row (lang '', D48).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ImdbSeen {
    pub imdb: Option<String>,
}

/// The IMDb id in a details body: movies carry `imdb_id`, shows only through
/// `append_to_response=external_ids` (`external_ids.imdb_id`). Empty or malformed = None.
pub fn imdb_from_details(body: &Value) -> Option<u32> {
    [&body["imdb_id"], &body["external_ids"]["imdb_id"]]
        .into_iter()
        .filter_map(|v| v.as_str())
        .find_map(|s| magnetar_core::enrich::ids::imdb_num(s.trim()))
        .filter(|n| *n > 0)
}

/// A cached poster file (lang '').
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ImageRef {
    pub path: String,
    pub size: String,
    pub sha256: String,
    pub content_type: String,
    pub bytes: u64,
}

fn non_empty(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// "fr-FR" -> ("fr", Some("FR")).
fn split_lang(lang: &str) -> (String, Option<String>) {
    match lang.split_once('-') {
        Some((l, r)) => (l.to_ascii_lowercase(), Some(r.to_ascii_uppercase())),
        None => (lang.to_ascii_lowercase(), None),
    }
}

/// Per configured language text from a `/movie|tv/{id}?append_to_response=translations`
/// body. The body itself is in `langs[0]`; the others come from `translations`, exact region
/// first, then any region of the same language.
pub fn texts_from_details(
    body: &Value,
    tmdb_kind: &str,
    tmdb_id: u32,
    langs: &[String],
) -> Vec<(String, TmdbText)> {
    let poster_path = non_empty(&body["poster_path"]);
    let backdrop_path = non_empty(&body["backdrop_path"]);
    let translations = body["translations"]["translations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let find = |lang: &str| -> Option<&Value> {
        let (l, region) = split_lang(lang);
        let same_lang = |t: &&Value| t["iso_639_1"].as_str() == Some(l.as_str());
        translations
            .iter()
            .filter(same_lang)
            .find(|t| {
                region
                    .as_deref()
                    .is_some_and(|r| t["iso_3166_1"].as_str() == Some(r))
            })
            .or_else(|| translations.iter().find(same_lang))
            .map(|t| &t["data"])
    };
    let title_of = |v: &Value| non_empty(&v["title"]).or_else(|| non_empty(&v["name"]));
    langs
        .iter()
        .enumerate()
        .map(|(i, lang)| {
            let tr = find(lang);
            let pick = |k: &str| -> Option<String> {
                let main = (i == 0).then(|| non_empty(&body[k])).flatten();
                main.or_else(|| tr.and_then(|d| non_empty(&d[k])))
            };
            let title = if i == 0 {
                title_of(body).or_else(|| tr.and_then(title_of))
            } else {
                tr.and_then(title_of)
            };
            let text = TmdbText {
                tmdb_kind: tmdb_kind.to_string(),
                tmdb_id,
                title,
                overview: pick("overview"),
                tagline: pick("tagline"),
                poster_path: poster_path.clone(),
                backdrop_path: backdrop_path.clone(),
            };
            (lang.clone(), text)
        })
        .collect()
}

pub fn season_from_body(body: &Value) -> SeasonText {
    let episodes = body["episodes"]
        .as_array()
        .map(|eps| {
            eps.iter()
                .filter_map(|e| {
                    Some(Episode {
                        episode: i32::try_from(e["episode_number"].as_i64()?).ok()?,
                        name: non_empty(&e["name"]),
                        overview: non_empty(&e["overview"]),
                        air_date: non_empty(&e["air_date"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    SeasonText { episodes }
}

/// Which TMDB entry an IMDb id is, preferring the kind the offline matcher decided.
pub fn find_from_body(body: &Value, kind: MediaKind) -> FindResult {
    let first = |k: &str, id: &str| -> Option<u32> {
        body[k]
            .as_array()?
            .first()
            .and_then(|v| v[id].as_u64())
            .and_then(|v| u32::try_from(v).ok())
    };
    let movie = first("movie_results", "id");
    // An episode's IMDb id resolves to its show.
    let tv = first("tv_results", "id").or_else(|| first("tv_episode_results", "show_id"));
    match kind {
        MediaKind::Movie => FindResult {
            movie,
            tv: movie.is_none().then_some(tv).flatten(),
        },
        MediaKind::Series | MediaKind::Anime => FindResult {
            movie: tv.is_none().then_some(movie).flatten(),
            tv,
        },
    }
}

#[derive(FromRow)]
pub(crate) struct ExtraRow {
    source: String,
    lang: String,
    json: Json<Value>,
    fetched_at: i64,
}

/// The `media_extra` rows of one media, decoded.
#[derive(Default, Debug)]
pub struct Extras {
    pub details: HashMap<String, (TmdbText, i64)>,
    pub seasons: HashMap<(i32, String), (SeasonText, i64)>,
    pub find: Option<(FindResult, i64)>,
    pub image: Option<(ImageRef, i64)>,
}

impl Extras {
    pub(crate) fn from_rows(rows: Vec<ExtraRow>) -> Self {
        let mut x = Extras::default();
        for r in rows {
            let v = r.json.0;
            match r.source.as_str() {
                SRC_DETAILS => {
                    if let Ok(t) = serde_json::from_value(v) {
                        x.details.insert(r.lang, (t, r.fetched_at));
                    }
                }
                SRC_FIND => x.find = serde_json::from_value(v).ok().map(|f| (f, r.fetched_at)),
                SRC_IMAGE => x.image = serde_json::from_value(v).ok().map(|i| (i, r.fetched_at)),
                s => {
                    if let Some(n) = s.strip_prefix("tmdb_season:").and_then(|n| n.parse().ok())
                        && let Ok(t) = serde_json::from_value(v)
                    {
                        x.seasons.insert((n, r.lang), (t, r.fetched_at));
                    }
                }
            }
        }
        x
    }

    /// Oldest fetch time of the details rows (None = never fetched).
    pub(crate) fn details_age(&self) -> Option<i64> {
        self.details.values().map(|(_, at)| *at).min()
    }

    pub(crate) fn any_details(&self) -> Option<&TmdbText> {
        self.details.values().map(|(t, _)| t).next()
    }
}

/// What to fetch: a media, and the season whose episode names are wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Job {
    pub media_id: i64,
    pub season: Option<i32>,
}

/// What one backfill run did (D48).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackfillReport {
    pub checked: u64,
    pub set: u64,
    pub merged: u64,
    /// TMDB has no IMDb id for the entry (or no entry any more).
    pub no_imdb: u64,
    /// IMDb id held by an anime row, or the row changed meanwhile.
    pub skipped: u64,
    pub failed: u64,
    /// No candidate left.
    pub done: bool,
}

/// The HTTP side: requests to TMDB, paced and authorised.
pub struct Client {
    pub cfg: TmdbConfig,
    http: reqwest::Client,
    bucket: Bucket,
    requests: AtomicU64,
}

impl Client {
    pub(crate) fn new(cfg: TmdbConfig) -> Result<Self> {
        Ok(Self {
            bucket: Bucket::new(cfg.rps),
            http: magnetar_core::http::client(Duration::from_secs(20))?,
            cfg,
            requests: AtomicU64::new(0),
        })
    }

    /// HTTP requests sent to TMDB (API + images, retries included) since start.
    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    fn authorize(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let t = &self.cfg.token;
        // A v3 API key is 32 hex chars; anything else is a v4 read access token.
        if t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
            rb.query(&[("api_key", t.as_str())])
        } else {
            rb.bearer_auth(t)
        }
    }

    /// GET with rate limit and retries (429/5xx/network, honouring Retry-After).
    /// Ok(None) on 404.
    async fn get(
        &self,
        url: &str,
        query: &[(&str, &str)],
        api: bool,
    ) -> Result<Option<reqwest::Response>> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            self.bucket.take().await;
            let n = self.requests.fetch_add(1, Ordering::Relaxed) + 1;
            // Path only: never the query (a v3 key would travel there).
            tracing::debug!(
                "tmdb request #{n}: GET {}",
                url.split('?').next().unwrap_or("")
            );
            let mut rb = self.http.get(url).query(query);
            if api {
                rb = self.authorize(rb);
            }
            // `without_url` everywhere a reqwest error is kept: its Display appends the request
            // URL, query included, and a v3 key travels in the query.
            let wait = match rb.send().await.map_err(reqwest::Error::without_url) {
                Ok(r) if r.status().is_success() => return Ok(Some(r)),
                Ok(r) if r.status() == StatusCode::NOT_FOUND => return Ok(None),
                Ok(r)
                    if r.status() == StatusCode::TOO_MANY_REQUESTS
                        || r.status().is_server_error() =>
                {
                    let wait = retry_after(r.headers()).unwrap_or_else(|| backoff(attempt));
                    if attempt >= MAX_ATTEMPTS {
                        return Err(Error::Server {
                            status: r.status().as_u16(),
                            msg: format!("tmdb: gave up after {attempt} attempts"),
                        });
                    }
                    tracing::debug!("tmdb {}: retry in {wait:?}", r.status());
                    wait.min(MAX_RETRY_WAIT)
                }
                Ok(r) => {
                    let status = r.status().as_u16();
                    let body: String = r
                        .text()
                        .await
                        .unwrap_or_default()
                        .chars()
                        .take(200)
                        .collect();
                    return Err(Error::Server {
                        status,
                        msg: format!("tmdb: {body}"),
                    });
                }
                Err(e) if attempt < MAX_ATTEMPTS => {
                    tracing::debug!("tmdb: {e}; retrying");
                    backoff(attempt)
                }
                Err(e) => return Err(e.into()),
            };
            tokio::time::sleep(wait).await;
        }
    }

    pub(crate) async fn get_json(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Option<Value>> {
        let url = format!("{}{path}", self.cfg.api_base);
        match self.get(&url, query, true).await? {
            Some(r) => Ok(Some(r.json().await.map_err(reqwest::Error::without_url)?)),
            None => Ok(None),
        }
    }

    pub fn image_file(&self, i: &ImageRef) -> PathBuf {
        image_path(&self.cfg.image_dir, &i.sha256, &i.content_type)
    }

    /// Download `{image_base}/w342{path}` into the content-addressed cache.
    pub(crate) async fn fetch_poster(&self, path: &str) -> Result<Option<ImageRef>> {
        if !path.starts_with('/') || path.contains("..") {
            return Err(Error::Invalid(format!("bad poster path {path:?}")));
        }
        let url = format!("{}/{POSTER_SIZE}{path}", self.cfg.image_base);
        let Some(resp) = self.get(&url, &[], false).await? else {
            return Ok(None);
        };
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        if !matches!(
            content_type.as_str(),
            "image/jpeg" | "image/png" | "image/webp"
        ) {
            return Err(Error::Invalid(format!(
                "poster content-type {content_type:?}"
            )));
        }
        let bytes = read_image(resp).await?;
        let sha = hex::encode(Sha256::digest(&bytes));
        let file = image_path(&self.cfg.image_dir, &sha, &content_type);
        if !file.is_file() {
            write_atomic(&file, &bytes).await?;
        }
        Ok(Some(ImageRef {
            path: path.to_string(),
            size: POSTER_SIZE.into(),
            sha256: sha,
            content_type,
            bytes: bytes.len() as u64,
        }))
    }
}

/// Overview (first language that has one), poster URL, episode name and TMDB id from cache.
pub fn apply_extras(m: &mut MediaInfo, x: &Extras, langs: &[String]) {
    let texts = || {
        langs
            .iter()
            .filter_map(|l| x.details.get(l).map(|(t, _)| t))
    };
    if let Some(o) = texts().find_map(|t| t.overview.clone()) {
        m.overview = Some(o);
    }
    if texts().any(|t| t.poster_path.is_some()) || x.image.is_some() {
        m.poster = Some(format!("/api/v1/media/{}/poster", m.media_id));
    }
    if m.tmdb.is_none()
        && let Some(t) = texts().next()
    {
        let k = if t.tmdb_kind == "movie" {
            MediaKind::Movie
        } else {
            MediaKind::Series
        };
        m.tmdb = Some((k, t.tmdb_id));
    }
    if let (Some(s), Some(e)) = (m.season, m.episode) {
        m.episode_title = langs.iter().find_map(|l| {
            x.seasons
                .get(&(s, l.clone()))
                .and_then(|(st, _)| st.episodes.iter().find(|ep| ep.episode == e))
                .and_then(|ep| ep.name.clone())
        });
    }
}

fn ext_of(content_type: &str) -> &'static str {
    match content_type {
        "image/png" => "png",
        "image/webp" => "webp",
        _ => "jpg",
    }
}

/// `<dir>/<sha[0..2]>/<sha>.<ext>`.
pub fn image_path(dir: &Path, sha: &str, content_type: &str) -> PathBuf {
    let shard = sha.get(..2).unwrap_or("00");
    dir.join(shard)
        .join(format!("{sha}.{}", ext_of(content_type)))
}

/// A poster body, streamed with the MAX_IMAGE_BYTES cap (D111): never buffered whole first.
async fn read_image(resp: reqwest::Response) -> Result<Vec<u8>> {
    let bytes = magnetar_core::body::read_capped(resp, MAX_IMAGE_BYTES)
        .await
        .map_err(|e| match e {
            magnetar_core::body::BodyError::TooLarge { cap } => {
                Error::Invalid(format!("poster larger than {cap} bytes"))
            }
            magnetar_core::body::BodyError::Http(e) => e.without_url().into(),
        })?;
    if bytes.is_empty() {
        return Err(Error::Invalid("empty poster".into()));
    }
    Ok(bytes)
}

async fn write_atomic(file: &Path, bytes: &[u8]) -> Result<()> {
    let io = |e: std::io::Error| Error::Other(format!("{}: {e}", file.display()));
    if let Some(dir) = file.parent() {
        tokio::fs::create_dir_all(dir).await.map_err(io)?;
    }
    let tmp = file.with_extension(format!("tmp{}", rand::random::<u32>()));
    tokio::fs::write(&tmp, bytes).await.map_err(io)?;
    tokio::fs::rename(&tmp, file).await.map_err(io)
}

pub(crate) fn remove_unreferenced(dir: &Path, keep: &std::collections::HashSet<String>) -> u64 {
    let mut removed = 0;
    let Ok(shards) = std::fs::read_dir(dir) else {
        return 0;
    };
    for shard in shards.flatten() {
        let Ok(files) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for f in files.flatten() {
            let p = f.path();
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if !keep.contains(stem) && std::fs::remove_file(&p).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn langs() -> Vec<String> {
        vec!["en-US".into(), "fr-FR".into()]
    }

    /// D111: a poster streamed past MAX_IMAGE_BYTES without Content-Length (and never ending)
    /// is cut off at the cap; a whole-body read would wait for the client timeout.
    #[tokio::test]
    async fn poster_read_is_capped_while_streaming() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/w342/p.jpg", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = conn.read(&mut buf).await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nConnection: close\r\n\r\n";
            if conn.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let _ = conn
                .write_all(&vec![0u8; MAX_IMAGE_BYTES + (1 << 20)])
                .await;
            tokio::time::sleep(Duration::from_secs(300)).await;
        });
        let client = magnetar_core::http::client(Duration::from_secs(300)).unwrap();
        let resp = client.get(&url).send().await.unwrap();
        let res = tokio::time::timeout(Duration::from_secs(10), read_image(resp))
            .await
            .expect("the poster was buffered past MAX_IMAGE_BYTES");
        let err = res.unwrap_err().to_string();
        assert!(err.contains("larger than"), "{err}");
    }

    #[test]
    fn details_per_language() {
        let body = json!({
            "id": 27205, "title": "Inception", "overview": "A thief…", "tagline": "Your mind",
            "poster_path": "/p.jpg", "backdrop_path": "/b.jpg",
            "translations": {"translations": [
                {"iso_639_1": "fr", "iso_3166_1": "CA", "data": {"title": "Origine", "overview": "QC"}},
                {"iso_639_1": "fr", "iso_3166_1": "FR", "data": {"title": "Inception", "overview": "Dom Cobb…", "tagline": ""}},
                {"iso_639_1": "en", "iso_3166_1": "US", "data": {"title": "", "overview": "en tr"}}
            ]}
        });
        let t = texts_from_details(&body, "movie", 27205, &langs());
        assert_eq!(t[0].0, "en-US");
        assert_eq!(t[0].1.overview.as_deref(), Some("A thief…"));
        assert_eq!(t[0].1.title.as_deref(), Some("Inception"));
        assert_eq!(t[1].1.overview.as_deref(), Some("Dom Cobb…"));
        assert_eq!(t[1].1.tagline, None);
        assert_eq!(t[1].1.poster_path.as_deref(), Some("/p.jpg"));
        // Same language, other region, when the exact one is missing.
        let t = texts_from_details(&body, "movie", 1, &["fr-BE".to_string()]);
        assert_eq!(t[0].1.overview.as_deref(), Some("A thief…"));
        let t = texts_from_details(&body, "movie", 1, &["en-US".into(), "fr-BE".into()]);
        assert_eq!(t[1].1.overview.as_deref(), Some("QC"));
        // TV uses `name`; empty main overview falls back to the translation.
        let tv = json!({"name": "Dark", "overview": "", "translations": {"translations": [
            {"iso_639_1": "en", "iso_3166_1": "US", "data": {"name": "Dark", "overview": "Kids vanish"}}]}});
        let t = texts_from_details(&tv, "tv", 70523, &langs());
        assert_eq!(t[0].1.title.as_deref(), Some("Dark"));
        assert_eq!(t[0].1.overview.as_deref(), Some("Kids vanish"));
        assert_eq!(t[1].1.overview, None);
    }

    #[test]
    fn find_prefers_matched_kind() {
        let b = json!({"movie_results": [{"id": 5}], "tv_results": [{"id": 7}], "tv_episode_results": []});
        assert_eq!(
            find_from_body(&b, MediaKind::Movie),
            FindResult {
                movie: Some(5),
                tv: None
            }
        );
        assert_eq!(
            find_from_body(&b, MediaKind::Series),
            FindResult {
                movie: None,
                tv: Some(7)
            }
        );
        let ep = json!({"movie_results": [], "tv_results": [], "tv_episode_results": [{"id": 1, "show_id": 1399}]});
        assert_eq!(find_from_body(&ep, MediaKind::Series).tv, Some(1399));
        assert_eq!(
            find_from_body(&Value::Null, MediaKind::Anime),
            FindResult::default()
        );
    }

    #[test]
    fn seasons_and_apply() {
        let s = season_from_body(&json!({"episodes": [
            {"episode_number": 1, "name": "Winter Is Coming", "overview": "x"},
            {"episode_number": 2, "name": ""}, {"name": "no number"}]}));
        assert_eq!(s.episodes.len(), 2);
        assert_eq!(s.episodes[1].name, None);
        let mut x = Extras::default();
        x.seasons.insert((1, "fr-FR".into()), (s, 0));
        x.details.insert(
            "fr-FR".into(),
            (
                TmdbText {
                    tmdb_kind: "tv".into(),
                    tmdb_id: 1399,
                    overview: Some("FR".into()),
                    poster_path: Some("/p.jpg".into()),
                    ..Default::default()
                },
                0,
            ),
        );
        x.details.insert(
            "en-US".into(),
            (
                TmdbText {
                    tmdb_kind: "tv".into(),
                    tmdb_id: 1399,
                    ..Default::default()
                },
                0,
            ),
        );
        let mut m = MediaInfo {
            kind: MediaKind::Series,
            title: "Game of Thrones".into(),
            original_title: None,
            year: Some(2011),
            end_year: Some(2019),
            genres: vec![],
            rating: None,
            votes: None,
            runtime_min: None,
            season: Some(1),
            episode: Some(1),
            imdb: Some("tt0944947".into()),
            tmdb: None,
            mal: None,
            anilist: None,
            method: "itag".into(),
            confidence: 1.0,
            overview: None,
            poster: None,
            media_id: 42,
            episode_title: None,
        };
        apply_extras(&mut m, &x, &langs());
        // en-US has no overview: the next language's is used.
        assert_eq!(m.overview.as_deref(), Some("FR"));
        assert_eq!(m.poster.as_deref(), Some("/api/v1/media/42/poster"));
        assert_eq!(m.tmdb, Some((MediaKind::Series, 1399)));
        assert_eq!(m.episode_title.as_deref(), Some("Winter Is Coming"));
    }

    #[tokio::test]
    async fn bucket_rate() {
        let b = Bucket::new(20);
        let t = Instant::now();
        for _ in 0..25 {
            b.take().await;
        }
        // 5 burst + 20 at 20/s ≈ 1 s.
        let e = t.elapsed();
        assert!(
            e >= Duration::from_millis(900) && e < Duration::from_millis(1600),
            "{e:?}"
        );
    }

    #[test]
    fn paths_and_retry() {
        let p = image_path(Path::new("/c"), "abcdef", "image/png");
        assert_eq!(p, PathBuf::from("/c/ab/abcdef.png"));
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(reqwest::header::RETRY_AFTER, "3".parse().unwrap());
        assert_eq!(retry_after(&h), Some(Duration::from_secs(3)));
        h.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&h), None);
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(9), Duration::from_secs(32));
    }
}
