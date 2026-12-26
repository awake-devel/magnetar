//! DHT torrents in search, facets, detail and stats (D51, docs/DHT.md §5): equal mixing with
//! Nostr results. Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED).

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::fixtures::{fetched, listing};
use common::*;
use magnetar_core::dht::Via;
use magnetar_core::model::*;
use magnetar_core::query::{SearchPage, SearchQuery, Sort};
use magnetar_core::store::Store;
use magnetar_server::PgStore;
use magnetar_server::db::liveness::record_forced;
use magnetar_server::db::torrents::{Dict, Supply, forget_dicts, insert_dicts};

fn q(text: &str, min_trust: u8) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        min_trust: Some(min_trust),
        descending: true,
        ..Default::default()
    }
}

/// Store the dict of a DHT torrent, seen by a sample with 7 peers.
async fn dht_row(s: &PgStore, n: u64, title: &str, files: &[&str]) {
    let files: Vec<(&str, u64)> = files.iter().map(|p| (*p, 1_000_000)).collect();
    let (dict, _) = Dict::new(&fetched(n, title, &files), Via::Sample, 7);
    let mut tx = s.pools().crawl.begin().await.unwrap();
    let stored = insert_dicts(&mut tx, &[dict], Supply::default())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(stored.len(), 1, "{title}");
}

/// A listing of a publisher nobody scored, `trust` being its proof of work alone.
async fn put(s: &PgStore, t: T, trust: i16) {
    let l = listing(&s.pools().crawl, t).await;
    sqlx::query("UPDATE listings SET trust = $2 WHERE id = $1")
        .bind(l.listing_id)
        .bind(trust)
        .execute(&s.pools().crawl)
        .await
        .unwrap();
}

/// infohash → (title, origin) of a page.
fn by_ih(p: &SearchPage) -> BTreeMap<String, (String, Origin)> {
    p.hits
        .iter()
        .map(|h| (h.infohash.clone(), (h.title.clone(), h.origin)))
        .collect()
}

fn origins(p: &SearchPage) -> BTreeMap<String, Origin> {
    p.hits
        .iter()
        .map(|h| (h.infohash.clone(), h.origin))
        .collect()
}

/// infohash → (title, trust, publisher_count) of a page.
fn named(p: &SearchPage) -> BTreeMap<String, (&str, u8, u32)> {
    p.hits
        .iter()
        .map(|h| {
            let v = (h.title.as_str(), h.trust, h.publisher_count);
            (h.infohash.clone(), v)
        })
        .collect()
}

