//! The torrents of both sources with their file lists and seed state, in the order they were first seen:
//! ids are given in that order, and pages without a search sort by id.

use futures::TryStreamExt;
use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::model::TorrentFile;
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{Connection, FromRow, PgConnection, PgPool};

use super::{Import, Place, Progress};
use crate::db::cpu;
use crate::db::errors::{error_class, row_level};
use crate::db::files;
use crate::db::nostr::ingest::blocked;
use crate::db::torrents::{OldDict, OldNames, OldSeeds, OldTorrent, block, insert_old};
use crate::dht::screen::{Screen, Verdict};

pub(super) const NAME: &str = "import.torrents";
/// `sources.id`.
pub(super) const NOSTR: i16 = 1;
const DHT: i16 = 2;
/// Torrents whose next check was due while nobody checked are spread over this time.
const SPREAD_SECS: i64 = 14 * 86_400;
/// What `torrents` takes for granted when a dict is new: the next check a week later.
const DISCOVERY_SECS: i64 = 7 * 86_400;
/// Text in one statement. Postgres takes 256 MB in one JSON value; most batches have under 1 MB.
const STATEMENT_BYTES: usize = 16 << 20;

/// A torrent and the oldest moment either source knows it from.
type Sighted = (i64, InfoHash);

/// Every torrent of the old database, oldest first: 32 bytes each in memory. The second number counts
/// the rows whose hash is none.
async fn order(old: &mut PgConnection) -> sqlx::Result<(Vec<Sighted>, u64)> {
    let mut rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT infohash, min(at)::bigint FROM (
             SELECT infohash, first_seen AS at FROM dht_torrents
             UNION ALL
             SELECT t.infohash, least(t.created_at, e.received_at)
             FROM torrents t JOIN events e ON e.id = t.event_id) s
         GROUP BY infohash",
    )
    .fetch(old);
    let mut all = Vec::new();
    let mut bad = 0;
    while let Some((hash, at)) = rows.try_next().await? {
        match lower_hex(&hash) {
            Some(h) => all.push((moment(at), h)),
            None => bad += 1,
        }
    }
    all.sort_unstable();
    Ok((all, bad))
}

/// The old code wrote every hash as lowercase hex.
pub(super) fn lower_hex(s: &str) -> Option<InfoHash> {
    s.parse().ok().filter(|h: &InfoHash| h.to_string() == s)
}

/// The same bounds as `moment!` in SQL.
fn moment(at: i64) -> i64 {
    at.clamp(0, 4_102_444_800)
}

/// What the old database says about one torrent.
#[derive(FromRow)]
pub(super) struct Old {
    pub infohash: String,
    /// None: it has no dict. So for the next 12.
    pub title: Option<String>,
    files: Option<Json<Value>>,
    infohash_v2: Option<String>,
    total_size: Option<i64>,
    file_count: Option<i32>,
    metadata_size: Option<i32>,
    piece_length: Option<i32>,
    first_seen: Option<i64>,
    fetched_at: Option<i64>,
    discovered_via: Option<String>,
    peers_seen: Option<i32>,
    supplied_by: Option<String>,
    /// When its oldest event was stored. None: no publisher lists it. So for the next.
    stored_at: Option<i64>,
    listed_from: Option<i64>,
    /// None: there is no row of counts. So for the next 8.
    source: Option<String>,
    seeders: Option<i32>,
    leechers: Option<i32>,
    completed: Option<i32>,
    dht_peers: Option<i32>,
    trackers_ok: Option<i32>,
    trackers_failed: Option<i32>,
    checked_at: Option<i64>,
    expires_at: Option<i64>,
    due_at: Option<i64>,
    dead_streak: Option<i16>,
}

const READ: &str = r#"
SELECT u.h AS infohash, d.title, d.files, d.infohash_v2, d.total_size, d.file_count, d.metadata_size,
       d.piece_length, d.first_seen, d.fetched_at, d.discovered_via, d.peers_seen, d.supplied_by,
       n.stored_at, n.listed_from, l.source, l.seeders, l.leechers, l.completed,
       l.dht_peers_est AS dht_peers, l.trackers_ok, l.trackers_failed,
       coalesce(l.checked_at, s.checked_at) AS checked_at, l.expires_at, s.due_at, s.dead_streak
