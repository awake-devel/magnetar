//! Seed checks of crawl workers (D96–D100): leases over HTTP, and two in-process workers that
//! share them. The store's own rules are in `db_liveness`, the `dht` field of a lease in
//! `switch_fleet`. Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED).

use std::time::Duration;

use crate::common::fixtures::*;
use crate::common::fleet::*;
use crate::common::*;

use magnetar_core::liveness::{AddrPolicy, LivenessConfig};
use magnetar_core::model::{Liveness, LivenessSource};
use magnetar_core::store::Store;
use magnetar_server::db::liveness::{self as live, Checker};
use magnetar_server::fleet::proto::*;
use magnetar_server::worker;
use sqlx::{AssertSqlSafe, PgPool};

async fn listed_on(pool: &PgPool, n: u64, tracker: &str) {
    let mut t = torrent(n, 1, NOW - 3600 - n as i64, n, &format!("torrent {n}"));
    t.p.trackers = vec![tracker.to_string()];
    listing(pool, t).await;
}

/// (seconds until the next check, checked at all) of torrent `n`.
async fn schedule(pool: &PgPool, n: u64) -> (i64, bool) {
    sqlx::query_as(
        "SELECT extract(epoch FROM s.due_at - now())::int8, s.checked_at IS NOT NULL
         FROM torrents t JOIN liveness s ON s.torrent_id = t.id WHERE t.infohash = $1",
    )
    .bind(hash(n))
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Let the leases of `who` run out, as after a long silence.
async fn expire(pool: &PgPool, who: &str) {
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE liveness_leases SET leased_at = leased_at - interval '20 minutes',
             expires_at = now() - interval '1 second' WHERE worker LIKE '{who}'"
    )))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn leases_are_exclusive_expire_and_come_back() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let tracker = "udp://127.0.0.1:1/announce";
    for n in 1..=10 {
        listed_on(pool, n, tracker).await;
    }
    // Not the default lease length, so that only the configured one passes.
    const LEASE_SECS: i64 = 700;
    let (base, _) = spawn(&db.store, LEASE_SECS).await;
    let (c1, c2) = (client(&base, W1), client(&base, W2));
    let lease = |max| LeaseRequest { max, dht: true };
    let ihs = |l: &Lease| -> Vec<String> { l.items.iter().map(|i| i.infohash.clone()).collect() };
    let before = magnetar_core::now();
    let a: Lease = c1.post(LEASE, &lease(6)).await.unwrap();
    // The configured length is what the worker is told and what the store keeps.
    let told = before + LEASE_SECS..=magnetar_core::now() + LEASE_SECS;
    assert!(told.contains(&a.expires_at), "{}", a.expires_at);
    let kept: Vec<i64> = sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - leased_at)::int8
         FROM liveness_leases WHERE worker = 'w1'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(kept, [LEASE_SECS]);
    let b: Lease = c2.post(LEASE, &lease(10)).await.unwrap();
    let (ia, ib) = (ihs(&a), ihs(&b));
    assert_eq!((ia.len(), ib.len()), (6, 4));
    assert!(ia.iter().all(|h| !ib.contains(h)), "never two workers");
    assert_eq!(a.items[0].trackers, [tracker]);
    // Nothing is left for anyone, the server's own checker included.
    let none: Lease = c2.post(LEASE, &lease(10)).await.unwrap();
    assert!(none.items.is_empty());
    let server = Checker::server(true);
    let own = live::claim(pool, server, 10, live::OWN_LEASE)
        .await
        .unwrap();
    assert!(own.is_empty());

    // w2 answers its lease; a result for an infohash it does not hold is ignored.
    let results = |ihs: &[String]| LivenessResults {
        dht: true,
        results: ihs
            .iter()
            .map(|h| Liveness {
                infohash: h.clone(),
                seeders: Some(3),
                leechers: Some(1),
                completed: None,
                dht_peers_est: None,
                source: LivenessSource::Udp,
                trackers_ok: 1,
                trackers_failed: 0,
                checked_at: magnetar_core::now(),
                expires_at: 0,
            })
            .collect(),
    };
    let mut mixed = ib.clone();
    mixed.push(ia[0].clone());
    let ack: Ack = c2.post(LIVENESS_RESULTS, &results(&mixed)).await.unwrap();
    assert_eq!((ack.accepted, ack.ignored), (4, 1));
    let number = |h: &String| u64::from_str_radix(h, 16).unwrap();
    for h in &ib {
        let (wait, checked) = schedule(pool, number(h)).await;
        assert!(checked && wait > 3600, "scheduled as its own check: {wait}");
        let l = db.store.get_liveness(h).await.unwrap().unwrap();
        assert_eq!(l.seeders, Some(3));
    }
    assert!(!schedule(pool, number(&ia[0])).await.1, "w1's untouched");

    // w1 dies: its lease ends and goes to w2.
    expire(pool, "w1").await;
    let again: Lease = c2.post(LEASE, &lease(10)).await.unwrap();
    let (mut got, mut want) = (ihs(&again), ia.clone());
    got.sort();
    want.sort();
    assert_eq!(got, want, "expired leases are handed out again");
    // w1's late answer for them is ignored; w2's is taken.
    let ack: Ack = c1.post(LIVENESS_RESULTS, &results(&ia)).await.unwrap();
    assert_eq!((ack.accepted, ack.ignored), (0, 6));
    // Releasing gives torrents back at once.
    let back = Release {
        infohashes: ia[..2].to_vec(),
    };
    let ack: Ack = c2.post(RELEASE, &back).await.unwrap();
    assert_eq!(ack.accepted, 2);
    let taken: Lease = c1.post(LEASE, &lease(10)).await.unwrap();
    assert_eq!(taken.items.len(), 2);
    let ack: Ack = c2.post(LIVENESS_RESULTS, &results(&ia[2..])).await.unwrap();
    assert_eq!(ack.accepted, 4);
    let held = live::leases_held(pool).await.unwrap();
    assert_eq!(held.get("w2"), None, "answered leases are gone");

    // The server's own batch claims too: a worker gets nothing it is checking.
    expire(pool, "%").await;
    sqlx::query("UPDATE liveness SET due_at = now() - interval '1 second'")
        .execute(pool)
        .await
        .unwrap();
    let own = live::claim(pool, server, 100, live::OWN_LEASE)
        .await
        .unwrap();
    assert_eq!(own.len(), 10);
    let none: Lease = c1.post(LEASE, &lease(100)).await.unwrap();
    assert!(none.items.is_empty());
}

