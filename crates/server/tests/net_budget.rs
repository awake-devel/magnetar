//! Seed checks of `serve` while the destination budget (D150) is full. Its own test binary, because
//! the budget is process-wide. No traffic leaves this machine: the budget refuses the one public
//! address before anything is sent, and the other trackers are on 127.0.0.1.

#[path = "it/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::Json;
use axum::routing::post;
use common::fixtures::listing;
use common::*;
use magnetar_core::liveness::{AddrPolicy, LivenessConfig};
use magnetar_core::netbudget::{self, BudgetConfig, DestBudget};
use magnetar_core::store::Store;
use magnetar_server::fleet::proto::*;
use magnetar_server::liveness::LivenessService;
use magnetar_server::worker::client::Client;
use magnetar_server::worker::governor::Governor;
use magnetar_server::worker::seeds::{self, SeedCounters};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;

const REFUSED: &str = "udp://9.9.9.9:6969/announce";

/// The budget of this process: room for one destination, and it is taken.
async fn full_budget() -> &'static Arc<DestBudget> {
    let mut cfg = BudgetConfig::new(1, 1000.0);
    cfg.max_wait = Duration::from_millis(100);
    netbudget::install(Arc::new(DestBudget::new(cfg)));
    netbudget::admit("test", "8.8.8.8".parse().unwrap())
        .await
        .unwrap();
    netbudget::global().unwrap()
}

fn no_dht() -> LivenessConfig {
    LivenessConfig {
        use_dht: false,
        tracker_rps: 100.0,
        tracker_timeout: Duration::from_millis(300),
        addr_policy: AddrPolicy::loopback_for_tests(),
        ..Default::default()
    }
}

/// Nobody could be asked about a torrent whose only tracker the budget refuses: no miss, no later
/// due time, and the lease is given back. One whose other tracker was asked in vain is a miss.
#[tokio::test]
async fn a_scrape_the_budget_refused_is_not_a_miss() {
    let Some(db) = test_db().await else { return };
    let budget = full_budget().await;
    let s = db.serve_store().await;
    let pool = &s.pools().crawl;
    // It is there and never answers.
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let silent = format!("udp://{}/announce", silent.local_addr().unwrap());
    for (n, trackers) in [(1, vec![REFUSED]), (2, vec![REFUSED, &silent])] {
        let mut t = torrent(n, 1, NOW, n, &format!("torrent {n}"));
        t.p.trackers = trackers.into_iter().map(String::from).collect();
        listing(pool, t).await;
    }
    let row = async |n: u64| -> (i16, bool, bool) {
        sqlx::query_as(
            "SELECT error_streak, checked_at IS NOT NULL, due_at <= now()
             FROM liveness JOIN torrents t ON t.id = torrent_id
             WHERE t.infohash = decode($1, 'hex')",
        )
        .bind(ih(n))
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let checker = LivenessService::new(no_dht(), true);

    // The batch is full, but the next one would find the same: the loop takes its normal pause.
    assert!(!checker.round(pool, true, 2).await.unwrap());
    assert_eq!(row(1).await, (0, false, true), "nobody was asked");
    assert_eq!(row(2).await, (1, true, false), "one tracker was asked");
    let leases: i64 = sqlx::query_scalar("SELECT count(*) FROM liveness_leases")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(leases, 0);

    // The same for a check somebody asked for: there is nothing to store.
    let permit = checker.forced_permit(&ih(1), Instant::now()).unwrap();
    let trackers = vec![REFUSED.to_string()];
    let checked = checker
        .check_forced(&permit, &ih(1), trackers, magnetar_core::now())
        .await;
    assert_eq!(checked, None);
    assert!(s.get_liveness(&ih(1)).await.unwrap().is_none());
    assert_eq!(budget.stats().dests_now, 1, "nothing went out");
}

/// A worker without DHT gives such a hash back, sends no result for it, and waits before it takes the
/// next lease: it would be the same hash.
#[tokio::test]
async fn a_worker_gives_back_what_the_budget_refused_and_waits() {
    full_budget().await;
    let lease = || async {
        Json(Lease {
            items: vec![LeaseItem {
                infohash: ih(1),
                trackers: vec![REFUSED.to_string()],
            }],
            ..Default::default()
        })
    };
    let app = axum::Router::new()
        .route(LEASE, post(lease))
        .route(RELEASE, post(|| async { Json(Ack::default()) }))
        .route(LIVENESS_RESULTS, post(|| async { Json(Ack::default()) }));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let c = Arc::<SeedCounters>::default();
    let (tx, stop) = watch::channel(false);
    let client = Client::new(&base, &"t".repeat(32)).unwrap();
    let governor = Arc::new(Governor::default());
    let task = tokio::spawn(seeds::run(
        client,
        no_dht(),
        10,
        Duration::from_secs(900),
        governor,
        c.clone(),
        stop,
    ));
    let started = Instant::now();
    while c.released.load(Ordering::Relaxed) == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "not given back"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    tx.send(true).unwrap();
    task.await.unwrap().unwrap();
    let r = c.report();
    assert_eq!((r.leases, r.no_room, r.released), (1, 1, 1));
    assert_eq!((r.checked, r.errors), (0, 0));
}
