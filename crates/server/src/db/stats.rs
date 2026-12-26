//! Counters and hourly series: `counter_deltas`, `counters`, `stats_series`, and the totals the
//! API shows . Only `counters_fold()` writes `counters` (rule 15).
//!
//! Writers append to `counter_deltas`; [`stats_loop`] folds them every [`FOLD_EVERY`]. The series
//! and the route counts lag by that much; the torrent total adds what is not folded yet.

use std::sync::Arc;
use std::time::{Duration, Instant};

use magnetar_core::api::{
    CrawlerStatus, LivenessStats, RelayHealth, SearchIndexStatus, StatsHealth, Timeseries,
    TimeseriesPoint, TimeseriesSet,
};
use magnetar_core::error::Result;
use magnetar_core::hash::Key32;
use magnetar_core::model::StoreStats;
use sqlx::{FromRow, PgConnection, PgExecutor, PgPool};
use tokio::sync::watch;

use super::types::Ts;
use crate::daemons::stop_requested;
use crate::db::errors::db;
use crate::stats::{
    Cache, DB_SIZE, KEEP_DAYS, SeriesRequest, StatsService, TORRENTS_ADDED, TORRENTS_PUBLISHED,
    TORRENTS_TOTAL, fill, running_total, series_request,
};

pub const FOLD_EVERY: Duration = Duration::from_secs(30);
/// Gauges are sampled this often.
const SAMPLE_EVERY: Duration = Duration::from_secs(600);
/// How often the daily count and the pruning are looked at.
const DAILY_CHECK_EVERY: Duration = Duration::from_secs(3600);
/// How long the ranking of the publishers is kept.
pub const PUBLISHERS_TTL: Duration = Duration::from_secs(300);
/// How long the totals of `GET /api/v1/stats` are kept.
pub const TOTALS_TTL: Duration = Duration::from_secs(30);

const HOUR: i64 = 3600;
const DAY: i64 = 86400;
/// `app_state` key: when `torrents_published` was last counted.
const PUBLISHED_AT: &str = "stats_published_at";

// ---------------------------------------------------------------------------------------------
// Counters
// ---------------------------------------------------------------------------------------------

/// Count `n` of `metric`. A failure is logged, never returned: a chart is not worth failing a
/// crawl for. A batch writer appends to `counter_deltas` in its own statement instead.
pub async fn bump(pool: &PgPool, metric: &str, n: i64) {
    if n <= 0 {
        return;
    }
    if let Err(e) = sqlx::query("INSERT INTO counter_deltas (metric, n) VALUES ($1, $2)")
        .bind(metric)
        .bind(n)
        .execute(pool)
        .await
    {
        tracing::warn!("stats: {metric}: {e}");
    }
}

/// Run `counters_fold()`: the increments go to the totals and the hourly series.
pub async fn fold(ex: impl PgExecutor<'_>) -> sqlx::Result<()> {
    sqlx::query("SELECT counters_fold()").execute(ex).await?;
    Ok(())
}

/// The number of torrents, exact: one statement, so a fold running meanwhile counts once.
pub async fn torrent_count(ex: impl PgExecutor<'_>) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT (coalesce((SELECT total FROM counters WHERE metric = 'torrents'), 0)
             + coalesce((SELECT sum(n) FROM counter_deltas WHERE metric = 'torrents'), 0))::int8",
    )
    .fetch_one(ex)
    .await
}

// ---------------------------------------------------------------------------------------------
// Publishers
// ---------------------------------------------------------------------------------------------

/// The publishers, most listings first, then by key.
pub type Ranked = Arc<Vec<(Key32, i64)>>;

/// Publishers with the number of their listings, counted at most every [`PUBLISHERS_TTL`]: no
/// table keeps it. An empty answer is not kept, so a new database shows its first publisher at
/// once. Callers that come while it is being counted wait for that one count.
#[derive(Default)]
pub struct Publishers {
    cached: tokio::sync::Mutex<Option<(Instant, Ranked)>>,
}

