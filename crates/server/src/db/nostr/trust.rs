//! Scores of the publishers (READ-5, TRU-1).
//!
//! `listings.trust` is the score of the publisher plus the event's own proof of work. A new score is
//! stored first ([`put_trust`]), then written to the listings where it changes something, 5,000 per
//! transaction. `trust_cache.listings_done` says whether that is finished; [`finish`] goes on with
//! what a stop left behind.
//!
//! **No listing keeps an old score.** A transaction that adds listings takes [`share_scores`] before
//! it reads the score, and holds it until its commit; a new score takes the same lock alone. So a
//! listing with the old score is there when the walk over the listings starts, and a listing added
//! during the walk has the new one.

use std::collections::BTreeSet;

use magnetar_core::hash::Key32;
use magnetar_core::ingest::ACCEPTED_KINDS;
use magnetar_core::model::{PublisherStats, TrustFactor, TrustScore};
use magnetar_core::trust::event_trust;
use sqlx::types::Json;
use sqlx::{FromRow, PgConnection, PgPool};

use super::super::pools::repeat_on_deadlock;
use super::super::types::Ts;

/// Listings per transaction.
const PAGE: i64 = 5000;
/// First key of the advisory locks on scores ("mgts"); the second is the bucket of the publisher.
const SCORES_LOCK: i32 = 0x6d67_7473;
/// Few enough that a page with hundreds of publishers does not fill the lock table of Postgres.
const BUCKETS: u8 = 64;

fn bucket(publisher: &Key32) -> i32 {
    i32::from(publisher.0[0] % BUCKETS)
}

/// Hold the scores of these publishers still until the commit. Read them in a later statement.
pub(super) async fn share_scores(
    conn: &mut PgConnection,
    publishers: impl Iterator<Item = &Key32>,
) -> sqlx::Result<()> {
    let buckets: BTreeSet<i32> = publishers.map(bucket).collect();
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1, b) FROM unnest($2) AS b")
        .bind(SCORES_LOCK)
        .bind(Vec::from_iter(buckets))
        .execute(conn)
        .await?;
    Ok(())
}

/// Trust of an event for each number of proof-of-work bits.
pub(super) struct Scale([u8; 256]);

impl Scale {
    pub(super) fn new(score: i16, factors: &[TrustFactor]) -> Self {
        let score = TrustScore {
            pubkey: String::new(),
            score: score.clamp(0, 100) as u8,
            factors: factors.to_vec(),
            root: None,
            computed_at: 0,
            graph_version: 0,
        };
        Self(std::array::from_fn(|bits| event_trust(&score, bits as u8)))
    }

    /// For a publisher without a score.
    pub(super) fn unknown() -> Self {
        Self::new(0, &[])
    }

    pub(super) fn trust(&self, pow_bits: u8) -> i16 {
        i16::from(self.0[usize::from(pow_bits)])
    }
}

/// READ-5: one pass over an index of the publisher's listings, and single rows. No index has the first
/// event of an account over all kinds, so one is read per kind ($2).
pub const PUBLISHER_STATS: &str = r#"
SELECT (SELECT min(f.created_unix) FROM unnest($2) AS k(kind) CROSS JOIN LATERAL (
            SELECT created_unix FROM events e WHERE e.pubkey = $1 AND e.kind = k.kind
            ORDER BY created_unix LIMIT 1) f) AS first_seen,
       w.torrents, w.peak,
       EXISTS (SELECT 1 FROM profiles WHERE pubkey = $1) AS has_profile,
       EXISTS (SELECT 1 FROM relay_list_meta WHERE pubkey = $1 AND source = 'nip65')
           AS has_relay_list,
       EXISTS (SELECT 1 FROM listings WHERE publisher = $1 AND source_url IS NOT NULL)
           AS is_bridge
FROM (SELECT count(*) AS torrents, coalesce(max(in_hour), 0) AS peak FROM (
          SELECT count(*) OVER (ORDER BY created_unix
              RANGE BETWEEN CURRENT ROW AND 3599 FOLLOWING) AS in_hour
          FROM listings WHERE publisher = $1) h) w
