//! `magnetar_server::db::jobs` (`common::test_db`).

use std::sync::atomic::{AtomicI32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::common::fixtures::*;
use crate::common::*;

use magnetar_core::blocklist::{BUILTIN, Blocklist};
use magnetar_core::model::Category;
use magnetar_core::release::PARSER_VERSION;
use magnetar_server::db::jobs::{
    Attrs, Batch, Ended, Jobs, Plan, Reclassify, Walk, follow, passed, rewind, state,
};
use magnetar_server::db::torrents::forget_dicts;
use magnetar_server::dht::screen::BlocklistScreen;
use sqlx::{AssertSqlSafe, PgPool};
use tokio::sync::watch;

const FILM: &str = "Some.Film.2020.1080p.BluRay.x264-GRP";
const MKV: &[(&str, u64)] = &[("film.mkv", 1_500_000_000)];

/// Rows of `torrents` without anything else: enough for a walk over ids.
async fn bare_torrents(pool: &PgPool, from: u64, n: u64) {
    sqlx::query(
        "INSERT INTO torrents (first_seen_at, first_source, infohash)
         SELECT now(), 1, decode(lpad(to_hex(i), 40, '0'), 'hex')
         FROM generate_series($1::bigint, $2::bigint) i ORDER BY i",
    )
    .bind(from as i64)
    .bind((from + n - 1) as i64)
    .execute(pool)
    .await
    .unwrap();
}

fn jobs(pool: &PgPool) -> Jobs {
    Jobs::new(pool.clone(), watch::channel(false).1)
}

/// Notes the ids it is given, `batch` at a time.
struct Notes {
    plan: Plan,
    batch: i64,
    seen: Vec<i64>,
    /// Fail the step with this number, once.
    fail_at: Option<usize>,
    steps: usize,
}

fn notes(version: i32) -> Notes {
    let mut plan = Plan::new("demo", version);
    plan.pause = Duration::ZERO;
    Notes {
        plan,
        batch: 3,
        seen: Vec::new(),
        fail_at: None,
        steps: 0,
    }
}

impl Walk for Notes {
    fn plan(&self) -> Plan {
        self.plan.clone()
    }
    async fn step(&mut self, pool: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
        self.steps += 1;
        if self.fail_at == Some(self.steps) {
            return Err(sqlx::Error::PoolTimedOut);
        }
        let ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM torrents WHERE id > $1 ORDER BY id LIMIT $2")
                .bind(after)
                .bind(self.batch)
                .fetch_all(pool)
                .await?;
        self.seen.extend(&ids);
        Ok(ids.last().copied())
    }
}

/// READ-4, BOOT-1: the place survives a failure and a restart, and a finished walk does nothing.
#[tokio::test]
async fn a_walk_goes_once_over_what_existed_when_it_started() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    bare_torrents(pool, 1, 8).await;
    let mut w = notes(1);
    w.fail_at = Some(2);
    assert!(jobs(pool).run(&mut w).await.is_err());
    let j = state(pool, "demo").await.unwrap().unwrap();
    assert_eq!((j.cursor, j.stop_at_id, j.finished_at), (3, Some(8), None));
    // Rows added meanwhile were written by the current code.
    bare_torrents(pool, 9, 10).await;
    let mut w = notes(1);
    assert_eq!(jobs(pool).run(&mut w).await.unwrap(), Ended::Finished);
    assert_eq!((w.steps, w.seen[0]), (2, 4), "it goes on after 3");
    assert!(
        *w.seen.last().unwrap() <= 9,
        "the last batch may pass the end"
    );
    let mut w = notes(1);
    assert_eq!(jobs(pool).run(&mut w).await.unwrap(), Ended::NothingToDo);
    assert_eq!(w.steps, 0);
    assert!(
        state(pool, "demo")
            .await
            .unwrap()
            .unwrap()
            .finished_at
            .is_some()
    );
}

