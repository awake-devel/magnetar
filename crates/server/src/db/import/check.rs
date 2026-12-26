//! The check after the copy: both databases are read next to each other in the order of their keys, and
//! each difference must have a reason. A reason is never taken from a note of the copy when it can be
//! found again: the block list, the ingest and the classifier are asked a second time about the old row.
//! Only "refused by Postgres" comes from the notes, because asking again would mean writing.
//!
//! The report holds keys, hashes and the names of fields; no title, no file name, no value (D53).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use futures::{Stream, TryStreamExt};
use magnetar_core::ingest::{classify_unscreened, screen_torrent};
use magnetar_core::model::{IngestItem, KIND_KIND_MUTE_SET, ParsedTorrent, RawEvent};
use magnetar_core::wot;
use rand::Rng;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::types::Json;
use sqlx::{AssertSqlSafe, FromRow, PgConnection, PgPool};

use super::hub::{self, New};
use super::tables::{self, moment, unix};
use super::{Import, PROMISE, ProbeRow, events};
use crate::db::cpu;
use crate::db::files;
use crate::db::torrents::{Claim, FILES_MAX};
use crate::db::types::clean;

/// Torrents compared field by field.
const SAMPLE: usize = 10_000;
/// Rows looked at again in one go.
const CHUNK: usize = 500;
/// Unexplained rows named per table.
const EXAMPLES: usize = 20;

const BLOCKED_BEFORE: &str = "on the block list already";
const BLOCKED_NOW: &str = "refused by the block list of today";
const REFUSED: &str = "refused by Postgres";
const NO_EVENT: &str = "the old database does not have its event any more";
const NO_TORRENT: &str = "the old database does not have its torrent";
const TORRENT_LEFT_OUT: &str = "its torrent was left out";
const DICT_LEFT_OUT: &str = "the dict of its torrent was left out";
const READ_ANEW: &str = "read differently from the same signed event";

/// Both databases, table by table.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    pub tables: Vec<Compared>,
    /// Torrents with an info dict, by category.
    pub categories: BTreeMap<String, Both>,
    /// What publishers list, by category.
    pub listed_categories: BTreeMap<String, Both>,
    /// Torrents: `dht` only a dict, `nostr` only listed, `both`.
    pub sources: BTreeMap<String, Both>,
    /// Torrents with an info dict, by the way the crawler found them.
    pub routes: BTreeMap<String, Both>,
    pub sample: Sample,
    /// Rules of the new database, with the number of rows that break them.
    pub broken: BTreeMap<&'static str, i64>,
    /// Torrents that one publisher lists under a clean name and another under a refused one: the block
    /// takes away the dict, the clean listing stays. No difference by itself.
    pub blocked_but_listed: u64,
    /// Torrents of both sides that the adult filter hid before and does not any more: neither the
    /// dict nor a listing says `porn` now.
    pub no_longer_adult: u64,
    /// The other way round.
    pub newly_adult: u64,
    /// Old tables that are left behind on purpose, with about how many rows.
    pub not_copied: BTreeMap<String, i64>,
    /// Differences without a reason, broken rules included.
    pub unexplained: u64,
    pub promise: &'static str,
}

/// One kind of row.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Compared {
    pub name: &'static str,
    pub old: u64,
    pub new: u64,
    /// Rows that are missing, new or different, by reason.
    pub explained: BTreeMap<String, u64>,
    pub unexplained: u64,
    /// Keys of some of them, with what is wrong.
    pub examples: Vec<String>,
}

/// Rows on each side: `new` = `old` - `left_out` + `moved` + `added`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Both {
    pub old: i64,
    pub new: i64,
    pub left_out: i64,
    /// Rows of both sides that came from another group, less those that went to one.
    pub moved: i64,
    pub added: i64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Sample {
    /// Random torrents that both sides have.
    pub torrents: u64,
    pub listings: u64,
    pub different: u64,
    pub examples: Vec<String>,
}

impl Compared {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            ..Self::default()
        }
    }

    fn count(&mut self, old: bool, new: bool) {
        self.old += u64::from(old);
        self.new += u64::from(new);
    }

    /// A difference, with its reason if there is one.
    fn note(&mut self, key: &str, what: &str, why: Option<&str>) {
        if let Some(why) = why {
            *self.explained.entry(why.into()).or_default() += 1;
            return;
        }
        self.unexplained += 1;
        if self.examples.len() < EXAMPLES {
            self.examples.push(format!("{key}: {what}"));
        }
    }
}

fn group(groups: &mut BTreeMap<String, Both>, old: Option<&str>, new: Option<&str>) {
    let mut at = |g: &str, f: &dyn Fn(&mut Both)| f(groups.entry(g.into()).or_default());
    if let Some(g) = old {
        at(g, &|b| b.old += 1);
    }
    if let Some(g) = new {
        at(g, &|b| b.new += 1);
    }
    match (old, new) {
        (Some(o), None) => at(o, &|b| b.left_out += 1),
        (None, Some(n)) => at(n, &|b| b.added += 1),
        (Some(o), Some(n)) if o != n => {
            at(o, &|b| b.moved -= 1);
            at(n, &|b| b.moved += 1);
        }
        _ => {}
    }
}

/// How a row is missing or different.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    Missing,
    Added,
    Changed,
}

impl Way {
    fn text(self) -> &'static str {
        match self {
            Way::Missing => "missing in the new database",
            Way::Added => "not in the old database",
            Way::Changed => "different",
        }
    }
}

/// Read two lists that have the same order, the one of bytes, next to each other.
async fn merge<A, B>(
    old: impl Stream<Item = sqlx::Result<(String, A)>>,
    new: impl Stream<Item = sqlx::Result<(String, B)>>,
    mut each: impl FnMut(String, Option<A>, Option<B>),
) -> sqlx::Result<()> {
    let (mut old, mut new) = (std::pin::pin!(old), std::pin::pin!(new));
    let (mut a, mut b) = (old.try_next().await?, new.try_next().await?);
    loop {
        match (a.take(), b.take()) {
            (None, None) => return Ok(()),
            (Some((k, x)), Some((l, y))) if k == l => {
                each(k, Some(x), Some(y));
                a = old.try_next().await?;
                b = new.try_next().await?;
            }
            (Some((k, x)), other) if other.as_ref().is_none_or(|(l, _)| k < *l) => {
                each(k, Some(x), None);
                a = old.try_next().await?;
                b = other;
            }
            (mine, Some((l, y))) => {
                each(l, None, Some(y));
                a = mine;
                b = new.try_next().await?;
            }
            (Some(_), None) => unreachable!("taken by the arm before"),
        }
    }
}

/// `sql` in the order of its column `k`.
fn ordered(sql: &str) -> AssertSqlSafe<String> {
    AssertSqlSafe(format!("SELECT * FROM ({sql}) s ORDER BY k COLLATE \"C\""))
}

pub(super) async fn run(imp: &Import, old: &mut PgConnection) -> sqlx::Result<Report> {
    let mut check = Check {
        imp,
        old,
        report: Report {
            promise: PROMISE,
            ..Report::default()
        },
        events: HashMap::new(),
        torrents: HashMap::new(),
        kept: HashSet::new(),
        refused: imp.refused(hub::NAME).await?.into_iter().collect(),
    };
    tracing::info!("import: comparing both databases");
    check.signed().await?;
    for list in FROM_EVENTS {
        check.rows_of_events(list).await?;
    }
    check.blocked_but_listed().await?;
    let sample = check.hub().await?;
    check.probes().await?;
    check.liveness().await?;
    for table in tables::FIRST
        .iter()
        .chain([&tables::CURSORS])
        .chain(tables::MEDIA)
    {
        check.small(table).await?;
    }
    tracing::info!(
        "import: comparing {} random torrents field by field",
        sample.len()
    );
    check.sample(&sample).await?;
    check.rules().await?;
    check.left_behind().await?;
    let mut report = check.report;
    report.unexplained = report.tables.iter().map(|t| t.unexplained).sum::<u64>()
        + report.sample.different
        + report
            .broken
            .values()
            .map(|n| n.unsigned_abs())
            .sum::<u64>();
    Ok(report)
}

