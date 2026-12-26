//! Process configuration from CLI flags / environment (ARCHITECTURE.md §9).

use std::ffi::{OsStr, OsString};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::dht::queue::Collect;

/// Shortest periodic crawl interval; 1..59 s are raised to this (0 is continuous mode).
pub const MIN_CRAWL_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Parser, Debug)]
#[command(
    name = "magnetar-server",
    version,
    about = "Magnetar NIP-35 torrent index server"
)]
pub struct Cli {
    #[command(flatten)]
    pub config: Config,
    #[command(subcommand)]
    pub command: Command,
}

/// Optional settings a blank variable leaves unset. Compose files pass `NAME=` on as it is, and a
/// blank is no number. The other optional settings either take a blank as unset themselves or name
/// a file, where a blank must stay an error (`MAGNETAR_BLOCKLIST_FILE`).
const BLANK_IS_UNSET: &[&str] = &[
    "net_dests",
    "net_flows",
    "line_dests",
    "line_entries",
    "liveness_dht",
    "dht_nodes",
    "dht_qps",
    "dht_pool",
    "dht_peer_lookups",
    "dht_fetch_concurrency",
    "dht_tcp_rate",
    "dht_tcp_max",
    "dht_upnp",
    "dht_upnp_local_ip",
    "conntrack_ceiling",
];

fn unset_blanks(cmd: clap::Command, var: impl Fn(&OsStr) -> Option<OsString>) -> clap::Command {
    cmd.mut_args(|a| {
        let blank = |v: OsString| v.to_str().is_some_and(|v| v.trim().is_empty());
        let unset = BLANK_IS_UNSET.contains(&a.get_id().as_str())
            && a.get_env().and_then(&var).is_some_and(blank);
        if unset {
            a.env(clap::builder::Resettable::<clap::builder::OsStr>::Reset)
        } else {
            a
        }
    })
}

impl Cli {
    /// The command line and the environment, or exit with the error ([`Parser::parse`]); see
    /// [`BLANK_IS_UNSET`].
    pub fn from_env() -> Self {
        let cmd = unset_blanks(Self::command(), |name| std::env::var_os(name));
        Self::from_arg_matches(&cmd.get_matches()).unwrap_or_else(|e| e.exit())
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// API + relay endpoint + Nostr crawler, liveness, trust and notifier daemons. The index
    /// only: DHT crawling is done by `worker` (D156).
    Serve,
    /// Apply database migrations and exit.
    Migrate,
    /// One crawl pass, then exit.
    CrawlOnce {
        /// Wall-clock budget in seconds.
        #[arg(long, default_value_t = 600)]
        seconds: u64,
    },
    /// Check DB, DNS, TLS (NIP-11 of a seed relay) and UDP (tracker connect).
    Selftest,
    /// Refresh the IMDb datasets if due, link every pending torrent, print a JSON report.
    Enrich {
        /// Re-import the datasets even if unchanged.
        #[arg(long)]
        reimport: bool,
        /// Forget every non-manual link check first (full rematch).
        #[arg(long)]
        rematch: bool,
    },
    /// Import the anime datasets when due (or `--force`), match anime torrents, print a report.
    EnrichAnime {
        /// Re-download and re-import even if the datasets were checked recently.
        #[arg(long)]
        force: bool,
    },
    /// Check up to `limit` due infohashes now (seed checks, D45), batch by batch with the
    /// configured rates, and print a JSON report per batch.
    Liveness {
        #[arg(long, default_value_t = 2000)]
        limit: usize,
    },
    /// Crawl worker (docs/WORKERS.md, D96): seed checks and DHT crawling for a main server,
    /// without a database. Prints a JSON report when it stops.
    Worker {
        /// Stop after this many seconds (default: run until SIGINT/SIGTERM).
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// Parse the release attributes (D44) of every torrent again when the parser changed, print a
    /// report.
    Attrs {
        /// Re-parse every torrent, also when this version of the parser did it already.
        #[arg(long)]
        force: bool,
    },
    /// After a worker token leaked: remove every info dict and header probe that worker supplied.
    /// First remove its token from MAGNETAR_WORKER_TOKENS, then restart the server, then run
    /// this: a worker that still has a valid token goes on storing. Prints a JSON report.
    ForgetWorker {
        /// The worker's name, as in MAGNETAR_WORKER_TOKENS.
        name: String,
    },
    /// After a worker token leaked or a worker reported wrong counts: every torrent whose seed
    /// counts came from that worker is checked again now. First remove its token from
    /// MAGNETAR_WORKER_TOKENS, then restart the server, then run this: a worker that still has
    /// a valid token goes on reporting. Prints a JSON report.
    RecheckWorker {
        /// The worker's name, as in MAGNETAR_WORKER_TOKENS.
        name: String,
    },
    /// Copy a database of Magnetar 2026 into the new one (`DATABASE_URL`), compare both and print a
    /// report. The old one is only read. Can be stopped at any time and run again. Exit code 1: stopped
    /// by an error, run it again; 2: refused, nothing was done; 3: a difference is not explained.
    Import {
        /// URL of the old database.
        #[arg(long, env = "MAGNETAR_IMPORT_FROM", hide_env_values = true)]
        from: String,
        /// Pause after each batch (1000 torrents or 500 events), in milliseconds: more is gentler on
        /// the disk.
        #[arg(long, env = "MAGNETAR_IMPORT_PAUSE_MS", default_value_t = 50,
              value_parser = clap::value_parser!(u64).range(0..=60_000))]
        pause_ms: u64,
        /// Where the report goes as JSON (default: `import-report.json` in the state directory).
        #[arg(long)]
        report: Option<PathBuf>,
    },
}

impl Command {
    /// The subcommand as typed on the command line.
    pub fn name(&self) -> &'static str {
        match self {
            Command::Serve => "serve",
            Command::Migrate => "migrate",
            Command::CrawlOnce { .. } => "crawl-once",
            Command::Selftest => "selftest",
            Command::Enrich { .. } => "enrich",
            Command::EnrichAnime { .. } => "enrich-anime",
            Command::Liveness { .. } => "liveness",
            Command::Worker { .. } => "worker",
            Command::Attrs { .. } => "attrs",
            Command::ForgetWorker { .. } => "forget-worker",
            Command::RecheckWorker { .. } => "recheck-worker",
            Command::Import { .. } => "import",
        }
    }
}

/// `MAGNETAR_DHT` (D49): off by default, crawling exposes the host's IP in swarms. A `worker`
/// setting: `serve` does not crawl the DHT (D156).
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DhtMode {
    #[default]
    Off,
    /// BEP 51 sampling only, read-only node (BEP 43), one virtual node.
    Polite,
    /// Sampling + passive capture as a full BEP 5 node on open UDP ports.
    Aggressive,
}

fn lookup_share(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|_| "not a number".to_string())?;
    if (0.01..=1.0).contains(&v) {
        Ok(v)
    } else {
        Err("must be between 0.01 and 1".into())
    }
}

