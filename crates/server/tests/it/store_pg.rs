//! What the search makes of the stored listings, read through [`PgStore`] (needs
//! MAGNETAR_TEST_DATABASE_URL, else SKIPPED).

use crate::common;

use common::fixtures::{Listed, listing};
use common::*;
use magnetar_core::model::*;
use magnetar_core::query::{SearchQuery, Sort};
use magnetar_core::store::{Store, keys};
use magnetar_core::trust::event_trust;
use magnetar_server::PgStore;
use magnetar_server::db::liveness::record_forced;

fn q(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        min_trust: Some(0),
        descending: true,
        ..Default::default()
    }
}

fn titles(page: &magnetar_core::query::SearchPage) -> Vec<String> {
    page.hits.iter().map(|h| h.title.clone()).collect()
}

/// A listing of a publisher nobody scored: its trust is the event's own proof of work.
async fn put(s: &PgStore, t: T) -> Listed {
    let unknown = TrustScore {
        pubkey: String::new(),
        score: 0,
        factors: Vec::new(),
        root: None,
        computed_at: 0,
        graph_version: 0,
    };
    let trust = i16::from(event_trust(&unknown, t.p.pow_bits));
    let l = listing(&s.pools().crawl, t).await;
    sqlx::query("UPDATE listings SET trust = $2 WHERE id = $1")
        .bind(l.listing_id)
        .bind(trust)
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    l
}

/// Store a seed check of a stored torrent, as a forced check does.
async fn answer(s: &PgStore, l: &Liveness) {
    let stored = record_forced(&s.pools().crawl, true, l).await.unwrap();
    assert!(stored, "{}", l.infohash);
}

fn live(infohash: u64, seeders: Option<u32>, dht: Option<u32>) -> Liveness {
    Liveness {
        infohash: ih(infohash),
        seeders,
        leechers: seeders.map(|_| 1),
        completed: None,
        dht_peers_est: dht,
        source: LivenessSource::Udp,
        trackers_ok: 1,
        trackers_failed: 0,
        checked_at: NOW - 10,
        expires_at: NOW + 100,
    }
}

/// What the store reads back of an event page: publishers, comment authors, counts; a NUL in a
/// comment stays in the event.
#[tokio::test]
async fn the_store_reads_what_a_page_wrote() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let [a, b] = [(); 2].map(|()| nostr::prelude::Keys::generate());
    let now = magnetar_core::now();
    let release = |k: &nostr::prelude::Keys, n: u64| {
        let tags = vec![
            vec!["title".into(), format!("Release {n}")],
            vec!["x".into(), ih(n)],
        ];
        signed(k, 2003, tags, "")
    };
    let first = release(&a, 1);
    let comment = signed(
        &b,
        2004,
        vec![vec!["e".into(), first.id.clone()]],
        "thanks\0!",
    );
    let events = [first.clone(), release(&a, 2), comment.clone()];
    s.ingest_page(&events, now).await.unwrap();
    let (a, b) = (a.public_key().to_hex(), b.public_key().to_hex());
    assert_eq!(s.publishers(10).await.unwrap(), std::slice::from_ref(&a));
    assert!(s.has_event(&first.id).await.unwrap());
    let authors = [b.clone(), hex64(301)];
    assert_eq!(s.comment_authors_on(&a, &authors).await.unwrap(), [b]);
    let raw = s.get_raw_events(std::slice::from_ref(&comment.id)).await;
    assert_eq!(raw.unwrap(), [comment]);
    let st = s.stats().await.unwrap();
    assert_eq!(
        (st.torrents, st.events, st.publishers, st.comments),
        (2, 3, 1, 1)
    );
    assert!(st.db_bytes > 0);
}

