//! Relays, and how far each was read.

use magnetar_core::model::{Cursor, RelayInfo, Sweep};
use sqlx::{FromRow, PgExecutor, PgPool};

use super::super::pools::begin_write;
use super::super::types::Ts;
use super::clean;

/// Relay retry backoff: 5 min doubling per consecutive failure, capped at 24 h.
pub const BACKOFF_BASE_SECS: i64 = 300;
pub const BACKOFF_MAX_SECS: i64 = 24 * 3600;

/// Seconds until the next try after `failures` consecutive failures (1-based).
pub fn backoff_secs(failures: u32) -> i64 {
    let shift = failures.saturating_sub(1).min(20);
    (BACKOFF_BASE_SECS << shift).min(BACKOFF_MAX_SECS)
}

fn count(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Remember relays (address, source), in one statement. A known relay is left alone, except that
/// `manual`, a choice of the owner, replaces its source. The trigger counts the new ones
/// (`relays_discovered`).
pub async fn add_relays(ex: impl PgExecutor<'_>, relays: &[(&str, &str)]) -> sqlx::Result<()> {
    if relays.is_empty() {
        return Ok(());
    }
    let (urls, sources): (Vec<&str>, Vec<&str>) = relays.iter().copied().unzip();
    sqlx::query(
        "INSERT INTO relays AS r (url, source)
         SELECT DISTINCT ON (url) url, source
         FROM unnest($1, $2) WITH ORDINALITY AS u(url, source, ord)
         ORDER BY url, source <> 'manual', ord
         ON CONFLICT (url) DO UPDATE SET source = EXCLUDED.source
             WHERE EXCLUDED.source = 'manual' AND r.source <> 'manual'",
    )
    .bind(urls)
    .bind(sources)
    .execute(ex)
    .await?;
    Ok(())
}

#[derive(FromRow)]
struct RelayRow {
    url: String,
    source: String,
    enabled: bool,
    last_ok_at: Option<Ts>,
    last_error: Option<String>,
    consecutive_failures: i32,
    next_try_at: Ts,
    events_found: i64,
    supports_neg: Option<bool>,
}

/// Every relay, those that gave most first.
pub async fn list(pool: &PgPool) -> sqlx::Result<Vec<RelayInfo>> {
    let rows: Vec<RelayRow> = sqlx::query_as(
        "SELECT url, source, enabled, last_ok_at, last_error, consecutive_failures, next_try_at,
                events_found, supports_neg
         FROM relays ORDER BY events_found DESC, url",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| RelayInfo {
            url: r.url,
            source: r.source,
            enabled: r.enabled,
            last_ok: r.last_ok_at.map(|t| t.0),
            last_err: r.last_error,
            consecutive_failures: r.consecutive_failures.unsigned_abs(),
            next_try_at: r.next_try_at.0,
            events_found: r.events_found.unsigned_abs(),
            supports_neg: r.supports_neg,
        })
        .collect())
}

/// A visit that went well, with the events that were new to us: due again at once, so that relays
/// take turns by `next_try_at`.
pub async fn visited(pool: &PgPool, url: &str, found: u64, now: i64) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE relays SET consecutive_failures = 0, last_ok_at = $2, last_error = NULL,
             next_try_at = $2, events_found = events_found + $3
         WHERE url = $1",
    )
    .bind(url)
    .bind(Ts(now))
    .bind(count(found))
    .execute(pool)
    .await?;
    Ok(())
}

/// A visit that failed. Next try after 5 minutes, doubled by each failure in a row, at most 24 hours.
pub async fn failed(
    pool: &PgPool,
    url: &str,
    error: Option<&str>,
    found: u64,
    now: i64,
) -> sqlx::Result<()> {
    // On the right of SET, consecutive_failures is the number before this failure.
    sqlx::query(
        "UPDATE relays SET consecutive_failures = consecutive_failures + 1, last_error = $2,
             events_found = events_found + $3,
             next_try_at = $4 + make_interval(
                 secs => least($5 * 2 ^ least(consecutive_failures, 20), $6))
         WHERE url = $1",
    )
    .bind(url)
    .bind(error.map(clean))
    .bind(count(found))
    .bind(Ts(now))
    .bind(BACKOFF_BASE_SECS as f64)
    .bind(BACKOFF_MAX_SECS as f64)
    .execute(pool)
    .await?;
    Ok(())
}

/// New torrents a relay gave, besides `found` above (D102).
pub async fn add_torrents(pool: &PgPool, url: &str, torrents: u64) -> sqlx::Result<()> {
    sqlx::query("UPDATE relays SET torrents_found = torrents_found + $2 WHERE url = $1")
        .bind(url)
        .bind(count(torrents))
        .execute(pool)
        .await?;
    Ok(())
}

/// The owner's switch: on the `user` pool.
pub async fn set_enabled(pool: &PgPool, url: &str, enabled: bool) -> sqlx::Result<()> {
    let mut tx = begin_write(pool).await?;
    sqlx::query("UPDATE relays SET enabled = $2 WHERE url = $1")
        .bind(url)
        .bind(enabled)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

pub async fn set_supports_neg(pool: &PgPool, url: &str, supports: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE relays SET supports_neg = $2 WHERE url = $1")
        .bind(url)
        .bind(supports)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn cursor(pool: &PgPool, relay: &str, kind: u16) -> sqlx::Result<Option<Cursor>> {
    type Row = (Option<i64>, Option<i64>, Option<i64>, Option<i64>, bool);
    let row: Option<Row> = sqlx::query_as(
        "SELECT newest_unix, backfill_until_unix, sweep_top_unix, sweep_low_unix, backfill_done
         FROM cursors WHERE relay = $1 AND kind = $2",
    )
    .bind(relay)
    .bind(i32::from(kind))
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(newest_seen, backfill_until, top, low, backfill_done)| Cursor {
            relay: relay.to_string(),
            kind,
            newest_seen,
            backfill_until,
            backfill_done,
            sweep: top.zip(low).map(|(top, low)| Sweep { top, low }),
        },
    ))
}

/// Save how far a relay was read, after what was read is stored: on the same pool as the events, so
/// that a crash which loses the last commits loses the cursor first. The relay must be in `relays`.
pub async fn put_cursor(pool: &PgPool, c: &Cursor) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO cursors (relay, kind, newest_unix, backfill_until_unix, sweep_top_unix,
             sweep_low_unix, backfill_done)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (relay, kind) DO UPDATE SET newest_unix = EXCLUDED.newest_unix,
             backfill_until_unix = EXCLUDED.backfill_until_unix,
             sweep_top_unix = EXCLUDED.sweep_top_unix, sweep_low_unix = EXCLUDED.sweep_low_unix,
             backfill_done = EXCLUDED.backfill_done",
    )
    .bind(&c.relay)
    .bind(i32::from(c.kind))
    .bind(c.newest_seen)
    .bind(c.backfill_until)
    .bind(c.sweep.map(|s| s.top))
    .bind(c.sweep.map(|s| s.low))
    .bind(c.backfill_done)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff() {
        assert_eq!(backoff_secs(1), 300);
        assert_eq!(backoff_secs(2), 600);
        assert_eq!(backoff_secs(9), 76_800);
        assert_eq!(backoff_secs(10), BACKOFF_MAX_SECS);
        assert_eq!(backoff_secs(500), BACKOFF_MAX_SECS);
    }
}
