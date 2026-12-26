//! The limit on what this process may cost its line, enforced per unit of work.
//!
//! [`crate::netledger`] counts what every sender costs the router. With [`Limits`] set
//! ([`Ledger::set_limits`]) it also refuses: before a unit of work starts (a sampled node, a
//! source node, an iterative lookup, a seed-check walk, a metadata fetch, a header probe) it
//! sets aside what the unit may cost at most, and the unit does not start when that is not free.
//! So a unit that starts can finish: a query in the middle of a lookup is not refused, which
//! would read as "no peers". Refused means not attempted: the caller waits, or gives the
//! work back, and nothing loses a try.
//!
//! - **Destinations**: distinct addresses contacted in the last 300 s, exact (hashes, not the
//!   ledger's sketch). An address already in the window is free.
//! - **Entries**: the router entries the ledger estimates, read again every [`ENTRIES_EVERY`],
//!   with every flow opened since then on top.
//! - Trackers, relays and HTTP have limits of their own ([`crate::netbudget`]). Their share is
//!   kept free for them, and is not refused here.
//! - Each [`Kind`] but the two that bring torrents in ([`Kind::Source`], [`Kind::Fetch`]) has a
//!   largest share, so that small units cannot starve large ones.
//! - [`Kind::Walk`] and [`Kind::Lookup`] need [`LOOKUP_NODES`] free at one instant. While they are
//!   asked for, what they do not use of their share is kept free of the others: with the window
//!   full, room comes back a few addresses a second, and fetches would take each as it comes.
//!
//! What comes in costs the router too and cannot be refused: only our answers are.
//!
//! The window is in memory. A process that starts again soon after it sent something cannot know
//! which addresses the router still remembers: it starts nothing for the rest of that window
//! ([`Ledger::hold_for`]).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use crate::api::NetLineState;
use crate::netledger::{Class, Ledger, Slices};

/// How long a destination costs the router its route-cache entry.
pub const WINDOW: Duration = Duration::from_secs(300);
const WINDOW_MS: u64 = WINDOW.as_millis() as u64;
/// How often destinations past the window are dropped (they count until then).
const SWEEP_MS: u64 = 1_000;
/// How often the ledger's entries are summed again.
const ENTRIES_EVERY: u64 = 500;
/// How often a waiting unit asks again.
const POLL: Duration = Duration::from_millis(250);

/// What a lookup or a walk sets aside: about twice what one asks on average.
pub const LOOKUP_NODES: usize = 40;

/// A kind of work with a share of the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// One pool node asked for hashes or for more nodes, or pinged.
    Sample = 0,
    /// One iterative lookup of the crawler.
    Lookup = 1,
    /// One seed-check DHT walk.
    Walk = 2,
    /// The further peers of one header probe.
    Probe = 3,
    /// One answer to another DHT node.
    Reply = 4,
    /// One node asked for the peers of what it named.
    Source = 5,
    /// The peers of one metadata fetch.
    Fetch = 6,
}

const KINDS: [Kind; 7] = [
    Kind::Sample,
    Kind::Lookup,
    Kind::Walk,
    Kind::Probe,
    Kind::Reply,
    Kind::Source,
    Kind::Fetch,
];
/// Trackers, relays, HTTP: a payer without a unit.
const SERVICE: usize = KINDS.len();
const PAYERS: usize = KINDS.len() + 1;

impl Kind {
    pub fn code(self) -> &'static str {
        match self {
            Kind::Sample => "sample",
            Kind::Lookup => "lookup",
            Kind::Walk => "walk",
            Kind::Probe => "probe",
            Kind::Reply => "reply",
            Kind::Source => "source",
            Kind::Fetch => "fetch",
        }
    }

    /// The most it may use of what trackers and server calls leave. The capped ones add up to
    /// three quarters: a quarter is always left for sources and fetches.
    fn share(self) -> f64 {
        match self {
            Kind::Sample | Kind::Walk => 0.2,
            Kind::Lookup => 0.15,
            Kind::Probe | Kind::Reply => 0.1,
            Kind::Source | Kind::Fetch => 1.0,
        }
    }

    /// Its share is a smallest one too, for [`WINDOW_MS`] after it last asked.
    fn guaranteed(self) -> bool {
        matches!(self, Kind::Lookup | Kind::Walk)
    }

    /// How long a flow of it is an entry, for its share of the entries (TCP: an attempt nobody
    /// answered).
    fn entry_ms(self) -> u64 {
        match self {
            Kind::Probe | Kind::Fetch => 120_000,
            _ => 35_000,
        }
    }

    fn of(class: Class) -> Option<Kind> {
        Some(match class {
            Class::Dht => Kind::Sample,
            Class::DhtReply => Kind::Reply,
            Class::Walk => Kind::Walk,
            Class::Metadata => Kind::Fetch,
            Class::Probe => Kind::Probe,
            Class::Tracker | Class::Other => return None,
        })
    }
}

