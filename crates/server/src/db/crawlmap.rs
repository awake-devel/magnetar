//! Crawl map: `geo_counts_hourly`, `geo_counts_total`, `geo_as_names`. One writer, which adds
//! up in memory ([`CrawlMap`]). The route counts come from `counters`, which `persist` and `triage` feed.
//!
//! **Privacy (D101):** no column here holds an address, raw or hashed.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use futures::StreamExt;
use magnetar_core::api::{
    CrawlMap as CrawlMapAnswer, CrawlSources, DhtRouteCount, DhtRouteHour, DhtSources,
    MachineSources,
};
use sqlx::PgPool;
use tokio::sync::watch;
use tokio::time::Instant;

use super::types::Ts;
use crate::crawlmap::{
    CrawlMap, FLUSH_EVERY, HOURLY_KEEP_SECS, Layer, MAP_TTL, Metric, RELAY_BATCH, RELAY_EVERY,
    RELAY_SNAPSHOT_EVERY, ROUTE_SERIES, RelayCounters, SOURCES_TTL, SourceRow, TOP_RELAYS,
    TopRelay, aggregate, first_route_hour, hours_from, metrics_of, nostr_sources, relay_addr,
};
use crate::daemons::stop_requested;
use crate::geo::GeoCode;

/// Write the tally (hourly bucket of `now` and the totals) and pending AS names. On error the
/// counts go back into the tally. Returns the rows counted.
pub async fn flush(map: &CrawlMap, pool: &PgPool, now: i64) -> sqlx::Result<usize> {
    let pending = map.take_pending();
    if pending.is_empty() {
        return Ok(0);
    }
    let rows = pending.rows();
    match write_counts(pool, &rows, &pending.names, now).await {
        Ok(()) => Ok(rows.len()),
        Err(e) => {
            map.give_back(pending);
            Err(e)
        }
    }
}

