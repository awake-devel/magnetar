//! Title matching: the follower `enrich.imdb`, `enrich_retry`, `media`, `torrent_media` and
//! `enrich_id_pairs`. What a torrent is, in this order:
//!
//! 1. **Strong ids** ([`magnetar_core::enrich::ids`]), whatever its category: `i` tags and each
//!    description's main link choose or create a row of `media` (method `itag` or `desc_link`). The
//!    other links of a description are only recorded beside its IMDb id (`enrich_id_pairs`), because a
//!    template puts the same link under many films; see [`link_ids`].
//! 2. **The title**, for `video` without a strong id: IMDb names, exact, then a word prefix, then
//!    pg_trgm (method `offline_title`). Anime is left to [`super::enrich_anime`].
//!
//! **Which torrents.** New ones by the follower, the others through `enrich_retry` (rule 17):
//! whoever changes a name, an id or a category calls [`super::torrents::requeue`]. A title that is not
//! found is looked for again after 7, 14, 28, 56 and 112 days, then no more: a new dataset does not
//! bring the unmatched titles back (OPS-7). A new matcher version sends the follower back to the
//! first torrent.
//!
//! **No dataset.** With IMDb on, nothing is looked at while the IMDb tables are empty: the torrents
//! stay where they are and links stay as they are (OPS-6). [`enrich_loop`] imports first.
//!
//! **Whose link.** `manual` is never touched. This matcher replaces and removes the links that it wrote
//! itself, and replaces another one by one at least as confident. Links of the anime matcher (known by
//! [`ANIME_VERSIONS`]) are never removed here, and not replaced by a link to a row of kind `anime`:
//! there the anime matcher decides, so that the two never undo each other. When one of them removes
//! its link from an anime torrent, it asks the other one to look. Rows of kind `anime` are never
//! written here.
//!
//! **One writer.** Everything that writes `media` or `torrent_media` holds the media lock (D46). Locks
//! come in this order: media lock, `torrents`, `enrich_retry`, each by id.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use magnetar_core::enrich::ids::{self, IdKind, StrongIds};
use magnetar_core::enrich::imdb_match::{
    MATCHER_VERSION, TitleType, fuzzy_confidence, name_keys, normalize, prefix_confidence,
    query_keys,
};
use magnetar_core::enrich::parse::ParsedName;
use magnetar_core::enrich::{MIN_DISPLAY_CONFIDENCE, method};
use magnetar_core::model::{Category, MediaInfo, MediaKind, TorrentFile};
use serde::Serialize;
use sqlx::types::Json;
use sqlx::types::chrono::{DateTime, Utc};
use sqlx::{FromRow, PgConnection, PgPool};
use tokio::sync::watch;

use super::enrich_imdb::{self, imported_at, resolve_title};
use super::files;
use super::jobs::{self, Batch, Jobs, follow, passed};
use super::pools::repeat_on_deadlock;
use super::types::{Imdb, Ts};
use crate::config::Config;
use crate::daemons::stop_requested;
use crate::db::cpu;
use crate::db::errors::{error_class, row_level};
use crate::enrich::imdb::{ImdbConfig, ImportReport};
use crate::enrich::{EnrichConfig, TitleMatch, best_title, fallback_kind, parsed_names};
use crate::media_lock;

/// Name in `jobs`.
pub const FOLLOWER: &str = "enrich.imdb";
/// `enrich_retry.matcher`.
pub(super) const MATCHER: i16 = 1;
/// Torrents per batch: one read of their names, one transaction.
pub const BATCH: i64 = 200;
/// Pause when there is nothing to do.
pub const IDLE: Duration = Duration::from_secs(60);
/// Pause after a refresh of the datasets that failed.
pub const REFRESH_RETRY: Duration = Duration::from_secs(3600);
/// pg_trgm similarity from which a name is a candidate.
const FUZZY_MIN_SIMILARITY: f32 = 0.6;
/// Names per pg_trgm statement: each is a scan of its own, and a transaction of the crawl pool ends
/// after 60 s.
const FUZZY_CHUNK: usize = 20;
/// Looks that find nothing before a torrent leaves `enrich_retry`.
pub const ATTEMPTS: i16 = 6;

// ---------------------------------------------------------------------------------------------
// The queue, for both matchers
// ---------------------------------------------------------------------------------------------

/// A torrent to look at.
#[derive(Clone, Copy, Debug)]
pub(super) struct Item {
    pub id: i64,
    /// Its row of `enrich_retry` when the names were about to be read: `due_at` and `attempts`.
    pub retry: Option<(DateTime<Utc>, i16)>,
}

/// The next batch of a matcher.
#[derive(Debug)]
pub(super) struct Work {
    /// The part from the follower: goes to [`passed`].
    pub new: Batch,
    /// Everything to look at, `new` included, in order of id.
    pub items: Vec<Item>,
}

/// The next torrents, at most `limit`: those due again get what the follower leaves, but at least a
/// quarter of the batch, so that neither starves the other. Read this before the names: a torrent
/// that is queued again later than this keeps its row ([`settle`]).
pub(super) async fn next_work(
    conn: &mut PgConnection,
    follower: &str,
    matcher: i16,
    limit: i64,
) -> sqlx::Result<Work> {
    let mut new = follow(conn, follower, limit).await?;
    let mut again: Vec<(i64, DateTime<Utc>, i16)> = sqlx::query_as(
        "SELECT torrent_id, due_at, attempts FROM enrich_retry
         WHERE matcher = $1 AND due_at <= now() ORDER BY due_at LIMIT $2",
    )
    .bind(matcher)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    let limit = usize::try_from(limit).unwrap_or(0);
    again.truncate((limit / 4).max(limit.saturating_sub(new.ids.len())));
    new.ids.truncate(limit.saturating_sub(again.len()));
    // New, and queued already: by a change, or before the follower went back to the start. The
    // follower's look is a first one.
    let queued: Vec<(i64, DateTime<Utc>, i16)> = sqlx::query_as(
        "SELECT torrent_id, due_at, 0::smallint FROM enrich_retry
         WHERE matcher = $1 AND torrent_id = ANY($2)",
    )
    .bind(matcher)
    .bind(&new.ids)
    .fetch_all(conn)
    .await?;
    let mut retry: HashMap<i64, (DateTime<Utc>, i16)> = HashMap::new();
    for (id, due, attempts) in again.into_iter().chain(queued) {
        retry.insert(id, (due, attempts));
    }
    let all: BTreeSet<i64> = retry.keys().chain(new.ids.iter()).copied().collect();
    let items = all
        .into_iter()
        .map(|id| Item {
            id,
            retry: retry.get(&id).copied(),
        })
        .collect();
    Ok(Work { new, items })
}

/// Those of `ids` that still exist, locked against deletion until the end of the transaction. Only for
/// torrents that get a link or a queue row: the lock writes to the row of the torrent.
pub(super) async fn lock_torrents(
    conn: &mut PgConnection,
    ids: &[i64],
) -> sqlx::Result<HashSet<i64>> {
    let alive: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM torrents WHERE id = ANY($1) ORDER BY id FOR KEY SHARE")
            .bind(ids)
            .fetch_all(conn)
            .await?;
    Ok(alive.into_iter().collect())
}

/// Days until the next look after `attempts` looks that found nothing. None: that was the last one.
fn days_after(attempts: i16) -> Option<i32> {
    (1..ATTEMPTS)
        .contains(&attempts)
        .then(|| 7 << (attempts - 1))
}

