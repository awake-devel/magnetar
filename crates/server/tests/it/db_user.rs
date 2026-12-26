//! `magnetar_server::db::user` on the schema (`common::test_db`).

use crate::common;

use common::fixtures::{dht_torrent, hash, listing};
use common::*;
use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::model::{OverrideAction, RawEvent, SavedSearch};
use magnetar_core::query::SearchQuery;
use magnetar_core::store::keys;
use magnetar_server::db::nostr::ingest::{blocked, record_blocked, seen};
use magnetar_server::db::types::Ts;
use magnetar_server::db::user::{self, Session};
use sqlx::{PgConnection, PgPool};

fn key(n: u64) -> Key32 {
    hex64(n).parse().unwrap()
}

/// Wait until some backend waits for a lock that `holder` holds.
pub async fn until_it_blocks(pool: &PgPool, holder: &mut PgConnection) {
    let pid = backend_pid(holder).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
    )
    .bind(pid)
    .fetch_one(pool)
    .await
    .unwrap()
    {
        assert!(std::time::Instant::now() < deadline, "nobody waited");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn settings_read_back_as_set_and_a_new_root_bumps_the_graph() {
    let Some(new) = test_db().await else { return };
    let pool = &new.pools().await.user;
    assert_eq!(user::get_setting(pool, "absent").await.unwrap(), None);
    let v0 = user::graph_version(pool).await.unwrap();
    let root = format!("\"{}\"", hex64(7));
    // (key, value, bumps)
    let steps: &[(&str, &str, i64)] = &[
        (keys::TRUST_THRESHOLD, "20", 0),
        (keys::NTFY_URL, "https://ntfy.example/x", 0),
        (keys::LIVENESS_ENABLED, "\"false\"", 0),
        (keys::TRUST_ROOT, "null", 0),
        (keys::TRUST_ROOT, &root, 1),
        (keys::TRUST_ROOT, &hex64(7), 0),
        (keys::TRUST_ROOT, "null", 1),
        (keys::SEED_RELAYS, "[\"wss://a\",  \"wss://b\"]", 0),
        (keys::NTFY_TOPIC, "a\0b", 0),
    ];
    let mut bumps = 0;
    for (k, v, b) in steps {
        let new_root = user::set_setting(pool, k, v).await.unwrap();
        assert_eq!(new_root, *b == 1, "{k}={v}");
        bumps += b;
        let got = user::get_setting(pool, k).await.unwrap();
        assert_eq!(got.as_deref(), Some(v.replace('\0', "").as_str()));
        assert_eq!(
            user::graph_version(pool).await.unwrap(),
            v0 + bumps,
            "{k}={v}"
        );
    }
    assert_eq!(user::database_id(pool).await.unwrap().len(), 36);
}

/// Without a settings row there is nothing to lock: a second writer of the root must still see the
/// first one, or the score cache of its root is never thrown away.
#[tokio::test]
async fn two_first_roots_are_seen_one_after_the_other() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.user;
    let before = user::graph_version(&pool).await.unwrap();
    // The first writer, stopped before its commit.
    let mut first = pool.begin().await.unwrap();
    user::bump_graph_version(&mut *first).await.unwrap();
    sqlx::query("INSERT INTO settings (key, value) VALUES ($1, to_jsonb($2::text))")
        .bind(keys::TRUST_ROOT)
        .bind(hex64(1))
        .execute(&mut *first)
        .await
        .unwrap();
    let p = pool.clone();
    let second = tokio::spawn(async move { user::set_setting(&p, keys::TRUST_ROOT, "null").await });
    until_it_blocks(db.pool(), &mut first).await;
    first.commit().await.unwrap();
    assert!(second.await.unwrap().unwrap(), "a new root");
    assert_eq!(user::graph_version(&pool).await.unwrap(), before + 2);
}

/// The torrents queued for the search index, each once; empties the queue.
async fn queued(pool: &PgPool) -> Vec<i64> {
    let mut ids: Vec<i64> = sqlx::query_scalar("DELETE FROM search_changes RETURNING torrent_id")
        .fetch_all(pool)
        .await
        .unwrap();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[tokio::test]
async fn overrides_queue_the_publishers_torrents_only_when_they_change() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.user;
    let l = listing(db.pool(), torrent(1, 9, NOW, 1, "a")).await;
    listing(db.pool(), torrent(2, 8, NOW, 2, "b")).await;
    queued(pool).await;
    let pk = key(9);
    user::set_override(pool, &pk, Some(OverrideAction::Block))
        .await
        .unwrap();
    assert_eq!(queued(pool).await, [l.torrent_id]);
    user::set_override(pool, &pk, Some(OverrideAction::Block))
        .await
        .unwrap();
    assert!(queued(pool).await.is_empty(), "nothing changed");
    user::set_override(pool, &pk, Some(OverrideAction::Trust))
        .await
        .unwrap();
    assert_eq!(queued(pool).await, [l.torrent_id]);
    user::set_override(pool, &key(2), Some(OverrideAction::Block))
        .await
        .unwrap();
    assert_eq!(
        user::overrides(pool).await.unwrap(),
        [(key(2), OverrideAction::Block), (pk, OverrideAction::Trust)]
    );
    user::set_override(pool, &pk, None).await.unwrap();
    assert_eq!(queued(pool).await, [l.torrent_id]);
    assert_eq!(user::overrides(pool).await.unwrap().len(), 1);
}

