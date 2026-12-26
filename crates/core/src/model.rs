//! Domain model shared by every component (ARCHITECTURE.md §3).
//!
//! All hex strings are lowercase. Times are unix seconds.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::query::SearchQuery;
use crate::release::ReleaseAttrs;

/// 64 lowercase hex chars (event id or pubkey). The bytes are [`crate::hash::Key32`].
pub type Hex32 = String;
/// 40 lowercase hex chars (BitTorrent v1 infohash). The bytes are [`crate::hash::InfoHash`].
pub type Hex20 = String;

pub const KIND_PROFILE: u16 = 0;
pub const KIND_CONTACTS: u16 = 3;
pub const KIND_REPORT: u16 = 1984;
pub const KIND_TORRENT: u16 = 2003;
pub const KIND_TORRENT_COMMENT: u16 = 2004;
pub const KIND_COMMENT: u16 = 1111;
pub const KIND_MUTE_LIST: u16 = 10000;
pub const KIND_RELAY_LIST: u16 = 10002;
pub const KIND_KIND_MUTE_SET: u16 = 30007;

/// A raw nostr event exactly as received (tags and content untouched, see nostr-nips.md §1.2).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawEvent {
    pub id: Hex32,
    pub pubkey: Hex32,
    pub created_at: i64,
    pub kind: u16,
    pub tags: Vec<Vec<String>>,
    pub content: String,
    pub sig: String,
}

impl RawEvent {
    /// Parse NIP-01 JSON. Does NOT verify.
    pub fn from_json(s: &str) -> Result<Self> {
        Ok(serde_json::from_str(s)?)
    }

    /// NIP-01 wire JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("RawEvent serializes")
    }

    /// Recompute the id and verify the BIP340 signature (D5).
    pub fn verify(&self) -> Result<()> {
        let ev = nostr::prelude::Event::from_json(self.to_json())
            .map_err(|_| Error::Rejected(Rejection::BadJson))?;
        if !ev.verify_id() {
            return Err(Error::Rejected(Rejection::BadId));
        }
        if !ev.verify_signature() {
            return Err(Error::Rejected(Rejection::BadSig));
        }
        Ok(())
    }

    /// First tag with this name.
    pub fn tag(&self, name: &str) -> Option<&Vec<String>> {
        self.tags
            .iter()
            .find(|t| t.first().map(String::as_str) == Some(name))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TorrentFile {
    pub path: String,
    pub size: Option<u64>,
}

/// Result of parsing a kind 2003 (D4). Produced by `nip35::parse_torrent`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ParsedTorrent {
    pub event_id: Hex32,
    pub pubkey: Hex32,
    pub created_at: i64,
    pub infohash: Hex20,
    pub infohash_v2: Option<String>,
    pub title: String,
    pub description: String,
    pub files: Vec<TorrentFile>,
    pub total_size: Option<u64>,
    pub trackers: Vec<String>,
    pub category: Category,
    pub category_path: Vec<String>,
    pub hashtags: Vec<String>,
    pub external_ids: Vec<(String, String)>,
    pub source_url: Option<String>,
    pub published_at: Option<i64>,
    pub pow_bits: u8,
    pub pow_committed: Option<u8>,
}

impl ParsedTorrent {
    /// Space-joined file paths used for full-text indexing (capped at 32 KiB).
    pub fn files_text(&self) -> String {
        let mut s = String::new();
        for f in &self.files {
            if s.len() > 32 * 1024 {
                break;
            }
            if !s.is_empty() {
                s.push(' ');
            }
            s.push_str(&f.path);
        }
        s
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Video,
    Audio,
    Application,
    Game,
    Porn,
    Anime,
    Book,
    Picture,
    Other,
}

impl Category {
    pub const ALL: [Category; 9] = [
        Category::Video,
        Category::Audio,
        Category::Application,
        Category::Game,
        Category::Porn,
        Category::Anime,
        Category::Book,
        Category::Picture,
        Category::Other,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Category::Video => "video",
            Category::Audio => "audio",
            Category::Application => "application",
            Category::Game => "game",
            Category::Porn => "porn",
            Category::Anime => "anime",
            Category::Book => "book",
            Category::Picture => "picture",
            Category::Other => "other",
        }
    }
}