/// Write the queue rows of torrents that were looked at: those in `again` (locked by
/// [`lock_torrents`]) found nothing and come back later, the others are done. A row whose `due_at` is
/// no longer the one that was read belongs to a change made since, and stays. The IMDb matcher calls
/// this before it writes links: what they queue again must not be taken off here.
pub(super) async fn settle(
    conn: &mut PgConnection,
    matcher: i16,
    items: &[Item],
    again: &HashSet<i64>,
) -> sqlx::Result<()> {
    let ids: Vec<i64> = items.iter().map(|i| i.id).collect();
    let now: HashMap<i64, DateTime<Utc>> = sqlx::query_as::<_, (i64, DateTime<Utc>)>(
        "SELECT torrent_id, due_at FROM enrich_retry
         WHERE matcher = $1 AND torrent_id = ANY($2) ORDER BY torrent_id FOR UPDATE",
    )
    .bind(matcher)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let mut done: Vec<i64> = Vec::new();
    let mut later: (Vec<i64>, Vec<i16>, Vec<i32>) = Default::default();
    for i in items {
        if now.get(&i.id).copied() != i.retry.map(|r| r.0) {
            continue;
        }
        let attempts = i.retry.map_or(0, |r| r.1).saturating_add(1);
        match days_after(attempts).filter(|_| again.contains(&i.id)) {
            Some(days) => {
                later.0.push(i.id);
                later.1.push(attempts);
                later.2.push(days);
            }
            None if i.retry.is_some() => done.push(i.id),
            None => {}
        }
    }
    if !done.is_empty() {
        sqlx::query("DELETE FROM enrich_retry WHERE matcher = $1 AND torrent_id = ANY($2)")
            .bind(matcher)
            .bind(done)
            .execute(&mut *conn)
            .await?;
    }
    if !later.0.is_empty() {
        // The rows that exist are locked, so a conflict with another due_at is a row that was not
        // there a moment ago.
        sqlx::query(
            "INSERT INTO enrich_retry AS e (torrent_id, matcher, attempts, due_at)
             SELECT id, $1, n, now() + make_interval(days => d)
             FROM unnest($2::bigint[], $3::smallint[], $4::integer[]) AS u (id, n, d) ORDER BY id
             ON CONFLICT (torrent_id, matcher) DO UPDATE
               SET attempts = EXCLUDED.attempts, due_at = EXCLUDED.due_at
               WHERE e.torrent_id = ANY($5)",
        )
        .bind(matcher)
        .bind(&later.0)
        .bind(&later.1)
        .bind(&later.2)
        .bind(now.keys().copied().collect::<Vec<i64>>())
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// A failure that one torrent causes, so that the others can go on without it (D110).
pub(super) fn one_torrent(e: &sqlx::Error) -> bool {
    row_level(e) || matches!(e, sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_))
}

/// Put off a torrent that cannot be processed: another try later, as if nothing had been found.
pub(super) async fn put_off(
    pool: &PgPool,
    matcher: i16,
    item: Item,
    e: &sqlx::Error,
) -> sqlx::Result<()> {
    // The class only: a message can quote a name (D53).
    tracing::warn!(
        "matcher {matcher}: torrent {} put off, {}",
        item.id,
        error_class(e)
    );
    repeat_on_deadlock(|| async {
        let mut tx = pool.begin().await?;
        let alive = lock_torrents(&mut tx, &[item.id]).await?;
        settle(&mut tx, matcher, &[item], &alive).await?;
        tx.commit().await
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Reading and deciding
// ---------------------------------------------------------------------------------------------

/// Counters of one or more batches.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct EnrichReport {
    pub checked: u64,
    pub strong: u64,
    pub title: u64,
    /// Found by a word prefix or by likeness.
    pub fuzzy: u64,
    pub unmatched: u64,
    /// Anime torrents without a strong id, left to the anime matcher.
    pub anime_skipped: u64,
    /// Torrents the database refused to process; they are tried again later.
    pub put_off: u64,
    pub ms: u64,
}

impl EnrichReport {
    fn add(&mut self, o: &EnrichReport) {
        self.checked += o.checked;
        self.strong += o.strong;
        self.title += o.title;
        self.fuzzy += o.fuzzy;
        self.unmatched += o.unmatched;
        self.anime_skipped += o.anime_skipped;
        self.put_off += o.put_off;
        self.ms += o.ms;
    }
}

/// One name of a torrent (`torrent_rows`).
#[derive(FromRow)]
struct NameRow {
    torrent_id: i64,
    title: String,
    description: String,
    category: String,
    external_ids: Json<Vec<(String, String)>>,
    paths: Option<String>,
    sizes: Option<Vec<Option<i64>>>,
}

/// A torrent with what all its names say.
struct Group {
    id: i64,
    /// Category, title and files of the name that is shown.
    category: Category,
    title: String,
    files: Vec<TorrentFile>,
    /// Some source calls it anime.
    anime: bool,
    /// Every id found: evidence.
    ids: StrongIds,
    /// `i` tags and each description's main link: these choose and extend a row of `media`.
    trusted: StrongIds,
}

/// Without the ids that no `integer` column can hold: they are noise, not titles.
fn storable(mut ids: StrongIds) -> StrongIds {
    let fits = |v: &u32| i32::try_from(*v).is_ok();
    ids.tmdb_movie = ids.tmdb_movie.filter(fits);
    ids.tmdb_tv = ids.tmdb_tv.filter(fits);
    ids.tvdb = ids.tvdb.filter(fits);
    ids.mal = ids.mal.filter(fits);
    ids.anilist = ids.anilist.filter(fits);
    ids.anidb = ids.anidb.filter(fits);
    let gone = match ids.lead {
        None => false,
        Some(IdKind::Imdb) => ids.imdb.is_none(),
        Some(IdKind::TmdbMovie) => ids.tmdb_movie.is_none(),
        Some(IdKind::TmdbTv) => ids.tmdb_tv.is_none(),
        Some(IdKind::Tvdb) => ids.tvdb.is_none(),
        Some(IdKind::Mal) => ids.mal.is_none(),
        Some(IdKind::Anilist) => ids.anilist.is_none(),
        Some(IdKind::Anidb) => ids.anidb.is_none(),
    };
    if gone {
        ids.lead = None;
    }
    ids
}

/// The torrents of a batch, in order of id. One without any name (neither dict nor listing) is left
/// out.
async fn load_groups(pool: &PgPool, items: &[Item]) -> sqlx::Result<Vec<Group>> {
    let rows: Vec<NameRow> = sqlx::query_as(
        "SELECT torrent_id, title, description, category, external_ids, paths, sizes
         FROM torrent_rows WHERE torrent_id = ANY($1)
         ORDER BY torrent_id, trust DESC, created_unix, listing_id",
    )
    .bind(items.iter().map(|i| i.id).collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    let mut out: Vec<Group> = Vec::new();
    for r in rows {
        let category: Category = r.category.parse().unwrap_or(Category::Other);
        let tags = storable(ids::from_itags(&r.external_ids.0));
        let desc = storable(ids::from_description(&r.description));
        let mut trusted = tags.clone();
        trusted.merge(desc.main_link());
        let mut all = tags;
        all.merge(desc);
        match out.last_mut() {
            Some(g) if g.id == r.torrent_id => {
                g.anime |= category == Category::Anime;
                g.ids.merge(all);
                g.trusted.merge(trusted);
            }
            _ => out.push(Group {
                id: r.torrent_id,
                category,
                title: r.title,
                files: files::decode(
                    r.paths.as_deref().unwrap_or(""),
                    r.sizes.as_deref().unwrap_or(&[]),
                ),
                anime: category == Category::Anime,
                ids: all,
                trusted,
            }),
        }
    }
    Ok(out)
}

#[derive(Clone, Debug)]
enum Decision {
    /// The ids, and the first parsed name.
    Strong(StrongIds, Option<ParsedName>),
    Title(TitleMatch),
    /// No title. `again`: it may be found later.
    Nothing {
        again: bool,
    },
    /// A film or series that would need the IMDb tables, with IMDb off.
    ImdbOff,
    /// Anime without a strong id.
    Anime,
}

/// What each torrent is. Reads only; no transaction is open.
async fn decide(
    pool: &PgPool,
    groups: &[Group],
    cfg: &EnrichConfig,
) -> sqlx::Result<Vec<Decision>> {
    let names: Vec<Vec<ParsedName>> = cpu(|| {
        groups
            .iter()
            .map(|g| parsed_names(&g.title, &g.files))
            .collect()
    });
    let mut out: Vec<Decision> = Vec::with_capacity(groups.len());
    let mut wanted: Vec<usize> = Vec::new();
    for (i, g) in groups.iter().enumerate() {
        out.push(if !g.trusted.is_empty() {
            Decision::Strong(g.trusted.clone(), names[i].first().cloned())
        } else if g.category == Category::Anime {
            Decision::Anime
        } else if g.category != Category::Video || names[i].is_empty() {
            Decision::Nothing { again: false }
        } else if cfg.imdb.is_none() {
            Decision::ImdbOff
        } else {
            wanted.push(i);
            Decision::Nothing { again: true }
        });
    }
    let lists: Vec<&[ParsedName]> = wanted.iter().map(|i| names[*i].as_slice()).collect();
    for (i, m) in wanted
        .iter()
        .zip(title_matches(pool, &lists, cfg.fuzzy).await?)
    {
        if let Some(m) = m {
            out[*i] = Decision::Title(m);
        }
    }
    Ok(out)
}

/// The IMDb title of each torrent, given its parsed names. First every name exactly. Else, on the
/// first name and only when it has a year: the longest word prefix of 2 words or more with a title of
/// the same type and year ("Wake Up Dead Man A Knives Out Mystery" is IMDb's "Wake Up Dead Man"),
/// then with `fuzzy` the most similar name.
pub async fn title_matches(
    pool: &PgPool,
    torrents: &[&[ParsedName]],
    fuzzy: bool,
) -> sqlx::Result<Vec<Option<TitleMatch>>> {
    let keys: HashSet<String> = torrents
        .iter()
        .flat_map(|names| names.iter())
        .flat_map(query_keys)
        .collect();
    let found = enrich_imdb::candidates(pool, &Vec::from_iter(keys)).await?;
    let mut out: Vec<Option<TitleMatch>> = torrents
        .iter()
        .map(|names| {
            best_title(names, &found).map(|(i, r)| TitleMatch {
                imdb: r.id,
                confidence: r.confidence,
                parsed: names[i].clone(),
                fuzzy: false,
            })
        })
        .collect();

    // Index, first name, its key.
    let mut open: Vec<(usize, &ParsedName, String)> = Vec::new();
    for (i, names) in torrents.iter().enumerate() {
        if out[i].is_none()
            && let Some(p) = names.first().filter(|p| p.year.is_some())
        {
            open.push((i, p, normalize(&p.title)));
        }
    }
    let prefixes = |key: &str| -> Vec<String> {
        let words: Vec<&str> = key.split(' ').collect();
        (2..words.len())
            .rev()
            .map(|n| words[..n].join(" "))
            .collect()
    };
    let keys: HashSet<String> = open.iter().flat_map(|(_, _, key)| prefixes(key)).collect();
    let found = enrich_imdb::candidates(pool, &Vec::from_iter(keys)).await?;
    open.retain(|(i, p, key)| {
        let hit = prefixes(key)
            .iter()
            .find_map(|k| prefix_confidence(p, found.get(k)?));
        let missing = hit.is_none();
        if let Some(r) = hit {
            out[*i] = Some(TitleMatch {
                imdb: r.id,
                confidence: r.confidence,
                parsed: (*p).clone(),
                fuzzy: true,
            });
        }
        missing && fuzzy && key.chars().count() >= 4
    });
    for part in open.chunks(FUZZY_CHUNK) {
        let keys: Vec<String> = part.iter().map(|(_, _, key)| key.clone()).collect();
        let found = enrich_imdb::fuzzy_candidates(pool, &keys, FUZZY_MIN_SIMILARITY).await?;
        for (i, p, key) in part {
            for (c, sim) in found.get(key).into_iter().flatten() {
                if let Some(conf) = fuzzy_confidence(p, c, *sim)
                    && out[*i].as_ref().is_none_or(|m| conf > m.confidence)
                {
                    out[*i] = Some(TitleMatch {
                        imdb: c.id,
                        confidence: conf,
                        parsed: (*p).clone(),
                        fuzzy: true,
                    });
                }
            }
        }
    }
    Ok(out)
}

/// The IMDb title of one name with its files (evaluation, tools).
pub async fn match_one(
    pool: &PgPool,
    title: &str,
    files: &[TorrentFile],
    fuzzy: bool,
) -> sqlx::Result<Option<TitleMatch>> {
    let names = parsed_names(title, files);
    Ok(title_matches(pool, &[&names], fuzzy).await?.pop().flatten())
}

// ---------------------------------------------------------------------------------------------
// Rows of `media`
// ---------------------------------------------------------------------------------------------

/// Fields for a row made from a torrent, when no dataset knows the title.
struct Fallback<'a> {
    kind: MediaKind,
    title: &'a str,
    year: Option<i32>,
}

/// Who holds an id of another site: row, whether it has an IMDb id, kind, title.
type Held = (i64, bool, String, String);

/// The statements about one id column of `media`. The number is `enrich_id_pairs.kind`.
struct IdSql {
    /// The row that holds an id: [`Held`].
    find: &'static str,
    /// Set the id where there is none.
    set: &'static str,
    /// An id that turned out to come with a template: take it off the IMDb rows that got it through
    /// a pair, and queue their torrents, because their links were made through it.
    heal: &'static str,
}

macro_rules! id_sql {
    ($column:literal, $kind:literal) => {
        IdSql {
            find: concat!(
                "SELECT id, imdb IS NOT NULL, kind, title FROM media WHERE ",
                $column,
                " = $1"
            ),
            set: concat!(
                "UPDATE media SET ",
                $column,
                " = $1 WHERE id = $2 AND ",
                $column,
                " IS NULL AND kind <> 'anime'"
            ),
            heal: concat!(
                "WITH h AS (
                     UPDATE media SET ",
                $column,
                " = NULL WHERE ",
                $column,
                " = $1 AND kind <> 'anime' AND imdb IN
                         (SELECT imdb FROM enrich_id_pairs WHERE kind = ",
                $kind,
                " AND value = $1)
                     RETURNING id
                 ), t AS MATERIALIZED (
                     SELECT id FROM torrents WHERE id IN (
                         SELECT torrent_id FROM torrent_media WHERE media_id IN (SELECT id FROM h)
                           AND method IN ('itag', 'desc_link', 'offline_title'))
                     ORDER BY id FOR KEY SHARE
                 )
                 INSERT INTO enrich_retry AS e (torrent_id, matcher) SELECT id, 1 FROM t ORDER BY id
                 ON CONFLICT (torrent_id, matcher) DO UPDATE SET due_at = now(), attempts = 0"
            ),
        }
    };
}

const ID_SQL: [IdSql; 6] = [
    id_sql!("tmdb_movie", 0),
    id_sql!("tmdb_tv", 1),
    id_sql!("tvdb", 2),
    id_sql!("mal", 3),
    id_sql!("anilist", 4),
    id_sql!("anidb", 5),
];

/// In the order of [`ID_SQL`]. [`storable`] made them fit.
fn id_values(ids: &StrongIds) -> [Option<i32>; 6] {
    [
        ids.tmdb_movie,
        ids.tmdb_tv,
        ids.tvdb,
        ids.mal,
        ids.anilist,
        ids.anidb,
    ]
    .map(|v| v.and_then(|v| i32::try_from(v).ok()))
}

fn imdb_of(ids: &StrongIds) -> Option<i32> {
    ids.imdb.as_deref().and_then(Imdb::parse).map(Imdb::get)
}

/// Rows for titles of the dataset, made where missing: IMDb number to `media.id`. A number the
/// dataset does not hold is left out unless a row has it. [`media_for_imdb`] for many, without
/// episodes.
async fn media_for_titles(
    conn: &mut PgConnection,
    titles: &[i32],
) -> sqlx::Result<HashMap<i32, i64>> {
    let rows: Vec<(i32, i64)> = sqlx::query_as(
        "WITH made AS (
             INSERT INTO media (kind, imdb, title, original_title, year, end_year, genres, rating,
                                votes, runtime_min)
             SELECT CASE WHEN title_type IN (4, 5) THEN 'series' ELSE 'movie' END, id, title,
                    original_title, year, end_year, genres, rating, votes, runtime_min
             FROM imdb_titles WHERE id = ANY($1) ORDER BY id
             ON CONFLICT (imdb) DO NOTHING RETURNING imdb, id
         )
         SELECT imdb, id FROM made
         UNION ALL SELECT imdb, id FROM media WHERE imdb = ANY($1)",
    )
    .bind(titles)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// The row of an IMDb title, made if missing, with season and episode when `tt` is an episode (its
/// series is the title). A new row gets its kind from IMDb, or `anime` when the torrent is anime.
async fn media_for_imdb(
    conn: &mut PgConnection,
    tt: i32,
    fb: &Fallback<'_>,
) -> sqlx::Result<(i64, Option<i32>, Option<i32>)> {
    let found = resolve_title(conn, tt).await?;
    let (tt, season, episode) = found
        .as_ref()
        .map_or((tt, None, None), |(r, s, e)| (r.id, *s, *e));
    let held: Option<i64> = sqlx::query_scalar("SELECT id FROM media WHERE imdb = $1")
        .bind(tt)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(id) = held {
        return Ok((id, season, episode));
    }
    let id: i64 =
        match found {
            Some((r, _, _)) => {
                let kind = match fb.kind {
                    MediaKind::Anime => MediaKind::Anime,
                    _ => TitleType::from_code(r.title_type).map_or(fb.kind, |t| t.media_kind()),
                };
                sqlx::query_scalar(
                    "INSERT INTO media (kind, imdb, title, original_title, year, end_year, genres,
                                    rating, votes, runtime_min)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
                )
                .bind(kind.as_str())
                .bind(tt)
                .bind(&r.title)
                .bind(&r.original_title)
                .bind(r.year.map(i32::from))
                .bind(r.end_year.map(i32::from))
                .bind(&r.genres)
                .bind(r.rating)
                .bind(r.votes)
                .bind(r.runtime_min)
                .fetch_one(conn)
                .await?
            }
            // IMDb is off, or the title is newer than the dataset: the next import fills the row.
            None => sqlx::query_scalar(
                "INSERT INTO media (kind, imdb, title, year) VALUES ($1, $2, $3, $4) RETURNING id",
            )
            .bind(fb.kind.as_str())
            .bind(tt)
            .bind(fb.title)
            .bind(fb.year)
            .fetch_one(conn)
            .await?,
        };
    Ok((id, season, episode))
}

/// Whether `title`, a name from a torrent, is a name of IMDb title `tt`: in the dataset, else in its
/// row of `media`.
async fn title_agrees(conn: &mut PgConnection, tt: i32, title: &str) -> sqlx::Result<bool> {
    let keys = name_keys(title);
    if keys.is_empty() {
        return Ok(false);
    }
    let named: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM imdb_names WHERE norm = ANY($1) AND id = $2)",
    )
    .bind(&keys)
    .bind(tt)
    .fetch_one(&mut *conn)
    .await?;
    if named {
        return Ok(true);
    }
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT title, original_title FROM media WHERE imdb = $1")
            .bind(tt)
            .fetch_optional(conn)
            .await?;
    Ok(row.is_some_and(|(title, original)| {
        std::iter::once(title)
            .chain(original)
            .any(|n| name_keys(&n).iter().any(|k| keys.contains(k)))
    }))
}