/// One statement per table, rows in key order. The SQL key can be shared by two tallies (every AS
/// number above `i32::MAX` is stored as 0, unknown), and one statement cannot write a row twice, so
/// both count statements add up by key first.
async fn write_counts(
    pool: &PgPool,
    rows: &BTreeMap<(Layer, Metric, GeoCode), u64>,
    names: &HashMap<u32, String>,
    now: i64,
) -> sqlx::Result<()> {
    let bucket = Ts(now - now.rem_euclid(3600));
    let layers: Vec<&str> = rows.keys().map(|(l, _, _)| l.as_str()).collect();
    let metrics: Vec<&str> = rows.keys().map(|(_, m, _)| m.as_str()).collect();
    let ccs: Vec<String> = rows.keys().map(|(_, _, c)| c.cc_text()).collect();
    let asns: Vec<i32> = rows
        .keys()
        .map(|(_, _, c)| i32::try_from(c.asn).unwrap_or(0))
        .collect();
    let values: Vec<i64> = rows
        .values()
        .map(|v| i64::try_from(*v).unwrap_or(i64::MAX))
        .collect();
    let mut tx = pool.begin().await?;
    if !rows.is_empty() {
        sqlx::query(
            "INSERT INTO geo_counts_hourly AS g (layer, metric, bucket_at, cc, asn, value)
             SELECT l, m, $6, c, a, sum(v)::int8
             FROM unnest($1::text[], $2::text[], $3::text[], $4::int4[], $5::int8[])
                 AS u(l, m, c, a, v)
             GROUP BY l, m, c, a
             ORDER BY l, m, c, a
             ON CONFLICT (bucket_at, layer, metric, cc, asn)
                 DO UPDATE SET value = g.value + EXCLUDED.value",
        )
        .bind(&layers)
        .bind(&metrics)
        .bind(&ccs)
        .bind(&asns)
        .bind(&values)
        .bind(bucket)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO geo_counts_total AS g (layer, metric, cc, asn, value)
             SELECT l, m, c, a, sum(v)::int8
             FROM unnest($1::text[], $2::text[], $3::text[], $4::int4[], $5::int8[])
                 AS u(l, m, c, a, v)
             GROUP BY l, m, c, a
             ORDER BY l, m, c, a
             ON CONFLICT (layer, metric, cc, asn) DO UPDATE SET value = g.value + EXCLUDED.value",
        )
        .bind(&layers)
        .bind(&metrics)
        .bind(&ccs)
        .bind(&asns)
        .bind(&values)
        .execute(&mut *tx)
        .await?;
    }
    if !names.is_empty() {
        let mut v: Vec<(i32, &str)> = names
            .iter()
            .filter_map(|(a, o)| Some((i32::try_from(*a).ok()?, o.as_str())))
            .filter(|(a, _)| *a > 0)
            .collect();
        v.sort_unstable();
        let (a, o): (Vec<i32>, Vec<&str>) = v.into_iter().unzip();
        sqlx::query(
            "INSERT INTO geo_as_names (asn, org)
             SELECT a, o FROM unnest($1::int4[], $2::text[]) AS u(a, o) ORDER BY a
             ON CONFLICT (asn) DO UPDATE SET org = EXCLUDED.org, updated_at = now()",
        )
        .bind(&a)
        .bind(&o)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// Resolve the hosts of relays not checked for a day (a batch); returns how many.
pub async fn resolve_relays(map: &CrawlMap, pool: &PgPool, now: i64) -> sqlx::Result<usize> {
    let Some(geo) = map.resolver() else {
        return Ok(0);
    };
    let urls: Vec<String> = sqlx::query_scalar(
        "SELECT url FROM relays WHERE geo_checked_at IS NULL OR geo_checked_at < $1
         ORDER BY events_found DESC, url LIMIT $2",
    )
    .bind(Ts(map.relay_recheck_before(now)))
    .bind(RELAY_BATCH)
    .fetch_all(pool)
    .await?;
    if urls.is_empty() {
        return Ok(0);
    }
    let codes: Vec<(String, GeoCode)> = futures::stream::iter(urls)
        .map(|u| {
            let geo = geo.clone();
            async move {
                let code = match relay_addr(&u).await {
                    // The address is used for this lookup only.
                    Some(ip) => map.code_of(geo.as_ref(), ip),
                    None => GeoCode::UNKNOWN,
                };
                (u, code)
            }
        })
        .buffer_unordered(16)
        .collect()
        .await;
    let n = codes.len();
    let urls: Vec<&str> = codes.iter().map(|(u, _)| u.as_str()).collect();
    let ccs: Vec<String> = codes.iter().map(|(_, c)| c.cc_text()).collect();
    let asns: Vec<i32> = codes
        .iter()
        .map(|(_, c)| i32::try_from(c.asn).unwrap_or(0))
        .collect();
    // Rows are locked in key order first (rule 21a): the relay crawler updates them too.
    sqlx::query(
        "WITH k AS MATERIALIZED (
             SELECT url FROM relays WHERE url = ANY($1) ORDER BY url FOR UPDATE
         )
         UPDATE relays r SET geo_cc = u.cc, geo_asn = u.asn, geo_checked_at = $4
         FROM k JOIN unnest($1::text[], $2::text[], $3::int4[]) AS u(url, cc, asn) ON u.url = k.url
         WHERE r.url = k.url",
    )
    .bind(&urls)
    .bind(&ccs)
    .bind(&asns)
    .bind(Ts(now))
    .execute(pool)
    .await?;
    Ok(n)
}

/// Relays' event counters since the previous snapshot, by where they resolved (the `nostr`
/// layer's hourly rows). The first snapshot after a start is the baseline.
pub async fn snapshot_relays(map: &CrawlMap, pool: &PgPool) -> sqlx::Result<()> {
    if map.mode() == crate::geo::GeoMode::Off {
        return Ok(());
    }
    let rows: Vec<RelayCounters> =
        sqlx::query_as("SELECT url, events_found, torrents_found, geo_cc, geo_asn FROM relays")
            .fetch_all(pool)
            .await?;
    map.count_relays(rows);
    Ok(())
}

async fn counting_since(pool: &PgPool) -> sqlx::Result<Option<i64>> {
    let v: Option<Option<i64>> =
        sqlx::query_scalar("SELECT num FROM app_state WHERE key = 'crawl_map_since'")
            .fetch_optional(pool)
            .await?;
    Ok(v.flatten())
}

/// `GET /api/v1/stats/map`.
pub async fn map(
    map: &CrawlMap,
    pool: &PgPool,
    layer: Layer,
    day: bool,
    now: i64,
) -> sqlx::Result<CrawlMapAnswer> {
    if let Some((at, a)) = map.map_cache.lock().unwrap().get(&(layer, day))
        && at.elapsed() < MAP_TTL
    {
        return Ok(a.clone());
    }
    let a = compute_map(map, pool, layer, day, now).await?;
    map.map_cache
        .lock()
        .unwrap()
        .insert((layer, day), (Instant::now(), a.clone()));
    Ok(a)
}

