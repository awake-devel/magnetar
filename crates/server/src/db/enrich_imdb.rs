//! IMDb datasets: import into logged `*_new` tables on a maintenance connection, then a swap of names
//! that leaves checks, index names and comments as they were. And the reads of the title matcher.
//!
//! The files, their conditional download and their parsing are [`crate::enrich::imdb`]'s. The tables
//! are logged (rule 26): a crash of Postgres does not empty them. They can still be empty (truncated
//! by hand, left out of a backup); then [`imported_at`] says so and [`refresh`] imports again even
//! when no file changed.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use magnetar_core::enrich::imdb_match::{Candidate, NameSource, TitleType};
use sqlx::{Connection, FromRow, PgConnection, PgPool};
use tokio::sync::mpsc;

use super::pools;
use super::types::Ts;
use crate::enrich::imdb::{
    AKAS, BASICS, DOWNLOAD_TIMEOUT, EPISODE, Fetched, ImdbConfig, ImportReport, RATINGS, Sink,
    copy_from, fetch, find_episode, produce_akas, produce_basics, produce_episodes, read_ratings,
};
use crate::media_lock;

/// First key of the advisory lock held during an import ("imdb"); the second is the oid of
/// `imdb_datasets`, the one table of the four that is never replaced.
const IMPORT_LOCK: i32 = 0x696d_6462;
/// The swap gives up a lock it does not get within 5 s (rule 27), because the readers queue behind
/// it, and tries again: the import before it took minutes.
const SWAP_TRIES: u32 = 60;
const SWAP_PAUSE: Duration = Duration::from_secs(2);

/// A new dataset from the local files: the four tables are replaced as a whole. `url`: the database.
pub async fn import(
    url: &str,
    cfg: &ImdbConfig,
    versions: &[Fetched],
) -> anyhow::Result<ImportReport> {
    let mut conn = pools::maintenance(url).await?;
    // Of the session: it ends with the connection, also when the import is cancelled.
    let got: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_lock($1, 'imdb_datasets'::regclass::oid::int4)")
            .bind(IMPORT_LOCK)
            .fetch_one(&mut conn)
            .await?;
    if !got {
        bail!("another IMDb import is running");
    }
    let res = load_and_swap(url, &mut conn, cfg, versions).await;
    if res.is_err() {
        let _ = sqlx::raw_sql(DROP_STAGING).execute(&mut conn).await;
    }
    // Waits for the server side, so that a next import finds the lock free.
    let _ = conn.close().await;
    res
}

const DROP_STAGING: &str =
    "DROP TABLE IF EXISTS imdb_titles_new, imdb_names_new, imdb_episodes_new";

const CREATE_STAGING: &str = "
    CREATE TABLE imdb_titles_new
        (LIKE imdb_titles INCLUDING DEFAULTS INCLUDING CONSTRAINTS INCLUDING COMMENTS);
    CREATE TABLE imdb_names_new
        (LIKE imdb_names INCLUDING DEFAULTS INCLUDING CONSTRAINTS INCLUDING COMMENTS);
    CREATE TABLE imdb_episodes_new
        (LIKE imdb_episodes INCLUDING DEFAULTS INCLUDING CONSTRAINTS INCLUDING COMMENTS);";

/// The columns in the order the files are written, which is not that of the tables.
const TITLES: &str = "imdb_titles_new (id, title_type, title, original_title, year, end_year, \
                      runtime_min, genres, rating, votes)";
const NAMES: &str = "imdb_names_new (norm, id, source)";
const EPISODES: &str = "imdb_episodes_new (bucket, data)";

const INDEX_STAGING: &str = "
    ALTER TABLE imdb_titles_new ADD CONSTRAINT imdb_titles_new_pkey PRIMARY KEY (id);
    ALTER TABLE imdb_episodes_new ADD CONSTRAINT imdb_episodes_new_pkey PRIMARY KEY (bucket);
    CREATE INDEX imdb_names_new_norm_idx ON imdb_names_new (norm);
    CREATE INDEX imdb_names_new_trgm_idx ON imdb_names_new USING gin (norm gin_trgm_ops);
    ANALYZE imdb_titles_new;
    ANALYZE imdb_names_new;
    ANALYZE imdb_episodes_new;";

