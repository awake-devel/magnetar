//! `probe_queue`: older torrents that a worker fetches again to probe them (D118, docs/PROBES.md
//! §10), and the job `probe.fill` that puts them there.
//!
//! The queue holds the best ranks of the whole catalogue, not the whole catalogue: most peers known
//! first, in powers of two, then the newest; never checked after those with peers; known dead last;
//! and after all of them the torrents whose probe is of an older version (D127). [`Fill`] walks over
//! all torrents, inside Postgres, and cuts the queue to its size as it goes. [`Filler`] starts it,
//! and only when a worker asks for work.
//!
//! A row is waiting (state 0), leased until `due_at` (1), to be tried again at `due_at` (2) or closed
//! (3). Up to a quarter of each lease goes to the due rows that no try was made for (state 2 without
//! an attempt: [`Answer::NotTried`]) or whose lease ran out (state 1). The rest goes to
//! state 0, and what one side leaves free goes to the other. A due retry of a failed try takes only
//! the places that state 0 leaves free. A pass does not put a row of states 1 and 2 back in state 0,
//! and does not count it. A probe that is stored deletes the row.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use magnetar_core::api::ProbeBackfillStats;
use magnetar_core::hash::InfoHash;
use magnetar_core::store::{DEFAULT_TRUST_THRESHOLD, keys};
use sqlx::{FromRow, PgConnection, PgExecutor, PgPool};
use tokio::task::JoinHandle;

use super::super::jobs::{self, Jobs, Plan, RETRY_PAUSE, Walk};
use super::super::pools::repeat_on_deadlock;
use super::super::torrents::ids_of;
use super::VERSION;
use crate::db::errors::error_class;
use crate::db::user::json_u8;

/// Most torrents per lease.
pub const LEASE_MAX: usize = 256;
/// Wait after the first, second and third try without a probe. After [`MAX_ATTEMPTS`] tries the row
/// is closed.
pub const BACKOFF_SECS: [i64; 3] = [6 * 3600, 3 * 86400, 14 * 86400];
pub const MAX_ATTEMPTS: i16 = 4;
/// `last_outcome` is cut to this many bytes (a `CHECK` of the table).
const OUTCOME_MAX: usize = 32;

/// Waiting rows after a pass, and at most [`TRIM_EVERY`] chunks more during one. Rows as good as the
/// last one stay too: torrents to probe again all have rank 0, so up to [`TRIM_EVERY`] chunks of them
/// can be left over.
const KEEP: i64 = 200_000;
/// Torrents read per step.
const CHUNK: i64 = 5000;
const TRIM_EVERY: u32 = 20;
/// A new pass starts when fewer rows than this wait,
const REFILL_BELOW: i64 = 50_000;
/// and the last one ended this long ago.
const REFILL_AFTER: Duration = Duration::from_secs(6 * 3600);
/// Key in `jobs`.
pub const JOB: &str = "probe.fill";

/// Why a row was closed, or what the last try ended with.
pub mod outcome {
    pub const BLOCKED: &str = "blocked";
    pub const NO_PROBE: &str = "no_probe";
    pub use crate::db::persist::NOT_TRIED;
}

/// Join to a `torrents t`: `v.yes` is true when a torrent **without a dict** has a listing that a
/// default search shows (its publisher is not blocked, and trusted or above the threshold, $1). One
/// that has a dict is always shown (D51); so a dict must not be fetched for a hidden one.
/// `LATERAL` with `LIMIT`, because Postgres may hash the whole table for an `EXISTS`.
macro_rules! listed {
    () => {
        "LEFT JOIN LATERAL (
             SELECT true AS yes FROM listings l
             LEFT JOIN local_overrides o ON o.pubkey = l.publisher
             WHERE t.fetched_at IS NULL AND l.torrent_id = t.id
               AND o.action IS DISTINCT FROM 'block' AND (l.trust >= $1 OR o.action = 'trust')
             LIMIT 1) v ON true"
    };
}