struct Check<'a> {
    imp: &'a Import,
    old: &'a mut PgConnection,
    report: Report,
    /// Events and torrents that were left out, with the reason.
    events: HashMap<String, &'static str>,
    torrents: HashMap<String, &'static str>,
    /// See [`Report::blocked_but_listed`].
    kept: HashSet<String>,
    /// Torrents that Postgres refused. A listing may have brought one back, without what was refused.
    refused: HashSet<String>,
}

/// A difference in rows that are read from an event.
struct Differs {
    key: String,
    way: Way,
    new: Option<String>,
    event: Option<String>,
}

impl Check<'_> {
    fn db(&self) -> &PgPool {
        &self.imp.pool
    }

    // --- the signed events -------------------------------------------------------------------

    async fn signed(&mut self) -> sqlx::Result<()> {
        let mut t = Compared::new("events");
        let mut missing = Vec::new();
        let mut added = Vec::new();
        let mut changed = Vec::new();
        merge(
            sqlx::query_as::<_, (String, String)>(ordered(concat!(
                "SELECT id AS k, concat_ws(' ', ",
                moment!("received_at"),
                ", pubkey, kind, created_at, hashtextextended(raw, 0)) FROM events"
            )))
            .fetch(&mut *self.old),
            sqlx::query_as::<_, (String, String)>(
                "SELECT encode(id, 'hex'), concat_ws(' ', extract(epoch FROM received_at)::bigint,
                     encode(pubkey, 'hex'), kind, created_unix, hashtextextended(raw, 0))
                 FROM events ORDER BY id",
            )
            .fetch(&self.imp.pool),
            |k, a, b| {
                t.count(a.is_some(), b.is_some());
                match (a, b) {
                    (Some(_), None) => missing.push(k),
                    (None, _) => added.push(k),
                    (Some(a), Some(b)) if a != b => {
                        // All but the text is the same.
                        let cut = |s: &str| s.rsplit_once(' ').map(|(s, _)| s.to_string());
                        changed.push((cut(&a) == cut(&b), k));
                    }
                    _ => {}
                }
            },
        )
        .await?;
        for chunk in missing.chunks(CHUNK) {
            let why = self.why_events(chunk).await?;
            for id in chunk {
                let why = why.get(id).copied();
                t.note(id, Way::Missing.text(), why);
                self.events
                    .insert(id.clone(), why.unwrap_or("missing without a reason"));
            }
        }
        for id in &added {
            t.note(id, Way::Added.text(), None);
        }
        for chunk in changed.chunks(CHUNK) {
            let ids: Vec<String> = chunk.iter().map(|(_, id)| id.clone()).collect();
            let old = self.raws(&ids).await?;
            let new: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
                "SELECT encode(id, 'hex'), raw FROM events
                 WHERE id = ANY(ARRAY(SELECT decode(h, 'hex') FROM unnest($1::text[]) h))",
            )
            .bind(&ids)
            .fetch_all(self.db())
            .await?
            .into_iter()
            .collect();
            for (rest, id) in chunk {
                let read = |m: &HashMap<String, String>| {
                    m.get(id).and_then(|raw| RawEvent::from_json(raw).ok())
                };
                let same = *rest && read(&old).is_some() && read(&old) == read(&new);
                let why = same.then_some("the same event, its JSON written in another way");
                t.note(id, Way::Changed.text(), why);
            }
        }
        self.report.tables.push(t);
        Ok(())
    }

    /// The old text of these events.
    async fn raws(&mut self, ids: &[String]) -> sqlx::Result<HashMap<String, String>> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT id, raw FROM events WHERE id = ANY($1::text[])")
                .bind(ids)
                .fetch_all(&mut *self.old)
                .await?;
        Ok(rows.into_iter().collect())
    }

    /// Why the ingest left these events out. At most [`CHUNK`].
    async fn why_events(&mut self, ids: &[String]) -> sqlx::Result<HashMap<String, &'static str>> {
        let raws = self.raws(ids).await?;
        let blocked: HashSet<String> =
            sqlx::query_scalar("SELECT id FROM blocked_events WHERE id = ANY($1::text[])")
                .bind(ids)
                .fetch_all(&mut *self.old)
                .await?
                .into_iter()
                .collect();
        let refused: HashSet<String> =
            (self.imp.refused(events::NAME).await?.into_iter()).collect();
        let now = magnetar_core::now();
        let mut why = HashMap::new();
        // What the event alone does not explain.
        let mut of_torrent: Vec<(&String, String)> = Vec::new();
        let mut comments: Vec<(&String, String)> = Vec::new();
        let mut heads: Vec<(&String, Read)> = Vec::new();
        for id in ids {
            if blocked.contains(id) {
                why.insert(id.clone(), BLOCKED_BEFORE);
                continue;
            }
            let Some(raw) = raws.get(id).and_then(|r| RawEvent::from_json(r).ok()) else {
                why.insert(id.clone(), "invalid: bad json");
                continue;
            };
            let read = Read::new(&raw);
            match cpu(|| classify_unscreened(raw, now)) {
                Err(r) => {
                    why.insert(id.clone(), r.ok_message());
                }
                Ok(IngestItem::Torrent(t, _)) if screen_torrent(&t).is_block() => {
                    why.insert(id.clone(), BLOCKED_NOW);
                }
                Ok(_) if refused.contains(id) => {
                    why.insert(id.clone(), REFUSED);
                }
                Ok(IngestItem::Torrent(t, _)) => of_torrent.push((id, t.infohash)),
                Ok(IngestItem::Comment(c, _)) => comments.push((id, c.torrent_event_id)),
                Ok(_) => heads.push((id, read)),
            }
        }
        let hashes: Vec<String> = of_torrent.iter().map(|(_, h)| h.clone()).collect();
        let of_hash = self.why_blocked(&hashes).await?;
        for (id, hash) in of_torrent {
            if let Some(w) = of_hash.get(&hash) {
                why.insert(id.clone(), w);
            }
        }
        let on: Vec<&str> = comments.iter().map(|(_, t)| t.as_str()).collect();
        let listed: HashSet<String> = sqlx::query_scalar(
            "SELECT encode(event_id, 'hex') FROM listings
             WHERE event_id = ANY(ARRAY(SELECT decode(h, 'hex') FROM unnest($1::text[]) h))",
        )
        .bind(on)
        .fetch_all(self.db())
        .await?
        .into_iter()
        .collect();
        for (id, torrent) in comments {
            if !listed.contains(&torrent) {
                why.insert(id.clone(), "a comment on a torrent that is not stored");
            }
        }
        for (id, read) in heads {
            let Some((key, _)) = read.of("replaceable_heads") else {
                continue;
            };
            let newer: Option<bool> = sqlx::query_scalar(
                "SELECT (created_unix, $3::text) > ($2, encode(event_id, 'hex'))
                 FROM replaceable_heads
                 WHERE encode(pubkey, 'hex') || ' ' || kind || ' ' || d = $1
                   AND pubkey = decode(split_part($1, ' ', 1), 'hex')",
            )
            .bind(key)
            .bind(read.created)
            .bind(id)
            .fetch_optional(self.db())
            .await?;
            if newer == Some(true) {
                why.insert(id.clone(), "replaced by a newer event of the same account");
            }
        }
        Ok(why)
    }

    /// Those of these infohashes that the new database refuses, when they were refused before or the
    /// block list says so again.
    async fn why_blocked(
        &mut self,
        hashes: &[String],
    ) -> sqlx::Result<HashMap<String, &'static str>> {
        let blocked: Vec<String> = sqlx::query_scalar(
            "SELECT encode(infohash, 'hex') FROM blocked_infohashes
             WHERE infohash = ANY(ARRAY(SELECT decode(h, 'hex') FROM unnest($1::text[]) h
                                        WHERE h ~ '^[0-9a-f]{40}$'))
               AND origin <> 'worker'",
        )
        .bind(hashes)
        .fetch_all(self.db())
        .await?;
        if blocked.is_empty() {
            return Ok(HashMap::new());
        }
        let before: Vec<String> = sqlx::query_scalar(
            "SELECT infohash FROM blocked_infohashes
             WHERE infohash = ANY($1::text[]) AND origin <> 'worker'",
        )
        .bind(&blocked)
        .fetch_all(&mut *self.old)
        .await?;
        let mut why: HashMap<String, &'static str> =
            before.into_iter().map(|h| (h, BLOCKED_BEFORE)).collect();
        let rest: Vec<String> = (blocked.into_iter())
            .filter(|h| !why.contains_key(h))
            .collect();
        let mut again = self.refused_dicts(&rest).await?;
        again.extend(self.refused_listings(&rest).await?);
        why.extend(again.into_iter().map(|h| (h, BLOCKED_NOW)));
        Ok(why)
    }

    /// Those of these torrents whose old dict the content screen of today refuses.
    async fn refused_dicts(&mut self, hashes: &[String]) -> sqlx::Result<HashSet<String>> {
        let rows = hub::read(self.old, hashes).await?;
        let refused = |row: &hub::Old| {
            hub::lower_hex(&row.infohash).is_some_and(|hash| {
                matches!(
                    row.renew(hash, &*self.imp.screen, self.imp.begun),
                    New::Refused(_)
                )
            })
        };
        Ok(cpu(|| {
            (rows.into_iter().filter(refused))
                .map(|row| row.infohash)
                .collect()
        }))
    }

    /// Those of these torrents of which the block list of today refuses an old listing.
    async fn refused_listings(&mut self, hashes: &[String]) -> sqlx::Result<HashSet<String>> {
        let raws: Vec<(String, String)> = sqlx::query_as(
            "SELECT t.infohash, e.raw FROM torrents t JOIN events e ON e.id = t.event_id
             WHERE t.infohash = ANY($1::text[])",
        )
        .bind(hashes)
        .fetch_all(&mut *self.old)
        .await?;
        Ok(cpu(|| {
            (raws.into_iter())
                .filter(|(_, raw)| parsed(raw).is_some_and(|t| screen_torrent(&t).is_block()))
                .map(|(hash, _)| hash)
                .collect()
        }))
    }

    /// Finds the blocked torrents that have a listing. There is one way to get there: the clean listing
    /// was stored first, and one on a later page was refused.
    async fn blocked_but_listed(&mut self) -> sqlx::Result<()> {
        let all: Vec<String> = sqlx::query_scalar(
            "SELECT encode(t.infohash, 'hex') FROM blocked_infohashes b JOIN torrents t USING (infohash)
             WHERE b.origin <> 'worker'
               AND EXISTS (SELECT 1 FROM listings l WHERE l.torrent_id = t.id)",
        )
        .fetch_all(self.db())
        .await?;
        let mut broken = 0;
        for chunk in all.chunks(CHUNK) {
            let why = self.why_blocked(chunk).await?;
            let dicts = self.refused_dicts(chunk).await?;
            let listings = self.refused_listings(chunk).await?;
            for hash in chunk {
                // Blocked before the first listing, by the old server or for its dict: none may be there.
                if why.get(hash) == Some(&BLOCKED_NOW)
                    && listings.contains(hash)
                    && !dicts.contains(hash)
                {
                    self.kept.insert(hash.clone());
                } else {
                    broken += 1;
                }
            }
        }
        self.report.blocked_but_listed = self.kept.len() as u64;
        (self.report.broken).insert("blocked torrents with a listing, without a reason", broken);
        Ok(())
    }

    // --- what is read from an event ------------------------------------------------------------

    async fn rows_of_events(&mut self, list: &FromEvents) -> sqlx::Result<()> {
        type Row = (String, String, Option<String>);
        let mut t = Compared::new(list.name);
        let mut differs: Vec<Differs> = Vec::new();
        let groups = &mut self.report.listed_categories;
        let row = |(k, v, event): Row| (k, (v, event));
        merge(
            sqlx::query_as::<_, Row>(ordered(list.old))
                .fetch(&mut *self.old)
                .map_ok(row),
            sqlx::query_as::<_, Row>(ordered(list.new))
                .fetch(&self.imp.pool)
                .map_ok(row),
            |key, a, b| {
                t.count(a.is_some(), b.is_some());
                if list.name == LISTINGS {
                    let category = |r: &Option<(String, Option<String>)>| {
                        let v = r.as_ref()?.0.split(' ').next()?;
                        Some(v.to_string())
                    };
                    group(groups, category(&a).as_deref(), category(&b).as_deref());
                }
                let way = match (&a, &b) {
                    (Some(_), None) => Way::Missing,
                    (None, _) => Way::Added,
                    (Some(a), Some(b)) if a.0 != b.0 => Way::Changed,
                    _ => return,
                };
                let (new, theirs) = b.map_or((None, None), |(v, e)| (Some(v), e));
                differs.push(Differs {
                    key,
                    way,
                    new,
                    event: a.and_then(|(_, e)| e).or(theirs),
                });
            },
        )
        .await?;
        for chunk in differs.chunks(CHUNK) {
            let ids: Vec<String> = chunk.iter().filter_map(|d| d.event.clone()).collect();
            let raws = self.raws(&ids).await?;
            for d in chunk {
                let raw = d.event.as_ref().and_then(|e| raws.get(e));
                let left_out = d.event.as_ref().and_then(|e| self.events.get(e).copied());
                let why = match (left_out, raw) {
                    (Some(_), _) if d.way == Way::Missing => Some("its event was left out"),
                    (_, None) => (d.way == Way::Missing).then_some(NO_EVENT),
                    (_, Some(raw)) => {
                        let read = RawEvent::from_json(raw).ok().map(|e| Read::new(&e));
                        let mine = read.as_ref().and_then(|r| r.of(list.name));
                        let today = mine.filter(|(k, _)| *k == d.key).map(|(_, v)| v);
                        (today == d.new.as_deref()).then_some(READ_ANEW)
                    }
                };
                t.note(&d.key, d.way.text(), why);
            }
        }
        self.report.tables.push(t);
        Ok(())
    }

    // --- torrents ------------------------------------------------------------------------------

    /// Compares the few fields that the counts are about. Returns random torrents of both sides.
    async fn hub(&mut self) -> sqlx::Result<Vec<String>> {
        let mut t = Compared::new("torrents");
        let mut missing: Vec<String> = Vec::new();
        let mut added: Vec<String> = Vec::new();
        let mut changed: Vec<(String, Facts, Facts)> = Vec::new();
        let mut sample: Vec<String> = Vec::with_capacity(SAMPLE);
        let mut common: usize = 0;
        let mut rng = rand::rng();
        let r = &mut self.report;
        merge(
            sqlx::query_as::<_, (String, Json<Facts>)>(concat!(
                "SELECT infohash, json_build_object('category', d.category, 'via', d.discovered_via,
                     'listed', n.infohash IS NOT NULL,
                     'adult', coalesce(d.category = 'porn', false) OR coalesce(n.adult, false),
                     'fetched', ",
                moment!("d.fetched_at"),
                ", 'size', CASE WHEN d.total_size < 0 THEN 0 ELSE d.total_size END,
                     'files', CASE WHEN d.file_count < 0 THEN 0 ELSE d.file_count END)
                 FROM dht_torrents d
                 FULL JOIN (SELECT infohash, bool_or(category = 'porn') AS adult FROM torrents
                     GROUP BY infohash) n USING (infohash)
                 ORDER BY infohash COLLATE \"C\""
            ))
            .fetch(&mut *self.old),
            sqlx::query_as::<_, (String, Json<Facts>)>(concat!(
                "SELECT encode(t.infohash, 'hex'), json_build_object('category', t.category,
                     'via', t.discovered_via, 'listed', l.torrent_id IS NOT NULL,
                     'adult', coalesce(t.category = 'porn', false) OR coalesce(l.adult, false),
                     'fetched', ",
                unix!("t.fetched_at"),
                ", 'size', t.total_size, 'files', t.file_count)
                 FROM torrents t
                 LEFT JOIN (SELECT torrent_id, bool_or(category = 'porn') AS adult FROM listings
                     GROUP BY torrent_id) l ON l.torrent_id = t.id
                 ORDER BY t.infohash"
            ))
            .fetch(&self.imp.pool),
            |hash, a, b| {
                t.count(a.is_some(), b.is_some());
                let (a, b) = (a.map(|a| a.0), b.map(|b| b.0));
                fn of(f: &Option<Facts>, g: impl Fn(&Facts) -> Option<&str>) -> Option<&str> {
                    f.as_ref().and_then(g)
                }
                group(
                    &mut r.categories,
                    of(&a, |f| f.category.as_deref()),
                    of(&b, |f| f.category.as_deref()),
                );
                group(
                    &mut r.routes,
                    of(&a, |f| f.via.as_deref()),
                    of(&b, |f| f.via.as_deref()),
                );
                group(
                    &mut r.sources,
                    of(&a, |f| Some(f.source())),
                    of(&b, |f| Some(f.source())),
                );
                match (a, b) {
                    (Some(_), None) => missing.push(hash),
                    (None, _) => added.push(hash),
                    (Some(a), Some(mut b)) => {
                        r.no_longer_adult += u64::from(a.adult && !b.adult);
                        r.newly_adult += u64::from(!a.adult && b.adult);
                        // Counted here: it is not a difference of its own.
                        b.adult = a.adult;
                        // Every torrent has the same chance to be in the sample.
                        common += 1;
                        if sample.len() < SAMPLE {
                            sample.push(hash.clone());
                        } else {
                            let at = rng.random_range(0..common);
                            if at < SAMPLE {
                                sample[at] = hash.clone();
                            }
                        }
                        if a != b {
                            changed.push((hash, a, b));
                        }
                    }
                }
            },
        )
        .await?;
        for chunk in missing.chunks(CHUNK) {
            let mut why = self.why_blocked(chunk).await?;
            let rest: Vec<String> = (chunk.iter())
                .filter(|h| !why.contains_key(*h))
                .cloned()
                .collect();
            let lost = self.unlisted(&rest).await?;
            for row in hub::read(self.old, &rest).await? {
                let reason = if hub::lower_hex(&row.infohash).is_none() {
                    "not a hash"
                } else if self.refused.contains(&row.infohash) {
                    REFUSED
                } else if row.title.is_none() && lost.contains(&row.infohash) {
                    "all its events were left out"
                } else {
                    continue;
                };
                why.insert(row.infohash, reason);
            }
            for hash in chunk {
                let why = why.get(hash).copied();
                t.note(hash, Way::Missing.text(), why);
                let why = why.unwrap_or("missing without a reason");
                self.torrents.insert(hash.clone(), why);
            }
        }
        for hash in &added {
            t.note(hash, Way::Added.text(), None);
        }
        for chunk in changed.chunks(CHUNK) {
            let hashes: Vec<String> = chunk.iter().map(|(h, ..)| h.clone()).collect();
            let lost = self.unlisted(&hashes).await?;
            let rows = hub::read(self.old, &hashes).await?;
            for ((hash, a, b), row) in chunk.iter().zip(rows) {
                let mut wrong = Vec::new();
                let mut why = Vec::new();
                if a.listed != b.listed {
                    if a.listed && lost.contains(hash) {
                        why.push("listed no more: its events were left out".to_string());
                    } else {
                        wrong.push("listed");
                    }
                }
                let lost_dict = a.fetched.is_some() && b.fetched.is_none();
                if lost_dict && self.refused.contains(hash) {
                    why.push("without its dict, which Postgres refused".into());
                } else if lost_dict && self.kept.contains(hash) {
                    why.push("without its dict: refused by the block list of today".into());
                } else {
                    if a.category != b.category {
                        if row.category() == b.category.as_deref() {
                            let name = |c: &Option<String>| {
                                c.clone().unwrap_or_else(|| "no category".into())
                            };
                            why.push(format!(
                                "filed under {} instead of {} by the classifier of today",
                                name(&b.category),
                                name(&a.category)
                            ));
                        } else {
                            wrong.push("category");
                        }
                    }
                    for (name, same) in [
                        ("via", a.via == b.via),
                        ("fetched", a.fetched == b.fetched),
                        ("total_size", a.size == b.size),
                        ("file_count", a.files == b.files),
                    ] {
                        if !same {
                            wrong.push(name);
                        }
                    }
                }
                if wrong.is_empty() {
                    t.note(hash, "", Some(&why.join("; ")));
                } else {
                    t.note(hash, &format!("different {}", wrong.join(", ")), None);
                }
            }
        }
        self.report.tables.push(t);
        Ok(sample)
    }

    /// Those of these torrents that had listings, all of which were left out for a reason.
    async fn unlisted(&mut self, hashes: &[String]) -> sqlx::Result<HashSet<String>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT infohash, event_id FROM torrents WHERE infohash = ANY($1::text[])",
        )
        .bind(hashes)
        .fetch_all(&mut *self.old)
        .await?;
        let mut all: HashMap<String, bool> = HashMap::new();
        for (hash, event) in rows {
            *all.entry(hash).or_insert(true) &= self.events.contains_key(&event);
        }
        Ok((all.into_iter())
            .filter(|(_, lost)| *lost)
            .map(|(h, _)| h)
            .collect())
    }

    /// Why rows that belong to these torrents are not there. `dict`: they belong to the dict.
    async fn why_torrents(
        &mut self,
        hashes: &[String],
        dict: bool,
    ) -> sqlx::Result<HashMap<String, &'static str>> {
        let known: Vec<String> = sqlx::query_scalar(if dict {
            "SELECT infohash FROM dht_torrents WHERE infohash = ANY($1::text[])"
        } else {
            "SELECT infohash FROM dht_torrents WHERE infohash = ANY($1::text[])
             UNION SELECT infohash FROM torrents WHERE infohash = ANY($1::text[])"
        })
        .bind(hashes)
        .fetch_all(&mut *self.old)
        .await?;
        let known: HashSet<String> = known.into_iter().collect();
        Ok((hashes.iter())
            .filter_map(|h| {
                let why = if self.torrents.contains_key(h) {
                    TORRENT_LEFT_OUT
                } else if !known.contains(h) {
                    NO_TORRENT
                } else if self.refused.contains(h) {
                    REFUSED
                } else if dict && self.kept.contains(h) {
                    DICT_LEFT_OUT
                } else {
                    return None;
                };
                Some((h.clone(), why))
            })
            .collect())
    }

    async fn missing_with_torrent(
        &mut self,
        t: &mut Compared,
        missing: &[String],
        dict: bool,
    ) -> sqlx::Result<()> {
        for chunk in missing.chunks(CHUNK) {
            let why = self.why_torrents(chunk, dict).await?;
            for key in chunk {
                t.note(key, Way::Missing.text(), why.get(key).copied());
            }
        }
        Ok(())
    }

    async fn probes(&mut self) -> sqlx::Result<()> {
        let mut t = Compared::new("probes");
        let mut missing = Vec::new();
        merge(
            sqlx::query_as::<_, ProbeRow>(
                "SELECT p.infohash, p.probe_version, p.probed_at, p.supplied_by, p.status,
                        p.files_probed, p.files_verified, p.bytes_in, coalesce(f.files, '[]') AS files
                 FROM probe_attrs p LEFT JOIN probe_files f ON f.infohash = p.infohash
                 ORDER BY p.infohash",
            )
            .fetch(&mut *self.old)
            .map_ok(|r| (r.infohash.clone(), r)),
            sqlx::query_as::<_, (String, Json<Value>)>(concat!(
                "SELECT encode(t.infohash, 'hex'), jsonb_build_object(
                     'infohash', encode(t.infohash, 'hex'), 'probed', ",
                unix!("p.probed_at"),
                ", 'bytes_in', p.bytes_in, 'version', p.probe_version,
                     'files_probed', p.files_probed, 'files_verified', p.files_verified,
                     'status', p.status, 'supplied_by', p.supplied_by, 'files', p.files)
                 FROM probes p JOIN torrents t ON t.id = p.torrent_id ORDER BY t.infohash"
            ))
            .fetch(&self.imp.pool),
            |key, a, b| {
                t.count(a.is_some(), b.is_some());
                match (a, b) {
                    (Some(a), Some(b)) => {
                        let wrong = match a.renew() {
                            Some(p) => different(&json!(p), &b.0),
                            None => vec!["files".into()],
                        };
                        if !wrong.is_empty() {
                            t.note(&key, &format!("different {}", wrong.join(", ")), None);
                        }
                    }
                    (Some(a), None) if a.renew().is_none() => {
                        t.note(&key, "", Some("its files are not what a probe writes"));
                    }
                    (Some(_), None) => missing.push(key),
                    (None, _) => t.note(&key, Way::Added.text(), None),
                }
            },
        )
        .await?;
        self.missing_with_torrent(&mut t, &missing, true).await?;
        self.report.tables.push(t);
        Ok(())
    }

    /// Answers of trackers and of the DHT, for every torrent.
    async fn liveness(&mut self) -> sqlx::Result<()> {
        let mut t = Compared::new("liveness (answers)");
        let mut missing = Vec::new();
        merge(
            sqlx::query_as::<_, (String, String)>(concat!(
                "SELECT infohash, concat_ws(' ', source, ",
                moment!("checked_at"),
                ", ",
                moment!("expires_at"),
                ", CASE WHEN seeders < 0 THEN 0 ELSE coalesce(seeders, -1) END,
                     CASE WHEN leechers < 0 THEN 0 ELSE coalesce(leechers, -1) END,
                     CASE WHEN completed < 0 THEN 0 ELSE coalesce(completed, -1) END,
                     CASE WHEN dht_peers_est < 0 THEN 0 ELSE coalesce(dht_peers_est, -1) END)
                 FROM liveness WHERE source IN ('udp', 'http', 'dht', 'dht_values')
                 ORDER BY infohash"
            ))
            .fetch(&mut *self.old),
            sqlx::query_as::<_, (String, String)>(concat!(
                "SELECT encode(t.infohash, 'hex'), concat_ws(' ', l.source, ",
                unix!("l.answered_at"),
                ", ",
                unix!("l.fresh_until"),
                ", coalesce(seeders, -1), coalesce(leechers, -1), coalesce(completed, -1),
                     coalesce(dht_peers_est, -1))
                 FROM liveness l JOIN torrents t ON t.id = l.torrent_id
                 WHERE l.source IN ('udp', 'http', 'dht', 'dht_values') ORDER BY t.infohash"
            ))
            .fetch(&self.imp.pool),
            |key, a, b| {
                t.count(a.is_some(), b.is_some());
                match (a, b) {
                    (Some(_), None) => missing.push(key),
                    (None, _) => t.note(&key, Way::Added.text(), None),
                    (a, b) if a != b => t.note(&key, Way::Changed.text(), None),
                    _ => {}
                }
            },
        )
        .await?;
        self.missing_with_torrent(&mut t, &missing, false).await?;
        self.report.tables.push(t);
        Ok(())
    }

    // --- small tables --------------------------------------------------------------------------

    async fn small(&mut self, table: &tables::Table) -> sqlx::Result<()> {
        type Old = (Json<Value>, Option<String>, Option<String>);
        let mut t = Compared::new(table.name);
        let mut missing = Vec::new();
        let mut added = Vec::new();
        let mut changed = Vec::new();
        merge(
            sqlx::query_as::<_, (String, Json<Value>, Option<String>, Option<String>)>(ordered(
                table.old,
            ))
            .fetch(&mut *self.old)
            .map_ok(|(k, doc, why, note)| (k, (doc, why, note))),
            sqlx::query_as::<_, (String, Json<Value>)>(ordered(table.new)).fetch(&self.imp.pool),
            |key, a: Option<Old>, b| {
                t.count(a.is_some(), b.is_some());
                match (a, b) {
                    (Some((_, Some(why), _)), None) => t.note(&key, "", Some(&why)),
                    (Some(_), None) => missing.push(key),
                    (None, _) => added.push(key),
                    (Some((a, _, note)), Some(b)) => {
                        let wrong = different(&a.0, &b.0);
                        if !wrong.is_empty() {
                            changed.push((key, format!("different {}", wrong.join(", "))));
                        } else if let Some(note) = note {
                            t.note(&key, "", Some(&note));
                        }
                    }
                }
            },
        )
        .await?;
        if table.name == tables::LINKS {
            self.missing_with_torrent(&mut t, &missing, false).await?;
        } else {
            for key in &missing {
                t.note(key, Way::Missing.text(), None);
            }
        }
        // The copy itself adds to the block lists what the list of today refuses. The word of a worker
        // is then replaced by the server's own.
        let blocks = matches!(table.name, "blocked_infohashes" | "blocked_events");
        let anew: Vec<(String, String)> = (added.into_iter())
            .map(|k| (k, Way::Added.text().to_string()))
            .chain(changed)
            .collect();
        for chunk in anew.chunks(CHUNK) {
            let keys: Vec<String> = chunk.iter().map(|(k, _)| k.clone()).collect();
            let why = match table.name {
                "blocked_infohashes" => self.why_blocked(&keys).await?,
                "blocked_events" => self.why_events(&keys).await?,
                _ => HashMap::new(),
            };
            for (key, what) in chunk {
                let now = blocks && why.get(key) == Some(&BLOCKED_NOW);
                t.note(key, what, now.then_some(BLOCKED_NOW));
            }
        }
        self.report.tables.push(t);
        Ok(())
    }

    // --- random torrents, field by field -------------------------------------------------------

    async fn sample(&mut self, hashes: &[String]) -> sqlx::Result<()> {
        for chunk in hashes.chunks(CHUNK) {
            let rows = hub::read(self.old, chunk).await?;
            let events: Vec<OldListing> = sqlx::query_as(OLD_LISTINGS)
                .bind(chunk)
                .fetch_all(&mut *self.old)
                .await?;
            let torrents: HashMap<String, Json<Value>> =
                sqlx::query_as::<_, (String, Json<Value>)>(NEW_TORRENTS)
                    .bind(chunk)
                    .fetch_all(self.db())
                    .await?
                    .into_iter()
                    .collect();
            let listings: HashMap<String, Json<Value>> =
                sqlx::query_as::<_, (String, Json<Value>)>(NEW_LISTINGS)
                    .bind(chunk)
                    .fetch_all(self.db())
                    .await?
                    .into_iter()
                    .collect();
            let mut wrong: Vec<(String, Vec<String>)> = Vec::new();
            let begun = self.imp.begun;
            cpu(|| {
                let mut claims: HashMap<String, Vec<Claim>> = HashMap::new();
                for e in events {
                    // Whether it may be missing was decided before.
                    let Some(new) = listings.get(&e.event_id) else {
                        continue;
                    };
                    self.report.sample.listings += 1;
                    let today = parsed(&e.raw);
                    let mut fields = different(&e.doc(), &new.0);
                    if !fields.is_empty()
                        && let Some(t) = &today
                    {
                        fields = different(&listing_doc(t), &new.0);
                    }
                    if !fields.is_empty() {
                        wrong.push((format!("listing {}", e.event_id), fields));
                    }
                    if let Some(c) = today.and_then(|t| Claim::new(&t).ok()) {
                        claims.entry(e.infohash).or_default().push(c);
                    }
                }
                for row in rows {
                    let Some(hash) = hub::lower_hex(&row.infohash) else {
                        continue;
                    };
                    let New::Torrent(mut t) = row.renew(hash, &*self.imp.screen, begun) else {
                        wrong.push((row.infohash, vec!["the block list refuses it".into()]));
                        continue;
                    };
                    if self.refused.contains(&row.infohash) {
                        continue;
                    }
                    self.report.sample.torrents += 1;
                    let mut named_by_listing = t.first_source == hub::NOSTR;
                    // The block took the dict away, all but the v2 hash.
                    let lost = t.dict.take_if(|_| self.kept.contains(&row.infohash));
                    let mut want = json!(t);
                    if let Some(dict) = lost {
                        named_by_listing = true;
                        want["infohash_v2"] = json!(dict.infohash_v2);
                    }
                    let claims = claims.remove(&row.infohash).unwrap_or_default();
                    if let Some(first) = claims.first()
                        && named_by_listing
                    {
                        want["attrs"] = json!(first.attrs);
                    }
                    if claims.iter().any(|c| c.tracker) {
                        want["dht_only"] = json!(false);
                    }
                    let nothing = Value::Null;
                    let new = torrents.get(&row.infohash).map_or(&nothing, |v| &v.0);
                    let fields = different(&want, new);
                    if !fields.is_empty() {
                        wrong.push((row.infohash, fields));
                    }
                }
            });
            let s = &mut self.report.sample;
            for (key, fields) in wrong {
                s.different += 1;
                if s.examples.len() < EXAMPLES {
                    s.examples
                        .push(format!("{key}: different {}", fields.join(", ")));
                }
            }
        }
        Ok(())
    }

    // --- the new database by itself --------------------------------------------------------------

    async fn rules(&mut self) -> sqlx::Result<()> {
        for (name, sql) in RULES {
            let n: i64 = sqlx::query_scalar(*sql).fetch_one(&self.imp.pool).await?;
            self.report.broken.insert(name, n);
        }
        Ok(())
    }

    async fn left_behind(&mut self) -> sqlx::Result<()> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT relname, greatest(reltuples, 0)::bigint FROM pg_class
             WHERE relnamespace = current_schema()::regnamespace AND relkind IN ('r', 'p')
               AND NOT relispartition AND relname <> ALL ($1)",
        )
        .bind(COPIED)
        .fetch_all(&mut *self.old)
        .await?;
        self.report.not_copied = rows.into_iter().collect();
        Ok(())
    }
}