/// The rows carry no version: a program of another version, older or newer, makes the walk due.
#[tokio::test]
async fn a_walk_is_due_again_when_its_version_or_input_differs() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    bare_torrents(pool, 1, 4).await;
    let run = async |version: i32, input: Option<&str>| {
        let mut w = notes(version);
        w.plan.input = input.map(String::from);
        let ended = jobs(pool).run(&mut w).await.unwrap();
        assert_eq!(w.seen.len(), if ended == Ended::Finished { 4 } else { 0 });
        ended
    };
    assert_eq!(run(2, None).await, Ended::Finished);
    assert_eq!(run(1, None).await, Ended::Finished, "downgrade");
    assert_eq!(run(2, None).await, Ended::Finished, "and back");
    assert_eq!(run(2, None).await, Ended::NothingToDo);
    assert_eq!(run(2, Some("aod:1")).await, Ended::Finished);
    assert_eq!(run(2, Some("aod:1")).await, Ended::NothingToDo);
    assert_eq!(run(2, Some("aod:2")).await, Ended::Finished);
    assert_eq!(run(2, None).await, Ended::Finished);
    jobs(pool).restart("demo").await.unwrap();
    assert_eq!(run(2, None).await, Ended::Finished, "asked for");
}

/// An empty database is done at once, so that rows written later by the same code are never walked;
/// a walk over something else than torrents has its own end; a pass may be due again with time.
#[tokio::test]
async fn ends_and_repeats() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut w = notes(1);
    assert_eq!(jobs(pool).run(&mut w).await.unwrap(), Ended::Finished);
    assert_eq!(w.steps, 0);
    bare_torrents(pool, 1, 4).await;
    assert_eq!(jobs(pool).run(&mut w).await.unwrap(), Ended::NothingToDo);

    struct Blocks(Vec<i64>, Option<Duration>);
    impl Walk for Blocks {
        fn plan(&self) -> Plan {
            Plan {
                end: Some(25),
                again_after: self.1,
                pause: Duration::ZERO,
                ..Plan::new("blocks", 0)
            }
        }
        async fn step(&mut self, _: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
            self.0.push(after);
            Ok(Some(after + 10))
        }
    }
    let run = async |again| {
        let mut w = Blocks(Vec::new(), again);
        (jobs(pool).run(&mut w).await.unwrap(), w.0)
    };
    let hour = Some(Duration::from_secs(3600));
    assert_eq!(run(hour).await, (Ended::Finished, vec![0, 10, 20]));
    assert_eq!(run(hour).await, (Ended::NothingToDo, vec![]));
    sqlx::query("UPDATE jobs SET finished_at = now() - interval '61 min' WHERE name = 'blocks'")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(run(None).await, (Ended::NothingToDo, vec![]));
    assert_eq!(run(hour).await, (Ended::Finished, vec![0, 10, 20]));
}

/// Several walks load the database like one: no two steps at the same time, and none waits for the
/// end of another walk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_step_at_a_time() {
    let Some(db) = test_db().await else { return };
    struct Slow {
        name: &'static str,
        busy: Arc<AtomicI32>,
        order: Arc<Mutex<Vec<&'static str>>>,
    }
    impl Walk for Slow {
        fn plan(&self) -> Plan {
            Plan {
                end: Some(10),
                pause: Duration::from_millis(5),
                ..Plan::new(self.name, 1)
            }
        }
        async fn step(&mut self, pool: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
            assert_eq!(self.busy.fetch_add(1, SeqCst), 0, "two steps at once");
            self.order.lock().unwrap().push(self.name);
            // The first one waits for the others to start.
            while sqlx::query_scalar::<_, i64>("SELECT count(*) FROM jobs")
                .fetch_one(pool)
                .await?
                < 3
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.busy.fetch_sub(1, SeqCst);
            Ok(Some(after + 1))
        }
    }
    let jobs = jobs(db.pool());
    let (busy, order) = (Arc::default(), Arc::default());
    let mut tasks = Vec::new();
    for name in ["a", "b", "c"] {
        let (jobs, busy, order) = (jobs.clone(), Arc::clone(&busy), Arc::clone(&order));
        tasks.push(tokio::spawn(async move {
            let mut w = Slow { name, busy, order };
            jobs.run(&mut w).await.unwrap()
        }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap(), Ended::Finished);
    }
    let order = order.lock().unwrap();
    let last = |n| order.iter().rposition(|x| *x == n).unwrap();
    let first = |n| order.iter().position(|x| *x == n).unwrap();
    assert_eq!(order.len(), 30);
    for (x, y) in [("a", "b"), ("b", "c"), ("a", "c")] {
        assert!(first(x) < last(y) && first(y) < last(x), "{order:?}");
    }
}

