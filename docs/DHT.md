# DHT crawler (ARCHITECTURE.md D49–D75, D93, D95, D106, D108, D156–D161, D172–D174)

The native Mainline DHT crawler: it finds infohashes in the BitTorrent DHT, asks peers for each
torrent's info dict (name and file list), checks it against the hash, screens and classifies it.

**The crawler runs in `magnetar-server worker` only** (D156, docs/WORKERS.md). `serve` never
crawls; `MAGNETAR_DHT` on `serve` only logs a warning. A worker talks to the server over HTTPS: the
server decides which hashes are worth a fetch, and checks, classifies, screens and stores what
comes back.

**No crawl starts without a line profile** (D161): `MAGNETAR_LINE` must be `home`, `shared` or
`direct`. A crawl costs the router one table entry per address it talks to, and small routers fail
when that table is full. Read docs/WORKERS.md "What sends traffic" before you turn it on.

Sections 1–12 describe how it works now. **Sections 13–20 are the record of how the crawler was
built and measured in October 2026.** Those runs used the older database schema and the crawler
inside the server, which D156 removed; table, file and command names there are of that time.

Research behind it: [research/dht-crawling.md](research/dht-crawling.md),
[research/bitmagnet.md](research/bitmagnet.md), [research/bittorrent.md](research/bittorrent.md),
[research/rust-crates.md](research/rust-crates.md). bitmagnet (Go) is a reference for ideas only:
**no code is ported or translated**, and its BEP 9 fetcher is magnetico (AGPL-3.0) derived. Every
protocol rule below was checked against the BEP texts of 2026-10-26 (BEP 3, 5, 9, 10, 20, 27, 32,
42, 43, 51, 52).

## 0. Owner's decisions

| Decision | Where |
|---|---|
| DHT results are mixed **equally** with Nostr results; trust filters do not hide them | §5 (D51) |
| Adult content is **tagged and hidden by default**; the user can show it | §6 (D52) |
| A **hard blocklist** for illegal content (CSAM) always applies and cannot be turned off; such torrents are dropped and their names never stored | §7 (D53) |
| No limit on the disk space of stored torrents. The table of hashes that did not become a torrent has one | §3.7 (D173) |
| Crawling is the workers' job; the main server is the index | D156 |
| Rust only; licences MIT/Apache/BSD/ISC/Zlib/MPL, no GPL/AGPL | §3.1, §9 |

## 1. The path of a hash

```
worker:  sample / announce / get_peers ─► seen filter ─► batch (≤ 1000 hashes, 1 s) ──► POST dht/triage
server:  blocked? torrent known? dht_seen not due? ─► the rest: queued for this worker, 1 h
worker:  fetch queue ─► peers (source node, announcer, lookup) ─► info dict ─► hash check
         ─► classify ─► blocklist ─► POST dht/results   (blocked: the hash only)
server:  hash check ─► classify ─► blocklist ─► torrents + torrent_files, or a status in dht_seen
```

Before a worker sends or connects anywhere it asks its line budget (`core::linebudget`, D161): a
unit of work that does not fit does not start, and nothing loses a try over that.

## 2. Data model

docs/SCHEMA.md has every table. What the crawler touches:

| Table | Holds |
|---|---|
| `dht_seen` | hashes triaged and not stored: status, attempts, due time, the worker that holds it, country and network of the node that named it (never an address) |
| `torrents` | one row per infohash, whatever the source. A verified info dict fills `title`, `category`, sizes, `fetched_at`, `peers_seen`, `discovered_via`, `supplied_by`. A torrent only known from Nostr has these empty until a dict comes |
| `torrent_files` | file lists; variant 0 is the one of the info dict, at most 5,000 files |
| `listings` | what Nostr publishers say about a torrent. The DHT writes nothing here |
| `liveness` | the seed-check state, written with the torrent (source `discovery`, §10) |
| `blocked_infohashes` | hashes of blocked torrents, never a name |

`dht_seen.status`:

| Status | Meaning | Tried again |
|---|---|---|
| 0 | queued for a worker | when its hour is over |
| 2 | failed, or not tried | see §3.7 |
| 3 | `invalid`: the bytes match the hash and are no usable dict, or the database refused it (`store_error`) | no |
| 4 | private (reported only by workers older than D119) | no |
| 5 | v2 only: no v1 infohash to store it under | no |
| 6 | larger than `MAGNETAR_DHT_METADATA_MAX` | no |
| 8 | alias: a hybrid torrent seen under its truncated v2 hash and stored under its v1 hash | no |

"No" holds as long as the row exists (§3.7 says when rows go).

Nothing from the DHT is given to Nostr: `events`, `/relay` and NIP-77 never see it.

**The writer** is `db::persist`: at most 500 results per transaction, a few statements for all of
them (D172). Hashing, parsing, classifying and screening happen before the transaction. A dict the
database refuses for its values costs only itself: the batch is written again dict by dict, and the
refused one is closed as `store_error` (D110). Only the worker that holds a hash may report on it; a
late report changes nothing. A dict and a block of the same hash at the same moment cannot miss each
other (D174).

## 3. The crawler (`core::dht`, feature `dht-crawl`)

### 3.1 Modules

Our own KRPC node on the lenient bencode of `core::liveness::bencode`. The crates of the time could
not do it: `librqbit-dht` 9 and `mainline` 8 have a closed list of requests, cannot send
`sample_infohashes` and do not report incoming queries.

| File | What |
|---|---|
| `core/src/dht/krpc.rs` | encode and decode: ping, find_node, get_peers, announce_peer, sample_infohashes; BEP 42 `ip`, BEP 43 `ro` |
| `id.rs` | BEP 42 node ids (CRC32C in-house) |
| `engine.rs` | one shard per virtual node: socket, receive task, routing table, transaction map; the sampler |
| `routing.rs`, `pool.rs` | BEP 5 buckets; the crawl pool of nodes to sample |
| `source.rs`, `lookup.rs` | peers from the node that named a hash; the iterative `get_peers` |
| `limiter.rs`, `budget.rs` | global pacer, per-address limit, brake; the split between sampling and lookups |
| `peerstore.rs`, `addr.rs` | peers announced to us; which addresses we talk to |
| `core/src/metainfo/` | BEP 3/10/9 messages, the fetcher, the info dict parser |
| `core/src/linebudget.rs`, `netledger.rs` | the line's limits, and the count of what was sent (D158, D161) |
| `core/src/classify/`, `core/src/blocklist/` | category and adult tag; the blocklist |
| `server/src/worker/crawl.rs` | the pipeline of §1 on a worker |
| `server/src/dht/` | options, seen filter, fetch queue, health probe, UPnP, screen, anime rule |
| `server/src/db/{triage,persist,torrents}.rs` | the server's side |

### 3.2 Modes (D49)

`MAGNETAR_DHT` = `off` | `polite` | `aggressive`, read by a worker. The program's default is `off`,
`docker/compose.worker.yml` sets `polite`; both still need `MAGNETAR_LINE`. Crawling makes the
host's address visible in swarms.

| | polite | aggressive |
|---|---|---|
| Discovery | BEP 51 sampling | sampling **and** what other nodes ask and announce to us |
| Answers queries | no: every query says read-only (`ro=1`, BEP 43) and incoming ones are ignored | yes: a full BEP 5 node with a BEP 51 responder |
| Virtual nodes | 1 | 4 (`MAGNETAR_DHT_NODES`, 1–32) |
| UDP ports | one, chosen by the system | `MAGNETAR_DHT_PORT` and up (6891–6894) |

Both follow every rule of §3.4. "Aggressive" means more nodes and listening, not protocol abuse. An
open port brings in queries that cost the router too, and only our answers can be refused.

Rates come from the line profile, unless the setting itself is given:

| | `home` | `shared` | `direct` |
|---|---|---|---|
| different addresses in 300 s (`MAGNETAR_LINE_DESTS`) | 1,024 | 4,096 | no limit |
| router entries at once, estimated (`MAGNETAR_LINE_ENTRIES`) | 4,096 | 4,096 | no limit |
| DHT queries per second (`MAGNETAR_DHT_QPS`) | 10 | 40 | 200 aggressive, 50 polite |
| new TCP connections per second (`MAGNETAR_DHT_TCP_RATE`) | 3 | 12 | half the query rate, 5–150 |
| TCP connections open (`MAGNETAR_DHT_TCP_MAX`) | 50 | 200 | 350 |
| info dicts fetched at once (`MAGNETAR_DHT_FETCH_CONCURRENCY`) | 8 | 32 | 64 aggressive, 16 polite |

The figures of `home` and `shared` ran clean on one line each (docs/BASELINE.md), but `shared` was paused 28 % of the time and
averaged 11 queries/s there. On the home line `shared` ran for 2 hours without a pause, at 14 queries/s: the address limit set the
pace. Other routers are **UNVERIFIED**.

### 3.3 Node ids and virtual nodes (D54)

- **BEP 42**: the first 21 bits of an id come from
  `crc32c((ip & 0x030f3fff) | (r << 29))`, the last byte's low 3 bits are `r` (0–7). For IPv4 the CRC
  runs over 4 big-endian bytes: the BEP's text says 8, its reference code and all five test vectors
  say 4. There are 8 valid prefixes per IPv4 address. Nodes beyond the 8th reuse them: more sockets,
  no new part of the keyspace.
- The external address comes from UPnP when it is on, else from a vote over the BEP 42 `ip` field of
  answers: at least 8 agreeing nodes from 4 different /16 networks, and more than the known address
  has in the same 10 minutes (D63). Ids change only with the address. Until it is known the node uses
  a random id and `ro=1`.
- Ids, address, ports and up to 1,000 good contacts are kept in `dht.json` in the worker's state
  directory, saved every 10 min and at a clean stop.
- **One honest name on every protocol, never another client's** (D115,
  `crates/core/src/identity.rs`), so that any node, peer, tracker or relay can recognise the crawler
  and block it. All from the crate version, for example for 0.4.0:
  - KRPC `v` = `MG` + major + `minor << 4 | patch` (`MG 00 40`), also on seed-check walks;
  - BEP 20 peer id `-MG0400-` + 12 random bytes;
  - BEP 10 handshake `v` = `Magnetar 0.4.0`;
  - HTTP and relay WebSocket: User-Agent
    `magnetar/0.4.0 (+https://github.com/awake-devel/magnetar)`.

### 3.4 Politeness and protocol rules (D54, D55)

1. **The BEP 51 `interval` is kept** (clamped to 300–21,600 s). Asking sooner gains nothing:
   libtorrent repeats its cached sample until the interval is over. More hashes come from sampling
   more nodes.
2. A node that answers without `samples`, or with error 204, stays in the pool for routing and is
   asked again after 24 h.
3. At most **1 query per second to one address**, over all virtual nodes (burst 2). libtorrent bans
   an address above 5 packets/s for 5 min.
4. **One pacer for the whole process** (D106, D109): sampling, lookups, pings, refreshes and the
   seed checks' walks and tracker contacts share `MAGNETAR_DHT_QPS`. It is a queue: a query that is
   dropped gives its turn to the next. With the crawl on, seed-check walks also keep to
   `MAGNETAR_LIVENESS_DHT_QPS` inside it. Our answers to others: 300/s, 5/s per address.
5. **Brakes.**
   - Answers: above 50 q/s, when the share of answered queries over 60 s falls below half its
     10-minute mean, the rate is halved for 5 min.
   - Router health (D66, D109, `MAGNETAR_DHT_PROBE`): every 2 s one TCP connection to each target.
     The fastest answer is the sample; it failed only when all failed. The line counts as saturated
     when 3 of the last 6 samples failed, or their median is above
     `max(3 × baseline, baseline + 40 ms)`. Each time the brake goes up one level (at most every
     12 s, up to 3) and queries, walks and TCP attempts run at 1/2^level of their rate. It comes down
     one level after 5 calm minutes, then one per minute.
   - Full stop (D158): no new work while this machine's connection table is over
     `MAGNETAR_CONNTRACK_CEILING`, or while DNS queries (`MAGNETAR_DNS_PROBE`) get lost clearly more
     often than in calm times. docs/WORKERS.md has the details.
6. Answers are matched on transaction id **and** source address.
7. No forged ids, no invented `values` or `nodes`, and **no `announce_peer`**: we share nothing.
8. Tokens are `sha1(secret ‖ ip)`, 8 bytes; the secret changes every 5 min and the previous one still
   counts.
9. A query with `ro=1` is answered, but its sender does not enter a routing table.
10. Node farms: at most 2 pool entries per address. Ids that share 64 bits or more with a target, and
    addresses that answer on 3 ports in one walk, are not walked through.

### 3.5 Routing table, pool and sampler

- **Routing table** per virtual node: K = 8, good for 15 min after an answer, bad after 2 failures,
  buckets refreshed after 15 min. The start uses the public bootstrap routers and the saved contacts.
- **Crawl pool**: nodes learnt from answers and incoming queries, with the next time they may be
  sampled and how they answered so far. `MAGNETAR_DHT_POOL`, on a worker 200,000 unless set. A node
  silent 3 times in a row is dropped; one that never answered 2 queries is dropped and remembered as
  dead, so that answers naming it do not bring it back (D95).
- **Sampler**: the node that has been due longest gets `sample_infohashes` with a random target; its
  answer holds at most 20 hashes and more nodes. With nobody due, a pool node not asked in the last
  10 s is asked for more nodes. The sampler chooses its query before it takes a turn (D108).
- **Sampling pauses** (D62, D157, D160) while half the fetch queue or 10,000 hashes wait for peers,
  while 4,000 hashes wait for triage, for 60 s after the server refused hashes over its hourly limit,
  and while the server does not answer. `MAGNETAR_DHT_SAMPLE_PRIORITY` can reserve a share of the
  rate for sampling; 0 is the default, and more gained nothing in §20.

### 3.6 What others send us (aggressive only)

- `announce_peer` with a valid token: the sender **has** the torrent. The hash goes to triage with
  that peer, before all others. An announce passes the seen filter: it moves a queued hash up, hands
  the peer to a collection under way, or goes to triage again, which brings a failed hash back 10
  minutes after it was last queued (D93). The peer is kept for 45 min (100,000 at most) and given
  honestly to those who ask.
- `get_peers`: the hash goes to triage. We answer with our closest nodes and a token, and with peers
  only from that store.
