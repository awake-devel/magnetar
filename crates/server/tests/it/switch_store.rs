//! `PgStore` as its callers use it, on the schema of `magnetar_server::db`: the methods of
//! `core::store::Store`, the search with its feed, and the trust loop. What each statement does is
//! tested in the `db_*` modules; here: that the store hands the right thing to the right pool.

use std::sync::Arc;
use std::time::{Duration, Instant};

use magnetar_core::error::Error;
use magnetar_core::ingest::{IngestOutcome, PAGE_EVENTS, ingest_into};
use magnetar_core::model::{Cursor, OverrideAction, RawEvent, SavedSearch};
use magnetar_core::query::SearchQuery;
use magnetar_core::store::{Store, keys};
use magnetar_server::PgStore;
use magnetar_server::search_index::source::Source;
use magnetar_server::search_index::{self, Options, SearchIndex};
use nostr::prelude::*;
use serde_json::json;
use tokio::sync::watch;

use crate::common::fixtures::{checked, listing};
use crate::common::*;

fn sign(k: &Keys, kind: u16, at: i64, tags: &[&[&str]], content: &str) -> RawEvent {
    let tags: Vec<Tag> = (tags.iter())
        .map(|t| Tag::parse(t.iter().copied()).unwrap())
        .collect();
    let ev = EventBuilder::new(Kind::from(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(at as u64))
        .finalize(k)
        .unwrap();
    RawEvent::from_json(&ev.as_json()).unwrap()
}

fn tor(k: &Keys, at: i64, n: u64, title: &str) -> RawEvent {
    let x = ih(n);
    sign(k, 2003, at, &[&["title", title], &["x", &x]], "about it")
}

fn hex(k: &Keys) -> String {
    k.public_key().to_hex()
}

async fn until(what: &str, f: impl AsyncFn() -> bool) {
    let started = Instant::now();
    while !f().await {
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{what}: not in 15 s"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// More events than one transaction takes (`PAGE_EVENTS`): stored page by page, answered in their
/// order, and heard by the live subscribers in that order, once each.
#[tokio::test]
async fn a_long_batch_is_stored_page_by_page_and_heard_in_order() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let k = Keys::generate();
    let now = magnetar_core::now();
    let mut events: Vec<RawEvent> = (0..PAGE_EVENTS as u64 + 3)
        .map(|n| tor(&k, now - 5000 + n as i64, n + 1, &format!("Title {n}")))
        .collect();
    // One that is refused, in the first page, and one sent twice, across the pages.
    events[7].content.push('!');
    events.push(events[0].clone());
    let mut live = s.subscribe();

    let out = s.ingest_page(&events, now).await.unwrap();
    assert_eq!(out.len(), events.len());
    for (n, o) in out.iter().enumerate() {
        match n {
            7 => assert!(matches!(o, IngestOutcome::Rejected(_)), "{o:?}"),
            n if n == events.len() - 1 => assert_eq!(*o, IngestOutcome::Duplicate),
            _ => assert_eq!(*o, IngestOutcome::Inserted, "event {n}"),
        }
    }
    let mut heard = Vec::new();
    while let Ok(e) = live.try_recv() {
        heard.push(e.id);
    }
    let stored: Vec<String> = (events.iter().enumerate())
        .filter(|(n, _)| *n != 7 && *n != events.len() - 1)
        .map(|(_, e)| e.id.clone())
        .collect();
    assert_eq!(heard, stored);

    assert!(s.has_event(&events[0].id).await.unwrap());
    assert!(!s.has_event(&events[7].id).await.unwrap());
    assert!(!s.has_event("not hex").await.unwrap());
    let ids = [events[1].id.clone(), events[7].id.clone(), "zz".into()];
    let raw = s.get_raw_events(&ids).await.unwrap();
    assert_eq!(raw, [events[1].clone()]);
    assert_eq!(s.stats().await.unwrap().events, PAGE_EVENTS as u64 + 2);
    assert_eq!(s.publishers(10).await.unwrap(), [hex(&k)]);

    // Nothing new: nobody hears of it.
    let again = s.ingest_page(&events[..3], now).await.unwrap();
    assert_eq!(again, [IngestOutcome::Duplicate; 3]);
    assert!(live.try_recv().is_err());
}

/// The block lists are looked at where a page is stored: an event cannot get round them through
/// the methods that store one.
#[tokio::test]
async fn events_are_not_stored_one_by_one() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let k = Keys::generate();
    let ev = tor(&k, magnetar_core::now() - 10, 1, "A title");
    let e = ingest_into(&s, ev.clone(), magnetar_core::now()).await;
    assert!(matches!(e, Err(Error::Other(_))), "{e:?}");
    assert!(!s.has_event(&ev.id).await.unwrap());
    assert!(s.liveness_due(0, 10).await.is_err());
}

/// The owner as the API stores it (the text of the setting is JSON). A new one is a trust edit; a
/// follow list of the owner then makes every score stale.
#[tokio::test]
async fn the_owner_set_through_the_store_moves_the_graph() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let [root, friend] = [(); 2].map(|()| Keys::generate());
    let now = magnetar_core::now();
    let v = s.graph_version().await.unwrap();
    let as_api = json!(hex(&root)).to_string();
    s.set_setting(keys::TRUST_ROOT, &as_api).await.unwrap();
    assert_eq!(
        s.get_setting(keys::TRUST_ROOT).await.unwrap(),
        Some(as_api.clone())
    );
    assert_eq!(s.graph_version().await.unwrap(), v + 1);
    assert!(s.take_trust_edit(), "a new owner is a trust edit");
    s.set_setting(keys::TRUST_ROOT, &as_api).await.unwrap();
    s.set_setting(keys::TRUST_THRESHOLD, "35").await.unwrap();
    assert!(!s.take_trust_edit(), "the same owner, another setting");
    assert_eq!(s.graph_version().await.unwrap(), v + 1);

    let p = [["p", &hex(&friend)]];
    let follows = sign(&root, 3, now - 100, &[&p[0]], "");
    let out = s.ingest_page(&[follows], now).await.unwrap();
    assert_eq!(out, [IngestOutcome::Inserted]);
    assert_eq!(s.follows_of(&hex(&root)).await.unwrap(), [hex(&friend)]);
    assert_eq!(
        s.graph_version().await.unwrap(),
        v + 2,
        "the owner's follows changed"
    );
    // Somebody else's list changes nothing.
    let other = sign(&friend, 3, now - 100, &[&p[0]], "");
    s.ingest_page(&[other], now).await.unwrap();
    assert_eq!(s.graph_version().await.unwrap(), v + 2);
    assert_eq!(s.bump_graph_version().await.unwrap(), v + 3);
}

