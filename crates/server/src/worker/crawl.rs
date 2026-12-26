//! A worker's DHT crawler (D97): its own `core::dht` nodes (own BEP 42 ids and ports), the
//! server's queue, seen filter, health probe and metadata fetcher, but the database replaced
//! by the server's worker API:
//!
//! sightings → seen filter → **triage at the server** (batches ≤ 1000, the server's
//! `max_triage` or 1 s; the server's
//! `dht_seen` decides and leases, so no two fleet members fetch the same hash) → fetch queue →
//! peer collection → BEP 9 fetch (raw bytes kept) → classify + **blocklist here** → upload
//! (blocked: hash only; else the raw dict, which the server verifies, classifies and screens
//! again) or a status (`no_peers`, failures, private, …).
//!
//! Memory is bounded for small machines: the pool, queue and seen filter sizes come from the
//! options, uploads wait in a byte-capped buffer (fetching stops when it is full), and the
//! [`Governor`] pauses discovery under memory pressure, and all new work when the line carries too
//! many connections or loses packets. Nothing here logs a name.
//!
//! Peers for a sampled hash come first from the node that named it ([`Collect::Source`],
//! `MAGNETAR_DHT_COLLECT`): one task per such node ([`ask_source`]) asks it for each of its hashes
//! at 1 query/s, on one flow. A slow or dead node holds up its own hashes only. What it cannot serve,
//! and what it served with peers that all failed (often it has just one, and it is gone), waits for a
//! full lookup by a [`collector`], which gets a small share of the query rate
//! ([`LookupBudget`]) and runs only while fetches have room; announced hashes go at once. A hash
//! that falls out of that wait goes back to the server as `not_tried`, which costs it no attempt.
//!
//! No find is thrown away because the server is slow, restarting or gone: a triage batch is kept
//! and sent again until it is answered (a refused one in halves), at most [`TRIAGE_BACKLOG_MAX`]
//! hashes wait, and one that finds no room is not marked as seen. Sampling stops while
//! [`TRIAGE_HIGH`] hashes wait, and none is asked about before the fetch queue has room for it
//! (the server leases what it hands out to this worker). It also stops for [`CAPPED_PAUSE`] when the
//! server refuses new hashes over its hourly cap: they would only be lost. Sampling, new
//! peer lookups and new fetches stop while the server does not answer ([`Link`]), and go on by
//! themselves when it does.
//!
//! Header probes (D117, `MAGNETAR_PROBE`, off by default): after a verified dict that passed
//! the blocklist (adult and BEP 27 private included, D119), while no brake or pressure is on and the prober has a free
//! slot under its per-minute pace, the metadata connection is handed to a
//! [`magnetar_core::probe::Prober`] task that reads the few blocks sniff needs; its report
//! travels with the dict ([`DhtResult::probe`]). A probe never delays the dict for more than
//! its session cap, and a stop sends the dict without it.
//!
//! D118: with `MAGNETAR_DHT_DISCOVER=false` the engine runs no sampler and nothing it hears is
//! triaged: the node only serves peer lookups. With `MAGNETAR_PROBE_BACKFILL=true` a feeder
//! leases already indexed torrents from the server (`probe/lease`, at most twice
//! `MAGNETAR_PROBE_PARALLEL` in the worker at once) and queues them like triaged hashes: the
//! same peer collection, fetcher (pace, brake, address policy, identity), screen and probe
//! gates. A backfill dict waits up to [`BACKFILL_SLOT_WAIT`] for a probe slot and turn instead
//! of being skipped; it goes up with its probe on `dht/results`, where the lease makes it held.
//! Hashes still in the worker at a stop go back (`probe/release`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use magnetar_core::api::{
    ConnectStats, WorkerBackfillState, WorkerCollectState, WorkerDhtState, WorkerProbeState,
};
use magnetar_core::dht::source::SOURCE_TIME;
use magnetar_core::dht::{
    Asked, Dht, EngineConfig, EngineStats, Mode, Sighting, SourceNode, Via, collect_peers_within,
};
use magnetar_core::linebudget::{Kind, LOOKUP_NODES, Unit};
use magnetar_core::metainfo::{
    FetchConfig, FetchFailure, FetchStats, Fetcher, Handoff, InfoFile, Outcome,
};
use magnetar_core::model::TorrentFile;
use magnetar_core::netledger;
use magnetar_core::probe::{self, ProbeConfig, ProbeJob, ProbeResult, Prober, Skip};
use serde::Serialize;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::client::Client;
use super::governor::Governor;
use super::link::{Ask, Link};
use super::spare::LookupBudget;
use super::{Abort, state};
use crate::daemons::stop_requested;
use crate::dht::health::{self, HealthStats};
use crate::dht::queue::{Collect, FetchItem, FetchQueue};
use crate::dht::screen::{Screen, Verdict};
use crate::dht::seen::{self, SeenFilter};
use crate::dht::{DhtOptions, classify, upnp};
use crate::fleet::proto::*;

const BATCH_MAX: usize = 1000;
const BATCH_WAIT: Duration = Duration::from_secs(1);
/// Hashes waiting for a triage answer, at most (~60 bytes each).
const TRIAGE_BACKLOG_MAX: usize = 50_000;
/// Sampling pauses while this many wait, and resumes at [`TRIAGE_LOW`].
const TRIAGE_HIGH: usize = 4_000;
const TRIAGE_LOW: usize = 1_000;
/// No sampling for this long after the server refused sampled hashes over its hourly cap. (It gives
/// back a 60th of the cap meanwhile.)
const CAPPED_PAUSE: Duration = Duration::from_secs(60);
/// Wait before the second try of a triage request, doubling up to the longest.
const TRIAGE_RETRY: Duration = Duration::from_secs(1);
const TRIAGE_RETRY_MAX: Duration = Duration::from_secs(30);
const LOOKUP_BUDGET: Duration = Duration::from_secs(10);
/// How long a collector waits for room on the line before it takes another hash.
const LOOKUP_ROOM_WAIT: Duration = Duration::from_secs(60);
const UPLOAD_WAIT: Duration = Duration::from_secs(2);
/// Bytes of encoded dicts per upload request (a larger single dict goes alone).
const UPLOAD_BYTES: usize = 4 << 20;
const PERSIST_EVERY: Duration = Duration::from_secs(600);
/// Between two tries to resolve the bootstrap names: the first pause, doubled up to the second.
const BOOTSTRAP_RETRY: Duration = Duration::from_secs(60);
const BOOTSTRAP_RETRY_MAX: Duration = Duration::from_secs(1800);
const CONTROL_EVERY: Duration = Duration::from_millis(500);
/// Sampling pauses at this many queued hashes (or half the queue) and resumes at half (D62).
/// No triage request goes out above it either.
const QUEUE_HIGH: usize = 10_000;
/// How often triage looks again while the queue is that full.
const QUEUE_TICK: Duration = Duration::from_millis(200);
/// Brake length while the governor reports memory pressure or a table nearly full (renewed
/// while it lasts).
const PRESSURE_BRAKE: Duration = Duration::from_secs(30);
/// Brake length while the governor pauses new work (renewed too): what is in flight goes on at
/// half the rate, and the brake ends with the pause. A crawl that cycles around the ceiling
/// would otherwise be braked for good, and never probe (`probe_allowed`).
const PAUSE_BRAKE: Duration = Duration::from_millis(2 * CONTROL_EVERY.as_millis() as u64);
/// A backfill dict waits this long at most for a probe slot and turn (D118), then goes up
/// without a probe (its lease is retried later by the server).
pub const BACKFILL_SLOT_WAIT: Duration = Duration::from_secs(30);
/// Backfill feeder: pause after an empty lease, a failed one, an old server (404), and while
/// a brake or pressure is on or enough leased hashes are in the worker.
const BACKFILL_IDLE: Duration = Duration::from_secs(60);
const BACKFILL_RETRY: Duration = Duration::from_secs(30);
const BACKFILL_OLD_SERVER: Duration = Duration::from_secs(600);
const BACKFILL_TICK: Duration = Duration::from_secs(2);

/// Probe backfill on this worker (D118): the leased hashes in it and its counters.
struct Backfill {
    /// Leased hashes queued, being collected, fetched or probed, and when their lease ends.
    out: Mutex<HashMap<[u8; 20], Instant>>,
    /// At most this many in the worker at once.
    cap: usize,
    leased: AtomicU64,
    released: AtomicU64,
    no_peers: AtomicU64,
    failed: AtomicU64,
    fetched: AtomicU64,
    probed: AtomicU64,
    unprobed: AtomicU64,
    lease_errors: AtomicU64,
}

impl Backfill {
    fn new(cap: usize) -> Self {
        Self {
            out: Mutex::default(),
            cap: cap.max(1),
            leased: AtomicU64::new(0),
            released: AtomicU64::new(0),
            no_peers: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            fetched: AtomicU64::new(0),
            probed: AtomicU64::new(0),
            unprobed: AtomicU64::new(0),
            lease_errors: AtomicU64::new(0),
        }
    }

    fn has(&self, h: &[u8; 20]) -> bool {
        self.out.lock().unwrap().contains_key(h)
    }

    fn state(&self) -> WorkerBackfillState {
        WorkerBackfillState {
            leased: get(&self.leased),
            released: get(&self.released),
            outstanding: self.out.lock().unwrap().len() as u64,
            no_peers: get(&self.no_peers),
            failed: get(&self.failed),
            fetched: get(&self.fetched),
            probed: get(&self.probed),
            unprobed: get(&self.unprobed),
            lease_errors: get(&self.lease_errors),
        }
    }

    /// A leased hash leaves the worker with this result (counted by outcome).
    fn done(&self, item: &DhtResult) {
        let Some(h) = parse_hash(&item.sighted) else {
            return;
        };
        if self.out.lock().unwrap().remove(&h).is_none() {
            return;
        }
        match &item.outcome {
            DhtOutcome::Metadata { .. } => {
                add(&self.fetched, 1);
                add(
                    if item.probe.is_some() {
                        &self.probed
                    } else {
                        &self.unprobed
                    },
                    1,
                );
            }
            DhtOutcome::Failed { code } if code == "no_peers" => add(&self.no_peers, 1),
            // Not dialled: as good as given back.
            DhtOutcome::Failed { code } if code == "not_tried" => add(&self.released, 1),
            _ => add(&self.failed, 1),
        }
    }

    /// A leased hash leaves the worker with nothing to upload (no blocklist loaded).
    fn drop_hash(&self, h: &[u8; 20]) {
        if self.out.lock().unwrap().remove(h).is_some() {
            add(&self.failed, 1);
        }
    }
}

#[derive(Default)]
struct Counters {
    sightings: AtomicU64,
    unique: AtomicU64,
    triaged: AtomicU64,
    queued: AtomicU64,
    triage_known: AtomicU64,
    triage_blocked: AtomicU64,
    triage_errors: AtomicU64,
    triage_dropped: AtomicU64,
    triage_refused: AtomicU64,
    triage_capped: AtomicU64,
    /// Now waiting for a triage answer.
    triage_waiting: AtomicU64,
    collected: AtomicU64,
    with_peers: AtomicU64,
    no_peers: AtomicU64,
    from_source: AtomicU64,
    source_failed: AtomicU64,
    looked_up: AtomicU64,
    lookups_skipped: AtomicU64,
    sources: AtomicU64,
    sources_given_up: AtomicU64,
    verified: AtomicU64,
    blocked_here: AtomicU64,
    uploaded: AtomicU64,
    upload_requests: AtomicU64,
    upload_errors: AtomicU64,
    upload_dropped: AtomicU64,
    upload_backlog: AtomicU64,
    server_stored: AtomicU64,
    server_not_new: AtomicU64,
    server_blocked: AtomicU64,
    server_rejected: AtomicU64,
    server_ignored: AtomicU64,
    unscreened: AtomicU64,
    paused_ms: AtomicU64,
    held_ms: AtomicU64,
}

fn add(a: &AtomicU64, n: u64) {
    a.fetch_add(n, Ordering::Relaxed);
}

fn get(a: &AtomicU64) -> u64 {
    a.load(Ordering::Relaxed)
}

/// What the worker's crawler did (JSON report at stop).
#[derive(Clone, Debug, Default, Serialize)]
pub struct CrawlReport {
    pub mode: String,
    pub ports: Vec<u16>,
    pub seconds: f64,
    pub sightings: u64,
    pub unique_hashes: u64,
    pub triaged: u64,
    /// Hashes the server told this worker to fetch.
    pub queued_by_server: u64,
    pub known_at_server: u64,
    pub blocked_at_server: u64,
    /// Failed triage requests; each was sent again.
    pub triage_errors: u64,
    /// Sightings that found the triage backlog full (not marked as seen: they may come back).
    pub triage_dropped: u64,
    /// Hashes the server refused one by one while it took others.
    pub triage_refused: u64,
    /// New hashes the server refused over its hourly cap for this worker (lost).
    pub triage_capped: u64,
    /// Hashes still waiting for an answer at the stop.
    pub triage_waiting: u64,
    /// Hashes to fetch that a full queue dropped.
    pub queue_overflow: u64,
    pub collected: u64,
    pub with_peers: u64,
    pub no_peers: u64,
    /// The same by method, for a comparison on one line.
    pub collect: WorkerCollectState,
    /// Verified info dicts (fetcher), and of those stopped by this worker's blocklist.
    pub verified: u64,
    pub blocked_here: u64,
    /// Results handed to the server (dicts and statuses), requests, failed requests.
    pub uploaded: u64,
    pub upload_requests: u64,
    pub upload_errors: u64,
    /// Results the server refused for good (D113: a 4xx on a single-item upload), dropped.
    pub upload_dropped: u64,
    /// What the server answered.
    pub server_stored: u64,
    pub server_not_new: u64,
    pub server_blocked: u64,
    pub server_rejected: u64,
    pub server_ignored: u64,
    pub sampling_paused_secs: f64,
    /// Time without new lookups and fetches because the server did not answer.
    pub held_secs: f64,
    pub queries_per_sec: f64,
    pub answered_share: f64,
    pub fetch: FetchStats,
    pub health: HealthStats,
    pub engine: EngineStats,
    /// Header probes (D117), when on.
    pub probe: Option<WorkerProbeState>,
    /// D118: whether it looked for new torrents, and the probe backfill when on.
    pub discover: bool,
    pub backfill: Option<WorkerBackfillState>,
}

struct Pending {
    item: DhtResult,
    _permit: Option<OwnedSemaphorePermit>,
    bytes: usize,
}

/// Rates for the heartbeat: counters at the previous call.
#[derive(Default)]
struct Snap {
    at: Option<Instant>,
    queries: u64,
    answered: u64,
    unique: u64,
    verified: u64,
}

pub struct Crawl {
    client: Client,
    opts: DhtOptions,
    queue: Mutex<FetchQueue>,
    /// Work for the collectors, and for [`source_loop`].
    notify: Notify,
    sources: Notify,
    lookups: LookupBudget,
    fetcher: Fetcher,
    c: Counters,
    health: Arc<Mutex<HealthStats>>,
    governor: Arc<Governor>,
    /// Upload buffer, in KiB units.
    buffer: Arc<Semaphore>,
    buffer_units: u32,
    screen_slots: Semaphore,
    dht: Mutex<Option<Dht>>,
    snap: Mutex<Snap>,
    max_results: usize,
    max_triage: AtomicUsize,
    /// The end of the last [`CAPPED_PAUSE`].
    capped_until: Mutex<Option<Instant>>,
    /// Whether the server answers.
    pub link: Link,
    /// True while it does not, or while the governor pauses: no new peer lookup or fetch (set
    /// by [`control`]).
    hold: watch::Sender<bool>,
    /// Header probes (D117): Some only on a worker with `MAGNETAR_PROBE=true`.
    prober: Option<Prober>,
    /// `MAGNETAR_DHT_DISCOVER` (D118): sample and triage what the node hears.
    discover: bool,
    /// Probe backfill (D118): Some with `MAGNETAR_PROBE_BACKFILL=true` (and probes on).
    backfill: Option<Backfill>,
}

