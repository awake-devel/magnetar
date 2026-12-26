//! The store on the schema of `crates/server/migrations` (docs/SCHEMA.md holds its rules).
//!
//! One module per area. Common ground:
//! - functions return `sqlx::Result`, because [`pools::repeat_on_deadlock`] and the row-by-row
//!   fallback need the SQLSTATE; the caller turns it into `core::Error`;
//! - hashes are [`magnetar_core::hash::InfoHash`] and [`magnetar_core::hash::Key32`], hex exists
//!   only in the API and the worker protocol;
//! - `*_at` columns are [`types::Ts`], `*_unix` columns are plain `i64`;
//! - `torrents.id` never leaves the server.

pub mod errors;
pub mod files;
pub mod guard;
pub mod migrate;
pub mod pools;
pub mod run_lock;
pub mod types;

pub mod crawlmap;
pub mod enrich;
pub mod enrich_anime;
pub mod enrich_imdb;
pub mod feed;
pub mod graphs;
pub mod import;
pub mod jobs;
pub mod liveness;
pub mod nostr;
pub mod persist;
pub mod probes;
pub mod stats;
pub mod tmdb;
pub mod torrents;
pub mod triage;
pub mod user;

/// Run CPU-bound work without stalling the async workers: `block_in_place` on a multi-threaded
/// runtime, inline otherwise (the current-thread runtime of a test).
pub(crate) fn cpu<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}
