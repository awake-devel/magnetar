//! `magnetar-server import --from <old url>`: the one-time copy of a database of Magnetar 2026 into this
//! schema.
//!
//! **The old database is only read.** Its connections are read-only for Postgres itself, and run nothing
//! but `SELECT`, which takes no lock that a running server would wait for. The old server should be
//! stopped all the same: rows that change during the copy are differences in the report.
//!
//! **Phases**, each with its place in `jobs` (`import.*`), in this order because each needs the ones before:
//! 1. [`tables`]: block lists, settings, overrides, saved searches, corrections, relays, scores;
//! 2. [`hub`]: the torrents, with files and seed state;
//! 3. [`events`]: the signed Nostr events, through [`super::nostr::ingest`];
//! 4. the cursors of the relays, which say that everything before them is stored;
//! 5. header probes; 6. the links to titles that the owner made; 7. [`end`]: counters, a new index id,
//!    `VACUUM (ANALYZE)`.
//!
//! A place is saved with the rows or after them, and every insert leaves alone what is there. So the
//! command can be killed at any point and run again, and a run after the last phase only does the check
//! ([`check`]) again.
//!
//! What depends on the program is computed anew: categories, attributes, tags, everything read from an
//! event. The walks `attrs` and `reclassify` are therefore marked done before the first torrent.

mod check;
mod events;
mod hub;
mod tables;

use std::sync::Arc;
use std::time::{Duration, Instant};

use magnetar_core::model::ProbeFile;
use sqlx::types::Json;
use sqlx::{FromRow, PgConnection, PgExecutor, PgPool};
use tokio::sync::watch;

use super::jobs::{Attrs, Jobs, Reclassify};
use super::probes::OldProbe;
use super::run_lock::{self, Holder, Role, RunLock};
use super::{guard, migrate, pools, probes, types::Ts};
use crate::db::errors::error_class;
use crate::dht::screen::{Screen, global_screen};

pub use check::{Compared, Report};

/// The last migration of 2026: the only old schema that is read.
const OLD_VERSION: i64 = 20_261_112_000_000;
/// Torrents per transaction.
pub const BATCH: usize = 1000;
/// Exit code when the check found a difference that nothing explains.
pub const UNEXPLAINED_EXIT: i32 = 3;
/// Said at the end of every run.
pub const PROMISE: &str = "The old database was only read: nothing in it was changed or deleted.";
/// Time between two progress lines.
const SAY: Duration = Duration::from_secs(10);
/// Row in `jobs` for the import as a whole. Finished together with the last phase: until then nothing
/// else may write here ([`guard::import_finished`]).
pub(super) const WHOLE: &str = "import";
const TABLES: &str = "import.tables";
const CURSORS: &str = "import.cursors";
const PROBES: &str = "import.probes";
const MEDIA: &str = "import.media";
const END: &str = "import.end";

#[derive(Clone, Debug)]
pub struct Options {
    /// Rows per transaction, at least 1.
    pub batch: usize,
    /// Pause after each: the throttle.
    pub pause: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            batch: BATCH,
            pause: Duration::ZERO,
        }
    }
}

