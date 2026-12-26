//! The life of the search index: built in a directory of its own while the old one answers,
//! switched over, taken up again after a crash at any step; when the queued changes are
//! applied; what a partial index may and may not do. Needs MAGNETAR_TEST_DATABASE_URL (else
//! SKIPPED).

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use magnetar_core::enrich::ids::MediaRef;
use magnetar_core::error::{Error, Result};
use magnetar_core::hash::InfoHash;
use magnetar_core::ingest::IngestOutcome;
use magnetar_core::model::{Category, Origin, OverrideAction, Rejection, SavedSearch, TrustScore};
use magnetar_core::query::{SearchPage, SearchQuery};
use magnetar_core::store::Store;
use magnetar_server::PgStore;
use magnetar_server::db::jobs::{Ended, Jobs, Reclassify};
use magnetar_server::db::torrents::{Supply, insert_dicts};
use magnetar_server::dht::screen::global_screen;
use magnetar_server::search_index::schema::{Fields, IndexDoc, TOKENIZER, analyzer};
use magnetar_server::search_index::source::{Blocked, Source, WalkPage};
use magnetar_server::search_index::{
    self, APPLY_BATCH, BUILD_CHUNK, BUILD_PARALLEL, IndexHit, Options, SearchIndex,
};
use serde_json::{Value as J, json};
use tokio::sync::watch;

use crate::common::fixtures::{dht_torrent, dict, hash, listing};
use crate::common::*;

const GIB: u64 = 1 << 30;
/// Longer than the loop goes without looking whether a commit is due (5 s).
const LOOKS: Duration = Duration::from_millis(6500);

fn q(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        min_trust: Some(0),
        descending: true,
        limit: 200,
        ..Default::default()
    }
}

/// The infohash numbers of a page (`ih`), in its order.
fn numbers(p: &SearchPage) -> Vec<u64> {
    p.hits
        .iter()
        .map(|h| u64::from_str_radix(&h.infohash, 16).unwrap())
        .collect()
}

/// A directory of the test, removed at the end of it.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        Dir(std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>())))
    }

    /// What a crash at this moment would leave.
    fn snapshot(&self) -> Dir {
        fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
            fs::create_dir_all(to)?;
            for e in fs::read_dir(from)? {
                let e = e?;
                let to = to.join(e.file_name());
                if e.file_type()?.is_dir() {
                    copy(&e.path(), &to)?;
                } else {
                    fs::copy(e.path(), to)?;
                }
            }
            Ok(())
        }
        // Merges go on in the background: once more when one finished during the copy.
        loop {
            let (d, before) = (Dir::new(), self.metas());
            if copy(&self.0, &d.0).is_ok() && self.metas() == before {
                return d;
            }
        }
    }

    fn metas(&self) -> Vec<Vec<u8>> {
        let dirs = self.entries().into_iter().map(|n| self.0.join(n));
        dirs.map(|d| fs::read(d.join("meta.json")).unwrap_or_default())
            .collect()
    }

    fn entries(&self) -> BTreeSet<String> {
        fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n != "serve.lock")
            .collect()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn open(s: &PgStore, dir: &Dir) -> Arc<SearchIndex> {
    SearchIndex::open_for(s.feed(), dir.0.clone())
        .await
        .unwrap()
}

/// Why the directory is refused.
async fn refused(s: &PgStore, dir: &Dir, options: Options) -> String {
    match SearchIndex::open_with(s.feed(), dir.0.clone(), options).await {
        Ok(_) => panic!("{} was accepted", dir.0.display()),
        Err(e) => {
            let e = e.to_string();
            assert!(e.contains(dir.0.to_str().unwrap()), "names the path: {e}");
            e
        }
    }
}

/// A complete index of the store's torrents in a new directory.
async fn built(s: &PgStore) -> (Dir, Arc<SearchIndex>) {
    let dir = Dir::new();
    let idx = open(s, &dir).await;
    search_index::build(s.feed(), &idx).await.unwrap();
    sync(s, &idx).await;
    assert!(idx.is_ready());
    (dir, idx)
}

async fn sync(s: &PgStore, idx: &Arc<SearchIndex>) {
    while search_index::apply_changes(s.feed(), idx).await.unwrap() > 0 {}
}

/// The search of a server that uses `idx`.
async fn found(s: &PgStore, idx: &Arc<SearchIndex>, text: &str) -> SearchPage {
    let s = PgStore::new(s.pools().clone());
    s.attach_search_index(idx.clone());
    s.search(&q(text), NOW).await.unwrap()
}

/// Torrent `n`, by publisher `n % 3 + 1`; a higher number is newer. Returns the torrent's id.
async fn release(s: &PgStore, n: u64) -> i64 {
    let t = torrent(
        n,
        n % 3 + 1,
        NOW - 1000 + n as i64,
        n,
        &format!("release {n}"),
    );
    put(s, t).await
}

/// A listing with its event; returns the torrent's id.
async fn put(s: &PgStore, t: T) -> i64 {
    listing(&s.pools().crawl, t).await.torrent_id
}

async fn execute(s: &PgStore, query: &'static str) {
    sqlx::query(query).execute(&s.pools().crawl).await.unwrap();
}

/// Delete torrent `n` with its listings.
async fn delete(s: &PgStore, n: u64) {
    sqlx::query("DELETE FROM torrents WHERE infohash = $1")
        .bind(hash(n))
        .execute(&s.pools().crawl)
        .await
        .unwrap();
}

async fn has_pending(s: &PgStore, n: i64) -> bool {
    s.feed().has_pending(n).await.unwrap()
}

/// Empty the change log, as if an index before this one had taken it all.
async fn settle(s: &PgStore) {
    let (ids, _) = s.feed().pending(5000, false).await.unwrap();
    s.feed().ack(&ids).await.unwrap();
}

/// Empty the change log and leave no trace of it.
async fn clear(s: &PgStore) {
    execute(s, "DELETE FROM search_changes").await;
}

/// Start a build as `search_index::build` does.
async fn begin(s: &PgStore, idx: &SearchIndex) -> String {
    let (acked, _) = s.feed().log_position().await.unwrap();
    idx.begin_build(acked).unwrap()
}

/// One page of the build's walk; returns its end.
async fn walk(s: &PgStore, idx: &SearchIndex, from: &str, rows: i64, commit: bool) -> String {
    let page = s.feed().newest_after(from, rows).await.unwrap();
    let docs = s.feed().load(&page.ids).await.unwrap();
    let to = page.cursor.unwrap();
    idx.add_build_chunk(docs, &to, commit).unwrap();
    to
}

