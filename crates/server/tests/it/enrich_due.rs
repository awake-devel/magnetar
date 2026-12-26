//! D144 on the new queues: finding what a matcher looks at costs what is due, not what the
//! catalogue holds. Which torrents are due is in `db_enrich`. Needs MAGNETAR_TEST_DATABASE_URL.

use crate::common;

use std::time::Duration;

use common::*;
use magnetar_server::db::enrich::{FOLLOWER, enrich_batch};
use magnetar_server::enrich::EnrichConfig;
use sqlx::postgres::PgPoolOptions;
use sqlx::{Executor, PgPool};

/// Strong ids only: no dataset needed.
const OFF: EnrichConfig = EnrichConfig {
    imdb: None,
    refresh: Duration::from_secs(3600),
    fuzzy: false,
};

/// `n` torrents without a name, older than the follower's two minutes.
async fn torrents(pool: &PgPool, n: i64) {
    sqlx::query(
        "INSERT INTO torrents (first_seen_at, added_at, first_source, infohash)
         SELECT now(), now() - interval '1 hour', 2, decode(lpad(to_hex(g), 40, '0'), 'hex')
         FROM generate_series(1, $1) g",
    )
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

/// Put the IMDb follower behind the torrent `back` places before the last one.
async fn follower_behind(pool: &PgPool, back: i64) {
    sqlx::query(
        "INSERT INTO jobs (name, cursor, started_at)
         SELECT $1, max(id) - $2, now() FROM torrents
         ON CONFLICT (name) DO UPDATE SET cursor = EXCLUDED.cursor",
    )
    .bind(FOLLOWER)
    .bind(back)
    .execute(pool)
    .await
    .unwrap();
}

async fn cursor(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT cursor FROM jobs WHERE name = $1")
        .bind(FOLLOWER)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The share of the retries goes to the new torrents when no retry is due.
#[tokio::test]
async fn an_unused_retry_share_goes_to_the_new_torrents() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    torrents(pool, 40).await;
    follower_behind(pool, 40).await;
    let before = cursor(pool).await;
    let r = enrich_batch(pool, &OFF, 20).await.unwrap().unwrap();
    assert_eq!((r.checked, cursor(pool).await - before), (20, 20));
}

/// Heap and index buffers of the torrents and the queue that this connection's work has touched.
async fn buffers(pool: &PgPool) -> i64 {
    pool.execute("SELECT pg_stat_force_next_flush()")
        .await
        .unwrap();
    sqlx::query_scalar(
        "SELECT sum(pg_stat_get_blocks_fetched(c.oid))::bigint FROM pg_class c
         WHERE c.oid IN (
             SELECT t::regclass FROM unnest(ARRAY['torrents', 'enrich_retry']) t
             UNION ALL
             SELECT indexrelid FROM pg_index
             WHERE indrelid IN ('torrents'::regclass, 'enrich_retry'::regclass))",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// With 50 000 torrents, all but 5 passed and queued for later, a batch of the 13 due ones
/// touches a few hundred buffers. Run past the runs after which Postgres may keep a generic plan.
#[tokio::test]
async fn the_cost_of_a_batch_does_not_follow_the_table_size() {
    let Some(db) = test_db().await else { return };
    // One connection, so that it keeps its plans. Not the crawl pool: the media lock is one for all
    // tests, and some hold it for longer than that pool waits.
    let pool = &PgPoolOptions::new()
        .max_connections(1)
        .connect(&db.scoped_url())
        .await
        .unwrap();
    // A vacuum of its own would count in the buffers.
    for table in ["torrents", "enrich_retry"] {
        pool.execute(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE {table} SET (autovacuum_enabled = false)"
        )))
        .await
        .unwrap();
    }
    torrents(pool, 50_000).await;
    pool.execute(
        "INSERT INTO enrich_retry (torrent_id, matcher, attempts, due_at)
         SELECT id, 1, 1, now() + interval '7 days' FROM torrents ORDER BY id LIMIT 49995",
    )
    .await
    .unwrap();
    pool.execute("ANALYZE torrents, enrich_retry")
        .await
        .unwrap();
    for run in 0..10 {
        follower_behind(pool, 5).await;
        // The batch before took its retries off the queue: queue 8 again, due now.
        pool.execute(
            "INSERT INTO enrich_retry (torrent_id, matcher, attempts, due_at)
             SELECT id, 1, 1, now() - interval '1 second' FROM torrents
             WHERE id % 10 = 0 ORDER BY id LIMIT 8
             ON CONFLICT (torrent_id, matcher) DO UPDATE SET due_at = EXCLUDED.due_at",
        )
        .await
        .unwrap();
        let before = buffers(pool).await;
        let r = enrich_batch(pool, &OFF, 200).await.unwrap().unwrap();
        let used = buffers(pool).await - before;
        assert_eq!(r.checked, 13, "8 retries and 5 new, run {run}");
        assert!(used < 200, "run {run}: {used} buffers");
    }
}
