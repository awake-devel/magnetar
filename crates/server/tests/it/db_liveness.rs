//! `magnetar_server::db::liveness` (`common::test_db`). The clock is that of
//! Postgres, so tests move the rows, not the time. Trackers are in-process fakes.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::common::fixtures::*;
use crate::common::*;

use magnetar_core::hash::InfoHash;
use magnetar_core::liveness::{AddrPolicy, BatchReport, LivenessConfig, Scraper};
use magnetar_core::model::{Liveness, LivenessSource};
use magnetar_server::db::liveness::{
    Boost, Boosts, Checker, Due, LEASES_LOCK, Recorded, by_ids, claim, count_totals, get, history,
    housekeeping, leases_held, make_partitions, pass, prune_leases, recheck_worker, record,
    record_forced, release, run_batch, settle, stats, trackers_listed,
};
use magnetar_server::db::pools::maintenance;
use sqlx::types::chrono::{DateTime, Utc};
use sqlx::{AssertSqlSafe, FromRow, PgPool};
use tokio::net::UdpSocket;

const HOUR: i64 = 3600;
const DAY: i64 = 86_400;
const TTL: Duration = Duration::from_secs(900);
const EEE: Checker<'static> = Checker {
    name: "eee",
    dht: true,
};
const OTHER: Checker<'static> = Checker {
    name: "other",
    dht: true,
};
/// A checker that only asks trackers.
const NO_DHT: Checker<'static> = Checker {
    name: "",
    dht: false,
};
const FILE: &[(&str, u64)] = &[("a.mkv", 1000)];

#[derive(Clone, Debug, PartialEq, FromRow)]
struct Row {
    lane: i16,
    due_at: DateTime<Utc>,
    checked_at: Option<DateTime<Utc>>,
    answered_at: Option<DateTime<Utc>>,
    fresh_until: Option<DateTime<Utc>>,
    hot_until: Option<DateTime<Utc>>,
    seeders: Option<i32>,
    dht_peers_est: Option<i32>,
    indexed_peers: Option<i32>,
    dead_streak: i16,
    error_streak: i16,
    dht_only: bool,
    source: String,
    checked_by: Option<String>,
}

impl Row {
    /// Seconds from the last check to the next.
    fn wait(&self) -> i64 {
        (self.due_at - self.checked_at.unwrap()).num_seconds()
    }
}

/// `secs`, moved by at most 10 %.
#[track_caller]
fn about(got: i64, secs: i64) {
    assert!(
        (got - secs).abs() <= secs / 10 + 2,
        "{got} s, expected about {secs} s"
    );
}

async fn row(pool: &PgPool, id: i64) -> Row {
    sqlx::query_as("SELECT * FROM liveness WHERE torrent_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn sql(pool: &PgPool, sql: impl Into<String>) {
    sqlx::query(AssertSqlSafe(sql.into()))
        .execute(pool)
        .await
        .unwrap();
}

async fn num(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT ({sql})::int8")))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A listed torrent without a tracker of its own unless `trackers` names some, first seen `age` ago.
async fn listed(pool: &PgPool, n: u64, age: i64, trackers: &[&str]) -> i64 {
    let mut t = torrent(n, 1, NOW, n, &format!("torrent {n}"));
    t.p.trackers = trackers.iter().map(|t| t.to_string()).collect();
    let id = listing(pool, t).await.torrent_id;
    sql(
        pool,
        format!(
            "UPDATE torrents SET first_seen_at = now() - interval '{age} seconds' WHERE id = {id};"
        ),
    )
    .await;
    sql(
        pool,
        format!(
            "UPDATE liveness SET due_at = now() - interval '{age} seconds' WHERE torrent_id = {id}"
        ),
    )
    .await;
    id
}

const UDP: &str = "udp://tracker.example.org:1337/announce";

fn answer(n: u64, seeders: Option<u32>) -> Liveness {
    Liveness {
        infohash: ih(n),
        seeders,
        leechers: seeders,
        completed: None,
        dht_peers_est: None,
        source: if seeders.is_some() {
            LivenessSource::Udp
        } else {
            LivenessSource::None
        },
        trackers_ok: u16::from(seeders.is_some()),
        trackers_failed: 0,
        // The clock of a checker counts for nothing.
        checked_at: 5,
        expires_at: 6,
    }
}

fn from_dht(n: u64, peers: u32) -> Liveness {
    Liveness {
        dht_peers_est: Some(peers),
        source: LivenessSource::Dht,
        ..answer(n, None)
    }
}

fn hashes(due: &[Due]) -> Vec<InfoHash> {
    due.iter().map(|d| d.infohash).collect()
}

fn all(ns: impl IntoIterator<Item = u64>) -> Vec<InfoHash> {
    ns.into_iter().map(hash).collect()
}

/// Make the torrent due and take it as `who`.
async fn take(pool: &PgPool, who: Checker<'_>, id: i64, n: u64) {
    sql(
        pool,
        format!("UPDATE liveness SET due_at = now() - interval '1 second' WHERE torrent_id = {id}"),
    )
    .await;
    assert_eq!(hashes(&claim(pool, who, 1, TTL).await.unwrap()), [hash(n)]);
}

/// One full check by `who`.
async fn check(pool: &PgPool, who: Checker<'_>, id: i64, n: u64, l: Liveness) -> Recorded {
    take(pool, who, id, n).await;
    let r = record(pool, who, &[l]).await.unwrap();
    assert_eq!(r.accepted, 1);
    r
}

// ---------------------------------------------------------------------------------------------
// Claims and leases
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_claim_takes_the_lanes_in_order_and_each_torrent_once() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    for n in 1..=3 {
        listed(pool, n, n as i64 * HOUR, &[UDP]).await; // new, 1 the newest
    }
    for n in 4..=8u64 {
        let id = listed(pool, n, 400 * DAY, &[UDP]).await;
        checked(pool, id, 1).await;
        // 4 is due since 4 h, 5 since 5 h ...; 8 is not due.
        let (lane, due) = match n {
            6 => (4, -6),
            7 => (3, -7),
            8 => (0, 1),
            _ => (0, -(n as i64)),
        };
        sql(
            pool,
            format!(
                "UPDATE liveness SET lane = {lane}, due_at = now() + interval '{due} hours'
                 WHERE torrent_id = {id}"
            ),
        )
        .await;
    }
    // A second listing of 1 names another tracker.
    // Dated now: an older date would move 1 among the new ones.
    let mut t = torrent(100, 2, magnetar_core::now(), 1, "again");
    t.p.trackers = vec!["http://t.example.org/announce".into(), UDP.into()];
    listing(pool, t).await;

    let first = claim(pool, EEE, 4, TTL).await.unwrap();
    assert_eq!(hashes(&first), all([6, 7, 1, 2]));
    let mut trackers = first[2].trackers.clone();
    trackers.sort();
    assert_eq!(trackers, ["http://t.example.org/announce", UDP]);
    let second = claim(pool, OTHER, 100, TTL).await.unwrap();
    assert_eq!(hashes(&second), all([3, 5, 4]));
    assert!(claim(pool, NO_DHT, 100, TTL).await.unwrap().is_empty());
    let held = leases_held(pool).await.unwrap();
    assert_eq!((held["eee"], held["other"], held.len()), (4, 3, 2));
    assert_eq!(
        num(pool, "SELECT count(*) FROM liveness WHERE due_at <= now()").await,
        7,
        "a claim does not touch the schedule"
    );

    // Nobody answers: they come back when the lease ends, and the row goes an hour later.
    sql(
        pool,
        "UPDATE liveness_leases SET leased_at = now() - interval '70 min',
             expires_at = now() - interval '50 min' WHERE worker = 'eee'",
    )
    .await;
    assert_eq!(prune_leases(pool).await.unwrap(), 0);
    assert_eq!(
        hashes(&claim(pool, OTHER, 100, TTL).await.unwrap()),
        all([6, 7, 1, 2])
    );
    sql(
        pool,
        "UPDATE liveness_leases SET leased_at = now() - interval '2 hours',
             expires_at = now() - interval '61 min' WHERE worker = 'eee'",
    )
    .await;
    assert_eq!(prune_leases(pool).await.unwrap(), 1);
}

/// Two claims wait for each other and share the torrents out.
#[tokio::test]
async fn two_claims_at_once_are_disjoint() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    for n in 1..=6 {
        listed(&pool, n, HOUR, &[UDP]).await;
    }
    let mut gate = db.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LEASES_LOCK)
        .execute(&mut *gate)
        .await
        .unwrap();
    let go = |who: Checker<'static>| {
        let pool = pool.clone();
        tokio::spawn(async move { claim(&pool, who, 4, TTL).await.unwrap() })
    };
    let (a, b) = (go(EEE), go(OTHER));
    until_n_blocked(&db, 2).await;
    gate.commit().await.unwrap();
    let (a, b) = (hashes(&a.await.unwrap()), hashes(&b.await.unwrap()));
    assert_eq!(a.len() + b.len(), 6);
    let met: HashSet<_> = a.into_iter().chain(b).collect();
    assert_eq!(met.len(), 6);
}

