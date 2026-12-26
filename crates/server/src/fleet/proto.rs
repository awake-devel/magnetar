//! Wire format between the server and its crawl workers (D96–D98, docs/WORKERS.md). JSON over
//! the server's HTTPS API under `/api/v1/worker/`, with a worker token and the
//! [`API_HEADER`] on every request. Infohashes are 40 lowercase hex characters; an info dict
//! travels as the raw bencoded bytes in standard base64, so the server can hash exactly what
//! the swarm sent.
//!
//! Compatibility rule: any change a peer of the previous [`WORKER_API`] could misread bumps
//! the number; the server refuses a worker of another number (409 `worker_api_mismatch`) and
//! the worker stops with that message. New optional fields with a default do not need a bump.

use magnetar_core::api::{WorkerDhtState, WorkerNetState};
use magnetar_core::model::Liveness;
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

/// The worker API version this build speaks.
pub const WORKER_API: u32 = 1;
/// Request header carrying the worker's [`WORKER_API`].
pub const API_HEADER: &str = "x-magnetar-worker-api";

pub const HELLO: &str = "/api/v1/worker/hello";
pub const HEARTBEAT: &str = "/api/v1/worker/heartbeat";
pub const LEASE: &str = "/api/v1/worker/liveness/lease";
pub const LIVENESS_RESULTS: &str = "/api/v1/worker/liveness/results";
pub const RELEASE: &str = "/api/v1/worker/liveness/release";
pub const TRIAGE: &str = "/api/v1/worker/dht/triage";
pub const DHT_RESULTS: &str = "/api/v1/worker/dht/results";
/// Header-probe backfill (D118): lease indexed torrents to probe, give back unworked ones. The
/// dicts and probes travel on [`DHT_RESULTS`]. Absent from older servers (404).
pub const PROBE_LEASE: &str = "/api/v1/worker/probe/lease";
pub const PROBE_RELEASE: &str = "/api/v1/worker/probe/release";

/// Sent once at start (and again after the server restarted).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Hello {
    /// `magnetar-server --version` of the worker.
    pub version: String,
    /// `std::env::consts::ARCH`.
    pub arch: String,
    pub liveness: bool,
    /// DHT mode (`polite` / `aggressive`), None when the worker does not crawl.
    pub dht: Option<String>,
    pub dht_ports: Vec<u16>,
    /// The worker's largest info dict (`MAGNETAR_DHT_METADATA_MAX`): a torrent above it is
    /// left to a worker or server with a larger limit instead of being marked final.
    pub metadata_max: u64,
    /// Version of the worker's built-in blocklist (the server screens again anyway).
    pub blocklist_version: i16,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HelloResponse {
    /// The name the worker's token was configured with.
    pub name: String,
    pub server_version: String,
    pub worker_api: u32,
    /// Seed-check lease length, seconds.
    pub lease_secs: u64,
    /// Most infohashes per lease, per triage request and per result upload.
    pub max_lease: u32,
    pub max_triage: u32,
    pub max_results: u32,
    /// Largest request body the worker endpoints accept, bytes.
    pub max_body: u64,
    /// The server's `MAGNETAR_DHT_METADATA_MAX`.
    pub metadata_max: u64,
}

/// The answer to a heartbeat the server has no hello for (D146): its worker table lives in
/// memory, so after a restart it asks each worker to say hello again. A server that knows the
/// worker answers `204` with no body (read as the default: nothing needed).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HeartbeatAnswer {
    pub hello_needed: bool,
}

/// Every ~30 s: what the server shows in `/api/v1/stats.workers`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Heartbeat {
    pub uptime_secs: u64,
    pub rss_mb: Option<f64>,
    pub mem_available_mb: Option<f64>,
    /// Slowed down or paused for memory, connection-tracking or packet-loss pressure.
    pub pressure: bool,
    pub dht: Option<WorkerDhtState>,
    /// What it costs its line. None from older workers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net: Option<WorkerNetState>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LeaseRequest {
    pub max: u32,
    /// The worker asks the DHT when no tracker answers. One that does not must send false: it is
    /// then not handed the torrents only the DHT knows. Workers older than the field have DHT.
    /// Not read by [`PROBE_LEASE`].
    pub dht: bool,
}

