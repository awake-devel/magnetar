//! `magnetar_server::db::stats` on the schema (`common::test_db`).

use crate::common;
use crate::db_user::until_it_blocks;

use std::sync::Arc;

use common::fixtures::{dht_torrent, listing};
use common::*;
use magnetar_core::api::{CrawlerStatus, RelayHealth, StatsHealth, TimeseriesSet};
use magnetar_core::hash::Key32;
use magnetar_core::model::{Category, StoreStats};
use magnetar_server::db::stats::{self, Publishers};
use magnetar_server::stats::{CRAWL_EVENTS, Cache, StatsService};
use sqlx::PgPool;

fn metrics() -> Vec<String> {
    [
        "torrents_added",
        "torrents_total",
        "relays_discovered",
        "crawl_events",
        "torrents_published",
        "dht_blocked",
    ]
    .map(String::from)
    .to_vec()
}

fn sum(set: &TimeseriesSet, metric: &str) -> i64 {
    let s = set.series.iter().find(|s| s.metric == metric).unwrap();
    s.points.iter().map(|p| p.value).sum()
}

/// Three torrents (one listed twice) and two relays, with dates a few days back.
#[tokio::test]
async fn totals_and_series() {
    let Some(new) = test_db().await else { return };
    let pools = new.pools().await;
    let now = magnetar_core::now();
    let at = |days: i64| now - days * 86400;
    let items = [
        (1u64, 1u64, at(3), 1u64),
        (2, 2, at(3), 2),
        (3, 1, at(2), 3),
        (4, 2, at(1), 1),
    ];
    for (id, pk, created, infohash) in items {
        listing(
            new.pool(),
            torrent(id, pk, created, infohash, "t").cat(Category::Video),
        )
        .await;
    }
    for url in ["wss://a.example", "wss://b.example"] {
        sqlx::query("INSERT INTO relays (url, source) VALUES ($1, 'seed')")
            .bind(url)
            .execute(new.pool())
            .await
            .unwrap();
    }
    // A count below one is not written.
    stats::bump(&pools.crawl, CRAWL_EVENTS, 41).await;
    stats::bump(&pools.crawl, CRAWL_EVENTS, -3).await;

    // Exact before the fold as well as after it.
    assert_eq!(stats::torrent_count(&pools.user).await.unwrap(), 3);
    stats::fold(&pools.crawl).await.unwrap();
    assert_eq!(stats::torrent_count(&pools.user).await.unwrap(), 3);
    assert!(stats::published(&pools.crawl, now).await.unwrap());

    let svc = StatsService::default();
    for bucket in ["hour", "day"] {
        let n = stats::timeseries(&pools.user, &svc, &metrics(), bucket, None, now)
            .await
            .unwrap();
        assert_eq!(n.series.len(), metrics().len(), "{bucket}");
        assert_eq!(sum(&n, "torrents_added"), 3);
        assert_eq!(sum(&n, "crawl_events"), 41);
    }
    let days = stats::timeseries(&pools.user, &svc, &metrics()[4..5], "day", Some(0), now)
        .await
        .unwrap();
    assert_eq!(
        sum(&days, "torrents_published"),
        3,
        "once each, by the first listing"
    );

    stats::sample_gauges(&pools.crawl, now).await.unwrap();
    stats::sample_gauges(&pools.crawl, now).await.unwrap();
    let size = stats::timeseries(&pools.user, &svc, &["db_size".into()], "day", None, now)
        .await
        .unwrap();
    assert_eq!(
        (size.series[0].kind.as_str(), size.series[0].points.len()),
        ("gauge", 1)
    );
    assert!(size.series[0].points[0].value > 0);
    assert!(
        stats::timeseries(&pools.user, &svc, &["nope".into()], "day", None, now)
            .await
            .is_err()
    );

    // GET /api/v1/stats
    let publishers = Publishers::default();
    let cache: Cache<StoreStats> = Cache::new(stats::TOTALS_TTL);
    let n = stats::store_stats(&pools.user, &cache, &publishers)
        .await
        .unwrap();
    let want = StoreStats {
        torrents: 3,
        events: 4,
        publishers: 2,
        comments: 0,
        relays: 2,
        unsynced: 0,
        db_bytes: n.db_bytes,
    };
    assert_eq!(*n, want);
    assert!(n.db_bytes > 0);

    // Health
    let crawler = CrawlerStatus::default();
    let h: Arc<StatsHealth> =
        stats::health(&pools.user, &svc, now, async { (None, None, crawler) })
            .await
            .unwrap();
    assert_eq!(h.torrents, 3);
    let relays = RelayHealth {
        total: 2,
        enabled: 2,
        ..Default::default()
    };
    assert_eq!(h.relays, relays);
    assert_eq!((h.media_linked, h.attrs_missing), (0, 0));
    assert_eq!(h.liveness, None);
}

