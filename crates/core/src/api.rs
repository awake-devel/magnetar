//! HTTP API DTOs + client (ARCHITECTURE.md §6). Owner: trust-sync agent (DTOs are contracts).

use reqwest::Method;
use serde::{Deserialize, Serialize};

use crate::model::*;
use crate::query::{SearchPage, SearchQuery};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Health {
    pub status: String,
    pub version: String,
    pub db: bool,
    /// What this server supports beyond the base API (`features::*`); older servers send none,
    /// so a client hides what needs them.
    #[serde(default)]
    pub features: Vec<String>,
}

/// `Health::features` values.
pub mod features {
    /// The release/media filters of `SearchQuery` (languages, resolutions, …, genres,
    /// min_rating, years) and `Sort::Rating` (D44).
    pub const FILTERS: &str = "filters";
    /// `POST /api/v1/facets` (several disjunctive facets at once, D44). Still 503 while the
    /// search index builds.
    pub const FACET_SET: &str = "facet_set";
    /// `GET|POST /api/v1/media/{id}/releases` (D44).
    pub const MEDIA_RELEASES: &str = "media_releases";
    /// `GET /api/v1/torrents/{infohash}/liveness-history` (D45).
    pub const LIVENESS_HISTORY: &str = "liveness_history";
    /// `/api/v1/stats/breakdown`, `/stats/timeseries`, `/stats/health` (D47). Breakdowns are
    /// still 503 while the search index builds.
    pub const STATS: &str = "stats";
    /// `/api/v1/graphs/{wot,relays,media/{id},swarm/{infohash}}` (D47).
    pub const GRAPHS: &str = "graphs";
    /// `SearchQuery.include_adult` (D52): adult documents are left out unless it is set or
    /// `porn` is selected. Older servers ignore it; the app then drops `porn` hits itself.
    pub const ADULT_FILTER: &str = "adult_filter";
    /// `SearchQuery.origins`, `TorrentSummary.origin`, `TorrentDetail.dht` and the `origin`
    /// facet / breakdown (D51): results carry their source (Nostr, DHT or both).
    pub const ORIGIN: &str = "origin";
    /// The DHT crawler runs on this server (`MAGNETAR_DHT` ≠ off): DHT results can appear and
    /// `StatsHealth.dht` / `StatsResponse.dht` are filled. Not in `ALL` (it depends on the
    /// configuration).
    pub const DHT: &str = "dht";
    /// `GET /api/v1/saved-searches/poll` (new hits since a client-held watermark) and
    /// `GET|PUT /api/v1/saved-searches/{id}` (D77): saved searches and their notifications
    /// from a thin client.
    pub const SAVED_SEARCH_POLL: &str = "saved_search_poll";
    /// The empty query hides DHT-only torrents no seed check found peers for (D76).
    pub const BROWSE_CHECKED_DHT: &str = "browse_checked_dht";
    /// Crawl workers can connect (`MAGNETAR_WORKER_TOKENS` set; D96) and `StatsResponse.workers`
    /// lists them. Not in `ALL` (it depends on the configuration).
    pub const WORKERS: &str = "workers";
    /// `GET /api/v1/stats/sources`: DHT routes, relay sources, machines (D102).
    pub const CRAWL_SOURCES: &str = "crawl_sources";
    /// `GET /api/v1/stats/map` (D103): counts by country and network. Listed even when the geo
    /// database is off; `CrawlMap.available` says whether counting runs.
    pub const CRAWL_MAP: &str = "crawl_map";
    /// The header-probe filters of `SearchQuery` (`probe_languages`, `probe_subtitles`,
    /// `probe_resolutions`, `probe_video_codecs`, `probe_hdr`, `probe_audio`) and the
    /// `probe_*` facets (D122). Facets still 503 while the search index builds.
    pub const PROBE_FILTERS: &str = "probe_filters";
    /// The track-kind filters of `SearchQuery` (`probe_sub_kinds`, `probe_audio_kinds`,
    /// `probe_sub_formats`), the `probe_sub_kind` / `probe_audio_kind` / `probe_sub_format`
    /// facets, and `kinds` on the probe tracks of `TorrentDetail` (D123–D125). A language with a
    /// kind of the same family matches one track having both.
    pub const PROBE_KINDS: &str = "probe_kinds";
    /// Track corrections (D128–D130, docs/API.md "Track corrections"):
    /// `POST /api/v1/torrents/{infohash}/probe/corrections`, `DELETE …/corrections/{id}`,
    /// `pos` / `fix` on the probe tracks, `ProbeFileInfo.dht_index`, `ProbeInfo.unplaced`
    /// and `StatsResponse.probe_corrections`. Probe filters and facets count corrected values.
    pub const PROBE_CORRECTIONS: &str = "probe_corrections";
    /// File kinds (D137–D139): `SearchQuery.probe_file_kinds`, the `probe_file_kind` facet
    /// (groups and labels of every probed file), `FacetsRequest.sizes`,
    /// `GET /api/v1/probe/file-kinds` (the label catalogue) and the `file_group` / `file_kind`
    /// breakdowns with `BreakdownRequest.file_group`.
    pub const PROBE_FILE_KINDS: &str = "probe_file_kinds";
    pub const ALL: &[&str] = &[
        FILTERS,
        FACET_SET,
        MEDIA_RELEASES,
        LIVENESS_HISTORY,
        STATS,
        GRAPHS,
        ADULT_FILTER,
        ORIGIN,
        SAVED_SEARCH_POLL,
        BROWSE_CHECKED_DHT,
        CRAWL_SOURCES,
        CRAWL_MAP,
        PROBE_FILTERS,
        PROBE_KINDS,
        PROBE_CORRECTIONS,
        PROBE_FILE_KINDS,
    ];
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ApiErrorBody {
    pub error: String,
    pub message: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct BatchRequest {
    pub events: Vec<RawEvent>,
}
pub const MAX_BATCH: usize = 500;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BatchResult {
    pub id: Hex32,
    pub accepted: bool,
    pub duplicate: bool,
    pub message: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct BatchResponse {
    pub results: Vec<BatchResult>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CrawlerStatus {
    pub running: bool,
    /// Unix time the last pass ended.
    pub last_run: Option<i64>,
    pub last_report: Option<crate::crawler::CrawlReport>,
    /// Passes finished (ok or failed) since the server started.
    #[serde(default)]
    pub passes: u64,
    /// Error of the last pass, None if it succeeded.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Unix time the next pass is due, while the loop is pausing.
    #[serde(default)]
    pub next_run: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct StatsResponse {
    #[serde(flatten)]
    pub store: StoreStats,
    pub crawler: CrawlerStatus,
    /// The server's search index (D43); None from older servers or when it is disabled.
    #[serde(default)]
    pub search_index: Option<SearchIndexStatus>,
    /// The seed-check backlog (D45); None from older servers.
    #[serde(default)]
    pub liveness: Option<LivenessStats>,
    /// The DHT crawler (D58); None when it is off or the server is older.
    #[serde(default)]
    pub dht: Option<DhtStats>,
    /// Crawl workers (D96–D100, docs/WORKERS.md): one entry per configured worker token,
    /// empty when the server has none (or is older).
    #[serde(default)]
    pub workers: Vec<WorkerStats>,
    /// Header-probe backfill progress (D118); None when the server has no workers (or is
    /// older). Computed at most once a minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_backfill: Option<ProbeBackfillStats>,
    /// Detector accuracy from the user's track corrections (D130, docs/PROBES.md §12): Some
    /// on every server with `probe_corrections`, zero counts included. Older servers send none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_corrections: Option<ProbeCorrectionStats>,
}

/// Track corrections by the user against what VLC shows (D130): how often the detector was
/// right. Every count reads the detection as it was when the user corrected the track (the
/// stored snapshot), not the current one.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeCorrectionStats {
    /// Corrections of detected tracks (checks, overrides and removals).
    pub tracks: u64,
    /// Detected tracks the user found right ("matches VLC").
    pub checked: u64,
    /// Detected tracks with at least one value overridden.
    pub corrected: u64,
    /// Detected tracks VLC does not list.
    pub removed: u64,
    /// Tracks the probe missed, added by the user.
    pub added: u64,
    pub languages: ProbeLangAccuracy,
    /// Detected tracks whose name the user changed.
    pub names_changed: u64,
    /// Per detected kind and where it came from (`name`: the track-name classifier, `flags`:
    /// container or bitstream flags): sorted by wrong, then checked (descending).
    pub kinds: Vec<ProbeKindAccuracy>,
    /// Kinds the user added that the probe did not detect, most first.
    pub missed: Vec<ProbeKindMissed>,
    /// Unix time these counts were taken.
    pub at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeLangAccuracy {
    /// Detected tracks (not removed) that had a language.
    pub checked: u64,
    /// Of those, the ones whose language the user changed.
    pub wrong: u64,
    /// Detected tracks without a language that the user gave one.
    pub filled: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeKindAccuracy {
    /// `audio` or `sub`.
    pub track: String,
    pub kind: String,
    /// `name` or `flags`.
    pub source: String,
    pub checked: u64,
    pub wrong: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeKindMissed {
    pub track: String,
    pub kind: String,
    pub count: u64,
}

/// `POST /api/v1/torrents/{infohash}/probe/corrections` (D130, docs/API.md "Track
/// corrections"): all items or none.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeCorrectionRequest {
    /// `android`, …; 1–32 printable bytes, default `api`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// 1–96.
    pub items: Vec<ProbeCorrectionItem>,
}

/// One track correction. With `pos`: a detected track (check, override or removal); without
/// `pos` and `id`: a track the probe missed; with `id`: an edit of such an added track.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeCorrectionItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    /// `ProbeFileInfo::dht_index`.
    pub file: u32,
    /// `audio` or `sub`.
    pub track: String,
    /// 0-based position in the file's detected list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pos: Option<u16>,
    /// Which of `lang`, `kinds`, `name` the item overrides; a field not listed is ignored, a
    /// listed one absent means "none". Empty (and not `removed`): "matches VLC".
    pub set: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// "This track doesn't exist" (a detected track only, with no other field).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
}

/// The server's header-probe backfill queue (D118, docs/PROBES.md §10). The queue holds the best
/// of the catalogue only (about 200,000 torrents at most): its counts do not say how much of the
/// catalogue is left to probe.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeBackfillStats {
    /// In the queue: never tried or to probe again, leased to a worker now, waiting for a retry
    /// (backoff).
    pub waiting: u64,
    pub leased: u64,
    pub retrying: u64,
    /// `waiting + leased + retrying`: what the queue holds to try.
    pub remaining: u64,
    /// Closed for good, by outcome (`blocked`, `gone`, `worker_blocked`, `no_peers` after the
    /// last attempt, ...; `adult` and `private` rows were reopened by D119).
    pub closed: Vec<(String, u64)>,
    /// Torrents with a stored probe (backfill or new finds).
    pub probed: u64,
    /// The queue is being filled now; unix time the last fill pass ended.
    pub filling: bool,
    pub filled_at: Option<i64>,
    /// Unix time these counts were taken.
    pub at: i64,
}

/// One crawl worker as the server sees it (D99). Rates are over the last ~10 minutes and are
/// counted by the server from what it accepted; `dht`, memory and uptime are what the
/// worker's last heartbeat said.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorkerStats {
    /// The name its token was configured with (`MAGNETAR_WORKER_TOKENS`).
    pub name: String,
    /// Heard from in the last 2 minutes.
    pub connected: bool,
    pub version: Option<String>,
    pub arch: Option<String>,
    /// Unix times of its first and last request since the server started.
    pub first_seen: Option<i64>,
    pub last_seen: Option<i64>,
    pub uptime_secs: Option<u64>,
    /// Seed-check leases it holds now (unexpired).
    pub leases_held: u64,
    pub liveness_results_total: u64,
    pub liveness_results_per_min: f64,
    /// Infohashes it asked about (triage) and was told to fetch.
    pub triaged_total: u64,
    pub queued_total: u64,
    /// Info dicts it uploaded that the server verified, and how many of those became new rows.
    pub metadata_total: u64,
    pub metadata_per_min: f64,
    pub stored_total: u64,
    /// Torrents its own blocklist stopped (reported by hash only).
    pub blocked_total: u64,
    /// Uploads the server refused (hash mismatch, too large, malformed).
    pub rejected_total: u64,
    /// Probe backfill (D118): hashes leased to it, of those with a probe stored, and answered
    /// without one (no peers, failed fetch, probe that did not land), since the server started.
    pub backfill_leased_total: u64,
    pub backfill_probed_total: u64,
    pub backfill_unprobed_total: u64,
    pub rss_mb: Option<f64>,
    pub mem_available_mb: Option<f64>,
    /// Slowed down or paused for memory, connection-tracking or packet-loss pressure.
    pub pressure: bool,
    pub dht: Option<WorkerDhtState>,
    /// What it costs its router. None from older workers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net: Option<WorkerNetState>,
}

/// What one process costs its home router ([`crate::netledger`]). Counts only: no address.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NetLedgerState {
    /// Distinct public destination IPs in the last 300 s (a sketch: standard error 1.6 %).
    pub dests_300s: u64,
    /// New flows (TCP attempts, new UDP address pairs) per second over the last minute.
    pub flows_per_sec: f64,
    /// Router entries estimated to be held now; the sum of the five below.
    pub entries: u64,
    /// Connection attempts nobody answered (an entry lasts 120 s).
    pub tcp_unanswered: u64,
    /// Connecting or connected now.
    pub tcp_open: u64,
    /// Closed in the last 120 s.
    pub tcp_closed: u64,
    /// UDP flows used once (30 s), and used again (180 s).
    pub udp: u64,
    pub udp_reused: u64,
    /// Since the start, by sender (`dht`, `dht_reply`, `walk`, `metadata`, `probe`, `tracker`,
    /// `other`): datagrams and TCP attempts sent, and new flows among them.
    pub sent: Vec<(String, u64)>,
    pub flows: Vec<(String, u64)>,
}

/// The limits of the line and what counts against them ([`crate::linebudget`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NetLineState {
    /// Distinct public destinations in the last 300 s (exact) and the most there may be.
    pub dests: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_dests: Option<u64>,
    /// Router entries estimated to be held now, and the most there may be.
    pub entries: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_entries: Option<u64>,
    /// Units of work since the start that got their room, and that did not (they were not
    /// attempted), by kind: `sample`, `lookup`, `walk`, `probe`, `reply`, `source`, `fetch`.
    pub admitted: Vec<(String, u64)>,
    pub refused: Vec<(String, u64)>,
    /// Destinations contacted without asking first: a bug when not 0.
    pub unpaid: u64,
}

/// A worker's load on its line, and the backstop that pauses it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorkerNetState {
    pub ledger: NetLedgerState,
    /// The line's limits (`MAGNETAR_LINE`). None = none (a direct line, or an older worker).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<NetLineState>,
    /// `nf_conntrack_count` and `_max` where the worker runs (its container's own table in
    /// Docker bridge mode), every program's flows included. None when not readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conntrack: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conntrack_max: Option<u64>,
    /// The count that pauses crawling (`MAGNETAR_CONNTRACK_CEILING`). None = off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conntrack_ceiling: Option<u64>,
    /// Share of the DNS health probe's queries lost over the last 2 min. None = off, or no
    /// resolver ever answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dns_loss: Option<f64>,
    /// Why new work is paused now: `conntrack`, `dns_loss`, or, not counted in `pauses`,
    /// `dns_baseline` (the worker's first minute) and `restart` (until the addresses of its last
    /// run have left the router's window).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
    /// Pauses since the start, and their total length.
    pub pauses: u64,
    pub paused_secs: u64,
}

