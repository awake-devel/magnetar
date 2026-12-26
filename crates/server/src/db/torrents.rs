//! The hub `torrents` with `torrent_files`: the only module that inserts into
//! `torrents`. The same call writes the `liveness` row, the file list and the attributes.
//!
//! Two sources, two ways in: [`insert_dicts`] for fetched info dicts (a batch, DHT), and
//! [`put_claims`] for what publishers list (a page of Nostr events), which leaves the `listings` rows
//! to its caller. [`insert_old`] is a third one, for the import of an old database. The first two build
//! their input first ([`Dict::new`], [`Claim::new`]), because parsing is CPU work that belongs outside a
//! transaction.
//!
//! **Attributes** are parsed from the first name a torrent got: the dict when the DHT was first
//! (`first_source`), else the first listing stored; from the other source when that one is gone.
//! Ingest and the walks of [`super::jobs`] agree on this, also when a source comes back, and both
//! parse the text as it is stored, so a walk that finds nothing new writes nothing. That holds as
//! long as whoever deletes a listing and keeps its torrent calls [`refresh_attrs`]; without it the
//! attributes of the deleted name stay until the next walk.
//!
//! **Transactions.** Functions with a `&mut PgConnection` write several statements and must run in
//! a transaction of the caller, which commits; put it in
//! [`repeat_on_deadlock`](super::pools::repeat_on_deadlock). Functions with a `&PgPool` do that
//! themselves. A transaction that touches several torrents takes them in order: by infohash in
//! `insert_dicts` and `put_claims`, by id elsewhere. The rows of `liveness` are always taken by id, so
//! the claims of a transaction leave them to one call of
//! [`trackers_listed`](super::liveness::trackers_listed) at its end.

use std::collections::{HashMap, HashSet};

use magnetar_core::classify::Classification;
use magnetar_core::dht::Via;
use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::liveness::can_scrape;
use magnetar_core::metainfo::Fetched;
use magnetar_core::metainfo::info::{DISPLAY_MAX, truncate_utf8};
use magnetar_core::model::{Category, ParsedTorrent, TorrentFile};
use magnetar_core::release::{ReleaseAttrs, parse_release};
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{FromRow, PgConnection, PgExecutor, PgPool};

use super::files;
use super::pools::{commit_durably, repeat_on_deadlock};
use crate::db::cpu;
use crate::dht::classify::classify;
use crate::dht::screen::{Screen, Verdict};

/// Files kept per list; `file_count` is the real number.
pub const FILES_MAX: usize = 5000;
/// Torrents per transaction of [`forget_worker`].
const FORGET_BATCH: i64 = 500;
/// Ids per statement of [`forget_worker`]: no index knows the supplier, and a statement of the
/// crawl pool may not read the whole table (60 s).
const FORGET_WINDOW: i64 = 20_000;

/// Ids of the torrents that exist, for the edge where infohashes come in. Unknown ones are left out.
pub async fn ids_of(
    ex: impl PgExecutor<'_>,
    hashes: &[InfoHash],
) -> sqlx::Result<HashMap<InfoHash, i64>> {
    let rows: Vec<(InfoHash, i64)> =
        sqlx::query_as("SELECT infohash, id FROM torrents WHERE infohash = ANY($1)")
            .bind(hashes)
            .fetch_all(ex)
            .await?;
    Ok(rows.into_iter().collect())
}

fn text(s: &str) -> String {
    crate::db::types::clean(s).into_owned()
}

fn to_i32(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// Files as they are read back from `torrent_files`.
fn as_stored(files: &[TorrentFile]) -> Vec<TorrentFile> {
    let (paths, sizes) = files::encode(files);
    files::decode(&paths, &sizes)
}

// ---------------------------------------------------------------------------------------------
// Info dicts
// ---------------------------------------------------------------------------------------------

/// Name and files of a dict as they are stored.
fn names_of<'a>(
    name: &str,
    files: impl Iterator<Item = (&'a str, Option<u64>)>,
) -> (String, Vec<TorrentFile>) {
    let cut = |s: &str| {
        let mut s = text(s);
        truncate_utf8(&mut s, DISPLAY_MAX);
        s
    };
    let files: Vec<TorrentFile> = files
        .map(|(path, size)| TorrentFile {
            path: cut(path),
            size,
        })
        .collect();
    (cut(name), as_stored(&files))
}

/// A verified info dict, ready for [`insert_dicts`].
#[derive(Clone, Debug)]
pub struct Dict {
    /// The hash it was triaged under: differs from `infohash` for a hybrid seen by its v2 hash.
    pub sighted: InfoHash,
    pub infohash: InfoHash,
    pub category: Category,
    infohash_v2: Option<Key32>,
    title: String,
    total_size: i64,
    file_count: i32,
    metadata_size: i32,
    piece_length: Option<i32>,
    via: Via,
    peers_seen: i32,
    attrs: ReleaseAttrs,
    paths: String,
    sizes: String,
}

impl Dict {
    /// Classify the torrent by all its files, keep the first [`FILES_MAX`], parse its attributes.
    /// Pure, silent, and seconds of CPU on a hostile dict (D71): not on an async worker, not in a
    /// transaction. The caller asks the content screen (D53) with
    /// [`Classification::screen_adult`] **before** it stores the result.
    pub fn new(f: &Fetched, via: Via, peers_seen: usize) -> (Self, Classification) {
        let files = f.info.files.iter().map(|x| (x.path.as_str(), Some(x.size)));
        let (title, all) = names_of(&f.info.name, files);
        let class = classify(&title, &all);
        let kept = &all[..all.len().min(FILES_MAX)];
        let (paths, sizes) = files::encode(kept);
        let dict = Self {
            sighted: InfoHash(f.sighted),
            infohash: InfoHash(f.v1),
            category: class.category,
            infohash_v2: f.v2.map(Key32),
            attrs: parse_release(&title, kept, class.category),
            title,
            total_size: i64::try_from(f.info.total_size).unwrap_or(i64::MAX),
            file_count: to_i32(all.len()),
            metadata_size: to_i32(f.metadata_size),
            // A negative length is nonsense the table refuses; it is not worth the torrent.
            piece_length: f
                .info
                .piece_length
                .and_then(|p| i32::try_from(p).ok())
                .filter(|p| *p >= 0),
            via,
            peers_seen: to_i32(peers_seen),
            paths,
            sizes: files::sizes_literal(&sizes),
        };
        (dict, class)
    }
}

/// Who fetched a batch of dicts, and why.
#[derive(Clone, Copy, Debug, Default)]
pub struct Supply<'a> {
    /// Crawl worker (D113), 1 to 32 bytes; None: the server itself.
    pub worker: Option<&'a str>,
    /// Store a hybrid that was seen under its v2 hash even if its v1 hash is known.
    pub fetch_known: bool,
    /// Fetched again for the probe backfill (D118): counted as `probe_backfill_dht_rows`, not as a
    /// discovery. Implies `fetch_known`.
    pub backfill: bool,
}

