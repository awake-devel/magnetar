//! Results of metadata fetches (docs/DHT.md): verified dicts become torrents, blocked ones
//! a hash on the block list, everything else a status in `dht_seen`.
//!
//! One transaction per batch, one statement per kind of result, however many there are (W4). A dict the
//! database refuses does not cost the others their place: the batch is then written again dict by dict,
//! and the refused one is closed (D110).
//!
//! The content screen (D53) decides **before** any statement that carries a name. Without a screen no
//! dict is even classified, and nothing named is written. Nothing here logs a name.

use std::collections::{HashMap, HashSet};

use magnetar_core::dht::Via;
use magnetar_core::hash::InfoHash;
use magnetar_core::metainfo::{FetchFailure, Fetched, Outcome, PeerError};
use sqlx::{Connection, PgConnection, PgPool};

use super::pools::repeat_on_deadlock;
use super::torrents::{Dict, StoredDict, Supply, block, insert_dicts};
use super::triage::lock_held;
use crate::db::cpu;
use crate::db::errors::{error_class, row_level};
use crate::dht::screen::{Screen, UNSCREENED_RETRY_SECS, Verdict};
use crate::geo::GeoCode;

/// Results per call of [`persist`]: with more, a transaction could reach its limit of 60 s.
pub const BATCH_MAX: usize = 500;

/// `dht_seen.status`: may be tried again.
const FAILED: i16 = 2;
/// `dht_seen.status`: final.
const INVALID: i16 = 3;
const PRIVATE: i16 = 4;
const V2_ONLY: i16 = 5;
const OVERSIZE: i16 = 6;

/// `dht_seen.last_error` of a verified dict that the database refused (D110).
pub const STORE_ERROR: &str = "store_error";
/// Failure code of a fetch that sent no packet.
pub const NOT_TRIED: &str = "not_tried";

/// A finished fetch.
#[derive(Clone, Debug)]
pub struct FetchResult {
    /// The hash it was triaged under.
    pub sighted: InfoHash,
    pub via: Via,
    /// Peers known when the fetch started.
    pub peers_seen: usize,
    pub end: End,
}

