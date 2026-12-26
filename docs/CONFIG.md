# Configuration reference

Every setting of `magnetar-server`, its default and its range. The source is
`crates/server/src/config.rs`.

- **With Docker**, put settings in `.env` (template: `.env.example`) and run `docker compose up -d`.
  A few settings need one more step: see [Docker Compose](#docker-compose).
- **Without Docker**, set environment variables. docs/LINUX.md shows where the install script keeps them.
- **As a flag**, every `MAGNETAR_X_Y` setting is also `--x-y`, and `DATABASE_URL` is `--database-url`.
  Flags go before the command: `magnetar-server --search-commit-secs 30 serve`. Do not pass secrets as flags:
  other users of the machine can see them in the process list.

Marks such as D109 refer to the decision table in ARCHITECTURE.md.

> **Before you turn on anything with DHT in its name**, or the download engine, read "Network load" in
> the README. Too much of either can overload a consumer router.

## Server: `magnetar-server`

| Command | What it does |
|---|---|
| `serve` | The server: API, web UI, `/relay`, Nostr crawl, seed checks, trust scores, alerts |
| `migrate` | Create or update the database schema, then exit. `serve` does it too |
| `import --from <url> [--pause-ms 50] [--report <file>]` | Copy the torrents of a database of 2026 into the new one, once, then compare both ([DOCKER.md](DOCKER.md#changing-over-from-a-version-of-2026)). The old one is only read |
| `crawl-once [--seconds 600]` | One Nostr crawl pass |
| `selftest` | Check the database, DNS, TLS to a relay, and UDP |
| `enrich [--reimport] [--rematch]` | Refresh the IMDb data, link torrents to titles |
| `enrich-anime [--force]` | The same for the anime data |
| `liveness [--limit 2000]` | Seed-check that many due torrents now |
| `attrs [--force]` | Read language, quality and so on from the names again, if this version does it differently. `--force`: in any case |
| `forget-worker <name>` | After a worker token leaked: delete every torrent description and header probe that worker supplied (docs/WORKERS.md, "After a token leak") |
| `recheck-worker <name>` | After a leak, or wrong counts from a worker: check again every torrent whose seed counts came from it |
| `worker [--seconds N]` | Crawl worker for another server, without a database (docs/WORKERS.md). Runs until stopped unless `--seconds` is given |
| `--version` | Print the version |

Logs go to stderr. The one-shot commands print their report on stdout.

There is no `dht` command any more: only a worker crawls the DHT (D156). For a crawl of limited length, use
`worker --seconds N`.

**One program per database.** `serve` holds a lock on its database and checks it every 10 s. A second
`serve` on the same database stops with exit status 1, and `import` refuses to run beside it (status 2).
If another program takes the lock, for example after a long loss of the connection, `serve` stops with status 1.

| Exit status of `serve` and the commands that write | Meaning |
|---|---|
| 1 | an error, or another program holds the database |
| 2 | refused, nothing was changed: the database was made by a version of 2026, by a newer version or by something else, Postgres is older than 18, or an import into it is not finished |

`import` has its own list in [DOCKER.md](DOCKER.md#changing-over-from-a-version-of-2026), `worker` in docs/WORKERS.md.

The state directory is `$XDG_STATE_HOME/magnetar`, else `~/.local/state/magnetar`. In the image it
is `/data/state/magnetar`. The tables below call it `<state dir>`.

A blank value (`NAME=`) counts as unset for the optional numbers and switches. A blank path, such as
`MAGNETAR_BLOCKLIST_FILE=`, is an error. A setting on the wrong side, such as `MAGNETAR_DHT` on `serve` or
`MAGNETAR_WORKER_TOKENS` on a worker, only logs a warning at start.

### Environment

**Basics**

| Variable | Default | Notes |
|---|---|---|
| `DATABASE_URL` | required, except for `worker` | `postgres://magnetar:<password>@127.0.0.1:5432/magnetar`, or a socket: `postgres://magnetar@localhost/magnetar?host=/run/postgresql`. Compose builds it. Postgres 18 or later |
| `MAGNETAR_DB_POOL` | `10` | Postgres connections in total: half for what people ask for, half for the crawl, at least 2 each. A few more are opened for the lock and for maintenance. Keep it well below Postgres's `max_connections` |
| `MAGNETAR_API_TOKEN` | required for `serve` | Clients send it as `Authorization: Bearer <token>`. Only `GET /health`, the web UI's own files and its sign-in work without it |
| `MAGNETAR_BIND` | `127.0.0.1:8787` | Address the server listens on, in plain HTTP. `compose.yml` fixes `0.0.0.0:8787` inside the container. Put Tailscale or a reverse proxy in front (docs/DEPLOY.md) |
| `MAGNETAR_WEB_UI` | `true` | Serve the web UI (docs/WEB.md). `false`: no web pages, and session cookies are ignored |
| `RUST_LOG` | `info` | Log level, for example `info,magnetar_core=debug` |
| `MAGNETAR_OWN_ADDRS` | unset | Your own public addresses or networks, comma-separated: `203.0.113.7,2001:db8:1:200::/56`. Trackers, relays and peers at these addresses are never contacted. Addresses on the machine's own interfaces are found without it. A server never learns its public IPv4 address by itself (only a crawling worker does): set it here. A bare IPv6 address stands for its /64. A malformed entry stops the process. Workers use it too |

**Trust and alerts**

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_ROOT_NPUB` | unset | Your Nostr public key (npub or hex), the root of the trust scores. Written to the database at every start, so it replaces a root set in the app or web UI. Leave it unset to manage the root there |
| `MAGNETAR_NTFY_TOPIC` | unset (no alerts sent) | ntfy topic for saved-search alerts. Anyone who knows the topic can read it: use a random one, `magnetar-$(openssl rand -hex 12)`. At most one message every 15 min |
| `MAGNETAR_NTFY_URL` | `https://ntfy.sh` once a topic is set | Root URL of the ntfy server |

**Nostr crawl**

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_NOSTR_CRAWL` | `true` | `false`: `serve` contacts no relay. Everything else keeps running. `crawl-once` still crawls |
| `MAGNETAR_CRAWL_INTERVAL_SECS` | `900` | Pause between passes. 1 to 59 count as 60. `0` = continuous: 30 s between passes, 120 s after a failed one |
| `MAGNETAR_CRAWL_MAX_RELAYS` | `30` | Relays per pass (at least 1). Seed relays first, then the most productive ones |
| `MAGNETAR_CRAWL_EXPLORE_RELAYS` | `10` | How many of those are kept for relays that gave nothing yet. `0`: no exploration |
| `MAGNETAR_SEED_RELAYS` | [built-in list](#built-in-seed-relays-architecturemd-9) | Comma-separated `wss://` URLs. Replaces the list and the `crawl.seed_relays` database setting |
| `MAGNETAR_NIP66` | `true` | Find new relays from relay-monitor events (NIP-66), at start and every 6 h |
| `MAGNETAR_NIP66_MONITORS` | `wss://relaypag.es`, `wss://monitorlizard.nostr1.com`, `wss://relay.nostr.watch`, `wss://nos.lol`, `wss://relay.damus.io` | Relays asked for those events |
| `MAGNETAR_NIP66_TRUSTED` | 12 built-in keys | Hex public keys of monitors you trust. Other monitors can add at most 100 relays per run |

**Search index and downloads**

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_SEARCH_INDEX_DIR` | `<state dir>/search-index-v2` | The search index (docs/SEARCH.md). It is derived from the database: delete the directory while the server is stopped to have it built again. A directory that cannot be used stops `serve`, and an index of another database in it is replaced, so do not point it at the `search-index` of 2026 |
| `MAGNETAR_SEARCH_COMMIT_SECS` | `60` | Seconds a change waits at most before searches show it (1 to 3,600). Your own edits and newly blocked torrents do not wait, and 5,000 waiting changes are applied at once. Lower means more disk writes |
| `MAGNETAR_DOWNLOADS` | `false` | Download engine for `serve`. It runs **its own DHT node** and contacts trackers and peers, and none of Magnetar's limits apply to it: leave it off behind a home router (D109, D162). While off, download requests answer 503 |
| `MAGNETAR_DOWNLOAD_DIR` | `~/Downloads/magnetar` | Where downloads go. In the image: `/data/downloads`. The engine's session is in `<state dir>/downloads` |

**Seed checks** (docs/LIVENESS.md)

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_LIVENESS_LOCAL` | `true` | `false`: the server makes no seed checks of its own. Workers, checks asked for in the app and the totals go on. The database setting `liveness.enabled` does the same; the server checks only when both allow it |
| `MAGNETAR_LIVENESS_BATCH` | `2000` | Torrents per batch (1 to 50,000), also the most a worker gets at once. Workers ask for `MAGNETAR_WORKER_LIVENESS_BATCH` |
| `MAGNETAR_LIVENESS_INTERVAL_SECS` | `60` | Pause once nothing more is due (at least 5) |
| `MAGNETAR_LIVENESS_TRACKER_RPS` | `1` | Requests per second to each tracker. One request covers 74 torrents (UDP) or 50 (HTTP) |
| `MAGNETAR_LIVENESS_TRACKER_CONCURRENCY` | `16` | Trackers asked at the same time |
| `MAGNETAR_LIVENESS_FALLBACK_TRACKERS` | `true` | Ask default public trackers about torrents that list none. `false`: only the DHT is asked, if it is on |
| `MAGNETAR_LIVENESS_DHT` | `false` on the server, `true` on a worker | Ask the DHT when no tracker answered. The server leaves this to its workers, within the limits of their lines. **Without a worker, torrents that only the DHT knows are then never checked**: turn it on if your line can take it (about 40 queries per torrent) |
| `MAGNETAR_LIVENESS_DHT_CONCURRENCY` | `32` | DHT lookups at the same time. The query rate caps it further: one lookup per 4 queries per second, so 5 lookups at the default rate of 20 (D109) |
| `MAGNETAR_LIVENESS_DHT_QPS` | `20` | DHT queries and new tracker contacts per second, together (1 to 20,000). It holds with the DHT lookups off too. On a worker that crawls, both take their turns from `MAGNETAR_DHT_QPS`, and the lookups get at most this much of it |

**Limit on what the server contacts** (D150)

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_NET_DESTS` | `1024` | Different public addresses in any 300 s (0 to 1,000,000; `0` = no limit). On a worker the line decides: 128 with `home`, else 1,024 |
| `MAGNETAR_NET_FLOWS` | `20` | New connections per second (1 to 100,000). On a worker: 5 with `home`, 10 with `shared`, 20 with `direct` |

They cover Nostr relays, trackers, TMDB, IMDb, DB-IP, ntfy and the anime lists. They do not cover the DHT, the
download engine or a worker's connections to peers (a worker has limits for all of them together, below).
Addresses on your own network are not counted. A connection over the limit waits, at most 30 s, then is given up
without being counted as a failure of the tracker or relay. The router health probe lowers both when the router
struggles.

**Titles, posters and anime**

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_IMDB` | `true` | Identify films and series with IMDb's free data files: about 293 MB to download, 585 MB in Postgres (docs/ENRICHMENT.md). `false`: no download, only links from IDs given by the publisher |
| `MAGNETAR_IMDB_AKAS` | `false` | Also import translated titles: about 519 MB more to download, 300 MB more in Postgres. After you turn it on, run `magnetar-server enrich --rematch`: an import does not look again at torrents that found no title, and the next one may be a week away (`MAGNETAR_IMDB_REFRESH_HOURS`) |
| `MAGNETAR_IMDB_REFRESH_HOURS` | `168` | Hours between checks for new IMDb files, counted from the last import, not from the start of the server |
| `MAGNETAR_DATASET_DIR` | `<state dir>/datasets` | Where the downloaded files are kept |
| `MAGNETAR_ANIME_DB` | `true` | Identify anime (docs/ENRICHMENT-ANIME.md): about 14 MB, checked weekly |
| `MAGNETAR_ANIME_AOD_URL` | latest release of `cedya77/anime-offline-database` on GitHub | URL or local path of the `.jsonl` or `.jsonl.zst` file. Use a release URL to pin a version |
| `MAGNETAR_ANIME_FRIBB_URL` | `anime-list-full.json` of `Fribb/anime-lists` on GitHub | URL or local path. `none`: do without it, and lose season mapping and the IMDb, TMDB and TVDB ids |
| `MAGNETAR_TMDB_TOKEN` | unset (TMDB off) | Your own TMDB read token (v4) or API key (v3), for posters and overviews (docs/ENRICHMENT-TMDB.md). Only the server uses it |
| `MAGNETAR_TMDB_LANGS` | `en-US,fr-FR` | Languages, preferred first. An overview is shown in the first language that has one |
| `MAGNETAR_TMDB_RPS` | `20` | TMDB requests per second |
| `MAGNETAR_TMDB_PREFETCH_PER_HOUR` | `60` | Titles fetched ahead of time per hour. `0`: only when someone opens one |
| `MAGNETAR_IMAGE_CACHE_DIR` | `$XDG_CACHE_HOME/magnetar/images`, else `~/.cache/magnetar/images` | Poster files. In the image: `/data/.cache/magnetar/images` |

Reading language, quality and similar attributes from torrent names needs no setting (docs/FILTERS.md).
`GET /api/v1/stats` reports how each part is doing (docs/STATS.md), and `GET /health` lists what the
server supports (docs/API.md, "Basics").

### Docker Compose

`compose.yml` reads these from `.env` itself:

| Variable | Default | Notes |
|---|---|---|
| `POSTGRES_PASSWORD` | required | Database password |
| `POSTGRES_USER`, `POSTGRES_DB` | `magnetar` | Database user and name |
| `POSTGRES_MAX_WAL_SIZE` | `8GB` | Disk space for Postgres's write-ahead log between checkpoints (docs/DOCKER.md, "Postgres settings") |
| `POSTGRES_SHARED_BUFFERS` | `2GB` | Postgres page cache. If you set a memory limit, make it at least twice this |
| `MAGNETAR_DB_DIR` | volume `db-v2` | Host directory for the database files instead (absolute path). **`-v2` is added to the name**, and it must not end in a slash (docs/DOCKER.md, "What lives where") |
| `MAGNETAR_VERSION` | `latest` | Image tag: `latest` (newest release that is not a pre-release), an exact version such as `0.4.0`, or `edge` (newest `main`) |
| `MAGNETAR_PUBLISH` | `127.0.0.1:8787` | Host address and port of the API. It is plain HTTP |
| `MAGNETAR_DATA` | volume `magnetar-data` | Host folder to use for `/data` instead |
| `MAGNETAR_UID`, `MAGNETAR_GID` | `10001` | User the server runs as. Set them to the owner of a `MAGNETAR_DATA` folder |
| `MAGNETAR_DHT_PUBLISH` | `6891-6894` | Host UDP ports of the DHT crawler. Only read by `docker/compose.worker.yml` |
| `TS_AUTHKEY`, `TS_HOSTNAME`, `TS_EXTRA_ARGS` | unset, `magnetar`, unset | Optional Tailscale container (docs/DOCKER.md) |

`compose.yml` hands the server only the variables it lists: every setting of this page that the server
reads, except `MAGNETAR_DHT_METADATA_MAX`. Three are fixed there, whatever `.env` says: `MAGNETAR_BIND`,
`MAGNETAR_PROBE` and `MAGNETAR_PROBE_UPLOAD`. To pass another variable, add it in a `compose.override.yml`:

```yaml
services:
  magnetar:
    environment:
      MAGNETAR_DHT_METADATA_MAX: "33554432"
```

### One-time import

Read only by the command `import` ([DOCKER.md](DOCKER.md#changing-over-from-a-version-of-2026)). Remove both from
`.env` afterwards: the URL holds a password.

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_IMPORT_FROM` | none | URL of the old database, instead of `--from`. As a variable it does not show in the process list |
| `MAGNETAR_IMPORT_PAUSE_MS` | `50` | Pause after each batch in ms (0 to 60,000). More is gentler on the disk |

### Nightly dumps

`scripts/backup.sh` reads these from its own environment, not from `.env` (docs/DOCKER.md, "Backups"):
`MAGNETAR_BACKUP_DEST`, `MAGNETAR_BACKUP_KEEP` (7), `MAGNETAR_BACKUP_KEEP_WEEKLY` (4),
`MAGNETAR_BACKUP_ALLOW_SMALLER`, `DOCKER`, `COMPOSE_DIR`.

### Settings stored in the database (key/value)

| Key | Default | Notes |
|---|---|---|
| `trust.root` | unset | Hex public key. Set it in the app, the web UI or `PUT /api/v1/settings/trust` |
| `trust.threshold` | `20` | 0 to 100. Same places |
| `crawl.seed_relays` | unset | JSON array of relay URLs. `MAGNETAR_SEED_RELAYS` wins over it |
| `liveness.enabled` | on | `false` turns the server's own seed checks off, as `MAGNETAR_LIVENESS_LOCAL=false` does |
| `ntfy.url`, `ntfy.topic` | unset | They win over `MAGNETAR_NTFY_URL` and `MAGNETAR_NTFY_TOPIC` |

Only the two trust settings have an API route. The others are changed with SQL, in the `settings` table. A
value there is a JSON string, whatever it holds: read it with `SELECT key, value #>> '{}' FROM settings`.

### DHT crawler

It finds torrents in the BitTorrent DHT, downloads their metadata from peers, and drops anything on the
illegal-content blocklist before storing it (docs/DHT.md). It runs only in `magnetar-server worker` (D156), and
only once `MAGNETAR_LINE` says what the worker crawls from. Crawling shows your IP address to other BitTorrent
users.

**The line** (D161) sets limits that the worker keeps to, whatever it does, and the rates that go with them:

| | `home` | `shared` | `direct` |
|---|---:|---:|---:|
| For | a small consumer router, shared with a household | a router that holds more, shared with other services | a server with its own address and no router on the way |
| `MAGNETAR_LINE_DESTS`: different public addresses in any 300 s | 1,024 | 4,096 | no limit |
| `MAGNETAR_LINE_ENTRIES`: router entries held at once, as estimated from what it sent | 4,096 | 4,096 | no limit |
| `MAGNETAR_DHT_QPS`: DHT queries per second | 10 | 40 | 50 `polite`, 200 `aggressive` |
| `MAGNETAR_DHT_TCP_RATE`: new TCP connections per second | 3 | 12 | half of the query rate, 5 to 150 |
| `MAGNETAR_DHT_TCP_MAX`: TCP connections open at once | 50 | 200 | 350 |
| `MAGNETAR_DHT_FETCH_CONCURRENCY`: metadata downloads at once | 8 | 32 | 16 `polite`, 64 `aggressive` |
| `MAGNETAR_NET_DESTS`, `MAGNETAR_NET_FLOWS`: kept free for trackers and server calls | 128, 5 | 1,024, 10 | 1,024, 20 |

A setting given explicitly wins over the line's value. `home` was measured for 30 minutes on one home line and
`shared` for 2 hours on one line with a server, both in `polite` mode. The `shared` run was paused 28 % of the time and averaged
11 queries/s; 2 more hours on the home line ran without a pause, at 14. Other routers, longer runs and `direct` are **UNVERIFIED** (docs/WORKERS.md, "What was measured").

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_LINE` | unset (no crawl) | `home`, `shared`, `direct` or `off`. Unset or `off`: the worker does not crawl, and its seed checks keep to the limits of `home` |
| `MAGNETAR_LINE_DESTS`, `MAGNETAR_LINE_ENTRIES` | the line's | 0 to 1,000,000. `0` = no limit. A restart is no way around them: the worker first waits until 300 s after its last run sent something (D223) |
| `MAGNETAR_DHT` | `off` | `polite`: ask other nodes for torrents, answer nothing. `aggressive`: also answer, and listen on open UDP ports |
| `MAGNETAR_DHT_QPS` | the line's | DHT queries per second, seed-check lookups included (1 to 20,000) |
| `MAGNETAR_DHT_TCP_RATE` | the line's | New TCP connections per second to fetch metadata and for header probes (1 to 2,000). An attempt nobody answers can hold a router entry for up to 120 s |
| `MAGNETAR_DHT_TCP_MAX` | the line's | TCP connections open at once (1 to 10,000) |
| `MAGNETAR_DHT_FETCH_CONCURRENCY` | the line's | Metadata downloads at once (1 to 2,048), each with up to 4 connections |
| `MAGNETAR_CONNTRACK_CEILING` | half of `nf_conntrack_max`, at most 12,000 | Entries in this machine's connection table that pause all new work, until the count is under 80 % of it. `0` = off. Every program's entries count. Set it by hand when other programs on the machine hold thousands already |
| `MAGNETAR_DNS_PROBE` | `1.1.1.1:53,9.9.9.9:53` | Resolvers asked every 2 s, each time from a new port. When more answers get lost than this line usually loses, new work pauses. The first minute measures what is usual: no crawl and no seed checks start before. `off` disables it, but not the wait after a restart (D223) |
| `MAGNETAR_DHT_PROBE` | `1.1.1.1:443,9.9.9.9:443` | Router health probe, see below. `off` disables it. The server uses it too |
| `MAGNETAR_DHT_COLLECT` | `source` | How peers are found for a new torrent. `source`: ask the node that named it. `lookup`: a full search for each, the older way, which contacts far more addresses (D160) |
| `MAGNETAR_DHT_LOOKUP_SHARE` | `0.1` | With `source`: share of the queries (0.01 to 1) for full searches, for torrents whose source had no usable peer |
| `MAGNETAR_DHT_PEER_LOOKUPS` | 0.4 × `MAGNETAR_DHT_QPS`, between 8 and 4,096, in `aggressive`; `8` in `polite` | Full searches at once (1 to 8,192). With `source` it no longer sets the load |
| `MAGNETAR_DHT_UPNP` | off | `true`: ask the router to forward the UDP ports in `aggressive` mode (1 h lease, renewed every 30 min, removed at a clean stop) |
| `MAGNETAR_DHT_UPNP_GATEWAY` | the default gateway | Router address, `host[:port]`. Set it in Docker |
| `MAGNETAR_DHT_UPNP_LOCAL_IP` | found from the route | This machine's LAN address. Set it in Docker |
| `MAGNETAR_DHT_PORT` | `6891` | First UDP port in `aggressive` (1 to 65504). `polite` uses a random one |
| `MAGNETAR_DHT_NODES` | `4` in `aggressive`, `1` in `polite` | DHT nodes to run (1 to 32), one UDP port each, counting up from the first |
| `MAGNETAR_DHT_POOL` | `200000` | DHT nodes remembered (1,000 to 20,000,000) |
| `MAGNETAR_DHT_PEERS_PER_HASH` | `24` | Peers tried per torrent (1 to 64) |
| `MAGNETAR_DHT_LOOKUP_TIMEOUT_MS` | `4000` | How long a silent node holds up a search, in ms (100 to 4,000). Later answers still count, up to 4 s |
| `MAGNETAR_DHT_SAMPLE_PRIORITY` | `0` | Share of the queries (0 to 1) reserved for finding new torrents. `0`: they wait behind the peer searches |
| `MAGNETAR_DHT_METADATA_MAX` | `16777216` | Largest metadata accepted, in bytes (16,384 to 67,108,864). A higher value also raises the memory used to read it. The server refuses uploads above its own value |

These two are read by the server and also concern the crawl:

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_DHT_FETCH_KNOWN` | `false` | Workers also fetch the metadata of torrents already known from Nostr |
| `MAGNETAR_DHT_SEEN_MAX_ROWS` | `20000000` | Torrents heard of in the DHT that the database remembers (at least 100,000). Over it, those that were never fetched are forgotten sooner than 7 days after they were due (D173) |

| Variable (server and workers) | Default | Notes |
|---|---|---|
| `MAGNETAR_BLOCKLIST_FILE` | unset | More illegal-content terms: one per line, 1 to 3 words. `context:` before a term applies it to adult torrents only; `#` starts a comment. It adds to the built-in list, which cannot be turned off, and also covers Nostr. An unreadable or malformed file stops the process |

**What the limits do.** Before a worker starts a piece of work (a search, a metadata download, a seed-check
lookup, a header probe), it reserves the addresses and router entries that work may cost at most. If they are
not free, the work waits. So the number of addresses is bounded for everything the worker sends, not only for
DHT queries. Three things stay outside: what strangers send to an open port, what other programs on the line use,
and the real state of the router, which nobody can read from here. Entries are an estimate.

**The router health probe** opens a TCP connection to every target, every 2 s on a worker. If 3 of the last 6
rounds fail (no target answered), or latency rises to three times its normal value (and by at least 40 ms), it
halves the DHT queries, tracker contacts and new TCP connections. It can do that three times, 12 s apart at the
earliest. After 5 calm minutes it goes back up one step, then one step per calm minute. A server without DHT
lookups sends little, so its probe does too: nothing when the server sent nothing for 30 s, every 10 s while the
router is calm, every 2 s until that is known and from the first bad round on. The probe reacts to a router that
already struggles. It cannot see how full the router's tables are.

### Crawl map (docs/CRAWLMAP.md)

For the server and workers. Counts by country and network come from the DB-IP Lite databases (CC BY 4.0).

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_GEOIP` | `on` | `on`: countries and networks (about 18 MB of memory). `country`: about 8 MB. `off`: nothing downloaded or counted |
| `MAGNETAR_GEOIP_DIR` | `<state dir>/geoip`, on a worker `<worker state dir>/geoip` | Holds `dbip-country-lite.mmdb` and `dbip-asn-lite.mmdb` |
| `MAGNETAR_GEOIP_DOWNLOAD` | `true` | Download at the first start, then monthly. `false`: only read the directory |

### Crawl workers (docs/WORKERS.md)

On the **server**:

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_WORKER_TOKENS` | unset (no worker can connect) | `name:token,name:token`. Name: 1 to 32 of `a-z0-9_-`. Token: at least 24 characters (`openssl rand -hex 32`), different for each worker and from the API token. A bad list stops the server |
| `MAGNETAR_WORKER_LEASE_SECS` | `900` | How long a worker may hold a seed-check batch (60 to 86,400) |
| `MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR` | `100000` | New DHT torrents one worker may queue per hour. `0` = no cap. It limits what a leaked worker token can add. A worker that crawls uses at most about 3,600 × its query rate: 36,000 with `home`, 144,000 with `shared` at full speed (in the measured run it averaged 11 queries per second, so it stayed below). Over the cap it stops looking for new torrents for a minute at a time |

On a **worker**, besides the settings of ["DHT crawler"](#dht-crawler). The second column is the default of
`magnetar-server worker`, the third what `docker/compose.worker.yml` sets instead:

| Variable | Default | Compose file | Notes |
|---|---|---|---|
| `MAGNETAR_WORKER_SERVER` | required | required | URL of the main server, with its port when that is not 443 |
| `MAGNETAR_WORKER_TOKEN` | required | required | This worker's token |
| `MAGNETAR_WORKER_STATE_DIR` | `<state dir>/worker` | fixed | DHT node ids and contacts, and when the worker last sent something. It must outlive a restart: without it the worker does not wait for its last run's addresses (D223) |
| `MAGNETAR_WORKER_LIVENESS` | `true` | same | Take seed checks from the server. With this and the crawl off, the worker refuses to start |
| `MAGNETAR_WORKER_LIVENESS_BATCH` | `500` | `1000` | Most torrents per batch (1 to 50,000). It takes fewer when its line has no room for the DHT lookups they need |
| `MAGNETAR_WORKER_MIN_FREE_MB` | `250` | same | Slow down when the machine has less free memory. `0` = off |
| `MAGNETAR_WORKER_RSS_MAX_MB` | `0` (off) | same | Slow down when the worker itself uses more memory |
| `MAGNETAR_WORKER_UPLOAD_BUFFER_MB` | `16` | same | Results kept in memory until sent (1 to 1,024) |
| `MAGNETAR_DHT_DISCOVER` | `true` | same | `false`: find no new torrents, only look up peers for the probe backfill |
| `MAGNETAR_DHT` | `off` | `polite` | Without `MAGNETAR_LINE` it does nothing |
| `MAGNETAR_DHT_PORT` | `6891` | fixed | It must match the file's `ports:` |

The compose file sets no rate: the line's values apply unless `docker/worker.env` says otherwise.

A worker also reads the `MAGNETAR_LIVENESS_TRACKER_*`, `MAGNETAR_LIVENESS_DHT*`,
`MAGNETAR_LIVENESS_FALLBACK_TRACKERS`, `MAGNETAR_GEOIP*`, `MAGNETAR_OWN_ADDRS` and
`MAGNETAR_BLOCKLIST_FILE` settings above. All of them can go in `docker/worker.env`.
`MAGNETAR_WORKER_SERVER_HOST` and `MAGNETAR_WORKER_SERVER_IP` belong to the compose file: set both
when the container cannot resolve the server's Tailscale name.

### Header probes (docs/PROBES.md)

**Only for workers**, and only while they crawl. The server never probes: it ignores these settings, and
`compose.yml` turns them off. A probe downloads small parts of a torrent's
files to learn their real type, languages and quality. Read "Legal" in the README first.

| Variable | Default | Compose file | Notes |
|---|---|---|---|
| `MAGNETAR_PROBE` | `false` | `false` | Probe each torrent whose metadata was just fetched, adult and private ones included |
| `MAGNETAR_PROBE_UPLOAD` | `false` | `false` | **On is sharing**: offers the checked pieces a probe holds to that probe's peers, at most 4 MiB and 256 KiB/s per probe. Off: no file data is ever sent |
| `MAGNETAR_PROBE_WHOLE_PIECE_MAX` | `1048576` | same | Pieces up to this size (16 KiB to 16 MiB, never above `MAGNETAR_PROBE_MAX_BYTES`) are fetched whole and hash-checked, so their results count as verified. In our sample that covers 55 % of torrents, at 1.23 MiB per torrent on average |
| `MAGNETAR_PROBE_PER_MIN` | `30` | same | Probes started per minute (1 to 6,000). After a lull up to 4 may start together. Torrents beyond it are not probed |
| `MAGNETAR_PROBE_PARALLEL` | `8` | same | Probes at once (1 to 256). Memory: up to this × `MAGNETAR_PROBE_MAX_BYTES` |
| `MAGNETAR_PROBE_PEERS` | `2` | same | Live connections per probe (1 to 8). They count against the line's limits |
| `MAGNETAR_PROBE_CONNECT_ATTEMPTS` | `8` | same | Connections one probe may try to find those peers (0 to 1,000). `0`: only the one the metadata came from |
| `MAGNETAR_PROBE_MAX_BYTES` | `8388608` | same | Most bytes one probe may download (64 KiB to 64 MiB) |
| `MAGNETAR_PROBE_BACKFILL` | `false` | `false` | Also probe torrents indexed before probes existed. Needs `MAGNETAR_PROBE=true`. **UNVERIFIED** on real swarms |

Other limits are fixed: docs/PROBES.md §5.

### Built-in seed relays (ARCHITECTURE.md §9)

`wss://nostr.oxtr.dev`, `wss://relay.nostr.net`, `wss://nos.lol`, `wss://relay.primal.net`,
`wss://relay.damus.io`, `wss://relay.snort.social`, `wss://nostr.mom`, `wss://nostr21.com`,
`wss://nostr.wine`, `wss://nostr.land`, `wss://offchain.pub`, `wss://nostr.bitcoiner.social`.

Profiles, follow lists, mute lists, relay lists, reports and mute sets (kinds 0, 3, 10000, 10002,
1984, 30007) come from three more relays: `wss://purplepag.es`, `wss://user.kindpag.es` and
`wss://indexer.coracle.social`.

## Android app settings

The app only talks to your server. It has six settings (docs/APP.md):

| Setting | Default | Notes |
|---|---|---|
| Server URL | empty | `https://<machine>.<tailnet>.ts.net`, with the port if it is not 443. Plain `http://` gives a warning unless the host is local or on Tailscale |
| API token | empty | The server's `MAGNETAR_API_TOKEN` |
| Trust root | empty | npub, nprofile or hex. Private keys are refused. Sent to the server when you save |
| Trust threshold | `20` | 0 to 100. Sent to the server when you save |
| Show adult content | off | Kept on the phone |
| Saved-search notifications | on | The app asks the server once an hour, when it has a network connection |