/// Old tables whose rows are in the new database, in some form.
const COPIED: &[&str] = &[
    "_sqlx_migrations",
    "blocked_events",
    "blocked_infohashes",
    "comments",
    "cursors",
    "dht_torrents",
    "events",
    "event_tags",
    "follows",
    "liveness",
    "liveness_schedule",
    "local_overrides",
    "mutes",
    "probe_attrs",
    "probe_corrections",
    "probe_files",
    "profiles",
    "relay_list_meta",
    "relay_lists",
    "relays",
    "replaceable_heads",
    "reports",
    "saved_searches",
    "settings",
    "torrent_attrs",
    "torrent_infohashes",
    "torrents",
    "trust_cache",
];

/// Counts that must be 0.
const RULES: &[(&str, &str)] = &[
    (
        "torrents without a seed state",
        "SELECT count(*) FROM torrents t
         WHERE NOT EXISTS (SELECT 1 FROM liveness l WHERE l.torrent_id = t.id)",
    ),
    (
        "torrents without a dict and a listing",
        "SELECT count(*) FROM torrents t WHERE t.fetched_at IS NULL
             AND NOT EXISTS (SELECT 1 FROM listings l WHERE l.torrent_id = t.id)",
    ),
    (
        "blocked torrents with a dict",
        "SELECT count(*) FROM torrents t JOIN blocked_infohashes b USING (infohash)
         WHERE t.fetched_at IS NOT NULL AND b.origin <> 'worker'",
    ),
    (
        "difference between the counter of torrents and their number",
        "SELECT abs((SELECT count(*) FROM torrents)
                    - coalesce((SELECT total FROM counters WHERE metric = 'torrents'), 0))",
    ),
];