async fn until(what: &str, f: impl AsyncFn() -> bool) {
    let started = Instant::now();
    while !f().await {
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{what}: not in 8 s"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `index_loop` for the length of a test.
struct Loop {
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Loop {
    fn start(s: &PgStore, idx: &Arc<SearchIndex>) -> Self {
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(search_index::index_loop(s.feed().clone(), idx.clone(), rx));
        Loop { stop, task }
    }

    async fn stop(self) {
        self.stop.send(true).unwrap();
        self.task.await.unwrap();
    }
}

/// Not timed: on a busy machine it takes longer than [`until`] allows. A build that failed is tried
/// again only after a minute, so the message says what the index reports.
async fn first_build(idx: &SearchIndex) {
    let started = Instant::now();
    while !idx.is_ready() {
        let took = started.elapsed();
        assert!(took < Duration::from_secs(40), "{:?}", idx.status());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An index that commits once an hour, its loop, and nothing queued.
async fn hourly(s: &PgStore) -> (Dir, Arc<SearchIndex>, Loop) {
    let dir = Dir::new();
    let options = Options {
        commit_every: Duration::from_secs(3600),
        ..Default::default()
    };
    let idx = SearchIndex::open_with(s.feed(), dir.0.clone(), options)
        .await
        .unwrap();
    s.attach_search_index(idx.clone());
    let first = release(s, 1).await;
    let l = Loop::start(s, &idx);
    first_build(&idx).await;
    // A pass follows the build, and one this: then the next one is an hour away.
    sqlx::query("INSERT INTO search_changes (torrent_id) VALUES ($1)")
        .bind(first)
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    idx.wake();
    until("first pass", async || !has_pending(s, 1).await).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    (dir, idx, l)
}

/// Turn `index-1` into the index of the versions that kept it at the top of the directory.
fn to_old_layout(dir: &Dir) {
    let one = dir.0.join("index-1");
    for e in fs::read_dir(&one).unwrap() {
        let e = e.unwrap();
        fs::rename(e.path(), dir.0.join(e.file_name())).unwrap();
    }
    fs::remove_dir(one).unwrap();
}

/// A complete index as another version would have written it: `change` edits its schema.
async fn foreign_index(s: &PgStore, dir: &Dir, change: impl FnOnce(&mut Vec<J>)) {
    let mut fields = serde_json::to_value(&Fields::default().schema).unwrap();
    change(fields.as_array_mut().unwrap());
    let schema: tantivy::schema::Schema = serde_json::from_value(fields).unwrap();
    let path = dir.0.join("index-1");
    fs::create_dir_all(&path).unwrap();
    let index = tantivy::Index::create_in_dir(&path, schema.clone()).unwrap();
    index.tokenizers().register(TOKENIZER, analyzer());
    let mut w = index.writer::<tantivy::TantivyDocument>(50 << 20).unwrap();
    if let Some(fields) = Fields::of(schema) {
        let page = s.feed().newest_after("", 1000).await.unwrap();
        for d in s.feed().load(&page.ids).await.unwrap() {
            w.add_document(fields.document(&d)).unwrap();
        }
    }
    let (_, last) = s.feed().log_position().await.unwrap();
    let id = s.feed().database_id().await.unwrap();
    let mut c = w.prepare_commit().unwrap();
    let payload = json!({"schema": 6, "db_id": id, "complete": true, "applied": last});
    c.set_payload(&payload.to_string());
    c.commit().unwrap();
    settle(s).await;
}

/// Rebuild with the same schema, from the layout of older versions: the old index answers in
/// full and follows the changes until the new one takes over.
#[tokio::test]
async fn the_old_index_answers_until_the_new_one_takes_over() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=20 {
        release(s, n).await;
    }
    let (dir, idx) = built(s).await;
    drop(idx);
    to_old_layout(&dir);
    fs::write(dir.0.join("notes.txt"), b"mine").unwrap();
    let idx = open(s, &dir).await;
    assert!(
        idx.is_ready(),
        "an index of the old layout is used as it is"
    );

    assert_eq!(begin(s, &idx).await, "");
    walk(s, &idx, "", 5, true).await;
    let page = found(s, &idx, "release").await;
    assert_eq!((page.total, page.partial), (20, false));
    let st = idx.status();
    assert_eq!(
        (st.state.as_str(), st.coverage.as_str()),
        ("building", "all")
    );
    assert_eq!(st.docs, 20, "of the index that answers");
    assert!(dir.entries().contains("index-1"), "{:?}", dir.entries());
    // A change during the build is in the old index, and later in the new one.
    release(s, 21).await;
    sync(s, &idx).await;
    assert_eq!(numbers(&found(s, &idx, "release").await)[0], 21);

    search_index::build(s.feed(), &idx).await.unwrap();
    assert!(idx.is_ready());
    assert_eq!(idx.status().state, "ready");
    let page = found(s, &idx, "release").await;
    assert_eq!(numbers(&page), (1..=21).rev().collect::<Vec<_>>());
    let left: BTreeSet<String> = ["index-1", "notes.txt"].map(String::from).into();
    assert_eq!(dir.entries(), left, "the old index is gone, nothing else");
    // The new one goes on following the changes, and is there after a restart.
    release(s, 22).await;
    sync(s, &idx).await;
    drop(idx);
    let idx = open(s, &dir).await;
    assert!(idx.is_ready());
    assert_eq!(idx.num_docs(), 22);
}

/// The version changed and this program can read the old index: it answers during the build. A
/// facet it does not have yet matches nothing and fails nothing.
#[tokio::test]
async fn an_older_version_answers_until_the_new_one_is_built() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=6 {
        release(s, n).await;
    }
    let dir = Dir::new();
    foreign_index(s, &dir, |f| f.retain(|e| e["name"] != "f_origin")).await;
    let idx = open(s, &dir).await;
    assert!(!idx.is_ready(), "a new one has to be built");
    assert!(idx.status().reason.unwrap().contains("version 6"));
    let page = found(s, &idx, "release").await;
    assert_eq!((page.total, page.partial), (6, false));
    let old = PgStore::new(s.pools().clone());
    old.attach_search_index(idx.clone());
    let origin = old.facets(&q(""), "origin", 10).await.unwrap();
    assert!(origin.unwrap().counts.is_empty());
    let kinds = old.facets(&q(""), "category", 10).await.unwrap();
    assert_eq!(kinds.unwrap().total, 6);
    let mut nostr = q("");
    nostr.origins = vec!["nostr".into()];
    assert_eq!(old.search(&nostr, NOW).await.unwrap().total, 0);
    // It takes changes too, during the build and before it.
    release(s, 7).await;
    sync(s, &idx).await;
    assert_eq!(found(s, &idx, "release").await.total, 7);

    search_index::build(s.feed(), &idx).await.unwrap();
    assert!(idx.is_ready());
    assert_eq!(old.search(&nostr, NOW).await.unwrap().total, 7);
    assert_eq!(dir.entries(), ["index-2".to_string()].into());
}

/// The running program cannot read the old index: searches get the newest torrents that are
/// ready, marked as partial, and what counts on the whole catalogue waits.
#[tokio::test]
async fn an_unreadable_version_gives_a_partial_index_newest_first() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=30 {
        release(s, n).await;
    }
    let dir = Dir::new();
    foreign_index(s, &dir, |f| {
        let title = f.iter_mut().find(|e| e["name"] == "title").unwrap();
        title["name"] = "name".into();
    })
    .await;
    let idx = open(s, &dir).await;
    s.attach_search_index(idx.clone());
    let why = idx.status().reason.unwrap();
    assert!(
        why.contains("version 6") && why.contains("cannot read"),
        "{why}"
    );
    let page = s.search(&q("release"), NOW).await.unwrap();
    assert!(page.partial && page.hits.is_empty(), "nothing is ready yet");

    begin(s, &idx).await;
    walk(s, &idx, "", 10, true).await;
    let page = s.search(&q("release"), NOW).await.unwrap();
    assert_eq!(numbers(&page), (21..=30).rev().collect::<Vec<_>>());
    assert!(page.partial && page.total_is_lower_bound);
    let st = idx.status();
    assert_eq!(
        (st.state.as_str(), st.coverage.as_str()),
        ("building", "part")
    );
    assert_eq!(st.docs, 10);
    assert!(dir.entries().contains("index-1"), "kept until the end");
    // Counts over a part would be wrong: none.
    assert!(!s.index_ready());
    let facet = s.facets(&q(""), "category", 10).await.unwrap();
    assert!(facet.is_none());

    // Watermarks do not move over the torrents that are missing.
    let base = spawn_server(s).await;
    let poll = async |since: i64| {
        reqwest::Client::new()
            .get(format!(
                "{base}/api/v1/saved-searches/poll?all=1&since={since}"
            ))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json::<J>()
            .await
            .unwrap()
    };
    let saved = SavedSearch {
        id: 0,
        name: "releases".into(),
        query: q("release"),
        notify: true,
        last_checked: None,
        last_seen_created_at: Some(NOW - 990),
    };
    s.put_saved_search(&saved).await.unwrap();
    let since = NOW - 1000 + 15;
    let p = poll(since).await;
    assert_eq!(
        (p["watermark"].as_i64(), &p["results"]),
        (Some(since), &json!([]))
    );
    let cfg = notifier_config();
    magnetar_server::daemons::notify_saved_searches(s, &cfg).await;
    let seen = |l: Vec<SavedSearch>| l[0].last_seen_created_at;
    assert_eq!(
        seen(s.list_saved_searches().await.unwrap()),
        Some(NOW - 990)
    );
    // Nor in a command that opens no index: there is no other search.
    let bare = PgStore::new(s.pools().clone());
    let e = bare.search(&q("release"), NOW).await.unwrap_err();
    assert!(e.to_string().contains("no search index"), "{e}");
    magnetar_server::daemons::notify_saved_searches(&bare, &cfg).await;
    assert_eq!(
        seen(s.list_saved_searches().await.unwrap()),
        Some(NOW - 990)
    );

    search_index::build(s.feed(), &idx).await.unwrap();
    let page = s.search(&q("release"), NOW).await.unwrap();
    assert_eq!((page.total, page.partial), (30, false));
    assert!(!page.total_is_lower_bound);
    assert_eq!(dir.entries(), ["index-2".to_string()].into());
    let p = poll(since).await;
    assert_eq!(p["watermark"].as_i64(), Some(NOW - 970));
    assert_eq!(p["results"][0]["hits"].as_array().unwrap().len(), 15);
    magnetar_server::daemons::notify_saved_searches(s, &cfg).await;
    assert_eq!(
        seen(s.list_saved_searches().await.unwrap()),
        Some(NOW - 970)
    );
}

fn notifier_config() -> magnetar_server::config::Config {
    use clap::Parser;
    magnetar_server::config::Cli::try_parse_from(["magnetar-server", "serve"])
        .unwrap()
        .config
}

/// Changes during a build, the block of a publisher among them, hold in both indexes.
#[tokio::test]
async fn changes_and_blocks_during_a_build_reach_both_indexes() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=12 {
        release(s, n).await;
    }
    let (_dir, idx) = built(s).await;
    let at = {
        begin(s, &idx).await;
        walk(s, &idx, "", 6, false).await
    };
    // Publisher 1 has 3, 6, 9, 12: two walked, two to come. 13 is new, 11 goes away.
    s.set_override(&hex64(1), Some(OverrideAction::Block))
        .await
        .unwrap();
    release(s, 13).await;
    delete(s, 11).await;
    sync(s, &idx).await;
    let want = vec![13, 10, 8, 7, 5, 4, 2, 1];
    assert_eq!(numbers(&found(s, &idx, "").await), want, "old index");
    let at = walk(s, &idx, &at, 3, true).await;
    walk(s, &idx, &at, 100, false).await;
    idx.finish_build(1).unwrap();
    assert_eq!(numbers(&found(s, &idx, "").await), want, "new index");
}

/// With no index that can answer, the partial one hides a block at once as well.
#[tokio::test]
async fn a_block_during_a_first_build_is_hidden() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=9 {
        release(s, n).await;
    }
    let dir = Dir::new();
    settle(s).await;
    let idx = open(s, &dir).await;
    begin(s, &idx).await;
    let at = walk(s, &idx, "", 6, true).await;
    s.set_override(&hex64(1), Some(OverrideAction::Block))
        .await
        .unwrap();
    sync(s, &idx).await;
    let page = found(s, &idx, "").await;
    assert!(page.partial);
    assert!(
        !numbers(&page).iter().any(|n| n % 3 == 0),
        "{:?}",
        numbers(&page)
    );
    walk(s, &idx, &at, 100, false).await;
    idx.finish_build(1).unwrap();
    assert_eq!(numbers(&found(s, &idx, "").await), [8, 7, 5, 4, 2, 1]);
}

