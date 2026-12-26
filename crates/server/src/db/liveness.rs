//! Seed checks: claim, leases, results, boosts and the history chart.
//!
//! A **checker** (the server itself, or a crawl worker) takes due torrents with [`claim`], asks the
//! trackers and the DHT, and reports with [`record`]. A claim writes one row of `liveness_leases`
//! and leaves `liveness` alone; a check is one `UPDATE` of its row.
//!
//! **A miss is not a result.** A check without an answer keeps the counts, and the interval they
//! gave ([`schedule`]). And a checker without DHT cannot judge a torrent that lists no tracker: its
//! miss is not recorded at all. The torrent is marked `dht_only`, stays due where it was, leaves the
//! lease at once, and is from then on only given to checkers with DHT.
//!
//! **Locks**, in this order: rows of `liveness` by id, then [`LEASES_LOCK`], under which alone
//! `liveness_leases` changes. What a listing says about trackers is read, and `dht_only` written, only
//! under the lock of the row, on both sides ([`record`] and [`trackers_listed`]): whichever comes
//! second sees the other. The clock is that of Postgres.

pub mod schedule;

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use magnetar_core::api::{LivenessHistory, LivenessPoint, LivenessStats};
use magnetar_core::hash::InfoHash;
use magnetar_core::liveness::{BatchReport, Scraper, can_scrape};
use magnetar_core::model::{Liveness, LivenessSource};
use serde::{Deserialize, Serialize};
use sqlx::types::Json;
use sqlx::types::chrono::{DateTime, NaiveDate, Utc};
use sqlx::{FromRow, PgConnection, PgExecutor, PgPool};

use super::pools::{plan_for_arrays, repeat_on_deadlock};
use super::torrents::{Claimed, ids_of};
use super::types::Ts;
use schedule::Known;

/// Fresh liveness says nobody seeds; stale or unanswered is unknown (D17).
pub(crate) fn dead(l: &Liveness, now: i64) -> Option<bool> {
    match l.best_peers() {
        Some(best) if now < l.expires_at => Some(best == 0),
        _ => None,
    }
}

fn liveness_source_str(s: LivenessSource) -> &'static str {
    match s {
        LivenessSource::Udp => "udp",
        LivenessSource::Http => "http",
        LivenessSource::Dht => "dht",
        LivenessSource::DhtValues => "dht_values",
        LivenessSource::Discovery => "discovery",
        LivenessSource::None => "none",
    }
}

fn liveness_source(s: &str) -> LivenessSource {
    match s {
        "udp" => LivenessSource::Udp,
        "http" => LivenessSource::Http,
        "dht" => LivenessSource::Dht,
        "dht_values" => LivenessSource::DhtValues,
        "discovery" => LivenessSource::Discovery,
        _ => LivenessSource::None,
    }
}

/// Advisory lock of `liveness_leases`: two claims never take the same torrent.
pub const LEASES_LOCK: i64 = 0x6d61_676e_6c65_6173; // "magnleas"
/// Advisory lock of [`make_partitions`].
const PARTITIONS_LOCK: i64 = 0x6d61_676e_7061_7274; // "magnpart"
/// Torrents per lease row (a `CHECK` of the table) and per transaction of results and boosts.
const BATCH: usize = 5000;
/// A worker that holds ten times what it asks for, and at least this many torrents, gets no more
/// until it answers or its leases end.
const HELD_MAX: i64 = 10_000;
/// How long a batch of the server itself is reserved. After a crash it is due again then.
pub const OWN_LEASE: Duration = Duration::from_secs(1800);
/// How far back the history goes (13 weekly partitions).
pub const HISTORY_DAYS: u32 = 90;
/// Boosts waiting for the next flush; more are dropped (the next view brings them back).
const MAX_PENDING_BOOSTS: usize = 50_000;
/// Ids per statement of [`recheck_worker`]: no index knows the worker.
const RECHECK_WINDOW: i64 = 20_000;

/// Who checks.
#[derive(Clone, Copy, Debug)]
pub struct Checker<'a> {
    /// The worker's name, 1 to 32 bytes. Empty: the server itself.
    pub name: &'a str,
    /// It asks the DHT when no tracker answers.
    pub dht: bool,
}

impl Checker<'_> {
    /// The server's own checker.
    pub fn server(dht: bool) -> Self {
        Self { name: "", dht }
    }
}

/// From here to the end of the transaction nobody else changes `liveness_leases`.
async fn lock_leases(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LEASES_LOCK)
        .execute(conn)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Claim and release
// ---------------------------------------------------------------------------------------------

/// A torrent to check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Due {
    pub infohash: InfoHash,
    /// The union over its listings.
    pub trackers: Vec<String>,
}

/// Statement `claim` of the schema's hot paths, with one range scan per lane and value of
/// `dht_only` ($3), and the order inside a lane kept to the end. Needs [`plan_for_arrays`]: $2 may be
/// long, and is only hashed when the plan knows it.
const CLAIM: &str = r#"
SELECT torrent_id FROM (
    SELECT v.lane, q.torrent_id, extract(epoch FROM q.due_at) AS place
    FROM unnest($3) AS f(dht_only)
    CROSS JOIN (VALUES (4::int2), (3::int2), (2::int2), (0::int2)) AS v(lane)
    CROSS JOIN LATERAL (
        SELECT torrent_id, due_at FROM liveness l
        WHERE l.dht_only = f.dht_only AND l.lane = v.lane AND due_at <= now()
          AND torrent_id <> ALL ($2)
        ORDER BY due_at LIMIT $1) q
    UNION ALL
    SELECT 1, q.torrent_id, -extract(epoch FROM q.due_at)
    FROM unnest($3) AS f(dht_only)
    CROSS JOIN LATERAL (
        SELECT torrent_id, due_at FROM liveness l
        WHERE l.dht_only = f.dht_only AND l.lane = 1 AND due_at <= now()
          AND torrent_id <> ALL ($2)
        ORDER BY due_at DESC LIMIT $1) q
) c ORDER BY lane DESC, place, torrent_id LIMIT $1
"#;