/// What the counts of torrents are about.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
struct Facts {
    category: Option<String>,
    /// The dict or a listing says `porn`.
    adult: bool,
    via: Option<String>,
    listed: bool,
    fetched: Option<i64>,
    size: Option<i64>,
    files: Option<i64>,
}

impl Facts {
    fn source(&self) -> &'static str {
        match (self.fetched.is_some(), self.listed) {
            (true, false) => "dht",
            (false, _) => "nostr",
            (true, true) => "both",
        }
    }
}

/// Names of the fields in which two objects differ. A field that is not there is null.
fn different(a: &Value, b: &Value) -> Vec<String> {
    let none = Map::new();
    let (a, b) = (
        a.as_object().unwrap_or(&none),
        b.as_object().unwrap_or(&none),
    );
    let mut names: Vec<&String> = a.keys().chain(b.keys()).collect();
    names.sort_unstable();
    names.dedup();
    let null = &Value::Null;
    (names.into_iter())
        .filter(|n| a.get(*n).unwrap_or(null) != b.get(*n).unwrap_or(null))
        .cloned()
        .collect()
}

fn parsed(raw: &str) -> Option<ParsedTorrent> {
    magnetar_core::nip35::parse_torrent(&RawEvent::from_json(raw).ok()?).ok()
}

