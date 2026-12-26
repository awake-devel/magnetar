//! TMDB answers in `media_extra`, kept under 6 months (D42, D48).
//!
//! Requests, parsing and decoration are [`crate::tmdb`]'s. TMDB is asked by id only, for titles that a
//! matcher found; nothing here waits for it but the background tasks. What it teaches about ids goes to
//! the shared row of `media`, under the media lock like every write to that table (D46). `now` is a
//! parameter: the ages of the answers are the subject here.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use magnetar_core::enrich::MIN_DISPLAY_CONFIDENCE;
use magnetar_core::error::{Error, Result};
use magnetar_core::model::{MediaInfo, MediaKind};
use serde::Serialize;
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{PgConnection, PgPool};
use tokio::sync::{mpsc, watch};

use super::enrich::{ImdbAdoption, adopt_tmdb_imdb, one_torrent};
use super::pools::{Pools, repeat_on_deadlock};
use super::types::Imdb;
use crate::db::errors::db;
use crate::db::errors::error_class;
use crate::media_lock;
use crate::tmdb::{
    BACKFILL_BATCH, BACKFILL_DELAY, BACKFILL_EVERY, BACKFILL_MAX_FAILURES, BackfillReport, Client,
    ExtraRow, Extras, ImageRef, ImdbSeen, Job, NEGATIVE_SECS, PREFETCH_TICK, PURGE_EVERY,
    PURGE_SECS, QUEUE, REFRESH_SECS, REQUEUE_SECS, SRC_DETAILS, SRC_FIND, SRC_IMAGE, SRC_IMDB,
    TmdbConfig, WORKERS, apply_extras, find_from_body, imdb_from_details, remove_unreferenced,
    season_from_body, season_source, texts_from_details,
};

/// Matched this recently: the prefetch asks for it.
const PREFETCH_SECS: i64 = 7 * 86_400;

/// Every answer of TMDB about a title.
pub async fn load_extras(pool: &PgPool, media_id: i64) -> sqlx::Result<Extras> {
    let rows: Vec<ExtraRow> = sqlx::query_as(
        "SELECT source, lang, doc AS json, extract(epoch FROM fetched_at)::bigint AS fetched_at
         FROM media_extra WHERE media_id = $1 AND source LIKE 'tmdb%'",
    )
    .bind(media_id)
    .fetch_all(pool)
    .await?;
    Ok(Extras::from_rows(rows))
}

/// One answer, per language (`""`: it has none), as rows of `media_extra`.
struct Answer<'a> {
    source: &'a str,
    langs: Vec<&'a str>,
    docs: Vec<Json<Value>>,
    now: i64,
}

impl<'a> Answer<'a> {
    fn new<T: Serialize>(source: &'a str, docs: &[(&'a str, &T)], now: i64) -> Result<Self> {
        // The first wins: a language can be configured twice, and a row is written once per statement.
        let mut by_lang: BTreeMap<&str, Json<Value>> = BTreeMap::new();
        for (lang, v) in docs {
            let v = serde_json::to_value(v).map_err(|e| Error::Other(e.to_string()))?;
            by_lang.entry(lang).or_insert(Json(v));
        }
        let (langs, docs) = by_lang.into_iter().unzip();
        Ok(Self {
            source,
            langs,
            docs,
            now,
        })
    }

    /// Keep it. A title that is gone (merged into another row meanwhile) keeps nothing.
    async fn put(&self, conn: &mut PgConnection, media_id: i64) -> sqlx::Result<()> {
        sqlx::query(
            "WITH m AS MATERIALIZED (SELECT id FROM media WHERE id = $1 FOR KEY SHARE)
             INSERT INTO media_extra (media_id, source, lang, doc, fetched_at)
             SELECT m.id, $2, u.lang, u.doc, to_timestamp($5)
             FROM m, unnest($3::text[], $4::jsonb[]) AS u (lang, doc)
             ORDER BY u.lang
             ON CONFLICT (media_id, source, lang)
             DO UPDATE SET doc = EXCLUDED.doc, fetched_at = EXCLUDED.fetched_at",
        )
        .bind(media_id)
        .bind(self.source)
        .bind(&self.langs)
        .bind(&self.docs)
        .bind(self.now as f64)
        .execute(conn)
        .await?;
        Ok(())
    }
}

