//! BEP 33 DHT scrape (get_peers + scrape=1), client-only.
//!
//! A single IPv4 socket with a random node id walks towards the infohash: each `get_peers` answer
//! adds closer nodes, `values` peers and the `BFsd`/`BFpe` bloom filters. Queries carry BEP 43
//! `ro=1` and we never answer queries, so we stay out of other nodes' routing tables.
//!
//! A long-lived checker keeps a [`NodeCache`] of nodes that answered earlier walks and starts
//! each walk from the cached nodes closest to the target (D45): walks are a few hops shorter and
//! the public bootstrap routers are only asked while the cache is nearly empty, or when none of
//! its nodes answered. Their addresses are kept for an hour, and nodes that did not answer leave
//! the cache even when the whole walk failed.
//!
//! A server checker passes the process's shared DHT pacer as a [`WalkPacer`] (D109): every
//! `get_peers` of every walk then waits for a permit, so walks count against `MAGNETAR_DHT_QPS`
//! (or the seed checker's own rate) and slow down with the router health brake.
//!
//! Every address a walk would send to (seeds, cached nodes, `nodes` from answers) must pass the
//! shared address policy (D112, [`crate::netaddr`]): a hostile node cannot point the walk at the
//! router, 127.0.0.1 services, the tailnet or the LAN.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::Instant;

use super::bencode::{self, Value};
use crate::error::{Error, Result};
use crate::linebudget::{Kind, LOOKUP_NODES, Unit};
use crate::netaddr::AddrPolicy;
use crate::netledger::{self, Class};