/// Wait until `n` connections of this test wait for a lock.
async fn until_n_blocked(db: &TestDb, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE application_name = current_setting('application_name')
               AND cardinality(pg_blocking_pids(pid)) > 0",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        if waiting >= n {
            return;
        }
        assert!(Instant::now() < deadline, "{waiting} of {n} waited");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// `n` listed torrents with a tracker, by SQL: infohashes `ih(1)` to `ih(n)`, due.
async fn many(pool: &PgPool, n: u64) {
    many_in(pool, n, "1, false").await;
}

/// The same with this lane and `dht_only`, two expressions over `id`.
async fn many_in(pool: &PgPool, n: u64, lane: &str) {
    sql(
        pool,
        format!(
            "INSERT INTO torrents (first_seen_at, first_source, infohash, attrs)
             SELECT now() - interval '400 days', 1, decode(lpad(to_hex(i), 40, '0'), 'hex'), '{{}}'
             FROM generate_series(1, {n}) i"
        ),
    )
    .await;
    sql(
        pool,
        format!(
            "INSERT INTO liveness (torrent_id, lane, dht_only, due_at)
             SELECT id, {lane}, first_seen_at FROM torrents"
        ),
    )
    .await;
}

/// MAGNETAR_LIVENESS_BATCH goes to 50,000, a lease row holds 5,000.
#[tokio::test]
async fn a_batch_larger_than_a_lease_row() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 5003).await;
    let server = Checker::server(true);
    let due = claim(pool, server, 50_000, TTL).await.unwrap();
    assert_eq!(due.len(), 5003);
    assert_eq!(num(pool, "SELECT count(*) FROM liveness_leases").await, 2);
    let mut res: Vec<Liveness> = (1..=5003).map(|n| answer(n, Some(2))).collect();
    // Twice in one upload: counted once. No hash: left out.
    res.push(answer(7, Some(9)));
    res.push(Liveness {
        infohash: "zz".into(),
        ..answer(1, Some(1))
    });
    let r = record(pool, server, &res).await.unwrap();
    assert_eq!((r.accepted, r.history, r.reindexed), (5003, 5003, 5003));
    assert_eq!(num(pool, "SELECT count(*) FROM liveness_leases").await, 0);
    assert_eq!(get(pool, hash(7)).await.unwrap().unwrap().seeders, Some(9));
}

/// API-6: a leaked token cannot reserve the whole table.
#[tokio::test]
async fn a_worker_that_never_answers_gets_no_more() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 10_600).await;
    for _ in 0..2 {
        assert_eq!(claim(pool, EEE, 5000, TTL).await.unwrap().len(), 5000);
    }
    assert!(claim(pool, EEE, 500, TTL).await.unwrap().is_empty());
    assert_eq!(claim(pool, OTHER, 500, TTL).await.unwrap().len(), 500);
    // Asking for more at a time allows for more.
    assert_eq!(claim(pool, EEE, 5000, TTL).await.unwrap().len(), 100);
}

#[tokio::test]
async fn a_worker_gives_back_half_a_batch_and_then_the_rest() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    for n in 1..=5 {
        listed(pool, n, HOUR, &[UDP]).await;
    }
    assert_eq!(claim(pool, EEE, 5, TTL).await.unwrap().len(), 5);
    assert_eq!(release(pool, "other", &all(1..=5)).await.unwrap(), 0);
    assert_eq!(release(pool, "eee", &all([1, 2, 99])).await.unwrap(), 2);
    assert_eq!(leases_held(pool).await.unwrap()["eee"], 3);
    let again = claim(pool, OTHER, 5, TTL).await.unwrap();
    assert_eq!(
        hashes(&again).into_iter().collect::<HashSet<_>>(),
        all([1, 2]).into_iter().collect()
    );
    // Its answer for what it gave back does not count.
    assert_eq!(
        record(pool, EEE, &[answer(1, Some(1))]).await.unwrap(),
        Recorded::default()
    );
    // One answered, the other two given back: nothing is left of the lease.
    let r = record(pool, EEE, &[answer(3, Some(1))]).await.unwrap();
    assert_eq!(r.accepted, 1);
    assert_eq!(release(pool, "eee", &all([4, 5])).await.unwrap(), 2);
    let left = "SELECT count(*) FROM liveness_leases WHERE worker = 'eee'";
    assert_eq!(num(pool, left).await, 0);
    assert_eq!(claim(pool, OTHER, 5, TTL).await.unwrap().len(), 2);
}

// ---------------------------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn only_the_holder_answers_and_only_once() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    for n in 1..=3 {
        listed(pool, n, 400 * DAY, &[UDP]).await;
    }
    assert_eq!(claim(pool, EEE, 3, TTL).await.unwrap().len(), 3);
    let res: Vec<_> = (1..=4).map(|n| answer(n, Some(4))).collect();
    let none = Recorded::default();
    assert_eq!(record(pool, OTHER, &res).await.unwrap(), none);
    assert_eq!(
        record(pool, Checker::server(true), &res).await.unwrap(),
        none
    );
    let r = record(pool, EEE, &res[..2]).await.unwrap();
    assert_eq!((r.accepted, r.left, r.history, r.reindexed), (2, 0, 2, 2));
    // Again, with the one that was missing: only that one counts.
    assert_eq!(record(pool, EEE, &res).await.unwrap().accepted, 1);
    assert_eq!(record(pool, EEE, &res).await.unwrap(), none);
    assert_eq!(num(pool, "SELECT count(*) FROM liveness_leases").await, 0);
    assert_eq!(
        num(
            pool,
            "SELECT sum(n) FROM counter_deltas WHERE metric = 'liveness_checks'"
        )
        .await,
        3
    );
    let l = get(pool, hash(1)).await.unwrap().unwrap();
    assert_eq!((l.seeders, l.source), (Some(4), LivenessSource::Udp));
    assert!(
        (l.checked_at - magnetar_core::now()).abs() < 60,
        "our clock"
    );
    about(l.expires_at - l.checked_at, 4 * DAY);
}

/// The late answer of a lease that ended counts, but not once somebody else has the torrent.
#[tokio::test]
async fn a_late_answer_counts_until_the_torrent_is_handed_out_again() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    for n in 1..=2 {
        listed(pool, n, n as i64 * HOUR, &[UDP]).await;
    }
    assert_eq!(claim(pool, EEE, 2, TTL).await.unwrap().len(), 2);
    sql(
        pool,
        "UPDATE liveness_leases SET leased_at = now() - interval '20 min',
             expires_at = now() - interval '5 min'",
    )
    .await;
    assert_eq!(hashes(&claim(pool, OTHER, 1, TTL).await.unwrap()), all([1]));
    let r = record(pool, EEE, &[answer(1, Some(1)), answer(2, Some(2))]).await;
    assert_eq!(r.unwrap().accepted, 1);
    assert!(get(pool, hash(1)).await.unwrap().is_none());
    let r = record(pool, OTHER, &[answer(1, Some(8)), answer(2, Some(8))]).await;
    assert_eq!(r.unwrap().accepted, 1);
    let seeders = |l: Option<Liveness>| l.unwrap().seeders;
    assert_eq!(seeders(get(pool, hash(1)).await.unwrap()), Some(8));
    assert_eq!(seeders(get(pool, hash(2)).await.unwrap()), Some(2));
}

