//! `magnetar_server::db::crawlmap` (`common::test_db`). Addresses come from the
//! documentation ranges (RFC 5737), resolved by a fixed table.

use crate::common;

use std::net::SocketAddrV4;
use std::sync::Arc;

use common::*;
use magnetar_core::api::{CrawlMap as MapAnswer, CrawlSources};
use magnetar_server::crawlmap::{CrawlMap, Layer};
use magnetar_server::db::{crawlmap, stats};
use magnetar_server::geo::{GeoCode, GeoMode, TableResolver};
use sqlx::PgPool;

fn map() -> Arc<CrawlMap> {
    let m = Arc::new(CrawlMap::new(GeoMode::On, 16));
    let row = |net: &str, cc, asn, org| {
        (
            net.parse().unwrap(),
            24,
            GeoCode::from_parts(Some(cc), Some(asn)),
            org,
        )
    };
    m.set_resolver(Arc::new(TableResolver {
        rows: vec![
            row("203.0.113.0", "NZ", 64500, "Example Aotearoa Ltd"),
            row("198.51.100.0", "FR", 64501, "Exemple SAS"),
        ],
    }));
    m
}

/// The same discoveries for both stores.
fn discover(m: &CrawlMap, now: i64) {
    let addr = |s: &str| Some(s.parse::<SocketAddrV4>().unwrap());
    let from = [
        addr("203.0.113.9:6881"),
        addr("198.51.100.4:51413"),
        addr("192.0.2.1:1"),
    ];
    for f in from {
        m.dht_node(f, now);
    }
    let geo = m.dht_hashes(from, true);
    m.add_stored(&geo.into_iter().flatten().collect::<Vec<_>>());
}

const RELAYS: [(&str, &str, i64); 4] = [
    ("wss://203.0.113.5/", "seed", 50),
    ("wss://198.51.100.20:7447/", "nip65", 5),
    ("wss://relay.invalid/", "hint", 0),
    ("ws://example.onion/", "nip66", 0),
];

async fn deliver(pool: &PgPool, url: &str, n: i64, now: i64) {
    sqlx::query(
        "UPDATE relays SET last_ok_at = to_timestamp($2), events_found = events_found + $3,
             torrents_found = torrents_found + $3 / 2 WHERE url = $1",
    )
    .bind(url)
    .bind(now)
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn map_and_sources() {
    let Some(db) = test_db().await else { return };
    let pools = db.pools().await;
    let pool = &pools.crawl;
    let m = map();
    let now = magnetar_core::now();
    for (url, source, _) in RELAYS {
        sqlx::query("INSERT INTO relays (url, source) VALUES ($1, $2)")
            .bind(url)
            .bind(source)
            .execute(pool)
            .await
            .unwrap();
    }
    for (url, _, n) in RELAYS.iter().filter(|r| r.2 > 0) {
        deliver(pool, url, *n, now).await;
    }
    crawlmap::snapshot_relays(&m, pool).await.unwrap();
    assert_eq!(crawlmap::resolve_relays(&m, pool, now).await.unwrap(), 4);
    assert_eq!(
        crawlmap::resolve_relays(&m, pool, now + 1).await.unwrap(),
        0,
        "not again within a day"
    );
    // While no relay is crawled, a located one is not resolved again; a new one still is.
    let quiet = Arc::into_inner(map()).unwrap().with_relay_recheck(false);
    let later = now + 40 * 86_400;
    assert_eq!(
        crawlmap::resolve_relays(&quiet, pool, later).await.unwrap(),
        0
    );
    sqlx::query("UPDATE relays SET geo_checked_at = NULL WHERE url = $1")
        .bind(RELAYS[0].0)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        crawlmap::resolve_relays(&quiet, pool, later).await.unwrap(),
        1
    );
    deliver(pool, RELAYS[0].0, 8, now).await;
    crawlmap::snapshot_relays(&m, pool).await.unwrap();
    // Two flushes add up: a node counts once a day, a hash each time.
    for _ in 0..2 {
        discover(&m, now);
        crawlmap::flush(&m, pool, now).await.unwrap();
    }
    let answer = async |layer, day| -> MapAnswer {
        crawlmap::map(&m, &pools.user, layer, day, now)
            .await
            .unwrap()
    };
    let by_country = |a: &MapAnswer| -> Vec<(String, Vec<u64>)> {
        let mut rows: Vec<_> = (a.countries.iter())
            .map(|c| (c.country.clone().unwrap(), c.counts.clone()))
            .collect();
        rows.sort();
        rows
    };
    for day in [true, false] {
        let dht = answer(Layer::Dht, day).await;
        assert!(dht.since.is_some());
        assert_eq!(dht.metrics, ["hashes", "stored", "nodes"]);
        let each = vec![2, 2, 1];
        let want = [
            ("FR".to_string(), each.clone()),
            ("NZ".into(), each.clone()),
        ];
        assert_eq!(by_country(&dht), want, "day {day}");
        assert_eq!((dht.unknown, dht.totals), (each, vec![6, 6, 3]));
        let networks: Vec<_> = dht.networks.iter().map(|n| n.as_org.as_deref()).collect();
        assert!(networks.contains(&Some("Exemple SAS")), "{networks:?}");

        let nostr = answer(Layer::Nostr, day).await;
        assert!(nostr.since.is_some());
        assert_eq!(nostr.metrics, ["relays", "events", "torrents"]);
        assert!(nostr.totals.iter().any(|t| *t > 0), "day {day}");
    }
    let o: CrawlSources = crawlmap::sources(&m, &pools.user, Vec::new(), now)
        .await
        .unwrap();
    let mut by_source: Vec<_> = (o.nostr.by_source.iter())
        .map(|s| (s.source.as_str(), s.relays))
        .collect();
    by_source.sort();
    assert_eq!(
        by_source,
        [("hint", 1), ("nip65", 1), ("nip66", 1), ("seed", 1)]
    );
    let top: Vec<_> = (o.nostr.top_relays.iter())
        .map(|r| {
            (
                r.url.as_str(),
                r.events,
                r.torrents,
                r.country.as_deref(),
                r.asn,
            )
        })
        .collect();
    // A relay named by its address is not shown by it (D101).
    let want = [
        ("wss://(IP address)", 58, 29, Some("NZ"), Some(64500)),
        ("wss://(IP address)", 5, 2, Some("FR"), Some(64501)),
    ];
    assert_eq!(top, want);
    assert!(o.nostr.top_relays.iter().all(|r| r.ok_24h && r.enabled));
    assert_eq!(o.dht.hourly.len(), 48);
    assert_eq!(o.dht.routes.len(), 3);
}