/// Why nothing was copied.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("--from and DATABASE_URL are the same database.")]
    SameDatabase,
    #[error("--from is not a database of Magnetar 2026.")]
    NotOld,
    #[error(
        "--from is at migration {0}, and only {OLD_VERSION} can be read. If it is older, start the last \
         server of 2026 on it once."
    )]
    OldVersion(i64),
    #[error("the connection to --from is not read-only: a proxy in between drops the setting.")]
    NotReadOnly,
    #[error(
        "the new database does not have the current schema: run \"magnetar-server migrate\" on it."
    )]
    NotMigrated,
    #[error("the new database cannot be used: {0}")]
    New(#[from] guard::Refusal),
    #[error(
        "the new database holds torrents that no import put there. The old database still has yours. \
         Empty the new one, never the old one: docs/DOCKER.md or docs/LINUX.md, \"Started too early\"."
    )]
    Foreign,
    #[error("the new database holds an unfinished or finished import from another old database.")]
    OtherSource,
    #[error("no block list is loaded, so no name can be screened.")]
    NoScreen,
    #[error(transparent)]
    Running(#[from] Holder),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("import refused: {0}")]
    Refused(#[from] Refusal),
    #[error("import: cannot connect to {which}: {error}")]
    Connect {
        which: &'static str,
        error: sqlx::Error,
    },
    /// The class of the error only: its text could quote a name (D53).
    #[error(
        "import stopped in {phase}: {class}. Run the same command again: it goes on where it was."
    )]
    Stopped { phase: &'static str, class: String },
    /// No [`Refusal`]: some batches may be stored.
    #[error(
        "import stopped, because its lock was lost and another program took it: {0} Then run the same \
         command again: it goes on where it was."
    )]
    LockLost(Holder),
}

fn stopped(phase: &'static str) -> impl Fn(sqlx::Error) -> Error {
    move |e| Error::Stopped {
        phase,
        class: error_class(&e),
    }
}

/// What the phases share.
struct Import {
    /// The new database, with silent triggers.
    pool: PgPool,
    opts: Options,
    screen: Arc<dyn Screen>,
    /// Unix time of the first run.
    begun: i64,
}

/// How far a phase is.
#[derive(Clone, Debug, Default)]
struct Place {
    /// Key of the last row done.
    after: Option<String>,
    done: u64,
    /// Keys of rows that Postgres refused.
    refused: Vec<String>,
}

/// Copy what is not copied yet, then compare both databases. `from` is the old one, `to` the new one.
pub async fn run(from: &str, to: &str, opts: Options) -> Result<Report, Error> {
    let connect = |which| move |error| Error::Connect { which, error };
    let mut old = pools::read_only(from).await.map_err(connect("--from"))?;
    let mut new = pools::maintenance(to)
        .await
        .map_err(connect("DATABASE_URL"))?;
    let source = compatible(&mut old, &mut new).await?;
    drop(new);
    let screen = global_screen().ok_or(Refusal::NoScreen)?;
    let mut lock = match RunLock::take(to, Role::Import).await {
        Ok(lock) => lock,
        Err(run_lock::Error::Held(holder)) => return Err(Refusal::Running(holder).into()),
        Err(run_lock::Error::Db(e)) => return Err(stopped("the lock")(e)),
    };
    let work = async {
        let pool = pools::import(to).await.map_err(connect("DATABASE_URL"))?;
        let begun = begin(&pool, &source).await?;
        let imp = Import {
            pool,
            opts,
            screen,
            begun,
        };
        imp.copy(&mut old).await?;
        check::run(&imp, &mut old)
            .await
            .map_err(stopped("the check"))
    };
    tokio::select! {
        r = work => r,
        holder = lock.hold() => Err(Error::LockLost(holder)),
    }
}