#[tokio::test]
async fn a_walk_stops_between_two_steps() {
    let Some(db) = test_db().await else { return };
    struct Stops(watch::Sender<bool>);
    impl Walk for Stops {
        fn plan(&self) -> Plan {
            Plan {
                end: Some(100),
                pause: Duration::from_secs(3600),
                ..Plan::new("demo", 1)
            }
        }
        async fn step(&mut self, _: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
            self.0.send(true).unwrap();
            Ok(Some(after + 1))
        }
    }
    let (tx, rx) = watch::channel(false);
    let jobs = Jobs::new(db.pool().clone(), rx);
    let mut w = Stops(tx);
    for _ in 0..2 {
        assert_eq!(jobs.run(&mut w).await.unwrap(), Ended::Stopped);
        let j = state(db.pool(), "demo").await.unwrap().unwrap();
        assert_eq!((j.cursor, j.finished_at), (1, None));
    }
}

/// `attrs` on the command line beside `serve`: both work, no id is left out, the place never goes
/// back. A program of another version that takes the row over stops this one.
#[tokio::test]
async fn two_processes_with_the_same_walk() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    bare_torrents(pool, 1, 60).await;
    let (mut a, mut b) = (notes(1), notes(1));
    b.batch = 5;
    let (ja, jb) = (jobs(pool), jobs(pool));
    let (ra, rb) = tokio::join!(ja.run(&mut a), jb.run(&mut b));
    assert!(ra.is_ok() && rb.is_ok());
    let mut all = [a.seen, b.seen].concat();
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), 60);
    let j = state(pool, "demo").await.unwrap().unwrap();
    assert!(j.finished_at.is_some() && j.cursor >= 60);

    struct TakenOver(usize);
    impl Walk for TakenOver {
        fn plan(&self) -> Plan {
            Plan {
                pause: Duration::ZERO,
                ..Plan::new("demo", 2)
            }
        }
        async fn step(&mut self, pool: &PgPool, after: i64) -> sqlx::Result<Option<i64>> {
            self.0 += 1;
            sqlx::query("UPDATE jobs SET version = 3, cursor = 0, started_at = now()")
                .execute(pool)
                .await?;
            Ok(Some(after + 1))
        }
    }
    let mut w = TakenOver(0);
    assert_eq!(jobs(pool).run(&mut w).await.unwrap(), Ended::Stopped);
    assert_eq!(w.0, 1);
}

// ---------------------------------------------------------------------------------------------
// Followers
// ---------------------------------------------------------------------------------------------

/// Rule 20. Torrent 1 gets its id first and commits last. A follower that took torrent 2 at once
/// would never see torrent 1.
#[tokio::test]
async fn a_follower_waits_for_ids_that_commit_late() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut conn = pool.acquire().await.unwrap();
    let mut slow = pool.begin().await.unwrap();
    let one = listing_in(&mut slow, torrent(1, 1, NOW, 1, "A")).await;
    let two = listing(pool, torrent(2, 2, NOW, 2, "B")).await;
    assert!(one.torrent_id < two.torrent_id);
    let b = follow(&mut conn, "f", 10).await.unwrap();
    assert_eq!(
        b,
        Batch {
            from: 0,
            ids: vec![]
        },
        "2 is too young"
    );
    assert!(passed(&mut conn, "f", &b).await.unwrap());
    slow.commit().await.unwrap();
    // 2 minutes later. Torrent 2 looks old first: it must still not be passed before 1.
    sqlx::query("UPDATE torrents SET added_at = now() - interval '121 s' WHERE id = $1")
        .bind(two.torrent_id)
        .execute(pool)
        .await
        .unwrap();
    assert!(follow(&mut conn, "f", 10).await.unwrap().ids.is_empty());
    age(pool).await;
    let b = follow(&mut conn, "f", 10).await.unwrap();
    assert_eq!(b.ids, [one.torrent_id, two.torrent_id]);
}

