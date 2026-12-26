//! Storing a page of events (ING-1): one transaction and one statement per kind of row, whatever the
//! number of events.
//!
//! 1. The ids that are stored already are dropped before any signature is checked: relays send the
//!    same events again and again.
//! 2. The rest is verified, screened (D53) and parsed, off the async workers.
//! 3. A torrent the blocklist refuses is recorded in a transaction of its own, which waits for the
//!    disk (rule 28). From then on no event of the page may bring its infohash back.
//! 4. The page is written. Values that Postgres refuses do not stop the others: the page is written
//!    again in halves, down to the event at fault. Torrents go first: a comment is stored only when its
//!    torrent is, so it must be known by then whether Postgres took it.
//!
//! **Lock order** of a page: scores of the publishers, heads, events by id, torrents by infohash, the
//! rows read from the events, seed state by torrent id, the graph version. Whoever replaces the follows, mutes, relay list or
//! name of an account holds the head it comes from, so those rows need no lock of their own.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use magnetar_core::blocklist;
use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::ingest::{IngestOutcome, PAGE_EVENTS, classify_unscreened, screen_torrent};
use magnetar_core::model::{
    IngestItem, KIND_KIND_MUTE_SET, ParsedTorrent, RawEvent, Rejection, is_hex32,
};
use magnetar_core::store::keys;
use magnetar_core::wot::{self, RelayListEntry};
use sqlx::types::Json;
use sqlx::{Connection, PgConnection, PgPool};

use super::super::liveness::trackers_listed;
use super::super::pools::{commit_durably, plan_for_arrays, repeat_on_deadlock};
use super::super::torrents::{Claim, Claimed, block, put_claims};
use super::super::user::bump_graph_version;
use super::trust::{Scale, share_scores};
use super::{clean, delete_events, keys_of, tags_of};
use crate::db::cpu;
use crate::db::errors::{error_class, row_level};
use crate::db::user::json_string;

/// A verified event that may be stored.
struct Item {
    /// Its place in the page.
    at: usize,
    id: Key32,
    pubkey: Key32,
    created_unix: i64,
    kind: i32,
    raw: String,
    tags: Vec<String>,
    what: What,
}

/// What is read from an event.
enum What {
    Torrent(Box<Listing>),
    Comment { on: Key32, content: String },
    Report(Option<(Key32, String)>),
    Head { d: String, list: List },
}

/// What a replaceable event (NIP-01) says about its author.
enum List {
    Name(Option<String>),
    /// The relays are the old map in a kind 3, which counts only without a NIP-65 list (D10).
    Follows(Vec<Key32>, Relays),
    Mutes(Vec<Key32>),
    Relays(Relays),
}

struct Relays {
    entries: Vec<RelayListEntry>,
    oversized: bool,
}

/// The `listings` row, apart from what [`put_claims`] and the trust score give.
struct Listing {
    claim: Claim,
    infohash_v2: Option<Key32>,
    published_unix: Option<i64>,
    total_size: Option<i64>,
    file_count: i32,
    pow_bits: u8,
    pow_committed: Option<i16>,
    category: &'static str,
    source_url: Option<String>,
    category_path: Vec<String>,
    hashtags: Vec<String>,
    trackers: Vec<String>,
    external_ids: Vec<(String, String)>,
    description: String,
}

impl Listing {
    fn new(t: &ParsedTorrent) -> magnetar_core::Result<Self> {
        let all = |v: &[String]| v.iter().map(|s| clean(s)).collect();
        Ok(Self {
            claim: Claim::new(t)?,
            infohash_v2: t.infohash_v2.as_deref().and_then(|h| h.parse().ok()),
            published_unix: t.published_at,
            total_size: t.total_size.map(|s| i64::try_from(s).unwrap_or(i64::MAX)),
            file_count: i32::try_from(t.files.len()).unwrap_or(i32::MAX),
            pow_bits: t.pow_bits,
            pow_committed: t.pow_committed.map(i16::from),
            category: t.category.as_str(),
            source_url: t.source_url.as_deref().map(clean),
            category_path: all(&t.category_path),
            hashtags: all(&t.hashtags),
            trackers: all(&t.trackers),
            external_ids: (t.external_ids.iter())
                .map(|(k, v)| (clean(k), clean(v)))
                .collect(),
            description: clean(&t.description),
        })
    }
}