- `sample_infohashes`: at most 20 random hashes of the store, interval 3,600 s.

### 3.7 Triage and the fetch queue (D55, D113, D157, D160)

- **Seen filter**: two Bloom generations, on a worker 4 MiB each, changed every 6 h. A false
  positive only skips one sighting. A hash that found no room in the backlog is not marked.
- **Triage** (`db::triage`), one statement per batch, on the server:

| The hash is | Then |
|---|---|
| in `blocked_infohashes` | dropped |
| in `torrents` | dropped, unless `MAGNETAR_DHT_FETCH_KNOWN=true` (then also fetched for its file list) |
| in `dht_seen`, not due | dropped. An announce brings a failed one back 10 min after it was last queued |
| held by another worker | dropped until 1 h after it was due: that worker is gone then |
| new, or due again | queued for this worker for 1 h, and sent back to it |

- **Hourly limit**: a worker may add `MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR` (100,000) new hashes an
  hour. Collecting by source finds up to one hash per query, so allow at least 3,600 × the query rate.
- **A slow or absent server loses nothing**: a batch is sent again until it is answered (1 s, doubling
  to 30 s), a refused one in halves; at most 50,000 hashes wait.
- **Finding peers**, `MAGNETAR_DHT_COLLECT`:
  - `source` (default, D160): a node that names 20 hashes stores peers for exactly those. The queue
    keeps the hashes of each node together (at most 40), and one task asks that node for one after
    the other, 1 per second, from the same socket: one entry in the router. After two queries in a
    row without an answer, or 60 s in all, the node is left. What it could not serve, or served with
    peers that all failed, waits for an iterative lookup (about 21 more addresses each) in a lane of
    at most 2,000, newest first. Lookups get `MAGNETAR_DHT_LOOKUP_SHARE` (0.1) of the query rate.
    What falls out of that lane goes back as `not_tried`. As many nodes are asked at once as there
    are queries per second (16–4,096).
  - `lookup`: one query to the source node, then a lookup for nearly every hash. The older method,
    kept to compare.
  - `MAGNETAR_DHT_PEER_LOOKUPS`: lookups at once; with `lookup`, all collections (0.4 per query/s in
    aggressive mode, 8–4,096; 8 in polite mode).
  - An announced hash is fetched from its announcer in both.
- **A lookup** asks at most 4 nodes at a time, from the closest nodes of pool and routing tables, and
  ends after 10 s, when the 8 closest have answered, or with `MAGNETAR_DHT_PEERS_PER_HASH` (24) peers.
- **After a failure**:

