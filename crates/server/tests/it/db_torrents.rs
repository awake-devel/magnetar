//! `magnetar_server::db::torrents` (`common::test_db`).

use std::collections::HashMap;

use crate::common::fixtures::*;
use crate::common::*;

use magnetar_core::dht::Via;
use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::model::Category;
use magnetar_core::release::ReleaseAttrs;
use magnetar_server::db::jobs::{Attrs, Walk};
use magnetar_server::db::pools::repeat_on_deadlock;
use magnetar_server::db::torrents::{
    Claim, Dict, FILES_MAX, ForgetReport, StoredDict, Supply, block, forget_dicts, forget_worker,
    ids_of, insert_dicts, refresh_attrs, requeue,
};
use sqlx::types::Json;
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

const FILM: &str = "Some.Film.2020.1080p.BluRay.x264-GRP";
const MKV: &[(&str, u64)] = &[("film.mkv", 1_500_000_000), ("film.fr.srt", 1000)];

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {sql}")))
        .fetch_one(pool)
        .await
        .unwrap()
}

pub async fn attrs(pool: &PgPool, id: i64) -> ReleaseAttrs {
    let a: Json<ReleaseAttrs> = sqlx::query_scalar("SELECT attrs FROM torrents WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    a.0
}

/// Matchers that will look at the torrent again.
pub async fn queued(pool: &PgPool, id: i64) -> Vec<i16> {
    sqlx::query_scalar(
        "SELECT matcher FROM enrich_retry WHERE torrent_id = $1 AND attempts = 0 AND due_at <= now()
         ORDER BY matcher",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn store(pool: &PgPool, dicts: &[Dict], from: Supply<'_>) -> Vec<StoredDict> {
    let mut tx = pool.begin().await.unwrap();
    let mut s = insert_dicts(&mut tx, dicts, from).await.unwrap();
    tx.commit().await.unwrap();
    s.sort_by_key(|s| s.id);
    s
}

/// No torrent without its schedule, its attributes or a source, whatever a test did, and the walk
/// `attrs` finds nothing to write: ingest took the name that the walk takes.
pub async fn whole(pool: &PgPool) {
    let bad: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM torrents t WHERE attrs IS NULL
            OR NOT EXISTS (SELECT 1 FROM liveness l WHERE l.torrent_id = t.id)
            OR (fetched_at IS NULL AND NOT EXISTS (SELECT 1 FROM listings l WHERE l.torrent_id = t.id))",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(bad, 0);
    let (mut walk, mut at) = (Attrs::default(), 0);
    while let Some(last) = walk.step(pool, at).await.unwrap() {
        at = last;
    }
    assert_eq!(walk.written, 0, "attributes of another name");
}

/// First and last sighting `days` ago.
async fn sighted(pool: &PgPool, n: u64, days: i32) {
    sqlx::query(
        "INSERT INTO dht_seen (infohash, first_seen_at, last_seen_at, next_attempt_at, via, status)
         VALUES ($1, now() - make_interval(days => $2), now(), now(), 1, 0)",
    )
    .bind(hash(n))
    .bind(days)
    .execute(pool)
    .await
    .unwrap();
}

/// Days since the first sighting.
async fn seen_days(pool: &PgPool, id: i64) -> i32 {
    sqlx::query_scalar(
        "SELECT round(extract(epoch FROM now() - first_seen_at) / 86400)::int FROM torrents
         WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Delete the event with its listing, and let the torrent follow the names that are left.
async fn unlist_in(conn: &mut PgConnection, event: u64, torrent_id: i64) {
    sqlx::query("DELETE FROM events WHERE id = $1")
        .bind(hex64(event).parse::<Key32>().unwrap())
        .execute(&mut *conn)
        .await
        .unwrap();
    refresh_attrs(conn, &[torrent_id]).await.unwrap();
}

#[tokio::test]
async fn a_dict_is_stored_with_all_that_belongs_to_it() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO dht_seen (infohash, first_seen_at, last_seen_at, next_attempt_at, via, status)
         VALUES ($1, to_timestamp(1700000000), now(), now(), 1, 0)",
    )
    .bind(hash(1))
    .execute(pool)
    .await
    .unwrap();
    let (d, class) = Dict::new(&fetched(1, FILM, MKV), Via::Announce, 0);
    assert_eq!((class.category, class.adult()), (Category::Video, false));
    let from = Supply {
        worker: Some("eee"),
        ..Default::default()
    };
    let s = store(pool, &[d], from).await;
    assert_eq!((s.len(), s[0].sighted, s[0].fresh), (1, hash(1), true));
    let id = s[0].id;
    assert_eq!(
        ids_of(pool, &[hash(1), hash(2)]).await.unwrap(),
        HashMap::from([(hash(1), id)])
    );
    type Row = (String, String, String, String, i64, i32, i16, i64);
    let row: Row = sqlx::query_as(
        "SELECT title, category, discovered_via, supplied_by, total_size, file_count, first_source,
                extract(epoch FROM first_seen_at)::bigint
         FROM torrents WHERE id = $1 AND fetched_at = added_at",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let t = |s: &str| s.to_string();
    assert_eq!(
        row,
        (
            t(FILM),
            t("video"),
            t("announce"),
            t("eee"),
            1_500_001_000,
            2,
            2,
            1_700_000_000
        )
    );
    let a = attrs(pool, id).await;
    assert_eq!(a.resolution.as_deref(), Some("1080p"));
    assert_eq!(a.subtitles, ["fr"], "from the files");
    assert_eq!(
        file_lists(pool, id).await,
        [(0, vec![t("film.mkv"), t("film.fr.srt")])]
    );
    // One peer served the dict, whatever the fetcher counted.
    let (lane, peers, later): (i16, i32, bool) = sqlx::query_as(
        "SELECT lane, dht_peers_est, due_at >= now() + interval '6 days' FROM liveness
         WHERE torrent_id = $1 AND source = 'discovery' AND checked_at IS NULL",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((lane, peers, later), (0, 1, true));
    assert!(queued(pool, id).await.is_empty(), "the followers see it");
    let d = deltas(pool).await;
    assert_eq!(
        (
            d["torrents"],
            d["dht_stored_announce"],
            d["dht_torrents_added"]
        ),
        (1, 1, 1)
    );
    // A second time: nothing is written, nothing counted.
    assert!(store(pool, &[dict(1, "Other", MKV)], from).await.is_empty());
    assert!(deltas(pool).await.is_empty());
    whole(pool).await;
}

#[tokio::test]
async fn dicts_that_are_left_out() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ($1, 1, 'worker')",
    )
    .bind(hash(1))
    .execute(pool)
    .await
    .unwrap();
    // A hybrid whose v1 hash is listed, seen by its v2 hash.
    let known = listing(pool, torrent(1, 1, NOW, 2, "Listed").files(MKV)).await;
    let hybrid = |v2: u64| {
        let mut f = fetched(2, "Hybrid", MKV);
        f.sighted = hash(v2).0;
        f.v2 = Some([9; 32]);
        Dict::new(&f, Via::GetPeers, 2).0
    };
    // Two hashes of one new hybrid in the same batch: ON CONFLICT cannot touch a row twice.
    let mut twin = fetched(3, "Second", MKV);
    twin.sighted = hash(300).0;
    let batch = [
        dict(1, "Blocked", MKV),
        hybrid(200),
        dict(3, "First", MKV),
        Dict::new(&twin, Via::Sample, 1).0,
    ];
    let s = store(pool, &batch, Supply::default()).await;
    assert_eq!(s.iter().map(|s| s.sighted).collect::<Vec<_>>(), [hash(3)]);
    let title: String = sqlx::query_scalar("SELECT title FROM torrents WHERE infohash = $1")
        .bind(hash(3))
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(title, "First", "the first of the two");
    let known_too = Supply {
        fetch_known: true,
        ..Default::default()
    };
    let s = store(pool, &[hybrid(200)], known_too).await;
    assert_eq!(
        s,
        [StoredDict {
            sighted: hash(200),
            id: known.torrent_id,
            fresh: false
        }]
    );
    assert!(store(pool, &[], known_too).await.is_empty());
    whole(pool).await;
}

/// Values at the edge of the columns do not cost the torrent, or the batch it is in.
#[tokio::test]
async fn odd_dicts_are_stored() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let mut negative = fetched(1, "Negative\0 piece length", MKV);
    negative.info.piece_length = Some(-1);
    let mut huge = fetched(2, &"é".repeat(3000), MKV);
    huge.info.total_size = u64::MAX;
    let names: Vec<String> = (0..FILES_MAX + 1).map(|i| format!("{i}.jpg")).collect();
    let many: Vec<(&str, u64)> = names.iter().map(|n| (n.as_str(), 1)).collect();
    let batch = [
        Dict::new(&negative, Via::Sample, usize::MAX).0,
        Dict::new(&huge, Via::Sample, 1).0,
        dict(3, "Pictures", &many),
        dict(4, "No file at all", &[]),
        dict(5, "Names", &[("a\nb.mkv", 1), ("", 2), ("c\0.srt", 3)]),
    ];
    let s = store(pool, &batch, Supply::default()).await;
    assert_eq!(s.len(), 5);
    let rows: Vec<(i32, Option<i32>, i32)> = sqlx::query_as(
        "SELECT file_count, piece_length, octet_length(title) FROM torrents ORDER BY infohash",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows[0], (2, None, 21));
    assert_eq!(rows[1].2, 1024);
    assert_eq!(rows[2].0, FILES_MAX as i32 + 1);
    let ids = ids_of(pool, &[hash(3), hash(4), hash(5)]).await.unwrap();
    assert_eq!(file_lists(pool, ids[&hash(3)]).await[0].1.len(), FILES_MAX);
    assert!(file_lists(pool, ids[&hash(4)]).await.is_empty());
    assert_eq!(
        file_lists(pool, ids[&hash(5)]).await[0].1,
        ["a b.mkv", "_", "c.srt"]
    );
    whole(pool).await;
}

/// Listing first, dict later: the torrent keeps its first name's attributes and its date, and both
/// matchers look again, because their followers may have passed it.
#[tokio::test]
async fn a_listed_torrent_gets_its_dict() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let l = listing(
        pool,
        torrent(1, 1, NOW - 9, 1, "Nostr.Name.720p").cat(Category::Video),
    )
    .await;
    assert!(l.fresh && l.files_variant.is_none());
    assert!(queued(pool, l.torrent_id).await.is_empty());
    let (lane, due): (i16, i64) = sqlx::query_as(
        "SELECT lane, extract(epoch FROM due_at)::bigint FROM liveness WHERE torrent_id = $1",
    )
    .bind(l.torrent_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(lane, 1);
    assert!(due <= magnetar_core::now());
    deltas(pool).await;
    let backfill = Supply {
        backfill: true,
        ..Default::default()
    };
    let s = store(pool, &[dict(1, FILM, MKV)], backfill).await;
    assert_eq!((s[0].id, s[0].fresh), (l.torrent_id, false));
    assert_eq!(queued(pool, l.torrent_id).await, [1, 2]);
    assert_eq!(
        attrs(pool, l.torrent_id).await.resolution.as_deref(),
        Some("720p")
    );
    let (source, lane): (i16, i16) = sqlx::query_as(
        "SELECT t.first_source, l.lane FROM torrents t JOIN liveness l ON l.torrent_id = t.id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((source, lane), (1, 1), "the schedule stays");
    // D118: fetched again for a probe, not discovered.
    let d = deltas(pool).await;
    assert_eq!(d, HashMap::from([("probe_backfill_dht_rows".into(), 1)]));
    whole(pool).await;
}

/// The caller deletes the row of `dht_seen` after the dict is stored: its date, when it is the older
/// one, must be in the torrent by then.
#[tokio::test]
async fn a_listed_torrent_keeps_its_oldest_sighting() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let now = magnetar_core::now();
    // Listed 5 days ago; the DHT saw it before, after, or has no row left.
    for (n, dht, want) in [(1, Some(9), 9), (2, Some(2), 5), (3, None, 5)] {
        if let Some(days) = dht {
            sighted(pool, n, days).await;
        }
        let t = torrent(n, n, now - 5 * 86_400, n, "Nostr.Name.720p");
        let id = listing(pool, t).await.torrent_id;
        assert_eq!(seen_days(pool, id).await, 5);
        assert_eq!(dht_torrent(pool, n, FILM, MKV).await, id);
        assert_eq!(seen_days(pool, id).await, want, "torrent {n}");
    }
    whole(pool).await;
}

/// Nostr first, then the dict, then the last listing goes: the dict names the torrent until the next
/// listing comes. Two of them come at once: the one stored first counts, as in the walk.
#[tokio::test]
async fn a_new_listing_names_a_torrent_that_lost_its_listings() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let named = |n: u64, t: &str| torrent(n, n, NOW, 1, t).cat(Category::Video);
    let id = listing(&pool, named(1, "First.Name.720p")).await.torrent_id;
    dht_torrent(&pool, 1, FILM, MKV).await;
    let mut tx = pool.begin().await.unwrap();
    unlist_in(&mut tx, 1, id).await;
    tx.commit().await.unwrap();
    assert_eq!(attrs(&pool, id).await.resolution.as_deref(), Some("1080p"));
    whole(&pool).await;

    let mut a = pool.begin().await.unwrap();
    listing_in(&mut a, named(2, "Second.Name.480p")).await;
    let mut b = pool.begin().await.unwrap();
    let pid = backend_pid(&mut b).await;
    let third = named(3, "Third.Name.2160p");
    let task = tokio::spawn(async move {
        listing_in(&mut b, third).await;
        b.commit().await.unwrap();
    });
    until_blocked(&pool, pid).await;
    a.commit().await.unwrap();
    task.await.unwrap();
    assert_eq!(count(&pool, "listings").await, 2);
    assert_eq!(attrs(&pool, id).await.resolution.as_deref(), Some("480p"));
    whole(&pool).await;
}

