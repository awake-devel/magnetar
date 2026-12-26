//! `PgStore`: `core::store::Store` on the database of `crate::db` (ARCHITECTURE.md §4-§5), and what
//! the API, the relay endpoint and the loops of `serve` share: the two pools, the search index with
//! its feed, and the live feed of stored events for `/relay` subscriptions.
//!
//! Hex exists only here and in the API: the modules of `db` take hashes as bytes. A key that is not
//! hex names nothing, so a read with one finds nothing and a write with one is refused.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use magnetar_core::api::{FacetSet, FacetsResponse, MediaReleases, SearchIndexStatus};
use magnetar_core::error::{Error, Result};
use magnetar_core::hash::{InfoHash, Key32};
use magnetar_core::ingest::{IngestOutcome, pages};
use magnetar_core::model::*;
use magnetar_core::query::{MAX_OFFSET, SearchPage, SearchQuery, Sort};
use magnetar_core::release;
use magnetar_core::store::{DEFAULT_TRUST_THRESHOLD, Store, keys};
use sqlx::PgPool;
use tokio::sync::broadcast;

use crate::db::errors::db;
use crate::db::feed::Feed;
use crate::db::nostr::{self, detail, ingest, keys_of, relays, trust};
use crate::db::pools::Pools;
use crate::db::stats::{Publishers, TOTALS_TTL, store_stats};
use crate::db::user::json_u8;
use crate::db::{enrich, liveness, probes, user};
use crate::filter::Filter;
use crate::search_index::{self, SearchIndex};
use crate::stats::Cache;

/// Default of `MAGNETAR_DB_POOL`: the connections of both pools together (ARCHITECTURE.md §9, D37).
pub const DEFAULT_MAX_CONNECTIONS: u32 = 10;

#[derive(Clone)]
pub struct PgStore {
    pools: Pools,
    /// Where a score reads what it is computed from: the `crawl` pool, or see
    /// [`Self::scoring_for_a_request`].
    scoring: PgPool,
    /// The database as the search index reads it.
    feed: Feed,
    live: broadcast::Sender<RawEvent>,
    /// The only search there is (D43); attached by `serve`.
    search_index: Arc<OnceLock<Arc<SearchIndex>>>,
    /// The user changed who is trusted, and the scores that follow from it are not computed yet.
    trust_edited: Arc<AtomicBool>,
    /// One ranking of the publishers for the crawler, the totals and the graphs.
    publishers: Arc<Publishers>,
    /// The totals of `GET /api/v1/stats`.
    totals: Arc<Cache<StoreStats>>,
}

/// A key of a write: one that is not hex is the caller's mistake.
fn key(hex: &str) -> Result<Key32> {
    hex.parse()
}

fn hex(keys: Vec<Key32>) -> Vec<String> {
    keys.iter().map(Key32::to_string).collect()
}

/// `Store` methods that store one event: this store takes events by the page, which is also where
/// the block lists are looked at.
fn by_the_page<T>() -> Result<T> {
    Err(Error::Other(
        "PgStore stores events by the page: use Store::ingest_page".into(),
    ))
}

impl PgStore {
    /// The pools as [`Pools::connect`] opens them, after [`crate::db::migrate::run`].
    pub fn new(pools: Pools) -> Self {
        let (live, _) = broadcast::channel(1024);
        Self {
            feed: Feed::new(pools.clone()),
            scoring: pools.crawl.clone(),
            pools,
            live,
            search_index: Arc::default(),
            trust_edited: Arc::default(),
            publishers: Arc::default(),
            totals: Arc::new(Cache::new(TOTALS_TTL)),
        }
    }

    pub fn pools(&self) -> &Pools {
        &self.pools
    }

    /// This store for a score that a request waits for: its reads have the limits of the `user` pool
    /// and end with the request. The score itself is written on the `crawl` pool, as every score.
    pub fn scoring_for_a_request(&self) -> Self {
        Self {
            scoring: self.pools.user.clone(),
            ..self.clone()
        }
    }

    pub fn feed(&self) -> &Feed {
        &self.feed
    }

    /// The publishers by number of listings, up to 5 minutes old.
    pub fn ranked_publishers(&self) -> &Publishers {
        &self.publishers
    }