/// `get_peers` to the node that named the hash, before any lookup, since the worker started.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WorkerSourceState {
    pub sent: u64,
    /// Not sent: our own limit of 1 query/s per IP refused it.
    pub limited: u64,
    pub answered: u64,
    /// Answers with a usable peer.
    pub with_peers: u64,
}

/// How a worker found peers for its hashes, since it started. `with_peers` is what the two methods
/// can be compared by, against the destinations and flows of [`NetLedgerState`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WorkerCollectState {
    /// `source` or `lookup` (`MAGNETAR_DHT_COLLECT`).
    pub method: String,
    pub with_peers: u64,
    /// Of those, with peers of the node that named the hash.
    pub from_source: u64,
    /// Of those, all the peers failed: the hash waits for a lookup, and counts nowhere twice.
    pub source_failed: u64,
    /// Lookups run, with peers or not.
    pub looked_up: u64,
    /// Asked everybody it was going to, found nobody.
    pub no_peers: u64,
    /// By source: turns given to a source node, and those that ended because it was silent,
    /// refused, or took too long.
    pub sources: u64,
    pub sources_given_up: u64,
    /// By source: hashes waiting for a lookup now, and those given up without one.
    pub lookups_waiting: u64,
    pub lookups_skipped: u64,
    /// New hashes the server refused over its hourly cap for this worker: lost, and what it cost to
    /// find them. Sampling pauses then.
    pub capped: u64,
}

