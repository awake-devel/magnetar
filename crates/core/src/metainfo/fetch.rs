//! Bounded BEP 9 metadata fetcher over TCP (docs/DHT.md §4, D56): peers → verified info dict.
//!
//! Per peer: connect (3 s) → BEP 3 handshake with the BEP 10 bit → the peer's handshake (it must
//! set the bit too) → our extended handshake → the peer's (5 s from the connect) →
//! every 16 KiB block requested at once → blocks checked and assembled → hash of the raw bytes
//! (whole peer 10 s). Per hash: ≤ 12 peers, ≤ 4 at once, 30 s from the first SYN. Global: ≤ 150
//! connection attempts/s and ≤ 350 open connections (router benchmark, D66),
//! 256 MiB of metadata in flight, 4 decodes at once, each priced before it runs (3 × its size
//! plus 112 B per bencode value, counted without allocating, plus the parse's string bound
//! `min(3 × metadata_max, 8 × size + 1 MiB)`, D110) and reserved from a decode budget of its own
//! (6 × `metadata_max` × 4); above `metadata_max / 8` values it is `too_complex`.
//!
//! Verification (BEP 52 "the encoded form as found", never a decode-encode round trip):
//! `sha1(raw) == hash` → v1 (hybrid when it also carries `meta version` 2); else
//! `sha256(raw)[..20] == hash` → a truncated v2 hash: hybrid when the dict has `pieces` (stored
//! under its SHA-1), else v2-only. Anything else fails that peer.
//!
//! Peers are untrusted: every length is checked, unknown messages are skipped within a byte
//! budget, and nothing here logs a name or path (docs/DHT.md §7.1).
//!
//! Pace: an attempt waits for its turn ([`Fetcher::turn`], the D106 [`Pacer`]) before it takes a
//! connection permit, and a fetch that is cancelled or expires leaves the queue without using a
//! turn. A hash gets one attempt until its first SYN has left, then `parallel`; hashes under way
//! go ahead of new ones, so a low rate serves few hashes fully instead of many hardly. A fetch
//! that sent no SYN is [`PeerError::NotTried`]: it says nothing about the hash.
//!
//! Peers that answered another hash lately are dialled first. An `ip:port` that did not answer,
//! or refused, is not dialled again for [`FetchConfig::dead_for`] (nothing is remembered while a
//! brake is on: a faulty line makes every peer look dead).
//!
//! Connections end with a reset ([`WriteHalf`]), so the router can drop their entry at once
//! instead of keeping it through TIME_WAIT.
//!
//! Header probes (D117, [`FetchConfig::probe`], crawl workers only): the handshake also sets the
//! BEP 6 Fast Extension bit, `HAVE_NONE` goes before our extended handshake to peers that set it
//! too, `INTERESTED` goes in the same write as the `ut_metadata` requests, and the peer's
//! choke / have / bitfield / allowed-fast messages are recorded ([`PeerState`]) instead of
//! skipped. [`Fetcher::fetch_with_handoff`] then hands the live connection of the peer that
//! gave the dict to the probe ([`Handoff`]). With probes off every byte on the wire is what it
//! was before D117.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use serde::Serialize;
use sha2::Digest;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;

use super::info::{
    InfoError, InfoSummary, output_bound, output_max, parse_info, parse_info_bounded,
};
use super::wire::{self, ExtHandshake, MetadataMsg, WireError};
use crate::api::ConnectStats;
use crate::dht::addr::AddrFilter;
use crate::dht::limiter::{PACER_TICK, Pacer};
use crate::linebudget::{Kind, Unit};
use crate::liveness::bencode;
use crate::netledger::{self, Class, TcpFlow};

/// Largest `extended` message we read (a `data` message is ~50 B of dict + 16 KiB; extended
/// handshakes are well under 1 KiB in practice).
const MAX_EXTENDED: usize = 64 * 1024;
/// Bytes of other messages (bitfield, have, …) skipped per peer before giving up on it.
const DISCARD_BUDGET: u64 = 4 * 1024 * 1024;
/// Metadata requests from the peer we answer with `reject` before giving up on it.
const MAX_REJECTS_SENT: usize = 64;
/// Budget accounting unit (the semaphore counts KiB so 256 MiB fits its u32 permits).
const UNIT: usize = 1024;
/// Largest raw bitfield remembered for a probe (BEP 3; 64 KiB = 524 288 pieces). A longer one
/// drops the peer.
pub const MAX_BITFIELD: usize = 64 * 1024;
/// `have` / `allowed_fast` entries remembered per peer before the metadata is known.
pub const MAX_HAVES: usize = 4096;
/// Bytes one decoded bencode value may cost, used to price a decode before it runs: `Value` is
/// 32 B and a dict entry (key and value, two counted values) 56 B, in a `Vec` that may have
/// doubled, plus the allocator's chunk for each short key and string buffer (D110: a tree of tiny leaves peaks at ~102 B per value, string
/// copies included, counted in glibc chunks by `tests/parse_memory.rs`).
pub const VALUE_COST: usize = 112;
/// Decode cost of the raw bytes themselves: the input, the copied strings, the names.
const RAW_COST: usize = 3;

/// Most values a decode may build: `metadata_max / 8` (2 M at 16 MiB, ~300 k files), at least
/// 64 k. Above it the dict is `invalid` (`too_complex`) without being decoded.
pub fn max_values(metadata_max: usize) -> usize {
    (metadata_max / 8).max(64 * 1024)
}

/// Bytes a decode of `raw_len` bytes holding `values` values may take, when dicts are at most
/// `metadata_max` bytes: the decode itself plus the strings the parse may build
/// ([`output_bound`]: at most [`output_max`], and at most 8 × the dict plus 1 MiB, D110).
fn decode_cost(raw_len: usize, values: usize, metadata_max: usize) -> usize {
    raw_len
        .saturating_mul(RAW_COST)
        .saturating_add(values.saturating_mul(VALUE_COST))
        .saturating_add(output_bound(raw_len, output_max(metadata_max)))
}

/// Decode budget per decode slot, bytes: the priced cost of a `metadata_max` dict without its
/// per-value part.
fn decode_slot(metadata_max: usize) -> usize {
    metadata_max
        .saturating_mul(RAW_COST)
        .saturating_add(output_max(metadata_max))
}

#[derive(Clone, Debug)]
pub struct FetchConfig {
    pub connect_timeout: Duration,
    /// From the connect to the peer's extended handshake.
    pub handshake_timeout: Duration,
    /// Whole peer session.
    pub peer_timeout: Duration,
    /// Whole hash, every peer included, from its first SYN.
    pub hash_budget: Duration,
    /// Longest wait for the first SYN's turn: past it the hash is given back untried (its peers
    /// are stale, and the server's lease is running).
    pub first_turn_wait: Duration,
    pub max_peers: usize,
    pub parallel: usize,
    /// Largest `metadata_size` accepted (BEP 9 sets no limit).
    pub metadata_max: usize,
    /// Global bytes of metadata buffered at once.
    pub inflight_max: usize,
    /// New TCP connection attempts per second, all fetches (each SYN is a router NAT entry).
    pub connects_per_sec: u32,
    /// TCP connections open at once, all fetches.
    pub max_connections: usize,
    pub decode_parallel: usize,
    /// `v` in our extended handshake.
    pub client: String,
    /// Test seam: lets 127.0.0.0/8 peers through. Never set from configuration.
    pub allow_loopback: bool,
    /// Fake-peer reputation (D93): strikes before a peer is skipped, for how long, and how many
    /// peers are remembered (LRU).
    pub fake_strikes: u8,
    pub fake_ban: Duration,
    pub fake_cap: usize,
    /// How long a peer that did not answer (or refused) is not dialled again, and how many are
    /// remembered; as many peers that answered are, for as long. Zero: none.
    pub dead_for: Duration,
    pub dead_cap: usize,
    /// Keep the verified raw bytes in [`Fetched::raw`] (crawl workers upload them for the
    /// server to verify again, D97). Off on the server: the bytes are dropped after parsing.
    pub keep_raw: bool,
    /// Header probes on this fetcher (D117, `MAGNETAR_PROBE`, crawl workers only): the BEP 6
    /// bit, `HAVE_NONE`, early `INTERESTED`, recorded peer state and the connection hand-off.
    /// Off: every metadata connection is byte for byte what it was before D117.
    pub probe: bool,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            handshake_timeout: Duration::from_secs(5),
            peer_timeout: Duration::from_secs(10),
            hash_budget: Duration::from_secs(30),
            first_turn_wait: Duration::from_secs(600),
            max_peers: 12,
            parallel: 4,
            metadata_max: 16 * 1024 * 1024,
            inflight_max: 256 * 1024 * 1024,
            // Router benchmark on the user's neufbox (docs/research/router-bench.md): 200
            // attempts/s safe, 400 breaks; ~440 open connections held. ~30 % under the knees.
            connects_per_sec: 150,
            max_connections: 350,
            decode_parallel: 4,
            client: crate::identity::CLIENT_NAME.to_string(),
            allow_loopback: false,
            fake_strikes: 3,
            fake_ban: Duration::from_secs(3600),
            fake_cap: 50_000,
            dead_for: Duration::from_secs(30 * 60),
            dead_cap: 100_000,
            keep_raw: false,
            probe: false,
        }
    }
}

/// Why one peer gave nothing. Ordered by how far the session got.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PeerError {
    /// No packet sent: no turn of the pace came in time, or the peer was silent for another
    /// hash moments ago.
    NotTried,
    /// Refused before any packet: non-global address (SSRF rule, docs/DHT.md §3.8).
    Filtered,
    Connect,
    Timeout,
    Closed,
    Handshake,
    NoExtensions,
    NoUtMetadata,
    /// The peer has no metadata to give (no or zero `metadata_size`).
    NoMetadataSize,
    Oversize,
    Protocol,
    Reject,
    BadBlock,
    HashMismatch,
}

impl PeerError {
    pub fn code(self) -> &'static str {
        match self {
            PeerError::NotTried => "not_tried",
            PeerError::Filtered => "filtered",
            PeerError::Connect => "connect",
            PeerError::Timeout => "timeout",
            PeerError::Closed => "closed",
            PeerError::Handshake => "handshake",
            PeerError::NoExtensions => "no_extensions",
            PeerError::NoUtMetadata => "no_ut_metadata",
            PeerError::NoMetadataSize => "no_metadata",
            PeerError::Oversize => "oversize",
            PeerError::Protocol => "protocol",
            PeerError::Reject => "reject",
            PeerError::BadBlock => "bad_block",
            PeerError::HashMismatch => "hash_mismatch",
        }
    }

    /// The error a [`code`](Self::code) names (worker reports, D97).
    pub fn from_code(code: &str) -> Option<Self> {
        PEER_ERRORS.into_iter().find(|e| e.code() == code)
    }
}