/// A listing committed while the override is being written is not seen by its trigger, and an index
/// pass of that moment reads it without the override: it has to be queued again.
#[tokio::test]
async fn a_listing_committed_during_an_override_is_queued_again() {
    let Some(new) = test_db().await else { return };
    let pool = new.pool();
    listing(pool, torrent(1, 9, NOW, 1, "one")).await;
    // Holds the last statement of the override, after its trigger ran.
    let mut hold = pool.begin().await.unwrap();
    user::bump_graph_version(&mut *hold).await.unwrap();
    let p = new.pools().await.user.clone();
    let block = Some(OverrideAction::Block);
    let edit = tokio::spawn(async move { user::set_override(&p, &key(9), block).await });
    until_it_blocks(pool, &mut hold).await;
    let late = listing(pool, torrent(2, 9, NOW, 2, "two")).await.torrent_id;
    // The index takes its row before the override is committed.
    queued(pool).await;
    hold.commit().await.unwrap();
    edit.await.unwrap().unwrap();
    assert!(queued(pool).await.contains(&late));
}

/// An override and the version of the graph are one commit: a stop between the two would leave the
/// old scores standing for up to 6 h although the owner blocked or trusted somebody.
#[tokio::test]
async fn an_override_and_the_graph_version_move_together() {
    let Some(db) = test_db().await else { return };
    let pool = db.pools().await.user;
    let before = user::graph_version(&pool).await.unwrap();
    let mut first = db.pool().begin().await.unwrap();
    user::bump_graph_version(&mut *first).await.unwrap();
    let p = pool.clone();
    let block = Some(OverrideAction::Block);
    let edit = tokio::spawn(async move { user::set_override(&p, &key(9), block).await });
    until_it_blocks(db.pool(), &mut first).await;
    assert!(
        user::overrides(db.pool()).await.unwrap().is_empty(),
        "not without its version"
    );
    first.commit().await.unwrap();
    edit.await.unwrap().unwrap();
    assert_eq!(user::overrides(&pool).await.unwrap().len(), 1);
    assert_eq!(user::graph_version(&pool).await.unwrap(), before + 2);
    user::set_override(&pool, &key(9), None).await.unwrap();
    assert_eq!(user::graph_version(&pool).await.unwrap(), before + 3);
}

