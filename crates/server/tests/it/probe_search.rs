//! Search filters on header-probe results (D122): what each filter selects, facets count
//! disjunctively, probe writes reach the index through the change log. Needs
//! MAGNETAR_TEST_DATABASE_URL (else SKIPPED), except the in-memory scale test. An ignored benchmark measures the design at production size (numbers in
//! ARCHITECTURE.md D122):
//!
//!   cargo test --release -p magnetar-server --test it probe_search:: -- --ignored --nocapture

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::common::fixtures::{dht_torrent, fetched, hash, listing};
use crate::common::fleet::detail;
use crate::common::*;
use magnetar_core::api::FacetSet;
use magnetar_core::model::*;
use magnetar_core::query::{PROBE_FACETS, SearchPage, SearchQuery};
use magnetar_core::store::Store;
use magnetar_server::PgStore;
use magnetar_server::db::probes::{Upload, finish};
use magnetar_server::search_index::schema::IndexDoc;
use magnetar_server::search_index::{self, SearchIndex, index_query};

fn q(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        min_trust: Some(0),
        descending: true,
        ..Default::default()
    }
}

fn temp_index_dir() -> PathBuf {
    std::env::temp_dir().join(format!("magnetar-ix-{:016x}", rand::random::<u64>()))
}

/// A stored dict of one file of 1000 bytes, classified as `category`, never seed-checked.
async fn dht_row(s: &PgStore, n: u64, title: &str, category: &str) {
    let pool = &s.pools().crawl;
    let id = dht_torrent(pool, n, title, &[("data.bin", 1000)]).await;
    sqlx::query("UPDATE torrents SET category = $2 WHERE id = $1")
        .bind(id)
        .bind(category)
        .execute(pool)
        .await
        .unwrap();
    // A fetch counts as seen alive (`a_fetched_torrent_is_in_the_browse`). This takes that away,
    // as for a torrent without any seed data, which D76 hides from a browse.
    sqlx::query(
        "UPDATE liveness SET indexed_peers = NULL, dht_peers_est = NULL WHERE torrent_id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// D76 with the discovery seed state: peers have just served the dict, so the torrent is in
/// the default browse before its first seed check.
#[tokio::test]
async fn a_fetched_torrent_is_in_the_browse() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    dht_torrent(&s.pools().crawl, 1, "just fetched", &[("data.bin", 1000)]).await;
    let ix = TestIndex::of(s).await;
    let page = s.search(&q(""), NOW).await.unwrap();
    assert_eq!(hashes(&page), set(&[1]));
    drop(ix);
}

/// A probe row with these tags and files (JSON).
async fn probe_row(s: &PgStore, n: u64, tags: &[&str], files: serde_json::Value) {
    let done = sqlx::query(
        "INSERT INTO probes (torrent_id, bytes_in, probe_version, files_probed, files_verified,
                             status, supplied_by, tags, files)
         SELECT id, 1000, 1, 1, 1, 'ok', 'eee', $2, $3 FROM torrents WHERE infohash = $1",
    )
    .bind(hash(n))
    .bind(tags)
    .bind(files)
    .execute(&s.pools().crawl)
    .await
    .unwrap();
    assert_eq!(done.rows_affected(), 1);
}

async fn probe(s: &PgStore, n: u64, tags: &[&str]) {
    probe_row(s, n, tags, serde_json::json!([])).await;
}

fn hashes(p: &SearchPage) -> BTreeSet<String> {
    p.hits.iter().map(|h| h.infohash.clone()).collect()
}

fn set(ns: &[u64]) -> BTreeSet<String> {
    ns.iter().map(|n| ih(*n)).collect()
}

/// The corpus: four probed torrents (DHT-only and Nostr + DHT), one DHT row and one Nostr
/// event never probed.
async fn corpus(s: &PgStore) {
    dht_row(s, 1, "film one 2160p", "video").await;
    probe(
        s,
        1,
        &[
            "k:video",
            "v:hevc",
            "r:2160p",
            "h:dolby_vision",
            "h:hdr10",
            "ac:truehd",
            "x:atmos",
            "a:eng",
            "a:fre",
            "s:eng",
        ],
    )
    .await;
    dht_row(s, 2, "film two", "video").await;
    probe(
        s,
        2,
        &[
            "k:video", "v:h264", "r:1080p", "ac:aac", "a:jpn", "s:eng", "s:fre",
        ],
    )
    .await;
    dht_row(s, 3, "film three", "video").await;
    probe(
        s,
        3,
        &[
            "k:video", "v:hevc", "r:2160p", "h:hdr10", "ac:eac3", "a:eng",
        ],
    )
    .await;
    dht_row(s, 4, "film four never probed", "video").await;
    let pool = &s.pools().crawl;
    listing(
        pool,
        torrent(5, 1, NOW - 50, 5, "film five nostr only").cat(Category::Video),
    )
    .await;
    listing(
        pool,
        torrent(6, 1, NOW - 60, 6, "film six both 720p").cat(Category::Video),
    )
    .await;
    dht_row(s, 6, "film six both dht", "video").await;
    probe(s, 6, &["k:video", "v:av1", "r:720p", "ac:opus", "a:fre"]).await;
}