/// The threshold of a default search (setting `trust.threshold`).
async fn min_trust(ex: impl PgExecutor<'_>) -> sqlx::Result<i16> {
    let v: Option<String> = sqlx::query_scalar("SELECT value::text FROM settings WHERE key = $1")
        .bind(keys::TRUST_THRESHOLD)
        .fetch_optional(ex)
        .await?;
    let v = v.and_then(|v| json_u8(&v));
    Ok(i16::from(v.unwrap_or(DEFAULT_TRUST_THRESHOLD)))
}

/// Those of `hashes` that no default search shows: every listing is hidden, and there is no dict. A
/// dict that comes back from a lease is not stored for them: it would show them again.
pub async fn moderated(pool: &PgPool, hashes: &[InfoHash]) -> sqlx::Result<HashSet<InfoHash>> {
    if hashes.is_empty() {
        return Ok(HashSet::new());
    }
    let shown: Vec<InfoHash> = sqlx::query_scalar(concat!(
        "SELECT t.infohash FROM torrents t ",
        listed!(),
        " WHERE t.infohash = ANY ($2) AND (t.fetched_at IS NOT NULL OR v.yes)"
    ))
    .bind(min_trust(pool).await?)
    .bind(hashes)
    .fetch_all(pool)
    .await?;
    let mut hidden: HashSet<InfoHash> = hashes.iter().copied().collect();
    for h in &shown {
        hidden.remove(h);
    }
    Ok(hidden)
}

// ---------------------------------------------------------------------------------------------
// Leases
// ---------------------------------------------------------------------------------------------

/// What [`lease`] handed out, and what it cleared away on the way.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Leased {
    pub items: Vec<InfoHash>,
    /// Probed since they were queued: deleted.
    pub probed: u32,
    /// Blocked since: closed.
    pub closed: u32,
    /// Hidden since (see [`moderated`]): deleted. A later pass queues them again once they are shown.
    pub moderated: u32,
}

/// The next $1 rows: at most $2 of the due ones that no try was made for or whose lease ran out, then
/// waiting ones by rank, then whatever else is due. Rows that another lease is looking at are passed
/// over. Returns the waiting rows first, and whether a row used the share of $2.
const TAKE: &str = "
WITH share AS (
    SELECT torrent_id, due_at FROM probe_queue
    WHERE (state = 1 OR (state = 2 AND attempts = 0)) AND due_at <= now()
    ORDER BY due_at LIMIT $2 FOR UPDATE SKIP LOCKED
), new AS (
    SELECT torrent_id, rank FROM probe_queue WHERE state = 0
    ORDER BY rank DESC LIMIT $1 - (SELECT count(*) FROM share) FOR UPDATE SKIP LOCKED
), late AS (
    SELECT torrent_id, due_at FROM probe_queue WHERE state IN (1, 2) AND due_at <= now()
        AND torrent_id NOT IN (SELECT torrent_id FROM share)
    ORDER BY due_at LIMIT $1 - (SELECT count(*) FROM share) - (SELECT count(*) FROM new)
    FOR UPDATE SKIP LOCKED
)
SELECT torrent_id, shared FROM (
    SELECT torrent_id, 0 AS late, -rank AS place, false AS shared FROM new
    UNION ALL
    SELECT torrent_id, 1, extract(epoch FROM due_at), true FROM share
    UNION ALL
    SELECT torrent_id, 1, extract(epoch FROM due_at), false FROM late) q
ORDER BY late, place";

/// What happened to these torrents since they were queued.
const LOOK: &str = concat!(
    "SELECT t.id, t.infohash, p.torrent_id IS NOT NULL AS probed, b.infohash IS NOT NULL AS blocked,
            t.fetched_at IS NOT NULL OR v.yes IS TRUE AS shown
     FROM unnest($2) WITH ORDINALITY AS u(id, n) JOIN torrents t ON t.id = u.id
     LEFT JOIN probes p ON p.torrent_id = t.id AND p.probe_version >= $3
     LEFT JOIN blocked_infohashes b ON b.infohash = t.infohash ",
    listed!(),
    " ORDER BY u.n"
);

#[derive(FromRow)]
struct Look {
    id: i64,
    infohash: InfoHash,
    probed: bool,
    blocked: bool,
    shown: bool,
}

