//! DHT triage (docs/DHT.md): sighted hashes against the block list, the torrents and
//! `dht_seen`, which holds the hashes that did not become a torrent; and the job that keeps that table
//! small.
//!
//! **Locks.** Every writer takes the rows of a batch in order of infohash (rule 21a). [`triage`] does it
//! in its one statement; a transaction with several statements calls [`lock_held`] first. The job skips
//! rows that somebody holds.

use std::collections::HashSet;
use std::time::Duration;

use magnetar_core::dht::Via;
use magnetar_core::hash::InfoHash;
use sqlx::{PgConnection, PgExecutor, PgPool};
use tokio::sync::watch;

use super::jobs::{Ended, Jobs, Plan, RETRY_PAUSE, Walk};
use super::pools::{commit_durably, repeat_on_deadlock};
use crate::daemons::stop_requested;
use crate::db::errors::error_class;
use crate::geo::GeoCode;

// ---------------------------------------------------------------------------------------------
// Triage
// ---------------------------------------------------------------------------------------------

/// A hash heard of on the DHT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sighting {
    pub hash: InfoHash,
    pub via: Via,
    /// Country and network of the node that named it (D101: codes only, never an address). None: not
    /// resolved, so the torrent will not be on the crawl map.
    pub geo: Option<GeoCode>,
}

/// On whose behalf a batch is triaged.
#[derive(Clone, Copy, Debug, Default)]
pub struct For<'a> {
    /// The crawl worker that will hold the queued hashes (D113), 1 to 32 bytes: only it may upload a
    /// result for them. None: nobody in particular.
    pub worker: Option<&'a str>,
    /// Queue hashes of torrents that are known already.
    pub fetch_known: bool,
    /// Rows this batch may add, for the hourly cap of a worker (D113). Hashes that are due again do not
    /// count. None: no limit.
    pub new_limit: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Triaged {
    pub blocked: u64,
    pub known: u64,
    /// Hashes to fetch now: new, or due again.
    pub queued: Vec<InfoHash>,
    /// Of `queued`, those that were not in `dht_seen`.
    pub fresh: u64,
    /// New hashes left out by `new_limit`.
    pub capped: u64,
}

/// Statement `triage` of the schema's hot paths.
const TRIAGE: &str = r#"
WITH input AS (
    SELECT DISTINCT ON (h) h, via, cc, asn
    FROM unnest($1, $2, $3, $4) AS u(h, via, cc, asn)
    WHERE octet_length(h) = 20 ORDER BY h, (via = 1) DESC
), cls AS (                                          -- may: same condition as the upsert below
    SELECT i.*,
           EXISTS (SELECT 1 FROM blocked_infohashes b WHERE b.infohash = i.h) AS blocked,
           (NOT $5 AND EXISTS (SELECT 1 FROM torrents t WHERE t.infohash = i.h)) AS known,
           d.infohash IS NOT NULL AS present,
           ((d.status IN (0, 2) AND d.next_attempt_at <= now())
            OR (d.status = 2 AND i.via = 1 AND d.last_seen_at <= now() - interval '10 minutes'))
           AND ($6 IS NULL OR d.holder IS NULL OR d.holder = $6
                OR d.next_attempt_at <= now() - interval '1 hour') AS may
    FROM input i LEFT JOIN dht_seen d ON d.infohash = i.h
), pick AS (
    -- A hash that is present and may not change stays out: ON CONFLICT would lock its row.
    SELECT h, via, cc, asn FROM cls WHERE NOT blocked AND NOT known AND present AND may
    UNION ALL
    (SELECT h, via, cc, asn FROM cls WHERE NOT blocked AND NOT known AND NOT present
     ORDER BY h LIMIT $7)
), up AS (
    INSERT INTO dht_seen AS s (infohash, first_seen_at, last_seen_at, next_attempt_at, via, status,
                               src_cc, src_asn, holder)
    SELECT h, now(), now(), now() + interval '1 hour', via, 0, cc, asn, $6 FROM pick ORDER BY h
    ON CONFLICT (infohash) DO UPDATE SET last_seen_at = EXCLUDED.last_seen_at, status = 0,
        via = EXCLUDED.via, next_attempt_at = EXCLUDED.next_attempt_at, holder = EXCLUDED.holder,
        src_cc = coalesce(s.src_cc, EXCLUDED.src_cc),
        src_asn = CASE WHEN s.src_cc IS NULL THEN EXCLUDED.src_asn ELSE s.src_asn END
    WHERE ((s.status IN (0, 2) AND s.next_attempt_at <= now())
           OR (s.status = 2 AND EXCLUDED.via = 1
               AND s.last_seen_at <= now() - interval '10 minutes'))
      AND (EXCLUDED.holder IS NULL OR s.holder IS NULL OR s.holder = EXCLUDED.holder
           OR s.next_attempt_at <= now() - interval '1 hour')
    RETURNING s.infohash, s.via, old.infohash IS NULL AS fresh
), cnt AS (
    INSERT INTO counter_deltas (metric, n)
    SELECT (ARRAY['dht_seen_sample', 'dht_seen_announce', 'dht_seen_get_peers'])[via + 1], count(*)
    FROM up WHERE fresh GROUP BY via
)
SELECT (SELECT count(*) FROM cls WHERE blocked) AS blocked,
       (SELECT count(*) FROM cls WHERE known AND NOT blocked) AS known,
       ARRAY(SELECT infohash FROM up) AS queued,
       (SELECT count(*) FROM up WHERE fresh) AS fresh,
       (SELECT count(*) FROM cls WHERE NOT blocked AND NOT known AND NOT present) AS unseen
