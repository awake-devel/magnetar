//! `magnetar_server::db::nostr` (`common::test_db`).

use std::collections::{BTreeSet, HashMap};

use crate::common::fixtures::*;
use crate::common::*;
use crate::db_torrents::{attrs, queued, whole};

use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::ingest::IngestOutcome;
use magnetar_core::model::*;
use magnetar_core::now;
use magnetar_core::pow::effective_pow;
use magnetar_core::trust::pow_bonus;
use magnetar_server::db::jobs::{follow, passed};
use magnetar_server::db::nostr::detail::{torrent_detail, trackers_of};
use magnetar_server::db::nostr::ingest::ingest_page;
use magnetar_server::db::nostr::trust::*;
use magnetar_server::db::nostr::*;
use magnetar_server::db::pools::repeat_on_deadlock;
use magnetar_server::db::stats::Publishers;
use magnetar_server::db::torrents::{Supply, insert_dicts};
use magnetar_server::db::user::{bump_graph_version, graph_version};
use magnetar_server::filter::Filter;
use nostr::event::FinalizeEvent;
use nostr::prelude::{EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::json;
use sqlx::types::Json;
use sqlx::{AssertSqlSafe, PgPool};

use IngestOutcome::{Duplicate, Inserted, Rejected};

const FILM: &str = "Some.Film.2020.1080p.BluRay.x264-GRP";
const MKV: &[(&str, u64)] = &[("film.mkv", 1_500_000_000), ("film.fr.srt", 1000)];

// --- Events ---

fn sign(k: &Keys, kind: u16, at: i64, tags: &[&[&str]], content: &str) -> RawEvent {
    let tags = tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap());
    let ev = EventBuilder::new(Kind::from_u16(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(at as u64))
        .finalize(k)
        .unwrap();
    RawEvent::from_json(&ev.as_json()).unwrap()
}

/// A signed torrent event for the infohash `n`, with a tracker.
fn tor(k: &Keys, at: i64, n: u64, title: &str, more: &[&[&str]]) -> RawEvent {
    let x = ih(n);
    let mut tags: Vec<&[&str]> = vec![];
    let title = ["title", title];
    let x = ["x", x.as_str()];
    tags.push(&title);
    tags.push(&x);
    tags.push(&["tracker", "udp://tracker.example.org:1337/announce"]);
    tags.extend(more);
    sign(k, 2003, at, &tags, "about it")
}

/// One in 512 ids has enough zero bits for a point of trust: take the first that has not.
fn no_work(event: impl Fn(u32) -> RawEvent) -> RawEvent {
    let worth = |e: &RawEvent| pow_bonus(effective_pow(&e.id, &e.tags).0);
    (0..).map(event).find(|e| worth(e) == 0).unwrap()
}

fn note(k: &Keys, at: i64, on: &RawEvent) -> RawEvent {
    sign(k, 2004, at, &[&["e", &on.id]], "thanks")
}

fn follows(k: &Keys, at: i64, whom: &[&Keys]) -> RawEvent {
    let keys: Vec<String> = whom.iter().map(|k| key(k).to_string()).collect();
    let tags: Vec<[&str; 2]> = keys.iter().map(|k| ["p", k.as_str()]).collect();
    let tags: Vec<&[&str]> = tags.iter().map(|t| &t[..]).collect();
    sign(k, 3, at, &tags, "")
}

fn key(k: &Keys) -> Key32 {
    k.public_key().to_hex().parse().unwrap()
}

fn id(e: &RawEvent) -> Key32 {
    e.id.parse().unwrap()
}

async fn page(pool: &PgPool, events: &[RawEvent]) -> Vec<IngestOutcome> {
    ingest_page(pool, events, now(), &|| ()).await.unwrap()
}

async fn one(pool: &PgPool, ev: &RawEvent) -> IngestOutcome {
    page(pool, std::slice::from_ref(ev)).await[0]
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {sql}")))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn torrent_id(pool: &PgPool, n: u64) -> i64 {
    sqlx::query_scalar("SELECT id FROM torrents WHERE infohash = $1")
        .bind(hash(n))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every event with all that belongs to it: no head without its event, no listing without its event.
async fn consistent(pool: &PgPool) {
    whole(pool).await;
    let torrents = "events e WHERE kind = 2003 AND NOT EXISTS
        (SELECT 1 FROM listings l WHERE l.event_id = e.id)";
    assert_eq!(count(pool, torrents).await, 0);
    let heads = "events e FULL JOIN replaceable_heads h ON h.event_id = e.id
        WHERE (e.kind IN (0, 3, 10000, 10002, 30007) OR e.id IS NULL)
          AND (e.id IS NULL OR h.event_id IS NULL)";
    assert_eq!(count(pool, heads).await, 0);
}

// ---------------------------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------------------------

/// ING-1: a page is one transaction, and gives each event the same end as one event at a time would.
#[tokio::test]
async fn a_page_stores_every_kind() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (a, b) = (Keys::generate(), Keys::generate());
    let t = now() - 1000;
    let film = tor(
        &a,
        t,
        1,
        FILM,
        &[
            &["file", "film.mkv", "1500000000"],
            &["file", "film.fr.srt", "1000"],
            &["i", "tcat:video,movie"],
            &["i", "imdb:tt0133093"],
            &["t", "movie"],
            &["t", "hd"],
        ],
    );
    let same = tor(&b, t - 5, 1, "Other.Name.720p", &[]);
    let other = tor(
        &b,
        t - 6,
        2,
        "Third",
        &[&["proxy", "web", "https://a.example/1"]],
    );
    let mut broken = tor(&a, t - 7, 3, "Broken", &[]);
    broken.content.push('!');
    let events = [
        note(&b, t + 1, &film),
        film.clone(),
        same.clone(),
        other.clone(),
        broken,
        sign(&a, 1, t, &[], "a note"),
        note(&b, t, &sign(&a, 2003, t, &[], "")),
        sign(&b, 1984, t, &[&["p", &key(&a).to_string(), "spam"]], ""),
        sign(&a, 0, t, &[], r#"{"name":"alice"}"#),
        follows(&a, t, &[&b]),
        sign(&a, 10000, t, &[&["p", &key(&b).to_string()]], ""),
        sign(&a, 10002, t, &[&["r", "wss://nos.lol"]], ""),
        film.clone(),
    ];
    let want = [
        Inserted,
        Inserted,
        Inserted,
        Inserted,
        Rejected(Rejection::BadId),
        Rejected(Rejection::UnsupportedKind),
        Rejected(Rejection::OrphanComment),
        Inserted,
        Inserted,
        Inserted,
        Inserted,
        Inserted,
        Duplicate,
    ];
    assert_eq!(page(pool, &events).await, want);
    let transactions = "(SELECT xmin::text FROM events UNION SELECT xmin::text FROM listings
                         UNION SELECT xmin::text FROM torrents) x";
    assert_eq!(count(pool, transactions).await, 1);
    assert_eq!(count(pool, "events").await, 9);

    type Row = (
        i64,
        i64,
        String,
        String,
        Vec<String>,
        Vec<String>,
        Vec<String>,
        Json<Vec<(String, String)>>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT torrent_id, created_unix, title, category, category_path, hashtags, trackers,
                external_ids FROM listings ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let film_id = torrent_id(pool, 1).await;
    assert_eq!(
        rows.iter().map(|r| r.0 == film_id).collect::<Vec<_>>(),
        [true, true, false]
    );
    let r = &rows[0];
    let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!((r.1, r.2.as_str(), r.3.as_str()), (t, FILM, "video"));
    assert_eq!(r.4, s(&["video", "movie"]));
    assert_eq!(r.5, s(&["movie", "hd"]));
    assert_eq!(r.6, s(&["udp://tracker.example.org:1337/announce"]));
    let ids = [("tcat", "video,movie"), ("imdb", "tt0133093")];
    assert_eq!(r.7.0, ids.map(|(k, v)| (k.to_string(), v.to_string())));
    // The first event of the page names the torrent; the oldest one dates it.
    assert_eq!(
        attrs(pool, film_id).await.resolution.as_deref(),
        Some("1080p")
    );
    let first: i64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM first_seen_at)::bigint FROM torrents WHERE id = $1",
    )
    .bind(film_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(first, t - 5);
    assert_eq!(
        file_lists(pool, film_id).await,
        [(1, s(&["film.mkv", "film.fr.srt"]))]
    );

    assert_eq!(follows_of(pool, &key(&a)).await.unwrap(), [key(&b)]);
    assert_eq!(
        mutes_by(pool, &[key(&a)]).await.unwrap(),
        [(key(&a), key(&b))]
    );
    assert_eq!(
        reports_by(pool, &[key(&b)]).await.unwrap(),
        [(key(&b), key(&a), "spam".to_string())]
    );
    assert_eq!(
        relay_lists_for(pool, &[key(&a), key(&b)]).await.unwrap(),
        [(key(&a), "wss://nos.lol".to_string(), true, true)]
    );
    assert_eq!(
        comment_authors_on(pool, &key(&a), &[key(&a), key(&b)])
            .await
            .unwrap(),
        [key(&b)]
    );
    assert!(
        comment_authors_on(pool, &key(&b), &[key(&b)])
            .await
            .unwrap()
            .is_empty()
    );
    let ranked = Publishers::default();
    assert_eq!(ranked.top(pool, 10).await.unwrap(), [key(&b), key(&a)]);
    assert_eq!(ranked.top(pool, 1).await.unwrap().len(), 1);
    let name: String = sqlx::query_scalar("SELECT name FROM profiles")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(name, "alice");
    assert_eq!(
        raw_events(pool, &[id(&other), id(&film), Key32([9; 32])])
            .await
            .unwrap(),
        [film.clone(), other]
    );
    consistent(pool).await;

    // Again: what was stored is not even looked at, not its signature either.
    deltas(pool).await;
    let mut forged = film;
    forged.sig = "0".repeat(128);
    let mut again = events.to_vec();
    again[1] = forged;
    let mut want = want;
    want.iter_mut()
        .filter(|o| **o == Inserted)
        .for_each(|o| *o = Duplicate);
    assert_eq!(page(pool, &again).await, want);
    assert!(deltas(pool).await.is_empty());
    assert!(page(pool, &[]).await.is_empty());
}

/// Real events from relays: those with a v1 infohash are all stored, in one page.
#[tokio::test]
async fn the_fixtures_of_real_relays() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut events = fixture_events("kind2003_sample.jsonl");
    events.extend(fixture_events("kind2004_sample.jsonl"));
    let out = page(pool, &events).await;
    assert_eq!(out.iter().filter(|o| **o == Inserted).count(), 51);
    for (e, o) in events.iter().zip(&out) {
        if *o == Inserted {
            assert_eq!(
                raw_events(pool, &[id(e)]).await.unwrap(),
                std::slice::from_ref(e)
            );
        }
    }
    consistent(pool).await;
}

