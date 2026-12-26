//! Asking the node that named hashes for their peers ([`SourceNode`]), against scripted UDP nodes on
//! loopback: our own per-IP limit is waited for, a lost answer is asked for again, a silent or
//! slow node is given up, and sampling and asking share one flow.
#![cfg(feature = "dht-crawl")]

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use magnetar_core::dht::krpc::{self, Body, Message, Query, Response};
use magnetar_core::dht::source::SOURCE_TIME;
use magnetar_core::dht::{Asked, Dht, EngineConfig, Mode, SourceNode};
use tokio::net::UdpSocket;
use tokio::time::Instant;

/// (asking port, `get_peers`?) of each query.
type Asks = Arc<Mutex<Vec<(u16, bool)>>>;

const PEER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(9, 9, 9, 9), 6881);

/// A node that names 20 hashes and has [`PEER`] for each. Its answer to query `i` comes after
/// `delay(i)` (None: never).
async fn node(ip: Ipv4Addr, delay: fn(usize) -> Option<Duration>) -> (SocketAddrV4, Asks) {
    let sock = UdpSocket::bind((ip, 0)).await.unwrap();
    let SocketAddr::V4(addr) = sock.local_addr().unwrap() else {
        unreachable!()
    };
    let asks = Asks::default();
    let seen = asks.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        while let Ok((n, from)) = sock.recv_from(&mut buf).await {
            let m = krpc::decode(&buf[..n]).unwrap();
            let Body::Query { query, .. } = m.body else {
                continue;
            };
            let get_peers = matches!(query, Query::GetPeers { .. });
            let sample = matches!(query, Query::SampleInfohashes { .. });
            let i = {
                let mut s = seen.lock().unwrap();
                s.push((from.port(), get_peers));
                s.len() - 1
            };
            let Some(d) = delay(i) else { continue };
            tokio::time::sleep(d).await;
            let r = Response {
                id: [9; 20],
                values: if get_peers { vec![PEER] } else { vec![] },
                samples: sample.then(|| (0..20).map(|_| rand::random()).collect()),
                interval: sample.then_some(21_600),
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
    (addr, asks)
}

fn cfg(ip: Ipv4Addr) -> EngineConfig {
    let mut c = EngineConfig::new(Mode::Polite);
    c.bind = ip;
    c.ports = vec![0; 8];
    c.qps = 1000;
    c.allow_loopback = true;
    c.sample = false;
    c.query_timeout = Duration::from_millis(400);
    c.lookup_timeout = Duration::from_millis(400);
    c
}

async fn crawler(ip: Ipv4Addr) -> Dht {
    Dht::start(cfg(ip)).await.unwrap().0
}

#[tokio::test]
async fn our_own_limit_is_waited_for() {
    let now = |_| Some(Duration::ZERO);
    let (a, asks) = node(Ipv4Addr::new(127, 0, 70, 10), now).await;
    let d = crawler(Ipv4Addr::new(127, 0, 70, 1)).await;
    let mut n = SourceNode::new(&d, a, SOURCE_TIME);
    let t0 = Instant::now();
    for _ in 0..4 {
        assert_eq!(n.ask(rand::random()).await, Asked::Peers(vec![PEER]));
    }
    // Two at once, then one per second.
    assert!(t0.elapsed() >= Duration::from_millis(1950));
    let s = d.stats();
    assert_eq!((s.rate_limited, s.source.limited, s.source.sent), (0, 0, 4));
    let ports: HashSet<u16> = asks.lock().unwrap().iter().map(|a| a.0).collect();
    assert_eq!(ports.len(), 1);
    d.shutdown().await;
}

#[tokio::test]
async fn a_lost_answer_is_asked_for_again_and_silence_ends_it() {
    // Every other query is lost.
    let lossy = |i: usize| (i % 2 == 1).then_some(Duration::ZERO);
    let (a, asks) = node(Ipv4Addr::new(127, 0, 71, 10), lossy).await;
    let (dead, dead_asks) = node(Ipv4Addr::new(127, 0, 71, 11), |_| None).await;
    let mut c = cfg(Ipv4Addr::new(127, 0, 71, 1));
    c.per_ip_qps = 100.0;
    let d = Dht::start(c).await.unwrap().0;
    let mut n = SourceNode::new(&d, a, SOURCE_TIME);
    for _ in 0..3 {
        assert_eq!(n.ask(rand::random()).await, Asked::Peers(vec![PEER]));
    }
    assert_eq!(asks.lock().unwrap().len(), 6);
    let mut n = SourceNode::new(&d, dead, SOURCE_TIME);
    for _ in 0..3 {
        assert_eq!(n.ask(rand::random()).await, Asked::GaveUp);
    }
    assert_eq!(dead_asks.lock().unwrap().len(), 2, "and never asked again");
    d.shutdown().await;
}

#[tokio::test]
async fn a_slow_node_gets_its_time_and_no_more() {
    let slow = |_| Some(Duration::from_millis(200));
    let (a, asks) = node(Ipv4Addr::new(127, 0, 72, 10), slow).await;
    let mut c = cfg(Ipv4Addr::new(127, 0, 72, 1));
    c.per_ip_qps = 100.0;
    let d = Dht::start(c).await.unwrap().0;
    let mut n = SourceNode::new(&d, a, Duration::from_millis(500));
    let mut got = 0;
    while n.ask(rand::random()).await != Asked::GaveUp {
        got += 1;
        // Time the caller takes (every fetch busy) is not the node's.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!((got, asks.lock().unwrap().len()), (3, 3));
    d.shutdown().await;
}

/// The sample and the questions about it are one flow for the router, however many virtual nodes
/// there are.
#[tokio::test]
async fn sampling_and_asking_share_a_socket() {
    let now = |_| Some(Duration::ZERO);
    for i in 0..4 {
        let (a, asks) = node(Ipv4Addr::new(127, 0, 73, 10 + i), now).await;
        let mut c = cfg(Ipv4Addr::new(127, 0, 73, 1));
        c.sample = true;
        c.per_ip_qps = 10.0;
        let (d, mut rx) = Dht::start(c).await.unwrap();
        d.learn_nodes(
            &[krpc::CompactNode {
                id: [9; 20],
                addr: a,
            }],
            &[1; 20],
        );
        let s = tokio::time::timeout(Duration::from_secs(5), rx.recv());
        let s = s.await.expect("sampled").unwrap();
        assert_eq!(s.source, Some(a));
        let mut n = SourceNode::new(&d, a, SOURCE_TIME);
        assert_eq!(n.ask(s.info_hash).await, Asked::Peers(vec![PEER]));
        d.shutdown().await;
        let asks = asks.lock().unwrap();
        assert!(asks.iter().any(|a| a.1) && asks.iter().any(|a| !a.1));
        let ports: HashSet<u16> = asks.iter().map(|a| a.0).collect();
        assert_eq!(ports.len(), 1, "{asks:?}");
    }
}