/// Names first, as the matcher reads them (`imdb_names JOIN imdb_titles`): the other order can
/// deadlock with it. `LIKE` copies the comments of columns only, so those of tables and plain indexes
/// are read before the drop.
const SWAP: &str = r"
    LOCK TABLE imdb_names, imdb_titles, imdb_episodes IN ACCESS EXCLUSIVE MODE;
    DO $$
    DECLARE t text; c text;
    BEGIN
        FOREACH t IN ARRAY ARRAY['imdb_titles', 'imdb_names', 'imdb_episodes',
                                 'imdb_names_norm_idx', 'imdb_names_trgm_idx'] LOOP
            c := obj_description(t::regclass, 'pg_class');
            IF t LIKE '%\_idx' THEN
                EXECUTE format('COMMENT ON INDEX %I IS %L',
                               replace(t, 'imdb_names_', 'imdb_names_new_'), c);
            ELSE
                EXECUTE format('COMMENT ON TABLE %I IS %L', t || '_new', c);
            END IF;
        END LOOP;
    END $$;
    DROP TABLE imdb_titles, imdb_names, imdb_episodes;
    ALTER TABLE imdb_titles_new RENAME TO imdb_titles;
    ALTER TABLE imdb_names_new RENAME TO imdb_names;
    ALTER TABLE imdb_episodes_new RENAME TO imdb_episodes;
    ALTER TABLE imdb_titles RENAME CONSTRAINT imdb_titles_new_pkey TO imdb_titles_pkey;
    ALTER TABLE imdb_episodes RENAME CONSTRAINT imdb_episodes_new_pkey TO imdb_episodes_pkey;
    ALTER INDEX imdb_names_new_norm_idx RENAME TO imdb_names_norm_idx;
    ALTER INDEX imdb_names_new_trgm_idx RENAME TO imdb_names_trgm_idx;";

/// Rows written by the import thread.
struct Produced {
    titles: u64,
    names: u64,
    episodes: u64,
    akas: u64,
}

