# Deploying the Magnetar server

The server is `magnetar-server` plus a Postgres 18 database. It crawls Nostr relays, keeps the
index and answers the Android app and the web UI. Both need it: neither can crawl or search on
its own. Put the server on a machine that stays on.

There are two ways to run it. Both are configured with environment variables in a file, and
neither installs systemd units, timers or udev rules.

| | Docker Compose (recommended) | Native Linux binary |
|---|---|---|
| What you get | the server and `postgres:18` as two containers | one static binary; Postgres 18 is yours or a container |
| Architectures | `linux/amd64`, `linux/arm64` | x86_64, aarch64 |
| After a reboot | Docker restarts it | you start it, or add your own autostart |
| Guide | [DOCKER.md](DOCKER.md) | [LINUX.md](LINUX.md) |

The server applies database migrations when it starts. An older version then refuses to start
on that database, so take a dump before every update. A database of 2026 is not migrated: its torrents are copied into a
new one ([DOCKER.md](DOCKER.md#changing-over-from-a-version-of-2026)).

> **On a home internet line**, the defaults are the careful ones: no DHT, no download engine, at most 1,024 different
> addresses in 5 minutes. Before you turn on downloads or start a crawl worker, read "Network load" in the
> [README](../README.md#network-load).

## Which one for which device

| Device | Use | Notes |
|---|---|---|
| Linux PC or home server (x86_64 or arm64) | Docker Compose, or the binary if you already run Postgres | any distribution |
| Synology NAS, x86_64 models | Docker Compose through **Container Manager** (DSM 7.2+) | **UNVERIFIED** on a real DSM. ARM models are not a target; 32-bit ARM has no image |
| Raspberry Pi 4 or 5 | Docker Compose, or the `aarch64` binary | needs a 64-bit system (`uname -m` prints `aarch64`) and an SSD for Postgres. The full server is **UNVERIFIED** on a Pi; the binary has run as a crawl worker on a Pi 3B (v0.3.1) |
| VPS | Docker Compose | never publish port 8787 on the public interface: put Tailscale or a [reverse proxy](#reverse-proxy-with-tls) in front |
| Mac or Windows | Docker Desktop, Docker Compose | **UNVERIFIED**. Works only while the machine is awake |

A phone cannot be the server. The old Termux setup was removed, because Android stops programs
that run for a long time in the background.

## Quick start with Docker Compose

1. Get the files and create the settings file:

   ```sh
   git clone --branch v0.4.0 https://github.com/awake-devel/magnetar
   cd magnetar
   cp .env.example .env && chmod 600 .env
   ```

2. Edit `.env`. Compose does not run commands in this file, so paste the values themselves:

   | Variable | Value |
   |---|---|
   | `POSTGRES_PASSWORD` | the output of `openssl rand -hex 24` |
   | `MAGNETAR_API_TOKEN` | the output of `openssl rand -hex 32` |
   | `MAGNETAR_VERSION` | `0.4.0`, so that an update happens when you decide it |
   | `POSTGRES_SHARED_BUFFERS` | only with less than 8 GB of memory: about a quarter of it, such as `1GB` for 4 GB (default `2GB`) |

3. Start it:

   ```sh
   docker compose pull        # if this is refused, run: docker compose build
   docker compose up -d
   curl -s http://127.0.0.1:8787/health
   ```

Without git, download the source archive of the tag, which holds the same files:

```sh
curl -fL https://github.com/awake-devel/magnetar/archive/refs/tags/v0.4.0.tar.gz | tar xz
cd magnetar-0.4.0
```

Then continue with `cp .env.example .env` above. Keep using this folder when you update: Compose
names the database volume after it ([Updating without git](DOCKER.md#updating-without-git)).

[DOCKER.md](DOCKER.md) covers storage, updates, backups, limits and workers. By
default the API is published on `127.0.0.1:8787` only.

## Native binary

[LINUX.md](LINUX.md) has an installer that downloads the binary of a release, checks its
SHA-256 sum, writes the settings file and can start Postgres in a container. It installs nothing
that starts at boot; the page has examples for that.

## Reaching the server from the phone

Keep the server on loopback and put something with HTTPS in front of it. Every API request
except `GET /health` needs the token, and the token must not cross a network in clear.

### Tailscale (recommended)

1. Install Tailscale on the server (on Synology: Package Center) and on the phone.
2. In the Tailscale admin console, on the DNS page, enable MagicDNS and HTTPS certificates.
3. On the server, see which HTTPS ports are in use. `tailscale serve` on a used port replaces
   what was there:

   ```sh
   tailscale serve status
   ```

4. Publish Magnetar on a free port:

   ```sh
   tailscale serve --bg --https=8443 http://127.0.0.1:8787
   ```

   On Linux, run it with `sudo`, or run `sudo tailscale set --operator=$USER` once.

The server URL is then `https://<machine>.<tailnet>.ts.net:8443`. Nothing is exposed outside the
tailnet. Tailscale is optional: Magnetar does not depend on it.

### Reverse proxy with TLS

**Never open the server's own port to the internet, not even behind a TLS tunnel that only forwards bytes.** The server limits neither the
time a client takes to send its headers nor the number of connections, so anyone could tie it up. The proxy has to
limit both, refuse request headers over 16 KB, and slow down clients that keep failing to sign in (the server does so
only for wrong tokens in total, not per client, D203).

The app and the web UI only need plain HTTPS forwarding. Nostr clients that use `/relay` also
need WebSocket upgrades, and crawl workers send uploads of up to 32 MB.

> **The two short blocks below are for a tailnet or a LAN.** They contain none of the limits just named. Do not use them on the
> internet as they are.

Caddy handles certificates and WebSockets by itself:

```
magnetar.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

nginx needs a few lines, inside your HTTPS `server` block:

```nginx
location / {
    proxy_pass http://127.0.0.1:8787;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_read_timeout 300s;
    client_max_body_size 32m;
}
```

**On the internet**, add the limits. For nginx, these are values to start from, **UNVERIFIED**:

```nginx
# outside every server block (the http level):
limit_conn_zone $binary_remote_addr zone=magnetar_conn:10m;
limit_req_zone $binary_remote_addr zone=magnetar_login:10m rate=10r/m;

# inside your HTTPS server block, beside the location above:
client_header_timeout 10s;             # slow headers
large_client_header_buffers 2 8k;      # about 16 KB of headers
limit_conn magnetar_conn 50;           # connections per client address

location = /api/v1/web/login {         # sign-in attempts
    limit_req zone=magnetar_login burst=5 nodelay;
    proxy_pass http://127.0.0.1:8787;
}
```

For Caddy, the first two are global options, in `servers`: `timeouts { read_header 10s }` and `max_header_size 16KB`. Standard
Caddy limits neither connections nor requests per client: that needs a plugin, or a firewall in front (**UNVERIFIED**).

On Synology, Control Panel > Login Portal > Advanced > Reverse Proxy does the same. Add the
**WebSocket** custom header to the rule.

### Plain HTTP on a trusted LAN

Possible, not recommended. Publish the port on the LAN address (`MAGNETAR_PUBLISH` for Docker,
`MAGNETAR_BIND` for the binary), for example `192.168.1.20:8787`, and use
`http://192.168.1.20:8787` in the app.

- The app accepts it and shows a warning: anyone on that network can read the token.
- The web UI cannot sign in this way: its session cookie needs HTTPS, except on the server
  itself.
- `http://` to a `*.ts.net` name gives no warning, because Tailscale already encrypts it. A
  `100.x.y.z` address does: it is only encrypted while Tailscale is connected on the phone.

## App setup

1. Install `magnetar-<tag>.apk` from the release. Android asks you to allow installs from your
   browser or file manager. The app needs Android 8.0 or newer.
2. In **Settings**, set **Server URL** to the address from the section above. The app needs a
   server; without one it has nothing to show.
3. Set **API token** to the server's `MAGNETAR_API_TOKEN`.
4. Tap **Test connection**, then **Save**.
5. Optional: set **Trust root** to your own Nostr public key (`npub1...`). Publishers are then
   rated starting from the accounts you follow.

**Stats > Status** shows the state of the server. The web UI needs no setup: open the server URL
in a browser and sign in with the same token.
