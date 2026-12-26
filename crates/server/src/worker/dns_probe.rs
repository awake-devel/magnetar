//! Packet-loss probe of the worker's line. The router health probe (`dht::health`) opens TCP
//! connections to fixed targets and reacts when all of them fail together; a router whose
//! table is partly full also loses *some new flows*, UDP first (DNS lookups failing for the
//! whole house while the TCP targets still answer). So every 2 s each target (a public DNS
//! resolver, addressed directly: a local or VPN resolver may answer without crossing the
//! router) gets one small query from a fresh source port, i.e. a new router entry each time.
//!
//! A target is judged against its own calm loss ([`Loss`]): the last 60 queries (2 min) against
//! those before them, up to 10 min, taken while crawling was not paused. A line that always
//! loses 1–3 % therefore rarely trips it. The line is bad when **every** target that ever
//! answered is; one resolver going away pauses nothing. The [`Governor`] then pauses new work
//! until the loss is gone. A loss that stays 10 min with crawling paused is not ours: it becomes
//! the baseline and crawling goes on.
//!
//! Whatever the baseline, half the queries lost, or 5 in a row, is a bad line, for as long as it
//! lasts. The first baseline is measured before the crawl starts ([`start`] holds new work for
//! about a minute), and a baseline above 10 % counts as 10 % unless a pause proved it.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use magnetar_core::netledger::{self, Class};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::time::Instant;

use super::governor::{Governor, RESTART};
use crate::daemons::stop_requested;

pub const EVERY: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_secs(2);
/// Queries judged (2 min), and calm ones kept before them (10 min).
const RECENT: usize = 60;
const CALM: usize = 300;
/// Calm queries before a target is judged (1 min).
const CALM_MIN: usize = 30;
/// Fewer lost queries than this in [`RECENT`] are noise (4 of 60 = 6.7 %).
const LOST_MIN: usize = 4;
/// Lost in a row: a dead line is caught in 10 s.
const LOST_RUN: usize = 5;
/// A higher calm loss counts as this one, unless it outlived a pause ([`NOT_OURS`]).
const BASE_MAX: f64 = 0.1;
/// Answers among the last [`RECENT`] queries that make a target one to judge. One that never
/// gave them (port 53 blocked) says nothing about the line.
const ANSWERS_MIN: usize = 3;
/// Paused this long with the loss still there: crawling is not the cause.
const NOT_OURS: Duration = Duration::from_secs(600);

/// One target's lost queries (pure).
#[derive(Debug)]
pub struct Loss {
    /// The last [`RECENT`] queries: lost, and whether it may join the baseline later.
    recent: VecDeque<(bool, bool)>,
    /// The baseline: calm queries older than `recent` (the very first ones at once).
    calm: VecDeque<bool>,
    /// The highest calm loss believed: [`BASE_MAX`], or the one a pause proved.
    cap: f64,
    /// It answered [`ANSWERS_MIN`] times once: judged from then on.
    usable: bool,
    bad: bool,
}

impl Default for Loss {
    fn default() -> Self {
        Self {
            recent: VecDeque::new(),
            calm: VecDeque::new(),
            cap: BASE_MAX,
            usable: false,
            bad: false,
        }
    }
}

impl Loss {
    fn add_calm(&mut self, lost: bool) {
        if self.calm.len() == CALM {
            self.calm.pop_front();
        }
        self.calm.push_back(lost);
    }

    /// Record a query (`calm`: nothing was paused while it ran).
    pub fn push(&mut self, lost: bool, calm: bool) {
        if self.recent.len() == RECENT
            && let Some((old, true)) = self.recent.pop_front()
        {
            self.add_calm(old);
        }
        if !self.usable {
            self.recent.push_back((lost, false));
            if self.recent.len() - self.lost() >= ANSWERS_MIN {
                self.usable = true;
                // What it lost before its first answer says nothing.
                while self.recent.front().is_some_and(|(l, _)| *l) {
                    self.recent.pop_front();
                }
                self.calm = self.recent.iter().map(|(l, _)| *l).collect();
            }
            return;
        }
        let first = calm && self.calm.len() < CALM_MIN;
        if first {
            self.add_calm(lost);
        }
        self.recent.push_back((lost, calm && !first));
        if self.calm.len() >= CALM_MIN && self.calm_share() <= BASE_MAX {
            self.cap = BASE_MAX;
        }
        self.bad = self.judge();
    }

    fn lost(&self) -> usize {
        self.recent.iter().filter(|(l, _)| *l).count()
    }

