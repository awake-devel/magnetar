//! `magnetar_server::db::enrich` (`common::test_db`).

use std::time::{Duration, Instant};

use crate::common::fixtures::*;
use crate::common::*;
use crate::db_enrich_imdb::Files;
use crate::schema_rules::violations;

use magnetar_core::model::{Category, MediaInfo, MediaKind};
use magnetar_server::db::enrich::{
    ATTEMPTS, EnrichReport, FOLLOWER, REFRESH_RETRY, Schedule, coverage, drain, enrich_batch,
    match_one, media_by_id, media_for_torrent, progress, run_once, turn,
};
use magnetar_server::db::jobs::state;
use magnetar_server::db::torrents::{forget_dicts, requeue};
use magnetar_server::db::types::Ts;
use magnetar_server::enrich::EnrichConfig;
use magnetar_server::media_lock;
use sqlx::{AssertSqlSafe, Executor, PgPool};

const HOUR: Duration = Duration::from_secs(3600);

/// IMDb off: strong ids only.
fn off() -> EnrichConfig {
    EnrichConfig {
        imdb: None,
        refresh: 168 * HOUR,
        fuzzy: true,
    }
}

fn on(f: &Files) -> EnrichConfig {
    EnrichConfig {
        imdb: Some(f.cfg.clone()),
        ..off()
    }
}

fn itag(mut t: T, k: &str, v: &str) -> T {
    t.p.external_ids.push((k.into(), v.into()));
    t
}

/// A listed `video` torrent, old enough for the follower.
async fn video(pool: &PgPool, n: u64, title: &str, desc: &str) -> i64 {
    listed(
        pool,
        torrent(n, 100, NOW, n, title)
            .cat(Category::Video)
            .desc(desc),
    )
    .await
}

async fn listed(pool: &PgPool, t: T) -> i64 {
    let id = listing(pool, t).await.torrent_id;
    age(pool).await;
    id
}

async fn film(pool: &PgPool, n: u64, name: &str) -> i64 {
    let id = dht_torrent(pool, n, name, &[(&format!("{name}.mkv"), 1 << 30)]).await;
    age(pool).await;
    id
}

async fn all(pool: &PgPool, cfg: &EnrichConfig) -> EnrichReport {
    drain(pool, cfg).await.unwrap().expect("a dataset")
}

async fn media(pool: &PgPool, id: i64) -> MediaInfo {
    media_for_torrent(pool, id)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("torrent {id} has no title"))
}

