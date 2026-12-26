//! Background work over ids, with its place in `jobs`: walks and followers.
//!
//! A **walk** ([`Walk`], run by [`Jobs`]) goes once over what existed when it started, then never
//! again until its version or its input changes. Newer rows were written by the current code. A
//! finished walk costs one read at start (BOOT-1, READ-4). Here: [`Attrs`] and [`Reclassify`]; the
//! other lanes implement [`Walk`] for `probe.fill`, `enrich.anime.walk` and `dht_seen.prune`.
//!
//! A **follower** ([`follow`], [`passed`]) sees every new torrent once and never ends.
//!
//! Both keep their place after the work is committed, so a crash repeats at most one batch: the work
//! must bear being done twice.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use magnetar_core::classify::CLASSIFIER_VERSION;
use magnetar_core::release::PARSER_VERSION;
use sqlx::types::chrono::{DateTime, Utc};
use sqlx::{FromRow, PgConnection, PgPool};
use tokio::sync::{Mutex, watch};

use super::torrents::{self, Reclassified};
use super::types::Ts;
use crate::daemons::stop_requested;
use crate::db::errors::error_class;
use crate::dht::screen::Screen;

/// Pause after a step: the walks share Postgres with the crawl and the API.
pub const PAUSE: Duration = Duration::from_millis(20);
/// Wait before a walk that failed goes on (Postgres restarting, …).
pub const RETRY_PAUSE: Duration = Duration::from_secs(300);
/// Torrents per step of [`Attrs`] and [`Reclassify`].
const BATCH: i64 = 500;

// ---------------------------------------------------------------------------------------------
// Walks
// ---------------------------------------------------------------------------------------------

/// What a walk is, and when it has to be done again.
#[derive(Clone, Debug)]
pub struct Plan {
    /// Key in `jobs`.
    pub name: &'static str,
    /// Version of the code. Compared for equality: a downgrade walks again, and so does the upgrade
    /// after it.
    pub version: i32,
    /// Identity of the data, when that can change without the code (`jobs.detail->>'input'`).
    pub input: Option<String>,
    /// Where a new pass ends. None: the highest `torrents.id` at that moment. A walk over something
    /// else than torrents (heap blocks) gives its own end. An interrupted pass keeps its end.
    pub end: Option<i64>,
    /// Start a new pass although nothing changed, when the last one ended this long ago. None:
    /// never.
    pub again_after: Option<Duration>,
    /// Pause after each step.
    pub pause: Duration,
}

impl Plan {
    pub fn new(name: &'static str, version: i32) -> Self {
        Self {
            name,
            version,
            input: None,
            end: None,
            again_after: None,
            pause: PAUSE,
        }
    }
}

/// Work over ids in steps. It keeps its own totals; its place is kept by [`Jobs`].
pub trait Walk: Send {
    /// Read once, when the walk is run.
    fn plan(&self) -> Plan;

    /// Do the next batch: the rows after `after` (0 at the start of a pass), and commit it. Returns
    /// the last id looked at, which must be higher than `after`, or None when there is no row left.
    /// It may go past the end of the pass. A step that fails is run again with the same `after`, and
    /// so is one whose process died before its place was saved.
    ///
    /// One step stays well under 10 s, the time a stopping server gives it.
    fn step(
        &mut self,
        pool: &PgPool,
        after: i64,
    ) -> impl Future<Output = sqlx::Result<Option<i64>>> + Send;
}

/// How [`Jobs::run`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// It was done already: no step ran.
    NothingToDo,
    Finished,
    /// The server stops, or a program of another version took the walk over. The place is kept.
    Stopped,
}

/// Runs walks, one step at a time over all of them: a step, with its pause, waits for the step of
/// another walk. So several walks load the database like one, and a long one does not hold up a
/// short one. Make one per process and clone it.
#[derive(Clone, Debug)]
pub struct Jobs {
    pool: PgPool,
    turn: Arc<Mutex<()>>,
    stop: watch::Receiver<bool>,
}

/// The pass that a walk is in.
#[derive(Clone, Copy, Debug)]
struct Pass {
    started_at: DateTime<Utc>,
    cursor: i64,
    end: i64,
}

#[derive(FromRow)]
struct Row {
    version: i32,
    input: Option<String>,
    cursor: i64,
    stop_at_id: Option<i64>,
    started_at: Option<DateTime<Utc>>,
    finished: bool,
    /// Finished longer ago than `again_after`.
    again: bool,
}