/// Reserve up to `limit` due torrents for `who`, for `ttl`: opened ones first, then those that match
/// a saved search, shown in a search, never checked (newest first), and the rest (oldest due first).
/// A torrent that nobody answers for is due again when the lease ends. A checker without DHT does
/// not get the torrents that only the DHT knows. Nothing at all for a worker that already holds
/// far more than it asks for.
pub async fn claim(
    pool: &PgPool,
    who: Checker<'_>,
    limit: usize,
    ttl: Duration,
) -> sqlx::Result<Vec<Due>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut tx = pool.begin().await?;
    plan_for_arrays(&mut tx).await?;
    lock_leases(&mut tx).await?;
    let (leased, held): (Vec<i64>, i64) = sqlx::query_as(
        "SELECT coalesce(array_agg(x), '{}'), count(*) FILTER (WHERE worker = $1)
         FROM liveness_leases, unnest(torrent_ids) x WHERE expires_at > now()",
    )
    .bind(who.name)
    .fetch_one(&mut *tx)
    .await?;
    if !who.name.is_empty() && held >= HELD_MAX.max(limit.saturating_mul(10)) {
        tracing::warn!(
            "seed checks: worker {} holds {held} leases already",
            who.name
        );
        return Ok(Vec::new());
    }
    let kinds: &[bool] = if who.dht { &[false, true] } else { &[false] };
    let ids: Vec<i64> = sqlx::query_scalar(CLAIM)
        .bind(limit)
        .bind(&leased)
        .bind(kinds)
        .fetch_all(&mut *tx)
        .await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query(
        "INSERT INTO liveness_leases (worker, expires_at, torrent_ids)
         SELECT $1, now() + $2, array_agg(id ORDER BY n)
         FROM unnest($3) WITH ORDINALITY AS u(id, n) GROUP BY (n - 1) / $4",
    )
    .bind(who.name)
    .bind(ttl)
    .bind(&ids)
    .bind(BATCH as i64)
    .execute(&mut *tx)
    .await?;
    let rows: Vec<(InfoHash, Vec<String>)> = sqlx::query_as(
        "SELECT t.infohash, ARRAY(SELECT DISTINCT u FROM listings l, unnest(l.trackers) u
                                  WHERE l.torrent_id = t.id)
         FROM unnest($1) WITH ORDINALITY AS c(id, n) JOIN torrents t USING (id) ORDER BY c.n",
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|(infohash, trackers)| Due { infohash, trackers })
        .collect())
}

/// Take these torrents out of the worker's leases. Statement `release` of the schema's hot paths:
/// one row per lease touched, its id and how many torrents left it.
async fn give_back(
    conn: &mut PgConnection,
    worker: &str,
    ids: &[i64],
) -> sqlx::Result<Vec<(i64, i32)>> {
    lock_leases(conn).await?;
    sqlx::query_as(
        r#"
        WITH l AS MATERIALIZED (
            SELECT id, cardinality(torrent_ids) AS n,
                   ARRAY(SELECT x FROM unnest(torrent_ids) x WHERE x <> ALL ($1)) AS rest
            FROM liveness_leases WHERE worker = $2 AND torrent_ids && $1
        ), gone AS (
            DELETE FROM liveness_leases d USING l WHERE d.id = l.id AND l.rest = '{}'
        ), cut AS (
            UPDATE liveness_leases c SET torrent_ids = l.rest FROM l
            WHERE c.id = l.id AND l.rest <> '{}'
        )
        SELECT id AS lease_id, n - cardinality(rest) AS given_back FROM l
        "#,
    )
    .bind(ids)
    .bind(worker)
    .fetch_all(conn)
    .await
}

/// Drop those of these leases that have nothing left to answer. Statement `close_leases` of the
/// schema's hot paths. The lock comes first, in a statement of its own: of two uploads that answer
/// the last halves of one lease, the second then sees the first (rule 21b).
async fn close_leases(conn: &mut PgConnection, leases: &[i64]) -> sqlx::Result<()> {
    if leases.is_empty() {
        return Ok(());
    }
    lock_leases(conn).await?;
    sqlx::query(
        "DELETE FROM liveness_leases l
         WHERE l.id = ANY ($1)
           AND NOT EXISTS (SELECT 1 FROM unnest(l.torrent_ids) x JOIN liveness s ON s.torrent_id = x
                           WHERE s.checked_at IS NULL OR s.checked_at < l.leased_at)",
    )
    .bind(leases)
    .execute(conn)
    .await?;
    Ok(())
}

/// A worker that stops gives torrents back unchecked: they are due again at once. Returns how many
/// it held.
pub async fn release(pool: &PgPool, worker: &str, hashes: &[InfoHash]) -> sqlx::Result<u64> {
    let ids: Vec<i64> = ids_of(pool, hashes).await?.into_values().collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    plan_for_arrays(&mut tx).await?;
    let cut = give_back(&mut tx, worker, &ids).await?;
    // What is left may be answered already.
    close_leases(&mut tx, &cut.iter().map(|(id, _)| *id).collect::<Vec<_>>()).await?;
    tx.commit().await?;
    Ok(cut.iter().map(|(_, n)| u64::from(n.unsigned_abs())).sum())
}

/// Torrents handed out and not answered yet, per worker (empty name: the server). Each leased id is
/// looked up by itself (`OFFSET 0` keeps the planner from making a join of it): the planner does not
/// know how few ids the leases hold, and by its statistics a join could read all of `liveness`.
pub async fn leases_held(ex: impl PgExecutor<'_>) -> sqlx::Result<HashMap<String, u64>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT l.worker, count(*) FROM liveness_leases l CROSS JOIN LATERAL unnest(l.torrent_ids) AS x
         CROSS JOIN LATERAL (SELECT checked_at FROM liveness WHERE torrent_id = x OFFSET 0) s
         WHERE l.expires_at > now() AND (s.checked_at IS NULL OR s.checked_at < l.leased_at)
         GROUP BY l.worker",
    )
    .fetch_all(ex)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(w, n)| (w, n.unsigned_abs()))
        .collect())
}

