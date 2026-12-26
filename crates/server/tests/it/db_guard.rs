//! `magnetar_server::db::guard`: a database it cannot use is refused with one message, untouched.
//! (Postgres before 18: a unit test in the module, no such server is at hand here.)

use crate::common::*;

use magnetar_server::db::guard::{Refusal, old_index_without_import};
use magnetar_server::db::migrate::{self, Error, SCHEMA};
use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::{Executor, PgPool, Row, SqlSafeStr};

/// The first migration of Magnetar 2026, and one of its later ones.
const FIRST_2026: i64 = 20_261_025_000_000;
const LATER_2026: i64 = 20_261_205_000_000;

/// The list of migrations of a program of 2026, as far as sqlx looks at it: the versions.
fn program_of_2026() -> Migrator {
    let file = |version, sql: &'static str| {
        Migration::new(
            version,
            "old".into(),
            MigrationType::Simple,
            sql.into_sql_str(),
            false,
        )
    };
    Migrator::with_migrations(vec![
        file(
            FIRST_2026,
            "CREATE TABLE torrents (infohash text PRIMARY KEY, title text)",
        ),
        file(
            LATER_2026,
            "CREATE TABLE meta (key text PRIMARY KEY, value bigint)",
        ),
    ])
}

/// Every relation with its storage and row version, every function, and every row of every table.
async fn contents(pool: &PgPool) -> Vec<String> {
    let mut all: Vec<String> = sqlx::query_scalar(
        "SELECT format('%s %s %s %s', relname, relkind, relfilenode, xmin) FROM pg_class
         WHERE relnamespace = current_schema()::regnamespace
         UNION ALL
         SELECT format('%s %s', proname, xmin) FROM pg_proc
         WHERE pronamespace = current_schema()::regnamespace ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables
         WHERE schemaname = current_schema() ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    for t in tables {
        let row = pool
            .fetch_one(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "SELECT count(*)::text || coalesce(md5(string_agg(r::text, '|' ORDER BY r::text)), '')
                 FROM {t} r"
            ))))
            .await
            .unwrap();
        all.push(format!("{t} {}", row.get::<String, _>(0)));
    }
    all
}

/// Run sqlx alone, which must fail. It then keeps its lock, which other tests wait for: the
/// connection is closed.
async fn sqlx_fails(pool: &PgPool, m: &Migrator) -> String {
    let mut conn = pool.acquire().await.unwrap();
    let e = m.run(&mut *conn).await.unwrap_err();
    conn.close().await.unwrap();
    e.to_string()
}

/// Migrating is refused, says `message`, and leaves everything as it was.
async fn refused(db: &TestDb, refusal: Refusal, message: &str) {
    let before = contents(db.pool()).await;
    let mut conn = db.pool().acquire().await.unwrap();
    let e = migrate::run(&mut conn).await.unwrap_err();
    assert!(matches!(&e, Error::Refused(r) if *r == refusal), "{e:?}");
    assert_eq!(e.to_string(), message);
    drop(conn);
    assert_eq!(contents(db.pool()).await, before);
}

#[tokio::test]
async fn a_database_of_2026() {
    // What such a database has: tables with rows, and the versions sqlx recorded.
    let Some(db) = bare_db().await else { return };
    let mut conn = db.pool().acquire().await.unwrap();
    program_of_2026().run(&mut *conn).await.unwrap();
    drop(conn);
    db.pool()
        .execute("INSERT INTO torrents VALUES ('03', 'kept')")
        .await
        .unwrap();
    let message = "This database was made by Magnetar 2026 and cannot be upgraded. Nothing was \
                   changed. Create a new empty database, then copy the torrents with \
                   \"magnetar-server import --from <old url>\". See docs/SCHEMA.md.";
    refused(&db, Refusal::Magnetar2026, message).await;
    // One that stopped at the first migration is just as old.
    let later = sqlx::query("DELETE FROM _sqlx_migrations WHERE version > $1")
        .bind(FIRST_2026)
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(later.rows_affected(), 1);
    refused(&db, Refusal::Magnetar2026, message).await;
}

#[tokio::test]
async fn a_database_of_something_else() {
    let Some(db) = bare_db().await else { return };
    let message = "This database is not empty and was not made by Magnetar. Nothing was changed.";
    db.pool()
        .execute("CREATE TABLE invoices (id int); INSERT INTO invoices VALUES (1)")
        .await
        .unwrap();
    refused(&db, Refusal::NotMagnetar, message).await;
    // The baseline itself is the second lock.
    let e = sqlx_fails(db.pool(), &SCHEMA).await;
    assert!(e.contains("already holds tables"), "{e}");
    // That attempt left an empty _sqlx_migrations, which does not make the database ours.
    refused(&db, Refusal::NotMagnetar, message).await;
}

#[tokio::test]
async fn a_database_of_a_newer_program() {
    let Some(db) = test_db().await else { return };
    db.pool()
        .execute(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (20990101000000, 'x', true, '', 0), (20990201000000, 'y', true, '', 0)",
        )
        .await
        .unwrap();
    refused(
        &db,
        Refusal::Newer(20_990_201_000_000),
        "This database was made by a newer Magnetar (20990201000000). Update the program.",
    )
    .await;
}

/// What is not refused: an empty schema, one where the first start failed before the baseline was
/// in, and one that is up to date.
#[tokio::test]
async fn an_empty_or_current_database_is_accepted() {
    let Some(db) = bare_db().await else { return };
    let mut conn = db.pool().acquire().await.unwrap();
    // sqlx makes its table first, in a transaction of its own.
    sqlx::migrate::Migrate::ensure_migrations_table(&mut *conn, "_sqlx_migrations")
        .await
        .unwrap();
    migrate::run(&mut conn).await.unwrap();
    let before = contents(db.pool()).await;
    migrate::run(&mut conn).await.unwrap();
    assert_eq!(contents(db.pool()).await, before);
}

/// An image of 2026 started on the new database stops too.
#[tokio::test]
async fn the_old_program_does_not_touch_a_new_database() {
    let Some(db) = test_db().await else { return };
    let before = contents(db.pool()).await;
    let e = sqlx_fails(db.pool(), &program_of_2026()).await;
    assert!(e.contains("20270101000000"), "{e}");
    assert_eq!(contents(db.pool()).await, before);
}

/// Updated without copying: the new database is empty, the index of 2026 lies beside the new one.
#[tokio::test]
async fn an_old_index_without_an_import_is_noticed() {
    let Some(db) = test_db().await else { return };
    let dir = std::env::temp_dir().join(format!("magnetar-old-ix-{:016x}", rand::random::<u64>()));
    let old = dir.join("search-index");
    let mut conn = db.pool().acquire().await.unwrap();
    std::fs::create_dir_all(dir.join("search-index-v2")).unwrap();
    let new_user = old_index_without_import(&mut conn, &dir).await.unwrap();
    std::fs::create_dir_all(&old).unwrap();
    let forgot = old_index_without_import(&mut conn, &dir).await.unwrap();
    sqlx::query("INSERT INTO jobs (name, version, finished_at) VALUES ('import', 1, now())")
        .execute(&mut *conn)
        .await
        .unwrap();
    let imported = old_index_without_import(&mut conn, &dir).await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!((new_user, forgot, imported), (None, Some(old), None));
}
