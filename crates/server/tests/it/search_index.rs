//! Tantivy search index (D43): filters, sorts and grouping, text matching, near-real-time updates,
//! rebuild/resume, facets, counters, latency. Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED),
//! except the in-memory latency test.

use crate::common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::fixtures::{checked, dht_torrent, dict, listing};
use common::*;
use magnetar_core::model::*;
use magnetar_core::query::{SearchPage, SearchQuery, Sort};
use magnetar_core::store::Store;
use magnetar_server::PgStore;
use magnetar_server::db::feed::Feed;
use magnetar_server::db::torrents::{Dict, Supply, insert_dicts};
use magnetar_server::search_index::schema::IndexDoc;
use magnetar_server::search_index::source::Source;
use magnetar_server::search_index::{self, SearchIndex, index_query};

fn q(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        min_trust: Some(0),
        descending: true,
        ..Default::default()
    }
}

fn titles(page: &SearchPage) -> Vec<String> {
    page.hits.iter().map(|h| h.title.clone()).collect()
}

fn temp_index_dir() -> PathBuf {
    std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>()))
}

/// A listing with its event; returns the torrent's id.
async fn put(s: &PgStore, t: T) -> i64 {
    listing(&s.pools().crawl, t).await.torrent_id
}

/// A listing with its publisher's trust, as ingest stores it.
async fn put_trusted(s: &PgStore, t: T, trust: i16) -> i64 {
    let l = listing(&s.pools().crawl, t).await;
    sql(
        s,
        "UPDATE listings SET trust = $2 WHERE id = $1",
        l.listing_id,
        i64::from(trust),
    )
    .await;
    l.torrent_id
}

async fn sql(s: &PgStore, query: &'static str, a: i64, b: i64) {
    let r = sqlx::query(query)
        .bind(a)
        .bind(b)
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    assert_eq!(r.rows_affected(), 1, "{query}");
}

/// An answer of the DHT only: peers, no seed count.
async fn dht_answered(s: &PgStore, torrent_id: i64, peers: i64) {
    checked(&s.pools().crawl, torrent_id, 0).await;
    sql(
        s,
        "UPDATE liveness SET source = 'dht', seeders = NULL, leechers = NULL,
             dht_peers_est = $2::int, indexed_peers = $2::int
         WHERE torrent_id = $1",
        torrent_id,
        peers,
    )
    .await;
}

/// The infohashes of a page in its order, as `ih` takes them.
fn numbers(p: &SearchPage) -> Vec<u64> {
    p.hits
        .iter()
        .map(|h| u64::from_str_radix(&h.infohash, 16).unwrap())
        .collect()
}

