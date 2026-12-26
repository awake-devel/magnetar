//! `magnetar_server::db::feed` (`common::test_db`): the search index fed by
//! torrent id. A crash is a [`Feed`] whose next call of one kind fails, and an index that is
//! dropped and opened again.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use magnetar_core::enrich::ids::MediaRef;
use magnetar_core::error::{Error, Result};
use magnetar_core::model::{Category, Origin};
use magnetar_core::query::{SearchPage, SearchQuery, Sort};
use magnetar_server::db::feed::Feed;
use magnetar_server::db::pools::Pools;
use magnetar_server::search_index::schema::{IndexDoc, TRUSTED};
use magnetar_server::search_index::source::{Blocked, Source, WalkPage};
use magnetar_server::search_index::{
    BUILD_CHUNK, BUILD_PARALLEL, IndexHit, SearchIndex, apply_changes, build, search,
};
use sqlx::PgPool;

use crate::common::fixtures::*;
use crate::common::*;

/// The steps of a commit, in their order.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// The intent is written, the index is not.
    Intent,
    /// The index is written, the queue still holds the changes.
    Ack,
    Load,
}

/// A [`Feed`] that dies at the `n`th call of a step.
#[derive(Clone)]
struct Dying {
    feed: Feed,
    at: Step,
    left: Arc<AtomicU32>,
}

impl Dying {
    fn new(feed: &Feed, at: Step, nth: u32) -> Self {
        Dying {
            feed: feed.clone(),
            at,
            left: Arc::new(AtomicU32::new(nth)),
        }
    }

    fn dead(&self) -> bool {
        self.left.load(Ordering::SeqCst) == 0
    }

    fn reach(&self, step: Step) -> Result<()> {
        if step == self.at && !self.dead() {
            self.left.fetch_sub(1, Ordering::SeqCst);
        }
        if self.dead() {
            return Err(Error::Other("killed".into()));
        }
        Ok(())
    }
}

impl Source for Dying {
    async fn database_id(&self) -> Result<String> {
        self.feed.database_id().await
    }
    async fn log_position(&self) -> Result<(i64, i64)> {
        self.feed.log_position().await
    }
    async fn count(&self) -> Result<u64> {
        self.feed.count().await
    }
    async fn newest_after(&self, cursor: &str, limit: i64) -> Result<WalkPage> {
        self.feed.newest_after(cursor, limit).await
    }
    async fn load(&self, ids: &[i64]) -> Result<Vec<IndexDoc>> {
        self.reach(Step::Load)?;
        self.feed.load(ids).await
    }
    async fn pending(&self, limit: i64, newest: bool) -> Result<(Vec<i64>, Vec<i64>)> {
        self.feed.pending(limit, newest).await
    }
    async fn has_pending(&self, n: i64) -> Result<bool> {
        self.feed.has_pending(n).await
    }
    async fn intent(&self, applied: i64) -> Result<()> {
        self.feed.intent(applied).await?;
        self.reach(Step::Intent)
    }
    async fn ack(&self, ids: &[i64]) -> Result<()> {
        self.reach(Step::Ack)?;
        self.feed.ack(ids).await
    }
    async fn blocked(&self) -> Result<Blocked> {
        self.feed.blocked().await
    }
    async fn resolve_media(&self, r: &MediaRef) -> Result<Option<i64>> {
        self.feed.resolve_media(r).await
    }
    async fn hydrate(&self, hits: &mut [IndexHit], now: i64) -> Result<()> {
        self.feed.hydrate(hits, now).await
    }
}

/// The new database, its feed and the directory of an index.
struct Fx {
    db: TestDb,
    pools: Pools,
    feed: Feed,
    dirs: Mutex<Vec<PathBuf>>,
}