impl Publishers {
    pub async fn ranked(&self, pool: &PgPool) -> sqlx::Result<Ranked> {
        let mut cached = self.cached.lock().await;
        if let Some((at, r)) = &*cached
            && at.elapsed() < PUBLISHERS_TTL
        {
            return Ok(r.clone());
        }
        // Index only: listings_publisher_created_idx.
        let rows: Vec<(Key32, i64)> = sqlx::query_as(
            "SELECT publisher, count(*) FROM listings WHERE publisher IS NOT NULL
             GROUP BY publisher ORDER BY 2 DESC, 1",
        )
        .fetch_all(pool)
        .await?;
        let r = Arc::new(rows);
        *cached = (!r.is_empty()).then(|| (Instant::now(), r.clone()));
        Ok(r)
    }

    /// `Store::publishers`: the keys with the most listings.
    pub async fn top(&self, pool: &PgPool, limit: usize) -> sqlx::Result<Vec<Key32>> {
        let r = self.ranked(pool).await?;
        Ok(r.iter().take(limit).map(|(k, _)| *k).collect())
    }
}

// ---------------------------------------------------------------------------------------------
// Totals and health
// ---------------------------------------------------------------------------------------------

#[derive(FromRow)]
struct TotalsRow {
    events: i64,
    comments: i64,
    relays: i64,
    db_bytes: i64,
}