#[tokio::test]
async fn filters_sorts_and_grouping() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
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
    let pow = torrent(4, 2, NOW - 50, 4, "pow bot").cat(Category::Anime);
    put_trusted(s, pow.pow(21), 20).await;
    // Same infohash three times: publisher 6 is earliest, 7 has PoW (highest trust).
    put(s, torrent(5, 5, NOW - 10, 7, "copy late")).await;
    put(s, torrent(6, 6, NOW - 60, 7, "copy early")).await;
    put_trusted(s, torrent(7, 7, NOW - 5, 7, "copy pow").pow(24), 25).await;
    for (n, title) in [
        (11, "dead fresh"),
        (12, "dead stale"),
        (13, "alive"),
        (14, "dht only"),
    ] {
        let id = put(s, torrent(n, 3, NOW - n as i64, n, title).size(n * 10)).await;
        match n {
            11 | 12 => checked(&s.pools().crawl, id, 0).await,
            13 => checked(&s.pools().crawl, id, 7).await,
            _ => dht_answered(s, id, 3).await,
        }
        if n == 12 {
            // An answer that is old at the `NOW` of the searches.
            sql(
                s,
                "UPDATE liveness SET fresh_until = to_timestamp($2) WHERE torrent_id = $1",
                id,
                NOW - 1,
            )
            .await;
        }
    }
    let ix = TestIndex::of(s).await;
    assert_eq!(ix.idx.num_docs(), 9);

    // What the SQL search of the time answered, case by case: total and order.
    let mut cases: Vec<(SearchQuery, u64, Vec<u64>)> = Vec::new();
    let mut case = |f: SearchQuery, total: u64, want: &[u64]| cases.push((f, total, want.to_vec()));
    for (sort, down, up) in [
        (
            Sort::Date,
            [7, 11, 12, 13, 14, 4, 3, 2, 1],
            [1, 2, 3, 4, 14, 13, 12, 11, 7],
        ),
        // Unknown sizes and counts come last in both directions, ties by date.
        (
            Sort::Size,
            [2, 14, 13, 12, 11, 1, 7, 4, 3],
            [1, 11, 12, 13, 14, 2, 7, 4, 3],
        ),
        (
            Sort::Seeders,
            [13, 14, 11, 12, 7, 4, 3, 2, 1],
            [11, 12, 14, 13, 7, 4, 3, 2, 1],
        ),
    ] {
        for (descending, want) in [(true, down), (false, up)] {
            let mut f = q("");
            f.sort = sort;
            f.descending = descending;
            case(f, 9, &want);
        }
    }
    let mut f = q("");
    f.categories = vec![Category::Video, Category::Audio];
    case(f, 3, &[3, 2, 1]);
    let mut f = q("");
    f.min_size = Some(500);
    case(f.clone(), 1, &[2]);
    f.min_size = None;
    f.max_size = Some(500);
    case(f, 5, &[11, 12, 13, 14, 1]);
    // Date, size and category bounds apply to the canonical event (D43).
    let mut f = q("");
    f.since = Some(NOW - 200);
    f.until = Some(NOW - 50);
    f.categories = vec![Category::Video, Category::Audio, Category::Anime];
    case(f, 3, &[4, 3, 2]);
    let mut f = q("");
    f.hide_dead = true;
    // By the last answer, however old: 12 is hidden, and its page calls it unknown.
    case(f, 7, &[7, 13, 14, 4, 3, 2, 1]);
    let mut f = q("");
    f.min_seeders = Some(1);
    case(f, 2, &[13, 14]);
    let mut f = q("");
    f.min_trust = None; // setting default 20: only the PoW events pass
    case(f.clone(), 2, &[7, 4]);
    f.min_trust = Some(21);
    case(f, 1, &[7]);
    let mut f = q("");
    f.limit = 3;
    f.offset = 2;
    case(f, 9, &[12, 13, 14]);
    let mut f = q("copy");
    f.sort = Sort::Date;
    case(f, 1, &[7]);

    for (i, (c, total, want)) in cases.iter().enumerate() {
        let p = s.search(c, NOW).await.unwrap();
        assert_eq!((p.total, &numbers(&p)), (*total, want), "case {i}: {c:?}");
        for (n, h) in want.iter().zip(&p.hits) {
            // Only publishers with an event at the threshold are counted.
            let copies = if c.min_trust == Some(0) { 3 } else { 1 };
            let facts = match n {
                1 => ("video small", 0, 1, None, None),
                2 => ("video big", 0, 1, None, None),
                3 => ("audio unknown size", 0, 1, None, None),
                4 => ("pow bot", 20, 1, None, None),
                7 => ("copy pow", 25, copies, None, None),
                11 => ("dead fresh", 0, 1, Some(true), Some(0)),
                12 => ("dead stale", 0, 1, None, Some(0)),
                13 => ("alive", 0, 1, Some(false), Some(7)),
                14 => ("dht only", 0, 1, Some(false), None),
                n => panic!("{n}"),
            };
            assert_eq!(
                (
                    h.title.as_str(),
                    h.trust,
                    h.publisher_count,
                    h.dead,
                    h.seeders
                ),
                facts,
                "case {i}"
            );
        }
    }

    let g = s.search(&q("copy"), NOW).await.unwrap();
    assert_eq!(titles(&g), vec!["copy pow"], "highest trust wins");
    assert_eq!(g.hits[0].publisher_count, 3);
    assert_eq!(g.hits[0].npub, npub(&hex64(7)));

    // Overrides are baked into the documents: block removes that publisher's events (the
    // earliest remaining event becomes canonical), trust passes any threshold.
    s.set_override(&hex64(7), Some(OverrideAction::Block))
        .await
        .unwrap();
    s.set_override(&hex64(1), Some(OverrideAction::Trust))
        .await
        .unwrap();
    ix.sync().await;
    let mut f = q("");
    f.min_trust = Some(90);
    let after_block = [11, 12, 13, 14, 4, 7, 3, 2, 1];
    for (c, want) in [
        (q("copy"), &[7][..]),
        (q(""), &after_block[..]),
        (f, &[3, 2, 1]),
    ] {
        let p = s.search(&c, NOW).await.unwrap();
        assert_eq!(
            (p.total, &numbers(&p)[..]),
            (want.len() as u64, want),
            "{c:?}"
        );
    }
    let g = s.search(&q("copy"), NOW).await.unwrap();
    assert_eq!(titles(&g), vec!["copy early"]);
    assert_eq!((g.hits[0].publisher_count, g.hits[0].trust), (2, 0));
    s.set_override(&hex64(7), None).await.unwrap();
    ix.sync().await;
    assert_eq!(
        titles(&s.search(&q("copy"), NOW).await.unwrap()),
        vec!["copy pow"]
    );
}