#[derive(Args, Debug, Clone)]
pub struct Config {
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,
    /// Postgres connections of both pools together: half for the API, half for the crawl, at
    /// least 2 each.
    #[arg(
        long,
        env = "MAGNETAR_DB_POOL",
        default_value_t = crate::store::DEFAULT_MAX_CONNECTIONS,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub db_pool: u32,
    #[arg(long, env = "MAGNETAR_BIND", default_value = "127.0.0.1:8787")]
    pub bind: SocketAddr,
    #[arg(long, env = "MAGNETAR_API_TOKEN", hide_env_values = true)]
    pub api_token: Option<String>,
    /// Trust root (npub or hex); written to the `trust.root` setting at startup.
    #[arg(long, env = "MAGNETAR_ROOT_NPUB")]
    pub root_npub: Option<String>,
    /// ntfy base URL, used when the `ntfy.url` setting is unset.
    #[arg(long, env = "MAGNETAR_NTFY_URL")]
    pub ntfy_url: Option<String>,
    #[arg(long, env = "MAGNETAR_NTFY_TOPIC", hide_env_values = true)]
    pub ntfy_topic: Option<String>,
    /// Download output directory (default ~/Downloads/magnetar).
    #[arg(long, env = "MAGNETAR_DOWNLOAD_DIR")]
    pub download_dir: Option<PathBuf>,
    /// Start the librqbit download engine with `serve`. Off by default: its own DHT, trackers and
    /// peers are under no limit of ours, too much for a small router.
    #[arg(long, env = "MAGNETAR_DOWNLOADS", default_value_t = false, action = clap::ArgAction::Set)]
    pub downloads: bool,
    /// Serve the web UI (D132–D135, docs/WEB.md) at `/` with `serve`, and accept its session
    /// cookie on the API. Off: no web routes, `/api/v1/web/*` answers 404 and cookies are
    /// ignored; the bearer API is the same either way.
    #[arg(long, env = "MAGNETAR_WEB_UI", default_value_t = true, action = clap::ArgAction::Set)]
    pub web_ui: bool,
    /// Crawl Nostr relays with `serve` (D118): the relay crawl, its indexer metadata (kinds
    /// 0/3/10000/10002) and NIP-66 relay discovery. Off: no relay is contacted; the API, phone
    /// sync, seed checks, enrichment, trust scoring, the saved-search notifier and the worker
    /// endpoints keep running.
    #[arg(long, env = "MAGNETAR_NOSTR_CRAWL", default_value_t = true, action = clap::ArgAction::Set)]
    pub nostr_crawl: bool,
    /// Pause between crawl passes; 0 = continuous (back to back, see `crawl_interval`).
    #[arg(long, env = "MAGNETAR_CRAWL_INTERVAL_SECS", default_value_t = 900)]
    pub crawl_interval_secs: u64,
    /// Relays crawled per pass.
    #[arg(long, env = "MAGNETAR_CRAWL_MAX_RELAYS", default_value_t = 30)]
    pub crawl_max_relays: usize,
    /// Of those, slots for relays with no events yet (newly discovered first).
    #[arg(long, env = "MAGNETAR_CRAWL_EXPLORE_RELAYS", default_value_t = 10)]
    pub crawl_explore_relays: usize,
    /// Comma-separated seed relays (overrides the `crawl.seed_relays` setting).
    #[arg(long, env = "MAGNETAR_SEED_RELAYS", value_delimiter = ',')]
    pub seed_relays: Vec<String>,
    /// NIP-66 relay discovery from monitor events, every 6 h with `serve`.
    #[arg(long, env = "MAGNETAR_NIP66", default_value_t = true, action = clap::ArgAction::Set)]
    pub nip66: bool,
    /// Comma-separated relays holding NIP-66 monitor events (default: built-in list).
    #[arg(long, env = "MAGNETAR_NIP66_MONITORS", value_delimiter = ',')]
    pub nip66_monitors: Vec<String>,
    /// Comma-separated hex pubkeys of trusted NIP-66 monitors (default: built-in list, D36).
    #[arg(long, env = "MAGNETAR_NIP66_TRUSTED", value_delimiter = ',')]
    pub nip66_trusted: Vec<String>,
    /// Comma-separated addresses and networks of our own that no tracker, relay, DHT walk or
    /// download peer may be sent to (D112), e.g. the line's WAN IPv4 and its IPv6 prefix:
    /// `203.0.113.7,2a01:db8:1:2::/56`. Interface addresses and the address the DHT crawler or
    /// UPnP learns are refused without it.
    #[arg(long, env = "MAGNETAR_OWN_ADDRS", value_delimiter = ',')]
    pub own_addrs: Vec<String>,
    /// Offline IMDb identification from the non-commercial datasets (D40).
    #[arg(long, env = "MAGNETAR_IMDB", default_value_t = true, action = clap::ArgAction::Set)]
    pub imdb: bool,
    /// Also import title.akas (519 MB to download on 2026-10-25) for localised titles.
    #[arg(long, env = "MAGNETAR_IMDB_AKAS", default_value_t = false, action = clap::ArgAction::Set)]
    pub imdb_akas: bool,
    /// Where dataset downloads live (default <state dir>/datasets).
    #[arg(long, env = "MAGNETAR_DATASET_DIR")]
    pub dataset_dir: Option<PathBuf>,
    /// Conditional re-download + re-import of the IMDb datasets every N hours.
    #[arg(long, env = "MAGNETAR_IMDB_REFRESH_HOURS", default_value_t = 168)]
    pub imdb_refresh_hours: u64,
    /// Offline anime identification from anime-offline-database + Fribb anime-lists (D41).
    #[arg(long, env = "MAGNETAR_ANIME_DB", default_value_t = true, action = clap::ArgAction::Set)]
    pub anime_db: bool,
    /// anime-offline-database JSONL source: URL or local file, `.zst` is decompressed
    /// (default: the latest cedya77 weekly release; a `…/download/<tag>/…` URL pins one).
    #[arg(long, env = "MAGNETAR_ANIME_AOD_URL")]
    pub anime_aod_url: Option<String>,
    /// Fribb `anime-list-full.json` source: URL or local file (default: master on GitHub).
    #[arg(long, env = "MAGNETAR_ANIME_FRIBB_URL")]
    pub anime_fribb_url: Option<String>,
    /// TMDB API read access token (or v3 key) for posters/overviews; unset = TMDB off (D42).
    #[arg(long, env = "MAGNETAR_TMDB_TOKEN", hide_env_values = true)]
    pub tmdb_token: Option<String>,
    /// Comma-separated TMDB languages, preferred first.
    #[arg(
        long,
        env = "MAGNETAR_TMDB_LANGS",
        value_delimiter = ',',
        default_value = "en-US,fr-FR"
    )]
    pub tmdb_langs: Vec<String>,
    /// Poster cache (default `$XDG_CACHE_HOME/magnetar/images` or ~/.cache/magnetar/images).
    #[arg(long, env = "MAGNETAR_IMAGE_CACHE_DIR")]
    pub image_cache_dir: Option<PathBuf>,
    /// TMDB requests per second (token bucket, bursts of up to 5).
    #[arg(long, env = "MAGNETAR_TMDB_RPS", default_value_t = 20)]
    pub tmdb_rps: u32,
    /// Background TMDB prefetch of recently matched media per hour; 0 = only on detail views.
    #[arg(long, env = "MAGNETAR_TMDB_PREFETCH_PER_HOUR", default_value_t = 60)]
    pub tmdb_prefetch_per_hour: u32,
    /// Where the search index lives (default <state dir>/search-index-v2).
    #[arg(long, env = "MAGNETAR_SEARCH_INDEX_DIR")]
    pub search_index_dir: Option<PathBuf>,
    /// Seconds a change waits at most before search shows it. A user's edit does not wait, and
    /// 5,000 waiting changes are applied at once.
    #[arg(
        long,
        env = "MAGNETAR_SEARCH_COMMIT_SECS",
        default_value_t = 60,
        value_parser = clap::value_parser!(u64).range(1..=3600)
    )]
    pub search_commit_secs: u64,
    /// Infohashes per seed-check batch (D45).
    #[arg(
        long,
        env = "MAGNETAR_LIVENESS_BATCH",
        default_value_t = 2000,
        value_parser = clap::value_parser!(u64).range(1..=50_000)
    )]
    pub liveness_batch: u64,
    /// Pause after a batch that emptied the queue (back to back while a full batch is due).
    #[arg(long, env = "MAGNETAR_LIVENESS_INTERVAL_SECS", default_value_t = 60)]
    pub liveness_interval_secs: u64,
    /// Scrape requests per second per tracker (74 hashes per UDP packet, 50 per HTTP GET).
    #[arg(long, env = "MAGNETAR_LIVENESS_TRACKER_RPS", default_value_t = 1.0)]
    pub liveness_tracker_rps: f64,
    /// Trackers scraped at the same time.
    #[arg(
        long,
        env = "MAGNETAR_LIVENESS_TRACKER_CONCURRENCY",
        default_value_t = 16
    )]
    pub liveness_tracker_concurrency: usize,
    /// DHT fallback for infohashes no tracker answered. Default: on for a worker, whose line has
    /// a budget; off for the server, which leaves those torrents to its workers.
    #[arg(long, env = "MAGNETAR_LIVENESS_DHT", action = clap::ArgAction::Set)]
    pub liveness_dht: Option<bool>,
    /// Scrape torrents that list no tracker (DHT-only ones) on the default public trackers
    /// their magnet links get. Off: they are asked only through the DHT (if on), so a local
    /// check server with every outbound activity off never contacts a public tracker (D136).
    #[arg(long, env = "MAGNETAR_LIVENESS_FALLBACK_TRACKERS", default_value_t = true, action = clap::ArgAction::Set)]
    pub liveness_fallback_trackers: bool,
    /// Check seeds from this server too. Off: it checks nothing on its own; crawl workers, boosts,
    /// forced checks, the pruning and the totals go on. The `liveness.enabled` setting of the
    /// database means the same: own checks run only if both are true.
    #[arg(long, env = "MAGNETAR_LIVENESS_LOCAL", default_value_t = true, action = clap::ArgAction::Set)]
    pub liveness_local: bool,
    /// DHT walks at the same time.
    #[arg(long, env = "MAGNETAR_LIVENESS_DHT_CONCURRENCY", default_value_t = 32)]
    pub liveness_dht_concurrency: usize,
    /// The seed checker's shared pace while the crawler is off (D109): its DHT walks and, with
    /// `MAGNETAR_LIVENESS_DHT=false` too, its tracker contacts (D113, D146). With the crawler
    /// on, both share `MAGNETAR_DHT_QPS` with it, and the walks get at most this much of it.
    #[arg(long, env = "MAGNETAR_LIVENESS_DHT_QPS", default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=20_000))]
    pub liveness_dht_qps: u32,
    /// Destination budget (D150, docs/CONFIG.md): distinct public destination IPs this process
    /// may contact in any 300 s (Nostr relays, trackers, TMDB, IMDb, DB-IP, ntfy…; not the DHT,
    /// which has its own pace). 0 turns the budget off. Default 1024; a worker's is its line's
    /// (`home` 128), and is kept free for them.
    #[arg(long, env = "MAGNETAR_NET_DESTS", value_parser = clap::value_parser!(u32).range(0..=1_000_000))]
    pub net_dests: Option<u32>,
    /// Destination budget: new outbound connections per second (D150). Default 20; a worker's is
    /// its line's (`home` 5, `shared` 10).
    #[arg(long, env = "MAGNETAR_NET_FLOWS", value_parser = clap::value_parser!(u32).range(1..=100_000))]
    pub net_flows: Option<u32>,
    /// Worker: what it crawls from. `home`: a small consumer router (about 1024 destinations per
    /// 300 s). `shared`: a router that holds more, shared with other services (about 4096).
    /// `direct`: no limit (no home router on the way). `off` or unset: no DHT crawl; seed
    /// checks keep to `home`. Settings given explicitly win over the profile's.
    #[arg(long, env = "MAGNETAR_LINE", default_value = "", value_parser = crate::line::parse, hide_default_value = true)]
    pub line: crate::line::Line,
    /// Worker: distinct public destinations in any 300 s, everything included. 0 = no limit.
    /// Default: the line's (`home` 1024, `shared` 4096).
    #[arg(long, env = "MAGNETAR_LINE_DESTS", value_parser = clap::value_parser!(u32).range(0..=1_000_000))]
    pub line_dests: Option<u32>,
    /// Worker: router entries (NAT, connection tracking) held at once, as estimated from what it
    /// sent. 0 = no limit. Default: the line's (`home` 4096, `shared` 4096).
    #[arg(long, env = "MAGNETAR_LINE_ENTRIES", value_parser = clap::value_parser!(u32).range(0..=1_000_000))]
    pub line_entries: Option<u32>,
    /// Worker: native DHT crawler (docs/DHT.md): off, polite or aggressive. No effect on
    /// `serve` (D156; a warning says so).
    #[arg(long, env = "MAGNETAR_DHT", value_enum, default_value = "off")]
    pub dht: DhtMode,
    /// Worker: find new torrents in the DHT (D118): BEP 51 sampling and the triage of hashes
    /// heard in incoming `get_peers` / `announce_peer`. Off: the worker's DHT node only looks
    /// peers up (probe backfill); nothing new is sampled or triaged. Ignored by `serve` / `dht`.
    #[arg(long, env = "MAGNETAR_DHT_DISCOVER", default_value_t = true, action = clap::ArgAction::Set)]
    pub dht_discover: bool,
    /// First UDP port; virtual node i listens on PORT + i (aggressive; polite is ephemeral).
    #[arg(long, env = "MAGNETAR_DHT_PORT", default_value_t = 6891, value_parser = clap::value_parser!(u16).range(1..=65504))]
    pub dht_port: u16,
    /// Virtual nodes, 1–32 (default 4 aggressive, 1 polite). Each has its own socket, receive
    /// task and lock (D106); beyond 8 the BEP 42 prefixes repeat.
    #[arg(long, env = "MAGNETAR_DHT_NODES", value_parser = clap::value_parser!(u8).range(1..=32))]
    pub dht_nodes: Option<u8>,
    /// Outbound KRPC queries per second, all kinds (default 200 aggressive, 50 polite).
    #[arg(long, env = "MAGNETAR_DHT_QPS", value_parser = clap::value_parser!(u32).range(1..=20_000))]
    pub dht_qps: Option<u32>,
    /// Crawl pool size in nodes (default 1000000 aggressive, 200000 polite).
    #[arg(long, env = "MAGNETAR_DHT_POOL", value_parser = clap::value_parser!(u64).range(1000..=20_000_000))]
    pub dht_pool: Option<u64>,
    /// Also queue infohashes already known from Nostr (to verify their file lists).
    #[arg(long, env = "MAGNETAR_DHT_FETCH_KNOWN", default_value_t = false, action = clap::ArgAction::Set)]
    pub dht_fetch_known: bool,
    /// Worker: how peers are found for sampled hashes. `source`: ask the node that named them
    /// for each, 1 query/s, one flow; a full lookup (about 21 more nodes) only for what is left,
    /// from the share below. `lookup`: a full lookup for nearly every hash (the older method).
    #[arg(
        long,
        env = "MAGNETAR_DHT_COLLECT",
        value_enum,
        default_value = "source"
    )]
    pub dht_collect: Collect,
    /// Worker, with `MAGNETAR_DHT_COLLECT=source`: share of the query rate for lookups of hashes
    /// no source node could serve (0.01-1). Announced hashes are looked up at once, and count.
    #[arg(long, env = "MAGNETAR_DHT_LOOKUP_SHARE", default_value_t = 0.1, value_parser = lookup_share)]
    pub dht_lookup_share: f64,
    /// Peer lookups running at once (default 0.4 per query/s aggressive, 8 polite). With
    /// `MAGNETAR_DHT_COLLECT=lookup`, all peer collections.
    #[arg(long, env = "MAGNETAR_DHT_PEER_LOOKUPS", value_parser = clap::value_parser!(u32).range(1..=8192))]
    pub dht_peer_lookups: Option<u32>,
    /// Soft per-query timeout of peer lookups, ms (D93): a query unanswered by then no longer
    /// holds up the lookup (the next node is asked), a late answer is still used until 4 s.
    #[arg(long, env = "MAGNETAR_DHT_LOOKUP_TIMEOUT_MS", default_value_t = 4000, value_parser = clap::value_parser!(u32).range(100..=4000))]
    pub dht_lookup_timeout_ms: u32,
    /// Peers tried per infohash by the metadata fetcher; a lookup stops once it knows this many.
    #[arg(long, env = "MAGNETAR_DHT_PEERS_PER_HASH", default_value_t = 24, value_parser = clap::value_parser!(u32).range(1..=64))]
    pub dht_peers_per_hash: u32,
    /// Share of the KRPC budget reserved for BEP 51 sampling, sent ahead of the lookups' queue
    /// (D106, 0–1). 0 = the sampler queues behind every lookup query (about 1 % of the queries
    /// at 2048 lookups on the fiber line, docs/DHT.md §20).
    #[arg(long, env = "MAGNETAR_DHT_SAMPLE_PRIORITY", default_value_t = 0.0)]
    pub dht_sample_priority: f64,
    /// BEP 9 metadata fetches in flight (default 128 aggressive, 16 polite).
    #[arg(long, env = "MAGNETAR_DHT_FETCH_CONCURRENCY", value_parser = clap::value_parser!(u32).range(1..=2048))]
    pub dht_fetch_concurrency: Option<u32>,
    /// Largest info dict fetched, in bytes (BEP 9 sets no limit).
    #[arg(long, env = "MAGNETAR_DHT_METADATA_MAX", default_value_t = 16 * 1024 * 1024, value_parser = clap::value_parser!(u64).range(16_384..=67_108_864))]
    pub dht_metadata_max: u64,
    /// New TCP connection attempts per second for metadata fetches. Default: half the DHT query
    /// rate, 5–150 (D109: an unanswered attempt holds a router NAT entry for up to 120 s; router
    /// benchmark: 200 safe alone, 400 breaks the user's router; docs/research/router-bench.md).
    #[arg(long, env = "MAGNETAR_DHT_TCP_RATE", value_parser = clap::value_parser!(u32).range(1..=2000))]
    pub dht_tcp_rate: Option<u32>,
    /// TCP connections open at once for metadata fetches (benchmark: ~440 held). Default 350,
    /// `home` 50.
    #[arg(long, env = "MAGNETAR_DHT_TCP_MAX", value_parser = clap::value_parser!(u32).range(1..=10_000))]
    pub dht_tcp_max: Option<u32>,
    /// Server: rows `dht_seen` may hold before queued and failed hashes are forgotten sooner than
    /// 7 days after they were due.
    #[arg(long, env = "MAGNETAR_DHT_SEEN_MAX_ROWS", default_value_t = crate::db::triage::SEEN_MAX_ROWS, value_parser = clap::value_parser!(u64).range(100_000..))]
    pub dht_seen_max_rows: u64,
    /// Router health probe: TCP-connect targets, comma-separated, or `off`.
    #[arg(
        long,
        env = "MAGNETAR_DHT_PROBE",
        default_value = "1.1.1.1:443,9.9.9.9:443"
    )]
    pub dht_probe: String,
    /// Map the crawler's UDP ports on the router with UPnP IGD (D57, D72). Default: on in
    /// aggressive mode, off in polite mode (ephemeral port, nothing to map).
    #[arg(long, env = "MAGNETAR_DHT_UPNP", action = clap::ArgAction::Set)]
    pub dht_upnp: Option<bool>,
    /// Gateway for a unicast SSDP M-SEARCH, `host[:port]` (port 1900 by default). Default: the
    /// default gateway of /proc/net/route. Needed in Docker (the container's gateway is the
    /// bridge).
    #[arg(long, env = "MAGNETAR_DHT_UPNP_GATEWAY")]
    pub dht_upnp_gateway: Option<String>,
    /// LAN address the router maps the ports to. Default: the address the connection to the
    /// gateway leaves from. Required in Docker (the container only sees its bridge address).
    #[arg(long, env = "MAGNETAR_DHT_UPNP_LOCAL_IP")]
    pub dht_upnp_local_ip: Option<std::net::Ipv4Addr>,
    /// Extra hard-blocklist terms (D53): plain text, one per line, `context:` prefix for the
    /// context tier. Additive only; a file that does not load stops the server.
    #[arg(long, env = "MAGNETAR_BLOCKLIST_FILE")]
    pub blocklist_file: Option<std::path::PathBuf>,
    // --- Crawl map (docs/CRAWLMAP.md, D101–D105) ---
    /// IP → country / network databases (DB-IP Lite, CC BY 4.0): `on` (country + ASN),
    /// `country` (country only, smaller), `off` (no geo counting; the map says so).
    #[arg(long, env = "MAGNETAR_GEOIP", value_enum, default_value_t = crate::geo::GeoMode::On)]
    pub geoip: crate::geo::GeoMode,
    /// Where the databases live (default `<state dir>/geoip`, worker `<worker state dir>/geoip`).
    #[arg(long, env = "MAGNETAR_GEOIP_DIR")]
    pub geoip_dir: Option<PathBuf>,
    /// Download them on first start and refresh monthly; false = use the files in the
    /// directory only (offline).
    #[arg(long, env = "MAGNETAR_GEOIP_DOWNLOAD", default_value_t = true, action = clap::ArgAction::Set)]
    pub geoip_download: bool,
    // --- Crawl workers (docs/WORKERS.md, D96–D100) ---
    /// Server: `name:token,name:token`, one token per worker (separate from
    /// MAGNETAR_API_TOKEN). Unset = no worker can connect.
    #[arg(long, env = "MAGNETAR_WORKER_TOKENS", hide_env_values = true)]
    pub worker_tokens: Option<String>,
    /// Server: seed-check lease length handed to workers, seconds.
    #[arg(long, env = "MAGNETAR_WORKER_LEASE_SECS", default_value_t = crate::fleet::DEFAULT_LEASE_SECS, value_parser = clap::value_parser!(u64).range(60..=86_400))]
    pub worker_lease_secs: u64,
    /// Server: new DHT hashes one worker's triage may queue per hour (D113); beyond it the
    /// worker is told to fetch nothing new until the budget refills. 0 = no cap.
    #[arg(long, env = "MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR", default_value_t = crate::fleet::DEFAULT_TRIAGE_NEW_PER_HOUR)]
    pub worker_triage_new_per_hour: u64,
    /// Worker: the main server's base URL, e.g. https://<host>.<tailnet>.ts.net.
    #[arg(long, env = "MAGNETAR_WORKER_SERVER")]
    pub worker_server: Option<String>,
    /// Worker: this worker's token (one entry of the server's MAGNETAR_WORKER_TOKENS).
    #[arg(long, env = "MAGNETAR_WORKER_TOKEN", hide_env_values = true)]
    pub worker_token: Option<String>,
    /// Worker: local state (DHT node ids and contacts), default <state dir>/worker.
    #[arg(long, env = "MAGNETAR_WORKER_STATE_DIR")]
    pub worker_state_dir: Option<PathBuf>,
    /// Worker: take seed-check leases from the server.
    #[arg(long, env = "MAGNETAR_WORKER_LIVENESS", default_value_t = true, action = clap::ArgAction::Set)]
    pub worker_liveness: bool,
    /// Worker: infohashes per seed-check lease at most; fewer when the line (`MAGNETAR_LINE`) has
    /// no room for the DHT walks they need.
    #[arg(long, env = "MAGNETAR_WORKER_LIVENESS_BATCH", default_value_t = 500, value_parser = clap::value_parser!(u32).range(1..=50_000))]
    pub worker_liveness_batch: u32,
    /// Worker: slow down (pause discovery, halve rates, no new leases) below this much
    /// available memory, MB; 0 = off.
    #[arg(long, env = "MAGNETAR_WORKER_MIN_FREE_MB", default_value_t = 250)]
    pub worker_min_free_mb: u64,
    /// Worker: also slow down while its own RSS is above this, MB; 0 = off.
    #[arg(long, env = "MAGNETAR_WORKER_RSS_MAX_MB", default_value_t = 0)]
    pub worker_rss_max_mb: u64,
    /// Worker: start no new sampling, lookup, fetch, probe or seed check while this machine's
    /// connection-tracking table (`nf_conntrack_count`, every program's entries) holds this
    /// many entries, until it is under 80 % of it. 0 = off. Default: half of
    /// `nf_conntrack_max`, at most 12000.
    #[arg(long, env = "MAGNETAR_CONNTRACK_CEILING")]
    pub conntrack_ceiling: Option<u64>,
    /// Worker: public DNS resolvers asked every 2 s from a new port, comma-separated
    /// `ip:port`, or `off`. More loss than this line usually has pauses new work. The first
    /// minute measures that, before the crawl and the seed checks start.
    #[arg(
        long,
        env = "MAGNETAR_DNS_PROBE",
        default_value = "1.1.1.1:53,9.9.9.9:53"
    )]
    pub dns_probe: String,
    /// Worker: results (info dicts) buffered for upload at most, MB; fetching waits beyond.
    #[arg(long, env = "MAGNETAR_WORKER_UPLOAD_BUFFER_MB", default_value_t = 16, value_parser = clap::value_parser!(u64).range(1..=1024))]
    pub worker_upload_buffer_mb: u64,
    // --- Header probes (docs/PROBES.md, D117): crawl workers only ---
    /// Worker: after a metadata fetch, read the few blocks of the torrent's files that sniff
    /// needs (real file types, console ids, video/audio quality) and upload the results. Off
    /// by default; ignored (logged) by every other command: the main server never probes.
    #[arg(long, env = "MAGNETAR_PROBE", default_value_t = false, action = clap::ArgAction::Set)]
    pub probe: bool,
    /// Worker: announce and serve the whole hash-checked pieces a probe holds, to that probe's
    /// peers, within fixed caps (4 MiB and 256 KiB/s per probe). **On is sharing.** Off: never
    /// a byte of piece data out, `HAVE_NONE`, never an unchoke.
    #[arg(long, env = "MAGNETAR_PROBE_UPLOAD", default_value_t = false, action = clap::ArgAction::Set)]
    pub probe_upload: bool,
    /// Worker: pieces up to this length are fetched whole and SHA-1 checked (results then
    /// count as verified); longer ones only as the 16 KiB blocks sniff reads, unverified.
    #[arg(long, env = "MAGNETAR_PROBE_WHOLE_PIECE_MAX", default_value_t = 1024 * 1024, value_parser = clap::value_parser!(u64).range(16_384..=16_777_216))]
    pub probe_whole_piece_max: u64,
    /// Worker: header probes started per minute at most (up to 4 at once after a lull).
    #[arg(long, env = "MAGNETAR_PROBE_PER_MIN", default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=6000))]
    pub probe_per_min: u32,
    /// Worker: header probes at once.
    #[arg(long, env = "MAGNETAR_PROBE_PARALLEL", default_value_t = 8, value_parser = clap::value_parser!(u32).range(1..=256))]
    pub probe_parallel: u32,
    /// Worker: peer connections one probe may use (the metadata peer included).
    #[arg(long, env = "MAGNETAR_PROBE_PEERS", default_value_t = 2, value_parser = clap::value_parser!(u32).range(1..=8))]
    pub probe_peers: u32,
    /// Worker: connections one probe may try to find those further peers. Each is a new
    /// connection for the router, and most peer addresses are stale.
    #[arg(long, env = "MAGNETAR_PROBE_CONNECT_ATTEMPTS", default_value_t = 8, value_parser = clap::value_parser!(u32).range(0..=1000))]
    pub probe_connect_attempts: u32,
    /// Worker: piece bytes one probe may download, bytes.
    #[arg(long, env = "MAGNETAR_PROBE_MAX_BYTES", default_value_t = 8 * 1024 * 1024, value_parser = clap::value_parser!(u64).range(65_536..=67_108_864))]
    pub probe_max_bytes: u64,
    /// Worker: probe torrents indexed before probes existed (D118): lease them from the server,
    /// look their peers up in the DHT, fetch the info dict again and probe it. Needs
    /// `MAGNETAR_PROBE=true` and `MAGNETAR_DHT`; paced by the probe settings.
    #[arg(long, env = "MAGNETAR_PROBE_BACKFILL", default_value_t = false, action = clap::ArgAction::Set)]
    pub probe_backfill: bool,
}

