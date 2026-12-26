//! `magnetar_server::db::import`: an old database of every kind of row, copied and compared. The old one
//! is filled by plain SQL and signed events: the code that wrote it does not exist any more.

use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use magnetar_core::ingest::classify_unscreened;
use magnetar_core::model::{IngestItem, ParsedTorrent, RawEvent};
use magnetar_core::query::SearchQuery;
use magnetar_core::wot;
use magnetar_server::db::feed::Feed;
use magnetar_server::db::guard::{REFUSED_EXIT, Refusal as Guard};
use magnetar_server::db::import::{self, Error, Options, PROMISE, Refusal, Report};
use magnetar_server::db::jobs::{Attrs, Ended, Jobs, Reclassify};
use magnetar_server::db::run_lock::{Role, RunLock};
use magnetar_server::db::stats;
use magnetar_server::dht::screen::global_screen;
use magnetar_server::search_index::{SearchIndex, build, search};
use nostr::prelude::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Connection, PgPool};
use tokio::sync::watch;

use crate::common::*;
use crate::db_run_lock::lock_holder;

/// The schema of the last version of 2026: its 23 migrations in one file, and the rows sqlx keeps.
const OLD_SCHEMA: &str = include_str!("old_schema.sql");
const BIN: &str = env!("CARGO_BIN_EXE_magnetar-server");
/// Some day in 2026.
const T0: i64 = 1_780_000_000;
const DAY: i64 = 86_400;

/// An old database without torrents.
pub(crate) async fn empty_old() -> Option<TestDb> {
    let db = bare_db().await?;
    let mut conn = db.pool().acquire().await.unwrap();
    // The file sets timeouts for its transactions.
    let mut tx = conn.begin().await.unwrap();
    sqlx::raw_sql(OLD_SCHEMA).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    drop(conn);
    exec(
        db.pool(),
        "INSERT INTO settings VALUES ('search.index_id', gen_random_uuid()::text)
         ON CONFLICT DO NOTHING",
    )
    .await;
    Some(db)
}

async fn exec(pool: &PgPool, sql: &str) -> u64 {
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{e}: {sql}"))
        .rows_affected()
}

async fn one<T>(pool: &PgPool, sql: &str) -> T
where
    T: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    sqlx::query_scalar(AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("{e}: {sql}"))
}

/// A dict of the old database, fetched `at`, a minute after its hash was first seen.
async fn old_dict(pool: &PgPool, n: u64, at: i64, title: &str, files: &[(&str, u64)]) {
    let list: Vec<Value> = (files.iter())
        .map(|(p, s)| json!({"path": p, "size": s}))
        .collect();
    let of: Vec<magnetar_core::model::TorrentFile> = (files.iter())
        .map(|(p, s)| magnetar_core::model::TorrentFile {
            path: p.to_string(),
            size: Some(*s),
        })
        .collect();
    let class = magnetar_server::dht::classify::classify(title, &of);
    sqlx::query(
        "INSERT INTO dht_torrents (infohash, title, files, file_count, files_text, total_size, category,
             metadata_size, piece_length, first_seen, fetched_at, discovered_via, peers_seen,
             classifier_version, supplied_by)
         VALUES ($1, $2, $3, $4, '', $5, $6, 1234, 262144, $7, $8,
                 (ARRAY['sample', 'announce', 'get_peers'])[$4 % 3 + 1], 4, 1, 'eee')",
    )
    .bind(ih(n))
    .bind(title)
    .bind(json!(list))
    .bind(files.len() as i32)
    .bind(files.iter().map(|(_, s)| *s as i64).sum::<i64>())
    .bind(class.category.as_str())
    .bind(at - 60)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

fn sign(k: &Keys, kind: u16, at: i64, tags: &[&[&str]], content: &str) -> RawEvent {
    let ev = EventBuilder::new(Kind::from(kind), content)
        .tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap()))
        .custom_created_at(Timestamp::from(at as u64))
        .finalize(k)
        .unwrap();
    RawEvent::from_json(&ev.as_json()).unwrap()
}

fn release(k: &Keys, n: u64, at: i64, title: &str, more: &[&[&str]]) -> RawEvent {
    let hash = ih(n);
    let x = ["x", hash.as_str()];
    let title = ["title", title];
    let mut tags: Vec<&[&str]> = vec![&title, &x];
    tags.extend(more);
    sign(k, 2003, at, &tags, "about it")
}

/// Store an event as the old server did: the event, and what it read from it.
async fn old_event(pool: &PgPool, ev: &RawEvent, received: i64) {
    sqlx::query(
        "INSERT INTO events (id, pubkey, kind, created_at, raw, received_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(&ev.id)
    .bind(&ev.pubkey)
    .bind(i32::from(ev.kind))
    .bind(ev.created_at)
    .bind(ev.to_json())
    .bind(received)
    .execute(pool)
    .await
    .unwrap();
    // The check of the signature is the old server's own: here, events it would not have taken.
    let mut fixed = ev.clone();
    let item = match classify_unscreened(ev.clone(), magnetar_core::now() + 10_000 * DAY) {
        Ok(item) => item,
        Err(_) => {
            fixed.kind = 2003;
            let t = magnetar_core::nip35::parse_torrent(&fixed).unwrap();
            IngestItem::Torrent(Box::new(t), fixed)
        }
    };
    match item {
        IngestItem::Torrent(t, _) => old_listing(pool, &t).await,
        IngestItem::Comment(c, _) => {
            sqlx::query("INSERT INTO comments VALUES ($1, $2, $3, $4, $5, $6)")
                .bind(&c.event_id)
                .bind(&c.pubkey)
                .bind(c.created_at)
                .bind(i32::from(c.kind))
                .bind(&c.torrent_event_id)
                .bind(c.content.replace('\0', ""))
                .execute(pool)
                .await
                .unwrap();
        }
        IngestItem::Report(r) => {
            let (target, why) = wot::report_of(&r).unwrap();
            sqlx::query("INSERT INTO reports VALUES ($1, $2, $3, $4, $5)")
                .bind(&r.id)
                .bind(&r.pubkey)
                .bind(target)
                .bind(why)
                .bind(r.created_at)
                .execute(pool)
                .await
                .unwrap();
        }
        IngestItem::Profile(r)
        | IngestItem::ContactList(r)
        | IngestItem::MuteList(r)
        | IngestItem::RelayList(r) => old_head(pool, &r).await,
    }
}

async fn old_listing(pool: &PgPool, t: &ParsedTorrent) {
    let mut files = t.files.clone();
    for f in &mut files {
        f.path = f.path.replace('\0', "");
    }
    sqlx::query(
        "INSERT INTO torrents (event_id, pubkey, created_at, infohash, infohash_v2, title,
             description, files, file_count, total_size, trackers, category, category_path, hashtags,
             external_ids, source_url, published_at, pow_bits, pow_committed)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)",
    )
    .bind(&t.event_id)
    .bind(&t.pubkey)
    .bind(t.created_at)
    .bind(&t.infohash)
    .bind(&t.infohash_v2)
    .bind(t.title.replace('\0', ""))
    .bind(t.description.replace('\0', ""))
    .bind(json!(files))
    .bind(t.files.len() as i32)
    .bind(t.total_size.map(|s| s as i64))
    .bind(&t.trackers)
    .bind(t.category.as_str())
    .bind(&t.category_path)
    .bind(&t.hashtags)
    .bind(json!(t.external_ids))
    .bind(&t.source_url)
    .bind(t.published_at)
    .bind(i16::from(t.pow_bits))
    .bind(t.pow_committed.map(i16::from))
    .execute(pool)
    .await
    .unwrap();
}

async fn old_head(pool: &PgPool, r: &RawEvent) {
    let d = if r.kind == 30007 { "2003" } else { "" };
    let kind = i32::from(r.kind);
    sqlx::query("INSERT INTO replaceable_heads VALUES ($1, $2, $3, $4, $5)")
        .bind(&r.pubkey)
        .bind(kind)
        .bind(d)
        .bind(r.created_at)
        .bind(&r.id)
        .execute(pool)
        .await
        .unwrap();
    if r.kind == 0 {
        sqlx::query("INSERT INTO profiles VALUES ($1, $2, $3)")
            .bind(&r.pubkey)
            .bind(wot::profile_name(r))
            .bind(r.created_at)
            .execute(pool)
            .await
            .unwrap();
    }
    for f in wot::follows_of(r) {
        sqlx::query("INSERT INTO follows VALUES ($1, $2)")
            .bind(&r.pubkey)
            .bind(f)
            .execute(pool)
            .await
            .unwrap();
    }
    for m in wot::mutes_of(r) {
        sqlx::query("INSERT INTO mutes VALUES ($1, $2, $3)")
            .bind(&r.pubkey)
            .bind(m)
            .bind(kind)
            .execute(pool)
            .await
            .unwrap();
    }
    if r.kind == 10002 {
        let (entries, oversized) = wot::relay_list_of(r);
        sqlx::query("INSERT INTO relay_list_meta VALUES ($1, $2, 'nip65')")
            .bind(&r.pubkey)
            .bind(oversized)
            .execute(pool)
            .await
            .unwrap();
        for e in entries {
            sqlx::query("INSERT INTO relay_lists VALUES ($1, $2, $3, $4)")
                .bind(&r.pubkey)
                .bind(e.url)
                .bind(e.read)
                .bind(e.write)
                .execute(pool)
                .await
                .unwrap();
        }
    }
}