/// Reserve up to `max` torrents for `worker`, for `ttl`: those that wait, best rank first, with up to
/// a quarter for the due ones that were never tried or whose lease ran out; retries of a failed try
/// only when too few wait. No torrent goes to two workers. A torrent that needs no probe any more
/// leaves the queue here, and the next one takes its place, for a few rounds.
pub async fn lease(pool: &PgPool, worker: &str, max: usize, ttl: Duration) -> sqlx::Result<Leased> {
    const ROUNDS: usize = 8;
    let max = max.clamp(1, LEASE_MAX);
    let mut out = Leased::default();
    let mut tx = pool.begin().await?;
    let trust = min_trust(&mut *tx).await?;
    let mut share = max / 4;
    for _ in 0..ROUNDS {
        let want = max - out.items.len();
        let taken: Vec<(i64, bool)> = sqlx::query_as(TAKE)
            .bind(want as i64)
            .bind(share.min(want) as i64)
            .fetch_all(&mut *tx)
            .await?;
        share = share.saturating_sub(taken.iter().filter(|(_, shared)| *shared).count());
        let ids: Vec<i64> = taken.into_iter().map(|(id, _)| id).collect();
        if !ids.is_empty() {
            hand_out(&mut tx, worker, trust, &ids, ttl, &mut out).await?;
        }
        if ids.len() < want || out.items.len() == max {
            break;
        }
    }
    tx.commit().await?;
    Ok(out)
}

/// Lease or clear away rows that this transaction has locked.
async fn hand_out(
    conn: &mut PgConnection,
    worker: &str,
    trust: i16,
    ids: &[i64],
    ttl: Duration,
    out: &mut Leased,
) -> sqlx::Result<()> {
    let rows: Vec<Look> = sqlx::query_as(LOOK)
        .bind(trust)
        .bind(ids)
        .bind(VERSION)
        .fetch_all(&mut *conn)
        .await?;
    let (mut lease, mut drop, mut close) = (Vec::new(), Vec::new(), Vec::new());
    for r in rows {
        if r.probed {
            out.probed += 1;
            drop.push(r.id);
        } else if r.blocked {
            out.closed += 1;
            close.push(r.id);
        } else if !r.shown {
            out.moderated += 1;
            drop.push(r.id);
        } else {
            lease.push(r.id);
            out.items.push(r.infohash);
        }
    }
    delete(&mut *conn, &drop).await?;
    // leased_at also dates a closed row.
    sqlx::query(
        "UPDATE probe_queue SET leased_at = now(),
             state = CASE WHEN torrent_id = ANY ($1) THEN 1 ELSE 3 END,
             worker = CASE WHEN torrent_id = ANY ($1) THEN $3 END,
             due_at = CASE WHEN torrent_id = ANY ($1) THEN now() + $4 END,
             last_outcome = CASE WHEN torrent_id = ANY ($1) THEN last_outcome ELSE $5 END
         WHERE torrent_id = ANY ($1) OR torrent_id = ANY ($2)",
    )
    .bind(&lease)
    .bind(&close)
    .bind(worker)
    .bind(ttl.max(Duration::from_secs(1)))
    .bind(outcome::BLOCKED)
    .execute(conn)
    .await?;
    Ok(())
}

/// Delete rows that this transaction has locked.
async fn delete(conn: &mut PgConnection, ids: &[i64]) -> sqlx::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query("DELETE FROM probe_queue WHERE torrent_id = ANY ($1)")
        .bind(ids)
        .execute(conn)
        .await?;
    Ok(())
}

/// A worker that stops gives torrents back: those never tried wait again in their old place, the
/// others are due now. Returns how many it held.
pub async fn release(pool: &PgPool, worker: &str, hashes: &[InfoHash]) -> sqlx::Result<u64> {
    if hashes.is_empty() {
        return Ok(0);
    }
    repeat_on_deadlock(|| async {
        let r = sqlx::query(
            "WITH k AS MATERIALIZED (
                 SELECT q.torrent_id FROM probe_queue q JOIN torrents t ON t.id = q.torrent_id
                 WHERE t.infohash = ANY ($1) AND q.worker = $2
                 ORDER BY q.torrent_id FOR UPDATE OF q
             )
             UPDATE probe_queue q SET worker = NULL,
                 state = CASE WHEN q.attempts = 0 THEN 0 ELSE 2 END,
                 due_at = CASE WHEN q.attempts > 0 THEN now() END
             FROM k WHERE q.torrent_id = k.torrent_id",
        )
        .bind(hashes)
        .bind(worker)
        .execute(pool)
        .await?;
        Ok(r.rows_affected())
    })
    .await
}

