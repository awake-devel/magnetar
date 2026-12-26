//! Where the documents and the change log come from. The index knows Postgres only through
//! [`Source`], which `db::feed::Feed` is. Torrents are named by `torrents.id`.
//!
//! **The order of a commit** (rule 28): read the queue ([`pending`](Source::pending)), load the
//! documents ([`load`](Source::load)), [`intent`](Source::intent), the Tantivy commit, then
//! [`ack`](Source::ack). `intent` returns when everything the documents were read from is on the disk,
//! so a crash never leaves an index that is ahead of its database. A crash before `ack` leaves the
//! changes queued: they are applied again, and nothing is rebuilt.

use magnetar_core::enrich::ids::MediaRef;
use magnetar_core::error::Result;

use super::IndexHit;
use super::schema::IndexDoc;

/// One page of the full build's walk.
pub struct WalkPage {
    /// Torrents to index; those of the page that come up elsewhere in the walk are left out.
    pub ids: Vec<i64>,
    /// Where the next page starts; None = the walk is over.
    pub cursor: Option<String>,
}

/// What search must not show, whatever an index holds.
pub struct Blocked {
    pub infohashes: Vec<String>,
    pub pubkeys: Vec<String>,
}

/// An error that may be gone at the next try (no free connection, a lock held too long, a lost
/// connection) is `Error::Timeout` or `Error::Network`: a build waits and reads again.
pub trait Source: Clone + Send + Sync + 'static {
    /// The id this database was given when it was made (an index from elsewhere is rebuilt).
    fn database_id(&self) -> impl Future<Output = Result<String>> + Send;

    /// Where the change log stands: the highest id an index acknowledged and the last one handed
    /// out (0 when none). An index is compared with these two at start.
    fn log_position(&self) -> impl Future<Output = Result<(i64, i64)>> + Send;

    /// Torrents there are, for the progress and the disk space of a build.
    fn count(&self) -> impl Future<Output = Result<u64>> + Send;

    /// The torrents after `cursor` ("" = from the start), newest first. `limit` counts rows.
    fn newest_after(
        &self,
        cursor: &str,
        limit: i64,
    ) -> impl Future<Output = Result<WalkPage>> + Send;

    /// One document per torrent that has something to show; the others are absent, and the caller
    /// deletes them from the index.
    fn load(&self, ids: &[i64]) -> impl Future<Output = Result<Vec<IndexDoc>>> + Send;

    /// `limit` queued changes, the oldest or the newest ones: (log ids, distinct torrents).
    fn pending(
        &self,
        limit: i64,
        newest: bool,
    ) -> impl Future<Output = Result<(Vec<i64>, Vec<i64>)>> + Send;

    /// Whether at least `n` changes are queued.
    fn has_pending(&self, n: i64) -> impl Future<Output = Result<bool>> + Send;

    /// Before the Tantivy commit that records `applied`.
    fn intent(&self, applied: i64) -> impl Future<Output = Result<()>> + Send;

    /// After it: forget exactly the log rows that were indexed (one committed late, with a lower id
    /// than some of these, stays and is picked up next time) and record the highest.
    fn ack(&self, ids: &[i64]) -> impl Future<Output = Result<()>> + Send;

    fn blocked(&self) -> impl Future<Output = Result<Blocked>> + Send;

    /// The media row a search token names, if it exists (D40).
    fn resolve_media(&self, r: &MediaRef) -> impl Future<Output = Result<Option<i64>>> + Send;

    /// What a page of hits needs beside the index: `IndexHit::paths` where `file_matched`, and the
    /// counts of the seed check. One query per table, by key.
    fn hydrate(&self, hits: &mut [IndexHit], now: i64) -> impl Future<Output = Result<()>> + Send;
}