FROM unnest($1::text[]) WITH ORDINALITY AS u(h, n)
LEFT JOIN dht_torrents d ON d.infohash = u.h
LEFT JOIN LATERAL (
    SELECT min(e.received_at) AS stored_at, min(least(t.created_at, e.received_at)) AS listed_from
    FROM torrents t JOIN events e ON e.id = t.event_id WHERE t.infohash = u.h) n ON true
LEFT JOIN liveness l ON l.infohash = u.h
LEFT JOIN liveness_schedule s ON s.infohash = u.h
ORDER BY u.n
"#;

/// These torrents, in this order.
pub(super) async fn read(old: &mut PgConnection, hashes: &[String]) -> sqlx::Result<Vec<Old>> {
    sqlx::query_as(READ).bind(hashes).fetch_all(old).await
}

/// `[{path, size}]`; what is no size is none.
pub(super) fn files_of(v: &Value) -> Vec<TorrentFile> {
    let all = v.as_array().map_or(&[][..], Vec::as_slice);
    all.iter()
        .map(|f| TorrentFile {
            path: f["path"].as_str().unwrap_or_default().to_string(),
            size: f["size"].as_u64(),
        })
        .collect()
}

/// What is written for an old torrent.
#[allow(clippy::large_enum_variant)]
pub(super) enum New {
    Torrent(OldTorrent),
    /// The content screen of today refuses its names: only the hash is kept (D53).
    Refused(InfoHash),
}

impl Old {
    /// The new row. `begun`: when the import began, the same after every interruption.
    pub(super) fn renew(&self, infohash: InfoHash, screen: &dyn Screen, begun: i64) -> New {
        let positive = |n: Option<i32>| n.unwrap_or(0).max(0);
        let dict = match (&self.title, self.fetched_at) {
            (Some(title), Some(fetched)) => {
                let files = files_of(self.files.as_ref().map_or(&Value::Null, |f| &f.0));
                let names = OldNames::new(title, &files);
                if let Verdict::Block(_) = names.verdict(screen) {
                    return New::Refused(infohash);
                }
                let (paths, sizes) = files::encode(&names.files);
                Some(OldDict {
                    fetched: moment(fetched),
                    total_size: self.total_size.unwrap_or(0).max(0),
                    file_count: positive(self.file_count),
                    metadata_size: positive(self.metadata_size),
                    piece_length: self.piece_length.filter(|p| *p >= 0),
                    peers_seen: positive(self.peers_seen),
                    infohash_v2: (self.infohash_v2.as_deref())
                        .and_then(|h| h.parse::<Key32>().ok()),
                    category: names.class.category.as_str(),
                    via: self.discovered_via.clone().unwrap_or_default(),
                    supplied_by: (self.supplied_by.clone()).filter(|w| (1..=32).contains(&w.len())),
                    attrs: names.attrs(),
                    title: names.title,
                    paths,
                    sizes,
                })
            }
            _ => None,
        };
        // The source that was stored first names the torrent.
        let (first_source, added) = match (&dict, self.stored_at.map(moment)) {
            (Some(d), Some(listed)) if listed < d.fetched => (NOSTR, listed),
            (Some(d), _) => (DHT, d.fetched),
            (None, listed) => (NOSTR, listed.unwrap_or(begun)),
        };
        let first_seen =
            (self.first_seen.into_iter().chain(self.listed_from).min()).map_or(added, moment);
        New::Torrent(OldTorrent {
            infohash,
            first_seen,
            added,
            first_source,
            seeds: self.seeds(infohash, first_seen, dict.as_ref(), begun),
            dict,
        })
    }

