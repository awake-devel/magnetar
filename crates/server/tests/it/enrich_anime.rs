//! Anime matching (D41) on a sample of real torrents, run by hand. Its tests on small data are in
//! `db_enrich_anime`.

use crate::common;

use std::path::PathBuf;

use clap::Parser;
use common::fixtures::*;
use common::*;
use magnetar_core::model::{Category, TorrentFile};
use magnetar_server::config::{Cli, Config};
use magnetar_server::db::enrich_anime::run_once;
use magnetar_server::enrich_anime::EXCLUDED_PATHS;

fn config(aod: &str, fribb: &str) -> Config {
    Cli::try_parse_from([
        "magnetar-server",
        "--anime-aod-url",
        aod,
        "--anime-fribb-url",
        fribb,
        "serve",
    ])
    .unwrap()
    .config
}

/// End-to-end measurement on a production sample (see docs/ENRICHMENT-ANIME.md §Results):
/// `MAGNETAR_ANIME_E2E=<dir>` with `aod.jsonl.zst`, `anime-list-full.json` and
/// `anime_all.tsv` (infohash, mal, anidb, anilist, category_path, title, largest file, pubkey;
/// exported with a read-only SELECT, ids only, no descriptions).
#[tokio::test]
#[ignore = "needs MAGNETAR_ANIME_E2E datasets"]
async fn e2e_production_sample() {
    let Ok(dir) = std::env::var("MAGNETAR_ANIME_E2E") else {
        eprintln!("SKIPPED (no MAGNETAR_ANIME_E2E)");
        return;
    };
    let dir = PathBuf::from(dir);
    let rows: Vec<Vec<String>> = std::fs::read_to_string(dir.join("anime_all.tsv"))
        .unwrap()
        .lines()
        .map(|l| l.split('\t').map(str::to_string).collect())
        .collect();
    let cfg = config(
        &dir.join("aod.jsonl.zst").to_string_lossy(),
        &dir.join("anime-list-full.json").to_string_lossy(),
    );
    for with_links in [false, true] {
        let Some(db) = test_db().await else { return };
        let pool = db.pool();
        // Accuracy: only torrents with a MAL link, links hidden. Coverage: every anime
        // torrent, with its links put back as a bare URL description.
        let sample: Vec<&Vec<String>> = rows
            .iter()
            .filter(|r| with_links || !r[1].is_empty())
            .collect();
        for (n, r) in (1..).zip(&sample) {
            let mut d = String::new();
            if with_links {
                for (link, id) in [
                    ("https://myanimelist.net/anime/", &r[1]),
                    ("https://anidb.net/anime/", &r[2]),
                    ("https://anilist.co/anime/", &r[3]),
                ] {
                    if !id.is_empty() {
                        d += &format!("{link}{id} ");
                    }
                }
            }
            let mut t = torrent(n, 1, NOW, n, &r[5]).cat(Category::Anime).desc(&d);
            t.p.infohash = r[0].clone();
            t.p.category_path = r[4].split(',').map(str::to_string).collect();
            if let Some(f) = r.get(6).filter(|f| !f.is_empty()) {
                t.p.files = vec![TorrentFile {
                    path: f.clone(),
                    size: None,
                }];
            }
            listing(pool, t).await;
        }
        age(pool).await;
        let t = std::time::Instant::now();
        let r = run_once(pool, &cfg, false).await.unwrap();
        let secs = t.elapsed().as_secs_f64();
        eprintln!(
            "{} rows, links {}: {}",
            sample.len(),
            with_links,
            serde_json::to_string(&r.matching).unwrap()
        );
        eprintln!("refresh {:?}, {secs:.1} s total", r.refresh);
        if with_links {
            let by: Vec<(String, i64)> = sqlx::query_as(
                "SELECT method, count(*) FROM torrent_media GROUP BY 1 ORDER BY 2 DESC",
            )
            .fetch_all(pool)
            .await
            .unwrap();
            let excluded: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT torrent_id) FROM listings WHERE category_path && $1::text[]",
            )
            .bind(
                EXCLUDED_PATHS
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>(),
            )
            .fetch_one(pool)
            .await
            .unwrap();
            eprintln!("coverage by method {by:?}; excluded (live-action, music, …) {excluded}");
        } else {
            // Accuracy against the hidden MAL link.
            let truth: std::collections::HashMap<&str, &str> = sample
                .iter()
                .map(|r| (r[0].as_str(), r[1].as_str()))
                .collect();
            let got: Vec<(String, Option<i32>, f32, String)> = sqlx::query_as(
                "SELECT encode(t.infohash, 'hex'), m.mal, tm.confidence, tm.method
                 FROM torrent_media tm
                 JOIN media m ON m.id = tm.media_id JOIN torrents t ON t.id = tm.torrent_id",
            )
            .fetch_all(pool)
            .await
            .unwrap();
            let mut ok = 0;
            let mut buckets: std::collections::BTreeMap<String, (u32, u32)> = Default::default();
            for (h, mal, conf, _) in &got {
                let good = mal.map(|m| m.to_string()).as_deref() == truth.get(h.as_str()).copied();
                ok += usize::from(good);
                let b = buckets
                    .entry(format!("{:.2}", (conf * 20.0).floor() / 20.0))
                    .or_default();
                if good {
                    b.0 += 1;
                } else {
                    b.1 += 1;
                }
            }
            let n = sample.len();
            eprintln!(
                "ACCURACY: correct {ok}/{n} ({:.1}%), wrong {} ({:.1}%), none {} ({:.1}%), precision {:.1}%",
                100.0 * ok as f64 / n as f64,
                got.len() - ok,
                100.0 * (got.len() - ok) as f64 / n as f64,
                n - got.len(),
                100.0 * (n - got.len()) as f64 / n as f64,
                100.0 * ok as f64 / got.len() as f64
            );
            eprintln!("by confidence floor (ok, wrong): {buckets:?}");
        }
    }
}
