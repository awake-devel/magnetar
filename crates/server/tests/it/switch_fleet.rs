//! The worker endpoints on the store of `magnetar_server::db`: triage,
//! uploads of dicts and reports, seed-check leases and probe leases, each through HTTP with a
//! worker's client (`common::fleet`). Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED).

use std::sync::Arc;
use std::time::Duration;

use crate::common::fixtures::*;
use crate::common::fleet::*;
use crate::common::*;

use magnetar_core::hash::InfoHash;
use magnetar_core::model::{Liveness, LivenessSource};
use magnetar_server::crawlmap::CrawlMap;
use magnetar_server::db::crawlmap::flush;
use magnetar_server::db::jobs::Jobs;
use magnetar_server::db::probes::queue::Filler;
use magnetar_server::dht::screen;
use magnetar_server::fleet::Fleet;
use magnetar_server::fleet::proto::*;
use magnetar_server::geo::GeoMode;
use magnetar_server::{AppState, PgStore};
use sqlx::PgPool;

const UDP: &str = "udp://tracker.example.org:1337/announce";

async fn num(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

/// The answer to a triage can be lost after the server queued the hashes for the worker. Asked
/// again with `retry` it hands them out again, to that worker only; a plain second request
/// still gets nothing (they are leased).
#[tokio::test]
async fn a_repeated_triage_gets_its_own_hashes_again() {
    let Some(db) = test_db().await else { return };
    let (base, _) = spawn(&db.store, 900).await;
    let (c1, c2) = (client(&base, W1), client(&base, W2));
    let hs: Vec<[u8; 20]> = (1..=5).map(|i| [i; 20]).collect();
    let want: Vec<String> = hs.iter().map(hex::encode).collect();
    assert_eq!(
        sorted(triage_many(&c1, &hs[..4], "sample").await.fetch),
        want[..4]
    );
    assert!(triage_many(&c1, &hs[..4], "sample").await.fetch.is_empty());
    let mut again = TriageRequest {
        items: want
            .iter()
            .map(|h| TriageItem {
                h: h.clone(),
                via: "sample".into(),
                ..Default::default()
            })
            .collect(),
        retry: true,
        ..Default::default()
    };
    let r: TriageResponse = c1.post(TRIAGE, &again).await.unwrap();
    assert_eq!(
        sorted(r.fetch),
        want,
        "the four it holds and the new one, once each"
    );
    let r: TriageResponse = c2.post(TRIAGE, &again).await.unwrap();
    assert!(r.fetch.is_empty(), "never another worker's hashes");
    // What the worker sends to find out whether the server takes anything at all.
    again.items.clear();
    let r: TriageResponse = c1.post(TRIAGE, &again).await.unwrap();
    assert!(r.fetch.is_empty());
}

/// A worker sends a triage that failed again until it is answered: the hashes of its nodes are
/// counted on the crawl map once the triage is done, not at each try.
#[tokio::test]
async fn a_triage_that_fails_counts_nothing_on_the_crawl_map() {
    let Some(db) = test_db().await else { return };
    let map = Arc::new(CrawlMap::new(GeoMode::On, 16));
    let serve = |store: PgStore| {
        let fleet = Fleet::new(fleet_config(900), None);
        let state = AppState::new(Arc::new(store), TOKEN)
            .with_fleet(Arc::new(fleet))
            .with_crawlmap(map.clone());
        spawn_state(state)
    };
    // A server that lost its database: the request is read, the triage fails.
    let gone = db.pools().await;
    gone.crawl.close().await;
    let (down, _) = serve(PgStore::new(gone)).await;
    let (up, _) = serve(db.store.clone()).await;
    let ask = TriageRequest {
        items: (1..=3u8)
            .map(|i| TriageItem {
                h: hex::encode([i; 20]),
                via: "sample".into(),
                cc: Some("NZ".into()),
                asn: Some(64500),
            })
            .collect(),
        ..Default::default()
    };
    let counted = "SELECT coalesce(sum(value), 0)::bigint FROM geo_counts_total
                   WHERE layer = 'dht' AND metric = 'hashes' AND cc = 'NZ' AND asn = 64500";
    for _ in 0..2 {
        let r = client(&down, W1)
            .post::<_, TriageResponse>(TRIAGE, &ask)
            .await;
        assert!(r.is_err(), "{r:?}");
    }
    flush(&map, db.pool(), NOW).await.unwrap();
    assert_eq!(num(db.pool(), counted).await, 0);

    let r: TriageResponse = client(&up, W1).post(TRIAGE, &ask).await.unwrap();
    assert_eq!(r.fetch.len(), 3);
    flush(&map, db.pool(), NOW).await.unwrap();
    assert_eq!(num(db.pool(), counted).await, 3);
}

/// One upload with a dict, a failure and a hash nobody was asked for: the dict is stored under
/// the worker's name, the failure costs one attempt, the third costs none (`not_tried`), and the
/// same upload sent again changes nothing.
#[tokio::test]
async fn an_upload_is_written_once_and_a_try_nobody_made_costs_nothing() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn(&db.store, 900).await;
    let c1 = client(&base, W1);
    let raw = info("Fleet.Film.2020.1080p", "0");
    let (h1, h2, h3) = (sha1(&raw), [2; 20], [3; 20]);
    assert_eq!(
        triage_many(&c1, &[h1, h2, h3], "sample").await.fetch.len(),
        3
    );

    let items = || {
        vec![
            meta(h1, &raw),
            failed(h2, "timeout"),
            failed(h3, "not_tried"),
        ]
    };
    let a = upload(&c1, items()).await;
    assert_eq!(
        (a.stored, a.applied, a.ignored, a.rejected),
        (1, 2, 0, 0),
        "{a:?}"
    );
    let by_w1 = "SELECT count(*) FROM torrents
                 WHERE infohash = $1 AND fetched_at IS NOT NULL AND supplied_by = 'w1'";
    assert_eq!(count(pool, by_w1, h1).await, 1);
    assert!(seen(pool, InfoHash(h1)).await.is_none(), "stored: no row");
    let failed_once = seen(pool, InfoHash(h2)).await.unwrap();
    assert_eq!(
        (
            failed_once.status,
            failed_once.attempts,
            failed_once.last_error.as_deref()
        ),
        (2, 1, Some("timeout"))
    );
    let untried = seen(pool, InfoHash(h3)).await.unwrap();
    assert_eq!(untried.attempts, 0, "nobody was asked: no attempt");

    let a = upload(&c1, items()).await;
    assert_eq!((a.stored, a.applied, a.not_new), (0, 0, 0), "{a:?}");
    assert_eq!(seen(pool, InfoHash(h2)).await.unwrap().attempts, 1);
    assert_eq!(num(pool, "SELECT count(*) FROM torrents").await, 1);
}

