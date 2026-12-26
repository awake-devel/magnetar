//! `magnetar_server::db::triage` (`common::test_db`).

use std::collections::HashSet;
use std::time::Duration;

use crate::common::fixtures::*;
use crate::common::*;

use magnetar_core::dht::Via;
use magnetar_core::hash::InfoHash;
use magnetar_server::db::jobs::{self, Ended, Jobs, Walk};
use magnetar_server::db::torrents::block;
use magnetar_server::db::triage::{
    For, Prune, Sighting, Triaged, held, prune_loop, triage, worker_blocked,
};
use magnetar_server::geo::GeoCode;
use sqlx::PgPool;
use tokio::sync::watch;

const HOUR: u64 = 3600;
const DAY: u64 = 86_400;

fn sample(n: u64) -> Sighting {
    Sighting {
        hash: hash(n),
        via: Via::Sample,
        geo: None,
    }
}

async fn block_hash(pool: &PgPool, n: u64, origin: &str) {
    let mut tx = pool.begin().await.unwrap();
    block(&mut tx, &[hash(n)], 1, origin).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn a_batch_is_sorted_into_blocked_known_and_queued() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    block_hash(pool, 2, "dht").await;
    block_hash(pool, 3, "worker").await;
    dht_torrent(pool, 4, "Known", &[("a", 1)]).await;
    listing(pool, torrent(5, 5, NOW, 5, "Listed")).await;
    deltas(pool).await;

    let fr = GeoCode::from_parts(Some("FR"), Some(3215));
    let batch = [
        Sighting {
            geo: Some(fr),
            ..sample(1)
        },
        // The same hash again: one row, and the announce counts.
        Sighting {
            via: Via::Announce,
            geo: Some(fr),
            ..sample(1)
        },
        sample(2),
        sample(3),
        sample(4),
        sample(5),
        Sighting {
            via: Via::GetPeers,
            geo: Some(GeoCode::UNKNOWN),
            ..sample(6)
        },
        sample(7),
    ];
    let mut t = triage(pool, &batch, For::default()).await.unwrap();
    t.queued.sort_unstable();
    assert_eq!(
        t,
        Triaged {
            blocked: 2,
            known: 2,
            queued: vec![hash(1), hash(6), hash(7)],
            fresh: 3,
            capped: 0,
        }
    );
    assert_eq!(
        seen(pool, hash(1)).await.unwrap(),
        Seen {
            status: 0,
            via: 1,
            attempts: 0,
            due_min: Some(60),
            last_error: None,
            holder: None,
        }
    );
    for n in 2..=5 {
        assert_eq!(seen(pool, hash(n)).await, None, "{n}");
    }
    let geo: Vec<(Option<String>, Option<i32>)> =
        sqlx::query_as("SELECT src_cc, src_asn FROM dht_seen ORDER BY infohash")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        geo,
        [
            (Some("FR".into()), Some(3215)),
            (Some(String::new()), Some(0)),
            (None, None)
        ],
        "resolved, unknown, not resolved"
    );
    assert_eq!(
        deltas(pool).await,
        counted(&[
            ("dht_seen_announce", 1),
            ("dht_seen_get_peers", 1),
            ("dht_seen_sample", 1)
        ])
    );

    // Within the hour nothing is queued twice; after it the fetch never ran, and all are due again.
    let again = |n| [sample(n)];
    let t = triage(pool, &again(1), For::default()).await.unwrap();
    assert_eq!(t, Triaged::default());
    minutes_pass(pool, 61).await;
    let nz = Sighting {
        geo: Some(GeoCode::from_parts(Some("NZ"), Some(1))),
        ..sample(1)
    };
    let t = triage(pool, &[nz], For::default()).await.unwrap();
    assert_eq!((t.queued, t.fresh), (vec![hash(1)], 0));
    let (cc, first): (String, bool) = sqlx::query_as(
        "SELECT src_cc, first_seen_at < last_seen_at FROM dht_seen WHERE infohash = $1",
    )
    .bind(hash(1))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((cc.as_str(), first), ("FR", true), "the first of both stay");
    assert!(deltas(pool).await.is_empty(), "no new hash");

    // Known torrents too, but never a blocked one.
    let all = For {
        fetch_known: true,
        ..Default::default()
    };
    let t = triage(pool, &[sample(2), sample(4)], all).await.unwrap();
    assert_eq!((t.blocked, t.known, t.queued), (1, 0, vec![hash(4)]));
    let t = triage(pool, &[], For::default()).await.unwrap();
    assert_eq!(t, Triaged::default());
}

