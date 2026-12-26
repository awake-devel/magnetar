//! TMDB decoration (D42) as the API serves it, against a TMDB in this process. The client itself is
//! in `db_tmdb`. Needs MAGNETAR_TEST_DATABASE_URL.

use crate::common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use common::fixtures::*;
use common::*;
use magnetar_core::model::{MediaKind, TorrentDetail};
use magnetar_server::db::pools::Pools;
use magnetar_server::db::tmdb::Tmdb;
use magnetar_server::tmdb::TmdbConfig;
use magnetar_server::{AppState, PgStore};
use serde_json::json;
use sqlx::PgPool;

/// 1x1 PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, 0x49, 0x48, 0x44, 0x52, 0, 0, 0,
    1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0a, 0x49, 0x44, 0x41, 0x54,
    0x78, 0x9c, 0x63, 0, 1, 0, 0, 5, 0, 1, 0x0d, 0x0a, 0x2d, 0xb4, 0, 0, 0, 0, 0x49, 0x45, 0x4e,
    0x44, 0xae, 0x42, 0x60, 0x82,
];

#[derive(Clone, Default)]
struct Fake {
    log: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    fn calls(&self, prefix: &str) -> usize {
        let log = self.log.lock().unwrap();
        log.iter().filter(|p| p.starts_with(prefix)).count()
    }

    fn total(&self) -> usize {
        self.log.lock().unwrap().len()
    }

    fn answer(&self, what: String, body: serde_json::Value) -> Response {
        self.log.lock().unwrap().push(what);
        axum::Json(body).into_response()
    }
}

async fn find(State(f): State<Fake>, Path(id): Path<String>) -> Response {
    let tv = json!([{"id": 1399}]);
    f.answer(
        format!("find/{id}"),
        json!({"movie_results": [], "tv_results": tv, "tv_episode_results": []}),
    )
}

async fn tv(State(f): State<Fake>, Path(id): Path<u32>) -> Response {
    f.answer(
        format!("tv/{id}"),
        json!({"id": id, "name": "Game of Thrones", "overview": "Seven noble families.",
               "poster_path": "/got.png", "translations": {"translations": []}}),
    )
}

async fn season(State(f): State<Fake>, Path((id, n)): Path<(u32, u32)>) -> Response {
    f.answer(
        format!("season/{id}/{n}"),
        json!({"episodes": [
            {"episode_number": 1, "name": "Winter Is Coming"},
            {"episode_number": 2, "name": "The Kingsroad"}
        ]}),
    )
}

async fn image(State(f): State<Fake>, Path(file): Path<String>) -> Response {
    f.log.lock().unwrap().push(format!("image/{file}"));
    ([(header::CONTENT_TYPE, "image/png")], PNG).into_response()
}

