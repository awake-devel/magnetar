//! Requests that end early or take long, through HTTP on the pools of `serve`: uploads of workers are
//! written to their end whoever still waits for the answer, a repeated upload changes nothing, and a
//! read that its client gave up stops. Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED).

use std::sync::Arc;
use std::time::Duration;

use magnetar_core::hash::InfoHash;
use magnetar_core::model::{Liveness, LivenessSource};
use magnetar_server::api::Deadlines;
use magnetar_server::db::pools::Pools;
use magnetar_server::dht::screen;
use magnetar_server::fleet::proto::*;
use magnetar_server::fleet::{Fleet, UPLOAD_RETRY_AFTER_SECS};
use magnetar_server::worker::client::{Client, ClientError};
use magnetar_server::{AppState, PgStore};
use sqlx::{AssertSqlSafe, PgPool};
use tokio::time::{Instant, sleep, timeout};

use crate::common::fixtures::*;
use crate::common::fleet::*;
use crate::common::*;

/// The server with the pools and settings of `serve`.
async fn state(db: &TestDb, connections: u32) -> AppState {
    let pools = Pools::connect(&db.scoped_url(), connections).await.unwrap();
    let fleet = Fleet::new(fleet_config(900), screen::global_screen());
    AppState::new(Arc::new(PgStore::new(pools)), TOKEN).with_fleet(Arc::new(fleet))
}