#[tokio::test]
async fn dht_results_mix_equally() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    // 1: Nostr, trust 0. 2: Nostr with PoW (high trust). 3: Nostr trust 0 + DHT. 4: DHT only.
    // 5: blocked publisher + DHT. 6: blocked publisher only. 7: Nostr trust 0, other words.
    let app = Category::Application;
    put(s, torrent(1, 1, NOW - 50, 1, "ubuntu desktop").cat(app), 0).await;
    put(s, torrent(2, 2, NOW - 40, 2, "ubuntu server").pow(24), 25).await;
    put(s, torrent(3, 3, NOW - 30, 3, "ubuntu core"), 0).await;
    put(s, torrent(5, 9, NOW - 20, 5, "ubuntu mate"), 0).await;
    put(s, torrent(6, 9, NOW - 10, 6, "ubuntu budgie"), 0).await;
    put(s, torrent(7, 1, NOW - 5, 7, "fedora workstation"), 0).await;
    dht_row(s, 3, "Ubuntu.Core.24.04", &["core.img"]).await;
    dht_row(
        s,
        4,
        "ubuntu.studio.iso",
        &[
            "ubuntu-studio/ubuntu-studio-24.04.iso",
            "ubuntu-studio/README",
        ],
    )
    .await;
    dht_row(s, 5, "ubuntu-mate-dht", &["mate.iso"]).await;
    s.set_override(&hex64(9), Some(OverrideAction::Block))
        .await
        .unwrap();

    let ix = TestIndex::of(s).await;
    // 7 infohashes: 1–7 (6's only event is from a blocked publisher: no document).
    assert_eq!(ix.idx.num_docs(), 6);

    // min_trust 0.
    let a = s.search(&q("ubuntu", 0), NOW).await.unwrap();
    assert_eq!(a.total, 5);
    assert_eq!(
        named(&a),
        [
            (ih(1), ("ubuntu desktop", 0, 1)),
            (ih(2), ("ubuntu server", 25, 1)),
            (ih(3), ("ubuntu core", 0, 1)),
            (ih(4), ("ubuntu.studio.iso", 0, 0)),
            (ih(5), ("ubuntu-mate-dht", 0, 0)),
        ]
        .into_iter()
        .collect()
    );
    let want: BTreeMap<String, Origin> = [
        (ih(1), Origin::Nostr),
        (ih(2), Origin::Nostr),
        (ih(3), Origin::Both),
        (ih(4), Origin::Dht),
        (ih(5), Origin::Dht),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        origins(&a),
        want,
        "a blocked publisher hides its events, not the DHT row"
    );
    let dht_only = a.hits.iter().find(|h| h.infohash == ih(4)).unwrap();
    assert_eq!(dht_only.event_id, "");
    assert_eq!(dht_only.npub, "");
    assert_eq!(dht_only.publisher_count, 0);
    assert_eq!(dht_only.trust, 0);
    assert_eq!(dht_only.category, Category::Application);
    let both = a.hits.iter().find(|h| h.infohash == ih(3)).unwrap();
    assert_eq!(both.title, "ubuntu core", "a Nostr event stays canonical");
    assert_eq!(both.publisher_count, 1, "the DHT row is not a publisher");

    // min_trust 20 (D51): DHT results pass any threshold, trust-0 Nostr-only ones do not.
    let a = s.search(&q("ubuntu", 20), NOW).await.unwrap();
    let want: Vec<String> = [2, 3, 4, 5].iter().map(|n| ih(*n)).collect();
    assert_eq!(by_ih(&a).keys().cloned().collect::<Vec<_>>(), want);
    let got: Vec<Origin> = origins(&a).into_values().collect();
    assert_eq!(
        got,
        [Origin::Nostr, Origin::Both, Origin::Dht, Origin::Dht],
        "{want:?}"
    );
    assert_eq!(a.total, 4);
    // The canonical event is shown, although only the DHT row passed the threshold.
    assert_eq!(by_ih(&a)[&ih(3)].0, "ubuntu core");
    let mut hundred = q("ubuntu", 100);
    hundred.limit = 10;
    let p = s.search(&hundred, NOW).await.unwrap();
    assert_eq!(
        by_ih(&p).keys().cloned().collect::<Vec<_>>(),
        vec![ih(3), ih(4), ih(5)],
        "threshold 100: DHT only"
    );

    // The source chip: a torrent known from both matches either value.
    for (vals, want) in [
        (vec!["dht"], vec![3, 4, 5]),
        (vec!["nostr"], vec![1, 2, 3]),
        (vec!["DHT", "nostr"], vec![1, 2, 3, 4, 5]),
        (vec!["bogus"], vec![1, 2, 3, 4, 5]),
    ] {
        let mut f = q("ubuntu", 0);
        f.origins = vals.iter().map(|v| v.to_string()).collect();
        let want: Vec<String> = want.iter().map(|n| ih(*n)).collect();
        let p = s.search(&f, NOW).await.unwrap();
        assert_eq!(
            by_ih(&p).keys().cloned().collect::<Vec<_>>(),
            want,
            "{vals:?}"
        );
    }
    let parsed = magnetar_server::api::parse_search_query(Some("q=x&origin=dht,nostr")).unwrap();
    assert_eq!(parsed.origins, vec!["dht", "nostr"]);
    assert!(magnetar_server::api::parse_search_query(Some("origin=tracker")).is_err());

    // Facet: disjunctive, so the chip does not shrink its own counts.
    let mut f = q("ubuntu", 0);
    f.origins = vec!["dht".into()];
    let facet = s.facets(&f, "origin", 10).await.unwrap().unwrap();
    let counts: BTreeMap<String, u64> = facet
        .counts
        .iter()
        .map(|c| (c.value.clone(), c.count))
        .collect();
    assert_eq!(
        counts,
        [("dht".to_string(), 3), ("nostr".to_string(), 3)]
            .into_iter()
            .collect()
    );

    // DHT titles and file names are searchable; a file-only match names the file.
    let p = s.search(&q("studio 24.04", 0), NOW).await.unwrap();
    assert_eq!(by_ih(&p).keys().cloned().collect::<Vec<_>>(), vec![ih(4)]);
    assert_eq!(
        p.hits[0].matched_file.as_deref(),
        Some("ubuntu-studio/ubuntu-studio-24.04.iso")
    );
    let p = s.search(&q("studio", 0), NOW).await.unwrap();
    assert_eq!(by_ih(&p).keys().cloned().collect::<Vec<_>>(), vec![ih(4)]);
    // The DHT title of a Nostr torrent is searchable too.
    let p = s.search(&q("core.img", 0), NOW).await.unwrap();
    assert_eq!(by_ih(&p).keys().cloned().collect::<Vec<_>>(), vec![ih(3)]);

    // The index follows DHT inserts and deletes through the change log.
    dht_row(s, 8, "fedora.silverblue", &["silverblue.iso"]).await;
    ix.sync().await;
    let p = s.search(&q("silverblue", 50), NOW).await.unwrap();
    assert_eq!(origins(&p), [(ih(8), Origin::Dht)].into_iter().collect());
    let pool = &s.pools().crawl;
    let id: i64 = sqlx::query_scalar("SELECT id FROM torrents WHERE infohash = decode($1, 'hex')")
        .bind(ih(8))
        .fetch_one(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    // A torrent nobody listed goes with its dict.
    assert!(forget_dicts(&mut tx, &[id]).await.unwrap().is_empty());
    tx.commit().await.unwrap();
    ix.sync().await;
    assert!(
        s.search(&q("silverblue", 0), NOW)
            .await
            .unwrap()
            .hits
            .is_empty()
    );

    // Detail: DHT only, both, blocked publisher + DHT.
    let d = s.torrent_detail(&ih(4), NOW).await.unwrap().unwrap();
    assert_eq!(d.summary.origin, Origin::Dht);
    assert!(d.events.is_empty() && d.comments.is_empty() && d.trackers.is_empty());
    assert_eq!(d.trust.factors[0].code, "dht");
    assert!(d.magnet.contains("&tr="), "default trackers: {}", d.magnet);
    assert_eq!(d.files.len(), 2);
    let info = d.dht.unwrap();
    assert_eq!(info.title, "ubuntu.studio.iso");
    assert_eq!(info.peers_seen, 7);
    assert_eq!(info.discovered_via, "sample");
    let d = s.torrent_detail(&ih(3), NOW).await.unwrap().unwrap();
    assert_eq!(d.summary.origin, Origin::Both);
    assert_eq!(d.summary.title, "ubuntu core");
    assert_eq!(d.events.len(), 1);
    assert_eq!(d.dht.unwrap().title, "Ubuntu.Core.24.04");
    let d = s.torrent_detail(&ih(5), NOW).await.unwrap().unwrap();
    assert_eq!(d.summary.origin, Origin::Dht);
    assert_eq!(d.summary.title, "ubuntu-mate-dht");
    assert!(s.torrent_detail(&ih(6), NOW).await.unwrap().is_none());
    let d = s.torrent_detail(&ih(1), NOW).await.unwrap().unwrap();
    assert_eq!(d.summary.origin, Origin::Nostr);
    assert!(d.dht.is_none());

    drop(ix);
}

