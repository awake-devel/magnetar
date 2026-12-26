//! `magnetar_server::db::persist` (`common::test_db`).

use crate::common::fixtures::*;
use crate::common::*;

use magnetar_core::dht::Via;
use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::metainfo::Fetched;
use magnetar_server::db::errors::error_class;
use magnetar_server::db::jobs::Walk;
use magnetar_server::db::persist::{
    BATCH_MAX, End, FetchResult, NOT_TRIED, Persisted, STORE_ERROR, persist,
};
use magnetar_server::db::pools::Pools;
use magnetar_server::db::torrents::{Supply, block, insert_dicts};
use magnetar_server::db::triage::{For, Prune, Sighting, triage, worker_blocked};
use magnetar_server::dht::screen::{Screen, Verdict};
use magnetar_server::geo::GeoCode;
use sqlx::{AssertSqlSafe, PgPool};

const MKV: &[(&str, u64)] = &[("film.mkv", 1_500_000_000)];
const FROM_W1: Supply<'static> = Supply {
    worker: Some("w1"),
    fetch_known: false,
    backfill: false,
};

/// Blocks any name with the harmless marker `BLOCKME`.
#[derive(Debug)]
struct MarkerScreen;

impl Screen for MarkerScreen {
    fn verdict(&self, names: &[String], _adult: bool) -> Verdict {
        if names.iter().any(|n| n.contains("BLOCKME")) {
            Verdict::Block(magnetar_core::blocklist::Tier::Hard)
        } else {
            Verdict::Allow
        }
    }
    fn rule_version(&self) -> i16 {
        7
    }
}

fn result(n: u64, end: End) -> FetchResult {
    FetchResult {
        sighted: hash(n),
        via: Via::Sample,
        peers_seen: 3,
        end,
    }
}

fn ok(n: u64, name: &str) -> FetchResult {
    result(n, End::Dict(Box::new(fetched(n, name, MKV))))
}

/// A hybrid with the v1 hash `n`, seen under its v2 hash `v2`.
fn hybrid(v2: u64, n: u64, name: &str) -> FetchResult {
    let f = Fetched {
        sighted: hash(v2).0,
        v2: Some([v2 as u8; 32]),
        ..fetched(n, name, MKV)
    };
    result(v2, End::Dict(Box::new(f)))
}

async fn put(pool: &PgPool, results: &[FetchResult], from: Supply<'_>) -> Persisted {
    persist(pool, results, Some(&MarkerScreen), from)
        .await
        .unwrap()
}