/// A dict that [`insert_dicts`] wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromRow)]
pub struct StoredDict {
    pub sighted: InfoHash,
    pub id: i64,
    /// The torrent is new. False: it was known from a listing and got its dict.
    pub fresh: bool,
}

/// Statement `persist` of the schema's hot paths, with five differences. A dict without a single
/// file gets no list, which `torrent_files` would refuse. A listed torrent takes the date of the
/// first DHT sighting when that is older: the caller deletes the row of `dht_seen` next. A dict that
/// comes back to a torrent the DHT had first names it again. A new torrent is `dht_only`: nobody has
/// named a tracker for it. And of several dicts with one infohash the first counts that is not left
/// out: a hybrid of a listed torrent must not stand in the way of the dict seen under the v1 hash.
const PERSIST: &str = r#"
WITH u AS MATERIALIZED (
    SELECT DISTINCT ON (infohash) *
    FROM unnest($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) WITH ORDINALITY
        AS u(sighted, infohash, infohash_v2, title, category, total_size, file_count,
             metadata_size, piece_length, via, peers_seen, attrs, paths, sizes, n)
    WHERE $16 OR sighted = infohash
       OR NOT EXISTS (SELECT 1 FROM torrents k WHERE k.infohash = u.infohash)
    ORDER BY infohash, n
), ins AS (
    INSERT INTO torrents AS t (first_seen_at, fetched_at, total_size, file_count, metadata_size,
        piece_length, peers_seen, first_source, infohash, infohash_v2, category, discovered_via,
        supplied_by, title, attrs)
    SELECT coalesce(d.first_seen_at, now()), now(), u.total_size, u.file_count, u.metadata_size,
           u.piece_length, u.peers_seen, 2, u.infohash, u.infohash_v2, u.category, u.via, $15,
           u.title, u.attrs
    FROM u LEFT JOIN dht_seen d ON d.infohash = u.sighted
    WHERE NOT EXISTS (SELECT 1 FROM blocked_infohashes b WHERE b.infohash = u.infohash)
    ORDER BY u.infohash
    ON CONFLICT (infohash) DO UPDATE SET            -- known from a listing: add the dict
        fetched_at = EXCLUDED.fetched_at, total_size = EXCLUDED.total_size,
        file_count = EXCLUDED.file_count, metadata_size = EXCLUDED.metadata_size,
        piece_length = EXCLUDED.piece_length, peers_seen = EXCLUDED.peers_seen,
        infohash_v2 = EXCLUDED.infohash_v2, category = EXCLUDED.category,
        discovered_via = EXCLUDED.discovered_via, supplied_by = EXCLUDED.supplied_by,
        title = EXCLUDED.title, first_seen_at = least(t.first_seen_at, EXCLUDED.first_seen_at),
        attrs = CASE WHEN t.first_source = 2 THEN EXCLUDED.attrs
                     ELSE coalesce(t.attrs, EXCLUDED.attrs) END
    WHERE t.fetched_at IS NULL
    RETURNING t.id, t.infohash, t.discovered_via, t.peers_seen, old.id IS NULL AS fresh
), files AS (
    INSERT INTO torrent_files (torrent_id, variant, paths, sizes)
    SELECT i.id, 0, u.paths, u.sizes::bigint[] FROM ins i JOIN u USING (infohash)
    WHERE u.paths <> '' ORDER BY i.id
), sched AS (                                       -- seed state from discovery, check in 7 days
    INSERT INTO liveness (torrent_id, lane, due_at, answered_at, fresh_until, dht_peers_est,
                          indexed_peers, source, dht_only)
    SELECT id, 0, d.due, now(), d.due, d.peers, d.peers, 'discovery', true
    FROM ins, LATERAL (SELECT now() + interval '7 days' * (1 + (id % 1000) / 10000.0) AS due,
                              greatest(peers_seen, 1) AS peers) d     -- one peer served the dict
    WHERE fresh ORDER BY id
), again AS (                                       -- the matchers may have passed this id already
    INSERT INTO enrich_retry AS e (torrent_id, matcher)
    SELECT id, m FROM ins CROSS JOIN (VALUES (1::int2), (2::int2)) AS v (m) WHERE NOT fresh
    ORDER BY id, m
    ON CONFLICT (torrent_id, matcher) DO UPDATE SET due_at = now(), attempts = 0
), cnt AS (
    INSERT INTO counter_deltas (metric, n)
    SELECT 'dht_stored_' || discovered_via, count(*) FROM ins WHERE NOT $17 GROUP BY 1
    UNION ALL
    SELECT CASE WHEN $17 THEN 'probe_backfill_dht_rows' ELSE 'dht_torrents_added' END, count(*)
    FROM ins HAVING count(*) > 0
)
SELECT u.sighted, i.id, i.fresh FROM ins i JOIN u USING (infohash)
"#;

