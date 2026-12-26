//! `magnetar_server::db::tmdb` (`common::test_db`), against a TMDB in this process.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use magnetar_core::model::MediaKind;
use magnetar_server::db::enrich::{ImdbAdoption, media_by_id, media_for_torrent};
use magnetar_server::db::pools::Pools;
use magnetar_server::db::tmdb::{Tmdb, load_extras};
use magnetar_server::media_lock;
use magnetar_server::tmdb::{Job, NEGATIVE_SECS, PURGE_SECS, REFRESH_SECS, SRC_IMDB, TmdbConfig};
use serde_json::json;
use sqlx::{Executor, PgPool};

use crate::common::fixtures::*;
use crate::common::*;

const FAKE_TOKEN: &str = "eyJfake.read.token";
/// A v3 key goes in the query and not in a header.
const V3_KEY: &str = "0123456789abcdef0123456789abcdef";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n not much of a picture";

#[derive(Clone, Default)]
struct Fake {
    log: Arc<Mutex<Vec<String>>>,
    /// The next call for a film is told to wait a second.
    throttle: Arc<AtomicBool>,
    /// Everything answers a web page.
    broken: Arc<AtomicBool>,
}

impl Fake {
    fn calls(&self, prefix: &str) -> usize {
        let log = self.log.lock().unwrap();
        log.iter().filter(|p| p.starts_with(prefix)).count()
    }

    fn total(&self) -> usize {
        self.log.lock().unwrap().len()
    }

    fn seen(&self, what: String, q: &RawQuery, h: &HeaderMap) -> Option<Response> {
        let q = q.0.clone().unwrap_or_default();
        let bearer = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
        let known = bearer == Some(&format!("Bearer {FAKE_TOKEN}")) || q.contains(V3_KEY);
        self.log.lock().unwrap().push(format!("{what}?{q}"));
        if !known {
            return Some(StatusCode::UNAUTHORIZED.into_response());
        }
        self.broken
            .load(Ordering::Relaxed)
            .then(|| "<html>upstream error</html>".into_response())
    }
}

async fn find(
    State(f): State<Fake>,
    Path(id): Path<String>,
    q: RawQuery,
    h: HeaderMap,
) -> Response {
    if let Some(r) = f.seen(format!("find/{id}"), &q, &h) {
        return r;
    }
    let (movie, tv) = match id.as_str() {
        "tt1375666" => (json!([{"id": 27205}]), json!([])),
        "tt0944947" => (json!([]), json!([{"id": 1399}])),
        _ => (json!([]), json!([])),
    };
    axum::Json(json!({"movie_results": movie, "tv_results": tv, "tv_episode_results": []}))
        .into_response()
}

/// Films: 438631 is tt1160419 (Dune), 693134 tt5000002, 222 tt0000222, 333 more than a number of
/// ours holds; 999 does not exist; the others have no IMDb id.
async fn movie(State(f): State<Fake>, Path(id): Path<u32>, q: RawQuery, h: HeaderMap) -> Response {
    if let Some(r) = f.seen(format!("movie/{id}"), &q, &h) {
        return r;
    }
    if f.throttle.swap(false, Ordering::Relaxed) {
        return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "1")]).into_response();
    }
    let imdb = match id {
        438_631 => json!("tt1160419"),
        693_134 => json!("tt5000002"),
        222 => json!("tt0000222"),
        333 => json!("tt4000000000"),
        999 => return StatusCode::NOT_FOUND.into_response(),
        11 => json!(""),
        _ => json!(null),
    };
    axum::Json(json!({
        "id": id, "title": format!("Film {id}"), "overview": "Cobb steals secrets.",
        "imdb_id": imdb, "poster_path": format!("/{id}.png"),
        "translations": {"translations": [
            {"iso_639_1": "fr", "iso_3166_1": "FR",
             "data": {"title": "Inception", "overview": "Dom Cobb est un voleur."}}
        ]}
    }))
    .into_response()
}

/// Shows: the IMDb id only when it was asked for.
async fn tv(State(f): State<Fake>, Path(id): Path<u32>, q: RawQuery, h: HeaderMap) -> Response {
    if let Some(r) = f.seen(format!("tv/{id}"), &q, &h) {
        return r;
    }
    let mut body = json!({
        "id": id, "name": "Game of Thrones", "overview": "Seven noble families.",
        "poster_path": "/got.png", "translations": {"translations": []}
    });
    if q.0.unwrap_or_default().contains("external_ids") {
        body["external_ids"] = json!({"imdb_id": "tt0944947"});
    }
    axum::Json(body).into_response()
}

