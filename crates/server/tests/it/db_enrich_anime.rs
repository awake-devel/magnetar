//! `magnetar_server::db::enrich_anime` (`common::test_db`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use magnetar_core::model::Category;
use magnetar_server::config::{Cli, Config};
use magnetar_server::db::enrich::{self, media_for_torrent};
use magnetar_server::db::enrich_anime::{
    Anime, AnimeRunReport, FOLLOWER, Index, NEXT_ANIME, Rematch, WALK, drain, load_index,
    match_batch, refresh, run_once, turn,
};
use magnetar_server::db::jobs::{Ended, Jobs, state};
use magnetar_server::db::torrents::{forget_dicts, requeue};
use magnetar_server::enrich::EnrichConfig;
use magnetar_server::enrich_anime::{MIN_AOD_ENTRIES, MIN_FRIBB_ENTRIES};
use magnetar_server::media_lock;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Executor, PgPool};
use tokio::sync::watch;

use crate::common::fixtures::*;
use crate::common::*;
use crate::schema_rules::violations;

/// The two datasets as files, in the shape of the real ones; removed at the end.
pub(crate) struct Data {
    pub(crate) dir: PathBuf,
    aod: Vec<String>,
    fribb: Vec<Value>,
}

impl Drop for Data {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn entry(mal: u32, title: &str, syn: &[&str], eps: u32, year: i32) -> String {
    json!({
        "sources": [format!("https://myanimelist.net/anime/{mal}"),
                    format!("https://anilist.co/anime/{}", mal + 500_000)],
        "title": title, "type": "TV", "episodes": eps, "status": "FINISHED",
        "animeSeason": {"season": "FALL", "year": year},
        "duration": {"value": 1440, "unit": "SECONDS"},
        "score": {"median": 8.1},
        "synonyms": syn, "tags": ["action", "shounen", "school"],
    })
    .to_string()
}

impl Data {
    pub(crate) fn new() -> Self {
        let mut aod = vec![
            json!({"$schema": "x", "license": {"name": "ODbL 1.0"}, "repository": "r",
                   "lastUpdate": "2026-10-25"})
            .to_string(),
            entry(40748, "Jujutsu Kaisen", &["JJK"], 24, 2020),
            entry(51009, "Jujutsu Kaisen 2nd Season", &[], 23, 2023),
            entry(
                57658,
                "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen",
                &[],
                12,
                2026,
            ),
            entry(36028, "Golden Kamuy", &[], 12, 2018),
            entry(37989, "Golden Kamuy 2nd Season", &[], 12, 2018),
            entry(40059, "Golden Kamuy 3rd Season", &[], 12, 2020),
            entry(50528, "Golden Kamuy 4th Season", &[], 13, 2023),
            entry(
                52991,
                "Sousou no Frieren",
                &["Frieren: Beyond Journey's End"],
                28,
                2023,
            ),
        ];
        let jjk = |mal: u32, s: u32| {
            json!({"type": "TV", "mal_id": mal, "imdb_id": ["tt12343534"],
                   "themoviedb_id": {"tv": 95479}, "tvdb_id": 377_543,
                   "season": {"tvdb": s, "tmdb": s}})
        };
        let kamuy = |mal: u32, s: u32| {
            json!({"type": "TV", "mal_id": mal, "tvdb_id": 331_753,
                   "season": {"tvdb": s}})
        };
        let mut fribb = vec![
            jjk(40748, 1),
            jjk(51009, 2),
            jjk(57658, 3),
            kamuy(36028, 1),
            kamuy(37989, 2),
            kamuy(40059, 3),
            kamuy(50528, 4),
            json!({"type": "TV", "mal_id": 52991, "anidb_id": 17617, "imdb_id": ["tt22248376"],
                   "themoviedb_id": {"tv": 209_867}, "tvdb_id": 424_536,
                   "season": {"tvdb": 1, "tmdb": 1}}),
        ];
        for i in 0..MIN_AOD_ENTRIES.max(MIN_FRIBB_ENTRIES) as u32 {
            aod.push(entry(
                1_000_000 + i,
                &format!("Filler Show {i}"),
                &[],
                12,
                2000,
            ));
            fribb.push(json!({"type": "TV", "mal_id": 1_000_000 + i}));
        }
        let dir =
            std::env::temp_dir().join(format!("magnetar-db-anime-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = Self { dir, aod, fribb };
        d.write();
        d
    }

    fn write(&self) {
        std::fs::write(self.dir.join("aod.jsonl"), self.aod.join("\n")).unwrap();
        let fribb = serde_json::to_string(&self.fribb).unwrap();
        std::fs::write(self.dir.join("fribb.json"), fribb).unwrap();
    }

    fn cfg_with(&self, aod: &str) -> Config {
        let path = |f: &str| self.dir.join(f).to_string_lossy().into_owned();
        Cli::try_parse_from([
            "magnetar-server",
            "--anime-aod-url",
            &path(aod),
            "--anime-fribb-url",
            &path("fribb.json"),
            "serve",
        ])
        .unwrap()
        .config
    }

    fn cfg(&self) -> Config {
        self.cfg_with("aod.jsonl")
    }

    /// Imported and loaded.
    async fn index(&self, pool: &PgPool) -> Arc<Index> {
        let r = refresh(pool, &self.cfg(), true).await.unwrap();
        assert!(r.datasets.iter().all(|d| d.error.is_none()), "{r:?}");
        Arc::new(load_index(pool, true).await.unwrap().unwrap())
    }
}

fn jobs(pool: &PgPool) -> Jobs {
    Jobs::new(pool.clone(), watch::channel(false).1)
}

pub(crate) fn anime(n: u64, title: &str) -> T {
    let mut t = torrent(n, 1, NOW + n as i64, n, title).cat(Category::Anime);
    t.p.category_path = vec!["anime".into(), "video".into()];
    t
}

async fn listed(pool: &PgPool, t: T) -> i64 {
    let id = listing(pool, t).await.torrent_id;
    age(pool).await;
    id
}

async fn queued(pool: &PgPool, ids: &[i64]) {
    requeue(&mut pool.acquire().await.unwrap(), ids)
        .await
        .unwrap();
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

const QUEUE: &str = "SELECT count(*) FROM enrich_retry WHERE matcher = 2";

async fn cursor(pool: &PgPool) -> i64 {
    state(pool, FOLLOWER).await.unwrap().map_or(0, |j| j.cursor)
}

/// (MAL id, season, episode, method) of a torrent's link.
type Link = (Option<i32>, Option<i32>, Option<i32>, String);

async fn link(pool: &PgPool, id: i64) -> Option<Link> {
    sqlx::query_as(
        "SELECT m.mal, tm.season, tm.episode, tm.method
         FROM torrent_media tm JOIN media m ON m.id = tm.media_id WHERE tm.torrent_id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn mal(pool: &PgPool, id: i64) -> Option<i32> {
    link(pool, id).await.and_then(|l| l.0)
}

/// Each link with the transaction that wrote it.
async fn versions(pool: &PgPool) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT torrent_id, xmin::text FROM torrent_media ORDER BY torrent_id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Port of `imports_datasets_and_matches_torrents`.
#[tokio::test]
async fn datasets_are_imported_and_torrents_matched() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let d = Data::new();
    let cfg = d.cfg();
    // The IMDb matcher has the series already.
    pool.execute(
        "INSERT INTO media (kind, imdb, title, year)
         VALUES ('series', 12343534, 'Jujutsu Kaisen', 2020)",
    )
    .await
    .unwrap();
    let third = listed(
        pool,
        anime(
            1,
            "[ToonsHub] JUJUTSU KAISEN S03E01 1080p CR WEB-DL AAC2.0 H.264",
        ),
    )
    .await;
    let absolute = listed(
        pool,
        anime(2, "[SubsPlease] Golden Kamuy - 38 (1080p) [F1434F11].mkv"),
    )
    .await;
    let by_link = listed(
        pool,
        anime(3, "Some Unparseable Release").desc("MAL: https://myanimelist.net/anime/51009/x"),
    )
    .await;
    let by_file = listed(
        pool,
        anime(4, &ih(4)).files(&[
            ("Kamuy/[SubsPlease] Golden Kamuy - 02 (1080p).mkv", 900),
            ("Kamuy/readme.txt", 5000),
        ]),
    )
    .await;
    let mut t = anime(5, "Jujutsu Kaisen S01E01");
    t.p.category_path = vec!["anime".into(), "video".into(), "live-action".into()];
    let live = listed(pool, t).await;
    let unknown = listed(pool, anime(6, "Totally Unknown Show - 01 (1080p)")).await;
    let manual = listed(pool, anime(7, "Jujutsu Kaisen - 05 (1080p)")).await;
    let video = listed(
        pool,
        torrent(8, 1, NOW, 8, "Jujutsu Kaisen - 06").cat(Category::Video),
    )
    .await;
    let sure = listed(
        pool,
        anime(9, "[Erai-raws] Frieren - Beyond Journey's End - 03 [1080p]"),
    )
    .await;
    pool.execute(AssertSqlSafe(format!(
        "INSERT INTO media (kind, imdb, title) VALUES ('movie', 1, 'Manual pick');
         INSERT INTO torrent_media (torrent_id, media_id, method, confidence, matcher_version)
             SELECT v.t, id, v.how, v.c, 1
             FROM media, (VALUES ({manual}, 'manual', 1.0), ({sure}, 'desc_link', 0.99)) v (t, how, c)
             WHERE imdb = 1"
    )))
    .await
    .unwrap();

    let r = run_once(pool, &cfg, false).await.unwrap();
    assert!(r.refresh.as_ref().unwrap().changed);
    assert_eq!(violations(pool).await, []);
    assert_eq!(r.index_entries, 8 + MIN_AOD_ENTRIES);
    let m = &r.matching;
    assert_eq!((m.matched, m.kept, m.written), (4, 2, 4), "{m:?}");
    let title = |mal, s, e| Some((Some(mal), s, e, "offline_title".to_string()));
    assert_eq!(link(pool, third).await, title(57658, Some(3), Some(1)));
    assert_eq!(link(pool, absolute).await, title(50528, Some(4), Some(2)));
    assert_eq!(mal(pool, by_file).await, Some(36028));
    let l = link(pool, by_link).await.unwrap();
    assert_eq!((l.0, l.3.as_str()), (Some(51009), "desc_link"));
    for id in [live, unknown, video] {
        assert_eq!(link(pool, id).await, None);
    }
    assert_eq!(link(pool, manual).await.unwrap().3, "manual");
    assert_eq!(link(pool, sure).await.unwrap().3, "desc_link");
    assert_eq!(count(pool, QUEUE).await, 0, "a dataset, not time, finds it");

    // A sequel does not take the IMDb id of its series. The first season does: the row is adopted,
    // and keeps its kind.
    let jjk = "SELECT count(*) FROM media WHERE imdb = 12343534 AND kind = 'series'
                 AND mal IS NOT DISTINCT FROM ";
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM media WHERE imdb = 12343534 AND mal IS NULL"
        )
        .await,
        1
    );
    let first = listed(pool, anime(10, "[SubsPlease] Jujutsu Kaisen - 01 (1080p)")).await;
    let r = run_once(pool, &cfg, false).await.unwrap();
    assert_eq!((r.matching.scanned, r.matching.written), (1, 1));
    let fresh = |r: &AnimeRunReport, what: &str| {
        let d = &r.refresh.as_ref().unwrap().datasets;
        d.len() == 2 && d.iter().all(|d| d.outcome == what)
    };
    assert!(fresh(&r, "fresh"));
    assert_eq!(mal(pool, first).await, Some(40748));
    let adopted: i64 = sqlx::query_scalar(AssertSqlSafe(format!("{jjk} 40748")))
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(adopted, 1);
    let row: (String, Vec<String>, Option<i32>) =
        sqlx::query_as("SELECT title, genres, runtime_min FROM media WHERE mal = 57658")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(row.0, "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen");
    assert_eq!(
        (row.1, row.2),
        (vec!["action".into(), "shounen".into()], Some(24))
    );

    // The same files again: nothing to import, nothing to match.
    let r = run_once(pool, &cfg, true).await.unwrap();
    assert!(fresh(&r, "unchanged"), "{r:?}");
    assert_eq!(r.matching.scanned, 0);

    // A cut download replaces nothing.
    std::fs::write(d.dir.join("bad.jsonl"), "{\"$schema\":\"x\"}\n").unwrap();
    let r = run_once(pool, &d.cfg_with("bad.jsonl"), true)
        .await
        .unwrap();
    assert_eq!(r.refresh.unwrap().datasets[0].outcome, "failed");
    assert_eq!(r.index_entries, 8 + MIN_AOD_ENTRIES);
}

/// Without datasets nothing is looked at and nothing is passed; a failed download is not repeated at
/// once; tables that went empty are filled again, and links stay meanwhile.
#[tokio::test]
async fn nothing_is_passed_without_datasets() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let d = Data::new();
    let jobs = jobs(pool);
    let id = listed(pool, anime(1, "[SubsPlease] Golden Kamuy - 02 (1080p)")).await;
    let mut st = Anime::default();
    let r = turn(&jobs, pool, &d.cfg_with("missing.jsonl"), &mut st, false)
        .await
        .unwrap();
    assert_eq!((r.dataset, r.matching.scanned), (None, 0));
    let r = turn(&jobs, pool, &d.cfg(), &mut st, false).await.unwrap();
    assert!(r.refresh.is_none(), "too early");
    assert_eq!(cursor(pool).await, 0);

    let r = turn(&jobs, pool, &d.cfg(), &mut st, true).await.unwrap();
    assert_eq!(r.matching.written, 1);
    let was = link(pool, id).await;
    assert_eq!(was.as_ref().unwrap().0, Some(36028));

    pool.execute("TRUNCATE anime_entries").await.unwrap();
    queued(pool, &[id]).await;
    let r = turn(&jobs, pool, &d.cfg_with("missing.jsonl"), &mut st, false)
        .await
        .unwrap();
    assert_eq!((r.dataset, r.matching.scanned), (None, 0));
    assert_eq!(
        (link(pool, id).await, count(pool, QUEUE).await),
        (was.clone(), 1)
    );
    // A new process.
    let r = turn(&jobs, pool, &d.cfg(), &mut Anime::default(), false)
        .await
        .unwrap();
    let outcomes: Vec<String> = r
        .refresh
        .unwrap()
        .datasets
        .into_iter()
        .map(|d| d.outcome)
        .collect();
    assert_eq!(outcomes, ["imported", "fresh"]);
    assert_eq!((link(pool, id).await, count(pool, QUEUE).await), (was, 0));
}

/// ANI-1, READ-6: a new dataset makes one walk over every anime torrent, which writes the links that
/// change and no other.
#[tokio::test]
async fn a_new_dataset_changes_only_what_differs() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut d = Data::new();
    let jobs = jobs(pool);
    let mut st = Anime::default();
    let kamuy = listed(pool, anime(1, "[SubsPlease] Golden Kamuy - 02 (1080p)")).await;
    let frieren = listed(
        pool,
        anime(2, "[SubsPlease] Sousou no Frieren - 03 (1080p)"),
    )
    .await;
    let unknown = listed(pool, anime(3, "Totally Unknown Show - 01 (1080p)")).await;
    let r = turn(&jobs, pool, &d.cfg(), &mut st, true).await.unwrap();
    assert_eq!((r.matching.written, r.matching.media_rows), (2, 2));
    let first = state(pool, WALK).await.unwrap().unwrap();
    let before = versions(pool).await;
    let media = "SELECT sum(xmin::text::bigint)::bigint FROM media";
    let media_before = count(pool, media).await;
    pool.execute("DELETE FROM search_changes").await.unwrap();