/// Torrents of the old database, by what is special about them.
mod n {
    pub const HYBRID: u64 = 1;
    pub const NEWLINE: u64 = 2;
    pub const BOTH_DHT_FIRST: u64 = 3;
    pub const BOTH_NOSTR_FIRST: u64 = 4;
    pub const NOSTR_ONLY: u64 = 5;
    pub const NUL: u64 = 6;
    /// Its dict is on the block list of the old server.
    pub const BLOCKED: u64 = 7;
    /// Only a worker says so (D113).
    pub const BLOCKED_BY_WORKER: u64 = 8;
    /// The names of its dict are refused today.
    pub const REFUSED_DICT: u64 = 9;
    /// Its only event is refused today.
    pub const REFUSED_EVENT: u64 = 10;
    /// A clean dict, but an event that is refused today.
    pub const REFUSED_BOTH: u64 = 11;
    /// Its only event has a wrong signature.
    pub const BAD_SIGNATURE: u64 = 12;
    /// Clean dict and an event with a wrong signature.
    pub const BAD_SIGNATURE_DICT: u64 = 13;
    pub const DEAD: u64 = 14;
    pub const NEVER_CHECKED: u64 = 15;
    pub const NO_ANSWER: u64 = 16;
    pub const MANUAL: u64 = 17;
    pub const AUTOMATIC: u64 = 18;
    pub const PROBED: u64 = 19;
    pub const ODD_NUMBERS: u64 = 20;
    /// Category of an older classifier.
    pub const OLD_CATEGORY: u64 = 21;
    pub const NO_FILES: u64 = 22;
    /// Ann lists it under a clean name, and Bob, on a later page, under one that is refused today.
    pub const KEPT: u64 = 23;
    /// The same with a dict and a probe, which go.
    pub const KEPT_DICT: u64 = 24;
    /// Refused only by the context tier, which an unknown code asks for: the walk that screens
    /// again takes imported torrents as done, so nothing would find it later.
    pub const UNKNOWN_CODE: u64 = 25;
}

struct People {
    ann: Keys,
    bob: Keys,
    root: Keys,
}

