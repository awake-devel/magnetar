//! Nostr: events and what is read out of them.
//!
//! [`ingest`] stores a page of events in one transaction, [`trust`] keeps the scores of the
//! publishers, [`relays`] the relays and how far each was read, [`detail`] reads one torrent for the
//! API. Here: stored events for the relay endpoint and NIP-77, their removal, and the follow graph.

pub mod detail;
pub mod ingest;
pub mod relays;
pub mod trust;

use std::fmt::Write as _;

use magnetar_core::hash::Key32;
use magnetar_core::model::RawEvent;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres, QueryBuilder};

use super::torrents::{refresh_attrs, requeue};
use crate::filter::{Filter, indexed_tags};

/// Longest tag value kept as it is; a longer one is stored as its sha256 (a GIN key is limited).
const TAG_VALUE_MAX: usize = 128;

/// One element of `events.tags`: the only way to write one or to look for one.
pub fn tag_key(letter: &str, value: &str) -> String {
    if value.len() <= TAG_VALUE_MAX {
        return format!("{letter}:{value}");
    }
    let mut out = format!("{letter}#");
    for b in Sha256::digest(value) {
        write!(out, "{b:02x}").expect("write to a String");
    }
    out
}

/// `events.tags` of an event.
fn tags_of(raw: &RawEvent) -> Vec<String> {
    (indexed_tags(raw).iter())
        .map(|(letter, value)| tag_key(letter, value))
        .collect()
}

/// Text without NUL, which Postgres cannot hold.
fn clean(s: &str) -> String {
    crate::db::types::clean(s).into_owned()
}

/// Hex of the API as keys; what is not hex is left out, because nothing has that id.
pub(crate) fn keys_of(hex: &[String]) -> Vec<Key32> {
    hex.iter().filter_map(|h| h.parse().ok()).collect()
}

fn events_of(raw: &[String]) -> sqlx::Result<Vec<RawEvent>> {
    raw.iter()
        .map(|r| RawEvent::from_json(r).map_err(|e| sqlx::Error::Decode(e.into())))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Stored events
// ---------------------------------------------------------------------------------------------

/// Most events looked up by their tags. A tag list with more is common, and then a walk along the time
/// index soon meets enough of them.
const TAG_HITS_MAX: usize = 10_000;

/// Events with one of these tags ($1), at most $2, one index lookup per tag.
///
/// Not `tags && $1`: Postgres knows nothing about rare array elements and guesses that each is in up
/// to 0.5 % of the events. With a `LIMIT` it then hopes to meet them soon on the time index, and reads
/// the whole table: for 1,000 rare tags, but also for one with `limit: 1`. `OFFSET 0` keeps the lookup
/// apart from the rest of the query, so that this guess decides nothing.
pub const TAG_HITS: &str = "SELECT t.id FROM unnest($1) AS k(tag)
     CROSS JOIN LATERAL (SELECT id FROM events WHERE tags @> ARRAY[k.tag] OFFSET 0) t LIMIT $2";

/// A filter in the terms of the table.
struct Lookup<'a> {
    filter: &'a Filter,
    /// The `events.tags` elements of each tag list; an event has one of each list.
    tags: Vec<Vec<String>>,
    /// The events of the first tag list that is not common.
    hits: Option<Vec<Key32>>,
}

impl<'a> Lookup<'a> {
    async fn new(pool: &PgPool, filter: &'a Filter) -> sqlx::Result<Self> {
        let mut tags: Vec<Vec<String>> = Vec::with_capacity(filter.tags.len());
        for (letter, values) in &filter.tags {
            let letter = letter.to_string();
            // The writer leaves out a value with NUL too.
            let keys = values.iter().filter(|v| !v.contains('\0'));
            tags.push(keys.map(|v| tag_key(&letter, v)).collect());
        }
        let mut hits = None;
        for (at, keys) in tags.iter().enumerate() {
            let ids: Vec<Key32> = sqlx::query_scalar(TAG_HITS)
                .bind(keys)
                .bind(TAG_HITS_MAX as i64 + 1)
                .fetch_all(pool)
                .await?;
            if ids.len() <= TAG_HITS_MAX {
                hits = Some(ids);
                tags.remove(at);
                break;
            }
        }
        Ok(Self { filter, tags, hits })
    }