impl Item {
    fn new(at: usize, item: &IngestItem) -> magnetar_core::Result<Self> {
        let relays = |raw| {
            let (entries, oversized) = wot::relay_list_of(raw);
            Relays { entries, oversized }
        };
        let head = |list| What::Head {
            d: String::new(),
            list,
        };
        let (raw, what) = match item {
            IngestItem::Torrent(t, raw) => (raw, What::Torrent(Box::new(Listing::new(t)?))),
            IngestItem::Comment(c, raw) => {
                let on = c.torrent_event_id.parse()?;
                let content = clean(&c.content);
                (raw, What::Comment { on, content })
            }
            IngestItem::Report(raw) => {
                let report =
                    wot::report_of(raw).and_then(|(on, why)| Some((on.parse().ok()?, clean(&why))));
                (raw, What::Report(report))
            }
            IngestItem::Profile(raw) => (
                raw,
                head(List::Name(wot::profile_name(raw).as_deref().map(clean))),
            ),
            IngestItem::ContactList(raw) => (
                raw,
                head(List::Follows(keys_of(&wot::follows_of(raw)), relays(raw))),
            ),
            IngestItem::MuteList(raw) => {
                let d = match raw.kind {
                    KIND_KIND_MUTE_SET => raw.tag("d").and_then(|t| t.get(1)),
                    _ => None,
                };
                let what = What::Head {
                    d: d.map(|d| clean(d.trim())).unwrap_or_default(),
                    list: List::Mutes(keys_of(&wot::mutes_of(raw))),
                };
                (raw, what)
            }
            IngestItem::RelayList(raw) => (raw, head(List::Relays(relays(raw)))),
        };
        Ok(Self {
            at,
            id: raw.id.parse()?,
            pubkey: raw.pubkey.parse()?,
            created_unix: raw.created_at,
            kind: i32::from(raw.kind),
            raw: raw.to_json(),
            tags: tags_of(raw),
            what,
        })
    }

    fn listing(&self) -> Option<&Listing> {
        match &self.what {
            What::Torrent(l) => Some(l),
            _ => None,
        }
    }
}

/// Verify, screen and store a page of events; one outcome per event, in order. At most
/// [`PAGE_EVENTS`], cut by [`magnetar_core::ingest::pages`]. On the `crawl` pool.
///
/// The page is stored as a whole or not at all: after an error it has to come again. The caller tells
/// the live subscriptions about the events that are [`IngestOutcome::Inserted`].
///
/// Two differences to one event after the other: a comment counts when its torrent is stored from
/// anywhere in the page, and a torrent is refused when any event of the page gets its infohash blocked.
///
/// `forgotten` is called when a block took a stored dict away. The blocks are committed before the rest
/// of the page, so this may be followed by an error.
pub async fn ingest_page(
    pool: &PgPool,
    events: &[RawEvent],
    now: i64,
    forgotten: &(dyn Fn() + Sync),
) -> sqlx::Result<Vec<IngestOutcome>> {
    debug_assert!(events.len() <= PAGE_EVENTS);
    use IngestOutcome::{Duplicate, Inserted, Rejected};
    // Every event that is not mentioned below lost against one that is stored.
    let mut out = vec![Duplicate; events.len()];

    let seen = seen(pool, events).await?;
    let verified: Vec<(usize, IngestItem)> = cpu(|| {
        let mut verified = Vec::new();
        for (at, ev) in events.iter().enumerate() {
            let known = (is_hex32(&ev.id)
                .then(|| ev.id.parse::<Key32>().ok())
                .flatten())
            .and_then(|id| seen.get(&id));
            let item = match known {
                Some(true) => Err(Rejection::Blocked),
                Some(false) => continue,
                None if ev.created_at < 0 => Err(Rejection::Unstorable),
                None => classify_unscreened(ev.clone(), now),
            };
            match item {
                Ok(item) => verified.push((at, item)),
                Err(r) => out[at] = Rejected(r),
            }
        }
        verified
    });

    let mut hashes: Vec<InfoHash> = Vec::new();
    for (_, item) in &verified {
        if let IngestItem::Torrent(t, _) = item {
            hashes.extend(t.infohash.parse::<InfoHash>());
        }
    }
    let mut blocked = blocked(pool, &hashes).await?;

    let mut refused: Vec<(InfoHash, Key32)> = Vec::new();
    let mut items: Vec<Item> = cpu(|| {
        let mut items = Vec::with_capacity(verified.len());
        // The same event twice in a page: the second has the fate of the first, below.
        let mut ids = HashSet::new();
        for (at, item) in &verified {
            let Ok(i) = Item::new(*at, item) else {
                out[*at] = Rejected(Rejection::BadJson);
                continue;
            };
            if let (IngestItem::Torrent(t, _), Some(l)) = (item, i.listing()) {
                let hash = l.claim.infohash;
                if !blocked.contains(&hash) && screen_torrent(t).is_block() {
                    refused.push((hash, i.id));
                }
            }
            if ids.insert(i.id) {
                items.push(i);
            }
        }
        items
    });
    if !refused.is_empty() {
        if record_blocked(pool, &refused).await? > 0 {
            forgotten();
        }
        blocked.extend(refused.iter().map(|(h, _)| *h));
    }
    items.retain(|i| {
        let ok = i
            .listing()
            .is_none_or(|l| !blocked.contains(&l.claim.infohash));
        if !ok {
            out[i.at] = Rejected(Rejection::Blocked);
        }
        ok
    });
    // Torrents first, each kind still in the order of the page.
    items.sort_by_key(|i| i.listing().is_none());

    if !items.is_empty() {
        let done = write(pool, &items).await?;
        for i in &items {
            if done.stored.contains(&i.id) {
                out[i.at] = Inserted;
            } else if done.refused.contains(&i.id) {
                out[i.at] = Rejected(Rejection::Unstorable);
            } else if done.orphans.contains(&i.id) {
                out[i.at] = Rejected(Rejection::OrphanComment);
            }
        }
    }
    let mut first: HashMap<&str, usize> = HashMap::new();
    for (at, _) in &verified {
        let of = *first.entry(&events[*at].id).or_insert(*at);
        if of != *at && matches!(out[of], Rejected(_)) {
            out[*at] = out[of];
        }
    }
    Ok(out)
}