#[tokio::test]
async fn relays_cursors_and_what_the_owner_keeps() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    // Several at once; the owner's choice wins, a known relay keeps its source otherwise.
    let found = [
        ("wss://a.example", "hint"),
        ("wss://b.example", "nip65"),
        ("wss://a.example", "manual"),
    ];
    s.upsert_relays(&found).await.unwrap();
    s.upsert_relay("wss://b.example", "seed").await.unwrap();
    s.upsert_relays(&[]).await.unwrap();
    let source = async |url: &str| {
        let all = s.list_relays().await.unwrap();
        all.into_iter().find(|r| r.url == url).unwrap()
    };
    assert_eq!(source("wss://a.example").await.source, "manual");
    assert_eq!(source("wss://b.example").await.source, "nip65");

    let a = "wss://a.example";
    s.record_relay_result(a, false, Some("refused"), 0, NOW)
        .await
        .unwrap();
    let r = source(a).await;
    assert_eq!((r.consecutive_failures, r.last_ok), (1, None));
    assert_eq!(r.last_err.as_deref(), Some("refused"));
    assert!(r.next_try_at > NOW);
    s.record_relay_result(a, true, None, 12, NOW + 1)
        .await
        .unwrap();
    s.record_relay_torrents(a, 5).await.unwrap();
    s.set_relay_enabled(a, false).await.unwrap();
    s.set_relay_supports_neg(a, true).await.unwrap();
    let r = source(a).await;
    assert_eq!((r.consecutive_failures, r.events_found), (0, 12));
    assert_eq!((r.last_ok, r.enabled), (Some(NOW + 1), false));

    assert_eq!(s.get_cursor(a, 2003).await.unwrap(), None);
    let c = Cursor {
        relay: a.into(),
        kind: 2003,
        newest_seen: Some(NOW),
        backfill_until: None,
        backfill_done: false,
        sweep: None,
    };
    s.put_cursor(&c).await.unwrap();
    assert_eq!(s.get_cursor(a, 2003).await.unwrap(), Some(c));

    // Saved searches and overrides: the errors a caller relies on.
    let mut search = SavedSearch {
        name: "dune".into(),
        ..Default::default()
    };
    search.id = s.put_saved_search(&search).await.unwrap();
    assert_eq!(s.list_saved_searches().await.unwrap(), [search.clone()]);
    let lost = SavedSearch {
        id: search.id + 99,
        ..search.clone()
    };
    let e = s.put_saved_search(&lost).await.unwrap_err();
    assert_eq!(
        e.to_string(),
        Error::Invalid(format!("no saved search with id {}", lost.id)).to_string()
    );
    let edited = s.edit_saved_search(search.id, "arrakis", &search.query, true, false);
    assert_eq!(edited.await.unwrap().unwrap().name, "arrakis");
    s.delete_saved_search(search.id).await.unwrap();
    assert!(s.list_saved_searches().await.unwrap().is_empty());

    assert!(s.set_override("garbage", None).await.is_err());
    assert!(!s.take_trust_edit());
    s.set_override(&hex64(5), Some(OverrideAction::Block))
        .await
        .unwrap();
    assert_eq!(
        s.overrides().await.unwrap(),
        [(hex64(5), OverrideAction::Block)]
    );
    assert!(s.take_trust_edit(), "an override is a trust edit");
}