impl std::str::FromStr for Category {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Category::ALL
            .into_iter()
            .find(|c| c.as_str() == s)
            .ok_or_else(|| Error::Invalid(format!("unknown category {s}")))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Comment {
    pub event_id: Hex32,
    pub pubkey: Hex32,
    pub created_at: i64,
    /// 2004 or 1111.
    pub kind: u16,
    pub torrent_event_id: Hex32,
    pub content: String,
}

/// What ingest decided about one verified raw event.
#[derive(Clone, Debug)]
pub enum IngestItem {
    Torrent(Box<ParsedTorrent>, RawEvent),
    /// Comment whose target is a known (or at least referenced) torrent. The orphan check
    /// (D7) needs the store and is done by `ingest::ingest_into`.
    Comment(Comment, RawEvent),
    ContactList(RawEvent),
    MuteList(RawEvent),
    Report(RawEvent),
    RelayList(RawEvent),
    Profile(RawEvent),
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    BadJson,
    BadId,
    BadSig,
    FutureDated,
    UnsupportedKind,
    NoInfohash,
    OrphanComment,
    TooLarge,
    /// The hard illegal-content blocklist matched (D53), or the infohash/event was blocked
    /// before. Never says which rule or term.
    Blocked,
    /// The database refuses its values, and would again.
    Unstorable,
}

impl Rejection {
    /// NIP-01 OK message for this rejection.
    pub fn ok_message(&self) -> &'static str {
        match self {
            Rejection::BadJson => "invalid: bad json",
            Rejection::BadId => "invalid: event id does not match",
            Rejection::BadSig => "invalid: bad signature",
            Rejection::FutureDated => "invalid: created_at too far in the future",
            Rejection::UnsupportedKind => "blocked: kind not accepted",
            Rejection::NoInfohash => "invalid: no valid infohash",
            Rejection::OrphanComment => "blocked: comment references unknown torrent",
            Rejection::TooLarge => "invalid: event too large",
            Rejection::Blocked => "blocked: content policy",
            Rejection::Unstorable => "invalid: event cannot be stored",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LivenessSource {
    Udp,
    Http,
    Dht,
    DhtValues,
    /// Not a check: peers served the info dict when the crawler fetched it. `dht_peers_est` is how
    /// many were known then, `checked_at` when that was. The first check comes a week later.
    Discovery,
    None,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Liveness {
    pub infohash: Hex20,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub completed: Option<u32>,
    pub dht_peers_est: Option<u32>,
    pub source: LivenessSource,
    pub trackers_ok: u16,
    pub trackers_failed: u16,
    pub checked_at: i64,
    pub expires_at: i64,
}

impl Liveness {
    /// Best available peer count: max(seeders, dht estimate).
    pub fn best_peers(&self) -> Option<u32> {
        match (self.seeders, self.dht_peers_est) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).max(b.unwrap_or(0))),
        }
    }