/// `n` torrents of the DHT crawler with the ids 1 to `n` (a higher one is walked first), and an
/// empty change log.
async fn many(s: &PgStore, n: i64) {
    let mut tx = s.pools().crawl.begin().await.unwrap();
    for from in (1..=n).step_by(5000) {
        let dicts: Vec<_> = (from..(from + 5000).min(n + 1))
            .map(|g| dict(g as u64, "many", &[]))
            .collect();
        insert_dicts(&mut tx, &dicts, Supply::default())
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    let last: (i64, i64) = sqlx::query_as("SELECT min(id), max(id) FROM torrents")
        .fetch_one(&s.pools().crawl)
        .await
        .unwrap();
    assert_eq!(last, (1, n));
    clear(s).await;
}

/// A page is added in chunks, and the load of one can fail when those before it are in the
/// index. The next try meets them again: one document each, also when the change log was
/// applied in between, which commits the half page.
#[tokio::test]
async fn a_build_that_failed_inside_a_page_adds_no_torrent_twice() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    // The first page is committed; the second fails at its second chunk.
    let page = (BUILD_CHUNK * BUILD_PARALLEL * 2) as i64;
    let total = page + BUILD_CHUNK as i64 + 10;
    many(s, total).await;
    for changes_between in [false, true] {
        // The oldest, so the last the walk comes to.
        execute(
            s,
            "UPDATE torrents SET attrs = '{\"resolution\": 5}' WHERE id = 1",
        )
        .await;
        clear(s).await;
        let dir = Dir::new();
        let idx = open(s, &dir).await;
        search_index::build(s.feed(), &idx).await.unwrap_err();
        assert_eq!(idx.num_docs(), page as u64, "the first page");
        execute(s, "UPDATE torrents SET attrs = '{}' WHERE id = 1").await;
        clear(s).await;
        if changes_between {
            // The newest, in the first page.
            queue(s, total, total).await;
            sync(s, &idx).await;
            let half = (page + BUILD_CHUNK as i64) as u64;
            assert_eq!(idx.num_docs(), half, "committed with the change");
        }
        search_index::build(s.feed(), &idx).await.unwrap();
        assert_eq!(
            idx.num_docs(),
            total as u64,
            "changes between: {changes_between}"
        );
    }
}

/// Log a change of the torrents `from..=to`; returns the last log id.
async fn queue(s: &PgStore, from: i64, to: i64) -> i64 {
    sqlx::query("INSERT INTO search_changes (torrent_id) SELECT g FROM generate_series($1, $2) g")
        .bind(from)
        .bind(to)
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    s.feed().log_position().await.unwrap().1
}

/// An edit that touches more torrents than one batch (the block of a big publisher) goes on at
/// the next page of a build, before older changes, and does not wait for the interval.
#[tokio::test]
async fn a_long_edit_during_a_build_goes_on_at_the_next_page() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    // Two pages: the changes are applied twice before the build ends.
    many(s, (BUILD_CHUNK * BUILD_PARALLEL * 2) as i64 + 10).await;
    let edit = APPLY_BATCH + 3000;
    for backlog in [0, APPLY_BATCH] {
        clear(s).await;
        let before = queue(s, 1, backlog).await;
        queue(s, 1, edit).await;
        let dir = Dir::new();
        let options = Options {
            commit_every: Duration::from_secs(3600),
            ..Default::default()
        };
        let idx = SearchIndex::open_with(s.feed(), dir.0.clone(), options)
            .await
            .unwrap();
        idx.wake();
        search_index::build(s.feed(), &idx).await.unwrap();
        let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM search_changes")
            .fetch_all(&s.pools().crawl)
            .await
            .unwrap();
        let of_edit = left.iter().filter(|id| **id > before).count();
        assert_eq!(of_edit, 0, "backlog {backlog}: changes of the edit wait");
        assert_eq!(left.len() as i64, (backlog + edit - 2 * APPLY_BATCH).max(0));
    }
}