/// Titles and names come out of one file together, so two connections copy them at the same time;
/// the episodes follow on the first.
async fn load_and_swap(
    url: &str,
    conn: &mut PgConnection,
    cfg: &ImdbConfig,
    versions: &[Fetched],
) -> anyhow::Result<ImportReport> {
    let started = Instant::now();
    sqlx::raw_sql(DROP_STAGING).execute(&mut *conn).await?;
    sqlx::raw_sql(CREATE_STAGING).execute(&mut *conn).await?;
    let mut names_conn = pools::maintenance(url).await?;

    let (titles_tx, titles_rx) = mpsc::channel::<Vec<u8>>(8);
    let (names_tx, names_rx) = mpsc::channel::<Vec<u8>>(8);
    let (episodes_tx, episodes_rx) = mpsc::channel::<Vec<u8>>(8);
    let (basics, ratings) = (cfg.path(BASICS), cfg.path(RATINGS));
    let episode = cfg.path(EPISODE);
    let akas = cfg.akas.then(|| cfg.path(AKAS));
    let producer = tokio::task::spawn_blocking(move || -> anyhow::Result<Produced> {
        let ratings = read_ratings(&ratings)?;
        let mut titles = Sink::new(titles_tx);
        let mut names = Sink::new(names_tx);
        let kept = produce_basics(&basics, &ratings, &mut titles, &mut names)?;
        drop(ratings);
        let titles = titles.finish()?;
        let own_names = names.rows;
        if let Some(akas) = akas {
            produce_akas(&akas, &kept, &mut names)?;
        }
        let akas = names.rows - own_names;
        let names = names.finish()?;
        let mut out = Sink::new(episodes_tx);
        let episodes = produce_episodes(&episode, &kept, &mut out)?;
        out.finish()?;
        Ok(Produced {
            titles,
            names,
            episodes,
            akas,
        })
    });
    let (titles, names) = tokio::join!(
        copy_from(&mut *conn, TITLES, titles_rx),
        copy_from(&mut names_conn, NAMES, names_rx),
    );
    let _ = names_conn.close().await;
    let episodes = copy_from(&mut *conn, EPISODES, episodes_rx).await;
    // A COPY that fails stops the thread, whose own error would only say that it was stopped.
    let made = producer.await.context("import thread");
    let copied = (titles?, names?);
    episodes?;
    let made = made??;
    if copied != (made.titles, made.names) {
        bail!(
            "COPY row counts differ: produced {}/{}, copied {}/{}",
            made.titles,
            made.names,
            copied.0,
            copied.1
        );
    }
    if made.titles < cfg.min_titles {
        bail!(
            "title.basics gave only {} titles; refusing to replace the dataset",
            made.titles
        );
    }
    tracing::info!(
        "imdb: copied {} titles, {} names ({} akas), {} episodes in {} s; indexing",
        made.titles,
        made.names,
        made.akas,
        made.episodes,
        started.elapsed().as_secs()
    );
    sqlx::raw_sql(INDEX_STAGING).execute(&mut *conn).await?;

    let mut tries = 1;
    let media_refreshed = loop {
        match swap(conn, versions, &made).await {
            Err(e) if tries < SWAP_TRIES && is_lock_conflict(&e) => {
                tracing::warn!("imdb: the new dataset waits for a lock, try {tries}");
                tries += 1;
                tokio::time::sleep(SWAP_PAUSE).await;
            }
            r => break r?,
        }
    };

    let db_bytes: i64 = sqlx::query_scalar(
        "SELECT (pg_total_relation_size('imdb_titles') + pg_total_relation_size('imdb_names')
                 + pg_total_relation_size('imdb_episodes'))::bigint",
    )
    .fetch_one(&mut *conn)
    .await?;
    let report = ImportReport {
        titles: made.titles,
        names: made.names,
        episodes: made.episodes,
        akas: made.akas,
        media_refreshed,
        seconds: started.elapsed().as_secs_f64(),
        db_bytes,
    };
    tracing::info!("imdb: import done: {report:?}");
    Ok(report)
}

/// Lock timeout or deadlock: nothing was changed, and the same transaction can succeed later.
fn is_lock_conflict(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == "55P03" || c == "40P01")
}

/// One transaction: a matcher sees the old dataset with the old `imported_at`, or both new. The
/// media lock comes before the table locks, because a batch of links that holds it reads the tables.
/// Returns the refreshed rows of `media`.
async fn swap(conn: &mut PgConnection, versions: &[Fetched], made: &Produced) -> sqlx::Result<u64> {
    let mut tx = conn.begin().await?;
    media_lock::lock(&mut tx).await?;
    let refreshed = refresh_media(&mut tx).await?;
    let col = |f: fn(&Fetched, &Produced) -> i64| -> Vec<i64> {
        versions.iter().map(|v| f(v, made)).collect()
    };
    sqlx::query("DELETE FROM imdb_datasets")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO imdb_datasets (name, last_modified, bytes, rows)
         SELECT * FROM unnest($1::text[], $2::text[], $3::bigint[], $4::bigint[])",
    )
    .bind(versions.iter().map(|v| v.name.clone()).collect::<Vec<_>>())
    .bind(
        versions
            .iter()
            .map(|v| v.version.clone())
            .collect::<Vec<_>>(),
    )
    .bind(col(|v, _| i64::try_from(v.bytes).unwrap_or(i64::MAX)))
    .bind(col(|v, m| {
        let rows = match v.name.as_str() {
            BASICS => m.titles,
            EPISODE => m.episodes,
            AKAS => m.akas,
            _ => 0,
        };
        i64::try_from(rows).unwrap_or(i64::MAX)
    }))
    .execute(&mut *tx)
    .await?;
    // Last: from here on the readers wait.
    sqlx::raw_sql(SWAP).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(refreshed)
}