/// TCP connection attempts to peers and how they ended.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ConnectStats {
    /// SYNs sent (attempts still waiting for their turn are not in it).
    pub attempts: u64,
    pub connected: u64,
    pub timed_out: u64,
    pub refused: u64,
    /// Any other error (unreachable, …).
    pub failed: u64,
    /// Given up by us before an outcome.
    pub cancelled: u64,
}

/// A worker's DHT crawler, from its heartbeat (D99).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorkerDhtState {
    pub mode: String,
    pub nodes: u32,
    pub ports: Vec<u16>,
    /// KRPC queries per second and answered share over the last minute.
    pub qps: f64,
    pub answered_share: f64,
    /// Rate brake on (answered share or router health probe).
    pub brake_active: bool,
    /// Times the router health probe braked since the worker started.
    pub health_brakes: u64,
    pub sampling_paused: bool,
    pub routing_nodes: u64,
    pub pool: u64,
    pub queue: u64,
    pub unique_per_min: f64,
    pub metadata_per_min: f64,
    /// Results waiting for upload.
    pub upload_backlog: u64,
    pub external_ip_known: bool,
    /// Header probes (D117), when the worker runs them. Older workers send none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<WorkerProbeState>,
    /// `MAGNETAR_DHT_DISCOVER` (D118): false = no new finds (no sampling, no triage), the DHT
    /// node only serves peer lookups. None from older workers (they always discover).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discover: Option<bool>,
    /// Header-probe backfill (D118, `MAGNETAR_PROBE_BACKFILL`), when on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfill: Option<WorkerBackfillState>,
    /// The nodes that named a hash, asked for its peers. None from older workers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<WorkerSourceState>,
    /// Connection attempts of the metadata fetches (the probes' are in `probe`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connects: Option<ConnectStats>,
    /// How peers were found. None from older workers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collect: Option<WorkerCollectState>,
}

/// A worker's probe-backfill counters since it started (D118): leased hashes and what became of
/// them on the worker. Counts only.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorkerBackfillState {
    /// Hashes leased, and given back unworked (stop).
    pub leased: u64,
    pub released: u64,
    /// Leased hashes in the worker now (queued, looking for peers, fetching or probing).
    pub outstanding: u64,
    /// No peer found in the DHT, fetch failed, dict fetched (verified).
    pub no_peers: u64,
    pub failed: u64,
    pub fetched: u64,
    /// Dicts sent with a probe report, and without one (probe skipped, choked, nothing found).
    pub probed: u64,
    pub unprobed: u64,
    /// Lease requests that failed (network, server).
    pub lease_errors: u64,
}

/// A worker's header-probe counters since it started (D117). Counts only: never an address,
/// a hash or a name.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorkerProbeState {
    /// `MAGNETAR_PROBE_UPLOAD` is on (the worker shares verified pieces).
    pub upload: bool,
    pub started: u64,
    pub ok: u64,
    pub partial: u64,
    pub choked: u64,
    pub no_pieces: u64,
    pub failed: u64,
    /// Probes not started, by reason (`rate`, `busy`, `blocklist`, `brake`, ...; `adult` from
    /// workers older than D119).
    pub skipped: Vec<(String, u64)>,
    /// Piece payload received and served.
    pub bytes_in: u64,
    pub uploaded: u64,
    pub files: u64,
    pub verified_files: u64,
    pub surprises: u64,
    /// Connections to further peers, all probes (the hand-off connection is the fetch's);
    /// `attempts / started` is the cost per probe. None from older workers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connects: Option<ConnectStats>,
}

/// The DHT crawler on the server (D58, docs/DHT.md §10). Rates are over the last ~10 minutes
/// of the running crawler; `*_total` counts come from the database. The external address is
/// reported as a class only, never the address itself.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DhtStats {
    /// "polite" | "aggressive".
    pub mode: String,
    /// False while it waits to restart after an error (`last_error`).
    pub running: bool,
    pub uptime_secs: u64,
    pub virtual_nodes: u32,
    pub ports: Vec<u16>,
    /// "public" | "private" | "cgnat" | "unknown" (BEP 42 vote or UPnP).
    pub external_ip: String,
    /// Contacts in the routing tables (all virtual nodes) and in the crawl pool.
    pub routing_nodes: u64,
    pub pool_nodes: u64,
    /// Pool nodes known to answer `sample_infohashes` (BEP 51).
    pub pool_bep51: u64,
    pub queries_per_sec: f64,
    /// Share of our queries that got an answer.
    pub answered_share: f64,
    /// The adaptive brake (D54/D66) halves the rates.
    pub brake: bool,
    /// Queries other nodes sent us per minute (aggressive: reachability shows here).
    pub incoming_per_min: f64,
    /// Discovery: new unique infohashes per minute, and since the start.
    pub hashes_per_min: f64,
    pub hashes_seen: u64,
    /// Hashes waiting for peer collection (in memory), by lane: announce, sample, retry.
    pub queue_len: u64,
    pub queue_lanes: Vec<u64>,
    /// Sampling paused by backpressure (D62).
    pub sampling_paused: bool,
    /// Metadata (BEP 9) verified per minute, and success share of finished fetches.
    pub metadata_per_min: f64,
    pub fetch_success_rate: f64,
    /// Since the start: verified, failed, stored, blocked (D53, counted only).
    pub fetch_ok: u64,
    pub fetch_failed: u64,
    pub stored: u64,
    pub blocked: u64,
    /// Database totals: DHT torrents stored, of which adult (D52), hashes blocked (any
    /// origin), hashes waiting in `dht_seen` (queued) and given up / failed.
    pub stored_total: u64,
    pub adult_total: u64,
    pub blocked_total: u64,
    pub seen_queued: u64,
    pub seen_failed: u64,
    pub upnp: Option<UpnpStatus>,
    pub last_error: Option<String>,
    // --- D93 (all serde default: older servers leave them 0) ---
    /// Since the start: hashes given to peer collection, how many got peers from the node
    /// that sampled them, how many needed an iterative lookup, and fetches handed a peer that
    /// announced the hash to us.
    pub collected: u64,
    pub from_source: u64,
    pub looked_up: u64,
    pub announce_fetches: u64,
    /// Announces that reached a hash already seen (seen filter) and upgraded it to the
    /// announce lane, or gave their peer to a collection in flight.
    pub announce_upgraded: u64,
    /// Incoming queries since the start, per type.
    pub incoming_ping: u64,
    pub incoming_find_node: u64,
    pub incoming_get_peers: u64,
    pub incoming_announce_peer: u64,
    pub incoming_sample_infohashes: u64,
    pub incoming_unknown: u64,
    /// Peer attempts skipped by the fake-peer reputation since the start, and peers skipped
    /// right now or carrying strikes.
    pub fake_peers_skipped: u64,
    pub fake_peers_banned: u64,
    pub fake_peers_tracked: u64,
    /// `get_peers` lookups over the rate window: mean wall time and queries per lookup, and
    /// the share of their queries that went slow (no answer within the lookup timeout).
    pub lookup_mean_ms: f64,
    pub queries_per_lookup: f64,
    pub lookup_slow_share: f64,
    /// Answer share over the rate window by how long the queried node has been in the crawl
    /// pool (< 5 min, older, not in it) and for pool nodes asked again after answering a
    /// sample: old/repeat falling while young holds points at nodes rate-limiting us.
    pub answered_share_young: f64,
    pub answered_share_old: f64,
    pub answered_share_unpooled: f64,
    pub answered_share_repeat: f64,
    // --- D95 (serde default) ---
    /// Over the rate window: share of `get_peers` lookup queries answered, share of lookup
    /// seeds that had answered within 15 minutes, and `get_peers` queries sent (sampling node
    /// and lookups) per torrent stored.
    pub lookup_answered_share: f64,
    pub lookup_seeds_fresh_share: f64,
    pub queries_per_stored: f64,
    /// Since the start: pool nodes dropped for never answering two queries, and lookup
    /// candidates skipped for that reason.
    pub pool_dropped_dead: u64,
    pub lookup_dead_skipped: u64,
}

