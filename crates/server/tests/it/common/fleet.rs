//! A server with crawl workers on a test database, a worker's client, the items it sends, and a
//! fake network for an in-process worker (DHT nodes, a BEP 9 seeder, a BEP 15 tracker): shared by
//! the tests of the worker endpoints (`switch_fleet`) and by the modules still to port
//! (`tests/it/main.rs`).

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use magnetar_core::dht::krpc::Query;
use magnetar_core::dht::{Dht, EngineConfig, Mode};
use magnetar_core::hash::InfoHash;
use magnetar_core::liveness::LivenessConfig;
use magnetar_core::liveness::bencode::{self, Value};
use magnetar_core::metainfo::wire;
use magnetar_server::dht::{DhtOptions, screen};
use magnetar_server::fleet::proto::*;
use magnetar_server::fleet::{DEFAULT_TRIAGE_NEW_PER_HOUR, Fleet, FleetConfig, parse_tokens};
use magnetar_server::worker::WorkerOptions;
use magnetar_server::worker::client::Client;
use magnetar_server::worker::governor::Limits;
use magnetar_server::{AppState, PgStore};
use serde_json::Value as J;
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

use super::TOKEN;

/// Tokens of the workers `w1` and `w2`.
pub const W1: &str = "w1-token-aaaaaaaaaaaaaaaaaaaaaaaa";
pub const W2: &str = "w2-token-bbbbbbbbbbbbbbbbbbbbbbbb";

/// Path and body of every request to `/api/v1/worker/dht/`, in order.
pub type Bodies = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// The workers `w1` and `w2`, leases of `lease_secs` and of at most 100 seed checks, dicts up to
/// 1 MiB.
pub fn fleet_config(lease_secs: i64) -> FleetConfig {
    FleetConfig {
        tokens: parse_tokens(&format!("w1:{W1},w2:{W2}"), Some(TOKEN)).unwrap(),
        lease_secs,
        max_lease: 100,
        metadata_max: 1 << 20,
        fetch_known: false,
        triage_new_per_hour: DEFAULT_TRIAGE_NEW_PER_HOUR,
    }
}

/// The API on 127.0.0.1:0 with the workers of [`fleet_config`] and the process-wide content
/// screen. Returns the base URL and the recorded [`Bodies`].
pub async fn spawn(store: &PgStore, lease_secs: i64) -> (String, Bodies) {
    spawn_cap(store, lease_secs, DEFAULT_TRIAGE_NEW_PER_HOUR).await
}

/// [`spawn`] with an hourly cap on the new hashes one worker's triage may queue.
pub async fn spawn_cap(
    store: &PgStore,
    lease_secs: i64,
    triage_new_per_hour: u64,
) -> (String, Bodies) {
    let config = FleetConfig {
        triage_new_per_hour,
        ..fleet_config(lease_secs)
    };
    let fleet = Fleet::new(config, screen::global_screen());
    spawn_state(AppState::new(Arc::new(store.clone()), TOKEN).with_fleet(Arc::new(fleet))).await
}

/// Serve any state: a fleet of another shape, a crawl map, a seed checker.
pub async fn spawn_state(state: AppState) -> (String, Bodies) {
    let bodies: Bodies = Arc::default();
    let rec = bodies.clone();
    let app = magnetar_server::router(state).layer(middleware::from_fn(
        move |req: Request, next: Next| {
            let rec = rec.clone();
            async move {
                let path = req.uri().path().to_string();
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, 64 << 20).await.unwrap();
                if path.starts_with("/api/v1/worker/dht/") {
                    rec.lock().unwrap().push((path, bytes.to_vec()));
                }
                let r: Response = next
                    .run(Request::from_parts(parts, Body::from(bytes)))
                    .await;
                r
            }
        },
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), bodies)
}

pub fn http() -> reqwest::Client {
    reqwest::Client::new()
}

/// The client a worker talks to the server with.
pub fn client(base: &str, token: &str) -> Client {
    Client::new(base, token).unwrap()
}

