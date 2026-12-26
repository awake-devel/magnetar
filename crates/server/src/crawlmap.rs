//! Crawl map (D101–D105, docs/CRAWLMAP.md): where discoveries come from (DHT routes, relay
//! sources, machines) and which countries and networks (AS numbers) lead to them.
//!
//! **Privacy rule (D101, user decision 2026-10-27).** No IP address is ever stored, logged,
//! sent to the app or written to disk — not raw, not hashed. An address is turned into a
//! [`GeoCode`] (country, AS number) here, in memory, at the moment it is counted, and dropped.
//! Only aggregate counters by code are kept ([`Tally`] → `geo_counts_*`). The "nodes heard
//! from" counter dedupes in memory with a Bloom filter keyed by a random per-day SipHash key
//! (never written, replaced at each UTC day), so not even a keyed hash of an address outlives
//! the day or leaves the process. Relay hosts get the same treatment: their resolved address
//! becomes `relays.geo_cc` / `geo_asn` and is dropped.

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::BuildHasher;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use magnetar_core::api::{
    CrawlMap as CrawlMapAnswer, CrawlSources, DhtRouteHour, GeoCount, MachineSources, NostrSources,
    RelaySourceCount, RelayYield,
};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::daemons::stop_requested;
use crate::geo::{self, GeoCode, GeoConfig, GeoMode, Resolver, Unavailable};

/// How often the in-memory tally is written (and machine rates sampled).
pub const FLUSH_EVERY: Duration = Duration::from_secs(60);
/// Hourly rows older than this are deleted (the window is 24 h).
pub const HOURLY_KEEP_SECS: i64 = 49 * 3600;
/// Geo database refresh check.
pub const REFRESH_EVERY: Duration = Duration::from_secs(24 * 3600);
/// Relay hosts are resolved again after this, a batch per [`RELAY_EVERY`].
pub const RELAY_RECHECK_SECS: i64 = 24 * 3600;
pub(crate) const RELAY_EVERY: Duration = Duration::from_secs(600);
pub(crate) const RELAY_BATCH: i64 = 300;
pub(crate) const RELAY_SNAPSHOT_EVERY: Duration = Duration::from_secs(600);
const DNS_TIMEOUT: Duration = Duration::from_secs(5);
/// Answers are cached this long.
pub(crate) const MAP_TTL: Duration = Duration::from_secs(60);
pub(crate) const SOURCES_TTL: Duration = Duration::from_secs(60);
pub const TOP_NETWORKS: usize = 50;
pub const TOP_RELAYS: i64 = 20;
/// AS names already written or queued; cleared beyond this (names are then written again).
const NAMED_MAX: usize = 200_000;
/// Worker uploads: most tally rows / names accepted per triage request.
pub const MAX_UPLOAD_ROWS: usize = 20_000;
/// Most node-count rows / AS names a worker sends with one triage request (D113): with 2000
/// triage items that stays under ~800 KB, inside the triage route's 1 MiB body limit
/// ([`crate::fleet::TRIAGE_BODY_LIMIT`]). The rest waits for the next request.
pub const UPLOAD_ROWS_PER_TRIAGE: usize = 2_000;
pub const UPLOAD_NAMES_PER_TRIAGE: usize = 1_000;

/// Bloom filter sizes (bits, log2): the server sees ~1–2 M DHT nodes a day (2 MiB, ~3 %
/// false "already seen" at 2 M), a worker fewer (512 KiB).
pub const NODE_BITS_SERVER: u32 = 24;
pub const NODE_BITS_WORKER: u32 = 22;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Layer {
    Dht,
    Nostr,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Layer::Dht => "dht",
            Layer::Nostr => "nostr",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Metric {
    /// Distinct hashes a node gave us (after the seen filter).
    Hashes,
    /// DHT torrents stored whose hash was first heard from there.
    Stored,
    /// Nodes heard from, once per UTC day.
    Nodes,
    /// New events / torrent events relays there delivered.
    Events,
    Torrents,
}

impl Metric {
    pub fn as_str(self) -> &'static str {
        match self {
            Metric::Hashes => "hashes",
            Metric::Stored => "stored",
            Metric::Nodes => "nodes",
            Metric::Events => "events",
            Metric::Torrents => "torrents",
        }
    }
}