| Result | Next time |
|---|---|
| failed (`no_peers`, `connect`, `timeout`, …) | after 1 h, 6 h, 24 h; never after the 4th |
| `not_tried`: no packet was sent (no turn in 10 min, no room in the line's budget, only peers known to be silent) | in 1 h; costs none of the four attempts |
| no blocklist loaded on the server (`unscreened`) | in 6 h |

  Nothing takes due hashes up on a timer. They come back when a worker hears of them again.
- **Size of `dht_seen`** (D173): the job `dht_seen.prune` removes final results 90 days after the
  hash was last queued, and queued or failed ones 7 days after they were due. Above
  `MAGNETAR_DHT_SEEN_MAX_ROWS` (20,000,000, about 3.6 GB) the ones due longest go sooner, none before
  an hour. It runs every 6 h, every hour while the table is too large. A forgotten hash is new when it
  is seen again.

### 3.8 Hostile input and memory bounds

Every byte from the network is the attacker's. Each rule has a test; every decoder has one with
arbitrary bytes.

- **No panic on wire data.** Compact nodes in multiples of 26 bytes, peers 6, samples 20, ids 20,
  transaction ids 1–8, ports above 0; anything else drops the message. At most 20 samples, 16 nodes
  and 50 peers of one answer are used. Datagrams above 2 KiB are dropped.
- **No traffic to private addresses**: a hostile node can name `127.0.0.1:5432` or the router's page
  as a peer. Before any packet or connection the address must pass `netaddr::is_public` (D112), which
  also refuses our own external address. Seed checks, untrusted relays and probes use the same rule.
- **Reflection**: our answers are at most a few hundred bytes larger than the query, and capped.
- **Every map has a limit**: open transactions, limiter buckets (65,536 addresses), address votes
  (64), peer store, pool, triage backlog, fetch queue (20,000 on a worker).
- **Seen-filter keys** are SipHash with random keys, so nobody can shadow a real hash (D63).
- **Info dicts** (D67, D110): values are counted before anything is decoded; more than
  `metadata_max / 8` is `too_complex`. A decode reserves 3 × the size + 112 B per value + a bound on
  the strings it may build, from a budget of its own; 4 run at once. A v2 file tree joins each leaf's
  whole directory prefix, so its output is bounded too: `min(3 × metadata_max, 8 × size + 1 MiB)`.
  Displayed names are cut at 1 KiB; the blocklist sees the full strings.

## 4. Metadata fetch (D56, D64, D66, D159)

Our own BEP 3 + BEP 10 + BEP 9 over TCP, written from the BEPs.

1. **Peers**: at most `MAGNETAR_DHT_PEERS_PER_HASH` (24) per hash, 4 at once, 30 s per hash from its
   first connection attempt. The announcer goes first, then peers that answered another hash lately,
   then those that most nodes named.
2. **Handshake** (BEP 3) with the BEP 10 bit. A peer that echoes another infohash or lacks the bit is
   left, and gets nothing more from us.
3. **Extended handshake**: we need `ut_metadata` and a `metadata_size` between 1 and
   `MAGNETAR_DHT_METADATA_MAX` (16 MiB; BEP 9 sets no limit). Other messages are read and ignored,
   within 4 MiB per peer.
4. **Pieces** of 16 KiB, all requested at once. A `reject` or a wrong size fails the peer. A peer's
   own metadata request is answered with `reject`.
5. **Check on the raw bytes**: `sha1(bytes) == infohash` is a v1 or hybrid torrent. Else
   `sha256(bytes)[..20] == infohash` means the DHT carried a truncated v2 hash: a hybrid is stored
   under its v1 hash and the hash seen is kept as an alias; a v2-only torrent has no v1 hash and is
   not stored. Anything else fails the peer.
6. **Info dict**: name from `name.utf-8`, else `name`; files from `files`, `length` or the v2 tree;
   padding files are dropped from the display, not from the blocklist's input. An empty name, a size
   of 0, or **duplicate keys** at any level make it `invalid`: clients differ in which of two equal
   keys they show, so a creator could hide the real name behind a harmless one. Private torrents
   (BEP 27) are stored like others since D119; their magnet has no tracker.
7. **Bounds**: connect 3 s, both handshakes 5 s, one peer 10 s; 256 MiB of dicts in flight; the TCP
   rate and number of open connections of §3.2.

**Pace** (D159): one attempt stands at the head of a queue and waits for its turn; nothing is booked
ahead. A hash gets one attempt until its first SYN has left, and hashes under way go before new ones,
so a low rate serves few hashes fully instead of many hardly. An address that did not answer is not
dialled again for 30 min. Connections end with a reset, so that a router can forget them at once
(**UNVERIFIED** that consumer routers do).

**Peers that only pretend** (D93): a peer that accepts the handshake for any hash and then never sends
its extended handshake gets a strike; 3 strikes and it is skipped for 1 h.

We never accept a TCP connection: we never announce, so no peer has a reason to connect. uTP is not
implemented; the share of uTP-only peers is **UNVERIFIED**.

**Header probes** (D117, docs/PROBES.md) take over the connection after the dict, on workers with
`MAGNETAR_PROBE=true` only. Their handshake also sets the BEP 6 bit and sends `INTERESTED`. With
probes off the bytes on the wire are those described above.

## 5. How DHT results are shown (D51, D73)

**A torrent with an info dict always passes `min_trust`.** Trust scores a publisher's claims. A dict
has no publisher: its name and file list belong to the infohash by SHA-1 and cannot be forged for it,
and a peer of the swarm just served it. A misleading name chosen by the torrent's creator is still
possible, as in every DHT index; that is for the classifier and the blocklist.

- The displayed title is that of the best listing of a publisher that is not blocked, else that of
  the dict. Blocking a publisher hides its listings, not a torrent that also exists on the DHT.
- `TorrentSummary.origin` is `nostr`, `dht` or `both`. A DHT-only result has an empty publisher and
  trust 0. The source filter (`origins`) is a choice, never a default.
- **The empty search** (D76) lists a DHT-only torrent once it is known to have peers. A freshly
  fetched one counts with the peers known at that moment (D179), so it appears at once. A text search
  or the DHT filter returns every DHT result.
- `TorrentDetail.dht` has the first sighting, the fetch time, peers seen and the v2 hash. The magnet
  gets the default trackers.
- `/health` never lists the feature `dht`: it means a crawler inside the server (D156).

## 6. Classification and adult tag (D52, D69, D196)

`core::classify` is pure and logs nothing. `CLASSIFIER_VERSION` is 3.

1. **Category from the files**: the class with more than half of the bytes among video, audio, book,
   application, picture; else `other`.
2. **Refinements**: `game` from known repack and scene marks or installer sets; `anime` from the
   fansub shape `[Group] Title - 05`, checked with anitomy-ng on the server.
3. **Adult** (`porn`): words, studios and sites from `crates/core/src/classify/adult.txt`, and release
   codes. A code with a known studio label (`labels.txt` beside it) is a strong signal; a code with an
   unknown label is one weak word, and two different weak signals are needed (`AZ-104` alone is none).
   Picture heights such as `1080p` are never codes.
4. **Adult by the form of the name**, for videos only and whatever the label:
   - the code is the whole name once site tags, extension and part or quality marks are off:
     `[site.com]ABCD-123-C.mp4`;
   - the code comes first, and Chinese, Japanese or Korean text follows or the number has four or five
     digits; not when the rest reads like a film (`ABCD-1234 (1971)`, a year and `BluRay`);
   - the name starts with `site.tld@`;
   - three digits stand before the label (`123ABCD-456`), or a date code before its site
     (`010120-001-carib`);
   - a code with three digits stands alone in brackets: `Some Name [ABCD-123]`.

   Exams (`AZ-104`), disc serials, camera files (`GOPR-0123`) and ordinary words (`Area-088`) are left out.

A new version is applied by the walk `reclassify` (table `jobs`): it goes over all dicts, classifies
and screens them again and writes only what differs. It sees at most the 5,000 stored files.

**Adult content is hidden by default, whatever the source**: unless `include_adult` is set or the
category `porn` is chosen, a torrent is left out when its shown category is `porn` **or** its dict was
classified `porn`. A publisher who files it under `video` cannot un-hide it.

The adult rule of version 3 was measured on 2,109,595 torrents, with 1,280 names judged by eye (D196, 95 %
intervals). "Before" is version 3 with known labels only, never released:

| | version 2 | before | version 3 |
|---|---:|---:|---:|
| called adult | 415,744 | 351,400 | 432,650 |
| adult, shown as normal, found by another of the three | 21,900 ± 400 | 82,500 ± 1,000 | 2,100 ± 300 |
| adult, shown as normal, missed by all three | 300,000 ± 61,000 | the same | the same |
| normal, but hidden, beyond what all three hide | 2,400 ± 600 | 0 | about 100, at most 700 |
| normal, but hidden by all three | 1,800, at most 10,000 | the same | the same |

So about four in ten adult torrents are still shown: comics, pictures and games, and videos whose names hold only a
performer or words the list does not know. Ordinary videos of a site that writes `site.tld@Title`, and swimsuit videos named
by a bare code, are hidden. The other categories were measured once, with version 2 (§15): 83 % right.

## 7. Hard blocklist for illegal content (D53, D68, D71, D229)

**Binding rule: no person, program or code path may view, print, log, sample, export or "verify" the
names, files or descriptions of anything the blocklist matches.** Not to look for false positives, not
in tests, not in reviews, not in live runs. Matches are counted by rule only. False positives are
accepted: a blocked torrent stays blocked.

### 7.1 Where it applies

- **On the worker**, after the hash check and before upload: a blocked torrent goes up as a hash only.
  The server records it with origin `worker`, which stops further fetches but does not hide a Nostr
  torrent, so a stolen token cannot hide what others published (D113).
- **On the server**, for every dict it stores, before any statement that carries a name: origin `dht`.
  What was stored from the DHT for that hash goes.
- **Nostr**: an event whose title, file names, description or hashtags match, or whose infohash is
  blocked, is refused (`blocked: content policy`). Its id is remembered in `blocked_events`, so that a
  sync does not fetch it again.
- **Re-classification** (§6) screens every stored dict again: origin `sweep`. It also starts when only the
  version of the blocklist changed (D229). The import from an older
  database (docs/SCHEMA.md "Old databases") screens every torrent too.
- **Not built**: a new version of the blocklist starts no pass over stored Nostr events (docs/ROADMAP.md).
- Nothing turns it off. `MAGNETAR_BLOCKLIST_FILE` can only **add** terms. If the built-in list or that
  file does not load, the program does not start.
- Nothing before the decision logs a name: not the fetcher, the parser, the classifier or the release
  parser (`it::workers::ingest_blocklist_classifies_and_never_logs_names`).

Deleting is not erasing: old text stays in dead Postgres rows until vacuum, in old index segments until
they are merged, and in backups.

### 7.2 Matching

Input: **every** name and path in the dict, also those that are not displayed. Text is normalised
(NFKC, invisible and combining characters removed, lower case, accents folded, everything else but
letters and digits a space), also in a variant with common digit and look-alike substitutions undone,
and with runs of single characters joined (`z.o.r.b` → `zorb`). Words and groups of 2–3 words are
hashed (`sha256("magnetar-blocklist-v1:" + words)`) and looked up; Chinese and Japanese runs as groups
of 2–4 characters.

- **hard** terms block on their own;
- **context** terms block only an adult torrent (its category, or any adult signal of the classifier,
  the loose code shapes included);
- an explicit age below 18 (`12 yo`) blocks any torrent; ordinary age words need an adult one, and so do
  the marks of East Asian titles (D229).

**Being adult is never a reason to block.** The marks of East Asian titles, read in the title and in every
path:

| Mark | Not read, because it can be something else in an adult name |
|---|---|
| `U-15`, `U15` | `U 15`, `U.15` (a part number); other numbers (`U-12`: a code) |
| 1 to 17 with `岁`, `歲`, `歳` or `살`: `15歳`, `15 歳` | a difference or a limit (`15歳年下`, `大15岁`, `15歳以上`, `見た目 -10歳`); a number that is part of a larger one (`18.5歳`, `25、6歳`) |
| the same with `才` | `才` before a Chinese word in a text without kana: there it means "only then" |
| 10 to 17 in Chinese numerals: `十五岁` | `三岁` (also in nicknames of adults); `二十五岁`, `数十岁`, `十五六岁` |
| school years `小学6年生`, `中学二年级`, `小6生`, `中2生` | `小3`, `中2` alone (`中` is also the middle part), `中2生` before another word |

An age from 18 up never matches. It does not cancel a mark beside it either: "18+" stands on every adult
site. A youth team's `U-15` passes, as nothing in it is adult.

The list is `crates/core/src/blocklist/terms.v1`: version 2, 53 hard and 27 context hashes, made by
`scripts/blocklist-hash.sh` from a plain list that is **not** in the repository. Limits: words glued
together are missed; context terms depend on the classifier; recall is **UNVERIFIED** and will stay so,
by the rule above.

## 8. Configuration

docs/CONFIG.md lists every setting with its default. Read by the worker for the crawl:
`MAGNETAR_LINE`, `MAGNETAR_LINE_DESTS`, `MAGNETAR_LINE_ENTRIES`; `MAGNETAR_DHT` and
`MAGNETAR_DHT_DISCOVER`, `_PORT`, `_NODES`, `_QPS`, `_POOL`, `_COLLECT`, `_LOOKUP_SHARE`,
`_PEER_LOOKUPS`, `_LOOKUP_TIMEOUT_MS`, `_PEERS_PER_HASH`, `_SAMPLE_PRIORITY`, `_FETCH_CONCURRENCY`,
`_METADATA_MAX`, `_TCP_RATE`, `_TCP_MAX`, `_PROBE`, `_UPNP`, `_UPNP_GATEWAY`, `_UPNP_LOCAL_IP`.
Read by the server for what workers send: `MAGNETAR_DHT_FETCH_KNOWN`, `MAGNETAR_DHT_SEEN_MAX_ROWS`,
`MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR`. Read by both: `MAGNETAR_BLOCKLIST_FILE`,
`MAGNETAR_DHT_METADATA_MAX`, `MAGNETAR_DHT_PROBE`.

`magnetar-server worker --seconds N` crawls for a bounded time and prints a JSON report at the end
(docs/WORKERS.md).

## 9. UPnP and ports (D57, D72)

- **Off on a worker unless `MAGNETAR_DHT_UPNP=true` is set**, and only in aggressive mode. It maps UDP
  ports only; there is no TCP port.
- Crate `igd-next` (MIT). Discovery asks the gateway directly (`MAGNETAR_DHT_UPNP_GATEWAY`, else the
  default gateway), then by multicast: some routers answer only the first.
- One mapping per virtual node, external port = internal port, description `magnetar-dht`, lease 3,600 s
  renewed every 30 min (a permanent one when the router accepts nothing else). A clean stop removes
  them within 2 s. A port that belongs to another machine is left alone.
- **In Docker** the container sees only its bridge: set `MAGNETAR_DHT_UPNP_GATEWAY` to the router and
  `MAGNETAR_DHT_UPNP_LOCAL_IP` to the host's address. `docker/compose.worker.yml` publishes the UDP
  ports (`MAGNETAR_DHT_PUBLISH`).
- Tested against a fake gateway only; a real router is **UNVERIFIED**.

## 10. Numbers and seed checks

- Each worker's crawler is in `workers[].dht` of `/api/v1/stats` and in `/api/v1/stats/sources`. `dht`
  of `/api/v1/stats` and `/api/v1/stats/health` is always null (D156); the types stay for older
  clients.
- Counters: `dht_seen_sample`, `dht_seen_announce`, `dht_seen_get_peers` (new hashes by how they were
  heard), `dht_torrents_added`, and `dht_stored_sample` and its like for the crawl map
  (docs/STATS.md, docs/CRAWLMAP.md).
- **Seed checks** (D179): a stored dict was just served by a peer, so the torrent starts as seen, with
  source `discovery` and the peers known at that moment. Its first seed check comes after about 7 days
  (docs/LIVENESS.md).
- **Disk**: no limit on torrents. Measured on the older schema: about 10 KB per stored torrent in the
  database and 3 KB in the index. The new schema is expected to be smaller (docs/BASELINE.md).

## 11. What is deliberately not done

IPv6 DHT (BEP 32) and uTP are later. No NAT-PMP or PCP. No `announce_peer`. No crawling on the phone
or on the server. No sampling before the interval is over. No blocked name kept anywhere. Nothing from
the DHT goes to Nostr.

## 12. How it was built

| Stage | What | Record |
|---|---|---|
| 1 | KRPC node, ids, routing, pool, sampler, triage | §13 |
| 2 | metadata fetcher, verification, content screen | §14 |
| 3 | classifier, adult tag, blocklist | §15 |
| 4 | search, API, app, UPnP | §16, §17 |
| D93, D95, D106, D108 | throughput on a public line | §18–§20 |
| D156 | the crawler leaves the server | ARCHITECTURE.md |
| D157–D161 | line budget, source-first collection, exact pace, nothing lost while the server is away | ARCHITECTURE.md, docs/BASELINE.md |
| D172–D174, D179, D196 | new schema and writer, `dht_seen` budget, seed state at discovery, classifier 3 | ARCHITECTURE.md, docs/SCHEMA.md |

---

**The rest of this file is a record of October 2026** (see the top). The rates below come from a line
without a small router and from a program without a line budget: **do not copy them to a home line.** File, table, test and command
names are of that time too; many have moved or are gone.

## 13. Stage 1: built and measured (2026-10-26)

**Code.** `crates/core/src/dht/` (krpc, id, addr, routing, pool, limiter, peerstore, engine,
lookup), `crates/server/src/dht/` (mod, seen, queue, store), migration
`20261101000000_dht.sql`, `magnetar-server dht` (removed in D156 with the server-side
pipeline), `MAGNETAR_DHT*` options in `config.rs`.
New dependency: `proptest` 1.12.0 (MIT/Apache-2.0), dev only. CRC32C is in-house (D59).

**Tests.** KRPC codec against the BEP 5 example packets, BEP 51 round trip, BEP 42 `ip` and
BEP 43 `ro`, the five BEP 42 vectors (4-byte CRC) and the 8-byte prose counter-check, strict
lengths/caps; three proptest suites (arbitrary bytes, KRPC-shaped garbage, mutated valid
messages) never panic; address filter; limiter, pool (prefix index exact top-k), routing,
peer store caps. Fake DHT (`core/tests/it/dht_fake_network.rs`, 1–12 in-process nodes on distinct
127.0.x.y addresses): sampling of every announced hash, BEP 42 vote, peers from the sampling
node and through a lookup, passive capture, honest peer store, forged token refused, polite
read-only, 207 hostile datagrams, cancelled queries release their transactions, sampler pause
and throttle. Postgres (`server/tests/it/dht_pg.rs`): triggers (counts, schedule, search_changes),
the view, the Nostr delete keeping DHT-held hashes, triage (blocked/known/duplicates/lease),
backoff 1 h/6 h/24 h/final and the announce exception, the retry loop settling known and
blocked rows, identity/contacts round trip, and the whole pipeline against a 10-node fake DHT
(40 hashes: all persisted but the known one, peers for every collected hash, identity saved, a
second run queues nothing again, a stop request returns in < 8 s).

**Live runs** from a laptop (home line, aggressive, 4 virtual nodes on UDP 6891–6894, **no
UPnP and no router port opened**, so almost no unsolicited inbound traffic), release build,
scratch database `dht_stage1_live`, 270 s each:

| | run 1 (before fixes) | run 2 (leak + seeds fixed) | run 3 (with backpressure, current) |
|---|---|---|---|
| queries/s (answered share) | 170 (54 %) | 200 (52 %) | 164 (52 %) |
| sample_infohashes / get_peers sent | 33 371 / 12 404 | 42 869 / 10 985 | 1 764 / 42 322 |
| unique infohashes (per min) | 211 950 (47 100) | 280 986 (62 441) | 11 350 (2 522 over 270 s; sampling paused 210 s by backpressure) |
| hashes given peers (per min) | 7 810 (1 736) | 630 (140) | 2 404 (534) |
| share with ≥ 1 peer | 6.7 % | 84 % | 77 % |
| peers per hash: mean / median / p90 / max | 0.7 / 0 / 0 / 63 | 8.9 / 3 / 26 / 64 | 7.9 / 2 / 22 / 60 |
| peers from the sampling node / via lookup | 113 / 7 694 | 119 / 511 | 130 / 2 273 |
| queries per collected hash | 17.9 | 18.8 | 21.3 |
| `busy` (transaction map full) / per-IP refusals | 19 324 / 116 431 | 0 / 1 123 | 0 / 9 779 |
| CPU (whole process) | 6.0 s (2.2 % of a core) | 5.0 s (1.9 %) | 4.2 s (1.6 %) |
| peak RSS | 68 MB | 75 MB | 47 MB |
| crawl pool at the end (BEP 51 yes / no / unknown) | 129 k (11 k / 6 k / 111 k) | 149 k (15 k / 8 k / 126 k) | 60 k (0.6 k / 0.5 k / 59 k) |

Run 1 exposed two bugs (fixed, D61): leaked transactions filled the pending map (`busy`), and
lookups seeded only from the routing tables hit the per-IP limit, so most hashes got no peers.
Run 2 showed discovery outrunning collection ~450:1, hence D62. Run 3: the queue reaches
10 000 in about a minute, then the budget goes to lookups. Incoming queries without an open
port: 11 ping, 264 find_node, 109 get_peers, 4 announce_peer in 270 s (conntrack-allowed flows
only). `dht_seen` after run 3: 10 798 `queued`, 552 `failed` (`no_peers`), 1.8 MB ≈ 160 B per
row. A 60 s restart on the same database loaded 1000 saved contacts and the saved identity, and
76 of 10 706 sighted hashes were already in `dht_seen` (not queued again). SIGINT after 10 s:
report printed at 9.9 s, ports released.

**Not verified in stage 1.** Inbound reachability and passive capture at scale (needs the UPnP
stage or an opened port; the router was not touched); polite mode live; behaviour past
5 minutes (pool growth to 1 M, Bloom rotation at 6 h, memory at that size, the retry loop on
real expired leases, the brake on a real conntrack limit); why only ~5 % of hashes get peers
from the node that sampled them (a node behind NAT that stopped answering, or a lookup ran
first because the per-IP bucket was spent — not measured); whether 64 collectors use the full
budget (run 3 averaged 164 of 200 q/s, waiting on 4 s timeouts).

**Review (2026-10-26, commit "STAGE discovery: review fixes").** Fixed: (1) the external-IP
vote kept at most 64 candidates and never forgot one, so after enough junk `ip` claims a real
address change (a home IP renewed by the ISP) could never be voted in, and stale claims added up
forever — now a windowed vote with eviction and a majority rule (D63, three unit tests);
(2) the seen filter's "keyed" positions were the hash XOR a key, so two infohashes sharing their
first 16 bytes always collided — now SipHash (D63, unit test); (3) a failed crawler start under
`serve` (bootstrap names not resolvable yet at boot, port still taken, database error) left the
crawler off until the next restart — now retried after 30 s doubling to 15 min; (4) an empty
port list started one virtual node with no socket, and the first query panicked indexing the
socket list (regression test); (5) the `/proc/self/stat` parser sliced past the end on a
malformed line. Not changed then, noted: a triage batch that fails on a database error was lost
until the Bloom generation rotates (its hashes are already marked seen); a lookup that ends while
its queries wait for a pace slot wastes those slots (part of the 164-of-200 q/s gap).

## 14. Stage 2: built and measured (2026-10-26)

**Code.** `crates/core/src/metainfo/` (wire, fetch, info; feature `dht-crawl`, no new
dependency), `crates/server/src/dht/persist.rs` (fetch results → Postgres) and
`crates/server/src/dht/screen.rs` (the content-screen seam, D65); fetch workers and a batching
persister in `server::dht`; `MAGNETAR_DHT_FETCH_CONCURRENCY`, `MAGNETAR_DHT_METADATA_MAX`.
Protocol refinements are D64; the fail-closed storage rule is D65.

**Tests.** Unit: wire layout against the BEP 9/10 example messages, info dict parser (padding
files, `name.utf-8`, duplicate keys at any depth, v2 `file tree`, sizes overflowing, NUL),
v1 / hybrid / v2-only verification, proptest "arbitrary bytes never panic" on every decoder.
Fake peers (`core/tests/it/metainfo_fetch.rs`, 127.0.0.1): a good multi-block peer, and reject,
short block, wrong bytes (hash mismatch), oversize claim, zero/negative size, size off by ±1,
wrong `total_size`, no extension bit (we then send nothing after the handshake), wrong
infohash, no `ut_metadata`, silent peer, 4 GiB length prefix, 1 MiB extended message, `have`
flood, garbage stream, a peer asking us for metadata (answered with `reject`), private,
hybrid sighted by its truncated v2 hash, pure v2, duplicate keys, LAN/loopback refused in
production config, the 12-peer cap and the hash budget — every hostile case ends in < 5 s with
its error code. **Real client** (`core/tests/it/metainfo_librqbit.rs`): an in-process librqbit
9.0.1 session seeds a generated 402-file torrent (25 732-byte info dict, 2 metadata blocks) on
127.0.0.1; the fetcher verifies it in ~3 ms. Postgres (`server/tests/it/dht_fetch_pg.rs`):
storage with its triggers (infohash row with `dht`, seed-check schedule, search log, SQL
`search_tsv` match, release attributes), duplicates, the screen blocking on a padding path with
no trace of the name anywhere, no screen → nothing stored and the row re-queued, hybrid alias,
hybrid whose SHA-1 is known, final statuses and backoff, and the whole pipeline (6-node fake
DHT → peer collection → fake seeder → Postgres): 20/20 fetched, 19 stored, 1 blocked.

**Live run** (release build, home line, aggressive, 4 virtual nodes on UDP 6891–6894, **no UPnP,
no router port opened**, no content screen so nothing named stored; scratch database
`dht_stage2_live`, 540 s, `MAGNETAR_DHT_FETCH_CONCURRENCY` 128, 25 new TCP connections/s):

| | |
|---|---|
| unique infohashes / queued | 11 175 / 11 173 (sampling paused 497 s of 540 by backpressure, D62) |
| hashes given peers (≥ 1 peer) | 4 138 collected, 3 176 with peers (77 %); mean 8.3 peers, median 2, p90 25 |
| metadata fetches finished / verified | 2 910 / **522** (2 hybrid) → **58 verified info dicts per minute**, success rate **17.9 %** of finished fetches |
| hash-level failures (`last_error`) | 1 187 timeout (30 s hash budget), 936 connect, 198 closed, 29 no metadata, 24 handshake, 13 no `ut_metadata`, 1 reject; plus 962 `no_peers` from collection |
| peer sessions | 13 890 started, 1 674 TCP connections established (12 %); 6 756 connect failures, 747 closed, 146 timeouts, 66 no `ut_metadata`, 35 no `metadata_size`, 25 bad handshake, 3 reject |
| mean time of a successful fetch | 16.4 s |
| verified metadata | 25.1 MB (≈ 48 KB per info dict) |
| bandwidth | UDP 11.1 MB in / 7.7 MB out, TCP 38.3 MB in / 0.3 MB out → 0.73 Mbit/s in, 0.12 Mbit/s out |
| KRPC | 134 queries/s, 51 % answered |
| CPU / RSS | 10.7 s (2.0 % of one core) / 67.5 MB peak |
| database after the run | `dht_torrents` 0 rows (no screen, D65); `dht_seen`: 7 303 queued, 522 `unscreened` (due again in 6 h), 2 388 failed |

**Reading.** The fetch rate is bound by the **new-connection pace**: 13 890 attempts in 540 s
is exactly the 25/s cap, and only 1 674 of them (12 %) reached a peer that accepted TCP —
DHT peer lists are mostly stale or NAT-ed. Attempts queue for a pace slot, which is why a
successful fetch takes 16 s on average and 1 187 hashes ran out of their 30 s budget. Pace
slots are reserved ahead of time (`Pace::reserve`): when a hash finishes or times out, its
still-waiting attempts are dropped and the slots they reserved go unused, so the real
connection rate is below 25/s (≈ 5 600 of the 13 890 started sessions ended without any
recorded outcome, most of them in this state — not measured precisely). This run predates
D66 (commit "router-measured TCP bounds"), which raised the default to 150 attempts/s with
≤ 350 open connections after a benchmark of one consumer router (knee ~200 attempts/s,
docs/research/router-bench.md); the run at the new defaults follows.
Replacing slot reservation with a polled token bucket (a dropped attempt then costs nothing)
remains open for stage 8 tuning.

**Live run at the D66 defaults** (same setup, scratch database `dht_stage2_live3`, 450 s,
150 TCP attempts/s, ≤ 350 open, health probe on; a 202 s run before it on `dht_stage2_live2`
was stopped from outside the process and is only used as a cross-check: 100 verified/min,
25.8 %):

| | run 1 (25/s, above) | run 3 (D66 defaults) |
|---|---|---|
| unique infohashes / sampling paused | 11 175 / 497 s of 540 | 13 312 / 73 s of 450 |
| hashes collected / with peers | 4 138 / 3 176 | 3 774 / 2 799 (74 %) |
| metadata verified (per minute) | 522 (58) | **716 (95.5)**, 7 hybrid |
| success rate (verified / finished fetches) | 17.9 % | **25.9 %** |
| mean time of a successful fetch | 16.4 s | **2.1 s** |
| TCP attempts (per s) / established | 13 890 (25.7, at the cap) / 1 674 | 13 658 (30, cap 150) / 2 363 |
| hash-level `timeout` | 1 187 | 94 |
| KRPC queries/s (answered) | 134 (51 %) | 120 (50 %) |
| bandwidth in / out | 0.73 / 0.12 Mbit/s | 1.00 / 0.11 Mbit/s |
| CPU / peak RSS | 2.0 % of a core / 67.5 MB | 1.8 % / 64.2 MB |
| verified metadata | 25.1 MB | 40.3 MB (≈ 56 KB per info dict) |
| health probe | — | 90 probes, 6 failed, baseline 15.3 ms, last median 17.5 ms; brake engaged 3× |

**Reading (D66).** The connection pace no longer binds: attempts ran at 30/s against a cap of
150, successful fetches take 2 s instead of 16 s and hash-budget timeouts fell from 1 187 to 94.
The pipeline is still attempt-starved (3 774 of 13 312 queued hashes reached collection,
28 %), but the limit is now **peer collection**: ~17 KRPC queries per hash through iterative
lookups (the sampling node answered with peers for only 328 hashes), at 120 q/s. Raising the
share of hashes that get peers from the sampling node, or `MAGNETAR_DHT_QPS` towards the
router's measured 300 q/s knee, is stage 8 tuning. All three probe brakes fired 25–35 s
after the start, **before a baseline existed** (≥ 12 successful probes), on the "3 of 6
failed" rule; whether the start-up burst (bootstrap + 128 fetchers opening at once) really
saturated the router or a probe target dropped a few SYNs is **not established**. Its cost:
KRPC and TCP attempt rates halved for the first ~5.5 min (120 q/s average instead of ~160).
No brake fired after the baseline was set.

**Not verified in stage 2.** Storage of real DHT names (deliberately: no blocklist yet, D65);
the Tantivy index and app-side visibility of DHT rows (stage 5 readers); uTP-only peers
(TCP only); behaviour past 9 minutes (retry of `unscreened` rows after 6 h, the 1 h / 6 h /
24 h backoffs on real failures); memory with 16 MiB info dicts under load (the largest seen
live is not recorded; only the 48 KB mean); passive capture with an open port (announcer path
exercised only in the fake-network tests); IPv6 peers (dropped, BEP 32 later).

## 15. Stage 3: built and measured (2026-10-26)

**Code.** `crates/core/src/blocklist/` (matcher, `terms.v1` hashes; D68),
`crates/core/src/classify/` (classifier, `adult.txt`; D69), `scripts/blocklist-hash.sh`,
`crates/server/src/dht/classify.rs` (anitomy-ng anime refinement), the real screen in
`server::dht::screen` (`BlocklistScreen`, `install_from_config`), classification before the
screen and `reclassify_batch` in `server::dht::persist`, `Rejection::Blocked` and
`Store::{is_blocked, put_blocked}` on Nostr ingest, `SearchQuery.include_adult` through the
index (`SCHEMA_VERSION` 3), the SQL fallback, the API (`adult=1`), the phone
(`FfiConfig.show_adult`) and Android Settings (D70), and the IMDb/anime enrichers and attrs
backfill on `torrent_rows`. No new dependency (the stage 3 review made the workspace's
`unicode-normalization` a plain `core` dependency, D71).

**Order on the DHT path** (§7.1, as built): verify → parse → `classify` (pure, silent) →
`Screen::verdict(all_names, adult)` → block (hashes only) or store with `category` and
`classifier_version`, release attributes parsed with that category. At crawler start, rows of an
older classifier version are re-classified and re-screened (500 per transaction).

**Tests** (neutral placeholder terms only: `zorblax` hard, `wibblewob` context, `甲乙` / `丙丁`
for CJK). Unit: hashes equal to `sha256sum` of the script's input (ASCII and CJK), every
variant (diacritics, substitutions, separators, bigrams, padding paths), context tier only
for adult, hard-only texts, explicit vs ordinary age markers, strict loading that never echoes
a line, `Debug` without terms; classifier byte classes, games, anime, adult (weak pairs, the
film *xXx*, `.ass` subtitles, adult words with audio bytes), version 2 rules (JAV codes vs
years/serials/`WEB-DL`, CJK words, adult archives, `Game of Thrones … .rar`, doujinshi).
Postgres (`server/tests/it/dht_classify_pg.rs`): Nostr ingest blocks on title, file name
(substitution variant), description and hashtag; the context tier only for a `porn` category or
an adult name; a later harmless event for a blocked hash is rejected; 6 hashes + 6 event ids
kept and no text in `events`; a Nostr block deletes a DHT row of the hash; stage 2 rows
re-classified (one now blocked, origin `sweep`); DHT rows in the seed-check schedule with no
trackers; a malformed or missing `MAGNETAR_BLOCKLIST_FILE` fails without echoing the line.
`dht_fetch_pg.rs::pipeline_blocklist_classifies_and_never_logs_names`: 12 torrents through fake
DHT → fake seeder → Postgres with the real screen, the whole process logging at `TRACE` into a
buffer: one block per tier (hard in a padding path, context, age), stored rows with `video`,
`porn`, `anime`, and none of the names or paths in the logs or the JSON report.
`search_index.rs::adult_hidden_by_default_on_both_paths` (index = SQL fallback; a Nostr `video`
event whose DHT row is `porn` is hidden too), `enrich_pg.rs::dht_only_torrents_are_enriched_and_parsed`
(a DHT-only name matched to IMDb by title, attributes re-parsed by the backfill), Android
`SettingsTest` (switch off by default, mapped to `FfiConfig`).

**Live runs** (release build, home line, aggressive, 4 virtual nodes, no UPnP, no router port
opened; scratch database `dht_stage3_live`, 420 s each; run 1 with classifier v1, run 2 with
v2 after re-classifying run 1's rows at start):

| | run 1 (v1) | run 2 (v2) |
|---|---|---|
| unique infohashes | 10 789 | 10 851 |
| verified info dicts (per min) | 672 (96) | 815 (117) |
| stored / blocked (by tier) | 669 / 3 (hard 1, context 2) | 808 / 7 (hard 1, context 6) |
| re-classified at start (now blocked) | — | 669 (6) |
| fetch success rate | 26.5 % | 29.3 % |
| CPU / peak RSS | 7.8 s (1.8 % of a core) / 74 MB | 11.2 s (2.7 %) / 107 MB |
| bandwidth in | 0.98 Mbit/s | 1.49 Mbit/s |

Blocked torrents were counted by tier only; their names were never printed or viewed (D53).

**Category distribution** after both runs (1 470 stored rows, classifier v2): video 644
(43.8 %), **porn 261 (17.8 %)**, audio 147 (10.0 %), other 102 (6.9 %), book 96 (6.5 %),
application 75 (5.1 %), anime 75 (5.1 %), game 56 (3.8 %), picture 14 (1.0 %). Storage:
`dht_torrents` ≈ 5.2 KB per row with its indexes, `torrent_attrs` ≈ 0.44 KB; every row got
attributes and a seed-check schedule row.

**Accuracy, hand-checked** (name, file count, size and byte share of the top extensions; an
"x" for names nobody could place, excluded):

| | sample A (100 from run 1) | sample B (100 fresh from run 2) |
|---|---|---|
| classifier v1 | 61 / 91 (67 %), adult recall 7 / 24, no false adult | — |
| classifier v2 | 85 / 91 (93 %; **tuned on this sample**), adult 22 / 24, no false adult | **78 / 94 (83 %)**, adult recall 19 / 29 (66 %), precision 19 / 19 |

Sample A drove v2 (CJK adult words, JAV-style codes, game data archives, CJK book hints,
adult archives), so its v2 figure is optimistic; sample B was drawn afterwards and not tuned
on. Sample B's 16 errors: 10 adult torrents not tagged (performer or site names only, Chinese
voyeur vocabulary, Korean words, adult doujinshi/comic magazines filed as book or other), 2
anime without the fansub shape filed as video, a PS4 `.pkg` game as application, a Unity game
and a doujinshi zip as other, a Bach box set ISO as application. Adult doujinshi count as
adult in both samples (hiding them by default is the point). Two sample A rows were blocked
by the v2 re-screen (counted, not identified).

**Found in the live sample**: one stored picture set in sample B was labelled with a child's
age (an explicit `NNyo` annotation) and carried no adult word, so neither the hard terms nor
the adult-only age rule caught it. It was deleted from the scratch database by hand (hash kept
as `sweep`, name not recorded anywhere), and the age rule changed: explicit age annotations
next to an age below 18 now block any torrent (D68). The same pass added CJK character n-grams
to the matcher, because names in Chinese and Japanese are single tokens.

**Not verified in stage 3.** Blocklist recall (only the vectors and the live counts; the
binding rule forbids checking what it matched); the Nostr sweep of already stored data (stage
5) — production Nostr data has not been screened by this list; the phone keeps events it
cached before the update (it only rejects new ones); classification of names in scripts and
languages beyond the samples; DHT rows in search results (stage 5 readers); the app switch on a
phone (built and unit-tested only); TMDB decoration of DHT rows (follows the IMDb/anime links,
not tested with DHT rows); the duration of the re-classification on a large table (669 rows
here, not timed).

**Stage 3 review fixes (D71).** (1) Seventeen placeholder bypasses of the first matcher, all
`Allow` before and `Block(Hard)` now: zero-width space/joiner, soft hyphen, word joiner, BOM,
`NUL` (the stored title drops it, so `zor\0blax` was screened as two words but stored as one),
a decomposed or stacked combining accent, fullwidth, mathematical bold and circled letters,
Cyrillic/Greek look-alikes, dotted and spaced-out letters (also inside a phrase and with
substitutions); fullwidth digits now feed the age rule. All 79 built-in hashes still
reproduce through the new normaliser (ignored test `builtin_hashes_reproduce_through_the_normaliser`
with `BLOCKLIST_PLAIN=<plain list>`, prints counts only). (2) Memory on hostile input: the
matcher kept every n-gram string of a check in a set and the classifier did the same for the
adult words (≈ 1 GB for a 16 MiB CJK info dict, ×`decode_parallel`); the matcher now streams
with a bounded keyed hash cache and the classifier reads ≤ 4 KiB per text. Measured (release,
a laptop): 16 MiB repetitive CJK + 100 000 paths 3.5 s, 16 MiB random CJK 8.6 s. (3) The DHT
writer classified and screened inside its open transaction on an async worker; it now does the
whole batch first, under `block_in_place`. (4) Re-classification paged with `LIMIT` over
`classifier_version < N` from the start of the key each time (quadratic on a large table, no
index on that column); it now pages by `infohash > last`. (5) Blocked rows left their
`torrent_attrs` row (parsed vocabulary only, no names) behind; DHT blocks, re-classification
blocks and Nostr blocks now delete it unless a Nostr event owns the infohash.

**Still open after the review.** The phone hides an infohash when *any* cached event is filed
`porn`, the server only when the canonical category is `porn` (or a DHT row is): the two differ
for an infohash with a non-canonical `porn` event. A Nostr event stored *before* its infohash
was blocked (by the DHT or another event) stays until the stage 5 sweep. Re-classification
re-screens only the first 5000 stored files of a row (`FILES_MAX`), not every name of the
original info dict. A hostile 16 MiB info dict costs up to ~9 s of one core to screen.


## 16. Stage 4: product integration and ops, built and measured (2026-10-26)

**Code.** Index: `search_index/{load,schema,mod}.rs` (`SCHEMA_VERSION` 4, DHT documents,
`origin` stored/facet/filter, `eligible_trust`, DHT file matches); SQL fallback
`search.rs` on `torrent_rows` (+ `search::explain_hits`); `store.rs` DHT-only and mixed
detail, origin refinement of fallback pages; `stats.rs` (`origin` breakdown, DHT metrics,
`recompute_published` Nostr-only); `api.rs` (`origin=` parameter, features `origin` / `dht`,
`StatsResponse.dht`, `StatsHealth.dht`); `dht/status.rs` (`DhtService`, `DhtStats`, the
per-minute sampler; the file was deleted in D156), `dht/upnp.rs` (D72); core types `Origin`, `DhtInfo`, `DhtStats`,
`UpnpStatus`, `SearchQuery.origins`; ffi `FfiOrigin`, `FfiDhtInfo`, `FfiDhtStats`,
`Magnetar::server_dht`; app (badge, Source chips, detail card, Stats, Status, `DhtFormat.kt`);
`docker/compose.dht.yml` (deleted in D156), `compose.yml` pass-through, `.env.example`. New dependency:
`igd-next` 0.18.0 (+ `xml-rs`, `xmltree`, all MIT), server feature `upnp`.

**Trust treatment as built (D51/D73)**: a document with a DHT row passes every `min_trust`
(index: `eligible_trust` lifted to 1000; fallback: `t.origin = 'dht' OR …`). A Nostr event
stays canonical when one exists; a DHT-only result has empty `event_id`/`pubkey`/`npub`, trust
0 and `publisher_count` 0, and the app shows a neutral "DHT" badge instead of the trust star.
A blocked publisher hides its events, not the DHT row. Adult DHT rows stay hidden by default
(D52); the Source chip (`origins`) is an optional filter, never a default.

**Tests.** `server/tests/it/dht_search_pg.rs`: both search paths agree at `min_trust` 0; at 20 and
100 DHT rows still pass (and only they at 100); blocked publisher + DHT row → DHT-only result
and detail; Source chips on both paths (`dht`, `nostr`, both, bogus); disjunctive `origin`
facet; DHT titles and file names searchable, `matched_file` from the DHT files; the index
follows DHT inserts/deletes through `search_changes`; detail (DHT-only, both, Nostr-only);
published-per-day counts without the DHT-only hash; the fallback plan reaches `dht_torrents`
through `dht_torrents_search_tsv` with seq scans disabled (the trigram arm folds away).
`search_index.rs::adult_hidden_by_default_on_both_paths` now records the accepted fallback
difference (category filter on any row, DHT rows included). `server/tests/it/dht_upnp.rs`: an
in-process fake IGD (SSDP over UDP, device/service XML and SOAP over HTTP on 127.0.0.1, no
multicast): UDP and TCP mapped through unicast discovery with our LAN address and a 1 h lease;
725 → lease 0; 718 → `partial` with the error; the loop maps, then removes everything on
stop; after a renewal round in which every mapping fails, the lease-0 mappings of earlier rounds
are still removed at stop (within one 2 s budget); a port lost to another host (718 at renewal)
is not removed; no gateway → `failed`, softly; the crawler (fake DHT, 2 virtual nodes) maps exactly its
bound UDP ports, shows in `/health` (`dht`, `origin`) and `/api/v1/stats.dht`, and unmaps at
stop (this last test was removed with the server-side crawler in D156). Android `DhtTest` (chip ↔ query, breakdown fields per feature, labels, crawler lines,
uptime) with the existing unit tests, `assembleDebug`.

**Live run** (D75; release build, home line, aggressive, 4 virtual nodes, `MAGNETAR_DHT_UPNP=false`,
no router port opened). Database `dht_stage4_live` = `pg_dump` of a real index (read-only, 1.8 GB custom format, 3 min) restored on the test Postgres (12 min): 501 820
infohashes, 506 988 events, 8.39 GB. Phase A without crawler: the DHT migration took **61 ms**,
the `SCHEMA_VERSION` 4 rebuild **48 s** for 501 820 documents (400.6 MB). Phase B: `serve` with
the crawler for 10.7 min (other daemons as in production except downloads, NIP-66, IMDb and
anime datasets off; Nostr crawl limited to 2 relays):

| | |
|---|---|
| unique hashes / queued / given to peer collection | 11 191 / 10 978 / 4 978 |
| info dicts verified | 851 (~80/min once running), 25.7 % of finished fetches |
| stored / adult / blocked | **837** / 154 (18.4 %) / 14 (counted by number only) |
| categories | video 394, porn 154, audio 98, other 60, book 43, application 36, anime 23, game 19, picture 10 |
| KRPC | 101–172 q/s, 45–49 % answered; **probe brake on from minute 1 to the end** (D66) |
| incoming queries without an open port | ~41/min |
| whole server (index, seed checks, Nostr crawl included) | 73.6 s CPU in 558 s = 13 % of one core; peak RSS 462 MB (index mmap included) |
| growth | database +8.2 MB: `dht_torrents` 5.05 MB = **6.0 KB per stored torrent** with its indexes, `dht_seen` 1.79 MB for 10 130 rows (~177 B), attrs/schedule/liveness the rest; index +2.6 MB |
| `stats_series` after the run | `dht_torrents_added` 837, `dht_hashes_seen` 11 179, `dht_fetch_ok` 807, `dht_fetch_fail` 2 324, `dht_blocked` 13 |

Search latency over HTTP (`POST /api/v1/search`, loopback, 48 queries × 5 runs after one warm-up:
the D43 benchmark set, plus `origins` dht / nostr on five texts, adult shown, `min_trust` 100;
client-side wall time, so HTTP and JSON included):

| when | p50 | p95 | p99 | max |
|---|---|---|---|---|
| before the crawl (0 DHT documents) | 8.9 ms | 16.3 ms | 22.8 ms | 24.5 ms |
| crawl, minute 5 | 14.0 | 30.4 | 56.6 | 65.2 |
| crawl, end of minute 10 | 40.4 | **81.6** | 105.1 | 129.8 |
| after the crawl (837 DHT documents, 683 shown, crawler off) | 11.5 | 24.4 | 34.4 | 36.6 |
| second crawl (5 min, 1 149 stored at the end), each minute | 9.1–9.3 | 17.5–22.6 | 25.9–29.7 | ≤ 43.2 |

p95 stayed under the 100 ms bound in every measurement. The end-of-run sample is the outlier
(two queries above 100 ms p95: `game of thrones s01`, whose file match reads paths from Postgres,
and `french` by date); the second crawl did not reproduce it, and its cause (Postgres load from
seed-check batches and DHT writes at that moment, other load on the laptop) is **not
established** (load average and Postgres activity were only recorded in the second crawl: load
~2, 2 active backends). Facet `origin` on the copy afterwards: nostr 465 030, dht 683 (adult
hidden); `origin=dht&min_trust=50` returned the 683 DHT documents with trust 0 and no publisher.

### 16.1 Ops

The server-side crawler was removed in D156; this is what holds for a worker.

- **Turn it on**: run a worker with `MAGNETAR_LINE=home`, `shared` or `direct` and
  `MAGNETAR_DHT=polite` (or `aggressive`). Without `MAGNETAR_LINE` it does not crawl (D161):
  docs/WORKERS.md §3–§5, in Docker `docker/compose.worker.yml`. `MAGNETAR_DHT` on `serve` only
  logs a warning.
- **Ports**: UDP `MAGNETAR_DHT_PORT`…`+NODES-1` (6891–6894). A worker maps them with UPnP only
  with `MAGNETAR_DHT_UPNP=true` (aggressive mode); in Docker set
  `MAGNETAR_DHT_UPNP_GATEWAY` and `MAGNETAR_DHT_UPNP_LOCAL_IP`. No TCP port: the crawler never
  listens on TCP (D72).
- **Watch**: each worker's line in `/api/v1/stats` (`workers[].dht`: mode, nodes, ports, qps,
  answered share, brake, queue, rates; docs/WORKERS.md "Stats") and in
  `/api/v1/stats/sources`. `/health` never lists `dht` and the server's `stats.dht` is always
  null, so the clients' crawler lines and DHT activity charts are not shown (known limitation,
  §10).