impl Jobs {
    /// `pool`: the crawl pool. `stop` turns true when the server stops; a command that runs to its
    /// end passes `watch::channel(false).1`.
    pub fn new(pool: PgPool, stop: watch::Receiver<bool>) -> Self {
        Self {
            pool,
            turn: Arc::default(),
            stop,
        }
    }

    /// Run a walk to its end, from where it was, or not at all when it is done. An error keeps the
    /// place: run it again.
    pub async fn run<W: Walk>(&self, walk: &mut W) -> sqlx::Result<Ended> {
        let plan = walk.plan();
        let mut stop = self.stop.clone();
        let Some(mut pass) = self.begin(&plan).await? else {
            return Ok(Ended::NothingToDo);
        };
        tracing::info!(
            "job {}: version {}, from {} to {}",
            plan.name,
            plan.version,
            pass.cursor,
            pass.end
        );
        loop {
            let _turn = tokio::select! {
                biased;
                _ = stop_requested(&mut stop) => return Ok(Ended::Stopped),
                t = self.turn.lock() => t,
            };
            let last = if pass.cursor < pass.end {
                walk.step(&self.pool, pass.cursor).await?
            } else {
                None
            };
            if let Some(last) = last {
                assert!(last > pass.cursor, "job {}: no progress", plan.name);
            }
            let to = last.unwrap_or(pass.end).max(pass.cursor);
            let done = last.is_none() || to >= pass.end;
            if self.save(&plan, &pass, to, done).await? {
                if done {
                    return Ok(Ended::Finished);
                }
                pass.cursor = to;
            } else {
                // Another process runs the same walk (a command beside `serve`): go on from where
                // it is. With another version the two would start over from each other for ever.
                match self.row(&plan).await? {
                    Some(r) if r.version != plan.version || r.input != plan.input => {
                        tracing::warn!("job {}: taken over by another version", plan.name);
                        return Ok(Ended::Stopped);
                    }
                    _ => match self.begin(&plan).await? {
                        Some(p) => pass = p,
                        None => return Ok(Ended::Finished),
                    },
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(plan.pause) => {}
                _ = stop_requested(&mut stop) => return Ok(Ended::Stopped),
            }
        }
    }

    /// Body of a job of `serve`: [`Self::run`], and after an error again in 5 minutes. Logs `walk` at the
    /// end (its totals), and errors by class only, because a message can quote a name (D53).
    pub async fn finish<W: Walk + fmt::Debug>(self, mut walk: W) {
        let name = walk.plan().name;
        let mut stop = self.stop.clone();
        loop {
            match self.run(&mut walk).await {
                Ok(Ended::Finished) => tracing::info!("job {name}: finished, {walk:?}"),
                Ok(Ended::NothingToDo | Ended::Stopped) => {}
                Err(e) => {
                    tracing::warn!("job {name}: {}", error_class(&e));
                    tokio::select! {
                        _ = tokio::time::sleep(RETRY_PAUSE) => continue,
                        _ = stop_requested(&mut stop) => {}
                    }
                }
            }
            return;
        }
    }

    /// Forget that a walk was done: its next run starts from the beginning (`attrs --force`).
    pub async fn restart(&self, name: &str) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM jobs WHERE name = $1")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn row(&self, plan: &Plan) -> sqlx::Result<Option<Row>> {
        sqlx::query_as(
            "SELECT version, detail->>'input' AS input, cursor, stop_at_id, started_at,
                    finished_at IS NOT NULL AS finished,
                    coalesce(finished_at <= now() - make_interval(secs => $2), false) AS again
             FROM jobs WHERE name = $1",
        )
        .bind(plan.name)
        .bind(plan.again_after.map(|d| d.as_secs_f64()))
        .fetch_optional(&self.pool)
        .await
    }

