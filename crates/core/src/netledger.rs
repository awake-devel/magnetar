//! What this process costs the home router, counted in the router's own units.
//!
//! A router keeps one route-cache entry per destination IP (a consumer router: 4 096, 300 s)
//! and one connection-tracking entry per flow, which outlives our socket: an unanswered SYN
//! stays 120 s, a UDP exchange 30 s (180 s once the flow is used again), a closed TCP connection
//! 120 s (10 s when it ended with a reset, as Linux does it). Every sender reports here ([`global`]): DHT queries and the answers we give, seed-check
//! walks, trackers, metadata TCP, header probes, relays and HTTP, the health probes. Counting never
//! refuses or delays anything. With limits set, work asks before it starts
//! ([`crate::linebudget`]).
//!
//! - **Distinct destinations, last 300–315 s**: a HyperLogLog sketch per 15 s slice, 21 slices of
//!   4 096 one-byte registers, merged when read. Lock-free per packet, 86 KB whatever the rate;
//!   standard error 1.6 %.
//! - **New flows/s** over the last minute, and totals per [`Class`].
//! - **Router entries, estimated by type** from the lifetimes above. UDP flows (our port, their
//!   address) are kept in a sharded map until they expire, at most [`UDP_MAX`]; TCP is a gauge
//!   ([`TcpFlow`]) plus a decaying count. It is an estimate: router timeouts differ, and other
//!   devices, inbound packets we never answer, DNS lookups and librqbit are not in it.
//!
//! Destinations that never cross the home router ([`crate::netbudget::counts`]) are left out.
//! First-party HTTP and relays are counted when their address is admitted, as a connection
//! already closed: a pooled or long-lived one is not followed. No address is kept: only hashes
//! under a random seed.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use tokio::time::Instant;

use crate::api::NetLedgerState;
use crate::linebudget::Line;

/// Who opened a flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Queries of the DHT crawler.
    Dht = 0,
    /// Answers to other DHT nodes' queries.
    DhtReply = 1,
    /// Seed-check DHT walks.
    Walk = 2,
    /// Metadata fetches (BEP 9).
    Metadata = 3,
    /// Header probes' further peers.
    Probe = 4,
    /// UDP and HTTP tracker scrapes.
    Tracker = 5,
    /// Relays, HTTP APIs, the server's worker API, the router health probes.
    Other = 6,
}

const CLASSES: [Class; 7] = [
    Class::Dht,
    Class::DhtReply,
    Class::Walk,
    Class::Metadata,
    Class::Probe,
    Class::Tracker,
    Class::Other,
];

impl Class {
    pub fn code(self) -> &'static str {
        match self {
            Class::Dht => "dht",
            Class::DhtReply => "dht_reply",
            Class::Walk => "walk",
            Class::Metadata => "metadata",
            Class::Probe => "probe",
            Class::Tracker => "tracker",
            Class::Other => "other",
        }
    }
}

/// Router entry lifetimes, ms.
const SYN_MS: u64 = 120_000;
const TCP_CLOSED_MS: u64 = 120_000;
const TCP_RESET_MS: u64 = 10_000;
const UDP_MS: u64 = 30_000;
const UDP_REUSED_MS: u64 = 180_000;

/// UDP flows remembered at once; past it new ones are counted as flows but not as entries (the
/// router's table is long full by then).
pub const UDP_MAX: usize = 1 << 19;
const UDP_SHARDS: usize = 16;
/// How often a shard drops its expired flows.
const UDP_SWEEP_MS: u64 = 10_000;

/// Slice of the decaying TCP counts and of the flow rate.
const SLICE_MS: u64 = 5_000;
const RATE_MS: u64 = 60_000;

const DEST_SLICE_MS: u64 = 15_000;
const DEST_SLICES: usize = 21;
const HLL_BITS: u32 = 12;
const HLL_M: usize = 1 << HLL_BITS;
/// Largest rank: leading zeros of the 52 bits left, plus one.
const HLL_Q: usize = 64 - HLL_BITS as usize;

/// Counts per time slice over a fixed span; the oldest slice is reused.
#[derive(Debug)]
pub(crate) struct Slices(Vec<(u64, u64)>);

impl Slices {
    pub(crate) fn new(span_ms: u64) -> Self {
        Self(vec![(0, 0); (span_ms / SLICE_MS) as usize])
    }