    /// Route searches through `idx` (D43), also while its first build runs: they then cover
    /// the newest torrents and say so. Only the first attached index counts.
    pub fn attach_search_index(&self, idx: Arc<SearchIndex>) {
        let _ = self.search_index.set(idx);
    }

    pub fn search_index(&self) -> Option<&Arc<SearchIndex>> {
        self.search_index.get()
    }

    /// The index when its counts cover the catalogue: not during a first build.
    fn complete_index(&self) -> Option<&Arc<SearchIndex>> {
        self.search_index.get().filter(|i| i.is_complete())
    }

    /// Facets and breakdowns can be counted (D43).
    pub fn index_ready(&self) -> bool {
        self.complete_index().is_some()
    }

    /// Whether a search covers every torrent. What remembers the newest result it has seen
    /// (saved-search notifications) waits for this: it would step over what is still missing.
    /// False without an index (a command other than `serve`).
    pub fn search_covers_all(&self) -> bool {
        self.search_index.get().is_some_and(|i| i.is_whole())
    }

    /// Have a user's edit, or the block of a stored torrent, show up in searches now, not at the next
    /// regular commit.
    pub fn wake_search_index(&self) {
        if let Some(idx) = self.search_index.get() {
            idx.wake();
        }
    }

    /// Whether the user changed who is trusted since the last call.
    pub fn take_trust_edit(&self) -> bool {
        self.trust_edited.swap(false, Ordering::AcqRel)
    }

    pub fn note_trust_edit(&self) {
        self.trust_edited.store(true, Ordering::Release);
    }

    /// Index state for `/api/v1/stats`; None when no index is attached.
    pub async fn search_index_status(&self) -> Option<SearchIndexStatus> {
        let idx = self.search_index.get()?.clone();
        // `status` lists the index directory: off the runtime.
        let mut st = tokio::task::spawn_blocking(move || idx.status())
            .await
            .ok()?;
        match self.feed.backlog().await {
            Ok((pending, lag)) => {
                st.pending = pending;
                st.lag_secs = lag;
            }
            Err(e) => tracing::warn!("search index backlog: {e}"),
        }
        Some(st)
    }

    /// Facet value counts over a search's results (D43, several at once since D44, each
    /// without its own filter). Err(Invalid) for an unknown facet; Ok(None) while no
    /// complete index answers.
    pub async fn facet_set(
        &self,
        q: &SearchQuery,
        fields: &[String],
        size: usize,
    ) -> Result<Option<FacetSet>> {
        self.facet_set_sized(q, fields, size, &Default::default())
            .await
    }

    /// `facet_set` with per-field sizes (D137, `FacetsRequest.sizes`): `sizes[field]` instead
    /// of `size`, each capped by `search_index::max_facet_values`.
    pub async fn facet_set_sized(
        &self,
        q: &SearchQuery,
        fields: &[String],
        size: usize,
        sizes: &std::collections::BTreeMap<String, u32>,
    ) -> Result<Option<FacetSet>> {
        crate::probes::check_query(q)?;
        if let Some(bad) = fields.iter().find(|f| {
            !search_index::schema::FACETS
                .iter()
                .any(|d| d.name == f.as_str())
        }) {
            return Err(Error::Invalid(format!("unknown facet {bad:?}")));
        }
        // Each facet once (one count vector per field and segment, whatever the body says).
        let mut uniq: Vec<String> = Vec::with_capacity(fields.len());
        for f in fields {
            if !uniq.contains(f) {
                uniq.push(f.clone());
            }
        }
        let fields = &uniq[..];
        let sizes: Vec<usize> = fields
            .iter()
            .map(|f| sizes.get(f).map_or(size, |n| *n as usize))
            .collect();
        let Some(idx) = self.complete_index() else {
            return Ok(None);
        };
        let min_trust = match q.min_trust {
            Some(t) => t,
            None => self.threshold().await?,
        };
        search_index::facet_set(&self.feed, idx, q, fields, &sizes, min_trust)
            .await?
            .map(Some)
            .ok_or_else(|| Error::Invalid("unknown facet".into()))
    }

    /// One facet (`GET /api/v1/facets?field=…`).
    pub async fn facets(
        &self,
        q: &SearchQuery,
        field: &str,
        size: usize,
    ) -> Result<Option<FacetsResponse>> {
        Ok(self
            .facet_set(q, &[field.to_string()], size)
            .await?
            .and_then(|mut s| s.facets.pop()))
    }

