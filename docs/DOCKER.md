# Running the server with Docker

This page installs the Magnetar server with Docker Compose, then covers updates, backups, the
DHT crawler and crawl workers. To choose between Docker and the plain Linux binary, read
[DEPLOY.md](DEPLOY.md) first. Every setting is in [CONFIG.md](CONFIG.md).

`compose.yml` runs two containers:

| Service | Image | Role |
|---|---|---|
| `db` | `postgres:18` | the database, reachable only from the other container |
| `magnetar` | `ghcr.io/awake-devel/magnetar` | crawler, search, API and web UI |

Nothing is installed on the host apart from Docker: no systemd unit, timer or udev rule. Both
containers restart after a crash or a reboot (`restart: unless-stopped`), as long as Docker
itself starts at boot.

## Quick start

You need Docker with the compose plugin, on a 64-bit x86 or ARM machine.

1. Get the files of the release:

   ```sh
   git clone --branch v0.3.2-redeploy1 https://github.com/awake-devel/magnetar
   cd magnetar
   cp .env.example .env && chmod 600 .env
   ```

2. Make two secrets:

   ```sh
   openssl rand -hex 24    # database password
   openssl rand -hex 32    # API token
   ```

3. Edit `.env`. Paste the values themselves: compose does not run `$(...)` in this file.

   ```sh
   POSTGRES_PASSWORD=<the first value>
   MAGNETAR_API_TOKEN=<the second value>
   MAGNETAR_VERSION=0.3.2-redeploy1
   ```

   On a home internet line, add these three as well ([why](#load-on-a-home-router)):

   ```sh
   MAGNETAR_DOWNLOADS=false
   MAGNETAR_LIVENESS_DHT=false
   MAGNETAR_LIVENESS_DHT_QPS=1
   ```

4. Start it:

   ```sh
   docker compose pull       # if this is refused, run: docker compose build
   docker compose up -d
   docker compose ps         # both "healthy" after about 30 s
   curl http://127.0.0.1:8787/health
   ```

   The answer starts with `{"status":"ok","version":"0.3.2","db":true`.

5. Open `http://127.0.0.1:8787/` on the same machine and sign in with the API token. To use the
   phone or another computer, read [Exposure](#exposure).

If `POSTGRES_PASSWORD` or `MAGNETAR_API_TOKEN` is missing, compose stops before it creates
anything and names the missing one.

**Set `MAGNETAR_VERSION`.** This page describes `0.3.2-redeploy1`, a pre-release. The default
tag `latest` never points at a pre-release tag like this one, so it gives you an older version.

| Image tag | What it is |
|---|---|
| `X.Y.Z-suffix` | one pre-release, such as `0.3.2-redeploy1` |
| `X.Y.Z` | one release |
| `latest` | the newest tag without a suffix |
| `edge` | the newest build of the `main` branch |

**Building instead of pulling.** `docker compose build` needs the whole checkout, not just
`compose.yml`. The first build took about 15 minutes on a 12-thread PC, and a rebuild after
a source change about 4.5. A Raspberry Pi takes much longer (not measured). If the pull fails,
`docker compose up -d` also falls back to building.

### Load on a home router

A torrent crawler contacts thousands of different addresses. A consumer router keeps an entry
for each one, and its tables can fill up long before the line is busy. The whole home network
then goes down. This has been measured: see "Network load" in the
[README](../README.md#network-load).

The DHT crawler is off by default, but a default server still contacts many addresses:

| Sender | Default | On a home line |
|---|---|---|
| Seed checks asking the DHT | on, up to 20 queries/s | `MAGNETAR_LIVENESS_DHT=false` |
| Seed checks asking trackers | on, up to 20 new contacts/s | `MAGNETAR_LIVENESS_DHT_QPS=1` |
| The download engine's own DHT node | on, with no rate limit from Magnetar | `MAGNETAR_DOWNLOADS=false` |
| The DHT crawler | off | `MAGNETAR_DHT=off` |

The two kinds of seed check share one limit, `MAGNETAR_LIVENESS_DHT_QPS`. With the DHT part off,
it paces the tracker contacts alone. One torrent can list up to 30 trackers, and each contact can
add a router entry. The value 1 is an estimate, **UNVERIFIED** on a small router.

With `MAGNETAR_LIVENESS_DHT=false`, seed checks ask only trackers, so a torrent that no tracker
knows gets no seed count. With `MAGNETAR_DOWNLOADS=false`, the server cannot download torrents
itself. Search and magnet links work the same.

### Exposure

The API is published on `127.0.0.1:8787`, so only the host itself can reach it. Choose one way
to open it:

- **Tailscale** (recommended for a phone): HTTPS with a real certificate, reachable only from
  your tailnet. Run this on the host, or use the [sidecar](#optional-tailscale-sidecar):

  ```sh
  tailscale serve status       # see which HTTPS ports are already used
  tailscale serve --bg --https=8443 http://127.0.0.1:8787
  ```

  Pick a port that nothing else serves: `tailscale serve` on a used port replaces what was
  there. Port 443 gives the shortest URL when it is free. On Linux, run the second command with
  `sudo`, or run `sudo tailscale set --operator=$USER` once. HTTPS certificates must be enabled
  for the tailnet: see [DEPLOY.md](DEPLOY.md#tailscale-recommended).
- **A reverse proxy** you already run (Caddy, Traefik, nginx, Synology's own) in front of
  `127.0.0.1:8787`. Examples are in [DEPLOY.md](DEPLOY.md#reverse-proxy-with-tls).
- **LAN**: `MAGNETAR_PUBLISH=0.0.0.0:8787`, or the host's LAN address and port. This is plain
  HTTP: the token travels in clear, so only do it on a network you trust. The Android app works
  this way. The web UI does not: its session cookie needs HTTPS, except on the host itself.

In the Android app, set **Server URL** to the address you chose and **API token** to
`MAGNETAR_API_TOKEN`.

Inside the container the server listens on `0.0.0.0:8787`. Leave that alone: the published port
decides what the host exposes.

### Environment

Compose reads `.env`, but the server only receives the variables that `compose.yml` lists under
`magnetar.environment`. So `TS_AUTHKEY` and `POSTGRES_PASSWORD` do not reach it as such (the
password is part of `DATABASE_URL`). To pass a variable that is not listed, create
`compose.override.yml` next to `compose.yml`; compose reads it by itself:

```yaml
services:
  magnetar:
    environment:
      MAGNETAR_SOMETHING: ${MAGNETAR_SOMETHING:-}
```

## What lives where

| Data | Where | Back it up? |
|---|---|---|
| The database | volume `<project>_db-data` | yes, with `pg_dump` ([below](#backups)) |
| Downloads | `/data/downloads` | your call |
| Download engine session | `/data/state/magnetar/downloads` | no |
| Search index | `/data/state/magnetar/search-index` | no, rebuilt from the database |
| IMDb datasets, country databases | `/data/state/magnetar/datasets`, `.../geoip` | no, downloaded again |
| Poster cache | `/data/.cache/magnetar/images` | no |
| Tailscale sidecar state | volume `<project>_tailscale-state` | no, sign in again |

`/data` is the volume `<project>_magnetar-data`. `<project>` is the directory name, unless you
pass `-p` or set `COMPOSE_PROJECT_NAME`.

To keep `/data` in a host folder, set `MAGNETAR_DATA=/path/to/folder`. The container runs as
uid and gid `10001`, which must be able to write there: set `MAGNETAR_UID` and `MAGNETAR_GID`
to the ids of the folder's owner (`id -u`, `id -g`).

## Day to day

```sh
docker compose logs -f magnetar
docker compose exec magnetar magnetar-server selftest       # database, DNS, TLS, UDP
docker compose run --rm magnetar crawl-once --seconds 60    # one Nostr crawl, JSON report
docker compose stop         # or: start
docker compose down         # removes the containers, keeps the volumes
```

`docker compose down -v` deletes the volumes too, and the database with them.

The web UI is served on the same port as the API ([WEB.md](WEB.md)). `MAGNETAR_WEB_UI=false`
turns it off.

On small hardware, these settings in `.env` reduce the work:

| Setting | Effect |
|---|---|
| `MAGNETAR_DOWNLOADS=false` | no download engine |
| `MAGNETAR_NIP66=false` | no discovery of new Nostr relays through monitors |
| `MAGNETAR_CRAWL_INTERVAL_SECS=3600` | a longer pause between Nostr crawls (default 900 s, `0` = continuous) |
| `MAGNETAR_CRAWL_MAX_RELAYS=10` | fewer relays per crawl (default 30) |
| `MAGNETAR_LIVENESS_TRACKER_RPS=0.5` | slower seed checks (default 1 request/s per tracker) |

### Resource limits

None are set by default. To keep Magnetar from competing with other services, put limits in
`compose.override.yml`:

```yaml
services:
  magnetar:
    cpus: "2.0"      # at most two cores
    mem_limit: 2g    # killed and restarted above this
  db:
    cpus: "2.0"
    mem_limit: 2g    # at least twice POSTGRES_SHARED_BUFFERS (below)
```

Measured on one index of about 0.5 million torrents (2026-10-26):

| | Server | Postgres |
|---|---|---|
| CPU | well under one core on average | not measured apart |
| Memory | about 0.5 GB | about 0.5 GB, with the older 128 MB buffer setting |

Building the search index and importing the IMDb datasets use several cores and more memory for
a few minutes. Leave headroom above `mem_limit: 1g`.

### Postgres settings

The `db` service starts Postgres with two settings above the Postgres defaults. Change them in
`.env`, then run `docker compose up -d`; the database is away for a few seconds.

| Variable | Default here | Postgres default | Meaning |
|---|---|---|---|
| `POSTGRES_MAX_WAL_SIZE` | `8GB` | 1 GB | disk space the write-ahead log may use between checkpoints |
| `POSTGRES_SHARED_BUFFERS` | `1GB` | 128 MB | memory for Postgres's own cache; about a quarter of the RAM you give the database |

Lower both on a machine with little memory or disk. They win over `ALTER SYSTEM`, and they only
apply to the bundled `db` service, not to an external `DATABASE_URL`.

Why they are raised: on one server with workers inserting all the time and the database on a
USB disk, commits took up to 25 s and a search timed out. About half of the checkpoints had
started because the log was full. **UNVERIFIED**: that the new values remove these stalls.

## Updates

`serve` applies database migrations when it starts, so an update needs no extra step. **A
migration has no way back**: after it, an older image refuses to start. Always dump first.

1. Take a dump and check it ([Backups](#backups)).
2. Get the files of the new version.
   - With git: `git fetch --tags && git checkout <new tag>`. If git refuses because you edited
     `compose.yml`, move your changes to `compose.override.yml`, run `git checkout -- compose.yml`
     and try again.
   - Without git: see [below](#updating-without-git).
3. Set `MAGNETAR_VERSION` in `.env` to the new version, without the `v`.
4. On a home line, check that `.env` contains these four lines. An older `.env` may not have them,
   and without the last three the server uses defaults that are too high
   ([why](#load-on-a-home-router)):

   ```sh
   MAGNETAR_DHT=off
   MAGNETAR_DOWNLOADS=false
   MAGNETAR_LIVENESS_DHT=false
   MAGNETAR_LIVENESS_DHT_QPS=1
   ```

5. Run:

   ```sh
   docker compose pull          # or: docker compose build
   docker compose up -d
   ```

   If you start the server with `-f compose.yml -f docker/compose.dht.yml` or with
   `--profile tailscale`, pass the same options here and in every other `pull` and `up -d`.
   Without the overlay, the container is recreated without the crawler's UDP ports, and the
   crawler is off unless `.env` sets `MAGNETAR_DHT`. Without the profile, the sidecar is not
   updated.
6. Update every crawl worker to the same version, and check its rates:
   [WORKERS.md](WORKERS.md#updating-a-worker).

Coming from v0.3.2 or older, the first start of `0.3.2-redeploy1` migrates the database. After
that you cannot go back to `latest` or `0.3.2` without restoring the dump.

### Updating without git

Unpack the archive of the new tag over the folder you already use:

```sh
cd <your magnetar folder>
curl -fL https://github.com/awake-devel/magnetar/archive/refs/tags/<new tag>.tar.gz | tar xz --strip-components=1
```

This replaces `compose.yml`, so keep your own changes in `compose.override.yml`. It leaves `.env`,
`compose.override.yml` and `docker/worker.env` alone, because the archive does not contain them.

**Do not start the new version from another folder without setting the project name.** Compose
names the volumes after the folder, so a new folder gets a new, empty database. If you want a new
folder, copy those three files into it and set `COMPOSE_PROJECT_NAME=<old name>` in the new `.env`.
`docker compose ls` shows the old name.

### Postgres updates

`docker compose pull` also fetches new Postgres 18 minor releases, which are safe in place. A
new major version (19) needs a dump and a restore, or `pg_upgrade`. Compose never does that by
itself, because the tag names the major version.

## Backups

The database is what you need to keep. A dump is consistent while the server runs:

```sh
docker compose exec -T db pg_dump -U magnetar -Fc magnetar > magnetar-$(date +%F).dump
docker compose exec -T db pg_restore -l < magnetar-$(date +%F).dump | head    # is it readable?
```

To restore, or to go back to an older version, load the dump into an **empty** database. This
deletes the current one:

```sh
docker compose up -d db
docker compose stop magnetar
docker compose exec -T db dropdb -U magnetar --if-exists --force magnetar
docker compose exec -T db createdb -U magnetar magnetar
docker compose exec -T db pg_restore -U magnetar -d magnetar < magnetar-2026-11-18.dump
docker compose up -d
```

If you go back to an older version, set `MAGNETAR_VERSION` before the last command. If you
changed `POSTGRES_USER` or `POSTGRES_DB`, use your names instead of `magnetar`.

**Nightly dumps.** `scripts/backup.sh` writes a dump to a local directory or to another machine
over ssh, and keeps the newest ones. A failed dump never replaces a good one.

| Variable | Default | Meaning |
|---|---|---|
| `MAGNETAR_BACKUP_DEST` | required | a directory, or `host:/directory` (ssh with key login) |
| `MAGNETAR_BACKUP_KEEP` | `7` | how many dumps to keep |
| `DOCKER` | `docker` | the docker command, for example `sudo -n docker` |

`packaging/magnetar-backup.service` and `.timer` run it every night at 04:30 as systemd user
units; the install steps are in the service file. User units run while you are logged out only
after `loginctl enable-linger`. Keep the dumps on another machine than the server.

Measured once: a 9.5 GB database (446,000 torrents) gave a 1.7 GB dump in 4.5 minutes over ssh.

Copying the `db-data` volume is also a valid backup, but only while `db` is stopped.

## Using an existing Postgres container or volume

**Another Postgres server.** Set `DATABASE_URL` in `.env` and start only the server:

```sh
docker compose up -d --no-deps magnetar
```

- `POSTGRES_PASSWORD` must still have a value, because compose checks it.
- Use Postgres 18 with the contrib extensions. The first migration creates `pg_trgm`; the owner
  of the database may do that.
- If Postgres runs on the Docker host, its name is `host.docker.internal` on Docker Desktop. On
  Linux, add `extra_hosts: ["host.docker.internal:host-gateway"]` to the magnetar service in
  `compose.override.yml`.

**An existing `postgres:18` volume.** If you ran Postgres in a plain container, for example

```sh
docker run -d --name magnetar-db -v magnetar-db-data:/var/lib/postgresql \
  -e POSTGRES_USER=magnetar -e POSTGRES_DB=magnetar -e POSTGRES_PASSWORD=... postgres:18
```

compose can take over its volume:

1. Take a dump: `docker exec magnetar-db pg_dump -U magnetar -Fc magnetar > before.dump`.
2. Put the **same** password, user and database into `.env` (`POSTGRES_PASSWORD`,
   `POSTGRES_USER`, `POSTGRES_DB`). Postgres ignores them on an existing volume, so a different
   password only makes the login fail.
3. Create `compose.override.yml` next to `compose.yml`:

   ```yaml
   volumes:
     db-data:
       external: true
       name: magnetar-db-data
   ```

4. Stop the old server process and the old container: `docker stop magnetar-db`. **Never** let
   two Postgres servers open one data directory.
5. Run `docker compose up -d`, then `docker compose logs db`. It must say `Database directory
   appears to contain a database; Skipping initialization`.
6. Once it works, remove the old container: `docker rm magnetar-db`. The volume stays, and
   `docker compose down -v` does not delete it because it is external.

The volume must have been mounted at `/var/lib/postgresql`, as `postgres:18` expects. A volume
mounted at `/var/lib/postgresql/data` holds an older Postgres: dump and restore instead.

## Optional Tailscale sidecar

If the host already runs Tailscale, use `tailscale serve` on the host ([Exposure](#exposure))
and skip this. Otherwise compose can run Tailscale in a third container:

1. In the Tailscale admin console, enable HTTPS certificates (DNS page) and create a one-off
   auth key (Settings, Keys).
2. In `.env`, set `TS_AUTHKEY=<the key>` and, if you like, `TS_HOSTNAME` (default `magnetar`).
3. Run `docker compose --profile tailscale up -d`.
4. The server is at `https://<TS_HOSTNAME>.<tailnet>.ts.net`. Remove the key from `.env`: it is
   only used on the first start.

The sidecar needs no `/dev/net/tun` and no extra rights. It is configured by
`docker/tailscale-serve.json`, which keeps Funnel (access from the public internet) off. You
can leave `MAGNETAR_PUBLISH` at `127.0.0.1:8787`.

**UNVERIFIED:** only the configuration was checked. The sidecar has not run against a real
tailnet.

## DHT crawler

The BitTorrent DHT crawler ([DHT.md](DHT.md)) is off by default.

> **Warning: this can take your home network down.** On one consumer router with 128 MB of
> memory, a crawl at 75 queries/s with UPnP took the whole LAN down in about 20 s. At
> 12 queries/s the same router's route cache was full after 15 minutes. The overlay below
> starts at **200 queries/s and 100 new TCP connections/s**. No rate has been shown to be safe
> on every router.

The query rate alone does not bound the load. Each of these adds router entries:

| Source | Setting | Default in `aggressive` mode |
|---|---|---|
| DHT queries, shared with seed checks | `MAGNETAR_DHT_QPS` | 200 per second |
| Seed-check lookups, each from a new local port | `MAGNETAR_LIVENESS_DHT` | `true`; inside the rate above, but known addresses add entries again |
| Answers to other DHT nodes | none | up to 300 per second, not covered by the rate above |
| New TCP connections to fetch metadata | `MAGNETAR_DHT_TCP_RATE` | half of the query rate, between 5 and 150 per second |
| TCP connections open at once | `MAGNETAR_DHT_TCP_MAX` | 350 |
| Strangers who contact you through mapped ports | `MAGNETAR_DHT_UPNP` | `true` |
| The download engine's own DHT node | `MAGNETAR_DOWNLOADS` | `true`, not covered by the rates above |

The server slows down when its connection test (`MAGNETAR_DHT_PROBE`) sees loss or delay. That
is a brake, not a guarantee: it only reacts once the router already suffers.

Crawling also shows this host's IP address in BitTorrent swarms. To turn it on:

1. Run the server with the [home line settings](#load-on-a-home-router) for at least a day first.
2. In `.env`, set the values of the cautious start in [WORKERS.md](WORKERS.md#cautious-start), which
   explains them:

   ```sh
   MAGNETAR_DHT=polite
   MAGNETAR_DHT_QPS=2
   MAGNETAR_DHT_TCP_RATE=1
   MAGNETAR_DHT_TCP_MAX=16
   MAGNETAR_DHT_PEER_LOOKUPS=1
   MAGNETAR_DHT_FETCH_CONCURRENCY=2
   MAGNETAR_DHT_UPNP=false
   MAGNETAR_LIVENESS_DHT=false
   MAGNETAR_DOWNLOADS=false
   ```

   **UNVERIFIED:** these values are an estimate for a small router, not a tested safe setting.
3. Run `docker compose up -d`. `polite` answers no other node and needs no open port, so it does not
   need the overlay below.
4. Watch the router and the line for several hours: at 12 queries/s the router above took
   15 minutes to fail. If the network gets slow, stop at once with `docker compose stop magnetar`.
   [WORKERS.md](WORKERS.md#what-to-watch-and-when-to-stop) lists what to look at, and
   [how to raise the rates](WORKERS.md#raising-the-rates).
5. To turn it off, set `MAGNETAR_DHT=off` in `.env` and run a plain `docker compose up -d`.

**The overlay, for `aggressive` mode.** This mode also answers other nodes, which adds load that
your limits do not cover. Use it only on a router you have measured. The overlay publishes UDP
ports 6891 to 6894 and sets `MAGNETAR_DHT=aggressive`, unless `.env` sets another mode:

```sh
docker compose -f compose.yml -f docker/compose.dht.yml up -d
```

Pass both `-f` options in every later `up -d` too. A plain one removes the UDP ports, and the
crawler stops unless `.env` sets `MAGNETAR_DHT`.

If you change `MAGNETAR_DHT_PORT` or `MAGNETAR_DHT_NODES`, change both sides of the port range
in the overlay. `MAGNETAR_DHT_PUBLISH` sets the host side.

**Opening ports** (`aggressive` only). Not needed: without open ports the crawler works, but it
hears less from other nodes. You can forward UDP 6891 to 6894 on the router by hand. UPnP from
inside a container needs two more variables, because the container does not see your LAN:

```sh
MAGNETAR_DHT_UPNP=true
MAGNETAR_DHT_UPNP_GATEWAY=192.168.1.1     # example: the router's LAN address
MAGNETAR_DHT_UPNP_LOCAL_IP=192.168.1.20   # example: this host's LAN address
```

Only UDP is mapped; the crawler never accepts TCP connections. **UNVERIFIED** on a real router
from a container.

**Watching it.** The Stats page of the web UI and the app shows the crawler. The same numbers:

```sh
curl -H "Authorization: Bearer <API token>" http://127.0.0.1:8787/api/v1/stats | jq .dht
```

Disk use has no cap. Early runs measured 6 to 10 KB of database per stored torrent.

**Extra blocklist terms.** Names are checked against a built-in list of illegal content that
cannot be turned off. To add terms, mount a file read-only in `compose.override.yml` and point
to it. If the file is missing or malformed, the server does not start, on purpose.

```yaml
services:
  magnetar:
    environment:
      MAGNETAR_BLOCKLIST_FILE: /config/blocklist.txt
    volumes:
      - ./blocklist.txt:/config/blocklist.txt:ro
```

## Platform notes

### Synology NAS (DSM 7.2+, x86_64 models)

1. Put the release files in a folder such as `/volume1/docker/magnetar`. `compose.yml`, a
   filled-in `.env` (`chmod 600`) and `docker/` are enough when the image can be pulled.
   Building needs the whole checkout. To update, replace the files in this same folder
   ([Updating without git](#updating-without-git)).
2. Over SSH in that folder, run `sudo docker compose up -d`. Or use **Container Manager,
   Project, Create** and pick the folder.
3. To keep downloads in a shared folder, set `MAGNETAR_DATA=/volume1/downloads/magnetar`, and
   `MAGNETAR_UID` and `MAGNETAR_GID` to its owner (`id <user>` over SSH).

32-bit ARM models are not supported. **UNVERIFIED** on a real DSM, x86_64 or ARM.

### Raspberry Pi (64-bit Raspberry Pi OS / Debian / Ubuntu, Pi 4 or 5)

1. Check that `uname -m` prints `aarch64`. A 32-bit system (`armv7l`) is not supported.
2. Install Docker Engine: `curl -fsSL https://get.docker.com | sh`.
3. Follow the [quick start](#quick-start). Pull the image rather than building on the Pi.
4. On a Pi with little memory, lower `POSTGRES_SHARED_BUFFERS`.

Keep the Postgres volume on an SSD, not on the SD card: the crawler writes all the time.
**UNVERIFIED** on arm64: CI builds the arm64 image and checks that it starts, but the full
server has not been run on a real device.

### Docker Desktop (macOS, Windows)

The commands are the same in a terminal. The server stops when the computer sleeps, so crawling
pauses too. To reach it from a phone, use Tailscale on the host, or set
`MAGNETAR_PUBLISH=0.0.0.0:8787` and allow the port in the system firewall.
**UNVERIFIED** on macOS and Windows.

## Image details

- Built from `rust:1.99.0-slim-trixie`; runs on `debian:trixie-slim`. Both are pinned by digest.
- Runs as the unprivileged user `magnetar` (uid and gid 10001), with home and volume `/data`.
- Entry point `magnetar-server`, default command `serve`, port 8787.
- "Healthy" means that `GET /health` answers and that the server reaches Postgres.
- Logs are plain text. `RUST_LOG` sets the level (default `info`).
- The first image (October 2026) was 151 MB unpacked and 40.5 MB compressed on amd64. The
  current one was not measured.
- The Dockerfile does not cross-compile: build on a machine of the same architecture.

## Crawl workers

A crawl worker is a second machine, usually on another internet line, that takes a share of the
seed checks and can run the DHT crawler. It needs no database.
[WORKERS.md](WORKERS.md) has the details; this is the short version for Docker.

> **Warning: do not start a worker with the default rates behind a home router.**
> `docker/compose.worker.yml` turns the DHT crawler on with rates far too high for one. If you
> lower only `MAGNETAR_DHT_QPS`, the worker still opens up to 300 TCP connections per second.

| Setting | Default in `docker/compose.worker.yml` |
|---|---|
| `MAGNETAR_DHT` | `aggressive` |
| `MAGNETAR_DHT_QPS` | `1000` |
| `MAGNETAR_DHT_TCP_RATE` | `300` |
| `MAGNETAR_DHT_TCP_MAX` | `350` |
| `MAGNETAR_DHT_UPNP` | `false` |

1. On the server, give the worker a name and its own token in `.env`, then run
   `docker compose up -d`:

   ```sh
   MAGNETAR_WORKER_TOKENS=worker1:<output of: openssl rand -hex 32>
   ```

2. Make the server reachable from the worker machine ([Exposure](#exposure)): by default only the
   server itself can connect. With Tailscale, the worker machine must be in the same tailnet. Then
   test the address from the worker machine:

   ```sh
   curl https://<server address>/health    # for example https://<machine>.<tailnet>.ts.net:8443/health
   ```

   It must answer, and `features` must contain `workers`.
3. On the worker machine, get the same version of the files as the server:

   ```sh
   git clone --branch v0.3.2-redeploy1 https://github.com/awake-devel/magnetar
   cd magnetar
   ```

4. Create `docker/worker.env`. With these values the worker only does seed checks through trackers,
   slowly, and sends no DHT traffic (**UNVERIFIED** on a small router):

   ```sh
   MAGNETAR_VERSION=0.3.2-redeploy1
   MAGNETAR_WORKER_SERVER=https://<server address, with its port>
   MAGNETAR_WORKER_TOKEN=<the token, without the name>
   MAGNETAR_DHT=off
   MAGNETAR_DHT_UPNP=false
   MAGNETAR_LIVENESS_DHT=false
   MAGNETAR_LIVENESS_DHT_QPS=1
   MAGNETAR_WORKER_LIVENESS_BATCH=100
   ```

5. Start it. Pass both options in every command, also for `logs` and `stop`:

   ```sh
   chmod 600 docker/worker.env
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env up -d
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env ps
   ```

   "Healthy" means that the server accepted a heartbeat in the last 3 minutes.
6. To crawl the DHT as well, wait at least a day without trouble. Then add stage 2 of the
   [cautious start](WORKERS.md#cautious-start): `polite` mode with low values for every limit.
7. To update it later, follow [WORKERS.md](WORKERS.md#updating-a-worker).

The worker publishes UDP ports 6891 to 6894 and nothing else.