#[tokio::test]
async fn search_filters() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let ix = TestIndex::of(s).await;
    put(
        s,
        torrent(1, 1, NOW - 300, 1, "video small")
            .cat(Category::Video)
            .size(100),
    )
    .await;
    put(
        s,
        torrent(2, 1, NOW - 200, 2, "video big")
            .cat(Category::Video)
            .size(10_000),
    )
    .await;
    put(
        s,
        torrent(3, 1, NOW - 100, 3, "audio unknown size").cat(Category::Audio),
    )
    .await;
    put(
        s,
        torrent(4, 2, NOW - 50, 4, "pow bot")
            .cat(Category::Anime)
            .pow(21),
    )
    .await;

    let mut f = q("");
    f.categories = vec![Category::Video];
    assert_eq!(ix.search(&f, NOW).await.unwrap().total, 2);
    f.categories = vec![Category::Video, Category::Audio];
    assert_eq!(ix.search(&f, NOW).await.unwrap().total, 3);

    let mut f = q("");
    f.min_size = Some(500);
    assert_eq!(
        titles(&ix.search(&f, NOW).await.unwrap()),
        vec!["video big"]
    );
    f.min_size = None;
    f.max_size = Some(500);
    assert_eq!(
        titles(&ix.search(&f, NOW).await.unwrap()),
        vec!["video small"]
    );

    let mut f = q("");
    f.since = Some(NOW - 200);
    f.until = Some(NOW - 100);
    let mut got = titles(&ix.search(&f, NOW).await.unwrap());
    got.sort();
    assert_eq!(got, vec!["audio unknown size", "video big"]);

    // Trust: default threshold 20 from settings; pow 21 => bonus 20 passes, the rest is 0.
    let mut f = q("");
    f.min_trust = None;
    assert_eq!(titles(&ix.search(&f, NOW).await.unwrap()), vec!["pow bot"]);
    s.set_setting(keys::TRUST_THRESHOLD, "0").await.unwrap();
    assert_eq!(ix.search(&f, NOW).await.unwrap().total, 4);
    f.min_trust = Some(21);
    assert_eq!(ix.search(&f, NOW).await.unwrap().total, 0);

    // Blocked publishers are excluded even with min_trust 0; trusted ones pass any threshold.
    s.set_override(&hex64(1), Some(OverrideAction::Block))
        .await
        .unwrap();
    assert_eq!(
        titles(&ix.search(&q(""), NOW).await.unwrap()),
        vec!["pow bot"]
    );
    s.set_override(&hex64(1), Some(OverrideAction::Trust))
        .await
        .unwrap();
    let mut f = q("");
    f.min_trust = Some(90);
    assert_eq!(ix.search(&f, NOW).await.unwrap().total, 3);
    assert_eq!(
        s.overrides().await.unwrap(),
        vec![(hex64(1), OverrideAction::Trust)]
    );
    s.set_override(&hex64(1), None).await.unwrap();
    assert!(s.overrides().await.unwrap().is_empty());
}

#[tokio::test]
async fn search_liveness_filters() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let ix = TestIndex::of(s).await;
    for (n, title) in [
        (1, "dead fresh"),
        (2, "dead stale"),
        (3, "alive"),
        (4, "unknown"),
        (5, "dht only"),
    ] {
        put(s, torrent(n, 1, NOW - n as i64, n, title)).await;
    }
    answer(s, &live(1, Some(0), None)).await;
    answer(s, &live(2, Some(0), None)).await;
    answer(s, &live(3, Some(7), None)).await;
    answer(s, &live(5, None, Some(3))).await;
    // The answer for 2 is past its end.
    sqlx::query(
        "UPDATE liveness SET fresh_until = to_timestamp($2)
         WHERE torrent_id = (SELECT id FROM torrents WHERE infohash = decode($1, 'hex'))",
    )
    .bind(ih(2))
    .bind(NOW - 1)
    .execute(&s.pools().crawl)
    .await
    .unwrap();
    assert_eq!(
        s.get_liveness(&ih(3)).await.unwrap().unwrap().seeders,
        Some(7)
    );

    let all = ix.search(&q(""), NOW).await.unwrap();
    let dead: Vec<_> = all
        .hits
        .iter()
        .map(|h| (h.title.as_str(), h.dead))
        .collect();
    assert!(dead.contains(&("dead fresh", Some(true))));
    assert!(dead.contains(&("dead stale", None)));
    assert!(dead.contains(&("alive", Some(false))));
    assert!(dead.contains(&("unknown", None)));

    let mut f = q("");
    f.hide_dead = true;
    let mut got = titles(&ix.search(&f, NOW).await.unwrap());
    got.sort();
    // The last answer counts, however old it is.
    assert_eq!(got, vec!["alive", "dht only", "unknown"]);

    let mut f = q("");
    f.min_seeders = Some(1);
    let mut got = titles(&ix.search(&f, NOW).await.unwrap());
    got.sort();
    assert_eq!(got, vec!["alive", "dht only"]);

    // Seeders sort: unknown last in both directions.
    let mut f = q("");
    f.sort = Sort::Seeders;
    let got = titles(&ix.search(&f, NOW).await.unwrap());
    assert_eq!(&got[..2], &["alive", "dht only"]);
    assert_eq!(got.last().map(String::as_str), Some("unknown"));
    f.descending = false;
    let got = titles(&ix.search(&f, NOW).await.unwrap());
    assert_eq!(got.last().map(String::as_str), Some("unknown"));
}