/// Store screened dicts: the torrent, its file list, attributes, seed-check schedule and counters,
/// in one statement. Returns those written, in no order. Left out: a blocked infohash, a torrent
/// that has its dict already, a hybrid seen by its v2 hash whose v1 is known (unless
/// `fetch_known`), and then the second of two dicts with the same infohash. A torrent known from a
/// listing keeps its attributes, unless the DHT had it first and its dict was forgotten; it takes the
/// older of the two first sightings, and goes back to both matchers.
///
/// `dht_seen` is only read (for the first sighting): the caller closes its rows **afterwards**, in
/// the same transaction, for every verified dict, returned here or not.
///
/// A row the database refuses fails the whole batch (`db::errors::row_level`): the caller then
/// repeats it dict by dict (D110).
pub async fn insert_dicts(
    conn: &mut PgConnection,
    dicts: &[Dict],
    from: Supply<'_>,
) -> sqlx::Result<Vec<StoredDict>> {
    if dicts.is_empty() {
        return Ok(Vec::new());
    }
    // A statement of its own: the next one must see the blocks this may have waited for.
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared($1, 'blocked_infohashes'::regclass::oid::int4)",
    )
    .bind(BLOCKS_LOCK)
    .execute(&mut *conn)
    .await?;
    let d = dicts;
    fn col<'a, T>(d: &'a [Dict], f: impl Fn(&'a Dict) -> T) -> Vec<T> {
        d.iter().map(f).collect()
    }
    sqlx::query_as(PERSIST)
        .bind(col(d, |d| d.sighted))
        .bind(col(d, |d| d.infohash))
        .bind(col(d, |d| d.infohash_v2))
        .bind(col(d, |d| d.title.as_str()))
        .bind(col(d, |d| d.category.as_str()))
        .bind(col(d, |d| d.total_size))
        .bind(col(d, |d| d.file_count))
        .bind(col(d, |d| d.metadata_size))
        .bind(col(d, |d| d.piece_length))
        .bind(col(d, |d| d.via.as_str()))
        .bind(col(d, |d| d.peers_seen))
        .bind(col(d, |d| Json(&d.attrs)))
        .bind(col(d, |d| d.paths.as_str()))
        .bind(col(d, |d| d.sizes.as_str()))
        .bind(from.worker)
        .bind(from.fetch_known || from.backfill)
        .bind(from.backfill)
        .fetch_all(conn)
        .await
}

// ---------------------------------------------------------------------------------------------
// Torrents of an old database
// ---------------------------------------------------------------------------------------------

/// A torrent of an old database, with its own dates, ready for [`insert_old`]. The names of the fields
/// are those of [`INSERT_OLD`]; the check of the import reads the new rows back under the same names.
#[derive(Clone, Debug, serde::Serialize)]
pub struct OldTorrent {
    pub infohash: InfoHash,
    pub first_seen: i64,
    pub added: i64,
    pub first_source: i16,
    #[serde(flatten)]
    pub dict: Option<OldDict>,
    #[serde(flatten)]
    pub seeds: OldSeeds,
}

/// The dict of an old row, classified and parsed by the code of today.
#[derive(Clone, Debug, serde::Serialize)]
pub struct OldDict {
    pub fetched: i64,
    pub total_size: i64,
    pub file_count: i32,
    pub metadata_size: i32,
    pub piece_length: Option<i32>,
    pub peers_seen: i32,
    pub infohash_v2: Option<Key32>,
    pub category: &'static str,
    pub via: String,
    pub supplied_by: Option<String>,
    pub title: String,
    pub attrs: ReleaseAttrs,
    pub paths: String,
    pub sizes: Vec<Option<i64>>,
}

/// Its `liveness` row.
#[derive(Clone, Debug, serde::Serialize)]
pub struct OldSeeds {
    pub lane: i16,
    pub due: i64,
    pub checked: Option<i64>,
    pub answered: Option<i64>,
    pub fresh_until: Option<i64>,
    pub seeders: Option<i32>,
    pub leechers: Option<i32>,
    pub completed: Option<i32>,
    pub dht_peers: Option<i32>,
    pub indexed_peers: Option<i32>,
    pub dead_streak: i16,
    pub trackers_ok: i16,
    pub trackers_failed: i16,
    pub dht_only: bool,
    pub source: &'static str,
}

/// What [`OldDict`] takes from the names of an old row. Seconds of CPU on a hostile dict, as
/// [`Dict::new`].
pub struct OldNames {
    pub title: String,
    pub files: Vec<TorrentFile>,
    pub class: Classification,
}

impl OldNames {
    pub fn new(name: &str, files: &[TorrentFile]) -> Self {
        let kept = files.iter().take(FILES_MAX);
        let (title, files) = names_of(name, kept.map(|f| (f.path.as_str(), f.size)));
        let class = classify(&title, &files);
        Self {
            title,
            files,
            class,
        }
    }

    /// The verdict of the content screen, as in [`reclassify`].
    pub fn verdict(&self, screen: &dyn Screen) -> Verdict {
        let mut names = Vec::with_capacity(self.files.len() + 1);
        names.push(self.title.clone());
        names.extend(self.files.iter().map(|f| f.path.clone()));
        screen.verdict(&names, self.class.screen_adult())
    }

    pub fn attrs(&self) -> ReleaseAttrs {
        parse_release(&self.title, &self.files, self.class.category)
    }
}

