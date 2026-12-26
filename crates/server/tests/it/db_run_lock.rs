//! `magnetar_server::db::run_lock` (rule 27a): one program at a time on a database, and a holder that
//! never takes its own old session for another program. `serve` with the lock is in `cli`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use magnetar_server::db::run_lock::{self, Role, RunLock};
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::common::*;

const RUN_LOCK: &str = "hashtextextended('magnetar.run.' || current_schema(), 0)";

/// Postgres process that holds the lock of [`RunLock`] on this database.
pub(crate) async fn lock_holder(db: &TestDb) -> Option<i32> {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted AND objsubid = 1
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
             AND (classid::bigint << 32) | objid::bigint = {RUN_LOCK}"
    )))
    .fetch_optional(db.pool())
    .await
    .unwrap()
}

/// End a session, and wait until it is gone.
async fn kill(db: &TestDb, pid: i32) {
    let gone: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(pid)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(gone);
}

/// The URL of this database through [`proxy`].
pub(crate) async fn proxied(db: &TestDb, stalled: Arc<AtomicUsize>) -> String {
    let mut url = url::Url::parse(&db.scoped_url()).unwrap();
    let to = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap_or(5432));
    let at = proxy(to, stalled).await;
    url.set_host(Some("127.0.0.1")).unwrap();
    url.set_port(Some(at.port())).unwrap();
    url.into()
}

/// Forwards connections to the test server. The first `stalled` ones stand still, open at both ends.
async fn proxy(to: String, stalled: Arc<AtomicUsize>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for number in 0..usize::MAX {
            let (client, _) = listener.accept().await.unwrap();
            let server = TcpStream::connect(&to).await.unwrap();
            let (a, b) = (client.into_split(), server.into_split());
            for (mut from, mut into) in [(a.0, b.1), (b.0, a.1)] {
                let stalled = stalled.clone();
                tokio::spawn(async move {
                    let mut buf = [0; 4096];
                    while let Ok(n @ 1..) = from.read(&mut buf).await {
                        while number < stalled.load(SeqCst) {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        if into.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    at
}

/// Rule 27a.
#[tokio::test]
async fn one_program_at_a_time() {
    let Some(db) = test_db().await else { return };
    let url = db.scoped_url();
    let mut first = RunLock::take(&url, Role::Import).await.unwrap();
    let held = RunLock::take(&url, Role::Serve).await.unwrap_err();
    let run_lock::Error::Held(holder) = &held else {
        panic!("{held}")
    };
    assert_eq!(holder.name, "magnetar import");
    assert!(held.to_string().contains("stop that one first"), "{held}");
    // Another database is free.
    let elsewhere = test_db().await.unwrap();
    RunLock::take(&elsewhere.scoped_url(), Role::Serve)
        .await
        .unwrap();
    assert_eq!(first.look().await, None);

    // Its connection is lost: it takes the lock again, unless another was faster.
    kill(&db, holder.pid).await;
    assert_eq!(first.look().await, None);
    let held = RunLock::take(&url, Role::Serve).await.unwrap_err();
    let run_lock::Error::Held(holder) = held else {
        panic!("{held}")
    };
    kill(&db, holder.pid).await;
    let _server = RunLock::take(&url, Role::Serve).await.unwrap();
    let taken = tokio::time::timeout(Duration::from_secs(60), first.hold()).await;
    assert_eq!(taken.expect("never noticed").name, "magnetar serve");
}

/// The connection of the lock stands still, but Postgres knows nothing of it and keeps the session: that
/// is not another program.
#[tokio::test]
async fn its_own_old_session_does_not_refuse_the_holder() {
    let Some(db) = test_db().await else { return };
    let stalled = Arc::new(AtomicUsize::new(0));
    let url = proxied(&db, stalled.clone()).await;
    let mut lock = RunLock::take(&url, Role::Serve).await.unwrap();
    let old = lock_holder(&db).await.unwrap();
    stalled.store(1, SeqCst);
    assert_eq!(lock.look().await, None);
    let now = lock_holder(&db).await.expect("the lock is held");
    assert_ne!(now, old);
    // Nothing answers at all: it gives up looking, and still has the lock when the network is back.
    stalled.store(usize::MAX, SeqCst);
    let look = tokio::time::timeout(Duration::from_secs(60), lock.look()).await;
    assert_eq!(look.expect("it waits for ever"), None);
    stalled.store(0, SeqCst);
    assert_eq!(lock.look().await, None);
    assert_eq!(lock_holder(&db).await, Some(now));

    // A new connection that got the lock, but whose answer came too late: this process does not know its
    // number.
    let name: String =
        sqlx::query_scalar("SELECT application_name FROM pg_stat_activity WHERE pid = $1")
            .bind(now)
            .fetch_one(db.pool())
            .await
            .unwrap();
    kill(&db, now).await;
    let mut late = PgConnection::connect(&db.scoped_url()).await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(format!(
        "SET application_name = '{name}'; SELECT pg_advisory_lock({RUN_LOCK})"
    )))
    .execute(&mut late)
    .await
    .unwrap();
    assert_eq!(lock.look().await, None);
    assert!(lock_holder(&db).await.is_some());
    assert!(late.ping().await.is_err());
    let held = RunLock::take(&db.scoped_url(), Role::Import).await;
    let Err(run_lock::Error::Held(holder)) = held else {
        panic!("not held")
    };
    assert_eq!(holder.name, "magnetar serve");
}