    pub(crate) fn add(&mut self, now: u64) {
        let e = now / SLICE_MS;
        let n = self.0.len() as u64;
        let s = &mut self.0[(e % n) as usize];
        if s.0 != e {
            *s = (e, 0);
        }
        s.1 += 1;
    }

    pub(crate) fn sum(&self, now: u64) -> u64 {
        let e = now / SLICE_MS;
        let n = self.0.len() as u64;
        self.0
            .iter()
            .filter(|(at, _)| *at <= e && at + n > e)
            .map(|(_, c)| c)
            .sum()
    }
}

struct DestSlice {
    /// Slice number + 1 (0 = never used).
    epoch: AtomicU64,
    regs: Box<[AtomicU8]>,
}

/// Distinct destinations: one HyperLogLog per slice of time.
struct Dests {
    slices: Vec<DestSlice>,
    rotate: Mutex<()>,
}

impl Dests {
    fn new() -> Self {
        Self {
            slices: (0..DEST_SLICES)
                .map(|_| DestSlice {
                    epoch: AtomicU64::new(0),
                    regs: (0..HLL_M).map(|_| AtomicU8::new(0)).collect(),
                })
                .collect(),
            rotate: Mutex::new(()),
        }
    }

    fn add(&self, now: u64, hash: u64) {
        let e = now / DEST_SLICE_MS + 1;
        let s = &self.slices[(e % DEST_SLICES as u64) as usize];
        if s.epoch.load(Relaxed) < e {
            // A register written while another thread clears may be lost: one address of many.
            let _g = self.rotate.lock().unwrap();
            if s.epoch.load(Relaxed) < e {
                s.regs.iter().for_each(|r| r.store(0, Relaxed));
                s.epoch.store(e, Relaxed);
            }
        }
        let reg = &s.regs[(hash >> HLL_Q) as usize];
        // The guard bit bounds the rank at `HLL_Q + 1`.
        let rest = (hash << HLL_BITS) | (1 << (HLL_BITS - 1));
        let rank = rest.leading_zeros() as u8 + 1;
        // Most registers already hold more: no write then.
        if reg.load(Relaxed) < rank {
            reg.fetch_max(rank, Relaxed);
        }
    }

    fn count(&self, now: u64) -> u64 {
        let e = now / DEST_SLICE_MS + 1;
        let mut max = [0u8; HLL_M];
        for s in &self.slices {
            let at = s.epoch.load(Relaxed);
            if at == 0 || at > e || at + (DEST_SLICES as u64) <= e {
                continue;
            }
            for (m, r) in max.iter_mut().zip(s.regs.iter()) {
                *m = (*m).max(r.load(Relaxed));
            }
        }
        let mut hist = [0u32; HLL_Q + 2];
        for r in max {
            hist[usize::from(r).min(HLL_Q + 1)] += 1;
        }
        estimate(&hist)
    }
}

/// Ertl's improved raw estimator (arXiv 1702.01284, algorithm 6): one formula for every
/// cardinality, no bias table.
fn estimate(hist: &[u32; HLL_Q + 2]) -> u64 {
    let m = HLL_M as f64;
    let c = |i: usize| f64::from(hist[i]);
    if hist[0] as usize == HLL_M {
        return 0;
    }
    let mut z = m * tau(1.0 - c(HLL_Q + 1) / m);
    for k in (1..=HLL_Q).rev() {
        z = 0.5 * (z + c(k));
    }
    z += m * sigma(c(0) / m);
    (m * m / (2.0 * std::f64::consts::LN_2 * z)).round() as u64
}

fn sigma(mut x: f64) -> f64 {
    let (mut y, mut z) = (1.0, x);
    loop {
        x *= x;
        let was = z;
        z += x * y;
        y += y;
        if z == was {
            return z;
        }
    }
}

fn tau(mut x: f64) -> f64 {
    if x == 0.0 || x == 1.0 {
        return 0.0;
    }
    let (mut y, mut z) = (1.0, 1.0 - x);
    loop {
        x = x.sqrt();
        let was = z;
        y *= 0.5;
        z -= (1.0 - x).powi(2) * y;
        if z == was {
            return z / 3.0;
        }
    }
}

