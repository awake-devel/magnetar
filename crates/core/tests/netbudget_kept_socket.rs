//! D224: a UDP tracker's socket lives longer than the window of the destination budget, so every
//! datagram asks the budget, and a refusal costs neither the socket nor the connection id. A separate
//! test binary, because the budget is process-wide. Loopback only, which the budget counts here.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use magnetar_core::Error;
use magnetar_core::liveness::AddrPolicy;
use magnetar_core::liveness::udp::UdpTracker;
use magnetar_core::netbudget::{self, BudgetConfig, DestBudget};

const WINDOW: Duration = Duration::from_millis(1500);

/// A tracker that answers, and who asked it for what: (from, action).
async fn tracker() -> (String, Arc<Mutex<Vec<(SocketAddr, u32)>>>) {
    let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let url = format!("udp://{}/announce", s.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    tokio::spawn(async move {
        let mut b = [0u8; 2048];
        while let Ok((n, from)) = s.recv_from(&mut b).await {
            let action = u32::from_be_bytes(b[8..12].try_into().unwrap());
            seen.lock().unwrap().push((from, action));
            let mut r = action.to_be_bytes().to_vec();
            r.extend_from_slice(&b[12..16]);
            match action {
                0 => r.extend_from_slice(&7u64.to_be_bytes()),
                _ => r.resize(8 + 12 * ((n - 16) / 20), 0),
            }
            s.send_to(&r, from).await.unwrap();
        }
    });
    (url, asked)
}

#[tokio::test]
async fn a_kept_tracker_socket_asks_the_budget() {
    let mut cfg = BudgetConfig::new(1, 1000.0);
    cfg.window = WINDOW;
    cfg.max_wait = Duration::from_millis(50);
    let b = Arc::new(DestBudget::new(cfg));
    b.count_local(true);
    assert!(netbudget::install(b.clone()));

    let (url, asked) = tracker().await;
    let mut t = UdpTracker::new(&url, AddrPolicy::loopback_for_tests());
    let timeout = Duration::from_millis(400);
    let hash = [[1u8; 20]];
    t.scrape_chunk(&hash, timeout).await.unwrap();
    t.scrape_chunk(&hash, timeout).await.unwrap();
    assert_eq!(b.stats().admitted, 1, "one socket, one connection");

    // The tracker leaves the window, and another address takes the only place.
    tokio::time::sleep(WINDOW + Duration::from_millis(100)).await;
    netbudget::admit("test", "127.0.0.2".parse().unwrap())
        .await
        .unwrap();
    let r = t.scrape_chunk(&hash, timeout).await;
    assert!(matches!(r, Err(Error::Budget(_))), "{r:?}");
    assert_eq!(asked.lock().unwrap().len(), 3, "nothing was sent");

    // Room again: the same socket and connection id go on.
    tokio::time::sleep(WINDOW + Duration::from_millis(100)).await;
    t.scrape_chunk(&hash, timeout).await.unwrap();
    let asked = asked.lock().unwrap();
    let actions: Vec<u32> = asked.iter().map(|a| a.1).collect();
    assert_eq!(actions, [0, 2, 2, 2]);
    assert!(asked.iter().all(|a| a.0 == asked[0].0), "{asked:?}");
}
