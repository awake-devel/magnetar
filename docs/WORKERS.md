# Crawl workers

A crawl worker is a second machine that helps the main server. It runs
`magnetar-server worker` on its own internet line and does two jobs:

- **seed checks**: it takes a share of the torrents whose seeders are due for a check;
- **DHT crawling** (optional): it finds new torrents in the BitTorrent DHT and fetches their
  metadata from peers.

The worker has no database. It sends its results to the main server over HTTPS with its own
token. Postgres, the search index and the API stay on the main server. Design decisions:
ARCHITECTURE.md D96–D100.

**A worker with the shipped default rates can take down a home network.** Read
["Before you start"](#before-you-start-protect-the-router) first. Then:

1. create a token on the server (§2);
2. write the worker's settings, starting from the cautious ones below;
3. start the worker with Docker (§4) or with the static binary (§5);
4. watch the router, and raise one rate at a time.

§1 explains how workers operate; you do not need it to set one up.

```
   app, web ─API token─▶ ┌─────────────── main server ───────────────┐
                         │ Postgres · search index · API             │
                         │ own Nostr crawler, seed checks, (DHT)     │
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

Measured on one consumer router with 128 MB of memory, 16,384 NAT entries and a route cache of
4,096 entries kept for 300 s (D109, README "Network load"):

| Load | Result |
|---|---|
| 75 DHT queries/s, UPnP on | whole network down in about 20 s |
| 12 DHT queries/s | route cache full in 15 min, while a watchdog that looks at packet loss saw nothing |
| about 5 DHT queries/s | estimated limit for that router, **UNVERIFIED** |

### The shipped defaults are too high for a router like that

| Settings | DHT queries/s | New TCP connections/s | Peer lookups at once | Open TCP connections |
|---|---:|---:|---:|---:|
| `docker/compose.worker.yml` as shipped (`aggressive`) | 1000 | 300 | 400 | 350 |
| `packaging/worker.env.example` as shipped (`aggressive`) | 400 | 150 | 160 | 300 |
| binary, only `MAGNETAR_DHT=aggressive` set | 200 | 100 | 80 | 350 |
| binary, only `MAGNETAR_DHT=polite` set | 50 | 25 | 8 | 350 |
| binary, `MAGNETAR_DHT=off` (seed checks only) | 20 | 0 | 0 | 0 |
| **cautious start (below)** | **2** | **1** | **1** | **16** |

**Every row except the last is unsafe behind a small consumer router**: each is above the 12
queries/s that filled the route cache in the table above, `polite` and seed checks alone included.
The first two rows were chosen on two specific lines whose routers took much more (§3). Do not start
from them on a router you have not measured.

### What sends traffic

The query rate is not the whole load. These are all the senders of a worker:

| Sender | Limited by | Counted in `MAGNETAR_DHT_QPS`? | What the router sees |
|---|---|---|---|
| DHT queries: sampling, peer lookups, upkeep | `MAGNETAR_DHT_QPS` | yes | up to one new address per query |
| Metadata fetches (TCP) | `MAGNETAR_DHT_TCP_RATE` (default: half the query rate, at least 5/s), `MAGNETAR_DHT_TCP_MAX` | **no** | one new address per attempt; an attempt nobody answers can hold a NAT entry for 120 s |
| Header probes (TCP, off by default) | the same two TCP limits, `MAGNETAR_PROBE_*` | **no** | more connection attempts, and longer connections |
| DHT walks of the seed checks | `MAGNETAR_DHT_QPS` with the DHT crawler on, else `MAGNETAR_LIVENESS_DHT_QPS` (20) | yes, with the crawler on | about 40 queries per walk, from a new local port each time, so known addresses add NAT entries too |
| Tracker scrapes of the seed checks | same pace: one turn per tracker and batch | the first contact only | one address per tracker; name lookups, redirects and further requests to the same tracker are not counted |
| Answers to other DHT nodes (`aggressive` only) | fixed: 300/s, 5/s per address | **no** | with UPnP or a port forward, every stranger who asks adds an entry |
| Router health probe | fixed: one connection to each `MAGNETAR_DHT_PROBE` target every 2 s | **no** | two addresses, always the same |
| Main server API, crawl map database download | none | **no** | a few fixed addresses |

The limits are per process. If the main server is behind the same router, add its traffic:
its own seed checks (20/s by default, DHT walks included), Nostr relays, and the download
engine, which runs its own DHT without any pace. In the server's `.env`, set:

```sh
MAGNETAR_DHT=off
MAGNETAR_LIVENESS_DHT=false
MAGNETAR_LIVENESS_DHT_QPS=1
MAGNETAR_DOWNLOADS=false
```

`MAGNETAR_LIVENESS_DHT_QPS` also paces the server's tracker scrapes.

### Cautious start

**UNVERIFIED:** these values are an estimate for a small router, calculated from the
measurements above. They have not been tested on one. If your router is already short of
entries, even they can be too much.

**Stage 1: seed checks through trackers only.** No DHT traffic.

```sh
MAGNETAR_DHT=off
MAGNETAR_DHT_UPNP=false
MAGNETAR_LIVENESS_DHT=false
MAGNETAR_LIVENESS_DHT_QPS=1
MAGNETAR_WORKER_LIVENESS_BATCH=100
MAGNETAR_PROBE=false
```

Here `MAGNETAR_LIVENESS_DHT_QPS` paces the tracker contacts: at most 1 per second. Torrents
that no tracker knows stay "unknown".

**Stage 2: add a slow DHT crawl**, after at least a day without trouble. Replace the first line
and add the others:

```sh
MAGNETAR_DHT=polite
MAGNETAR_DHT_QPS=2
MAGNETAR_DHT_TCP_RATE=1
MAGNETAR_DHT_TCP_MAX=16
MAGNETAR_DHT_PEER_LOOKUPS=1
MAGNETAR_DHT_FETCH_CONCURRENCY=2
```

The reasoning:

- 2 queries and 1 TCP attempt per second reach at most about 3 new addresses per second. Over
  300 s that is about 900 entries, under a quarter of the 4,096-entry route cache. The rest of
  the network needs the other three quarters.
- In the NAT table, 2 UDP entries per second kept for 180 s and 1 TCP attempt per second kept
  for 120 s make about 500 entries.
- `polite` does not answer other nodes and needs no open port, so strangers add nothing.
- `MAGNETAR_DHT_TCP_RATE` must be set by hand. Left out of the binary's settings it is at least
  5/s, more than the whole query budget here. Left out of `docker/worker.env` it is 300/s.
- One lookup at a time costs about 2.35 queries/s (D114), so more lookups would only queue.
- `MAGNETAR_LIVENESS_DHT=false` keeps seed-check walks from competing for the same 2 queries/s.

Editing the file changes nothing until the worker restarts. Apply it with one of these:

```sh
docker compose -f docker/compose.worker.yml --env-file docker/worker.env up -d    # Docker (§4)
sudo systemctl restart magnetar-worker                                            # systemd (§5 B)
```

With Compose, `polite` runs 4 DHT nodes instead of 1, because the file fixes that number. They share
the one query rate, so the load does not multiply.

Expect few new torrents at this rate. The goal of this stage is to learn what the router takes.

Also remove any port forward for UDP 6891-6894 on the router, and leave UPnP off.

### What to watch, and when to stop

| Watch | Stop the worker when |
|---|---|
| Web pages and calls on **another** device of the network | they become slow or fail |
| Latency from another device to the router and to a public address, compared with before the start | it stays clearly higher |
| The router's own page, if it shows NAT sessions or active connections | it passes half of the maximum, or keeps growing after 10 min |
| The worker's log | it says `router looks saturated` |
| `workers[].dht.brake_active` and `health_brakes` in `GET /api/v1/stats` (DHT crawler on) | a brake was active |

To stop it: `docker compose -f docker/compose.worker.yml --env-file docker/worker.env stop`, or
`sudo systemctl stop magnetar-worker`. Entries expire within minutes. If the network does not
come back, restart the router.

The worker has a built-in brake: when connections to the `MAGNETAR_DHT_PROBE` targets slow down
or fail, it cuts its query and TCP rates to 1/2, 1/4, then 1/8. Leave it on, but do not count on
it: it reacts only when the router already suffers. The memory governor (§1) also checks
connection tracking, but on the worker's own machine, never on the router.

### Raising the rates

1. Change one setting, by a small step.
2. Wait several hours, at a time when the network is in use. A short test proves nothing: at
   12 queries/s the measured router took 15 minutes to fail.
3. Keep the sum of `MAGNETAR_DHT_QPS` and `MAGNETAR_DHT_TCP_RATE` at 5 per second or less unless
   you know your router's table sizes. Count every worker and server behind that router.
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
are never fatal: the worker retries (2 s doubling to 60 s), so a server restart only pauses
it. Rule: run the same Magnetar version on the server and its workers; the number moves with
any change an older peer could misread.

### Endpoints (all `POST`, JSON, worker token)

| Path | Body → answer | |
|---|---|---|
| `/api/v1/worker/hello` | `Hello {version, arch, liveness, dht, dht_ports, metadata_max, blocklist_version}` → `HelloResponse {name, server_version, worker_api, lease_secs, max_lease, max_triage, max_results, max_body, metadata_max}` | at start, and again after a failed heartbeat or when a heartbeat answer asks for it, until one gets through (D146) |
| `/api/v1/worker/heartbeat` | `Heartbeat {uptime_secs, rss_mb, mem_available_mb, pressure, dht}` → 204, or 200 `{hello_needed: true}` when the server has no hello for the worker (it restarted, D146) | every 30 s |
| `/api/v1/worker/liveness/lease` | `{max}` → `Lease {expires_at, items:[{infohash, trackers}]}` | |
| `/api/v1/worker/liveness/results` | `{results:[Liveness]}` → `{accepted, ignored}` | |
| `/api/v1/worker/liveness/release` | `{infohashes}` → `{accepted, ignored}` | unchecked leases given back at stop |
| `/api/v1/worker/dht/triage` | `{items:[{h, via}]}` (≤ 2000, ≤ 1 MiB) → `{fetch:[h], blocked, known, capped}` | `capped`: new hashes over the worker's hourly cap (D113) |
| `/api/v1/worker/dht/results` | `{items:[DhtResult]}` (≤ 1000, ≤ 32 MiB) → `{stored, not_new, blocked, rejected, applied, ignored}` | |
| `/api/v1/worker/probe/lease` | `{max}` (≤ 256, ≤ 64 KiB) → `ProbeLease {expires_at, infohashes, filling}` | probe backfill (D118, item 9) |
| `/api/v1/worker/probe/release` | `{infohashes}` (≤ 1 MiB) → `{accepted, ignored}` | unworked backfill leases given back at stop |

Hello, heartbeat and lease bodies are limited to 64 KiB, triage and release bodies to 1 MiB
(413 above; the 32 MiB limit is for the two result uploads, D113). A worker sends at most 2000
node-count rows and 1000 AS names with one triage (the rest goes with the next one), so a full
triage stays under ~800 KB. The server drops control characters from `version`, `arch` and the DHT
`mode` and keeps at most 64 characters of each and 64 DHT ports before it logs, stores or
shows them in `/api/v1/stats` (D111).

`DhtResult = {sighted, via, peers_seen, kind, …}` with `kind` one of `metadata {raw}` (the raw
bencoded info dict, base64), `blocked {v1?, tier, rule_version}` (hash only), `private`
(sent only by workers older than D119: a BEP 27 private dict now goes up as `metadata`),
`v2_only`, `invalid {code}`, `oversize`, `failed {code}`.

### Seed checks: leases (D98)

`liveness_leases (infohash, worker, leased_at, expires_at)`. A lease is taken in one
transaction under an advisory lock: the server's own due query (lanes, due order, D45), then
`liveness_schedule.due_at` moved to the lease's end and the holder recorded. So:

- **never two holders on one infohash**: the server's own batches claim the same way
  (holder `''`, 30 min), so a worker never gets what the server is checking and vice versa;
- **a dead worker's work comes back** with no cleanup: at the lease's end (`MAGNETAR_WORKER_LEASE_SECS`,
  default 900 s) its rows are simply due again, for anyone;
- results are accepted only from the worker that still holds the row (a late answer for an
  infohash re-leased to someone else, or already checked by a forced check, is `ignored`);
  they go through the server's own `write_results` (result, next due time, streaks, history,
  search-index change log), i.e. exactly as if the server had checked them. The worker's
  `checked_at` is clamped to the lease window; `expires_at` is the server's schedule;
- writing any result deletes the lease row; the hourly maintenance removes rows a day past
  their end.

The worker checks with the same `core::liveness::Scraper` as the server (`MAGNETAR_LIVENESS_*`
apply to it), from its own line: trackers see another IP, so the per-tracker rate limit
(1 request/s) is per machine and the fleet's throughput adds up.

### DHT: dedupe and verification (D97)

1. The worker's own nodes (own BEP 42 ids for its external IP, own ports) sample and listen.
2. New hashes pass the worker's in-memory seen filter, then go to the server in batches
   (≤ 1000 / 1 s). The server runs **its own** triage (`dht::store::triage`): blocked → drop,
   already known → drop, in `dht_seen` and not due → drop, else `queued` with a 1 h lease. The
   answer lists what this worker may fetch. A second worker (or the server's crawler) asking
   about the same hash during that hour gets nothing: the whole fleet fetches each hash once.
   A worker that dies leaves leased rows that the server's retry loop takes back after 1 h
   (when the server's own crawler runs; else they wait for a later sighting).
3. The worker collects peers and fetches the info dict, keeps the **raw bytes**, classifies
   it and runs the hard blocklist (D53) on every name/path variant **before anything leaves
   the machine**: a blocked torrent is reported as `blocked` with its hash (and a hybrid's
   SHA-1) only: no name, no file, no dict. The server records the sighted hash in
   `blocked_infohashes` (origin `worker`), only when this worker holds it (see 6). The claimed
   hybrid SHA-1 is not used (D113): the server never saw the dict, and the claim let a worker
   block any hash; a hybrid sighted under its v1 is fetched and screened on its own.
4. Otherwise the raw dict is uploaded. The server **verifies it again**
   (`metainfo::outcome_from_raw`: size ≤ its `MAGNETAR_DHT_METADATA_MAX`, SHA-1 or truncated
   SHA-256 of the exact bytes = the infohash, value count before decoding, parse), then hands
   it to its crawler's own writer (`persist_batch`): **its** classifier (adult category, D52,
   D69) and **its** blocklist run, then the row is stored. A mismatching dict is `rejected`
   and logged by hash; the row keeps its lease. The wire format has no field for a category or
   a verdict on a dict: nothing a worker says about content is trusted.
5. Statuses (`no_peers`, other failures with the 1 h / 6 h / 24 h backoff, private, v2-only,
   invalid) are applied only to hashes the worker holds (see 6). `oversize` is final only from
   a worker whose limit is at least the server's; a worker with a smaller limit (4 MiB, say) leaves the
   torrent to someone with room (normal backoff). A worker without a hello on record (a
   restarted server, D146) has an unknown limit and counts as smaller.
6. **Holders (D113).** Triage records the worker it queued a hash for in `dht_seen.holder`
   (NULL = the server's own crawler; its retry loop takes a row back by clearing it). Every
   item of an upload, dict or status, is for a hash this worker holds, or it is `ignored`
   before anything is decoded: a worker cannot upload a dict or a status for a hash another
   worker or the server holds. A due row another worker holds (an expired lease, or a
   failure's backoff over) is handed to a second worker only once it is 1 h past due
   (`TAKEOVER_GRACE_SECS`), also when the server's retry loop never runs (DHT off on the
   server); the holder itself and the server's own crawler may take it at once. Within one
   upload each hash counts once: its first item that decodes and verifies (a malformed or
   forged copy does not shadow a good one after it).

   This does **not** stop a worker token holder from storing dicts it made up: a worker
   chooses what it triages, so it can triage `sha1(D)` for a dict D of its own, be handed the
   new hash, and upload D (it verifies). Two limits: each worker may queue at most
   `MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR` new hashes an hour (default 100 000; re-queued
   hashes do not count, the triage answer's `capped` says how many were left out), and every
   row stored from a worker's dict records it in `dht_torrents.supplied_by` (NULL = the
   server's own crawler and every row stored before migration `20261104120000`), so what one
   token added can be removed (§7). The server's own classifier and blocklist still run on
   every such dict.
7. **Upload slots (D113).** `dht/results` and `liveness/results` take a slot before their body
   is read: 4 server-wide (one 32 MiB upload holds ~90 MB while parsed), 2 per worker. With
   none free the server answers 503 with `Retry-After: 5`, and the worker retries with backoff.
   Every other worker route takes a small slot the same way (6 per worker, 16 server-wide,
   bodies ≤ 1 MiB; 503 with `Retry-After: 1`); an honest worker has at most ~4 in flight.
   The worker retries only 408, 429 and 5xx (and network errors); any other 4xx (400, 413,
   422) refuses that body for good, so the worker splits it in halves and drops a single
   refused item with a warning (`upload_dropped` in its report), instead of resending it
   forever.
8. **Header probes (D117, docs/PROBES.md; `MAGNETAR_PROBE`, off by default).** On a worker
   with probes on, a verified dict that passed step 3 (not blocked, dict ≤ 2 MiB; adult and
   BEP 27 private dicts included, D119)
   keeps its metadata connection: while no brake or pressure is on and a probe slot and turn
   are free, the probe reads the few blocks sniff needs and its report rides with the dict
   (`DhtResult.probe`) once it ends (≤ 45 s; a stop sends the dict without it). Only
   detections of confidence 80+ travel, with display indexes and no paths. The server checks
   every field against **its own** file list (index, size) and sniff's label registry, and
   stores it (`probe_attrs`, `probe_files`, `supplied_by` = the worker) only for a row it
   stored itself and did not block (adult included, D119); a refused probe never costs its
   dict (`DhtAck.probe_stored` / `probe_rejected`). The server never probes.
9. **Probe backfill (D118, docs/PROBES.md §10; `MAGNETAR_PROBE_BACKFILL`, off by default,
   needs `MAGNETAR_PROBE`).** The worker leases indexed torrents (`probe/lease`: DHT rows and
   Nostr-only rows, never probed, not blocked, adult included, most known seeders first) and queues
   them like triaged hashes: same peer lookup, fetcher, screen and probe gates; a backfill
   dict waits up to 30 s for its probe turn instead of being skipped. It uploads on
   `dht/results`, where **a hash leased to that worker and not answered yet counts as held**
   (the D113 rule, extended): its verified dict is stored also when the infohash is known from
   Nostr (that torrent gets its DHT row, `supplied_by` = the worker), an existing DHT row is
   `not_new` and never rewritten, the probe is stored as in item 8, and the lease is consumed:
   a stored probe deletes the queue row, anything else (no peers, a failed fetch, no probe) is
   retried after 6 h, 3 days, 14 days and closed after the 4th attempt (a `private` status
   from a worker older than D119 too); v2-only / invalid / oversize dicts and worker block
   reports close it (a worker's block report never
   blocks a leased hash). Backfill statuses never touch `dht_seen`. With
   `MAGNETAR_DHT_DISCOVER=false` the worker samples nothing and triages nothing: its DHT node
   only looks peers up for the backfill.

### What a worker keeps (D100)

`<state dir>/dht.json` (identity: external IP, node ids, the ports they were made for; up to
1000 good contacts), written atomically every 10 min and at stop, and `<state dir>/heartbeat`
(unix time of the last accepted heartbeat, for health checks). State dir:
`MAGNETAR_WORKER_STATE_DIR`, default `$XDG_STATE_HOME/magnetar/worker` or
`~/.local/state/magnetar/worker`. No seen-cache is persisted (the server's triage is the
dedupe; the Bloom filter only saves requests) and no SQLite: the workspace dropped `rusqlite`
with the ffi crate (D79), and two small files need no database.

### Bounded memory (D100)

| | binary default (worker) | `packaging/worker.env.example` |
|---|---|---|
| crawl pool `MAGNETAR_DHT_POOL` | 200 000 (~20 MB; server default 1 M) | 100 000 |
| fetch queue | 20 000 | same |
| seen filter | 2 × 4 MiB | same |
| fetches in flight `MAGNETAR_DHT_FETCH_CONCURRENCY` | 64 | 32 |
| largest dict `MAGNETAR_DHT_METADATA_MAX` | 16 MiB (never above the server's) | 4 MiB |
| metadata in flight | 4 × max dict, 8–256 MiB; 2 decodes at once | 16 MiB |
| upload buffer `MAGNETAR_WORKER_UPLOAD_BUFFER_MB` | 16 (fetching waits when full) | 8 |

The **governor** reads `MemAvailable`, the worker's RSS and `nf_conntrack_count/max` every
5 s. Below `MAGNETAR_WORKER_MIN_FREE_MB` (default 250) or above `MAGNETAR_WORKER_RSS_MAX_MB`
(default off) it pauses DHT sampling and new seed-check leases and halves the
KRPC and TCP rates (released 50 MB above the floor / under 90 % of the ceiling). Connection
tracking on the worker's own machine above 90 % halves the rates until it is under
80 %; the router's table is not visible to it. On top of that the router **health probe** of
D66 (`MAGNETAR_DHT_PROBE`) brakes as on the server. Measured RSS: §6.

### Crawl map (D105)

With `MAGNETAR_GEOIP` on, each triage item also carries `cc` / `asn` of the node that told the
worker about the hash, and the request carries `geo_nodes` (node counts by code) and
`as_names`. These are optional fields: the worker API version stays **1**; an older server
ignores them, an older worker's hashes are not located. No address leaves the worker.

### Stats

`GET /api/v1/stats` (API token) → `workers: [WorkerStats]`, one per configured token:
`name, connected` (heard from in 2 min), `version, arch, first_seen, last_seen, uptime_secs,
leases_held, liveness_results_total, liveness_results_per_min, triaged_total, queued_total,
metadata_total, metadata_per_min, stored_total, blocked_total, rejected_total, rss_mb,
mem_available_mb, pressure` and `dht {mode, nodes, ports, qps, answered_share, brake_active,
health_brakes, sampling_paused, routing_nodes, pool, queue, unique_per_min, metadata_per_min,
upload_backlog, external_ip_known, probe, discover, backfill}` (`probe`: header-probe counters
when on, D117: `upload, started, ok, partial, choked, no_pieces, failed, skipped [[reason, n]],
bytes_in, uploaded, files, verified_files, surprises`; `discover`: `MAGNETAR_DHT_DISCOVER`;
`backfill`, D118: `leased, released, outstanding, no_peers, failed, fetched, probed, unprobed,
lease_errors`), plus `backfill_leased_total, backfill_probed_total, backfill_unprobed_total`
counted by the server. The queue itself is `probe_backfill {waiting, leased, retrying,
remaining, closed [[outcome, n]], probed, filling, filled_at, at}` at the top level of the
stats (recomputed at most once a minute). Rates are counted by the server from what it accepted
(10-minute window); memory and DHT come from the last heartbeat. Older apps ignore the field.

## 2. Server setup

1. Make one token per worker: run `openssl rand -hex 32` once for each.
2. Add one line to the server's environment (`.env` with Docker Compose, the env file of the
   native binary otherwise). Each entry is a name of your choice, a colon and the token:

   ```sh
   MAGNETAR_WORKER_TOKENS=pc:<token 1>,pi:<token 2>
   ```

   Write the tokens out: `$(openssl ...)` is not run inside an env file.
3. If the server is behind the same small router as a worker, or behind one of its own, apply
   the server settings of ["Before you start"](#before-you-start-protect-the-router).
4. Restart the server (`docker compose up -d` with Compose). It logs
   `crawl workers: 2 token(s) configured`, and `GET /health` lists the feature `workers`.
5. Make the server reachable from the worker's machine. By default it listens on `127.0.0.1:8787`,
   so no other machine can connect. The choices are Tailscale, a reverse proxy or the LAN:
   [DOCKER.md](DOCKER.md#exposure) for Compose, [LINUX.md](LINUX.md#reaching-it-from-the-phone) for
   the native binary. With Tailscale, install it on the worker's machine too, in the same tailnet.
6. On the worker's machine, test the address:

   ```sh
   curl https://<server>.<tailnet>.ts.net:8443/health
   ```

   It must answer, and `features` must contain `workers`. Use exactly this address, port included, as
   `MAGNETAR_WORKER_SERVER`. Leave the port out only if the server is published on 443, as the
   Tailscale sidecar of `compose.yml` does.

`compose.yml` passes `MAGNETAR_WORKER_TOKENS`, `MAGNETAR_WORKER_LEASE_SECS` (default 900) and
`MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR` (default 100000) to the server.

The server keeps doing its own work; the workers add to it.

## 3. Worker configuration

The defaults below are the binary's. `docker/compose.worker.yml` replaces several of them with
higher ones: see "Compose default".

| Variable | Binary default | Compose default | Meaning |
|---|---|---|---|
| `MAGNETAR_WORKER_SERVER` | required | required | the server's base URL with its port, e.g. `https://<server>.<tailnet>.ts.net:8443` (§2, step 6) |
| `MAGNETAR_WORKER_TOKEN` | required | required | this worker's token, without its name |
| `MAGNETAR_WORKER_STATE_DIR` | `<state dir>/worker` | in the `/data` volume | identity and contacts (§1) |
| `MAGNETAR_WORKER_LIVENESS` | `true` | same | take seed-check leases |
| `MAGNETAR_WORKER_LIVENESS_BATCH` | `500` | `1000` | torrents per lease (at most the server's `MAGNETAR_LIVENESS_BATCH`) |
| `MAGNETAR_WORKER_MIN_FREE_MB` | `250` | same | slow down below this much available memory, 0 = off |
| `MAGNETAR_WORKER_RSS_MAX_MB` | `0` (off) | same | slow down above this much memory used by the worker |
| `MAGNETAR_WORKER_UPLOAD_BUFFER_MB` | `16` | same | results waiting for upload |
| `MAGNETAR_DHT` | `off` | **`aggressive`** | `off` = seed checks only; `polite` = sampling only, answers nobody; `aggressive` = also listens on open UDP ports |
| `MAGNETAR_DHT_QPS` | `200` aggressive, `50` polite | **`1000`** | DHT queries per second |
| `MAGNETAR_DHT_TCP_RATE` | half of the query rate, 5 to 150 | **`300`** | new TCP connections per second for metadata |
| `MAGNETAR_DHT_TCP_MAX` | `350` | same | TCP connections open at once |
| `MAGNETAR_DHT_PEER_LOOKUPS` | 0.4 × the query rate (8 to 4096) aggressive, `8` polite | not set | peer lookups at once |
| `MAGNETAR_DHT_FETCH_CONCURRENCY` | `64` aggressive, `16` polite | `128` | metadata fetches at once |
| `MAGNETAR_DHT_POOL` | `200000` | `1000000` | DHT nodes kept in memory |
| `MAGNETAR_DHT_UPNP` | **off** on workers | `false` | `true` opens the UDP ports on the router. Ask the owner of the router first |
| `MAGNETAR_DHT_PORT`, `MAGNETAR_DHT_NODES` | `6891`; `4` aggressive, `1` polite | fixed: `6891`, `4` | first UDP port and number of DHT nodes |
| `MAGNETAR_DHT_PROBE` | `1.1.1.1:443,9.9.9.9:443` | same | targets of the router health probe; `off` also removes the brake |
| `MAGNETAR_DHT_DISCOVER` | `true` | same | `false` = no new torrents, only lookups for the probe backfill (D118) |
| `MAGNETAR_LIVENESS_DHT` | `true` | not set | DHT walks for torrents no tracker answered |
| `MAGNETAR_LIVENESS_DHT_QPS` | `20` | same | pace of the seed checks while `MAGNETAR_DHT=off`. **No effect with the DHT crawler on**: they then share `MAGNETAR_DHT_QPS` (D109) |
| `MAGNETAR_LIVENESS_DHT_CONCURRENCY` | `32` | same | walks at once; the pace allows fewer (5 at 20 queries/s) |
| `MAGNETAR_BLOCKLIST_FILE` | unset | not set | extra blocklist terms; the server screens again anyway |
| `MAGNETAR_GEOIP` | `on` | same | crawl map (docs/CRAWLMAP.md): the country and network database is downloaded into `<state dir>/geoip`. `on` takes about 18 MB of memory, `country` about 8 MB. Only codes are sent, never an address |

The other `MAGNETAR_DHT_*` and `MAGNETAR_LIVENESS_*` settings work as on the server
(docs/CONFIG.md). Header probes: docs/PROBES.md. `DATABASE_URL` and `MAGNETAR_API_TOKEN` are not
used.

`magnetar-server worker --seconds N` runs for N seconds. When a worker stops, it prints a JSON
report: seed checks, DHT counters, the server's answers, memory and CPU.

| Exit status | Meaning |
|---|---|
| 0 | stopped normally |
| 1 | an error, e.g. a UDP port already in use |
| 2 | refused by the server (token, version, workers not enabled) |

### Profiles (for routers you have measured)

Start with the [cautious settings](#cautious-start). The numbers in this section come from two
home lines whose consumer routers take far more than the one described above. **They are not a
recommendation for another router.**

Each step ran for only 5 minutes, and the harness stopped at the first router fault
(docs/benchmarks/2026-10-31-worker-collectors). The kept settings are about two thirds of the
last step without a fault:

| | x86_64 PC, 4 cores | Raspberry Pi 3B, 905 MB |
|---|---|---|
| Last step without a fault | 384 lookups, TCP 300/s: 837 queries/s | 256 lookups, TCP 200/s: 591 queries/s |
| Fault at | 512 lookups, after 75 s: outside addresses unreachable | 384 lookups, after 47 s: the router stopped answering |
| `MAGNETAR_DHT_PEER_LOOKUPS` kept | 256 | 128 |
| `MAGNETAR_DHT_QPS` | 700 | 450 |
| `MAGNETAR_DHT_TCP_RATE` | 200 | 150 |
| `MAGNETAR_DHT_FETCH_CONCURRENCY` | 192 | 64 |
| `MAGNETAR_DHT_TCP_MAX` | 450 | 350 |
| Torrents stored per minute | about 420 | about 240 |

- **The number of peer lookups sets the real load**, not only the query rate: each lookup costs
  about 2.35 queries/s (D114). When `MAGNETAR_DHT_PEER_LOOKUPS` is not set, it is 0.4 × the query
  rate.
- **The shipped files are older than this measurement.** They were written when lookups were fixed
  at 64, which held the real rate near 180 queries/s. The compose file's 1000 queries/s now means
  400 lookups: more than the last step without a fault on the very line it was made for.
- On the PC, 256 lookups used up to 422 MB of memory over 8 h. With the systemd unit of §5, raise
  its limits (`MemoryHigh=900M`, `MemoryMax=1200M`, with `systemctl edit magnetar-worker`).
- On the Pi, an earlier benchmark (2026-10-26) first hit its own connection-tracking table (7,680
  entries). `sysctl net.netfilter.nf_conntrack_max=32768` (root) raises it. That changes the Pi,
  not the router.

Memory settings for a machine with about 1 GB, whatever the rates (`packaging/worker.env.example`
has all but the last):

```sh
MAGNETAR_DHT_POOL=100000
MAGNETAR_DHT_METADATA_MAX=4194304
MAGNETAR_WORKER_RSS_MAX_MB=200
MAGNETAR_WORKER_MIN_FREE_MB=250
MAGNETAR_WORKER_UPLOAD_BUFFER_MB=8
MAGNETAR_GEOIP=country
```

**Header probes** (D117) are off by default. When switched on, they use the same TCP limits as the
metadata fetches and add load:

| | `MAGNETAR_PROBE_PER_MIN` | `MAGNETAR_PROBE_PARALLEL` |
|---|---:|---:|
| Binary default | 30 | 8 |
| `docker/compose.worker.yml` | 120 | 32 |
| `packaging/worker.env.example` | 12 | 4 |

The load of these values on a line and its router is **UNVERIFIED**. Do not turn probes on while
you are still raising the crawl rates. Read README "Legal" first: probes download parts of files.

## 4. Deploy with Docker

`docker/compose.worker.yml` runs only the worker. It has no database, publishes only its DHT UDP
ports and keeps its state in a volume.

1. Get a checkout of the same version as the server:

   ```sh
   git clone --branch v0.3.2-redeploy1 https://github.com/awake-devel/magnetar
   cd magnetar
   ```

2. Write the settings file. **Do not skip the rates: without them the compose file uses 1000
   queries/s and 300 TCP connections/s.** This is stage 1 of the
   [cautious start](#cautious-start):

   ```sh
   cat > docker/worker.env <<'END'
   MAGNETAR_WORKER_SERVER=https://<server>.<tailnet>.ts.net:8443
   MAGNETAR_WORKER_TOKEN=<this worker's token>
   MAGNETAR_VERSION=0.3.2-redeploy1
   MAGNETAR_DHT=off
   MAGNETAR_DHT_UPNP=false
   MAGNETAR_LIVENESS_DHT=false
   MAGNETAR_LIVENESS_DHT_QPS=1
   MAGNETAR_WORKER_LIVENESS_BATCH=100
   MAGNETAR_PROBE=false
   END
   chmod 600 docker/worker.env
   ```

   `MAGNETAR_VERSION` is the image tag. Without it Compose takes `latest`, which never points to a
   pre-release and so may be older than your server.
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
  and token.
- Settings the compose file does not list (`MAGNETAR_LIVENESS_DHT`, `MAGNETAR_DHT_PEER_LOOKUPS`,
  `MAGNETAR_DHT_METADATA_MAX`, ...) also reach the container, through its `env_file:` (D113).
- `docker/worker.env` holds the token. It is gitignored; keep it at mode 600.
- `MAGNETAR_DHT_PORT` and `MAGNETAR_DHT_NODES` are fixed, because they must match the `ports:`
  mapping. UDP ports 6891-6894 must be free on the host; `MAGNETAR_DHT_PUBLISH` changes the host side.
- Docker may not resolve a Tailscale name. Check with
  `docker compose -f docker/compose.worker.yml --env-file docker/worker.env exec worker getent hosts <server>.<tailnet>.ts.net`.
  If it prints nothing, set `MAGNETAR_WORKER_SERVER_HOST` (the server's name) and
  `MAGNETAR_WORKER_SERVER_IP` (its `tailscale ip -4`) in `docker/worker.env`. TLS still checks the name.
- The container is healthy when the server accepted a heartbeat in the last 3 minutes.
- `restart: unless-stopped` restarts the worker after a crash or a reboot. After a refusal by the
  server (exit status 2) it also restarts it again and again: check the log.

## 5. Deploy the static binary (Linux, Raspberry Pi)

A Raspberry Pi needs a 64-bit OS (aarch64). The commands below use the aarch64 binary; on a PC,
use `magnetar-server-x86_64-linux`.

1. Download the binary and `SHA256SUMS` from the release of the server's version, and check it:

   ```sh
   base=https://github.com/awake-devel/magnetar/releases/download/v0.3.2-redeploy1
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
MAGNETAR_DHT=off
MAGNETAR_DHT_UPNP=false
MAGNETAR_LIVENESS_DHT=false
MAGNETAR_LIVENESS_DHT_QPS=1
MAGNETAR_WORKER_LIVENESS_BATCH=100
MAGNETAR_PROBE=false
END
)
set -a; . ~/.config/magnetar/worker.env; set +a
nohup ~/.local/bin/magnetar-server worker >> ~/.local/state/magnetar-worker.log 2>&1 &
```

To stop it cleanly, use `kill -TERM <pid>`: it gives its leases back, saves its state and prints its
report.

**B. A systemd service** (`packaging/magnetar-worker.service`). Get a checkout as in §4 step 1, and
run the commands below in it, with the downloaded binary in the same folder. The service runs as its own
system user with a read-only system, keeps its state in `/var/lib/magnetar-worker`, and is limited to
300 MB of memory (`MemoryHigh=220M`, `MemoryMax=300M`). It restarts after a failure, but not after a
refusal by the server (exit status 2).

```sh
sudo install -m 755 magnetar-server-aarch64-linux /usr/local/bin/magnetar-server
sudo useradd --system --no-create-home --shell /usr/sbin/nologin magnetar-worker
sudo install -d -m 755 /etc/magnetar
sudo install -m 600 -o root -g root packaging/worker.env.example /etc/magnetar/worker.env
sudoedit /etc/magnetar/worker.env
```

**Edit the rates before you start the service.** The example file ships 400 queries/s and 150 TCP
connections/s. Set the server URL (with its port: the example has none) and the token, change the lines that exist to the values of the
[cautious start](#cautious-start), and add the missing ones (`MAGNETAR_LIVENESS_DHT`,
`MAGNETAR_LIVENESS_DHT_QPS`, and `MAGNETAR_DHT_PEER_LOOKUPS` for stage 2). Then:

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

Before you restart it on a home line, check the rates in its settings file. A Docker worker whose
`docker/worker.env` sets neither `MAGNETAR_DHT` nor the rates crawls the DHT at 1000 queries/s and
300 TCP connections/s: use the [cautious start](#cautious-start).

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

## 6. Measured

**Live run, 2026-10-27, on a laptop.** One worker ran for 600 s next to a main server with an empty
test database, on the same line; another crawler was running on that line too. These rates are not a
recommendation: this line's router was not the limit during 10 minutes, and a crawl that lasts longer
can still fill its tables.

Settings: `aggressive`, 300 queries/s, 150 TCP attempts/s, 400 open connections, pool 100,000,
32 fetches, dicts up to 4 MiB, RSS ceiling 200 MB, upload buffer 8 MB, 300 torrents per lease.

| | |
|---|---|
| Seed checks by the worker | **7,685** in 49 leases, all accepted; the server's own checker did 3,045 meanwhile; no torrent checked twice, no lease left at the end |
| DHT | 11,098 new hashes sent to the server (8 already known), 4,724 looked up, 3,752 with peers, 1,250 dicts verified, **1,239 stored** (213 classified adult by the server), 11 stopped by the worker's blocklist (recorded as hashes only), 0 rejected, 0 upload errors |
| Rates | 158 queries/s on average (sampling paused for 587 of 600 s because the queue was full, D62), 53 % answered; 86 MB in over TCP, 14 MB in and 10 MB out over UDP |
| Router | health probe baseline 14 ms, 0 failures, 0 brakes |
| Worker | memory peak **105 MB**, 32.8 s of CPU in 600 s (5.5 % of a core) |

**Rate ramps, 2026-10-31**, on two other lines: §3 "Profiles". There a Raspberry Pi 3B used 42 % CPU
at 128 lookups and 67 % at 256.

## 7. Not done / not verified

- **The cautious start is UNVERIFIED**, and so is the behaviour of any setting over many hours on a
  small router.
- Workers do not crawl Nostr relays (D99).
- **Header probes and their backfill** have run on two workers: 688 probes on 2026-11-04 and 657 on
  2026-11-09, of which about 28 % found nothing (D142, D143). The effect of the changes made after
  that, and the load on the line and router, are **UNVERIFIED** (docs/PROBES.md).
- Hashes leased to a worker that dies come back through the server's DHT retry loop only when the
  server's own DHT crawler runs. Otherwise they wait until they are seen again: by another worker at
  least 1 h after the lease's end (D113), or by the same worker at once.
- A worker trusts the server it is pointed at (TLS checks the name). The server trusts a worker's
  seed-check numbers and failure statuses, which only move schedules, and only for hashes it holds
  (D113). It never trusts what a worker says about content.
- The default triage cap and the small-request slots are sized from the 2026-10-27 run. That they
  never hold back an honest worker is **UNVERIFIED**.

### After a token leak

Someone with a worker token can store metadata they made up, up to
`MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR` (100,000) new hashes an hour (§1, "DHT", item 6).

1. Remove the token from `MAGNETAR_WORKER_TOKENS` and restart the server.
2. Delete what the token added. Counts and the search index follow:

   ```sql
   DELETE FROM liveness_schedule s USING dht_torrents d
    WHERE d.infohash = s.infohash AND d.supplied_by = '<name>'
      AND NOT EXISTS (SELECT 1 FROM torrent_infohashes t
                       WHERE t.infohash = s.infohash AND t.events > 0);
   DELETE FROM dht_torrents WHERE supplied_by = '<name>';
   ```

3. Header probes of those rows go with them. Remove the probes the token wrote on other rows:
   `DELETE FROM probe_attrs WHERE supplied_by = '<name>'`. The server cannot check a probe's bytes
   again; it checks every field against its own file list and stores only probes of rows it stored.
4. A worker can also block a hash it triaged itself, or mark it failed. To undo all blocks reported by
   workers: `DELETE FROM blocked_infohashes WHERE origin = 'worker'`. These blocks stop the DHT
   crawlers from fetching the hash, but **not a Nostr event** for it (D113): the server screens that
   event itself, and its own block then replaces the worker's.

Rows stored before migration `20261104120000` have no supplier, and worker blocks recorded before
migration `20261104113000` have origin `dht`. Neither can be told apart from the server's own.