    /// Fresh, answered, and nobody seeding. Unknown is never dead (D17).
    pub fn is_dead(&self, now: i64) -> bool {
        now < self.expires_at && self.best_peers() == Some(0)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TrustFactor {
    pub code: String,
    pub delta: i32,
    pub detail: String,
    pub evidence: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TrustScore {
    pub pubkey: Hex32,
    pub score: u8,
    pub factors: Vec<TrustFactor>,
    pub root: Option<Hex32>,
    pub computed_at: i64,
    pub graph_version: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RelayInfo {
    pub url: String,
    /// "seed" | "nip65" | "kind3" | "hint" | "nip66" | "manual"
    pub source: String,
    pub enabled: bool,
    pub last_ok: Option<i64>,
    pub last_err: Option<String>,
    pub consecutive_failures: u32,
    pub next_try_at: i64,
    pub events_found: u64,
    pub supports_neg: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Cursor {
    pub relay: String,
    pub kind: u16,
    pub newest_seen: Option<i64>,
    pub backfill_until: Option<i64>,
    pub backfill_done: bool,
    /// The forward sweep that has not reached `newest_seen` yet.
    #[serde(default)]
    pub sweep: Option<Sweep>,
}

/// An unfinished forward sweep: `low..=top` was read, `newest_seen..low` was not. `low <= top`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Sweep {
    /// Where it started: `newest_seen` once it ends.
    pub top: i64,
    /// `until` of the next page (inclusive).
    pub low: i64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OverrideAction {
    Block,
    Trust,
}

/// Every field has a default when read (D77): a client may POST `{"name", "query",
/// "notify"}` without `id` (0 = create) or the notifier fields.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SavedSearch {
    pub id: i64,
    pub name: String,
    pub query: SearchQuery,
    pub notify: bool,
    pub last_checked: Option<i64>,
    pub last_seen_created_at: Option<i64>,
}

/// Where an infohash is known from (D51, docs/DHT.md §5): Nostr events, the DHT crawler's
/// verified metadata, or both. Older servers send none (`Nostr`).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    #[default]
    Nostr,
    Dht,
    Both,
}

impl Origin {
    pub fn from_sources(nostr: bool, dht: bool) -> Origin {
        match (nostr, dht) {
            (true, true) => Origin::Both,
            (false, true) => Origin::Dht,
            _ => Origin::Nostr,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Origin::Nostr => "nostr",
            Origin::Dht => "dht",
            Origin::Both => "both",
        }
    }

    pub fn has_dht(&self) -> bool {
        matches!(self, Origin::Dht | Origin::Both)
    }

    /// The source values a document carries in the `origin` facet and filter: `nostr`,
    /// `dht`, or both of them.
    pub fn sources(&self) -> Vec<&'static str> {
        match self {
            Origin::Nostr => vec!["nostr"],
            Origin::Dht => vec!["dht"],
            Origin::Both => vec!["nostr", "dht"],
        }
    }
}

/// What the DHT crawler verified for an infohash (D50/D51): name and files come from the
/// info dictionary whose SHA-1 is the infohash, so no publisher stands behind them.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DhtInfo {
    /// First time the crawler saw the hash, and when its metadata was fetched (unix seconds).
    pub first_seen: i64,
    pub fetched_at: i64,
    /// `info.name` (the DHT title; a Nostr event may show another one).
    pub title: String,
    pub file_count: u32,
    pub total_size: u64,
    /// Classifier category (D69), independent of what a Nostr publisher filed it under.
    pub category: Option<Category>,
    /// Peers known when the metadata was fetched.
    pub peers_seen: u32,
    /// "sample" (BEP 51), "announce" or "get_peers" (passive capture).
    pub discovered_via: String,
    /// Hybrid torrents (BEP 52): the full v2 infohash, 64 hex.
    pub infohash_v2: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TorrentSummary {
    pub infohash: Hex20,
    pub event_id: Hex32,
    pub title: String,
    pub category: Category,
    pub total_size: Option<u64>,
    pub file_count: u32,
    pub created_at: i64,
    pub pubkey: Hex32,
    pub npub: String,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub dead: Option<bool>,
    pub trust: u8,
    pub pow_bits: u8,
    pub publisher_count: u32,
    pub source_url: Option<String>,
    pub rank: f32,
    pub pinned: bool,
    pub hidden: bool,
    /// Linked title (D40), only when the link is confident enough to show.
    #[serde(default)]
    pub media_title: Option<String>,
    #[serde(default)]
    pub media_year: Option<i32>,
    #[serde(default)]
    pub media_kind: Option<MediaKind>,
    /// The file name the search text matched when the title did not (D43); search hits only.
    #[serde(default)]
    pub matched_file: Option<String>,
    /// The media row behind `media_title` (D40): opens the title's release list (D44).
    #[serde(default)]
    pub media_id: Option<i64>,
    /// IMDb-style rating of the linked media (D44, sort by rating).
    #[serde(default)]
    pub media_rating: Option<f32>,
    /// Release attributes parsed from the name and files (D44); None from older servers.
    #[serde(default)]
    pub attrs: Option<ReleaseAttrs>,
    /// Nostr, DHT or both (D51). A DHT-only result has empty `event_id`, `pubkey` and `npub`,
    /// trust 0 and `publisher_count` 0; older servers send none (`Nostr`).
    #[serde(default)]
    pub origin: Origin,
    /// What the latest seed check found: max(tracker seeders, DHT peer estimate), None =
    /// never checked (D76). A DHT-only torrent without trackers has only the DHT estimate, so
    /// `seeders` alone reads as unknown. Older servers send none.
    #[serde(default)]
    pub best_peers: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EventRef {
    pub event_id: Hex32,
    pub pubkey: Hex32,
    pub npub: String,
    pub created_at: i64,
    pub title: String,
    pub trust: u8,
}

impl TorrentDetail {
    /// Comments of one answer at most: anybody can write any number of them.
    pub const COMMENTS_SHOWN: usize = 500;
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TorrentDetail {
    pub summary: TorrentSummary,
    pub description: String,
    pub files: Vec<TorrentFile>,
    pub trackers: Vec<String>,
    pub hashtags: Vec<String>,
    pub category_path: Vec<String>,
    pub external_ids: Vec<(String, String)>,
    pub magnet: String,
    pub liveness: Option<Liveness>,
    pub trust: TrustScore,
    pub events: Vec<EventRef>,
    /// The newest [`COMMENTS_SHOWN`](Self::COMMENTS_SHOWN) at most, oldest first.
    pub comments: Vec<Comment>,
    /// All comments of the torrent, those left out of `comments` included. Older servers send
    /// none, and every comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comments_total: Option<u64>,
    /// Identified film/series/anime (D40); None when unknown or below the display threshold.
    #[serde(default)]
    pub media: Option<MediaInfo>,
    /// The DHT crawler's verified metadata (D51); None when the DHT does not hold it.
    #[serde(default)]
    pub dht: Option<DhtInfo>,
    /// What a crawl worker's header probe read from the files themselves (D117,
    /// docs/PROBES.md); None when never probed. Older servers send none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeInfo>,
}

/// Header-probe results of a torrent (D117): real file types, console game ids and video /
/// audio quality, detected by content from a few blocks of each probed file.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeInfo {
    /// Version of the probe that wrote it (`PROBE_VERSION`).
    pub version: u16,
    pub probed_at: i64,
    /// `ok` (every target file read to the end) or `partial`.
    pub status: String,
    /// Every listed result was read from hash-checked pieces.
    pub verified: bool,
    /// Detected and added tracks are effective values: the user's track corrections (D128–D130,
    /// docs/PROBES.md §12) applied over the detection.
    pub files: Vec<ProbeFileInfo>,
    /// Corrections that no longer anchor to a track of the current probe (D128): kept, never
    /// applied to another track. Older servers send none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unplaced: Vec<ProbeUnplacedFix>,
}

/// One probed file, with its path from the server's own file list.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeFileInfo {
    /// Index in `TorrentDetail::files` of the same detail (the Nostr event's list when there
    /// is one, else the DHT row's).
    pub index: u32,
    /// The file's display index in the DHT row's list (`ProbeFile::i`): what a track
    /// correction names as `file` (D130). Servers older than D130 send none (0).
    pub dht_index: u32,
    pub path: String,
    pub size: u64,
    /// sniff label id (`video.mkv`, `game.ps5.pkg`, `exe.pe`, ...).
    pub label: String,
    /// The label's description from sniff's registry.
    pub description: String,
    /// 80..=100 (weaker detections are not stored).
    pub confidence: u8,
    /// The bytes the detection read were SHA-1 checked against the torrent's piece hashes.
    pub verified: bool,
    /// `extension_mismatch`, `suspicious_executable`, `incomplete`, `agreed`, `disagree`,
    /// `surprise_verified`, `surprise_changed`, `surprise_unverified`.
    pub flags: Vec<String>,
    pub game: Option<ProbeGame>,
    pub video: Option<ProbeVideo>,
}

/// One probed file as a worker uploads it and the server stores it (`probes.files`):
/// `i` is the display index in the info dict. Paths never travel: the server has them.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeFile {
    pub i: u32,
    pub size: u64,
    pub label: String,
    pub confidence: u8,
    pub verified: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game: Option<ProbeGame>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<ProbeVideo>,
}

/// Console package or image ids (sniff `GameInfo`, the fields worth keeping).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeGame {
    /// sniff platform, snake_case (`ps5`, `switch`, `wii`, ...).
    pub platform: String,
    /// `package`, `image`, `compressed_image`, `metadata`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Short format name (`PS5 FIH`, `NSP`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
    /// Key of the platform's game database (GameTDB id, Sony serial, Xbox title id).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

/// Video recon of a container (sniff `VideoInfo`, the fields worth keeping).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeVideo {
    /// `matroska`, `webm`, `mp4`, `mov`, `avi`, `mpegts`, `m2ts`, ...
    pub container: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub video: Vec<ProbeVideoTrack>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub audio: Vec<ProbeAudioTrack>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subs: Vec<ProbeSubTrack>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeVideoTrack {
    /// FFmpeg codec name (`hevc`, `h264`, `av1`, ...).
    pub codec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Frames per second × 1000.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps_milli: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u8>,
    /// `hdr10`, `hdr10_plus`, `hlg`, `dolby_vision`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hdr: Vec<String>,
    /// Dolby Vision profile (`5`, `7`, `8`, ...) from the configuration record, only with
    /// `dolby_vision` in `hdr` (D121). Workers older than D121 send none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dv_profile: Option<u8>,
    /// Dolby Vision base-layer compatibility id (profile 8: `1` HDR10, `2` SDR, `4` HLG),
    /// so the app can say "8.1" (D121).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dv_compat: Option<u8>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeAudioTrack {
    pub codec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<u8>,
    /// ISO 639-2 (bibliographic) lowercase, as Matroska writes it (`eng`, `fre`, `ger`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub atmos: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dts_x: bool,
    /// Track kinds (D123): values of [`PROBE_AUDIO_KINDS`], alphabetical, no duplicates.
    /// Probes older than D123 (version 1) have none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<String>,
    /// The track name as the file has it, cleaned and cut to [`PROBE_MAX_TRACK_NAME`] bytes
    /// (D123); shown by the app since D131 (VLC shows it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Detail only (D128): the 0-based position in the file's detected list (VLC's "Track
    /// pos+1"); None on a track the user added. Never in a worker report or `probes.files`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pos: Option<u16>,
    /// Detail only (D129): the user's correction applied to this track. Never in a worker
    /// report or `probes.files`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<ProbeTrackFix>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeSubTrack {
    pub codec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    /// Track kinds (D123): values of [`PROBE_SUB_KINDS`], alphabetical, no duplicates.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<String>,
    /// As [`ProbeAudioTrack::name`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// As [`ProbeAudioTrack::pos`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pos: Option<u16>,
    /// As [`ProbeAudioTrack::fix`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<ProbeTrackFix>,
}

/// The user's correction of one track (D128–D130, docs/PROBES.md §12), as the detail shows
/// it on the effective track.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeTrackFix {
    /// The correction's id (`DELETE …/probe/corrections/{id}` undoes it).
    pub id: i64,
    /// Which values it overrides, in the order `lang`, `kinds`, `name`; empty for a track
    /// checked against VLC ("matches VLC") or removed.
    pub fields: Vec<String>,
    /// "This track doesn't exist": kept in the list, left out of every tag.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
    /// A track the probe missed, added by the user (no codec).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub added: bool,
    /// The probe changed since the user checked this track: look again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub review: bool,
    /// The current detection of the track (what the overrides replace): on anchored tracks
    /// with `fields` or `removed`, and on checks only with `review`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected: Option<ProbeTrackDetected>,
    /// Unix time of the last edit.
    pub at: i64,
    /// The device that sent it (`android`, `api`).
    pub by: String,
}

/// What the probe detected for a corrected track.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeTrackDetected {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A correction that anchors to no track of the current probe (D128): the probe changed (a
/// re-probe lists other tracks: `changed`) or the file is no longer probed (`file`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeUnplacedFix {
    pub id: i64,
    /// `ProbeFileInfo::dht_index` of the file it was made on.
    pub file: u32,
    pub path: String,
    /// `audio` or `sub`.
    pub track: String,
    /// The detected position it was made on; None for an added track.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pos: Option<u16>,
    /// `changed` or `file`.
    pub reason: String,
    /// What the probe said of the track when the user corrected it (none for an added track).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub was: Option<ProbeUnplacedWas>,
    pub fields: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub at: i64,
}