    fn calm_share(&self) -> f64 {
        self.calm.iter().filter(|l| **l).count() as f64 / self.calm.len().max(1) as f64
    }

    /// The calm loss it is judged against.
    fn base(&self) -> f64 {
        if self.calm.len() < CALM_MIN {
            self.cap
        } else {
            self.calm_share().min(self.cap)
        }
    }

    fn judge(&self) -> bool {
        // Dead, whatever the baseline.
        if self.recent.iter().rev().take_while(|(l, _)| *l).count() >= LOST_RUN {
            return true;
        }
        let normal = self.base() * RECENT as f64;
        let high = LOST_MIN.max((3.0 * normal) as usize + 1).min(RECENT / 2);
        if self.bad {
            // Hysteresis: half of what tripped it, but not under what this line always loses.
            let low = (high / 2).max((1.25 * normal) as usize).min(high - 1);
            return self.lost() > low;
        }
        self.lost() >= high
    }

    /// Take the present loss as the calm one.
    fn rebase(&mut self) {
        self.calm = self.recent.iter().map(|(l, _)| *l).collect();
        self.cap = self.share().max(BASE_MAX);
        self.bad = false;
    }

    fn share(&self) -> f64 {
        self.lost() as f64 / self.recent.len().max(1) as f64
    }
}

/// The verdict over every target (pure).
#[derive(Debug)]
pub struct Line {
    targets: Vec<Loss>,
    rounds: usize,
    bad_since: Option<Instant>,
}

impl Line {
    pub fn new(targets: usize) -> Self {
        Self {
            targets: (0..targets).map(|_| Loss::default()).collect(),
            rounds: 0,
            bad_since: None,
        }
    }

    /// The first baseline is not complete: the crawl must not start yet.
    pub fn learning(&self) -> bool {
        self.rounds < CALM_MIN
    }

    /// The loss every judged target shows, None while none can be judged.
    pub fn loss(&self) -> Option<f64> {
        self.targets
            .iter()
            .filter(|t| t.usable)
            .map(Loss::share)
            .min_by(f64::total_cmp)
    }

    /// Record one round (lost, per target); true while new work should pause.
    pub fn push(&mut self, lost: &[bool], calm: bool, now: Instant) -> bool {
        // Nothing of ours runs yet while the first baseline is measured.
        let calm = calm || self.learning();
        self.rounds += 1;
        for (t, l) in self.targets.iter_mut().zip(lost) {
            t.push(*l, calm);
        }
        let mut judged = self.targets.iter().filter(|t| t.usable).peekable();
        if judged.peek().is_none() || judged.any(|t| !t.bad) {
            self.bad_since = None;
            return false;
        }
        let since = *self.bad_since.get_or_insert(now);
        let loss = self.loss().unwrap_or(0.0);
        if now.saturating_duration_since(since) >= NOT_OURS && loss < 0.5 {
            tracing::warn!(
                "worker: DNS probe: still {:.0} % lost after {} min without crawling: not our \
                 traffic, crawling goes on",
                loss * 100.0,
                NOT_OURS.as_secs() / 60
            );
            // One that is dead keeps its verdict; the others decide.
            self.targets
                .iter_mut()
                .filter(|t| t.usable && t.share() < 0.5)
                .for_each(Loss::rebase);
            self.bad_since = None;
            return false;
        }
        true
    }
}

/// A query for the root's name servers: any answer with our id will do.
fn query(id: [u8; 2]) -> [u8; 17] {
    let mut q = [0u8; 17];
    q[..2].copy_from_slice(&id);
    q[2] = 1; // recursion desired
    q[5] = 1; // one question: "." NS IN
    q[14] = 2;
    q[16] = 1;
    q
}

/// Ask `target` from a new socket; whether an answer came in time.
async fn ask(target: SocketAddr, timeout: Duration) -> std::io::Result<bool> {
    let any: SocketAddr = if target.is_ipv4() {
        ([0u8; 4], 0).into()
    } else {
        ([0u16; 8], 0).into()
    };
    let sock = UdpSocket::bind(any).await?;
    sock.connect(target).await?;
    let id: [u8; 2] = rand::random();
    sock.send(&query(id)).await?;
    netledger::global().udp(Class::Other, sock.local_addr()?.port(), target);
    let mut buf = [0u8; 1500];
    let answer = async {
        loop {
            let n = sock.recv(&mut buf).await?;
            if n >= 12 && buf[..2] == id && buf[2] & 0x80 != 0 {
                return Ok::<_, std::io::Error>(());
            }
        }
    };
    Ok(matches!(
        tokio::time::timeout(timeout, answer).await,
        Ok(Ok(()))
    ))
}