/// The same, while the last listing is being deleted: the new one waits, then names the torrent.
#[tokio::test]
async fn a_new_listing_while_the_last_one_of_a_dict_goes() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let named = |n: u64, t: &str| torrent(n, n, NOW, 1, t).cat(Category::Video);
    let id = listing(&pool, named(1, "First.Name.720p")).await.torrent_id;
    dht_torrent(&pool, 1, FILM, MKV).await;
    let mut del = pool.begin().await.unwrap();
    unlist_in(&mut del, 1, id).await;
    let mut add = pool.begin().await.unwrap();
    let pid = backend_pid(&mut add).await;
    let second = named(2, "Second.Name.480p");
    let task = tokio::spawn(async move {
        let l = listing_in(&mut add, second).await;
        add.commit().await.unwrap();
        l
    });
    until_blocked(&pool, pid).await;
    del.commit().await.unwrap();
    assert_eq!(task.await.unwrap().torrent_id, id);
    assert_eq!(attrs(&pool, id).await.resolution.as_deref(), Some("480p"));
    whole(&pool).await;
}

/// Dict first, listing later. The listing may use the dict's list; another list gets a number of its
/// own, once.
#[tokio::test]
async fn a_dht_torrent_gets_listings() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let id = dht_torrent(pool, 1, FILM, MKV).await;
    sqlx::query("INSERT INTO enrich_retry (torrent_id, matcher, attempts, due_at) VALUES ($1, 1, 4, now() + interval '28 days')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    let other = &[("else.mkv", 5)][..];
    let mut variants = Vec::new();
    for (event, files) in [
        (1, MKV),
        (2, other),
        (3, other),
        (4, &[][..]),
        (5, &[("x", 1)]),
    ] {
        let t = torrent(event, event, NOW - 5, 1, "Nostr.Name.720p").files(files);
        let l = listing(pool, t).await;
        assert_eq!((l.torrent_id, l.fresh), (id, false));
        variants.push(l.files_variant);
    }
    assert_eq!(variants, [Some(0), Some(1), Some(1), None, Some(2)]);
    assert_eq!(file_lists(pool, id).await.len(), 3);
    assert_eq!(queued(pool, id).await, [1, 2], "from zero again");
    assert_eq!(attrs(pool, id).await.resolution.as_deref(), Some("1080p"));
    // The older date wins; a date in the future is now.
    let first = async || -> i64 {
        sqlx::query_scalar("SELECT extract(epoch FROM first_seen_at)::bigint FROM torrents")
            .fetch_one(pool)
            .await
            .unwrap()
    };
    let before = first().await;
    listing(pool, torrent(6, 6, i64::MAX, 1, "Future")).await;
    assert_eq!(first().await, before);
    listing(pool, torrent(7, 7, 1_600_000_000, 1, "Old")).await;
    assert_eq!(first().await, 1_600_000_000);
    whole(pool).await;
}

