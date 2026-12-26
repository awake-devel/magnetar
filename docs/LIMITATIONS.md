# Known limitations

What does not work, or works only partly, in version 0.4.0. The relay,
tracker and DHT observations are from live tests in October 2026; relays may have changed since.
Names in brackets are the research notes (docs/research/) and decisions (ARCHITECTURE.md) behind an
item. Items not yet checked on real hardware or a real network are marked **UNVERIFIED**.

## Network load

- **A DHT crawl can still take a network down.** Every router is different, and nobody can read its tables from here. A worker
  limits how many addresses it contacts and estimates the router entries that costs (`MAGNETAR_LINE`), but the
  estimate has not been compared with a router's own counter. [D161]
- **The line profiles were measured on two lines only.** `home`: 30 minutes on one home line. `shared`: 2 hours on one line with a
  server. Both in `polite` mode, without header probes, seed checks or UPnP. The `shared` run was paused 28 % of the time by a ceiling set by
  hand. `shared` also ran for 2 hours on the home line without a pause. Longer runs, a busy evening, a torrent client or the
  main server on the same line, `aggressive` and `direct` are **UNVERIFIED** (docs/WORKERS.md "What was measured").
- **The limits cover one process.** A worker does not know what the server, a second worker or a torrent client on the same line
  uses.
- **What strangers send cannot be limited.** With a forwarded or UPnP-mapped port (`aggressive`), every node that asks costs the
  router an entry. A `polite` worker needs no open port.
- **The built-in brake is late.** It slows the crawler down when connections become slow or fail, so
  only once the router already suffers. [D109]
- **The connection-tracking ceiling counts every program** on the worker's machine. Beside busy services the default can pause
  the crawl for a good part of the time: set `MAGNETAR_CONNTRACK_CEILING` by hand. [D158]
- **The download engine is not limited.** librqbit runs its own DHT node. `MAGNETAR_DOWNLOADS` is therefore `false` by default;
  leave it off on a small router. [D162]
- **Without a worker, torrents that only the DHT knows are never checked**, because the server leaves the DHT to the workers
  (`MAGNETAR_LIVENESS_DHT` is `false` there). [D162, D177]

## Nostr data and relays

- **relay.damus.io paginates erratically.** `COUNT kinds:[2003]` reported 6,867, but `until`
  pagination returned 23 events in pages of 6, then 2, then 0, and the next connection got
  HTTP 503. The cause (rate limit or query budget) is unknown. The crawler treats damus as
  low-yield, and an empty page there does not mark history as finished. [nostr-nips.md §1.7,
  §2]
- **Pagination in general:** `until = min(created_at)` is inclusive and duplicates are
  removed. The crawler stops only on a page with zero *new* events, never on
  "page < limit". [D8]
- **relay.nostr.band is dead.** The handshake timed out on test day, and so did
  nostr.fmt.wiz.biz. They are not in the seed list. dtan still lists nostr.band as a default.
  [nostr-nips.md §2, wot-relays.md §10]
- **NIP-77 negentropy is disabled on the big relays.** damus, nos.lol, primal and nostr.mom
  answer `NOTICE ERROR: bad msg: negentropy disabled`. Crawling uses REQ pagination.
  Your own server offers negentropy on its `/relay` endpoint, for other Nostr clients; the app does
  not use it. [negentropy.md §6]
- **NIP-45 COUNT is not everywhere.** oxtr, snort and nostr.wine do not support it, so it is
  used only as a hint. [nostr-nips.md §4]
- **Bridge bots dominate the volume.** Most kind 2003 events are mirrors of Nyaa (one pubkey
  per uploader group), TPB (`i tpb:`, more than 15k events) and YGG/u2p (`i ygg:`, more than
  18k events). Their metadata quality is uneven: one Nyaa `file` tag holds a whole scraped
  HTML folder listing. Bridges (events with a `proxy` tag) are exempt from the burst penalty
  but get no extra trust. To hide them, raise the trust threshold. [nostr-nips.md §2.4,
  wot-relays.md §9]
- **PoW is not quality.** The bridge bots are exactly the publishers that mine NIP-13 PoW,
  and hand-published events have 0 PoW. PoW is evidence of cost, not of quality. It is
  weighted lightly: effective bits = min(actual, committed), at most +25. [nostr-nips.md §3,
  D19]