/// Record that a torrent carries id `v` (column `kind`) beside IMDb title `tt`, a series and never an
/// episode, and say whether the two belong together: `v` was never seen beside another IMDb id, and
/// it is `deliberate` (an `i` tag or a main link) or held by a row whose title is a name of `tt`. How
/// often a pair was seen proves nothing: one uploader repeats the same wrong IMDb link under every
/// episode. A second IMDb id beside `v` also undoes what earlier pairs did.
async fn agreed_pair(
    conn: &mut PgConnection,
    kind: usize,
    v: i32,
    tt: i32,
    torrent_id: i64,
    deliberate: bool,
    held_title: Option<&str>,
) -> sqlx::Result<bool> {
    let k = i16::try_from(kind).expect("one of six");
    sqlx::query(
        "INSERT INTO enrich_id_pairs AS p (kind, value, torrent_id, imdb) VALUES ($1, $2, $3, $4)
         ON CONFLICT (kind, value, torrent_id) DO UPDATE SET imdb = EXCLUDED.imdb
           WHERE p.imdb <> EXCLUDED.imdb",
    )
    .bind(k)
    .bind(v)
    .bind(torrent_id)
    .bind(tt)
    .execute(&mut *conn)
    .await?;
    let several: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM enrich_id_pairs WHERE kind = $1 AND value = $2 AND imdb <> $3)",
    )
    .bind(k)
    .bind(v)
    .bind(tt)
    .fetch_one(&mut *conn)
    .await?;
    if several {
        sqlx::query(ID_SQL[kind].heal).bind(v).execute(conn).await?;
        return Ok(false);
    }
    if deliberate {
        return Ok(true);
    }
    match held_title {
        Some(t) => title_agrees(conn, tt, t).await,
        None => Ok(false),
    }
}