/// Keep an answer that teaches nothing about the ids of its title.
async fn put_extra<T: Serialize>(
    pool: &PgPool,
    media_id: i64,
    source: &str,
    docs: &[(&str, &T)],
    now: i64,
) -> Result<()> {
    let answer = Answer::new(source, docs, now)?;
    let mut conn = pool.acquire().await.map_err(db)?;
    answer.put(&mut conn, media_id).await.map_err(db)
}

// An answer that teaches an id is kept in the transaction that writes the id: a kept answer is not
// asked for again for a month or more, and the write can fail (the crawl pool waits 5 s for the media
// lock).

/// Record the TMDB id of a title (it makes `tmdb:` searches find it) with the answer that gave it. A
/// title that has one of that kind keeps it, and an id that another row holds stays there: then the
/// answer is enough.
async fn learn_tmdb_id(
    pool: &PgPool,
    media_id: i64,
    kind: MediaKind,
    id: i32,
    answer: &Answer<'_>,
) -> sqlx::Result<()> {
    let sql = match kind {
        MediaKind::Movie => {
            "UPDATE media SET tmdb_movie = $2 WHERE id = $1 AND tmdb_movie IS NULL
               AND NOT EXISTS (SELECT 1 FROM media WHERE tmdb_movie = $2)"
        }
        _ => {
            "UPDATE media SET tmdb_tv = $2 WHERE id = $1 AND tmdb_tv IS NULL
               AND NOT EXISTS (SELECT 1 FROM media WHERE tmdb_tv = $2)"
        }
    };
    repeat_on_deadlock(|| async {
        let mut tx = pool.begin().await?;
        media_lock::lock(&mut tx).await?;
        sqlx::query(sql)
            .bind(media_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        answer.put(&mut tx, media_id).await?;
        tx.commit().await
    })
    .await
}

/// Give a title the IMDb id that TMDB says it has ([`adopt_tmdb_imdb`]), with the note that TMDB was
/// asked.
async fn learn_imdb_id(
    pool: &PgPool,
    media_id: i64,
    tt: Imdb,
    note: &Answer<'_>,
) -> sqlx::Result<ImdbAdoption> {
    let done = repeat_on_deadlock(|| async {
        let mut tx = pool.begin().await?;
        media_lock::lock(&mut tx).await?;
        let done = adopt_tmdb_imdb(&mut tx, media_id, tt).await?;
        note.put(&mut tx, media_id).await?;
        tx.commit().await?;
        Ok(done)
    })
    .await;
    if let Err(e) = &done
        && one_torrent(e)
    {
        // Refused, not late: without the note, a few such titles would end every backfill (D110).
        note.put(&mut *pool.acquire().await?, media_id).await?;
    }
    done
}

/// What a [`Tmdb::refresh`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refreshed {
    pub tmdb: Option<(MediaKind, u32)>,
    pub details: bool,
    pub season: bool,
    pub poster: bool,
    /// The title had no IMDb id, and TMDB gave one (D48).
    pub imdb: Option<ImdbAdoption>,
}

pub struct Tmdb {
    client: Client,
    pools: Pools,
    queue: mpsc::Sender<Job>,
    queue_rx: Mutex<Option<mpsc::Receiver<Job>>>,
    recent: Mutex<HashMap<Job, Instant>>,
}

impl Tmdb {
    pub fn new(cfg: TmdbConfig, pools: Pools) -> Result<Arc<Self>> {
        let (tx, rx) = mpsc::channel(QUEUE);
        Ok(Arc::new(Self {
            client: Client::new(cfg)?,
            pools,
            queue: tx,
            queue_rx: Mutex::new(Some(rx)),
            recent: Mutex::new(HashMap::new()),
        }))
    }

    /// Requests sent to TMDB since the start, retries and images included.
    pub fn requests(&self) -> u64 {
        self.client.requests()
    }