async fn season(
    State(f): State<Fake>,
    Path((id, n)): Path<(u32, u32)>,
    q: RawQuery,
    h: HeaderMap,
) -> Response {
    if let Some(r) = f.seen(format!("season/{id}/{n}"), &q, &h) {
        return r;
    }
    axum::Json(json!({"episodes": [
        {"episode_number": 1, "name": "Winter Is Coming"},
        {"episode_number": 2, "name": "The Kingsroad"}
    ]}))
    .into_response()
}

async fn image(State(f): State<Fake>, Path(file): Path<String>) -> Response {
    f.log.lock().unwrap().push(format!("image/{file}"));
    ([(header::CONTENT_TYPE, "image/png")], PNG).into_response()
}

/// A client, its TMDB, and the folder of its images, removed at the end.
struct Setup {
    t: Arc<Tmdb>,
    cfg: TmdbConfig,
    fake: Fake,
    dir: PathBuf,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn setup(db: &TestDb, token: &str, langs: &[&str]) -> Setup {
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/3/find/{id}", get(find))
        .route("/3/movie/{id}", get(movie))
        .route("/3/tv/{id}", get(tv))
        .route("/3/tv/{id}/season/{n}", get(season))
        .route("/t/p/w342/{file}", get(image))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = std::env::temp_dir().join(format!("magnetar-db-tmdb-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = TmdbConfig {
        token: token.into(),
        langs: langs.iter().map(|l| l.to_string()).collect(),
        rps: 50,
        image_dir: dir.clone(),
        prefetch_per_hour: 60,
        api_base: format!("{base}/3"),
        image_base: format!("{base}/t/p"),
    };
    Setup {
        // Not `db.pools()`: the media lock is one for all tests, and some hold it for longer than the
        // crawl pool waits.
        t: Tmdb::new(
            cfg.clone(),
            Pools {
                user: db.pool().clone(),
                crawl: db.pool().clone(),
            },
        )
        .unwrap(),
        cfg,
        fake,
        dir,
    }
}

const LANGS: [&str; 2] = ["en-US", "fr-FR"];

/// A row of `media`: kind, IMDb id, TMDB film, TMDB show, title.
async fn title(
    pool: &PgPool,
    (kind, imdb, movie, tv): (&str, Option<i32>, Option<i32>, Option<i32>),
    title: &str,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO media (kind, imdb, tmdb_movie, tmdb_tv, title, year, votes)
         VALUES ($1, $2, $3, $4, $5, 2021, 1000) RETURNING id",
    )
    .bind(kind)
    .bind(imdb)
    .bind(movie)
    .bind(tv)
    .bind(title)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Torrent `n`, linked to a title.
async fn release(pool: &PgPool, n: u64, media: i64, se: Option<(i32, i32)>, sure: f32) -> i64 {
    let id = dht_torrent(pool, n, &format!("Release {n}"), &[("a.mkv", 1)]).await;
    sqlx::query(
        "INSERT INTO torrent_media (torrent_id, media_id, season, episode, method, confidence,
                                    matcher_version)
         VALUES ($1, $2, $3, $4, 'itag', $5, 1)",
    )
    .bind(id)
    .bind(media)
    .bind(se.map(|s| s.0))
    .bind(se.map(|s| s.1))
    .bind(sure)
    .execute(pool)
    .await
    .unwrap();
    id
}

fn job(media_id: i64) -> Job {
    Job {
        media_id,
        season: None,
    }
}

type Row = (String, Option<i32>, String, Option<i32>, Option<i32>);

/// Kind, IMDb id, title, TMDB film, votes; None when the row is gone.
async fn row(pool: &PgPool, id: i64) -> Option<Row> {
    sqlx::query_as("SELECT kind, imdb, title, tmdb_movie, votes FROM media WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn answers_are_kept_and_not_asked_for_again() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    // A language twice: one row, and no error.
    let s = setup(&db, FAKE_TOKEN, &["en-US", "fr-FR", "en-US"]).await;
    let (t, fake) = (&s.t, &s.fake);
    let now = magnetar_core::now();

    let film = title(pool, ("movie", Some(1_375_666), None, None), "Inception").await;
    fake.throttle.store(true, Ordering::Relaxed);
    let started = Instant::now();
    let r = t.refresh(job(film), now).await.unwrap();
    assert_eq!(r.tmdb, Some((MediaKind::Movie, 27_205)));
    assert!(r.details && r.poster && !r.season && r.imdb.is_none());
    assert!(started.elapsed() >= Duration::from_millis(900), "it waited");
    assert_eq!(
        [
            fake.calls("find/"),
            fake.calls("movie/"),
            fake.calls("image/")
        ],
        [1, 2, 1]
    );
    assert_eq!(row(pool, film).await.unwrap().3, Some(27_205));
    let x = load_extras(pool, film).await.unwrap();
    assert_eq!(x.details.len(), 2);
    let (fr, at) = &x.details["fr-FR"];
    assert_eq!(fr.overview.as_deref(), Some("Dom Cobb est un voleur."));
    assert_eq!(*at, now);
    let file = t.image_file(&x.image.unwrap().0);
    assert_eq!(std::fs::read(&file).unwrap(), PNG);

    let n = t.requests();
    let r = t.refresh(job(film), now).await.unwrap();
    assert!(!r.details && !r.poster);
    assert_eq!(t.requests(), n);
    // Too old: the details and the image again, the id is known.
    let r = t.refresh(job(film), now + REFRESH_SECS).await.unwrap();
    assert!(r.details && r.poster);
    assert_eq!(fake.calls("find/"), 1);

    let show = title(pool, ("series", Some(944_947), None, None), "GoT").await;
    let wanted = Job {
        media_id: show,
        season: Some(1),
    };
    let r = t.refresh(wanted, now).await.unwrap();
    assert_eq!(r.tmdb, Some((MediaKind::Series, 1399)));
    assert!(r.details && r.season && r.poster);
    assert_eq!(
        fake.calls("season/1399/1"),
        3,
        "one per configured language"
    );

    // Unknown to TMDB: asked once, and again after a month.
    let none = title(pool, ("movie", Some(1), None, None), "Nothing").await;
    for _ in 0..2 {
        assert_eq!(t.refresh(job(none), now).await.unwrap().tmdb, None);
    }
    assert_eq!(fake.calls("find/tt0000001"), 1);
    t.refresh(job(none), now + NEGATIVE_SECS).await.unwrap();
    assert_eq!(fake.calls("find/tt0000001"), 2);

    // Half a year: rows and files go, and nothing younger.
    assert_eq!(t.purge(now + PURGE_SECS).await.unwrap(), (0, 0));
    let left = "SELECT count(*) FROM media_extra";
    let rows: i64 = sqlx::query_scalar(left).fetch_one(pool).await.unwrap();
    let late = now + REFRESH_SECS + PURGE_SECS + 1;
    assert_eq!(t.purge(late).await.unwrap(), (rows as u64, 1));
    assert!(!file.exists());
}

/// A title that another row holds the TMDB id of keeps the answer only; one that disappears while
/// TMDB answers keeps nothing, and neither is an error.
#[tokio::test]
async fn a_taken_id_and_a_lost_title_are_no_errors() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let s = setup(&db, FAKE_TOKEN, &LANGS).await;
    let now = magnetar_core::now();
    title(pool, ("movie", Some(5), Some(27_205), None), "Holder").await;
    let film = title(pool, ("movie", Some(1_375_666), None, None), "Inception").await;
    let r = s.t.refresh(job(film), now).await.unwrap();
    assert_eq!(r.tmdb, Some((MediaKind::Movie, 27_205)));
    assert_eq!(row(pool, film).await.unwrap().3, None);
    let mut m = media_by_id(pool, film).await.unwrap().unwrap();
    s.t.decorate(&mut m, now).await;
    assert_eq!(m.tmdb, Some((MediaKind::Movie, 27_205)));

    // The id waits for the media lock (D46); the title goes meanwhile.
    let show = title(pool, ("series", Some(944_947), None, None), "GoT").await;
    let mut lock = pool.begin().await.unwrap();
    media_lock::lock(&mut lock).await.unwrap();
    let (r, ()) = tokio::join!(s.t.refresh(job(show), now), async {
        db.until_someone_blocked().await;
        sqlx::query("DELETE FROM media WHERE id = $1")
            .bind(show)
            .execute(&mut *lock)
            .await
            .unwrap();
        lock.commit().await.unwrap();
    });
    assert_eq!(r.unwrap().tmdb, Some((MediaKind::Series, 1399)));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM media_extra WHERE media_id = $1")
        .bind(show)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

/// The crawl pool waits 5 s for the media lock. An id that could not be written then is asked for
/// again: its answer is not kept without it.
#[tokio::test]
async fn an_id_that_was_not_written_is_asked_for_again() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let s = setup(&db, FAKE_TOKEN, &LANGS).await;
    let hasty = Tmdb::new(s.cfg.clone(), db.pools().await).unwrap();
    let now = magnetar_core::now();
    let dune = title(pool, ("movie", None, Some(438_631), None), "Dune").await;
    let inception = title(pool, ("movie", Some(1_375_666), None, None), "Inception").await;
    let mut lock = pool.begin().await.unwrap();
    media_lock::lock(&mut lock).await.unwrap();
    let (a, b) = tokio::join!(
        hasty.refresh(job(dune), now),
        hasty.refresh(job(inception), now)
    );
    for r in [a, b] {
        let e = r.unwrap_err().to_string();
        assert!(e.contains("lock timeout"), "{e}");
    }
    lock.commit().await.unwrap();
    assert_eq!(row(pool, dune).await.unwrap().1, None);
    assert_eq!(row(pool, inception).await.unwrap().3, None);

    // The backfill for the one, the next view for the other.
    assert_eq!(s.t.backfill_candidates(now, 0, 10).await.unwrap(), [dune]);
    let r = s.t.backfill_imdb(now, u64::MAX).await.unwrap();
    assert_eq!((r.checked, r.set), (1, 1));
    assert_eq!(row(pool, dune).await.unwrap().1, Some(1_160_419));
    s.t.refresh(job(inception), now).await.unwrap();
    assert_eq!(row(pool, inception).await.unwrap().3, Some(27_205));
    assert_eq!(s.fake.calls("find/"), 2);
}

/// A view never waits for TMDB: it shows what is there and asks for the rest.
#[tokio::test]
async fn a_view_is_decorated_the_next_time() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let s = setup(&db, FAKE_TOKEN, &LANGS).await;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let workers = s.t.spawn_workers(stopped.clone());
    assert!(s.t.spawn_workers(stopped).is_empty(), "once");
    let show = title(pool, ("series", Some(944_947), None, None), "GoT").await;
    let id = release(pool, 1, show, Some((1, 2)), 1.0).await;
    let now = magnetar_core::now();
    let view = || async {
        let mut m = media_for_torrent(pool, id).await.unwrap().unwrap();
        s.t.decorate(&mut m, now).await;
        m
    };
    let first = view().await;
    assert_eq!((first.overview, first.episode_title), (None, None));
    let t0 = Instant::now();
    let m = loop {
        let m = view().await;
        let x = load_extras(pool, show).await.unwrap();
        if m.episode_title.is_some() && x.image.is_some() && x.seasons.len() == 2 {
            break m;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "never: {m:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(m.overview.as_deref(), Some("Seven noble families."));
    assert_eq!(m.episode_title.as_deref(), Some("The Kingsroad"));
    assert_eq!(m.tmdb, Some((MediaKind::Series, 1399)));
    assert_eq!(m.poster, Some(format!("/api/v1/media/{show}/poster")));

    let n = s.fake.total();
    let (i, file) = s.t.poster(show, now).await.unwrap().unwrap();
    assert_eq!((i.content_type.as_str(), s.fake.total()), ("image/png", n));
    // The file was lost: downloaded again.
    std::fs::remove_file(&file).unwrap();
    assert!(s.t.poster(show, now).await.unwrap().is_some());
    assert_eq!(
        (std::fs::read(&file).unwrap().as_slice(), s.fake.total()),
        (PNG, n + 1)
    );
    assert!(s.t.poster(1 << 40, now).await.unwrap().is_none());
    view().await;
    assert_eq!(s.fake.total(), n + 1, "everything is there");
    stop.send(true).unwrap();
    for w in workers {
        w.await.unwrap();
    }
}

#[tokio::test]
async fn titles_found_lately_are_asked_for_ahead() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let s = setup(&db, FAKE_TOKEN, &LANGS).await;
    let now = magnetar_core::now();
    let one = title(pool, ("movie", Some(1_375_666), None, None), "Inception").await;
    let two = title(pool, ("series", Some(944_947), None, None), "GoT").await;
    let unsure = title(pool, ("movie", Some(7), None, None), "Unsure").await;
    let no_id = title(pool, ("anime", None, None, None), "No id").await;
    let old = title(pool, ("movie", Some(8), None, None), "Old").await;
    for (n, m, c) in [
        (1, one, 1.0),
        (2, one, 1.0),
        (3, two, 0.5),
        (4, unsure, 0.4),
        (5, no_id, 1.0),
        (6, old, 1.0),
    ] {
        release(pool, n, m, None, c).await;
    }
    sqlx::query(
        "UPDATE torrent_media SET matched_at = now() - interval '8 days' WHERE media_id = $1",
    )
    .bind(old)
    .execute(pool)
    .await
    .unwrap();
    let next = || async { s.t.prefetch_candidates(now, 10).await.unwrap() };
    assert_eq!(next().await, [one, two]);
    s.t.refresh(job(one), now).await.unwrap();
    assert_eq!(next().await, [two]);
}

/// D48: a row that came from a TMDB link learns its IMDb id, and joins the row that has it.
#[tokio::test]
async fn a_title_learns_its_imdb_id() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let s = setup(&db, FAKE_TOKEN, &LANGS).await;
    let now = magnetar_core::now();
    let keep = title(pool, ("movie", Some(1_160_419), None, None), "Dune").await;
    let gone = title(pool, ("movie", None, Some(438_631), None), "Dune").await;
    let a = release(pool, 1, keep, None, 1.0).await;
    let b = release(pool, 2, gone, None, 1.0).await;
    pool.execute("DELETE FROM search_changes").await.unwrap();
    let r = s.t.refresh(job(gone), now).await.unwrap();
    assert_eq!(r.imdb, Some(ImdbAdoption::Merged(keep)));
    assert!(!s.fake.log.lock().unwrap()[0].contains("external_ids"));
    assert_eq!(row(pool, gone).await, None);
    assert_eq!(row(pool, keep).await.unwrap().3, Some(438_631));
    for id in [a, b] {
        let m = media_for_torrent(pool, id).await.unwrap().unwrap();
        assert_eq!(m.media_id, keep);
    }
    let queued: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT torrent_id FROM search_changes")
        .fetch_all(pool)
        .await
        .unwrap();
    assert!(queued.contains(&b), "{queued:?}");