/// D110: what Postgres refuses does not stop the rest of the page, and is not asked for again.
#[tokio::test]
async fn a_refused_event_does_not_stop_the_page() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    sqlx::query("ALTER TABLE listings ADD CONSTRAINT no_bad CHECK (title <> 'Bad')")
        .execute(pool)
        .await
        .unwrap();
    let k = Keys::generate();
    let t = now() - 1000;
    let mut events: Vec<RawEvent> = (0..30)
        .map(|n| {
            let title = if n == 7 || n == 22 { "Bad" } else { "Good" };
            tor(&k, t - n as i64, n, title, &[])
        })
        .collect();
    events.push(follows(&k, t, &[&Keys::generate()]));
    // Dated before 1970; seen before its signature is.
    let mut old = sign(&k, 0, t, &[], "");
    old.created_at = -5;
    events.push(old);
    let out = page(pool, &events).await;
    for (n, o) in out.iter().enumerate() {
        let bad = matches!(n, 7 | 22 | 31);
        let want = if bad {
            Rejected(Rejection::Unstorable)
        } else {
            Inserted
        };
        assert_eq!(*o, want, "{n}");
    }
    assert_eq!(count(pool, "events").await, 29);
    assert_eq!(count(pool, "torrents").await, 28);
    consistent(pool).await;
}

/// A comment waits for the end of its torrent: on one that Postgres refuses it is an orphan, wherever
/// it stands in the page. `comments.torrent_event_id` has no foreign key that would notice.
#[tokio::test]
async fn a_comment_on_a_refused_torrent_is_not_stored() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    sqlx::query("ALTER TABLE listings ADD CONSTRAINT no_bad CHECK (title <> 'Bad')")
        .execute(pool)
        .await
        .unwrap();
    let k = Keys::generate();
    let t = now() - 1000;
    let (bad, good) = (tor(&k, t, 1, "Bad", &[]), tor(&k, t, 2, "Good", &[]));
    let on_bad = [note(&k, t + 1, &bad), note(&k, t + 2, &bad)];
    let on_good = [note(&k, t + 3, &good), note(&k, t + 4, &good)];
    let refused = Rejected(Rejection::Unstorable);
    let orphan = Rejected(Rejection::OrphanComment);
    let events = [
        on_bad[0].clone(),
        on_good[0].clone(),
        bad.clone(),
        good,
        on_good[1].clone(),
        on_bad[1].clone(),
        on_bad[0].clone(),
    ];
    let want = [
        orphan, Inserted, refused, Inserted, Inserted, orphan, orphan,
    ];
    assert_eq!(page(pool, &events).await, want);
    assert_eq!(count(pool, "comments").await, 2);
    assert_eq!(count(pool, "events").await, 3);
    // Each order alone, the smallest pages that show it.
    let (torrent, comment) = (&events[2], &events[0]);
    assert_eq!(
        page(pool, &[torrent.clone(), comment.clone()]).await,
        [refused, orphan]
    );
    assert_eq!(
        page(pool, &[comment.clone(), torrent.clone()]).await,
        [orphan, refused]
    );
    assert_eq!(count(pool, "comments").await, 2);
    consistent(pool).await;

    // Not for good: once the torrent can be stored, so can they.
    sqlx::query("ALTER TABLE listings DROP CONSTRAINT no_bad")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        page(pool, &[comment.clone(), torrent.clone()]).await,
        [Inserted; 2]
    );
    assert_eq!(one(pool, &on_bad[1]).await, Inserted);
}

/// A listing with a tracker opens a torrent of the DHT to every checker, also when its page is stored
/// in parts. A torrent whose event is refused stays as it was.
#[tokio::test]
async fn a_page_opens_its_torrents_to_checkers_without_dht() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut ids = Vec::new();
    for n in 1..=5 {
        ids.push(dht_torrent(pool, n, "Some name", MKV).await);
    }
    sqlx::query("UPDATE liveness SET dht_only = true")
        .execute(pool)
        .await
        .unwrap();
    let marked = async || -> Vec<i64> {
        sqlx::query_scalar("SELECT torrent_id FROM liveness WHERE dht_only ORDER BY 1")
            .fetch_all(pool)
            .await
            .unwrap()
    };
    let k = Keys::generate();
    let t = now() - 1000;
    let whole = [tor(&k, t, 2, "Good", &[]), tor(&k, t, 1, "Good too", &[])];
    assert_eq!(page(pool, &whole).await, [Inserted; 2]);
    assert_eq!(marked().await, ids[2..]);

    sqlx::query("ALTER TABLE listings ADD CONSTRAINT no_bad CHECK (title <> 'Bad')")
        .execute(pool)
        .await
        .unwrap();
    let parts = [tor(&k, t, 4, "Bad", &[]), tor(&k, t, 3, "Good", &[])];
    let refused = Rejected(Rejection::Unstorable);
    assert_eq!(page(pool, &parts).await, [refused, Inserted]);
    assert_eq!(marked().await, ids[3..]);
}

/// Any other failure leaves nothing behind: the page comes again.
#[tokio::test]
async fn a_page_is_stored_as_a_whole_or_not_at_all() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let k = Keys::generate();
    let film = tor(&k, now() - 9, 1, FILM, &[]);
    let events = [film.clone(), note(&k, now() - 5, &film)];
    let rename = async |from: &str, to: &str| {
        let sql = format!("ALTER TABLE {from} RENAME TO {to}");
        sqlx::query(AssertSqlSafe(sql)).execute(pool).await.unwrap();
    };
    rename("comments", "gone").await;
    ingest_page(pool, &events, now(), &|| ()).await.unwrap_err();
    assert_eq!(
        count(pool, "events").await + count(pool, "torrents").await,
        0
    );
    rename("gone", "comments").await;
    assert_eq!(page(pool, &events).await, [Inserted; 2]);
}

/// D53, D113.
#[tokio::test]
async fn the_blocklist_stops_a_torrent_for_good() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let k = Keys::generate();
    let t = now() - 1000;
    dht_torrent(pool, 1, "Clean name", MKV).await;
    sqlx::query("INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ($1, 1, 'worker'), ($2, 1, 'dht')")
        .bind(hash(3))
        .bind(hash(4))
        .execute(pool)
        .await
        .unwrap();
    let bad = tor(&k, t, 1, "Some Zorblax name", &[]);
    let blocked = Rejected(Rejection::Blocked);
    let events = [
        tor(&k, t - 1, 1, "Same hash, clean name", &[]),
        bad.clone(),
        note(&k, t, &bad),
        tor(&k, t - 2, 2, "Fine", &[]),
        tor(&k, t - 3, 3, "A worker says no", &[]),
        tor(&k, t - 4, 4, "We said no", &[]),
        bad.clone(),
    ];
    let want = [
        blocked,
        blocked,
        Rejected(Rejection::OrphanComment),
        Inserted,
        Inserted,
        blocked,
        blocked,
    ];
    assert_eq!(page(pool, &events).await, want);
    let ids: Vec<Key32> = sqlx::query_scalar("SELECT id FROM blocked_events")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(ids, [id(&bad)], "only what was screened");
    let origins: Vec<(InfoHash, String)> =
        sqlx::query_as("SELECT infohash, origin FROM blocked_infohashes ORDER BY infohash")
            .fetch_all(pool)
            .await
            .unwrap();
    let s = |s: &str| s.to_string();
    assert_eq!(
        origins,
        [
            (hash(1), s("nostr")),
            (hash(3), s("worker")),
            (hash(4), s("dht"))
        ]
    );
    assert_eq!(
        count(pool, "torrents").await,
        2,
        "the dict of the DHT went too"
    );
    // Known by its id now, whatever its text.
    let mut forged = bad;
    forged.content.clear();
    assert_eq!(one(pool, &forged).await, blocked);
    consistent(pool).await;
}