- **Stop**: SIGTERM/Ctrl-C; the worker saves its identity and contacts to `dht.json` in its
  state dir and removes its UPnP mappings.
- **Disk**: stored torrents have no cap; the hashes that did not become a torrent have one
  (`MAGNETAR_DHT_SEEN_MAX_ROWS`, §3.7). The older schema took about 10 KB per stored torrent in the
  database, plus 3 KB of index. The new one is **UNVERIFIED**; `db_size` in Stats shows it.
- **Bounded measurement**: `magnetar-server worker --seconds N`, against a main server; like
  every worker run it never maps router ports unless `MAGNETAR_DHT_UPNP=true` is set
  explicitly. Follow the network rules of the line it runs on first (D109).

**Not verified in stage 4.** UPnP against the real router (only the fake gateway; the router was
not touched) and from a container; inbound reachability and passive capture with mapped ports;
the app on a phone (built and unit-tested only); `both`-origin torrents at scale (the
crawler skips hashes known from Nostr, `MAGNETAR_DHT_FETCH_KNOWN=false`, so none appeared in the
run: they arise only when a Nostr event arrives later for a DHT hash); the cause of the end-of-run latency outlier; the Nostr sweep of §7.1
(not built).

## 17. Final integration check (2026-10-26, no new features)

Run with the crawler inside `serve`, which D156 removed: feature `dht`, `stats.dht` and the
saved `dht.identity` / `dht.nodes` rows below describe that crawler.