/// The ids that need no look at the event; true: blocked (D53), false: stored.
pub async fn seen(pool: &PgPool, events: &[RawEvent]) -> sqlx::Result<HashMap<Key32, bool>> {
    let ids: Vec<Key32> = (events.iter())
        .filter(|e| is_hex32(&e.id))
        .filter_map(|e| e.id.parse().ok())
        .collect();
    // Blocked last: it wins.
    let rows: Vec<(Key32, bool)> = sqlx::query_as(
        "SELECT id, false FROM events WHERE id = ANY($1)
         UNION ALL SELECT id, true FROM blocked_events WHERE id = ANY($1) ORDER BY 2",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Those of these infohashes that the server itself refused. The word of a crawl worker (D113) does
/// not count: whoever holds its token could hide any torrent.
pub async fn blocked(pool: &PgPool, hashes: &[InfoHash]) -> sqlx::Result<HashSet<InfoHash>> {
    if hashes.is_empty() {
        return Ok(HashSet::new());
    }
    let rows: Vec<InfoHash> = sqlx::query_scalar(
        "SELECT infohash FROM blocked_infohashes WHERE infohash = ANY($1) AND origin <> 'worker'",
    )
    .bind(hashes)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Remember torrents the blocklist refused: infohash and event id, never a name (D53). A dict we have
/// under such a hash goes too; returns how many did.
pub async fn record_blocked(pool: &PgPool, refused: &[(InfoHash, Key32)]) -> sqlx::Result<u64> {
    let (hashes, ids): (Vec<InfoHash>, Vec<Key32>) = refused.iter().copied().unzip();
    let version = blocklist::global().map_or(0, |b| b.version());
    repeat_on_deadlock(|| async {
        let mut tx = pool.begin().await?;
        commit_durably(&mut tx).await?;
        let dicts = block(&mut tx, &hashes, version, "nostr").await?;
        sqlx::query(
            "INSERT INTO blocked_events (id) SELECT DISTINCT id FROM unnest($1) AS u(id) ORDER BY id
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(dicts)
    })
    .await
}

#[derive(Default)]
struct Done {
    stored: HashSet<Key32>,
    /// Postgres does not take their values.
    refused: HashSet<Key32>,
    /// Comments whose torrent is not stored.
    orphans: HashSet<Key32>,
    /// Accounts whose follows or mutes changed.
    graph: HashSet<Key32>,
    /// The torrents of the listings, for `trackers_listed`.
    claimed: Vec<Claimed>,
}

async fn write(pool: &PgPool, items: &[Item]) -> sqlx::Result<Done> {
    let run = |in_parts: bool| {
        repeat_on_deadlock(move || async move {
            let mut tx = pool.begin().await?;
            let mut done = Done::default();
            if in_parts {
                write_parts(&mut tx, items, &mut done).await?;
            } else {
                write_items(&mut tx, items, &mut done).await?;
            }
            // One call for the page, by id: a batch of seed checks locks these rows in that order.
            trackers_listed(&mut tx, &done.claimed).await?;
            // Last: every page that changes the graph waits for this row.
            if touches_graph(&mut tx, &done.graph).await? {
                bump_graph_version(&mut *tx).await?;
            }
            tx.commit().await?;
            Ok(done)
        })
    };
    match run(false).await {
        Err(e) if row_level(&e) => {
            // The class only: the message could quote a name (D53).
            tracing::warn!("page of events refused, now in parts: {}", error_class(&e));
            run(true).await
        }
        r => r,
    }
}

/// Each part in a savepoint, in order; one that is refused is cut in two, until the event at fault is alone.
async fn write_parts(conn: &mut PgConnection, items: &[Item], done: &mut Done) -> sqlx::Result<()> {
    let mut left = vec![items];
    while let Some(part) = left.pop() {
        let mut savepoint = conn.begin().await?;
        let mut add = Done::default();
        match write_items(&mut savepoint, part, &mut add).await {
            Ok(()) => {
                savepoint.commit().await?;
                done.stored.extend(add.stored);
                done.orphans.extend(add.orphans);
                done.graph.extend(add.graph);
                done.claimed.extend(add.claimed);
            }
            Err(e) if row_level(&e) => {
                savepoint.rollback().await?;
                if let [one] = part {
                    done.refused.insert(one.id);
                    tracing::warn!("event {} refused: {}", one.id, error_class(&e));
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

async fn write_items(conn: &mut PgConnection, items: &[Item], done: &mut Done) -> sqlx::Result<()> {
    let torrents = || items.iter().filter(|i| i.listing().is_some());
    if torrents().next().is_some() {
        share_scores(conn, torrents().map(|i| &i.pubkey)).await?;
    }
    let orphans = orphans(conn, items).await?;
    let (heads, replaced) = move_heads(conn, items).await?;
    let new: Vec<&Item> = (items.iter())
        .filter(|i| match i.what {
            What::Head { .. } => heads.contains(&i.id),
            What::Comment { .. } => !orphans.contains(&i.id),
            _ => true,
        })
        .collect();
    let stored = insert_events(conn, &new).await?;
    let new: Vec<&Item> = (new.into_iter())
        .filter(|i| stored.contains(&i.id))
        .collect();
    done.claimed.extend(insert_listings(conn, &new).await?);
    insert_comments(conn, &new).await?;
    insert_reports(conn, &new).await?;
    done.graph.extend(replace_lists(conn, &new).await?);
    delete_events(conn, &replaced).await?;
    done.stored.extend(stored);
    done.orphans.extend(orphans);
    Ok(())
}

/// Comments on a torrent that is neither stored nor among these events, which are stored together or
/// not at all.
async fn orphans(conn: &mut PgConnection, items: &[Item]) -> sqlx::Result<HashSet<Key32>> {
    let torrents: HashSet<Key32> = (items.iter())
        .filter(|i| i.listing().is_some())
        .map(|i| i.id)
        .collect();
    let (ids, on): (Vec<Key32>, Vec<Key32>) = (items.iter())
        .filter_map(|i| match &i.what {
            What::Comment { on, .. } if !torrents.contains(on) => Some((i.id, *on)),
            _ => None,
        })
        .unzip();
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let rows: Vec<Key32> = sqlx::query_scalar(
        "SELECT c.id FROM unnest($1, $2) AS c(id, torrent)
         WHERE NOT EXISTS (SELECT 1 FROM listings l WHERE l.event_id = c.torrent)",
    )
    .bind(ids)
    .bind(on)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Make the newest event of each (author, kind, d) its head; at equal times the lowest id wins.
/// Returns the events that are heads now, and those they replace.
async fn move_heads(
    conn: &mut PgConnection,
    items: &[Item],
) -> sqlx::Result<(HashSet<Key32>, Vec<Key32>)> {
    let mut best: BTreeMap<(Key32, i32, &str), &Item> = BTreeMap::new();
    for i in items {
        if let What::Head { d, .. } = &i.what {
            let b = best.entry((i.pubkey, i.kind, d)).or_insert(i);
            if (i.created_unix, Reverse(i.id)) > (b.created_unix, Reverse(b.id)) {
                *b = i;
            }
        }
    }
    if best.is_empty() {
        return Ok(Default::default());
    }
    let rows: Vec<(Key32, Option<Key32>)> = sqlx::query_as(
        "INSERT INTO replaceable_heads AS h (pubkey, kind, d, created_unix, event_id)
         SELECT * FROM unnest($1, $2, $3, $4, $5) AS u(pubkey, kind, d, created_unix, event_id)
         ORDER BY pubkey, kind, d
         ON CONFLICT (pubkey, kind, d) DO UPDATE SET created_unix = EXCLUDED.created_unix,
             event_id = EXCLUDED.event_id
           WHERE EXCLUDED.created_unix > h.created_unix
              OR (EXCLUDED.created_unix = h.created_unix AND EXCLUDED.event_id < h.event_id)
         RETURNING new.event_id, old.event_id",
    )
    .bind(best.keys().map(|k| k.0).collect::<Vec<_>>())
    .bind(best.keys().map(|k| k.1).collect::<Vec<_>>())
    .bind(best.keys().map(|k| k.2).collect::<Vec<_>>())
    .bind(best.values().map(|i| i.created_unix).collect::<Vec<_>>())
    .bind(best.values().map(|i| i.id).collect::<Vec<_>>())
    .fetch_all(conn)
    .await?;
    let replaced = rows.iter().filter_map(|(_, old)| *old).collect();
    Ok((rows.into_iter().map(|(new, _)| new).collect(), replaced))
}

/// Returns the events that were not stored yet.
async fn insert_events(conn: &mut PgConnection, items: &[&Item]) -> sqlx::Result<HashSet<Key32>> {
    if items.is_empty() {
        return Ok(HashSet::new());
    }
    let ids: Vec<Key32> = sqlx::query_scalar(
        "INSERT INTO events (id, pubkey, created_unix, kind, raw, tags)
         SELECT id, pubkey, created_unix, kind, raw, ARRAY(SELECT jsonb_array_elements_text(tags))
         FROM unnest($1, $2, $3, $4, $5, $6) AS u(id, pubkey, created_unix, kind, raw, tags)
         ORDER BY id
         ON CONFLICT (id) DO NOTHING RETURNING id",
    )
    .bind(items.iter().map(|i| i.id).collect::<Vec<_>>())
    .bind(items.iter().map(|i| i.pubkey).collect::<Vec<_>>())
    .bind(items.iter().map(|i| i.created_unix).collect::<Vec<_>>())
    .bind(items.iter().map(|i| i.kind).collect::<Vec<_>>())
    .bind(items.iter().map(|i| i.raw.as_str()).collect::<Vec<_>>())
    .bind(items.iter().map(|i| Json(&i.tags)).collect::<Vec<_>>())
    .fetch_all(conn)
    .await?;
    Ok(ids.into_iter().collect())
}

/// Returns the torrents of the listings.
async fn insert_listings(conn: &mut PgConnection, items: &[&Item]) -> sqlx::Result<Vec<Claimed>> {
    let rows: Vec<(&Item, &Listing)> = (items.iter())
        .filter_map(|i| Some((*i, i.listing()?)))
        .collect();
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    // After `share_scores`, in a new statement: this is the score that `put_trust` starts from.
    let scores: Vec<(Key32, i16, Json<Vec<_>>)> =
        sqlx::query_as("SELECT pubkey, score, factors FROM trust_cache WHERE pubkey = ANY($1)")
            .bind(rows.iter().map(|(i, _)| i.pubkey).collect::<Vec<_>>())
            .fetch_all(&mut *conn)
            .await?;
    let scales: HashMap<Key32, Scale> = (scores.into_iter())
        .map(|(k, score, factors)| (k, Scale::new(score, &factors.0)))
        .collect();
    let unknown = Scale::unknown();
    let trust = |(i, l): &(&Item, &Listing)| {
        let scale = scales.get(&i.pubkey).unwrap_or(&unknown);
        scale.trust(l.pow_bits)
    };
    let claims: Vec<&Claim> = rows.iter().map(|(_, l)| &l.claim).collect();
    let claimed: Vec<Claimed> = put_claims(conn, &claims).await?;

    macro_rules! column {
        (|$i:ident, $l:ident| $value:expr) => {
            rows.iter().map(|($i, $l)| $value).collect::<Vec<_>>()
        };
    }
    // Postgres has no array of arrays of different lengths: those columns travel as JSON.
    sqlx::query(
        "INSERT INTO listings (torrent_id, files_variant, trust, event_id, publisher, created_unix,
             published_unix, total_size, file_count, source_id, pow_bits, pow_committed,
             infohash_v2, category, title, source_url, category_path, hashtags, trackers,
             external_ids, description)
         SELECT torrent_id, files_variant, trust, event_id, publisher, created_unix,
             published_unix, total_size, file_count, 1, pow_bits, pow_committed,
             infohash_v2, category, title, source_url,
             ARRAY(SELECT jsonb_array_elements_text(category_path)),
             ARRAY(SELECT jsonb_array_elements_text(hashtags)),
             ARRAY(SELECT jsonb_array_elements_text(trackers)), external_ids, description
         FROM unnest($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
                     $18, $19, $20)
             WITH ORDINALITY AS u(torrent_id, files_variant, trust, event_id, publisher,
                 created_unix, published_unix, total_size, file_count, pow_bits, pow_committed,
                 infohash_v2, category, title, source_url, category_path, hashtags, trackers,
                 external_ids, description, ord)
         ORDER BY ord",
    )
    .bind(claimed.iter().map(|c| c.id).collect::<Vec<_>>())
    .bind(claimed.iter().map(|c| c.files_variant).collect::<Vec<_>>())
    .bind(rows.iter().map(trust).collect::<Vec<_>>())
    .bind(column!(|i, _l| i.id))
    .bind(column!(|i, _l| i.pubkey))
    .bind(column!(|i, _l| i.created_unix))
    .bind(column!(|_i, l| l.published_unix))
    .bind(column!(|_i, l| l.total_size))
    .bind(column!(|_i, l| l.file_count))
    .bind(column!(|_i, l| i16::from(l.pow_bits)))
    .bind(column!(|_i, l| l.pow_committed))
    .bind(column!(|_i, l| l.infohash_v2))
    .bind(column!(|_i, l| l.category))
    .bind(column!(|_i, l| l.claim.title.as_str()))
    .bind(column!(|_i, l| l.source_url.as_deref()))
    .bind(column!(|_i, l| Json(&l.category_path)))
    .bind(column!(|_i, l| Json(&l.hashtags)))
    .bind(column!(|_i, l| Json(&l.trackers)))
    .bind(column!(|_i, l| Json(&l.external_ids)))
    .bind(column!(|_i, l| l.description.as_str()))
    .execute(conn)
    .await?;
    Ok(claimed)
}

async fn insert_comments(conn: &mut PgConnection, items: &[&Item]) -> sqlx::Result<()> {
    let rows: Vec<(&Item, Key32, &str)> = (items.iter())
        .filter_map(|i| match &i.what {
            What::Comment { on, content } => Some((*i, *on, content.as_str())),
            _ => None,
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO comments (event_id, pubkey, created_unix, kind, torrent_event_id, content)
         SELECT * FROM unnest($1, $2, $3, $4, $5, $6)",
    )
    .bind(rows.iter().map(|r| r.0.id).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.pubkey).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.created_unix).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.kind).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.1).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.2).collect::<Vec<_>>())
    .execute(conn)
    .await?;
    Ok(())
}

/// A report that names nobody is stored as an event only.
async fn insert_reports(conn: &mut PgConnection, items: &[&Item]) -> sqlx::Result<()> {
    let rows: Vec<(&Item, Key32, &str)> = (items.iter())
        .filter_map(|i| match &i.what {
            What::Report(Some((on, why))) => Some((*i, *on, why.as_str())),
            _ => None,
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO reports (event_id, reporter, target, report_type, created_unix)
         SELECT * FROM unnest($1, $2, $3, $4, $5)",
    )
    .bind(rows.iter().map(|r| r.0.id).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.pubkey).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.1).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.2).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.0.created_unix).collect::<Vec<_>>())
    .execute(conn)
    .await?;
    Ok(())
}

/// Write what the new heads say. Of follows and mutes only the difference is written: people add one
/// follow to a list of a thousand. Returns the accounts whose follows or mutes changed.
async fn replace_lists(conn: &mut PgConnection, items: &[&Item]) -> sqlx::Result<Vec<Key32>> {
    let mut names: Vec<(&Item, Option<&str>)> = Vec::new();
    let mut followers: Vec<Key32> = Vec::new();
    let mut follows: Vec<(Key32, Key32)> = Vec::new();
    let mut muters: Vec<(Key32, i32)> = Vec::new();
    let mut mutes: Vec<(Key32, i32, Key32)> = Vec::new();
    // By account: whether it is a NIP-65 list, which goes before the map in a kind 3.
    let mut relays: BTreeMap<Key32, (bool, &Relays)> = BTreeMap::new();
    for i in items {
        let What::Head { list, .. } = &i.what else {
            continue;
        };
        match list {
            List::Name(name) => names.push((i, name.as_deref())),
            List::Follows(to, map) => {
                followers.push(i.pubkey);
                follows.extend(to.iter().map(|t| (i.pubkey, *t)));
                if !map.entries.is_empty() {
                    relays.entry(i.pubkey).or_insert((false, map));
                }
            }
            List::Mutes(targets) => {
                muters.push((i.pubkey, i.kind));
                mutes.extend(targets.iter().map(|t| (i.pubkey, i.kind, *t)));
            }
            List::Relays(list) => {
                relays.insert(i.pubkey, (true, list));
            }
        }
    }

    if !names.is_empty() {
        sqlx::query(
            "INSERT INTO profiles (pubkey, name, created_unix)
             SELECT * FROM unnest($1, $2, $3) AS u(pubkey, name, created_unix) ORDER BY pubkey
             ON CONFLICT (pubkey) DO UPDATE SET name = EXCLUDED.name,
                 created_unix = EXCLUDED.created_unix",
        )
        .bind(names.iter().map(|(i, _)| i.pubkey).collect::<Vec<_>>())
        .bind(names.iter().map(|(_, n)| *n).collect::<Vec<_>>())
        .bind(
            names
                .iter()
                .map(|(i, _)| i.created_unix)
                .collect::<Vec<_>>(),
        )
        .execute(&mut *conn)
        .await?;
    }
    if !(followers.is_empty() && muters.is_empty()) {
        // Thousands of names, joined with the rows by hash.
        plan_for_arrays(conn).await?;
    }
    let mut changed: Vec<Key32> = Vec::new();
    if !followers.is_empty() {
        let (from, to): (Vec<Key32>, Vec<Key32>) = follows.into_iter().unzip();
        changed = sqlx::query_scalar(
            "WITH n AS MATERIALIZED (SELECT * FROM unnest($2, $3) AS n(follower, followee)
             ), gone AS (
                 DELETE FROM follows f WHERE f.follower = ANY($1)
                     AND NOT EXISTS (SELECT 1 FROM n WHERE n.follower = f.follower
                                                       AND n.followee = f.followee)
                 RETURNING f.follower
             ), added AS (
                 INSERT INTO follows (follower, followee)
                 SELECT follower, followee FROM n ORDER BY follower, followee
                 ON CONFLICT DO NOTHING RETURNING follower
             )
             SELECT follower FROM gone UNION SELECT follower FROM added",
        )
        .bind(followers)
        .bind(from)
        .bind(to)
        .fetch_all(&mut *conn)
        .await?;
    }
    if !muters.is_empty() {
        let (who, kinds): (Vec<Key32>, Vec<i32>) = muters.into_iter().unzip();
        let rows: Vec<Key32> = sqlx::query_scalar(
            "WITH n AS MATERIALIZED (
                 SELECT * FROM unnest($3, $4, $5) AS n(muter, source_kind, target)
             ), gone AS (
                 DELETE FROM mutes m USING unnest($1, $2) AS a(muter, source_kind)
                 WHERE m.muter = a.muter AND m.source_kind = a.source_kind
                     AND NOT EXISTS (SELECT 1 FROM n WHERE n.muter = m.muter
                         AND n.source_kind = m.source_kind AND n.target = m.target)
                 RETURNING m.muter
             ), added AS (
                 INSERT INTO mutes (muter, source_kind, target)
                 SELECT muter, source_kind, target FROM n ORDER BY muter, target, source_kind
                 ON CONFLICT DO NOTHING RETURNING muter
             )
             SELECT muter FROM gone UNION SELECT muter FROM added",
        )
        .bind(who)
        .bind(kinds)
        .bind(mutes.iter().map(|m| m.0).collect::<Vec<_>>())
        .bind(mutes.iter().map(|m| m.1).collect::<Vec<_>>())
        .bind(mutes.iter().map(|m| m.2).collect::<Vec<_>>())
        .fetch_all(&mut *conn)
        .await?;
        changed.extend(rows);
    }
    replace_relays(conn, &relays).await?;
    Ok(changed)
}