"#;

/// One statement for a batch. A hash that is blocked or known is dropped; one that is in `dht_seen` and
/// not due too, but an announce (a live peer) brings a failed one back 10 minutes after it was last
/// queued. The others are queued for an hour, the time the worker has to upload the result; after that
/// they are due again.
///
/// A row of another worker is taken over only an hour after it was due, because its holder is gone then
/// (D113). A row that is queued again keeps its attempts, its first sighting and its first country.
///
/// Of the same hash twice in a batch the announce counts; of the same hash in two batches at once, one
/// gets it.
pub async fn triage(pool: &PgPool, batch: &[Sighting], by: For<'_>) -> sqlx::Result<Triaged> {
    let hashes: Vec<InfoHash> = batch.iter().map(|s| s.hash).collect();
    let vias: Vec<i16> = batch.iter().map(|s| s.via.code()).collect();
    let ccs: Vec<Option<String>> = batch.iter().map(|s| s.geo.map(|g| g.cc_text())).collect();
    let asns: Vec<Option<i32>> = batch
        .iter()
        .map(|s| s.geo.map(|g| i32::try_from(g.asn).unwrap_or(0)))
        .collect();
    let limit = by.new_limit.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
    let (blocked, known, queued, fresh, unseen): (i64, i64, Vec<InfoHash>, i64, i64) =
        repeat_on_deadlock(|| async {
            sqlx::query_as(TRIAGE)
                .bind(&hashes)
                .bind(&vias)
                .bind(&ccs)
                .bind(&asns)
                .bind(by.fetch_known)
                .bind(by.worker)
                .bind(limit)
                .fetch_one(pool)
                .await
        })
        .await?;
    Ok(Triaged {
        blocked: blocked.unsigned_abs(),
        known: known.unsigned_abs(),
        queued,
        fresh: fresh.unsigned_abs(),
        capped: limit.map_or(0, |l| (unseen - l).max(0).unsigned_abs()),
    })
}

// ---------------------------------------------------------------------------------------------
// What a worker holds
// ---------------------------------------------------------------------------------------------