/// Probe until `stop`; `governor` pauses new work while the line is bad. From this call on it
/// also holds new work until the first baseline is measured ([`CALM_MIN`] rounds, 1 min), so
/// start this before anything that crawls.
pub fn start(targets: Vec<SocketAddr>, governor: Arc<Governor>, stop: watch::Receiver<bool>) {
    start_at(targets, governor, stop, EVERY, TIMEOUT);
}

fn start_at(
    targets: Vec<SocketAddr>,
    governor: Arc<Governor>,
    stop: watch::Receiver<bool>,
    every: Duration,
    timeout: Duration,
) {
    if targets.is_empty() {
        return;
    }
    tracing::info!(
        "worker: DNS probe: measuring this line's own packet loss for about {} s before crawling",
        CALM_MIN as u64 * every.as_secs()
    );
    governor.set_learning(true, Instant::now());
    tokio::spawn(run(targets, governor, stop, every, timeout));
}

/// Say what the first baseline is: a probe that cannot work must not look like one.
fn announce(targets: &[SocketAddr], line: &Line) {
    let each: Vec<String> = targets
        .iter()
        .zip(&line.targets)
        .map(|(a, t)| match t.usable {
            true => format!("{a} {:.0} % lost", t.calm_share() * 100.0),
            false => format!("{a} no answer"),
        })
        .collect();
    let each = each.join(", ");
    if line.loss().is_none() {
        tracing::warn!(
            "worker: DNS probe: {each}: packet loss cannot pause the crawl until one answers \
             (MAGNETAR_DNS_PROBE)"
        );
    } else {
        tracing::info!("worker: DNS probe: before crawling: {each}");
    }
}