/// Router port mappings for the crawler (D57, D72).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpnpStatus {
    /// "off" | "searching" | "mapped" | "partial" | "failed".
    pub state: String,
    /// The gateway's LAN address that answered (`host:port` of its description).
    pub gateway: Option<String>,
    pub mappings: Vec<UpnpMapping>,
    /// Unix time of the last successful (re)mapping.
    pub renewed_at: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpnpMapping {
    /// "udp" | "tcp".
    pub protocol: String,
    pub port: u16,
    /// 0 = permanent (the router refused a lease).
    pub lease_secs: u32,
}

/// Seed checks (liveness) on the server (D45). The totals are counted once an hour.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LivenessStats {
    /// The server makes seed checks of its own. False with `MAGNETAR_LIVENESS_LOCAL=false` or the
    /// database setting `liveness.enabled` = false: workers and checks asked for go on.
    pub enabled: bool,
    pub torrents: u64,
    pub never_checked: u64,
    /// Due now (never checked included).
    pub due_now: u64,
    /// Checks (answered or not, the workers' too) in the last 24 h / the last hour. A torrent
    /// checked twice counts twice.
    pub checked_24h: u64,
    pub checks_per_hour: u64,
    /// Last answer: someone seeds (or did when the metadata was fetched) / nobody seeds / there
    /// never was one.
    pub alive: u64,
    pub dead: u64,
    pub unknown: u64,
    /// Trackers the checker knows, of which backing off after failures; DHT nodes cached.
    pub trackers: u64,
    pub trackers_backed_off: u64,
    pub dht_nodes: u64,
    pub last_batch: Option<crate::liveness::BatchReport>,
    /// Unix time the last batch ended.
    pub last_batch_at: Option<i64>,
}

/// One history point: what a check found (D45). None = that source did not answer.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LivenessPoint {
    pub at: i64,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    /// DHT estimate (BEP 33), when the DHT was asked.
    #[serde(default)]
    pub peers_est: Option<u32>,
}

/// `GET /api/v1/torrents/{infohash}/liveness-history` (D45): oldest point first. There
/// is at most one point a day, and only when the count moved; the last answer is always the last
/// point. A chart should hold each value until the next point (step line).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LivenessHistory {
    pub infohash: Hex20,
    pub points: Vec<LivenessPoint>,
    /// How far back the server keeps points.
    pub keep_days: u32,
}

/// State of the server's Tantivy search index (D43).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SearchIndexStatus {
    /// "ready" | "building" (a new index; an old one may answer meanwhile) | "error" (the
    /// build stopped, see `error`; it is tried again).
    pub state: String,
    /// What searches cover: "all", or "part" during a first build (newest torrents first) and
    /// for an old index that misses changes. Empty from older servers.
    pub coverage: String,
    /// Why a new index is needed.
    pub reason: Option<String>,
    /// Documents (infohashes) searchable now.
    pub docs: u64,
    /// Progress of the build, infohashes done of total.
    pub build_done: u64,
    pub build_total: u64,
    /// Seconds the last full build took.
    pub build_secs: Option<u64>,
    /// Unix time of the last index commit.
    pub last_commit: Option<i64>,
    /// Changes queued for the index, and the age in seconds of the oldest one.
    pub pending: u64,
    pub lag_secs: Option<i64>,
    pub bytes: u64,
    pub error: Option<String>,
}

/// One value of a facet and how many results have it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FacetCount {
    pub value: String,
    pub count: u64,
}

/// `GET /api/v1/facets?field=…` (D43): value counts over the results of the search parameters.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FacetsResponse {
    pub field: String,
    /// Results the counts are taken over.
    pub total: u64,
    /// Most frequent first (ties by value).
    pub counts: Vec<FacetCount>,
}

/// `POST /api/v1/facets` body (D44): counts of several facets over one search.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FacetsRequest {
    pub query: SearchQuery,
    /// Facet names (`category`, `language`, `resolution`, …; docs/FILTERS.md).
    pub fields: Vec<String>,
    /// Values per facet, default 20, at most 200.
    pub size: u32,
    /// Per-field override of `size` (D137, `features::PROBE_FILE_KINDS`), for example
    /// `{"probe_file_kind": 400}`; at most 512 for `probe_file_kind`, 200 for the others.
    /// Older servers ignore it.
    pub sizes: std::collections::BTreeMap<String, u32>,
}

/// `GET /api/v1/probe/file-kinds` (D137): every content label a header probe can give, by
/// group, from sniff's registry. The same for the life of a server version (cache it keyed by
/// `Health::version`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FileKindCatalogue {
    pub groups: Vec<FileKindGroup>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FileKindGroup {
    /// `video`, `exe`, … (a value of the `probe_file_kind` facet without a dot).
    pub id: String,
    pub name: String,
    /// In registry order.
    pub labels: Vec<FileKindLabel>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FileKindLabel {
    /// `video.mkv`, `exe.pe.dotnet`, …
    pub id: String,
    pub name: String,
    pub extensions: Vec<String>,
}

/// Counts of several facets. Each facet's counts apply every filter of the query except its
/// own (so the other values of a filtered field still show what they would give).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FacetSet {
    /// Results of the query with every filter.
    pub total: u64,
    pub facets: Vec<FacetsResponse>,
}