async fn unlinked(pool: &PgPool, id: i64) -> bool {
    sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM torrent_media WHERE torrent_id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// The IMDb matcher's queue row of a torrent: attempts, and days until it is due.
async fn retry(pool: &PgPool, id: i64) -> Option<(i16, i32)> {
    sqlx::query_as(
        "SELECT attempts, round(extract(epoch FROM due_at - now()) / 86400)::int
         FROM enrich_retry WHERE matcher = 1 AND torrent_id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn all_due(pool: &PgPool) {
    pool.execute("UPDATE enrich_retry SET due_at = now() - interval '1 second'")
        .await
        .unwrap();
}

async fn cursor(pool: &PgPool) -> i64 {
    state(pool, FOLLOWER).await.unwrap().map_or(0, |j| j.cursor)
}

const NO_TABLES: &str = "TRUNCATE imdb_titles, imdb_names, imdb_episodes";

// ---------------------------------------------------------------------------------------------
// Datasets
// ---------------------------------------------------------------------------------------------

/// Plan 4g: on an empty database the first title is matched right after the import, in the same turn,
/// and nothing passes the follower before it (ENR-1).
#[tokio::test]
async fn a_new_database_imports_first_and_matches_after() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    let fargo = film(pool, 1, "Fargo.S05E01.1080p.WEB.h264-ETHEL").await;
    let tagged = listed(
        pool,
        itag(torrent(2, 100, NOW, 2, "A film"), "imdb", "tt0133093").cat(Category::Video),
    )
    .await;

    assert_eq!(enrich_batch(pool, &cfg, 10).await.unwrap(), None);
    assert_eq!(drain(pool, &cfg).await.unwrap(), None);
    assert_eq!((cursor(pool).await, retry(pool, fargo).await), (0, None));
    let p = progress(pool).await.unwrap();
    assert_eq!((p.dataset_at, p.behind), (None, tagged));

    let mut when = Schedule::new(cfg.refresh);
    let r = turn(pool, &db.scoped_url(), &cfg, &mut when).await.unwrap();
    assert_eq!((r.checked, r.strong, r.title), (2, 1, 1));
    assert_eq!(violations(pool).await, []);
    let m = media(pool, fargo).await;
    assert_eq!((m.imdb.as_deref(), m.season), (Some("tt2802850"), Some(5)));
    assert_eq!(media(pool, tagged).await.title, "The Matrix");
    let p = progress(pool).await.unwrap();
    assert!(p.dataset_at.is_some());
    assert_eq!((p.behind, p.retries), (0, 0));
}

/// A dataset that cannot be had is not asked for again at once, and nothing is lost meanwhile.
#[tokio::test]
async fn a_failed_import_waits_and_strands_nothing() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let url = db.scoped_url();
    let mut f = Files::new();
    let good = f.cfg.dir.clone();
    f.cfg.dir = good.join("empty");
    let fargo = film(pool, 1, "Fargo.1996.1080p.BluRay").await;
    let mut when = Schedule::new(168 * HOUR);
    assert!(turn(pool, &url, &on(&f), &mut when).await.is_none());

    // The files are there now, but it is too early.
    f.cfg.dir = good;
    for _ in 0..2 {
        assert!(turn(pool, &url, &on(&f), &mut when).await.is_none());
        assert_eq!(count(pool, "SELECT count(*) FROM imdb_datasets").await, 0);
    }
    assert_eq!(cursor(pool).await, 0);
    let now = Instant::now();
    assert!(!when.due(None, now, 0));
    assert!(when.due(None, now + REFRESH_RETRY, 0));

    when.done(true, now);
    assert!(turn(pool, &url, &on(&f), &mut when).await.is_some());
    assert_eq!(media(pool, fargo).await.year, Some(1996));
}

/// ENR-1, OPS-6: the next refresh counts from the import and not from the start of the server; tables
/// that are empty do not wait for it.
#[test]
fn the_dataset_says_when_it_is_due() {
    let t0 = Instant::now();
    let unix = 1_800_000_000;
    let week = 168 * HOUR;
    let imported = Some(Ts(unix));
    let mut s = Schedule::new(week);
    assert!(s.due(None, t0, unix), "never imported");
    assert!(!s.due(imported, t0, unix), "just imported, just started");
    let days = |n: i64| unix + n * 86_400;
    assert!(!s.due(imported, t0, days(7) - 1));
    assert!(s.due(imported, t0, days(7)));

    // The files had not changed: `imported_at` stays old, and that is no reason to ask every minute.
    s.done(true, t0);
    assert!(!s.due(imported, t0 + HOUR, days(8)));
    assert!(s.due(None, t0 + HOUR, days(8)), "the tables went empty");
    assert!(s.due(imported, t0 + week, days(14)));

    s.done(false, t0);
    assert!(!s.due(None, t0 + REFRESH_RETRY / 2, days(8)));
    assert!(s.due(None, t0 + REFRESH_RETRY, days(8)));
}

/// OPS-6: tables that go empty while the server runs are imported again in the next turn. Until then
/// links stay, nothing is looked at and no attempt is used up.
#[tokio::test]
async fn links_outlive_the_dataset() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let url = db.scoped_url();
    let f = Files::new();
    let cfg = on(&f);
    let mut when = Schedule::new(cfg.refresh);
    let fargo = film(pool, 1, "Fargo.1996.1080p.BluRay").await;
    turn(pool, &url, &cfg, &mut when).await.unwrap();
    let was = media(pool, fargo).await;

    pool.execute(NO_TABLES).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    requeue(&mut conn, &[fargo]).await.unwrap();
    let dune = film(pool, 2, "Dune.2021.1080p.WEB").await;
    assert_eq!(drain(pool, &cfg).await.unwrap(), None);
    assert_eq!(media(pool, fargo).await, was);
    assert_eq!(retry(pool, fargo).await, Some((0, 0)));
    assert_eq!(cursor(pool).await, fargo);

    let r = turn(pool, &url, &cfg, &mut when).await.unwrap();
    assert_eq!((r.checked, r.title), (2, 2));
    assert_eq!(media(pool, fargo).await, was);
    assert_eq!(media(pool, dune).await.imdb.as_deref(), Some("tt1160419"));
}

/// The same when the tables go empty between the look and the write of one batch.
#[tokio::test]
async fn a_dataset_lost_during_a_batch_writes_nothing() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    let fargo = film(pool, 1, "Fargo.1996.1080p.BluRay").await;
    all(pool, &cfg).await;
    // Its new name finds nothing: this would remove the link.
    pool.execute("UPDATE torrents SET title = 'Nothing.Like.This.1996'")
        .await
        .unwrap();
    pool.execute("UPDATE torrent_files SET paths = 'x.bin'")
        .await
        .unwrap();
    requeue(&mut pool.acquire().await.unwrap(), &[fargo])
        .await
        .unwrap();
    let mut lock = pool.begin().await.unwrap();
    media_lock::lock(&mut lock).await.unwrap();
    let (r, ()) = tokio::join!(enrich_batch(pool, &cfg, 10), async {
        db.until_someone_blocked().await;
        lock.execute(NO_TABLES).await.unwrap();
        lock.commit().await.unwrap();
    });
    assert_eq!(r.unwrap(), None);
    assert!(!unlinked(pool, fargo).await);
    assert_eq!(retry(pool, fargo).await, Some((0, 0)));

    f.import(&db).await.unwrap();
    assert_eq!(all(pool, &cfg).await.unmatched, 1);
    assert!(unlinked(pool, fargo).await, "the name it came from is gone");
}