/// Pages of several relays at the same time, the same events in other orders, dicts of the DHT and
/// new scores: nothing fails, each event is stored once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_pages_do_not_fail() {
    let Some(db) = test_db().await else { return };
    let pools = db.pools().await;
    let authors: Vec<Keys> = (0..6).map(|_| Keys::generate()).collect();
    let t = now() - 10_000;
    let mut events: Vec<RawEvent> = Vec::new();
    for n in 0..240u64 {
        let k = &authors[n as usize % 6];
        let at = t + n as i64;
        let files: &[&[&str]] = &[&["file", "a.mkv", "5"]];
        events.push(tor(
            k,
            at,
            1 + n % 90,
            "Nostr.Name.720p",
            &files[..n as usize % 2],
        ));
        if n % 5 == 0 {
            events.push(note(k, at, &events[n as usize / 2].clone()));
        }
        if n % 8 == 0 {
            events.push(follows(k, at, &[&authors[(n as usize / 8) % 6]]));
            events.push(sign(k, 10002, at, &[&["r", "wss://nos.lol"]], ""));
        }
    }
    let events = std::sync::Arc::new(events);
    let mut tasks = Vec::new();
    for w in 0..4usize {
        let (pool, events) = (pools.crawl.clone(), events.clone());
        tasks.push(tokio::spawn(async move {
            let mut mine: Vec<RawEvent> = events.to_vec();
            match w {
                0 => {}
                1 => mine.reverse(),
                w => mine.sort_by_key(|e| e.id.as_bytes()[w]),
            }
            let mut stored = Vec::new();
            for p in mine.chunks(60) {
                let out = ingest_page(&pool, p, now(), &|| ()).await.unwrap();
                stored.extend(
                    p.iter()
                        .zip(out)
                        .filter(|(_, o)| *o == Inserted)
                        .map(|(e, _)| e.id.clone()),
                );
            }
            stored
        }));
    }
    let pool = pools.crawl.clone();
    let dicts = tokio::spawn(async move {
        for round in 0..9u64 {
            let dicts = Vec::from_iter((0..30).map(|i| dict(1 + (round * 10 + i) % 90, FILM, MKV)));
            repeat_on_deadlock(|| async {
                let mut tx = pool.begin().await?;
                insert_dicts(&mut tx, &dicts, Supply::default()).await?;
                tx.commit().await
            })
            .await
            .unwrap();
        }
    });
    for round in 0..5 {
        for k in &authors {
            put_trust(&pools.crawl, &key(k), &score(k, 10 * round, "AGE"))
                .await
                .unwrap();
        }
    }
    let mut stored: Vec<String> = Vec::new();
    for t in tasks {
        stored.extend(t.await.unwrap());
    }
    dicts.await.unwrap();
    let pool = db.pool();
    let different: BTreeSet<&String> = stored.iter().collect();
    assert_eq!(different.len(), stored.len(), "an event was new twice");
    assert_eq!(count(pool, "listings").await, 240);
    assert_eq!(count(pool, "replaceable_heads").await, 6);
    for k in &authors {
        // Not 40 for all: 1 event id in 256 has some proof of work by chance.
        assert_eq!(wrong(pool, &score(k, 40, "AGE")).await, 0);
    }
    assert_eq!(count(pool, "trust_cache WHERE NOT listings_done").await, 0);
    consistent(pool).await;
}

/// With one plan for any arrays, made from the sixth page with lists on, four mute lists of 5,000
/// accounts took 47 s: each row was compared with each name.
#[tokio::test]
async fn the_sixth_page_of_long_lists_is_planned_like_the_first() {
    let Some(db) = test_db().await else { return };
    let pool = &db.one_crawl_connection().await;
    let k = Keys::generate();
    let whom: Vec<Keys> = (0..30).map(|_| Keys::generate()).collect();
    let names: Vec<String> = whom.iter().map(|k| key(k).to_string()).collect();
    for r in 0..9 {
        let tags: Vec<[&str; 2]> = names[r..].iter().map(|n| ["p", n.as_str()]).collect();
        let tags: Vec<&[&str]> = tags.iter().map(|t| &t[..]).collect();
        let at = now() - 100 + r as i64;
        let lists = [sign(&k, 3, at, &tags, ""), sign(&k, 10000, at, &tags, "")];
        assert_eq!(page(pool, &lists).await, [Inserted, Inserted]);
        assert_eq!(count(pool, "follows").await, 30 - r as i64);
        assert_eq!(count(pool, "mutes").await, 30 - r as i64);
    }
    let plans: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT custom_plans, generic_plans FROM pg_prepared_statements
         WHERE statement LIKE '%DELETE FROM follows%' OR statement LIKE '%DELETE FROM mutes%'
         ORDER BY 1 DESC, 2 LIMIT 2",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(plans, [(9, 0), (9, 0)]);
}

// ---------------------------------------------------------------------------------------------
// Traps of the plan (4a, 4b)
// ---------------------------------------------------------------------------------------------

/// The last listing goes while a page adds one. Added first: the deletion waits, then sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_adds_a_listing_while_the_last_one_is_deleted() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let k = Keys::generate();
    let (old, new) = (
        tor(&k, now() - 9, 1, "Old.720p", &[]),
        tor(&k, now() - 5, 1, "New.480p", &[]),
    );
    assert_eq!(one(&pool, &old).await, Inserted);
    let torrent = torrent_id(&pool, 1).await;
    // The page waits at its end, for the row of the graph version; it holds the torrent.
    let owner = Keys::generate();
    set_root(&pool, &owner).await;
    let mut gate = pool.begin().await.unwrap();
    bump_graph_version(&mut *gate).await.unwrap();
    let events = [new.clone(), follows(&owner, now(), &[&k])];
    let p = pool.clone();
    let adding = tokio::spawn(async move { page(&p, &events).await });
    db.until_someone_blocked().await;
    let mut del = pool.begin().await.unwrap();
    let pid = backend_pid(&mut del).await;
    let old_id = id(&old);
    let deleting = tokio::spawn(async move {
        assert_eq!(delete_events(&mut del, &[old_id]).await.unwrap(), 1);
        del.commit().await.unwrap();
    });
    until_blocked(&pool, pid).await;
    gate.rollback().await.unwrap();
    assert_eq!(adding.await.unwrap(), [Inserted; 2]);
    deleting.await.unwrap();
    assert_eq!(torrent_id(&pool, 1).await, torrent);
    assert_eq!(count(&pool, "listings").await, 1);
    assert_eq!(
        attrs(&pool, torrent).await.resolution.as_deref(),
        Some("480p")
    );
    assert_eq!(queued(&pool, torrent).await, [1, 2]);
    consistent(&pool).await;
}

/// Deleted first: the torrent goes, and the page that waited brings a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_adds_a_listing_after_the_last_one_was_deleted() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let k = Keys::generate();
    let (old, new) = (
        tor(&k, now() - 9, 1, "Old.720p", &[]),
        tor(&k, now() - 5, 1, "New.480p", &[]),
    );
    assert_eq!(one(&pool, &old).await, Inserted);
    let torrent = torrent_id(&pool, 1).await;
    let mut del = pool.begin().await.unwrap();
    assert_eq!(delete_events(&mut del, &[id(&old)]).await.unwrap(), 1);
    let p = pool.clone();
    let adding = tokio::spawn(async move { one(&p, &new).await });
    db.until_someone_blocked().await;
    del.commit().await.unwrap();
    assert_eq!(adding.await.unwrap(), Inserted);
    assert_ne!(torrent_id(&pool, 1).await, torrent);
    assert_eq!(count(&pool, "listings").await, 1);
    consistent(&pool).await;
}

/// A second source of a torrent brings it back to both matchers, whose followers have passed it: the
/// DHT first, then an event with an IMDb id; and Nostr `video` first, then a dict that says anime.
#[tokio::test]
async fn a_second_source_goes_back_to_both_matchers() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let k = Keys::generate();
    let dht_first = dht_torrent(pool, 1, "Unknown name", MKV).await;
    let video = tor(&k, now() - 9, 2, "Some Show 03", &[&["t", "video"]]);
    assert_eq!(one(pool, &video).await, Inserted);
    let nostr_first = torrent_id(pool, 2).await;
    age(pool).await;
    let mut conn = pool.acquire().await.unwrap();
    for f in ["enrich.imdb", "enrich.anime"] {
        let b = follow(&mut conn, f, 100).await.unwrap();
        assert_eq!(b.ids, [dht_first, nostr_first]);
        assert!(passed(&mut conn, f, &b).await.unwrap());
        assert!(follow(&mut conn, f, 100).await.unwrap().ids.is_empty());
    }
    assert_eq!(
        count(pool, "enrich_retry").await,
        0,
        "the followers had them"
    );

    let tagged = tor(&k, now() - 5, 1, FILM, &[&["i", "imdb:tt0133093"]]);
    assert_eq!(one(pool, &tagged).await, Inserted);
    assert_eq!(queued(pool, dht_first).await, [1, 2]);
    let anime = "[SubsPlease] Some Show - 03 (1080p) [ABCD1234].mkv";
    assert_eq!(
        dht_torrent(pool, 2, anime, &[(anime, 1_400_000_000)]).await,
        nostr_first
    );
    assert_eq!(count(pool, "torrents WHERE category = 'anime'").await, 1);
    assert_eq!(queued(pool, nostr_first).await, [1, 2]);
    consistent(pool).await;
}

