//! One torrent for the API: what publishers and the DHT say about it.

use std::collections::HashSet;

use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::magnet::build_magnet;
use magnetar_core::model::{
    Category, Comment, DhtInfo, EventRef, Liveness, MediaInfo, Origin, ProbeInfo, TorrentDetail,
    TorrentSummary, TrustFactor, TrustScore, npub,
};
use magnetar_core::release::ReleaseAttrs;
use sqlx::types::Json;
use sqlx::{FromRow, PgPool};

use super::super::files;
use super::super::types::{Ts, category};
use super::trust::get_trust;
use crate::db::liveness::dead;

/// [`torrent_detail`], without what other modules store about the torrent.
#[derive(Clone, Debug)]
pub struct Detail {
    /// `torrents.id`, for the seed check, the media and the probe.
    pub id: i64,
    /// The files a probe result points into: those shown. Without a dict there is no probe (D117).
    pub has_dict: bool,
    detail: TorrentDetail,
}

impl Detail {
    /// The files shown.
    pub fn files(&self) -> &[magnetar_core::model::TorrentFile] {
        &self.detail.files
    }

    /// The whole answer.
    pub fn finish(
        self,
        now: i64,
        liveness: Option<Liveness>,
        media: Option<MediaInfo>,
        probe: Option<ProbeInfo>,
    ) -> TorrentDetail {
        let mut d = self.detail;
        if let Some(l) = &liveness {
            d.summary.seeders = l.seeders;
            d.summary.leechers = l.leechers;
            d.summary.dead = dead(l, now);
            d.summary.best_peers = l.best_peers();
        }
        if let Some(m) = &media {
            d.summary.media_title = Some(m.title.clone());
            d.summary.media_year = m.year;
            d.summary.media_kind = Some(m.kind);
            d.summary.media_id = Some(m.media_id);
            d.summary.media_rating = m.rating;
        }
        d.liveness = liveness;
        d.media = media;
        d.probe = probe;
        d
    }
}

/// `torrents`, with the file list of the dict.
#[derive(FromRow)]
struct Hub {
    id: i64,
    first_seen_at: Ts,
    fetched_at: Option<Ts>,
    title: Option<String>,
    category: Option<String>,
    total_size: Option<i64>,
    file_count: Option<i32>,
    peers_seen: i32,
    discovered_via: Option<String>,
    infohash_v2: Option<Key32>,
    attrs: Option<Json<ReleaseAttrs>>,
}

#[derive(FromRow)]
struct Listed {
    event_id: Option<Key32>,
    publisher: Option<Key32>,
    created_unix: i64,
    title: String,
    description: String,
    total_size: Option<i64>,
    file_count: i32,
    files_variant: Option<i16>,
    trackers: Vec<String>,
    category: String,
    category_path: Vec<String>,
    hashtags: Vec<String>,
    external_ids: Json<Vec<(String, String)>>,
    source_url: Option<String>,
    pow_bits: i16,
    trust: i16,
}

fn hex(k: Option<Key32>) -> String {
    k.map(|k| k.to_string()).unwrap_or_default()
}

fn size(s: Option<i64>) -> Option<u64> {
    s.and_then(|s| u64::try_from(s).ok())
}

fn union(lists: impl Iterator<Item = Vec<String>>) -> Vec<String> {
    let mut seen = HashSet::new();
    lists.flatten().filter(|t| seen.insert(t.clone())).collect()
}

/// The trackers of every listing of a torrent, oldest listing first, for a seed check. None: we do not
/// have the torrent. One that only the DHT gave has none (D77).
pub async fn trackers_of(pool: &PgPool, hash: &InfoHash) -> sqlx::Result<Option<Vec<String>>> {
    let rows: Vec<Option<Vec<String>>> = sqlx::query_scalar(
        "SELECT l.trackers FROM torrents t LEFT JOIN listings l ON l.torrent_id = t.id
         WHERE t.infohash = $1 ORDER BY l.created_unix, l.event_id",
    )
    .bind(hash)
    .fetch_all(pool)
    .await?;
    Ok((!rows.is_empty()).then(|| union(rows.into_iter().flatten())))
}