    d.aod
        .push(entry(60001, "Totally Unknown Show", &[], 12, 2026));
    d.write();
    let r = turn(&jobs, pool, &d.cfg(), &mut st, true).await.unwrap();
    let m = &r.matching;
    assert_eq!((m.scanned, m.matched, m.written, m.removed), (3, 3, 1, 0));
    let now = versions(pool).await;
    assert_eq!(now[..2], before[..], "not written");
    assert_eq!(mal(pool, unknown).await, Some(60001));
    let changed: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT torrent_id FROM search_changes")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(changed, [unknown]);
    let walk = state(pool, WALK).await.unwrap().unwrap();
    assert_ne!(walk.input, first.input);
    assert_eq!(walk.input, r.dataset);

    // The title that a guess came from is gone: so is the link.
    d.aod.retain(|l| !l.contains("Frieren"));
    d.write();
    let r = turn(&jobs, pool, &d.cfg(), &mut st, true).await.unwrap();
    assert_eq!((r.matching.written, r.matching.removed), (0, 1));
    assert_eq!(link(pool, frieren).await, None);
    assert_eq!(versions(pool).await[0], before[0]);
    assert!(mal(pool, kamuy).await.is_some());
    assert!(count(pool, media).await > media_before, "the new title");

    // The same input: no walk. Another matcher: one.
    let ix = Arc::new(load_index(pool, true).await.unwrap().unwrap());
    let mut again = Rematch::new(ix.clone());
    jobs.run(&mut again).await.unwrap();
    assert_eq!(again.total.scanned, 0);
    again.version += 1;
    jobs.run(&mut again).await.unwrap();
    assert_eq!((again.total.scanned, again.total.written), (3, 0));
}

/// READ-6: the walk takes each torrent that any source calls anime once, by the two partial indexes,
/// whatever the size of its batches.
#[tokio::test]
async fn the_walk_visits_every_anime_torrent_once() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let ix = Data::new().index(pool).await;
    let mut want = Vec::new();
    for n in 1..=9u64 {
        let name = format!("[SubsPlease] Golden Kamuy - {n:02} (1080p)");
        match n % 3 {
            // Only a listing, two listings and a dict, no anime at all.
            0 => want.push(listed(pool, anime(n, &name)).await),
            1 => {
                want.push(dht_torrent(pool, n, &name, &[(&format!("{name}.mkv"), 1)]).await);
                for by in [100 + n, 200 + n] {
                    let mut t = torrent(by, by, NOW, n, &name).cat(Category::Anime);
                    t.p.category_path = vec!["anime".into()];
                    listed(pool, t).await;
                }
            }
            _ => {
                let t = torrent(n, 1, NOW, n, &format!("Film {n}")).cat(Category::Video);
                listed(pool, t).await;
            }
        }
    }
    let name = "[SubsPlease] Golden Kamuy - 10 (1080p)";
    want.push(dht_torrent(pool, 10, name, &[(&format!("{name}.mkv"), 1)]).await);
    let only_dict = "SELECT count(*) FROM torrents t WHERE category = 'anime'
                       AND NOT EXISTS (SELECT 1 FROM listings WHERE torrent_id = t.id)";
    assert_eq!(count(pool, only_dict).await, 1);
    want.sort_unstable();
    let mut seen: Vec<i64> = Vec::new();
    while let Some(ids) = Some(
        sqlx::query_scalar::<_, i64>(NEXT_ANIME)
            .bind(seen.last().copied().unwrap_or(0))
            .bind(2i64)
            .fetch_all(pool)
            .await
            .unwrap(),
    )
    .filter(|v| !v.is_empty())
    {
        assert!(ids.len() <= 2);
        seen.extend(ids);
    }
    assert_eq!(seen, want);
    let mut walk = Rematch::new(ix);
    walk.batch = 2;
    assert_ne!(jobs(pool).run(&mut walk).await.unwrap(), Ended::Stopped);
    assert_eq!((walk.total.scanned, walk.total.written), (7, 7));

