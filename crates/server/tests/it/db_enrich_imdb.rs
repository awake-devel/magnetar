//! `magnetar_server::db::enrich_imdb` (`common::test_db`): imports of small gzip
//! files, never a download.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::common::*;
use crate::schema_rules::violations;

use magnetar_server::db::enrich_imdb::{
    FUZZY, FUZZY_SETTINGS, candidates, fuzzy_candidates, import, imported_at, refresh,
    resolve_title,
};
use magnetar_server::enrich::imdb::{self, ImdbConfig};
use magnetar_server::media_lock;
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection, PgPool};

const BASICS: &str = "tconst\ttitleType\tprimaryTitle\toriginalTitle\tisAdult\tstartYear\tendYear\truntimeMinutes\tgenres
tt0133093\tmovie\tThe Matrix\tThe Matrix\t0\t1999\t\\N\t136\tAction,Sci-Fi
tt0234215\tmovie\tThe Matrix Reloaded\tThe Matrix Reloaded\t0\t2003\t\\N\t138\tAction,Sci-Fi
tt0116282\tmovie\tFargo\tFargo\t0\t1996\t\\N\t98\tCrime,Drama,Thriller
tt2802850\ttvSeries\tFargo\tFargo\t0\t2014\t\\N\t53\tCrime,Drama,Thriller
tt3593662\ttvEpisode\tThe Crocodile's Dilemma\tThe Crocodile's Dilemma\t0\t2014\t\\N\t68\tCrime
tt0087182\tmovie\tDune\tDune\t0\t1984\t\\N\t137\tAction,Adventure
tt1160419\tmovie\tDune: Part One\tDune\t0\t2021\t\\N\t155\tAction,Adventure
tt0211915\tmovie\tAmélie\tLe fabuleux destin d'Amélie Poulain\t0\t2001\t\\N\t122\tComedy,Romance
tt9999991\tmovie\tAdult Thing\tAdult Thing\t1\t2020\t\\N\t80\tAdult
tt9999992\tshort\tShort Thing\tShort Thing\t0\t2020\t\\N\t5\tShort
tt0000001\tvideoGame\tThe Matrix\tThe Matrix\t0\t1999\t\\N\t\\N\t\\N
";
const RATINGS: &str = "tconst\taverageRating\tnumVotes
tt0133093\t8.7\t2100000
tt0234215\t7.2\t650000
tt0116282\t8.1\t720000
tt2802850\t8.9\t420000
tt0087182\t6.3\t190000
tt1160419\t8.0\t900000
tt0211915\t8.3\t800000
";
const EPISODES: &str = "tconst\tparentTconst\tseasonNumber\tepisodeNumber
tt3593662\ttt2802850\t1\t1
tt0000002\ttt0116282\t1\t1
";
const AKAS: &str = "titleId\tordering\ttitle\tregion\tlanguage\ttypes\tattributes\tisOriginalTitle
tt0133093\t1\tMatrix\tFR\t\\N\t\\N\t\\N\t0
tt0133093\t2\tThe Matrix\tUS\t\\N\t\\N\t\\N\t0
";

fn gz(dir: &Path, name: &str, body: &str) {
    let f = std::fs::File::create(dir.join(format!("{name}.tsv.gz"))).unwrap();
    let mut e = flate2::write::GzEncoder::new(f, flate2::Compression::fast());
    e.write_all(body.as_bytes()).unwrap();
    e.finish().unwrap();
}

/// The four files in a directory of their own, removed at the end. Nothing listens on the port they
/// would be downloaded from.
pub struct Files {
    pub cfg: ImdbConfig,
}