fn probe_state(p: &Prober, connects: ConnectStats) -> WorkerProbeState {
    let s = p.stats();
    WorkerProbeState {
        upload: p.config().upload,
        started: s.started,
        ok: s.ok,
        partial: s.partial,
        choked: s.choked,
        no_pieces: s.no_pieces,
        failed: s.failed,
        skipped: s.skipped,
        bytes_in: s.bytes_in,
        uploaded: s.uploaded,
        files: s.files,
        verified_files: s.verified_files,
        surprises: s.surprises,
        connects: Some(connects),
    }
}

impl Crawl {
    fn enqueue(&self, item: FetchItem) {
        let sampled = item.source.is_some();
        if self.queue.lock().unwrap().push(item) {
            self.notify.notify_one();
            if sampled {
                self.sources.notify_one();
            }
        }
    }

    /// The next hash for a collector, and its lookup's room on the line when the ration let one
    /// through.
    fn next_collection(
        &self,
        dht: &Dht,
        jobs: &mpsc::Sender<Job>,
    ) -> Option<(FetchItem, Option<Unit>)> {
        let mut room = None;
        let item = self.queue.lock().unwrap().pop_for_collection(|| {
            // With every fetch busy, what a lookup finds would only wait.
            room = (jobs.capacity() > 0)
                .then(|| netledger::global().try_start(Kind::Lookup, LOOKUP_NODES))
                .flatten()
                .filter(|_| self.lookups.start(dht.query_rate(), Instant::now()));
            room.is_some()
        })?;
        Some((item, room))
    }

    fn collect_state(&self) -> WorkerCollectState {
        WorkerCollectState {
            method: self.opts.collect.as_str().into(),
            with_peers: get(&self.c.with_peers),
            from_source: get(&self.c.from_source),
            source_failed: get(&self.c.source_failed),
            looked_up: get(&self.c.looked_up),
            no_peers: get(&self.c.no_peers),
            sources: get(&self.c.sources),
            sources_given_up: get(&self.c.sources_given_up),
            lookups_waiting: self.queue.lock().unwrap().lookups_waiting() as u64,
            lookups_skipped: get(&self.c.lookups_skipped),
            capped: get(&self.c.triage_capped),
        }
    }

    /// Every peer of the source failed: they are often one, so the hash gets a lookup before it
    /// loses an attempt.
    fn lookup_after(&self, job: &Job, f: &FetchFailure) {
        let code = match job.failed {
            _ if !f.not_tried() => f.code(),
            Some(before) => before,
            // Found silent for another hash meanwhile: as if the source had had none.
            None if job.peers.iter().all(|a| self.fetcher.seems_dead(a)) => "no_peers",
            None => f.code(),
        };
        if job.failed.is_none() {
            add(&self.c.source_failed, 1);
        }
        self.queue.lock().unwrap().push_lookup(FetchItem {
            info_hash: job.info_hash,
            via: job.via,
            source: None,
            peer: None,
            leased: false,
            failed: Some(code),
            queued_at: Instant::now(),
        });
        self.notify.notify_one();
        // The lookup lane may have pushed one out.
        self.sources.notify_one();
    }

    /// A result without a dict, for a hash that is not with a fetch.
    fn no_dict(&self, info_hash: &[u8; 20], via: Via, code: &str) -> Pending {
        let item = DhtResult {
            sighted: hex::encode(info_hash),
            via: via_text(via).into(),
            peers_seen: 0,
            outcome: DhtOutcome::Failed { code: code.into() },
            probe: None,
        };
        if let Some(b) = &self.backfill {
            b.done(&item);
        }
        Pending {
            item,
            _permit: None,
            bytes: 64,
        }
    }

    /// The queue length that pauses sampling and triage: at most half the queue.
    fn queue_high(&self) -> usize {
        (self.opts.queue_cap / 2).clamp(1, QUEUE_HIGH)
    }

    /// The server's `max_triage` (hello). 0 = unknown. Never more than the queue has room for
    /// above [`Self::queue_high`].
    pub fn set_max_triage(&self, n: u32) {
        let n = match n as usize {
            0 => BATCH_MAX,
            n => n.min(BATCH_MAX),
        };
        self.max_triage
            .store(n.min(self.queue_high()), Ordering::Relaxed);
    }

    /// Resolves when the fetch queue has room for a triage answer; false on a stop.
    async fn queue_room(&self, stop: &mut watch::Receiver<bool>) -> bool {
        while self.queue.lock().unwrap().backlog() >= self.queue_high() {
            tokio::select! {
                _ = tokio::time::sleep(QUEUE_TICK) => {}
                _ = stop_requested(stop) => return false,
            }
        }
        true
    }

    /// Resolves when new work may start; false on a stop.
    async fn released(&self, stop: &mut watch::Receiver<bool>) -> bool {
        if !*self.hold.borrow() {
            return true;
        }
        let mut hold = self.hold.subscribe();
        tokio::select! {
            _ = async { let _ = hold.wait_for(|h| !*h).await; } => true,
            _ = stop_requested(stop) => false,
        }
    }

    /// The heartbeat's DHT section (rates since the previous call).
    pub fn state(&self) -> Option<WorkerDhtState> {
        let dht = self.dht.lock().unwrap().clone()?;
        let e = dht.stats();
        let f = self.fetcher.stats();
        let verified = f.ok + f.private + f.v2_only + f.invalid;
        let unique = get(&self.c.unique);
        let now = Instant::now();
        let mut s = self.snap.lock().unwrap();
        let secs =
            s.at.map_or(0.0, |a| now.duration_since(a).as_secs_f64())
                .max(1.0);
        let d = |a: u64, b: u64| a.saturating_sub(b) as f64;
        // Before: the queue's lock is held to the end of the next statement.
        let collect = self.collect_state();
        let st = WorkerDhtState {
            mode: match self.opts.mode {
                Mode::Polite => "polite",
                Mode::Aggressive => "aggressive",
            }
            .into(),
            nodes: dht.virtual_nodes() as u32,
            ports: dht.local_ports(),
            qps: d(e.queries_sent, s.queries) / secs,
            answered_share: if e.queries_sent > s.queries {
                d(e.answered, s.answered) / d(e.queries_sent, s.queries)
            } else {
                0.0
            },
            brake_active: e.brake_active,
            health_brakes: self.health.lock().unwrap().brakes,
            sampling_paused: !self.discover || dht.sample_share() <= 0.0,
            routing_nodes: e.routing.iter().sum::<usize>() as u64,
            pool: e.pool.size as u64,
            queue: self.queue.lock().unwrap().len() as u64,
            unique_per_min: d(unique, s.unique) * 60.0 / secs,
            metadata_per_min: d(verified, s.verified) * 60.0 / secs,
            upload_backlog: get(&self.c.upload_backlog),
            external_ip_known: e.external_ip_known,
            probe: self
                .prober
                .as_ref()
                .map(|p| probe_state(p, f.probe_connects)),
            discover: Some(self.discover),
            backfill: self.backfill.as_ref().map(Backfill::state),
            source: Some(e.source),
            connects: Some(f.connects),
            collect: Some(collect),
        };
        *s = Snap {
            at: Some(now),
            queries: e.queries_sent,
            answered: e.answered,
            unique,
            verified,
        };
        Some(st)
    }
}

fn via_text(v: Via) -> &'static str {
    match v {
        Via::Sample => "sample",
        Via::Announce => "announce",
        Via::GetPeers => "get_peers",
    }
}

async fn triage_loop(
    p: Arc<Crawl>,
    mut rx: mpsc::Receiver<Sighting>,
    batches: mpsc::Sender<Vec<Sighting>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut seen = SeenFilter::new(p.opts.bloom_bits, seen::DEFAULT_K, seen::ROTATE_EVERY);
    let mut batch: VecDeque<Sighting> = VecDeque::new();
    let mut flush_at = Instant::now() + BATCH_WAIT;
    // Hand over full requests (with `all`, the rest too), oldest first. False when the triage
    // task is behind: what it has no room for stays here.
    let hand = |batch: &mut VecDeque<Sighting>, all: bool| -> bool {
        let max = p.max_triage.load(Ordering::Relaxed);
        while batch.len() >= max || (all && !batch.is_empty()) {
            let Ok(room) = batches.try_reserve() else {
                return false;
            };
            room.send(batch.drain(..max.min(batch.len())).collect());
        }
        true
    };
    loop {
        tokio::select! {
            s = rx.recv() => match s {
                Some(s) => {
                    add(&p.c.sightings, 1);
                    if let Some(g) = &p.opts.geo {
                        g.dht_node(s.from, magnetar_core::now());
                    }
                    if !p.discover {
                        // D118: no new finds; an announce may still help a queued backfill hash.
                        if let (Via::Announce, Some(peer)) = (s.via, s.peer) {
                            let _ = p.queue.lock().unwrap().attach_announce(s.info_hash, peer, Instant::now());
                        }
                    } else if get(&p.c.triage_waiting) >= TRIAGE_BACKLOG_MAX as u64 {
                        add(&p.c.triage_dropped, 1);
                    } else if seen.check_and_insert(&s.info_hash, Instant::now()) {
                        add(&p.c.unique, 1);
                        if batch.is_empty() {
                            flush_at = Instant::now() + BATCH_WAIT;
                        }
                        batch.push_back(s);
                        add(&p.c.triage_waiting, 1);
                        hand(&mut batch, false);
                    } else if let (Via::Announce, Some(peer)) = (s.via, s.peer) {
                        // A live peer for a hash we may be holding (D93).
                        let _ = p.queue.lock().unwrap().attach_announce(s.info_hash, peer, Instant::now());
                    }
                }
                None => break,
            },
            _ = tokio::time::sleep_until(flush_at), if !batch.is_empty() => {
                if !hand(&mut batch, true) {
                    flush_at = Instant::now() + Duration::from_millis(200);
                }
            }
            _ = stop_requested(&mut stop) => break,
        }
    }
}

/// Asks the server about each batch (one request at a time) and queues what it hands out. A batch
/// first waits for room in the fetch queue: what overflows it is leased to this worker and in its
/// seen filter, so nobody would fetch it for hours. That wait is between batches only, never with
/// a request unanswered: the lookups that drain the queue stop when the [`Link`] is down. At a
/// stop the rest is not asked: the server would lease hashes to a worker that is gone.
async fn triage_task(
    p: Arc<Crawl>,
    mut rx: mpsc::Receiver<Vec<Sighting>>,
    abort: Abort,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        let batch = tokio::select! {
            b = rx.recv() => match b {
                Some(b) => b,
                None => return,
            },
            _ = stop_requested(&mut stop) => return,
        };
        if !p.queue_room(&mut stop).await || !triage_batch(&p, batch, &abort, &mut stop).await {
            return;
        }
    }
}

/// Send one batch until the server has answered for every hash in it: again after a failure
/// (network, 5xx, a refusal that is not about the body), in halves when the body is refused. A
/// single hash is given up only when the server refuses it and takes a request without it; it
/// stays in the seen filter, as it would be refused again. False: the worker stops.
async fn triage_batch(
    p: &Crawl,
    batch: Vec<Sighting>,
    abort: &Abort,
    stop: &mut watch::Receiver<bool>,
) -> bool {
    // D105: node counts, AS names (once, with the first request that passes).
    let (mut geo_nodes, mut as_names) = p
        .opts
        .geo
        .as_ref()
        .map_or_else(Default::default, |g| g.take_upload());
    // Pieces still to ask about, the next one last.
    let mut todo = vec![batch];
    let mut retry = false;
    let mut wait = TRIAGE_RETRY;
    while let Some(mut piece) = todo.pop() {
        let req = TriageRequest {
            items: triage_items(p, &piece),
            retry,
            geo_nodes,
            as_names,
        };
        p.link.asking(Ask::Triage, Instant::now());
        let mut e = match p.client.post::<_, TriageResponse>(TRIAGE, &req).await {
            Ok(r) => {
                p.link.answered(Ask::Triage);
                triage_answer(p, piece, &r);
                (geo_nodes, as_names) = Default::default();
                wait = TRIAGE_RETRY;
                continue;
            }
            Err(e) => e,
        };
        (geo_nodes, as_names) = (req.geo_nodes, req.as_names);
        add(&p.c.triage_errors, 1);
        if e.refuses_body() {
            if piece.len() > 1 {
                tracing::warn!(
                    "worker: triage of {} hashes: {e}; sending it in halves",
                    piece.len()
                );
                let second = piece.split_off(piece.len() / 2);
                todo.push(second);
                todo.push(piece);
                continue;
            }
            if !(geo_nodes.is_empty() && as_names.is_empty()) {
                // Counts for the map: not worth a hash.
                (geo_nodes, as_names) = Default::default();
                todo.push(piece);
                continue;
            }
            // This hash, or every request?
            let empty = TriageRequest::default();
            match p.client.post::<_, TriageResponse>(TRIAGE, &empty).await {
                Ok(_) => {
                    p.link.answered(Ask::Triage);
                    p.c.triage_waiting.fetch_sub(1, Ordering::Relaxed);
                    add(&p.c.triage_refused, 1);
                    tracing::warn!("worker: triage: the server refuses one hash, dropped: {e}");
                    continue;
                }
                Err(x) => e = x,
            }
        }
        if e.is_fatal() {
            abort.fatal(&e);
            return false;
        }
        if wait == TRIAGE_RETRY || get(&p.c.triage_errors).is_multiple_of(20) {
            tracing::warn!("worker: triage: {e}; keeping the batch and retrying");
        }
        // The answer may be what got lost.
        retry |= e.is_retryable();
        todo.push(piece);
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = stop_requested(stop) => return false,
        }
        wait = (wait * 2).min(TRIAGE_RETRY_MAX);
    }
    true
}

fn triage_items(p: &Crawl, batch: &[Sighting]) -> Vec<TriageItem> {
    // D105: codes of the telling nodes, never their addresses.
    let geo = match &p.opts.geo {
        Some(g) => g.dht_hashes(batch.iter().map(|s| s.from), false),
        None => Vec::new(),
    };
    batch
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let code = geo.get(i).copied().flatten();
            TriageItem {
                h: hex::encode(s.info_hash),
                via: via_text(s.via).into(),
                // "" = resolved, not in the database (counted as unknown).
                cc: code.map(|c| c.cc_text()),
                asn: code.and_then(|c| c.asn()),
            }
        })
        .collect()
}

/// The server answered for `batch`: queue what it handed out, announced hashes first.
fn triage_answer(p: &Crawl, mut batch: Vec<Sighting>, resp: &TriageResponse) {
    let n = batch.len() as u64;
    add(&p.c.triaged, n);
    p.c.triage_waiting.fetch_sub(n, Ordering::Relaxed);
    add(&p.c.triage_known, u64::from(resp.known));
    add(&p.c.triage_blocked, u64::from(resp.blocked));
    if resp.capped > 0 {
        if get(&p.c.triage_capped) == 0 {
            tracing::warn!(
                "worker: the server takes no more new hashes from this worker this hour \
                 (its MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR); sampling pauses whenever that happens"
            );
        }
        add(&p.c.triage_capped, resp.capped.into());
        // What other nodes ask us for goes on coming during a pause, and must not prolong it for good.
        if batch.iter().any(|s| s.via == Via::Sample) {
            *p.capped_until.lock().unwrap() = Some(Instant::now() + CAPPED_PAUSE);
        }
    }
    let fetch: HashSet<[u8; 20]> = resp.fetch.iter().filter_map(|h| parse_hash(h)).collect();
    add(&p.c.queued, fetch.len() as u64);
    let now = Instant::now();
    let mut done = HashSet::new();
    batch.sort_by_key(|s| s.via != Via::Announce);
    for s in batch {
        if fetch.contains(&s.info_hash) && done.insert(s.info_hash) {
            p.enqueue(FetchItem {
                info_hash: s.info_hash,
                via: s.via,
                source: s.source,
                peer: s.peer,
                leased: false,
                failed: None,
                queued_at: now,
            });
        }
    }
}