/// What every probe filter selects: fields combine with AND, values within a field with OR; codes
/// are normalised.
#[tokio::test]
async fn probe_filters_match() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    corpus(s).await;
    let ix = TestIndex::of(s).await;
    let cases: Vec<(&str, SearchQuery, Vec<u64>)> = vec![
        ("none", q("film"), vec![1, 2, 3, 4, 5, 6]),
        (
            "audio fr (639-1)",
            SearchQuery {
                probe_languages: vec!["fr".into()],
                ..q("film")
            },
            vec![1, 6],
        ),
        (
            "audio fra/jpn (639-2/T and /B)",
            SearchQuery {
                probe_languages: vec!["FRA".into(), "jpn".into()],
                ..q("film")
            },
            vec![1, 2, 6],
        ),
        (
            "subs fre",
            SearchQuery {
                probe_subtitles: vec!["fre".into()],
                ..q("film")
            },
            vec![2],
        ),
        (
            "any hdr",
            SearchQuery {
                probe_hdr: vec!["any".into()],
                ..q("film")
            },
            vec![1, 3],
        ),
        (
            "dolby vision",
            SearchQuery {
                probe_hdr: vec!["dolby_vision".into()],
                ..q("film")
            },
            vec![1],
        ),
        (
            "4k and up",
            SearchQuery {
                probe_resolutions: vec!["2160p".into()],
                ..q("film")
            },
            vec![1, 3],
        ),
        (
            "1080p and up",
            SearchQuery {
                probe_resolutions: vec!["2160p".into(), "1080p".into()],
                ..q("film")
            },
            vec![1, 2, 3],
        ),
        (
            "atmos",
            SearchQuery {
                probe_audio: vec!["atmos".into()],
                ..q("film")
            },
            vec![1],
        ),
        (
            "codec truehd or opus",
            SearchQuery {
                probe_audio: vec!["truehd".into(), "opus".into()],
                ..q("film")
            },
            vec![1, 6],
        ),
        (
            "hevc and english",
            SearchQuery {
                probe_video_codecs: vec!["hevc".into()],
                probe_languages: vec!["eng".into()],
                ..q("film")
            },
            vec![1, 3],
        ),
        (
            "hdr and french",
            SearchQuery {
                probe_hdr: vec!["any".into()],
                probe_languages: vec!["fre".into()],
                ..q("film")
            },
            vec![1],
        ),
        (
            "unknown code matches nothing",
            SearchQuery {
                probe_languages: vec!["xx".into()],
                ..q("film")
            },
            vec![],
        ),
        (
            "with a D44 filter (the name says 720p)",
            SearchQuery {
                resolutions: vec!["720p".into()],
                probe_languages: vec!["fre".into()],
                ..q("film")
            },
            vec![6],
        ),
        (
            // The app's default browse: no text, no source chip. The D76 browse rule would
            // hide these DHT-only torrents (no seed check yet); a probe filter turns it off.
            "browse, no source chip",
            SearchQuery {
                probe_hdr: vec!["any".into()],
                ..q("")
            },
            vec![1, 3],
        ),
        (
            "browse, no source chip, no probe filter: D76 still hides unchecked DHT rows",
            q(""),
            vec![5, 6],
        ),
        (
            "browse, explicit DHT source",
            SearchQuery {
                probe_hdr: vec!["any".into()],
                origins: vec!["dht".into()],
                ..q("")
            },
            vec![1, 3],
        ),
    ];
    for (name, query, want) in cases {
        let a = s.search(&query, NOW).await.unwrap();
        assert_eq!(hashes(&a), set(&want), "{name}");
        assert_eq!(a.total, want.len() as u64, "total, {name}");
    }
    // The query string of GET /api/v1/search.
    let parsed = magnetar_server::api::parse_search_query(Some(
        "q=film&probe_lang=fr,ENG&probe_sub=fre&probe_res=2160p&probe_codec=hevc&probe_hdr=any\
         &probe_audio=atmos",
    ))
    .unwrap();
    assert_eq!(parsed.probe_languages, vec!["fr", "eng"]);
    assert_eq!(parsed.probe_subtitles, vec!["fre"]);
    assert_eq!(parsed.probe_resolutions, vec!["2160p"]);
    assert_eq!(parsed.probe_video_codecs, vec!["hevc"]);
    assert_eq!(parsed.probe_hdr, vec!["any"]);
    assert_eq!(parsed.probe_audio, vec!["atmos"]);
    assert!(
        magnetar_core::api::features::ALL.contains(&magnetar_core::api::features::PROBE_FILTERS)
    );
    drop(ix);
}

/// Facet counts of the probe facets leave out their own filter (D44 rule), so the filter
/// sheet shows what each other value would give.
#[tokio::test]
async fn probe_facets_count_disjunctively() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    corpus(s).await;
    let ix = TestIndex::of(s).await;
    let fields: Vec<String> = PROBE_FACETS.iter().map(|f| f.to_string()).collect();
    let query = SearchQuery {
        probe_hdr: vec!["any".into()],
        ..q("film")
    };
    let set = s.facet_set(&query, &fields, 20).await.unwrap().unwrap();
    assert_eq!(set.total, 2, "films one and three have HDR");
    let counts = |name: &str| -> Vec<(String, u64)> {
        let f = set.facets.iter().find(|f| f.field == name).unwrap();
        let mut v: Vec<(String, u64)> = f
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
    // Its own filter left out: every probed film counts (the SDR ones have no value).
    assert_eq!(
        counts("probe_hdr"),
        pairs(&[("any", 2), ("dolby_vision", 1), ("hdr10", 2)])
    );
    // The others apply it.
    assert_eq!(counts("probe_language"), pairs(&[("eng", 2), ("fre", 1)]));
    assert_eq!(counts("probe_resolution"), pairs(&[("2160p", 2)]));
    assert_eq!(counts("probe_codec"), pairs(&[("hevc", 2)]));
    assert_eq!(
        counts("probe_audio"),
        pairs(&[("atmos", 1), ("eac3", 1), ("truehd", 1)])
    );
    assert_eq!(counts("probe_subtitles"), pairs(&[("eng", 1)]));
    // No filter: every probed torrent counts under its values.
    let all = s.facet_set(&q("film"), &fields, 20).await.unwrap().unwrap();
    let res = all
        .facets
        .iter()
        .find(|f| f.field == "probe_resolution")
        .unwrap();
    let mut got: Vec<(String, u64)> = res
        .counts
        .iter()
        .map(|c| (c.value.clone(), c.count))
        .collect();
    got.sort();
    assert_eq!(got, pairs(&[("1080p", 1), ("2160p", 2), ("720p", 1)]));
    drop(ix);
}

/// A probe stored, replaced or removed after the index was built changes what the filters
/// find: `probes` writes go through the change log (fails without the D122 triggers).
#[tokio::test]
async fn probe_changes_reach_the_index() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    corpus(s).await;
    let ix = TestIndex::of(s).await;
    // The corpus's own log rows first: re-applied later, they would re-read every row and
    // hide a missing trigger.
    ix.sync().await;
    let dv = SearchQuery {
        probe_hdr: vec!["dolby_vision".into()],
        ..q("film")
    };
    assert_eq!(hashes(&s.search(&dv, NOW).await.unwrap()), set(&[1]));
    // A new probe of a DHT row the index already holds.
    probe(s, 4, &["k:video", "v:hevc", "r:2160p", "h:dolby_vision"]).await;
    ix.sync().await;
    assert_eq!(hashes(&s.search(&dv, NOW).await.unwrap()), set(&[1, 4]));
    // A re-probe replacing the row (as the upsert of `probes::finish` does).
    let replace = "UPDATE probes p SET tags = ARRAY['k:video', 'r:1080p'] FROM torrents t
                   WHERE t.id = p.torrent_id AND t.infohash = $1";
    sqlx::query(replace)
        .bind(hash(1))
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    ix.sync().await;
    assert_eq!(hashes(&s.search(&dv, NOW).await.unwrap()), set(&[4]));
    // Removed (`forget-worker` after a leaked token deletes the probe row).
    let remove = "DELETE FROM probes p USING torrents t
                  WHERE t.id = p.torrent_id AND t.infohash = $1";
    sqlx::query(remove)
        .bind(hash(4))
        .execute(&s.pools().crawl)
        .await
        .unwrap();
    ix.sync().await;
    assert!(s.search(&dv, NOW).await.unwrap().hits.is_empty());
    drop(ix);
}

