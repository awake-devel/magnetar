# Crawl workers

A crawl worker is a second program that helps the main server. It runs `magnetar-server worker`, usually on
another machine with its own internet line, and does two jobs:

- **seed checks**: it takes a share of the torrents whose seeders are due for a check;
- **DHT crawling** (optional): it finds new torrents in the BitTorrent DHT and fetches their
  metadata from peers. Only workers do this; the server never crawls the DHT (D156).

The worker has no database. It sends its results to the main server over HTTPS with its own
token. Postgres, the search index and the API stay on the main server. Design decisions:
ARCHITECTURE.md D96–D100 and D157–D161.

**A DHT crawl can take down a home network.** A worker therefore does not crawl until you say what kind of
line it is on. Read ["Before you start"](#before-you-start-protect-the-router) first. Then:

1. create a token on the server (§2);
2. write the worker's settings, starting from the cautious ones below;
3. start the worker with Docker (§4) or with the static binary (§5);
4. watch the network for a day before you change anything.

§1 explains how workers operate; you do not need it to set one up.

```
   app, web ─API token─▶ ┌─────────────── main server ───────────────┐
                         │ Postgres · search index · API             │
                         │ own Nostr crawler and seed checks         │
                         │ /api/v1/worker/* (worker tokens)          │
                         └──────▲──────────────────────▲─────────────┘
               lease / results  │  triage / uploads    │  (HTTPS, e.g. Tailscale)
                      ┌─────────┴─────────┐  ┌─────────┴─────────┐
                      │ worker "pc"       │  │ worker "pi"       │
                      │ seed checks + DHT │  │ seed checks + DHT │
                      │ own line, own IDs │  │ own line, own IDs │
                      └───────────────────┘  └───────────────────┘
```

A worker does **not** crawl Nostr relays (the relay crawler keeps its state in Postgres, D99),
download torrents or answer searches. Header probes (D117) and their backfill (D118) run on
workers only, and only when switched on (docs/PROBES.md).

## Before you start: protect the router

A home router remembers every address its network talks to, in a NAT table and sometimes in a
route cache. Each entry stays for minutes. A crawler contacts new addresses all the time, so it
can fill these tables while the line itself is almost idle. When they are full, the whole
network loses its connection, not only the worker.

One consumer router with 128 MB of memory, 16,384 NAT entries and a route cache of 4,096 entries kept for
300 s, with an older version that limited only the query rate (D109):

| Load | Result |
|---|---|
| 75 DHT queries/s, UPnP on | whole network down in about 20 s |
| 12 DHT queries/s | route cache full in 15 min, while a watchdog that looks at packet loss saw nothing |

So the number that matters is not queries per second, but **how many different addresses** the worker contacts,
and how many router entries that costs. A worker now has a limit for both (D161).

### Say what line the worker is on

`MAGNETAR_LINE` picks the limits and the rates. Without it, the worker makes seed checks only and logs
`the DHT crawl does NOT start: MAGNETAR_LINE is not set`. **A worker from an older version stops crawling after
the update until you set it.**

| | `home` | `shared` | `direct` |
|---|---:|---:|---:|
| Different public addresses in any 300 s | 1,024 | 4,096 | no limit |
| Router entries at once (estimated) | 4,096 | 4,096 | no limit |
| DHT queries per second | 10 | 40 | 50 `polite`, 200 `aggressive` |
| New TCP connections per second | 3 | 12 | 25 `polite`, 100 `aggressive` |
| TCP connections open at once | 50 | 200 | 350 |
| Metadata downloads at once | 8 | 32 | 16 `polite`, 64 `aggressive` |

- **`home`**: a small consumer router, used by a household too. It takes a quarter of what the router above
  can hold.
- **`shared`**: a line whose router holds more, for example at a place where a server runs beside other services.
- **`direct`**: a server with its own public address and no router with a table on the way. Never behind a home
  router: nothing limits the number of addresses.
- **`off`**: no crawl, on purpose (the log then only notes it).

You can change each value (docs/CONFIG.md, "DHT crawler"). If what is kept free for trackers and server calls
(`MAGNETAR_NET_DESTS`, `MAGNETAR_NET_FLOWS`) takes more than half of a limit, a crawling worker refuses to start,
names the setting and exits with status 2.

### What was measured

All runs used `polite` mode, without UPnP, header probes or seed checks.

| Line | Limits | Time | Result |
|---|---|---|---|
| A home line | `home` | 30 min | latency 5.2 ms, unchanged; 1 of 1,799 test connections lost; at most 890 addresses and 451 entries; 374 torrents stored |
| the same | `shared` | 2 h | no loss, latency 5.3 ms throughout; never paused; at most 3,936 addresses and 1,370 entries; 6,881 torrents stored (about 3,470 an hour); 14 queries/s on average; 169 MB of memory at most |
| A second line with a server | 1,024 addresses | 15 min | 156 torrents stored |
| the same | 2,048 addresses | 15 min | 368 stored |
| the same | `shared` (4,096 addresses) | 2 h | no loss, latency 5.2 ms throughout; at most about 3,200 addresses; 5,483 torrents stored (about 2,740 an hour); 11.4 queries/s on average; 83 MB of memory at most |

**The 2-hour run on the second line did not reach the full rates of `shared`.** The connection-tracking ceiling was set by hand to 7,000 entries, and
paused the crawl 28 % of that time ([more](#what-to-watch-and-when-to-stop)). The default ceiling is higher, up to 12,000, and in Docker's
bridge network it counts only the worker's own container. So a normal installation can load the router more than this test did.

**UNVERIFIED:** other routers, runs longer than 2 hours, a busy evening, the crawl beside a torrent
client or beside the main server on the same line, seed checks and header probes on top, `aggressive` mode, and
`direct` for hours. The routers' own counters could not be read in any of these runs.

### Other programs on the same line

The limits cover this worker only. The router serves everything else too:

- a **torrent client** with 1,000 connections takes about as much as a `home` worker, or more;
- the **main server** keeps to 1,024 addresses per 300 s by itself (`MAGNETAR_NET_DESTS`), without the DHT;
- the server's **download engine** has no limit at all: leave `MAGNETAR_DOWNLOADS=false` on such a line.

With a `home` worker and one of these on the same line, lower the worker's `MAGNETAR_LINE_DESTS` to 512. That is
an estimate, **UNVERIFIED**. A large download also raises the latency for everyone: on the second line one took it from
5 ms to 41 ms, and the test stopped itself.

### What sends traffic

| Sender | Limits | What the router sees |
|---|---|---|
| DHT queries: sampling, searches, upkeep | `MAGNETAR_DHT_QPS`, line | up to one new address per query |
| Metadata downloads and header probes (TCP) | `MAGNETAR_DHT_TCP_RATE`, `MAGNETAR_DHT_TCP_MAX`, line | one new address per attempt; an attempt nobody answers can hold an entry for 120 s |
| DHT lookups of the seed checks | `MAGNETAR_LIVENESS_DHT_QPS`, within `MAGNETAR_DHT_QPS` while crawling, line | about 40 queries per torrent |
| Trackers, server calls, country database | `MAGNETAR_NET_DESTS`, `MAGNETAR_NET_FLOWS`, line | few addresses, kept free for them |
| Answers to other DHT nodes (`aggressive` only) | 300/s, 5/s per address, line | with a port forward, every stranger who asks adds an entry |
| Health probes | fixed | the same two addresses, every 2 s |

"Line" means that the traffic counts towards the limits of `MAGNETAR_LINE`: work that does not fit waits. What
strangers send to a forwarded port cannot be limited from here, so on a home line stay with `polite`, which needs
no open port. Remove any forward for UDP 6891-6894 and leave UPnP off.

### Cautious start

**Stage 1: seed checks only.** Leave `MAGNETAR_LINE` out. The worker asks trackers, and the DHT for torrents no
tracker knows, within the limits of `home`. **UNVERIFIED:** seed checks were off in every measured run. On a small
router, or one you do not know, start without the DHT, and remove this line after a quiet day:

```sh
MAGNETAR_LIVENESS_DHT=false
```

**Stage 2: crawl**, after a day without trouble:

```sh
MAGNETAR_LINE=home
MAGNETAR_DHT=polite
```

Use `home` first on any line you do not know, also one where you later want `shared`. Editing the file changes
nothing until the worker restarts:

```sh
docker compose -f docker/compose.worker.yml --env-file docker/worker.env up -d    # Docker (§4)
sudo systemctl restart magnetar-worker                                            # systemd (§5 B)
```

The first minute is quiet on purpose: the worker first measures how many DNS answers this line normally loses
(D158), and starts the crawl and the seed checks after that.

**After a restart it is up to five minutes** (D223). The router still remembers the addresses that the last run
contacted, so the worker starts no crawl, no probe and no seed check until 300 s after the last thing that run
sent. The log says how many seconds are left, and `paused` in the stats says `restart`. That holds with the DNS
probe off too, and not with `direct`, which has no limit. A first start does not wait.

### What to watch, and when to stop

| Watch | Stop the worker when |
|---|---|
| Web pages and calls on **another** device of the network | they become slow or fail |
| Latency from another device to the router and to a public address, compared with before the start | it stays clearly higher |
| The router's own page, if it shows NAT sessions or active connections | it passes half of the maximum, or keeps growing after 10 min |
| The worker's log | it says `router looks saturated` |
| `workers[].net` in `GET /api/v1/stats` | `paused` is set often, or `line.dests` stays at `line.max_dests` while the network suffers |

To stop it: `docker compose -f docker/compose.worker.yml --env-file docker/worker.env stop`, or
`sudo systemctl stop magnetar-worker`. Entries expire within minutes. If the network does not
come back, restart the router.

The worker also slows down by itself, in four ways. Leave them on, but do not count on them: three of them react
only when something already suffers.

- **Router health probe** (`MAGNETAR_DHT_PROBE`): when connections to its targets slow down or fail, the query
  and connection rates drop to 1/2, 1/4, then 1/8.
- **DNS probe** (`MAGNETAR_DNS_PROBE`): when clearly more DNS answers get lost than usual, all new work pauses.
- **Connection tracking on the worker's own machine** (`MAGNETAR_CONNTRACK_CEILING`): above this many entries,
  half of the table and at most 12,000 by default, new work pauses until the count is under 80 % of it.
- **Memory** (`MAGNETAR_WORKER_MIN_FREE_MB`, `MAGNETAR_WORKER_RSS_MAX_MB`): new finds and seed checks pause and
  the rates are halved.

**About the connection-tracking ceiling.** It counts the entries of every program. On the server of the second line, other
services held about 5,800 entries; with a ceiling of 7,000 the crawl was paused 28 % of the time. If `paused` often
says `conntrack`, compare `conntrack` and `conntrack_ceiling` in the stats and set the ceiling by hand, well under
the table's size. In Docker's bridge network the worker sees only its container's own table.

### Raising the rates

1. Raise `MAGNETAR_LINE_DESTS` first: in the measurements the number of torrents grew with it. Go up by a small
   step, for example a quarter, and raise the rates in proportion.
2. Wait several hours, at a time when the network is in use. A short test proves nothing: at
   12 queries/s the measured router took 15 minutes to fail.
3. Know your router's table sizes, and count every program behind it.
4. At the first sign of trouble, go back to the last good value and stay there.

## 1. How it works

Background: you do not need this section to set up a worker.

### Tokens (D96)

The server reads `MAGNETAR_WORKER_TOKENS=name:token,name:token`: one token per worker, each
with a name (1–32 of `a-z 0-9 - _`), at least 24 characters, all distinct and different from
`MAGNETAR_API_TOKEN` (the server refuses to start otherwise). The two kinds never overlap:

| | API token (app, `MAGNETAR_API_TOKEN`) | worker token |
|---|---|---|
| search, detail, stats, settings, saved searches, relays, `/relay`, events batch, downloads | yes | **401** |
| `/api/v1/worker/*` | **401** | yes |

Every comparison is constant-time and walks all configured tokens. Without
`MAGNETAR_WORKER_TOKENS` the worker endpoints answer 403 `workers_disabled`. `/health`
lists the feature `workers` when tokens are configured.

### Version skew (D96)

Every worker request carries `X-Magnetar-Worker-Api: 1` (`fleet::proto::WORKER_API`). A
server of another number answers 409 `worker_api_mismatch` naming both versions; a server
without the worker API answers 404. Either way the worker stops at once with that message and
exits with status **2** (the systemd unit below does not restart on 2). Network errors and 5xx
are never fatal: the worker retries, so a server restart only pauses
it. The same goes for the DHT's bootstrap names: when none resolves and no contact is saved, the worker logs
`no DHT crawl`, goes on with the seed checks, and asks again after 1 min, then after longer pauses of up to 30 min (D224). Rule: run the same Magnetar version on the server and its workers; the number moves with
any change an older peer could misread.

### Endpoints (all `POST`, JSON, worker token)

| Path | Body → answer | |
|---|---|---|
| `/api/v1/worker/hello` | `Hello {version, arch, liveness, dht, dht_ports, metadata_max, blocklist_version}` → `HelloResponse {name, server_version, worker_api, lease_secs, max_lease, max_triage, max_results, max_body, metadata_max}` | at start, and again after a failed heartbeat or when a heartbeat answer asks for it, until one gets through (D146) |
| `/api/v1/worker/heartbeat` | `Heartbeat {uptime_secs, rss_mb, mem_available_mb, pressure, dht, net}` → 204, or 200 `{hello_needed: true}` when the server has no hello for the worker (it restarted, D146) | every 30 s |
| `/api/v1/worker/liveness/lease` | `{max, dht}` → `Lease {expires_at, items:[{infohash, trackers}]}` | `dht: false`: this worker makes no DHT lookups, so it gets no torrent that only the DHT knows (D177) |
| `/api/v1/worker/liveness/results` | `{results:[Liveness], dht}` → `{accepted, ignored}` | |
| `/api/v1/worker/liveness/release` | `{infohashes}` → `{accepted, ignored}` | unchecked leases given back |
| `/api/v1/worker/dht/triage` | `{items:[{h, via}], retry}` (≤ 2000, ≤ 1 MiB) → `{fetch:[h], blocked, known, capped}` | `capped`: new hashes over the worker's hourly cap (D113). `retry: true`: the same request again, so what this worker already holds is handed out once more |
| `/api/v1/worker/dht/results` | `{items:[DhtResult]}` (≤ 1000, ≤ 32 MiB) → `{stored, not_new, blocked, rejected, applied, ignored, probe_stored, backfill_stored, probe_rejected}` | |
| `/api/v1/worker/probe/lease` | `{max}` (≤ 256, ≤ 64 KiB) → `ProbeLease {expires_at, infohashes, filling}` | probe backfill (D118, item 9) |
| `/api/v1/worker/probe/release` | `{infohashes}` (≤ 1 MiB) → `{accepted, ignored}` | unworked backfill leases given back at stop |

Hello, heartbeat and lease bodies are limited to 64 KiB, triage and release bodies to 1 MiB
(413 above; the 32 MiB limit is for the two result uploads, D113). A worker sends at most 1000 hashes, 2000
node-count rows and 1000 AS names with one triage (the rest goes with the next one). The server drops control
characters from `version`, `arch` and the DHT
`mode` and keeps at most 64 characters of each and 64 DHT ports before it logs, stores or
shows them in `/api/v1/stats` (D111).

`DhtResult = {sighted, via, peers_seen, kind, …}` with `kind` one of `metadata {raw}` (the raw
bencoded info dict, base64), `blocked {v1?, tier, rule_version}` (hash only), `private`
(sent only by workers older than D119: a BEP 27 private dict now goes up as `metadata`),
`v2_only`, `invalid {code}`, `oversize`, `failed {code}`. The code `not_tried` means that no connection to a
peer was attempted: it is not counted as a failed attempt (D159).

### Seed checks: leases (D98)

One row of `liveness_leases` holds a whole batch: the worker, the end of the lease and the ids of the torrents. The
batch is taken in one transaction, and `liveness.due_at` moves to the lease's end. So:

- **never two holders of one torrent**: the server's own batches claim the same way, for 30 minutes, so a worker
  never gets what the server is checking and vice versa;
- **a dead worker's work comes back** with no cleanup: at the lease's end (`MAGNETAR_WORKER_LEASE_SECS`,
  default 900 s) its torrents are simply due again, for anyone;
- results are accepted only from the worker with the newest lease on the torrent, and only once (D180). A late answer
  is `ignored`. Accepted ones are written exactly as if the server had checked. The worker's
  `checked_at` is clamped to the lease window; the next check is the server's decision;
- a check that got no answer from anyone says nothing about the torrent (D176): the last known counts stay, and it is
  checked again later;
- a worker that cannot deliver a result keeps it and tries again until the lease ends.

A worker takes only as many torrents as its line has room for: each may need a DHT lookup. Those it could not check
for lack of room go back unchecked, and lose nothing.

The worker checks with the same code as the server (`MAGNETAR_LIVENESS_*`
apply to it), from its own line: trackers see another IP, so the per-tracker rate limit
(1 request/s) is per machine and the fleet's throughput adds up.

### DHT: dedupe and verification (D97)

1. The worker's own nodes sample the DHT and, in `aggressive` mode, also listen. Their ids follow BEP 42.
2. New hashes pass the worker's in-memory seen filter, then go to the server in batches
   (≤ 1000 / 1 s). The server's triage decides: blocked → drop,
   already known → drop, in `dht_seen` and not due → drop, else queued for 1 h. The
   answer lists what this worker may fetch. A second worker asking
   about the same hash during that hour gets nothing: the whole fleet fetches each hash once.
   A batch the server did not answer is kept and sent again (after 1 s, doubling to 30 s), and sampling pauses while
   the server does not answer (D157).
   A worker that dies leaves queued rows: they come back when a worker finds the hash again.
3. **Peers come from the node that named the hash** (D160). A node that lists a hash usually knows peers for it, so
   the worker asks that one node instead of searching the whole DHT, which contacts far fewer addresses. Each such
   node is asked at most once a second, for up to 60 s. What it could not answer waits for a full search, which gets 10 %
   of the queries (`MAGNETAR_DHT_LOOKUP_SHARE`). `MAGNETAR_DHT_COLLECT=lookup` brings back the old way. On the same home
   line with the same limits, 30 minutes stored 374 torrents with `source` and 12 with `lookup`; the two runs were at
   different times, so this is not an exact comparison.
4. The worker fetches the info dict, keeps the **raw bytes**, classifies
   it and runs the hard blocklist (D53) on every name/path variant **before anything leaves
   the machine**: a blocked torrent is reported as `blocked` with its hash (and a hybrid's
   SHA-1) only: no name, no file, no dict. The server records the sighted hash in
   `blocked_infohashes` (origin `worker`), only when this worker holds it (see 7). The claimed
   hybrid SHA-1 is not used (D113): the server never saw the dict, and the claim let a worker
   block any hash.
5. Otherwise the raw dict is uploaded. The server **verifies it again**
   (size ≤ its `MAGNETAR_DHT_METADATA_MAX`, SHA-1 or truncated
   SHA-256 of the exact bytes = the infohash, value count before decoding, parse). Then **its** classifier (adult
   category, D52, D69) and **its** blocklist run, and the torrent is stored. A mismatching dict is `rejected`
   and logged by hash. The wire format has no field for a category or
   a verdict on a dict: nothing a worker says about content is trusted.
6. Failures (`no_peers` and others) are tried again after 1 h, 6 h and 24 h, once the hash is found again. A live
   announce brings a failed hash back sooner, after 10 minutes. Results `v2_only` and
   `invalid` are final. `oversize` is final only from
   a worker whose limit is at least the server's; a worker with a smaller limit (4 MiB, say) leaves the
   torrent to someone with room. The table forgets queued and failed hashes 7 days after they were due, and final
   ones after 90 days (sooner when it is over `MAGNETAR_DHT_SEEN_MAX_ROWS`).
7. **Holders (D113).** Triage records the worker it queued a hash for in `dht_seen.holder`. Every
   item of an upload, dict or status, is for a hash this worker holds, or it is `ignored`
   before anything is decoded. A due row another worker holds is handed to a second worker only once it is 1 h past
   due; the holder itself may take it at once. Within one
   upload each hash counts once: its first item that decodes and verifies.

   This does **not** stop a worker token holder from storing dicts it made up: a worker
   chooses what it triages, so it can triage `sha1(D)` for a dict D of its own, be handed the
   new hash, and upload D (it verifies). Two limits: each worker may queue at most
   `MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR` new hashes an hour (default 100,000; the triage answer's `capped` says how
   many were left out, and the worker then stops sampling for a minute), and every torrent stored from a worker's dict
   records it in `torrents.supplied_by`, so what one
   token added can be removed (§7). The server's own classifier and blocklist still run on
   every such dict.
8. **Uploads (D113, D199).** `dht/results` and `liveness/results` take a slot before their body
   is read: 4 server-wide, 2 per worker. With
   none free the server answers 503 `busy` with `Retry-After: 5`. Every other worker route takes a small slot (6 per
   worker, 16 server-wide, bodies ≤ 1 MiB; `Retry-After: 1`). The body must arrive within 60 s. After that the upload is
   written to its end, even if the worker gives up waiting (after 120 s); sending the same upload twice does no
   harm. The worker retries only 408, 429, 5xx and network errors. Any other 4xx refuses that body for good, so the
   worker splits it in halves and drops a single
   refused item with a warning (`upload_dropped` in its report), instead of resending it
   forever.
9. **Header probes (D117, docs/PROBES.md; `MAGNETAR_PROBE`, off by default).** On a worker
   with probes on, a verified dict that passed step 4 (not blocked, dict ≤ 2 MiB; adult and
   BEP 27 private dicts included, D119)
   keeps its metadata connection: while no brake or pressure is on and a probe slot and turn
   are free, the probe reads the few blocks the format detection needs, and its report rides with the dict
   (`DhtResult.probe`). Only
   detections of confidence 80+ travel, with display indexes and no paths. The server checks
   every field against **its own** file list and its list of known formats. A bad entry costs only itself, and a refused
   probe never costs its dict. The server never probes.

   **Backfill** (D118, `MAGNETAR_PROBE_BACKFILL`, off by default,
   needs `MAGNETAR_PROBE`). The worker leases torrents that are indexed but not probed (`probe/lease`), adult
   included, those with the most known seeders first, and handles
   them like triaged hashes; a dict waits up to 30 s for its probe turn instead of being skipped. The server keeps the
   best 200,000 in a queue (D181). A hash leased to a worker counts as held (item 7). A torrent
   known only from Nostr gets its file list this way; an existing dict is never rewritten. A try without a probe
   is repeated after 6 h, 3 days and 14 days and closed after the 4th; `not_tried` does not count as a try. Backfill
   results never touch `dht_seen`, and a worker's block report never blocks a leased hash. With
   `MAGNETAR_DHT_DISCOVER=false` the worker finds nothing new and only works on the backfill.

### What a worker keeps (D100)

`<state dir>/dht.json` (identity: external IP, node ids, the ports they were made for; up to
1000 good contacts), written atomically every 10 min and at stop, and `<state dir>/heartbeat`
(unix time of the last accepted heartbeat, for health checks). `<state dir>/line.json` says when the
worker last sent something to a node, peer or tracker, and the brake level of the router health probe
(D223). It is written within a second of the first packet, every 5 s while something is sent, and at stop, so it
also survives a kill. The next run waits for the rest of the 300 s and starts with that brake level. Delete it
only when the worker has moved to another line. A file that cannot be read, or a time in the future, means one
whole wait of 300 s. Keep the state dir on a disk that outlives the container, or a restart knows nothing. State dir:
`MAGNETAR_WORKER_STATE_DIR`, default `$XDG_STATE_HOME/magnetar/worker` or
`~/.local/state/magnetar/worker`. Torrents already seen are not kept across a restart: the server's triage sorts them out.

### Bounded memory (D100)

| | binary default | `packaging/worker.env.example` |
|---|---|---|
| nodes remembered `MAGNETAR_DHT_POOL` | 200,000 (~20 MB) | 100,000 |
| fetch queue | 20,000 | same |
| seen filter | 2 × 4 MiB | same |
| downloads at once `MAGNETAR_DHT_FETCH_CONCURRENCY` | the line's: 8, 32, or 16 to 64 | same |
| largest dict `MAGNETAR_DHT_METADATA_MAX` | 16 MiB (never above the server's) | 4 MiB |
| metadata in flight | 4 × max dict, 8–256 MiB; 2 decodes at once | 16 MiB |
| upload buffer `MAGNETAR_WORKER_UPLOAD_BUFFER_MB` | 16 (fetching waits when full) | 8 |

A **governor** looks at the machine every 5 s: free memory, the worker's own memory, the connection-tracking table
and the DNS probe. Under memory pressure
(released 50 MB above the floor, or under 90 % of the ceiling) it pauses sampling and new seed-check leases and halves the
rates. It also halves them when the machine's own connection-tracking table is over 90 % full, until it is under
80 %. The ceiling and DNS loss pause all new work (["What to watch"](#what-to-watch-and-when-to-stop)). The router's
table is not visible to it.

### Crawl map (D105)

With `MAGNETAR_GEOIP` on, each triage item also carries `cc` / `asn` of the node that told the
worker about the hash, and the request carries `geo_nodes` (node counts by code) and
`as_names`. No address leaves the worker.

### Stats

`GET /api/v1/stats` (API token, up to 30 s old) → `workers: [WorkerStats]`, one per configured token:
`name, connected` (heard from in 2 min), `version, arch, first_seen, last_seen, uptime_secs,
leases_held, liveness_results_total, liveness_results_per_min, triaged_total, queued_total,
metadata_total, metadata_per_min, stored_total, blocked_total, rejected_total, backfill_leased_total,
backfill_probed_total, backfill_unprobed_total, rss_mb, mem_available_mb, pressure`, and two groups from the last
heartbeat. Rates are counted by the server from what it accepted (10-minute window).

**`net`**: what the worker costs its line.

| Field | Meaning |
|---|---|
| `line` | `dests` of `max_dests`, `entries` of `max_entries` (null: no limit); `admitted`, `refused`: work that was let through or had to wait; `unpaid`: traffic that belonged to no reservation |
| `ledger` | `dests_300s, flows_per_sec, entries, tcp_unanswered, tcp_open, tcp_closed, udp, udp_reused`, and by sender `sent`, `flows` |
| `conntrack, conntrack_max, conntrack_ceiling` | the machine's connection-tracking table |
| `dns_loss` | share of the last DNS probes without an answer |
| `paused, pauses, paused_secs` | why new work is paused now (`conntrack`, `dns_loss`, `restart` until the last run's addresses are forgotten, or `dns_baseline` in the first minute), how often and how long (the last two do not count) |

**`dht`**: the crawler. `mode, nodes, ports, qps, answered_share, brake_active,
health_brakes, sampling_paused, routing_nodes, pool, queue, unique_per_min, metadata_per_min,
upload_backlog, external_ip_known, discover`, and
`source {sent, limited, answered, with_peers}` (questions to the nodes that named a hash),
`collect {method, with_peers, from_source, source_failed, looked_up, no_peers, sources, sources_given_up,
lookups_waiting, lookups_skipped, capped}` (where the peers came from),
`connects {attempts, connected, timed_out, refused, failed, cancelled}`,
`probe {upload, started, ok, partial, choked, no_pieces, failed, skipped [[reason, n]],
bytes_in, uploaded, files, verified_files, surprises}` when header probes are on, and
`backfill {leased, released, outstanding, no_peers, failed, fetched, probed, unprobed, lease_errors}`.

The backfill queue itself is `probe_backfill` at the top level of the stats.

## 2. Server setup

1. Make one token per worker: run `openssl rand -hex 32` once for each.
2. Add one line to the server's environment (`.env` with Docker Compose, the env file of the
   native binary otherwise). Each entry is a name of your choice, a colon and the token:

   ```sh
   MAGNETAR_WORKER_TOKENS=pc:<token 1>,pi:<token 2>
   ```

   Write the tokens out: `$(openssl ...)` is not run inside an env file.
3. Restart the server (`docker compose up -d` with Compose). It logs
   `crawl workers: 2 token(s) configured`, and `GET /health` lists the feature `workers`.
4. Make the server reachable from the worker's machine. By default it listens on `127.0.0.1:8787`,
   so no other machine can connect. The choices are Tailscale, a reverse proxy or the LAN:
   [DOCKER.md](DOCKER.md#exposure) for Compose, [LINUX.md](LINUX.md#reaching-it-from-the-phone) for
   the native binary. With Tailscale, install it on the worker's machine too, in the same tailnet.
5. On the worker's machine, test the address:

   ```sh
   curl https://<server>.<tailnet>.ts.net:8443/health
   ```

   It must answer, and `features` must contain `workers`. Use exactly this address, port included, as
   `MAGNETAR_WORKER_SERVER`. Leave the port out only if the server is published on 443, as the
   Tailscale sidecar of `compose.yml` does.

`compose.yml` passes `MAGNETAR_WORKER_TOKENS`, `MAGNETAR_WORKER_LEASE_SECS` (default 900) and
`MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR` (default 100000) to the server.

The server keeps doing its own work: Nostr crawl and seed checks through trackers. It leaves the DHT to the workers
(`MAGNETAR_LIVENESS_DHT` is off on the server), so **torrents that only the DHT knows are checked only while a worker
does it**.

To crawl from the server's own machine, run a worker beside it (§4). It shares the line with the server: see
["Other programs on the same line"](#other-programs-on-the-same-line). Give it the same HTTPS address as any other worker (step 5):
in Docker, `http://127.0.0.1:8787` does not work, because inside the worker's container that is the worker itself. Running
`compose.yml` and `docker/compose.worker.yml` on one host is **UNVERIFIED**.

## 3. Worker configuration

All settings, with their ranges, are in docs/CONFIG.md: ["DHT crawler"](CONFIG.md#dht-crawler) and
["Crawl workers"](CONFIG.md#crawl-workers-docsworkersmd). These matter most:

| Variable | Default | Meaning |
|---|---|---|
| `MAGNETAR_WORKER_SERVER` | required | the server's base URL with its port, e.g. `https://<server>.<tailnet>.ts.net:8443` (§2, step 5) |
| `MAGNETAR_WORKER_TOKEN` | required | this worker's token, without its name |
| `MAGNETAR_LINE` | unset: no crawl | `home`, `shared`, `direct` or `off` |
| `MAGNETAR_DHT` | binary: `off`; compose file and example file: `polite` | `polite`: only asks. `aggressive`: also answers, and listens on UDP 6891-6894 |
| `MAGNETAR_WORKER_LIVENESS` | `true` | take seed checks |
| `MAGNETAR_LIVENESS_DHT` | `true` on a worker | DHT lookups for torrents no tracker answered |
| `MAGNETAR_PROBE` | `false` | header probes (docs/PROBES.md) |

`DATABASE_URL` and `MAGNETAR_API_TOKEN` are not used. `MAGNETAR_WORKER_TOKENS`, the server's list, only logs a warning
on a worker.

`magnetar-server worker --seconds N` runs for N seconds. When a worker stops, it prints a JSON
report: seed checks, DHT counters, the server's answers, memory and CPU.

| Exit status | Meaning |
|---|---|
| 0 | stopped normally |
| 1 | an error, e.g. a UDP port already in use, or no server or token set |
| 2 | a restart cannot help: refused by the server (token, version, workers not enabled), nothing to do (crawl and seed checks both off), or trackers and server calls would take more than half of the line's limits |

Memory settings for a machine with about 1 GB (`packaging/worker.env.example` has all but the last):

```sh
MAGNETAR_DHT_POOL=100000
MAGNETAR_DHT_METADATA_MAX=4194304
MAGNETAR_WORKER_RSS_MAX_MB=200
MAGNETAR_WORKER_MIN_FREE_MB=250
MAGNETAR_WORKER_UPLOAD_BUFFER_MB=8
MAGNETAR_GEOIP=country
```

**Header probes** (D117) are off by default. When switched on, they count towards the same limits as the
metadata downloads and add load: 30 probes a minute and 8 at once by default, 12 and 4 in the example file. Their effect on a
line and its router is **UNVERIFIED**. Do not turn them on while
you are still raising the crawl rates. Read README "Legal" first: probes download parts of files.

## 4. Deploy with Docker

`docker/compose.worker.yml` runs only the worker. It has no database, publishes only its DHT UDP
ports and keeps its state in a volume.

1. Get a checkout of the same version as the server:

   ```sh
   git clone --branch v0.4.0 https://github.com/awake-devel/magnetar
   cd magnetar
   ```

2. Write the settings file. This is stage 1 of the [cautious start](#cautious-start), seed checks only:

   ```sh
   cat > docker/worker.env <<'END'
   MAGNETAR_WORKER_SERVER=https://<server>.<tailnet>.ts.net:8443
   MAGNETAR_WORKER_TOKEN=<this worker's token>
   MAGNETAR_VERSION=0.4.0
   END
   chmod 600 docker/worker.env
   ```

   To crawl, add `MAGNETAR_LINE=home` later. `MAGNETAR_VERSION` is the image tag. Without it Compose takes `latest`,
   which never points to a pre-release and so may be older than your server.
3. Check what the container will get:

   ```sh
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env config
   ```

   This prints the token too: do not paste the output anywhere.
4. Start it and read the log:

   ```sh
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env pull    # or: build
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env up -d
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env logs -f worker
   ```

Notes:

- **Pass `--env-file docker/worker.env` to every command**, `logs` and `stop` included. The settings
  the compose file lists are read only from there, and Compose refuses to run without the server URL
  and token. Settings it does not list (`MAGNETAR_BLOCKLIST_FILE`, `MAGNETAR_DHT_PEERS_PER_HASH`, ...) also reach
  the container, through its `env_file:` (D113).
- `docker/worker.env` holds the token. It is gitignored; keep it at mode 600.
- `MAGNETAR_DHT_PORT` is fixed, because it must match the `ports:`
  mapping. UDP ports 6891-6894 must be free on the host; `MAGNETAR_DHT_PUBLISH` changes the host side. With more than 4
  nodes (`MAGNETAR_DHT_NODES`), change the mapping too.
- Docker may not resolve a Tailscale name. Check with
  `docker compose -f docker/compose.worker.yml --env-file docker/worker.env exec worker getent hosts <server>.<tailnet>.ts.net`.
  If it prints nothing, set `MAGNETAR_WORKER_SERVER_HOST` (the server's name) and
  `MAGNETAR_WORKER_SERVER_IP` (its `tailscale ip -4`) in `docker/worker.env`. TLS still checks the name.
- Docker's bridge network adds an entry to the host's connection-tracking table for every flow. On a host that does
  nothing else, `network_mode: host` with untracked UDP avoids that (**UNVERIFIED**). Do not do it on a host with
  other services: their firewall rules rely on that table.
- The container is healthy when the server accepted a heartbeat in the last 3 minutes.
- `restart: unless-stopped` restarts the worker after a crash or a reboot. After exit status 2 it also restarts it
  again and again: check the log.

## 5. Deploy the static binary (Linux, Raspberry Pi)

A Raspberry Pi needs a 64-bit OS (aarch64). The commands below use the aarch64 binary; on a PC,
use `magnetar-server-x86_64-linux`.

1. Download the binary and `SHA256SUMS` from the release of the server's version, and check it:

   ```sh
   base=https://github.com/awake-devel/magnetar/releases/download/v0.4.0
   curl -fLO $base/magnetar-server-aarch64-linux
   curl -fLO $base/SHA256SUMS
   sha256sum -c --ignore-missing SHA256SUMS    # must print: magnetar-server-aarch64-linux: OK
   ```

   Or build it on a machine of the same architecture: `scripts/build-linux.sh aarch64`.
2. Choose A or B.

**A. A plain background process.** Nothing is installed, and it does not come back after a reboot
or a crash.

```sh
install -D -m 755 magnetar-server-aarch64-linux ~/.local/bin/magnetar-server
mkdir -p ~/.config/magnetar ~/.local/state
(umask 077; cat > ~/.config/magnetar/worker.env <<'END'
MAGNETAR_WORKER_SERVER=https://<server>.<tailnet>.ts.net:8443
MAGNETAR_WORKER_TOKEN=<this worker's token>
END
)
set -a; . ~/.config/magnetar/worker.env; set +a
nohup ~/.local/bin/magnetar-server worker >> ~/.local/state/magnetar-worker.log 2>&1 &
```

This makes seed checks only. To crawl, add `MAGNETAR_LINE=home` **and** `MAGNETAR_DHT=polite` to the file: the
binary's own default for `MAGNETAR_DHT` is `off`.

To stop it cleanly, use `kill -TERM <pid>`: it gives its leases back, saves its state and prints its
report.

**B. A systemd service** (`packaging/magnetar-worker.service`). Get a checkout as in §4 step 1, and
run the commands below in it, with the downloaded binary in the same folder. The service runs as its own
system user with a read-only system, keeps its state in `/var/lib/magnetar-worker`, and is limited to
300 MB of memory (`MemoryHigh=220M`, `MemoryMax=300M`). It restarts after a failure, but not after exit status 2.

```sh
sudo install -m 755 magnetar-server-aarch64-linux /usr/local/bin/magnetar-server
sudo useradd --system --no-create-home --shell /usr/sbin/nologin magnetar-worker
sudo install -d -m 755 /etc/magnetar
sudo install -m 600 -o root -g root packaging/worker.env.example /etc/magnetar/worker.env
sudoedit /etc/magnetar/worker.env
```

In the file, set the server URL (with its port, when that is not 443) and the token. As it stands it makes seed checks only; set
`MAGNETAR_LINE` to crawl. Then:

```sh
sudo install -m 644 packaging/magnetar-worker.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now magnetar-worker
journalctl -u magnetar-worker -f
```

systemd reads the settings file as root, so mode 600 is enough. To remove the worker:
`sudo systemctl disable --now magnetar-worker`, then delete the unit, `/etc/magnetar/worker.env`,
`/var/lib/magnetar-worker` and the user.

## Updating a worker

Update the server first ([DOCKER.md](DOCKER.md#updates), [LINUX.md](LINUX.md#update)), then every
worker, to the same version. The worker's settings and state stay.

**From a version of 2026**, the simplest way is a new settings file, from §4 step 2 or `packaging/worker.env.example`, with only the
server's address and the token copied from the old one. If you keep the old file:

- without `MAGNETAR_LINE` the worker no longer crawls;
- **on a home line, set `MAGNETAR_DHT=polite` and remove `MAGNETAR_DHT_NODES`.** The old `packaging/worker.env.example` had `aggressive`
  and 4 nodes, and `MAGNETAR_LINE=home` does not change that;
- **remove what the old cautious start had you add**: `MAGNETAR_DHT=off`, `MAGNETAR_LIVENESS_DHT=false`,
  `MAGNETAR_LIVENESS_DHT_QPS=1` and `MAGNETAR_WORKER_LIVENESS_BATCH=100`. With `MAGNETAR_DHT=off` the worker does not crawl, even with
  `MAGNETAR_LINE` set, and logs no warning about it. With `MAGNETAR_LIVENESS_DHT=false` it does not check torrents that only the DHT
  knows, and the server no longer does either;
- rates you set by hand (`MAGNETAR_DHT_QPS`, `MAGNETAR_DHT_TCP_RATE`, `MAGNETAR_DHT_PEER_LOOKUPS`, ...) still win over
  the line's: remove them, unless you know why they are there. The old example files had 400 and 1,000 queries/s;
- the compose file's own defaults changed: `polite` instead of `aggressive`, no rates, and 30 header probes a minute
  instead of 120.

**With Docker**, in the checkout on the worker's machine:

1. Get the new files: `git fetch --tags && git checkout <new tag>`. Without git, unpack the new
   archive over the same folder ([DOCKER.md](DOCKER.md#updating-without-git)).
2. In `docker/worker.env`, set `MAGNETAR_VERSION` to the new version, without the `v`. If you skip
   this, the worker stays on the old image.
3. Run:

   ```sh
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env pull    # or: build
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env up -d
   ```

**With the static binary:**

1. Download the new binary and `SHA256SUMS` and check them, as in §5 step 1, with the new tag in the
   address. Use an empty folder: `curl -O` overwrites files of the same name.
2. Stop the worker, replace the binary and start it again:

   ```sh
   sudo systemctl stop magnetar-worker
   sudo install -m 755 magnetar-server-aarch64-linux /usr/local/bin/magnetar-server
   sudo systemctl start magnetar-worker
   ```

   For the background process of §5 A: `kill -TERM <pid>`, wait until it has ended, then run the
   `install` line and the last two lines of that block again.

Then check on the server: `workers[].version` and `connected` in `GET /api/v1/stats`.

## 6. Older measurements

These runs used older versions, without the line limits. They show what the worker itself can do in a short time, **not what
a line takes for hours**.

**2026-10-27, a laptop, 600 s**, `aggressive`, 300 queries/s, 150 TCP attempts/s, next to a main server with an
empty test database:

| | |
|---|---|
| Seed checks by the worker | **7,685** in 49 leases, all accepted; the server did 3,045 meanwhile; no torrent checked twice |
| DHT | 11,098 new hashes sent to the server, 4,724 looked up, 3,752 with peers, 1,250 dicts verified, **1,239 stored**, 0 rejected, 0 upload errors |
| Rates | 158 queries/s on average, 53 % answered; 86 MB in over TCP, 14 MB in and 10 MB out over UDP |
| Worker | memory peak **105 MB**, 5.5 % of a core |

**2026-10-31, two other lines, 5 minutes per step** until the first fault (docs/benchmarks/2026-10-31-worker-collectors),
with full searches for every hash (`MAGNETAR_DHT_COLLECT=lookup`):

| | x86_64 PC, 4 cores | Raspberry Pi 3B, 905 MB |
|---|---|---|
| Last step without a fault | 837 queries/s, 300 TCP attempts/s | 591 queries/s, 200 TCP attempts/s |
| Fault | after 75 s of the next step: outside addresses unreachable | after 47 s of the next step: the router stopped answering |

On the Pi, an earlier benchmark first filled its own connection-tracking table (7,680
entries). `sysctl net.netfilter.nf_conntrack_max=32768` (root) raises it. That changes the Pi, not the router.

## 7. Not done / not verified

- What the line profiles were not tested with is listed in ["What was measured"](#what-was-measured).
- The estimate of router entries is based on what the worker sends. It has not been compared with a router's own
  counter.
- Workers do not crawl Nostr relays (D99).
- **Header probes and their backfill** have run on two workers: 688 probes on 2026-11-04 and 657 on
  2026-11-09, of which about 28 % found nothing (D142, D143). The effect of the changes made after
  that, and the load on the line and router, are **UNVERIFIED** (docs/PROBES.md).
- Hashes queued by a worker that dies wait until they are found again: by another worker at
  least 1 h after they were due (D113), or by the same worker at once.
- A worker trusts the server it is pointed at (TLS checks the name). The server trusts a worker's
  seed-check numbers and failure statuses, which only move schedules, and only for torrents it holds
  (D113). It never trusts what a worker says about content.
- At the full 40 queries/s of `shared`, a worker could find more than the default 100,000 new hashes an hour
  (`MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR`). In the 2-hour run it did not come near. If `collect.capped` keeps growing, raise it.

### After a token leak

Someone with a worker token can store metadata they made up, up to
`MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR` (100,000) new hashes an hour (§1, "DHT", item 7), and report wrong seed counts.

1. Remove the token from `MAGNETAR_WORKER_TOKENS` and restart the server. Until then the worker goes on storing.
2. Delete what the token added, and have its seed checks done again. With Docker:

   ```sh
   docker compose exec magnetar magnetar-server forget-worker <name>
   docker compose exec magnetar magnetar-server recheck-worker <name>
   ```

   `forget-worker` removes every torrent description and header probe this worker supplied; a torrent that a Nostr
   publisher also lists stays, without them. `recheck-worker` makes every torrent whose counts came from
   this worker due now and no longer shows those counts as current. Both print what they did, and can be run again. Counts
   and the search index follow. Points in the seed-count history stay until they expire.
3. A worker can also block a hash it triaged itself. To undo all blocks reported by
   workers: `DELETE FROM blocked_infohashes WHERE origin = 'worker'`. These blocks stop the DHT
   crawl from fetching the hash, but **not a Nostr event** for it (D113): the server screens that
   event itself, and its own block then replaces the worker's.
4. A worker can also add made-up countries and networks to the crawl map, as many as it likes, and
   `forget-worker` does not remove them. The counts do not say which worker sent them, so this removes the whole
   DHT layer of the map, honest workers included. With Docker:

   ```sh
   docker compose exec -T db psql -U magnetar magnetar <<'SQL'
   BEGIN;
   DELETE FROM geo_counts_hourly WHERE layer = 'dht';
   DELETE FROM geo_counts_total WHERE layer = 'dht';
   DELETE FROM geo_as_names;
   COMMIT;
   SQL
   docker compose restart magnetar
   ```

   **Lost for good:** the DHT counts of the map, for the last 24 hours and for all time. The Nostr counts stay.
   The network names go too, because a worker can give a false name to a real network. They come back as the
   server sees each network again, and from workers after their restart. Until then the map shows the number.
