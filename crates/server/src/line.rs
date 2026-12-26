//! What kind of line a worker crawls from (`MAGNETAR_LINE`): one name for a set of limits
//! ([`magnetar_core::linebudget`]) and rates. A worker without one does not crawl: what is safe
//! depends on the router, which it cannot see.
//!
//! A setting given explicitly wins over the profile's. The figures are computed from one router
//! that broke and one line that held, not measured on others (UNVERIFIED).

use magnetar_core::linebudget::{Limits, SERVICE_ENTRY_SECS};

use crate::config::{Config, DhtMode};
use crate::worker::Fatal;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Line {
    /// Nothing said: no crawl.
    #[default]
    Unset,
    /// A small consumer router, shared with a household and a torrent client.
    Home,
    /// A line with a router that holds more, shared with other services.
    Shared,
    /// No router with a table on the way (a server with its own address): no limit.
    Direct,
    /// No crawl, on purpose.
    Off,
}

/// `MAGNETAR_LINE`, as clap reads it; blank (an empty compose variable) is unset.
pub fn parse(s: &str) -> Result<Line, String> {
    Ok(match s.trim().to_ascii_lowercase().as_str() {
        "" => Line::Unset,
        "home" => Line::Home,
        "shared" => Line::Shared,
        "direct" => Line::Direct,
        "off" => Line::Off,
        _ => return Err("one of home, shared, direct, off".into()),
    })
}

impl Line {
    pub fn as_str(self) -> &'static str {
        match self {
            Line::Unset => "unset",
            Line::Home => "home",
            Line::Shared => "shared",
            Line::Direct => "direct",
            Line::Off => "off",
        }
    }

    pub fn crawls(self) -> bool {
        matches!(self, Line::Home | Line::Shared | Line::Direct)
    }

    fn profile(self) -> Profile {
        match self {
            Line::Shared => SHARED,
            Line::Direct => Profile::default(),
            // Seed checks run without a crawl too, and nothing is known of the line then.
            Line::Home | Line::Unset | Line::Off => HOME,
        }
    }
}

/// None: no limit, or the setting's own default.
#[derive(Clone, Copy, Debug, Default)]
struct Profile {
    dests: Option<u32>,
    entries: Option<u32>,
    net_dests: Option<u32>,
    net_flows: Option<u32>,
    qps: Option<u32>,
    tcp_rate: Option<u32>,
    tcp_max: Option<u32>,
    fetches: Option<u32>,
}

const HOME_NET_DESTS: u32 = 128;
const HOME_NET_FLOWS: u32 = 5;

/// A quarter of the 4 096 route-cache entries of the router that broke, and of its 16 384
/// connection entries: a torrent client with 1 000 connections, a main server and the household
/// share the rest. 1 024 destinations in 300 s are 3.4 new ones a second; several queries go to
/// each, so the query rate is higher.
const HOME: Profile = Profile {
    dests: Some(1024),
    entries: Some(4096),
    net_dests: Some(HOME_NET_DESTS),
    net_flows: Some(HOME_NET_FLOWS),
    qps: Some(10),
    tcp_rate: Some(3),
    tcp_max: Some(50),
    fetches: Some(8),
};

/// The highest limits that ran clean on such a line, for two hours beside a server
/// (docs/BASELINE.md); nothing above them was measured. Trackers and server calls keep a quarter
/// of the destinations and 1 200 of the entries, less than the half that [`limits`] accepts.
const SHARED: Profile = Profile {
    dests: Some(4096),
    entries: Some(4096),
    net_dests: Some(1024),
    net_flows: Some(10),
    qps: Some(40),
    tcp_rate: Some(12),
    tcp_max: Some(200),
    fetches: Some(32),
};

/// Contacts no setting counts among trackers and server calls: the health probes' addresses.
const PROBED: u32 = 8;

/// The worker's configuration with what the profile says filled in where nothing is set, and no
/// crawl when the line does not allow one.
pub fn resolve(cfg: &Config) -> Config {
    let p = cfg.line.profile();
    let mut cfg = cfg.clone();
    if !cfg.line.crawls() {
        cfg.dht = DhtMode::Off;
    }
    cfg.liveness_dht.get_or_insert(true);
    for (set, profile) in [
        (&mut cfg.line_dests, p.dests),
        (&mut cfg.line_entries, p.entries),
        (&mut cfg.net_dests, p.net_dests),
        (&mut cfg.net_flows, p.net_flows),
        (&mut cfg.dht_qps, p.qps),
        (&mut cfg.dht_tcp_rate, p.tcp_rate),
        (&mut cfg.dht_tcp_max, p.tcp_max),
        (&mut cfg.dht_fetch_concurrency, p.fetches),
    ] {
        *set = set.or(profile);
    }
    if !cfg.line.crawls() {
        // The former defaults (1024 and 20) are too much for the limits nobody asked for here.
        // Seed checks must go on, so they get what fits.
        let half = |max: Option<u32>| on(max).map_or(u32::MAX, |max| max / 2);
        let dests = half(cfg.line_dests).saturating_sub(PROBED).max(1);
        if cfg.net_dests() > dests {
            cfg.net_dests = Some(dests.min(HOME_NET_DESTS));
        }
        let flows = (half(cfg.line_entries) / SERVICE_ENTRY_SECS).max(1);
        if cfg.net_flows() > flows {
            cfg.net_flows = Some(flows.min(HOME_NET_FLOWS));
        }
    }
    cfg
}