/// Every kind of row, and the traps.
async fn full_old() -> Option<(TestDb, People)> {
    let db = empty_old().await?;
    let p = db.pool();
    let people = People {
        ann: Keys::generate(),
        bob: Keys::generate(),
        root: Keys::generate(),
    };
    let (ann, bob, root) = (&people.ann, &people.bob, &people.root);
    let hex = |k: &Keys| k.public_key().to_hex();

    // Dicts, each with its own first moment.
    let film = [("Film.2020.1080p.WEB.x264-GRP/film.mkv", 4_000_000_000u64)];
    old_dict(
        p,
        n::HYBRID,
        T0 + 100,
        "Hybrid.Film.2021.2160p.WEB-DL.x265-GRP",
        &film,
    )
    .await;
    let odd = [
        ("dir\nname/a\nb.mkv", 700_000_000u64),
        ("", 5),
        ("c \t\\ {x},\"y\".mkv", 1),
    ];
    old_dict(p, n::NEWLINE, T0 + 200, "Line\nBreak.2019.720p.HDTV", &odd).await;
    old_dict(
        p,
        n::BOTH_DHT_FIRST,
        T0 + 300,
        "Dht.First.S01E02.1080p",
        &film,
    )
    .await;
    old_dict(
        p,
        n::BOTH_NOSTR_FIRST,
        T0 + 9000,
        "nostr first raw name",
        &film,
    )
    .await;
    old_dict(p, n::BLOCKED, T0 + 500, "Something else", &film).await;
    old_dict(
        p,
        n::BLOCKED_BY_WORKER,
        T0 + 510,
        "Worker said so 2160p",
        &film,
    )
    .await;
    old_dict(p, n::REFUSED_DICT, T0 + 520, "some zorblax name", &film).await;
    old_dict(p, n::REFUSED_BOTH, T0 + 530, "A clean name", &film).await;
    old_dict(p, n::UNKNOWN_CODE, T0 + 535, "ABCD-123.Wibblewob", &[]).await;
    old_dict(p, n::BAD_SIGNATURE_DICT, T0 + 540, "Clean.Name.720p", &film).await;
    old_dict(p, n::DEAD, T0 + 550, "Dead.Torrent.480p", &film).await;
    old_dict(p, n::NEVER_CHECKED, T0 + 560, "Never.Checked.1080p", &film).await;
    old_dict(p, n::NO_ANSWER, T0 + 570, "No.Answer.1080p", &film).await;
    old_dict(p, n::MANUAL, T0 + 580, "Linked.By.Hand.1999", &film).await;
    old_dict(p, n::AUTOMATIC, T0 + 590, "Linked.By.Program.1999", &film).await;
    old_dict(p, n::PROBED, T0 + 600, "Probed.Film.2022.MULTi", &film).await;
    old_dict(p, n::ODD_NUMBERS, T0 + 610, "Odd numbers", &film).await;
    old_dict(
        p,
        n::OLD_CATEGORY,
        T0 + 620,
        "Some.Film.2018.1080p.BluRay.x264",
        &film,
    )
    .await;
    old_dict(p, n::NO_FILES, T0 + 630, "single file.epub", &[]).await;
    old_dict(p, n::KEPT_DICT, T0 + 380, "Raw.Name.Of.Dict.480p", &film).await;
    for i in 100..130u64 {
        let name = format!("Plain.Show.S01E{i}.1080p.WEB.h264-GRP");
        let files = [(format!("{name}/{name}.mkv"), i * 1000)];
        let files: Vec<(&str, u64)> = files.iter().map(|(p, s)| (p.as_str(), *s)).collect();
        old_dict(p, i, T0 + 1000 + i as i64, &name, &files).await;
    }
    exec(
        p,
        &format!(
            "UPDATE dht_torrents SET infohash_v2 = repeat('ab', 32) WHERE infohash IN ('{}', '{}');
             UPDATE dht_torrents SET supplied_by = NULL WHERE infohash = '{}';
             UPDATE dht_torrents SET total_size = -5, piece_length = -1, peers_seen = -2,
                 supplied_by = repeat('w', 40), infohash_v2 = 'nothing' WHERE infohash = '{}';
             UPDATE dht_torrents SET category = 'other' WHERE infohash = '{}';
             INSERT INTO blocked_infohashes VALUES ('{}', {T0}, 3, 'sweep'), ('{}', {T0}, 3, 'worker'),
                 (repeat('ee', 20), {T0}, 2, 'dht'), (repeat('ef', 20), {T0}, 2, 'nostr');
             INSERT INTO blocked_events VALUES (repeat('ee', 32), {T0})",
            ih(n::HYBRID),
            ih(n::KEPT_DICT),
            ih(n::NEWLINE),
            ih(n::ODD_NUMBERS),
            ih(n::OLD_CATEGORY),
            ih(n::BLOCKED),
            ih(n::BLOCKED_BY_WORKER),
        ),
    )
    .await;

    // Events.
    let tracker: &[&str] = &["tracker", "udp://tracker.example.org:1337/announce"];
    let file = ["file", film[0].0, "4000000000"];
    for (i, h) in [n::KEPT, n::KEPT_DICT].into_iter().enumerate() {
        let at = T0 + 400 + i as i64;
        let clean = release(ann, h, at, "Kept.By.Ann.2160p", &[tracker, &file]);
        old_event(p, &clean, at + 1).await;
        let refused = release(bob, h, at + 100, "zorblax by Bob", &[]);
        old_event(p, &refused, at + 120).await;
    }
    let both = release(
        ann,
        n::BOTH_DHT_FIRST,
        T0 + 400,
        "Dht First by Ann 1080p",
        &[tracker],
    );
    old_event(p, &both, T0 + 410).await;
    let first = release(
        ann,
        n::BOTH_NOSTR_FIRST,
        T0 + 420,
        "Nostr.First.2023.2160p.WEB.x265-GRP",
        &[tracker, &["file", "a\nb.mkv", "77"], &["t", "movie"]],
    );
    old_event(p, &first, T0 + 430).await;
    // Written before the first one, but it arrived later.
    let second = release(bob, n::BOTH_NOSTR_FIRST, T0 + 415, "Second.Name.480p", &[]);
    old_event(p, &second, T0 + 440).await;
    let only = release(
        bob,
        n::NOSTR_ONLY,
        T0 + 450,
        "Only.On.Nostr.2020.720p",
        &[
            &["file", "Only/one.mkv", "1000"],
            &["i", "imdb:tt99999999999"],
            &["i", "tmdb:movie:603"],
        ],
    );
    old_event(p, &only, T0 + 460).await;
    let nul = release(
        ann,
        n::NUL,
        T0 + 470,
        "Nul\0Name.2020.1080p",
        &[&["file", "x\0\n.mkv", "5"]],
    );
    old_event(p, &nul, T0 + 480).await;
    let refused = release(bob, n::REFUSED_EVENT, T0 + 490, "zorblax again", &[]);
    old_event(p, &refused, T0 + 500).await;
    let refused_too = release(bob, n::REFUSED_BOTH, T0 + 491, "more zorblax", &[]);
    old_event(p, &refused_too, T0 + 501).await;
    for (i, h) in [n::BAD_SIGNATURE, n::BAD_SIGNATURE_DICT]
        .into_iter()
        .enumerate()
    {
        let mut bad = release(bob, h, T0 + 492 + i as i64, "wrong signature", &[]);
        bad.sig = only.sig.clone();
        old_event(p, &bad, T0 + 510).await;
    }
    for (i, target) in [&only, &refused].into_iter().enumerate() {
        let tag = ["e", target.id.as_str()];
        let c = sign(ann, 2004, T0 + 600 + i as i64, &[&tag], "a com\0ment");
        old_event(p, &c, T0 + 610).await;
    }
    let (a, b) = (hex(ann), hex(bob));
    old_event(
        p,
        &sign(ann, 0, T0 + 700, &[], r#"{"name":"Ann \" é"}"#),
        T0 + 710,
    )
    .await;
    old_event(p, &sign(bob, 0, T0 + 700, &[], "not json"), T0 + 710).await;
    old_event(
        p,
        &sign(root, 3, T0 + 701, &[&["p", &a], &["p", &b]], ""),
        T0 + 711,
    )
    .await;
    old_event(p, &sign(ann, 10000, T0 + 702, &[&["p", &b]], ""), T0 + 712).await;
    old_event(
        p,
        &sign(ann, 30007, T0 + 703, &[&["d", "2003"], &["p", &b]], ""),
        T0 + 713,
    )
    .await;
    let mine: &[&[&str]] = &[
        &["r", "wss://one.example.org/"],
        &["r", "wss://two.example.org", "read"],
    ];
    old_event(p, &sign(ann, 10002, T0 + 704, mine, ""), T0 + 714).await;
    old_event(
        p,
        &sign(ann, 1984, T0 + 705, &[&["p", &b, "spam"]], ""),
        T0 + 715,
    )
    .await;
    // A report whose event is gone.
    exec(
        p,
        &format!("INSERT INTO reports VALUES (repeat('cd', 32), '{a}', '{b}', 'spam', {T0})"),
    )
    .await;

    // Seed state.
    let later = magnetar_core::now() + 3 * DAY;
    exec(
        p,
        &format!(
            "INSERT INTO liveness VALUES
                 ('{}', 12, 3, 40, 9, 'udp', 2, 1, {T0} + 2000, {T0} + 90000),
                 ('{}', 0, 0, NULL, 0, 'dht', 0, 3, {T0} + 2000, {T0} + 90000),
                 ('{}', NULL, NULL, NULL, NULL, 'none', 0, 4, {T0} + 2000, {T0} + 2600),
                 ('{}', 5, -1, NULL, NULL, 'http', 70000, 0, {T0} + 2100, {T0} + 9000),
                 ('{}', 5, 1, NULL, NULL, 'udp', 1, 0, {T0} + 2100, {T0} + 9000),
                 (repeat('dd', 20), 5, 1, NULL, NULL, 'udp', 1, 0, {T0} + 2100, {T0} + 9000);
             UPDATE liveness_schedule SET checked_at = {T0} + 2000, due_at = {later}, prio = 3,
                 hot_until = {later}, dead_streak = 0 WHERE infohash = '{}';
             UPDATE liveness_schedule SET checked_at = {T0} + 2000, due_at = {T0} + 90000,
                 dead_streak = 6 WHERE infohash = '{}';
             UPDATE liveness_schedule SET checked_at = {T0} + 2000, due_at = {T0} + 2600,
                 error_streak = 2 WHERE infohash = '{}'",
            ih(n::HYBRID),
            ih(n::DEAD),
            ih(n::NO_ANSWER),
            ih(n::ODD_NUMBERS),
            ih(n::REFUSED_DICT),
            ih(n::HYBRID),
            ih(n::DEAD),
            ih(n::NO_ANSWER),
        ),
    )
    .await;

    // Titles: three links by hand, of which one has an impossible IMDb id and one goes with its torrent.
    exec(
        p,
        &format!(
            "INSERT INTO media (id, kind, imdb, tmdb_movie, title, year, genres, rating, votes, updated_at)
             VALUES (7, 'movie', 'tt0133093', 603, 'The Matrix', 1999, '{{Action,Sci-Fi}}', 8.7, 2000000,
                     {T0}),
                    (8, 'movie', 'tt99999999999', NULL, 'Out of range', NULL, '{{}}', NULL, NULL, {T0}),
                    (9, 'movie', 'tt0000009', NULL, 'Found by a program', NULL, '{{}}', NULL, NULL, {T0});
             INSERT INTO torrent_media VALUES
                 ('{}', 7, NULL, NULL, 'manual', 1.5, 1002, {T0} + 1),
                 ('{}', 8, 1, 2, 'manual', 0.9, 1, {T0} + 2),
                 ('{}', 7, NULL, NULL, 'manual', 1, 1, {T0} + 3),
                 ('{}', 9, NULL, NULL, 'offline_title', 0.8, 1, {T0} + 4)",
            ih(n::MANUAL),
            ih(n::NOSTR_ONLY),
            ih(n::REFUSED_DICT),
            ih(n::AUTOMATIC),
        ),
    )
    .await;

    // A title that was merged into another one had the highest id.
    exec(
        p,
        "SELECT setval(pg_get_serial_sequence('media', 'id'), 1234)",
    )
    .await;

    // Header probes and a correction.
    let probe = json!([{"i": 0, "size": 4_000_000_000u64, "label": "video.mkv", "confidence": 100,
        "verified": true, "video": {"container": "matroska",
            "video": [{"codec": "hevc", "width": 3840, "height": 2160}],
            "audio": [{"codec": "ac3", "lang": "eng"}]}}]);
    exec(
        p,
        &format!(
            "INSERT INTO probe_attrs (infohash, probe_version, probed_at, supplied_by, status,
                 files_probed, files_verified, bytes_in)
             VALUES ('{0}', 2, {T0} + 5000, 'eee', 'ok', 1, 1, 65536),
                    ('{1}', 2, {T0} + 5001, NULL, 'partial', 1, 0, 100),
                    ('{2}', 2, {T0} + 5002, NULL, 'partial', 1, 0, 100),
                    ('{3}', 2, {T0} + 5003, NULL, 'ok', 1, 1, 100);
             INSERT INTO probe_files VALUES ('{0}', '{probe}'), ('{3}', '{probe}'), ('{2}', '[{{\"i\": \"x\"}}]');
             INSERT INTO probe_corrections (infohash, file_i, track, pos, set_lang, lang, detected,
                 created_at, updated_at)
             VALUES ('{0}', 0, 'audio', 0, true, 'fre', '{{\"v\": 2, \"n\": 1, \"codec\": \"ac3\", \"lang\": \"eng\"}}', {T0} + 5100,
                     {T0} + 5200)",
            ih(n::PROBED),
            ih(n::REFUSED_DICT),
            ih(n::HYBRID),
            ih(n::KEPT_DICT),
        ),
    )
    .await;

    // Choices of the owner, relays, scores, queues.
    exec(
        p,
        &format!(
            "INSERT INTO settings VALUES ('trust.root', '{0}'), ('ntfy.url', 'https://ntfy.example')
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
             INSERT INTO local_overrides VALUES ('{1}', 'trust', {T0} + 6), ('{2}', 'block', {T0} + 7);
             INSERT INTO saved_searches (id, name, query, notify, last_checked, last_seen_created_at)
                 VALUES (4, 'Films', '{{\"text\": \"film\"}}', true, {T0}, {T0} - 5),
                        (9, 'Never run', '{{}}', false, NULL, NULL);
             INSERT INTO relays (url, source, enabled, last_ok, last_err, consecutive_failures,
                 next_try_at, events_found, supports_neg)
             VALUES ('wss://one.example/', 'seed', true, {T0}, NULL, 0, 0, 12, true),
                    ('wss://two.example/', 'manual', false, NULL, 'timeout', 7, {later}, 0, NULL),
                    ('wss://odd.example/', 'who knows', true, NULL, NULL, -1, -5, 0, NULL);
             INSERT INTO cursors (relay, kind, newest_seen, backfill_until, backfill_done)
             VALUES ('wss://one.example/', 2003, {T0} + 800, {T0} - 800, false),
                    ('wss://one.example/', 0, {T0} + 800, NULL, true),
                    ('wss://gone.example/', 2003, {T0}, {T0}, false);
             INSERT INTO trust_cache VALUES
                 ('{1}', '{0}', 40, '[]', {T0}, 17), ('{2}', NULL, 0, '[]', {T0}, 17),
                 (repeat('aa', 32), NULL, 300, '[]', {T0}, 1);
             INSERT INTO dht_seen (infohash, first_seen, last_seen, via, status)
             VALUES (decode(repeat('a1', 20), 'hex'), {T0}, {T0}, 0, 2),
                    (decode(repeat('a2', 20), 'hex'), {T0}, {T0}, 0, 3),
                    (decode(repeat('a3', 20), 'hex'), {T0}, {T0}, 2, 0)",
            hex(root),
            a,
            b
        ),
    )
    .await;
    Some((db, people))
}

