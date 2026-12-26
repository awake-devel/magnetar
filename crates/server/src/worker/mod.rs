//! `magnetar-server worker` (D96–D100, docs/WORKERS.md): a crawl worker for a main server,
//! without a database. It takes seed-check leases and runs its own DHT crawler from its own
//! line, and reports everything to the server over its HTTPS API with a worker token. The
//! server stays the single source of truth (Postgres, search index, API).

pub mod client;
pub mod crawl;
pub mod dns_probe;
pub mod governor;
pub mod link;
pub mod restart;
pub mod seeds;
pub mod spare;
pub mod state;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use magnetar_core::api::WorkerNetState;
use magnetar_core::dht::EngineConfig;
use magnetar_core::liveness::LivenessConfig;
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::config::{Config, DhtMode};
use crate::daemons::stop_requested;
use crate::dht::DhtOptions;
use crate::fleet::proto::*;
use client::{Client, ClientError};
use governor::{Governor, Limits};
use link::Ask;
use seeds::{SeedCounters, SeedReport};

pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(30);
/// Worker defaults where the server's would not fit a small machine (docs/WORKERS.md §4).
pub const WORKER_POOL: usize = 200_000;
pub const WORKER_FETCHES: usize = 64;
pub const WORKER_QUEUE: usize = 20_000;
/// Seen filter: 32 Mbit per generation (2 × 4 MiB).
pub const WORKER_SEEN_BITS: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct WorkerOptions {
    pub server: String,
    pub token: String,
    pub state_dir: PathBuf,
    /// Seed checks: None = off.
    pub liveness: Option<LivenessConfig>,
    pub liveness_batch: u32,
    /// DHT crawler: None = off.
    pub dht: Option<DhtOptions>,
    pub limits: Limits,
    pub upload_buffer: usize,
    pub heartbeat_every: Duration,
    /// Crawl map (D105): resolve DHT nodes to country / network here and send the codes
    /// with triage requests. None = off (no database is downloaded).
    pub geo: Option<crate::geo::GeoConfig>,
    /// The DHT pace shared by the crawler and the seed checks (D109), run by [`run`]; the
    /// router health probe targets that brake it.
    pub pacer: Option<Arc<magnetar_core::dht::limiter::Pacer>>,
    /// Router health probe targets (`MAGNETAR_DHT_PROBE`, D109). Not the header probes.
    pub health_targets: Vec<std::net::SocketAddr>,
    /// DNS resolvers the packet-loss probe asks (`MAGNETAR_DNS_PROBE`). Empty = off.
    pub dns_targets: Vec<std::net::SocketAddr>,
    /// Header probes (D117, `MAGNETAR_PROBE`): None = off. They follow the crawler's
    /// metadata fetches, so they need `MAGNETAR_DHT` too.
    pub probe: Option<magnetar_core::probe::ProbeConfig>,
    /// `MAGNETAR_DHT_DISCOVER` (D118): false = no sampling and no triage of what the node
    /// hears; the DHT only looks peers up for the backfill.
    pub discover: bool,
    /// `MAGNETAR_PROBE_BACKFILL` (D118): lease indexed torrents and probe them. Needs `probe`.
    pub backfill: bool,
    /// What it may cost its line (`MAGNETAR_LINE`). None = no limit (as `direct`).
    pub line: Option<magnetar_core::linebudget::Limits>,
}

/// The header-probe settings of a worker (D117): None unless `MAGNETAR_PROBE=true`.
pub fn probe_config(cfg: &Config) -> Option<magnetar_core::probe::ProbeConfig> {
    if !cfg.probe {
        return None;
    }
    let max_bytes = cfg.probe_max_bytes;
    Some(magnetar_core::probe::ProbeConfig {
        upload: cfg.probe_upload,
        // A whole piece must fit in the probe's own budget.
        whole_piece_max: cfg.probe_whole_piece_max.min(max_bytes),
        max_bytes,
        peers: cfg.probe_peers as usize,
        connect_attempts: cfg.probe_connect_attempts as usize,
        parallel: cfg.probe_parallel as usize,
        per_min: cfg.probe_per_min,
        ..magnetar_core::probe::ProbeConfig::default()
    })
}