/// `GET /api/v1/torrents/{infohash}` with the API token.
pub async fn detail(base: &str, ih: &str) -> J {
    http()
        .get(format!("{base}/api/v1/torrents/{ih}"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Triage hashes as seen by `via`.
pub async fn triage_many(c: &Client, hs: &[[u8; 20]], via: &str) -> TriageResponse {
    let items = hs
        .iter()
        .map(|h| TriageItem {
            h: hex::encode(h),
            via: via.into(),
            ..Default::default()
        })
        .collect();
    let ask = TriageRequest {
        items,
        ..Default::default()
    };
    c.post(TRIAGE, &ask).await.unwrap()
}

/// Triage a new hash from a sample: the worker must be told to fetch it.
pub async fn triage_one(c: &Client, h: [u8; 20]) {
    let r = triage_many(c, &[h], "sample").await;
    assert_eq!(r.fetch, vec![hex::encode(h)]);
}

/// An upload item with a fetched info dict, from a sample that named 2 peers.
pub fn meta(sighted: [u8; 20], raw: &[u8]) -> DhtResult {
    DhtResult {
        sighted: hex::encode(sighted),
        via: "sample".into(),
        peers_seen: 2,
        outcome: DhtOutcome::Metadata {
            raw: data_encoding::BASE64.encode(raw),
        },
        probe: None,
    }
}

/// [`meta`] with the worker's header probe.
pub fn with_probe(sighted: [u8; 20], raw: &[u8], r: ProbeReport) -> DhtResult {
    DhtResult {
        probe: Some(r),
        ..meta(sighted, raw)
    }
}

/// An upload item for a hash no dict was fetched for: `code` as `FetchFailure::code`.
pub fn failed(sighted: [u8; 20], code: &str) -> DhtResult {
    DhtResult {
        sighted: hex::encode(sighted),
        via: "sample".into(),
        peers_seen: 0,
        outcome: DhtOutcome::Failed { code: code.into() },
        probe: None,
    }
}

pub async fn upload(c: &Client, items: Vec<DhtResult>) -> DhtAck {
    c.post(DHT_RESULTS, &DhtResults { items }).await.unwrap()
}

/// A count of `sql`, whose `$1` is an infohash.
pub async fn count(pool: &PgPool, sql: &'static str, h: [u8; 20]) -> i64 {
    sqlx::query_scalar(sql)
        .bind(InfoHash(h))
        .fetch_one(pool)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------------------------
// Info dicts and files
// ---------------------------------------------------------------------------------------------

/// A bencoded dict, keys sorted.
pub fn dict(mut e: Vec<(&str, Value)>) -> Value {
    e.sort_by(|a, b| a.0.cmp(b.0));
    Value::Dict(
        e.into_iter()
            .map(|(k, v)| (k.as_bytes().to_vec(), v))
            .collect(),
    )
}

pub fn b(s: &str) -> Value {
    Value::Bytes(s.as_bytes().to_vec())
}

/// Size of the display file of [`info`].
pub const INFO_SIZE: u64 = 1_500_000_000;

/// A v1 info dict: `name` with a video file of [`INFO_SIZE`] and a padding file (padding is not
/// displayed but is screened).
pub fn info(name: &str, pad_name: &str) -> Vec<u8> {
    bencode::encode(&dict(vec![
        (
            "files",
            Value::List(vec![
                dict(vec![
                    ("length", Value::Int(INFO_SIZE as i64)),
                    ("path", Value::List(vec![b(&format!("{name}.mkv"))])),
                ]),
                dict(vec![
                    ("attr", b("p")),
                    ("length", Value::Int(100)),
                    ("path", Value::List(vec![b(".pad"), b(pad_name)])),
                ]),
            ]),
        ),
        ("name", b(name)),
        ("piece length", Value::Int(262_144)),
        ("pieces", Value::Bytes(vec![1; 20])),
    ]))
}

/// The infohash of a raw info dict.
pub fn sha1(raw: &[u8]) -> [u8; 20] {
    sha1_smol::Sha1::from(raw).digest().bytes()
}

fn ebml(id: &[u8], data: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    if data.len() < 0x7f {
        v.push(0x80 | data.len() as u8);
    } else {
        v.extend_from_slice(&(0x4000u16 | data.len() as u16).to_be_bytes());
    }
    v.extend_from_slice(data);
    v
}

/// A Matroska header (HEVC + E-AC-3) then filler: sniff's `video.mkv` at 97.
pub fn mkv(size: usize) -> Vec<u8> {
    let mut head = ebml(&[0x42, 0x86], &[1]);
    head.extend(ebml(&[0x42, 0x82], b"matroska"));
    let mut out = ebml(&[0x1A, 0x45, 0xDF, 0xA3], &head);
    let mut entries = Vec::new();
    for (i, (ty, codec)) in [(1u8, "V_MPEGH/ISO/HEVC"), (2, "A_EAC3")]
        .iter()
        .enumerate()
    {
        let mut te = ebml(&[0xD7], &[i as u8 + 1]);
        te.extend(ebml(&[0x83], &[*ty]));
        te.extend(ebml(&[0x86], codec.as_bytes()));
        entries.extend(ebml(&[0xAE], &te));
    }
    let mut seg = ebml(
        &[0x15, 0x49, 0xA9, 0x66],
        &ebml(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]),
    );
    seg.extend(ebml(&[0x16, 0x54, 0xAE, 0x6B], &entries));
    seg.extend(ebml(&[0x1F, 0x43, 0xB6, 0x75], &[0u8; 32]));
    out.extend(ebml(&[0x18, 0x53, 0x80, 0x67], &seg));
    let start = out.len();
    out.extend((start..size).map(|i| (i * 31 + 7) as u8));
    out
}

// ---------------------------------------------------------------------------------------------
// Fake network: DHT nodes, a BEP 9 seeder, a BEP 15 tracker. Loopback only.
// ---------------------------------------------------------------------------------------------

/// A seeder on `ip` that serves every dict in `dicts` (by infohash) over BEP 9.
pub async fn seeder(ip: Ipv4Addr, dicts: HashMap<[u8; 20], Vec<u8>>) -> u16 {
    let l = TcpListener::bind((ip, 0)).await.unwrap();
    let port = l.local_addr().unwrap().port();
    let dicts = Arc::new(dicts);
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            tokio::spawn(seed_one(s, dicts.clone()));
        }
    });
    port
}