impl Drop for Fx {
    fn drop(&mut self) {
        for d in self.dirs.lock().unwrap().iter() {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

impl Fx {
    async fn new() -> Option<Self> {
        let db = test_db().await?;
        let pools = db.pools().await;
        Some(Fx {
            feed: Feed::new(pools.clone()),
            db,
            pools,
            dirs: Mutex::default(),
        })
    }

    fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    fn dir(&self) -> PathBuf {
        let d = std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>()));
        self.dirs.lock().unwrap().push(d.clone());
        d
    }

    /// What `serve` does at start.
    async fn open(&self, dir: &std::path::Path) -> Arc<SearchIndex> {
        SearchIndex::open_for(&self.feed, dir.to_path_buf())
            .await
            .unwrap()
    }

    /// A complete index with nothing queued.
    async fn built(&self) -> (PathBuf, Arc<SearchIndex>) {
        let dir = self.dir();
        let idx = self.open(&dir).await;
        build(&self.feed, &idx).await.unwrap();
        self.sync(&idx).await;
        assert!(idx.is_ready());
        (dir, idx)
    }

    async fn sync(&self, idx: &Arc<SearchIndex>) {
        while apply_changes(&self.feed, idx).await.unwrap() > 0 {}
    }

    async fn page(&self, idx: &Arc<SearchIndex>, q: &SearchQuery) -> SearchPage {
        search(
            &self.feed,
            idx,
            q,
            q.min_trust.unwrap(),
            magnetar_core::now(),
        )
        .await
        .unwrap()
    }

    /// The torrents a text finds, by number.
    async fn found(&self, idx: &Arc<SearchIndex>, text: &str) -> Vec<u64> {
        numbers(&self.page(idx, &q(text)).await)
    }

    async fn queued(&self) -> Vec<i64> {
        sqlx::query_scalar("SELECT id FROM search_changes ORDER BY id")
            .fetch_all(self.pool())
            .await
            .unwrap()
    }

    /// (search_intent, search_applied)
    async fn marks(&self) -> (i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT num FROM app_state WHERE key = 'search_intent'),
                    (SELECT num FROM app_state WHERE key = 'search_applied')",
        )
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    async fn sql(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(self.pool()).await.unwrap();
    }

    async fn doc(&self, id: i64) -> IndexDoc {
        let mut docs = self.feed.load(&[id]).await.unwrap();
        assert_eq!(docs.len(), 1);
        docs.pop().unwrap()
    }
}

fn q(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        min_trust: Some(0),
        limit: 200,
        ..Default::default()
    }
}

fn numbers(p: &SearchPage) -> Vec<u64> {
    let mut v: Vec<u64> = p
        .hits
        .iter()
        .map(|h| u64::from_str_radix(&h.infohash, 16).unwrap())
        .collect();
    v.sort_unstable();
    v
}

/// Killed between the intent and the Tantivy commit: the intent is above what the index holds, and
/// that alone must not cost a rebuild. The change is still queued.
#[tokio::test]
async fn a_kill_between_intent_and_commit_costs_nothing() {
    let Some(fx) = Fx::new().await else { return };
    for n in 1..=3 {
        dht_torrent(fx.pool(), n, "release", &[]).await;
    }
    let (dir, idx) = fx.built().await;
    let settled = fx.marks().await;
    dht_torrent(fx.pool(), 4, "release", &[]).await;
    let dying = Dying::new(&fx.feed, Step::Intent, 1);
    apply_changes(&dying, &idx).await.unwrap_err();
    assert!(dying.dead());
    let (intent, applied) = fx.marks().await;
    assert!(intent > applied && applied == settled.1);
    drop(idx);

    let idx = fx.open(&dir).await;
    assert!(idx.is_ready(), "{:?}", idx.status().reason);
    assert_eq!(fx.found(&idx, "release").await, [1, 2, 3]);
    assert!(!fx.queued().await.is_empty());
    fx.sync(&idx).await;
    assert_eq!(fx.found(&idx, "release").await, [1, 2, 3, 4]);
    let (intent, applied) = fx.marks().await;
    assert_eq!(intent, applied);
}

/// Killed between the Tantivy commit and the ack: the index is ahead of `search_applied`, the
/// changes are applied once more, and nothing is there twice.
#[tokio::test]
async fn a_kill_between_commit_and_ack_applies_the_changes_again() {
    let Some(fx) = Fx::new().await else { return };
    dht_torrent(fx.pool(), 1, "release", &[]).await;
    let (dir, idx) = fx.built().await;
    dht_torrent(fx.pool(), 2, "release", &[]).await;
    apply_changes(&Dying::new(&fx.feed, Step::Ack, 1), &idx)
        .await
        .unwrap_err();
    drop(idx);

    let idx = fx.open(&dir).await;
    assert!(idx.is_ready(), "{:?}", idx.status().reason);
    assert_eq!(fx.found(&idx, "release").await, [1, 2]);
    assert_eq!(fx.queued().await.len(), 1);
    fx.sync(&idx).await;
    assert_eq!((idx.num_docs(), fx.queued().await.len()), (2, 0));
}