/// Strong ids need no dataset. Titles that passed while IMDb was off are looked up once it is on.
#[tokio::test]
async fn imdb_off_links_ids_and_forgets_no_title() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let show = video(
        pool,
        1,
        "Show.S02E03.1080p",
        "https://www.themoviedb.org/tv/1399/season/2/episode/3",
    )
    .await;
    let thing = listed(
        pool,
        itag(torrent(2, 100, NOW, 2, "Thing.2020"), "imdb", "tt7654321").cat(Category::Other),
    )
    .await;
    let fargo = film(pool, 3, "Fargo.1996.1080p.BluRay").await;
    let r = all(pool, &off()).await;
    assert_eq!((r.checked, r.strong, r.unmatched), (3, 2, 1));
    let m = media(pool, show).await;
    assert_eq!(
        (m.kind, m.tmdb, m.season, m.episode, m.title.as_str()),
        (
            MediaKind::Series,
            Some((MediaKind::Series, 1399)),
            Some(2),
            Some(3),
            "Show"
        )
    );
    let m = media(pool, thing).await;
    assert_eq!(
        (m.imdb.as_deref(), m.title.as_str(), m.year),
        (Some("tt7654321"), "Thing", Some(2020))
    );
    assert_eq!(retry(pool, fargo).await, None);
    assert_eq!(all(pool, &off()).await.checked, 0);

    let f = Files::new();
    f.import(&db).await.unwrap();
    assert_eq!(all(pool, &on(&f)).await.checked, 3);
    assert_eq!(media(pool, fargo).await.imdb.as_deref(), Some("tt0116282"));
    // Off again: the title link stays.
    assert_eq!(all(pool, &off()).await.checked, 3);
    assert_eq!(media(pool, fargo).await.imdb.as_deref(), Some("tt0116282"));
}

// ---------------------------------------------------------------------------------------------
// The queue
// ---------------------------------------------------------------------------------------------

/// OPS-7: a title that is not found comes back after 7, 14, 28, 56 and 112 days, six looks in all, and
/// a new dataset does not bring it back earlier.
#[tokio::test]
async fn a_title_not_found_is_tried_six_times() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    let id = film(pool, 1, "Unknown.Film.2026.1080p").await;
    let book = listed(
        pool,
        torrent(2, 100, NOW, 2, "Some.Book.epub").cat(Category::Book),
    )
    .await;
    for (n, days) in (1..).zip([7, 14, 28, 56, 112]) {
        assert_eq!(all(pool, &cfg).await.unmatched, if n == 1 { 2 } else { 1 });
        assert_eq!(retry(pool, id).await, Some((n, days)));
        f.import(&db).await.unwrap();
        assert_eq!(all(pool, &cfg).await.checked, 0, "an import is no reason");
        all_due(pool).await;
    }
    assert_eq!(retry(pool, book).await, None, "no title to look for");
    assert_eq!(all(pool, &cfg).await.unmatched, 1);
    assert_eq!(retry(pool, id).await, None);
    assert_eq!(ATTEMPTS, 6);

    // A change starts again from the first try, and a title found ends it.
    requeue(&mut pool.acquire().await.unwrap(), &[id])
        .await
        .unwrap();
    all(pool, &cfg).await;
    assert_eq!(retry(pool, id).await, Some((1, 7)));
    f.add_titles("tt5000001\tmovie\tUnknown Film\tUnknown Film\t0\t2026\t\\N\t100\tDrama\n");
    f.import(&db).await.unwrap();
    all_due(pool).await;
    assert_eq!(all(pool, &cfg).await.title, 1);
    assert_eq!(retry(pool, id).await, None);
    assert_eq!(media(pool, id).await.imdb.as_deref(), Some("tt5000001"));
}

/// Plan 4g: a torrent queued again while a batch looks at it stays queued, whether it was new or came
/// from the queue.
#[tokio::test]
async fn a_change_during_a_batch_is_not_lost() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    let fargo = film(pool, 1, "Fargo.1996.1080p.BluRay").await;
    let nothing = film(pool, 2, "Unknown.Film.2026.1080p").await;
    let quiet = film(pool, 3, "Another.Unknown.2026.1080p").await;
    for round in ["new", "from the queue"] {
        let mut lock = pool.begin().await.unwrap();
        media_lock::lock(&mut lock).await.unwrap();
        let (r, ()) = tokio::join!(enrich_batch(pool, &cfg, 10), async {
            db.until_someone_blocked().await;
            requeue(&mut pool.acquire().await.unwrap(), &[fargo, nothing])
                .await
                .unwrap();
            lock.commit().await.unwrap();
        });
        assert_eq!(r.unwrap().unwrap().checked, 3, "{round}");
        for id in [fargo, nothing] {
            assert_eq!(retry(pool, id).await, Some((0, 0)), "{round}");
        }
        assert_eq!(retry(pool, quiet).await.unwrap().0, 1, "{round}");
        pool.execute(
            "UPDATE enrich_retry SET due_at = now() - interval '1 second', attempts = 0
             WHERE matcher = 1",
        )
        .await
        .unwrap();
    }
    assert_eq!(all(pool, &cfg).await.checked, 3);
    assert_eq!(retry(pool, fargo).await, None);
    assert_eq!(retry(pool, nothing).await, Some((1, 7)));
}

/// New torrents do not wait behind the retries, nor the other way round.
#[tokio::test]
async fn new_torrents_and_retries_share_a_batch() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    for n in 1..=12 {
        dht_torrent(pool, n, &format!("Unknown {n} 2026"), &[("a.mkv", 1)]).await;
    }
    age(pool).await;
    assert_eq!(all(pool, &cfg).await.checked, 12);
    all_due(pool).await;
    for n in 13..=24 {
        dht_torrent(pool, n, &format!("Unknown {n} 2026"), &[("a.mkv", 1)]).await;
    }
    age(pool).await;
    let due = "SELECT count(*) FROM enrich_retry WHERE matcher = 1 AND due_at <= now()";
    let place = cursor(pool).await;
    for (batch, new, again) in [(1, 6, 10), (2, 12, 8), (3, 12, 0)] {
        enrich_batch(pool, &cfg, 8).await.unwrap().unwrap();
        assert_eq!(
            (cursor(pool).await - place, count(pool, due).await),
            (new, again),
            "after batch {batch}"
        );
    }
    assert_eq!(all(pool, &cfg).await.checked, 0);
}

