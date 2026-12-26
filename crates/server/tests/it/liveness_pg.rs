//! Seed checks through the parts of `serve` (D45): the order of the new torrents, a round of the
//! checker with its numbers, the API and the search index. Trackers are in-process fakes. The
//! store's own rules are in `db_liveness`. Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED).

use std::sync::Arc;

use crate::common::fixtures::*;
use crate::common::*;
use crate::switch_api::{checker, fake_tracker, listed_on};

use magnetar_core::api::ApiClient;
use magnetar_core::hash::InfoHash;
use magnetar_core::query::{SearchQuery, Sort};
use magnetar_server::AppState;
use magnetar_server::db::liveness::{self as live, Checker};
use sqlx::PgPool;

const UDP: &str = "udp://tracker.example.org:1337/announce";

/// (lane, the date the torrent was first seen, its place among the new ones), unix seconds.
async fn place(pool: &PgPool, n: u64) -> (i16, i64, i64) {
    sqlx::query_as(
        "SELECT s.lane, extract(epoch FROM t.first_seen_at)::int8, extract(epoch FROM s.due_at)::int8
         FROM torrents t JOIN liveness s ON s.torrent_id = t.id WHERE t.infohash = $1",
    )
    .bind(hash(n))
    .fetch_one(pool)
    .await
    .unwrap()
}

/// New torrents are checked newest first, by the oldest date known for them: an older listing
/// that arrives later moves a torrent back, unless it was checked already.
#[tokio::test]
async fn an_older_listing_moves_a_new_torrent_back() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let at = |n: u64| NOW - 1000 * n as i64;
    let listed = async |id: u64, created: i64, n: u64| {
        let mut t = torrent(id, 1, created, n, &format!("torrent {n}"));
        t.p.trackers = vec![UDP.to_string()];
        listing(pool, t).await.torrent_id
    };
    for n in 1..=5 {
        listed(n, at(n), n).await;
    }
    let answered = listed(6, at(6), 6).await;
    checked(pool, answered, 1).await;
    let before = place(pool, 6).await;

    // Older events of a new torrent and of a checked one, and a newer one, which changes nothing.
    listed(10, NOW - 9000, 1).await;
    listed(11, NOW - 9000, 6).await;
    listed(12, NOW, 2).await;
    assert_eq!(place(pool, 1).await, (1, NOW - 9000, NOW - 9000));
    assert_eq!(place(pool, 2).await, (1, at(2), at(2)));
    assert_eq!(place(pool, 6).await, (0, NOW - 9000, before.2));

    let due = live::claim(pool, Checker::server(false), 10, live::OWN_LEASE)
        .await
        .unwrap();
    let order: Vec<InfoHash> = due.iter().map(|d| d.infohash).collect();
    assert_eq!(order, [2, 3, 4, 5, 1].map(hash));
}

/// A round of the checker writes counts, history and totals; the status page adds what only the
/// process knows: the switch, its trackers and its last batch.
#[tokio::test]
async fn a_round_of_the_checker_shows_on_the_status_page() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let pool = &s.pools().crawl;
    let (tracker, _) = fake_tracker().await;
    for n in [3, 4, 0x100] {
        listed_on(&s, n, &tracker).await; // 0x100 ends in 00: dead
    }
    let svc = checker(true);
    assert!(
        !svc.round(pool, true, 100).await.unwrap(),
        "not a full batch"
    );
    assert_eq!(svc.checked_total(), 3);
    let history: i64 = sqlx::query_scalar("SELECT count(*) FROM liveness_history")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(history, 3);

    live::count_totals(pool).await.unwrap();
    let st = svc.stats(&s).await.unwrap();
    assert_eq!((st.torrents, st.never_checked, st.due_now), (3, 0, 0));
    assert_eq!((st.alive, st.dead, st.unknown), (2, 1, 0));
    assert_eq!(st.last_batch.map(|b| b.hashes), Some(3));
    assert!(st.last_batch_at.is_some());
    assert!(st.enabled && st.trackers == 1);
}

#[tokio::test]
async fn api_history_stats_and_boosts() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let pool = &s.pools().crawl;
    let (tracker, _) = fake_tracker().await;
    let first = listed_on(&s, 3, &tracker).await;
    listed_on(&s, 4, &tracker).await;
    let svc = Arc::new(checker(true));
    svc.round(pool, true, 10).await.unwrap();
    live::count_totals(pool).await.unwrap();
    let state = AppState::new(Arc::new(s.clone()), TOKEN).with_liveness(svc.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, magnetar_server::router(state))
            .await
            .unwrap();
    });
    let api = ApiClient::new(&base, Some(TOKEN.into())).unwrap();

    let h = api.liveness_history(&ih(3), 90).await.unwrap().unwrap();
    let points: Vec<_> = h.points.iter().map(|p| p.seeders).collect();
    assert_eq!(points, [Some(3)]);
    assert!(api.liveness_history(&ih(9), 90).await.unwrap().is_none());
    let health = api.health().await.unwrap();
    assert!(health.features.iter().any(|f| f == "liveness_history"));
    let st = api.stats().await.unwrap().liveness.unwrap();
    assert_eq!((st.torrents, st.never_checked, st.alive), (2, 0, 2));

    // A search brings forward what it shows if the counts are old, an opened torrent becomes hot;
    // both are written by the next round, also of a server that checks nothing itself.
    sqlx::query(
        "UPDATE liveness SET checked_at = checked_at - interval '13 hours',
             answered_at = answered_at - interval '13 hours' WHERE torrent_id = $1",
    )
    .bind(first)
    .execute(pool)
    .await
    .unwrap();
    let _ix = TestIndex::of(&s).await;
    let q = SearchQuery {
        min_trust: Some(0),
        sort: Sort::Date,
        ..Default::default()
    };
    assert_eq!(api.search(&q).await.unwrap().hits.len(), 2);
    api.torrent(&ih(4)).await.unwrap().unwrap();
    assert_eq!((place(pool, 3).await.0, place(pool, 4).await.0), (0, 0));
    svc.round(pool, false, 10).await.unwrap();
    assert_eq!((place(pool, 3).await.0, place(pool, 4).await.0), (2, 4));
}

#[tokio::test]
async fn seeder_updates_reach_the_search_index() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let (tracker, _) = fake_tracker().await;
    listed_on(&s, 3, &tracker).await;
    listed_on(&s, 9, &tracker).await;
    let ix = TestIndex::of(&s).await;
    checker(true)
        .round(&s.pools().crawl, true, 10)
        .await
        .unwrap();
    let q = SearchQuery {
        min_trust: Some(0),
        sort: Sort::Seeders,
        descending: true,
        min_seeders: Some(5),
        ..Default::default()
    };
    let page = ix.search(&q, magnetar_core::now()).await.unwrap();
    let got: Vec<_> = page
        .hits
        .iter()
        .map(|h| (h.infohash.clone(), h.seeders))
        .collect();
    assert_eq!(got, vec![(ih(9), Some(9))]);
}