/// Drop leases that ended more than an hour ago. Until then a late answer still counts, unless the
/// torrent was handed out again.
pub async fn prune_leases(pool: &PgPool) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    lock_leases(&mut tx).await?;
    let n = sqlx::query("DELETE FROM liveness_leases WHERE expires_at < now() - interval '1 hour'")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(n)
}

// ---------------------------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------------------------

/// What [`record`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    /// Torrents the checker held: their result counts, once.
    pub accepted: u64,
    /// Of these, misses that say nothing: left as they were, for a checker with DHT.
    pub left: u64,
    /// Points added to the history, and documents the search index has to write again.
    pub history: u64,
    pub reindexed: u64,
}

/// A torrent whose row is locked, before its result is written.
#[derive(FromRow)]
struct Held {
    id: i64,
    infohash: InfoHash,
    first_seen_at: Ts,
    answered: bool,
    dead_streak: i16,
    error_streak: i16,
    hot: bool,
    lease_id: Option<i64>,
}

/// Statement `answerable` of the schema's hot paths: the rows a checker may answer, locked until the
/// results commit, so a second upload of the same batch waits here and then gets no row. Unlike
/// there, only the newest lease of a torrent counts: a worker whose lease ended may still answer,
/// but not once somebody else has the torrent (D98). The trackers are not read here but by
/// [`with_tracker`]: this statement may have waited, and its snapshot is older than the wait.
const ANSWERABLE: &str = r#"
WITH w AS MATERIALIZED (
    SELECT id, infohash, first_seen_at FROM torrents WHERE infohash = ANY ($1)
), k AS MATERIALIZED (
    SELECT DISTINCT ON (x) x AS id, l.worker, l.leased_at, l.id AS lease_id
    FROM liveness_leases l CROSS JOIN LATERAL unnest(l.torrent_ids) AS x
    WHERE x IN (SELECT id FROM w) ORDER BY x, l.id DESC
)
SELECT w.id, w.infohash, w.first_seen_at, s.answered_at IS NOT NULL AS answered, s.dead_streak,
       s.error_streak, coalesce(s.hot_until > now(), false) AS hot, k.lease_id
FROM w JOIN k USING (id) JOIN liveness s ON s.torrent_id = w.id
WHERE k.worker = $2 AND (s.checked_at IS NULL OR s.checked_at < k.leased_at)
ORDER BY s.torrent_id FOR UPDATE OF s
"#;

/// The same without a lease.
const FORCED: &str = r#"
SELECT w.id, w.infohash, w.first_seen_at, s.answered_at IS NOT NULL AS answered, s.dead_streak,
       s.error_streak, coalesce(s.hot_until > now(), false) AS hot, NULL::int8 AS lease_id
FROM torrents w JOIN liveness s ON s.torrent_id = w.id
WHERE w.infohash = ANY ($1)
ORDER BY s.torrent_id FOR UPDATE OF s
"#;

