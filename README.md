# Magnetar

Magnetar is a self-hosted torrent index. It finds torrents, records what they contain, checks whether
anyone still seeds them, and lets you search them from a browser or an Android app. It has two sources:
[Nostr](https://nostr.com), where people publish torrents as signed events (NIP-35), and the BitTorrent
DHT, the network torrent clients use to find peers. The DHT crawler is off by default.

| Part | What it does | Needed? |
|---|---|---|
| Server | Holds the index in Postgres, crawls Nostr, checks seeds, serves the API and the web UI | yes |
| Clients | The web UI and the Android app. Both talk only to your server | one of them |
| Crawl workers | Other machines, on other internet lines, that crawl the DHT and share the seed checks | optional |

There are no accounts, no analytics and no Google services.

## Status

This is a **pre-release**, tag `v0.3.2-redeploy1`. Automated tests cover most features;
[docs/FEATURES.md](docs/FEATURES.md) gives the status of each. **UNVERIFIED** marks what nobody has checked on
real hardware or on the real network. The app has been tested on an Android emulator; on a real phone only
installing it and connecting to a server were checked, and its screens are **UNVERIFIED**.
[ARCHITECTURE.md](ARCHITECTURE.md) is the contract; marks such as D109 are its decisions.

## Before you install: router load

> **Warning: this version can take down a home network.** Its DHT traffic can fill the connection tables of
> a consumer router long before the internet line is busy. Seed checks and the download engine use the DHT
> by default, even with the DHT crawler off: the quick start below turns both off. Do not start the DHT
> crawler or a crawl worker on a home line with its default settings. Read [Network load](#network-load) first.

## Quick start with Docker Compose

You need git and Docker with the compose plugin. [docs/DEPLOY.md](docs/DEPLOY.md) helps you choose a machine;
[docs/LINUX.md](docs/LINUX.md) covers a setup without Docker.

1. Get this version and create your settings file:
   ```sh
   git clone --branch v0.3.2-redeploy1 https://github.com/awake-devel/magnetar && cd magnetar
   cp .env.example .env && chmod 600 .env
   ```
2. In `.env`, fill in the two empty lines and add the other four. The default version, `latest`, never
   points to a pre-release. The last three lines protect a home router.
   ```sh
   POSTGRES_PASSWORD=<output of: openssl rand -hex 24>
   MAGNETAR_API_TOKEN=<output of: openssl rand -hex 32>
   MAGNETAR_VERSION=0.3.2-redeploy1
   MAGNETAR_DOWNLOADS=false
   MAGNETAR_LIVENESS_DHT=false
   MAGNETAR_LIVENESS_DHT_QPS=1
   ```
3. Start it. The first start also downloads about 293 MB of IMDb data (`MAGNETAR_IMDB=false` skips it).
   ```sh
   docker compose pull && docker compose up -d
   docker compose ps                    # wait until both containers are "healthy"
   curl http://127.0.0.1:8787/health    # contains "db":true
   ```

**Upgrading?** The first start changes the database, and older versions then refuse to start on it. Make a
dump first, follow [docs/DOCKER.md](docs/DOCKER.md#updates), and update the server before its workers. On a
home line, also add the last three lines above: an old `.env` may not have them, and their defaults are not safe.

## First steps

1. **Open the web UI** on the server machine, at `http://127.0.0.1:8787/`, and sign in with your API token.
2. **Set your trust root** in Settings: your Nostr public key (`npub1...`), never your private key. Publishers
   are scored from the accounts you follow. Without a root, the default threshold of 20 hides every Nostr
   publisher whose events carry little proof of work. If you have no Nostr account, lower the threshold.
3. **Reach it from other devices.** By default only the server machine can connect. With Tailscale, run
   `tailscale serve --bg --https=8443 http://127.0.0.1:8787` (first check in `tailscale serve status` that the
   port is free). The address is then `https://<machine>.<tailnet>.ts.net:8443`. On Linux, use `sudo`, or run
   `sudo tailscale set --operator=$USER` once. HTTPS certificates must be on in the Tailscale admin console:
   see [docs/DEPLOY.md](docs/DEPLOY.md#tailscale-recommended).
4. **Install the Android app** if you want it: `magnetar-<tag>.apk` from the release page. In its Settings,
   enter that address and the API token, then tap *Test connection*.

To download a torrent, open or copy its magnet link into your own torrent app.

## How it fits together

```
 Nostr relays, trackers                       BitTorrent DHT, trackers
          |                                              |
+---------v------------------+   HTTPS +    +------------v-------------+
| server: Nostr crawl,       | worker token | worker-1, worker-2, ...  |
| seed checks, trust, search |<-------------| DHT crawl, seed checks   |
| API, web UI                |              | (no database)            |
+---------+------------------+              +--------------------------+
          |           ^
     Postgres 18      +--- HTTPS + API token or session cookie --- browser, Android app
```

Everything that returns index data needs the API token or a web session. `GET /health` and the web UI's own
page files do not. Workers have separate tokens, which open only the worker endpoints.

## Settings most people touch

They go in `.env`; run `docker compose up -d` after a change. [docs/CONFIG.md](docs/CONFIG.md) lists them all.

| Setting | Default | What it does |
|---|---|---|
| `MAGNETAR_VERSION` | `latest` | Image version to run |
| `MAGNETAR_PUBLISH` | `127.0.0.1:8787` | Host address and port of the API, which is plain HTTP |
| `MAGNETAR_ROOT_NPUB` | unset | Trust root; can also be set in the app or web UI |
| `MAGNETAR_CRAWL_INTERVAL_SECS` | `900` | Pause between Nostr crawls |
| `MAGNETAR_DOWNLOADS` | `true` | Download engine on the server, with its own DHT node |
| `MAGNETAR_LIVENESS_DHT` | `true` | Ask the DHT when no tracker answers a seed check |
| `MAGNETAR_LIVENESS_DHT_QPS` | `20` | Pace of the seed checks per second, tracker contacts included, while the crawler is off |
| `MAGNETAR_DHT` | `off` | DHT crawler on the server: `off`, `polite` or `aggressive` |
| `MAGNETAR_WORKER_TOKENS` | unset | Workers allowed to connect: `name:token,name:token` |
| `MAGNETAR_TMDB_TOKEN` | unset | Your TMDB token, for posters and overviews |
| `MAGNETAR_NTFY_URL`, `MAGNETAR_NTFY_TOPIC` | unset | Push alerts for saved searches; keep the topic secret |

## Network load

A router keeps an entry for every address your machines talk to, and the DHT means thousands of addresses.
On one home router with 128 MB of memory, 75 DHT queries/s with UPnP took the whole network down in about
20 s. At 12 queries/s the route cache was full in 15 min, and a watchdog that looked for packet loss noticed
nothing. **The query rate alone does not bound the load**: metadata connections and seed-check lookups add
entries of their own. No rate is known to be safe on every router.

| Part | Defaults, far too high for a consumer router |
|---|---|
| Worker (`docker/compose.worker.yml`) | 1,000 queries/s, 300 new TCP connections/s, 350 open at once |
| Crawler on the server (`docker/compose.dht.yml`) | 200 queries/s, 100 new TCP connections/s, UPnP on |
| Seed checks on the server | DHT queries and new tracker contacts, together up to 20/s |

On a home line:

- On the server, keep `MAGNETAR_DHT=off`, `MAGNETAR_DOWNLOADS=false`, `MAGNETAR_LIVENESS_DHT=false` and
  `MAGNETAR_LIVENESS_DHT_QPS=1`. The last one paces the tracker contacts: each can add a router entry, and one
  torrent can list up to 30 trackers. These values are an estimate, **UNVERIFIED** on a small router.
- For a worker that checks seeds through trackers only, set `MAGNETAR_DHT=off`, `MAGNETAR_LIVENESS_DHT=false`
  and `MAGNETAR_LIVENESS_DHT_QPS=1` in `docker/worker.env`.
- If you do crawl, on a worker or on the server, use the values of
  [docs/WORKERS.md](docs/WORKERS.md#cautious-start). Lowering the query rate alone is not enough: the worker file
  sets the TCP limits separately. Stop at the first sign of trouble.

## What is next

A rebuild is in progress. It is not released and no date is promised. Other plans: [docs/ROADMAP.md](docs/ROADMAP.md).

- It limits how many different addresses are contacted. In one 30-minute run on a home fibre line, with at
  most 1,024 addresses per 5 minutes, latency stayed at 5.2 ms, at most 890 addresses were held and 374
  torrents were stored. Runs of several hours are not tested.
- It starts from a new database schema and will not upgrade an older database in place. A command that
  copies the old data once is being written.

## Limits to know about

- **A home router is the bottleneck for the DHT**, not the internet line (see above).
- **The API token is the only lock.** Anyone who has it, or can read `.env`, has full access.
- **Bots publish most of the Nostr torrents**: mirrors of sites such as Nyaa, TPB and YGG.
- **DHT swarm sizes are estimates**, and "unknown" does not mean "dead".
- **On arm64, the full server and the Docker image are UNVERIFIED.** The arm64 binary has run only as a crawl
  worker, on a Raspberry Pi 3B.

More, with sources: [docs/LIMITATIONS.md](docs/LIMITATIONS.md).

## Building and testing

```sh
docker compose build        # the server image, from source
scripts/build-android.sh    # the app: needs JDK 17+ and the Android SDK, no Rust
scripts/test.sh             # all checks and tests; Docker runs its Postgres 18. --no-android skips the app
```

Toolchains, native builds and releases: [docs/SETUP.md](docs/SETUP.md).

## Documents

| Subject | Documents |
|---|---|
| Install and run | [DEPLOY](docs/DEPLOY.md), [DOCKER](docs/DOCKER.md), [LINUX](docs/LINUX.md), [CONFIG](docs/CONFIG.md), [WORKERS](docs/WORKERS.md) |
| What it does | [FEATURES](docs/FEATURES.md), [LIMITATIONS](docs/LIMITATIONS.md), [ROADMAP](docs/ROADMAP.md), [release notes](docs/release-notes/) |
| Clients and API | [WEB](docs/WEB.md), [APP](docs/APP.md), [API](docs/API.md) |
| Search and data | [SEARCH](docs/SEARCH.md), [FILTERS](docs/FILTERS.md), [STATS](docs/STATS.md), [CRAWLMAP](docs/CRAWLMAP.md), [IMDb](docs/ENRICHMENT.md), [anime](docs/ENRICHMENT-ANIME.md), [TMDB](docs/ENRICHMENT-TMDB.md) |
| Crawling | [DHT](docs/DHT.md), [LIVENESS](docs/LIVENESS.md) (seed checks), [PROBES](docs/PROBES.md) (header probes) |
| Development | [ARCHITECTURE](ARCHITECTURE.md), [SETUP](docs/SETUP.md), [benchmarks](docs/benchmarks/README.md), [research](docs/research/) |

## Legal

Magnetar indexes metadata that other people publish on public Nostr relays and that the DHT
carries (info dicts: names, sizes, hashes). It does not host content. You are responsible for
what you search for, download and share, and for complying with the laws of your country.

**Header probes download parts of files** (crawl workers, `MAGNETAR_PROBE`, off by default;
docs/PROBES.md). With them on, Magnetar no longer handles only metadata: a worker connects to a
torrent's peers and fetches the few blocks it needs to learn what the files really are, and the
legal position becomes blurry.

- In France what is enforced is *sharing*: Arcom's graduated response (formerly HADOPI) acts
  on uploads seen in P2P swarms.
- Downloading a fragment to learn what a torrent contains is not the act that is targeted, but
  it is not explicitly lawful either: a copy from an unlawful source is not covered by the
  private-copy exception (CJEU C-435/12 *ACI Adam*, 2014). Do not read this as "probing is
  legal".
- By default a probe never shares: it sends no piece data, never unchokes a peer, announces
  `HAVE_NONE` (or nothing) instead of real pieces, fetches only the bytes it needs, and writes
  nothing to disk (not dumped, not stored on purpose).
- **Turning `MAGNETAR_PROBE_UPLOAD` on *is* sharing**: the worker then announces and serves
  the whole hash-checked pieces a probe holds to that probe's peers (capped at 4 MiB and
  256 KiB/s per probe).
- Probes and their backfill include adult torrents and BEP 27 private ones (D119): a private
  torrent's peers come from the DHT, against what its private flag asks, and with
  `MAGNETAR_PROBE_UPLOAD` on the worker also shares pieces in that private swarm.
- Other countries differ (Germany, for example, fines downloads too).

This is an **UNVERIFIED legal reading, not legal advice**.

License: MIT (see `Cargo.toml`).