/// Fresh IMDb fields for the rows of `media` where they differ. Rows of kind `anime` with an anime id
/// are the anime matcher's: it writes the same columns from its own dataset.
async fn refresh_media(conn: &mut PgConnection) -> sqlx::Result<u64> {
    let r = sqlx::query(
        "UPDATE media m SET title = t.title, original_title = t.original_title,
                year = t.year, end_year = t.end_year, genres = t.genres, rating = t.rating,
                votes = t.votes, runtime_min = t.runtime_min,
                kind = CASE WHEN m.kind = 'anime' THEN m.kind
                            WHEN t.title_type IN (4, 5) THEN 'series' ELSE 'movie' END,
                updated_at = now()
         FROM imdb_titles_new t
         WHERE m.imdb = t.id
           AND NOT (m.kind = 'anime' AND num_nonnulls(m.mal, m.anilist, m.anidb) > 0)
           AND (m.title, m.original_title, m.year, m.end_year, m.genres, m.rating, m.votes,
                m.runtime_min)
               IS DISTINCT FROM
               (t.title, t.original_title, t.year::int, t.end_year::int, t.genres, t.rating,
                t.votes, t.runtime_min)",
    )
    .execute(conn)
    .await?;
    Ok(r.rows_affected())
}

/// When the dataset in the tables was imported. None: there is none, or it is gone while
/// `imdb_datasets` still names it.
pub async fn imported_at(conn: &mut PgConnection) -> sqlx::Result<Option<Ts>> {
    sqlx::query_scalar(
        "SELECT max(imported_at) FROM imdb_datasets HAVING EXISTS (SELECT 1 FROM imdb_titles)",
    )
    .fetch_optional(conn)
    .await
    .map(Option::flatten)
}

/// Download what changed, and import when a file or the akas setting changed, or when the tables are
/// empty. None: nothing had to be imported.
pub async fn refresh(
    pool: &PgPool,
    url: &str,
    cfg: &ImdbConfig,
    force: bool,
) -> anyhow::Result<Option<ImportReport>> {
    let client = magnetar_core::http::client(DOWNLOAD_TIMEOUT)?;
    let mut files = Vec::new();
    for name in cfg.datasets() {
        files.push(fetch(&client, cfg, name).await?);
    }
    let stored: HashMap<String, Option<String>> = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT name, last_modified FROM imdb_datasets",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let same = stored.len() == files.len()
        && files
            .iter()
            .all(|f| stored.get(&f.name) == Some(&Some(f.version.clone())));
    if same && !force && imported_at(&mut *pool.acquire().await?).await?.is_some() {
        tracing::info!("imdb: datasets unchanged");
        return Ok(None);
    }
    import(url, cfg, &files).await.map(Some)
}

// ---------------------------------------------------------------------------------------------
// Reads of the title matcher
// ---------------------------------------------------------------------------------------------

#[derive(FromRow)]
struct CandidateRow {
    /// The name that was asked for.
    key: String,
    source: i16,
    id: i32,
    title_type: i16,
    year: Option<i16>,
    end_year: Option<i16>,
    votes: i32,
    sim: f32,
}

impl CandidateRow {
    /// None: a title type this program does not know. `main_title` is the caller's to set.
    fn candidate(&self) -> Option<Candidate> {
        Some(Candidate {
            id: u32::try_from(self.id).ok()?,
            title_type: TitleType::from_code(self.title_type)?,
            year: self.year.map(i32::from),
            end_year: self.end_year.map(i32::from),
            votes: u32::try_from(self.votes).unwrap_or(0),
            source: NameSource::from_code(self.source),
            main_title: false,
        })
    }
}

/// Titles that have one of these normalised names, by name.
pub async fn candidates(
    pool: &PgPool,
    keys: &[String],
) -> sqlx::Result<HashMap<String, Vec<Candidate>>> {
    let mut out: HashMap<String, Vec<Candidate>> = HashMap::new();
    if keys.is_empty() {
        return Ok(out);
    }
    let rows: Vec<CandidateRow> = sqlx::query_as(
        "SELECT n.norm AS key, n.source, t.id, t.title_type, t.year, t.end_year, t.votes,
                1::real AS sim
         FROM imdb_names n JOIN imdb_titles t ON t.id = n.id
         WHERE n.norm = ANY($1)",
    )
    .bind(keys)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let Some(c) = r.candidate() else { continue };
        let list = out.entry(r.key).or_default();
        // One entry per title and name: primary beats original beats aka.
        match list.iter_mut().find(|x| x.id == c.id) {
            Some(x) if (c.source as i16) < (x.source as i16) => *x = c,
            Some(_) => {}
            None => list.push(c),
        }
    }
    Ok(out)
}