const INSERT_OLD: &str = r#"
WITH u AS MATERIALIZED (
    SELECT * FROM ROWS FROM (jsonb_to_recordset($1::text::jsonb) AS (
        infohash text, first_seen bigint, added bigint, first_source smallint, fetched bigint,
        total_size bigint, file_count integer, metadata_size integer, piece_length integer,
        peers_seen integer, infohash_v2 text, category text, via text, supplied_by text, title text,
        attrs jsonb, paths text, sizes bigint[], lane smallint, due bigint, checked bigint,
        answered bigint, fresh_until bigint, seeders integer, leechers integer, completed integer,
        dht_peers integer, indexed_peers integer, dead_streak smallint, trackers_ok smallint,
        trackers_failed smallint, dht_only boolean, source text)) WITH ORDINALITY
), ins AS (
    INSERT INTO torrents (first_seen_at, added_at, fetched_at, total_size, file_count,
        metadata_size, piece_length, peers_seen, first_source, infohash, infohash_v2, category,
        discovered_via, supplied_by, title, attrs)
    SELECT to_timestamp(first_seen), to_timestamp(added), to_timestamp(fetched), total_size,
           file_count, metadata_size, piece_length, coalesce(peers_seen, 0), first_source,
           decode(infohash, 'hex'), decode(infohash_v2, 'hex'), category, via, supplied_by, title,
           attrs
    FROM u ORDER BY ordinality
    ON CONFLICT (infohash) DO NOTHING
    RETURNING id, encode(infohash, 'hex') AS infohash
), hit AS MATERIALIZED (
    SELECT i.id, u.* FROM ins i JOIN u USING (infohash)
), files AS (
    INSERT INTO torrent_files (torrent_id, variant, paths, sizes)
    SELECT id, 0, paths, sizes FROM hit WHERE paths <> '' ORDER BY id
), seeds AS (
    INSERT INTO liveness (torrent_id, lane, due_at, checked_at, answered_at, fresh_until, seeders,
        leechers, completed, dht_peers_est, indexed_peers, dead_streak, trackers_ok,
        trackers_failed, dht_only, source)
    SELECT id, lane, to_timestamp(due), to_timestamp(checked), to_timestamp(answered),
           to_timestamp(fresh_until), seeders, leechers, completed, dht_peers, indexed_peers,
           dead_streak, trackers_ok, trackers_failed, dht_only, source
    FROM hit ORDER BY id
)
SELECT count(*) FROM hit
"#;

/// Store torrents of an old database under new ids, in the order given: the torrent, its file list and
/// its `liveness` row. One that is there already stays as it is. The caller has screened the names and
/// left out the blocked infohashes; a torrent without a dict waits for its listings, which name it.
/// Returns the number of new torrents.
pub async fn insert_old(conn: &mut PgConnection, rows: &[OldTorrent]) -> sqlx::Result<u64> {
    let json = serde_json::to_string(rows).map_err(|e| sqlx::Error::Encode(e.into()))?;
    let n: i64 = sqlx::query_scalar(INSERT_OLD)
        .bind(json)
        .fetch_one(conn)
        .await?;
    Ok(n.unsigned_abs())
}

// ---------------------------------------------------------------------------------------------
// Listings
// ---------------------------------------------------------------------------------------------

/// What a listing says about its torrent, ready for [`put_claims`].
#[derive(Clone, Debug)]
pub struct Claim {
    pub infohash: InfoHash,
    /// The title as stored. The `listings` row must hold exactly this one, or the walk `attrs`
    /// parses another name than ingest did.
    pub title: String,
    created_unix: i64,
    /// It names a tracker that a seed check can ask.
    pub(super) tracker: bool,
    pub(super) attrs: ReleaseAttrs,
    paths: String,
    sizes: Vec<Option<i64>>,
}

impl Claim {
    /// Fails only when the infohash is not hex.
    pub fn new(t: &ParsedTorrent) -> magnetar_core::Result<Self> {
        let title = text(&t.title);
        let kept = &t.files[..t.files.len().min(FILES_MAX)];
        let (paths, sizes) = files::encode(kept);
        Ok(Self {
            infohash: t.infohash.parse()?,
            attrs: parse_release(&title, &files::decode(&paths, &sizes), t.category),
            title,
            created_unix: t.created_at,
            tracker: t.trackers.iter().any(|u| can_scrape(u)),
            paths,
            sizes,
        })
    }
}

/// The torrent of a listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claimed {
    /// `listings.torrent_id`.
    pub id: i64,
    /// The torrent is new.
    pub fresh: bool,
    /// `listings.files_variant`: the row of `torrent_files` with this list. None: it has no files.
    pub files_variant: Option<i16>,
    /// The torrent was known, and this listing names a tracker that a seed check can ask: work for
    /// [`trackers_listed`](super::liveness::trackers_listed).
    pub tracker: bool,
    /// The torrent was known, and this batch gave it an older date: work for
    /// [`trackers_listed`](super::liveness::trackers_listed) too.
    pub older: bool,
}

/// Statement `hub` of the schema's hot paths, for a batch, without its second half. The torrents are
/// locked in order of infohash, also those of which nothing changes: only the ids of the others come
/// back. For those a second statement looks ([`put_claims`]). This one cannot: it may have waited for
/// a transaction that deleted the torrent, or listed it again under another id, and would still read
/// the row from before.
const HUB: &str = r#"
WITH c AS MATERIALIZED (
    SELECT * FROM unnest($1, $2, $3) AS c(infohash, created_unix, attrs)
), up AS (
    INSERT INTO torrents AS t (infohash, first_seen_at, first_source, attrs)
    SELECT infohash, to_timestamp(least(created_unix, extract(epoch FROM now()))), 1, attrs
    FROM c ORDER BY infohash
    ON CONFLICT (infohash) DO UPDATE SET first_seen_at = EXCLUDED.first_seen_at
        WHERE EXCLUDED.first_seen_at < t.first_seen_at
    RETURNING t.id, t.infohash, t.first_seen_at, old.id IS NULL AS fresh
), sched AS (
    INSERT INTO liveness (torrent_id, lane, due_at) SELECT id, 1, first_seen_at FROM up WHERE fresh
)
SELECT infohash, id, fresh FROM up
"#;

/// A listing being added names a torrent that Nostr had first and that has no other listing left
/// (its dict kept it). A statement of its own, after `HUB` locked the torrents: `HUB` may have waited
/// for a lock, and does not see a listing added or deleted meanwhile. It writes even equal
/// attributes, so that a walk that read the torrent without a listing sees that it changed.
const NAME_AGAIN: &str = r#"
UPDATE torrents t SET attrs = c.attrs FROM unnest($1, $2) AS c(id, attrs)
WHERE t.id = c.id AND t.first_source = 1
  AND NOT EXISTS (SELECT 1 FROM listings l WHERE l.torrent_id = t.id)