#[tokio::test]
async fn deleted_events_leave_what_others_said() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let k = Keys::generate();
    let t = now() - 100;
    let events = [
        tor(&k, t, 1, "First.720p", &[]),
        tor(&k, t - 1, 1, "Second.480p", &[]),
        tor(&k, t - 2, 2, "Alone", &[]),
        tor(&k, t - 3, 3, "With a dict", &[]),
    ];
    page(pool, &events).await;
    dht_torrent(pool, 3, FILM, MKV).await;
    let ids: Vec<Key32> = [0, 2, 3].map(|i| id(&events[i])).to_vec();
    let mut tx = pool.begin().await.unwrap();
    assert_eq!(delete_events(&mut tx, &ids).await.unwrap(), 3);
    assert_eq!(delete_events(&mut tx, &ids).await.unwrap(), 0);
    assert_eq!(delete_events(&mut tx, &[]).await.unwrap(), 0);
    tx.commit().await.unwrap();
    let left: Vec<InfoHash> = sqlx::query_scalar("SELECT infohash FROM torrents ORDER BY infohash")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(left, [hash(1), hash(3)]);
    let named = async |n| attrs(pool, torrent_id(pool, n).await).await.resolution;
    assert_eq!(named(1).await.as_deref(), Some("480p"));
    assert_eq!(named(3).await.as_deref(), Some("1080p"));
    consistent(pool).await;
}

// ---------------------------------------------------------------------------------------------
// Replaceable events and the follow graph
// ---------------------------------------------------------------------------------------------

async fn set_root(pool: &PgPool, k: &Keys) {
    sqlx::query("INSERT INTO settings (key, value) VALUES ('trust.root', $1)")
        .bind(Json(key(k).to_string()))
        .execute(pool)
        .await
        .unwrap();
}

/// NIP-01: the newest wins, at equal times the lowest id, in one page as in several.
#[tokio::test]
async fn the_newest_replaceable_event_wins() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let t = now() - 1000;
    let friends = [(); 4].map(|()| Keys::generate());
    let versions = |k: &Keys| {
        let old = follows(k, t - 500, &[&friends[0]]);
        let v1 = follows(k, t, &[&friends[1]]);
        let mut ties = [
            follows(k, t + 9, &[&friends[2]]),
            follows(k, t + 9, &[&friends[3]]),
        ];
        ties.sort_by(|a, b| a.id.cmp(&b.id));
        let [low, high] = ties;
        [old, v1, low, high]
    };
    let list = async |k: &Keys| follows_of(pool, &key(k)).await.unwrap();
    let followed = |e: &RawEvent| vec![e.tags[0][1].parse::<Key32>().unwrap()];

    let a = Keys::generate();
    let [old, v1, low, high] = versions(&a);
    assert_eq!(one(pool, &v1).await, Inserted);
    assert_eq!(one(pool, &old).await, Duplicate);
    assert_eq!(one(pool, &high).await, Inserted);
    assert_eq!(list(&a).await, followed(&high));
    assert_eq!(one(pool, &low).await, Inserted);
    assert_eq!(one(pool, &high).await, Duplicate);
    assert_eq!(list(&a).await, followed(&low));
    // Only the head is served again.
    assert_eq!(count(pool, "events").await, 1);
    assert!(has_event(pool, &id(&low)).await.unwrap());

    let b = Keys::generate();
    let [old, v1, low, high] = versions(&b);
    assert_eq!(
        page(pool, &[old, high, low.clone(), v1]).await,
        [Duplicate, Duplicate, Inserted, Duplicate]
    );
    assert_eq!(list(&b).await, followed(&low));
    assert_eq!(count(pool, "events").await, 2);
    consistent(pool).await;
}

/// Lists are replaced as a whole. Every score is stale when the list of the owner, or of an account
/// the owner follows, says something else than before; once per page.
#[tokio::test]
async fn the_graph_version_follows_the_owner() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let [root, friend, stranger, x, y] = [(); 5].map(|()| Keys::generate());
    let t = now() - 1000;
    let version = async || graph_version(pool).await.unwrap();
    let v = version().await;
    assert_eq!(one(pool, &follows(&root, t, &[&x, &y])).await, Inserted);
    assert_eq!(version().await, v, "no owner");
    set_root(pool, &root).await;
    let mutes =
        |k: &Keys, at, whom: &Keys| sign(k, 10000, at, &[&["p", &key(whom).to_string()]], "");
    let first = [
        follows(&root, t + 1, &[&friend, &y]),
        mutes(&friend, t, &x),
        follows(&stranger, t, &[&x]),
    ];
    page(pool, &first).await;
    assert_eq!(version().await, v + 1);
    let mut want = [key(&friend), key(&y)];
    want.sort();
    assert_eq!(follows_of(pool, &key(&root)).await.unwrap(), want);
    // Newer, but it says the same.
    assert_eq!(
        one(pool, &follows(&root, t + 2, &[&y, &friend])).await,
        Inserted
    );
    assert_eq!(one(pool, &follows(&stranger, t + 2, &[&y])).await, Inserted);
    assert_eq!(version().await, v + 1);
    assert_eq!(one(pool, &mutes(&friend, t + 3, &y)).await, Inserted);
    assert_eq!(version().await, v + 2);
    // The two kinds of mute lists are kept apart.
    let set = sign(
        &friend,
        30007,
        t,
        &[&["d", "2003"], &["p", &key(&x).to_string()]],
        "",
    );
    assert_eq!(one(pool, &set).await, Inserted);
    let mut want = [(key(&friend), key(&x)), (key(&friend), key(&y))];
    want.sort();
    assert_eq!(mutes_by(pool, &[key(&friend)]).await.unwrap(), want);
    assert_eq!(
        one(pool, &sign(&friend, 10000, t + 4, &[], "")).await,
        Inserted
    );
    assert_eq!(
        mutes_by(pool, &[key(&friend)]).await.unwrap(),
        [(key(&friend), key(&x))]
    );

    let among = [key(&root), key(&stranger)];
    let mut both = among;
    both.sort();
    assert_eq!(
        followers_among(pool, &[key(&y), key(&stranger)], &among)
            .await
            .unwrap(),
        [(key(&y), both.to_vec())]
    );
}

/// D10: the relay map of a kind 3 counts only while no NIP-65 list is known, whatever comes first.
#[tokio::test]
async fn a_nip65_list_goes_before_the_old_relay_map() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let t = now() - 1000;
    let map = |k: &Keys, at| {
        sign(
            k,
            3,
            at,
            &[],
            r#"{"wss://old.example.com":{"read":true,"write":true}}"#,
        )
    };
    let list = |k: &Keys, at, url: &str| sign(k, 10002, at, &[&["r", url, "write"]], "");
    let of = async |k: &Keys| -> Vec<String> {
        let rows = relay_lists_for(pool, &[key(k)]).await.unwrap();
        rows.into_iter().map(|r| r.1).collect()
    };
    let [a, b] = [(); 2].map(|()| Keys::generate());
    one(pool, &map(&a, t)).await;
    assert_eq!(of(&a).await, ["wss://old.example.com"]);
    one(pool, &list(&a, t - 5, "wss://nos.lol")).await;
    assert_eq!(of(&a).await, ["wss://nos.lol"]);
    one(pool, &map(&a, t + 5)).await;
    assert_eq!(of(&a).await, ["wss://nos.lol"]);
    one(pool, &sign(&a, 10002, t, &[], "")).await;
    assert!(of(&a).await.is_empty(), "an empty list is a list");
    page(pool, &[list(&b, t, "wss://nos.lol"), map(&b, t)]).await;
    assert_eq!(of(&b).await, ["wss://nos.lol"]);

    let urls: Vec<String> = (0..60).map(|i| format!("wss://r{i}.example.com")).collect();
    let tags: Vec<[&str; 2]> = urls.iter().map(|u| ["r", u.as_str()]).collect();
    let tags: Vec<&[&str]> = tags.iter().map(|t| &t[..]).collect();
    one(pool, &sign(&b, 10002, t + 1, &tags, "")).await;
    assert!(relay_list_oversized(pool, &key(&b)).await.unwrap());
    assert!(!relay_list_oversized(pool, &key(&a)).await.unwrap());
    assert!(of(&b).await.is_empty());
}

// ---------------------------------------------------------------------------------------------
// The relay endpoint
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn stored_events_by_filter() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (k1, k2) = (Keys::generate(), Keys::generate());
    let t = now() - 1000;
    let long = "é".repeat(100);
    let a = tor(&k1, t, 1, "a", &[&["t", "movie"], &["t", &long]]);
    let mut two = [
        tor(&k2, t + 10, 2, "b", &[]),
        tor(
            &k1,
            t + 10,
            3,
            "c",
            &[&["t", "movie"], &["t", &format!("{long}!")]],
        ),
    ];
    two.sort_by(|a, b| a.id.cmp(&b.id));
    let c = two.iter().find(|e| e.tags[0][1] == "c").unwrap().clone();
    let b = two.iter().find(|e| e.tags[0][1] == "b").unwrap().clone();
    page(pool, &[a.clone(), b.clone(), c.clone()]).await;
    let all = [a.clone(), b.clone(), c.clone()];
    let check = async |v: serde_json::Value, want: &[&RawEvent]| {
        let f = Filter::from_json(&v).unwrap();
        let got = query_events(pool, &f).await.unwrap();
        assert_eq!(got.iter().collect::<Vec<_>>(), want, "{v}");
        // The live side agrees on what matches.
        if f.limit.is_none() {
            assert_eq!(
                all.iter().filter(|e| f.matches(e)).count(),
                want.len(),
                "{v}"
            );
        }
    };
    check(json!({"kinds": [2003]}), &[&two[0], &two[1], &a]).await;
    check(json!({"#t": ["movie"]}), &[&c, &a]).await;
    check(json!({"#t": ["movie", "x"], "#x": [ih(1), ih(2)]}), &[&a]).await;
    check(json!({"#t": [long]}), &[&a]).await;
    check(json!({"#x": ["movie"]}), &[]).await;
    check(json!({"#t": ["mov\0ie"]}), &[]).await;
    check(json!({"#t": []}), &[]).await;
    check(json!({"authors": [key(&k1)], "limit": 1}), &[&c]).await;
    check(json!({"ids": [a.id], "since": t, "until": t}), &[&a]).await;
    check(json!({"kinds": []}), &[]).await;
    check(json!({"limit": 0}), &[]).await;
    check(json!({"kinds": [1]}), &[]).await;

    let f = |v| Filter::from_json(&v).unwrap();
    let items = neg_items(pool, &f(json!({"kinds": [2003]})), 10)
        .await
        .unwrap();
    let want: Vec<(u64, [u8; 32])> = [&a, &two[0], &two[1]]
        .map(|e| (e.created_at as u64, id(e).0))
        .to_vec();
    assert_eq!(items, want);
    assert_eq!(
        neg_items(pool, &f(json!({})), 1).await.unwrap().len(),
        2,
        "one too many"
    );
}