/// Send permits for walk queries (D109). The server implements it with the DHT crawler's
/// global pacer (`dht::limiter::Pacer`, a feature the phone library does not build).
pub trait WalkPacer: Send + Sync + std::fmt::Debug {
    /// Wait for one send permit. Cancel-safe: a dropped wait consumes nothing.
    fn acquire(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;

    /// Permits per second it hands out now (brake included), if known: the checker runs no
    /// more walks at once than this rate can feed ([`walks_for_rate`]).
    fn rate(&self) -> Option<f64> {
        None
    }
}

/// Queries a walk needs to reach a verdict: it stops once its 8 closest have answered, and a
/// dead verdict needs 16 answers (D45: ~25–50 nodes asked per walk on the live DHT).
pub const QUERIES_PER_WALK: f64 = 40.0;

/// Walks a pace of `rate` queries/s can feed within `budget` (at least 1): more at once would
/// split the permits so thin that none reaches a verdict before its deadline (D109).
pub fn walks_for_rate(rate: f64, budget: Duration) -> usize {
    ((rate * budget.as_secs_f64() / QUERIES_PER_WALK).floor() as usize).max(1)
}

pub const BOOTSTRAP: &[&str] = &[
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "dht.libtorrent.org:25401",
    "router.utorrent.com:6881",
];

/// Bloom estimates saturate around here (BEP 33), so callers show "8000+".
pub const ESTIMATE_CAP: u32 = 8000;
/// Nodes queried in parallel are picked among this many closest known ones.
const WALK_WIDTH: usize = 16;
/// The walk stops once this many closest known nodes have answered (BEP 5's K: the nodes that
/// store the swarm). Waiting for all of `WALK_WIDTH` let most walks run into their budget
/// (D45: 9.5 s average against the live DHT, 4.5 s with K).
const WALK_DONE: usize = 8;
const MAX_IN_FLIGHT: usize = 8;
const RPC_TIMEOUT: Duration = Duration::from_millis(1200);
const MAX_NODES: usize = 2000;
const BLOOM_BITS: usize = 2048;

#[derive(Clone, Debug, PartialEq)]
pub struct Bloom256(pub [u8; 256]);

impl Bloom256 {
    pub fn new() -> Self {
        Bloom256([0; 256])
    }
    /// BEP 33: sha1 of the raw address bytes (no port), bits from bytes 0–1 and 2–3 (LE) mod 2048.
    pub fn insert_ip(&mut self, ip: &std::net::IpAddr) {
        let h = match ip {
            IpAddr::V4(v) => sha1_smol::Sha1::from(v.octets()).digest().bytes(),
            IpAddr::V6(v) => sha1_smol::Sha1::from(v.octets()).digest().bytes(),
        };
        for i in [
            (h[0] as usize | (h[1] as usize) << 8) % BLOOM_BITS,
            (h[2] as usize | (h[3] as usize) << 8) % BLOOM_BITS,
        ] {
            self.0[i / 8] |= 1 << (i % 8);
        }
    }
    pub fn union(&mut self, other: &[u8]) {
        for (a, b) in self.0.iter_mut().zip(other) {
            *a |= *b;
        }
    }
    /// BEP 33 size estimate: `ln(c/m) / (k·ln(1 − 1/m))` with `c = min(m − 1, zero bits)`.
    pub fn estimate(&self) -> f64 {
        let m = BLOOM_BITS as f64;
        let zeros = self.0.iter().map(|b| b.count_zeros()).sum::<u32>() as f64;
        let c = zeros.min(m - 1.0);
        (c / m).ln() / (2.0 * (1.0 - 1.0 / m).ln())
    }
    /// Rounded estimate capped at [`ESTIMATE_CAP`]; an empty filter is 0 (the formula gives 0.5).
    pub fn count(&self) -> u32 {
        if self.0.iter().all(|&b| b == 0) {
            return 0;
        }
        self.estimate().round().min(ESTIMATE_CAP as f64) as u32
    }
}

impl Default for Bloom256 {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DhtScrape {
    pub seeds_est: u32,
    pub peers_est: u32,
    /// union(BFsd, BFpe) estimate, capped 8000.
    pub total_est: u32,
    pub values_ips: u32,
    pub nodes_queried: u32,
    pub bf_responses: u32,
    /// Answers with swarm data left out as node-farm / made-for-the-target ids (D45).
    pub ignored_answers: u32,
}

/// DHT scrape from the public bootstrap nodes. `nodes_queried` counts nodes that answered;
/// `peers_est`/`total_est` also include the `values` IPs (BEP 33's advice for nodes without BF).
pub async fn scrape(infohash: &[u8; 20], budget: std::time::Duration) -> crate::Result<DhtScrape> {
    let deadline = Instant::now() + budget;
    let bootstrap = resolve_bootstrap().await?;
    let seeds = bootstrap.into_iter().map(|a| (a, None)).collect();
    walk(
        seeds,
        infohash,
        deadline,
        deadline,
        None,
        AddrPolicy::PUBLIC,
        &Unit::free(),
    )
    .await?
    .scrape()
}

async fn resolve_bootstrap() -> Result<Vec<SocketAddr>> {
    let lookups = BOOTSTRAP.iter().map(|host| async move {
        let found = tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host(*host));
        match found.await {
            Ok(Ok(addrs)) => addrs.filter(SocketAddr::is_ipv4).collect(),
            _ => Vec::new(),
        }
    });
    let bootstrap: Vec<SocketAddr> = futures::future::join_all(lookups)
        .await
        .into_iter()
        .flatten()
        .collect();
    if bootstrap.is_empty() {
        return Err(Error::Network("DHT: no bootstrap node resolved".into()));
    }
    Ok(bootstrap)
}

/// Same walk from explicit bootstrap addresses (IPv4), e.g. a cached node list or a test node.
/// Only addresses `policy` allows are asked (tests on 127.0.0.1 pass
/// [`AddrPolicy::loopback_for_tests`]).
pub async fn scrape_from(
    bootstrap: &[SocketAddr],
    infohash: &[u8; 20],
    budget: Duration,
    policy: AddrPolicy,
) -> Result<DhtScrape> {
    let seeds = bootstrap.iter().map(|a| (*a, None)).collect();
    let deadline = Instant::now() + budget;
    walk(
        seeds,
        infohash,
        deadline,
        deadline,
        None,
        policy,
        &Unit::free(),
    )
    .await?
    .scrape()
}

/// Nodes a walk starts from when the cache has them.
const CACHE_SEEDS: usize = 24;
/// Below this many cached nodes a walk also asks the bootstrap routers.
const CACHE_MIN: usize = 64;
/// Resolved bootstrap addresses are used this long.
const BOOTSTRAP_TTL: Duration = Duration::from_secs(3600);
/// Resolved addresses none of which answered are looked up again once they are this old.
const BOOTSTRAP_RECHECK: Duration = Duration::from_secs(300);
/// Pause after a failed lookup of the bootstrap names.
const BOOTSTRAP_RETRY: Duration = Duration::from_secs(30);

type Resolving = futures::future::BoxFuture<'static, Result<Vec<SocketAddr>>>;

/// The bootstrap routers' addresses, resolved at most once per [`BOOTSTRAP_TTL`] for all the
/// walks of a checker (one lookup at a time: walks that start together wait for the same one).
struct Bootstrap {
    resolve: Box<dyn Fn() -> Resolving + Send + Sync>,
    known: tokio::sync::Mutex<Option<Resolved>>,
}

struct Resolved {
    /// Empty: the lookup failed and no earlier one had succeeded.
    addrs: Vec<SocketAddr>,
    at: Instant,
    until: Instant,
}

impl Bootstrap {
    async fn addrs(&self) -> Result<Vec<SocketAddr>> {
        let mut known = self.known.lock().await;
        if known.as_ref().is_none_or(|r| r.until <= Instant::now()) {
            let found = (self.resolve)().await;
            let at = Instant::now();
            *known = Some(match (found, known.take()) {
                (Ok(addrs), _) => Resolved {
                    addrs,
                    at,
                    until: at + BOOTSTRAP_TTL,
                },
                // The old addresses are better than none.
                (Err(_), old) => Resolved {
                    addrs: old.map(|r| r.addrs).unwrap_or_default(),
                    at,
                    until: at + BOOTSTRAP_RETRY,
                },
            });
        }
        match known.as_ref() {
            Some(r) if !r.addrs.is_empty() => Ok(r.addrs.clone()),
            _ => Err(Error::Network("DHT: no bootstrap node resolved".into())),
        }
    }

    /// No bootstrap router answered a walk: look the names up again soon.
    async fn unanswered(&self) {
        if let Some(r) = self.known.lock().await.as_mut() {
            r.until = r.until.min(r.at + BOOTSTRAP_RECHECK);
        }
    }
}

/// Nodes that answered earlier walks, by address, with their id and when they last answered.
/// Bounded: the longest-silent entries go first. Nodes that time out are dropped.
pub struct NodeCache {
    cap: usize,
    nodes: Mutex<HashMap<SocketAddr, ([u8; 20], Instant)>>,
    bootstrap: Bootstrap,
}

impl NodeCache {
    pub fn new(cap: usize) -> Self {
        Self::with_resolver(cap, Box::new(|| Box::pin(resolve_bootstrap())))
    }