/// The same upload twice at the same moment (a proxy or a worker that repeats a request).
#[tokio::test]
async fn the_same_upload_twice_at_once_counts_once() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    let mut ids = Vec::new();
    for n in 1..=20 {
        ids.push(listed(&pool, n, HOUR, &[UDP]).await);
    }
    assert_eq!(claim(&pool, EEE, 20, TTL).await.unwrap().len(), 20);
    let mut gate = db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM liveness WHERE torrent_id = $1 FOR UPDATE")
        .bind(ids[0])
        .execute(&mut *gate)
        .await
        .unwrap();
    let up = || {
        let pool = pool.clone();
        tokio::spawn(async move {
            let res: Vec<_> = (1..=20).map(|n| answer(n, Some(0))).collect();
            record(&pool, EEE, &res).await.unwrap().accepted
        })
    };
    let (a, b) = (up(), up());
    until_n_blocked(&db, 2).await;
    gate.commit().await.unwrap();
    let (a, b) = (a.await.unwrap(), b.await.unwrap());
    assert_eq!((a.min(b), a.max(b)), (0, 20));
    let pool = &pool;
    assert_eq!(
        num(
            pool,
            "SELECT sum(n) FROM counter_deltas WHERE metric = 'liveness_checks'"
        )
        .await,
        20
    );
    assert_eq!(num(pool, "SELECT max(dead_streak) FROM liveness").await, 1);
}

/// Two uploads answer the two halves of a batch at once: the lease goes with the second.
#[tokio::test]
async fn the_last_two_halves_of_a_batch_close_its_lease() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    for n in 1..=4 {
        listed(&pool, n, HOUR, &[UDP]).await;
    }
    assert_eq!(claim(&pool, EEE, 4, TTL).await.unwrap().len(), 4);
    let mut gate = db.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LEASES_LOCK)
        .execute(&mut *gate)
        .await
        .unwrap();
    let up = |ns: [u64; 2]| {
        let pool = pool.clone();
        tokio::spawn(async move {
            let res = ns.map(|n| answer(n, Some(1)));
            record(&pool, EEE, &res).await.unwrap().accepted
        })
    };
    let (a, b) = (up([1, 2]), up([3, 4]));
    // Both have written their rows, neither sees the other's.
    until_n_blocked(&db, 2).await;
    gate.commit().await.unwrap();
    assert_eq!((a.await.unwrap(), b.await.unwrap()), (2, 2));
    assert_eq!(num(&pool, "SELECT count(*) FROM liveness_leases").await, 0);
}

/// BG-1: an outage of the trackers must neither wipe the counts nor bring everything back in an hour.
#[tokio::test]
async fn a_miss_keeps_the_counts_and_the_interval() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = listed(pool, 1, 400 * DAY, &[UDP]).await;
    // Never answered: soon again.
    let r = check(pool, EEE, id, 1, answer(1, None)).await;
    assert_eq!((r.left, r.history, r.reindexed), (0, 0, 0));
    let miss = row(pool, id).await;
    about(miss.wait(), HOUR);
    assert_eq!((miss.lane, miss.error_streak), (0, 1));
    assert_eq!((miss.source.as_str(), miss.seeders), ("none", None));
    let l = get(pool, hash(1)).await.unwrap().unwrap();
    assert_eq!((l.source, l.best_peers()), (LivenessSource::None, None));

    check(pool, EEE, id, 1, answer(1, Some(5))).await;
    let known = row(pool, id).await;
    assert_eq!((known.error_streak, known.dead_streak), (0, 0));
    about(known.wait(), 4 * DAY);
    assert_eq!(known.fresh_until, Some(known.due_at));
    for misses in 1..=8 {
        check(pool, OTHER, id, 1, answer(1, None)).await;
        let r = row(pool, id).await;
        assert_eq!(r.error_streak, misses);
        about(r.wait(), if misses < 8 { 4 * DAY } else { 7 * DAY });
        // All of the answer stays, its author too (API-6).
        assert!(r.checked_at > known.checked_at);
        let kept = Row {
            due_at: known.due_at,
            checked_at: known.checked_at,
            error_streak: 0,
            ..r
        };
        assert_eq!(kept, known);
    }
    assert_eq!(known.checked_by.as_deref(), Some("eee"));
    let points = "SELECT count(*) FROM liveness_history";
    assert_eq!(num(pool, points).await, 1, "no point without an answer");
}

/// BG-3, READ-3: the index hears of a seed check only when the number moved.
#[tokio::test]
async fn dead_again_and_again_is_one_search_change() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = dht_torrent(pool, 1, "a", FILE).await; // 3 peers at discovery
    sql(pool, "DELETE FROM search_changes").await;
    let changes = "SELECT count(*) FROM search_changes";
    for (seeders, sum, indexed) in [
        (0, 1, 0),
        (0, 1, 0),
        (0, 1, 0),
        (1, 2, 1),
        (6, 2, 1), // moved by 5: not worth a new document
        (7, 3, 7),
        (0, 4, 0),
    ] {
        check(pool, EEE, id, 1, answer(1, Some(seeders))).await;
        assert_eq!(num(pool, changes).await, sum, "after {seeders}");
        let r = row(pool, id).await;
        assert_eq!(r.indexed_peers, Some(indexed));
        assert_eq!(r.seeders, Some(seeders as i32), "the exact number is here");
    }
}

/// What a worker may not say: `discovery` is no check, and an answer without a number is none.
#[tokio::test]
async fn odd_results_are_misses() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = listed(pool, 1, DAY, &[UDP]).await;
    for source in [LivenessSource::Discovery, LivenessSource::Udp] {
        let mut l = answer(1, None);
        l.source = source;
        l.dht_peers_est = (source == LivenessSource::Discovery).then_some(9);
        check(pool, EEE, id, 1, l).await;
        let r = row(pool, id).await;
        assert_eq!((r.source.as_str(), r.answered_at), ("none", None));
    }
    let huge = Liveness {
        trackers_ok: u16::MAX,
        ..answer(1, Some(u32::MAX))
    };
    check(pool, EEE, id, 1, huge).await;
    let l = get(pool, hash(1)).await.unwrap().unwrap();
    assert_eq!(l.seeders, Some(i32::MAX as u32));
    assert_eq!(l.trackers_ok, i16::MAX as u16);
}

#[tokio::test]
async fn a_torrent_deleted_during_a_batch_does_not_fail_it() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = listed(pool, 1, HOUR, &[UDP]).await;
    listed(pool, 2, HOUR, &[UDP]).await;
    assert_eq!(claim(pool, EEE, 2, TTL).await.unwrap().len(), 2);
    sql(pool, format!("DELETE FROM torrents WHERE id = {id}")).await;
    let res = [answer(1, Some(1)), answer(2, Some(1))];
    assert_eq!(record(pool, EEE, &res).await.unwrap().accepted, 1);
    assert_eq!(num(pool, "SELECT count(*) FROM liveness_leases").await, 0);
}

/// D113: a forced check needs no lease, and what a checker finds meanwhile comes too late.
#[tokio::test]
async fn a_forced_check() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = listed(pool, 1, HOUR, &[UDP]).await;
    take(pool, EEE, id, 1).await;
    assert!(
        record_forced(pool, true, &answer(1, Some(3)))
            .await
            .unwrap()
    );
    assert!(
        !record_forced(pool, true, &answer(2, Some(3)))
            .await
            .unwrap()
    );
    let r = record(pool, EEE, &[answer(1, Some(9))]).await.unwrap();
    assert_eq!(r, Recorded::default());
    let r = row(pool, id).await;
    assert_eq!((r.seeders, r.checked_by), (Some(3), None));
    assert_eq!(prune_leases(pool).await.unwrap(), 0);
}

/// Results, boosts and a forced check lock the rows by id, not in the order of the request: whoever
/// waits for the first row holds none of the others. (A deadlock would be repeated, so only the
/// locks themselves show it.)
#[tokio::test]
async fn rows_are_locked_in_the_order_of_their_ids() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    // The order of the infohashes is the reverse of that of the ids.
    let mut ids = Vec::new();
    for n in (1..=40).rev() {
        ids.push(listed(&pool, n, HOUR, &[UDP]).await);
    }
    assert_eq!(claim(&pool, EEE, 40, TTL).await.unwrap().len(), 40);
    let mut gate = db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM liveness WHERE torrent_id = $1 FOR UPDATE")
        .bind(ids[0])
        .execute(&mut *gate)
        .await
        .unwrap();
    let results = tokio::spawn({
        let pool = pool.clone();
        async move {
            let res: Vec<_> = (1..=40).map(|n| answer(n, Some(1))).collect();
            record(&pool, EEE, &res).await.unwrap().accepted
        }
    });
    let boost = tokio::spawn({
        let pool = pool.clone();
        async move {
            let boosts = Boosts::default();
            boosts.add(all(1..=40), Boost::Opened);
            boosts.flush(&pool).await.unwrap()
        }
    });
    until_n_blocked(&db, 2).await;
    let free: Vec<i64> = sqlx::query_scalar(
        "SELECT torrent_id FROM liveness WHERE torrent_id > $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(ids[0])
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(free.len(), 39);
    gate.commit().await.unwrap();
    assert_eq!((results.await.unwrap(), boost.await.unwrap()), (40, 40));
}