fn on(limit: Option<u32>) -> Option<u32> {
    limit.filter(|n| *n > 0)
}

/// The limits of `cfg`, which is `asked` [`resolve`]d. None: no limit at all. An error when trackers
/// and server calls would get most of it: no restart can change that.
pub fn limits(asked: &Config, cfg: &Config) -> Result<Option<Limits>, Fatal> {
    let l = Limits {
        dests: on(cfg.line_dests),
        entries: on(cfg.line_entries),
        service_dests: cfg.net_dests().saturating_add(PROBED),
        service_entries: cfg.net_flows().saturating_mul(SERVICE_ENTRY_SECS),
    };
    let dests = (l.dests, asked.line_dests, l.service_dests);
    let entries = (l.entries, asked.line_entries, l.service_entries);
    for (name, (max, set, kept), by, n) in [
        ("DESTS", dests, "MAGNETAR_NET_DESTS", cfg.net_dests()),
        ("ENTRIES", entries, "MAGNETAR_NET_FLOWS", cfg.net_flows()),
    ] {
        let Some(max) = max.filter(|max| kept > max / 2) else {
            continue;
        };
        let from = match set {
            Some(_) => String::new(),
            None => format!(" (the limit of MAGNETAR_LINE={})", cfg.line.as_str()),
        };
        return Err(Fatal(format!(
            "MAGNETAR_LINE_{name}={max}{from} leaves too little for the worker: {kept} are kept \
             for trackers and server calls because of {by}={n}; lower {by} or raise \
             MAGNETAR_LINE_{name}"
        )));
    }
    Ok((l.dests.is_some() || l.entries.is_some()).then_some(l))
}

/// Say why no crawl starts, when one was asked for. `cfg` is what was asked for, before
/// [`resolve`].
pub fn log_no_crawl(cfg: &Config) {
    if cfg.dht != DhtMode::Off && !cfg.line.crawls() {
        match cfg.line {
            Line::Off => tracing::warn!("worker: no DHT crawl (MAGNETAR_LINE=off)"),
            _ => tracing::error!(
                "worker: the DHT crawl does NOT start: MAGNETAR_LINE is not set, and a crawl can \
                 take a small router down. Set it to `home` (a consumer router: about 1024 \
                 destinations per 300 s), `shared` (a router that holds more, shared with other \
                 services: about 4096) or `direct` (no limit: only without a home router)"
            ),
        }
    }
}

