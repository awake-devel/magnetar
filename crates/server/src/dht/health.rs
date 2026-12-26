//! Router health probe (D66, D109, docs/research/router-bench.md): the home router, not the
//! laptop, is what breaks first under crawling (its NAT/CPU), and it shows as rising latency and
//! loss on **every** flow. Public ICMP is blocked on the user's line and the gateway rate-limits
//! ICMP, so the probe is a plain TCP connect (SYN → SYN-ACK, then closed) to public anycast
//! targets (`MAGNETAR_DHT_PROBE`, default `1.1.1.1:443,9.9.9.9:443`), all of them every 2 s;
//! a sample is the fastest answer, a failure only when every target failed. A server that does
//! not touch the DHT probes less, and not at all while it sends nothing ([`ProbeWhen::Sending`]).
//!
//! Decision ([`Health::push`], pure): baseline = 10th percentile of the successful samples of
//! the last 10 min taken while no brake was on (a saturated router must not raise its own
//! baseline); the router is **saturated** when, over the last 6 samples (12 s), at least 3
//! failed or their median is above `max(3 × baseline, baseline + 40 ms)`. Failures count from
//! the third sample: a router that fills its NAT table in the first 20 s is caught then, not
//! after a 30 s warm-up (D109). The benchmark's saturations were 122 ms against a 17 ms
//! baseline (KRPC 400 q/s) and 100 % loss (400 TCP attempts/s); its safe rates stayed at
//! 17–19 ms.
//!
//! Reaction ([`Escalation`], D109): each saturation raises the brake level by one, at most once
//! per 12 s and up to 3, and every DHT sender (the shared pacer: crawler and seed-check walks)
//! and the metadata fetcher's TCP attempts run at 1/2^level of their rate. After 5 min without
//! a saturation the level drops by one, then by one more per calm minute. A fixed halving could
//! not hold a router whose knee is below half the configured rate (2026-10-30: the LAN went
//! down at 75 q/s plus unpaced walks).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use magnetar_core::dht::Dht;
use magnetar_core::dht::limiter::{MAX_BRAKE_LEVEL, Pacer};
use magnetar_core::metainfo::Fetcher;
use magnetar_core::netledger::{self, Class, Ledger};
use serde::Serialize;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::daemons::stop_requested;

pub const PROBE_EVERY: Duration = Duration::from_secs(2);
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Between samples with [`ProbeWhen::Sending`], once the router is known to be calm.
pub const RELAXED_EVERY: Duration = Duration::from_secs(10);
/// With [`ProbeWhen::Sending`], a process that sent nothing for this long has nothing to brake.
pub const QUIET_AFTER: Duration = Duration::from_secs(30);
/// Calm time before the first step down of the brake level.
pub const BRAKE_FOR: Duration = Duration::from_secs(300);
/// Calm time between further steps down.
pub const RELAX_STEP: Duration = Duration::from_secs(60);
pub const DEFAULT_TARGETS: &str = "1.1.1.1:443,9.9.9.9:443";
/// Samples kept for the baseline (10 min at one per 2 s).
const LONG: usize = 300;
/// Samples judged (12 s).
const SHORT: usize = 6;
const MIN_FAILED: usize = 3;
/// Calm successful samples needed before a baseline is trusted.
const MIN_BASELINE: usize = 12;
/// A raised level gets this long to show its effect before the next raise (one judged window).
const RAISE_EVERY: Duration = Duration::from_secs(PROBE_EVERY.as_secs() * SHORT as u64);

/// When the probe takes a sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeWhen {
    /// Every [`PROBE_EVERY`]: the DHT is used, which can fill a router within seconds.
    Always,
    /// For a server that only talks to trackers, relays and web sites, a few new connections per
    /// minute: the probe itself was most of what it opened. No sample while there is nothing to
    /// brake ([`QUIET_AFTER`]), one per [`RELAXED_EVERY`] while the router is calm, and one per
    /// [`PROBE_EVERY`] until that is known, from the first bad sample on, and under a brake.
    Sending,
}