/// D110: one torrent that the database refuses costs neither the others nor the queue.
#[tokio::test]
async fn one_bad_torrent_does_not_stop_the_others() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    pool.execute("ALTER TABLE media ADD CONSTRAINT media_poison CHECK (title <> 'Fargo')")
        .await
        .unwrap();
    let matrix = film(pool, 1, "The.Matrix.1999.1080p").await;
    let bad = film(pool, 2, "Fargo.1996.1080p.BluRay").await;
    let dune = film(pool, 3, "Dune.2021.1080p.WEB").await;
    let r = all(pool, &cfg).await;
    assert_eq!((r.checked, r.title, r.put_off), (3, 2, 1));
    assert_eq!(media(pool, matrix).await.title, "The Matrix");
    assert_eq!(media(pool, dune).await.title, "Dune: Part One");
    assert!(unlinked(pool, bad).await);
    assert_eq!(cursor(pool).await, dune);
    assert_eq!(retry(pool, bad).await, Some((1, 7)));

    pool.execute("ALTER TABLE media DROP CONSTRAINT media_poison")
        .await
        .unwrap();
    all_due(pool).await;
    assert_eq!(all(pool, &cfg).await.title, 1);
    assert_eq!(media(pool, bad).await.title, "Fargo");
}

/// A torrent deleted between the look and the write is left out.
#[tokio::test]
async fn a_torrent_deleted_during_a_batch_is_left_out() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    let fargo = film(pool, 1, "Fargo.1996.1080p.BluRay").await;
    let gone = film(pool, 2, "The.Matrix.1999.1080p").await;
    let unknown = film(pool, 3, "Unknown.Film.2026").await;
    let mut lock = pool.begin().await.unwrap();
    media_lock::lock(&mut lock).await.unwrap();
    let (r, ()) = tokio::join!(enrich_batch(pool, &cfg, 10), async {
        db.until_someone_blocked().await;
        let mut tx = pool.begin().await.unwrap();
        forget_dicts(&mut tx, &[gone, unknown]).await.unwrap();
        tx.commit().await.unwrap();
        lock.commit().await.unwrap();
    });
    let r = r.unwrap().unwrap();
    assert_eq!((r.title, r.unmatched, r.put_off), (1, 0, 0));
    assert_eq!(media(pool, fargo).await.title, "Fargo");
    assert_eq!(count(pool, "SELECT count(*) FROM enrich_retry").await, 0);
}

/// Two processes at once: they take turns at the media lock, and the result is that of one.
#[tokio::test]
async fn two_matchers_take_turns() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    for n in 1..=20 {
        let name = ["Fargo.1996", "The.Matrix.1999", "Dune.2021"][n as usize % 3];
        listing(
            pool,
            itag(
                torrent(n, 100, NOW, n, &format!("{name}.{n}p")),
                "tmdb",
                &format!("movie:{}", n % 5 + 1),
            )
            .cat(Category::Video)
            .desc("https://www.imdb.com/title/tt0087182/"),
        )
        .await;
    }
    age(pool).await;
    let mut lock = pool.begin().await.unwrap();
    media_lock::lock(&mut lock).await.unwrap();
    let (a, b, ()) = tokio::join!(drain(pool, &cfg), drain(pool, &cfg), async {
        let both = "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
                      AND application_name = (SELECT application_name FROM pg_stat_activity
                                              WHERE pid = pg_backend_pid())";
        let t = Instant::now();
        while count(pool, both).await < 2 {
            assert!(t.elapsed().as_secs() < 20, "they never met");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        lock.commit().await.unwrap();
    });
    a.unwrap().unwrap();
    b.unwrap().unwrap();
    assert_eq!(count(pool, "SELECT count(*) FROM torrent_media").await, 20);
    assert_eq!(count(pool, "SELECT count(*) FROM media").await, 1);
    assert_eq!(all(pool, &cfg).await.checked, 0);
}

/// Everything again finds the same and writes no link: a write would index the torrent again.
#[tokio::test]
async fn an_equal_link_is_not_written() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    film(pool, 1, "Fargo.1996.1080p.BluRay").await;
    video(pool, 2, "x", "https://www.imdb.com/title/tt0133093/").await;
    all(pool, &cfg).await;
    let sum = "SELECT count(*) + (SELECT sum(xmin::text::bigint)::bigint FROM torrent_media)
                      + (SELECT sum(xmin::text::bigint)::bigint FROM media) FROM search_changes";
    let before = count(pool, sum).await;
    // As a new matcher version does.
    pool.execute("UPDATE jobs SET version = version - 2")
        .await
        .unwrap();
    let r = all(pool, &cfg).await;
    assert_eq!((r.checked, r.strong, r.title), (2, 1, 1));
    assert_eq!(count(pool, sum).await, before);
}