/// The IMDb title that the pairs tie one of `ids` to: a single one, with `title` among its names.
async fn paired_imdb(
    conn: &mut PgConnection,
    ids: &StrongIds,
    title: &str,
) -> sqlx::Result<Option<i32>> {
    for (k, v) in id_values(ids).into_iter().enumerate() {
        let Some(v) = v else { continue };
        let beside: Vec<i32> = sqlx::query_scalar(
            "SELECT DISTINCT imdb FROM enrich_id_pairs WHERE kind = $1 AND value = $2 LIMIT 2",
        )
        .bind(i16::try_from(k).expect("one of six"))
        .bind(v)
        .fetch_all(&mut *conn)
        .await?;
        if let [tt] = beside[..]
            && title_agrees(conn, tt, title).await?
        {
            return Ok(Some(tt));
        }
    }
    Ok(None)
}

async fn holder(conn: &mut PgConnection, k: usize, v: i32) -> sqlx::Result<Option<Held>> {
    sqlx::query_as(ID_SQL[k].find)
        .bind(v)
        .fetch_optional(conn)
        .await
}

/// Whether id `v` was seen beside another IMDb id than that of row `media_id`. Such an id never goes on
/// the row: `heal` would take it off and queue the row's torrents, one of which would put it back, and
/// so on for ever.
async fn contested(
    conn: &mut PgConnection,
    kind: usize,
    v: i32,
    media_id: i64,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media m JOIN enrich_id_pairs p ON p.imdb <> m.imdb
             WHERE m.id = $3 AND p.kind = $1 AND p.value = $2)",
    )
    .bind(i16::try_from(kind).expect("one of six"))
    .bind(v)
    .bind(media_id)
    .fetch_one(conn)
    .await
}