/// The directory as a crash leaves it at each step of a build beside an old index: the next
/// start answers in full, and ends with one complete index and nothing else.
#[tokio::test]
async fn a_crash_at_any_step_leaves_a_usable_index() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=25 {
        release(s, n).await;
    }
    let dir = Dir::new();
    // A readable older version, so that a build is needed at every start.
    foreign_index(s, &dir, |f| f.retain(|e| e["name"] != "f_origin")).await;
    let old = dir.snapshot();
    let mut steps: Vec<(&str, Dir)> = Vec::new();
    {
        let d = old.snapshot();
        fs::create_dir(d.0.join("index-2")).unwrap();
        steps.push(("directory made", d));
    }
    let idx = open(s, &dir).await;
    begin(s, &idx).await;
    steps.push(("empty index", dir.snapshot()));
    let at = walk(s, &idx, "", 10, true).await;
    steps.push(("part committed", dir.snapshot()));
    let at = walk(s, &idx, &at, 5, false).await;
    steps.push(("more added, not committed", dir.snapshot()));
    walk(s, &idx, &at, 100, true).await;
    steps.push(("all but the last commit", dir.snapshot()));
    idx.finish_build(1).unwrap();
    let done = dir.snapshot();
    let beside = |old_files: Dir| {
        fs::rename(done.0.join("index-2"), old_files.0.join("index-2")).unwrap();
        old_files
    };
    // Complete, the old one still there; then half deleted.
    let d = beside(old.snapshot());
    let half = d.snapshot();
    fs::remove_file(half.0.join("index-1/meta.json")).unwrap();
    let switched = [("switched", d), ("old half deleted", half)];

    for (step, d) in steps {
        let idx = open(s, &d).await;
        assert!(!idx.is_ready(), "{step}");
        let page = found(s, &idx, "release").await;
        assert_eq!(
            (page.total, page.partial),
            (25, false),
            "{step}: old answers"
        );
        search_index::build(s.feed(), &idx).await.unwrap();
        let page = found(s, &idx, "release").await;
        assert_eq!(numbers(&page), (1..=25).rev().collect::<Vec<_>>(), "{step}");
        assert_eq!(d.entries().len(), 1, "{step}: {:?}", d.entries());
        drop(idx);
        assert!(open(s, &d).await.is_ready(), "{step}: the next start");
    }
    for (step, d) in switched {
        let idx = open(s, &d).await;
        assert!(idx.is_ready(), "{step}: the new one answers");
        assert_eq!(found(s, &idx, "release").await.total, 25, "{step}");
        assert_eq!(d.entries(), ["index-2".to_string()].into(), "{step}");
    }
}

/// The same without an old index: what was committed is searchable and is not built again.
#[tokio::test]
async fn a_first_build_goes_on_where_a_crash_left_it() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=25 {
        release(s, n).await;
    }
    let dir = Dir::new();
    settle(s).await;
    let idx = open(s, &dir).await;
    begin(s, &idx).await;
    let at = walk(s, &idx, "", 10, true).await;
    walk(s, &idx, &at, 5, false).await;
    let crashed = dir.snapshot();
    let idx = open(s, &crashed).await;
    let page = found(s, &idx, "release").await;
    assert_eq!(numbers(&page), (16..=25).rev().collect::<Vec<_>>());
    assert!(page.partial);
    assert_eq!(begin(s, &idx).await, at);
    search_index::build(s.feed(), &idx).await.unwrap();
    assert_eq!(found(s, &idx, "release").await.total, 25);
    // An interrupted deletion of a build that was given up is no reason to build again.
    drop(idx);
    let half = crashed.0.join("index-9");
    fs::create_dir(&half).unwrap();
    fs::write(half.join("0123456789abcdef0123456789abcdef.idx"), b"x").unwrap();
    assert!(open(s, &crashed).await.is_ready());
    assert_eq!(crashed.entries().len(), 1);
}

/// An index restored from an older copy misses changes the log no longer has, a block among
/// them. It answers during the rebuild, without what is blocked, and says that it is not whole,
/// also after later changes and a restart.
#[tokio::test]
async fn an_index_that_missed_a_block_does_not_show_it() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=9 {
        release(s, n).await;
    }
    let (dir, idx) = built(s).await;
    let copy = dir.snapshot();
    // Missed by the copy: publisher 1 (3, 6, 9) is blocked, 4 is blocked, 10 arrives.
    s.set_override(&hex64(1), Some(OverrideAction::Block))
        .await
        .unwrap();
    delete(s, 4).await;
    sqlx::query(
        "INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ($1, 1, 'nostr')",
    )
    .bind(hash(4))
    .execute(&s.pools().crawl)
    .await
    .unwrap();
    release(s, 10).await;
    sync(s, &idx).await;
    drop(idx);

    let idx = open(s, &copy).await;
    assert!(!idx.is_ready() && !idx.is_whole());
    let page = found(s, &idx, "").await;
    assert_eq!(numbers(&page), [8, 7, 5, 2, 1]);
    assert!(page.partial && page.total_is_lower_bound);
    // A later change takes the index past the gap in the log.
    release(s, 11).await;
    sync(s, &idx).await;
    drop(idx);
    let idx = open(s, &copy).await;
    assert!(
        !idx.is_ready() && !idx.is_whole(),
        "still misses torrent 10"
    );
    assert!(found(s, &idx, "").await.partial);
    search_index::build(s.feed(), &idx).await.unwrap();
    let page = found(s, &idx, "").await;
    assert_eq!(numbers(&page), [11, 10, 8, 7, 5, 2, 1]);
    assert!(!page.partial);
}

static FREE: AtomicU64 = AtomicU64::new(0);

#[tokio::test]
async fn too_little_disk_refuses_the_build_and_keeps_the_old_index() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=8 {
        release(s, n).await;
    }
    let options = Options {
        free_bytes: |_| Ok(FREE.load(Ordering::Relaxed)),
        ..Default::default()
    };
    // Nothing to search and no room to build it: no start.
    let none = Dir::new();
    let e = refused(s, &none, options).await;
    assert!(e.contains("needs 256 MiB free, 0 MiB are"), "{e}");

    let dir = Dir::new();
    foreign_index(s, &dir, |f| f.retain(|e| e["name"] != "f_origin")).await;
    let idx = SearchIndex::open_with(s.feed(), dir.0.clone(), options)
        .await
        .unwrap();
    let e = search_index::build(s.feed(), &idx).await.unwrap_err();
    assert!(e.to_string().contains("the old index stays"), "{e}");
    let st = idx.status();
    assert_eq!((st.state.as_str(), st.coverage.as_str()), ("error", "all"));
    assert_eq!(st.error, Some(e.to_string()));
    assert_eq!(found(s, &idx, "").await.total, 8);
    assert_eq!(dir.entries(), ["index-1".to_string()].into());
    // It follows the changes all the same, with room for them but not for a build.
    FREE.store(128 << 20, Ordering::Relaxed);
    release(s, 9).await;
    sync(s, &idx).await;
    assert_eq!(found(s, &idx, "").await.total, 9);

    // The disk fills up during a build: the half-built index goes, not the old one.
    FREE.store(GIB, Ordering::Relaxed);
    let full = Options {
        free_bytes: |_| {
            // The first look is at the start of the build.
            Ok(FREE.swap(1 << 20, Ordering::Relaxed))
        },
        ..Default::default()
    };
    drop(idx);
    let idx = SearchIndex::open_with(s.feed(), dir.0.clone(), full)
        .await
        .unwrap();
    let e = search_index::build(s.feed(), &idx).await.unwrap_err();
    assert!(e.to_string().contains("only 1 MiB are free"), "{e}");
    assert_eq!(dir.entries(), ["index-1".to_string()].into());
    assert_eq!(found(s, &idx, "").await.total, 9);

    // Room again.
    drop(idx);
    let idx = open(s, &dir).await;
    search_index::build(s.feed(), &idx).await.unwrap();
    assert!(idx.is_ready() && idx.status().error.is_none());
}

#[tokio::test]
async fn a_damaged_index_is_moved_aside() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=5 {
        release(s, n).await;
    }
    let (dir, idx) = built(s).await;
    drop(idx);
    let damage = |at: PathBuf| {
        let seg = fs::read_dir(at)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "idx"));
        fs::remove_file(seg.expect("a segment file")).unwrap();
    };
    for old_layout in [false, true] {
        let mut at = dir
            .0
            .join(dir.entries().iter().find(|n| *n != "damaged").unwrap());
        if old_layout {
            fs::rename(&at, dir.0.join("index-1")).unwrap();
            to_old_layout(&dir);
            at = dir.0.clone();
        }
        damage(at.clone());
        let meta = fs::read(at.join("meta.json")).unwrap();
        let idx = open(s, &dir).await;
        let why = idx.status().reason.unwrap();
        assert!(why.contains("damaged"), "{why}");
        let aside = fs::read(dir.0.join("damaged/meta.json")).unwrap();
        assert!(aside == meta, "kept as it was, in place of the one before");
        search_index::build(s.feed(), &idx).await.unwrap();
        assert_eq!(found(s, &idx, "release").await.total, 5);
        assert_eq!(dir.entries().len(), 2, "{:?}", dir.entries());
    }
}

