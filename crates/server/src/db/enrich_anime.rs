//! Anime matching: the follower `enrich.anime`, the walk `enrich.anime.walk` and the two anime datasets.
//! Parsing, download and identification are [`crate::enrich_anime`]'s.
//!
//! **Which torrents.** Those that a listing or the dict calls anime, outside the paths of
//! [`EXCLUDED_PATHS`]. The follower looks at new torrents, `enrich_retry` brings those that changed
//! ([`super::torrents::requeue`]). When the matcher or a dataset changes, the walk goes over those that
//! the follower has passed, by the two partial indexes (READ-6). So a torrent without a match needs no further tries of its
//! own: only another dataset can find it, and that is a walk. Without a dataset nothing is looked at.
//! A torrent that changed and is no longer anime loses the link it got here: the walk does not visit
//! it, and the IMDb matcher does not remove it.
//!
//! **Whose link.** `manual` is never touched. This matcher replaces and removes the links that it wrote
//! itself (known by [`ANIME_VERSIONS`]). One of the IMDb matcher is replaced when it leads to a row of
//! kind `anime`, because a season has its own row here, or when this one is more confident. Only what
//! differs is written (ANI-1): each write indexes the torrent again.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use magnetar_core::enrich::method;
use magnetar_core::enrich_anime::{
    self as anime, AnimeIndex, AnimeMatch, AnimeType, AodEntry, FribbEntry, FribbTmdb,
    MATCHER_VERSION,
};
use magnetar_core::error::{Error, Result};
use magnetar_core::model::Category;
use serde::Serialize;
use sqlx::types::Json;
use sqlx::{FromRow, PgConnection, PgPool, Postgres, QueryBuilder};
use tokio::sync::watch;

use super::enrich::{
    self, ANIME_VERSIONS, Item, REFRESH_RETRY, ask, lock_torrents, next_work, one_torrent, put_off,
    settle,
};
use super::files;
use super::jobs::{Batch, Ended, Jobs, Plan, Walk, passed};
use super::pools::repeat_on_deadlock;
use super::types::Imdb;
use crate::config::Config;
use crate::daemons::stop_requested;
use crate::db::cpu;
use crate::db::errors::db;
use crate::db::errors::error_class;
use crate::enrich_anime::{
    BATCH, DatasetReport, DatasetRow, EXCLUDED_PATHS, Fetched, LOOP_EVERY, MIN_AOD_ENTRIES,
    MIN_CONFIDENCE, MIN_FRIBB_ENTRIES, REFRESH_SECS, RefreshReport, STARTUP_DELAY, aod_source,
    decode_aod, fetch, fribb_enabled, fribb_source, genres, identify, opt_i32, opt_u32, pair,
    release_tag, sha256_hex,
};
use crate::media_lock;

/// Name in `jobs`.
pub const FOLLOWER: &str = "enrich.anime";
/// Name in `jobs`.
pub const WALK: &str = "enrich.anime.walk";
/// `enrich_retry.matcher`.
pub(super) const MATCHER: i16 = 2;

// ---------------------------------------------------------------------------------------------
// Datasets
// ---------------------------------------------------------------------------------------------

async fn dataset_rows(pool: &PgPool) -> sqlx::Result<Vec<DatasetRow>> {
    sqlx::query_as(
        "SELECT name, source, version, etag, last_modified, sha256, rows,
                extract(epoch FROM imported_at)::bigint AS imported_at,
                extract(epoch FROM checked_at)::bigint AS checked_at
         FROM anime_datasets
         WHERE CASE name WHEN 'aod' THEN EXISTS (SELECT 1 FROM anime_entries)
                         ELSE EXISTS (SELECT 1 FROM anime_mappings) END
         ORDER BY name",
    )
    .fetch_all(pool)
    .await
}

/// Check both datasets when their last check is a week old (`force`: now) and import what changed. One
/// whose table is empty counts as never imported. Each is independent: a failed one keeps its last
/// import and does not stop the other.
pub async fn refresh(pool: &PgPool, cfg: &Config, force: bool) -> Result<RefreshReport> {
    let now = magnetar_core::now();
    let prev = dataset_rows(pool).await.map_err(db)?;
    let client = magnetar_core::http::client(Duration::from_secs(300))?;
    let mut report = RefreshReport::default();
    let mut sources = vec![("aod", aod_source(cfg))];
    if fribb_enabled(cfg) {
        sources.push(("fribb", fribb_source(cfg)));
    }
    for (name, src) in sources {
        let p = prev.iter().find(|r| r.name == name);
        let mut r = DatasetReport {
            name: name.into(),
            outcome: "fresh".into(),
            version: p.and_then(|p| p.version.clone()),
            rows: p.map_or(0, |p| p.rows as usize),
            error: None,
        };
        if force || p.is_none_or(|p| p.source != src || now - p.checked_at >= REFRESH_SECS) {
            match refresh_one(pool, &client, name, &src, p).await {
                Ok(Some((version, rows))) => {
                    tracing::info!(
                        "anime: imported {name} {} ({rows} rows) from {src}",
                        version.as_deref().unwrap_or("-")
                    );
                    report.changed = true;
                    r.outcome = "imported".into();
                    r.version = version;
                    r.rows = rows;
                }
                Ok(None) => r.outcome = "unchanged".into(),
                Err(e) => {
                    tracing::warn!("anime: {name} from {src}: {e}");
                    r.outcome = "failed".into();
                    r.error = Some(e.to_string());
                }
            }
        }
        report.datasets.push(r);
    }
    Ok(report)
}