async fn num(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// Every statement that does `what` on `table` takes `secs` longer.
async fn slow(pool: &PgPool, table: &str, what: &str, secs: f64) {
    let sql = format!(
        "CREATE FUNCTION slow_{table}() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN PERFORM pg_sleep({secs}); RETURN NULL; END $$;
         CREATE TRIGGER slow AFTER {what} ON {table}
             FOR EACH STATEMENT EXECUTE FUNCTION slow_{table}();"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// Statements of the server that are in a sleep of [`slow`], or wait for a lock.
async fn stuck(db: &TestDb) -> i64 {
    num(
        db.pool(),
        "SELECT count(*) FROM pg_stat_activity
         WHERE application_name = (SELECT application_name FROM pg_stat_activity
                                   WHERE pid = pg_backend_pid())
           AND state = 'active' AND (wait_event = 'PgSleep' OR wait_event_type = 'Lock')",
    )
    .await
}

async fn until_stuck(db: &TestDb, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while stuck(db).await != n {
        assert!(Instant::now() < deadline, "never {n} statements that wait");
        sleep(Duration::from_millis(10)).await;
    }
}

/// Send, and give up once the server is in the middle of the writes.
async fn give_up<B: serde::Serialize + Send + Sync + 'static>(
    db: &TestDb,
    c: &Client,
    path: &'static str,
    body: B,
) {
    let c = c.clone();
    let sent = tokio::spawn(async move { c.post::<_, serde_json::Value>(path, &body).await });
    until_stuck(db, 1).await;
    sent.abort();
    assert!(sent.await.unwrap_err().is_cancelled());
}

/// The status of an upload without items, and its `Retry-After`.
async fn empty_upload(base: &str, token: &str) -> (u16, Option<String>) {
    let r = http()
        .post(format!("{base}{DHT_RESULTS}"))
        .bearer_auth(token)
        .header(API_HEADER, WORKER_API.to_string())
        .json(&DhtResults { items: Vec::new() })
        .send()
        .await
        .unwrap();
    let after = r.headers().get("retry-after");
    let after = after.map(|v| v.to_str().unwrap().to_string());
    (r.status().as_u16(), after)
}

/// Both upload routes: writes that take longer than any other request may are answered all the same.
#[tokio::test]
async fn a_slow_upload_is_answered() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let state = state(&db, 10).await.with_deadlines(Deadlines {
        request: Duration::from_secs(2),
        ..Deadlines::default()
    });
    let (base, _) = spawn_state(state).await;
    let c = client(&base, W1);
    dht_torrent(pool, 1, "due for a check", &[("a.mkv", 5)]).await;
    let raw = info("Slow.Film.2020", "0");
    triage_one(&c, sha1(&raw)).await;
    let results = lease_one(pool, &c).await;
    slow(pool, "torrents", "INSERT", 2.5).await;
    slow(pool, "liveness_leases", "DELETE", 2.5).await;

    let started = Instant::now();
    let a = upload(&c, vec![meta(sha1(&raw), &raw)]).await;
    assert_eq!((a.stored, a.ignored), (1, 0), "{a:?}");
    assert!(started.elapsed() > Duration::from_secs(2));
    let started = Instant::now();
    let a: Ack = c.post(LIVENESS_RESULTS, &results).await.unwrap();
    assert_eq!((a.accepted, a.ignored), (1, 0));
    assert!(started.elapsed() > Duration::from_secs(2));
}

/// Make every torrent due, lease the one there is, and return its result.
async fn lease_one(pool: &PgPool, c: &Client) -> LivenessResults {
    sqlx::query("UPDATE liveness SET due_at = now() - interval '1 day'")
        .execute(pool)
        .await
        .unwrap();
    let l: Lease = c.post(LEASE, &LeaseRequest::default()).await.unwrap();
    assert_eq!(l.items.len(), 1);
    LivenessResults {
        results: vec![Liveness {
            infohash: l.items[0].infohash.clone(),
            seeders: Some(3),
            leechers: Some(1),
            completed: None,
            dht_peers_est: None,
            source: LivenessSource::Udp,
            trackers_ok: 1,
            trackers_failed: 0,
            checked_at: NOW,
            expires_at: NOW,
        }],
        dht: true,
    }
}

/// A worker gives up while its upload is written, and sends it again at once: the first one is written
/// to its end, the second waits for it and changes nothing. Until then the first keeps its slot.
#[tokio::test]
async fn an_upload_given_up_is_finished_and_the_next_try_changes_nothing() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_state(state(&db, 10).await).await;
    let c = client(&base, W1);
    let raw = info("Given.Up.2020", "0");
    let (h1, h2) = (sha1(&raw), [2; 20]);
    assert_eq!(triage_many(&c, &[h1, h2], "sample").await.fetch.len(), 2);
    slow(pool, "torrents", "INSERT", 3.0).await;
    let items = || vec![meta(h1, &raw), failed(h2, "timeout")];

    give_up(&db, &c, DHT_RESULTS, DhtResults { items: items() }).await;
    let again = {
        let (c, items) = (c.clone(), items());
        tokio::spawn(async move { upload(&c, items).await })
    };
    until_stuck(&db, 2).await;
    // The first try, which nobody waits for, has one slot of this worker, the second try the other.
    let busy = Some(UPLOAD_RETRY_AFTER_SECS.to_string());
    assert_eq!(empty_upload(&base, W1).await, (503, busy));
    assert_eq!(empty_upload(&base, W2).await.0, 200, "another worker");

    let a = again.await.unwrap();
    assert_eq!((a.stored, a.applied), (0, 0), "the first try did it: {a:?}");
    let by_w1 = "SELECT count(*) FROM torrents
                 WHERE infohash = $1 AND fetched_at IS NOT NULL AND supplied_by = 'w1'";
    assert_eq!(count(pool, by_w1, h1).await, 1);
    assert_eq!(seen(pool, InfoHash(h2)).await.unwrap().attempts, 1);
    assert_eq!(empty_upload(&base, W1).await.0, 200, "the slots are back");
}