/// Ok: the old database is one of 2026, the new one another and up to date. Returns the identity of the
/// old one.
async fn compatible(old: &mut PgConnection, new: &mut PgConnection) -> Result<String, Error> {
    // Two addresses can lead to one server. Schemas count, because tests have both sides in one database.
    async fn identity(conn: &mut PgConnection) -> sqlx::Result<(String, bool)> {
        sqlx::query_as(
            "SELECT concat_ws(' ', pg_postmaster_start_time(),
                        (SELECT oid FROM pg_database WHERE datname = current_database()),
                        current_schema()::regnamespace::oid),
                    current_setting('transaction_read_only') = 'on'",
        )
        .fetch_one(conn)
        .await
    }
    let failed = stopped("the first look");
    let (a, read_only) = identity(old).await.map_err(&failed)?;
    let (b, _) = identity(new).await.map_err(&failed)?;
    if a == b {
        return Err(Refusal::SameDatabase.into());
    }
    if !read_only {
        return Err(Refusal::NotReadOnly.into());
    }
    match guard::version_of_2026(old).await.map_err(&failed)? {
        None => return Err(Refusal::NotOld.into()),
        Some(v) if v != OLD_VERSION => return Err(Refusal::OldVersion(v).into()),
        Some(_) => {}
    }
    guard::check(new, &migrate::SCHEMA)
        .await
        .map_err(&failed)?
        .map_err(Refusal::New)?;
    let missing = migrate::pending(new).await.map_err(&failed)?;
    if missing > 0 {
        return Err(Refusal::NotMigrated.into());
    }
    // Made by a migration of 2026, one per database.
    let id: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'search.index_id'")
            .fetch_optional(&mut *old)
            .await
            .map_err(&failed)?;
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()
             AND pid <> pg_backend_pid() AND backend_type = 'client backend'",
    )
    .fetch_one(old)
    .await
    .map_err(&failed)?;
    if others > 0 {
        tracing::warn!(
            "import: {others} other connections to the old database: stop the old server, or what it \
             writes now will be a difference in the report"
        );
    }
    Ok(id.unwrap_or_default())
}

/// Start the import, or go on with it. Returns the Unix time of its first run.
async fn begin(pool: &PgPool, source: &str) -> Result<i64, Error> {
    let failed = stopped("the first look");
    let row: Option<(String, i64, Ts)> =
        sqlx::query_as("SELECT detail->>'source', cursor, started_at FROM jobs WHERE name = $1")
            .bind(WHOLE)
            .fetch_optional(pool)
            .await
            .map_err(&failed)?;
    if row.as_ref().is_some_and(|(s, ..)| s != source) {
        return Err(Refusal::OtherSource.into());
    }
    let last = row.as_ref().map_or(0, |(_, last, _)| *last);
    // A kill between a page of events and its place leaves at most one page, all from listings.
    let foreign: bool = sqlx::query_scalar(
        "SELECT count(*) > CASE WHEN EXISTS (SELECT 1 FROM jobs WHERE name = $2
                                             AND finished_at IS NULL) THEN $3 ELSE 0 END
             OR bool_or(fetched_at IS NOT NULL) IS TRUE
         FROM (SELECT fetched_at FROM torrents WHERE id > $1 LIMIT $3 + 1) t",
    )
    .bind(last)
    .bind(events::NAME)
    .bind(magnetar_core::ingest::PAGE_EVENTS as i64)
    .fetch_one(pool)
    .await
    .map_err(&failed)?;
    if foreign {
        return Err(Refusal::Foreign.into());
    }
    if let Some((_, _, begun)) = row {
        return Ok(begun.0);
    }
    let begun: Ts = sqlx::query_scalar(
        "INSERT INTO jobs (name, version, started_at, detail)
         VALUES ($1, 1, now(), jsonb_build_object('source', $2::text)) RETURNING started_at",
    )
    .bind(WHOLE)
    .bind(source)
    .fetch_one(pool)
    .await
    .map_err(&failed)?;
    Ok(begun.0)
}

impl Import {
    async fn copy(&self, old: &mut PgConnection) -> Result<(), Error> {
        self.nothing_to_walk().await.map_err(stopped("the walks"))?;
        self.tables(old, TABLES, tables::FIRST)
            .await
            .map_err(stopped(TABLES))?;
        hub::run(self, old).await.map_err(stopped(hub::NAME))?;
        events::run(self, old)
            .await
            .map_err(stopped(events::NAME))?;
        self.tables(old, CURSORS, std::slice::from_ref(&tables::CURSORS))
            .await
            .map_err(stopped(CURSORS))?;
        self.probes(old).await.map_err(stopped(PROBES))?;
        self.titles(old).await.map_err(stopped(MEDIA))?;
        self.end(old).await.map_err(stopped(END))
    }