    /// The pass to work on: the one that was interrupted, or a new one. None: nothing to do.
    async fn begin(&self, plan: &Plan) -> sqlx::Result<Option<Pass>> {
        if let Some(r) = self.row(plan).await?
            && r.version == plan.version
            && r.input == plan.input
        {
            if r.finished && !r.again {
                return Ok(None);
            }
            if let (false, Some(started_at), Some(end)) = (r.finished, r.started_at, r.stop_at_id) {
                return Ok(Some(Pass {
                    started_at,
                    cursor: r.cursor,
                    end,
                }));
            }
        }
        let (started_at, end): (DateTime<Utc>, i64) = sqlx::query_as(
            "INSERT INTO jobs AS j (name, version, stop_at_id, started_at, detail)
             VALUES ($1, $2, coalesce($3, (SELECT max(id) FROM torrents), 0), clock_timestamp(),
                     CASE WHEN $4::text IS NOT NULL THEN jsonb_build_object('input', $4) END)
             ON CONFLICT (name) DO UPDATE SET version = EXCLUDED.version, cursor = 0,
                 stop_at_id = EXCLUDED.stop_at_id, started_at = EXCLUDED.started_at,
                 updated_at = now(), finished_at = NULL, detail = EXCLUDED.detail
             RETURNING started_at, stop_at_id",
        )
        .bind(plan.name)
        .bind(plan.version)
        .bind(plan.end)
        .bind(&plan.input)
        .fetch_one(&self.pool)
        .await?;
        Ok(Some(Pass {
            started_at,
            cursor: 0,
            end,
        }))
    }

    /// Move the place of a pass. False: it is no longer where this process left it.
    async fn save(&self, plan: &Plan, pass: &Pass, to: i64, done: bool) -> sqlx::Result<bool> {
        let r = sqlx::query(
            "UPDATE jobs SET cursor = $4, updated_at = now(),
                    finished_at = CASE WHEN $5 THEN now() END
             WHERE name = $1 AND started_at = $2 AND cursor = $3 AND finished_at IS NULL",
        )
        .bind(plan.name)
        .bind(pass.started_at)
        .bind(pass.cursor)
        .bind(to)
        .bind(done)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() == 1)
    }
}

/// A row of `jobs`, for the status pages and for a loop that decides whether to run its walk.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct Job {
    pub version: i32,
    pub input: Option<String>,
    pub cursor: i64,
    /// None: a follower.
    pub stop_at_id: Option<i64>,
    pub started_at: Option<Ts>,
    pub updated_at: Ts,
    /// None: work left (always for a follower).
    pub finished_at: Option<Ts>,
}

/// None: this job never ran.
pub async fn state(pool: &PgPool, name: &str) -> sqlx::Result<Option<Job>> {
    sqlx::query_as(
        "SELECT version, detail->>'input' AS input, cursor, stop_at_id, started_at, updated_at,
                finished_at
         FROM jobs WHERE name = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
}

// ---------------------------------------------------------------------------------------------
// Followers
// ---------------------------------------------------------------------------------------------

/// New torrents of a follower.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    /// Its place when they were read: goes back to [`passed`].
    pub from: i64,
    /// In order. Empty: nothing new that is old enough.
    pub ids: Vec<i64>,
}

/// The next torrents, at most `limit`, for the follower `name`. It stops before the first torrent
/// younger than 2 minutes, even if older ones come after it: ids are given out before commit, so a
/// lower id may still appear below a young one, and an id that was passed is never seen again
/// (rule 20). Whoever changes what a follower looked at calls [`torrents::requeue`].
///
/// A follower starts at the first torrent. Work on the batch, then call [`passed`] in the
/// transaction that writes the results, or after it, never before.
pub async fn follow(conn: &mut PgConnection, name: &str, limit: i64) -> sqlx::Result<Batch> {
    let place: Option<i64> = sqlx::query_scalar("SELECT cursor FROM jobs WHERE name = $1")
        .bind(name)
        .fetch_optional(&mut *conn)
        .await?;
    let from = match place {
        Some(p) => p,
        None => {
            sqlx::query(
                "INSERT INTO jobs (name, started_at) VALUES ($1, now()) ON CONFLICT DO NOTHING",
            )
            .bind(name)
            .execute(&mut *conn)
            .await?;
            0
        }
    };
    let ids = sqlx::query_scalar(
        "WITH b AS MATERIALIZED (
             SELECT id, added_at FROM torrents WHERE id > $1 ORDER BY id LIMIT $2
         )
         SELECT id FROM b
         WHERE id < coalesce((SELECT min(id) FROM b WHERE added_at >= now() - interval '2 minutes'),
                             9223372036854775807)
         ORDER BY id",
    )
    .bind(from)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    Ok(Batch { from, ids })
}