#[tokio::test]
async fn an_unusable_directory_is_refused_with_its_path_and_the_reason() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    release(s, 1).await;
    let default = Options::default;

    let other = Dir::new();
    fs::create_dir(&other.0).unwrap();
    fs::write(other.0.join("notes.txt"), b"mine").unwrap();
    let e = refused(s, &other, default()).await;
    assert!(
        e.contains("notes.txt") && e.contains("no search index"),
        "{e}"
    );
    assert_eq!(other.entries(), ["notes.txt".to_string()].into());
    // A new file system is not somebody's directory.
    let fresh = Dir::new();
    fs::create_dir_all(fresh.0.join("lost+found")).unwrap();
    open(s, &fresh).await;

    let file = Dir::new();
    fs::write(&file.0, b"mine").unwrap();
    assert!(refused(s, &file, default()).await.contains("cannot be"));
    assert_eq!(fs::read(&file.0).unwrap(), b"mine");
    fs::remove_file(&file.0).unwrap();

    let (dir, idx) = built(s).await;
    let e = refused(s, &dir, default()).await;
    assert!(e.contains("in use by another"), "{e}");
    drop(idx);

    fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o555)).unwrap();
    let e = refused(s, &dir, default()).await;
    assert!(e.contains("cannot be written"), "{e}");
    fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o755)).unwrap();
    // No permission to read the index: it is not damaged, and stays where it is.
    let one = dir.0.join("index-1");
    fs::set_permissions(&one, fs::Permissions::from_mode(0o000)).unwrap();
    let e = SearchIndex::open_for(s.feed(), dir.0.clone()).await.err();
    fs::set_permissions(&one, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(e.unwrap().to_string().contains("index-1"));
    assert_eq!(dir.entries(), ["index-1".to_string()].into());
    assert!(open(s, &dir).await.is_ready());
}

/// The directory of the build stops taking writes: the index that answers is not held up.
#[tokio::test]
async fn a_build_that_cannot_be_written_does_not_hold_up_the_changes() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=6 {
        release(s, n).await;
    }
    let (dir, idx) = built(s).await;
    begin(s, &idx).await;
    walk(s, &idx, "", 3, true).await;
    let two = dir.0.join("index-2");
    fs::set_permissions(&two, fs::Permissions::from_mode(0o555)).unwrap();
    release(s, 7).await;
    sync(s, &idx).await;
    fs::set_permissions(&two, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(found(s, &idx, "").await.total, 7);
    assert!(!has_pending(s, 1).await);
    // The next try starts over and holds it too.
    search_index::build(s.feed(), &idx).await.unwrap();
    assert_eq!(numbers(&found(s, &idx, "").await), [7, 6, 5, 4, 3, 2, 1]);
}

/// The files of the index that answers vanish during a build: a change it cannot take (a block,
/// say) must not stay visible. The part of the new index that is ready answers instead.
#[tokio::test]
async fn an_index_that_breaks_during_a_build_stops_answering() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=6 {
        release(s, n).await;
    }
    let (dir, idx) = built(s).await;
    begin(s, &idx).await;
    let at = walk(s, &idx, "", 4, true).await;
    fs::rename(dir.0.join("index-1"), dir.0.join("gone")).unwrap();
    s.set_override(&hex64(1), Some(OverrideAction::Block))
        .await
        .unwrap();
    sync(s, &idx).await;
    let page = found(s, &idx, "").await;
    assert!(page.partial);
    assert_eq!(numbers(&page), [5, 4]);
    walk(s, &idx, &at, 100, false).await;
    idx.finish_build(1).unwrap();
    assert_eq!(numbers(&found(s, &idx, "").await), [5, 4, 2, 1]);
}

/// Changes wait for the interval, or for `APPLY_BATCH` of them; a user's edit does not wait.
#[tokio::test]
async fn changes_wait_for_the_interval_a_full_batch_or_an_edit() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let (_dir, _idx, l) = hourly(s).await;
    let total = async || s.search(&q("release"), NOW).await.unwrap().total;
    release(s, 2).await;
    tokio::time::sleep(LOOKS).await;
    assert_eq!(total().await, 1, "waits for the next commit");
    // The edit brings the changes that waited along.
    s.set_override(&hex64(2), Some(OverrideAction::Block))
        .await
        .unwrap();
    until("block", async || {
        numbers(&s.search(&q("release"), NOW).await.unwrap()) == [2]
    })
    .await;
    // A full batch.
    until("queue", async || !has_pending(s, 1).await).await;
    let third = release(s, 3).await;
    let queue = async |n: i64| {
        sqlx::query(
            "INSERT INTO search_changes (torrent_id) SELECT $1 FROM generate_series(1, $2)",
        )
        .bind(third)
        .bind(n)
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    };
    let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM search_changes")
        .fetch_one(&s.pools().crawl)
        .await
        .unwrap();
    queue(APPLY_BATCH - waiting - 1).await;
    assert!(!has_pending(s, APPLY_BATCH).await);
    tokio::time::sleep(LOOKS).await;
    assert_eq!(total().await, 1, "one change short of a batch");
    queue(1).await;
    until("batch", async || total().await == 2).await;
    l.stop().await;
}

/// The edit is the newest change: behind a long backlog it still comes first.
#[tokio::test]
async fn an_edit_is_applied_before_the_backlog() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let mut ids = Vec::new();
    for n in 1..=3 {
        ids.push(release(s, n).await);
    }
    let (_, first) = s.feed().pending(1, false).await.unwrap();
    let (newest, last) = s.feed().pending(1, true).await.unwrap();
    assert_eq!((first, last), (vec![ids[0]], vec![ids[2]]));
    let (acked, issued) = s.feed().log_position().await.unwrap();
    s.feed().ack(&newest).await.unwrap();
    let (now, _) = s.feed().log_position().await.unwrap();
    assert!(acked < now && now == issued);
    let (_, rest) = s.feed().pending(9, false).await.unwrap();
    assert!(rest.contains(&ids[0]), "what was skipped is still queued");
}

fn plain_doc(n: u64) -> IndexDoc {
    IndexDoc {
        infohash: ih(n),
        torrent_id: n as i64,
        files_variant: None,
        event_id: hex64(n),
        pubkey: hex64(1),
        publishers: vec![hex64(1)],
        publisher_trust: vec![0],
        titles: vec![format!("release {n}")],
        files_text: String::new(),
        description: String::new(),
        category: Category::Other,
        category_path: Vec::new(),
        created_at: NOW,
        total_size: None,
        file_count: 0,
        trust: 0,
        pow_bits: 0,
        source_url: None,
        best_peers: None,
        media: None,
        attrs: None,
        dht_adult: false,
        origin: Origin::Nostr,
        probe_tags: Vec::new(),
    }
}

/// SI-2: with four writer threads every small commit left up to four segments, of a dozen
/// synced files each.
#[tokio::test]
async fn a_commit_of_changes_makes_one_segment() {
    let dir = Dir::new();
    let idx = SearchIndex::open(&dir.0, "db").unwrap();
    idx.begin_build(0).unwrap();
    idx.finish_build(0).unwrap();
    for commit in 1..=5u64 {
        let docs: Vec<IndexDoc> = (0..200).map(|n| plain_doc(commit * 1000 + n)).collect();
        let ids: Vec<i64> = docs.iter().map(|d| d.torrent_id).collect();
        idx.replace(&ids, docs, commit as i64).unwrap();
        assert_eq!(idx.segments() as u64, commit);
    }
    assert_eq!(idx.num_docs(), 1000);
    drop(idx);
    let idx = SearchIndex::open(&dir.0, "db").unwrap();
    idx.replace(&[1], vec![plain_doc(1)], 6).unwrap();
    assert_eq!(idx.segments(), 6, "after a restart too");
}

