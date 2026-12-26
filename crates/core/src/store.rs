//! Storage abstraction implemented by `PgStore` (server). ARCHITECTURE.md §4.

use crate::error::Result;
use crate::ingest::{IngestOutcome, ingest_into};
use crate::model::*;
use crate::query::{SearchPage, SearchQuery};

/// Setting keys (values are JSON-encoded strings).
pub mod keys {
    pub const TRUST_ROOT: &str = "trust.root";
    pub const TRUST_THRESHOLD: &str = "trust.threshold";
    pub const SEED_RELAYS: &str = "crawl.seed_relays";
    pub const LIVENESS_ENABLED: &str = "liveness.enabled";
    pub const NTFY_URL: &str = "ntfy.url";
    pub const NTFY_TOPIC: &str = "ntfy.topic";
}

pub const DEFAULT_TRUST_THRESHOLD: u8 = 20;

#[async_trait::async_trait]
pub trait Store: Send + Sync {
    // ---- ingest (idempotent; true = newly inserted). Inputs are already verified by core::ingest.
    async fn put_torrent(&self, t: &ParsedTorrent, raw: &RawEvent) -> Result<bool>;
    async fn put_comment(&self, c: &Comment, raw: &RawEvent) -> Result<bool>;
    /// Kinds 0/3/10000/30007/10002: keep newest per (pubkey, kind[, d]) — lowest id wins a tie —
    /// and rebuild derived rows (profiles / follows / mutes / relay_lists) in one transaction.
    async fn put_replaceable(&self, raw: &RawEvent) -> Result<bool>;
    async fn put_report(&self, raw: &RawEvent) -> Result<bool>;
    /// Verify, screen and store a page of events ([`crate::ingest::pages`] cuts it); one outcome per
    /// event, in order. An error means that the whole page has to come again. Default: one by one.
    async fn ingest_page(&self, events: &[RawEvent], now: i64) -> Result<Vec<IngestOutcome>> {
        let mut out = Vec::with_capacity(events.len());
        for ev in events {
            out.push(ingest_into(self, ev.clone(), now).await?);
        }
        Ok(out)
    }
    async fn has_event(&self, id: &str) -> Result<bool>;
    async fn known_torrent_event(&self, id: &str) -> Result<bool>;
    async fn get_raw_events(&self, ids: &[String]) -> Result<Vec<RawEvent>>;
    /// D53: remember a torrent event the blocklist rejected — its infohash and event id only,
    /// never its text — so neither is accepted (or refetched) again. Default: nothing kept.
    async fn put_blocked(
        &self,
        _infohash: &str,
        _event_id: &str,
        _rule_version: i16,
    ) -> Result<()> {
        Ok(())
    }
    /// D53: the infohash or the event id was blocked before (any origin). Default: never.
    async fn is_blocked(&self, _infohash: &str, _event_id: &str) -> Result<bool> {
        Ok(false)
    }

    // ---- relays + cursors
    /// Insert if missing. Never changes `enabled` or a "manual" source of an existing row.
    async fn upsert_relay(&self, url: &str, source: &str) -> Result<()>;
    /// [`Self::upsert_relay`] for several (url, source); the first of two for one relay counts,
    /// a "manual" one before the others. Default: one by one.
    async fn upsert_relays(&self, relays: &[(&str, &str)]) -> Result<()> {
        for (url, source) in relays {
            self.upsert_relay(url, source).await?;
        }
        Ok(())
    }
    async fn list_relays(&self) -> Result<Vec<RelayInfo>>;
    /// ok: reset failures, last_ok = next_try_at = now; !ok: failures+1,
    /// next_try_at = now + backoff(failures) (max 24 h). `select_relays` rotates on next_try_at (D30, D31).
    async fn record_relay_result(
        &self,
        url: &str,
        ok: bool,
        err: Option<&str>,
        found: u64,
        now: i64,
    ) -> Result<()>;
    /// New torrent events (kind 2003) a relay delivered in a pass, on top of
    /// `record_relay_result`'s `found` (D102). Default: not recorded.
    async fn record_relay_torrents(&self, _url: &str, _torrents: u64) -> Result<()> {
        Ok(())
    }
    async fn set_relay_enabled(&self, url: &str, enabled: bool) -> Result<()>;
    async fn set_relay_supports_neg(&self, url: &str, supports: bool) -> Result<()>;
    async fn get_cursor(&self, relay: &str, kind: u16) -> Result<Option<Cursor>>;
    async fn put_cursor(&self, c: &Cursor) -> Result<()>;
    /// Distinct pubkeys with ≥1 torrent, most torrents first.
    async fn publishers(&self, limit: usize) -> Result<Vec<String>>;
    /// (pubkey, url, read, write) from stored kind-10002 lists (non-oversized only).
    async fn relay_lists_for(
        &self,
        pubkeys: &[String],
    ) -> Result<Vec<(String, String, bool, bool)>>;
    async fn relay_list_oversized(&self, pubkey: &str) -> Result<bool>;

