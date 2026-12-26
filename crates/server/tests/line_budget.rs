//! A whole worker under a small line budget (`MAGNETAR_LINE_DESTS`): it never contacts more
//! addresses than that in a window, still brings every torrent in as the window moves, and no hash
//! loses a try for want of room. Its own test binary, because the ledger is process-wide and
//! counts loopback here. Loopback traffic only, no database.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::http::StatusCode;
use axum::routing::post;
use magnetar_core::dht::id::distance;
use magnetar_core::dht::krpc::{self, Body, CompactNode, Message, Query, Response};
use magnetar_core::liveness::bencode::{self, Value};
use magnetar_core::metainfo::wire;
use magnetar_core::netledger::{self, Class};
use magnetar_server::config::Cli;
use magnetar_server::fleet::proto::*;
use magnetar_server::worker::{self, WorkerOptions, WorkerReport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;

/// One test at a time: the limits are the process's.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Addresses in any window, the bootstrap node and the main server included.
const DESTS: usize = 80;
/// Nodes that name hashes, hashes per node, and nodes that name none.
const SOURCES: usize = 8;
const NAMED: usize = 7;
const OTHERS: usize = 200;
/// Sources whose last hash has its peers behind more nodes than one lookup may ask under
/// [`DESTS`], each known only to the one before.
const FAR: usize = 3;
const FAR_NODES: usize = 14;
const PORT: u16 = 17_300;

type Hash = [u8; 20];

/// Who got a packet or a connection from the worker, noted by the fakes themselves.
#[derive(Clone, Default)]
struct Contacted(Arc<Mutex<HashSet<Ipv4Addr>>>);

impl Contacted {
    fn note(&self, ip: Ipv4Addr) {
        self.0.lock().unwrap().insert(ip);
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

/// Each source has the peers of all it names but the last, which only a lookup finds.
struct Net {
    sources: HashMap<SocketAddrV4, Vec<Hash>>,
    peers: HashMap<Hash, Vec<SocketAddrV4>>,
    source_nodes: Vec<CompactNode>,
    others: Vec<CompactNode>,
    boot: SocketAddrV4,
    /// Hash → the nodes on the way to its peers.
    far: HashMap<Hash, Vec<CompactNode>>,
    contacted: Contacted,
}

fn info(name: &str) -> Vec<u8> {
    let b = |s: &str| Value::Bytes(s.as_bytes().to_vec());
    bencode::encode(&Value::Dict(vec![
        (b"length".to_vec(), Value::Int(1_500_000_000)),
        (b"name".to_vec(), b(name)),
        (b"piece length".to_vec(), Value::Int(1 << 30)),
        (b"pieces".to_vec(), Value::Bytes(vec![7; 40])),
    ]))
}

/// One piece of metadata on request, over BEP 9.
async fn seed(mut s: TcpStream, hash: Hash, raw: Arc<Vec<u8>>) -> std::io::Result<()> {
    let mut hello = [0u8; 68];
    s.read_exact(&mut hello).await?;
    s.write_all(&wire::handshake(&hash, &[9; 20])).await?;
    let ext = format!("d1:md11:ut_metadatai2ee13:metadata_sizei{}ee", raw.len());
    s.write_all(&wire::extended(0, ext.as_bytes())).await?;
    loop {
        let len = s.read_u32().await? as usize;
        let mut m = vec![0u8; len];
        s.read_exact(&mut m).await?;
        if m.first() == Some(&20) && m.get(1) == Some(&2) {
            let head = format!("d8:msg_typei1e5:piecei0e10:total_sizei{}ee", raw.len());
            let mut out = head.into_bytes();
            out.extend_from_slice(&raw);
            s.write_all(&wire::extended(1, &out)).await?;
        }
    }
}

async fn listen(
    ip: Ipv4Addr,
    seeds: Option<(Hash, Arc<Vec<u8>>)>,
    seen: Contacted,
) -> SocketAddrV4 {
    let l = TcpListener::bind((ip, PORT)).await.unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            seen.note(ip);
            if let Some((hash, raw)) = seeds.clone() {
                tokio::spawn(seed(s, hash, raw));
            }
        }
    });
    SocketAddrV4::new(ip, PORT)
}