/// SI-5: a big segment whose documents were replaced is rewritten without them.
#[tokio::test]
async fn replaced_documents_leave_the_disk() {
    let dir = Dir::new();
    let idx = SearchIndex::open(&dir.0, "db").unwrap();
    let docs = |from: u64, n: u64| -> Vec<IndexDoc> { (from..from + n).map(plain_doc).collect() };
    idx.begin_build(0).unwrap();
    idx.finish_build(0).unwrap();
    let put = |d: Vec<IndexDoc>, at| {
        let ids: Vec<i64> = d.iter().map(|d| d.torrent_id).collect();
        idx.replace(&ids, d, at).unwrap();
    };
    put(docs(0, 12_000), 1);
    put(docs(0, 5_000), 2);
    // The merge runs behind the commit; a later commit takes its result in.
    let started = Instant::now();
    let mut at = 2;
    loop {
        at += 1;
        put(docs(0, 1), at);
        let meta: J =
            serde_json::from_slice(&fs::read(dir.0.join("index-1/meta.json")).unwrap()).unwrap();
        let written: u64 = meta["segments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["max_doc"].as_u64().unwrap())
            .sum();
        if written < 12_100 {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{meta}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(idx.num_docs(), 12_000);
}

/// `serve` attaches the index at once, or does not start.
#[tokio::test]
async fn serve_opens_the_index_or_does_not_start() {
    use clap::Parser;
    use magnetar_server::server::open_search_index;
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    release(s, 1).await;
    let (dir, idx) = built(s).await;
    drop(idx);
    fs::write(dir.0.join("notes.txt"), b"mine").unwrap();
    let cfg = |dir: &Dir| {
        let dir = dir.0.to_str().unwrap();
        let args = ["magnetar-server", "--search-index-dir", dir, "serve"];
        magnetar_server::config::Cli::try_parse_from(args)
            .unwrap()
            .config
    };
    assert_eq!(cfg(&dir).search_commit_secs, 60);
    let store = || PgStore::new(s.pools().clone());
    let before = dir.entries();
    let on = store();
    let idx = open_search_index(&on, &cfg(&dir)).await.unwrap();
    assert!(idx.is_ready() && on.index_ready());
    assert_eq!(dir.entries(), before);
    let other = Dir::new();
    fs::create_dir(&other.0).unwrap();
    fs::write(other.0.join("films.txt"), b"mine").unwrap();
    let e = open_search_index(&store(), &cfg(&other))
        .await
        .err()
        .unwrap();
    let e = format!("{e:#}");
    assert!(
        e.contains("MAGNETAR_SEARCH_INDEX_DIR")
            && e.contains(other.0.to_str().unwrap())
            && e.contains("films.txt"),
        "{e}"
    );
}

/// A torrent whose name the block list refuses leaves the results at once, by each way a block of a
/// stored torrent can come: a Nostr event, a worker's dict, the walk after a change of the rules.
#[tokio::test]
async fn a_blocked_torrent_does_not_wait_for_the_regular_commit() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let crawl = &s.pools().crawl;
    let (_dir, idx, l) = hourly(s).await;
    let shown = async || s.search(&q("stored"), NOW).await.unwrap().total;

    let bad = fleet::info("Zorblax.Name", "0");
    let h = fleet::sha1(&bad);
    let (base, _) = fleet::spawn(s, 900).await;
    let worker = fleet::client(&base, fleet::W1);
    fleet::triage_one(&worker, h).await;
    dht_torrent(crawl, 50, "stored one", &[]).await;
    let two = dht_torrent(crawl, 51, "stored two", &[]).await;
    sqlx::query("UPDATE torrents SET infohash = $1 WHERE id = $2")
        .bind(InfoHash(h))
        .bind(two)
        .execute(crawl)
        .await
        .unwrap();
    dht_torrent(crawl, 52, "stored zorblax three", &[]).await;
    idx.wake();
    until("the three", async || shown().await == 3).await;

    let tags = vec![
        vec!["title".to_string(), "a zorblax torrent".to_string()],
        vec!["x".to_string(), ih(50)],
    ];
    let event = signed(&nostr::prelude::Keys::generate(), 2003, tags, "");
    let out = s.ingest_page(&[event], magnetar_core::now()).await.unwrap();
    assert_eq!(out, [IngestOutcome::Rejected(Rejection::Blocked)]);
    until("a Nostr event", async || shown().await == 2).await;

    let a = fleet::upload(&worker, vec![fleet::meta(h, &bad)]).await;
    assert_eq!((a.blocked, a.stored), (1, 0), "{a:?}");
    until("a worker's dict", async || shown().await == 1).await;

    // As `serve` runs it.
    let store = s.clone();
    let mut walk =
        Reclassify::new(global_screen().unwrap()).when_forgotten(move || store.wake_search_index());
    let jobs = Jobs::new(crawl.clone(), watch::channel(false).1);
    assert_eq!(jobs.run(&mut walk).await.unwrap(), Ended::Finished);
    assert_eq!(walk.total.blocked, 1);
    until("the walk", async || shown().await == 0).await;
    l.stop().await;
}

/// `put_trust` alone (the crawler's daemon, not a user) does not wake the index.
#[tokio::test]
async fn computed_scores_wait_for_the_regular_commit() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let (_dir, _idx, l) = hourly(s).await;
    s.put_trust(&TrustScore {
        pubkey: hex64(2),
        score: 40,
        factors: vec![],
        root: None,
        computed_at: NOW,
        graph_version: 1,
    })
    .await
    .unwrap();
    tokio::time::sleep(LOOKS).await;
    assert_eq!(s.search(&q(""), NOW).await.unwrap().hits[0].trust, 0);
    s.wake_search_index();
    until("wake", async || {
        s.search(&q(""), NOW).await.unwrap().hits[0].trust == 40
    })
    .await;
    l.stop().await;
}

/// What of a file is overwritten.
#[derive(Clone, Copy)]
enum Part {
    /// 16 bytes of the first block of stored documents.
    Block,
    /// What is only read when something is looked up.
    Data,
    /// All blocks, and the list of them that is read when the index is opened.
    Blocks,
}

/// Overwrite `part` of the files `.{ext}` of `index-{number}` in place, as a failing disk would.
fn spoil(dir: &Dir, number: u64, ext: &str, byte: u8, part: Part) {
    use std::os::unix::fs::FileExt;
    let mut spoiled = 0;
    for e in fs::read_dir(dir.0.join(format!("index-{number}"))).unwrap() {
        let path = e.unwrap().path();
        if path.extension().is_some_and(|x| x == ext) {
            let bytes = fs::read(&path).unwrap();
            let len_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            // Tantivy's footer ends with its length and a magic number.
            let body = bytes.len() - 8 - len_at(bytes.len() - 8) as usize;
            let (from, to) = match part {
                // The first four bytes are the size of the block.
                Part::Block => (4, 20),
                Part::Data if ext == "fast" => (0, body / 2),
                // The table of the fields is at the end, then its length.
                Part::Data => (0, body - 4 - len_at(body - 4) as usize),
                // It ends with 28 bytes that say where the list is.
                Part::Blocks => (0, body - 28),
            };
            // Tantivy makes them read-only.
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.write_all_at(&vec![byte; to - from], from as u64).unwrap();
            spoiled += 1;
        }
    }
    assert!(spoiled > 0);
}

/// Damage that a search meets while the server runs: that search fails, for there is no other
/// one, and a new index is built. As soon as a part of it is ready, it answers.
#[tokio::test]
async fn damage_met_by_a_search_has_a_new_index_built() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=5 {
        release(s, n).await;
    }
    let (dir, idx) = built(s).await;
    s.attach_search_index(idx.clone());
    // A query that cannot run says nothing about the files.
    let deep = SearchQuery {
        offset: u32::MAX,
        ..q("release")
    };
    s.search(&deep, NOW).await.unwrap_err();
    assert!(idx.is_ready());

    spoil(&dir, 1, "store", 0xff, Part::Block);
    let e = s.search(&q("release"), NOW).await.unwrap_err().to_string();
    assert!(e.contains("index-1"), "{e}");
    let why = idx.status().reason.unwrap();
    assert!(!idx.is_ready() && why.contains("damaged"), "{why}");
    s.search(&q("release"), NOW).await.unwrap_err();

    // The new one is empty: "nothing found" would be wrong.
    begin(s, &idx).await;
    s.search(&q("release"), NOW).await.unwrap_err();
    walk(s, &idx, "", 2, true).await;
    let page = s.search(&q("release"), NOW).await.unwrap();
    assert_eq!((numbers(&page), page.partial), (vec![5, 4], true));
    // After a crash, the new one is gone on with.
    let crash = dir.snapshot();
    let again = open(s, &crash).await;
    assert!(!again.is_ready());
    search_index::build(s.feed(), &again).await.unwrap();
    assert_eq!(numbers(&found(s, &again, "release").await), [5, 4, 3, 2, 1]);
    assert_eq!(
        crash.entries(),
        ["damaged", "index-2"].map(String::from).into()
    );

    search_index::build(s.feed(), &idx).await.unwrap();
    let page = s.search(&q("release"), NOW).await.unwrap();
    assert_eq!((numbers(&page), page.partial), (vec![5, 4, 3, 2, 1], false));
    assert!(idx.is_ready());
}