/// Route counts come from the counters, not from the tables: what left `dht_seen` or `torrents`
/// still counts, and rows that were never counted do not.
#[tokio::test]
async fn routes_come_from_the_counters() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    common::fixtures::dht_torrent(db.pool(), 1, "never counted", &[("a", 1)]).await;
    sqlx::query("DELETE FROM counter_deltas")
        .execute(&pool)
        .await
        .unwrap();
    for (metric, n) in [
        ("dht_seen_sample", 10),
        ("dht_stored_sample", 4),
        ("dht_seen_announce", 3),
        ("dht_stored_get_peers", 1),
    ] {
        stats::bump(&pool, metric, n).await;
    }
    stats::fold(&pool).await.unwrap();
    let got: Vec<(String, u64, u64)> = crawlmap::routes(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.via, r.seen, r.stored))
        .collect();
    assert_eq!(
        got,
        [
            ("sample".into(), 10, 4),
            ("get_peers".into(), 0, 1),
            ("announce".into(), 3, 0)
        ]
    );
    let s: CrawlSources = crawlmap::sources(&map(), &pool, Vec::new(), magnetar_core::now())
        .await
        .unwrap();
    let last = s.dht.hourly.last().unwrap();
    assert_eq!((last.seen.sample, last.stored.get_peers), (10, 1));
    assert_eq!(s.dht.hourly.len(), 48);
}

#[tokio::test]
async fn a_failed_write_keeps_the_counts() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    let m = map();
    let now = magnetar_core::now();
    m.add_stored(&[
        GeoCode::from_parts(Some("NZ"), Some(64500)),
        GeoCode::from_parts(Some(""), None),
    ]);
    discover(&m, now);
    let rename = |sql| sqlx::query(sql).execute(db.pool());
    rename("ALTER TABLE geo_as_names RENAME TO gone")
        .await
        .unwrap();
    assert!(crawlmap::flush(&m, &pool, now).await.is_err());
    rename("ALTER TABLE gone RENAME TO geo_as_names")
        .await
        .unwrap();
    assert!(crawlmap::flush(&m, &pool, now).await.unwrap() > 0);
    assert_eq!(crawlmap::flush(&m, &pool, now).await.unwrap(), 0);
    // add_stored: NZ and the unknown place; discover: one of each node.
    let stored: i64 =
        sqlx::query_scalar("SELECT sum(value)::int8 FROM geo_counts_total WHERE metric = 'stored'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, 2 + 3);
    let names: i64 = sqlx::query_scalar("SELECT count(*) FROM geo_as_names")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(names, 2);

    assert_eq!(crawlmap::prune(&pool, now).await.unwrap(), 0);
    assert!(crawlmap::prune(&pool, now + 50 * 3600).await.unwrap() > 0);
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM geo_counts_total")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(total > 0, "totals stay");
}

/// An AS number the column cannot hold is stored as 0, the row of the unknown network. Tallies
/// that meet there are added up: one statement writing a row twice would fail at every flush.
#[tokio::test]
async fn tallies_sharing_a_row_are_added_up() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    let m = map();
    let now = magnetar_core::now();
    let us = |asn| GeoCode::from_parts(Some("US"), asn);
    m.add_stored(&[us(None), us(Some(4_200_000_000)), us(Some(u32::MAX))]);
    crawlmap::flush(&m, &pool, now).await.unwrap();
    for sql in [
        "SELECT cc, asn, value FROM geo_counts_total",
        "SELECT cc, asn, value FROM geo_counts_hourly",
    ] {
        let rows: Vec<(String, i32, i64)> = sqlx::query_as(sql).fetch_all(&pool).await.unwrap();
        assert_eq!(rows, [("US".to_string(), 0, 3)], "{sql}");
    }
}

/// Stopping writes what is still in memory.
#[tokio::test]
async fn the_loop_flushes_when_it_stops() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    let m = map();
    discover(&m, magnetar_core::now());
    let (stop, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(crawlmap::server_loop(m, pool.clone(), Vec::new, rx));
    stop.send(true).unwrap();
    task.await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM geo_counts_total")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(n > 0);
}