/// The detection an unplaced correction was made on.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProbeUnplacedWas {
    pub codec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Subtitle track kinds a probe may store (D123, docs/PROBES.md "Track kinds").
pub const PROBE_SUB_KINDS: [&str; 9] = [
    "bilingual",
    "cc",
    "commentary",
    "description",
    "easy_reader",
    "forced",
    "honorifics",
    "sdh",
    "signs",
];
/// Audio track kinds a probe may store (D123).
pub const PROBE_AUDIO_KINDS: [&str; 9] = [
    "alternate",
    "commentary",
    "description",
    "dialogue",
    "dub",
    "karaoke",
    "music",
    "original",
    "voiceover",
];
/// Longest stored track name, bytes (D123).
pub const PROBE_MAX_TRACK_NAME: usize = 64;

/// What a `media` row describes (D40).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Movie,
    Series,
    Anime,
}

impl MediaKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MediaKind::Movie => "movie",
            MediaKind::Series => "series",
            MediaKind::Anime => "anime",
        }
    }
}

impl std::str::FromStr for MediaKind {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "movie" => Ok(MediaKind::Movie),
            "series" => Ok(MediaKind::Series),
            "anime" => Ok(MediaKind::Anime),
            _ => Err(Error::Invalid(format!("unknown media kind {s}"))),
        }
    }
}