/// Statement `results` of the schema's hot paths, with `dht_only`. `checked_by` stays with the
/// counts: a miss of another checker does not take the name off them.
const RESULTS: &str = r#"
WITH r AS (
    SELECT *, greatest(seeders, peers) AS best, (at AT TIME ZONE 'UTC')::date AS day
    FROM unnest($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
      AS r(id, at, due, answered, seeders, leechers, completed, peers, source, ok, failed, dead,
           err, dht_only)
), u AS (
    UPDATE liveness s SET checked_at = r.at, due_at = r.due, dead_streak = r.dead,
        error_streak = r.err, trackers_ok = r.ok, trackers_failed = r.failed,
        dht_only = r.dht_only,
        checked_by = CASE WHEN r.answered OR s.answered_at IS NULL THEN $15 ELSE s.checked_by END,
        lane = CASE WHEN s.hot_until > now() AND s.lane > 1 THEN s.lane ELSE 0 END,
        hot_until = CASE WHEN s.hot_until > now() THEN s.hot_until END,
        answered_at = CASE WHEN r.answered THEN r.at ELSE s.answered_at END,
        fresh_until = CASE WHEN r.answered THEN r.due ELSE s.fresh_until END,
        source = CASE WHEN r.answered THEN r.source ELSE s.source END,
        seeders = CASE WHEN r.answered THEN r.seeders ELSE s.seeders END,
        leechers = CASE WHEN r.answered THEN r.leechers ELSE s.leechers END,
        completed = CASE WHEN r.answered THEN r.completed ELSE s.completed END,
        dht_peers_est = CASE WHEN r.answered THEN r.peers ELSE s.dht_peers_est END,
        indexed_peers = CASE WHEN r.answered AND peers_moved(s.indexed_peers, r.best)
                             THEN r.best ELSE s.indexed_peers END,
        history_day = CASE WHEN r.answered AND peers_moved(s.history_peers, r.best)
                                AND (s.history_day IS NULL OR s.history_day < r.day)
                           THEN r.day ELSE s.history_day END,
        history_peers = CASE WHEN r.answered AND peers_moved(s.history_peers, r.best)
                                  AND (s.history_day IS NULL OR s.history_day < r.day)
                             THEN r.best ELSE s.history_peers END
    FROM r WHERE s.torrent_id = r.id
    RETURNING s.torrent_id, new.history_day, new.seeders, new.leechers, new.dht_peers_est,
        new.history_day IS DISTINCT FROM old.history_day AS hist,
        new.indexed_peers IS DISTINCT FROM old.indexed_peers AS reindex
), h AS (
    INSERT INTO liveness_history (torrent_id, day, seeders, leechers, dht_peers_est)
    SELECT torrent_id, history_day, seeders, leechers, dht_peers_est FROM u WHERE hist
    ON CONFLICT DO NOTHING RETURNING 1
), c AS (
    INSERT INTO counter_deltas (metric, n)
    SELECT 'liveness_checks', count(*) FROM u HAVING count(*) > 0
), ch AS (
    INSERT INTO search_changes (torrent_id) SELECT torrent_id FROM u WHERE reindex RETURNING 1
)
SELECT (SELECT count(*) FROM h) AS history, (SELECT count(*) FROM ch) AS reindexed
"#;

fn count(v: Option<u32>) -> Option<i32> {
    v.map(|v| i32::try_from(v).unwrap_or(i32::MAX))
}

fn small(v: u16) -> i16 {
    i16::try_from(v).unwrap_or(i16::MAX)
}

/// The best count of an answer. None: nobody answered. `discovery` is no check: a worker has no
/// business sending it.
fn peers_of(l: &Liveness) -> Option<u32> {
    match l.source {
        LivenessSource::None | LivenessSource::Discovery => None,
        _ => l.best_peers(),
    }
}

/// Store the results of a batch, at most once each, and only for torrents that `who` holds (see
/// [`claim`]); others are left out of `accepted`. An answer replaces the counts, a miss keeps them.
/// The next check follows [`schedule::next`]. The time of a check is the moment it is stored, not
/// what the checker says. `infohash` is hex; of two results for one torrent the last counts.
pub async fn record(
    pool: &PgPool,
    who: Checker<'_>,
    results: &[Liveness],
) -> sqlx::Result<Recorded> {
    write(pool, who, ANSWERABLE, results).await
}

/// Store the result of a check somebody asked for (D113), which needs no lease. False: no such
/// torrent. If a checker holds the torrent, its answer will come too late.
pub async fn record_forced(pool: &PgPool, dht: bool, result: &Liveness) -> sqlx::Result<bool> {
    let one = std::slice::from_ref(result);
    let done = write(pool, Checker::server(dht), FORCED, one).await?;
    Ok(done.accepted > 0)
}

async fn write(
    pool: &PgPool,
    who: Checker<'_>,
    rows: &'static str,
    results: &[Liveness],
) -> sqlx::Result<Recorded> {
    let by: HashMap<InfoHash, &Liveness> = results
        .iter()
        .filter_map(|l| Some((l.infohash.parse().ok()?, l)))
        .collect();
    let mut hashes: Vec<InfoHash> = by.keys().copied().collect();
    hashes.sort_unstable();
    let mut sum = Recorded::default();
    for part in hashes.chunks(BATCH) {
        let run = || repeat_on_deadlock(|| write_part(pool, who, rows, part, &by));
        let done = match run().await {
            Err(e) if no_partition(&e) => {
                tracing::warn!("seed checks: no history partition for today, making it");
                make_partitions(&mut *pool.acquire().await?).await?;
                run().await?
            }
            r => r?,
        };
        sum.accepted += done.accepted;
        sum.left += done.left;
        sum.history += done.history;
        sum.reindexed += done.reindexed;
    }
    Ok(sum)
}

async fn write_part(
    pool: &PgPool,
    who: Checker<'_>,
    rows: &'static str,
    hashes: &[InfoHash],
    by: &HashMap<InfoHash, &Liveness>,
) -> sqlx::Result<Recorded> {
    let mut tx = pool.begin().await?;
    plan_for_arrays(&mut tx).await?;
    let mut q = sqlx::query_as(rows).bind(hashes);
    if rows == ANSWERABLE {
        q = q.bind(who.name);
    }
    let held: Vec<Held> = q.fetch_all(&mut *tx).await?;
    if held.is_empty() {
        return Ok(Recorded::default());
    }
    // Read after the locks: later than the lease of every row, however long the wait was.
    let at: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;

    let ids: Vec<i64> = held.iter().map(|h| h.id).collect();
    let tracked = with_tracker(&mut tx, &ids).await?;

    let mut left: Vec<i64> = Vec::new();
    let mut known: Vec<(&Held, &Liveness, Option<u32>)> = Vec::with_capacity(held.len());
    for h in &held {
        let l = by[&h.infohash];
        let peers = peers_of(l);
        if peers.is_none() && !who.dht && !tracked.contains(&h.id) {
            left.push(h.id);
        } else {
            known.push((h, l, peers));
        }
    }

    let mut done = Recorded {
        accepted: held.len() as u64,
        left: left.len() as u64,
        ..Default::default()
    };
    if !known.is_empty() {
        let next: Vec<(DateTime<Utc>, Known)> = known
            .iter()
            .map(|(h, _, peers)| {
                let before = Known {
                    answered: h.answered,
                    dead: h.dead_streak.unsigned_abs(),
                    misses: h.error_streak.unsigned_abs(),
                };
                let age = at.timestamp() - h.first_seen_at.0;
                let jitter = rand::random::<f64>() * 2.0 - 1.0;
                let (ttl, after) = schedule::next(*peers, before, age, h.hot, jitter);
                (at + Duration::from_secs(ttl.unsigned_abs()), after)
            })
            .collect();
        let col = |f: &dyn Fn(&Liveness) -> Option<u32>| -> Vec<Option<i32>> {
            known.iter().map(|(_, l, _)| count(f(l))).collect()
        };
        let num = |f: &dyn Fn(&Liveness) -> u16| -> Vec<i16> {
            known.iter().map(|(_, l, _)| small(f(l))).collect()
        };
        let (history, reindexed): (i64, i64) = sqlx::query_as(RESULTS)
            .bind(known.iter().map(|(h, ..)| h.id).collect::<Vec<_>>())
            .bind(vec![at; known.len()])
            .bind(next.iter().map(|(due, _)| *due).collect::<Vec<_>>())
            .bind(known.iter().map(|(.., p)| p.is_some()).collect::<Vec<_>>())
            .bind(col(&|l| l.seeders))
            .bind(col(&|l| l.leechers))
            .bind(col(&|l| l.completed))
            .bind(col(&|l| l.dht_peers_est))
            .bind(
                known
                    .iter()
                    .map(|(_, l, _)| liveness_source_str(l.source))
                    .collect::<Vec<_>>(),
            )
            .bind(num(&|l| l.trackers_ok))
            .bind(num(&|l| l.trackers_failed))
            .bind(next.iter().map(|(_, k)| small(k.dead)).collect::<Vec<_>>())
            .bind(
                next.iter()
                    .map(|(_, k)| small(k.misses))
                    .collect::<Vec<_>>(),
            )
            .bind(
                known
                    .iter()
                    .map(|(h, l, p)| !tracked.contains(&h.id) && !by_tracker(l, *p))
                    .collect::<Vec<_>>(),
            )
            .bind(Some(who.name).filter(|n| !n.is_empty()))
            .fetch_one(&mut *tx)
            .await?;
        done.history = history.unsigned_abs();
        done.reindexed = reindexed.unsigned_abs();
    }
    let mut leases: Vec<i64> = held.iter().filter_map(|h| h.lease_id).collect();
    if !left.is_empty() {
        sqlx::query(
            "UPDATE liveness SET dht_only = true WHERE torrent_id = ANY ($1) AND NOT dht_only",
        )
        .bind(&left)
        .execute(&mut *tx)
        .await?;
        if !leases.is_empty() {
            give_back(&mut tx, who.name, &left).await?;
        }
    }
    leases.sort_unstable();
    leases.dedup();
    close_leases(&mut tx, &leases).await?;
    tx.commit().await?;
    Ok(done)
}

/// Those of these torrents that list a tracker a seed check can ask. Their rows are locked already
/// (rule 21b): a listing whose transaction locked one first is seen, and one that comes later waits
/// in [`trackers_listed`].
async fn with_tracker(conn: &mut PgConnection, ids: &[i64]) -> sqlx::Result<HashSet<i64>> {
    let rows: Vec<(i64, Vec<String>)> = sqlx::query_as(
        "SELECT k.id, ARRAY(SELECT DISTINCT u FROM listings l, unnest(l.trackers) u
                            WHERE l.torrent_id = k.id)
         FROM unnest($1) AS k(id)",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, trackers)| trackers.iter().any(|t| can_scrape(t)))
        .map(|(id, _)| id)
        .collect())
}

