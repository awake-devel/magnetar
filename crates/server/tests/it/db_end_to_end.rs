//! One torrent through every part of the store (`common::test_db`): what one part writes, the
//! next one finds.

use std::sync::Arc;
use std::time::Duration;

use magnetar_core::dht::Via;
use magnetar_core::hash::Key32;
use magnetar_core::ingest::IngestOutcome::{self, Inserted, Rejected};
use magnetar_core::model::{Liveness, LivenessSource, Origin, OverrideAction, RawEvent, Rejection};
use magnetar_core::query::{SearchPage, SearchQuery};
use magnetar_server::db::enrich::drain;
use magnetar_server::db::feed::Feed;
use magnetar_server::db::jobs::{Ended, Jobs};
use magnetar_server::db::liveness::{Boost, Boosts, Checker, claim, record};
use magnetar_server::db::nostr::ingest::ingest_page;
use magnetar_server::db::persist::{End, FetchResult, persist};
use magnetar_server::db::probes::queue::{Fill, lease};
use magnetar_server::db::torrents::Supply;
use magnetar_server::db::{stats, user};
use magnetar_server::dht::screen::global_screen;
use magnetar_server::enrich::EnrichConfig;
use magnetar_server::search_index::source::Source;
use magnetar_server::search_index::{SearchIndex, apply_changes, build, search};
use nostr::prelude::Keys;
use sqlx::PgPool;
use tokio::sync::watch;

use crate::common::fixtures::*;
use crate::common::*;
use crate::db_enrich_imdb::Files;

const WORKER: &str = "eee";
const TTL: Duration = Duration::from_secs(900);
const MATRIX: u64 = 1;
const FARGO: u64 = 2;

struct Index {
    feed: Feed,
    idx: Arc<SearchIndex>,
    dir: std::path::PathBuf,
}