/// Those of `hashes` that `worker` has leased and not answered yet: an upload for them is taken, as
/// for a hash it was told to fetch (D113). A lease that ran out counts until somebody else has it.
pub async fn held(
    pool: &PgPool,
    worker: &str,
    hashes: &[InfoHash],
) -> sqlx::Result<HashSet<InfoHash>> {
    let rows: Vec<InfoHash> = sqlx::query_scalar(
        "SELECT t.infohash FROM torrents t JOIN probe_queue q ON q.torrent_id = t.id
         WHERE t.infohash = ANY ($1) AND q.worker = $2",
    )
    .bind(hashes)
    .bind(worker)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// What a worker found out about a leased torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// A dict, with a probe that passed [`Upload::new`](super::Upload::new) or without one. When no
    /// probe is stored in the end, that is a failed try.
    Dict,
    /// No dict this time (no peers, timeout, ...): the code of the failure.
    Retry(String),
    /// The worker did not dial anybody. Not counted as a try, but it waits like one: 6 h, and then
    /// for its turn in the share of [`lease`].
    NotTried,
    /// Never worth another try (v2 only, invalid, too large, on the worker's block list).
    Close(String),
    /// A dict for a torrent that is hidden by now ([`moderated`]) and was not stored.
    Moderated,
}

/// What happened to the rows that an upload answered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    pub probed: u32,
    pub retried: u32,
    /// Closed, by the answer or after the last try, or dropped without a probe.
    pub closed: u32,
}

fn cut(s: &str) -> String {
    let mut s: String = s.chars().filter(|c| !c.is_control()).collect();
    s.truncate(s.floor_char_boundary(OUTCOME_MAX));
    s
}

/// Close the leases of `worker` that `answers` answer, each once, and delete the rows of `stored`,
/// torrents that got a probe in this transaction, whoever holds them.
pub(super) async fn close(
    conn: &mut PgConnection,
    worker: &str,
    answers: &[(InfoHash, Answer)],
    stored: &[i64],
) -> sqlx::Result<Recorded> {
    let hashes: Vec<InfoHash> = answers.iter().map(|(h, _)| *h).collect();
    let ids = ids_of(&mut *conn, &hashes).await?;
    let mut answered: HashMap<i64, &Answer> = HashMap::new();
    for (h, a) in answers {
        if let Some(id) = ids.get(h) {
            answered.entry(*id).or_insert(a);
        }
    }
    let mut ids: Vec<i64> = answered.keys().chain(stored).copied().collect();
    ids.sort_unstable();
    ids.dedup();
    let rows: Vec<(i64, Option<String>, i16)> = sqlx::query_as(
        "SELECT torrent_id, worker, attempts FROM probe_queue WHERE torrent_id = ANY ($1)
         ORDER BY torrent_id FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(Recorded::default());
    }
    let probed: HashSet<i64> = sqlx::query_scalar(
        "SELECT torrent_id FROM probes WHERE torrent_id = ANY ($1) AND probe_version >= $2",
    )
    .bind(&ids)
    .bind(VERSION)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let mut done = Recorded::default();
    let mut drop = Vec::new();
    let (mut id, mut tries, mut wait, mut last) = (vec![], vec![], vec![], vec![]);
    for (torrent, holder, attempts) in rows {
        let answer = answered
            .get(&torrent)
            .copied()
            .filter(|_| holder.as_deref() == Some(worker));
        if probed.contains(&torrent) {
            drop.push(torrent);
            match answer {
                Some(Answer::Dict) => done.probed += 1,
                Some(_) => done.closed += 1,
                None => {}
            }
            continue;
        }
        let (tried, again, outcome) = match answer {
            None => continue,
            Some(Answer::Moderated) => {
                drop.push(torrent);
                done.closed += 1;
                continue;
            }
            Some(Answer::Dict) => (1, true, outcome::NO_PROBE.into()),
            Some(Answer::Retry(code)) => (1, true, cut(code)),
            Some(Answer::NotTried) => (0, true, outcome::NOT_TRIED.into()),
            Some(Answer::Close(code)) => (1, false, cut(code)),
        };
        let attempts = attempts.saturating_add(tried);
        // None: closed.
        let secs = if !again || (tried > 0 && attempts >= MAX_ATTEMPTS) {
            done.closed += 1;
            None
        } else {
            done.retried += 1;
            let n = if tried > 0 { attempts - 1 } else { 0 };
            Some(BACKOFF_SECS[usize::from(n.unsigned_abs()).min(BACKOFF_SECS.len() - 1)])
        };
        id.push(torrent);
        tries.push(attempts);
        wait.push(secs);
        last.push(outcome);
    }
    delete(&mut *conn, &drop).await?;
    if !id.is_empty() {
        sqlx::query(
            "UPDATE probe_queue q SET worker = NULL, attempts = u.tries, last_outcome = u.last,
                 state = CASE WHEN u.wait IS NULL THEN 3 ELSE 2 END,
                 due_at = now() + u.wait * interval '1 second'
             FROM unnest($1, $2, $3, $4) AS u(id, tries, wait, last)
             WHERE q.torrent_id = u.id",
        )
        .bind(&id)
        .bind(&tries)
        .bind(&wait)
        .bind(&last)
        .execute(conn)
        .await?;
    }
    Ok(done)
}

