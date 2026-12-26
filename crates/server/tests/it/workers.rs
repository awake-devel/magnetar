//! Crawl workers (D96–D100, docs/WORKERS.md) over HTTP on a test database: auth, seed-check
//! leases, verification of uploads, server-side classification and blocklist, hash-only block
//! reports, version skew, outages, and two in-process workers sharing seed checks and a fake DHT.
//! Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED). Blocklist terms are the test placeholders
//! (`zorblax` hard, `wibblewob` context; common::TEST_BLOCKLIST_EXTRA).

use crate::common;

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::response::IntoResponse;
use common::fixtures::{hash, listing};
use common::fleet::*;
use common::*;
use magnetar_core::dht::{Dht, EngineConfig};
use magnetar_core::ingest::IngestOutcome;
use magnetar_core::liveness::LivenessConfig;
use magnetar_core::model::Rejection;
use magnetar_core::store::Store;
use magnetar_server::fleet::proto::*;
use magnetar_server::worker;
use magnetar_server::worker::client::Client;
use magnetar_server::{AppState, PgStore};
use serde_json::{Value as J, json};
use sqlx::PgPool;

async fn post(base: &str, path: &str, token: &str, api: Option<&str>, body: J) -> (u16, J) {
    let mut rb = http()
        .post(format!("{base}{path}"))
        .bearer_auth(token)
        .json(&body);
    if let Some(v) = api {
        rb = rb.header(API_HEADER, v);
    }
    let r = rb.send().await.unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(J::Null))
}