async fn seed_one(mut s: TcpStream, dicts: Arc<HashMap<[u8; 20], Vec<u8>>>) -> Option<()> {
    let mut hs = [0u8; 68];
    s.read_exact(&mut hs).await.ok()?;
    let h: [u8; 20] = hs[28..48].try_into().ok()?;
    let raw = dicts.get(&h)?;
    s.write_all(&wire::handshake(&h, &[9; 20])).await.ok()?;
    let ext = dict(vec![
        ("m", dict(vec![("ut_metadata", Value::Int(2))])),
        ("metadata_size", Value::Int(raw.len() as i64)),
    ]);
    s.write_all(&wire::extended(0, &bencode::encode(&ext)))
        .await
        .ok()?;
    loop {
        let len = s.read_u32().await.ok()? as usize;
        if len == 0 {
            continue;
        }
        let mut m = vec![0u8; len];
        s.read_exact(&mut m).await.ok()?;
        if m[0] != 20 || m.get(1) != Some(&2) {
            continue;
        }
        let (req, _) = bencode::decode_prefix(&m[2..]).ok()?;
        let piece = req.get(b"piece").and_then(Value::as_int)? as usize;
        let start = piece * wire::BLOCK;
        let end = (start + wire::BLOCK).min(raw.len());
        let mut out = bencode::encode(&dict(vec![
            ("msg_type", Value::Int(1)),
            ("piece", Value::Int(piece as i64)),
            ("total_size", Value::Int(raw.len() as i64)),
        ]));
        out.extend_from_slice(raw.get(start..end)?);
        s.write_all(&wire::extended(1, &out)).await.ok()?;
    }
}

/// A DHT node of the fake network on `ip`.
pub fn fake_cfg(ip: Ipv4Addr, bootstrap: Vec<SocketAddrV4>) -> EngineConfig {
    let mut c = EngineConfig::new(Mode::Aggressive);
    c.bind = ip;
    c.ports = vec![0];
    c.qps = 400;
    c.pool_cap = 10_000;
    c.bootstrap = bootstrap;
    c.allow_loopback = true;
    c.query_timeout = Duration::from_millis(500);
    c.per_ip_qps = 100.0;
    c.response_per_ip = 1000.0;
    c.response_rate = 10_000.0;
    c.vote_responders = 3;
    c.vote_prefixes = 1;
    c.sample = false;
    c
}