async fn queue_for_w1(pool: &PgPool, ns: impl IntoIterator<Item = u64>) {
    let hs: Vec<InfoHash> = ns.into_iter().map(hash).collect();
    assert_eq!(
        queue(pool, Some("w1"), Via::Sample, &hs).await.len(),
        hs.len()
    );
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {sql}")))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every kind of result in one batch.
#[tokio::test]
async fn a_batch_of_every_kind() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let geo = |n| match n {
        1 => Some(GeoCode::from_parts(Some("FR"), Some(3215))),
        2 => Some(GeoCode::UNKNOWN),
        _ => None,
    };
    let batch: Vec<Sighting> = (1..=12)
        .map(|n| Sighting {
            hash: hash(n),
            via: Via::Sample,
            geo: geo(n),
        })
        .collect();
    let w1 = For {
        worker: Some("w1"),
        ..Default::default()
    };
    triage(pool, &batch, w1).await.unwrap();
    minutes_pass(pool, 30).await;
    dht_torrent(pool, 4, "Stored meanwhile", MKV).await;
    deltas(pool).await;

    let mut announced = ok(2, "Two.720p");
    announced.via = Via::Announce;
    let o = put(
        pool,
        &[
            result(12, End::NotTried),
            result(11, End::Failed("timeout")),
            result(10, End::Oversize),
            result(9, End::Invalid("duplicate_keys")),
            result(8, End::V2Only),
            result(7, End::Private),
            ok(6, "BLOCKME"),
            ok(4, "Four"),
            ok(3, "Three"),
            announced,
            ok(1, "One.1080p"),
            result(99, End::Failed("timeout")), // never triaged
        ],
        FROM_W1,
    )
    .await;
    let mut geo = o.stored_geo.clone();
    geo.sort_unstable();
    assert_eq!(
        geo,
        [
            GeoCode::UNKNOWN,
            GeoCode::from_parts(Some("FR"), Some(3215))
        ],
        "3 was not resolved, 4 not stored now"
    );
    assert_eq!(
        Persisted {
            stored_geo: Vec::new(),
            ..o
        },
        Persisted {
            stored: 3,
            not_new: 1,
            blocked: 1,
            private: 1,
            v2_only: 1,
            invalid: 1,
            oversize: 1,
            failed: 1,
            not_tried: 1,
            late: [hash(99)].into(),
            ..Default::default()
        }
    );
    let rows: Vec<(InfoHash, String, String, String, i32, bool)> = sqlx::query_as(
        "SELECT infohash, title, discovered_via, supplied_by, peers_seen,
                first_seen_at < now() - interval '29 minutes'
         FROM torrents WHERE supplied_by IS NOT NULL ORDER BY infohash",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let row = |n, t: &str, via: &str| (hash(n), t.into(), via.into(), "w1".into(), 3, true);
    assert_eq!(
        rows,
        [
            row(1, "One.1080p", "sample"),
            row(2, "Two.720p", "announce"),
            row(3, "Three", "sample")
        ]
    );
    let blocked: Vec<(InfoHash, i16, String)> =
        sqlx::query_as("SELECT infohash, rule_version, origin FROM blocked_infohashes")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(blocked, [(hash(6), 7, "dht".into())]);
    for n in [1, 2, 3, 4, 5, 6, 99] {
        assert_eq!(seen(pool, hash(n)).await.is_some(), n == 5, "{n}");
    }
    for (n, status, due, err) in [
        (7, 4, None, "private"),
        (8, 5, None, "v2_only"),
        (9, 3, None, "duplicate_keys"),
        (10, 6, None, "oversize"),
        (11, 2, Some(60), "timeout"),
    ] {
        let s = seen(pool, hash(n)).await.unwrap();
        assert_eq!(
            (s.status, s.attempts, s.due_min, s.last_error.as_deref()),
            (status, 1, due, Some(err)),
            "{n}"
        );
    }
    assert_eq!(
        deltas(pool).await,
        counted(&[
            ("torrents", 3),
            ("torrents_added", 3),
            ("dht_torrents_added", 3),
            ("dht_stored_sample", 2),
            ("dht_stored_announce", 1),
        ])
    );
    assert_eq!(put(pool, &[], FROM_W1).await, Persisted::default());
}

/// D53: the names of padding files are screened too, a blocked name is written nowhere, and without a
/// screen nothing named is.
#[tokio::test]
async fn the_screen_decides_first_and_fails_closed() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut bad = fetched(1, "Harmless.Name", MKV);
    bad.info.all_names.push(".pad/BLOCKME".into());
    let batch = [result(1, End::Dict(Box::new(bad))), ok(2, "Fine.Name")];
    queue_for_w1(pool, [1, 2]).await;
    let o = persist(pool, &batch, None, FROM_W1).await.unwrap();
    let unscreened = Persisted {
        unscreened: 2,
        ..Default::default()
    };
    assert_eq!(o, unscreened);
    assert_eq!(count(pool, "torrents").await, 0);
    let s = seen(pool, hash(2)).await.unwrap();
    assert_eq!((s.status, s.attempts, s.due_min), (0, 0, Some(360)));
    assert_eq!(s.last_error.as_deref(), Some("unscreened"));
    assert_eq!(s.holder.as_deref(), Some("w1"), "it may send them again");

    let o = put(pool, &batch, FROM_W1).await;
    assert_eq!((o.blocked, o.stored, o.not_new), (1, 1, 0));
    assert_eq!(count(pool, "torrents").await, 1);
    for table in [
        "torrents",
        "torrent_files",
        "dht_seen",
        "blocked_infohashes",
    ] {
        let n = count(pool, &format!("{table} x WHERE x::text LIKE '%Harmless%'")).await;
        assert_eq!(n, 0, "{table}");
    }
    let q = queue(pool, Some("w1"), Via::Announce, &[hash(1)]).await;
    assert!(q.is_empty(), "blocked");
}

/// A blocked infohash is never stored, whichever way the block came: before, in the same batch, or after
/// the torrent.
#[tokio::test]
async fn a_blocked_hash_is_not_stored() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    queue_for_w1(pool, [1, 2, 20, 30, 31]).await;
    assert_eq!(
        worker_blocked(pool, "w1", &[(hash(1), 1)]).await.unwrap(),
        1
    );
    let mut tx = pool.begin().await.unwrap();
    block(&mut tx, &[hash(2)], 1, "nostr").await.unwrap();
    tx.commit().await.unwrap();
    let o = put(
        pool,
        &[
            ok(2, "Blocked after its triage"),
            hybrid(20, 1, "Its v1 hash was blocked by a worker"),
            // Both hashes of a hybrid go on the list, and the clean dict with that v1 hash stays out.
            ok(3, "Clean"),
            hybrid(30, 3, "BLOCKME"),
        ],
        FROM_W1,
    )
    .await;
    assert_eq!((o.stored, o.not_new, o.blocked, o.alias), (0, 3, 1, 1));
    assert_eq!(count(pool, "torrents").await, 0);
    let list: Vec<InfoHash> =
        sqlx::query_scalar("SELECT infohash FROM blocked_infohashes ORDER BY infohash")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(list, [1, 2, 3, 30].map(hash));
    assert_eq!(count(pool, "dht_seen").await, 2, "the alias 20, and 31");

    dht_torrent(pool, 31, "Stored by another batch", MKV).await;
    assert_eq!(put(pool, &[ok(31, "BLOCKME")], FROM_W1).await.blocked, 1);
    assert_eq!(count(pool, "torrents").await, 0);
}