/// `GET /api/v1/saved-searches/poll` (D77): what the server's saved searches found since the
/// client's watermark. Stateless on the server: the client keeps `watermark` and sends it back
/// as `since`, so several clients and the server's own ntfy notifier never take each other's
/// new hits.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SavedSearchPoll {
    /// Send this as `since` on the next poll: the newest `created_at` seen (or `since`), or
    /// the server's clock when `since` was not given.
    pub watermark: i64,
    /// One entry per polled search with at least one new hit, in id order.
    pub results: Vec<SavedSearchHits>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SavedSearchHits {
    pub search: SavedSearch,
    /// Newest first, at most `query::MAX_LIMIT`.
    pub hits: Vec<TorrentSummary>,
    /// More new hits than returned.
    #[serde(default)]
    pub truncated: bool,
}

/// Releases of one movie/series (`GET /api/v1/media/{id}/releases`, D44), grouped by
/// season/episode, then resolution, then language.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct MediaReleases {
    #[serde(default)]
    pub media: Option<MediaInfo>,
    /// Releases found (all of them, also beyond `MAX_RELEASES`).
    pub total: u64,
    /// More than `MAX_RELEASES` releases: the least seeded were left out.
    #[serde(default)]
    pub truncated: bool,
    pub groups: Vec<crate::release::ReleaseGroup>,
}

/// `POST /api/v1/stats/breakdown` body (D47): top values of several fields over one search.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BreakdownRequest {
    /// The current filters (cross-filtering): each field is counted with every filter but its
    /// own, like the facets of D44.
    pub query: SearchQuery,
    /// `language`, `resolution`, `source`, `codec`, `hdr`, `audio`, `category`, `subcategory`,
    /// `genre`, `year`, `media_kind`, … (docs/STATS.md).
    pub fields: Vec<String>,
    /// Values shown per field, default 10, at most 50; the rest is summed into `other`.
    pub top: u32,
    /// The group the `file_kind` breakdown is limited to (D139, `video` → `video.*` labels);
    /// `[a-z0-9_]{1,32}`. None = every label. Older servers ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_group: Option<String>,
}

/// Top values of one field and what is left.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Breakdown {
    pub field: String,
    /// Results counted for this field (every filter but its own).
    pub total: u64,
    /// Most frequent first. Multi-valued fields (languages, HDR, audio, genres) count a result
    /// once per value, so the counts can add up to more than `total`.
    pub counts: Vec<FacetCount>,
    /// Sum of the counts of the values after the top ones, and how many such values there are.
    pub other: u64,
    pub other_values: u64,
    /// Results without any value for this field (unknown language, no media link, …).
    pub missing: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BreakdownSet {
    /// Results of the query with every filter.
    pub total: u64,
    pub breakdowns: Vec<Breakdown>,
    /// Unix time the counts were taken (answers are cached for a minute or two).
    pub computed_at: i64,
}

/// One bucket of a time series: its start (unix time) and value.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TimeseriesPoint {
    pub at: i64,
    pub value: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Timeseries {
    pub metric: String,
    /// "counter" (events per bucket, empty buckets are 0) | "gauge" (last sample of the
    /// bucket; buckets without a sample are left out).
    pub kind: String,
    /// "hour" | "day": a metric kept per day only (`torrents_published`) says "day" even when
    /// hours were asked for.
    pub bucket: String,
    /// Oldest first.
    pub points: Vec<TimeseriesPoint>,
}

/// `GET /api/v1/stats/timeseries?metric=…&bucket=hour|day&since=…` (D47).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TimeseriesSet {
    pub since: i64,
    pub until: i64,
    pub series: Vec<Timeseries>,
}

/// Relays the server crawls, by state.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RelayHealth {
    pub total: u64,
    pub enabled: u64,
    /// Answered in the last 24 h.
    pub ok_24h: u64,
    /// Failing now (backing off).
    pub failing: u64,
    /// Ever delivered a torrent.
    pub productive: u64,
}

/// `GET /api/v1/stats/health` (D47): how complete and how fresh the index is.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StatsHealth {
    pub torrents: u64,
    /// Seed checks: alive / dead / unknown and the backlog (D45).
    pub liveness: Option<LivenessStats>,
    /// Index backlog (`pending`, `lag_secs`) and state (D43).
    pub search_index: Option<SearchIndexStatus>,
    pub relays: RelayHealth,
    pub crawler: CrawlerStatus,
    /// Infohashes linked to a movie/series/anime (D40/D41), shown or not.
    pub media_linked: u64,
    /// Infohashes whose release attributes (D44) are still to be parsed.
    pub attrs_missing: u64,
    pub computed_at: i64,
    /// The DHT crawler (D58); None when it is off.
    pub dht: Option<DhtStats>,
}

/// A node of a network graph (D47). What `id` is depends on `kind`: a pubkey (hex) for
/// `root`/`follow`/`publisher`, a URL for `relay`/`tracker`, an infohash for
/// `torrent`/`release`, a media id for `media`, the facet value for `quality`/`language`/
/// `group`/`season` (docs/STATS.md), `dht` for the DHT.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GraphNode {
    pub id: String,
    pub kind: String,
    pub label: String,
    /// Size: torrents, seeders, publishers… (≥ 0; the app scales it).
    pub weight: f64,
    /// Trust score of a publisher (0–100), when known.
    pub score: Option<u8>,
    /// Lines shown when the node is tapped ("followed by you", "+25 first seen 400 days ago").
    pub detail: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GraphEdge {
    /// Indexes into `Graph::nodes`.
    pub source: u32,
    pub target: u32,
    pub weight: f64,
    /// `follows`, `writes_to`, `quality`, `language`, `group`, `season`, `tracker`, `dht`,
    /// `published`.
    pub kind: String,
}

/// `GET /api/v1/graphs/…` (D47): at most [`MAX_GRAPH_NODES`] nodes.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Graph {
    /// `wot` | `relays` | `media` | `swarm`.
    pub kind: String,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// Nodes were left out to stay under the cap.
    pub truncated: bool,
    /// What the graph cannot show (no trust root set, no relay lists known, …).
    pub note: Option<String>,
}

/// Node cap of every graph endpoint: what a phone lays out and draws smoothly.
pub const MAX_GRAPH_NODES: usize = 200;

// ---- Crawl map (D101–D105, docs/CRAWLMAP.md). No type below has an IP address field, and
// no string in them is ever an IP address (D101; `tests/it/crawl_map.rs` checks the JSON).

/// Counts per DHT discovery route: `sample` (BEP 51 samples), `get_peers` (other nodes'
/// lookups that reached us), `announce` (announce_peer to us).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RouteTriple {
    pub sample: u64,
    pub get_peers: u64,
    pub announce: u64,
}

/// One DHT discovery route since the crawler's first run.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DhtRouteCount {
    /// `sample` | `get_peers` | `announce`.
    pub via: String,
    /// Distinct infohashes first triaged through this route (`dht_seen` + stored rows).
    pub seen: u64,
    /// DHT torrents stored that were discovered this way (`torrents.discovered_via`).
    pub stored: u64,
}

/// One UTC hour of the per-route counters (`stats_series` `dht_seen_<via>` /
/// `dht_stored_<via>`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DhtRouteHour {
    pub bucket: i64,
    pub seen: RouteTriple,
    pub stored: RouteTriple,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DhtSources {
    /// `sample`, `get_peers`, `announce`, in that order (always all three).
    pub routes: Vec<DhtRouteCount>,
    /// The last 48 hours, oldest first, one entry per hour (zeros included).
    pub hourly: Vec<DhtRouteHour>,
    /// Unix time the hourly per-route counters started (the migration); None = never.
    pub hourly_since: Option<i64>,
}

/// Relays by how the crawler found them (`relays.source`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RelaySourceCount {
    /// `seed`, `nip65`, `nip66`, `hint`, `kind3`, `manual`, …
    pub source: String,
    pub relays: u64,
    pub enabled: u64,
    /// Relays that delivered at least one new event.
    pub delivered: u64,
    /// New events first delivered by these relays (`relays.events_found`).
    pub events: u64,
    /// New torrents (kind 2003) first delivered by them, counted since `torrents_since`.
    pub torrents: u64,
}