fn small() -> Options {
    Options {
        batch: 7,
        pause: Duration::ZERO,
    }
}

async fn import(old: &TestDb, new: &TestDb) -> Result<Report, Error> {
    let (from, to) = (old.scoped_url(), new.scoped_url());
    let work = import::run(&from, &to, small());
    (tokio::time::timeout(Duration::from_secs(120), work).await)
        .expect("the import waits for a lock")
}

/// One text per table of a schema, whatever is in it.
async fn contents(db: &TestDb) -> BTreeMap<String, String> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT relname FROM pg_class WHERE relkind = 'r'
             AND relnamespace = current_schema()::regnamespace",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let mut all = BTreeMap::new();
    for t in tables {
        let sql = format!(
            "SELECT count(*) || ' ' || coalesce(md5(string_agg(x::text, '|' ORDER BY x::text)), '')
             FROM {t} x"
        );
        all.insert(t, one(db.pool(), &sql).await);
    }
    all
}

/// The new torrent, its seed state and its listings.
async fn torrent_doc(db: &TestDb, n: u64) -> Option<Value> {
    sqlx::query_scalar(
        "SELECT to_jsonb(t) || jsonb_build_object('added', extract(epoch FROM added_at)::bigint,
             'seen', extract(epoch FROM first_seen_at)::bigint, 'live', to_jsonb(l) ||
             jsonb_build_object('due', extract(epoch FROM due_at)::bigint),
             'names', (SELECT jsonb_agg(title ORDER BY i.id) FROM listings i
                       WHERE i.torrent_id = t.id),
             'files', (SELECT jsonb_agg(paths ORDER BY variant) FROM torrent_files f
                       WHERE f.torrent_id = t.id))
         FROM torrents t JOIN liveness l ON l.torrent_id = t.id
         WHERE t.infohash = decode($1, 'hex')",
    )
    .bind(ih(n))
    .fetch_optional(db.pool())
    .await
    .unwrap()
}

fn table<'a>(r: &'a Report, name: &str) -> &'a import::Compared {
    r.tables.iter().find(|t| t.name == name).unwrap()
}

fn why(r: &Report, name: &str) -> BTreeMap<String, u64> {
    table(r, name).explained.clone()
}

fn reasons(want: &[(&str, u64)]) -> BTreeMap<String, u64> {
    want.iter().map(|(w, n)| (w.to_string(), *n)).collect()
}