/// The same for a full build, whose commits follow the same order: at the first page, at the
/// changes applied between two pages, and at the commit that completes it.
#[tokio::test]
async fn a_build_killed_at_any_intent_goes_on() {
    let Some(fx) = Fx::new().await else { return };
    let mut stored = 0;
    for nth in 1..=3 {
        stored += 1;
        dht_torrent(fx.pool(), stored, "release", &[]).await;
        let dir = fx.dir();
        let idx = fx.open(&dir).await;
        let dying = Dying::new(&fx.feed, Step::Intent, nth);
        build(&dying, &idx).await.unwrap_err();
        assert!(dying.dead());
        drop(idx);

        let idx = fx.open(&dir).await;
        assert!(!idx.is_ready());
        let there = if nth == 1 { 0 } else { stored };
        assert_eq!(
            idx.num_docs(),
            there,
            "intent {nth} comes before its commit"
        );
        build(&fx.feed, &idx).await.unwrap();
        fx.sync(&idx).await;
        assert!(idx.is_ready());
        assert_eq!(idx.num_docs(), stored, "intent {nth}");
        assert_eq!(fx.queued().await, [0i64; 0]);
    }
}

/// An index acknowledged beyond what it holds (its directory came from a backup) misses changes:
/// that one is rebuilt.
#[tokio::test]
async fn an_index_behind_the_acknowledged_changes_is_rebuilt() {
    let Some(fx) = Fx::new().await else { return };
    dht_torrent(fx.pool(), 1, "release", &[]).await;
    let (dir, idx) = fx.built().await;
    drop(idx);
    fx.sql("UPDATE app_state SET num = num + 1 WHERE key = 'search_applied'")
        .await;
    fx.sql("SELECT nextval('search_changes_id_seq')").await;
    let idx = fx.open(&dir).await;
    assert!(!idx.is_ready());
    build(&fx.feed, &idx).await.unwrap();
    drop(idx);
    assert!(fx.open(&dir).await.is_ready());
}

/// Log ids are handed out before the commit. One that commits after a greater one was applied and
/// acknowledged is still applied, also when the server restarted in between.
#[tokio::test]
async fn a_smaller_change_id_that_commits_late_is_not_lost() {
    let Some(fx) = Fx::new().await else { return };
    dht_torrent(fx.pool(), 1, "release", &[]).await;
    let (dir, idx) = fx.built().await;

    let mut late = fx.pool().begin().await.unwrap();
    listing_in(&mut late, torrent(2, 1, NOW, 2, "release")).await;
    let its_id: i64 = sqlx::query_scalar("SELECT min(id) FROM search_changes")
        .fetch_one(&mut *late)
        .await
        .unwrap();
    dht_torrent(fx.pool(), 3, "release", &[]).await;
    fx.sync(&idx).await;
    assert_eq!(fx.found(&idx, "release").await, [1, 3]);
    let (_, applied) = fx.marks().await;
    assert!(applied > its_id, "{applied} was applied before {its_id}");
    late.commit().await.unwrap();
    assert!(fx.queued().await.contains(&its_id));

    drop(idx);
    let idx = fx.open(&dir).await;
    assert!(idx.is_ready(), "{:?}", idx.status().reason);
    fx.sync(&idx).await;
    assert_eq!(fx.found(&idx, "release").await, [1, 2, 3]);
    assert!(fx.queued().await.is_empty());
    assert_eq!(fx.marks().await.1, applied, "the mark does not go back");
}

/// The rows are read, then more changes commit, then the batch is acknowledged: only what was read
/// leaves the queue.
#[tokio::test]
async fn an_ack_leaves_what_came_after_the_read() {
    let Some(fx) = Fx::new().await else { return };
    let mut late = fx.pool().begin().await.unwrap();
    listing_in(&mut late, torrent(1, 1, NOW, 1, "release")).await;
    dht_torrent(fx.pool(), 2, "release", &[]).await;
    let (ids, keys) = fx.feed.pending(100, false).await.unwrap();
    assert_eq!((ids.len(), keys.len()), (1, 1));
    late.commit().await.unwrap();
    dht_torrent(fx.pool(), 3, "release", &[]).await;
    fx.feed.ack(&ids).await.unwrap();
    let left = fx.queued().await;
    assert!(left.first().unwrap() < &ids[0] && left.last().unwrap() > &ids[0]);
    assert_eq!(fx.marks().await.1, ids[0]);
    // The newest first, for an edit behind a backlog.
    let (newest, _) = fx.feed.pending(1, true).await.unwrap();
    assert_eq!(newest, [*left.last().unwrap()]);
}

