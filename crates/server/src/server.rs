//! `serve`: API + relay endpoint + daemons, with graceful shutdown on SIGINT/SIGTERM.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use magnetar_core::downloads::Downloader;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::api::{self, AppState};
use crate::config::Config;
use crate::crawlmap::{self, CrawlMap};
use crate::db::jobs::{Attrs, Jobs, Reclassify};
use crate::db::pools::{self, Pools};
use crate::db::probes::queue::Filler;
use crate::db::run_lock::{self, Role, RunLock};
use crate::db::tmdb::{self, Tmdb};
use crate::db::{self, guard, migrate};
use crate::dht::health::ProbeWhen;
use crate::liveness::{self, LivenessService};
use crate::search_index::{self, SearchIndex};
use crate::store::PgStore;
use crate::tmdb::TmdbConfig;
use crate::{daemons, discovery};

/// What the async work has from the stop signal on: open requests, every loop and the database
/// connections together.
const STOP_GRACE: Duration = Duration::from_secs(20);
/// From the stop signal to the end of the process, whatever still runs. Below the
/// `stop_grace_period` of compose.yml (30 s), after which Docker kills.
const STOP_LIMIT: Duration = Duration::from_secs(25);
/// Below this an API token could be guessed; `openssl rand -hex 32` gives 64 characters.
const TOKEN_MIN: usize = 24;

pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

/// Wait for the stop signal, or for `lost` (another program took the lock while the connection was
/// lost), and pass it on; `limit` later the process ends, whatever still runs. No deadline reaches
/// a blocking call: the runtime waits for it without a limit when `main` returns, and the merges at
/// the end of an index build can take long. Cutting one is what a kill does: `serve.lock` stays
/// marked, and the next start checks the files of the index. Returns what `lost` gave.
async fn stop_on_signal<L: std::fmt::Display>(
    lost: impl Future<Output = L>,
    stop: watch::Sender<bool>,
    limit: Duration,
) -> Option<L> {
    let lost = tokio::select! {
        _ = shutdown_signal() => None,
        holder = lost => Some(holder),
    };
    match &lost {
        None => tracing::info!("shutting down"),
        Some(holder) => tracing::error!("the lock of this server was lost: {holder}"),
    }
    let _ = stop.send(true);
    let code = i32::from(lost.is_some());
    // A thread of its own: the runtime may be the one that waits.
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        tracing::warn!("blocking work did not end in time; stopping without it");
        std::process::exit(code);
    });
    lost
}

/// Migrate, then connect (every entry point runs migrations first). In this order: the pools set
/// `transaction_timeout`, which a Postgres before 17 refuses, and the migration says what is wrong
/// with such a server. A database this program must not touch is a [`migrate::Error::Refused`]
/// in the error returned.
///
/// For whatever writes: refused while an import runs, and on what an unfinished one left.
pub async fn open_store(cfg: &Config) -> anyhow::Result<Arc<PgStore>> {
    let url = cfg.database_url()?;
    let mut conn = pools::maintenance(url)
        .await
        .context("connect to Postgres")?;
    if let Some(import) = run_lock::importing(&mut conn).await? {
        anyhow::bail!("{import}");
    }
    migrate::run(&mut conn).await?;
    guard::import_finished(&mut conn)
        .await?
        .map_err(migrate::Error::Refused)?;
    // Closed, not dropped: Postgres would log a lost connection.
    let _ = sqlx::Connection::close(conn).await;
    let pools = Pools::connect(url, cfg.db_pool)
        .await
        .context("connect to Postgres")?;
    Ok(Arc::new(PgStore::new(pools)))
}

/// The command `migrate`: the schema alone, also for an unfinished import, which a newer program may
/// have to go on with.
pub async fn migrate_only(cfg: &Config) -> anyhow::Result<()> {
    let mut conn = pools::maintenance(cfg.database_url()?)
        .await
        .context("connect to Postgres")?;
    migrate::run(&mut conn).await?;
    let _ = sqlx::Connection::close(conn).await;
    Ok(())
}

