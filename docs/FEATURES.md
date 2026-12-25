# Features and their status

What Magnetar does in `v0.3.2-redeploy1`, how far each part has been checked, and where to read
more. For an introduction, start with the [README](../README.md).

How to read a status:

- **Tested** means automated tests, on a computer. It does not mean "works on your device".
- **Measured** means it also ran on the real network or on a copy of a real index, on one or two
  machines.
- **UNVERIFIED** means nobody has checked it on real hardware or on the real network.
- The rebuilt Android app passed a scripted test on an emulator (Android API 37) in October 2026:
  search, filters, detail, title page, saved searches, Stats and Settings. Later app features have
  unit tests only. On a real phone, the whole app is **UNVERIFIED**.

Marks such as D109 refer to the decision table in [ARCHITECTURE.md](../ARCHITECTURE.md).

## Finding torrents

- **Nostr crawl.** Reads torrent events (NIP-35, kind 2003) and their comments (kinds 2004 and 1111)
  from relays, and remembers where it stopped on each relay. It accepts the odd formats that bridges
  from other sites produce. Status: tested, with 112 recorded real events (52 torrents, 60
  comments). Document: [ARCHITECTURE.md](../ARCHITECTURE.md).
- **Signature checks.** The id and signature of every event are checked before it is stored. Status:
  tested. Document: [ARCHITECTURE.md](../ARCHITECTURE.md).
- **Relay discovery.** Starts from a built-in list, then follows the relay lists of publishers,
  hints in events, and NIP-66 monitors. Status: tested. Document: [CONFIG.md](CONFIG.md).