impl Config {
    /// Warnings for settings that have no effect on the subcommand being run (logged at start,
    /// never an error): a leftover or misplaced setting should be seen, not silently ignored.
    /// A setting at its default (or blank) never warns.
    pub fn misplaced(&self, cmd: &Command) -> Vec<String> {
        let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
        let worker = matches!(cmd, Command::Worker { .. });
        let serve = matches!(cmd, Command::Serve);
        let mut out = Vec::new();
        // D156: only a worker crawls the DHT.
        if !worker && self.dht != DhtMode::Off {
            let mode = match self.dht {
                DhtMode::Off => "off",
                DhtMode::Polite => "polite",
                DhtMode::Aggressive => "aggressive",
            };
            out.push(format!(
                "MAGNETAR_DHT={mode} has no effect on `{}` since D156: the server no longer \
                 crawls the DHT; run a `worker` (docs/WORKERS.md)",
                cmd.name()
            ));
        }
        // D117: header probes run on crawl workers only; nothing else builds a prober.
        if !worker && self.probe {
            out.push(
                "MAGNETAR_PROBE is a crawl-worker setting (docs/PROBES.md): this command never \
                 runs header probes; ignored"
                    .into(),
            );
        }
        if !worker && self.line != crate::line::Line::Unset {
            out.push(format!(
                "MAGNETAR_LINE={} is a crawl-worker setting (docs/WORKERS.md): it limits nothing \
                 on `{}`; ignored",
                self.line.as_str(),
                cmd.name()
            ));
        }
        if serve {
            for (name, v) in [
                ("MAGNETAR_WORKER_SERVER", &self.worker_server),
                ("MAGNETAR_WORKER_TOKEN", &self.worker_token),
            ] {
                if set(v) {
                    out.push(format!(
                        "{name} is a crawl-worker setting (docs/WORKERS.md): it has no effect \
                         on `serve`; ignored"
                    ));
                }
            }
        }
        if worker && set(&self.worker_tokens) {
            out.push(
                "MAGNETAR_WORKER_TOKENS is the main server's list of worker tokens \
                 (docs/WORKERS.md): it has no effect on `worker`, which sends its own \
                 MAGNETAR_WORKER_TOKEN; ignored"
                    .into(),
            );
        }
        out
    }