    let mut tx = pool.begin().await.unwrap();
    tx.execute("SET LOCAL enable_seqscan = off").await.unwrap();
    let plan: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!("EXPLAIN {NEXT_ANIME}")))
        .bind(0i64)
        .bind(200i64)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let plan = plan.join("\n");
    for index in ["torrents_anime_idx", "listings_anime_idx"] {
        assert!(plan.contains(index), "{plan}");
    }
}

/// Plan 4g: a second source changes what a torrent is after the followers passed it. Both orders, and
/// both matchers.
#[tokio::test]
async fn a_second_source_is_matched_after_the_followers() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let ix = Data::new().index(pool).await;
    let ids_only = EnrichConfig {
        imdb: None,
        refresh: Duration::from_secs(3600),
        fuzzy: false,
    };
    let kamuy = "[SubsPlease] Golden Kamuy - 02 (1080p)";
    let files: &[(&str, u64)] = &[("[SubsPlease] Golden Kamuy - 02 (1080p).mkv", 1 << 30)];
    let video = listed(pool, torrent(1, 1, NOW, 1, "no name").cat(Category::Video)).await;
    let dht = dht_torrent(pool, 2, "abcdef", &[("abcdef.mkv", 1 << 30)]).await;
    age(pool).await;
    let r = drain(pool, &ix).await.unwrap();
    assert_eq!((r.scanned, cursor(pool).await), (0, dht));
    enrich::drain(pool, &ids_only).await.unwrap().unwrap();

    assert_eq!(dht_torrent(pool, 1, kamuy, files).await, video);
    let mut t = anime(3, kamuy);
    t.p.infohash = ih(2);
    t.p.external_ids.push(("imdb".into(), "tt0133093".into()));
    assert_eq!(listed(pool, t).await, dht);
    assert_eq!(drain(pool, &ix).await.unwrap().written, 2);
    assert_eq!(mal(pool, video).await, Some(36028));
    assert_eq!(mal(pool, dht).await, Some(36028));
    // Its tag leads to a row of kind anime, where the anime matcher decides.
    enrich::drain(pool, &ids_only).await.unwrap().unwrap();
    assert_eq!(mal(pool, dht).await, Some(36028));
    assert_eq!(mal(pool, video).await, Some(36028));

    // When its guess no longer holds, the tag gets its turn.
    pool.execute(AssertSqlSafe(format!(
        "UPDATE listings SET title = 'nothing' WHERE torrent_id = {dht}"
    )))
    .await
    .unwrap();
    queued(pool, &[dht]).await;
    enrich::drain(pool, &ids_only).await.unwrap().unwrap();
    assert_eq!(drain(pool, &ix).await.unwrap().removed, 1);
    assert_eq!(
        enrich::drain(pool, &ids_only)
            .await
            .unwrap()
            .unwrap()
            .strong,
        1
    );
    let m = media_for_torrent(pool, dht).await.unwrap().unwrap();
    assert_eq!(
        (m.imdb.as_deref(), m.method.as_str()),
        (Some("tt0133093"), "itag")
    );
}