    // In the dataset: its fields come with the id.
    pool.execute(
        "INSERT INTO imdb_titles (id, title_type, title, year, votes, genres)
         VALUES (5000002, 1, 'Dune: Part Two', 2024, 650000, '{Drama}')",
    )
    .await
    .unwrap();
    let part2 = title(pool, ("movie", None, Some(693_134), None), "Dune Part Two").await;
    let r = s.t.refresh(job(part2), now).await.unwrap();
    assert_eq!(r.imdb, Some(ImdbAdoption::Set));
    assert_eq!(
        row(pool, part2).await.unwrap(),
        (
            "movie".into(),
            Some(5_000_002),
            "Dune: Part Two".into(),
            Some(693_134),
            Some(650_000)
        )
    );
    // Not in it: the id alone. A show's comes with its external ids.
    let show = title(pool, ("series", None, None, Some(1399)), "Thrones").await;
    let r = s.t.refresh(job(show), now).await.unwrap();
    assert_eq!(r.imdb, Some(ImdbAdoption::Set));
    let (_, imdb, name, _, _) = row(pool, show).await.unwrap();
    assert_eq!((imdb, name.as_str()), (Some(944_947), "Thrones"));
    assert_eq!(s.t.refresh(job(show), now).await.unwrap().imdb, None);