/// Torrent ids are handed out before the commit too: one that the walk went past comes from the
/// queue.
#[tokio::test]
async fn a_torrent_that_commits_behind_the_walk_is_found() {
    let Some(fx) = Fx::new().await else { return };
    let mut late = fx.pool().begin().await.unwrap();
    let id = listing_in(&mut late, torrent(1, 1, NOW, 1, "release"))
        .await
        .torrent_id;
    let passed = dht_torrent(fx.pool(), 2, "release", &[]).await;
    assert!(id < passed);
    let (_, idx) = fx.built().await;
    late.commit().await.unwrap();
    assert_eq!(fx.found(&idx, "release").await, [2]);
    fx.sync(&idx).await;
    assert_eq!(fx.found(&idx, "release").await, [1, 2]);
}

/// The crawl's commits do not wait for the disk. The intent does, and takes them with it: whatever
/// the documents were read from is on the disk before the index is.
#[tokio::test]
async fn the_intent_flushes_what_was_read() {
    let Some(fx) = Fx::new().await else { return };
    // Another program's commit, or the WAL writer, may flush at the right moment: many tries.
    for n in 1..=40 {
        dht_torrent(&fx.pools.crawl, n, "release", &[]).await;
        let written: String = sqlx::query_scalar("SELECT pg_current_wal_insert_lsn()::text")
            .fetch_one(&fx.pools.crawl)
            .await
            .unwrap();
        fx.feed.intent(n as i64).await.unwrap();
        let flushed: bool =
            sqlx::query_scalar("SELECT pg_current_wal_flush_lsn() >= $1::text::pg_lsn")
                .bind(&written)
                .fetch_one(&fx.pools.crawl)
                .await
                .unwrap();
        assert!(flushed, "try {n}: {written}");
    }
    assert_eq!(fx.marks().await, (40, 0));
    // It never goes back: an older build may write its place after a newer change.
    fx.feed.intent(7).await.unwrap();
    assert_eq!(fx.marks().await.0, 40);
    // Without the row nothing would be flushed.
    fx.sql("DELETE FROM app_state WHERE key = 'search_intent'")
        .await;
    fx.feed.intent(41).await.unwrap_err();
}

/// The walk goes by id, newest first, and meets every torrent once, whatever the page size.
#[tokio::test]
async fn the_walk_goes_by_id_newest_first() {
    let Some(fx) = Fx::new().await else { return };
    let mut want = Vec::new();
    for n in 1..=9 {
        want.push(dht_torrent(fx.pool(), n, "release", &[]).await);
    }
    want.reverse();
    for rows in 1..=10 {
        let (mut got, mut at) = (Vec::new(), String::new());
        loop {
            let page = fx.feed.newest_after(&at, rows).await.unwrap();
            got.extend(page.ids);
            match page.cursor {
                Some(c) => at = c,
                None => break,
            }
        }
        assert_eq!(got, want, "{rows} rows a page");
    }
}