impl Files {
    pub fn new() -> Self {
        let dir: PathBuf =
            std::env::temp_dir().join(format!("magnetar-imdb-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        gz(&dir, imdb::BASICS, BASICS);
        gz(&dir, imdb::RATINGS, RATINGS);
        gz(&dir, imdb::EPISODE, EPISODES);
        gz(&dir, imdb::AKAS, AKAS);
        Self {
            cfg: ImdbConfig {
                dir,
                akas: false,
                base_url: "http://127.0.0.1:9".into(),
                min_titles: 1,
            },
        }
    }

    /// Another title.basics: `lines` after the usual ones.
    pub fn add_titles(&self, lines: &str) {
        gz(&self.cfg.dir, imdb::BASICS, &format!("{BASICS}{lines}"));
    }

    /// The version of a file without `Last-Modified` is its time.
    pub fn set_version(&self, name: &str, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(self.cfg.path(name))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    }

    pub fn versions(&self) -> Vec<imdb::Fetched> {
        self.cfg
            .datasets()
            .into_iter()
            .map(|name| imdb::Fetched {
                name: name.into(),
                version: "Sun, 25 Oct 2026 00:36:16 GMT".into(),
                bytes: 1,
                downloaded: false,
            })
            .collect()
    }

    pub async fn import(&self, db: &TestDb) -> anyhow::Result<imdb::ImportReport> {
        import(&db.scoped_url(), &self.cfg, &self.versions()).await
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.cfg.dir);
    }
}

async fn ready(pool: &PgPool) -> bool {
    imported_at(&mut pool.acquire().await.unwrap())
        .await
        .unwrap()
        .is_some()
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// Everything the catalogue says about the `imdb_*` tables, one line per object.
async fn catalogue(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "WITH t AS (SELECT c.* FROM pg_class c WHERE relnamespace = current_schema()::regnamespace
                      AND relname LIKE 'imdb%' AND relkind = 'r')
         SELECT concat_ws(' | ', 'table', relname, relpersistence, reloptions::text,
                          obj_description(oid, 'pg_class')) FROM t
         UNION ALL
         SELECT concat_ws(' | ', 'column', t.relname, a.attnum, a.attname,
                          format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attstorage,
                          a.attcompression, l.collname, pg_get_expr(d.adbin, d.adrelid),
                          col_description(t.oid, a.attnum))
         FROM t JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped
         LEFT JOIN pg_attrdef d ON d.adrelid = t.oid AND d.adnum = a.attnum
         LEFT JOIN pg_collation l ON l.oid = a.attcollation
         UNION ALL
         SELECT concat_ws(' | ', 'constraint', t.relname, k.conname, pg_get_constraintdef(k.oid),
                          k.convalidated)
         FROM t JOIN pg_constraint k ON k.conrelid = t.oid
         UNION ALL
         SELECT concat_ws(' | ', 'index', t.relname, c.relname,
                          replace(pg_get_indexdef(c.oid), current_schema() || '.', ''),
                          i.indisvalid, obj_description(c.oid, 'pg_class'))
         FROM t JOIN pg_index i ON i.indrelid = t.oid JOIN pg_class c ON c.oid = i.indexrelid
         ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Plan 4g: the catalogue checks pass after an import, and nothing about the tables has changed but
/// their rows (OPS-6: they are logged).
#[tokio::test]
async fn an_import_replaces_the_rows_and_nothing_else() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut f = Files::new();
    let before = catalogue(pool).await;
    assert!(before.len() > 30, "{before:#?}");
    assert!(!ready(pool).await);

    for akas in [false, true] {
        f.cfg.akas = akas;
        let r = f.import(&db).await.unwrap();
        assert_eq!((r.titles, r.episodes, r.akas), (7, 1, u64::from(akas)));
        assert!(r.names >= 8 && r.db_bytes > 0, "{r:?}");
        assert!(ready(pool).await);
        assert_eq!(violations(pool).await, []);
        assert_eq!(catalogue(pool).await, before);
        assert_eq!(
            count(pool, "SELECT count(*) FROM imdb_datasets").await,
            if akas { 4 } else { 3 }
        );
    }
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, rows FROM imdb_datasets ORDER BY name")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            (imdb::AKAS.into(), 1),
            (imdb::BASICS.into(), 7),
            (imdb::EPISODE.into(), 1),
            (imdb::RATINGS.into(), 0)
        ]
    );
}