/// Rule 28: a transaction that blocks a hash waits for the disk, although the pool does not.
#[tokio::test]
async fn blocks_are_committed_durably() {
    let Some(db) = test_db().await else { return };
    let crawl = Pools::connect(&db.scoped_url(), 4).await.unwrap().crawl;
    sqlx::raw_sql(
        "CREATE TABLE modes (origin text, mode text);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO modes VALUES (NEW.origin, current_setting('synchronous_commit'));
           RETURN NEW;
         END $$;
         CREATE TRIGGER note BEFORE INSERT ON blocked_infohashes
           FOR EACH ROW EXECUTE FUNCTION note();",
    )
    .execute(&crawl)
    .await
    .unwrap();
    queue_for_w1(&crawl, [1, 2]).await;
    worker_blocked(&crawl, "w1", &[(hash(1), 1)]).await.unwrap();
    put(&crawl, &[ok(2, "BLOCKME")], FROM_W1).await;
    let modes: Vec<(String, String)> =
        sqlx::query_as("SELECT origin, mode FROM modes ORDER BY origin")
            .fetch_all(&crawl)
            .await
            .unwrap();
    assert_eq!(
        modes,
        [("dht".into(), "on".into()), ("worker".into(), "on".into())]
    );
}

/// A hybrid seen under its v2 hash is stored under its v1 hash, and not fetched again when the v2 hash
/// is sampled again.
#[tokio::test]
async fn a_hybrid_is_fetched_once() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    listing(pool, torrent(1, 1, NOW, 2, "Listed")).await;
    queue_for_w1(pool, [51, 52, 53, 3]).await;
    let o = put(
        pool,
        &[
            hybrid(51, 1, "New"),
            hybrid(52, 2, "Known from a listing"),
            // Seen under both hashes: two dicts with the same v1 hash, the first is stored.
            hybrid(53, 3, "Both.1"),
            ok(3, "Both.2"),
        ],
        FROM_W1,
    )
    .await;
    assert_eq!((o.stored, o.not_new, o.alias), (2, 2, 3));
    let rows: Vec<(InfoHash, Option<Key32>, String)> = sqlx::query_as(
        "SELECT infohash, infohash_v2, title FROM torrents WHERE fetched_at IS NOT NULL ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (hash(1), Some(Key32([51; 32])), "New".into()),
            (hash(3), Some(Key32([53; 32])), "Both.1".into())
        ]
    );
    minutes_pass(pool, 30 * 24 * 60).await;
    let all = [1, 2, 3, 51, 52, 53].map(hash);
    for via in [Via::Sample, Via::Announce] {
        assert!(queue(pool, Some("w1"), via, &all).await.is_empty());
    }
    let s = seen(pool, hash(51)).await.unwrap();
    assert_eq!((s.status, s.due_min, s.last_error), (8, None, None));
    assert_eq!(seen(pool, hash(3)).await, None);
}

/// A hybrid whose v1 hash a listing names is left out (only its v2 hash was asked for); the same torrent
/// seen under the v1 hash is what the listing misses. In one batch, the order must not decide.
#[tokio::test]
async fn a_hybrid_of_a_listed_torrent_does_not_hide_its_dict() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    listing(pool, torrent(3, 3, NOW, 3, "Listed")).await;
    queue_for_w1(pool, [53]).await;
    let o = put(pool, &[hybrid(53, 3, "By v2"), ok(3, "By v1")], FROM_W1).await;
    assert_eq!((o.stored, o.not_new, o.alias), (1, 1, 1));
    let title: Option<String> = sqlx::query_scalar("SELECT title FROM torrents")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(title.as_deref(), Some("By v1"));
}

/// D53: a dict and a block of the same infohash at the same time. Whoever comes second waits for the
/// other, and the dict is gone, in both orders.
#[tokio::test]
async fn a_dict_does_not_survive_a_block_at_the_same_moment() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let supply = Supply::default();

    let mut storing = pool.begin().await.unwrap();
    let d = [dict(1, "First the dict", MKV)];
    let stored = insert_dicts(&mut storing, &d, supply).await.unwrap();
    assert_eq!(stored.len(), 1);
    let task = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut tx = pool.begin().await.unwrap();
            block(&mut tx, &[hash(1)], 1, "nostr").await.unwrap();
            tx.commit().await.unwrap();
        })
    };
    db.until_someone_blocked().await;
    storing.commit().await.unwrap();
    task.await.unwrap();
    assert_eq!(count(&pool, "torrents").await, 0);

    let mut blocking = pool.begin().await.unwrap();
    block(&mut blocking, &[hash(2)], 1, "nostr").await.unwrap();
    let task = {
        let pool = pool.clone();
        tokio::spawn(async move { put(&pool, &[ok(2, "First the block")], FROM_W1).await })
    };
    db.until_someone_blocked().await;
    blocking.commit().await.unwrap();
    let o = task.await.unwrap();
    assert_eq!((o.stored, o.not_new), (0, 1));
    assert_eq!(count(&pool, "torrents").await, 0);
    assert_eq!(count(&pool, "blocked_infohashes").await, 2);
}

