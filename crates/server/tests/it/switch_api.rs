//! The HTTP API and the relay endpoint on the schema of `magnetar_server::db`, against an
//! in-process server whose store has the two pools of `serve`. Trackers are in-process fakes.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use magnetar_core::api::*;
use magnetar_core::liveness::{AddrPolicy, LivenessConfig};
use magnetar_core::model::*;
use magnetar_core::query::SearchPage;
use magnetar_core::store::Store;
use magnetar_server::liveness::{self as live, LivenessService};
use magnetar_server::{AppState, PgStore};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tokio_tungstenite::tungstenite::Message;

use crate::common::fixtures::{checked, dht_torrent, listing};
use crate::common::*;
use crate::db_probes;

fn http() -> reqwest::Client {
    magnetar_core::http::client(Duration::from_secs(20)).unwrap()
}

async fn get(base: &str, path: &str) -> reqwest::Response {
    let r = http().get(format!("{base}{path}")).bearer_auth(TOKEN);
    r.send().await.unwrap()
}

async fn send_json(method: reqwest::Method, url: String, body: Value) -> reqwest::Response {
    let r = http().request(method, url).bearer_auth(TOKEN).json(&body);
    r.send().await.unwrap()
}

async fn error_code(resp: reqwest::Response) -> (StatusCode, String) {
    let status = resp.status();
    let body: ApiErrorBody = resp.json().await.unwrap();
    assert!(!body.message.is_empty());
    (status, body.error)
}

/// Every page of the clients on a database that holds nothing yet: the first minutes of a new
/// server.
#[tokio::test]
async fn every_read_answers_on_an_empty_database() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let base = spawn_server(&s).await;
    let _ix = TestIndex::of(&s).await;

    let h: Health = (http().get(format!("{base}/health")).send().await.unwrap())
        .json()
        .await
        .unwrap();
    assert_eq!((h.status.as_str(), h.db), ("ok", true));
    let unknown = format!("/api/v1/trust/{}", hex64(1));
    let reads = [
        "/api/v1/search",
        "/api/v1/facets?field=category&min_trust=0",
        "/api/v1/stats",
        "/api/v1/stats/breakdown?field=category",
        "/api/v1/stats/timeseries?metric=torrents_added",
        "/api/v1/stats/health",
        "/api/v1/stats/sources",
        "/api/v1/stats/map",
        "/api/v1/stats/map?layer=nostr&window=all",
        "/api/v1/graphs/wot",
        "/api/v1/graphs/relays",
        "/api/v1/relays",
        "/api/v1/settings/trust",
        "/api/v1/saved-searches",
        "/api/v1/saved-searches/poll",
        "/api/v1/probe/file-kinds",
        unknown.as_str(),
    ];
    for path in reads {
        let r = http().get(format!("{base}{path}")).send().await.unwrap();
        let refused = (StatusCode::UNAUTHORIZED, "unauthorized".into());
        assert_eq!(error_code(r).await, refused, "{path}");
        let r = get(&base, path).await;
        let status = r.status();
        assert_eq!(
            status,
            StatusCode::OK,
            "{path}: {}",
            r.text().await.unwrap()
        );
    }
    let page: SearchPage = get(&base, "/api/v1/search").await.json().await.unwrap();
    assert_eq!((page.total, page.hits.len()), (0, 0));
    let stats: StatsResponse = get(&base, "/api/v1/stats").await.json().await.unwrap();
    assert_eq!((stats.store.torrents, stats.store.relays), (0, 0));
    assert_eq!(stats.liveness.unwrap().never_checked, 0);

    let nothing = [
        format!("/api/v1/torrents/{}", ih(9)),
        format!("/api/v1/torrents/{}/liveness-history", ih(9)),
        format!("/api/v1/graphs/swarm/{}", ih(9)),
        "/api/v1/graphs/media/1".into(),
        "/api/v1/media/1/releases".into(),
        "/api/v1/saved-searches/1".into(),
    ];
    for path in nothing {
        let r = get(&base, &path).await;
        let not_found = (StatusCode::NOT_FOUND, "not_found".into());
        assert_eq!(error_code(r).await, not_found, "{path}");
    }
    let url = format!("{base}/api/v1/torrents/{}/liveness", ih(9));
    let r = send_json(reqwest::Method::POST, url, json!({})).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = get(&base, "/api/v1/torrents/nonsense").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