impl ProbeWhen {
    /// Whether to take a sample at this tick. `sent`: time since the process last sent anything
    /// else; `sampled`: since the last sample. None: never.
    fn due(self, sent: Option<Duration>, sampled: Option<Duration>, calm: bool, level: u8) -> bool {
        if self == ProbeWhen::Always || level > 0 {
            return true;
        }
        // Half a tick of slack, or a tick that comes a little early waits for the next one.
        let pause = RELAXED_EVERY - PROBE_EVERY / 2;
        sent.is_some_and(|d| d < QUIET_AFTER) && (!calm || sampled.is_none_or(|d| d >= pause))
    }
}

/// One probe result: connect time, None = failed or timed out.
pub type Sample = Option<Duration>;

#[derive(Debug, Default)]
pub struct Health {
    /// The last [`SHORT`] samples, judged.
    recent: VecDeque<Sample>,
    /// The last [`LONG`] successful samples taken while no brake was on: the baseline. Kept
    /// apart so a long braked stretch cannot evict them (D109 review).
    calm: VecDeque<Duration>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct HealthStats {
    pub probes: u64,
    pub failed: u64,
    pub baseline_ms: Option<f64>,
    pub last_median_ms: Option<f64>,
    /// Times the probe found the router saturated (and raised or held the brake).
    pub brakes: u64,
    /// Brake level now: rates at 1/2^level (D109).
    pub level: u8,
}

fn median(mut v: Vec<Duration>) -> Option<Duration> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2])
}

impl Health {
    pub fn baseline(&self) -> Option<Duration> {
        if self.calm.len() < MIN_BASELINE {
            return None;
        }
        let mut ok: Vec<Duration> = self.calm.iter().copied().collect();
        ok.sort_unstable();
        Some(ok[ok.len() / 10])
    }

    pub fn recent_median(&self) -> Option<Duration> {
        median(self.recent.iter().flatten().copied().collect())
    }

    /// Record a sample (`calm`: no brake was on while it was taken); true when the router looks
    /// saturated.
    pub fn push(&mut self, s: Sample, calm: bool) -> bool {
        if self.recent.len() == SHORT {
            self.recent.pop_front();
        }
        self.recent.push_back(s);
        if let (Some(d), true) = (s, calm) {
            if self.calm.len() == LONG {
                self.calm.pop_front();
            }
            self.calm.push_back(d);
        }
        let failed = self.recent.iter().filter(|s| s.is_none()).count();
        if failed >= MIN_FAILED {
            return true;
        }
        if self.recent.len() < SHORT {
            return false;
        }
        let Some(base) = self.baseline() else {
            // No baseline yet: only a run of failures counts.
            return false;
        };
        self.recent_median().is_some_and(|m| m > slow(base))
    }

    /// The baseline is known and none of the samples judged was lost or slow.
    fn calm(&self) -> bool {
        self.recent.len() == SHORT
            && (self.baseline())
                .is_some_and(|b| self.recent.iter().all(|s| s.is_some_and(|d| d <= slow(b))))
    }

    /// What the last samples said, for the log.
    fn describe(&self) -> String {
        let ms =
            |d: Option<Duration>| d.map_or("unknown".into(), |d| format!("{} ms", d.as_millis()));
        format!(
            "{} of the last {} probes failed, median {}, usually {}",
            self.recent.iter().filter(|s| s.is_none()).count(),
            self.recent.len(),
            ms(self.recent_median()),
            ms(self.baseline())
        )
    }
}

/// Slower than this is a sign of a saturated router.
fn slow(baseline: Duration) -> Duration {
    (baseline * 3).max(baseline + Duration::from_millis(40))
}

/// The brake level over time (pure): raised by one per saturation, at most once per
/// [`RAISE_EVERY`], lowered by one after [`BRAKE_FOR`] without a saturation and then once per
/// [`RELAX_STEP`].
#[derive(Debug, Default)]
pub struct Escalation {
    level: u8,
    last_raise: Option<Instant>,
    /// Last saturation, or the last step down (the next step waits from there).
    last_event: Option<Instant>,
    /// Whether the last event was a step down (then [`RELAX_STEP`] applies, not [`BRAKE_FOR`]).
    relaxing: bool,
}

impl Escalation {
    /// Go on from `level`: it falls after [`BRAKE_FOR`] without a saturation, as after a raise.
    fn from_level(level: u8, now: Instant) -> Self {
        Self {
            level: level.min(MAX_BRAKE_LEVEL),
            last_event: (level > 0).then_some(now),
            ..Self::default()
        }
    }

    pub fn level(&self) -> u8 {
        self.level
    }

