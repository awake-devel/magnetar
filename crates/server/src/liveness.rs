//! Seed checks (D45, docs/LIVENESS.md): the checker of `serve`, with its loop, the boosts of the API
//! and the forced checks. The scraping itself is `magnetar_core::liveness::Scraper`; the queue, the
//! results and the history are `crate::db::liveness`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use magnetar_core::api::LivenessStats;
use magnetar_core::error::Result;
use magnetar_core::liveness::{BatchReport, LivenessConfig, Scraper};
use magnetar_core::magnet::DEFAULT_TRACKERS;
use magnetar_core::model::Liveness;
use magnetar_core::store::{Store, keys};
use sqlx::PgPool;
use tokio::sync::watch;

use crate::config::Config;
use crate::daemons::stop_requested;
use crate::db::errors::db;
use crate::db::liveness::{self as checks, Boost, Boosts, OwnBatch};
use crate::db::pools;
use crate::store::PgStore;

/// Housekeeping and saved-search boosts: at most this often.
const MAINTENANCE_EVERY: Duration = Duration::from_secs(3600);
/// Saved-search results boosted per search.
const SAVED_SEARCH_BOOST: u32 = 100;
/// Pause between batches while more is due than one batch takes.
const BACKLOG_PAUSE: Duration = Duration::from_secs(1);
/// Longest DHT walk of the checker (most end after 1-7 s, D45).
const SERVER_DHT_BUDGET: Duration = Duration::from_secs(10);
/// Forced checks (`POST /api/v1/torrents/{ih}/liveness`, D113): one infohash is scraped again
/// at most this often; a tap meanwhile gets the stored answer. A minute is well under the
/// shortest scheduled re-check (1 h for errors) and longer than any one check takes.
pub const FORCED_COOLDOWN: Duration = Duration::from_secs(60);
/// Forced checks per minute, server-wide: a person tapping through torrents makes a few; more
/// is a script, and each check is up to 30 tracker flows plus a DHT walk on the home router.
pub const FORCED_PER_MINUTE: usize = 20;
/// Forced checks running at once.
pub const FORCED_CONCURRENCY: usize = 2;
/// Longest a forced check runs (it shares the checker's trackers and may wait for a slot the
/// batch holds); then the stored answer is returned. Under the API's 60 s request timeout.
pub const FORCED_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a forced check does not run now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForcedRefusal {
    /// This infohash was checked less than [`FORCED_COOLDOWN`] ago: use the stored answer.
    Cooldown,
    /// Over [`FORCED_PER_MINUTE`] or [`FORCED_CONCURRENCY`]: try again after this long.
    Busy(Duration),
}