/// The rows of a dataset file.
enum Parsed {
    Aod(Vec<AodEntry>),
    Fribb(Vec<FribbEntry>),
}

/// Version and rows of a new import; None: the file has not changed.
async fn refresh_one(
    pool: &PgPool,
    client: &reqwest::Client,
    name: &str,
    src: &str,
    prev: Option<&DatasetRow>,
) -> Result<Option<(Option<String>, usize)>> {
    let Fetched::Body {
        bytes,
        etag,
        last_modified,
        final_url,
    } = fetch(client, src, prev).await?
    else {
        touch(pool, name, src, None, None).await.map_err(db)?;
        return Ok(None);
    };
    let sha = sha256_hex(&bytes);
    if prev.is_some_and(|p| p.sha256 == sha) {
        touch(pool, name, src, etag.as_deref(), last_modified.as_deref())
            .await
            .map_err(db)?;
        return Ok(None);
    }
    let aod = name == "aod";
    let (version, parsed) = tokio::task::spawn_blocking(move || {
        if aod {
            parse_aod(&bytes, &final_url)
        } else {
            parse_fribb(&bytes).map(|p| (None, p))
        }
    })
    .await
    .map_err(|e| Error::Other(e.to_string()))??;
    let version = version.or_else(|| (!aod).then(|| sha[..12].to_string()));
    let rows = match &parsed {
        Parsed::Aod(e) => e.len(),
        Parsed::Fribb(e) => e.len(),
    };
    repeat_on_deadlock(|| async {
        let mut tx = pool.begin().await?;
        // One import at a time (`serve` and a command).
        sqlx::query("LOCK TABLE anime_datasets IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        match &parsed {
            Parsed::Aod(e) => write_aod(&mut tx, e).await?,
            Parsed::Fribb(e) => write_fribb(&mut tx, e).await?,
        }
        sqlx::query(
            "INSERT INTO anime_datasets (name, source, version, etag, last_modified, sha256, rows,
                                         imported_at, checked_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, now(), now())
             ON CONFLICT (name) DO UPDATE SET source = EXCLUDED.source,
                 version = EXCLUDED.version, etag = EXCLUDED.etag,
                 last_modified = EXCLUDED.last_modified, sha256 = EXCLUDED.sha256,
                 rows = EXCLUDED.rows, imported_at = EXCLUDED.imported_at,
                 checked_at = EXCLUDED.checked_at",
        )
        .bind(name)
        .bind(src)
        .bind(&version)
        .bind(&etag)
        .bind(&last_modified)
        .bind(&sha)
        .bind(i32::try_from(rows).unwrap_or(i32::MAX))
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    })
    .await
    .map_err(db)?;
    Ok(Some((version, rows)))
}

/// The file was looked at and is the one we have. `src` can be another address of it.
async fn touch(
    pool: &PgPool,
    name: &str,
    src: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE anime_datasets SET checked_at = now(), source = $2, etag = coalesce($3, etag),
                last_modified = coalesce($4, last_modified)
         WHERE name = $1",
    )
    .bind(name)
    .bind(src)
    .bind(etag)
    .bind(last_modified)
    .execute(pool)
    .await?;
    Ok(())
}

fn parse_aod(bytes: &[u8], final_url: &str) -> Result<(Option<String>, Parsed)> {
    let (header, entries, bad) = decode_aod(bytes)?;
    let Some(header) = header else {
        return Err(Error::Invalid("aod: no metadata header line".into()));
    };
    if entries.len() < MIN_AOD_ENTRIES || bad > entries.len() / 100 {
        return Err(Error::Invalid(format!(
            "aod: {} entries, {bad} unreadable lines: refusing to replace the import",
            entries.len()
        )));
    }
    let version = release_tag(final_url)
        .map(|t| format!("{t} ({})", header.last_update.as_deref().unwrap_or("?")))
        .or(header.last_update);
    Ok((version, Parsed::Aod(entries)))
}

fn parse_fribb(bytes: &[u8]) -> Result<Parsed> {
    let entries = anime::parse_fribb(&String::from_utf8_lossy(bytes))?;
    if entries.len() < MIN_FRIBB_ENTRIES {
        return Err(Error::Invalid(format!(
            "fribb: {} entries: refusing to replace the import",
            entries.len()
        )));
    }
    Ok(Parsed::Fribb(entries))
}

async fn write_aod(conn: &mut PgConnection, entries: &[AodEntry]) -> sqlx::Result<()> {
    let clean = |s: &str| s.replace('\0', "");
    sqlx::query("DELETE FROM anime_entries")
        .execute(&mut *conn)
        .await?;
    for (n, chunk) in entries.chunks(1000).enumerate() {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "INSERT INTO anime_entries (id, mal, anilist, anidb, kitsu, title, synonyms, kind,
                 episodes, season, year, status, score, duration_secs, tags, picture) ",
        );
        qb.push_values(chunk.iter().enumerate(), |mut b, (i, e)| {
            b.push_bind((n * 1000 + i) as i32)
                .push_bind(opt_i32(e.mal))
                .push_bind(opt_i32(e.anilist))
                .push_bind(opt_i32(e.anidb))
                .push_bind(opt_i32(e.kitsu))
                .push_bind(clean(&e.title))
                .push_bind(e.synonyms.iter().map(|s| clean(s)).collect::<Vec<_>>())
                .push_bind(e.kind.as_str())
                .push_bind(opt_i32(e.episodes))
                .push_bind(e.season.as_deref())
                .push_bind(e.year)
                .push_bind(e.status.as_deref())
                .push_bind(e.score)
                .push_bind(opt_i32(e.duration_secs))
                .push_bind(&e.tags)
                .push_bind(e.picture.as_deref());
        });
        qb.build().execute(&mut *conn).await?;
    }
    Ok(())
}