/// A batch is answered event by event, in its order; a second one finds them all.
#[tokio::test]
async fn a_batch_of_events_is_answered_in_order() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let base = spawn_server(&s).await;
    let events = fixture_events("kind2003_sample.jsonl");
    let batch = async |events: &[RawEvent]| -> BatchResponse {
        let url = format!("{base}/api/v1/events/batch");
        let r = send_json(reqwest::Method::POST, url, json!({"events": events})).await;
        r.json().await.unwrap()
    };
    let first = batch(&events).await;
    let ids: Vec<&str> = first.results.iter().map(|r| r.id.as_str()).collect();
    let sent: Vec<&str> = events.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, sent);
    // Only the fixture with a 64-hex (v2-only) `x` tag is refused.
    let refused: Vec<_> = first.results.iter().filter(|r| !r.accepted).collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].message, "invalid: no valid infohash");
    let second = batch(&events).await;
    for (a, b) in first.results.iter().zip(&second.results) {
        if a.accepted {
            assert!(
                b.accepted && b.duplicate && b.message.starts_with("duplicate:"),
                "{b:?}"
            );
        } else {
            assert_eq!(a, b);
        }
    }
    // A stored id is looked up before any signature is checked: a changed copy of a stored event
    // is a duplicate and changes nothing. Under an id nobody stored it is refused.
    let mut bad = events[0].clone();
    bad.content.push('!');
    let r = batch(std::slice::from_ref(&bad)).await;
    assert!(r.results[0].accepted && r.results[0].duplicate, "{r:?}");
    bad.id = hex64(77);
    let r = batch(&[bad]).await;
    assert!(
        !r.results[0].accepted && r.results[0].message.starts_with("invalid:"),
        "{r:?}"
    );
    let stored = (events.len() - 1) as u64;
    assert_eq!(s.stats().await.unwrap().events, stored);

    // What came in is found: by the search, and on its page.
    let ix = TestIndex::of(&s).await;
    ix.sync().await;
    let page: SearchPage = (get(&base, "/api/v1/search?min_trust=0").await.json().await).unwrap();
    assert!(page.total > 0 && page.total <= stored, "{}", page.total);
    let hit = &page.hits[0];
    let r = get(&base, &format!("/api/v1/torrents/{}", hit.infohash)).await;
    let d: TorrentDetail = r.json().await.unwrap();
    assert_eq!(d.summary.infohash, hit.infohash);
    assert!(!d.events.is_empty());
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws_connect(base: &str) -> Ws {
    let url = format!("{}/relay?token={TOKEN}", base.replacen("http", "ws", 1));
    tokio_tungstenite::connect_async(url).await.unwrap().0
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::text(v.to_string())).await.unwrap();
}

async fn recv(ws: &mut Ws) -> Value {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("relay answered in time")
            .unwrap()
            .unwrap();
        if let Message::Text(t) = m {
            return serde_json::from_str(t.as_str()).unwrap();
        }
    }
}

fn release(k: &nostr::prelude::Keys, n: u64, title: &str) -> RawEvent {
    let tags = vec![
        vec!["title".into(), title.to_string()],
        vec!["x".into(), ih(n)],
    ];
    signed(k, 2003, tags, "desc")
}

