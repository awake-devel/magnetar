//! magnetar-server library: PgStore, API, relay endpoint, daemons.

pub mod api;
pub mod config;
pub mod crawlmap;
pub mod daemons;
pub mod db;
pub mod dht;
pub mod discovery;
pub mod enrich;
pub mod enrich_anime;
pub mod filter;
pub mod fleet;
pub mod geo;
pub mod graphs;
pub mod line;
pub mod liveness;
pub mod media_lock;
pub mod netbudget;
pub mod probe_fix;
pub mod probes;
pub mod relay;
#[cfg(test)]
mod schema_build;
pub mod search_index;
pub mod selftest;
pub mod server;
pub mod stats;
pub mod store;
pub mod supervise;
pub mod tmdb;
pub mod web;
pub mod web_auth;
#[allow(dead_code)]
mod web_build;
pub mod worker;

pub use api::{AppState, router};
pub use store::PgStore;
