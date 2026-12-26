//! Header-probe backfill (D118, docs/PROBES.md §10) through the worker endpoints on the database
//! schema: a lease fills the queue with every indexed infohash (dicts and listed-only torrents)
//! without a current probe or a block (adult and private ones included, D119); a leased hash counts
//! as held for `dht/results` (the dict is stored for a listed torrent, a stored dict is never
//! rewritten, the probe is stored and the lease closed), unreachable hashes are retried with
//! backoff; then an in-process worker with DHT discovery off and backfill on probes a listed-only
//! torrent and a stored dict from loopback fake seeders on a fake DHT, with no sampling and no
//! triage. The queue itself, its order and its job are `db_probes`. Needs
//! MAGNETAR_TEST_DATABASE_URL (else SKIPPED). Loopback only.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use magnetar_core::dht::{Dht, Via};
use magnetar_core::hash::InfoHash;
use magnetar_core::probe::{PROBE_VERSION, ProbeConfig};
use magnetar_server::db::jobs::Jobs;
use magnetar_server::db::probes::finish;
use magnetar_server::db::probes::queue::{
    Answer, BACKOFF_SECS, Fill, Filler, MAX_ATTEMPTS, lease, outcome,
};
use magnetar_server::db::torrents::{Dict, Supply, insert_dicts};
use magnetar_server::dht::screen;
use magnetar_server::fleet::Fleet;
use magnetar_server::fleet::proto::*;
use magnetar_server::worker::client::Client;
use magnetar_server::worker::{self};
use magnetar_server::{AppState, PgStore};
use serde_json::Value as J;
use sqlx::{FromRow, PgPool};

use crate::common::fixtures::*;
use crate::common::fleet::*;
use crate::common::*;
use crate::db_probes::{store, upload as probe_of};
use crate::fake_seeder::{self as fs, Opts, Torrent};

const PROBE_ROWS: &str = "SELECT count(*) FROM probes p JOIN torrents t ON t.id = p.torrent_id
                          WHERE t.infohash = $1";
const DICT_ROWS: &str =
    "SELECT count(*) FROM torrents WHERE infohash = $1 AND fetched_at IS NOT NULL";
const TTL: Duration = Duration::from_secs(900);

/// The fleet of a `serve`: a lease of a worker fills the queue.
async fn spawn_filling(store: &PgStore) -> (String, Bodies) {
    let crawl = store.pools().crawl.clone();
    let filler = Filler::new(crawl.clone(), runner(&crawl));
    let fleet = Fleet::new(fleet_config(900), screen::global_screen()).with_probe_filler(filler);
    spawn_state(AppState::new(Arc::new(store.clone()), TOKEN).with_fleet(Arc::new(fleet))).await
}

fn runner(pool: &PgPool) -> Jobs {
    Jobs::new(pool.clone(), tokio::sync::watch::channel(false).1)
}

/// One pass of `probe.fill`, without a lease.
async fn fill_pass(pool: &PgPool) {
    runner(pool).run(&mut Fill::default()).await.unwrap();
}

