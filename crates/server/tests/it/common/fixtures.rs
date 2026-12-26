//! Rows (`common::test_db`), made by the real writers: a DHT torrent, a listing
//! with its event, a checked torrent. Infohashes and keys come from small numbers, as in
//! [`super::ih`].

use std::collections::HashMap;

use magnetar_core::dht::Via;
use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::metainfo::info::{InfoFile, InfoSummary};
use magnetar_core::metainfo::{Fetched, Outcome};
use magnetar_core::model::{ProbeFile, ProbeVideo, ProbeVideoTrack};
use magnetar_server::db::files;
use magnetar_server::db::liveness::trackers_listed;
use magnetar_server::db::torrents::{Claim, Claimed, Dict, Supply, insert_dicts, put_claims};
use magnetar_server::db::triage::{For, Sighting, triage};
use magnetar_server::fleet::proto::ProbeReport;
use sqlx::types::Json;
use sqlx::{FromRow, PgConnection, PgPool};

use super::T;

pub fn hash(n: u64) -> InfoHash {
    super::ih(n).parse().unwrap()
}

/// A verified v1 dict, seen under its own hash.
pub fn fetched(n: u64, name: &str, files: &[(&str, u64)]) -> Fetched {
    let mut all_names = vec![name.to_string()];
    all_names.extend(files.iter().map(|(p, _)| p.to_string()));
    Fetched {
        sighted: hash(n).0,
        v1: hash(n).0,
        v2: None,
        info: InfoSummary {
            name: name.into(),
            files: files
                .iter()
                .map(|(p, s)| InfoFile {
                    path: p.to_string(),
                    size: *s,
                })
                .collect(),
            total_size: files.iter().map(|(_, s)| s).sum(),
            piece_length: Some(262_144),
            private: false,
            meta_version: None,
            has_pieces: true,
            has_file_tree: false,
            all_names,
        },
        metadata_size: 1000,
        peers_tried: 1,
        raw: None,
    }
}

/// The same as a result of the fetcher.
pub fn outcome(f: Fetched) -> Outcome {
    Outcome::Ok(Box::new(f))
}

/// Ready to store: seen by a sample, with 3 peers.
pub fn dict(n: u64, name: &str, files: &[(&str, u64)]) -> Dict {
    Dict::new(&fetched(n, name, files), Via::Sample, 3).0
}

/// Store a DHT torrent (or the dict of one that is listed) and return its id.
pub async fn dht_torrent(pool: &PgPool, n: u64, name: &str, files: &[(&str, u64)]) -> i64 {
    dht_torrent_from(pool, None, n, name, files).await
}

/// [`dht_torrent`] supplied by a crawl worker.
pub async fn dht_torrent_from(
    pool: &PgPool,
    worker: Option<&str>,
    n: u64,
    name: &str,
    files: &[(&str, u64)],
) -> i64 {
    let mut tx = pool.begin().await.unwrap();
    let from = Supply {
        worker,
        ..Default::default()
    };
    let stored = insert_dicts(&mut tx, &[dict(n, name, files)], from)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(stored.len(), 1, "blocked, or it has its dict already");
    stored[0].id
}

#[derive(Clone, Copy, Debug)]
pub struct Listed {
    pub torrent_id: i64,
    pub listing_id: i64,
    /// The torrent is new.
    pub fresh: bool,
    pub files_variant: Option<i16>,
    /// For `trackers_listed`.
    pub claimed: Claimed,
}

/// Store a Nostr torrent: its event, the torrent when it is not known, and the listing, trust 0.
pub async fn listing(pool: &PgPool, t: T) -> Listed {
    let mut tx = pool.begin().await.unwrap();
    let l = listing_in(&mut tx, t).await;
    trackers_listed(&mut tx, &[l.claimed]).await.unwrap();
    tx.commit().await.unwrap();
    l
}

/// `put_claims` for one listing.
pub async fn put_claim(conn: &mut PgConnection, c: &Claim) -> sqlx::Result<Claimed> {
    let mut done = put_claims(conn, &[c]).await?;
    done.pop().ok_or(sqlx::Error::RowNotFound)
}