/// A probe as `probes::finish` writes it: the tags of `probes::summary` over one video
/// file whose tracks are `video` (the `ProbeVideo` JSON a worker sends).
async fn probe_video(s: &PgStore, n: u64, video: serde_json::Value) {
    let report = magnetar_server::fleet::proto::ProbeReport {
        v: magnetar_core::probe::PROBE_VERSION,
        status: "ok".into(),
        files: vec![ProbeFile {
            i: 0,
            size: 1000,
            label: "video.mkv".into(),
            confidence: 100,
            verified: true,
            video: Some(serde_json::from_value(video).unwrap()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let summary = magnetar_server::probes::summary(&report);
    let tags: Vec<&str> = summary.tags.iter().map(String::as_str).collect();
    probe(s, n, &tags).await;
}

/// The D125 corpus: T1 English SDH (PGS) + French subtitles, French audio + an English
/// commentary; T2 French SDH, French audio + French audio description; T3 French forced
/// subtitles only, English audio; T4 a version-1 probe without kinds (French subtitles,
/// English audio). Spec §4.6.
async fn kinds_corpus(s: &PgStore) {
    use serde_json::json;
    for (n, title) in [
        (11, "kinds one"),
        (12, "kinds two"),
        (13, "kinds three"),
        (14, "kinds four"),
    ] {
        dht_row(s, n, title, "video").await;
    }
    let v = |audio: serde_json::Value, subs: serde_json::Value| {
        json!({"container": "matroska",
               "video": [{"codec": "h264", "width": 1920, "height": 1080}],
               "audio": audio, "subs": subs})
    };
    probe_video(
        s,
        11,
        v(
            json!([{"codec": "eac3", "channels": 6, "lang": "fre"},
                   {"codec": "ac3", "channels": 2, "lang": "eng", "kinds": ["commentary"],
                    "name": "Director's Commentary"}]),
            json!([{"codec": "hdmv_pgs_subtitle", "lang": "eng", "kinds": ["sdh"]},
                   {"codec": "subrip", "lang": "fre"}]),
        ),
    )
    .await;
    probe_video(
        s,
        12,
        v(
            json!([{"codec": "eac3", "channels": 6, "lang": "fre"},
                   {"codec": "aac", "channels": 2, "lang": "fre", "kinds": ["description"]}]),
            json!([{"codec": "subrip", "lang": "fre", "kinds": ["sdh"]}]),
        ),
    )
    .await;
    probe_video(
        s,
        13,
        v(
            json!([{"codec": "aac", "channels": 2, "lang": "eng"}]),
            json!([{"codec": "subrip", "lang": "fre", "kinds": ["forced"]}]),
        ),
    )
    .await;
    probe_video(
        s,
        14,
        v(
            json!([{"codec": "aac", "channels": 2, "lang": "eng"}]),
            json!([{"codec": "subrip", "lang": "fre"}]),
        ),
    )
    .await;
}

/// D125: what the track-kind filters select; a language with a kind of the same family is one track
/// having both (French + SDH finds a French SDH track, not French subtitles beside English SDH);
/// forced subtitles and commentary audio do not count as a language (D124).
#[tokio::test]
async fn probe_kind_filters_match() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    kinds_corpus(s).await;
    let ix = TestIndex::of(s).await;
    let strs = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
    let cases: Vec<(&str, SearchQuery, Vec<u64>)> = vec![
        ("none", q("kinds"), vec![11, 12, 13, 14]),
        (
            "probe_sub=fre",
            SearchQuery {
                probe_subtitles: strs(&["fre"]),
                ..q("kinds")
            },
            vec![11, 12, 14],
        ),
        (
            "probe_sub_kind=sdh",
            SearchQuery {
                probe_sub_kinds: strs(&["sdh"]),
                ..q("kinds")
            },
            vec![11, 12],
        ),
        (
            "probe_sub=fre + probe_sub_kind=sdh (T1's SDH is English)",
            SearchQuery {
                probe_subtitles: strs(&["fre"]),
                probe_sub_kinds: strs(&["sdh"]),
                ..q("kinds")
            },
            vec![12],
        ),
        (
            "probe_sub=fre + probe_sub_kind=forced",
            SearchQuery {
                probe_subtitles: strs(&["fr"]),
                probe_sub_kinds: strs(&["FORCED"]),
                ..q("kinds")
            },
            vec![13],
        ),
        (
            "probe_sub=fre,eng + probe_sub_kind=sdh",
            SearchQuery {
                probe_subtitles: strs(&["fre", "eng"]),
                probe_sub_kinds: strs(&["sdh"]),
                ..q("kinds")
            },
            vec![11, 12],
        ),
        (
            "probe_sub_format=image",
            SearchQuery {
                probe_sub_formats: strs(&["image"]),
                ..q("kinds")
            },
            vec![11],
        ),
        (
            "probe_lang=eng (T1's English track is a commentary)",
            SearchQuery {
                probe_languages: strs(&["eng"]),
                ..q("kinds")
            },
            vec![13, 14],
        ),
        (
            "probe_audio_kind=commentary",
            SearchQuery {
                probe_audio_kinds: strs(&["commentary"]),
                ..q("kinds")
            },
            vec![11],
        ),
        (
            "probe_lang=fre + probe_audio_kind=description",
            SearchQuery {
                probe_languages: strs(&["fre"]),
                probe_audio_kinds: strs(&["description"]),
                ..q("kinds")
            },
            vec![12],
        ),
        (
            "probe_lang=eng + probe_audio_kind=commentary",
            SearchQuery {
                probe_languages: strs(&["eng"]),
                probe_audio_kinds: strs(&["commentary"]),
                ..q("kinds")
            },
            vec![11],
        ),
        (
            "unknown kind matches nothing",
            SearchQuery {
                probe_sub_kinds: strs(&["hardsub"]),
                ..q("kinds")
            },
            vec![],
        ),
        (
            "browse: a kind filter turns the D76 rule off like any probe filter",
            SearchQuery {
                probe_sub_kinds: strs(&["sdh"]),
                ..q("")
            },
            vec![11, 12],
        ),
    ];
    for (name, query, want) in cases {
        let a = s.search(&query, NOW).await.unwrap();
        assert_eq!(hashes(&a), set(&want), "{name}");
        assert_eq!(a.total, want.len() as u64, "total, {name}");
    }
    // The query string of GET /api/v1/search.
    let parsed = magnetar_server::api::parse_search_query(Some(
        "q=kinds&probe_sub_kind=sdh&probe_audio_kind=commentary&probe_sub_format=text\
         &probe_sub_kind=forced,cc",
    ))
    .unwrap();
    assert_eq!(parsed.probe_sub_kinds, vec!["sdh", "forced", "cc"]);
    assert_eq!(parsed.probe_audio_kinds, vec!["commentary"]);
    assert_eq!(parsed.probe_sub_formats, vec!["text"]);
    assert!(parsed.needs_probe_kind_feature());
    drop(ix);
}

/// D125: with a language + kind pair filter, the language and kind facets count tracks:
/// each value's count is what picking it as well would give (French + SDH: the kind facet
/// counts French tracks' kinds, the language facet SDH tracks' languages).
#[tokio::test]
async fn probe_kind_facets_count_per_track() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    kinds_corpus(s).await;
    let ix = TestIndex::of(s).await;
    let fields: Vec<String> = PROBE_FACETS.iter().map(|f| f.to_string()).collect();
    let counts = |set: &FacetSet, name: &str| -> Vec<(String, u64)> {
        let f = set.facets.iter().find(|f| f.field == name).unwrap();
        let mut v: Vec<(String, u64)> = f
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
    let query = SearchQuery {
        probe_subtitles: vec!["fre".into()],
        probe_sub_kinds: vec!["sdh".into()],
        ..q("kinds")
    };
    let set = s.facet_set(&query, &fields, 20).await.unwrap().unwrap();
    assert_eq!(set.total, 1, "T2");
    assert_eq!(
        counts(&set, "probe_sub_kind"),
        pairs(&[("sdh", 1), ("forced", 1)])
    );
    assert_eq!(
        counts(&set, "probe_subtitles"),
        pairs(&[("eng", 1), ("fre", 1)])
    );
    // Facets of other fields apply the pair filter.
    assert_eq!(counts(&set, "probe_sub_format"), pairs(&[("text", 1)]));
    assert_eq!(
        counts(&set, "probe_audio_kind"),
        pairs(&[("description", 1)])
    );
    // Picking a counted value gives that count.
    for (subs, kinds, want) in [
        (vec!["fre"], vec!["forced"], 1),
        (vec!["eng"], vec!["sdh"], 1),
        (vec!["fre"], vec!["sdh", "forced"], 2),
        (vec!["fre", "eng"], vec!["sdh"], 2),
    ] {
        let q2 = SearchQuery {
            probe_subtitles: subs.iter().map(|x| x.to_string()).collect(),
            probe_sub_kinds: kinds.iter().map(|x| x.to_string()).collect(),
            ..q("kinds")
        };
        assert_eq!(
            s.search(&q2, NOW).await.unwrap().total,
            want,
            "{subs:?} {kinds:?}"
        );
    }
    // The audio family the same way: English + commentary.
    let query = SearchQuery {
        probe_languages: vec!["eng".into()],
        probe_audio_kinds: vec!["commentary".into()],
        ..q("kinds")
    };
    let set = s.facet_set(&query, &fields, 20).await.unwrap().unwrap();
    assert_eq!(set.total, 1, "T1");
    assert_eq!(counts(&set, "probe_language"), pairs(&[("eng", 1)]));
    assert_eq!(
        counts(&set, "probe_audio_kind"),
        pairs(&[("commentary", 1)])
    );
    // Only one side set (review of D125): the other side's chips are counted on the pair
    // column too, because picking one makes a pair filter. A kind alone: SDH matches T1 and
    // T2, and the language chips say what French + SDH or English + SDH return (one each,
    // not fre 2 from T2's French SDH plus T1's unrelated French SRT).
    let only_kind = SearchQuery {
        probe_sub_kinds: vec!["sdh".into()],
        ..q("kinds")
    };
    let set = s.facet_set(&only_kind, &fields, 20).await.unwrap().unwrap();
    assert_eq!(set.total, 2);
    assert_eq!(
        counts(&set, "probe_sub_kind"),
        pairs(&[("sdh", 2), ("forced", 1)])
    );
    assert_eq!(
        counts(&set, "probe_subtitles"),
        pairs(&[("eng", 1), ("fre", 1)])
    );
    // A forced kind alone: T3, whose forced French track has no `s:fre` tag (D124); the
    // French chip is still offered, and picking it returns T3.
    let set = s
        .facet_set(
            &SearchQuery {
                probe_sub_kinds: vec!["forced".into()],
                ..q("kinds")
            },
            &fields,
            20,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.total, 1);
    assert_eq!(counts(&set, "probe_subtitles"), pairs(&[("fre", 1)]));
    // A language alone: French subtitles match T1, T2 and T4; the kind chips say what
    // French + SDH ({T2}) and French + forced ({T3}) return.
    let only_lang = SearchQuery {
        probe_subtitles: vec!["fre".into()],
        ..q("kinds")
    };
    let set = s.facet_set(&only_lang, &fields, 20).await.unwrap().unwrap();
    assert_eq!(set.total, 3);
    assert_eq!(
        counts(&set, "probe_sub_kind"),
        pairs(&[("sdh", 1), ("forced", 1)])
    );
    // The same language facet is counted as before, on `s:` (D122).
    assert_eq!(
        counts(&set, "probe_subtitles"),
        pairs(&[("eng", 1), ("fre", 3)])
    );
    // Audio: English alone; the commentary chip says what English + commentary returns.
    let set = s
        .facet_set(
            &SearchQuery {
                probe_languages: vec!["eng".into()],
                ..q("kinds")
            },
            &fields,
            20,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.total, 2, "T3, T4");
    assert_eq!(
        counts(&set, "probe_audio_kind"),
        pairs(&[("commentary", 1)])
    );
    // Every chip above predicts the total of picking it.
    for (subs, kinds, want) in [
        (vec!["eng"], vec!["sdh"], 1),
        (vec!["fre"], vec!["sdh"], 1),
        (vec!["fre"], vec!["forced"], 1),
    ] {
        let q2 = SearchQuery {
            probe_subtitles: subs.iter().map(|x| x.to_string()).collect(),
            probe_sub_kinds: kinds.iter().map(|x| x.to_string()).collect(),
            ..q("kinds")
        };
        assert_eq!(s.search(&q2, NOW).await.unwrap().total, want);
    }
    drop(ix);
}

/// D123–D125 end to end, from real file bytes: the ffmpeg-made MP4 fixture (two audio tracks:
/// "Commentary" by name and a `describes-video` description; two mov_text subtitles: forced
/// by a `kind` box and SDH by `tagc`) goes through sniff, the worker's `report_of`, the
/// server's `probes::finish` (validation, summary, tags), the detail API JSON the app decodes, and the
/// kind filters of the search.
#[tokio::test]
async fn track_kinds_end_to_end_from_file_bytes() {
    use magnetar_core::probe::{FileResult, ProbeResult, ProbeStatus};
    let bytes = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../sniff/tests/video_fixtures/ffmpeg_kinds.mp4"),
    )
    .unwrap();
    let size = bytes.len() as u64;
    let file = sniff::SparseFile::from_bytes(bytes);
    let det = sniff::Detector::new()
        .caps(sniff::video::recommended_caps())
        .detect(&file);
    let det = det.detection().expect("detected").clone();
    let result = ProbeResult {
        status: ProbeStatus::Ok,
        files: vec![FileResult {
            index: 0,
            size,
            detection: det,
            verified: true,
            agreed: 1,
            notes: Vec::new(),
        }],
        bytes_in: size,
        uploaded: 0,
        peers_used: 1,
        unchoked: true,
        incomplete: false,
        surprises: 0,
        diag: Default::default(),
    };
    // The worker's side: what it uploads.
    let report = magnetar_server::probes::report_of(&result).expect("a storable report");
    assert_eq!(report.v, 2);
    let v = report.files[0].video.as_ref().expect("video");
    let audio: Vec<&[String]> = v.audio.iter().map(|a| a.kinds.as_slice()).collect();
    let subs: Vec<&[String]> = v.subs.iter().map(|s| s.kinds.as_slice()).collect();
    assert_eq!(audio, [&["commentary"][..], &["description"]], "{v:?}");
    assert_eq!(subs, [&["forced"][..], &["sdh"]], "{v:?}");
    assert_eq!(v.audio[0].name.as_deref(), Some("Commentary"));

    // The server's side: validated against the dict and stored.
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let pool = &s.pools().crawl;
    let h = ih(31);
    let files = [("Kinds.mp4", size)];
    dht_torrent(pool, 31, "Kinds.Fixture.2026", &files).await;
    let dict = fetched(31, "Kinds.Fixture.2026", &files);
    let u = Upload::new("w1", &dict, report.clone()).unwrap();
    let o = finish(pool, "w1", &[u], &[]).await.unwrap();
    assert_eq!((o.stored, o.rejected), (1, 0));

    // The detail JSON carries kinds and the name (the app decodes `kinds`, never shows `name`).
    let base = spawn_server(s).await;
    let d = detail(&base, &h).await;
    assert_eq!(d["probe"]["version"], 2, "{d}");
    let jv = &d["probe"]["files"][0]["video"];
    assert_eq!(
        jv["audio"][0]["kinds"],
        serde_json::json!(["commentary"]),
        "{d}"
    );
    assert_eq!(jv["audio"][0]["name"], "Commentary", "{d}");
    assert_eq!(
        jv["audio"][1]["kinds"],
        serde_json::json!(["description"]),
        "{d}"
    );
    assert_eq!(jv["subs"][0]["kinds"], serde_json::json!(["forced"]), "{d}");
    assert_eq!(jv["subs"][1]["kinds"], serde_json::json!(["sdh"]), "{d}");
    assert_eq!(jv["subs"][0]["codec"], "mov_text", "{d}");

    // Search: the kind and format filters find it; a kind it lacks does not.
    let ix = TestIndex::of(s).await;
    let strs = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
    for (name, query, found) in [
        (
            "sub kind forced",
            SearchQuery {
                probe_sub_kinds: strs(&["forced"]),
                ..q("")
            },
            true,
        ),
        (
            "sub kind sdh + format text",
            SearchQuery {
                probe_sub_kinds: strs(&["sdh"]),
                probe_sub_formats: strs(&["text"]),
                ..q("")
            },
            true,
        ),
        (
            "audio kinds",
            SearchQuery {
                probe_audio_kinds: strs(&["description", "commentary"]),
                ..q("")
            },
            true,
        ),
        (
            "sub kind cc",
            SearchQuery {
                probe_sub_kinds: strs(&["cc"]),
                ..q("")
            },
            false,
        ),
        (
            "format image",
            SearchQuery {
                probe_sub_formats: strs(&["image"]),
                ..q("")
            },
            false,
        ),
    ] {
        let page = s.search(&query, NOW).await.unwrap();
        let hit = page.hits.iter().any(|x| x.infohash == h);
        assert_eq!(hit, found, "{name}");
    }
    drop(ix);
}

/// D125: `/health` lists `probe_kinds`, so the app offers the kind chips.
#[tokio::test]
async fn health_lists_probe_kinds() {
    use magnetar_core::api::{Health, features};
    assert!(features::ALL.contains(&features::PROBE_KINDS));
    let Some(db) = test_db().await else { return };
    let base = spawn_server(&db.store).await;
    let h: Health = magnetar_core::http::client(Duration::from_secs(20))
        .unwrap()
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(h.features.iter().any(|f| f == features::PROBE_KINDS));
    assert!(h.features.iter().any(|f| f == features::PROBE_FILTERS));
}

/// Probe tags like the D117 summary writes them, for a share of synthetic documents:
/// roughly the production mix of containers and tracks (MKV most, MP4 and AVI with few
/// languages), with rare values to test rare filters.
fn probe_tags_for(i: u64, probed_per_mille: u64) -> Vec<String> {
    let h = |salt: u64| {
        let mut x =
            i.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ salt.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 31;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 29)
    };
    if h(1) % 1000 >= probed_per_mille {
        return Vec::new();
    }
    let mut t = vec!["k:video".to_string()];
    t.push(
        match h(2) % 20 {
            0..=8 => "v:hevc",
            9..=17 => "v:h264",
            _ => "v:av1",
        }
        .into(),
    );
    let res = match h(3) % 20 {
        0..=4 => "2160p",
        5..=14 => "1080p",
        15..=18 => "720p",
        _ => "sd",
    };
    t.push(format!("r:{res}"));
    if res == "2160p" {
        match h(4) % 10 {
            0..=2 => {
                t.push("h:dolby_vision".into());
                t.push("h:hdr10".into());
            }
            3..=8 => t.push("h:hdr10".into()),
            _ => {}
        }
    }
    t.push(
        match h(5) % 10 {
            0..=3 => "ac:eac3",
            4..=6 => "ac:aac",
            7 => "ac:truehd",
            8 => "ac:dts",
            _ => "ac:ac3",
        }
        .into(),
    );
    if h(6) % 20 == 0 {
        t.push("x:atmos".into());
    }
    // About 60 % of video probes carry audio languages (MKV 89 %, MP4 39 %, AVI / TS 0 %).
    if h(7) % 10 < 6 {
        t.push("a:eng".into());
        if h(8) % 5 == 0 {
            t.push("a:fre".into());
        }
        if h(9) % 50 == 0 {
            t.push("a:jpn".into());
        }
        // Rare: Icelandic, about 1 in 2000 language-tagged probes.
        if h(10) % 2000 == 0 {
            t.push("a:ice".into());
        }
        if h(11) % 2 == 0 {
            t.push("s:eng".into());
        }
        if h(12) % 6 == 0 {
            t.push("s:fre".into());
        }
    }
    // Track kinds (D124) on about 30 % of probed documents: SDH and forced subtitles most,
    // commentary and audio description less, as releases carry them.
    if h(13) % 10 < 3 {
        let sub = match h(14) % 10 {
            0..=4 => "sdh",
            5..=7 => "forced",
            8 => "signs",
            _ => "cc",
        };
        let lang = if h(15) % 4 == 0 { "fre" } else { "eng" };
        t.push(format!("sk:{sub}"));
        t.push(format!("sp:{lang}:{sub}"));
        if h(16) % 3 == 0 {
            let audio = if h(17) % 3 == 0 {
                "description"
            } else {
                "commentary"
            };
            t.push(format!("ak:{audio}"));
            t.push(format!("ap:eng:{audio}"));
        }
    }
    // Subtitle format class of probed documents with subtitles.
    if t.iter()
        .any(|x| x.starts_with("s:") || x.starts_with("sk:"))
    {
        t.push(
            if h(18) % 3 == 0 {
                "sf:image"
            } else {
                "sf:text"
            }
            .into(),
        );
    }
    t
}

fn probe_queries() -> Vec<(&'static str, SearchQuery)> {
    let f = |text: &str| SearchQuery {
        // The app's empty query: no source chip. The D76 browse rule is on for the query
        // without a probe filter and off for the others (D122 review).
        ..q(text)
    };
    vec![
        ("browse, no probe filter", f("")),
        (
            "browse, common: audio eng",
            SearchQuery {
                probe_languages: vec!["eng".into()],
                ..f("")
            },
        ),
        (
            "browse, common: 2160p",
            SearchQuery {
                probe_resolutions: vec!["2160p".into()],
                ..f("")
            },
        ),
        (
            "browse, any hdr + fre",
            SearchQuery {
                probe_hdr: vec!["any".into()],
                probe_languages: vec!["fre".into()],
                ..f("")
            },
        ),
        (
            "browse, rare: ice + dolby vision",
            SearchQuery {
                probe_languages: vec!["ice".into()],
                probe_hdr: vec!["dolby_vision".into()],
                ..f("")
            },
        ),
        (
            "browse, none match: atmos + sd + av1 + ice",
            SearchQuery {
                probe_audio: vec!["atmos".into()],
                probe_resolutions: vec!["sd".into()],
                probe_video_codecs: vec!["av1".into()],
                probe_languages: vec!["ice".into()],
                ..f("")
            },
        ),
        (
            "text common word + 2160p hdr",
            SearchQuery {
                probe_resolutions: vec!["2160p".into()],
                probe_hdr: vec!["any".into()],
                ..f("the")
            },
        ),
        (
            "text rare word + audio fre",
            SearchQuery {
                probe_languages: vec!["fre".into()],
                ..f("chernobyl")
            },
        ),
        (
            "browse, kind: sdh",
            SearchQuery {
                probe_sub_kinds: vec!["sdh".into()],
                ..f("")
            },
        ),
        (
            "browse, pair: fre + sdh",
            SearchQuery {
                probe_subtitles: vec!["fre".into()],
                probe_sub_kinds: vec!["sdh".into()],
                ..f("")
            },
        ),
        (
            "browse, pair: eng + audio description",
            SearchQuery {
                probe_languages: vec!["eng".into()],
                probe_audio_kinds: vec!["description".into()],
                ..f("")
            },
        ),
        (
            "seeders sort + atmos",
            SearchQuery {
                probe_audio: vec!["atmos".into()],
                sort: magnetar_core::query::Sort::Seeders,
                ..f("")
            },
        ),
    ]
}

/// Words of the synthetic titles of [`release`].
const WORDS: &[&str] = &[
    "the",
    "one",
    "lord",
    "rings",
    "game",
    "thrones",
    "french",
    "multi",
    "1080p",
    "x265",
    "chernobyl",
    "documentaire",
    "show",
    "season",
    "night",
    "city",
    "star",
    "war",
    "love",
    "lake",
];

/// Document `i` of the scale benchmark: a release name of 3 to 8 words and a year.
fn release(i: u64) -> IndexDoc {
    let h = |salt: u64| {
        let x = (i ^ salt << 40).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^ (x >> 29)
    };
    let title: Vec<&str> = (0..3 + h(1) % 6)
        .map(|k| WORDS[(h(2 + k) % WORDS.len() as u64) as usize])
        .collect();
    let title = format!("{}.{}", title.join("."), 1990 + h(10) % 36);
    let category = Category::ALL[(h(11) % 9) as usize];
    let trust = [0, 0, 0, 25, 25, 5][(h(12) % 6) as usize];
    let pubkey = format!("{:064x}", h(13) % 300);
    IndexDoc {
        infohash: format!("{i:040x}"),
        torrent_id: i as i64 + 1,
        files_variant: None,
        event_id: format!("{i:064x}"),
        pubkey: pubkey.clone(),
        publishers: vec![pubkey],
        publisher_trust: vec![trust],
        titles: vec![title.clone()],
        files_text: format!("{title}/{title}.mkv sample.txt"),
        description: "Encoded by somebody. Enjoy and seed!".into(),
        category,
        category_path: vec![],
        created_at: NOW - (h(14) % 100_000_000) as i64,
        total_size: Some(h(15) % (50 << 30)),
        file_count: (h(16) % 40) as u32,
        trust: trust as u8,
        pow_bits: 0,
        source_url: None,
        best_peers: (h(17) % 3 > 0).then(|| (h(18) % 500) as u32),
        media: None,
        attrs: Some(magnetar_core::release::parse_release(&title, &[], category)),
        dht_adult: false,
        // About one in five documents is known from the DHT as well (D51).
        origin: match h(19) % 10 {
            0 => Origin::Dht,
            1 => Origin::Both,
            _ => Origin::Nostr,
        },
        probe_tags: Vec::new(),
    }
}

/// D122 measurement, index side, at production size: synthetic documents shaped like
/// releases ([`release`]) with probe tags on a share of them, then the
/// probe filters from common to rare, and the app's filter-sheet facet set (20 facets since
/// D125). Ignored (minutes to
/// build); env `MAGNETAR_BENCH_DOCS` (default 1 800 000), `MAGNETAR_BENCH_PROBED` (per mille
/// probed, default 100).
#[test]
#[ignore]
fn probe_filters_at_scale_in_memory() {
    let n: u64 = std::env::var("MAGNETAR_BENCH_DOCS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_800_000);
    let probed: u64 = std::env::var("MAGNETAR_BENCH_PROBED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let dir = temp_index_dir();
    let idx = SearchIndex::open(&dir, "probe-bench").unwrap();
    assert_eq!(idx.begin_build(0).unwrap(), "");
    let t = Instant::now();
    let mut with_probe = 0u64;
    let mut chunk = Vec::with_capacity(5000);
    for i in 0..n {
        let mut d = release(i);
        d.probe_tags = probe_tags_for(i, probed);
        if !d.probe_tags.is_empty() {
            with_probe += 1;
            // Probes exist only on DHT rows.
            if d.origin == Origin::Nostr {
                d.origin = Origin::Both;
            }
        }
        chunk.push(d);
        if chunk.len() == 5000 {
            let cursor = chunk.last().unwrap().infohash.clone();
            idx.add_build_chunk(std::mem::take(&mut chunk), &cursor, false)
                .unwrap();
        }
    }
    if let Some(last) = chunk.last() {
        let cursor = last.infohash.clone();
        idx.add_build_chunk(chunk, &cursor, false).unwrap();
    }
    idx.finish_build(0).unwrap();
    eprintln!(
        "built {n} docs ({with_probe} probed) in {:.1} s",
        t.elapsed().as_secs_f64()
    );
    // The app's sheet refresh (SearchViewModel.facets): category, origin, the nine name
    // facets of FACET_FIELDS, then the nine probe facets (six of D122, three of D125): 20.
    let fields: Vec<String> = [
        "category",
        "origin",
        "language",
        "subtitles",
        "resolution",
        "source",
        "codec",
        "hdr",
        "audio",
        "genre",
        "media_kind",
    ]
    .into_iter()
    .map(str::to_string)
    .chain(PROBE_FACETS.iter().map(|f| f.to_string()))
    .collect();
    for (name, sq) in probe_queries() {
        let iq = index_query(&sq, &sq.text, 0, None);
        let mut times = Vec::new();
        let mut total = 0;
        for _ in 0..7 {
            let t = Instant::now();
            total = idx.search(&iq).unwrap().total;
            times.push(t.elapsed());
        }
        times.sort();
        let mut facet_times = Vec::new();
        for _ in 0..3 {
            let t = Instant::now();
            idx.facet_set(&iq, &fields, &[20]).unwrap().unwrap();
            facet_times.push(t.elapsed());
        }
        facet_times.sort();
        eprintln!(
            "{name:>44}: {total:>8} hits, search p50 {:>7.2} ms max {:>7.2} ms, {} facets p50 {:>7.2} ms",
            ms(times[3]),
            ms(times[6]),
            fields.len(),
            ms(facet_times[1]),
        );
    }
    drop(idx);
    let _ = std::fs::remove_dir_all(&dir);
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

// ---------------------------------------------------------------- file kinds (D137, D138)

/// One probed file: label, size, verified, and the picture height of a video file.
fn fk_file(i: u32, label: &str, size: u64, verified: bool, height: Option<u32>) -> ProbeFile {
    ProbeFile {
        i,
        size,
        label: label.into(),
        confidence: 97,
        verified,
        video: height.map(|h| ProbeVideo {
            container: "matroska".into(),
            video: vec![ProbeVideoTrack {
                codec: "hevc".into(),
                height: Some(h),
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A probe as `probes::finish` writes it: the tags of `summary_of(files)` and the files.
async fn fk_probe(s: &PgStore, n: u64, files: Vec<ProbeFile>) {
    let summary = magnetar_server::probes::summary_of(&files);
    let tags: Vec<&str> = summary.tags.iter().map(String::as_str).collect();
    probe_row(s, n, &tags, serde_json::to_value(&files).unwrap()).await;
}

/// The D137 corpus: 21 MKV 1080p + unverified SRT; 22 MP4 2160p; 23 ZIP + NSIS installer +
/// plain PE; 24 a .NET assembly only; 25 EPUB + PDF; 26 a DHT row never probed. 31–34 hold
/// 16 distinct labels each ("manykinds"), for the facet sizes.
async fn fk_corpus(s: &PgStore) {
    for (n, title) in [
        (21, "filekind one"),
        (22, "filekind two"),
        (23, "filekind three"),
        (24, "filekind four"),
        (25, "filekind five"),
        (26, "filekind six never probed"),
    ] {
        dht_row(s, n, title, "video").await;
    }
    fk_probe(
        s,
        21,
        vec![
            fk_file(0, "video.mkv", 9000, true, Some(1080)),
            fk_file(1, "subtitle.srt", 10, false, None),
        ],
    )
    .await;
    fk_probe(s, 22, vec![fk_file(0, "video.mp4", 9000, true, Some(2160))]).await;
    fk_probe(
        s,
        23,
        vec![
            fk_file(0, "archive.zip", 9000, true, None),
            fk_file(1, "exe.pe.nsis", 500, true, None),
            fk_file(2, "exe.pe", 400, false, None),
        ],
    )
    .await;
    fk_probe(s, 24, vec![fk_file(0, "exe.pe.dotnet", 700, true, None)]).await;
    fk_probe(
        s,
        25,
        vec![
            fk_file(0, "doc.epub", 700, true, None),
            fk_file(1, "doc.pdf", 600, true, None),
        ],
    )
    .await;
    let many: Vec<&str> = sniff::label::LABELS
        .iter()
        .step_by(5)
        .take(64)
        .map(|l| l.id)
        .collect();
    for (k, chunk) in many.chunks(16).enumerate() {
        let n = 31 + k as u64;
        dht_row(s, n, &format!("manykinds {n}"), "other").await;
        let files = chunk
            .iter()
            .enumerate()
            .map(|(i, l)| fk_file(i as u32, l, 100 + i as u64, true, None))
            .collect();
        fk_probe(s, n, files).await;
    }
}

/// D137: what the file-kind filter selects: a group matches any of its labels, a label only itself
/// (`exe.pe` is not `exe.pe.dotnet`), every probed file counts (verified or not, largest or not),
/// AND with the other probe filters; facet counts of both levels leave out their own filter;
/// `sizes` lifts the per-field cap.
#[tokio::test]
async fn file_kinds_filter() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    fk_corpus(s).await;
    let ix = TestIndex::of(s).await;
    let fk = |v: &[&str]| SearchQuery {
        probe_file_kinds: v.iter().map(|s| s.to_string()).collect(),
        ..q("filekind")
    };
    let cases: Vec<(&str, SearchQuery, Vec<u64>)> = vec![
        ("none", q("filekind"), vec![21, 22, 23, 24, 25, 26]),
        ("group exe", fk(&["exe"]), vec![23, 24]),
        ("label exe.pe, not exe.pe.dotnet", fk(&["exe.pe"]), vec![23]),
        ("label exe.pe.dotnet", fk(&["exe.pe.dotnet"]), vec![24]),
        ("unverified, not largest", fk(&["subtitle"]), vec![21]),
        ("group video", fk(&["video"]), vec![21, 22]),
        (
            "group and label, any of",
            fk(&["doc.epub", "archive"]),
            vec![23, 25],
        ),
        ("case and spaces", fk(&[" VIDEO.MKV "]), vec![21]),
        ("unknown value matches nothing", fk(&["nope"]), vec![]),
        ("a label's prefix is no group", fk(&["video.mk"]), vec![]),
        (
            "AND with probe_res",
            SearchQuery {
                probe_resolutions: vec!["2160p".into()],
                ..fk(&["video"])
            },
            vec![22],
        ),
        (
            "browse: a file-kind filter turns the D76 rule off",
            SearchQuery {
                probe_file_kinds: vec!["exe".into()],
                // The "manykinds" rows are `other`.
                categories: vec![Category::Video],
                ..q("")
            },
            vec![23, 24],
        ),
    ];
    for (name, query, want) in cases {
        let a = s.search(&query, NOW).await.unwrap();
        assert_eq!(hashes(&a), set(&want), "{name}");
        assert_eq!(a.total, want.len() as u64, "total, {name}");
    }
    // The cap: 400 distinct values at most.
    let too_many = SearchQuery {
        probe_file_kinds: (0..401).map(|i| format!("x.y{i}")).collect(),
        ..q("filekind")
    };
    let e = s.search(&too_many, NOW).await.unwrap_err();
    assert!(e.to_string().contains("at most 400"), "{e}");
    // Facets: its own filter left out (both levels), the other facets filtered by it.
    let fields: Vec<String> = vec!["probe_file_kind".into(), "probe_resolution".into()];
    let set_of = |f: &magnetar_core::api::FacetsResponse| -> BTreeSet<(String, u64)> {
        f.counts
            .iter()
            .map(|c| (c.value.clone(), c.count))
            .collect()
    };
    let r = s
        .facet_set(&fk(&["exe"]), &fields, 100)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.total, 2);
    let want: BTreeSet<(String, u64)> = [
        ("video", 2),
        ("video.mkv", 1),
        ("video.mp4", 1),
        ("subtitle", 1),
        ("subtitle.srt", 1),
        ("archive", 1),
        ("archive.zip", 1),
        ("exe", 2),
        ("exe.pe", 1),
        ("exe.pe.nsis", 1),
        ("exe.pe.dotnet", 1),
        ("doc", 1),
        ("doc.epub", 1),
        ("doc.pdf", 1),
    ]
    .iter()
    .map(|(v, n)| (v.to_string(), *n))
    .collect();
    assert_eq!(
        set_of(&r.facets[0]),
        want,
        "file kinds: own filter left out"
    );
    assert!(
        r.facets[1].counts.is_empty(),
        "resolution filtered by the file kind (no video in 23, 24)"
    );
    // With a label selected, the counts of every group and label stay (disjunctive).
    let r = s
        .facet_set(&fk(&["exe.pe"]), &fields, 100)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set_of(&r.facets[0]), want);
    // Sizes: one field asks for more than the shared `size`.
    let all = q("");
    let all = SearchQuery {
        text: String::new(),
        origins: vec!["dht".into()],
        ..all
    };
    let distinct: BTreeSet<String> = {
        let mut v = BTreeSet::new();
        for l in sniff::label::LABELS.iter().step_by(5).take(64) {
            v.insert(l.id.to_string());
            v.insert(sniff::label::group_of(l.id).to_string());
        }
        for x in [
            "video",
            "video.mkv",
            "video.mp4",
            "subtitle",
            "subtitle.srt",
            "archive",
            "archive.zip",
            "exe",
            "exe.pe",
            "exe.pe.nsis",
            "exe.pe.dotnet",
            "doc",
            "doc.epub",
            "doc.pdf",
        ] {
            v.insert(x.to_string());
        }
        v
    };
    assert!(distinct.len() > 40, "{}", distinct.len());
    let small = s.facet_set(&all, &fields, 40).await.unwrap().unwrap();
    assert_eq!(small.facets[0].counts.len(), 40);
    let sizes = [("probe_file_kind".to_string(), 400u32)]
        .into_iter()
        .collect();
    let big = s
        .facet_set_sized(&all, &fields, 40, &sizes)
        .await
        .unwrap()
        .unwrap();
    let got: BTreeSet<String> = big.facets[0]
        .counts
        .iter()
        .map(|c| c.value.clone())
        .collect();
    assert_eq!(got, distinct, "every value with a count");
    assert!(big.facets[1].counts.len() <= 40);
    // The cap stays 200 on another field whatever `sizes` says (nothing to see with this
    // corpus but the call succeeds), 512 on the file kinds.
    let sizes = [
        ("probe_file_kind".to_string(), 100_000u32),
        ("probe_resolution".to_string(), 100_000),
    ]
    .into_iter()
    .collect();
    assert!(
        s.facet_set_sized(&all, &fields, 40, &sizes)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(search_index::max_facet_values("probe_file_kind"), 512);
    assert_eq!(search_index::max_facet_values("probe_resolution"), 200);
    // The query string of GET /api/v1/search.
    let parsed = magnetar_server::api::parse_search_query(Some(
        "probe_file_kind=Video,archive.zip&probe_file_kind=exe.pe",
    ))
    .unwrap();
    assert_eq!(
        parsed.probe_file_kinds,
        vec!["video", "archive.zip", "exe.pe"]
    );
    drop(ix);
}

/// D137: `/health` lists `probe_file_kinds`.
#[tokio::test]
async fn health_lists_probe_file_kinds() {
    use magnetar_core::api::{Health, features};
    assert!(features::ALL.contains(&features::PROBE_FILE_KINDS));
    let Some(db) = test_db().await else { return };
    let base = spawn_server(&db.store).await;
    let h: Health = magnetar_core::http::client(Duration::from_secs(20))
        .unwrap()
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(h.features.iter().any(|f| f == features::PROBE_FILE_KINDS));
}

/// D137: the catalogue needs the token, lists the 15 groups in order with every label of the
/// registry; `GET /api/v1/facets?field=probe_file_kind&size=400` is capped per field.
#[tokio::test]
async fn file_kind_catalogue_shape_and_auth() {
    use magnetar_core::api::FileKindCatalogue;
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    fk_corpus(s).await;
    let ix = TestIndex::of(s).await;
    let base = spawn_server(s).await;
    let http = magnetar_core::http::client(Duration::from_secs(20)).unwrap();
    let url = format!("{base}/api/v1/probe/file-kinds");
    assert_eq!(http.get(&url).send().await.unwrap().status(), 401);
    let resp = http.get(&url).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let raw: serde_json::Value = resp.json().await.unwrap();
    let c: FileKindCatalogue = serde_json::from_value(raw.clone()).unwrap();
    let ids: Vec<&str> = c.groups.iter().map(|g| g.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "video", "audio", "subtitle", "image", "doc", "text", "archive", "disc", "exe",
            "package", "game", "gamedata", "model", "font", "misc"
        ]
    );
    assert_eq!(c.groups[4].name, "Documents and e-books");
    let labels: usize = c.groups.iter().map(|g| g.labels.len()).sum();
    assert_eq!(
        labels,
        sniff::label::LABELS.len(),
        "every label, misc included"
    );
    let mkv = &c.groups[0].labels[0];
    assert_eq!(
        (mkv.id.as_str(), mkv.name.as_str()),
        ("video.mkv", "Matroska video")
    );
    assert_eq!(mkv.extensions, ["mkv", "mk3d"]);
    assert!(c.groups.iter().all(|g| {
        g.labels
            .iter()
            .all(|l| l.id.starts_with(&format!("{}.", g.id)))
    }));
    // The exact JSON keys of the contract.
    let g0 = &raw["groups"][0];
    assert!(g0["id"].is_string() && g0["name"].is_string() && g0["labels"].is_array());
    let l0 = &g0["labels"][0];
    assert!(l0["id"].is_string() && l0["name"].is_string() && l0["extensions"].is_array());
    // GET facets with a size above 200: the file-kind cap is 512.
    let f: magnetar_core::api::FacetsResponse = http
        .get(format!(
            "{base}/api/v1/facets?field=probe_file_kind&size=400&origin=dht"
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(f.counts.len() > 40, "{}", f.counts.len());
    // POST facets with `sizes`.
    let body = serde_json::json!({"query": {"origins": ["dht"], "min_trust": 0},
        "fields": ["probe_file_kind", "probe_resolution"], "size": 5,
        "sizes": {"probe_file_kind": 400}});
    let set: FacetSet = http
        .post(format!("{base}/api/v1/facets"))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(set.facets[0].counts.len(), f.counts.len());
    // 401 values: 400 invalid.
    let many: Vec<String> = (0..401).map(|i| format!("x.y{i}")).collect();
    let resp = http
        .get(format!(
            "{base}/api/v1/search?probe_file_kind={}",
            many.join(",")
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let e: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(e["error"], "invalid");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("probe_file_kind: at most 400 values")
    );
    drop(ix);
}