    pub fn image_file(&self, i: &ImageRef) -> PathBuf {
        self.client.image_file(i)
    }

    fn langs(&self) -> &[String] {
        &self.client.cfg.langs
    }

    /// Fill overview, poster and episode name from the cache, and queue a fetch when something is
    /// missing or older than [`REFRESH_SECS`]. Never waits for TMDB.
    pub async fn decorate(&self, m: &mut MediaInfo, now: i64) {
        let x = match load_extras(&self.pools.user, m.media_id).await {
            Ok(x) => x,
            Err(e) => {
                tracing::debug!("media_extra {}: {e}", m.media_id);
                return;
            }
        };
        apply_extras(m, &x, self.langs());
        let fresh = |at: i64| now - at < REFRESH_SECS;
        let details_ok = x.details_age().is_some_and(fresh)
            && self.langs().iter().all(|l| x.details.contains_key(l));
        let negative = x
            .find
            .as_ref()
            .is_some_and(|(f, at)| f.movie.is_none() && f.tv.is_none() && now - at < NEGATIVE_SECS);
        let season = m
            .season
            .filter(|_| m.episode.is_some() && m.kind != MediaKind::Movie);
        let season_ok = season.is_none_or(|s| {
            self.langs().iter().all(|l| {
                x.seasons
                    .get(&(s, l.clone()))
                    .is_some_and(|(_, at)| fresh(*at))
            })
        });
        if !negative && (!details_ok || !season_ok) {
            self.enqueue(Job {
                media_id: m.media_id,
                season,
            });
        }
    }

    /// Queue a fetch. False: it was queued a short while ago, or the queue is full.
    pub fn enqueue(&self, job: Job) -> bool {
        {
            let mut recent = self.recent.lock().unwrap();
            let window = Duration::from_secs(REQUEUE_SECS);
            if recent.get(&job).is_some_and(|t| t.elapsed() < window) {
                return false;
            }
            if recent.len() > 10_000 {
                recent.retain(|_, t| t.elapsed() < window);
            }
            recent.insert(job, Instant::now());
        }
        self.queue.try_send(job).is_ok()
    }

    /// Start the tasks that empty the queue (once).
    pub fn spawn_workers(
        self: &Arc<Self>,
        shutdown: watch::Receiver<bool>,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let Some(rx) = self.queue_rx.lock().unwrap().take() else {
            return Vec::new();
        };
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        (0..WORKERS)
            .map(|_| {
                let this = self.clone();
                let rx = rx.clone();
                let mut stop = shutdown.clone();
                tokio::spawn(async move {
                    loop {
                        let job = tokio::select! {
                            j = async { rx.lock().await.recv().await } => j,
                            _ = crate::daemons::stop_requested(&mut stop) => None,
                        };
                        let Some(job) = job else { break };
                        if let Err(e) = this.refresh(job, magnetar_core::now()).await {
                            tracing::warn!("tmdb media {}: {e}", job.media_id);
                        }
                    }
                })
            })
            .collect()
    }