    /// The category that the classifier of today finds. None: it has no dict.
    pub(super) fn category(&self) -> Option<&'static str> {
        let files = files_of(self.files.as_ref().map_or(&Value::Null, |f| &f.0));
        let names = OldNames::new(self.title.as_ref()?, &files);
        Some(names.class.category.as_str())
    }

    fn seeds(
        &self,
        infohash: InfoHash,
        first_seen: i64,
        dict: Option<&OldDict>,
        begun: i64,
    ) -> OldSeeds {
        let count = |n: Option<i32>| n.map(|n| n.max(0));
        let small = |n: Option<i32>| i16::try_from(n.unwrap_or(0).max(0)).unwrap_or(i16::MAX);
        let source = match self.source.as_deref() {
            Some("udp") => "udp",
            Some("http") => "http",
            Some("dht") => "dht",
            Some("dht_values") => "dht_values",
            _ => "none",
        };
        let [a, b, c, d, ..] = infohash.0;
        let spread = begun + i64::from(u32::from_be_bytes([a, b, c, d])) % SPREAD_SECS;
        let checked = self.checked_at.map(moment);
        let mut s = OldSeeds {
            lane: 0,
            // A date to come is part of the old rhythm.
            due: (self.due_at.map(moment))
                .filter(|d| *d > begun)
                .unwrap_or(spread),
            checked,
            answered: None,
            fresh_until: None,
            seeders: None,
            leechers: None,
            completed: None,
            dht_peers: None,
            indexed_peers: None,
            dead_streak: self.dead_streak.unwrap_or(0).max(0),
            trackers_ok: small(self.trackers_ok),
            trackers_failed: small(self.trackers_failed),
            // Until a listing with a tracker clears it (`liveness::trackers_listed`).
            dht_only: !matches!(source, "udp" | "http"),
            source: "none",
        };
        match (checked, dict) {
            (Some(at), _) if source != "none" => {
                s.answered = Some(at);
                s.fresh_until = Some(self.expires_at.map_or(at, moment));
                s.seeders = count(self.seeders);
                s.leechers = count(self.leechers);
                s.completed = count(self.completed);
                s.dht_peers = count(self.dht_peers);
                s.source = source;
            }
            (Some(_), _) => {}
            // Never checked: the peers that were known when the dict was fetched, as for a new one.
            (None, Some(d)) => {
                s.answered = Some(d.fetched);
                s.fresh_until = Some(d.fetched + DISCOVERY_SECS);
                s.dht_peers = Some(d.peers_seen.max(1));
                s.source = "discovery";
            }
            (None, None) => {
                s.lane = 1;
                s.due = first_seen;
            }
        }
        s.indexed_peers = s.seeders.max(s.dht_peers);
        s
    }
}

pub(super) async fn run(imp: &Import, old: &mut PgConnection) -> sqlx::Result<()> {
    let Some(mut place) = imp.place(NAME).await? else {
        return Ok(());
    };
    tracing::info!("import: reading the list of old torrents");
    let (all, bad) = order(old).await?;
    if bad > 0 {
        tracing::warn!("import: {bad} old torrents have no valid infohash and are left out");
    }
    let from = match &place.after {
        Some(after) => all.partition_point(|s| key(s) <= *after),
        None => 0,
    };
    let mut progress = Progress::new("torrents", all.len(), from);
    let mut chunks = all[from..].chunks(imp.opts.batch);
    let mut next = match chunks.next() {
        Some(c) => Some((c, read_chunk(old, c).await?)),
        None => None,
    };
    while let Some((chunk, rows)) = next.take() {
        let ahead = async {
            match chunks.next() {
                Some(c) => read_chunk(old, c).await.map(|r| Some((c, r))),
                None => Ok(None),
            }
        };
        let (written, read) = tokio::join!(write(imp, &mut place, chunk, rows), ahead);
        written?;
        next = read?;
        progress.add(chunk.len());
        imp.pause().await;
    }
    // Without statistics the plans of the next phases could read whole tables.
    sqlx::query("ANALYZE torrents, torrent_files, liveness")
        .execute(&imp.pool)
        .await?;
    imp.finish(&imp.pool, NAME, &place).await
}

fn key((at, hash): &Sighted) -> String {
    // Of one length, so that text and number have the same order.
    format!("{at:010} {hash}")
}

