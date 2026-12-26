# Building and running from source

This page is for people who change the code or make a release. To run a server, read
[DEPLOY.md](DEPLOY.md) instead.

## Toolchain

| Part | Needs |
|---|---|
| Server and workers | Rust 1.94 or newer. CI and the Docker image use 1.99.0 |
| Android app | JDK 17 or newer (27 was tested) and the Android SDK with `compileSdk` 37. Gradle 9.8.2 comes with the wrapper |
| Web UI checks | deno 2 (optional: without it `scripts/test.sh` skips them) |
| Database and tests | Postgres 18 or later, your own or in Docker. The server refuses an older one |

- The app is plain Kotlin: no Rust Android targets, cargo-ndk or NDK.
- You do not need OpenSSL. TLS is rustls with ring; the download library also builds `aws-lc-rs`,
  which needs a C compiler.
- The web UI has no build step of its own: its files are built into the server binary.

## Quick local run

1. Create a role and a database. The role must own the database: the first migration creates the
   extension `pg_trgm`.

   ```sh
   sudo -u postgres createuser --pwprompt magnetar
   sudo -u postgres createdb -O magnetar magnetar
   ```

2. Set the two required variables:

   ```sh
   export DATABASE_URL='postgres://magnetar:<password>@127.0.0.1:5432/magnetar'
   export MAGNETAR_API_TOKEN=$(openssl rand -hex 32)
   ```

3. Check the machine, then start the server:

   ```sh
   cargo run --release -p magnetar-server -- selftest
   cargo run --release -p magnetar-server -- serve
   ```

The server crawls real Nostr relays and trackers as soon as it starts. Its defaults keep the DHT and the download engine off
("Network load" in the [README](../README.md#network-load)). For a server with invented
data and no network traffic, use `scripts/webcheck.sh` ([WEB.md](WEB.md)).

## Scripts

| Script | What |
|---|---|
| `scripts/test.sh [--ignored] [--no-android]` | the check to pass before a change is done: format, clippy, the test of the backup script, web UI checks, all tests, Android build. It ends with `ALL GREEN`, or with `PARTIAL` and the names of what was skipped |
| `scripts/build-linux.sh <x86_64\|aarch64>` | static server binary `dist/magnetar-server-<arch>-linux`, on a host of that architecture ([LINUX.md](LINUX.md)) |
| `scripts/build-android.sh` | app unit tests, debug and release APKs. Creates a signing key in `android/keystore/` on the first run: keep it |
| `scripts/release.sh` | finishes a release that CI started (below) |
| `scripts/webcheck.sh <state-dir>` | local server with test data for web UI work |
| `scripts/backup.sh` | database dump ([DOCKER.md](DOCKER.md#backups)). `scripts/backup_test.sh` tests it, without a database |
| `docker compose build` | the server image from source ([DOCKER.md](DOCKER.md)) |

`scripts/test.sh` builds with 3 parallel jobs. Set `CARGO_BUILD_JOBS` higher when nothing else is
building.

## Tests and Postgres

Tests that need Postgres read `MAGNETAR_TEST_DATABASE_URL`.

- If it is unset, `scripts/test.sh` starts or creates a Docker container named `magnetar-pg`
  (`postgres:18` on `127.0.0.1:54329`) and sets it. Your user must be able to run `docker`.
- If you run `cargo test` yourself without it, the database tests print
  `SKIPPED (no MAGNETAR_TEST_DATABASE_URL)` and pass. They checked nothing then.
- Each test creates and drops its own schema, so one database is enough.
- A test that checks every setting of the server compares it with `compose.yml`, `docker/compose.worker.yml` and `.env.example`:
  a new setting goes into all of them (D208).
- Tests against real relays and trackers are ignored by default. `scripts/test.sh --ignored` runs
  them.

## Continuous integration (`.github/workflows/`)

| Workflow | When | What |
|---|---|---|
| `ci.yml` | push to `main`, pull requests | format, clippy, the test of the backup script, all tests against Postgres 18, the web UI's checks and tests with deno, the Android unit tests with a debug build, and an amd64 image build that is not published |
| `docker.yml` | push to `main`, tags `v*` | builds the image on amd64 and arm64 machines and publishes `ghcr.io/awake-devel/magnetar` |
| `release.yml` | tags `v*`, or by hand with a tag | checks that the tag matches the version in `Cargo.toml`, builds both Linux binaries, writes `SHA256SUMS` and attaches them to the release, creating a draft if there is none |

| Pushed | Image tags |
|---|---|
| tag `v1.2.3` | `1.2.3` and `latest` |
| tag `v1.2.3-rc1` | `1.2.3-rc1` only |
| `main` | `edge` |

CI does not build the release APK: the signing key stays with the maintainer.

## Making a release

1. Set `version` in `Cargo.toml` (`[workspace.package]`), add `docs/release-notes/<tag>.md`, and
   get both onto `main`. `--publish` refuses to run without that file, unless `--notes` names one.
2. `git tag v<version> && git push origin v<version>`. A suffix, as in `v0.2.0-rc1`, makes a
   pre-release. CI builds the image and the Linux binaries and creates the draft release.
3. Wait for the `release` workflow (`gh run list --workflow release.yml`) and check out the tag.
   Then run `scripts/release.sh` to see the plan, and `scripts/release.sh --publish` to build the
   APK, upload it and publish. Add `--suffix rc1` for a pre-release tag. It refuses to publish
   with uncommitted changes, from another commit than the pushed tag, or before CI attached both
   binaries. To build the APK it needs the release key in `android/keystore/`
   ([APP.md](APP.md), "Signing"); `--build` and `--publish` stop when it is not there.
4. Once per repository, after the first `docker.yml` run: GitHub creates the image package as
   private. Make it public (Packages > magnetar > Package settings > Change visibility), or
   `docker compose pull` fails with `denied` for everyone who is not logged in. The `merge` job of
   `docker.yml` warns while that is the case.

| Release file | Added by |
|---|---|
| `magnetar-server-x86_64-linux`, `magnetar-server-aarch64-linux` | CI |
| `magnetar-<tag>.apk` | `scripts/release.sh` |
| `compose.yml`, `.env.example`, `tailscale-serve.json` | `scripts/release.sh` |
| `SHA256SUMS` | both |

If there is no release APK, `scripts/release.sh` ships a debug one and prints a warning.
`install-linux.sh` and `magnetar-ctl` are not attached.

## Running the server

See [DEPLOY.md](DEPLOY.md), then [DOCKER.md](DOCKER.md) for Docker Compose or
[LINUX.md](LINUX.md) for the binary.