/// The infohash of an event that is not hex is refused before the database sees it.
#[test]
fn a_claim_needs_an_infohash() {
    let mut p = torrent(1, 1, NOW, 1, "T").p;
    assert!(Claim::new(&p).is_ok());
    p.infohash = "zz".into();
    assert!(Claim::new(&p).is_err());
}

/// Two connections store the same new torrent. The second waits, gets no row from its first
/// statement (its snapshot is older than the torrent), and finds it with the second.
#[tokio::test]
async fn a_torrent_that_another_transaction_is_adding() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let mut first = pool.begin().await.unwrap();
    let a = listing_in(&mut first, torrent(1, 1, NOW - 100, 1, "A").files(MKV)).await;
    let mut second = pool.begin().await.unwrap();
    let pid = backend_pid(&mut second).await;
    let task = tokio::spawn(async move {
        let b = listing_in(&mut second, torrent(2, 2, NOW - 50, 1, "B").files(MKV)).await;
        second.commit().await.unwrap();
        b
    });
    until_blocked(&pool, pid).await;
    first.commit().await.unwrap();
    let b = task.await.unwrap();
    assert_eq!((b.torrent_id, b.fresh), (a.torrent_id, false));
    assert_eq!(
        b.files_variant, a.files_variant,
        "the same list is stored once"
    );
    assert_eq!(count(&pool, "listings").await, 2);
    assert_eq!(queued(&pool, a.torrent_id).await, [1, 2]);
}