impl Default for LeaseRequest {
    fn default() -> Self {
        Self { max: 0, dht: true }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LeaseItem {
    pub infohash: String,
    pub trackers: Vec<String>,
}

/// Due infohashes reserved for this worker until `expires_at` (unix time); never handed to
/// anyone else meanwhile. Unanswered at expiry, they are due again for everyone.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Lease {
    pub expires_at: i64,
    pub items: Vec<LeaseItem>,
}

/// Indexed torrents reserved for this worker's backfill probes until `expires_at` (D118): it
/// looks each up in the DHT, fetches its dict, probes it and uploads both on [`DHT_RESULTS`]
/// (where a hash leased here counts as held, D113). Unanswered at expiry, they are due again;
/// unworked ones go back with [`PROBE_RELEASE`] (a [`Release`] body).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeLease {
    pub expires_at: i64,
    pub infohashes: Vec<String>,
    /// The server is filling its backfill queue now: an empty lease is worth asking again soon.
    pub filling: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LivenessResults {
    pub results: Vec<Liveness>,
    /// As in [`LeaseRequest`]: without DHT, a miss on a torrent that names no tracker says nothing
    /// and is left for a checker that has it.
    pub dht: bool,
}

impl Default for LivenessResults {
    fn default() -> Self {
        Self {
            results: Vec::new(),
            dht: true,
        }
    }
}

/// Leased infohashes the worker gives back unchecked (it is stopping): due again at once.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Release {
    pub infohashes: Vec<String>,
}

/// `accepted`: written as the server's own check; `ignored`: not leased to this worker (any
/// more) or malformed.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Ack {
    pub accepted: u32,
    pub ignored: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TriageItem {
    pub h: String,
    /// `sample`, `announce` or `get_peers`.
    pub via: String,
    /// Country (ISO alpha-2) and AS number of the node that told the worker about the hash,
    /// resolved on the worker (D105); `""` = resolved but unknown. Never an address. Absent:
    /// no geo database there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asn: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TriageRequest {
    pub items: Vec<TriageItem>,
    /// Sent before without an answer, which may have been lost after the server queued the
    /// hashes for this worker: `fetch` then also lists those it already holds. Older servers
    /// ignore it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub retry: bool,
    /// DHT nodes the worker heard from (once per node and UTC day) since its last request, by
    /// country and network (D105). Aggregates only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub geo_nodes: Vec<GeoTally>,
    /// AS organisation names the worker has not sent yet (public registry data).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub as_names: Vec<AsName>,
}

/// A count by country / network (no address).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GeoTally {
    pub cc: Option<String>,
    pub asn: Option<u32>,
    pub n: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AsName {
    pub asn: u32,
    pub org: String,
}

