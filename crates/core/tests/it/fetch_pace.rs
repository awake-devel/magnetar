//! The metadata fetcher's connection pace, in paused time: silent peers on loopback, so every
//! attempt is one SYN and lasts the whole connect timeout.
#![cfg(feature = "dht-crawl")]

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use magnetar_core::metainfo::{FetchConfig, Fetcher, PeerError};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time::Instant;

/// A listener on every loopback address whose accept queue is full: its SYNs go unanswered.
struct Silent {
    port: u16,
    _l: TcpListener,
    _held: Vec<TcpStream>,
}

impl Silent {
    /// Before the clock is paused.
    async fn new() -> Self {
        let s = TcpSocket::new_v4().unwrap();
        s.bind("0.0.0.0:0".parse().unwrap()).unwrap();
        let l = s.listen(1).unwrap();
        let port = l.local_addr().unwrap().port();
        let mut held = Vec::new();
        let at = (Ipv4Addr::LOCALHOST, port);
        while let Ok(c) =
            tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(at)).await
        {
            held.push(c.unwrap());
        }
        Self {
            port,
            _l: l,
            _held: held,
        }
    }

    /// The `n`th silent peer, each with an address of its own.
    fn peer(&self, n: u32) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::from(0x7f01_0000 + n), self.port)
    }

    fn peers(&self, hash: u32, n: u32) -> Vec<SocketAddrV4> {
        (0..n).map(|i| self.peer(hash * n + i)).collect()
    }
}

fn hash(n: u32) -> [u8; 20] {
    let mut h = [1; 20];
    h[..4].copy_from_slice(&n.to_be_bytes());
    h
}

/// `workers` fetch workers that never run out of hashes with 24 silent peers each.
fn crawl(f: &Fetcher, silent: &Silent, workers: u32) {
    let next = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    for _ in 0..workers {
        let (f, next) = (f.clone(), next.clone());
        let lists: Vec<_> = (0..200).map(|h| silent.peers(h, 24)).collect();
        tokio::spawn(async move {
            loop {
                let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let _ = f.fetch(hash(n), &lists[n as usize % lists.len()]).await;
            }
        });
    }
}

async fn attempts_in(f: &Fetcher, secs: u64) -> u64 {
    let before = f.stats().connects.attempts;
    tokio::time::sleep(Duration::from_secs(secs)).await;
    f.stats().connects.attempts - before
}

fn fetcher(rate: u32) -> Fetcher {
    Fetcher::new(FetchConfig {
        allow_loopback: true,
        connects_per_sec: rate,
        max_connections: 350,
        max_peers: 24,
        ..FetchConfig::default()
    })
}

/// 128 fetches and 350 permits at 5 attempts/s send 5 SYN/s. Before, the permits were taken
/// first and each waiting attempt had its send time booked in advance: the queue grew longer than
/// the hash budget, fetches expired before their turn and the booked times went unused. The old
/// code sent 151 SYNs in the first minute here, then none at all.
#[tokio::test]
async fn a_low_rate_is_used_in_full() {
    let silent = Silent::new().await;
    tokio::time::pause();
    let f = fetcher(5);
    crawl(&f, &silent, 128);
    for minute in 0..5 {
        let n = attempts_in(&f, 60).await;
        assert!((290..=305).contains(&n), "minute {minute}: {n} attempts");
    }
}

/// The brake slows what already waits, not only what comes after it.
#[tokio::test]
async fn a_brake_slows_waiting_attempts_at_once() {
    let silent = Silent::new().await;
    tokio::time::pause();
    let f = fetcher(100);
    crawl(&f, &silent, 128);
    tokio::time::sleep(Duration::from_secs(1)).await;
    f.set_brake_level(3);
    let n = attempts_in(&f, 4).await;
    assert!((40..=55).contains(&n), "{n} attempts in 4 s at 12.5/s");
}

/// Hashes under way go ahead of new ones: at 5/s a hash still gets most of its peers tried
/// within its 30 s, not just the first few.
#[tokio::test]
async fn a_low_rate_serves_few_hashes_well() {
    let silent = Silent::new().await;
    tokio::time::pause();
    let f = fetcher(5);
    crawl(&f, &silent, 128);
    tokio::time::sleep(Duration::from_secs(300)).await;
    let s = f.stats();
    let per_hash = s.peers_tried as f64 / s.failed as f64;
    assert!(per_hash >= 14.0, "{per_hash} peers per hash, {s:?}");
    assert_eq!(s.not_tried, 0);
    let all: u64 = s.ranks.iter().map(|(_, n, _)| n).sum();
    assert_eq!(all, s.connects.attempts);
}