/// A build that dies on its second page answers for the first one, the newest torrents, and goes
/// on from there after a restart.
#[tokio::test]
async fn a_build_resumes_after_its_last_page() {
    let Some(fx) = Fx::new().await else { return };
    let page = (BUILD_CHUNK * BUILD_PARALLEL * 2) as i64;
    let total = page + 10;
    sqlx::query(
        "INSERT INTO torrents (first_seen_at, first_source, infohash, fetched_at, total_size,
                               file_count, metadata_size, category, discovered_via, title)
         SELECT now(), 2, decode(lpad(to_hex(n), 40, '0'), 'hex'), now(), 1, 1, 1, 'other',
                'sample', 'release ' || CASE WHEN n = 1 THEN 'oldest' WHEN n = $1 THEN 'newest'
                                             ELSE 'many' END
         FROM generate_series(1, $1) n ORDER BY n",
    )
    .bind(total)
    .execute(fx.pool())
    .await
    .unwrap();
    fx.sql("DELETE FROM search_changes").await;
    let dir = fx.dir();
    let idx = fx.open(&dir).await;
    let loads = (page as usize / BUILD_CHUNK) as u32;
    build(&Dying::new(&fx.feed, Step::Load, loads + 1), &idx)
        .await
        .unwrap_err();
    drop(idx);

    let idx = fx.open(&dir).await;
    assert_eq!(idx.num_docs(), page as u64);
    let p = fx.page(&idx, &q("newest")).await;
    assert_eq!((numbers(&p), p.partial), (vec![total as u64], true));
    assert!(fx.found(&idx, "oldest").await.is_empty());
    let rest = Dying::new(&fx.feed, Step::Load, 2);
    build(&rest, &idx).await.unwrap();
    assert_eq!(
        idx.num_docs(),
        total as u64,
        "one load for the ten that were left"
    );
    assert_eq!(idx.status().build_total, total as u64);
    assert_eq!(fx.found(&idx, "oldest").await, [1]);
}

/// What a page shows beside the index comes by key: one statement on `liveness` and one on
/// `torrent_files` for 50 hits, and no other.
#[tokio::test]
async fn a_page_of_50_is_hydrated_with_one_query_per_table() {
    let Some(fx) = Fx::new().await else { return };
    for n in 1..=60u64 {
        let id = dht_torrent(
            fx.pool(),
            n,
            &format!("release {n}"),
            &[("docs/readme.txt", 1), (&format!("some/needle.{n}.mkv"), 2)],
        )
        .await;
        checked(fx.pool(), id, n as i32).await;
    }
    let (_, idx) = fx.built().await;

    let cap = Capture::default();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(cap.clone())
        .with_ansi(false)
        .finish();
    // See `workers::ingest_blocklist_classifies_and_never_logs_names`.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let page = {
        let _on = tracing::subscriber::set_default(sub);
        let query = SearchQuery {
            sort: Sort::Seeders,
            descending: true,
            limit: 50,
            ..q("needle")
        };
        fx.page(&idx, &query).await
    };
    let log = String::from_utf8(cap.0.lock().unwrap().clone()).unwrap();
    let on = |table: &str| {
        log.lines()
            .filter(|l| l.contains("sqlx::query") && l.contains(table))
            .count()
    };
    assert_eq!(
        (on("liveness"), on("torrent_files"), on("")),
        (1, 1, 2),
        "{log}"
    );

    assert_eq!((page.hits.len(), page.total), (50, 60));
    for (h, n) in page.hits.iter().zip((11..=60).rev()) {
        assert_eq!(h.seeders, Some(n));
        let file = format!("some/needle.{n}.mkv");
        assert_eq!(h.matched_file.as_deref(), Some(file.as_str()));
    }
}

/// A seed check that moves little writes nothing to the index: the page shows the new count, the
/// filters go by the count the index was last told, and a document rewritten for another reason
/// keeps that one, or `peers_moved()` would compare with a number the index never had.
#[tokio::test]
async fn a_small_move_of_the_seeders_needs_no_commit() {
    let Some(fx) = Fx::new().await else { return };
    let id = dht_torrent(fx.pool(), 1, "release", &[]).await;
    checked(fx.pool(), id, 10).await;
    let (_, idx) = fx.built().await;
    fx.sql("UPDATE liveness SET seeders = 12, leechers = 4")
        .await;
    assert!(fx.queued().await.is_empty());

    let p = fx.page(&idx, &q("release")).await;
    let h = &p.hits[0];
    assert_eq!(
        (h.seeders, h.leechers, h.best_peers, h.dead),
        (Some(12), Some(4), Some(12), Some(false))
    );
    let at_least = |n: u32| SearchQuery {
        min_seeders: Some(n),
        ..q("release")
    };
    assert_eq!(fx.page(&idx, &at_least(10)).await.total, 1);
    assert_eq!(fx.page(&idx, &at_least(11)).await.total, 0);

    fx.sql("UPDATE torrents SET title = 'release again'").await;
    fx.sync(&idx).await;
    assert_eq!(fx.found(&idx, "again").await, [1]);
    assert_eq!(fx.page(&idx, &at_least(11)).await.total, 0);

    // A big move: the seed check writes both.
    fx.sql(
        "UPDATE liveness SET seeders = 80, indexed_peers = 80;
         INSERT INTO search_changes (torrent_id) SELECT torrent_id FROM liveness",
    )
    .await;
    fx.sync(&idx).await;
    assert_eq!(fx.page(&idx, &at_least(80)).await.total, 1);
}