/// A page of listings with trackers, in order of infohash as `put_claim` wants it, against a batch
/// of results for the same torrents, whose ids run the other way. The claims lock no seed row; the
/// one statement at the end locks them by id, like the batch.
#[tokio::test]
async fn a_page_of_listings_locks_the_seed_rows_last_and_by_id() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    let mut ids = Vec::new();
    for n in (1..=20).rev() {
        ids.push(dht_torrent(&pool, n, "a", FILE).await);
    }
    assert!(ids.is_sorted());
    sql(&pool, "UPDATE liveness SET due_at = now()").await;
    assert_eq!(claim(&pool, EEE, 20, TTL).await.unwrap().len(), 20);
    let free = |after: i64| {
        let pool = db.pool().clone();
        async move {
            sqlx::query("SELECT 1 FROM liveness WHERE torrent_id > $1 FOR UPDATE SKIP LOCKED")
                .bind(after)
                .fetch_all(&pool)
                .await
                .unwrap()
                .len()
        }
    };

    let mut page = pool.begin().await.unwrap();
    let mut claims = Vec::new();
    for n in 1..=20 {
        let mut t = torrent(n, 1, NOW, n, "a");
        t.p.trackers = vec![UDP.into()];
        claims.push(listing_in(&mut page, t).await.claimed);
    }
    assert!(claims.iter().all(|c| c.tracker));
    assert_eq!(free(0).await, 20, "the claims hold no seed row");

    let mut gate = db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM liveness WHERE torrent_id = $1 FOR UPDATE")
        .bind(ids[0])
        .execute(&mut *gate)
        .await
        .unwrap();
    let page = tokio::spawn(async move {
        trackers_listed(&mut page, &claims).await.unwrap();
        page.commit().await.unwrap();
    });
    let results = tokio::spawn({
        let pool = pool.clone();
        async move {
            let res: Vec<_> = (1..=20).map(|n| from_dht(n, 1)).collect();
            record(&pool, EEE, &res).await.unwrap().accepted
        }
    });
    until_n_blocked(&db, 2).await;
    assert_eq!(free(ids[0]).await, 19, "who waits for the first holds none");
    gate.commit().await.unwrap();
    page.await.unwrap();
    assert_eq!(results.await.unwrap(), 20);
    let marked = "SELECT count(*) FROM liveness WHERE dht_only";
    assert_eq!(num(&pool, marked).await, 0);
}

/// Overlapping batches of results, boosts, page views and releases from six connections: locks are
/// taken in key order, so nothing fails, not even once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_writers_do_not_fail() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    many(&pool, 300).await;
    let mut tasks = Vec::new();
    for w in 0..3u64 {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move {
            let who = Checker {
                name: ["a", "b", ""][w as usize],
                dht: w != 2,
            };
            for i in 0..25u64 {
                sqlx::query("UPDATE liveness SET due_at = now() WHERE torrent_id = $1")
                    .bind((w * 100 + i) as i64)
                    .execute(&pool)
                    .await?;
                let due = claim(&pool, who, 120, TTL).await?;
                let mut res: Vec<Liveness> = due
                    .iter()
                    .map(|d| Liveness {
                        infohash: d.infohash.to_string(),
                        ..answer(1, (i % 3 > 0).then_some(i as u32))
                    })
                    .collect();
                res.sort_by_cached_key(|_| rand::random::<u32>());
                let half = res.len() / 2;
                record(&pool, who, &res[..half]).await?;
                record_forced(&pool, true, &answer(1 + (i * 7) % 300, Some(1))).await?;
                release(&pool, who.name, &hashes(&due)).await?;
            }
            Ok::<_, sqlx::Error>(())
        }));
    }
    for w in 0..3u64 {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move {
            let boosts = Boosts::default();
            for i in 0..40u64 {
                let why = [Boost::Shown, Boost::Saved, Boost::Opened][(i % 3) as usize];
                boosts.add((0..150).map(|k| hash(1 + (k * 13 + i * w) % 300)), why);
                boosts.flush(&pool).await?;
            }
            Ok(())
        }));
    }
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    assert!(leases_held(&pool).await.unwrap().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Checkers without DHT
// ---------------------------------------------------------------------------------------------

/// BG-1, NET-2: a checker without DHT leaves torrents without a tracker to those who can ask the DHT.
#[tokio::test]
async fn a_checker_without_dht_takes_nothing_away() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let found = dht_torrent(pool, 1, "found by the crawler", FILE).await;
    let bare = listed(pool, 2, 3 * DAY, &[]).await;
    let wss = listed(pool, 3, 4 * DAY, &["wss://tracker.example.org/"]).await;
    let own = listed(pool, 4, 5 * DAY, &[UDP]).await;
    sql(
        pool,
        "UPDATE liveness SET due_at = now() - interval '1 day'",
    )
    .await;
    // A result that an earlier DHT check left: dead for long.
    sql(
        pool,
        format!(
            "UPDATE liveness SET lane = 0, checked_at = now() - interval '8 days', source = 'dht',
                 answered_at = now() - interval '8 days', fresh_until = due_at, dht_peers_est = 0,
                 dead_streak = 3, checked_by = 'eee' WHERE torrent_id = {wss}"
        ),
    )
    .await;
    let before = (
        row(pool, found).await,
        row(pool, bare).await,
        row(pool, wss).await,
    );

    // It does not get what the crawler found. The others it may try once, on the public trackers.
    let due = claim(pool, NO_DHT, 10, TTL).await.unwrap();
    let got: HashSet<_> = hashes(&due).into_iter().collect();
    assert_eq!(got, all([2, 3, 4]).into_iter().collect());
    let misses = [2, 3, 4].map(|n| answer(n, None));
    let r = record(pool, NO_DHT, &misses).await.unwrap();
    assert_eq!((r.accepted, r.left), (3, 2));

    // Nothing added, nothing pushed back; only marked.
    let marked = |r: Row| Row {
        dht_only: true,
        ..r
    };
    assert_eq!(row(pool, found).await, before.0);
    assert_eq!(row(pool, bare).await, marked(before.1));
    assert_eq!(row(pool, wss).await, marked(before.2));
    let r = row(pool, own).await;
    assert_eq!(
        (r.error_streak, r.dht_only),
        (1, false),
        "its tracker failed"
    );
    assert_eq!(
        num(
            pool,
            "SELECT sum(n) FROM counter_deltas WHERE metric = 'liveness_checks'"
        )
        .await,
        1
    );

    // Not a second time, and nobody waits for the lease to end.
    assert!(claim(pool, NO_DHT, 10, TTL).await.unwrap().is_empty());
    assert_eq!(num(pool, "SELECT count(*) FROM liveness_leases").await, 0);
    let due = claim(pool, EEE, 10, TTL).await.unwrap();
    assert_eq!(due.len(), 3);

    // The DHT answers for two of them, a public tracker for the third: that one any checker can do.
    let res = [from_dht(1, 0), from_dht(2, 7), answer(3, Some(2))];
    assert_eq!(record(pool, EEE, &res).await.unwrap().accepted, 3);
    let flag = |id| async move { row(pool, id).await.dht_only };
    assert_eq!(
        (flag(found).await, flag(bare).await, flag(wss).await),
        (true, true, false)
    );
    sql(
        pool,
        "UPDATE liveness SET due_at = now() WHERE NOT dht_only",
    )
    .await;
    assert_eq!(claim(pool, NO_DHT, 10, TTL).await.unwrap().len(), 2);
}