/// The relay endpoint: an EVENT is stored through the page ingest and answered with the NIP-01
/// prefixes, a REQ reads what is stored, and a subscriber hears what comes in.
#[tokio::test]
async fn the_relay_stores_answers_and_tells_subscribers() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let base = spawn_server(&s).await;
    let keys = nostr::prelude::Keys::generate();
    let ev = release(&keys, 42, "Signed torrent");
    let mut ws = ws_connect(&base).await;
    send(&mut ws, json!(["REQ", "live", {"kinds": [2003]}])).await;
    assert_eq!(recv(&mut ws).await, json!(["EOSE", "live"]));
    assert_eq!(s.live_receivers(), 1);
    send(&mut ws, json!(["EVENT", ev])).await;
    let mut msgs = [recv(&mut ws).await, recv(&mut ws).await];
    msgs.sort_by_key(|m| m[0].as_str().unwrap().to_string());
    assert_eq!(
        (&msgs[0][0], &msgs[0][2]["id"]),
        (&json!("EVENT"), &json!(ev.id))
    );
    assert_eq!(msgs[1], json!(["OK", ev.id, true, ""]));
    send(&mut ws, json!(["EVENT", ev])).await;
    let dup = recv(&mut ws).await;
    assert_eq!(dup[2], true);
    assert!(dup[3].as_str().unwrap().starts_with("duplicate:"));
    // Changed after it was signed, under an id that is not stored (a stored id is a duplicate
    // before any signature is checked).
    let mut bad = release(&keys, 44, "Changed after signing");
    bad.content = "tampered".into();
    send(&mut ws, json!(["EVENT", bad])).await;
    let r = recv(&mut ws).await;
    assert_eq!(r[2], false);
    assert!(r[3].as_str().unwrap().starts_with("invalid:"));
    let note = signed(&keys, 1, vec![], "kind 1");
    send(&mut ws, json!(["EVENT", note])).await;
    let r = recv(&mut ws).await;
    assert!(r[3].as_str().unwrap().starts_with("blocked:"), "{r}");

    // Another connection reads it back, by id and by author; a wrong token gets none.
    let mut other = ws_connect(&base).await;
    let author = keys.public_key().to_hex();
    let filters = [
        json!({"ids": [ev.id]}),
        json!({"authors": [author], "kinds": [2003]}),
    ];
    for (n, filter) in filters.into_iter().enumerate() {
        let sub = format!("s{n}");
        send(&mut other, json!(["REQ", sub, filter])).await;
        let m = recv(&mut other).await;
        assert_eq!(
            (&m[0], &m[2]["id"]),
            (&json!("EVENT"), &json!(ev.id)),
            "{m}"
        );
        assert_eq!(recv(&mut other).await, json!(["EOSE", sub]));
        send(&mut other, json!(["CLOSE", sub])).await;
    }
    // An event that comes in through the batch API is told to the subscriber too.
    let more = release(&keys, 43, "Another one");
    let url = format!("{base}/api/v1/events/batch");
    let r = send_json(reqwest::Method::POST, url, json!({"events": [more]})).await;
    assert!(r.json::<BatchResponse>().await.unwrap().results[0].accepted);
    let m = recv(&mut ws).await;
    assert_eq!((&m[0], &m[2]["id"]), (&json!("EVENT"), &json!(more.id)));
    let wrong = format!("{}/relay?token=wrong", base.replacen("http", "ws", 1));
    assert!(tokio_tungstenite::connect_async(wrong).await.is_err());
}

/// BEP 15 fake: answers every hash with its last byte as seeders; counts scrape packets.
pub(crate) async fn fake_tracker() -> (String, Arc<AtomicUsize>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let url = format!("udp://{}/announce", sock.local_addr().unwrap());
    let scrapes = Arc::new(AtomicUsize::new(0));
    let n = scrapes.clone();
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
                n.fetch_add(1, Ordering::SeqCst);
                for h in req[16..].chunks(20) {
                    for v in [u32::from(h[19]), 0, 2] {
                        resp.extend_from_slice(&v.to_be_bytes());
                    }
                }
            }
            sock.send_to(&resp, src).await.unwrap();
        }
    });
    (url, scrapes)
}

