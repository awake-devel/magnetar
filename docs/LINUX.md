# Running the server on Linux without Docker

`magnetar-server` is one static binary, so the same file runs on any Linux distribution of its
architecture: Debian, Ubuntu, Arch, Fedora, Alpine, 64-bit Raspberry Pi OS. It needs a Postgres
database and nothing else: **version 18 or later**, the server refuses an older one. To run
everything in Docker instead, see [DOCKER.md](DOCKER.md).

| Architecture | Release file |
|---|---|
| x86_64 (PCs, VPS, Synology x86) | `magnetar-server-x86_64-linux` |
| aarch64 (Raspberry Pi 3/4/5 with a 64-bit OS, arm64 VPS) | `magnetar-server-aarch64-linux` |

32-bit ARM is not built. The aarch64 binary has run as a crawl worker on a Raspberry Pi 3B
(v0.3.1). Running the full server on aarch64 is **UNVERIFIED**.

## Install

With git:

```sh
git clone --branch v0.4.0 https://github.com/awake-devel/magnetar
cd magnetar
MAGNETAR_VERSION=v0.4.0 sh scripts/install-linux.sh
```

Without git, download the two scripts into one folder and run the installer there:

```sh
tag=v0.4.0
for f in install-linux.sh magnetar-ctl; do
  curl -fsSLO "https://raw.githubusercontent.com/awake-devel/magnetar/$tag/scripts/$f"
done
MAGNETAR_VERSION=$tag sh install-linux.sh
```