#[tokio::test]
async fn titles_are_found_by_name_by_likeness_and_by_number() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut f = Files::new();
    f.cfg.akas = true;
    f.import(&db).await.unwrap();
    let key = |s: &str| s.to_string();

    let c = candidates(pool, &[key("fargo"), key("matrix"), key("nothing")])
        .await
        .unwrap();
    let mut fargo: Vec<u32> = c["fargo"].iter().map(|c| c.id).collect();
    fargo.sort_unstable();
    assert_eq!(fargo, [116_282, 2_802_850]);
    assert_eq!(c["matrix"][0].id, 133_093, "an aka");
    assert_eq!(c.len(), 2);

    let c = fuzzy_candidates(
        pool,
        &[key("matrix reloadd"), key("fargoo"), key("fargoo")],
        0.5,
    )
    .await
    .unwrap();
    assert_eq!(c["matrix reloadd"][0].0.id, 234_215);
    assert_eq!(c["fargoo"].len(), 2);
    let sims: Vec<f32> = c["matrix reloadd"].iter().map(|c| c.1).collect();
    assert!(sims.is_sorted_by(|a, b| a >= b), "{sims:?}");

    let mut conn = pool.acquire().await.unwrap();
    let (film, s, e) = resolve_title(&mut conn, 211_915).await.unwrap().unwrap();
    assert_eq!(
        (film.title.as_str(), film.original_title.as_deref(), s, e),
        (
            "Amélie",
            Some("Le fabuleux destin d'Amélie Poulain"),
            None,
            None
        )
    );
    assert_eq!((film.year, film.runtime_min), (Some(2001), Some(122)));
    assert_eq!(film.genres, ["Comedy", "Romance"]);
    assert_eq!((film.rating, film.votes), (Some(8.3), 800_000));
    let (series, s, e) = resolve_title(&mut conn, 3_593_662).await.unwrap().unwrap();
    assert_eq!((series.id, s, e), (2_802_850, Some(1), Some(1)));
    // The episode of a film is not kept, and an unknown number is nothing.
    assert!(resolve_title(&mut conn, 2).await.unwrap().is_none());
    assert!(resolve_title(&mut conn, i32::MAX).await.unwrap().is_none());
}

/// The likeness search takes its titles by primary key: reading them all for each name costs seconds
/// per batch on the real tables.
#[tokio::test]
async fn likeness_does_not_read_every_title() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    pool.execute(
        "INSERT INTO imdb_titles (id, title_type, title)
             SELECT i, 1, 'Title ' || i FROM generate_series(1, 20000) i;
         INSERT INTO imdb_names SELECT id, 1, md5(id::text) FROM imdb_titles;
         ANALYZE imdb_titles, imdb_names",
    )
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let plan = async |tx: &mut PgConnection| -> String {
        let lines: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!("EXPLAIN {FUZZY}")))
            .bind(vec!["some name", "another name"])
            .fetch_all(tx)
            .await
            .unwrap();
        lines.join("\n")
    };
    let all = "Seq Scan on imdb_titles";
    let was = plan(&mut tx).await;
    assert!(was.contains(all), "the settings are not needed: {was}");
    sqlx::query(FUZZY_SETTINGS)
        .bind("0.6")
        .execute(&mut *tx)
        .await
        .unwrap();
    let now = plan(&mut tx).await;
    assert!(
        now.contains("imdb_titles_pkey") && !now.contains(all),
        "{now}"
    );
}

/// Rows of `media` get the fields of the new dataset where they differ; the rows of the anime matcher
/// are left alone, and an equal row is not written.
#[tokio::test]
async fn an_import_refreshes_the_titles_in_use() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    pool.execute(
        "INSERT INTO media (kind, imdb, mal, title, updated_at) VALUES
             ('movie', 133093, NULL, 'from a torrent', 'epoch'),
             ('movie', 2802850, NULL, 'a series after all', 'epoch'),
             ('anime', 234215, 5, 'the anime matcher''s', 'epoch'),
             ('anime', 116282, NULL, 'no anime id yet', 'epoch'),
             ('movie', 77, NULL, 'not in the dataset', 'epoch')",
    )
    .await
    .unwrap();
    let f = Files::new();
    assert_eq!(f.import(&db).await.unwrap().media_refreshed, 3);
    let rows: Vec<(i32, String, String, Option<i32>, bool)> = sqlx::query_as(
        "SELECT imdb, kind, title, votes, updated_at > 'epoch' FROM media ORDER BY imdb",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let row = |i, k: &str, t: &str, v, w| (i, k.to_string(), t.to_string(), v, w);
    assert_eq!(
        rows,
        [
            row(77, "movie", "not in the dataset", None, false),
            row(116_282, "anime", "Fargo", Some(720_000), true),
            row(133_093, "movie", "The Matrix", Some(2_100_000), true),
            row(234_215, "anime", "the anime matcher's", None, false),
            row(2_802_850, "series", "Fargo", Some(420_000), true),
        ]
    );
    assert_eq!(f.import(&db).await.unwrap().media_refreshed, 0);
}

