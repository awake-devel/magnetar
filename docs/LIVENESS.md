# Seed checks (liveness) at scale

How the server keeps the seeder and leecher counts of every torrent current (ARCHITECTURE.md D45;
the protocols are D16). Crawl workers can take a share of these checks (docs/WORKERS.md). Research
notes: docs/research/bittorrent.md.

## Network load: read this first

Seed checks are on by default. The server asks **trackers only**. For torrents that no tracker
answers, a check can also walk the BitTorrent DHT, and every node asked can be a new entry in your
router's tables. On one small router, 12 DHT queries per second filled the route cache in 15 minutes
(README "Network load"). So the walks are off on the server (D162), and are left to the crawl workers,
whose line has a budget (docs/WORKERS.md).

| Setting | Default | What it limits |
|---|---|---|
| `MAGNETAR_LIVENESS_LOCAL` | `true` | whether the server checks torrents itself. `false` leaves the checks to the workers |
| `MAGNETAR_LIVENESS_DHT` | server `false`, worker `true` | whether the checks walk the DHT at all |
| `MAGNETAR_LIVENESS_DHT_QPS` | `20` | walk queries and new tracker contacts per second, together. On a worker that crawls, both share `MAGNETAR_DHT_QPS` with the crawl, and the walks get at most this much of it |
| `MAGNETAR_LIVENESS_DHT_CONCURRENCY` | `32` | walks at once. The pace allows fewer: 5 at 20 queries/s |
| `MAGNETAR_LIVENESS_TRACKER_RPS` | `1` | requests per second to one tracker |
| `MAGNETAR_LIVENESS_TRACKER_CONCURRENCY` | `16` | trackers scraped at once |
| `MAGNETAR_LIVENESS_FALLBACK_TRACKERS` | `true` | whether torrents without a tracker are tried on three public ones |

The tracker contacts of the server also count in its budget of addresses, `MAGNETAR_NET_DESTS` and
`MAGNETAR_NET_FLOWS` (D150). On a small home line, `MAGNETAR_LIVENESS_DHT_QPS=1` paces them at 1 new
contact per second (an estimate, **UNVERIFIED** on a small router).

Turning the walks on for the server is possible (`MAGNETAR_LIVENESS_DHT=true`), but nothing then
limits the number of DHT nodes it contacts, only their rate. Do not do it on a home line.

A router health probe (`MAGNETAR_DHT_PROBE`) slows the pace down when connections become slow or
fail. It reacts only once the router already suffers, so do not rely on it alone. What to watch:
docs/WORKERS.md "Before you start".

## Who checks (D177, D178)

A **checker** is the server itself or a crawl worker. All of them take due torrents from the same
schedule, and a torrent is with one checker at a time.

- The server's own checks run when `MAGNETAR_LIVENESS_LOCAL` is true **and** the database
  setting `liveness.enabled` (changed with SQL, docs/CONFIG.md "Settings stored in the database") is not
  `false`. Both mean the same: they stop only the server's own batches. Workers, the "Check" button, the boosts, the pruning and the
  totals go on.
- A torrent that lists no tracker can only be answered by the DHT. A checker **without DHT** that gets
  no answer for one has learned nothing: no miss is recorded. The torrent is marked `dht_only`, stays
  due where it was, and is from then on only given to checkers with DHT. A listing that names a tracker
  clears the mark, and so does an answer of a public tracker.
- With the defaults and no worker, torrents that no tracker knows stay "unknown". That is on purpose.

## What a check does

One batch (`MAGNETAR_LIVENESS_BATCH`, default 2000 infohashes):

1. **Claim** the due torrents from the `liveness` table, lane by lane: opened (detail page) > matches a
   saved search > shown in search results > never checked (newest first) > the rest (earliest due
   first). The query is one range scan of the index `(dht_only, lane, due_at)` per lane and stops at
   the batch size. The claim writes one row in `liveness_leases` per batch, at most 5,000 torrents each,
   and does not touch the torrents. A batch of the server is reserved for 30 minutes.
2. **Trackers.** Hashes are grouped by tracker (`udp://host:port`, or the full http(s)
   announce URL). Each tracker gets full packets of 74 hashes (BEP 15; 50 per HTTP GET,
   BEP 48), at most `MAGNETAR_LIVENESS_TRACKER_RPS` requests per second (default 1), and up to
   `MAGNETAR_LIVENESS_TRACKER_CONCURRENCY` trackers are scraped at once. The scraper lives as
   long as the process: per tracker one UDP socket, its address (looked up again after 1 h)
   and its connection id (reused for 60 s, as BEP 15 allows), so a busy tracker sees one
   connect a minute. A tracker that fails (timeout, error action, HTTP error, bad answer) is
   skipped for 2 min, doubling per failure in a row up to 6 h; while it backs off its hashes
   count as unanswered for it. An HTTP scrape answer is read in chunks up to 256 KiB and
   decoded only if it holds at most 4096 bencode values (D111); a larger one fails the tracker
   like any bad answer, without being buffered.