/// Schema plan, 4a: the last listing goes while another connection adds one. Added first: the
/// deletion waits, then sees the new listing.
#[tokio::test]
async fn a_listing_added_while_the_last_one_is_deleted() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let old = listing(&pool, torrent(1, 1, NOW - 9, 1, "Old")).await;
    let mut add = pool.begin().await.unwrap();
    let new = listing_in(&mut add, torrent(2, 2, NOW - 5, 1, "New")).await;
    let mut del = pool.begin().await.unwrap();
    let pid = backend_pid(&mut del).await;
    let task = tokio::spawn(async move {
        sqlx::query("DELETE FROM events WHERE id = $1")
            .bind(hex64(1).parse::<Key32>().unwrap())
            .execute(&mut *del)
            .await
            .unwrap();
        del.commit().await.unwrap();
    });
    until_blocked(&pool, pid).await;
    add.commit().await.unwrap();
    task.await.unwrap();
    assert_eq!(new.torrent_id, old.torrent_id);
    let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM listings")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, [new.listing_id]);
    whole(&pool).await;
    assert_eq!(count(&pool, "torrents").await, 1);
}

/// Deleted first: the torrent goes, and the listing that waited brings a new one.
#[tokio::test]
async fn a_listing_added_after_the_last_one_was_deleted() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let old = listing(&pool, torrent(1, 1, NOW - 9, 1, "Old")).await;
    let mut del = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM events")
        .execute(&mut *del)
        .await
        .unwrap();
    let mut add = pool.begin().await.unwrap();
    let pid = backend_pid(&mut add).await;
    let task = tokio::spawn(async move {
        let l = listing_in(&mut add, torrent(2, 2, NOW - 5, 1, "New")).await;
        add.commit().await.unwrap();
        l
    });
    until_blocked(&pool, pid).await;
    del.commit().await.unwrap();
    let new = task.await.unwrap();
    assert!(new.fresh && new.torrent_id != old.torrent_id);
    assert_eq!(count(&pool, "listings").await, 1);
    whole(&pool).await;
}