/// `enrich --rematch`, and the report of the command.
#[tokio::test]
async fn the_command_imports_and_matches_again() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let url = db.scoped_url();
    let f = Files::new();
    let cfg = on(&f);
    film(pool, 1, "Fargo.1996.1080p.BluRay").await;
    film(pool, 2, "Unknown.Film.2026").await;
    let r = run_once(pool, &url, &cfg, false, false).await.unwrap();
    assert_eq!((r.import.unwrap().titles, r.enrich.checked), (7, 2));
    let cov: Vec<(String, Option<String>, i64)> = r
        .coverage
        .into_iter()
        .map(|c| (c.category, c.method, c.torrents))
        .collect();
    assert_eq!(
        cov,
        [
            ("video".into(), Some("offline_title".into()), 1),
            ("video".into(), None, 1)
        ]
    );
    let r = run_once(pool, &url, &cfg, false, false).await.unwrap();
    assert!(r.import.is_none() && r.enrich.checked == 0);
    let r = run_once(pool, &url, &cfg, true, true).await.unwrap();
    assert!(r.import.is_some() && r.enrich.checked == 2);
}

// ---------------------------------------------------------------------------------------------
// Matching: ported from enrich_pg.rs and enrich_due.rs
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn every_way_to_a_title() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    let v = Category::Video;
    let t = |n: u64, title: &str| torrent(n, 100, NOW, n, title);

    let fargo = video(pool, 2, "Fargo.S05E01.1080p.WEB.h264-ETHEL", "").await;
    let dune = video(pool, 3, "Dune.2021.2160p.WEB-DL.DDP5.1", "").await;
    let remux = video(
        pool,
        4,
        "Matrix remux",
        "https://www.imdb.com/title/tt0133093/ https://www.themoviedb.org/movie/603-the-matrix",
    )
    .await;
    let some = video(
        pool,
        5,
        "Some.Movie.2020.1080p",
        "TMDB https://www.themoviedb.org/movie/777",
    )
    .await;
    let anime = listed(
        pool,
        t(6, "[Group] Frieren - 03 [1080p]").cat(Category::Anime),
    )
    .await;
    let mal = listed(
        pool,
        t(7, "[Group] Frieren - 04 [1080p]")
            .cat(Category::Anime)
            .desc("https://myanimelist.net/anime/52991"),
    )
    .await;
    let episode = listed(
        pool,
        itag(t(8, "Fargo.S01E01.720p"), "imdb", "tt3593662").cat(v),
    )
    .await;
    // The name says nothing: the largest video file does.
    let by_file = listed(
        pool,
        t(9, &ih(9)).cat(v).files(&[
            ("x/sample.mkv", 5),
            (
                "x/Le.Fabuleux.Destin.d.Amelie.Poulain.2001.FRENCH.1080p.mkv",
                900,
            ),
        ]),
    )
    .await;
    let book = listed(pool, t(10, "Dune 2021 epub").cat(Category::Book)).await;
    let tagged = listed(
        pool,
        itag(
            itag(t(15, "Matrix tagged"), "imdb", "tt0133093"),
            "tmdb",
            "movie:603",
        )
        .cat(v),
    )
    .await;
    let manual = video(pool, 11, "Dune.1984.1080p", "").await;
    let sure = video(pool, 13, "Fargo.1996.1080p.BluRay", "").await;
    let unsure = video(pool, 14, "Fargo.1996.720p.BluRay", "").await;
    let prefix = video(
        pool,
        20,
        "The Matrix Reloaded Special Fan Cut 2003 1080p",
        "",
    )
    .await;
    let typo = video(pool, 21, "The Matrix Reloadedd 2003 1080p", "").await;
    // Ids that no column can hold are no ids (they were stored as 2147483647).
    let huge = video(
        pool,
        22,
        "Dune.2021.720p",
        "https://www.themoviedb.org/movie/4000000000",
    )
    .await;
    pool.execute(AssertSqlSafe(format!(
        "INSERT INTO media (kind, imdb, title) VALUES ('movie', 133093, 'from a torrent');
         INSERT INTO torrent_media (torrent_id, media_id, method, confidence, matcher_version)
             SELECT v.t, m.id, v.how, v.c, 1 FROM media m, (VALUES
                 ({manual}, 'manual', 0.5), ({sure}, 'api_search', 0.99),
                 ({unsure}, 'api_search', 0.3)) v (t, how, c)"
    )))
    .await
    .unwrap();

    let r = all(pool, &cfg).await;
    assert_eq!(
        (r.checked, r.strong, r.fuzzy, r.anime_skipped, r.unmatched),
        (16, 5, 2, 1, 1),
        "{r:?}"
    );
    let m = media(pool, fargo).await;
    assert_eq!(
        (m.imdb.as_deref(), m.kind, m.season, m.episode),
        (Some("tt2802850"), MediaKind::Series, Some(5), Some(1))
    );
    assert_eq!(
        (m.method.as_str(), m.votes),
        ("offline_title", Some(420_000))
    );
    assert_eq!(m.genres, ["Crime", "Drama", "Thriller"]);
    assert_eq!(
        media(pool, dune).await.imdb.as_deref(),
        Some("tt1160419"),
        "the year decides"
    );
    let matrix = media(pool, remux).await;
    assert_eq!(
        (matrix.method.as_str(), matrix.confidence),
        ("desc_link", 1.0)
    );
    let m = media(pool, tagged).await;
    assert_eq!((m.media_id, m.method.as_str()), (matrix.media_id, "itag"));
    assert_eq!(m.tmdb, Some((MediaKind::Movie, 603)), "a tag is deliberate");
    let m = media(pool, some).await;
    assert_eq!(
        (m.title.as_str(), m.year, m.kind, m.imdb, m.tmdb),
        (
            "Some Movie",
            Some(2020),
            MediaKind::Movie,
            None,
            Some((MediaKind::Movie, 777))
        )
    );
    assert!(unlinked(pool, anime).await);
    let m = media(pool, mal).await;
    assert_eq!((m.kind, m.mal), (MediaKind::Anime, Some(52991)));
    let m = media(pool, episode).await;
    assert_eq!(
        (m.imdb.as_deref(), m.season, m.episode),
        (Some("tt2802850"), Some(1), Some(1))
    );
    assert_eq!(
        media(pool, by_file).await.imdb.as_deref(),
        Some("tt0211915")
    );
    assert!(unlinked(pool, book).await);
    assert_eq!(media(pool, manual).await.method, "manual");
    assert_eq!(media(pool, sure).await.method, "api_search");
    let m = media(pool, unsure).await;
    assert_eq!(
        (m.method.as_str(), m.imdb.as_deref()),
        ("offline_title", Some("tt0116282"))
    );
    for id in [prefix, typo] {
        let m = media(pool, id).await;
        assert_eq!(m.imdb.as_deref(), Some("tt0234215"));
        assert!(m.confidence < 0.6, "{m:?}");
    }
    let m = media(pool, huge).await;
    assert_eq!((m.imdb.as_deref(), m.tmdb), (Some("tt1160419"), None));
    assert_eq!(
        count(pool, "SELECT count(*) FROM media WHERE tmdb_movie > 1000").await,
        0
    );

    // The title by itself.
    let m = media_by_id(pool, matrix.media_id).await.unwrap().unwrap();
    assert_eq!((m.confidence, m.method.as_str(), m.season), (1.0, "", None));
    assert!(media_by_id(pool, 1 << 40).await.unwrap().is_none());
    // Too unsure to be shown.
    pool.execute(AssertSqlSafe(format!(
        "UPDATE torrent_media SET confidence = 0.4 WHERE torrent_id = {dune}"
    )))
    .await
    .unwrap();
    assert!(media_for_torrent(pool, dune).await.unwrap().is_none());
    let cov = coverage(pool).await.unwrap();
    assert!(
        cov.iter()
            .any(|c| c.method.as_deref() == Some("offline_title<0.5") && c.torrents == 1)
    );
    // The evaluation tool uses the same steps.
    let m = match_one(pool, "Dune.2021.1080p", &[], true).await.unwrap();
    assert_eq!(m.unwrap().imdb, 1_160_419);
}

