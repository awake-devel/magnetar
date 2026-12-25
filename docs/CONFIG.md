# Configuration reference

Every setting of `magnetar-server`, its default and its range. The source is
`crates/server/src/config.rs`.

- **With Docker**, put settings in `.env` (template: `.env.example`) and run `docker compose up -d`.
  A few settings need one more step: see [Docker Compose](#docker-compose).
- **Without Docker**, set environment variables. docs/LINUX.md shows where the install script keeps them.
- **As a flag**, every `MAGNETAR_X_Y` setting is also `--x-y`, and `DATABASE_URL` is `--database-url`.
  Flags go before the command: `magnetar-server --dht-nodes 2 serve`. Do not pass secrets as flags:
  other users of the machine can see them in the process list.

Marks such as D109 refer to the decision table in ARCHITECTURE.md.

> **Before you turn on anything with DHT in its name**, read "Network load" in the README. This
> version can overload a consumer router.

## Server: `magnetar-server`

| Command | What it does |
|---|---|
| `serve` | The server: API, web UI, `/relay`, Nostr crawl, seed checks, trust scores, alerts |
| `migrate` | Update the database schema, then exit. `serve` does it too |
| `crawl-once [--seconds 600]` | One Nostr crawl pass |
| `selftest` | Check the database, DNS, TLS to a relay, and UDP |
| `enrich [--reimport] [--rematch]` | Refresh the IMDb data, link torrents to titles |
| `enrich-anime [--force]` | The same for the anime data |
| `liveness [--limit 2000]` | Seed-check that many due torrents now |
| `attrs [--force]` | Read language, quality and so on from the names of torrents that lack them. `--force`: all torrents |
| `dht [--seconds 300] [--mode polite\|aggressive] [--dry-run]` | Run the DHT crawler for a limited time. `--dry-run` uses no database. Without `--mode`: `MAGNETAR_DHT`, or `polite` when that is `off` |
| `worker [--seconds N]` | Crawl worker for another server, without a database (docs/WORKERS.md). Runs until stopped unless `--seconds` is given |
| `--version` | Print the version |

Logs go to stderr. The one-shot commands print their report on stdout.

The state directory is `$XDG_STATE_HOME/magnetar`, else `~/.local/state/magnetar`. In the image it
is `/data/state/magnetar`. The tables below call it `<state dir>`.

### Environment

**Basics**

| Variable | Default | Notes |
|---|---|---|
| `DATABASE_URL` | required, except for `worker` and `dht --dry-run` | `postgres://magnetar:<password>@127.0.0.1:5432/magnetar`, or a socket: `postgres://magnetar@localhost/magnetar?host=/run/postgresql`. Compose builds it |
| `MAGNETAR_DB_POOL` | `10` | Most Postgres connections the server opens (at least 1). Keep it below Postgres's `max_connections` |
| `MAGNETAR_API_TOKEN` | required for `serve` | Clients send it as `Authorization: Bearer <token>`. Only `GET /health`, the web UI's own files and its sign-in work without it |
| `MAGNETAR_BIND` | `127.0.0.1:8787` | Address the server listens on, in plain HTTP. The image sets `0.0.0.0:8787` inside the container. Put Tailscale or a reverse proxy in front (docs/DEPLOY.md) |
| `MAGNETAR_WEB_UI` | `true` | Serve the web UI (docs/WEB.md). `false`: no web pages, and session cookies are ignored |
| `RUST_LOG` | `info` | Log level, for example `info,magnetar_core=debug` |
| `MAGNETAR_OWN_ADDRS` | unset | Your own public addresses or networks, comma-separated: `203.0.113.7,2001:db8:1:200::/56`. Trackers, relays and peers at these addresses are never contacted. Addresses on the machine's own interfaces are found without it. In a Docker bridge network with the DHT crawler off, set it to your public IPv4. A bare IPv6 address stands for its /64. A malformed entry stops the process. Workers use it too |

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
| `MAGNETAR_SEARCH_INDEX` | `true` | Search index beside Postgres (docs/SEARCH.md), built in the background at the first start. `false`: searches run in Postgres, which is slow on a large index, filter counts answer 503, and the index directory is deleted |
| `MAGNETAR_SEARCH_INDEX_DIR` | `<state dir>/search-index` | About 0.7 KiB per torrent. Delete it to force a rebuild. Never share it, or the database, between two running `serve` |
| `MAGNETAR_DOWNLOADS` | `true` | Download engine for `serve`. It runs **its own DHT node**, which Magnetar's rate limits and router probe do not control. Set `false` on a home router (D109). Download requests then answer 503 |
| `MAGNETAR_DOWNLOAD_DIR` | `~/Downloads/magnetar` | Where downloads go. In the image: `/data/downloads`. The engine's session is in `<state dir>/downloads` |

**Seed checks** (docs/LIVENESS.md)

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_LIVENESS_BATCH` | `2000` | Torrents per batch (1 to 50,000). Workers use `MAGNETAR_WORKER_LIVENESS_BATCH` |
| `MAGNETAR_LIVENESS_INTERVAL_SECS` | `60` | Pause once nothing more is due (at least 5) |
| `MAGNETAR_LIVENESS_TRACKER_RPS` | `1` | Requests per second to each tracker. One request covers 74 torrents (UDP) or 50 (HTTP) |
| `MAGNETAR_LIVENESS_TRACKER_CONCURRENCY` | `16` | Trackers asked at the same time |
| `MAGNETAR_LIVENESS_FALLBACK_TRACKERS` | `true` | Ask default public trackers about torrents that list none. `false`: only the DHT is asked, if it is on |
| `MAGNETAR_LIVENESS_DHT` | `true` | Ask the DHT when no tracker answered. This sends DHT traffic even with `MAGNETAR_DHT=off`. `false`: those torrents stay "unknown" |
| `MAGNETAR_LIVENESS_DHT_CONCURRENCY` | `32` | DHT lookups at the same time. The query rate caps it further: one lookup per 4 queries per second, so 5 lookups at the default rate of 20 (D109) |
| `MAGNETAR_LIVENESS_DHT_QPS` | `20` | Shared limit for DHT queries and tracker contacts per second (1 to 20,000), used while the DHT crawler is off. With the crawler on, `MAGNETAR_DHT_QPS` is the shared limit. Set `1` on a home line (**UNVERIFIED** estimate) |

**Titles, posters and anime**

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_IMDB` | `true` | Identify films and series with IMDb's free data files: about 293 MB to download, 585 MB in Postgres (docs/ENRICHMENT.md). `false`: no download, only links from IDs given by the publisher |
| `MAGNETAR_IMDB_AKAS` | `false` | Also import translated titles: about 519 MB more to download, 300 MB more in Postgres |
| `MAGNETAR_IMDB_REFRESH_HOURS` | `168` | Hours between checks for new IMDb files |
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
| `POSTGRES_SHARED_BUFFERS` | `1GB` | Postgres page cache. If you set a memory limit, make it at least twice this |
| `MAGNETAR_VERSION` | `latest` | Image tag: `latest` (newest release that is not a pre-release), an exact version such as `0.3.2-redeploy1`, or `edge` (newest `main`) |
| `MAGNETAR_PUBLISH` | `127.0.0.1:8787` | Host address and port of the API. It is plain HTTP |
| `MAGNETAR_DATA` | volume `magnetar-data` | Host folder to use for `/data` instead |
| `MAGNETAR_UID`, `MAGNETAR_GID` | `10001` | User the server runs as. Set them to the owner of a `MAGNETAR_DATA` folder |
| `MAGNETAR_DHT_PUBLISH` | `6891-6894` | Host UDP ports of the DHT crawler. Only with `docker/compose.dht.yml` or the worker file |
| `TS_AUTHKEY`, `TS_HOSTNAME`, `TS_EXTRA_ARGS` | unset, `magnetar`, unset | Optional Tailscale container (docs/DOCKER.md) |

**Not passed to the server.** `compose.yml` hands the server only the variables it lists. These are
not on the list, so in `.env` they do nothing: `MAGNETAR_SEARCH_INDEX`, `MAGNETAR_SEARCH_INDEX_DIR`,
`MAGNETAR_DATASET_DIR`, `MAGNETAR_IMAGE_CACHE_DIR`, `MAGNETAR_ANIME_AOD_URL`,
`MAGNETAR_ANIME_FRIBB_URL`, `MAGNETAR_DHT_FETCH_KNOWN`, `MAGNETAR_DHT_METADATA_MAX` and
`MAGNETAR_DHT_SAMPLE_PRIORITY`. Add them in a `compose.override.yml`:

```yaml
services:
  magnetar:
    environment:
      MAGNETAR_SEARCH_INDEX: "false"
```

### Settings stored in the database (key/value)

| Key | Default | Notes |
|---|---|---|
| `trust.root` | unset | Hex public key. Set it in the app, the web UI or `PUT /api/v1/settings/trust` |
| `trust.threshold` | `20` | 0 to 100. Same places |
| `crawl.seed_relays` | unset | JSON array of relay URLs. `MAGNETAR_SEED_RELAYS` wins over it |
| `liveness.enabled` | on | `false` turns the server's seed checks off |
| `ntfy.url`, `ntfy.topic` | unset | They win over `MAGNETAR_NTFY_URL` and `MAGNETAR_NTFY_TOPIC` |

Only the two trust settings have an API route. The others are changed with SQL, in the `settings` table.

### DHT crawler

It finds torrents in the BitTorrent DHT, downloads their metadata from peers, and drops anything on the
illegal-content blocklist before storing it (docs/DHT.md). It is off by default. Crawling shows
your IP address to other BitTorrent users.

The settings apply to `serve`, `dht` and `worker`. Two defaults mean `aggressive` / `polite`.

| Variable | Default | Notes |
|---|---|---|
| `MAGNETAR_DHT` | `off` | `polite`: ask other nodes for torrents, answer nothing. `aggressive`: also listen on open UDP ports |
| `MAGNETAR_DHT_QPS` | `200` / `50` | DHT queries per second, seed-check lookups included (1 to 20,000). Too high for many home routers |
| `MAGNETAR_DHT_TCP_RATE` | half of `MAGNETAR_DHT_QPS`, between 5 and 150 | New TCP connections per second to fetch metadata (1 to 2,000). An attempt nobody answers can hold a router entry for up to 120 s |
| `MAGNETAR_DHT_TCP_MAX` | `350` | TCP connections open at once (1 to 10,000) |
| `MAGNETAR_DHT_UPNP` | on for `serve` in `aggressive`, else off | Ask the router to forward the UDP ports (1 h lease, renewed every 30 min, removed at a clean stop). `dht` and `worker` do it only with an explicit `true` |
| `MAGNETAR_DHT_UPNP_GATEWAY` | the default gateway | Router address, `host[:port]`. Set it in Docker |
| `MAGNETAR_DHT_UPNP_LOCAL_IP` | found from the route | This machine's LAN address. Set it in Docker |
| `MAGNETAR_DHT_PROBE` | `1.1.1.1:443,9.9.9.9:443` | Router health probe, see below. `off` disables it |
| `MAGNETAR_DHT_PORT` | `6891` | First UDP port in `aggressive` (1 to 65504). `polite` uses a random one |
| `MAGNETAR_DHT_NODES` | `4` / `1` | DHT nodes to run (1 to 32), one UDP port each, counting up from the first |
| `MAGNETAR_DHT_POOL` | `1000000` / `200000` | DHT nodes remembered (1,000 to 20,000,000). `worker`: 200000 |
| `MAGNETAR_DHT_PEER_LOOKUPS` | 0.4 × `MAGNETAR_DHT_QPS`, between 8 and 4,096 / `8` | Peer searches at once (1 to 8,192). Each takes about 8.6 s and 2.35 queries per second (D114) |
| `MAGNETAR_DHT_PEERS_PER_HASH` | `24` | Peers tried per torrent (1 to 64) |
| `MAGNETAR_DHT_LOOKUP_TIMEOUT_MS` | `4000` | How long a silent node holds up a search, in ms (100 to 4,000). Later answers still count, up to 4 s |
| `MAGNETAR_DHT_SAMPLE_PRIORITY` | `0` | Share of the queries (0 to 1) reserved for finding new torrents. `0`: they wait behind the peer searches |
| `MAGNETAR_DHT_FETCH_CONCURRENCY` | `128` / `16` | Metadata downloads at once (1 to 2,048), each with up to 4 connections. `worker`: 64 in `aggressive` |
| `MAGNETAR_DHT_METADATA_MAX` | `16777216` | Largest metadata accepted, in bytes (16,384 to 67,108,864). A higher value also raises the memory used to read it |
| `MAGNETAR_DHT_FETCH_KNOWN` | `false` | Also fetch metadata of torrents already known from Nostr |
| `MAGNETAR_BLOCKLIST_FILE` | unset | More illegal-content terms: one per line, 1 to 3 words. `context:` before a term applies it to adult torrents only; `#` starts a comment. It adds to the built-in list, which cannot be turned off, and also covers Nostr. An unreadable or malformed file stops the process |

**What these limits do not do.** The query rate alone does not bound the load on a router. Metadata
connections and seed-check lookups add entries of their own. On one home router with 128 MB of memory,
75 queries per second with UPnP took the network down in about 20 s, and 12 filled the route cache in
15 min. No rate is known to be safe on every router.

**The router health probe** opens a TCP connection to every target every 2 s. If 3 of the last 6 rounds
fail (no target answered), or latency rises to three times its normal value (and by at least 40 ms), it halves the DHT
queries, tracker contacts and new TCP connections. It can do that three times, 12 s apart at the
earliest. After 5 calm minutes it goes back up one step, then one step per calm minute. It also runs
when only seed checks are on. It reacts to a router that already struggles. It cannot see how full the
router's tables are.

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
| `MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR` | `100000` | New DHT torrents one worker may queue per hour. `0` = no cap. It limits what a leaked worker token can add |

On a **worker**. The second column is the default of `magnetar-server worker`, the third what
`docker/compose.worker.yml` sets instead:

| Variable | Default | Compose file | Notes |
|---|---|---|---|
| `MAGNETAR_WORKER_SERVER` | required | required | URL of the main server |
| `MAGNETAR_WORKER_TOKEN` | required | required | This worker's token |
| `MAGNETAR_WORKER_STATE_DIR` | `<state dir>/worker` | same | DHT node ids and contacts |
| `MAGNETAR_WORKER_LIVENESS` | `true` | `true` | Take seed checks from the server. With this and the DHT off, the worker refuses to start |
| `MAGNETAR_WORKER_LIVENESS_BATCH` | `500` | `1000` | Torrents per batch (1 to 50,000) |
| `MAGNETAR_WORKER_MIN_FREE_MB` | `250` | `250` | Slow down when the machine has less free memory. `0` = off |
| `MAGNETAR_WORKER_RSS_MAX_MB` | `0` (off) | `0` | Slow down when the worker itself uses more memory |
| `MAGNETAR_WORKER_UPLOAD_BUFFER_MB` | `16` | `16` | Results kept in memory until sent (1 to 1,024) |
| `MAGNETAR_DHT_DISCOVER` | `true` | `true` | `false`: find no new torrents, only look up peers for the probe backfill |
| `MAGNETAR_DHT` | `off` | **`aggressive`** | |
| `MAGNETAR_DHT_QPS` | `200` / `50` | **`1000`** | |
| `MAGNETAR_DHT_TCP_RATE` | half of the query rate, between 5 and 150 | **`300`** | |
| `MAGNETAR_DHT_TCP_MAX` | `350` | `350` | |
| `MAGNETAR_DHT_POOL` | `200000` | `1000000` | |
| `MAGNETAR_DHT_FETCH_CONCURRENCY` | `64` / `16` | `128` | |
| `MAGNETAR_DHT_PORT`, `MAGNETAR_DHT_NODES` | `6891`, `4` / `1` | fixed: `6891`, `4` | They must match the file's `ports:` |

> **The compose file's DHT rates are far too high for a consumer router.** Lower
> `MAGNETAR_DHT_QPS`, `MAGNETAR_DHT_TCP_RATE` and `MAGNETAR_DHT_TCP_MAX` together in
> `docker/worker.env`, or set `MAGNETAR_DHT=off`. The file sets each one, so lowering the query rate
> does not lower the TCP rate. With the DHT off, seed checks still use it unless `MAGNETAR_LIVENESS_DHT=false`.

A worker also reads the `MAGNETAR_LIVENESS_TRACKER_*`, `MAGNETAR_LIVENESS_DHT*`,
`MAGNETAR_LIVENESS_FALLBACK_TRACKERS`, `MAGNETAR_GEOIP*`, `MAGNETAR_OWN_ADDRS` and
`MAGNETAR_BLOCKLIST_FILE` settings above. All of them can go in `docker/worker.env`.
`MAGNETAR_WORKER_SERVER_HOST` and `MAGNETAR_WORKER_SERVER_IP` belong to the compose file: set both
when the container cannot resolve the server's Tailscale name.

### Header probes (docs/PROBES.md)

**Only for workers**, and only with `MAGNETAR_DHT` on. The server never probes: `serve` and `dht`
ignore these settings, and `compose.yml` turns them off. A probe downloads small parts of a torrent's
files to learn their real type, languages and quality. Read "Legal" in the README first.

| Variable | Default | Compose file | Notes |
|---|---|---|---|
| `MAGNETAR_PROBE` | `false` | `false` | Probe each torrent whose metadata was just fetched, adult and private ones included |
| `MAGNETAR_PROBE_UPLOAD` | `false` | `false` | **On is sharing**: offers the checked pieces a probe holds to that probe's peers, at most 4 MiB and 256 KiB/s per probe. Off: no file data is ever sent |
| `MAGNETAR_PROBE_WHOLE_PIECE_MAX` | `1048576` | same | Pieces up to this size (16 KiB to 16 MiB, never above `MAGNETAR_PROBE_MAX_BYTES`) are fetched whole and hash-checked, so their results count as verified. In our sample that covers 55 % of torrents, at 1.23 MiB per torrent on average |
| `MAGNETAR_PROBE_PER_MIN` | `30` | `120` | Probes started per minute (1 to 6,000). Torrents beyond it are not probed |
| `MAGNETAR_PROBE_PARALLEL` | `8` | `32` | Probes at once (1 to 256). Memory: up to this × `MAGNETAR_PROBE_MAX_BYTES` |
| `MAGNETAR_PROBE_PEERS` | `2` | same | Live connections per probe (1 to 8). They count against the DHT crawler's TCP limits |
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