/// Counts for the status page. Reads the whole queue, and the index of `probes`: the caller keeps
/// the answer for a minute, and fills in `filling` from [`Filler::filling`]. `waiting` is what is in
/// the queue, not what is left in the catalogue.
pub async fn stats(pool: &PgPool) -> sqlx::Result<ProbeBackfillStats> {
    let n = |n: i64| n.unsigned_abs();
    let (waiting, leased, retrying): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE state = 0),
                count(*) FILTER (WHERE state = 1 AND due_at > now()),
                count(*) FILTER (WHERE state = 2 OR (state = 1 AND due_at <= now()))
         FROM probe_queue",
    )
    .fetch_one(pool)
    .await?;
    let closed: Vec<(String, i64)> = sqlx::query_as(
        "SELECT coalesce(last_outcome, ''), count(*) FROM probe_queue WHERE state = 3
         GROUP BY 1 ORDER BY 2 DESC, 1",
    )
    .fetch_all(pool)
    .await?;
    let probed: i64 = sqlx::query_scalar("SELECT count(*) FROM probes")
        .fetch_one(pool)
        .await?;
    let job = jobs::state(pool, JOB).await?;
    Ok(ProbeBackfillStats {
        waiting: n(waiting),
        leased: n(leased),
        retrying: n(retrying),
        remaining: n(waiting + leased + retrying),
        closed: closed.into_iter().map(|(o, c)| (o, n(c))).collect(),
        probed: n(probed),
        filling: false,
        filled_at: job.and_then(|j| j.finished_at).map(|t| t.0),
        at: magnetar_core::now(),
    })
}

// ---------------------------------------------------------------------------------------------
// The job probe.fill
// ---------------------------------------------------------------------------------------------