/// [`listing`] inside a transaction of the test, which calls `trackers_listed` at its end if the
/// listing names a tracker and that matters.
pub async fn listing_in(conn: &mut PgConnection, t: T) -> Listed {
    let (p, raw) = t.build();
    let key = |s: &str| s.parse::<Key32>().unwrap();
    sqlx::query(
        "INSERT INTO events (id, pubkey, created_unix, kind, raw) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(key(&p.event_id))
    .bind(key(&p.pubkey))
    .bind(p.created_at)
    .bind(i32::from(raw.kind))
    .bind(raw.to_json())
    .execute(&mut *conn)
    .await
    .unwrap();
    let claim = Claim::new(&p).unwrap();
    let c = put_claim(conn, &claim).await.unwrap();
    let listing_id = sqlx::query_scalar(
        "INSERT INTO listings (torrent_id, created_unix, published_unix, total_size, file_count,
             source_id, files_variant, pow_bits, event_id, publisher, category, title, source_url,
             category_path, hashtags, trackers, external_ids, description)
         VALUES ($1, $2, $3, $4, $5, 1, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
         RETURNING id",
    )
    .bind(c.id)
    .bind(p.created_at)
    .bind(p.published_at)
    .bind(p.total_size.map(|s| s as i64))
    .bind(p.files.len() as i32)
    .bind(c.files_variant)
    .bind(i16::from(p.pow_bits))
    .bind(key(&p.event_id))
    .bind(key(&p.pubkey))
    .bind(p.category.as_str())
    .bind(&claim.title)
    .bind(&p.source_url)
    .bind(&p.category_path)
    .bind(&p.hashtags)
    .bind(&p.trackers)
    .bind(Json(&p.external_ids))
    .bind(&p.description)
    .fetch_one(conn)
    .await
    .unwrap();
    Listed {
        torrent_id: c.id,
        listing_id,
        fresh: c.fresh,
        files_variant: c.files_variant,
        claimed: c,
    }
}

/// Make this torrent one that a tracker answered for just now: `seeders`, next check in 7 days, and
/// the search index knows.
pub async fn checked(pool: &PgPool, torrent_id: i64, seeders: i32) {
    let r = sqlx::query(
        "UPDATE liveness SET lane = 0, checked_at = now(), answered_at = now(), source = 'udp',
             due_at = now() + interval '7 days', fresh_until = now() + interval '7 days',
             seeders = $2, leechers = 0, completed = 0, dht_peers_est = NULL,
             indexed_peers = $2, trackers_ok = 1
         WHERE torrent_id = $1",
    )
    .bind(torrent_id)
    .bind(seeders)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(r.rows_affected(), 1);
}

/// Make every torrent an hour old, so that followers see it (rule 20).
pub async fn age(pool: &PgPool) {
    sqlx::query("UPDATE torrents SET added_at = now() - interval '1 hour'")
        .execute(pool)
        .await
        .unwrap();
}

/// The files of a torrent as stored, per variant.
pub async fn file_lists(pool: &PgPool, torrent_id: i64) -> Vec<(i16, Vec<String>)> {
    let rows: Vec<(i16, String, Vec<Option<i64>>)> = sqlx::query_as(
        "SELECT variant, paths, sizes FROM torrent_files WHERE torrent_id = $1 ORDER BY variant",
    )
    .bind(torrent_id)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(v, p, s)| {
            (
                v,
                files::decode(&p, &s).into_iter().map(|f| f.path).collect(),
            )
        })
        .collect()
}

/// A row of `dht_seen`.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct Seen {
    pub status: i16,
    pub via: i16,
    pub attempts: i16,
    /// Minutes until it is due, rounded.
    pub due_min: Option<i32>,
    pub last_error: Option<String>,
    pub holder: Option<String>,
}

pub async fn seen(pool: &PgPool, h: InfoHash) -> Option<Seen> {
    sqlx::query_as(
        "SELECT status, via, attempts, last_error, holder,
                round(extract(epoch FROM next_attempt_at - now()) / 60)::int AS due_min
         FROM dht_seen WHERE infohash = $1",
    )
    .bind(h)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// Let time pass for the rows of `dht_seen`.
pub async fn minutes_pass(pool: &PgPool, minutes: i32) {
    sqlx::query(
        "UPDATE dht_seen SET first_seen_at = first_seen_at - d, last_seen_at = last_seen_at - d,
             next_attempt_at = next_attempt_at - d
         FROM make_interval(mins => $1) AS d",
    )
    .bind(minutes)
    .execute(pool)
    .await
    .unwrap();
}

/// Triage these hashes for a worker, all seen by a sample or all by an announce. Returns those queued.
pub async fn queue(
    pool: &PgPool,
    worker: Option<&str>,
    via: Via,
    hashes: &[InfoHash],
) -> Vec<InfoHash> {
    let batch: Vec<Sighting> = hashes
        .iter()
        .map(|h| Sighting {
            hash: *h,
            via,
            geo: None,
        })
        .collect();
    let by = For {
        worker,
        ..Default::default()
    };
    let mut queued = triage(pool, &batch, by).await.unwrap().queued;
    queued.sort_unstable();
    queued
}

/// Counter increments since the last call.
pub async fn deltas(pool: &PgPool) -> HashMap<String, i64> {
    let rows: Vec<(String, i64)> = sqlx::query_as("DELETE FROM counter_deltas RETURNING metric, n")
        .fetch_all(pool)
        .await
        .unwrap();
    let mut out = HashMap::new();
    for (metric, n) in rows {
        *out.entry(metric).or_default() += n;
    }
    out
}

/// Expected value of [`deltas`].
pub fn counted(want: &[(&str, i64)]) -> HashMap<String, i64> {
    want.iter().map(|(k, n)| (k.to_string(), *n)).collect()
}

/// A probed Matroska file, as a worker reports it.
pub fn mkv_file(i: u32, size: u64) -> ProbeFile {
    ProbeFile {
        i,
        size,
        label: "video.mkv".into(),
        confidence: 97,
        verified: true,
        flags: vec!["agreed".into()],
        game: None,
        video: Some(ProbeVideo {
            container: "matroska".into(),
            duration_ms: Some(5_400_000),
            video: vec![ProbeVideoTrack {
                codec: "hevc".into(),
                height: Some(2160),
                width: Some(3840),
                hdr: vec!["dolby_vision".into()],
                ..Default::default()
            }],
            ..Default::default()
        }),
    }
}

/// A probe report of the current version that went well.
pub fn report(files: Vec<ProbeFile>) -> ProbeReport {
    ProbeReport {
        v: magnetar_core::probe::PROBE_VERSION,
        status: "ok".into(),
        bytes_in: 262_144,
        uploaded: 0,
        peers: 1,
        files,
    }
}
