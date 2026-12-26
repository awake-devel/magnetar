//! The hard blocklist on what comes in (docs/DHT.md §6, §7; D52, D53, D68): Nostr events by title,
//! files, description and hashtags (the context tier only for adult torrents), the same tiers for a
//! fetched dict and on re-classification, and fail-closed loading of `MAGNETAR_BLOCKLIST_FILE`.
//! Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED).
//!
//! Only neutral placeholder terms are used (`zorblax` hard, `wibblewob` context): no real term
//! list appears in tests.

use crate::common;

use std::sync::Arc;

use clap::Parser;
use common::fixtures::dht_torrent;
use common::fleet::{info, sha1};
use common::*;
use magnetar_core::blocklist::{self, Blocklist};
use magnetar_core::dht::Via;
use magnetar_core::hash::InfoHash;
use magnetar_core::ingest::IngestOutcome;
use magnetar_core::metainfo::{Fetched, parse_info};
use magnetar_core::model::Rejection;
use magnetar_core::store::Store;
use magnetar_server::config::Cli;
use magnetar_server::db::jobs::{Ended, Jobs, Reclassify};
use magnetar_server::db::persist::{End, FetchResult, persist};
use magnetar_server::db::torrents::Supply;
use magnetar_server::dht::screen::{self, BlocklistScreen};
use sqlx::PgPool;

fn test_list() -> Blocklist {
    Blocklist::builtin()
        .unwrap()
        .with_extra(TEST_BLOCKLIST_EXTRA)
        .unwrap()
}

/// The process-wide list with the placeholders (installed once for the test process by
/// `common::install_test_blocklist`, D78).
fn install() {
    install_test_blocklist();
    let none: [&str; 0] = [];
    assert!(
        blocklist::global()
            .unwrap()
            .check(&["zorblax"], &none, false)
            .is_block(),
        "placeholder list installed"
    );
}

fn keys() -> nostr::prelude::Keys {
    nostr::prelude::Keys::generate()
}

fn event(
    k: &nostr::prelude::Keys,
    infohash: &str,
    title: &str,
    cat: &str,
    file: &str,
    content: &str,
    hashtag: Option<&str>,
) -> magnetar_core::model::RawEvent {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let mut tags = vec![
        s(&["title", title]),
        s(&["x", infohash]),
        s(&["file", file, "900000000"]),
        s(&["t", cat]),
    ];
    if let Some(h) = hashtag {
        tags.push(s(&["t", h]));
    }
    signed(k, 2003, tags, content)
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn nostr_ingest_applies_the_blocklist() {
    install();
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let pool = db.pool();
    let k = keys();
    let now = magnetar_core::now();
    let ingest = async |raw| s.ingest_page(&[raw], now).await.unwrap()[0];
    let blocked = IngestOutcome::Rejected(Rejection::Blocked);

    // Hard tier: title, file name, description and hashtag each block on their own.
    let h1 = ih(1);
    let e = event(&k, &h1, "Some.Zorblax.Name", "video", "a.mkv", "", None);
    let id1 = e.id.clone();
    assert_eq!(ingest(e).await, blocked);
    assert_eq!(
        ingest(event(
            &k,
            &ih(2),
            "Fine",
            "video",
            "dir/z0rbl4x.mkv",
            "",
            None
        ))
        .await,
        blocked,
        "file name, substitution variant"
    );
    assert_eq!(
        ingest(event(
            &k,
            &ih(3),
            "Fine",
            "video",
            "a.mkv",
            "about zorblax",
            None
        ))
        .await,
        blocked,
        "description"
    );
    assert_eq!(
        ingest(event(
            &k,
            &ih(4),
            "Fine",
            "video",
            "a.mkv",
            "",
            Some("zorblax")
        ))
        .await,
        blocked,
        "hashtag"
    );
    // Context tier: only adult torrents.
    assert_eq!(
        ingest(event(
            &k,
            &ih(5),
            "Wibblewob.Film.1080p",
            "video",
            "a.mkv",
            "",
            None
        ))
        .await,
        IngestOutcome::Inserted
    );
    assert_eq!(
        ingest(event(
            &k,
            &ih(6),
            "Wibblewob.Clip",
            "porn",
            "a.mp4",
            "",
            None
        ))
        .await,
        blocked,
        "publisher filed it under porn"
    );
    assert_eq!(
        ingest(event(
            &k,
            &ih(7),
            "Studio.XXX.Wibblewob",
            "video",
            "a.mp4",
            "",
            None
        ))
        .await,
        blocked,
        "adult signal from the name"
    );
    assert_eq!(
        ingest(event(
            &k,
            &ih(8),
            "Wibblewob",
            "video",
            "a.mp4",
            "wibblewob",
            None
        ))
        .await,
        IngestOutcome::Inserted,
        "context terms are not checked in descriptions"
    );
    // A harmless later event for a blocked hash, and the same blocked event again.
    assert_eq!(
        ingest(event(&k, &h1, "Harmless", "video", "a.mkv", "", None)).await,
        blocked
    );
    // Only hashes and ids were kept; nothing named.
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM blocked_infohashes WHERE origin = 'nostr'"
        )
        .await,
        6
    );
    assert_eq!(count(pool, "SELECT count(*) FROM blocked_events").await, 6);
    let ids: Vec<String> = sqlx::query_scalar("SELECT encode(id, 'hex') FROM blocked_events")
        .fetch_all(pool)
        .await
        .unwrap();
    assert!(ids.contains(&id1));
    assert_eq!(count(pool, "SELECT count(*) FROM torrents").await, 2);
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM events WHERE raw::text ILIKE '%orblax%' OR raw::text ILIKE '%z0rbl4x%'"
        )
        .await,
        0
    );
    // The relay verdict text.
    assert_eq!(Rejection::Blocked.ok_message(), "blocked: content policy");
}