/// A listing as [`NEW_LISTINGS`] reads it.
fn listing_doc(t: &ParsedTorrent) -> Value {
    let all = |v: &[String]| v.iter().map(|s| clean(s).into_owned()).collect::<Vec<_>>();
    let (paths, sizes) = files::encode(&t.files[..t.files.len().min(FILES_MAX)]);
    json!({
        "infohash": t.infohash,
        "publisher": t.pubkey,
        "created": t.created_at,
        "published": t.published_at,
        "infohash_v2": t.infohash_v2,
        "title": clean(&t.title),
        "description": clean(&t.description),
        "total_size": t.total_size,
        "file_count": t.files.len(),
        "trackers": all(&t.trackers),
        "category": t.category.as_str(),
        "category_path": all(&t.category_path),
        "hashtags": all(&t.hashtags),
        "external_ids": (t.external_ids.iter())
            .map(|(k, v)| [clean(k), clean(v)])
            .collect::<Vec<_>>(),
        "source_url": t.source_url.as_deref().map(clean),
        "pow_bits": t.pow_bits,
        "pow_committed": t.pow_committed,
        "paths": paths,
        "sizes": sizes,
    })
}

#[derive(FromRow)]
struct OldListing {
    event_id: String,
    infohash: String,
    raw: String,
    files: Json<Value>,
    doc: Json<Value>,
}