impl WorkerOptions {
    pub fn from_config(asked: &Config) -> anyhow::Result<Self> {
        let cfg = &crate::line::resolve(asked);
        // First: what follows may refuse the settings.
        crate::line::log_no_crawl(asked);
        let line = crate::line::limits(asked, cfg)?;
        crate::line::log(asked, cfg, line);
        let server = cfg
            .worker_server
            .clone()
            .filter(|s| !s.trim().is_empty())
            .context("MAGNETAR_WORKER_SERVER (the main server's URL) is required for worker")?;
        let token = cfg
            .worker_token
            .clone()
            .filter(|s| !s.trim().is_empty())
            .context("MAGNETAR_WORKER_TOKEN is required for worker")?;
        let pacer = crate::dht::shared_pacer(cfg, cfg.dht != DhtMode::Off, cfg.worker_liveness);
        let dht = DhtOptions::from_config(cfg, cfg.dht).map(|mut o| {
            o.pacer = pacer.clone();
            // A worker runs on small machines and has no database behind its queue: smaller
            // defaults unless set explicitly (docs/WORKERS.md §4).
            if cfg.dht_pool.is_none() {
                o.pool_cap = WORKER_POOL;
            }
            if cfg.dht_fetch_concurrency.is_none() {
                o.fetch_concurrency = WORKER_FETCHES.min(o.fetch_concurrency);
            }
            o.queue_cap = WORKER_QUEUE;
            o.bloom_bits = WORKER_SEEN_BITS;
            // Another person's router: ports are mapped only when asked explicitly.
            if cfg.dht_upnp != Some(true) {
                o.upnp = None;
            }
            o
        });
        let mut liveness = cfg
            .worker_liveness
            .then(|| crate::liveness::liveness_config(cfg, pacer.clone()));
        if let (Some(l), Some(p), true) = (&mut liveness, &pacer, dht.is_some()) {
            // The walks keep to their own rate inside the crawler's.
            let qps = cfg.liveness_dht_qps;
            let sub = magnetar_core::dht::limiter::SubPacer::new(p.clone(), qps, Instant::now());
            l.dht_pacer = Some(Arc::new(sub));
        }
        if liveness.is_none() && dht.is_none() {
            // No restart can change that.
            return Err(Fatal(format!(
                "worker: nothing to do (MAGNETAR_WORKER_LIVENESS=false, and MAGNETAR_DHT=off or \
                 no line to crawl from: MAGNETAR_LINE is {})",
                asked.line.as_str()
            ))
            .into());
        }
        let probe = probe_config(cfg);
        if probe.is_some() && dht.is_none() {
            tracing::warn!(
                "worker: MAGNETAR_PROBE=true needs MAGNETAR_DHT (header probes follow the \
                 crawler's metadata fetches); no probes"
            );
        }
        let probe = probe.filter(|_| dht.is_some());
        if cfg.probe_backfill && probe.is_none() {
            tracing::warn!(
                "worker: MAGNETAR_PROBE_BACKFILL=true needs MAGNETAR_PROBE=true and MAGNETAR_DHT; \
                 no backfill"
            );
        }
        let backfill = cfg.probe_backfill && probe.is_some();
        if !cfg.dht_discover && dht.is_some() && !backfill {
            tracing::warn!(
                "worker: MAGNETAR_DHT_DISCOVER=false without probe backfill: the DHT crawler \
                 finds nothing (seed checks still run)"
            );
        }
        Ok(Self {
            server,
            token,
            state_dir: cfg
                .worker_state_dir
                .clone()
                .unwrap_or_else(|| cfg.state_dir().join("worker")),
            liveness,
            liveness_batch: cfg.worker_liveness_batch,
            dht,
            limits: Limits {
                min_free_mb: cfg.worker_min_free_mb,
                rss_max_mb: cfg.worker_rss_max_mb,
                conntrack_ceiling: cfg.conntrack_ceiling,
            },
            upload_buffer: (cfg.worker_upload_buffer_mb as usize) << 20,
            heartbeat_every: HEARTBEAT_EVERY,
            geo: (cfg.geoip != crate::geo::GeoMode::Off).then(|| {
                cfg.geo_config(
                    cfg.worker_state_dir
                        .clone()
                        .unwrap_or_else(|| cfg.state_dir().join("worker"))
                        .join("geoip"),
                )
            }),
            pacer,
            health_targets: crate::dht::health::parse_targets(&cfg.dht_probe),
            dns_targets: crate::dht::health::parse_targets(&cfg.dns_probe),
            probe,
            discover: cfg.dht_discover,
            backfill,
            line,
        })
    }
}