/// Deleted and listed again by another transaction, with an older date, so that nothing about the new
/// row changes: the listing that waited goes to the new torrent, not to the dead one it had read.
#[tokio::test]
async fn a_listing_added_after_its_torrent_was_replaced() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let old = listing(&pool, torrent(1, 1, NOW - 9, 1, "Old")).await;
    let mut other = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM events")
        .execute(&mut *other)
        .await
        .unwrap();
    let again = listing_in(&mut other, torrent(2, 1, NOW - 9, 1, "Again")).await;
    let mut add = pool.begin().await.unwrap();
    let pid = backend_pid(&mut add).await;
    let task = tokio::spawn(async move {
        let l = listing_in(&mut add, torrent(3, 2, NOW - 5, 1, "New")).await;
        add.commit().await.unwrap();
        l
    });
    until_blocked(&pool, pid).await;
    other.commit().await.unwrap();
    let new = task.await.unwrap();
    assert!(!new.fresh && again.torrent_id != old.torrent_id);
    assert_eq!(new.torrent_id, again.torrent_id);
    assert_eq!(count(&pool, "listings").await, 2);
    whole(&pool).await;
}

#[tokio::test]
async fn a_forgotten_dict_leaves_what_a_publisher_said() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let listed = dht_torrent(pool, 1, FILM, MKV).await;
    let alone = dht_torrent(pool, 2, FILM, MKV).await;
    let other = dht_torrent(pool, 3, FILM, MKV).await;
    let l = listing(
        pool,
        torrent(1, 1, NOW - 9, 1, "Nostr.Name.720p").files(MKV),
    )
    .await;
    listing(
        pool,
        torrent(2, 2, NOW - 99, 1, "Later.Name.480p").files(&[("y", 1)]),
    )
    .await;
    assert_eq!(l.files_variant, Some(0));
    sqlx::query("DELETE FROM enrich_retry")
        .execute(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let kept = forget_dicts(&mut tx, &[alone, listed]).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(kept, [listed]);
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM torrents ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(ids, [listed, other]);
    // From the listing stored first, not from the oldest date.
    assert_eq!(
        attrs(pool, listed).await.resolution.as_deref(),
        Some("720p")
    );
    let paths: String = sqlx::query_scalar(
        "SELECT paths FROM torrent_rows WHERE torrent_id = $1 AND listing_id = $2",
    )
    .bind(listed)
    .bind(l.listing_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(paths, "film.mkv\nfilm.fr.srt", "the shared list stays");
    assert_eq!(queued(pool, listed).await, [1, 2]);
    assert!(queued(pool, other).await.is_empty());
    whole(pool).await;
    // The dict can come back, and names the torrent again.
    assert_eq!(dht_torrent(pool, 1, FILM, MKV).await, listed);
    assert_eq!(
        attrs(pool, listed).await.resolution.as_deref(),
        Some("1080p")
    );
    whole(pool).await;
}

/// The dict of a torrent is forgotten while another connection lists it.
#[tokio::test]
async fn a_dict_forgotten_while_a_listing_is_added() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let id = dht_torrent(&pool, 1, FILM, MKV).await;
    let mut add = pool.begin().await.unwrap();
    listing_in(
        &mut add,
        torrent(1, 1, NOW, 1, "Nostr.Name.720p").files(MKV),
    )
    .await;
    let mut forget = pool.begin().await.unwrap();
    let pid = backend_pid(&mut forget).await;
    let task = tokio::spawn(async move {
        let kept = forget_dicts(&mut forget, &[id]).await.unwrap();
        forget.commit().await.unwrap();
        kept
    });
    until_blocked(&pool, pid).await;
    add.commit().await.unwrap();
    assert_eq!(task.await.unwrap(), [id]);
    assert_eq!(attrs(&pool, id).await.resolution.as_deref(), Some("720p"));
    whole(&pool).await;
}