/// A torrent that is no longer anime loses the link it got as one, and the IMDb matcher is asked: after
/// another category, after its anime dict went, and in a batch that is done one by one. A manual link
/// stays.
#[tokio::test]
async fn a_torrent_that_is_no_longer_anime_loses_its_link() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let ix = Data::new().index(pool).await;
    let ids_only = EnrichConfig {
        imdb: None,
        refresh: Duration::from_secs(3600),
        fuzzy: false,
    };
    let kamuy = |n: u64| format!("[SubsPlease] Golden Kamuy - {n:02} (1080p)");
    let mut t = anime(1, &kamuy(1));
    t.p.external_ids.push(("imdb".into(), "tt0133093".into()));
    let tagged = listed(pool, t).await;
    let plain = listed(pool, anime(2, &kamuy(2))).await;
    let manual = listed(pool, anime(3, &kamuy(3))).await;
    let dict = listed(pool, torrent(4, 1, NOW, 4, "Rome").cat(Category::Video)).await;
    let file = format!("{}.mkv", kamuy(4));
    assert_eq!(dht_torrent(pool, 4, &kamuy(4), &[(&file, 1)]).await, dict);
    let beside_bad = listed(pool, anime(5, &kamuy(5))).await;
    let bad = listed(pool, anime(6, &kamuy(6))).await;
    age(pool).await;
    drain(pool, &ix).await.unwrap();
    enrich::drain(pool, &ids_only).await.unwrap().unwrap();
    for id in [tagged, plain, manual, dict, beside_bad, bad] {
        assert_eq!(mal(pool, id).await, Some(36028));
    }
    sqlx::query("UPDATE torrent_media SET method = 'manual' WHERE torrent_id = $1")
        .bind(manual)
        .execute(pool)
        .await
        .unwrap();
    let to_video = async |ids: &[i64]| {
        sqlx::query(
            "UPDATE listings SET category = 'video', category_path = '{video}',
                    title = 'Holiday in Rome 2024' WHERE torrent_id = ANY($1)",
        )
        .bind(ids)
        .execute(pool)
        .await
        .unwrap();
        queued(pool, ids).await;
    };

    to_video(&[tagged, plain, manual]).await;
    let mut tx = pool.begin().await.unwrap();
    forget_dicts(&mut tx, &[dict]).await.unwrap();
    tx.commit().await.unwrap();
    // The IMDb matcher first: it leaves the links of this one alone.
    enrich::drain(pool, &ids_only).await.unwrap().unwrap();
    assert_eq!(mal(pool, plain).await, Some(36028));
    let r = drain(pool, &ix).await.unwrap();
    assert_eq!((r.scanned, r.removed, r.put_off), (3, 3, 0));
    for id in [tagged, plain, dict] {
        assert_eq!(link(pool, id).await, None);
    }
    assert_eq!(link(pool, manual).await.unwrap().3, "manual");
    let asked = "SELECT count(*) FROM enrich_retry WHERE matcher = 1 AND due_at <= now()";
    assert_eq!(count(pool, asked).await, 3);
    enrich::drain(pool, &ids_only).await.unwrap().unwrap();
    assert_eq!(link(pool, tagged).await.unwrap().3, "itag");

    unreadable(pool, bad).await;
    queued(pool, &[bad]).await;
    to_video(&[beside_bad]).await;
    let r = drain(pool, &ix).await.unwrap();
    assert_eq!((r.scanned, r.removed, r.put_off), (2, 1, 1));
    assert_eq!(link(pool, beside_bad).await, None);
}