/// splitmix64's finaliser: every input bit reaches every output bit.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[derive(Default)]
struct UdpShard {
    /// Flow hash → when its router entry ends (ms), and whether it was used again.
    flows: HashMap<u64, (u64, bool)>,
    swept: u64,
}

impl UdpShard {
    /// A packet on `flow`; true when it opens a new router entry.
    fn sent(&mut self, flow: u64, now: u64) -> bool {
        if now >= self.swept + UDP_SWEEP_MS {
            self.swept = now;
            self.flows.retain(|_, (until, _)| *until > now);
        }
        if let Some(f) = self.flows.get_mut(&flow)
            && f.0 > now
        {
            *f = (now + UDP_REUSED_MS, true);
            return false;
        }
        if self.flows.len() < UDP_MAX / UDP_SHARDS || self.flows.contains_key(&flow) {
            self.flows.insert(flow, (now + UDP_MS, false));
        }
        true
    }
}

struct Tcp {
    unanswered: Slices,
    closed: Slices,
    reset: Slices,
    /// Connecting or connected now.
    open: u64,
}

pub struct Ledger {
    start: Instant,
    /// Added to the time by tests ([`Ledger::advance`]), ms.
    ahead: AtomicU64,
    seed: u64,
    local: AtomicBool,
    dests: Dests,
    rate: Mutex<Slices>,
    udp: Vec<Mutex<UdpShard>>,
    tcp: Mutex<Tcp>,
    /// Per class: packets that could open a flow (datagrams, SYNs), and flows opened.
    sent: [AtomicU64; CLASSES.len()],
    flows: [AtomicU64; CLASSES.len()],
    /// When a packet of any class but [`Class::Other`] last left, ms + 1 (0: never).
    worked: AtomicU64,
    /// The limits in force ([`Ledger::set_limits`]).
    pub(crate) line: RwLock<Option<Arc<Line>>>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self::new()
    }
}