/// Metrics of a layer, in the order of `CrawlMap.metrics`.
pub fn metrics_of(layer: Layer) -> &'static [&'static str] {
    match layer {
        Layer::Dht => &["hashes", "stored", "nodes"],
        Layer::Nostr => &["relays", "events", "torrents"],
    }
}

/// Distinct addresses per UTC day, without keeping them: a Bloom filter over a keyed SipHash
/// whose random key is replaced (and the bits cleared) when the day changes. Never persisted.
struct NodeFilter {
    bits: Vec<u64>,
    keys: RandomState,
    day: i64,
}

impl NodeFilter {
    fn new(log2_bits: u32) -> Self {
        Self {
            bits: vec![0; 1 << log2_bits.saturating_sub(6)],
            keys: RandomState::new(),
            day: i64::MIN,
        }
    }

    /// True the first time `ip` is offered today (and for ~3 % of repeats it says false for a
    /// new one: the count is a slight undercount).
    fn insert(&mut self, ip: Ipv4Addr, now: i64) -> bool {
        let day = now.div_euclid(86_400);
        if day != self.day {
            self.bits.fill(0);
            self.keys = RandomState::new();
            self.day = day;
        }
        let h = self.keys.hash_one(ip.octets());
        let m = (self.bits.len() * 64) as u64;
        let (a, b) = (h & 0xffff_ffff, (h >> 32) | 1);
        let mut new = false;
        for i in 0..3u64 {
            let bit = a.wrapping_add(i.wrapping_mul(b)) % m;
            let (w, mask) = ((bit / 64) as usize, 1u64 << (bit % 64));
            if self.bits[w] & mask == 0 {
                new = true;
                self.bits[w] |= mask;
            }
        }
        new
    }
}

/// Aggregate counts waiting to be written, and AS names to record.
#[derive(Default)]
pub struct Tally {
    counts: HashMap<(Layer, Metric, GeoCode), u64>,
    names: HashMap<u32, String>,
    named: HashSet<u32>,
}

impl Tally {
    fn add(&mut self, layer: Layer, metric: Metric, code: GeoCode, n: u64) {
        if n > 0 {
            *self.counts.entry((layer, metric, code)).or_default() += n;
        }
    }

    fn wants_name(&self, asn: u32) -> bool {
        asn != 0 && !self.named.contains(&asn)
    }

    fn name(&mut self, asn: u32, org: String) {
        if asn == 0 || org.is_empty() {
            return;
        }
        if self.named.len() >= NAMED_MAX {
            self.named.clear();
        }
        self.named.insert(asn);
        self.names.insert(asn, org);
    }
}

/// One machine's stored total over time (for `stored_per_min`).
type RateRing = VecDeque<(i64, u64)>;

/// Shared by the DHT pipeline, the worker endpoints, the API and `db::crawlmap::server_loop`.
pub struct CrawlMap {
    mode: GeoMode,
    db: RwLock<Option<Arc<dyn Resolver>>>,
    unavailable: Mutex<Option<Unavailable>>,
    tally: Mutex<Tally>,
    nodes: Mutex<NodeFilter>,
    pub(crate) map_cache: Mutex<HashMap<(Layer, bool), (Instant, CrawlMapAnswer)>>,
    pub(crate) sources_cache: Mutex<Option<(Instant, CrawlSources)>>,
    relay_snap: Mutex<Option<HashMap<String, (i64, i64)>>>,
    rates: Mutex<HashMap<String, RateRing>>,
    relay_recheck: bool,
}

impl Default for CrawlMap {
    fn default() -> Self {
        Self::new(GeoMode::On, NODE_BITS_SERVER)
    }
}

