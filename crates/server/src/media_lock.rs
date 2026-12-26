//! One writer at a time on `media` / `torrent_media` (D46).
//!
//! The IMDb enricher (D40), the anime enricher (D41) and the IMDb dataset swap each write many
//! `media` and `torrent_media` rows in one transaction, in whatever order their batch has, and
//! both enrichers adopt and update rows the other created. Two such transactions could lock
//! the same rows in opposite orders and deadlock ("deadlock detected" in production,
//! 2026-10-26). Each of them now takes this transaction-level advisory lock first, so they
//! queue instead (a batch holds it for about a second). A deadlock that still happens (another
//! writer, e.g. a manual link) is repeated by the caller (`db::pools::repeat_on_deadlock`).

use sqlx::PgConnection;

/// `pg_advisory_xact_lock` key ("mgmedia").
pub const MEDIA_LINKS_LOCK: i64 = 0x006d_676d_6564_6961;

/// Wait for the media-links lock; it is released when the transaction ends.
pub async fn lock(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(MEDIA_LINKS_LOCK)
        .execute(conn)
        .await?;
    Ok(())
}