/// After listings were deleted for what they say, the attributes come from what is left.
#[tokio::test]
async fn attributes_follow_the_names_that_are_left() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let a = listing(pool, torrent(1, 1, NOW, 1, "First.Name.720p")).await;
    listing(pool, torrent(2, 2, NOW - 50, 1, "Second.Name.480p")).await;
    let refresh = async || {
        let mut tx = pool.begin().await.unwrap();
        let n = refresh_attrs(&mut tx, &[a.torrent_id]).await.unwrap();
        tx.commit().await.unwrap();
        n
    };
    assert_eq!(refresh().await, 0, "nothing was removed");
    sqlx::query("DELETE FROM listings WHERE id = $1")
        .bind(a.listing_id)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(refresh().await, 1);
    assert_eq!(
        attrs(pool, a.torrent_id).await.resolution.as_deref(),
        Some("480p")
    );
}

#[tokio::test]
async fn a_leaked_worker_token() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    // More than one batch, with the dicts of another worker in between.
    let of = |w: &'static str| Supply {
        worker: Some(w),
        ..Default::default()
    };
    for chunk in 0..6u64 {
        let dicts: Vec<Dict> = (0..200)
            .map(|i| dict(1000 + chunk * 200 + i, FILM, MKV))
            .collect();
        store(pool, &dicts, of(if chunk % 2 == 0 { "bad" } else { "eee" })).await;
    }
    let l = listing(pool, torrent(1, 1, NOW, 1000, "Nostr.Name.720p").files(MKV)).await;
    let probe = "INSERT INTO probes (torrent_id, bytes_in, probe_version, files_probed,
             files_verified, status, supplied_by, files)
         SELECT id, 1, 1, 1, 1, 'ok', $1, '[]' FROM torrents WHERE infohash = ANY($2)";
    // The bad worker probed two torrents of the other one; the other one probed one of its own.
    for (worker, hashes) in [("bad", [1200, 1201]), ("eee", [1202, 1203])] {
        sqlx::query(probe)
            .bind(worker)
            .bind(hashes.map(hash).to_vec())
            .execute(pool)
            .await
            .unwrap();
    }
    let report = forget_worker(pool, "bad").await.unwrap();
    assert_eq!(
        report,
        ForgetReport {
            dicts: 600,
            kept: 1,
            probes: 2
        }
    );
    assert_eq!(count(pool, "torrents").await, 601);
    assert_eq!(count(pool, "torrents WHERE supplied_by = 'bad'").await, 0);
    assert_eq!(count(pool, "probes WHERE supplied_by = 'eee'").await, 2);
    assert_eq!(
        attrs(pool, l.torrent_id).await.resolution.as_deref(),
        Some("720p")
    );
    whole(pool).await;
    assert_eq!(
        forget_worker(pool, "bad").await.unwrap(),
        ForgetReport::default()
    );
}