impl Net {
    fn answer(&self, me: CompactNode, q: Query) -> Response {
        let mut r = Response {
            id: me.id,
            ..Default::default()
        };
        let named = self.sources.get(&me.addr);
        match (q, named) {
            (Query::GetPeers { info_hash }, Some(named))
                if named[..NAMED - 1].contains(&info_hash) =>
            {
                r.values = self.peers[&info_hash].clone();
            }
            (Query::GetPeers { info_hash }, _) if self.far.contains_key(&info_hash) => {
                let way = &self.far[&info_hash];
                let next = way
                    .iter()
                    .position(|n| n.addr == me.addr)
                    .map_or(0, |i| i + 1);
                match way.get(next) {
                    Some(n) => r.nodes = vec![*n],
                    None => r.values = self.peers[&info_hash].clone(),
                }
            }
            (Query::GetPeers { info_hash }, _) => {
                let mut near = self.others.clone();
                near.sort_unstable_by_key(|n| distance(&n.id, &info_hash));
                near.truncate(8);
                if near[..4].iter().any(|n| n.addr == me.addr) {
                    r.values = self.peers.get(&info_hash).cloned().unwrap_or_default();
                }
                r.nodes = near;
            }
            (Query::SampleInfohashes { .. }, _) => {
                r.samples = Some(named.cloned().unwrap_or_default());
                r.interval = Some(21_600);
            }
            (Query::FindNode { .. }, _) => {
                r.nodes = self.source_nodes.clone();
                r.nodes.extend(self.others.iter().take(40));
            }
            _ => {}
        }
        r
    }

    /// On 127.0.`net`.0/24 and the five after it.
    async fn start(net: u8) -> Arc<Self> {
        let contacted = Contacted::default();
        let at = |c: u8, d: usize| CompactNode {
            id: rand::random(),
            addr: SocketAddrV4::new(Ipv4Addr::new(127, 0, c, d as u8), PORT),
        };
        let source_nodes: Vec<_> = (0..SOURCES).map(|i| at(net, 10 + i)).collect();
        let others: Vec<_> = (0..OTHERS).map(|i| at(net + 1, 1 + i)).collect();
        let mut peers = HashMap::new();
        let mut sources = HashMap::new();
        let mut far = HashMap::new();
        for (i, n) in source_nodes.iter().enumerate() {
            let mut named = Vec::new();
            for k in 0..NAMED {
                let raw = info(&format!("Line.Budget.{i}.{k}.2025.720p"));
                let hash = sha1_smol::Sha1::from(&raw).digest().bytes();
                // Two that hang up, and the seeder last.
                let ip =
                    |j: usize| Ipv4Addr::new(127, 0, net + 2 + j as u8, (1 + i * NAMED + k) as u8);
                let mut list = Vec::new();
                for j in 0..2 {
                    list.push(listen(ip(j), None, contacted.clone()).await);
                }
                let seeds = Some((hash, Arc::new(raw)));
                list.push(listen(ip(2), seeds, contacted.clone()).await);
                peers.insert(hash, list);
                if k == NAMED - 1 && i < FAR {
                    // Each nearer than the one before, and all nearer than the others.
                    let way = (0..FAR_NODES).map(|j| {
                        let mut n = at(net + 5, 1 + i * FAR_NODES + j);
                        n.id = hash;
                        let bit = 20 + j;
                        n.id[bit / 8] ^= 0x80 >> (bit % 8);
                        n
                    });
                    far.insert(hash, way.collect::<Vec<_>>());
                }
                named.push(hash);
            }
            sources.insert(n.addr, named);
        }
        let boot = at(net, 2);
        let dht = Arc::new(Self {
            sources,
            peers,
            others,
            source_nodes,
            boot: boot.addr,
            far,
            contacted,
        });
        let nodes = dht.source_nodes.iter().chain(&dht.others).chain([&boot]);
        for me in nodes.chain(dht.far.values().flatten()) {
            let (me, dht) = (*me, dht.clone());
            let sock = UdpSocket::bind(me.addr).await.unwrap();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 2048];
                while let Ok((n, from)) = sock.recv_from(&mut buf).await {
                    dht.contacted.note(*me.addr.ip());
                    let Ok(m) = krpc::decode(&buf[..n]) else {
                        continue;
                    };
                    let Body::Query { query, .. } = m.body else {
                        continue;
                    };
                    let wire = krpc::encode(&Message {
                        tid: m.tid,
                        body: Body::Response(dht.answer(me, query)),
                        ip: None,
                        version: None,
                    });
                    let _ = sock.send_to(&wire, from).await;
                }
            });
        }
        dht
    }
}