"#;

/// For each list the row with the same names and sizes (the dict's included), or a new one. No list
/// may come twice. The rows of `torrents` are locked, so two transactions cannot take the same number.
const VARIANTS: &str = r#"
WITH c AS MATERIALIZED (
    SELECT ord, torrent_id, paths, sizes::bigint[] AS sizes
    FROM unnest($1, $2, $3) WITH ORDINALITY AS u(torrent_id, paths, sizes, ord)
), same AS MATERIALIZED (
    SELECT c.ord, min(f.variant) AS variant FROM c JOIN torrent_files f
        ON f.torrent_id = c.torrent_id AND f.paths = c.paths AND f.sizes = c.sizes
    GROUP BY c.ord
), added AS MATERIALIZED (
    SELECT c.*, (coalesce((SELECT max(variant) FROM torrent_files f
                           WHERE f.torrent_id = c.torrent_id), 0)
                 + row_number() OVER (PARTITION BY c.torrent_id ORDER BY c.ord))::smallint AS variant
    FROM c WHERE NOT EXISTS (SELECT 1 FROM same WHERE same.ord = c.ord)
), ins AS (
    INSERT INTO torrent_files (torrent_id, variant, paths, sizes)
    SELECT torrent_id, variant, paths, sizes FROM added
)
SELECT ord, variant FROM same UNION ALL SELECT ord, variant FROM added
"#;

/// The torrents of new listings, in the order of `claims`: created with their schedule when they are
/// not known, else kept, with the older of the two dates, and with their attributes unless such a
/// listing names them (module doc); then the file lists. The caller inserts the `listings` rows next,
/// in the **same transaction** and in the **same order**: the first claim of a new torrent names it.
/// Until the commit the torrents are locked, so nobody can delete one for having no listing.
///
/// Torrents that were known already go back to both matchers here ([`requeue`]): new ids or a new
/// category may change the match. The caller has checked before that the events are new and that the
/// infohashes are not blocked. Once per transaction, or the locks are not taken in order; and then,
/// after the listings, [`trackers_listed`](super::liveness::trackers_listed) with what this returned.
pub async fn put_claims(conn: &mut PgConnection, claims: &[&Claim]) -> sqlx::Result<Vec<Claimed>> {
    // The first claim of each torrent, with the oldest date of all.
    let mut firsts: Vec<(&Claim, i64)> = Vec::with_capacity(claims.len());
    let mut at: HashMap<InfoHash, usize> = HashMap::with_capacity(claims.len());
    for &c in claims {
        let i = *at.entry(c.infohash).or_insert(firsts.len());
        match firsts.get_mut(i) {
            Some((_, created)) => *created = c.created_unix.min(*created),
            None => firsts.push((c, c.created_unix)),
        }
    }
    let rows: Vec<(InfoHash, i64, bool)> = sqlx::query_as(HUB)
        .bind(firsts.iter().map(|(c, _)| c.infohash).collect::<Vec<_>>())
        .bind(firsts.iter().map(|(_, t)| *t).collect::<Vec<_>>())
        .bind(
            firsts
                .iter()
                .map(|(c, _)| Json(&c.attrs))
                .collect::<Vec<_>>(),
        )
        .fetch_all(&mut *conn)
        .await?;
    // `HUB` returns a known torrent only when its date moved back.
    let older: HashSet<i64> = (rows.iter().filter(|r| !r.2)).map(|r| r.1).collect();
    let mut hub: HashMap<InfoHash, (i64, bool)> = (rows.into_iter())
        .map(|(h, id, fresh)| (h, (id, fresh)))
        .collect();
    let left: Vec<InfoHash> = (firsts.iter().map(|(c, _)| c.infohash))
        .filter(|h| !hub.contains_key(h))
        .collect();
    if !left.is_empty() {
        // Locked by the statement before, so they are there and stay.
        let rows: Vec<(InfoHash, i64)> =
            sqlx::query_as("SELECT infohash, id FROM torrents WHERE infohash = ANY($1)")
                .bind(left)
                .fetch_all(&mut *conn)
                .await?;
        hub.extend(rows.into_iter().map(|(h, id)| (h, (id, false))));
    }
    let torrent = |c: &Claim| {
        hub.get(&c.infohash)
            .copied()
            .ok_or(sqlx::Error::RowNotFound)
    };

    // Each different list once.
    let mut lists: Vec<(i64, &Claim)> = Vec::new();
    let mut list_of: HashMap<(i64, &str, &[Option<i64>]), usize> = HashMap::new();
    let mut claimed: Vec<(Claimed, Option<usize>)> = Vec::with_capacity(claims.len());
    for &c in claims {
        let (id, fresh) = torrent(c)?;
        let list = (!c.sizes.is_empty()).then(|| {
            *list_of.entry((id, &c.paths, &c.sizes)).or_insert_with(|| {
                lists.push((id, c));
                lists.len() - 1
            })
        });
        let files_variant = None;
        claimed.push((
            Claimed {
                id,
                fresh,
                files_variant,
                tracker: c.tracker && !fresh,
                older: older.contains(&id),
            },
            list,
        ));
    }
    if !lists.is_empty() {
        let paths: Vec<&str> = lists.iter().map(|(_, c)| c.paths.as_str()).collect();
        let sizes: Vec<String> = (lists.iter())
            .map(|(_, c)| files::sizes_literal(&c.sizes))
            .collect();
        let rows: Vec<(i64, i16)> = sqlx::query_as(VARIANTS)
            .bind(lists.iter().map(|(id, _)| *id).collect::<Vec<_>>())
            .bind(paths)
            .bind(sizes)
            .fetch_all(&mut *conn)
            .await?;
        let variants: HashMap<i64, i16> = rows.into_iter().collect();
        for (c, list) in &mut claimed {
            // `ord` counts from 1.
            c.files_variant = list.and_then(|i| variants.get(&(i as i64 + 1)).copied());
        }
    }

    let mut known: Vec<(i64, &Claim)> = Vec::new();
    for (c, _) in &firsts {
        let (id, fresh) = torrent(c)?;
        if !fresh {
            known.push((id, c));
        }
    }
    if !known.is_empty() {
        let ids: Vec<i64> = known.iter().map(|(id, _)| *id).collect();
        sqlx::query(NAME_AGAIN)
            .bind(&ids)
            .bind(
                known
                    .iter()
                    .map(|(_, c)| Json(&c.attrs))
                    .collect::<Vec<_>>(),
            )
            .execute(&mut *conn)
            .await?;
        requeue(conn, &ids).await?;
    }
    Ok(claimed.into_iter().map(|(c, _)| c).collect())
}