#[tokio::test]
async fn text_matching() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    put(
        s,
        torrent(1, 1, NOW - 100, 1, "Big.Buck.Bunny.2008.1080p.x264-GRP"),
    )
    .await;
    put(s, torrent(2, 1, NOW - 90, 2, "Ubuntu 24.04 desktop amd64")).await;
    put(
        s,
        torrent(3, 1, NOW - 80, 3, "Unrelated").desc("A story about rabbits and carrots"),
    )
    .await;
    put(
        s,
        torrent(4, 1, NOW - 70, 4, "Pack").files(&[
            ("Season.01/Show.S01E01.mkv", 1),
            ("Season.01/Show.S01E02.mkv", 1),
        ]),
    )
    .await;
    put(
        s,
        torrent(5, 1, NOW - 60, 5, "L'Été.Meurtrier.1983.FRENCH.1080p"),
    )
    .await;
    put(s, torrent(6, 1, NOW - 50, 6, "The Lord of the Rings")).await;
    put(s, torrent(7, 1, NOW - 40, 7, "Le Seigneur des Anneaux")).await;
    put(
        s,
        torrent(8, 1, NOW - 30, 8, "Interstellar.2014.2160p.REMUX"),
    )
    .await;
    // "bunny" only in a file name: ranks below the title hit, says which file matched.
    put(
        s,
        torrent(9, 1, NOW - 20, 9, "Blender open movies").files(&[
            ("docs/readme.txt", 1),
            ("Open.Movies/Big.Buck.Bunny.mp4", 1),
        ]),
    )
    .await;
    let _ix = TestIndex::of(s).await;

    let page = s.search(&q("bunny 1080p"), NOW).await.unwrap();
    assert_eq!(titles(&page), vec!["Big.Buck.Bunny.2008.1080p.x264-GRP"]);
    assert_eq!((page.total, page.total_is_lower_bound), (1, false));
    assert_eq!(page.source, "server");
    assert_eq!(page.hits[0].matched_file, None);

    let page = s.search(&q("big buck bun"), NOW).await.unwrap();
    assert_eq!(
        titles(&page),
        vec!["Big.Buck.Bunny.2008.1080p.x264-GRP", "Blender open movies"],
        "title hits rank above file-only hits"
    );
    assert_eq!(
        page.hits[1].matched_file.as_deref(),
        Some("Open.Movies/Big.Buck.Bunny.mp4")
    );
    assert!(page.hits[0].rank > page.hits[1].rank);

    // Typos: distance 1 from 5 letters, 2 from 8; none on short words or words with digits.
    assert_eq!(
        titles(&s.search(&q("ubunto"), NOW).await.unwrap()),
        vec!["Ubuntu 24.04 desktop amd64"]
    );
    assert_eq!(
        titles(&s.search(&q("intersteller"), NOW).await.unwrap()),
        vec!["Interstellar.2014.2160p.REMUX"]
    );
    assert_eq!(
        titles(&s.search(&q("instelar"), NOW).await.unwrap()),
        Vec::<String>::new()
    );
    assert_eq!(s.search(&q("buk"), NOW).await.unwrap().total, 0);
    assert_eq!(s.search(&q("2009"), NOW).await.unwrap().total, 0);
    // Prefix on the last word only, from 3 letters.
    assert_eq!(s.search(&q("ubu"), NOW).await.unwrap().total, 1);
    assert_eq!(s.search(&q("ub"), NOW).await.unwrap().total, 0);
    assert_eq!(s.search(&q("ubu desktop"), NOW).await.unwrap().total, 0);
    // Description (lower weight), with the last word as a prefix.
    assert_eq!(
        titles(&s.search(&q("rabbit"), NOW).await.unwrap()),
        vec!["Unrelated"]
    );
    let page = s.search(&q("rabbit"), NOW).await.unwrap();
    assert_eq!(
        page.hits[0].matched_file, None,
        "a description hit names no file"
    );
    // File names, matched file reported.
    let page = s.search(&q("s01e02"), NOW).await.unwrap();
    assert_eq!(titles(&page), vec!["Pack"]);
    assert_eq!(
        page.hits[0].matched_file.as_deref(),
        Some("Season.01/Show.S01E02.mkv")
    );
    // Accent and case folding.
    for t in ["ete meurtrier", "ÉTÉ", "été meurtrier"] {
        assert_eq!(
            titles(&s.search(&q(t), NOW).await.unwrap()),
            vec!["L'Été.Meurtrier.1983.FRENCH.1080p"],
            "{t}"
        );
    }
    // Stop words are words like any other.
    assert_eq!(
        titles(&s.search(&q("the lord of the"), NOW).await.unwrap()),
        vec!["The Lord of the Rings"]
    );
    assert_eq!(
        titles(&s.search(&q("le seigneur des"), NOW).await.unwrap()),
        vec!["Le Seigneur des Anneaux"]
    );
    // Junk does not error; matches nothing that has no word.
    assert_eq!(s.search(&q("'):*&|!"), NOW).await.unwrap().total, 9);
    assert_eq!(s.search(&q("zzzzqqq"), NOW).await.unwrap().total, 0);
    // Relevance without text falls back to date.
    let mut f = q("");
    f.sort = Sort::Relevance;
    assert_eq!(
        s.search(&f, NOW).await.unwrap().hits[0].title,
        "Blender open movies"
    );
}