impl Ledger {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            ahead: AtomicU64::new(0),
            seed: rand::random(),
            local: AtomicBool::new(false),
            dests: Dests::new(),
            rate: Mutex::new(Slices::new(RATE_MS)),
            udp: (0..UDP_SHARDS).map(|_| Mutex::default()).collect(),
            tcp: Mutex::new(Tcp {
                unanswered: Slices::new(SYN_MS),
                closed: Slices::new(TCP_CLOSED_MS),
                reset: Slices::new(TCP_RESET_MS),
                open: 0,
            }),
            sent: Default::default(),
            flows: Default::default(),
            worked: AtomicU64::new(0),
            line: RwLock::default(),
        }
    }

    /// Test seam: count loopback and private destinations too.
    pub fn count_local(&self, on: bool) {
        self.local.store(on, Relaxed);
    }

    /// Test seam: as if `by` had gone by, for the ledger only.
    pub fn advance(&self, by: Duration) {
        self.ahead.fetch_add(by.as_millis() as u64, Relaxed);
    }

    pub(crate) fn now(&self) -> u64 {
        let up = Instant::now().saturating_duration_since(self.start);
        up.as_millis() as u64 + self.ahead.load(Relaxed)
    }

    fn hash(&self, ip: IpAddr) -> u64 {
        match ip {
            IpAddr::V4(a) => mix(self.seed ^ u64::from(u32::from(a))),
            IpAddr::V6(a) => {
                let b = u128::from(a);
                mix(mix(self.seed ^ (b >> 64) as u64) ^ b as u64)
            }
        }
    }

    /// The hash of `ip`; None when it does not cross the router.
    pub(crate) fn counted(&self, ip: IpAddr) -> Option<u64> {
        let ip = ip.to_canonical();
        (self.local.load(Relaxed) || crate::netbudget::counts(ip)).then(|| self.hash(ip))
    }

    /// The destination `ip` is about to cost the router something; its hash, or None when it
    /// does not cross it.
    fn contact(&self, class: Class, ip: IpAddr, now: u64) -> Option<u64> {
        let h = self.counted(ip)?;
        self.dests.add(now, h);
        self.sent[class as usize].fetch_add(1, Relaxed);
        if class != Class::Other {
            self.worked.fetch_max(now + 1, Relaxed);
        }
        if let Some(line) = &*self.line.read().unwrap() {
            line.sent(class, h, now);
        }
        Some(h)
    }

    /// Connections and datagrams since the start, all classes: a cheap way to see whether
    /// anything was sent since the last look.
    pub fn contacts(&self) -> u64 {
        self.sent.iter().map(|n| n.load(Relaxed)).sum()
    }

    /// How long ago the last packet left that was work: anything but server calls, relays and the
    /// probes of the line. None: none yet.
    pub fn since_work(&self) -> Option<Duration> {
        let at = self.worked.load(Relaxed).checked_sub(1)?;
        Some(Duration::from_millis(self.now().saturating_sub(at)))
    }

    /// New flows since the start.
    pub(crate) fn flows_opened(&self) -> u64 {
        self.flows.iter().map(|n| n.load(Relaxed)).sum()
    }

    /// Router entries estimated to be held now.
    pub(crate) fn entries(&self, now: u64) -> u64 {
        let (udp, reused) = self.udp_entries(now);
        let t = self.tcp.lock().unwrap();
        udp + reused + t.unanswered.sum(now) + t.closed.sum(now) + t.reset.sum(now) + t.open
    }

    /// UDP flows used once, and used again.
    fn udp_entries(&self, now: u64) -> (u64, u64) {
        let (mut udp, mut udp_reused) = (0, 0);
        for s in &self.udp {
            for (until, reused) in s.lock().unwrap().flows.values() {
                if *until > now {
                    *(if *reused { &mut udp_reused } else { &mut udp }) += 1;
                }
            }
        }
        (udp, udp_reused)
    }

    fn new_flow(&self, class: Class, now: u64) {
        self.flows[class as usize].fetch_add(1, Relaxed);
        self.rate.lock().unwrap().add(now);
    }

    /// A datagram left for `to` from the local port `from`.
    pub fn udp(&self, class: Class, from: u16, to: SocketAddr) {
        let now = self.now();
        let Some(h) = self.contact(class, to.ip(), now) else {
            return;
        };
        let flow = mix(h ^ (u64::from(from) << 16 | u64::from(to.port())));
        let shard = &self.udp[(flow >> 60) as usize % UDP_SHARDS];
        let opened = shard.lock().unwrap().sent(flow, now);
        if opened {
            self.new_flow(class, now);
        }
    }

    /// A TCP connect to `ip` starts now. Keep the guard as long as the connection.
    pub fn tcp(self: &Arc<Self>, class: Class, ip: IpAddr) -> TcpFlow {
        let now = self.now();
        let counted = self.contact(class, ip, now).is_some();
        if counted {
            self.new_flow(class, now);
            self.tcp.lock().unwrap().open += 1;
        }
        TcpFlow {
            ledger: counted.then(|| self.clone()),
            connected: false,
            resets: false,
        }
    }

    /// A TCP connection to `ip` made out of our sight (reqwest, tungstenite): counted as one
    /// that closes at once.
    pub fn tcp_unseen(&self, class: Class, ip: IpAddr) {
        let now = self.now();
        if self.contact(class, ip, now).is_some() {
            self.new_flow(class, now);
            self.tcp.lock().unwrap().closed.add(now);
        }
    }

    pub fn state(&self) -> NetLedgerState {
        let now = self.now();
        let (udp, udp_reused) = self.udp_entries(now);
        let (tcp_unanswered, tcp_closed, tcp_open) = {
            let t = self.tcp.lock().unwrap();
            let closed = t.closed.sum(now) + t.reset.sum(now);
            (t.unanswered.sum(now), closed, t.open)
        };
        // The span the rate slices cover: full ones, and the current one so far.
        let covered = (RATE_MS - SLICE_MS + now % SLICE_MS).min(now).max(1000);
        let flows = self.rate.lock().unwrap().sum(now);
        let by_class = |v: &[AtomicU64]| {
            CLASSES
                .iter()
                .zip(v)
                .map(|(c, n)| (c.code().to_string(), n.load(Relaxed)))
                .filter(|(_, n)| *n > 0)
                .collect()
        };
        NetLedgerState {
            dests_300s: self.dests.count(now),
            flows_per_sec: flows as f64 * 1000.0 / covered as f64,
            entries: tcp_unanswered + tcp_closed + tcp_open + udp + udp_reused,
            tcp_unanswered,
            tcp_open,
            tcp_closed,
            udp,
            udp_reused,
            sent: by_class(&self.sent),
            flows: by_class(&self.flows),
        }
    }
}