/// A dict with this name and a padding file of that one, as the crawler gives it.
fn fetched(name: &str, pad: &str) -> FetchResult {
    let raw = info(name, pad);
    let h = InfoHash(sha1(&raw));
    FetchResult {
        sighted: h,
        via: Via::Sample,
        peers_seen: 3,
        end: End::Dict(Box::new(Fetched {
            sighted: h.0,
            v1: h.0,
            v2: None,
            info: parse_info(&raw).unwrap(),
            metadata_size: raw.len(),
            peers_tried: 1,
            raw: None,
        })),
    }
}

/// D229: the age marks of East Asian titles reach every screen of the server: Nostr ingest, a fetched
/// dict (a path too) and re-classification. Without an adult signal, and with an adult age, all pass.
#[tokio::test]
async fn asian_age_marks_stop_adult_torrents_only() {
    install();
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let pool = db.pool();
    let k = keys();
    let now = magnetar_core::now();
    let ingest = async |n, title, cat, file| {
        let e = event(&k, &ih(n), title, cat, file, "", None);
        s.ingest_page(&[e], now).await.unwrap()[0]
    };
    let blocked = IngestOutcome::Rejected(Rejection::Blocked);
    assert_eq!(ingest(41, "Garden.U-15", "porn", "a.mp4").await, blocked);
    let by_path = ingest(42, "Studio.XXX.Garden", "video", "小6生.mp4").await;
    assert_eq!(by_path, blocked);
    for (n, title, cat) in [
        (43, "Youth.Cup.U-15.1080p", "video"),
        (44, "Studio.XXX.Garden.18歳", "video"),
        (45, "庭園 二十五岁", "porn"),
    ] {
        let o = ingest(n, title, cat, "a.mp4").await;
        assert_eq!(o, IngestOutcome::Inserted, "{title}");
    }

    let screen = Arc::new(BlocklistScreen(Arc::new(test_list())));
    let items = [
        fetched("Studio.XXX.Garden.15歳", "0"),
        fetched("Studio.XXX.Garden.2024", "十五岁"),
        fetched("Studio.XXX.Garden.28歳", "0"),
        fetched("Plain.Garden.15歳.2160p", "0"),
    ];
    let o = persist(pool, &items, Some(screen.as_ref()), Supply::default())
        .await
        .unwrap();
    assert_eq!((o.stored, o.blocked), (2, 2), "{o:?}");

    sqlx::query("DELETE FROM torrents")
        .execute(pool)
        .await
        .unwrap();
    for (n, title, file) in [
        (51, "Studio.XXX.Garden.U-15", "a.mp4"),
        (52, "Studio.XXX.Garden", "中2生.mp4"),
        (53, "Studio.XXX.Garden.18歳", "中2.mp4"),
        (54, "Plain.Garden.U-15.720p", "15歳.mp4"),
    ] {
        dht_torrent(pool, n, title, &[(file, 900_000_000)]).await;
    }
    let mut walk = Reclassify::new(screen);
    let jobs = Jobs::new(pool.clone(), tokio::sync::watch::channel(false).1);
    assert_eq!(jobs.run(&mut walk).await.unwrap(), Ended::Finished);
    assert_eq!((walk.total.rows, walk.total.blocked), (4, 2));
}