/// Two in-process workers share the seed checks: every torrent is checked once, its counts are
/// stored under the worker that asked, and the status page counts both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_share_the_seed_checks() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let (tracker, _) = fake_tracker(|_| 5).await;
    for n in 1..=40 {
        listed_on(&pool, n, &tracker).await;
    }
    let (base, _) = spawn(&db.store, 900).await;
    let cfg = LivenessConfig {
        use_dht: false,
        tracker_rps: 100.0,
        tracker_timeout: Duration::from_millis(300),
        // The fake tracker lives on 127.0.0.1 (D112 test seam).
        addr_policy: AddrPolicy::loopback_for_tests(),
        ..Default::default()
    };
    let (_tx, stop) = tokio::sync::watch::channel(false);
    let o1 = opts(&base, W1, None, Some(cfg.clone()));
    let o2 = opts(&base, W2, None, Some(cfg));
    let dirs = [o1.state_dir.clone(), o2.state_dir.clone()];
    let budget = Some(Duration::from_secs(8));
    let r1 = tokio::spawn(worker::run(o1, stop.clone(), budget, |_| {}));
    let r2 = tokio::spawn(worker::run(o2, stop, budget, |_| {}));
    let (r1, r2) = (r1.await.unwrap().unwrap(), r2.await.unwrap().unwrap());
    assert!(r1.error.is_none() && r2.error.is_none());

    let (l1, l2) = (r1.liveness.unwrap(), r2.liveness.unwrap());
    assert_eq!(l1.accepted + l2.accepted, 40);
    assert_eq!(l1.ignored + l2.ignored, 0);
    assert!(l1.accepted > 0 && l2.accepted > 0, "both took a share");
    let by: Vec<(String, i64)> = sqlx::query_as(
        "SELECT checked_by, count(*) FROM liveness WHERE seeders = 5 AND checked_at IS NOT NULL
         GROUP BY checked_by ORDER BY checked_by",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let want = [("w1", l1.accepted), ("w2", l2.accepted)].map(|(w, n)| (w.to_string(), n as i64));
    assert_eq!(by, want);
    let st: serde_json::Value = http()
        .get(format!("{base}/api/v1/stats"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let total: u64 = (st["workers"].as_array().unwrap().iter())
        .map(|w| w["liveness_results_total"].as_u64().unwrap())
        .sum();
    assert_eq!(total, 40);
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}