/// A seed checker that reaches the fake trackers on 127.0.0.1 (D112 test seam) and no DHT.
pub(crate) fn checker(local: bool) -> LivenessService {
    let cfg = LivenessConfig {
        use_dht: false,
        tracker_rps: 100.0,
        tracker_timeout: Duration::from_millis(300),
        addr_policy: AddrPolicy::loopback_for_tests(),
        ..Default::default()
    };
    LivenessService::new(cfg, local)
}

pub(crate) async fn listed_on(s: &PgStore, n: u64, tracker: &str) -> i64 {
    let mut t = torrent(n, 1, NOW, n, &format!("torrent {n}"));
    t.p.trackers = vec![tracker.to_string()];
    listing(&s.pools().crawl, t).await.torrent_id
}

async fn spawn_state(state: AppState) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, magnetar_server::router(state))
            .await
            .unwrap();
    });
    base
}

/// D113: a forced check goes through the checker's own scraper and is stored,
/// with its point in the history; a repeat within the cooldown is answered from the store without
/// a scrape; past the server-wide rate the API answers 429 with Retry-After.
#[tokio::test]
async fn a_forced_check_is_stored_and_rate_limited() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let (tracker, scrapes) = fake_tracker().await;
    let first = 30u64;
    let n_last = first + live::FORCED_PER_MINUTE as u64;
    for n in first..=n_last {
        listed_on(&s, n, &tracker).await;
    }
    let svc = Arc::new(checker(true));
    let state = AppState::new(Arc::new(s.clone()), TOKEN).with_liveness(svc.clone());
    let base = spawn_state(state).await;
    let force = async |n: u64| {
        let url = format!("{base}/api/v1/torrents/{}/liveness", ih(n));
        http().post(url).bearer_auth(TOKEN).send().await.unwrap()
    };

    let r = force(first).await;
    assert_eq!(r.status(), StatusCode::OK);
    let l: Liveness = r.json().await.unwrap();
    assert_eq!(
        (l.seeders, l.source),
        (Some(first as u32), LivenessSource::Udp)
    );
    assert!(l.expires_at > l.checked_at);
    assert_eq!(scrapes.load(Ordering::SeqCst), 1);
    assert_eq!(svc.tracker_state(&tracker), Some((0, false)));
    assert_eq!(s.get_liveness(&ih(first)).await.unwrap(), Some(l.clone()));
    let path = format!("/api/v1/torrents/{}/liveness-history?days=7", ih(first));
    let h: LivenessHistory = get(&base, &path).await.json().await.unwrap();
    let points: Vec<_> = h.points.iter().map(|p| p.seeders).collect();
    assert_eq!(points, [Some(first as u32)]);

    // Again at once: the stored answer, no new scrape.
    let r = force(first).await;
    assert_eq!(r.json::<Liveness>().await.unwrap(), l);
    assert_eq!(scrapes.load(Ordering::SeqCst), 1, "cooldown");

    // The rest of the minute's budget, then 429.
    for n in first + 1..n_last {
        assert_eq!(force(n).await.status(), StatusCode::OK, "infohash {n}");
    }
    let r = force(n_last).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&wait), "{wait}");
    assert_eq!(scrapes.load(Ordering::SeqCst), live::FORCED_PER_MINUTE);
}