    /// TMDB id of a title: its own, that of a kept `/find`, or that of a new one by its IMDb id.
    async fn resolve(
        &self,
        media_id: i64,
        now: i64,
        x: &Extras,
    ) -> Result<Option<(MediaKind, u32)>> {
        type Row = (String, Option<Imdb>, Option<i32>, Option<i32>);
        let row: Option<Row> =
            sqlx::query_as("SELECT kind, imdb, tmdb_movie, tmdb_tv FROM media WHERE id = $1")
                .bind(media_id)
                .fetch_optional(&self.pools.crawl)
                .await
                .map_err(db)?;
        let Some((kind, imdb, movie, tv)) = row else {
            return Ok(None);
        };
        let kind: MediaKind = kind.parse().unwrap_or(MediaKind::Movie);
        let pos = |v: Option<i32>| v.and_then(|v| u32::try_from(v).ok()).filter(|v| *v > 0);
        let pick = |movie: Option<u32>, tv: Option<u32>| match kind {
            MediaKind::Movie => movie
                .map(|i| (MediaKind::Movie, i))
                .or(tv.map(|i| (MediaKind::Series, i))),
            _ => tv
                .map(|i| (MediaKind::Series, i))
                .or(movie.map(|i| (MediaKind::Movie, i))),
        };
        if let Some(t) = pick(pos(movie), pos(tv)) {
            return Ok(Some(t));
        }
        if let Some((f, at)) = &x.find
            && (f.movie.is_some() || f.tv.is_some() || now - at < NEGATIVE_SECS)
        {
            return Ok(pick(f.movie, f.tv));
        }
        let Some(imdb) = imdb else { return Ok(None) };
        let body = self
            .client
            .get_json(&format!("/find/{imdb}"), &[("external_source", "imdb_id")])
            .await?
            .unwrap_or(Value::Null);
        let f = find_from_body(&body, kind);
        let pool = &self.pools.crawl;
        let found = pick(f.movie, f.tv);
        if let Some((k, id)) = found
            && let Ok(id) = i32::try_from(id)
        {
            let answer = Answer::new(SRC_FIND, &[("", &f)], now)?;
            learn_tmdb_id(pool, media_id, k, id, &answer)
                .await
                .map_err(db)?;
        } else {
            put_extra(pool, media_id, SRC_FIND, &[("", &f)], now).await?;
        }
        Ok(found)
    }

    /// Fetch what `job` needs that is missing or stale: at most one `/find`, one call for the details
    /// in every language, one per language for the season, one image.
    pub async fn refresh(&self, job: Job, now: i64) -> Result<Refreshed> {
        self.refresh_with(job, now, false).await
    }

    /// `backfill` (D48): the details in any case, for the IMDb id in them, and no image.
    async fn refresh_with(&self, job: Job, now: i64, backfill: bool) -> Result<Refreshed> {
        let pool = &self.pools.crawl;
        let x = load_extras(pool, job.media_id).await.map_err(db)?;
        let mut out = Refreshed::default();
        let Some((kind, id)) = self.resolve(job.media_id, now, &x).await? else {
            return Ok(out);
        };
        out.tmdb = Some((kind, id));
        let path_kind = match kind {
            MediaKind::Movie => "movie",
            _ => "tv",
        };
        let fresh = |at: i64| now - at < REFRESH_SECS;
        let same_target = x
            .any_details()
            .is_some_and(|t| t.tmdb_id == id && t.tmdb_kind == path_kind);
        let details_ok = same_target
            && x.details_age().is_some_and(fresh)
            && self.langs().iter().all(|l| x.details.contains_key(l));
        let mut poster_path = x
            .any_details()
            .filter(|_| same_target)
            .and_then(|t| t.poster_path.clone());
        if !details_ok || backfill {
            // A film's details carry its IMDb id; a show's is in its external ids.
            let append = match kind {
                MediaKind::Movie => "translations",
                _ => "translations,external_ids",
            };
            let body = self
                .client
                .get_json(
                    &format!("/{path_kind}/{id}"),
                    &[
                        ("language", self.langs()[0].as_str()),
                        ("append_to_response", append),
                    ],
                )
                .await?;
            if let Some(body) = &body {
                let texts = texts_from_details(body, path_kind, id, self.langs());
                poster_path = texts.first().and_then(|(_, t)| t.poster_path.clone());
                let docs: Vec<_> = texts.iter().map(|(l, t)| (l.as_str(), t)).collect();
                put_extra(pool, job.media_id, SRC_DETAILS, &docs, now).await?;
                out.details = true;
            }
            out.imdb = self.learn_imdb(job.media_id, body.as_ref(), now).await?;
            if let Some(ImdbAdoption::Merged(keep)) = out.imdb {
                // This row is gone and its answers with it: the row it joined needs them.
                if !backfill {
                    self.enqueue(Job {
                        media_id: keep,
                        season: job.season,
                    });
                }
                return Ok(out);
            }
        }
        if let Some(season) = job.season.filter(|_| kind != MediaKind::Movie) {
            let source = season_source(season);
            for lang in self.langs() {
                if x.seasons
                    .get(&(season, lang.clone()))
                    .is_some_and(|(_, at)| fresh(*at))
                {
                    continue;
                }
                let body = self
                    .client
                    .get_json(&format!("/tv/{id}/season/{season}"), &[("language", lang)])
                    .await?;
                // A season that TMDB does not have is kept as an empty one: not asked again soon.
                let s = body.as_ref().map(season_from_body).unwrap_or_default();
                put_extra(pool, job.media_id, &source, &[(lang, &s)], now).await?;
                out.season = true;
            }
        }
        if let Some(p) = poster_path.filter(|_| !backfill) {
            let cached = x
                .image
                .as_ref()
                .is_some_and(|(i, at)| i.path == p && fresh(*at) && self.image_file(i).is_file());
            if !cached {
                out.poster = self.download_poster(job.media_id, &p, now).await?.is_some();
            }
        }
        Ok(out)
    }