/// Everything arrives, with its own dates, and every difference has a reason. Another session holds the
/// strongest lock that a reader does not wait for on every old table: the import takes no other lock.
#[tokio::test]
async fn every_kind_of_row_arrives() {
    let Some((old, _)) = full_old().await else {
        return;
    };
    let new = test_db().await.unwrap();
    let before = contents(&old).await;
    let mut other = old.pool().begin().await.unwrap();
    for t in before.keys() {
        sqlx::query(AssertSqlSafe(format!("LOCK TABLE {t} IN EXCLUSIVE MODE")))
            .execute(&mut *other)
            .await
            .unwrap();
    }
    let report = import(&old, &new).await.unwrap();
    other.rollback().await.unwrap();
    assert_eq!(report.unexplained, 0, "{report}");
    assert_eq!(contents(&old).await, before, "the old database changed");
    assert!(report.to_string().ends_with(PROMISE));

    // Why something is not there.
    assert_eq!(
        why(&report, "torrents"),
        reasons(&[
            ("on the block list already", 1),
            ("refused by the block list of today", 4),
            ("all its events were left out", 1),
            ("listed no more: its events were left out", 1),
            (
                "filed under video instead of other by the classifier of today",
                1
            ),
            ("without its dict: refused by the block list of today", 1),
        ]),
        "{report}"
    );
    assert_eq!(
        why(&report, "events"),
        reasons(&[
            ("refused by the block list of today", 4),
            ("invalid: bad signature", 2),
            ("a comment on a torrent that is not stored", 1),
        ]),
        "{report}"
    );
    assert_eq!(
        why(&report, "media, linked by hand"),
        reasons(&[("IMDb id out of range, left empty", 1)])
    );
    assert_eq!(
        why(&report, "torrent_media, by hand"),
        reasons(&[("its torrent was left out", 1)])
    );
    assert_eq!(
        why(&report, "cursors"),
        reasons(&[("its relay is not known", 1)])
    );
    assert_eq!(why(&report, "trust_cache"), reasons(&[("not a score", 1)]));
    assert_eq!(
        why(&report, "probes"),
        reasons(&[
            ("its torrent was left out", 1),
            ("its files are not what a probe writes", 1),
            ("the dict of its torrent was left out", 1),
        ])
    );
    let t = table(&report, "torrents");
    assert_eq!((t.old, t.new), (55, 49));
    let s = &report.sources;
    assert_eq!((s["both"].old, s["both"].new), (5, 2));
    assert_eq!((s["nostr"].old, s["nostr"].new), (5, 4));
    assert_eq!((report.sample.torrents, report.sample.different), (49, 0));
    assert_eq!(report.blocked_but_listed, 2);

    // A torrent of each kind.
    let doc = |n| torrent_doc(&new, n);
    let hybrid = doc(n::HYBRID).await.unwrap();
    assert_eq!(hybrid["infohash_v2"], format!("\\x{}", "ab".repeat(32)));
    assert_eq!(hybrid["added"], T0 + 100);
    assert_eq!(hybrid["seen"], T0 + 40);
    assert_eq!(hybrid["attrs"]["resolution"], "2160p");
    assert_eq!(hybrid["supplied_by"], "eee");
    let live = &hybrid["live"];
    assert_eq!(
        [
            &live["seeders"],
            &live["leechers"],
            &live["completed"],
            &live["indexed_peers"]
        ],
        [12, 3, 40, 12]
    );
    // Boosts of the old server end, its date to come stays.
    assert_eq!(
        (&live["lane"], &live["hot_until"]),
        (&json!(0), &Value::Null)
    );
    assert!(live["due"].as_i64().unwrap() > magnetar_core::now() + 2 * DAY);
    assert_eq!(live["dht_only"], false);

    let line = doc(n::NEWLINE).await.unwrap();
    assert_eq!(line["title"], "Line\nBreak.2019.720p.HDTV");
    assert_eq!(
        line["files"],
        json!(["dir name/a b.mkv\n_\nc \t\\ {x},\"y\".mkv"])
    );
    let dht_first = doc(n::BOTH_DHT_FIRST).await.unwrap();
    assert_eq!(dht_first["first_source"], 2);
    assert_eq!(dht_first["attrs"]["resolution"], "1080p");
    assert_eq!(
        dht_first["live"]["dht_only"], false,
        "its listing has a tracker"
    );
    assert_eq!(dht_first["live"]["source"], "discovery");
    let nostr_first = doc(n::BOTH_NOSTR_FIRST).await.unwrap();
    assert_eq!(nostr_first["first_source"], 1);
    assert_eq!(nostr_first["attrs"]["resolution"], "2160p", "named by Ann");
    assert_eq!(nostr_first["seen"], T0 + 415);
    assert_eq!(nostr_first["added"], T0 + 430);
    assert_eq!(
        nostr_first["names"],
        json!(["Nostr.First.2023.2160p.WEB.x265-GRP", "Second.Name.480p"])
    );
    let only = doc(n::NOSTR_ONLY).await.unwrap();
    assert_eq!(only["fetched_at"], Value::Null);
    assert_eq!(only["live"]["lane"], 1);
    assert_eq!(only["attrs"]["resolution"], "720p");
    assert_eq!(
        doc(n::NUL).await.unwrap()["names"],
        json!(["NulName.2020.1080p"])
    );
    for gone in [
        n::BLOCKED,
        n::REFUSED_DICT,
        n::REFUSED_EVENT,
        n::REFUSED_BOTH,
        n::BAD_SIGNATURE,
        n::UNKNOWN_CODE,
    ] {
        assert!(doc(gone).await.is_none(), "{gone}");
    }
    assert!(doc(n::BLOCKED_BY_WORKER).await.is_some());
    assert_eq!(
        doc(n::BAD_SIGNATURE_DICT).await.unwrap()["names"],
        Value::Null
    );
    // A block takes the dict and the probe, not the clean listing of another publisher.
    for kept in [n::KEPT, n::KEPT_DICT] {
        let d = doc(kept).await.unwrap();
        assert_eq!(d["names"], json!(["Kept.By.Ann.2160p"]));
        assert_eq!(
            (&d["title"], &d["fetched_at"]),
            (&Value::Null, &Value::Null)
        );
        assert_eq!(d["attrs"]["resolution"], "2160p");
        assert_eq!(d["files"].as_array().unwrap().len(), 1);
    }
    let dead = doc(n::DEAD).await.unwrap();
    assert_eq!(
        (&dead["live"]["dead_streak"], &dead["live"]["seeders"]),
        (&json!(6), &json!(0))
    );
    assert_eq!(dead["live"]["dht_only"], true);
    let silent = doc(n::NO_ANSWER).await.unwrap();
    assert_eq!(silent["live"]["answered_at"], Value::Null);
    assert_ne!(silent["live"]["checked_at"], Value::Null);
    assert_eq!(silent["live"]["error_streak"], 0);
    // What was due long ago is spread over the next 14 days.
    for d in [&dead, &silent, &line] {
        let due = d["live"]["due"].as_i64().unwrap() - magnetar_core::now();
        assert!((-120..14 * DAY).contains(&due), "{due}");
    }
    let odd = doc(n::ODD_NUMBERS).await.unwrap();
    assert_eq!(
        (&odd["total_size"], &odd["peers_seen"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(odd["supplied_by"], Value::Null);
    assert_eq!(odd["live"]["trackers_ok"], i16::MAX);
    assert_eq!(doc(n::OLD_CATEGORY).await.unwrap()["category"], "video");
    assert_eq!(doc(n::NO_FILES).await.unwrap()["files"], Value::Null);

    // Ids follow the order in which torrents were first seen.
    let p = new.pool();
    assert!(
        one::<bool>(
            p,
            "SELECT bool_and(first_seen_at >= before) FROM (
                 SELECT first_seen_at, lag(first_seen_at, 1, 'epoch') OVER (ORDER BY id) AS before
                 FROM torrents) t"
        )
        .await
    );
    // The owner's things.
    let count = |sql: &'static str| one::<i64>(p, sql);
    assert_eq!(
        count("SELECT count(*) FROM saved_searches WHERE id IN (4, 9)").await,
        2
    );
    assert_eq!(
        one::<String>(
            p,
            "SELECT value #>> '{}' FROM settings WHERE key = 'ntfy.url'"
        )
        .await,
        "https://ntfy.example"
    );
    assert_eq!(
        count("SELECT count(*) FROM settings").await,
        2 + settings_of_2026(&old).await
    );
    let tags: Vec<String> = one(p, "SELECT tags FROM probes").await;
    assert!(
        tags.contains(&"a:fre".into()) && !tags.contains(&"a:eng".into()),
        "{tags:?}"
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM torrent_media WHERE method = 'manual' AND matcher_version < 1000"
        )
        .await,
        2
    );
    assert_eq!(count("SELECT count(*) FROM media").await, 2);
    // New rows get new ids, and new titles none that the old database ever gave to another one.
    for (sql, above) in [
        (
            "INSERT INTO saved_searches (name, query) VALUES ('new', '{}') RETURNING id",
            8,
        ),
        (
            "INSERT INTO media (kind, title) VALUES ('movie', 'new') RETURNING id",
            1234,
        ),
    ] {
        assert!(count(sql).await > above, "{sql}");
    }
    assert_eq!(
        count("SELECT count(*) FROM trust_cache WHERE listings_done").await,
        0
    );
    assert!(count("SELECT num FROM app_state WHERE key = 'graph_version'").await > 17);
    assert_eq!(
        count("SELECT count(*) FROM events WHERE received_at > now() - interval '1 day'").await,
        0,
        "the moment of arrival is the old one"
    );
    // Counters: no trigger ran, the import set them.
    assert_eq!(count("SELECT count(*) FROM counter_deltas").await, 0);
    assert_eq!(count("SELECT count(*) FROM search_changes").await, 0);
    let mut c = p.acquire().await.unwrap();
    assert_eq!(stats::torrent_count(&mut *c).await.unwrap(), 49);
    let total = |m: &str| format!("SELECT total FROM counters WHERE metric = '{m}'");
    let sampled = "SELECT count(*) FROM torrents WHERE discovered_via = 'sample'";
    let stored = one::<i64>(p, sampled).await;
    assert_eq!(one::<i64>(p, &total("dht_stored_sample")).await, stored);
    assert_eq!(one::<i64>(p, &total("dht_seen_sample")).await, stored + 2);
    assert_eq!(one::<i64>(p, &total("relays_discovered")).await, 3);
}

/// The report says which way a torrent changed category, and counts apart those that the adult
/// filter no longer hides and those it hides now. One that a listing keeps hidden is neither.
#[tokio::test]
async fn the_report_says_which_way_a_category_changed() {
    let Some(old) = empty_old().await else { return };
    let p = old.pool();
    let film = [("x/x.mkv", 4_000_000u64)];
    let adult = "Some.Studio.XXX.1080p.WEB.h264-GRP";
    for (n, title) in [
        (1, "Plain.Show.S01E01.1080p.WEB.h264-GRP"),
        (2, adult),
        (3, "Plain.Show.S01E03.1080p.WEB.h264-GRP"),
    ] {
        old_dict(p, n, T0 + 100 + n as i64, title, &film).await;
    }
    // What the classifier of 2026 is made to have said.
    for (n, category) in [(1, "porn"), (2, "video"), (3, "porn")] {
        let sql = format!(
            "UPDATE dht_torrents SET category = '{category}' WHERE infohash = '{}'",
            ih(n)
        );
        exec(p, &sql).await;
    }
    let listed = release(&Keys::generate(), 3, T0 + 200, adult, &[&["t", "xxx"]]);
    old_event(p, &listed, T0 + 200).await;

    let new = test_db().await.unwrap();
    let report = import(&old, &new).await.unwrap();
    assert_eq!(
        why(&report, "torrents"),
        reasons(&[
            (
                "filed under video instead of porn by the classifier of today",
                2
            ),
            (
                "filed under porn instead of video by the classifier of today",
                1
            ),
        ]),
        "{report}"
    );
    let text = report.to_string();
    for line in [
        "Hidden as adult before, not any more: 1",
        "Not hidden as adult before, hidden now: 1",
    ] {
        assert!(text.contains(line), "{text}");
    }
}

/// Settings that the old migrations write themselves, without the one that is not copied.
async fn settings_of_2026(old: &TestDb) -> i64 {
    one(
        old.pool(),
        "SELECT count(*) FROM settings WHERE key NOT IN ('search.index_id', 'trust.root', 'ntfy.url')",
    )
    .await
}

/// The rows of a new database that do not depend on when it was made.
async fn result(db: &TestDb) -> Vec<String> {
    let mut all = Vec::new();
    for sql in [
        "SELECT encode(infohash, 'hex') || title FROM torrents ORDER BY id",
        "SELECT encode(infohash, 'hex') || coalesce(attrs::text, '') || first_seen_at || added_at
         FROM torrents ORDER BY id",
        "SELECT encode(t.infohash, 'hex') || paths FROM torrent_files f JOIN torrents t
         ON t.id = torrent_id ORDER BY torrent_id, variant",
        "SELECT encode(t.infohash, 'hex') || seeders || checked_at || l.source || lane || dht_only
         FROM liveness l JOIN torrents t ON t.id = torrent_id ORDER BY torrent_id",
        "SELECT encode(event_id, 'hex') || title || trust FROM listings ORDER BY id",
        "SELECT encode(id, 'hex') || received_at || raw FROM events ORDER BY id",
        "SELECT encode(infohash, 'hex') || origin FROM blocked_infohashes ORDER BY infohash",
        "SELECT encode(id, 'hex') FROM blocked_events ORDER BY id",
        "SELECT c::text FROM cursors c ORDER BY relay, kind",
        "SELECT s::text FROM saved_searches s ORDER BY id",
        "SELECT metric || total FROM counters ORDER BY metric",
        "SELECT encode(infohash, 'hex') || files || tags::text FROM probes
         JOIN torrents ON id = torrent_id ORDER BY id",
        "SELECT encode(infohash, 'hex') || media_id FROM torrent_media
         JOIN torrents ON id = torrent_id ORDER BY id",
        "SELECT count(*)::text FROM search_changes",
        "SELECT count(*)::text FROM enrich_retry",
    ] {
        let rows: Vec<Option<String>> = sqlx::query_scalar(sql).fetch_all(db.pool()).await.unwrap();
        all.push(format!("{} {rows:?}", rows.len()));
    }
    all
}

/// The import dies once at every place that it saves, always before the commit, and is started again.
/// The result is that of one run.
#[tokio::test]
async fn dies_at_every_step_and_goes_on() {
    let Some((old, _)) = full_old().await else {
        return;
    };
    let whole = test_db().await.unwrap();
    assert_eq!(import(&old, &whole).await.unwrap().unexplained, 0);

    let new = test_db().await.unwrap();
    // A sequence keeps its value when the transaction is rolled back: it tells the test where it died.
    exec(
        new.pool(),
        "CREATE TABLE deaths (at bigint PRIMARY KEY);
         CREATE SEQUENCE last_death;
         CREATE FUNCTION die() RETURNS trigger LANGUAGE plpgsql AS $$
         DECLARE
             -- The place in the row import is an id, and a transaction that is rolled back uses ids up.
             place bigint := 1 + (hashtextextended(concat_ws(' ', NEW.name,
                                  CASE WHEN NEW.name <> 'import' THEN NEW.cursor END, NEW.detail,
                                  NEW.finished_at IS NULL), 0) & 1152921504606846975);
         BEGIN
             IF NOT EXISTS (SELECT 1 FROM deaths WHERE at = place) THEN
                 PERFORM setval('last_death', place);
                 RAISE EXCEPTION 'killed';
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER die BEFORE INSERT OR UPDATE ON jobs FOR EACH ROW
             WHEN (NEW.name LIKE 'import%') EXECUTE FUNCTION die()",
    )
    .await;
    let mut died: BTreeMap<String, u32> = BTreeMap::new();
    let report = loop {
        match import(&old, &new).await {
            Ok(report) => break report,
            Err(Error::Stopped { phase, .. }) => {
                *died.entry(phase.to_string()).or_default() += 1;
                let n = exec(
                    new.pool(),
                    "INSERT INTO deaths SELECT last_value FROM last_death",
                )
                .await;
                assert_eq!(n, 1);
                // A cursor says that everything before it is stored.
                let early: bool = one(
                    new.pool(),
                    "SELECT EXISTS (SELECT 1 FROM cursors) AND NOT EXISTS (SELECT 1 FROM jobs
                         WHERE name = 'import.events' AND finished_at IS NOT NULL)",
                )
                .await;
                assert!(!early, "{died:?}");
            }
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(report.unexplained, 0, "{report}");
    for phase in [
        "the first look",
        "import.tables",
        "import.torrents",
        "import.events",
        "import.cursors",
        "import.probes",
        "import.media",
        "import.end",
    ] {
        assert!(
            died.get(phase).is_some_and(|n| *n >= 1),
            "{phase}: {died:?}"
        );
    }
    assert!(
        died["import.torrents"] > 5 && died["import.events"] > 2,
        "{died:?}"
    );
    assert_eq!(result(&new).await, result(&whole).await);
    // Also when it died between the last phase and the end.
    let left = "SELECT count(*) FROM jobs WHERE name LIKE 'import%' AND finished_at IS NULL";
    assert_eq!(one::<i64>(new.pool(), left).await, 0);
}

/// A second run after the last phase copies nothing and compares again.
#[tokio::test]
async fn twice_is_the_same_as_once() {
    let Some((old, _)) = full_old().await else {
        return;
    };
    let new = test_db().await.unwrap();
    import(&old, &new).await.unwrap();
    let before = contents(&new).await;
    let report = import(&old, &new).await.unwrap();
    assert_eq!(report.unexplained, 0, "{report}");
    assert_eq!(contents(&new).await, before);
}

/// The report sees a row that was changed or removed, in every table, on either side.
#[tokio::test]
async fn the_report_notices_a_change() {
    let Some((old, _)) = full_old().await else {
        return;
    };
    let new = test_db().await.unwrap();
    let mut last = import(&old, &new).await.unwrap();
    assert_eq!(last.unexplained, 0);
    let h = |n: u64| format!("decode('{}', 'hex')", ih(n));
    let id = |n: u64| format!("(SELECT id FROM torrents WHERE infohash = {})", h(n));
    let changes = [
        (
            "torrents",
            format!("DELETE FROM torrents WHERE infohash = {}", h(100)),
        ),
        (
            "torrents",
            format!(
                "UPDATE torrents SET total_size = 1 WHERE infohash = {}",
                h(101)
            ),
        ),
        (
            "torrents",
            format!(
                "UPDATE torrents SET category = 'book' WHERE infohash = {}",
                h(102)
            ),
        ),
        (
            "sample",
            format!(
                "UPDATE torrents SET title = 'other' WHERE infohash = {}",
                h(103)
            ),
        ),
        (
            "sample",
            format!(
                "UPDATE torrents SET attrs = '{{}}' WHERE infohash = {}",
                h(104)
            ),
        ),
        (
            "sample",
            format!(
                "UPDATE torrents SET added_at = now() WHERE infohash = {}",
                h(105)
            ),
        ),
        (
            "sample",
            format!("DELETE FROM torrent_files WHERE torrent_id = {}", id(106)),
        ),
        (
            "sample",
            format!(
                "UPDATE liveness SET due_at = now() WHERE torrent_id = {}",
                id(107)
            ),
        ),
        (
            "liveness (answers)",
            format!(
                "UPDATE liveness SET seeders = 99 WHERE torrent_id = {}",
                id(n::HYBRID)
            ),
        ),
        (
            "sample",
            "UPDATE listings SET description = 'x' WHERE title LIKE 'Only%'".into(),
        ),
        (
            "listings",
            "DELETE FROM listings WHERE title LIKE 'Second%'".into(),
        ),
        (
            "events",
            "UPDATE events SET raw = replace(raw, 'about it', 'about') WHERE raw LIKE '%Only%'"
                .into(),
        ),
        ("events", "DELETE FROM events WHERE kind = 1984".into()),
        ("comments", "UPDATE comments SET content = 'x'".into()),
        (
            "profiles",
            "UPDATE profiles SET name = 'Eve' WHERE name LIKE 'Ann%'".into(),
        ),
        (
            "follows",
            "DELETE FROM follows WHERE ctid = (SELECT min(ctid) FROM follows)".into(),
        ),
        (
            "mutes",
            "DELETE FROM mutes WHERE source_kind = 10000".into(),
        ),
        (
            "relay_lists",
            "DELETE FROM relay_lists WHERE url LIKE '%two%'".into(),
        ),
        ("probes", "UPDATE probes SET bytes_in = 1".into()),
        (
            "settings",
            "UPDATE settings SET value = '\"x\"' WHERE key = 'ntfy.url'".into(),
        ),
        (
            "saved_searches",
            "DELETE FROM saved_searches WHERE id = 9".into(),
        ),
        (
            "probe_corrections",
            "UPDATE probe_corrections SET lang = 'ger'".into(),
        ),
        (
            "local_overrides",
            "DELETE FROM local_overrides WHERE action = 'block'".into(),
        ),
        (
            "relays",
            "UPDATE relays SET enabled = NOT enabled WHERE source = 'manual'".into(),
        ),
        (
            "cursors",
            "UPDATE cursors SET newest_unix = 1 WHERE kind = 0".into(),
        ),
        (
            "trust_cache",
            "UPDATE trust_cache SET score = 41 WHERE score = 40".into(),
        ),
        (
            "media, linked by hand",
            "UPDATE media SET year = 2000 WHERE id = 7".into(),
        ),
        (
            "torrent_media, by hand",
            "DELETE FROM torrent_media WHERE media_id = 8".into(),
        ),
        (
            "blocked_infohashes",
            "DELETE FROM blocked_infohashes WHERE encode(infohash, 'hex') LIKE 'eeee%'".into(),
        ),
        (
            "blocked_events",
            "DELETE FROM blocked_events WHERE encode(id, 'hex') LIKE 'eeee%'".into(),
        ),
        (
            "broken",
            format!("DELETE FROM liveness WHERE torrent_id = {}", id(108)),
        ),
        // A dict that is gone, but no block that says why.
        (
            "torrents",
            format!(
                "SELECT forget_dicts(ARRAY[{0}]); UPDATE torrents SET attrs = '{{}}' WHERE id = {0}",
                id(n::BOTH_DHT_FIRST)
            ),
        ),
        // A block that nothing in the old database explains.
        (
            "broken",
            format!(
                "INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ({}, 1, 'sweep')",
                h(n::NOSTR_ONLY)
            ),
        ),
    ];
    for (place, sql) in changes {
        assert!(exec(new.pool(), &sql).await > 0, "{sql}");
        let report = import(&old, &new).await.unwrap();
        // The place itself: the sample has every torrent here, and in a real database only some.
        let at = |r: &Report| match place {
            "sample" => r.sample.different,
            "broken" => r.broken.values().sum::<i64>() as u64,
            t => table(r, t).unexplained,
        };
        assert!(at(&report) > at(&last), "{place}: {sql}\n{report}");
        assert!(report.unexplained > last.unexplained, "{sql}\n{report}");
        last = report;
    }
    // Blocked before the import: then no listing of it may be there.
    assert_eq!(last.blocked_but_listed, 2);
    let block = format!(
        "INSERT INTO blocked_infohashes VALUES ('{}', {T0}, 3, 'sweep')",
        ih(n::KEPT)
    );
    exec(old.pool(), &block).await;
    let report = import(&old, &new).await.unwrap();
    assert_eq!(report.blocked_but_listed, 1);
    assert!(report.broken.values().sum::<i64>() > last.broken.values().sum::<i64>());
    last = report;
    // A row of the old database that the copy never saw.
    old_dict(old.pool(), 500, T0, "Came.Later.1080p", &[]).await;
    let report = import(&old, &new).await.unwrap();
    assert!(report.unexplained > last.unexplained);
    assert!(
        table(&report, "torrents")
            .examples
            .iter()
            .any(|e| e.starts_with(&ih(500)))
    );
    // Keys and names of fields only (D53).
    let text = serde_json::to_string(&report).unwrap() + &report.to_string();
    for word in ["Came.Later", "Plain.Show", "ntfy.example", "zorblax", "Eve"] {
        assert!(!text.contains(word), "{word}");
    }
}

/// A dict that Postgres does not take, of a torrent that a publisher lists too: the torrent is there by its
/// listing, and what belonged to the dict is explained.
#[tokio::test]
async fn a_dict_that_postgres_refuses_is_explained() {
    let Some(old) = empty_old().await else { return };
    let p = old.pool();
    for i in 1..=3 {
        let title = if i == 3 {
            "Fine.1080p"
        } else {
            "Refuse.Me.1080p"
        };
        old_dict(p, i, T0 + i as i64, title, &[]).await;
        exec(
            p,
            &format!(
                "INSERT INTO liveness VALUES ('{0}', 5, 1, NULL, NULL, 'udp', 1, 0, {T0} + 99, {T0} + 999);
                 INSERT INTO probe_attrs (infohash, probe_version, probed_at, supplied_by, status,
                     files_probed, files_verified, bytes_in) VALUES ('{0}', 2, {T0}, NULL, 'ok', 0, 0, 1)",
                ih(i)
            ),
        )
        .await;
    }
    let ev = release(&Keys::generate(), 1, T0 + 50, "Listed.1080p", &[]);
    old_event(p, &ev, T0 + 60).await;
    let new = test_db().await.unwrap();
    exec(
        new.pool(),
        "ALTER TABLE torrents ADD CONSTRAINT trap CHECK (title <> 'Refuse.Me.1080p')",
    )
    .await;
    let report = import(&old, &new).await.unwrap();
    assert_eq!(report.unexplained, 0, "{report}");
    assert_eq!(
        why(&report, "torrents"),
        reasons(&[
            ("refused by Postgres", 1),
            ("without its dict, which Postgres refused", 1),
        ])
    );
    for name in ["probes", "liveness (answers)"] {
        assert_eq!(
            why(&report, name),
            reasons(&[("its torrent was left out", 1), ("refused by Postgres", 1)]),
            "{name}"
        );
    }
}

/// What the server does first with the new database: a full build of the index, and the walks, which have
/// nothing left to do even when they are forced.
#[tokio::test]
async fn the_server_finds_everything() {
    let Some((old, _)) = full_old().await else {
        return;
    };
    let new = test_db().await.unwrap();
    import(&old, &new).await.unwrap();
    let feed = Feed::new(new.pools().await);
    let dir = std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>()));
    let idx = SearchIndex::open_for(&feed, dir.clone()).await.unwrap();
    build(&feed, &idx).await.unwrap();
    // All but the one that only Bob lists, whom the owner blocks.
    assert_eq!(idx.num_docs(), 48);
    for (text, hash) in [
        ("hybrid film", n::HYBRID),
        ("nostr first", n::BOTH_NOSTR_FIRST),
        ("dead torrent", n::DEAD),
        ("probed film", n::PROBED),
        ("line break", n::NEWLINE),
        ("plain show s01e117", 117),
    ] {
        let q = SearchQuery {
            text: text.into(),
            min_trust: Some(0),
            limit: 50,
            ..Default::default()
        };
        let page = search(&feed, &idx, &q, 0, magnetar_core::now())
            .await
            .unwrap();
        assert!(page.hits.iter().any(|h| h.infohash == ih(hash)), "{text}");
    }
    drop(idx);
    let _ = std::fs::remove_dir_all(dir);

    let jobs = Jobs::new(new.pools().await.crawl, watch::channel(false).1);
    let mut attrs = Attrs::default();
    assert_eq!(jobs.run(&mut attrs).await.unwrap(), Ended::NothingToDo);
    let mut classes = Reclassify::new(global_screen().unwrap());
    assert_eq!(jobs.run(&mut classes).await.unwrap(), Ended::NothingToDo);
    jobs.restart("attrs").await.unwrap();
    jobs.restart("reclassify").await.unwrap();
    assert_eq!(jobs.run(&mut attrs).await.unwrap(), Ended::Finished);
    assert_eq!((attrs.scanned, attrs.written), (49, 0));
    assert_eq!(jobs.run(&mut classes).await.unwrap(), Ended::Finished);
    assert_eq!((classes.total.changed, classes.total.blocked), (0, 0));
}