    /// Full tallies of index facets `fields` (names as in `schema::FACETS`, each once) for the
    /// D47 breakdowns. Ok(None) while no complete index answers.
    pub async fn facet_tallies(
        &self,
        q: &SearchQuery,
        fields: &[String],
    ) -> Result<Option<(u64, Vec<search_index::collect::FacetTally>)>> {
        crate::probes::check_query(q)?;
        let Some(idx) = self.complete_index() else {
            return Ok(None);
        };
        let min_trust = match q.min_trust {
            Some(t) => t,
            None => self.threshold().await?,
        };
        search_index::facet_tallies(&self.feed, idx, q, fields, min_trust)
            .await?
            .map(Some)
            .ok_or_else(|| Error::Invalid("unknown facet".into()))
    }

    /// Releases of one media grouped for the per-title view (D44): every linked torrent
    /// passing `q`'s filters, best seeded first, at most `release::MAX_RELEASES`.
    pub async fn media_releases(
        &self,
        media_id: i64,
        q: &SearchQuery,
        now: i64,
    ) -> Result<Option<MediaReleases>> {
        let media = enrich::media_by_id(&self.pools.user, media_id).await;
        let Some(media) = media.map_err(db)? else {
            return Ok(None);
        };
        let mut page_q = q.clone();
        page_q.text = format!("media:{media_id} {}", q.text);
        page_q.sort = Sort::Seeders;
        page_q.descending = true;
        page_q.limit = magnetar_core::query::MAX_LIMIT;
        let mut hits = Vec::new();
        let mut total = 0;
        let mut lower_bound = false;
        while hits.len() < release::MAX_RELEASES {
            page_q.offset = hits.len() as u32;
            let page = self.search(&page_q, now).await?;
            total = page.total;
            lower_bound = page.total_is_lower_bound;
            let n = page.hits.len();
            hits.extend(page.hits);
            if n < page_q.limit as usize {
                break;
            }
        }
        hits.truncate(release::MAX_RELEASES);
        let by_episode = media.kind != MediaKind::Movie;
        let truncated = lower_bound || total > hits.len() as u64;
        Ok(Some(MediaReleases {
            media: Some(media),
            total: total.max(hits.len() as u64),
            truncated,
            groups: release::group_releases(hits, by_episode),
        }))
    }

    pub async fn ping(&self) -> bool {
        sqlx::query("SELECT 1")
            .execute(&self.pools.user)
            .await
            .is_ok()
    }

    /// Live feed of newly stored events (any ingest path).
    pub fn subscribe(&self) -> broadcast::Receiver<RawEvent> {
        self.live.subscribe()
    }

    /// Open live receivers (one per `/relay` connection with an open REQ).
    pub fn live_receivers(&self) -> usize {
        self.live.receiver_count()
    }

    /// Stored events for one NIP-01 filter, newest first (ties: lowest id), capped at 500.
    pub async fn query_events(&self, f: &Filter) -> Result<Vec<RawEvent>> {
        let events = nostr::query_events(&self.pools.user, f).await;
        events.map_err(db)
    }

    /// Negentropy items (created_at, id) for a NEG-OPEN filter; at most `max` + 1 so the caller
    /// can detect an oversized query.
    pub async fn neg_items(&self, f: &Filter, max: usize) -> Result<Vec<(u64, [u8; 32])>> {
        let items = nostr::neg_items(&self.pools.user, f, max).await;
        items.map_err(db)
    }

    /// A client's edit of a saved search (`PUT /api/v1/saved-searches/{id}`, D77): name, query
    /// and notify only, so a notifier run finishing meanwhile keeps its `last_checked`; `reset`
    /// (the query changed) clears `last_seen_created_at`. None = no such id.
    pub async fn edit_saved_search(
        &self,
        id: i64,
        name: &str,
        query: &SearchQuery,
        notify: bool,
        reset: bool,
    ) -> Result<Option<SavedSearch>> {
        let pool = &self.pools.user;
        let edited = user::edit_saved_search(pool, id, name, query, notify, reset).await;
        edited.map_err(db)
    }