#[tokio::test]
async fn saved_searches() {
    let Some(new) = test_db().await else { return };
    let pool = &new.pools().await.user;
    let mut a = SavedSearch {
        name: "dune\0 4k".into(),
        query: SearchQuery {
            text: "dune".into(),
            ..Default::default()
        },
        notify: true,
        ..Default::default()
    };
    a.id = user::put_saved_search(pool, &a).await.unwrap().unwrap();
    let both = || async { user::saved_searches(pool).await.unwrap() };
    assert_eq!(both().await[0].name, "dune 4k");

    // A run, then one that started before it: the watermark does not go back.
    a.last_checked = Some(NOW);
    a.last_seen_created_at = Some(50);
    user::record_saved_search_run(pool, &a, None).await.unwrap();
    assert_eq!(both().await[0].last_seen_created_at, Some(50));
    let stale = SavedSearch {
        last_checked: Some(NOW + 1),
        last_seen_created_at: Some(10),
        ..a.clone()
    };
    user::record_saved_search_run(pool, &stale, None)
        .await
        .unwrap();
    let got = both().await.remove(0);
    assert_eq!(
        (got.last_checked, got.last_seen_created_at),
        (Some(NOW + 1), Some(50))
    );

    // An edit keeps the watermark unless the query changed.
    for (reset, seen) in [(false, Some(50)), (true, None)] {
        let n = user::edit_saved_search(pool, a.id, "n", &a.query, false, reset)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n.name, "n");
        assert_eq!(
            (n.last_seen_created_at, n.last_checked),
            (seen, Some(NOW + 1))
        );
    }

    // Whole-row update, unknown ids, a number no clock reaches, delete.
    a.name = "all".into();
    assert_eq!(user::put_saved_search(pool, &a).await.unwrap(), Some(a.id));
    assert_eq!(both().await[0].name, "all");
    let lost = SavedSearch {
        id: 999,
        ..a.clone()
    };
    assert_eq!(user::put_saved_search(pool, &lost).await.unwrap(), None);
    assert_eq!(
        user::edit_saved_search(pool, 999, "x", &a.query, false, false)
            .await
            .unwrap(),
        None
    );
    a.last_checked = Some(i64::MAX);
    user::put_saved_search(pool, &a).await.unwrap();
    assert_eq!(
        user::saved_searches(pool).await.unwrap()[0].last_checked,
        Some(253_402_300_799)
    );
    user::delete_saved_search(pool, a.id).await.unwrap();
    assert!(user::saved_searches(pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn web_sessions_expire_and_end() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.user;
    let open = |created: i64| Session {
        csrf: "c".into(),
        token_fp: "f".into(),
        created_at: Ts(created),
        expires_at: Ts(created + 100),
        last_seen_at: Ts(created),
    };
    let (a, b, c) = ([1u8; 32], [2u8; 32], [3u8; 32]);
    user::create_session(pool, &a, &open(NOW), Some("ua"))
        .await
        .unwrap();
    assert_eq!(
        user::session(pool, &a, NOW + 99).await.unwrap(),
        Some(open(NOW))
    );
    assert_eq!(
        user::session(pool, &a, NOW + 100).await.unwrap(),
        None,
        "expired"
    );
    assert_eq!(user::session(pool, &b, NOW).await.unwrap(), None);
    user::touch_session(pool, &a, NOW + 5).await.unwrap();
    let seen = user::session(pool, &a, NOW + 6).await.unwrap().unwrap();
    assert_eq!(seen.last_seen_at, Ts(NOW + 5));
    // Opening one drops those that have expired.
    user::create_session(pool, &b, &open(NOW + 100), None)
        .await
        .unwrap();
    assert_eq!(user::session_count(pool).await.unwrap(), 1);
    user::create_session(pool, &c, &open(NOW + 101), None)
        .await
        .unwrap();
    user::end_sessions(pool, Some(&b)).await.unwrap();
    assert_eq!(user::session_count(pool).await.unwrap(), 1);
    user::create_session(pool, &a, &open(NOW + 102), None)
        .await
        .unwrap();
    user::end_sessions(pool, None).await.unwrap();
    assert_eq!(user::session_count(pool).await.unwrap(), 0);
}

/// The page of events that holds only this torrent would not store it.
async fn refused(pool: &PgPool, infohash: InfoHash, event: Key32) -> sqlx::Result<bool> {
    let raw = RawEvent {
        id: event.to_string(),
        pubkey: hex64(1),
        created_at: NOW,
        kind: 2003,
        tags: Vec::new(),
        content: String::new(),
        sig: String::new(),
    };
    Ok(seen(pool, &[raw]).await?.get(&event) == Some(&true)
        || blocked(pool, &[infohash]).await?.contains(&infohash))
}

#[tokio::test]
async fn a_block_refuses_the_event_and_forgets_the_dht_name() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.user;
    dht_torrent(db.pool(), 1, "only dht", &[("a", 1)]).await;
    dht_torrent(db.pool(), 2, "also listed", &[("a", 1)]).await;
    listing(db.pool(), torrent(20, 9, NOW, 2, "clean listing")).await;
    sqlx::query(
        "INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ($1, 1, 'worker')",
    )
    .bind(hash(3))
    .execute(pool)
    .await
    .unwrap();
    assert!(
        !refused(pool, hash(3), key(30)).await.unwrap(),
        "a worker's word does not stop an event"
    );
    for n in [1, 2, 3] {
        record_blocked(pool, &[(hash(n), key(n))]).await.unwrap();
        record_blocked(pool, &[(hash(n), key(n))]).await.unwrap();
    }
    assert!(refused(pool, hash(3), key(30)).await.unwrap());
    assert!(refused(pool, hash(99), key(1)).await.unwrap(), "by event");
    assert!(!refused(pool, hash(99), key(99)).await.unwrap());
    let left: Vec<(Option<String>,)> = sqlx::query_as("SELECT title FROM torrents")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(left, [(None,)], "the listed one stays without its dict");
    let origin: String =
        sqlx::query_scalar("SELECT origin FROM blocked_infohashes WHERE infohash = $1")
            .bind(hash(3))
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(origin, "nostr");
}
