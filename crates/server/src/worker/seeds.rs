//! A worker's share of the seed checks (D98): lease due infohashes from the server, check them
//! with the same `core::liveness::Scraper` as the server (its own tracker sockets, rate limits
//! and DHT node cache, from this machine's line), post the results. The server writes them as
//! its own. A stop mid-batch gives the lease back; a crash lets it expire.
//!
//! A worker takes no more than its line can walk for: other checkers cannot have what it holds. No
//! lease before a walk could start, a batch as large as the last ones could be finished
//! ([`Size`]), and what found no room goes back at once.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use magnetar_core::linebudget::{Kind, LOOKUP_NODES};
use magnetar_core::liveness::{LivenessConfig, Scraper};
use magnetar_core::netledger;
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::Instant;

use super::client::{Client, ClientError};
use super::governor::Governor;
use crate::daemons::stop_requested;
use crate::fleet::proto::*;

/// Pause when nothing is due, and the longest pause after errors.
pub const IDLE: Duration = Duration::from_secs(60);
const ERROR_MAX: Duration = Duration::from_secs(60);
/// A worker that stops waits less than this before it posts results again.
const STOPPING_MAX: Duration = Duration::from_secs(8);
/// How often a worker without room for a walk looks again.
const ROOM_EVERY: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub struct SeedCounters {
    pub leases: AtomicU64,
    pub leased: AtomicU64,
    pub checked: AtomicU64,
    pub accepted: AtomicU64,
    pub ignored: AtomicU64,
    pub released: AtomicU64,
    /// Not checked, because nobody could be asked: the budget refused their trackers, or no tracker
    /// answered and the line had no room for a DHT walk. Given back.
    pub no_room: AtomicU64,
    pub errors: AtomicU64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SeedReport {
    pub leases: u64,
    pub leased: u64,
    pub checked: u64,
    pub accepted: u64,
    pub ignored: u64,
    pub released: u64,
    pub no_room: u64,
    pub errors: u64,
}

impl SeedCounters {
    pub fn report(&self) -> SeedReport {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        SeedReport {
            leases: g(&self.leases),
            leased: g(&self.leased),
            checked: g(&self.checked),
            accepted: g(&self.accepted),
            ignored: g(&self.ignored),
            released: g(&self.released),
            no_room: g(&self.no_room),
            errors: g(&self.errors),
        }
    }
}

fn add(a: &AtomicU64, n: u64) {
    a.fetch_add(n, Ordering::Relaxed);
}

/// Send the results of a lease until the server has taken them or the lease has run out (`until`):
/// dropped, their torrents would be checked again. A fatal error and a refused body (D113) return at
/// once. A worker that stops does not wait out a pause, and gives up when the next one would be long.
async fn post_results(
    client: &Client,
    body: &LivenessResults,
    until: Instant,
    stop: &mut watch::Receiver<bool>,
) -> Result<Ack, ClientError> {
    let mut wait = Duration::from_secs(1);
    loop {
        let e = match client.post(LIVENESS_RESULTS, body).await {
            Ok(ack) => return Ok(ack),
            Err(e) => e,
        };
        let left = until.saturating_duration_since(Instant::now());
        let stopping = *stop.borrow();
        if !e.is_retryable() || left.is_zero() || (stopping && wait >= STOPPING_MAX) {
            return Err(e);
        }
        if wait.as_secs() <= 1 {
            tracing::warn!("worker: posting seed checks: {e}; retrying");
        }
        tokio::select! {
            _ = tokio::time::sleep(wait.min(left)) => {}
            _ = stop_requested(stop), if !stopping => {}
        }
        wait = (wait * 2).min(ERROR_MAX);
    }
}

/// How many hashes to lease at once. Trackers answer for many, the others need a walk each, and
/// neither is known before: it doubles while every hash of a batch could be checked, and falls to
/// as many as could be when some found no room.
struct Size {
    now: usize,
    max: usize,
}

impl Size {
    /// `room`: the walks that could start now.
    fn new(max: usize, room: usize) -> Self {
        Self {
            now: room.clamp(1, max.max(1)),
            max: max.max(1),
        }
    }

    fn after(&mut self, leased: usize, no_room: usize) {
        self.now = if no_room == 0 {
            (self.now * 2).min(self.max)
        } else {
            leased.saturating_sub(no_room).clamp(1, self.max)
        };
    }
}

/// Give unchecked hashes back, so that another checker can have them now. (If that fails their
/// lease runs out.)
async fn give_back(client: &Client, c: &SeedCounters, infohashes: Vec<String>) {
    let n = infohashes.len() as u64;
    let body = Release { infohashes };
    if client.post::<_, Ack>(RELEASE, &body).await.is_ok() {
        add(&c.released, n);
    }
}

/// Lease (for `lease_time`, as the server said), check, post, until `stop`. Returns a fatal client
/// error (stops the worker).
pub async fn run(
    client: Client,
    cfg: LivenessConfig,
    batch: u32,
    lease_time: Duration,
    governor: Arc<Governor>,
    c: Arc<SeedCounters>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), ClientError> {
    let walks = cfg.use_dht;
    let scraper = Scraper::new(cfg);
    let mut size = None;
    let mut wait_err = Duration::from_secs(5);
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        if governor.pressure() || governor.paused().is_some() {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(10)) => continue,
                _ = stop_requested(&mut stop) => return Ok(()),
            }
        }
        let room = match walks {
            true => netledger::global().room(Kind::Walk, LOOKUP_NODES),
            false => usize::MAX,
        };
        if room == 0 {
            tokio::select! {
                _ = tokio::time::sleep(ROOM_EVERY) => continue,
                _ = stop_requested(&mut stop) => return Ok(()),
            }
        }
        let size = size.get_or_insert_with(|| Size::new(batch as usize, room));
        let max = size.now as u32;
        let ask = LeaseRequest { max, dht: walks };
        let until = Instant::now() + lease_time;
        let lease: Lease = match client.post(LEASE, &ask).await {
            Ok(l) => {
                wait_err = Duration::from_secs(5);
                l
            }
            Err(e) if e.is_fatal() => return Err(e),
            Err(e) => {
                add(&c.errors, 1);
                tracing::warn!("worker: seed-check lease: {e}");
                tokio::select! {
                    _ = tokio::time::sleep(wait_err) => {}
                    _ = stop_requested(&mut stop) => return Ok(()),
                }
                wait_err = (wait_err * 2).min(ERROR_MAX);
                continue;
            }
        };
        if lease.items.is_empty() {
            tokio::select! {
                _ = tokio::time::sleep(IDLE) => continue,
                _ = stop_requested(&mut stop) => return Ok(()),
            }
        }
        add(&c.leases, 1);
        add(&c.leased, lease.items.len() as u64);
        let items: Vec<(String, Vec<String>)> = lease
            .items
            .into_iter()
            .map(|i| (i.infohash, i.trackers))
            .collect();
        let checked = tokio::select! {
            r = scraper.check(&items, magnetar_core::now()) => Some(r),
            _ = stop_requested(&mut stop) => None,
        };
        let Some((mut results, report)) = checked else {
            // Stopping: give the batch back so it does not wait for the lease to expire.
            give_back(&client, &c, items.into_iter().map(|(h, _)| h).collect()).await;
            return Ok(());
        };
        // Nothing was found out about these: no result, which would count as an unanswered check.
        // They go back now, and are due after the others that are.
        let no_room: HashSet<&str> = report.no_room.iter().map(String::as_str).collect();
        let mut unasked = Vec::new();
        results.retain(|r| {
            let checked = !no_room.contains(r.infohash.to_ascii_lowercase().as_str());
            if !checked {
                unasked.push(r.infohash.clone());
            }
            checked
        });
        size.after(items.len(), unasked.len());
        // Without walks nothing above waits for room, and the next lease may be the same hashes.
        let wait_for_room = !walks && !unasked.is_empty();
        if !unasked.is_empty() {
            add(&c.no_room, unasked.len() as u64);
            give_back(&client, &c, unasked).await;
        }
        add(&c.checked, results.len() as u64);
        tracing::info!(
            checked = report.hashes,
            alive = report.alive,
            dead = report.dead,
            unknown = report.unknown,
            no_room = report.no_room.len(),
            "worker: seed-check batch in {} ms",
            report.ms
        );
        if !results.is_empty() {
            let body = LivenessResults {
                results,
                dht: walks,
            };
            match post_results(&client, &body, until, &mut stop).await {
                Ok(a) => {
                    add(&c.accepted, u64::from(a.accepted));
                    add(&c.ignored, u64::from(a.ignored));
                }
                Err(e) if e.is_fatal() => return Err(e),
                Err(e) => {
                    add(&c.errors, 1);
                    tracing::warn!(
                        "worker: {} seed checks not posted, their torrents are checked again: {e}",
                        body.results.len()
                    );
                }
            }
        }
        if wait_for_room {
            tokio::select! {
                _ = tokio::time::sleep(IDLE) => {}
                _ = stop_requested(&mut stop) => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ApiError;
    use crate::worker::governor::{Limits, Reading};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use magnetar_core::liveness::AddrPolicy;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    const LEASE_TIME: Duration = Duration::from_secs(900);

    /// With `p` of the hashes answered by trackers and room for `w` walks, a batch settles between
    /// `w / (1 - p)` and twice that, whatever it started at, and grows to the largest without a limit.
    #[test]
    fn the_batch_follows_what_the_line_can_walk() {
        let mut s = Size::new(1000, usize::MAX);
        assert_eq!(s.now, 1000);
        let (mut leased, mut back) = (0, 0);
        for i in 0..40 {
            let n = s.now;
            let no_room = (n / 2).saturating_sub(10);
            s.after(n, no_room);
            if i >= 20 {
                assert!((20..=42).contains(&n), "batch {i}: {n}");
                leased += n;
                back += no_room;
            }
        }
        assert!(back * 2 < leased, "{back} of {leased}");
        for _ in 0..10 {
            s.after(s.now, 0);
        }
        assert_eq!(s.now, 1000);
        s.after(1000, 1000);
        assert_eq!(s.now, 1);
        assert_eq!((Size::new(1000, 4).now, Size::new(0, 0).now), (4, 1));
    }

    /// A paused worker leases nothing; it leases again once the pause is over.
    #[tokio::test]
    async fn no_lease_while_the_governor_pauses() {
        let asked = Arc::new(AtomicUsize::new(0));
        let n = asked.clone();
        let app = axum::Router::new().route(
            LEASE,
            axum::routing::post(move || async move {
                n.fetch_add(1, Ordering::SeqCst);
                axum::Json(Lease::default())
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let start = async |entries: u64| {
            let g = Arc::new(Governor::default());
            let lim = Limits {
                min_free_mb: 0,
                rss_max_mb: 0,
                conntrack_ceiling: Some(1000),
            };
            let r = Reading {
                conntrack: Some((entries, 262_144)),
                ..Reading::default()
            };
            g.update(lim, r, Instant::now());
            let (tx, stop) = watch::channel(false);
            let client = Client::new(&base, &"t".repeat(32)).unwrap();
            let cfg = LivenessConfig::default();
            let c = Arc::<SeedCounters>::default();
            let task = tokio::spawn(run(client, cfg, 10, LEASE_TIME, g, c, stop));
            tokio::time::sleep(Duration::from_millis(700)).await;
            let _ = tx.send(true);
            task.await.unwrap().unwrap();
        };
        start(1000).await;
        assert_eq!(asked.load(Ordering::SeqCst), 0, "over the ceiling");
        start(999).await;
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// Leases one torrent, whose tracker never answers, then none; `busy` tries to post its result are
    /// refused as `fleet::store_err` does for a wait for a lock. Returns the base URL, and when each
    /// try came.
    async fn busy_server(silent: String, busy: usize) -> (String, Arc<Mutex<Vec<Instant>>>) {
        let posts = Arc::<Mutex<Vec<Instant>>>::default();
        let seen = posts.clone();
        let leased = Arc::new(AtomicUsize::new(0));
        let lease = move || async move {
            let first = leased.fetch_add(1, Ordering::SeqCst) == 0;
            let item = LeaseItem {
                infohash: "ab".repeat(20),
                trackers: vec![silent],
            };
            axum::Json(Lease {
                expires_at: 0,
                items: first.then_some(item).into_iter().collect(),
            })
        };
        let results = move || async move {
            let n = {
                let mut seen = seen.lock().unwrap();
                seen.push(Instant::now());
                seen.len()
            };
            if n <= busy {
                let e = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "busy", "try again");
                return e.into_response();
            }
            let ack = Ack {
                accepted: 1,
                ignored: 0,
            };
            axum::Json(ack).into_response()
        };
        let app = axum::Router::new()
            .route(LEASE, axum::routing::post(lease))
            .route(LIVENESS_RESULTS, axum::routing::post(results));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (base, posts)
    }

    /// A worker on [`busy_server`]: `during` runs beside it, then it is stopped.
    async fn beside_a_worker(
        busy: usize,
        during: impl AsyncFnOnce(&Mutex<Vec<Instant>>, &SeedCounters),
    ) -> (SeedReport, Vec<Instant>) {
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tracker = format!("udp://{}/announce", silent.local_addr().unwrap());
        let (base, posts) = busy_server(tracker, busy).await;
        let cfg = LivenessConfig {
            use_dht: false,
            tracker_timeout: Duration::from_millis(300),
            addr_policy: AddrPolicy::loopback_for_tests(),
            ..Default::default()
        };
        let (tx, stop) = watch::channel(false);
        let client = Client::new(&base, &"t".repeat(32)).unwrap();
        let (g, c) = (Arc::default(), Arc::<SeedCounters>::default());
        let task = tokio::spawn(run(client, cfg, 10, LEASE_TIME, g, c.clone(), stop));
        during(&posts, &c).await;
        tx.send(true).unwrap();
        task.await.unwrap().unwrap();
        let posts = posts.lock().unwrap().clone();
        (c.report(), posts)
    }

    /// The clock of these tests jumps to the next timer whenever nothing else is left to do.
    async fn until(what: impl Fn() -> bool) {
        let started = Instant::now();
        while !what() {
            assert!(started.elapsed() < 4 * LEASE_TIME, "never");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Refused for a wait for a lock again and again: the results are sent until they are taken.
    #[tokio::test(start_paused = true)]
    async fn results_refused_as_busy_are_sent_until_taken() {
        let (r, posts) = beside_a_worker(8, async |_, c| {
            until(|| c.accepted.load(Ordering::Relaxed) == 1).await;
        })
        .await;
        assert_eq!((posts.len(), r.accepted, r.errors), (9, 1, 0));
    }

    /// Results that are never taken are dropped when their lease has run out, not before, and the
    /// worker goes on.
    #[tokio::test(start_paused = true)]
    async fn results_are_dropped_with_their_lease() {
        let started = Instant::now();
        let (r, posts) = beside_a_worker(usize::MAX, async |_, c| {
            until(|| c.errors.load(Ordering::Relaxed) == 1).await;
        })
        .await;
        let last = *posts.last().unwrap() - started;
        assert!(last >= LEASE_TIME, "{last:?}");
        assert!(last < LEASE_TIME + ERROR_MAX, "{last:?}");
        assert_eq!((r.accepted, r.errors), (0, 1));
    }

    /// A stop ends a long pause: one more try, and the worker is gone.
    #[tokio::test(start_paused = true)]
    async fn a_stop_does_not_wait_for_a_busy_server() {
        let mut stopped = Instant::now();
        let mut before = 0;
        let (r, posts) = beside_a_worker(usize::MAX, async |posts, _| {
            until(|| posts.lock().unwrap().len() == 6).await;
            before = posts.lock().unwrap().len();
            stopped = Instant::now();
        })
        .await;
        assert_eq!((posts.len(), r.errors), (before + 1, 1));
        assert!(stopped.elapsed() < STOPPING_MAX, "{:?}", stopped.elapsed());
    }
}