async fn write_fribb(conn: &mut PgConnection, entries: &[FribbEntry]) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM anime_mappings")
        .execute(&mut *conn)
        .await?;
    for (n, chunk) in entries.chunks(2000).enumerate() {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "INSERT INTO anime_mappings (id, kind, mal, anilist, anidb, imdb, tmdb_tv, tmdb_movie,
                 tvdb, season_tvdb, season_tmdb, offset_tvdb, offset_tmdb) ",
        );
        qb.push_values(chunk.iter().enumerate(), |mut b, (i, f)| {
            let imdb: Vec<Imdb> = f.imdb.iter().filter_map(|t| Imdb::parse(t)).collect();
            let movies: Vec<i32> = f
                .tmdb
                .iter()
                .flat_map(|t| t.movie.iter())
                .filter_map(|&m| i32::try_from(m).ok())
                .collect();
            b.push_bind((n * 2000 + i) as i32)
                .push_bind(f.kind.as_deref())
                .push_bind(opt_i32(f.mal))
                .push_bind(opt_i32(f.anilist))
                .push_bind(opt_i32(f.anidb))
                .push_bind(imdb)
                .push_bind(opt_i32(f.tmdb_tv()))
                .push_bind(movies)
                .push_bind(opt_i32(f.tvdb))
                .push_bind(f.season.and_then(|s| s.tvdb))
                .push_bind(f.season.and_then(|s| s.tmdb))
                .push_bind(f.episode_offset.and_then(|s| s.tvdb))
                .push_bind(f.episode_offset.and_then(|s| s.tmdb));
        });
        qb.build().execute(&mut *conn).await?;
    }
    Ok(())
}

#[derive(FromRow)]
struct EntryRow {
    mal: Option<i32>,
    anilist: Option<i32>,
    anidb: Option<i32>,
    kitsu: Option<i32>,
    title: String,
    synonyms: Vec<String>,
    kind: String,
    episodes: Option<i32>,
    season: Option<String>,
    year: Option<i32>,
    status: Option<String>,
    score: Option<f32>,
    duration_secs: Option<i32>,
    tags: Vec<String>,
    picture: Option<String>,
}

#[derive(FromRow)]
struct MappingRow {
    kind: Option<String>,
    mal: Option<i32>,
    anilist: Option<i32>,
    anidb: Option<i32>,
    imdb: Vec<Imdb>,
    tmdb_tv: Option<i32>,
    tmdb_movie: Vec<i32>,
    tvdb: Option<i32>,
    season_tvdb: Option<i32>,
    season_tmdb: Option<i32>,
    offset_tvdb: Option<i32>,
    offset_tmdb: Option<i32>,
}

/// The datasets in the tables, as `jobs.detail->>'input'` names them. None until both are there
/// (without `with_fribb`: anime-offline-database alone).
pub async fn dataset_version(pool: &PgPool, with_fribb: bool) -> sqlx::Result<Option<String>> {
    let rows = dataset_rows(pool).await?;
    let sha = |name: &str| {
        let r = rows.iter().find(|r| r.name == name)?;
        Some(r.sha256.chars().take(12).collect::<String>())
    };
    let fribb = if with_fribb {
        sha("fribb")
    } else {
        Some("none".into())
    };
    Ok(sha("aod")
        .zip(fribb)
        .map(|(a, f)| format!("aod:{a}+fribb:{f}")))
}

/// The datasets in memory, ready to match (about 0.6 s of CPU).
pub struct Index {
    pub entries: AnimeIndex,
    pub version: String,
}