/// A listing with a tag that has no value: the schema takes it, the program cannot read it.
async fn unreadable(pool: &PgPool, id: i64) {
    sqlx::query("UPDATE listings SET external_ids = '[[\"imdb\"]]' WHERE torrent_id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// D110, in the follower and in the walk: a torrent that cannot be read is put off alone.
#[tokio::test]
async fn an_unreadable_torrent_does_not_stop_the_others() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let ix = Data::new().index(pool).await;
    let bad = listed(pool, anime(1, "[SubsPlease] Golden Kamuy - 02 (1080p)")).await;
    unreadable(pool, bad).await;
    let good = listed(pool, anime(2, "[SubsPlease] Golden Kamuy - 03 (1080p)")).await;
    let r = drain(pool, &ix).await.unwrap();
    assert_eq!((r.scanned, r.written, r.put_off), (2, 1, 1));
    assert_eq!(cursor(pool).await, good);
    assert!(mal(pool, good).await.is_some());
    let left: Vec<(i64, i16)> =
        sqlx::query_as("SELECT torrent_id, attempts FROM enrich_retry WHERE matcher = 2")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(left, [(bad, 1)]);

    pool.execute("DELETE FROM torrent_media").await.unwrap();
    let mut walk = Rematch::new(ix.clone());
    assert_ne!(jobs(pool).run(&mut walk).await.unwrap(), Ended::Stopped);
    assert_eq!((walk.total.written, walk.total.put_off), (1, 1));

    pool.execute("UPDATE listings SET external_ids = '[]'")
        .await
        .unwrap();
    pool.execute("UPDATE enrich_retry SET due_at = now()")
        .await
        .unwrap();
    assert_eq!(drain(pool, &ix).await.unwrap().written, 1);
    assert_eq!(count(pool, QUEUE).await, 0);
}

/// Plan 4g: queued again while a batch looks at it, a torrent stays queued. One deleted meanwhile is
/// left out.
#[tokio::test]
async fn a_change_during_a_batch_is_not_lost() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let ix = Data::new().index(pool).await;
    let one = listed(pool, anime(1, "[SubsPlease] Golden Kamuy - 02 (1080p)")).await;
    let name = "[SubsPlease] Golden Kamuy - 03 (1080p)";
    let gone = dht_torrent(pool, 2, name, &[(&format!("{name}.mkv"), 1)]).await;
    age(pool).await;
    queued(pool, &[one, gone]).await;
    let mut lock = pool.begin().await.unwrap();
    media_lock::lock(&mut lock).await.unwrap();
    let (r, ()) = tokio::join!(match_batch(pool, &ix, 10), async {
        db.until_someone_blocked().await;
        queued(pool, &[one]).await;
        let mut tx = pool.begin().await.unwrap();
        forget_dicts(&mut tx, &[gone]).await.unwrap();
        tx.commit().await.unwrap();
        lock.commit().await.unwrap();
    });
    assert_eq!(r.unwrap().unwrap().written, 1);
    assert_eq!(count(pool, QUEUE).await, 1);
    let r = match_batch(pool, &ix, 10).await.unwrap().unwrap();
    assert_eq!((r.matched, r.written), (1, 0));
    assert_eq!(count(pool, QUEUE).await, 0);
    assert_eq!(match_batch(pool, &ix, 10).await.unwrap(), None);
}