/// Tantivy panics on some damaged files and returns an error of any kind on others. A restart
/// does not see any of this: these files are first read by a search.
#[tokio::test]
async fn damage_of_every_kind_is_recognised() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=5 {
        release(s, n).await;
    }
    let search = async |idx: &Arc<SearchIndex>| {
        search_index::search(s.feed(), idx, &q("release"), 0, NOW).await
    };
    for (ext, byte) in [("fast", 0), ("fast", 0xff), ("idx", 0xff), ("term", 0xff)] {
        for restart in [false, true] {
            let what = format!(".{ext} filled with {byte:#x}, restart: {restart}");
            let (dir, mut idx) = built(s).await;
            spoil(&dir, 1, ext, byte, Part::Data);
            if restart {
                drop(idx);
                idx = open(s, &dir).await;
                assert!(idx.is_ready(), "{what}");
            }
            let e = search(&idx).await.map(|p| p.total).unwrap_err().to_string();
            assert!(e.contains("index-1"), "{what}: {e}");
            let why = idx.status().reason.unwrap_or_default();
            assert!(why.contains("damaged"), "{what}: {why}");
            search_index::build(s.feed(), &idx).await.unwrap();
            assert!(idx.is_ready(), "{what}");
            assert_eq!(search(&idx).await.unwrap().total, 5, "{what}");
        }
    }
}

/// A complete index of `n` documents from `plain_doc(10_000)` on, without a database. All numbers
/// have five digits: none starts with another one.
fn plain(n: u64) -> (Dir, SearchIndex) {
    let dir = Dir::new();
    let idx = SearchIndex::open(&dir.0, "db").unwrap();
    idx.begin_build(0).unwrap();
    idx.add_build_chunk((10_000..10_000 + n).map(plain_doc).collect(), "x", true)
        .unwrap();
    idx.finish_build(0).unwrap();
    (dir, idx)
}

/// Hits for the torrent `n` and whether they are marked partial; Err = the search failed.
fn hits(idx: &SearchIndex, n: u64) -> Result<(u64, bool), String> {
    let query = search_index::index_query(&q(""), &n.to_string(), 0, None);
    let r = idx.search(&query).map_err(|e| e.to_string())?;
    assert_eq!(r.hits.len() as u64, r.total);
    Ok((r.total, r.partial))
}

/// The damaged index goes on answering what it can during the whole build. The rest fails, and
/// is never answered with "nothing" by a new index that holds nothing yet.
#[test]
fn a_damaged_index_answers_what_it_still_can() {
    let (dir, idx) = plain(3000);
    spoil(&dir, 1, "store", 0xff, Part::Block);
    let (bad, good): (Vec<u64>, Vec<u64>) = (10_000..13_000).partition(|n| hits(&idx, *n).is_err());
    assert!(!bad.is_empty() && !good.is_empty(), "{} fail", bad.len());
    let (bad, good, other) = (bad[0], good[0], good[good.len() - 1]);
    assert!(!idx.is_ready() && !idx.is_whole());

    idx.begin_build(0).unwrap();
    hits(&idx, bad).unwrap_err();
    assert_eq!(hits(&idx, good), Ok((1, true)));
    assert!(idx.is_complete());

    // Its other files are sound, so changes still reach it.
    idx.replace(&[good as i64], vec![], 1).unwrap();
    assert_eq!(hits(&idx, good), Ok((0, true)));
    idx.replace(&[good as i64], vec![plain_doc(good)], 2)
        .unwrap();
    assert_eq!(hits(&idx, good), Ok((1, true)));
    // The new one now holds that change, and still none of the walk.
    hits(&idx, bad).unwrap_err();

    idx.add_build_chunk(vec![plain_doc(bad)], "x", true)
        .unwrap();
    assert_eq!(hits(&idx, bad), Ok((1, true)));
    assert_eq!(hits(&idx, other).map(|h| h.0), Ok(1), "only in the old one");
    idx.finish_build(0).unwrap();
    assert_eq!(hits(&idx, bad), Ok((1, false)));
    assert!(idx.is_ready());
}

/// Tantivy aborts the whole process when it meets damage while it applies deletions: none are
/// tried on an index known to be damaged.
#[test]
fn changes_do_not_abort_on_a_damaged_index() {
    let (dir, idx) = plain(3000);
    spoil(&dir, 1, "idx", 0, Part::Data);
    hits(&idx, 10_000).unwrap_err();
    let changed: Vec<i64> = (10_000..12_000).collect();
    let change = || idx.replace(&changed, vec![plain_doc(10_000)], 1);
    change().unwrap_err();
    assert!(idx.status().reason.unwrap().contains("damaged"));
    idx.begin_build(0).unwrap();
    // The old index can still be browsed, and the new one is empty: the changes wait.
    change().unwrap_err();
    assert!(idx.is_complete());
    idx.add_build_chunk(vec![plain_doc(12_999)], "x", true)
        .unwrap();
    // From here on the old one would show what the changes hide.
    change().unwrap();
    assert!(!idx.is_complete());
    assert_eq!(hits(&idx, 12_999), Ok((1, true)));
    idx.finish_build(0).unwrap();
    assert_eq!(hits(&idx, 12_999), Ok((1, false)));
}

/// Damage of any file can end the process: an abort in a thread of Tantivy, an allocation of
/// 100 TiB. After a crash an index is only opened when its files are sound.
#[test]
fn after_a_crash_the_files_are_checked() {
    for (ext, part) in [
        ("idx", Part::Data),
        ("fieldnorm", Part::Data),
        ("store", Part::Block),
    ] {
        let (dir, idx) = plain(3000);
        let sound = dir.snapshot();
        assert!(SearchIndex::open(&sound.0, "db").unwrap().is_ready());
        spoil(&dir, 1, ext, 0xff, part);
        let crash = dir.snapshot();
        drop(idx);
        // Closed as it should be: nothing is read that is not needed.
        assert!(SearchIndex::open(&dir.0, "db").unwrap().is_ready(), "{ext}");
        let idx = SearchIndex::open(&crash.0, "db").unwrap();
        let why = idx
            .status()
            .reason
            .unwrap_or_else(|| panic!("{ext}: not noticed"));
        assert!(why.contains("damaged") && why.contains(ext), "{why}");
        assert!(crash.entries().contains("damaged"));
        // The changes that ended the process.
        let changed: Vec<i64> = (10_000..12_000).collect();
        idx.replace(&changed, vec![], 1).unwrap();
    }
}