/// A refusal by the server that a restart cannot fix (bad token, incompatible version,
/// workers disabled): `magnetar-server worker` exits with [`FATAL_EXIT`] so a supervisor
/// (systemd `RestartPreventExitStatus`) does not restart it in a loop.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Fatal(pub String);

pub const FATAL_EXIT: i32 = 2;

/// Lets any task stop the whole worker with a fatal error.
#[derive(Clone)]
pub struct Abort {
    tx: Arc<watch::Sender<bool>>,
    err: Arc<Mutex<Option<String>>>,
}

impl Abort {
    fn new() -> (Self, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        (
            Self {
                tx: Arc::new(tx),
                err: Arc::default(),
            },
            rx,
        )
    }

    pub fn fatal(&self, e: &ClientError) {
        let mut g = self.err.lock().unwrap();
        if g.is_none() {
            tracing::error!("worker: {e}");
            *g = Some(e.to_string());
        }
        let _ = self.tx.send(true);
    }

    fn stop(&self) {
        let _ = self.tx.send(true);
    }

    pub fn stopping(&self) -> bool {
        *self.tx.borrow()
    }

    fn error(&self) -> Option<String> {
        self.err.lock().unwrap().clone()
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct WorkerReport {
    pub name: String,
    pub server_version: String,
    pub seconds: f64,
    pub liveness: Option<SeedReport>,
    pub dht: Option<crawl::CrawlReport>,
    pub heartbeats: u64,
    pub heartbeat_errors: u64,
    pub pressure_secs: f64,
    pub rss_peak_mb: Option<f64>,
    pub rss_mb: Option<f64>,
    pub cpu_seconds: Option<f64>,
    /// What it cost its line, and the pauses.
    pub net: Option<WorkerNetState>,
    /// Set when the worker stopped on a fatal error.
    pub error: Option<String>,
}

fn proc_status_kb(field: &str) -> Option<f64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = s.lines().find(|l| l.starts_with(field))?;
    line.split_whitespace().nth(1)?.parse::<f64>().ok()
}

fn proc_cpu_seconds() -> Option<f64> {
    let s = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest = s.get(s.rfind(')')? + 2..)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ut: f64 = f.get(11)?.parse().ok()?;
    let st: f64 = f.get(12)?.parse().ok()?;
    Some((ut + st) / 100.0)
}

fn hello_of(opts: &WorkerOptions) -> Hello {
    Hello {
        version: magnetar_core::VERSION.into(),
        arch: std::env::consts::ARCH.into(),
        liveness: opts.liveness.is_some(),
        dht: opts.dht.as_ref().map(|d| {
            match d.mode {
                magnetar_core::dht::Mode::Polite => "polite",
                magnetar_core::dht::Mode::Aggressive => "aggressive",
            }
            .to_string()
        }),
        dht_ports: opts
            .dht
            .as_ref()
            .map(|d| d.ports.clone())
            .unwrap_or_default(),
        metadata_max: opts.dht.as_ref().map_or(0, |d| d.metadata_max as u64),
        blocklist_version: magnetar_core::blocklist::global().map_or(0, |b| b.version()),
    }
}

/// Say hello until the server answers: network errors are retried (the server may be
/// restarting), a fatal answer (token, version) is returned.
async fn connect(
    client: &Client,
    hello: &Hello,
    stop: &mut watch::Receiver<bool>,
) -> Result<Option<HelloResponse>, ClientError> {
    let mut wait = Duration::from_secs(2);
    loop {
        match client.post::<_, HelloResponse>(HELLO, hello).await {
            Ok(r) => return Ok(Some(r)),
            Err(e) if e.is_fatal() => return Err(e),
            Err(e) => {
                tracing::warn!(
                    "worker: server {} not reachable ({e}); retrying in {} s",
                    client.base(),
                    wait.as_secs()
                );
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = stop_requested(stop) => return Ok(None),
                }
                wait = (wait * 2).min(Duration::from_secs(60));
            }
        }
    }
}