/// The same for seed checks.
#[tokio::test]
async fn seed_checks_given_up_are_stored_once() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_state(state(&db, 10).await).await;
    let c = client(&base, W1);
    dht_torrent(pool, 1, "due for a check", &[("a.mkv", 5)]).await;
    let results = lease_one(pool, &c).await;
    slow(pool, "liveness_leases", "DELETE", 2.0).await;

    give_up(&db, &c, LIVENESS_RESULTS, results.clone()).await;
    let a: Ack = c.post(LIVENESS_RESULTS, &results).await.unwrap();
    assert_eq!((a.accepted, a.ignored), (0, 1), "the first try did it");
    let stored = "SELECT count(*) FROM liveness WHERE seeders = 3";
    assert_eq!(num(pool, stored).await, 1);
}

/// Another transaction has a row of the batch for longer than the 5 s of the `crawl` pool: nothing of
/// the batch is written, the worker is told to send it again, and then it is stored. A batch of the
/// same upload that was written before it keeps its probes.
#[tokio::test]
async fn a_batch_refused_for_a_lock_is_taken_when_it_comes_again() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_state(state(&db, 10).await).await;
    let c = client(&base, W1);
    let raws = [
        info("First.Batch.2020", "0"),
        info("Second.Batch.2020", "0"),
    ];
    let (h1, h2) = (sha1(&raws[0]), sha1(&raws[1]));
    let mut hashes = vec![h1];
    hashes.extend((0..499u32).map(|i| {
        let mut h = [7; 20];
        h[..4].copy_from_slice(&i.to_be_bytes());
        h
    }));
    hashes.push(h2);
    assert_eq!(triage_many(&c, &hashes, "sample").await.fetch.len(), 501);
    let items = || {
        let mut items = vec![with_probe(
            h1,
            &raws[0],
            report(vec![mkv_file(0, INFO_SIZE)]),
        )];
        items.extend(hashes[1..500].iter().map(|h| failed(*h, "timeout")));
        items.push(meta(h2, &raws[1]));
        DhtResults { items }
    };

    let mut other = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM dht_seen WHERE infohash = $1 FOR UPDATE")
        .bind(InfoHash(h2))
        .execute(&mut *other)
        .await
        .unwrap();
    let e = c.post::<_, DhtAck>(DHT_RESULTS, &items()).await;
    let e = e.unwrap_err();
    assert!(e.is_retryable(), "{e}");
    assert!(e.to_string().contains("busy"), "{e}");
    assert!(matches!(e, ClientError::Retry(_)));
    other.rollback().await.unwrap();
    let probed = "SELECT count(*) FROM probes JOIN torrents t ON t.id = torrent_id";
    assert_eq!(num(pool, "SELECT count(*) FROM torrents").await, 1);
    assert_eq!(num(pool, probed).await, 1, "the first batch has its probe");

    let a: DhtAck = c.post(DHT_RESULTS, &items()).await.unwrap();
    assert_eq!((a.stored, a.applied, a.ignored), (1, 0, 500), "{a:?}");
    assert_eq!(num(pool, "SELECT count(*) FROM torrents").await, 2);
    let twice = "SELECT count(*) FROM dht_seen WHERE attempts <> 1";
    assert_eq!(num(pool, twice).await, 0);
}

/// The dicts of an upload are stored when its probes meet a lock: sent again, the upload would not
/// bring them, so the server tries again itself.
#[tokio::test]
async fn probes_wait_longer_than_one_lock_timeout() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_state(state(&db, 10).await).await;
    let c = client(&base, W1);
    let raw = info("Probed.2020", "0");
    triage_one(&c, sha1(&raw)).await;
    let mut other = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE probes IN SHARE MODE")
        .execute(&mut *other)
        .await
        .unwrap();
    let up = tokio::spawn(async move {
        let probe = report(vec![mkv_file(0, INFO_SIZE)]);
        upload(&c, vec![with_probe(sha1(&raw), &raw, probe)]).await
    });
    until_stuck(&db, 1).await;
    sleep(Duration::from_millis(5500)).await;
    other.rollback().await.unwrap();
    let a = up.await.unwrap();
    assert_eq!((a.stored, a.probe_stored), (1, 1), "{a:?}");
}