fn unsigned(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

/// `GET /api/v1/stats` (`Store::stats`). Events and comments are counted row by row, so the
/// answer is kept for the time of `cache` ([`TOTALS_TTL`]).
pub async fn store_stats(
    pool: &PgPool,
    cache: &Cache<StoreStats>,
    publishers: &Publishers,
) -> Result<Arc<StoreStats>> {
    cache
        .get_or(String::new(), || async {
            let r: TotalsRow = sqlx::query_as(
                "SELECT (SELECT count(*) FROM events) AS events,
                        (SELECT count(*) FROM comments) AS comments,
                        (SELECT count(*) FROM relays) AS relays,
                        pg_database_size(current_database()) AS db_bytes",
            )
            .fetch_one(pool)
            .await
            .map_err(db)?;
            Ok(StoreStats {
                torrents: unsigned(torrent_count(pool).await.map_err(db)?),
                events: unsigned(r.events),
                publishers: publishers.ranked(pool).await.map_err(db)?.len() as u64,
                comments: unsigned(r.comments),
                relays: unsigned(r.relays),
                unsynced: 0,
                db_bytes: unsigned(r.db_bytes),
            })
        })
        .await
}

#[derive(FromRow)]
struct RelayRow {
    total: i64,
    enabled: i64,
    ok_24h: i64,
    failing: i64,
    productive: i64,
}

/// `GET /api/v1/stats/health`. `rest` gives what the database does not know (seed checker,
/// search index, crawler); it runs only when the answer is not cached.
pub async fn health<F>(
    pool: &PgPool,
    svc: &StatsService,
    now: i64,
    rest: F,
) -> Result<Arc<StatsHealth>>
where
    F: Future<
        Output = (
            Option<LivenessStats>,
            Option<SearchIndexStatus>,
            CrawlerStatus,
        ),
    >,
{
    svc.health
        .get_or(String::new(), || async {
            let r: RelayRow = sqlx::query_as(
                "SELECT count(*) AS total, count(*) FILTER (WHERE enabled) AS enabled,
                        count(*) FILTER (WHERE last_ok_at > $2) AS ok_24h,
                        count(*) FILTER (WHERE enabled AND consecutive_failures > 0
                                         AND next_try_at > $1) AS failing,
                        count(*) FILTER (WHERE events_found > 0) AS productive
                 FROM relays",
            )
            .bind(Ts(now))
            .bind(Ts(now - DAY))
            .fetch_one(pool)
            .await
            .map_err(db)?;
            let torrents = torrent_count(pool).await.map_err(db)?;
            let media_linked: i64 = sqlx::query_scalar("SELECT count(*) FROM torrent_media")
                .fetch_one(pool)
                .await
                .map_err(db)?;
            let (liveness, search_index, crawler) = rest.await;
            Ok(StatsHealth {
                torrents: unsigned(torrents),
                liveness,
                search_index,
                relays: RelayHealth {
                    total: unsigned(r.total),
                    enabled: unsigned(r.enabled),
                    ok_24h: unsigned(r.ok_24h),
                    failing: unsigned(r.failing),
                    productive: unsigned(r.productive),
                },
                crawler,
                media_linked: unsigned(media_linked),
                // Written with the row (rule of `db::torrents`).
                attrs_missing: 0,
                computed_at: now,
                dht: None,
            })
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// Series
// ---------------------------------------------------------------------------------------------

async fn counter_rows(
    pool: &PgPool,
    metric: &str,
    step: i64,
    since: i64,
) -> sqlx::Result<Vec<(i64, i64)>> {
    sqlx::query_as(
        "SELECT (extract(epoch FROM bucket_at)::int8 / $2) * $2 AS at, sum(value)::int8
         FROM stats_series WHERE metric = $1 AND bucket_at >= $3 GROUP BY 1 ORDER BY 1",
    )
    .bind(metric)
    .bind(step)
    .bind(Ts(since))
    .fetch_all(pool)
    .await
}

/// Last sample of each bucket.
async fn gauge_rows(
    pool: &PgPool,
    metric: &str,
    step: i64,
    since: i64,
) -> sqlx::Result<Vec<(i64, i64)>> {
    sqlx::query_as(
        "SELECT DISTINCT ON (at) (extract(epoch FROM bucket_at)::int8 / $2) * $2 AS at, value
         FROM stats_series WHERE metric = $1 AND bucket_at >= $3
         ORDER BY at, bucket_at DESC",
    )
    .bind(metric)
    .bind(step)
    .bind(Ts(since))
    .fetch_all(pool)
    .await
}

/// The torrents added per bucket and the number of torrents, as of the same moment: a fold moves
/// both at once.
async fn added_and_total(
    pool: &PgPool,
    step: i64,
    since: i64,
) -> sqlx::Result<(Vec<(i64, i64)>, i64)> {
    let rows: Vec<(Option<i64>, i64)> = sqlx::query_as(
        "SELECT (extract(epoch FROM bucket_at)::int8 / $2) * $2, sum(value)::int8
         FROM stats_series WHERE metric = $1 AND bucket_at >= $3 GROUP BY 1
         UNION ALL
         SELECT NULL, total FROM counters WHERE metric = 'torrents'",
    )
    .bind(TORRENTS_ADDED)
    .bind(step)
    .bind(Ts(since))
    .fetch_all(pool)
    .await?;
    let mut current = 0;
    let mut added = Vec::new();
    for (at, n) in rows {
        match at {
            Some(at) => added.push((at, n)),
            None => current = n,
        }
    }
    Ok((added, current))
}

/// `GET /api/v1/stats/timeseries`.
pub async fn timeseries(
    pool: &PgPool,
    svc: &StatsService,
    metrics: &[String],
    bucket: &str,
    since: Option<i64>,
    now: i64,
) -> Result<Arc<TimeseriesSet>> {
    let SeriesRequest {
        step,
        names,
        since,
        until,
        key,
    } = series_request(metrics, bucket, since, now)?;
    svc.series
        .get_or(key, || async move {
            let mut series = Vec::with_capacity(names.len());
            for name in names {
                series.push(
                    one_series(pool, name, step, since, until)
                        .await
                        .map_err(db)?,
                );
            }
            Ok(TimeseriesSet {
                since,
                until,
                series,
            })
        })
        .await
}

async fn one_series(
    pool: &PgPool,
    name: &str,
    step: i64,
    since: i64,
    until: i64,
) -> sqlx::Result<Timeseries> {
    let bucket = |s: i64| if s == HOUR { "hour" } else { "day" }.to_string();
    let counter = |points| Timeseries {
        metric: name.to_string(),
        kind: "counter".into(),
        bucket: bucket(step),
        points,
    };
    Ok(match name {
        TORRENTS_PUBLISHED => {
            // Kept per day: an hour view gets days.
            let since = since.div_euclid(DAY) * DAY;
            let rows = counter_rows(pool, name, DAY, since).await?;
            Timeseries {
                bucket: "day".into(),
                ..counter(fill(since, until, DAY, &rows))
            }
        }
        DB_SIZE => Timeseries {
            metric: name.to_string(),
            kind: "gauge".into(),
            bucket: bucket(step),
            points: gauge_rows(pool, name, step, since)
                .await?
                .into_iter()
                .map(|(at, value)| TimeseriesPoint { at, value })
                .collect(),
        },
        TORRENTS_TOTAL => {
            let (added, current) = added_and_total(pool, step, since).await?;
            Timeseries {
                kind: "gauge".into(),
                ..counter(running_total(&fill(since, until, step, &added), current))
            }
        }
        _ => counter(fill(
            since,
            until,
            step,
            &counter_rows(pool, name, step, since).await?,
        )),
    })
}

// ---------------------------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------------------------

/// Count the torrents by the day of their first listing again, when the last count is a day old.
/// False: it is not. Call inside a transaction: a second caller waits for the first and then
/// finds nothing to do.
pub async fn publish_days(conn: &mut PgConnection, now: i64) -> sqlx::Result<bool> {
    let due = sqlx::query(
        "INSERT INTO app_state AS a (key, num) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET num = EXCLUDED.num, updated_at = now()
             WHERE a.num <= EXCLUDED.num - 86400",
    )
    .bind(PUBLISHED_AT)
    .bind(now)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if due == 0 {
        return Ok(false);
    }
    sqlx::query("DELETE FROM stats_series WHERE metric = 'torrents_published'")
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO stats_series (metric, bucket_at, value)
         SELECT 'torrents_published', date_bin(interval '1 day', to_timestamp(born),
                                               timestamptz '1970-01-01 00:00:00+00'), count(*)
         FROM (SELECT least(min(created_unix), 253402300799) AS born FROM listings
               GROUP BY torrent_id) b
         GROUP BY 2",
    )
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

/// [`publish_days`] in its own transaction. A database without a listing is not marked, so the
/// first ones show within the hour, not a day later.
pub async fn published(pool: &PgPool, now: i64) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let listed: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM listings)")
        .fetch_one(&mut *tx)
        .await?;
    if !listed {
        return Ok(false);
    }
    let done = publish_days(&mut tx, now).await?;
    tx.commit().await?;
    Ok(done)
}

/// Gauges for the current hour (replacing an earlier sample of the same hour).
pub async fn sample_gauges(pool: &PgPool, now: i64) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO stats_series (metric, bucket_at, value)
         VALUES ($1, $2, pg_database_size(current_database()))
         ON CONFLICT (metric, bucket_at) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(DB_SIZE)
    .bind(Ts(now.div_euclid(HOUR) * HOUR))
    .execute(pool)
    .await?;
    Ok(())
}

/// Drop series older than [`KEEP_DAYS`], except `torrents_published`.
pub async fn prune(pool: &PgPool, now: i64) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM stats_series WHERE bucket_at < $1 AND metric <> $2")
            .bind(Ts(now - KEEP_DAYS * DAY))
            .bind(TORRENTS_PUBLISHED)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// `serve` daemon on the crawl pool: the fold every [`FOLD_EVERY`], gauges every 10 min, the
/// daily publication counts and pruning.
pub async fn stats_loop(pool: PgPool, mut shutdown: watch::Receiver<bool>) {
    let mut sampled: Option<Instant> = None;
    let mut daily: Option<Instant> = None;
    loop {
        let now = magnetar_core::now();
        let work = async {
            if let Err(e) = fold(&pool).await {
                tracing::warn!("stats: counters: {e}");
            }
            if sampled.is_none_or(|t| t.elapsed() >= SAMPLE_EVERY) {
                sampled = Some(Instant::now());
                if let Err(e) = sample_gauges(&pool, now).await {
                    tracing::warn!("stats: gauges: {e}");
                }
            }
            if daily.is_none_or(|t| t.elapsed() >= DAILY_CHECK_EVERY) {
                daily = Some(Instant::now());
                if let Err(e) = published(&pool, now).await {
                    tracing::warn!("stats: torrents_published: {e}");
                }
                if let Err(e) = prune(&pool, now).await {
                    tracing::warn!("stats: prune: {e}");
                }
            }
        };
        tokio::select! {
            _ = work => {}
            _ = stop_requested(&mut shutdown) => return,
        }
        tokio::select! {
            _ = tokio::time::sleep(FOLD_EVERY) => {}
            _ = stop_requested(&mut shutdown) => return,
        }
    }
}
