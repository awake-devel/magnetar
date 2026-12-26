//! What finding peers costs the router with each method (`MAGNETAR_DHT_COLLECT`), counted by the
//! process's net ledger: the same fake DHT crawled by a whole worker, once by lookup and once by
//! source. Its own test binary, because the ledger is process-wide and counts loopback here.
//! Loopback traffic only, no database.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::http::StatusCode;
use axum::routing::post;
use magnetar_core::api::WorkerCollectState;
use magnetar_core::dht::id::distance;
use magnetar_core::dht::krpc::{self, Body, CompactNode, Message, Query, Response};
use magnetar_core::netledger;
use magnetar_server::config::Cli;
use magnetar_server::dht::queue::Collect;
use magnetar_server::fleet::proto::*;
use magnetar_server::worker::crawl::CrawlReport;
use magnetar_server::worker::{self, WorkerOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

/// Nodes that name hashes, hashes per node, and nodes that name none.
const SOURCES: usize = 16;
const NAMED: usize = 12;
const OTHERS: usize = 300;

/// A fake DHT on 127.0.`net`.0/24 and the two after it. The bootstrap node names the sources to
/// `find_node`; the others are named in answers to `get_peers` only, so the sampler of a crawl
/// that looks nothing up never meets them. A source has a peer for each hash it names ([`peer`]); so
/// do the four others closest to a hash, which a lookup finds.
struct Net {
    sources: HashMap<SocketAddrV4, Vec<[u8; 20]>>,
    peers: HashMap<[u8; 20], SocketAddrV4>,
    source_nodes: Vec<CompactNode>,
    others: Vec<CompactNode>,
    boot: SocketAddrV4,
}

/// A peer whose metadata is too large: a final result, so the hash is done after one fetch.
async fn peer(ip: Ipv4Addr) -> SocketAddrV4 {
    let l = TcpListener::bind((ip, 0)).await.unwrap();
    let std::net::SocketAddr::V4(addr) = l.local_addr().unwrap() else {
        unreachable!()
    };
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut hello = [0u8; 68];
            if s.read_exact(&mut hello).await.is_err() {
                continue;
            }
            // The same back (extension bit and hash), from a peer id of its own.
            hello[48..].fill(b'p');
            let ext = b"d1:md11:ut_metadatai3ee13:metadata_sizei999999999ee";
            let mut wire = hello.to_vec();
            wire.extend((ext.len() as u32 + 2).to_be_bytes());
            wire.extend([20, 0]);
            wire.extend(ext);
            let _ = s.write_all(&wire).await;
            // Until the worker closes.
            let _ = s.read_to_end(&mut Vec::new()).await;
        }
    });
    addr
}

impl Net {
    fn answer(&self, me: CompactNode, q: Query) -> Response {
        let mut r = Response {
            id: me.id,
            ..Default::default()
        };
        let near = |h: &[u8; 20]| {
            let mut v = self.others.clone();
            v.sort_unstable_by_key(|n| distance(&n.id, h));
            v.truncate(8);
            v
        };
        let named = self.sources.get(&me.addr);
        match (q, named) {
            (Query::GetPeers { info_hash }, Some(named)) if named.contains(&info_hash) => {
                r.values = vec![self.peers[&info_hash]];
            }
            (Query::GetPeers { info_hash }, _) => {
                r.nodes = near(&info_hash);
                if r.nodes[..4].iter().any(|n| n.addr == me.addr) {
                    r.values = self.peers.get(&info_hash).copied().into_iter().collect();
                }
            }
            (Query::SampleInfohashes { .. }, _) => {
                r.samples = Some(named.cloned().unwrap_or_default());
                r.interval = Some(21_600);
            }
            (Query::FindNode { .. }, None) if me.addr == self.boot => {
                r.nodes = self.source_nodes.clone();
            }
            _ => {}
        }
        r
    }

    async fn start(net: u8) -> Arc<Self> {
        let at = |c: u8, d: usize| CompactNode {
            id: rand::random(),
            addr: SocketAddrV4::new(Ipv4Addr::new(127, 0, c, d as u8), 17_000),
        };
        let source_nodes: Vec<_> = (0..SOURCES).map(|i| at(net, 10 + i)).collect();
        let others = (0..OTHERS).map(|i| at(net + 1 + (i / 200) as u8, 1 + i % 200));
        let mut peers = HashMap::new();
        let mut sources = HashMap::new();
        for n in &source_nodes {
            let named: Vec<[u8; 20]> = (0..NAMED).map(|_| rand::random()).collect();
            for h in &named {
                peers.insert(*h, peer(Ipv4Addr::new(127, 0, net, 200)).await);
            }
            sources.insert(n.addr, named);
        }
        let boot = at(net, 2);
        let dht = Arc::new(Self {
            sources,
            peers,
            others: others.collect(),
            source_nodes,
            boot: boot.addr,
        });
        for me in dht.source_nodes.iter().chain(&dht.others).chain([&boot]) {
            let (me, dht) = (*me, dht.clone());
            let sock = Arc::new(UdpSocket::bind(me.addr).await.unwrap());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 2048];
                while let Ok((n, from)) = sock.recv_from(&mut buf).await {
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
                    let sock = sock.clone();
                    tokio::spawn(async move {
                        // The real median is 100 ms.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _ = sock.send_to(&wire, from).await;
                    });
                }
            });
        }
        dht
    }
}

