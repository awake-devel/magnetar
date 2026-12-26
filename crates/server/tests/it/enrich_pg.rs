//! What the IMDb matcher links (D40), as the search and the media API show it. The matching itself
//! is in `db_enrich`, the dataset import in `db_enrich_imdb`. Needs MAGNETAR_TEST_DATABASE_URL.

use crate::common;
use crate::db_enrich_imdb::Files;

use std::io::Write as _;
use std::time::Duration;

use common::fixtures::*;
use common::*;
use magnetar_core::api::ApiClient;
use magnetar_core::model::{Category, MediaInfo, MediaKind};
use magnetar_core::query::SearchQuery;
use magnetar_core::store::{Store, keys};
use magnetar_server::db::enrich::{drain, media_for_torrent};
use magnetar_server::enrich::{EnrichConfig, imdb};
use sqlx::PgPool;

fn config(f: &Files) -> EnrichConfig {
    EnrichConfig {
        imdb: Some(f.cfg.clone()),
        refresh: Duration::from_secs(3600),
        fuzzy: true,
    }
}

fn itag(mut t: T, k: &str, v: &str) -> T {
    t.p.external_ids.push((k.into(), v.into()));
    t
}

fn q(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        min_trust: Some(0),
        descending: true,
        ..Default::default()
    }
}

/// Listed, and old enough for the follower.
async fn video(pool: &PgPool, t: T) -> i64 {
    let id = listing(pool, t.cat(Category::Video)).await.torrent_id;
    age(pool).await;
    id
}

async fn media(pool: &PgPool, id: i64) -> MediaInfo {
    media_for_torrent(pool, id)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("torrent {id} has no title"))
}

/// The search tokens of a title select its releases, the hits carry the title, the media API serves
/// them, and the index follows a torrent that moves to another row.
#[tokio::test]
async fn what_the_matcher_links_the_search_finds_and_the_api_serves() {
    let Some(db) = test_db().await else { return };
    let s = &db.store;
    let pool = db.pool();
    let f = Files::new();
    let cfg = config(&f);
    f.import(&db).await.unwrap();
    let t = |n: u64, title: &str| torrent(n, 100, NOW, n, title);

    let tagged = video(
        pool,
        itag(t(1, "The.Matrix.1999.1080p.BluRay"), "imdb", "tt0133093"),
    )
    .await;
    video(
        pool,
        t(2, "Matrix remux")
            .desc("https://www.imdb.com/title/tt0133093/ https://www.themoviedb.org/movie/603"),
    )
    .await;
    video(
        pool,
        itag(
            itag(t(3, "Matrix tagged"), "imdb", "tt0133093"),
            "tmdb",
            "movie:603",
        ),
    )
    .await;
    let some = video(
        pool,
        t(5, "Some.Movie.2020.1080p").desc("https://www.themoviedb.org/movie/777"),
    )
    .await;
    listing(
        pool,
        t(7, "[Group] Frieren - 04 [1080p]")
            .cat(Category::Anime)
            .desc("https://myanimelist.net/anime/52991"),
    )
    .await;
    let fargo = video(pool, t(8, "Fargo.S05E01.1080p.WEB.h264-ETHEL")).await;
    video(pool, t(9, "Fargo.S01E01.1080p.WEB")).await;
    video(pool, t(10, "Dune.2021.2160p.WEB-DL")).await;
    drain(pool, &cfg).await.unwrap().expect("a dataset");

    let matrix = media(pool, tagged).await.media_id;
    let ix = TestIndex::of(s).await;
    let page = ix.search(&q("imdb:tt0133093"), NOW).await.unwrap();
    let mut got: Vec<&str> = page.hits.iter().map(|h| h.infohash.as_str()).collect();
    got.sort_unstable();
    assert_eq!((got, page.total), (vec![&*ih(1), &*ih(2), &*ih(3)], 3));
    for h in &page.hits {
        assert_eq!(
            (h.media_title.as_deref(), h.media_year),
            (Some("The Matrix"), Some(1999)),
        );
    }
    let total = async |text: String| ix.search(&q(&text), NOW).await.unwrap().total;
    assert_eq!(total("imdb:tt0133093 remux".into()).await, 1);
    assert_eq!(total("tmdb:movie:777".into()).await, 1);
    assert_eq!(total("mal:52991".into()).await, 1);
    let series = media(pool, fargo).await.media_id;
    assert_eq!(total(format!("media:{series}")).await, 2);
    assert_eq!(total("imdb:tt7777777".into()).await, 0);
    let dune = ix.search(&q("dune"), NOW).await.unwrap();
    assert_eq!(dune.hits[0].media_title.as_deref(), Some("Dune: Part One"));

    // The trust threshold applies to the API's searches; these publishers have no trust.
    s.set_setting(keys::TRUST_THRESHOLD, "0").await.unwrap();
    let api = ApiClient::new(&spawn_server(s).await, Some(TOKEN.into())).unwrap();
    let page = api.media_torrents(matrix, 10, 0).await.unwrap();
    assert_eq!(page.total, 3);
    let d = api.torrent(&ih(3)).await.unwrap().unwrap();
    assert_eq!(d.summary.media_title.as_deref(), Some("The Matrix"));
    assert_eq!(d.media.unwrap().tmdb, Some((MediaKind::Movie, 603)));

    // A later listing names the IMDb title of the TMDB-only row: merged, and the index follows.
    let old = media(pool, some).await.media_id;
    assert_eq!(total(format!("media:{old}")).await, 1);
    let later = torrent(12, 105, NOW + 1, 5, "Some.Movie.2020.1080p")
        .desc("https://www.imdb.com/title/tt0234215/ https://www.themoviedb.org/movie/777");
    assert_eq!(video(pool, later).await, some);
    drain(pool, &cfg).await.unwrap().expect("a dataset");
    let new = media(pool, some).await.media_id;
    assert_ne!(new, old);
    ix.sync().await;
    let total = async |text: String| ix.search(&q(&text), NOW).await.unwrap().total;
    assert_eq!(total(format!("media:{old}")).await, 0);
    assert_eq!(total("imdb:tt0234215".into()).await, 1);
    assert_eq!(total("tmdb:movie:777".into()).await, 1);
}

