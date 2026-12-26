//! Resource brake of a worker (D100): small machines (a Raspberry Pi with 905 MB, whose
//! connection-tracking table holds 7680 entries) must slow down before they swap or drop
//! packets. Every 5 s it reads `/proc/meminfo` (MemAvailable), the process RSS and
//! `nf_conntrack_count / nf_conntrack_max`.
//!
//! - Memory pressure pauses DHT discovery and new seed-check leases and halves KRPC and TCP
//!   rates until it is gone (50 MB above the free floor, 90 % of the RSS ceiling).
//! - This machine's own table over 90 % full halves the rates until it is under 80 %.
//! - **Over an absolute number of entries** ([`Limits::ceiling`]) all new work pauses: sampling,
//!   peer lookups, fetches, probes and seed-check leases, until the count is under 80 % of it.
//!   The table that breaks is the home router's, which nobody can read; this machine's is the
//!   nearest thing, and 90 % of 262 144 never came while the house's DNS failed at 45 000. The
//!   same pause follows the DNS loss probe ([`super::dns_probe`]), and holds the start while
//!   that probe measures the line, and after a restart until the addresses of the run before have
//!   left the router's window ([`super::restart`]).
//!
//! What is in flight at a pause finishes, at half the rate; the full rate is back with the
//! release. Pure decision in [`Governor::next`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use magnetar_core::api::WorkerNetState;
use tokio::time::Instant;

pub const EVERY: Duration = Duration::from_secs(5);
const FREE_HYSTERESIS_MB: f64 = 50.0;
const CONNTRACK_HIGH: f64 = 0.9;
const CONNTRACK_LOW: f64 = 0.8;
/// The ceiling without `MAGNETAR_CONNTRACK_CEILING`: half the table, and never more than this.
/// A home router with 16 384 entries then keeps about 4 400 for the rest of the
/// house, a torrent client's 1 000 connections (and as many closing) included.
pub const CEILING_MAX: u64 = 12_000;
/// Work resumes under this share of the ceiling (entries take 30–180 s to expire).
const CEILING_LOW: f64 = 0.8;
/// [`Governor::paused`] while the DNS probe measures its first baseline.
const LEARNING: &str = "dns_baseline";
/// [`Governor::paused`] while the line budget is held after a restart ([`super::restart`]).
pub const RESTART: &str = "restart";
/// A pause this long is said again: another program may hold the entries.
const STILL_PAUSED: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reading {
    pub mem_available_mb: Option<f64>,
    pub rss_mb: Option<f64>,
    /// `nf_conntrack_count` and `nf_conntrack_max` (None without netfilter conntrack).
    pub conntrack: Option<(u64, u64)>,
}

fn kb_field(text: &str, field: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with(field))?;
    line.split_whitespace().nth(1)?.parse::<f64>().ok()
}

fn read_num(path: &str) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub fn read() -> Reading {
    let mem = std::fs::read_to_string("/proc/meminfo").ok();
    let status = std::fs::read_to_string("/proc/self/status").ok();
    let ct = match (
        read_num("/proc/sys/net/netfilter/nf_conntrack_count"),
        read_num("/proc/sys/net/netfilter/nf_conntrack_max"),
    ) {
        (Some(c), Some(m)) if m > 0 => Some((c, m)),
        _ => None,
    };
    Reading {
        mem_available_mb: mem
            .as_deref()
            .and_then(|m| kb_field(m, "MemAvailable:"))
            .map(|k| k / 1024.0),
        rss_mb: status
            .as_deref()
            .and_then(|s| kb_field(s, "VmRSS:"))
            .map(|k| k / 1024.0),
        conntrack: ct,
    }
}

/// Limits; 0 = that check off.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub min_free_mb: u64,
    pub rss_max_mb: u64,
    /// `MAGNETAR_CONNTRACK_CEILING`; None = from the table's size.
    pub conntrack_ceiling: Option<u64>,
}

impl Limits {
    /// The entries that pause new work on a table of `max`; None = never.
    pub fn ceiling(&self, max: u64) -> Option<u64> {
        match self.conntrack_ceiling {
            Some(0) => None,
            Some(n) => Some(n),
            None => Some((max / 2).clamp(1, CEILING_MAX)),
        }
    }
}

/// What the readings say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    /// Memory.
    pub pressure: bool,
    /// This machine's table is nearly full.
    pub conntrack_full: bool,
    /// More entries than the ceiling.
    pub over_ceiling: bool,
}

/// Pauses since the start.
#[derive(Debug, Default)]
struct Pauses {
    since: Option<Instant>,
    said: Option<Instant>,
    count: u64,
    total: Duration,
}