/// A panic while an index is opened would end every start until someone deletes the index.
#[test]
fn an_index_that_panics_when_opened_is_moved_aside() {
    let (dir, idx) = plain(3000);
    drop(idx);
    spoil(&dir, 1, "store", 0, Part::Blocks);
    let idx = SearchIndex::open(&dir.0, "db").unwrap();
    assert!(idx.status().reason.unwrap().contains("damaged"));
    assert!(dir.entries().contains("damaged"), "{:?}", dir.entries());
}

/// The files of an unfinished build can be damaged too: going on with it would fail for ever.
#[test]
fn a_damaged_build_starts_over() {
    let dir = Dir::new();
    let idx = SearchIndex::open(&dir.0, "db").unwrap();
    idx.begin_build(0).unwrap();
    idx.add_build_chunk((1..=10).map(plain_doc).collect(), "x", true)
        .unwrap();
    drop(idx);
    spoil(&dir, 1, "term", 0xff, Part::Data);
    let idx = SearchIndex::open(&dir.0, "db").unwrap();
    assert_eq!(idx.begin_build(0).unwrap(), "x");
    let next = || idx.add_build_chunk(vec![plain_doc(11)], "y", true);
    next().unwrap_err();
    assert_eq!(idx.begin_build(0).unwrap(), "", "from the start");
    next().unwrap();
    idx.finish_build(0).unwrap();
    assert_eq!((idx.num_docs(), idx.is_ready()), (1, true));
}

/// An index that misses changes has what was blocked meanwhile taken out at the start. When its
/// files do not allow that, it must not answer, and the server must start.
#[tokio::test]
async fn a_damaged_index_that_cannot_hide_a_block_does_not_answer() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    for n in 1..=5 {
        release(s, n).await;
    }
    let (dir, idx) = built(s).await;
    drop(idx);
    // Another index took this change.
    s.set_override(&hex64(2), Some(OverrideAction::Block))
        .await
        .unwrap();
    settle(s).await;
    spoil(&dir, 1, "term", 0xff, Part::Data);
    let idx = open(s, &dir).await;
    assert!(!idx.is_complete());
    assert_eq!(found(s, &idx, "").await.total, 0);
    search_index::build(s.feed(), &idx).await.unwrap();
    assert_eq!(numbers(&found(s, &idx, "").await), [5, 3, 2]);
}

/// The loop builds it without waiting for the next commit.
#[tokio::test]
async fn the_loop_replaces_a_damaged_index_at_once() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let (dir, idx, l) = hourly(s).await;
    spoil(&dir, 1, "fast", 0, Part::Data);
    s.search(&q("release"), NOW).await.unwrap_err();
    until("new index", async || idx.is_ready()).await;
    assert_eq!(numbers(&s.search(&q("release"), NOW).await.unwrap()), [1]);
    l.stop().await;
}

/// A read of the build that the database fails for a moment (here a lock held too long) is made
/// again: the build is not given up.
#[tokio::test]
async fn a_build_waits_out_a_passing_database_error() {
    let Some(db) = test_db().await else { return };
    for n in 1..=3 {
        release(&db.store, n).await;
    }
    // The pools of `serve`, with their lock timeout.
    let s = db.serve_store().await;
    let s = &s;
    let dir = Dir::new();
    let idx = open(s, &dir).await;
    let mut lock = s.pools().crawl.begin().await.unwrap();
    sqlx::query("LOCK TABLE torrents IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let pid = backend_pid(&mut lock).await;
    let blocked = async || -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
        )
        .bind(pid)
        .fetch_one(&s.pools().user)
        .await
        .unwrap()
    };
    let build = tokio::spawn({
        let (feed, idx) = (s.feed().clone(), idx.clone());
        async move { search_index::build(&feed, &idx).await }
    });
    until("the build waits", &blocked).await;
    // Its lock timeout (5 s) ends the wait; then the lock goes.
    until("the lock timeout", async || !blocked().await).await;
    lock.rollback().await.unwrap();
    assert_eq!(build.await.unwrap().unwrap(), 3);
    assert!(idx.is_ready() && idx.status().error.is_none());
}

/// A database that has one page of empty torrent ids for each try of a build and then fails;
/// with `stuck` it fails before the page.
#[derive(Clone, Default)]
struct Failing {
    stuck: bool,
    tries: Arc<Mutex<Vec<tokio::time::Instant>>>,
    paged: Arc<AtomicBool>,
    page: Arc<AtomicU64>,
}

impl Source for Failing {
    async fn database_id(&self) -> Result<String> {
        Ok("failing".into())
    }
    async fn log_position(&self) -> Result<(i64, i64)> {
        Ok((0, 0))
    }
    async fn count(&self) -> Result<u64> {
        self.tries.lock().unwrap().push(tokio::time::Instant::now());
        self.paged.store(false, Ordering::Relaxed);
        Ok(100)
    }
    async fn newest_after(&self, _: &str, _: i64) -> Result<WalkPage> {
        if self.stuck || self.paged.swap(true, Ordering::Relaxed) {
            return Err(Error::Other("broken".into()));
        }
        Ok(WalkPage {
            ids: Vec::new(),
            cursor: Some(self.page.fetch_add(1, Ordering::Relaxed).to_string()),
        })
    }
    async fn load(&self, _: &[i64]) -> Result<Vec<IndexDoc>> {
        Ok(Vec::new())
    }
    async fn pending(&self, _: i64, _: bool) -> Result<(Vec<i64>, Vec<i64>)> {
        Ok(Default::default())
    }
    async fn has_pending(&self, _: i64) -> Result<bool> {
        Ok(false)
    }
    async fn intent(&self, _: i64) -> Result<()> {
        Ok(())
    }
    async fn ack(&self, _: &[i64]) -> Result<()> {
        Ok(())
    }
    async fn blocked(&self) -> Result<Blocked> {
        unreachable!()
    }
    async fn resolve_media(&self, _: &MediaRef) -> Result<Option<i64>> {
        unreachable!()
    }
    async fn hydrate(&self, _: &mut [IndexHit], _: i64) -> Result<()> {
        unreachable!()
    }
}

/// The seconds between the first four tries of `index_loop`.
async fn pauses(src: Failing) -> Vec<u64> {
    let dir = Dir::new();
    let idx = Arc::new(SearchIndex::open(&dir.0, "failing").unwrap());
    let tries = src.tries.clone();
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(search_index::index_loop(src, idx, rx));
    while tries.lock().unwrap().len() < 4 {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    stop.send(true).unwrap();
    task.await.unwrap();
    let tries = tries.lock().unwrap();
    tries.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect()
}

/// The pause between two tries of a build doubles only while they get nowhere.
#[tokio::test(start_paused = true)]
async fn the_pause_after_a_failed_build_starts_again_after_progress() {
    assert_eq!(pauses(Failing::default()).await, [60, 60, 60]);
    let stuck = Failing {
        stuck: true,
        ..Default::default()
    };
    assert_eq!(pauses(stuck).await, [60, 120, 240]);
}

static ROOM: AtomicU64 = AtomicU64::new(GIB);

/// Following the log on a full disk: nothing is written, the status says why, and the next pass
/// that works takes the message away.
#[tokio::test]
async fn a_pass_on_a_full_disk_writes_nothing_and_says_so() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    release(s, 1).await;
    let dir = Dir::new();
    let options = Options {
        free_bytes: |_| Ok(ROOM.load(Ordering::Relaxed)),
        ..Default::default()
    };
    let idx = SearchIndex::open_with(s.feed(), dir.0.clone(), options)
        .await
        .unwrap();
    search_index::build(s.feed(), &idx).await.unwrap();
    sync(s, &idx).await;
    release(s, 2).await;
    ROOM.store(1 << 20, Ordering::Relaxed);
    let before = dir.metas();
    let e = search_index::apply_changes(s.feed(), &idx)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("only 1 MiB are free"), "{e}");
    assert_eq!(dir.metas(), before);
    assert!(has_pending(s, 1).await);
    let st = idx.status();
    assert_eq!((st.state.as_str(), st.error), ("ready", Some(e)));

    ROOM.store(GIB, Ordering::Relaxed);
    sync(s, &idx).await;
    assert_eq!(idx.num_docs(), 2);
    assert_eq!(idx.status().error, None);
}