    /// [`Config::liveness_dht`], or the server's default (`line::resolve` sets a worker's).
    pub fn liveness_dht(&self) -> bool {
        self.liveness_dht.unwrap_or(false)
    }

    /// [`Config::net_dests`], or its default.
    pub fn net_dests(&self) -> u32 {
        self.net_dests.unwrap_or(1024)
    }

    /// [`Config::net_flows`], or its default.
    pub fn net_flows(&self) -> u32 {
        self.net_flows.unwrap_or(20)
    }

    pub fn database_url(&self) -> anyhow::Result<&str> {
        self.database_url
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is not set"))
    }

    /// Periodic mode: the pause between passes, at least [`MIN_CRAWL_INTERVAL`]. None means
    /// continuous mode (`MAGNETAR_CRAWL_INTERVAL_SECS=0`), where the crawler loop picks its own
    /// short pause (D32).
    pub fn crawl_interval(&self) -> Option<Duration> {
        (self.crawl_interval_secs > 0)
            .then(|| Duration::from_secs(self.crawl_interval_secs).max(MIN_CRAWL_INTERVAL))
    }

    pub fn liveness_batch_size(&self) -> usize {
        self.liveness_batch as usize
    }

    /// Idle pause of the seed checker, at least 5 s.
    pub fn liveness_interval(&self) -> Duration {
        Duration::from_secs(self.liveness_interval_secs.max(5))
    }