/// How long one flow of a tracker or server call is an entry (a closed TCP connection).
pub const SERVICE_ENTRY_SECS: u32 = 120;

/// What this process may cost its line. None: no limit of that sort.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    /// Distinct public destinations in any 300 s.
    pub dests: Option<u32>,
    /// Router entries at once, as the ledger estimates them.
    pub entries: Option<u32>,
    /// Of each, the part kept for trackers, relays and server calls.
    pub service_dests: u32,
    pub service_entries: u32,
}

/// One limit: what is used and set aside, by payer.
#[derive(Clone, Copy)]
struct Room {
    max: u64,
    service: u64,
}

impl Room {
    fn new(max: Option<u32>, service: u32) -> Option<Self> {
        max.map(|max| Self {
            max: max.into(),
            service: service.into(),
        })
    }

    fn cap(&self, k: Kind) -> u64 {
        let free = self.max.saturating_sub(self.service);
        ((free as f64 * k.share()) as u64).max(1)
    }

    /// How much more `k` may use: `used` in all, `service` of it by trackers and server calls,
    /// `mine` and `held` of it by kind.
    fn left(&self, k: Kind, used: u64, service: u64, by: &Shares) -> u64 {
        let kept = self.service.saturating_sub(service);
        let others: u64 = KINDS
            .iter()
            .filter(|g| **g != k && by.asking[**g as usize])
            .map(|g| self.cap(*g).saturating_sub(by.of(*g)))
            .sum();
        let free = (self.max).saturating_sub(used + by.held.iter().sum::<u64>() + kept + others);
        if k.share() >= 1.0 {
            free
        } else {
            free.min(self.cap(k).saturating_sub(by.of(k)))
        }
    }
}

/// What each kind uses and has set aside, and whether its share is kept for it.
struct Shares<'a> {
    mine: [u64; KINDS.len()],
    held: &'a [u64; KINDS.len()],
    asking: [bool; KINDS.len()],
}

impl Shares<'_> {
    fn of(&self, k: Kind) -> u64 {
        self.mine[k as usize] + self.held[k as usize]
    }
}

struct State {
    /// Destination → when it was last contacted, and who paid for it.
    seen: HashMap<u64, (u64, u8)>,
    swept: u64,
    /// Destinations in `seen` by payer.
    dests: [u64; PAYERS],
    /// Set aside by units under way. Entries stay so until the unit ends, those it opened
    /// included: they may not have left yet.
    held_dests: [u64; KINDS.len()],
    held_entries: [u64; KINDS.len()],
    /// Flows opened lately, by payer.
    opened: [Slices; PAYERS],
    /// When a unit of each kind was last asked for.
    asked: [Option<u64>; KINDS.len()],
    /// The ledger's entries, when they were summed, and the flows opened until then.
    entries: Option<(u64, u64, u64)>,
    admitted: [u64; KINDS.len()],
    refused: [u64; KINDS.len()],
    unpaid: u64,
}

/// The limits in force and what counts against them.
pub(crate) struct Line {
    limits: Limits,
    dests: Option<Room>,
    entries: Option<Room>,
    /// Nothing starts before ([`Ledger::hold_for`]).
    held_until: AtomicU64,
    st: Mutex<State>,
    /// One waiting unit per kind asks, the others queue behind it.
    turns: [tokio::sync::Mutex<()>; KINDS.len()],
}

impl State {
    fn asking(&self, now: u64) -> [bool; KINDS.len()] {
        let lately = |t: u64| t + WINDOW_MS > now;
        KINDS.map(|k| k.guaranteed() && self.asked[k as usize].is_some_and(lately))
    }

    fn live(&self, h: u64, now: u64) -> bool {
        self.seen.get(&h).is_some_and(|(t, _)| t + WINDOW_MS > now)
    }