#[tokio::test]
async fn changes_reach_the_index_within_seconds() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let first = put(s, torrent(1, 1, NOW - 100, 1, "first release")).await;
    // Commits every second, so that the loop's tests are short.
    let dir = temp_index_dir();
    let options = search_index::Options {
        commit_every: Duration::from_secs(1),
        ..Default::default()
    };
    let idx = SearchIndex::open_with(s.feed(), dir.clone(), options)
        .await
        .unwrap();
    assert!(!idx.is_ready());
    search_index::build(s.feed(), &idx).await.unwrap();
    assert!(idx.is_ready());
    s.attach_search_index(idx.clone());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let looper = tokio::spawn(search_index::index_loop(
        s.feed().clone(),
        idx.clone(),
        stop_rx,
    ));

    async fn until<F: AsyncFn() -> bool>(what: &str, f: F) {
        let started = Instant::now();
        while !f().await {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{what} not indexed within 5 s"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        eprintln!("{what}: indexed after {} ms", started.elapsed().as_millis());
    }
    let second = put(s, torrent(2, 1, NOW - 50, 2, "second release")).await;
    until("new torrent", async || {
        s.search(&q("second"), NOW).await.unwrap().total == 1
    })
    .await;

    checked(&s.pools().crawl, second, 0).await;
    until("liveness", async || {
        s.search(&q("second"), NOW)
            .await
            .unwrap()
            .hits
            .first()
            .and_then(|h| h.dead)
            == Some(true)
    })
    .await;

    s.put_trust(&TrustScore {
        pubkey: hex64(1),
        score: 40,
        factors: vec![],
        root: None,
        computed_at: NOW,
        graph_version: 1,
    })
    .await
    .unwrap();
    until("trust", async || {
        s.search(&q("first"), NOW)
            .await
            .unwrap()
            .hits
            .first()
            .map(|h| h.trust)
            == Some(40)
    })
    .await;

    let media_id: i64 = sqlx::query_scalar(
        "INSERT INTO media (kind, imdb, title, year, genres)
         VALUES ('movie', 1, 'First Film', 2001, '{Drama}') RETURNING id",
    )
    .fetch_one(&s.pools().crawl)
    .await
    .unwrap();
    sql(
        s,
        "INSERT INTO torrent_media (torrent_id, media_id, method, confidence, matcher_version)
         VALUES ($1, $2, 'manual', 1.0, 1)",
        first,
        media_id,
    )
    .await;
    until("enrichment link", async || {
        s.search(&q("first"), NOW)
            .await
            .unwrap()
            .hits
            .first()
            .and_then(|h| h.media_title.clone())
            == Some("First Film".into())
    })
    .await;
    sqlx::query("UPDATE media SET title = 'First Film (Remastered)' WHERE id = $1")
        .bind(media_id)
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    until("media title", async || {
        s.search(&q("first"), NOW)
            .await
            .unwrap()
            .hits
            .first()
            .and_then(|h| h.media_title.clone())
            == Some("First Film (Remastered)".into())
    })
    .await;
    // Media tokens resolve through Postgres, then filter in the index.
    assert_eq!(
        titles(&s.search(&q("imdb:tt0000001"), NOW).await.unwrap()),
        vec!["first release"]
    );
    assert_eq!(
        titles(
            &s.search(&q(&format!("media:{media_id} first")), NOW)
                .await
                .unwrap()
        ),
        vec!["first release"]
    );
    assert_eq!(s.search(&q("imdb:tt0000002"), NOW).await.unwrap().total, 0);

    s.set_override(&hex64(1), Some(OverrideAction::Block))
        .await
        .unwrap();
    until("block", async || {
        s.search(&q(""), NOW).await.unwrap().total == 0
    })
    .await;

    let st = s.search_index_status().await.unwrap();
    assert_eq!(st.state, "ready");
    assert_eq!(st.docs, 0);
    assert!(st.last_commit.is_some() && st.bytes > 0);
    stop_tx.send(true).unwrap();
    looper.await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rebuilds_when_stale_and_resumes_a_partial_build() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=30 {
        put(
            s,
            torrent(n, n % 3, NOW - n as i64, n, &format!("release number {n}")),
        )
        .await;
    }
    let feed: &Feed = s.feed();
    let id = feed.database_id().await.unwrap();
    let dir = temp_index_dir();
    {
        let idx = open(&dir, &id);
        search_index::build(feed, &idx).await.unwrap();
        assert_eq!(idx.num_docs(), 30);
    }
    // Reopened: ready at once.
    let idx = open(&dir, &id);
    assert!(idx.is_ready());
    assert_eq!(idx.num_docs(), 30);
    drop(idx);
    // Another database: rebuilt from scratch.
    let idx = open(&dir, "other");
    assert!(!idx.is_ready());
    assert_eq!(idx.num_docs(), 0);
    drop(idx);
    // Unreadable: rebuilt.
    std::fs::write(dir.join("index-1/meta.json"), b"{ not json").unwrap();
    let idx = open(&dir, &id);
    assert!(!idx.is_ready());
    drop(idx);

    // A build interrupted after a committed chunk resumes after its cursor.
    let idx = open(&dir, &id);
    let cursor = idx.begin_build(0).unwrap();
    assert_eq!(cursor, "");
    let first = feed.newest_after("", 10).await.unwrap();
    let docs = feed.load(&first.ids).await.unwrap();
    let place = first.cursor.unwrap();
    idx.add_build_chunk(docs, &place, true).unwrap();
    // Uncommitted work is lost with the process.
    let more = feed.newest_after(&place, 5).await.unwrap();
    let docs = feed.load(&more.ids).await.unwrap();
    idx.add_build_chunk(docs, &more.cursor.unwrap(), false)
        .unwrap();
    drop(idx);
    let idx = open(&dir, &id);
    assert!(!idx.is_ready());
    assert_eq!(idx.num_docs(), 10);
    assert_eq!(idx.begin_build(0).unwrap(), place);
    search_index::build(feed, &idx).await.unwrap();
    assert!(idx.is_ready());
    assert_eq!(idx.num_docs(), 30, "no document twice, none missing");
    drop(idx);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The index in `dir` of the database `id`.
fn open(dir: &std::path::Path, id: &str) -> std::sync::Arc<SearchIndex> {
    std::sync::Arc::new(SearchIndex::open(dir, id).unwrap())
}

/// Copy the files of an index directory (a backup of it).
fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_file() {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        } else {
            copy_dir(&e.path(), &to.join(e.file_name()));
        }
    }
}