/// A torrent's identified title, from the server's `media` + `torrent_media` rows (D40).
/// Enriched data is never republished to Nostr (IMDb/TMDB terms, metadata-enrichment.md §5).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MediaInfo {
    pub media_id: i64,
    pub kind: MediaKind,
    pub title: String,
    #[serde(default)]
    pub original_title: Option<String>,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub end_year: Option<i32>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub rating: Option<f32>,
    #[serde(default)]
    pub votes: Option<u32>,
    #[serde(default)]
    pub runtime_min: Option<i32>,
    /// Season/episode of this torrent (from its name or link), not of the title.
    #[serde(default)]
    pub season: Option<i32>,
    #[serde(default)]
    pub episode: Option<i32>,
    #[serde(default)]
    pub imdb: Option<String>,
    /// (Movie, id) = themoviedb.org/movie/id, (Series, id) = themoviedb.org/tv/id.
    #[serde(default)]
    pub tmdb: Option<(MediaKind, u32)>,
    #[serde(default)]
    pub mal: Option<u32>,
    #[serde(default)]
    pub anilist: Option<u32>,
    /// "itag" | "desc_link" | "offline_title" | "api_search" | "manual"
    pub method: String,
    pub confidence: f32,
    #[serde(default)]
    pub overview: Option<String>,
    /// Server-relative URL such as `/api/v1/media/{id}/poster`.
    #[serde(default)]
    pub poster: Option<String>,
    /// TMDB episode name when `season` and `episode` are known (D42, additive).
    #[serde(default)]
    pub episode_title: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PublisherStats {
    pub first_seen: Option<i64>,
    pub torrent_count: u64,
    pub has_profile: bool,
    pub has_relay_list: bool,
    /// Max kind-2003 events in any rolling 1 h window.
    pub max_per_hour: u32,
    /// Any of the publisher's torrents carries a proxy tag (NIP-48 bridge).
    pub is_bridge: bool,
    /// Comments by root/D1 members on this publisher's torrents (filled by the trust engine
    /// through `Store::comment_authors_on`; stores may leave 0).
    pub wot_comments: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct StoreStats {
    pub torrents: u64,
    pub events: u64,
    pub publishers: u64,
    pub comments: u64,
    pub relays: u64,
    pub unsynced: u64,
    pub db_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DownloadInfo {
    pub id: u64,
    pub name: String,
    pub infohash: Hex20,
    /// "initializing" | "live" | "paused" | "error" | "finished"
    pub state: String,
    pub progress: f32,
    pub downloaded: u64,
    pub total: u64,
    pub down_bps: u64,
    pub up_bps: u64,
    pub peers: u32,
    pub error: Option<String>,
    pub output_dir: String,
}

/// Lowercase 64-hex check.
pub fn is_hex32(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// hex pubkey -> npub (bech32). Returns the hex unchanged if it is invalid.
pub fn npub(hex_pubkey: &str) -> String {
    use nostr::nips::nip19::ToBech32;
    nostr::prelude::PublicKey::from_hex(hex_pubkey)
        .ok()
        .and_then(|pk| pk.to_bech32().ok())
        .unwrap_or_else(|| hex_pubkey.to_string())
}

/// hex | npub | nprofile | `nostr:` URI -> lowercase hex pubkey.
pub fn parse_pubkey(input: &str) -> Result<Hex32> {
    nostr::prelude::PublicKey::parse(input.trim())
        .map(|pk| pk.to_hex())
        .map_err(|e| Error::Invalid(format!("pubkey: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D128–D130: the correction fields are additive. A detail from an older server (none of
    /// them) parses; a track without a correction writes none of them, so worker reports and
    /// `probes.files` keep their exact JSON.
    #[test]
    fn probe_track_fix_fields_skip_when_absent() {
        let old = r#"{"version":2,"probed_at":1,"status":"ok","verified":true,
            "files":[{"index":0,"path":"a.mkv","size":1,"label":"video.mkv","description":"",
            "confidence":97,"verified":true,"flags":[],"video":{"container":"matroska",
            "audio":[{"codec":"ac3","lang":"eng"}],"subs":[{"codec":"subrip","lang":"fre"}]}}]}"#;
        let p: ProbeInfo = serde_json::from_str(old).unwrap();
        assert!(p.unplaced.is_empty());
        assert_eq!(p.files[0].dht_index, 0);
        let v = p.files[0].video.as_ref().unwrap();
        assert_eq!((v.audio[0].pos, &v.audio[0].fix), (None, &None));
        assert_eq!((v.subs[0].pos, &v.subs[0].fix), (None, &None));
        // Nothing new is written for a plain track or an info without unplaced corrections.
        let a = serde_json::to_value(&v.audio[0]).unwrap();
        assert_eq!(a, serde_json::json!({"codec": "ac3", "lang": "eng"}));
        let s = serde_json::to_value(&v.subs[0]).unwrap();
        assert_eq!(s, serde_json::json!({"codec": "subrip", "lang": "fre"}));
        let info = serde_json::to_value(&p).unwrap();
        assert!(info.get("unplaced").is_none());
        assert_eq!(info["files"][0]["dht_index"], 0, "dht_index is always sent");
        // A check: `fields` and `at` / `by` always sent, the false flags and None skipped.
        let fixed = ProbeSubTrack {
            codec: "subrip".into(),
            pos: Some(1),
            fix: Some(ProbeTrackFix {
                id: 7,
                at: 5,
                by: "android".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&fixed).unwrap(),
            serde_json::json!({"codec": "subrip", "pos": 1,
                "fix": {"id": 7, "fields": [], "at": 5, "by": "android"}})
        );
        let back: ProbeSubTrack =
            serde_json::from_value(serde_json::to_value(&fixed).unwrap()).unwrap();
        assert_eq!(back, fixed);
        let u = ProbeUnplacedFix {
            id: 9,
            track: "sub".into(),
            reason: "file".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&u).unwrap(),
            serde_json::json!({"id": 9, "file": 0, "path": "", "track": "sub", "reason": "file",
                "fields": [], "at": 0})
        );
    }
}