    fn sweep(&mut self, now: u64) {
        if now < self.swept + SWEEP_MS {
            return;
        }
        self.swept = now;
        let dests = &mut self.dests;
        self.seen.retain(|_, (t, payer)| {
            let live = *t + WINDOW_MS > now;
            dests[usize::from(*payer)] -= u64::from(!live);
            live
        });
    }

    /// `h` is contacted now; it is `payer`'s unless it was in the window.
    fn contacted(&mut self, h: u64, payer: usize, now: u64) {
        let live = self.live(h, now);
        let e = self.seen.entry(h);
        if let std::collections::hash_map::Entry::Occupied(mut e) = e {
            let (t, by) = e.get_mut();
            *t = now;
            if !live {
                self.dests[usize::from(*by)] -= 1;
                self.dests[payer] += 1;
                *by = payer as u8;
            }
        } else {
            self.seen.insert(h, (now, payer as u8));
            self.dests[payer] += 1;
        }
    }
}

impl Line {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            limits,
            dests: Room::new(limits.dests, limits.service_dests),
            entries: Room::new(limits.entries, limits.service_entries),
            held_until: AtomicU64::new(0),
            st: Mutex::new(State {
                seen: HashMap::new(),
                swept: 0,
                dests: [0; PAYERS],
                held_dests: [0; KINDS.len()],
                held_entries: [0; KINDS.len()],
                opened: std::array::from_fn(|i| {
                    let ms = KINDS.get(i).map(|k| k.entry_ms());
                    Slices::new(ms.unwrap_or(u64::from(SERVICE_ENTRY_SECS) * 1000))
                }),
                asked: [None; KINDS.len()],
                entries: None,
                admitted: [0; KINDS.len()],
                refused: [0; KINDS.len()],
                unpaid: 0,
            }),
            turns: Default::default(),
        }
    }

    fn held(&self, now: u64) -> bool {
        now < self.held_until.load(Relaxed)
    }

    /// The ledger saw a packet leave for `h` (every send passes here).
    pub(crate) fn sent(&self, class: Class, h: u64, now: u64) {
        let kind = Kind::of(class);
        let payer = kind.map_or(SERVICE, |k| k as usize);
        let mut st = self.st.lock().unwrap();
        if kind.is_none() {
            st.opened[SERVICE].add(now);
        }
        if self.dests.is_some() {
            if kind.is_some() && !st.live(h, now) {
                st.unpaid += 1;
            }
            st.contacted(h, payer, now);
        }
    }

    /// Entries now: the last sum and the flows opened since (none is taken off before the next).
    fn entries_now(&self, st: &mut State, ledger: &Ledger, now: u64) -> u64 {
        let flows = ledger.flows_opened();
        match st.entries {
            Some((at, n, then)) if now < at + ENTRIES_EVERY => n + flows.saturating_sub(then),
            _ => {
                let n = ledger.entries(now);
                st.entries = Some((now, n, flows));
                n
            }
        }
    }

    /// Destinations `k` may still use now.
    fn dests_left(&self, st: &mut State, k: Kind, now: u64) -> u64 {
        let Some(room) = self.dests else {
            return u64::MAX;
        };
        st.sweep(now);
        let by = Shares {
            mine: std::array::from_fn(|i| st.dests[i]),
            held: &st.held_dests,
            asking: st.asking(now),
        };
        room.left(k, st.seen.len() as u64, st.dests[SERVICE], &by)
    }

    /// Entries `k` may still open now.
    fn entries_left(&self, st: &mut State, l: &Ledger, k: Kind, now: u64) -> u64 {
        let Some(room) = self.entries else {
            return u64::MAX;
        };
        let used = self.entries_now(st, l, now);
        let by = Shares {
            mine: std::array::from_fn(|i| st.opened[i].sum(now)),
            held: &st.held_entries,
            asking: st.asking(now),
        };
        room.left(k, used, st.opened[SERVICE].sum(now), &by)
    }

    /// What a unit of `want` destinations sets aside. One larger than its kind may ever get starts
    /// with that.
    fn size(&self, kind: Kind, want: usize) -> (u64, u64) {
        let most = |r: Option<Room>| r.map_or(0, |r| r.cap(kind).min(want.max(1) as u64));
        (most(self.dests), most(self.entries))
    }
}

/// What one unit of work may cost. What it did not use is free again when it is dropped.
#[must_use = "dropping it gives the room back"]
pub struct Unit {
    on: Option<(Arc<Ledger>, Arc<Line>)>,
    kind: Kind,
    /// Destinations left, entries set aside, flows opened.
    m: Mutex<(u64, u64, u64)>,
    short: AtomicBool,
}