/// Dicts for hashes that another worker takes over between the look at what the worker holds and
/// the write: nothing is stored or applied, and each dict is answered as ignored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dict_for_a_hash_taken_over_during_the_upload_is_ignored() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    // No screen: nothing named may be stored, whoever holds the hash.
    let fleet = Fleet::new(fleet_config(900), None);
    let state = AppState::new(Arc::new(db.store.clone()), TOKEN).with_fleet(Arc::new(fleet));
    let (base, _) = spawn_state(state).await;
    let c1 = client(&base, W1);
    let raws = [info("Taken.Over.One", "0"), info("Taken.Over.Two", "0")];
    let hs = [sha1(&raws[0]), sha1(&raws[1])];
    assert_eq!(triage_many(&c1, &hs, "sample").await.fetch.len(), 2);

    // Another connection has the rows: the upload sees that w1 holds them, verifies the dicts and
    // then waits at the write.
    let rows: Vec<InfoHash> = hs.iter().map(|h| InfoHash(*h)).collect();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM dht_seen WHERE infohash = ANY ($1) ORDER BY infohash FOR UPDATE")
        .bind(&rows)
        .execute(&mut *tx)
        .await
        .unwrap();
    let up = {
        let (c1, items) = (
            c1.clone(),
            vec![meta(hs[0], &raws[0]), meta(hs[1], &raws[1])],
        );
        tokio::spawn(async move { upload(&c1, items).await })
    };
    db.until_someone_blocked().await;
    sqlx::query("UPDATE dht_seen SET holder = 'w2' WHERE infohash = ANY ($1)")
        .bind(&rows)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let a = up.await.unwrap();
    assert_eq!((a.applied, a.stored, a.ignored), (0, 0, 2), "{a:?}");
    assert_eq!(num(pool, "SELECT count(*) FROM torrents").await, 0);
    for h in hs {
        let row = seen(pool, InfoHash(h)).await.unwrap();
        assert_eq!((row.status, row.holder.as_deref()), (0, Some("w2")));
    }
}

fn miss(n: u64) -> Liveness {
    Liveness {
        infohash: ih(n),
        seeders: None,
        leechers: None,
        completed: None,
        dht_peers_est: None,
        source: LivenessSource::None,
        trackers_ok: 0,
        trackers_failed: 1,
        checked_at: NOW,
        expires_at: NOW,
    }
}

fn leased(l: &Lease) -> Vec<String> {
    l.items.iter().map(|i| i.infohash.clone()).collect()
}