/// Open the search index and attach it to the store (D43). Its build, when one is needed, runs
/// in `index_loop`. A directory that cannot be used stops the server: without the index there is
/// no search.
pub async fn open_search_index(store: &PgStore, cfg: &Config) -> anyhow::Result<Arc<SearchIndex>> {
    let dir = cfg.search_index_dir();
    let options = search_index::Options {
        commit_every: Duration::from_secs(cfg.search_commit_secs),
        ..Default::default()
    };
    let idx = SearchIndex::open_with(store.feed(), dir.clone(), options)
        .await
        .context("MAGNETAR_SEARCH_INDEX_DIR cannot be used")?;
    let state = match (idx.is_ready(), idx.is_complete()) {
        (true, _) => "ready",
        (false, true) => "to be replaced; it answers until then",
        (false, false) => "to build",
    };
    tracing::info!("search index in {}: {state}", dir.display());
    store.attach_search_index(idx.clone());
    Ok(idx)
}

pub async fn serve(cfg: Config) -> anyhow::Result<()> {
    let token = cfg
        .api_token
        .clone()
        .filter(|t| !t.trim().is_empty())
        .context("MAGNETAR_API_TOKEN is required for serve")?;
    if token.trim().len() < TOKEN_MIN {
        tracing::warn!(
            "MAGNETAR_API_TOKEN is shorter than {TOKEN_MIN} characters: the right token is always \
             accepted, however many wrong ones came before; use a long random one"
        );
    }
    tracing::info!("{}", crate::netbudget::outbound(&cfg));
    // Worker tokens are checked before anything starts (a bad list stops the server, D96).
    let fleet = crate::fleet::Fleet::from_config(&cfg)?;
    // One program on a database (rule 27a): taken before anything is read or written, kept to the end.
    let url = cfg.database_url()?.to_string();
    let mut run_lock = match RunLock::take(&url, Role::Serve).await {
        Ok(lock) => lock,
        Err(run_lock::Error::Held(holder)) => anyhow::bail!("{holder}"),
        Err(run_lock::Error::Db(e)) => return Err(e).context("connect to Postgres"),
    };
    let store = open_store(&cfg).await?;
    let pools = store.pools().clone();
    let mut conn = pools.crawl.acquire().await?;
    if let Some(index) = guard::old_index_without_import(&mut conn, &cfg.state_dir()).await? {
        tracing::warn!(
            "this database is new, and nothing was copied into it from the database of Magnetar 2026, \
             which is still where it was. To have your torrents back, stop the server and read \
             \"Changing over from a version of 2026\" in docs/DOCKER.md or docs/LINUX.md. If you do not \
             want them, delete {} to end this message",
            index.display()
        );
    }
    drop(conn);
    daemons::apply_env(&store, &cfg).await?;
    let index = open_search_index(&store, &cfg).await?;
    if fleet.enabled() {
        tracing::info!(
            "crawl workers: {} token(s) configured, seed-check leases of {} s",
            fleet.config().tokens.len(),
            fleet.config().lease_secs
        );
    }

    let downloader = if cfg.downloads {
        match Downloader::new(cfg.download_dir(), cfg.state_dir().join("downloads")).await {
            Ok(d) => {
                tracing::info!("downloads into {}", d.output_dir.display());
                Some(Arc::new(d))
            }
            Err(e) => {
                tracing::error!("download engine disabled: {e}");
                None
            }
        }
    } else {
        None
    };

    let tmdb = match TmdbConfig::from_config(&cfg) {
        Some(c) => {
            tracing::info!(
                "TMDB on: langs {:?}, {} req/s, images in {}",
                c.langs,
                c.rps,
                c.image_dir.display()
            );
            Some(Tmdb::new(c, pools.clone())?)
        }
        None => None,
    };

    let (stop_tx, stop_rx) = watch::channel(false);
    // Every background loop is named and watched (D147): one that exits or panics before
    // shutdown is logged and makes /health answer "degraded". `spawn_job` is for the ones that
    // may end by themselves (a finished backfill, a feature switched off): only a panic counts.
    let mut daemons = crate::supervise::Daemons::new(stop_rx.clone());
    // One destination budget for every non-DHT connection of the process (D150), braked by
    // the router health probe like the DHT pacer.
    if let Some(b) = crate::netbudget::install(&cfg) {
        daemons.spawn(
            "net-budget-report",
            crate::netbudget::report_loop(b, stop_rx.clone()),
        );
    }
    // One DHT pace for the whole process (D109, D146): the seed checker's walks and its
    // tracker contacts share it, so MAGNETAR_LIVENESS_DHT_QPS is what the router sees, and the
    // health probe slows them. `serve` never crawls the DHT (D156), so MAGNETAR_DHT and
    // MAGNETAR_DHT_QPS never set this pace (`crawler = false`).
    let dht_pacer = crate::dht::shared_pacer(&cfg, false, true);
    // One router health probe for the process too: it brakes the walks from the start.
    let dht_health = dht_pacer
        .clone()
        .map(|p| crate::dht::health::HealthHub::new(Some(p)));
    if let Some(p) = dht_pacer.clone() {
        let stop = stop_rx.clone();
        daemons.spawn("dht-pacer", async move { p.run(stop).await });
    }
    // Crawl map (D101–D105): counters by country / network; the database loads in the
    // background (download on first start), the map says "missing" meanwhile.
    let geo_cfg = cfg.geo_config(cfg.state_dir().join("geoip"));
    let crawlmap = Arc::new(
        CrawlMap::new(geo_cfg.mode, crawlmap::NODE_BITS_SERVER).with_relay_recheck(cfg.nostr_crawl),
    );
    // The walks of this process (attributes, classification, `dht_seen`, the anime matcher, and
    // the probe queue, which is filled only when a worker asks for a lease).
    let jobs = Jobs::new(pools.crawl.clone(), stop_rx.clone());
    let fleet = Arc::new(fleet.with_probe_filler(Filler::new(pools.crawl.clone(), jobs.clone())));
    let state = AppState::new(store.clone(), &token)
        .with_crawlmap(crawlmap.clone())
        .with_shutdown(stop_rx.clone())
        .with_downloader(downloader.clone())
        .with_tmdb(tmdb.clone())
        .with_fleet(fleet)
        .with_daemon_health(daemons.health())
        .with_web(
            cfg.web_ui
                .then(|| Arc::new(crate::web::WebState::from_config(&cfg))),
        )
        .with_liveness(Arc::new(LivenessService::new(
            liveness::liveness_config(&cfg, dht_pacer.clone()),
            cfg.liveness_local,
        )));
    let cfg = Arc::new(cfg);
    // D118: with MAGNETAR_NOSTR_CRAWL=false no relay is contacted (crawl, indexer metadata,
    // NIP-66 discovery); the saved-search notifier, which lives in the crawl loop, runs alone.
    let nostr = daemons::nostr_loops(&cfg);
    if nostr.crawl {
        daemons.spawn(
            "nostr-crawler",
            daemons::crawler_loop(
                store.clone(),
                cfg.clone(),
                state.crawler.clone(),
                stop_rx.clone(),
            ),
        );
    }
    if nostr.discovery {
        daemons.spawn_job(
            "nip66-discovery",
            discovery::discovery_loop(store.clone(), cfg.clone(), stop_rx.clone()),
        );
    }
    if nostr.notify_alone {
        tracing::info!(
            "Nostr relay crawl off (MAGNETAR_NOSTR_CRAWL=false): no relay crawl, indexer \
             metadata or NIP-66 discovery; saved-search notifications still run"
        );
        daemons.spawn(
            "notify",
            daemons::notify_loop(store.clone(), cfg.clone(), stop_rx.clone()),
        );
    }
    daemons.spawn(
        "liveness",
        liveness::liveness_loop(
            store.clone(),
            state.liveness.clone(),
            cfg.clone(),
            stop_rx.clone(),
        ),
    );
    daemons.spawn("trust", daemons::trust_loop(store.clone(), stop_rx.clone()));
    daemons.spawn(
        "enrich",
        db::enrich::enrich_loop(
            pools.crawl.clone(),
            url.clone(),
            cfg.clone(),
            stop_rx.clone(),
        ),
    );
    daemons.spawn_job("attrs-backfill", jobs.clone().finish(Attrs::default()));
    // The verdicts of a rule set that changed: only with a block list (D53).
    match crate::dht::screen::global_screen() {
        Some(screen) => {
            let store = store.clone();
            let walk = Reclassify::new(screen).when_forgotten(move || store.wake_search_index());
            daemons.spawn_job("dht-reclassify", jobs.clone().finish(walk));
        }
        None => tracing::warn!("DHT re-classification skipped: no blocklist loaded"),
    }
    daemons.spawn(
        "dht-seen-prune",
        db::triage::prune_loop(
            jobs.clone(),
            pools.crawl.clone(),
            cfg.dht_seen_max_rows,
            stop_rx.clone(),
        ),
    );
    // Nothing else folds the counters: without it `counter_deltas` only grows.
    daemons.spawn(
        "stats",
        db::stats::stats_loop(pools.crawl.clone(), stop_rx.clone()),
    );
    daemons.spawn_job(
        "anime",
        db::enrich_anime::anime_loop(jobs, pools.crawl.clone(), cfg.clone(), stop_rx.clone()),
    );
    if let Some(hub) = dht_health.clone() {
        let when = if cfg.liveness_dht() {
            ProbeWhen::Always
        } else {
            ProbeWhen::Sending
        };
        daemons.spawn_job(
            "router-health",
            crate::dht::health::health_loop(
                crate::dht::health::parse_targets(&cfg.dht_probe),
                hub,
                when,
                stop_rx.clone(),
            ),
        );
    }
    daemons.spawn_job(
        "crawlmap-refresh",
        crawlmap::refresh_loop(crawlmap.clone(), geo_cfg.clone(), stop_rx.clone()),
    );
    {
        let (liveness, fleet) = (state.liveness.clone(), state.fleet.clone());
        daemons.spawn(
            "crawlmap-server",
            db::crawlmap::server_loop(
                crawlmap.clone(),
                pools.crawl.clone(),
                move || api::crawl_machines(&liveness, &fleet, magnetar_core::now()),
                stop_rx.clone(),
            ),
        );
    }
    daemons.spawn(
        "search-index",
        search_index::index_loop(store.feed().clone(), index, stop_rx.clone()),
    );
    match &tmdb {
        Some(t) => {
            for w in t.spawn_workers(stop_rx.clone()) {
                daemons.adopt("tmdb-worker", w);
            }
            daemons.spawn(
                "tmdb-prefetch",
                tmdb::prefetch_loop(t.clone(), stop_rx.clone()),
            );
            daemons.spawn(
                "tmdb-backfill",
                tmdb::backfill_loop(t.clone(), stop_rx.clone()),
            );
        }
        // What an earlier run fetched with a token still has to go after 6 months.
        None => daemons.spawn(
            "tmdb-purge",
            tmdb::purge_loop(pools.crawl.clone(), stop_rx.clone()),
        ),
    }

    let listener = tokio::net::TcpListener::bind(cfg.bind)
        .await
        .with_context(|| format!("bind {}", cfg.bind))?;
    tracing::info!(
        "magnetar-server {} listening on {}",
        magnetar_core::VERSION,
        cfg.bind
    );
    let stopping = tokio::spawn(async move {
        let taken = stop_on_signal(run_lock.hold(), stop_tx, STOP_LIMIT).await;
        // The lock goes back when everything below is done.
        (run_lock, taken)
    });
    let deadline = serve_http(listener, api::router(state), stop_rx, STOP_GRACE).await?;
    daemons.join(deadline).await;
    // Downloads are not paused here: librqbit persists them as running and resumes on start.
    drop(downloader);
    // Waits for the connections in use, which a loop that did not stop still holds.
    let closed = async { tokio::join!(pools.user.close(), pools.crawl.close()) };
    let _ = tokio::time::timeout_at(deadline, closed).await;
    let (run_lock, taken) = stopping.await.context("the task that waits for the stop")?;
    drop(run_lock);
    match taken {
        None => Ok(()),
        Some(holder) => anyhow::bail!("stopped: the lock of this server was lost. {holder}"),
    }
}