    /// Give a title without IMDb id the one of its details (`body`; None: TMDB has no such entry),
    /// and note that TMDB was asked ([`SRC_IMDB`]). Never on a row of kind `anime` (D48).
    async fn learn_imdb(
        &self,
        media_id: i64,
        body: Option<&Value>,
        now: i64,
    ) -> Result<Option<ImdbAdoption>> {
        let pool = &self.pools.crawl;
        let wanted: Option<bool> =
            sqlx::query_scalar("SELECT imdb IS NULL AND kind <> 'anime' FROM media WHERE id = $1")
                .bind(media_id)
                .fetch_optional(pool)
                .await
                .map_err(db)?;
        if wanted != Some(true) {
            return Ok(None);
        }
        let tt = body.and_then(imdb_from_details).and_then(Imdb::new);
        let seen = ImdbSeen {
            imdb: tt.map(|tt| tt.to_string()),
        };
        let Some(tt) = tt else {
            put_extra(pool, media_id, SRC_IMDB, &[("", &seen)], now).await?;
            return Ok(None);
        };
        let note = Answer::new(SRC_IMDB, &[("", &seen)], now)?;
        let done = learn_imdb_id(pool, media_id, tt, &note).await.map_err(db)?;
        tracing::debug!("tmdb: media {media_id} is {tt}: {done:?}");
        Ok(Some(done))
    }

    /// Titles with a TMDB id and no IMDb id that TMDB was not asked about lately, in order of id.
    pub async fn backfill_candidates(&self, now: i64, after: i64, limit: i64) -> Result<Vec<i64>> {
        sqlx::query_scalar(
            "SELECT m.id FROM media m
             WHERE m.imdb IS NULL AND (m.tmdb_movie IS NOT NULL OR m.tmdb_tv IS NOT NULL)
               AND m.kind <> 'anime' AND m.id > $1
               AND NOT EXISTS (SELECT 1 FROM media_extra e WHERE e.media_id = m.id
                   AND e.source = 'tmdb_imdb' AND e.fetched_at > to_timestamp($2))
             ORDER BY m.id LIMIT $3",
        )
        .bind(after)
        .bind((now - NEGATIVE_SECS) as f64)
        .bind(limit)
        .fetch_all(&self.pools.crawl)
        .await
        .map_err(db)
    }