    /// Where a phase is. None: it is finished.
    async fn place(&self, name: &str) -> sqlx::Result<Option<Place>> {
        #[derive(FromRow)]
        struct Row {
            cursor: i64,
            after: Option<String>,
            refused: Option<Json<Vec<String>>>,
            finished: bool,
        }
        let row: Option<Row> = sqlx::query_as(
            "SELECT cursor, detail->>'after' AS after, detail->'refused' AS refused,
                    finished_at IS NOT NULL AS finished
             FROM jobs WHERE name = $1",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            // Its row says that the phase began.
            self.save(&self.pool, name, &Place::default()).await?;
            return Ok(Some(Place::default()));
        };
        Ok((!row.finished).then(|| Place {
            after: row.after,
            done: row.cursor.unsigned_abs(),
            refused: row.refused.map(|r| r.0).unwrap_or_default(),
        }))
    }

    /// Keep the place of a phase, and the last torrent that is the import's own ([`begin`]).
    async fn save(&self, ex: impl PgExecutor<'_>, name: &str, place: &Place) -> sqlx::Result<()> {
        sqlx::query(
            "WITH whole AS (
                 UPDATE jobs SET updated_at = now(),
                     cursor = (SELECT coalesce(max(id), 0) FROM torrents) WHERE name = $1
             )
             INSERT INTO jobs (name, version, cursor, started_at, detail)
             VALUES ($2, 1, $3, now(), jsonb_build_object('after', $4::text, 'refused', $5::jsonb))
             ON CONFLICT (name) DO UPDATE SET cursor = EXCLUDED.cursor, detail = EXCLUDED.detail,
                 updated_at = now()",
        )
        .bind(WHOLE)
        .bind(name)
        .bind(i64::try_from(place.done).unwrap_or(i64::MAX))
        .bind(&place.after)
        .bind(Json(&place.refused))
        .execute(ex)
        .await?;
        Ok(())
    }

    async fn finish(&self, pool: &PgPool, name: &str, place: &Place) -> sqlx::Result<()> {
        let mut tx = pool.begin().await?;
        self.save(&mut *tx, name, place).await?;
        let done: &[&str] = if name == END { &[END, WHOLE] } else { &[name] };
        sqlx::query("UPDATE jobs SET finished_at = now() WHERE name = ANY ($1)")
            .bind(done)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        tracing::info!("import: {name} is complete");
        Ok(())
    }

    /// Rows that a phase could not store, by key.
    async fn refused(&self, name: &str) -> sqlx::Result<Vec<String>> {
        let rows: Option<Json<Vec<String>>> =
            sqlx::query_scalar("SELECT detail->'refused' FROM jobs WHERE name = $1")
                .bind(name)
                .fetch_one(&self.pool)
                .await?;
        Ok(rows.map(|r| r.0).unwrap_or_default())
    }

    async fn pause(&self) {
        if !self.opts.pause.is_zero() {
            tokio::time::sleep(self.opts.pause).await;
        }
    }

    /// Run the walks over torrents while there is none: they are then done for the versions of this
    /// program, by which every row is about to be written.
    async fn nothing_to_walk(&self) -> sqlx::Result<()> {
        let empty: bool = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM torrents)")
            .fetch_one(&self.pool)
            .await?;
        if empty {
            let jobs = Jobs::new(self.pool.clone(), watch::channel(false).1);
            jobs.run(&mut Attrs::default()).await?;
            jobs.run(&mut Reclassify::new(self.screen.clone())).await?;
        }
        Ok(())
    }

    /// A phase of small tables. An interrupted one starts at its first table again.
    async fn tables(
        &self,
        old: &mut PgConnection,
        name: &str,
        all: &[tables::Table],
    ) -> sqlx::Result<()> {
        let Some(mut place) = self.place(name).await? else {
            return Ok(());
        };
        place.done = 0;
        for table in all {
            let read = tables::copy(old, &self.pool, table, self.opts.batch).await?;
            tracing::info!("import: {}: {read} rows", table.name);
            place.done += read;
            place.after = Some(table.name.into());
            self.save(&self.pool, name, &place).await?;
            self.pause().await;
        }
        self.finish(&self.pool, name, &place).await
    }

    async fn titles(&self, old: &mut PgConnection) -> sqlx::Result<()> {
        // Not after the phase: then the matchers may have given out ids.
        if self.place(MEDIA).await?.is_some() {
            tables::reserve_title_ids(old, &self.pool).await?;
        }
        self.tables(old, MEDIA, tables::MEDIA).await
    }

    async fn probes(&self, old: &mut PgConnection) -> sqlx::Result<()> {
        let Some(mut place) = self.place(PROBES).await? else {
            return Ok(());
        };
        let all: i64 = sqlx::query_scalar("SELECT count(*) FROM probe_attrs")
            .fetch_one(&mut *old)
            .await?;
        let mut progress = Progress::new(
            "header probes",
            usize::try_from(all).unwrap_or(0),
            usize::try_from(place.done).unwrap_or(0),
        );
        loop {
            let rows: Vec<ProbeRow> = sqlx::query_as(PROBE_ROWS)
                .bind(place.after.as_deref().unwrap_or_default())
                .bind(i64::try_from(self.opts.batch).unwrap_or(i64::MAX))
                .fetch_all(&mut *old)
                .await?;
            let Some(last) = rows.last() else { break };
            place.after = Some(last.infohash.clone());
            place.done += rows.len() as u64;
            let good: Vec<OldProbe> = rows.iter().filter_map(ProbeRow::renew).collect();
            let mut tx = self.pool.begin().await?;
            probes::insert_old(&mut tx, &good).await?;
            self.save(&mut *tx, PROBES, &place).await?;
            tx.commit().await?;
            progress.add(rows.len());
            self.pause().await;
        }
        self.finish(&self.pool, PROBES, &place).await
    }

    /// Counters, the identity of the database, statistics.
    async fn end(&self, old: &mut PgConnection) -> sqlx::Result<()> {
        let Some(place) = self.place(END).await? else {
            return Ok(());
        };
        let seen: Vec<(i16, i64)> =
            sqlx::query_as("SELECT via, count(*) FROM dht_seen GROUP BY via")
                .fetch_all(old)
                .await?;
        let mut tx = self.pool.begin().await?;
        // The new identity makes the index a full build, and the matchers see every torrent from the
        // first: what the triggers and the ingest queued is not needed.
        sqlx::query("TRUNCATE search_changes, counter_deltas, enrich_retry")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE app_state SET doc = to_jsonb(gen_random_uuid()::text), updated_at = now()
             WHERE key = 'search_index_id'",
        )
        .execute(&mut *tx)
        .await?;
        // The scores were computed by another program: compute them again.
        sqlx::query(
            "UPDATE app_state SET updated_at = now(), num = 1 + greatest(num,
                 (SELECT max(graph_version) FROM trust_cache)) WHERE key = 'graph_version'",
        )
        .execute(&mut *tx)
        .await?;
        // What was seen on a route: what is stored from it, and what the old server still remembers.
        sqlx::query(
            "WITH stored AS (
                 SELECT discovered_via AS via, count(*) AS n FROM torrents
                 WHERE fetched_at IS NOT NULL GROUP BY 1
             ), seen AS (
                 SELECT (ARRAY['sample', 'announce', 'get_peers'])[u.via + 1] AS via, u.n
                 FROM unnest($1, $2) AS u(via, n)
             ), all_of AS (
                 SELECT 'torrents' AS metric, count(*) AS total FROM torrents
                 UNION ALL SELECT 'relays_discovered', count(*) FROM relays
                 UNION ALL SELECT 'dht_stored_' || via, n FROM stored
                 UNION ALL SELECT 'dht_seen_' || via, sum(n)::bigint
                 FROM (SELECT * FROM stored UNION ALL SELECT * FROM seen WHERE via IS NOT NULL) r
                 GROUP BY via
             )
             INSERT INTO counters (metric, total) SELECT metric, total FROM all_of ORDER BY metric
             ON CONFLICT (metric) DO UPDATE SET total = EXCLUDED.total",
        )
        .bind(seen.iter().map(|(via, _)| *via).collect::<Vec<_>>())
        .bind(seen.iter().map(|(_, n)| *n).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        // Table by table: without names it would be the whole database, other schemas included.
        let all: Vec<String> = sqlx::query_scalar(
            "SELECT format('%I.%I', current_schema(), relname) FROM pg_class
             WHERE relnamespace = current_schema()::regnamespace AND relkind = 'r' ORDER BY relname",
        )
        .fetch_all(&self.pool)
        .await?;
        tracing::info!("import: VACUUM (ANALYZE) of {} tables", all.len());
        for table in all {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("VACUUM (ANALYZE) {table}")))
                .execute(&self.pool)
                .await?;
        }
        self.finish(&self.pool, END, &place).await
    }
}

