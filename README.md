# Magnetar

Magnetar is a self-hosted torrent index. It finds torrents, records what they contain, checks whether
anyone still seeds them, and lets you search them from a browser or an Android app. It has two sources:
[Nostr](https://nostr.com), where people publish torrents as signed events (NIP-35), and the BitTorrent
DHT, the network torrent clients use to find peers. Crawling the DHT is optional and off by default.

| Part | What it does | Needed? |
|---|---|---|
| Server | Holds the index in Postgres, crawls Nostr, checks seeds, serves the API and the web UI | yes |
| Clients | The web UI and the Android app. Both talk only to your server | one of them |
| Crawl workers | Other machines, on other internet lines, that crawl the DHT and share the seed checks | optional |

There are no accounts, no analytics and no Google services.

## Status

This is version **0.4.0**. Its database was rebuilt from scratch, so it does not upgrade a database of 2026: it copies the torrents
over ([Upgrading](#upgrading-from-a-version-of-2026)). Automated tests cover most features;
[docs/FEATURES.md](docs/FEATURES.md) gives the status of each. **UNVERIFIED** marks what nobody has checked on
real hardware, on the real network or on a real index. The app's screens are **UNVERIFIED** on a real phone.
[ARCHITECTURE.md](ARCHITECTURE.md) is the contract; marks such as D109 are its decisions.

## Before you install: router load

> **A DHT crawl can take down a home network.** It can fill the connection tables of a consumer router long before the
> internet line is busy. The server therefore never crawls the DHT, and its defaults keep the DHT and the download engine
> off. A crawl worker does not crawl until you say what kind of line it is on. Read [Network load](#network-load)
> before you set that, or turn downloads on.

## Quick start with Docker Compose

You need git and Docker with the compose plugin. [docs/DEPLOY.md](docs/DEPLOY.md) helps you choose a machine;
[docs/LINUX.md](docs/LINUX.md) covers a setup without Docker.

1. Get this version and create your settings file:
   ```sh
   git clone --branch v0.4.0 https://github.com/awake-devel/magnetar && cd magnetar
   cp .env.example .env && chmod 600 .env
   ```
2. In `.env`, fill in the two empty lines, and set the version so that an update happens when you decide it.
   ```sh
   POSTGRES_PASSWORD=<output of: openssl rand -hex 24>
   MAGNETAR_API_TOKEN=<output of: openssl rand -hex 32>
   MAGNETAR_VERSION=0.4.0
   ```
   With less than 8 GB of memory, also set `POSTGRES_SHARED_BUFFERS` to about a quarter of it (default `2GB`), such as `1GB` for 4 GB.
3. Start it. The first start also downloads about 293 MB of IMDb data (`MAGNETAR_IMDB=false` skips it).
   ```sh
   docker compose pull && docker compose up -d
   docker compose ps                    # wait until both containers are "healthy"
   curl http://127.0.0.1:8787/health    # contains "db":true
   ```

### Upgrading from a version of 2026

**There is no upgrade, there is a copy.** You create a new, empty database, and `magnetar-server import` copies the torrents
from the old one, which it only reads. Nothing deletes the old database, so you can go back. The server refuses to
start on an old database (exit status 2) and changes nothing in it. The steps:
[docs/DOCKER.md](docs/DOCKER.md#changing-over-from-a-version-of-2026), or [docs/LINUX.md](docs/LINUX.md#changing-over-from-a-version-of-2026)
without Docker. The import was tried on one real index of 2.5 million torrents: make a dump first.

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

The server's go in `.env`; run `docker compose up -d` after a change. A worker's go in `docker/worker.env`, and it has
[its own command](docs/WORKERS.md#cautious-start). [docs/CONFIG.md](docs/CONFIG.md) lists them all.

| Setting | Default | What it does |
|---|---|---|
| `MAGNETAR_VERSION` | `latest` | Image version to run |
| `MAGNETAR_PUBLISH` | `127.0.0.1:8787` | Host address and port of the API, which is plain HTTP |
| `MAGNETAR_ROOT_NPUB` | unset | Trust root; can also be set in the app or web UI |
| `MAGNETAR_CRAWL_INTERVAL_SECS` | `900` | Pause between Nostr crawls |
| `MAGNETAR_DOWNLOADS` | `false` | Download engine on the server, with its own DHT node and no limit |
| `MAGNETAR_LIVENESS_DHT` | `false` | The server itself asks the DHT when no tracker answers a seed check. Workers do so by default |
| `MAGNETAR_WORKER_TOKENS` | unset | Workers allowed to connect: `name:token,name:token` |
| `MAGNETAR_LINE` (worker) | unset: no DHT crawl | What the worker crawls from: `home`, `shared` or `direct` |
| `MAGNETAR_TMDB_TOKEN` | unset | Your TMDB token, for posters and overviews |
| `MAGNETAR_NTFY_URL`, `MAGNETAR_NTFY_TOPIC` | unset | Push alerts for saved searches; keep the topic secret |

## Network load

A router keeps an entry for every address your machines talk to, and the DHT means thousands of addresses.
On one consumer router with 128 MB of memory, an older version at 75 DHT queries/s with UPnP took the whole network down in about
20 s; at 12 queries/s the route cache was full in 15 min. So a worker now limits **how many different addresses** it
contacts, whatever it does, and the kind of line decides how many:

| `MAGNETAR_LINE` | For | Addresses per 5 min | DHT queries/s | New TCP connections/s |
|---|---|---:|---:|---:|
| `home` | a small consumer router | 1,024 | 10 | 3 |
| `shared` | a router that holds more, shared with other services | 4,096 | 40 | 12 |
| `direct` | a server with its own address, no router | no limit | 50 to 200 | 25 to 100 |

Measured, in `polite` mode:

- on a home line with `home`, 30 minutes: latency unchanged at 5.2 ms, 374 torrents stored;
- on a second line with a server, with `shared`, 2 hours: no loss, latency unchanged at 5.2 ms, about 2,740 torrents an hour. The
  crawl was paused 28 % of that time by a ceiling set by hand (7,000 connections on the machine), and averaged 11 queries/s;
- on the home line with `shared`, 2 hours: no loss, latency unchanged at 5.3 ms, about 3,470 torrents an hour, never paused.

**UNVERIFIED:** other routers, longer runs, a torrent client on the same line, and `direct`. No rate is known to be safe on every
router. The server alone keeps to 1,024 addresses per 5 minutes, without the DHT. Without a worker, torrents that no
tracker knows are never checked. More: [docs/WORKERS.md](docs/WORKERS.md#before-you-start-protect-the-router).

## Limits to know about

- **A home router is the bottleneck for the DHT**, not the internet line (see above).
- **The API token is the only lock.** Anyone who has it, or can read `.env`, has full access.
- **Bots publish most of the Nostr torrents**: mirrors of sites such as Nyaa, TPB and YGG.
- **DHT swarm sizes are estimates**, and "unknown" does not mean "dead".
- **Search needs its index.** While it is built the first time, searches find only the part that is ready, newest torrents first.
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