/// How a fetch ended.
#[derive(Clone, Debug)]
pub enum End {
    /// Verified against the hash.
    Dict(Box<Fetched>),
    /// As reported by a worker older than D119.
    Private,
    /// No v1 infohash to store it under.
    V2Only,
    /// The bytes match the hash and are no usable dict; the code says why.
    Invalid(&'static str),
    /// Larger than the server accepts.
    Oversize,
    /// The code of the failure. An attempt is used: again after 1, 6 and 24 hours, then never.
    Failed(&'static str),
    /// No packet was sent: no turn within the pace, no room in the budget of the line, or only peers
    /// known to be silent. That says nothing about the hash, so it costs no attempt.
    NotTried,
}

impl From<Result<Outcome, FetchFailure>> for End {
    fn from(r: Result<Outcome, FetchFailure>) -> Self {
        match r {
            Ok(Outcome::Ok(f)) => End::Dict(f),
            Ok(Outcome::Private) => End::Private,
            Ok(Outcome::V2Only) => End::V2Only,
            Ok(Outcome::Invalid(e)) => End::Invalid(e.code()),
            Err(f) if f.oversize => End::Oversize,
            Err(f) => End::failed(f.code()),
        }
    }
}

impl End {
    /// A failure by its code, [`NOT_TRIED`] included.
    pub fn failed(code: &'static str) -> Self {
        if code == NOT_TRIED {
            End::NotTried
        } else {
            End::Failed(code)
        }
    }
}

/// What [`persist`] did, in results.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Persisted {
    /// Torrents that got their dict: new ones, and those known from a listing.
    pub stored: u64,
    /// Verified, but the torrent has its dict already, or the v1 hash of a hybrid is known or blocked.
    pub not_new: u64,
    /// Verified hybrids that were seen under their v2 hash; also in `stored` or `not_new`.
    pub alias: u64,
    /// Refused by the content screen.
    pub blocked: u64,
    /// Stored dicts that a block took away: the caller has the search index woken when there are any.
    pub forgotten: u64,
    /// Verified, but there is no content screen: due again in 6 hours.
    pub unscreened: u64,
    pub private: u64,
    pub v2_only: u64,
    /// `row_errors` included.
    pub invalid: u64,
    pub oversize: u64,
    pub failed: u64,
    pub not_tried: u64,
    /// Dicts the database refused.
    pub row_errors: u64,
    /// Sighted hashes whose result changed nothing, because the worker no longer holds them: an earlier
    /// upload was written, or another worker took the hash over. In no count above but `row_errors`.
    /// Reports, and also dicts that were not stored (no screen, or refused by the database): the hashes,
    /// not a number, because only the caller knows which of them were reports.
    pub late: HashSet<InfoHash>,
    /// For the crawl map (`CrawlMap::add_stored`): where each stored torrent was first heard of. Without
    /// those triaged with no country database, and empty for the probe backfill, which discovers nothing.
    pub stored_geo: Vec<GeoCode>,
}

/// Statement `fetch_failed` of the schema's hot paths, for final statuses too.
const FETCH_FAILED: &str = r#"
WITH k AS MATERIALIZED (
    SELECT infohash FROM dht_seen WHERE infohash = ANY ($1) ORDER BY infohash FOR UPDATE
)
UPDATE dht_seen s SET status = u.status, attempts = s.attempts + 1, last_error = u.err,
    next_attempt_at = CASE WHEN u.status = 2 THEN now() + CASE s.attempts + 1
        WHEN 1 THEN interval '1 hour' WHEN 2 THEN interval '6 hours'
        WHEN 3 THEN interval '24 hours' END END
FROM k JOIN unnest($1, $2, $3) AS u(h, status, err) ON u.h = k.infohash
WHERE s.infohash = k.infohash
"#;

/// Failed, not queued, so that an announce heard by any worker brings the hash back after 10 minutes;
/// otherwise it is due in an hour, for whoever sees it first.
const NOT_TRIED_YET: &str = r#"
WITH k AS MATERIALIZED (
    SELECT infohash FROM dht_seen WHERE infohash = ANY ($1) ORDER BY infohash FOR UPDATE
)
UPDATE dht_seen s SET status = 2, next_attempt_at = now() + interval '1 hour', last_error = $2,
    holder = NULL
FROM k WHERE s.infohash = k.infohash
"#;

/// Statement `unscreened` of the schema's hot paths.
const UNSCREENED: &str = r#"
WITH k AS MATERIALIZED (
    SELECT infohash FROM dht_seen WHERE infohash = ANY ($1) ORDER BY infohash FOR UPDATE
)
UPDATE dht_seen s SET status = 0, next_attempt_at = now() + make_interval(secs => $2),
    last_error = 'unscreened'
FROM k WHERE s.infohash = k.infohash
"#;

/// Statement `seen_done` of the schema's hot paths: the row has done its work.
const SEEN_DONE: &str = r#"
WITH k AS MATERIALIZED (
    SELECT infohash FROM dht_seen WHERE infohash = ANY ($1) ORDER BY infohash FOR UPDATE
)
DELETE FROM dht_seen s USING k WHERE s.infohash = k.infohash
RETURNING s.infohash, s.src_cc, s.src_asn
"#;

/// Statement `seen_alias` of the schema's hot paths: a hybrid seen under its v2 hash. The row stays, or
/// the hybrid would be fetched again each time that hash is sampled.
const SEEN_ALIAS: &str = r#"
WITH k AS MATERIALIZED (
    SELECT infohash FROM dht_seen WHERE infohash = ANY ($1) ORDER BY infohash FOR UPDATE
)
UPDATE dht_seen s SET status = 8, next_attempt_at = NULL, last_error = NULL
FROM k WHERE s.infohash = k.infohash RETURNING s.infohash, s.src_cc, s.src_asn
"#;

/// A batch after the CPU work, by what has to be written.
#[derive(Default)]
struct Batch {
    /// Every hash in it.
    sighted: Vec<InfoHash>,
    /// Passed the screen, in order of infohash.
    dicts: Vec<Dict>,
    refused: Vec<Refused>,
    unscreened: Vec<InfoHash>,
    not_tried: Vec<InfoHash>,
    /// Status and code.
    reports: Vec<(InfoHash, i16, &'static str)>,
}

/// A dict the screen refused: only its hashes are kept.
struct Refused {
    sighted: InfoHash,
    v1: InfoHash,
}

impl Batch {
    fn new(results: &[FetchResult], screen: Option<&dyn Screen>) -> Self {
        let mut b = Self::default();
        for r in results {
            let h = r.sighted;
            b.sighted.push(h);
            match &r.end {
                End::Dict(f) => match screen {
                    None => b.unscreened.push(h),
                    Some(screen) => {
                        // Classified first: the context tier of the screen needs the adult result.
                        let (dict, class) = Dict::new(f, r.via, r.peers_seen);
                        match screen.verdict(&f.info.all_names, class.screen_adult()) {
                            Verdict::Allow => b.dicts.push(dict),
                            Verdict::Block(_) => b.refused.push(Refused {
                                sighted: h,
                                v1: dict.infohash,
                            }),
                        }
                    }
                },
                End::Private => b.reports.push((h, PRIVATE, "private")),
                End::V2Only => b.reports.push((h, V2_ONLY, "v2_only")),
                End::Invalid(code) => b.reports.push((h, INVALID, code)),
                End::Oversize => b.reports.push((h, OVERSIZE, PeerError::Oversize.code())),
                End::Failed(code) => b.reports.push((h, FAILED, code)),
                End::NotTried => b.not_tried.push(h),
            }
        }
        // The order `insert_dicts` locks in, for when they go in one by one. Stable: of two dicts with
        // the same v1 hash the first is stored.
        b.dicts.sort_by_key(|d| d.infohash);
        b
    }
}

/// Write the results of fetches, at most [`BATCH_MAX`], each hash once.
///
/// `from.worker` is who uploads them. A report without a dict counts only while that worker holds the
/// hash, looked at under the lock of the row: the same upload twice at the same time uses one attempt.
/// A dict is stored whoever holds the hash, because it was verified; the caller has checked with
/// [`held`](super::triage::held) that the worker may upload it at all.
///
/// An error means that nothing was written and the hashes are still queued: send the batch again.
pub async fn persist(
    pool: &PgPool,
    results: &[FetchResult],
    screen: Option<&dyn Screen>,
    from: Supply<'_>,
) -> sqlx::Result<Persisted> {
    if results.is_empty() {
        return Ok(Persisted::default());
    }
    // Seconds of CPU on a hostile dict (D71): before the transaction, and off the async workers.
    let batch = cpu(|| Batch::new(results, screen));
    let version = screen.map_or(0, |s| s.rule_version());
    let run = |one_by_one: bool| {
        let batch = &batch;
        repeat_on_deadlock(move || async move {
            let mut tx = pool.begin().await?;
            let done = write(&mut tx, batch, version, from, one_by_one).await?;
            tx.commit().await?;
            Ok(done)
        })
    };
    match run(false).await {
        Err(e) if row_level(&e) && !batch.dicts.is_empty() => {
            // The class only: the message could quote a name (D53).
            tracing::warn!("DHT batch refused, now dict by dict: {}", error_class(&e));
            run(true).await
        }
        r => r,
    }
}

async fn write(
    conn: &mut PgConnection,
    b: &Batch,
    rule_version: i16,
    from: Supply<'_>,
    one_by_one: bool,
) -> sqlx::Result<Persisted> {
    let mut out = Persisted::default();
    // First: the statements below take rows of `dht_seen` in several rounds.
    let mut held = lock_held(conn, from.worker, &b.sighted).await?;

    // Before the dicts: one of them may have the same v1 hash.
    let hashes: HashSet<InfoHash> = b.refused.iter().flat_map(|r| [r.v1, r.sighted]).collect();
    out.forgotten = block(conn, &Vec::from_iter(hashes), rule_version, "dht").await?;
    out.blocked = b.refused.len() as u64;

    let (stored, refused) = if one_by_one {
        insert_one_by_one(conn, &b.dicts, from).await?
    } else {
        (insert_dicts(conn, &b.dicts, from).await?, HashSet::new())
    };
    out.stored = stored.len() as u64;
    out.row_errors = refused.len() as u64;
    out.not_new = b.dicts.len() as u64 - out.stored - out.row_errors;

    // After the dicts, which read the first sighting there.
    let written = || b.dicts.iter().filter(|d| !refused.contains(&d.sighted));
    let is_alias = |d: &&Dict| d.sighted != d.infohash;
    let alias: Vec<InfoHash> = written().filter(is_alias).map(|d| d.sighted).collect();
    let done: Vec<InfoHash> = written()
        .filter(|d| !is_alias(d))
        .map(|d| d.sighted)
        .chain(b.refused.iter().map(|r| r.sighted))
        .collect();
    out.alias = alias.len() as u64;
    let mut src = close(conn, SEEN_DONE, &done).await?;
    src.extend(close(conn, SEEN_ALIAS, &alias).await?);
    if !from.backfill {
        out.stored_geo = stored
            .iter()
            .filter_map(|s| src.remove(&s.sighted))
            .collect();
    }

    // Each hash once: a second report for it finds it no longer held.
    let mut mine = |h: &InfoHash| {
        let is_mine = held.remove(h);
        if !is_mine {
            out.late.insert(*h);
        }
        is_mine
    };
    let unscreened: Vec<InfoHash> = (b.unscreened.iter().copied()).filter(&mut mine).collect();
    let not_tried: Vec<InfoHash> = (b.not_tried.iter().copied()).filter(&mut mine).collect();
    let refused = refused.into_iter().map(|h| (h, INVALID, STORE_ERROR));
    let reports: Vec<(InfoHash, i16, &str)> = (b.reports.iter().copied())
        .chain(refused)
        .filter(|r| mine(&r.0))
        .collect();
    out.unscreened = unscreened.len() as u64;
    out.not_tried = not_tried.len() as u64;
    let with = |status: i16| reports.iter().filter(|r| r.1 == status).count() as u64;
    out.private = with(PRIVATE);
    out.v2_only = with(V2_ONLY);
    out.oversize = with(OVERSIZE);
    out.failed = with(FAILED);
    out.invalid = with(INVALID);
    if !unscreened.is_empty() {
        sqlx::query(UNSCREENED)
            .bind(unscreened)
            .bind(UNSCREENED_RETRY_SECS as f64)
            .execute(&mut *conn)
            .await?;
    }
    if !not_tried.is_empty() {
        sqlx::query(NOT_TRIED_YET)
            .bind(not_tried)
            .bind(NOT_TRIED)
            .execute(&mut *conn)
            .await?;
    }
    if !reports.is_empty() {
        sqlx::query(FETCH_FAILED)
            .bind(reports.iter().map(|r| r.0).collect::<Vec<_>>())
            .bind(reports.iter().map(|r| r.1).collect::<Vec<_>>())
            .bind(reports.iter().map(|r| r.2).collect::<Vec<_>>())
            .execute(conn)
            .await?;
    }
    Ok(out)
}

/// The fallback of D110: each dict in a savepoint of its own. Returns those stored, and the sighted
/// hashes of those refused, whose bytes would be refused again.
async fn insert_one_by_one(
    conn: &mut PgConnection,
    dicts: &[Dict],
    from: Supply<'_>,
) -> sqlx::Result<(Vec<StoredDict>, HashSet<InfoHash>)> {
    let (mut stored, mut refused) = (Vec::new(), HashSet::new());
    for d in dicts {
        let mut savepoint = conn.begin().await?;
        match insert_dicts(&mut savepoint, std::slice::from_ref(d), from).await {
            Ok(s) => {
                savepoint.commit().await?;
                stored.extend(s);
            }
            Err(e) if row_level(&e) => {
                savepoint.rollback().await?;
                refused.insert(d.sighted);
                tracing::warn!("DHT dict refused: {}", error_class(&e));
            }
            Err(e) => return Err(e),
        }
    }
    Ok((stored, refused))
}

/// Run [`SEEN_DONE`] or [`SEEN_ALIAS`]: where the closed hashes were first heard of, if that was
/// resolved.
async fn close(
    conn: &mut PgConnection,
    sql: &'static str,
    hashes: &[InfoHash],
) -> sqlx::Result<HashMap<InfoHash, GeoCode>> {
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(InfoHash, Option<String>, Option<i32>)> =
        sqlx::query_as(sql).bind(hashes).fetch_all(conn).await?;
    Ok(rows
        .into_iter()
        .filter_map(|(h, cc, asn)| {
            let asn = asn.and_then(|a| u32::try_from(a).ok());
            Some((h, GeoCode::from_parts(Some(&cc?), asn)))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_fetch() {
        let failed = |oversize| {
            End::from(Err(FetchFailure {
                error: PeerError::Connect,
                oversize,
                peers_tried: 1,
                skipped: 0,
            }))
        };
        assert!(matches!(failed(false), End::Failed(c) if c == PeerError::Connect.code()));
        assert!(matches!(failed(true), End::Oversize));
        assert!(matches!(End::failed(NOT_TRIED), End::NotTried));
        assert!(matches!(End::failed("timeout"), End::Failed("timeout")));
        assert!(matches!(End::from(Ok(Outcome::Private)), End::Private));
        assert!(matches!(End::from(Ok(Outcome::V2Only)), End::V2Only));
    }
}