/// The page of a torrent and a search read the same torrent, found through `torrents.id`.
#[tokio::test]
async fn a_torrent_is_found_and_shown() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let pool = &s.pools().crawl;
    let t = torrent(1, 2, NOW - 50, 3, "Some.Film.2023.1080p").files(&[("film.mkv", 7 << 30)]);
    let id = listing(pool, t).await.torrent_id;
    listing(pool, torrent(4, 2, NOW - 40, 5, "Another.Thing")).await;
    checked(pool, id, 12).await;
    let now = magnetar_core::now();

    let index = TestIndex::of(&s).await;
    let q = SearchQuery {
        text: "film".into(),
        min_trust: Some(0),
        ..Default::default()
    };
    let page = index.search(&q, now).await.unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(
        (page.hits[0].infohash.as_str(), page.hits[0].seeders),
        (ih(3).as_str(), Some(12))
    );
    assert!(s.search_covers_all() && s.index_ready());
    let status = s.search_index_status().await.unwrap();
    assert_eq!((status.docs, status.pending), (2, 0));
    let facets = s.facets(&q, "category", 5).await.unwrap().unwrap();
    assert_eq!(facets.total, 1);

    let d = s.torrent_detail(&ih(3), now).await.unwrap().unwrap();
    assert_eq!(d.summary.infohash, ih(3));
    assert_eq!(d.files.len(), 1);
    assert_eq!(d.liveness.as_ref().unwrap().seeders, Some(12));
    assert_eq!(s.get_liveness(&ih(3)).await.unwrap(), d.liveness);
    let trackers = s.trackers_for(&ih(3)).await.unwrap().unwrap();
    assert_eq!(trackers, ["udp://tracker.opentrackr.org:1337/announce"]);
    assert_eq!(s.media_releases(1, &q, now).await.unwrap(), None);

    // Unknown, and not an infohash at all.
    for unknown in [ih(99), "nonsense".to_string()] {
        assert_eq!(s.torrent_detail(&unknown, now).await.unwrap(), None);
        assert_eq!(s.get_liveness(&unknown).await.unwrap(), None);
        assert_eq!(s.trackers_for(&unknown).await.unwrap(), None);
    }
    assert!(s.ping().await);
}