/// A torrent as its best listing shows it: highest trust, then the oldest, of the publishers the owner
/// has not blocked. Without such a listing, as the dict of the DHT does (D51). None: neither.
pub async fn torrent_detail(pool: &PgPool, hash: &InfoHash) -> sqlx::Result<Option<Detail>> {
    let hub: Option<Hub> = sqlx::query_as(
        "SELECT id, first_seen_at, fetched_at, title, category, total_size, file_count, peers_seen,
                discovered_via, infohash_v2, attrs
         FROM torrents WHERE infohash = $1",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await?;
    let Some(hub) = hub else {
        return Ok(None);
    };
    let rows: Vec<Listed> = sqlx::query_as(
        "SELECT event_id, publisher, created_unix, title, description, total_size, file_count,
                files_variant, trackers, category, category_path, hashtags, external_ids,
                source_url, pow_bits, trust
         FROM listings l
         WHERE torrent_id = $1 AND NOT EXISTS (
             SELECT 1 FROM local_overrides o WHERE o.pubkey = l.publisher AND o.action = 'block')
         ORDER BY trust DESC, created_unix, event_id",
    )
    .bind(hub.id)
    .fetch_all(pool)
    .await?;
    let best = rows.first();
    if best.is_none() && hub.fetched_at.is_none() {
        return Ok(None);
    }

    // The list of the listing shown, or that of the dict.
    let variant = best.map_or(Some(0), |l| l.files_variant);
    let list: Option<(String, Vec<Option<i64>>)> = sqlx::query_as(
        "SELECT paths, sizes FROM torrent_files WHERE torrent_id = $1 AND variant = $2",
    )
    .bind(hub.id)
    .bind(variant)
    .fetch_optional(pool)
    .await?;
    let files = list.map_or_else(Vec::new, |(paths, sizes)| files::decode(&paths, &sizes));

    let attrs = hub.attrs.as_ref().map(|a| a.0.clone());
    let dht = dht_info(&hub);
    let has_dict = dht.is_some();
    let infohash = hash.to_string();
    let detail = match (best, dht) {
        (Some(best), dht) => {
            let (comments, comments_total) = comments(pool, &rows).await?;
            let publisher = hex(best.publisher);
            let trust = match &best.publisher {
                Some(k) => get_trust(pool, k).await?,
                None => None,
            };
            let trust = trust.unwrap_or_else(|| unscored(publisher.clone(), Vec::new()));
            let trackers = union(rows.iter().map(|r| r.trackers.clone()));
            let publishers: HashSet<Key32> = rows.iter().filter_map(|r| r.publisher).collect();
            let summary = TorrentSummary {
                event_id: hex(best.event_id),
                npub: npub(&publisher),
                pubkey: publisher,
                created_at: best.created_unix,
                trust: best.trust.clamp(0, 100) as u8,
                pow_bits: best.pow_bits.clamp(0, 255) as u8,
                publisher_count: publishers.len() as u32,
                source_url: best.source_url.clone(),
                origin: Origin::from_sources(true, has_dict),
                ..summary(
                    infohash,
                    &best.title,
                    category(&best.category),
                    size(best.total_size),
                    best.file_count,
                    attrs,
                )
            };
            TorrentDetail {
                description: best.description.clone(),
                magnet: magnet(&summary, &trackers),
                trackers,
                hashtags: best.hashtags.clone(),
                category_path: best.category_path.clone(),
                external_ids: best.external_ids.0.clone(),
                events: rows.iter().map(event_ref).collect(),
                comments,
                comments_total: Some(comments_total),
                trust,
                summary,
                files,
                dht,
                liveness: None,
                media: None,
                probe: None,
            }
        }
        (None, Some(dht)) => {
            let summary = TorrentSummary {
                created_at: dht.first_seen,
                origin: Origin::Dht,
                ..summary(
                    infohash,
                    &dht.title,
                    dht.category.unwrap_or(Category::Other),
                    Some(dht.total_size),
                    hub.file_count.unwrap_or(0),
                    attrs,
                )
            };
            let why = TrustFactor {
                code: "dht".into(),
                delta: 0,
                detail:
                    "Found on the DHT: name and files verified against the infohash; no publisher"
                        .into(),
                evidence: Vec::new(),
            };
            TorrentDetail {
                description: String::new(),
                magnet: magnet(&summary, &[]),
                trackers: Vec::new(),
                hashtags: Vec::new(),
                category_path: Vec::new(),
                external_ids: Vec::new(),
                events: Vec::new(),
                comments: Vec::new(),
                comments_total: Some(0),
                trust: unscored(String::new(), vec![why]),
                summary,
                files,
                dht: Some(dht),
                liveness: None,
                media: None,
                probe: None,
            }
        }
        (None, None) => return Ok(None),
    };
    Ok(Some(Detail {
        id: hub.id,
        has_dict,
        detail,
    }))
}

/// What the DHT gave; none while there is no dict.
fn dht_info(hub: &Hub) -> Option<DhtInfo> {
    Some(DhtInfo {
        first_seen: hub.first_seen_at.0,
        fetched_at: hub.fetched_at?.0,
        title: hub.title.clone()?,
        file_count: hub.file_count?.unsigned_abs(),
        total_size: hub.total_size?.unsigned_abs(),
        category: hub.category.as_deref().and_then(|c| c.parse().ok()),
        peers_seen: hub.peers_seen.unsigned_abs(),
        discovered_via: hub.discovered_via.clone()?,
        infohash_v2: hub.infohash_v2.map(|h| h.to_string()),
    })
}

/// The newest comments on any of these listings, oldest first, and how many there are, but not those of
/// accounts the owner has blocked.
async fn comments(pool: &PgPool, rows: &[Listed]) -> sqlx::Result<(Vec<Comment>, u64)> {
    type Row = (Key32, Key32, i64, i32, Key32, String);
    let events: Vec<Key32> = rows.iter().filter_map(|r| r.event_id).collect();
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT event_id, pubkey, created_unix, kind, torrent_event_id, content FROM comments c
         WHERE torrent_event_id = ANY($1) AND NOT EXISTS (
             SELECT 1 FROM local_overrides o WHERE o.pubkey = c.pubkey AND o.action = 'block')
         ORDER BY created_unix DESC, event_id DESC LIMIT $2",
    )
    .bind(&events)
    .bind(TorrentDetail::COMMENTS_SHOWN as i64)
    .fetch_all(pool)
    .await?;
    let mut total = rows.len() as u64;
    if rows.len() == TorrentDetail::COMMENTS_SHOWN {
        let all: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM comments c
             WHERE torrent_event_id = ANY($1) AND NOT EXISTS (
                 SELECT 1 FROM local_overrides o WHERE o.pubkey = c.pubkey AND o.action = 'block')",
        )
        .bind(&events)
        .fetch_one(pool)
        .await?;
        total = total.max(all.unsigned_abs());
    }
    let shown = rows
        .into_iter()
        .rev()
        .map(|(id, author, created_at, kind, on, content)| Comment {
            event_id: id.to_string(),
            pubkey: author.to_string(),
            created_at,
            kind: u16::try_from(kind).unwrap_or(0),
            torrent_event_id: on.to_string(),
            content,
        })
        .collect();
    Ok((shown, total))
}