3. **Torrents without a tracker** (two thirds of the index when this was measured) are scraped
   on the trackers their magnet links get (`magnet::DEFAULT_TRACKERS`: opentrackr, stealth.si,
   torrent.eu.org), unless `MAGNETAR_LIVENESS_FALLBACK_TRACKERS=false`. Those answers only count
   when they report seeders: zero from a tracker the torrent never named means "not registered
   there", not "dead".
4. **DHT** (`MAGNETAR_LIVENESS_DHT`, BEP 33) only for hashes no tracker answered usefully,
   at most `MAGNETAR_LIVENESS_DHT_CONCURRENCY` walks at once (default 32), each at most 10 s.
   Every query waits for the shared pace, and only as many walks run as the pace can feed
   (rate × 10 s ÷ 40 queries, at least 1: 5 walks at 20 queries/s, D109). A hash
   goes to the DHT as soon as its last tracker is done, so walks overlap the scrapes. Walks
   start from a cache of 4096 nodes that answered earlier walks (the closest to the target
   first). A node that does not answer leaves the cache. The bootstrap routers are asked too while the
   cache holds fewer than 64 nodes; their names are looked up again after an hour, after 5 minutes when
   none of the addresses answered, and 30 s after a lookup that failed (D157). A walk ends when the 8
   closest nodes answered (BEP 5's K).
5. **Store** (D180): one update per torrent, with the counts, the next due time, the streaks, and a
   history point when one is due. A check that got no answer at all is a **miss** (D176): the counts
   stay, so an outage of a big tracker does not wipe seeders from search results.

A torrent that **nobody could be asked about** was not checked: the budget of addresses was used up, or
there was no room for a DHT walk. No miss is recorded, and it stays due. A worker gives such torrents
back and waits a minute before the next lease.

Results count once, and only for torrents the checker holds. A worker whose lease ended may still
answer, for an hour, unless somebody else has the torrent by then. A worker that already holds 10 times
what it asks for, and at least 10,000 torrents, gets no more until it answers or its leases end.

Batches run back to back while a full batch is due; otherwise the loop sleeps
`MAGNETAR_LIVENESS_INTERVAL_SECS` (default 60).

### Which addresses are contacted (D112)

Tracker URLs come from Nostr events and DHT `nodes` from other peers, so a hostile publisher
or node could aim checks at the home router, Postgres on 127.0.0.1, a tailnet service or any
LAN host. Every target is checked against one policy (`netaddr::is_public`: no loopback,
RFC 1918, 100.64/10 CGNAT/Tailscale, link-local, ULA fd00::/8 and the rest of fc00::/7,
multicast, documentation, benchmarking or reserved ranges, and no IPv4-mapped, NAT64 or 6to4
address carrying one of those) on the address actually connected to, after DNS. Our own
public addresses are refused too: this host's public interface addresses and the /64 of each
public IPv6 one (where the other LAN hosts live), the WAN address the DHT crawler or UPnP
learns, and `MAGNETAR_OWN_ADDRS`. Any IPv4 spelling a resolver accepts (`127.1`,
`2130706433`, `0x7f.0.0.1`, a trailing dot) counts as the address it spells.

- HTTP trackers: an IP-literal host is checked before the request; a name goes through a DNS
  resolver that keeps only public addresses, so the connect goes to a checked one. Up to 3
  redirects are followed, each hop checked the same way (a 4th, or a hop to a refused
  address, is a failed scrape). No proxy is used: a proxy would resolve the name itself, past
  the check, so `HTTP_PROXY`/`HTTPS_PROXY` do not apply to scrapes.
- UDP trackers: the name is resolved through the policy and the socket is connected to the
  checked address.
- DHT walks: seeds and every `nodes` entry are checked before a query is sent; the node cache
  only holds nodes that passed.
- At ingest, trackers with a non-public IP literal (in any spelling) or a `localhost` name are
  not stored, so workers never lease them either.

A refused tracker fails like an unreachable one (`Error::Refused`) and backs off. There is no
setting to allow private targets; only in-process tests use a loopback seam.

The server container on the Docker bridge has only private interface addresses, and it runs no DHT
crawler (D156), so it has no DHT vote: it knows the line's public address only from
`MAGNETAR_OWN_ADDRS`. Set it to your public IPv4 address, so that no check can come back in through
the router. Workers learn the address from their DHT crawler, if it runs.

### Node farms on the DHT

The live DHT answers many lookups from nodes that do not hold the swarm: one IP answering
from many ports with ids a few bits from every target (three such addresses were seen), and
ids that copy 15 bytes of the target (port 10240). Both answer every lookup with a made-up
peer, which made torrents nobody seeds look alive. Nodes on an IP seen with 3 or more ports
in one walk, and ids sharing 64 or more leading bits with the target (honest close nodes
share about 23), are not walked through and their values and Bloom filters are ignored
(`DhtScrape.ignored_answers`). On comparable random samples of a real index the
share of "alive" results went from 69 % to 53 % with this filter; walks also stopped ending
early on such nodes. BEP 42 (node id bound to the IP) was considered and rejected: Transmission
nodes (port 51413) do not follow it and hold real swarm data.

## Schedule

`db::liveness::schedule::next` (D176):

| Result | Next check |
|---|---|
| Answered, torrent up to 2 days old | after its own age, at least 6 h: 7 checks in the first week |
| Answered, up to 90 days | 2 days |
| Answered, older | 4 days |
| Answered, nobody seeding, 3 times in a row | 7 days |
| Opened, or matches a saved search (for 3 days) | at most 6 h |
| No answer, never answered before | 1, 2, 4, 8, 16 h, then 2, 4, 7 days |
| No answer, answered before | as after its last answer. From the 6th miss in a row, at least 2, 4, then 7 days |

Every interval is spread by ±10 %, so a backlog checked in one go does not come due in one go. The
age counts from the first time the torrent was seen.

The answer's `expires_at` is its next check. It counts as current until then ("dead" badge); a miss does
not move it. The search filter "hide dead" does not look at it: there, dead means that the last answer
was zero (docs/SEARCH.md).

**First check of a DHT torrent (D179).** When a worker fetches the metadata of a torrent, it has just
been served by peers. Their number is stored as the first count, with the source `discovery`, and the
first real check comes 7 days later (up to 10 % more). Before, the same torrent was checked at once,
and again and again. The API shows `discovery` as what it is: peers known at that moment, not a check.

**Boosts.** A search boosts what its page shows (lane 2), a detail view the torrent (lane 4), and once
an hour the first 100 results of every saved search are boosted (lane 3). The API only records boosts in
memory; the loop writes them before its next batch. A boost also makes the torrent due at
once when its counts are older than 1 h (opened), 6 h (saved search) or 12 h (search). An opened torrent
or a saved-search match stays in its lane for 3 days. One that was only shown in a search is brought
forward **once** (D178): showing it again changes nothing before that check, and it does not stay hot.
A forced check (`POST /api/v1/torrents/{ih}/liveness`, the app's "Check" button) runs at once
and goes through the same schedule. Since D113 it uses the checker's own scraper (its
per-tracker rate limits and backoff, UDP connections, DHT nodes and pace), so it may wait for a
tracker the running batch is scraping (at most 30 s, then the stored answer); the same
infohash is scraped at most once a minute (a repeat gets the stored answer); at most 20 forced
checks a minute and 2 at once server-wide, past that `429` with `Retry-After`. When nobody could be
asked and nothing is stored, the answer is `504` `timeout`.

**Trackers per torrent (D113).** At most 30 distinct trackers are scraped for one torrent (its
own first, then the extra trackers): events can list made-up trackers by the thousand, and each
is a new flow through the router. The first contact with each tracker in a batch also waits for
the process's shared pace, so scrapes slow down with the router health brake like the walks.
Further requests to the same tracker follow `MAGNETAR_LIVENESS_TRACKER_RPS` only. Every process
that runs seed checks has this pace and the health probe, also with `MAGNETAR_LIVENESS_DHT=false`
(D146). The probe of a server that sends nothing pauses after 30 s, and looks every 10 s instead of
every 2 s while the line is calm.

## History

`liveness_history (torrent_id, day, seeders, leechers, dht_peers_est)`: at most one point per torrent
and UTC day, and only when the count **moved**: known or not, zero or not, or by more than 25 % and more
than 5 peers. One partition per week; a week that ended more than 91 days ago is dropped as a whole,
so nothing is deleted row by row. The chart adds the last answer as its last point, so a steady torrent
still gets a line up to today. Peers seen at discovery are no check and give no point.

`GET /api/v1/torrents/{infohash}/liveness-history?days=N` (default and max 90) →
`LivenessHistory {infohash, points: [{at, seeders, leechers, peers_est}], keep_days}`, oldest
first; draw it as a step line. 404 for an unknown infohash (and from servers older than D45;
`features` in `GET /health` lists `liveness_history`). The app and the web UI draw it on the detail
page.

## Backlog stats

`GET /api/v1/stats` → `liveness` (null from older servers): `enabled` (the server's own checks),
`torrents`, `never_checked`, `due_now`, `alive` / `dead` / `unknown` (last answer: seeded / nobody
seeding / never answered), `checks_per_hour` and `checked_24h`, `trackers` known to the scraper,
`trackers_backed_off`, `dht_nodes` cached, `last_batch` (a `BatchReport`: hashes, trackers, requests,
failures, DHT walks, alive, dead, unknown, ms) and `last_batch_at`.

- The totals are counted **once an hour**, over the whole table, and stored. They can be an hour old.
- `checks_per_hour` and `checked_24h` count checks, not torrents: one checked twice counts twice. They
  include the workers' checks.
- `alive` includes torrents whose count is the one of their discovery.

The app's Stats → Status section shows them, with the time the backlog needs at the current pace.

`magnetar-server liveness --limit N` runs batches now (configured rates) and prints one JSON
line per batch: the `BatchReport`, the time including the write, trackers and DHT nodes.

`magnetar-server recheck-worker <name>` is for a worker you no longer trust (D198): every torrent whose
counts came from it is due now, and its counts no longer show as current. Remove its token and restart
the server first, else the worker goes on reporting. The history points it added stay until their week
is dropped. For the metadata it sent there is `forget-worker` (docs/WORKERS.md).

## Measurements

### Database (2026-12-25)

On the new schema, with 2 million torrents, generated data, on a laptop. **UNVERIFIED** on a real index.

- A claim of 1,000 torrents: 32 ms. Results of 1,000 torrents: 38 ms (median), 62 ms at most.
- Before the rebuild (D180), a claim wrote every torrent it handed out, and each result was written
  in several tables.

### Throughput of the scrapes (2026-10-26, old schema)

**These numbers are older than the shared pace (D109).** At that time the DHT walks ran unpaced, 32 at
once. With the default of 20 queries per second, the pace allows about 1,800 walks per hour (at 40
queries per walk), so torrents without a tracker answer are checked far more slowly than below. The
throughput has not been measured again.

Set-up: a copy of a real index in a test database (497 773 infohashes, 502 407 events, 49 579 results),
never-checked order shuffled to get a random sample, real trackers and the live DHT, home connection,
default settings of that day.

Three batches of 2000 random torrents:

| | batch 1 | batch 2 | batch 3 |
|---|---|---|---|
| time | 245 s | 249 s | 244 s |
| tracker requests / trackers in batch | 134 / 47 | 80 / 47 | 135 / 50 |
| trackers failing / backing off at the end | 32 / 0 | 37 / 7 | 27 / 26 |
| answered by a tracker | 652 | 662 | 642 |
| DHT walks / with an answer | 1348 / 1284 | 1338 / 1264 | 1358 / 1279 |
| alive / dead / no answer | 1064 / 872 / 64 | 1039 / 887 / 74 | 1014 / 907 / 79 |

6000 torrents in 737 s: **29 k per hour**, CPU 23 s (user + system) = **3 % of one core**.
Extrapolated, a backlog of 0.5 M torrents would have been cleared in ~17 h. The busiest trackers (the
three fallback ones, which most torrents that name trackers list too) get nearly every hash
of a batch, 27 packets, one every ~9 s, far below the 1/s cap. DHT walks dominate (two thirds of the
hashes, ~5.5 walks per second, each 25–50 answering nodes plus timeouts, so a few hundred
small UDP packets per second spread over thousands of nodes; the bandwidth, a few tens of
KB/s each way, is an estimate, not a measurement). The first version (16 walks at once, walks ending only when
16 closest nodes answered, 2 s RPC timeout) needed 795 s per batch (9 k per hour, 54 h for
the backlog).

After the backlog the steady state is far lighter: when most torrents are older than 90 days and
answer, 0.5 M torrents need about 5–6 k checks per hour (computed from the intervals above).

To slow the checks down, lower `MAGNETAR_LIVENESS_DHT_QPS` or turn the walks off ("Network load"
above). Lowering `MAGNETAR_LIVENESS_DHT_CONCURRENCY` changes nothing until it is below the number
of walks the pace allows.

## Search index

The search index holds a seed count too, for the seeders sort and the filters. A new count is told to
the index only when it moved as described under "History" (D190), so a torrent that goes from 40 to 41
seeders does not rewrite its document. Search results show the exact count from the database all the
same. A change shows in the sort and the filters within about a minute
(`MAGNETAR_SEARCH_COMMIT_SECS`, docs/SEARCH.md). A miss changes nothing there.