/// A part of the batch says nothing: only that part leaves the lease.
#[tokio::test]
async fn what_a_checker_without_dht_leaves_goes_back_at_once() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    listed(pool, 1, HOUR, &[]).await;
    listed(pool, 2, HOUR, &[UDP]).await;
    let slow = Checker {
        name: "slow",
        dht: false,
    };
    assert_eq!(claim(pool, slow, 10, TTL).await.unwrap().len(), 2);
    let r = record(pool, slow, &[answer(1, None)]).await.unwrap();
    assert_eq!((r.accepted, r.left), (1, 1));
    assert_eq!(leases_held(pool).await.unwrap()["slow"], 1);
    assert_eq!(hashes(&claim(pool, EEE, 10, TTL).await.unwrap()), all([1]));
    // A checker with DHT that finds nobody to ask has missed.
    let r = record(pool, EEE, &[answer(1, None)]).await.unwrap();
    assert_eq!((r.accepted, r.left), (1, 0));
    assert_eq!(num(pool, "SELECT sum(error_streak) FROM liveness").await, 1);
}

/// "Check now" on a server without DHT.
#[tokio::test]
async fn a_forced_miss_without_dht_changes_nothing() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = dht_torrent(pool, 1, "a", FILE).await;
    let before = row(pool, id).await;
    assert!(record_forced(pool, false, &answer(1, None)).await.unwrap());
    assert_eq!(row(pool, id).await, before);
    assert!(
        record_forced(pool, false, &answer(1, Some(4)))
            .await
            .unwrap()
    );
    let r = row(pool, id).await;
    assert_eq!((r.seeders, r.dht_only), (Some(4), false));
}

/// A publisher lists a torrent the DHT found, and names a tracker.
#[tokio::test]
async fn a_listing_with_a_tracker_opens_the_torrent_to_every_checker() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = dht_torrent(pool, 1, "a", FILE).await;
    let mut n = 10;
    for (trackers, dht_only) in [
        (vec![], true),
        (vec!["wss://t.example.org/"], true),
        (vec!["wss://t.example.org/", UDP], false),
    ] {
        n += 1;
        let mut t = torrent(n, 1, NOW, 1, "a");
        t.p.trackers = trackers.iter().map(|t| t.to_string()).collect();
        listing(pool, t).await;
        assert_eq!(row(pool, id).await.dht_only, dht_only, "{trackers:?}");
    }
}

/// Rule 21b, the batch first: it holds the row and has read that no listing names a tracker, when a
/// publisher names one. The listing waits, though the mark is not there yet, and then clears it.
#[tokio::test]
async fn a_tracker_listed_during_a_batch_is_not_lost() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    for (n, who) in [(1, EEE), (2, NO_DHT)] {
        let id = listed(&pool, n, HOUR, &[]).await;
        take(&pool, who, id, n).await;
        // The gate stops the batch after its last write to the row, before its commit.
        let mut gate = db.pool().begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(LEASES_LOCK)
            .execute(&mut *gate)
            .await
            .unwrap();
        let batch = tokio::spawn({
            let pool = pool.clone();
            async move { record(&pool, who, &[answer(n, None)]).await.unwrap() }
        });
        until_n_blocked(&db, 1).await;
        let page = tokio::spawn({
            let pool = pool.clone();
            async move {
                let mut t = torrent(10 + n, 2, NOW, n, "again");
                t.p.trackers = vec![UDP.into()];
                listing(&pool, t).await;
            }
        });
        // A listing that does not wait is done at once.
        tokio::select! {
            () = until_n_blocked(&db, 2) => {}
            () = async {
                while !page.is_finished() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
        }
        assert!(!row(db.pool(), id).await.dht_only, "not committed yet");
        gate.commit().await.unwrap();
        assert_eq!(batch.await.unwrap().accepted, 1);
        page.await.unwrap();
        assert!(!row(&pool, id).await.dht_only, "{who:?}");
    }
}

/// Rule 21b, the listing first: the batch waits for the row, and must not judge by what it could see
/// before.
#[tokio::test]
async fn a_batch_that_waited_for_a_listing_sees_its_tracker() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    for (n, who, forced) in [(1, EEE, false), (2, NO_DHT, false), (3, NO_DHT, true)] {
        let id = listed(&pool, n, HOUR, &[]).await;
        take(&pool, who, id, n).await;
        let mut page = pool.begin().await.unwrap();
        let mut t = torrent(10 + n, 2, NOW, n, "again");
        t.p.trackers = vec![UDP.into()];
        let l = listing_in(&mut page, t).await;
        trackers_listed(&mut page, &[l.claimed]).await.unwrap();
        let batch = tokio::spawn({
            let pool = pool.clone();
            async move {
                let miss = answer(n, None);
                if forced {
                    assert!(record_forced(&pool, who.dht, &miss).await.unwrap());
                } else {
                    assert_eq!(record(&pool, who, &[miss]).await.unwrap().accepted, 1);
                }
            }
        });
        until_n_blocked(&db, 1).await;
        page.commit().await.unwrap();
        batch.await.unwrap();
        assert!(!row(&pool, id).await.dht_only, "{who:?}, forced: {forced}");
    }
}

// ---------------------------------------------------------------------------------------------
// Discovery and boosts
// ---------------------------------------------------------------------------------------------

/// BG-2: peers served the dict a moment ago, so the first check can wait a week.
#[tokio::test]
async fn a_dht_torrent_counts_as_seen_alive() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = dht_torrent(pool, 1, "a", FILE).await;
    let l = get(pool, hash(1)).await.unwrap().unwrap();
    assert_eq!(
        (l.source, l.best_peers()),
        (LivenessSource::Discovery, Some(3))
    );
    let wait = l.expires_at - l.checked_at;
    assert!((7 * DAY..=7 * DAY + 17 * HOUR).contains(&wait), "{wait}");
    assert!(claim(pool, EEE, 10, TTL).await.unwrap().is_empty());
    assert!(count_totals(pool).await.unwrap());
    let s = stats(pool).await.unwrap();
    assert_eq!(
        (s.torrents, s.alive, s.never_checked, s.due_now),
        (1, 1, 0, 0)
    );
    let h = history(pool, hash(1), 90).await.unwrap().unwrap();
    assert!(h.points.is_empty(), "a discovery is no check");

    // The first check, a week later: every 2 days from then on, not every 6 hours.
    sql(
        pool,
        "UPDATE torrents SET first_seen_at = now() - interval '7 days'",
    )
    .await;
    check(pool, EEE, id, 1, from_dht(1, 5)).await;
    about(row(pool, id).await.wait(), 2 * DAY);
}

#[tokio::test]
async fn an_opened_torrent_is_checked_within_the_hour() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = dht_torrent(pool, 1, "a", FILE).await;
    let boosts = Boosts::default();
    boosts.add([hash(1), hash(99)], Boost::Shown);
    boosts.add([hash(1)], Boost::Opened);
    boosts.add([hash(1)], Boost::Shown);
    assert_eq!(boosts.flush(pool).await.unwrap(), 1, "99 is unknown");
    assert_eq!(boosts.flush(pool).await.unwrap(), 0, "written once");
    let r = row(pool, id).await;
    assert_eq!(r.lane, 4, "the strongest reason counts");
    let wait = (r.due_at - r.answered_at.unwrap()).num_seconds();
    assert_eq!(wait, HOUR, "not in 7 days");
    let hot = (r.hot_until.unwrap() - r.answered_at.unwrap()).num_seconds();
    assert!((3 * DAY..3 * DAY + 60).contains(&hot));

    // Hot for three days: every 6 h, whatever its age. A weaker reason takes nothing back.
    sql(
        pool,
        "UPDATE torrents SET first_seen_at = now() - interval '400 days'",
    )
    .await;
    check(pool, EEE, id, 1, answer(1, Some(2))).await;
    let r = row(pool, id).await;
    about(r.wait(), 6 * HOUR);
    boosts.add([hash(1)], Boost::Saved);
    boosts.flush(pool).await.unwrap();
    let still = row(pool, id).await;
    let cap = r.checked_at.unwrap() + Duration::from_secs(6 * 3600);
    assert_eq!((still.lane, still.due_at), (4, r.due_at.min(cap)));
    sql(
        pool,
        "UPDATE liveness SET hot_until = now() - interval '1 s'",
    )
    .await;
    check(pool, EEE, id, 1, answer(1, Some(2))).await;
    let r = row(pool, id).await;
    assert_eq!((r.lane, r.hot_until), (0, None));
    about(r.wait(), 4 * DAY);
}