/// None until the datasets are imported.
pub async fn load_index(pool: &PgPool, with_fribb: bool) -> Result<Option<Index>> {
    let Some(version) = dataset_version(pool, with_fribb).await.map_err(db)? else {
        return Ok(None);
    };
    let entries: Vec<EntryRow> = sqlx::query_as(
        "SELECT mal, anilist, anidb, kitsu, title, synonyms, kind, episodes, season, year, status,
                score, duration_secs, tags, picture
         FROM anime_entries ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .map_err(db)?;
    let mappings: Vec<MappingRow> = if with_fribb {
        sqlx::query_as(
            "SELECT kind, mal, anilist, anidb, imdb, tmdb_tv, tmdb_movie, tvdb, season_tvdb,
                    season_tmdb, offset_tvdb, offset_tmdb
             FROM anime_mappings ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .map_err(db)?
    } else {
        Vec::new()
    };
    // Another process imported between the statements: the next turn loads what it left.
    if dataset_version(pool, with_fribb)
        .await
        .map_err(db)?
        .as_ref()
        != Some(&version)
    {
        return Ok(None);
    }
    let entries = tokio::task::spawn_blocking(move || {
        let aod = entries
            .into_iter()
            .map(|r| AodEntry {
                mal: opt_u32(r.mal),
                anilist: opt_u32(r.anilist),
                anidb: opt_u32(r.anidb),
                kitsu: opt_u32(r.kitsu),
                title: r.title,
                synonyms: r.synonyms,
                kind: AnimeType::parse(&r.kind),
                episodes: opt_u32(r.episodes),
                season: r.season,
                year: r.year,
                status: r.status,
                score: r.score,
                duration_secs: opt_u32(r.duration_secs),
                tags: r.tags,
                picture: r.picture,
            })
            .collect();
        let fribb = mappings
            .into_iter()
            .map(|r| FribbEntry {
                kind: r.kind,
                mal: opt_u32(r.mal),
                anilist: opt_u32(r.anilist),
                anidb: opt_u32(r.anidb),
                imdb: r.imdb.iter().map(Imdb::to_string).collect(),
                tmdb: (r.tmdb_tv.is_some() || !r.tmdb_movie.is_empty()).then(|| FribbTmdb {
                    tv: opt_u32(r.tmdb_tv),
                    movie: r
                        .tmdb_movie
                        .into_iter()
                        .filter_map(|m| u32::try_from(m).ok())
                        .collect(),
                }),
                tvdb: opt_u32(r.tvdb),
                season: pair(r.season_tvdb, r.season_tmdb),
                episode_offset: pair(r.offset_tvdb, r.offset_tmdb),
            })
            .collect();
        AnimeIndex::new(aod, fribb)
    })
    .await
    .map_err(|e| Error::Other(e.to_string()))?;
    Ok(Some(Index { entries, version }))
}

// ---------------------------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MatchReport {
    /// Torrents looked at: anime, or linked by this matcher when they were.
    pub scanned: u64,
    /// Whose link is what this matcher found: written now, or there already.
    pub matched: u64,
    /// `matched` by the way it was found.
    pub by_method: HashMap<String, u64>,
    pub low_confidence: u64,
    pub unmatched: u64,
    /// Links left alone: manual, or another matcher's and at least as confident.
    pub kept: u64,
    /// Links written, and links removed.
    pub written: u64,
    pub removed: u64,
    /// Rows of `media` made or changed.
    pub media_rows: u64,
    /// Torrents the database refused to process; they are tried again later.
    pub put_off: u64,
    pub ms: u64,
}

impl MatchReport {
    fn add(&mut self, o: &MatchReport) {
        self.scanned += o.scanned;
        self.matched += o.matched;
        self.low_confidence += o.low_confidence;
        self.unmatched += o.unmatched;
        self.kept += o.kept;
        self.written += o.written;
        self.removed += o.removed;
        self.media_rows += o.media_rows;
        self.put_off += o.put_off;
        self.ms += o.ms;
        for (k, v) in &o.by_method {
            *self.by_method.entry(k.clone()).or_default() += v;
        }
    }
}

/// One name of a torrent (`torrent_rows`).
#[derive(FromRow)]
struct NameRow {
    torrent_id: i64,
    title: String,
    description: String,
    category: String,
    /// Not under one of [`EXCLUDED_PATHS`].
    video: bool,
    external_ids: Json<Vec<(String, String)>>,
    paths: Option<String>,
    sizes: Option<Vec<Option<i64>>>,
}

/// A torrent and what it was found to be.
struct Look {
    id: i64,
    found: Option<AnimeMatch>,
}

/// Those of `ids` that some source calls anime, and those with a link from when one did: it has to
/// go, and no one else removes it.
async fn to_look_at(pool: &PgPool, ids: &[i64]) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM torrents WHERE id = ANY($1) AND category = 'anime'
         UNION
         SELECT torrent_id FROM listings WHERE torrent_id = ANY($1) AND category = 'anime'
         UNION
         SELECT torrent_id FROM torrent_media
         WHERE torrent_id = ANY($1) AND matcher_version >= $2 AND method <> 'manual'
         ORDER BY 1",
    )
    .bind(ids)
    .bind(ANIME_VERSIONS)
    .fetch_all(pool)
    .await
}

/// Identify torrents by their best anime name: the first in the order in which names are shown. One
/// without such a name is found to be nothing.
async fn identify_all(pool: &PgPool, ix: &Index, ids: &[i64]) -> sqlx::Result<Vec<Look>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<NameRow> = sqlx::query_as(
        "SELECT torrent_id, title, description, category, NOT category_path && $2 AS video,
                external_ids, paths, sizes
         FROM torrent_rows WHERE torrent_id = ANY($1)
         ORDER BY torrent_id, trust DESC, created_unix, listing_id",
    )
    .bind(ids)
    .bind(EXCLUDED_PATHS)
    .fetch_all(pool)
    .await?;
    let anime = Category::Anime.as_str();
    Ok(cpu(|| {
        rows.chunk_by(|a, b| a.torrent_id == b.torrent_id)
            .map(|names| Look {
                id: names[0].torrent_id,
                found: names
                    .iter()
                    .find(|n| n.category == anime && n.video)
                    .and_then(|n| {
                        let files = files::decode(
                            n.paths.as_deref().unwrap_or(""),
                            n.sizes.as_deref().unwrap_or(&[]),
                        );
                        identify(
                            &ix.entries,
                            &n.title,
                            &n.description,
                            &files,
                            &n.external_ids.0,
                        )
                    }),
            })
            .collect()
    }))
}

/// A row of `media` as this matcher sees it.
#[derive(Clone, Debug, PartialEq, FromRow, Serialize)]
struct MediaRow {
    id: i64,
    kind: String,
    mal: Option<i32>,
    anilist: Option<i32>,
    anidb: Option<i32>,
    imdb: Option<i32>,
    tmdb_movie: Option<i32>,
    tmdb_tv: Option<i32>,
    tvdb: Option<i32>,
    title: String,
    year: Option<i32>,
    genres: Vec<String>,
    rating: Option<f32>,
    runtime_min: Option<i32>,
}