/// Whatever goes wrong, the old dataset stays and no staging table does.
#[tokio::test]
async fn a_failed_import_changes_nothing() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut f = Files::new();
    f.import(&db).await.unwrap();
    let before = catalogue(pool).await;
    let at = "SELECT extract(epoch FROM max(imported_at))::bigint + count(*) FROM imdb_datasets";
    let stamp = count(pool, at).await;

    f.cfg.min_titles = 8;
    let e = f.import(&db).await.unwrap_err();
    assert!(format!("{e:#}").contains("only 7 titles"), "{e:#}");
    f.cfg.min_titles = 1;

    // The database refuses a row: the error is its own, not that of the thread it stopped.
    f.add_titles("tt0000009\tmovie\tToo Late\tToo Late\t0\t99999\t\\N\t1\tDrama\n");
    let e = f.import(&db).await.unwrap_err();
    assert!(format!("{e:#}").contains("smallint"), "{e:#}");

    std::fs::remove_file(f.cfg.path(imdb::EPISODE)).unwrap();
    f.add_titles("");
    let e = f.import(&db).await.unwrap_err();
    assert!(format!("{e:#}").contains("title.episode"), "{e:#}");

    assert_eq!(catalogue(pool).await, before);
    assert_eq!(count(pool, "SELECT count(*) FROM imdb_titles").await, 7);
    assert_eq!(count(pool, at).await, stamp);
}

#[tokio::test]
async fn two_imports_do_not_run_at_once() {
    let Some(db) = test_db().await else { return };
    let f = Files::new();
    let mut other = PgConnection::connect(&db.scoped_url()).await.unwrap();
    // As the module takes it.
    let sql = "SELECT pg_try_advisory_lock(x'696d6462'::int, 'imdb_datasets'::regclass::oid::int4)";
    assert!(
        sqlx::query_scalar::<_, bool>(sql)
            .fetch_one(&mut other)
            .await
            .unwrap()
    );
    let e = f.import(&db).await.unwrap_err();
    assert!(format!("{e:#}").contains("another IMDb import"), "{e:#}");
    other.close().await.unwrap();
    f.import(&db).await.unwrap();
    f.import(&db).await.unwrap();
}

/// The swap queues behind a batch of links (media lock) and behind a reader of the tables. A reader
/// that takes longer than the lock timeout costs another try, not the import.
#[tokio::test]
async fn the_swap_waits_for_links_and_for_readers() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    f.import(&db).await.unwrap();

    let mut links = pool.begin().await.unwrap();
    media_lock::lock(&mut links).await.unwrap();
    let (r, ()) = tokio::join!(f.import(&db), async {
        db.until_someone_blocked().await;
        // The old dataset is still there to read.
        let c = candidates(pool, &["dune".into()]).await.unwrap();
        assert_eq!(c["dune"].len(), 2);
        assert!(
            resolve_title(&mut links, 133_093).await.unwrap().is_some(),
            "a batch that holds the lock reads the tables"
        );
        links.commit().await.unwrap();
    });
    r.unwrap();

    let blocked = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_locks l WHERE NOT granted
                              AND relation = 'imdb_names'::regclass)",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let mut reader = pool.begin().await.unwrap();
    reader
        .execute("SELECT count(*) FROM imdb_names")
        .await
        .unwrap();
    let (r, ()) = tokio::join!(f.import(&db), async {
        for want in [true, false, true] {
            let t = std::time::Instant::now();
            while blocked().await != want {
                assert!(t.elapsed().as_secs() < 30, "never {want}");
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
        reader.commit().await.unwrap();
    });
    r.unwrap();
    assert_eq!(violations(pool).await, []);
}

/// OPS-6: unchanged files are imported again when the tables are empty, and only then.
#[tokio::test]
async fn a_refresh_imports_what_changed_or_is_missing() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let url = db.scoped_url();
    let mut f = Files::new();
    for name in f.cfg.datasets() {
        f.set_version(name, 1_700_000_000);
    }
    let go = async |f: &Files, force| refresh(pool, &url, &f.cfg, force).await.unwrap().is_some();
    assert!(go(&f, false).await, "never imported");
    assert!(!go(&f, false).await, "the same files");
    assert!(go(&f, true).await, "asked for");

    pool.execute("TRUNCATE imdb_titles, imdb_names, imdb_episodes")
        .await
        .unwrap();
    assert!(!ready(pool).await);
    assert!(go(&f, false).await, "the tables are empty");
    assert!(ready(pool).await);

    f.set_version(imdb::RATINGS, 1_700_000_001);
    assert!(go(&f, false).await, "one file changed");
    f.cfg.akas = true;
    assert!(go(&f, false).await, "akas on");
    f.cfg.akas = false;
    assert!(go(&f, false).await, "akas off");
    assert!(!go(&f, false).await);

    std::fs::remove_file(f.cfg.path(imdb::BASICS)).unwrap();
    let e = refresh(pool, &url, &f.cfg, false).await.unwrap_err();
    assert!(format!("{e:#}").contains("no local copy"), "{e:#}");
    assert!(ready(pool).await);
}