impl OldListing {
    fn doc(&self) -> Value {
        let mut files = hub::files_of(&self.files.0);
        files.truncate(FILES_MAX);
        let (paths, sizes) = files::encode(&files);
        let mut doc = self.doc.0.clone();
        doc["paths"] = json!(paths);
        doc["sizes"] = json!(sizes);
        doc
    }
}

/// In the order in which they were ingested: the first one names its torrent.
const OLD_LISTINGS: &str = concat!(
    "SELECT t.event_id, t.infohash, e.raw, t.files, jsonb_build_object('infohash', t.infohash,
        'publisher', t.pubkey, 'created', t.created_at, 'published', t.published_at,
        'infohash_v2', t.infohash_v2, 'title', t.title, 'description', t.description,
        'total_size', t.total_size, 'file_count', t.file_count, 'trackers', to_jsonb(t.trackers),
        'category', t.category, 'category_path', to_jsonb(t.category_path),
        'hashtags', to_jsonb(t.hashtags), 'external_ids', t.external_ids,
        'source_url', t.source_url, 'pow_bits', t.pow_bits, 'pow_committed', t.pow_committed) AS doc
     FROM torrents t JOIN events e ON e.id = t.event_id
     WHERE t.infohash = ANY($1::text[]) ORDER BY ",
    moment!("e.received_at"),
    ", t.event_id"
);