    /// Union of the trackers of every listing of this infohash; None if unknown. A DHT-only
    /// torrent (D51) has none: `Some([])`, checked on the default trackers and the DHT (D77).
    pub async fn trackers_for(&self, infohash: &str) -> Result<Option<Vec<String>>> {
        let Ok(hash) = infohash.parse::<InfoHash>() else {
            return Ok(None);
        };
        let trackers = detail::trackers_of(&self.pools.user, &hash).await;
        trackers.map_err(db)
    }

    async fn threshold(&self) -> Result<u8> {
        Ok(self
            .get_setting(keys::TRUST_THRESHOLD)
            .await?
            .and_then(|v| json_u8(&v))
            .unwrap_or(DEFAULT_TRUST_THRESHOLD))
    }
}

#[async_trait::async_trait]
impl Store for PgStore {
    async fn put_torrent(&self, _: &ParsedTorrent, _: &RawEvent) -> Result<bool> {
        by_the_page()
    }

    async fn put_comment(&self, _: &Comment, _: &RawEvent) -> Result<bool> {
        by_the_page()
    }

    async fn put_replaceable(&self, _: &RawEvent) -> Result<bool> {
        by_the_page()
    }

    async fn put_report(&self, _: &RawEvent) -> Result<bool> {
        by_the_page()
    }

    /// Each page of [`pages`] is one transaction on the crawl pool. The live subscriptions hear of
    /// the stored events after their page is committed, in the order they came.
    async fn ingest_page(&self, events: &[RawEvent], now: i64) -> Result<Vec<IngestOutcome>> {
        let mut out = Vec::with_capacity(events.len());
        for page in pages(events) {
            let wake = || self.wake_search_index();
            let outcomes = ingest::ingest_page(&self.pools.crawl, page, now, &wake).await;
            let outcomes = outcomes.map_err(db)?;
            for (ev, o) in page.iter().zip(&outcomes) {
                if *o == IngestOutcome::Inserted {
                    // No receivers is fine.
                    let _ = self.live.send(ev.clone());
                }
            }
            out.extend(outcomes);
        }
        Ok(out)
    }

    async fn has_event(&self, id: &str) -> Result<bool> {
        let Ok(id) = id.parse::<Key32>() else {
            return Ok(false);
        };
        nostr::has_event(&self.pools.crawl, &id).await.map_err(db)
    }

    async fn known_torrent_event(&self, _: &str) -> Result<bool> {
        by_the_page()
    }

    async fn get_raw_events(&self, ids: &[String]) -> Result<Vec<RawEvent>> {
        let events = nostr::raw_events(&self.pools.user, &keys_of(ids)).await;
        events.map_err(db)
    }

    async fn upsert_relay(&self, url: &str, source: &str) -> Result<()> {
        self.upsert_relays(&[(url, source)]).await
    }

    async fn upsert_relays(&self, relays: &[(&str, &str)]) -> Result<()> {
        let added = relays::add_relays(&self.pools.crawl, relays).await;
        added.map_err(db)
    }

    async fn list_relays(&self) -> Result<Vec<RelayInfo>> {
        relays::list(&self.pools.crawl).await.map_err(db)
    }

    async fn record_relay_torrents(&self, url: &str, torrents: u64) -> Result<()> {
        let pool = &self.pools.crawl;
        relays::add_torrents(pool, url, torrents).await.map_err(db)
    }

    async fn record_relay_result(
        &self,
        url: &str,
        ok: bool,
        err: Option<&str>,
        found: u64,
        now: i64,
    ) -> Result<()> {
        let pool = &self.pools.crawl;
        let done = if ok {
            relays::visited(pool, url, found, now).await
        } else {
            relays::failed(pool, url, err, found, now).await
        };
        done.map_err(db)
    }

    /// The owner's switch: on the user pool.
    async fn set_relay_enabled(&self, url: &str, enabled: bool) -> Result<()> {
        let pool = &self.pools.user;
        relays::set_enabled(pool, url, enabled).await.map_err(db)
    }

    async fn set_relay_supports_neg(&self, url: &str, supports: bool) -> Result<()> {
        let pool = &self.pools.crawl;
        let done = relays::set_supports_neg(pool, url, supports).await;
        done.map_err(db)
    }

    async fn get_cursor(&self, relay: &str, kind: u16) -> Result<Option<Cursor>> {
        let pool = &self.pools.crawl;
        relays::cursor(pool, relay, kind).await.map_err(db)
    }

