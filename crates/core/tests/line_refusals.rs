//! What a metadata fetch, a header probe, a seed check and a DHT answer do when the line has no room. Its own
//! test binary, and one test, because the limits are the process's. Loopback only.
#![cfg(all(feature = "dht-crawl", feature = "probe"))]

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use magnetar_core::dht::krpc::Query;
use magnetar_core::dht::{Dht, EngineConfig, Mode};
use magnetar_core::linebudget::{Kind, Limits};
use magnetar_core::liveness::dht::NodeCache;
use magnetar_core::liveness::{LivenessConfig, Scraper};
use magnetar_core::metainfo::{FetchConfig, Fetcher};
use magnetar_core::netaddr::AddrPolicy;
use magnetar_core::netledger::{self, Class};
use magnetar_core::probe::{ProbeConfig, Prober};
use tokio::net::TcpListener;

async fn node(d: u8, mode: Mode) -> Dht {
    let mut c = EngineConfig::new(mode);
    c.bind = Ipv4Addr::new(127, 0, 57, d);
    c.ports = vec![0];
    c.bootstrap = Vec::new();
    c.sample = false;
    c.allow_loopback = true;
    c.query_timeout = Duration::from_millis(300);
    c.per_ip_qps = 100.0;
    Dht::start(c).await.unwrap().0
}

#[tokio::test]
async fn without_room_nothing_leaves_and_nothing_is_tried() {
    let ledger = netledger::global();
    ledger.count_local(true);
    let l = TcpListener::bind("127.0.58.1:0").await.unwrap();
    let SocketAddr::V4(peer) = l.local_addr().unwrap() else {
        unreachable!()
    };
    let (asker, answerer) = (node(1, Mode::Polite).await, node(2, Mode::Aggressive).await);
    let at = SocketAddrV4::new(Ipv4Addr::new(127, 0, 57, 2), answerer.local_ports()[0]);
    let ping = async || asker.query(0, at, Query::Ping).await.is_ok();
    let fetcher = Fetcher::new(FetchConfig {
        allow_loopback: true,
        probe: true,
        first_turn_wait: Duration::from_millis(700),
        ..FetchConfig::default()
    });
    let prober = Prober::new(ProbeConfig::default(), fetcher.clone());
    assert!(ping().await && prober.try_slot().is_some());

    ledger.set_limits(Some(Limits {
        dests: Some(10),
        ..Limits::default()
    }));
    for i in 1..=10 {
        ledger.udp(Class::Other, 1, (Ipv4Addr::new(127, 0, 59, i), 1).into());
    }
    let e = fetcher.fetch([1; 20], &[peer]).await.unwrap_err();
    assert!(e.not_tried(), "{e:?}");
    assert_eq!((e.peers_tried, fetcher.stats().connects.attempts), (0, 0));
    assert!(prober.try_slot().is_none());
    let skipped = prober.stats().skipped;
    assert!(skipped.contains(&("line".to_string(), 1)), "{skipped:?}");
    // The question arrives (nobody asked the line for it: this test sent it), the answer does not
    // leave.
    let before = answerer.stats().responses_dropped;
    assert!(!ping().await);
    assert_eq!(answerer.stats().responses_dropped, before + 1);

    // A seed check without trackers needs a walk: refused at once, or waiting for the window.
    let check = |wait| {
        let cfg = LivenessConfig {
            dht_room_wait: wait,
            addr_policy: AddrPolicy::loopback_for_tests(),
            ..LivenessConfig::default()
        };
        async move {
            let nodes = NodeCache::with_bootstrap(64, vec![at.into()]);
            let scraper = Scraper::with_dht_nodes(cfg, nodes);
            scraper.check(&[("11".repeat(20), Vec::new())], 0).await.1
        }
    };
    let r = check(Duration::ZERO).await;
    assert_eq!((r.dht_walks, r.no_room), (0, vec!["11".repeat(20)]));
    let later = async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        ledger.advance(Duration::from_secs(301));
    };
    let (r, ()) = tokio::join!(check(Duration::from_secs(20)), later);
    assert_eq!((r.dht_walks, r.no_room.len()), (1, 0));

    // The window has moved on.
    ledger.advance(Duration::from_secs(301));
    let e = fetcher.fetch([1; 20], &[peer]).await;
    assert_eq!(fetcher.stats().connects.attempts, 1, "{e:?}");
    drop(prober.try_slot().expect("room again"));
    assert!(ping().await);
    assert!(ledger.try_start(Kind::Fetch, 5).is_some());
}