/// The page of a torrent with its probe, and the corrections the owner sends for it.
#[tokio::test]
async fn a_probe_is_shown_and_corrected() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let pool = &s.pools().crawl;
    let id = dht_torrent(pool, 1, "Film", db_probes::FILE).await;
    checked(pool, id, 4).await;
    assert!(db_probes::store(pool, db_probes::english()).await);
    let base = spawn_server(&s).await;
    let page = format!("/api/v1/torrents/{}", ih(1));
    let subs = |d: &Value| -> Vec<String> {
        let subs = d["files"][0]["video"]["subs"].as_array().unwrap();
        let lang = |s: &Value| s["lang"].as_str().unwrap().to_string();
        subs.iter().map(lang).collect()
    };
    let d: Value = get(&base, &page).await.json().await.unwrap();
    assert_eq!(d["liveness"]["seeders"], 4, "{d}");
    assert_eq!(subs(&d["probe"]), ["eng"], "{d}");

    let url = format!("{base}{page}/probe/corrections");
    let dutch = serde_json::to_value(db_probes::dutch()).unwrap();
    let r = send_json(reqwest::Method::POST, url.clone(), dutch.clone()).await;
    assert_eq!(r.status(), StatusCode::OK);
    let p: Value = r.json().await.unwrap();
    assert_eq!(subs(&p), ["dut"], "{p}");
    let stats: StatsResponse = get(&base, "/api/v1/stats").await.json().await.unwrap();
    let c = stats.probe_corrections.unwrap();
    assert_eq!((c.tracks, c.corrected), (1, 1));
    let correction: i64 = sqlx::query_scalar("SELECT id FROM probe_corrections")
        .fetch_one(pool)
        .await
        .unwrap();
    let r = send_json(
        reqwest::Method::DELETE,
        format!("{url}/{correction}"),
        json!({}),
    )
    .await;
    assert_eq!(subs(&r.json::<Value>().await.unwrap()), ["eng"]);

    // A torrent that was never probed, and one nobody knows.
    dht_torrent(pool, 2, "Other", db_probes::FILE).await;
    for n in [2, 9] {
        let url = format!("{base}/api/v1/torrents/{}/probe/corrections", ih(n));
        let r = send_json(reqwest::Method::POST, url, dutch.clone()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "torrent {n}");
    }
}