#[tokio::test]
async fn open_rebuilds_damaged_or_out_of_step_indexes_and_never_wipes_other_dirs() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=5 {
        put(s, torrent(n, n, NOW - n as i64, n, &format!("release {n}"))).await;
    }
    let feed: &Feed = s.feed();
    let dir = temp_index_dir();
    let backup = temp_index_dir();
    {
        let idx = SearchIndex::open_for(feed, dir.clone()).await.unwrap();
        search_index::build(feed, &idx).await.unwrap();
        while search_index::apply_changes(feed, &idx).await.unwrap() > 0 {}
    }
    // In step with the log: ready at once, also after more changes were applied.
    let idx = SearchIndex::open_for(feed, dir.clone()).await.unwrap();
    assert!(idx.is_ready());
    put(s, torrent(6, 1, NOW, 6, "release 6")).await;
    while search_index::apply_changes(feed, &idx).await.unwrap() > 0 {}
    drop(idx);
    copy_dir(&dir, &backup);
    let idx = SearchIndex::open_for(feed, dir.clone()).await.unwrap();
    assert!(idx.is_ready());
    put(s, torrent(7, 1, NOW, 7, "release 7")).await;
    while search_index::apply_changes(feed, &idx).await.unwrap() > 0 {}
    drop(idx);

    // The older copy misses release 7, whose log row is gone: rebuilt.
    let idx = SearchIndex::open_for(feed, backup.clone()).await.unwrap();
    assert!(
        !idx.is_ready(),
        "an index behind the acknowledged log is rebuilt"
    );
    search_index::build(feed, &idx).await.unwrap();
    assert_eq!(idx.num_docs(), 7);
    drop(idx);
    let idx = SearchIndex::open_for(feed, backup.clone()).await.unwrap();
    assert!(idx.is_ready(), "a fresh build starts in step");
    drop(idx);

    // The database went back (restored from an older dump): its log is behind the index.
    sqlx::query("SELECT setval('search_changes_id_seq', 1)")
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    sqlx::query("UPDATE app_state SET num = 0 WHERE key IN ('search_applied', 'search_intent')")
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    let idx = SearchIndex::open_for(feed, dir.clone()).await.unwrap();
    assert!(!idx.is_ready(), "an index ahead of the log is rebuilt");
    search_index::build(feed, &idx).await.unwrap();
    drop(idx);

    // A segment file lost: the reader cannot open it, the index is rebuilt.
    let seg = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .flat_map(|p| std::fs::read_dir(p).unwrap())
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "idx"))
        .expect("a segment file");
    std::fs::remove_file(seg).unwrap();
    let idx = SearchIndex::open_for(feed, dir.clone()).await.unwrap();
    assert!(!idx.is_ready(), "a damaged index is rebuilt");
    search_index::build(feed, &idx).await.unwrap();
    assert_eq!(idx.num_docs(), 7);
    drop(idx);

    // A directory that holds something else is left alone.
    let other = temp_index_dir();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("notes.txt"), b"mine").unwrap();
    assert!(SearchIndex::open_for(feed, other.clone()).await.is_err());
    assert_eq!(std::fs::read(other.join("notes.txt")).unwrap(), b"mine");
    for d in [&dir, &backup, &other] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[tokio::test]