    pub fn seed_relays(&self) -> Vec<String> {
        self.seed_relays
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    fn home() -> PathBuf {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn download_dir(&self) -> PathBuf {
        self.download_dir
            .clone()
            .unwrap_or_else(|| Self::home().join("Downloads").join("magnetar"))
    }

    /// `MAGNETAR_DATASET_DIR`, else `<state dir>/datasets` (D40).
    pub fn dataset_dir(&self) -> PathBuf {
        self.dataset_dir
            .clone()
            .unwrap_or_else(|| self.state_dir().join("datasets"))
    }

    /// `MAGNETAR_SEARCH_INDEX_DIR`, else `<state dir>/search-index-v2` (D43). Without the `-v2` it
    /// is the index of the 2026 database, which stays as it was.
    pub fn search_index_dir(&self) -> PathBuf {
        self.search_index_dir
            .clone()
            .unwrap_or_else(|| self.state_dir().join("search-index-v2"))
    }

    pub fn image_cache_dir(&self) -> PathBuf {
        self.image_cache_dir.clone().unwrap_or_else(|| {
            std::env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| Self::home().join(".cache"))
                .join("magnetar")
                .join("images")
        })
    }

    /// The crawl map's database settings; `default_dir` when `MAGNETAR_GEOIP_DIR` is unset.
    pub fn geo_config(&self, default_dir: PathBuf) -> crate::geo::GeoConfig {
        crate::geo::GeoConfig {
            mode: self.geoip,
            dir: self.geoip_dir.clone().unwrap_or(default_dir),
            download: self.geoip_download,
            base_url: crate::geo::DEFAULT_BASE_URL.into(),
        }
    }

    /// `$XDG_STATE_HOME/magnetar` or `~/.local/state/magnetar`.
    pub fn state_dir(&self) -> PathBuf {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| Self::home().join(".local").join("state"))
            .join("magnetar")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn parses_cli() {
        let cli = Cli::try_parse_from([
            "magnetar-server",
            "--seed-relays",
            "wss://a, wss://b",
            "--downloads",
            "false",
            "crawl-once",
            "--seconds",
            "30",
        ])
        .unwrap();
        assert!(matches!(cli.command, Command::CrawlOnce { seconds: 30 }));
        assert_eq!(cli.config.seed_relays(), vec!["wss://a", "wss://b"]);
        assert!(!cli.config.downloads);
        assert_eq!(cli.config.db_pool, crate::store::DEFAULT_MAX_CONNECTIONS);
        assert!(Cli::try_parse_from(["magnetar-server", "--db-pool", "0", "serve"]).is_err());
        assert!(Cli::try_parse_from(["magnetar-server", "bogus"]).is_err());
    }

    #[test]
    fn fallback_trackers_flag() {
        // On by default; off, a tracker-less torrent is never scraped on a public tracker (D136).
        let on = Cli::try_parse_from(["magnetar-server", "serve"]).unwrap();
        assert!(on.config.liveness_fallback_trackers);
        assert!(
            !crate::liveness::liveness_config(&on.config, None)
                .fallback_trackers
                .is_empty()
        );
        let off = Cli::try_parse_from([
            "magnetar-server",
            "--liveness-fallback-trackers",
            "false",
            "serve",
        ])
        .unwrap();
        assert!(!off.config.liveness_fallback_trackers);
        assert!(
            crate::liveness::liveness_config(&off.config, None)
                .fallback_trackers
                .is_empty()
        );
    }

    /// What a server does on its own must be safe behind a small router: no librqbit, no DHT.
    #[test]
    fn server_defaults_are_safe() {
        let cfg = |args: &[&str]| {
            let args = [&["magnetar-server"], args].concat();
            Cli::try_parse_from(args).unwrap().config
        };
        let d = cfg(&["serve"]);
        assert!(!d.downloads && !d.liveness_dht());
        assert!(!crate::liveness::liveness_config(&d, None).use_dht);
        let on = cfg(&["--liveness-dht", "true", "--downloads", "true", "serve"]);
        assert!(on.downloads && crate::liveness::liveness_config(&on, None).use_dht);
        // A worker's walks are under its line's budget: on unless switched off.
        assert!(crate::line::resolve(&cfg(&["worker"])).liveness_dht());
        let off = cfg(&["--liveness-dht", "false", "worker"]);
        assert!(!crate::line::resolve(&off).liveness_dht());
        // The index of the 2026 database is in `search-index`.
        assert!(d.search_index_dir().ends_with("magnetar/search-index-v2"));
    }

    #[test]
    fn web_ui_flag() {
        // On by default (D132); `false` turns the UI and its cookie auth off.
        let on = Cli::try_parse_from(["magnetar-server", "serve"]).unwrap();
        assert!(on.config.web_ui);
        let off = Cli::try_parse_from(["magnetar-server", "--web-ui", "false", "serve"]).unwrap();
        assert!(!off.config.web_ui);
        assert!(Cli::try_parse_from(["magnetar-server", "--web-ui", "maybe", "serve"]).is_err());
    }

    #[test]
    fn parses_dht_options() {
        let cli = Cli::try_parse_from([
            "magnetar-server",
            "--dht",
            "aggressive",
            "--dht-nodes",
            "2",
            "worker",
        ])
        .unwrap();
        assert_eq!(cli.config.dht, DhtMode::Aggressive);
        assert_eq!(cli.config.dht_nodes, Some(2));
        assert!(matches!(cli.command, Command::Worker { seconds: None }));
        // D156: the bounded `dht` command is gone.
        assert!(Cli::try_parse_from(["magnetar-server", "dht", "--seconds", "60"]).is_err());
        let default = Cli::try_parse_from(["magnetar-server", "serve"]).unwrap();
        assert_eq!(default.config.dht, DhtMode::Off);
        for bad in [
            ["--dht-nodes", "33"],
            ["--dht-qps", "20001"],
            ["--dht-nodes", "0"],
            ["--dht", "loud"],
        ] {
            let mut args = vec!["magnetar-server"];
            args.extend(bad);
            args.push("serve");
            assert!(Cli::try_parse_from(args).is_err(), "{bad:?}");
        }
    }

    /// D118: the Nostr crawl and DHT discovery are on by default, backfill off; each can be
    /// switched.
    #[test]
    fn crawl_switches() {
        let d = Cli::try_parse_from(["magnetar-server", "worker"])
            .unwrap()
            .config;
        assert!(d.nostr_crawl && d.dht_discover && !d.probe_backfill);
        let off = Cli::try_parse_from([
            "magnetar-server",
            "--nostr-crawl",
            "false",
            "--dht-discover",
            "false",
            "--probe-backfill",
            "true",
            "worker",
        ])
        .unwrap()
        .config;
        assert!(!off.nostr_crawl && !off.dht_discover && off.probe_backfill);
    }

    /// D117: header probes are off by default, upload too, and the settings are bounded.
    #[test]
    fn probe_settings() {
        let d = Cli::try_parse_from(["magnetar-server", "worker"])
            .unwrap()
            .config;
        assert!(!d.probe && !d.probe_upload);
        assert_eq!(
            (
                d.probe_whole_piece_max,
                d.probe_per_min,
                d.probe_parallel,
                d.probe_peers,
                d.probe_connect_attempts,
                d.probe_max_bytes
            ),
            (1 << 20, 30, 8, 2, 8, 8 << 20)
        );
        assert!(crate::worker::probe_config(&d).is_none());
        let on = Cli::try_parse_from([
            "magnetar-server",
            "--probe",
            "true",
            "--probe-max-bytes",
            "524288",
            "--probe-connect-attempts",
            "3",
            "worker",
        ])
        .unwrap()
        .config;
        let pc = crate::worker::probe_config(&on).unwrap();
        assert!(!pc.upload, "upload stays off unless set");
        assert_eq!(pc.whole_piece_max, 524_288, "a whole piece fits the budget");
        assert_eq!(pc.connect_attempts, 3);
        for bad in [
            ["--probe-peers", "0"],
            ["--probe-peers", "9"],
            ["--probe-per-min", "0"],
            ["--probe-max-bytes", "1000"],
            ["--probe-whole-piece-max", "1"],
        ] {
            let mut args = vec!["magnetar-server"];
            args.extend(bad);
            args.push("worker");
            assert!(Cli::try_parse_from(args).is_err(), "{bad:?}");
        }
    }

    /// D156: a setting that does nothing on the subcommand being run is named in a warning;
    /// a default configuration says nothing.
    #[test]
    fn misplaced_settings_warn() {
        let warn = |args: &[&str], cmd: &str| {
            let mut v = vec!["magnetar-server"];
            v.extend(args);
            v.push(cmd);
            let cli = Cli::try_parse_from(v).unwrap();
            cli.config.misplaced(&cli.command)
        };
        for cmd in ["serve", "worker", "migrate", "liveness"] {
            assert!(warn(&[], cmd).is_empty(), "{cmd}: {:?}", warn(&[], cmd));
        }
        // Explicit defaults and blank values (an empty compose variable) are not "set".
        let blank = [
            "--dht",
            "off",
            "--probe",
            "false",
            "--worker-server",
            " ",
            "--worker-token",
            "",
            "--worker-tokens",
            "",
        ];
        assert!(warn(&blank, "serve").is_empty());
        assert!(warn(&blank, "worker").is_empty());

        // MAGNETAR_DHT: every command but `worker`.
        let w = warn(&["--dht", "aggressive"], "serve");
        assert_eq!(
            w,
            [
                "MAGNETAR_DHT=aggressive has no effect on `serve` since D156: the server no \
              longer crawls the DHT; run a `worker` (docs/WORKERS.md)"
            ]
        );
        let w = warn(&["--dht", "polite"], "liveness");
        assert_eq!(w.len(), 1);
        assert!(w[0].starts_with("MAGNETAR_DHT=polite has no effect on `liveness`"));
        assert!(warn(&["--dht", "aggressive"], "worker").is_empty());

        // MAGNETAR_PROBE (D117): every command but `worker`, in its old words.
        let w = warn(&["--probe", "true"], "serve");
        assert_eq!(
            w,
            [
                "MAGNETAR_PROBE is a crawl-worker setting (docs/PROBES.md): this command never \
              runs header probes; ignored"
            ]
        );
        assert_eq!(warn(&["--probe", "true"], "migrate").len(), 1);
        assert!(warn(&["--probe", "true"], "worker").is_empty());

        let w = warn(&["--line", "home"], "serve");
        assert!(w[0].starts_with("MAGNETAR_LINE=home is a crawl-worker setting"));
        assert!(warn(&["--line", ""], "serve").is_empty());
        assert!(warn(&["--line", "home"], "worker").is_empty());

        // The worker's client settings on `serve`, one warning each; the values stay out.
        let client = [
            "--worker-server",
            "https://main.example",
            "--worker-token",
            "secret-worker-token",
        ];
        let w = warn(&client, "serve");
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].starts_with("MAGNETAR_WORKER_SERVER is a crawl-worker setting"));
        assert!(w[1].starts_with("MAGNETAR_WORKER_TOKEN is a crawl-worker setting"));
        assert!(
            w.iter()
                .all(|m| !m.contains("secret") && !m.contains("main.example"))
        );
        assert!(warn(&client, "worker").is_empty());
        assert!(warn(&client, "migrate").is_empty(), "serve only");