"#;

/// What the score is computed from, for one publisher. `wot_comments` is left 0.
pub async fn publisher_stats(pool: &PgPool, publisher: &Key32) -> sqlx::Result<PublisherStats> {
    #[derive(FromRow)]
    struct Row {
        first_seen: Option<i64>,
        torrents: i64,
        peak: i64,
        has_profile: bool,
        has_relay_list: bool,
        is_bridge: bool,
    }
    let r: Row = sqlx::query_as(PUBLISHER_STATS)
        .bind(publisher)
        .bind(Vec::from_iter(ACCEPTED_KINDS.iter().map(|k| i32::from(*k))))
        .fetch_one(pool)
        .await?;
    Ok(PublisherStats {
        first_seen: r.first_seen,
        torrent_count: r.torrents.unsigned_abs(),
        has_profile: r.has_profile,
        has_relay_list: r.has_relay_list,
        max_per_hour: u32::try_from(r.peak).unwrap_or(u32::MAX),
        is_bridge: r.is_bridge,
        wot_comments: 0,
    })
}

pub async fn get_trust(pool: &PgPool, pubkey: &Key32) -> sqlx::Result<Option<TrustScore>> {
    #[derive(FromRow)]
    struct Row {
        score: i16,
        factors: Json<Vec<TrustFactor>>,
        root: Option<Key32>,
        computed_at: Ts,
        graph_version: i64,
    }
    let row: Option<Row> = sqlx::query_as(
        "SELECT score, factors, root, computed_at, graph_version FROM trust_cache
         WHERE pubkey = $1",
    )
    .bind(pubkey)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| TrustScore {
        pubkey: pubkey.to_string(),
        score: r.score.clamp(0, 100) as u8,
        factors: r.factors.0,
        root: r.root.map(|k| k.to_string()),
        computed_at: r.computed_at.0,
        graph_version: r.graph_version,
    }))
}

/// Store a score, and bring the listings of the publisher up to it. A score that changes no listing
/// (the same as before, mostly) does not read them.
pub async fn put_trust(pool: &PgPool, publisher: &Key32, s: &TrustScore) -> sqlx::Result<()> {
    let score = i16::from(s.score.min(100));
    let new = Scale::new(score, &s.factors);
    let root: Option<Key32> = s.root.as_deref().and_then(|r| r.parse().ok());
    let done = repeat_on_deadlock(|| async {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
            .bind(SCORES_LOCK)
            .bind(bucket(publisher))
            .execute(&mut *tx)
            .await?;
        let old: Option<(i16, Json<Vec<TrustFactor>>, bool)> = sqlx::query_as(
            "SELECT score, factors, listings_done FROM trust_cache WHERE pubkey = $1 FOR UPDATE",
        )
        .bind(publisher)
        .fetch_optional(&mut *tx)
        .await?;
        // Without a row, the listings have the trust of an unknown publisher.
        let (was, was_done) = old.map_or((Scale::unknown(), true), |(score, f, done)| {
            (Scale::new(score, &f.0), done)
        });
        let done = was_done && was.0 == new.0;
        sqlx::query(
            "INSERT INTO trust_cache (pubkey, root, score, factors, computed_at, graph_version,
                 listings_done)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (pubkey) DO UPDATE SET root = EXCLUDED.root, score = EXCLUDED.score,
                 factors = EXCLUDED.factors, computed_at = EXCLUDED.computed_at,
                 graph_version = EXCLUDED.graph_version, listings_done = EXCLUDED.listings_done",
        )
        .bind(publisher)
        .bind(root)
        .bind(score)
        .bind(Json(&s.factors))
        .bind(Ts(s.computed_at))
        .bind(s.graph_version)
        .bind(done)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done)
    })
    .await?;
    if !done {
        spread(pool, publisher).await?;
    }
    Ok(())
}