async fn facets_stats_and_api() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let base = spawn_server(s).await;
    let http = reqwest::Client::new();
    let get = |path: String| {
        let http = http.clone();
        let url = format!("{base}{path}");
        async move {
            let r = http.get(url).bearer_auth(TOKEN).send().await.unwrap();
            (
                r.status().as_u16(),
                r.json::<serde_json::Value>().await.unwrap(),
            )
        }
    };
    // Real events, so that the counters and the publisher ranking have something to count.
    use nostr::prelude::Keys;
    let [one, two] = [(); 2].map(|()| Keys::generate());
    let event = |keys: &Keys, n: u64, title: &str, tag: &str| {
        let tags = vec![
            vec!["title".into(), title.into()],
            vec!["x".into(), ih(n)],
            vec!["t".into(), tag.into()],
        ];
        signed(keys, 2003, tags, "")
    };
    let events = [
        event(&one, 1, "linux iso", "application"),
        event(&two, 2, "linux talk", "video"),
        event(&two, 3, "cat video", "video"),
        event(&two, 3, "cat video again", "video"),
    ];
    s.ingest_page(&events, magnetar_core::now()).await.unwrap();

    // Counters behind /api/v1/stats and the crawler's publisher ranking.
    let st = s.stats().await.unwrap();
    assert_eq!((st.torrents, st.publishers, st.events), (3, 2, 4));
    assert_eq!(
        s.publishers(10).await.unwrap(),
        vec![two.public_key().to_hex(), one.public_key().to_hex()]
    );

    let (code, body) = get("/api/v1/facets?field=category&min_trust=0".into()).await;
    assert_eq!(code, 503, "no index yet: {body}");
    let (_, body) = get("/api/v1/stats".into()).await;
    assert!(body["search_index"].is_null());

    let _ix = TestIndex::of(s).await;
    let f = s.facets(&q(""), "category", 10).await.unwrap().unwrap();
    assert_eq!(f.total, 3);
    let counts: Vec<(String, u64)> = f
        .counts
        .iter()
        .map(|c| (c.value.clone(), c.count))
        .collect();
    assert_eq!(counts, vec![("video".into(), 2), ("application".into(), 1)]);
    assert!(s.facets(&q(""), "nope", 10).await.is_err());

    let (code, body) = get("/api/v1/facets?field=category&q=linux&size=5&min_trust=0".into()).await;
    assert_eq!(code, 200);
    assert_eq!(body["total"], 2);
    assert_eq!(body["counts"].as_array().unwrap().len(), 2);
    let (code, _) = get("/api/v1/facets?field=bogus".into()).await;
    assert_eq!(code, 400);
    let (code, _) = get("/api/v1/facets".into()).await;
    assert_eq!(code, 400);
    let (_, body) = get("/api/v1/stats".into()).await;
    assert_eq!(body["torrents"], 3);
    assert_eq!(body["search_index"]["state"], "ready");
    assert_eq!(body["search_index"]["docs"], 3);
    let parsed: magnetar_core::api::StatsResponse = serde_json::from_value(body).unwrap();
    assert_eq!(parsed.search_index.unwrap().docs, 3);
}