async fn compute_map(
    map: &CrawlMap,
    pool: &PgPool,
    layer: Layer,
    day: bool,
    now: i64,
) -> sqlx::Result<CrawlMapAnswer> {
    let since = counting_since(pool).await?;
    let from = now - 86_400;
    let metrics = metrics_of(layer);
    let idx = |m: &str| metrics.iter().position(|x| *x == m);
    let counters: Vec<(String, String, i32, i64)> = if day {
        sqlx::query_as(
            "SELECT metric, cc, asn, sum(value)::int8 FROM geo_counts_hourly
             WHERE layer = $1 AND bucket_at >= $2 GROUP BY 1, 2, 3",
        )
        .bind(layer.as_str())
        .bind(Ts(from - from.rem_euclid(3600) + 3600))
        .fetch_all(pool)
        .await?
    } else if layer == Layer::Dht {
        sqlx::query_as("SELECT metric, cc, asn, value FROM geo_counts_total WHERE layer = $1")
            .bind(layer.as_str())
            .fetch_all(pool)
            .await?
    } else {
        Vec::new()
    };
    // (metric index, code, value)
    let mut rows: Vec<(usize, GeoCode, u64)> = Vec::new();
    for (m, cc, asn, v) in counters {
        if let Some(i) = idx(&m) {
            let code = GeoCode::from_parts(Some(&cc), u32::try_from(asn).ok());
            rows.push((i, code, v.max(0) as u64));
        }
    }
    if layer == Layer::Nostr {
        // Relays by where they resolved; "all": their lifetime event counters too.
        let relays: Vec<(String, i32, i64, i64, i64)> = sqlx::query_as(
            "SELECT geo_cc, coalesce(geo_asn, 0), count(*),
                    coalesce(sum(events_found), 0)::int8, coalesce(sum(torrents_found), 0)::int8
             FROM relays
             WHERE geo_cc IS NOT NULL AND ($1::timestamptz IS NULL OR last_ok_at >= $1)
             GROUP BY 1, 2",
        )
        .bind(day.then_some(Ts(from)))
        .fetch_all(pool)
        .await?;
        for (cc, asn, n, ev, tor) in relays {
            let code = GeoCode::from_parts(Some(&cc), u32::try_from(asn).ok());
            rows.push((0, code, n.max(0) as u64));
            if !day {
                rows.push((1, code, ev.max(0) as u64));
                rows.push((2, code, tor.max(0) as u64));
            }
        }
    }
    let mut a = aggregate(metrics.len(), &rows);
    // AS names of the networks shown.
    let asns: Vec<i32> = a
        .networks
        .iter()
        .filter_map(|n| n.asn.and_then(|x| i32::try_from(x).ok()))
        .collect();
    if !asns.is_empty() {
        let names: HashMap<i32, String> = sqlx::query_as::<_, (i32, String)>(
            "SELECT asn, org FROM geo_as_names WHERE asn = ANY($1)",
        )
        .bind(&asns)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        for n in &mut a.networks {
            n.as_org = n
                .asn
                .and_then(|x| i32::try_from(x).ok())
                .and_then(|x| names.get(&x).cloned());
        }
    }
    map.describe(&mut a, layer, day, since, now);
    Ok(a)
}

/// `GET /api/v1/stats/sources`.
pub async fn sources(
    map: &CrawlMap,
    pool: &PgPool,
    machines: Vec<MachineSources>,
    now: i64,
) -> sqlx::Result<CrawlSources> {
    let machines: Vec<MachineSources> = machines
        .into_iter()
        .map(|mut m| {
            m.stored_per_min = map.rate(&m.name, now, m.dht_stored);
            m
        })
        .collect();
    if let Some((at, s)) = &*map.sources_cache.lock().unwrap()
        && at.elapsed() < SOURCES_TTL
    {
        let mut s = s.clone();
        s.machines = machines;
        return Ok(s);
    }
    let since = counting_since(pool).await?;
    let routes = routes(pool).await?;
    let hourly = route_hours(pool, now).await?;
    let by_source: Vec<SourceRow> = sqlx::query_as(
        "SELECT source, count(*), count(*) FILTER (WHERE enabled),
                count(*) FILTER (WHERE events_found > 0),
                coalesce(sum(events_found), 0)::int8, coalesce(sum(torrents_found), 0)::int8
         FROM relays GROUP BY source ORDER BY 5 DESC, 1",
    )
    .fetch_all(pool)
    .await?;
    let top: Vec<TopRelay> = sqlx::query_as(
        "SELECT r.url, r.source, r.enabled, coalesce(r.last_ok_at >= $1, false),
                r.events_found, r.torrents_found, r.geo_cc, r.geo_asn, n.org
         FROM relays r LEFT JOIN geo_as_names n ON n.asn = r.geo_asn
         WHERE r.events_found > 0
         ORDER BY r.events_found DESC, r.torrents_found DESC, r.url LIMIT $2",
    )
    .bind(Ts(now - 86_400))
    .bind(TOP_RELAYS)
    .fetch_all(pool)
    .await?;
    let mut s = CrawlSources {
        dht: DhtSources {
            routes,
            hourly,
            hourly_since: since,
        },
        nostr: nostr_sources(by_source, top, since),
        machines: Vec::new(),
        computed_at: now,
    };
    *map.sources_cache.lock().unwrap() = Some((Instant::now(), s.clone()));
    s.machines = machines;
    Ok(s)
}

