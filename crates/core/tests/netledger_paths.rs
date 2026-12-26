//! Every sender reports to the process's net ledger, and the source-node and connect counters
//! count what happened. A separate test binary, because the ledger is process-wide: here it
//! counts loopback destinations too. Loopback traffic only.
#![cfg(feature = "probe")]

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use magnetar_core::api::{ConnectStats, NetLedgerState, WorkerSourceState};
use magnetar_core::dht::krpc::{self, Body, Message, Query, Response};
use magnetar_core::dht::{Dht, EngineConfig, Mode, collect_peers};
use magnetar_core::linebudget::Unit;
use magnetar_core::liveness::{self, udp};
use magnetar_core::metainfo::{FetchConfig, Fetcher};
use magnetar_core::netaddr::AddrPolicy;
use magnetar_core::netledger;
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};

fn v4(a: SocketAddr) -> SocketAddrV4 {
    match a {
        SocketAddr::V4(a) => a,
        _ => unreachable!(),
    }
}

/// A DHT node that answers every query after `delay` with `values` (None = silent).
async fn node(ip: Ipv4Addr, delay: Duration, values: Option<Vec<SocketAddrV4>>) -> SocketAddrV4 {
    let sock = UdpSocket::bind((ip, 0)).await.unwrap();
    let addr = v4(sock.local_addr().unwrap());
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        while let Ok((n, from)) = sock.recv_from(&mut buf).await {
            let (Ok(m), Some(values)) = (krpc::decode(&buf[..n]), &values) else {
                continue;
            };
            tokio::time::sleep(delay).await;
            let r = Response {
                id: [9; 20],
                values: values.clone(),
                ..Default::default()
            };
            let wire = krpc::encode(&Message {
                tid: m.tid,
                body: Body::Response(r),
                ip: None,
                version: None,
            });
            let _ = sock.send_to(&wire, from).await;
        }
    });
    addr
}

async fn crawler(ip: Ipv4Addr, mode: Mode) -> Dht {
    let mut c = EngineConfig::new(mode);
    c.bind = ip;
    c.ports = vec![0];
    c.allow_loopback = true;
    c.sample = false;
    c.lookup_timeout = Duration::from_millis(100);
    c.query_timeout = Duration::from_millis(600);
    Dht::start(c).await.unwrap().0
}

/// A port whose SYNs go unanswered: a listener with its accept queue full.
async fn silent_port() -> (SocketAddrV4, TcpListener, Vec<TcpStream>) {
    let s = TcpSocket::new_v4().unwrap();
    s.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let l = s.listen(1).unwrap();
    let addr = l.local_addr().unwrap();
    let mut held = Vec::new();
    while let Ok(c) =
        tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(addr)).await
    {
        held.push(c.unwrap());
    }
    (v4(addr), l, held)
}

fn count(v: &[(String, u64)], class: &str) -> u64 {
    v.iter().find(|(c, _)| c == class).map_or(0, |(_, n)| *n)
}

fn state() -> NetLedgerState {
    netledger::global().state()
}

