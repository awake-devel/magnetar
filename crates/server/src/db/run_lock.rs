//! One program at a time on a database (rule 27a): `serve` and `import` take the same lock and hold it
//! for as long as they live. An import inserts into `torrents` without the 60 s limit that the followers
//! of a server count on (rule 20), and copies rows that a server would change under it.
//!
//! It is a session lock on a connection of its own, so Postgres frees it whatever ends the process.
//! A lost connection frees it as well, while the process lives on: [`RunLock::hold`] notices, for the
//! whole life of the process.
//!
//! The other way round, Postgres can keep a session whose connection this process has given up (the
//! network or Postgres stood still). So every connection of a lock carries a tag of its own, and one with
//! our tag is never taken for another program.

use std::time::Duration;

use sqlx::{AssertSqlSafe, FromRow, PgConnection};

use super::pools;
use super::types::Ts;
use crate::db::errors::error_class;

/// One key per schema, so that the schemas of parallel tests do not wait for each other.
const KEY: &str = "hashtextextended('magnetar.run.' || current_schema(), 0)";
/// Time between two looks at the connection, and how long one waits for an answer: twice, for the
/// connection and for a new one.
const LOOK: Duration = Duration::from_secs(10);

/// Who asks. Its connection carries the name, so the refused one can say who holds the lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Serve,
    Import,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Serve => "magnetar serve",
            Role::Import => "magnetar import",
        }
    }
}

/// The program that has the lock.
#[derive(Clone, Debug, PartialEq, Eq, FromRow, thiserror::Error)]
#[error(
    "\"{name}\" is running on this database (Postgres process {pid}, address {address}, since Unix \
     time {}). Only one server or import may use it at a time: stop that one first.",
    since.0
)]
pub struct Holder {
    pub name: String,
    pub pid: i32,
    pub address: String,
    pub since: Ts,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Held(#[from] Holder),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// The lock. Dropping it gives it back.
#[derive(Debug)]
pub struct RunLock {
    conn: PgConnection,
    url: String,
    role: Role,
    tag: String,
}

impl RunLock {
    /// Take the lock, or say who has it. Never waits for the holder.
    pub async fn take(url: &str, role: Role) -> Result<Self, Error> {
        let tag = format!("{:016x}", rand::random::<u64>());
        Ok(Self {
            conn: lock(url, role, &tag).await?,
            url: url.into(),
            role,
            tag,
        })
    }

    /// Keep the lock, and take it again when the connection was lost (a restart of Postgres). Comes
    /// back only when another program was faster: this one must then stop. Run it beside the work.
    pub async fn hold(&mut self) -> Holder {
        loop {
            tokio::time::sleep(LOOK).await;
            if let Some(holder) = self.look().await {
                return holder;
            }
        }
    }

    /// One look of [`Self::hold`].
    pub async fn look(&mut self) -> Option<Holder> {
        let ping = sqlx::query("SELECT 1").execute(&mut self.conn);
        if matches!(tokio::time::timeout(LOOK, ping).await, Ok(Ok(_))) {
            return None;
        }
        let again = tokio::time::timeout(LOOK, lock(&self.url, self.role, &self.tag));
        let failed = match again.await {
            Ok(Ok(conn)) => {
                self.conn = conn;
                tracing::warn!("the lock of {} was lost and taken again", self.role.name());
                return None;
            }
            Ok(Err(Error::Held(holder))) => return Some(holder),
            Ok(Err(Error::Db(e))) => error_class(&e),
            Err(_) => "no answer".into(),
        };
        tracing::warn!("the lock of {}: {failed}", self.role.name());
        None
    }
}

/// Take the lock on a new connection. Other sessions with this tag are what is left of connections that
/// this process gave up: they are ended, and do not count as holders.
async fn lock(url: &str, role: Role, tag: &str) -> Result<PgConnection, Error> {
    let mut conn = pools::maintenance(url).await?;
    // The name first: whoever is refused reads it as soon as the lock is taken.
    let name = format!("{} #{tag}", role.name());
    sqlx::query("SELECT set_config('application_name', $1, false)")
        .bind(&name)
        .execute(&mut conn)
        .await?;
    loop {
        if sqlx::query_scalar(AssertSqlSafe(format!("SELECT pg_try_advisory_lock({KEY})")))
            .fetch_one(&mut conn)
            .await?
        {
            return Ok(conn);
        }
        let left = sqlx::query(
            "SELECT pg_terminate_backend(pid, 1000) FROM pg_stat_activity
             WHERE application_name = $1 AND pid <> pg_backend_pid()",
        )
        .bind(&name)
        .execute(&mut conn)
        .await?;
        if left.rows_affected() > 0 {
            continue;
        }
        // None: it was given back in between.
        if let Some(holder) = holder(&mut conn).await? {
            return Err(holder.into());
        }
    }
}

async fn holder(conn: &mut PgConnection) -> sqlx::Result<Option<Holder>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT coalesce(split_part(a.application_name, ' #', 1), 'another program') AS name, l.pid,
                coalesce(host(a.client_addr), 'local') AS address,
                coalesce(a.backend_start, now()) AS since
         FROM pg_locks l LEFT JOIN pg_stat_activity a ON a.pid = l.pid
         WHERE l.locktype = 'advisory' AND l.granted AND l.objsubid = 1
           AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND (l.classid::bigint << 32) | l.objid::bigint = {KEY}"
    )))
    .fetch_optional(conn)
    .await
}

/// The import that runs on this database now. For the commands that may work beside a `serve` and so
/// cannot take the lock: an import has to be alone.
pub async fn importing(conn: &mut PgConnection) -> sqlx::Result<Option<Holder>> {
    let holder = holder(conn).await?;
    Ok(holder.filter(|h| h.name == Role::Import.name()))
}
