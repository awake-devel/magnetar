//! The [`Source`] of the search index: documents by torrent id, and the queue `search_changes`
//! (rule 28).
//!
//! **The two marks.** `search_intent` is written before a Tantivy commit, with a synchronous
//! commit: that flushes every transaction the documents were read from, so the index is never
//! ahead of a database that lost its last second. `search_applied` is written after it, with the
//! delete from the queue. Only `search_applied` is compared with the index at start. An intent above
//! it is a crash in between: the changes are still queued and are applied again.
//!
//! **Seed counts.** A document holds `liveness.indexed_peers`, which the seed check moves only when
//! the count changes enough to matter to filters and sorts (`peers_moved()`). What a page shows is
//! read from `liveness` for its hits.
//!
//! The indexer's reads and writes go to the `crawl` pool, those of a search to the `user` pool.

use std::collections::HashMap;

use magnetar_core::enrich::MIN_DISPLAY_CONFIDENCE;
use magnetar_core::enrich::ids::MediaRef;
use magnetar_core::error::Result;
use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::model::{Category, Origin};
use magnetar_core::release::ReleaseAttrs;
use sqlx::FromRow;
use sqlx::types::Json;

use super::pools::{Pools, commit_durably, repeat_on_deadlock};
use super::types::{Imdb, Ts, category};
use super::{stats, user};
use crate::db::errors::{db, db_passing};
use crate::search_index::schema::{DESCRIPTION_CHARS, DocMedia, FILES_CHARS, IndexDoc, TRUSTED};
use crate::search_index::source::{Blocked, Source, WalkPage};
use crate::search_index::{IndexHit, MATCHED_FILE_PATHS, check_acked};

/// Hot path `feed_intent` of the schema.
const INTENT: &str = "UPDATE app_state SET num = greatest(num, $1), updated_at = now() \
                      WHERE key = 'search_intent'";

/// Hot path `feed_ack` of the schema.
const ACK: &str = "WITH gone AS (
    DELETE FROM search_changes WHERE id = ANY ($1) RETURNING id
), mark AS (
    UPDATE app_state SET num = greatest(num, (SELECT max(x) FROM unnest($1) x)), updated_at = now()
    WHERE key = 'search_applied'
)
SELECT count(*) FROM gone";

/// The new database as the index sees it.
#[derive(Clone, Debug)]
pub struct Feed {
    pools: Pools,
}

#[derive(FromRow)]
struct TorrentRow {
    id: i64,
    infohash: InfoHash,
    first_seen_at: Ts,
    /// None without a dict, as `category`, `total_size` and `file_count`.
    title: Option<String>,
    category: Option<String>,
    total_size: Option<i64>,
    file_count: Option<i32>,
    attrs: Option<Json<ReleaseAttrs>>,
}

#[derive(FromRow)]
struct ListingRow {
    torrent_id: i64,
    event_id: Option<Key32>,
    publisher: Option<Key32>,
    created_unix: i64,
    trust: i16,
    title: String,
    description: String,
    category: String,
    category_path: Vec<String>,
    total_size: Option<i64>,
    file_count: i32,
    files_variant: Option<i16>,
    pow_bits: i16,
    source_url: Option<String>,
    trusted: bool,
}

#[derive(FromRow)]
struct MediaRow {
    torrent_id: i64,
    id: i64,
    kind: String,
    title: String,
    year: Option<i32>,
    rating: Option<f32>,
    genres: Vec<String>,
}

#[derive(FromRow)]
struct SeedsRow {
    torrent_id: i64,
    seeders: Option<i32>,
    leechers: Option<i32>,
    dht_peers_est: Option<i32>,
    fresh_until: Option<Ts>,
}

fn count(n: i32) -> u32 {
    u32::try_from(n).unwrap_or(0)
}