/// Have both matchers look at these torrents again, from the first attempt (rule 20: a follower
/// passes an id once). For whoever changes a name, an id or a category of a torrent that exists;
/// [`insert_dicts`], [`put_claims`], [`forget_dicts`] and the walk `reclassify` do it themselves.
/// Statement `requeue` of the schema's hot paths. Every torrent must exist (foreign key).
pub async fn requeue(conn: &mut PgConnection, ids: &[i64]) -> sqlx::Result<()> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO enrich_retry AS e (torrent_id, matcher)
         SELECT id, m FROM unnest($1) AS id CROSS JOIN (VALUES (1::int2), (2::int2)) AS v (m)
         ORDER BY id, m
         ON CONFLICT (torrent_id, matcher) DO UPDATE SET due_at = now(), attempts = 0",
    )
    .bind(ids)
    .execute(conn)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Removing dicts
// ---------------------------------------------------------------------------------------------

/// Remove what came from the info dicts of these torrents, probes included: a block, a sweep, a
/// leaked worker token. A torrent that is also listed stays: its attributes are parsed again from
/// the listing, a listing with the same files keeps its list, and both matchers look at it again,
/// because the old match may come from the removed name. The others are deleted. Returns the
/// torrents that lost a dict and stay.
pub async fn forget_dicts(conn: &mut PgConnection, ids: &[i64]) -> sqlx::Result<Vec<i64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut kept: Vec<i64> = sqlx::query_scalar("SELECT forget_dicts($1)")
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?;
    kept.sort_unstable();
    refresh_attrs(conn, &kept).await?;
    requeue(conn, &kept).await?;
    Ok(kept)
}

/// Held to the commit by whoever stores dicts (shared) or blocks hashes (alone). Without it, a dict and
/// a block of the same infohash that commit together do not see each other, and the dict stays (D53).
/// Taken after the rows of `dht_seen` and before those of `torrents`. `worker_blocked` does without: it
/// forgets no dict, and the row of `dht_seen` keeps it apart from a dict of the same hash.
const BLOCKS_LOCK: i32 = 0x626c_6b73; // "blks"

/// Put infohashes on the block list (D53: the hash only, never a name) and forget their dicts.
/// `origin`: `dht`, `nostr` or `sweep`, the server's own verdicts, which replace a worker's word
/// (`worker`, D113) but not each other. The commit of this transaction waits for the disk
/// (rule 28). Rows of `dht_seen` and `blocked_events` are the caller's.
///
/// Returns how many stored dicts it forgot. Searches show those names until the index is told: when
/// there are any, the caller has it woken once this transaction is committed.
pub async fn block(
    conn: &mut PgConnection,
    hashes: &[InfoHash],
    rule_version: i16,
    origin: &str,
) -> sqlx::Result<u64> {
    if hashes.is_empty() {
        return Ok(0);
    }
    commit_durably(conn).await?;
    // Waits for the dicts being stored; `ids_of` below then sees them.
    sqlx::query("SELECT pg_advisory_xact_lock($1, 'blocked_infohashes'::regclass::oid::int4)")
        .bind(BLOCKS_LOCK)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO blocked_infohashes AS b (infohash, rule_version, origin)
         SELECT DISTINCT h, $2, $3 FROM unnest($1) AS u(h) ORDER BY h
         ON CONFLICT (infohash) DO UPDATE SET origin = EXCLUDED.origin,
             blocked_at = EXCLUDED.blocked_at, rule_version = EXCLUDED.rule_version
           WHERE b.origin = 'worker'",
    )
    .bind(hashes)
    .bind(rule_version)
    .bind(origin)
    .execute(&mut *conn)
    .await?;
    let ids: Vec<i64> = ids_of(&mut *conn, hashes).await?.into_values().collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let dicts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM torrents WHERE id = ANY($1) AND fetched_at IS NOT NULL",
    )
    .bind(&ids)
    .fetch_one(&mut *conn)
    .await?;
    forget_dicts(conn, &ids).await?;
    Ok(dicts.unsigned_abs())
}

/// What [`forget_worker`] removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct ForgetReport {
    /// Dicts the worker supplied, all removed.
    pub dicts: u64,
    /// Of these, torrents that stay because a publisher lists them.
    pub kept: u64,
    /// Its header probes of dicts supplied by others.
    pub probes: u64,
}

/// `magnetar-server forget-worker <name>`, after a leaked token: remove every dict and header probe
/// this worker supplied. Remove its token, restart the server, then run it: until then the worker
/// goes on storing. Batches of 500; stopped half way, run it again.
pub async fn forget_worker(pool: &PgPool, worker: &str) -> sqlx::Result<ForgetReport> {
    let top: i64 = sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM torrents")
        .fetch_one(pool)
        .await?;
    let mut report = ForgetReport::default();
    let mut after = 0;
    while after < top {
        let (upto, done) = repeat_on_deadlock(|| async {
            let mut tx = pool.begin().await?;
            let end = after + FORGET_WINDOW;
            let ids: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM torrents WHERE id > $1 AND id <= $2 AND supplied_by = $3
                 ORDER BY id LIMIT $4 FOR UPDATE",
            )
            .bind(after)
            .bind(end)
            .bind(worker)
            .bind(FORGET_BATCH)
            .fetch_all(&mut *tx)
            .await?;
            let full = i64::try_from(ids.len()).is_ok_and(|n| n == FORGET_BATCH);
            let upto = ids.last().copied().filter(|_| full).unwrap_or(end);
            let kept = forget_dicts(&mut tx, &ids).await?;
            let probes = sqlx::query(
                "WITH k AS MATERIALIZED (
                     SELECT torrent_id FROM probes
                     WHERE torrent_id > $1 AND torrent_id <= $2 AND supplied_by = $3
                     ORDER BY torrent_id FOR UPDATE
                 )
                 DELETE FROM probes p USING k WHERE p.torrent_id = k.torrent_id",
            )
            .bind(after)
            .bind(upto)
            .bind(worker)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            tx.commit().await?;
            let done = ForgetReport {
                dicts: ids.len() as u64,
                kept: kept.len() as u64,
                probes,
            };
            Ok((upto, done))
        })
        .await?;
        report.dicts += done.dicts;
        report.kept += done.kept;
        report.probes += done.probes;
        after = upto;
    }
    Ok(report)
}

