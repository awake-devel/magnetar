//! Connections: two pools and single maintenance connections, each with its own settings
//! (rule 27).

use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions};
use sqlx::{ConnectOptions, Connection, PgPool, Postgres, Transaction};

/// The API and everything the owner decides: durable, and no read runs for long. The limit is well
/// under that of a request (`api::REQUEST_TIMEOUT`), so a read never outlives its answer by much. A
/// write takes [`begin_write`].
///
/// Two kinds of request read on the `crawl` pool all the same: the small routes of the workers, and the
/// TMDB cache of a title, single rows by key.
///
/// Postgres looks every second whether the client of a running statement is still there: this is what
/// ends a statement whose connection was closed (see [`user_pool`]).
const USER: &[(&str, &str)] = &[
    ("synchronous_commit", "on"),
    ("statement_timeout", "15s"),
    ("client_connection_check_interval", "1s"),
];

/// Data that can be fetched again: a crash of Postgres may lose the last second. The transaction
/// limit is what lets a follower of `torrents.id` stay only 2 minutes behind (rule 20).
const CRAWL: &[(&str, &str)] = &[
    ("synchronous_commit", "off"),
    ("lock_timeout", "5s"),
    ("transaction_timeout", "60s"),
];

/// Work that may take hours but never holds others up.
const MAINTENANCE: &[(&str, &str)] = &[
    ("synchronous_commit", "on"),
    ("lock_timeout", "5s"),
    ("statement_timeout", "0"),
    ("maintenance_work_mem", "256MB"),
];

/// [`MAINTENANCE`], and the triggers that count new rows and queue them for the search index stay
/// silent: the import of an old database does both itself, at its end.
const IMPORT: &[(&str, &str)] = &[
    ("synchronous_commit", "on"),
    ("lock_timeout", "5s"),
    ("statement_timeout", "0"),
    ("transaction_timeout", "0"),
    ("client_connection_check_interval", "1s"),
    ("maintenance_work_mem", "256MB"),
    ("magnetar.bulk_load", "on"),
];

/// The old database: Postgres itself refuses every write.
const READ_ONLY: &[(&str, &str)] = &[
    ("default_transaction_read_only", "on"),
    ("statement_timeout", "0"),
    ("jit", "off"),
];

/// How long a connection of the `user` pool that comes back in the middle of a statement may take to
/// end it.
const ABANDONED: Duration = Duration::from_secs(1);

/// How long a caller waits for a free connection.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// The two pools of the server.
#[derive(Clone, Debug)]
pub struct Pools {
    /// Reads of the API, and every `[user]` table.
    pub user: PgPool,
    /// Crawl, queues, caches. The block lists are the exception: see [`commit_durably`].
    pub crawl: PgPool,
}

impl Pools {
    /// Each pool gets half of `max_connections` (`MAGNETAR_DB_POOL`), but at least 2: the crawl can
    /// never take the last connection of the API.
    pub async fn connect(url: &str, max_connections: u32) -> sqlx::Result<Self> {
        let at_least_two = |n: u32| n.max(2);
        Ok(Self {
            user: user_pool(
                options(url, USER)?,
                at_least_two(max_connections.div_ceil(2)),
            )
            .await?,
            crawl: pool(options(url, CRAWL)?, at_least_two(max_connections / 2)).await?,
        })
    }
}

fn sized(max: u32) -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(max)
        .acquire_timeout(ACQUIRE_TIMEOUT)
}

async fn pool(options: PgConnectOptions, max: u32) -> sqlx::Result<PgPool> {
    sized(max).connect_with(options).await
}

/// A request that its client gave up is dropped, wherever it was. By itself sqlx would keep its
/// connection until the statement has ended, out of the reach of others. Here one that does not end
/// at once is closed, and Postgres then stops it.
async fn user_pool(options: PgConnectOptions, max: u32) -> sqlx::Result<PgPool> {
    sized(max)
        .after_release(|conn, _| {
            Box::pin(async move {
                let idle = tokio::time::timeout(ABANDONED, conn.ping()).await;
                Ok(matches!(idle, Ok(Ok(()))))
            })
        })
        .connect_with(options)
        .await
}

