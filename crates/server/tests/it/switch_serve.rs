//! The loops of `serve` on the schema of `magnetar_server::db`, each run as `serve` starts it.
//! `serve` as a process is in `cli`.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use magnetar_core::api::CrawlerStatus;
use magnetar_core::model::{RawEvent, SavedSearch};
use magnetar_core::query::SearchQuery;
use magnetar_core::store::{Store, keys};
use magnetar_server::config::{Cli, Config};
use magnetar_server::daemons::crawl_pass;
use magnetar_server::liveness::liveness_loop;
use nostr::prelude::*;
use sqlx::PgPool;
use tokio::sync::watch;

use crate::common::*;
use crate::fake_relay::{Behaviour, FakeRelay};
use crate::switch_api::{checker, fake_tracker, listed_on};

/// The settings of a `serve` on this database.
fn config(db: &TestDb, more: &[&str]) -> Arc<Config> {
    let url = db.scoped_url();
    let mut args = vec!["magnetar-server", "--database-url", &url];
    args.extend(more);
    args.push("serve");
    Arc::new(Cli::try_parse_from(args).unwrap().config)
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

async fn num(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// The seed-check loop at its start: the history gets its partitions, the torrents that are due
/// are scraped and stored, and a stop ends it.
#[tokio::test]
async fn the_seed_check_loop_checks_what_is_due() {
    let Some(db) = test_db().await else { return };
    let s = Arc::new(db.serve_store().await);
    let (tracker, scrapes) = fake_tracker().await;
    for n in 1..=3 {
        listed_on(&s, n, &tracker).await;
    }
    let svc = Arc::new(checker(true));
    let (stop, rx) = watch::channel(false);
    let cfg = config(&db, &[]);
    let task = tokio::spawn(liveness_loop(s.clone(), svc.clone(), cfg, rx));
    until("the batch", async || {
        s.get_liveness(&ih(3)).await.unwrap().is_some()
    })
    .await;
    for n in 1..=3u32 {
        let l = s.get_liveness(&ih(u64::from(n))).await.unwrap().unwrap();
        assert_eq!(l.seeders, Some(n));
    }
    assert_eq!(
        scrapes.load(Ordering::SeqCst),
        1,
        "one packet for the batch"
    );
    let stats = svc.stats(&s).await.unwrap();
    assert!(stats.enabled);
    assert_eq!(stats.last_batch.map(|b| b.alive), Some(3));
    stop.send(true).unwrap();
    task.await.unwrap();
}

/// MAGNETAR_LIVENESS_LOCAL=false, and the same for the setting `liveness.enabled`: the server asks
/// no tracker itself, and everything else of the loop goes on: a saved search still puts its
/// torrents first, for the workers.
#[tokio::test]
async fn without_its_own_checks_the_loop_still_keeps_house() {
    let Some(db) = test_db().await else { return };
    let s = Arc::new(db.serve_store().await);
    let pool = s.pools().crawl.clone();
    let (tracker, scrapes) = fake_tracker().await;
    let id = listed_on(&s, 1, &tracker).await;
    let _ix = TestIndex::of(&s).await;
    let search = SavedSearch {
        name: "all".into(),
        query: SearchQuery {
            min_trust: Some(0),
            ..Default::default()
        },
        ..Default::default()
    };
    s.put_saved_search(&search).await.unwrap();
    sqlx::query(
        "INSERT INTO liveness_leases (worker, leased_at, expires_at, torrent_ids)
         VALUES ('gone', now() - interval '3 hours', now() - interval '2 hours', '{1}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let lane = async || {
        sqlx::query_scalar::<_, i16>("SELECT lane FROM liveness WHERE torrent_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let first = lane().await;

    let svc = Arc::new(checker(false));
    assert!(!svc.own_checks(&s).await);
    let (stop, rx) = watch::channel(false);
    let cfg = config(&db, &["--liveness-interval-secs", "5"]);
    let task = tokio::spawn(liveness_loop(s.clone(), svc.clone(), cfg.clone(), rx));
    until("old leases", async || {
        num(&pool, "SELECT count(*) FROM liveness_leases").await == 0
    })
    .await;
    until("the boost", async || lane().await != first).await;
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(scrapes.load(Ordering::SeqCst), 0);
    assert!(s.get_liveness(&ih(1)).await.unwrap().is_none());
    assert!(!svc.stats(&s).await.unwrap().enabled);

    // The setting of the database does the same on a server that may check.
    let svc = Arc::new(checker(true));
    assert!(svc.own_checks(&s).await);
    s.set_setting(keys::LIVENESS_ENABLED, "false")
        .await
        .unwrap();
    assert!(!svc.own_checks(&s).await);
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(liveness_loop(s.clone(), svc.clone(), cfg, rx));
    tokio::time::sleep(Duration::from_millis(700)).await;
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(scrapes.load(Ordering::SeqCst), 0);
    s.set_setting(keys::LIVENESS_ENABLED, "true").await.unwrap();
    assert!(svc.own_checks(&s).await);
}

/// A signed event of a given time.
fn event(keys: &Keys, kind: u16, at: i64, tags: &[&[&str]]) -> RawEvent {
    let tags = tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap());
    let ev = EventBuilder::new(Kind::from(kind), "")
        .tags(tags)
        .custom_created_at(Timestamp::from(at as u64))
        .finalize(keys)
        .unwrap();
    RawEvent::from_json(&ev.as_json()).unwrap()
}

/// A pass of the relay crawl as `serve` makes it, over a relay on this machine: its events are
/// stored by the page, with the cursor (which refers to the row of the relay), the health of the
/// relay and the counter of new events. A second pass finds nothing new and changes none of it.
#[tokio::test]
async fn a_relay_crawl_stores_events_cursors_and_health() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let pool = &s.pools().crawl;
    let keys = Keys::generate();
    let t0 = magnetar_core::now() - 1000;
    let mut events: Vec<RawEvent> = (0..5u64)
        .map(|n| {
            let title = format!("Some.Film.{n}.1080p");
            let tags: [&[&str]; 3] = [
                &["title", &title],
                &["x", &ih(n + 1)],
                &["file", "film.mkv", "1000"],
            ];
            event(&keys, 2003, t0 - n as i64, &tags)
        })
        .collect();
    let on = events[0].id.clone();
    events.push(event(&keys, 2004, t0 + 10, &[&["e", &on, "", "root"]]));
    // Two events in an answer: the history takes several pages.
    let behaviour = Behaviour {
        page_clamp: 2,
        ..Behaviour::default()
    };
    let relay = FakeRelay::start(events, behaviour).await;
    let cfg = config(
        &db,
        &["--seed-relays", &relay.url, "--crawl-max-relays", "1"],
    );
    let status = Mutex::new(CrawlerStatus::default());
    let budget = Duration::from_secs(30);
    // `metadata` false: no indexer is asked.
    let pass = async || crawl_pass(&s, &cfg, &status, budget, false).await.unwrap();

    let r = pass().await;
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!((r.relays_tried, r.relays_ok, r.inserted), (1, 1, 6));
    assert_eq!(num(pool, "SELECT count(*) FROM events").await, 6);
    assert_eq!(num(pool, "SELECT count(*) FROM listings").await, 5);
    assert_eq!(num(pool, "SELECT count(*) FROM comments").await, 1);
    let cursor = s.get_cursor(&relay.url, 2003).await.unwrap().unwrap();
    assert_eq!((cursor.newest_seen, cursor.backfill_done), (Some(t0), true));
    let health = async || {
        let all = s.list_relays().await.unwrap();
        assert_eq!(all.len(), 1, "{all:?}");
        all.into_iter().next().unwrap()
    };
    let h = health().await;
    assert_eq!(
        (h.url.as_str(), h.source.as_str()),
        (relay.url.as_str(), "seed")
    );
    assert_eq!((h.events_found, h.consecutive_failures), (6, 0));
    assert!(h.last_ok.is_some());
    let torrents_found = "SELECT torrents_found FROM relays";
    assert_eq!(num(pool, torrents_found).await, 5);
    let counted =
        "SELECT coalesce(sum(n), 0)::int8 FROM counter_deltas WHERE metric = 'crawl_events'";
    assert_eq!(num(pool, counted).await, 6);

    let r = pass().await;
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!((r.relays_ok, r.inserted), (1, 0));
    assert!(r.duplicates > 0);
    assert_eq!(num(pool, "SELECT count(*) FROM events").await, 6);
    assert_eq!(num(pool, counted).await, 6);
    assert_eq!(
        s.get_cursor(&relay.url, 2003).await.unwrap().unwrap(),
        cursor
    );
    assert_eq!(health().await.events_found, 6);
    let st = status.lock().unwrap();
    assert_eq!((st.passes, st.running), (2, false));
    assert_eq!(st.last_error, None);
}