/// A description's other link is not attached however often the same uploader repeats it. Pairs are
/// recorded beside the series, so two episodes' IMDb ids next to one TMDB show agree.
#[tokio::test]
async fn episodes_agree_on_the_show_they_are_paired_with() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    let cfg = config(&f);
    f.import(&db).await.unwrap();
    let all = async || {
        drain(pool, &cfg).await.unwrap().expect("a dataset");
    };

    let wrong = "https://www.imdb.com/title/tt0116282/ https://www.themoviedb.org/movie/275";
    for n in [16, 17] {
        let id = video(
            pool,
            torrent(n, 105, NOW, n, "Fargo.1996.remux").desc(wrong),
        )
        .await;
        all().await;
        assert_eq!(media(pool, id).await.tmdb, None, "torrent {n}");
    }

    let episode = itag(
        torrent(18, 105, NOW, 18, "Fargo.S01E01.1080p"),
        "imdb",
        "tt3593662",
    )
    .desc("https://www.themoviedb.org/tv/60622");
    let episode = video(pool, episode).await;
    let season = video(
        pool,
        torrent(19, 105, NOW, 19, "Fargo.S01.COMPLETE.1080p")
            .desc("https://www.imdb.com/title/tt2802850/ https://www.themoviedb.org/tv/60622"),
    )
    .await;
    all().await;
    let m = media(pool, season).await;
    assert_eq!(
        (m.media_id, m.tmdb),
        (
            media(pool, episode).await.media_id,
            Some((MediaKind::Series, 60622))
        )
    );
}

/// A row that a tag made before the dataset was there gets every field of its title at the import.
#[tokio::test]
async fn an_import_fills_every_field_of_a_title_in_use() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let f = Files::new();
    f.add_titles(
        "tt0000050\ttvSeries\tLong Show\tLa longue serie\t0\t2001\t2009\t45\tDrama,History\n",
    );
    let ratings = std::fs::File::create(f.cfg.path(imdb::RATINGS)).unwrap();
    let mut gz = flate2::write::GzEncoder::new(ratings, flate2::Compression::fast());
    gz.write_all(b"tconst\taverageRating\tnumVotes\ntt0000050\t8.4\t650000\n")
        .unwrap();
    gz.finish().unwrap();

    let t = torrent(1, 100, NOW, 1, "Long.Show.S01E01.1080p");
    let id = video(pool, itag(t, "imdb", "tt0000050")).await;
    let mut ids_only = config(&f);
    ids_only.imdb = None;
    drain(pool, &ids_only).await.unwrap();
    assert_eq!(media(pool, id).await.year, None);

    assert_eq!(f.import(&db).await.unwrap().media_refreshed, 1);
    let m = media(pool, id).await;
    assert_eq!(
        (m.kind, m.title.as_str(), m.original_title.as_deref()),
        (MediaKind::Series, "Long Show", Some("La longue serie"))
    );
    assert_eq!((m.year, m.end_year), (Some(2001), Some(2009)));
    assert_eq!((m.rating, m.votes), (Some(8.4), Some(650_000)));
    assert_eq!(m.runtime_min, Some(45));
    assert_eq!(m.genres, ["Drama", "History"]);
}
