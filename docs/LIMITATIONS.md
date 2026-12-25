# Known limitations

What does not work, or works only partly, in the published version (v0.3.2-redeploy1). The relay,
tracker and DHT observations are from live tests in October 2026; relays may have changed since.
Names in brackets are the research notes (docs/research/) and decisions (ARCHITECTURE.md) behind an
item. Items not yet checked on real hardware or a real network are marked **UNVERIFIED**.

## Network load

- **The default rates can take a home network down.** A DHT crawl opens entries in the router's
  tables much faster than it uses bandwidth. On one consumer router with 128 MB of memory, 75
  queries/s with UPnP cut the whole network in about 20 s, and 12 queries/s filled its route cache in
  15 minutes. About 5 queries/s is the estimate for that router, **UNVERIFIED**. The shipped worker
  files use 400 and 1000. Start with docs/WORKERS.md "Before you start". [D109]
- **The query rate does not bound the load.** Metadata connections over TCP, header probes, answers to
  other DHT nodes and tracker redirects come on top of `MAGNETAR_DHT_QPS`. This version has no limit
  on the number of different addresses contacted.
- **The built-in brake is late.** It slows the crawler down when connections become slow or fail, so
  only once the router already suffers. [D109]
- **Seed checks alone are above that estimate.** They are on by default at 20 DHT queries/s
  (docs/LIVENESS.md "Network load").
- **The download engine is not paced.** librqbit runs its own DHT node, and `MAGNETAR_DOWNLOADS`
  defaults to `true`. Set it to `false` on a small router.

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
- **Future-dated events** are rejected, and kind 2004 comments are kept only when they
  reference a known kind 2003 event. [D7]

## Liveness

- **DHT numbers are estimates.** The BEP 33 scrape returns Bloom filters. The swarm size is
  estimated from them, saturates around 8000, and only covers DHT peers. In live tests, a
  torrent with 491 seeders and 256 leechers on its tracker gave DHT estimates of about 97
  seeds and 811 peers. Seeds are undercounted because many clients never announce `seed=1`.
  DHT is used only when no tracker answered, and it fills `dht_peers_est`, never
  `seeders`. [bittorrent.md §4]
- **Unknown is not dead.** No answer means unknown. "Hide dead" drops a torrent only when it
  has a *fresh* liveness result with 0 peers. The server re-checks by age (every 6 h up to a week
  old, every 4 days for old torrents, 7 days after 3 dead checks in a row), so an old torrent's
  seeders can be days old, or older while there is a backlog (docs/LIVENESS.md, D45).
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
  /64 of each public IPv6 one) always, the public IPv4 address only after the DHT crawler has
  learned it, a UPnP answer, or `MAGNETAR_OWN_ADDRS`. The server container with `MAGNETAR_DHT=off`
  needs the setting. [D112]
- **Tracker scrapes ignore `HTTP_PROXY`/`HTTPS_PROXY`**: a proxy would resolve tracker names
  itself, past the address check. [D112]
- **Downloads only partly follow the address policy.** librqbit gets a peer blocklist of the
  private, loopback, CGNAT/tailnet, ULA and link-local ranges (and their IPv4-mapped forms),
  checked before every peer connection, plus our own addresses as they are when the session
  starts. Magnet `tr=` trackers on a private or own literal or a `localhost` name are dropped
  before librqbit sees them, but a tracker *name* that resolves to a private address is still
  announced to, and librqbit's own DHT node is not filtered. NAT64/6to4 forms of private
  addresses are not in the list. `MAGNETAR_DOWNLOADS` defaults to
  `true`; set it to `false` to keep librqbit off; the blocklist is **UNVERIFIED** against a live swarm
  (only checked on a session built offline). [D112]

## Android app

The app is a client of the server and nothing more. The crawler, offline search, sync and downloads of
the v0.1.0 app were removed. [D79]

- **It needs the server.** Without a connection it shows only a small cache of recent pages.
- **It does not download.** It opens or copies the magnet link for another torrent app.
- **Scrolling ends with an error after 10,000 results**: the server refuses to go further (D110), and
  the app does not stop by itself. Refine the search instead.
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
- **The upgrade to this version cannot be undone.** Its first start migrates the database, and an
  older version then refuses to start. Take a `pg_dump` first; going back means restoring it
  (docs/release-notes/v0.3.2-redeploy1.md). [D144]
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

- Searches are answered from an index next to the server (docs/SEARCH.md). While it is off or still
  building, Postgres answers instead, and filter counts and the breakdown charts are not available. The two
  rank results similarly but not identically. [D43]
- The Postgres fallback uses the `simple` text configuration for titles and file names and `english`
  for descriptions, with `pg_trgm` for close matches. [D11]