/// One TCP connection from its SYN to its end, as the router sees it.
#[must_use = "dropping it ends the connection for the ledger"]
#[derive(Default)]
pub struct TcpFlow {
    ledger: Option<Arc<Ledger>>,
    connected: bool,
    resets: bool,
}

impl TcpFlow {
    /// The handshake completed.
    pub fn connected(&mut self) {
        self.connected = true;
    }

    /// Whether the connection, once dropped, ends with a reset of ours.
    pub fn resets(&mut self, on: bool) {
        self.resets = on;
    }

    /// The peer answered with a reset: the router forgets the flow at once.
    pub fn refused(mut self) {
        if let Some(l) = self.ledger.take() {
            l.tcp.lock().unwrap().open -= 1;
        }
    }
}

/// Closed, or given up without an answer: the entry stays for its lifetime.
impl Drop for TcpFlow {
    fn drop(&mut self) {
        if let Some(l) = self.ledger.take() {
            let now = l.now();
            let mut t = l.tcp.lock().unwrap();
            t.open -= 1;
            if self.connected && self.resets {
                t.reset.add(now);
            } else if self.connected {
                t.closed.add(now);
            } else {
                t.unanswered.add(now);
            }
        }
    }
}

static GLOBAL: LazyLock<Arc<Ledger>> = LazyLock::new(Arc::default);