impl std::fmt::Debug for CrawlMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrawlMap")
            .field("mode", &self.mode)
            .field("available", &self.resolver().is_some())
            .finish()
    }
}

impl CrawlMap {
    pub fn new(mode: GeoMode, node_bits: u32) -> Self {
        Self {
            mode,
            db: RwLock::default(),
            unavailable: Mutex::new(Some(if mode == GeoMode::Off {
                Unavailable::Disabled
            } else {
                Unavailable::Missing
            })),
            tally: Mutex::default(),
            nodes: Mutex::new(NodeFilter::new(node_bits)),
            map_cache: Mutex::default(),
            sources_cache: Mutex::default(),
            relay_snap: Mutex::default(),
            rates: Mutex::default(),
            relay_recheck: true,
        }
    }

    /// Whether relay hosts are resolved again after [`RELAY_RECHECK_SECS`]. Off while no relay is
    /// crawled: then only a relay never located is, once.
    pub fn with_relay_recheck(mut self, on: bool) -> Self {
        self.relay_recheck = on;
        self
    }

    /// Relays located before this are resolved again.
    pub(crate) fn relay_recheck_before(&self, now: i64) -> i64 {
        if self.relay_recheck {
            now - RELAY_RECHECK_SECS
        } else {
            0
        }
    }

    pub fn mode(&self) -> GeoMode {
        self.mode
    }

    /// Install (or replace) the database; counting starts.
    pub fn set_resolver(&self, r: Arc<dyn Resolver>) {
        if self.mode == GeoMode::Off {
            return;
        }
        *self.db.write().unwrap() = Some(r);
        *self.unavailable.lock().unwrap() = None;
    }

    pub fn set_unavailable(&self, why: Unavailable) {
        *self.unavailable.lock().unwrap() = Some(why);
    }

    pub fn resolver(&self) -> Option<Arc<dyn Resolver>> {
        self.db.read().unwrap().clone()
    }

    /// Resolve and forget: the code, recording the AS name the first time an AS shows up.
    pub(crate) fn code_of(&self, db: &dyn Resolver, ip: IpAddr) -> GeoCode {
        let hit = db.lookup(ip, false);
        if self.tally.lock().unwrap().wants_name(hit.code.asn)
            && let Some(org) = db.lookup(ip, true).org
        {
            self.tally.lock().unwrap().name(hit.code.asn, org);
        }
        hit.code
    }

    /// A DHT node told us about a hash: counted once per node and UTC day (`nodes`).
    pub fn dht_node(&self, from: Option<SocketAddrV4>, now: i64) {
        let (Some(a), Some(db)) = (from, self.resolver()) else {
            return;
        };
        if !self.nodes.lock().unwrap().insert(*a.ip(), now) {
            return;
        }
        let code = self.code_of(db.as_ref(), IpAddr::V4(*a.ip()));
        self.tally
            .lock()
            .unwrap()
            .add(Layer::Dht, Metric::Nodes, code, 1);
    }

    /// Codes of the nodes that told us about these hashes (None: no database, or no address).
    /// `count`: also count them as `hashes` here (the server; a worker's are counted by the
    /// server from its triage request).
    pub fn dht_hashes(
        &self,
        from: impl IntoIterator<Item = Option<SocketAddrV4>>,
        count: bool,
    ) -> Vec<Option<GeoCode>> {
        let db = self.resolver();
        let out: Vec<Option<GeoCode>> = from
            .into_iter()
            .map(|f| match (&db, f) {
                (Some(db), Some(a)) => Some(self.code_of(db.as_ref(), IpAddr::V4(*a.ip()))),
                (Some(_), None) => Some(GeoCode::UNKNOWN),
                _ => None,
            })
            .collect();
        if count {
            let mut t = self.tally.lock().unwrap();
            for c in out.iter().flatten() {
                t.add(Layer::Dht, Metric::Hashes, *c, 1);
            }
        }
        out
    }