/// The same when others hold every connection of the pool for longer than a caller waits for one.
#[tokio::test]
async fn probes_wait_longer_than_one_pool_timeout() {
    let Some(db) = test_db().await else { return };
    let state = state(&db, 4).await;
    let crawl = state.store.pools().crawl.clone();
    assert_eq!(crawl.options().get_max_connections(), 2);
    let (base, _) = spawn_state(state).await;
    let c = client(&base, W1);
    let raw = info("Probed.Late.2020", "0");
    triage_one(&c, sha1(&raw)).await;
    slow(db.pool(), "torrents", "INSERT", 1.0).await;
    let up = tokio::spawn(async move {
        let probe = report(vec![mkv_file(0, INFO_SIZE)]);
        upload(&c, vec![with_probe(sha1(&raw), &raw, probe)]).await
    });
    until_stuck(&db, 1).await;
    let _one = crawl.acquire().await.unwrap();
    // The connection of the dicts, once they are committed: this waits for it before the probes do.
    let other = crawl.acquire().await.unwrap();
    let dicts = "SELECT count(*) FROM torrents WHERE fetched_at IS NOT NULL";
    assert_eq!(num(db.pool(), dicts).await, 1, "the dicts are stored");
    sleep(Duration::from_millis(5500)).await;
    assert!(!up.is_finished());
    drop(other);
    let a = up.await.unwrap();
    assert_eq!((a.stored, a.probe_stored), (1, 1), "{a:?}");
}

/// A score that is computed for a request is read on the `user` pool: it needs no connection of the
/// uploads, and stops with its client.
#[tokio::test]
async fn a_score_given_up_stops_and_leaves_the_crawl_alone() {
    let Some(db) = test_db().await else { return };
    let state = state(&db, 4).await;
    let crawl = state.store.pools().crawl.clone();
    let (base, _) = spawn_state(state).await;
    let both = [
        crawl.acquire().await.unwrap(),
        crawl.acquire().await.unwrap(),
    ];
    let mut other = db.pool().begin().await.unwrap();
    // The last table a score is computed from.
    sqlx::query("LOCK TABLE relay_list_meta IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *other)
        .await
        .unwrap();
    let score = || {
        let url = format!("{base}/api/v1/trust/{}", hex64(5));
        http().get(url).bearer_auth(TOKEN).send()
    };
    let given_up = tokio::spawn(score());
    until_stuck(&db, 1).await;
    given_up.abort();
    timeout(Duration::from_secs(4), until_stuck(&db, 0))
        .await
        .expect("the read goes on");
    other.rollback().await.unwrap();
    drop(both);
    assert_eq!(score().await.unwrap().status(), 200);
    let kept = "SELECT count(*) FROM trust_cache";
    assert_eq!(num(db.pool(), kept).await, 1);
}

/// Two reads that wait for a lock have both connections of the `user` pool. When their clients are
/// gone, the statements stop (well before the 15 s of the pool) and others get the connections.
#[tokio::test]
async fn a_read_given_up_stops_and_frees_its_connection() {
    let Some(db) = test_db().await else { return };
    let state = state(&db, 4).await;
    assert_eq!(state.store.pools().user.options().get_max_connections(), 2);
    let (base, _) = spawn_state(state).await;
    let mut other = db.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE relays IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *other)
        .await
        .unwrap();
    let get = |path: &str| http().get(format!("{base}{path}")).bearer_auth(TOKEN);
    let reads: Vec<_> = (0..2)
        .map(|_| tokio::spawn(get("/api/v1/relays").send()))
        .collect();
    until_stuck(&db, 2).await;
    for r in reads {
        r.abort();
    }
    let free = timeout(Duration::from_secs(4), get("/api/v1/saved-searches").send());
    let r = free.await.expect("no free connection").unwrap();
    assert_eq!(r.status(), 200);
    timeout(Duration::from_secs(4), until_stuck(&db, 0))
        .await
        .expect("the reads go on");
    other.rollback().await.unwrap();
}