#[tokio::test]
async fn health_counts_relays_by_their_state() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.user;
    sqlx::query(
        "INSERT INTO relays (url, source, enabled, last_ok_at, consecutive_failures, next_try_at,
             events_found) VALUES
         ('wss://ok', 'seed', true, to_timestamp($1 - 10), 0, 'epoch', 5),
         ('wss://old', 'seed', true, to_timestamp($1 - 90000), 0, 'epoch', 0),
         ('wss://failing', 'seed', true, NULL, 2, to_timestamp($1 + 60), 0),
         ('wss://off', 'seed', false, NULL, 2, to_timestamp($1 + 60), 0)",
    )
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap();
    let h = stats::health(pool, &StatsService::default(), NOW, async {
        (None, None, CrawlerStatus::default())
    })
    .await
    .unwrap();
    let r = &h.relays;
    assert_eq!(
        (r.total, r.enabled, r.ok_24h, r.failing, r.productive),
        (4, 3, 1, 1, 1)
    );
}

/// Two folds at once, with a writer between them: every increment counts once.
#[tokio::test]
async fn a_fold_during_a_fold_loses_and_doubles_nothing() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    stats::bump(&pool, "torrents", 5).await;
    stats::bump(&pool, "crawl_events", 5).await;
    let mut first = pool.begin().await.unwrap();
    stats::fold(&mut *first).await.unwrap();
    // Written while the first fold is not committed: it stays queued for the second.
    stats::bump(&pool, "torrents", 2).await;
    stats::bump(&pool, "crawl_events", 2).await;
    assert_eq!(
        stats::torrent_count(&pool).await.unwrap(),
        7,
        "not folded counts too"
    );
    let p = pool.clone();
    let second = tokio::spawn(async move { stats::fold(&p).await });
    until_it_blocks(db.pool(), &mut first).await;
    first.commit().await.unwrap();
    second.await.unwrap().unwrap();
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT metric, total FROM counters WHERE metric <> 'x' ORDER BY 1")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows, [("crawl_events".into(), 7), ("torrents".into(), 7)]);
    let series: i64 = sqlx::query_scalar("SELECT sum(value)::int8 FROM stats_series")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(series, 7, "torrents is a level: no series");
    assert_eq!(stats::torrent_count(&pool).await.unwrap(), 7);
}

async fn published_total(pool: &PgPool) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT sum(value)::int8 FROM stats_series WHERE metric = 'torrents_published'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn publications_are_counted_once_a_day_and_kept() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    dht_torrent(db.pool(), 9, "dht only", &[("a", 1)]).await;
    assert!(
        !stats::published(&pool, NOW).await.unwrap(),
        "no listing yet: not marked"
    );
    listing(db.pool(), torrent(1, 1, 86_400 * 3 + 5, 1, "a")).await;

    // A second caller waits for the first and then has nothing to do.
    let mut first = pool.begin().await.unwrap();
    assert!(stats::publish_days(&mut first, NOW).await.unwrap());
    let p = pool.clone();
    let second = tokio::spawn(async move { stats::published(&p, NOW).await });
    until_it_blocks(db.pool(), &mut first).await;
    first.commit().await.unwrap();
    assert!(!second.await.unwrap().unwrap());
    assert_eq!(published_total(&pool).await, Some(1), "no DHT row in it");

    listing(db.pool(), torrent(2, 1, 86_400, 2, "b")).await;
    listing(
        db.pool(),
        torrent(3, 2, i64::MAX, 3, "a date no clock reaches"),
    )
    .await;
    assert!(!stats::published(&pool, NOW + 86_399).await.unwrap());
    assert_eq!(published_total(&pool).await, Some(1));
    assert!(stats::published(&pool, NOW + 86_400).await.unwrap());
    assert_eq!(published_total(&pool).await, Some(3));

    // Pruning leaves them: they are older than every series it keeps.
    sqlx::query(
        "INSERT INTO stats_series (metric, bucket_at, value) VALUES ('crawl_events', to_timestamp(0), 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(stats::prune(&pool, NOW).await.unwrap(), 1);
    assert_eq!(published_total(&pool).await, Some(3));
}

#[tokio::test]
async fn publishers_are_ranked_and_kept_for_a_while() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.user;
    let key = |n| hex64(n).parse::<Key32>().unwrap();
    let publishers = Publishers::default();
    assert!(publishers.ranked(pool).await.unwrap().is_empty());
    for (id, pk) in [(1, 5), (2, 3), (3, 3), (4, 4)] {
        listing(db.pool(), torrent(id, pk, NOW, id, "t")).await;
    }
    // The empty answer was not kept.
    let ranked = publishers.ranked(pool).await.unwrap();
    assert_eq!(*ranked, [(key(3), 2), (key(4), 1), (key(5), 1)]);
    assert_eq!(publishers.top(pool, 2).await.unwrap(), [key(3), key(4)]);
    listing(db.pool(), torrent(5, 6, NOW, 5, "t")).await;
    assert_eq!(publishers.ranked(pool).await.unwrap().len(), 3, "kept");
    assert_eq!(Publishers::default().ranked(pool).await.unwrap().len(), 4);
}

/// The loop folds as soon as it starts, and ends when told to.
#[tokio::test]
async fn the_loop_folds_and_stops() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    stats::bump(&pool, "crawl_events", 3).await;
    let (stop, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(stats::stats_loop(pool.clone(), rx));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let folded: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM counters WHERE metric = 'crawl_events' AND total = 3)
                AND EXISTS (SELECT 1 FROM stats_series WHERE metric = 'db_size')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if folded {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never folded");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    stop.send(true).unwrap();
    task.await.unwrap();
}