/// The hashes that `worker` holds: queued by its own triage. Only for these may it upload anything
/// (D113). Read before an upload is verified; the writers look again under a lock ([`lock_held`]).
pub async fn held(
    ex: impl PgExecutor<'_>,
    worker: &str,
    hashes: &[InfoHash],
) -> sqlx::Result<HashSet<InfoHash>> {
    let rows: Vec<InfoHash> = sqlx::query_scalar(
        "SELECT infohash FROM dht_seen WHERE infohash = ANY($1) AND status = 0 AND holder = $2",
    )
    .bind(hashes)
    .bind(worker)
    .fetch_all(ex)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Lock the rows of these hashes for the rest of the transaction, in key order, before any other
/// statement of it touches `dht_seen`. Returns those still queued for `worker` (None: for nobody) once
/// the lock is there: between [`held`] and now another upload of the same results may have been
/// written, or another worker may have taken the hash over.
pub(super) async fn lock_held(
    conn: &mut PgConnection,
    worker: Option<&str>,
    hashes: &[InfoHash],
) -> sqlx::Result<HashSet<InfoHash>> {
    let rows: Vec<(InfoHash, bool)> = sqlx::query_as(
        "SELECT infohash, status = 0 AND holder IS NOT DISTINCT FROM $2 FROM dht_seen
         WHERE infohash = ANY($1) ORDER BY infohash FOR UPDATE",
    )
    .bind(hashes)
    .bind(worker)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().filter(|r| r.1).map(|r| r.0).collect())
}

