# Running the server with Docker

This page installs the Magnetar server with Docker Compose, then covers updates, backups, the change from a
version of 2026, and crawl workers. To choose between Docker and the plain Linux binary, read
[DEPLOY.md](DEPLOY.md) first. Every setting is in [CONFIG.md](CONFIG.md).

`compose.yml` runs two containers:

| Service | Image | Role |
|---|---|---|
| `db` | `postgres:18` | the database, reachable only from the other containers |
| `magnetar` | `ghcr.io/awake-devel/magnetar` | Nostr crawl, seed checks, search, API and web UI |

Nothing is installed on the host apart from Docker: no systemd unit, timer or udev rule. Both
containers restart after a crash or a reboot (`restart: unless-stopped`), as long as Docker
itself starts at boot.

## Quick start

You need Docker with the compose plugin, on a 64-bit x86 or ARM machine.

> **Magnetar already runs here, in a version of 2026?** Its database is not upgraded. Go to
> [Changing over from a version of 2026](#changing-over-from-a-version-of-2026).

1. Get the files of the release:

   ```sh
   git clone --branch v0.4.0 https://github.com/awake-devel/magnetar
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
   MAGNETAR_VERSION=0.4.0
   ```

4. Start it:

   ```sh
   docker compose pull       # if this is refused, run: docker compose build
   docker compose up -d
   docker compose ps         # both "healthy" after about 30 s
   curl http://127.0.0.1:8787/health
   ```

   The answer starts with `{"status":"ok","version":"0.4.0","db":true`.

5. Open `http://127.0.0.1:8787/` on the same machine and sign in with the API token. To use the
   phone or another computer, read [Exposure](#exposure).

If `POSTGRES_PASSWORD` or `MAGNETAR_API_TOKEN` is missing, compose stops before it creates
anything and names the missing one.

**Set `MAGNETAR_VERSION`**, so that an update happens when you decide it. The default tag `latest` never points
at a pre-release.

| Image tag | What it is |
|---|---|
| `X.Y.Z-suffix` | one pre-release, such as `0.4.0-rc1` |
| `X.Y.Z` | one release |
| `latest` | the newest tag without a suffix |
| `edge` | the newest build of the `main` branch |

**Building instead of pulling.** `docker compose build` needs the whole checkout, not just
`compose.yml`. The first build took about 15 minutes on a 12-thread PC, and a rebuild after
a source change about 4.5. A Raspberry Pi takes much longer (not measured). If the pull fails,
`docker compose up -d` also falls back to building.

To run your own checkout instead of a release, first set `MAGNETAR_VERSION` to a name no release has, such as
`0.4.0-local1`, then `docker compose build` **before** `up -d`. Without a build, `up -d` runs whatever image the tag
names, however old.

### Load on a home router

A torrent crawler contacts thousands of different addresses. A consumer router keeps an entry
for each one, and its tables can fill up long before the line is busy. The whole home network
then goes down. This has been measured: see "Network load" in the
[README](../README.md#network-load).

The defaults are chosen for such a line. The server never crawls the DHT, and it keeps to a limit:

| Sender | Default | Setting |
|---|---|---|
| Relays, trackers, TMDB and other servers | at most 1,024 different addresses in 300 s and 20 new connections per second | `MAGNETAR_NET_DESTS`, `MAGNETAR_NET_FLOWS` |
| Seed checks asking trackers | at most 20 new contacts/s, inside that limit | `MAGNETAR_LIVENESS_DHT_QPS` |
| Seed checks asking the DHT | **off**, left to the crawl workers | `MAGNETAR_LIVENESS_DHT` |
| The download engine, with its own DHT node and **no limit** | **off** | `MAGNETAR_DOWNLOADS` |

The effect of these defaults on a small router over many days is **UNVERIFIED**. If the network still suffers, lower
`MAGNETAR_NET_DESTS` and `MAGNETAR_LIVENESS_DHT_QPS`.

What you miss: without a [crawl worker](#crawl-workers), torrents that no tracker knows are never checked, and no
torrents are found in the DHT. With downloads off, the server cannot download torrents itself. Search and
magnet links work the same.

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
- **Never publish this port on the internet.** The server limits neither the time a client takes to send its
  headers nor the number of connections; a proxy in front must do it ([DEPLOY.md](DEPLOY.md#reverse-proxy-with-tls)).
- **LAN**: `MAGNETAR_PUBLISH=0.0.0.0:8787`, or the host's LAN address and port. This is plain
  HTTP: the token travels in clear, so only do it on a network you trust. The Android app works
  this way. The web UI does not: its session cookie needs HTTPS, except on the host itself.

In the Android app, set **Server URL** to the address you chose and **API token** to
`MAGNETAR_API_TOKEN`.

Inside the container the server listens on `0.0.0.0:8787`. Leave that alone: the published port
decides what the host exposes.

### Environment

Compose reads `.env`, but the server only receives the variables that `compose.yml` lists under
`magnetar.environment`: all its settings but one ([CONFIG.md](CONFIG.md#docker-compose)). So `TS_AUTHKEY` and `POSTGRES_PASSWORD` do not reach it as such (the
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
| The database | volume `<project>_db-v2`, or the host directory `<MAGNETAR_DB_DIR>-v2` | yes, with `pg_dump` ([below](#backups)) |
| Downloads | `/data/downloads` | your call |
| Download engine session | `/data/state/magnetar/downloads` | no |
| Search index | `/data/state/magnetar/search-index-v2` | no, rebuilt from the database |
| IMDb datasets, country databases | `/data/state/magnetar/datasets`, `.../geoip` | no, downloaded again |
| Poster cache | `/data/.cache/magnetar/images` | no |
| Report of the one-time import | `/data/state/magnetar/import-report.json` | no |
| Tailscale sidecar state | volume `<project>_tailscale-state` | no, sign in again |

The `-v2` keeps the new database and index apart from those of 2026, which were in `<project>_db-data` (or
`MAGNETAR_DB_DIR` itself) and `search-index` (D206). **`MAGNETAR_DB_DIR` must not end in a slash**: `/fast/db/` would give
`/fast/db/-v2`, inside the old directory, and deleting the old database would delete the new one too.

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

A stop takes up to 25 s for the server, whatever still runs, and longer for the database, which may first write a large
checkpoint (compose gives it 2 minutes).

**One program per database.** Only one `serve` or `import` may use a database. A second `serve` stops with exit status
1, and so does one whose place was taken; `restart: unless-stopped` then starts it again and again. Look at
`docker compose logs magnetar` when the container keeps restarting. Exit status 2 means that the database is refused:
made by a version of 2026, by a newer version, or with an unfinished import. Nothing was changed then.

The web UI is served on the same port as the API ([WEB.md](WEB.md)). `MAGNETAR_WEB_UI=false`
turns it off.

On small hardware, these settings in `.env` reduce the work:

| Setting | Effect |
|---|---|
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
    mem_limit: 4g    # at least twice POSTGRES_SHARED_BUFFERS (below)
```

Measured on one index of about 0.5 million torrents (2026-10-26, an older version):

| | Server | Postgres |
|---|---|---|
| CPU | well under one core on average | not measured apart |
| Memory | about 0.5 GB | about 0.5 GB, with the older 128 MB buffer setting |

Building the search index and importing the IMDb datasets use several cores and more memory for
a few minutes. Leave headroom above `mem_limit: 1g`.

### Postgres settings

The `db` service starts Postgres with settings for a database that is written to all the time (D145, D205). Two can be
changed in `.env`; then run `docker compose up -d`, and the database is away for a few seconds.

| Variable | Default here | Postgres default | Meaning |
|---|---|---|---|
| `POSTGRES_MAX_WAL_SIZE` | `8GB` | 1 GB | disk space the write-ahead log may use between checkpoints |
| `POSTGRES_SHARED_BUFFERS` | `2GB` | 128 MB | memory for Postgres's own cache; about a quarter of the RAM you give the database |

Lower both on a machine with little memory or disk. The others are in `compose.yml`: a checkpoint every 30 minutes instead of 5,
a compressed log, and messages in `docker compose logs db` about lock waits over 1 s, vacuums over 30 s and
temporary files. All of them win over `ALTER SYSTEM`, and only apply to the bundled `db` service.

The price: after a crash, Postgres reads up to `POSTGRES_MAX_WAL_SIZE` of log before it answers. **UNVERIFIED**: how
long that takes, and what the settings gain on a real index.

To see which statements are slow, switch the statistics on once per database:

```sh
docker compose exec db sh -c 'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -c "CREATE EXTENSION pg_stat_statements"'
```

## Updates

These steps are for updates **between versions with the new database** (0.4.0 and later). From a version of 2026, read
[the next section](#changing-over-from-a-version-of-2026) instead.

`serve` applies database migrations when it starts, so an update needs no extra step. **A
migration has no way back**: after it, an older image refuses to start. Always dump first.

1. Take a dump and check it ([Backups](#backups)).
2. Get the files of the new version.
   - With git: `git fetch --tags && git checkout <new tag>`. If git refuses because you edited
     `compose.yml`, move your changes to `compose.override.yml`, run `git checkout -- compose.yml`
     and try again.
   - Without git: see [below](#updating-without-git).
3. Set `MAGNETAR_VERSION` in `.env` to the new version, without the `v`.
4. Run:

   ```sh
   docker compose pull          # or: docker compose build
   docker compose up -d
   ```

   If you start the server with `--profile tailscale`, pass it here and in every other `pull` and `up -d`. Otherwise the
   sidecar is not updated.
5. Update every crawl worker to the same version:
   [WORKERS.md](WORKERS.md#updating-a-worker).

### Updating without git

Unpack the archive of the new tag over the folder you already use. Delete the old sources first: files that the new
version no longer has would stay, and a build would take them in.

```sh
cd <your magnetar folder>
rm -rf crates docker/compose.dht.yml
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

## Changing over from a version of 2026

The database was rebuilt from scratch. **A database of 2026 (up to v0.3.2-redeploy1) is not upgraded.** You create a new,
empty one beside it, and a command copies the torrents over, once. The old database is only read. No Magnetar
program ever deletes it or its search index: you do that by hand, when you are satisfied.

Started on an old database, the new version changes nothing, says `This database was made by Magnetar 2026 and cannot
be upgraded`, and exits with status 2. With `restart: unless-stopped` it does so again and again. That also happens to a
setup that follows `latest` with its old `compose.yml`: [going back](#going-back) is easy.

**What is copied:** torrents from both sources with their file lists and last seed counts, the signed Nostr events, relays,
trust scores, block lists, your settings, trust overrides, corrections and saved searches, header probes, and the title
links you made by hand. **What is not:** the history of seed counts, the hourly charts, the list of hashes heard of in the DHT,
waiting work, and the sign-ins of the web UI (sign in again). IMDb and anime data are downloaded and matched
again. Some torrents may change category or disappear, because today's rules are applied to them; the report counts them.

**You need** disk space for both databases, and a server that may stay off for a while. A real index of 2.5 million
torrents (21 GB) took between 49 and 67 minutes on a laptop, and became 7.2 GB ([BASELINE.md](BASELINE.md)). That is the only
real index copied so far.

1. **Dump the old database**, with the old files and the old version still in place, and keep the dump. Its name must
   not start with `magnetar2`, which marks dumps of the new database:

   ```sh
   docker compose exec -T db pg_dump -U magnetar -Fc magnetar > magnetar-$(date +%F).dump
   docker compose exec -T db pg_restore -l < magnetar-$(date +%F).dump | head    # is it readable?
   ```

   The old database must have been used by `0.3.2-redeploy1`. If yours is older, start that version on it once first: the import
   refuses anything else and says so.
2. **Note the project name** (`docker compose ls`; usually the folder's name) and keep a copy of the old `compose.yml` and
   `.env`: you need them to go back. Then **stop everything that writes**: every crawl worker, then the old server
   and its database.

   ```sh
   docker compose down       # never with -v
   ```
3. **Get the new files** as in [Updates](#updates), step 2, into the **same** folder, and edit `.env`:
   - `MAGNETAR_VERSION=0.4.0`. Do this first: the old program must not start on the new database;
   - no slash at the end of `MAGNETAR_DB_DIR`, if you use it;
   - remove `MAGNETAR_SEARCH_INDEX` and the settings of the old crawler (`MAGNETAR_DHT`, `MAGNETAR_DHT_QPS`, `MAGNETAR_DHT_NODES`, ...),
     which do nothing here any more. `MAGNETAR_DHT_PROBE` and `MAGNETAR_DHT_FETCH_KNOWN` still work;
   - remove `MAGNETAR_LIVENESS_DHT_QPS=1`, which the old guides told you to add: it slows the seed checks to one new tracker
     contact a second. The default is 20, and `MAGNETAR_NET_DESTS` now limits the addresses;
   - `MAGNETAR_DOWNLOADS` and `MAGNETAR_LIVENESS_DHT` are now off unless you set them to `true`;
   - **memory of `db`**: Postgres now takes 2 GB for its cache instead of 1. If `compose.override.yml` limits `db` to `mem_limit: 2g`,
     as the old guide showed, raise it to `4g` or more, or set `POSTGRES_SHARED_BUFFERS=1GB`. On a machine with less than 8 GB of
     memory, set it to about a quarter of the memory. Otherwise Postgres can run out of memory during the copy.

   From now on, leave `-f docker/compose.dht.yml` out of your commands: that file is gone, and Compose fails when it is named.
4. **Check that the new database gets a place of its own.** This must show `db-v2`, or your directory with `-v2`:

   ```sh
   docker compose config | grep -B1 'target: /var/lib/postgresql'
   ```

   On btrfs, create that directory yourself, while it is empty, without copy-on-write: `sudo mkdir <dir>-v2 && sudo chattr +C <dir>-v2`.
5. **Create the new, empty database**:

   ```sh
   docker compose pull       # or: docker compose build
   docker compose run --rm magnetar migrate
   ```

6. **Start the old Postgres beside it**, on the old volume `<project>_db-data` (or the old directory), in the network
   `<project>_default`, so that the new container can reach it. Nothing else may use that volume meanwhile.

   ```sh
   docker volume ls | grep db-data      # the exact name of the old volume
   docker run -d --name magnetar-old-db --network <project>_default --shm-size 512m \
     -v <project>_db-data:/var/lib/postgresql postgres:18
   docker exec magnetar-old-db pg_isready -U magnetar     # repeat until it says "accepting connections"
   ```

   If the old installation used `MAGNETAR_DB_DIR`, write `-v <that directory, without -v2>:/var/lib/postgresql` instead. No
   password is needed here: the old database has its own. If the container stops at once and `docker logs magnetar-old-db` asks for
   `POSTGRES_PASSWORD`, the volume or directory is the wrong one, and empty. **UNVERIFIED**: this step has not been tried on a real
   installation yet.

7. **Copy.** Put the address of the old database in `.env`, not on the command line, where other users of the machine
   could read the password. Use the user, password and database name of the old installation:

   ```sh
   MAGNETAR_IMPORT_FROM=postgres://magnetar:<password>@magnetar-old-db:5432/magnetar
   ```

   ```sh
   docker compose run --rm magnetar import
   echo $?
   ```

   | Exit status | Meaning | What to do |
   |---|---|---|
   | 0 | everything is copied, and every difference is explained | go on |
   | 1 | it stopped half way (error, lost connection, Ctrl-C) | run the same command again: it goes on where it was |
   | 2 | refused, nothing was done; the message says why | mend that first. For example: a server still runs, or the old database is too old. If the new one already holds torrents: [Started too early](#started-too-early) |
   | 3 | everything is copied, but the check found a difference it cannot explain | read the report before you go on. The server would start |

   The report is printed, and saved as `/data/state/magnetar/import-report.json`. It holds counts, and the hashes
   and keys of some rows, but no titles or file names.
   Read the line `Hidden as adult before, not any more`: these torrents now show without the adult filter. The line
   after it counts the other way round. A change of category is listed with both names, old and new.
   Until an import is finished, `serve` refuses to start (status 2). After the server has stored its first torrent, no import into this database
   is possible any more.
8. **Remove `MAGNETAR_IMPORT_FROM` from `.env`**, before the server starts: it holds a password, and the server's container
   would get it. Then remove the old Postgres container, but **not its volume**:

   ```sh
   docker stop -t 120 magnetar-old-db && docker rm magnetar-old-db
   ```
9. **Start the server**: `docker compose up -d`. It builds the search index, which takes a few minutes, and
   loads the IMDb data. Seed checks that were overdue are spread over two weeks.
10. **Update the workers** ([WORKERS.md](WORKERS.md#updating-a-worker)). They do not crawl until `MAGNETAR_LINE` is set.

Links to title pages and saved searches with `media:<number>` no longer find anything, because titles get new numbers. Make
them again; `imdb:tt...` keeps working.

### Started too early

You ran `docker compose up -d` before the copy, and the index is empty or `import` says that the new database holds torrents. Or
the old program started on the new files, and the new one says that the database was made by Magnetar 2026. **Your torrents are
still in the old database**, `<project>_db-data` or your directory without `-v2`. Empty the **new** one and go on.
Remove the old Postgres container first if it runs: it keeps the network in use, and step 6 cannot start a second
one with its name.

```sh
docker stop -t 120 magnetar-old-db && docker rm magnetar-old-db    # only if you started it in step 6; never its volume
docker compose down                     # never with -v
docker volume ls | grep db-             # db-data is the old one, db-v2 the new one
docker volume rm <project>_db-v2        # only the one that ends in -v2
```

With `MAGNETAR_DB_DIR`, delete what is in the directory **with** `-v2` instead. Then check that `.env` has `MAGNETAR_VERSION=0.4.0` and go
on at step 3. If you have no dump yet, make it when the old Postgres runs (step 6):
`docker exec magnetar-old-db pg_dump -U magnetar -Fc magnetar > magnetar-$(date +%F).dump`.

What the new server found in the meantime is lost, and is found again by the next crawl. **UNVERIFIED**: these steps have not been
tried on a real installation yet.

### Going back

The old volume and the old index are untouched. Remove `magnetar-old-db` if it still runs (step 8): two Postgres
servers on one volume can destroy it. Stop the new server (`docker compose down`), put back the old
`compose.yml` **and** the old `.env` with its `MAGNETAR_VERSION`, both, and run `docker compose up -d`. The old version finds its own database again. It does
not know what the new one found since.

### Deleting the old database

Once you have used the new one for a while and have a dump: `docker volume rm <project>_db-data` (**without** `-v2`), or
delete the old directory, the one **without** `-v2`. In the data volume, `/data/state/magnetar/search-index` can go too. This has no way back.

## Backups

The database is what you need to keep. A dump is consistent while the server runs:

```sh
docker compose exec -T db pg_dump -U magnetar -Fc magnetar > magnetar2-$(date +%F).dump
docker compose exec -T db pg_restore -l < magnetar2-$(date +%F).dump | head    # is it readable?
```

To restore, or to go back to an older version, load the dump into an **empty** database. This
deletes the current one:

```sh
docker compose up -d db
docker compose stop magnetar
docker compose exec -T db dropdb -U magnetar --if-exists --force magnetar
docker compose exec -T db createdb -U magnetar magnetar
docker compose exec -T db pg_restore -U magnetar -d magnetar < magnetar2-2027-01-18.dump
docker compose up -d
```

A dump of a real index of 2.5 million torrents was restored this way once, in about 4 minutes, with equal row counts
([docs/BASELINE.md](BASELINE.md)). Try your own once on a scratch database before you rely on it.

If you go back to an older version, set `MAGNETAR_VERSION` before the last command. A dump made by a version of 2026
only works with such a version. If you
changed `POSTGRES_USER` or `POSTGRES_DB`, use your names instead of `magnetar`.

**Nightly dumps.** `scripts/backup.sh` writes a dump to a local directory or to another machine
over ssh, and keeps the newest ones. A failed dump never replaces a good one (D207):

- It keeps the newest dumps, and the last one of each of a few earlier weeks.
- A dump under 70 % of the size of the one before may mean lost data. It is kept as `*.dump.small`, nothing is deleted, and the script
  exits with status 1, every night, until you accept the new size with one run with `MAGNETAR_BACKUP_ALLOW_SMALLER=1`.
- Dumps are called `magnetar2-<date>T<time>.dump`. Those of 2026, `magnetar-...`, are counted apart and never pushed out by new
  ones.

| Variable | Default | Meaning |
|---|---|---|
| `MAGNETAR_BACKUP_DEST` | required | a directory, or `host:/directory` (ssh with key login) |
| `MAGNETAR_BACKUP_KEEP` | `7` | how many of the newest dumps to keep (at least 1) |
| `MAGNETAR_BACKUP_KEEP_WEEKLY` | `4` | besides those, the last dump of this many earlier weeks (`0` = none) |
| `MAGNETAR_BACKUP_ALLOW_SMALLER` | unset | `1`: accept a much smaller dump, for this run |
| `COMPOSE_DIR` | the script's checkout | folder with `compose.yml` and `.env` |
| `DOCKER` | `docker` | the docker command, for example `sudo -n docker` |

`packaging/magnetar-backup.service` and `.timer` run it every night at 04:30 as systemd user
units; the install steps are in the service file. User units run while you are logged out only
after `loginctl enable-linger`. Keep the dumps on another machine than the server.

Measured once, with a version of 2026: a 9.5 GB database (446,000 torrents) gave a 1.7 GB dump in 4.5 minutes over ssh.

Copying the `db-v2` volume is also a valid backup, but only while `db` is stopped.

## Moving the database to another disk

`MAGNETAR_DB_DIR` (D149) puts the Postgres files in a host directory instead of the `db-v2`
volume, for instance on an internal SSD when `/var/lib/docker` sits on a slower USB disk. **Compose adds `-v2` to the
name**, so copy to the directory with `-v2`, and set the variable without it and without a slash at the end. With
the server and the database stopped:

```sh
sudo docker compose stop magnetar db
sudo mkdir -p /fast/magnetar-db-v2
sudo rsync -aHAX --numeric-ids /var/lib/docker/volumes/<project>_db-v2/_data/ /fast/magnetar-db-v2/
# No output = identical (checksums of every file):
sudo rsync -anc --itemize-changes --numeric-ids \
  /var/lib/docker/volumes/<project>_db-v2/_data/ /fast/magnetar-db-v2/ | grep -v '^\.d'
echo 'MAGNETAR_DB_DIR=/fast/magnetar-db' >> .env
sudo docker compose up -d db      # then check a row count before starting magnetar
sudo docker compose up -d magnetar
```

Keep the old volume until the new copy has run for a while; remove it with
`sudo docker volume rm <project>_db-v2`. Removing `MAGNETAR_DB_DIR` goes back to the volume
as it was at the copy. On a filesystem without POSIX permissions (exFAT, most network
shares) Postgres refuses to start.

## Using an existing Postgres container or volume

**Another Postgres server.** Set `DATABASE_URL` in `.env` and start only the server:

```sh
docker compose up -d --no-deps magnetar
```

- `POSTGRES_PASSWORD` must still have a value, because compose checks it.
- **Postgres 18 or later is required**, with the contrib extensions; the server refuses an older one. The first migration
  creates `pg_trgm`, which the owner of the database may do.
- If Postgres runs on the Docker host, its name is `host.docker.internal` on Docker Desktop. On
  Linux, add `extra_hosts: ["host.docker.internal:host-gateway"]` to the magnetar service in
  `compose.override.yml`.

**An existing `postgres:18` volume.** This is for a database made by this version. One of 2026 has to be
[copied](#changing-over-from-a-version-of-2026). If you ran Postgres in a plain container, for example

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
     db-v2:
       external: true
       name: magnetar-db-data
   ```

   Leave `MAGNETAR_DB_DIR` unset.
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

The server does not crawl the DHT (D156), and `compose.yml` publishes no port for it. [Crawl workers](#crawl-workers) do it, on
another machine or beside the server. `MAGNETAR_DHT` or `MAGNETAR_LINE` in the server's `.env` only cause a warning in the log. The
old overlay `docker/compose.dht.yml` is gone.

> **A DHT crawl can take your home network down.** Read [WORKERS.md](WORKERS.md#before-you-start-protect-the-router) first.
> A worker does not crawl until you tell it what kind of line it is on. Crawling also shows this host's IP address in
> BitTorrent swarms.

**On the server's own machine**, run a worker beside it with `docker/compose.worker.yml` (steps [below](#crawl-workers)). Both then share one
line: see [WORKERS.md](WORKERS.md#other-programs-on-the-same-line). As `MAGNETAR_WORKER_SERVER`, give it the server's HTTPS address
([Exposure](#exposure)), port included, as from any other machine. `http://127.0.0.1:8787` does not work: inside the worker's
container, that is the worker itself. **UNVERIFIED**: the two compose files have not been run on one host.

**Opening ports** (`aggressive` mode only). Not needed: without open ports the crawler works, but it
hears less from other nodes. Never do it on a home line. You can forward UDP 6891 to 6894 on the router by hand. UPnP from
inside a container needs two more variables in `docker/worker.env`, because the container does not see your LAN:

```sh
MAGNETAR_DHT_UPNP=true
MAGNETAR_DHT_UPNP_GATEWAY=192.168.1.1     # example: the router's LAN address
MAGNETAR_DHT_UPNP_LOCAL_IP=192.168.1.20   # example: this host's LAN address
```

Only UDP is mapped; the crawler never accepts TCP connections. **UNVERIFIED** on a real router
from a container.

**Watching it.** Each worker's counters ([what they mean](WORKERS.md#stats)):

```sh
curl -H "Authorization: Bearer <API token>" http://127.0.0.1:8787/api/v1/stats | jq .workers
```

Disk use has no cap. Early runs of the older version measured 6 to 10 KB of database per stored torrent.

**Extra blocklist terms.** Names are checked against a built-in list of illegal content that
cannot be turned off. To add terms, mount a file read-only in `compose.override.yml` and point
to it. If the file is missing or malformed, the server does not start, on purpose. The same works for the worker's
compose file.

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
- Entry point `magnetar-server`, default command `serve`, port 8787. `compose.yml` puts a small init in front (`init: true`), which
  passes signals on and cleans up ended processes.
- "Healthy" means that `GET /health` answers and that the server reaches Postgres.
- Logs are plain text. `RUST_LOG` sets the level (default `info`).
- The first image (October 2026) was 151 MB unpacked and 40.5 MB compressed on amd64. The
  current one was not measured.
- The Dockerfile does not cross-compile: build on a machine of the same architecture.

## Crawl workers

A crawl worker is a second machine, usually on another internet line, that takes a share of the
seed checks and can run the DHT crawler. It needs no database.
[WORKERS.md](WORKERS.md) has the details; this is the short version for Docker.

A new worker only makes seed checks. It crawls the DHT once you set `MAGNETAR_LINE`. The load of the seed checks is
**UNVERIFIED**: they were off in every measured run. On a small or unknown router, also start with `MAGNETAR_LIVENESS_DHT=false`
([cautious start](WORKERS.md#cautious-start)).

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
   git clone --branch v0.4.0 https://github.com/awake-devel/magnetar
   cd magnetar
   ```

4. Create `docker/worker.env`:

   ```sh
   MAGNETAR_VERSION=0.4.0
   MAGNETAR_WORKER_SERVER=https://<server address, with its port>
   MAGNETAR_WORKER_TOKEN=<the token, without the name>
   ```

5. Start it. Pass both options in every command, also for `logs` and `stop`:

   ```sh
   chmod 600 docker/worker.env
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env up -d
   docker compose -f docker/compose.worker.yml --env-file docker/worker.env ps
   ```

   "Healthy" means that the server accepted a heartbeat in the last 3 minutes.
6. To crawl the DHT as well, wait at least a day without trouble. Then follow stage 2 of the
   [cautious start](WORKERS.md#cautious-start): `MAGNETAR_LINE=home`.
7. To update it later, follow [WORKERS.md](WORKERS.md#updating-a-worker).

The worker publishes UDP ports 6891 to 6894 and nothing else. In `polite` mode it does not listen on them.