    /// Feed one probe verdict; returns the new level when it changed.
    pub fn update(&mut self, saturated: bool, now: Instant) -> Option<u8> {
        if saturated {
            self.last_event = Some(now);
            self.relaxing = false;
            let may_raise = self
                .last_raise
                .is_none_or(|t| now.saturating_duration_since(t) >= RAISE_EVERY);
            if may_raise && self.level < MAX_BRAKE_LEVEL {
                self.level += 1;
                self.last_raise = Some(now);
                return Some(self.level);
            }
            return None;
        }
        let wait = if self.relaxing { RELAX_STEP } else { BRAKE_FOR };
        if self.level > 0
            && self
                .last_event
                .is_some_and(|t| now.saturating_duration_since(t) >= wait)
        {
            self.level -= 1;
            self.last_event = Some(now);
            self.relaxing = true;
            return Some(self.level);
        }
        None
    }
}

/// Parse `MAGNETAR_DHT_PROBE`: `off` (or empty) disables the probe.
pub fn parse_targets(s: &str) -> Vec<SocketAddr> {
    if s.trim().eq_ignore_ascii_case("off") {
        return Vec::new();
    }
    s.split(',').filter_map(|t| t.trim().parse().ok()).collect()
}

async fn probe_one(target: SocketAddr, ledger: &Arc<Ledger>) -> Sample {
    let t0 = Instant::now();
    let mut flow = ledger.tcp(Class::Other, target.ip());
    match tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(target)).await {
        Ok(Ok(s)) => {
            let took = t0.elapsed();
            flow.connected();
            // Ends with a reset: the router can drop the entry at once (metadata fetches do so).
            flow.resets(s.set_zero_linger().is_ok());
            Some(took)
        }
        _ => None,
    }
}

/// One sample from every target at once: the fastest answer, None only when all failed. One
/// dead target (or a slow one) then reads as neither loss nor latency (D109 review).
async fn probe(targets: &[SocketAddr], ledger: &Arc<Ledger>) -> Sample {
    futures::future::join_all(targets.iter().map(|t| probe_one(*t, ledger)))
        .await
        .into_iter()
        .flatten()
        .min()
}

/// What the probe slows down, process-wide (D109): the shared DHT pacer (crawler queries and
/// seed-check walks) for as long as the process runs, and the crawler's engine (its own brake
/// state and stats) and metadata fetcher while a crawler is attached. The probe outlives
/// crawler restarts, so walks stay braked while the crawler starts or backs off.
#[derive(Default)]
pub struct HealthHub {
    pacer: Option<Arc<Pacer>>,
    attached: std::sync::Mutex<Option<(Dht, Fetcher)>>,
    level: std::sync::atomic::AtomicU8,
    pub stats: Arc<std::sync::Mutex<HealthStats>>,
}

impl HealthHub {
    pub fn new(pacer: Option<Arc<Pacer>>) -> Arc<Self> {
        Arc::new(Self {
            pacer,
            ..Default::default()
        })
    }

    pub fn level(&self) -> u8 {
        self.level.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn set_level(&self, level: u8) {
        self.level
            .store(level, std::sync::atomic::Ordering::Relaxed);
        if let Some(p) = &self.pacer {
            p.set_level(level);
        }
        // The destination budget (D150) brakes with the same level.
        if let Some(b) = magnetar_core::netbudget::global() {
            b.set_level(level);
        }
        if let Some((d, f)) = &*self.attached.lock().unwrap() {
            d.set_brake_level(level);
            f.set_brake_level(level);
        }
    }

    /// The level a run before this one ended with. Before [`health_loop`], which goes on from it
    /// and is the only one to lower it: not without a probe.
    pub fn resume(&self, level: u8) {
        self.stats.lock().unwrap().level = level;
        self.set_level(level);
    }

    fn brake_until(&self, until: Instant) {
        if let Some((d, f)) = &*self.attached.lock().unwrap() {
            d.brake_until(until);
            f.brake_until(until);
        }
    }

    /// Put a crawler's engine and fetcher under the probe (at the current level) until the
    /// returned guard is dropped.
    pub fn attach(self: &Arc<Self>, dht: Dht, fetcher: Fetcher) -> Attached {
        let level = self.level();
        dht.set_brake_level(level);
        fetcher.set_brake_level(level);
        *self.attached.lock().unwrap() = Some((dht, fetcher));
        Attached(self.clone())
    }
}

impl std::fmt::Debug for HealthHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HealthHub")
            .field("level", &self.level())
            .field("crawler_attached", &self.attached.lock().unwrap().is_some())
            .finish()
    }
}

