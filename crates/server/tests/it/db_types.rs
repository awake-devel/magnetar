//! The column types of `magnetar_server::db` against real columns.

use crate::common::*;

use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::model::TorrentFile;
use magnetar_server::db::files;
use magnetar_server::db::types::{Imdb, Ts};

#[tokio::test]
async fn hashes_are_bytea() {
    let Some(db) = test_db().await else { return };
    let hashes = [InfoHash([0; 20]), InfoHash([0xff; 20]), InfoHash([7; 20])];
    sqlx::query(
        "INSERT INTO blocked_infohashes (infohash, rule_version, origin)
         SELECT h, 1, 'dht' FROM unnest($1) h",
    )
    .bind(&hashes[..])
    .execute(db.pool())
    .await
    .unwrap();
    // Rust and Postgres sort them alike: locks are taken in this order (rule 21a).
    let mut sorted = hashes.to_vec();
    sorted.sort();
    let read: Vec<InfoHash> =
        sqlx::query_scalar("SELECT infohash FROM blocked_infohashes ORDER BY infohash")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(read, sorted);
    let (hex, array, none): (String, Vec<InfoHash>, Option<InfoHash>) = sqlx::query_as(
        "SELECT encode($1, 'hex'), ARRAY(SELECT infohash FROM blocked_infohashes
                WHERE infohash = $1), NULL::bytea",
    )
    .bind(hashes[2])
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(hex, hashes[2].to_string());
    assert_eq!((array, none), (vec![hashes[2]], None));

    let id = Key32([9; 32]);
    sqlx::query("INSERT INTO blocked_events (id) VALUES ($1)")
        .bind(id)
        .execute(db.pool())
        .await
        .unwrap();
    let back: Key32 = sqlx::query_scalar("SELECT id FROM blocked_events")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(back, id);
    let wrong: Result<InfoHash, _> = sqlx::query_scalar("SELECT id FROM blocked_events")
        .fetch_one(db.pool())
        .await;
    let e = wrong.unwrap_err().to_string();
    assert!(e.contains("infohash has 32 bytes, not 20"), "{e}");
}

#[tokio::test]
async fn seconds_are_timestamptz() {
    let Some(db) = bare_db().await else { return };
    for (secs, text) in [
        (0, "1970-01-01 00:00:00+00"),
        (946_684_799, "1999-12-31 23:59:59+00"),
        (NOW, "2026-09-21 14:13:20+00"),
    ] {
        let (same, back): (bool, Ts) = sqlx::query_as("SELECT $1 = $2::text::timestamptz, $1")
            .bind(Ts(secs))
            .bind(text)
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert!(same, "{secs}");
        assert_eq!(back, Ts(secs));
    }
    // The fraction is cut downwards on both sides of the epochs, in both wire formats.
    let sql = "SELECT '1969-12-31 23:59:59.7+00'::timestamptz";
    let cut: Ts = sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap();
    assert_eq!(cut, Ts(-1));
    let row = sqlx::Executor::fetch_one(db.pool(), sqlx::raw_sql(sql))
        .await
        .unwrap();
    assert_eq!(sqlx::Row::get::<Ts, _>(&row, 0), Ts(-1));

    let many = vec![Some(Ts(5)), None];
    let back: Vec<Option<Ts>> = sqlx::query_scalar("SELECT $1")
        .bind(&many)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(back, many);
    // Errors, not a panic and not another date.
    let end: Result<Ts, _> = sqlx::query_scalar("SELECT 'infinity'::timestamptz")
        .fetch_one(db.pool())
        .await;
    assert!(end.is_err());
    let far: Result<Ts, _> = sqlx::query_scalar("SELECT $1")
        .bind(Ts(i64::MAX))
        .fetch_one(db.pool())
        .await;
    assert!(far.is_err());
}

#[tokio::test]
async fn imdb_ids_are_integers() {
    let Some(db) = test_db().await else { return };
    let id = Imdb::parse("tt0133093").unwrap();
    sqlx::query("INSERT INTO media (imdb, kind, title) VALUES ($1, 'movie', 't')")
        .bind(id)
        .execute(db.pool())
        .await
        .unwrap();
    let (n, back, all): (i32, Imdb, Vec<Imdb>) = sqlx::query_as(
        "SELECT imdb, imdb, array_agg(imdb) OVER () FROM media WHERE imdb = ANY ($1)",
    )
    .bind(vec![id])
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!((n, back, all), (133_093, id, vec![id]));
    let zero: Result<Imdb, _> = sqlx::query_scalar("SELECT 0").fetch_one(db.pool()).await;
    assert!(zero.is_err());
}

/// The CHECK of `torrent_files` counts the paths by splitting them at newlines.
#[tokio::test]
async fn file_lists_pass_the_checks_of_their_table() {
    let Some(db) = test_db().await else { return };
    let f = |path: &str, size| TorrentFile {
        path: path.into(),
        size,
    };
    let list = [
        f("a\nb.mkv", Some(5)),
        f("", None),
        f("\0", Some(u64::MAX)),
        f("d\\{},\"é\r", Some(1)),
    ];
    let (paths, sizes) = files::encode(&list);
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO torrents (first_seen_at, first_source, infohash)
         VALUES ($1, 1, $2) RETURNING id",
    )
    .bind(Ts(NOW))
    .bind(InfoHash([1; 20]))
    .fetch_one(db.pool())
    .await
    .unwrap();
    // Variant 0 as one row, variant 1 as a batch statement passes the sizes.
    sqlx::query(
        "INSERT INTO torrent_files VALUES ($1, 0, $2, $3), ($1, 1, $2, $4::text::bigint[])",
    )
    .bind(id)
    .bind(&paths)
    .bind(&sizes)
    .bind(files::sizes_literal(&sizes))
    .execute(db.pool())
    .await
    .unwrap();
    let rows: Vec<(String, Vec<Option<i64>>)> =
        sqlx::query_as("SELECT paths, sizes FROM torrent_files ORDER BY variant")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(rows.len(), 2);
    for (paths, sizes) in rows {
        assert_eq!(
            files::decode(&paths, &sizes),
            [
                f("a b.mkv", Some(5)),
                f("_", None),
                f("_", Some(i64::MAX as u64)),
                f("d\\{},\"é\r", Some(1)),
            ]
        );
    }
}