/// "Hide dead" goes by the last answer, however old: a document has no expiry, so an answer that
/// ages does not rewrite it. The page does not call an old answer dead (D17).
#[tokio::test]
async fn hide_dead_goes_by_the_last_answer() {
    let Some(fx) = Fx::new().await else { return };
    for (n, seeders) in [(1, 0), (2, 0), (3, 5)] {
        let id = dht_torrent(fx.pool(), n, "release", &[]).await;
        checked(fx.pool(), id, seeders).await;
        if n == 2 {
            sqlx::query(
                "UPDATE liveness SET fresh_until = now() - interval '1 day' WHERE torrent_id = $1",
            )
            .bind(id)
            .execute(fx.pool())
            .await
            .unwrap();
        }
    }
    // Never checked.
    listing(fx.pool(), torrent(4, 1, NOW, 4, "release")).await;
    let (_, idx) = fx.built().await;
    let alive = SearchQuery {
        hide_dead: true,
        ..q("release")
    };
    assert_eq!(numbers(&fx.page(&idx, &alive).await), [3, 4]);
    let all = fx.page(&idx, &q("release")).await;
    let mut dead: Vec<_> = all
        .hits
        .iter()
        .map(|h| (h.infohash.clone(), h.dead))
        .collect();
    dead.sort();
    assert_eq!(
        dead,
        [
            (ih(1), Some(true)),
            (ih(2), None),
            (ih(3), Some(false)),
            (ih(4), None)
        ]
    );
}

