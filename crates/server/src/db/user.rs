//! What the owner decides: settings, publisher overrides, saved searches, web sessions and the
//! block lists. All `[user]` tables, on the `user` pool: a commit waits for the
//! disk.

use magnetar_core::hash::Key32;
use magnetar_core::model::{OverrideAction, SavedSearch};
use magnetar_core::query::SearchQuery;
use magnetar_core::store::keys;
use sqlx::types::Json;
use sqlx::{FromRow, PgExecutor, PgPool};

use super::errors::error_class;
use super::pools::begin_write;
use super::types::{Ts, clean};

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

/// The text that was set. A value put there by hand as another JSON type reads as its JSON.
pub async fn get_setting(ex: impl PgExecutor<'_>, key: &str) -> sqlx::Result<Option<String>> {
    let v: Option<Option<String>> =
        sqlx::query_scalar("SELECT value #>> '{}' FROM settings WHERE key = $1")
            .bind(key)
            .fetch_optional(ex)
            .await?;
    Ok(v.flatten())
}

/// Store a setting, as a JSON string holding the text. A new trust root makes every cached score
/// stale (`graph_version`). True: it is a new trust root, so the caller has the search index woken
/// once the new scores are there (`note_trust_edit`).
pub async fn set_setting(pool: &PgPool, key: &str, value: &str) -> sqlx::Result<bool> {
    let value = clean(value);
    let mut tx = begin_write(pool).await?;
    let is_root = key == keys::TRUST_ROOT;
    if is_root {
        // Lock, then look (rule 21b): there may be no settings row to lock yet.
        sqlx::query("SELECT 1 FROM app_state WHERE key = 'graph_version' FOR UPDATE")
            .execute(&mut *tx)
            .await?;
    }
    let old = if is_root {
        get_setting(&mut *tx, key).await?
    } else {
        None
    };
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES ($1, to_jsonb($2::text))
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(key)
    .bind(&*value)
    .execute(&mut *tx)
    .await?;
    let new_root = is_root && old.as_deref().and_then(json_string) != json_string(&value);
    if new_root {
        bump_graph_version(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(new_root)
}

/// Moves whenever the follow graph around the owner, or the owner's key, changed: every score with
/// another version is stale.
pub async fn graph_version(ex: impl PgExecutor<'_>) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT num FROM app_state WHERE key = 'graph_version'")
        .fetch_one(ex)
        .await
}

/// The last statement before a commit: every page of events that changes the graph waits for this row.
pub async fn bump_graph_version(ex: impl PgExecutor<'_>) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "UPDATE app_state SET num = num + 1, updated_at = now() WHERE key = 'graph_version'
         RETURNING num",
    )
    .fetch_one(ex)
    .await
}

/// The identity of this database, which the search index is built for.
pub async fn database_id(ex: impl PgExecutor<'_>) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT doc #>> '{}' FROM app_state WHERE key = 'search_index_id'")
        .fetch_one(ex)
        .await
}

// ---------------------------------------------------------------------------------------------
// Publisher overrides
// ---------------------------------------------------------------------------------------------

/// Block or trust a publisher, or neither (`None`). A trigger queues the publisher's torrents for
/// the search index; setting what is set already queues nothing. The version of the graph moves with
/// the edit, so no cached score survives it: the trust loop computes them again.
///
/// The trigger cannot see a listing that another transaction commits before this one does, and an
/// index pass of that moment reads it without the edit: once the edit is committed, the publisher's
/// torrents are queued a second time.
pub async fn set_override(
    pool: &PgPool,
    pubkey: &Key32,
    action: Option<OverrideAction>,
) -> sqlx::Result<()> {
    let mut tx = begin_write(pool).await?;
    let changed = match action {
        Some(a) => {
            let a = match a {
                OverrideAction::Block => "block",
                OverrideAction::Trust => "trust",
            };
            sqlx::query(
                "INSERT INTO local_overrides AS o (pubkey, action) VALUES ($1, $2)
                 ON CONFLICT (pubkey) DO UPDATE SET action = EXCLUDED.action, created_at = now()
                     WHERE o.action <> EXCLUDED.action",
            )
            .bind(pubkey)
            .bind(a)
            .execute(&mut *tx)
            .await?
        }
        None => {
            sqlx::query("DELETE FROM local_overrides WHERE pubkey = $1")
                .bind(pubkey)
                .execute(&mut *tx)
                .await?
        }
    }
    .rows_affected()
        > 0;
    bump_graph_version(&mut *tx).await?;
    tx.commit().await?;
    // The edit is in force: a failure here must not say that it is not.
    if changed && let Err(e) = queue_listings(pool, pubkey).await {
        tracing::warn!(
            "override: the publisher's torrents were not queued a second time: {}",
            error_class(&e)
        );
    }
    Ok(())
}

/// Queue the torrents a publisher lists for the search index.
async fn queue_listings(pool: &PgPool, pubkey: &Key32) -> sqlx::Result<()> {
    let mut tx = begin_write(pool).await?;
    sqlx::query(
        "INSERT INTO search_changes (torrent_id)
         SELECT DISTINCT torrent_id FROM listings WHERE publisher = $1",
    )
    .bind(pubkey)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

pub async fn overrides(pool: &PgPool) -> sqlx::Result<Vec<(Key32, OverrideAction)>> {
    let rows: Vec<(Key32, String)> =
        sqlx::query_as("SELECT pubkey, action FROM local_overrides ORDER BY pubkey")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(pk, a)| {
            let a = if a == "trust" {
                OverrideAction::Trust
            } else {
                OverrideAction::Block
            };
            (pk, a)
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// Saved searches
// ---------------------------------------------------------------------------------------------

/// The last moment a `timestamptz` of a client is taken for.
const YEAR_9999: i64 = 253_402_300_799;

#[derive(FromRow)]
struct SavedRow {
    id: i64,
    name: String,
    query: Json<SearchQuery>,
    notify: bool,
    last_checked_at: Option<Ts>,
    seen_created_unix: Option<i64>,
}

impl From<SavedRow> for SavedSearch {
    fn from(r: SavedRow) -> Self {
        SavedSearch {
            id: r.id,
            name: r.name,
            query: r.query.0,
            notify: r.notify,
            last_checked: r.last_checked_at.map(|t| t.0),
            last_seen_created_at: r.seen_created_unix,
        }
    }
}

/// A client may send any number.
fn moment(t: Option<i64>) -> Option<Ts> {
    t.map(|t| Ts(t.clamp(0, YEAR_9999)))
}

pub async fn saved_searches(pool: &PgPool) -> sqlx::Result<Vec<SavedSearch>> {
    let rows: Vec<SavedRow> = sqlx::query_as(
        "SELECT id, name, query, notify, last_checked_at, seen_created_unix
         FROM saved_searches ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// `id` 0 = insert. Returns the id; None: there is no saved search with that id.
pub async fn put_saved_search(pool: &PgPool, s: &SavedSearch) -> sqlx::Result<Option<i64>> {
    let mut tx = begin_write(pool).await?;
    let q = if s.id == 0 {
        sqlx::query_scalar(
            "INSERT INTO saved_searches (name, query, notify, last_checked_at, seen_created_unix)
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
    } else {
        sqlx::query_scalar(
            "UPDATE saved_searches SET name = $1, query = $2, notify = $3, last_checked_at = $4,
                 seen_created_unix = $5 WHERE id = $6 RETURNING id",
        )
    };
    let q = q
        .bind(clean(&s.name))
        .bind(Json(&s.query))
        .bind(s.notify)
        .bind(moment(s.last_checked))
        .bind(s.last_seen_created_at);
    let q = if s.id == 0 { q } else { q.bind(s.id) };
    let id = q.fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    Ok(id)
}

/// A client's edit (`PUT /api/v1/saved-searches/{id}`, D77): name, query and notify only, in one
/// statement, so a notifier run finishing meanwhile keeps its watermark; `reset` (the query
/// changed) clears `last_seen_created_at`. None: no such id.
pub async fn edit_saved_search(
    pool: &PgPool,
    id: i64,
    name: &str,
    query: &SearchQuery,
    notify: bool,
    reset: bool,
) -> sqlx::Result<Option<SavedSearch>> {
    let mut tx = begin_write(pool).await?;
    let row: Option<SavedRow> = sqlx::query_as(
        "UPDATE saved_searches SET name = $2, query = $3, notify = $4,
             seen_created_unix = CASE WHEN $5 THEN NULL ELSE seen_created_unix END
         WHERE id = $1
         RETURNING id, name, query, notify, last_checked_at, seen_created_unix",
    )
    .bind(id)
    .bind(clean(name))
    .bind(Json(query))
    .bind(notify)
    .bind(reset)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(Into::into))
}

/// The notifier's write after one run: the watermarks only, and `last_seen_created_at` only while
/// it is still what the run started from, so an edit made meanwhile stays (D77).
pub async fn record_saved_search_run(
    pool: &PgPool,
    s: &SavedSearch,
    previous_seen: Option<i64>,
) -> sqlx::Result<()> {
    let mut tx = begin_write(pool).await?;
    sqlx::query(
        "UPDATE saved_searches SET last_checked_at = $2,
             seen_created_unix = CASE WHEN seen_created_unix IS NOT DISTINCT FROM $3
                 THEN $4 ELSE seen_created_unix END
         WHERE id = $1",
    )
    .bind(s.id)
    .bind(moment(s.last_checked))
    .bind(previous_seen)
    .bind(s.last_seen_created_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

pub async fn delete_saved_search(pool: &PgPool, id: i64) -> sqlx::Result<()> {
    let mut tx = begin_write(pool).await?;
    sqlx::query("DELETE FROM saved_searches WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

// ---------------------------------------------------------------------------------------------
// Web sessions (D133)
// ---------------------------------------------------------------------------------------------

/// A row of `web_sessions`: the sha256 of the cookie, never the cookie.
#[derive(Clone, Debug, PartialEq, FromRow)]
pub struct Session {
    pub csrf: String,
    pub token_fp: String,
    pub created_at: Ts,
    pub expires_at: Ts,
    pub last_seen_at: Ts,
}

/// The session of this cookie hash, if it has not expired at `now`. The caller compares the token
/// fingerprint.
pub async fn session(pool: &PgPool, id_hash: &[u8; 32], now: i64) -> sqlx::Result<Option<Session>> {
    sqlx::query_as(
        "SELECT csrf, token_fp, created_at, expires_at, last_seen_at FROM web_sessions
         WHERE id_hash = $1 AND expires_at > $2",
    )
    .bind(&id_hash[..])
    .bind(Ts(now))
    .fetch_optional(pool)
    .await
}

/// Open a session, and drop those that expired before `s.created_at`.
pub async fn create_session(
    pool: &PgPool,
    id_hash: &[u8; 32],
    s: &Session,
    user_agent: Option<&str>,
) -> sqlx::Result<()> {
    let mut tx = begin_write(pool).await?;
    sqlx::query("DELETE FROM web_sessions WHERE expires_at <= $1")
        .bind(s.created_at)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO web_sessions
             (id_hash, csrf, token_fp, created_at, expires_at, last_seen_at, user_agent)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(&id_hash[..])
    .bind(&s.csrf)
    .bind(&s.token_fp)
    .bind(s.created_at)
    .bind(s.expires_at)
    .bind(s.last_seen_at)
    .bind(user_agent)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

pub async fn touch_session(pool: &PgPool, id_hash: &[u8; 32], now: i64) -> sqlx::Result<()> {
    let mut tx = begin_write(pool).await?;
    sqlx::query("UPDATE web_sessions SET last_seen_at = $2 WHERE id_hash = $1")
        .bind(&id_hash[..])
        .bind(Ts(now))
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Sign out one session, or all (`None`).
pub async fn end_sessions(pool: &PgPool, id_hash: Option<&[u8; 32]>) -> sqlx::Result<()> {
    let mut tx = begin_write(pool).await?;
    sqlx::query("DELETE FROM web_sessions WHERE $1::bytea IS NULL OR id_hash = $1")
        .bind(id_hash.map(|h| h.as_slice()))
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

pub async fn session_count(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM web_sessions")
        .fetch_one(pool)
        .await
}

/// Setting values are JSON; accept bare strings too.
pub(crate) fn json_string(v: &str) -> Option<String> {
    match serde_json::from_str::<Option<String>>(v) {
        Ok(s) => s.filter(|s| !s.is_empty()),
        Err(_) => Some(v.trim().to_string()).filter(|s| !s.is_empty() && s != "null"),
    }
}

pub(crate) fn json_u8(v: &str) -> Option<u8> {
    let v = v.trim().trim_matches('"');
    v.parse::<u8>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_parsing() {
        assert_eq!(json_string("\"abc\""), Some("abc".into()));
        assert_eq!(json_string("null"), None);
        assert_eq!(json_string("abc"), Some("abc".into()));
        assert_eq!(json_u8("20"), Some(20));
        assert_eq!(json_u8("\"35\""), Some(35));
        assert_eq!(json_u8("x"), None);
    }
}