/// A second listing whose main links tie a TMDB-only row to an IMDb title: the rows are merged, and
/// the torrent changes over (`put_claim` queued it).
#[tokio::test]
async fn a_later_listing_brings_the_imdb_id() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let tmdb = "https://www.themoviedb.org/movie/777";
    let id = video(pool, 1, "Some.Movie.2020.1080p", tmdb).await;
    all(pool, &off()).await;
    let first = media(pool, id).await;
    let t = torrent(2, 105, NOW + 1, 1, "Some.Movie.2020.1080p")
        .cat(Category::Video)
        .desc(&format!("https://www.imdb.com/title/tt0234215/ {tmdb}"));
    assert_eq!(listed(pool, t).await, id);
    assert_eq!(all(pool, &off()).await.checked, 1);
    let m = media(pool, id).await;
    assert_eq!(
        (m.imdb.as_deref(), m.tmdb, m.confidence),
        (Some("tt0234215"), Some((MediaKind::Movie, 777)), 1.0)
    );
    assert_ne!(m.media_id, first.media_id);
    assert_eq!(count(pool, "SELECT count(*) FROM media").await, 1);
}

/// Plan 4b: the DHT had it first and the follower passed it; then an event names its title.
#[tokio::test]
async fn an_event_after_the_dict_is_matched() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = on(&f);
    f.import(&db).await.unwrap();
    let id = film(pool, 1, "some.obscure.name").await;
    all(pool, &cfg).await;
    assert!(unlinked(pool, id).await);
    listed(
        pool,
        itag(torrent(2, 100, NOW, 1, "x"), "imdb", "tt0133093").cat(Category::Video),
    )
    .await;
    assert_eq!(all(pool, &cfg).await.strong, 1);
    let m = media(pool, id).await;
    assert_eq!(
        (m.title.as_str(), m.method.as_str()),
        ("The Matrix", "itag")
    );

    // The event goes: so does what it said.
    pool.execute("DELETE FROM events").await.unwrap();
    requeue(&mut pool.acquire().await.unwrap(), &[id])
        .await
        .unwrap();
    all(pool, &cfg).await;
    assert!(unlinked(pool, id).await);
}