/// A seed checker says whether it walks the DHT. One that does not gets no torrent that only the
/// DHT can answer for; a request without the field is from a worker that walks it. Results count
/// for the holder only, and a release gives a torrent back.
#[tokio::test]
async fn a_seed_checker_without_dht_gets_no_torrent_only_the_dht_knows() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn(&db.store, 900).await;
    let (c1, c2) = (client(&base, W1), client(&base, W2));
    dht_torrent(pool, 1, "found by the crawler", &[("a.mkv", 5)]).await;
    let mut t = torrent(2, 1, NOW, 2, "listed with a tracker");
    t.p.trackers = vec![UDP.to_string()];
    listing(pool, t).await;
    sqlx::query("UPDATE liveness SET due_at = now() - interval '1 day'")
        .execute(pool)
        .await
        .unwrap();

    let ask = LeaseRequest {
        max: 10,
        dht: false,
    };
    let l: Lease = c1.post(LEASE, &ask).await.unwrap();
    assert_eq!(leased(&l), [ih(2)]);
    assert_eq!(l.items[0].trackers, [UDP]);
    let stranger = LivenessResults {
        results: vec![miss(2)],
        dht: true,
    };
    let a: Ack = c2.post(LIVENESS_RESULTS, &stranger).await.unwrap();
    assert_eq!((a.accepted, a.ignored), (0, 1), "w1 holds it");
    let own = LivenessResults {
        results: vec![miss(2)],
        dht: false,
    };
    let a: Ack = c1.post(LIVENESS_RESULTS, &own).await.unwrap();
    assert_eq!((a.accepted, a.ignored), (1, 0));

    // A worker older than the field.
    let old = serde_json::json!({"max": 10});
    let l: Lease = c2.post(LEASE, &old).await.unwrap();
    assert_eq!(leased(&l), [ih(1)]);
    let back = Release {
        infohashes: vec![ih(1), ih(2)],
    };
    let a: Ack = c2.post(RELEASE, &back).await.unwrap();
    assert_eq!((a.accepted, a.ignored), (1, 1));
    let l: Lease = c1.post(LEASE, &LeaseRequest::default()).await.unwrap();
    assert_eq!(leased(&l), [ih(1)], "given back: due for the next one");
}

/// A probe lease asks for the queue to be filled; what the worker answers for a leased torrent
/// ends its lease: a probe takes it out of the queue, a failure is one try and comes back later,
/// and a torrent nobody was asked for costs no try.
#[tokio::test]
async fn a_probe_lease_fills_the_queue_and_its_answers_close_it() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let jobs = Jobs::new(pool.clone(), tokio::sync::watch::channel(false).1);
    let filler = Filler::new(pool.clone(), jobs);
    let fleet = Fleet::new(fleet_config(900), screen::global_screen()).with_probe_filler(filler);
    let state = AppState::new(Arc::new(db.store.clone()), TOKEN).with_fleet(Arc::new(fleet));
    let (base, _) = spawn_state(state).await;
    let (c1, c2) = (client(&base, W1), client(&base, W2));

    // Three torrents that w1 found and did not probe.
    let raws = ["One", "Two", "Three"].map(|n| info(&format!("Lease.{n}.2020.1080p"), "0"));
    let hs = raws.each_ref().map(|r| sha1(r));
    assert_eq!(triage_many(&c1, &hs, "sample").await.fetch.len(), 3);
    let found = hs.iter().zip(&raws).map(|(h, r)| meta(*h, r)).collect();
    assert_eq!(upload(&c1, found).await.stored, 3);
    assert_eq!(num(pool, "SELECT count(*) FROM probe_queue").await, 0);

    // The first lease starts the pass; leases are empty until it has queued rows.
    let ask = LeaseRequest {
        max: 10,
        ..Default::default()
    };
    let first: ProbeLease = c2.post(PROBE_LEASE, &ask).await.unwrap();
    assert!(first.filling || first.infohashes.len() == 3, "{first:?}");
    let mut got = first.infohashes;
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while got.len() < 3 {
        assert!(
            std::time::Instant::now() < end,
            "the queue was never filled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        let l: ProbeLease = c2.post(PROBE_LEASE, &ask).await.unwrap();
        got.extend(l.infohashes);
    }
    assert_eq!(sorted(got), sorted(hs.iter().map(hex::encode).collect()));

    let probe = report(vec![mkv_file(0, INFO_SIZE)]);
    let a = upload(
        &c2,
        vec![
            with_probe(hs[0], &raws[0], probe),
            failed(hs[1], "timeout"),
            failed(hs[2], "not_tried"),
        ],
    )
    .await;
    assert_eq!(
        (a.probe_stored, a.probe_rejected, a.applied, a.stored),
        (1, 0, 2, 0),
        "{a:?}"
    );
    let row = "SELECT count(*) FROM probe_queue q JOIN torrents t ON t.id = q.torrent_id
               WHERE t.infohash = $1";
    assert_eq!(count(pool, row, hs[0]).await, 0, "probed: out of the queue");
    let retry = "SELECT count(*) FROM probe_queue q JOIN torrents t ON t.id = q.torrent_id
                 WHERE t.infohash = $1 AND q.state = 2 AND q.attempts = 1
                   AND q.last_outcome = 'timeout' AND q.worker IS NULL";
    assert_eq!(count(pool, retry, hs[1]).await, 1);
    let untried = "SELECT count(*) FROM probe_queue q JOIN torrents t ON t.id = q.torrent_id
                   WHERE t.infohash = $1 AND q.attempts = 0 AND q.state <> 1";
    assert_eq!(count(pool, untried, hs[2]).await, 1, "no try was made");
    let probed = "SELECT count(*) FROM probes p JOIN torrents t ON t.id = p.torrent_id
                  WHERE t.infohash = $1 AND p.supplied_by = 'w2'";
    assert_eq!(count(pool, probed, hs[0]).await, 1);
}
