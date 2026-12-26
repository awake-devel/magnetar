//! `magnetar_server::db::migrate`: index builds that were interrupted, and two starts at once.

use crate::common::*;

use magnetar_server::db::migrate::{SCHEMA, run_with, unfinished};
use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::{Connection, Executor, PgConnection, PgPool, SqlSafeStr};

const INDEX: i64 = 20_990_101_000_000;
const CREATE: &str =
    "-- no-transaction\nCREATE INDEX CONCURRENTLY demo_idx ON torrents (first_source);\n";

/// The schema plus a later file that builds an index on `torrents`.
fn with_index() -> Migrator {
    let mut all: Vec<Migration> = SCHEMA.iter().cloned().collect();
    all.push(Migration::new(
        INDEX,
        "demo".into(),
        MigrationType::Simple,
        CREATE.into_sql_str(),
        true,
    ));
    // As sqlx alone would do it, but without its lock, which other tests wait for.
    let mut m = Migrator::with_migrations(all);
    m.set_locking(false);
    m
}

async fn valid(pool: &PgPool) -> Option<bool> {
    sqlx::query_scalar(
        "SELECT i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
         WHERE c.relname = 'demo_idx' AND c.relnamespace = current_schema()::regnamespace",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn recorded(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = $1")
        .bind(INDEX)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Two torrents of the same source: a unique index on `first_source` cannot be completed.
async fn two_torrents(pool: &PgPool) {
    pool.execute(
        "INSERT INTO torrents (first_seen_at, first_source, infohash)
         VALUES (now(), 1, decode(repeat('01', 20), 'hex')),
                (now(), 1, decode(repeat('02', 20), 'hex'))",
    )
    .await
    .unwrap();
}

/// sqlx records such a file after it ran. A crash leaves the index without the record, and sqlx
/// alone then fails at every start.
#[tokio::test]
async fn an_interrupted_index_build_is_done_again() {
    let Some(db) = test_db().await else { return };
    let (pool, m) = (db.pool(), with_index());
    two_torrents(pool).await;
    let mut conn = pool.acquire().await.unwrap();
    // Crash during the build: an invalid index.
    conn.execute("CREATE UNIQUE INDEX CONCURRENTLY demo_idx ON torrents (first_source)")
        .await
        .unwrap_err();
    assert_eq!(valid(pool).await, Some(false));
    assert_eq!(unfinished(&mut conn).await.unwrap(), ["index demo_idx"]);
    let e = m.run(&mut *conn).await.unwrap_err().to_string();
    assert!(e.contains("already exists"), "{e}");
    run_with(&mut conn, &m).await.unwrap();
    assert_eq!((valid(pool).await, recorded(pool).await), (Some(true), 1));
    assert!(unfinished(&mut conn).await.unwrap().is_empty());

    // Crash between the build and the record: a valid index.
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = $1")
        .bind(INDEX)
        .execute(pool)
        .await
        .unwrap();
    let e = m.run(&mut *conn).await.unwrap_err().to_string();
    assert!(e.contains("already exists"), "{e}");
    run_with(&mut conn, &m).await.unwrap();
    assert_eq!((valid(pool).await, recorded(pool).await), (Some(true), 1));

    // Recorded: the next start leaves the index alone.
    let node = "SELECT relfilenode::bigint FROM pg_class WHERE oid = 'demo_idx'::regclass";
    let before: i64 = sqlx::query_scalar(node).fetch_one(pool).await.unwrap();
    run_with(&mut conn, &m).await.unwrap();
    let after: i64 = sqlx::query_scalar(node).fetch_one(pool).await.unwrap();
    assert_eq!(before, after);
}

/// An index of the same name in another schema of the search path is not ours to drop.
#[tokio::test]
async fn only_the_index_of_this_schema_is_dropped() {
    let Some(db) = test_db().await else { return };
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let mut conn = db.pool().acquire().await.unwrap();
    let ddl = format!(
        "CREATE SCHEMA {schema}_other; CREATE TABLE {schema}_other.t (a int);
         CREATE INDEX demo_idx ON {schema}_other.t (a);
         SET search_path = {schema}, {schema}_other, public"
    );
    conn.execute(sqlx::AssertSqlSafe(ddl)).await.unwrap();
    let done = run_with(&mut conn, &with_index()).await;
    let there: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(format!("{schema}_other.demo_idx"))
        .fetch_one(db.pool())
        .await
        .unwrap();
    let drop = format!("SET search_path = {schema}, public; DROP SCHEMA {schema}_other CASCADE");
    conn.execute(sqlx::AssertSqlSafe(drop)).await.unwrap();
    done.unwrap();
    assert!(there);
    assert_eq!(valid(db.pool()).await, Some(true));
}

async fn connection(db: &TestDb) -> (PgConnection, i32) {
    let mut c = PgConnection::connect(&db.scoped_url()).await.unwrap();
    let pid = backend_pid(&mut c).await;
    (c, pid)
}

/// The first start builds an index and waits for an open transaction, for longer than its lock
/// timeout. The second start neither drops that index nor waits in a way that ends in a deadlock.
#[tokio::test]
async fn two_starts_at_once() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    two_torrents(pool).await;
    // An open transaction with a snapshot, such as pg_dump holds.
    let mut dump = pool.begin().await.unwrap();
    dump.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .await
        .unwrap();
    dump.execute("SELECT count(*) FROM torrents").await.unwrap();

    let (mut first, first_pid) = connection(&db).await;
    first.execute("SET lock_timeout = '50ms'").await.unwrap();
    let first = tokio::spawn(async move {
        run_with(&mut first, &with_index()).await?;
        let timeout: String = sqlx::query_scalar("SELECT current_setting('lock_timeout')")
            .fetch_one(&mut first)
            .await?;
        Ok::<_, magnetar_server::db::migrate::Error>(timeout)
    });
    until_blocked(pool, first_pid).await;
    assert_eq!(valid(pool).await, Some(false), "being built");

    let (mut second, second_pid) = connection(&db).await;
    let second = tokio::spawn(async move { run_with(&mut second, &with_index()).await });
    // Several tries of the second for the lock: longer than the lock timeout of the first.
    let mut tries = std::collections::HashSet::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while tries.len() < 4 {
        assert!(
            std::time::Instant::now() < deadline,
            "it waits in the database"
        );
        let (query, at): (String, String) =
            sqlx::query_as("SELECT query, query_start::text FROM pg_stat_activity WHERE pid = $1")
                .bind(second_pid)
                .fetch_one(pool)
                .await
                .unwrap();
        if query.contains("advisory_lock") {
            tries.insert(at);
        }
        assert!(!first.is_finished() && !second.is_finished());
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(valid(pool).await, Some(false), "still the one of the first");
    dump.commit().await.unwrap();
    assert_eq!(first.await.unwrap().unwrap(), "50ms");
    second.await.unwrap().unwrap();
    assert_eq!((valid(pool).await, recorded(pool).await), (Some(true), 1));
}
