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
on that database, so take a dump before every update.

> **On a home internet line**, read "Network load" in the [README](../README.md#network-load)
> first. A default server contacts more addresses than a consumer router may take. Set
> `MAGNETAR_DOWNLOADS=false`, `MAGNETAR_LIVENESS_DHT=false` and `MAGNETAR_LIVENESS_DHT_QPS=1` (it
> paces the tracker contacts of the seed checks), and leave `MAGNETAR_DHT` at `off`.

## Which one for which device

| Device | Use | Notes |
|---|---|---|
| Linux PC or home server (x86_64 or arm64) | Docker Compose, or the binary if you already run Postgres | any distribution |
| Synology NAS, x86_64 models | Docker Compose through **Container Manager** (DSM 7.2+) | **UNVERIFIED** on a real DSM. ARM models are not a target; 32-bit ARM has no image |
| Raspberry Pi 4 or 5 | Docker Compose, or the `aarch64` binary | needs a 64-bit system (`uname -m` prints `aarch64`) and an SSD for Postgres. The full server is **UNVERIFIED** on a Pi; the binary has run as a crawl worker on a Pi 3B (v0.3.1) |
| VPS | Docker Compose | never publish port 8787 on the public interface without HTTPS |
| Mac or Windows | Docker Desktop, Docker Compose | **UNVERIFIED**. Works only while the machine is awake |

A phone cannot be the server. The old Termux setup was removed, because Android stops programs
that run for a long time in the background.

## Quick start with Docker Compose

1. Get the files and create the settings file:

   ```sh
   git clone --branch v0.3.2-redeploy1 https://github.com/awake-devel/magnetar
   cd magnetar
   cp .env.example .env && chmod 600 .env
   ```

2. Edit `.env`. Compose does not run commands in this file, so paste the values themselves:

   | Variable | Value |
   |---|---|
   | `POSTGRES_PASSWORD` | the output of `openssl rand -hex 24` |
   | `MAGNETAR_API_TOKEN` | the output of `openssl rand -hex 32` |
   | `MAGNETAR_VERSION` | `0.3.2-redeploy1` (the default, `latest`, is an older version) |
   | `MAGNETAR_DOWNLOADS`, `MAGNETAR_LIVENESS_DHT` | `false` on a home line |
   | `MAGNETAR_LIVENESS_DHT_QPS` | `1` on a home line |

3. Start it:

   ```sh
   docker compose pull        # if this is refused, run: docker compose build
   docker compose up -d
   curl -s http://127.0.0.1:8787/health
   ```

Without git, download the source archive of the tag, which holds the same files:

```sh
curl -fL https://github.com/awake-devel/magnetar/archive/refs/tags/v0.3.2-redeploy1.tar.gz | tar xz
cd magnetar-0.3.2-redeploy1
```

Then continue with `cp .env.example .env` above. Keep using this folder when you update: Compose
names the database volume after it ([Updating without git](DOCKER.md#updating-without-git)).

[DOCKER.md](DOCKER.md) covers storage, updates, backups, limits, the DHT crawler and workers. By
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

The app and the web UI only need plain HTTPS forwarding. Nostr clients that use `/relay` also
need WebSocket upgrades, and crawl workers send uploads of up to 32 MB.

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