/// What the owner edits: relays, the trust settings and overrides, saved searches.
#[tokio::test]
async fn the_owner_edits_relays_trust_and_saved_searches() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let base = spawn_server(&s).await;
    let put = reqwest::Method::PUT;

    s.upsert_relays(&[("wss://found.example.com", "hint")])
        .await
        .unwrap();
    let url = format!("{base}/api/v1/relays");
    let edits = [
        ("wss://Mine.Example.com/", true),
        ("wss://found.example.com", false),
    ];
    for (relay, enabled) in edits {
        let r = send_json(
            put.clone(),
            url.clone(),
            json!({"url": relay, "enabled": enabled}),
        );
        assert_eq!(r.await.status(), StatusCode::OK);
    }
    let relays: Vec<RelayInfo> = get(&base, "/api/v1/relays").await.json().await.unwrap();
    let mut seen: Vec<_> = (relays.iter())
        .map(|r| (r.url.as_str(), r.source.as_str(), r.enabled))
        .collect();
    seen.sort();
    let want = [
        ("wss://found.example.com", "manual", false),
        ("wss://mine.example.com", "manual", true),
    ];
    assert_eq!(seen, want);
    let r = send_json(
        put.clone(),
        url,
        json!({"url": "http://no", "enabled": true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // A new root is a trust edit and makes the scores stale; the threshold is not.
    let v = s.graph_version().await.unwrap();
    let url = format!("{base}/api/v1/settings/trust");
    let body = json!({"root": npub(&hex64(7)), "threshold": 40});
    let r = send_json(put.clone(), url.clone(), body).await;
    let set: TrustSettings = r.json().await.unwrap();
    assert_eq!(
        (set.root.as_deref(), set.threshold),
        (Some(hex64(7).as_str()), 40)
    );
    assert_eq!(s.graph_version().await.unwrap(), v + 1);
    assert!(s.take_trust_edit());
    let got: TrustSettings = get(&base, "/api/v1/settings/trust")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(got, set);
    let url = format!("{base}/api/v1/overrides/{}", npub(&hex64(5)));
    let r = send_json(put.clone(), url, json!({"action": "block"})).await;
    assert!(r.status().is_success(), "{}", r.status());
    assert_eq!(
        s.overrides().await.unwrap(),
        [(hex64(5), OverrideAction::Block)]
    );
    assert!(s.take_trust_edit());
    let r = get(&base, &format!("/api/v1/trust/{}", hex64(5))).await;
    assert_eq!(r.json::<TrustScore>().await.unwrap().score, 0);

    let url = format!("{base}/api/v1/saved-searches");
    let body = json!({"name": "dune", "query": {"text": "dune"}});
    let r = send_json(reqwest::Method::POST, url.clone(), body).await;
    assert!(r.status().is_success(), "{}", r.status());
    let saved: Vec<SavedSearch> = get(&base, "/api/v1/saved-searches")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        (saved[0].name.as_str(), saved[0].query.text.as_str()),
        ("dune", "dune")
    );
    let one = format!("{url}/{}", saved[0].id);
    let r = send_json(reqwest::Method::DELETE, one.clone(), json!({})).await;
    assert!(r.status().is_success(), "{}", r.status());
    assert_eq!(
        get(&base, &one[base.len()..]).await.status(),
        StatusCode::NOT_FOUND
    );
    assert!(s.list_saved_searches().await.unwrap().is_empty());
}

/// The status page of a server with crawl workers: the seed checks each worker holds and the
/// counts of the probe queue are read from the store. `waiting` and `remaining` are what the
/// queue holds.
#[tokio::test]
async fn the_status_page_counts_what_workers_hold_and_the_probe_queue() {
    use magnetar_server::db::jobs::Jobs;
    use magnetar_server::db::liveness::{Checker, claim};
    use magnetar_server::db::probes::queue::{Filler, lease};
    use magnetar_server::fleet::{Fleet, FleetConfig, parse_tokens};
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let pool = &s.pools().crawl;
    for n in 1..=3 {
        dht_torrent(pool, n, "Film", db_probes::FILE).await;
    }
    let jobs = Jobs::new(pool.clone(), tokio::sync::watch::channel(false).1);
    let filler = Filler::new(pool.clone(), jobs);
    let config = FleetConfig {
        tokens: parse_tokens("eee:worker-token-0123456789abcdef", Some(TOKEN)).unwrap(),
        ..Default::default()
    };
    let fleet = Fleet::new(config, None).with_probe_filler(filler.clone());
    let state = AppState::new(Arc::new(s.clone()), TOKEN).with_fleet(Arc::new(fleet));
    let base = spawn_state(state).await;
    let stats =
        async || -> StatsResponse { get(&base, "/api/v1/stats").await.json().await.unwrap() };

    // Nobody asked for a lease yet: nothing was queued.
    let b = stats().await.probe_backfill.unwrap();
    assert_eq!(
        (b.remaining, b.probed, b.filling, b.filled_at),
        (0, 0, false, None)
    );
    assert_eq!(stats().await.workers[0].leases_held, 0);

    let ttl = Duration::from_secs(600);
    sqlx::query("UPDATE liveness SET due_at = now() - interval '1 second'")
        .execute(pool)
        .await
        .unwrap();
    let eee = Checker {
        name: "eee",
        dht: true,
    };
    assert_eq!(claim(pool, eee, 2, ttl).await.unwrap().len(), 2);
    assert_eq!(stats().await.workers[0].leases_held, 0, "kept for 30 s");

    assert!(filler.asked().await.unwrap());
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while filler.filling() {
        assert!(std::time::Instant::now() < end, "still filling");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(lease(pool, "eee", 1, ttl).await.unwrap().items.len(), 1);

    // The counts of the queue are kept for a minute: a server that starts now reads them.
    let fleet = Fleet::new(
        FleetConfig {
            tokens: parse_tokens("eee:worker-token-0123456789abcdef", Some(TOKEN)).unwrap(),
            ..Default::default()
        },
        None,
    );
    let state = AppState::new(Arc::new(s.clone()), TOKEN).with_fleet(Arc::new(fleet));
    let base = spawn_state(state).await;
    let stats: StatsResponse = get(&base, "/api/v1/stats").await.json().await.unwrap();
    let w = &stats.workers[0];
    assert_eq!((w.name.as_str(), w.leases_held), ("eee", 2));
    let b = stats.probe_backfill.unwrap();
    assert_eq!((b.waiting, b.leased, b.retrying, b.remaining), (2, 1, 0, 3));
    assert!(!b.filling && b.filled_at.is_some());
}