impl From<std::io::Error> for PeerError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::TimedOut => PeerError::Timeout,
            _ => PeerError::Closed,
        }
    }
}

/// Which hash the bytes matched (see the module doc).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    /// SHA-1 matched; `v2` = SHA-256 when the dict is hybrid (`meta version` 2 + `pieces`).
    V1 { v2: Option<[u8; 32]> },
    /// The sighted hash was a truncated SHA-256 and the dict has `pieces`: stored under `v1`.
    Hybrid { v1: [u8; 20], v2: [u8; 32] },
    /// Truncated SHA-256 without `pieces`: no v1 identity.
    V2Only,
}

/// A verified, parsed info dict.
#[derive(Clone, Debug)]
pub struct Fetched {
    /// The hash it was asked for (the sighted one).
    pub sighted: [u8; 20],
    /// The hash to store it under: the sighted one, or the SHA-1 of a hybrid sighted by v2.
    pub v1: [u8; 20],
    pub v2: Option<[u8; 32]>,
    pub info: InfoSummary,
    pub metadata_size: usize,
    /// Peers dialled for this hash (successful one included).
    pub peers_tried: usize,
    /// The verified bytes, only with [`FetchConfig::keep_raw`].
    pub raw: Option<Vec<u8>>,
}

/// Final result for a hash with verified bytes.
#[derive(Clone, Debug)]
pub enum Outcome {
    /// v1 or hybrid, parsed: storable once classified and screened.
    Ok(Box<Fetched>),
    /// BEP 27 `private = 1`, as reported by workers older than D119 (`DhtOutcome::Private`).
    /// The fetcher no longer produces it: since D119 (user decision of 2026-11-03) a private
    /// dict is an [`Outcome::Ok`] like any other (`info.private` set), stored and probed.
    Private,
    /// Pure v2: no v1 identity for the data model.
    V2Only,
    /// Bytes matched the hash but the dict is unusable.
    Invalid(InfoError),
}

impl Outcome {
    pub fn code(&self) -> &'static str {
        match self {
            Outcome::Ok(_) => "ok",
            Outcome::Private => "private",
            Outcome::V2Only => "v2_only",
            Outcome::Invalid(e) => e.code(),
        }
    }
}

/// No peer produced verified metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchFailure {
    /// The furthest any peer got; [`PeerError::NotTried`] when no SYN was sent although there
    /// were peers to dial, or the line had no room for all of them: not a failed attempt.
    pub error: PeerError,
    /// Every peer that sent a usable extended handshake claimed more than `metadata_max`.
    pub oversize: bool,
    /// Peers dialled, or refused by the address filter.
    pub peers_tried: usize,
    /// Peers not tried because the reputation cache skips them (fake peers, D93).
    pub skipped: usize,
}

impl FetchFailure {
    /// Nothing, or not everything, was tried because of our own limits: the hash loses no attempt.
    pub fn not_tried(&self) -> bool {
        self.error == PeerError::NotTried
    }

    pub fn code(&self) -> &'static str {
        if self.not_tried() {
            self.error.code()
        } else if self.peers_tried == 0 && self.skipped > 0 {
            "fake_peers"
        } else if self.peers_tried == 0 {
            "no_peers"
        } else {
            self.error.code()
        }
    }
}

/// What a peer told us about its pieces and its choke state while the metadata was fetched
/// (header probes, D117). Raw: the piece count is only known once the dict is verified, and
/// the probe checks the bitfield against it then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerState {
    /// The peer chokes us (BEP 3: every connection starts choked).
    pub choked: bool,
    /// The peer said it is interested in us.
    pub interested: bool,
    /// The raw `bitfield` payload (at most [`MAX_BITFIELD`] bytes).
    pub bitfield: Option<Vec<u8>>,
    /// `have` indices, at most [`MAX_HAVES`] (later ones set `overflow`).
    pub have: Vec<u32>,
    /// BEP 6 `have_all` / `have_none` (the last one received wins).
    pub have_all: bool,
    pub have_none: bool,
    /// BEP 6 `allowed_fast` indices, at most [`MAX_HAVES`].
    pub allowed_fast: Vec<u32>,
    /// More `have` messages than remembered.
    pub overflow: bool,
}

impl Default for PeerState {
    fn default() -> Self {
        Self {
            choked: true,
            interested: false,
            bitfield: None,
            have: Vec::new(),
            have_all: false,
            have_none: false,
            allowed_fast: Vec::new(),
            overflow: false,
        }
    }
}

impl PeerState {
    /// Record one non-extended message (`id`, `body`). Err when it breaks a size rule.
    pub fn record(&mut self, id: u8, body: &[u8]) -> Result<(), PeerError> {
        let index = || -> Result<u32, PeerError> {
            let b: [u8; 4] = body.try_into().map_err(|_| PeerError::Protocol)?;
            Ok(u32::from_be_bytes(b))
        };
        match id {
            wire::MSG_CHOKE => self.choked = true,
            wire::MSG_UNCHOKE => self.choked = false,
            wire::MSG_INTERESTED => self.interested = true,
            wire::MSG_NOT_INTERESTED => self.interested = false,
            wire::MSG_HAVE => {
                let i = index()?;
                if self.have.len() < MAX_HAVES {
                    self.have.push(i);
                } else {
                    self.overflow = true;
                }
            }
            wire::MSG_BITFIELD => {
                if body.len() > MAX_BITFIELD {
                    return Err(PeerError::Protocol);
                }
                self.bitfield = Some(body.to_vec());
            }
            wire::MSG_HAVE_ALL => {
                self.have_all = true;
                self.have_none = false;
            }
            wire::MSG_HAVE_NONE => {
                self.have_none = true;
                self.have_all = false;
            }
            wire::MSG_ALLOWED_FAST => {
                let i = index()?;
                if self.allowed_fast.len() < MAX_HAVES && !self.allowed_fast.contains(&i) {
                    self.allowed_fast.push(i);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// True for the message ids [`PeerState::record`] keeps.
    pub fn records(id: u8) -> bool {
        matches!(
            id,
            wire::MSG_CHOKE
                | wire::MSG_UNCHOKE
                | wire::MSG_INTERESTED
                | wire::MSG_NOT_INTERESTED
                | wire::MSG_HAVE
                | wire::MSG_BITFIELD
                | wire::MSG_HAVE_ALL
                | wire::MSG_HAVE_NONE
                | wire::MSG_ALLOWED_FAST
        )
    }
}

/// Most `ut_pex` messages whose addresses are kept from the metadata phase of a hand-off
/// connection (D143); further ones are counted and dropped. A message keeps at most
/// [`wire::PEX_MAX_ADDED`] entries, so a batch holds at most 8 192 addresses before the probe's
/// own per-peer bound applies.
pub const PEX_HANDOFF_MSGS: usize = 8;

/// The `ut_pex` messages (BEP 11) a peer sent while the metadata was fetched (header probes,
/// D143), received only: we never send any.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PexBatch {
    /// Messages received, parsed or not.
    pub msgs: u32,
    /// Addresses of the first [`PEX_HANDOFF_MSGS`] messages that parsed.
    pub peers: Vec<wire::PexPeer>,
}

/// A live peer connection handed from the metadata fetch to a header probe (D117). It holds
/// one of the fetcher's `max_connections` permits until dropped, so probes and metadata
/// fetches share the router's single cap on open connections.
pub struct PeerConn {
    pub addr: SocketAddrV4,
    /// The peer's handshake reserved bytes (BEP 6 bit: [`wire::has_fast`]).
    pub reserved: [u8; 8],
    pub peer_id: [u8; 20],
    pub ext: ExtHandshake,
    pub state: PeerState,
    /// `ut_pex` messages received before the hand-off (D143).
    pub pex: PexBatch,
    /// We sent `HAVE_NONE` (both sides set the BEP 6 bit).
    pub sent_have_none: bool,
    /// We sent `INTERESTED`.
    pub sent_interested: bool,
    /// Buffered reader: bytes the peer sent after the last metadata block stay in it.
    #[cfg_attr(not(feature = "probe"), allow(dead_code))]
    pub(crate) rd: BufReader<OwnedReadHalf>,
    #[cfg_attr(not(feature = "probe"), allow(dead_code))]
    pub(crate) wr: WriteHalf,
    #[cfg_attr(not(feature = "probe"), allow(dead_code))]
    pub(crate) place: ConnPlace,
}

/// The write half of a peer connection. Dropping it makes the connection end with a reset once
/// the read half is gone too, whoever closed first: no FIN of ours, so no TIME_WAIT entry in the
/// router. What the kernel had not sent yet is lost, hence [`PeerConn::close_gently`].
pub(crate) struct WriteHalf {
    /// None only while dropping.
    wr: Option<OwnedWriteHalf>,
    reset: bool,
}

impl WriteHalf {
    fn new(wr: OwnedWriteHalf) -> Self {
        Self {
            wr: Some(wr),
            reset: true,
        }
    }

    pub(crate) async fn write_all(&mut self, b: &[u8]) -> std::io::Result<()> {
        match &mut self.wr {
            Some(w) => w.write_all(b).await,
            None => Err(std::io::ErrorKind::NotConnected.into()),
        }
    }
}

impl Drop for WriteHalf {
    fn drop(&mut self) {
        if let Some(w) = self.wr.take()
            && self.reset
        {
            // Failing leaves an ordinary close.
            let _ = w.as_ref().set_zero_linger();
            w.forget();
        }
    }
}

/// What an open connection holds: its place under `max_connections`, and its entry in the
/// net ledger.
pub(crate) struct ConnPlace {
    _permit: OwnedSemaphorePermit,
    #[cfg_attr(not(feature = "probe"), allow(dead_code))]
    flow: TcpFlow,
}

impl PeerConn {
    /// End this connection with an ordinary close: a peer we serve pieces to gets everything
    /// that was written (header probes with upload on).
    #[cfg(feature = "probe")]
    pub(crate) fn close_gently(&mut self) {
        self.wr.reset = false;
        self.place.flow.resets(false);
    }

    /// Both sides set the BEP 6 Fast Extension bit.
    pub fn fast(&self) -> bool {
        self.sent_have_none
    }
}

impl std::fmt::Debug for PeerConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerConn")
            .field("fast", &self.fast())
            .field("ext", &self.ext)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// What [`Fetcher::fetch_with_handoff`] hands to a header probe.
#[derive(Debug)]
pub struct Handoff {
    /// The connection of the peer that gave the verified dict.
    pub conn: PeerConn,
    /// Every peer that took our BitTorrent handshake for this hash (the hand-off peer
    /// included), in the order they answered: candidates for a probe's second peer.
    pub answered: Vec<SocketAddrV4>,
}

/// The connection parts a session returns when asked to keep it.
struct Live {
    rd: BufReader<OwnedReadHalf>,
    wr: WriteHalf,
    reserved: [u8; 8],
    peer_id: [u8; 20],
    ext: ExtHandshake,
    state: PeerState,
    pex: PexBatch,
    sent_have_none: bool,
    sent_interested: bool,
}

type SessionOut = (
    Vec<u8>,
    Identity,
    Result<InfoSummary, InfoError>,
    Option<Live>,
);
type PeerOut = (
    Vec<u8>,
    Identity,
    Result<InfoSummary, InfoError>,
    Option<PeerConn>,
);

/// Counters for reports (never addresses or names).
#[derive(Default)]
struct Counters {
    hashes: AtomicU64,
    ok: AtomicU64,
    hybrid: AtomicU64,
    private: AtomicU64,
    v2_only: AtomicU64,
    invalid: AtomicU64,
    failed: AtomicU64,
    oversize: AtomicU64,
    not_tried: AtomicU64,
    peers_tried: AtomicU64,
    connected: AtomicU64,
    peer_errors: [AtomicU64; PEER_ERRORS.len()],
    tcp_bytes_in: AtomicU64,
    tcp_bytes_out: AtomicU64,
    metadata_bytes: AtomicU64,
    ok_ms_total: AtomicU64,
    fake_strikes: AtomicU64,
    fake_banned: AtomicU64,
    fake_skipped: AtomicU64,
    dead_skipped: AtomicU64,
    /// Attempts, and those that connected, by [`RANKS`].
    ranks: [(AtomicU64, AtomicU64); RANKS.len()],
    connects: Connects,
    probe_connects: Connects,
}

/// Places in a hash's dial order, by first place: where the ones that connect are says whether
/// the order is any good, and what cutting the tail would cost.
const RANKS: [(usize, &str); 4] = [(0, "1"), (1, "2-4"), (4, "5-12"), (12, "13+")];

fn rank_of(place: usize) -> usize {
    RANKS
        .iter()
        .rposition(|(from, _)| *from <= place)
        .unwrap_or(0)
}

/// What the peer sessions of one hash share.
struct Progress {
    /// When its first SYN left.
    first: watch::Sender<Option<Instant>>,
    /// Peers dialled, or refused by the address filter.
    tried: AtomicUsize,
}

impl Progress {
    fn new() -> Self {
        Self {
            first: watch::Sender::new(None),
            tried: AtomicUsize::new(0),
        }
    }

    fn started(&self) -> bool {
        self.first.borrow().is_some()
    }

    fn tried(&self) -> usize {
        self.tried.load(Ordering::Relaxed)
    }

    /// Resolves once the first SYN has left.
    async fn first_syn(&self) -> Instant {
        let mut rx = self.first.subscribe();
        let at = rx.wait_for(Option::is_some).await.ok().and_then(|at| *at);
        match at {
            Some(at) => at,
            None => std::future::pending().await, // `self.first` lives: not reached
        }
    }
}

/// A metadata fetch's attempt: its hash, its place in the dial order, and the hash's room on the
/// line.
#[derive(Clone, Copy)]
struct Dial<'a> {
    hash: &'a Progress,
    place: usize,
    room: &'a Unit,
}

/// See [`ConnectStats`].
#[derive(Default)]
struct Connects {
    attempts: AtomicU64,
    connected: AtomicU64,
    timed_out: AtomicU64,
    refused: AtomicU64,
    failed: AtomicU64,
    cancelled: AtomicU64,
}

impl Connects {
    fn stats(&self) -> ConnectStats {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        ConnectStats {
            attempts: g(&self.attempts),
            connected: g(&self.connected),
            timed_out: g(&self.timed_out),
            refused: g(&self.refused),
            failed: g(&self.failed),
            cancelled: g(&self.cancelled),
        }
    }
}

/// An attempt on the wire: counted as cancelled when dropped without an outcome.
struct Attempt<'a> {
    c: &'a Connects,
    done: bool,
}

impl<'a> Attempt<'a> {
    fn new(c: &'a Connects) -> Self {
        add(&c.attempts, 1);
        Self { c, done: false }
    }