- **Merge**: `main` (`cb5dd61`) is an ancestor of `dht/crawler`; `git merge-tree` is clean (the
  merge is a fast-forward).
- **Migrations from scratch** (empty database, release build): all 11 applied, 624 ms of
  migration time in total (38–81 ms each, `20261101000000_dht` 70 ms); a second `migrate` is a
  no-op.
- **Copy of a real index**: `pg_dump -Fc` (read-only, 230 s, 1.80 GB), restored with
  `pg_restore -j 4` on the test Postgres (~9 min): 501 854
  infohashes, 507 022 events, 8.40 GB, migrated to `20261031000000`. The DHT migration took
  **47.8 ms** (114 ms for the whole `migrate` process).
- **Gates**: `cargo fmt --check`, `clippy --workspace --all-targets --all-features -D warnings`,
  `cargo test --workspace --all-features` (480 passed, 0 failed, 23 ignored network tests);
  `scripts/build-android.sh` with `assembleDebug testDebugUnitTest --rerun`: debug APK built,
  37 app unit tests passed. Docker: `docker build` 354 s, image 167 MB, `--version` →
  `magnetar-server 0.2.0`, runs as uid 10001; image removed afterwards.
- **Live run** (release build, home line, aggressive, 4 virtual nodes on UDP 16891–16894,
  `MAGNETAR_DHT_UPNP=false`, no router port opened; daemons as in §16 (downloads, NIP-66, IMDb,
  anime datasets off; Nostr crawl 2 relays); fresh index directory, so the `SCHEMA_VERSION` 4
  index was built from nothing while crawling). 614 s from start to exit:

| | |
|---|---|
| index build (502 k documents, crawler and seed checks running) | **132 s**, 405 MB |
| unique hashes / queued / given to peer collection | 11 855 / 11 653 / 5 114 |
| metadata verified / stored | 1 152 / **1 146** (~113/min once running), 31.3 % of finished fetches |
| adult / blocked | 193 (16.8 %) / 6 (counted by number only) |
| categories | video 537, porn 193, audio 131, book 96, other 64, application 55, game 39, anime 24, picture 7 |
| KRPC | 196 q/s in the first 15 s, then 151 → 99 q/s with the **probe brake on from second 55 to the end** (D66); 58–62 % answered; 43–73 incoming queries/min without an open port |
| whole server | 224.9 s CPU in 613 s = 37 % of a core (index build included); peak RSS 852 MB |
| database growth | +10.98 MB = 9.6 KB per stored torrent; `dht_torrents` 6.50 MB (5.7 KB each), `dht_seen` 1.88 MB for 10 504 rows |
| stop | SIGINT → exit in < 1 s; `dht.identity` and `dht.nodes` (1000 contacts) saved; UDP and TCP ports released |
| log | 0 errors; 161 warnings: 43 probe-brake notices, 118 sqlx slow-statement (104) / slow-acquire (14) notices, 114 of them during the index build and 4 at shutdown |

Search latency (`POST /api/v1/search`, loopback, the §16 set of 48 queries × 5 runs):

| when | p50 | p95 | p99 | max |
|---|---|---|---|---|
| index just ready (crawl, minute 2.5) | 11.3 ms | 20.6 ms | 26.4 ms | 28.5 ms |
| crawl, minute 5 | 9.6 | 23.0 | 31.5 | 39.2 |
| crawl, minute 9 | 10.8 | 23.1 | 32.7 | 35.1 |
| restart with `MAGNETAR_DHT=off` (index reused, ready in 840 ms; 953 DHT documents shown) | 9.4 | 18.3 | 22.2 | 24.0 |

The §16 end-of-run outlier (p95 81.6 ms) was not reproduced. Slowest query in every sample:
`game of thrones s01` (file match, 24–39 ms p95).