struct Job {
    info_hash: [u8; 20],
    via: Via,
    peers: Vec<SocketAddrV4>,
    /// How the source's peers failed, when these are other ones.
    failed: Option<&'static str>,
    /// If these fail too, a lookup comes before the hash is given up ([`Crawl::lookup_after`]).
    lookup_left: bool,
}

async fn collector(
    p: Arc<Crawl>,
    dht: Dht,
    jobs: mpsc::Sender<Job>,
    out: mpsc::Sender<Pending>,
    mut stop: watch::Receiver<bool>,
) {
    let want = p.opts.peers_per_hash.max(1);
    loop {
        if !p.released(&mut stop).await {
            return;
        }
        let Some((mut item, room)) = p.next_collection(&dht, &jobs) else {
            tokio::select! {
                _ = p.notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = stop_requested(&mut stop) => return,
            }
            continue;
        };
        // An announcer that did not answer lately (behind NAT, announcing hash after hash):
        // ask the DHT for other peers instead.
        let announcer = item.peer.filter(|a| !p.fetcher.seems_dead(a));
        let rationed = room.is_some();
        let room = match (room, announcer) {
            (Some(room), _) => room,
            (None, Some(_)) => Unit::free(),
            (None, None) => {
                let ledger = netledger::global();
                let room = tokio::select! {
                    r = ledger.start(Kind::Lookup, LOOKUP_NODES, LOOKUP_ROOM_WAIT) => r,
                    _ = stop_requested(&mut stop) => return,
                };
                let Some(room) = room else {
                    // Back in the queue: nobody was asked.
                    let mut q = p.queue.lock().unwrap();
                    item.peer = q.collected(&item.info_hash).or(item.peer);
                    q.push(item);
                    continue;
                };
                room
            }
        };
        let (hash, from) = (item.info_hash, item.source);
        let c = tokio::select! {
            c = collect_peers_within(&dht, hash, announcer, from, LOOKUP_BUDGET, want, &room) => c,
            _ = stop_requested(&mut stop) => return,
        };
        drop(room);
        p.lookups.settle(c.queries, rationed);
        add(&p.c.looked_up, c.looked_up.into());
        let mut peers = c.peers;
        let mut via = item.via;
        if let Some(peer) = p.queue.lock().unwrap().collected(&item.info_hash)
            && dht.allows(&peer)
        {
            peers.retain(|x| *x != peer);
            peers.insert(0, peer);
            via = Via::Announce;
        }
        if item.failed.is_some() {
            // Not the peers that failed for it already.
            peers.retain(|a| !p.fetcher.seems_dead(a));
        } else {
            // (The others were counted when their source had peers.)
            add(&p.c.collected, 1);
            let found = if peers.is_empty() {
                &p.c.no_peers
            } else {
                &p.c.with_peers
            };
            add(found, 1);
        }
        if peers.is_empty() {
            let code = if c.cut_short { "not_tried" } else { "no_peers" };
            let r = p.no_dict(&item.info_hash, via, item.failed.unwrap_or(code));
            if out.send(r).await.is_err() {
                return;
            }
            continue;
        }
        add(&p.c.from_source, c.from_source.into());
        let job = Job {
            info_hash: item.info_hash,
            via,
            peers,
            failed: item.failed,
            // It waited for a lookup, and was announced first.
            lookup_left: item.failed.is_some() && !c.looked_up,
        };
        tokio::select! {
            r = jobs.send(job) => if r.is_err() { return },
            _ = stop_requested(&mut stop) => return,
        }
    }
}

/// Gives every node with sampled hashes a task of its own ([`ask_source`]), the newest first, at
/// most `source_nodes` at once, and reports the hashes that fell out of the lookup lane.
async fn source_loop(
    p: Arc<Crawl>,
    dht: Dht,
    jobs: mpsc::Sender<Job>,
    out: mpsc::Sender<Pending>,
    mut stop: watch::Receiver<bool>,
) {
    let mut asking = JoinSet::new();
    loop {
        while asking.try_join_next().is_some() {}
        let skipped = p.queue.lock().unwrap().take_skipped();
        for item in skipped {
            add(&p.c.lookups_skipped, 1);
            let r = p.no_dict(&item.info_hash, item.via, "not_tried");
            tokio::select! {
                r = out.send(r) => if r.is_err() { return },
                _ = stop_requested(&mut stop) => return,
            }
        }
        if !*p.hold.borrow()
            && asking.len() < p.opts.source_nodes.max(1)
            && let Some(src) = p.queue.lock().unwrap().next_source()
        {
            asking.spawn(ask_source(
                p.clone(),
                dht.clone(),
                src,
                jobs.clone(),
                stop.clone(),
            ));
            continue;
        }
        tokio::select! {
            _ = p.sources.notified() => {}
            Some(_) = asking.join_next() => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = stop_requested(&mut stop) => return,
        }
    }
}

/// One node's turn: ask it for the peers of each hash it named. It ends when none is left, or
/// when the node is not worth more; the rest then waits for a lookup.
async fn ask_source(
    p: Arc<Crawl>,
    dht: Dht,
    src: SocketAddrV4,
    jobs: mpsc::Sender<Job>,
    mut stop: watch::Receiver<bool>,
) {
    add(&p.c.sources, 1);
    let mut node = SourceNode::new(&dht, src, SOURCE_TIME);
    loop {
        if !p.released(&mut stop).await {
            return;
        }
        let Some(mut item) = p.queue.lock().unwrap().next_of(&src) else {
            return;
        };
        let info_hash = item.info_hash;
        let asked = tokio::select! {
            a = async {
                // Mostly free: it was sampled minutes ago at most.
                let _room = netledger::global().one(Kind::Source, (*src.ip()).into()).await;
                node.ask(info_hash).await
            } => a,
            _ = stop_requested(&mut stop) => return,
        };
        let gave_up = asked == Asked::GaveUp;
        let mut peers = match asked {
            Asked::Peers(v) => v,
            Asked::NoPeers | Asked::GaveUp => Vec::new(),
        };
        if peers.iter().all(|a| p.fetcher.seems_dead(a)) {
            peers.clear();
        }
        let from_source = !peers.is_empty();
        let job = {
            let mut q = p.queue.lock().unwrap();
            // Somebody announced it meanwhile.
            if let Some(peer) = q.collected(&info_hash).filter(|a| dht.allows(a)) {
                item.via = Via::Announce;
                item.peer = Some(peer);
                if from_source {
                    peers.retain(|x| *x != peer);
                    peers.insert(0, peer);
                }
            }
            if from_source {
                Some(Job {
                    info_hash,
                    via: item.via,
                    peers,
                    failed: item.failed,
                    lookup_left: true,
                })
            } else {
                if item.peer.is_some() {
                    q.push(item);
                } else {
                    q.push_lookup(item);
                }
                None
            }
        };
        if gave_up {
            add(&p.c.sources_given_up, 1);
            p.queue.lock().unwrap().leave(&src);
        }
        let Some(job) = job else {
            p.notify.notify_one();
            // The lookup lane may have pushed one out.
            p.sources.notify_one();
            if gave_up {
                return;
            }
            continue;
        };
        if job.failed.is_none() {
            add(&p.c.collected, 1);
            add(&p.c.with_peers, 1);
            add(&p.c.from_source, 1);
        }
        // Fetches busy: every node waits here alike, and it is not this one's time.
        tokio::select! {
            r = jobs.send(job) => if r.is_err() { return },
            _ = stop_requested(&mut stop) => return,
        }
    }
}

/// What a header probe needs from the verified dict (D117).
struct ProbeSeed {
    raw: Arc<[u8]>,
    files: Vec<InfoFile>,
}

/// A screened result, and the probe input when this torrent may be probed.
struct Screened {
    outcome: DhtOutcome,
    seed: Option<ProbeSeed>,
}

/// The verdict on a fetched dict: the classifier's screening flag turns the context tier on.
fn screen_fetched(
    screen: &dyn Screen,
    name: &str,
    files: &[TorrentFile],
    all_names: &[String],
) -> Verdict {
    let class = classify::classify(name, files);
    screen.verdict(all_names, class.screen_adult())
}

/// Classify and screen a verified dict here, before anything leaves the machine. With probes
/// on, also decide whether the torrent may be probed: one that passed the blocklist (D117;
/// adult and private included since D119), with a dict of at most [`probe::MAX_DICT`].
fn outcome_item(p: &Crawl, job: &Job, outcome: Outcome) -> Option<Screened> {
    let skip = |why: Skip| {
        if let Some(pr) = &p.prober {
            pr.skip(why);
        }
    };
    let mut seed = None;
    let outcome = match outcome {
        Outcome::Ok(f) => {
            let Some(screen) = p.opts.screen.as_deref() else {
                // No blocklist loaded: nothing named may leave (fail closed). The server's
                // lease brings the hash back later.
                add(&p.c.unscreened, 1);
                skip(Skip::NoBlocklist);
                return None;
            };
            let files: Vec<TorrentFile> = f
                .info
                .files
                .iter()
                .map(|x| TorrentFile {
                    path: x.path.replace('\0', ""),
                    size: Some(x.size),
                })
                .collect();
            match screen_fetched(screen, &f.info.name, &files, &f.info.all_names) {
                Verdict::Block(tier) => {
                    add(&p.c.blocked_here, 1);
                    skip(Skip::Blocklist);
                    DhtOutcome::Blocked {
                        v1: (f.v1 != job.info_hash).then(|| hex::encode(f.v1)),
                        tier: tier.as_str().into(),
                        rule_version: screen.rule_version(),
                    }
                }
                Verdict::Allow => {
                    let raw = f.raw.as_deref()?;
                    if p.prober.is_some() {
                        // D119: adult and BEP 27 private dicts are probed like any other.
                        if raw.len() > probe::MAX_DICT {
                            skip(Skip::BigDict);
                        } else {
                            seed = Some(ProbeSeed {
                                raw: Arc::from(raw),
                                files: f.info.files.clone(),
                            });
                        }
                    }
                    DhtOutcome::Metadata {
                        raw: data_encoding::BASE64.encode(raw),
                    }
                }
            }
        }
        Outcome::Private => DhtOutcome::Private,
        Outcome::V2Only => DhtOutcome::V2Only,
        Outcome::Invalid(e) => DhtOutcome::Invalid {
            code: e.code().into(),
        },
    };
    Some(Screened { outcome, seed })
}

/// Further peers for a probe: those that took our handshake for this hash first, then the
/// rest of the DHT's list; never the hand-off peer itself. Every known address, deduped: no
/// cap (D143; the 16-address cut of D142 left empty probes with stale lists). The inputs are
/// already bounded (`answered` holds at most 64, the DHT list is the lookup's own).
fn probe_peers(h: &Handoff, found: &[SocketAddrV4]) -> Vec<SocketAddrV4> {
    probe_candidates(h.conn.addr, &h.answered, found)
}

fn probe_candidates(
    first: SocketAddrV4,
    answered: &[SocketAddrV4],
    found: &[SocketAddrV4],
) -> Vec<SocketAddrV4> {
    let mut seen: HashSet<SocketAddrV4> = HashSet::from([first]);
    answered
        .iter()
        .chain(found)
        .filter(|a| seen.insert(**a))
        .copied()
        .collect()
}

/// The worker-side gates of a probe (D117), in order: no brake (router health, answered
/// share or pressure brake on the fetcher), no memory / conntrack pressure, then a slot under
/// `MAGNETAR_PROBE_PARALLEL` and the `MAGNETAR_PROBE_PER_MIN` pace. Each refusal is counted.
fn probe_slot(p: &Crawl, prober: &Prober) -> Option<probe::ProbeSlot> {
    if !probe_allowed(p, prober) {
        return None;
    }
    prober.try_slot()
}

/// The brake and pressure gates of [`probe_slot`], each refusal counted.
/// One line per probe at debug level, target `probe_diag` (`RUST_LOG=info,probe_diag=debug`):
/// codes and counts only, never a hash, name or address (docs/PROBES.md, Diagnostics).
fn log_probe_diag(r: &ProbeResult, src: &str) {
    if !tracing::enabled!(target: "probe_diag", tracing::Level::DEBUG) {
        return;
    }
    tracing::debug!(target: "probe_diag", "{}", probe_diag_line(r, src));
}

fn log_probe_skip(why: &str) {
    tracing::debug!(target: "probe_diag", "kind=skip why={why}");
}

fn probe_diag_line(r: &ProbeResult, src: &str) -> String {
    fn pairs<K: std::fmt::Display, V: std::fmt::Display>(v: &[(K, V)]) -> String {
        if v.is_empty() {
            return "-".into();
        }
        v.iter()
            .map(|(k, n)| format!("{k}:{n}"))
            .collect::<Vec<_>>()
            .join(",")
    }
    fn ms(v: Option<u64>) -> String {
        v.map_or_else(|| "-".into(), |m| m.to_string())
    }
    let d = &r.diag;
    format!(
        "kind=probe src={src} status={} end={} late={} ms={} whole={} piece_kib={} targets={} \
         results={} cut={} no_bytes={} no_det={} low_conf={} struck={} first_byte_ms={} \
         unchoke_ms={} handoff_choked={} connects={} max_alive={} cap_blocked={} \
         cand_left={} drops={} choke_expired={} pex_msgs={} pex_added={} pex_ok={} bytes_in={} \
         incomplete={}",
        r.status.code(),
        d.end,
        d.late,
        d.ms,
        d.whole,
        d.piece_len / 1024,
        d.targets,
        r.files.len(),
        d.cut,
        d.no_bytes,
        d.no_detection,
        pairs(&d.low_conf),
        d.struck,
        ms(d.first_byte_ms),
        ms(d.unchoke_ms),
        d.handoff_choked,
        pairs(&d.connects),
        d.max_alive,
        d.cap_blocked,
        d.candidates_left,
        pairs(&d.drops),
        d.choke_expired,
        d.pex_msgs,
        d.pex_added,
        d.pex_ok,
        r.bytes_in,
        r.incomplete,
    )
}

fn probe_allowed(p: &Crawl, prober: &Prober) -> bool {
    if p.fetcher.braked() || p.fetcher.brake_level() > 0 {
        prober.skip(Skip::Brake);
        return false;
    }
    if p.governor.slowed() {
        prober.skip(Skip::Pressure);
        return false;
    }
    true
}

fn cpu<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