#[tokio::test]
async fn totals_are_exact() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let dicts: Vec<Dict> = (1..=1005)
        .map(|n| dict(n, &format!("bulk {n}"), &[]))
        .collect();
    let mut tx = s.pools().crawl.begin().await.unwrap();
    insert_dicts(&mut tx, &dicts, Supply::default())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // One second apart, the first the newest.
    sqlx::query(
        "UPDATE torrents SET first_seen_at =
             to_timestamp($1 - ('x' || right(encode(infohash, 'hex'), 8))::bit(32)::int)",
    )
    .bind(NOW)
    .execute(&s.pools().crawl)
    .await
    .unwrap();
    assert_eq!(s.stats().await.unwrap().torrents, 1005);

    let _ix = TestIndex::of(s).await;
    let page = s.search(&q("bulk"), NOW).await.unwrap();
    assert_eq!((page.total, page.total_is_lower_bound), (1005, false));
    let mut f = q("bulk");
    f.since = Some(NOW - 5);
    let page = s.search(&f, NOW).await.unwrap();
    assert_eq!((page.total, page.total_is_lower_bound), (5, false));
}

// --- latency, in memory (no Postgres) -------------------------------------------------------

const WORDS: &[&str] = &[
    "the",
    "lord",
    "rings",
    "french",
    "multi",
    "truefrench",
    "vostfr",
    "1080p",
    "720p",
    "2160p",
    "x264",
    "x265",
    "hevc",
    "bluray",
    "webrip",
    "web",
    "dl",
    "remux",
    "hdr",
    "dv",
    "aac",
    "ac3",
    "dts",
    "season",
    "complete",
    "integrale",
    "dune",
    "interstellar",
    "matrix",
    "ubuntu",
    "debian",
    "linux",
    "windows",
    "office",
    "album",
    "flac",
    "mp3",
    "discography",
    "anime",
    "naruto",
    "one",
    "piece",
    "episode",
    "film",
    "serie",
    "documentaire",
    "le",
    "la",
    "des",
    "les",
    "of",
    "and",
    "night",
    "day",
    "world",
    "war",
    "love",
    "story",
    "city",
    "dark",
    "blue",
];

/// Deterministic pseudo-random documents shaped like real releases.
fn synthetic_docs(n: u64) -> Vec<IndexDoc> {
    synthetic_doc_iter(n).collect()
}