impl Drop for Index {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Index {
    /// Built before there is anything to find: all that it finds later came through the queue.
    async fn empty(feed: Feed) -> Self {
        let dir = std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>()));
        let idx = SearchIndex::open_for(&feed, dir.clone()).await.unwrap();
        build(&feed, &idx).await.unwrap();
        assert!(idx.is_ready() && idx.num_docs() == 0);
        Self { feed, idx, dir }
    }

    async fn page(&self, text: &str) -> SearchPage {
        while apply_changes(&self.feed, &self.idx).await.unwrap() > 0 {}
        assert!(!self.feed.has_pending(1).await.unwrap());
        let q = SearchQuery {
            text: text.into(),
            min_trust: Some(0),
            limit: 50,
            ..Default::default()
        };
        search(&self.feed, &self.idx, &q, 0, magnetar_core::now())
            .await
            .unwrap()
    }

    async fn found(&self, text: &str) -> Vec<String> {
        let page = self.page(text).await;
        page.hits.into_iter().map(|h| h.infohash).collect()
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

fn dict_of(n: u64, name: &str, files: &[(&str, u64)]) -> FetchResult {
    result(n, End::Dict(Box::new(fetched(n, name, files))))
}

fn event(k: &Keys, n: u64, title: &str) -> RawEvent {
    let tag = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let tags = vec![
        tag(&["title", title]),
        tag(&["x", &ih(n)]),
        tag(&["tracker", "udp://tracker.example.org:1337/announce"]),
        tag(&["i", "tcat:video,movie"]),
    ];
    signed(k, 2003, tags, "about it")
}

async fn publish(pool: &PgPool, e: RawEvent) -> IngestOutcome {
    ingest_page(pool, &[e], magnetar_core::now(), &|| ())
        .await
        .unwrap()[0]
}

fn answer(n: u64, seeders: u32, source: LivenessSource) -> Liveness {
    let by_dht = source == LivenessSource::Dht;
    Liveness {
        infohash: ih(n),
        seeders: (!by_dht).then_some(seeders),
        leechers: None,
        completed: None,
        dht_peers_est: by_dht.then_some(seeders),
        source,
        trackers_ok: u16::from(!by_dht),
        trackers_failed: 0,
        checked_at: 0,
        expires_at: 0,
    }
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn total(pool: &PgPool, metric: &str) -> i64 {
    sqlx::query_scalar("SELECT total FROM counters WHERE metric = $1")
        .bind(metric)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn from_the_dht_to_a_search_and_out_again() {
    let Some(db) = test_db().await else { return };
    let pools = db.pools().await;
    let (crawl, web) = (&pools.crawl, &pools.user);
    let index = Index::empty(Feed::new(pools.clone())).await;

    // A worker samples four hashes and fetches three; the server screens and stores two.
    let hashes = [MATRIX, FARGO, 3, 4].map(hash);
    let fresh = queue(crawl, Some(WORKER), Via::Sample, &hashes).await;
    assert_eq!(fresh.len(), 4);
    let screen = global_screen().expect("a block list");
    let results = [
        dict_of(
            MATRIX,
            "The.Matrix.1999.1080p.BluRay.x264-GRP",
            &[("matrix.mkv", 8 << 30), ("extras/whiterabbit.mkv", 1 << 20)],
        ),
        dict_of(
            FARGO,
            "Fargo.S05E01.1080p.WEB.h264-ETHEL",
            &[("fargo.mkv", 2 << 30)],
        ),
        dict_of(3, "Some.Zorblax.2024", &[("a.mkv", 1 << 30)]),
        result(4, End::Failed("no_peers")),
    ];
    let from = Supply {
        worker: Some(WORKER),
        ..Default::default()
    };
    let o = persist(crawl, &results, Some(&*screen), from)
        .await
        .unwrap();
    assert_eq!((o.stored, o.blocked, o.failed), (2, 1, 1));
    assert_eq!(index.found("matrix").await, [ih(MATRIX)]);
    assert_eq!(index.found("zorblax").await, [""; 0]);

    // A publisher lists one of them.
    let k = Keys::generate();
    let listed = event(&k, MATRIX, "Matrix Remaster 1999 1080p");
    assert_eq!(publish(crawl, listed).await, Inserted);
    assert_eq!(stats::torrent_count(web).await.unwrap(), 2, "the same one");
    let again = "SELECT count(*) FROM enrich_retry";
    assert!(count(crawl, again).await > 0, "to be matched by both names");

    // Somebody opens both, two hours later. The listing names a tracker, so the server, which has no
    // DHT, may check that one; the other is for the worker.
    minutes_pass(crawl, 120).await;
    sqlx::query("UPDATE liveness SET answered_at = answered_at - interval '2 hours'")
        .execute(crawl)
        .await
        .unwrap();
    let boosts = Boosts::default();
    boosts.add([MATRIX, FARGO].map(hash), Boost::Opened);
    assert_eq!(boosts.flush(crawl).await.unwrap(), 2);
    let server = Checker::server(false);
    let worker = Checker {
        name: WORKER,
        dht: true,
    };
    let due = claim(crawl, server, 10, TTL).await.unwrap();
    let of = |due: &[magnetar_server::db::liveness::Due]| -> Vec<_> {
        due.iter().map(|d| d.infohash).collect()
    };
    assert_eq!(of(&due), [hash(MATRIX)]);
    assert_eq!(due[0].trackers, ["udp://tracker.example.org:1337/announce"]);
    let due = claim(crawl, worker, 10, TTL).await.unwrap();
    assert_eq!(of(&due), [hash(FARGO)]);
    let r = [answer(MATRIX, 42, LivenessSource::Udp)];
    assert_eq!(record(crawl, server, &r).await.unwrap().accepted, 1);
    let r = [answer(FARGO, 7, LivenessSource::Dht)];
    assert_eq!(record(crawl, worker, &r).await.unwrap().accepted, 1);

    // The titles, from the IMDb files.
    let files = Files::new();
    files.import(&db).await.unwrap();
    age(crawl).await;
    let cfg = EnrichConfig {
        imdb: Some(files.cfg.clone()),
        refresh: Duration::from_secs(7 * 86_400),
        fuzzy: true,
    };
    let r = drain(crawl, &cfg).await.unwrap().expect("a dataset");
    assert!(r.checked >= 2);
    let left = "SELECT count(*) FROM enrich_retry WHERE matcher = 1";
    assert_eq!(count(crawl, left).await, 0);

    // The search has all of it.
    let page = index.page("remaster").await;
    let [hit] = &page.hits[..] else {
        panic!("{:?}", page.hits)
    };
    assert_eq!(hit.infohash, ih(MATRIX));
    assert_eq!((hit.origin, hit.publisher_count), (Origin::Both, 1));
    assert_eq!((hit.seeders, hit.dead), (Some(42), Some(false)));
    assert_eq!(hit.media_title.as_deref(), Some("The Matrix"));
    assert_eq!(index.found("whiterabbit").await, [ih(MATRIX)], "by a file");
    let fargo = &index.page("fargo").await.hits[0];
    assert_eq!(fargo.media_title.as_deref(), Some("Fargo"));
    assert_eq!(fargo.origin, Origin::Dht);

    // Both wait for a header probe, the one with more seeders first.
    let jobs = Jobs::new(crawl.clone(), watch::channel(false).1);
    let ended = jobs.run(&mut Fill::sized(100, 100)).await.unwrap();
    assert_eq!(ended, Ended::Finished);
    let leased = lease(crawl, WORKER, 10, TTL).await.unwrap().items;
    assert_eq!(leased, [MATRIX, FARGO].map(hash));

    stats::fold(crawl).await.unwrap();
    for (metric, n) in [
        ("dht_seen_sample", 4),
        ("dht_stored_sample", 2),
        ("dht_torrents_added", 2),
        ("liveness_checks", 2),
        ("torrents", 2),
    ] {
        assert_eq!(total(web, metric).await, n, "{metric}");
    }

    // Events with a name the block list refuses take both dicts away. Nobody lists one of the
    // torrents: it is gone. The other stays by its clean listing, without what the dict said.
    let bad = Keys::generate();
    for n in [MATRIX, FARGO] {
        let e = event(&bad, n, "Some Zorblax name");
        assert_eq!(publish(crawl, e).await, Rejected(Rejection::Blocked));
    }
    assert_eq!(index.found("fargo").await, [""; 0]);
    assert_eq!(index.found("whiterabbit").await, [""; 0]);
    assert_eq!(index.found("remaster").await, [ih(MATRIX)]);
    assert_eq!(count(crawl, "SELECT count(*) FROM probe_queue").await, 1);
    assert_eq!(stats::torrent_count(web).await.unwrap(), 1);
    // Neither source brings the hash back.
    assert!(
        queue(crawl, Some(WORKER), Via::Announce, &hashes[..3])
            .await
            .is_empty()
    );
    let o = persist(crawl, &results[1..2], Some(&*screen), from).await;
    assert_eq!(o.unwrap().stored, 0);
    let clean = event(&k, FARGO, "Fargo");
    assert_eq!(publish(crawl, clean).await, Rejected(Rejection::Blocked));

    // The owner blocks the publisher.
    let who: Key32 = k.public_key().to_hex().parse().unwrap();
    user::set_override(web, &who, Some(OverrideAction::Block))
        .await
        .unwrap();
    assert_eq!(index.found("remaster").await, [""; 0]);
    assert_eq!(index.found("").await, [""; 0]);
    assert_eq!(index.idx.num_docs(), 0);
}