#[tokio::test]
async fn search_sorts_and_paging() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let ix = TestIndex::of(s).await;
    put(s, torrent(1, 1, NOW - 30, 1, "linux alpha").size(300)).await;
    put(s, torrent(2, 1, NOW - 20, 2, "linux beta")).await;
    put(s, torrent(3, 1, NOW - 10, 3, "linux gamma linux").size(100)).await;

    let mut f = q("");
    f.sort = Sort::Date;
    assert_eq!(
        titles(&ix.search(&f, NOW).await.unwrap()),
        vec!["linux gamma linux", "linux beta", "linux alpha"]
    );
    f.descending = false;
    assert_eq!(
        titles(&ix.search(&f, NOW).await.unwrap()),
        vec!["linux alpha", "linux beta", "linux gamma linux"]
    );

    let mut f = q("");
    f.sort = Sort::Size;
    assert_eq!(
        titles(&ix.search(&f, NOW).await.unwrap()),
        vec!["linux alpha", "linux gamma linux", "linux beta"]
    );
    f.descending = false;
    assert_eq!(
        titles(&ix.search(&f, NOW).await.unwrap()),
        vec!["linux gamma linux", "linux alpha", "linux beta"]
    );

    // Relevance (default sort with text): the repeated term counts more.
    let page = ix.search(&q("linux"), NOW).await.unwrap();
    assert_eq!(page.hits[0].title, "linux gamma linux");
    assert!(page.hits.windows(2).all(|w| w[0].rank >= w[1].rank));
    // Relevance without text falls back to date.
    let mut f = q("  ");
    f.sort = Sort::Relevance;
    assert_eq!(
        ix.search(&f, NOW).await.unwrap().hits[0].title,
        "linux gamma linux"
    );

    let mut f = q("");
    f.limit = 2;
    let p1 = ix.search(&f, NOW).await.unwrap();
    assert_eq!((p1.hits.len(), p1.total), (2, 3));
    f.offset = 2;
    let p2 = ix.search(&f, NOW).await.unwrap();
    assert_eq!((p2.hits.len(), p2.total), (1, 3));
    assert_eq!(p2.hits[0].title, "linux alpha");
}

#[tokio::test]
async fn grouping_by_infohash() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let ix = TestIndex::of(s).await;
    // Same infohash published three times; publisher 2 is earliest, publisher 3 has PoW.
    put(s, torrent(1, 1, NOW - 10, 7, "copy late")).await;
    put(s, torrent(2, 2, NOW - 50, 7, "copy early")).await;
    put(s, torrent(3, 3, NOW - 5, 7, "copy pow").pow(24)).await;
    put(s, torrent(4, 1, NOW - 1, 8, "different")).await;

    let page = ix.search(&q(""), NOW).await.unwrap();
    assert_eq!(page.total, 2);
    let g = page.hits.iter().find(|h| h.infohash == ih(7)).unwrap();
    assert_eq!(g.title, "copy pow", "highest trust wins");
    assert_eq!(g.publisher_count, 3);
    assert_eq!(g.trust, 25);
    assert_eq!(g.npub, npub(&hex64(3)));
    assert!(g.npub.starts_with("npub1"));

    // Without the PoW copy (blocked) the earliest wins.
    s.set_override(&hex64(3), Some(OverrideAction::Block))
        .await
        .unwrap();
    let page = ix.search(&q("copy"), NOW).await.unwrap();
    assert_eq!(titles(&page), vec!["copy early"]);
    assert_eq!(page.hits[0].publisher_count, 2);
}

#[tokio::test]
async fn trust_denormalisation_and_graph_version() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let ix = TestIndex::of(s).await;
    put(s, torrent(1, 1, NOW - 10, 1, "no pow")).await;
    put(s, torrent(2, 1, NOW - 9, 2, "pow 16").pow(16)).await;
    put(s, torrent(3, 2, NOW - 8, 3, "other publisher")).await;

    let score = |score: u8, code: &str| TrustScore {
        pubkey: hex64(1),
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
    };
    s.put_trust(&score(40, "FOLLOW_D2")).await.unwrap();
    assert_eq!(
        s.get_trust(&hex64(1)).await.unwrap(),
        Some(score(40, "FOLLOW_D2"))
    );
    assert_eq!(s.get_trust(&hex64(2)).await.unwrap(), None);
    let ix = &ix;
    let trust_of = |title: &'static str| async move {
        let page = ix.search(&q(title), NOW).await.unwrap();
        page.hits
            .into_iter()
            .find(|h| h.title == title)
            .unwrap()
            .trust
    };
    assert_eq!(trust_of("no pow").await, 40);
    assert_eq!(trust_of("pow 16").await, 52); // 40 + 25*8/16
    assert_eq!(trust_of("other publisher").await, 0);

    // A pinned score ignores PoW.
    s.put_trust(&score(0, "BLOCKED")).await.unwrap();
    assert_eq!(trust_of("pow 16").await, 0);
    s.put_trust(&score(95, "FOLLOW_D1")).await.unwrap();
    assert_eq!(trust_of("pow 16").await, 100);
}

/// The fixtures of real relays, ingested and searched: every torrent is found, adult ones only
/// when asked for (D52).
#[tokio::test]
async fn adult_fixtures_are_hidden_by_default() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let ix = TestIndex::of(&s).await;
    let now = magnetar_core::now();
    for f in ["kind2003_sample.jsonl", "kind2004_sample.jsonl"] {
        s.ingest_page(&fixture_events(f), now).await.unwrap();
    }
    let st = s.stats().await.unwrap();
    assert!(st.torrents > 0);
    let all = SearchQuery {
        include_adult: true,
        ..q("")
    };
    assert_eq!(ix.search(&all, now).await.unwrap().total, st.torrents);
    let adult: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT torrent_id) FROM listings WHERE category = 'porn'",
    )
    .fetch_one(&s.pools().crawl)
    .await
    .unwrap();
    assert!(adult > 0, "the fixtures include adult torrents");
    let default = ix.search(&q(""), now).await.unwrap();
    assert_eq!(default.total, st.torrents - adult as u64);
}