/// `synthetic_docs`, generated lazily (scale benchmarks keep only a chunk in memory).
pub(crate) fn synthetic_doc_iter(n: u64) -> impl Iterator<Item = IndexDoc> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    (0..n).map(move |i| {
        let words = 3 + next() % 6;
        let title: Vec<&str> = (0..words)
            .map(|_| WORDS[(next() % WORDS.len() as u64) as usize])
            .collect();
        let title = format!("{}.{}", title.join("."), 1990 + next() % 36);
        let cat = Category::ALL[(next() % 9) as usize];
        let seeded = next() % 3;
        let trust = [0, 0, 0, 25, 25, 5][(next() % 6) as usize];
        IndexDoc {
            infohash: format!("{i:040x}"),
            torrent_id: i as i64 + 1,
            files_variant: None,
            event_id: format!("{i:064x}"),
            pubkey: format!("{:064x}", next() % 300),
            publishers: vec![format!("{:064x}", next() % 300)],
            publisher_trust: vec![trust],
            titles: vec![title.clone()],
            files_text: format!("{title}/{title}.mkv sample.txt"),
            description: "Encoded by somebody. Enjoy and seed!".into(),
            category: cat,
            category_path: vec![],
            created_at: NOW - (next() % 100_000_000) as i64,
            total_size: (next() % 10 != 0).then(|| next() % (50 << 30)),
            file_count: (next() % 40) as u32,
            trust: trust as u8,
            pow_bits: 0,
            source_url: None,
            best_peers: (seeded > 0).then(|| (next() % 500) as u32),
            media: None,
            attrs: Some(magnetar_core::release::parse_release(&title, &[], cat)),
            dht_adult: false,
            // About one in five documents is known from the DHT as well (D51).
            origin: match next() % 10 {
                0 => Origin::Dht,
                1 => Origin::Both,
                _ => Origin::Nostr,
            },
            probe_tags: Vec::new(),
        }
    })
}

#[test]
fn latency_bounds_in_memory() {
    let dir = temp_index_dir();
    let n = 20_000;
    let idx = SearchIndex::open(&dir, "latency").unwrap();
    assert_eq!(idx.begin_build(0).unwrap(), "");
    let docs = synthetic_docs(n);
    for chunk in docs.chunks(5000) {
        idx.add_build_chunk(chunk.to_vec(), &chunk.last().unwrap().infohash, false)
            .unwrap();
    }
    idx.finish_build(0).unwrap();
    assert_eq!(idx.num_docs(), n);
    // Debug builds are ~10× slower than release; the bound only catches pathologies (a query
    // that scans postings per term, a prefix exploding over the dictionary).
    let bound = Duration::from_millis(if cfg!(debug_assertions) { 1500 } else { 150 });
    for (name, sq) in search_query_set(NOW) {
        let iq = index_query(&sq, &sq.text, sq.min_trust.unwrap_or(0), None);
        let mut worst = Duration::ZERO;
        for _ in 0..3 {
            let t = Instant::now();
            let r = idx.search(&iq).unwrap();
            worst = worst.max(t.elapsed());
            assert!(r.hits.len() <= iq.limit);
        }
        eprintln!(
            "{name:>20} {:>8.2} ms ({:?})",
            worst.as_secs_f64() * 1e3,
            sq.text
        );
        assert!(worst < bound, "{name}: {worst:?} over {bound:?}");
    }
    drop(idx);
    let _ = std::fs::remove_dir_all(&dir);
}

/// D52: adult documents (canonical `porn`, or a DHT row classified `porn` under a Nostr event
/// filed elsewhere) are hidden by default; `include_adult` or selecting
/// `porn` shows them.
#[tokio::test]
async fn adult_hidden_by_default() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    put(
        s,
        torrent(1, 1, NOW - 300, 1, "clip one").cat(Category::Video),
    )
    .await;
    put(
        s,
        torrent(2, 1, NOW - 200, 2, "clip two").cat(Category::Porn),
    )
    .await;
    put(
        s,
        torrent(3, 1, NOW - 100, 3, "clip three").cat(Category::Video),
    )
    .await;
    dht_torrent(&s.pools().crawl, 3, "clip three dht", &[]).await;
    sqlx::query("UPDATE torrents SET category = 'porn' WHERE infohash = $1")
        .bind(common::fixtures::hash(3))
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    let ix = TestIndex::of(s).await;
    ix.sync().await;
    let run = async |q: SearchQuery| {
        let mut t = titles(&s.search(&q, NOW).await.unwrap());
        t.sort();
        t
    };
    assert_eq!(run(q("clip")).await, vec!["clip one"]);
    assert_eq!(run(q("")).await, vec!["clip one"], "browse too");
    let mut all = q("clip");
    all.include_adult = true;
    assert_eq!(run(all).await, vec!["clip one", "clip three", "clip two"]);
    let mut porn = q("clip");
    porn.categories = vec![Category::Porn];
    // The filter is on the canonical category (D43).
    assert_eq!(
        titles(&s.search(&porn, NOW).await.unwrap()),
        vec!["clip two"],
        "choosing porn is consent"
    );
    // The API's query string: `adult=1`.
    let parsed = magnetar_server::api::parse_search_query(Some("q=clip&adult=1")).unwrap();
    assert!(parsed.include_adult);
    drop(ix);
}