/// D229: the import screens every torrent with the present list and age rule, whatever the old version
/// let in.
#[tokio::test]
async fn the_import_applies_the_asian_age_marks() {
    let Some(old) = empty_old().await else { return };
    let film = [("a.mp4", 900_000_000)];
    old_dict(old.pool(), 1, T0, "Studio.XXX.Garden.U-15", &film).await;
    let path = [("十五岁.mp4", 900_000_000)];
    old_dict(old.pool(), 2, T0 + 1, "Studio.XXX.Garden", &path).await;
    old_dict(old.pool(), 3, T0 + 2, "Studio.XXX.Garden.18歳", &film).await;
    old_dict(old.pool(), 4, T0 + 3, "Youth.Cup.U-15.1080p", &film).await;
    let new = test_db().await.unwrap();
    let report = import(&old, &new).await.unwrap();
    assert_eq!(report.unexplained, 0);
    let blocked = "SELECT array_agg(encode(infohash, 'hex') ORDER BY infohash)
                   FROM blocked_infohashes";
    let hashes: Vec<String> = one(new.pool(), blocked).await;
    assert_eq!(hashes, [ih(1), ih(2)]);
    let stored: i64 = one(new.pool(), "SELECT count(*) FROM torrents").await;
    assert_eq!(stored, 2);
}