/// The follower is done with `batch`. False: another process, or [`rewind`], moved it meanwhile; the
/// place stays as it is.
pub async fn passed(conn: &mut PgConnection, name: &str, batch: &Batch) -> sqlx::Result<bool> {
    let Some(to) = batch.ids.last() else {
        return Ok(true);
    };
    let r = sqlx::query(
        "UPDATE jobs SET cursor = $3, updated_at = now() WHERE name = $1 AND cursor = $2",
    )
    .bind(name)
    .bind(batch.from)
    .bind(to)
    .execute(conn)
    .await?;
    Ok(r.rows_affected() == 1)
}

/// For a follower whose new version must see every torrent again: call it at start with the version
/// of the code. When it is not the recorded one, the follower goes back to the first torrent, and
/// the answer is true. A follower that leaves the old torrents to a walk (`enrich.anime`) does not
/// call it.
pub async fn rewind(conn: &mut PgConnection, name: &str, version: i32) -> sqlx::Result<bool> {
    let r = sqlx::query(
        "INSERT INTO jobs AS j (name, version, started_at) VALUES ($1, $2, now())
         ON CONFLICT (name) DO UPDATE SET version = EXCLUDED.version, cursor = 0,
             started_at = EXCLUDED.started_at, updated_at = now()
           WHERE j.version <> EXCLUDED.version",
    )
    .bind(name)
    .bind(version)
    .execute(conn)
    .await?;
    Ok(r.rows_affected() == 1)
}

// ---------------------------------------------------------------------------------------------
// The two walks over torrents
// ---------------------------------------------------------------------------------------------

/// Walk `attrs`: after a change of `core::release` (`PARSER_VERSION`), parse every torrent again and
/// write the attributes that differ.
#[derive(Clone, Debug)]
pub struct Attrs {
    pub version: i32,
    pub batch: i64,
    /// Torrents looked at.
    pub scanned: u64,
    /// Torrents whose attributes changed.
    pub written: u64,
}

impl Default for Attrs {
    fn default() -> Self {
        Self {
            version: PARSER_VERSION.into(),
            batch: BATCH,
            scanned: 0,
            written: 0,
        }
    }
}

impl Walk for Attrs {
    fn plan(&self) -> Plan {
        Plan::new("attrs", self.version)
    }

    async fn step(&mut self, pool: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
        let ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM torrents WHERE id > $1 ORDER BY id LIMIT $2")
                .bind(after)
                .bind(self.batch)
                .fetch_all(pool)
                .await?;
        self.written += torrents::reparse(pool, &ids).await?;
        self.scanned += ids.len() as u64;
        Ok(ids.last().copied())
    }
}

/// Walk `reclassify`: after a change of the classifier (`CLASSIFIER_VERSION`) or of the blocklist (its
/// version is the input of the walk, D229), classify and screen every dict again and write the
/// categories that differ. Needs the content screen: without one the caller does not run it, and it
/// stays due (fail closed, D53).
#[derive(Clone)]
pub struct Reclassify {
    pub version: i32,
    pub batch: i64,
    pub total: Reclassified,
    screen: Arc<dyn Screen>,
    forgotten: Arc<dyn Fn() + Send + Sync>,
}

impl Reclassify {
    pub fn new(screen: Arc<dyn Screen>) -> Self {
        Self {
            version: CLASSIFIER_VERSION.into(),
            batch: BATCH,
            total: Reclassified::default(),
            screen,
            forgotten: Arc::new(|| ()),
        }
    }

    /// Call `f` each time stored dicts were blocked: `serve` wakes the search index.
    pub fn when_forgotten(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.forgotten = Arc::new(f);
        self
    }
}

/// For the line at the end of the walk.
impl fmt::Debug for Reclassify {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reclassify")
            .field("version", &self.version)
            .field("total", &self.total)
            .finish_non_exhaustive()
    }
}

impl Walk for Reclassify {
    fn plan(&self) -> Plan {
        Plan {
            input: Some(format!("blocklist {}", self.screen.rule_version())),
            ..Plan::new("reclassify", self.version)
        }
    }

    async fn step(&mut self, pool: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM torrents WHERE id > $1 AND fetched_at IS NOT NULL ORDER BY id LIMIT $2",
        )
        .bind(after)
        .bind(self.batch)
        .fetch_all(pool)
        .await?;
        let screen = self.screen.as_ref();
        let r = torrents::reclassify(pool, screen, &ids, self.forgotten.as_ref()).await?;
        self.total.rows += r.rows;
        self.total.changed += r.changed;
        self.total.blocked += r.blocked;
        Ok(ids.last().copied())
    }
}