/// The same template link under other films (YGG's `movie/324544`): it never relinks them, and once
/// it is seen beside a second IMDb id it is taken off the row that had it.
#[tokio::test]
async fn template_links_never_relink_other_titles() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    const LOST: &str = "https://www.themoviedb.org/movie/324544-in-the-lost-lands";
    let holy = format!("<a href=\"https://www.imdb.com/title/tt36364273/\">IMDb</a> {LOST}");
    let cfg = off();

    let lost = video(pool, 1, "In.the.Lost.Lands.2025.MULTi.1080p.WEB", LOST).await;
    all(pool, &cfg).await;
    let ghost = video(pool, 2, "Holy.Ghost.2025.FRENCH.1080p.WEB", &holy).await;
    all(pool, &cfg).await;
    let (l, g) = (media(pool, lost).await, media(pool, ghost).await);
    assert_eq!(
        (l.title.as_str(), l.tmdb, l.imdb),
        ("In the Lost Lands", Some((MediaKind::Movie, 324_544)), None)
    );
    assert_eq!(
        (g.title.as_str(), g.imdb.as_deref(), g.tmdb, g.confidence),
        ("Holy Ghost", Some("tt36364273"), None, 1.0)
    );
    // Seen twice, still no merge: the titles differ.
    let second = video(pool, 6, "Holy.Ghost.2025.MULTi.1080p.WEB", &holy).await;
    all(pool, &cfg).await;
    assert_eq!(media(pool, lost).await.media_id, l.media_id);
    assert_eq!(media(pool, second).await.media_id, g.media_id);

    let tagged = listed(
        pool,
        itag(
            itag(
                torrent(8, 100, NOW, 8, "Tagged.Film.2025.1080p"),
                "imdb",
                "tt4444444",
            ),
            "tmdb",
            "movie:999",
        )
        .cat(Category::Video),
    )
    .await;
    all(pool, &cfg).await;
    assert_eq!(
        media(pool, tagged).await.tmdb,
        Some((MediaKind::Movie, 999))
    );
    let third = video(
        pool,
        7,
        "Third.Film.2025.1080p",
        "https://www.imdb.com/title/tt3333333/ https://www.themoviedb.org/movie/999",
    )
    .await;
    assert_eq!(
        all(pool, &cfg).await.checked,
        2,
        "the third, then the tagged one that it healed"
    );
    let m = media(pool, tagged).await;
    assert_eq!((m.imdb.as_deref(), m.tmdb), (Some("tt4444444"), None));
    assert_eq!(media(pool, third).await.tmdb, None);

    // TMDB says that the template's film is another IMDb title: the evidence contradicts the link.
    pool.execute("UPDATE media SET imdb = 2222222 WHERE tmdb_movie = 324544")
        .await
        .unwrap();
    let doubtful = video(pool, 5, "Holy.Ghost.2025.MULTi.2160p.WEB", &holy).await;
    all(pool, &cfg).await;
    let m = media(pool, doubtful).await;
    assert_eq!((m.media_id, m.confidence), (g.media_id, 0.9));
    assert_eq!(count(pool, "SELECT count(*) FROM media").await, 4);
}

/// A template id that was taken off a title stays off. A torrent without an IMDb id put it back, or a
/// row that held it was merged in, and the queue never got empty: every heal queues the torrents of the
/// title again.
#[tokio::test]
async fn a_healed_id_does_not_come_back() {
    const SHOW: [(&str, &[(&str, &str)]); 4] = [
        (
            "Show.One.S01E01",
            &[("imdb", "tt4444444"), ("tmdb", "tv:5")],
        ),
        (
            "Show.One.S01E02",
            &[("tmdb", "tv:5"), ("ttvdb", "series:9")],
        ),
        (
            "Show.One.S01E03",
            &[("imdb", "tt4444444"), ("ttvdb", "series:9")],
        ),
        (
            "Show.Two.S01E01",
            &[("imdb", "tt3333333"), ("ttvdb", "series:9")],
        ),
    ];
    // Gets a row of its own, which holds the template id.
    const LONE: (&str, &[(&str, &str)]) = ("Other.Thing.S01E01", &[("ttvdb", "series:9")]);
    let orders = [
        SHOW.to_vec(),
        [&[LONE], &SHOW[..]].concat(),
        [&SHOW[..], &[LONE]].concat(),
    ];
    for order in orders {
        let Some(db) = test_db().await else { return };
        let pool = db.pool();
        for (n, (title, ids)) in (1..).zip(&order) {
            let t = torrent(n, 100, NOW, n, title).cat(Category::Video);
            let t = ids.iter().fold(t, |t, (k, v)| itag(t, k, v));
            listed(pool, t).await;
        }
        let mut looked_at = Vec::new();
        while looked_at.last() != Some(&0) && looked_at.len() < 20 {
            let r = enrich_batch(pool, &off(), 200).await.unwrap().unwrap();
            looked_at.push(r.checked);
        }
        assert_eq!(looked_at.last(), Some(&0), "{looked_at:?}");
        let held = "SELECT count(*) FROM media WHERE tvdb = 9 AND imdb IS NOT NULL";
        assert_eq!(count(pool, held).await, 0);
        // The link that nothing contradicts is kept.
        let held = "SELECT count(*) FROM media WHERE tmdb_tv = 5 AND imdb = 4444444";
        assert_eq!(count(pool, held).await, 1);
    }
}

/// D144: a batch heals what one of its own members got. That one stays queued, although the batch
/// takes its members off the queue.
#[tokio::test]
async fn a_heal_inside_a_batch_keeps_the_healed_torrent_due() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let tagged = listed(
        pool,
        itag(
            itag(
                torrent(1, 100, NOW, 1, "Tagged.Film.2025"),
                "imdb",
                "tt4444444",
            ),
            "tmdb",
            "movie:999",
        )
        .cat(Category::Video),
    )
    .await;
    let other = video(
        pool,
        2,
        "Third.Film.2025",
        "https://www.imdb.com/title/tt3333333/ https://www.themoviedb.org/movie/999",
    )
    .await;
    requeue(&mut pool.acquire().await.unwrap(), &[tagged, other])
        .await
        .unwrap();
    let r = enrich_batch(pool, &off(), 10).await.unwrap().unwrap();
    assert_eq!(r.checked, 2);
    assert_eq!(retry(pool, tagged).await, Some((0, 0)));
    assert_eq!(retry(pool, other).await, None);
    let r = enrich_batch(pool, &off(), 10).await.unwrap().unwrap();
    assert_eq!(r.checked, 1);
    assert_eq!(media(pool, tagged).await.tmdb, None);
}