async fn get(base: &str, path: &str, token: &str) -> u16 {
    http()
        .get(format!("{base}{path}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn put_torrents(s: &PgStore, n: u64, tracker: &str) {
    for i in 1..=n {
        let mut t = torrent(
            i,
            1,
            NOW - 3600 - i as i64,
            0x1000 + i,
            &format!("torrent {i}"),
        );
        t.p.trackers = vec![tracker.to_string()];
        listing(&s.pools().crawl, t).await;
    }
}

const DICTS: &str = "SELECT count(*) FROM torrents WHERE infohash = $1 AND fetched_at IS NOT NULL";
const BLOCKED: &str = "SELECT count(*) FROM blocked_infohashes WHERE infohash = $1";

/// `(status, attempts, last_error)` of a hash in `dht_seen`.
async fn seen_row(pool: &PgPool, h: [u8; 20]) -> (i16, i16, Option<String>) {
    sqlx::query_as("SELECT status, attempts, last_error FROM dht_seen WHERE infohash = $1")
        .bind(h.as_slice())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(origin, rule_version)` of a blocked hash.
async fn origin(pool: &PgPool, h: [u8; 20]) -> (String, i16) {
    sqlx::query_as("SELECT origin, rule_version FROM blocked_infohashes WHERE infohash = $1")
        .bind(h.as_slice())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// infohash (hex) → category of every torrent that has its dict.
async fn categories(pool: &PgPool) -> HashMap<String, String> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT encode(infohash, 'hex'), category FROM torrents WHERE fetched_at IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

#[tokio::test]
async fn tokens_are_separated_and_versions_checked() {
    let Some(db) = test_db().await else { return };
    let store = db.serve_store().await;
    let (base, _) = spawn(&store, 900).await;
    let v = Some("1");
    // The phone token cannot push anything.
    for path in [
        HELLO,
        LEASE,
        LIVENESS_RESULTS,
        TRIAGE,
        DHT_RESULTS,
        HEARTBEAT,
    ] {
        let (s, j) = post(&base, path, TOKEN, v, json!({})).await;
        assert_eq!(
            (s, j["error"].as_str()),
            (401, Some("unauthorized")),
            "{path}"
        );
    }
    // A worker token reads and administers nothing.
    for path in [
        "/api/v1/stats",
        "/api/v1/search?q=x",
        "/api/v1/settings/trust",
        "/api/v1/relays",
        "/api/v1/saved-searches",
        "/api/v1/downloads",
    ] {
        assert_eq!(get(&base, path, W1).await, 401, "{path}");
    }
    let r = http()
        .put(format!("{base}/api/v1/settings/trust"))
        .bearer_auth(W1)
        .json(&json!({"root": null, "threshold": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 401);
    let (s, _) = post(&base, "/api/v1/events/batch", W1, v, json!({"events": []})).await;
    assert_eq!(s, 401);
    // Unknown token, missing or other worker API.
    assert_eq!(post(&base, HELLO, "nope", v, json!({})).await.0, 401);
    let (s, j) = post(&base, HELLO, W1, None, json!({})).await;
    assert_eq!((s, j["error"].as_str()), (409, Some("worker_api_mismatch")));
    let (s, j) = post(&base, HELLO, W1, Some("2"), json!({})).await;
    assert_eq!(s, 409);
    let msg = j["message"].as_str().unwrap();
    assert!(
        msg.contains("worker API 1") && msg.contains("speaks 2"),
        "{msg}"
    );
    // The right token and version.
    let (s, j) = post(&base, HELLO, W2, v, json!({"version": "x"})).await;
    assert_eq!((s, j["name"].as_str()), (200, Some("w2")));
    assert_eq!(j["worker_api"], 1);
    // /health lists the feature; stats (API token) list both workers.
    let h: J = http()
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        h["features"]
            .as_array()
            .unwrap()
            .contains(&json!("workers"))
    );
    let st: J = http()
        .get(format!("{base}/api/v1/stats"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let w = st["workers"].as_array().unwrap();
    assert_eq!(w.len(), 2);
    assert_eq!(
        (w[0]["name"].as_str(), w[0]["connected"].as_bool()),
        (Some("w1"), Some(false))
    );
    assert_eq!(
        (w[1]["name"].as_str(), w[1]["connected"].as_bool()),
        (Some("w2"), Some(true))
    );

    // A server without worker tokens says so.
    let state = AppState::new(Arc::new(store.clone()), TOKEN);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, magnetar_server::router(state))
            .await
            .unwrap()
    });
    let (s, j) = post(&format!("http://{a}"), HELLO, W1, v, json!({})).await;
    assert_eq!((s, j["error"].as_str()), (403, Some("workers_disabled")));
}

/// D111: hello/heartbeat text is stored and served without control characters and cut to
/// MAX_WORKER_LABEL, port lists to MAX_WORKER_PORTS, and the small calls refuse large bodies.
#[tokio::test]
async fn worker_hello_and_heartbeat_are_bounded() {
    use magnetar_server::fleet::{MAX_WORKER_LABEL, MAX_WORKER_PORTS, SMALL_BODY_LIMIT};
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let (base, _) = spawn(&s, 900).await;
    let v = Some("1");
    let forged = format!(
        "0.3.1\n2026-11-01T00:00:00Z INFO forged\x1b[31m{}",
        "v".repeat(500)
    );
    let ports: Vec<u16> = (0..1000).collect();
    let (s, _) = post(
        &base,
        HELLO,
        W1,
        v,
        json!({"version": forged, "arch": "a\r\nb".repeat(100), "dht": "polite\n", "dht_ports": ports}),
    )
    .await;
    assert_eq!(s, 200);
    let (s, _) = post(
        &base,
        HEARTBEAT,
        W1,
        v,
        json!({"uptime_secs": 1, "dht": {"mode": "x\n".repeat(100), "ports": ports}}),
    )
    .await;
    assert_eq!(s, 204);
    let st: J = http()
        .get(format!("{base}/api/v1/stats"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let w = &st["workers"][0];
    assert_eq!(w["name"], "w1");
    for text in [&w["version"], &w["arch"], &w["dht"]["mode"]] {
        let text = text.as_str().unwrap();
        assert!(text.chars().count() <= MAX_WORKER_LABEL, "{text}");
        assert!(!text.chars().any(char::is_control), "{text:?}");
    }
    assert!(
        w["version"]
            .as_str()
            .unwrap()
            .starts_with("0.3.12026-11-01")
    );
    assert_eq!(
        w["dht"]["ports"].as_array().unwrap().len(),
        MAX_WORKER_PORTS
    );
    // A hello body above the small limit is refused (the 32 MiB limit is for uploads).
    let (s, _) = post(
        &base,
        HELLO,
        W1,
        v,
        json!({"version": "x".repeat(SMALL_BODY_LIMIT)}),
    )
    .await;
    assert_eq!(s, 413);
}

#[tokio::test]
async fn worker_refuses_an_incompatible_or_old_server() {
    use axum::routing::post as p;
    let app = axum::Router::new()
        .route(
            "/api/v1/worker/hello",
            p(|| async {
                (
                    axum::http::StatusCode::CONFLICT,
                    axum::Json(json!({"error": "worker_api_mismatch", "message": "server speaks worker API 9"})),
                )
            }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let old = axum::Router::new();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a2 = l2.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l2, old).await.unwrap() });
    for (url, want) in [
        (
            format!("http://{a}"),
            "incompatible server: server speaks worker API 9",
        ),
        (format!("http://{a2}"), "has no worker API"),
    ] {
        let (_tx, stop) = tokio::sync::watch::channel(false);
        let err = worker::run(
            opts(&url, W1, None, Some(LivenessConfig::default())),
            stop,
            None,
            |_| {},
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains(want), "{err}");
    }
}

/// D146: the server's worker table lives in memory, so a restarted server has no hello for a
/// worker that kept running; its heartbeat answer asks for one, and stops asking once it came.
#[tokio::test]
async fn heartbeat_asks_for_a_forgotten_hello() {
    let Some(db) = test_db().await else { return };
    let s = db.serve_store().await;
    let (base, _) = spawn(&s, 900).await;
    let v = Some("1");
    let (s, j) = post(&base, HEARTBEAT, W1, v, json!({"uptime_secs": 5})).await;
    assert_eq!((s, j["hello_needed"].as_bool()), (200, Some(true)));
    let (s, _) = post(&base, HELLO, W1, v, json!({"version": "0.3.2"})).await;
    assert_eq!(s, 200);
    let (s, _) = post(&base, HEARTBEAT, W1, v, json!({"uptime_secs": 6})).await;
    assert_eq!(s, 204, "known again");
}

/// D146: a worker says hello again when a heartbeat answer asks for it (a server that
/// restarted between two heartbeats, so no heartbeat failed), and only until one got through.
#[tokio::test]
async fn worker_says_hello_again_when_asked() {
    use axum::routing::post as p;
    let hellos = Arc::new(AtomicUsize::new(0));
    let (h1, h2) = (hellos.clone(), hellos.clone());
    let app = axum::Router::new()
        .route(
            HELLO,
            p(move || {
                let h = h1.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    axum::Json(HelloResponse {
                        name: "w1".into(),
                        server_version: "test".into(),
                        worker_api: WORKER_API,
                        lease_secs: 900,
                        max_lease: 10,
                        max_triage: 10,
                        max_results: 10,
                        max_body: 1 << 20,
                        metadata_max: 1 << 20,
                    })
                }
            }),
        )
        .route(
            HEARTBEAT,
            p(move || {
                let h = h2.clone();
                async move {
                    // The first hello is the start-up one; the server "restarts" after it.
                    if h.load(Ordering::SeqCst) < 2 {
                        axum::Json(json!({"hello_needed": true})).into_response()
                    } else {
                        axum::http::StatusCode::NO_CONTENT.into_response()
                    }
                }
            }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let (_tx, stop) = tokio::sync::watch::channel(false);
    let r = worker::run(
        opts(&format!("http://{a}"), W1, None, None),
        stop,
        Some(Duration::from_millis(4500)),
        |_| {},
    )
    .await
    .unwrap();
    assert!(r.error.is_none(), "{:?}", r.error);
    assert!(r.heartbeats >= 3, "{}", r.heartbeats);
    assert_eq!(
        hellos.load(Ordering::SeqCst),
        2,
        "start-up hello, then one more"
    );
}

#[tokio::test]
async fn uploads_are_verified_classified_and_screened_by_the_server() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let pool = db.pool();
    let (base, _) = spawn(s, 900).await;
    let c1 = Client::new(&base, W1).unwrap();
    let c2 = Client::new(&base, W2).unwrap();

    // Dedup across workers: the second one is told to fetch nothing.
    let plain = info("Some.Film.2024.1080p", "0");
    let h = sha1(&plain);
    triage_one(&c1, h).await;
    let r: TriageResponse = c2
        .post(
            TRIAGE,
            &TriageRequest {
                items: vec![TriageItem {
                    h: hex::encode(h),
                    via: "announce".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(r.fetch.is_empty(), "already leased to w1");

    // A forged dict (another torrent's bytes under this hash) is refused, nothing stored.
    let other = info("Other.Film.2024.1080p", "0");
    let a = upload(&c1, vec![meta(h, &other)]).await;
    assert_eq!((a.rejected, a.stored), (1, 0));
    assert_eq!(count(pool, DICTS, h).await, 0);
    assert_eq!(count(pool, DICTS, sha1(&other)).await, 0);
    assert_eq!(seen_row(pool, h).await.0, 0, "still queued (leased)");
    // Bad base64 / bad hash: refused.
    let a = upload(
        &c1,
        vec![
            DhtResult {
                outcome: DhtOutcome::Metadata { raw: "@@@".into() },
                ..meta(h, &plain)
            },
            DhtResult {
                sighted: "xyz".into(),
                ..meta(h, &plain)
            },
        ],
    )
    .await;
    assert_eq!(a.rejected, 2);
    // The real dict is stored.
    let a = upload(&c1, vec![meta(h, &plain)]).await;
    assert_eq!((a.stored, a.rejected), (1, 0));

    // Adult classification is the server's: the wire has no category, an extra field claiming
    // one is ignored.
    let adult = info("Studio.XXX.Scene.2024.1080p", "0");
    let ha = sha1(&adult);
    triage_one(&c2, ha).await;
    let mut item = serde_json::to_value(meta(ha, &adult)).unwrap();
    item["category"] = json!("video");
    item["adult"] = json!(false);
    let (code, j) = post(&base, DHT_RESULTS, W2, Some("1"), json!({"items": [item]})).await;
    assert_eq!((code, j["stored"].as_u64()), (200, Some(1)));
    assert_eq!(categories(pool).await[&hex::encode(ha)], "porn");

    // A worker that did not screen (old or broken): the server's blocklist stops it.
    let bad = info("Plain.Show.2024.720p", "zorblax");
    let hb = sha1(&bad);
    triage_one(&c1, hb).await;
    let a = upload(&c1, vec![meta(hb, &bad)]).await;
    assert_eq!((a.stored, a.blocked), (0, 1));
    assert_eq!(count(pool, DICTS, hb).await, 0);
    assert_eq!(count(pool, BLOCKED, hb).await, 1);

    // Hash-only block reports: applied for a hash the server handed out, ignored otherwise
    // (here a Nostr torrent's hash, never triaged): a worker cannot block the index.
    let hr = [0x42u8; 20];
    triage_one(&c2, hr).await;
    let listed = torrent(900, 1, NOW, 0x900, "a nostr torrent");
    listing(pool, listed).await;
    let blocked = |h: &str| DhtResult {
        sighted: h.into(),
        via: "sample".into(),
        peers_seen: 1,
        outcome: DhtOutcome::Blocked {
            v1: None,
            tier: "hard".into(),
            rule_version: 1,
        },
        probe: None,
    };
    let a = upload(&c2, vec![blocked(&hex::encode(hr)), blocked(&ih(0x900))]).await;
    assert_eq!((a.blocked, a.ignored), (1, 1));
    assert_eq!(count(pool, BLOCKED, hr).await, 1);
    assert_eq!(count(pool, BLOCKED, hash(0x900).0).await, 0);
    let seen = "SELECT count(*) FROM dht_seen WHERE infohash = $1";
    assert_eq!(count(pool, seen, hr).await, 0);

    // Failures back off like the server's own (attempt 1 → 1 h), only for queued hashes.
    let hf = [0x43u8; 20];
    triage_one(&c2, hf).await;
    let fail = DhtResult {
        sighted: hex::encode(hf),
        via: "sample".into(),
        peers_seen: 0,
        outcome: DhtOutcome::Failed {
            code: "no_peers".into(),
        },
        probe: None,
    };
    let a = upload(
        &c2,
        vec![
            fail.clone(),
            DhtResult {
                outcome: DhtOutcome::Failed {
                    code: "bogus".into(),
                },
                sighted: hex::encode([0x44u8; 20]),
                ..fail.clone()
            },
        ],
    )
    .await;
    assert_eq!((a.applied, a.ignored), (1, 1));
    let (st, attempts, err) = seen_row(pool, hf).await;
    assert_eq!((st, attempts, err.as_deref()), (2, 1, Some("no_peers")));
    let a = upload(&c2, vec![fail]).await;
    assert_eq!(a.ignored, 1, "no longer queued");

    // Stats count what the server accepted.
    let st: J = http()
        .get(format!("{base}/api/v1/stats"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let w = &st["workers"];
    assert_eq!(w[0]["metadata_total"], 2, "{w}");
    assert_eq!(w[0]["rejected_total"], 3, "{w}");
    assert_eq!(w[1]["blocked_total"], 1, "{w}");
    assert_eq!(w[1]["stored_total"], 1, "{w}");
}

/// D113: a worker's dicts and status reports apply only to hashes it holds (queued for it by
/// its own triage). Another worker's hash, a hash nobody triaged, or one the server's retry
/// loop took back are ignored; a block report blocks only the sighted hash, never a claimed v1.
#[tokio::test]
async fn uploads_apply_only_to_hashes_the_worker_holds() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let pool = db.pool();
    let (base, _) = spawn(s, 900).await;
    let c1 = Client::new(&base, W1).unwrap();
    let c2 = Client::new(&base, W2).unwrap();
    let stored = |h| count(pool, DICTS, h);
    let blocked_n = |h| count(pool, BLOCKED, h);
    let status = |h| async move { seen_row(pool, h).await.0 };
    let report = |h: [u8; 20], outcome: DhtOutcome| DhtResult {
        sighted: hex::encode(h),
        via: "sample".into(),
        peers_seen: 1,
        outcome,
        probe: None,
    };

    // h is w1's: w2 can neither store its dict nor finalise it.
    let plain = info("Held.Film.2024.1080p", "0");
    let h = sha1(&plain);
    triage_one(&c1, h).await;
    let a = upload(&c2, vec![meta(h, &plain)]).await;
    assert_eq!((a.stored, a.ignored), (0, 1), "not w2's hash");
    assert_eq!(stored(h).await, 0);
    for o in [
        DhtOutcome::Private,
        DhtOutcome::Failed {
            code: "no_peers".into(),
        },
        DhtOutcome::Blocked {
            v1: None,
            tier: "hard".into(),
            rule_version: 1,
        },
    ] {
        let a = upload(&c2, vec![report(h, o)]).await;
        assert_eq!((a.applied, a.blocked, a.ignored), (0, 0, 1));
    }
    assert_eq!(status(h).await, 0, "still queued for w1");
    assert_eq!(blocked_n(h).await, 0);

    // A self-made dict under a hash nobody triaged: ignored, not injected.
    let forged = info("Injected.Film.2024.1080p", "0");
    let hx = sha1(&forged);
    let a = upload(&c2, vec![meta(hx, &forged)]).await;
    assert_eq!((a.stored, a.ignored), (0, 1));
    assert_eq!(stored(hx).await, 0);

    // A block report for a hash w2 holds blocks that hash only (origin worker), not the
    // claimed hybrid v1.
    let hs = [0x51u8; 20];
    let victim = [0x52u8; 20];
    triage_one(&c2, hs).await;
    let a = upload(
        &c2,
        vec![report(
            hs,
            DhtOutcome::Blocked {
                v1: Some(hex::encode(victim)),
                tier: "hard".into(),
                rule_version: 1,
            },
        )],
    )
    .await;
    assert_eq!(a.blocked, 1);
    assert_eq!(origin(pool, hs).await.0, "worker");
    assert_eq!(blocked_n(victim).await, 0, "claimed v1 not blocked");

    // The holder itself is accepted.
    let a = upload(&c1, vec![meta(h, &plain)]).await;
    assert_eq!((a.stored, a.ignored), (1, 0));

    // A queued row with no holder is not the worker's.
    let late = info("Late.Film.2024.1080p", "0");
    let hl = sha1(&late);
    triage_one(&c1, hl).await;
    let n = sqlx::query("UPDATE dht_seen SET holder = NULL WHERE infohash = $1")
        .bind(hl.as_slice())
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(n, 1);
    let a = upload(&c1, vec![meta(hl, &late)]).await;
    assert_eq!((a.stored, a.ignored), (0, 1), "no longer held by w1");
}

/// D113, what a worker token can still do and what bounds it: a worker chooses what it triages,
/// so it can queue hashes of dicts it made and upload them. Each new hash costs it one unit of
/// its hourly cap (`MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR`), re-queued rows do not, and every row
/// it got stored records it in `supplied_by`, so they can be removed after a token leak.
#[tokio::test]
async fn self_triaged_dicts_are_capped_and_traced_to_their_worker() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let pool = db.pool();
    let (base, _) = spawn_cap(s, 900, 3).await;
    let c1 = Client::new(&base, W1).unwrap();
    let c2 = Client::new(&base, W2).unwrap();
    let dicts: Vec<Vec<u8>> = (0..5)
        .map(|i| info(&format!("Self.Made.{i}.2024.1080p"), "0"))
        .collect();
    let hs: Vec<[u8; 20]> = dicts.iter().map(|d| sha1(d)).collect();
    let r = triage_many(&c2, &hs, "sample").await;
    assert_eq!((r.fetch.len(), r.capped), (3, 2), "3 new hashes an hour");
    let r = triage_many(&c2, &hs, "sample").await;
    assert_eq!((r.fetch.len(), r.capped), (0, 2), "budget spent");
    // The cap is per worker.
    let r = triage_many(&c1, &hs[3..], "sample").await;
    assert_eq!((r.fetch.len(), r.capped), (2, 0));
    // The self-made dicts are stored (the server cannot tell them from real ones), each
    // recording the worker that supplied it.
    let items: Vec<DhtResult> = (0..3).map(|i| meta(hs[i], &dicts[i])).collect();
    let a = upload(&c2, items).await;
    assert_eq!(a.stored, 3);
    let a = upload(&c1, vec![meta(hs[3], &dicts[3])]).await;
    assert_eq!(a.stored, 1);
    let by: Vec<(Vec<u8>, Option<String>)> =
        sqlx::query_as("SELECT infohash, supplied_by FROM torrents ORDER BY infohash")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(by.len(), 4);
    for (h, w) in &by {
        let want = if h[..] == hs[3] { "w1" } else { "w2" };
        assert_eq!(w.as_deref(), Some(want), "{h:?}");
    }
}

/// D113: a block on a worker's word only (origin `worker`) keeps the DHT from fetching the hash
/// but does not stop a Nostr event for it: a worker could otherwise triage any hash first and
/// block it. A block by the server's own screen then takes the row over (origin `nostr`).
#[tokio::test]
async fn worker_blocks_do_not_stop_nostr_ingest() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let pool = db.pool();
    let (base, _) = spawn(s, 900).await;
    let c2 = Client::new(&base, W2).unwrap();
    let victim = ih(0x777);
    let v: [u8; 20] = hex::decode(&victim).unwrap().try_into().unwrap();
    triage_one(&c2, v).await;
    let a = upload(
        &c2,
        vec![DhtResult {
            sighted: victim.clone(),
            via: "sample".into(),
            peers_seen: 1,
            outcome: DhtOutcome::Blocked {
                v1: None,
                tier: "hard".into(),
                rule_version: 1,
            },
            probe: None,
        }],
    )
    .await;
    assert_eq!(a.blocked, 1);
    // The DHT side honours it: nobody is handed the hash again.
    let r = triage_many(&c2, &[v], "announce").await;
    assert_eq!((r.fetch.len(), r.blocked), (0, 1));
    // Nostr does not.
    let k = nostr::prelude::Keys::generate();
    let release = |title: &str| {
        let tags = vec![
            vec!["title".to_string(), title.to_string()],
            vec!["x".to_string(), victim.clone()],
        ];
        signed(&k, 2003, tags, "")
    };
    let now = magnetar_core::now();
    let ingest = async |ev| s.ingest_page(&[ev], now).await.unwrap()[0];
    assert_eq!(
        ingest(release("a nostr torrent")).await,
        IngestOutcome::Inserted
    );
    // The server's own block replaces the worker's word, and then holds for Nostr too.
    let refused = IngestOutcome::Rejected(Rejection::Blocked);
    assert_eq!(ingest(release("a zorblax torrent")).await, refused);
    assert_eq!(origin(pool, v).await.0, "nostr");
    assert_eq!(ingest(release("a harmless torrent")).await, refused);
}

/// D113: within one upload, each hash counts once, for its first item that decodes and
/// verifies: a malformed or forged copy does not shadow a good one after it.
#[tokio::test]
async fn a_bad_copy_does_not_shadow_a_good_one() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let (base, _) = spawn(s, 900).await;
    let c1 = Client::new(&base, W1).unwrap();
    let plain = info("Twice.Film.2024.1080p", "0");
    let h = sha1(&plain);
    triage_one(&c1, h).await;
    let other = info("Other.Bytes.2024.1080p", "0");
    let a = upload(
        &c1,
        vec![
            DhtResult {
                outcome: DhtOutcome::Metadata { raw: "@@@".into() },
                ..meta(h, &plain)
            },
            meta(h, &other),
            DhtResult {
                outcome: DhtOutcome::Failed {
                    code: "bogus".into(),
                },
                ..meta(h, &plain)
            },
            meta(h, &plain),
            meta(h, &plain),
        ],
    )
    .await;
    assert_eq!((a.stored, a.rejected, a.ignored), (1, 3, 1));
    // A valid status first wins over a later dict (which is then not even verified).
    let late = info("Status.First.2024.1080p", "0");
    let hl = sha1(&late);
    triage_one(&c1, hl).await;
    let a = upload(
        &c1,
        vec![
            DhtResult {
                outcome: DhtOutcome::Failed {
                    code: "no_peers".into(),
                },
                ..meta(hl, &late)
            },
            meta(hl, &late),
        ],
    )
    .await;
    assert_eq!((a.applied, a.stored, a.ignored), (1, 0, 1));
}

/// Two in-process workers share the seed checks and crawl the same fake DHT: every torrent is
/// fetched once, the blocklisted one reaches the server as a hash only, the adult one is
/// classified by the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_share_seed_checks_and_the_dht() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let pool = db.pool();
    let (tracker, scraped) = fake_tracker(|_| 5).await;
    put_torrents(s, 40, &tracker).await;
    let (base, bodies) = spawn(s, 900).await;

    let mut net = Vec::new();
    let mut boot = Vec::new();
    for i in 0..6u8 {
        let ip = Ipv4Addr::new(127, 0, 39, 10 + i);
        let (d, _rx) = Dht::start(fake_cfg(ip, boot.clone())).await.unwrap();
        let a = SocketAddrV4::new(ip, d.local_ports()[0]);
        if boot.len() < 2 {
            boot.push(a);
        }
        net.push((d, a));
    }
    let mut dicts = HashMap::new();
    for k in 0..10 {
        let raw = info(&format!("Fleet.Torrent.{k}.2024.720p"), "0");
        dicts.insert(sha1(&raw), raw);
    }
    let blocked = info("Fleet.Show.Zorblax.2024.720p", "0");
    let hb = sha1(&blocked);
    dicts.insert(hb, blocked);
    let adult = info("Studio.XXX.Fleet.Scene.2024.1080p", "0");
    let ha = sha1(&adult);
    dicts.insert(ha, adult);
    let hashes: Vec<[u8; 20]> = dicts.keys().copied().collect();
    let seeder_ip = Ipv4Addr::new(127, 0, 40, 1);
    let port = seeder(seeder_ip, dicts).await;
    let (client, _crx) = Dht::start(fake_cfg(seeder_ip, vec![net[0].1]))
        .await
        .unwrap();
    for (k, h) in hashes.iter().enumerate() {
        announce(&client, net[k % net.len()].1, *h, port).await;
    }

    let lcfg = LivenessConfig {
        use_dht: false,
        tracker_rps: 100.0,
        tracker_timeout: Duration::from_millis(300),
        // The fake tracker lives on 127.0.0.1 (D112 test seam).
        addr_policy: magnetar_core::liveness::AddrPolicy::loopback_for_tests(),
        ..Default::default()
    };
    let (_tx, stop) = tokio::sync::watch::channel(false);
    let o1 = opts(&base, W1, Some(worker_dht(vec![0])), Some(lcfg.clone()));
    let o2 = opts(&base, W2, Some(worker_dht(vec![0])), Some(lcfg));
    let (d1, d2) = (o1.state_dir.clone(), o2.state_dir.clone());
    let budget = Some(Duration::from_secs(12));
    let boot0 = net[0].1;
    let r1 = tokio::spawn(worker::run(
        o1,
        stop.clone(),
        budget,
        tweak(Ipv4Addr::new(127, 0, 41, 1), boot0),
    ));
    let r2 = tokio::spawn(worker::run(
        o2,
        stop,
        budget,
        tweak(Ipv4Addr::new(127, 0, 42, 1), boot0),
    ));
    let (r1, r2) = (r1.await.unwrap().unwrap(), r2.await.unwrap().unwrap());
    client.shutdown().await;
    let rep = serde_json::to_string(&(&r1, &r2)).unwrap();
    eprintln!("{rep}");
    assert!(r1.error.is_none() && r2.error.is_none(), "{rep}");

    // Seed checks: all 40 done between the two, each written as the server's own.
    let l1 = r1.liveness.as_ref().unwrap();
    let l2 = r2.liveness.as_ref().unwrap();
    assert_eq!(l1.accepted + l2.accepted, 40, "{rep}");
    assert_eq!(l1.ignored + l2.ignored, 0);
    assert!(
        l1.accepted > 0 && l2.accepted > 0,
        "both took a share: {rep}"
    );
    let checked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM liveness WHERE seeders = 5 AND checked_at IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(checked, 40);
    assert!(scraped.load(Ordering::SeqCst) >= 40);

    // DHT: every torrent fetched once across both workers.
    let mut uploads: HashMap<String, usize> = HashMap::new();
    for (path, body) in bodies.lock().unwrap().iter() {
        if path != DHT_RESULTS {
            continue;
        }
        let up: DhtResults = serde_json::from_slice(body).unwrap();
        for it in up.items {
            assert!(
                it.probe.is_none(),
                "MAGNETAR_PROBE off: no header probe (D117)"
            );
            if let DhtOutcome::Metadata { raw } = &it.outcome {
                *uploads.entry(it.sighted.clone()).or_default() += 1;
                let raw = data_encoding::BASE64.decode(raw.as_bytes()).unwrap();
                let text = String::from_utf8_lossy(&raw).to_lowercase();
                assert!(
                    !text.contains("zorblax"),
                    "a blocklisted name left a worker"
                );
            }
            if it.sighted == hex::encode(hb) {
                assert!(
                    matches!(
                        it.outcome,
                        DhtOutcome::Blocked { .. } | DhtOutcome::Failed { .. }
                    ),
                    "the blocked torrent travels as a hash only"
                );
            }
        }
    }
    assert!(
        uploads.values().all(|n| *n == 1),
        "fetched twice: {uploads:?}"
    );
    let stored = categories(pool).await;
    assert!(stored.len() >= 9, "{} stored: {rep}", stored.len());
    assert!(!stored.contains_key(&hex::encode(hb)));
    let both = r1.dht.as_ref().unwrap().blocked_here + r2.dht.as_ref().unwrap().blocked_here;
    if both > 0 {
        let n = count(pool, BLOCKED, hb).await;
        assert_eq!(n, 1, "the server recorded the hash");
    }
    if let Some(c) = stored.get(&hex::encode(ha)) {
        assert_eq!(c, "porn", "classified by the server");
    }
    assert_eq!(
        stored.len() as u64,
        r1.dht.as_ref().unwrap().server_stored + r2.dht.as_ref().unwrap().server_stored
    );
    // Both crawled (each got a share of the fetches) and saved their DHT state.
    assert!(d1.join("dht.json").exists() && d2.join("dht.json").exists());
    assert!(d1.join("heartbeat").exists());
    let st: J = http()
        .get(format!("{base}/api/v1/stats"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let w = st["workers"].as_array().unwrap();
    assert!(
        w.iter()
            .all(|w| w["connected"] == true && w["dht"]["mode"] == "aggressive"),
        "{w:?}"
    );
    // The net ledger, the pauses and the cost counters reach /stats and the final report.
    for w in w {
        assert!(w["net"]["ledger"]["dests_300s"].is_u64(), "{w}");
        assert!(w["net"]["pauses"].is_u64() && w["net"]["paused"].is_null());
        assert!(w["dht"]["source"]["sent"].is_u64() && w["dht"]["connects"]["attempts"].is_u64());
    }
    assert!(r1.net.is_some() && r2.net.is_some());
    let (d1r, d2r) = (r1.dht.as_ref().unwrap(), r2.dht.as_ref().unwrap());
    let c = [d1r.fetch.connects, d2r.fetch.connects];
    assert!(c.iter().all(|c| c.attempts >= c.connected), "{c:?}");
    assert!(c[0].connected + c[1].connected > 0, "{c:?}");
    assert!(d1r.engine.source.sent + d2r.engine.source.sent > 0);
    let total: u64 = w
        .iter()
        .map(|w| w["liveness_results_total"].as_u64().unwrap())
        .sum();
    assert_eq!(total, 40);
    for d in [d1, d2] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// A main server without a database, for a worker's outages: hands every hash out once and
/// records the dicts it got.
#[derive(Default)]
struct FakeMain {
    leased: Mutex<std::collections::HashSet<String>>,
    dicts: Mutex<std::collections::HashSet<String>>,
    /// The worker's DHT port, from its heartbeat.
    dht_port: AtomicUsize,
    refuse_results: std::sync::atomic::AtomicBool,
}

impl FakeMain {
    /// Serve on `addr` from a runtime of its own: shutting that down closes every connection.
    fn serve(self: &Arc<Self>, addr: std::net::SocketAddr) -> tokio::runtime::Runtime {
        use axum::Json;
        use axum::http::StatusCode;
        use axum::routing::post as p;
        let (s1, s2, s3) = (self.clone(), self.clone(), self.clone());
        let app = axum::Router::new()
            .route(
                HELLO,
                p(|| async {
                    Json(HelloResponse {
                        name: "w1".into(),
                        server_version: "test".into(),
                        worker_api: WORKER_API,
                        lease_secs: 900,
                        max_lease: 10,
                        max_triage: 1000,
                        max_results: 10,
                        max_body: 1 << 20,
                        metadata_max: 1 << 20,
                    })
                }),
            )
            .route(
                HEARTBEAT,
                p(move |Json(h): Json<Heartbeat>| async move {
                    let port = h.dht.and_then(|d| d.ports.first().copied()).unwrap_or(0);
                    s1.dht_port.store(port.into(), Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }),
            )
            .route(
                TRIAGE,
                p(move |Json(r): Json<TriageRequest>| async move {
                    let mut leased = s2.leased.lock().unwrap();
                    let new = r.items.into_iter().map(|i| i.h);
                    let fetch = new.filter(|h| leased.insert(h.clone()) || r.retry);
                    Json(TriageResponse {
                        fetch: fetch.collect(),
                        ..Default::default()
                    })
                }),
            )
            .route(
                DHT_RESULTS,
                p(move |Json(r): Json<DhtResults>| async move {
                    if s3.refuse_results.load(Ordering::SeqCst) {
                        return Err(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    let mut dicts = s3.dicts.lock().unwrap();
                    for i in r.items {
                        if matches!(i.outcome, DhtOutcome::Metadata { .. }) {
                            dicts.insert(i.sighted);
                        }
                    }
                    Ok(Json(DhtAck::default()))
                }),
            );
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.spawn(async move {
            let l = tokio::net::TcpListener::bind(addr).await.unwrap();
            axum::serve(l, app).await.unwrap()
        });
        rt
    }

    async fn has(&self, n: usize) {
        for _ in 0..600 {
            if self.dicts.lock().unwrap().len() == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{} of {n} dicts arrived", self.dicts.lock().unwrap().len());
    }
}

/// `n` dicts on a loopback seeder that counts its connections, announced to a DHT node.
struct Swarm {
    hashes: Vec<[u8; 20]>,
    conns: Arc<AtomicUsize>,
    client: Dht,
    store: Dht,
    boot: SocketAddrV4,
}

impl Swarm {
    async fn new(net: u8, n: usize, pad: usize) -> Self {
        let ip = Ipv4Addr::new(127, 0, net, 1);
        let dicts: HashMap<[u8; 20], Vec<u8>> = (0..n)
            .map(|k| {
                let name = format!("Outage.Torrent.{k}.2024.720p");
                let raw = info(&name, &"0".repeat(pad));
                (sha1(&raw), raw)
            })
            .collect();
        let hashes: Vec<[u8; 20]> = dicts.keys().copied().collect();
        let behind = seeder(ip, dicts).await;
        let l = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let conns = Arc::new(AtomicUsize::new(0));
        let c = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut a, _)) = l.accept().await {
                c.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut b = tokio::net::TcpStream::connect((ip, behind)).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                });
            }
        });
        let at = Ipv4Addr::new(127, 0, net, 2);
        let (store, _rx) = Dht::start(fake_cfg(at, Vec::new())).await.unwrap();
        let boot = SocketAddrV4::new(at, store.local_ports()[0]);
        let (client, _rx) = Dht::start(fake_cfg(ip, vec![boot])).await.unwrap();
        for h in &hashes {
            announce(&client, boot, *h, port).await;
        }
        Self {
            hashes,
            conns,
            client,
            store,
            boot,
        }
    }

    /// Ask the worker's node for peers of `hashes`: that is how it hears about them.
    async fn mention(&self, node: SocketAddrV4, hashes: &[[u8; 20]]) {
        use magnetar_core::dht::krpc::Query;
        for h in hashes {
            let mut heard = false;
            for _ in 0..5 {
                let q = Query::GetPeers { info_hash: *h };
                heard = self.client.query(0, node, q).await.is_ok();
                if heard {
                    break;
                }
            }
            assert!(heard);
        }
    }

    /// The worker's engine: on `ip`, hearing only what [`Self::mention`] tells it.
    fn tweak(&self, ip: Ipv4Addr) -> impl FnOnce(&mut EngineConfig) + use<> {
        let t = tweak(ip, self.boot);
        move |c: &mut EngineConfig| {
            t(c);
            c.sample = false;
        }
    }

    async fn shutdown(self) {
        self.client.shutdown().await;
        self.store.shutdown().await;
    }
}

/// A free loopback port nobody listens on yet.
fn free_addr() -> std::net::SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

/// The server goes away for longer than three tries (a sleeping laptop, a redeploy): the worker
/// connects to no peer meanwhile, and once the server is back it goes on by itself with every
/// hash it heard about in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_outage_pauses_the_worker_and_loses_nothing() {
    let main = Arc::new(FakeMain::default());
    let addr = free_addr();
    let up = main.serve(addr);
    let swarm = Swarm::new(43, 12, 1).await;
    let ip = Ipv4Addr::new(127, 0, 44, 1);
    let (tx, stop) = tokio::sync::watch::channel(false);
    let o = opts(
        &format!("http://{addr}"),
        W1,
        Some(worker_dht(vec![0])),
        None,
    );
    let dir = o.state_dir.clone();
    let run = tokio::spawn(worker::run(o, stop, None, swarm.tweak(ip)));
    while main.dht_port.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let node = SocketAddrV4::new(ip, main.dht_port.load(Ordering::SeqCst) as u16);
    swarm.mention(node, &swarm.hashes[..4]).await;
    main.has(4).await;

    up.shutdown_background();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let before = swarm.conns.load(Ordering::SeqCst);
    swarm.mention(node, &swarm.hashes[4..]).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        swarm.conns.load(Ordering::SeqCst),
        before,
        "no fetch meanwhile"
    );
    assert_eq!(main.leased.lock().unwrap().len(), 4);

    let up = main.serve(addr);
    main.has(12).await;
    let _ = tx.send(true);
    let r = run.await.unwrap().unwrap();
    up.shutdown_background();
    swarm.shutdown().await;
    assert!(r.error.is_none(), "{:?}", r.error);
    let d = r.dht.unwrap();
    assert!(d.held_secs >= 5.0, "{}", d.held_secs);
    assert_eq!((d.triage_refused, d.triage_dropped), (0, 0));
    let _ = std::fs::remove_dir_all(dir);
}

/// Uploads that do not get through fill the upload buffer and no more: fetching stops, and
/// everything arrives once the server takes results again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_uploads_stop_the_fetches() {
    let main = Arc::new(FakeMain::default());
    main.refuse_results.store(true, Ordering::SeqCst);
    let addr = free_addr();
    let up = main.serve(addr);
    let swarm = Swarm::new(45, 12, 30_000).await;
    let ip = Ipv4Addr::new(127, 0, 46, 1);
    let (tx, stop) = tokio::sync::watch::channel(false);
    let mut dht = worker_dht(vec![0]);
    dht.fetch_concurrency = 2;
    let mut o = opts(&format!("http://{addr}"), W1, Some(dht), None);
    // One 40 KB dict fits, a second does not.
    o.upload_buffer = 64 << 10;
    let dir = o.state_dir.clone();
    let run = tokio::spawn(worker::run(o, stop, None, swarm.tweak(ip)));
    while main.dht_port.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let node = SocketAddrV4::new(ip, main.dht_port.load(Ordering::SeqCst) as u16);
    swarm.mention(node, &swarm.hashes).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let n = swarm.conns.load(Ordering::SeqCst);
    assert!(
        (1..=3).contains(&n),
        "one in the buffer, two at its door: {n}"
    );
    main.refuse_results.store(false, Ordering::SeqCst);
    main.has(12).await;
    let _ = tx.send(true);
    let r = run.await.unwrap().unwrap();
    up.shutdown_background();
    swarm.shutdown().await;
    assert!(r.error.is_none(), "{:?}", r.error);
    let _ = std::fs::remove_dir_all(dir);
}

/// Stage 3 (D53, D68, D69) on the path every dict now takes (D156: worker upload → fleet
/// ingest): the real `core::blocklist` screen with neutral placeholder terms (`zorblax` hard,
/// `wibblewob` context), the classifier deciding the context tier, at TRACE: blocked torrents
/// leave only hashes, stored ones carry their category, and no torrent name or path ever
/// appears in the server's logs or in the answer to the worker.
///
/// The capture covers every thread of this test's own runtime (workers and blocking pool)
/// rather than the whole process: all integration tests share one process (D78), and a
/// process-wide subscriber would also record the other tests' fixture names.
#[test]
fn ingest_blocklist_classifies_and_never_logs_names() {
    let cap = Capture::default();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(cap.clone())
        .with_ansi(false)
        .finish();
    // tracing-core takes a fast path while one dispatcher exists: callsite interest then
    // comes from the registering thread's default, which is none for a scoped dispatcher (and
    // for the other tests' threads), and every callsite would be disabled. A second live
    // dispatcher makes interest the union over all of them, checked per event.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let dispatch = tracing::Dispatch::new(sub);
    let on_start = dispatch.clone();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .on_thread_start(move || {
            // Kept for the thread's lifetime: the runtime's threads end with the runtime.
            std::mem::forget(tracing::dispatcher::set_default(&on_start));
        })
        .build()
        .unwrap();
    let _main = tracing::dispatcher::set_default(&dispatch);
    rt.block_on(ingest_blocklist_run(cap));
}

async fn ingest_blocklist_run(cap: Capture) {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let pool = db.pool();
    let (base, _) = spawn(s, 900).await;
    let c = Client::new(&base, W1).unwrap();
    // (name, padding path, expected: Some(category) stored, None blocked)
    let mut fixtures: Vec<(String, &str, Option<&str>)> = vec![
        ("Plain.Show.2024.720p".into(), "zorblax", None), // hard, in a padding path
        ("Studio.MILF.Scene.Wibblewob.1080p".into(), "0", None), // context, adult
        ("Studio.XXX.Clip.12.yo".into(), "0", None),      // age rule, adult
        (
            "Wibblewob.Documentary.2020.1080p".into(),
            "0",
            Some("video"),
        ), // context, not adult
        ("Studio.XXX.Scene.2024.1080p".into(), "0", Some("porn")),
        ("[Grp] Some Show - 05 (1080p)".into(), "0", Some("anime")),
    ];
    for k in 0..6 {
        fixtures.push((format!("Filler.Torrent.{k}.2024.720p"), "0", Some("video")));
    }
    let mut expect = HashMap::new();
    let mut items = Vec::new();
    for (name, pad, want) in &fixtures {
        let raw = info(name, pad);
        let h = sha1(&raw);
        expect.insert(hex::encode(h), *want);
        triage_one(&c, h).await;
        items.push(meta(h, &raw));
    }
    let ack = upload(&c, items).await;
    let answer = serde_json::to_string(&ack).unwrap();
    assert_eq!(
        (ack.stored, ack.blocked, ack.rejected, ack.ignored),
        (9, 3, 0, 0),
        "{answer}"
    );
    let stored = categories(pool).await;
    let blocked: Vec<String> =
        sqlx::query_scalar("SELECT encode(infohash, 'hex') FROM blocked_infohashes")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(blocked.len(), 3);
    for (h, want) in &expect {
        match want {
            Some(cat) => assert_eq!(stored.get(h).expect("stored"), cat),
            None => {
                assert!(!stored.contains_key(h));
                assert!(blocked.contains(h));
            }
        }
    }
    // Nothing named in the logs (this test's runtime, TRACE) or in the answer.
    let logs = String::from_utf8_lossy(&cap.0.lock().unwrap()).to_lowercase();
    assert!(
        logs.len() > 1000,
        "the capture saw the run ({} bytes)",
        logs.len()
    );
    assert!(
        logs.contains("/api/v1/worker/dht/"),
        "the capture saw the upload requests"
    );
    for needle in [
        "zorblax",
        "wibblewob",
        "studio",
        "plain.show",
        "filler",
        "some show",
        "documentary",
        ".mkv",
    ] {
        assert!(!logs.contains(needle), "{needle:?} logged");
        assert!(
            !answer.to_lowercase().contains(needle),
            "{needle:?} in the answer"
        );
    }
}