    /// On the pool of [`Self::ingest_page`]: a cursor must not reach the disk before the events it
    /// stands for.
    async fn put_cursor(&self, c: &Cursor) -> Result<()> {
        relays::put_cursor(&self.pools.crawl, c).await.map_err(db)
    }

    async fn publishers(&self, limit: usize) -> Result<Vec<String>> {
        let top = self.publishers.top(&self.pools.crawl, limit).await;
        top.map(hex).map_err(db)
    }

    async fn relay_lists_for(
        &self,
        pubkeys: &[String],
    ) -> Result<Vec<(String, String, bool, bool)>> {
        let rows = nostr::relay_lists_for(&self.pools.crawl, &keys_of(pubkeys)).await;
        Ok(rows
            .map_err(db)?
            .into_iter()
            .map(|(k, url, read, write)| (k.to_string(), url, read, write))
            .collect())
    }

    async fn relay_list_oversized(&self, pubkey: &str) -> Result<bool> {
        let Ok(k) = pubkey.parse::<Key32>() else {
            return Ok(false);
        };
        let oversized = nostr::relay_list_oversized(&self.scoring, &k).await;
        oversized.map_err(db)
    }

    async fn search(&self, q: &SearchQuery, now: i64) -> Result<SearchPage> {
        // The collector keeps `offset + limit` results (D110).
        if q.offset > MAX_OFFSET {
            return Err(Error::Invalid(format!(
                "offset {} is above the maximum {MAX_OFFSET}",
                q.offset
            )));
        }
        crate::probes::check_query(q)?;
        let min_trust = match q.min_trust {
            Some(t) => t,
            None => self.threshold().await?,
        };
        let Some(idx) = self.search_index.get() else {
            return Err(Error::Other("no search index is open".into()));
        };
        search_index::search(&self.feed, idx, q, min_trust, now).await
    }

    async fn torrent_detail(&self, infohash: &str, now: i64) -> Result<Option<TorrentDetail>> {
        let Ok(hash) = infohash.parse::<InfoHash>() else {
            return Ok(None);
        };
        let pool = &self.pools.user;
        let Some(d) = detail::torrent_detail(pool, &hash).await.map_err(db)? else {
            return Ok(None);
        };
        let seeds = liveness::by_ids(pool, &[d.id]).await.map_err(db)?;
        let media = enrich::media_for_torrent(pool, d.id).await.map_err(db)?;
        // Probe indexes point into the files shown, and need the dict to mean anything (D117).
        let probe = if d.has_dict {
            probes::probe_for(pool, hash, d.files()).await.map_err(db)?
        } else {
            None
        };
        let id = d.id;
        Ok(Some(d.finish(now, seeds.get(&id).cloned(), media, probe)))
    }

    /// Nothing reads the queue of the seed checks: `db::liveness::claim` takes from it.
    async fn liveness_due(&self, _: i64, _: usize) -> Result<Vec<(String, Vec<String>)>> {
        Err(Error::Other(
            "seed checks are claimed, not listed (db::liveness::claim)".into(),
        ))
    }

    /// A result is stored by the checker that held the torrent, or as a forced check.
    async fn put_liveness(&self, _: &Liveness) -> Result<()> {
        Err(Error::Other(
            "seed checks are recorded by their checker (db::liveness::record)".into(),
        ))
    }

    async fn get_liveness(&self, infohash: &str) -> Result<Option<Liveness>> {
        let Ok(hash) = infohash.parse::<InfoHash>() else {
            return Ok(None);
        };
        liveness::get(&self.pools.user, hash).await.map_err(db)
    }

    async fn follows_of(&self, pubkey: &str) -> Result<Vec<String>> {
        let Ok(k) = pubkey.parse::<Key32>() else {
            return Ok(Vec::new());
        };
        let follows = nostr::follows_of(&self.scoring, &k).await;
        follows.map(hex).map_err(db)
    }

    async fn followers_among(
        &self,
        targets: &[String],
        among: &[String],
    ) -> Result<Vec<(String, Vec<String>)>> {
        let pool = &self.scoring;
        let rows = nostr::followers_among(pool, &keys_of(targets), &keys_of(among)).await;
        Ok(rows
            .map_err(db)?
            .into_iter()
            .map(|(target, followers)| (target.to_string(), hex(followers)))
            .collect())
    }