#[tokio::test]
async fn every_sender_reports_and_the_counters_add_up() {
    netledger::global().count_local(true);
    let budget = Duration::ZERO; // the source node only, no lookup
    let ask = async |d: &Dht, src, budget| {
        collect_peers(d, rand::random(), None, Some(src), budget, 8).await
    };

    // --- The nodes that named a hash (burst of 2 per IP, then 1 query/s).
    let d = crawler(Ipv4Addr::new(127, 0, 60, 1), Mode::Polite).await;
    let peer: SocketAddrV4 = "9.9.9.8:2".parse().unwrap();
    let now = Duration::ZERO;
    let good = node(Ipv4Addr::new(127, 0, 60, 10), now, Some(vec![peer])).await;
    let empty = node(Ipv4Addr::new(127, 0, 60, 11), now, Some(vec![])).await;
    for want in [1, 1, 0] {
        assert_eq!(ask(&d, good, budget).await.peers.len(), want);
    }
    ask(&d, empty, budget).await;
    let want = WorkerSourceState {
        sent: 3,
        limited: 1,
        answered: 3,
        with_peers: 2,
    };
    assert_eq!(d.stats().source, want);
    // An answer after the lookup timeout counts too, a silent node only as sent.
    let slow = Duration::from_millis(300);
    let late = node(Ipv4Addr::new(127, 0, 60, 12), slow, Some(vec![peer])).await;
    let silent = node(Ipv4Addr::new(127, 0, 60, 13), now, None).await;
    let long = Duration::from_secs(2);
    assert!(ask(&d, late, long).await.from_source);
    ask(&d, silent, long).await;
    let s = d.stats().source;
    assert_eq!((s.sent, s.limited, s.answered, s.with_peers), (5, 1, 4, 3));

    let l = state();
    assert_eq!(count(&l.sent, "dht"), d.stats().queries_sent);
    // One flow per node, however many queries (the lookups ask the known nodes again).
    assert_eq!(count(&l.flows, "dht"), 4);
    assert_eq!((l.dests_300s, l.udp + l.udp_reused), (4, 4));
    assert!(l.udp_reused >= 1, "two queries to `good`");

    // --- Our answers to other nodes.
    let ip = Ipv4Addr::new(127, 0, 60, 2);
    let open = crawler(ip, Mode::Aggressive).await; // a polite node answers nobody
    let to = SocketAddrV4::new(ip, open.local_ports()[0]);
    d.query(0, to, Query::Ping).await.unwrap();
    assert_eq!(count(&state().sent, "dht_reply"), 1);

    // --- A seed-check walk.
    let far = node(Ipv4Addr::new(127, 0, 60, 14), now, Some(vec![peer])).await;
    let policy = AddrPolicy::loopback_for_tests();
    liveness::dht::scrape_from(&[far.into()], &[7; 20], long, policy)
        .await
        .unwrap();
    assert_eq!(count(&state().flows, "walk"), 1);

    // --- Trackers, UDP (nobody answers: two tries, one flow) and HTTP.
    let quiet = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let url = format!("udp://{}/announce", quiet.local_addr().unwrap());
    let short = Duration::from_millis(50);
    assert!(udp::scrape(&url, &[[1; 20]], short, policy).await.is_err());
    let l = state();
    assert_eq!(count(&l.sent, "tracker"), 2);
    assert_eq!(count(&l.flows, "tracker"), 1);
    let client = liveness::http::TrackerClient::new(long, policy).unwrap();
    for host in ["127.0.0.1", "localhost"] {
        let url = format!("http://{host}:1/announce");
        let r = liveness::http::scrape_chunk(&client, &url, &[[1; 20]]).await;
        assert!(r.is_err());
    }
    assert_eq!(count(&state().flows, "tracker"), 3);

    // --- Relays and HTTP APIs.
    let http = magnetar_core::http::client(long).unwrap();
    assert!(http.get("http://localhost:1/").send().await.is_err());
    assert_eq!(count(&state().flows, "other"), 1);

    // --- Metadata and probe connections, by outcome.
    let f = Fetcher::new(FetchConfig {
        allow_loopback: true,
        connect_timeout: Duration::from_millis(400),
        handshake_timeout: Duration::from_millis(400),
        connects_per_sec: 1000,
        probe: true,
        // The same peers are dialled again below.
        dead_for: Duration::ZERO,
        ..FetchConfig::default()
    });
    let (dead, _l, _held) = silent_port().await;
    let closed: SocketAddrV4 = "127.0.0.1:1".parse().unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mute = v4(l.local_addr().unwrap());
    let before = state();
    let e = f.fetch([1; 20], &[closed, dead, mute]).await.unwrap_err();
    assert_eq!(e.peers_tried, 3);
    let cut = tokio::time::timeout(Duration::from_millis(100), f.fetch([2; 20], &[dead])).await;
    assert!(cut.is_err());
    for a in [closed, dead] {
        let e = f
            .connect_for_probe([1; 20], a, &Unit::free())
            .await
            .unwrap_err();
        assert_eq!(e.code(), "connect", "the code the server knows");
    }
    let s = f.stats();
    let want = ConnectStats {
        attempts: 4,
        connected: 1,
        timed_out: 1,
        refused: 1,
        failed: 0,
        cancelled: 1,
    };
    assert_eq!(s.connects, want);
    let want = ConnectStats {
        attempts: 2,
        timed_out: 1,
        refused: 1,
        ..Default::default()
    };
    assert_eq!(s.probe_connects, want);
    let l = state();
    assert_eq!(count(&l.flows, "metadata"), 4);
    assert_eq!(count(&l.flows, "probe"), 2);
    // A refused attempt leaves nothing behind; the silent ones and the cancelled one do.
    assert_eq!(l.tcp_unanswered - before.tcp_unanswered, 3);
    assert_eq!(l.tcp_closed - before.tcp_closed, 1);
    assert_eq!(l.tcp_open, 0);
}