/// Run until `stop` (or `budget`, or a fatal error) and return the report. `engine_tweak`
/// is the test seam for fake DHT networks (as `dht::run`).
pub async fn run(
    opts: WorkerOptions,
    stop: watch::Receiver<bool>,
    budget: Option<Duration>,
    engine_tweak: impl FnOnce(&mut EngineConfig),
) -> anyhow::Result<WorkerReport> {
    let started = Instant::now();
    state::ensure_dir(&opts.state_dir)
        .with_context(|| format!("worker state dir {}", opts.state_dir.display()))?;
    // Before anything is sent: the limits, and what the run before leaves of its window.
    let ledger = magnetar_core::netledger::global();
    let (keeper, left) = restart::Keeper::open(&opts.state_dir, ledger);
    if opts.line.is_some() {
        ledger.set_limits(opts.line);
        ledger.hold_for(left.wait);
        if !left.wait.is_zero() {
            tracing::info!(
                "worker: no DHT queries, fetches, probes or seed checks for {} s: the router still \
                 remembers the addresses that this worker contacted before it was restarted",
                left.wait.as_secs()
            );
        }
    }
    let client = Client::new(&opts.server, &opts.token)?;
    let (abort, int_rx) = Abort::new();
    {
        let (abort, mut stop) = (abort.clone(), stop.clone());
        tokio::spawn(async move {
            stop_requested(&mut stop).await;
            abort.stop();
        });
    }
    if let Some(b) = budget {
        let abort = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(b).await;
            abort.stop();
        });
    }
    let hello = hello_of(&opts);
    let mut wait_rx = int_rx.clone();
    let welcome = match connect(&client, &hello, &mut wait_rx).await {
        Ok(Some(w)) => w,
        Ok(None) => return Ok(WorkerReport::default()),
        Err(e) => return Err(Fatal(e.to_string()).into()),
    };
    if welcome.worker_api != WORKER_API {
        return Err(Fatal(format!(
            "incompatible server: it speaks worker API {}, this worker {WORKER_API}",
            welcome.worker_api
        ))
        .into());
    }
    tracing::info!(
        "worker {} connected to {} (magnetar-server {}, worker API {}): seed checks {}, DHT {}{}{}",
        welcome.name,
        client.base(),
        welcome.server_version,
        welcome.worker_api,
        if opts.liveness.is_some() { "on" } else { "off" },
        hello.dht.as_deref().unwrap_or("off"),
        if opts.dht.is_some() && !opts.discover {
            " (discovery off)"
        } else {
            ""
        },
        if opts.backfill && opts.dht.is_some() {
            ", probe backfill on"
        } else {
            ""
        }
    );

    // The shared DHT pace (D109).
    if let Some(p) = opts.pacer.clone() {
        let (run, stop) = (p.clone(), int_rx.clone());
        tokio::spawn(async move { run.run(stop).await });
    }
    // One router health probe for the process (D109): the crawl attaches to it while it runs.
    let health = opts.pacer.clone().map(|p| {
        let hub = crate::dht::health::HealthHub::new(Some(p));
        // (Without a probe nothing would ever lower it.)
        if left.level > 0 && !opts.health_targets.is_empty() {
            tracing::info!(
                "worker: the router was slow before the restart: brake level {} again (1/{} of the \
                 rate)",
                left.level,
                1u32 << left.level
            );
            hub.resume(left.level);
        }
        tokio::spawn(crate::dht::health::health_loop(
            opts.health_targets.clone(),
            hub.clone(),
            crate::dht::health::ProbeWhen::Always,
            int_rx.clone(),
        ));
        hub
    });

    let keep_task = tokio::spawn(keeper.clone().run(health.clone()));

    let governor = Arc::new(Governor::default());
    // Before anything starts: a table already over the ceiling gets no first lease either.
    governor.update(opts.limits, governor::read(), Instant::now());
    let gov_task = tokio::spawn(governor::run(governor.clone(), opts.limits, int_rx.clone()));
    // Before anything that crawls: it holds new work until it knows the line's own loss.
    dns_probe::start(opts.dns_targets.clone(), governor.clone(), int_rx.clone());

    let seed_counters = Arc::new(SeedCounters::default());
    let seed_task = opts.liveness.clone().map(|mut cfg| {
        // Long enough for the first walks' addresses to leave the window (300 s), and well within
        // the lease (900 s by default).
        let lease_time = Duration::from_secs(welcome.lease_secs);
        cfg.dht_room_wait = lease_time / 2;
        let batch = opts.liveness_batch.min(welcome.max_lease.max(1));
        let (client, gov, c, rx, abort) = (
            client.clone(),
            governor.clone(),
            seed_counters.clone(),
            int_rx.clone(),
            abort.clone(),
        );
        tokio::spawn(async move {
            if let Err(e) = seeds::run(client, cfg, batch, lease_time, gov, c, rx).await {
                abort.fatal(&e);
            }
        })
    });

    // Polled with the heartbeats: it may wait for the names of the bootstrap nodes for long.
    let mut starting = match opts.dht.clone() {
        Some(mut d) => {
            d.health = health.clone();
            // D105: the worker's own geo database (downloaded into its state dir), loaded in
            // the background; until then its triage items carry no codes.
            if let Some(g) = opts.geo.clone() {
                let map = Arc::new(crate::crawlmap::CrawlMap::new(
                    g.mode,
                    crate::crawlmap::NODE_BITS_WORKER,
                ));
                tokio::spawn(crate::crawlmap::refresh_loop(
                    map.clone(),
                    g,
                    int_rx.clone(),
                ));
                d.geo = Some(map);
            }
            // The server refuses dicts above its own limit: never fetch more than that.
            if welcome.metadata_max > 0 {
                d.metadata_max = d.metadata_max.min(welcome.metadata_max as usize);
            }
            if let Some(pc) = &opts.probe {
                // D117: probes connect to peers from this machine's address and download
                // file data (and share it with MAGNETAR_PROBE_UPLOAD). Never a core dump of
                // the piece bytes held in memory.
                tracing::warn!(
                    "worker: header probes connect to torrent peers from this machine's \
                     address and download parts of files{} (docs/PROBES.md, legal note in \
                     README)",
                    if pc.upload {
                        "; MAGNETAR_PROBE_UPLOAD=true also SHARES verified pieces"
                    } else {
                        ""
                    }
                );
                if !magnetar_core::probe::harden_process() {
                    tracing::warn!("worker: could not turn core dumps off (PR_SET_DUMPABLE)");
                }
            }
            let setup = crawl::CrawlSetup {
                opts: d,
                state_dir: opts.state_dir.clone(),
                upload_buffer: opts.upload_buffer,
                max_results: welcome.max_results as usize,
                max_triage: welcome.max_triage,
                link_grace: opts.heartbeat_every / 3,
                probe: opts.probe.clone(),
                discover: opts.discover,
                backfill: opts.backfill && opts.probe.is_some(),
                lease_secs: welcome.lease_secs,
            };
            Some(Box::pin(crawl::start(
                setup,
                client.clone(),
                governor.clone(),
                abort.clone(),
                int_rx.clone(),
                engine_tweak,
            )))
        }
        None => None,
    };

    // Heartbeats until the stop.
    let mut crawl = None;
    let mut heartbeats = 0u64;
    let mut heartbeat_errors = 0u64;
    let mut need_hello = false;
    let mut pressure_ms = 0u64;
    let mut stop_rx = int_rx.clone();
    let mut tick = tokio::time::interval(opts.heartbeat_every);
    let mut last_tick = Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = stop_requested(&mut stop_rx) => break,
            r = async { starting.as_mut().expect("polled while it is there").await },
                if starting.is_some() =>
            {
                starting = None;
                match r {
                    Ok(c) => crawl = Some(c),
                    Err(e) => {
                        abort.stop();
                        keeper.save(restart::level_of(&health), true);
                        return Err(e);
                    }
                }
                continue;
            }
            _ = tick.tick() => {}
        }
        if governor.pressure() {
            pressure_ms += last_tick.elapsed().as_millis() as u64;
        }
        last_tick = Instant::now();
        let g = governor.last();
        let hb = Heartbeat {
            uptime_secs: started.elapsed().as_secs(),
            rss_mb: g.rss_mb,
            mem_available_mb: g.mem_available_mb,
            pressure: governor.slowed(),
            dht: crawl.as_ref().and_then(|(c, _)| c.state()),
            net: Some(governor.net_state()),
        };
        if let Some((c, _)) = &crawl {
            c.link.asking(Ask::Heartbeat, Instant::now());
        }
        match client.post::<_, HeartbeatAnswer>(HEARTBEAT, &hb).await {
            Ok(a) => {
                heartbeats += 1;
                if let Some((c, _)) = &crawl {
                    c.link.answered(Ask::Heartbeat);
                }
                state::touch_heartbeat(&opts.state_dir);
                // A restarted server forgets who we are (D146): it says so, and a failed
                // heartbeat means it may have restarted; hello until one gets through.
                need_hello |= a.hello_needed;
                if need_hello {
                    match client.post::<_, HelloResponse>(HELLO, &hello).await {
                        Ok(w) => {
                            need_hello = false;
                            // Perhaps another version now, with another limit.
                            if let Some((c, _)) = &crawl {
                                c.set_max_triage(w.max_triage);
                            }
                            tracing::info!("worker: said hello again to the server");
                        }
                        Err(e) if e.is_fatal() => {
                            abort.fatal(&e);
                            break;
                        }
                        Err(e) => tracing::warn!("worker: hello: {e}"),
                    }
                }
            }
            Err(e) if e.is_fatal() => {
                abort.fatal(&e);
                break;
            }
            Err(e) => {
                heartbeat_errors += 1;
                tracing::warn!("worker: heartbeat: {e}");
                need_hello = true;
            }
        }
    }

    let dht_report = match crawl {
        Some((_, h)) => h.await.ok(),
        None => None,
    };
    if let Some(t) = seed_task {
        let _ = tokio::time::timeout(Duration::from_secs(30), t).await;
    }
    gov_task.abort();
    keep_task.abort();
    let _ = keep_task.await;
    keeper.save(restart::level_of(&health), true);
    let report = WorkerReport {
        name: welcome.name,
        server_version: welcome.server_version,
        seconds: started.elapsed().as_secs_f64(),
        liveness: opts.liveness.as_ref().map(|_| seed_counters.report()),
        dht: dht_report,
        heartbeats,
        heartbeat_errors,
        pressure_secs: pressure_ms as f64 / 1000.0,
        rss_peak_mb: proc_status_kb("VmHWM:").map(|k| k / 1024.0),
        rss_mb: proc_status_kb("VmRSS:").map(|k| k / 1024.0),
        cpu_seconds: proc_cpu_seconds(),
        net: Some(governor.net_state()),
        error: abort.error(),
    };
    Ok(report)
}