/// Give row `media_id` those of `ids` that no row holds. With `merge`, a row without an IMDb id that
/// holds one of them is the same title and is merged into it. Nothing is written to a row of kind
/// `anime`, and none is merged. A [`contested`] id does neither.
async fn adopt_ids(
    conn: &mut PgConnection,
    media_id: i64,
    ids: [Option<i32>; 6],
    merge: bool,
) -> sqlx::Result<()> {
    for (k, v) in ids.into_iter().enumerate() {
        let Some(v) = v else { continue };
        if contested(conn, k, v, media_id).await? {
            continue;
        }
        match holder(conn, k, v).await? {
            None => {
                // Does nothing on an anime row.
                sqlx::query(ID_SQL[k].set)
                    .bind(v)
                    .bind(media_id)
                    .execute(&mut *conn)
                    .await?;
            }
            Some((other, false, kind, _)) if merge && other != media_id && kind != "anime" => {
                merge_into(conn, media_id, other).await?;
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// The other ids of a torrent linked to row `media_id`: each is recorded beside its IMDb id, and
/// those that belong together with it are adopted.
async fn link_ids(conn: &mut PgConnection, media_id: i64, g: &Group) -> sqlx::Result<()> {
    let (tt, kind): (Option<i32>, String) =
        sqlx::query_as("SELECT imdb, kind FROM media WHERE id = $1")
            .bind(media_id)
            .fetch_one(&mut *conn)
            .await?;
    let Some(tt) = tt else { return Ok(()) };
    let deliberate = id_values(&g.trusted);
    let mut agreed = [None; 6];
    for (k, v) in id_values(&g.ids).into_iter().enumerate() {
        let Some(v) = v else { continue };
        let held = holder(conn, k, v).await?;
        let title = held
            .as_ref()
            .filter(|(other, has_imdb, kind, _)| *other != media_id && !has_imdb && kind != "anime")
            .map(|h| h.3.as_str());
        if agreed_pair(conn, k, v, tt, g.id, deliberate[k] == Some(v), title).await? {
            agreed[k] = Some(v);
        }
    }
    if kind == "anime" {
        return Ok(());
    }
    adopt_ids(conn, media_id, agreed, true).await
}

/// Move the links and ids of row `gone` to row `keep`, but no [`contested`] id, and delete it; its
/// `media_extra` goes with it and is fetched again.
async fn merge_into(conn: &mut PgConnection, keep: i64, gone: i64) -> sqlx::Result<()> {
    sqlx::query(
        "WITH l AS MATERIALIZED (
             SELECT torrent_id FROM torrent_media WHERE media_id = $2
             ORDER BY torrent_id FOR UPDATE
         )
         UPDATE torrent_media tm SET media_id = $1 FROM l WHERE tm.torrent_id = l.torrent_id",
    )
    .bind(keep)
    .bind(gone)
    .execute(&mut *conn)
    .await?;
    let mut ids: [Option<i32>; 6] = sqlx::query_as::<_, IdRow>(
        "DELETE FROM media WHERE id = $1
         RETURNING tmdb_movie, tmdb_tv, tvdb, mal, anilist, anidb",
    )
    .bind(gone)
    .fetch_one(&mut *conn)
    .await?
    .into();
    for (k, id) in ids.iter_mut().enumerate() {
        if let Some(v) = *id
            && contested(conn, k, v, keep).await?
        {
            *id = None;
        }
    }
    sqlx::query(
        "UPDATE media SET tmdb_movie = coalesce(tmdb_movie, $2), tmdb_tv = coalesce(tmdb_tv, $3),
                tvdb = coalesce(tvdb, $4), mal = coalesce(mal, $5), anilist = coalesce(anilist, $6),
                anidb = coalesce(anidb, $7)
         WHERE id = $1",
    )
    .bind(keep)
    .bind(ids[0])
    .bind(ids[1])
    .bind(ids[2])
    .bind(ids[3])
    .bind(ids[4])
    .bind(ids[5])
    .execute(conn)
    .await?;
    Ok(())
}

/// In the order of [`ID_SQL`].
type IdRow = (
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
);

/// The row of kind `anime` that holds one of the torrent's MAL, AniList or AniDB ids.
async fn anime_row(conn: &mut PgConnection, ids: &StrongIds) -> sqlx::Result<Option<i64>> {
    let [_, _, _, mal, anilist, anidb] = id_values(ids);
    if (mal, anilist, anidb) == (None, None, None) {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT id FROM media WHERE kind = 'anime' AND (mal = $1 OR anilist = $2 OR anidb = $3)
         ORDER BY (mal = $1) IS TRUE DESC, (anilist = $2) IS TRUE DESC, id LIMIT 1",
    )
    .bind(mal)
    .bind(anilist)
    .bind(anidb)
    .fetch_optional(conn)
    .await
}

/// Whether one of the torrent's ids, trusted or not, sits on another row whose IMDb id is not the
/// torrent's: the link is doubtful. A row without an IMDb id says nothing: it may be the same title.
async fn contradicted(
    conn: &mut PgConnection,
    media_id: i64,
    ids: &StrongIds,
) -> sqlx::Result<bool> {
    let v = id_values(ids);
    if v.iter().all(Option::is_none) {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media o WHERE o.id <> $1 AND o.imdb IS NOT NULL
             AND o.imdb IS DISTINCT FROM $8
             AND (o.tmdb_movie = $2 OR o.tmdb_tv = $3 OR o.tvdb = $4 OR o.mal = $5
                  OR o.anilist = $6 OR o.anidb = $7))",
    )
    .bind(media_id)
    .bind(v[0])
    .bind(v[1])
    .bind(v[2])
    .bind(v[3])
    .bind(v[4])
    .bind(v[5])
    .bind(imdb_of(ids))
    .fetch_one(conn)
    .await
}

/// The row for strong ids without an IMDb id, made if missing. First the IMDb title that another
/// release ties one of them to: the order in which the two releases came does not matter.
async fn media_for_ids(
    conn: &mut PgConnection,
    ids: &StrongIds,
    fb: &Fallback<'_>,
) -> sqlx::Result<i64> {
    let v = id_values(ids);
    if let Some(tt) = paired_imdb(conn, ids, fb.title).await? {
        let (id, _, _) = media_for_imdb(conn, tt, fb).await?;
        let kind: String = sqlx::query_scalar("SELECT kind FROM media WHERE id = $1")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
        if kind != "anime" {
            adopt_ids(conn, id, v, true).await?;
        }
        return Ok(id);
    }
    let held: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM media WHERE tmdb_movie = $1 OR tmdb_tv = $2 OR tvdb = $3 OR mal = $4
            OR anilist = $5 OR anidb = $6
         ORDER BY (imdb IS NOT NULL) DESC, id LIMIT 1",
    )
    .bind(v[0])
    .bind(v[1])
    .bind(v[2])
    .bind(v[3])
    .bind(v[4])
    .bind(v[5])
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = held {
        adopt_ids(conn, id, v, false).await?;
        return Ok(id);
    }
    sqlx::query_scalar(
        "INSERT INTO media (kind, tmdb_movie, tmdb_tv, tvdb, mal, anilist, anidb, title, year)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
    )
    .bind(fb.kind.as_str())
    .bind(v[0])
    .bind(v[1])
    .bind(v[2])
    .bind(v[3])
    .bind(v[4])
    .bind(v[5])
    .bind(fb.title)
    .bind(fb.year)
    .fetch_one(conn)
    .await
}

/// What [`adopt_tmdb_imdb`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImdbAdoption {
    /// The row now has the IMDb id, and the fields of the dataset when it knows the title.
    Set,
    /// Another row had the IMDb id: the two are one now, this one.
    Merged(i64),
    /// Nothing: the row is gone, has an IMDb id, or one of the two rows is the anime matcher's.
    Skipped,
}

/// TMDB says that row `media_id`, which has no IMDb id, is IMDb title `tt` (D48). Under the media
/// lock.
pub(super) async fn adopt_tmdb_imdb(
    conn: &mut PgConnection,
    media_id: i64,
    tt: Imdb,
) -> sqlx::Result<ImdbAdoption> {
    let tt = tt.get();
    let row: Option<(String, Option<i32>)> =
        sqlx::query_as("SELECT kind, imdb FROM media WHERE id = $1")
            .bind(media_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((kind, None)) = row else {
        return Ok(ImdbAdoption::Skipped);
    };
    if kind == "anime" {
        return Ok(ImdbAdoption::Skipped);
    }
    let title = resolve_title(conn, tt).await?.map(|(r, _, _)| r);
    let tt = title.as_ref().map_or(tt, |r| r.id);
    let holder: Option<(i64, String)> =
        sqlx::query_as("SELECT id, kind FROM media WHERE imdb = $1")
            .bind(tt)
            .fetch_optional(&mut *conn)
            .await?;
    match (holder, title) {
        (Some((_, k)), _) if k == "anime" => return Ok(ImdbAdoption::Skipped),
        (Some((keep, _)), _) => {
            merge_into(conn, keep, media_id).await?;
            return Ok(ImdbAdoption::Merged(keep));
        }
        (None, Some(r)) => {
            let kind = TitleType::from_code(r.title_type)
                .map_or(kind.as_str(), |t| t.media_kind().as_str());
            sqlx::query(
                "UPDATE media SET imdb = $2, kind = $3, title = $4, original_title = $5, year = $6,
                        end_year = $7, genres = $8, rating = $9, votes = $10, runtime_min = $11,
                        updated_at = now()
                 WHERE id = $1",
            )
            .bind(media_id)
            .bind(tt)
            .bind(kind)
            .bind(&r.title)
            .bind(&r.original_title)
            .bind(r.year.map(i32::from))
            .bind(r.end_year.map(i32::from))
            .bind(&r.genres)
            .bind(r.rating)
            .bind(r.votes)
            .bind(r.runtime_min)
            .execute(conn)
            .await?;
        }
        // The next import fills the row.
        (None, None) => {
            sqlx::query("UPDATE media SET imdb = $2, updated_at = now() WHERE id = $1")
                .bind(media_id)
                .bind(tt)
                .execute(conn)
                .await?;
        }
    }
    Ok(ImdbAdoption::Set)
}

// ---------------------------------------------------------------------------------------------
// Links
// ---------------------------------------------------------------------------------------------

/// A row to write to `torrent_media`.
#[derive(Clone, Debug)]
struct Link {
    torrent_id: i64,
    media_id: i64,
    season: Option<i32>,
    episode: Option<i32>,
    method: &'static str,
    confidence: f32,
}

/// `torrent_media.matcher_version` of the anime matcher starts here, and stays below it for this one.
pub(super) const ANIME_VERSIONS: i16 = 1000;

/// Write links under the ownership rules (module doc). An equal link is not written, whatever the
/// matcher version it was found with: a write would index the torrent again.
async fn write_links(conn: &mut PgConnection, links: &[Link]) -> sqlx::Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    fn col<T>(links: &[Link], f: impl Fn(&Link) -> T) -> Vec<T> {
        links.iter().map(f).collect()
    }
    sqlx::query(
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
         WHERE o.method <> 'manual'
           AND CASE WHEN o.matcher_version >= $8
                    THEN EXCLUDED.confidence >= o.confidence
                         AND (SELECT kind FROM media m WHERE m.id = EXCLUDED.media_id) <> 'anime'
                    ELSE EXCLUDED.confidence >= o.confidence
                         OR o.method IN ('itag', 'desc_link', 'offline_title') END
           AND (o.media_id, o.season, o.episode, o.method, o.confidence) IS DISTINCT FROM
               (EXCLUDED.media_id, EXCLUDED.season, EXCLUDED.episode, EXCLUDED.method,
                EXCLUDED.confidence)",
    )
    .bind(col(links, |l| l.torrent_id))
    .bind(col(links, |l| l.media_id))
    .bind(col(links, |l| l.season))
    .bind(col(links, |l| l.episode))
    .bind(col(links, |l| l.method))
    .bind(col(links, |l| l.confidence))
    .bind(matcher_version())
    .bind(ANIME_VERSIONS)
    .execute(conn)
    .await?;
    Ok(())
}