/// Begin a write on the `user` pool. The limit of the pool is there for reads: an override of a
/// publisher queues all its torrents for the search index, however many. Only a wait for a lock ends.
pub async fn begin_write(pool: &PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "SELECT set_config('statement_timeout', '0', true), set_config('lock_timeout', '15s', true)",
    )
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

/// NOTICEs are not sent at all; warnings and errors still reach the log.
fn options(url: &str, settings: &[(&str, &str)]) -> sqlx::Result<PgConnectOptions> {
    Ok(url
        .parse::<PgConnectOptions>()?
        .options([("client_min_messages", "warning")])
        .options(settings.iter().copied()))
}

/// A connection outside the pools, for migrations, the IMDb import, partitions, the lock of a running
/// program and the import of an old database. Nothing else: without the transaction limit it must not
/// insert into `torrents` while a follower runs (rule 27a).
///
/// Its statements are not logged. They are slow by nature, and sqlx writes the whole text of a
/// statement that took a second as a warning: for the schema file, one line of 68 kB.
pub async fn maintenance(url: &str) -> sqlx::Result<PgConnection> {
    let mut conn = options(url, MAINTENANCE)?
        .disable_statement_logging()
        .connect()
        .await?;
    // Not among the options: an older Postgres does not know them and would refuse the
    // connection, before `guard` can say which version is needed. The second one is for a program
    // that was stopped: Postgres then ends its statement, and with it the locks of the session.
    // Without it the lock of an IMDb import stayed taken until its indexes were built.
    sqlx::query(
        "SELECT set_config(name, v, false) FROM pg_settings
         JOIN (VALUES ('transaction_timeout', '0'), ('client_connection_check_interval', '1s'))
              s(n, v) ON name = n",
    )
    .execute(&mut conn)
    .await?;
    Ok(conn)
}

/// For the import of an old database, which also stores through functions that take a pool. The
/// database was checked: it is a Postgres that knows every setting. Logs no statement, as
/// [`maintenance`].
pub async fn import(url: &str) -> sqlx::Result<PgPool> {
    pool(options(url, IMPORT)?.disable_statement_logging(), 2).await
}

/// A connection to the old database of an import. Logs no statement, as [`maintenance`].
pub async fn read_only(url: &str) -> sqlx::Result<PgConnection> {
    options(url, READ_ONLY)?
        .disable_statement_logging()
        .connect()
        .await
}

/// Make the commit of this transaction wait for the disk. For the rows that must survive a crash but
/// are written on the `crawl` pool: the block lists and `search_intent` (rule 28).
pub async fn commit_durably(tx: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SET LOCAL synchronous_commit = on")
        .execute(tx)
        .await?;
    Ok(())
}

/// Have every statement of this transaction planned for the arrays it gets. From the sixth run of a
/// statement on a connection Postgres may use one plan for any arrays, which takes them for ten
/// elements: joined with each other, or in `<> ALL`, each element of one is then compared with each of
/// the other (5 s for 5,000 seed checks instead of 0.3). For transactions with such a statement only:
/// set for the whole pool it made a page of 500 new torrents a fifth slower, probably because foreign
/// key checks are then planned row by row too.
pub async fn plan_for_arrays(tx: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SET LOCAL plan_cache_mode = force_custom_plan")
        .execute(tx)
        .await?;
    Ok(())
}

/// Run a transaction, and once more if Postgres chose it to end a deadlock (SQLSTATE 40P01).
/// Every batch writer goes through here: locks are taken in key order, but a cascade or a foreign
/// key can still cross another batch. `run` does the whole transaction, from `begin` to `commit`;
/// when it fails, its transaction is dropped and so rolled back.
pub async fn repeat_on_deadlock<T, F, Fut>(run: F) -> sqlx::Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = sqlx::Result<T>>,
{
    match run().await {
        Err(e) if is_deadlock(&e) => {
            tracing::warn!("deadlock, the batch is repeated once: {e}");
            run().await
        }
        r => r,
    }
}

fn is_deadlock(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == "40P01")
}