/// The document of `t`, whose listings by publishers that are not blocked come best first. None
/// when there is nothing to show: no dict and no such listing. The best listing names the torrent;
/// without one the dict does, and the document has no event, publisher or trust (D51).
fn document(t: TorrentRow, listings: Vec<ListingRow>) -> Option<IndexDoc> {
    let origin = Origin::from_sources(!listings.is_empty(), t.title.is_some());
    // D52: a dict classified `porn` makes the document adult, whatever the listing says.
    let dht_adult = t.category.as_deref() == Some(Category::Porn.as_str());
    let mut listings = listings.into_iter();
    let mut doc = match (listings.next(), &t.title) {
        (Some(l), _) => IndexDoc {
            infohash: t.infohash.to_string(),
            torrent_id: t.id,
            // A listing without files shows those of the dict.
            files_variant: l.files_variant.or(t.title.is_some().then_some(0)),
            event_id: l.event_id.map(|k| k.to_string()).unwrap_or_default(),
            pubkey: l.publisher.map(|k| k.to_string()).unwrap_or_default(),
            publishers: l.publisher.iter().map(Key32::to_string).collect(),
            publisher_trust: vec![publisher_trust(&l)],
            titles: vec![l.title],
            files_text: String::new(),
            description: l.description,
            category: category(&l.category),
            category_path: l.category_path,
            created_at: l.created_unix,
            total_size: l.total_size.and_then(|s| u64::try_from(s).ok()),
            file_count: count(l.file_count),
            trust: l.trust.clamp(0, 100) as u8,
            pow_bits: l.pow_bits.clamp(0, 255) as u8,
            source_url: l.source_url,
            best_peers: None,
            media: None,
            attrs: t.attrs.map(|a| a.0),
            dht_adult,
            origin,
            probe_tags: Vec::new(),
        },
        (None, Some(title)) => IndexDoc {
            infohash: t.infohash.to_string(),
            torrent_id: t.id,
            files_variant: Some(0),
            event_id: String::new(),
            pubkey: String::new(),
            publishers: Vec::new(),
            publisher_trust: Vec::new(),
            titles: vec![title.clone()],
            files_text: String::new(),
            description: String::new(),
            category: t.category.as_deref().map_or(Category::Other, category),
            category_path: Vec::new(),
            created_at: t.first_seen_at.0,
            total_size: t.total_size.and_then(|s| u64::try_from(s).ok()),
            file_count: t.file_count.map_or(0, count),
            trust: 0,
            pow_bits: 0,
            source_url: None,
            best_peers: None,
            media: None,
            attrs: t.attrs.map(|a| a.0),
            dht_adult,
            origin,
            probe_tags: Vec::new(),
        },
        (None, None) => return None,
    };
    for l in listings {
        // They come by trust, so a publisher's first one holds its best trust.
        let trust = publisher_trust(&l);
        if let Some(p) = l.publisher.map(|p| p.to_string())
            && !doc.publishers.contains(&p)
        {
            doc.publishers.push(p);
            doc.publisher_trust.push(trust);
        }
        if !doc.titles.contains(&l.title) {
            doc.titles.push(l.title);
        }
    }
    if let Some(title) = t.title
        && !doc.titles.contains(&title)
    {
        doc.titles.push(title);
    }
    Some(doc)
}

fn publisher_trust(l: &ListingRow) -> i64 {
    if l.trusted {
        TRUSTED
    } else {
        i64::from(l.trust)
    }
}

impl Feed {
    pub fn new(pools: Pools) -> Self {
        Self { pools }
    }

    /// One query per table, and one round for the file lists, which depend on the best listing.
    async fn documents(&self, ids: &[i64]) -> sqlx::Result<Vec<IndexDoc>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let pool = &self.pools.crawl;
        let torrents: Vec<TorrentRow> = sqlx::query_as(
            "SELECT id, infohash, first_seen_at, title, category, total_size, file_count, attrs
             FROM torrents WHERE id = ANY($1) ORDER BY id",
        )
        .bind(ids)
        .fetch_all(pool)
        .await?;
        // Blocked publishers are left out entirely (D43). The order is that of `torrent_rows`.
        let rows: Vec<ListingRow> = sqlx::query_as(
            "SELECT l.torrent_id, l.event_id, l.publisher, l.created_unix, l.trust, l.title,
                    left(l.description, $2) AS description, l.category, l.category_path,
                    l.total_size, l.file_count, l.files_variant, l.pow_bits, l.source_url,
                    coalesce(o.action = 'trust', false) AS trusted
             FROM listings l LEFT JOIN local_overrides o ON o.pubkey = l.publisher
             WHERE l.torrent_id = ANY($1) AND o.action IS DISTINCT FROM 'block'
             ORDER BY l.torrent_id, l.trust DESC, l.created_unix, l.id",
        )
        .bind(ids)
        .bind(DESCRIPTION_CHARS)
        .fetch_all(pool)
        .await?;
        let mut listings: HashMap<i64, Vec<ListingRow>> = HashMap::new();
        for l in rows {
            listings.entry(l.torrent_id).or_default().push(l);
        }
        let mut docs: Vec<IndexDoc> = torrents
            .into_iter()
            .filter_map(|t| {
                let of = listings.remove(&t.id).unwrap_or_default();
                document(t, of)
            })
            .collect();