/// Detaches the crawler from its [`HealthHub`] when dropped.
pub struct Attached(Arc<HealthHub>);

impl Drop for Attached {
    fn drop(&mut self) {
        self.0.attached.lock().unwrap().take();
    }
}

/// Probe until `stop`, slowing what `hub` holds while the router is saturated. Leaves the level
/// at 0 when it returns.
pub async fn health_loop(
    targets: Vec<SocketAddr>,
    hub: Arc<HealthHub>,
    when: ProbeWhen,
    stop: watch::Receiver<bool>,
) {
    probe_loop(targets, hub, when, netledger::global(), stop).await;
}

async fn probe_loop(
    targets: Vec<SocketAddr>,
    hub: Arc<HealthHub>,
    when: ProbeWhen,
    ledger: &Arc<Ledger>,
    mut stop: watch::Receiver<bool>,
) {
    if targets.is_empty() {
        return;
    }
    let mut h = Health::default();
    let mut esc = Escalation::from_level(hub.level(), Instant::now());
    // What the process had sent at the last look, and when that last grew.
    let mut contacts = 0;
    let mut last_sent: Option<Instant> = None;
    let mut last_sample: Option<Instant> = None;
    let mut tick = tokio::time::interval(PROBE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop_requested(&mut stop) => break,
        }
        let now = Instant::now();
        if ledger.contacts() != contacts {
            contacts = ledger.contacts();
            last_sent = Some(now);
        }
        let since = |at: Option<Instant>| at.map(|t| now.saturating_duration_since(t));
        if !when.due(since(last_sent), since(last_sample), h.calm(), esc.level()) {
            continue;
        }
        last_sample = Some(now);
        // While a restarted worker waits, nothing of ours is on the line whatever the level.
        let unbraked = esc.level() == 0 || ledger.held().is_some();
        let s = probe(&targets, ledger).await;
        // The probe's own connections are no reason to probe.
        contacts = ledger.contacts();
        let saturated = h.push(s, unbraked);
        let changed = esc.update(saturated, Instant::now());
        if let Some(level) = changed {
            hub.set_level(level);
        }
        if saturated {
            // The engine's own brake state (stats, sampler share) follows the probe too.
            hub.brake_until(Instant::now() + BRAKE_FOR);
        }
        {
            let mut st = hub.stats.lock().unwrap();
            st.probes += 1;
            st.failed += u64::from(s.is_none());
            st.baseline_ms = h.baseline().map(|d| d.as_secs_f64() * 1000.0);
            st.last_median_ms = h.recent_median().map(|d| d.as_secs_f64() * 1000.0);
            st.brakes += u64::from(saturated);
            st.level = esc.level();
        }
        match changed {
            Some(level) if saturated => tracing::warn!(
                "router looks saturated ({}), brake level {level}: new connections and DHT queries at 1/{} of their rate",
                h.describe(),
                1u32 << level
            ),
            Some(0) => tracing::info!("router calm, brake released"),
            Some(level) => tracing::info!(
                "router calm, brake level {level} (1/{} of the rate)",
                1u32 << level
            ),
            None => {}
        }
    }
    hub.set_level(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D150: the router health level brakes the process destination budget too. The budget is
    /// process-wide; it is installed here with limits no unit test can reach.
    #[test]
    fn health_level_brakes_the_destination_budget() {
        use magnetar_core::netbudget::{self, BudgetConfig, DestBudget};
        netbudget::install(Arc::new(DestBudget::new(BudgetConfig::new(
            1_000_000, 100_000.0,
        ))));
        let b = netbudget::global().unwrap();
        let hub = HealthHub::new(None);
        hub.set_level(2);
        assert_eq!(b.level(), 2);
        hub.set_level(0);
        assert_eq!(b.level(), 0);
    }

    /// A level taken over from the run before brakes at once and falls as any other.
    #[test]
    fn a_resumed_level_brakes_and_falls() {
        let hub = HealthHub::new(None);
        hub.resume(2);
        assert_eq!((hub.level(), hub.stats.lock().unwrap().level), (2, 2));
        let t = Instant::now();
        let s = Duration::from_secs;
        let mut e = Escalation::from_level(2, t);
        assert_eq!(e.update(false, t + s(299)), None);
        assert_eq!(e.update(false, t + s(300)), Some(1));
        assert_eq!(e.update(false, t + s(360)), Some(0));
        let mut e = Escalation::from_level(2, t);
        assert_eq!(e.update(true, t), Some(3));
        assert_eq!(Escalation::from_level(9, t).level(), MAX_BRAKE_LEVEL);
        assert_eq!(Escalation::from_level(0, t).update(false, t + s(999)), None);
    }

    fn ms(n: u64) -> Sample {
        Some(Duration::from_millis(n))
    }

    #[test]
    fn steady_latency_never_brakes() {
        let mut h = Health::default();
        for i in 0..400 {
            assert!(!h.push(ms(17 + (i % 3)), true), "sample {i}");
        }
        assert_eq!(h.baseline(), Some(Duration::from_millis(17)));
    }

    #[test]
    fn latency_rise_brakes() {
        let mut h = Health::default();
        for _ in 0..30 {
            assert!(!h.push(ms(17), true));
        }
        // The benchmark's KRPC-400 saturation: ~122 ms.
        let hits: Vec<bool> = (0..6).map(|_| h.push(ms(122), true)).collect();
        assert!(!hits[0] && !hits[1], "one or two slow samples are noise");
        assert!(*hits.last().unwrap());
        // 45 ms is below max(3 × 17, 17 + 40) = 57 ms.
        let mut h = Health::default();
        for _ in 0..30 {
            h.push(ms(17), true);
        }
        assert!((0..6).all(|_| !h.push(ms(45), true)));
    }

    #[test]
    fn loss_brakes_from_the_third_sample() {
        let mut h = Health::default();
        assert!(!h.push(None, true) && !h.push(None, true));
        assert!(
            h.push(None, true),
            "three failures, no baseline needed (D109)"
        );
        let mut h = Health::default();
        for _ in 0..6 {
            assert!(!h.push(ms(20), true));
        }
        assert!(
            !h.push(None, true) && !h.push(None, true),
            "two of the last six failed"
        );
        assert!(h.push(None, true), "three failed");
    }

    /// D109: samples taken under a brake never move the baseline, so a router that stays slow
    /// while braked keeps being judged against its calm latency.
    #[test]
    fn braked_samples_do_not_raise_the_baseline() {
        let mut h = Health::default();
        for _ in 0..20 {
            h.push(ms(17), true);
        }
        for _ in 0..200 {
            h.push(ms(90), false);
        }
        assert_eq!(h.baseline(), Some(Duration::from_millis(17)));
        assert!(
            h.push(ms(90), false),
            "still saturated against the calm baseline"
        );
    }

    /// D109 review: a braked stretch longer than the 10-min window keeps the calm baseline.
    #[test]
    fn a_long_braked_stretch_keeps_the_calm_baseline() {
        let mut h = Health::default();
        for _ in 0..20 {
            h.push(ms(17), true);
        }
        for _ in 0..(LONG * 2) {
            h.push(ms(90), false);
        }
        assert_eq!(h.baseline(), Some(Duration::from_millis(17)));
    }

    #[test]
    fn escalation_raises_spaced_and_relaxes_slowly() {
        let t = Instant::now();
        let s = |n: u64| t + Duration::from_secs(n);
        let mut e = Escalation::default();
        assert_eq!(e.update(true, s(0)), Some(1));
        assert_eq!(e.update(true, s(2)), None, "a raise gets one window to act");
        assert_eq!(e.update(true, s(12)), Some(2));
        assert_eq!(e.update(true, s(24)), Some(3));
        assert_eq!(e.update(true, s(36)), None, "deepest level");
        assert_eq!(e.level(), MAX_BRAKE_LEVEL);
        assert_eq!(e.update(false, s(36 + 299)), None);
        assert_eq!(e.update(false, s(36 + 300)), Some(2), "5 min calm");
        assert_eq!(e.update(false, s(36 + 330)), None);
        assert_eq!(
            e.update(false, s(36 + 360)),
            Some(1),
            "then one per calm minute"
        );
        assert_eq!(e.update(true, s(36 + 370)), Some(2), "saturated again");
        assert_eq!(
            e.update(false, s(36 + 370 + 60)),
            None,
            "back to the 5 min wait"
        );
        assert_eq!(e.update(false, s(36 + 370 + 300)), Some(1));
        assert_eq!(e.update(false, s(36 + 370 + 360)), Some(0));
        assert_eq!(e.update(false, s(10_000)), None);
    }

    /// Samples taken in `secs` seconds of ticks, for a process that sends something every
    /// `sends_every` seconds, and when each was.
    fn sampled(secs: u64, sends_every: Option<u64>, sample: impl Fn(u64) -> Sample) -> Vec<u64> {
        let mut h = Health::default();
        let (mut sent, mut last, mut at) = (None, None, Vec::new());
        for t in (0..secs).step_by(PROBE_EVERY.as_secs() as usize) {
            // The tick that sees it comes at most one tick later.
            if sends_every.is_some_and(|e| t % e < PROBE_EVERY.as_secs()) {
                sent = Some(t);
            }
            let since = |x: Option<u64>| x.map(|x| Duration::from_secs(t - x));
            if ProbeWhen::Sending.due(since(sent), since(last), h.calm(), 0) {
                last = Some(t);
                at.push(t);
                if h.push(sample(t), true) {
                    break;
                }
            }
        }
        at
    }

    #[test]
    fn nothing_to_brake_nothing_probed() {
        assert!(sampled(3600, None, |_| ms(17)).is_empty());
        // Trackers all day: a sample per 10 s (every 2 s it would be 1800 an hour).
        let busy = sampled(3600, Some(6), |_| ms(17)).len();
        assert!((350..=380).contains(&busy), "{busy}");
        // One batch in 5 min: samples only around it.
        let rare = sampled(3600, Some(300), |_| ms(17)).len();
        assert!((12..=70).contains(&rare), "{rare}");
        assert!(ProbeWhen::Always.due(None, Some(PROBE_EVERY), true, 0));
        assert!(
            ProbeWhen::Sending.due(None, Some(PROBE_EVERY), true, 1),
            "a brake needs samples to be released"
        );
    }

    /// The slower pace does not cost the brake its speed: from the first bad sample it is back
    /// to one every 2 s.
    #[test]
    fn a_relaxed_probe_still_catches_a_saturated_router() {
        const AT: u64 = 1801;
        for bad in [None, ms(122)] {
            let at = sampled(3600, Some(6), |t| if t < AT { ms(17) } else { bad });
            let caught = *at.last().unwrap();
            assert!((AT..AT + 20).contains(&caught), "{bad:?}: {caught}");
        }
    }

    #[test]
    fn the_log_says_what_was_measured() {
        let mut h = Health::default();
        for _ in 0..20 {
            h.push(ms(17), true);
        }
        for s in [None, None, None] {
            h.push(s, true);
        }
        assert_eq!(
            h.describe(),
            "3 of the last 6 probes failed, median 17 ms, usually 17 ms"
        );
    }

    /// The loop itself, against a listener of ours: silent until the process sends something.
    #[tokio::test]
    async fn the_loop_waits_for_something_to_brake() {
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = target.local_addr().unwrap();
        let ledger = Arc::new(Ledger::new());
        ledger.count_local(true);
        let (stop_tx, stop) = watch::channel(false);
        let (l, hub) = (ledger.clone(), HealthHub::new(None));
        let h = hub.clone();
        let task = tokio::spawn(async move {
            probe_loop(vec![addr], h, ProbeWhen::Sending, &l, stop).await;
        });
        tokio::time::sleep(PROBE_EVERY + Duration::from_millis(500)).await;
        assert_eq!(hub.stats.lock().unwrap().probes, 0);
        ledger.tcp_unseen(Class::Tracker, addr.ip());
        tokio::time::timeout(PROBE_EVERY * 2, target.accept())
            .await
            .expect("a sample once something was sent")
            .unwrap();
        stop_tx.send(true).unwrap();
        task.await.unwrap();
        let st = hub.stats.lock().unwrap().clone();
        assert_eq!((st.probes, st.failed), (1, 0));
    }

    #[test]
    fn targets() {
        assert_eq!(parse_targets("off"), vec![]);
        assert_eq!(parse_targets(""), vec![]);
        assert_eq!(parse_targets(DEFAULT_TARGETS).len(), 2);
    }
}
