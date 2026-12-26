//! Charts for the app (ARCHITECTURE.md D47, docs/STATS.md): breakdowns counted by the search
//! index's facets (cross-filtered like D44), the names and windows of the activity series, and
//! the caches of the answers, which are small and kept a minute or two. The series themselves,
//! the health summary and their loop are `crate::db::stats`.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use magnetar_core::api::{
    Breakdown, BreakdownRequest, BreakdownSet, Graph, StatsHealth, TimeseriesPoint, TimeseriesSet,
};
use magnetar_core::error::{Error, Result};

use crate::search_index::collect::FacetTally;
use crate::search_index::sorted_counts;
use crate::store::PgStore;

/// Counters (events per hour).
pub const TORRENTS_ADDED: &str = "torrents_added";
/// DHT crawl counters. `dht_torrents_added` comes from the insert trigger; the other four were
/// written by the server's own crawler until D156 and stay as series names (history, API).
pub const DHT_TORRENTS_ADDED: &str = "dht_torrents_added";
pub const DHT_HASHES_SEEN: &str = "dht_hashes_seen";
pub const DHT_FETCH_OK: &str = "dht_fetch_ok";
pub const DHT_FETCH_FAIL: &str = "dht_fetch_fail";
pub const DHT_BLOCKED: &str = "dht_blocked";
pub const RELAYS_DISCOVERED: &str = "relays_discovered";
pub const CRAWL_EVENTS: &str = "crawl_events";
pub const LIVENESS_CHECKS: &str = "liveness_checks";
/// Dicts fetched again for the probe backfill that gave a listed torrent its DHT row (D118): no
/// discoveries, so not in `dht_torrents_added`. Written by the statement that stores dicts
/// (`db::torrents`).
pub const PROBE_BACKFILL_DHT_ROWS: &str = "probe_backfill_dht_rows";
/// Per day only: torrents by the day they were first published.
pub const TORRENTS_PUBLISHED: &str = "torrents_published";
/// Gauges.
pub const DB_SIZE: &str = "db_size";
/// Derived: the current infohash count minus what was added since each bucket.
pub const TORRENTS_TOTAL: &str = "torrents_total";

pub const METRICS: &[&str] = &[
    TORRENTS_ADDED,
    DHT_TORRENTS_ADDED,
    DHT_HASHES_SEEN,
    DHT_FETCH_OK,
    DHT_FETCH_FAIL,
    DHT_BLOCKED,
    // Per DHT route (D102): hashes first triaged, torrents stored.
    crate::crawlmap::ROUTE_SERIES[0],
    crate::crawlmap::ROUTE_SERIES[1],
    crate::crawlmap::ROUTE_SERIES[2],
    crate::crawlmap::ROUTE_SERIES[3],
    crate::crawlmap::ROUTE_SERIES[4],
    crate::crawlmap::ROUTE_SERIES[5],
    PROBE_BACKFILL_DHT_ROWS,
    TORRENTS_TOTAL,
    TORRENTS_PUBLISHED,
    RELAYS_DISCOVERED,
    CRAWL_EVENTS,
    LIVENESS_CHECKS,
    DB_SIZE,
];

/// Breakdown field → search index facet (`schema::FACETS`).
pub const BREAKDOWN_FIELDS: &[(&str, &str)] = &[
    ("language", "language"),
    ("subtitles", "subtitles"),
    ("resolution", "resolution"),
    ("source", "source"),
    ("codec", "codec"),
    ("hdr", "hdr"),
    ("audio", "audio"),
    ("channels", "channels"),
    ("category", "category"),
    ("subcategory", "category_path"),
    ("genre", "genre"),
    ("year", "year"),
    ("media_kind", "media_kind"),
    ("edition", "edition"),
    ("format", "format"),
    ("group", "group"),
    // Nostr / DHT (D51): a torrent known from both counts once under each.
    ("origin", "origin"),
    // File kinds of the probed files (D139): one facet holds both levels; `file_group` keeps
    // the groups (no dot), `file_kind` the labels (limited to `file_group` when it is set). A
    // torrent counts once under each group and each label it contains.
    ("file_group", "probe_file_kind"),
    ("file_kind", "probe_file_kind"),
];
pub const DEFAULT_TOP: u32 = 10;
pub const MAX_TOP: u32 = 50;
const MAX_FIELDS: usize = 16;