/// D118: a dict fetched again for the probe backfill is no discovery: one counter, no place on the crawl
/// map. It is stored although the torrent is known.
#[tokio::test]
async fn backfill_dicts_are_counted_apart() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    listing(pool, torrent(1, 1, NOW, 1, "Listed")).await;
    listing(pool, torrent(2, 2, NOW, 2, "Listed too")).await;
    let seen_in_fr = Sighting {
        hash: hash(3),
        via: Via::Sample,
        geo: Some(GeoCode::from_parts(Some("FR"), Some(1))),
    };
    triage(pool, &[seen_in_fr], For::default()).await.unwrap();
    deltas(pool).await;
    let from = Supply {
        backfill: true,
        ..FROM_W1
    };
    let batch = [ok(1, "One"), hybrid(52, 2, "Two"), ok(3, "Three")];
    let o = put(pool, &batch, from).await;
    assert_eq!((o.stored, o.not_new, o.alias), (3, 0, 1));
    assert!(o.stored_geo.is_empty());
    assert_eq!(
        deltas(pool).await,
        counted(&[
            ("probe_backfill_dht_rows", 3),
            ("torrents", 1),
            ("torrents_added", 1)
        ])
    );
    assert_eq!(seen(pool, hash(3)).await, None, "known now");
    let o = put(pool, &batch, from).await;
    assert_eq!((o.stored, o.not_new), (0, 3), "never written twice");
}

/// 1, 6 and 24 hours after a failure, then never; but an announce, which is a live peer, brings the hash
/// back.
#[tokio::test]
async fn failures_back_off() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let h = [hash(1)];
    let mut due = Vec::new();
    for attempt in 1..=4 {
        assert_eq!(queue(pool, Some("w1"), Via::Sample, &h).await, h);
        let o = put(pool, &[result(1, End::Failed("no_peers"))], FROM_W1).await;
        assert_eq!(o.failed, 1);
        let s = seen(pool, h[0]).await.unwrap();
        assert_eq!((s.status, s.attempts), (2, attempt));
        due.push(s.due_min);
        if let Some(m) = s.due_min {
            minutes_pass(pool, m - 1).await;
            assert!(queue(pool, Some("w1"), Via::Sample, &h).await.is_empty());
            minutes_pass(pool, 2).await;
        }
    }
    assert_eq!(due, [Some(60), Some(360), Some(1440), None]);
    assert!(queue(pool, Some("w1"), Via::Announce, &h).await.is_empty());
    minutes_pass(pool, 11).await;
    assert!(queue(pool, Some("w1"), Via::Sample, &h).await.is_empty());
    assert_eq!(queue(pool, Some("w1"), Via::Announce, &h).await, h);
}

/// A fetch that sent no packet costs no attempt: the hash is due in an hour, for any worker, and an
/// announce heard by another worker brings it back after 10 minutes.
#[tokio::test]
async fn a_hash_not_tried_keeps_its_attempts() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let h = [hash(1)];
    let not_tried = [result(1, End::failed(NOT_TRIED))];
    queue_for_w1(pool, [1]).await;
    put(pool, &[result(1, End::Failed("connect"))], FROM_W1).await;
    for _ in 0..6 {
        minutes_pass(pool, 61).await;
        assert_eq!(queue(pool, Some("w1"), Via::Sample, &h).await, h);
        let o = put(pool, &not_tried, FROM_W1).await;
        assert_eq!((o.not_tried, o.failed), (1, 0));
        assert_eq!(
            seen(pool, h[0]).await.unwrap(),
            Seen {
                status: 2,
                via: 0,
                attempts: 1,
                due_min: Some(60),
                last_error: Some("not_tried".into()),
                holder: None,
            }
        );
    }
    minutes_pass(pool, 9).await;
    assert!(queue(pool, Some("w2"), Via::Announce, &h).await.is_empty());
    minutes_pass(pool, 2).await;
    assert!(queue(pool, Some("w2"), Via::Sample, &h).await.is_empty());
    assert_eq!(queue(pool, Some("w2"), Via::Announce, &h).await, h);
    let w2 = Supply {
        worker: Some("w2"),
        ..FROM_W1
    };
    put(pool, &[result(1, End::Failed("connect"))], w2).await;
    let s = seen(pool, h[0]).await.unwrap();
    assert_eq!(
        (s.attempts, s.due_min),
        (2, Some(360)),
        "the second failure"
    );
}

/// Between the check of the upload and its writing the hash went to another worker: a report changes
/// nothing, a verified dict is stored all the same.
#[tokio::test]
async fn a_report_for_a_hash_of_another_worker_changes_nothing() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let hs: Vec<InfoHash> = (1..=5).map(hash).collect();
    queue(pool, Some("w1"), Via::Sample, &hs).await;
    minutes_pass(pool, 121).await;
    assert_eq!(queue(pool, Some("w2"), Via::Sample, &hs).await, hs);
    let before = seen(pool, hash(1)).await;
    let reports = [
        result(1, End::Failed("timeout")),
        result(2, End::NotTried),
        result(3, End::Private),
        ok(4, "Dict"),
    ];
    let o = put(pool, &reports, FROM_W1).await;
    let want = Persisted {
        late: [1, 2, 3].map(hash).into(),
        stored: 1,
        ..Default::default()
    };
    assert_eq!(o, want);
    let o = persist(pool, &[ok(5, "Unscreened")], None, FROM_W1)
        .await
        .unwrap();
    assert_eq!((o.late, o.unscreened), ([hash(5)].into(), 0));
    for n in [1, 2, 3, 5] {
        assert_eq!(seen(pool, hash(n)).await, before, "{n}");
    }
    assert_eq!(seen(pool, hash(4)).await, None);
}

