//! Charts and graphs against Postgres (D47): breakdowns through the index, activity series,
//! health, the four graphs and their API. Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED).

use crate::common::fixtures::*;
use crate::common::*;

use magnetar_core::api::*;
use magnetar_core::hash::Key32;
use magnetar_core::model::*;
use magnetar_core::query::SearchQuery;
use magnetar_core::store::{Store, keys};
use magnetar_server::db::liveness::record_forced;
use magnetar_server::db::probes::{Upload, finish};
use magnetar_server::db::stats::{self as series, Publishers};
use magnetar_server::db::{graphs, user};
use magnetar_server::liveness::LivenessService;
use magnetar_server::stats::{self, StatsService};
use sqlx::PgPool;

fn key(n: u64) -> Key32 {
    hex64(n).parse().unwrap()
}

async fn media(pool: &PgPool, kind: &str, title: &str, year: i32) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO media (kind, title, year, genres)
         VALUES ($1, $2, $3, '{Drama}') RETURNING id",
    )
    .bind(kind)
    .bind(title)
    .bind(year)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn link(pool: &PgPool, torrent_id: i64, media_id: i64) {
    sqlx::query(
        "INSERT INTO torrent_media (torrent_id, media_id, method, confidence, matcher_version)
         VALUES ($1, $2, 'manual', 1.0, 1)",
    )
    .bind(torrent_id)
    .bind(media_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn follow(pool: &PgPool, a: u64, b: u64) {
    sqlx::query("INSERT INTO follows VALUES ($1, $2)")
        .bind(key(a))
        .bind(key(b))
        .execute(pool)
        .await
        .unwrap();
}

/// French and English releases of one film by two publishers, plus an anime and a book.
async fn corpus(pool: &PgPool) -> i64 {
    let film = media(pool, "movie", "Haunted Mansion", 2023).await;
    let rows: &[(u64, u64, &str, Category)] = &[
        (
            1,
            1,
            "Haunted.Mansion.2023.MULTi.VF2.1080p.WEB.H264-FW",
            Category::Video,
        ),
        (
            2,
            1,
            "Haunted.Mansion.2023.VFQ.720p.WEB-DL.H264-Slay3R",
            Category::Video,
        ),
        (
            3,
            2,
            "Haunted.Mansion.2023.TRUEFRENCH.2160p.BluRay.REMUX.HEVC-GRP",
            Category::Video,
        ),
        (
            4,
            2,
            "Haunted.Mansion.2023.1080p.WEB.H264-FW",
            Category::Video,
        ),
        (
            5,
            2,
            "[SubsPlease] Toumei Otoko - 07 (1080p) [4874FF4E].mkv",
            Category::Anime,
        ),
        (6, 3, "Some Book", Category::Book),
    ];
    for (n, pk, title, cat) in rows {
        let t = torrent(*n, *pk, NOW - *n as i64 * 10, *n, title).cat(*cat);
        let id = listing(pool, t).await.torrent_id;
        if *n <= 4 {
            link(pool, id, film).await;
        }
    }
    film
}

fn q() -> SearchQuery {
    SearchQuery {
        min_trust: Some(0),
        ..Default::default()
    }
}

fn counts(b: &Breakdown) -> Vec<(&str, u64)> {
    b.counts
        .iter()
        .map(|c| (c.value.as_str(), c.count))
        .collect()
}

#[tokio::test]
async fn breakdowns_cross_filter() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    corpus(db.pool()).await;
    let svc = StatsService::default();
    let req = BreakdownRequest {
        query: q(),
        fields: vec!["resolution".into(), "category".into(), "language".into()],
        top: 2,
        ..Default::default()
    };
    // No index yet: nothing to count with.
    assert!(
        stats::breakdown(s, &svc, &req, NOW)
            .await
            .unwrap()
            .is_none()
    );
    let _ix = TestIndex::of(s).await;
    let set = stats::breakdown(s, &svc, &req, NOW).await.unwrap().unwrap();
    assert_eq!(set.total, 6);
    let res = &set.breakdowns[0];
    assert_eq!(counts(res), vec![("1080p", 3), ("2160p", 1)]);
    assert_eq!(
        (res.other, res.other_values, res.missing),
        (1, 1, 1),
        "720p, and the book"
    );
    assert_eq!(counts(&set.breakdowns[1]), vec![("video", 4), ("anime", 1)]);
    assert_eq!(set.breakdowns[1].other, 1);
    // Cross-filter on French: the other fields shrink, language keeps its own values.
    let fr = BreakdownRequest {
        query: SearchQuery {
            languages: vec!["fr".into()],
            ..q()
        },
        top: 10,
        ..req.clone()
    };
    let set = stats::breakdown(s, &svc, &fr, NOW).await.unwrap().unwrap();
    assert_eq!(set.total, 3);
    let res = &set.breakdowns[0];
    assert_eq!(counts(res), vec![("1080p", 1), ("2160p", 1), ("720p", 1)]);
    assert_eq!(res.missing, 0);
    let lang = &set.breakdowns[2];
    assert_eq!(lang.total, 6, "own filter left out");
    assert!(lang.counts.iter().any(|c| c.value == "fr" && c.count == 3));
    // Categories and years are no attribute filters, still left out of their own counts.
    let video = BreakdownRequest {
        query: SearchQuery {
            categories: vec![Category::Video],
            min_year: Some(2023),
            max_year: Some(2023),
            ..q()
        },
        fields: vec!["category".into(), "resolution".into(), "year".into()],
        top: 10,
        ..Default::default()
    };
    let set = stats::breakdown(s, &svc, &video, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.total, 4);
    let names: Vec<&str> = set.breakdowns.iter().map(|b| b.field.as_str()).collect();
    assert_eq!(names, ["category", "resolution", "year"], "asked order");
    assert_eq!(
        counts(&set.breakdowns[0]),
        vec![("video", 4)],
        "year still applies"
    );
    assert_eq!(set.breakdowns[1].total, 4);
    assert_eq!(counts(&set.breakdowns[2]), vec![("2023", 4)]);
    let any_year = BreakdownRequest {
        query: SearchQuery {
            categories: vec![Category::Video],
            ..q()
        },
        ..video
    };
    let set = stats::breakdown(s, &svc, &any_year, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        set.breakdowns[0].total, 6,
        "category counted without its filter"
    );
    assert!(
        stats::breakdown(
            s,
            &svc,
            &BreakdownRequest {
                fields: vec!["nope".into()],
                ..fr
            },
            NOW
        )
        .await
        .is_err()
    );
}

/// What `db_stats` does not: the default window of the hour view, the running total, a relay
/// that is added again, and bad requests.
#[tokio::test]
async fn series_windows_and_discoveries() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let pool = &s.pools().crawl;
    let now = magnetar_core::now();
    corpus(db.pool()).await;
    // A second event for a known infohash is not a new torrent.
    listing(db.pool(), torrent(60, 9, NOW, 1, "again")).await;
    for (url, source) in [
        ("wss://a.example.com", "seed"),
        ("wss://b.example.com", "nip65"),
        ("wss://a.example.com", "manual"),
    ] {
        s.upsert_relays(&[(url, source)]).await.unwrap();
    }
    series::fold(pool).await.unwrap();
    let svc = StatsService::default();
    let metrics: Vec<String> = stats::METRICS.iter().map(|m| m.to_string()).collect();
    let set = series::timeseries(pool, &svc, &metrics, "hour", None, now)
        .await
        .unwrap();
    assert_eq!(set.series.len(), stats::METRICS.len());
    let get = |m: &str| set.series.iter().find(|x| x.metric == m).unwrap();
    let last = |m: &str| get(m).points.last().unwrap().value;
    assert_eq!(
        get("torrents_added").points.len(),
        49,
        "48 h + the current hour"
    );
    assert_eq!(last("torrents_added"), 6);
    assert_eq!(last("torrents_total"), 6);
    assert_eq!(get("torrents_total").points[0].value, 0);
    assert_eq!(
        last("relays_discovered"),
        2,
        "the manual re-add is no discovery"
    );
    assert_eq!(get("torrents_published").bucket, "day");
    assert!(
        series::timeseries(pool, &svc, &metrics, "week", None, now)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn graphs_of_trust_relays_media_and_swarm() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let pool = &s.pools().user;
    let film = corpus(pool).await;
    let publishers = Publishers::default();
    user::set_setting(pool, keys::TRUST_THRESHOLD, "0")
        .await
        .unwrap();

    // No root: publishers and who of them follows whom.
    follow(pool, 1, 2).await;
    let g = graphs::wot(pool, &publishers).await.unwrap();
    assert_eq!(g.nodes.len(), 3);
    assert_eq!(g.edges.len(), 1);
    assert!(g.note.is_some());

    // Root 100 follows 101 (who follows publisher 1) and publisher 2 directly.
    let root = hex64(100);
    user::set_setting(
        pool,
        keys::TRUST_ROOT,
        &serde_json::to_string(&root).unwrap(),
    )
    .await
    .unwrap();
    for (a, b) in [(100, 101), (100, 2), (101, 1), (100, 555)] {
        follow(pool, a, b).await;
    }
    let g = graphs::wot(pool, &publishers).await.unwrap();
    let id = |k: &str| g.nodes.iter().position(|n| n.id == k).unwrap() as u32;
    assert_eq!(g.nodes[0].kind, "root");
    assert_eq!(g.nodes[id(&hex64(101)) as usize].kind, "follow");
    assert!(
        g.nodes.iter().all(|n| n.id != hex64(555)),
        "follows reaching no publisher left out"
    );
    let has = |a: u32, b: u32| g.edges.iter().any(|e| e.source == a && e.target == b);
    assert!(has(id(&root), id(&hex64(101))));
    assert!(has(id(&hex64(101)), id(&hex64(1))));
    assert!(has(id(&root), id(&hex64(2))));
    assert!(has(id(&hex64(1)), id(&hex64(2))));

    // Relays: NIP-65 write relays of the publishers.
    for (pk, url, write) in [
        (1, "wss://r1", true),
        (2, "wss://r1", true),
        (2, "wss://r2", false),
    ] {
        sqlx::query("INSERT INTO relay_lists VALUES ($1, $2, true, $3)")
            .bind(key(pk))
            .bind(url)
            .bind(write)
            .execute(pool)
            .await
            .unwrap();
    }
    let g = graphs::relays(pool, &publishers, NOW).await.unwrap();
    assert_eq!(g.nodes.iter().filter(|n| n.kind == "relay").count(), 1);
    assert_eq!(g.edges.len(), 2);
    assert!(g.note.as_deref().unwrap().contains("1 of the top 3"));

    // One title: qualities, releases, languages, groups.
    let _ix = TestIndex::of(s).await;
    let releases = s.media_releases(film, &SearchQuery::default(), NOW).await;
    let g = graphs::media(film, releases.unwrap().unwrap());
    let kinds = |k: &str| g.nodes.iter().filter(|n| n.kind == k).count();
    assert_eq!(
        (kinds("media"), kinds("release"), kinds("quality")),
        (1, 4, 3)
    );
    assert!(kinds("language") >= 2 && kinds("group") == 3);
    let unknown = s
        .media_releases(film + 99, &SearchQuery::default(), NOW)
        .await;
    assert!(unknown.unwrap().is_none());

    // Swarm: trackers, DHT, publishers.
    let l = Liveness {
        infohash: ih(1),
        seeders: Some(12),
        leechers: Some(3),
        completed: None,
        dht_peers_est: Some(20),
        source: LivenessSource::Udp,
        trackers_ok: 1,
        trackers_failed: 0,
        checked_at: NOW,
        expires_at: NOW + 3600,
    };
    assert!(record_forced(pool, false, &l).await.unwrap());
    listing(
        pool,
        torrent(
            61,
            7,
            NOW,
            1,
            "Haunted.Mansion.2023.MULTi.VF2.1080p.WEB.H264-FW",
        ),
    )
    .await;
    let svc = LivenessService::default();
    let detail = s.torrent_detail(&ih(1), NOW).await.unwrap().unwrap();
    let tracker = |url: &str| svc.tracker_state(url);
    let g = graphs::swarm(pool, &publishers, detail, tracker, &ih(1), NOW)
        .await
        .unwrap();
    let kinds = |k: &str| g.nodes.iter().filter(|n| n.kind == k).count();
    assert_eq!(
        (
            kinds("torrent"),
            kinds("tracker"),
            kinds("dht"),
            kinds("publisher")
        ),
        (1, 1, 1, 2)
    );
    assert!(g.nodes[0].detail.iter().any(|d| d.contains("12 seeders")));
}

#[tokio::test]
async fn api() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    let film = corpus(db.pool()).await;
    let base = spawn_server(s).await;
    let api = ApiClient::new(&base, Some(TOKEN.into())).unwrap();
    let health = api.health().await.unwrap();
    assert!(health.features.iter().any(|f| f == features::STATS));
    assert!(health.features.iter().any(|f| f == features::GRAPHS));
    let r = BreakdownRequest {
        query: q(),
        fields: vec!["language".into()],
        top: 5,
        ..Default::default()
    };
    match api.stats_breakdown(&r).await {
        Err(magnetar_core::Error::Server { status: 503, .. }) => {}
        other => panic!("index not built: {other:?}"),
    }
    let _ix = TestIndex::of(s).await;
    series::fold(&s.pools().crawl).await.unwrap();
    let set = api.stats_breakdown(&r).await.unwrap();
    assert_eq!(set.total, 6);
    let http = reqwest::Client::new();
    let get = |path: String| {
        let http = http.clone();
        async move { http.get(path).bearer_auth(TOKEN).send().await.unwrap() }
    };
    let set: BreakdownSet = get(format!(
        "{base}/api/v1/stats/breakdown?field=resolution,category&field=year&top=3&min_trust=0&lang=fr"
    ))
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(set.breakdowns.len(), 3);
    assert_eq!(set.total, 3);
    assert_eq!(
        get(format!("{base}/api/v1/stats/breakdown?field=x"))
            .await
            .status(),
        400
    );
    let ts = api
        .stats_timeseries(
            &["torrents_added".into(), "torrents_total".into()],
            "day",
            None,
        )
        .await
        .unwrap();
    assert_eq!(ts.series.len(), 2);
    assert_eq!(ts.series[0].points.len(), 91);
    assert_eq!(
        get(format!("{base}/api/v1/stats/timeseries?metric=x"))
            .await
            .status(),
        400
    );
    let h = api.stats_health().await.unwrap();
    assert_eq!(h.torrents, 6);
    assert_eq!(h.media_linked, 4);
    assert!(h.liveness.is_some());
    assert!(api.graph("wot").await.unwrap().is_some());
    assert!(api.graph("relays").await.unwrap().is_some());
    assert!(api.graph(&format!("media/{film}")).await.unwrap().is_some());
    assert!(
        api.graph(&format!("swarm/{}", ih(1)))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        api.graph(&format!("swarm/{}", ih(77)))
            .await
            .unwrap()
            .is_none()
    );
    assert!(api.graph("media/12345").await.unwrap().is_none());
    assert!(api.graph("nope").await.is_err());
    assert_eq!(
        get(format!("{base}/api/v1/graphs/swarm/xyz"))
            .await
            .status(),
        400
    );
    // Every new route is behind the token.
    for path in [
        "stats/breakdown?field=language",
        "stats/timeseries?metric=db_size",
        "stats/health",
        "graphs/wot",
        "graphs/relays",
        "graphs/media/1",
        "graphs/swarm/0000000000000000000000000000000000000000",
    ] {
        assert_eq!(
            http.get(format!("{base}/api/v1/{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            401,
            "{path}"
        );
    }
    assert_eq!(
        http.post(format!("{base}/api/v1/stats/breakdown"))
            .json(&serde_json::json!({"fields": ["language"]}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
}

/// A DHT torrent with a probe that found files of these kinds, or without a probe.
async fn fk_row(pool: &PgPool, n: u64, labels: &[&str]) {
    let names: Vec<(String, u64)> = (0..labels.len().max(1))
        .map(|i| (format!("f{i}"), 1000 - i as u64))
        .collect();
    let files: Vec<(&str, u64)> = names.iter().map(|(p, s)| (p.as_str(), *s)).collect();
    dht_torrent(pool, n, &format!("fkstat {n}"), &files).await;
    if labels.is_empty() {
        return;
    }
    let probed = labels
        .iter()
        .enumerate()
        .map(|(i, l)| ProbeFile {
            i: i as u32,
            size: 1000 - i as u64,
            label: l.to_string(),
            confidence: 97,
            verified: i == 0,
            ..Default::default()
        })
        .collect();
    let dict = fetched(n, &format!("fkstat {n}"), &files);
    let upload = Upload::new("w1", &dict, report(probed)).unwrap();
    assert_eq!(finish(pool, "w1", &[upload], &[]).await.unwrap().stored, 1);
}

/// D139: the file-kind breakdowns: groups, labels, the drill-down to one group, `missing` in
/// both modes, cross-filtering (own filter left out, the others filtered by it), the
/// `file_group` cache key, and 400 on a bad `file_group`.
#[tokio::test]
async fn file_kind_breakdowns() {
    let Some(db) = test_db().await else { return };
    let s = &db.serve_store().await;
    fk_row(db.pool(), 51, &["video.mkv", "subtitle.srt"]).await;
    fk_row(db.pool(), 52, &["video.mp4"]).await;
    fk_row(db.pool(), 53, &["archive.zip", "exe.pe"]).await;
    fk_row(db.pool(), 54, &["doc.epub", "exe.pe.dotnet"]).await;
    fk_row(db.pool(), 55, &[]).await;
    let _ix = TestIndex::of(s).await;
    let svc = StatsService::default();
    let base = BreakdownRequest {
        query: SearchQuery {
            text: "fkstat".into(),
            ..q()
        },
        fields: vec!["file_group".into(), "file_kind".into(), "origin".into()],
        top: 50,
        ..Default::default()
    };
    let sorted = |b: &Breakdown| -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = b
            .counts
            .iter()
            .map(|c| (c.value.clone(), c.count))
            .collect();
        v.sort();
        v
    };
    let pairs = |v: &[(&str, u64)]| -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = v.iter().map(|(a, n)| (a.to_string(), *n)).collect();
        v.sort();
        v
    };
    let set = stats::breakdown(s, &svc, &base, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.total, 5);
    let names: Vec<&str> = set.breakdowns.iter().map(|b| b.field.as_str()).collect();
    assert_eq!(names, ["file_group", "file_kind", "origin"]);
    let g = &set.breakdowns[0];
    assert_eq!(
        sorted(g),
        pairs(&[
            ("archive", 1),
            ("doc", 1),
            ("exe", 2),
            ("subtitle", 1),
            ("video", 2)
        ])
    );
    assert_eq!((g.total, g.missing), (5, 1), "55 was never probed");
    let k = &set.breakdowns[1];
    assert_eq!(
        sorted(k),
        pairs(&[
            ("archive.zip", 1),
            ("doc.epub", 1),
            ("exe.pe", 1),
            ("exe.pe.dotnet", 1),
            ("subtitle.srt", 1),
            ("video.mkv", 1),
            ("video.mp4", 1)
        ])
    );
    assert_eq!((k.total, k.missing), (5, 1));
    // Drill-down: the labels of one group; `missing` = counted without a file of it.
    let video = BreakdownRequest {
        file_group: Some("video".into()),
        ..base.clone()
    };
    let set = stats::breakdown(s, &svc, &video, NOW)
        .await
        .unwrap()
        .unwrap();
    let k = &set.breakdowns[1];
    assert_eq!(sorted(k), pairs(&[("video.mkv", 1), ("video.mp4", 1)]));
    assert_eq!((k.total, k.missing), (5, 3));
    assert_eq!(set.breakdowns[0].counts.len(), 5, "groups unchanged");
    // Another group on the same service: not the cached "video" answer.
    let exe = BreakdownRequest {
        file_group: Some("exe".into()),
        ..base.clone()
    };
    let set = stats::breakdown(s, &svc, &exe, NOW).await.unwrap().unwrap();
    let k = &set.breakdowns[1];
    assert_eq!(sorted(k), pairs(&[("exe.pe", 1), ("exe.pe.dotnet", 1)]));
    assert_eq!(k.missing, 3);
    // An unknown group: nothing, every counted torrent missing.
    let none = BreakdownRequest {
        file_group: Some("nope".into()),
        ..base.clone()
    };
    let set = stats::breakdown(s, &svc, &none, NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(set.breakdowns[1].counts.is_empty());
    assert_eq!(set.breakdowns[1].missing, 5);
    // Cross-filter on Video: the file-kind fields keep every value (own filter left out), the
    // other breakdowns count only the two video torrents.
    let filtered = BreakdownRequest {
        query: SearchQuery {
            probe_file_kinds: vec!["video".into()],
            ..base.query.clone()
        },
        ..base.clone()
    };
    let set = stats::breakdown(s, &svc, &filtered, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.total, 2);
    assert_eq!(set.breakdowns[0].counts.len(), 5);
    assert_eq!(set.breakdowns[0].total, 5);
    assert_eq!(set.breakdowns[1].counts.len(), 7);
    assert_eq!(counts(&set.breakdowns[2]), vec![("dht", 2)]);
    // A label filter too.
    let label = BreakdownRequest {
        query: SearchQuery {
            probe_file_kinds: vec!["exe.pe".into()],
            ..base.query.clone()
        },
        ..base.clone()
    };
    let set = stats::breakdown(s, &svc, &label, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(counts(&set.breakdowns[2]), vec![("dht", 1)]);
    // A bad group: 400 invalid, through the API too.
    let bad = BreakdownRequest {
        file_group: Some("Bad!".into()),
        ..base.clone()
    };
    assert!(matches!(
        stats::breakdown(s, &svc, &bad, NOW).await,
        Err(magnetar_core::Error::Invalid(_))
    ));
    let api = spawn_server(s).await;
    let http = reqwest::Client::new();
    let resp = http
        .get(format!(
            "{api}/api/v1/stats/breakdown?field=file_group,file_kind&file_group=Bad!"
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let resp: BreakdownSet = http
        .post(format!("{api}/api/v1/stats/breakdown"))
        .bearer_auth(TOKEN)
        .json(
            &serde_json::json!({"query": {"text": "fkstat", "min_trust": 0},
            "fields": ["file_group", "file_kind"], "top": 50, "file_group": "video"}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resp.breakdowns[1].counts.len(), 2);
    assert_eq!(resp.breakdowns[1].missing, 3);
}