    async fn mutes_by(&self, muters: &[String]) -> Result<Vec<(String, String)>> {
        let rows = nostr::mutes_by(&self.scoring, &keys_of(muters)).await;
        Ok(rows
            .map_err(db)?
            .into_iter()
            .map(|(muter, target)| (muter.to_string(), target.to_string()))
            .collect())
    }

    async fn reports_by(&self, reporters: &[String]) -> Result<Vec<(String, String, String)>> {
        let rows = nostr::reports_by(&self.scoring, &keys_of(reporters)).await;
        Ok(rows
            .map_err(db)?
            .into_iter()
            .map(|(reporter, target, kind)| (reporter.to_string(), target.to_string(), kind))
            .collect())
    }

    async fn comment_authors_on(&self, publisher: &str, authors: &[String]) -> Result<Vec<String>> {
        let Ok(k) = publisher.parse::<Key32>() else {
            return Ok(Vec::new());
        };
        let pool = &self.scoring;
        let found = nostr::comment_authors_on(pool, &k, &keys_of(authors)).await;
        found.map(hex).map_err(db)
    }

    async fn publisher_stats(&self, pubkey: &str) -> Result<PublisherStats> {
        let stats = trust::publisher_stats(&self.scoring, &key(pubkey)?).await;
        stats.map_err(db)
    }

    async fn put_trust(&self, s: &TrustScore) -> Result<()> {
        let stored = trust::put_trust(&self.pools.crawl, &key(&s.pubkey)?, s).await;
        stored.map_err(db)
    }

    async fn get_trust(&self, pubkey: &str) -> Result<Option<TrustScore>> {
        let Ok(k) = pubkey.parse::<Key32>() else {
            return Ok(None);
        };
        trust::get_trust(&self.scoring, &k).await.map_err(db)
    }

    async fn graph_version(&self) -> Result<i64> {
        user::graph_version(&self.scoring).await.map_err(db)
    }

    /// By hand: an edit of the owner and a page of events move the version themselves.
    async fn bump_graph_version(&self) -> Result<i64> {
        let bumped = user::bump_graph_version(&self.pools.crawl).await;
        bumped.map_err(db)
    }

    /// The search index is woken at once, which shows a block, and again by the trust loop once
    /// the scores that follow are computed.
    async fn set_override(&self, pubkey: &str, action: Option<OverrideAction>) -> Result<()> {
        let set = user::set_override(&self.pools.user, &key(pubkey)?, action).await;
        set.map_err(db)?;
        self.note_trust_edit();
        self.wake_search_index();
        Ok(())
    }

    async fn overrides(&self) -> Result<Vec<(String, OverrideAction)>> {
        let rows = user::overrides(&self.pools.user).await.map_err(db)?;
        Ok(rows.into_iter().map(|(k, a)| (k.to_string(), a)).collect())
    }

    async fn get_setting(&self, key: &str) -> Result<Option<String>> {
        user::get_setting(&self.pools.user, key).await.map_err(db)
    }

    /// A new trust root is a trust edit: the trust loop wakes the search index once the scores
    /// are computed.
    async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let new_root = user::set_setting(&self.pools.user, key, value).await;
        if new_root.map_err(db)? {
            self.note_trust_edit();
        }
        Ok(())
    }

    async fn list_saved_searches(&self) -> Result<Vec<SavedSearch>> {
        user::saved_searches(&self.pools.user).await.map_err(db)
    }

    async fn put_saved_search(&self, s: &SavedSearch) -> Result<i64> {
        let id = user::put_saved_search(&self.pools.user, s).await;
        id.map_err(db)?
            .ok_or_else(|| Error::Invalid(format!("no saved search with id {}", s.id)))
    }

    async fn record_saved_search_run(
        &self,
        s: &SavedSearch,
        previous_seen: Option<i64>,
    ) -> Result<()> {
        let pool = &self.pools.user;
        let done = user::record_saved_search_run(pool, s, previous_seen).await;
        done.map_err(db)
    }

    async fn delete_saved_search(&self, id: i64) -> Result<()> {
        let pool = &self.pools.user;
        user::delete_saved_search(pool, id).await.map_err(db)
    }

    async fn stats(&self) -> Result<StoreStats> {
        let s = store_stats(&self.pools.user, &self.totals, &self.publishers).await?;
        Ok((*s).clone())
    }
}