/// Rows of `events` read so far, by any plan. For a pool of one connection: it counts its own work.
async fn rows_read(pool: &PgPool) -> i64 {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query_scalar(
        "SELECT seq_tup_read + coalesce(idx_tup_fetch, 0) FROM pg_stat_user_tables
         WHERE relid = 'events'::regclass",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A filter reads the events that have its tags, not the table: Postgres takes a rare tag for a
/// common one, and with `&&` and a `LIMIT` walked along the time index to the oldest event.
#[tokio::test]
async fn a_filter_with_rare_tags_does_not_read_the_table() {
    const EVENTS: i64 = 30_000;
    let Some(db) = test_db().await else { return };
    let pool = (db.pool().options().clone())
        .max_connections(1)
        .connect_with((*db.pool().connect_options()).clone())
        .await
        .unwrap();
    // Every event has an `x` and a `d` of its own. `common` adds hashtags: then Postgres has statistics
    // of the tags, but not of the rare ones.
    for common in [false, true] {
        sqlx::query("TRUNCATE events CASCADE")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO events (id, pubkey, created_unix, kind, raw, tags)
             SELECT id, id, i, 2003, json_build_object('id', encode(id, 'hex'), 'pubkey',
                        encode(id, 'hex'), 'created_at', i, 'kind', 2003, 'tags', '[]'::json,
                        'content', '', 'sig', repeat('0', 128)),
                    ARRAY['x:' || i, 'd:' || i] || CASE WHEN NOT $2 THEN '{}'
                        WHEN i % 3 = 0 THEN ARRAY['t:movie'] ELSE ARRAY['t:movie', 't:hd'] END
             FROM generate_series(1, $1) i, sha256(i::text::bytea) id",
        )
        .bind(EVENTS)
        .bind(common)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("VACUUM ANALYZE events")
            .execute(&pool)
            .await
            .unwrap();
        // The oldest events: a walk from the newest one meets them last.
        let rare = |n: i32| (1..=n).map(|i| i.to_string()).collect::<Vec<_>>();
        let mut cases = vec![
            (json!({"#x": rare(1), "limit": 1}), 10),
            (json!({"#x": ["none"]}), 10),
            (json!({"#x": rare(20), "limit": 5}), 100),
            (json!({"#x": rare(100)}), 500),
            (json!({"#x": rare(1000)}), 5_000),
            (json!({"#x": rare(1000), "#d": rare(500)}), 5_000),
            (
                json!({"kinds": [2003], "#x": rare(1000), "limit": 10}),
                5_000,
            ),
        ];
        if common {
            // At most the lookup that finds a tag common, then a short walk, or the rare tag.
            cases.extend([
                (json!({"#t": ["movie"]}), 12_000),
                (json!({"#t": ["hd", "movie"], "limit": 5}), 12_000),
                (json!({"#t": ["movie"], "#x": rare(100)}), 12_000),
            ]);
        }
        for (filter, most) in cases {
            let f = Filter::from_json(&filter).unwrap();
            let label: String = filter.to_string().chars().take(60).collect();
            let before = rows_read(&pool).await;
            let got = query_events(&pool, &f).await.unwrap();
            let read = rows_read(&pool).await - before;
            assert!(read <= most, "{label}: {read} rows read, {common}");

            let of = |c: char| -> Option<Vec<String>> {
                let values = f.tags.get(&c)?;
                Some(values.iter().map(|v| format!("{c}:{v}")).collect())
            };
            let want: Vec<String> = sqlx::query_scalar(
                "SELECT encode(id, 'hex') FROM events WHERE ($1::text[] IS NULL OR tags && $1)
                     AND ($2::text[] IS NULL OR tags && $2) AND ($3::text[] IS NULL OR tags && $3)
                 ORDER BY created_unix DESC, id LIMIT $4",
            )
            .bind(of('x'))
            .bind(of('d'))
            .bind(of('t'))
            .bind(f.effective_limit() as i64)
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(
                got.into_iter().map(|e| e.id).collect::<Vec<_>>(),
                want,
                "{label}"
            );
        }
    }
}

/// Asked for some kinds, the relay endpoint reads events of these kinds. With a list of kinds Postgres
/// walked the time index instead, past every newer event of all other kinds.
#[tokio::test]
async fn a_filter_by_kind_does_not_read_the_other_kinds() {
    let Some(db) = test_db().await else { return };
    let pool = &db.one_crawl_connection().await;
    // The oldest 2,000 events are comments and reports, the others torrents; three share each second.
    sqlx::query(
        "INSERT INTO events (id, pubkey, created_unix, kind, raw, tags)
         SELECT id, id, i / 3, kind, json_build_object('id', encode(id, 'hex'), 'pubkey',
                    encode(id, 'hex'), 'created_at', i / 3, 'kind', kind, 'tags', '[]'::json,
                    'content', repeat('x', 500), 'sig', repeat('0', 128)),
                CASE WHEN kind = 2003 THEN ARRAY['t:movie'] ELSE '{}' END
         FROM generate_series(1, 30000) i, sha256(i::text::bytea) id,
             LATERAL (SELECT CASE WHEN i > 2000 THEN 2003 WHEN i % 2 = 0 THEN 1111 ELSE 1984 END) k(kind)",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("VACUUM ANALYZE events")
        .execute(pool)
        .await
        .unwrap();
    // (filter, most events read)
    for (filter, most) in [
        (json!({"kinds": [1111]}), 600),
        (json!({"kinds": [1111, 1111]}), 600),
        (json!({"kinds": [1984], "until": 300, "limit": 20}), 100),
        (json!({"kinds": [1984, 1111]}), 1200),
        (json!({"kinds": [2003, 1111, 7], "limit": 10}), 100),
        (
            json!({"kinds": [1111, 2003], "until": 700, "limit": 200}),
            500,
        ),
        (json!({"kinds": [1111, 1984], "since": 600}), 1200),
        (json!({"kinds": [7, 8]}), 10),
        // The lookup that finds the tag common, then a short walk.
        (
            json!({"kinds": [2003, 1111], "#t": ["movie"], "limit": 5}),
            10_500,
        ),
    ] {
        let f = Filter::from_json(&filter).unwrap();
        let before = rows_read(pool).await;
        let got = query_events(pool, &f).await.unwrap();
        let read = rows_read(pool).await - before;
        assert!(read <= most, "{filter}: {read} rows read");

        let kinds: Vec<i32> = f.kinds.iter().flatten().map(|&k| k.into()).collect();
        let mut want: Vec<(i64, Key32)> = sqlx::query_as(
            "SELECT created_unix, id FROM events WHERE kind = ANY($1)
                 AND created_unix BETWEEN $2 AND $3 AND ($4 OR tags = '{t:movie}')
             ORDER BY created_unix DESC, id",
        )
        .bind(kinds)
        .bind(f.since.unwrap_or(0))
        .bind(f.until.unwrap_or(i64::MAX))
        .bind(f.tags.is_empty())
        .fetch_all(pool)
        .await
        .unwrap();
        let newest: Vec<Key32> = (want.iter().take(f.effective_limit()))
            .map(|(_, id)| *id)
            .collect();
        assert_eq!(got.iter().map(id).collect::<Vec<_>>(), newest, "{filter}");

        if f.tags.is_empty() {
            want.sort_unstable();
            want.truncate(301);
            let want: Vec<_> = want.iter().map(|(at, id)| (*at as u64, id.0)).collect();
            assert_eq!(neg_items(pool, &f, 300).await.unwrap(), want, "{filter}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Trust
// ---------------------------------------------------------------------------------------------

fn score(k: &Keys, score: u8, code: &str) -> TrustScore {
    TrustScore {
        pubkey: key(k).to_string(),
        score,
        factors: vec![TrustFactor {
            code: code.into(),
            delta: i32::from(score),
            detail: "d".into(),
            evidence: vec![hex64(9)],
        }],
        root: Some(hex64(9)),
        computed_at: NOW,
        graph_version: 1,
    }
}

/// Listings of one publisher without events, made in the database: `listings_per_page` is 5,000.
async fn many_listings(pool: &PgPool, k: &Keys, n: i64) {
    sqlx::query(
        "WITH t AS (
             INSERT INTO torrents (first_seen_at, first_source, infohash, attrs)
             SELECT now(), 1, substring(sha256(i::text::bytea) for 20), '{}'
             FROM generate_series(1, $2) i RETURNING id
         ), e AS (
             INSERT INTO events (id, pubkey, created_unix, kind, raw)
             SELECT sha256(id::text::bytea), $1, 1700000000 + id / 3, 2003, '{}' FROM t
         ), l AS (
             INSERT INTO liveness (torrent_id, lane, due_at) SELECT id, 0, now() FROM t
         )
         INSERT INTO listings (torrent_id, created_unix, source_id, event_id, publisher, category,
             title, pow_bits)
         SELECT id, 1700000000 + id / 3, 1, sha256(id::text::bytea), $1, 'other', 'T' || id, id % 20
         FROM t",
    )
    .bind(key(k))
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE listings").execute(pool).await.unwrap();
}

/// Holds one listing in the second page of a walk over the listings of `k`. (`OFFSET .. FOR UPDATE`
/// in one query would lock those before it too.)
async fn lock_listing_7001(pool: &PgPool, k: &Keys) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    let r = sqlx::query(
        "SELECT 1 FROM listings WHERE id = (SELECT id FROM listings WHERE publisher = $1
             ORDER BY created_unix, id OFFSET 7000 LIMIT 1) FOR UPDATE",
    )
    .bind(key(k))
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(r.rows_affected(), 1);
    tx
}

/// Listings whose trust is not the one the score gives them.
async fn wrong(pool: &PgPool, s: &TrustScore) -> i64 {
    let all: Vec<i16> = (0..=255)
        .map(|b| i16::from(magnetar_core::trust::event_trust(s, b)))
        .collect();
    sqlx::query_scalar(
        "SELECT count(*) FROM listings WHERE publisher = $1 AND trust <> ($2::int2[])[pow_bits + 1]",
    )
    .bind(s.pubkey.parse::<Key32>().unwrap())
    .bind(all)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_score_reaches_the_listings() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (k, other) = (Keys::generate(), Keys::generate());
    let mut t = torrent(1, 0, NOW - 9, 1, "pow 16").pow(16);
    t.p.pubkey = key(&k).to_string();
    let pow = listing(pool, t).await.listing_id;
    let plain = no_work(|n| tor(&k, now() - 9, 2, &format!("no pow {n}"), &[]));
    page(pool, &[plain, tor(&other, now() - 9, 3, "other", &[])]).await;
    let trust = async || -> Vec<i16> {
        sqlx::query_scalar("SELECT trust FROM listings ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    };
    assert_eq!(get_trust(pool, &key(&k)).await.unwrap(), None);
    let s = score(&k, 40, "FOLLOW_D2");
    put_trust(pool, &key(&k), &s).await.unwrap();
    assert_eq!(get_trust(pool, &key(&k)).await.unwrap(), Some(s));
    // 40 + 25 * 8 / 16
    assert_eq!(trust().await, [52, 40, 0]);
    // A pinned score ignores the proof of work.
    put_trust(pool, &key(&k), &score(&k, 0, "BLOCKED"))
        .await
        .unwrap();
    assert_eq!(trust().await, [0, 0, 0]);
    put_trust(pool, &key(&k), &score(&k, 95, "FOLLOW_D1"))
        .await
        .unwrap();
    assert_eq!(trust().await, [100, 95, 0]);
    // A new event has the score at once.
    let fresh = no_work(|n| tor(&k, now(), 4, &format!("fresh {n}"), &[]));
    one(pool, &fresh).await;
    assert_eq!(trust().await, [100, 95, 0, 95]);
    assert!(pow > 0);
}

/// TRU-1: a score that says the same as before writes no listing and does not read them.
#[tokio::test]
async fn an_unchanged_score_leaves_the_listings_alone() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let k = Keys::generate();
    many_listings(pool, &k, 50).await;
    put_trust(pool, &key(&k), &score(&k, 40, "AGE"))
        .await
        .unwrap();
    // Whoever touches a listing waits for this.
    let mut other = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE listings IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *other)
        .await
        .unwrap();
    let again = TrustScore {
        computed_at: NOW + 9,
        graph_version: 2,
        ..score(&k, 40, "PROFILE")
    };
    // And the first score of a publisher that is worth nothing.
    let new = Keys::generate();
    let both = async {
        put_trust(pool, &key(&k), &again).await.unwrap();
        put_trust(pool, &key(&new), &score(&new, 0, "AGE"))
            .await
            .unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), both)
        .await
        .expect("it read the listings");
    other.rollback().await.unwrap();
    assert_eq!(get_trust(pool, &key(&k)).await.unwrap(), Some(again));
}

/// TRU-1: stopped half way, a new score goes on after a restart; a second pass writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_score_goes_on_after_a_restart() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let k = Keys::generate();
    many_listings(&pool, &k, 12_000).await;
    let s = score(&k, 60, "AGE");
    // The second page waits for a listing in it; the process dies there.
    let hold = lock_listing_7001(&pool, &k).await;
    let (p, s2) = (pool.clone(), s.clone());
    let task = tokio::spawn(async move {
        put_trust(&p, &s2.pubkey.parse().unwrap(), &s2)
            .await
            .unwrap();
    });
    db.until_someone_blocked().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    hold.rollback().await.unwrap();
    assert_eq!(
        wrong(&pool, &s).await,
        7000,
        "one page of 5,000 is committed"
    );
    assert_eq!(count(&pool, "trust_cache WHERE listings_done").await, 0);

    assert_eq!(finish(&pool).await.unwrap(), 7000);
    assert_eq!(wrong(&pool, &s).await, 0);
    assert_eq!(count(&pool, "trust_cache WHERE listings_done").await, 1);
    let state = "(SELECT DISTINCT xmin::text FROM listings) x";
    let before = count(&pool, state).await;
    assert_eq!(finish(&pool).await.unwrap(), 0);
    // Nor when the walk is made to read them all again.
    sqlx::query("UPDATE trust_cache SET listings_done = false")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(finish(&pool).await.unwrap(), 0);
    assert_eq!(count(&pool, state).await, before);
    assert_eq!(count(&pool, "trust_cache WHERE listings_done").await, 1);
}

/// Another score arrives while one is being written: the listings end with the last one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_score_during_the_walk_starts_it_again() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let k = Keys::generate();
    many_listings(&pool, &k, 11_000).await;
    let hold = lock_listing_7001(&pool, &k).await;
    let put = |s: TrustScore| {
        let pool = pool.clone();
        tokio::spawn(async move {
            put_trust(&pool, &s.pubkey.parse().unwrap(), &s)
                .await
                .unwrap()
        })
    };
    let first = put(score(&k, 60, "AGE"));
    db.until_someone_blocked().await;
    let last = score(&k, 20, "AGE");
    let second = put(last.clone());
    // The second score waits for the row that the page of the first one holds.
    let waiting = "SELECT count(*) = 2 FROM pg_stat_activity
         WHERE application_name = (SELECT application_name FROM pg_stat_activity WHERE pid = pg_backend_pid())
           AND cardinality(pg_blocking_pids(pid)) > 0";
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !sqlx::query_scalar::<_, bool>(waiting)
        .fetch_one(&pool)
        .await
        .unwrap()
    {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    hold.rollback().await.unwrap();
    first.await.unwrap();
    second.await.unwrap();
    assert_eq!(wrong(&pool, &last).await, 0);
    assert_eq!(count(&pool, "trust_cache WHERE listings_done").await, 1);
}

/// A page read the old score; the new one waits until the page is stored, and then reaches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_never_keeps_an_old_score() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let k = Keys::generate();
    one(&pool, &tor(&k, now() - 9, 1, "A", &[])).await;
    // The page waits for this torrent, after it has read the score.
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM torrents FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let ev = tor(&k, now() - 5, 1, "B", &[]);
    let p = pool.clone();
    let adding = tokio::spawn(async move { one(&p, &ev).await });
    db.until_someone_blocked().await;
    let s = score(&k, 60, "AGE");
    let (p, s2) = (pool.clone(), s.clone());
    let scoring = tokio::spawn(async move {
        put_trust(&p, &s2.pubkey.parse().unwrap(), &s2)
            .await
            .unwrap();
    });
    // It must wait for the page. Without that it would be done here, before the listing is there.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let waits = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
                     AND classid = 1835496563)";
    while !scoring.is_finished()
        && !sqlx::query_scalar::<_, bool>(waits)
            .fetch_one(&pool)
            .await
            .unwrap()
    {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    hold.rollback().await.unwrap();
    assert_eq!(adding.await.unwrap(), Inserted);
    scoring.await.unwrap();
    assert_eq!(count(&pool, "listings").await, 2);
    assert_eq!(wrong(&pool, &s).await, 0);
}