#[tokio::test]
async fn a_follower_passes_each_torrent_once() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    bare_torrents(pool, 1, 5).await;
    age(pool).await;
    let mut conn = pool.acquire().await.unwrap();
    let a = follow(&mut conn, "f", 3).await.unwrap();
    // Work that rolls back is read again.
    let mut tx = pool.begin().await.unwrap();
    assert!(passed(&mut tx, "f", &a).await.unwrap());
    tx.rollback().await.unwrap();
    let b = follow(&mut conn, "f", 2).await.unwrap();
    assert_eq!((a.ids.len(), &b.ids[..]), (3, &a.ids[..2]));
    // Two processes: the slower one does not move the place back.
    assert!(passed(&mut conn, "f", &a).await.unwrap());
    assert!(!passed(&mut conn, "f", &b).await.unwrap());
    let c = follow(&mut conn, "f", 10).await.unwrap();
    assert_eq!((c.from, c.ids.len()), (a.ids[2], 2));
    let j = state(pool, "f").await.unwrap().unwrap();
    assert_eq!((j.stop_at_id, j.finished_at), (None, None), "never ends");
    // A new version of the matcher sees them all again, once.
    assert!(rewind(&mut conn, "f", 4).await.unwrap());
    assert!(!passed(&mut conn, "f", &c).await.unwrap(), "read before");
    assert!(!rewind(&mut conn, "f", 4).await.unwrap());
    assert_eq!(follow(&mut conn, "f", 10).await.unwrap().ids.len(), 5);
    assert!(rewind(&mut conn, "f", 3).await.unwrap(), "downgrade");
}

// ---------------------------------------------------------------------------------------------
// attrs and reclassify
// ---------------------------------------------------------------------------------------------

/// Physical state of the rows: a lock or a write of any kind changes it.
async fn rows(pool: &PgPool) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT id, concat_ws(' ', ctid, xmin, xmax) FROM torrents ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn take_changes(pool: &PgPool) -> Vec<i64> {
    let mut ids: Vec<i64> = sqlx::query_scalar("DELETE FROM search_changes RETURNING torrent_id")
        .fetch_all(pool)
        .await
        .unwrap();
    ids.sort_unstable();
    ids
}

async fn run_attrs(pool: &PgPool, version: i32) -> Attrs {
    let mut w = Attrs {
        version,
        batch: 2,
        ..Default::default()
    };
    assert_eq!(jobs(pool).run(&mut w).await.unwrap(), Ended::Finished);
    w
}

async fn resolution(pool: &PgPool, id: i64) -> Option<String> {
    sqlx::query_scalar("SELECT attrs->>'resolution' FROM torrents WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A new parser version that parses everything alike writes nothing, whatever the names are and
/// whichever source came first; then only the rows that differ.
#[tokio::test]
async fn attrs_writes_only_what_differs() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let video = |e, h, t: &str| torrent(e, e, NOW - e as i64, h, t).cat(Category::Video);
    // DHT first, then two listings; the other way round; one source only; odd names.
    let both = dht_torrent(pool, 1, FILM, MKV).await;
    listing(pool, video(1, 1, "Nostr.Name.720p")).await;
    listing(pool, video(2, 1, "Older.Name.480p")).await;
    let nostr = listing(pool, video(3, 2, "Nostr.Name.720p"))
        .await
        .torrent_id;
    listing(pool, video(4, 2, "Older.Name.480p")).await;
    dht_torrent(pool, 2, FILM, MKV).await;
    let subs = [("Film\n1080p.mkv", 9), ("Film\n1080p.fr\n.srt", 1), ("", 1)];
    dht_torrent(pool, 3, "name\0 less", &subs).await;
    listing(pool, video(5, 4, "name\0 less").files(&subs)).await;
    dht_torrent(pool, 5, "No files 2160p", &[]).await;
    listing(pool, torrent(6, 6, NOW, 6, "Plain")).await;
    take_changes(pool).await;
    let before = rows(pool).await;
    let w = run_attrs(pool, 100).await;
    assert_eq!((w.scanned, w.written), (6, 0));
    assert_eq!(rows(pool).await, before, "not even a lock");
    assert!(take_changes(pool).await.is_empty());

    // What an older parser left.
    sqlx::query("UPDATE torrents SET attrs = '{\"resolution\": \"sd\"}' WHERE id IN ($1, $2)")
        .bind(both)
        .bind(nostr)
        .execute(pool)
        .await
        .unwrap();
    take_changes(pool).await;
    let w = run_attrs(pool, 101).await;
    assert_eq!((w.scanned, w.written), (6, 2));
    assert_eq!(take_changes(pool).await, [both, nostr]);
    assert_eq!(resolution(pool, both).await.as_deref(), Some("1080p"));
    assert_eq!(resolution(pool, nostr).await.as_deref(), Some("720p"));
    // `attrs --force` on a finished walk; then the job of `serve`.
    jobs(pool).restart("attrs").await.unwrap();
    assert_eq!(run_attrs(pool, 101).await.written, 0);
    jobs(pool).finish(Attrs::default()).await;
    let j = state(pool, "attrs").await.unwrap().unwrap();
    assert!(j.version == i32::from(PARSER_VERSION) && j.finished_at.is_some());
}

/// Lock, then look: the walk read the name of a dict that is removed before it can write.
#[tokio::test]
async fn attrs_does_not_bring_back_a_removed_name() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let id = dht_torrent(&pool, 1, FILM, MKV).await;
    let t = torrent(1, 1, NOW, 1, "Nostr.Name.720p").cat(Category::Video);
    listing(&pool, t).await;
    sqlx::query("UPDATE torrents SET attrs = '{}'")
        .execute(&pool)
        .await
        .unwrap();
    let mut forget = pool.begin().await.unwrap();
    forget_dicts(&mut forget, &[id]).await.unwrap();
    let walk = {
        let pool = pool.clone();
        tokio::spawn(async move { run_attrs(&pool, 100).await })
    };
    db.until_someone_blocked().await;
    forget.commit().await.unwrap();
    walk.await.unwrap();
    assert_eq!(resolution(&pool, id).await.as_deref(), Some("720p"));
}