        let (with, variants): (Vec<i64>, Vec<i16>) = docs
            .iter()
            .filter_map(|d| Some(d.torrent_id).zip(d.files_variant))
            .unzip();
        let files: Vec<(i64, String)> = sqlx::query_as(
            "SELECT f.torrent_id, left(f.paths, $3)
             FROM unnest($1::bigint[], $2::smallint[]) AS d (torrent_id, variant)
             JOIN torrent_files f USING (torrent_id, variant)",
        )
        .bind(with)
        .bind(variants)
        .bind(FILES_CHARS)
        .fetch_all(pool)
        .await?;
        let peers: Vec<(i64, i32)> = sqlx::query_as(
            "SELECT torrent_id, indexed_peers FROM liveness
             WHERE torrent_id = ANY($1) AND indexed_peers IS NOT NULL",
        )
        .bind(ids)
        .fetch_all(pool)
        .await?;
        let media: Vec<MediaRow> = sqlx::query_as(
            "SELECT tm.torrent_id, m.id, m.kind, m.title, m.year, m.rating, m.genres
             FROM torrent_media tm JOIN media m ON m.id = tm.media_id
             WHERE tm.torrent_id = ANY($1) AND tm.confidence >= $2",
        )
        .bind(ids)
        .bind(MIN_DISPLAY_CONFIDENCE)
        .fetch_all(pool)
        .await?;
        let tags: Vec<(i64, Vec<String>)> =
            sqlx::query_as("SELECT torrent_id, tags FROM probes WHERE torrent_id = ANY($1)")
                .bind(ids)
                .fetch_all(pool)
                .await?;
        let mut files: HashMap<i64, String> = files.into_iter().collect();
        let mut tags: HashMap<i64, Vec<String>> = tags.into_iter().collect();
        let peers: HashMap<i64, i32> = peers.into_iter().collect();
        let mut media: HashMap<i64, MediaRow> =
            media.into_iter().map(|m| (m.torrent_id, m)).collect();
        for d in &mut docs {
            let id = d.torrent_id;
            match files.remove(&id) {
                Some(paths) => d.files_text = paths,
                None => d.files_variant = None,
            }
            d.best_peers = peers.get(&id).copied().map(count);
            d.probe_tags = tags.remove(&id).unwrap_or_default();
            d.media = media.remove(&id).and_then(|m| {
                Some(DocMedia {
                    id: m.id,
                    kind: m.kind.parse().ok()?,
                    title: m.title,
                    year: m.year,
                    rating: m.rating,
                    genres: m.genres,
                })
            });
        }
        Ok(docs)
    }

    /// The counts of the last seed check. A torrent deleted since the last index commit has none.
    async fn seeds(&self, hits: &mut [IndexHit], now: i64) -> sqlx::Result<()> {
        let ids: Vec<i64> = hits.iter().map(|h| h.torrent_id).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let rows: Vec<SeedsRow> = sqlx::query_as(
            "SELECT torrent_id, seeders, leechers, dht_peers_est, fresh_until FROM liveness
             WHERE torrent_id = ANY($1)",
        )
        .bind(ids)
        .fetch_all(&self.pools.user)
        .await?;
        let rows: HashMap<i64, SeedsRow> = rows.into_iter().map(|r| (r.torrent_id, r)).collect();
        for h in hits {
            let r = rows.get(&h.torrent_id);
            let s = &mut h.summary;
            s.seeders = r.and_then(|r| r.seeders).map(count);
            s.leechers = r.and_then(|r| r.leechers).map(count);
            // None is below every count, so this is None only when neither is known.
            s.best_peers = r.and_then(|r| r.seeders.max(r.dht_peers_est)).map(count);
            let fresh = r.and_then(|r| r.fresh_until).is_some_and(|t| t.0 > now);
            // An old answer says nothing about today (D17).
            s.dead = s.best_peers.filter(|_| fresh).map(|n| n == 0);
        }
        Ok(())
    }

    async fn paths(&self, hits: &mut [IndexHit]) -> sqlx::Result<()> {
        let (ids, variants): (Vec<i64>, Vec<i16>) = hits
            .iter()
            .filter(|h| h.file_matched)
            .filter_map(|h| Some(h.torrent_id).zip(h.files_variant))
            .unzip();
        if ids.is_empty() {
            return Ok(());
        }
        let rows: Vec<(i64, Vec<String>)> = sqlx::query_as(
            r"SELECT f.torrent_id, (string_to_array(f.paths, E'\n'))[1:$3]
              FROM unnest($1::bigint[], $2::smallint[]) AS h (torrent_id, variant)
              JOIN torrent_files f USING (torrent_id, variant)",
        )
        .bind(ids)
        .bind(variants)
        .bind(MATCHED_FILE_PATHS)
        .fetch_all(&self.pools.user)
        .await?;
        let mut rows: HashMap<i64, Vec<String>> = rows.into_iter().collect();
        for h in hits.iter_mut().filter(|h| h.file_matched) {
            if let Some(paths) = rows.remove(&h.torrent_id) {
                h.paths = paths;
            }
        }
        Ok(())
    }

    /// Queued changes and the age of the oldest one in seconds, for `/api/v1/stats`.
    pub async fn backlog(&self) -> sqlx::Result<(u64, Option<i64>)> {
        let (n, age): (i64, Option<i64>) = sqlx::query_as(
            "SELECT count(*), greatest(0, extract(epoch FROM now() - min(queued_at)))::bigint
             FROM search_changes",
        )
        .fetch_one(&self.pools.user)
        .await?;
        // greatest() ignores the null of an empty queue.
        Ok((u64::try_from(n).unwrap_or(0), age.filter(|_| n > 0)))
    }

    async fn write_intent(&self, applied: i64) -> sqlx::Result<()> {
        let mut tx = self.pools.crawl.begin().await?;
        commit_durably(&mut tx).await?;
        let r = sqlx::query(INTENT).bind(applied).execute(&mut *tx).await?;
        if r.rows_affected() != 1 {
            // Without a write there is no commit record, and nothing would be flushed.
            return Err(sqlx::Error::RowNotFound);
        }
        tx.commit().await
    }
}