    pub fn add(&self, layer: Layer, metric: Metric, code: GeoCode, n: u64) {
        self.tally.lock().unwrap().add(layer, metric, code, n);
    }

    /// New DHT torrents and where their hash came from (`PersistOutcome.stored_geo`).
    pub fn add_stored(&self, codes: &[GeoCode]) {
        let mut t = self.tally.lock().unwrap();
        for c in codes {
            t.add(Layer::Dht, Metric::Stored, *c, 1);
        }
    }

    /// Worker: the node counts and new AS names to send with the next triage request.
    pub fn take_upload(
        &self,
    ) -> (
        Vec<crate::fleet::proto::GeoTally>,
        Vec<crate::fleet::proto::AsName>,
    ) {
        let mut t = self.tally.lock().unwrap();
        let mut rows = Vec::new();
        t.counts.retain(|(l, m, c), n| {
            if *l == Layer::Dht && *m == Metric::Nodes && rows.len() < UPLOAD_ROWS_PER_TRIAGE {
                rows.push(crate::fleet::proto::GeoTally {
                    cc: c.country().map(str::to_string),
                    asn: c.asn(),
                    n: *n,
                });
                false
            } else {
                true
            }
        });
        let take: Vec<u32> = t
            .names
            .keys()
            .take(UPLOAD_NAMES_PER_TRIAGE)
            .copied()
            .collect();
        let names: Vec<crate::fleet::proto::AsName> = take
            .into_iter()
            .filter_map(|asn| {
                let org = t.names.remove(&asn)?;
                Some(crate::fleet::proto::AsName { asn, org })
            })
            .collect();
        (rows, names)
    }

    /// Server: what a worker sent with its triage request.
    pub fn add_upload(
        &self,
        nodes: &[crate::fleet::proto::GeoTally],
        names: &[crate::fleet::proto::AsName],
    ) {
        if self.mode == GeoMode::Off {
            return;
        }
        let mut t = self.tally.lock().unwrap();
        for r in nodes.iter().take(MAX_UPLOAD_ROWS) {
            let code = GeoCode::from_parts(r.cc.as_deref(), r.asn);
            t.add(Layer::Dht, Metric::Nodes, code, r.n.min(1 << 32));
        }
        for n in names.iter().take(MAX_UPLOAD_ROWS) {
            let org = geo::clean_org(&n.org);
            if t.wants_name(n.asn) {
                t.name(n.asn, org);
            }
        }
    }

    pub(crate) fn take_pending(&self) -> Pending {
        let mut t = self.tally.lock().unwrap();
        Pending {
            counts: std::mem::take(&mut t.counts),
            names: std::mem::take(&mut t.names),
        }
    }

    /// Counts that could not be written go back into the tally.
    pub(crate) fn give_back(&self, pending: Pending) {
        let mut t = self.tally.lock().unwrap();
        for ((l, m, c), n) in pending.counts {
            t.add(l, m, c, n);
        }
        for (a, o) in pending.names {
            t.names.entry(a).or_insert(o);
        }
    }

    /// Add what each relay delivered since the last call.
    pub(crate) fn count_relays(&self, rows: Vec<RelayCounters>) {
        let mut snap = self.relay_snap.lock().unwrap();
        let first = snap.is_none();
        let prev = snap.get_or_insert_with(HashMap::new);
        let mut t = self.tally.lock().unwrap();
        for (url, ev, tor, cc, asn) in rows {
            if !first {
                let (pe, pt) = prev.get(&url).copied().unwrap_or((0, 0));
                let code =
                    GeoCode::from_parts(cc.as_deref(), asn.and_then(|a| u32::try_from(a).ok()));
                t.add(Layer::Nostr, Metric::Events, code, (ev - pe).max(0) as u64);
                t.add(
                    Layer::Nostr,
                    Metric::Torrents,
                    code,
                    (tor - pt).max(0) as u64,
                );
            }
            prev.insert(url, (ev, tor));
        }
    }