**Smoke test** (all passed, during the crawl): `/health` features `origin` and `dht` (and
without the crawler: `origin` only, `stats.dht` null); `GET /api/v1/search?origin=dht&min_trust=100`
→ DHT-only hits with empty publisher and no adult category; `adult=1` adds the adult ones
(270 → 317 at that moment); `origin=bogus` → 400; `POST` search with `origins` and
`include_adult`; `GET` / `POST /api/v1/facets` with `origin`; `/api/v1/stats/breakdown?field=origin`;
torrent detail of a DHT-only hash (`summary.origin = dht`, `dht` block, trust factor `dht`, empty
pubkey); swarm graph of a DHT hash; `/api/v1/stats.dht`; `/api/v1/stats/health.dht`;
`/api/v1/stats/timeseries?metric=dht_torrents_added,dht_hashes_seen`.

**Not verified here**: UPnP against the real router or from a container, inbound reachability
with mapped ports, the app on a phone, the Docker image running the crawler (only `--version`),
the Nostr ingest `blocked` rejection over HTTP (covered by the Postgres tests only: building a
live blocked event would mean looking at the list), and a latency baseline on this copy before
any DHT row (the index was built during the crawl; §16 measured 16.3 ms p95 before).

## 18. Throughput work on a public line (D93, 2026-10-27)

Starting point (production, direct fiber line, public IP, `QPS 3000`, `PEER_LOOKUPS 2048`,
`FETCH_CONCURRENCY 2048`, `TCP_RATE 1000`, `TCP_MAX 4000`): ~2 700 metadata/min, KRPC at its
cap, answered share falling 51 % → 43 % in 10 min, ~1 core. A packet-level study
found lookups running their whole 10 s budget, answers
p50 100 ms / p99 559 ms / 0.25 % after 1 s, a ~1.2 s single-row `mark_failed` in the collector,
announces lost after the announcer's own `get_peers`, and "accept-all" fake peers.

### 18.1 What changed