- **Private mutes are unreadable.** NIP-51 private items are NIP-44/NIP-04 encrypted to their
  owner. Magnetar stores no nsec, so it uses only public mute tags, including those of the
  root user. A NIP-46/NIP-55 signer (Amber) could add them later. [wot-relays.md §6]
- **Oversized relay lists** (more than 50 `r` tags) are penalised and not used for discovery.
  [D10]
- **One Nostr event can block a hash.** When the title, a file name, the description or a hashtag of a
  signed torrent event matches the blocklist, the hash that the event names is blocked for good, and what the
  DHT gave for that torrent is removed. Nothing checks that the event is true about the torrent, and no trust
  score is asked for. So anyone who can publish to a relay you crawl can remove a torrent from your index by
  naming its hash. A listing that another publisher already has stays; later listings of the hash are refused.
  [D53]
- **The blocklist reads only clear marks of an age under 18.** In adult torrents, forms that can also be a part
  number, a code or a count pass, such as `中2`, `U 15` or `三岁`; so do ages in words of other languages and marks in
  a torrent without any adult sign. [D229, DHT.md §7.2]
- **An adult age with a decimal is read as its last digit.** `18.5 yo` counts as `5 yo`, so the torrent is
  blocked. Rare: 3 of 2,544,389 stored titles have a decimal adult age at all. [D68]
- **Future-dated events** are rejected, and kind 2004 comments are kept only when they
  reference a known kind 2003 event. [D7]

## Liveness

- **DHT numbers are estimates.** The BEP 33 scrape returns Bloom filters. The swarm size is
  estimated from them, saturates around 8000, and only covers DHT peers. In live tests, a
  torrent with 491 seeders and 256 leechers on its tracker gave DHT estimates of about 97
  seeds and 811 peers. Seeds are undercounted because many clients never announce `seed=1`.
  DHT is used only when no tracker answered, and it fills `dht_peers_est`, never
  `seeders`. [bittorrent.md §4]
- **Unknown is not dead.** No answer means unknown, and changes nothing about the last known counts. "Hide dead" drops a torrent
  only when its last answer said 0 peers. The server re-checks by age (from every 6 h for new torrents to every 2 days,
  every 4 days from 90 days on, 7 days after 3 dead checks in a row), so an old torrent's
  seeders can be days old, or older while there is a backlog (docs/LIVENESS.md, D45, D176).
- **A torrent whose metadata was just fetched counts as seeded** until its first seed check, because peers were there a moment ago.
  Its page says that no check has answered yet. [D179]
- **The DHT is polluted.** Node farms answer every lookup with made-up peers; Magnetar ignores
  nodes on an IP seen with 3+ ports in one walk and ids made for the target. A farm that
  spreads over many IPs would still make a dead torrent look alive. [D45]
- **Fallback trackers only prove life.** Torrents without trackers are scraped on the magnet
  default trackers; zero there means "not registered", so the DHT decides between dead and
  unknown. With `MAGNETAR_LIVENESS_DHT=false` they stay unknown. [D45]
- UDP scrape batches are 74 infohashes, and a truncated reply counts as unanswered.
  [bittorrent.md §1]
- **Trackers and DHT nodes on private addresses are never contacted**, including a tracker
  you run on your own LAN or tailnet: seed checks, untrusted relays and the DHT walk only talk
  to public addresses, and there is no setting to change that. Configured relays (seeds,
  indexers, monitors) may still be local. [D112]
- **Our own public address is refused only once it is known**: interface addresses (and the
  /64 of each public IPv6 one) always, the public IPv4 address only after a worker's DHT crawler has
  learned it, a UPnP answer, or `MAGNETAR_OWN_ADDRS`. The server never crawls the DHT, so it needs the
  setting. [D112]
- **Tracker scrapes ignore `HTTP_PROXY`/`HTTPS_PROXY`**: a proxy would resolve tracker names
  itself, past the address check. [D112]
- **Downloads only partly follow the address policy.** librqbit gets a peer blocklist of the
  private, loopback, CGNAT/tailnet, ULA and link-local ranges (and their IPv4-mapped forms),
  checked before every peer connection, plus our own addresses as they are when the session
  starts. Magnet `tr=` trackers on a private or own literal or a `localhost` name are dropped
  before librqbit sees them, but a tracker *name* that resolves to a private address is still
  announced to, and librqbit's own DHT node is not filtered. NAT64/6to4 forms of private
  addresses are not in the list. The download engine is off by default; the blocklist is **UNVERIFIED** against a live swarm
  (only checked on a session built offline). [D112]

