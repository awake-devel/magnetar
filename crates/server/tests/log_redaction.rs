//! What must not reach the log, at any level. Its own test binary: it installs a process-wide
//! TRACE subscriber, which tests running alongside in one process would disturb (tracing caches
//! per callsite whether anyone listens). Loopback only; the test database for one test.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use magnetar_server::db::pools::{self, Pools};
use magnetar_server::{AppState, PgStore, router};
use sqlx::Connection;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// Everything this process logs. Installed once, for all tests of this file.
fn log() -> &'static Captured {
    static LOG: OnceLock<Captured> = OnceLock::new();
    LOG.get_or_init(|| {
        let out = Captured::default();
        let w = out.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_span_events(tracing_subscriber::fmt::format::FmtSpan::FULL)
            .with_ansi(false)
            .with_writer(move || w.clone())
            .init();
        out
    })
}

/// D113: the API token given as `/relay?token=` never reaches the log (the request span used to
/// record the full URI at DEBUG). No database.
#[tokio::test]
async fn relay_query_token_is_not_logged() {
    let out = log();
    // A database that is never reached: auth answers before any query.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(300))
        .connect_lazy("postgres://nobody@127.0.0.1:1/none")
        .unwrap();
    let token = "the-real-api-token-0123456789";
    let pools = Pools {
        user: pool.clone(),
        crawl: pool,
    };
    let state = AppState::new(Arc::new(PgStore::new(pools)), token);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    // A wrong token and the right one (no WebSocket upgrade: a 4xx either way).
    for t in ["a-wrong-token-9876543210", token] {
        let r = http
            .get(format!("http://{addr}/relay?a=1&token={t}"))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_client_error(), "{}", r.status());
    }
    let log = out.text();
    assert!(
        log.contains("/relay?a=1&token="),
        "the request was traced: {log}"
    );
    assert!(!log.contains(token), "token in the log: {log}");
    assert!(!log.contains("a-wrong-token"), "token in the log: {log}");
}

/// A maintenance connection logs no statement. sqlx writes the whole text of a statement that took
/// a second as a warning, and the schema file is one statement of 68 kB: more than a pipe holds,
/// so a `serve` whose stderr nobody read stopped there. Nor do the connections of an import, whose
/// statements are slow too. Other connections log theirs.
#[tokio::test]
async fn a_maintenance_connection_does_not_log_its_statements() {
    let Ok(url) = std::env::var("MAGNETAR_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED (no MAGNETAR_TEST_DATABASE_URL)");
        return;
    };
    let out = log();
    let mut conn = pools::maintenance(&url).await.unwrap();
    sqlx::query("SELECT 1 AS on_maintenance")
        .execute(&mut conn)
        .await
        .unwrap();
    let mut old = pools::read_only(&url).await.unwrap();
    sqlx::query("SELECT 1 AS on_old_database")
        .execute(&mut old)
        .await
        .unwrap();
    let new = pools::import(&url).await.unwrap();
    sqlx::query("SELECT 1 AS on_import")
        .execute(&new)
        .await
        .unwrap();
    let mut other = sqlx::PgConnection::connect(&url).await.unwrap();
    sqlx::query("SELECT 1 AS on_another_connection")
        .execute(&mut other)
        .await
        .unwrap();
    let log = out.text();
    assert!(log.contains("on_another_connection"), "{log}");
    for quiet in ["on_maintenance", "on_old_database", "on_import"] {
        assert!(!log.contains(quiet), "{quiet}: {log}");
    }
}