/// D113: the hourly cap of a worker counts new hashes only.
#[tokio::test]
async fn new_hashes_are_capped() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let by = |n| For {
        worker: Some("w1"),
        new_limit: Some(n),
        ..Default::default()
    };
    let five: Vec<_> = (1..=5).map(sample).collect();
    let t = triage(pool, &five, by(3)).await.unwrap();
    assert_eq!((t.fresh, t.capped, t.queued.len()), (3, 2, 3));
    let t = triage(pool, &five, by(0)).await.unwrap();
    assert_eq!((t.fresh, t.capped, t.queued.len()), (0, 2, 0));
    minutes_pass(pool, 61).await;
    let t = triage(pool, &five, by(1)).await.unwrap();
    assert_eq!((t.fresh, t.capped, t.queued.len()), (1, 1, 4));
    let t = triage(pool, &five, by(u64::MAX)).await.unwrap();
    assert_eq!((t.fresh, t.capped), (1, 0));
}

/// D113: a due row of another worker is taken over an hour after it was due, whether it was queued or
/// had failed. Its holder, and a triage for nobody, get it at once.
#[tokio::test]
async fn a_row_changes_hands_only_when_its_worker_is_gone() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let h = [hash(1)];
    let holds = |w| async move { held(pool, w, &h).await.unwrap().len() };
    assert_eq!(queue(pool, Some("w1"), Via::Sample, &h).await, h);
    assert_eq!((holds("w1").await, holds("w2").await), (1, 0));
    minutes_pass(pool, 70).await;
    for via in [Via::Sample, Via::Announce] {
        assert!(queue(pool, Some("w2"), via, &h).await.is_empty());
    }
    assert_eq!(holds("w1").await, 1, "late, but still its own");
    assert_eq!(queue(pool, Some("w1"), Via::Sample, &h).await, h);
    minutes_pass(pool, 121).await;
    assert_eq!(queue(pool, Some("w2"), Via::Sample, &h).await, h);
    assert_eq!((holds("w1").await, holds("w2").await), (0, 1));

    // Failed, and its backoff not over: an announce brings it back, but only for its worker.
    sqlx::query("UPDATE dht_seen SET status = 2, attempts = 1")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(holds("w2").await, 0, "a failed hash is held by nobody");
    minutes_pass(pool, 15).await;
    assert!(queue(pool, Some("w1"), Via::Announce, &h).await.is_empty());
    assert!(queue(pool, Some("w2"), Via::Sample, &h).await.is_empty());
    assert_eq!(queue(pool, Some("w2"), Via::Announce, &h).await, h);
    let row = seen(pool, h[0]).await.unwrap();
    assert_eq!((row.status, row.attempts), (0, 1), "attempts are kept");
    minutes_pass(pool, 61).await;
    assert_eq!(queue(pool, None, Via::Sample, &h).await, h);
    assert_eq!(seen(pool, h[0]).await.unwrap().holder, None);
    assert_eq!((holds("w1").await, holds("w2").await), (0, 0));
}

/// D113: a worker's word blocks only what it holds, and never replaces the server's own verdict.
#[tokio::test]
async fn a_block_report_of_a_worker() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let crawl = db.pools().await.crawl;
    queue(pool, Some("w1"), Via::Sample, &[hash(1), hash(2)]).await;
    queue(pool, Some("w2"), Via::Sample, &[hash(3)]).await;
    block_hash(pool, 2, "nostr").await;
    let reports: Vec<(InfoHash, i16)> = [3, 2, 1, 9].map(|n| (hash(n), n as i16)).into();
    assert_eq!(worker_blocked(&crawl, "w1", &reports).await.unwrap(), 2);
    assert_eq!(worker_blocked(&crawl, "w1", &[]).await.unwrap(), 0);
    let rows: Vec<(InfoHash, i16, String)> = sqlx::query_as(
        "SELECT infohash, rule_version, origin FROM blocked_infohashes ORDER BY infohash",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [(hash(1), 1, "worker".into()), (hash(2), 1, "nostr".into())]
    );
    assert_eq!(seen(pool, hash(1)).await, None);
    assert!(seen(pool, hash(3)).await.is_some(), "held by w2");
    assert!(
        queue(pool, None, Via::Announce, &[hash(1)])
            .await
            .is_empty()
    );
}