/// What the listings of this transaction change in the schedule of torrents that were known: one
/// that names a tracker opens its torrent to every checker, not only one with DHT, and an older
/// date moves a torrent that was never checked back to its place among the new ones (lane 1 is
/// read by `due_at`, the date it was first seen). For whoever calls
/// [`put_claims`](super::torrents::put_claims): once, with all claims of the transaction, as its
/// **last** statements. The rows are locked by id here, while the claims come by infohash, so
/// writing them claim by claim could deadlock with a batch of results.
///
/// The lock is taken also when the mark is not set: a batch of results that has not seen the listing
/// may be about to set it.
pub async fn trackers_listed(conn: &mut PgConnection, claims: &[Claimed]) -> sqlx::Result<()> {
    let of = |keep: fn(&Claimed) -> bool| -> Vec<i64> {
        claims.iter().filter(|c| keep(c)).map(|c| c.id).collect()
    };
    let ids = of(|c| c.tracker || c.older);
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "SELECT 1 FROM liveness WHERE torrent_id = ANY ($1) ORDER BY torrent_id FOR UPDATE",
    )
    .bind(&ids)
    .execute(&mut *conn)
    .await?;
    // A second statement: it sees the mark that the lock waited for.
    let tracked = of(|c| c.tracker);
    if !tracked.is_empty() {
        sqlx::query(
            "UPDATE liveness SET dht_only = false WHERE torrent_id = ANY ($1) AND dht_only",
        )
        .bind(&tracked)
        .execute(&mut *conn)
        .await?;
    }
    let older = of(|c| c.older);
    if !older.is_empty() {
        sqlx::query(
            "UPDATE liveness s SET due_at = t.first_seen_at FROM torrents t
             WHERE t.id = s.torrent_id AND s.torrent_id = ANY ($1) AND s.lane = 1",
        )
        .bind(&older)
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// A tracker answered: its own, or a public one that knows the torrent.
fn by_tracker(l: &Liveness, peers: Option<u32>) -> bool {
    peers.is_some() && matches!(l.source, LivenessSource::Udp | LivenessSource::Http)
}

// ---------------------------------------------------------------------------------------------
// Boosts
// ---------------------------------------------------------------------------------------------

/// Why a torrent should be checked sooner. The value is its lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Boost {
    /// Shown in the results of a plain search. Checked once if its counts are older than 12 h; it
    /// does not become hot, and showing it again before that check changes nothing.
    Shown = 2,
    /// Matches a saved search: hot, and due when its counts are older than 6 h.
    Saved = 3,
    /// Somebody opened it: hot, and due when its counts are older than 1 h.
    Opened = 4,
}

impl Boost {
    /// Counts older than this are checked again now.
    fn stale(self) -> Duration {
        Duration::from_secs(3600)
            * match self {
                Boost::Shown => 12,
                Boost::Saved => 6,
                Boost::Opened => 1,
            }
    }

    /// How long the torrent stays hot (checked every 6 h).
    fn hot(self) -> Option<Duration> {
        (self != Boost::Shown).then_some(Duration::from_secs(3 * 86_400))
    }
}