impl MediaRow {
    /// What the datasets say about an entry, with the shared ids it owns. No id yet.
    fn of(ix: &AnimeIndex, entry: usize) -> Self {
        let e = &ix.entries[entry];
        let c = ix.cross_ids(entry).owned();
        Self {
            id: 0,
            kind: "anime".into(),
            mal: opt_i32(e.mal),
            anilist: opt_i32(e.anilist),
            anidb: opt_i32(e.anidb),
            imdb: c.imdb.as_deref().and_then(Imdb::parse).map(Imdb::get),
            tmdb_movie: opt_i32(c.tmdb_movie),
            tmdb_tv: opt_i32(c.tmdb_tv),
            tvdb: opt_i32(c.tvdb),
            title: e.title.replace('\0', ""),
            year: e.year,
            genres: genres(&e.tags),
            rating: e.score,
            runtime_min: e
                .duration_secs
                .filter(|&d| d >= 30)
                .map(|d| ((d + 30) / 60) as i32),
        }
    }
}

fn same(a: Option<i32>, b: Option<i32>) -> bool {
    a.is_some() && a == b
}

/// Rows of `media` for these entries, made or brought up to date: entry to `media.id`, and the number
/// of rows written. Ids are only added, never moved: one that another row holds stays there. A row made
/// for the same work by the other matcher (same IMDb, TMDB or TVDB id, no anime id yet) is adopted; if
/// it is not of kind `anime` it keeps its title and kind. Under the media lock.
async fn media_for_entries(
    conn: &mut PgConnection,
    ix: &AnimeIndex,
    entries: &[usize],
) -> sqlx::Result<(HashMap<usize, i64>, u64)> {
    let wanted: Vec<MediaRow> = entries.iter().map(|e| MediaRow::of(ix, *e)).collect();
    let col = |f: fn(&MediaRow) -> Option<i32>| wanted.iter().filter_map(f).collect::<Vec<i32>>();
    let mut rows: Vec<MediaRow> = sqlx::query_as(
        "SELECT id, kind, mal, anilist, anidb, imdb, tmdb_movie, tmdb_tv, tvdb, title, year, genres,
                rating, runtime_min
         FROM media
         WHERE mal = ANY($1) OR anilist = ANY($2) OR anidb = ANY($3) OR imdb = ANY($4)
            OR tmdb_movie = ANY($5) OR tmdb_tv = ANY($6) OR tvdb = ANY($7)
         ORDER BY id",
    )
    .bind(col(|r| r.mal))
    .bind(col(|r| r.anilist))
    .bind(col(|r| r.anidb))
    .bind(col(|r| r.imdb))
    .bind(col(|r| r.tmdb_movie))
    .bind(col(|r| r.tmdb_tv))
    .bind(col(|r| r.tvdb))
    .fetch_all(&mut *conn)
    .await?;
    let before = rows.clone();
    // The place in `rows` of each entry. What one entry takes is taken for the next.
    let mut place: Vec<usize> = Vec::with_capacity(wanted.len());
    for mut w in wanted {
        let own = rows
            .iter()
            .position(|r| same(r.mal, w.mal))
            .or_else(|| rows.iter().position(|r| same(r.anilist, w.anilist)))
            .or_else(|| rows.iter().position(|r| same(r.anidb, w.anidb)))
            .or_else(|| {
                rows.iter().position(|r| {
                    (r.mal, r.anilist, r.anidb) == (None, None, None)
                        && (same(r.imdb, w.imdb)
                            || same(r.tmdb_movie, w.tmdb_movie)
                            || same(r.tmdb_tv, w.tmdb_tv)
                            || same(r.tvdb, w.tvdb))
                })
            });
        let free = |f: fn(&MediaRow) -> Option<i32>| {
            f(&w).filter(|v| {
                !rows
                    .iter()
                    .enumerate()
                    .any(|(i, r)| Some(i) != own && f(r) == Some(*v))
            })
        };
        let ids = (
            free(|r| r.mal),
            free(|r| r.anilist),
            free(|r| r.anidb),
            free(|r| r.imdb),
            free(|r| r.tmdb_movie),
            free(|r| r.tmdb_tv),
            free(|r| r.tvdb),
        );
        let i = own.unwrap_or(rows.len());
        if own.is_none() {
            (w.mal, w.anilist, w.anidb, w.imdb) = (None, None, None, None);
            (w.tmdb_movie, w.tmdb_tv, w.tvdb) = (None, None, None);
            rows.push(w.clone());
        }
        let r = &mut rows[i];
        r.mal = r.mal.or(ids.0);
        r.anilist = r.anilist.or(ids.1);
        r.anidb = r.anidb.or(ids.2);
        r.imdb = r.imdb.or(ids.3);
        r.tmdb_movie = r.tmdb_movie.or(ids.4);
        r.tmdb_tv = r.tmdb_tv.or(ids.5);
        r.tvdb = r.tvdb.or(ids.6);
        if r.kind == "anime" {
            r.title = w.title;
            r.year = w.year;
            r.genres = w.genres;
            r.rating = w.rating;
            r.runtime_min = w.runtime_min;
        } else {
            r.year = r.year.or(w.year);
            r.runtime_min = r.runtime_min.or(w.runtime_min);
        }
        place.push(i);
    }

    let made = &mut rows[before.len()..];
    if !made.is_empty() {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT nextval(pg_get_serial_sequence('media', 'id')) FROM generate_series(1, $1)",
        )
        .bind(made.len() as i64)
        .fetch_all(&mut *conn)
        .await?;
        for (r, id) in made.iter_mut().zip(ids) {
            r.id = id;
        }
        sqlx::query(
            "INSERT INTO media (id, kind, mal, anilist, anidb, imdb, tmdb_movie, tmdb_tv, tvdb,
                                title, year, genres, rating, runtime_min)
             OVERRIDING SYSTEM VALUE
             SELECT id, kind, mal, anilist, anidb, imdb, tmdb_movie, tmdb_tv, tvdb, title, year,
                    genres, rating, runtime_min
             FROM jsonb_populate_recordset(NULL::media, $1) ORDER BY id",
        )
        .bind(Json(&*made))
        .execute(&mut *conn)
        .await?;
    }
    let changed: Vec<&MediaRow> = rows
        .iter()
        .zip(&before)
        .filter(|(now, was)| now != was)
        .map(|(now, _)| now)
        .collect();
    if !changed.is_empty() {
        sqlx::query(
            "UPDATE media m SET mal = r.mal, anilist = r.anilist, anidb = r.anidb, imdb = r.imdb,
                    tmdb_movie = r.tmdb_movie, tmdb_tv = r.tmdb_tv, tvdb = r.tvdb, title = r.title,
                    year = r.year, genres = r.genres, rating = r.rating,
                    runtime_min = r.runtime_min, updated_at = now()
             FROM jsonb_populate_recordset(NULL::media, $1) r WHERE m.id = r.id",
        )
        .bind(Json(&changed))
        .execute(&mut *conn)
        .await?;
    }
    let written = (rows.len() - before.len() + changed.len()) as u64;
    let out = entries
        .iter()
        .zip(place)
        .map(|(e, i)| (*e, rows[i].id))
        .collect();
    Ok((out, written))
}