/// Lease over HTTP until `n` hashes came: the first lease starts the pass in the background.
async fn lease_over_http(c: &Client, n: usize) -> Vec<String> {
    let mut got = Vec::new();
    let ask = LeaseRequest {
        max: 10,
        ..Default::default()
    };
    for _ in 0..200 {
        let l: ProbeLease = c.post(PROBE_LEASE, &ask).await.unwrap();
        got.extend(l.infohashes);
        if got.len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    got.sort();
    got
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

/// A listed torrent of publisher `key`, at a trust a default search shows (50 >= 20) unless given.
#[allow(clippy::too_many_arguments)]
async fn listed_from(
    pool: &PgPool,
    id: u64,
    key: u64,
    trust: i16,
    h: &str,
    title: &str,
    created: i64,
    files: &[(&str, u64)],
) {
    let mut t = torrent(id, key, created, 0, title).files(files);
    t.p.infohash = h.to_string();
    let l = listing(pool, t).await;
    sqlx::query("UPDATE listings SET trust = $2 WHERE id = $1")
        .bind(l.listing_id)
        .bind(trust)
        .execute(pool)
        .await
        .unwrap();
}

async fn listed(pool: &PgPool, id: u64, h: &str, title: &str, files: &[(&str, u64)]) {
    listed_from(pool, id, 7, 50, h, title, NOW, files).await;
}

/// A stored dict under the infohash `h`.
async fn dict_of(pool: &PgPool, h: [u8; 20], name: &str, files: &[(&str, u64)]) {
    let mut f = fetched(1, name, files);
    (f.sighted, f.v1) = (h, h);
    let mut tx = pool.begin().await.unwrap();
    let d = Dict::new(&f, Via::Sample, 3).0;
    let stored = insert_dicts(&mut tx, &[d], Supply::default())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(stored.len(), 1);
}

async fn block_publisher(pool: &PgPool, key: u64) {
    sqlx::query("INSERT INTO local_overrides (pubkey, action) VALUES (decode($1, 'hex'), 'block')")
        .bind(hex64(key))
        .execute(pool)
        .await
        .unwrap();
}

async fn block_hash(pool: &PgPool, h: &str) {
    sqlx::query(
        "INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ($1, 1, 'nostr')",
    )
    .bind(h.parse::<InfoHash>().unwrap())
    .execute(pool)
    .await
    .unwrap();
}

#[derive(Debug, FromRow)]
struct Row {
    state: i16,
    attempts: i16,
    worker: Option<String>,
    last_outcome: Option<String>,
    /// Unix seconds. None: closed, or waiting in the queue.
    due: Option<i64>,
}

async fn queue_row(pool: &PgPool, h: &str) -> Option<Row> {
    sqlx::query_as(
        "SELECT q.state, q.attempts, q.worker, q.last_outcome,
                extract(epoch FROM q.due_at)::int8 AS due
         FROM probe_queue q JOIN torrents t ON t.id = q.torrent_id WHERE t.infohash = $1",
    )
    .bind(h.parse::<InfoHash>().unwrap())
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// A retried row: tries so far, outcome, nobody holds it, and due later.
async fn assert_retry(pool: &PgPool, h: &str, attempts: i16, why: &str) {
    let r = queue_row(pool, h).await.expect("queued");
    assert_eq!(
        (r.state, r.attempts, r.last_outcome.as_deref(), &r.worker),
        (2, attempts, Some(why), &None),
        "{r:?}"
    );
    let wait = r.due.expect("due") - magnetar_core::now();
    assert!(wait > BACKOFF_SECS[0] - 60, "{wait}");
}

fn status(h: &str, outcome: DhtOutcome) -> DhtResult {
    DhtResult {
        sighted: h.to_string(),
        via: "get_peers".into(),
        peers_seen: 3,
        outcome,
        probe: None,
    }
}

fn failure(h: &str, code: &str) -> DhtResult {
    status(h, DhtOutcome::Failed { code: code.into() })
}

async fn stats(base: &str) -> J {
    http()
        .get(format!("{base}/api/v1/stats"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn worker_stats<'a>(st: &'a J, name: &str) -> &'a J {
    st["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .unwrap()
}

async fn search(base: &str, q: &str) -> Vec<J> {
    let j: J = http()
        .get(format!("{base}/api/v1/search?{q}"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    j["hits"].as_array().cloned().unwrap_or_default()
}

/// D127: a torrent probed before the current probe version (no track kinds) is queued again,
/// after every never-tried torrent; a failed re-probe is retried, not taken as probed, and the row
/// leaves the queue once a current probe is stored. A torrent probed at the current version is
/// never queued.
#[tokio::test]
async fn old_probe_versions_are_probed_again_after_never_tried() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    const FILES: &[(&str, u64)] = &[("f.mkv", 10)];
    let probe = |n, v| {
        let mut r = report(vec![mkv_file(0, 10)]);
        r.v = v;
        probe_of(n, FILES, r)
    };
    let (fresh, old, current) = (hash(0x11), hash(0x12), hash(0x13));
    let fresh_id = dht_torrent(pool, 0x11, "Fresh.Film", FILES).await;
    dht_torrent(pool, 0x12, "Old.Probe.Film", FILES).await;
    dht_torrent(pool, 0x13, "Current.Film", FILES).await;
    checked(pool, fresh_id, 4).await;
    assert!(store(pool, probe(0x12, 1)).await);
    assert!(store(pool, probe(0x13, PROBE_VERSION)).await);
    fill_pass(pool).await;
    assert!(queue_row(pool, &current.to_string()).await.is_none());

    // Never tried, then the re-probe.
    let l = lease(pool, "w1", 2, TTL).await.unwrap();
    assert_eq!(l.items, [fresh, old]);
    assert_eq!(l.probed, 0, "the old probe does not end the lease");
    // A dict without a new probe: the old probe does not count, the row is retried.
    let r = finish(pool, "w1", &[], &[(old, Answer::Dict)])
        .await
        .unwrap();
    assert_eq!(r.queue.probed, 0);
    assert_retry(pool, &old.to_string(), 1, outcome::NO_PROBE).await;
    // The current probe arrives (stored from a new find): the row leaves the queue.
    assert!(store(pool, probe(0x12, PROBE_VERSION)).await);
    assert!(queue_row(pool, &old.to_string()).await.is_none());
}

/// `probe/lease` and the hold rule on `dht/results`: a listed torrent gets its dict and probe, a
/// stored dict is kept and gets the probe, a dead hash is retried later; another worker's upload
/// for the same hashes is ignored, and so is a second answer.
#[tokio::test]
async fn leased_hashes_are_held_stored_probed_and_closed() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_filling(&db.store).await;
    let (c1, c2) = (client(&base, W1), client(&base, W2));
    const SIZE: u64 = INFO_SIZE;

    // n: listed only; x: a dict stored long ago under another title; dead: listed only.
    let n_raw = info("Backfill.Nostr.Film.2021.1080p", "0");
    let n = hex::encode(sha1(&n_raw));
    let n_files = [("Backfill.Nostr.Film.2021.1080p.mkv", SIZE)];
    listed(pool, 11, &n, "Backfill Nostr Film (2021)", &n_files).await;
    let x_raw = info("Backfill.Dht.Film.2022.2160p", "0");
    let x = hex::encode(sha1(&x_raw));
    let x_files = [("Backfill.Dht.Film.2022.2160p.mkv", SIZE)];
    dict_of(pool, sha1(&x_raw), "Stored.Title.Kept", &x_files).await;
    let dead = ih(0xdead);
    listed(pool, 12, &dead, "Nobody.Seeds.This", &[]).await;

    let mut want = vec![n.clone(), x.clone(), dead.clone()];
    want.sort();
    assert_eq!(lease_over_http(&c1, 3).await, want);
    let ask = LeaseRequest {
        max: 10,
        ..Default::default()
    };
    let none: ProbeLease = c2.post(PROBE_LEASE, &ask).await.unwrap();
    assert!(none.infohashes.is_empty(), "all leased to w1");

    let probe = |raw: &[u8]| with_probe(sha1(raw), raw, report(vec![mkv_file(0, SIZE)]));
    // w2 holds none of them: everything is ignored.
    let a = upload(&c2, vec![probe(&n_raw)]).await;
    assert_eq!((a.ignored, a.stored, a.probe_stored), (1, 0, 0));

    let a = upload(
        &c1,
        vec![probe(&n_raw), probe(&x_raw), failure(&dead, "no_peers")],
    )
    .await;
    assert_eq!(
        (
            a.stored,
            a.backfill_stored,
            a.not_new,
            a.probe_stored,
            a.applied,
            a.ignored
        ),
        (0, 1, 1, 2, 1, 0),
        "{a:?}"
    );
    // The listed torrent has its dict now, supplied by w1; the stored one is not rewritten.
    for (h, want) in [
        (&n, ("Backfill.Nostr.Film.2021.1080p", Some("w1"))),
        (&x, ("Stored.Title.Kept", None)),
    ] {
        let (title, by): (String, Option<String>) =
            sqlx::query_as("SELECT title, supplied_by FROM torrents WHERE infohash = $1")
                .bind(h.parse::<InfoHash>().unwrap())
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!((title.as_str(), by.as_deref()), want);
    }
    // Both probed and shown; their queue rows are gone.
    for h in [&n, &x] {
        assert_eq!(count(pool, PROBE_ROWS, parse(h)).await, 1, "{h}");
        assert!(queue_row(pool, h).await.is_none());
    }
    let d = detail(&base, &n).await;
    assert_eq!(d["probe"]["files"][0]["label"], "video.mkv", "{d}");
    assert_eq!(d["probe"]["files"][0]["index"], 0);
    // The dead hash waits for a retry; a second answer for it is ignored (lease consumed).
    assert_retry(pool, &dead, 1, "no_peers").await;
    assert_eq!(
        upload(&c1, vec![failure(&dead, "no_peers")]).await.ignored,
        1
    );
    // A backfill status never reaches dht_seen.
    let seen_dead = "SELECT count(*) FROM dht_seen WHERE infohash = $1";
    assert_eq!(count(pool, seen_dead, parse(&dead)).await, 0);

    // Nothing else is due.
    let l: ProbeLease = c1.post(PROBE_LEASE, &ask).await.unwrap();
    assert!(l.infohashes.is_empty(), "nothing due: {l:?}");

    // Progress in /api/v1/stats.
    let st = stats(&base).await;
    let pb = &st["probe_backfill"];
    assert_eq!(pb["retrying"], 1, "{pb}");
    assert_eq!(pb["remaining"], 1);
    assert_eq!(pb["probed"], 2);
    let w1 = worker_stats(&st, "w1");
    assert_eq!(w1["backfill_leased_total"], 3, "{w1}");
    assert_eq!(w1["backfill_probed_total"], 2);
    assert_eq!(w1["backfill_unprobed_total"], 1);
}

fn parse(h: &str) -> [u8; 20] {
    h.parse::<InfoHash>().unwrap().0
}

/// D119 (user decisions of 2026-11-03): adult torrents (category `porn`, or the adult signal on
/// the name) and a BEP 27 private one are queued, leased, fetched, stored with their probe and
/// shown in the detail; a blocked hash is still never queued, leased or stored.
#[tokio::test]
async fn adult_and_private_leases_are_probed_stored_and_shown() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_filling(&db.store).await;
    let c1 = client(&base, W1);
    const SIZE: u64 = INFO_SIZE;

    // porn: a dict, category porn; xxx: a dict whose name carries the adult signal.
    let porn_raw = info("Backfill.Porn.2024.1080p", "0");
    let porn = hex::encode(sha1(&porn_raw));
    let porn_files = [("Backfill.Porn.2024.1080p.mkv", SIZE)];
    dict_of(pool, sha1(&porn_raw), "Plain.Scene.2024", &porn_files).await;
    sqlx::query("UPDATE torrents SET category = 'porn' WHERE infohash = $1")
        .bind(InfoHash(sha1(&porn_raw)))
        .execute(pool)
        .await
        .unwrap();
    let xxx_raw = info("Studio.XXX.Backfill.2024.1080p", "0");
    let xxx = hex::encode(sha1(&xxx_raw));
    let xxx_files = [("Studio.XXX.Backfill.2024.1080p.mkv", SIZE)];
    dict_of(
        pool,
        sha1(&xxx_raw),
        "Studio.XXX.Backfill.2024.1080p",
        &xxx_files,
    )
    .await;
    // private: listed only, its info dict has `private = 1` ("private" sorts last).
    let mut private_raw = info("Backfill.Private.2024.1080p", "0");
    assert_eq!(private_raw.pop(), Some(b'e'));
    private_raw.extend_from_slice(b"7:privatei1ee");
    let private = hex::encode(sha1(&private_raw));
    let private_files = [("Backfill.Private.2024.1080p.mkv", SIZE)];
    listed(pool, 41, &private, "Backfill Private 2024", &private_files).await;
    // legacy: listed only, answered `private` by a worker older than D119.
    let legacy = ih(0x1e6a);
    listed(pool, 43, &legacy, "Backfill Legacy 2024", &[]).await;
    // blocked: a listed torrent whose hash is on the hard blocklist.
    let blocked = ih(0xb10c);
    listed(pool, 42, &blocked, "Backfill Blocked", &[]).await;
    block_hash(pool, &blocked).await;

    let want = sorted(vec![
        porn.clone(),
        xxx.clone(),
        private.clone(),
        legacy.clone(),
    ]);
    assert_eq!(
        lease_over_http(&c1, 4).await,
        want,
        "adult and private leased"
    );
    assert!(
        queue_row(pool, &blocked).await.is_none(),
        "blocked never queued"
    );

    let probe = |raw: &[u8]| with_probe(sha1(raw), raw, report(vec![mkv_file(0, SIZE)]));
    let blocked_raw = info("Backfill.Blocked.2024.1080p", "0");
    let a = upload(
        &c1,
        vec![
            probe(&porn_raw),
            probe(&xxx_raw),
            probe(&private_raw),
            probe(&blocked_raw),
            status(&legacy, DhtOutcome::Private),
        ],
    )
    .await;
    assert_eq!(
        (
            a.backfill_stored,
            a.not_new,
            a.probe_stored,
            a.ignored,
            a.applied
        ),
        (1, 2, 3, 1, 1),
        "{a:?}"
    );
    // An old worker's `private` answer is retried later (an updated worker probes it).
    assert_retry(pool, &legacy, 1, "private").await;
    for h in [&porn, &xxx, &private] {
        assert_eq!(count(pool, PROBE_ROWS, parse(h)).await, 1, "{h}");
        assert!(
            queue_row(pool, h).await.is_none(),
            "{h}: lease closed as probed"
        );
        let d = detail(&base, h).await;
        assert_eq!(d["probe"]["files"][0]["label"], "video.mkv", "{h}: {d}");
        assert_eq!(d["probe"]["files"][0]["index"], 0, "{h}: {d}");
    }
    assert_eq!(detail(&base, &porn).await["summary"]["category"], "porn");
    assert_eq!(count(pool, DICT_ROWS, parse(&private)).await, 1);
    // Nothing for the blocked hash, nor for the hash of the dict sent in its place.
    for h in [parse(&blocked), sha1(&blocked_raw)] {
        assert_eq!(count(pool, PROBE_ROWS, h).await, 0);
        assert_eq!(count(pool, DICT_ROWS, h).await, 0);
    }
}

/// Review of D118: a backfill dict must not bring back a torrent no default search shows (blocked
/// publisher, below the trust threshold), must keep the torrent's Nostr age (no new hit for `since`
/// or the saved-search poll), and is not a DHT discovery (its own counter, not the worker's
/// `stored_total`).
#[tokio::test]
async fn backfill_keeps_moderation_age_and_discovery_counts() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_filling(&db.store).await;
    let c1 = client(&base, W1);
    let old = NOW - 10_000_000;
    const SIZE: u64 = INFO_SIZE;

    // ok: shown (trust 50); late: shown at lease time, its publisher blocked before the upload;
    // spam: blocked publisher; low: below the threshold; trusted: low trust, trusted publisher.
    let ok_raw = info("Review.Okfilm.2020.1080p", "0");
    let ok = hex::encode(sha1(&ok_raw));
    let ok_files = [("Review.Okfilm.2020.1080p.mkv", SIZE)];
    listed_from(pool, 21, 21, 50, &ok, "Review Okfilm", old, &ok_files).await;
    let late_raw = info("Review.Latefilm.2020.1080p", "0");
    let late = hex::encode(sha1(&late_raw));
    let late_files = [("Review.Latefilm.2020.1080p.mkv", SIZE)];
    listed_from(pool, 22, 22, 50, &late, "Review Latefilm", old, &late_files).await;
    let spam = ih(0x5a);
    listed_from(pool, 23, 23, 50, &spam, "Review Spamfilm", old, &[]).await;
    block_publisher(pool, 23).await;
    let low = ih(0x5b);
    listed_from(pool, 24, 24, 5, &low, "Review Lowfilm", old, &[]).await;
    let trusted = ih(0x5c);
    listed_from(pool, 25, 25, 5, &trusted, "Review Trustedfilm", old, &[]).await;
    sqlx::query("INSERT INTO local_overrides (pubkey, action) VALUES (decode($1, 'hex'), 'trust')")
        .bind(hex64(25))
        .execute(pool)
        .await
        .unwrap();
    let first_seen = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT extract(epoch FROM first_seen_at)::int8 FROM torrents WHERE infohash = $1",
        )
        .bind(InfoHash(sha1(&ok_raw)))
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let born = first_seen().await;

    // Only shown torrents are queued.
    fill_pass(pool).await;
    for h in [&spam, &low] {
        assert!(queue_row(pool, h).await.is_none(), "{h} not queued");
    }
    for h in [&ok, &late, &trusted] {
        assert!(queue_row(pool, h).await.is_some(), "{h} queued");
    }
    // A row queued before its torrent was hidden leaves the queue at lease time.
    sqlx::query(
        "INSERT INTO probe_queue (torrent_id, rank)
         SELECT id, 5 FROM torrents WHERE infohash = $1",
    )
    .bind(low.parse::<InfoHash>().unwrap())
    .execute(pool)
    .await
    .unwrap();
    let want = sorted(vec![ok.clone(), late.clone(), trusted.clone()]);
    assert_eq!(lease_over_http(&c1, 3).await, want);
    assert!(
        queue_row(pool, &low).await.is_none(),
        "hidden: dropped from the queue"
    );

    // late's publisher is blocked while it is leased: its dict is not stored.
    block_publisher(pool, 22).await;
    deltas(pool).await;
    let probe = |raw: &[u8]| with_probe(sha1(raw), raw, report(vec![mkv_file(0, SIZE)]));
    let a = upload(&c1, vec![probe(&ok_raw), probe(&late_raw)]).await;
    assert_eq!(
        (a.stored, a.backfill_stored, a.probe_stored, a.applied),
        (0, 1, 1, 1),
        "{a:?}"
    );
    assert_eq!(count(pool, DICT_ROWS, parse(&late)).await, 0);
    assert!(
        queue_row(pool, &late).await.is_none(),
        "dropped, queued again once shown"
    );
    // Not a discovery: its own counter, not dht_torrents_added / dht_stored_*.
    let d = deltas(pool).await;
    assert_eq!(d.get("probe_backfill_dht_rows"), Some(&1), "{d:?}");
    assert_eq!(d.get("dht_torrents_added"), None, "{d:?}");
    assert_eq!(d.get("dht_stored_get_peers"), None, "{d:?}");

    let _ix = TestIndex::of(&db.store).await;
    for q in ["q=latefilm", "q=spamfilm", "q=lowfilm"] {
        assert!(search(&base, q).await.is_empty(), "{q}");
    }
    // ok keeps its Nostr age: the dict does not move it, so it is no new hit.
    assert_eq!(first_seen().await, born);
    assert_eq!(search(&base, "q=okfilm").await.len(), 1);
    let since = format!("q=okfilm&since={}", NOW - 1000);
    assert!(search(&base, &since).await.is_empty(), "not new");

    let st = stats(&base).await;
    let w1 = worker_stats(&st, "w1");
    assert_eq!(w1["stored_total"], 0, "{w1}");
}

/// Review of D118: a worker whose metadata limit is below the server's reports oversize for a
/// leased torrent; the lease is retried (for a worker with room), not closed for good.
#[tokio::test]
async fn small_worker_oversize_is_retried_not_closed() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_filling(&db.store).await;
    let c1 = client(&base, W1);
    let _: HelloResponse = c1
        .post(
            HELLO,
            &Hello {
                version: env!("CARGO_PKG_VERSION").into(),
                metadata_max: 1 << 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let big = ih(0xb16);
    listed(pool, 31, &big, "Big.Dict.Film", &[]).await;
    assert_eq!(lease_over_http(&c1, 1).await, [big.as_str()]);
    let a = upload(&c1, vec![status(&big, DhtOutcome::Oversize)]).await;
    assert_eq!(a.applied, 1);
    assert_retry(pool, &big, 1, "oversize").await;
}

/// D146: a worker the server has no hello for (it kept running through a server restart)
/// reports oversize; its limit is unknown, so the lease is retried, not closed for good.
#[tokio::test]
async fn oversize_without_hello_is_retried_not_closed() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_filling(&db.store).await;
    let c1 = client(&base, W1);
    let big = ih(0xb17);
    listed(pool, 32, &big, "Big.Dict.Film.Two", &[]).await;
    assert_eq!(lease_over_http(&c1, 1).await, [big.as_str()]);
    let a = upload(&c1, vec![status(&big, DhtOutcome::Oversize)]).await;
    assert_eq!(a.applied, 1);
    assert_retry(pool, &big, 1, "oversize").await;
}

/// A worker that dialled nobody for a leased hash reports `not_tried`: the lease is over and no
/// attempt is counted, however often, so it is never closed.
#[tokio::test]
async fn a_lease_not_tried_costs_no_attempt() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn_filling(&db.store).await;
    let c1 = client(&base, W1);
    let h = ih(0xb18);
    listed(pool, 33, &h, "Waiting.Film", &[]).await;
    for _ in 0..=MAX_ATTEMPTS {
        assert_eq!(lease_over_http(&c1, 1).await, [h.as_str()]);
        let a = upload(&c1, vec![failure(&h, "not_tried")]).await;
        assert_eq!(a.applied, 1);
        assert_retry(pool, &h, 0, outcome::NOT_TRIED).await;
        sqlx::query("UPDATE probe_queue SET due_at = now()")
            .execute(pool)
            .await
            .unwrap();
    }
}

/// One in-process worker with DHT discovery off and backfill on, on a fake DHT with three
/// loopback seeders: a Nostr-only torrent, a stored DHT one and a Nostr-only BEP 27 private
/// one (D119) are leased, looked up, fetched, probed and stored; the worker never samples and
/// never triages.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_backfills_without_discovering() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, bodies) = spawn_filling(&db.store).await;

    let mut net = Vec::new();
    let mut boot = Vec::new();
    for i in 0..6u8 {
        let ip = Ipv4Addr::new(127, 0, 71, 10 + i);
        let (d, _rx) = Dht::start(fake_cfg(ip, boot.clone())).await.unwrap();
        let a = SocketAddrV4::new(ip, d.local_ports()[0]);
        if boot.len() < 2 {
            boot.push(a);
        }
        net.push((d, a));
    }
    let seeder_ip = Ipv4Addr::new(127, 0, 72, 1);
    let kib = 1024u64;
    let from_nostr = Torrent::new(
        "x",
        vec![("Backfill.Nostr.2024.2160p.mkv", mkv(2_000_000))],
        256 * kib,
    );
    let from_dht = Torrent::new(
        "x",
        vec![("Backfill.Dht.2023.1080p.mkv", mkv(2_000_000))],
        256 * kib,
    );
    // D119: a BEP 27 private torrent ("private" sorts last in the dict) is probed too.
    let p = std::sync::Arc::try_unwrap(Torrent::new(
        "x",
        vec![("Backfill.Private.2024.1080p.mkv", mkv(2_000_000))],
        256 * kib,
    ))
    .ok()
    .unwrap();
    let mut p_info = p.info;
    assert_eq!(p_info.pop(), Some(b'e'));
    p_info.extend_from_slice(b"7:privatei1ee");
    let from_private = std::sync::Arc::new(Torrent {
        hash: sha1(&p_info),
        info: p_info,
        data: p.data,
        piece_len: p.piece_len,
    });
    let mut seeders = HashMap::new();
    for (name, t) in [
        ("nostr", &from_nostr),
        ("dht", &from_dht),
        ("private", &from_private),
    ] {
        seeders.insert(
            name,
            (
                t.hash,
                fs::start_at(seeder_ip, t.clone(), Opts::default()).await,
            ),
        );
    }
    let hex_of = |n: &str| hex::encode(seeders[n].0);
    let nostr_files = [("Backfill.Nostr.2024.2160p.mkv", 2_000_000)];
    listed(
        pool,
        21,
        &hex_of("nostr"),
        "Backfill Nostr 2024",
        &nostr_files,
    )
    .await;
    let private_files = [("Backfill.Private.2024.1080p.mkv", 2_000_000)];
    listed(
        pool,
        22,
        &hex_of("private"),
        "Backfill Private 2024",
        &private_files,
    )
    .await;
    dict_of(
        pool,
        seeders["dht"].0,
        "Backfill.Dht.2023.1080p.mkv",
        &[("Backfill.Dht.2023.1080p.mkv", 2_000_000)],
    )
    .await;
    let (client, _crx) = Dht::start(fake_cfg(seeder_ip, vec![net[0].1]))
        .await
        .unwrap();
    for (k, (h, sd)) in seeders.values().enumerate() {
        announce(&client, net[k % net.len()].1, *h, sd.addr.port()).await;
    }

    let mut o = opts(&base, W1, Some(worker_dht(vec![0])), None);
    o.discover = false;
    o.backfill = true;
    o.probe = Some(ProbeConfig {
        per_min: 6_000_000,
        parallel: 4,
        unchoke_wait: Duration::from_secs(2),
        stall: Duration::from_secs(2),
        session: Duration::from_secs(8),
        second_peer_after: Duration::from_millis(300),
        upload_linger: Duration::from_millis(300),
        ..ProbeConfig::default()
    });
    let dir = o.state_dir.clone();
    let (_tx, stop) = tokio::sync::watch::channel(false);
    let r = worker::run(o, stop, Some(Duration::from_secs(18)), {
        let all: Vec<SocketAddrV4> = net.iter().map(|(_, a)| *a).collect();
        let base = tweak(Ipv4Addr::new(127, 0, 73, 1), net[0].1);
        move |c: &mut magnetar_core::dht::EngineConfig| {
            base(c);
            c.bootstrap = all;
        }
    })
    .await
    .unwrap();
    client.shutdown().await;
    let rep = serde_json::to_string(&r).unwrap();
    assert!(r.error.is_none(), "{rep}");
    let dht = r.dht.as_ref().unwrap();
    assert!(!dht.discover);
    assert_eq!(dht.engine.sent_sample_infohashes, 0, "no sampling: {rep}");
    assert_eq!(dht.triaged, 0, "no triage");
    let b = dht.backfill.as_ref().expect("backfill stats");
    assert!(b.leased >= 3 && b.probed >= 3, "{rep}");
    for n in ["nostr", "dht", "private"] {
        assert_eq!(count(pool, PROBE_ROWS, seeders[n].0).await, 1, "{n}: {rep}");
        assert!(
            queue_row(pool, &hex_of(n)).await.is_none(),
            "{n} lease closed"
        );
        assert!(seeders[n].1.log().requests > 0);
    }
    let by: Option<String> =
        sqlx::query_scalar("SELECT supplied_by FROM torrents WHERE infohash = $1")
            .bind(InfoHash(seeders["nostr"].0))
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(by.as_deref(), Some("w1"));
    // On the wire: no triage request at all, the dicts went up on dht/results with probes.
    let bodies = bodies.lock().unwrap();
    assert!(bodies.iter().all(|(p, _)| p != TRIAGE), "a triage was sent");
    assert!(
        bodies
            .iter()
            .filter(|(p, _)| p == DHT_RESULTS)
            .flat_map(|(_, b)| serde_json::from_slice::<DhtResults>(b).unwrap().items)
            .any(|i| i.probe.is_some())
    );
    let _ = std::fs::remove_dir_all(dir);
}
