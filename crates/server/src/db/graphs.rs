//! The network graphs. The builders are those of
//! [`crate::graphs`]; this module gives them their rows. `top publishers` comes from the cache of
//! [`super::stats::Publishers`].

use std::collections::HashMap;

use magnetar_core::api::{Graph, MediaReleases};
use magnetar_core::error::Result;
use magnetar_core::hash::Key32;
use magnetar_core::model::{TorrentDetail, TrustFactor};
use magnetar_core::store::keys;
use sqlx::PgPool;
use sqlx::types::Json;

use super::nostr::{self, keys_of};
use super::stats::Publishers;
use super::types::Ts;
use super::user;
use crate::db::errors::db;
use crate::graphs::{GraphData, PeopleRow, PublisherRow, RelayRow};

struct Data<'a> {
    pool: &'a PgPool,
    publishers: &'a Publishers,
}

impl GraphData for Data<'_> {
    async fn trust_root(&self) -> Result<Option<String>> {
        let v = user::get_setting(self.pool, keys::TRUST_ROOT)
            .await
            .map_err(db)?;
        Ok(
            v.and_then(|v| serde_json::from_str::<Option<String>>(&v).ok().flatten())
                .filter(|r| r.parse::<Key32>().is_ok()),
        )
    }

    async fn top_publishers(&self, limit: usize) -> Result<Vec<PublisherRow>> {
        let ranked = self.publishers.ranked(self.pool).await.map_err(db)?;
        let top = &ranked[..limit.min(ranked.len())];
        let pubkeys: Vec<Key32> = top.iter().map(|(k, _)| *k).collect();
        let mut known = profiles_and_scores(self.pool, &pubkeys).await?;
        Ok(top
            .iter()
            .map(|(k, n)| {
                let (name, score, factors) = known.remove(k).unwrap_or_default();
                PublisherRow {
                    pubkey: k.to_string(),
                    torrents: i32::try_from(*n).unwrap_or(i32::MAX),
                    score,
                    factors,
                    name,
                }
            })
            .collect())
    }

    async fn follows_of(&self, pubkey: &str) -> Result<Vec<String>> {
        let Ok(pk) = pubkey.parse::<Key32>() else {
            return Ok(Vec::new());
        };
        let rows = nostr::follows_of(self.pool, &pk).await.map_err(db)?;
        Ok(rows.iter().map(Key32::to_string).collect())
    }

    async fn follow_edges(
        &self,
        followers: &[String],
        followees: &[String],
    ) -> Result<Vec<(String, String)>> {
        let rows: Vec<(Key32, Key32)> = sqlx::query_as(
            "SELECT follower, followee FROM follows
             WHERE follower = ANY($1) AND followee = ANY($2) ORDER BY follower, followee",
        )
        .bind(keys_of(followers))
        .bind(keys_of(followees))
        .fetch_all(self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect())
    }

    async fn people(&self, pubkeys: &[String]) -> Result<HashMap<String, PeopleRow>> {
        let known = profiles_and_scores(self.pool, &keys_of(pubkeys)).await?;
        Ok(known
            .into_iter()
            .map(|(k, (name, score, _))| (k.to_string(), PeopleRow { name, score }))
            .collect())
    }

    async fn write_relays(&self, pubkeys: &[String]) -> Result<Vec<(String, String)>> {
        let rows: Vec<(Key32, String)> = sqlx::query_as(
            "SELECT pubkey, url FROM relay_lists WHERE pubkey = ANY($1) AND write
             ORDER BY pubkey, url",
        )
        .bind(keys_of(pubkeys))
        .fetch_all(self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .into_iter()
            .map(|(k, url)| (k.to_string(), url))
            .collect())
    }

    async fn relay_rows(&self, urls: &[String]) -> Result<Vec<RelayRow>> {
        type Row = (String, bool, Option<Ts>, i64, i32);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT url, enabled, last_ok_at, events_found, consecutive_failures FROM relays
             WHERE url = ANY($1)",
        )
        .bind(urls)
        .fetch_all(self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .into_iter()
            .map(
                |(url, enabled, last_ok, events_found, consecutive_failures)| RelayRow {
                    url,
                    enabled,
                    last_ok: last_ok.map(|t| t.0),
                    events_found,
                    consecutive_failures,
                },
            )
            .collect())
    }
}

/// (profile name, score, factors) of each key asked for.
type Known = (Option<String>, Option<i16>, Option<Json<Vec<TrustFactor>>>);

async fn profiles_and_scores(pool: &PgPool, pubkeys: &[Key32]) -> Result<HashMap<Key32, Known>> {
    type Row = (
        Key32,
        Option<String>,
        Option<i16>,
        Option<Json<Vec<TrustFactor>>>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT k.pubkey, p.name, tc.score, tc.factors FROM unnest($1) AS k(pubkey)
         LEFT JOIN profiles p ON p.pubkey = k.pubkey
         LEFT JOIN trust_cache tc ON tc.pubkey = k.pubkey",
    )
    .bind(pubkeys)
    .fetch_all(pool)
    .await
    .map_err(db)?;
    Ok(rows
        .into_iter()
        .map(|(k, name, score, factors)| (k, (name, score, factors)))
        .collect())
}

/// Web of trust: see [`crate::graphs::wot_from`].
pub async fn wot(pool: &PgPool, publishers: &Publishers) -> Result<Graph> {
    crate::graphs::wot_from(&Data { pool, publishers }).await
}

/// Relays and publishers: see [`crate::graphs::relays_from`].
pub async fn relays(pool: &PgPool, publishers: &Publishers, now: i64) -> Result<Graph> {
    crate::graphs::relays_from(&Data { pool, publishers }, now).await
}

/// One title's releases: see [`crate::graphs::media_graph`]. The releases come from the search, the
/// graph needs nothing from the database.
pub fn media(media_id: i64, releases: MediaReleases) -> Graph {
    crate::graphs::media_graph(media_id, releases)
}

/// One torrent and where its peers are counted: see [`crate::graphs::swarm_from`]. `detail` is the
/// torrent as the detail page reads it; only the publishers' names are read here.
pub async fn swarm(
    pool: &PgPool,
    publishers: &Publishers,
    detail: TorrentDetail,
    tracker_state: impl Fn(&str) -> Option<(u32, bool)>,
    infohash: &str,
    now: i64,
) -> Result<Graph> {
    let data = Data { pool, publishers };
    crate::graphs::swarm_from(&data, detail, tracker_state, infohash, now).await
}