/// `magnetar-server worker [--seconds N]`: run, print the JSON report, fail on a fatal error.
pub async fn run_from_config(cfg: &Config, seconds: Option<u64>) -> anyhow::Result<()> {
    let opts = WorkerOptions::from_config(cfg)?;
    let cfg = &crate::line::resolve(cfg);
    // The worker's trackers, DB-IP and other first-party calls share one destination budget
    // (D150), the part its line keeps for them.
    let budget = crate::netbudget::install(cfg);
    if cfg.dht != DhtMode::Off && opts.dht.is_none() {
        anyhow::bail!("worker: DHT options did not resolve");
    }
    let (stop_tx, stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        crate::server::shutdown_signal().await;
        tracing::info!("worker: stopping");
        let _ = stop_tx.send(true);
    });
    if let Some(b) = budget {
        tokio::spawn(crate::netbudget::report_loop(b, stop_rx.clone()));
    }
    let report = run(opts, stop_rx, seconds.map(Duration::from_secs), |_| {}).await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    if let Some(e) = report.error {
        return Err(Fatal(e).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Cli;
    use clap::Parser;

    fn options(args: &[&str]) -> anyhow::Result<WorkerOptions> {
        let mut v = vec![
            "magnetar-server",
            "--worker-server=http://127.0.0.1:1",
            "--worker-token=w1-token-aaaaaaaaaaaaaaaaaaaaaaaa",
        ];
        v.extend(args);
        v.push("worker");
        WorkerOptions::from_config(&Cli::try_parse_from(v).unwrap().config)
    }

    /// What is safe depends on the router, which the worker cannot see: no crawl until somebody
    /// says what it is. Seed checks still run, within the smallest line's limits.
    #[test]
    fn no_crawl_without_a_line() {
        let o = options(&["--dht=aggressive"]).unwrap();
        assert!(o.dht.is_none() && o.liveness.is_some());
        assert_eq!(o.line.unwrap().dests, Some(1024));
        let e = options(&["--dht=aggressive", "--worker-liveness=false"]).unwrap_err();
        assert!(e.to_string().contains("MAGNETAR_LINE is unset"), "{e}");
        assert!(e.downcast_ref::<Fatal>().is_some(), "no restart helps");
        let o = options(&["--dht=polite", "--line=home"]).unwrap();
        let d = o.dht.unwrap();
        assert_eq!((d.qps, d.tcp_rate, d.tcp_max), (10, 3, 50));
        assert_eq!((d.fetch_concurrency, d.ports.len()), (8, 1));
        let o = options(&["--dht=aggressive", "--line=direct"]).unwrap();
        assert!(o.dht.is_some() && o.line.is_none());
    }

    /// The former defaults, written out in an env file: seed checks go on without a line, and a
    /// crawl that cannot have them ends with the exit code that stops the restarts.
    #[test]
    fn the_former_defaults_do_not_stop_the_seed_checks() {
        let old = ["--net-dests=1024", "--net-flows=20", "--dht=polite"];
        let o = options(&old).unwrap();
        assert!(o.dht.is_none() && o.liveness.is_some());
        assert_eq!(o.line.unwrap().service_dests, 136);
        let e = options(&[&old[..], &["--line=home"]].concat()).unwrap_err();
        assert!(e.downcast_ref::<Fatal>().is_some(), "{e}");
    }

    /// DHT-UDP-6: with the crawler on, `MAGNETAR_LIVENESS_DHT_QPS` still bounds the walks.
    #[tokio::test]
    async fn the_walks_keep_their_own_rate_beside_a_crawl() {
        let rate = |args: &[&str]| {
            let o = options(args).unwrap();
            let whole = o.pacer.unwrap().rate();
            (whole, o.liveness.unwrap().dht_pacer.unwrap().rate())
        };
        let on = ["--dht=polite", "--line=shared"];
        assert_eq!(rate(&on), (40.0, Some(20.0)));
        let slow = ["--dht=polite", "--line=shared", "--liveness-dht-qps=5"];
        assert_eq!(rate(&slow), (40.0, Some(5.0)));
        assert_eq!(rate(&["--dht=polite", "--line=home"]), (10.0, Some(10.0)));
        assert_eq!(rate(&[]), (20.0, Some(20.0)));
    }
}