    /// Record each machine's stored total (for `stored_per_min`, ~10 minutes).
    pub fn sample_rates(&self, machines: &[MachineSources], now: i64) {
        let mut r = self.rates.lock().unwrap();
        for m in machines {
            let ring = r.entry(m.name.clone()).or_default();
            ring.push_back((now, m.dht_stored));
            while ring.len() > 11 || ring.front().is_some_and(|(t, _)| now - t > 660) {
                ring.pop_front();
            }
        }
    }

    pub(crate) fn rate(&self, name: &str, now: i64, stored: u64) -> f64 {
        let r = self.rates.lock().unwrap();
        match r.get(name).and_then(|ring| ring.front()) {
            Some((t, s)) if now - t >= 60 && stored >= *s => {
                (stored - s) as f64 / ((now - t) as f64 / 60.0)
            }
            _ => 0.0,
        }
    }

    /// Everything of a map answer that is not counted.
    pub(crate) fn describe(
        &self,
        a: &mut CrawlMapAnswer,
        layer: Layer,
        day: bool,
        since_meta: Option<i64>,
        now: i64,
    ) {
        let from = now - 86_400;
        let metrics = metrics_of(layer);
        let db = self.resolver();
        a.layer = layer.as_str().into();
        a.window = if day { "day" } else { "all" }.into();
        a.available = db.is_some();
        a.reason = self
            .unavailable
            .lock()
            .unwrap()
            .filter(|_| db.is_none())
            .map(|u| u.as_str().to_string());
        a.database = db.map(|d| d.info());
        a.attribution = geo::ATTRIBUTION.into();
        a.metrics = metrics.iter().map(|s| s.to_string()).collect();
        a.since = since_meta.map(|s| if day { s.max(from) } else { s });
        a.computed_at = now;
    }
}

/// The counters and hourly series of each DHT route: hashes first triaged, torrents stored.
pub const ROUTE_SERIES: [&str; 6] = [
    "dht_seen_sample",
    "dht_seen_get_peers",
    "dht_seen_announce",
    "dht_stored_sample",
    "dht_stored_get_peers",
    "dht_stored_announce",
];

/// Start of the first of the 48 hours shown.
pub(crate) fn first_route_hour(now: i64) -> i64 {
    now - now.rem_euclid(3600) - 47 * 3600
}

/// 48 hours from `first`, filled from `(series, bucket, value)`.
pub(crate) fn hours_from(first: i64, rows: Vec<(String, i64, i64)>) -> Vec<DhtRouteHour> {
    let mut out: Vec<DhtRouteHour> = (0..48)
        .map(|i| DhtRouteHour {
            bucket: first + i * 3600,
            ..Default::default()
        })
        .collect();
    for (m, b, v) in rows {
        let Some(h) = out.get_mut(((b - first) / 3600) as usize) else {
            continue;
        };
        let v = v.max(0) as u64;
        let (t, slot) = match m
            .split_once('_')
            .map(|x| x.1)
            .and_then(|r| r.split_once('_'))
        {
            Some(("seen", r)) => (&mut h.seen, r),
            Some(("stored", r)) => (&mut h.stored, r),
            _ => continue,
        };
        match slot {
            "sample" => t.sample += v,
            "get_peers" => t.get_peers += v,
            "announce" => t.announce += v,
            _ => {}
        }
    }
    out
}

/// `(source, relays, enabled, delivering, events, torrents)`.
pub(crate) type SourceRow = (String, i64, i64, i64, i64, i64);
/// `(url, source, enabled, ok in 24 h, events, torrents, country, AS number, AS name)`.
pub(crate) type TopRelay = (
    String,
    String,
    bool,
    bool,
    i64,
    i64,
    Option<String>,
    Option<i32>,
    Option<String>,
);
/// `(url, events_found, torrents_found, geo_cc, geo_asn)`.
pub(crate) type RelayCounters = (String, i64, i64, Option<String>, Option<i32>);