/// Dicts can be late as well as reports, so `late` names the hashes: `ack.applied` of an upload counts
/// its reports that are not in it. Taking the size of `late` off the number of reports would go below 0.
#[tokio::test]
async fn late_dicts_are_not_late_reports() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let applied = |reports: &[u64], o: &Persisted| {
        let written = |n: &&u64| !o.late.contains(&hash(**n));
        reports.iter().filter(written).count()
    };
    // The same dicts twice while there is no screen: they stay with the worker, so neither is late.
    queue_for_w1(pool, 1..=5).await;
    let dicts = [ok(1, "One"), ok(2, "Two")];
    for _ in 0..2 {
        let o = persist(pool, &dicts, None, FROM_W1).await.unwrap();
        assert_eq!((o.unscreened, o.late.len()), (2, 0));
    }
    // Then another worker takes all but 5 over.
    minutes_pass(pool, 6 * 60 + 121).await;
    let taken = [1, 2, 3, 4].map(hash);
    assert_eq!(queue(pool, Some("w2"), Via::Sample, &taken).await, taken);
    let o = persist(pool, &dicts, None, FROM_W1).await.unwrap();
    assert_eq!((o.unscreened, &o.late), (0, &[1, 2].map(hash).into()));
    assert_eq!(applied(&[], &o), 0);

    refuse(pool, "23514").await;
    let batch = [
        ok(1, "Poison"),
        // A verified dict that cannot be stored: a status, but not one the worker reported.
        result(2, End::Invalid("duplicate_keys")),
        result(3, End::Failed("timeout")),
        result(5, End::Failed("timeout")),
    ];
    let o = put(pool, &batch, FROM_W1).await;
    let want = Persisted {
        failed: 1,
        row_errors: 1,
        late: [1, 2, 3].map(hash).into(),
        ..Default::default()
    };
    assert_eq!(o, want);
    assert_eq!(applied(&[3, 5], &o), 1);
    for n in 1..=4 {
        let s = seen(pool, hash(n)).await.unwrap();
        assert_eq!((s.status, s.holder.as_deref()), (0, Some("w2")), "{n}");
    }
}

/// W2: the worker gave up waiting and sends the same results again while the first upload is still being
/// written. Only one of the two counts.
#[tokio::test]
async fn the_same_upload_twice_at_once() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    queue_for_w1(&pool, [1, 2]).await;
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM dht_seen FOR UPDATE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let upload = || {
        let pool = pool.clone();
        tokio::spawn(async move {
            let batch = [ok(1, "One"), result(2, End::Failed("timeout"))];
            put(&pool, &batch, FROM_W1).await
        })
    };
    let (a, b) = (upload(), upload());
    // Both are past their begin and wait for the rows.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while count(
        &pool,
        "pg_stat_activity WHERE cardinality(pg_blocking_pids(pid)) > 0
         AND application_name = (SELECT application_name FROM pg_stat_activity
                                 WHERE pid = pg_backend_pid())",
    )
    .await
        < 2
    {
        assert!(std::time::Instant::now() < deadline, "nobody waited");
    }
    lock.commit().await.unwrap();
    let (a, b) = (a.await.unwrap(), b.await.unwrap());
    let sum = |f: fn(&Persisted) -> u64| f(&a) + f(&b);
    assert_eq!((sum(|o| o.stored), sum(|o| o.not_new)), (1, 1));
    assert_eq!((sum(|o| o.failed), sum(|o| o.late.len() as u64)), (1, 1));
    let s = seen(&pool, hash(2)).await.unwrap();
    assert_eq!((s.attempts, s.due_min), (1, Some(60)));
}

/// Rule 21a: whatever kinds of results a batch has, it takes its rows of `dht_seen` in order of infohash.
/// While it waits for the failed hash 5 it does not hold 9, whose dict is written first.
#[tokio::test]
async fn a_batch_locks_in_order_of_infohash() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    queue_for_w1(&pool, [1, 5, 9]).await;
    let mut five = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM dht_seen WHERE infohash = $1 FOR UPDATE")
        .bind(hash(5))
        .execute(&mut *five)
        .await
        .unwrap();
    let task = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let batch = [
                ok(9, "Nine"),
                result(5, End::Failed("timeout")),
                result(1, End::NotTried),
            ];
            put(&pool, &batch, FROM_W1).await
        })
    };
    db.until_someone_blocked().await;
    let free: Vec<InfoHash> = sqlx::query_scalar(
        "SELECT infohash FROM dht_seen WHERE infohash = ANY($1) FOR UPDATE SKIP LOCKED",
    )
    .bind(vec![hash(1), hash(9)])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(free, [hash(9)], "holds 1, waits for 5");
    five.commit().await.unwrap();
    let o = task.await.unwrap();
    assert_eq!((o.stored, o.failed, o.not_tried), (1, 1, 1));
}