/// A main server that hands out every hash; the hashes it got a result for.
async fn main_server() -> (String, Arc<Mutex<HashSet<String>>>) {
    let done = Arc::new(Mutex::new(HashSet::new()));
    let results = done.clone();
    let hello = HelloResponse {
        name: "w1".into(),
        server_version: "test".into(),
        worker_api: WORKER_API,
        lease_secs: 900,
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
                let hashes = r.items.into_iter().map(|i| i.sighted);
                results.lock().unwrap().extend(hashes);
                Json(DhtAck::default())
            }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, done)
}

/// Crawl a network of its own until every hash had its result. The report, and the
/// distinct destinations it took.
async fn crawl(collect: Collect, net: u8) -> (CrawlReport, u64) {
    let dht = Net::start(net).await;
    let (server, done) = main_server().await;
    let dir = std::env::temp_dir().join(format!("mg-cost-{:016x}", rand::random::<u64>()));
    let args = [
        "magnetar-server",
        "--line=direct",
        "--dht=aggressive",
        "--dht-port=17100",
        "--dht-qps=400",
        "--dht-peer-lookups=4",
        "--dht-tcp-rate=1000",
        "--dht-probe=off",
        "--dns-probe=off",
        "--worker-liveness=false",
        "--worker-min-free-mb=0",
        "--conntrack-ceiling=0",
        "--geoip=off",
        "--worker-token=w1-token-aaaaaaaaaaaaaaaaaaaaaaaa",
    ];
    let more = [
        format!("--worker-server={server}"),
        format!("--worker-state-dir={}", dir.display()),
        format!("--dht-collect={}", collect.as_str()),
        "worker".into(),
    ];
    let args = args.iter().map(|a| a.to_string()).chain(more);
    let cli: Cli = clap::Parser::parse_from(args);
    let opts = WorkerOptions::from_config(&cli.config).unwrap();
    let before = netledger::global().state().dests_300s;
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let boot = dht.boot;
    let run = tokio::spawn(worker::run(opts, stop, None, move |c| {
        c.bind = Ipv4Addr::new(127, 0, net, 1);
        c.bootstrap = vec![boot];
        c.allow_loopback = true;
        c.query_timeout = Duration::from_millis(500);
        // Quicker than the real 1/s, but still slower than a sample's hashes come.
        c.per_ip_qps = 2.0;
    }));
    let all = SOURCES * NAMED;
    let ended = tokio::time::timeout(Duration::from_secs(60), async {
        while done.lock().unwrap().len() < all {
            assert!(!run.is_finished());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    assert!(
        ended.await.is_ok(),
        "{collect:?}: {}",
        done.lock().unwrap().len()
    );
    let dests = netledger::global().state().dests_300s - before;
    stop_tx.send(true).unwrap();
    let r = run.await.unwrap().unwrap();
    let _ = std::fs::remove_dir_all(dir);
    assert!(r.error.is_none(), "{:?}", r.error);
    (r.dht.unwrap(), dests)
}

/// DHT-UDP-2: by source every hash gets its peers from the nodes that were sampled anyway; by
/// lookup most need other nodes, because our own limit refuses the question to the source.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn by_source_a_hash_costs_far_fewer_destinations() {
    netledger::global().count_local(true);
    let all = (SOURCES * NAMED) as u64;
    let (old, old_dests) = crawl(Collect::Lookup, 80).await;
    let (new, new_dests) = crawl(Collect::Source, 84).await;
    eprintln!("lookup: {old_dests} destinations, {:?}", old.collect);
    eprintln!("source: {new_dests} destinations, {:?}", new.collect);
    assert_eq!(old.collect.method, "lookup");
    assert!(old.collect.with_peers * 10 >= all * 9, "a fair comparison");
    assert_eq!(
        (new.collect.method.as_str(), new.collect.with_peers),
        ("source", all)
    );
    assert_eq!((new.collect.from_source, new.collect.looked_up), (all, 0));
    assert_eq!(new.collect.source_failed, 0);
    assert!(old.engine.source.limited > 0 && old.collect.looked_up > 0);
    assert_eq!(new.engine.source.limited, 0);
    assert_eq!(new.engine.source.sent, all);
    // The sources, the bootstrap node, the peers' address and the server.
    assert!(new_dests <= SOURCES as u64 + 4, "{new_dests}");
    let per_hash = |dests: u64, c: &WorkerCollectState| dests as f64 / c.with_peers as f64;
    let (old, new) = (
        per_hash(old_dests, &old.collect),
        per_hash(new_dests, &new.collect),
    );
    assert!(
        old >= 5.0 * new,
        "{old} against {new} destinations per hash"
    );
}