async fn run(
    targets: Vec<SocketAddr>,
    governor: Arc<Governor>,
    mut stop: watch::Receiver<bool>,
    every: Duration,
    timeout: Duration,
) {
    let mut line = Line::new(targets.len());
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop_requested(&mut stop) => return,
        }
        let learning = line.learning();
        // Waiting after a restart is no fault of the line.
        let calm = governor.paused().is_none_or(|why| why == RESTART);
        let lost: Vec<bool> = futures::future::join_all(targets.iter().map(|t| ask(*t, timeout)))
            .await
            .into_iter()
            .map(|r| !r.unwrap_or(false))
            .collect();
        let bad = line.push(&lost, calm, Instant::now());
        let now = Instant::now();
        // The verdict first: a line already bad goes from one pause to the other.
        governor.set_loss(bad, line.loss(), now);
        if learning && !line.learning() {
            announce(&targets, &line);
            governor.set_learning(false, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Feeds rounds 2 s apart where query `i` is lost when `lost(i)`; the first bad round.
    fn feed(
        l: &mut Line,
        at: &mut Instant,
        rounds: usize,
        lost: impl Fn(usize) -> Vec<bool>,
    ) -> Option<usize> {
        let mut first = None;
        for i in 0..rounds {
            *at += EVERY;
            let calm = l.bad_since.is_none();
            if l.push(&lost(i), calm, *at) && first.is_none() {
                first = Some(i);
            }
        }
        first
    }

    /// One in `n` lost, on both targets.
    fn every(n: usize) -> impl Fn(usize) -> Vec<bool> {
        move |i| vec![i % n == n - 1; 2]
    }

    fn calm_line(at: &mut Instant) -> Line {
        let mut l = Line::new(2);
        assert_eq!(feed(&mut l, at, 200, every(1000)), None);
        l
    }

    #[test]
    fn a_partial_loss_trips_against_a_calm_line() {
        let mut at = Instant::now();
        let mut l = calm_line(&mut at);
        // 8 % (what one server's resolver saw), never two in a row: the TCP probe would see nothing.
        let first = feed(&mut l, &mut at, 60, every(12)).expect("trips");
        assert!(first < 50, "{first}");
        // It lasts while the losses are in the window, then ends by itself.
        assert!(l.push(&[false, false], false, at));
        assert!(l.loss().unwrap() > 0.05);
        feed(&mut l, &mut at, 60, every(1000));
        assert!(!l.push(&[false, false], true, at));
    }

    #[test]
    fn the_lines_own_loss_never_trips() {
        for n in [33, 50, 100] {
            let mut at = Instant::now();
            let mut l = Line::new(2);
            assert_eq!(feed(&mut l, &mut at, 2000, every(n)), None, "1 in {n}");
        }
        // The same 8 % as above on a line that had it before the crawl started.
        let mut at = Instant::now();
        let mut l = Line::new(2);
        assert_eq!(feed(&mut l, &mut at, 2000, every(12)), None);
    }

    #[test]
    fn a_dead_line_trips_in_seconds_and_one_dead_target_does_not() {
        let mut at = Instant::now();
        let mut l = calm_line(&mut at);
        assert_eq!(feed(&mut l, &mut at, 100, |_| vec![true, false]), None);
        let mut l = calm_line(&mut at);
        assert_eq!(
            feed(&mut l, &mut at, 10, |_| vec![true, true]),
            Some(LOST_MIN - 1)
        );
        // All lost: nothing to go on with, however long.
        feed(&mut l, &mut at, 1000, |_| vec![true, true]);
        assert!(l.bad_since.is_some());
        // A target that never answered (port 53 blocked) is not judged; the other one is.
        let mut l = Line::new(2);
        assert_eq!(feed(&mut l, &mut at, 200, |_| vec![true, false]), None);
        assert_eq!(l.loss(), Some(0.0));
        assert!(feed(&mut l, &mut at, 10, |_| vec![true, true]).is_some());
        // None ever answered: the probe says nothing.
        let mut l = Line::new(2);
        assert_eq!(feed(&mut l, &mut at, 500, |_| vec![true, true]), None);
        assert_eq!(l.loss(), None);
        // On a line that usually loses 5 % the count alone would take longer (10 of 60).
        let mut lossy = Line::new(2);
        assert_eq!(feed(&mut lossy, &mut at, 400, every(20)), None);
        let first = feed(&mut lossy, &mut at, 10, |_| vec![true, true]).unwrap();
        assert!(first < LOST_RUN, "{first}");
    }

    /// Rounds of `rounds` that say pause.
    fn paused(l: &mut Line, at: &mut Instant, rounds: usize, n: usize) -> usize {
        (0..rounds)
            .filter(|i| feed(l, at, 1, |_| every(n)(*i)).is_some())
            .count()
    }

    /// Whatever a line lost when the worker started, going dead still pauses, and stays so.
    #[test]
    fn a_loss_from_the_start_does_not_hide_a_dead_line() {
        for n in [2, 3, 5, 8, 12] {
            let mut at = Instant::now();
            let mut l = Line::new(2);
            paused(&mut l, &mut at, 900, n);
            assert!(l.loss().is_some(), "1 in {n}: judged");
            let dead = paused(&mut l, &mut at, 900, 1);
            assert!(dead > 900 - LOST_RUN, "1 in {n}: {dead} of 900");
            // Back to what it was: goes on.
            paused(&mut l, &mut at, 400, 1000);
            assert_eq!(paused(&mut l, &mut at, 10, 1000), 0, "1 in {n}");
        }
    }

    /// One in three from the start is no baseline: it pauses, and only a loss that stays
    /// without crawling is taken as the line's own.
    #[test]
    fn a_heavy_loss_from_the_start_pauses_until_proven() {
        let mut at = Instant::now();
        let mut l = Line::new(2);
        let rounds = NOT_OURS.as_secs() as usize / 2;
        let first = paused(&mut l, &mut at, 900, 3);
        assert!((rounds - 5..=rounds + 5).contains(&first), "{first}");
        assert_eq!(paused(&mut l, &mut at, 900, 3), 0, "proven");
    }

    #[test]
    fn a_dead_line_after_a_rebase_pauses() {
        let mut at = Instant::now();
        let mut l = calm_line(&mut at);
        assert!(paused(&mut l, &mut at, 400, 5) > 250);
        assert!(l.bad_since.is_none(), "rebased");
        let dead = paused(&mut l, &mut at, 900, 1);
        assert!(dead > 900 - LOST_RUN, "{dead} of 900");
        // Half lost too, never two in a row.
        let mut l = calm_line(&mut at);
        paused(&mut l, &mut at, 400, 5);
        assert!(paused(&mut l, &mut at, 900, 2) > 800);
    }

    /// One of two targets dies, the other loses a little for good: the dead one is not made
    /// normal by the rebase, and does not pause anything alone.
    #[test]
    fn a_rebase_leaves_a_dead_target_out() {
        let mut at = Instant::now();
        let mut l = calm_line(&mut at);
        let lost = |i: usize| vec![true, i % 5 == 4];
        assert!(feed(&mut l, &mut at, 400, lost).is_some());
        assert_eq!(feed(&mut l, &mut at, 400, lost), None);
        assert!(l.targets[0].bad && l.targets[0].base() <= BASE_MAX);
        assert!(feed(&mut l, &mut at, 10, |_| vec![true, true]).is_some());
    }

    /// A resolver that only starts to answer later is judged from then on.
    #[test]
    fn a_late_target_is_judged_from_its_first_answers() {
        let mut at = Instant::now();
        let mut l = Line::new(1);
        assert_eq!(feed(&mut l, &mut at, 200, |_| vec![true]), None);
        // A stray answer does not make it one to judge.
        assert_eq!(feed(&mut l, &mut at, 200, |i| vec![i != 100]), None);
        assert_eq!(l.loss(), None);
        assert_eq!(feed(&mut l, &mut at, 100, |_| vec![false]), None);
        assert_eq!(l.loss(), Some(0.0));
        assert!(feed(&mut l, &mut at, 10, |_| vec![true]).is_some());
    }

    #[test]
    fn a_loss_that_outlives_the_pause_is_not_ours() {
        let mut at = Instant::now();
        let mut l = calm_line(&mut at);
        let first = feed(&mut l, &mut at, 60, every(5)).expect("trips");
        let rest = NOT_OURS.as_secs() as usize / 2;
        let left = first + rest - 60;
        feed(&mut l, &mut at, left, every(5));
        assert!(l.bad_since.is_some(), "still paused just before 10 min");
        feed(&mut l, &mut at, 5, every(5));
        assert!(l.bad_since.is_none(), "goes on");
        assert_eq!(feed(&mut l, &mut at, 600, every(5)), None, "for good");
        // The line heals: judged again.
        feed(&mut l, &mut at, 400, every(1000));
        assert!(feed(&mut l, &mut at, 60, every(5)).is_some());
    }

    /// Over loopback: a resolver that stops answering pauses the governor, and answering again
    /// releases it. Every query comes from another port.
    #[tokio::test]
    async fn a_silent_resolver_pauses_the_worker() {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let up = Arc::new(AtomicBool::new(true));
        let ports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (up2, ports2) = (up.clone(), ports.clone());
        tokio::spawn(async move {
            let mut b = [0u8; 512];
            while let Ok((n, from)) = sock.recv_from(&mut b).await {
                assert_eq!(b[..n], query([b[0], b[1]]));
                ports2.lock().unwrap().push(from.port());
                if up2.load(Ordering::Relaxed) {
                    b[2] |= 0x80;
                    let _ = sock.send_to(&b[..n], from).await;
                }
            }
        });
        let g = Arc::new(Governor::default());
        let (_tx, stop) = watch::channel(false);
        let ms = Duration::from_millis;
        start_at(vec![addr], g.clone(), stop, ms(5), ms(300));
        assert_eq!(g.paused(), Some("dns_baseline"), "held at once");
        let until = async |what: &str, f: &dyn Fn() -> bool| {
            for _ in 0..1000 {
                if f() {
                    return;
                }
                tokio::time::sleep(ms(20)).await;
            }
            panic!("never: {what}");
        };
        until("baseline", &|| g.paused().is_none()).await;
        assert!(ports.lock().unwrap().len() >= CALM_MIN);
        assert_eq!(g.dns_loss(), Some(0.0));
        assert_eq!(g.pauses(Instant::now()).0, 0, "not counted as a pause");
        up.store(false, Ordering::Relaxed);
        until("paused", &|| g.paused() == Some("dns_loss")).await;
        up.store(true, Ordering::Relaxed);
        until("released", &|| g.paused().is_none()).await;
        assert_eq!(g.pauses(Instant::now()).0, 1);
        let ports = ports.lock().unwrap();
        let distinct: std::collections::HashSet<_> = ports.iter().collect();
        assert!(ports.len() > 60 && distinct.len() * 10 > ports.len() * 9);
    }

    /// Resolvers that never answer do not hold the crawl after the first minute.
    #[tokio::test]
    async fn a_probe_that_cannot_work_releases_the_worker() {
        // Bound and silent.
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let g = Arc::new(Governor::default());
        let (_tx, stop) = watch::channel(false);
        let ms = Duration::from_millis;
        start_at(
            vec![sock.local_addr().unwrap()],
            g.clone(),
            stop.clone(),
            ms(5),
            ms(10),
        );
        assert_eq!(g.paused(), Some("dns_baseline"));
        for _ in 0..500 {
            if g.paused().is_none() {
                break;
            }
            tokio::time::sleep(ms(20)).await;
        }
        assert_eq!((g.paused(), g.dns_loss()), (None, None));
        let off = Arc::new(Governor::default());
        start(Vec::new(), off.clone(), stop);
        assert_eq!(off.paused(), None, "off: no hold");
    }
}