#[tokio::test]
async fn what_a_score_is_computed_from() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let [a, b, c] = [(); 3].map(|()| Keys::generate());
    let t = now() - 90_000;
    // 3 events within one hour, a 4th later. The first event of the account is not a torrent.
    let mut events: Vec<RawEvent> = [0, 1000, 3599, 7200]
        .iter()
        .enumerate()
        .map(|(i, s)| tor(&a, t + s, i as u64, "x", &[]))
        .collect();
    events.push(sign(&a, 1984, t - 50, &[&["p", &hex64(5)]], ""));
    events.push(tor(
        &b,
        t,
        10,
        "copy",
        &[&["proxy", "web", "https://a.example/1"]],
    ));
    events.push(sign(&b, 0, t, &[], "{}"));
    events.push(sign(&b, 10002, t, &[&["r", "wss://nos.lol"]], ""));
    page(pool, &events).await;
    let s = publisher_stats(pool, &key(&a)).await.unwrap();
    assert_eq!(
        (s.first_seen, s.torrent_count, s.max_per_hour),
        (Some(t - 50), 4, 3)
    );
    assert!(!s.is_bridge && !s.has_profile && !s.has_relay_list);
    let s = publisher_stats(pool, &key(&b)).await.unwrap();
    assert!(s.is_bridge && s.has_profile && s.has_relay_list);
    assert_eq!(
        publisher_stats(pool, &key(&c)).await.unwrap(),
        PublisherStats::default()
    );
}