/// The hashes this worker should fetch now: new to the whole fleet, or due again. Each is
/// leased to it in `dht_seen` (1 h) so nobody else fetches it meanwhile.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TriageResponse {
    pub fetch: Vec<String>,
    pub blocked: u32,
    pub known: u32,
    /// New hashes not queued because this worker reached its hourly cap (D113,
    /// `MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR`). Absent from older servers (0).
    #[serde(skip_serializing_if = "is_zero")]
    pub capped: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// What became of one hash the worker was told to fetch.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DhtOutcome {
    /// Verified, parsed and passed the worker's blocklist: the raw info dict, base64. The
    /// server verifies it against `sighted` again and classifies and screens it itself.
    Metadata {
        raw: String,
    },
    /// The worker's blocklist stopped it: hash only, nothing named leaves the worker. `v1` is
    /// the SHA-1 of a hybrid sighted under its truncated v2 hash. `tier` is for counts only.
    Blocked {
        #[serde(default)]
        v1: Option<String>,
        #[serde(default)]
        tier: String,
        #[serde(default)]
        rule_version: i16,
    },
    /// Verified but not storable (pure v2, unusable dict: `code` as `InfoError::code`).
    /// `Private` (BEP 27) is sent only by workers older than D119: a private dict now goes up
    /// as `Metadata` like any other.
    Private,
    V2Only,
    Invalid {
        code: String,
    },
    /// Every peer offered more than the worker's `metadata_max`.
    Oversize,
    /// No verified dict: `code` as `FetchFailure::code` (`no_peers`, `fake_peers`, `connect`,
    /// `timeout`, …). `not_tried`: no packet was sent, not an attempt; a server that does not
    /// know the code rejects the item, and the hash comes due again when its lease ends.
    Failed {
        code: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DhtResult {
    /// The hash it was triaged under.
    pub sighted: String,
    #[serde(default)]
    pub via: String,
    #[serde(default)]
    pub peers_seen: u32,
    #[serde(flatten)]
    pub outcome: DhtOutcome,
    /// The worker's header probe of this torrent (D117), only with a `metadata` outcome. Older
    /// workers send none and older servers ignore it (no [`WORKER_API`] bump).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeReport>,
}

/// A header probe's result (D117, docs/PROBES.md): what sniff found in the blocks a worker
/// read from the torrent's peers. Only detections of confidence 80+ travel; file paths never
/// do (`i` is the display index in the info dict, which the server holds). The server checks
/// every field against its own file list and sniff's label registry
/// ([`crate::probes::validate`]) and stores it only for a torrent it stored and classified
/// itself as not adult and not blocked.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeReport {
    /// `magnetar_core::probe::PROBE_VERSION`.
    pub v: u16,
    /// `ok` or `partial` (other probe outcomes are not uploaded).
    pub status: String,
    /// Piece payload the probe received / served (upload mode).
    pub bytes_in: u64,
    pub uploaded: u64,
    /// Peer connections it used.
    pub peers: u8,
    pub files: Vec<magnetar_core::model::ProbeFile>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DhtResults {
    pub items: Vec<DhtResult>,
}

/// [`DhtResults`] as the server reads it, in memory that the size of the body bounds (D219). Three bytes
/// of JSON (`{},`) can make a struct of 400, so the list ends one past [`MAX_RESULTS`](super::MAX_RESULTS),
/// a probe stays text until its dict is verified, and unknown fields are skipped, not kept.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SentResults {
    #[serde(deserialize_with = "items_to_one_past_the_limit")]
    pub items: Vec<SentResult>,
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "SentFields")]
pub struct SentResult {
    pub sighted: String,
    pub via: String,
    pub peers_seen: u32,
    pub outcome: DhtOutcome,
    /// JSON of a [`ProbeReport`].
    pub probe: Option<Box<RawValue>>,
}

/// The fields of [`DhtResult`] and of every [`DhtOutcome`]. A flattened enum would keep a copy of all
/// that it does not know.
#[derive(Deserialize)]
struct SentFields {
    sighted: String,
    #[serde(default)]
    via: String,
    #[serde(default)]
    peers_seen: u32,
    kind: String,
    raw: Option<String>,
    v1: Option<String>,
    #[serde(default)]
    tier: String,
    #[serde(default)]
    rule_version: i16,
    code: Option<String>,
    probe: Option<Box<RawValue>>,
}

impl TryFrom<SentFields> for SentResult {
    type Error = &'static str;