/// D110, in the follower and in the walk: what the database refuses is put off alone.
#[tokio::test]
async fn one_bad_torrent_does_not_stop_the_others() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let ix = Data::new().index(pool).await;
    pool.execute("ALTER TABLE media ADD CONSTRAINT media_poison CHECK (mal <> 52991)")
        .await
        .unwrap();
    let a = listed(pool, anime(1, "[SubsPlease] Golden Kamuy - 02 (1080p)")).await;
    let bad = listed(
        pool,
        anime(2, "[SubsPlease] Sousou no Frieren - 03 (1080p)"),
    )
    .await;
    let b = listed(pool, anime(3, "[SubsPlease] Jujutsu Kaisen - 01 (1080p)")).await;
    let film = listed(pool, torrent(4, 1, NOW, 4, "Film").cat(Category::Video)).await;
    queued(pool, &[film]).await;
    let r = drain(pool, &ix).await.unwrap();
    assert_eq!((r.scanned, r.written, r.put_off), (3, 2, 1));
    assert_eq!(cursor(pool).await, film);
    assert!(mal(pool, a).await.is_some() && mal(pool, b).await.is_some());
    let left: Vec<i64> =
        sqlx::query_scalar("SELECT torrent_id FROM enrich_retry WHERE matcher = 2")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(left, [bad]);

    pool.execute("DELETE FROM torrent_media").await.unwrap();
    let mut walk = Rematch::new(ix.clone());
    jobs(pool).run(&mut walk).await.unwrap();
    assert_eq!((walk.total.written, walk.total.put_off), (2, 1));

    pool.execute("ALTER TABLE media DROP CONSTRAINT media_poison")
        .await
        .unwrap();
    pool.execute("UPDATE enrich_retry SET due_at = now()")
        .await
        .unwrap();
    assert_eq!(drain(pool, &ix).await.unwrap().written, 1);
    assert_eq!(
        (mal(pool, bad).await, count(pool, QUEUE).await),
        (Some(52991), 0)
    );
}