async fn fetch_worker(
    p: Arc<Crawl>,
    jobs: Arc<tokio::sync::Mutex<mpsc::Receiver<Job>>>,
    out: mpsc::Sender<Pending>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        let job = tokio::select! {
            j = async { jobs.lock().await.recv().await } => match j {
                Some(j) => j,
                None => return,
            },
            _ = stop_requested(&mut stop) => return,
        };
        if !p.released(&mut stop).await {
            return;
        }
        // With probes on, a verified dict comes with its connection (D117).
        let (result, handoff) = tokio::select! {
            r = async {
                if p.prober.is_some() {
                    p.fetcher.fetch_with_handoff(job.info_hash, &job.peers).await
                } else {
                    (p.fetcher.fetch(job.info_hash, &job.peers).await, None)
                }
            } => r,
            _ = stop_requested(&mut stop) => return,
        };
        let (outcome, seed) = match result {
            Ok(o) => {
                add(&p.c.verified, 1);
                let Ok(_slot) = p.screen_slots.acquire().await else {
                    return;
                };
                match cpu(|| outcome_item(&p, &job, o)) {
                    Some(s) => (s.outcome, s.seed),
                    None => {
                        if let Some(b) = &p.backfill {
                            b.drop_hash(&job.info_hash);
                        }
                        continue;
                    }
                }
            }
            Err(f) if f.oversize => (DhtOutcome::Oversize, None),
            Err(f) if job.lookup_left => {
                p.lookup_after(&job, &f);
                continue;
            }
            Err(f) => (
                DhtOutcome::Failed {
                    code: f.code().into(),
                },
                None,
            ),
        };
        let had_dict = seed.is_some();
        // Not probed: the connection closes now (its permit goes back to the fetcher).
        let probe_input = match (seed, handoff, &p.prober) {
            (Some(seed), Some(h), Some(_)) => Some((seed, h)),
            (Some(_), None, Some(pr)) => {
                pr.skip(Skip::NoHandoff);
                None
            }
            _ => None,
        };
        let bytes = match &outcome {
            DhtOutcome::Metadata { raw } => raw.len() + 128,
            _ => 128,
        };
        // A dict waits for room in the upload buffer (this is what bounds the memory).
        let units = (bytes / 1024).max(1).min(p.buffer_units as usize) as u32;
        let permit = tokio::select! {
            r = p.buffer.clone().acquire_many_owned(units) => match r {
                Ok(x) => x,
                Err(_) => return,
            },
            _ = stop_requested(&mut stop) => return,
        };
        let pending = Pending {
            item: DhtResult {
                sighted: hex::encode(job.info_hash),
                via: via_text(job.via).into(),
                peers_seen: job.peers.len() as u32,
                outcome,
                probe: None,
            },
            _permit: Some(permit),
            bytes,
        };
        // D118: a leased backfill hash waits for its probe's slot and turn (bounded) instead
        // of being skipped; the brake and pressure gates still apply.
        let backfill = p.backfill.as_ref().is_some_and(|b| b.has(&job.info_hash));
        if backfill {
            if had_dict && probe_input.is_none() && p.prober.is_some() {
                log_probe_skip("no_handoff");
            }
            let waiting = probe_input.and_then(|(seed, h)| {
                let prober = p.prober.clone()?;
                let ok = probe_allowed(&p, &prober);
                if !ok {
                    log_probe_skip("gate");
                }
                ok.then_some((prober, seed, h))
            });
            let (p2, out, mut stop) = (p.clone(), out.clone(), stop.clone());
            tokio::spawn(async move {
                let mut pending = pending;
                if let Some((prober, seed, h)) = waiting {
                    let pj = ProbeJob {
                        info_hash: job.info_hash,
                        raw: seed.raw,
                        files: seed.files,
                        peers: probe_peers(&h, &job.peers),
                        conn: Some(h.conn),
                    };
                    tokio::select! {
                        r = async {
                            let slot = tokio::time::timeout(BACKFILL_SLOT_WAIT, prober.slot()).await.ok()?;
                            Some(prober.probe(slot, pj).await)
                        } => match r {
                            Some(r) => {
                                log_probe_diag(&r, "backfill");
                                if let Some(rep) = crate::probes::report_of(&r) {
                                    pending.bytes += serde_json::to_vec(&rep).map_or(0, |b| b.len());
                                    pending.item.probe = Some(rep);
                                }
                            }
                            None => {
                                log_probe_skip("slot_wait");
                                prober.skip(Skip::Busy);
                            }
                        },
                        _ = stop_requested(&mut stop) => {}
                    }
                }
                if let Some(b) = &p2.backfill {
                    b.done(&pending.item);
                }
                let _ = out.send(pending).await;
            });
            continue;
        }
        let probe = probe_input.and_then(|(seed, h)| {
            let prober = p.prober.clone()?;
            let slot = probe_slot(&p, &prober)?;
            Some((prober, slot, seed, h))
        });
        let Some((prober, slot, seed, h)) = probe else {
            if out.send(pending).await.is_err() {
                return;
            }
            continue;
        };
        let pj = ProbeJob {
            info_hash: job.info_hash,
            raw: seed.raw,
            files: seed.files,
            peers: probe_peers(&h, &job.peers),
            conn: Some(h.conn),
        };
        // The probe runs beside the fetches (bounded by the prober's slots and its session
        // cap); the dict waits for it, never longer, and goes without it on a stop.
        let (out, mut stop) = (out.clone(), stop.clone());
        tokio::spawn(async move {
            let mut pending = pending;
            tokio::select! {
                r = prober.probe(slot, pj) => {
                    log_probe_diag(&r, "live");
                    if let Some(rep) = crate::probes::report_of(&r) {
                        pending.bytes += serde_json::to_vec(&rep).map_or(0, |b| b.len());
                        pending.item.probe = Some(rep);
                    }
                }
                _ = stop_requested(&mut stop) => {}
            }
            let _ = out.send(pending).await;
        });
    }
}

async fn upload(p: &Crawl, batch: &mut Vec<Pending>, abort: &Abort) {
    if batch.is_empty() {
        return;
    }
    let pending = std::mem::take(batch);
    let n = pending.len() as u64;
    let mut permits = Vec::with_capacity(pending.len());
    let mut items = Vec::with_capacity(pending.len());
    for x in pending {
        items.push(x.item);
        permits.push(x._permit);
    }
    send_results(&p.client, &p.link, items, abort, &p.c, n).await;
    drop(permits);
}

/// Longest wait between two tries of the same upload.
const UPLOAD_RETRY_MAX: Duration = Duration::from_secs(60);

/// Send `items` until the server has taken them. A transient failure (network, 408, 429,
/// 5xx) is retried with backoff: never given up while running (the hashes' server leases
/// would expire for nothing), and the buffer fills meanwhile so fetching waits. A refused
/// body (D113: 413 too large, 400, any other 4xx) would be refused again: it is split in
/// halves, and a single refused item is dropped with a warning (its server lease expires and
/// the hash comes due again there), so one bad item can never stall the uploads.
async fn send_results(
    client: &Client,
    link: &Link,
    items: Vec<DhtResult>,
    abort: &Abort,
    c: &Counters,
    n: u64,
) {
    // Pieces still to send, the next one last.
    let mut todo: Vec<Vec<DhtResult>> = vec![items];
    while let Some(items) = todo.pop() {
        let body = DhtResults { items };
        add(&c.upload_requests, 1);
        let mut wait = Duration::from_secs(1);
        loop {
            link.asking(Ask::Upload, Instant::now());
            match client.post::<_, DhtAck>(DHT_RESULTS, &body).await {
                Ok(a) => {
                    link.answered(Ask::Upload);
                    add(&c.uploaded, body.items.len() as u64);
                    add(&c.server_stored, u64::from(a.stored));
                    add(&c.server_not_new, u64::from(a.not_new));
                    add(&c.server_blocked, u64::from(a.blocked));
                    add(&c.server_rejected, u64::from(a.rejected));
                    add(&c.server_ignored, u64::from(a.ignored));
                    break;
                }
                Err(e) if e.is_fatal() => {
                    abort.fatal(&e);
                    return;
                }
                Err(e) if !e.is_retryable() => {
                    link.answered(Ask::Upload);
                    add(&c.upload_errors, 1);
                    let mut items = body.items;
                    if items.len() > 1 {
                        tracing::warn!(
                            "worker: upload of {} results refused: {e}; sending it in halves",
                            items.len()
                        );
                        let second = items.split_off(items.len() / 2);
                        todo.push(second);
                        todo.push(items);
                    } else {
                        add(&c.upload_dropped, items.len() as u64);
                        tracing::warn!(
                            "worker: result for {} refused by the server, dropped: {e}",
                            items.first().map_or("?", |i| i.sighted.as_str())
                        );
                    }
                    break;
                }
                Err(e) => {
                    add(&c.upload_errors, 1);
                    if get(&c.upload_errors).is_multiple_of(20) || wait.as_secs() <= 1 {
                        tracing::warn!("worker: upload: {e}; retrying");
                    }
                    if abort.stopping() && wait >= Duration::from_secs(8) {
                        tracing::warn!(
                            "worker: stopping with {n} results not uploaded (their leases expire)"
                        );
                        return;
                    }
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(UPLOAD_RETRY_MAX);
                }
            }
        }
    }
}

/// Batches results into uploads (≤ `max_results` items, ≤ 4 MiB of dicts, or 2 s). Runs until
/// every sender is gone, so results finished before a stop are still sent.
async fn uploader(p: Arc<Crawl>, mut rx: mpsc::Receiver<Pending>, abort: Abort) {
    let mut batch: Vec<Pending> = Vec::new();
    let mut bytes = 0usize;
    let mut flush_at = Instant::now() + UPLOAD_WAIT;
    loop {
        tokio::select! {
            r = rx.recv() => match r {
                Some(x) => {
                    if batch.is_empty() {
                        flush_at = Instant::now() + UPLOAD_WAIT;
                    }
                    if !batch.is_empty() && bytes + x.bytes > UPLOAD_BYTES {
                        upload(&p, &mut batch, &abort).await;
                        bytes = 0;
                    }
                    bytes += x.bytes;
                    batch.push(x);
                    p.c.upload_backlog.store(batch.len() as u64, Ordering::Relaxed);
                    if batch.len() >= p.max_results {
                        upload(&p, &mut batch, &abort).await;
                        bytes = 0;
                    }
                }
                None => break,
            },
            _ = tokio::time::sleep_until(flush_at), if !batch.is_empty() => {
                upload(&p, &mut batch, &abort).await;
                bytes = 0;
            }
        }
        p.c.upload_backlog
            .store(batch.len() as u64, Ordering::Relaxed);
    }
    upload(&p, &mut batch, &abort).await;
}

/// Hysteresis: on from `high`, off again from `low`.
fn over(was: bool, n: usize, low: usize, high: usize) -> bool {
    if was { n > low } else { n >= high }
}

/// Sampling share, holds and brakes: queue backpressure (D62), the triage backlog, the server's
/// hourly cap, the governor
/// (D100: memory, connection tracking, packet loss) and whether the server answers at all ([`Link`]).
async fn control(p: Arc<Crawl>, dht: Dht, mut stop: watch::Receiver<bool>) {
    let high = p.queue_high();
    let low = high / 2;
    let (mut queue_paused, mut triage_behind, mut was_down) = (false, false, false);
    let mut was_lossy = false;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(CONTROL_EVERY) => {}
            _ = stop_requested(&mut stop) => return,
        }
        let len = p.queue.lock().unwrap().backlog();
        queue_paused = over(queue_paused, len, low, high);
        let waiting = get(&p.c.triage_waiting) as usize;
        triage_behind = over(triage_behind, waiting, TRIAGE_LOW, TRIAGE_HIGH);
        let now = Instant::now();
        let capped = p.capped_until.lock().unwrap().is_some_and(|t| now < t);
        let down = p.link.down(now);
        // The governor logs its own pauses.
        let pause = p.governor.paused();
        let stopped = pause.is_some();
        p.hold.send_replace(down || stopped);
        p.fetcher.set_hold(down || stopped);
        let lossy = pause == Some("dns_loss");
        if lossy && !was_lossy {
            p.fetcher.line_fault();
        }
        was_lossy = lossy;
        if std::mem::replace(&mut was_down, down) != down {
            if down {
                tracing::warn!(
                    "worker: the server does not answer: no sampling, lookups or fetches until it does"
                );
            } else {
                tracing::info!("worker: the server answers again: crawling goes on");
            }
        }
        if down {
            add(&p.c.held_ms, CONTROL_EVERY.as_millis() as u64);
        }
        let pressure = p.governor.pressure();
        let paused = queue_paused || triage_behind || capped || down || stopped || pressure;
        if paused {
            add(&p.c.paused_ms, CONTROL_EVERY.as_millis() as u64);
        }
        let share = if paused { 0.0 } else { 1.0 };
        if p.discover && dht.sample_share() != share {
            dht.set_sample_share(share);
        }
        if p.governor.slowed() {
            let brake = if pressure || p.governor.conntrack_full() {
                PRESSURE_BRAKE
            } else {
                PAUSE_BRAKE
            };
            let until = Instant::now() + brake;
            dht.brake_until(until);
            p.fetcher.brake_until(until);
        }
    }
}

fn save_state(dir: &std::path::Path, dht: &Dht, ports: &[u16]) {
    if let Err(e) = state::save(
        dir,
        dht.identity().as_ref(),
        ports,
        &dht.nodes_to_save(1000),
    ) {
        tracing::warn!("worker: saving DHT state: {e}");
    }
}

pub struct CrawlSetup {
    pub opts: DhtOptions,
    pub state_dir: PathBuf,
    pub upload_buffer: usize,
    pub max_results: usize,
    /// The server's `max_triage` (hello); 0 = unknown.
    pub max_triage: u32,
    /// How long the server may leave a request unanswered before crawling pauses ([`Link`]).
    pub link_grace: Duration,
    /// Header probes (D117): None = off (the default; never on the main server).
    pub probe: Option<ProbeConfig>,
    /// `MAGNETAR_DHT_DISCOVER` (D118): false = no sampler, no triage.
    pub discover: bool,
    /// `MAGNETAR_PROBE_BACKFILL` (D118): lease indexed torrents and probe them (needs `probe`).
    pub backfill: bool,
    /// The server's lease length (hello), for the feeder's view of when a lease ends.
    pub lease_secs: u64,
}