- **Lookup soft timeout and branch widening** (`MAGNETAR_DHT_LOOKUP_TIMEOUT_MS`, default 4000 since the production A/B in §18.5,
  `core::dht::lookup`): a lookup waits for at most 4 queries; one unanswered 1.5 s after it was
  **sent** turns *slow*: its slot goes to the next candidate and it no longer holds up the end of
  the walk (it is left out of the closest-8 test), but its answer is still used until the 4 s
  hard timeout (libtorrent's short timeout). A lookup has at most 8 queries out, slow ones
  included. The `get_peers` to the sampling node uses the same timeout: past it the lookup
  starts, and a late answer with peers still wins (the walk is dropped). Sampling, pings and
  bucket refreshes keep the 4 s timeout.
  *First build mistake, found live*: the soft timer started when a query joined the global pace
  queue, and the transaction was registered before the pace wait. With 1024 lookups the pace
  queue alone is seconds long, so nearly every query went "slow" before it left, lookups queued
  ever more, and the pending map (cap QPS × 4 s × 2) refused 350 k queries as `busy`
  (445 metadata/min instead of ~1 100). Now the timer runs from the send, and a transaction
  exists only once its datagram is on the wire (`Dht::query_then`); tests
  `the_soft_timeout_starts_at_the_send`, `the_pace_queue_does_not_fill_the_transaction_map`.
- **Early stop counts usable peers only** (bug): "enough peers" counted every `values` entry,
  also those of node-farm answers (ignored in the result) and non-global addresses (dropped
  before the fetcher), so one such answer could end a walk with nothing usable.
- **Status writes out of the collectors**: `no_peers` failures go to a writer task (≤ 500 rows
  or 1 s, one `UPDATE … FROM unnest(…)`); a hash listed `n` times ends as after `n` single
  writes (test `batched_failures_match_single_writes`). The old build at 1024 collectors
  exhausted the Postgres pool with single-row updates: 415 "pool timed out" warnings in 10 min,
  and triage batches failed with it.
- **Triage off the receive loop** (bug): the loop awaited each Postgres triage statement
  (mean 126 ms, up to 28 s measured), and meanwhile the engine's 10 000-sighting channel
  overflowed: 14 896 (old build) to 152 876 sightings dropped per 10 min, never even recorded.
  Batches now go to a triage task; when it is 16 batches behind, the current batch keeps
  growing (up to 100 000 sightings, then new ones are dropped and counted as
  `triage_dropped`), so the loop never waits on Postgres.
- **Announces after the seen filter** (bug, 0 rows `via = announce` in production): an announce
  with a peer for an already-seen hash moves the queued hash to the announce lane with that
  peer, hands the peer to a collection in flight (it goes first in the fetch), or goes to
  Postgres triage again (where the existing 10-min retry of a `failed` row now actually
  applies; before, the seen filter hid every announce from it for 6–12 h). A sighting of higher
  priority also moves a queued hash up (`FetchQueue::push`). `dht_seen.via` is set to announce.
- **Fake-peer reputation** in `core::metainfo` (no middleware, no database, no address ranges): a
  peer (`ip:port`) that accepts our BitTorrent handshake **for the hash** and then never sends
  its BEP 10 extended handshake gets a strike (two when its peer id starts with `-XT` or
  `cf-aa84-`, which only doubles a strike the behaviour earned); 3 strikes → skipped for 1 h;
  strikes are forgotten 1 h after the last one, verified metadata clears them; LRU of 50 000
  entries. Skipped peers do not use up the per-hash cap; a hash whose only peers are skipped
  fails as `fake_peers`.
- **Peers per hash** configurable (`MAGNETAR_DHT_PEERS_PER_HASH`, default 24 since §18.5, 1–64): the fetcher's
  cap and where a lookup stops.
- **Stats** (`DhtStats`, serde default, §10): `collected`, `from_source`, `looked_up`,
  `announce_fetches`, `announce_upgraded`, incoming queries per type, `fake_peers_skipped` /
  `_banned` / `_tracked`, `lookup_mean_ms`, `queries_per_lookup`, `lookup_slow_share` (over the
  rate window), and **answer share by node age**: queries to pool nodes < 5 min old, older ones,
  nodes not in the pool, and pool nodes asked again after answering a sample (`repeat`). The
  `dht` command's report had the same plus triage timings, and logged one line a minute with
  these rates (the command and the server's live `DhtStats` were removed in D156).

### 18.2 Measured (a laptop on the same fiber line, the usual crawler running alongside)

Release builds, `magnetar-server dht --mode aggressive --seconds 600` (the bounded command
D156 removed), fresh scratch database
each (bootstrap from the routers), UDP 17891–17894 (before) / 18891–18894 (after),
`QPS 1000`, `PEER_LOOKUPS 1024`, `FETCH_CONCURRENCY 2048`, `TCP_RATE 1000`, `TCP_MAX 4000`,
`PROBE off`, no UPnP. Runs are sequential, so DHT conditions differ between them by a few
percent.

| run | metadata/min | fetch success | collected/min | q/s sent | answered | queries/lookup | lookup mean | TCP attempts/success | open TCP mean / max | CPU (of a core) |
|---|---|---|---|---|---|---|---|---|---|---|
| old build (`ab51607`) | 1170 | 29.8 % | 6540 | 844 | 56.8 % | n/a | n/a | 16.8 | 702 / 1157 | 0.30 |
| first D93 build (timer before the pace wait) | 446 | 25.5 % | 5149 | 377 | 67.6 % | 25.8 | 5.9 s | 18.2 | 286 / 690 | 0.15 |
| timer fixed, triage still inline | 1025 | 29.9 % | 5679 | 803 | 56.8 % | 16.8 | 7.8 s | 17.2 | 621 / 1119 | 0.21 |
| D93 (triage in its own task), 12 peers/hash | 1031 | 29.8 % | 5561 | 794 | 58.8 % | 16.9 | 8.0 s | 17.4 | 594 / 1218 | 0.33 |
| D93 (triage in its own task), lookup timeout 4000 (no widening) | 1177 | 30.1 % | 6128 | 859 | 57.2 % | 15.2 | 7.9 s | 16.9 | 635 / 1154 | 0.28 |
| D93 (triage in its own task), 256 lookups | 568 | 30.4 % | 2492 | 979 | 46.7 % | 32.1 | 6.2 s | 18.4 | 344 / 472 | 0.20 |
| D93 (triage in its own task), 24 peers/hash | 1153 | 34.8 % | 5399 | 806 | 54.7 % | 17.5 | 8.2 s | 18.2 | 694 / 1307 | 0.23 |
| D93 (triage in its own task), 48 peers/hash | 1131 | 34.7 % | 5340 | 789 | 58.2 % | 17.9 | 8.5 s | 21.7 | 848 / 1525 | 0.21 |

The last change (the triage hand-off that never waits, below) came after these runs and was not
measured live; in the D93 runs triage took up to 5.3 s, 15.6 s and 27.9 s (busy disk shared with
the production database), and in the 4000 ms run 152 876 sightings were still dropped while the
loop waited for its 16-batch slack.

Old build: `marked_no_peers` 25 506, 415 pool-timeout warnings, 14 896 sightings dropped,
484 316 lookup queries refused by our own per-IP limit (1 q/s, D54) against 506 623 sent.

**Reading it.** At this setting the soft timeout does not raise throughput: the same build with
the timeout at 4000 ms (no widening) did as well or better (1 177 vs 1 031 metadata/min, 15.2 vs
16.9 queries per lookup, same ~8 s lookups). Lookups are bounded by the KRPC budget, not by
silent nodes. Only ~15 % of lookup queries go slow once the timer runs
from the send; the mean lookup stays ~8 s because each query first waits in the global pace
queue (1024 lookups × 4 queries at ~800 q/s ≈ 5 s per round), and sent queries per collected
hash stay ~8 (before 7.7). Fewer lookups (256) reach the KRPC cap (980 q/s) but collect less
(2 450/min, 32 queries per lookup, sampling starved, 5 283 hashes left queued): the per-IP limit
refuses fewer of their queries, so each walk sends more. What did help: **24 peers per hash**
(success 29.8 % → 34.8 %); 48 gives nothing more (34.7 %, 1 131/min) for more TCP (21.7 attempts per success, up to 1 525 connections open). The fixes for the pool exhaustion and the dropped sightings
remove losses that grow with load (production runs at 3× this rate).

**Answer share by node age** (the 51 % → 43 % question): in every run the overall share falls
over 10 min (e.g. 0.73 → 0.48), while pool nodes asked again after answering a sample keep
answering **94–97 %** throughout, and nodes in the pool for more than 5 min 0.64–0.84. The fall
comes from **young pool nodes** (0.73 → 0.35): contacts learned from answers, most of which never
answer. So it is not the same nodes rate-limiting us; it is the pool filling with dead contacts
and lookups seeding from them. Not changed here (candidates: prefer nodes that answered when
seeding lookups, or only pool nodes that answered once).

**Not verified**: the effect at production settings (QPS 3000, 2048 lookups) and over hours;
whether the fake-peer skips reach the ~10 % of accepted handshakes the study saw (skips in
10 min: 223, 381, 74, 305, 300 attempts in the five final runs, against ~180 k TCP attempts; 334–475 peers reached 3 strikes per run).

### 18.5 Production A/B and new defaults (2026-10-27)

Production server on the fiber line (QPS 3000, 2048 lookups, FETCH_CONCURRENCY 2048, TCP_RATE
1000, TCP_MAX 4000), 10 minutes per run, all runs within the same two hours on the production
database. Metadata stored per minute at the end of each run and the fetch success rate:

| build | lookup timeout | peers per hash | metadata/min | fetch success |
|---|---|---|---|---|
| old (`ab51607`) | 4 s (fixed) | 12 (fixed) | ~1 690 | 23 % |
| new | 1.5 s | 24 | ~1 340 | 25 % |
| new | 4 s | 24 | 1 800 → 2 160 | 26 % |
| new | 4 s | 12 | ~1 750 | 23 % |

At this load the 1.5 s timeout loses a fifth to a half of the output, and 24 peers beat 12, so
the defaults became `MAGNETAR_DHT_LOOKUP_TIMEOUT_MS=4000` and `MAGNETAR_DHT_PEERS_PER_HASH=24`.
The same old build stored ~2 700/min the night before: the DHT varies a lot by hour, so only
compare runs made close together.

## 19. Lookup seeds from nodes that answer (D95, 2026-10-27)

§18.2 found that the falling answer share is pool dilution: young pool nodes, learnt from
answers, mostly never answer (0.73 → 0.35 in 10 min), while nodes asked again after answering
keep answering 94–97 %. Lookups are bounded by the KRPC budget, so every query to a silent node
costs throughput. This section tracks responsiveness in memory and uses it when choosing whom a
lookup asks.

### 19.1 What changed (`core::dht::{pool, lookup, engine}`)

- **Per-node responsiveness in the pool**: every query of ours to a pool node (lookup, sample,
  ping, refresh) updates `heard` (last answer, error replies included) and `silent`
  (unanswered queries in a row, reset by an answer). Two fields per entry, no new structure.
  A query the walk drops while it waits counts as a silence once it waited the lookup timeout.
  Without that, a walk that ended on its soft timer (equal to the hard one by default) won the
  race against the hard timeout, and the silence was lost (seen as a flaky test).
- **Tiers** (`pool::Tier`): *fresh* = answered within 15 min and not silent since; *unknown* =
  never asked, or answered long ago; *struck* = silent at least once since its last answer;
  *dead* = never answered and silent `DEAD_AFTER` = 2 times. A dead node is dropped from the
  pool and its address goes into a FIFO set (pool cap / 4, 1 024–262 144 addresses, ~2–6 MB
  at most), so answers naming it again do not re-add it, and walks do not add it as a
  candidate. An answer from a remembered address removes it from the set. A node that ever
  answered is never dead, only struck (the sampler's own 3-silences rule still applies to it).
- **Seeds** (`Dht::lookup_seeds`, `lookup::rank_seeds`): the 64 closest pool contacts plus the
  16 closest of each routing table. Dead ones are left out. Contacts our per-IP limit (D54)
  would refuse right now (`PerIp::available`, no state change) go last, struck ones before
  those, and otherwise distance decides. The best 16 are taken.
- **Inside the walk**: the window (16 closest) and the end test (8 closest answered) stay by
  distance. Among the window's untried candidates, rate-limited and struck ones are asked after
  the others. Dead contacts named in answers are skipped (`lookup_dead_skipped`).
- **Stats**: `EngineStats` gains `lookup_answered`, seeds by tier, `lookup_dead_skipped`, and
  pool `dropped_dead` / `dead_known`. `DhtStats` (serde default) gains
  `lookup_answered_share`, `lookup_seeds_fresh_share` and `queries_per_stored` (`get_peers`
  sent per torrent stored) over the rate window, plus `pool_dropped_dead` and
  `lookup_dead_skipped`. The `dht` report had the same in `peers`, and the minute log line showed
  the lookup answer share and the fresh-seed share (report and server-side `DhtStats` removed in
  D156).

**Rejected after measuring: "fresh first."** The first build ordered seeds and the walk's
queries by tier (fresh, unknown, struck). Live, against `main` in the same hour on the direct line, it
stored **903 and 944 metadata/min against 1 196–1 355** (−21 to −28 %) even though the answer
share rose to 0.78–0.81 and held through the run. Walks went to nodes that answer but sit
further from the hash: peers were found for 58–64 % of hashes (main 62–63 %, V1 69–70 %).
Without the per-IP key it was worse still: behind a consumer router, every seed was fresh, the concurrent
lookups asked the same few nodes, and our own 1 q/s limit refused 3.2 queries per query sent
(main 0.76). So only negative evidence (struck, dead, rate-limited now) moves a contact back.

### 19.2 Measured (a laptop on the direct fiber line, the usual crawler running alongside)

Release `dht --mode aggressive --seconds 600` (the command D156 removed), a fresh scratch
database each on the test Postgres,
UDP 17891–17894 (`main` at `3bdde50`) / 18891–18894 (branch), `QPS 1000`, `PEER_LOOKUPS 1024`,
`FETCH_CONCURRENCY 2048`, `TCP_RATE 1000`, `TCP_MAX 4000`, `PROBE off`, no UPnP. Runs are
interleaved, 10:03–11:18 local, all after the laptop moved to the direct line and the production
crawler restarted at QPS 3000 / 2048 lookups (≈ 09:58). A `main` run spanning that moment was
discarded. *tier-first* = first build (§19.1, rejected), *V1* = as committed. CPU = share of one
core. Answer share "first → last" is per minute. "young" is pool nodes < 5 min old over the run
(last minute in brackets). Refused = queries our per-IP limit refused per query sent.

| run (start) | build | metadata/min | fetch success | answered (first → last) | young (last min) | old | unpooled | repeat | found peers | queries/lookup | lookup mean | lookup answered | get_peers/stored | refused/sent | q/s | CPU |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 10:03 | tier-first | 903 | 29.8 % | 0.81 (0.81 → 0.83) | 0.77 (0.70) | 0.91 | 0.82 | 0.96 | 57.7 % | 12.2 | 9.3 s | 0.57 | 51.1 | 0.21 | 770 | 0.37 |
| 10:14 | main | 1 196 | 30.9 % | 0.58 (0.71 → 0.52) | 0.55 (0.41) | 0.70 | 0.78 | 0.95 | 62.8 % | 15.8 | 8.2 s | – | 41.8 | 0.85 | 838 | 0.36 |
| 10:25 | tier-first | 944 | 30.2 % | 0.78 (0.81 → 0.78) | 0.74 (0.65) | 0.91 | 0.80 | 0.97 | 63.5 % | 13.2 | 9.1 s | 0.57 | 51.1 | 0.20 | 804 | 0.33 |
| 10:36 | main | 1 355 | 35.0 % | 0.58 (0.74 → 0.49) | 0.55 (0.36) | 0.69 | 0.78 | 0.95 | 63.0 % | 16.2 | 8.0 s | – | 37.8 | 0.87 | 856 | 0.37 |
| 10:47 | V1 | 1 234 | 31.7 % | 0.63 (0.77 → 0.59) | 0.59 (0.49) | 0.77 | 0.77 | 0.95 | 69.8 % | 11.5 | 9.0 s | 0.47 | 39.3 | 0.20 | 818 | 0.37 |
| 10:58 | main | 1 291 | 32.9 % | 0.60 (0.73 → 0.53) | 0.57 (0.42) | 0.73 | 0.79 | 0.96 | 62.2 % | 15.8 | 8.1 s | – | 38.9 | 0.90 | 841 | 0.29 |
| 11:08 | V1 | 1 255 | 31.9 % | 0.64 (0.75 → 0.56) | 0.61 (0.45) | 0.77 | 0.77 | 0.95 | 68.8 % | 11.4 | 9.0 s | 0.46 | 38.5 | 0.22 | 805 | 0.30 |

V1 dropped 16.5–16.7 k pool nodes as dead per run (of ~750 k) and skipped 4.3–10.6 k dead
candidates in walks. RSS peak 342–382 MB in every run. Three earlier runs behind the consumer router
(09:32–09:41, QPS 300) were all stopped by the router latency guard within 37 s–5 min and are
not compared.

**Reading it.** V1 does **not** raise throughput at this setting: 1 234 and 1 255 metadata/min
against 1 196, 1 355 and 1 291 for `main` in the same 75 minutes (−3 % on the means, inside
`main`'s spread). What it changes is how lookups spend their queries: 28 % fewer queries per
lookup (11.4 vs 15.8–16.2), peers found for 69–70 % of looked-up hashes instead of 62–63 %
(7.8–7.9 peers vs 7.2–7.3), a quarter of the per-IP refusals, and 10–20 % fewer timeouts. The
same number of `get_peers` per stored torrent (38.5–39.3 vs 37.8–41.8). But lookups last longer
(9.0 s vs 8.0–8.2 s). In `main`, a refused query fails instantly and drops out of the window,
so walks end sooner on whatever is left. At 1 024 concurrent lookups, collected hashes per
minute is about concurrency ÷ lookup time, so V1 collects ~9 % fewer hashes and gains that back
in hit rate. The answer share still falls during a run (0.75–0.77 → 0.56–0.59, against
0.71–0.74 → 0.49–0.53), because dead nodes are only known after two silences. Young pool nodes
end at 0.45–0.49 instead of 0.36–0.42.

**Not verified**: production settings (QPS 3000, 2048 lookups) and runs longer than 10 min
(the dead set fills over hours); whether more concurrent lookups turn V1's cheaper lookups into
throughput (the next thing to try: `PEER_LOOKUPS` above 1024 at the same QPS, KRPC was at
~80 % of its cap in every run); a rate for a consumer router (no complete run there that day).

### 19.3 Production A/B (2026-10-27, 12:15–13:17, direct fiber)

Production server and database, QPS 3000, FETCH_CONCURRENCY 2048, TCP_RATE 1000, TCP_MAX 4000,
24 peers per hash, 4 s lookup timeout; crawl workers running alongside; 10 minutes per run,
interleaved. Torrents stored in 10 minutes (answer share in the last minute):

| start | build | lookups | stored | answered |
|---|---|---|---|---|
| 12:15 | main (`1e8f744`) | 2048 | 14 031 | 0.41 |
| 12:26 | D95 | 2048 | 15 036 | 0.45 |
| 12:36 | main | 2048 | 14 726 | 0.42 |
| 12:47 | D95 | 2048 | 15 785 | 0.46 |
| 12:57 | D95 | 4096 | 15 949 | 0.50 |
| 13:07 | main | 4096 | 14 323 | 0.42 |

D95 won every pair: +7 % at 2048 lookups, +11 % at 4096. At this load it pays off (in the
1024-lookup runs above it did not). 4096 lookups with D95 gave only ~3 % more than 2048 and
pushed CPU to 0.8–0.9 of a core, with the KRPC rate falling to ~2 100–2 400 q/s, so production
stays at 2048. D95 went into production after this run.

## 20. More cores, more virtual nodes (D106, 2026-10-28)

Question: production at `QPS 3000` / 4 nodes used ~0.9 core, and at 4 096 lookups the sent rate
fell from ~2 800 to ~2 100–2 400 q/s. Was some part of the crawler bound to one core, and how far
does it scale on the direct fiber line once that is fixed?

### 20.1 Profile: nothing was bound to one core; the pace lost its turns

Tools: `perf` 7.2.11 (installed for this, `perf record -F 999 -g -p` on the release `dht`
command, line tables kept), per-thread CPU from `/proc/<pid>/task/*/stat` every 10 s, and a new
loopback bench (`tests/it/dht_bench.rs`, ignored by default).

- **Live, `main`, 4 nodes, `QPS 3000`, 4 096 lookups** (fresh scratch database, probe on): 0.6–1.0
  core over 12 tokio workers; the four busiest threads within ~10 % of each other, none above
  ~0.15 core. Flat profile (20 s, 13 086 samples): kernel 32 % (UDP/TCP syscalls, the USB NIC's
  `xhci` ring, conntrack), malloc/free 16 %, blocklist screen + classifier + Unicode
  normalisation 15 %, **DHT engine and lookups 13 %** (`Pool::closest` 0.7 %, `PerIp::available`
  1.2 %, the lookup loop ~3 %), tokio 5 %, SHA-1/SHA-256 5 %; no symbol above 5.3 %, and futex
  calls were rare (~600/s, mostly idle workers parking). The single engine mutex was not the
  bottleneck at this load.
- **Live, `main`, `QPS 5000`, 4 096 lookups, probe off**: 2 659 q/s sent (53 % of the cap) at
  0.76 core. Sampling was paused (D62 backpressure) for 207 of 300 s and got 0.8 % of the
  queries; 45 767 lookups at 8.3 s means only ~1 270 lookups ran at a time — the other
  collectors waited for a free fetcher.
- **Loopback bench** (1 000 fake nodes, a quarter of the answers also name a silent address,
  15 s, no network, no pipeline): `main` sent **66–73 % of a 3 000 q/s cap** at 4 096 lookups
  with the busiest thread at 0.05–0.06 core — the live symptom, with no network and no CPU
  limit. Cause: the D54 pace was a GCRA schedule; each query reserved a send instant, and a
  lookup that ended dropped its queued queries, whose instants then went unused. At 8 192
  lookups / 10 000 q/s `main` sent 25 % of the cap and filled the transaction map (500 k
  `busy`).

### 20.2 What changed (`core::dht::{engine, limiter, budget, lookup}`)

- **One shard per virtual node**: socket, receive task, routing table and transaction map
  behind its own lock. Shared state is split by use: the crawl pool (one lock, short sections),
  the per-IP limit in 16 shards by address (`IpLimits`: an address always maps to the same
  shard, so 1 q/s per IP holds exactly), the brake (sent/answered counted in atomics, folded
  once a second), votes, external address and filter (`RwLock`), token secrets, peer store,
  response caps. No two locks are held at once except when the external address changes.
- **Global pacer** (`limiter::Pacer`): a FIFO of senders (a tokio semaphore) refilled every
  2 ms at the cap (half while braked). A waiter takes a permit only when its turn comes; a
  dropped waiter leaves the queue and its turn goes to the next one. Everything earned in a
  tick goes to the waiters (capping first lost ~15 % of the rate when a tick came late on a
  busy runtime); only unused permits are trimmed to two ticks' worth, so an idle pacer banks no
  burst. The total cap is one pacer over every shard. The fetcher's TCP attempt pace keeps the
  old `Pace` (not changed here).
- **Budget split in one place** (`dht::budget::SampleBudget`): the D62 `share` (backpressure)
  and a new `priority` share (`MAGNETAR_DHT_SAMPLE_PRIORITY`, default 0 = unchanged): the
  sampler spaces itself at `qps × share × priority` and sends ahead of the queue, charged to the
  pacer (`Pacer::take_ahead`), so the total still holds. Setters: `Dht::set_sample_share`,
  `Dht::set_sample_priority`. A balancer only needs those (or `SampleBudget::next_slot`).
- **Up to 32 virtual nodes** (`MAGNETAR_DHT_NODES` 1–32, first port ≤ 65504); ids beyond the 8
  BEP 42 prefixes reuse the `r` values in order (§3.3). `MAGNETAR_DHT_QPS` up to 20 000.
- **Lookup loop**: a send report (which only starts a soft timer) no longer rebuilds the walk's
  window and re-reads the per-IP limits.
- D95's ranking is unchanged (`lookup_seeds`, `rank_seeds`, tiers, dead set).
- Defaults unchanged; no new per-entry memory (worker profiles unaffected).

### 20.3 Loopback bench, `main` against this build

`DHT_BENCH_*` as in the file header, 15 s, release, the same machine (the usual crawler and
another test crawler running). CPU = crawler threads only.

| nodes / cap / lookups | build | sent q/s (of cap) | answered/s | lookups/s | CPU (busiest thread) | UDP receive-buffer drops |
|---|---|---|---|---|---|---|
| 4 / 3 000 / 4 096 | main | 1 973 (66 %) | 1 063 | 330 | 0.36 (0.05) | 1 098 |
| 4 / 3 000 / 4 096 | D106 | 3 000 (100 %) | 1 291 | 369 | 0.43 (0.06) | 384 |
| 4 / 5 000 / 4 096 | main | 3 484 (70 %) | 1 649 | 340 | 0.56 (0.07) | 3 290 |
| 4 / 5 000 / 4 096 | D106 | 4 601 (92 %) | 2 110 | 362 | 0.54 (0.07) | 2 587 |
| 8 / 10 000 / 8 192 | main | 2 508 (25 %, 500 k busy) | 382 | 2 159 | 1.49 (0.19) | 22 885 |
| 8 / 10 000 / 8 192 | D106 | 9 467 (95 %) | 3 277 | 725 | 1.04 (0.13) | 5 073 |
| 8 / 20 000 / 8 192 | D106 | 18 503 (93 %) | 7 793 | 981 | 1.82 (0.23) | |
| 16 / 20 000 / 8 192 | D106 | 18 629 (93 %) | 7 227 | 975 | 2.04 (0.26) | |
| 16 / 40 000 / 16 384 | D106 | 24 601 (62 %) | 4 562 | 1 405 | 2.38 (0.30) | |

At 40 000 the fake network (6 threads) and the loopback socket buffers stop keeping up, not the
crawler; no thread of the crawler ever passed 0.3 core.

### 20.4 Live ramp on the direct fiber line (2026-10-28, 01:12–04:04)

Release `dht --mode aggressive --seconds 600` (the command D156 removed), a fresh scratch
database each on the test Postgres, UDP
47891+ (`main` = `b519486`) / 48891+ and 49891+ (this build: `6bafe50`, from 02:23 `3f50861`,
the same engine plus the sampler priority option), probe on, no UPnP, `FETCH_CONCURRENCY 2048`,
`TCP_MAX 4000` (8000 with `TCP_RATE 2000`). `ip route get 1.1.1.1` showed the fiber source
address before every run. The production crawler (`QPS 3000`, 4 nodes, `TCP_RATE 1000`) ran on
the same line the whole time, and until ~02:50 another 10-minute test crawler (`QPS
3000`, 4 nodes) too. CPU = this process, mean over the run / highest 10-s sample; the
busiest tokio worker never had more than ~0.3 core. "Sample queries" = `sample_infohashes`
share of all queries sent.

| start | build | nodes | QPS | lookups | TCP rate | metadata/min | hashes/min | collected/min | answered | sent q/s (of cap) | sample queries | sampling paused | TCP attempts/s | fetch success | CPU (cores) | RSS MB | conntrack max | 1.1.1.1 connect median / max |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 01:12 | main | 4 | 3000 | 2048 | 1000 | 2925 | 12852 | 11945 | 0.48 | 2714 (90 %) | 0.9 % | 192 s | 949 | 32.4 % | 0.95 / 1.31 | 572 | 566k | 15 / 17 ms |
| 01:22 | D106 | 4 | 3000 | 2048 | 1000 | 3356 | 13619 | 13392 | 0.47 | 2993 (100 %) | 0.9 % | 54 s | 1042 | 33.1 % | 0.99 / 1.30 | 571 | 559k | 15 / 16 ms |
| 01:32 | D106 | 8 | 3000 | 2048 | 1000 | 3186 | 13365 | 13175 | 0.47 | 2996 (100 %) | 0.8 % | 0 s | 1041 | 32.0 % | 0.93 / 1.25 | 539 | 575k | 15 / 22 ms |
| 01:43 | main | 4 | 3000 | 2048 | 1000 | 3188 | 13216 | 13039 | 0.48 | 2791 (93 %) | 0.9 % | 202 s | 1024 | 32.1 % | 1.04 / 1.35 | 569 | 555k | 15 / 19 ms |
| 01:53 | D106 | 8 | 5000 | 2048 | 1000 | 3104 | 13225 | 12252 | 0.45 | 3674 (73 %) | 0.6 % | 574 s | 1021 | 32.6 % | 0.89 / 1.36 | 573 | 553k | 15 / 28 ms |
| 02:03 | D106 | 16 | 8000 | 2048 | 1000 | 3242 | 13688 | 12898 | 0.45 | 3937 (49 %) | 0.6 % | 588 s | 1048 | 32.3 % | 0.95 / 1.31 | 617 | 424k | 15 / 16 ms |
| 02:13 | main | 4 | 3000 | 2048 | 1000 | 3196 | 13363 | 13073 | 0.48 | 2799 (93 %) | 1.0 % | 150 s | 1030 | 32.1 % | 0.90 / 1.23 | 589 | 392k | 15 / 16 ms |
| 02:23 | D106 | 16 | 8000 | 4096 | 1000 | 3181 | 15035 | 13227 | 0.44 | 3936 (49 %) | 0.7 % | 580 s | 1051 | 31.8 % | 0.87 / 1.52 | 563 | 439k | 15 / 15 ms |
| 02:33 | main | 4 | 3000 | 2048 | 1000 | 3206 | 13374 | 13121 | 0.48 | 2801 (93 %) | 0.8 % | 0 s | 1037 | 32.0 % | 0.78 / 0.93 | 546 | 379k | 15 / 15 ms |
| 02:43 | D106 | 16 | 12000 | 8192 | 1000 | 3121 | 14700 | 13691 | 0.44 | 4025 (34 %) | 0.6 % | 575 s | 1054 | 31.4 % | 0.95 / 2.33 | 647 | 503k | 14 / 15 ms |
| 02:53 | D106 (priority 0.1) | 16 | 8000 | 4096 | 1000 | 3196 | 14838 | 13484 | 0.44 | 4001 (50 %) | 0.7 % | 572 s | 1047 | 31.3 % | 0.93 / 1.47 | 605 | 472k | 15 / 15 ms |
| 03:03 | D106 | 8 | 5000 | 4096 | 2000 | 6177 | 25503 | 24596 | 0.45 | 4994 (100 %) | 1.0 % | 112 s | 1966 | 32.6 % | 1.45 / 1.70 | 697 | 538k | 15 / 16 ms |
| 03:14 | main | 4 | 3000 | 2048 | 1000 | 3134 | 13194 | 12895 | 0.48 | 2795 (93 %) | 0.9 % | 0 s | 1024 | 31.7 % | 0.73 / 1.13 | 542 | 478k | 14 / 15 ms |
| 03:24 | main | 8 | 5000 | 4096 | 2000 | 5474 | 22487 | 22149 | 0.45 | 4566 (91 %) | 1.0 % | 94 s | 1734 | 32.2 % | 1.51 / 1.81 | 770 | 515k | 14 / 15 ms |
| 03:34 | D106 | 16 | 8000 | 4096 | 2000 | 6164 | 24664 | 23727 | 0.42 | 6918 (86 %) | 0.7 % | 562 s | 1981 | 33.1 % | 1.82 / 2.11 | 814 | 605k | 15 / 15 ms |
| 03:44 | main | 8 | 5000 | 4096 | 2000 | 5608 | 22447 | 22092 | 0.46 | 4496 (90 %) | 0.9 % | 59 s | 1724 | 33.2 % | 1.49 / 1.82 | 759 | 523k | 14 / 15 ms |
| 03:54 | D106 | 8 | 5000 | 4096 | 2000 | 6098 | 24787 | 24293 | 0.45 | 4995 (100 %) | 0.9 % | 101 s | 1946 | 32.3 % | 1.44 / 1.72 | 764 | 540k | 14 / 15 ms |

No run met the latency guard (two connect times to 1.1.1.1 above 0.1 s) or the D66 probe brake;
the highest connect time measured was 28 ms. Conntrack peaked at 605 k of 4 M.

**Reading it.**

- **At `TCP_RATE 1000` the engine is not the limit**: TCP connection attempts sit at the cap
  (949–1 054/s) in every run, and metadata/min stays at ~3 100–3 350 whatever the KRPC side does.
  `main` 4 / 3000: 2 925, 3 188, 3 196, 3 206, 3 134; this build 4 / 3000: 3 356; 8 / 3000:
  3 186; 8 / 5000: 3 104; 16 / 8000: 3 242 and 3 181; 16 / 12000 with 8 192 lookups: 3 121. This
  build sends the full cap at 3 000 (2 993–2 996 q/s against `main`'s 2 714–2 801); above that,
  2 048–8 192 collectors wait for a free fetcher, lookups fall to ~13 k/min and the KRPC rate to
  ~3 700–4 000 q/s, and D62 backpressure pauses sampling for most of the run.
- **With `TCP_RATE 2000` (`TCP_MAX 8000`, 4 096 lookups) metadata/min doubles**: this build
  6 177 and 6 098 at 8 / 5000, 6 164 at 16 / 8000; `main` at 8 / 5000 5 474 and 5 608, interleaved.
  Here the engine matters: `main` sends 90–91 % of the cap (lost pace turns) and reaches only
  1 724–1 734 TCP attempts/s, this build sends 100 % and reaches 1 946–1 981/s, +10–13 %
  metadata. 16 nodes and 8 000 q/s add nothing over 8 / 5000 (TCP-bound again). CPU 1.4–1.8
  cores, RSS 700–810 MB, latency unchanged (14–16 ms median).
- **More virtual nodes** (8, 16) gave nothing measurable on a fresh identity: sampling is not
  the scarce input here (the queue is full, sampling paused 560–590 s in the 16-node runs), and
  passive capture needs an identity that has been in other nodes' routing tables for a while
  (incoming `get_peers` ~6/s in these runs). Sampling already gets all it can use.
- **Sampler priority** (`0.1`, 16 / 8000): no change (3 196); backpressure paused sampling for
  572 s, so the reserved share was unused most of the run. It is a mechanism for a balancer, not
  a gain by itself on this line.
- Sampling share of all queries is ~1 % in every run; each answered sample yields ~9 hashes and
  each hash costs ~16 `get_peers` in its lookup, so hashes per minute are set by lookups, and
  stored torrents by TCP attempts.

**Recommended production settings on the fiber line** (this build): `MAGNETAR_DHT_NODES=8`,
`MAGNETAR_DHT_QPS=5000`, `MAGNETAR_DHT_PEER_LOOKUPS=4096`, `MAGNETAR_DHT_TCP_RATE=2000`,
`MAGNETAR_DHT_TCP_MAX=8000`, `MAGNETAR_DHT_FETCH_CONCURRENCY=2048`, `MAGNETAR_DHT_SAMPLE_PRIORITY`
unset. Expected ~6 000 metadata/min on a scratch database (production deduplicates against 6 M+
stored torrents, so its stored/min is lower) for ~1.5 cores. `NODES 4` is as good in these runs;
8 costs nothing measurable. Not for a line with a consumer router.

**What limits next**: `MAGNETAR_DHT_TCP_RATE` (its configured maximum is 2 000; metadata/min
followed it 1:1 here), then fetch quality (68 % of hashes with peers fail; ~85 % of TCP
attempts never connect). The KRPC engine sends ≥ 93 % of 20 000 q/s on loopback at ~2 cores,
so it is several times ahead of what the line and the fetcher use.

**Not verified**: production (6 M rows, long-lived identity, real passive capture) with these
settings; runs longer than 10 minutes; `TCP_RATE` above 2 000 (config max); a consumer
router; small worker machines with this build (no memory use was measured on them); 32 virtual nodes live (16 was the largest run).

### 20.5 Fix: the sampler on a small pool, and the fake DHT's blind spot (D108, 2026-10-28)

CI failed once after D106 on `dht_fake_network::crawler_samples_captures_and_collects_peers`:
"sampled 26 of 30", pool 11, `sent_sample_infohashes` 11, `sent_find_node` 7 989 (the whole
400 q/s for 20 s), `repeat_sent` 7 972. Two separate causes.

- **The test's fake network had a blind spot** (why hashes were missing). A dump of every
  routing table in a failing run (reproduced ~1 in 40 on a `current_thread` runtime): the fake
  nodes knew only the two bootstrap nodes, the client and the crawler. A fake node only learns
  its address from 3 voters and had 2 (its bootstrap nodes), so it queried read-only (BEP 43
  `ro=1`, §3.3) and nobody put it in a routing table. The only table naming every fake node was
  the client's, which had heard from all twelve, and that table holds 8 per bucket. In the dump,
  10 of the 12 ids shared a bucket of the client's table, so 2 nodes were in no table at all. No
  crawler could find them: the 4 hashes stored only on those two were never sampled. The odds
  depend on the random ids (≥ 10 of 12 in one bucket ≈ 2 %) and on timing, not on the engine.
  `b519486` passed 70/70 runs of the same dump harness, this build failed 2 of ~55, so D106 did
  not measurably change them; the "8/8 on 2 cores" seen before was not captured with its
  failure text. Fix: the fake nodes start with a known address (`EngineConfig::identity`, as a
  node that has run before), so they answer and query as full nodes and spread into each
  other's tables. The test now checks first that every fake node is in some table
  (`assert_connected`) and also runs on a `current_thread` runtime.
- **The sampler re-asked the same few nodes on every pace turn** (the `find_node` flood, real,
  older than D106). When no pool node was due, the sampler took a pace turn and then sent a
  `find_node` to a random pool node: with 11 nodes, 400 q/s at the same 11. In production the
  per-IP limit (1 q/s) refused nearly all of these, but only after the turn was taken, and the
  grow attempts (one per turn) always took the per-IP token before a due node's retry (every
  2 s) could: on a fresh worker that knows a handful of nodes, sampling stalled. New test
  `dht_shards::the_sampler_does_not_hammer_a_small_pool` (6 nodes, per-IP 1 q/s, one thread,
  5 s), before the fix: **0** samples, 36 `find_node`, 1 746 `rate_limited`; after: 6 samples
  (every node), 18 `find_node`, 0 `rate_limited`.

  Now (`Dht::sampler_pick`): the sampler chooses its query **before** it takes a pace turn,
  and takes one only for a query that can go out — a due node with a per-IP token free (a
  limited one is due again in 1 s), else a pool node not asked for more nodes within
  `GROW_REASK` (10 s) with a token free; otherwise it waits for the next due node (≤ 250 ms;
  500 ms while nothing is known). The total cap, the per-IP limit, `share` and `priority` are
  unchanged; on a large pool (production) something is nearly always due, so nothing changes
  there.
- **Test harness**: the minimal fake node of `tests/it/dht_shards.rs` sorted its whole table
  for every query; in a debug build on 1–2 cores that starved the runtime it shares with the
  crawler, and the D106 tests there (rate cap, lookup time, sampler priority) failed under
  `taskset -c 0,1`. It now selects the 8 closest without a full sort.

Verification: the crawler test (both runtimes) passed 10/10 under `taskset -c 0`, `-c 0,1` and
on all 12 cores, the whole `it` binary 2/2 under each, and the one-thread variant 150/150.
Loopback bench (release, 15 s, `main` = `f829573` interleaved with this build on the same
machine, load average 13–22 from other work, so lower than §20.3):

| nodes / cap / lookups | build | sent (of cap), each run |
|---|---|---|
| 4 / 3 000 / 4 096 | main | 94 %, 90 %, 88 %, 88 %, 91 % |
| 4 / 3 000 / 4 096 | D108 | 89 %, 89 %, 91 %, 91 %, 100 % |
| 8 / 10 000 / 8 192 | main | 21 % (busy 487 k), 93 % |
| 8 / 10 000 / 8 192 | D108 | 91 %, 94 %, 19 % (busy 540 k), 22 % (busy 656 k) |

The 8 / 10 000 runs are bimodal on both builds on this loaded machine: either ~93 % or the
transaction map fills (`busy`) and the rate collapses, as `main` before D106 did at that load
(§20.3). That is not caused by this change (it happens to `main` too) and was not chased here.