/// One relay and what it delivered.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RelayYield {
    pub url: String,
    pub source: String,
    pub enabled: bool,
    /// Answered within the last 24 hours.
    pub ok_24h: bool,
    pub events: u64,
    pub torrents: u64,
    /// Where its address resolved to at the last check (D104): ISO 3166 alpha-2, AS number
    /// and AS organisation; None when unknown or the geo database is off.
    pub country: Option<String>,
    pub asn: Option<u32>,
    pub as_org: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NostrSources {
    pub by_source: Vec<RelaySourceCount>,
    /// The 20 relays with most events (ties: most torrents).
    pub top_relays: Vec<RelayYield>,
    /// Unix time per-relay torrent counting started (the migration); None = never.
    pub torrents_since: Option<i64>,
}

/// One crawling machine: the server itself or a crawl worker (D99).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MachineSources {
    /// `server`, or the worker's configured name.
    pub name: String,
    /// `server` | `worker`.
    pub kind: String,
    /// The server: its DHT crawler runs. A worker: heard from in the last 2 minutes.
    pub connected: bool,
    /// Unix time these totals count from (server start, or the worker's first request since).
    pub since: Option<i64>,
    /// Distinct hashes handed to triage, and how many of them the fleet let it fetch.
    pub dht_triaged: u64,
    pub dht_queued: u64,
    /// Info dicts verified, and new torrents stored from them.
    pub dht_metadata: u64,
    pub dht_stored: u64,
    /// Hashes triaged per route (server: its own sightings; worker: its triage requests).
    pub dht_triaged_by_route: RouteTriple,
    /// Seed-check results written.
    pub seed_checks: u64,
    /// Over the last ~10 minutes.
    pub stored_per_min: f64,
}

/// `GET /api/v1/stats/sources` (D102): where discoveries come from.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CrawlSources {
    pub dht: DhtSources,
    pub nostr: NostrSources,
    /// The server first, then each configured worker.
    pub machines: Vec<MachineSources>,
    pub computed_at: i64,
}

/// One country or network row of [`CrawlMap`]; `counts` is parallel to `CrawlMap.metrics`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GeoCount {
    /// ISO 3166 alpha-2 (`FR`); for a network, the country most of its counts came from.
    pub country: Option<String>,
    /// Networks only: AS number and organisation (DB-IP ASN Lite).
    pub asn: Option<u32>,
    pub as_org: Option<String>,
    pub counts: Vec<u64>,
}

/// The geo database (DB-IP Lite) the counts were resolved with.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GeoDbInfo {
    /// Unix build times from the MMDB metadata; `asn_build` None = country only.
    pub country_build: Option<i64>,
    pub asn_build: Option<i64>,
    /// `DB-IP IP to Country Lite` / `… ASN Lite`, CC BY 4.0.
    pub name: String,
    pub licence: String,
    pub url: String,
}