/// Lease backfill hashes while fewer than half of [`Backfill::cap`] are in the worker, and
/// queue them for peer collection like triaged hashes (D118). No lease under a brake or
/// memory / conntrack pressure. A hash whose lease ended while it was still queued (an
/// overflowing queue) is forgotten here; the server hands it out again.
async fn backfill_feeder(p: Arc<Crawl>, abort: Abort, mut stop: watch::Receiver<bool>) {
    let Some(b) = &p.backfill else { return };
    loop {
        let now = Instant::now();
        b.out.lock().unwrap().retain(|_, until| *until > now);
        let outstanding = b.out.lock().unwrap().len();
        let busy = outstanding * 2 > b.cap
            || *p.hold.borrow()
            || p.fetcher.braked()
            || p.fetcher.brake_level() > 0
            || p.governor.slowed();
        let pause = if busy {
            BACKFILL_TICK
        } else {
            let ask = LeaseRequest {
                max: (b.cap - outstanding) as u32,
                ..Default::default()
            };
            match p.client.post::<_, ProbeLease>(PROBE_LEASE, &ask).await {
                Ok(l) => {
                    let ttl = (l.expires_at - magnetar_core::now()).max(1) as u64;
                    let until = Instant::now() + Duration::from_secs(ttl);
                    let mut n = 0u64;
                    for h in l.infohashes.iter().filter_map(|h| parse_hash(h)) {
                        if b.out.lock().unwrap().insert(h, until).is_some() {
                            continue;
                        }
                        n += 1;
                        p.enqueue(FetchItem {
                            info_hash: h,
                            via: Via::GetPeers,
                            source: None,
                            peer: None,
                            leased: true,
                            failed: None,
                            queued_at: Instant::now(),
                        });
                    }
                    add(&b.leased, n);
                    match (n, l.filling) {
                        (0, true) => BACKFILL_TICK,
                        (0, false) => BACKFILL_IDLE,
                        _ => Duration::ZERO,
                    }
                }
                Err(e) if e.is_fatal() => {
                    abort.fatal(&e);
                    return;
                }
                Err(e) if !e.is_retryable() => {
                    add(&b.lease_errors, 1);
                    tracing::warn!(
                        "worker: probe backfill lease refused ({e}): the server may be older \
                         than this worker; trying again in {} s",
                        BACKFILL_OLD_SERVER.as_secs()
                    );
                    BACKFILL_OLD_SERVER
                }
                Err(e) => {
                    if get(&b.lease_errors).is_multiple_of(20) {
                        tracing::warn!("worker: probe backfill lease: {e}");
                    }
                    add(&b.lease_errors, 1);
                    BACKFILL_RETRY
                }
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(pause.max(Duration::from_millis(50))) => {}
            _ = stop_requested(&mut stop) => return,
        }
    }
}

/// Give back the leased hashes still in the worker at a stop (D118).
async fn backfill_release(p: &Crawl) {
    let Some(b) = &p.backfill else { return };
    let left: Vec<String> = b
        .out
        .lock()
        .unwrap()
        .drain()
        .map(|(h, _)| hex::encode(h))
        .collect();
    if left.is_empty() {
        return;
    }
    let n = left.len() as u64;
    let r = tokio::time::timeout(
        Duration::from_secs(10),
        p.client
            .post::<_, Ack>(PROBE_RELEASE, &Release { infohashes: left }),
    )
    .await;
    match r {
        Ok(Ok(_)) => add(&b.released, n),
        Ok(Err(e)) => tracing::warn!("worker: probe backfill release: {e} (the leases expire)"),
        Err(_) => tracing::warn!("worker: probe backfill release timed out (the leases expire)"),
    }
}

/// The lookups' share of the query rate. None = all of it: by lookup, and when nothing is sampled
/// (then only leased hashes are looked up, and nothing else needs the rate).
fn ration(opts: &DhtOptions, discover: bool) -> Option<f64> {
    (opts.collect == Collect::Source && discover).then_some(opts.lookup_share)
}

/// The DHT's way in, from `resolve`. Without a saved contact (`known`) there is no crawl before a
/// name resolves: it is asked again and again, and the rest of the worker goes on.
async fn way_in<F>(known: bool, resolve: impl Fn() -> F) -> Vec<SocketAddrV4>
where
    F: Future<Output = Vec<SocketAddrV4>>,
{
    let mut wait = BOOTSTRAP_RETRY;
    loop {
        let found = resolve().await;
        if known || !found.is_empty() {
            return found;
        }
        tracing::error!(
            "worker: no DHT crawl: none of the DHT's bootstrap names resolves (a DNS filter?) and \
             no contact is saved; trying again in {} min, seed checks go on",
            wait.as_secs() / 60
        );
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(BOOTSTRAP_RETRY_MAX);
    }
}

/// Start the crawler, once it has a node to ask ([`way_in`]); it runs until `stop` and returns its
/// report. Dropped before, nothing was started.
pub async fn start(
    setup: CrawlSetup,
    client: Client,
    governor: Arc<Governor>,
    abort: Abort,
    stop: watch::Receiver<bool>,
    engine_tweak: impl FnOnce(&mut EngineConfig),
) -> anyhow::Result<(Arc<Crawl>, tokio::task::JoinHandle<CrawlReport>)> {
    let opts = setup.opts;
    let mut cfg = EngineConfig::new(opts.mode);
    cfg.ports = opts.ports.clone();
    cfg.qps = opts.qps;
    cfg.pool_cap = opts.pool_cap;
    cfg.lookup_timeout = opts.lookup_timeout;
    cfg.pacer = opts.pacer.clone();
    // D118: no new finds: no BEP 51 sampler at all.
    cfg.sample &= setup.discover;
    let (identity, nodes) = state::load(&setup.state_dir, &opts.ports);
    cfg.identity = identity;
    cfg.known_nodes = nodes;
    engine_tweak(&mut cfg);
    if cfg.bootstrap.is_empty() {
        let fakes = cfg.allow_loopback;
        let resolve = || async move {
            match fakes {
                true => Vec::new(),
                false => crate::dht::resolve_bootstrap().await,
            }
        };
        cfg.bootstrap = way_in(!cfg.known_nodes.is_empty(), resolve).await;
    }
    let (dht, rx) = Dht::start(cfg.clone())
        .await
        .map_err(|e| anyhow::anyhow!("DHT: binding UDP {:?}: {e}", opts.ports))?;
    dht.set_sample_priority(opts.sample_priority);
    // Already paused (the DNS probe's first minute, a full table): not even the first moments
    // until `control` runs.
    let held = governor.paused().is_some();
    if held && setup.discover {
        dht.set_sample_share(0.0);
    }
    tracing::info!(
        "worker DHT {:?}: {} node(s) on UDP {:?}, {} q/s, pool {}, {} fetches, TCP {}/s ≤ {}, peers by {}{}",
        opts.mode,
        dht.virtual_nodes(),
        dht.local_ports(),
        opts.qps,
        opts.pool_cap,
        opts.fetch_concurrency,
        opts.tcp_rate,
        opts.tcp_max,
        opts.collect.as_str(),
        if cfg.identity.is_some() {
            ", saved identity"
        } else {
            ""
        }
    );
    let fetcher = Fetcher::new(FetchConfig {
        metadata_max: opts.metadata_max,
        // In flight: room for a few maximal dicts, at most the server's 256 MiB.
        inflight_max: (opts.metadata_max * 4).clamp(8 << 20, 256 << 20),
        decode_parallel: 2,
        connects_per_sec: opts.tcp_rate,
        max_connections: opts.tcp_max,
        allow_loopback: cfg.allow_loopback,
        max_peers: opts.peers_per_hash.max(1),
        keep_raw: true,
        // D117: the fast bit, HAVE_NONE, early INTERESTED and the hand-off only with probes;
        // without them every metadata connection is byte for byte what it was.
        probe: setup.probe.is_some(),
        ..FetchConfig::default()
    });
    fetcher.set_hold(held);
    let prober = setup.probe.map(|cfg| {
        tracing::info!(
            "worker header probes on (D117): {} per min, {} at once, {} peers of ≤ {} dialled, ≤ {} KiB per \
             torrent, whole pieces ≤ {} KiB, upload {}",
            cfg.per_min,
            cfg.parallel,
            cfg.peers,
            cfg.connect_attempts,
            cfg.max_bytes / 1024,
            cfg.whole_piece_max / 1024,
            if cfg.upload {
                "ON (sharing verified pieces)"
            } else {
                "off"
            }
        );
        Prober::new(cfg, fetcher.clone())
    });
    // At most twice the parallel probes in the worker at once, within half the queue.
    let backfill = match (&prober, setup.backfill) {
        (Some(pr), true) => {
            let cap = (pr.config().parallel * 2)
                .clamp(4, crate::db::probes::queue::LEASE_MAX)
                .min((opts.queue_cap / 2).max(1));
            tracing::info!(
                "worker probe backfill on (D118): up to {cap} leased torrents at once{}",
                if setup.discover {
                    ""
                } else {
                    ", DHT discovery off"
                }
            );
            Some(Backfill::new(cap))
        }
        _ => None,
    };
    let units = u32::try_from((setup.upload_buffer / 1024).max(64)).unwrap_or(u32::MAX >> 4);
    let own_hub = opts.health.is_none();
    let hub = opts
        .health
        .clone()
        .unwrap_or_else(|| health::HealthHub::new(opts.pacer.clone()));
    let p = Arc::new(Crawl {
        client,
        queue: Mutex::new(FetchQueue::of(opts.collect, opts.queue_cap)),
        notify: Notify::new(),
        sources: Notify::new(),
        lookups: LookupBudget::new(ration(&opts, setup.discover), Instant::now()),
        fetcher,
        c: Counters::default(),
        health: hub.stats.clone(),
        governor,
        buffer: Arc::new(Semaphore::new(units as usize)),
        buffer_units: units,
        screen_slots: Semaphore::new(2),
        dht: Mutex::new(Some(dht.clone())),
        snap: Mutex::default(),
        max_results: setup.max_results.clamp(1, crate::fleet::MAX_RESULTS),
        max_triage: AtomicUsize::new(BATCH_MAX),
        capped_until: Mutex::default(),
        link: Link::new(setup.link_grace),
        hold: watch::Sender::new(held),
        opts,
        prober,
        discover: setup.discover,
        backfill,
    });
    p.set_max_triage(setup.max_triage);
    let started = Instant::now();
    let state_dir = setup.state_dir;
    let p2 = p.clone();
    let handle = tokio::spawn(async move {
        let p = p2;
        let (int_tx, int_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let (batch_tx, batch_rx) = mpsc::channel::<Vec<Sighting>>(4);
        let mut triage = tokio::spawn(triage_task(
            p.clone(),
            batch_rx,
            abort.clone(),
            int_rx.clone(),
        ));
        tasks.spawn(triage_loop(p.clone(), rx, batch_tx, int_rx.clone()));
        let workers = p.opts.fetch_concurrency.max(1);
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>(workers);
        let jobs_rx = Arc::new(tokio::sync::Mutex::new(jobs_rx));
        let (out_tx, out_rx) = mpsc::channel::<Pending>(workers * 2 + 64);
        let up = tokio::spawn(uploader(p.clone(), out_rx, abort.clone()));
        for _ in 0..workers {
            tasks.spawn(fetch_worker(
                p.clone(),
                jobs_rx.clone(),
                out_tx.clone(),
                int_rx.clone(),
            ));
        }
        for _ in 0..p.opts.peer_lookups.max(1) {
            tasks.spawn(collector(
                p.clone(),
                dht.clone(),
                jobs_tx.clone(),
                out_tx.clone(),
                int_rx.clone(),
            ));
        }
        if p.opts.collect == Collect::Source {
            tasks.spawn(source_loop(
                p.clone(),
                dht.clone(),
                jobs_tx.clone(),
                out_tx.clone(),
                int_rx.clone(),
            ));
        }
        drop(jobs_tx);
        drop(out_tx);
        // Under the worker's probe while the crawl lasts, or our own (D109).
        let _attached = hub.attach(dht.clone(), p.fetcher.clone());
        if own_hub {
            tasks.spawn(health::health_loop(
                p.opts.health_targets.clone(),
                hub.clone(),
                health::ProbeWhen::Always,
                int_rx.clone(),
            ));
        }
        tasks.spawn(control(p.clone(), dht.clone(), int_rx.clone()));
        if p.backfill.is_some() {
            tasks.spawn(backfill_feeder(p.clone(), abort.clone(), int_rx.clone()));
        }
        let ports = p.opts.ports.clone();
        {
            let (dht, dir, ports, mut stop) = (
                dht.clone(),
                state_dir.clone(),
                ports.clone(),
                int_rx.clone(),
            );
            tasks.spawn(async move {
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(PERSIST_EVERY) => save_state(&dir, &dht, &ports),
                        _ = stop_requested(&mut stop) => return,
                    }
                }
            });
        }
        let mapper = p.opts.upnp.clone().map(|cfg| {
            let wanted: Vec<(upnp::Protocol, u16)> = dht
                .local_ports()
                .into_iter()
                .filter(|port| *port != 0)
                .map(|port| (upnp::Protocol::Udp, port))
                .collect();
            tokio::spawn(upnp::upnp_loop(
                cfg,
                wanted,
                upnp::Status::default(),
                int_rx.clone(),
            ))
        });
        let mut stop = stop;
        stop_requested(&mut stop).await;
        let _ = int_tx.send(true);
        let deadline = Instant::now() + Duration::from_secs(4);
        while let Ok(Some(_)) = tokio::time::timeout_at(deadline, tasks.join_next()).await {}
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        // A request on its way may still be answered.
        if tokio::time::timeout(Duration::from_secs(5), &mut triage)
            .await
            .is_err()
        {
            triage.abort();
        }
        // Every result sender is gone: the uploader sends what is left and ends.
        let _ = tokio::time::timeout(Duration::from_secs(20), up).await;
        backfill_release(&p).await;
        if let Some(m) = mapper {
            let _ = tokio::time::timeout(Duration::from_secs(3), m).await;
        }
        save_state(&state_dir, &dht, &ports);
        let rep = report(&p, &dht, started);
        *p.dht.lock().unwrap() = None;
        dht.shutdown().await;
        rep
    });
    Ok((p, handle))
}