/// What waits to be written.
pub(crate) struct Pending {
    counts: HashMap<(Layer, Metric, GeoCode), u64>,
    pub(crate) names: HashMap<u32, String>,
}

impl Pending {
    pub(crate) fn is_empty(&self) -> bool {
        self.counts.is_empty() && self.names.is_empty()
    }

    /// The counts in key order.
    pub(crate) fn rows(&self) -> BTreeMap<(Layer, Metric, GeoCode), u64> {
        self.counts.iter().map(|(k, v)| (*k, *v)).collect()
    }
}

/// The `nostr` half of `GET /api/v1/stats/sources`.
pub(crate) fn nostr_sources(
    by_source: Vec<SourceRow>,
    top: Vec<TopRelay>,
    since: Option<i64>,
) -> NostrSources {
    let u = |x: i64| x.max(0) as u64;
    NostrSources {
        by_source: by_source
            .into_iter()
            .map(
                |(source, relays, enabled, delivered, events, torrents)| RelaySourceCount {
                    source,
                    relays: u(relays),
                    enabled: u(enabled),
                    delivered: u(delivered),
                    events: u(events),
                    torrents: u(torrents),
                },
            )
            .collect(),
        top_relays: top
            .into_iter()
            .map(|(url, source, enabled, ok, ev, tor, cc, asn, org)| {
                let code = cc
                    .as_deref()
                    .map(|c| GeoCode::from_parts(Some(c), asn.and_then(|a| u32::try_from(a).ok())));
                RelayYield {
                    url: redact_ip_host(&url),
                    source,
                    enabled,
                    ok_24h: ok,
                    events: u(ev),
                    torrents: u(tor),
                    country: code.and_then(|c| c.country().map(str::to_string)),
                    asn: code.and_then(|c| c.asn()),
                    as_org: org,
                }
            })
            .collect(),
        torrents_since: since,
    }
}

/// Countries, top networks, unknown and totals from (metric index, code, value) rows.
pub fn aggregate(n: usize, rows: &[(usize, GeoCode, u64)]) -> CrawlMapAnswer {
    let mut countries: HashMap<[u8; 2], Vec<u64>> = HashMap::new();
    // AS number → (counts, first-metric count per country).
    type Net = (Vec<u64>, HashMap<[u8; 2], u64>);
    let mut nets: HashMap<u32, Net> = HashMap::new();
    let mut unknown = vec![0u64; n];
    let mut totals = vec![0u64; n];
    for (i, c, v) in rows {
        let (i, v) = (*i, *v);
        if i >= n {
            continue;
        }
        totals[i] += v;
        match c.country() {
            Some(_) => countries.entry(c.cc).or_insert_with(|| vec![0; n])[i] += v,
            None => unknown[i] += v,
        }
        if c.asn != 0 {
            let e = nets
                .entry(c.asn)
                .or_insert_with(|| (vec![0; n], HashMap::new()));
            e.0[i] += v;
            if c.country().is_some() {
                *e.1.entry(c.cc).or_default() += v;
            }
        }
    }
    let mut cs: Vec<GeoCount> = countries
        .into_iter()
        .map(|(cc, counts)| GeoCount {
            country: Some(String::from_utf8_lossy(&cc).into_owned()),
            counts,
            ..Default::default()
        })
        .collect();
    cs.sort_by(|a, b| {
        b.counts
            .cmp(&a.counts)
            .then_with(|| a.country.cmp(&b.country))
    });
    let mut ns: Vec<GeoCount> = nets
        .into_iter()
        .map(|(asn, (counts, by_cc))| GeoCount {
            country: by_cc
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(cc, _)| String::from_utf8_lossy(&cc).into_owned()),
            asn: Some(asn),
            as_org: None,
            counts,
        })
        .collect();
    ns.sort_by(|a, b| b.counts.cmp(&a.counts).then_with(|| a.asn.cmp(&b.asn)));
    ns.truncate(TOP_NETWORKS);
    CrawlMapAnswer {
        countries: cs,
        networks: ns,
        unknown,
        totals,
        ..Default::default()
    }
}