impl Unit {
    /// Without a limit.
    pub fn free() -> Self {
        Self {
            on: None,
            kind: Kind::Fetch,
            m: Mutex::default(),
            short: AtomicBool::new(false),
        }
    }

    /// Whether the unit may open a flow to `ip` now: right before the send, or a pace wait
    /// before it. An address in the window costs no destination. Past what was set aside, it
    /// may as long as there is room.
    pub fn take(&self, ip: IpAddr) -> bool {
        let Some((ledger, line)) = &self.on else {
            return true;
        };
        let Some(h) = ledger.counted(ip) else {
            return true;
        };
        let (k, now) = (self.kind as usize, ledger.now());
        let mut st = line.st.lock().unwrap();
        let mut m = self.m.lock().unwrap();
        let (left, held, opened) = &mut *m;
        let new = line.dests.is_some() && !st.live(h, now);
        let limited = line.entries.is_some();
        if line.held(now)
            || new && *left == 0 && line.dests_left(&mut st, self.kind, now) == 0
            || limited
                && *opened >= *held
                && line.entries_left(&mut st, ledger, self.kind, now) == 0
        {
            st.refused[k] += 1;
            self.short.store(true, Relaxed);
            return false;
        }
        if new && *left > 0 {
            *left -= 1;
            st.held_dests[k] -= 1;
        }
        if line.dests.is_some() {
            st.contacted(h, k, now);
        }
        if limited {
            if *opened >= *held {
                *held += 1;
                st.held_entries[k] += 1;
            }
            *opened += 1;
            st.opened[k].add(now);
        }
        true
    }

    /// Whether [`take`](Self::take) refused it something: what it did not find proves nothing.
    pub fn cut_short(&self) -> bool {
        self.short.load(Relaxed)
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        if let Some((_, line)) = &self.on {
            let (left, held, _) = *self.m.get_mut().unwrap_or_else(|e| e.into_inner());
            let mut st = line.st.lock().unwrap_or_else(|e| e.into_inner());
            st.held_dests[self.kind as usize] -= left;
            st.held_entries[self.kind as usize] -= held;
        }
    }
}

impl Ledger {
    /// Limit what the process may cost its line from now on (None: only count).
    pub fn set_limits(&self, limits: Option<Limits>) {
        *self.line.write().unwrap() = limits.map(|l| Arc::new(Line::new(l)));
    }

    /// Start no unit of work for `wait` from now on, whatever room there is: another run of this
    /// program contacted addresses that this one does not know. Needs limits, and ends with them.
    pub fn hold_for(&self, wait: Duration) {
        if let Some(line) = self.limited() {
            let until = self.now() + wait.as_millis() as u64;
            line.held_until.store(until, Relaxed);
        }
    }

    /// What is left of [`hold_for`](Self::hold_for).
    pub fn held(&self) -> Option<Duration> {
        let until = self.limited()?.held_until.load(Relaxed);
        let left = until.saturating_sub(self.now());
        (left > 0).then(|| Duration::from_millis(left))
    }

    fn limited(&self) -> Option<Arc<Line>> {
        self.line.read().unwrap().clone()
    }

    fn admit(self: &Arc<Self>, line: &Arc<Line>, kind: Kind, want: usize) -> Option<Unit> {
        let now = self.now();
        let (d, e) = line.size(kind, want);
        let mut st = line.st.lock().unwrap();
        st.asked[kind as usize] = Some(now);
        if line.held(now)
            || line.dests_left(&mut st, kind, now) < d
            || line.entries_left(&mut st, self, kind, now) < e
        {
            return None;
        }
        st.held_dests[kind as usize] += d;
        st.held_entries[kind as usize] += e;
        st.admitted[kind as usize] += 1;
        Some(Unit {
            on: Some((self.clone(), line.clone())),
            kind,
            m: Mutex::new((d, e, 0)),
            short: AtomicBool::new(false),
        })
    }

    /// How many units of `want` destinations could start now (`usize::MAX`: no limit). It counts as
    /// asking for one: a [guaranteed](Kind::guaranteed) share is kept free from then on.
    pub fn room(self: &Arc<Self>, kind: Kind, want: usize) -> usize {
        let Some(line) = self.limited() else {
            return usize::MAX;
        };
        let now = self.now();
        let (d, e) = line.size(kind, want);
        let mut st = line.st.lock().unwrap();
        st.asked[kind as usize] = Some(now);
        if line.held(now) {
            return 0;
        }
        let n = (line.dests_left(&mut st, kind, now) / d.max(1))
            .min(line.entries_left(&mut st, self, kind, now) / e.max(1));
        usize::try_from(n).unwrap_or(usize::MAX)
    }