/// Bring the listings up to every score that a stop left half written. For the start and for every
/// round of the trust loop. Returns the number of listings written.
pub async fn finish(pool: &PgPool) -> sqlx::Result<u64> {
    let left: Vec<Key32> =
        sqlx::query_scalar("SELECT pubkey FROM trust_cache WHERE NOT listings_done ORDER BY 1")
            .fetch_all(pool)
            .await?;
    let mut written = 0;
    for publisher in &left {
        written += spread(pool, publisher).await?;
    }
    Ok(written)
}

/// Where the walk over the listings of a publisher is.
struct Place {
    /// `xmin` of the score that is being written.
    stamp: String,
    /// (created_unix, id) of the last listing read.
    after: (i64, i64),
}

/// Write the score of a publisher to its listings, page by page. A new score stored meanwhile starts
/// it again.
async fn spread(pool: &PgPool, publisher: &Key32) -> sqlx::Result<u64> {
    let mut place = None;
    let mut written = 0;
    loop {
        let (next, n) = repeat_on_deadlock(|| spread_page(pool, publisher, place.as_ref())).await?;
        written += n;
        if next.is_none() {
            return Ok(written);
        }
        place = next;
    }
}

/// One transaction of [`spread`]. No next place: every listing has its trust.
async fn spread_page(
    pool: &PgPool,
    publisher: &Key32,
    place: Option<&Place>,
) -> sqlx::Result<(Option<Place>, u64)> {
    let mut tx = pool.begin().await?;
    // The row is locked: the score cannot change under the page, and two walks take turns.
    let row: Option<(i16, Json<Vec<TrustFactor>>, String)> = sqlx::query_as(
        "SELECT score, factors, xmin::text FROM trust_cache WHERE pubkey = $1 AND NOT listings_done
         FOR UPDATE",
    )
    .bind(publisher)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((score, factors, stamp)) = row else {
        return Ok((None, 0));
    };
    let after = (place.filter(|p| p.stamp == stamp)).map_or((-1, 0), |p| p.after);
    let scale = Scale::new(score, &factors.0);
    let bits = 0..=u8::MAX;
    let (read, written, created, id): (i64, i64, Option<i64>, Option<i64>) =
        sqlx::query_as(TRUST_PAGE)
            .bind(publisher)
            .bind(after.0)
            .bind(after.1)
            .bind(Vec::from_iter(bits.clone().map(i16::from)))
            .bind(Vec::from_iter(bits.map(|b| scale.trust(b))))
            .bind(PAGE)
            .fetch_one(&mut *tx)
            .await?;
    let next = created
        .zip(id)
        .filter(|_| read == PAGE)
        .map(|after| Place { stamp, after });
    if next.is_none() {
        sqlx::query("UPDATE trust_cache SET listings_done = true WHERE pubkey = $1")
            .bind(publisher)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok((next, written.unsigned_abs()))
}

/// Statement `trust_page` of the schema's hot paths, with one more step (`todo`): what has its trust
/// already is left out before the join, which may read the whole table. A page without a change only reads
/// itself. Under the lock the trust is compared again.
const TRUST_PAGE: &str = r#"
WITH page AS MATERIALIZED (
    SELECT id, created_unix, pow_bits, trust FROM listings
    WHERE publisher = $1 AND (created_unix, id) > ($2, $3) ORDER BY created_unix, id LIMIT $6
), todo AS MATERIALIZED (
    SELECT p.id, m.trust FROM page p
    JOIN unnest($4, $5) AS m(bits, trust) ON m.bits = p.pow_bits AND m.trust <> p.trust
), k AS MATERIALIZED (
    SELECT l.id, d.trust FROM todo d JOIN listings l ON l.id = d.id
    WHERE l.trust <> d.trust ORDER BY l.id FOR UPDATE OF l
), up AS (
    UPDATE listings l SET trust = k.trust FROM k WHERE l.id = k.id RETURNING 1
)
SELECT (SELECT count(*) FROM page) AS read, (SELECT count(*) FROM up) AS written, z.created_unix, z.id
FROM (SELECT 1) one LEFT JOIN LATERAL (
    SELECT created_unix, id FROM page ORDER BY created_unix DESC, id DESC LIMIT 1) z ON true
"#;