    /// A cache that falls back to these addresses instead of resolving [`BOOTSTRAP`] (tests).
    pub fn with_bootstrap(cap: usize, bootstrap: Vec<SocketAddr>) -> Self {
        Self::with_resolver(
            cap,
            Box::new(move || Box::pin(std::future::ready(Ok(bootstrap.clone())))),
        )
    }

    fn with_resolver(cap: usize, resolve: Box<dyn Fn() -> Resolving + Send + Sync>) -> Self {
        Self {
            cap: cap.max(CACHE_SEEDS),
            nodes: Mutex::new(HashMap::new()),
            bootstrap: Bootstrap {
                resolve,
                known: tokio::sync::Mutex::new(None),
            },
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The `k` cached nodes closest (XOR) to `target`.
    fn closest(&self, target: &[u8; 20], k: usize) -> Vec<(SocketAddr, [u8; 20])> {
        let nodes = self.nodes.lock().unwrap();
        let mut all: Vec<([u8; 20], SocketAddr, [u8; 20])> = nodes
            .iter()
            .map(|(a, (id, _))| (std::array::from_fn(|i| id[i] ^ target[i]), *a, *id))
            .collect();
        if all.len() > k {
            all.select_nth_unstable(k - 1);
            all.truncate(k);
        }
        all.into_iter().map(|(_, a, id)| (a, id)).collect()
    }

    fn update(&self, answered: &[(SocketAddr, [u8; 20])], failed: &[SocketAddr]) {
        let now = Instant::now();
        let mut nodes = self.nodes.lock().unwrap();
        for a in failed {
            nodes.remove(a);
        }
        for (a, id) in answered {
            nodes.insert(*a, (*id, now));
        }
        if nodes.len() > self.cap {
            let mut by_age: Vec<(Instant, SocketAddr)> =
                nodes.iter().map(|(a, (_, at))| (*at, *a)).collect();
            let excess = nodes.len() - self.cap;
            by_age.select_nth_unstable(excess - 1);
            for (_, a) in &by_age[..excess] {
                nodes.remove(a);
            }
        }
    }
}

/// DHT scrape starting from the cached nodes closest to `infohash` (plus the bootstrap routers
/// while the cache is small or when no cached node answers); every node that answered goes back
/// into the cache, those that did not leave it.
pub async fn scrape_cached(
    cache: &NodeCache,
    infohash: &[u8; 20],
    budget: Duration,
) -> Result<DhtScrape> {
    scrape_paced(cache, infohash, budget, None, AddrPolicy::PUBLIC).await
}

/// [`scrape_cached`] with every query waiting for a permit of `pacer` (D109). The wait counts
/// against `budget`: a walk starved by a busy or braked pacer ends early, unanswered. Only
/// addresses `policy` allows are asked (D112). [`Error::Budget`]: the line had no room for the walk
/// ([`crate::linebudget`]), or not enough for it to find something: it says nothing about the hash.
pub async fn scrape_paced(
    cache: &NodeCache,
    infohash: &[u8; 20],
    budget: Duration,
    pacer: Option<&dyn WalkPacer>,
    policy: AddrPolicy,
) -> Result<DhtScrape> {
    scrape_in_turn(cache, infohash, budget, pacer, policy, Duration::ZERO).await
}

/// [`scrape_paced`], waiting up to `wait` for the line's room before `budget` starts.
pub(super) async fn scrape_in_turn(
    cache: &NodeCache,
    infohash: &[u8; 20],
    budget: Duration,
    pacer: Option<&dyn WalkPacer>,
    policy: AddrPolicy,
    wait: Duration,
) -> Result<DhtScrape> {
    let unit = netledger::global()
        .start(Kind::Walk, LOOKUP_NODES, wait)
        .await
        .ok_or_else(no_room)?;
    scrape_with(cache, infohash, budget, pacer, policy, &unit).await
}

/// [`scrape_paced`] out of `unit`.
async fn scrape_with(
    cache: &NodeCache,
    infohash: &[u8; 20],
    budget: Duration,
    pacer: Option<&dyn WalkPacer>,
    policy: AddrPolicy,
    unit: &Unit,
) -> Result<DhtScrape> {
    let r = scrape_within(cache, infohash, budget, pacer, policy, unit).await;
    match r {
        Ok(s) if s.nodes_queried >= super::DHT_MIN_NODES_FOR_DEAD || s.total_est > 0 => Ok(s),
        _ if unit.cut_short() => Err(no_room()),
        r => r,
    }
}

fn no_room() -> Error {
    Error::Budget("DHT: no room on the line for a walk".into())
}

async fn scrape_within(
    cache: &NodeCache,
    infohash: &[u8; 20],
    budget: Duration,
    pacer: Option<&dyn WalkPacer>,
    policy: AddrPolicy,
    unit: &Unit,
) -> Result<DhtScrape> {
    let deadline = Instant::now() + budget;
    let seeds: Vec<(SocketAddr, Option<[u8; 20]>)> = cache
        .closest(infohash, CACHE_SEEDS)
        .into_iter()
        .map(|(a, id)| (a, Some(id)))
        .collect();
    if cache.len() >= CACHE_MIN.min(cache.cap) {
        // Cached nodes only. After an outage or a line change they may all be dead: half the
        // budget without one answer, and the bootstrap routers get the other half.
        let half = deadline - budget / 2;
        let w = walk(seeds, infohash, deadline, half, pacer, policy, unit).await?;
        cache.update(&w.answered, &w.failed);
        if w.scrape.nodes_queried > 0 {
            return w.scrape();
        }
        return walk_bootstrap(cache, Vec::new(), infohash, deadline, pacer, policy, unit).await;
    }
    walk_bootstrap(cache, seeds, infohash, deadline, pacer, policy, unit).await
}

/// A walk from `seeds` and the bootstrap routers, for a small or dead cache.
async fn walk_bootstrap(
    cache: &NodeCache,
    mut seeds: Vec<(SocketAddr, Option<[u8; 20]>)>,
    infohash: &[u8; 20],
    deadline: Instant,
    pacer: Option<&dyn WalkPacer>,
    policy: AddrPolicy,
    unit: &Unit,
) -> Result<DhtScrape> {
    let addrs = tokio::time::timeout_at(deadline, cache.bootstrap.addrs())
        .await
        .unwrap_or_else(|_| Err(Error::Timeout("DHT: bootstrap lookup".into())));
    match addrs {
        Ok(b) => seeds.extend(b.into_iter().map(|a| (a, None))),
        Err(e) if seeds.is_empty() => return Err(e),
        Err(_) => {}
    }
    let w = walk(seeds, infohash, deadline, deadline, pacer, policy, unit).await?;
    cache.update(&w.answered, &w.failed);
    if w.scrape.nodes_queried == 0 {
        cache.bootstrap.unanswered().await;
    }
    w.scrape()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    New,
    InFlight {
        tid: [u8; 2],
        until: Instant,
    },
    Answered,
    Failed,
    /// Not asked: no room on the line. Nothing is known against it.
    Skipped,
}

struct Node {
    /// Unknown for bootstrap nodes until they answer: those sort last.
    id: Option<[u8; 20]>,
    state: State,
}

/// Swarm data one node sent (values and/or BEP 33 filters).
struct SwarmAnswer {
    src: SocketAddr,
    id: Option<[u8; 20]>,
    values: Vec<IpAddr>,
    bf: Vec<Vec<u8>>,
    seeds_bf: Option<Vec<u8>>,
}

/// An id sharing this many leading bits with the target was made for it: honest nodes near a
/// target share about log2(DHT size) ≈ 23 bits.
const SYBIL_PREFIX_BITS: u32 = 64;
/// One IP answering from this many ports in one walk is a node farm.
const SYBIL_PORTS_PER_IP: usize = 3;

struct Walk {
    target: [u8; 20],
    /// Addresses the walk may send to (D112).
    policy: AddrPolicy,
    nodes: HashMap<SocketAddr, Node>,
    swarm: Vec<SwarmAnswer>,
    answered: u32,
}

impl Walk {
    fn distance(&self, n: &Node) -> [u8; 20] {
        match n.id {
            Some(id) => std::array::from_fn(|i| id[i] ^ self.target[i]),
            None => [0xff; 20],
        }
    }

    /// Non-failed nodes, closest first, limited to the walk window. Suspicious nodes are left
    /// out: they sit "close" to every target and would end the walk before the real ones.
    fn window(&self) -> Vec<SocketAddr> {
        let ports = self.ports_per_ip();
        let mut live: Vec<_> = self
            .nodes
            .iter()
            .filter(|(a, n)| {
                !matches!(n.state, State::Failed | State::Skipped)
                    && !self.suspicious(a, n.id, &ports)
            })
            .map(|(a, n)| (self.distance(n), *a))
            .collect();
        live.sort_unstable();
        live.into_iter().take(WALK_WIDTH).map(|(_, a)| a).collect()
    }

    fn add_node(&mut self, addr: SocketAddr, id: [u8; 20]) {
        if addr.port() == 0 || !self.policy.allows(addr.ip()) || self.nodes.len() >= MAX_NODES {
            return;
        }
        self.nodes.entry(addr).or_insert(Node {
            id: Some(id),
            state: State::New,
        });
    }

    fn handle(&mut self, src: SocketAddr, msg: &[u8]) {
        let Ok(msg) = bencode::decode(msg) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(&src) else {
            return;
        };
        let tid = msg.get(b"t").and_then(Value::as_bytes);
        if !matches!(node.state, State::InFlight { tid: t, .. } if Some(&t[..]) == tid) {
            return;
        }
        let r = match msg.get(b"y").and_then(Value::as_bytes) {
            Some(b"r") => msg.get(b"r"),
            _ => None,
        };
        let Some(r) = r else {
            node.state = State::Failed;
            return;
        };
        node.state = State::Answered;
        if let Some(id) = r.get(b"id").and_then(Value::as_bytes)
            && let Ok(id) = <[u8; 20]>::try_from(id)
        {
            node.id = Some(id);
        }
        self.answered += 1;

        if let Some(nodes) = r.get(b"nodes").and_then(Value::as_bytes) {
            for c in nodes.as_chunks::<26>().0 {
                let id: [u8; 20] = c[..20].try_into().expect("20 bytes");
                let ip = std::net::Ipv4Addr::new(c[20], c[21], c[22], c[23]);
                let port = u16::from_be_bytes([c[24], c[25]]);
                self.add_node((ip, port).into(), id);
            }
        }
        let mut answer = SwarmAnswer {
            src,
            id: self.nodes.get(&src).and_then(|n| n.id),
            values: Vec::new(),
            bf: Vec::new(),
            seeds_bf: None,
        };
        for v in r
            .get(b"values")
            .and_then(Value::as_list)
            .unwrap_or_default()
        {
            match v.as_bytes() {
                Some(p) if p.len() == 6 => answer
                    .values
                    .push(IpAddr::from(<[u8; 4]>::try_from(&p[..4]).expect("4"))),
                Some(p) if p.len() == 18 => answer
                    .values
                    .push(IpAddr::from(<[u8; 16]>::try_from(&p[..16]).expect("16"))),
                _ => {}
            }
        }
        if let Some(bf) = r.get(b"BFsd").and_then(Value::as_bytes)
            && bf.len() == 256
        {
            answer.seeds_bf = Some(bf.to_vec());
        }
        if let Some(bf) = r.get(b"BFpe").and_then(Value::as_bytes)
            && bf.len() == 256
        {
            answer.bf.push(bf.to_vec());
        }
        if !answer.values.is_empty() || answer.seeds_bf.is_some() || !answer.bf.is_empty() {
            self.swarm.push(answer);
        }
    }

    fn ports_per_ip(&self) -> HashMap<IpAddr, usize> {
        let mut ports: HashMap<IpAddr, usize> = HashMap::new();
        for a in self.nodes.keys() {
            *ports.entry(a.ip()).or_default() += 1;
        }
        ports
    }

    /// Node farms and ids made for the target answer every lookup with made-up peers (seen on
    /// the live DHT, D45): they are not walked through and their swarm data is left out.
    fn suspicious(
        &self,
        addr: &SocketAddr,
        id: Option<[u8; 20]>,
        ports: &HashMap<IpAddr, usize>,
    ) -> bool {
        let prefix = id.map_or(0, |id| {
            let mut bits = 0;
            for (x, t) in id.iter().zip(&self.target) {
                let d = x ^ t;
                bits += d.leading_zeros();
                if d != 0 {
                    break;
                }
            }
            bits
        });
        prefix >= SYBIL_PREFIX_BITS
            || ports.get(&addr.ip()).copied().unwrap_or(0) >= SYBIL_PORTS_PER_IP
    }

    fn result(&self) -> DhtScrape {
        let mut seeds = Bloom256::new();
        let mut peers = Bloom256::new();
        let mut values: HashSet<IpAddr> = HashSet::new();
        let (mut bf_responses, mut ignored) = (0, 0);
        let ports = self.ports_per_ip();
        for a in &self.swarm {
            if self.suspicious(&a.src, a.id, &ports) {
                ignored += 1;
                continue;
            }
            values.extend(&a.values);
            if let Some(bf) = &a.seeds_bf {
                seeds.union(bf);
            }
            for bf in &a.bf {
                peers.union(bf);
            }
            if a.seeds_bf.is_some() || !a.bf.is_empty() {
                bf_responses += 1;
            }
        }
        for ip in &values {
            peers.insert_ip(ip);
        }
        let mut total = peers.clone();
        total.union(&seeds.0);
        DhtScrape {
            seeds_est: seeds.count(),
            peers_est: peers.count(),
            total_est: total.count(),
            values_ips: values.len() as u32,
            nodes_queried: self.answered,
            bf_responses,
            ignored_answers: ignored,
        }
    }
}

/// What a walk found, and which nodes answered (with their ids) or timed out, for the
/// [`NodeCache`]. A walk nobody answered is a `Walked` too: its dead nodes must leave the cache.
struct Walked {
    scrape: DhtScrape,
    answered: Vec<(SocketAddr, [u8; 20])>,
    failed: Vec<SocketAddr>,
}

impl Walked {
    fn scrape(self) -> Result<DhtScrape> {
        if self.scrape.nodes_queried == 0 {
            return Err(Error::Timeout("DHT: no node answered".into()));
        }
        Ok(self.scrape)
    }
}

/// Walk from `seeds` (address, id if known) until `deadline`, or `first_answer_by` while no node
/// has answered. With a `pacer`, each query first waits for one of its permits (never past that).
async fn walk(
    seeds: Vec<(SocketAddr, Option<[u8; 20]>)>,
    infohash: &[u8; 20],
    deadline: Instant,
    first_answer_by: Instant,
    pacer: Option<&dyn WalkPacer>,
    policy: AddrPolicy,
    unit: &Unit,
) -> Result<Walked> {
    let sock = UdpSocket::bind(SocketAddr::from(([0u8; 4], 0)))
        .await
        .map_err(|e| Error::Network(format!("DHT bind: {e}")))?;
    let port = sock.local_addr().map_or(0, |a| a.port());
    let my_id: [u8; 20] = rand::random();
    let mut next_tid: u16 = rand::random();
    let mut w = Walk {
        target: *infohash,
        policy,
        nodes: seeds
            .into_iter()
            .filter(|(a, _)| a.is_ipv4() && a.port() != 0 && policy.allows(a.ip()))
            .map(|(a, id)| {
                (
                    a,
                    Node {
                        id,
                        state: State::New,
                    },
                )
            })
            .collect(),
        swarm: Vec::new(),
        answered: 0,
    };
    let mut buf = vec![0u8; 4096];

    loop {
        // Answers that came in while the walk waited for a permit are read before anything
        // is judged late: a slow pacer must not turn answered nodes into failed ones (D109).
        while let Ok((n, src)) = sock.try_recv_from(&mut buf) {
            w.handle(src, &buf[..n]);
        }
        let deadline = if w.answered == 0 {
            first_answer_by
        } else {
            deadline
        };
        let now = Instant::now();
        for n in w.nodes.values_mut() {
            if matches!(n.state, State::InFlight { until, .. } if until <= now) {
                n.state = State::Failed;
            }
        }
        if now >= deadline {
            break;
        }
        let window = w.window();
        if !window.is_empty()
            && window
                .iter()
                .take(WALK_DONE)
                .all(|a| w.nodes[a].state == State::Answered)
        {
            break;
        }
        let mut in_flight = w
            .nodes
            .values()
            .filter(|n| matches!(n.state, State::InFlight { .. }))
            .count();
        let fresh: Vec<SocketAddr> = window
            .iter()
            .filter(|a| w.nodes[*a].state == State::New)
            .copied()
            .collect();
        let mut to_send: Vec<SocketAddr> = Vec::new();
        match pacer {
            // Unpaced: fill the in-flight slots at once.
            None => to_send.extend(
                fresh
                    .iter()
                    .take(MAX_IN_FLIGHT.saturating_sub(in_flight))
                    .copied(),
            ),
            // Paced: one query per permit, and keep reading answers while waiting for it.
            Some(p) => {
                if in_flight < MAX_IN_FLIGHT
                    && let Some(&addr) = fresh.first()
                {
                    let wake = next_wake(&w, deadline);
                    tokio::select! {
                        got = tokio::time::timeout_at(deadline, p.acquire()) => {
                            if got.is_err() {
                                continue; // deadline: the loop top ends the walk
                            }
                            to_send.push(addr);
                        }
                        r = tokio::time::timeout_at(wake, sock.recv_from(&mut buf)), if in_flight > 0 => {
                            if let Ok(Ok((n, src))) = r {
                                w.handle(src, &buf[..n]);
                            }
                            continue;
                        }
                    }
                }
            }
        }
        let sent = to_send.len();
        for addr in to_send {
            if !unit.take(addr.ip()) {
                w.nodes.get_mut(&addr).expect("in window").state = State::Skipped;
                continue;
            }
            let tid = next_tid.to_be_bytes();
            next_tid = next_tid.wrapping_add(1);
            let state = match sock.send_to(&get_peers(&my_id, infohash, &tid), addr).await {
                Ok(_) => {
                    netledger::global().udp(Class::Walk, port, addr);
                    in_flight += 1;
                    State::InFlight {
                        tid,
                        until: Instant::now() + RPC_TIMEOUT,
                    }
                }
                Err(_) => State::Failed,
            };
            w.nodes.get_mut(&addr).expect("in window").state = state;
        }
        if in_flight == 0 {
            if sent > 0 && unit.cut_short() {
                continue; // the next candidates may be free
            }
            break;
        }
        if pacer.is_some() && in_flight < MAX_IN_FLIGHT && fresh.len() > sent {
            continue; // a free slot and a node to ask: wait for the next permit (and answers)
        }
        let wake = next_wake(&w, deadline);
        if let Ok(Ok((n, src))) = tokio::time::timeout_at(wake, sock.recv_from(&mut buf)).await {
            w.handle(src, &buf[..n]);
        }
    }

    let mut answered = Vec::new();
    let mut failed = Vec::new();
    // Node farms stay out of the cache, or later walks would start from them.
    let ports = w.ports_per_ip();
    for (a, n) in &w.nodes {
        match (n.state, n.id) {
            (State::Answered, Some(id)) if w.suspicious(a, Some(id), &ports) => {}
            (State::Answered, Some(id)) => answered.push((*a, id)),
            (State::Failed, _) => failed.push(*a),
            _ => {}
        }
    }
    Ok(Walked {
        scrape: w.result(),
        answered,
        failed,
    })
}

/// When the walk next has to look at its queries: the earliest in-flight timeout, or `deadline`.
fn next_wake(w: &Walk, deadline: Instant) -> Instant {
    w.nodes
        .values()
        .filter_map(|n| match n.state {
            State::InFlight { until, .. } => Some(until),
            _ => None,
        })
        .min()
        .map_or(deadline, |u| u.min(deadline))
}

fn get_peers(my_id: &[u8; 20], infohash: &[u8; 20], tid: &[u8; 2]) -> Vec<u8> {
    let b = |s: &[u8]| Value::Bytes(s.to_vec());
    bencode::encode(&Value::Dict(vec![
        (
            b"a".to_vec(),
            Value::Dict(vec![
                (b"id".to_vec(), b(my_id)),
                (b"info_hash".to_vec(), b(infohash)),
                (b"scrape".to_vec(), Value::Int(1)),
            ]),
        ),
        (b"q".to_vec(), b(b"get_peers")),
        (b"ro".to_vec(), Value::Int(1)),
        (b"t".to_vec(), b(tid)),
        // The same honest client tag as the crawler (D115).
        (b"v".to_vec(), b(&crate::identity::KRPC_VERSION)),
        (b"y".to_vec(), b(b"q")),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D115: the seed checker's walks carry the same client tag as the crawler.
    #[test]
    fn get_peers_names_the_client() {
        let q = bencode::decode(&get_peers(&[1; 20], &[2; 20], b"aa")).unwrap();
        assert_eq!(
            q.get(b"v").and_then(Value::as_bytes),
            Some(&crate::identity::KRPC_VERSION[..])
        );
    }

    /// D112: `nodes` from an answer that point at the LAN, loopback, the tailnet or link-local
    /// space are never added to the walk, so no query is ever sent there.
    #[test]
    fn answer_nodes_outside_the_policy_are_dropped() {
        let target = [0x42u8; 20];
        let src: SocketAddr = "1.2.3.4:6881".parse().unwrap();
        let tid = [7u8, 9];
        let mut w = Walk {
            target,
            policy: AddrPolicy::PUBLIC,
            nodes: HashMap::from([(
                src,
                Node {
                    id: None,
                    state: State::InFlight {
                        tid,
                        until: Instant::now() + RPC_TIMEOUT,
                    },
                },
            )]),
            swarm: Vec::new(),
            answered: 0,
        };
        let mut compact = Vec::new();
        for (i, (ip, port)) in [
            ([192, 168, 1, 1], 80u16),
            ([127, 0, 0, 1], 5432),
            ([100, 64, 3, 4], 8443),
            ([10, 0, 0, 1], 6881),
            ([169, 254, 1, 1], 6881),
            ([87, 98, 162, 88], 6881),
        ]
        .into_iter()
        .enumerate()
        {
            let mut id = target;
            id[19] ^= i as u8 + 1;
            compact.extend_from_slice(&id);
            compact.extend_from_slice(&ip);
            compact.extend_from_slice(&port.to_be_bytes());
        }
        let b = |s: &[u8]| Value::Bytes(s.to_vec());
        let reply = Value::Dict(vec![
            (
                b"r".to_vec(),
                Value::Dict(vec![
                    (b"id".to_vec(), b(&[0x11; 20])),
                    (b"nodes".to_vec(), b(&compact)),
                ]),
            ),
            (b"t".to_vec(), b(&tid)),
            (b"y".to_vec(), b(b"r")),
        ]);
        w.handle(src, &bencode::encode(&reply));
        let mut addrs: Vec<SocketAddr> = w.nodes.keys().copied().collect();
        addrs.sort();
        let want: Vec<SocketAddr> = vec![src, "87.98.162.88:6881".parse().unwrap()];
        assert_eq!(addrs, want);
    }

    type Counter = std::sync::Arc<std::sync::atomic::AtomicUsize>;

    /// A resolver that counts its lookups and answers what `answer` gives for the n-th (1…).
    fn counting(
        answer: impl Fn(usize) -> Option<Vec<SocketAddr>> + Send + Sync + 'static,
    ) -> (Counter, Box<dyn Fn() -> Resolving + Send + Sync>) {
        let n = Counter::default();
        let c = n.clone();
        let resolve = Box::new(move || {
            let got = answer(c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1);
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                got.ok_or_else(|| Error::Network("test: no DNS".into()))
            }) as Resolving
        });
        (n, resolve)
    }

    fn lookups(n: &Counter) -> usize {
        n.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A DHT node on `ip` that answers every query with its id and no other node.
    async fn node(ip: std::net::Ipv4Addr, id: [u8; 20]) -> SocketAddr {
        let sock = UdpSocket::bind((ip, 0)).await.unwrap();
        let addr = sock.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok((n, src)) = sock.recv_from(&mut buf).await {
                let q = bencode::decode(&buf[..n]).unwrap();
                let reply = Value::Dict(vec![
                    (
                        b"r".to_vec(),
                        Value::Dict(vec![(b"id".to_vec(), Value::Bytes(id.to_vec()))]),
                    ),
                    (b"t".to_vec(), q.get(b"t").unwrap().clone()),
                    (b"y".to_vec(), Value::Bytes(b"r".to_vec())),
                ]);
                let _ = sock.send_to(&bencode::encode(&reply), src).await;
            }
        });
        addr
    }

    const LOCAL: AddrPolicy = AddrPolicy::loopback_for_tests();

    /// DHT-UDP-3 / NET-4: a cache with enough nodes needs no bootstrap router, so its walks look
    /// no name up (the old test compared the at most 24 seeds with 64: always "small").
    #[tokio::test]
    async fn a_full_cache_resolves_no_bootstrap_name() {
        let (n, resolve) = counting(|_| None);
        let cache = NodeCache::with_resolver(4096, resolve);
        let mut nodes = Vec::new();
        for i in 0..100u8 {
            let id = [i; 20];
            nodes.push((node([127, 0, 50, i + 1].into(), id).await, id));
        }
        cache.update(&nodes, &[]);
        for i in 0..5u8 {
            let s = scrape_paced(&cache, &[i; 20], Duration::from_secs(5), None, LOCAL)
                .await
                .unwrap();
            assert!(s.nodes_queried >= 8, "{s:?}");
        }
        assert_eq!(lookups(&n), 0);
        assert_eq!(cache.len(), 100, "nobody evicted");
    }

    /// A walk asks no more nodes than the line has room for, and one that found nothing because of
    /// that says so: it is not a check without an answer. The nodes it did not ask stay cached.
    #[tokio::test]
    async fn a_walk_short_of_room_proves_nothing() {
        let (_, resolve) = counting(|_| None);
        let cache = NodeCache::with_resolver(4096, resolve);
        let mut nodes = Vec::new();
        for i in 0..100u8 {
            let id = [i; 20];
            nodes.push((node([127, 0, 55, i + 1].into(), id).await, id));
        }
        cache.update(&nodes, &[]);
        let walk = async |dests| {
            let l = std::sync::Arc::new(netledger::Ledger::new());
            l.count_local(true);
            l.set_limits(Some(crate::linebudget::Limits {
                dests: Some(dests),
                ..Default::default()
            }));
            let unit = l.try_start(Kind::Walk, LOOKUP_NODES).unwrap();
            let long = Duration::from_secs(5);
            let r = scrape_with(&cache, &[0; 20], long, None, LOCAL, &unit).await;
            (r, l.line_state().unwrap().dests)
        };
        // A fifth of 25 is for walks.
        let (r, asked) = walk(25).await;
        assert!(matches!(r, Err(Error::Budget(_))), "{r:?}");
        assert_eq!((asked, cache.len()), (5, 100));
        let (r, asked) = walk(1000).await;
        assert!(r.unwrap().nodes_queried >= 8);
        assert!(asked >= 8);
    }

    /// A cache smaller than [`CACHE_MIN`] is full at its own cap.
    #[tokio::test]
    async fn a_small_capped_cache_resolves_nothing_once_full() {
        let (n, resolve) = counting(|_| None);
        let cache = NodeCache::with_resolver(1, resolve);
        let mut nodes = Vec::new();
        for i in 0..CACHE_SEEDS as u8 {
            let id = [i; 20];
            nodes.push((node([127, 0, 51, i + 1].into(), id).await, id));
        }
        cache.update(&nodes, &[]);
        scrape_paced(&cache, &[3; 20], Duration::from_secs(5), None, LOCAL)
            .await
            .unwrap();
        assert_eq!(lookups(&n), 0);
    }

    /// After an outage every cached node may be dead: the walk still answers through the
    /// bootstrap routers, and the dead nodes it asked leave the cache.
    #[tokio::test]
    async fn a_cache_of_dead_nodes_recovers() {
        let boot = node([127, 0, 52, 1].into(), [0xee; 20]).await;
        let (n, resolve) = counting(move |_| Some(vec![boot]));
        let cache = NodeCache::with_resolver(4096, resolve);
        // Bound, never read: they stay silent.
        let mut silent = Vec::new();
        for i in 0..100u8 {
            let s = std::net::UdpSocket::bind((std::net::Ipv4Addr::new(127, 0, 53, i + 1), 0));
            let s = s.unwrap();
            cache.update(&[(s.local_addr().unwrap(), [i + 1; 20])], &[]);
            silent.push(s);
        }
        let s = scrape_paced(&cache, &[0; 20], Duration::from_secs(10), None, LOCAL)
            .await
            .expect("the bootstrap router answers");
        assert_eq!(s.nodes_queried, 1);
        assert_eq!(lookups(&n), 1);
        assert_eq!(
            cache.len(),
            100 - CACHE_SEEDS + 1,
            "24 dead out, 1 alive in"
        );
        let left = cache.closest(&[0; 20], CACHE_SEEDS);
        assert!(
            left.iter().all(|(_, id)| id[0] > CACHE_SEEDS as u8),
            "the next walk does not start from the dead ones"
        );
    }

    /// A walk nobody answers at all still cleans the cache.
    #[tokio::test]
    async fn a_failed_walk_drops_its_dead_nodes() {
        let (n, resolve) = counting(|_| None);
        let cache = NodeCache::with_resolver(4096, resolve);
        let quiet = std::net::UdpSocket::bind("127.0.54.1:0").unwrap();
        cache.update(&[(quiet.local_addr().unwrap(), [1; 20])], &[]);
        let r = scrape_paced(&cache, &[0; 20], Duration::from_secs(3), None, LOCAL).await;
        assert!(r.is_err());
        assert_eq!(cache.len(), 0);
        assert_eq!(lookups(&n), 1);
    }

    /// 32 walks start at once with an empty cache: one lookup, reused for an hour.
    #[tokio::test(start_paused = true)]
    async fn bootstrap_addresses_are_shared_for_an_hour() {
        let a: SocketAddr = "87.98.162.88:6881".parse().unwrap();
        let (n, resolve) = counting(move |_| Some(vec![a]));
        let cache = NodeCache::with_resolver(4096, resolve);
        let all = futures::future::join_all((0..32).map(|_| cache.bootstrap.addrs())).await;
        assert!(all.into_iter().all(|r| r.unwrap() == [a]));
        assert_eq!(lookups(&n), 1);
        tokio::time::advance(Duration::from_secs(3500)).await;
        cache.bootstrap.addrs().await.unwrap();
        assert_eq!(lookups(&n), 1);
        tokio::time::advance(Duration::from_secs(200)).await;
        cache.bootstrap.addrs().await.unwrap();
        assert_eq!(lookups(&n), 2);
        // Nobody behind the addresses answered: asked again after 5 min, not after an hour, and
        // not at once (an outage must not turn into a lookup per walk).
        cache.bootstrap.unanswered().await;
        cache.bootstrap.addrs().await.unwrap();
        assert_eq!(lookups(&n), 2);
        tokio::time::advance(BOOTSTRAP_RECHECK).await;
        cache.bootstrap.addrs().await.unwrap();
        assert_eq!(lookups(&n), 3);
    }

    /// A failed lookup is not repeated by every walk, and never loses known addresses.
    #[tokio::test(start_paused = true)]
    async fn a_failed_bootstrap_lookup_is_retried_later() {
        let a: SocketAddr = "87.98.162.88:6881".parse().unwrap();
        let (n, resolve) = counting(move |i| (i == 2).then(|| vec![a]));
        let cache = NodeCache::with_resolver(4096, resolve);
        for _ in 0..10 {
            assert!(cache.bootstrap.addrs().await.is_err());
        }
        assert_eq!(lookups(&n), 1);
        tokio::time::advance(BOOTSTRAP_RETRY).await;
        assert_eq!(cache.bootstrap.addrs().await.unwrap(), [a]);
        tokio::time::advance(BOOTSTRAP_TTL).await;
        assert_eq!(cache.bootstrap.addrs().await.unwrap(), [a], "the old ones");
        assert_eq!(lookups(&n), 3);
    }
}