/// Answer requests until the stop, then finish the open ones: until `grace` after the stop at
/// most, so that a slow client cannot use up the time of the loops. Returns that deadline.
async fn serve_http(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    stop: watch::Receiver<bool>,
    grace: Duration,
) -> std::io::Result<Instant> {
    let (mut graceful, mut stopped) = (stop.clone(), stop);
    let server = axum::serve(listener, router)
        .with_graceful_shutdown(async move { daemons::stop_requested(&mut graceful).await });
    let mut server = std::pin::pin!(server.into_future());
    tokio::select! {
        r = &mut server => return r.map(|()| Instant::now() + grace),
        _ = daemons::stop_requested(&mut stopped) => {}
    }
    let deadline = Instant::now() + grace;
    match tokio::time::timeout_at(deadline, server).await {
        Ok(r) => r?,
        Err(_) => tracing::warn!("open requests did not end in time"),
    }
    Ok(deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// A request that never ends does not hold up the stop.
    #[tokio::test]
    async fn an_open_request_cannot_outlast_the_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, mut seen) = tokio::sync::mpsc::channel(1);
        let hang = move || async move {
            let _ = seen_tx.send(()).await;
            std::future::pending::<()>().await
        };
        let router = axum::Router::new().route("/", axum::routing::get(hang));
        let (stop_tx, stop) = watch::channel(false);
        let grace = Duration::from_millis(300);
        let server = tokio::spawn(serve_http(listener, router, stop, grace));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n")
            .await
            .unwrap();
        seen.recv().await.unwrap();
        let asked = Instant::now();
        stop_tx.send(true).unwrap();
        let deadline = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the open request held up the stop")
            .unwrap()
            .unwrap();
        assert!(deadline >= asked + grace && deadline <= Instant::now());
    }

    /// Nor does blocking work, which no async deadline reaches. The process ends, so the test
    /// runs itself once more as a child.
    #[cfg(unix)]
    #[test]
    fn blocking_work_cannot_outlast_the_limit() {
        const CHILD: &str = "MAGNETAR_TEST_STOP_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(60)));
                let (stop_tx, mut stop) = watch::channel(false);
                let never = std::future::pending::<&str>();
                tokio::spawn(stop_on_signal(never, stop_tx, Duration::from_millis(500)));
                // Until the signal is listened for.
                tokio::time::sleep(Duration::from_millis(500)).await;
                // SAFETY: raise only sends a signal to this process.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
                daemons::stop_requested(&mut stop).await;
            });
            drop(rt); // as at the end of `main`: waits for the blocking work
            return;
        }
        let me = "server::tests::blocking_work_cannot_outlast_the_limit";
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", me])
            .env(CHILD, "1")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            if started.elapsed() > Duration::from_secs(20) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("the blocking work held up the stop");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(status.success(), "{status}");
        // It got as far as the limit: 500 ms before the signal and 500 ms after it.
        assert!(started.elapsed() >= Duration::from_secs(1));
    }
}