#[derive(Debug, Default)]
struct Last {
    reading: Reading,
    ceiling: Option<u64>,
    dns_loss: Option<f64>,
}

/// Shared state: read by the seed-check loop and the DHT pipeline.
#[derive(Debug, Default)]
pub struct Governor {
    pressure: AtomicBool,
    conntrack: AtomicBool,
    over_ceiling: AtomicBool,
    loss: AtomicBool,
    learning: AtomicBool,
    last: Mutex<Last>,
    pauses: Mutex<Pauses>,
}

impl Governor {
    pub fn pressure(&self) -> bool {
        self.pressure.load(Ordering::Relaxed)
    }

    /// Connection tracking nearly full: brake the rates (memory may be fine).
    pub fn conntrack_full(&self) -> bool {
        self.conntrack.load(Ordering::Relaxed)
    }

    /// Why no new work may start now: `conntrack` (over the ceiling), `dns_loss`, `restart` (the
    /// window of the run before, [`super::restart`]) or `dns_baseline` (the first minute,
    /// [`super::dns_probe::start`]).
    pub fn paused(&self) -> Option<&'static str> {
        if self.over_ceiling.load(Ordering::Relaxed) {
            Some("conntrack")
        } else if self.loss.load(Ordering::Relaxed) {
            Some("dns_loss")
        } else if magnetar_core::netledger::global().held().is_some() {
            Some(RESTART)
        } else if self.learning.load(Ordering::Relaxed) {
            Some(LEARNING)
        } else {
            None
        }
    }

    /// Anything that slows the worker down.
    pub fn slowed(&self) -> bool {
        self.pressure() || self.conntrack_full() || self.paused().is_some()
    }

    pub fn last(&self) -> Reading {
        self.last.lock().unwrap().reading
    }

    pub fn dns_loss(&self) -> Option<f64> {
        self.last.lock().unwrap().dns_loss
    }

    /// Pauses so far, the present one included, and their total length. The holds before the
    /// start (`restart`, `dns_baseline`) are none.
    pub fn pauses(&self, now: Instant) -> (u64, Duration) {
        let p = self.pauses.lock().unwrap();
        let running = p
            .since
            .map_or(Duration::ZERO, |s| now.saturating_duration_since(s));
        (p.count, p.total + running)
    }

    /// The heartbeat's and the report's network section.
    pub fn net_state(&self) -> WorkerNetState {
        let (pauses, paused_for) = self.pauses(Instant::now());
        let l = self.last.lock().unwrap();
        WorkerNetState {
            ledger: magnetar_core::netledger::global().state(),
            line: magnetar_core::netledger::global().line_state(),
            conntrack: l.reading.conntrack.map(|(n, _)| n),
            conntrack_max: l.reading.conntrack.map(|(_, m)| m),
            conntrack_ceiling: l.ceiling,
            dns_loss: l.dns_loss,
            paused: self.paused().map(str::to_string),
            pauses,
            paused_secs: paused_for.as_secs(),
        }
    }

    /// The next verdict from the current one and a reading. What cannot be read is fine.
    pub fn next(lim: Limits, r: Reading, was: Verdict) -> Verdict {
        let free_low = lim.min_free_mb > 0
            && r.mem_available_mb.is_some_and(|m| {
                let floor = lim.min_free_mb as f64;
                if was.pressure {
                    m < floor + FREE_HYSTERESIS_MB
                } else {
                    m < floor
                }
            });
        let rss_high = lim.rss_max_mb > 0
            && r.rss_mb.is_some_and(|m| {
                let ceil = lim.rss_max_mb as f64;
                if was.pressure {
                    m > ceil * 0.9
                } else {
                    m > ceil
                }
            });
        let conntrack_full = r.conntrack.is_some_and(|(n, max)| {
            let high = if was.conntrack_full {
                CONNTRACK_LOW
            } else {
                CONNTRACK_HIGH
            };
            n as f64 > max as f64 * high
        });
        let over_ceiling = r.conntrack.is_some_and(|(n, max)| {
            lim.ceiling(max).is_some_and(|c| {
                if was.over_ceiling {
                    n as f64 > c as f64 * CEILING_LOW
                } else {
                    n >= c
                }
            })
        });
        Verdict {
            pressure: free_low || rss_high,
            conntrack_full,
            over_ceiling,
        }
    }

    pub fn update(&self, lim: Limits, r: Reading, now: Instant) -> Verdict {
        let was = Verdict {
            pressure: self.pressure(),
            conntrack_full: self.conntrack_full(),
            over_ceiling: self.over_ceiling.load(Ordering::Relaxed),
        };
        let v = Self::next(lim, r, was);
        if v.pressure != was.pressure {
            if v.pressure {
                tracing::warn!(
                    "worker: memory pressure (available {:.0} MB, RSS {:.0} MB): pausing discovery and new leases, halving rates",
                    r.mem_available_mb.unwrap_or(-1.0),
                    r.rss_mb.unwrap_or(-1.0)
                );
            } else {
                tracing::info!("worker: memory pressure over");
            }
        }
        let (count, max) = r.conntrack.unwrap_or_default();
        if v.conntrack_full != was.conntrack_full {
            if v.conntrack_full {
                tracing::warn!(
                    "worker: connection tracking {:.0} % full: halving rates",
                    count as f64 / max as f64 * 100.0
                );
            } else {
                tracing::info!("worker: connection tracking back under 80 %");
            }
        }
        let ceiling = lim.ceiling(max).filter(|_| r.conntrack.is_some());
        if v.over_ceiling != was.over_ceiling {
            if v.over_ceiling {
                tracing::warn!(
                    "worker: {count} connection-tracking entries, ceiling {} (MAGNETAR_CONNTRACK_CEILING): \
                     no new sampling, lookups, fetches, probes or seed checks until under 80 % of it",
                    ceiling.unwrap_or(0)
                );
            } else {
                tracing::info!(
                    "worker: {count} connection-tracking entries: under the ceiling again"
                );
            }
        }
        self.pressure.store(v.pressure, Ordering::Relaxed);
        self.conntrack.store(v.conntrack_full, Ordering::Relaxed);
        self.over_ceiling.store(v.over_ceiling, Ordering::Relaxed);
        {
            let mut l = self.last.lock().unwrap();
            l.reading = r;
            l.ceiling = ceiling;
        }
        self.note_pause(now);
        v
    }

    /// The DNS probe's verdict, and the loss it sees.
    pub fn set_loss(&self, bad: bool, loss: Option<f64>, now: Instant) {
        self.last.lock().unwrap().dns_loss = loss;
        if self.loss.swap(bad, Ordering::Relaxed) != bad {
            let pct = loss.unwrap_or(0.0) * 100.0;
            if bad {
                tracing::warn!(
                    "worker: {pct:.0} % of the DNS probe's queries lost, more than this line's own: \
                     no new sampling, lookups, fetches, probes or seed checks until it is over"
                );
            } else {
                tracing::info!("worker: DNS probe: {pct:.0} % lost, crawling goes on");
            }
        }
        self.note_pause(now);
    }

    /// The DNS probe measures the line before the crawl starts.
    pub fn set_learning(&self, on: bool, now: Instant) {
        self.learning.store(on, Ordering::Relaxed);
        self.note_pause(now);
    }

    fn note_pause(&self, now: Instant) {
        let why = self.paused().filter(|w| ![RESTART, LEARNING].contains(w));
        let mut p = self.pauses.lock().unwrap();
        match (why, p.since) {
            (Some(_), None) => {
                p.since = Some(now);
                p.said = Some(now);
                p.count += 1;
            }
            (Some(why), Some(since)) => {
                if p.said
                    .is_none_or(|t| now.saturating_duration_since(t) >= STILL_PAUSED)
                {
                    p.said = Some(now);
                    let own = magnetar_core::netledger::global().state().entries;
                    tracing::warn!(
                        "worker: paused for {} min ({why}): about {own} entries are this worker's, \
                         of {} on this machine",
                        now.saturating_duration_since(since).as_secs() / 60,
                        self.last().conntrack.map_or(0, |(n, _)| n)
                    );
                }
            }
            (None, Some(since)) => {
                p.total += now.saturating_duration_since(since);
                p.since = None;
            }
            (None, None) => {}
        }
    }
}