/// Statement `probe_fill` of the schema's hot paths, with three differences. A publisher the owner
/// trusts counts whatever its score is. A row that waits gets the rank of today: with its old one, a
/// torrent that became popular would be cut off. And it returns the end of the pass. The rank is
/// computed here only.
const FILL: &str = concat!(
    "WITH chunk AS MATERIALIZED (
         SELECT id, infohash, first_seen_at, fetched_at FROM torrents WHERE id > $2
         ORDER BY id LIMIT $3
     ), ins AS (
         INSERT INTO probe_queue AS q (torrent_id, rank)
         SELECT t.id, r.rank FROM chunk t
         LEFT JOIN liveness s ON s.torrent_id = t.id
         LEFT JOIN probes p ON p.torrent_id = t.id
         LEFT JOIN probe_queue w ON w.torrent_id = t.id ",
    listed!(),
    "    CROSS JOIN LATERAL (SELECT greatest(s.seeders, s.dht_peers_est) AS n) k
         CROSS JOIN LATERAL (SELECT CASE WHEN p.torrent_id IS NOT NULL THEN 0
             ELSE (CASE WHEN k.n IS NULL THEN 1 WHEN k.n = 0 THEN 0
                        ELSE 2 + least(30, floor(log(2.0, k.n) + 0.000000001)::int) END)
                  * 10000000000 + extract(epoch FROM t.first_seen_at)::bigint END AS rank) r
         WHERE (p.torrent_id IS NULL OR p.probe_version < $4)
           AND (t.fetched_at IS NOT NULL OR v.yes)
           AND CASE WHEN w.torrent_id IS NULL THEN r.rank > $5
                    ELSE w.state = 0 AND w.rank <> r.rank END
           AND NOT EXISTS (SELECT 1 FROM blocked_infohashes b WHERE b.infohash = t.infohash)
         ORDER BY t.id
         ON CONFLICT (torrent_id) DO UPDATE SET rank = EXCLUDED.rank WHERE q.state = 0
         RETURNING old.torrent_id IS NULL AS fresh
     )
     SELECT (SELECT max(id) FROM chunk), (SELECT count(*) FROM ins WHERE fresh),
            (SELECT stop_at_id FROM jobs WHERE name = $6)"
);

/// The lowest rank that still belongs to the best $1. -1: there are fewer.
const FLOOR: &str = "
SELECT coalesce((SELECT rank FROM probe_queue WHERE state = 0
                 ORDER BY rank DESC OFFSET $1 - 1 LIMIT 1), -1)";

/// Statement `probe_trim`. An array and `SKIP LOCKED`, as every cleaner (rule 21a): it goes by rank,
/// others lock by id.
const TRIM: &str = "
DELETE FROM probe_queue WHERE torrent_id = ANY (ARRAY(
    SELECT torrent_id FROM probe_queue WHERE state = 0 AND rank < $1 FOR UPDATE SKIP LOCKED))";

/// The job `probe.fill`: one pass over all torrents. Only numbers leave Postgres. Run it through
/// [`Filler`].
#[derive(Clone, Debug)]
pub struct Fill {
    keep: i64,
    chunk: i64,
    /// Lowest rank worth adding. None: not known, at the start and after a restart.
    floor: Option<i64>,
    chunks: u32,
    pub queued: u64,
    pub trimmed: u64,
}

impl Default for Fill {
    fn default() -> Self {
        Self::sized(KEEP, CHUNK)
    }
}

impl Fill {
    /// Keep `keep` rows, read `chunk` torrents per step. Tests take small numbers.
    pub fn sized(keep: i64, chunk: i64) -> Self {
        Self {
            keep,
            chunk,
            floor: None,
            chunks: 0,
            queued: 0,
            trimmed: 0,
        }
    }

    async fn trim(&mut self, pool: &PgPool) -> sqlx::Result<i64> {
        let floor: i64 = sqlx::query_scalar(FLOOR)
            .bind(self.keep)
            .fetch_one(pool)
            .await?;
        if floor > 0 {
            let r = sqlx::query(TRIM).bind(floor).execute(pool).await?;
            self.trimmed += r.rows_affected();
        }
        self.floor = Some(floor);
        Ok(floor)
    }
}

impl Walk for Fill {
    fn plan(&self) -> Plan {
        Plan {
            again_after: Some(REFILL_AFTER),
            ..Plan::new(JOB, i32::from(VERSION))
        }
    }

