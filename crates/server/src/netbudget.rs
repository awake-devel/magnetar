//! Installs the process destination budget (D150, `magnetar_core::netbudget`) from the config
//! and reports it.

use std::sync::Arc;
use std::time::Duration;

use magnetar_core::netbudget::{self, BudgetConfig, DestBudget};
use tokio::sync::watch;

use crate::config::Config;

/// How often waits and refusals are summarised in the log (only when there were some).
pub const REPORT_EVERY: Duration = Duration::from_secs(600);

/// Install the budget unless `MAGNETAR_NET_DESTS=0`; returns it when installed.
pub fn install(cfg: &Config) -> Option<Arc<DestBudget>> {
    if cfg.net_dests() == 0 {
        tracing::warn!(
            "destination budget off (MAGNETAR_NET_DESTS=0): outbound connections other than \
             the DHT have no shared limit"
        );
        return None;
    }
    let b = Arc::new(DestBudget::new(BudgetConfig::new(
        cfg.net_dests() as usize,
        f64::from(cfg.net_flows()),
    )));
    if !netbudget::install(b.clone()) {
        return netbudget::global().cloned();
    }
    tracing::info!(
        "destination budget: {} public destinations per 300 s, {} new connections/s (D150; \
         trackers, relays and HTTP; a worker's DHT, metadata and probe traffic has its line's limits)",
        cfg.net_dests(),
        cfg.net_flows()
    );
    if cfg.downloads {
        tracing::warn!(
            "MAGNETAR_DOWNLOADS=true: librqbit's DHT, trackers and peers are NOT under the \
             destination budget or any pace (CLAUDE.md network safety)"
        );
    }
    Some(b)
}

/// What `serve` connects to on its own, for one line of the log at start: what is under the
/// destination budget, and what is not.
pub fn outbound(cfg: &Config) -> String {
    let list = |names: &[(bool, &str)]| {
        let on: Vec<&str> = names.iter().filter(|n| n.0).map(|n| n.1).collect();
        if on.is_empty() {
            "nothing".into()
        } else {
            on.join(", ")
        }
    };
    let nostr = crate::daemons::nostr_loops(cfg);
    let within = list(&[
        (true, "trackers (seed checks)"),
        (nostr.crawl, "Nostr relays"),
        (nostr.discovery, "NIP-66 discovery"),
        (cfg.imdb, "IMDb datasets"),
        (cfg.anime_db, "anime datasets"),
        (
            cfg.tmdb_token
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty()),
            "TMDB",
        ),
        (
            cfg.geoip != crate::geo::GeoMode::Off && cfg.geoip_download,
            "DB-IP databases",
        ),
    ]);
    let probe = !crate::dht::health::parse_targets(&cfg.dht_probe).is_empty();
    let outside = list(&[
        (cfg.liveness_dht(), "DHT walks of seed checks (own pace)"),
        (cfg.downloads, "librqbit downloads (NO limit)"),
        (probe, "router health probe"),
    ]);
    let budget = if cfg.net_dests() == 0 {
        "no destination budget (MAGNETAR_NET_DESTS=0)"
    } else {
        "under the destination budget"
    };
    format!("outbound connections, {budget}: {within}; outside it: {outside}")
}

/// Log a summary every [`REPORT_EVERY`] when connections waited or were refused.
pub async fn report_loop(b: Arc<DestBudget>, mut stop: watch::Receiver<bool>) {
    let mut last = b.stats();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(REPORT_EVERY) => {}
            _ = crate::daemons::stop_requested(&mut stop) => return,
        }
        let now = b.stats();
        let (waited, refused) = (now.waited - last.waited, now.refused - last.refused);
        if waited > 0 || refused > 0 {
            let (dests, rate) = b.limits();
            tracing::warn!(
                "destination budget: {waited} connection(s) waited and {refused} were refused \
                 in {} min ({} destinations now, limits {dests} per 300 s and {rate:.1}/s, brake \
                 level {})",
                REPORT_EVERY.as_secs() / 60,
                now.dests_now,
                b.level()
            );
        }
        last = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn the_start_line_names_what_is_on() {
        let line = |args: &[&str]| {
            let args = [&["magnetar-server"], args, &["serve"]].concat();
            outbound(&crate::config::Cli::try_parse_from(args).unwrap().config)
        };
        let d = line(&[]);
        assert!(d.contains("under the destination budget: trackers (seed checks), Nostr relays,"));
        assert!(d.ends_with("; outside it: router health probe"), "{d}");
        let quiet = [
            "--nostr-crawl",
            "false",
            "--imdb",
            "false",
            "--anime-db",
            "false",
            "--geoip",
            "off",
            "--dht-probe",
            "off",
        ];
        assert_eq!(
            line(&quiet),
            "outbound connections, under the destination budget: trackers (seed checks); \
             outside it: nothing"
        );
        let loud = line(&["--downloads", "true", "--liveness-dht", "true"]);
        assert!(loud.contains("DHT walks") && loud.contains("librqbit downloads (NO limit)"));
        assert!(line(&["--net-dests", "0"]).contains("no destination budget"));
    }
}