/// Held while a forced check runs.
#[derive(Debug)]
pub struct ForcedPermit(#[allow(dead_code)] tokio::sync::OwnedSemaphorePermit);

#[derive(Default)]
struct Forced {
    /// When each infohash was last force-checked (entries older than the cooldown are pruned).
    last: HashMap<String, Instant>,
    /// Start times of the forced checks of the last minute.
    window: std::collections::VecDeque<Instant>,
}

/// The checker's shared state: the scraper (tracker sockets, rate limits, backoff, DHT nodes), the
/// boosts the API asks for, the permits of forced checks and the numbers of this process.
pub struct LivenessService {
    scraper: Scraper,
    boosts: Boosts,
    /// `MAGNETAR_LIVENESS_LOCAL`: the server checks torrents itself.
    local: bool,
    last: Mutex<Option<(i64, BatchReport)>>,
    /// Results the server's own batches stored since the start (D102).
    checked: AtomicU64,
    forced: Mutex<Forced>,
    forced_running: Arc<tokio::sync::Semaphore>,
}

impl Default for LivenessService {
    fn default() -> Self {
        Self::new(LivenessConfig::default(), true)
    }
}

impl LivenessService {
    pub fn new(cfg: LivenessConfig, local: bool) -> Self {
        Self {
            scraper: Scraper::new(cfg),
            boosts: Boosts::default(),
            local,
            last: Mutex::default(),
            checked: AtomicU64::new(0),
            forced: Mutex::default(),
            forced_running: Arc::new(tokio::sync::Semaphore::new(FORCED_CONCURRENCY)),
        }
    }

    /// May `infohash` be force-checked now (D113)? Taking the permit counts the check against
    /// the per-infohash cooldown and the server-wide rate.
    pub fn forced_permit(
        &self,
        infohash: &str,
        now: Instant,
    ) -> std::result::Result<ForcedPermit, ForcedRefusal> {
        let minute = Duration::from_secs(60);
        let mut f = self.forced.lock().unwrap();
        f.last
            .retain(|_, at| now.saturating_duration_since(*at) < FORCED_COOLDOWN);
        while f
            .window
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= minute)
        {
            f.window.pop_front();
        }
        if f.last.contains_key(infohash) {
            return Err(ForcedRefusal::Cooldown);
        }
        if f.window.len() >= FORCED_PER_MINUTE {
            let oldest = f.window.front().copied().unwrap_or(now);
            let wait = minute.saturating_sub(now.saturating_duration_since(oldest));
            return Err(ForcedRefusal::Busy(wait.max(Duration::from_secs(1))));
        }
        let permit = self
            .forced_running
            .clone()
            .try_acquire_owned()
            .map_err(|_| ForcedRefusal::Busy(Duration::from_secs(5)))?;
        f.last.insert(infohash.to_string(), now);
        f.window.push_back(now);
        Ok(ForcedPermit(permit))
    }

    /// One forced check through the checker's own scraper (D113): its per-tracker rate limits,
    /// backoff, UDP connections, DHT node cache and pace apply, unlike a one-shot
    /// `check_batch`. None when it ran past [`FORCED_TIMEOUT`], or when nobody could be asked
    /// ([`BatchReport::no_room`]): there is nothing to store then.
    pub async fn check_forced(
        &self,
        _permit: &ForcedPermit,
        infohash: &str,
        trackers: Vec<String>,
        now: i64,
    ) -> Option<Liveness> {
        let items = [(infohash.to_string(), trackers)];
        let (results, report) =
            tokio::time::timeout(FORCED_TIMEOUT, self.scraper.check(&items, now))
                .await
                .ok()?;
        forced_result(results, &report, infohash)
    }

    /// Results stored by the server's own batches since the start.
    pub fn checked_total(&self) -> u64 {
        self.checked.load(Ordering::Relaxed)
    }

    pub fn config(&self) -> &LivenessConfig {
        self.scraper.config()
    }

    /// (failures in a row, backing off now) of one tracker, None if never asked (D47 swarm view).
    pub fn tracker_state(&self, url: &str) -> Option<(u32, bool)> {
        self.scraper.tracker_state(url)
    }

    /// Ask for these infohashes to be checked sooner. The loop writes it before its next batch,
    /// so the API never writes for it.
    pub fn boost<'a>(&self, infohashes: impl IntoIterator<Item = &'a str>, why: Boost) {
        let hashes = infohashes.into_iter().filter_map(|h| h.parse().ok());
        self.boosts.add(hashes, why);
    }

    /// Whether the server checks torrents itself: `MAGNETAR_LIVENESS_LOCAL` and the
    /// `liveness.enabled` setting, both true unless set to false.
    pub async fn own_checks(&self, store: &PgStore) -> bool {
        let setting = store.get_setting(keys::LIVENESS_ENABLED).await;
        self.local && (setting.ok().flatten()).is_none_or(|v| v.trim().trim_matches('"') != "false")
    }

    /// One round of the loop: the boosts are written, then a batch of the server's own is
    /// checked if `own`. True: the batch was full, so as much may be due again. Not when some of
    /// it could not be asked about: those are due at once, and the next batch would find the
    /// same lack of room.
    pub async fn round(&self, pool: &PgPool, own: bool, batch: usize) -> sqlx::Result<bool> {
        let Some(done) = checks::pass(pool, &self.scraper, &self.boosts, own, batch).await? else {
            return Ok(false);
        };
        self.note(&done);
        Ok(done.claimed >= batch && done.report.no_room.is_empty())
    }

    fn note(&self, done: &OwnBatch) {
        let report = &done.report;
        self.checked
            .fetch_add(done.recorded.accepted, Ordering::Relaxed);
        tracing::info!(
            checked = report.hashes,
            alive = report.alive,
            dead = report.dead,
            unknown = report.unknown,
            requests = report.tracker_requests,
            tracker_failures = report.tracker_failures,
            backed_off = report.trackers_backed_off,
            dht_walks = report.dht_walks,
            no_room = report.no_room.len(),
            "liveness: batch in {} ms",
            report.ms
        );
        *self.last.lock().unwrap() = Some((magnetar_core::now(), report.clone()));
    }

    /// Seed checks for `/api/v1/stats`: the stored totals, and what only this process knows.
    pub async fn stats(&self, store: &PgStore) -> Result<LivenessStats> {
        let stored = checks::stats(&store.pools().user).await;
        let mut s = stored.map_err(db)?;
        s.enabled = self.own_checks(store).await;
        let (trackers, backed_off, nodes) = self.scraper.state();
        s.trackers = trackers as u64;
        s.trackers_backed_off = backed_off as u64;
        s.dht_nodes = nodes as u64;
        if let Some((at, r)) = self.last.lock().unwrap().clone() {
            s.last_batch_at = Some(at);
            s.last_batch = Some(r);
        }
        Ok(s)
    }
}