    /// `SELECT columns` of the first `limit` events in this order, two lists over `e`.
    ///
    /// The newest events of one kind are together in `events_kind_created_id_idx`, but only for
    /// `kind = `: with a list Postgres walks the time index and reads the events of all other kinds
    /// on its way. So several kinds are read one by one, `limit` of each at most. Not with a tag that
    /// is common: a kind that never has it would be read to its end.
    fn select(self, columns: &str, order: &str, limit: i64) -> QueryBuilder<Postgres> {
        let f = self.filter;
        let mut qb = QueryBuilder::new("SELECT ");
        qb.push(columns);
        let mut kinds: Option<Vec<i32>> =
            (f.kinds.as_ref()).map(|k| k.iter().map(|&k| i32::from(k)).collect());
        if let Some(k) = &mut kinds {
            k.sort_unstable();
            k.dedup();
        }
        let by_kind =
            f.ids.is_none() && f.authors.is_none() && self.hits.is_none() && self.tags.is_empty();
        match kinds {
            Some(k) if k.len() > 1 && by_kind => {
                qb.push(" FROM unnest(")
                    .push_bind(k)
                    .push(") AS k(kind) CROSS JOIN LATERAL (SELECT *");
                self.push(&mut qb);
                qb.push(" AND e.kind = k.kind ORDER BY ")
                    .push(order)
                    .push(" LIMIT ")
                    .push_bind(limit)
                    .push(") e");
            }
            kinds => {
                self.push(&mut qb);
                match kinds.as_deref() {
                    None => {}
                    Some(&[k]) => {
                        qb.push(" AND e.kind = ").push_bind(k);
                    }
                    Some(k) => {
                        qb.push(" AND e.kind = ANY(")
                            .push_bind(k.to_vec())
                            .push(")");
                    }
                }
            }
        }
        qb.push(" ORDER BY ")
            .push(order)
            .push(" LIMIT ")
            .push_bind(limit);
        qb
    }

    /// `FROM events e WHERE ...`, without the kinds. A list that matches nothing stays a clause.
    fn push(self, qb: &mut QueryBuilder<Postgres>) {
        let f = self.filter;
        match self.hits {
            Some(ids) => qb
                .push(" FROM (SELECT * FROM events WHERE id = ANY(")
                .push_bind(ids)
                .push(") OFFSET 0) e WHERE TRUE"),
            None => qb.push(" FROM events e WHERE TRUE"),
        };
        if let Some(ids) = &f.ids {
            qb.push(" AND e.id = ANY(")
                .push_bind(keys_of(ids))
                .push(")");
        }
        if let Some(authors) = &f.authors {
            qb.push(" AND e.pubkey = ANY(")
                .push_bind(keys_of(authors))
                .push(")");
        }
        if let Some(s) = f.since {
            qb.push(" AND e.created_unix >= ").push_bind(s);
        }
        if let Some(u) = f.until {
            qb.push(" AND e.created_unix <= ").push_bind(u);
        }
        for keys in self.tags {
            // Unlike `&&`, this looks a tag up in a hash table instead of comparing it with each key.
            qb.push(" AND EXISTS (SELECT 1 FROM unnest(e.tags) AS t(tag) WHERE t.tag = ANY(")
                .push_bind(keys)
                .push("))");
        }
    }
}

/// Stored events for one NIP-01 filter, newest first (ties: lowest id), at most 500.
pub async fn query_events(pool: &PgPool, f: &Filter) -> sqlx::Result<Vec<RawEvent>> {
    let limit = f.effective_limit();
    if limit == 0 {
        return Ok(Vec::new());
    }
    let lookup = Lookup::new(pool, f).await?;
    let mut qb = lookup.select("e.raw", "e.created_unix DESC, e.id", limit as i64);
    // Not kept as a prepared statement: a plan for any values would not use a hash table.
    let rows: Vec<String> = (qb.build_query_scalar().persistent(false))
        .fetch_all(pool)
        .await?;
    events_of(&rows)
}

/// Negentropy items (created, id) for a NEG-OPEN filter, ascending; at most `max` + 1, so that the
/// caller can tell a query that is too large.
pub async fn neg_items(
    pool: &PgPool,
    f: &Filter,
    max: usize,
) -> sqlx::Result<Vec<(u64, [u8; 32])>> {
    let lookup = Lookup::new(pool, f).await?;
    let order = "e.created_unix, e.id";
    let mut qb = lookup.select(order, order, max as i64 + 1);
    let rows: Vec<(i64, Key32)> = (qb.build_query_as().persistent(false))
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(at, id)| (at.unsigned_abs(), id.0))
        .collect())
}

/// Those of these events that are stored, newest first.
pub async fn raw_events(pool: &PgPool, ids: &[Key32]) -> sqlx::Result<Vec<RawEvent>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT raw FROM events WHERE id = ANY($1) ORDER BY created_unix DESC, id",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    events_of(&rows)
}

pub async fn has_event(ex: impl PgExecutor<'_>, id: &Key32) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM events WHERE id = $1)")
        .bind(id)
        .fetch_one(ex)
        .await
}