/// The process's ledger.
pub fn global() -> &'static Arc<Ledger> {
    &GLOBAL
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip(n: u32) -> IpAddr {
        IpAddr::V4(Ipv4Addr::from(0x0800_0000 + n))
    }

    fn at(n: u32) -> SocketAddr {
        SocketAddr::new(ip(n), 6881)
    }

    async fn secs(n: u64) {
        tokio::time::advance(Duration::from_secs(n)).await;
    }

    /// The documented error, over the range that matters (4 standard errors).
    #[tokio::test(start_paused = true)]
    async fn distinct_destinations_within_the_documented_error() {
        for n in [1u32, 10, 300, 4_096, 12_000, 60_000, 300_000] {
            let l = Ledger::new();
            for i in 0..n {
                l.dests.add(0, l.hash(ip(i)));
                l.dests.add(0, l.hash(ip(i)));
            }
            let got = l.dests.count(0) as f64;
            let off = (got - f64::from(n)).abs();
            assert!(off <= (f64::from(n) * 0.065).max(1.0), "{n}: {got}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn destinations_leave_after_the_window() {
        let l = Ledger::new();
        for i in 0..50 {
            l.udp(Class::Dht, 1, at(i));
        }
        secs(200).await;
        // Ten of them again, and as another kind of flow: still one destination each.
        for i in 0..10 {
            l.tcp_unseen(Class::Other, ip(i));
        }
        assert!((49..=51).contains(&l.state().dests_300s));
        secs(99).await;
        assert!((49..=51).contains(&l.state().dests_300s), "299 s");
        secs(17).await;
        assert!((9..=11).contains(&l.state().dests_300s), "316 s");
        secs(300).await;
        assert_eq!(l.state().dests_300s, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn udp_entries_last_30_s_or_180_s_when_reused() {
        let l = Ledger::new();
        l.udp(Class::Dht, 1, at(1));
        l.udp(Class::Dht, 1, at(2));
        l.udp(Class::Walk, 2, at(2)); // another socket: another flow, the same destination
        let s = l.state();
        assert_eq!((s.udp, s.udp_reused, s.entries), (3, 0, 3));
        assert_eq!(s.dests_300s, 2);
        secs(20).await;
        l.udp(Class::Dht, 1, at(1));
        let s = l.state();
        assert_eq!((s.udp, s.udp_reused), (2, 1));
        secs(11).await;
        let s = l.state();
        assert_eq!((s.udp, s.udp_reused), (0, 1));
        // Expired: the same pair is a new flow again.
        l.udp(Class::Dht, 1, at(2));
        assert_eq!(
            l.state().flows,
            [("dht".to_string(), 3), ("walk".to_string(), 1)]
        );
        assert_eq!(l.state().sent[0], ("dht".to_string(), 4));
        secs(170).await;
        assert_eq!(l.state().entries, 0);
        assert!(l.udp.iter().any(|s| !s.lock().unwrap().flows.is_empty()));
        // Expired flows leave the memory with the next packets.
        for i in 0..200 {
            l.udp(Class::Dht, 3, at(i));
        }
        let kept: usize = l.udp.iter().map(|s| s.lock().unwrap().flows.len()).sum();
        assert_eq!(kept, 200);
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_entries_follow_the_outcome() {
        let l = Arc::new(Ledger::new());
        let silent = l.tcp(Class::Metadata, ip(1));
        let refused = l.tcp(Class::Metadata, ip(2));
        let mut live = l.tcp(Class::Probe, ip(3));
        live.connected();
        assert_eq!(l.state().tcp_open, 3);
        drop(silent);
        refused.refused();
        let s = l.state();
        assert_eq!((s.tcp_unanswered, s.tcp_open, s.tcp_closed), (1, 1, 0));
        secs(114).await;
        assert_eq!(l.state().tcp_unanswered, 1);
        secs(6).await;
        assert_eq!(l.state().tcp_unanswered, 0);
        drop(live);
        let s = l.state();
        assert_eq!((s.tcp_open, s.tcp_closed, s.entries), (0, 1, 1));
        secs(121).await;
        assert_eq!(l.state().entries, 0);
    }

    /// Linux drops an entry 10 s after a reset, against 120 s in TIME_WAIT.
    #[tokio::test(start_paused = true)]
    async fn a_reset_connection_leaves_early() {
        let l = Arc::new(Ledger::new());
        for resets in [true, false] {
            let mut c = l.tcp(Class::Metadata, ip(1));
            c.connected();
            c.resets(resets);
        }
        assert_eq!(l.state().tcp_closed, 2);
        secs(16).await;
        assert_eq!(l.state().tcp_closed, 1);
        secs(105).await;
        assert_eq!(l.state().tcp_closed, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn new_flows_per_second_over_a_minute() {
        let l = Ledger::new();
        for s in 0..90 {
            for i in 0..40 {
                l.udp(Class::Dht, 1, at(s * 40 + i));
            }
            secs(1).await;
        }
        let r = l.state().flows_per_sec;
        assert!((38.0..=42.0).contains(&r), "{r}");
        secs(61).await;
        assert_eq!(l.state().flows_per_sec, 0.0);
    }

    #[tokio::test(start_paused = true)]
    async fn destinations_behind_the_router_are_not_counted() {
        let l = Arc::new(Ledger::new());
        for a in ["127.0.0.1", "192.168.0.1", "100.64.0.1", "fd7a::1"] {
            let a: IpAddr = a.parse().unwrap();
            l.udp(Class::Dht, 1, SocketAddr::new(a, 1));
            l.tcp_unseen(Class::Other, a);
            drop(l.tcp(Class::Metadata, a));
        }
        assert_eq!(l.state(), NetLedgerState::default());
        // An IPv4-mapped address is its IPv4 one.
        l.udp(Class::Dht, 1, "8.8.8.8:1".parse().unwrap());
        l.udp(Class::Dht, 1, "[::ffff:8.8.8.8]:1".parse().unwrap());
        assert_eq!(l.state().entries, 1);
    }

    /// Many senders at once: nothing is lost, and it stays cheap (see the ignored bench).
    #[test]
    fn concurrent_senders() {
        let l = Arc::new(Ledger::new());
        std::thread::scope(|s| {
            for t in 0..4u32 {
                let l = &l;
                s.spawn(move || {
                    for i in 0..5_000 {
                        l.udp(Class::Dht, 1, at(t * 5_000 + i));
                    }
                });
            }
        });
        let s = l.state();
        assert_eq!(s.udp + s.udp_reused, 20_000);
        assert_eq!(s.flows, [("dht".to_string(), 20_000)]);
        let off = (s.dests_300s as f64 - 20_000.0).abs() / 20_000.0;
        assert!(off < 0.065, "{}", s.dests_300s);
    }

    /// `cargo test --release -p magnetar-core netledger -- --ignored --nocapture`
    #[test]
    #[ignore = "prints the cost of one report"]
    fn cost_per_packet() {
        let l = Ledger::new();
        let n = 1_000_000;
        let t = std::time::Instant::now();
        for i in 0..n {
            l.udp(Class::Dht, 1, at(i));
        }
        println!("{} ns per packet", t.elapsed().as_nanos() / u128::from(n));
        let t = std::time::Instant::now();
        l.state();
        println!("{} us per read", t.elapsed().as_micros());
    }
}