/// The hash's time runs from its first SYN; without one for ten minutes it is given back, and
/// that is not a failure.
#[tokio::test]
async fn waiting_for_a_turn_is_not_failing() {
    let silent = Silent::new().await;
    tokio::time::pause();
    let f = fetcher(100);
    f.set_hold(true);
    let t0 = Instant::now();
    let e = f.fetch(hash(1), &silent.peers(1, 4)).await.unwrap_err();
    assert_eq!(t0.elapsed().as_secs(), 600);
    assert!(e.not_tried());
    assert_eq!((e.code(), e.peers_tried), ("not_tried", 0));
    let s = f.stats();
    assert_eq!((s.connects.attempts, s.not_tried, s.failed), (0, 1, 0));

    // Released after longer than the hash's budget: it still gets all of it.
    let job = {
        let (f, peers) = (f.clone(), silent.peers(2, 24));
        tokio::spawn(async move { f.fetch(hash(2), &peers).await.unwrap_err() })
    };
    tokio::time::sleep(Duration::from_secs(45)).await;
    f.set_hold(false);
    let e = job.await.unwrap();
    assert_eq!((e.error, e.peers_tried), (PeerError::Connect, 24));
}

/// A silent peer is not dialled again for half an hour, by any hash; a hash that has only such
/// peers was not tried.
#[tokio::test]
async fn silent_peers_are_remembered() {
    let silent = Silent::new().await;
    tokio::time::pause();
    let f = fetcher(1000);
    let peers = silent.peers(0, 3);
    let e = f.fetch(hash(1), &peers).await.unwrap_err();
    assert_eq!((e.error, e.peers_tried), (PeerError::Connect, 3));
    let e = f.fetch(hash(2), &peers).await.unwrap_err();
    assert_eq!((e.code(), e.peers_tried), ("not_tried", 0));
    // They leave their places to others.
    let mut more = peers.clone();
    more.extend(silent.peers(1, 24));
    let e = f.fetch(hash(3), &more).await.unwrap_err();
    assert_eq!((e.error, e.peers_tried), (PeerError::Connect, 24));
    let s = f.stats();
    assert_eq!((s.connects.attempts, s.dead_skipped), (27, 6));
    // Same address, another port: another peer.
    let other = SocketAddrV4::new(*peers[0].ip(), 1);
    assert!(f.seems_dead(&peers[0]) && !f.seems_dead(&other));

    tokio::time::sleep(Duration::from_secs(30 * 60)).await;
    let e = f.fetch(hash(4), &peers).await.unwrap_err();
    assert_eq!(e.peers_tried, 3);
}

/// Hashes that wait for the same peer when it turns out silent do not dial it one by one.
#[tokio::test]
async fn one_silent_peer_costs_waiting_hashes_nothing() {
    let silent = Silent::new().await;
    tokio::time::pause();
    let f = fetcher(1);
    let jobs: Vec<_> = (0..100)
        .map(|h| {
            let (f, p) = (f.clone(), silent.peer(0));
            tokio::spawn(async move { f.fetch(hash(h), &[p]).await.unwrap_err().code() })
        })
        .collect();
    let mut codes = Vec::new();
    for j in jobs {
        codes.push(j.await.unwrap());
    }
    let dialled = codes.iter().filter(|c| **c == "connect").count();
    assert!((1..=4).contains(&dialled), "{dialled}");
    assert!(codes.iter().all(|c| ["connect", "not_tried"].contains(c)));
    assert_eq!(f.stats().connects.attempts, dialled as u64);
}

/// A faulty line makes every peer look dead: nothing is remembered under a brake, and what was
/// remembered just before it is forgotten.
#[tokio::test]
async fn a_line_fault_marks_no_peer_dead() {
    let silent = Silent::new().await;
    tokio::time::pause();
    let f = fetcher(1000);
    let (old, new, braked) = (silent.peer(1), silent.peer(2), silent.peer(3));
    f.fetch(hash(1), &[old]).await.unwrap_err();
    tokio::time::sleep(Duration::from_secs(121)).await;
    f.fetch(hash(1), &[new]).await.unwrap_err();
    assert!(f.seems_dead(&old) && f.seems_dead(&new));
    f.set_brake_level(1);
    assert!(f.seems_dead(&old) && !f.seems_dead(&new));
    f.fetch(hash(1), &[braked]).await.unwrap_err();
    assert!(!f.seems_dead(&braked));
    f.set_brake_level(0);
    // A brake that comes on during the attempt counts too, and a cancelled one proves nothing.
    let job = {
        let f = f.clone();
        tokio::spawn(async move { f.fetch(hash(2), &[braked]).await })
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    f.brake_until(Instant::now() + Duration::from_secs(60));
    job.await.unwrap().unwrap_err();
    assert!(!f.seems_dead(&braked));
    tokio::time::sleep(Duration::from_secs(61)).await;
    let cut = tokio::time::timeout(Duration::from_secs(1), f.fetch(hash(3), &[braked])).await;
    assert!(cut.is_err() && !f.seems_dead(&braked));
}