/// D53, D113: the hash stays, the names go; a verdict of the server replaces a worker's word.
#[tokio::test]
async fn a_blocked_infohash_loses_its_dict() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    dht_torrent(pool, 1, FILM, MKV).await;
    let listed = dht_torrent(pool, 2, FILM, MKV).await;
    listing(pool, torrent(1, 1, NOW, 2, "Nostr.Name.720p")).await;
    for (h, origin) in [(3, "worker"), (4, "nostr")] {
        sqlx::query(
            "INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ($1, 1, $2)",
        )
        .bind(hash(h))
        .bind(origin)
        .execute(pool)
        .await
        .unwrap();
    }
    let mut tx = pool.begin().await.unwrap();
    let hashes = [4, 3, 2, 1, 1].map(hash);
    block(&mut tx, &hashes, 7, "dht").await.unwrap();
    // Rule 28, on whatever pool.
    let durable: String = sqlx::query_scalar("SHOW synchronous_commit")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(durable, "on");
    tx.commit().await.unwrap();
    let rows: Vec<(InfoHash, i16, String)> = sqlx::query_as(
        "SELECT infohash, rule_version, origin FROM blocked_infohashes ORDER BY infohash",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let t = |s: &str| s.to_string();
    assert_eq!(
        rows,
        [
            (hash(1), 7, t("dht")),
            (hash(2), 7, t("dht")),
            (hash(3), 7, t("dht")),
            (hash(4), 1, t("nostr")),
        ]
    );
    let left: Vec<(i64, Option<String>)> = sqlx::query_as("SELECT id, title FROM torrents")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(left, [(listed, None)]);
    assert!(
        store(pool, &[dict(1, FILM, MKV)], Supply::default())
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn requeue_starts_from_zero() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let a = dht_torrent(pool, 1, FILM, MKV).await;
    let b = dht_torrent(pool, 2, FILM, MKV).await;
    let mut conn = pool.acquire().await.unwrap();
    requeue(&mut conn, &[]).await.unwrap();
    requeue(&mut conn, &[b, a, b]).await.unwrap();
    sqlx::query("UPDATE enrich_retry SET attempts = 3, due_at = now() + interval '1 day'")
        .execute(pool)
        .await
        .unwrap();
    requeue(&mut conn, &[a]).await.unwrap();
    assert_eq!(queued(pool, a).await, [1, 2]);
    assert!(queued(pool, b).await.is_empty());
    assert_eq!(count(pool, "enrich_retry").await, 4);
}

/// Rule 21a: a batch takes its torrents in order of infohash, whatever its own order. While it waits
/// for hash 5 it holds 1, which comes before, and not 9.
#[tokio::test]
async fn a_batch_locks_in_order_of_infohash() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let mut five = pool.begin().await.unwrap();
    listing_in(&mut five, torrent(5, 5, NOW, 5, "Five")).await;
    let mut batch = pool.begin().await.unwrap();
    let pid = backend_pid(&mut batch).await;
    let task = tokio::spawn(async move {
        let dicts = [9, 5, 1].map(|n| dict(n, FILM, MKV));
        let s = insert_dicts(&mut batch, &dicts, Supply::default())
            .await
            .unwrap();
        batch.commit().await.unwrap();
        s.len()
    });
    until_blocked(&pool, pid).await;
    let nine = Claim::new(&torrent(9, 9, NOW, 9, "Nine").p).unwrap();
    let mut other = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *other)
        .await
        .unwrap();
    assert!(put_claim(&mut other, &nine).await.unwrap().fresh);
    other.rollback().await.unwrap();
    five.commit().await.unwrap();
    assert_eq!(task.await.unwrap(), 3);
}