/// The result of a forced check of `infohash`. None when nobody could be asked about it: its
/// empty result would be stored as a miss.
fn forced_result(results: Vec<Liveness>, report: &BatchReport, infohash: &str) -> Option<Liveness> {
    let unasked = |h: &String| h.eq_ignore_ascii_case(infohash);
    if report.no_room.iter().any(unasked) {
        return None;
    }
    results.into_iter().find(|l| l.infohash == infohash)
}

/// Server checker config from `MAGNETAR_LIVENESS_*` (docs/CONFIG.md). Torrents without a
/// tracker are scraped on the trackers their magnet links get (`magnet::DEFAULT_TRACKERS`),
/// unless `MAGNETAR_LIVENESS_FALLBACK_TRACKERS=false` (D136).
/// DHT walks wait for permits of `pacer`, the process's shared DHT pacer (D109), and so does
/// each new tracker contact (D113): scrapes follow the router health brake too.
pub fn liveness_config(
    cfg: &Config,
    pacer: Option<Arc<magnetar_core::dht::limiter::Pacer>>,
) -> LivenessConfig {
    let pacer = pacer.map(|p| p as Arc<dyn magnetar_core::liveness::dht::WalkPacer>);
    LivenessConfig {
        tracker_pacer: pacer.clone(),
        dht_pacer: pacer,
        tracker_concurrency: cfg.liveness_tracker_concurrency.max(1),
        tracker_rps: cfg.liveness_tracker_rps,
        use_dht: cfg.liveness_dht(),
        dht_concurrency: cfg.liveness_dht_concurrency.max(1),
        dht_budget: SERVER_DHT_BUDGET,
        fallback_trackers: if cfg.liveness_fallback_trackers {
            DEFAULT_TRACKERS.iter().map(|t| t.to_string()).collect()
        } else {
            Vec::new()
        },
        ..LivenessConfig::default()
    }
}

/// Boost the first results of every saved search (they are what the notifier reports).
async fn boost_saved_searches(store: &PgStore, svc: &LivenessService, now: i64) {
    if !store.search_covers_all() {
        return;
    }
    let searches = match store.list_saved_searches().await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("liveness: saved searches: {e}");
            return;
        }
    };
    for s in searches {
        let mut q = s.query.clone();
        q.limit = SAVED_SEARCH_BOOST;
        q.offset = 0;
        match store.search(&q, now).await {
            Ok(page) => svc.boost(page.hits.iter().map(|h| h.infohash.as_str()), Boost::Saved),
            Err(e) => tracing::debug!("liveness: saved search {}: {e}", s.id),
        }
    }
}