/// W4, W5: the number of statements, and of rows for the counters, does not grow with the batch.
#[tokio::test]
async fn a_batch_is_a_few_statements() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    sqlx::raw_sql(
        "CREATE TABLE statements (what text);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO statements VALUES (TG_TABLE_NAME || ' ' || TG_OP); RETURN NULL; END $$;
         CREATE TRIGGER note AFTER UPDATE OR DELETE ON dht_seen
           FOR EACH STATEMENT EXECUTE FUNCTION note();
         CREATE TRIGGER note AFTER INSERT ON torrent_files
           FOR EACH STATEMENT EXECUTE FUNCTION note();
         CREATE TRIGGER note AFTER INSERT ON counter_deltas
           FOR EACH STATEMENT EXECUTE FUNCTION note();",
    )
    .execute(pool)
    .await
    .unwrap();
    let batch = |from: u64, n: u64| -> Vec<FetchResult> {
        (from..from + n)
            .map(|i| match i % 5 {
                0 => ok(i, "Dict"),
                1 => hybrid(i, 1_000_000 + i, "Hybrid"),
                2 => result(i, End::NotTried),
                3 => result(i, End::Private),
                _ => result(i, End::Failed("no_peers")),
            })
            .collect()
    };
    let mut seen = Vec::new();
    for (from, n) in [(100, 5), (1000, BATCH_MAX as u64)] {
        queue_for_w1(pool, from..from + n).await;
        sqlx::query("DELETE FROM statements")
            .execute(pool)
            .await
            .unwrap();
        deltas(pool).await;
        let o = put(pool, &batch(from, n), FROM_W1).await;
        assert_eq!((o.stored, o.failed, o.late.len()), (n * 2 / 5, n / 5, 0));
        assert_eq!(count(pool, "counter_deltas").await, 4);
        let s: Vec<String> = sqlx::query_scalar("SELECT what FROM statements ORDER BY what")
            .fetch_all(pool)
            .await
            .unwrap();
        seen.push(s);
    }
    assert_eq!(seen[0], seen[1]);
    let on_seen = seen[0].iter().filter(|s| s.starts_with("dht_seen")).count();
    assert_eq!(on_seen, 4, "stored, alias, not tried, failed or final");
}

/// W1: no table that ingest writes has an index over text. Their pending lists were flushed inside an
/// upload, for up to 70 s.
#[tokio::test]
async fn ingest_feeds_no_text_index() {
    let Some(db) = test_db().await else { return };
    let gin: Vec<String> = sqlx::query_scalar(
        "SELECT i.relname::text FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid
         JOIN pg_am a ON a.oid = i.relam
         WHERE a.amname <> 'btree' AND x.indrelid = ANY (ARRAY['torrents', 'torrent_files',
             'liveness', 'dht_seen', 'enrich_retry', 'search_changes', 'counter_deltas',
             'blocked_infohashes']::regclass[])",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert!(gin.is_empty(), "{gin:?}");
}

/// Make the database refuse torrents by their title.
async fn refuse(pool: &PgPool, sqlstate: &str) {
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.title LIKE '%Poison%' THEN
             RAISE EXCEPTION 'refused' USING ERRCODE = '{sqlstate}';
           END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER refuse BEFORE INSERT ON torrents
           FOR EACH ROW EXECUTE FUNCTION refuse();"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// D110: a dict the database refuses is closed alone. The rest of the batch is written, once.
#[tokio::test]
async fn a_refused_dict_does_not_fail_the_batch() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    refuse(pool, "23514").await;
    queue_for_w1(pool, 1..=8).await;
    minutes_pass(pool, 30).await;
    deltas(pool).await;
    let o = put(
        pool,
        &[
            ok(1, "Fine"),
            ok(2, "Poison"),
            ok(3, "Fine.Too"),
            hybrid(4, 104, "Poison.Hybrid"),
            ok(5, "BLOCKME"),
            result(6, End::Failed("timeout")),
            result(7, End::Private),
            hybrid(8, 108, "Fine.Hybrid"),
        ],
        FROM_W1,
    )
    .await;
    let want = Persisted {
        stored: 3,
        alias: 1,
        blocked: 1,
        private: 1,
        failed: 1,
        invalid: 2,
        row_errors: 2,
        ..Default::default()
    };
    assert_eq!(o, want);
    let early = count(
        pool,
        "torrents WHERE first_seen_at < now() - interval '29 minutes'",
    );
    assert_eq!((count(pool, "torrents").await, early.await), (3, 3));
    for n in [2, 4] {
        let s = seen(pool, hash(n)).await.unwrap();
        assert_eq!((s.status, s.attempts, s.due_min), (3, 1, None), "{n}");
        assert_eq!(s.last_error.as_deref(), Some(STORE_ERROR));
    }
    assert_eq!(seen(pool, hash(6)).await.unwrap().attempts, 1);
    assert_eq!(seen(pool, hash(8)).await.unwrap().status, 8);
    let d = deltas(pool).await;
    assert_eq!((d["torrents"], d["dht_torrents_added"]), (3, 3));
}

/// D110: an error that a retry can clear fails the batch. Nothing is written or closed, and the hashes
/// stay with their worker.
#[tokio::test]
async fn a_passing_error_fails_the_batch() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    refuse(pool, "53200").await;
    queue_for_w1(pool, 1..=3).await;
    let before = [seen(pool, hash(1)).await, seen(pool, hash(3)).await];
    let batch = [ok(1, "Fine"), ok(2, "Poison"), result(3, End::Private)];
    let e = persist(pool, &batch, Some(&MarkerScreen), FROM_W1)
        .await
        .unwrap_err();
    assert_eq!(error_class(&e), "database error 53200");
    assert_eq!(
        [seen(pool, hash(1)).await, seen(pool, hash(3)).await],
        before
    );
    assert!(before[0].is_some());
    assert_eq!(count(pool, "torrents").await, 0);
}