/// Say what guards this machine's line: a ceiling that cannot work must not look like one.
fn announce(lim: Limits, r: Reading) {
    match r.conntrack {
        Some((n, max)) => match lim.ceiling(max) {
            Some(c) => tracing::info!(
                "worker: crawling pauses at {c} connection-tracking entries (now {n}, table {max})"
            ),
            None => tracing::warn!("worker: no connection-tracking ceiling (set to 0)"),
        },
        None => tracing::warn!(
            "worker: nf_conntrack_count is not readable here: the connection-tracking ceiling \
             cannot work"
        ),
    }
}

/// Read every [`EVERY`] until `stop`.
pub async fn run(g: Arc<Governor>, lim: Limits, mut stop: tokio::sync::watch::Receiver<bool>) {
    announce(lim, read());
    loop {
        g.update(lim, read(), Instant::now());
        tokio::select! {
            _ = tokio::time::sleep(EVERY) => {}
            _ = crate::daemons::stop_requested(&mut stop) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIM: Limits = Limits {
        min_free_mb: 250,
        rss_max_mb: 200,
        conntrack_ceiling: Some(0),
    };

    /// Free and own memory, and per mille of a 1000-entry table.
    fn r(free: f64, rss: f64, ct: u64) -> Reading {
        Reading {
            mem_available_mb: Some(free),
            rss_mb: Some(rss),
            conntrack: Some((ct, 1000)),
        }
    }

    fn was(pressure: bool, conntrack_full: bool) -> Verdict {
        Verdict {
            pressure,
            conntrack_full,
            over_ceiling: false,
        }
    }

    #[test]
    fn hysteresis() {
        let calm = Verdict::default();
        let next = Governor::next;
        assert_eq!(next(LIM, r(600.0, 100.0, 100), calm), calm);
        assert!(next(LIM, r(240.0, 100.0, 100), calm).pressure);
        assert!(
            next(LIM, r(280.0, 100.0, 100), was(true, false)).pressure,
            "still under 300"
        );
        assert!(!next(LIM, r(310.0, 100.0, 100), was(true, false)).pressure);
        assert!(next(LIM, r(600.0, 210.0, 100), calm).pressure, "RSS");
        assert!(
            next(LIM, r(600.0, 185.0, 100), was(true, false)).pressure,
            "above 90 %"
        );
        assert!(!next(LIM, r(600.0, 170.0, 100), was(true, false)).pressure);
        assert!(next(LIM, r(600.0, 100.0, 950), calm).conntrack_full);
        assert!(next(LIM, r(600.0, 100.0, 850), was(false, true)).conntrack_full);
        assert!(!next(LIM, r(600.0, 100.0, 850), calm).conntrack_full);
        let off = Limits {
            min_free_mb: 0,
            rss_max_mb: 0,
            ..LIM
        };
        assert!(!next(off, r(1.0, 9999.0, 0), calm).pressure);
        let auto = Limits {
            conntrack_ceiling: None,
            ..LIM
        };
        assert_eq!(next(auto, Reading::default(), calm), calm, "unknown = fine");
    }

    fn entries(n: u64) -> Reading {
        Reading {
            conntrack: Some((n, 262_144)),
            ..Reading::default()
        }
    }

    #[test]
    fn the_default_ceiling_leaves_room() {
        let lim = |c| Limits {
            conntrack_ceiling: c,
            ..LIM
        };
        assert_eq!(lim(None).ceiling(262_144), Some(12_000));
        assert_eq!(lim(None).ceiling(16_384), Some(8_192));
        assert_eq!(lim(None).ceiling(7_680), Some(3_840));
        assert_eq!(lim(Some(30_000)).ceiling(262_144), Some(30_000));
        assert_eq!(lim(Some(0)).ceiling(262_144), None);
    }

    /// 45 000 entries on a 262 144 table (a server when its DNS failed): 17 %, far from the 90 %
    /// brake, and a pause now.
    #[test]
    fn an_absolute_ceiling_pauses_with_hysteresis() {
        let auto = Limits {
            conntrack_ceiling: None,
            ..LIM
        };
        let g = Governor::default();
        let t = Instant::now();
        let s = Duration::from_secs;
        g.update(auto, entries(11_999), t);
        assert_eq!(g.paused(), None);
        let v = g.update(auto, entries(45_000), t + s(5));
        assert!(v.over_ceiling && !v.conntrack_full);
        assert_eq!(g.paused(), Some("conntrack"));
        assert!(g.slowed());
        g.update(auto, entries(9_601), t + s(65));
        assert!(g.paused().is_some(), "80 % of 12 000 is 9 600");
        g.update(auto, entries(9_600), t + s(95));
        assert_eq!(g.paused(), None);
        g.update(auto, entries(11_000), t + s(100));
        assert_eq!(g.paused(), None, "between the two: goes on");
        assert_eq!(g.pauses(t + s(500)), (1, s(90)));
        let n = g.net_state();
        assert_eq!(
            (n.conntrack, n.conntrack_max, n.conntrack_ceiling),
            (Some(11_000), Some(262_144), Some(12_000))
        );
        g.update(
            Limits {
                conntrack_ceiling: Some(0),
                ..LIM
            },
            entries(45_000),
            t,
        );
        assert_eq!(g.paused(), None, "off");
        assert_eq!(g.net_state().conntrack_ceiling, None);
    }

    #[test]
    fn reads_proc_here() {
        let r = read();
        assert!(r.rss_mb.unwrap() > 0.0 && r.mem_available_mb.unwrap() > 0.0);
    }
}