/// Remove events with all that was read from them, listings and comments included, in a transaction
/// of the caller. A torrent without a dict and without another listing goes too (trigger); one that
/// stays gets the attributes of the names that are left, and goes back to both matchers. Returns the
/// number of events removed.
pub async fn delete_events(conn: &mut PgConnection, ids: &[Key32]) -> sqlx::Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let torrents: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT torrent_id FROM listings WHERE event_id = ANY($1) ORDER BY 1",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    let gone = sqlx::query(
        "WITH k AS MATERIALIZED (SELECT id FROM events WHERE id = ANY($1) ORDER BY id FOR UPDATE)
         DELETE FROM events e USING k WHERE e.id = k.id",
    )
    .bind(ids)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if !torrents.is_empty() {
        // The trigger has locked them, so those that are here stay until the commit.
        let left: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM torrents WHERE id = ANY($1) ORDER BY id")
                .bind(torrents)
                .fetch_all(&mut *conn)
                .await?;
        refresh_attrs(conn, &left).await?;
        requeue(conn, &left).await?;
    }
    Ok(gone)
}

// ---------------------------------------------------------------------------------------------
// The follow graph
// ---------------------------------------------------------------------------------------------

pub async fn follows_of(pool: &PgPool, pubkey: &Key32) -> sqlx::Result<Vec<Key32>> {
    sqlx::query_scalar("SELECT followee FROM follows WHERE follower = $1 ORDER BY followee")
        .bind(pubkey)
        .fetch_all(pool)
        .await
}

/// For each target, which of `among` follow it; a target without any is left out.
pub async fn followers_among(
    pool: &PgPool,
    targets: &[Key32],
    among: &[Key32],
) -> sqlx::Result<Vec<(Key32, Vec<Key32>)>> {
    sqlx::query_as(
        "SELECT followee, array_agg(follower ORDER BY follower) FROM follows
         WHERE followee = ANY($1) AND follower = ANY($2) GROUP BY followee ORDER BY followee",
    )
    .bind(targets)
    .bind(among)
    .fetch_all(pool)
    .await
}

/// (muter, target) of the public mute lists of these accounts.
pub async fn mutes_by(pool: &PgPool, muters: &[Key32]) -> sqlx::Result<Vec<(Key32, Key32)>> {
    sqlx::query_as(
        "SELECT DISTINCT muter, target FROM mutes WHERE muter = ANY($1) ORDER BY muter, target",
    )
    .bind(muters)
    .fetch_all(pool)
    .await
}

/// (reporter, target, type) of the reports of these accounts, oldest first.
pub async fn reports_by(
    pool: &PgPool,
    reporters: &[Key32],
) -> sqlx::Result<Vec<(Key32, Key32, String)>> {
    sqlx::query_as(
        "SELECT reporter, target, report_type FROM reports WHERE reporter = ANY($1)
         ORDER BY created_unix, event_id",
    )
    .bind(reporters)
    .fetch_all(pool)
    .await
}

/// Those of `authors` who commented on a torrent of this publisher.
pub async fn comment_authors_on(
    pool: &PgPool,
    publisher: &Key32,
    authors: &[Key32],
) -> sqlx::Result<Vec<Key32>> {
    sqlx::query_scalar(
        "SELECT DISTINCT c.pubkey FROM comments c
         JOIN listings l ON l.event_id = c.torrent_event_id
         WHERE l.publisher = $1 AND c.pubkey = ANY($2) ORDER BY c.pubkey",
    )
    .bind(publisher)
    .bind(authors)
    .fetch_all(pool)
    .await
}

/// (account, relay, read, write) of the stored relay lists that are not oversized.
pub async fn relay_lists_for(
    pool: &PgPool,
    pubkeys: &[Key32],
) -> sqlx::Result<Vec<(Key32, String, bool, bool)>> {
    sqlx::query_as(
        "SELECT r.pubkey, r.url, r.read, r.write FROM relay_lists r
         JOIN relay_list_meta m ON m.pubkey = r.pubkey
         WHERE r.pubkey = ANY($1) AND NOT m.oversized ORDER BY r.pubkey, r.url",
    )
    .bind(pubkeys)
    .fetch_all(pool)
    .await
}

pub async fn relay_list_oversized(pool: &PgPool, pubkey: &Key32) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT coalesce((SELECT oversized FROM relay_list_meta WHERE pubkey = $1), false)",
    )
    .bind(pubkey)
    .fetch_one(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_keys() {
        assert_eq!(tag_key("x", "abc"), "x:abc");
        let edge = "é".repeat(64);
        assert_eq!(tag_key("t", &edge), format!("t:{edge}"));
        let long = tag_key("t", &format!("{edge}a"));
        assert_eq!((long.len(), &long[..2]), (66, "t#"));
        assert_ne!(long, tag_key("t", &format!("{edge}b")));
        // The text of a hash is not taken for the value that has it.
        assert_ne!(tag_key("t", &long[2..]), long);
    }
}