/// The address a relay URL's host resolves to (IPv4 first), for one lookup. Onion / I2P /
/// local names and failures: None.
pub(crate) async fn relay_addr(url: &str) -> Option<IpAddr> {
    let u = url::Url::parse(url).ok()?;
    let port = u.port_or_known_default().unwrap_or(443);
    match u.host()? {
        url::Host::Ipv4(a) => Some(IpAddr::V4(a)),
        url::Host::Ipv6(a) => Some(IpAddr::V6(a)),
        url::Host::Domain(d) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            if [".onion", ".i2p", ".local", ".localhost", ".internal"]
                .iter()
                .any(|s| d.ends_with(s))
                || d == "localhost"
            {
                return None;
            }
            let addrs: Vec<IpAddr> =
                tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((d.as_str(), port)))
                    .await
                    .ok()?
                    .ok()?
                    .map(|s| s.ip())
                    .collect();
            addrs
                .iter()
                .find(|a| a.is_ipv4())
                .or(addrs.first())
                .copied()
        }
    }
}

/// A relay URL whose host is an IP literal is shown without it (D101 applies to relays too).
pub fn redact_ip_host(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) if matches!(u.host(), Some(url::Host::Ipv4(_) | url::Host::Ipv6(_))) => {
            format!("{}://(IP address)", u.scheme())
        }
        _ => url.to_string(),
    }
}