/// The link a torrent has.
#[derive(FromRow)]
struct LinkRow {
    torrent_id: i64,
    media_id: i64,
    season: Option<i32>,
    episode: Option<i32>,
    confidence: f32,
    method: String,
    /// Written by this matcher.
    own: bool,
    /// To a row of kind `anime`.
    anime: bool,
}

/// Write the links of a batch where they differ, and its queue rows (`items`, `new`: from the
/// follower), in one transaction.
async fn write(
    pool: &PgPool,
    ix: &Index,
    looks: &[Look],
    items: &[Item],
    new: Option<&Batch>,
) -> sqlx::Result<MatchReport> {
    let mut rep = MatchReport {
        scanned: looks.len() as u64,
        ..Default::default()
    };
    let mut tx = pool.begin().await?;
    if !looks.is_empty() {
        media_lock::lock(&mut tx).await?;
    }
    if !looks.is_empty() {
        write_links(&mut tx, ix, looks, &mut rep).await?;
    }
    if items.iter().any(|i| i.retry.is_some()) {
        settle(&mut tx, MATCHER, items, &HashSet::new()).await?;
    }
    if let Some(b) = new {
        passed(&mut tx, FOLLOWER, b).await?;
    }
    tx.commit().await?;
    Ok(rep)
}

async fn write_links(
    conn: &mut PgConnection,
    ix: &Index,
    looks: &[Look],
    rep: &mut MatchReport,
) -> sqlx::Result<()> {
    let links: HashMap<i64, LinkRow> = sqlx::query_as::<_, LinkRow>(
        "SELECT tm.torrent_id, tm.media_id, tm.season, tm.episode, tm.confidence, tm.method,
                tm.matcher_version >= $2 AS own, m.kind = 'anime' AS anime
         FROM torrent_media tm JOIN media m ON m.id = tm.media_id
         WHERE tm.torrent_id = ANY($1)",
    )
    .bind(looks.iter().map(|l| l.id).collect::<Vec<_>>())
    .bind(ANIME_VERSIONS)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|l| (l.torrent_id, l))
    .collect();

    let mut gone: Vec<i64> = Vec::new();
    let mut found: Vec<(i64, &AnimeMatch)> = Vec::new();
    for l in looks {
        let m = l.found.as_ref().filter(|m| m.confidence >= MIN_CONFIDENCE);
        if m.is_none() {
            rep.unmatched += 1;
            rep.low_confidence += u64::from(l.found.is_some());
        }
        let link = links.get(&l.id);
        match (m, link) {
            (_, Some(o)) if o.method == method::MANUAL => rep.kept += 1,
            (Some(m), Some(o)) if !(o.own || o.anime || m.confidence > o.confidence) => {
                rep.kept += 1;
            }
            (Some(m), _) => found.push((l.id, m)),
            (None, Some(o)) if o.own => gone.push(l.id),
            (None, Some(_)) => rep.kept += 1,
            (None, None) => {}
        }
    }

    // A link needs its torrent, and so does a queue row: those deleted meanwhile get none.
    let ids: Vec<i64> = found
        .iter()
        .map(|f| f.0)
        .chain(gone.iter().copied())
        .collect();
    let alive = lock_torrents(conn, &ids).await?;
    found.retain(|(id, _)| alive.contains(id));
    gone.retain(|id| alive.contains(id));
    if !gone.is_empty() {
        rep.removed = sqlx::query("DELETE FROM torrent_media WHERE torrent_id = ANY($1)")
            .bind(&gone)
            .execute(&mut *conn)
            .await?
            .rows_affected();
        // What it stood in for.
        ask(conn, enrich::MATCHER, &gone).await?;
    }
    if found.is_empty() {
        return Ok(());
    }
    let mut entries: Vec<usize> = found.iter().map(|(_, m)| m.entry).collect();
    entries.sort_unstable();
    entries.dedup();
    let (media, media_rows) = media_for_entries(conn, &ix.entries, &entries).await?;
    rep.media_rows = media_rows;
    for (_, m) in &found {
        rep.matched += 1;
        *rep.by_method
            .entry(format!("{:?}", m.how).to_lowercase())
            .or_default() += 1;
    }
    let episode = |m: &AnimeMatch| m.episode.filter(|e| *e > 0);
    // Compared here and not in the statement, so that a pass that changes nothing writes nothing.
    found.retain(|(id, m)| {
        links.get(id).is_none_or(|o| {
            (o.media_id, o.season, o.episode, o.method.as_str())
                != (media[&m.entry], m.season, episode(m), m.how.method())
                || o.confidence != m.confidence
        })
    });
    if found.is_empty() {
        return Ok(());
    }
    rep.written = sqlx::query(
        "INSERT INTO torrent_media AS o (torrent_id, media_id, season, episode, method, confidence,
                                         matcher_version)
         SELECT id, media, s, e, m, c, $7
         FROM unnest($1::bigint[], $2::bigint[], $3::integer[], $4::integer[], $5::text[],
                     $6::real[]) AS u (id, media, s, e, m, c)
         ORDER BY id
         ON CONFLICT (torrent_id) DO UPDATE SET media_id = EXCLUDED.media_id,
             season = EXCLUDED.season, episode = EXCLUDED.episode, method = EXCLUDED.method,
             confidence = EXCLUDED.confidence, matcher_version = EXCLUDED.matcher_version,
             matched_at = EXCLUDED.matched_at
         WHERE o.method <> 'manual'",
    )
    .bind(found.iter().map(|(id, _)| *id).collect::<Vec<_>>())
    .bind(
        found
            .iter()
            .map(|(_, m)| media[&m.entry])
            .collect::<Vec<_>>(),
    )
    .bind(found.iter().map(|(_, m)| m.season).collect::<Vec<_>>())
    .bind(found.iter().map(|(_, m)| episode(m)).collect::<Vec<_>>())
    .bind(
        found
            .iter()
            .map(|(_, m)| m.how.method())
            .collect::<Vec<_>>(),
    )
    .bind(found.iter().map(|(_, m)| m.confidence).collect::<Vec<_>>())
    .bind(ANIME_VERSIONS + i16::try_from(MATCHER_VERSION).expect("a small number"))
    .execute(conn)
    .await?
    .rows_affected();
    Ok(())
}

