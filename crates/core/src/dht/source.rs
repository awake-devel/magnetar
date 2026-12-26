//! Asking the node that named hashes for their peers.
//!
//! A node that answers `sample_infohashes` stores peers for exactly the hashes it names, up to 20
//! of them, and is one destination for the router; an iterative lookup is about 21 more per hash.
//! One [`SourceNode`] asks one node about hash after hash: from the virtual node that sampled it
//! (one flow), at the pace of our own per-IP limit (1 query/s, D54). That limit is waited for: it
//! says nothing about the hash. The caller runs one task per node, so a slow or dead one delays
//! nobody else.

use std::net::SocketAddrV4;
use std::time::Duration;

use tokio::time::Instant;

use super::engine::{Dht, QueryError, SourceQuery};
use super::krpc::{Id, Query};
use super::lookup::rank_peers;

/// Time one node may take in all: waits for the per-IP limit and for its answers. At 1 query/s
/// enough for every hash of a sample (20 at most), twice over.
pub const SOURCE_TIME: Duration = Duration::from_secs(60);
/// Queries in a row without an answer (or refused) after which the node is given up.
const STRIKES: u8 = 2;
/// Wait when a query could not go out although the per-IP limit had room.
const RETRY: Duration = Duration::from_millis(250);

/// What [`SourceNode::ask`] got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    /// Peers we may connect to, likeliest to answer first. Never empty.
    Peers(Vec<SocketAddrV4>),
    /// The node answered and has no usable peer.
    NoPeers,
    /// The node is not worth another query (silent, refusing, or out of time): neither this hash
    /// nor the next ones were answered.
    GaveUp,
}

/// One node, asked about one hash at a time.
pub struct SourceNode<'a> {
    dht: &'a Dht,
    addr: SocketAddrV4,
    node: usize,
    left: Duration,
    strikes: u8,
}

impl<'a> SourceNode<'a> {
    /// `time`: how long the node may take in all ([`SOURCE_TIME`]). Waits for our own global pace
    /// are not its time.
    pub fn new(dht: &'a Dht, addr: SocketAddrV4, time: Duration) -> Self {
        Self {
            dht,
            addr,
            node: dht.home_node(addr.ip()),
            left: time,
            strikes: 0,
        }
    }

    async fn wait(&mut self, d: Duration) {
        let d = d.min(self.left);
        tokio::time::sleep(d).await;
        self.left -= d;
    }

    /// `get_peers` for `info_hash`; a lost answer is asked for once more.
    pub async fn ask(&mut self, info_hash: Id) -> Asked {
        let dht = self.dht;
        while self.strikes < STRIKES && !self.left.is_zero() {
            let wait = dht.ready_in(self.addr.ip());
            if !wait.is_zero() {
                self.wait(wait).await;
                continue;
            }
            let mut sent = None;
            let q = Query::GetPeers { info_hash };
            let r = dht
                .query_then(self.node, self.addr, q, || {
                    dht.note_source(SourceQuery::Sent);
                    sent = Some(Instant::now());
                })
                .await;
            if let Some(t) = sent {
                self.left = self.left.saturating_sub(t.elapsed());
            }
            match r {
                Ok(r) => {
                    self.strikes = 0;
                    dht.learn_nodes(&r.nodes, &info_hash);
                    let mut peers = r.values;
                    dht.retain_allowed(&mut peers);
                    dht.note_source(SourceQuery::Answered {
                        peers: !peers.is_empty(),
                    });
                    if peers.is_empty() {
                        return Asked::NoPeers;
                    }
                    let ip = *self.addr.ip();
                    let told = peers.into_iter().map(|p| (p, ip));
                    return Asked::Peers(rank_peers(told, |p| dht.tiers_of(p)));
                }
                // Another sender (sampler, lookup) took the token, or too many queries are out.
                Err(QueryError::RateLimited | QueryError::Busy) => self.wait(RETRY).await,
                Err(QueryError::Filtered | QueryError::Stopped) => self.left = Duration::ZERO,
                Err(QueryError::Timeout | QueryError::Remote(_) | QueryError::Io) => {
                    self.strikes += 1;
                }
            }
        }
        Asked::GaveUp
    }
}