    /// Ask for the details of at most `max` of them (D48). A title that was asked is noted or has its
    /// IMDb id, so the next run goes on where this one stopped. Too many failures in a row end it.
    pub async fn backfill_imdb(&self, now: i64, max: u64) -> Result<BackfillReport> {
        let mut rep = BackfillReport::default();
        let mut after = 0;
        let mut failures = 0;
        loop {
            let left = i64::try_from(max.saturating_sub(rep.checked)).unwrap_or(i64::MAX);
            if left == 0 {
                return Ok(rep);
            }
            let ids = self
                .backfill_candidates(now, after, BACKFILL_BATCH.min(left))
                .await?;
            if ids.is_empty() {
                rep.done = true;
                return Ok(rep);
            }
            for media_id in ids {
                after = media_id;
                rep.checked += 1;
                let job = Job {
                    media_id,
                    season: None,
                };
                match self.refresh_with(job, now, true).await {
                    Ok(r) => {
                        failures = 0;
                        match r.imdb {
                            Some(ImdbAdoption::Set) => rep.set += 1,
                            Some(ImdbAdoption::Merged(_)) => rep.merged += 1,
                            Some(ImdbAdoption::Skipped) => rep.skipped += 1,
                            None if r.tmdb.is_some() => rep.no_imdb += 1,
                            None => rep.skipped += 1,
                        }
                    }
                    Err(e) => {
                        rep.failed += 1;
                        failures += 1;
                        tracing::debug!("tmdb backfill: media {media_id}: {e}");
                        if failures >= BACKFILL_MAX_FAILURES {
                            return Err(Error::Other(format!(
                                "tmdb backfill: {failures} failures in a row, last: {e}"
                            )));
                        }
                    }
                }
            }
        }
    }

    async fn download_poster(
        &self,
        media_id: i64,
        path: &str,
        now: i64,
    ) -> Result<Option<ImageRef>> {
        let Some(i) = self.client.fetch_poster(path).await? else {
            return Ok(None);
        };
        put_extra(&self.pools.crawl, media_id, SRC_IMAGE, &[("", &i)], now).await?;
        Ok(Some(i))
    }

    /// The poster of a title. When only its address at TMDB is known, it is downloaded now.
    pub async fn poster(&self, media_id: i64, now: i64) -> Result<Option<(ImageRef, PathBuf)>> {
        let x = load_extras(&self.pools.user, media_id).await.map_err(db)?;
        let path = x.any_details().and_then(|t| t.poster_path.clone());
        if let Some((i, _)) = &x.image
            && path.as_deref().is_none_or(|p| p == i.path)
        {
            let f = self.image_file(i);
            if f.is_file() {
                return Ok(Some((i.clone(), f)));
            }
        }
        let Some(path) = path else { return Ok(None) };
        Ok(self.download_poster(media_id, &path, now).await?.map(|i| {
            let f = self.image_file(&i);
            (i, f)
        }))
    }

    /// Titles found lately that TMDB was not asked about, those with the most torrents first.
    pub async fn prefetch_candidates(&self, now: i64, limit: i64) -> Result<Vec<i64>> {
        sqlx::query_scalar(
            "SELECT tm.media_id FROM torrent_media tm JOIN media m ON m.id = tm.media_id
             WHERE tm.matched_at > to_timestamp($1) AND tm.confidence >= $5
               AND (m.imdb IS NOT NULL OR m.tmdb_movie IS NOT NULL OR m.tmdb_tv IS NOT NULL)
               AND NOT EXISTS (SELECT 1 FROM media_extra e WHERE e.media_id = tm.media_id
                   AND ((e.source = 'tmdb' AND e.fetched_at > to_timestamp($2))
                     OR (e.source = 'tmdb_find' AND e.fetched_at > to_timestamp($3))))
             GROUP BY tm.media_id
             ORDER BY count(*) DESC, max(m.votes) DESC NULLS LAST, max(tm.matched_at) DESC,
                      tm.media_id
             LIMIT $4",
        )
        .bind((now - PREFETCH_SECS) as f64)
        .bind((now - REFRESH_SECS) as f64)
        .bind((now - NEGATIVE_SECS) as f64)
        .bind(limit)
        .bind(MIN_DISPLAY_CONFIDENCE)
        .fetch_all(&self.pools.crawl)
        .await
        .map_err(db)
    }

    /// Delete what is older than [`PURGE_SECS`], and the image files that no row names: rows, files.
    pub async fn purge(&self, now: i64) -> Result<(u64, u64)> {
        let pool = &self.pools.crawl;
        let rows = purge_rows(pool, now).await.map_err(db)?;
        let keep: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT doc->>'sha256' FROM media_extra
             WHERE source = 'tmdb_image' AND doc ? 'sha256'",
        )
        .fetch_all(pool)
        .await
        .map_err(db)?;
        let keep: HashSet<String> = keep.into_iter().collect();
        let dir = self.client.cfg.image_dir.clone();
        let files = tokio::task::spawn_blocking(move || remove_unreferenced(&dir, &keep))
            .await
            .map_err(|e| Error::Other(e.to_string()))?;
        Ok((rows, files))
    }
}