fn refusal(r: Result<Report, Error>) -> Refusal {
    match r {
        Err(Error::Refused(why)) => why,
        r => panic!("not refused: {:?}", r.map(|r| r.unexplained)),
    }
}

#[tokio::test]
async fn refuses_what_it_cannot_do_safely() {
    let Some(old) = empty_old().await else { return };
    old_dict(old.pool(), 1, T0, "One.1080p", &[]).await;
    let new = test_db().await.unwrap();
    let bare = bare_db().await.unwrap();
    let nothing_there = async |db: &TestDb| {
        assert_eq!(
            one::<i64>(db.pool(), "SELECT count(*) FROM torrents").await,
            0
        );
        assert_eq!(
            one::<i64>(
                db.pool(),
                "SELECT count(*) FROM jobs WHERE name LIKE 'import%'"
            )
            .await,
            0
        );
    };

    assert_eq!(refusal(import(&old, &old).await), Refusal::SameDatabase);
    // The same database by another address.
    let other = new.scoped_url().replace("127.0.0.1", "localhost");
    let same = import::run(&other, &new.scoped_url(), small()).await;
    assert_eq!(refusal(same), Refusal::SameDatabase);
    let newer = test_db().await.unwrap();
    assert_eq!(refusal(import(&newer, &new).await), Refusal::NotOld);
    assert_eq!(refusal(import(&bare, &new).await), Refusal::NotOld);
    assert_eq!(refusal(import(&old, &bare).await), Refusal::NotMigrated);
    let old_too = empty_old().await.unwrap();
    assert!(matches!(
        refusal(import(&old, &old_too).await),
        Refusal::New(Guard::Magnetar2026)
    ));
    let last =
        "DELETE FROM _sqlx_migrations WHERE version = (SELECT max(version) FROM _sqlx_migrations)";
    exec(old_too.pool(), last).await;
    assert!(matches!(
        refusal(import(&old_too, &new).await),
        Refusal::OldVersion(_)
    ));
    nothing_there(&new).await;

    // A server runs on it.
    let lock = RunLock::take(&new.scoped_url(), Role::Serve).await.unwrap();
    let Refusal::Running(holder) = refusal(import(&old, &new).await) else {
        panic!("the lock does nothing")
    };
    assert_eq!(holder.name, "magnetar serve");
    drop(lock);
    nothing_there(&new).await;

    // Torrents of a crawl.
    fixtures::dht_torrent(new.pool(), 77, "Not.Imported.1080p", &[]).await;
    assert_eq!(refusal(import(&old, &new).await), Refusal::Foreign);
    exec(new.pool(), "DELETE FROM torrents").await;
    assert_eq!(import(&old, &new).await.unwrap().unexplained, 0);
    // The server has worked since.
    fixtures::dht_torrent(new.pool(), 78, "Crawled.Later.1080p", &[]).await;
    assert_eq!(refusal(import(&old, &new).await), Refusal::Foreign);
    exec(
        new.pool(),
        &format!(
            "DELETE FROM torrents WHERE infohash = decode('{}', 'hex')",
            ih(78)
        ),
    )
    .await;
    let another = empty_old().await.unwrap();
    assert_eq!(refusal(import(&another, &new).await), Refusal::OtherSource);
}

