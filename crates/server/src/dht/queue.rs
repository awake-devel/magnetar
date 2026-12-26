//! In-memory queue of the hashes to collect peers for (docs/DHT.md §3.7): bounded, in one of two
//! orders ([`Collect`]).
//!
//! **By source** ([`FetchQueue::by_source`], the default): sampled hashes wait in one lane per
//! node that named them, and one task per node asks it for each ([`FetchQueue::next_source`],
//! [`FetchQueue::next_of`]). Announced hashes come with their peer and go first. What is left needs
//! a full lookup and waits in the lookup lane: hashes no source could serve (or only with peers that
//! failed), and those only heard of in a `get_peers`. That lane is short and does not count as [`backlog`](FetchQueue::backlog):
//! lookups are rationed, so it is always full, and must not stop the finding of new hashes. What
//! falls out of it is handed back ([`FetchQueue::take_skipped`]) to be reported as not tried.
//!
//! **By lookup** ([`FetchQueue::new`]): three priorities, 2 announce with a peer, 1 sampled, 0
//! incoming `get_peers`.
//!
//! In both, the newest goes first (a freshly sampled hash is the one whose swarm and sampling node
//! are most likely still there), and overflow drops the **oldest** entry of the lowest lane, which
//! keeps its `dht_seen` lease and is due again when that ends (D60).

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddrV4;

use magnetar_core::dht::{Id, Via};
use tokio::time::Instant;

pub const DEFAULT_CAP: usize = 100_000;
/// Hashes waiting for one source node, at most (one sample names 20); more go to the lookup lane.
pub const SOURCE_CAP: usize = 40;
/// Hashes waiting for a lookup, at most, when collecting by source.
pub const LOOKUP_CAP: usize = 2_000;

/// How a worker finds peers for the hashes it sampled (`MAGNETAR_DHT_COLLECT`).
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Collect {
    /// Ask the node that named them, one after the other; a full lookup only for the rest and
    /// only from a small share of the query rate.
    #[default]
    Source,
    /// One query to that node, then a full lookup, for every hash (the method before, kept to
    /// compare both on one line).
    Lookup,
}

impl Collect {
    pub fn as_str(self) -> &'static str {
        match self {
            Collect::Source => "source",
            Collect::Lookup => "lookup",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchItem {
    pub info_hash: Id,
    pub via: Via,
    /// The node that sampled the hash.
    pub source: Option<SocketAddrV4>,
    /// The announcing peer.
    pub peer: Option<SocketAddrV4>,
    /// The server asked for this very hash (probe backfill, D118).
    pub leased: bool,
    /// Every peer of the source failed, and how: sent to the server if a lookup does no better.
    pub failed: Option<&'static str>,
    pub queued_at: Instant,
}

impl FetchItem {
    pub fn priority(&self) -> usize {
        match (self.via, self.peer.is_some()) {
            (Via::Announce, true) => ANNOUNCED,
            (Via::Sample, _) => 1,
            _ => LOOKUP,
        }
    }
}

/// Lanes: announced with a peer; hashes that need a lookup (by source) or were only heard of (by
/// lookup). Lane 1 holds the leased hashes by source, the sampled ones by lookup.
const ANNOUNCED: usize = 2;
const LEASED: usize = 1;
const LOOKUP: usize = 0;

/// Where an announce for an already-seen hash went (D93).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attach {
    /// The queued item moved to the announce lane with the peer.
    Queued,
    /// Its peer collection is running: the peer is added to what it finds.
    Collecting,
    /// Neither queued nor being collected (Postgres triage decides).
    No,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Lane(usize),
    Source(SocketAddrV4),
}

impl Place {
    fn rank(self) -> usize {
        match self {
            Place::Lane(l) => l,
            Place::Source(_) => 1,
        }
    }
}

#[derive(Debug, Default)]
struct SourceLane {
    items: VecDeque<FetchItem>,
    /// A task is asking this node; it takes what comes in meanwhile too.
    active: bool,
}

#[derive(Debug)]
pub struct FetchQueue {
    collect: Collect,
    lanes: [VecDeque<FetchItem>; 3],
    sources: HashMap<SocketAddrV4, SourceLane>,
    /// The nodes with hashes and no task yet, newest last.
    waiting: VecDeque<SocketAddrV4>,
    /// Queued hashes and where they are.
    members: HashMap<Id, Place>,
    /// Hashes whose peer collection runs now, with a peer that announced meanwhile.
    collecting: HashMap<Id, Option<SocketAddrV4>>,
    skipped: Vec<FetchItem>,
    cap: usize,
    lookup_cap: usize,
    pub overflow: u64,
}

impl FetchQueue {
    /// A queue served by lookups ([`Collect::Lookup`]).
    pub fn new(cap: usize) -> Self {
        Self::of(Collect::Lookup, cap)
    }