/// Statement `boost` of the schema's hot paths. $4 is null for [`Boost::Shown`], which only touches
/// rows it brings forward. Counts from discovery age from the discovery.
const BOOST: &str = r#"
WITH k AS MATERIALIZED (
    SELECT s.torrent_id, b.lane, b.stale, b.hot
    FROM unnest($1, $2, $3, $4) AS b(id, lane, stale, hot) JOIN liveness s ON s.torrent_id = b.id
    WHERE b.hot IS NOT NULL
       OR (s.lane < b.lane
           AND coalesce(s.checked_at, s.answered_at, '-infinity') <= now() - b.stale)
    ORDER BY s.torrent_id FOR UPDATE OF s
)
UPDATE liveness s SET lane = greatest(s.lane, k.lane),
    hot_until = greatest(s.hot_until, now() + k.hot),
    due_at = least(s.due_at, coalesce(s.checked_at, s.answered_at, now()) + k.stale)
FROM k WHERE s.torrent_id = k.torrent_id
"#;

/// Boosts waiting to be written. The API only adds to this, so a search never waits for a write.
#[derive(Debug, Default)]
pub struct Boosts(Mutex<HashMap<InfoHash, Boost>>);

impl Boosts {
    pub fn add(&self, hashes: impl IntoIterator<Item = InfoHash>, why: Boost) {
        let mut pending = self.0.lock().unwrap();
        for h in hashes {
            if pending.len() >= MAX_PENDING_BOOSTS && !pending.contains_key(&h) {
                break;
            }
            let b = pending.entry(h).or_insert(why);
            *b = (*b).max(why);
        }
    }

    /// Write them; the strongest reason counts, unknown torrents are left out. Returns the number
    /// of torrents changed.
    pub async fn flush(&self, pool: &PgPool) -> sqlx::Result<u64> {
        let pending: Vec<(InfoHash, Boost)> = std::mem::take(&mut *self.0.lock().unwrap())
            .into_iter()
            .collect();
        let mut n = 0;
        for part in pending.chunks(BATCH) {
            let hashes: Vec<InfoHash> = part.iter().map(|(h, _)| *h).collect();
            let ids = ids_of(pool, &hashes).await?;
            let rows: Vec<(i64, Boost)> = part
                .iter()
                .filter_map(|(h, b)| Some((*ids.get(h)?, *b)))
                .collect();
            if rows.is_empty() {
                continue;
            }
            n += repeat_on_deadlock(|| async {
                Ok(sqlx::query(BOOST)
                    .bind(rows.iter().map(|r| r.0).collect::<Vec<_>>())
                    .bind(rows.iter().map(|r| r.1 as i16).collect::<Vec<_>>())
                    .bind(rows.iter().map(|r| r.1.stale()).collect::<Vec<_>>())
                    .bind(rows.iter().map(|r| r.1.hot()).collect::<Vec<_>>())
                    .execute(pool)
                    .await?
                    .rows_affected())
            })
            .await?;
        }
        Ok(n)
    }
}

// ---------------------------------------------------------------------------------------------
// The daemon of `serve`
// ---------------------------------------------------------------------------------------------

/// One batch of the server's own checks. None: nothing is due.
#[derive(Clone, Debug)]
pub struct OwnBatch {
    /// Torrents claimed: below the limit, the queue is empty.
    pub claimed: usize,
    pub recorded: Recorded,
    pub report: BatchReport,
}

/// Claim, scrape and record up to `limit` torrents as the server itself.
pub async fn run_batch(
    pool: &PgPool,
    scraper: &Scraper,
    limit: usize,
) -> sqlx::Result<Option<OwnBatch>> {
    let who = Checker::server(scraper.config().use_dht);
    let due = claim(pool, who, limit, OWN_LEASE).await?;
    if due.is_empty() {
        return Ok(None);
    }
    let claimed = due.len();
    let items: Vec<(String, Vec<String>)> = due
        .into_iter()
        .map(|d| (d.infohash.to_string(), d.trackers))
        .collect();
    let (results, report) = scraper.check(&items, magnetar_core::now()).await;
    let recorded = settle(pool, who, results, &report).await?;
    Ok(Some(OwnBatch {
        claimed,
        recorded,
        report,
    }))
}

/// Store what a batch of a checker's own found. A torrent nobody could be asked about
/// ([`BatchReport::no_room`]) was not checked: no miss is recorded for it, it leaves the lease and
/// stays due where it was.
pub async fn settle(
    pool: &PgPool,
    who: Checker<'_>,
    mut results: Vec<Liveness>,
    report: &BatchReport,
) -> sqlx::Result<Recorded> {
    let unasked: HashSet<InfoHash> = (report.no_room.iter())
        .filter_map(|h| h.parse().ok())
        .collect();
    results.retain(|r| !(r.infohash.parse::<InfoHash>()).is_ok_and(|h| unasked.contains(&h)));
    let recorded = record(pool, who, &results).await?;
    if !unasked.is_empty() {
        release(pool, who.name, &unasked.into_iter().collect::<Vec<_>>()).await?;
    }
    Ok(recorded)
}

/// One pass of the seed-check daemon. The boosts are always written, because workers check too;
/// `own_checks` false leaves out only the batch of the server itself.
pub async fn pass(
    pool: &PgPool,
    scraper: &Scraper,
    boosts: &Boosts,
    own_checks: bool,
    limit: usize,
) -> sqlx::Result<Option<OwnBatch>> {
    if let Err(e) = boosts.flush(pool).await {
        tracing::warn!("seed checks: boosts: {e}");
    }
    if !own_checks {
        return Ok(None);
    }
    run_batch(pool, scraper, limit).await
}

/// Hourly, and at start, whether or not the server checks torrents itself: history partitions, old
/// leases, the totals of the status page. `maintenance`: a connection of [`super::pools::maintenance`].
pub async fn housekeeping(maintenance: &mut PgConnection, pool: &PgPool) {
    match make_partitions(maintenance).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("seed checks: {n} history partitions made or dropped"),
        Err(e) => tracing::warn!("seed checks: history partitions: {e}"),
    }
    if let Err(e) = prune_leases(pool).await {
        tracing::warn!("seed checks: old leases: {e}");
    }
    if let Err(e) = count_totals(pool).await {
        tracing::warn!("seed checks: totals: {e}");
    }
}