/// Rows of the anime matcher are linked as they are: never merged, removed or written.
#[tokio::test]
async fn anime_rows_belong_to_the_anime_matcher() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let own: i64 = sqlx::query_scalar(
        "INSERT INTO media (kind, mal, title) VALUES ('anime', 5114, 'Hagane no Renkinjutsushi')
         RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let t = |n, title: &str| {
        itag(
            torrent(n, 100, NOW, n, title),
            "imdb",
            if n == 3 { "tt9876543" } else { "tt1355642" },
        )
    };
    let one = listed(
        pool,
        t(1, "Fullmetal.Alchemist.S01E01").cat(Category::Video),
    )
    .await;
    let both = listed(
        pool,
        itag(
            t(2, "[Group] Fullmetal Alchemist - 01"),
            "mal",
            "anime:5114",
        )
        .cat(Category::Anime),
    )
    .await;
    let new = listed(pool, t(3, "[Group] Some Show - 02").cat(Category::Anime)).await;
    all(pool, &off()).await;
    let m = media(pool, one).await;
    assert_eq!(
        (m.kind, m.imdb.as_deref(), m.mal),
        (MediaKind::Series, Some("tt1355642"), None)
    );
    let m = media(pool, both).await;
    assert_eq!(
        (m.media_id, m.mal, m.confidence, m.imdb, m.title.as_str()),
        (own, Some(5114), 1.0, None, "Hagane no Renkinjutsushi")
    );
    let m = media(pool, new).await;
    assert_eq!(
        (m.kind, m.imdb.as_deref()),
        (MediaKind::Anime, Some("tt9876543"))
    );
    assert_eq!(count(pool, "SELECT count(*) FROM media").await, 3);
}

/// Another link of a description is adopted when the TMDB-only row's title is a name of the IMDb
/// title, whichever torrent comes first.
#[tokio::test]
async fn pairs_agree_by_title_in_any_order() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let cfg = off();
    let tv = |n: u32| format!("https://www.themoviedb.org/tv/{n}");
    let both = |tt: &str, n: u32| format!("https://www.imdb.com/title/{tt}/ {}", tv(n));

    let a = video(pool, 1, "Acapulco.S01E01.1080p.WEB", &tv(133_727)).await;
    let b = video(pool, 2, "Acapulco.S01E02.1080p.WEB", &tv(133_727)).await;
    all(pool, &cfg).await;
    let c = video(
        pool,
        3,
        "Acapulco.S01E03.1080p.WEB",
        &both("tt13567344", 133_727),
    )
    .await;
    all(pool, &cfg).await;
    let m = media(pool, c).await;
    assert_eq!(
        (m.imdb.as_deref(), m.tmdb),
        (Some("tt13567344"), Some((MediaKind::Series, 133_727)))
    );
    for id in [a, b] {
        assert_eq!(media(pool, id).await.media_id, m.media_id, "merged");
    }

    let first = video(
        pool,
        4,
        "Palm.Royale.S01E01.1080p.WEB",
        &both("tt8888540", 157_367),
    )
    .await;
    all(pool, &cfg).await;
    assert_eq!(
        media(pool, first).await.tmdb,
        None,
        "nothing to compare with"
    );
    let second = video(pool, 5, "Palm.Royale.S01E02.1080p.WEB", &tv(157_367)).await;
    video(
        pool,
        6,
        "Holy.Ghost.2025.1080p",
        &both("tt36364273", 324_544),
    )
    .await;
    all(pool, &cfg).await;
    let apart = video(pool, 7, "In.the.Lost.Lands.2025.1080p", &tv(324_544)).await;
    all(pool, &cfg).await;
    let m = media(pool, second).await;
    assert_eq!(
        (m.media_id, m.tmdb),
        (
            media(pool, first).await.media_id,
            Some((MediaKind::Series, 157_367))
        )
    );
    let m = media(pool, apart).await;
    assert_eq!((m.title.as_str(), m.imdb), ("In the Lost Lands", None));
    assert_eq!(count(pool, "SELECT count(*) FROM media").await, 4);
}

/// The limits of the crawl pool are those of `serve`.
#[tokio::test]
async fn it_works_on_the_crawl_pool() {
    let Some(db) = test_db().await else { return };
    let pools = db.pools().await;
    let f = Files::new();
    let id = film(db.pool(), 1, "Fargo.1996.1080p.BluRay").await;
    // The media lock is one for all tests, and some hold it for longer than this pool waits.
    let title = loop {
        match run_once(&pools.crawl, &db.scoped_url(), &on(&f), false, false).await {
            Ok(r) if r.enrich.title == 1 => break media(&pools.user, id).await.title,
            Ok(r) => panic!("{r:?}"),
            Err(e) => assert!(format!("{e:#}").contains("lock timeout"), "{e:#}"),
        }
    };
    assert_eq!(title, "Fargo");
}