/// Keep the database current (download / monthly refresh) and installed in `map`.
pub async fn refresh_loop(map: Arc<CrawlMap>, cfg: GeoConfig, mut stop: watch::Receiver<bool>) {
    if cfg.mode == GeoMode::Off {
        map.set_unavailable(Unavailable::Disabled);
        return;
    }
    loop {
        let c = cfg.clone();
        let r = geo::refresh(&c, magnetar_core::now()).await;
        match r {
            Ok(db) => {
                tracing::info!(
                    "geo: {} (country build {}, ASN build {:?}) from {}",
                    if db.asn_build().is_some() {
                        "country + ASN"
                    } else {
                        "country only"
                    },
                    db.country_build(),
                    db.asn_build(),
                    cfg.dir.display()
                );
                map.set_resolver(Arc::new(db));
            }
            Err((why, e)) => {
                tracing::warn!("geo: crawl map unavailable ({}): {e}", why.as_str());
                if map.resolver().is_none() {
                    map.set_unavailable(why);
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(REFRESH_EVERY) => {}
            _ = stop_requested(&mut stop) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_filter_counts_once_per_day() {
        let mut f = NodeFilter::new(16);
        let a: Ipv4Addr = "198.51.100.7".parse().unwrap();
        assert!(f.insert(a, 86_400 * 10 + 5));
        assert!(!f.insert(a, 86_400 * 10 + 500));
        // A new UTC day: new key, cleared bits.
        assert!(f.insert(a, 86_400 * 11 + 1));
        let mut new = 0;
        for i in 0..1000u32 {
            if f.insert(Ipv4Addr::from(0x0a00_0000 + i), 86_400 * 11 + 2) {
                new += 1;
            }
        }
        assert!(new > 990, "{new}");
    }

    #[test]
    fn aggregates_countries_and_networks() {
        let fr = GeoCode::from_parts(Some("FR"), Some(3215));
        let fr2 = GeoCode::from_parts(Some("FR"), Some(12322));
        let de = GeoCode::from_parts(Some("DE"), Some(3215));
        let unk = GeoCode::from_parts(None, Some(64512));
        let a = aggregate(
            2,
            &[
                (0, fr, 10),
                (1, fr, 2),
                (0, fr2, 5),
                (0, de, 1),
                (0, unk, 4),
                (5, fr, 99),
            ],
        );
        assert_eq!(a.totals, vec![20, 2]);
        assert_eq!(a.unknown, vec![4, 0]);
        assert_eq!(a.countries[0].country.as_deref(), Some("FR"));
        assert_eq!(a.countries[0].counts, vec![15, 2]);
        assert_eq!(a.networks[0].asn, Some(3215));
        assert_eq!(a.networks[0].counts, vec![11, 2]);
        assert_eq!(a.networks[0].country.as_deref(), Some("FR"));
        assert!(
            a.networks
                .iter()
                .any(|n| n.asn == Some(64512) && n.country.is_none())
        );
    }

    #[test]
    fn ip_literal_relays_are_redacted() {
        assert_eq!(
            redact_ip_host("wss://203.0.113.5:7447/"),
            "wss://(IP address)"
        );
        assert_eq!(redact_ip_host("wss://[2001:db8::1]/"), "wss://(IP address)");
        assert_eq!(
            redact_ip_host("wss://relay.example.com/"),
            "wss://relay.example.com/"
        );
    }

    #[test]
    fn tally_upload_round_trip() {
        let m = CrawlMap::new(GeoMode::On, 16);
        m.set_resolver(Arc::new(geo::TableResolver {
            rows: vec![(
                "203.0.113.0".parse().unwrap(),
                24,
                GeoCode::from_parts(Some("NZ"), Some(64500)),
                "Example AS",
            )],
        }));
        let a = Some("203.0.113.9:6881".parse().unwrap());
        m.dht_node(a, 1000);
        m.dht_node(a, 1001);
        let codes = m.dht_hashes([a, None], false);
        assert_eq!(codes[0].unwrap().country(), Some("NZ"));
        assert_eq!(codes[1], Some(GeoCode::UNKNOWN));
        let (rows, names) = m.take_upload();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].n, 1);
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].org, "Example AS");
        let server = CrawlMap::new(GeoMode::On, 16);
        server.add_upload(&rows, &names);
        let t = server.tally.lock().unwrap();
        assert_eq!(t.counts.values().sum::<u64>(), 1);
        assert_eq!(t.names.get(&64500).map(String::as_str), Some("Example AS"));
    }

    /// D113: one triage request carries at most a slice of the pending node counts and AS
    /// names (the triage body limit is 1 MiB); the rest stays for the next request.
    #[test]
    fn worker_upload_is_sliced_per_triage() {
        let m = CrawlMap::new(GeoMode::On, 16);
        {
            let mut t = m.tally.lock().unwrap();
            for asn in 0..(UPLOAD_ROWS_PER_TRIAGE as u32 + 10) {
                t.add(
                    Layer::Dht,
                    Metric::Nodes,
                    GeoCode::from_parts(Some("FR"), Some(asn + 1)),
                    1,
                );
            }
            for asn in 0..(UPLOAD_NAMES_PER_TRIAGE as u32 + 7) {
                t.names.insert(asn + 1, "x".repeat(120));
            }
        }
        let (rows, names) = m.take_upload();
        assert_eq!(rows.len(), UPLOAD_ROWS_PER_TRIAGE);
        assert_eq!(names.len(), UPLOAD_NAMES_PER_TRIAGE);
        let items: Vec<crate::fleet::proto::TriageItem> = (0..crate::fleet::MAX_TRIAGE)
            .map(|_| crate::fleet::proto::TriageItem {
                h: "f".repeat(40),
                via: "get_peers".into(),
                cc: Some("FR".into()),
                asn: Some(4_200_000_000),
            })
            .collect();
        let body = serde_json::to_vec(&crate::fleet::proto::TriageRequest {
            retry: false,
            items,
            geo_nodes: rows,
            as_names: names,
        })
        .unwrap();
        assert!(
            body.len() < crate::fleet::TRIAGE_BODY_LIMIT,
            "{} bytes",
            body.len()
        );
        let (rows, names) = m.take_upload();
        assert_eq!((rows.len(), names.len()), (10, 7), "the rest comes next");
    }
}