/// Settings of the transaction of [`FUZZY`]; `$1`: the similarity from which a name is a candidate.
/// Postgres does not see the names that are asked for and expects one of ours in a hundred to be like
/// each of them, so on its own it reads all of `imdb_titles` per name to join them.
pub const FUZZY_SETTINGS: &str = "
    SELECT set_config('pg_trgm.similarity_threshold', $1, true),
           set_config('enable_hashjoin', 'off', true), set_config('enable_mergejoin', 'off', true)";

/// The 20 most similar titles of each name in `$1`.
pub const FUZZY: &str = "
    SELECT k.key, c.* FROM (SELECT DISTINCT unnest($1::text[]) AS key) k
    CROSS JOIN LATERAL (
        SELECT n.source, t.id, t.title_type, t.year, t.end_year, t.votes,
               similarity(n.norm, k.key) AS sim
        FROM imdb_names n JOIN imdb_titles t ON t.id = n.id
        WHERE n.norm % k.key
        ORDER BY sim DESC, t.votes DESC LIMIT 20
    ) c
    ORDER BY k.key, c.sim DESC, c.votes DESC";

/// The 20 most similar titles (pg_trgm) of each name, from `min_sim` up, best first.
pub async fn fuzzy_candidates(
    pool: &PgPool,
    keys: &[String],
    min_sim: f32,
) -> sqlx::Result<HashMap<String, Vec<(Candidate, f32)>>> {
    let mut out: HashMap<String, Vec<(Candidate, f32)>> = HashMap::new();
    if keys.is_empty() {
        return Ok(out);
    }
    let mut tx = pool.begin().await?;
    sqlx::query(FUZZY_SETTINGS)
        .bind(min_sim.to_string())
        .execute(&mut *tx)
        .await?;
    let rows: Vec<CandidateRow> = sqlx::query_as(FUZZY).bind(keys).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    for r in rows {
        let Some(mut c) = r.candidate() else { continue };
        c.main_title = true;
        out.entry(r.key).or_default().push((c, r.sim));
    }
    Ok(out)
}

/// One title, for a row of `media`.
#[derive(Clone, Debug, FromRow)]
pub struct TitleRow {
    pub id: i32,
    pub title_type: i16,
    pub title: String,
    pub original_title: Option<String>,
    pub year: Option<i16>,
    pub end_year: Option<i16>,
    pub runtime_min: Option<i32>,
    pub genres: Vec<String>,
    pub rating: Option<f32>,
    pub votes: i32,
}

const TITLE: &str = "SELECT id, title_type, title, original_title, year, end_year, runtime_min,
                            genres, rating, votes
                     FROM imdb_titles WHERE id = $1";

/// A title by its number. An episode gives its series, with season and episode.
pub async fn resolve_title(
    conn: &mut PgConnection,
    id: i32,
) -> sqlx::Result<Option<(TitleRow, Option<i32>, Option<i32>)>> {
    let row: Option<TitleRow> = sqlx::query_as(TITLE)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(r) = row {
        return Ok(Some((r, None, None)));
    }
    let Ok(uid) = u32::try_from(id) else {
        return Ok(None);
    };
    let bucket: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT data FROM imdb_episodes WHERE bucket = $1")
            .bind(id >> 8)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((series, season, episode)) = bucket.and_then(|d| find_episode(&d, uid)) else {
        return Ok(None);
    };
    let Ok(series) = i32::try_from(series) else {
        return Ok(None);
    };
    let row: Option<TitleRow> = sqlx::query_as(TITLE)
        .bind(series)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.map(|r| (r, season, episode)))
}