fn event_ref(l: &Listed) -> EventRef {
    let pubkey = hex(l.publisher);
    EventRef {
        event_id: hex(l.event_id),
        npub: npub(&pubkey),
        pubkey,
        created_at: l.created_unix,
        title: l.title.clone(),
        trust: l.trust.clamp(0, 100) as u8,
    }
}

fn unscored(pubkey: String, factors: Vec<TrustFactor>) -> TrustScore {
    TrustScore {
        pubkey,
        score: 0,
        factors,
        root: None,
        computed_at: 0,
        graph_version: 0,
    }
}

fn magnet(s: &TorrentSummary, trackers: &[String]) -> String {
    build_magnet(&s.infohash, Some(&s.title), trackers, s.total_size)
}

/// A summary without publisher, seed check and media.
fn summary(
    infohash: String,
    title: &str,
    category: Category,
    total_size: Option<u64>,
    file_count: i32,
    attrs: Option<ReleaseAttrs>,
) -> TorrentSummary {
    TorrentSummary {
        infohash,
        event_id: String::new(),
        title: title.to_string(),
        category,
        total_size,
        file_count: file_count.unsigned_abs(),
        created_at: 0,
        pubkey: String::new(),
        npub: String::new(),
        seeders: None,
        leechers: None,
        dead: None,
        trust: 0,
        pow_bits: 0,
        publisher_count: 0,
        source_url: None,
        rank: 0.0,
        pinned: false,
        hidden: false,
        media_title: None,
        media_year: None,
        media_kind: None,
        matched_file: None,
        media_id: None,
        media_rating: None,
        attrs,
        origin: Origin::Nostr,
        best_peers: None,
    }
}