fn live(n: u64, seeders: Option<u32>, dht: Option<u32>) -> Liveness {
    Liveness {
        infohash: ih(n),
        seeders,
        leechers: None,
        completed: None,
        dht_peers_est: dht,
        source: LivenessSource::Udp,
        trackers_ok: 1,
        trackers_failed: 0,
        checked_at: NOW - 10,
        expires_at: NOW + 3600,
    }
}

fn keys_of(p: &SearchPage) -> Vec<String> {
    let mut k: Vec<String> = p.hits.iter().map(|h| h.infohash.clone()).collect();
    k.sort();
    k
}

async fn answer(s: &PgStore, l: Liveness) {
    let stored = record_forced(&s.pools().crawl, true, &l).await.unwrap();
    assert!(stored, "{}", l.infohash);
}

/// D76: the empty query lists a DHT-only torrent only once a seed check found peers; Nostr
/// results, torrents known from both, text searches and the explicit DHT chip are unchanged.
/// Any sort, the facets of the browse sheet, the index following a check.
#[tokio::test]
async fn empty_query_lists_dht_only_torrents_once_seeded() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    // 1: Nostr, never checked. 2: Nostr + DHT, never checked. 3: DHT only, never checked.
    // 4: DHT only, checked dead. 5: DHT only, tracker seeders 4. 6: DHT only, DHT peers 2.
    // 7: DHT only, never checked (checked later in the test).
    put(s, torrent(1, 1, NOW - 50, 1, "debian netinst"), 0).await;
    put(s, torrent(2, 2, NOW - 40, 2, "debian live"), 0).await;
    for (n, t) in [
        (2, "debian.live.dht"),
        (3, "debian.fresh.dht"),
        (4, "debian.dead.dht"),
        (5, "debian.seeded.dht"),
        (6, "debian.dhtpeers.dht"),
        (7, "debian.later.dht"),
    ] {
        dht_row(s, n, t, &["disc.iso"]).await;
    }
    // A dict counts as seen alive; here nothing is known about the others until a check.
    sqlx::query(
        "UPDATE liveness SET source = 'none', answered_at = NULL, fresh_until = NULL,
             seeders = NULL, dht_peers_est = NULL, indexed_peers = NULL",
    )
    .execute(&s.pools().crawl)
    .await
    .unwrap();
    answer(s, live(4, Some(0), Some(0))).await;
    answer(s, live(5, Some(4), None)).await;
    answer(s, live(6, None, Some(2))).await;
    let ix = TestIndex::of(s).await;
    let set = |v: &[u64]| -> Vec<String> {
        let mut k: Vec<String> = v.iter().map(|n| ih(*n)).collect();
        k.sort();
        k
    };
    let browse = q("", 0);
    assert!(browse.browse_hides_unchecked_dht());
    for sort in [Sort::Relevance, Sort::Date, Sort::Size, Sort::Seeders] {
        let mut b = browse.clone();
        b.sort = sort;
        let p = s.search(&b, NOW).await.unwrap();
        assert_eq!(keys_of(&p), set(&[1, 2, 5, 6]), "{sort:?}");
        assert_eq!(p.total, 4, "{sort:?}");
        // `best_peers` carries what let it in: 6 has no tracker seeders, only DHT peers.
        let six = p.hits.iter().find(|h| h.infohash == ih(6)).unwrap();
        assert_eq!((six.seeders, six.best_peers), (None, Some(2)));
        let one = p.hits.iter().find(|h| h.infohash == ih(1)).unwrap();
        assert_eq!(one.best_peers, None, "never checked");
    }
    // Other filters keep the rule (still the empty query).
    let mut cat = browse.clone();
    cat.categories = vec![Category::Application];
    // 2 is of the category of its event, not of its DHT row (D73).
    let p = s.search(&cat, NOW).await.unwrap();
    assert_eq!(keys_of(&p), set(&[5, 6]));
    // Any text, and the explicit DHT chip, return every DHT result.
    let p = s.search(&q("debian", 0), NOW).await.unwrap();
    assert_eq!(keys_of(&p), set(&[1, 2, 3, 4, 5, 6, 7]));
    let mut chip = browse.clone();
    chip.origins = vec!["dht".into()];
    assert!(!chip.browse_hides_unchecked_dht());
    let p = s.search(&chip, NOW).await.unwrap();
    assert_eq!(keys_of(&p), set(&[2, 3, 4, 5, 6, 7]));
    // A forced seed check of a DHT-only torrent (no trackers) runs instead of answering 404.
    // (No tracker and the DHT off: the check answers nothing, without touching the network.)
    let offline = magnetar_core::liveness::LivenessConfig {
        use_dht: false,
        ..Default::default()
    };
    let state = magnetar_server::AppState::new(Arc::new(s.clone()), TOKEN).with_liveness(Arc::new(
        magnetar_server::liveness::LivenessService::new(offline, true),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, magnetar_server::router(state))
            .await
            .unwrap();
    });
    let http = magnetar_core::http::client(std::time::Duration::from_secs(20)).unwrap();
    for (n, want) in [(3, 200), (99, 404)] {
        let r = http
            .post(format!("{base}/api/v1/torrents/{}/liveness", ih(n)))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), want, "infohash {n}");
    }
    let mut both = browse.clone();
    both.origins = vec!["dht".into(), "nostr".into()];
    assert!(
        both.browse_hides_unchecked_dht(),
        "both chips = no source filter"
    );
    // The browse sheet's facets follow the list; Stats breakdowns count the whole catalogue.
    let facet = s.facets(&browse, "origin", 10).await.unwrap().unwrap();
    assert_eq!(facet.total, 4);
    let counts: BTreeMap<String, u64> = facet
        .counts
        .iter()
        .map(|c| (c.value.clone(), c.count))
        .collect();
    assert_eq!(
        counts,
        [("dht".to_string(), 3), ("nostr".to_string(), 2)]
            .into_iter()
            .collect()
    );
    let (total, _) = s
        .facet_tallies(&browse, &["origin".to_string()])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(total, 7, "breakdowns are not the browse list");
    // A seed check that finds peers brings a DHT-only torrent into the list.
    answer(s, live(7, None, Some(1))).await;
    ix.sync().await;
    let p = s.search(&browse, NOW).await.unwrap();
    assert_eq!(keys_of(&p), set(&[1, 2, 5, 6, 7]));
    drop(ix);
}