/// An index that commits once an hour, with its loop: what shows sooner was woken.
struct Hourly {
    idx: Arc<SearchIndex>,
    dir: std::path::PathBuf,
    stop: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Hourly {
    /// One torrent of publisher 2, in the index, and nothing queued.
    async fn start(s: &Arc<PgStore>) -> Self {
        listing(&s.pools().crawl, torrent(1, 2, NOW - 1000, 1, "release 1")).await;
        let dir = std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>()));
        let options = Options {
            commit_every: Duration::from_secs(3600),
            ..Default::default()
        };
        let idx = SearchIndex::open_with(s.feed(), dir.clone(), options)
            .await
            .unwrap();
        s.attach_search_index(idx.clone());
        let (stop, rx) = watch::channel(false);
        let index_loop = search_index::index_loop(s.feed().clone(), idx.clone(), rx);
        let task = Some(tokio::spawn(index_loop));
        until("first build", async || idx.is_ready()).await;
        // A pass follows the build: once nothing is queued, the next one is an hour away.
        idx.wake();
        until("first pass", async || {
            !s.feed().has_pending(1).await.unwrap()
        })
        .await;
        Self {
            idx,
            dir,
            stop,
            task,
        }
    }

    async fn stop(mut self) {
        self.stop.send(true).unwrap();
        self.task.take().unwrap().await.unwrap();
    }
}

impl Drop for Hourly {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn everything() -> SearchQuery {
    SearchQuery {
        min_trust: Some(0),
        descending: true,
        ..Default::default()
    }
}

/// Trust follows an edit in two steps: the daemon computes the scores, then search shows them.
#[tokio::test]
async fn a_trust_edit_shows_when_the_scores_are_computed() {
    let Some(db) = test_db().await else { return };
    let s = Arc::new(db.serve_store().await);
    let l = Hourly::start(&s).await;
    assert!(l.idx.is_ready());
    s.set_override(&hex64(2), Some(OverrideAction::Trust))
        .await
        .unwrap();
    until("edit", async || !s.feed().has_pending(1).await.unwrap()).await;
    let trust = async || s.search(&everything(), NOW).await.unwrap().hits[0].trust;
    assert_eq!(trust().await, 0);
    let (stop, rx) = watch::channel(false);
    let daemon = tokio::spawn(magnetar_server::daemons::trust_loop(s.clone(), rx));
    until("trust", async || trust().await == 100).await;
    stop.send(true).unwrap();
    daemon.await.unwrap();
    // Scores that move without an edit wait for the regular commit.
    assert!(!s.take_trust_edit());
    l.stop().await;
}

/// The same for a new trust root, which queues no torrent itself: only the daemon wakes the index.
#[tokio::test]
async fn a_new_trust_root_shows_when_the_scores_are_computed() {
    let Some(db) = test_db().await else { return };
    let s = Arc::new(db.serve_store().await);
    let l = Hourly::start(&s).await;
    let trust = async || s.search(&everything(), NOW).await.unwrap().hits[0].trust;
    assert_eq!(trust().await, 0);
    s.set_setting(keys::TRUST_ROOT, &json!(hex64(2)).to_string())
        .await
        .unwrap();
    let (stop, rx) = watch::channel(false);
    let daemon = tokio::spawn(magnetar_server::daemons::trust_loop(s.clone(), rx));
    until("trust", async || trust().await > 0).await;
    stop.send(true).unwrap();
    daemon.await.unwrap();
    l.stop().await;
}

/// A stop between a score and the listings that carry it: the next start of the trust loop brings
/// them up to it, before it computes anything.
#[tokio::test]
async fn the_trust_loop_finishes_a_score_left_half_written() {
    let Some(db) = test_db().await else { return };
    let s = Arc::new(db.serve_store().await);
    let pool = s.pools().crawl.clone();
    let l = listing(&pool, torrent(1, 2, NOW - 1000, 1, "release 1")).await;
    sqlx::query(
        "INSERT INTO trust_cache (pubkey, score, factors, computed_at, graph_version, listings_done)
         VALUES ($1, 77, '[]', now(), (SELECT num FROM app_state WHERE key = 'graph_version'),
                 false)",
    )
    .bind(hex64(2).parse::<magnetar_core::hash::Key32>().unwrap())
    .execute(&pool)
    .await
    .unwrap();
    let trust = async || {
        sqlx::query_scalar::<_, i16>("SELECT trust FROM listings WHERE id = $1")
            .bind(l.listing_id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(trust().await, 0);
    let (stop, rx) = watch::channel(false);
    let daemon = tokio::spawn(magnetar_server::daemons::trust_loop(s.clone(), rx));
    until("the listing", async || trust().await != 0).await;
    stop.send(true).unwrap();
    daemon.await.unwrap();
}