/// Read the names of `ids`, identify them and write what was found. `items`, `new`: as in [`write`].
async fn look_once(
    pool: &PgPool,
    ix: &Index,
    ids: &[i64],
    items: &[Item],
    new: Option<&Batch>,
) -> sqlx::Result<MatchReport> {
    let looks = identify_all(pool, ix, ids).await?;
    repeat_on_deadlock(|| write(pool, ix, &looks, items, new)).await
}

/// [`look_once`]; a torrent that cannot be read or that the database refuses is put off, and the others
/// go on (D110).
async fn look(
    pool: &PgPool,
    ix: &Index,
    ids: &[i64],
    items: &[Item],
    new: Option<&Batch>,
) -> sqlx::Result<MatchReport> {
    let started = Instant::now();
    let mut rep = match look_once(pool, ix, ids, items, new).await {
        Err(e) if one_torrent(&e) => {
            tracing::warn!("anime: a batch failed, {}; one by one", error_class(&e));
            let queued: HashMap<i64, Item> = items.iter().map(|i| (i.id, *i)).collect();
            let mut rep = MatchReport::default();
            for id in ids {
                let item = queued.get(id).copied().unwrap_or(Item {
                    id: *id,
                    retry: None,
                });
                match look_once(pool, ix, &[*id], &[item], None).await {
                    Ok(r) => rep.add(&r),
                    Err(e) if one_torrent(&e) => {
                        put_off(pool, MATCHER, item, &e).await?;
                        rep.scanned += 1;
                        rep.put_off += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
            // The other torrents of the batch, and the place of the follower.
            let looked: HashSet<i64> = ids.iter().copied().collect();
            let rest: Vec<Item> = items
                .iter()
                .filter(|i| !looked.contains(&i.id))
                .copied()
                .collect();
            if !items.is_empty() {
                repeat_on_deadlock(|| write(pool, ix, &[], &rest, new)).await?;
            }
            rep
        }
        r => r?,
    };
    rep.ms = started.elapsed().as_millis() as u64;
    Ok(rep)
}

/// The next batch of the follower and of `enrich_retry`. None: nothing is due.
pub async fn match_batch(
    pool: &PgPool,
    ix: &Index,
    limit: i64,
) -> sqlx::Result<Option<MatchReport>> {
    let work = next_work(&mut *pool.acquire().await?, FOLLOWER, MATCHER, limit).await?;
    if work.items.is_empty() {
        return Ok(None);
    }
    let ids: Vec<i64> = work.items.iter().map(|i| i.id).collect();
    let ids = to_look_at(pool, &ids).await?;
    look(pool, ix, &ids, &work.items, Some(&work.new))
        .await
        .map(Some)
}

/// Run batches until nothing is due.
pub async fn drain(pool: &PgPool, ix: &Index) -> sqlx::Result<MatchReport> {
    let mut total = MatchReport::default();
    while let Some(r) = match_batch(pool, ix, BATCH).await? {
        total.add(&r);
    }
    Ok(total)
}

/// Walk `enrich.anime.walk`: every anime torrent again, after a change of matcher or dataset.
pub struct Rematch {
    index: Arc<Index>,
    pub version: i32,
    pub batch: i64,
    /// Where it ends. None: the last torrent.
    pub end: Option<i64>,
    pub total: MatchReport,
}

impl Rematch {
    pub fn new(index: Arc<Index>) -> Self {
        Self {
            index,
            version: MATCHER_VERSION,
            batch: BATCH,
            end: None,
            total: MatchReport::default(),
        }
    }
}

/// The next anime torrents by id, from the two partial indexes.
pub const NEXT_ANIME: &str = "
    SELECT id FROM (
        (SELECT id FROM torrents WHERE category = 'anime' AND id > $1 ORDER BY id LIMIT $2)
        UNION
        (SELECT DISTINCT torrent_id FROM listings WHERE category = 'anime' AND torrent_id > $1
         ORDER BY torrent_id LIMIT $2)
    ) u ORDER BY id LIMIT $2";

impl Walk for Rematch {
    fn plan(&self) -> Plan {
        Plan {
            input: Some(self.index.version.clone()),
            end: self.end,
            ..Plan::new(WALK, self.version)
        }
    }

    async fn step(&mut self, pool: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
        let ids: Vec<i64> = sqlx::query_scalar(NEXT_ANIME)
            .bind(after)
            .bind(self.batch)
            .fetch_all(pool)
            .await?;
        if !ids.is_empty() {
            let r = look(pool, &self.index, &ids, &[], None).await?;
            self.total.add(&r);
        }
        Ok(ids.last().copied())
    }
}

// ---------------------------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------------------------

/// What [`turn`] keeps between two turns.
#[derive(Default)]
pub struct Anime {
    index: Option<Arc<Index>>,
    /// A dataset could not be fetched or imported: not again before this.
    failed_until: Option<Instant>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AnimeRunReport {
    /// None: not looked at, because the last try failed a short while ago.
    pub refresh: Option<RefreshReport>,
    pub index_entries: usize,
    pub dataset: Option<String>,
    /// The walk, when a dataset or the matcher changed, then new and changed torrents.
    pub matching: MatchReport,
}

/// One turn: the datasets when they are due (`force`: now), the walk when they
/// or the matcher changed, then what is due. An error leaves the rest for the next turn.
pub async fn turn(
    jobs: &Jobs,
    pool: &PgPool,
    cfg: &Config,
    state: &mut Anime,
    force: bool,
) -> Result<AnimeRunReport> {
    let mut out = AnimeRunReport::default();
    if force || state.failed_until.is_none_or(|t| Instant::now() >= t) {
        let r = refresh(pool, cfg, force).await?;
        state.failed_until = r
            .datasets
            .iter()
            .any(|d| d.outcome == "failed")
            .then(|| Instant::now() + REFRESH_RETRY);
        out.refresh = Some(r);
    }
    let with_fribb = fribb_enabled(cfg);
    let version = dataset_version(pool, with_fribb).await.map_err(db)?;
    if state.index.as_ref().map(|i| &i.version) != version.as_ref() {
        state.index = load_index(pool, with_fribb).await?.map(Arc::new);
        if let Some(i) = &state.index {
            tracing::info!(
                "anime: index of {} entries ({})",
                i.entries.len(),
                i.version
            );
        }
    }
    let Some(ix) = &state.index else {
        return Ok(out);
    };
    out.index_entries = ix.entries.len();
    out.dataset = Some(ix.version.clone());
    let mut walk = Rematch::new(ix.clone());
    // The follower looks at the others with this index anyway: on a new database, at all of them.
    let passed = super::jobs::state(pool, FOLLOWER).await.map_err(db)?;
    walk.end = Some(passed.map_or(0, |j| j.cursor));
    let ended = jobs.run(&mut walk).await.map_err(db)?;
    out.matching = walk.total;
    if ended != Ended::Stopped {
        out.matching.add(&drain(pool, ix).await.map_err(db)?);
    }
    Ok(out)
}

/// Daemon of `serve` when `MAGNETAR_ANIME_DB` is on (default). `pool`: the crawl pool; `jobs`: the
/// walks of this process.
pub async fn anime_loop(
    jobs: Jobs,
    pool: PgPool,
    cfg: Arc<Config>,
    mut shutdown: watch::Receiver<bool>,
) {
    if !cfg.anime_db {
        return;
    }
    let mut state = Anime::default();
    let mut pause = STARTUP_DELAY;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            _ = stop_requested(&mut shutdown) => return,
        }
        pause = LOOP_EVERY;
        tokio::select! {
            r = turn(&jobs, &pool, &cfg, &mut state, false) => match r {
                Ok(r) if r.matching.scanned > 0 => tracing::info!("anime: {:?}", r.matching),
                Ok(_) => {}
                Err(e) => tracing::warn!("anime: {e}"),
            },
            _ = stop_requested(&mut shutdown) => return,
        }
    }
}

/// `magnetar-server enrich-anime`: one [`turn`].
pub async fn run_once(pool: &PgPool, cfg: &Config, force: bool) -> Result<AnimeRunReport> {
    let jobs = Jobs::new(pool.clone(), watch::channel(false).1);
    turn(&jobs, pool, cfg, &mut Anime::default(), force).await
}