    fn try_from(f: SentFields) -> Result<Self, Self::Error> {
        let code = f.code.ok_or("missing field `code`");
        let outcome = match f.kind.as_str() {
            "metadata" => DhtOutcome::Metadata {
                raw: f.raw.ok_or("missing field `raw`")?,
            },
            "blocked" => DhtOutcome::Blocked {
                v1: f.v1,
                tier: f.tier,
                rule_version: f.rule_version,
            },
            "private" => DhtOutcome::Private,
            "v2_only" => DhtOutcome::V2Only,
            "invalid" => DhtOutcome::Invalid { code: code? },
            "oversize" => DhtOutcome::Oversize,
            "failed" => DhtOutcome::Failed { code: code? },
            _ => return Err("unknown kind"),
        };
        Ok(Self {
            sighted: f.sighted,
            via: f.via,
            peers_seen: f.peers_seen,
            outcome,
            probe: f.probe,
        })
    }
}

fn items_to_one_past_the_limit<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Vec<SentResult>, D::Error> {
    struct Items;
    impl<'de> Visitor<'de> for Items {
        type Value = Vec<SentResult>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list of results")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut items = Vec::new();
            while items.len() <= super::MAX_RESULTS {
                let Some(item) = seq.next_element()? else {
                    return Ok(items);
                };
                items.push(item);
            }
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(items)
        }
    }
    d.deserialize_seq(Items)
}

/// What the server did with an upload (counts per item).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DhtAck {
    /// Verified dicts that became new rows / that were already stored.
    pub stored: u32,
    pub not_new: u32,
    /// Blocked: by the server's own screen of an uploaded dict, or reported by the worker.
    pub blocked: u32,
    /// Refused: hash mismatch, too large, bad base64 or hash, unknown code.
    pub rejected: u32,
    /// Statuses written (private, v2-only, invalid, oversize, failures).
    pub applied: u32,
    /// Reports for hashes not queued (lease expired and handed out again, or never queued).
    pub ignored: u32,
    /// Header probes stored, and refused (bad field, no stored row, adult, blocked, a probe on
    /// a non-metadata item). A refused probe never costs its dict. Absent from older servers.
    #[serde(skip_serializing_if = "is_zero")]
    pub probe_stored: u32,
    /// D118: dicts stored for the probe backfill (Nostr-only torrents); not in
    /// `stored`, which counts discoveries. Absent from older servers.
    #[serde(skip_serializing_if = "is_zero")]
    pub backfill_stored: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub probe_rejected: u32,
}