/// Many plain torrents, by one statement.
pub(crate) async fn generate(pool: &PgPool, n: i64) {
    let sql = format!(
        "INSERT INTO dht_torrents (infohash, title, files, file_count, total_size, category,
             metadata_size, piece_length, first_seen, fetched_at, discovered_via, peers_seen,
             classifier_version, supplied_by)
         SELECT encode(substr(sha256(i::text::bytea), 1, 20), 'hex'),
                'Generated.Show.S' || i % 40 || 'E' || i % 100 || '.1080p.WEB-DL.x264-GRP' || i,
                (SELECT jsonb_agg(jsonb_build_object('path', 'Season ' || i % 40 || '/Generated.Show.'
                     || i || '.part.' || f || '.mkv', 'size', i * f)) FROM generate_series(1, 1 + i % 12) f),
                1 + i % 12, i * 100, 'video', 20000, 262144, {T0} + i, {T0} + i + 60, 'sample', 5, 1, 'eee'
         FROM generate_series(1, {n}) i;
         INSERT INTO liveness SELECT infohash, i % 50, i % 9, NULL, i % 30, 'udp', 1, 0, {T0}, {T0} + 86400
         FROM (SELECT infohash, first_seen - {T0} AS i FROM dht_torrents) d WHERE i % 3 = 0"
    );
    exec(pool, &sql).await;
}

/// The command itself, killed with SIGKILL while it writes torrents, then run again; and once its lock is
/// taken away half way.
#[tokio::test]
async fn the_command_survives_a_kill() {
    let Some(old) = empty_old().await else { return };
    let new = test_db().await.unwrap();
    generate(old.pool(), 6000).await;
    let ann = Keys::generate();
    for i in 0..3 {
        let ev = release(&ann, 9000 + i, T0 + i as i64, "Some.Listing.1080p", &[]);
        old_event(old.pool(), &ev, T0).await;
    }
    let state =
        std::env::temp_dir().join(format!("magnetar-import-{:016x}", rand::random::<u64>()));
    let command = |pause: &str| {
        let mut c = Command::new(BIN);
        c.args(["import", "--from", &old.scoped_url(), "--pause-ms", pause])
            .env("DATABASE_URL", new.scoped_url())
            .env("XDG_STATE_HOME", &state)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    };
    let mut child = command("500")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while one::<i64>(
        new.pool(),
        "SELECT coalesce(max(cursor), 0) FROM jobs WHERE name = 'import.torrents'",
    )
    .await
        < 1000
    {
        assert!(Instant::now() < deadline, "it never began");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let half: i64 = one(new.pool(), "SELECT count(*) FROM torrents").await;
    assert!((1000..6000).contains(&half), "{half}");

    // Postgres frees the lock of the killed one a moment later. The next one loses it to a server: that is
    // no refusal, it has stored something.
    let holder = async |there: bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let pid = lock_holder(&new).await;
            if pid.is_some() == there {
                return pid;
            }
            assert!(Instant::now() < deadline, "the lock");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    holder(false).await;
    let child = command("5000").spawn().unwrap();
    let pid = holder(true).await.unwrap();
    let kill = format!("SELECT pg_terminate_backend({pid}, 5000)");
    assert!(one::<bool>(new.pool(), &kill).await);
    let server = RunLock::take(&new.scoped_url(), Role::Serve).await.unwrap();
    let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("magnetar serve"), "{text}");
    assert!(text.contains("run the same command again"), "{text}");
    assert!(
        !text.contains("refused") && text.contains(PROMISE),
        "{text}"
    );
    let more: i64 = one(new.pool(), "SELECT count(*) FROM torrents").await;
    assert!((half + 1..6000).contains(&more), "{half} {more}");
    drop(server);

    let run = async || {
        // As above.
        for _ in 0..100 {
            let mut c = command("0");
            let out = tokio::task::spawn_blocking(move || c.output().unwrap())
                .await
                .unwrap();
            if out.status.code() != Some(REFUSED_EXIT) {
                return out;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("refused");
    };
    let out = run().await;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let log = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(0), "{text}{log}");
    assert!(text.contains(PROMISE), "{text}");
    assert!(log.contains("going on at torrents"), "{log}");
    let file = std::fs::read(state.join("magnetar/import-report.json")).unwrap();
    let report: Value = serde_json::from_slice(&file).unwrap();
    assert_eq!(report["unexplained"], 0);
    assert_eq!(report["promise"], PROMISE);
    assert_eq!(report["categories"]["video"]["new"], 6000);
    assert_eq!(
        one::<i64>(new.pool(), "SELECT count(*) FROM torrents").await,
        6003
    );

    // A difference: another exit code.
    exec(
        new.pool(),
        "UPDATE torrents SET total_size = 3 WHERE total_size = 100",
    )
    .await;
    let out = run().await;
    assert_eq!(out.status.code(), Some(import::UNEXPLAINED_EXIT));
    assert!(String::from_utf8_lossy(&out.stdout).contains(PROMISE));

    // Refused: the sentence is there too.
    let other = "UPDATE jobs SET detail = '{\"source\": \"other\"}' WHERE name = 'import'";
    exec(new.pool(), other).await;
    let out = command("0").output().unwrap();
    assert_eq!(out.status.code(), Some(REFUSED_EXIT));
    assert!(String::from_utf8_lossy(&out.stderr).contains(PROMISE));
    let _ = std::fs::remove_dir_all(state);
}

/// Listings of the benchmark.
const EVENTS: i64 = 50_000;

/// How long 1 million torrents take. `cargo test --release` gives the number that counts.
#[tokio::test]
#[ignore = "benchmark: minutes, and some GB of disk"]
async fn bench_a_million_torrents() {
    let Some(old) = empty_old().await else { return };
    let new = test_db().await.unwrap();
    // The full-text index and the triggers of the old schema only slow the filling down.
    exec(
        old.pool(),
        "DROP INDEX dht_torrents_search_tsv;
         ALTER TABLE dht_torrents DISABLE TRIGGER USER",
    )
    .await;
    let started = Instant::now();
    generate(old.pool(), 1_000_000).await;
    exec(
        old.pool(),
        "INSERT INTO torrent_infohashes (infohash, events, dht) SELECT infohash, 0, true FROM dht_torrents
             ON CONFLICT DO NOTHING;
         INSERT INTO liveness_schedule (infohash, born, due_at, checked_at)
             SELECT d.infohash, d.first_seen, coalesce(l.expires_at, -d.first_seen), l.checked_at
             FROM dht_torrents d LEFT JOIN liveness l USING (infohash) ON CONFLICT DO NOTHING;
         ANALYZE dht_torrents, liveness, liveness_schedule",
    )
    .await;
    // As in the real one: a probe for every 7th dict, and listings, half of them of a dict.
    exec(
        old.pool(),
        r#"INSERT INTO probe_attrs (infohash, probe_version, probed_at, supplied_by, status,
                 files_probed, files_verified, bytes_in)
             SELECT infohash, 2, fetched_at, 'eee', 'ok', 1, 1, 65536 FROM dht_torrents
             WHERE total_size % 700 = 0;
         INSERT INTO probe_files SELECT infohash, '[{"i": 0, "size": 40, "label": "video.mkv",
                 "confidence": 100, "verified": true, "video": {"container": "matroska",
                 "video": [{"codec": "hevc", "width": 3840, "height": 2160}],
                 "audio": [{"codec": "ac3", "lang": "eng"}]}}]' FROM probe_attrs"#,
    )
    .await;
    let k = Keys::generate();
    for i in 0..EVENTS {
        let hash = hex::encode(&Sha256::digest((i * 2).to_string())[..20]);
        let x = [
            "x",
            if i % 2 == 0 {
                &hash
            } else {
                &ih(1 << 40 | i as u64)
            },
        ];
        let title = format!("Listed.Show.S01E{i}.1080p.WEB.x264-GRP");
        let path = format!("{title}/{title}.mkv");
        let tags: [&[&str]; 4] = [
            &x,
            &["title", &title],
            &["file", &path, "4000000000"],
            &["tracker", "udp://tracker.example.org:1337/announce"],
        ];
        let ev = sign(&k, 2003, T0 + i, &tags, "about it");
        old_event(old.pool(), &ev, T0 + i + 5).await;
    }
    eprintln!("filled in {:.0?}", started.elapsed());
    let started = Instant::now();
    let report = import::run(&old.scoped_url(), &new.scoped_url(), Options::default())
        .await
        .unwrap();
    eprintln!(
        "{report}\nimported and compared in {:.0?}",
        started.elapsed()
    );
    let phases: Vec<(String, f64)> = sqlx::query_as(
        "SELECT name, extract(epoch FROM finished_at - started_at)::float8 FROM jobs
         WHERE finished_at IS NOT NULL ORDER BY started_at",
    )
    .fetch_all(new.pool())
    .await
    .unwrap();
    eprintln!("{phases:?}");
    assert_eq!(report.unexplained, 0);
}