Keep `MAGNETAR_VERSION`: without it the installer asks GitHub for the latest release, and a
pre-release is never "latest". If a version of 2026 already runs here, do not install over it: read
[Changing over](#changing-over-from-a-version-of-2026).

Then:

1. Start the server: `magnetar-ctl up`. If the shell does not find it, `~/.local/bin` is not on
   your `PATH`.
2. Print the API token for the app and the web UI: `magnetar-ctl token`.
3. Open `http://127.0.0.1:8787/` on the same machine, or read
   [Reaching it from the phone](#reaching-it-from-the-phone).

The installer runs as your user, needs no root and installs nothing that starts by itself:

| Path | What |
|---|---|
| `~/.local/bin/magnetar-server` | the binary (`MAGNETAR_PREFIX` changes `~/.local`) |
| `~/.local/bin/magnetar-ctl` | start and stop script |
| `~/.local/share/magnetar/install-linux.sh` | a copy of the installer |
| `~/.config/magnetar/server.env` | settings, mode 600, with a random `MAGNETAR_API_TOKEN` |
| `~/.local/state/magnetar/` | log, pid file, search index, datasets, download session |
| `~/Downloads/magnetar` | server downloads (`MAGNETAR_DOWNLOAD_DIR`) |

You can run it again safely: it keeps the token, the database password and your edits, and only
adds missing settings. It needs `curl` or `wget`, but not bash (tested with Debian's dash and
Alpine's busybox).

### Where the binary comes from

| Setting | Effect |
|---|---|
| `MAGNETAR_VERSION=v0.4.0` | downloads that release and checks it against its `SHA256SUMS`. The value is saved in `server.env` |
| none | the latest full release, checked the same way |
| `MAGNETAR_BINARY=/path/to/magnetar-server` | installs that file |
| `MAGNETAR_REPO=owner/name` | uses a fork |

An installed binary is kept unless you add `--update`.

### Where the database comes from

| Case | What happens |
|---|---|
| You set `DATABASE_URL=postgres://user:pw@host:5432/db` | it is used and saved. The role must own the database, because the first migration creates the extension `pg_trgm` |
| Docker is installed and your user may use it | a `postgres:18` container named `magnetar-postgres` is created, with volume `magnetar-postgres-data`, on `127.0.0.1:54320`, with a random password |
| Neither | the installer prints the commands for a Postgres from your distribution and stops |

`MAGNETAR_DB=url`, `docker` or `manual` forces a case. `MAGNETAR_DB_CONTAINER`,
`MAGNETAR_DB_VOLUME`, `MAGNETAR_DB_PORT` and `MAGNETAR_PG_IMAGE` change the container. Docker
restarts the database container after a reboot; nothing restarts the server.

With a Postgres from your distribution, for example on Debian or Ubuntu:

```sh
sudo apt install postgresql        # check that it is version 18
sudo -u postgres createuser --pwprompt magnetar
sudo -u postgres createdb -O magnetar magnetar
DATABASE_URL='postgres://magnetar:<password>@127.0.0.1:5432/magnetar' \
  MAGNETAR_VERSION=v0.4.0 sh scripts/install-linux.sh
```

A Unix socket works too, when your login name is `magnetar`:
`DATABASE_URL='postgres:///magnetar?host=/run/postgresql&user=magnetar'`.

## Run it

```
magnetar-ctl up        # start the DB container (if used), migrate, start, wait for /health
magnetar-ctl status    # pid, health, DB container, tailscale serve, binary version
magnetar-ctl logs -f
magnetar-ctl token     # the API token
magnetar-ctl restart   # after editing server.env
magnetar-ctl down      # stop the server (up to 25 s); the database keeps running
magnetar-ctl stop-all  # also stop the DB container and remove the tailscale serve entry
magnetar-ctl run       # foreground, for a supervisor or a terminal
```

The server keeps running when you close the terminal, but not after a reboot: run
`magnetar-ctl up` again, or use an example from
[Starting at boot](#starting-at-boot-optional-examples-only).

The state directory is private to your user (mode 700). Keep it so: with `RUST_LOG=debug` the
log contains full request addresses.

## Update

These steps are for updates between versions with the new database (0.4.0 and later). From a version of 2026, read
[the next section](#changing-over-from-a-version-of-2026).

A new version may migrate the database when it starts, and **a migration has no way back**: the
older binary then refuses to start. Dump first.

1. Dump the database and copy the file somewhere safe:

   ```sh
   docker exec magnetar-postgres pg_dump -U magnetar -Fc magnetar > before.dump   # DB container
   pg_dump -Fc "<your DATABASE_URL>" > before.dump                                # your own Postgres
   ```

2. Get the new version and install it from the checkout:

   ```sh
   git fetch --tags && git checkout <new tag>
   MAGNETAR_VERSION=<new tag> sh scripts/install-linux.sh --update
   magnetar-ctl restart
   ```

   Without git, download the two scripts of the new tag as in [Install](#install), and add
   `--update` to the last command.

**To go back to the old version**, restore the dump into an empty database. This deletes the
current one:

1. Stop the server: `magnetar-ctl down`.
2. Restore. With the database container:

   ```sh
   docker exec magnetar-postgres dropdb -U magnetar --if-exists --force magnetar
   docker exec magnetar-postgres createdb -U magnetar magnetar
   docker exec -i magnetar-postgres pg_restore -U magnetar -d magnetar < before.dump
   ```

   With your own Postgres:

   ```sh
   sudo -u postgres dropdb magnetar
   sudo -u postgres createdb -O magnetar magnetar
   pg_restore -d "<your DATABASE_URL>" before.dump
   ```

3. Install the old version and start it:

   ```sh
   git checkout <old tag>
   MAGNETAR_VERSION=<old tag> sh scripts/install-linux.sh --update
   magnetar-ctl up
   ```

**Do not rely on `magnetar-ctl update`.** It also tries to download `magnetar-ctl` and the
installer from the release, and the release scripts of this project do not attach those two
files. It then stops with an error after replacing the binary and before restarting the server.

## Changing over from a version of 2026

**A database of 2026 is not upgraded.** You create a new, empty one and copy the torrents over, once. What is copied, how
long it takes and what the exit statuses mean is the same as with Docker: read
[DOCKER.md](DOCKER.md#changing-over-from-a-version-of-2026) first. Started on the old database, the new version changes nothing
and exits with status 2. `magnetar-ctl up` then stops at once, with the same status, and prints the reason. (After any other
failure it tries again for about half a minute, because Postgres may still be starting.)

The installer does not make the new database for you. The simplest place is a second database in the Postgres you
already have, if it is version 18. **UNVERIFIED:** these commands have not been run on a real installation.

**Your own Postgres is older than 18?** The new version refuses it. Install Postgres 18 beside it, on another port or in a
`postgres:18` container, and create `magnetar2` there in step 3. In step 4, `DATABASE_URL` then points to the new Postgres and
`MAGNETAR_IMPORT_FROM` to the old one. **UNVERIFIED** too.

1. Dump the old database (step 1 of [Update](#update)) and keep the file. It must have been used by v0.3.2-redeploy1; if yours
   is older, start that version once first.
2. Stop the server, `magnetar-ctl down`, and every crawl worker. Keep a copy of `server.env`.
3. Create the new database. With the database container:

   ```sh
   docker exec magnetar-postgres createdb -U magnetar magnetar2
   ```

   With your own Postgres: `sudo -u postgres createdb -O magnetar magnetar2`.
4. In `server.env`, change the end of `DATABASE_URL` from `/magnetar` to `/magnetar2`, and add the old address for the copy:

   ```sh
   MAGNETAR_IMPORT_FROM='postgres://magnetar:<password>@127.0.0.1:54320/magnetar'
   ```

   Also remove `MAGNETAR_SEARCH_INDEX`, `MAGNETAR_DHT` with the other settings of the old crawler, and
   `MAGNETAR_LIVENESS_DHT_QPS='1'`, which the old guide told you to add: it slows the seed checks to one new tracker contact a second.
   The default is 20, and `MAGNETAR_NET_DESTS` now limits the addresses.

5. Install the new version, but do not start it yet:

   ```sh
   git fetch --tags && git checkout v0.4.0
   MAGNETAR_VERSION=v0.4.0 sh scripts/install-linux.sh --update
   ```

6. Create the tables and copy, with the settings of `server.env`:

   ```sh
   (set -a; . ~/.config/magnetar/server.env; magnetar-server migrate && magnetar-server import); echo $?
   ```

   `0`: go on. `1`: run it again. `2`: refused, the message says why. `3`: read the report first,
   `~/.local/state/magnetar/import-report.json`.
7. Remove `MAGNETAR_IMPORT_FROM` from `server.env`: it holds a password, and the server would start with it. Then start the
   server: `magnetar-ctl up`.
8. Update the workers ([WORKERS.md](WORKERS.md#updating-a-worker)).

**Started too early?** If the new server ran before the copy, `import` says that the new database holds torrents. Yours are still in
the old one. Stop the server (`magnetar-ctl down`), delete only the new database, with the container
`docker exec magnetar-postgres dropdb -U magnetar magnetar2`, else `sudo -u postgres dropdb magnetar2`, and go on at step 3. **UNVERIFIED** too.

Links to title pages and saved searches with `media:<number>` no longer find anything, because titles get new numbers;
`imdb:tt...` keeps working.

**Going back**: `magnetar-ctl down`, put back the old `server.env`, install the old version with `--update`, and start it. The old
database and its search index (`~/.local/state/magnetar/search-index`; the new one is `search-index-v2`) are untouched.

Nothing deletes the old database. From now on, the backup and restore commands of [Update](#update) need the name
`magnetar2`. **Do not run `docker volume rm` or [Uninstall](#uninstall) to get rid of the old one**: both databases are in the same volume.

## Load on a home router

A torrent crawler contacts thousands of different addresses, and a consumer router keeps an
entry for each one. When its tables are full, the whole home network goes down. This has been
measured: see "Network load" in the [README](../README.md#network-load).

The defaults are chosen for such a line. The server never crawls the DHT, contacts at most 1,024 different addresses in 5 minutes
(`MAGNETAR_NET_DESTS`), and leaves DHT lookups of the seed checks to crawl workers (`MAGNETAR_LIVENESS_DHT`, off).
How that holds on a small router over many days is **UNVERIFIED**.

- Leave `MAGNETAR_DOWNLOADS` off, its default. The download engine runs its own DHT node, which Magnetar
  does not slow down.
- If you turn `MAGNETAR_LIVENESS_DHT` on, seed checks send up to 20 DHT queries/s.

A crawl worker (`magnetar-server worker`, [WORKERS.md](WORKERS.md)) makes seed checks only, until you set `MAGNETAR_LINE`.
Behind a home router, use `home`.

## Reaching it from the phone

The server listens on `127.0.0.1:8787` by default (`MAGNETAR_BIND`), so only this host can reach
it. The Android app needs an address it can reach.

**Tailscale (recommended).** You need [Tailscale](https://tailscale.com) on the host and the
phone, with MagicDNS and HTTPS certificates enabled for the tailnet.

1. Once, let your user manage Tailscale: `sudo tailscale set --operator=$USER`.
2. In `server.env`, set:

   ```sh
   MAGNETAR_TAILSCALE_SERVE='1'
   MAGNETAR_TAILSCALE_HTTPS_PORT='8443'   # default 443
   ```

3. Run `magnetar-ctl up`. It publishes the server and prints the address, for example
   `https://myhost.tailnet-name.ts.net:8443`. Put it in the app with the token.

If that port already serves something else at `/`, `up` leaves it alone and says so. `stop-all`
removes only Magnetar's own entry.

**LAN only.** Set `MAGNETAR_BIND='0.0.0.0:8787'` and use `http://<host-ip>:8787` in the app. The
token travels in clear, so do this only on a network you trust, and block the port from the
internet. The web UI cannot sign in this way: its session cookie needs HTTPS, except on the host
itself.

**Your own reverse proxy.** Keep the default bind and forward HTTPS to `127.0.0.1:8787`. Examples
are in [DEPLOY.md](DEPLOY.md#reverse-proxy-with-tls).

## Configuration

Everything is in `server.env`. Put values in single quotes, because `sh` reads the file, and run
`magnetar-ctl restart` after a change. The full list is in [CONFIG.md](CONFIG.md). Often used:

| Variable | Use |
|---|---|
| `MAGNETAR_CRAWL_INTERVAL_SECS` | pause between Nostr crawls: `900` by default, `0` = continuous |
| `MAGNETAR_ROOT_NPUB` | your npub, the root of the web of trust |
| `MAGNETAR_NTFY_URL`, `MAGNETAR_NTFY_TOPIC` | notifications for saved searches |
| `MAGNETAR_NIP66` | `false` to skip the discovery of new relays through monitors |
| `MAGNETAR_WEB_UI` | `false` to turn the web UI off |

### A second instance on one machine

A second Unix user is the simplest way. With the same user, the second instance needs its own
values for all of these:

| When | Variables |
|---|---|
| For the installer and every `magnetar-ctl` call | `XDG_CONFIG_HOME` (or `MAGNETAR_ENV_FILE`) and `XDG_STATE_HOME` |
| At install time | `MAGNETAR_DB_CONTAINER`, `MAGNETAR_DB_VOLUME`, `MAGNETAR_DB_PORT`, `MAGNETAR_BIND`, `MAGNETAR_DOWNLOAD_DIR` |
| In its `server.env` | `MAGNETAR_TAILSCALE_HTTPS_PORT`, if both use Tailscale |

`MAGNETAR_STATE_DIR` is not enough: it only moves the log and the pid file. The installer refuses
to reuse an existing database container with a new `server.env`, because it does not know the
password. Pass it as `MAGNETAR_DB_PASSWORD` if that is what you want.

## Starting at boot (optional, examples only)

The scripts install none of this. Adapt one if you want autostart.

**cron**, as your user (`crontab -e`):

```
@reboot sleep 30 && $HOME/.local/bin/magnetar-ctl up >>$HOME/.local/state/magnetar/boot.log 2>&1
```

**systemd user unit**, in `~/.config/systemd/user/magnetar.service`. Then run
`systemctl --user enable --now magnetar` and `loginctl enable-linger $USER`:

```ini
[Unit]
Description=Magnetar server

[Service]
ExecStart=%h/.local/bin/magnetar-ctl run
Restart=on-failure
RestartSec=10

[Install]
WantedBy=default.target
```

**OpenRC** (Alpine), in `/etc/init.d/magnetar`, as root, for user `alice`:

```sh
#!/sbin/openrc-run
command=/home/alice/.local/bin/magnetar-ctl
command_args=run
command_user=alice
command_background=true
pidfile=/run/magnetar.pid
output_log=/home/alice/.local/state/magnetar/server.log
error_log=/home/alice/.local/state/magnetar/server.log
depend() { need net; after docker postgresql; }
```

**Synology DSM** (**UNVERIFIED**): Control Panel > Task Scheduler > Create > Triggered Task >
Boot-up, with your account as the user and the command
`/var/services/homes/<you>/.local/bin/magnetar-ctl up`. Docker is usually simpler on a Synology
([DOCKER.md](DOCKER.md)).

## Build the binary yourself

```sh
scripts/build-linux.sh x86_64     # on an x86_64 host
scripts/build-linux.sh aarch64    # on an arm64 host
MAGNETAR_BINARY=dist/magnetar-server-x86_64-linux sh scripts/install-linux.sh
```

The result is `dist/magnetar-server-<arch>-linux`. The script checks that it is static and runs
it once. It does not cross-compile: the host must have the target architecture.

| Mode | When | Needs |
|---|---|---|
| `--docker` | the default when Docker works | only Docker. Builds inside `rust:1.99-alpine` |
| `--native` | the default otherwise | rustup and a musl C compiler. Debian and Ubuntu: `apt install musl-tools`. Alpine: `apk add rustup musl-dev gcc && rustup-init` (Alpine's own `rust` package lacks the target) |

CI builds the release binaries with `--native` on Ubuntu, for both architectures. **UNVERIFIED:**
`--native` on Alpine, and any build on a Raspberry Pi, where a full build is slow and needs a lot
of memory.

## Uninstall

The third command deletes the database, also an old one kept beside it. The last one deletes your settings and the token.

```sh
magnetar-ctl stop-all
rm -rf ~/.local/bin/magnetar-server ~/.local/bin/magnetar-ctl ~/.local/share/magnetar
docker rm magnetar-postgres && docker volume rm magnetar-postgres-data
rm -rf ~/.config/magnetar ~/.local/state/magnetar ~/.cache/magnetar
```

Downloaded files stay in `~/Downloads/magnetar`.