/// Make the coming partitions of the history and drop the old ones. Returns how many changed.
pub async fn make_partitions(conn: &mut PgConnection) -> sqlx::Result<i32> {
    use sqlx::Connection as _;
    let mut tx = conn.begin().await?;
    // Two at once would both find a partition missing.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(PARTITIONS_LOCK)
        .execute(&mut *tx)
        .await?;
    let n = sqlx::query_scalar("SELECT liveness_history_partitions()")
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(n)
}

/// A history point has no partition: `housekeeping` has not run for weeks.
fn no_partition(e: &sqlx::Error) -> bool {
    e.as_database_error().is_some_and(|d| {
        d.code().is_some_and(|c| c == "23514")
            && d.table() == Some("liveness_history")
            && d.constraint().is_none()
    })
}

/// What [`recheck_worker`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RecheckReport {
    /// Torrents whose counts came from the worker, or its check when nobody ever answered.
    pub torrents: u64,
}

/// `magnetar-server recheck-worker <name>`, after a leaked token or a faulty worker (API-6): every
/// torrent whose counts came from this worker is due now, its counts are no longer shown as current,
/// and its streaks are forgotten; the same for one that has no answer yet and was checked by it
/// last. Remove its token, restart the server, then run it: until then the worker goes on
/// reporting. Points it added to the history stay until their partition goes. Can be run again.
pub async fn recheck_worker(pool: &PgPool, worker: &str) -> sqlx::Result<RecheckReport> {
    let top: i64 = sqlx::query_scalar("SELECT coalesce(max(torrent_id), 0) FROM liveness")
        .fetch_one(pool)
        .await?;
    let mut report = RecheckReport::default();
    let mut after = 0;
    while after < top {
        let upto = after + RECHECK_WINDOW;
        report.torrents += repeat_on_deadlock(|| async {
            Ok(sqlx::query(
                "WITH k AS MATERIALIZED (
                     SELECT torrent_id FROM liveness
                     WHERE torrent_id > $1 AND torrent_id <= $2 AND checked_by = $3
                     ORDER BY torrent_id FOR UPDATE
                 )
                 UPDATE liveness s SET due_at = least(s.due_at, now()),
                     -- least() alone would give an end to an answer that does not exist
                     fresh_until = CASE WHEN s.answered_at IS NOT NULL
                                        THEN least(s.fresh_until, now()) END,
                     dead_streak = 0, error_streak = 0
                 FROM k WHERE s.torrent_id = k.torrent_id",
            )
            .bind(after)
            .bind(upto)
            .bind(worker)
            .execute(pool)
            .await?
            .rows_affected())
        })
        .await?;
        after = upto;
    }
    Ok(report)
}

// ---------------------------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------------------------

#[derive(FromRow)]
struct LiveRow {
    id: i64,
    infohash: InfoHash,
    seeders: Option<i32>,
    leechers: Option<i32>,
    completed: Option<i32>,
    dht_peers_est: Option<i32>,
    source: String,
    trackers_ok: i16,
    trackers_failed: i16,
    at: Ts,
    until: Ts,
}

fn unsigned(v: Option<i32>) -> Option<u32> {
    v.and_then(|v| u32::try_from(v).ok())
}

impl From<LiveRow> for Liveness {
    fn from(r: LiveRow) -> Self {
        Liveness {
            infohash: r.infohash.to_string(),
            seeders: unsigned(r.seeders),
            leechers: unsigned(r.leechers),
            completed: unsigned(r.completed),
            dht_peers_est: unsigned(r.dht_peers_est),
            source: liveness_source(&r.source),
            trackers_ok: r.trackers_ok.unsigned_abs(),
            trackers_failed: r.trackers_failed.unsigned_abs(),
            checked_at: r.at.0,
            expires_at: r.until.0,
        }
    }
}