/// Rule 21a: overlapping batches in different orders, listings and removals at the same time. No
/// batch may fail, and every torrent is whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_writers_do_not_fail() {
    let Some(db) = test_db().await else { return };
    let pools = db.pools().await;
    let mut tasks = Vec::new();
    for w in 0..3u64 {
        let pool = pools.crawl.clone();
        tasks.push(tokio::spawn(async move {
            for round in 0..15u64 {
                let mut dicts: Vec<Dict> = (0..60)
                    .map(|i| dict(1 + (round * 20 + i * 7) % 400, FILM, MKV))
                    .collect();
                if w % 2 == 0 {
                    dicts.reverse();
                }
                repeat_on_deadlock(|| async {
                    let mut tx = pool.begin().await?;
                    insert_dicts(&mut tx, &dicts, Supply::default()).await?;
                    tx.commit().await
                })
                .await
                .unwrap();
            }
        }));
    }
    let pool = pools.user.clone();
    tasks.push(tokio::spawn(async move {
        for n in 0..60u64 {
            let t = torrent(5000 + n, n, NOW, 1 + n * 5 % 400, "Nostr.Name.720p").files(MKV);
            listing(&pool, t).await;
        }
    }));
    let pool = pools.user.clone();
    tasks.push(tokio::spawn(async move {
        for round in 0..15i64 {
            let ids: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM torrents WHERE id % 15 = $1 AND fetched_at IS NOT NULL",
            )
            .bind(round)
            .fetch_all(&pool)
            .await
            .unwrap();
            repeat_on_deadlock(|| async {
                let mut tx = pool.begin().await?;
                forget_dicts(&mut tx, &ids).await?;
                tx.commit().await
            })
            .await
            .unwrap();
        }
    }));
    for t in tasks {
        t.await.unwrap();
    }
    whole(db.pool()).await;
    assert_eq!(count(db.pool(), "listings").await, 60);
}