/// The walk read a torrent of Nostr whose listings are gone, so its name was the dict's. A listing
/// comes before it can write: that one names the torrent, even when it changes no attribute.
#[tokio::test]
async fn attrs_sees_a_listing_that_came_meanwhile() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let named = |n: u64, at: i64| torrent(n, n, at, 1, "Nostr.Name.720p").cat(Category::Video);
    let id = listing(&pool, named(1, NOW)).await.torrent_id;
    dht_torrent(&pool, 1, FILM, MKV).await;
    // Not followed by `refresh_attrs`: the attributes are still those of the listing.
    sqlx::query("DELETE FROM events")
        .execute(&pool)
        .await
        .unwrap();
    let mut add = pool.begin().await.unwrap();
    listing_in(&mut add, named(2, magnetar_core::now())).await;
    let walk = {
        let pool = pool.clone();
        tokio::spawn(async move { run_attrs(&pool, 100).await })
    };
    db.until_someone_blocked().await;
    add.commit().await.unwrap();
    assert_eq!(walk.await.unwrap().written, 0);
    assert_eq!(resolution(&pool, id).await.as_deref(), Some("720p"));
}

fn screen() -> Arc<BlocklistScreen> {
    let list = Blocklist::builtin().unwrap();
    Arc::new(BlocklistScreen(Arc::new(
        list.with_extra(TEST_BLOCKLIST_EXTRA).unwrap(),
    )))
}

async fn run_reclassify(pool: &PgPool, version: i32) -> (u64, u64, u64) {
    let mut w = Reclassify::new(screen());
    w.version = version;
    w.batch = 2;
    assert_eq!(jobs(pool).run(&mut w).await.unwrap(), Ended::Finished);
    (w.total.rows, w.total.changed, w.total.blocked)
}