/// `GET /api/v1/stats/map?layer=dht|nostr&window=day|all` (D103–D105).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CrawlMap {
    /// `dht` | `nostr`.
    pub layer: String,
    /// `day` (last 24 hours) | `all` (since counting started).
    pub window: String,
    /// The geo database is loaded and counting runs. False: `reason` says why; counts kept
    /// from earlier runs are still returned.
    pub available: bool,
    /// `disabled` (MAGNETAR_GEOIP=off), `missing` (not downloaded yet / offline), `invalid`.
    pub reason: Option<String>,
    pub database: Option<GeoDbInfo>,
    /// Text to show with the data (CC BY 4.0 attribution).
    pub attribution: String,
    /// dht: `hashes`, `stored`, `nodes`; nostr: `relays`, `events`, `torrents`.
    pub metrics: Vec<String>,
    /// Every country with a count, ordered by the first metric (descending).
    pub countries: Vec<GeoCount>,
    /// The top 50 networks by the first metric.
    pub networks: Vec<GeoCount>,
    /// Counts whose address had no country in the database (or no source address).
    pub unknown: Vec<u64>,
    /// Sums over every country and `unknown`.
    pub totals: Vec<u64>,
    /// Unix time counting started for this layer (None = nothing counted yet).
    pub since: Option<i64>,
    pub computed_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TrustSettings {
    /// npub or hex on input; hex on output. None = no root.
    pub root: Option<String>,
    pub threshold: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RelayUpdate {
    pub url: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OverrideRequest {
    pub action: Option<OverrideAction>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DownloadRequest {
    pub magnet: String,
}

/// Result of a conditional binary GET (`ApiClient::get_bytes`).
#[derive(Clone, Debug, PartialEq)]
pub enum Fetched {
    /// 304: the copy matching the sent ETag is still current.
    NotModified,
    Body {
        bytes: Vec<u8>,
        content_type: Option<String>,
        etag: Option<String>,
    },
}

/// A server-relative `/api/v1/…` path (what `MediaInfo.poster` carries), nothing else.
pub fn is_api_path(path: &str) -> bool {
    path.starts_with("/api/v1/") && !path.contains("..") && !path.contains("://")
}

/// Largest binary body `get_bytes` accepts (posters are ~30 KiB).
pub const MAX_BYTES_BODY: usize = 4 << 20;

/// Typed client for the server API. All methods send `Authorization: Bearer <token>`.
#[derive(Clone)]
pub struct ApiClient {
    pub base_url: String,
    token: Option<String>,
    http: reqwest::Client,
}

impl ApiClient {
    pub fn new(base_url: &str, token: Option<String>) -> crate::Result<Self> {
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            http: crate::http::client(std::time::Duration::from_secs(20))?,
        })
    }
    /// ws(s)://…/relay?token=… derived from base_url.
    pub fn relay_ws_url(&self) -> String {
        let base = &self.base_url;
        let ws = if let Some(rest) = base.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = base.strip_prefix("http://") {
            format!("ws://{rest}")
        } else if base.starts_with("ws://") || base.starts_with("wss://") {
            base.clone()
        } else {
            format!("ws://{base}")
        };
        match self.token.as_deref().filter(|t| !t.is_empty()) {
            Some(t) => format!("{ws}/relay?token={}", encode(t)),
            None => format!("{ws}/relay"),
        }
    }
    pub async fn health(&self) -> crate::Result<Health> {
        self.json(self.req(Method::GET, "/health")).await
    }
    pub async fn search(&self, q: &SearchQuery) -> crate::Result<SearchPage> {
        self.json(self.req(Method::POST, "/api/v1/search").json(q))
            .await
    }
    pub async fn torrent(&self, infohash: &str) -> crate::Result<Option<TorrentDetail>> {
        let resp = self
            .send(self.req(
                Method::GET,
                &format!("/api/v1/torrents/{}", encode(infohash)),
            ))
            .await;
        match resp {
            Err(crate::Error::Server { status: 404, .. }) => Ok(None),
            Err(e) => Err(e),
            Ok(r) => Ok(Some(r.json().await?)),
        }
    }
    /// Other releases of one identified title (`GET /api/v1/media/{id}/torrents`, D40),
    /// best seeded first.
    pub async fn media_torrents(
        &self,
        media_id: i64,
        limit: u32,
        offset: u32,
    ) -> crate::Result<SearchPage> {
        let path = format!("/api/v1/media/{media_id}/torrents");
        let query = [
            ("sort", "seeders".to_string()),
            ("limit", limit.to_string()),
            ("offset", offset.to_string()),
        ];
        self.json(self.req(Method::GET, &path).query(&query)).await
    }
    /// GET a server-relative binary resource (e.g. `MediaInfo.poster`) with the bearer token.
    /// Only `/api/v1/` paths are accepted, so a URL from the server cannot point elsewhere.
    /// Ok(None) on 404.
    pub async fn get_bytes(
        &self,
        path: &str,
        etag: Option<&str>,
    ) -> crate::Result<Option<Fetched>> {
        if !is_api_path(path) {
            return Err(crate::Error::Invalid(format!(
                "not a server API path: {path:?}"
            )));
        }
        let mut rb = self.req(Method::GET, path);
        if let Some(e) = etag {
            rb = rb.header(reqwest::header::IF_NONE_MATCH, e);
        }
        let resp = match self.send(rb).await {
            Err(crate::Error::Server { status: 404, .. }) => return Ok(None),
            // `send` treats every non-2xx as an error, 304 included.
            Err(crate::Error::Server { status: 304, .. }) => return Ok(Some(Fetched::NotModified)),
            Err(e) => return Err(e),
            Ok(r) => r,
        };
        let header = |h: reqwest::header::HeaderName| {
            resp.headers()
                .get(h)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let content_type = header(reqwest::header::CONTENT_TYPE);
        let etag = header(reqwest::header::ETAG);
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_BYTES_BODY as u64)
        {
            return Err(crate::Error::Invalid(format!("{path}: body too large")));
        }
        let bytes = resp.bytes().await?;
        if bytes.len() > MAX_BYTES_BODY {
            return Err(crate::Error::Invalid(format!("{path}: body too large")));
        }
        Ok(Some(Fetched::Body {
            bytes: bytes.to_vec(),
            content_type,
            etag,
        }))
    }
    pub async fn refresh_liveness(&self, infohash: &str) -> crate::Result<Liveness> {
        let path = format!("/api/v1/torrents/{}/liveness", encode(infohash));
        self.json(self.req(Method::POST, &path)).await
    }
    /// Seeders/leechers over the last `days` (D45). None: unknown infohash, or a server older
    /// than D45 (both answer 404).
    pub async fn liveness_history(
        &self,
        infohash: &str,
        days: u32,
    ) -> crate::Result<Option<LivenessHistory>> {
        let path = format!(
            "/api/v1/torrents/{}/liveness-history?days={days}",
            encode(infohash)
        );
        match self.json(self.req(Method::GET, &path)).await {
            Err(crate::Error::Server { status: 404, .. }) => Ok(None),
            r => r.map(Some),
        }
    }
    /// Posts in chunks of `MAX_BATCH` and concatenates the results.
    pub async fn post_batch(&self, events: &[RawEvent]) -> crate::Result<BatchResponse> {
        let mut out = BatchResponse::default();
        for chunk in events.chunks(MAX_BATCH) {
            let body = BatchRequest {
                events: chunk.to_vec(),
            };
            let r: BatchResponse = self
                .json(self.req(Method::POST, "/api/v1/events/batch").json(&body))
                .await?;
            out.results.extend(r.results);
        }
        Ok(out)
    }
    pub async fn stats(&self) -> crate::Result<StatsResponse> {
        self.json(self.req(Method::GET, "/api/v1/stats")).await
    }
    /// Value counts of one facet over the results of `text` (D43). Servers without a ready
    /// search index answer 503 (`Error::Server`), older ones 404.
    pub async fn facets(
        &self,
        field: &str,
        text: &str,
        size: u32,
    ) -> crate::Result<FacetsResponse> {
        let query = [
            ("field", field.to_string()),
            ("q", text.to_string()),
            ("size", size.to_string()),
        ];
        self.json(self.req(Method::GET, "/api/v1/facets").query(&query))
            .await
    }
    /// Disjunctive counts of several facets over a full query (D44, `features::FACET_SET`).
    pub async fn facet_set(&self, r: &FacetsRequest) -> crate::Result<FacetSet> {
        self.json(self.req(Method::POST, "/api/v1/facets").json(r))
            .await
    }
    /// Releases of one media grouped by season/episode, quality and language (D44); `q`
    /// filters them (text, languages, resolutions, …).
    pub async fn media_releases(
        &self,
        media_id: i64,
        q: &SearchQuery,
    ) -> crate::Result<MediaReleases> {
        let path = format!("/api/v1/media/{media_id}/releases");
        self.json(self.req(Method::POST, &path).json(q)).await
    }
    /// Top values of several fields under the current filters (D47, `features::STATS`).
    /// 503 while the server's search index builds, 404 from older servers.
    pub async fn stats_breakdown(&self, r: &BreakdownRequest) -> crate::Result<BreakdownSet> {
        self.json(self.req(Method::POST, "/api/v1/stats/breakdown").json(r))
            .await
    }
    /// Activity per hour or day (D47); `since` None = the server's default window.
    pub async fn stats_timeseries(
        &self,
        metrics: &[String],
        bucket: &str,
        since: Option<i64>,
    ) -> crate::Result<TimeseriesSet> {
        let mut query = vec![
            ("metric", metrics.join(",")),
            ("bucket", bucket.to_string()),
        ];
        if let Some(s) = since {
            query.push(("since", s.to_string()));
        }
        self.json(
            self.req(Method::GET, "/api/v1/stats/timeseries")
                .query(&query),
        )
        .await
    }
    pub async fn stats_health(&self) -> crate::Result<StatsHealth> {
        self.json(self.req(Method::GET, "/api/v1/stats/health"))
            .await
    }
    /// A network graph (D47): `wot`, `relays`, `media/{id}` or `swarm/{infohash}`. None on
    /// 404 (unknown media/infohash, or a server older than D47).
    pub async fn graph(&self, path: &str) -> crate::Result<Option<Graph>> {
        let ok = match path.split_once('/') {
            None => matches!(path, "wot" | "relays"),
            Some(("media", id)) => id.parse::<i64>().is_ok(),
            Some(("swarm", ih)) => ih.len() == 40 && ih.bytes().all(|b| b.is_ascii_hexdigit()),
            Some(_) => false,
        };
        if !ok {
            return Err(crate::Error::Invalid(format!("unknown graph {path:?}")));
        }
        let path = format!("/api/v1/graphs/{path}");
        match self.json(self.req(Method::GET, &path)).await {
            Err(crate::Error::Server { status: 404, .. }) => Ok(None),
            r => r.map(Some),
        }
    }
    pub async fn relays(&self) -> crate::Result<Vec<RelayInfo>> {
        self.json(self.req(Method::GET, "/api/v1/relays")).await
    }
    pub async fn set_relay(&self, u: &RelayUpdate) -> crate::Result<Vec<RelayInfo>> {
        self.json(self.req(Method::PUT, "/api/v1/relays").json(u))
            .await
    }
    pub async fn trust(&self, pubkey: &str) -> crate::Result<TrustScore> {
        let path = format!("/api/v1/trust/{}", encode(pubkey));
        self.json(self.req(Method::GET, &path)).await
    }
    pub async fn trust_settings(&self) -> crate::Result<TrustSettings> {
        self.json(self.req(Method::GET, "/api/v1/settings/trust"))
            .await
    }
    pub async fn set_trust_settings(&self, s: &TrustSettings) -> crate::Result<TrustSettings> {
        self.json(self.req(Method::PUT, "/api/v1/settings/trust").json(s))
            .await
    }
    pub async fn set_override(
        &self,
        pubkey: &str,
        action: Option<OverrideAction>,
    ) -> crate::Result<()> {
        let path = format!("/api/v1/overrides/{}", encode(pubkey));
        self.send(
            self.req(Method::PUT, &path)
                .json(&OverrideRequest { action }),
        )
        .await
        .map(drop)
    }
    /// `POST /api/v1/torrents/{infohash}/probe/corrections` (D130): the effective probe.
    pub async fn post_probe_corrections(
        &self,
        infohash: &str,
        r: &ProbeCorrectionRequest,
    ) -> crate::Result<ProbeInfo> {
        let path = format!("/api/v1/torrents/{}/probe/corrections", encode(infohash));
        self.json(self.req(Method::POST, &path).json(r)).await
    }
    /// `DELETE /api/v1/torrents/{infohash}/probe/corrections/{id}` (D130): back to the
    /// detection; the effective probe.
    pub async fn delete_probe_correction(
        &self,
        infohash: &str,
        id: i64,
    ) -> crate::Result<ProbeInfo> {
        let path = format!(
            "/api/v1/torrents/{}/probe/corrections/{id}",
            encode(infohash)
        );
        self.json(self.req(Method::DELETE, &path)).await
    }
    pub async fn saved_searches(&self) -> crate::Result<Vec<SavedSearch>> {
        self.json(self.req(Method::GET, "/api/v1/saved-searches"))
            .await
    }
    pub async fn put_saved_search(&self, s: &SavedSearch) -> crate::Result<SavedSearch> {
        self.json(self.req(Method::POST, "/api/v1/saved-searches").json(s))
            .await
    }
    pub async fn delete_saved_search(&self, id: i64) -> crate::Result<()> {
        let path = format!("/api/v1/saved-searches/{id}");
        self.send(self.req(Method::DELETE, &path)).await.map(drop)
    }
    /// `GET /api/v1/saved-searches/{id}` (D77).
    pub async fn saved_search(&self, id: i64) -> crate::Result<SavedSearch> {
        let path = format!("/api/v1/saved-searches/{id}");
        self.json(self.req(Method::GET, &path)).await
    }
    /// `PUT /api/v1/saved-searches/{id}` (D77): name, query, notify; the server keeps its
    /// notifier watermarks.
    pub async fn update_saved_search(&self, s: &SavedSearch) -> crate::Result<SavedSearch> {
        let path = format!("/api/v1/saved-searches/{}", s.id);
        self.json(self.req(Method::PUT, &path).json(s)).await
    }
    /// `GET /api/v1/saved-searches/poll` (D77): new hits since `since` (None = first poll).
    pub async fn poll_saved_searches(
        &self,
        since: Option<i64>,
        include_adult: bool,
    ) -> crate::Result<SavedSearchPoll> {
        let mut query: Vec<(&str, String)> = Vec::new();
        if let Some(s) = since {
            query.push(("since", s.to_string()));
        }
        if include_adult {
            query.push(("adult", "1".into()));
        }
        self.json(
            self.req(Method::GET, "/api/v1/saved-searches/poll")
                .query(&query),
        )
        .await
    }
    pub async fn downloads(&self) -> crate::Result<Vec<DownloadInfo>> {
        self.json(self.req(Method::GET, "/api/v1/downloads")).await
    }
    pub async fn add_download(&self, magnet: &str) -> crate::Result<DownloadInfo> {
        let body = DownloadRequest {
            magnet: magnet.to_string(),
        };
        self.json(self.req(Method::POST, "/api/v1/downloads").json(&body))
            .await
    }
    /// action: "pause" | "resume" | "delete"
    pub async fn download_action(&self, id: u64, action: &str) -> crate::Result<()> {
        let req = match action {
            "pause" | "resume" => {
                self.req(Method::POST, &format!("/api/v1/downloads/{id}/{action}"))
            }
            "delete" => self.req(Method::DELETE, &format!("/api/v1/downloads/{id}")),
            other => {
                return Err(crate::Error::Invalid(format!(
                    "unknown download action {other:?}"
                )));
            }
        };
        self.send(req).await.map(drop)
    }

    fn req(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let rb = self
            .http
            .request(method, format!("{}{path}", self.base_url));
        match &self.token {
            Some(t) => rb.bearer_auth(t),
            None => rb,
        }
    }

    /// Send; any non-2xx becomes `Error::Server` with the message from the error body.
    async fn send(&self, rb: reqwest::RequestBuilder) -> crate::Result<reqwest::Response> {
        let resp = rb.send().await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        let msg = match serde_json::from_str::<ApiErrorBody>(&body) {
            Ok(e) if !e.message.is_empty() => e.message,
            Ok(e) => e.error,
            Err(_) if body.trim().is_empty() => {
                status.canonical_reason().unwrap_or("error").to_string()
            }
            Err(_) => body.chars().take(500).collect(),
        };
        Err(crate::Error::Server {
            status: status.as_u16(),
            msg,
        })
    }

    async fn json<T: serde::de::DeserializeOwned>(
        &self,
        rb: reqwest::RequestBuilder,
    ) -> crate::Result<T> {
        Ok(self.send(rb).await?.json().await?)
    }
}

/// Percent-encode one path segment / query value.
fn encode(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D130: the feature is listed, and the request reads what the app sends with
    /// `explicitNulls = false` (absent defaults, `"set":["lang"]` without `lang` = no
    /// language) and writes nothing it does not need.
    #[test]
    fn probe_corrections_feature_and_request_shape() {
        assert!(features::ALL.contains(&features::PROBE_CORRECTIONS));
        assert_eq!(features::PROBE_CORRECTIONS, "probe_corrections");
        let r: ProbeCorrectionRequest = serde_json::from_str(
            r#"{"device":"android","items":[
              {"file":0,"track":"sub","pos":1,"set":["lang","kinds"],"lang":"fre","kinds":["forced"]},
              {"file":0,"track":"audio","pos":0,"set":[]},
              {"file":0,"track":"audio","pos":2,"removed":true},
              {"file":0,"track":"sub","set":["lang","kinds","name"],"lang":"spa","kinds":["forced"],"name":"Español (forzados)"},
              {"id":42,"file":0,"track":"sub","set":["lang"],"lang":"cat"},
              {"file":0,"track":"audio","pos":1,"set":["lang"]}
            ]}"#,
        )
        .unwrap();
        assert_eq!(r.device.as_deref(), Some("android"));
        assert_eq!(r.items.len(), 6);
        assert_eq!(r.items[0].pos, Some(1));
        assert_eq!(r.items[0].kinds, ["forced"]);
        assert!(r.items[1].set.is_empty() && !r.items[1].removed);
        assert!(r.items[2].removed && r.items[2].set.is_empty());
        assert_eq!((r.items[3].pos, r.items[3].id), (None, None));
        assert_eq!(r.items[4].id, Some(42));
        assert_eq!(r.items[5].set, ["lang"]);
        assert_eq!(r.items[5].lang, None);
        let empty: ProbeCorrectionRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, ProbeCorrectionRequest::default());
        let item = ProbeCorrectionItem {
            file: 0,
            track: "audio".into(),
            pos: Some(1),
            set: vec!["lang".into()],
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&item).unwrap(),
            serde_json::json!({"file": 0, "track": "audio", "pos": 1, "set": ["lang"]})
        );
        // The stats block: absent on older servers.
        let st: ProbeCorrectionStats = serde_json::from_str(
            r#"{"tracks":140,"checked":92,"corrected":41,"removed":7,"added":4,
                "languages":{"checked":120,"wrong":6,"filled":9},"names_changed":3,
                "kinds":[{"track":"sub","kind":"sdh","source":"name","checked":31,"wrong":4}],
                "missed":[{"track":"sub","kind":"forced","count":3}],"at":1793500000}"#,
        )
        .unwrap();
        assert_eq!(st.kinds[0].wrong, 4);
        assert_eq!(st.languages.filled, 9);
        assert_eq!(st.missed[0].count, 3);
        // Absent (older servers) stays absent.
        let none = serde_json::to_value(StatsResponse::default()).unwrap();
        assert!(none.get("probe_corrections").is_none());
    }
}