/// Relay lists by account, with whether they are NIP-65 lists. Two heads of an account, kinds 3 and
/// 10002, can bring its list, so the lock is the row of `relay_list_meta`, taken first.
async fn replace_relays(
    conn: &mut PgConnection,
    lists: &BTreeMap<Key32, (bool, &Relays)>,
) -> sqlx::Result<()> {
    if lists.is_empty() {
        return Ok(());
    }
    let source = |nip65: bool| if nip65 { "nip65" } else { "kind3_content" };
    let mine: Vec<Key32> = sqlx::query_scalar(
        "INSERT INTO relay_list_meta AS m (pubkey, oversized, source)
         SELECT * FROM unnest($1, $2, $3) AS u(pubkey, oversized, source) ORDER BY pubkey
         ON CONFLICT (pubkey) DO UPDATE SET oversized = EXCLUDED.oversized,
             source = EXCLUDED.source
           WHERE EXCLUDED.source = 'nip65' OR m.source <> 'nip65'
         RETURNING pubkey",
    )
    .bind(lists.keys().copied().collect::<Vec<_>>())
    .bind(lists.values().map(|l| l.1.oversized).collect::<Vec<_>>())
    .bind(lists.values().map(|l| source(l.0)).collect::<Vec<_>>())
    .fetch_all(&mut *conn)
    .await?;
    if mine.is_empty() {
        return Ok(());
    }
    let rows: Vec<(Key32, &RelayListEntry)> = (mine.iter())
        .filter_map(|k| Some((*k, lists.get(k)?.1)))
        .flat_map(|(k, l)| l.entries.iter().map(move |e| (k, e)))
        .collect();
    sqlx::query("DELETE FROM relay_lists WHERE pubkey = ANY($1)")
        .bind(&mine)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO relay_lists (pubkey, url, read, write)
         SELECT pubkey, url, bool_or(read), bool_or(write)
         FROM unnest($1, $2, $3, $4) AS u(pubkey, url, read, write)
         GROUP BY pubkey, url ORDER BY pubkey, url",
    )
    .bind(rows.iter().map(|r| r.0).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| clean(&r.1.url)).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.1.read).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.1.write).collect::<Vec<_>>())
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether one of these accounts is the owner, or one the owner follows: then every score is stale.
async fn touches_graph(conn: &mut PgConnection, changed: &HashSet<Key32>) -> sqlx::Result<bool> {
    if changed.is_empty() {
        return Ok(false);
    }
    let root: Option<Option<String>> =
        sqlx::query_scalar("SELECT value #>> '{}' FROM settings WHERE key = $1")
            .bind(keys::TRUST_ROOT)
            .fetch_optional(&mut *conn)
            .await?;
    // The text of the setting is JSON itself, as the API stores it (`"<hex>"`); bare hex is read too.
    let root = root.flatten().as_deref().and_then(json_string);
    let Some(root) = root.and_then(|r| r.parse::<Key32>().ok()) else {
        return Ok(false);
    };
    if changed.contains(&root) {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM follows WHERE follower = $1 AND followee = ANY($2))",
    )
    .bind(root)
    .bind(Vec::from_iter(changed.iter().copied()))
    .fetch_one(conn)
    .await
}