// ---------------------------------------------------------------------------------------------
// Attributes and categories of torrents that exist
// ---------------------------------------------------------------------------------------------

/// The name a torrent's attributes come from, and what is stored now.
#[derive(FromRow)]
struct Named {
    id: i64,
    stamp: String,
    attrs: Option<Json<Value>>,
    listing_id: Option<i64>,
    title: Option<String>,
    category: Option<String>,
    paths: Option<String>,
    sizes: Option<Vec<Option<i64>>>,
}

/// Listing ids grow in the order the listings of one torrent were stored: each writer holds the
/// lock of the torrent.
const NAMED: &str = r#"
SELECT t.id, t.xmin::text AS stamp, t.attrs, n.listing_id, n.title, n.category, n.paths, n.sizes
FROM torrents t
LEFT JOIN LATERAL (
    SELECT r.listing_id, r.title, r.category, r.paths, r.sizes FROM torrent_rows r
    WHERE r.torrent_id = t.id
    ORDER BY (r.listing_id IS NULL) = (t.first_source = 2) DESC, r.listing_id LIMIT 1
) n ON true
WHERE t.id = ANY($1) ORDER BY t.id
"#;

/// New values for a torrent, computed from what was read without a lock.
struct Derived {
    id: i64,
    /// `xmin` of the row that was read: another one means that the row was written since.
    stamp: String,
    /// The listing the values come from.
    listing_id: Option<i64>,
    /// None: leave it.
    category: Option<&'static str>,
    attrs: Option<Json<Value>>,
}

#[derive(FromRow)]
struct Written {
    rows: i64,
    /// Torrents that changed since they were read: nothing was written, compute them again.
    redo: Vec<i64>,
    /// Torrents whose category changed.
    moved: Vec<i64>,
}

fn files_of(paths: &Option<String>, sizes: &Option<Vec<Option<i64>>>) -> Vec<TorrentFile> {
    match (paths, sizes) {
        (Some(p), Some(s)) => files::decode(p, s),
        _ => Vec::new(),
    }
}

/// The attributes, if they are not the stored ones.
fn new_attrs(
    stored: &Option<Json<Value>>,
    title: &str,
    files: &[TorrentFile],
    category: Category,
) -> sqlx::Result<Option<Json<Value>>> {
    let parsed = serde_json::to_value(parse_release(title, files, category))
        .map_err(|e| sqlx::Error::Encode(e.into()))?;
    Ok((stored.as_ref().map(|s| &s.0) != Some(&parsed)).then_some(Json(parsed)))
}

/// Read the names of these torrents and parse them. Only the torrents whose stored attributes
/// differ come back. A torrent without any name is left alone.
async fn parse_names(conn: &mut PgConnection, ids: &[i64]) -> sqlx::Result<Vec<Derived>> {
    let rows: Vec<Named> = sqlx::query_as(NAMED).bind(ids).fetch_all(conn).await?;
    cpu(|| {
        let mut out = Vec::new();
        for r in rows {
            let (Some(title), Some(category)) = (&r.title, &r.category) else {
                continue;
            };
            let category = category.parse().unwrap_or(Category::Other);
            let files = files_of(&r.paths, &r.sizes);
            if let Some(attrs) = new_attrs(&r.attrs, title, &files, category)? {
                out.push(Derived {
                    id: r.id,
                    stamp: r.stamp,
                    listing_id: r.listing_id,
                    category: None,
                    attrs: Some(attrs),
                });
            }
        }
        Ok(out)
    })
}

/// Write computed values where they differ. Lock, then look (rule 21b): the values of a torrent
/// written since it was read, or whose listing is gone, are thrown away and reported in `redo`.
async fn write_derived(conn: &mut PgConnection, rows: &[Derived]) -> sqlx::Result<Written> {
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    sqlx::query("SELECT 1 FROM torrents WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE")
        .bind(&ids)
        .execute(&mut *conn)
        .await?;
    let w: Written = sqlx::query_as(
        r#"
        WITH cur AS MATERIALIZED (
            SELECT u.*, t.xmin::text = u.stamp
                   AND (u.listing_id IS NULL
                        OR EXISTS (SELECT 1 FROM listings l WHERE l.id = u.listing_id)) AS same
            FROM unnest($1, $2, $3, $4, $5) AS u(id, stamp, listing_id, category, attrs)
            JOIN torrents t ON t.id = u.id
        ), up AS (
            UPDATE torrents t SET category = coalesce(c.category, t.category),
                attrs = coalesce(c.attrs, t.attrs)
            FROM cur c
            WHERE t.id = c.id AND c.same
              AND (t.category IS DISTINCT FROM coalesce(c.category, t.category)
                   OR t.attrs IS DISTINCT FROM coalesce(c.attrs, t.attrs))
            RETURNING t.id, old.category IS DISTINCT FROM new.category AS moved
        )
        SELECT (SELECT count(*) FROM up) AS rows,
               ARRAY(SELECT id FROM cur WHERE NOT same ORDER BY id) AS redo,
               ARRAY(SELECT id FROM up WHERE moved ORDER BY id) AS moved
        "#,
    )
    .bind(&ids)
    .bind(rows.iter().map(|r| r.stamp.as_str()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.listing_id).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.category).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.attrs.as_ref()).collect::<Vec<_>>())
    .fetch_one(&mut *conn)
    .await?;
    requeue(conn, &w.moved).await?;
    Ok(w)
}

