//! `magnetar_server::db::pools`: the three sets of settings and the repeat after a deadlock.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

use crate::common::fixtures::{dht_torrent, hash};
use crate::common::*;
use crate::db_probes::{self, FILE};

use magnetar_core::model::{OverrideAction, SavedSearch};
use magnetar_server::PgStore;
use magnetar_server::db::pools::{Pools, commit_durably, maintenance, repeat_on_deadlock};
use magnetar_server::db::probes::corrections;
use magnetar_server::db::types::Ts;
use magnetar_server::db::user::{self, Session};
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgConnection};

const NAMES: [&str; 7] = [
    "synchronous_commit",
    "statement_timeout",
    "lock_timeout",
    "transaction_timeout",
    "maintenance_work_mem",
    "client_min_messages",
    "client_connection_check_interval",
];

async fn settings(conn: &mut PgConnection) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT current_setting(n) FROM unnest($1::text[]) WITH ORDINALITY u(n, i) ORDER BY i",
    )
    .bind(&NAMES[..])
    .fetch_all(conn)
    .await
    .unwrap()
}

/// Rule 27. The URL asks for other values: ours win, and its search_path stays.
#[tokio::test]
async fn each_kind_of_connection_has_its_settings() {
    let Some(db) = bare_db().await else { return };
    let url = format!(
        "{}&options%5Bstatement_timeout%5D=7min&options%5Bsynchronous_commit%5D=local\
         &options%5Btransaction_timeout%5D=8min&options%5Block_timeout%5D=9s",
        db.scoped_url()
    );
    let schema = |c| sqlx::query_scalar::<_, String>("SELECT current_schema()").fetch_one(c);
    let pools = Pools::connect(&url, 10).await.unwrap();
    let mut user = pools.user.acquire().await.unwrap();
    let mut crawl = pools.crawl.acquire().await.unwrap();
    let mut alone = maintenance(&url).await.unwrap();
    let server: String = sqlx::query_scalar(
        "SELECT reset_val || CASE unit WHEN 'kB' THEN 'kB' ELSE '' END FROM pg_settings
         WHERE name = 'maintenance_work_mem'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let work_mem: String = sqlx::query_scalar("SELECT pg_size_pretty(pg_size_bytes($1))")
        .bind(server)
        .fetch_one(db.pool())
        .await
        .unwrap();
    let work_mem = work_mem.replace(' ', "");
    // The limits a pool does not name are those of the URL.
    assert_eq!(
        settings(&mut user).await,
        [
            "on",
            "15s",
            "9s",
            "8min",
            work_mem.as_str(),
            "warning",
            "1s"
        ]
    );
    assert_eq!(
        settings(&mut crawl).await,
        [
            "off",
            "7min",
            "5s",
            "1min",
            work_mem.as_str(),
            "warning",
            "0"
        ]
    );
    assert_eq!(
        settings(&mut alone).await,
        ["on", "0", "5s", "0", "256MB", "warning", "1s"]
    );
    let test = schema(db.pool()).await.unwrap();
    assert_eq!(schema(&pools.user).await.unwrap(), test);
    assert_eq!(schema(&pools.crawl).await.unwrap(), test);
}

/// The lock of a stopped program is free at once, not when its statement would have ended: a server
/// that was restarted while the IMDb indexes were built found the import lock taken, and did not try
/// again for an hour.
#[tokio::test]
async fn a_stopped_program_gives_its_lock_back() {
    let Some(db) = bare_db().await else { return };
    let key: i64 = rand::random();
    let mut stopped = maintenance(&db.scoped_url()).await.unwrap();
    let lock = "SELECT pg_try_advisory_lock($1)";
    let got: bool = sqlx::query_scalar(lock)
        .bind(key)
        .fetch_one(&mut stopped)
        .await
        .unwrap();
    assert!(got);
    let long = sqlx::raw_sql("SELECT pg_sleep(30)").execute(&mut stopped);
    let cut = tokio::time::timeout(std::time::Duration::from_millis(500), long).await;
    assert!(cut.is_err(), "still running");
    drop(stopped);
    let mut next = maintenance(&db.scoped_url()).await.unwrap();
    let began = std::time::Instant::now();
    while !sqlx::query_scalar::<_, bool>(lock)
        .bind(key)
        .fetch_one(&mut next)
        .await
        .unwrap()
    {
        assert!(began.elapsed().as_secs() < 10, "the lock is still taken");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn the_pools_share_the_connections() {
    let Some(db) = bare_db().await else { return };
    for (max, user, crawl) in [(10, 5, 5), (7, 4, 3), (1, 2, 2)] {
        let p = Pools::connect(&db.scoped_url(), max).await.unwrap();
        let sizes = [&p.user, &p.crawl].map(|p| p.options().get_max_connections());
        assert_eq!(sizes, [user, crawl], "{max}");
    }
}

/// Rule 28: a block list row written on the crawl pool. The setting ends with the transaction.
#[tokio::test]
async fn one_transaction_of_the_crawl_pool_can_be_durable() {
    let Some(db) = bare_db().await else { return };
    let pools = db.pools().await;
    let mut conn = pools.crawl.acquire().await.unwrap();
    let mut tx = sqlx::Connection::begin(&mut *conn).await.unwrap();
    commit_durably(&mut tx).await.unwrap();
    assert_eq!(settings(&mut tx).await[0], "on");
    tx.commit().await.unwrap();
    assert_eq!(settings(&mut conn).await[0], "off");
}

/// Two batches that lock two rows in opposite orders. The one Postgres ends is repeated and nothing
/// of its first try is left.
#[tokio::test]
async fn a_batch_ended_by_a_deadlock_is_repeated() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    sqlx::query("INSERT INTO counters (metric, total) VALUES ('a', 0), ('b', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let add = "UPDATE counters SET total = total + $2 WHERE metric = $1";
    let mut other = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL deadlock_timeout = '1min'")
        .execute(&mut *other)
        .await
        .unwrap();
    sqlx::query(add)
        .bind("b")
        .bind(100i64)
        .execute(&mut *other)
        .await
        .unwrap();

    let tries = Arc::new(AtomicU32::new(0));
    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
    let pid_tx = std::sync::Mutex::new(Some(pid_tx));
    let batch = {
        let (pool, tries) = (pool.clone(), tries.clone());
        // Spawned, as the daemons do: the helper's future must be Send.
        tokio::spawn(async move {
            repeat_on_deadlock(|| async {
                tries.fetch_add(1, SeqCst);
                let mut tx = pool.begin().await?;
                // Postgres looks once, this long after the wait began: the circle must be closed.
                sqlx::query("SET LOCAL deadlock_timeout = '2s'")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(add)
                    .bind("a")
                    .bind(1i64)
                    .execute(&mut *tx)
                    .await?;
                let pid = backend_pid(&mut tx).await;
                let first = pid_tx.lock().unwrap().take();
                if let Some(first) = first {
                    first.send(pid).unwrap();
                }
                sqlx::query(add)
                    .bind("b")
                    .bind(1i64)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await
            })
            .await
        })
    };
    until_blocked(&pool, pid_rx.await.unwrap()).await;
    // Closes the circle: the batch is the one that gives up, its timeout is the shorter.
    sqlx::query(add)
        .bind("a")
        .bind(100i64)
        .execute(&mut *other)
        .await
        .unwrap();
    other.commit().await.unwrap();
    batch.await.unwrap().unwrap();
    assert_eq!(tries.load(SeqCst), 2);
    let totals: Vec<i64> =
        sqlx::query_scalar("SELECT total FROM counters WHERE metric IN ('a', 'b') ORDER BY metric")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(totals, [101, 101]);
}

#[tokio::test]
async fn only_a_deadlock_is_repeated_and_only_once() {
    let Some(db) = bare_db().await else { return };
    for (sql, expected) in [
        ("DO $$ BEGIN RAISE deadlock_detected; END $$", 2),
        ("DO $$ BEGIN RAISE lock_not_available; END $$", 1),
        ("SELECT 1", 1),
    ] {
        let tries = AtomicU32::new(0);
        let r = repeat_on_deadlock(|| async {
            tries.fetch_add(1, SeqCst);
            sqlx::query(sql).execute(db.pool()).await.map(|_| ())
        })
        .await;
        assert_eq!(r.is_ok(), sql == "SELECT 1");
        assert_eq!(tries.load(SeqCst), expected, "{sql}");
    }
}

/// The limit of the `user` pool is for reads. Here it is 200 ms, and each table the owner writes takes
/// 300 ms more per write.
#[tokio::test]
async fn a_write_of_the_owner_may_take_longer_than_a_read() {
    let Some(db) = test_db().await else { return };
    let user = db.pools().await.user;
    let options = (*user.connect_options()).clone();
    let pool = &PgPoolOptions::new()
        .connect_with(options.options([("statement_timeout", "200ms")]))
        .await
        .unwrap();
    dht_torrent(db.pool(), 1, "Film", FILE).await;
    assert!(db_probes::store(db.pool(), db_probes::english()).await);
    sqlx::query(
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN PERFORM pg_sleep(0.3); RETURN NULL; END $$",
    )
    .execute(db.pool())
    .await
    .unwrap();
    for table in [
        "settings",
        "local_overrides",
        "saved_searches",
        "web_sessions",
        "relays",
        "probe_corrections",
    ] {
        let sql = format!(
            "CREATE TRIGGER slow AFTER INSERT OR UPDATE OR DELETE ON {table}
             FOR EACH STATEMENT EXECUTE FUNCTION slow()"
        );
        sqlx::query(AssertSqlSafe(sql))
            .execute(db.pool())
            .await
            .unwrap();
    }
    let e = sqlx::query("SELECT pg_sleep(0.3)").execute(pool).await;
    let e = e.unwrap_err();
    assert_eq!(e.as_database_error().unwrap().code().unwrap(), "57014");

    user::set_setting(pool, "a", "1").await.unwrap();
    let publisher = hex64(9).parse().unwrap();
    for action in [Some(OverrideAction::Block), None] {
        user::set_override(pool, &publisher, action).await.unwrap();
    }
    let mut s = SavedSearch {
        name: "a".into(),
        ..Default::default()
    };
    s.id = user::put_saved_search(pool, &s).await.unwrap().unwrap();
    user::put_saved_search(pool, &s).await.unwrap().unwrap();
    let edited = user::edit_saved_search(pool, s.id, "b", &s.query, true, false).await;
    assert_eq!(edited.unwrap().unwrap().name, "b");
    user::record_saved_search_run(pool, &s, None).await.unwrap();
    user::delete_saved_search(pool, s.id).await.unwrap();
    assert!(user::saved_searches(pool).await.unwrap().is_empty());
    let session = Session {
        csrf: "c".into(),
        token_fp: "t".into(),
        created_at: Ts(NOW),
        expires_at: Ts(NOW + 9),
        last_seen_at: Ts(NOW),
    };
    let id = [1; 32];
    user::create_session(pool, &id, &session, None)
        .await
        .unwrap();
    user::touch_session(pool, &id, NOW + 1).await.unwrap();
    user::end_sessions(pool, None).await.unwrap();
    assert_eq!(user::session_count(pool).await.unwrap(), 0);

    let base = {
        let crawl = db.pool().clone();
        let user = pool.clone();
        spawn_server(&PgStore::new(Pools { user, crawl })).await
    };
    let http = reqwest::Client::new();
    let relay = serde_json::json!({"url": "wss://relay.example.org", "enabled": false});
    let r = http.put(format!("{base}/api/v1/relays"));
    let r = r.bearer_auth(TOKEN).json(&relay).send().await.unwrap();
    assert_eq!(r.status(), 200);

    corrections::correct(pool, hash(1), &db_probes::dutch())
        .await
        .unwrap();
    let id: i64 = sqlx::query_scalar("SELECT id FROM probe_corrections")
        .fetch_one(pool)
        .await
        .unwrap();
    corrections::remove(pool, hash(1), id).await.unwrap();
}