pub const BREAKDOWN_TTL: Duration = Duration::from_secs(120);
pub const TIMESERIES_TTL: Duration = Duration::from_secs(60);
pub const HEALTH_TTL: Duration = Duration::from_secs(30);
pub const GRAPH_TTL: Duration = Duration::from_secs(300);
/// A swarm graph shows seed-check state, which a "check now" on the detail page changes.
pub const SWARM_TTL: Duration = Duration::from_secs(30);
/// Distinct answers kept per cache (filters make keys); the oldest go first.
const CACHE_ENTRIES: usize = 64;

const HOUR: i64 = 3600;
const DAY: i64 = 86400;
/// Default and widest windows of the series.
const HOUR_DEFAULT: i64 = 48 * HOUR;
const HOUR_MAX: i64 = 31 * DAY;
const DAY_DEFAULT: i64 = 90 * DAY;
const DAY_MAX: i64 = 3650 * DAY;
/// Hourly rows are kept this long (the day view sums them).
pub const KEEP_DAYS: i64 = 800;

/// A small TTL cache of shared answers. Requests that miss at once wait for the first of them; when
/// that one fails or is given up, the next one computes.
pub struct Cache<V> {
    ttl: Duration,
    map: Mutex<HashMap<String, (Instant, Arc<V>)>>,
    /// The keys somebody computes now.
    running: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl<V> Cache<V> {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            map: Mutex::default(),
            running: Mutex::default(),
        }
    }

    fn fresh(&self, key: &str) -> Option<Arc<V>> {
        let map = self.map.lock().unwrap();
        let (at, v) = map.get(key)?;
        (at.elapsed() < self.ttl).then(|| v.clone())
    }

    pub async fn get_or<F, Fut>(&self, key: String, compute: F) -> Result<Arc<V>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V>>,
    {
        if let Some(v) = self.fresh(&key) {
            return Ok(v);
        }
        let turn = {
            let mut running = self.running.lock().unwrap();
            running.retain(|_, turn| Arc::strong_count(turn) > 1);
            running.entry(key.clone()).or_default().clone()
        };
        let _turn = turn.lock().await;
        if let Some(v) = self.fresh(&key) {
            return Ok(v);
        }
        let v = Arc::new(compute().await?);
        let mut map = self.map.lock().unwrap();
        if map.len() >= CACHE_ENTRIES && !map.contains_key(&key) {
            map.retain(|_, (at, _)| at.elapsed() < self.ttl);
            if map.len() >= CACHE_ENTRIES
                && let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(key, (Instant::now(), v.clone()));
        Ok(v)
    }
}

/// The API's caches.
pub struct StatsService {
    pub breakdowns: Cache<BreakdownSet>,
    pub series: Cache<TimeseriesSet>,
    pub health: Cache<StatsHealth>,
    pub graphs: Cache<Option<Graph>>,
    pub swarms: Cache<Option<Graph>>,
}

impl Default for StatsService {
    fn default() -> Self {
        Self {
            breakdowns: Cache::new(BREAKDOWN_TTL),
            series: Cache::new(TIMESERIES_TTL),
            health: Cache::new(HEALTH_TTL),
            graphs: Cache::new(GRAPH_TTL),
            swarms: Cache::new(SWARM_TTL),
        }
    }
}

/// The `file_group` request value (D139): `[a-z0-9_]{1,32}`, else 400 `invalid`.
pub fn file_group_param(g: &Option<String>) -> Result<Option<String>> {
    let Some(g) = g else {
        return Ok(None);
    };
    let ok = (1..=32).contains(&g.len())
        && g.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !ok {
        return Err(Error::Invalid(format!(
            "bad file_group {g:?} ([a-z0-9_], 1 to 32 characters)"
        )));
    }
    Ok(Some(g.clone()))
}

/// The part of the `probe_file_kind` tally a file-kind field shows (D139): `file_group` keeps
/// the groups; `file_kind` the labels, or with `group` G only the `G.` labels, and then
/// `missing` is the torrents counted without a file of G (all of them for an unknown G).
pub fn file_kind_tally(field: &str, t: &FacetTally, group: Option<&str>) -> FacetTally {
    let keep = |v: &str| match (field, group) {
        ("file_group", _) => !v.contains('.'),
        (_, None) => v.contains('.'),
        (_, Some(g)) => v.strip_prefix(g).is_some_and(|r| r.starts_with('.')),
    };
    let missing = match (field, group) {
        ("file_kind", Some(g)) => t
            .counted
            .saturating_sub(t.values.get(g).copied().unwrap_or(0)),
        _ => t.missing,
    };
    FacetTally {
        counted: t.counted,
        missing,
        values: t
            .values
            .iter()
            .filter(|(v, _)| keep(v))
            .map(|(v, n)| (v.clone(), *n))
            .collect(),
    }
}