/// Say what the line allows. `cfg` is `asked` [`resolve`]d.
pub fn log(asked: &Config, cfg: &Config, limits: Option<Limits>) {
    for (name, set, used) in [
        ("DESTS", asked.net_dests, cfg.net_dests()),
        ("FLOWS", asked.net_flows, cfg.net_flows()),
    ] {
        if let Some(set) = set.filter(|n| *n != used) {
            tracing::warn!(
                "worker: MAGNETAR_NET_{name}={set} is too much for this line (MAGNETAR_LINE is \
                 {}); {used} is used",
                cfg.line.as_str()
            );
        }
    }
    let n = |n: Option<u32>| n.map_or("no limit".to_string(), |n| n.to_string());
    match limits {
        Some(l) => tracing::info!(
            "worker: line {}: destinations per 300 s: {}, router entries: {}; {} and {} of them \
             are kept for trackers and server calls",
            cfg.line.as_str(),
            n(l.dests),
            n(l.entries),
            l.service_dests,
            l.service_entries
        ),
        None => tracing::warn!(
            "worker: line {}: nothing limits what this worker costs its line",
            cfg.line.as_str()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Cli;
    use clap::Parser;

    fn cfg(args: &[&str]) -> Config {
        let mut v = vec!["magnetar-server"];
        v.extend(args);
        v.push("worker");
        Cli::try_parse_from(v).unwrap().config
    }

    /// What was asked for, resolved, and its limits.
    fn limits_of(args: &[&str]) -> Result<Option<Limits>, Fatal> {
        let asked = cfg(args);
        limits(&asked, &resolve(&asked))
    }

    #[test]
    fn without_a_profile_nothing_crawls() {
        for args in [
            &["--dht", "aggressive"][..],
            &["--dht", "polite", "--line", ""],
            &["--dht", "polite", "--line", "off"],
        ] {
            let c = resolve(&cfg(args));
            assert_eq!(c.dht, DhtMode::Off, "{args:?}");
            // What still runs (seed checks) keeps to the smallest line.
            let l = limits_of(args).unwrap().unwrap();
            assert_eq!((l.dests, l.entries), (Some(1024), Some(4096)));
        }
        for name in ["home", "shared", "direct", " Home "] {
            let c = resolve(&cfg(&["--dht", "polite", "--line", name]));
            assert_eq!(c.dht, DhtMode::Polite, "{name}");
        }
        assert!(Cli::try_parse_from(["magnetar-server", "--line", "fast", "worker"]).is_err());
    }

    #[test]
    fn profiles_fill_in_what_is_not_set() {
        let c = resolve(&cfg(&["--line", "home"]));
        assert_eq!((c.dht_qps, c.dht_tcp_rate), (Some(10), Some(3)));
        assert_eq!((c.net_dests(), c.net_flows()), (128, 5));
        let l = limits_of(&["--line", "home"]).unwrap().unwrap();
        assert_eq!((l.service_dests, l.service_entries), (136, 600));

        let c = resolve(&cfg(&["--line", "shared"]));
        assert_eq!((c.dht_qps, c.dht_tcp_rate), (Some(40), Some(12)));
        assert_eq!(
            (c.dht_tcp_max, c.dht_fetch_concurrency),
            (Some(200), Some(32))
        );
        assert_eq!((c.net_dests(), c.net_flows()), (1024, 10));
        // `limits` refuses a share for trackers above half of a limit: this one fits.
        let l = limits_of(&["--line", "shared"]).unwrap().unwrap();
        assert_eq!((l.dests, l.entries), (Some(4096), Some(4096)));
        assert_eq!((l.service_dests, l.service_entries), (1032, 1200));

        let c = resolve(&cfg(&["--line", "direct"]));
        assert_eq!(limits_of(&["--line", "direct"]).unwrap(), None);
        assert_eq!((c.dht_qps, c.net_dests()), (None, 1024));
    }

    #[test]
    fn explicit_settings_win() {
        let args = [
            "--line=home",
            "--dht-qps=7",
            "--line-dests=600",
            "--line-entries=0",
            "--net-dests=50",
        ];
        let c = resolve(&cfg(&args));
        assert_eq!((c.dht_qps, c.dht_tcp_rate), (Some(7), Some(3)));
        let l = limits_of(&args).unwrap().unwrap();
        assert_eq!((l.dests, l.entries, l.service_dests), (Some(600), None, 58));
        // A direct line may have a limit too.
        let l = limits_of(&["--line=direct", "--line-entries=50000"]);
        assert_eq!(l.unwrap().unwrap().entries, Some(50_000));
    }

    /// The error names the setting to change, and says where a limit nobody set comes from.
    #[test]
    fn a_line_too_small_for_its_own_trackers_is_an_error() {
        let e = |args: &[&str]| limits_of(args).unwrap_err().to_string();
        let home = e(&["--line=home", "--net-dests=1024"]);
        assert!(home.contains("MAGNETAR_NET_DESTS=1024"), "{home}");
        assert!(home.contains("the limit of MAGNETAR_LINE=home"), "{home}");
        let shared = e(&["--line=shared", "--net-flows=100"]);
        assert!(shared.contains("MAGNETAR_NET_FLOWS=100"), "{shared}");
        let own = e(&["--line=home", "--line-dests=200"]);
        assert!(!own.contains("the limit of"), "{own}");
    }

    /// Without a crawl the same settings must not stop the seed checks: a worker that had the
    /// former defaults in its file did not start any more.
    #[test]
    fn without_a_crawl_the_former_defaults_are_lowered() {
        let args = ["--dht=aggressive", "--net-dests=1024", "--net-flows=20"];
        for line in ["--line=", "--line=off"] {
            let args = [&args[..], &[line]].concat();
            let c = resolve(&cfg(&args));
            assert_eq!((c.net_dests(), c.net_flows()), (128, 5));
            let l = limits_of(&args).unwrap().unwrap();
            assert_eq!((l.service_dests, l.service_entries), (136, 600));
        }
        // What fits is left alone, and own limits are kept.
        let c = resolve(&cfg(&["--net-dests=300", "--net-flows=8"]));
        assert_eq!((c.net_dests(), c.net_flows()), (300, 8));
        let l = limits_of(&["--line-dests=100", "--line-entries=500"]);
        let l = l.unwrap().unwrap();
        assert_eq!((l.service_dests, l.service_entries), (50, 240));
        let c = resolve(&cfg(&["--line-dests=0", "--net-dests=1024"]));
        assert_eq!(c.net_dests(), 1024);
    }
}