- **DHT crawler.** Collects torrent hashes from the BitTorrent DHT, then fetches each torrent's name
  and file list from its peers. A blocklist screens every torrent before it is stored. It has a
  shared query rate and slows down when the router struggles, but it can still overload a home
  router: read "Network load" in the [README](../README.md#network-load). Status: measured; off by
  default on the server. Document: [DHT.md](DHT.md).
- **Crawl workers.** Other machines take a share of the seed checks and run their own DHT crawler.
  Each has its own token and an hourly limit on new torrents, and every torrent it adds is traced to
  it. Status: measured on an x86_64 machine and a Raspberry Pi 3B. Document:
  [WORKERS.md](WORKERS.md).
- **Seed checks.** Asks trackers, then the DHT, whether a torrent still has seeders. Checks are
  repeated by age, and torrents people open come first. The history of seeders is kept. Status:
  tested; measured at about 29,000 torrents per hour on one home line, before DHT lookups shared the
  20 queries/s limit they have now. Document: [LIVENESS.md](LIVENESS.md).
- **Trust score.** Scores each Nostr publisher from 0 to 100, from who you follow, public mutes and
  reports, and explains the score. Proof of work adds at most 25. Status: tested. Document:
  [ARCHITECTURE.md](../ARCHITECTURE.md).
- **IMDb and anime matching.** Links torrents to films, series and episodes, with years and ratings,
  from datasets the server downloads. Status: tested, and accuracy measured. The queue that finds
  new torrents to match (D144) is tested; its speed-up on a real index is **UNVERIFIED**. Documents:
  [ENRICHMENT.md](ENRICHMENT.md), [ENRICHMENT-ANIME.md](ENRICHMENT-ANIME.md).
- **TMDB posters and overviews.** Needs your own TMDB token. Status: tested, with a fake TMDB
  server. Document: [ENRICHMENT-TMDB.md](ENRICHMENT-TMDB.md).

## Search and filters

- **Full-text search.** An index next to the server answers searches; Postgres answers while the
  index is being built. Status: tested; measured on 3.2 million torrents (half of the queries under
  27 ms). Document: [SEARCH.md](SEARCH.md).
- **Basic filters and sorting.** Category, size, date, seeders, hide dead, trust. Sort by relevance,
  date, size, seeders or rating. Status: tested. Document: [FILTERS.md](FILTERS.md).
- **Release filters.** Read from the release name: audio and subtitle languages (including French
  tags such as VFF, VFQ, MULTi and VOSTFR), resolution, source, codec, HDR and audio format. Genre,
  rating and year come from the matched title. Every choice shows a live count. Status: tested; 97.5
  % of languages and 93.1 % of complete results were right in a check by hand of 320 names. In the
  app, **UNVERIFIED** on a real phone. Document: [FILTERS.md](FILTERS.md).
- **Title page.** Every release of one film or series, grouped by episode, quality and language.
  Status: tested. In the app, **UNVERIFIED** on a real phone. Document: [FILTERS.md](FILTERS.md).
- **Filter menus.** Every filter group is one menu with live counts, in the web UI and the app.
  Status: tested; the web UI was also checked in headless Chromium. In the app, **UNVERIFIED** on a
  device. Documents: [WEB.md](WEB.md), [APP.md](APP.md).
- **Saved searches.** The server sends alerts through ntfy, or the app checks once an hour. Status:
  tested, with a fake ntfy server only. Documents: [CONFIG.md](CONFIG.md), [APP.md](APP.md).

## Header probes

Off by default, and only on crawl workers. **Probes download parts of files.** Read "Legal" in the
[README](../README.md#legal) before you turn them on.

- **Probes.** Read a few blocks of each main file to learn its real type, console game ids, and
  video and audio quality. When pieces are small, the blocks are checked against the torrent's
  hashes. Status: tested with fake peers. On real swarms, how often peers answer and what a probe
  costs the line are **UNVERIFIED**. Document: [PROBES.md](PROBES.md).
- **More peers per probe (D141 to D143).** A probe tries every known peer, several at once, keeps
  partial pieces, and learns new peers from the ones it reaches (it never sends any). Before the
  last two changes, 27.6 % of 688 probes on one worker ended with nothing. After the first of them,
  28.5 % of 657 did on another worker. Status: tested with fake peers; the gain on real swarms and
  the extra load on the line are **UNVERIFIED**. Document: [PROBES.md](PROBES.md).
- **"Detected" card.** Shows what a probe read in each file: container, video and audio tracks,
  languages, subtitles, warnings. Hidden when a torrent has no probe. Status: formatting tested; in
  the app, **UNVERIFIED** on a device or emulator. Document: [APP.md](APP.md).
- **Probe filters.** Search by the languages, picture size, codec, HDR and audio format found in the
  files. Only probed torrents can match. Status: tested, and timed on 1.8 million synthetic
  torrents; in the app, **UNVERIFIED** on a device. Document: [FILTERS.md](FILTERS.md).
- **Track kinds.** Tells what a track is for: SDH, forced, commentary, audio description, dub and
  others. Status: tested on hand-built files and local ffmpeg output. **UNVERIFIED**: track names
  that are neither English nor French, how often real releases set the flags or signal captions,
  real swarms, and the app on a device. Document: [PROBES.md](PROBES.md).
- **Track corrections.** You can correct a track's language, kind or name, or add a missing track.
  Corrections are kept apart from what was detected, survive a new probe, and can be undone. Status:
  tested; in the app, **UNVERIFIED** on a device. That track numbers match VLC's in every container
  is **UNVERIFIED**. Document: [PROBES.md](PROBES.md).
- **File kinds.** Search and count torrents by what their probed files really are. Status: tested;
  the web UI was also checked in headless Chromium. In the app, **UNVERIFIED** on a device.
  Document: [FILTERS.md](FILTERS.md).

## Statistics

- **Charts.** What the index holds, by language, quality, category, genre, year and more. Tap a
  value to filter the other charts. Status: tested; the breakdowns took 21 ms or less (median) on a
  copy of a real index with 501,522 torrents. In the app, **UNVERIFIED** on a real phone. Document:
  [STATS.md](STATS.md).
- **Activity and health.** Torrents per day, crawl events, seed checks, database size, and the
  backlog of seed checks. Status: tested; in the app, **UNVERIFIED** on a real phone. Document:
  [STATS.md](STATS.md).
- **Graphs.** Web of trust, relays and publishers, releases of a title, sources of a swarm. Status:
  tested; in the app, **UNVERIFIED** on a real phone. Document: [STATS.md](STATS.md).
- **Crawl map.** Shows which countries and networks discoveries come from. It counts by country and
  network, and the map data holds no IP address. Status: tested. Document:
  [CRAWLMAP.md](CRAWLMAP.md).

## Clients

- **Web UI.** Search, detail, title pages, saved searches, Stats and Settings in a browser, on by
  default. It can be installed as an app and keeps recent pages for offline use. The browser holds a
  session cookie, never the API token. Status: tested, also in headless Chromium. **UNVERIFIED**:
  installing and using it on Windows and macOS, Safari and iOS, and real phones. Document:
  [WEB.md](WEB.md).
- **Android app.** The same screens on a phone, with a small cache of recent pages. It opens or
  copies a magnet link for your own torrent app, and talks only to your server. Status: see the top
  of this page. Document: [APP.md](APP.md).
- **HTTP API.** Everything the clients use. Status: tested. Document: [API.md](API.md).
- **Nostr endpoint.** The server's `/relay` address speaks the Nostr relay protocol and NIP-77 sync,
  with the API token. Status: tested, also with the nostr-sdk library. Document:
  [ARCHITECTURE.md](../ARCHITECTURE.md).
- **Downloads on the server.** The API can start downloads with the librqbit engine; no client has a
  screen for it. The engine is on by default and runs its own DHT node, which Magnetar does not slow
  down: turn it off (`MAGNETAR_DOWNLOADS=false`) behind a fragile router. Status: tested on x86_64.
  Document: [CONFIG.md](CONFIG.md).

## Deployment

- **Docker Compose.** The server and Postgres 18, as an image for amd64 and arm64. Status: see
  [DOCKER.md](DOCKER.md) for what was checked. The arm64 image is **UNVERIFIED** on a device.
- **Linux binaries.** Static binaries for x86_64 and aarch64 with every release. Status: the aarch64
  one has run as a crawl worker on a Raspberry Pi 3B (v0.3.1); the full server on arm64 is
  **UNVERIFIED**. Document: [LINUX.md](LINUX.md).
- **Postgres write settings.** `compose.yml` gives Postgres a larger write-ahead log and more
  memory, against long stalls on slow disks (D145). Status: in use on one server; that they remove
  the stalls is **UNVERIFIED**. Document: [DOCKER.md](DOCKER.md).
- **Backups.** `scripts/backup.sh` dumps the database to a folder or to another machine. Status:
  measured on one 9.5 GB database. Document: [DOCKER.md](DOCKER.md).

## What the server does not trust

- Data from peers, trackers and relays has size limits.
- Seed checks, the DHT crawler, probes and newly found relays never contact private addresses.
  Relays you configure yourself may be local. The download engine follows this rule only in part:
  [LIMITATIONS.md](LIMITATIONS.md) says where it does not.
- A worker can only send results for work the server gave it. The server checks each torrent's hash
  and applies its own blocklist again. A stolen worker token can still add made-up torrents, up to
  the hourly limit ([WORKERS.md](WORKERS.md)).

The app of v0.1.0 also crawled, searched and downloaded on the phone itself; the rebuilt app does
none of that.