#[tokio::test]
async fn documents_of_every_kind_of_torrent() {
    let Some(fx) = Fx::new().await else { return };
    let pool = fx.pool();

    // Only the DHT: no event, publisher or trust.
    let dht = dht_torrent(
        pool,
        1,
        "Some.Film.2020.1080p",
        &[("a.mkv", 7), ("b.srt", 1)],
    )
    .await;
    let d = fx.doc(dht).await;
    assert_eq!(
        (d.infohash.as_str(), d.torrent_id, d.origin),
        (ih(1).as_str(), dht, Origin::Dht)
    );
    assert_eq!(
        (d.event_id.as_str(), d.publishers.len(), d.trust),
        ("", 0, 0)
    );
    assert_eq!(d.titles, ["Some.Film.2020.1080p"]);
    assert_eq!(
        (d.files_text.as_str(), d.files_variant),
        ("a.mkv\nb.srt", Some(0))
    );
    assert_eq!((d.total_size, d.file_count), (Some(8), 2));
    assert_eq!(d.best_peers, Some(3), "from its discovery");
    assert_eq!(d.attrs.unwrap().resolution.as_deref(), Some("1080p"));

    // Only listings: the best trust names it, then the oldest.
    let t = |event, publisher, at, title: &str| torrent(event, publisher, at, 2, title);
    let l = listing(
        pool,
        t(10, 1, NOW - 5, "young")
            .files(&[("young.iso", 5)])
            .size(5),
    )
    .await;
    let id = l.torrent_id;
    listing(
        pool,
        t(11, 2, NOW - 9, "old")
            .files(&[("old.iso", 6)])
            .size(6)
            .cat(Category::Application)
            .desc("words"),
    )
    .await;
    listing(pool, t(12, 2, NOW - 7, "old, repeated")).await;
    let d = fx.doc(id).await;
    assert_eq!(d.titles, ["old", "old, repeated", "young"]);
    assert_eq!(d.publishers, [hex64(2), hex64(1)]);
    assert_eq!((d.event_id, d.pubkey), (hex64(11), hex64(2)));
    assert_eq!(
        (d.origin, d.category),
        (Origin::Nostr, Category::Application)
    );
    assert_eq!((d.created_at, d.total_size), (NOW - 9, Some(6)));
    assert_eq!(
        (d.files_text.as_str(), d.description.as_str()),
        ("old.iso", "words")
    );
    assert_eq!(d.best_peers, None, "never checked");
    fx.sql("UPDATE listings SET trust = 30 WHERE title = 'young'")
        .await;
    let d = fx.doc(id).await;
    assert_eq!((d.titles[0].as_str(), d.trust), ("young", 30));
    assert_eq!(d.publisher_trust, [30, 0]);
    assert_eq!(
        d.files_text, "young.iso",
        "the files of the listing that is shown"
    );

    // A trusted publisher passes every threshold; a blocked one is not in the document.
    sqlx::query("INSERT INTO local_overrides (pubkey, action) VALUES ($1, 'block'), ($2, 'trust')")
        .bind(key(1))
        .bind(key(2))
        .execute(pool)
        .await
        .unwrap();
    let d = fx.doc(id).await;
    assert_eq!(d.titles, ["old", "old, repeated"]);
    assert_eq!(
        (d.publishers, d.publisher_trust),
        (vec![hex64(2)], vec![TRUSTED])
    );

    // Both: the listing names it, the dict adds its name and lends its files.
    let l = listing(pool, torrent(20, 3, NOW, 3, "Listed")).await;
    dht_torrent(pool, 3, "In.The.Dict", &[("dict.mkv", 9)]).await;
    let d = fx.doc(l.torrent_id).await;
    assert_eq!((d.titles.len(), d.origin), (2, Origin::Both));
    assert_eq!(
        (d.titles[0].as_str(), d.files_text.as_str()),
        ("Listed", "dict.mkv")
    );
    assert!(!d.dht_adult);
    sqlx::query("UPDATE torrents SET category = 'porn' WHERE id = $1")
        .bind(l.torrent_id)
        .execute(pool)
        .await
        .unwrap();
    let d = fx.doc(l.torrent_id).await;
    assert!(d.dht_adult && d.category == Category::Other);

    // Only a blocked publisher: nothing to show, but it is no error.
    let gone = listing(pool, torrent(30, 1, NOW, 4, "hidden")).await;
    let docs = fx.feed.load(&[gone.torrent_id, i64::MAX]).await.unwrap();
    assert!(docs.is_empty());

    // The title it was matched with, when that is sure enough, and the tags of a probe.
    sqlx::query(
        "WITH m AS (INSERT INTO media (kind, title, year, rating, genres)
                    VALUES ('movie', 'Some Film', 2020, 7.5, '{Drama}') RETURNING id)
         INSERT INTO torrent_media (torrent_id, media_id, confidence, matcher_version, method)
         SELECT $1, id, 0.1, 1, 'manual' FROM m",
    )
    .bind(dht)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(fx.doc(dht).await.media, None);
    fx.sql("UPDATE torrent_media SET confidence = 1").await;
    sqlx::query(
        "INSERT INTO probes (torrent_id, bytes_in, probe_version, files_probed, files_verified,
                             status, tags, files)
         VALUES ($1, 1, 1, 1, 1, 'ok', '{r:1080p}', '[]')",
    )
    .bind(dht)
    .execute(pool)
    .await
    .unwrap();
    let d = fx.doc(dht).await;
    let m = d.media.unwrap();
    assert_eq!(
        (m.title.as_str(), m.year, m.rating, m.genres),
        (
            "Some Film",
            Some(2020),
            Some(7.5),
            vec!["Drama".to_string()]
        )
    );
    assert_eq!(d.probe_tags, ["r:1080p"]);
}

fn key(n: u64) -> magnetar_core::hash::Key32 {
    hex64(n).parse().unwrap()
}

/// Every write that changes a document reaches the index through the queue.
#[tokio::test]
async fn changes_reach_the_index() {
    let Some(fx) = Fx::new().await else { return };
    let (_, idx) = fx.built().await;
    assert_eq!(idx.num_docs(), 0);
    listing(fx.pool(), torrent(1, 1, NOW, 1, "release one")).await;
    listing(fx.pool(), torrent(2, 2, NOW, 2, "release two")).await;
    fx.sync(&idx).await;
    assert_eq!(fx.found(&idx, "release").await, [1, 2]);
    sqlx::query("INSERT INTO local_overrides (pubkey, action) VALUES ($1, 'block')")
        .bind(key(1))
        .execute(fx.pool())
        .await
        .unwrap();
    fx.sync(&idx).await;
    assert_eq!(fx.found(&idx, "release").await, [2]);
    fx.sql("DELETE FROM local_overrides").await;
    fx.sync(&idx).await;
    assert_eq!(fx.found(&idx, "release").await, [1, 2]);
    // The dict of a listed torrent, then the torrent goes.
    dht_torrent(fx.pool(), 2, "another name", &[]).await;
    fx.sync(&idx).await;
    assert_eq!(fx.found(&idx, "another name").await, [2]);
    fx.sql("DELETE FROM torrents").await;
    fx.sync(&idx).await;
    assert_eq!(idx.num_docs(), 0);
}