/// Parse the attributes of these torrents again, inside a transaction that removed a name: after
/// [`forget_dicts`] (which calls it), and after listings of torrents that stay were deleted.
/// Returns the number of torrents that changed.
pub async fn refresh_attrs(conn: &mut PgConnection, ids: &[i64]) -> sqlx::Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    // First the lock: whoever deletes the last listing or adds a dict waits for it, so the name
    // read next is still there when the attributes are written.
    sqlx::query("SELECT 1 FROM torrents WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE")
        .bind(ids)
        .execute(&mut *conn)
        .await?;
    let rows = parse_names(conn, ids).await?;
    if rows.is_empty() {
        return Ok(0);
    }
    Ok(write_derived(conn, &rows).await?.rows.unsigned_abs())
}

/// One chunk of the walk `attrs`: [`refresh_attrs`] for many torrents, without holding a lock while
/// it parses, and without touching a row that has nothing to change.
pub(super) async fn reparse(pool: &PgPool, ids: &[i64]) -> sqlx::Result<u64> {
    let mut todo = ids.to_vec();
    let mut written = 0;
    while !todo.is_empty() {
        let rows = parse_names(&mut *pool.acquire().await?, &todo).await?;
        if rows.is_empty() {
            break;
        }
        let w = repeat_on_deadlock(|| async {
            let mut tx = pool.begin().await?;
            let w = write_derived(&mut tx, &rows).await?;
            tx.commit().await?;
            Ok(w)
        })
        .await?;
        written += w.rows.unsigned_abs();
        todo = w.redo;
    }
    Ok(written)
}

#[derive(FromRow)]
struct DictRow {
    id: i64,
    stamp: String,
    infohash: InfoHash,
    title: String,
    category: String,
    attrs: Option<Json<Value>>,
    paths: Option<String>,
    sizes: Option<Vec<Option<i64>>>,
    /// The attributes come from the dict (see [`NAMED`]).
    names_it: bool,
}

/// What [`reclassify`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Reclassified {
    /// Dicts looked at.
    pub rows: u64,
    /// Torrents whose category or attributes changed.
    pub changed: u64,
    /// Dicts removed because the content screen refuses them now.
    pub blocked: u64,
}

/// One chunk of the walk `reclassify`: classify the dicts of these torrents again and screen them
/// with the new adult result (the context tier depends on it, D69). A refused dict is forgotten and
/// its hash blocked (origin `sweep`). A new category also changes the attributes, when the dict is
/// where they come from, and sends the torrent back to both matchers. Rows that do not change are
/// neither written nor locked (SI-7). Never logs a name.
///
/// It sees the first [`FILES_MAX`] files, ingest saw them all. `forgotten` is called after the commit
/// of a block that took a stored dict away.
pub(super) async fn reclassify(
    pool: &PgPool,
    screen: &dyn Screen,
    ids: &[i64],
    forgotten: &(dyn Fn() + Sync),
) -> sqlx::Result<Reclassified> {
    let mut out = Reclassified::default();
    let mut todo = ids.to_vec();
    let mut first = true;
    while !todo.is_empty() {
        let rows: Vec<DictRow> = sqlx::query_as(
            "SELECT t.id, t.xmin::text AS stamp, t.infohash, t.title, t.category, t.attrs,
                    f.paths, f.sizes, t.first_source = 2 OR NOT EXISTS (
                        SELECT 1 FROM listings l WHERE l.torrent_id = t.id) AS names_it
             FROM torrents t LEFT JOIN torrent_files f ON f.torrent_id = t.id AND f.variant = 0
             WHERE t.id = ANY($1) AND t.fetched_at IS NOT NULL ORDER BY t.id",
        )
        .bind(&todo)
        .fetch_all(pool)
        .await?;
        if std::mem::take(&mut first) {
            out.rows = rows.len() as u64;
        }
        let mut refused = Vec::new();
        let mut derived = Vec::new();
        cpu(|| -> sqlx::Result<()> {
            for r in rows {
                let files = files_of(&r.paths, &r.sizes);
                let class = classify(&r.title, &files);
                let mut names = Vec::with_capacity(files.len() + 1);
                names.push(r.title.clone());
                names.extend(files.iter().map(|f| f.path.clone()));
                if let Verdict::Block(_) = screen.verdict(&names, class.screen_adult()) {
                    refused.push(r.infohash);
                    continue;
                }
                let category = class.category.as_str();
                let attrs = if r.names_it {
                    new_attrs(&r.attrs, &r.title, &files, class.category)?
                } else {
                    None
                };
                if category != r.category || attrs.is_some() {
                    derived.push(Derived {
                        id: r.id,
                        stamp: r.stamp,
                        listing_id: None,
                        category: Some(category),
                        attrs,
                    });
                }
            }
            Ok(())
        })?;
        // Two transactions: only the block list has to wait for the disk.
        if !refused.is_empty() {
            let dicts = repeat_on_deadlock(|| async {
                let mut tx = pool.begin().await?;
                let dicts = block(&mut tx, &refused, screen.rule_version(), "sweep").await?;
                tx.commit().await?;
                Ok(dicts)
            })
            .await?;
            if dicts > 0 {
                forgotten();
            }
            out.blocked += refused.len() as u64;
        }
        if derived.is_empty() {
            break;
        }
        let w = repeat_on_deadlock(|| async {
            let mut tx = pool.begin().await?;
            let w = write_derived(&mut tx, &derived).await?;
            tx.commit().await?;
            Ok(w)
        })
        .await?;
        out.changed += w.rows.unsigned_abs();
        todo = w.redo;
    }
    Ok(out)
}