fn report(p: &Crawl, dht: &Dht, started: Instant) -> CrawlReport {
    let secs = started.elapsed().as_secs_f64().max(0.001);
    let e = dht.stats();
    let fetch = p.fetcher.stats();
    // Before: the queue's lock is held to the end of the next expression.
    let collect = p.collect_state();
    CrawlReport {
        mode: match p.opts.mode {
            Mode::Polite => "polite".into(),
            Mode::Aggressive => "aggressive".into(),
        },
        ports: dht.local_ports(),
        seconds: secs,
        sightings: get(&p.c.sightings),
        unique_hashes: get(&p.c.unique),
        triaged: get(&p.c.triaged),
        queued_by_server: get(&p.c.queued),
        known_at_server: get(&p.c.triage_known),
        blocked_at_server: get(&p.c.triage_blocked),
        triage_errors: get(&p.c.triage_errors),
        triage_dropped: get(&p.c.triage_dropped),
        triage_refused: get(&p.c.triage_refused),
        triage_capped: get(&p.c.triage_capped),
        triage_waiting: get(&p.c.triage_waiting),
        queue_overflow: p.queue.lock().unwrap().overflow,
        collected: get(&p.c.collected),
        with_peers: get(&p.c.with_peers),
        no_peers: get(&p.c.no_peers),
        collect,
        verified: get(&p.c.verified),
        blocked_here: get(&p.c.blocked_here),
        uploaded: get(&p.c.uploaded),
        upload_requests: get(&p.c.upload_requests),
        upload_errors: get(&p.c.upload_errors),
        upload_dropped: get(&p.c.upload_dropped),
        server_stored: get(&p.c.server_stored),
        server_not_new: get(&p.c.server_not_new),
        server_blocked: get(&p.c.server_blocked),
        server_rejected: get(&p.c.server_rejected),
        server_ignored: get(&p.c.server_ignored),
        sampling_paused_secs: get(&p.c.paused_ms) as f64 / 1000.0,
        held_secs: get(&p.c.held_ms) as f64 / 1000.0,
        queries_per_sec: e.queries_sent as f64 / secs,
        answered_share: if e.queries_sent > 0 {
            e.answered as f64 / e.queries_sent as f64
        } else {
            0.0
        },
        fetch: fetch.clone(),
        health: p.health.lock().unwrap().clone(),
        engine: e,
        probe: p
            .prober
            .as_ref()
            .map(|x| probe_state(x, fetch.probe_connects)),
        discover: p.discover,
        backfill: p.backfill.as_ref().map(Backfill::state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::WORKER_QUEUE;
    use crate::worker::governor::{Limits, Reading};

    use axum::Json;
    use axum::http::StatusCode;
    use axum::routing::post;

    #[tokio::test(start_paused = true)]
    async fn the_bootstrap_names_are_asked_again_and_again() {
        let node = SocketAddrV4::new([127, 0, 0, 1].into(), 1);
        let began = Instant::now();
        let asked = Mutex::new(Vec::new());
        let resolve = || async {
            let mut asked = asked.lock().unwrap();
            asked.push(began.elapsed().as_secs() / 60);
            match asked.len() {
                9 => vec![node],
                _ => Vec::new(),
            }
        };
        assert_eq!(way_in(false, resolve).await, [node]);
        let at = [0, 1, 3, 7, 15, 31, 61, 91, 121];
        assert_eq!(*asked.lock().unwrap(), at, "minutes");
        // A saved contact is enough.
        assert!(way_in(true, || async { Vec::new() }).await.is_empty());
        assert_eq!(began.elapsed().as_secs() / 60, 121);
    }

    /// The context tier applies to any code shape, also one too weak to file as porn.
    #[test]
    fn unknown_codes_are_screened_with_the_context_tier() {
        let list = magnetar_core::blocklist::Blocklist::builtin()
            .unwrap()
            .with_extra("context:wibblewob\n")
            .unwrap();
        let screen = crate::dht::screen::BlocklistScreen(Arc::new(list));
        let files = [TorrentFile {
            path: "clip.mp4".into(),
            size: Some(900_000_000),
        }];
        let blocked = |name: &str| {
            let names = [name.to_string()];
            screen_fetched(&screen, name, &files, &names) != Verdict::Allow
        };
        assert!(blocked("ABCD-123.Wibblewob"));
        assert!(blocked("ABCD-123RM.Wibblewob"));
        assert!(!blocked("Some.Film.1080p.Wibblewob"));
        assert!(!blocked("ABCD-123"));
    }

    /// D229: the age marks of East Asian titles, in the name or in a path, stop an adult torrent only.
    #[test]
    fn asian_age_marks_are_screened_on_the_worker() {
        let list = magnetar_core::blocklist::Blocklist::builtin().unwrap();
        let screen = crate::dht::screen::BlocklistScreen(Arc::new(list));
        let blocked = |name: &str, path: &str| {
            let files = [TorrentFile {
                path: path.into(),
                size: Some(900_000_000),
            }];
            let names = [name.to_string(), path.to_string()];
            screen_fetched(&screen, name, &files, &names) != Verdict::Allow
        };
        assert!(blocked("Studio.XXX.Garden.U-15", "clip.mp4"));
        assert!(blocked("Studio.XXX.Garden", "庭園 十五歳.mp4"));
        assert!(!blocked("Studio.XXX.Garden.18歳", "中2.mp4"));
        assert!(!blocked("Youth.Cup.U-15.2024.1080p", "final 15歳.mkv"));
    }

    /// D143: every known address reaches the probe, deduped, in order: the hand-off's
    /// `answered` first, then the DHT's list, never the hand-off peer. The 16-address cut left
    /// empty probes with stale lists.
    #[test]
    fn probe_candidates_are_not_truncated() {
        let a = |i: u32| {
            SocketAddrV4::new(
                std::net::Ipv4Addr::new(10, 0, (i >> 8) as u8, i as u8),
                6881,
            )
        };
        let first = a(0);
        let answered: Vec<_> = (0..5).map(a).collect();
        let found: Vec<_> = (3..60).map(a).collect();
        let got = probe_candidates(first, &answered, &found);
        assert_eq!(
            got.len(),
            59,
            "addresses 1..=59, the hand-off peer left out"
        );
        assert_eq!(got[0], a(1));
        assert!(!got.contains(&first));
        assert_eq!(
            got.iter().collect::<HashSet<_>>().len(),
            got.len(),
            "deduped"
        );
        assert_eq!(got.last(), Some(&a(59)));
    }

    #[test]
    fn probe_diag_line_has_pex_counts() {
        let mut r = ProbeResult {
            status: probe::ProbeStatus::NoPieces,
            files: Vec::new(),
            bytes_in: 0,
            uploaded: 0,
            peers_used: 1,
            unchoked: false,
            incomplete: false,
            surprises: 0,
            diag: probe::ProbeDiag::default(),
        };
        r.diag.pex_msgs = 3;
        r.diag.pex_added = 7;
        r.diag.pex_ok = 2;
        let l = probe_diag_line(&r, "t");
        assert!(l.contains("pex_msgs=3 pex_added=7 pex_ok=2"), "{l}");
    }

    /// A loopback server that answers 503 to the first request, refuses more than two items
    /// with 413 and an item for `bad` with 400, and records what it took.
    async fn picky_server() -> (String, Arc<Mutex<Vec<String>>>) {
        let took: Arc<Mutex<Vec<String>>> = Arc::default();
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let t = took.clone();
        let app = axum::Router::new().route(
            DHT_RESULTS,
            post(move |Json(r): Json<DhtResults>| {
                let t = t.clone();
                let first = first.clone();
                async move {
                    if first.swap(false, Ordering::Relaxed) {
                        return Err(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    if r.items.len() > 2 {
                        return Err(StatusCode::PAYLOAD_TOO_LARGE);
                    }
                    if r.items.iter().any(|i| i.sighted == "bad") {
                        return Err(StatusCode::BAD_REQUEST);
                    }
                    t.lock()
                        .unwrap()
                        .extend(r.items.iter().map(|i| i.sighted.clone()));
                    Ok(Json(DhtAck {
                        stored: r.items.len() as u32,
                        ..Default::default()
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), took)
    }

    fn item(sighted: &str) -> DhtResult {
        DhtResult {
            sighted: sighted.into(),
            via: "sample".into(),
            peers_seen: 0,
            outcome: DhtOutcome::Private,
            probe: None,
        }
    }

    /// D113: a 413 splits the upload, a 400 on a single item drops it, a 503 is retried; the
    /// upload finishes instead of resending a refused body forever.
    #[tokio::test]
    async fn refused_uploads_are_split_then_dropped_not_retried_forever() {
        let (base, took) = picky_server().await;
        let client = Client::new(&base, "w1-token-aaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
        let (abort, _rx) = Abort::new();
        let c = Counters::default();
        let items: Vec<DhtResult> = ["a", "b", "bad", "c", "d"].into_iter().map(item).collect();
        tokio::time::timeout(
            Duration::from_secs(20),
            send_results(&client, &Link::new(UPLOAD_WAIT), items, &abort, &c, 5),
        )
        .await
        .expect("a refused body must not be resent forever");
        let mut got = took.lock().unwrap().clone();
        got.sort();
        assert_eq!(got, ["a", "b", "c", "d"]);
        assert_eq!(get(&c.uploaded), 4);
        assert_eq!(get(&c.upload_dropped), 1);
        assert_eq!(get(&c.server_stored), 4);
        assert!(!abort.stopping(), "a refused body does not stop the worker");
    }

    /// What the fake server does with the next triage request instead of answering it.
    enum Step {
        Status(u16),
        /// Queues the hashes, but the answer never arrives.
        LostAnswer,
    }

    /// A triage endpoint with the server's rules: at most `max` hashes, and a hash is handed out
    /// once, or again to a request marked `retry`.
    #[derive(Default)]
    struct FakeTriage {
        max: usize,
        delay: Duration,
        poison: Option<String>,
        /// The hourly cap is reached.
        capped: std::sync::atomic::AtomicBool,
        script: Mutex<VecDeque<Step>>,
        leased: Mutex<HashSet<String>>,
        sizes: Mutex<Vec<usize>>,
    }

    impl FakeTriage {
        async fn serve(self: &Arc<Self>, l: tokio::net::TcpListener) {
            let f = self.clone();
            let app = axum::Router::new().route(
                TRIAGE,
                post(move |Json(r): Json<TriageRequest>| {
                    let f = f.clone();
                    async move { f.answer(r).await }
                }),
            );
            tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        }

        async fn answer(&self, r: TriageRequest) -> Result<Json<TriageResponse>, StatusCode> {
            tokio::time::sleep(self.delay).await;
            self.sizes.lock().unwrap().push(r.items.len());
            let step = self.script.lock().unwrap().pop_front();
            if let Some(Step::Status(s)) = step {
                return Err(StatusCode::from_u16(s).unwrap());
            }
            let bad = |i: &TriageItem| Some(&i.h) == self.poison.as_ref();
            if r.items.len() > self.max || r.items.iter().any(bad) {
                return Err(StatusCode::BAD_REQUEST);
            }
            if self.capped.load(Ordering::Relaxed) {
                return Ok(Json(TriageResponse {
                    capped: r.items.len() as u32,
                    ..Default::default()
                }));
            }
            let mut leased = self.leased.lock().unwrap();
            let fetch = r
                .items
                .iter()
                .filter(|i| leased.insert(i.h.clone()) || r.retry)
                .map(|i| i.h.clone())
                .collect();
            if let Some(Step::LostAnswer) = step {
                return Err(StatusCode::GATEWAY_TIMEOUT);
            }
            Ok(Json(TriageResponse {
                fetch,
                ..Default::default()
            }))
        }
    }

    fn sighting(n: u32) -> Sighting {
        let mut info_hash = [7; 20];
        info_hash[..4].copy_from_slice(&n.to_be_bytes());
        Sighting {
            info_hash,
            via: Via::Sample,
            source: None,
            peer: None,
            from: None,
        }
    }

    /// A crawl without a DHT node, with a worker's queue: its stages are run one by one.
    fn crawl(base: &str, max_triage: u32) -> Arc<Crawl> {
        let cli: crate::config::Cli = clap::Parser::parse_from(["magnetar-server", "worker"]);
        let mode = crate::config::DhtMode::Polite;
        let mut opts = DhtOptions::from_config(&cli.config, mode).unwrap();
        opts.bloom_bits = 1 << 24;
        opts.queue_cap = WORKER_QUEUE;
        opts.health_targets = Vec::new();
        opts.geo = None;
        opts.upnp = None;
        let p = Crawl {
            client: Client::new(base, "w1-token-aaaaaaaaaaaaaaaaaaaaaaaa").unwrap(),
            queue: Mutex::new(FetchQueue::new(opts.queue_cap)),
            notify: Notify::new(),
            sources: Notify::new(),
            lookups: LookupBudget::new(None, Instant::now()),
            fetcher: Fetcher::new(FetchConfig::default()),
            c: Counters::default(),
            health: Arc::default(),
            governor: Arc::default(),
            buffer: Arc::new(Semaphore::new(64)),
            buffer_units: 64,
            screen_slots: Semaphore::new(2),
            dht: Mutex::new(None),
            snap: Mutex::default(),
            max_results: 100,
            max_triage: AtomicUsize::new(BATCH_MAX),
            capped_until: Mutex::default(),
            link: Link::new(Duration::from_millis(300)),
            hold: watch::Sender::new(false),
            opts,
            prober: None,
            discover: true,
            backfill: None,
        };
        p.set_max_triage(max_triage);
        Arc::new(p)
    }

    /// The triage stages of `p` running: send sightings in, drop the stop sender last.
    fn triage_stages(p: &Arc<Crawl>) -> (mpsc::Sender<Sighting>, watch::Sender<bool>) {
        let (stop_tx, stop) = watch::channel(false);
        let (tx, rx) = mpsc::channel(10_000);
        let (batch_tx, batch_rx) = mpsc::channel(4);
        let (abort, _) = Abort::new();
        tokio::spawn(triage_loop(p.clone(), rx, batch_tx, stop.clone()));
        tokio::spawn(triage_task(p.clone(), batch_rx, abort, stop));
        (tx, stop_tx)
    }

    /// Waits until nothing waits for triage and `n` hashes are queued for a fetch.
    async fn all_queued(p: &Crawl, n: usize) {
        let done = async {
            while p.queue.lock().unwrap().len() != n || get(&p.c.triage_waiting) != 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(20), done)
            .await
            .is_err()
        {
            panic!(
                "{} of {n} hashes queued, {} waiting",
                p.queue.lock().unwrap().len(),
                get(&p.c.triage_waiting)
            );
        }
    }

    async fn listen() -> (tokio::net::TcpListener, String) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        (l, base)
    }

    /// W3 / NET-9: a slow server makes the backlog grow, never the request; every hash arrives.
    #[tokio::test]
    async fn a_slow_triage_server_loses_no_hash() {
        let fake = Arc::new(FakeTriage {
            max: 50,
            delay: Duration::from_millis(30),
            ..Default::default()
        });
        let (l, base) = listen().await;
        fake.serve(l).await;
        let p = crawl(&base, 50);
        let (tx, _stop) = triage_stages(&p);
        for n in 0..3000 {
            tx.send(sighting(n)).await.unwrap();
        }
        all_queued(&p, 3000).await;
        assert_eq!(get(&p.c.triage_errors), 0);
        assert_eq!(get(&p.c.triaged), 3000);
        let sizes = fake.sizes.lock().unwrap();
        assert_eq!(sizes.iter().max(), Some(&50));
        assert!(sizes.len() <= 62, "full requests: {}", sizes.len());
    }

    /// 250 hashes through a server that does `script` first.
    async fn through(script: Vec<Step>, max: usize) {
        let fake = Arc::new(FakeTriage {
            max,
            script: Mutex::new(script.into()),
            ..Default::default()
        });
        let (l, base) = listen().await;
        fake.serve(l).await;
        let p = crawl(&base, 1000);
        let (tx, _stop) = triage_stages(&p);
        for n in 0..250 {
            tx.send(sighting(n)).await.unwrap();
        }
        all_queued(&p, 250).await;
        assert!(fake.script.lock().unwrap().is_empty());
        assert_eq!(get(&p.c.triage_refused), 0);
    }

    /// A lower limit than the hello said: halves.
    #[tokio::test]
    async fn a_refused_triage_batch_is_split() {
        through(Vec::new(), 40).await;
    }

    /// Every request refused for a while (down to one hash, and the empty one): not the hashes'
    /// fault, none is dropped.
    #[tokio::test]
    async fn a_server_refusing_everything_loses_no_hash() {
        through((0..11).map(|_| Step::Status(400)).collect(), 1000).await;
    }

    /// A missing route, then an answer lost after the server had queued the hashes: asked again
    /// with `retry`, it hands them out again.
    #[tokio::test]
    async fn a_lost_triage_answer_loses_no_hash() {
        through(vec![Step::Status(404), Step::LostAnswer], 1000).await;
    }

    /// One hash the server will never take costs only itself.
    #[tokio::test]
    async fn one_refused_hash_does_not_stop_the_others() {
        let fake = Arc::new(FakeTriage {
            max: 1000,
            poison: Some(hex::encode(sighting(77).info_hash)),
            ..Default::default()
        });
        let (l, base) = listen().await;
        fake.serve(l).await;
        let p = crawl(&base, 0);
        let (tx, _stop) = triage_stages(&p);
        for n in 0..300 {
            tx.send(sighting(n)).await.unwrap();
        }
        all_queued(&p, 299).await;
        assert_eq!(get(&p.c.triage_refused), 1);
    }

    /// Nobody listens for longer than the old three tries: everything found meanwhile waits, up
    /// to the cap, and what finds no room may be sighted again.
    #[tokio::test]
    async fn an_unreachable_triage_server_loses_no_hash() {
        let (l, base) = listen().await;
        let addr = l.local_addr().unwrap();
        drop(l);
        let p = crawl(&base, 2000);
        let high = p.queue_high();
        let (tx, _stop) = triage_stages(&p);
        let max = TRIAGE_BACKLOG_MAX as u32;
        for n in 0..max + 100 {
            tx.send(sighting(n)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(4500)).await;
        assert!(get(&p.c.triage_errors) >= 1);
        assert_eq!(get(&p.c.triage_waiting), u64::from(max));
        assert_eq!(get(&p.c.triage_dropped), 100);
        assert!(p.link.down(Instant::now()));
        let fake = Arc::new(FakeTriage {
            max: 1000,
            ..Default::default()
        });
        fake.serve(tokio::net::TcpListener::bind(addr).await.unwrap())
            .await;
        // More than the queue holds: the rest waits here, neither asked about nor dropped.
        eventually("the queue fills", || p.queue.lock().unwrap().len() >= high).await;
        tokio::time::sleep(QUEUE_TICK * 3).await;
        let n = p.queue.lock().unwrap().len();
        assert!((high..high + 1000).contains(&n), "{n} queued");
        assert_eq!(fake.leased.lock().unwrap().len(), n);
        assert_eq!(get(&p.c.triage_waiting), u64::from(max) - n as u64);
        assert!(!p.link.down(Instant::now()));
        // The lookups take them out; what found no room before is sighted again.
        let mut fetched = HashSet::new();
        drain(&p, &mut fetched, max as usize).await;
        for n in max..max + 100 {
            tx.send(sighting(n)).await.unwrap();
        }
        drain(&p, &mut fetched, max as usize + 100).await;
        assert_eq!(p.queue.lock().unwrap().overflow, 0);
        assert_eq!(get(&p.c.triage_waiting), 0);
    }

    /// Takes queued hashes out, as the lookups do, until `n` different ones came.
    async fn drain(p: &Crawl, got: &mut HashSet<[u8; 20]>, n: usize) {
        let all = async {
            while got.len() < n {
                let item = p.queue.lock().unwrap().pop();
                match item {
                    Some(i) => assert!(got.insert(i.info_hash)),
                    None => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        };
        let done = tokio::time::timeout(Duration::from_secs(60), all).await;
        assert!(done.is_ok(), "{} of {n} hashes came", got.len());
    }

    /// Waiting for room in the queue ends at a stop, without a request.
    #[tokio::test]
    async fn a_stop_ends_the_wait_for_queue_room() {
        let fake = Arc::new(FakeTriage {
            max: 1000,
            ..Default::default()
        });
        let (l, base) = listen().await;
        fake.serve(l).await;
        let p = crawl(&base, 0);
        for n in 0..p.queue_high() as u32 {
            p.enqueue(FetchItem {
                info_hash: sighting(n).info_hash,
                via: Via::Sample,
                source: None,
                peer: None,
                leased: false,
                failed: None,
                queued_at: Instant::now(),
            });
        }
        let (stop_tx, stop) = watch::channel(false);
        let (batch_tx, batch_rx) = mpsc::channel(4);
        let task = tokio::spawn(triage_task(p.clone(), batch_rx, Abort::new().0, stop));
        batch_tx.send(vec![sighting(1 << 20)]).await.unwrap();
        tokio::time::sleep(QUEUE_TICK * 2).await;
        assert!(!task.is_finished());
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the stop ends it")
            .unwrap();
        assert!(fake.sizes.lock().unwrap().is_empty());
    }

    async fn eventually(what: &str, f: impl Fn() -> bool) {
        for _ in 0..200 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("never: {what}");
    }

    /// While the server does not answer, or triage is far behind, nothing is sampled; without
    /// an answer no lookup starts either. Both go on by themselves.
    #[tokio::test]
    async fn sampling_and_lookups_pause_without_an_answer() {
        let mut cfg = EngineConfig::new(Mode::Polite);
        cfg.bind = std::net::Ipv4Addr::LOCALHOST;
        cfg.ports = vec![0];
        cfg.allow_loopback = true;
        cfg.sample = false;
        let (dht, _rx) = Dht::start(cfg).await.unwrap();
        let p = crawl("http://127.0.0.1:1", 0);
        let (_stop_tx, stop) = watch::channel(false);
        tokio::spawn(control(p.clone(), dht.clone(), stop.clone()));

        p.link.asking(Ask::Heartbeat, Instant::now());
        eventually("held", || *p.hold.borrow()).await;
        assert_eq!(dht.sample_share(), 0.0);
        let (jobs, _jobs_rx) = mpsc::channel(1);
        let (out, _out_rx) = mpsc::channel(8);
        tokio::spawn(collector(p.clone(), dht.clone(), jobs, out, stop));
        p.enqueue(FetchItem {
            info_hash: [1; 20],
            via: Via::Sample,
            source: None,
            peer: None,
            leased: false,
            failed: None,
            queued_at: Instant::now(),
        });
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(p.queue.lock().unwrap().len(), 1, "no lookup started");
        p.link.answered(Ask::Heartbeat);
        eventually("the lookup starts", || p.queue.lock().unwrap().is_empty()).await;
        eventually("sampling resumes", || dht.sample_share() == 1.0).await;

        p.c.triage_waiting
            .store(TRIAGE_HIGH as u64, Ordering::Relaxed);
        eventually("triage behind", || dht.sample_share() == 0.0).await;
        assert!(!*p.hold.borrow(), "the server answers: fetches go on");
        p.c.triage_waiting
            .store(TRIAGE_LOW as u64, Ordering::Relaxed);
        eventually("caught up", || dht.sample_share() == 1.0).await;
        dht.shutdown().await;
    }

    /// Over the server's hourly cap new hashes are lost, so none are looked for until it has room
    /// again. Hashes other nodes ask for keep coming, and do not prolong that.
    #[tokio::test]
    async fn sampling_pauses_at_the_servers_hourly_cap() {
        let mut cfg = EngineConfig::new(Mode::Polite);
        cfg.bind = std::net::Ipv4Addr::LOCALHOST;
        cfg.ports = vec![0];
        cfg.allow_loopback = true;
        cfg.sample = false;
        let (dht, _rx) = Dht::start(cfg).await.unwrap();
        let fake = Arc::new(FakeTriage {
            max: 1000,
            ..Default::default()
        });
        let (l, base) = listen().await;
        fake.serve(l).await;
        let p = crawl(&base, 1000);
        let (tx, _stop) = triage_stages(&p);
        let (_stop_tx, stop) = watch::channel(false);
        tokio::spawn(control(p.clone(), dht.clone(), stop));
        tx.send(sighting(1)).await.unwrap();
        all_queued(&p, 1).await;
        tokio::time::sleep(2 * CONTROL_EVERY).await;
        assert_eq!(dht.sample_share(), 1.0, "room left");

        fake.capped.store(true, Ordering::Relaxed);
        for n in 2..5 {
            tx.send(sighting(n)).await.unwrap();
        }
        eventually("paused", || dht.sample_share() == 0.0).await;
        assert!(!*p.hold.borrow(), "what is queued goes on");
        assert_eq!(p.collect_state().capped, 3);
        let until = p.capped_until.lock().unwrap().unwrap();
        let left = until - Instant::now();
        assert!(left > CAPPED_PAUSE - Duration::from_secs(5) && left <= CAPPED_PAUSE);

        let mut heard = sighting(5);
        heard.via = Via::GetPeers;
        tx.send(heard).await.unwrap();
        eventually("refused too", || p.collect_state().capped == 4).await;
        assert_eq!(*p.capped_until.lock().unwrap(), Some(until));
        tx.send(sighting(6)).await.unwrap();
        eventually("renewed", || *p.capped_until.lock().unwrap() > Some(until)).await;
        // As if the time had passed.
        *p.capped_until.lock().unwrap() = Some(Instant::now());
        eventually("samples again", || dht.sample_share() == 1.0).await;
        dht.shutdown().await;
    }

    /// Paused before it starts (the DNS probe's first minute): held from the first moment, not
    /// from `control`'s first look, and released by itself.
    #[tokio::test]
    async fn a_crawl_started_during_a_pause_is_held_at_once() {
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let std::net::SocketAddr::V4(node) = silent.local_addr().unwrap() else {
            unreachable!()
        };
        let dir = std::env::temp_dir().join(format!("mg-held-{:016x}", rand::random::<u64>()));
        state::ensure_dir(&dir).unwrap();
        let mut opts = crawl("http://127.0.0.1:1", 0).opts.clone();
        opts.ports = vec![0];
        let setup = CrawlSetup {
            opts,
            state_dir: dir.clone(),
            upload_buffer: 1 << 20,
            max_results: 100,
            max_triage: 0,
            link_grace: Duration::from_secs(60),
            probe: None,
            discover: true,
            backfill: false,
            lease_secs: 60,
        };
        let governor = Arc::new(Governor::default());
        governor.set_learning(true, Instant::now());
        let client = Client::new("http://127.0.0.1:1", &"t".repeat(32)).unwrap();
        let (stop_tx, stop) = watch::channel(false);
        let (abort, _) = Abort::new();
        let (p, task) = start(setup, client, governor.clone(), abort, stop, |cfg| {
            cfg.bind = std::net::Ipv4Addr::LOCALHOST;
            cfg.allow_loopback = true;
            cfg.bootstrap = vec![node];
        })
        .await
        .unwrap();
        let dht = p.dht.lock().unwrap().clone().unwrap();
        assert!(*p.hold.borrow());
        assert_eq!(dht.sample_share(), 0.0);
        governor.set_learning(false, Instant::now());
        eventually("released", || !*p.hold.borrow()).await;
        eventually("samples", || dht.sample_share() == 1.0).await;
        drop(dht);
        stop_tx.send(true).unwrap();
        task.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Too many router entries, or packets lost: no sampling, no lookup and no probe, not just
    /// half the rates; all of it goes on by itself.
    #[tokio::test]
    async fn a_governor_pause_stops_new_work() {
        let mut cfg = EngineConfig::new(Mode::Polite);
        cfg.bind = std::net::Ipv4Addr::LOCALHOST;
        cfg.ports = vec![0];
        cfg.allow_loopback = true;
        cfg.sample = false;
        let (dht, _rx) = Dht::start(cfg).await.unwrap();
        let p = crawl("http://127.0.0.1:1", 0);
        let prober = Prober::new(ProbeConfig::default(), p.fetcher.clone());
        assert!(probe_allowed(&p, &prober));
        let (_stop_tx, stop) = watch::channel(false);
        let (jobs, _jobs_rx) = mpsc::channel(1);
        let (out, _out_rx) = mpsc::channel(8);
        let lim = Limits {
            min_free_mb: 0,
            rss_max_mb: 0,
            conntrack_ceiling: Some(1000),
        };
        let entries = |n| {
            let r = Reading {
                conntrack: Some((n, 262_144)),
                ..Reading::default()
            };
            p.governor.update(lim, r, Instant::now());
        };
        entries(1000);
        tokio::spawn(control(p.clone(), dht.clone(), stop.clone()));
        eventually("held", || *p.hold.borrow()).await;
        assert_eq!(dht.sample_share(), 0.0);
        assert!(!probe_allowed(&p, &prober));
        tokio::spawn(collector(p.clone(), dht.clone(), jobs, out, stop));
        p.enqueue(FetchItem {
            info_hash: [1; 20],
            via: Via::Sample,
            source: None,
            peer: None,
            leased: false,
            failed: None,
            queued_at: Instant::now(),
        });
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(p.queue.lock().unwrap().len(), 1, "no lookup started");
        entries(700);
        eventually("the lookup starts", || p.queue.lock().unwrap().is_empty()).await;
        eventually("sampling resumes", || dht.sample_share() == 1.0).await;
        // The brake ends with the pause: a crawl that cycles around the ceiling still probes.
        let released = Instant::now();
        eventually("probes again", || probe_allowed(&p, &prober)).await;
        assert!(!p.fetcher.braked());
        assert!(released.elapsed() < Duration::from_secs(2));

        p.governor.set_loss(true, Some(0.1), Instant::now());
        eventually("held", || *p.hold.borrow()).await;
        assert_eq!(dht.sample_share(), 0.0);
        eventually("braked", || p.fetcher.braked()).await;
        p.governor.set_loss(false, Some(0.0), Instant::now());
        eventually("released", || !*p.hold.borrow()).await;
        eventually("probes again", || probe_allowed(&p, &prober)).await;

        // A table nearly full keeps its longer brake.
        let full = Reading {
            conntrack: Some((950, 1000)),
            ..Reading::default()
        };
        let no_ceiling = Limits {
            conntrack_ceiling: Some(0),
            ..lim
        };
        p.governor.update(no_ceiling, full, Instant::now());
        eventually("braked", || p.fetcher.braked()).await;
        p.governor
            .update(no_ceiling, Reading::default(), Instant::now());
        tokio::time::sleep(PAUSE_BRAKE + CONTROL_EVERY).await;
        assert!(p.fetcher.braked());
        assert_eq!(get(&p.c.held_ms), 0, "the server was never gone");
        dht.shutdown().await;
    }

    /// A pause also stops fetches that wait for their first connection, and one for packet loss
    /// clears the peers that looked dead meanwhile. A silent announcer is looked past.
    #[tokio::test]
    async fn dead_announcers_and_pauses_reach_the_fetcher() {
        let mut cfg = EngineConfig::new(Mode::Polite);
        cfg.bind = std::net::Ipv4Addr::LOCALHOST;
        cfg.ports = vec![0];
        cfg.allow_loopback = true;
        cfg.sample = false;
        let (dht, _rx) = Dht::start(cfg).await.unwrap();
        let mut p = crawl("http://127.0.0.1:1", 0);
        Arc::get_mut(&mut p).unwrap().fetcher = Fetcher::new(FetchConfig {
            allow_loopback: true,
            ..FetchConfig::default()
        });
        let (gone, _sock) = refusing();
        let (_stop_tx, stop) = watch::channel(false);
        let (jobs, mut jobs_rx) = mpsc::channel(4);
        let (out, mut out_rx) = mpsc::channel(4);
        tokio::spawn(collector(p.clone(), dht.clone(), jobs, out, stop.clone()));
        let announced = |n: u8| FetchItem {
            info_hash: [n; 20],
            via: Via::Announce,
            source: None,
            peer: Some(gone),
            leased: false,
            failed: None,
            queued_at: Instant::now(),
        };
        p.enqueue(announced(1));
        assert_eq!(jobs_rx.recv().await.unwrap().peers, vec![gone]);
        p.fetcher.fetch([1; 20], &[gone]).await.unwrap_err();
        assert!(p.fetcher.seems_dead(&gone));
        p.enqueue(announced(2));
        let r = tokio::time::timeout(Duration::from_secs(10), out_rx.recv()).await;
        let r = r.expect("not handed to a fetch").unwrap();
        assert!(
            matches!(&r.item.outcome, DhtOutcome::Failed { code } if code == "no_peers"),
            "the DHT was asked, and knows nobody here"
        );
        assert!(jobs_rx.try_recv().is_err());

        tokio::spawn(control(p.clone(), dht.clone(), stop));
        p.governor.set_loss(true, Some(0.1), Instant::now());
        eventually("held", || *p.hold.borrow()).await;
        eventually("forgotten", || !p.fetcher.seems_dead(&gone)).await;
        let sent = p.fetcher.stats().connects.attempts;
        let f = p.fetcher.clone();
        let job = tokio::spawn(async move { f.fetch([3; 20], &[gone]).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(p.fetcher.stats().connects.attempts, sent);
        p.governor.set_loss(false, Some(0.0), Instant::now());
        assert!(job.await.unwrap().is_err());
        assert_eq!(p.fetcher.stats().connects.attempts, sent + 1);
        dht.shutdown().await;
    }

    type Asks = Arc<Mutex<Vec<(u16, [u8; 20])>>>;

    /// The peer node `n` has for every hash.
    fn peer_of(n: u8, _: &[u8; 20]) -> Option<SocketAddrV4> {
        Some(SocketAddrV4::new([9, 9, 9, n].into(), 6881))
    }

    /// A DHT node at 127.0.50.`n`: answers `get_peers` after `delay` with the peer `has` gives for
    /// the hash (no delay: never answers), and records the asking port and hash.
    async fn node(
        n: u8,
        delay: Option<Duration>,
        has: impl Fn(u8, &[u8; 20]) -> Option<SocketAddrV4> + Send + 'static,
    ) -> (SocketAddrV4, Asks) {
        use magnetar_core::dht::krpc::{self, Body, Message, Query, Response};
        let sock = tokio::net::UdpSocket::bind((std::net::Ipv4Addr::new(127, 0, 50, n), 0));
        let sock = Arc::new(sock.await.unwrap());
        let std::net::SocketAddr::V4(addr) = sock.local_addr().unwrap() else {
            unreachable!()
        };
        let asks = Asks::default();
        let seen = asks.clone();
        tokio::spawn(async move {
            let mut buf = vec![0; 2048];
            while let Ok((len, from)) = sock.recv_from(&mut buf).await {
                let m = krpc::decode(&buf[..len]).unwrap();
                let mut values = Vec::new();
                if let Body::Query {
                    query: Query::GetPeers { info_hash },
                    ..
                } = m.body
                {
                    seen.lock().unwrap().push((from.port(), info_hash));
                    values.extend(has(n, &info_hash));
                }
                let Some(delay) = delay else { continue };
                let wire = krpc::encode(&Message {
                    tid: m.tid,
                    body: Body::Response(Response {
                        id: [n; 20],
                        values,
                        ..Default::default()
                    }),
                    ip: None,
                    version: None,
                });
                let sock = sock.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = sock.send_to(&wire, from).await;
                });
            }
        });
        (addr, asks)
    }

    /// Peer collection by source, running: four virtual nodes, `boot` known to lookups.
    struct BySource {
        p: Arc<Crawl>,
        dht: Dht,
        jobs: mpsc::Receiver<Job>,
        out: mpsc::Receiver<Pending>,
        _stop: watch::Sender<bool>,
    }

    impl BySource {
        async fn start(share: f64, boot: Vec<SocketAddrV4>, per_ip: f64) -> Self {
            let mut cfg = EngineConfig::new(Mode::Polite);
            cfg.bind = std::net::Ipv4Addr::new(127, 0, 50, 1);
            cfg.ports = vec![0; 4];
            cfg.allow_loopback = true;
            cfg.sample = false;
            cfg.qps = 1000;
            cfg.per_ip_qps = per_ip;
            cfg.query_timeout = Duration::from_millis(1500);
            cfg.bootstrap = boot;
            let (dht, _) = Dht::start(cfg).await.unwrap();
            let mut p = crawl("http://127.0.0.1:1", 0);
            let c = Arc::get_mut(&mut p).unwrap();
            c.opts.collect = Collect::Source;
            c.fetcher = Fetcher::new(FetchConfig {
                allow_loopback: true,
                ..FetchConfig::default()
            });
            c.queue = Mutex::new(FetchQueue::by_source(WORKER_QUEUE));
            c.lookups = LookupBudget::new(Some(share), Instant::now());
            let (_stop, stop) = watch::channel(false);
            let (jobs_tx, jobs) = mpsc::channel(100);
            let (out_tx, out) = mpsc::channel(100);
            for _ in 0..4 {
                let (jobs, out) = (jobs_tx.clone(), out_tx.clone());
                tokio::spawn(collector(p.clone(), dht.clone(), jobs, out, stop.clone()));
            }
            tokio::spawn(source_loop(p.clone(), dht.clone(), jobs_tx, out_tx, stop));
            Self {
                p,
                dht,
                jobs,
                out,
                _stop,
            }
        }

        fn sampled(&self, n: u32, src: SocketAddrV4) {
            self.p.enqueue(FetchItem {
                info_hash: sighting(n).info_hash,
                via: Via::Sample,
                source: Some(src),
                peer: None,
                leased: false,
                failed: None,
                queued_at: Instant::now(),
            });
        }

        /// The next `n` hashes with peers, within `secs`.
        async fn found(&mut self, n: usize, secs: f64) -> Vec<Job> {
            let mut got = Vec::new();
            let all = async {
                while got.len() < n {
                    got.push(self.jobs.recv().await.unwrap());
                }
            };
            let done = tokio::time::timeout(Duration::from_secs_f64(secs), all).await;
            assert!(done.is_ok(), "{} of {n} hashes with peers", got.len());
            got
        }
    }

    /// DHT-UDP-2: all hashes of a sample come from one IP, which our own limit lets us ask once a
    /// second. It is waited for: no hash goes to a lookup because of it.
    #[tokio::test]
    async fn a_source_is_asked_about_all_its_hashes_on_one_flow() {
        let (src, asks) = node(10, Some(Duration::ZERO), peer_of).await;
        let (other, others) = node(11, Some(Duration::ZERO), peer_of).await;
        let mut t = BySource::start(1.0, vec![other], 5.0).await;
        for n in 0..20 {
            t.sampled(n, src);
        }
        let started = Instant::now();
        let got = t.found(20, 10.0).await;
        // A burst of 10, then 5 a second.
        assert!(started.elapsed() > Duration::from_millis(1800));
        let hashes: HashSet<_> = got.iter().map(|j| j.info_hash).collect();
        assert_eq!(hashes.len(), 20);
        let asks = asks.lock().unwrap().clone();
        let ports: HashSet<u16> = asks.iter().map(|a| a.0).collect();
        assert_eq!((asks.len(), ports.len()), (20, 1), "one question each");
        assert!(others.lock().unwrap().is_empty());
        let s = t.dht.stats();
        assert_eq!((s.lookups, s.rate_limited), (0, 0));
        assert_eq!((s.source.sent, s.source.with_peers), (20, 20));
        let c = t.p.collect_state();
        assert_eq!((c.with_peers, c.from_source, c.sources), (20, 20, 1));
        t.dht.shutdown().await;
    }

    /// Silent and slow nodes hold up their own hashes only.
    #[tokio::test]
    async fn a_dead_source_does_not_stall_the_others() {
        let mut t = BySource::start(0.01, Vec::new(), 100.0).await;
        // No lookup.
        t.p.lookups.start(1000.0, Instant::now());
        t.p.lookups.settle(1_000_000, false);
        let mut dead = Vec::new();
        for n in 20..30 {
            let delay = (n >= 28).then_some(Duration::from_millis(900));
            let (src, asks) = node(n, delay, peer_of).await;
            for h in 0..5 {
                t.sampled(u32::from(n) * 100 + h, src);
            }
            if delay.is_none() {
                dead.push(asks);
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        for n in 30..33 {
            let (src, _) = node(n, Some(Duration::ZERO), peer_of).await;
            for h in 0..5 {
                t.sampled(u32::from(n) * 100 + h, src);
            }
        }
        // Before any query to a dead node has timed out.
        for j in t.found(15, 1.0).await {
            assert!(j.peers[0].ip().octets()[3] >= 30, "{:?}", j.peers);
        }
        // The slow ones serve all of theirs.
        t.found(10, 10.0).await;
        // Two unanswered queries, and a dead node is left alone: its hashes need a lookup.
        let c = t.p.collect_state();
        assert_eq!((c.sources, c.sources_given_up), (13, 8));
        assert_eq!((c.lookups_waiting, c.looked_up), (40, 0));
        assert!(dead.iter().all(|a| a.lock().unwrap().len() == 2));
        t.dht.shutdown().await;
    }

    /// What the source has no peers for waits for a lookup, which needs spare budget. An announce
    /// does not wait. Neither the source nor the finding of new hashes is troubled meanwhile.
    #[tokio::test]
    async fn hashes_without_source_peers_need_spare_budget() {
        let (src, asks) = node(40, Some(Duration::ZERO), |n, h| {
            peer_of(n, h).filter(|_| h[3] == 0)
        })
        .await;
        let (far, _) = node(41, Some(Duration::ZERO), peer_of).await;
        // 10 q/s for lookups, 24 set aside for each.
        let mut t = BySource::start(0.01, vec![far], 100.0).await;
        // As if spent.
        t.p.lookups.start(1000.0, Instant::now());
        t.p.lookups.settle(100, true);
        for n in 0..4 {
            t.sampled(n, src);
        }
        let first = t.found(1, 1.0).await;
        assert_eq!(first[0].peers[0].ip().octets()[3], 40);
        eventually("three wait", || {
            t.p.queue.lock().unwrap().lookups_waiting() == 3
        })
        .await;
        assert_eq!(t.p.queue.lock().unwrap().backlog(), 0);
        assert_eq!(t.dht.stats().lookups, 0);
        let peer = SocketAddrV4::new([9, 9, 9, 9].into(), 1);
        let h = sighting(2).info_hash;
        let _ =
            t.p.queue
                .lock()
                .unwrap()
                .attach_announce(h, peer, Instant::now());
        t.p.notify.notify_one();
        let now = t.found(1, 1.0).await;
        assert_eq!((now[0].info_hash, &now[0].peers), (h, &vec![peer]));
        assert_eq!(t.dht.stats().lookups, 0, "24 queries are not earned yet");
        let rest = t.found(2, 10.0).await;
        assert!(rest.iter().all(|j| j.peers[0].ip().octets()[3] == 41));
        assert_eq!(t.dht.stats().lookups, 2);
        // (The lookups may meet the source again, on their own way.)
        assert_eq!(t.dht.stats().source.sent, 4, "asked once for each");
        assert_eq!(
            asks.lock().unwrap()[..4]
                .iter()
                .map(|a| a.1)
                .collect::<HashSet<_>>()
                .len(),
            4
        );
        let c = t.p.collect_state();
        assert_eq!((c.with_peers, c.from_source, c.looked_up), (4, 1, 2));
        t.dht.shutdown().await;
    }

    /// Peers that did not answer lately are no peers: other ones are looked for.
    #[tokio::test]
    async fn a_source_with_dead_peers_only_has_none() {
        let (gone, _sock) = refusing();
        let (src, _) = node(60, Some(Duration::ZERO), move |_, _| Some(gone)).await;
        let mut t = BySource::start(0.01, Vec::new(), 100.0).await;
        t.p.lookups.start(1000.0, Instant::now());
        t.p.lookups.settle(1_000_000, false);
        t.sampled(1, src);
        assert_eq!(t.found(1, 1.0).await[0].peers, vec![gone]);
        t.p.fetcher.fetch([1; 20], &[gone]).await.unwrap_err();
        t.sampled(2, src);
        eventually("a lookup is wanted", || {
            t.p.collect_state().lookups_waiting == 1
        })
        .await;
        assert!(t.jobs.try_recv().is_err());
        t.dht.shutdown().await;
    }

    /// An address that refuses connections, as long as the socket lives.
    fn refusing() -> (SocketAddrV4, tokio::net::TcpSocket) {
        // Bound, not listening.
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let std::net::SocketAddr::V4(a) = sock.local_addr().unwrap() else {
            unreachable!()
        };
        (a, sock)
    }

    /// A source often has one peer, and it is gone. The hash gets its lookup before it loses one of
    /// its attempts; it fails when the peers found by that fail too, or are the same.
    #[tokio::test]
    async fn a_hash_whose_source_peers_fail_gets_a_lookup() {
        let ((gone, _s1), (other, _s2)) = (refusing(), refusing());
        let (src, _) = node(61, Some(Duration::ZERO), move |_, _| Some(gone)).await;
        // Has another peer for hash 1, the same one for hash 2, none for hash 3.
        let (far, _) = node(62, Some(Duration::ZERO), move |_, h| match h[3] {
            1 => Some(other),
            2 => Some(gone),
            _ => None,
        })
        .await;
        let mut t = BySource::start(0.05, vec![far], 100.0).await;
        // As if spent: a second or two to wait.
        t.p.lookups.start(1000.0, Instant::now());
        t.p.lookups.settle(500, true);
        let (fetch, rx) = mpsc::channel(10);
        let (out, mut results) = mpsc::channel(10);
        let (_stop, stop) = watch::channel(false);
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        for _ in 0..3 {
            tokio::spawn(fetch_worker(
                t.p.clone(),
                rx.clone(),
                out.clone(),
                stop.clone(),
            ));
        }
        for n in 1..=3 {
            t.sampled(n, src);
        }
        // Together: a peer known to be gone would not be handed to a fetch.
        for job in t.found(3, 1.0).await {
            assert_eq!(job.peers, vec![gone]);
            fetch.send(job).await.unwrap();
        }
        eventually("three wait for a lookup", || {
            t.p.collect_state().lookups_waiting == 3
        })
        .await;
        assert_eq!(t.dht.stats().lookups, 0);
        assert!(results.try_recv().is_err(), "no failure reported");
        // Its only peer was found gone after it was handed to a fetch: not dialled again.
        let late = Job {
            info_hash: sighting(4).info_hash,
            via: Via::Sample,
            peers: vec![gone],
            failed: None,
            lookup_left: true,
        };
        fetch.send(late).await.unwrap();

        let job = t.found(1, 10.0).await.remove(0);
        assert_eq!(
            (job.info_hash, &job.peers),
            (sighting(1).info_hash, &vec![other])
        );
        fetch.send(job).await.unwrap();
        let mut failed = HashMap::new();
        let mut note = |r: Pending| {
            let DhtOutcome::Failed { code } = r.item.outcome else {
                panic!("{:?}", r.item.outcome)
            };
            assert!(failed.insert(r.item.sighted, code).is_none(), "told once");
        };
        let wait = Duration::from_secs(5);
        note(
            tokio::time::timeout(wait, results.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        for _ in 0..3 {
            note(
                tokio::time::timeout(wait, t.out.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        let code = |n| failed[&hex::encode(sighting(n).info_hash)].as_str();
        assert_eq!((code(1), code(4)), ("connect", "no_peers"));
        // Either: the three were dialled together, or one after the other.
        for n in [2, 3] {
            assert!(["connect", "no_peers"].contains(&code(n)), "{}", code(n));
        }
        let c = t.p.collect_state();
        assert_eq!((c.source_failed, c.looked_up, c.lookups_waiting), (4, 4, 0));
        // Each hash counts once, whatever became of its peers (the fourth was not asked about).
        assert_eq!((c.with_peers, c.from_source, c.no_peers), (3, 3, 0));
        t.dht.shutdown().await;
    }

    /// Announced while it waits for a lookup: the announcer is tried, and if it fails too the hash
    /// waits again.
    #[tokio::test]
    async fn an_announcer_does_not_cost_a_hash_its_lookup() {
        let ((gone, _s1), (caller, _s2)) = (refusing(), refusing());
        let (src, _) = node(63, Some(Duration::ZERO), move |_, _| Some(gone)).await;
        let mut t = BySource::start(0.01, Vec::new(), 100.0).await;
        t.p.lookups.start(1000.0, Instant::now());
        t.p.lookups.settle(1_000_000, false);
        let (fetch, rx) = mpsc::channel(10);
        let (out, mut results) = mpsc::channel(10);
        let (_stop, stop) = watch::channel(false);
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        tokio::spawn(fetch_worker(t.p.clone(), rx, out, stop));
        t.sampled(1, src);
        for peer in [gone, caller] {
            let job = t.found(1, 2.0).await.remove(0);
            assert_eq!(job.peers, vec![peer]);
            fetch.send(job).await.unwrap();
            eventually("waits", || t.p.collect_state().lookups_waiting == 1).await;
            if peer == gone {
                let h = sighting(1).info_hash;
                let at =
                    t.p.queue
                        .lock()
                        .unwrap()
                        .attach_announce(h, caller, Instant::now());
                assert_eq!(at, crate::dht::queue::Attach::Queued);
                t.p.notify.notify_one();
            }
        }
        assert!(results.try_recv().is_err());
        let c = t.p.collect_state();
        assert_eq!((c.source_failed, c.with_peers, c.looked_up), (1, 1, 0));
        t.dht.shutdown().await;
    }

    /// Lookups never catch up with what is found. The rest is not kept, and not lost: the server
    /// hears that nobody was asked, and triage goes on.
    #[tokio::test]
    async fn hashes_beyond_the_lookup_lane_go_back_untried() {
        let mut t = BySource::start(0.1, Vec::new(), 1.0).await;
        t.p.hold.send_replace(true);
        // Collectors that looked before the hold are asleep by now or find nothing.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let cap = crate::dht::queue::LOOKUP_CAP as u32;
        for n in 0..cap + 3 {
            let s = sighting(n);
            t.p.enqueue(FetchItem {
                info_hash: s.info_hash,
                via: Via::GetPeers,
                source: None,
                peer: None,
                leased: false,
                failed: None,
                queued_at: Instant::now(),
            });
        }
        for n in 0..3 {
            let r = tokio::time::timeout(Duration::from_secs(5), t.out.recv());
            let r = r.await.expect("reported").unwrap().item;
            assert_eq!(r.sighted, hex::encode(sighting(n).info_hash), "the oldest");
            assert!(matches!(r.outcome, DhtOutcome::Failed { code } if code == "not_tried"));
        }
        assert_eq!(t.p.queue.lock().unwrap().backlog(), 0);
        let c = t.p.collect_state();
        assert_eq!((c.lookups_skipped, c.lookups_waiting), (3, cap.into()));
        t.dht.shutdown().await;
    }
}