/// An index that missed changes is searched without what is blocked until the new one is there.
#[tokio::test]
async fn a_stale_index_hides_what_is_blocked() {
    let Some(fx) = Fx::new().await else { return };
    for n in 1..=3 {
        listing(fx.pool(), torrent(n, n, NOW, n, "release")).await;
    }
    let (dir, idx) = fx.built().await;
    drop(idx);
    sqlx::query("INSERT INTO local_overrides (pubkey, action) VALUES ($1, 'block')")
        .bind(key(1))
        .execute(fx.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ($1, 1, 'nostr')",
    )
    .bind(hash(2))
    .execute(fx.pool())
    .await
    .unwrap();
    // Another index took the changes.
    fx.sql(
        "DELETE FROM search_changes;
         UPDATE app_state SET num = (SELECT last_value FROM search_changes_id_seq)
         WHERE key = 'search_applied'",
    )
    .await;
    let idx = fx.open(&dir).await;
    assert!(!idx.is_ready());
    assert_eq!(fx.found(&idx, "release").await, [3]);
}

#[tokio::test]
async fn tokens_counts_and_backlog() {
    let Some(fx) = Fx::new().await else { return };
    assert_eq!(fx.feed.backlog().await.unwrap(), (0, None));
    assert_eq!(fx.feed.count().await.unwrap(), 0);
    for n in 1..=3 {
        dht_torrent(fx.pool(), n, "release", &[]).await;
    }
    let (n, age) = fx.feed.backlog().await.unwrap();
    assert!(n == 3 && age.is_some_and(|s| s < 60));
    assert!(fx.feed.has_pending(3).await.unwrap());
    assert!(!fx.feed.has_pending(4).await.unwrap());
    assert_eq!(
        fx.feed.count().await.unwrap(),
        3,
        "increments not folded yet"
    );
    fx.sql("SELECT counters_fold()").await;
    dht_torrent(fx.pool(), 4, "release", &[]).await;
    assert_eq!(
        fx.feed.count().await.unwrap(),
        4,
        "the total and one increment"
    );

    let id: i64 = sqlx::query_scalar(
        "INSERT INTO media (kind, title, imdb, tmdb_movie, tmdb_tv, tvdb, mal, anilist, anidb)
         VALUES ('anime', 'x', 133093, 2, 3, 4, 5, 6, 7) RETURNING id",
    )
    .fetch_one(fx.pool())
    .await
    .unwrap();
    for r in [
        MediaRef::Media(id),
        MediaRef::Imdb("tt0133093".into()),
        MediaRef::TmdbMovie(2),
        MediaRef::TmdbTv(3),
        MediaRef::Tvdb(4),
        MediaRef::Mal(5),
        MediaRef::Anilist(6),
        MediaRef::Anidb(7),
    ] {
        assert_eq!(fx.feed.resolve_media(&r).await.unwrap(), Some(id), "{r:?}");
    }
    for r in [
        MediaRef::Imdb("tt0000009".into()),
        MediaRef::Imdb("tt99999999999".into()),
        MediaRef::Mal(u32::MAX),
    ] {
        assert_eq!(fx.feed.resolve_media(&r).await.unwrap(), None, "{r:?}");
    }
    sqlx::query(
        "INSERT INTO torrent_media (torrent_id, media_id, confidence, matcher_version, method)
         SELECT id, $1, 1, 1, 'manual' FROM torrents WHERE infohash = $2",
    )
    .bind(id)
    .bind(hash(2))
    .execute(fx.pool())
    .await
    .unwrap();
    let (_, idx) = fx.built().await;
    assert_eq!(fx.found(&idx, "imdb:tt0133093").await, [2]);
    assert_eq!(fx.found(&idx, "imdb:tt0000009").await, [0u64; 0]);
}