/// Delete the answers older than [`PURGE_SECS`]. Needs no TMDB token: what was fetched with one
/// must go on time also after it was removed.
pub async fn purge_rows(pool: &PgPool, now: i64) -> sqlx::Result<u64> {
    let gone = sqlx::query(
        "DELETE FROM media_extra WHERE source LIKE 'tmdb%' AND fetched_at < to_timestamp($1)",
    )
    .bind((now - PURGE_SECS) as f64)
    .execute(pool)
    .await?;
    Ok(gone.rows_affected())
}

/// `serve` without a TMDB token: the rows alone, at the start and every [`PURGE_EVERY`]. The image
/// files stay until a token is set again ([`Tmdb::purge`], part of [`prefetch_loop`]): nothing
/// serves them meanwhile, and without a client nothing says that this directory is the cache of
/// this database.
pub async fn purge_loop(pool: PgPool, mut shutdown: watch::Receiver<bool>) {
    loop {
        match purge_rows(&pool, magnetar_core::now()).await {
            Ok(0) => {}
            Ok(rows) => tracing::info!("tmdb purge: {rows} rows older than 6 months"),
            Err(e) => tracing::warn!("tmdb purge: {}", error_class(&e)),
        }
        tokio::select! {
            _ = tokio::time::sleep(PURGE_EVERY) => {}
            _ = crate::daemons::stop_requested(&mut shutdown) => return,
        }
    }
}

/// Look for missing IMDb ids shortly after the start, then every [`BACKFILL_EVERY`] (D48).
pub async fn backfill_loop(tmdb: Arc<Tmdb>, mut shutdown: watch::Receiver<bool>) {
    let mut wait = BACKFILL_DELAY;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = crate::daemons::stop_requested(&mut shutdown) => return,
        }
        wait = BACKFILL_EVERY;
        let started = Instant::now();
        tokio::select! {
            r = tmdb.backfill_imdb(magnetar_core::now(), u64::MAX) => match r {
                Ok(r) if r.checked > 0 => tracing::info!(
                    checked = r.checked, set = r.set, merged = r.merged, no_imdb = r.no_imdb,
                    skipped = r.skipped, failed = r.failed,
                    "tmdb imdb backfill: done in {:.0} s", started.elapsed().as_secs_f64()
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!("{e}"),
            },
            _ = crate::daemons::stop_requested(&mut shutdown) => return,
        }
    }
}

/// Ask ahead for titles found lately, and delete what is 6 months old.
pub async fn prefetch_loop(tmdb: Arc<Tmdb>, mut shutdown: watch::Receiver<bool>) {
    // A sixth of an hour per turn.
    let per_turn = (i64::from(tmdb.client.cfg.prefetch_per_hour) + 5) / 6;
    let mut last_purge: Option<Instant> = None;
    loop {
        let now = magnetar_core::now();
        if last_purge.is_none_or(|t| t.elapsed() >= PURGE_EVERY) {
            match tmdb.purge(now).await {
                Ok((rows, files)) if rows + files > 0 => {
                    tracing::info!("tmdb purge: {rows} rows, {files} images older than 6 months")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("tmdb purge: {e}"),
            }
            last_purge = Some(Instant::now());
        }
        if per_turn > 0 {
            match tmdb.prefetch_candidates(now, per_turn).await {
                Ok(ids) => {
                    for media_id in ids {
                        tmdb.enqueue(Job {
                            media_id,
                            season: None,
                        });
                    }
                }
                Err(e) => tracing::debug!("tmdb prefetch: {e}"),
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(PREFETCH_TICK) => {}
            _ = crate::daemons::stop_requested(&mut shutdown) => return,
        }
    }
}