fn matcher_version() -> i16 {
    i16::try_from(MATCHER_VERSION).expect("a small number")
}

/// Remove the links that this matcher made (by one of `methods`) for torrents that it no longer finds a
/// title for. Those of `anime` go to the other matcher: its own find may have been the weaker one.
async fn drop_links(
    conn: &mut PgConnection,
    ids: &[i64],
    methods: &[&str],
    anime: &HashSet<i64>,
) -> sqlx::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut gone: Vec<i64> = sqlx::query_scalar(
        "WITH d AS MATERIALIZED (
             SELECT torrent_id FROM torrent_media
             WHERE torrent_id = ANY($1) AND method = ANY($2) AND matcher_version < $3
             ORDER BY torrent_id FOR UPDATE
         )
         DELETE FROM torrent_media o USING d WHERE o.torrent_id = d.torrent_id
         RETURNING o.torrent_id",
    )
    .bind(ids)
    .bind(methods)
    .bind(ANIME_VERSIONS)
    .fetch_all(&mut *conn)
    .await?;
    gone.retain(|id| anime.contains(id));
    ask(conn, super::enrich_anime::MATCHER, &gone).await
}

/// Have the other matcher look at torrents (locked by [`lock_torrents`]) as soon as it can.
pub(super) async fn ask(conn: &mut PgConnection, matcher: i16, ids: &[i64]) -> sqlx::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO enrich_retry (torrent_id, matcher)
         SELECT id, $2 FROM unnest($1::bigint[]) AS u (id) ORDER BY id
         ON CONFLICT (torrent_id, matcher)
         DO UPDATE SET due_at = clock_timestamp(), attempts = 0",
    )
    .bind(ids)
    .bind(matcher)
    .execute(conn)
    .await?;
    Ok(())
}