/// Every search used to make 50 torrents hot for 3 days: 600 checks.
#[tokio::test]
async fn a_search_brings_its_hits_forward_once() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let boosts = Boosts::default();
    let search = || async {
        boosts.add(all([1, 2, 3]), Boost::Shown);
        boosts.flush(pool).await.unwrap()
    };
    let fresh = listed(pool, 1, 400 * DAY, &[UDP]).await;
    let stale = listed(pool, 2, 400 * DAY, &[UDP]).await;
    let new = listed(pool, 3, 400 * DAY, &[UDP]).await;
    checked(pool, fresh, 5).await;
    checked(pool, stale, 5).await;
    sql(
        pool,
        format!(
            "UPDATE liveness SET checked_at = checked_at - interval '13 hours',
                 answered_at = answered_at - interval '13 hours' WHERE torrent_id = {stale}"
        ),
    )
    .await;
    let (was_fresh, was_new) = (row(pool, fresh).await, row(pool, new).await);

    assert_eq!(search().await, 2);
    assert_eq!(row(pool, fresh).await, was_fresh, "its counts are of today");
    let r = row(pool, new).await;
    assert_eq!(
        (r.lane, r.due_at),
        (2, was_new.due_at),
        "it was due already"
    );
    let once = row(pool, stale).await;
    assert_eq!((once.lane, once.hot_until), (2, None));
    let mut due = hashes(&claim(pool, EEE, 10, TTL).await.unwrap());
    due.sort();
    assert_eq!(due, all([2, 3]));
    // Typing goes on: 0 rows.
    assert_eq!(search().await, 0);
    assert_eq!(row(pool, stale).await, once);

    // One check, and it is an ordinary torrent again.
    let res = [answer(2, Some(5)), answer(3, Some(5))];
    assert_eq!(record(pool, EEE, &res).await.unwrap().accepted, 2);
    let r = row(pool, stale).await;
    assert_eq!((r.lane, r.hot_until), (0, None));
    about(r.wait(), 4 * DAY);
    assert_eq!(search().await, 0);
    assert_eq!(row(pool, stale).await, r);
}

// ---------------------------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------------------------

/// BG-6: a server that was off for weeks has no partition for today.
#[tokio::test]
async fn a_missing_partition_is_made_and_the_batch_is_kept() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    for n in 1..=2 {
        listed(pool, n, HOUR, &[UDP]).await;
    }
    let parts = "SELECT count(*) FROM pg_inherits WHERE inhparent = 'liveness_history'::regclass";
    let all = num(pool, parts).await;
    let today: String = sqlx::query_scalar(
        "SELECT 'liveness_history_'
                || to_char(date_trunc('week', now() AT TIME ZONE 'UTC'), 'YYYYMMDD')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sql(pool, format!("DROP TABLE {today}")).await;
    assert_eq!(claim(pool, EEE, 2, TTL).await.unwrap().len(), 2);
    let res = [answer(1, Some(1)), answer(2, Some(1))];
    let r = record(pool, EEE, &res).await.unwrap();
    assert_eq!((r.accepted, r.history), (2, 2));
    assert_eq!(num(pool, parts).await, all);
    assert_eq!(num(pool, "SELECT count(*) FROM liveness_history").await, 2);
    assert_eq!(
        num(
            pool,
            "SELECT sum(n) FROM counter_deltas WHERE metric = 'liveness_checks'"
        )
        .await,
        2,
        "the failed try left nothing"
    );
}

/// Several batches find the partition missing at the same time.
#[tokio::test]
async fn two_makers_of_partitions_wait_for_each_other() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    sql(&pool, "DROP TABLE liveness_history CASCADE").await;
    sql(
        &pool,
        "CREATE TABLE liveness_history (torrent_id bigint NOT NULL, day date NOT NULL,
             PRIMARY KEY (torrent_id, day)) PARTITION BY RANGE (day)",
    )
    .await;
    // The gate stops the first one inside its CREATE TABLE.
    let mut gate = db.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE liveness_history IN ROW EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();
    let make = || {
        let pool = pool.clone();
        tokio::spawn(async move { make_partitions(&mut pool.acquire().await.unwrap()).await })
    };
    let (a, b) = (make(), make());
    until_n_blocked(&db, 2).await;
    gate.commit().await.unwrap();
    let (a, b) = (a.await.unwrap().unwrap(), b.await.unwrap().unwrap());
    assert_eq!((a.min(b), a.max(b)), (0, 9));
}

/// BG-5: at most one point a day, and only when the number moved. The chart still has both ends.
#[tokio::test]
async fn the_chart_has_few_points_and_no_gaps() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = listed(pool, 1, 400 * DAY, &[UDP]).await;
    let points = |days| async move {
        let h = history(pool, hash(1), days).await.unwrap().unwrap();
        assert_eq!(h.keep_days, 90);
        assert!(h.points.windows(2).all(|w| w[0].at < w[1].at));
        // The last one is the last answer, at its own time.
        if let Some(last) = h.points.last() {
            let l = get(pool, hash(1)).await.unwrap().unwrap();
            assert_eq!((last.at, last.seeders), (l.checked_at, l.seeders));
        }
        let now = magnetar_core::now();
        h.points
            .iter()
            .map(|p| ((now - p.at) / DAY, p.seeders.unwrap()))
            .collect::<Vec<_>>()
    };
    assert!(history(pool, hash(9), 90).await.unwrap().is_none());
    assert_eq!(points(90).await, []);

    // One check a day, for 30 days; each day everything stored gets a day older.
    let back = |days: i64| async move {
        // The parent moves rows between partitions.
        make_partitions(&mut pool.acquire().await.unwrap())
            .await
            .unwrap();
        sql(
            pool,
            format!("UPDATE liveness_history SET day = day - {days}"),
        )
        .await;
        sql(
            pool,
            format!(
                "UPDATE liveness SET history_day = history_day - {days},
                     checked_at = checked_at - interval '{days} days',
                     answered_at = answered_at - interval '{days} days',
                     fresh_until = fresh_until - interval '{days} days'"
            ),
        )
        .await;
    };
    // Room for the days before today.
    for w in 1..=14 {
        sql(
            pool,
            format!(
                "DO $$ DECLARE lo date := date_trunc('week', now() AT TIME ZONE 'UTC')::date - 7 * {w};
                 BEGIN EXECUTE format('CREATE TABLE liveness_history_%s PARTITION OF liveness_history
                     FOR VALUES FROM (%L) TO (%L)', to_char(lo, 'YYYYMMDD'), lo, lo + 7); END $$"
            ),
        )
        .await;
    }
    check(pool, EEE, id, 1, answer(1, Some(50))).await;
    back(20).await;
    check(pool, EEE, id, 1, answer(1, Some(55))).await; // wobble
    back(10).await;
    let r = check(pool, EEE, id, 1, answer(1, Some(90))).await;
    assert_eq!(r.history, 1);
    // Again on the same day: no second point, though it moved.
    let r = check(pool, EEE, id, 1, answer(1, Some(20))).await;
    assert_eq!((r.history, r.reindexed), (0, 1));
    assert_eq!(num(pool, "SELECT count(*) FROM liveness_history").await, 2);
    assert_eq!(
        points(90).await,
        [(30, 50), (0, 20)],
        "the last answer, not 90"
    );

    // Days later, unchanged: the last point moves along.
    back(5).await;
    let r = check(pool, EEE, id, 1, answer(1, Some(91))).await;
    assert_eq!(r.history, 0, "90 is what the history knows");
    let got = points(90).await;
    assert_eq!(got.iter().map(|p| p.1).collect::<Vec<_>>(), [50, 90, 91]);
    // A window that starts between two points begins with the value of that time.
    let got = points(10).await;
    assert_eq!(got.iter().map(|p| p.1).collect::<Vec<_>>(), [50, 90, 91]);
    assert_eq!(got[0].0, 10);
    assert_eq!(
        points(2).await.iter().map(|p| p.1).collect::<Vec<_>>(),
        [90, 91]
    );
    // Nobody answered in the window: nothing to show.
    back(3).await;
    assert_eq!(points(2).await, []);
}

// ---------------------------------------------------------------------------------------------
// The daemon, the status page, a bad worker
// ---------------------------------------------------------------------------------------------