    fn end(mut self, outcome: &AtomicU64) {
        self.done = true;
        add(outcome, 1);
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.done {
            add(&self.c.cancelled, 1);
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FetchStats {
    pub hashes: u64,
    pub ok: u64,
    pub hybrid: u64,
    /// [`Outcome::Private`]: always 0 since D119 (private dicts count as `ok`); kept so the
    /// stats keep their shape.
    pub private: u64,
    pub v2_only: u64,
    pub invalid: u64,
    pub failed: u64,
    pub oversize: u64,
    /// Fetches that sent no SYN (no turn in time, or only peers silent lately); in no other
    /// count but `hashes`.
    pub not_tried: u64,
    /// Peers dialled by metadata fetches, or refused by the address filter.
    pub peers_tried: u64,
    /// TCP connections that completed, header probes' included.
    pub connected: u64,
    /// Connection attempts of the metadata fetches, and of the header probes.
    pub connects: ConnectStats,
    pub probe_connects: ConnectStats,
    /// Peer sessions that ended in each error (`PeerError::code`).
    pub peer_errors: Vec<(String, u64)>,
    pub tcp_bytes_in: u64,
    pub tcp_bytes_out: u64,
    /// Verified metadata bytes (successful fetches only).
    pub metadata_bytes: u64,
    /// Mean wall time of a successful hash, ms.
    pub ok_mean_ms: f64,
    /// Fake-peer reputation (D93): strikes given (a peer took our handshake for the hash, then
    /// never sent its extended handshake), peers that reached the limit and were skipped for
    /// an hour, peer attempts skipped for that, peers remembered now.
    pub fake_strikes: u64,
    pub fake_banned: u64,
    pub fake_skipped: u64,
    pub fake_tracked: usize,
    /// Peers not dialled because they did not answer another attempt lately, and how many such
    /// peers are remembered.
    pub dead_skipped: u64,
    pub dead_tracked: usize,
    /// Attempts, and those that connected, by place in the hash's dial order.
    pub ranks: Vec<(String, u64, u64)>,
}

const PEER_ERRORS: [PeerError; 14] = [
    PeerError::NotTried,
    PeerError::Filtered,
    PeerError::Connect,
    PeerError::Timeout,
    PeerError::Closed,
    PeerError::Handshake,
    PeerError::NoExtensions,
    PeerError::NoUtMetadata,
    PeerError::NoMetadataSize,
    PeerError::Oversize,
    PeerError::Protocol,
    PeerError::Reject,
    PeerError::BadBlock,
    PeerError::HashMismatch,
];

fn add(a: &AtomicU64, n: u64) {
    a.fetch_add(n, Ordering::Relaxed);
}

struct Inner {
    cfg: FetchConfig,
    peer_id: [u8; 20],
    filter: AddrFilter,
    /// Metadata bytes in flight (downloading or decoding), in KiB.
    budget: Semaphore,
    decode: Semaphore,
    /// Decode working memory ([`decode_slot`] per decode), in KiB. Separate from
    /// `budget` so downloads holding the whole budget cannot starve the decodes that would
    /// release it.
    decode_budget: Semaphore,
    /// Permits `decode_budget` was created with.
    decode_units: usize,
    pace: Pacer,
    /// Held by the attempt whose turn is next ([`Fetcher::turn`]).
    turns: tokio::sync::Mutex<()>,
    /// Queue of the attempts of hashes with no SYN sent yet: one of them at a time joins `turns`.
    first_turns: tokio::sync::Mutex<()>,
    /// No hash sends its first SYN while true ([`Fetcher::set_hold`]).
    hold: watch::Sender<bool>,
    /// Open TCP connections (a probe's connections hold their permit too, D117).
    conns: Arc<Semaphore>,
    /// While in the future, connection attempts are paced at half the rate (D66).
    braked_until: Mutex<Option<Instant>>,
    reputation: Mutex<Reputation>,
    /// Peers that did not answer lately, and peers that sent their extended handshake lately.
    dead: Mutex<Recent>,
    live: Mutex<Recent>,
    c: Counters,
}

/// Peer ids of clients seen answering the BitTorrent handshake for **any** hash and then never
/// sending the BEP 10 handshake (docs research 2026-10-26: ~10 % of accepted handshakes). A
/// match only doubles a strike that the behaviour earned anyway; it is never a rule by itself.
const ECHO_PREFIXES: [&[u8]; 2] = [b"-XT", b"cf-aa84-"];

fn echo_prefix(peer_id: &[u8; 20]) -> bool {
    ECHO_PREFIXES.iter().any(|p| peer_id.starts_with(p))
}

struct RepEntry {
    strikes: u8,
    banned_until: Option<Instant>,
    last: Instant,
    stamp: u64,
}

/// Bounded fake-peer memory (D93): `ip:port` → strikes. A peer that accepts our handshake for
/// a hash and never sends its extended handshake gets a strike (two when its peer id has an
/// [`ECHO_PREFIXES`] prefix); at `limit` strikes it is skipped for `ban`. Strikes without a ban
/// are forgotten `ban` after the last one, verified metadata from the peer clears them, and
/// the least recently struck entry goes when `cap` is reached. Memory only: no database, no
/// address ranges.
pub(crate) struct Reputation {
    map: HashMap<SocketAddrV4, RepEntry>,
    /// Touch order with lazy stamps (stale pairs are skipped).
    order: VecDeque<(SocketAddrV4, u64)>,
    next: u64,
    cap: usize,
    limit: u8,
    ban: Duration,
}

impl Reputation {
    pub(crate) fn new(cap: usize, limit: u8, ban: Duration) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            next: 0,
            cap: cap.max(1),
            limit: limit.max(1),
            ban,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether `a` is skipped now (an expired entry is dropped on the way).
    pub(crate) fn skipped(&mut self, a: &SocketAddrV4, now: Instant) -> bool {
        let Some(e) = self.map.get(a) else {
            return false;
        };
        match e.banned_until {
            Some(u) if now < u => true,
            Some(_) => {
                self.map.remove(a);
                false
            }
            None => {
                if now.saturating_duration_since(e.last) >= self.ban {
                    self.map.remove(a);
                }
                false
            }
        }
    }

    /// Add `n` strikes; true when this makes the peer skipped.
    pub(crate) fn strike(&mut self, a: SocketAddrV4, n: u8, now: Instant) -> bool {
        if !self.map.contains_key(&a) && self.map.len() >= self.cap {
            self.evict();
        }
        self.next += 1;
        let stamp = self.next;
        let e = self.map.entry(a).or_insert(RepEntry {
            strikes: 0,
            banned_until: None,
            last: now,
            stamp,
        });
        if e.banned_until.is_some_and(|u| now >= u)
            || (e.banned_until.is_none() && now.saturating_duration_since(e.last) >= self.ban)
        {
            e.strikes = 0;
            e.banned_until = None;
        }
        e.strikes = e.strikes.saturating_add(n);
        e.last = now;
        e.stamp = stamp;
        self.order.push_back((a, stamp));
        let banned = e.banned_until.is_none() && e.strikes >= self.limit;
        if banned {
            e.banned_until = Some(now + self.ban);
        }
        if self.order.len() > 4 * self.cap + 1024 {
            let map = &self.map;
            self.order
                .retain(|(a, st)| map.get(a).is_some_and(|e| e.stamp == *st));
        }
        banned
    }

    pub(crate) fn clear(&mut self, a: &SocketAddrV4) {
        self.map.remove(a);
    }

    fn evict(&mut self) {
        while let Some((a, st)) = self.order.pop_front() {
            if self.map.get(&a).is_some_and(|e| e.stamp == st) {
                self.map.remove(&a);
                return;
            }
        }
    }
}

/// Peers (`ip:port`: many share an address behind carrier NAT) remembered for `ttl` after their
/// last entry, at most `cap` entries; the oldest goes first.
struct Recent {
    until: HashMap<SocketAddrV4, Instant>,
    /// Entries in time order; one overtaken by a later entry of its peer is ignored.
    order: VecDeque<(SocketAddrV4, Instant)>,
    ttl: Duration,
    cap: usize,
}

impl Recent {
    fn new(ttl: Duration, cap: usize) -> Self {
        Self {
            until: HashMap::new(),
            order: VecDeque::new(),
            ttl,
            cap,
        }
    }

    fn has(&self, a: &SocketAddrV4, now: Instant) -> bool {
        self.until.get(a).is_some_and(|u| now < *u)
    }

    fn insert(&mut self, a: SocketAddrV4, now: Instant) {
        let until = now + self.ttl;
        self.until.insert(a, until);
        self.order.push_back((a, until));
        while let Some(&(a, u)) = self.order.front() {
            if now < u && self.order.len() <= self.cap {
                break;
            }
            self.order.pop_front();
            self.drop_entry(&a, u);
        }
    }

    fn drop_entry(&mut self, a: &SocketAddrV4, until: Instant) {
        if self.until.get(a) == Some(&until) {
            self.until.remove(a);
        }
    }

    fn remove(&mut self, a: &SocketAddrV4) {
        self.until.remove(a);
    }

    /// Forget what was entered during the last `span`.
    fn forget_last(&mut self, span: Duration, now: Instant) {
        while let Some(&(a, u)) = self.order.back() {
            if u + span <= now + self.ttl {
                break;
            }
            self.order.pop_back();
            self.drop_entry(&a, u);
        }
    }
}

/// How far back a line fault discovered now may have made peers look dead: the packet-loss probe
/// judges two minutes.
const FAULT_SPAN: Duration = Duration::from_secs(120);

/// Shared by every fetch of a crawler: holds the global bounds.
#[derive(Clone)]
pub struct Fetcher {
    inner: Arc<Inner>,
}

/// Azureus-style BEP 20 peer id: [`crate::identity::PEER_ID_PREFIX`] (`-MG0310-` for 0.3.1)
/// + 12 random bytes (docs/DHT.md §3.3, D115).
pub fn new_peer_id() -> [u8; 20] {
    let mut id = [0u8; 20];
    id[..8].copy_from_slice(&crate::identity::PEER_ID_PREFIX);
    for b in &mut id[8..] {
        *b = rand::random();
    }
    id
}

/// What the bytes are, by hash (the dict is not parsed yet).
enum Match {
    Sha1,
    TruncatedSha256 { v1: [u8; 20], v2: [u8; 32] },
}

fn match_hash(info_hash: &[u8; 20], raw: &[u8]) -> Option<Match> {
    let v1 = sha1_smol::Sha1::from(raw).digest().bytes();
    if &v1 == info_hash {
        return Some(Match::Sha1);
    }
    let v2: [u8; 32] = sha2::Sha256::digest(raw).into();
    if &v2[..20] == info_hash {
        return Some(Match::TruncatedSha256 { v1, v2 });
    }
    None
}

/// Verify raw bytes against the sighted hash and parse them. None = hash mismatch.
pub fn verify_and_parse(
    info_hash: &[u8; 20],
    raw: &[u8],
) -> Option<(Identity, Result<InfoSummary, InfoError>)> {
    let m = match_hash(info_hash, raw)?;
    let parsed = parse_info(raw);
    Some(identify(m, raw, parsed))
}

fn identify(
    m: Match,
    raw: &[u8],
    parsed: Result<InfoSummary, InfoError>,
) -> (Identity, Result<InfoSummary, InfoError>) {
    let id = match (m, &parsed) {
        (Match::Sha1, Ok(s)) if s.meta_version == Some(2) && s.has_pieces => Identity::V1 {
            v2: Some(sha2::Sha256::digest(raw).into()),
        },
        (Match::Sha1, Ok(s)) if !s.has_pieces && s.has_file_tree => Identity::V2Only,
        (Match::Sha1, _) => Identity::V1 { v2: None },
        (Match::TruncatedSha256 { v1, v2 }, Ok(s)) if s.has_pieces => Identity::Hybrid { v1, v2 },
        (Match::TruncatedSha256 { .. }, _) => Identity::V2Only,
    };
    (id, parsed)
}

/// The [`Outcome`] of verified bytes (`raw_len` of them; `raw` kept only when asked).
fn outcome_of(
    sighted: [u8; 20],
    raw_len: usize,
    raw: Option<Vec<u8>>,
    id: Identity,
    parsed: Result<InfoSummary, InfoError>,
    tried: usize,
) -> Outcome {
    let info = match (id, parsed) {
        (Identity::V2Only, _) => return Outcome::V2Only,
        (_, Err(e)) => return Outcome::Invalid(e),
        (_, Ok(s)) => s,
    };
    let (v1, v2) = match id {
        Identity::V1 { v2 } => (sighted, v2),
        Identity::Hybrid { v1, v2 } => (v1, Some(v2)),
        Identity::V2Only => return Outcome::V2Only,
    };
    Outcome::Ok(Box::new(Fetched {
        sighted,
        v1,
        v2,
        info,
        metadata_size: raw_len,
        peers_tried: tried,
        raw,
    }))
}

/// Why bytes handed to [`outcome_from_raw`] are not an info dict of the hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawError {
    /// Longer than the `metadata_max` given (nothing was hashed).
    TooLarge,
    /// Neither the SHA-1 nor the truncated SHA-256 of the bytes is the hash.
    Mismatch,
}

/// Verify bytes that did not come from our own fetcher (a crawl worker's upload, D97) exactly
/// as a fetched dict is: size bound, hash of the raw bytes, value count before any decode
/// (`too_complex` above [`max_values`]), parse, identity. Synchronous and CPU-bound (run it off
/// the async threads); its memory is bounded like a fetcher decode: about 3 × the size plus
/// 112 B per value, at most `metadata_max / 8` values, plus at most
/// `min(3 × metadata_max, 8 × size + 1 MiB)` of parsed strings, which is also what the result
/// keeps (D110).
pub fn outcome_from_raw(
    sighted: [u8; 20],
    raw: &[u8],
    metadata_max: usize,
) -> Result<Outcome, RawError> {
    if raw.len() > metadata_max {
        return Err(RawError::TooLarge);
    }
    let m = match_hash(&sighted, raw).ok_or(RawError::Mismatch)?;
    let limit = max_values(metadata_max);
    if bencode::count_values(raw, limit) > limit {
        let id = match m {
            Match::Sha1 => Identity::V1 { v2: None },
            Match::TruncatedSha256 { v1, v2 } => Identity::Hybrid { v1, v2 },
        };
        return Ok(outcome_of(
            sighted,
            raw.len(),
            None,
            id,
            Err(InfoError::TooComplex),
            0,
        ));
    }
    let (id, parsed) = identify(m, raw, parse_info_bounded(raw, output_max(metadata_max)));
    Ok(outcome_of(sighted, raw.len(), None, id, parsed, 0))
}

impl Fetcher {
    pub fn new(mut cfg: FetchConfig) -> Self {
        // A single fetch must always fit the in-flight budget.
        // Whole units, so a fetch of `metadata_max` bytes (rounded up to a unit) always fits.
        cfg.inflight_max = (cfg.inflight_max.max(UNIT) / UNIT) * UNIT;
        cfg.metadata_max = cfg.metadata_max.clamp(1, cfg.inflight_max);
        let units = u32::try_from(cfg.inflight_max / UNIT).unwrap_or(u32::MAX >> 3);
        let decode_units = decode_slot(cfg.metadata_max)
            .div_ceil(UNIT)
            .saturating_mul(cfg.decode_parallel.max(1))
            .clamp(1, Semaphore::MAX_PERMITS);
        let now = Instant::now();
        Self {
            inner: Arc::new(Inner {
                peer_id: new_peer_id(),
                filter: AddrFilter::new(cfg.allow_loopback),
                budget: Semaphore::new(units as usize),
                decode: Semaphore::new(cfg.decode_parallel.max(1)),
                decode_budget: Semaphore::new(decode_units),
                decode_units,
                pace: Pacer::new(cfg.connects_per_sec, now),
                turns: tokio::sync::Mutex::new(()),
                first_turns: tokio::sync::Mutex::new(()),
                hold: watch::Sender::new(false),
                conns: Arc::new(Semaphore::new(
                    cfg.max_connections.clamp(1, Semaphore::MAX_PERMITS),
                )),
                braked_until: Mutex::new(None),
                reputation: Mutex::new(Reputation::new(
                    cfg.fake_cap,
                    cfg.fake_strikes,
                    cfg.fake_ban,
                )),
                dead: Mutex::new(Recent::new(cfg.dead_for, cfg.dead_cap)),
                live: Mutex::new(Recent::new(cfg.dead_for, cfg.dead_cap)),
                c: Counters::default(),
                cfg,
            }),
        }
    }

    /// Halve the connection-attempt rate until `until` (router health probe, D66).
    pub fn brake_until(&self, until: Instant) {
        let mut b = self.inner.braked_until.lock().unwrap();
        if b.is_none_or(|u| u < until) {
            *b = Some(until);
        }
    }

    /// Set the router health brake level (D109): connection attempts at 1/2^level of the rate
    /// (0 = none, at most [`crate::dht::limiter::MAX_BRAKE_LEVEL`]).
    pub fn set_brake_level(&self, level: u8) {
        let was = self.brake_level();
        self.inner.pace.set_level(level);
        if was == 0 && level > 0 {
            self.line_fault();
        }
    }

    /// The line turned out to be faulty: peers that did not answer in the last two minutes may
    /// be fine.
    pub fn line_fault(&self) {
        let mut dead = self.inner.dead.lock().unwrap();
        dead.forget_last(FAULT_SPAN, Instant::now());
    }

    /// While on, no hash sends its first SYN (those under way go on). Its waiting counts toward
    /// [`FetchConfig::first_turn_wait`].
    pub fn set_hold(&self, on: bool) {
        self.inner.hold.send_replace(on);
    }

    /// Whether `a` did not answer (or refused) an attempt of the last [`FetchConfig::dead_for`].
    pub fn seems_dead(&self, a: &SocketAddrV4) -> bool {
        self.inner.dead.lock().unwrap().has(a, Instant::now())
    }

    /// Whether `a` sent its extended handshake, for any hash, that recently.
    pub fn seems_live(&self, a: &SocketAddrV4) -> bool {
        self.inner.live.lock().unwrap().has(a, Instant::now())
    }

    pub fn config(&self) -> &FetchConfig {
        &self.inner.cfg
    }

    pub fn stats(&self) -> FetchStats {
        let c = &self.inner.c;
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let ok = g(&c.ok);
        FetchStats {
            hashes: g(&c.hashes),
            ok,
            hybrid: g(&c.hybrid),
            private: g(&c.private),
            v2_only: g(&c.v2_only),
            invalid: g(&c.invalid),
            failed: g(&c.failed),
            oversize: g(&c.oversize),
            not_tried: g(&c.not_tried),
            peers_tried: g(&c.peers_tried),
            connected: g(&c.connected),
            connects: c.connects.stats(),
            probe_connects: c.probe_connects.stats(),
            peer_errors: PEER_ERRORS
                .iter()
                .zip(c.peer_errors.iter())
                .map(|(e, n)| (e.code().to_string(), g(n)))
                .filter(|(_, n)| *n > 0)
                .collect(),
            tcp_bytes_in: g(&c.tcp_bytes_in),
            tcp_bytes_out: g(&c.tcp_bytes_out),
            metadata_bytes: g(&c.metadata_bytes),
            ok_mean_ms: if ok > 0 {
                g(&c.ok_ms_total) as f64 / ok as f64
            } else {
                0.0
            },
            fake_strikes: g(&c.fake_strikes),
            fake_banned: g(&c.fake_banned),
            fake_skipped: g(&c.fake_skipped),
            fake_tracked: self.inner.reputation.lock().unwrap().len(),
            dead_skipped: g(&c.dead_skipped),
            dead_tracked: self.inner.dead.lock().unwrap().until.len(),
            ranks: RANKS
                .iter()
                .zip(&c.ranks)
                .map(|((_, name), (tried, ok))| ((*name).to_string(), g(tried), g(ok)))
                .collect(),
        }
    }

    /// The router health brake level last set ([`Fetcher::set_brake_level`]).
    pub fn brake_level(&self) -> u8 {
        self.inner.pace.level()
    }

    /// True while [`Fetcher::brake_until`] halves the attempt rate.
    pub fn braked(&self) -> bool {
        self.inner
            .braked_until
            .lock()
            .unwrap()
            .is_some_and(|u| Instant::now() < u)
    }

    /// Fetch, verify and parse the info dict of `info_hash` from `peers`, likeliest first: tried
    /// in order (but peers that answered lately go ahead, and peers that did not are left out),
    /// the first `max_peers`, `parallel` at once. Returns on the first verified dict.
    pub async fn fetch(
        &self,
        info_hash: [u8; 20],
        peers: &[SocketAddrV4],
    ) -> Result<Outcome, FetchFailure> {
        self.fetch_counted(info_hash, peers, false, None)
            .await
            .map(|(o, _)| o)
    }

    /// [`Fetcher::fetch`], and with [`FetchConfig::probe`] on, the live connection of the peer
    /// that gave a usable dict ([`Outcome::Ok`]) plus every peer that took our handshake for
    /// the hash (D117). Without `probe`, or for any other outcome, no hand-off: the connection
    /// is closed as [`Fetcher::fetch`] closes it.
    pub async fn fetch_with_handoff(
        &self,
        info_hash: [u8; 20],
        peers: &[SocketAddrV4],
    ) -> (Result<Outcome, FetchFailure>, Option<Handoff>) {
        let keep = self.inner.cfg.probe;
        let answered = Mutex::new(Vec::new());
        let r = self
            .fetch_counted(info_hash, peers, keep, keep.then_some(&answered))
            .await;
        match r {
            Ok((o @ Outcome::Ok(_), Some(conn))) => {
                let answered = answered.into_inner().unwrap_or_default();
                (Ok(o), Some(Handoff { conn, answered }))
            }
            Ok((o, _)) => (Ok(o), None),
            Err(e) => (Err(e), None),
        }
    }

    async fn fetch_counted(
        &self,
        info_hash: [u8; 20],
        peers: &[SocketAddrV4],
        keep: bool,
        answered: Option<&Mutex<Vec<SocketAddrV4>>>,
    ) -> Result<(Outcome, Option<PeerConn>), FetchFailure> {
        add(&self.inner.c.hashes, 1);
        let hash = Progress::new();
        let r = tokio::select! {
            biased;
            r = self.fetch_inner(info_hash, peers, keep, answered, &hash) => r,
            _ = self.out_of_time(&hash) => Err(FetchFailure {
                error: if hash.started() {
                    PeerError::Timeout
                } else {
                    PeerError::NotTried
                },
                oversize: false,
                peers_tried: hash.tried(),
                skipped: 0,
            }),
        };
        let c = &self.inner.c;
        match &r {
            Ok((Outcome::Ok(f), _)) => {
                add(&c.ok, 1);
                add(&c.metadata_bytes, f.metadata_size as u64);
                let started = hash.first.borrow().unwrap_or_else(Instant::now);
                add(&c.ok_ms_total, started.elapsed().as_millis() as u64);
                if f.v2.is_some() {
                    add(&c.hybrid, 1);
                }
            }
            Ok((Outcome::Private, _)) => add(&c.private, 1),
            Ok((Outcome::V2Only, _)) => add(&c.v2_only, 1),
            Ok((Outcome::Invalid(_), _)) => add(&c.invalid, 1),
            Err(f) if f.oversize => add(&c.oversize, 1),
            Err(f) if f.not_tried() => add(&c.not_tried, 1),
            Err(_) => add(&c.failed, 1),
        }
        r
    }

    /// Resolves when the hash's time is up: no SYN within `first_turn_wait`, or `hash_budget`
    /// after the first one.
    async fn out_of_time(&self, hash: &Progress) {
        let cfg = &self.inner.cfg;
        if let Ok(at) = tokio::time::timeout(cfg.first_turn_wait, hash.first_syn()).await {
            tokio::time::sleep_until(at + cfg.hash_budget).await;
        }
    }

    async fn fetch_inner(
        &self,
        info_hash: [u8; 20],
        peers: &[SocketAddrV4],
        keep: bool,
        answered: Option<&Mutex<Vec<SocketAddrV4>>>,
        hash: &Progress,
    ) -> Result<(Outcome, Option<PeerConn>), FetchFailure> {
        let cfg = &self.inner.cfg;
        // Peers the reputation cache or the dead-peer memory skips do not use up the per-hash cap.
        let (mut skipped, mut dead) = (0usize, 0usize);
        let list: Vec<SocketAddrV4> = {
            let now = Instant::now();
            let mut list = peers.to_vec();
            {
                let live = self.inner.live.lock().unwrap();
                list.sort_by_cached_key(|p| !live.has(p, now)); // stable
            }
            let mut rep = self.inner.reputation.lock().unwrap();
            let quiet = self.inner.dead.lock().unwrap();
            list.into_iter()
                .filter(|p| {
                    let fake = rep.skipped(p, now);
                    let silent = !fake && quiet.has(p, now);
                    skipped += usize::from(fake);
                    dead += usize::from(silent);
                    !fake && !silent
                })
                .take(cfg.max_peers)
                .collect()
        };
        add(&self.inner.c.fake_skipped, skipped as u64);
        add(&self.inner.c.dead_skipped, dead as u64);
        // Room on the line for all of them, or none is dialled; `out_of_time` ends the wait.
        let ledger = netledger::global();
        let room = match list.len() {
            0 => Unit::free(),
            n => match ledger.start(Kind::Fetch, n, cfg.first_turn_wait).await {
                Some(room) => room,
                None => std::future::pending().await,
            },
        };
        let mut todo = list.into_iter().enumerate();
        let mut running = FuturesUnordered::new();
        let mut furthest: Option<PeerError> = None;
        let mut sized = 0usize; // peers that told a size with ut_metadata
        let mut oversized = 0usize;
        loop {
            // One attempt until the first SYN: a hash that waits for its turn holds one place.
            let started = hash.started();
            let width = if started { cfg.parallel.max(1) } else { 1 };
            while running.len() < width {
                let Some((place, p)) = todo.next() else { break };
                let dial = Dial {
                    hash,
                    place,
                    room: &room,
                };
                running.push(self.peer(info_hash, p, keep, answered, dial));
            }
            let r = tokio::select! {
                r = running.next() => r,
                _ = hash.first_syn(), if !started => continue,
            };
            let Some(r) = r else { break };
            match r {
                Ok((raw, id, parsed, conn)) => {
                    let o = self.outcome(info_hash, raw, id, parsed, hash.tried());
                    return Ok((o, conn));
                }
                Err(e) => {
                    if let Some(i) = PEER_ERRORS.iter().position(|x| *x == e) {
                        add(&self.inner.c.peer_errors[i], 1);
                    }
                    if e > PeerError::NoMetadataSize {
                        sized += 1;
                    }
                    if e == PeerError::Oversize {
                        oversized += 1;
                    }
                    furthest = Some(furthest.map_or(e, |f| f.max(e)));
                }
            }
        }
        let untried = dead > 0 || furthest == Some(PeerError::NotTried);
        Err(FetchFailure {
            error: if untried && !hash.started() || room.cut_short() {
                PeerError::NotTried
            } else {
                furthest.unwrap_or(PeerError::Filtered)
            },
            oversize: sized > 0 && oversized == sized,
            peers_tried: hash.tried(),
            skipped,
        })
    }

    fn outcome(
        &self,
        sighted: [u8; 20],
        raw: Vec<u8>,
        id: Identity,
        parsed: Result<InfoSummary, InfoError>,
        tried: usize,
    ) -> Outcome {
        let len = raw.len();
        let raw = self.inner.cfg.keep_raw.then_some(raw);
        outcome_of(sighted, len, raw, id, parsed, tried)
    }

    /// The router health brake is on, or [`Fetcher::brake_until`] is.
    fn slowed(&self) -> bool {
        self.brake_level() > 0 || self.braked()
    }

    /// Wait for the turn to dial `addr`: one attempt at a time stands at the head of the queue,
    /// waits there for a free connection, then for the pace. So nothing is booked in advance: a
    /// dropped wait costs no turn, a brake slows everything that waits, permits are not held by
    /// attempts that only wait (one at most), and connections that close together do not let a
    /// burst of SYNs go. With `first` (the hash has sent none) it queues behind the hashes under
    /// way: one such attempt at a time joins their queue.
    async fn turn(
        &self,
        addr: &SocketAddrV4,
        first: bool,
    ) -> Result<OwnedSemaphorePermit, PeerError> {
        let i = &self.inner;
        let _lane = if first {
            let lane = i.first_turns.lock().await;
            let mut hold = i.hold.subscribe();
            let _ = hold.wait_for(|h| !*h).await;
            Some(lane)
        } else {
            None
        };
        let _head = i.turns.lock().await;
        let conns = i.conns.clone();
        let permit = conns.acquire_owned().await.map_err(|_| PeerError::Closed)?;
        // Another hash may have found it silent meanwhile.
        if self.seems_dead(addr) {
            add(&i.c.dead_skipped, 1);
            return Err(PeerError::NotTried);
        }
        loop {
            i.pace.set_braked(self.braked());
            i.pace.refill(Instant::now());
            if i.pace.try_acquire() {
                return Ok(permit);
            }
            // A quarter of the time between two turns, so a changed brake shows at once.
            let nap = Duration::from_secs_f64(0.25 / i.pace.effective_rate());
            tokio::time::sleep(nap.clamp(PACER_TICK, Duration::from_millis(50))).await;
        }
    }

    /// Address filter, the attempt's turn ([`Fetcher::turn`]: open connections and pace, D66,
    /// D109), then the TCP connect. A header probe's attempt has no `dial`.
    async fn connect(
        &self,
        addr: SocketAddrV4,
        dial: Option<Dial<'_>>,
        room: &Unit,
    ) -> Result<(TcpStream, ConnPlace), PeerError> {
        let c = &self.inner.c;
        let tried = |d: Dial| {
            d.hash.tried.fetch_add(1, Ordering::Relaxed);
            add(&c.peers_tried, 1);
        };
        if !self.inner.filter.allows(&addr) {
            dial.map(tried);
            return Err(PeerError::Filtered);
        }
        let first = dial.is_some_and(|d| !d.hash.started());
        let permit = self.turn(&addr, first).await?;
        if !room.take(IpAddr::V4(*addr.ip())) {
            return Err(PeerError::NotTried);
        }
        let slowed = self.slowed();
        let (connects, class) = match dial {
            Some(_) => (&c.connects, Class::Metadata),
            None => (&c.probe_connects, Class::Probe),
        };
        let rank = dial.map(|d| &c.ranks[rank_of(d.place)]);
        if let Some(d) = dial {
            tried(d);
            d.hash.first.send_if_modified(|at| {
                let first = at.is_none();
                at.get_or_insert_with(Instant::now);
                first
            });
        }
        if let Some((attempts, _)) = rank {
            add(attempts, 1);
        }
        let attempt = Attempt::new(connects);
        let mut flow = netledger::global().tcp(class, IpAddr::V4(*addr.ip()));
        let wait = self.inner.cfg.connect_timeout;
        // Not while a brake is on: then the silence may be the line's.
        let dead = || {
            if !slowed && !self.slowed() {
                let mut dead = self.inner.dead.lock().unwrap();
                dead.insert(addr, Instant::now());
            }
        };
        let stream = match tokio::time::timeout(wait, TcpStream::connect(addr)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                attempt.end(&connects.refused);
                flow.refused();
                dead();
                return Err(PeerError::Connect);
            }
            Ok(Err(e)) => {
                attempt.end(match e.kind() {
                    std::io::ErrorKind::TimedOut => {
                        dead();
                        &connects.timed_out
                    }
                    _ => &connects.failed,
                });
                return Err(PeerError::Connect);
            }
            Err(_) => {
                attempt.end(&connects.timed_out);
                dead();
                return Err(PeerError::Connect);
            }
        };
        attempt.end(&connects.connected);
        if let Some((_, connected)) = rank {
            add(connected, 1);
        }
        flow.connected();
        flow.resets(true);
        add(&c.connected, 1);
        self.inner.dead.lock().unwrap().remove(&addr);
        let _ = stream.set_nodelay(true);
        let place = ConnPlace {
            _permit: permit,
            flow,
        };
        Ok((stream, place))
    }

    /// One peer session. Returns the raw bytes, identity and parse result of verified bytes,
    /// and the live connection when `keep` (header probes, D117).
    async fn peer(
        &self,
        info_hash: [u8; 20],
        addr: SocketAddrV4,
        keep: bool,
        answered: Option<&Mutex<Vec<SocketAddrV4>>>,
        dial: Dial<'_>,
    ) -> Result<PeerOut, PeerError> {
        let cfg = &self.inner.cfg;
        let (stream, place) = self.connect(addr, Some(dial), dial.room).await?;
        let connected = Instant::now();
        let mut hs: Option<[u8; 20]> = None;
        let mut ext = false;
        let r = tokio::time::timeout(
            cfg.peer_timeout,
            self.session(
                stream,
                info_hash,
                connected,
                &mut hs,
                &mut ext,
                keep,
                answered.map(|a| (a, addr)),
            ),
        )
        .await
        .unwrap_or(Err(PeerError::Timeout));
        if ext {
            let mut live = self.inner.live.lock().unwrap();
            live.insert(addr, Instant::now());
        }
        match (&r, hs) {
            (Ok(_), _) => self.inner.reputation.lock().unwrap().clear(&addr),
            // Took the handshake for this hash, never sent the extended one: a strike.
            (Err(_), Some(id)) if !ext => {
                let n = if echo_prefix(&id) { 2 } else { 1 };
                add(&self.inner.c.fake_strikes, 1);
                let banned = self
                    .inner
                    .reputation
                    .lock()
                    .unwrap()
                    .strike(addr, n, Instant::now());
                if banned {
                    add(&self.inner.c.fake_banned, 1);
                }
            }
            _ => {}
        }
        let (raw, id, parsed, live) = r?;
        let conn = live.map(|l| PeerConn {
            addr,
            reserved: l.reserved,
            peer_id: l.peer_id,
            ext: l.ext,
            state: l.state,
            pex: l.pex,
            sent_have_none: l.sent_have_none,
            sent_interested: l.sent_interested,
            rd: l.rd,
            wr: l.wr,
            place,
        });
        Ok((raw, id, parsed, conn))
    }

    /// Our handshake (with the BEP 6 bit when probing), the peer's, then (probing and both
    /// sides fast) `HAVE_NONE` and our extended handshake in one write. Returns the peer's
    /// handshake and whether `HAVE_NONE` went out.
    async fn handshakes(
        &self,
        rd: &mut BufReader<OwnedReadHalf>,
        wr: &mut WriteHalf,
        info_hash: [u8; 20],
        accepted: &mut Option<[u8; 20]>,
        answered: Option<(&Mutex<Vec<SocketAddrV4>>, SocketAddrV4)>,
        extra: &[u8],
    ) -> Result<(wire::PeerHandshake, bool), PeerError> {
        let cfg = &self.inner.cfg;
        let c = &self.inner.c;
        let hello = wire::handshake_with(&info_hash, &self.inner.peer_id, cfg.probe);
        wr.write_all(&hello).await?;
        add(&c.tcp_bytes_out, hello.len() as u64);
        let mut b = [0u8; wire::HANDSHAKE_LEN];
        rd.read_exact(&mut b).await?;
        add(&c.tcp_bytes_in, b.len() as u64);
        let theirs = wire::parse_handshake(&b, &info_hash).map_err(|e| match e {
            WireError::NoExtensions => PeerError::NoExtensions,
            _ => PeerError::Handshake,
        })?;
        *accepted = Some(theirs.peer_id);
        if let Some((list, addr)) = answered {
            let mut l = list.lock().unwrap();
            if l.len() < 64 && !l.contains(&addr) {
                l.push(addr);
            }
        }
        // BEP 6: with both bits set, the first message MUST be have_all, have_none or a
        // bitfield; a probe has nothing, so `HAVE_NONE` (D117). Without the bit: nothing.
        let fast = cfg.probe && wire::has_fast(&theirs.reserved);
        // BEP 10: the extended handshake goes to peers that set the extension bit, so ours
        // is sent only once theirs is known to have it.
        let mut out = Vec::with_capacity(128);
        if fast {
            out.extend_from_slice(&wire::frame(wire::MSG_HAVE_NONE, &[]));
        }
        out.extend_from_slice(&wire::our_extended_handshake_with(&cfg.client, cfg.probe));
        out.extend_from_slice(extra);
        wr.write_all(&out).await?;
        add(&c.tcp_bytes_out, out.len() as u64);
        Ok((theirs, fast))
    }

    #[allow(clippy::too_many_arguments)]
    async fn session(
        &self,
        stream: TcpStream,
        info_hash: [u8; 20],
        connected: Instant,
        accepted: &mut Option<[u8; 20]>,
        ext_seen: &mut bool,
        keep: bool,
        answered: Option<(&Mutex<Vec<SocketAddrV4>>, SocketAddrV4)>,
    ) -> Result<SessionOut, PeerError> {
        let cfg = &self.inner.cfg;
        let c = &self.inner.c;
        let (rd, wr) = stream.into_split();
        let mut wr = WriteHalf::new(wr);
        let mut rd = BufReader::with_capacity(32 * 1024, rd);
        // Probing: the peer's piece and choke messages are recorded, not skipped (D117).
        let mut state = PeerState::default();
        let mut track = cfg.probe.then_some(&mut state);

        let hs_deadline = connected + cfg.handshake_timeout;
        let mut discard = DISCARD_BUDGET;
        let (theirs, sent_have_none, ext): (wire::PeerHandshake, bool, ExtHandshake) =
            tokio::time::timeout_at(hs_deadline, async {
                let (theirs, fast) = self
                    .handshakes(&mut rd, &mut wr, info_hash, accepted, answered, &[])
                    .await?;
                loop {
                    if let Msg::Extended(p) =
                        read_msg(&mut rd, &mut discard, &c.tcp_bytes_in, track.as_deref_mut())
                            .await?
                    {
                        if p.first() == Some(&wire::EXT_HANDSHAKE) {
                            *ext_seen = true;
                            let e = wire::parse_ext_handshake(&p[1..])
                                .map_err(|_| PeerError::Protocol)?;
                            return Ok::<_, PeerError>((theirs, fast, e));
                        }
                        charge(&mut discard, p.len())?;
                    }
                }
            })
            .await
            .map_err(|_| PeerError::Timeout)??;

        let their_id = ext.ut_metadata.ok_or(PeerError::NoUtMetadata)?;
        let size = match ext.metadata_size {
            None | Some(..=0) => return Err(PeerError::NoMetadataSize),
            Some(s) => usize::try_from(s).unwrap_or(usize::MAX),
        };
        if size > cfg.metadata_max {
            return Err(PeerError::Oversize);
        }
        // Reserve the buffer before allocating it (global in-flight budget).
        let units = u32::try_from(size.div_ceil(UNIT)).map_err(|_| PeerError::Oversize)?;
        let _reserved = self
            .inner
            .budget
            .acquire_many(units)
            .await
            .map_err(|_| PeerError::Closed)?;
        let n = wire::block_count(size);
        let mut req = Vec::with_capacity(n * 32 + 5);
        // Probing: `INTERESTED` in the same write, so a choke delay overlaps the metadata
        // download (wire report: one RTT saved, D117).
        if cfg.probe {
            req.extend_from_slice(&wire::frame(wire::MSG_INTERESTED, &[]));
        }
        for piece in 0..n {
            req.extend_from_slice(&wire::metadata_request(their_id, piece as u32));
        }
        wr.write_all(&req).await?;
        add(&c.tcp_bytes_out, req.len() as u64);

        let mut raw = vec![0u8; size];
        let mut have = vec![false; n];
        let mut missing = n;
        let mut rejects = 0usize;
        let mut pex = PexBatch::default();
        while missing > 0 {
            let Msg::Extended(p) =
                read_msg(&mut rd, &mut discard, &c.tcp_bytes_in, track.as_deref_mut()).await?
            else {
                continue;
            };
            if p.first() != Some(&wire::OUR_UT_METADATA) {
                // Another extension (a repeated handshake, …): skipped, but within the same
                // per-peer budget as other messages. Probing keeps what `ut_pex` (BEP 11, the id
                // we advertised) says, for the probe's candidates (D143): a message that does
                // not parse is ignored, never a reason to drop the peer.
                charge(&mut discard, p.len())?;
                if cfg.probe && p.first() == Some(&wire::OUR_UT_PEX) {
                    pex.msgs = pex.msgs.saturating_add(1);
                    if (pex.msgs as usize) <= PEX_HANDOFF_MSGS
                        && let Ok(mut got) = wire::parse_pex(&p[1..])
                    {
                        pex.peers.append(&mut got);
                    }
                }
                continue;
            }
            match wire::parse_metadata_msg(&p[1..]).map_err(|_| PeerError::Protocol)? {
                MetadataMsg::Data {
                    piece,
                    total_size,
                    block,
                } => {
                    if total_size.is_some_and(|t| usize::try_from(t).ok() != Some(size)) {
                        return Err(PeerError::BadBlock);
                    }
                    let i = usize::try_from(piece).map_err(|_| PeerError::BadBlock)?;
                    let want = wire::block_len(size, i).ok_or(PeerError::BadBlock)?;
                    if block.len() != want {
                        return Err(PeerError::BadBlock);
                    }
                    let start = i * wire::BLOCK;
                    raw[start..start + want].copy_from_slice(block);
                    if !have[i] {
                        have[i] = true;
                        missing -= 1;
                    }
                }
                MetadataMsg::Reject { .. } => return Err(PeerError::Reject),
                // BEP 9: a peer without the entire metadata "MUST respond with a reject message
                // to any metadata request". At most a few per session (flood: give up).
                MetadataMsg::Request { piece } => {
                    rejects += 1;
                    if rejects > MAX_REJECTS_SENT {
                        return Err(PeerError::Protocol);
                    }
                    let r = wire::metadata_reject(their_id, piece);
                    wr.write_all(&r).await?;
                    add(&c.tcp_bytes_out, r.len() as u64);
                }
                MetadataMsg::Unknown => charge(&mut discard, p.len())?,
            }
        }
        // The connection goes to a header probe only when asked (probing, D117); otherwise it
        // closes here, as before.
        let mut live = keep.then(|| Live {
            rd,
            wr,
            reserved: theirs.reserved,
            peer_id: theirs.peer_id,
            ext,
            state,
            pex,
            sent_have_none,
            sent_interested: cfg.probe,
        });

        // Verify, price, then parse off the async threads, `decode_parallel` at once. The hash
        // and the value count allocate nothing; the decode reserves its priced cost (raw bytes
        // × 3 + 112 B per value + the parse's string bound, D110) from the decode budget, capped
        // at the whole budget so the
        // largest allowed dict still runs (alone).
        let _decode = self
            .inner
            .decode
            .acquire()
            .await
            .map_err(|_| PeerError::Closed)?;
        let limit = max_values(cfg.metadata_max);
        let (raw, m, values) = tokio::task::spawn_blocking(move || {
            let m = match_hash(&info_hash, &raw);
            let n = m.as_ref().map_or(0, |_| bencode::count_values(&raw, limit));
            (raw, m, n)
        })
        .await
        .map_err(|_| PeerError::Closed)?;
        let m = m.ok_or(PeerError::HashMismatch)?;
        if values > limit {
            let id = match m {
                Match::Sha1 => Identity::V1 { v2: None },
                Match::TruncatedSha256 { v1, v2 } => Identity::Hybrid { v1, v2 },
            };
            return Ok((raw, id, Err(InfoError::TooComplex), None));
        }
        let cost_units = decode_cost(size, values, cfg.metadata_max)
            .div_ceil(UNIT)
            .min(self.inner.decode_units);
        let _extra = self
            .inner
            .decode_budget
            .acquire_many(u32::try_from(cost_units).unwrap_or(u32::MAX))
            .await
            .map_err(|_| PeerError::Closed)?;
        let out_max = output_max(cfg.metadata_max);
        let (raw, id, parsed) = tokio::task::spawn_blocking(move || {
            let parsed = parse_info_bounded(&raw, out_max);
            let (id, parsed) = identify(m, &raw, parsed);
            (raw, id, parsed)
        })
        .await
        .map_err(|_| PeerError::Closed)?;
        if parsed.is_err() {
            live = None;
        }
        Ok((raw, id, parsed, live))
    }

    /// A connection to `addr` for a header probe of `info_hash` (D117): the same address
    /// filter, open-connection cap, attempt pace and brake, peer id and `v` as a metadata
    /// fetch, BEP 6 bit set, `HAVE_NONE` to peers that set it too, our extended handshake and
    /// `INTERESTED`, then the peer's extended handshake (within `handshake_timeout`). No
    /// metadata is asked for. The connection comes out of `room`. [`PeerError::NotTried`]: not
    /// dialled ([`Fetcher::seems_dead`], or no room).
    pub async fn connect_for_probe(
        &self,
        info_hash: [u8; 20],
        addr: SocketAddrV4,
        room: &Unit,
    ) -> Result<PeerConn, PeerError> {
        let cfg = &self.inner.cfg;
        let c = &self.inner.c;
        if !cfg.probe {
            return Err(PeerError::Filtered);
        }
        let (stream, place) = self.connect(addr, None, room).await?;
        let connected = Instant::now();
        let (rd, wr) = stream.into_split();
        let mut wr = WriteHalf::new(wr);
        let mut rd = BufReader::with_capacity(32 * 1024, rd);
        let mut state = PeerState::default();
        let mut discard = DISCARD_BUDGET;
        let mut accepted = None;
        let interested = wire::frame(wire::MSG_INTERESTED, &[]);
        let (theirs, fast, ext) =
            tokio::time::timeout_at(connected + cfg.handshake_timeout, async {
                let (theirs, fast) = self
                    .handshakes(
                        &mut rd,
                        &mut wr,
                        info_hash,
                        &mut accepted,
                        None,
                        &interested,
                    )
                    .await?;
                loop {
                    if let Msg::Extended(p) =
                        read_msg(&mut rd, &mut discard, &c.tcp_bytes_in, Some(&mut state)).await?
                    {
                        if p.first() == Some(&wire::EXT_HANDSHAKE) {
                            let e = wire::parse_ext_handshake(&p[1..])
                                .map_err(|_| PeerError::Protocol)?;
                            return Ok::<_, PeerError>((theirs, fast, e));
                        }
                        charge(&mut discard, p.len())?;
                    }
                }
            })
            .await
            .map_err(|_| PeerError::Timeout)??;
        Ok(PeerConn {
            addr,
            reserved: theirs.reserved,
            peer_id: theirs.peer_id,
            ext,
            state,
            pex: PexBatch::default(),
            sent_have_none: fast,
            sent_interested: true,
            rd,
            wr,
            place,
        })
    }
}

/// Take `n` bytes of skipped traffic from the per-peer budget; past it the peer is dropped.
fn charge(discard: &mut u64, n: usize) -> Result<(), PeerError> {
    let n = n as u64;
    if n > *discard {
        return Err(PeerError::Protocol);
    }
    *discard -= n;
    Ok(())
}

enum Msg {
    KeepAlive,
    /// Payload of an `extended` message (starting with the extended id).
    Extended(Vec<u8>),
    Other,
}

/// Read one length-prefixed message. `extended` messages up to [`MAX_EXTENDED`] are returned;
/// others are skipped within the per-peer `discard` budget. With `state` (header probes, D117)
/// the peer's choke, interest and piece-availability messages are recorded in it (still
/// charged to the budget); `piece` messages are skipped either way.
async fn read_msg<R: AsyncRead + Unpin>(
    r: &mut R,
    discard: &mut u64,
    bytes_in: &AtomicU64,
    state: Option<&mut PeerState>,
) -> Result<Msg, PeerError> {
    let len = r.read_u32().await? as usize;
    add(bytes_in, 4);
    if len == 0 {
        return Ok(Msg::KeepAlive);
    }
    let id = r.read_u8().await?;
    let body = len - 1;
    add(bytes_in, len as u64);
    if id == wire::MSG_EXTENDED {
        if body > MAX_EXTENDED || body == 0 {
            return Err(PeerError::Protocol);
        }
        let mut v = vec![0u8; body];
        r.read_exact(&mut v).await?;
        return Ok(Msg::Extended(v));
    }
    let body = body as u64;
    if body > *discard {
        return Err(PeerError::Protocol);
    }
    *discard -= body;
    if let Some(st) = state.filter(|_| PeerState::records(id)) {
        if body > MAX_BITFIELD as u64 {
            return Err(PeerError::Protocol);
        }
        let mut v = vec![0u8; body as usize];
        r.read_exact(&mut v).await?;
        st.record(id, &v)?;
        return Ok(Msg::Other);
    }
    let copied = tokio::io::copy(&mut r.take(body), &mut tokio::io::sink()).await?;
    if copied != body {
        return Err(PeerError::Closed);
    }
    Ok(Msg::Other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_paths() {
        let v1_raw = b"d6:lengthi5e4:name1:a12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        let h1 = sha1_smol::Sha1::from(&v1_raw[..]).digest().bytes();
        let (id, p) = verify_and_parse(&h1, v1_raw).unwrap();
        assert_eq!(id, Identity::V1 { v2: None });
        assert!(p.is_ok());
        assert!(verify_and_parse(&[0; 20], v1_raw).is_none());

        // hybrid: sighted by SHA-1 → v2 also recorded; sighted by truncated SHA-256 → stored by SHA-1.
        let hy = b"d9:file treed1:ad0:d6:lengthi5eeee6:lengthi5e12:meta versioni2e4:name1:a12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        let s1 = sha1_smol::Sha1::from(&hy[..]).digest().bytes();
        let s2: [u8; 32] = sha2::Sha256::digest(hy).into();
        let (id, _) = verify_and_parse(&s1, hy).unwrap();
        assert_eq!(id, Identity::V1 { v2: Some(s2) });
        let t: [u8; 20] = s2[..20].try_into().unwrap();
        let (id, _) = verify_and_parse(&t, hy).unwrap();
        assert_eq!(id, Identity::Hybrid { v1: s1, v2: s2 });

        // pure v2 under its truncated hash
        let v2 =
            b"d9:file treed1:ad0:d6:lengthi5eeee12:meta versioni2e4:name1:a12:piece lengthi16384ee";
        let t2: [u8; 32] = sha2::Sha256::digest(v2).into();
        let (id, _) = verify_and_parse(&t2[..20].try_into().unwrap(), v2).unwrap();
        assert_eq!(id, Identity::V2Only);
    }

    /// D97: what a worker uploads is verified exactly like a fetched dict.
    #[test]
    fn raw_uploads_are_verified_like_fetches() {
        let v1_raw = b"d6:lengthi5e4:name1:a12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        let h1 = sha1_smol::Sha1::from(&v1_raw[..]).digest().bytes();
        match outcome_from_raw(h1, v1_raw, 1 << 20).unwrap() {
            Outcome::Ok(f) => {
                assert_eq!(
                    (f.v1, f.info.name.as_str(), f.metadata_size),
                    (h1, "a", v1_raw.len())
                );
                assert!(f.raw.is_none());
            }
            o => panic!("{o:?}"),
        }
        assert_eq!(
            outcome_from_raw([0; 20], v1_raw, 1 << 20).unwrap_err(),
            RawError::Mismatch
        );
        assert_eq!(
            outcome_from_raw(h1, v1_raw, 10).unwrap_err(),
            RawError::TooLarge
        );
        // D119: a BEP 27 private dict is storable like any other.
        let private = b"d6:lengthi5e4:name1:a12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaa7:privatei1ee";
        let hp = sha1_smol::Sha1::from(&private[..]).digest().bytes();
        match outcome_from_raw(hp, private, 1 << 20) {
            Ok(Outcome::Ok(f)) => assert!(f.info.private && f.v1 == hp),
            o => panic!("{o:?}"),
        }
        let junk = b"i5e";
        let hj = sha1_smol::Sha1::from(&junk[..]).digest().bytes();
        assert!(matches!(
            outcome_from_raw(hj, junk, 1 << 20),
            Ok(Outcome::Invalid(_))
        ));
        for e in PEER_ERRORS {
            assert_eq!(PeerError::from_code(e.code()), Some(e));
        }
        assert_eq!(
            InfoError::from_code("too_complex"),
            Some(InfoError::TooComplex)
        );
        assert_eq!(InfoError::from_code("x"), None);
    }

    #[test]
    fn decode_pricing() {
        use crate::liveness::bencode::{Value, count_values};
        // The per-value price covers the tree's node size.
        assert!(std::mem::size_of::<Value>() * 2 <= VALUE_COST);
        assert!(std::mem::size_of::<(Vec<u8>, Value)>() <= VALUE_COST);
        // dict, 2 keys, int, string = 5
        assert_eq!(count_values(b"d1:ai1e1:b2:xye", 100), 5);
        assert_eq!(count_values(b"llelelee", 100), 4);
        // stops past the limit
        assert_eq!(count_values(&b"le".repeat(1000), 10), 11);
        // malformed input is priced past the limit (D110), never panics
        assert_eq!(count_values(b"99999999999999999999999:x", 10), 11);
        assert_eq!(count_values(b"i12", 10), 11);
        assert_eq!(max_values(16 << 20), 2 << 20);
        assert_eq!(max_values(1 << 10), 64 * 1024);
        // D110: the parse's string bound is reserved: 8 × the dict + 1 MiB, at most the cap
        // (`output_max`, which padding the dict does not raise).
        assert_eq!(decode_cost(10, 2, 1 << 20), 30 + 224 + 80 + (1 << 20));
        assert_eq!(
            decode_cost(1 << 20, 2, 1 << 20),
            (3 << 20) + 224 + (4 << 20)
        );
        assert_eq!(
            decode_cost(16 << 20, 2, 16 << 20),
            (48 << 20) + 224 + (48 << 20)
        );
        assert_eq!(decode_slot(16 << 20), 96 << 20);
        let f = Fetcher::new(FetchConfig {
            metadata_max: 16 << 20,
            decode_parallel: 4,
            ..FetchConfig::default()
        });
        assert_eq!(f.inner.decode_units, 4 * (96 << 20) / UNIT);
    }

    #[test]
    fn metadata_max_always_fits_the_budget() {
        let f = Fetcher::new(FetchConfig {
            inflight_max: 1500,
            metadata_max: 1 << 20,
            ..FetchConfig::default()
        });
        // 1500 B of budget is one whole KiB unit: a 1024 B fetch fits, a 1025 B one is
        // oversize instead of waiting forever for a second unit.
        assert_eq!(f.config().metadata_max, 1024);
        assert_eq!(f.inner.budget.available_permits(), 1);
    }

    #[test]
    fn reputation_strikes_bans_expires_and_is_bounded() {
        let a: SocketAddrV4 = "8.8.8.8:6881".parse().unwrap();
        let b: SocketAddrV4 = "8.8.4.4:6881".parse().unwrap();
        let hour = Duration::from_secs(3600);
        let t = Instant::now();
        let mut r = Reputation::new(3, 3, hour);
        assert!(!r.strike(a, 1, t));
        assert!(!r.strike(a, 1, t));
        assert!(!r.skipped(&a, t));
        assert!(r.strike(a, 1, t), "third strike");
        assert!(r.skipped(&a, t + hour - Duration::from_secs(1)));
        assert!(!r.skipped(&a, t + hour), "ban over");
        assert_eq!(r.len(), 0);
        // An echo prefix counts double, never alone: two failures, not one.
        assert!(!r.strike(b, 2, t));
        assert!(r.strike(b, 2, t));
        // Strikes without a ban are forgotten an hour after the last one.
        let c: SocketAddrV4 = "1.1.1.1:1".parse().unwrap();
        r.strike(c, 2, t);
        assert!(!r.strike(c, 1, t + hour), "old strikes reset");
        // Success clears.
        r.clear(&c);
        assert!(!r.skipped(&c, t));
        // Bounded: the least recently struck entry goes.
        let mut r = Reputation::new(2, 3, hour);
        for i in 0..10u16 {
            r.strike(SocketAddrV4::new([9, 9, 9, 9].into(), i + 1), 1, t);
        }
        assert_eq!(r.len(), 2);
        assert!(echo_prefix(b"-XT0100-abcdefghijkl"));
        assert!(echo_prefix(b"cf-aa84-abcdefghijkl"));
        assert!(!echo_prefix(b"-qB4650-abcdefghijkl"));
    }

    #[test]
    fn recent_peers_expire_and_are_bounded() {
        let p = |i: u16| SocketAddrV4::new([8, 8, 8, 8].into(), i);
        let (t, s) = (Instant::now(), Duration::from_secs);
        let mut r = Recent::new(s(100), 3);
        r.insert(p(1), t);
        r.insert(p(2), t + s(10));
        assert!(r.has(&p(1), t + s(99)) && !r.has(&p(1), t + s(100)));
        // Entered again: a hundred seconds from then on, and its first entry's end is ignored.
        r.insert(p(1), t + s(50));
        r.insert(p(3), t + s(111));
        assert!(r.has(&p(1), t + s(149)) && !r.has(&p(2), t + s(111)));
        r.remove(&p(1));
        assert!(!r.has(&p(1), t + s(111)));
        // The oldest goes.
        for i in 10..20 {
            r.insert(p(i), t + s(112));
        }
        assert_eq!((r.until.len(), r.order.len()), (3, 3));
        assert!(r.has(&p(19), t + s(112)) && !r.has(&p(16), t + s(112)));
        // Only the last seconds.
        let mut r = Recent::new(s(100), 9);
        for i in 0..5 {
            r.insert(p(i), t + s(u64::from(i) * 10));
        }
        r.forget_last(s(20), t + s(40));
        let left = (0..5).filter(|i| r.has(&p(*i), t + s(40)));
        assert_eq!(left.collect::<Vec<_>>(), [0, 1, 2]);
        // Zero: nothing is remembered.
        let mut r = Recent::new(s(0), 9);
        r.insert(p(1), t);
        assert!(!r.has(&p(1), t) && r.order.is_empty());
    }

    #[test]
    fn peer_id_shape() {
        let id = new_peer_id();
        assert_eq!(&id[..8], &crate::identity::PEER_ID_PREFIX);
        assert_ne!(
            &id[..8],
            b"-MG0300-",
            "the prefix follows the crate version (D115)"
        );
    }

    #[test]
    fn failure_codes() {
        let mut f = FetchFailure {
            error: PeerError::Connect,
            oversize: false,
            peers_tried: 0,
            skipped: 0,
        };
        assert_eq!(f.code(), "no_peers");
        f.skipped = 2;
        assert_eq!(f.code(), "fake_peers");
        f.error = PeerError::NotTried;
        assert_eq!(f.code(), "not_tried");
        assert!(PeerError::HashMismatch > PeerError::Connect);
    }
}