## Android app

The app is a client of the server and nothing more. The crawler, offline search, sync and downloads of
the v0.1.0 app were removed. [D79]

- **It needs the server.** Without a connection it shows only a small cache of recent pages.
- **It does not download.** It opens or copies the magnet link for another torrent app.
- **Scrolling ends after 10,000 results**: the server refuses to go further (D110), and the app stops there (D212). Refine
  the search instead.
- **Saved-search notifications from the app** come from an hourly check. For faster ones, use ntfy
  from the server.
- **Many screens are UNVERIFIED on a phone**: see docs/FEATURES.md.
- **Plain `http://` server URLs are accepted, with a warning** unless the host is loopback, a
  MagicDNS `*.ts.net` name or a Tailscale IPv6 address (`fd7a:115c:a1e0::/48`), which only
  resolve or route through the tunnel. On any other network the token and the results travel
  readable: use HTTPS (`tailscale serve` or a reverse proxy). A Tailscale IPv4 address
  (`100.64.0.0/10`) gets its own warning: that range is also carrier-grade NAT (RFC 6598), so
  with Tailscale off on the phone the request goes over the carrier's network in clear. The
  check sees the address, not whether the tunnel is up. It cannot tell a short MagicDNS name
  (`http://nas:8787`) from a LAN name, so it warns for those too. [D39] **UNVERIFIED:** whether
  Android 16+ local-network permission rules affect LAN or Tailscale addresses.
- **ntfy click actions:** whether ntfy-android opens `magnet:` or `magnetar://` links is
  **UNVERIFIED**. [termux.md §4]

## Server deployment

- **The token is the only lock.** Every endpoint except `/health` needs it, but anyone who
  has it, or can read the server's `.env`, has full API access. The default publish address
  is loopback; expose the server through HTTPS (docs/DEPLOY.md). [D20, D39]
- **A database of 2026 cannot be upgraded.** Its torrents are copied once into a new database
  (docs/DOCKER.md "Changing over from a version of 2026"). The history of seed counts, the hourly charts and the list of hashes heard of
  in the DHT are not copied. The copy was tested with generated data only; on a real database it is **UNVERIFIED**. [D164, D209]
- **A later migration cannot be undone either.** Take a dump before every update; an older version refuses to start on a newer
  database.
- **A dump of the new database was restored once**, on the computer that made it (docs/BASELINE.md). [D207]
- **After a crash of Postgres or the machine, about the last second of results can be missing**: torrents, events and seed counts are
  written without waiting for the disk, and are found again later. What you change yourself and blocks are written
  at once.
- **One program per database.** A second server on the same database stops, and with Docker's restart policy it does so
  again and again. [D202]
- **The port must not face the internet directly**: the server limits neither slow request headers nor the number of
  connections. A proxy in front has to. Sign-in slows down wrong tokens for everybody together (5 a minute), not per
  client; the right token always works. [D203]
- **Reads stop after 15 s**, also those of the app. On a very large index an unusual filter can hit that limit. [D201]
- **Work of a worker that dies waits**: hashes it was given are fetched only when a worker finds them again. [D113]
- **arm64 is only partly checked.** The `aarch64` binary has run on a Raspberry Pi 3B as a crawl
  worker (docs/benchmarks/2026-10-31-worker-collectors). The full server on arm64 and the arm64
  Docker image are **UNVERIFIED** on hardware. ARM Synology models are not a target, and 32-bit ARM
  has no build. [D39]
- **Nothing starts at boot by itself without Docker.** Docker's restart policy keeps the containers
  running. For the native binary, starting it is up to you: docs/LINUX.md has examples, and
  `packaging/` has optional systemd units for a crawl worker and a nightly backup.
- **The phone is not a server any more.** The Termux setup of v0.1.0 was removed (Android's
  phantom process killer and battery management made it fragile). [D39]

## Search

- **Searches need the index** next to the server (docs/SEARCH.md). There is no search in Postgres any more. While it is built
  the first time, or again after damage, searches find only the part that is ready (the web page and the app say so), and filter counts and breakdown charts are not available. A later rebuild
  happens beside the old index, which goes on answering. [D185, D186, D187, D217]
- **Changes show within a minute** (`MAGNETAR_SEARCH_COMMIT_SECS`); your own edits, and names that the blocklist refuses, at once. [D188, D215]
- **Building needs free disk space.** Without it, a server with no index at all does not start.