impl Source for Feed {
    async fn database_id(&self) -> Result<String> {
        user::database_id(&self.pools.crawl).await.map_err(db)
    }

    async fn log_position(&self) -> Result<(i64, i64)> {
        sqlx::query_as(
            "SELECT coalesce((SELECT num FROM app_state WHERE key = 'search_applied'), 0),
                    (SELECT CASE WHEN is_called THEN last_value ELSE 0 END
                     FROM search_changes_id_seq)",
        )
        .fetch_one(&self.pools.crawl)
        .await
        .map_err(db_passing)
    }

    /// The counter with the increments that are not folded yet.
    async fn count(&self) -> Result<u64> {
        let n = stats::torrent_count(&self.pools.crawl)
            .await
            .map_err(db_passing)?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// By id, the order in which we stored them: it never changes. A smaller id that commits after
    /// the walk went past it is in the queue.
    async fn newest_after(&self, cursor: &str, limit: i64) -> Result<WalkPage> {
        let ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM torrents WHERE id < $1 ORDER BY id DESC LIMIT $2")
                .bind(cursor.parse().unwrap_or(i64::MAX))
                .bind(limit)
                .fetch_all(&self.pools.crawl)
                .await
                .map_err(db_passing)?;
        Ok(WalkPage {
            cursor: ids.last().map(i64::to_string),
            ids,
        })
    }

    async fn load(&self, ids: &[i64]) -> Result<Vec<IndexDoc>> {
        self.documents(ids).await.map_err(db_passing)
    }

    async fn pending(&self, limit: i64, newest: bool) -> Result<(Vec<i64>, Vec<i64>)> {
        let sql = if newest {
            "SELECT id, torrent_id FROM search_changes ORDER BY id DESC LIMIT $1"
        } else {
            "SELECT id, torrent_id FROM search_changes ORDER BY id LIMIT $1"
        };
        let rows: Vec<(i64, i64)> = sqlx::query_as(sql)
            .bind(limit)
            .fetch_all(&self.pools.crawl)
            .await
            .map_err(db_passing)?;
        let (log, mut torrents): (Vec<i64>, Vec<i64>) = rows.into_iter().unzip();
        torrents.sort_unstable();
        torrents.dedup();
        Ok((log, torrents))
    }

    async fn has_pending(&self, n: i64) -> Result<bool> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM search_changes OFFSET $1 LIMIT 1)")
            .bind(n - 1)
            .fetch_one(&self.pools.crawl)
            .await
            .map_err(db_passing)
    }

    async fn intent(&self, applied: i64) -> Result<()> {
        self.write_intent(applied).await.map_err(db_passing)
    }

    async fn ack(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let gone: i64 = repeat_on_deadlock(|| async {
            sqlx::query_scalar(ACK)
                .bind(ids)
                .fetch_one(&self.pools.crawl)
                .await
        })
        .await
        .map_err(db_passing)?;
        check_acked(ids.len(), u64::try_from(gone).unwrap_or(0));
        Ok(())
    }

    /// Whoever blocked them: an index that missed changes may still show the name that was the
    /// reason, also where a listing keeps the torrent. It comes back with the new index.
    async fn blocked(&self) -> Result<Blocked> {
        let hashes: Vec<InfoHash> = sqlx::query_scalar("SELECT infohash FROM blocked_infohashes")
            .fetch_all(&self.pools.crawl)
            .await
            .map_err(db)?;
        let keys: Vec<Key32> =
            sqlx::query_scalar("SELECT pubkey FROM local_overrides WHERE action = 'block'")
                .fetch_all(&self.pools.crawl)
                .await
                .map_err(db)?;
        Ok(Blocked {
            infohashes: hashes.iter().map(InfoHash::to_string).collect(),
            pubkeys: keys.iter().map(Key32::to_string).collect(),
        })
    }

    async fn resolve_media(&self, r: &MediaRef) -> Result<Option<i64>> {
        let (sql, id) = match r {
            MediaRef::Media(id) => return Ok(Some(*id)),
            MediaRef::Imdb(tt) => (
                "SELECT id FROM media WHERE imdb = $1",
                Imdb::parse(tt).map(Imdb::get),
            ),
            MediaRef::TmdbMovie(n) => (
                "SELECT id FROM media WHERE tmdb_movie = $1",
                i32::try_from(*n).ok(),
            ),
            MediaRef::TmdbTv(n) => (
                "SELECT id FROM media WHERE tmdb_tv = $1",
                i32::try_from(*n).ok(),
            ),
            MediaRef::Tvdb(n) => (
                "SELECT id FROM media WHERE tvdb = $1",
                i32::try_from(*n).ok(),
            ),
            MediaRef::Mal(n) => (
                "SELECT id FROM media WHERE mal = $1",
                i32::try_from(*n).ok(),
            ),
            MediaRef::Anilist(n) => (
                "SELECT id FROM media WHERE anilist = $1",
                i32::try_from(*n).ok(),
            ),
            MediaRef::Anidb(n) => (
                "SELECT id FROM media WHERE anidb = $1",
                i32::try_from(*n).ok(),
            ),
        };
        // An id that does not fit the column is no title we know.
        let Some(id) = id else { return Ok(None) };
        sqlx::query_scalar(sql)
            .bind(id)
            .fetch_optional(&self.pools.user)
            .await
            .map_err(db)
    }

    async fn hydrate(&self, hits: &mut [IndexHit], now: i64) -> Result<()> {
        self.seeds(hits, now).await.map_err(db)?;
        self.paths(hits).await.map_err(db)
    }
}