/// `magnetar-server liveness --limit N`: batches until `limit` infohashes were checked or
/// nothing is due; one JSON report per batch on stdout (with the time the write took).
pub async fn run_once(store: &PgStore, cfg: &Config, limit: usize) -> anyhow::Result<()> {
    // A bounded run paces its walks too, at the seed checker's own rate (D109).
    let pacer = crate::dht::shared_pacer(cfg, false, true);
    let (_stop_tx, stop_rx) = watch::channel(false);
    if let Some(p) = pacer.clone() {
        tokio::spawn(async move { p.run(stop_rx).await });
    }
    let scraper = Scraper::new(liveness_config(cfg, pacer));
    let batch = cfg.liveness_batch_size();
    let mut done = 0;
    while done < limit {
        let started = Instant::now();
        let pool = &store.pools().crawl;
        let Some(b) = checks::run_batch(pool, &scraper, batch.min(limit - done)).await? else {
            break;
        };
        done += b.claimed;
        let (trackers, backed_off, dht_nodes) = scraper.state();
        println!(
            "{}",
            serde_json::json!({
                "report": b.report,
                "total_ms": started.elapsed().as_millis() as u64,
                "trackers": trackers,
                "trackers_backed_off": backed_off,
                "dht_nodes": dht_nodes,
            })
        );
    }
    Ok(())
}

/// History partitions, old leases and the totals of the status page, on a maintenance
/// connection of its own.
async fn housekeeping(url: &str, pool: &PgPool) {
    match pools::maintenance(url).await {
        Ok(mut conn) => {
            checks::housekeeping(&mut conn, pool).await;
            // Closed, not dropped: the server would log a lost connection.
            let _ = sqlx::Connection::close(conn).await;
        }
        Err(e) => tracing::warn!("seed checks: housekeeping: {e}"),
    }
}

/// `serve` daemon: batches back to back while a full batch is due, else every `interval`.
/// Housekeeping and saved-search boosts hourly and at the start, and the boosts are written in
/// every round, whether or not the server checks torrents itself: crawl workers check too.
pub async fn liveness_loop(
    store: Arc<PgStore>,
    svc: Arc<LivenessService>,
    cfg: Arc<Config>,
    mut shutdown: watch::Receiver<bool>,
) {
    let (batch, interval) = (cfg.liveness_batch_size(), cfg.liveness_interval());
    let c = svc.config();
    tracing::info!(
        "liveness: batches of {batch}, {} req/s per tracker, {} trackers and {} DHT walks at once{}{}",
        c.tracker_rps,
        c.tracker_concurrency,
        c.dht_concurrency,
        if c.use_dht { "" } else { " (DHT off)" },
        if svc.local {
            ""
        } else {
            "; MAGNETAR_LIVENESS_LOCAL=false: only crawl workers check"
        }
    );
    let pool = &store.pools().crawl;
    let mut last_maintenance: Option<Instant> = None;
    loop {
        let work = async {
            if last_maintenance.is_none_or(|t| t.elapsed() >= MAINTENANCE_EVERY) {
                last_maintenance = Some(Instant::now());
                match cfg.database_url() {
                    Ok(url) => housekeeping(url, pool).await,
                    Err(e) => tracing::warn!("seed checks: housekeeping: {e}"),
                }
                boost_saved_searches(&store, &svc, magnetar_core::now()).await;
            }
            let own = svc.own_checks(&store).await;
            svc.round(pool, own, batch).await
        };
        let full = tokio::select! {
            res = work => res.unwrap_or_else(|e| {
                tracing::warn!("liveness: {}", crate::db::errors::error_class(&e));
                false
            }),
            _ = stop_requested(&mut shutdown) => return,
        };
        let pause = if full { BACKLOG_PAUSE } else { interval };
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            _ = stop_requested(&mut shutdown) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magnetar_core::model::LivenessSource;

    /// A forced check that could ask nobody has no result to store: its empty one would count as a
    /// miss.
    #[test]
    fn a_forced_check_nobody_was_asked_for_has_no_result() {
        let ih = "ab".repeat(20);
        let empty = || Liveness {
            infohash: ih.clone(),
            seeders: None,
            leechers: None,
            completed: None,
            dht_peers_est: None,
            source: LivenessSource::None,
            trackers_ok: 0,
            trackers_failed: 0,
            checked_at: 1,
            expires_at: 2,
        };
        let asked = BatchReport::default();
        assert_eq!(forced_result(vec![empty()], &asked, &ih), Some(empty()));
        let no_room = BatchReport {
            no_room: vec![ih.to_uppercase()],
            ..Default::default()
        };
        assert_eq!(forced_result(vec![empty()], &no_room, &ih), None);
        let other = BatchReport {
            no_room: vec!["cd".repeat(20)],
            ..Default::default()
        };
        assert_eq!(forced_result(vec![empty()], &other, &ih), Some(empty()));
    }
}
