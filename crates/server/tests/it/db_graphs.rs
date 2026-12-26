//! `magnetar_server::db::graphs` on the schema (`common::test_db`). The graphs themselves are built by
//! `magnetar_server::graphs`, whose unit tests cover the shapes; here: what is read for them.

use crate::common;

use common::fixtures::{checked, listing};
use common::*;
use magnetar_core::hash::Key32;
use magnetar_core::model::Category;
use magnetar_core::store::{Store, keys};
use magnetar_server::PgStore;
use magnetar_server::db::stats::Publishers;
use magnetar_server::db::{graphs, user};
use magnetar_server::liveness::LivenessService;
use sqlx::PgPool;

fn key(n: u64) -> Key32 {
    hex64(n).parse().unwrap()
}

/// Publishers 1 (two torrents), 2 and 3; 1 has a name and a score. Returns the id of torrent 1.
async fn corpus(pool: &PgPool) -> i64 {
    let mut first = 0;
    for (id, pk) in [(1u64, 1u64), (2, 1), (3, 2), (4, 3)] {
        let t = torrent(id, pk, NOW - id as i64, id, "Some.Film.2023.1080p").cat(Category::Video);
        let l = listing(pool, t).await;
        if id == 1 {
            first = l.torrent_id;
        }
    }
    let factors = r#"[{"code":"AGE","delta":10,"detail":"old account","evidence":[]}]"#;
    sqlx::query(
        "INSERT INTO trust_cache (pubkey, score, factors, computed_at, graph_version)
         VALUES ($1, 60, $2::jsonb, to_timestamp(0), 1)",
    )
    .bind(key(1))
    .bind(factors)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO profiles (pubkey, name, created_unix) VALUES ($1, 'alice', 0)")
        .bind(key(1))
        .execute(pool)
        .await
        .unwrap();
    first
}

async fn follow(pool: &PgPool, pairs: &[(u64, u64)]) {
    for (a, b) in pairs {
        sqlx::query("INSERT INTO follows VALUES ($1, $2)")
            .bind(key(*a))
            .bind(key(*b))
            .execute(pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn web_of_trust() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.user;
    corpus(pool).await;
    follow(pool, &[(1, 2)]).await;
    let publishers = Publishers::default();
    let g = graphs::wot(pool, &publishers).await.unwrap();
    assert_eq!((g.nodes.len(), g.edges.len()), (3, 1), "no root");
    assert_eq!(g.nodes[0].label, "alice");
    assert_eq!(g.nodes[0].score, Some(60));

    // The root as the API stores it.
    let root = serde_json::to_string(&hex64(100)).unwrap();
    user::set_setting(pool, keys::TRUST_ROOT, &root)
        .await
        .unwrap();
    follow(pool, &[(100, 101), (100, 2), (101, 1), (100, 555)]).await;
    let g = graphs::wot(pool, &publishers).await.unwrap();
    assert_eq!(g.nodes[0].kind, "root");
    assert!(g.edges.len() >= 4);
}

#[tokio::test]
async fn relays_and_swarm() {
    let Some(db) = test_db().await else { return };
    let pools = db.pools().await;
    let pool = &pools.user;
    let first = corpus(pool).await;
    for (pk, url, write) in [
        (1u64, "wss://r1", true),
        (2, "wss://r1", true),
        (1, "wss://r2", true),
        (2, "wss://r3", false),
    ] {
        sqlx::query("INSERT INTO relay_lists VALUES ($1, $2, true, $3)")
            .bind(key(pk))
            .bind(url)
            .bind(write)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO relays (url, source, last_ok_at, events_found)
         VALUES ('wss://r1', 'seed', to_timestamp($1), 12)",
    )
    .bind(NOW - 7200)
    .execute(pool)
    .await
    .unwrap();
    let publishers = Publishers::default();
    let g = graphs::relays(pool, &publishers, NOW).await.unwrap();
    assert_eq!(g.edges.len(), 3);
    assert!(g.nodes[0].detail.iter().any(|d| d == "answered 2 h ago"));

    // The swarm of a torrent as its page reads it.
    checked(pool, first, 12).await;
    let store = PgStore::new(pools.clone());
    let now = magnetar_core::now();
    let detail = store.torrent_detail(&ih(1), now).await.unwrap().unwrap();
    assert_eq!(detail.liveness.as_ref().unwrap().seeders, Some(12));
    let svc = LivenessService::default();
    let tracker = |url: &str| svc.tracker_state(url);
    let g = graphs::swarm(pool, &publishers, detail, tracker, &ih(1), now)
        .await
        .unwrap();
    assert_eq!(g.nodes[0].kind, "torrent");
    assert!(
        g.nodes[0]
            .detail
            .iter()
            .any(|d| d.starts_with("12 seeders"))
    );
    assert!(g.nodes.iter().any(|n| n.label == "alice"));
}
