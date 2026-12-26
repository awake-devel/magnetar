//! HTTP API + /relay WebSocket against an in-process server (needs MAGNETAR_TEST_DATABASE_URL).

use crate::common;

use std::time::Duration;

use common::fixtures::listing;
use common::*;
use futures::{SinkExt, StreamExt};
use magnetar_core::api::*;
use magnetar_core::ingest::IngestOutcome;
use magnetar_core::model::*;
use magnetar_core::query::SearchPage;
use magnetar_core::store::Store;
use magnetar_server::PgStore;
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn http() -> reqwest::Client {
    magnetar_core::http::client(Duration::from_secs(20)).unwrap()
}

async fn get(base: &str, path: &str) -> reqwest::Response {
    http()
        .get(format!("{base}{path}"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
}

/// A listing with its event, in the database only: no live subscriber hears of it.
async fn put(s: &PgStore, t: T) {
    listing(&s.pools().crawl, t).await;
}

/// A signed torrent event of `created_at`.
fn torrent_event(
    keys: &nostr::prelude::Keys,
    created_at: i64,
    infohash: u64,
    title: &str,
    hashtag: Option<&str>,
) -> RawEvent {
    use nostr::prelude::*;
    let mut tags = vec![
        vec!["title".into(), title.into()],
        vec!["x".into(), ih(infohash)],
    ];
    tags.extend(hashtag.map(|t| vec!["t".to_string(), t.to_string()]));
    let ev = EventBuilder::new(Kind::Torrent, "")
        .tags(
            tags.into_iter()
                .map(|t: Vec<String>| Tag::parse(t).unwrap()),
        )
        .custom_created_at(Timestamp::from(created_at as u64))
        .finalize(keys)
        .unwrap();
    RawEvent::from_json(&ev.as_json()).unwrap()
}

/// Store new events as a relay crawl does: live subscribers hear of them.
async fn publish(s: &PgStore, events: &[RawEvent]) {
    let out = s.ingest_page(events, magnetar_core::now()).await.unwrap();
    assert!(out.iter().all(|o| *o == IngestOutcome::Inserted), "{out:?}");
}

async fn error_code(resp: reqwest::Response) -> (StatusCode, String) {
    let status = resp.status();
    let body: ApiErrorBody = resp.json().await.unwrap();
    assert!(!body.message.is_empty());
    (status, body.error)
}

#[tokio::test]
async fn auth_required_everywhere_but_health() {
    let Some(db) = test_db().await else { return };
    let base = spawn_server(&db.store).await;
    let c = http();

    let h: Health = c
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h.status, "ok");
    assert!(h.db);
    assert_eq!(h.version, magnetar_core::VERSION);

    for path in [
        "/api/v1/stats",
        "/api/v1/search",
        "/api/v1/relays",
        "/relay",
        "/api/v1/downloads",
    ] {
        let r = c.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(
            error_code(r).await,
            (StatusCode::UNAUTHORIZED, "unauthorized".into()),
            "{path}"
        );
        let r = c
            .get(format!("{base}{path}"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    // ?token= is only honoured on /relay.
    let r = c
        .get(format!("{base}/api/v1/stats?token={TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = c
        .post(format!("{base}/api/v1/events/batch"))
        .json(&json!({"events": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    let st: StatsResponse = get(&base, "/api/v1/stats").await.json().await.unwrap();
    assert_eq!(st.store.torrents, 0);
    assert!(!st.crawler.running);
    // Lowercase scheme works too.
    let r = c
        .get(format!("{base}/api/v1/stats"))
        .header("authorization", format!("bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn search_offset_has_a_maximum() {
    // D110: every result up to offset + limit is kept while ranking, so the offset is capped.
    use magnetar_core::query::MAX_OFFSET;
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    put(s, torrent(1, 1, NOW - 10, 1, "Some.Title.2020")).await;
    let _ix = TestIndex::of(s).await;
    let base = spawn_server(s).await;

    let ok = get(
        &base,
        &format!("/api/v1/search?min_trust=0&offset={MAX_OFFSET}"),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
    let page: SearchPage = ok.json().await.unwrap();
    assert!(page.hits.is_empty());
    let deep = MAX_OFFSET + 1;
    assert_eq!(
        error_code(get(&base, &format!("/api/v1/search?offset={deep}")).await).await,
        (StatusCode::BAD_REQUEST, "invalid".to_string())
    );
    assert_eq!(
        error_code(get(&base, "/api/v1/search?offset=4000000000").await).await,
        (StatusCode::BAD_REQUEST, "invalid".to_string())
    );
    let r = http()
        .post(format!("{base}/api/v1/search"))
        .bearer_auth(TOKEN)
        .json(&json!({"text": "title", "offset": deep}))
        .send()
        .await
        .unwrap();
    assert_eq!(error_code(r).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn search_and_errors() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    put(
        s,
        torrent(1, 1, NOW - 10, 1, "Big.Buck.Bunny.2008.1080p")
            .cat(Category::Video)
            .size(10),
    )
    .await;
    put(
        s,
        torrent(2, 1, NOW - 5, 2, "Ubuntu 24.04").cat(Category::Application),
    )
    .await;
    let _ix = TestIndex::of(s).await;
    let base = spawn_server(s).await;

    let page: SearchPage = get(&base, "/api/v1/search?q=bunny+1080p&min_trust=0")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.hits[0].infohash, ih(1));
    let page: SearchPage = get(
        &base,
        "/api/v1/search?cat=application,audio&min_trust=0&sort=date&desc=true",
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(page.hits.len(), 1);
    assert_eq!(page.hits[0].title, "Ubuntu 24.04");
    // Default threshold 20 hides both (trust 0).
    let page: SearchPage = get(&base, "/api/v1/search").await.json().await.unwrap();
    assert_eq!(page.total, 0);

    let page: SearchPage = http()
        .post(format!("{base}/api/v1/search"))
        .bearer_auth(TOKEN)
        .json(&json!({"text": "ubuntu", "min_trust": 0}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.hits[0].title, "Ubuntu 24.04");

    assert_eq!(
        error_code(get(&base, "/api/v1/search?sort=bogus").await)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        error_code(get(&base, "/api/v1/search?cat=nope").await)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let r = http()
        .post(format!("{base}/api/v1/search"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(
        error_code(r).await,
        (StatusCode::BAD_REQUEST, "invalid_body".into())
    );
    assert_eq!(
        error_code(get(&base, "/api/v1/torrents/xyz").await).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        error_code(get(&base, &format!("/api/v1/torrents/{}", ih(99))).await).await,
        (StatusCode::NOT_FOUND, "not_found".into())
    );
    assert_eq!(
        error_code(get(&base, "/api/v1/nope").await).await.0,
        StatusCode::NOT_FOUND
    );
    let r = http()
        .post(format!("{base}/api/v1/torrents/{}/liveness", ih(99)))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // Body limit: 8 MiB.
    let big = format!("{{\"text\":\"{}\"}}", "a".repeat(9 << 20));
    let r = http()
        .post(format!("{base}/api/v1/search"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body(big)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn settings_overrides_saved_searches_relays_downloads() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let base = spawn_server(s).await;
    let c = http();

    let ts: TrustSettings = get(&base, "/api/v1/settings/trust")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        ts,
        TrustSettings {
            root: None,
            threshold: 20
        }
    );
    let root = hex64(0xabc);
    let ts: TrustSettings = c
        .put(format!("{base}/api/v1/settings/trust"))
        .bearer_auth(TOKEN)
        .json(&json!({"root": npub(&root), "threshold": 35}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ts,
        TrustSettings {
            root: Some(root.clone()),
            threshold: 35
        }
    );
    let r = c
        .put(format!("{base}/api/v1/settings/trust"))
        .bearer_auth(TOKEN)
        .json(&json!({"root": null, "threshold": 101}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let ts: TrustSettings = c
        .put(format!("{base}/api/v1/settings/trust"))
        .bearer_auth(TOKEN)
        .json(&json!({"root": null, "threshold": 0}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ts,
        TrustSettings {
            root: None,
            threshold: 0
        }
    );

    let gv = s.graph_version().await.unwrap();
    let r = c
        .put(format!("{base}/api/v1/overrides/{}", npub(&hex64(5))))
        .bearer_auth(TOKEN)
        .json(&json!({"action": "block"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        s.overrides().await.unwrap(),
        vec![(hex64(5), OverrideAction::Block)]
    );
    assert!(s.graph_version().await.unwrap() > gv);
    let r = c
        .put(format!("{base}/api/v1/overrides/garbage"))
        .bearer_auth(TOKEN)
        .json(&json!({"action": null}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    let saved: SavedSearch = c
        .post(format!("{base}/api/v1/saved-searches"))
        .bearer_auth(TOKEN)
        .json(
            &json!({"id": 0, "name": "linux", "query": {"text": "linux"}, "notify": true,
                      "last_checked": null, "last_seen_created_at": null}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(saved.id > 0);
    let list: Vec<SavedSearch> = get(&base, "/api/v1/saved-searches")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(list, vec![saved.clone()]);
    let r = c
        .delete(format!("{base}/api/v1/saved-searches/{}", saved.id))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let list: Vec<SavedSearch> = get(&base, "/api/v1/saved-searches")
        .await
        .json()
        .await
        .unwrap();
    assert!(list.is_empty());

    s.upsert_relay("wss://nos.lol", "seed").await.unwrap();
    let relays: Vec<RelayInfo> = get(&base, "/api/v1/relays").await.json().await.unwrap();
    assert_eq!(relays.len(), 1);

    let r = get(&base, "/api/v1/downloads").await;
    assert_eq!(
        error_code(r).await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "downloads_unavailable".into()
        )
    );

    let r = c
        .post(format!("{base}/api/v1/events/batch"))
        .bearer_auth(TOKEN)
        .json(&BatchRequest {
            events: vec![torrent(1, 1, NOW, 1, "x").raw(); MAX_BATCH + 1],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(error_code(r).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    let empty: BatchResponse = c
        .post(format!("{base}/api/v1/events/batch"))
        .bearer_auth(TOKEN)
        .json(&BatchRequest::default())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(empty.results.is_empty());
}

// ---- /relay ----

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

/// D111: a REQ with more than MAX_FILTERS_PER_REQ filters, or a list longer than
/// MAX_FILTER_VALUES, is CLOSED with `blocked:` before any query runs.
#[tokio::test]
async fn relay_req_filter_caps() {
    use magnetar_server::filter::MAX_FILTER_VALUES;
    use magnetar_server::relay::MAX_FILTERS_PER_REQ;
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    put(s, torrent(1, 1, NOW - 30, 1, "a")).await;
    let base = spawn_server(s).await;
    let mut ws = ws_connect(&base).await;

    let mut req = vec![json!("REQ"), json!("many")];
    req.extend(std::iter::repeat_n(json!({}), MAX_FILTERS_PER_REQ + 1));
    send(&mut ws, Value::Array(req)).await;
    let m = recv(&mut ws).await;
    assert_eq!(
        (m[0].as_str(), m[1].as_str()),
        (Some("CLOSED"), Some("many")),
        "{m}"
    );
    assert!(m[2].as_str().unwrap().starts_with("blocked:"), "{m}");

    let ids = vec![hex64(7); MAX_FILTER_VALUES + 1];
    send(&mut ws, json!(["REQ", "long", {"ids": ids}])).await;
    let m = recv(&mut ws).await;
    assert_eq!(
        (m[0].as_str(), m[1].as_str()),
        (Some("CLOSED"), Some("long")),
        "{m}"
    );
    assert!(m[2].as_str().unwrap().starts_with("blocked:"), "{m}");

    // At the caps it is served.
    let mut req = vec![json!("REQ"), json!("ok")];
    req.extend(std::iter::repeat_n(
        json!({"kinds": [2003]}),
        MAX_FILTERS_PER_REQ,
    ));
    send(&mut ws, Value::Array(req)).await;
    assert_eq!(recv(&mut ws).await[0], "EVENT");
    assert_eq!(recv(&mut ws).await, json!(["EOSE", "ok"]));
}

#[tokio::test]
async fn relay_req_eose_live_close() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let keys = nostr::prelude::Keys::generate();
    let a = torrent_event(&keys, NOW - 30, 1, "a", Some("movie"));
    let b = torrent_event(&keys, NOW - 20, 2, "b", None);
    publish(s, &[a.clone(), b.clone()]).await;
    let base = spawn_server(s).await;

    // Header auth works too.
    let mut req = format!("{}/relay", base.replacen("http", "ws", 1))
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let (mut hdr_ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    send(&mut hdr_ws, json!(["REQ", "h", {"ids": [a.id]}])).await;
    assert_eq!(recv(&mut hdr_ws).await[2]["id"], a.id);
    assert_eq!(recv(&mut hdr_ws).await, json!(["EOSE", "h"]));

    let mut ws = ws_connect(&base).await;
    send(
        &mut ws,
        json!(["REQ", "s1", {"kinds": [2003]}, {"#t": ["movie"]}]),
    )
    .await;
    let e1 = recv(&mut ws).await;
    assert_eq!(e1[0], "EVENT");
    assert_eq!(e1[1], "s1");
    let got: RawEvent = serde_json::from_value(e1[2].clone()).unwrap();
    assert_eq!(got, b, "newest first, verbatim");
    assert_eq!(
        recv(&mut ws).await[2]["id"],
        a.id,
        "deduplicated across filters"
    );
    assert_eq!(recv(&mut ws).await, json!(["EOSE", "s1"]));

    send(
        &mut ws,
        json!(["REQ", "only-movies", {"#t": ["movie"], "since": NOW}]),
    )
    .await;
    assert_eq!(recv(&mut ws).await, json!(["EOSE", "only-movies"]));

    // Live: stored after EOSE, delivered to matching subscriptions only.
    let c = torrent_event(&keys, NOW, 3, "c", None);
    publish(s, std::slice::from_ref(&c)).await;
    let live = recv(&mut ws).await;
    assert_eq!(
        (live[0].as_str(), live[1].as_str()),
        (Some("EVENT"), Some("s1"))
    );
    assert_eq!(live[2]["id"], c.id);
    let d = torrent_event(&keys, NOW, 4, "d", Some("movie"));
    publish(s, std::slice::from_ref(&d)).await;
    let mut subs = [recv(&mut ws).await, recv(&mut ws).await];
    subs.sort_by_key(|m| m[1].as_str().unwrap().to_string());
    assert_eq!(subs[0][1], "only-movies");
    assert_eq!(subs[1][1], "s1");
    assert!(subs.iter().all(|m| m[2]["id"] == d.id));

    // CLOSE stops live delivery for that sub.
    send(&mut ws, json!(["CLOSE", "s1"])).await;
    send(&mut ws, json!(["CLOSE", "only-movies"])).await;
    // Round trip so the CLOSEs are processed before the next store write.
    send(&mut ws, json!(["REQ", "sync", {"ids": [hex64(0xbeef)]}])).await;
    assert_eq!(recv(&mut ws).await, json!(["EOSE", "sync"]));
    publish(s, &[torrent_event(&keys, NOW, 5, "e", Some("movie"))]).await;
    send(&mut ws, json!(["REQ", "probe", {"ids": [hex64(0xdead)]}])).await;
    assert_eq!(
        recv(&mut ws).await,
        json!(["EOSE", "probe"]),
        "nothing for closed subs"
    );

    // Errors.
    send(&mut ws, json!(["REQ", "bad", {"search": "x"}])).await;
    let m = recv(&mut ws).await;
    assert_eq!(m[0], "CLOSED");
    assert!(m[2].as_str().unwrap().starts_with("unsupported:"));
    send(&mut ws, json!(["REQ", "bad2", {"authors": ["NOTHEX"]}])).await;
    assert!(
        recv(&mut ws).await[2]
            .as_str()
            .unwrap()
            .starts_with("invalid:")
    );
    send(&mut ws, json!(["REQ", "x".repeat(65), {}])).await;
    assert_eq!(recv(&mut ws).await[0], "NOTICE");
    send(&mut ws, json!({"not": "an array"})).await;
    assert_eq!(recv(&mut ws).await[0], "NOTICE");
    ws.send(Message::text("garbage")).await.unwrap();
    assert_eq!(recv(&mut ws).await[0], "NOTICE");
    send(&mut ws, json!(["COUNT", "c", {}])).await;
    assert_eq!(recv(&mut ws).await[0], "NOTICE");
    send(&mut ws, json!(["EVENT", {"id": "abc"}])).await;
    assert_eq!(
        recv(&mut ws).await,
        json!(["OK", "abc", false, "invalid: bad event json"])
    );

    // NEG: filters beyond kinds/authors/since/until/ids are refused before any reconciliation.
    send(&mut ws, json!(["NEG-OPEN", "n1", {"#t": ["movie"]}, "61"])).await;
    assert_eq!(
        recv(&mut ws).await,
        json!(["NEG-ERR", "n1", "blocked: unsupported filter"])
    );
    send(&mut ws, json!(["NEG-OPEN", "n2", {"kinds": [2003]}, "zz"])).await;
    assert_eq!(
        recv(&mut ws).await,
        json!(["NEG-ERR", "n2", "invalid: bad hex"])
    );
    send(&mut ws, json!(["NEG-MSG", "n3", "61"])).await;
    assert_eq!(recv(&mut ws).await[0], "NEG-ERR");
    // The connection survives all of the above.
    send(&mut ws, json!(["REQ", "last", {"ids": [a.id]}])).await;
    assert_eq!(recv(&mut ws).await[2]["id"], a.id);
}

#[tokio::test]
async fn relay_rejects_missing_token() {
    let Some(db) = test_db().await else { return };
    let base = spawn_server(&db.store).await;
    let url = format!("{}/relay?token=wrong", base.replacen("http", "ws", 1));
    assert!(tokio_tungstenite::connect_async(url).await.is_err());
}

// ---- post-merge: need core::ingest / nip35 / sync::NegResponder ----

#[tokio::test]
async fn batch_ingest_fixtures() {
    let Some(db) = test_db().await else { return };
    let base = spawn_server(&db.store).await;
    let events = fixture_events("kind2003_sample.jsonl");
    let n = events.len();
    let req = BatchRequest {
        events: events.clone(),
    };
    let send = || async {
        http()
            .post(format!("{base}/api/v1/events/batch"))
            .bearer_auth(TOKEN)
            .json(&req)
            .send()
            .await
            .unwrap()
            .json::<BatchResponse>()
            .await
            .unwrap()
    };
    let first = send().await;
    assert_eq!(first.results.len(), n);
    // Only the fixture with a 64-hex (v2-only) `x` tag is refused.
    let refused: Vec<_> = first.results.iter().filter(|r| !r.accepted).collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].message, "invalid: no valid infohash");
    let second = send().await;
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
    // A changed copy of a stored event is not looked at: its id is known.
    let answer = |ev: RawEvent| async {
        http()
            .post(format!("{base}/api/v1/events/batch"))
            .bearer_auth(TOKEN)
            .json(&BatchRequest { events: vec![ev] })
            .send()
            .await
            .unwrap()
            .json::<BatchResponse>()
            .await
            .unwrap()
            .results
            .remove(0)
    };
    let mut changed = events[0].clone();
    changed.content.push('!');
    let r = answer(changed).await;
    assert!(r.accepted && r.duplicate, "{r:?}");
    let kept = db.store.get_raw_events(&[events[0].id.clone()]).await;
    assert_eq!(kept.unwrap(), [events[0].clone()]);
    // A tampered event nobody stored is refused.
    let keys = nostr::prelude::Keys::generate();
    let mut bad = torrent_event(&keys, NOW, 7, "new", None);
    bad.content.push('!');
    let r = answer(bad).await;
    assert!(!r.accepted && r.message.starts_with("invalid:"), "{r:?}");
}

#[tokio::test]
async fn relay_event_ok_prefixes() {
    let Some(db) = test_db().await else { return };
    let base = spawn_server(&db.store).await;
    let keys = nostr::prelude::Keys::generate();
    let ev = signed(
        &keys,
        2003,
        vec![
            vec!["title".into(), "Signed torrent".into()],
            vec!["x".into(), ih(42)],
        ],
        "desc",
    );
    let mut ws = ws_connect(&base).await;
    send(&mut ws, json!(["REQ", "live", {"kinds": [2003]}])).await;
    assert_eq!(recv(&mut ws).await[0], "EOSE");
    send(&mut ws, json!(["EVENT", ev])).await;
    let mut msgs = [recv(&mut ws).await, recv(&mut ws).await];
    msgs.sort_by_key(|m| m[0].as_str().unwrap().to_string());
    assert_eq!(msgs[0][0], "EVENT");
    assert_eq!(msgs[1], json!(["OK", ev.id, true, ""]));
    send(&mut ws, json!(["EVENT", ev])).await;
    let dup = recv(&mut ws).await;
    assert_eq!(dup[2], true);
    assert!(dup[3].as_str().unwrap().starts_with("duplicate:"));
    // A changed copy of a stored event is answered by its id; of an unknown one, checked.
    let mut changed = ev.clone();
    changed.content = "tampered".into();
    send(&mut ws, json!(["EVENT", changed])).await;
    let r = recv(&mut ws).await;
    assert_eq!(r[2], true);
    assert!(r[3].as_str().unwrap().starts_with("duplicate:"));
    let mut bad = torrent_event(&keys, NOW, 43, "new", None);
    bad.content = "tampered".into();
    send(&mut ws, json!(["EVENT", bad])).await;
    let r = recv(&mut ws).await;
    assert_eq!(r[2], false);
    assert!(r[3].as_str().unwrap().starts_with("invalid:"));
    let note = signed(&keys, 1, vec![], "kind 1");
    send(&mut ws, json!(["EVENT", note])).await;
    assert!(
        recv(&mut ws).await[3]
            .as_str()
            .unwrap()
            .starts_with("blocked:")
    );
}

/// Only connections with an open REQ hold a live receiver (D33): an upload-only connection
/// (phone sync) cannot lag behind the broadcast however many EVENTs it sends.
#[tokio::test]
async fn relay_live_feed_only_while_subscribed() {
    let Some(db) = test_db().await else { return };
    let base = spawn_server(&db.store).await;
    let keys = nostr::prelude::Keys::generate();
    let torrent = |n: u64| {
        signed(
            &keys,
            2003,
            vec![
                vec!["title".into(), format!("Live {n}")],
                vec!["x".into(), ih(1000 + n)],
            ],
            "",
        )
    };
    let mut ws = ws_connect(&base).await;
    // More uploads than the broadcast holds (1024), each answered before the next.
    for n in 0..1100 {
        let ev = torrent(n);
        send(&mut ws, json!(["EVENT", ev])).await;
        assert_eq!(recv(&mut ws).await, json!(["OK", ev.id, true, ""]));
    }
    assert_eq!(db.store.live_receivers(), 0);

    send(&mut ws, json!(["REQ", "a", {"kinds": [2003], "limit": 1}])).await;
    assert_eq!(recv(&mut ws).await[0], "EVENT");
    assert_eq!(recv(&mut ws).await, json!(["EOSE", "a"]));
    send(&mut ws, json!(["REQ", "b", {"ids": [hex64(0xbeef)]}])).await;
    assert_eq!(recv(&mut ws).await, json!(["EOSE", "b"]));
    assert_eq!(db.store.live_receivers(), 1);

    // Live push still works, including for this connection's own EVENT.
    let ev = torrent(5000);
    send(&mut ws, json!(["EVENT", ev])).await;
    let mut msgs = [recv(&mut ws).await, recv(&mut ws).await];
    msgs.sort_by_key(|m| m[0].as_str().unwrap().to_string());
    assert_eq!((&msgs[0][0], &msgs[0][1]), (&json!("EVENT"), &json!("a")));
    assert_eq!(msgs[0][2]["id"], ev.id);
    assert_eq!(msgs[1][0], "OK");

    // CLOSE has no reply: a duplicate EVENT's OK proves both were handled.
    send(&mut ws, json!(["CLOSE", "a"])).await;
    send(&mut ws, json!(["EVENT", ev])).await;
    assert_eq!(recv(&mut ws).await[0], "OK");
    assert_eq!(db.store.live_receivers(), 1);
    send(&mut ws, json!(["CLOSE", "b"])).await;
    send(&mut ws, json!(["EVENT", ev])).await;
    assert_eq!(recv(&mut ws).await[0], "OK");
    assert_eq!(db.store.live_receivers(), 0);
}

/// NIP-77 interop with nostr-sdk as the oracle: Down (server → client) then Up (client → server).
#[tokio::test]
async fn negentropy_interop_nostr_sdk() {
    use nostr_sdk::prelude::*;
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let base = spawn_server(s).await;
    let relay_url = format!("{}/relay?token={TOKEN}", base.replacen("http", "ws", 1));

    // Server-side events: real signatures, one page.
    let keys = Keys::generate();
    let events: Vec<RawEvent> = (0..40u64)
        .map(|i| {
            torrent_event(
                &keys,
                magnetar_core::now() - 5,
                1000 + i,
                &format!("srv {i}"),
                None,
            )
        })
        .collect();
    publish(s, &events).await;

    let client = Client::builder()
        .database(nostr_memory::MemoryDatabase::unbounded())
        .build();
    client.add_relay(&relay_url).await.unwrap();
    client.connect().and_wait(Duration::from_secs(5)).await;
    // Client-only events.
    let mine = Keys::generate();
    for i in 0..25u64 {
        let ev = EventBuilder::new(Kind::Torrent, "")
            .tag(Tag::parse(["title".to_string(), format!("cli {i}")]).unwrap())
            .tag(Tag::parse(["x".to_string(), ih(2000 + i)]).unwrap())
            .finalize(&mine)
            .unwrap();
        client.database().save_event(&ev).await.unwrap();
    }

    let filter = Filter::new().kinds([Kind::Torrent]);
    let down = client
        .sync(filter.clone())
        .with([relay_url.as_str()])
        .opts(SyncOptions::new().direction(SyncDirection::Down))
        .await
        .unwrap();
    assert!(down.failed.is_empty(), "{:?}", down.failed);
    assert_eq!(down.value.received.len(), 40);

    let up = client
        .sync(filter.clone())
        .with([relay_url.as_str()])
        .opts(SyncOptions::new().direction(SyncDirection::Up))
        .await
        .unwrap();
    assert!(up.failed.is_empty(), "{:?}", up.failed);
    assert_eq!(up.value.sent.len(), 25);
    // nostr-sdk keys the map by relay even when that relay had no failures.
    assert!(
        up.value.send_failures.values().all(|f| f.is_empty()),
        "{:?}",
        up.value.send_failures
    );
    assert_eq!(s.stats().await.unwrap().events, 65);

    // Both sides converged: a second Both sync is a no-op.
    let again = client
        .sync(filter)
        .with([relay_url.as_str()])
        .opts(SyncOptions::new().direction(SyncDirection::Both))
        .await
        .unwrap();
    assert!(again.value.sent.is_empty() && again.value.received.is_empty());
    client.shutdown().await;
}

/// D77: saved searches and their notifications from a thin client — GET/PUT by id, and the
/// stateless poll (client-held watermark; the server's own notifier watermarks untouched).
#[tokio::test]
async fn saved_searches_for_a_thin_client() {
    use magnetar_core::query::SearchQuery;
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let ix = TestIndex::of(s).await;
    let base = spawn_server(s).await;
    let api = ApiClient::new(&base, Some(TOKEN.into())).unwrap();
    let health = api.health().await.unwrap();
    assert!(
        health
            .features
            .iter()
            .any(|f| f == features::SAVED_SEARCH_POLL)
    );
    put(s, torrent(1, 1, NOW - 100, 1, "ubuntu desktop")).await;
    put(s, torrent(2, 1, NOW - 90, 2, "fedora workstation")).await;
    ix.sync().await;
    let query = |text: &str| SearchQuery {
        text: text.into(),
        min_trust: Some(0),
        ..Default::default()
    };
    let ubuntu = api
        .put_saved_search(&SavedSearch {
            name: "Ubuntu".into(),
            query: query("ubuntu"),
            notify: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let fedora = api
        .put_saved_search(&SavedSearch {
            name: "Fedora".into(),
            query: query("fedora"),
            notify: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ubuntu.id > 0 && fedora.id > ubuntu.id);
    assert_eq!(api.saved_search(ubuntu.id).await.unwrap(), ubuntu);
    let (status, code) = error_code(get(&base, "/api/v1/saved-searches/999999").await).await;
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );

    // First poll: no hits, the server's clock as the watermark.
    let before = magnetar_core::now();
    let p = api.poll_saved_searches(None, false).await.unwrap();
    assert!(p.results.is_empty());
    assert!(p.watermark >= before);
    // Since a watermark: notify=true searches only, newest first.
    let p = api
        .poll_saved_searches(Some(NOW - 150), false)
        .await
        .unwrap();
    assert_eq!(p.results.len(), 1);
    assert_eq!(p.results[0].search.id, ubuntu.id);
    let titles = |h: &SavedSearchHits| h.hits.iter().map(|t| t.title.clone()).collect::<Vec<_>>();
    assert_eq!(titles(&p.results[0]), vec!["ubuntu desktop"]);
    assert!(!p.results[0].truncated);
    assert_eq!(p.watermark, NOW - 100);
    // Something newer arrives: only it is new; polling again with the new watermark is empty.
    put(s, torrent(3, 1, NOW - 50, 3, "ubuntu server")).await;
    ix.sync().await;
    let p = api
        .poll_saved_searches(Some(p.watermark), false)
        .await
        .unwrap();
    assert_eq!(titles(&p.results[0]), vec!["ubuntu server"]);
    assert_eq!(p.watermark, NOW - 50);
    let again = api
        .poll_saved_searches(Some(p.watermark), false)
        .await
        .unwrap();
    assert!(again.results.is_empty());
    assert_eq!(again.watermark, NOW - 50);
    // The adult switch (D70) is the client's: hidden by default, shown with adult=1.
    put(
        s,
        torrent(4, 1, NOW - 40, 4, "ubuntu xxx clip").cat(Category::Porn),
    )
    .await;
    ix.sync().await;
    let hidden = api
        .poll_saved_searches(Some(NOW - 50), false)
        .await
        .unwrap();
    assert!(hidden.results.is_empty());
    let shown = api.poll_saved_searches(Some(NOW - 50), true).await.unwrap();
    assert_eq!(titles(&shown.results[0]), vec!["ubuntu xxx clip"]);
    // all=1 includes notify=false searches; id= narrows.
    let p: SavedSearchPoll = get(
        &base,
        &format!(
            "/api/v1/saved-searches/poll?since={}&all=1&id={}",
            NOW - 150,
            fedora.id
        ),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(p.results.len(), 1);
    assert_eq!(titles(&p.results[0]), vec!["fedora workstation"]);
    let r = get(&base, "/api/v1/saved-searches/poll?since=soon").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    // Polling never moved the server's own notifier watermark.
    let stored = s.list_saved_searches().await.unwrap();
    assert!(stored.iter().all(|x| x.last_seen_created_at.is_none()));

    // PUT by id: name/query/notify from the body; the notifier watermark survives a rename,
    // and a new query starts over.
    let mut watched = ubuntu.clone();
    watched.last_seen_created_at = Some(NOW - 60);
    watched.last_checked = Some(NOW - 1);
    s.put_saved_search(&watched).await.unwrap();
    let renamed = api
        .update_saved_search(&SavedSearch {
            name: "Ubuntu releases".into(),
            last_seen_created_at: None,
            ..ubuntu.clone()
        })
        .await
        .unwrap();
    assert_eq!(renamed.name, "Ubuntu releases");
    assert_eq!(renamed.last_seen_created_at, Some(NOW - 60));
    assert_eq!(renamed.last_checked, Some(NOW - 1));
    assert_eq!(api.saved_search(ubuntu.id).await.unwrap(), renamed);
    let requery = api
        .update_saved_search(&SavedSearch {
            query: query("ubuntu server"),
            ..renamed.clone()
        })
        .await
        .unwrap();
    assert_eq!(requery.last_seen_created_at, None);
    let missing = api
        .update_saved_search(&SavedSearch {
            id: 999_999,
            ..renamed.clone()
        })
        .await;
    assert!(missing.is_err());
    let r = http()
        .put(format!("{base}/api/v1/saved-searches/{}", ubuntu.id))
        .bearer_auth(TOKEN)
        .json(&SavedSearch {
            name: " ".into(),
            ..renamed.clone()
        })
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    // The notifier's write after a run that started before the edits (its copy is stale):
    // only the watermark columns, and a watermark the edit reset is not set back.
    let stale = SavedSearch {
        last_seen_created_at: Some(NOW - 50),
        last_checked: Some(NOW),
        ..watched.clone()
    };
    s.record_saved_search_run(&stale, Some(NOW - 60))
        .await
        .unwrap();
    let kept = api.saved_search(ubuntu.id).await.unwrap();
    assert_eq!(
        (kept.name.as_str(), &kept.query, kept.last_seen_created_at),
        ("Ubuntu releases", &requery.query, None)
    );
    assert_eq!(kept.last_checked, Some(NOW));
    // A run that started from the current watermark advances it, still keeping the edit.
    s.record_saved_search_run(&stale, None).await.unwrap();
    let advanced = api.saved_search(ubuntu.id).await.unwrap();
    assert_eq!(advanced.last_seen_created_at, Some(NOW - 50));
    assert_eq!(advanced.name, "Ubuntu releases");
    // The real notifier keeps the edit too, and a search deleted meanwhile is no error.
    magnetar_core::notify::poll_saved_searches(s, NOW)
        .await
        .unwrap();
    assert_eq!(
        api.saved_search(ubuntu.id).await.unwrap().name,
        "Ubuntu releases"
    );
    s.record_saved_search_run(
        &SavedSearch {
            id: 999_999,
            ..stale.clone()
        },
        None,
    )
    .await
    .unwrap();
    // A minimal body creates (no id, no notifier fields).
    let r = http()
        .post(format!("{base}/api/v1/saved-searches"))
        .bearer_auth(TOKEN)
        .json(&json!({"name": "Minimal", "query": {"text": "debian"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let minimal: SavedSearch = r.json().await.unwrap();
    assert!(minimal.id > fedora.id && !minimal.notify);
    api.delete_saved_search(fedora.id).await.unwrap();
    assert!(api.saved_search(fedora.id).await.is_err());
}

/// D147: a background loop that exits before shutdown makes /health "degraded" (the database
/// can still be fine, and the Docker healthcheck, which reads only "db", stays healthy).
#[tokio::test]
async fn health_is_degraded_when_a_daemon_died() {
    let Some(db) = test_db().await else { return };
    let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut daemons = magnetar_server::supervise::Daemons::new(stop_rx);
    let state = magnetar_server::AppState::new(std::sync::Arc::new(db.store.clone()), TOKEN)
        .with_daemon_health(daemons.health());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, magnetar_server::router(state))
            .await
            .unwrap();
    });
    let health = || async {
        http()
            .get(format!("{base}/health"))
            .send()
            .await
            .unwrap()
            .json::<Health>()
            .await
            .unwrap()
    };
    assert_eq!(health().await.status, "ok");
    daemons.spawn("quits-early", async {});
    tokio::time::sleep(Duration::from_millis(100)).await;
    let h = health().await;
    assert_eq!(h.status, "degraded");
    assert!(h.db);
}