    async fn step(&mut self, pool: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
        if after == 0 {
            // Closed for 90 days: the pass may queue them again.
            sqlx::query(
                "DELETE FROM probe_queue WHERE torrent_id = ANY (ARRAY(
                     SELECT torrent_id FROM probe_queue
                     WHERE state = 3 AND leased_at < now() - interval '90 days'
                     FOR UPDATE SKIP LOCKED))",
            )
            .execute(pool)
            .await?;
        }
        let floor = match self.floor {
            Some(f) => f,
            None => self.trim(pool).await?,
        };
        let trust = min_trust(pool).await?;
        // It holds rows of the queue when the foreign key asks for the torrents. A torrent deleted at
        // that moment fails the step, which is run again later.
        let (last, queued, end): (Option<i64>, i64, Option<i64>) = repeat_on_deadlock(|| {
            sqlx::query_as(FILL)
                .bind(trust)
                .bind(after)
                .bind(self.chunk)
                .bind(VERSION)
                .bind(floor)
                .bind(JOB)
                .fetch_one(pool)
        })
        .await?;
        self.queued += queued.unsigned_abs();
        self.chunks += 1;
        if last >= end || last.is_none() || self.chunks.is_multiple_of(TRIM_EVERY) {
            self.trim(pool).await?;
        }
        Ok(last)
    }
}

/// Is it time for a pass, or is one unfinished? One row, and once the last pass is old enough, at
/// most [`REFILL_BELOW`] index entries.
async fn due(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT CASE
             WHEN j.name IS NULL OR j.version <> $2 OR j.finished_at IS NULL THEN true
             WHEN j.finished_at > now() - $3 THEN false
             ELSE (SELECT count(*) FROM (
                       SELECT 1 FROM probe_queue WHERE state = 0 LIMIT $4) w) < $4 END
         FROM (SELECT 1) one LEFT JOIN jobs j ON j.name = $1",
    )
    .bind(JOB)
    .bind(i32::from(VERSION))
    .bind(REFILL_AFTER)
    .bind(REFILL_BELOW)
    .fetch_one(pool)
    .await
}

/// Runs [`Fill`] for the workers that ask for torrents, and never on its own (BG-7, PROBE-4). One per
/// server; clones share it.
#[derive(Clone, Debug)]
pub struct Filler {
    pool: PgPool,
    jobs: Jobs,
    run: Arc<Mutex<Run>>,
}

#[derive(Debug, Default)]
struct Run {
    pass: Option<JoinHandle<()>>,
    /// After an error.
    not_before: Option<Instant>,
}

impl Filler {
    /// `pool`: the crawl pool.
    pub fn new(pool: PgPool, jobs: Jobs) -> Self {
        Self {
            pool,
            jobs,
            run: Arc::default(),
        }
    }

    /// A pass is running.
    pub fn filling(&self) -> bool {
        let run = self.run.lock().unwrap();
        run.pass.as_ref().is_some_and(|p| !p.is_finished())
    }

    /// Call it before each [`lease`] of a worker. Starts a pass in the background when the queue runs
    /// low, or goes on with one that a restart interrupted. A pass that failed goes on at the first
    /// call 5 minutes later. Returns [`Self::filling`].
    pub async fn asked(&self) -> sqlx::Result<bool> {
        if self.filling() {
            return Ok(true);
        }
        let not_before = self.run.lock().unwrap().not_before;
        if not_before.is_some_and(|t| Instant::now() < t) || !due(&self.pool).await? {
            return Ok(false);
        }
        let mut run = self.run.lock().unwrap();
        // Another worker asked at the same time.
        if run.pass.as_ref().is_none_or(|p| p.is_finished()) {
            let (jobs, state) = (self.jobs.clone(), self.run.clone());
            run.pass = Some(tokio::spawn(async move {
                let mut fill = Fill::default();
                match jobs.run(&mut fill).await {
                    Ok(end) => tracing::info!("job {JOB}: {end:?}, {fill:?}"),
                    Err(e) => {
                        tracing::warn!("job {JOB}: {}", error_class(&e));
                        state.lock().unwrap().not_before = Some(Instant::now() + RETRY_PAUSE);
                    }
                }
            }));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_are_cut_and_clean() {
        assert_eq!(cut("no_peers"), "no_peers");
        assert_eq!(cut(&"é".repeat(40)).len(), 32);
        assert_eq!(cut(&"a€".repeat(20)).len(), 32);
        assert_eq!(cut("a\nb"), "ab");
    }
}