#[derive(FromRow)]
struct ProbeRow {
    infohash: String,
    probe_version: i16,
    probed_at: i64,
    supplied_by: Option<String>,
    status: String,
    files_probed: i16,
    files_verified: i16,
    bytes_in: i32,
    files: Json<serde_json::Value>,
}

const PROBE_ROWS: &str = "
SELECT p.infohash, p.probe_version, p.probed_at, p.supplied_by, p.status, p.files_probed,
       p.files_verified, p.bytes_in, coalesce(f.files, '[]') AS files
FROM probe_attrs p LEFT JOIN probe_files f ON f.infohash = p.infohash
WHERE p.infohash > $1 ORDER BY p.infohash LIMIT $2";

impl ProbeRow {
    /// None: the files are not what a probe writes.
    fn renew(&self) -> Option<OldProbe> {
        let files: Vec<ProbeFile> = serde_json::from_value(self.files.0.clone()).ok()?;
        let probed = self.files_probed.max(0);
        Some(OldProbe {
            infohash: hub::lower_hex(&self.infohash)?,
            probed: self.probed_at.clamp(0, 4_102_444_800),
            bytes_in: self.bytes_in.max(0),
            version: self.probe_version,
            files_probed: probed,
            files_verified: self.files_verified.clamp(0, probed),
            status: self.status.clone(),
            supplied_by: (self.supplied_by.clone()).filter(|w| (1..=32).contains(&w.len())),
            files,
        })
    }
}

/// Lines in the log about a long phase.
struct Progress {
    what: &'static str,
    all: usize,
    done: usize,
    since: usize,
    started: Instant,
    said: Instant,
}

impl Progress {
    fn new(what: &'static str, all: usize, done: usize) -> Self {
        if done > 0 {
            tracing::info!("import: going on at {what} {done} of {all}");
        } else {
            tracing::info!("import: {all} {what}");
        }
        Self {
            what,
            all,
            done,
            since: done,
            started: Instant::now(),
            said: Instant::now(),
        }
    }

    fn add(&mut self, n: usize) {
        self.done += n;
        if self.said.elapsed() < SAY && self.done < self.all {
            return;
        }
        self.said = Instant::now();
        let secs = self.started.elapsed().as_secs_f64().max(0.001);
        let rate = (self.done - self.since) as f64 / secs;
        let left = self.all.saturating_sub(self.done) as f64 / rate.max(0.001);
        tracing::info!(
            "import: {} {} of {} ({:.0} %), {rate:.0}/s, {:.0} min left",
            self.what,
            self.done,
            self.all,
            100.0 * self.done as f64 / self.all.max(1) as f64,
            left / 60.0
        );
    }
}