    /// Set aside `want` destinations for one unit of work. None: no room, do not start it.
    pub fn try_start(self: &Arc<Self>, kind: Kind, want: usize) -> Option<Unit> {
        let Some(line) = self.limited() else {
            return Some(Unit::free());
        };
        let unit = self.admit(&line, kind, want);
        if unit.is_none() {
            line.st.lock().unwrap().refused[kind as usize] += 1;
        }
        unit
    }

    /// [`try_start`](Self::try_start) for work that contacts `ip` and nobody else.
    pub fn try_one(self: &Arc<Self>, kind: Kind, ip: IpAddr) -> Option<Unit> {
        let Some(line) = self.limited() else {
            return Some(Unit::free());
        };
        let unit = Unit {
            on: Some((self.clone(), line.clone())),
            kind,
            m: Mutex::default(),
            short: AtomicBool::new(false),
        };
        if !unit.take(ip) {
            return None;
        }
        line.st.lock().unwrap().admitted[kind as usize] += 1;
        Some(unit)
    }

    /// [`try_one`](Self::try_one), waiting for the room.
    pub async fn one(self: &Arc<Self>, kind: Kind, ip: IpAddr) -> Unit {
        loop {
            if let Some(u) = self.try_one(kind, ip) {
                return u;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// [`try_start`](Self::try_start), waiting up to `wait` for the room, in order of arrival.
    pub async fn start(self: &Arc<Self>, kind: Kind, want: usize, wait: Duration) -> Option<Unit> {
        let Some(line) = self.limited() else {
            return Some(Unit::free());
        };
        let until = Instant::now() + wait;
        let turn = async {
            let _turn = line.turns[kind as usize].lock().await;
            loop {
                if let Some(u) = self.admit(&line, kind, want) {
                    return u;
                }
                tokio::time::sleep(POLL).await;
            }
        };
        let unit = tokio::time::timeout_at(until, turn).await.ok();
        if unit.is_none() {
            line.st.lock().unwrap().refused[kind as usize] += 1;
        }
        unit
    }

    /// The limits and what counts against them. None without limits.
    pub fn line_state(&self) -> Option<NetLineState> {
        let line = self.limited()?;
        let now = self.now();
        let mut st = line.st.lock().unwrap();
        st.sweep(now);
        let by_kind = |v: &[u64]| {
            KINDS
                .iter()
                .zip(v)
                .filter(|(_, n)| **n > 0)
                .map(|(k, n)| (k.code().to_string(), *n))
                .collect()
        };
        Some(NetLineState {
            max_dests: line.limits.dests.map(u64::from),
            dests: st.seen.len() as u64,
            max_entries: line.limits.entries.map(u64::from),
            entries: self.entries(now),
            admitted: by_kind(&st.admitted),
            refused: by_kind(&st.refused),
            unpaid: st.unpaid,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr};

    fn ip(n: u32) -> IpAddr {
        IpAddr::V4(Ipv4Addr::from(0x0800_0000 + n))
    }

    async fn secs(n: u64) {
        tokio::time::advance(Duration::from_secs(n)).await;
    }

    fn ledger(limits: Limits) -> Arc<Ledger> {
        let l = Arc::new(Ledger::new());
        l.set_limits(Some(limits));
        l
    }

    fn dests(max: u32, service: u32) -> Arc<Ledger> {
        ledger(Limits {
            dests: Some(max),
            service_dests: service,
            ..Limits::default()
        })
    }

    fn used(l: &Ledger) -> u64 {
        l.line_state().unwrap().dests
    }

    #[tokio::test(start_paused = true)]
    async fn without_limits_everything_starts() {
        let l = Arc::new(Ledger::new());
        let u = l.try_start(Kind::Walk, 1_000_000).unwrap();
        assert!(u.take(ip(1)) && !u.cut_short());
        assert!(l.try_one(Kind::Sample, ip(2)).is_some());
        assert!(l.start(Kind::Fetch, 9, Duration::ZERO).await.is_some());
        assert_eq!(l.line_state(), None);
    }

    /// The room is set aside whole or not at all, and what a unit left over is free again.
    #[tokio::test(start_paused = true)]
    async fn a_unit_starts_only_if_all_of_it_fits() {
        let l = dests(100, 0);
        let a = l.try_start(Kind::Fetch, 60).unwrap();
        assert!(l.try_start(Kind::Fetch, 60).is_none());
        for i in 0..10 {
            assert!(a.take(ip(i)));
        }
        drop(a);
        assert_eq!(used(&l), 10);
        let b = l.try_start(Kind::Fetch, 90).unwrap();
        assert!(l.try_start(Kind::Fetch, 1).is_none());
        drop(b);
        let s = l.line_state().unwrap();
        assert_eq!(s.admitted, [("fetch".to_string(), 2)]);
        assert_eq!(s.refused, [("fetch".to_string(), 2)]);
    }

    /// A unit under way keeps its room whatever starts meanwhile; past it, it may use what is
    /// free, and knows when something was refused.
    #[tokio::test(start_paused = true)]
    async fn a_started_unit_can_finish() {
        let l = dests(20, 0);
        let a = l.try_start(Kind::Fetch, 10).unwrap();
        let b = l.try_start(Kind::Source, 8).unwrap();
        for i in 0..8 {
            assert!(b.take(ip(100 + i)));
        }
        for i in 0..12 {
            assert!(a.take(ip(i)), "{i}");
        }
        assert!(!a.cut_short());
        assert!(!a.take(ip(12)));
        assert!(a.cut_short() && !b.cut_short());
        assert_eq!(used(&l), 20);
        // In the window: free, whoever paid.
        assert!(a.take(ip(100)) && b.take(ip(3)));
        assert!(l.try_one(Kind::Fetch, ip(3)).is_some());
        assert!(l.try_one(Kind::Fetch, ip(50)).is_none());
    }

    /// A destination counts for 300 s after its last packet.
    #[tokio::test(start_paused = true)]
    async fn the_window_moves_with_the_last_packet() {
        let l = dests(10, 0);
        for i in 0..10 {
            assert!(l.try_one(Kind::Fetch, ip(i)).is_some());
        }
        secs(200).await;
        l.udp(Class::Dht, 1, SocketAddr::new(ip(0), 1));
        secs(99).await;
        assert!(l.try_one(Kind::Fetch, ip(10)).is_none());
        secs(2).await;
        assert_eq!(used(&l), 1);
        assert!(l.try_one(Kind::Fetch, ip(10)).is_some());
        assert_eq!(l.line_state().unwrap().unpaid, 0);
        secs(302).await;
        assert_eq!(used(&l), 0);
    }

    /// Trackers and server calls find their share free, however busy the crawl; what they use
    /// comes out of it.
    #[tokio::test(start_paused = true)]
    async fn the_share_of_trackers_and_server_calls_stays_free() {
        let l = dests(100, 30);
        let n = (0..200)
            .filter(|i| l.try_one(Kind::Fetch, ip(*i)).is_some())
            .count();
        assert_eq!(n, 70);
        for i in 0..30 {
            l.tcp_unseen(Class::Tracker, ip(1000 + i));
        }
        assert_eq!(used(&l), 100);
        assert_eq!(l.line_state().unwrap().unpaid, 0);
        assert!(l.try_one(Kind::Fetch, ip(300)).is_none());
    }

    /// Walks stay within their share when nothing else runs, and small units cannot take the
    /// room of large ones.
    #[tokio::test(start_paused = true)]
    async fn kinds_have_a_largest_share() {
        let l = dests(1000, 0);
        let walks: Vec<_> = (0..20).map_while(|_| l.try_start(Kind::Walk, 40)).collect();
        assert_eq!(walks.len(), 5);
        let n = (0..1000)
            .filter(|i| l.try_one(Kind::Sample, ip(*i)).is_some())
            .count();
        assert_eq!(n, 200);
        let capped: f64 = KINDS.iter().map(|k| k.share()).filter(|s| *s < 1.0).sum();
        assert!((capped - 0.75).abs() < 1e-9, "{capped}");
        assert!(l.try_start(Kind::Fetch, 600).is_some());
        // Larger than its share will ever be: it starts with all of it.
        drop(walks);
        assert!(l.try_start(Kind::Walk, 5000).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn entries_are_limited_too() {
        let l = ledger(Limits {
            entries: Some(100),
            service_entries: 20,
            ..Limits::default()
        });
        // The same address again and again costs an entry each time (a new connection).
        let connect = |l: &Arc<Ledger>| {
            let u = l.try_one(Kind::Fetch, ip(1))?;
            drop(l.tcp(Class::Metadata, ip(1)));
            drop(u);
            Some(())
        };
        let n = (0..200).map_while(|_| connect(&l)).count();
        assert_eq!(n, 80);
        assert_eq!(l.state().entries, 80);
        // A flow set aside is not counted before it opens, but is not given away either.
        secs(121).await;
        let u = l.try_start(Kind::Fetch, 80).unwrap();
        assert!(connect(&l).is_none());
        for i in 0..80 {
            assert!(u.take(ip(i)));
        }
        assert!(!u.take(ip(80)));
        drop(u);
        assert!(connect(&l).is_some());
    }

    /// A share is kept only while somebody asks for it, and `room` says what may start.
    #[tokio::test(start_paused = true)]
    async fn a_share_is_kept_for_those_who_ask() {
        let l = dests(1000, 0);
        assert!(l.try_start(Kind::Fetch, 1000).is_some());
        assert_eq!(l.room(Kind::Walk, 40), 5);
        assert!(l.try_start(Kind::Fetch, 801).is_none());
        let f = l.try_start(Kind::Fetch, 800).unwrap();
        assert_eq!(l.room(Kind::Walk, 40), 5);
        // One of them started: the rest is still kept.
        let w = l.try_start(Kind::Walk, 40).unwrap();
        assert_eq!(l.room(Kind::Walk, 40), 4);
        assert!(l.try_start(Kind::Fetch, 1).is_none());
        // A lookup gets no more than what is left of its own, here nothing.
        assert_eq!(l.room(Kind::Lookup, 40), 0);
        drop((w, f));
        secs(301).await;
        assert!(l.try_start(Kind::Fetch, 1000).is_some());
        assert_eq!(Arc::new(Ledger::new()).room(Kind::Walk, 40), usize::MAX);
    }

    /// The entries are summed twice a second; what opens in between counts at once.
    #[tokio::test(start_paused = true)]
    async fn new_flows_count_before_the_next_sum() {
        let l = ledger(Limits {
            entries: Some(50),
            ..Limits::default()
        });
        assert!(l.try_one(Kind::Fetch, ip(0)).is_some());
        for i in 0..50 {
            l.udp(Class::Dht, 1, SocketAddr::new(ip(i), 1));
        }
        assert!(l.try_one(Kind::Fetch, ip(0)).is_none());
        secs(31).await;
        assert!(l.try_one(Kind::Fetch, ip(0)).is_some());
    }

    /// A large unit that waits is served before small ones of its kind that came later, and a
    /// wait that ends without room is a refusal.
    #[tokio::test(start_paused = true)]
    async fn waiting_units_are_served_in_order() {
        let l = dests(10, 0);
        for i in 0..10 {
            assert!(l.try_one(Kind::Fetch, ip(i)).is_some());
        }
        let none = l.start(Kind::Fetch, 1, Duration::from_secs(5)).await;
        assert!(none.is_none());
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for want in [10usize, 1] {
            let (l, order) = (l.clone(), order.clone());
            tasks.push(tokio::spawn(async move {
                let u = l.start(Kind::Fetch, want, Duration::from_secs(900)).await;
                order.lock().unwrap().push((want, u.is_some()));
            }));
            tokio::task::yield_now().await;
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [(10, true), (1, true)]);
    }

    /// An hour of the `home` limits with fetches always waiting: walks and lookups go on. (A share
    /// was only a largest one: fetches took every address that came free, 40 at once never were,
    /// and both stopped within the hour.)
    #[tokio::test(start_paused = true)]
    async fn waiting_fetches_do_not_starve_walks_and_lookups() {
        for peers in [6, 12] {
            let l = ledger(Limits {
                dests: Some(1024),
                entries: Some(4096),
                service_dests: 136,
                service_entries: 600,
            });
            let next = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let done = Arc::new(Mutex::new([[0u32; KINDS.len()]; 4]));
            let began = Instant::now();
            let mut tasks = tokio::task::JoinSet::new();
            // What each asks at most, what it uses, how long it takes, and how many run at once.
            for (kind, want, uses, secs, at_once) in [
                (Kind::Fetch, peers, peers, 5, 8),
                (Kind::Walk, LOOKUP_NODES, 21, 8, 3),
                (Kind::Lookup, LOOKUP_NODES, 21, 8, 3),
            ] {
                for _ in 0..at_once {
                    let (l, next, done) = (l.clone(), next.clone(), done.clone());
                    tasks.spawn(async move {
                        loop {
                            let wait = Duration::from_secs(60);
                            let Some(u) = l.start(kind, want, wait).await else {
                                continue;
                            };
                            let quarter = began.elapsed().as_secs() / 900;
                            if let Some(q) = done.lock().unwrap().get_mut(quarter as usize) {
                                q[kind as usize] += 1;
                            }
                            for _ in 0..uses {
                                assert!(u.take(ip(next.fetch_add(1, Relaxed))));
                            }
                            tokio::time::sleep(Duration::from_secs(secs)).await;
                        }
                    });
                }
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
            tasks.shutdown().await;
            let done = done.lock().unwrap();
            eprintln!("{peers} peers, by quarter and kind: {done:?}");
            for q in done.iter() {
                let of = |k: Kind| q[k as usize];
                let all = (of(Kind::Walk), of(Kind::Lookup), of(Kind::Fetch));
                assert!(all.0 >= 12 && all.1 >= 9, "{peers} peers: {done:?}");
                assert!(all.2 * peers as u32 >= 600, "{peers} peers: {done:?}");
            }
        }
    }

    /// After a restart nothing starts until the window of the run before has passed: not even
    /// for an address a server call has just used. What waits for room gets it then.
    #[tokio::test(start_paused = true)]
    async fn a_held_line_starts_nothing() {
        let l = Arc::new(Ledger::new());
        l.hold_for(WINDOW);
        assert_eq!(l.held(), None, "no limits, nothing to keep to");
        assert!(l.try_one(Kind::Fetch, ip(1)).is_some());
        let l = dests(100, 10);
        l.hold_for(Duration::from_secs(200));
        l.tcp_unseen(Class::Other, ip(1));
        for k in KINDS {
            assert!(l.try_start(k, 1).is_none(), "{k:?}");
            assert!(l.try_one(k, ip(1)).is_none(), "{k:?}");
            assert_eq!(l.room(k, 1), 0, "{k:?}");
        }
        secs(150).await;
        assert_eq!(l.held(), Some(Duration::from_secs(50)));
        let began = Instant::now();
        let u = l.start(Kind::Walk, 8, Duration::from_secs(60)).await;
        assert!(u.is_some());
        assert!(began.elapsed() >= Duration::from_secs(50));
        assert_eq!(l.held(), None);
        assert!(l.try_one(Kind::Fetch, ip(2)).is_some());
        // Entries alone are forgotten too.
        let l = ledger(Limits {
            entries: Some(100),
            ..Limits::default()
        });
        l.hold_for(WINDOW);
        assert!(l.try_start(Kind::Fetch, 1).is_none());
    }

    /// Server calls and the probes of the line are not the work a restart has to wait for: they
    /// go on all the time.
    #[tokio::test(start_paused = true)]
    async fn the_last_work_is_remembered() {
        let l = Ledger::new();
        l.tcp_unseen(Class::Other, ip(1));
        l.udp(Class::Dht, 1, "127.0.0.1:1".parse().unwrap());
        assert_eq!(l.since_work(), None);
        l.udp(Class::Tracker, 1, SocketAddr::new(ip(1), 1));
        secs(20).await;
        l.tcp_unseen(Class::Other, ip(1));
        assert_eq!(l.since_work(), Some(Duration::from_secs(20)));
    }

    /// Addresses that never cross the router cost nothing here either.
    #[tokio::test(start_paused = true)]
    async fn local_addresses_are_free() {
        let l = dests(1, 0);
        assert!(l.try_one(Kind::Fetch, ip(1)).is_some());
        for a in ["127.0.0.1", "192.168.0.1", "100.64.0.1"] {
            let a = a.parse().unwrap();
            assert!(l.try_one(Kind::Fetch, a).is_some(), "{a}");
        }
        assert_eq!(used(&l), 1);
    }

    /// A send no unit paid for shows (it cannot be stopped any more).
    #[tokio::test(start_paused = true)]
    async fn sends_without_a_unit_are_counted() {
        let l = dests(10, 0);
        l.udp(Class::Walk, 1, SocketAddr::new(ip(1), 1));
        l.udp(Class::Walk, 1, SocketAddr::new(ip(1), 1));
        let s = l.line_state().unwrap();
        assert_eq!((s.dests, s.unpaid), (1, 1));
    }
}