/// SI-7: a new classifier version writes, and tells the search index, only what changes. A changed
/// category sends the torrent back to both matchers.
#[tokio::test]
async fn reclassify_writes_only_what_differs() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let film = dht_torrent(pool, 1, FILM, MKV).await;
    let same = dht_torrent(pool, 2, FILM, MKV).await;
    let adult = dht_torrent(pool, 3, "Studio.XXX.Scene.2024.1080p", &[("a.mp4", 900)]).await;
    let nostr = torrent(1, 1, NOW, 4, "Nostr.Name.720p").cat(Category::Video);
    let listed = listing(pool, nostr).await.torrent_id;
    dht_torrent(pool, 4, FILM, MKV).await;
    listing(pool, torrent(2, 2, NOW, 5, "Nostr only")).await;
    sqlx::query("DELETE FROM enrich_retry")
        .execute(pool)
        .await
        .unwrap();
    take_changes(pool).await;
    let before = rows(pool).await;
    assert_eq!(run_reclassify(pool, 100).await, (4, 0, 0));
    assert_eq!(rows(pool).await, before, "not even a lock");
    assert!(take_changes(pool).await.is_empty());

    // An older classifier called these "other", and their attributes were parsed as such.
    sqlx::query("UPDATE torrents SET category = 'other', attrs = '{}' WHERE id = ANY($1)")
        .bind(vec![film, adult, listed])
        .execute(pool)
        .await
        .unwrap();
    take_changes(pool).await;
    assert_eq!(run_reclassify(pool, 101).await, (4, 3, 0));
    assert_eq!(take_changes(pool).await, [film, adult, listed]);
    let now: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, category FROM torrents WHERE category IS NOT NULL ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    let c = |id, c: &str| (id, c.to_string());
    assert_eq!(
        now,
        [
            c(film, "video"),
            c(same, "video"),
            c(adult, "porn"),
            c(listed, "video")
        ]
    );
    assert_eq!(resolution(pool, film).await.as_deref(), Some("1080p"));
    assert_eq!(
        resolution(pool, listed).await,
        None,
        "named by its listing: the walk attrs does it"
    );
    let due: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT torrent_id, count(*) FROM enrich_retry GROUP BY torrent_id ORDER BY torrent_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(due, [(film, 2), (adult, 2), (listed, 2)]);
}

/// D229: a new version of the blocklist starts the walk again, though the classifier is the same.
#[tokio::test]
async fn a_new_blocklist_version_screens_the_stored_dicts_again() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    dht_torrent(pool, 1, "Some.Zorblax.Film.1080p", MKV).await;
    dht_torrent(pool, 2, FILM, MKV).await;
    let walk = |version, extra| {
        let list = Blocklist::parse_hashed(BUILTIN, version).unwrap();
        let list = list.with_extra(extra).unwrap();
        Reclassify::new(Arc::new(BlocklistScreen(Arc::new(list))))
    };
    let mut old = walk(1, "");
    assert_eq!(jobs(pool).run(&mut old).await.unwrap(), Ended::Finished);
    assert_eq!((old.total.rows, old.total.blocked), (2, 0));
    let again = jobs(pool).run(&mut walk(1, "")).await.unwrap();
    assert_eq!(again, Ended::NothingToDo);

    let mut new = walk(2, "zorblax");
    assert_eq!(jobs(pool).run(&mut new).await.unwrap(), Ended::Finished);
    assert_eq!((new.total.rows, new.total.blocked), (2, 1));
    let again = jobs(pool).run(&mut walk(2, "zorblax")).await.unwrap();
    assert_eq!(again, Ended::NothingToDo);
}

/// D69: what the screen refuses with the new adult result leaves only its hash.
#[tokio::test]
async fn reclassify_screens_again() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let clip = &[("a.mp4", 900)][..];
    dht_torrent(pool, 1, "Studio.XXX.Wibblewob.Scene", clip).await;
    let listed = dht_torrent(pool, 2, "Studio.XXX.Wibblewob.Other", clip).await;
    let film = dht_torrent(pool, 3, "Wibblewob.Film.1080p", MKV).await;
    let harmless = torrent(1, 1, NOW, 2, "Nostr.Name.720p").cat(Category::Video);
    listing(pool, harmless).await;
    sqlx::query(
        "INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ($1, 1, 'worker')",
    )
    .bind(hash(2))
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(run_reclassify(pool, 100).await, (3, 0, 2));
    let left: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT id, category FROM torrents ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(left, [(listed, None), (film, Some("video".into()))]);
    assert_eq!(resolution(pool, listed).await.as_deref(), Some("720p"));
    let blocked: Vec<String> =
        sqlx::query_scalar("SELECT origin FROM blocked_infohashes ORDER BY infohash")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(blocked, ["sweep", "sweep"]);
    for table in ["torrents", "torrent_files", "listings"] {
        let named: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} x WHERE x::text ILIKE '%studio%'"
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(named, 0, "{table}");
    }
}