/// The last answer of these torrents, by id: the seed counts of a page of hits. `checked_at` is when
/// the counts were learned, `expires_at` how long they count as current. A torrent that was checked
/// but never answered has source `none`; one that was never checked is left out.
pub async fn by_ids(ex: impl PgExecutor<'_>, ids: &[i64]) -> sqlx::Result<HashMap<i64, Liveness>> {
    let rows: Vec<LiveRow> = sqlx::query_as(
        "SELECT t.id, t.infohash, s.seeders, s.leechers, s.completed, s.dht_peers_est, s.source,
                s.trackers_ok, s.trackers_failed, coalesce(s.answered_at, s.checked_at) AS at,
                coalesce(s.fresh_until, s.due_at) AS until
         FROM liveness s JOIN torrents t ON t.id = s.torrent_id
         WHERE s.torrent_id = ANY ($1) AND coalesce(s.answered_at, s.checked_at) IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(ex)
    .await?;
    Ok(rows.into_iter().map(|r| (r.id, r.into())).collect())
}

/// [`by_ids`] for one infohash.
pub async fn get(pool: &PgPool, infohash: InfoHash) -> sqlx::Result<Option<Liveness>> {
    let Some(id) = ids_of(pool, &[infohash]).await?.remove(&infohash) else {
        return Ok(None);
    };
    Ok(by_ids(pool, &[id]).await?.remove(&id))
}

#[derive(FromRow)]
struct PointRow {
    day: NaiveDate,
    seeders: Option<i32>,
    leechers: Option<i32>,
    dht_peers_est: Option<i32>,
}

#[derive(FromRow)]
struct LastRow {
    torrent_id: i64,
    now: Ts,
    answered_at: Option<Ts>,
    seeders: Option<i32>,
    leechers: Option<i32>,
    dht_peers_est: Option<i32>,
}

/// Seed counts over the last `days`, oldest first; empty when nobody answered in that time. None:
/// unknown infohash.
///
/// The table holds one point per change, at most one a day, so the chart needs its two ends: the
/// value a change before the window left behind is put at the start of the window, and the last
/// answer is the last point, at its own time. Peers seen at discovery are not a check: no point.
pub async fn history(
    pool: &PgPool,
    infohash: InfoHash,
    days: u32,
) -> sqlx::Result<Option<LivenessHistory>> {
    let days = days.clamp(1, HISTORY_DAYS);
    let last: Option<LastRow> = sqlx::query_as(
        "SELECT s.torrent_id, now() AS now, s.seeders, s.leechers, s.dht_peers_est,
                CASE WHEN s.source <> 'discovery' THEN s.answered_at END AS answered_at
         FROM torrents t JOIN liveness s ON s.torrent_id = t.id WHERE t.infohash = $1",
    )
    .bind(infohash)
    .fetch_optional(pool)
    .await?;
    let Some(last) = last else {
        return Ok(None);
    };
    let from = last.now.0 - i64::from(days) * 86_400;
    let mut out = LivenessHistory {
        infohash: infohash.to_string(),
        points: Vec::new(),
        keep_days: HISTORY_DAYS,
    };
    let Some(answered) = last.answered_at.map(|t| t.0).filter(|at| *at >= from) else {
        return Ok(Some(out));
    };
    let rows: Vec<PointRow> = sqlx::query_as(
        "WITH d AS (SELECT (to_timestamp($2) AT TIME ZONE 'UTC')::date AS first)
         SELECT day, seeders, leechers, dht_peers_est FROM liveness_history, d
         WHERE torrent_id = $1
           AND day >= coalesce((SELECT max(day) FROM liveness_history, d
                                WHERE torrent_id = $1 AND day <= first), first)
         ORDER BY day",
    )
    .bind(last.torrent_id)
    .bind(from)
    .fetch_all(pool)
    .await?;
    let midnight = answered - answered.rem_euclid(86_400);
    for r in rows {
        let at = r.day.and_time(Default::default()).and_utc().timestamp();
        // The point of the last day is the last answer, or an earlier one of that day.
        if at < midnight {
            out.points.push(LivenessPoint {
                at: at.max(from),
                seeders: unsigned(r.seeders),
                leechers: unsigned(r.leechers),
                peers_est: unsigned(r.dht_peers_est),
            });
        }
    }
    out.points.push(LivenessPoint {
        at: answered,
        seeders: unsigned(last.seeders),
        leechers: unsigned(last.leechers),
        peers_est: unsigned(last.dht_peers_est),
    });
    Ok(Some(out))
}

/// Key in `app_state`.
const TOTALS: &str = "liveness_totals";

/// Counted over the whole table, so only once an hour (READ-7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, FromRow, Serialize, Deserialize)]
#[serde(default)]
struct Totals {
    torrents: i64,
    never_checked: i64,
    due_now: i64,
    alive: i64,
    dead: i64,
    unknown: i64,
}

/// Count the totals of [`stats`] again, unless that was done in the last hour. One read of
/// `liveness`.
pub async fn count_totals(pool: &PgPool) -> sqlx::Result<bool> {
    let fresh: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM app_state
                        WHERE key = $1 AND updated_at > now() - interval '59 minutes')",
    )
    .bind(TOTALS)
    .fetch_one(pool)
    .await?;
    if fresh {
        return Ok(false);
    }
    let t: Totals = sqlx::query_as(
        "SELECT count(*) AS torrents,
                count(*) FILTER (WHERE checked_at IS NULL AND answered_at IS NULL) AS never_checked,
                count(*) FILTER (WHERE due_at <= now()) AS due_now,
                count(*) FILTER (WHERE greatest(seeders, dht_peers_est) > 0) AS alive,
                count(*) FILTER (WHERE greatest(seeders, dht_peers_est) = 0) AS dead,
                count(*) FILTER (WHERE checked_at IS NOT NULL AND answered_at IS NULL) AS unknown
         FROM liveness",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO app_state (key, doc) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET doc = EXCLUDED.doc, updated_at = now()",
    )
    .bind(TOTALS)
    .bind(Json(t))
    .execute(pool)
    .await?;
    Ok(true)
}

/// Seed checks for `/api/v1/stats`, from two small reads: the totals of the last hour, and the checks
/// of the last hour and day from the hourly series (checks, not distinct torrents). The caller adds
/// what only the process knows: `enabled`, trackers, DHT nodes, last batch.
pub async fn stats(ex: impl PgExecutor<'_>) -> sqlx::Result<LivenessStats> {
    // `age`: hours since the bucket began. The oldest one counts for the part inside the window.
    let (totals, day, hour): (Option<Json<Totals>>, i64, i64) = sqlx::query_as(
        "SELECT (SELECT doc FROM app_state WHERE key = $1),
                coalesce(round(sum(value * greatest(0, least(1, 25 - age)))), 0)::int8,
                coalesce(round(sum(value * greatest(0, least(1, 2 - age)))), 0)::int8
         FROM (SELECT value, extract(epoch FROM now() - bucket_at) / 3600 AS age FROM stats_series
               WHERE metric = 'liveness_checks' AND bucket_at > now() - interval '25 hours') b",
    )
    .bind(TOTALS)
    .fetch_one(ex)
    .await?;
    let t = totals.map(|t| t.0).unwrap_or_default();
    Ok(LivenessStats {
        torrents: t.torrents.unsigned_abs(),
        never_checked: t.never_checked.unsigned_abs(),
        due_now: t.due_now.unsigned_abs(),
        checked_24h: day.unsigned_abs(),
        checks_per_hour: hour.unsigned_abs(),
        alive: t.alive.unsigned_abs(),
        dead: t.dead.unsigned_abs(),
        unknown: t.unknown.unsigned_abs(),
        ..Default::default()
    })
}
