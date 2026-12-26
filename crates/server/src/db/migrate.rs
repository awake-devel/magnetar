//! Bringing the database to the schema of this program: `guard`, then the drop of half-built
//! indexes, then sqlx (docs/SCHEMA.md, "Adding a migration").

use std::collections::HashSet;
use std::time::Duration;

use sqlx::migrate::{MigrateError, Migration, Migrator};
use sqlx::{AssertSqlSafe, PgConnection};

use super::guard::{self, Refusal};

pub static SCHEMA: Migrator = sqlx::migrate!("./migrations");

/// Pause between two tries for the lock.
const LOCK_PAUSE: Duration = Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error("migrate: {0}")]
    Migrate(#[from] MigrateError),
    #[error("migrate: {0}")]
    Db(#[from] sqlx::Error),
    #[error("migrate: {0} is not one CREATE INDEX CONCURRENTLY name ON ...")]
    NoIndexName(i64),
}

/// Migrate to [`SCHEMA`]. `conn` is a maintenance connection ([`super::pools::maintenance`]).
pub async fn run(conn: &mut PgConnection) -> Result<(), Error> {
    run_with(conn, &SCHEMA).await
}

/// Migrate to any list of migrations (tests).
pub async fn run_with(conn: &mut PgConnection, migrator: &Migrator) -> Result<(), Error> {
    lock(conn).await?;
    let done = migrate(conn, migrator).await;
    let unlocked = sqlx::query(AssertSqlSafe(format!(
        "SELECT pg_advisory_unlock({LOCK_KEY})"
    )))
    .execute(&mut *conn)
    .await;
    done?;
    unlocked?;
    Ok(())
}

/// One key per schema, so that the schemas of parallel tests do not wait for each other.
const LOCK_KEY: &str = "hashtextextended('magnetar.migrate.' || current_schema(), 0)";

/// One process migrates at a time; another would drop the index this one is building. Tried again
/// and again instead of waited for: a statement that waits holds a snapshot, and `CREATE INDEX
/// CONCURRENTLY` waits for every older snapshot, so the two would deadlock. This is also why sqlx's
/// own lock is off.
async fn lock(conn: &mut PgConnection) -> sqlx::Result<()> {
    let mut told = false;
    while !sqlx::query_scalar::<_, bool>(AssertSqlSafe(format!(
        "SELECT pg_try_advisory_lock({LOCK_KEY})"
    )))
    .fetch_one(&mut *conn)
    .await?
    {
        if !told {
            tracing::info!("another process is migrating this database: waiting for it");
            told = true;
        }
        tokio::time::sleep(LOCK_PAUSE).await;
    }
    Ok(())
}

async fn migrate(conn: &mut PgConnection, migrator: &Migrator) -> Result<(), Error> {
    guard::check(conn, migrator).await??;
    let applied = applied(conn).await?;
    let all: Vec<Migration> = migrator.iter().cloned().collect();
    let mut runner = Migrator::with_migrations(all.clone());
    runner.set_locking(false);
    // One at a time; `run_direct`, because the future of `run_to` is not `Send`.
    for m in all.iter().filter(|m| !applied.contains(&m.version)) {
        if !m.no_tx {
            runner.run_direct(Some(m.version), conn, false).await?;
            continue;
        }
        let index = concurrent_index(m.sql.as_str()).ok_or(Error::NoIndexName(m.version))?;
        // Building waits for every open transaction, for example a backup, and holds up neither
        // reads nor writes meanwhile. With a lock timeout it would fail and start all over.
        let timeout: String = sqlx::query_scalar("SELECT current_setting('lock_timeout')")
            .fetch_one(&mut *conn)
            .await?;
        set_lock_timeout(conn, "0").await?;
        drop_leftover(conn, index).await?;
        tracing::info!("building index {index}");
        runner.run_direct(Some(m.version), conn, false).await?;
        set_lock_timeout(conn, &timeout).await?;
    }
    // Checks the recorded files, also when none was pending.
    runner.run_direct(None, conn, false).await?;
    for name in unfinished(conn).await? {
        tracing::warn!("{name} was never finished: drop it, or validate the constraint");
    }
    Ok(())
}

async fn set_lock_timeout(conn: &mut PgConnection, value: &str) -> sqlx::Result<()> {
    sqlx::query("SELECT set_config('lock_timeout', $1, false)")
        .bind(value)
        .execute(conn)
        .await?;
    Ok(())
}

/// Versions already recorded.
async fn applied(conn: &mut PgConnection) -> sqlx::Result<HashSet<i64>> {
    let made: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_class WHERE relnamespace = current_schema()::regnamespace
                        AND relname = '_sqlx_migrations')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !made {
        return Ok(HashSet::new());
    }
    let versions: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
        .fetch_all(conn)
        .await?;
    Ok(versions.into_iter().collect())
}

