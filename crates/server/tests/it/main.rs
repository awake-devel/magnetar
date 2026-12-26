//! Every integration test of `magnetar-server` in one binary (D78): one module per former
//! `tests/*.rs` file, so the workspace links one test executable per crate instead of one per
//! file. Run one module with `cargo test -p magnetar-server --test it <module>::`.

mod common;
/// The core tests' in-process Nostr relay, shared as source.
#[path = "../../../core/tests/it/support/fake_relay.rs"]
#[allow(dead_code)]
mod fake_relay;
/// The core tests' loopback BitTorrent peer (header probes, D117), shared as source.
#[path = "../../../core/tests/it/support/fake_seeder.rs"]
#[allow(dead_code)]
mod fake_seeder;

mod api;
mod cli;
mod crawl_map;
mod db_crawlmap;
mod db_end_to_end;
mod db_enrich;
mod db_enrich_anime;
mod db_enrich_imdb;
mod db_feed;
mod db_graphs;
mod db_guard;
mod db_import;
mod db_jobs;
mod db_liveness;
mod db_migrate;
mod db_nostr;
mod db_persist;
mod db_pools;
mod db_probes;
mod db_run_lock;
mod db_stats;
mod db_tmdb;
mod db_torrents;
mod db_triage;
mod db_types;
mod db_user;
mod dht_classify_pg;
mod dht_fetch_pg;
mod dht_search_pg;
mod dht_upnp;
mod enrich_anime;
mod enrich_due;
mod enrich_pg;
mod filters;
mod liveness_pg;
mod notices;
mod probe_backfill_pg;
mod probe_fix_pg;
mod probe_pg;
mod probe_search;
mod schema_rules;
mod search_bench;
mod search_index;
mod search_rebuild;
mod stats;
mod stats_bench;
mod store_pg;
mod switch_api;
mod switch_fleet;
mod switch_serve;
mod switch_store;
mod tmdb;
mod tmdb_imdb;
mod uploads;
mod web;
mod workers;
mod workers_seeds;
