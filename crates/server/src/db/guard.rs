//! What the server checks before it migrates, and before it writes (docs/SCHEMA.md, "Old databases").
//! It only reads.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use sqlx::migrate::Migrator;
use sqlx::{Connection, PgConnection};

/// First version of this schema: an older one is a database of 2026.
pub const BASELINE: i64 = 20_270_101_000_000;
/// First Postgres that has what the schema uses (`old` and `new` in `RETURNING`).
const MIN_POSTGRES: i32 = 180_000;
/// Exit code of a refusal: starting again changes nothing.
pub const REFUSED_EXIT: i32 = 2;

/// Why this database is not touched.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error(
        "This database was made by Magnetar 2026 and cannot be upgraded. Nothing was changed. \
         Create a new empty database, then copy the torrents with \
         \"magnetar-server import --from <old url>\". See docs/SCHEMA.md."
    )]
    Magnetar2026,
    #[error("This database is not empty and was not made by Magnetar. Nothing was changed.")]
    NotMagnetar,
    #[error("This database was made by a newer Magnetar ({0}). Update the program.")]
    Newer(i64),
    #[error("Postgres 18 or later is needed, this is {0}.")]
    OldPostgres(String),
    #[error(
        "An import into this database is not finished: torrents are missing. Run the same \
         \"magnetar-server import\" command again until it is complete, or use a new empty database."
    )]
    HalfImported,
}

/// What the decision needs to know.
#[derive(Clone, Debug, Default)]
struct Facts {
    version_num: i32,
    version: String,
    /// Tables of the current schema besides `_sqlx_migrations`.
    tables: i64,
    /// Versions in `_sqlx_migrations`; empty as well when there is no such table.
    applied: BTreeSet<i64>,
}

/// Ok when the database is empty or was made by this schema.
pub async fn check(conn: &mut PgConnection, known: &Migrator) -> sqlx::Result<Result<(), Refusal>> {
    let facts = read(conn).await?;
    Ok(decide(&facts, |v| known.version_exists(v)))
}

/// The last migration of a database made by Magnetar 2026. None: it is something else.
pub async fn version_of_2026(conn: &mut PgConnection) -> sqlx::Result<Option<i64>> {
    let facts = read(conn).await?;
    Ok(facts.applied.last().copied().filter(|v| *v < BASELINE))
}

/// Ok unless an import into this database was stopped half way or still runs. A torrent that
/// something else stores in one makes it impossible to finish
/// ([`Refusal::Foreign`](super::import::Refusal::Foreign)), so whatever writes asks this first.
pub async fn import_finished(conn: &mut PgConnection) -> sqlx::Result<Result<(), Refusal>> {
    let made: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_class WHERE relnamespace = current_schema()::regnamespace
                        AND relname = 'jobs')",
    )
    .fetch_one(&mut *conn)
    .await?;
    let half: bool = made
        && sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM jobs WHERE name = $1 AND finished_at IS NULL)",
        )
        .bind(super::import::WHOLE)
        .fetch_one(conn)
        .await?;
    Ok(if half {
        Err(Refusal::HalfImported)
    } else {
        Ok(())
    })
}

/// The search index of 2026 in `state_dir`, when nothing was ever imported here: the owner may have
/// updated without copying the old database, and wonder where everything went.
pub async fn old_index_without_import(
    conn: &mut PgConnection,
    state_dir: &Path,
) -> sqlx::Result<Option<PathBuf>> {
    let index = state_dir.join("search-index");
    if !index.is_dir() {
        return Ok(None);
    }
    let imported: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM jobs WHERE name = $1)")
        .bind(super::import::WHOLE)
        .fetch_one(conn)
        .await?;
    Ok((!imported).then_some(index))
}

async fn read(conn: &mut PgConnection) -> sqlx::Result<Facts> {
    let mut tx = conn.begin_with("BEGIN READ ONLY").await?;
    let (version_num, version, tables, migrated): (i32, String, i64, bool) = sqlx::query_as(
        "SELECT current_setting('server_version_num')::int, current_setting('server_version'),
                count(*) FILTER (WHERE relname <> '_sqlx_migrations'),
                count(*) FILTER (WHERE relname = '_sqlx_migrations') > 0
         FROM pg_class
         WHERE relnamespace = current_schema()::regnamespace AND relkind IN ('r', 'p')",
    )
    .fetch_one(&mut *tx)
    .await?;
    let applied: Vec<i64> = if migrated {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
            .fetch_all(&mut *tx)
            .await?
    } else {
        Vec::new()
    };
    tx.rollback().await?;
    Ok(Facts {
        version_num,
        version,
        tables,
        applied: applied.into_iter().collect(),
    })
}

fn decide(f: &Facts, known: impl Fn(i64) -> bool) -> Result<(), Refusal> {
    if f.applied.first().is_some_and(|v| *v < BASELINE) {
        return Err(Refusal::Magnetar2026);
    }
    // An empty `_sqlx_migrations` is what a first start leaves when the baseline fails.
    if f.applied.is_empty() && f.tables > 0 {
        return Err(Refusal::NotMagnetar);
    }
    if let Some(v) = f.applied.iter().rev().find(|v| !known(**v)) {
        return Err(Refusal::Newer(*v));
    }
    if f.version_num < MIN_POSTGRES {
        return Err(Refusal::OldPostgres(f.version.clone()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(version_num: i32, version: &str, tables: i64, applied: &[i64]) -> Facts {
        Facts {
            version_num,
            version: version.into(),
            tables,
            applied: applied.iter().copied().collect(),
        }
    }

    fn decided(f: &Facts) -> Result<(), Refusal> {
        decide(f, |v| v == BASELINE)
    }

    /// The script tells the dumps of the two schemas apart by it.
    #[test]
    fn the_backup_script_has_the_same_baseline() {
        let script = include_str!("../../../../scripts/backup.sh");
        let theirs = script.lines().find_map(|l| l.strip_prefix("BASELINE="));
        assert_eq!(theirs, Some(BASELINE.to_string().as_str()));
    }

    /// No older server is at hand in the tests: the decision alone.
    #[test]
    fn postgres_before_18_is_refused() {
        let r = decided(&facts(170_002, "17.2 (Debian 17.2-1)", 0, &[])).unwrap_err();
        assert_eq!(
            r.to_string(),
            "Postgres 18 or later is needed, this is 17.2 (Debian 17.2-1)."
        );
        assert_eq!(decided(&facts(180_000, "18.0", 0, &[])), Ok(()));
        assert_eq!(decided(&facts(180_000, "18.0", 40, &[BASELINE])), Ok(()));
    }
}