pub fn parse_hash(h: &str) -> Option<[u8; 20]> {
    if h.len() != 40 {
        return None;
    }
    hex::decode(h).ok()?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_are_tagged() {
        let r = DhtResult {
            sighted: "ab".repeat(20),
            via: "sample".into(),
            peers_seen: 3,
            outcome: DhtOutcome::Blocked {
                v1: None,
                tier: "hard".into(),
                rule_version: 1,
            },
            probe: None,
        };
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["kind"], "blocked");
        assert!(j.get("raw").is_none(), "a blocked report carries no dict");
        assert_eq!(serde_json::from_value::<DhtResult>(j).unwrap(), r);
        let f: DhtResult =
            serde_json::from_str(r#"{"sighted":"x","kind":"failed","code":"no_peers","extra":1}"#)
                .unwrap();
        assert_eq!(
            f.outcome,
            DhtOutcome::Failed {
                code: "no_peers".into()
            }
        );
        assert!(serde_json::from_str::<DhtResult>(r#"{"sighted":"x","kind":"what"}"#).is_err());
    }

    /// The server reads with [`SentResults`] what a worker writes with [`DhtResults`].
    #[test]
    fn the_server_reads_every_outcome() {
        let code = || "no_peers".to_string();
        let outcomes = [
            DhtOutcome::Metadata { raw: "ZA==".into() },
            DhtOutcome::Blocked {
                v1: Some("ab".repeat(20)),
                tier: "hard".into(),
                rule_version: 3,
            },
            DhtOutcome::Private,
            DhtOutcome::V2Only,
            DhtOutcome::Invalid { code: code() },
            DhtOutcome::Oversize,
            DhtOutcome::Failed { code: code() },
        ];
        let probe = ProbeReport {
            v: 1,
            status: "ok".into(),
            ..Default::default()
        };
        let items = outcomes.map(|outcome| DhtResult {
            sighted: "cd".repeat(20),
            via: "sample".into(),
            peers_seen: 3,
            outcome,
            probe: Some(probe.clone()),
        });
        let sent = DhtResults {
            items: items.to_vec(),
        };
        let read: SentResults =
            serde_json::from_slice(&serde_json::to_vec(&sent).unwrap()).unwrap();
        let read: Vec<DhtResult> = read
            .items
            .into_iter()
            .map(|r| DhtResult {
                sighted: r.sighted,
                via: r.via,
                peers_seen: r.peers_seen,
                outcome: r.outcome,
                probe: r.probe.map(|p| serde_json::from_str(p.get()).unwrap()),
            })
            .collect();
        assert_eq!(read, sent.items);

        // As from an old worker or a newer one; and what no worker sends.
        let parse = |s: &str| serde_json::from_str::<SentResult>(s);
        let old = parse(r#"{"sighted":"x","kind":"blocked","more":[1]}"#).unwrap();
        assert!(old.probe.is_none() && old.via.is_empty());
        for bad in [
            r#"{"sighted":"x","kind":"what"}"#,
            r#"{"sighted":"x","kind":"metadata"}"#,
            r#"{"sighted":"x","kind":"failed"}"#,
            r#"{"kind":"private"}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    /// A worker older than the field has DHT; one that says it has none is believed.
    #[test]
    fn a_seed_checker_without_dht_says_so() {
        let old: LeaseRequest = serde_json::from_str(r#"{"max":5}"#).unwrap();
        assert_eq!(old, LeaseRequest { max: 5, dht: true });
        let old: LivenessResults = serde_json::from_str(r#"{"results":[]}"#).unwrap();
        assert!(old.dht);
        let none = LeaseRequest { max: 5, dht: false };
        let j = serde_json::to_string(&none).unwrap();
        assert_eq!(serde_json::from_str::<LeaseRequest>(&j).unwrap(), none);
        let none = LivenessResults {
            dht: false,
            ..Default::default()
        };
        let j = serde_json::to_string(&none).unwrap();
        assert!(!serde_json::from_str::<LivenessResults>(&j).unwrap().dht);
    }

    /// D117: the probe is optional both ways: an old worker's item has none, an item with one
    /// round-trips, and a probe-less item serialises exactly as before.
    #[test]
    fn probe_is_optional() {
        let old: DhtResult =
            serde_json::from_str(r#"{"sighted":"x","kind":"metadata","raw":"ZA=="}"#).unwrap();
        assert!(old.probe.is_none());
        assert!(serde_json::to_value(&old).unwrap().get("probe").is_none());
        let with = DhtResult {
            probe: Some(ProbeReport {
                v: 1,
                status: "ok".into(),
                bytes_in: 65536,
                files: vec![magnetar_core::model::ProbeFile {
                    i: 0,
                    size: 9,
                    label: "video.mkv".into(),
                    confidence: 97,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..old
        };
        let j = serde_json::to_value(&with).unwrap();
        assert_eq!(j["kind"], "metadata");
        assert_eq!(j["probe"]["files"][0]["label"], "video.mkv");
        assert_eq!(serde_json::from_value::<DhtResult>(j).unwrap(), with);
        let ack: DhtAck = serde_json::from_str(r#"{"stored":1}"#).unwrap();
        assert_eq!((ack.probe_stored, ack.probe_rejected), (0, 0));
        assert!(
            serde_json::to_value(&ack)
                .unwrap()
                .get("probe_stored")
                .is_none()
        );
    }

    #[test]
    fn hashes() {
        assert_eq!(parse_hash(&"0a".repeat(20)), Some([10; 20]));
        assert_eq!(parse_hash(&"0A".repeat(20)), Some([10; 20]));
        assert!(parse_hash("0a").is_none());
        assert!(parse_hash(&"zz".repeat(20)).is_none());
    }
}