/// Top `top` values of one tally, the rest summed.
pub fn to_breakdown(field: &str, t: FacetTally, top: usize) -> Breakdown {
    let mut counts = sorted_counts(t.values);
    let rest = counts.split_off(top.min(counts.len()));
    Breakdown {
        field: field.to_string(),
        total: t.counted,
        counts,
        other: rest.iter().map(|c| c.count).sum(),
        other_values: rest.len() as u64,
        missing: t.missing,
    }
}

/// Validated field list: known names, each once, at most [`MAX_FIELDS`].
pub fn breakdown_fields(fields: &[String]) -> Result<Vec<(String, &'static str)>> {
    let mut out: Vec<(String, &'static str)> = Vec::new();
    for f in fields {
        let name = f.trim().to_lowercase();
        let Some((_, facet)) = BREAKDOWN_FIELDS.iter().find(|(n, _)| *n == name) else {
            return Err(Error::Invalid(format!("unknown breakdown field {f:?}")));
        };
        if !out.iter().any(|(n, _)| *n == name) {
            out.push((name, facet));
        }
    }
    if out.is_empty() {
        return Err(Error::Invalid("field is required".into()));
    }
    if out.len() > MAX_FIELDS {
        return Err(Error::Invalid(format!("at most {MAX_FIELDS} fields")));
    }
    Ok(out)
}

/// `POST /api/v1/stats/breakdown`. Ok(None) while the search index is not ready.
pub async fn breakdown(
    store: &PgStore,
    svc: &StatsService,
    r: &BreakdownRequest,
    now: i64,
) -> Result<Option<Arc<BreakdownSet>>> {
    let fields = breakdown_fields(&r.fields)?;
    let file_group = file_group_param(&r.file_group)?;
    crate::probes::check_query(&r.query)?;
    let top = match r.top {
        0 => DEFAULT_TOP,
        n => n.min(MAX_TOP),
    } as usize;
    // Paging and sorting do not change counts: left out of the key.
    let mut q = r.query.clone();
    q.limit = 0;
    q.offset = 0;
    q.sort = Default::default();
    q.descending = true;
    let key = serde_json::to_string(&(&q, &fields, top, &file_group)).expect("json");
    if !store.index_ready() {
        return Ok(None);
    }
    let set = svc
        .breakdowns
        .get_or(key, || async {
            // The attribute filters are left out of their own counts by the collector (D44);
            // categories and years are plain range filters there, so those two fields are
            // counted in a pass of their own without their filter.
            let (main, own): (Vec<_>, Vec<_>) = fields
                .iter()
                .cloned()
                .partition(|(_, facet)| !matches!(*facet, "category" | "year"));
            // Each facet once: `file_group` and `file_kind` share one tally (D139).
            let mut names: Vec<String> = Vec::new();
            for (_, f) in &main {
                if !names.iter().any(|n| n == f) {
                    names.push(f.to_string());
                }
            }
            // Only if the index went away since the check above.
            let gone = || Error::Other("search index not ready".into());
            let own_passes = own.iter().map(|(_, facet)| {
                let mut q2 = q.clone();
                if *facet == "category" {
                    q2.categories.clear();
                } else {
                    q2.min_year = None;
                    q2.max_year = None;
                }
                async move {
                    let (_, mut t) = store
                        .facet_tallies(&q2, &[facet.to_string()])
                        .await?
                        .ok_or_else(gone)?;
                    Ok::<_, Error>(t.pop().unwrap_or_default())
                }
            });
            // The passes run side by side on the blocking pool.
            let (first, own_tallies) = futures::future::try_join(
                async { store.facet_tallies(&q, &names).await?.ok_or_else(gone) },
                futures::future::try_join_all(own_passes),
            )
            .await?;
            let (total, tallies) = first;
            let mut out: Vec<(String, FacetTally)> = main
                .into_iter()
                .map(|(n, facet)| {
                    let t = names
                        .iter()
                        .position(|x| x == facet)
                        .and_then(|i| tallies.get(i))
                        .cloned()
                        .unwrap_or_default();
                    let t = if facet == "probe_file_kind" {
                        file_kind_tally(&n, &t, file_group.as_deref())
                    } else {
                        t
                    };
                    (n, t)
                })
                .collect();
            out.extend(own.into_iter().map(|(n, _)| n).zip(own_tallies));
            Ok(BreakdownSet {
                total,
                // In the order asked for.
                breakdowns: fields
                    .iter()
                    .filter_map(|(name, _)| {
                        let i = out.iter().position(|(n, _)| n == name)?;
                        let (n, t) = out.swap_remove(i);
                        Some(to_breakdown(&n, t, top))
                    })
                    .collect(),
                computed_at: now,
            })
        })
        .await?;
    Ok(Some(set))
}

pub(crate) fn bucket_secs(bucket: &str) -> Result<i64> {
    match bucket {
        "hour" => Ok(HOUR),
        "day" => Ok(DAY),
        other => Err(Error::Invalid(format!("bad bucket {other:?} (hour|day)"))),
    }
}

/// The window actually served: `since` defaulted, clamped and floored to the bucket; `until`
/// is the end of the current bucket.
pub fn window(bucket: i64, since: Option<i64>, now: i64) -> (i64, i64) {
    let (default, max) = if bucket == HOUR {
        (HOUR_DEFAULT, HOUR_MAX)
    } else {
        (DAY_DEFAULT, DAY_MAX)
    };
    let since = since.unwrap_or(now - default).max(now - max).max(0);
    (
        since.div_euclid(bucket) * bucket,
        now.div_euclid(bucket) * bucket + bucket,
    )
}

/// Every bucket start from `since` to `until` (exclusive), each with the summed value or 0.
pub(crate) fn fill(since: i64, until: i64, step: i64, rows: &[(i64, i64)]) -> Vec<TimeseriesPoint> {
    let by: HashMap<i64, i64> = rows.iter().copied().collect();
    (0..)
        .map(|i| since + i * step)
        .take_while(|at| *at < until)
        .map(|at| TimeseriesPoint {
            at,
            value: by.get(&at).copied().unwrap_or(0),
        })
        .collect()
}

/// Running total ending at `current`: each point is the count at the end of its bucket.
pub fn running_total(added: &[TimeseriesPoint], current: i64) -> Vec<TimeseriesPoint> {
    let mut left = current - added.iter().map(|p| p.value).sum::<i64>();
    added
        .iter()
        .map(|p| {
            left += p.value;
            TimeseriesPoint {
                at: p.at,
                value: left.max(0),
            }
        })
        .collect()
}

/// A checked timeseries request.
pub(crate) struct SeriesRequest {
    pub(crate) step: i64,
    pub(crate) names: Vec<&'static str>,
    pub(crate) since: i64,
    pub(crate) until: i64,
    /// Of the answer cache.
    pub(crate) key: String,
}

pub(crate) fn series_request(
    metrics: &[String],
    bucket: &str,
    since: Option<i64>,
    now: i64,
) -> Result<SeriesRequest> {
    let step = bucket_secs(bucket)?;
    let mut names: Vec<&'static str> = Vec::new();
    for m in metrics {
        let Some(name) = METRICS.iter().find(|n| **n == m.trim()) else {
            return Err(Error::Invalid(format!("unknown metric {m:?}")));
        };
        if !names.contains(name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Err(Error::Invalid("metric is required".into()));
    }
    let (since, until) = window(step, since, now);
    let key = format!("{}|{bucket}|{since}", names.join(","));
    Ok(SeriesRequest {
        step,
        names,
        since,
        until,
        key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two requests for an answer that is not there: one computes, the other waits for it. When the
    /// first is given up, the second computes.
    #[tokio::test]
    async fn an_answer_is_computed_once_at_a_time() {
        let cache = Arc::new(Cache::<u32>::new(Duration::from_secs(60)));
        let runs = Arc::new(Mutex::new(0));
        let ask = |key: &str| {
            let (cache, runs, key) = (cache.clone(), runs.clone(), key.to_string());
            tokio::spawn(async move {
                let compute = || async {
                    let n = {
                        let mut runs = runs.lock().unwrap();
                        *runs += 1;
                        *runs
                    };
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    Ok(n)
                };
                *cache.get_or(key, compute).await.unwrap()
            })
        };
        let (a, b) = (ask("x"), ask("x"));
        assert_eq!((a.await.unwrap(), b.await.unwrap()), (1, 1));

        let (gone, waits, other) = (ask("y"), ask("y"), ask("z"));
        tokio::time::sleep(Duration::from_millis(100)).await;
        gone.abort();
        assert_eq!((other.await.unwrap(), waits.await.unwrap()), (3, 4));
        assert_eq!(*runs.lock().unwrap(), 4);
    }

    #[test]
    fn top_and_rest() {
        let t = FacetTally {
            counted: 10,
            missing: 2,
            values: [("fr", 5), ("en", 4), ("de", 1), ("ja", 1), ("it", 1)]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        };
        let b = to_breakdown("language", t, 2);
        let got: Vec<(&str, u64)> = b
            .counts
            .iter()
            .map(|c| (c.value.as_str(), c.count))
            .collect();
        assert_eq!(got, vec![("fr", 5), ("en", 4)]);
        assert_eq!((b.other, b.other_values, b.missing, b.total), (3, 3, 2, 10));
        let few = to_breakdown("x", FacetTally::default(), 10);
        assert!(few.counts.is_empty() && few.other == 0);
    }

    #[test]
    fn file_kind_tallies() {
        let t = FacetTally {
            counted: 100,
            missing: 60,
            values: [
                ("video", 30),
                ("video.mkv", 20),
                ("video.mp4", 15),
                ("exe", 5),
                ("exe.pe", 4),
                ("exe.pe.dotnet", 2),
                ("videox.y", 1),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        };
        let keys = |t: &FacetTally| {
            let mut k: Vec<(String, u64)> = t.values.iter().map(|(k, v)| (k.clone(), *v)).collect();
            k.sort();
            k
        };
        let g = file_kind_tally("file_group", &t, Some("video"));
        assert_eq!(keys(&g), [("exe".into(), 5), ("video".into(), 30)]);
        assert_eq!((g.counted, g.missing), (100, 60));
        let k = file_kind_tally("file_kind", &t, None);
        assert_eq!(k.values.len(), 5);
        assert_eq!(k.missing, 60);
        let k = file_kind_tally("file_kind", &t, Some("video"));
        assert_eq!(
            keys(&k),
            [("video.mkv".into(), 20), ("video.mp4".into(), 15)],
            "videox.y is not in video"
        );
        assert_eq!(k.missing, 70, "counted without a video file");
        let k = file_kind_tally("file_kind", &t, Some("nope"));
        assert!(k.values.is_empty());
        assert_eq!(k.missing, 100);
        assert_eq!(file_group_param(&None).unwrap(), None);
        assert_eq!(
            file_group_param(&Some("game_data9".into())).unwrap(),
            Some("game_data9".into())
        );
        for bad in ["", "Bad!", "Video", "a.b", &"x".repeat(33)] {
            assert!(file_group_param(&Some(bad.into())).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn fields_are_checked() {
        let f = breakdown_fields(&["Language".into(), "subcategory".into(), "language".into()])
            .unwrap();
        assert_eq!(
            f,
            vec![
                ("language".to_string(), "language"),
                ("subcategory".to_string(), "category_path")
            ]
        );
        assert!(breakdown_fields(&["nope".into()]).is_err());
        assert!(breakdown_fields(&[]).is_err());
    }

    #[test]
    fn windows_and_totals() {
        let now = 100 * DAY + 5 * HOUR + 17;
        assert_eq!(
            window(HOUR, None, now),
            (now / HOUR * HOUR - HOUR_DEFAULT, now / HOUR * HOUR + HOUR)
        );
        // Clamped to the widest window, never before 0.
        assert_eq!(window(DAY, Some(-5), now).0, 0);
        assert_eq!(window(HOUR, Some(0), now).0, (now - HOUR_MAX) / HOUR * HOUR);
        let pts = fill(0, 4 * HOUR, HOUR, &[(HOUR, 3), (3 * HOUR, 2)]);
        assert_eq!(
            pts.iter().map(|p| p.value).collect::<Vec<_>>(),
            vec![0, 3, 0, 2]
        );
        let total = running_total(&pts, 100);
        assert_eq!(
            total.iter().map(|p| p.value).collect::<Vec<_>>(),
            vec![95, 98, 98, 100]
        );
    }
}