const NEW_LISTINGS: &str = "
SELECT encode(l.event_id, 'hex'), jsonb_build_object('infohash', encode(t.infohash, 'hex'),
    'publisher', encode(l.publisher, 'hex'), 'created', l.created_unix,
    'published', l.published_unix, 'infohash_v2', encode(l.infohash_v2, 'hex'), 'title', l.title,
    'description', l.description, 'total_size', l.total_size, 'file_count', l.file_count,
    'trackers', to_jsonb(l.trackers), 'category', l.category,
    'category_path', to_jsonb(l.category_path), 'hashtags', to_jsonb(l.hashtags),
    'external_ids', l.external_ids, 'source_url', l.source_url, 'pow_bits', l.pow_bits,
    'pow_committed', l.pow_committed, 'paths', coalesce(f.paths, ''),
    'sizes', to_jsonb(coalesce(f.sizes, '{}')))
FROM torrents t JOIN listings l ON l.torrent_id = t.id
LEFT JOIN torrent_files f ON f.torrent_id = t.id AND f.variant = l.files_variant
WHERE l.source_id = 1
  AND t.infohash = ANY(ARRAY(SELECT decode(h, 'hex') FROM unnest($1::text[]) h))";

/// The new rows with the names of the fields of `OldTorrent`.
const NEW_TORRENTS: &str = concat!(
    "SELECT encode(t.infohash, 'hex'), jsonb_build_object('infohash', encode(t.infohash, 'hex'),
        'first_seen', ",
    unix!("t.first_seen_at"),
    ", 'added', ",
    unix!("t.added_at"),
    ", 'first_source', t.first_source, 'fetched', ",
    unix!("t.fetched_at"),
    ", 'total_size', t.total_size, 'file_count', t.file_count, 'metadata_size', t.metadata_size,
        'piece_length', t.piece_length,
        'peers_seen', CASE WHEN t.fetched_at IS NOT NULL OR t.peers_seen > 0 THEN t.peers_seen END,
        'infohash_v2', encode(t.infohash_v2, 'hex'), 'category', t.category,
        'via', t.discovered_via, 'supplied_by', t.supplied_by, 'title', t.title, 'attrs', t.attrs,
        'paths', CASE WHEN t.fetched_at IS NOT NULL THEN coalesce(f.paths, '') END,
        'sizes', CASE WHEN t.fetched_at IS NOT NULL THEN to_jsonb(coalesce(f.sizes, '{}')) END)
     || jsonb_build_object('lane', l.lane, 'due', ",
    unix!("l.due_at"),
    ", 'checked', ",
    unix!("l.checked_at"),
    ", 'answered', ",
    unix!("l.answered_at"),
    ", 'fresh_until', ",
    unix!("l.fresh_until"),
    ", 'seeders', l.seeders, 'leechers', l.leechers, 'completed', l.completed,
        'dht_peers', l.dht_peers_est, 'indexed_peers', l.indexed_peers,
        'dead_streak', l.dead_streak, 'trackers_ok', l.trackers_ok,
        'trackers_failed', l.trackers_failed, 'dht_only', l.dht_only, 'source', l.source)
     FROM torrents t LEFT JOIN liveness l ON l.torrent_id = t.id
     LEFT JOIN torrent_files f ON f.torrent_id = t.id AND f.variant = 0
     WHERE t.infohash = ANY(ARRAY(SELECT decode(h, 'hex') FROM unnest($1::text[]) h))"
);

// ---------------------------------------------------------------------------------------------
// Rows that are read from an event
// ---------------------------------------------------------------------------------------------

const LISTINGS: &str = "listings";

struct FromEvents {
    name: &'static str,
    /// Columns: `k` text, the row as text, the id of the event it is from. Lists come as one row, and
    /// long text as the SHA-256 that [`digest`] gives.
    old: &'static str,
    new: &'static str,
}

fn digest(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

const FROM_EVENTS: &[FromEvents] = &[
    FromEvents {
        name: LISTINGS,
        old: "SELECT event_id AS k, category || ' ' || infohash, event_id FROM torrents",
        new: "SELECT encode(l.event_id, 'hex') AS k,
                     l.category || ' ' || encode(t.infohash, 'hex'), encode(l.event_id, 'hex')
              FROM listings l JOIN torrents t ON t.id = l.torrent_id WHERE l.source_id = 1",
    },
    FromEvents {
        name: "comments",
        old: "SELECT event_id AS k, concat_ws(' ', pubkey, created_at, kind, torrent_event_id,
                  encode(sha256(convert_to(content, 'UTF8')), 'hex')), event_id FROM comments",
        new: "SELECT encode(event_id, 'hex') AS k, concat_ws(' ', encode(pubkey, 'hex'), created_unix,
                  kind, encode(torrent_event_id, 'hex'),
                  encode(sha256(convert_to(content, 'UTF8')), 'hex')), encode(event_id, 'hex')
              FROM comments",
    },
    FromEvents {
        name: "reports",
        old: "SELECT event_id AS k, concat_ws(' ', reporter, target, created_at,
                  encode(sha256(convert_to(report_type, 'UTF8')), 'hex')), event_id FROM reports",
        new: "SELECT encode(event_id, 'hex') AS k, concat_ws(' ', encode(reporter, 'hex'),
                  encode(target, 'hex'), created_unix,
                  encode(sha256(convert_to(report_type, 'UTF8')), 'hex')), encode(event_id, 'hex')
              FROM reports",
    },
    FromEvents {
        name: "replaceable_heads",
        old: "SELECT pubkey || ' ' || kind || ' ' || d AS k, event_id || ' ' || created_at, event_id
              FROM replaceable_heads",
        new: "SELECT encode(pubkey, 'hex') || ' ' || kind || ' ' || d AS k,
                  encode(event_id, 'hex') || ' ' || created_unix, encode(event_id, 'hex')
              FROM replaceable_heads",
    },
    FromEvents {
        name: "profiles",
        old: "SELECT pubkey AS k, created_at || ' ' ||
                  encode(sha256(convert_to(coalesce(name, ''), 'UTF8')), 'hex'),
                  (SELECT min(h.event_id) FROM replaceable_heads h
                   WHERE h.pubkey = p.pubkey AND h.kind = 0)
              FROM profiles p",
        new: "SELECT encode(pubkey, 'hex') AS k, created_unix || ' ' ||
                  encode(sha256(convert_to(coalesce(name, ''), 'UTF8')), 'hex'),
                  (SELECT encode(h.event_id, 'hex') FROM replaceable_heads h
                   WHERE h.pubkey = p.pubkey AND h.kind = 0 LIMIT 1)
              FROM profiles p",
    },
    FromEvents {
        name: "follows",
        old: "SELECT f.*, (SELECT min(h.event_id) FROM replaceable_heads h
                           WHERE h.pubkey = f.k AND h.kind = 3)
              FROM (SELECT follower AS k, encode(sha256(convert_to(
                        string_agg(followee, ' ' ORDER BY followee), 'UTF8')), 'hex')
                    FROM follows GROUP BY follower) f",
        new: "SELECT encode(f.k, 'hex') AS k, f.v, (SELECT encode(h.event_id, 'hex')
                  FROM replaceable_heads h WHERE h.pubkey = f.k AND h.kind = 3 LIMIT 1)
              FROM (SELECT follower AS k, encode(sha256(convert_to(
                        string_agg(encode(followee, 'hex'), ' ' ORDER BY followee), 'UTF8')), 'hex')
                        AS v
                    FROM follows GROUP BY follower) f",
    },
    FromEvents {
        name: "mutes",
        old: "SELECT m.muter || ' ' || m.source_kind AS k, m.v,
                  (SELECT min(h.event_id) FROM replaceable_heads h
                   WHERE h.pubkey = m.muter AND h.kind = m.source_kind)
              FROM (SELECT muter, source_kind, encode(sha256(convert_to(
                        string_agg(target, ' ' ORDER BY target), 'UTF8')), 'hex') AS v
                    FROM mutes GROUP BY muter, source_kind) m",
        new: "SELECT encode(m.muter, 'hex') || ' ' || m.source_kind AS k, m.v,
                  (SELECT encode(h.event_id, 'hex') FROM replaceable_heads h
                   WHERE h.pubkey = m.muter AND h.kind = m.source_kind LIMIT 1)
              FROM (SELECT muter, source_kind, encode(sha256(convert_to(
                        string_agg(encode(target, 'hex'), ' ' ORDER BY target), 'UTF8')), 'hex') AS v
                    FROM mutes GROUP BY muter, source_kind) m",
    },
    FromEvents {
        name: "relay_lists",
        old: "SELECT m.pubkey AS k, m.source || ' ' || m.oversized || ' ' || encode(sha256(convert_to(
                  coalesce((SELECT string_agg(concat_ws(' ', url, read, write), E'\\n'
                                              ORDER BY url COLLATE \"C\")
                            FROM relay_lists l WHERE l.pubkey = m.pubkey), ''), 'UTF8')), 'hex'),
                  (SELECT min(h.event_id) FROM replaceable_heads h WHERE h.pubkey = m.pubkey
                      AND h.kind = CASE m.source WHEN 'nip65' THEN 10002 ELSE 3 END)
              FROM relay_list_meta m",
        new: "SELECT encode(m.pubkey, 'hex') AS k,
                  m.source || ' ' || m.oversized || ' ' || encode(sha256(convert_to(
                  coalesce((SELECT string_agg(concat_ws(' ', url, read, write), E'\\n'
                                              ORDER BY url COLLATE \"C\")
                            FROM relay_lists l WHERE l.pubkey = m.pubkey), ''), 'UTF8')), 'hex'),
                  (SELECT encode(h.event_id, 'hex') FROM replaceable_heads h
                   WHERE h.pubkey = m.pubkey
                      AND h.kind = CASE m.source WHEN 'nip65' THEN 10002 ELSE 3 END LIMIT 1)
              FROM relay_list_meta m",
    },
];