    // Rows of the anime matcher are left alone, on either side.
    let anime = title(pool, ("anime", None, Some(222), None), "Anime").await;
    assert_eq!(s.t.refresh(job(anime), now).await.unwrap().imdb, None);
    assert_eq!(row(pool, anime).await.unwrap().1, None);
    pool.execute("DELETE FROM media WHERE kind = 'anime'")
        .await
        .unwrap();
    let held = title(pool, ("anime", Some(222), None, None), "Anime").await;
    let film = title(pool, ("movie", None, Some(222), None), "Its film").await;
    let r = s.t.refresh(job(film), now).await.unwrap();
    assert_eq!(r.imdb, Some(ImdbAdoption::Skipped));
    assert!(row(pool, held).await.is_some());
    assert_eq!(row(pool, film).await.unwrap().1, None);
    // An id that no column can hold is none.
    let huge = title(pool, ("movie", None, Some(333), None), "Huge").await;
    assert_eq!(s.t.refresh(job(huge), now).await.unwrap().imdb, None);
}

#[tokio::test]
async fn the_backfill_goes_on_and_does_not_ask_twice() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let s = setup(&db, FAKE_TOKEN, &LANGS).await;
    let (t, fake) = (&s.t, &s.fake);
    let now = magnetar_core::now();
    title(pool, ("movie", Some(1_160_419), None, None), "Dune").await;
    title(pool, ("anime", None, Some(5), None), "Anime").await;
    let mut rows = Vec::new();
    for tmdb in [1, 438_631, 693_134, 999, 11] {
        rows.push(title(pool, ("movie", None, Some(tmdb), None), "x").await);
    }
    // Fresh details do not say what their IMDb id was: asked all the same.
    t.refresh(job(rows[4]), now).await.unwrap();
    sqlx::query("DELETE FROM media_extra WHERE source = $1")
        .bind(SRC_IMDB)
        .execute(pool)
        .await
        .unwrap();
    let before = fake.total();
    let a = t.backfill_imdb(now, 2).await.unwrap();
    assert_eq!((a.checked, a.done, a.no_imdb, a.merged), (2, false, 1, 1));
    let b = t.backfill_imdb(now, u64::MAX).await.unwrap();
    assert_eq!((b.checked, b.done, b.failed), (3, true, 0));
    assert_eq!((b.set, b.no_imdb), (1, 2));
    assert_eq!((fake.total() - before, fake.calls("movie/11?")), (5, 2));
    let c = t.backfill_imdb(now, u64::MAX).await.unwrap();
    assert_eq!((c.checked, c.done, fake.total() - before), (0, true, 5));
    let later = now + NEGATIVE_SECS + 1;
    assert_eq!(
        t.backfill_candidates(later, 0, 100).await.unwrap(),
        [rows[0], rows[3], rows[4]]
    );

    // TMDB is out of order: it stops after a few and tries them all again later.
    for tmdb in 20..30 {
        title(pool, ("movie", None, Some(tmdb), None), "x").await;
    }
    fake.broken.store(true, Ordering::Relaxed);
    let before = fake.total();
    t.backfill_imdb(now, u64::MAX).await.unwrap_err();
    assert_eq!(fake.total() - before, 5);
    fake.broken.store(false, Ordering::Relaxed);
    let r = t.backfill_imdb(now, u64::MAX).await.unwrap();
    assert_eq!((r.checked, r.no_imdb), (10, 10));

    // An id that the database refuses is not asked for at every run (D110).
    pool.execute("ALTER TABLE media ADD CONSTRAINT media_poison CHECK (imdb <> 222)")
        .await
        .unwrap();
    title(pool, ("movie", None, Some(222), None), "x").await;
    for (checked, failed) in [(1, 1), (0, 0)] {
        let r = t.backfill_imdb(now, u64::MAX).await.unwrap();
        assert_eq!((r.checked, r.failed), (checked, failed));
    }
}

/// A v3 key is part of the address, which a reqwest error shows.
#[tokio::test]
async fn the_key_is_in_no_error() {
    let Some(db) = test_db().await else { return };
    let s = setup(&db, V3_KEY, &LANGS).await;
    s.fake.broken.store(true, Ordering::Relaxed);
    let film = title(db.pool(), ("movie", Some(9), None, None), "x").await;
    let e = s.t.refresh(job(film), NOW).await.unwrap_err();
    assert!(s.fake.log.lock().unwrap()[0].contains(V3_KEY));
    let text = format!("{e} {e:?}");
    assert!(
        !text.contains(V3_KEY) && !text.contains("api_key"),
        "{text}"
    );
}
