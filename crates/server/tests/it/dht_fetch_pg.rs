//! What a fetched dict is cut to before it is written (needs MAGNETAR_TEST_DATABASE_URL, else
//! SKIPPED). Everything else about storing fetched dicts is in `db_torrents` and `db_persist`.

use crate::common;

use common::fixtures::{fetched, hash};
use common::*;
use magnetar_core::dht::Via;
use magnetar_core::metainfo::info::DISPLAY_MAX;
use magnetar_server::db::persist::{End, FetchResult, persist};
use magnetar_server::db::torrents::Supply;
use magnetar_server::dht::screen::global_screen;

/// A name and a path far over the cap, as the parser would never hand them out: the writer cuts
/// both, and the dict is stored.
#[tokio::test]
async fn an_uncapped_name_is_stored_capped() {
    install_test_blocklist();
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let huge: String = (0..300_000).map(|i| format!("w{i:06} ")).collect();
    let path = "p".repeat(3 * DISPLAY_MAX);
    let item = FetchResult {
        sighted: hash(1),
        via: Via::Sample,
        peers_seen: 3,
        end: End::Dict(Box::new(fetched(1, &huge, &[(&path, 1)]))),
    };
    let screen = global_screen().unwrap();
    let o = persist(pool, &[item], Some(screen.as_ref()), Supply::default())
        .await
        .unwrap();
    assert_eq!((o.stored, o.row_errors), (1, 0));
    let title: String = sqlx::query_scalar("SELECT title FROM torrents")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(title.len() <= DISPLAY_MAX && title.starts_with("w000000 w000001 "));
    let detail = db.serve_store().await;
    let d = magnetar_core::store::Store::torrent_detail(&detail, &ih(1), magnetar_core::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.files[0].path.len(), DISPLAY_MAX);
}