/// Migrations of [`SCHEMA`] that this database does not have yet.
pub async fn pending(conn: &mut PgConnection) -> sqlx::Result<usize> {
    let applied = applied(conn).await?;
    let missing = SCHEMA.iter().filter(|m| !applied.contains(&m.version));
    Ok(missing.count())
}

/// The index name in a `-- no-transaction` file: `CREATE [UNIQUE] INDEX CONCURRENTLY name ON ...`.
pub fn concurrent_index(sql: &str) -> Option<&str> {
    let mut words = sql
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .flat_map(str::split_whitespace);
    let mut word = words.next()?;
    for want in ["CREATE", "UNIQUE", "INDEX", "CONCURRENTLY"] {
        if word.eq_ignore_ascii_case(want) {
            word = words.next()?;
        } else if want != "UNIQUE" {
            return None;
        }
    }
    let name = word;
    let plain = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    (plain && words.next()?.eq_ignore_ascii_case("ON")).then_some(name)
}

/// sqlx records a `-- no-transaction` file only after it ran, so a crash leaves the index without the
/// record: invalid, or complete. Either way the next start would fail with "already exists".
async fn drop_leftover(conn: &mut PgConnection, index: &str) -> sqlx::Result<()> {
    let found: Option<(String, bool)> = sqlx::query_as(
        "SELECT format('%I.%I', current_schema(), c.relname), i.indisvalid
         FROM pg_class c JOIN pg_index i ON i.indexrelid = c.oid
         WHERE c.relnamespace = current_schema()::regnamespace AND c.relname = $1",
    )
    .bind(index)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((name, valid)) = found {
        let state = if valid { "complete" } else { "half-built" };
        tracing::warn!("index {index} was left {state} by an interrupted start: building it again");
        sqlx::raw_sql(AssertSqlSafe(format!(
            "DROP INDEX CONCURRENTLY IF EXISTS {name}"
        )))
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// Invalid indexes and constraints never validated (rule R14). Only reported: nobody knows where
/// they come from.
pub async fn unfinished(conn: &mut PgConnection) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT 'constraint ' || conname FROM pg_constraint
         WHERE connamespace = current_schema()::regnamespace AND NOT convalidated
         UNION ALL
         SELECT 'index ' || c.relname FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
         WHERE c.relnamespace = current_schema()::regnamespace AND NOT i.indisvalid
         ORDER BY 1",
    )
    .fetch_all(conn)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_name_of_a_no_transaction_file() {
        let name = |sql| concurrent_index(sql);
        assert_eq!(
            name("-- no-transaction\n-- why\nCREATE INDEX CONCURRENTLY a_b_idx\n  ON a (b);\n"),
            Some("a_b_idx")
        );
        assert_eq!(
            name("-- no-transaction\ncreate unique index concurrently a_key on a (b);"),
            Some("a_key")
        );
        for bad in [
            "CREATE INDEX a_b_idx ON a (b);",
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS a_b_idx ON a (b);",
            "CREATE INDEX CONCURRENTLY ON a (b);",
            "CREATE INDEX CONCURRENTLY \"a\" ON a (b);",
            "VACUUM a;",
            "",
        ] {
            assert_eq!(name(bad), None, "{bad}");
        }
    }
}