/// The link of a torrent with strong ids. One torrent at a time: what one adopts, merges or undoes
/// decides about the next. Few torrents carry ids.
async fn strong_link(
    conn: &mut PgConnection,
    seen: &mut HashMap<i32, (i64, Option<i32>, Option<i32>)>,
    g: &Group,
    ids: &StrongIds,
    name: Option<&ParsedName>,
) -> sqlx::Result<Link> {
    let fb = Fallback {
        kind: fallback_kind(g.category, ids, name),
        title: name
            .map(|p| p.title.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or(&g.title),
        year: name.and_then(|p| p.year),
    };
    let (media_id, s, e) = match (anime_row(conn, ids).await?, imdb_of(ids)) {
        // The anime matcher's row: linked as it is.
        (Some(id), _) => (id, None, None),
        (None, Some(tt)) => {
            let row = match seen.get(&tt) {
                Some(r) => *r,
                None => media_for_imdb(conn, tt, &fb).await?,
            };
            seen.insert(tt, row);
            link_ids(conn, row.0, g).await?;
            row
        }
        (None, None) => (media_for_ids(conn, ids, &fb).await?, None, None),
    };
    let confidence = if contradicted(conn, media_id, &g.ids).await? {
        0.9
    } else {
        g.ids.confidence()
    };
    // From the linked IMDb episode, else from a TMDB episode link, else from the name.
    let (season, episode) = if s.is_some() || e.is_some() {
        (s, e)
    } else if ids.season.is_some() {
        (ids.season, ids.episode)
    } else {
        (name.and_then(|p| p.season), name.and_then(|p| p.episode))
    };
    Ok(Link {
        torrent_id: g.id,
        media_id,
        season,
        episode,
        method: ids.method,
        confidence,
    })
}

/// The links of torrents found by title.
async fn title_links(
    conn: &mut PgConnection,
    found: &[(&Group, &TitleMatch)],
) -> sqlx::Result<Vec<Link>> {
    let number = |m: &TitleMatch| i32::try_from(m.imdb).unwrap_or(i32::MAX);
    let mut titles: Vec<i32> = found.iter().map(|(_, m)| number(m)).collect();
    titles.sort_unstable();
    titles.dedup();
    let mut rows = if titles.is_empty() {
        HashMap::new()
    } else {
        media_for_titles(conn, &titles).await?
    };
    let mut out = Vec::with_capacity(found.len());
    for (g, m) in found {
        let tt = number(m);
        let media_id = match rows.get(&tt) {
            Some(id) => *id,
            // Another dataset came in since the title was found, and it does not have it.
            None => {
                let fb = Fallback {
                    kind: if m.parsed.is_series {
                        MediaKind::Series
                    } else {
                        MediaKind::Movie
                    },
                    title: &m.parsed.title,
                    year: m.parsed.year,
                };
                let (id, _, _) = media_for_imdb(conn, tt, &fb).await?;
                rows.insert(tt, id);
                id
            }
        };
        out.push(Link {
            torrent_id: g.id,
            media_id,
            season: m.parsed.season,
            episode: m.parsed.episode,
            method: method::OFFLINE_TITLE,
            confidence: m.confidence,
        });
    }
    Ok(out)
}

/// Write the decisions of a batch, and the place of the follower, in one transaction. None: the IMDb
/// tables went empty since the decisions were made; nothing is written.
async fn apply(
    pool: &PgPool,
    cfg: &EnrichConfig,
    items: &[Item],
    groups: &[Group],
    decisions: &[Decision],
    new: Option<&Batch>,
) -> sqlx::Result<Option<EnrichReport>> {
    let mut rep = EnrichReport {
        checked: items.len() as u64,
        ..Default::default()
    };
    let mut tx = pool.begin().await?;
    // The import swaps the tables under this lock.
    media_lock::lock(&mut tx).await?;
    if cfg.imdb.is_some() && imported_at(&mut tx).await?.is_none() {
        return Ok(None);
    }
    let gets_a_row = |d: &Decision| {
        matches!(
            d,
            Decision::Strong(..) | Decision::Title(_) | Decision::Nothing { again: true }
        )
    };
    let ids: Vec<i64> = groups
        .iter()
        .zip(decisions)
        .filter(|(g, d)| g.anime || gets_a_row(d))
        .map(|(g, _)| g.id)
        .collect();
    let alive = lock_torrents(&mut tx, &ids).await?;

    let mut again: HashSet<i64> = HashSet::new();
    let mut titles: Vec<(&Group, &TitleMatch)> = Vec::new();
    let mut strong: Vec<(&Group, &StrongIds, Option<&ParsedName>)> = Vec::new();
    // Without a title, and without an id.
    let (mut nothing, mut no_id): (Vec<i64>, Vec<i64>) = Default::default();
    for (g, d) in groups.iter().zip(decisions) {
        if (g.anime || gets_a_row(d)) && !alive.contains(&g.id) {
            continue;
        }
        match d {
            Decision::Strong(ids, name) => {
                rep.strong += 1;
                strong.push((g, ids, name.as_ref()));
            }
            Decision::Title(m) => {
                if m.fuzzy {
                    rep.fuzzy += 1;
                } else {
                    rep.title += 1;
                }
                titles.push((g, m));
            }
            Decision::Nothing { again: later } => {
                rep.unmatched += 1;
                nothing.push(g.id);
                if *later {
                    again.insert(g.id);
                }
            }
            Decision::ImdbOff => {
                rep.unmatched += 1;
                no_id.push(g.id);
            }
            Decision::Anime => {
                rep.anime_skipped += 1;
                nothing.push(g.id);
            }
        }
    }
    // Torrents without any name.
    let named: HashSet<i64> = groups.iter().map(|g| g.id).collect();
    nothing.extend(items.iter().map(|i| i.id).filter(|id| !named.contains(id)));

    settle(&mut tx, MATCHER, items, &again).await?;
    let links = title_links(&mut tx, &titles).await?;
    write_links(&mut tx, &links).await?;
    let mut seen = HashMap::new();
    for (g, ids, name) in strong {
        let link = strong_link(&mut tx, &mut seen, g, ids, name).await?;
        write_links(&mut tx, &[link]).await?;
    }
    let anime: HashSet<i64> = groups.iter().filter(|g| g.anime).map(|g| g.id).collect();
    let own = [method::ITAG, method::DESC_LINK, method::OFFLINE_TITLE];
    drop_links(&mut tx, &nothing, &own, &anime).await?;
    drop_links(&mut tx, &no_id, &own[..2], &anime).await?;
    if let Some(b) = new {
        passed(&mut tx, FOLLOWER, b).await?;
    }
    tx.commit().await?;
    Ok(Some(rep))
}

// ---------------------------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------------------------

async fn look(
    pool: &PgPool,
    cfg: &EnrichConfig,
    items: &[Item],
    new: Option<&Batch>,
) -> sqlx::Result<Option<EnrichReport>> {
    let groups = load_groups(pool, items).await?;
    let decisions = decide(pool, &groups, cfg).await?;
    repeat_on_deadlock(|| apply(pool, cfg, items, &groups, &decisions, new)).await
}

/// The next batch. `checked == 0`: nothing is due. None: IMDb is on and its tables are empty, so
/// nothing is looked at.
pub async fn enrich_batch(
    pool: &PgPool,
    cfg: &EnrichConfig,
    limit: i64,
) -> sqlx::Result<Option<EnrichReport>> {
    let started = Instant::now();
    let work = {
        let mut conn = pool.acquire().await?;
        if cfg.imdb.is_some() && imported_at(&mut conn).await?.is_none() {
            return Ok(None);
        }
        next_work(&mut conn, FOLLOWER, MATCHER, limit).await?
    };
    if work.items.is_empty() {
        return Ok(Some(EnrichReport::default()));
    }
    let mut rep = match look(pool, cfg, &work.items, Some(&work.new)).await {
        Ok(Some(rep)) => rep,
        Ok(None) => return Ok(None),
        Err(e) if one_torrent(&e) => {
            tracing::warn!("enrich: a batch failed, {}; one by one", error_class(&e));
            let mut rep = EnrichReport::default();
            for item in &work.items {
                match look(pool, cfg, &[*item], None).await {
                    Ok(Some(r)) => rep.add(&r),
                    Ok(None) => return Ok(None),
                    Err(e) if one_torrent(&e) => {
                        put_off(pool, MATCHER, *item, &e).await?;
                        rep.checked += 1;
                        rep.put_off += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
            passed(&mut *pool.acquire().await?, FOLLOWER, &work.new).await?;
            rep
        }
        Err(e) => return Err(e),
    };
    rep.ms = started.elapsed().as_millis() as u64;
    Ok(Some(rep))
}

/// Version of the follower. IMDb on or off is part of it: what passed while it was off has never been
/// looked up by title.
fn version(cfg: &EnrichConfig) -> i32 {
    MATCHER_VERSION * 2 + i32::from(cfg.imdb.is_some())
}

/// Run batches until nothing is due. Can be cancelled: a batch is written as a whole or not at all.
/// None: it waits for the IMDb dataset.
pub async fn drain(pool: &PgPool, cfg: &EnrichConfig) -> sqlx::Result<Option<EnrichReport>> {
    if jobs::rewind(&mut *pool.acquire().await?, FOLLOWER, version(cfg)).await? {
        tracing::info!("enrich: another matcher version or IMDb setting, every torrent is due");
    }
    let mut total = EnrichReport::default();
    loop {
        let Some(r) = enrich_batch(pool, cfg, BATCH).await? else {
            return Ok(None);
        };
        if r.checked == 0 {
            return Ok(Some(total));
        }
        let before = total.checked;
        total.add(&r);
        if before / 10_000 != total.checked / 10_000 {
            tracing::info!("enrich: {} checked so far", total.checked);
        }
    }
}

/// When the datasets are refreshed next (ENR-1, OPS-6).
#[derive(Clone, Debug)]
pub struct Schedule {
    every: Duration,
    /// Nothing is tried before this: the last try failed.
    failed_until: Option<Instant>,
    /// The files were looked at and had not changed.
    current_until: Option<Instant>,
}

impl Schedule {
    pub fn new(every: Duration) -> Self {
        Self {
            every,
            failed_until: None,
            current_until: None,
        }
    }

    /// `imported_at`: of the dataset in the tables. Without one the import is due at once, else
    /// `every` after it, whenever the server started. `now` twice, by both clocks.
    pub fn due(&self, imported_at: Option<Ts>, now: Instant, unix_now: i64) -> bool {
        let past = |t: Option<Instant>| t.is_none_or(|t| now >= t);
        let every = i64::try_from(self.every.as_secs()).unwrap_or(i64::MAX);
        past(self.failed_until)
            && imported_at
                .is_none_or(|at| past(self.current_until) && unix_now >= at.0.saturating_add(every))
    }

    /// After a refresh: `ok` when it imported the files or found them unchanged.
    pub fn done(&mut self, ok: bool, now: Instant) {
        if ok {
            self.failed_until = None;
            self.current_until = Some(now + self.every);
        } else {
            self.failed_until = Some(now + REFRESH_RETRY.min(self.every));
        }
    }
}

/// One turn of [`enrich_loop`]: the datasets when they are due, then everything that is due. Errors
/// are logged. Returns what was looked at; None: it waits for the dataset.
pub async fn turn(
    pool: &PgPool,
    url: &str,
    cfg: &EnrichConfig,
    when: &mut Schedule,
) -> Option<EnrichReport> {
    if let Some(imdb) = &cfg.imdb {
        refresh_if_due(pool, url, imdb, when).await;
    }
    match drain(pool, cfg).await {
        Ok(Some(r)) => {
            if r.checked > 0 {
                tracing::info!("enrich: {r:?}");
            }
            Some(r)
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("enrich: {}", error_class(&e));
            Some(EnrichReport::default())
        }
    }
}

async fn refresh_if_due(pool: &PgPool, url: &str, cfg: &ImdbConfig, when: &mut Schedule) {
    let at = async { imported_at(&mut *pool.acquire().await?).await }.await;
    let at = match at {
        Ok(at) => at,
        Err(e) => {
            tracing::warn!("imdb: {}", error_class(&e));
            return;
        }
    };
    if !when.due(at, Instant::now(), magnetar_core::now()) {
        return;
    }
    let r = enrich_imdb::refresh(pool, url, cfg, false).await;
    if let Err(e) = &r {
        tracing::warn!("imdb refresh: {e:#}");
    }
    when.done(r.is_ok(), Instant::now());
}

/// Daemon of `serve`: imports the IMDb datasets when there are none and then every
/// `MAGNETAR_IMDB_REFRESH_HOURS`, and matches new torrents within a few minutes. `pool`: the crawl
/// pool; `url`: the database, for the import's own connections.
pub async fn enrich_loop(
    pool: PgPool,
    url: String,
    cfg: Arc<Config>,
    mut shutdown: watch::Receiver<bool>,
) {
    let cfg = EnrichConfig::from_config(&cfg);
    match &cfg.imdb {
        Some(i) => tracing::info!(
            "enrich: IMDb datasets in {} (akas {}), refresh every {} h",
            i.dir.display(),
            i.akas,
            cfg.refresh.as_secs() / 3600
        ),
        None => tracing::info!("enrich: IMDb off (MAGNETAR_IMDB=false); strong ids only"),
    }
    let mut when = Schedule::new(cfg.refresh);
    let mut waiting = false;
    loop {
        tokio::select! {
            r = turn(&pool, &url, &cfg, &mut when) => {
                if r.is_none() && !waiting {
                    tracing::warn!("enrich: no IMDb dataset, titles are not matched until it is imported");
                }
                waiting = r.is_none();
            }
            _ = stop_requested(&mut shutdown) => return,
        }
        tokio::select! {
            _ = tokio::time::sleep(IDLE) => {},
            _ = stop_requested(&mut shutdown) => return,
        }
    }
}

/// `magnetar-server enrich`: what one run did.
#[derive(Clone, Debug, Serialize)]
pub struct RunReport {
    pub import: Option<ImportReport>,
    pub enrich: EnrichReport,
    pub seconds: f64,
    pub coverage: Vec<CoverageRow>,
}

/// Refresh the datasets (`reimport`: even if no file changed), then look at everything that is due
/// (`rematch`: every torrent).
pub async fn run_once(
    pool: &PgPool,
    url: &str,
    cfg: &EnrichConfig,
    reimport: bool,
    rematch: bool,
) -> anyhow::Result<RunReport> {
    let started = Instant::now();
    let import = match &cfg.imdb {
        Some(i) => enrich_imdb::refresh(pool, url, i, reimport).await?,
        None => None,
    };
    if rematch {
        Jobs::new(pool.clone(), watch::channel(false).1)
            .restart(FOLLOWER)
            .await?;
    }
    let enrich = drain(pool, cfg)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the IMDb tables are empty"))?;
    Ok(RunReport {
        import,
        enrich,
        seconds: started.elapsed().as_secs_f64(),
        coverage: coverage(pool).await?,
    })
}

/// Torrents per category and method of their link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, FromRow)]
pub struct CoverageRow {
    pub category: String,
    /// None: no link. `offline_title<0.5`: a link that is not shown.
    pub method: Option<String>,
    pub torrents: i64,
}

/// Reads every torrent: for a report, not for a page.
pub async fn coverage(pool: &PgPool) -> sqlx::Result<Vec<CoverageRow>> {
    sqlx::query_as(
        "SELECT coalesce(l.category, t.category, 'other') AS category,
                CASE WHEN tm.confidence < $1 THEN tm.method || '<' || $1::text
                     ELSE tm.method END AS method,
                count(*) AS torrents
         FROM torrents t
         LEFT JOIN (SELECT DISTINCT ON (torrent_id) torrent_id, category FROM listings
                    ORDER BY torrent_id, trust DESC, created_unix, id) l ON l.torrent_id = t.id
         LEFT JOIN torrent_media tm ON tm.torrent_id = t.id
         GROUP BY 1, 2 ORDER BY 1, 3 DESC, 2",
    )
    .bind(MIN_DISPLAY_CONFIDENCE)
    .fetch_all(pool)
    .await
}

/// How far the matcher is, for the status pages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Progress {
    /// Unix time of the IMDb dataset in use. None: there is none, and with IMDb on the matcher waits.
    pub dataset_at: Option<i64>,
    /// Ids between the follower and the newest torrent: about the number of torrents never looked at.
    pub behind: i64,
    /// Torrents to look at again, now or later.
    pub retries: i64,
}

pub async fn progress(pool: &PgPool) -> sqlx::Result<Progress> {
    let mut conn = pool.acquire().await?;
    let dataset_at = imported_at(&mut conn).await?.map(|t| t.0);
    let (behind, retries) = sqlx::query_as(
        "SELECT greatest(coalesce((SELECT max(id) FROM torrents), 0)
                         - coalesce((SELECT cursor FROM jobs WHERE name = $1), 0), 0),
                (SELECT count(*) FROM enrich_retry WHERE matcher = $2)",
    )
    .bind(FOLLOWER)
    .bind(MATCHER)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Progress {
        dataset_at,
        behind,
        retries,
    })
}

// ---------------------------------------------------------------------------------------------
// Reads for the API
// ---------------------------------------------------------------------------------------------

#[derive(FromRow)]
struct MediaRow {
    id: i64,
    kind: String,
    imdb: Option<Imdb>,
    tmdb_movie: Option<i32>,
    tmdb_tv: Option<i32>,
    mal: Option<i32>,
    anilist: Option<i32>,
    title: String,
    original_title: Option<String>,
    year: Option<i32>,
    end_year: Option<i32>,
    genres: Vec<String>,
    rating: Option<f32>,
    votes: Option<i32>,
    runtime_min: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
    method: String,
    confidence: f32,
}

impl From<MediaRow> for MediaInfo {
    fn from(r: MediaRow) -> Self {
        let id = |v: Option<i32>| v.and_then(|v| u32::try_from(v).ok());
        MediaInfo {
            media_id: r.id,
            kind: r.kind.parse().unwrap_or(MediaKind::Movie),
            title: r.title,
            original_title: r.original_title,
            year: r.year,
            end_year: r.end_year,
            genres: r.genres,
            rating: r.rating,
            votes: id(r.votes),
            runtime_min: r.runtime_min,
            season: r.season,
            episode: r.episode,
            imdb: r.imdb.map(|i| i.to_string()),
            tmdb: match (r.tmdb_movie, r.tmdb_tv) {
                (Some(_), _) => id(r.tmdb_movie).map(|m| (MediaKind::Movie, m)),
                (None, _) => id(r.tmdb_tv).map(|t| (MediaKind::Series, t)),
            },
            mal: id(r.mal),
            anilist: id(r.anilist),
            method: r.method,
            confidence: r.confidence,
            // From `media_extra`: `super::tmdb`.
            overview: None,
            poster: None,
            episode_title: None,
        }
    }
}

/// The title shown for a torrent. None below [`MIN_DISPLAY_CONFIDENCE`].
pub async fn media_for_torrent(pool: &PgPool, torrent_id: i64) -> sqlx::Result<Option<MediaInfo>> {
    let row: Option<MediaRow> = sqlx::query_as(
        "SELECT m.id, m.kind, m.imdb, m.tmdb_movie, m.tmdb_tv, m.mal, m.anilist, m.title,
                m.original_title, m.year, m.end_year, m.genres, m.rating, m.votes, m.runtime_min,
                tm.season, tm.episode, tm.method, tm.confidence
         FROM torrent_media tm JOIN media m ON m.id = tm.media_id
         WHERE tm.torrent_id = $1 AND tm.confidence >= $2",
    )
    .bind(torrent_id)
    .bind(MIN_DISPLAY_CONFIDENCE)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Into::into))
}

/// A title by itself (D44): no season and episode, method empty, confidence 1.
pub async fn media_by_id(pool: &PgPool, id: i64) -> sqlx::Result<Option<MediaInfo>> {
    let row: Option<MediaRow> = sqlx::query_as(
        "SELECT m.id, m.kind, m.imdb, m.tmdb_movie, m.tmdb_tv, m.mal, m.anilist, m.title,
                m.original_title, m.year, m.end_year, m.genres, m.rating, m.votes, m.runtime_min,
                NULL::integer AS season, NULL::integer AS episode, ''::text AS method,
                1::real AS confidence
         FROM media m WHERE m.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Into::into))
}