/// Hashes that the block list of a worker stopped, each with the version of its rules: blocked with
/// origin `worker` and no longer queued. Only those the worker holds; returns how many. The origin
/// keeps a worker's word apart from the server's own verdict: it stops triage, does not hide a Nostr
/// torrent, and can be cleared after a token leak (D113).
pub async fn worker_blocked(
    pool: &PgPool,
    worker: &str,
    reports: &[(InfoHash, i16)],
) -> sqlx::Result<u64> {
    if reports.is_empty() {
        return Ok(0);
    }
    let hashes: Vec<InfoHash> = reports.iter().map(|r| r.0).collect();
    repeat_on_deadlock(|| async {
        let mut tx = pool.begin().await?;
        commit_durably(&mut tx).await?;
        let held = lock_held(&mut tx, Some(worker), &hashes).await?;
        let (h, v): (Vec<InfoHash>, Vec<i16>) = reports
            .iter()
            .filter(|r| held.contains(&r.0))
            .copied()
            .unzip();
        sqlx::query(
            "INSERT INTO blocked_infohashes (infohash, rule_version, origin)
             SELECT h, v, 'worker' FROM unnest($1, $2) AS u(h, v) ORDER BY h
             ON CONFLICT (infohash) DO NOTHING",
        )
        .bind(&h)
        .bind(&v)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM dht_seen WHERE infohash = ANY($1)")
            .bind(&h)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(held.len() as u64)
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Job dht_seen.prune
// ---------------------------------------------------------------------------------------------

/// Rows `dht_seen` may hold before failures are forgotten sooner: about 3.6 GB.
pub const SEEN_MAX_ROWS: u64 = 20_000_000;
/// How long a queued or failed row stays after it was due, and the least when the table is too large.
const KEEP: Duration = Duration::from_secs(7 * 86_400);
const KEEP_MIN: Duration = Duration::from_secs(3600);
/// Heap blocks per step (4 MB, up to about 40,000 rows).
const PRUNE_BLOCKS: i64 = 500;
/// Heap blocks read to estimate the number of rows and their age.
const SAMPLE_BLOCKS: i64 = 1000;
/// Rows grow older while a pass runs: those that may stay must not go for that.
const PASS_TIME: Duration = Duration::from_secs(60);
/// Time between two passes, and while the table is too large.
const PRUNE_EVERY: Duration = Duration::from_secs(6 * 3600);
const PRUNE_EVERY_FULL: Duration = Duration::from_secs(3600);
/// How often [`prune_loop`] looks at the table.
const PRUNE_LOOK: Duration = Duration::from_secs(600);

/// Statement `prune_seen` of the schema's hot paths.
const PRUNE: &str = r#"
DELETE FROM dht_seen WHERE ctid = ANY (ARRAY(
    SELECT ctid FROM dht_seen WHERE ctid >= $1::tid AND ctid < $2::tid
      AND CASE WHEN status IN (0, 2) THEN coalesce(next_attempt_at, last_seen_at)
                                          < now() - make_interval(secs => $3)
               ELSE last_seen_at < now() - interval '90 days' END
    FOR UPDATE SKIP LOCKED))
"#;

/// $1 per cent of the blocks, $2 rows that may stay among those. `age`: seconds since the first row
/// that may stay was due, the rows due longest being the first to go; null when even all queued and
/// failed rows are not enough.
const SAMPLE: &str = r#"
WITH s AS MATERIALIZED (
    SELECT status IN (0, 2) AS open, coalesce(next_attempt_at, last_seen_at) AS due
    FROM dht_seen TABLESAMPLE SYSTEM ($1)
), n AS (
    SELECT count(*) AS found, greatest(count(*) - $2, 0) AS over FROM s
)
SELECT found, over,
       (SELECT floor(extract(epoch FROM now() - due))::bigint FROM s WHERE open
        ORDER BY due OFFSET (SELECT over FROM n) LIMIT 1) AS age
FROM n
"#;

/// Walk `dht_seen.prune`: one pass over the heap of `dht_seen`, by block range, because the table has no
/// index on time (that would cost a write for each status change). Final verdicts go 90 days after the
/// hash was last queued. Queued and failed rows go 7 days after they were due, sooner when the table is
/// over its row budget: then the ones due longest, but none before an hour. A fourth failure, which is
/// never due again, counts from when it was last queued, so it goes too: seen once more after that, the
/// hash is new and may be fetched four times again.
#[derive(Clone, Debug)]
pub struct Prune {
    /// Rows in the table, estimated from a sample (exact for a small table).
    pub rows: u64,
    /// How long a queued or failed row is kept after it was due.
    pub keep: Duration,
    pub removed: u64,
    blocks: i64,
}

impl Prune {
    /// Look at the table and decide what this pass removes.
    pub async fn new(pool: &PgPool, max_rows: u64) -> sqlx::Result<Self> {
        let blocks: i64 = sqlx::query_scalar(
            "SELECT pg_relation_size('dht_seen') / current_setting('block_size')::bigint",
        )
        .fetch_one(pool)
        .await?;
        let share = (SAMPLE_BLOCKS as f64 / blocks.max(1) as f64).min(1.0);
        let (found, over, age): (i64, i64, Option<i64>) = sqlx::query_as(SAMPLE)
            .bind((share * 100.0) as f32)
            .bind((max_rows as f64 * share) as i64)
            .fetch_one(pool)
            .await?;
        let keep = if over == 0 {
            KEEP
        } else {
            let age = Duration::from_secs(age.and_then(|a| u64::try_from(a).ok()).unwrap_or(0));
            (age + PASS_TIME).clamp(KEEP_MIN, KEEP)
        };
        Ok(Self {
            rows: (found as f64 / share) as u64,
            keep,
            removed: 0,
            blocks,
        })
    }
}

impl Walk for Prune {
    fn plan(&self) -> Plan {
        Plan {
            end: Some(self.blocks),
            again_after: Some(if self.keep < KEEP {
                PRUNE_EVERY_FULL
            } else {
                PRUNE_EVERY
            }),
            ..Plan::new("dht_seen.prune", 1)
        }
    }

    /// `after` is the first block of the step.
    async fn step(&mut self, pool: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
        let to = after + PRUNE_BLOCKS;
        self.removed += sqlx::query(PRUNE)
            .bind(format!("({after},0)"))
            .bind(format!("({to},0)"))
            .bind(self.keep.as_secs_f64())
            .execute(pool)
            .await?
            .rows_affected();
        Ok(Some(to))
    }
}

/// Body of the job in `serve`: a pass every 6 hours, every hour while the table is over `max_rows`. The
/// time of the last pass is in `jobs`, so a restart does not begin another one.
pub async fn prune_loop(jobs: Jobs, pool: PgPool, max_rows: u64, mut stop: watch::Receiver<bool>) {
    loop {
        let pass = async {
            let mut walk = Prune::new(&pool, max_rows).await?;
            let ended = jobs.run(&mut walk).await?;
            sqlx::Result::Ok((ended, walk))
        };
        let pause = match pass.await {
            Ok((Ended::Stopped, _)) => return,
            Ok((ended, walk)) => {
                if ended == Ended::Finished {
                    tracing::info!(
                        "dht_seen: about {} rows, {} removed (kept {} h after they were due)",
                        walk.rows,
                        walk.removed,
                        walk.keep.as_secs() / 3600
                    );
                }
                PRUNE_LOOK
            }
            Err(e) => {
                tracing::warn!("job dht_seen.prune: {}", error_class(&e));
                RETRY_PAUSE
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            _ = stop_requested(&mut stop) => return,
        }
    }
}