/// A link by id goes when the torrent has no id any more; ids of a row are never moved to another.
#[tokio::test]
async fn links_and_ids_follow_their_source() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let ix = Data::new().index(pool).await;
    // Another row holds the AniList id of Frieren.
    pool.execute("INSERT INTO media (kind, anilist, title) VALUES ('anime', 552991, 'Other')")
        .await
        .unwrap();
    pool.execute("INSERT INTO media (kind, mal, title) VALUES ('anime', 52991, 'Old title')")
        .await
        .unwrap();
    let t = anime(1, "???").desc("https://myanimelist.net/anime/52991");
    let id = listed(pool, t).await;
    drain(pool, &ix).await.unwrap();
    assert_eq!(link(pool, id).await.unwrap().3, "desc_link");
    type Ids = (Option<i32>, Option<i32>, Option<i32>, String);
    let rows: Vec<Ids> = sqlx::query_as("SELECT mal, anilist, imdb, title FROM media ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            (None, Some(552_991), None, "Other".into()),
            (
                Some(52991),
                None,
                Some(22_248_376),
                "Sousou no Frieren".into()
            )
        ]
    );
    pool.execute("UPDATE listings SET description = ''")
        .await
        .unwrap();
    queued(pool, &[id]).await;
    assert_eq!(drain(pool, &ix).await.unwrap().removed, 1);
    assert_eq!(link(pool, id).await, None);
}