/// BEP 15 fake: answers every hash with its last byte as seeders; counts scrape packets.
async fn fake_tracker() -> (String, Arc<AtomicUsize>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let url = format!("udp://{}/announce", sock.local_addr().unwrap());
    let scrapes = Arc::new(AtomicUsize::new(0));
    let n = scrapes.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            let (len, src) = sock.recv_from(&mut buf).await.unwrap();
            let req = &buf[..len];
            let action = u32::from_be_bytes(req[8..12].try_into().unwrap());
            let mut resp = action.to_be_bytes().to_vec();
            resp.extend_from_slice(&req[12..16]);
            if action == 0 {
                resp.extend_from_slice(&7u64.to_be_bytes());
            } else {
                n.fetch_add(1, Ordering::SeqCst);
                for h in req[16..].chunks(20) {
                    for v in [u32::from(h[19]), 0, 2] {
                        resp.extend_from_slice(&v.to_be_bytes());
                    }
                }
            }
            sock.send_to(&resp, src).await.unwrap();
        }
    });
    (url, scrapes)
}

fn scraper(fallback: &[&str]) -> Scraper {
    Scraper::new(LivenessConfig {
        use_dht: false,
        tracker_rps: 100.0,
        tracker_timeout: Duration::from_millis(300),
        // The fake trackers live on 127.0.0.1 (D112 test seam).
        addr_policy: AddrPolicy::loopback_for_tests(),
        fallback_trackers: fallback.iter().map(|t| t.to_string()).collect(),
        ..Default::default()
    })
}

#[tokio::test]
async fn a_batch_of_the_server() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let (tracker, scrapes) = fake_tracker().await;
    let own = listed(pool, 3, HOUR, &[&tracker]).await;
    let dead = listed(pool, 0x100, HOUR, &[&tracker]).await;
    // Without a tracker: one is known to the public tracker, the other is not (0 seeders).
    let public = listed(pool, 5, HOUR, &[]).await;
    let nowhere = listed(pool, 0x200, HOUR, &[]).await;
    let s = scraper(&[&tracker]);
    let b = run_batch(pool, &s, 100).await.unwrap().unwrap();
    assert_eq!((b.claimed, b.recorded.accepted, b.recorded.left), (4, 4, 1));
    assert_eq!((b.report.alive, b.report.dead, b.report.unknown), (2, 1, 1));
    assert_eq!(scrapes.load(Ordering::SeqCst), 1);
    let ids = [own, dead, public, nowhere];
    let live = by_ids(pool, &ids).await.unwrap();
    let seeders = ids.map(|id| live.get(&id).and_then(|l| l.seeders));
    assert_eq!(seeders, [Some(3), Some(0), Some(5), None]);
    assert!(!live.contains_key(&nowhere), "never checked");
    assert_eq!(row(pool, own).await.checked_by, None);
    assert!(run_batch(pool, &s, 100).await.unwrap().is_none());
}

/// A torrent nobody could be asked about (no room on the line for its walk) was not checked: no
/// miss and no later due time. It leaves the lease and is due again at once; the rest of the batch
/// counts.
#[tokio::test]
async fn a_torrent_nobody_was_asked_about_is_not_a_miss() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let asked = listed(pool, 1, 400 * DAY, &[UDP]).await;
    let unasked = listed(pool, 2, 400 * DAY, &[]).await;
    let before = row(pool, unasked).await;
    let server = Checker::server(true);
    assert_eq!(claim(pool, server, 10, TTL).await.unwrap().len(), 2);
    let report = BatchReport {
        no_room: vec![ih(2).to_uppercase()],
        ..Default::default()
    };
    let results = vec![answer(1, None), answer(2, None)];
    let r = settle(pool, server, results, &report).await.unwrap();
    assert_eq!(r.accepted, 1);
    assert_eq!(row(pool, asked).await.error_streak, 1);
    assert_eq!(row(pool, unasked).await, before, "not checked");
    assert!(leases_held(pool).await.unwrap().is_empty());
    let again = claim(pool, server, 10, TTL).await.unwrap();
    assert_eq!(hashes(&again), [hash(2)]);
}

/// BG-1: a switch for the server's own checks that leaves everything else running.
#[tokio::test]
async fn own_checks_off_stops_nothing_else() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let (tracker, scrapes) = fake_tracker().await;
    let id = listed(pool, 1, HOUR, &[&tracker]).await;
    sql(
        pool,
        "INSERT INTO liveness_leases (worker, leased_at, expires_at, torrent_ids)
         VALUES ('gone', now() - interval '3 hours', now() - interval '2 hours', '{1}')",
    )
    .await;
    sql(
        pool,
        "DO $$ DECLARE lo date := date_trunc('week', now() AT TIME ZONE 'UTC')::date - 140;
         BEGIN EXECUTE format('CREATE TABLE liveness_history_%s PARTITION OF liveness_history
             FOR VALUES FROM (%L) TO (%L)', to_char(lo, 'YYYYMMDD'), lo, lo + 7); END $$",
    )
    .await;
    let parts = "SELECT count(*) FROM pg_inherits WHERE inhparent = 'liveness_history'::regclass";
    assert_eq!(num(pool, parts).await, 10);

    let (s, boosts) = (scraper(&[]), Boosts::default());
    boosts.add([hash(1)], Boost::Opened);
    let mut conn = maintenance(&db.scoped_url()).await.unwrap();
    housekeeping(&mut conn, pool).await;
    assert!(pass(pool, &s, &boosts, false, 100).await.unwrap().is_none());
    assert_eq!(scrapes.load(Ordering::SeqCst), 0);
    assert_eq!(row(pool, id).await.lane, 4, "boosts are written");
    assert_eq!(num(pool, "SELECT count(*) FROM liveness_leases").await, 0);
    assert_eq!(
        num(pool, parts).await,
        9,
        "the week of 20 weeks ago is gone"
    );
    assert_eq!(stats(pool).await.unwrap().never_checked, 1);
    assert_eq!(claim(pool, EEE, 1, TTL).await.unwrap().len(), 1);
    assert_eq!(release(pool, "eee", &[hash(1)]).await.unwrap(), 1);

    let b = pass(pool, &s, &boosts, true, 100).await.unwrap().unwrap();
    assert_eq!((b.claimed, scrapes.load(Ordering::SeqCst)), (1, 1));
}

/// READ-7: the status page reads two small things; the table is counted once an hour.
#[tokio::test]
async fn totals_are_counted_once_an_hour() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    assert_eq!(stats(pool).await.unwrap(), Default::default());
    for n in 1..=5 {
        listed(pool, n, HOUR, &[UDP]).await;
    }
    assert_eq!(claim(pool, EEE, 4, TTL).await.unwrap().len(), 4);
    let due: Vec<u64> = (1..=5).collect();
    let res = due.iter().map(|&n| match n {
        1 => answer(1, Some(0)),
        2 => answer(2, None),
        n => from_dht(n, 3),
    });
    let res: Vec<_> = res.collect();
    assert_eq!(record(pool, EEE, &res).await.unwrap().accepted, 4);
    assert!(count_totals(pool).await.unwrap());
    let s = stats(pool).await.unwrap();
    assert_eq!((s.torrents, s.never_checked, s.due_now), (5, 1, 1));
    assert_eq!(s.alive + s.dead + s.unknown, 4);
    assert_eq!(s.checks_per_hour, 0, "not folded yet");
    sql(pool, "SELECT counters_fold()").await;
    // Yesterday's checks count for the part of their hour that is less than 24 hours ago.
    sql(
        pool,
        "INSERT INTO stats_series (metric, bucket_at, value) VALUES
         ('liveness_checks', now() - interval '3 hours', 100),
         ('liveness_checks', now() - interval '24 hours 30 minutes', 1000),
         ('liveness_checks', now() - interval '26 hours', 9999)",
    )
    .await;
    let s = stats(pool).await.unwrap();
    assert_eq!(s.checks_per_hour, 4);
    assert!((600..=606).contains(&s.checked_24h), "{}", s.checked_24h);

    listed(pool, 6, HOUR, &[UDP]).await;
    assert!(!count_totals(pool).await.unwrap());
    assert_eq!(stats(pool).await.unwrap().torrents, 5);
    sql(
        pool,
        "UPDATE app_state SET updated_at = now() - interval '1 hour'",
    )
    .await;
    assert!(count_totals(pool).await.unwrap());
    assert_eq!(stats(pool).await.unwrap().torrents, 6);
}