    /// A queue served by the nodes that named the hashes ([`Collect::Source`]).
    pub fn by_source(cap: usize) -> Self {
        Self::of(Collect::Source, cap)
    }

    pub fn of(collect: Collect, cap: usize) -> Self {
        Self {
            collect,
            lanes: Default::default(),
            sources: HashMap::new(),
            waiting: VecDeque::new(),
            members: HashMap::new(),
            collecting: HashMap::new(),
            skipped: Vec::new(),
            cap: cap.max(1),
            lookup_cap: LOOKUP_CAP.min(cap.max(1)),
            overflow: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.members.len()
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// What has to shrink before more hashes are looked for: everything queued, but by source not
    /// the hashes that wait for a lookup.
    pub fn backlog(&self) -> usize {
        self.len() - self.lookups_waiting() + self.skipped.len()
    }

    /// By source: hashes waiting for a rationed lookup.
    pub fn lookups_waiting(&self) -> usize {
        match self.collect {
            Collect::Source => self.lanes[LOOKUP].len() + self.lanes[LEASED].len(),
            Collect::Lookup => 0,
        }
    }

    pub fn lane_lens(&self) -> [usize; 3] {
        [
            self.lanes[0].len(),
            self.lanes[1].len(),
            self.lanes[2].len(),
        ]
    }

    fn place(&self, item: &FetchItem) -> Place {
        let lane = item.priority();
        if self.collect == Collect::Lookup || lane == ANNOUNCED {
            return Place::Lane(lane);
        }
        match item.source {
            _ if item.leased => Place::Lane(LEASED),
            Some(src) if item.via == Via::Sample => {
                let full = |l: &SourceLane| l.items.len() >= SOURCE_CAP;
                if self.sources.get(&src).is_some_and(full) {
                    Place::Lane(LOOKUP)
                } else {
                    Place::Source(src)
                }
            }
            _ => Place::Lane(LOOKUP),
        }
    }

    fn put(&mut self, item: FetchItem, at: Place) {
        self.members.insert(item.info_hash, at);
        match at {
            Place::Lane(l) => {
                if self.collect == Collect::Source
                    && l == LOOKUP
                    && self.lanes[l].len() >= self.lookup_cap
                {
                    self.evict(LOOKUP);
                }
                self.lanes[l].push_back(item);
            }
            Place::Source(src) => {
                let lane = self.sources.entry(src).or_insert_with(|| {
                    self.waiting.push_back(src);
                    SourceLane::default()
                });
                lane.items.push_back(item);
            }
        }
    }

    /// Drop the oldest entry of the lowest lane up to `rank`; false when there is none.
    fn evict(&mut self, rank: usize) -> bool {
        for r in 0..=rank {
            if let Some(old) = self.lanes[r].pop_front() {
                self.members.remove(&old.info_hash);
                if self.collect == Collect::Source && r == LOOKUP {
                    self.skipped.push(old);
                } else {
                    self.overflow += 1;
                }
                return true;
            }
            if r == 1
                && let Some(src) = self.waiting.front().copied()
                && let Some(h) = self.sources[&src].items.front().map(|i| i.info_hash)
            {
                self.take(&h, Place::Source(src));
                self.overflow += 1;
                return true;
            }
        }
        false
    }

    fn take(&mut self, h: &Id, at: Place) -> Option<FetchItem> {
        let items = match at {
            Place::Lane(l) => &mut self.lanes[l],
            Place::Source(src) => &mut self.sources.get_mut(&src)?.items,
        };
        let i = items.iter().position(|it| it.info_hash == *h)?;
        let it = items.remove(i)?;
        if let Place::Source(src) = at
            && self.sources[&src].items.is_empty()
            && !self.sources[&src].active
        {
            self.sources.remove(&src);
            self.waiting.retain(|s| *s != src);
        }
        self.members.remove(h);
        Some(it)
    }

    /// Queue an item; false when it was already queued (at the same or a higher priority) or
    /// lost to overflow. A higher-priority sighting of a queued hash moves it up (D93: an
    /// incoming `get_peers` queued it at 0, the sampler or an announce sees it next), keeping
    /// the sampling node and announcer it already had.
    pub fn push(&mut self, mut item: FetchItem) -> bool {
        let at = self.place(&item);
        if let Some(&old_at) = self.members.get(&item.info_hash) {
            if old_at.rank() >= at.rank() {
                return false;
            }
            if let Some(old) = self.take(&item.info_hash, old_at) {
                item.source = item.source.or(old.source);
                item.peer = item.peer.or(old.peer);
                item.leased |= old.leased;
                item.failed = item.failed.or(old.failed);
                item.queued_at = old.queued_at.min(item.queued_at);
            }
            let at = self.place(&item);
            self.put(item, at);
            return true;
        }
        if self.members.len() >= self.cap && !self.evict(at.rank()) {
            self.overflow += 1;
            return false; // everything queued outranks it
        }
        self.put(item, at);
        true
    }

    /// The next hash of the lanes (not those waiting for their source node).
    pub fn pop(&mut self) -> Option<FetchItem> {
        let item = self.lanes.iter_mut().rev().find_map(VecDeque::pop_back)?;
        self.members.remove(&item.info_hash);
        Some(item)
    }

    /// [`pop`](Self::pop) for peer collection: the hash is marked as being collected (under the
    /// same lock, so an announce never falls between the queue and the collection). By source,
    /// a hash that was not announced needs a lookup: only if `spare` allows one (asked at most
    /// once, and only when a hash is there).
    pub fn pop_for_collection(&mut self, spare: impl FnOnce() -> bool) -> Option<FetchItem> {
        if self.collect == Collect::Source
            && self.lanes[ANNOUNCED].is_empty()
            && (self.lookups_waiting() == 0 || !spare())
        {
            return None;
        }
        let item = self.pop()?;
        self.collecting.insert(item.info_hash, None);
        Some(item)
    }

    /// The next node to ask, the newest first: the caller's until [`next_of`](Self::next_of) has
    /// nothing more or [`leave`](Self::leave).
    pub fn next_source(&mut self) -> Option<SocketAddrV4> {
        let src = self.waiting.pop_back()?;
        self.sources.get_mut(&src)?.active = true;
        Some(src)
    }

    /// The next hash to ask `src` about, marked as being collected. None ends the caller's turn.
    pub fn next_of(&mut self, src: &SocketAddrV4) -> Option<FetchItem> {
        let Some(item) = self.sources.get_mut(src)?.items.pop_front() else {
            self.sources.remove(src);
            return None;
        };
        self.members.remove(&item.info_hash);
        self.collecting.insert(item.info_hash, None);
        Some(item)
    }

    /// `src` is not worth asking any more: its hashes go to the lookup lane.
    pub fn leave(&mut self, src: &SocketAddrV4) {
        for item in self.sources.remove(src).unwrap_or_default().items {
            self.members.remove(&item.info_hash);
            self.push_lookup(item);
        }
    }

    /// The source had nothing for this hash, or only peers that failed: a lookup, when there is
    /// room for one.
    pub fn push_lookup(&mut self, mut item: FetchItem) {
        item.source = None;
        // Already there: sighted again while its source was asked.
        if !self.members.contains_key(&item.info_hash) {
            self.put(item, Place::Lane(LOOKUP));
        }
    }

    /// Hashes that fell out of the lookup lane since the last call: nobody was asked about them,
    /// or only their source (whose peers may have failed).
    pub fn take_skipped(&mut self) -> Vec<FetchItem> {
        std::mem::take(&mut self.skipped)
    }

    /// The collection of `h` ended; returns a peer that announced it meanwhile.
    pub fn collected(&mut self, h: &Id) -> Option<SocketAddrV4> {
        self.collecting.remove(h).flatten()
    }

    pub fn collecting(&self) -> usize {
        self.collecting.len()
    }

    /// An announce with `peer` for a hash the seen filter already had (D93: before, it was
    /// dropped there, so a hash whose announcer first sent `get_peers` stayed in the lowest
    /// lane without its peer).
    pub fn attach_announce(&mut self, h: Id, peer: SocketAddrV4, now: Instant) -> Attach {
        if let Some(&at) = self.members.get(&h) {
            let Some(mut it) = self.take(&h, at) else {
                return Attach::No;
            };
            if it.peer.is_none() {
                it.peer = Some(peer);
            }
            it.via = Via::Announce;
            it.queued_at = it.queued_at.min(now);
            let at = self.place(&it);
            self.put(it, at);
            return Attach::Queued;
        }
        if let Some(p) = self.collecting.get_mut(&h) {
            p.get_or_insert(peer);
            return Attach::Collecting;
        }
        Attach::No
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(b: u8, via: Via, peer: bool) -> FetchItem {
        FetchItem {
            info_hash: [b; 20],
            via,
            source: None,
            peer: peer.then(|| "1.2.3.4:5".parse().unwrap()),
            leased: false,
            failed: None,
            queued_at: Instant::now(),
        }
    }

    #[test]
    fn priorities_lifo_and_overflow() {
        let mut q = FetchQueue::new(3);
        assert!(q.push(item(1, Via::Sample, false)));
        assert!(q.push(item(2, Via::GetPeers, false)));
        assert!(q.push(item(3, Via::Sample, false)));
        assert!(!q.push(item(3, Via::Sample, false)), "already queued");
        // Full: an announce evicts the oldest lowest-priority entry (the get_peers one).
        assert!(q.push(item(4, Via::Announce, true)));
        assert_eq!(q.lane_lens(), [0, 2, 1]);
        // A get_peers sighting cannot displace sampled ones.
        assert!(!q.push(item(5, Via::GetPeers, false)));
        // Another sample displaces the oldest sample.
        assert!(q.push(item(6, Via::Sample, false)));
        assert_eq!(q.overflow, 3);
        assert_eq!(q.pop().unwrap().info_hash, [4; 20]);
        assert_eq!(q.pop().unwrap().info_hash, [6; 20], "newest first");
        assert_eq!(q.pop().unwrap().info_hash, [3; 20]);
        assert!(q.pop().is_none());
        assert!(q.is_empty());
    }

    #[test]
    fn higher_priority_sightings_move_a_hash_up() {
        let mut q = FetchQueue::new(10);
        assert!(q.push(item(1, Via::GetPeers, false)));
        let mut s = item(1, Via::Sample, false);
        s.source = Some("5.6.7.8:9".parse().unwrap());
        assert!(q.push(s), "sample outranks get_peers");
        assert_eq!(q.lane_lens(), [0, 1, 0]);
        assert!(!q.push(item(1, Via::GetPeers, false)), "never down");
        assert!(q.push(item(1, Via::Announce, true)));
        assert_eq!((q.lane_lens(), q.len()), ([0, 0, 1], 1));
        let it = q.pop().unwrap();
        assert!(
            it.peer.is_some() && it.source.is_some(),
            "kept both: {it:?}"
        );
    }

    /// The live bug (0 rows via = announce in production): the announcer's own get_peers
    /// queued the hash at the lowest lane, its announce was dropped by the seen filter.
    #[test]
    fn announce_attaches_to_queued_or_collecting_hashes() {
        let now = Instant::now();
        let peer: SocketAddrV4 = "9.9.9.9:6881".parse().unwrap();
        let mut q = FetchQueue::new(10);
        q.push(item(1, Via::GetPeers, false));
        q.push(item(2, Via::Sample, false));
        assert_eq!(q.attach_announce([1; 20], peer, now), Attach::Queued);
        assert_eq!(q.lane_lens(), [0, 1, 1]);
        let it = q.pop_for_collection(|| true).unwrap();
        assert_eq!(
            (it.info_hash, it.via, it.peer),
            ([1; 20], Via::Announce, Some(peer))
        );
        q.collected(&it.info_hash);
        // While hash 2 is being collected, an announce hands its peer over.
        let it = q.pop_for_collection(|| true).unwrap();
        assert_eq!(q.collecting(), 1);
        assert_eq!(q.attach_announce([2; 20], peer, now), Attach::Collecting);
        assert_eq!(q.collected(&it.info_hash), Some(peer));
        assert_eq!(q.collecting(), 0);
        assert_eq!(q.attach_announce([3; 20], peer, now), Attach::No);
        assert!(q.is_empty());
    }

    fn from(b: u8, src: u8) -> FetchItem {
        FetchItem {
            source: Some(node(src)),
            ..item(b, Via::Sample, false)
        }
    }

    fn node(n: u8) -> SocketAddrV4 {
        SocketAddrV4::new([5, 5, 5, n].into(), 6881)
    }

    #[test]
    fn hashes_wait_with_the_node_that_named_them() {
        let mut q = FetchQueue::by_source(100);
        for (h, src) in [(1, 1), (2, 1), (3, 2)] {
            assert!(q.push(from(h, src)));
        }
        assert!(!q.push(from(3, 1)), "already queued");
        assert_eq!((q.len(), q.backlog(), q.lane_lens()), (3, 3, [0; 3]));
        assert!(
            q.pop_for_collection(|| true).is_none(),
            "no lookup for them"
        );
        assert_eq!(q.next_source(), Some(node(2)), "newest first");
        assert_eq!(q.next_source(), Some(node(1)));
        assert_eq!(q.next_source(), None);
        let next = |q: &mut FetchQueue| q.next_of(&node(1)).map(|i| i.info_hash[0]);
        assert_eq!(next(&mut q), Some(1));
        // One task per node: what comes in meanwhile is its work too, also with an empty lane.
        assert_eq!(next(&mut q), Some(2));
        assert!(q.push(from(4, 1)));
        assert_eq!(q.next_source(), None);
        assert_eq!(next(&mut q), Some(4));
        assert_eq!(next(&mut q), None);
        assert!(q.push(from(5, 1)));
        assert_eq!(q.next_source(), Some(node(1)), "its task has ended");
        // Given up: the rest needs a lookup, without asking the node again.
        q.leave(&node(1));
        let it = q.pop_for_collection(|| true).unwrap();
        assert_eq!((it.info_hash[0], it.source), (5, None));
        assert_eq!(q.next_of(&node(2)).unwrap().info_hash[0], 3);
        assert_eq!((q.len(), q.collecting()), (0, 5));
    }

    #[test]
    fn announces_go_first_and_lookups_only_with_spare_budget() {
        let peer: SocketAddrV4 = "9.9.9.9:6881".parse().unwrap();
        let mut q = FetchQueue::by_source(100);
        q.push(from(1, 1));
        q.push(item(2, Via::GetPeers, false));
        let mut leased = item(3, Via::GetPeers, false);
        leased.leased = true;
        q.push(leased);
        q.push(item(4, Via::GetPeers, false));
        assert_eq!(
            q.attach_announce([1; 20], peer, Instant::now()),
            Attach::Queued
        );
        assert_eq!(q.next_source(), None, "its lane went with it");
        assert_eq!((q.backlog(), q.lookups_waiting()), (1, 3));
        let it = q.pop_for_collection(|| panic!("an announce needs none"));
        let it = it.unwrap();
        assert_eq!((it.info_hash[0], it.peer), (1, Some(peer)));
        assert!(q.pop_for_collection(|| false).is_none());
        for want in [3, 4, 2] {
            let it = q.pop_for_collection(|| true).unwrap();
            assert_eq!(it.info_hash[0], want, "leased first, then the newest");
        }
        assert!(q.pop_for_collection(|| panic!("nothing waits")).is_none());
        // A hash only heard of moves to the node that names it.
        q.push(item(5, Via::GetPeers, false));
        assert!(q.push(from(5, 7)));
        assert_eq!((q.lookups_waiting(), q.next_source()), (0, Some(node(7))));
    }

    #[test]
    fn full_lanes_spill_and_the_lookup_lane_is_no_backlog() {
        let id = |n: u32| {
            let mut h = [0; 20];
            h[..4].copy_from_slice(&n.to_be_bytes());
            h
        };
        let mut q = FetchQueue::by_source(DEFAULT_CAP);
        for n in 0..SOURCE_CAP as u32 + 2 {
            let mut it = from(0, 1);
            it.info_hash = id(n);
            assert!(q.push(it));
        }
        assert_eq!((q.backlog(), q.lookups_waiting()), (SOURCE_CAP, 2));
        for n in 100..100 + LOOKUP_CAP as u32 {
            let mut it = item(0, Via::GetPeers, false);
            it.info_hash = id(n);
            assert!(q.push(it));
        }
        assert_eq!(q.lookups_waiting(), LOOKUP_CAP);
        // The oldest two fell out: nobody forgets them, and nothing was lost to overflow.
        assert_eq!(q.backlog(), SOURCE_CAP + 2);
        let out: Vec<Id> = q.take_skipped().iter().map(|i| i.info_hash).collect();
        assert_eq!(out, [id(SOURCE_CAP as u32), id(SOURCE_CAP as u32 + 1)]);
        assert_eq!((q.backlog(), q.overflow), (SOURCE_CAP, 0));
        // Over the cap the oldest waiting node loses its oldest hash.
        let mut q = FetchQueue::by_source(3);
        for (h, src) in [(1, 1), (2, 1), (3, 2), (4, 3), (5, 3)] {
            assert!(q.push(from(h, src)));
        }
        assert_eq!((q.len(), q.overflow), (3, 2));
        assert_eq!(q.next_source(), Some(node(3)));
        assert_eq!(q.next_source(), Some(node(2)));
        assert_eq!(q.next_source(), None);
    }
}