async fn read_chunk(old: &mut PgConnection, chunk: &[Sighted]) -> sqlx::Result<Vec<Old>> {
    let hashes: Vec<String> = chunk.iter().map(|(_, h)| h.to_string()).collect();
    read(old, &hashes).await
}

async fn write(
    imp: &Import,
    place: &mut Place,
    chunk: &[Sighted],
    rows: Vec<Old>,
) -> sqlx::Result<()> {
    let hashes: Vec<InfoHash> = chunk.iter().map(|(_, h)| *h).collect();
    let blocked = blocked(&imp.pool, &hashes).await?;
    let todo: Vec<(InfoHash, Old)> = (hashes.into_iter().zip(rows))
        .filter(|(h, _)| !blocked.contains(h))
        .collect();
    let mut torrents = Vec::with_capacity(todo.len());
    let mut refused = Vec::new();
    for new in renew_all(&todo, &*imp.screen, imp.begun) {
        match new {
            New::Torrent(t) => torrents.push(t),
            New::Refused(h) => refused.push(h),
        }
    }
    place.after = chunk.last().map(key);
    place.done += chunk.len() as u64;

    let mut tx = imp.pool.begin().await?;
    block(&mut tx, &refused, imp.screen.rule_version(), "sweep").await?;
    for part in parts(&torrents) {
        insert(&mut tx, part, &mut place.refused).await?;
    }
    imp.save(&mut *tx, NAME, place).await?;
    tx.commit().await
}

/// Classify and screen on every core but one: it is most of the work of this phase.
fn renew_all(rows: &[(InfoHash, Old)], screen: &dyn Screen, begun: i64) -> Vec<New> {
    let threads =
        std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).max(1));
    let one = |part: &[(InfoHash, Old)]| -> Vec<New> {
        part.iter()
            .map(|(h, o)| o.renew(*h, screen, begun))
            .collect()
    };
    cpu(|| {
        std::thread::scope(|s| {
            let parts: Vec<_> = (rows.chunks(rows.len().div_ceil(threads).max(1)))
                .map(|part| s.spawn(move || one(part)))
                .collect();
            let done = parts.into_iter();
            done.flat_map(|p| p.join().expect("no panic while classifying"))
                .collect()
        })
    })
}

/// Cut a batch by the size of its texts.
fn parts(rows: &[OldTorrent]) -> impl Iterator<Item = &[OldTorrent]> {
    let mut rest = rows;
    std::iter::from_fn(move || {
        let mut bytes = 0;
        let n = (rest.iter())
            .take_while(|t| {
                let first = bytes == 0;
                bytes += 500
                    + t.dict
                        .as_ref()
                        .map_or(0, |d| d.paths.len() + 20 * d.sizes.len());
                first || bytes <= STATEMENT_BYTES
            })
            .count();
        let (part, after) = rest.split_at(n);
        rest = after;
        (!part.is_empty()).then_some(part)
    })
}

/// Values that Postgres refuses do not stop the others (D110): such a torrent is left out, and named in
/// the report by its hash.
async fn insert(
    conn: &mut PgConnection,
    rows: &[OldTorrent],
    refused: &mut Vec<String>,
) -> sqlx::Result<()> {
    let mut left = vec![rows];
    while let Some(part) = left.pop() {
        let mut savepoint = conn.begin().await?;
        match insert_old(&mut savepoint, part).await {
            Ok(_) => savepoint.commit().await?,
            Err(e) if row_level(&e) => {
                savepoint.rollback().await?;
                if let [one] = part {
                    tracing::warn!("import: {} refused: {}", one.infohash, error_class(&e));
                    refused.push(one.infohash.to_string());
                } else {
                    let (a, b) = part.split_at(part.len() / 2);
                    left.extend([b, a]);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Torrents that have neither a dict nor a listing: their events were refused.
pub(super) async fn remove_empty(pool: &PgPool) -> sqlx::Result<u64> {
    let r = sqlx::query(
        "DELETE FROM torrents t WHERE t.fetched_at IS NULL
             AND NOT EXISTS (SELECT 1 FROM listings l WHERE l.torrent_id = t.id)",
    )
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}