/// Two workers hear of the same hash at the same moment: one of them gets it.
#[tokio::test]
async fn a_hash_triaged_twice_at_once_is_queued_once() {
    let Some(db) = test_db().await else { return };
    let mut first = db.pool().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO dht_seen (infohash, first_seen_at, last_seen_at, next_attempt_at, via, status, holder)
         VALUES ($1, now(), now(), now() + interval '1 hour', 0, 0, 'w1')",
    )
    .bind(hash(5))
    .execute(&mut *first)
    .await
    .unwrap();
    let pool = db.pool().clone();
    let second = tokio::spawn(async move {
        let hs = [hash(5), hash(6)];
        queue(&pool, Some("w2"), Via::Announce, &hs).await
    });
    db.until_someone_blocked().await;
    first.commit().await.unwrap();
    assert_eq!(second.await.unwrap(), [hash(6)]);
    let holder = seen(db.pool(), hash(5)).await.unwrap().holder;
    assert_eq!(holder.as_deref(), Some("w1"));
}

/// Rule 21a: the rows of a batch are taken in order of infohash, and rows that may not change are not
/// taken at all: a triage does not wait for the results of hashes that are being written.
#[tokio::test]
async fn triage_locks_in_order_and_only_what_it_changes() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    queue(&pool, None, Via::Sample, &[hash(1), hash(5), hash(9)]).await;
    let mut writer = db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM dht_seen WHERE infohash = $1 FOR UPDATE")
        .bind(hash(5))
        .execute(&mut *writer)
        .await
        .unwrap();
    // Not due: no wait (it would end in an error after 5 s).
    assert_eq!(
        queue(&pool, None, Via::Sample, &[hash(5), hash(2)]).await,
        [hash(2)]
    );
    writer.commit().await.unwrap();

    minutes_pass(&pool, 61).await;
    let mut writer = db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM dht_seen WHERE infohash = $1 FOR UPDATE")
        .bind(hash(5))
        .execute(&mut *writer)
        .await
        .unwrap();
    let task = tokio::spawn(async move {
        let hs = [hash(9), hash(5), hash(1)];
        queue(&pool, None, Via::Sample, &hs).await.len()
    });
    db.until_someone_blocked().await;
    let free: Vec<InfoHash> = sqlx::query_scalar(
        "SELECT infohash FROM dht_seen WHERE infohash = ANY($1) ORDER BY infohash
         FOR UPDATE SKIP LOCKED",
    )
    .bind(vec![hash(1), hash(9)])
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(free, [hash(9)], "holds 1, waits for 5");
    writer.commit().await.unwrap();
    assert_eq!(task.await.unwrap(), 3);
}