        // The server's token list on `worker`.
        let list = ["--worker-tokens", "w1:secret-list-token"];
        let w = warn(&list, "worker");
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].starts_with("MAGNETAR_WORKER_TOKENS is the main server's list"));
        assert!(!w[0].contains("secret"));
        assert!(warn(&list, "serve").is_empty());

        // Everything at once on `serve`: one line per setting.
        let mut all = vec!["--dht", "polite", "--probe", "true"];
        all.extend(client);
        assert_eq!(warn(&all, "serve").len(), 4);
    }

    #[test]
    fn crawl_interval_modes() {
        let at = |secs: &str| {
            Cli::try_parse_from(["magnetar-server", "--crawl-interval-secs", secs, "serve"])
                .unwrap()
                .config
                .crawl_interval()
        };
        let default = Cli::try_parse_from(["magnetar-server", "serve"]).unwrap();
        assert_eq!(
            default.config.crawl_interval(),
            Some(Duration::from_secs(900))
        );
        assert_eq!(at("0"), None);
        assert_eq!(at("5"), Some(MIN_CRAWL_INTERVAL));
        assert_eq!(at("3600"), Some(Duration::from_secs(3600)));
    }

    /// Every optional setting that refuses a blank is on the list, or is a path.
    #[test]
    fn a_blank_number_is_unset() {
        let refuses = |id: &str| {
            let blank = format!("--{}=", id.replace('_', "-"));
            Cli::try_parse_from(["magnetar-server", &blank, "worker"]).is_err()
        };
        let optional: Vec<String> = (Cli::command().get_arguments())
            .filter(|a| a.get_env().is_some() && a.get_default_values().is_empty())
            .map(|a| a.get_id().to_string())
            .collect();
        for id in &optional {
            let path = id.ends_with("_dir") || id.ends_with("_file");
            let listed = BLANK_IS_UNSET.contains(&id.as_str());
            assert!(!(listed && path), "{id}");
            assert!(path || listed == refuses(id), "{id}");
        }
        assert!(
            BLANK_IS_UNSET
                .iter()
                .all(|id| optional.iter().any(|o| o == id))
        );

        let kept = |value: &'static str| {
            let cmd = unset_blanks(Cli::command(), |_| Some(value.into()));
            cmd.get_arguments()
                .filter(|a| a.get_env().is_some())
                .count()
        };
        assert_eq!(kept("7") - kept(" "), BLANK_IS_UNSET.len());
    }

    /// Every setting is passed on by a compose file and explained in `.env.example`, and neither
    /// has one that is gone.
    #[test]
    fn every_setting_is_in_the_compose_files() {
        let read = |file: &str| {
            let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
            std::fs::read_to_string(format!("{root}/{file}")).unwrap()
        };
        let compose = read("compose.yml") + &read("docker/compose.worker.yml");
        let example = read(".env.example");
        // `NAME: value` and `#NAME=value`, not a mention in a sentence.
        let keys = |text: &str, end: char| -> BTreeSet<String> {
            text.lines()
                .filter_map(|l| l.trim_start().trim_start_matches('#').split_once(end))
                .map(|(name, _)| name.to_string())
                .filter(|n| n.starts_with("MAGNETAR_") && !n.contains(' '))
                .collect()
        };
        let (passed, explained) = (keys(&compose, ':'), keys(&example, '='));
        let cmd = Cli::command();
        let settings: BTreeSet<String> = std::iter::once(&cmd)
            .chain(cmd.get_subcommands())
            .flat_map(clap::Command::get_arguments)
            .filter_map(|a| Some(a.get_env()?.to_str()?.to_string()))
            .filter(|n| n.starts_with("MAGNETAR_"))
            .collect();
        assert!(settings.len() > 90, "{settings:?}");
        let less = |a: &BTreeSet<String>, b| a.difference(b).cloned().collect::<Vec<_>>();
        assert_eq!(less(&settings, &passed), [""; 0], "in no compose file");
        assert_eq!(less(&settings, &explained), [""; 0], "not in .env.example");
        assert_eq!(less(&passed, &settings), [""; 0], "passed on, but gone");
        // The others in .env.example fill in the compose files themselves.
        let mut unknown = less(&explained, &settings);
        unknown.retain(|n| !compose.contains(&format!("${{{n}")));
        assert_eq!(unknown, [""; 0], "explained, but gone");
    }
}