/// READ-5: the numbers of a large publisher come from indexes, never from the table of the listings.
#[tokio::test]
async fn the_numbers_of_a_large_publisher_come_from_indexes() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let k = Keys::generate();
    many_listings(pool, &k, 20_000).await;
    sqlx::query("VACUUM ANALYZE listings, events")
        .execute(pool)
        .await
        .unwrap();
    let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!("EXPLAIN {PUBLISHER_STATS}")))
        .bind(key(&k))
        .bind(vec![0, 3, 2003])
        .fetch_all(pool)
        .await
        .unwrap();
    let plan = plan.join("\n");
    assert!(
        plan.contains("Index Only Scan using listings_publisher_created_idx"),
        "{plan}"
    );
    for bad in [
        "Seq Scan on listings",
        "Seq Scan on events",
        "Bitmap Heap Scan on listings",
    ] {
        assert!(!plan.contains(bad), "{plan}");
    }
    let s = publisher_stats(pool, &key(&k)).await.unwrap();
    assert_eq!((s.torrent_count, s.is_bridge), (20_000, false));
}

// ---------------------------------------------------------------------------------------------
// Relays
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn relays_are_added_once_and_counted() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (a, b, c) = ("wss://a.example", "wss://b.example", "wss://c.example");
    let sources = async || -> Vec<(String, String)> {
        let list = relays::list(pool).await.unwrap();
        list.into_iter().map(|r| (r.url, r.source)).collect()
    };
    let s = |v: &[(&str, &str)]| {
        v.iter()
            .map(|(u, s)| (u.to_string(), s.to_string()))
            .collect::<Vec<_>>()
    };
    relays::add_relays(pool, &[(b, "hint"), (a, "seed"), (b, "nip65")])
        .await
        .unwrap();
    assert_eq!(sources().await, s(&[(a, "seed"), (b, "hint")]));
    assert_eq!(deltas(pool).await, counted(&[("relays_discovered", 2)]));
    relays::set_enabled(pool, b, false).await.unwrap();
    // Known ones are left alone and not counted; the owner's choice of address wins.
    relays::add_relays(
        pool,
        &[(a, "hint"), (b, "hint"), (b, "manual"), (c, "kind3")],
    )
    .await
    .unwrap();
    assert_eq!(
        sources().await,
        s(&[(a, "seed"), (b, "manual"), (c, "kind3")])
    );
    assert_eq!(deltas(pool).await, counted(&[("relays_discovered", 1)]));
    relays::add_relays(pool, &[(b, "seed")]).await.unwrap();
    relays::add_relays(pool, &[]).await.unwrap();
    assert_eq!(sources().await[1].1, "manual");
    assert!(
        !relays::list(pool).await.unwrap()[1].enabled,
        "it stays off"
    );
    assert!(deltas(pool).await.is_empty());
}

#[tokio::test]
async fn a_failing_relay_waits_longer_each_time() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let url = "wss://relay.example.com";
    relays::add_relays(pool, &[(url, "seed")]).await.unwrap();
    let get = async || relays::list(pool).await.unwrap().remove(0);
    let r = get().await;
    assert_eq!(
        (r.next_try_at, r.last_ok, r.enabled, r.supports_neg),
        (0, None, true, None)
    );
    for (n, wait) in [
        300, 600, 1200, 2400, 4800, 9600, 19_200, 38_400, 76_800, 86_400, 86_400,
    ]
    .into_iter()
    .enumerate()
    {
        relays::failed(pool, url, Some("bo\0om"), 2, NOW)
            .await
            .unwrap();
        let r = get().await;
        assert_eq!(
            (r.consecutive_failures as usize, r.next_try_at),
            (n + 1, NOW + wait)
        );
        assert_eq!(
            r.next_try_at - NOW,
            magnetar_server::db::nostr::relays::backoff_secs(n as u32 + 1)
        );
    }
    assert_eq!(get().await.last_err.as_deref(), Some("boom"));
    relays::visited(pool, url, 5, NOW + 9).await.unwrap();
    relays::add_torrents(pool, url, 3).await.unwrap();
    relays::set_supports_neg(pool, url, true).await.unwrap();
    let r = get().await;
    assert_eq!(
        (r.consecutive_failures, r.last_err, r.last_ok),
        (0, None, Some(NOW + 9))
    );
    assert_eq!(
        (r.next_try_at, r.events_found, r.supports_neg),
        (NOW + 9, 27, Some(true))
    );
    assert_eq!(count(pool, "relays WHERE torrents_found = 3").await, 1);
}

/// CRW-1: the cursor holds an unfinished sweep.
#[tokio::test]
async fn a_cursor_keeps_an_open_sweep() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let url = "wss://relay.example.com";
    relays::add_relays(pool, &[(url, "seed")]).await.unwrap();
    let mut c = Cursor {
        relay: url.into(),
        kind: 2003,
        newest_seen: Some(NOW),
        backfill_until: Some(NOW - 1000),
        backfill_done: false,
        sweep: Some(Sweep {
            top: NOW + 500,
            low: NOW + 100,
        }),
    };
    assert_eq!(relays::cursor(pool, url, 2003).await.unwrap(), None);
    relays::put_cursor(pool, &c).await.unwrap();
    assert_eq!(
        relays::cursor(pool, url, 2003).await.unwrap().as_ref(),
        Some(&c)
    );
    c = Cursor {
        newest_seen: Some(NOW + 500),
        backfill_until: None,
        backfill_done: true,
        sweep: None,
        ..c
    };
    relays::put_cursor(pool, &c).await.unwrap();
    assert_eq!(relays::cursor(pool, url, 2003).await.unwrap(), Some(c));
    assert_eq!(relays::cursor(pool, url, 2004).await.unwrap(), None);
}

// ---------------------------------------------------------------------------------------------
// One torrent
// ---------------------------------------------------------------------------------------------

async fn block_account(pool: &PgPool, k: &Keys) {
    sqlx::query("INSERT INTO local_overrides (pubkey, action) VALUES ($1, 'block')")
        .bind(key(k))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_detail_of_a_listed_torrent() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let [a, b, c, troll] = [(); 4].map(|()| Keys::generate());
    let t = now() - 1000;
    let early = tor(
        &a,
        t - 50,
        7,
        "Early.720p",
        &[&["tracker", "udp://two.example:1"], &["file", "a.mkv", "5"]],
    );
    let late = tor(
        &b,
        t,
        7,
        "Late",
        &[
            &["tracker", "udp://three.example:1"],
            &["file", "b.mkv", "6"],
            &["file", "c", "1"],
        ],
    );
    let hidden = tor(
        &c,
        t - 99,
        7,
        "Hidden",
        &[&["tracker", "udp://hidden.example:1"]],
    );
    let said = [
        note(&c, t + 2, &late),
        note(&b, t + 1, &early),
        note(&troll, t, &early),
    ];
    page(pool, &[early.clone(), late.clone(), hidden]).await;
    page(pool, &said).await;
    block_account(pool, &c).await;
    block_account(pool, &troll).await;
    let get = async || torrent_detail(pool, &hash(7)).await.unwrap().unwrap();
    let live = Liveness {
        infohash: ih(7),
        seeders: Some(4),
        leechers: Some(1),
        completed: None,
        dht_peers_est: Some(9),
        source: LivenessSource::Udp,
        trackers_ok: 1,
        trackers_failed: 0,
        checked_at: NOW - 10,
        expires_at: NOW + 100,
    };
    let d = get().await;
    assert_eq!(
        (d.id, d.has_dict, d.files().len()),
        (torrent_id(pool, 7).await, false, 1)
    );
    let d = d.finish(NOW, Some(live.clone()), None, None);
    let s = &d.summary;
    assert_eq!(
        (s.title.as_str(), s.created_at, s.publisher_count),
        ("Early.720p", t - 50, 2)
    );
    assert_eq!(
        (s.seeders, s.dead, s.best_peers),
        (Some(4), Some(false), Some(9))
    );
    assert_eq!(
        (s.origin, s.pubkey.clone()),
        (Origin::Nostr, key(&a).to_string())
    );
    assert_eq!(s.npub, npub(&s.pubkey));
    assert_eq!(
        s.attrs.as_ref().unwrap().resolution.as_deref(),
        Some("720p")
    );
    assert_eq!(
        d.events
            .iter()
            .map(|e| e.title.as_str())
            .collect::<Vec<_>>(),
        ["Early.720p", "Late"]
    );
    assert_eq!(
        d.files,
        [TorrentFile {
            path: "a.mkv".into(),
            size: Some(5)
        }]
    );
    let common = "udp://tracker.example.org:1337/announce";
    assert_eq!(
        d.trackers,
        [common, "udp://two.example:1", "udp://three.example:1"]
    );
    assert!(
        d.magnet
            .starts_with(&format!("magnet:?xt=urn:btih:{}", ih(7)))
    );
    assert_eq!(
        (d.comments.len(), d.comments_total),
        (1, Some(1)),
        "accounts the owner blocks are left out"
    );
    assert_eq!(
        (d.trust.score, d.liveness, d.description.as_str()),
        (0, Some(live), "about it")
    );

    // The best trust is shown, with the dict beside it.
    put_trust(pool, &key(&b), &score(&b, 40, "AGE"))
        .await
        .unwrap();
    dht_torrent(pool, 7, FILM, MKV).await;
    let d = get().await;
    assert!(d.has_dict);
    let d = d.finish(NOW, None, None, None);
    assert_eq!(
        (d.summary.title.as_str(), d.summary.trust, d.trust.score),
        ("Late", 40, 40)
    );
    assert_eq!(
        (d.summary.origin, d.summary.seeders, d.files.len()),
        (Origin::Both, None, 2)
    );
    assert_eq!(d.dht.unwrap().title, FILM);
    // A seed check asks every tracker, those of blocked publishers too.
    assert_eq!(trackers_of(pool, &hash(7)).await.unwrap().unwrap().len(), 4);
}