/// A server with TMDB on, its workers running, and the folder of its images, removed at the end.
struct Served {
    base: String,
    t: Arc<Tmdb>,
    fake: Fake,
    http: reqwest::Client,
    dir: PathBuf,
    _stop: tokio::sync::watch::Sender<bool>,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

async fn served(store: &PgStore) -> Served {
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/3/find/{id}", get(find))
        .route("/3/tv/{id}", get(tv))
        .route("/3/tv/{id}/season/{n}", get(season))
        .route("/t/p/w342/{file}", get(image))
        .with_state(fake.clone());
    let tmdb = serve(app).await;
    let dir = std::env::temp_dir().join(format!("magnetar-tmdb-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = TmdbConfig {
        token: "eyJfake.read.token".into(),
        langs: vec!["en-US".into()],
        rps: 50,
        image_dir: dir.clone(),
        prefetch_per_hour: 60,
        api_base: format!("{tmdb}/3"),
        image_base: format!("{tmdb}/t/p"),
    };
    // Not `db.pools()`: the media lock is one for all tests, and some hold it for longer than the
    // crawl pool waits.
    let pool = store.pools().crawl.clone();
    let pools = Pools {
        user: pool.clone(),
        crawl: pool,
    };
    let t = Tmdb::new(cfg, pools).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    t.spawn_workers(stopped);
    let state = AppState::new(Arc::new(store.clone()), TOKEN).with_tmdb(Some(t.clone()));
    Served {
        base: serve(magnetar_server::router(state)).await,
        t,
        fake,
        http: magnetar_core::http::client(Duration::from_secs(20)).unwrap(),
        dir,
        _stop: stop,
    }
}

impl Served {
    async fn detail(&self, n: u64) -> TorrentDetail {
        self.http
            .get(format!("{}/api/v1/torrents/{}", self.base, ih(n)))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

/// A title with an IMDb id and a torrent `n` linked to it. Returns the title's id.
async fn linked(pool: &PgPool, n: u64, name: &str, sure: f32) -> i64 {
    let id = dht_torrent(pool, n, name, &[("a.mkv", 1)]).await;
    let media: i64 = sqlx::query_scalar(
        "INSERT INTO media (kind, imdb, title, year, votes)
         VALUES ('series', 944947, 'Game of Thrones', 2011, 1000) RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO torrent_media (torrent_id, media_id, season, episode, method, confidence,
                                    matcher_version)
         VALUES ($1, $2, 1, 2, 'itag', $3, 1)",
    )
    .bind(id)
    .bind(media)
    .bind(sure)
    .execute(pool)
    .await
    .unwrap();
    media
}

#[tokio::test]
async fn a_detail_is_decorated_lazily_and_the_poster_is_served() {
    let Some(db) = test_db().await else { return };
    let show = linked(db.pool(), 77, "Game.of.Thrones.S01E02.1080p", 1.0).await;
    let s = served(&db.store).await;

    // The first view has the matcher's data only: it never waits for TMDB.
    let d = s.detail(77).await;
    let m = d.media.expect("media");
    assert_eq!(
        (&m.overview, &m.poster, &m.episode_title),
        (&None, &None, &None)
    );
    assert_eq!(
        (m.title.as_str(), m.season, m.episode),
        ("Game of Thrones", Some(1), Some(2))
    );
    assert_eq!(d.summary.media_title.as_deref(), Some("Game of Thrones"));
    let deadline = Instant::now() + Duration::from_secs(20);
    let m = loop {
        let m = s.detail(77).await.media.unwrap();
        if m.episode_title.is_some() && m.poster.is_some() {
            break m;
        }
        assert!(Instant::now() < deadline, "never decorated: {m:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(m.overview.as_deref(), Some("Seven noble families."));
    assert_eq!(m.episode_title.as_deref(), Some("The Kingsroad"));
    assert_eq!(m.tmdb, Some((MediaKind::Series, 1399)));
    let poster = m.poster.unwrap();
    assert_eq!(poster, format!("/api/v1/media/{show}/poster"));
    // The poster field appears with the details; the worker downloads the image right after.
    while s.fake.calls("image/") == 0 {
        assert!(Instant::now() < deadline, "poster never downloaded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let url = format!("{}{poster}", s.base);
    let r = s.http.get(&url).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    // Waits for a download that is still being stored.
    let r = s.http.get(&url).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], "image/png");
    let cache = r.headers()[header::CACHE_CONTROL].to_str().unwrap();
    assert!(cache.starts_with("private"), "{cache}");
    let etag = r.headers()[header::ETAG].clone();
    assert_eq!(r.bytes().await.unwrap().as_ref(), PNG);
    let r = s
        .http
        .get(&url)
        .bearer_auth(TOKEN)
        .header(header::IF_NONE_MATCH, etag)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
    // Served from the cache: TMDB is not asked again.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let calls = s.fake.total();
    s.detail(77).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.fake.total(), calls);

    let r = s
        .http
        .get(format!("{}/api/v1/media/999999/poster", s.base))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_low_confidence_link_is_neither_shown_nor_decorated() {
    let Some(db) = test_db().await else { return };
    // Below MIN_DISPLAY_CONFIDENCE (0.5): kept for review, hidden everywhere.
    linked(db.pool(), 77, "family.holiday.2019.mp4", 0.3).await;
    let s = served(&db.store).await;
    let d = s.detail(77).await;
    assert!(d.media.is_none(), "{:?}", d.media);
    assert_eq!(
        (
            d.summary.media_title,
            d.summary.media_year,
            d.summary.media_kind
        ),
        (None, None, None)
    );
    let ahead = s.t.prefetch_candidates(magnetar_core::now(), 10).await;
    assert!(ahead.unwrap().is_empty());
    // Nothing queued: TMDB is never contacted for a hidden match.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.fake.total(), 0);

    // The same link at a confidence that is shown.
    sqlx::query("UPDATE torrent_media SET confidence = 0.5")
        .execute(db.pool())
        .await
        .unwrap();
    let m = s.detail(77).await.media.expect("shown at 0.5");
    assert_eq!(m.title, "Game of Thrones");
}