/// API-6: find what a worker with a leaked token wrote, and check it again.
#[tokio::test]
async fn the_counts_of_one_worker_are_checked_again() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let mut ids = Vec::new();
    for n in 1..=4 {
        ids.push(listed(pool, n, 400 * DAY, &[UDP]).await);
    }
    check(pool, EEE, ids[0], 1, answer(1, Some(0))).await;
    check(pool, OTHER, ids[1], 2, answer(2, Some(9))).await;
    check(pool, EEE, ids[2], 3, answer(3, Some(9))).await;
    // Its numbers are replaced: not its torrent any more.
    check(pool, EEE, ids[3], 4, answer(4, Some(9))).await;
    check(pool, Checker::server(true), ids[3], 4, answer(4, Some(1))).await;
    // Another checker got no answer: the numbers are still those of eee.
    check(pool, OTHER, ids[2], 3, answer(3, None)).await;
    // Nobody ever answered for 5 and 6; eee asked last for 5.
    for (n, first, last) in [(5, OTHER, EEE), (6, EEE, OTHER)] {
        let id = listed(pool, n, 400 * DAY, &[UDP]).await;
        check(pool, first, id, n, answer(n, None)).await;
        check(pool, last, id, n, answer(n, None)).await;
        ids.push(id);
    }
    let r = row(pool, ids[4]).await;
    assert_eq!(
        (r.checked_by.as_deref(), r.answered_at, r.error_streak),
        (Some("eee"), None, 2)
    );
    let others = || async {
        [
            row(pool, ids[1]).await,
            row(pool, ids[3]).await,
            row(pool, ids[5]).await,
        ]
    };
    let kept = others().await;
    assert_eq!(recheck_worker(pool, "eee").await.unwrap().torrents, 3);
    assert_eq!(others().await, kept);
    let r = row(pool, ids[4]).await;
    assert_eq!((r.fresh_until, r.error_streak), (None, 0));
    let mut due = hashes(&claim(pool, OTHER, 10, TTL).await.unwrap());
    due.sort();
    assert_eq!(due, all([1, 3, 5]));
    let l = get(pool, hash(3)).await.unwrap().unwrap();
    assert!(l.expires_at <= magnetar_core::now(), "not shown as current");
    assert_eq!(row(pool, ids[0]).await.dead_streak, 0);
    let res = [answer(1, Some(2)), answer(3, Some(2)), answer(5, None)];
    assert_eq!(record(pool, OTHER, &res).await.unwrap().accepted, 3);
    assert_eq!(recheck_worker(pool, "eee").await.unwrap().torrents, 0);
}

/// Entries read from the indexes of `liveness` so far. `pool` has one connection: the counts of a
/// backend are only sent when it says so.
async fn index_reads(pool: &PgPool) -> i64 {
    sql(pool, "SELECT pg_stat_force_next_flush()").await;
    num(
        pool,
        "SELECT sum(idx_tup_read) FROM pg_stat_user_indexes
         WHERE relname = 'liveness' AND schemaname = current_schema()",
    )
    .await
}

/// The claim reads an index range per lane, however many torrents wait for a checker with DHT:
/// filtering them out would read them all, at every claim.
#[tokio::test]
async fn a_claim_without_dht_does_not_read_what_it_may_not_take() {
    let Some(db) = test_db().await else { return };
    let pool = &db.one_crawl_connection().await;
    many_in(pool, 20_000, "0, id > 10").await;
    sql(pool, "ANALYZE liveness").await;
    let before = index_reads(pool).await;
    assert_eq!(claim(pool, NO_DHT, 1000, TTL).await.unwrap().len(), 10);
    let read = index_reads(pool).await - before;
    assert!(
        (10..200).contains(&read),
        "{read} index entries for 10 torrents"
    );
}

/// The status page counts what is leased, on a table a hundred times as large: a join could read all
/// of `liveness`.
#[tokio::test]
async fn counting_the_leases_reads_only_the_leased_torrents() {
    let Some(db) = test_db().await else { return };
    let pool = &db.one_crawl_connection().await;
    many(pool, 20_000).await;
    sql(pool, "ANALYZE liveness").await;
    assert_eq!(claim(pool, EEE, 120, TTL).await.unwrap().len(), 120);
    assert_eq!(claim(pool, OTHER, 80, TTL).await.unwrap().len(), 80);
    for run in 1..=8 {
        let before = index_reads(pool).await;
        let held = leases_held(pool).await.unwrap();
        assert_eq!((held["eee"], held["other"], held.len()), (120, 80, 2));
        assert_eq!(index_reads(pool).await - before, 200, "run {run}");
    }
}

/// Postgres may keep one plan for any arrays from the sixth run of a statement on. That plan took a
/// batch for ten torrents and compared each result with each leased torrent: 5 s for 5,000 results.
#[tokio::test]
async fn the_sixth_batch_is_planned_like_the_first() {
    let Some(db) = test_db().await else { return };
    let pool = &db.one_crawl_connection().await;
    many(pool, 9000).await;
    sql(pool, "ANALYZE torrents, liveness").await;
    for _ in 0..9 {
        let due = claim(pool, EEE, 1000, TTL).await.unwrap();
        let res: Vec<Liveness> = (due.iter())
            .map(|d| Liveness {
                infohash: d.infohash.to_string(),
                ..answer(1, Some(3))
            })
            .collect();
        let (checked, rest) = res.split_at(900);
        assert_eq!(record(pool, EEE, checked).await.unwrap().accepted, 900);
        let rest: Vec<InfoHash> = (rest.iter()).map(|l| l.infohash.parse().unwrap()).collect();
        assert_eq!(release(pool, "eee", &rest).await.unwrap(), 100);
    }
    let plans: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT statement, custom_plans, generic_plans FROM pg_prepared_statements
         WHERE cardinality(parameter_types) > 0 AND statement LIKE '%liveness%'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(plans.iter().any(|(_, custom, _)| *custom >= 9), "{plans:?}");
    for (statement, _, generic) in plans {
        assert_eq!(generic, 0, "{statement}");
    }
}

/// Claim and results in batches of 1,000 on a full table (`MAGNETAR_BENCH_DOCS`, default 1 million),
/// while 20 other batches are out:
///
///   cargo test --release -p magnetar-server --test it db_liveness::bench -- --ignored --nocapture
#[tokio::test]
#[ignore = "benchmark"]
async fn bench_claim_and_results() {
    let Some(db) = test_db().await else { return };
    let pool = &db.one_crawl_connection().await;
    let n: u64 = std::env::var("MAGNETAR_BENCH_DOCS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000);
    many(pool, n).await;
    // Most have an answer; a tenth is new, half only the DHT can tell.
    sql(
        pool,
        "UPDATE liveness SET lane = 0, dht_only = torrent_id % 2 = 0, source = 'dht',
             checked_at = now() - interval '5 days', answered_at = now() - interval '5 days',
             fresh_until = due_at, seeders = torrent_id % 50, dht_peers_est = torrent_id % 50,
             indexed_peers = torrent_id % 50, history_peers = torrent_id % 50,
             history_day = current_date - 5, due_at = now() - interval '1 s' * (torrent_id % 90000)
         WHERE torrent_id % 10 > 0",
    )
    .await;
    sql(pool, "VACUUM (ANALYZE) liveness").await;
    sql(pool, "VACUUM (ANALYZE) torrents").await;
    for _ in 0..20 {
        claim(pool, OTHER, 500, TTL).await.unwrap();
    }
    for (what, who) in [("with DHT", EEE), ("without DHT", NO_DHT)] {
        let (mut claims, mut results) = (Vec::new(), Vec::new());
        let before = index_reads(pool).await;
        for i in 0..20u32 {
            let t = Instant::now();
            let due = claim(pool, who, 1000, TTL).await.unwrap();
            claims.push(t.elapsed());
            assert_eq!(due.len(), 1000);
            let res: Vec<Liveness> = due
                .iter()
                .enumerate()
                .map(|(k, d)| Liveness {
                    infohash: d.infohash.to_string(),
                    ..answer(1, (k % 5 > 0).then_some(k as u32 % 60 + i))
                })
                .collect();
            let t = Instant::now();
            assert_eq!(record(pool, who, &res).await.unwrap().accepted, 1000);
            results.push(t.elapsed());
        }
        let read = (index_reads(pool).await - before) / 20;
        claims.sort();
        results.sort();
        eprintln!(
            "{n} torrents, {what}: claim of 1,000 median {:?} max {:?}; results median {:?} max \
             {:?}; {read} index entries read per round",
            claims[10], claims[19], results[10], results[19]
        );
    }
    let t = Instant::now();
    assert!(count_totals(pool).await.unwrap());
    let count = t.elapsed();
    let t = Instant::now();
    stats(pool).await.unwrap();
    eprintln!("totals {count:?}, status page {:?}", t.elapsed());
}