#[derive(Default)]
struct Seen {
    /// What each hash came back with, in order.
    outcomes: HashMap<String, Vec<String>>,
    /// Seed-check results, and hashes given back.
    checked: Vec<String>,
    released: usize,
}

/// A main server that hands out every hash it is told of, and what `leases` gives for the number of
/// seed checks asked for.
async fn main_server(
    leases: impl Fn(u32) -> Vec<LeaseItem> + Clone + Send + Sync + 'static,
) -> (String, Arc<Mutex<Seen>>) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let (dht, live, back) = (seen.clone(), seen.clone(), seen.clone());
    let hello = HelloResponse {
        name: "w1".into(),
        server_version: "test".into(),
        worker_api: WORKER_API,
        // A batch waits half of it for room.
        lease_secs: 2,
        max_lease: 10,
        max_triage: 1000,
        max_results: 100,
        max_body: 1 << 20,
        metadata_max: 1 << 20,
    };
    let app = axum::Router::new()
        .route(HELLO, post(async move || Json(hello)))
        .route(HEARTBEAT, post(async || StatusCode::NO_CONTENT))
        .route(
            LEASE,
            post(async move |Json(r): Json<LeaseRequest>| {
                Json(Lease {
                    items: leases(r.max),
                    ..Default::default()
                })
            }),
        )
        .route(
            RELEASE,
            post(async move |Json(r): Json<Release>| {
                back.lock().unwrap().released += r.infohashes.len();
                Json(Ack::default())
            }),
        )
        .route(
            LIVENESS_RESULTS,
            post(async move |Json(r): Json<LivenessResults>| {
                let hashes = r.results.into_iter().map(|l| l.infohash);
                live.lock().unwrap().checked.extend(hashes);
                Json(Ack::default())
            }),
        )
        .route(
            TRIAGE,
            post(async |Json(r): Json<TriageRequest>| {
                Json(TriageResponse {
                    fetch: r.items.into_iter().map(|i| i.h).collect(),
                    ..Default::default()
                })
            }),
        )
        .route(
            DHT_RESULTS,
            post(async move |Json(r): Json<DhtResults>| {
                let mut seen = dht.lock().unwrap();
                for i in r.items {
                    let what = match i.outcome {
                        DhtOutcome::Metadata { .. } => "stored".to_string(),
                        DhtOutcome::Failed { code } => code,
                        o => format!("{o:?}"),
                    };
                    seen.outcomes.entry(i.sighted).or_default().push(what);
                }
                Json(DhtAck::default())
            }),
        );
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, seen)
}

fn options(server: &str, args: &[&str]) -> WorkerOptions {
    let dir = std::env::temp_dir().join(format!("mg-line-{:016x}", rand::random::<u64>()));
    let common = [
        "--dht-probe=off",
        "--dns-probe=off",
        "--worker-min-free-mb=0",
        "--conntrack-ceiling=0",
        "--geoip=off",
        "--worker-token=w1-token-aaaaaaaaaaaaaaaaaaaaaaaa",
    ];
    let own = [
        format!("--worker-server={server}"),
        format!("--worker-state-dir={}", dir.display()),
    ];
    let args = ["magnetar-server"].iter().chain(args).chain(&common);
    let args = args
        .map(|a| a.to_string())
        .chain(own)
        .chain(["worker".into()]);
    let cli: Cli = clap::Parser::parse_from(args);
    magnetar_server::dht::screen::install_from_config(&cli.config).unwrap();
    WorkerOptions::from_config(&cli.config).unwrap()
}