/// W5: counters are appended, so a batch waits neither for another one that has not committed yet, nor
/// for the totals.
#[tokio::test]
async fn ingest_batches_do_not_wait_for_each_other() {
    let Some(db) = test_db().await else { return };
    let mut other = db.pool().begin().await.unwrap();
    let d = dict(1, "First", &[("a", 1)]);
    magnetar_server::db::torrents::insert_dicts(&mut other, &[d], Default::default())
        .await
        .unwrap();
    sqlx::query("LOCK TABLE counters, stats_series IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *other)
        .await
        .unwrap();
    // 5 s for a lock, then an error.
    let crawl = db.pools().await.crawl;
    assert_eq!(
        queue(&crawl, None, Via::Sample, &[hash(2)]).await,
        [hash(2)]
    );
    dht_torrent(&crawl, 2, "Second", &[("a", 1)]).await;
    other.commit().await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// Job dht_seen.prune
// ---------------------------------------------------------------------------------------------

/// A row last queued `seen_h` hours ago and due `due_h` hours ago (negative: in the future).
async fn row(pool: &PgPool, n: u64, status: i16, attempts: i16, seen_h: i32, due_h: Option<i32>) {
    sqlx::query(
        "INSERT INTO dht_seen (infohash, first_seen_at, last_seen_at, next_attempt_at, via, status, attempts)
         VALUES ($1, now() - make_interval(hours => $2), now() - make_interval(hours => $2),
                 now() - make_interval(hours => $3), 0, $4, $5)",
    )
    .bind(hash(n))
    .bind(seen_h)
    .bind(due_h)
    .bind(status)
    .bind(attempts)
    .execute(pool)
    .await
    .unwrap();
}

async fn left(pool: &PgPool) -> Vec<InfoHash> {
    sqlx::query_scalar("SELECT infohash FROM dht_seen ORDER BY infohash")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// A whole pass.
async fn prune(pool: &PgPool, max_rows: u64) -> Prune {
    let mut walk = Prune::new(pool, max_rows).await.unwrap();
    let end = walk.plan().end.unwrap();
    let mut at = 0;
    while at < end {
        at = walk.step(pool, at).await.unwrap().unwrap();
    }
    walk
}

/// W8, BG-9: what is forgotten at rest, and what goes sooner when the table is over its budget, the
/// fourth failure included.
#[tokio::test]
async fn old_rows_are_forgotten() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let d = 24;
    row(pool, 1, 0, 0, 0, Some(-1)).await; // held now
    row(pool, 2, 0, 0, 8 * d, Some(8 * d)).await; // queued, its worker is gone
    row(pool, 3, 2, 1, 6 * d + 1, Some(6 * d)).await;
    row(pool, 4, 2, 2, 8 * d, Some(7 * d + 1)).await;
    row(pool, 5, 2, 4, 6 * d, None).await; // failed for good
    row(pool, 6, 2, 4, 8 * d, None).await;
    for (n, status) in [(10, 3), (11, 4), (12, 5), (13, 6), (14, 8)] {
        row(pool, n, status, 1, 89 * d, None).await;
        row(pool, n + 10, status, 1, 91 * d, None).await;
    }
    row(pool, 7, 2, 3, 3, Some(-21)).await; // waits for its last try

    let p = prune(pool, 1000).await;
    assert_eq!(
        (p.rows, p.removed, p.keep),
        (17, 8, Duration::from_secs(7 * DAY))
    );
    let verdicts = [10, 11, 12, 13, 14].map(hash);
    let mut want = [1, 3, 5, 7].map(hash).to_vec();
    want.extend(verdicts);
    assert_eq!(left(pool).await, want);

    // One row too many: the one that waits longest goes, counted from when it was due, or for a
    // fourth failure from when it was last queued.
    row(pool, 8, 2, 1, 5 * d, Some(2)).await;
    row(pool, 9, 2, 4, 6 * d + 2, None).await;
    let p = prune(pool, 10).await;
    assert_eq!((p.rows, p.removed), (11, 1));
    assert!(p.keep < Duration::from_secs(7 * DAY) && p.keep > Duration::from_secs(5 * DAY));
    assert_eq!(seen(pool, hash(9)).await, None);
    assert_eq!(left(pool).await.len(), 10);

    // Never less than an hour after it was due, and never a verdict.
    row(pool, 30, 2, 1, 2, Some(0)).await;
    let p = prune(pool, 0).await;
    assert_eq!(p.keep, Duration::from_secs(HOUR));
    let mut want = [1, 7, 10, 11, 12, 13, 14, 30].map(hash).to_vec();
    want.sort_unstable();
    assert_eq!(left(pool).await, want);
}

/// A hash that failed for good is a new one after it was forgotten.
#[tokio::test]
async fn a_forgotten_hash_is_new_again() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    row(pool, 1, 2, 4, 3, None).await;
    assert!(queue(pool, None, Via::Sample, &[hash(1)]).await.is_empty());
    prune(pool, 0).await;
    assert_eq!(queue(pool, None, Via::Sample, &[hash(1)]).await, [hash(1)]);
    assert_eq!(seen(pool, hash(1)).await.unwrap().attempts, 0);
}

/// 100,000 rows of growing age: several steps, an estimate from a sample, and a stop in the middle.
#[tokio::test]
async fn a_table_over_its_budget_is_brought_back_to_it() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.crawl;
    sqlx::query(
        "INSERT INTO dht_seen (infohash, first_seen_at, last_seen_at, next_attempt_at, via, status, attempts)
         SELECT substring(sha256(i::text::bytea) for 20), t, t, t, 0, 2, 1
         FROM generate_series(1, 100000) i,
              LATERAL (SELECT now() - interval '2 hours' - i * interval '6 seconds' AS t) x
         ORDER BY i DESC",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut walk = Prune::new(&pool, 60_000).await.unwrap();
    let blocks = walk.plan().end.unwrap();
    assert!(blocks > 1000, "{blocks}: the sample is not the whole table");
    let near = |n: u64, want: u64| n.abs_diff(want) < want / 10;
    assert!(near(walk.rows, 100_000), "{walk:?}");
    assert_eq!(walk.step(&pool, 0).await.unwrap(), Some(500));
    let first = walk.removed;
    assert!(first > 0 && first < 40_000, "{first}");

    let (stop, stopped) = watch::channel(false);
    let jobs = Jobs::new(pool.clone(), stopped.clone());
    assert_eq!(jobs.run(&mut walk).await.unwrap(), Ended::Finished);
    let rows = left(&pool).await.len() as u64;
    assert!(near(rows, 60_000), "{rows} rows");
    assert_eq!(walk.removed, 100_000 - rows);
    let newest: bool = sqlx::query_scalar(
        "SELECT max(now() - next_attempt_at) < make_interval(secs => $1) FROM dht_seen",
    )
    .bind(walk.keep.as_secs_f64() + 60.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(newest, "the rows that were due longest are gone");
    let job = jobs::state(&pool, "dht_seen.prune").await.unwrap().unwrap();
    assert!(job.finished_at.is_some() && job.stop_at_id == Some(blocks));

    // The next pass comes later, also after a restart.
    let mut next = Prune::new(&pool, 60_000).await.unwrap();
    assert_eq!(jobs.run(&mut next).await.unwrap(), Ended::NothingToDo);
    stop.send(true).unwrap();
    prune_loop(jobs, pool.clone(), 0, stopped).await;
    assert_eq!(left(&pool).await.len() as u64, rows);
    sqlx::query("UPDATE jobs SET finished_at = now() - interval '7 hours'")
        .execute(&pool)
        .await
        .unwrap();
    let jobs = Jobs::new(pool.clone(), watch::channel(false).1);
    assert_eq!(jobs.run(&mut next).await.unwrap(), Ended::Finished);
}

/// Above the budget a pass follows every hour, else every 6 hours.
#[tokio::test]
async fn passes_are_closer_when_the_table_is_full() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let empty = Prune::new(pool, 10).await.unwrap();
    assert_eq!((empty.rows, empty.plan().end), (0, Some(0)));
    row(pool, 1, 2, 1, 5, Some(4)).await;
    let every = |p: &Prune| p.plan().again_after.unwrap().as_secs() / HOUR;
    assert_eq!(every(&Prune::new(pool, 1).await.unwrap()), 6);
    assert_eq!(every(&Prune::new(pool, 0).await.unwrap()), 1);
}

/// The job waits for nobody: a row that a batch of results holds stays until the next pass.
#[tokio::test]
async fn pruning_skips_rows_in_use() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    row(pool, 1, 2, 1, 300, Some(299)).await;
    row(pool, 2, 2, 1, 300, Some(299)).await;
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM dht_seen WHERE infohash = $1 FOR UPDATE")
        .bind(hash(1))
        .execute(&mut *writer)
        .await
        .unwrap();
    let crawl = db.pools().await.crawl;
    assert_eq!(prune(&crawl, 1000).await.removed, 1);
    writer.commit().await.unwrap();
    assert_eq!(left(pool).await, [hash(1)]);
    assert_eq!(prune(&crawl, 1000).await.removed, 1);
}

/// Bytes, not text: what `held` returns can be looked up by hash.
#[tokio::test]
async fn held_answers_in_hashes() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mine: Vec<InfoHash> = (1..=3).map(hash).collect();
    queue(pool, Some("w1"), Via::Sample, &mine).await;
    let asked: Vec<InfoHash> = (2..=9).map(hash).collect();
    assert_eq!(
        held(pool, "w1", &asked).await.unwrap(),
        HashSet::from([hash(2), hash(3)])
    );
    assert!(held(pool, "w1", &[]).await.unwrap().is_empty());
}