/// Anybody can write any number of comments: an answer holds the newest 500, and how many there are.
#[tokio::test]
async fn a_detail_page_holds_the_newest_comments_and_their_number() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let [a, troll] = [(); 2].map(|()| Keys::generate());
    let listings = [1, 2].map(|n| tor(&a, now() - n, 7, "Commented", &[]));
    page(pool, &listings).await;
    // Comment n is written at second n, on one of the two listings; one in ten by an account that is
    // blocked later.
    let write = async |from: i64, to: i64| {
        sqlx::query(
            "WITH new AS (
                 SELECT n, sha256(n::text::bytea) AS id, CASE WHEN n % 10 = 0 THEN $3 ELSE $4 END AS who
                 FROM generate_series($1::bigint, $2) n
             ), ev AS (
                 INSERT INTO events (id, pubkey, created_unix, kind, raw, tags)
                 SELECT id, who, n, 2004, '{}', '{}' FROM new
             )
             INSERT INTO comments (event_id, pubkey, torrent_event_id, created_unix, kind, content)
             SELECT id, who, CASE WHEN n % 2 = 0 THEN $5 ELSE $6 END, n, 2004, 'c' || n FROM new",
        )
        .bind(from)
        .bind(to)
        .bind(key(&troll))
        .bind(key(&a))
        .bind(id(&listings[0]))
        .bind(id(&listings[1]))
        .execute(pool)
        .await
        .unwrap();
    };
    let get = async || {
        let d = torrent_detail(pool, &hash(7)).await.unwrap().unwrap();
        let d = d.finish(NOW, None, None, None);
        let at: Vec<i64> = d.comments.iter().map(|c| c.created_at).collect();
        (at, d.comments_total)
    };
    write(1, 500).await;
    assert_eq!(get().await, ((1..=500).collect(), Some(500)));
    write(501, 1200).await;
    assert_eq!(get().await, ((701..=1200).collect(), Some(1200)));
    block_account(pool, &troll).await;
    let (at, total) = get().await;
    assert_eq!((at.len(), total), (500, Some(1080)));
    assert!(at.is_sorted() && at.iter().all(|n| n % 10 != 0));
    assert_eq!((at[0], at[499]), (645, 1199));
}

#[tokio::test]
async fn the_detail_of_a_dht_torrent() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let id = dht_torrent(pool, 1, FILM, MKV).await;
    let d = torrent_detail(pool, &hash(1)).await.unwrap().unwrap();
    assert_eq!((d.id, d.has_dict), (id, true));
    let d = d.finish(NOW, None, None, None);
    let s = &d.summary;
    assert_eq!(
        (s.title.as_str(), s.category, s.origin),
        (FILM, Category::Video, Origin::Dht)
    );
    assert_eq!(
        (s.total_size, s.file_count, s.publisher_count),
        (Some(1_500_001_000), 2, 0)
    );
    assert_eq!(
        (s.pubkey.as_str(), s.event_id.as_str(), s.trust),
        ("", "", 0)
    );
    let dht = d.dht.as_ref().unwrap();
    assert_eq!(
        (dht.first_seen, dht.discovered_via.as_str()),
        (s.created_at, "sample")
    );
    assert_eq!(d.files.len(), 2);
    assert_eq!(d.trust.factors[0].code, "dht");
    assert_eq!(trackers_of(pool, &hash(1)).await.unwrap(), Some(vec![]));

    // Listed by a publisher the owner blocks: still the dict. Without a dict: nothing.
    let k = Keys::generate();
    page(
        pool,
        &[
            tor(&k, now(), 1, "Mine", &[]),
            tor(&k, now(), 2, "Mine too", &[]),
        ],
    )
    .await;
    block_account(pool, &k).await;
    let d = torrent_detail(pool, &hash(1))
        .await
        .unwrap()
        .unwrap()
        .finish(NOW, None, None, None);
    assert_eq!(
        (d.summary.title.as_str(), d.summary.origin),
        (FILM, Origin::Dht)
    );
    assert!(torrent_detail(pool, &hash(2)).await.unwrap().is_none());
    assert!(torrent_detail(pool, &hash(3)).await.unwrap().is_none());
    assert_eq!(trackers_of(pool, &hash(2)).await.unwrap().unwrap().len(), 1);
    assert_eq!(trackers_of(pool, &hash(3)).await.unwrap(), None);
}

// ---------------------------------------------------------------------------------------------
// Measurements
// ---------------------------------------------------------------------------------------------

/// Commits and WAL bytes of the whole server so far; other tests must not run at the same time.
async fn work(pool: &PgPool) -> (i64, i64) {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query_as(
        "SELECT (SELECT xact_commit FROM pg_stat_database WHERE datname = current_database()),
                pg_wal_lsn_diff(pg_current_wal_insert_lsn(), '0/0')::bigint",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// What a page of 500 torrent events costs, then the same page again:
/// `cargo test --release -p magnetar-server --test it db_nostr::page_benchmark -- --ignored --nocapture`
/// The test server runs with `fsync=off`: commits cost nothing there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn page_benchmark() {
    const PAGES: usize = 20;
    let Some(new) = test_db().await else { return };
    let authors: Vec<Keys> = (0..20).map(|_| Keys::generate()).collect();
    let t = now() - 100_000;
    let pages: Vec<Vec<RawEvent>> = (0..PAGES)
        .map(|p| {
            (0..500)
                .map(|i| {
                    let n = p * 500 + i;
                    let title = format!("Some.Show.{n}.S01E02.1080p.WEB.x264-GRP");
                    let files: Vec<String> =
                        (0..10).map(|f| format!("{title}/part{f}.mkv")).collect();
                    let mut tags: Vec<Vec<&str>> =
                        vec![vec!["t", "video"], vec!["i", "imdb:tt0133093"]];
                    tags.extend(files.iter().map(|f| vec!["file", f.as_str(), "700000000"]));
                    let tags: Vec<&[&str]> = tags.iter().map(|t| &t[..]).collect();
                    tor(&authors[n % 20], t + n as i64, n as u64, &title, &tags)
                })
                .collect()
        })
        .collect();
    let mut verify = std::time::Duration::ZERO;
    for ev in &pages[0] {
        let start = std::time::Instant::now();
        ev.verify().unwrap();
        verify += start.elapsed();
    }
    println!(
        "signatures of 500 events: {:.0} ms",
        verify.as_secs_f64() * 1000.0
    );
    let crawl = new.pools().await.crawl;
    for round in ["new events", "the same again"] {
        let before = work(new.pool()).await;
        let start = std::time::Instant::now();
        let mut ends: HashMap<bool, usize> = HashMap::new();
        for p in &pages {
            for o in ingest_page(&crawl, p, now(), &|| ()).await.unwrap() {
                *ends.entry(o == Inserted).or_default() += 1;
            }
        }
        let took = start.elapsed();
        let after = work(new.pool()).await;
        report(round, took, before, after, PAGES);
        assert_eq!(ends.len(), 1);
    }
}

fn report(
    what: &str,
    took: std::time::Duration,
    before: (i64, i64),
    after: (i64, i64),
    pages: usize,
) {
    let per = |n: i64| n / pages as i64;
    println!(
        "{what}: {:.0} ms, {} commits, {} kB of WAL per page of 500",
        took.as_secs_f64() * 1000.0 / pages as f64,
        per(after.0 - before.0),
        per(after.1 - before.1) / 1000,
    );
}

/// The numbers and a new score of a publisher with 300,000 listings:
/// `cargo test --release -p magnetar-server --test it db_nostr::trust_benchmark -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn trust_benchmark() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let k = Keys::generate();
    many_listings(pool, &k, 300_000).await;
    sqlx::query("VACUUM ANALYZE listings, events")
        .execute(pool)
        .await
        .unwrap();
    let time = async |what: &str, f: std::pin::Pin<Box<dyn Future<Output = ()> + '_>>| {
        let start = std::time::Instant::now();
        f.await;
        println!("{what}: {:.0} ms", start.elapsed().as_secs_f64() * 1000.0);
    };
    for _ in 0..2 {
        time(
            "publisher_stats",
            Box::pin(async {
                assert_eq!(
                    publisher_stats(pool, &key(&k)).await.unwrap().torrent_count,
                    300_000
                )
            }),
        )
        .await;
    }
    time(
        "publishers",
        Box::pin(async { drop(Publishers::default().top(pool, 500).await.unwrap()) }),
    )
    .await;
    for (what, s) in [("new score", 40), ("same score", 40)] {
        time(
            what,
            Box::pin(async {
                put_trust(pool, &key(&k), &score(&k, s, "AGE"))
                    .await
                    .unwrap()
            }),
        )
        .await;
    }
    sqlx::query("UPDATE trust_cache SET listings_done = false")
        .execute(pool)
        .await
        .unwrap();
    time(
        "walk without a change",
        Box::pin(async { assert_eq!(finish(pool).await.unwrap(), 0) }),
    )
    .await;
}