/// The rows that the program of today reads from an event, as [`FROM_EVENTS`] writes them.
struct Read {
    created: i64,
    rows: Vec<(&'static str, String, String)>,
}

impl Read {
    fn new(ev: &RawEvent) -> Self {
        let (who, id, at) = (&ev.pubkey, &ev.id, ev.created_at);
        let mut rows = Vec::new();
        let list = |mut keys: Vec<String>| {
            keys.sort_unstable();
            keys.dedup();
            (!keys.is_empty()).then(|| digest(&keys.join(" ")))
        };
        let relays = |source: &str| {
            let (entries, oversized) = wot::relay_list_of(ev);
            let mut lines: Vec<(String, bool, bool)> = (entries.into_iter())
                .map(|e| (clean(&e.url).into_owned(), e.read, e.write))
                .collect();
            lines.sort_unstable();
            let flag = |b: bool| if b { "t" } else { "f" };
            let text: Vec<String> = (lines.iter())
                .map(|(url, r, w)| format!("{url} {} {}", flag(*r), flag(*w)))
                .collect();
            let v = format!("{source} {oversized} {}", digest(&text.join("\n")));
            (!lines.is_empty() || source == "nip65").then_some(v)
        };
        let d = match ev.kind {
            KIND_KIND_MUTE_SET => ev.tag("d").and_then(|t| t.get(1)).map(|d| clean(d.trim())),
            _ => None,
        };
        let d = d.unwrap_or_default();
        if matches!(ev.kind, 0 | 3 | 10_000 | 10_002 | KIND_KIND_MUTE_SET) {
            let key = format!("{who} {} {d}", ev.kind);
            rows.push(("replaceable_heads", key, format!("{id} {at}")));
        }
        match ev.kind {
            0 => {
                let name = wot::profile_name(ev).unwrap_or_default();
                rows.push((
                    "profiles",
                    who.clone(),
                    format!("{at} {}", digest(&clean(&name))),
                ));
            }
            3 => {
                rows.extend(list(wot::follows_of(ev)).map(|v| ("follows", who.clone(), v)));
                rows.extend(relays("kind3_content").map(|v| ("relay_lists", who.clone(), v)));
            }
            10_000 | KIND_KIND_MUTE_SET => {
                let key = format!("{who} {}", ev.kind);
                rows.extend(list(wot::mutes_of(ev)).map(|v| ("mutes", key, v)));
            }
            10_002 => rows.extend(relays("nip65").map(|v| ("relay_lists", who.clone(), v))),
            1984 => {
                if let Some((target, why)) = wot::report_of(ev) {
                    let v = format!("{who} {target} {at} {}", digest(&clean(&why)));
                    rows.push(("reports", id.clone(), v));
                }
            }
            1111 | 2004 => {
                if let Some(c) = magnetar_core::nip35::parse_comment(ev) {
                    let v = format!(
                        "{who} {at} {} {} {}",
                        ev.kind,
                        c.torrent_event_id,
                        digest(&clean(&c.content))
                    );
                    rows.push(("comments", id.clone(), v));
                }
            }
            _ => {
                if let Ok(t) = magnetar_core::nip35::parse_torrent(ev) {
                    let v = format!("{} {}", t.category.as_str(), t.infohash);
                    rows.push((LISTINGS, id.clone(), v));
                }
            }
        }
        Self { created: at, rows }
    }

    /// Key and text of its row in this table.
    fn of(&self, table: &str) -> Option<(&str, &str)> {
        let row = self.rows.iter().find(|(t, ..)| *t == table)?;
        Some((&row.1, &row.2))
    }
}

// ---------------------------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------------------------

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{:<28} {:>12} {:>12}", "Table", "old", "new")?;
        for t in &self.tables {
            writeln!(f, "{:<28} {:>12} {:>12}", t.name, t.old, t.new)?;
            for (why, n) in &t.explained {
                writeln!(f, "    {n:>8}  {why}")?;
            }
            if t.unexplained > 0 {
                writeln!(f, "    {:>8}  NOT EXPLAINED", t.unexplained)?;
            }
            for e in &t.examples {
                writeln!(f, "              {e}")?;
            }
        }
        for (title, groups) in [
            ("Dicts by category", &self.categories),
            ("Listings by category", &self.listed_categories),
            ("Torrents by source", &self.sources),
            ("Dicts by route", &self.routes),
        ] {
            writeln!(
                f,
                "\n{title:<28} {:>12} {:>12} {:>9} {:>9} {:>9}",
                "old", "new", "left out", "moved", "added"
            )?;
            for (name, b) in groups {
                writeln!(
                    f,
                    "{name:<28} {:>12} {:>12} {:>9} {:>9} {:>9}",
                    b.old, b.new, b.left_out, b.moved, b.added
                )?;
            }
        }
        writeln!(
            f,
            "\nHidden as adult before, not any more: {}\nNot hidden as adult before, hidden now: {}",
            self.no_longer_adult, self.newly_adult
        )?;
        let s = &self.sample;
        writeln!(
            f,
            "\nRandom torrents compared field by field: {}, with {} listings; different: {}",
            s.torrents, s.listings, s.different
        )?;
        for e in &s.examples {
            writeln!(f, "    {e}")?;
        }
        writeln!(f, "\nMust be 0 in the new database:")?;
        for (rule, n) in &self.broken {
            writeln!(f, "    {n:>8}  {rule}")?;
        }
        writeln!(
            f,
            "\nBlocked for the listing of one publisher, and still there by the clean one of another: {}",
            self.blocked_but_listed
        )?;
        writeln!(f, "\nLeft behind on purpose (about how many rows):")?;
        for (table, n) in &self.not_copied {
            writeln!(f, "    {n:>12}  {table}")?;
        }
        if self.unexplained == 0 {
            writeln!(f, "\nEvery difference is explained.")?;
        } else {
            writeln!(f, "\n{} differences are NOT explained.", self.unexplained)?;
        }
        write!(f, "{}", self.promise)
    }
}
