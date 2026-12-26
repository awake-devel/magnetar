//! D48: a TMDB-only row that learns its IMDb id: the fields it takes and what the search shows. The
//! merge rules are in `db_tmdb`. Against a TMDB in this process; needs MAGNETAR_TEST_DATABASE_URL.

use crate::common;

use axum::extract::Path;
use axum::routing::get;
use common::fixtures::*;
use common::*;
use magnetar_core::model::MediaKind;
use magnetar_core::query::SearchQuery;
use magnetar_server::db::enrich::{ImdbAdoption, media_by_id};
use magnetar_server::db::pools::Pools;
use magnetar_server::db::tmdb::Tmdb;
use magnetar_server::tmdb::{Job, TmdbConfig, imdb_from_details};
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;

async fn row(
    pool: &PgPool,
    imdb: Option<i32>,
    tmdb_movie: Option<i32>,
    rating: Option<f32>,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO media (kind, imdb, tmdb_movie, title, year, rating, votes)
         VALUES ('movie', $1, $2, 'Dune', 2021, $3, 900000) RETURNING id",
    )
    .bind(imdb)
    .bind(tmdb_movie)
    .bind(rating)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The TMDB client against a server in this process: every movie is IMDb title tt1160419.
async fn tmdb_for(pool: &PgPool) -> Arc<Tmdb> {
    let app = axum::Router::new().route(
        "/3/movie/{id}",
        get(async |Path(id): Path<u32>| {
            axum::Json(json!({"id": id, "title": "Dune", "imdb_id": "tt1160419",
                              "translations": {"translations": []}}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = std::env::temp_dir().join(format!("magnetar-tmdb-{:016x}", rand::random::<u64>()));
    let cfg = TmdbConfig {
        token: "eyJfake.read.token".into(),
        langs: vec!["en-US".into()],
        rps: 50,
        image_dir: dir,
        prefetch_per_hour: 0,
        api_base: format!("{base}/3"),
        image_base: format!("{base}/t/p"),
    };
    // Not `db.pools()`: the media lock is one for all tests.
    Tmdb::new(
        cfg,
        Pools {
            user: pool.clone(),
            crawl: pool.clone(),
        },
    )
    .unwrap()
}

/// A TMDB-only row that learns an IMDb id of the dataset takes every field of that title.
#[tokio::test]
async fn an_adopted_imdb_id_brings_every_field_of_the_dataset() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let t = tmdb_for(pool).await;
    sqlx::query(
        "INSERT INTO imdb_titles (id, title_type, title, original_title, year, end_year,
                                  runtime_min, genres, rating, votes)
         VALUES (1160419, 4, 'Dune: The Series', 'Dune, la serie', 2024, 2027, 66,
                 '{Action,Adventure,Drama}', 8.4, 650000)",
    )
    .execute(pool)
    .await
    .unwrap();
    let id = row(pool, None, Some(438_631), None).await;
    let job = Job {
        media_id: id,
        season: None,
    };
    let r = t.refresh(job, magnetar_core::now()).await.unwrap();
    assert_eq!(r.imdb, Some(ImdbAdoption::Set));
    let m = media_by_id(pool, id).await.unwrap().unwrap();
    assert_eq!(
        (m.kind, m.imdb.as_deref(), m.title.as_str()),
        (MediaKind::Series, Some("tt1160419"), "Dune: The Series")
    );
    assert_eq!(m.original_title.as_deref(), Some("Dune, la serie"));
    assert_eq!((m.year, m.end_year), (Some(2024), Some(2027)));
    assert_eq!((m.rating, m.votes), (Some(8.4), Some(650_000)));
    assert_eq!(m.runtime_min, Some(66));
    assert_eq!(m.genres, ["Action", "Adventure", "Drama"]);
}

/// Releases split across the IMDb row and a TMDB-only row of the same film are one title in the
/// search after the merge.
#[tokio::test]
async fn a_merged_title_is_one_in_the_search() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let t = tmdb_for(pool).await;

    let keep = row(pool, Some(1_160_419), None, Some(8.0)).await;
    let gone = row(pool, None, Some(438_631), None).await;
    for n in 1..=4 {
        let id = dht_torrent(
            pool,
            n,
            &format!("Dune.2021.part{n}.1080p"),
            &[("a.mkv", 1)],
        )
        .await;
        sqlx::query(
            "INSERT INTO torrent_media (torrent_id, media_id, method, confidence, matcher_version)
             VALUES ($1, $2, 'itag', 1, 1)",
        )
        .bind(id)
        .bind(if n <= 2 { keep } else { gone })
        .execute(pool)
        .await
        .unwrap();
    }
    // Built before the merge: the documents of 3 and 4 carry the TMDB-only row.
    let ix = TestIndex::of(&db.store).await;
    let find = async |text: String| {
        let q = SearchQuery {
            text,
            min_trust: Some(0),
            descending: true,
            ..Default::default()
        };
        ix.search(&q, NOW).await.unwrap()
    };
    assert_eq!(find(format!("media:{gone}")).await.total, 2);

    let job = Job {
        media_id: gone,
        season: None,
    };
    let r = t.refresh(job, magnetar_core::now()).await.unwrap();
    assert_eq!(r.imdb, Some(ImdbAdoption::Merged(keep)));
    assert_eq!(find(format!("media:{gone}")).await.total, 0);
    let page = find(format!("media:{keep}")).await;
    assert_eq!(page.total, 4);
    assert!(
        page.hits
            .iter()
            .all(|h| h.media_id == Some(keep) && h.media_rating == Some(8.0)),
        "{:?}",
        page.hits
    );
    assert_eq!(find("tmdb:movie:438631".into()).await.total, 4);
}

#[test]
fn imdb_id_from_details_bodies() {
    let id = |v| imdb_from_details(&v);
    assert_eq!(id(json!({"imdb_id": "tt1160419"})), Some(1_160_419));
    assert_eq!(
        id(json!({"external_ids": {"imdb_id": "tt0944947"}})),
        Some(944_947)
    );
    assert_eq!(id(json!({"imdb_id": ""})), None);
    assert_eq!(id(json!({"imdb_id": null})), None);
    assert_eq!(id(json!({"imdb_id": "nm0000206"})), None);
    assert_eq!(id(json!({})), None);
}