/// Rule 21a, `race.sh` with the real functions: triage, results, block reports and the prune job over
/// the same few hundred hashes, on the pool of `serve`. No call may fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_batches_do_not_fail() {
    let Some(db) = test_db().await else { return };
    let crawl = Pools::connect(&db.scoped_url(), 16).await.unwrap().crawl;
    sqlx::query(
        "INSERT INTO dht_seen (infohash, first_seen_at, last_seen_at, next_attempt_at, via, status, attempts)
         SELECT decode(lpad(to_hex(i), 40, '0'), 'hex'), t, t, t, 0, 2, 1
         FROM generate_series(1, 600) i, (SELECT now() - interval '10 days' AS t) x ORDER BY random()",
    )
    .execute(&crawl)
    .await
    .unwrap();
    let mut tasks = Vec::new();
    for t in 0..6u64 {
        let pool = crawl.clone();
        tasks.push(tokio::spawn(async move {
            let worker = ["w1", "w2", "w3"][t as usize % 3];
            let from = Supply {
                worker: Some(worker),
                ..Default::default()
            };
            for round in 0..25u64 {
                let mut ns: Vec<u64> = (0..200)
                    .map(|i| 1 + (t * 100 + round * 37 + i) % 600)
                    .collect();
                if t % 2 == 0 {
                    ns.reverse();
                }
                let hs: Vec<InfoHash> = ns.iter().map(|n| hash(*n)).collect();
                queue(&pool, Some(worker), Via::Announce, &hs).await;
                let results: Vec<FetchResult> = ns
                    .iter()
                    .map(|n| match (n + round) % 16 {
                        0 => ok(*n, "Dict"),
                        1 => hybrid(*n, 1000 + n % 50, "Hybrid"),
                        2 => ok(*n, "BLOCKME"),
                        3..=5 => result(*n, End::Private),
                        6..=8 => result(*n, End::NotTried),
                        _ => result(*n, End::Failed("no_peers")),
                    })
                    .collect();
                put(&pool, &results, from).await;
                let reports: Vec<(InfoHash, i16)> = hs[..5].iter().map(|h| (*h, 1)).collect();
                worker_blocked(&pool, worker, &reports).await.unwrap();
                let mut p = Prune::new(&pool, 100).await.unwrap();
                p.step(&pool, 0).await.unwrap();
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let pool = db.pool();
    assert!(count(pool, "torrents").await > 0);
    let blocked = "torrents t JOIN blocked_infohashes b USING (infohash)";
    assert_eq!(count(pool, blocked).await, 0);
    let bare = "torrents t WHERE NOT EXISTS (SELECT 1 FROM liveness l WHERE l.torrent_id = t.id)
                OR NOT EXISTS (SELECT 1 FROM torrent_files f WHERE f.torrent_id = t.id)";
    assert_eq!(count(pool, bare).await, 0);
}

// ---------------------------------------------------------------------------------------------
// Benchmark
// ---------------------------------------------------------------------------------------------

/// What a crawl worker sends: `n` new hashes to triage, later their results: 2 dicts in 9, else mostly
/// failures. File lists of 1 to 300 files, 35 on average.
fn crawl_batch(first: u64, n: u64) -> Vec<FetchResult> {
    let spread = |i: u64| {
        let mut h = fetched(i, "", &[]);
        h.v1 = random_looking(i);
        h.sighted = h.v1;
        h
    };
    (first..first + n)
        .map(|i| {
            let mut f = spread(i);
            let sighted = InfoHash(f.sighted);
            let end = match i % 9 {
                0 | 1 => {
                    let files = [1, 1, 1, 5, 1, 30, 5, 1, 300, 5][(i / 9 % 10) as usize];
                    let name = format!(
                        "Some.Show.S{:02}E{:02}.1080p.WEB-DL.x265-GRP{i}",
                        i % 30,
                        i % 24
                    );
                    f.info.files = (0..files)
                        .map(|k| magnetar_core::metainfo::info::InfoFile {
                            path: format!("Season {:02}/{name}.part{k:03}.mkv", i % 30),
                            size: 1_000_000 + i * k,
                        })
                        .collect();
                    f.info.total_size = f.info.files.iter().map(|f| f.size).sum();
                    f.info.all_names = vec![name.clone()];
                    f.info
                        .all_names
                        .extend(f.info.files.iter().map(|f| f.path.clone()));
                    f.info.name = name;
                    End::Dict(Box::new(f))
                }
                2 => End::NotTried,
                3 => End::V2Only,
                _ => End::Failed("no_peers"),
            };
            FetchResult {
                sighted,
                via: Via::Sample,
                peers_seen: 3,
                end,
            }
        })
        .collect()
}

/// A random-looking hash, as real ones are.
fn random_looking(i: u64) -> [u8; 20] {
    sha1_smol::Sha1::from(i.to_le_bytes()).digest().bytes()
}

/// WAL written so far by the connections of `pool` (all `n` of them): bytes and full page images.
async fn wal(pool: &PgPool, n: usize) -> (i64, i64) {
    let mut conns = Vec::new();
    for _ in 0..n {
        conns.push(pool.acquire().await.unwrap());
    }
    let mut pids = Vec::new();
    for c in &mut conns {
        pids.push(backend_pid(c).await);
        sqlx::query("SELECT pg_stat_force_next_flush()")
            .execute(&mut **c)
            .await
            .unwrap();
    }
    sqlx::query_as(
        "SELECT sum(w.wal_bytes)::bigint, sum(w.wal_fpi)::bigint
         FROM unnest($1::int[]) AS p(pid), pg_stat_get_backend_wal(p.pid) AS w",
    )
    .bind(pids)
    .fetch_one(&mut *conns[0])
    .await
    .unwrap()
}

fn quantiles(what: &str, mut ms: Vec<f64>) {
    ms.sort_by(f64::total_cmp);
    let q = |p: f64| ms[((ms.len() - 1) as f64 * p) as usize];
    println!(
        "  {what}: p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms",
        q(0.5),
        q(0.95),
        q(1.0)
    );
}

/// Triage and store through the functions that `serve` will call, on tables that hold a million hashes
/// and 200,000 torrents, with 1 and with 4 uploads at a time:
/// `cargo test --release -p magnetar-server --test it db_persist::ingest_benchmark -- --ignored --nocapture`
/// The test server runs with `fsync=off`: commits cost nothing there.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore]
async fn ingest_benchmark() {
    const BATCHES: u64 = 200;
    const CONNS: usize = 4;
    let Some(db) = test_db().await else { return };
    let crawl = Pools::connect(&db.scoped_url(), 2 * CONNS as u32)
        .await
        .unwrap()
        .crawl;
    sqlx::raw_sql(
        "INSERT INTO dht_seen (infohash, first_seen_at, last_seen_at, next_attempt_at, via, status, attempts)
         SELECT substring(sha256(i::text::bytea) for 20), now(), now(), now() + interval '1 day', 0, 2, 1
         FROM generate_series(1, 1000000) i;
         INSERT INTO torrents (first_seen_at, fetched_at, total_size, file_count, metadata_size,
             category, discovered_via, title, first_source, infohash, attrs)
         SELECT now(), now(), 1, 1, 1, 'video', 'sample', 'Title ' || i, 2,
                substring(sha256(('t' || i)::bytea) for 20), '{}' FROM generate_series(1, 200000) i;
         INSERT INTO liveness (torrent_id, lane, due_at) SELECT id, 0, now() FROM torrents;
         INSERT INTO torrent_files (torrent_id, paths, sizes) SELECT id, 'a', '{1}' FROM torrents;",
    )
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::raw_sql("ANALYZE dht_seen, torrents, liveness, torrent_files")
        .execute(db.pool())
        .await
        .unwrap();
    for (run, uploads) in [(1, 1), (2, CONNS as u64)] {
        let before = wal(&crawl, CONNS).await;
        let start = std::time::Instant::now();
        let mut tasks = Vec::new();
        for u in 0..uploads {
            let pool = crawl.clone();
            tasks.push(tokio::spawn(async move {
                let (mut triages, mut writes, mut stored) = (Vec::new(), Vec::new(), 0);
                for b in 0..BATCHES / uploads {
                    let first = run * 10_000_000 + (u * BATCHES + b) * BATCH_MAX as u64;
                    let results = crawl_batch(first, BATCH_MAX as u64);
                    let batch: Vec<Sighting> = results
                        .iter()
                        .map(|r| Sighting {
                            hash: r.sighted,
                            via: r.via,
                            geo: Some(GeoCode::from_parts(Some("FR"), Some(3215))),
                        })
                        .collect();
                    let by = For {
                        worker: Some("w1"),
                        ..Default::default()
                    };
                    let t = std::time::Instant::now();
                    let queued = triage(&pool, &batch, by).await.unwrap().queued.len();
                    triages.push(t.elapsed().as_secs_f64() * 1000.0);
                    assert_eq!(queued, BATCH_MAX);
                    let t = std::time::Instant::now();
                    let o = put(&pool, &results, FROM_W1).await;
                    writes.push(t.elapsed().as_secs_f64() * 1000.0);
                    stored += o.stored;
                }
                (triages, writes, stored)
            }));
        }
        let (mut triages, mut writes, mut stored) = (Vec::new(), Vec::new(), 0);
        for t in tasks {
            let (a, b, n) = t.await.unwrap();
            triages.extend(a);
            writes.extend(b);
            stored += n;
        }
        let secs = start.elapsed().as_secs_f64();
        let after = wal(&crawl, CONNS).await;
        let results = BATCHES * BATCH_MAX as u64;
        println!(
            "{uploads} upload(s) at a time: {results} results, {stored} torrents in {secs:.1} s: \
             {:.0} results/s, {:.0} torrents/min",
            results as f64 / secs,
            stored as f64 / secs * 60.0
        );
        quantiles("triage of 500", triages);
        quantiles("results of 500", writes);
        println!(
            "  WAL: {} bytes per torrent, failures included ({} full page images)",
            (after.0 - before.0) / stored as i64,
            after.1 - before.1
        );
    }
}