type Running = tokio::task::JoinHandle<anyhow::Result<WorkerReport>>;

/// A crawl of the fake DHT on 127.0.`net`.0/24.
fn crawl(net: u8, boot: SocketAddrV4, opts: WorkerOptions, stop: watch::Receiver<bool>) -> Running {
    tokio::spawn(worker::run(opts, stop, None, move |c| {
        c.bind = Ipv4Addr::new(127, 0, net, 1);
        c.bootstrap = vec![boot];
        c.allow_loopback = true;
        c.query_timeout = Duration::from_millis(500);
        c.per_ip_qps = 10.0;
    }))
}

/// The control: without a limit the same crawl contacts several times [`DESTS`] in one window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_limit_the_same_crawl_costs_far_more() {
    let _one = ONE.lock().await;
    // (A test that failed leaves its own.)
    netledger::global().set_limits(None);
    let dht = Net::start(100).await;
    let (server, seen) = main_server(|_| Vec::new()).await;
    let opts = options(
        &server,
        &[
            "--line=direct",
            "--dht=polite",
            "--dht-qps=400",
            "--dht-tcp-rate=1000",
            "--worker-liveness=false",
        ],
    );
    let dir = opts.state_dir.clone();
    let (stop_tx, stop) = watch::channel(false);
    let run = crawl(100, dht.boot, opts, stop);
    let ended = tokio::time::timeout(Duration::from_secs(60), async {
        while seen.lock().unwrap().outcomes.len() < SOURCES * NAMED {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    assert!(ended.await.is_ok());
    stop_tx.send(true).unwrap();
    let r = run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(dir);
    assert!(r.net.unwrap().line.is_none());
    let n = dht.contacted.len();
    eprintln!("{n} addresses without a limit");
    assert!(n > 2 * DESTS, "{n}");
    let outcomes = &seen.lock().unwrap().outcomes;
    assert!(
        outcomes.values().all(|o| *o == ["stored"]),
        "every hash has peers to be found: {outcomes:?}"
    );
}

/// The window moves on when nothing more can start; only the worker API is a server call here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crawl_keeps_to_its_budget_and_no_hash_loses_a_try() {
    let _one = ONE.lock().await;
    let ledger = netledger::global();
    ledger.count_local(true);
    ledger.advance(Duration::from_secs(400));
    let dht = Net::start(90).await;
    let (server, seen) = main_server(|_| Vec::new()).await;
    let opts = options(
        &server,
        &[
            "--line=home",
            &format!("--line-dests={DESTS}"),
            "--net-dests=4",
            "--dht=polite",
            "--dht-qps=400",
            "--dht-tcp-rate=1000",
            "--worker-liveness=false",
        ],
    );
    let dir = opts.state_dir.clone();
    let (stop_tx, stop) = watch::channel(false);
    let run = crawl(90, dht.boot, opts, stop);

    let all = SOURCES * NAMED;
    let done = || seen.lock().unwrap().outcomes.len();
    let mut windows = Vec::new();
    while done() < all {
        assert!(windows.len() < 40, "{}/{all} after {windows:?}", done());
        // Until nothing new is contacted: the window is full, or there is nothing left to do.
        let mut last = (0, 0);
        loop {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            assert!(!run.is_finished());
            let now = (dht.contacted.len(), done());
            assert!(now.0 < DESTS, "{} addresses in one window", now.0);
            let dests = ledger.line_state().unwrap().dests;
            assert!(dests <= DESTS as u64, "{dests}");
            if now == last {
                break;
            }
            last = now;
        }
        windows.push(last.0);
        dht.contacted.0.lock().unwrap().clear();
        ledger.advance(Duration::from_secs(301));
    }
    stop_tx.send(true).unwrap();
    let r: WorkerReport = run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(dir);
    let line = r.net.unwrap().line.unwrap();
    eprintln!("addresses by window: {windows:?}; {line:?}");
    assert!(windows.len() >= 3, "the budget never held it: {windows:?}");
    assert_eq!(line.unpaid, 0);

    let outcomes = &seen.lock().unwrap().outcomes;
    let count = |code: &str| outcomes.values().filter(|o| **o == [code]).count();
    let (stored, not_tried) = (count("stored"), count("not_tried"));
    assert_eq!(stored + not_tried, all, "{outcomes:?}");
    // A lookup cut short for want of room found no peers for these, which is not `no_peers`.
    for hash in dht.far.keys() {
        assert_eq!(outcomes[&hex::encode(hash)], ["not_tried"]);
    }
    // Those with peers at their source, all of them.
    assert!(stored >= SOURCES * (NAMED - 1), "{stored} of {all}");
    ledger.set_limits(None);
}

/// A seed check whose walk the line has no room for is no check: no result is posted (it would
/// count as unanswered and put the next check off), and the hash goes back at once. The server
/// always has more here: a worker without room must not take them, or nobody else can check them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_without_room_leaves_the_seed_checks_to_others() {
    let _one = ONE.lock().await;
    let ledger = netledger::global();
    ledger.count_local(true);
    ledger.advance(Duration::from_secs(400));
    // Something else takes all the room while the lease is on its way, so that no walk starts
    // (none could: there is no DHT here).
    let fill = || {
        for i in 1..=12 {
            let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 110, i));
            ledger.udp(Class::Dht, 1, std::net::SocketAddr::new(ip, 1));
        }
    };
    let asked = Arc::new(Mutex::new(Vec::new()));
    let sizes = asked.clone();
    let (server, seen) = main_server(move |max| {
        fill();
        let mut sizes = sizes.lock().unwrap();
        sizes.push(max);
        let item = |infohash: String| LeaseItem {
            infohash,
            trackers: Vec::new(),
        };
        let n = sizes.len();
        let mut items: Vec<_> = (0..3).map(|i| item(format!("{n:020x}{i:020x}"))).collect();
        // Nothing to ask for this one: a result without a walk.
        items.push(item(format!("no-hash-{n}")));
        items
    })
    .await;
    let opts = options(
        &server,
        &[
            "--line=home",
            "--line-dests=20",
            "--net-dests=1",
            "--liveness-fallback-trackers=false",
        ],
    );
    assert!(opts.dht.is_none() && opts.liveness.as_ref().unwrap().use_dht);
    let dir = opts.state_dir.clone();
    let (stop_tx, stop) = watch::channel(false);
    let run = tokio::spawn(worker::run(opts, stop, None, |_| {}));
    for round in 1..=2 {
        let back = tokio::time::timeout(Duration::from_secs(20), async {
            while seen.lock().unwrap().released < 3 * round {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        assert!(back.await.is_ok(), "round {round}");
        // Full: nothing more is taken, however long it stays so.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(asked.lock().unwrap().len(), round);
        if round == 1 {
            // The window moves on, and so do the checks.
            ledger.advance(Duration::from_secs(301));
        }
    }
    stop_tx.send(true).unwrap();
    let r = run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(dir);
    ledger.set_limits(None);
    let l = r.liveness.unwrap();
    assert_eq!((l.leased, l.no_room, l.released), (8, 6, 6));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.checked, ["no-hash-1", "no-hash-2"]);
    // Room for one walk: a batch of one.
    assert_eq!(*asked.lock().unwrap(), [1, 1]);
}

/// A restart does not empty the router's tables: with the DNS probe off too, a worker that was
/// killed contacts nobody and leases nothing until the window of its last run has passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_worker_waits_out_the_window() {
    let _one = ONE.lock().await;
    let ledger = netledger::global();
    ledger.count_local(true);
    ledger.advance(Duration::from_secs(400));
    let dht = Net::start(70).await;
    let leases = Arc::new(AtomicUsize::new(0));
    let n = leases.clone();
    let (server, _) = main_server(move |_| {
        n.fetch_add(1, Relaxed);
        Vec::new()
    })
    .await;
    let opts = options(
        &server,
        &[
            "--line=home",
            &format!("--line-dests={DESTS}"),
            "--net-dests=4",
            "--dht=polite",
            "--dht-qps=400",
            "--liveness-fallback-trackers=false",
        ],
    );
    let dir = opts.state_dir.clone();
    let works = async |secs| {
        let both = async {
            while dht.contacted.len() < 10 || leases.load(Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(secs), both)
            .await
            .is_ok()
    };

    let (stop_tx, stop) = watch::channel(false);
    let run = crawl(70, dht.boot, opts.clone(), stop);
    assert!(works(30).await);
    tokio::time::sleep(Duration::from_secs(2)).await;
    // What a kill at this moment would leave.
    let file = dir.join("line.json");
    let left = std::fs::read(&file);
    stop_tx.send(true).unwrap();
    run.await.unwrap().unwrap();
    if let Ok(left) = left {
        std::fs::write(&file, left).unwrap();
    }

    dht.contacted.0.lock().unwrap().clear();
    leases.store(0, Relaxed);
    let (stop_tx, stop) = watch::channel(false);
    let run = crawl(70, dht.boot, opts, stop);
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(!run.is_finished());
    let early = (dht.contacted.len(), leases.load(Relaxed));
    assert_eq!(early, (0, 0), "contacted and leased inside the window");
    ledger.advance(Duration::from_secs(301));
    assert!(works(90).await, "it goes on once the window has passed");
    stop_tx.send(true).unwrap();
    let r = run.await.unwrap().unwrap();
    assert_eq!(r.net.unwrap().pauses, 0, "not counted as a pause");
    let _ = std::fs::remove_dir_all(dir);
    ledger.set_limits(None);
}

/// No bootstrap name resolves and no contact is saved: no crawl, but the worker stays and checks
/// seeds. (It ended, and its supervisor started it again and again.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_without_a_way_into_the_dht_checks_seeds() {
    let _one = ONE.lock().await;
    let ledger = netledger::global();
    let (server, seen) = main_server(|_| {
        vec![LeaseItem {
            infohash: "no-hash".into(),
            trackers: Vec::new(),
        }]
    })
    .await;
    let opts = options(
        &server,
        &[
            "--line=home",
            "--dht=polite",
            "--liveness-fallback-trackers=false",
        ],
    );
    let dir = opts.state_dir.clone();
    let (stop_tx, stop) = watch::channel(false);
    // With `allow_loopback` no name is looked up: as if none resolved.
    let run = tokio::spawn(worker::run(opts, stop, None, |c| c.allow_loopback = true));
    let checks = async |more| {
        let from = seen.lock().unwrap().checked.len();
        while seen.lock().unwrap().checked.len() < from + more && !run.is_finished() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    let checked = tokio::time::timeout(Duration::from_secs(20), checks(2)).await;
    assert!(checked.is_ok());
    assert!(!run.is_finished(), "the whole worker ended");
    stop_tx.send(true).unwrap();
    let r = run.await.unwrap().unwrap();
    assert!(r.dht.is_none() && r.error.is_none());
    let _ = std::fs::remove_dir_all(dir);
    ledger.set_limits(None);
}

/// The worker as it is started: blank settings (`NAME=` in an env file) are unset, and the former
/// defaults written out do not hide why no crawl starts.
#[test]
fn an_old_env_file_still_starts() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_magnetar-server"))
        .arg("worker")
        .env_clear()
        .env("MAGNETAR_WORKER_SERVER", "http://127.0.0.1:1")
        .env("MAGNETAR_WORKER_TOKEN", "w1-token-aaaaaaaaaaaaaaaaaaaaaaaa")
        // So that it ends there, before any connection.
        .env("MAGNETAR_WORKER_LIVENESS", "false")
        .env("MAGNETAR_DHT", "polite")
        .env("MAGNETAR_LINE", "")
        .env("MAGNETAR_DHT_QPS", "")
        .env("MAGNETAR_DHT_TCP_RATE", " ")
        .env("MAGNETAR_CONNTRACK_CEILING", "")
        .env("MAGNETAR_NET_DESTS", "1024")
        .env("MAGNETAR_NET_FLOWS", "20")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(worker::FATAL_EXIT), "{err}");
    assert!(err.contains("MAGNETAR_LINE is not set"), "{err}");
    assert!(err.contains("nothing to do"), "{err}");
}