/// Announce `hash` with the peer port `port` to the node `to`.
pub async fn announce(from: &Dht, to: SocketAddrV4, hash: [u8; 20], port: u16) {
    // The fake network answers well within the query timeout, but the shared test process
    // (D78) can be busy: a lost query is retried.
    let mut r = None;
    for _ in 0..5 {
        if let Ok(x) = from.query(0, to, Query::GetPeers { info_hash: hash }).await {
            r = Some(x);
            break;
        }
    }
    let token = r.expect("get_peers").token.expect("token");
    let mut announced = false;
    for _ in 0..5 {
        let q = Query::AnnouncePeer {
            info_hash: hash,
            port,
            implied_port: false,
            token: token.clone(),
        };
        if from.query(0, to, q).await.is_ok() {
            announced = true;
            break;
        }
    }
    assert!(announced, "announce");
}

/// BEP 15 fake: answers every scraped hash with `seeders(hash)`, no leechers and one download;
/// counts the hashes it was asked for.
pub async fn fake_tracker(seeders: fn(&[u8]) -> u32) -> (String, Arc<AtomicUsize>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let url = format!("udp://{}/announce", sock.local_addr().unwrap());
    let asked = Arc::new(AtomicUsize::new(0));
    let n = asked.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            let (len, src) = sock.recv_from(&mut buf).await.unwrap();
            let req = &buf[..len];
            let action = u32::from_be_bytes(req[8..12].try_into().unwrap());
            let mut resp = action.to_be_bytes().to_vec();
            resp.extend_from_slice(&req[12..16]);
            if action == 0 {
                resp.extend_from_slice(&7u64.to_be_bytes());
            } else {
                for h in req[16..].chunks(20) {
                    n.fetch_add(1, Ordering::SeqCst);
                    for v in [seeders(h), 0, 1] {
                        resp.extend_from_slice(&v.to_be_bytes());
                    }
                }
            }
            sock.send_to(&resp, src).await.unwrap();
        }
    });
    (url, asked)
}

// ---------------------------------------------------------------------------------------------
// An in-process worker
// ---------------------------------------------------------------------------------------------

/// The options of a worker without limits of memory or connections, with a state directory of
/// its own, that reports every second.
pub fn opts(
    base: &str,
    token: &str,
    dht: Option<DhtOptions>,
    liveness: Option<LivenessConfig>,
) -> WorkerOptions {
    WorkerOptions {
        server: base.into(),
        token: token.into(),
        state_dir: std::env::temp_dir().join(format!("mg-worker-{:016x}", rand::random::<u64>())),
        liveness,
        liveness_batch: 15,
        dht,
        limits: Limits {
            min_free_mb: 0,
            rss_max_mb: 0,
            conntrack_ceiling: Some(0),
        },
        upload_buffer: 4 << 20,
        heartbeat_every: Duration::from_secs(1),
        geo: None,
        pacer: None,
        health_targets: Vec::new(),
        dns_targets: Vec::new(),
        probe: None,
        discover: true,
        backfill: false,
        line: None,
    }
}

/// The DHT of a worker on the fake network.
pub fn worker_dht(ports: Vec<u16>) -> DhtOptions {
    DhtOptions {
        mode: Mode::Aggressive,
        ports,
        qps: 400,
        pool_cap: 10_000,
        peer_lookups: 8,
        collect: Default::default(),
        source_nodes: 64,
        lookup_share: 0.1,
        lookup_timeout: Duration::from_millis(1500),
        peers_per_hash: 12,
        sample_priority: 0.0,
        bloom_bits: 1 << 20,
        queue_cap: 1000,
        fetch_concurrency: 8,
        metadata_max: 1 << 20,
        tcp_rate: 1000,
        tcp_max: 350,
        health_targets: Vec::new(),
        screen: screen::global_screen(),
        upnp: None,
        geo: None,
        pacer: None,
        health: None,
    }
}

/// Put a worker's engine on the fake network: bound to `ip`, bootstrapped from `boot`.
pub fn tweak(ip: Ipv4Addr, boot: SocketAddrV4) -> impl FnOnce(&mut EngineConfig) {
    move |c: &mut EngineConfig| {
        c.bind = ip;
        c.bootstrap = vec![boot];
        c.allow_loopback = true;
        c.query_timeout = Duration::from_millis(500);
        c.per_ip_qps = 100.0;
        c.response_per_ip = 1000.0;
        c.response_rate = 10_000.0;
        c.vote_responders = 3;
        c.vote_prefixes = 1;
    }
}