/// A code with an unknown label is too weak to file as porn, but the context tier still
/// applies to it: on Nostr ingest, on a fetched dict and on re-classification.
#[tokio::test]
async fn unknown_codes_get_the_context_tier() {
    install();
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let pool = db.pool();
    let k = keys();
    let now = magnetar_core::now();
    let ingest = async |n, title| {
        let e = event(&k, &ih(n), title, "video", "a.mp4", "", None);
        s.ingest_page(&[e], now).await.unwrap()[0]
    };
    let blocked = IngestOutcome::Rejected(Rejection::Blocked);
    assert_eq!(ingest(21, "ABCD-123.Wibblewob").await, blocked);
    assert_eq!(ingest(22, "ABCD-123RM.Wibblewob").await, blocked);
    assert_eq!(
        ingest(23, "Plain.Wibblewob.1080p").await,
        IngestOutcome::Inserted
    );

    let screen = Arc::new(BlocklistScreen(Arc::new(test_list())));
    let items = [
        fetched("ABCD-123.Wibblewob", "0"),
        fetched("ABCD-123RM.Wibblewob", "0"),
        fetched("Plain.Wibblewob.2160p", "0"),
    ];
    let o = persist(pool, &items, Some(screen.as_ref()), Supply::default())
        .await
        .unwrap();
    assert_eq!((o.stored, o.blocked), (1, 2), "{o:?}");

    // Dicts stored before the screen knew the term: the walk blocks them by their codes too.
    sqlx::query("DELETE FROM torrents")
        .execute(pool)
        .await
        .unwrap();
    for (n, title) in [
        (31, "ABCD-123.Wibblewob"),
        (32, "ABCD-123RM.Wibblewob"),
        (33, "Plain.Wibblewob.720p"),
    ] {
        dht_torrent(pool, n, title, &[("a.mp4", 900_000_000)]).await;
    }
    let mut walk = Reclassify::new(screen);
    let jobs = Jobs::new(pool.clone(), tokio::sync::watch::channel(false).1);
    assert_eq!(jobs.run(&mut walk).await.unwrap(), Ended::Finished);
    assert_eq!((walk.total.rows, walk.total.blocked), (3, 2));
}

#[test]
fn blocklist_file_loads_additively_and_fails_closed() {
    let name = format!("magnetar-blocklist-{:016x}.txt", rand::random::<u64>());
    let bad = std::env::temp_dir().join(name).display().to_string();
    std::fs::write(&bad, "one two three four\n").unwrap();
    let cli = Cli::try_parse_from(["magnetar-server", "--blocklist-file", &bad, "serve"]).unwrap();
    let e = screen::install_from_config(&cli.config).unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains("malformed line 1"), "{msg}");
    assert!(
        !msg.contains("four"),
        "the line itself is never echoed: {msg}"
    );
    let missing = Cli::try_parse_from([
        "magnetar-server",
        "--blocklist-file",
        "/nonexistent/blocklist.txt",
        "serve",
    ])
    .unwrap();
    assert!(screen::install_from_config(&missing.config).is_err());
    let _ = std::fs::remove_file(bad);
}