/// Hashes queued and torrents stored per DHT route since the start: two counters each, folded at
/// most 30 s ago. No table is counted.
pub async fn routes(pool: &PgPool) -> sqlx::Result<Vec<DhtRouteCount>> {
    let totals: HashMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
        "SELECT metric, total FROM counters WHERE metric = ANY($1)",
    )
    .bind(ROUTE_SERIES.as_slice())
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let total = |kind: &str, via: &str| {
        let n = totals.get(&format!("dht_{kind}_{via}")).copied();
        n.unwrap_or(0).max(0) as u64
    };
    Ok(["sample", "get_peers", "announce"]
        .into_iter()
        .map(|via| DhtRouteCount {
            via: via.to_string(),
            seen: total("seen", via),
            stored: total("stored", via),
        })
        .collect())
}

async fn route_hours(pool: &PgPool, now: i64) -> sqlx::Result<Vec<DhtRouteHour>> {
    let first = first_route_hour(now);
    let rows: Vec<(String, Ts, i64)> = sqlx::query_as(
        "SELECT metric, bucket_at, value FROM stats_series
         WHERE metric = ANY($1) AND bucket_at >= $2",
    )
    .bind(ROUTE_SERIES.as_slice())
    .bind(Ts(first))
    .fetch_all(pool)
    .await?;
    let rows = rows.into_iter().map(|(m, at, v)| (m, at.0, v)).collect();
    Ok(hours_from(first, rows))
}

/// Drop the hourly rows the 24 h window no longer reads.
pub async fn prune(pool: &PgPool, now: i64) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM geo_counts_hourly WHERE bucket_at < $1")
            .bind(Ts(now - HOURLY_KEEP_SECS))
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// `serve` daemon on the crawl pool: write the tally every [`FLUSH_EVERY`] and once more when
/// stopping, sample the machine rates, count what relays delivered, locate relays, prune.
pub async fn server_loop(
    crawl: Arc<CrawlMap>,
    pool: PgPool,
    machines: impl Fn() -> Vec<MachineSources> + Send + 'static,
    mut stop: watch::Receiver<bool>,
) {
    let mut last_relays: Option<Instant> = None;
    let mut last_snap: Option<Instant> = None;
    let mut last_prune: Option<Instant> = None;
    let mut errors = 0u64;
    let class = crate::db::errors::error_class;
    loop {
        let stopping = tokio::select! {
            _ = tokio::time::sleep(FLUSH_EVERY) => false,
            _ = stop_requested(&mut stop) => true,
        };
        let now = magnetar_core::now();
        crawl.sample_rates(&machines(), now);
        if !stopping && last_snap.is_none_or(|t| t.elapsed() >= RELAY_SNAPSHOT_EVERY) {
            last_snap = Some(Instant::now());
            if let Err(e) = snapshot_relays(&crawl, &pool).await {
                tracing::warn!("crawl map: relay counters: {}", class(&e));
            }
        }
        if let Err(e) = flush(&crawl, &pool, now).await {
            if errors.is_multiple_of(10) {
                tracing::warn!("crawl map: writing counters: {}", class(&e));
            }
            errors += 1;
        }
        if stopping {
            return;
        }
        if last_prune.is_none_or(|t| t.elapsed().as_secs() >= 3600) {
            last_prune = Some(Instant::now());
            if let Err(e) = prune(&pool, now).await {
                tracing::warn!("crawl map: prune: {}", class(&e));
            }
        }
        if crawl.resolver().is_some() && last_relays.is_none_or(|t| t.elapsed() >= RELAY_EVERY) {
            last_relays = Some(Instant::now());
            match resolve_relays(&crawl, &pool, now).await {
                Ok(n) if n > 0 => tracing::info!("crawl map: located {n} relay host(s)"),
                Ok(_) => {}
                Err(e) => tracing::warn!("crawl map: relays: {}", class(&e)),
            }
        }
    }
}