/// D46: both matchers on the same works at once. They meet at the media lock, no deadlock, one row per
/// work; and once both are done, looking again changes nothing.
#[tokio::test]
async fn both_matchers_at_once() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let ix = Data::new().index(pool).await;
    let cfg = EnrichConfig {
        imdb: None,
        refresh: Duration::from_secs(3600),
        fuzzy: false,
    };
    let works = [
        ("Jujutsu Kaisen", "tt12343534"),
        ("Golden Kamuy", "tt7999998"),
        ("Sousou no Frieren", "tt22248376"),
    ];
    let mut ids = Vec::new();
    for n in 1..=60u64 {
        let (title, imdb) = works[n as usize % 3];
        let mut t = anime(n, &format!("[Group] {title} - {:02} (1080p)", n % 12 + 1));
        t.p.external_ids.push(("imdb".into(), imdb.into()));
        ids.push(listing(pool, t).await.torrent_id);
    }
    age(pool).await;
    let mut lock = pool.begin().await.unwrap();
    media_lock::lock(&mut lock).await.unwrap();
    let both = "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'
                  AND application_name = (SELECT application_name FROM pg_stat_activity
                                          WHERE pid = pg_backend_pid())";
    let (a, b, ()) = tokio::join!(enrich::drain(pool, &cfg), drain(pool, &ix), async {
        while count(pool, both).await < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(count(pool, "SELECT count(*) FROM torrent_media").await, 0);
        lock.commit().await.unwrap();
    });
    assert_eq!((a.unwrap().unwrap().checked, b.unwrap().scanned), (60, 60));
    for round in 0..3 {
        queued(pool, &ids).await;
        let (a, b) = tokio::join!(enrich::drain(pool, &cfg), drain(pool, &ix));
        assert_eq!(a.unwrap().unwrap().checked, 60, "round {round}");
        assert_eq!(b.unwrap().scanned, 60, "round {round}");
    }
    assert_eq!(count(pool, "SELECT count(*) FROM torrent_media").await, 60);
    assert_eq!(
        count(
            pool,
            "SELECT count(*) - count(DISTINCT imdb) FROM media WHERE imdb IS NOT NULL"
        )
        .await,
        0
    );
    let before = versions(pool).await;
    queued(pool, &ids).await;
    enrich::drain(pool, &cfg).await.unwrap().unwrap();
    drain(pool, &ix).await.unwrap();
    assert_eq!(versions(pool).await, before, "they do not undo each other");
}