    // ---- search / detail
    async fn search(&self, q: &SearchQuery, now: i64) -> Result<SearchPage>;
    async fn torrent_detail(&self, infohash: &str, now: i64) -> Result<Option<TorrentDetail>>;

    // ---- liveness
    /// Infohashes whose liveness is missing or expired, newest torrents first, with their trackers.
    async fn liveness_due(&self, now: i64, limit: usize) -> Result<Vec<(String, Vec<String>)>>;
    async fn put_liveness(&self, l: &Liveness) -> Result<()>;
    async fn get_liveness(&self, infohash: &str) -> Result<Option<Liveness>>;

    // ---- trust graph
    async fn follows_of(&self, pubkey: &str) -> Result<Vec<String>>;
    /// For each target: which of `among` follow it (targets with no such follower are omitted).
    async fn followers_among(
        &self,
        targets: &[String],
        among: &[String],
    ) -> Result<Vec<(String, Vec<String>)>>;
    /// (muter, target) for public mutes (10000, 30007 d=2003) by the given muters.
    async fn mutes_by(&self, muters: &[String]) -> Result<Vec<(String, String)>>;
    /// (reporter, target, report_type) for kind-1984 reports by the given reporters.
    async fn reports_by(&self, reporters: &[String]) -> Result<Vec<(String, String, String)>>;
    /// Authors (among `authors`) who commented on torrents published by `publisher`.
    async fn comment_authors_on(&self, publisher: &str, authors: &[String]) -> Result<Vec<String>>;
    async fn publisher_stats(&self, pubkey: &str) -> Result<PublisherStats>;
    /// Store the publisher score and refresh denormalised `trust = clamp(score + pow_bonus)` on its torrents.
    async fn put_trust(&self, s: &TrustScore) -> Result<()>;
    async fn get_trust(&self, pubkey: &str) -> Result<Option<TrustScore>>;
    /// Bumped whenever the root's or a D1 member's kind 3/10000 head changes, or the root changes.
    async fn graph_version(&self) -> Result<i64>;
    async fn bump_graph_version(&self) -> Result<i64>;
    async fn set_override(&self, pubkey: &str, action: Option<OverrideAction>) -> Result<()>;
    async fn overrides(&self) -> Result<Vec<(String, OverrideAction)>>;

    // ---- settings
    async fn get_setting(&self, key: &str) -> Result<Option<String>>;
    async fn set_setting(&self, key: &str, value: &str) -> Result<()>;

    // ---- saved searches
    async fn list_saved_searches(&self) -> Result<Vec<SavedSearch>>;
    /// id 0 = insert; returns the id.
    async fn put_saved_search(&self, s: &SavedSearch) -> Result<i64>;
    /// The notifier's write after one run of `s` (`notify::poll_saved_searches`). A store
    /// shared with editing clients (the server, D77) overrides it to write only
    /// `last_checked` and `last_seen_created_at` (the latter only while it still equals
    /// `previous_seen`, what the run started from), so an edit made during the run is not
    /// overwritten by the notifier's stale copy and a search deleted meanwhile is no error.
    /// The default writes the whole row.
    async fn record_saved_search_run(
        &self,
        s: &SavedSearch,
        previous_seen: Option<i64>,
    ) -> Result<()> {
        let _ = previous_seen;
        self.put_saved_search(s).await.map(drop)
    }
    async fn delete_saved_search(&self, id: i64) -> Result<()>;

    async fn stats(&self) -> Result<StoreStats>;
}
