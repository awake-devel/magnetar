# Roadmap

What this version has, and what is agreed but not started. Finished work is described in the release
notes (docs/release-notes/) and in ARCHITECTURE.md.

## In this version (0.4.0)

These items were on this roadmap and are built. What is still missing from them is under "Planned".

| Item | State | More |
|---|---|---|
| A limit on the number of different addresses contacted, by kind of line | built; clean for 2 hours on one line and 30 minutes on another, other routers **UNVERIFIED** | D158-D161, docs/WORKERS.md, docs/BASELINE.md |
| A new database schema, and a command that copies an older database into it | built; measured on generated data, **UNVERIFIED** on a real index | D163-D213, docs/SCHEMA.md |
| No DHT crawl on the main server | built | D156 |
| Crawl workers: seed checks and DHT crawl on other machines | built, run on two machines | docs/WORKERS.md |
| File type detector (`crates/sniff`) | built | D116, crates/sniff/README.md |
| Header probes on workers, off by default, and their backfill | built, run on two workers; load on the line **UNVERIFIED** | D117, D118, docs/PROBES.md |
| Probe results in the app and web UI, and as search filters | built; app **UNVERIFIED** on a phone | D121, D122, docs/FILTERS.md |
| Subtitle and audio track kinds | built | D123-D126, docs/PROBES.md §11 |
| Track corrections by the user | built; app **UNVERIFIED** on a phone | D128-D131, docs/PROBES.md §12 |
| File-kind filter and statistics | built | D137-D140, docs/FILTERS.md |
| Peer exchange for probes, receive only | built; its gain is **UNVERIFIED** | D143, docs/PROBES.md §13 |
| Web UI | built | D132-D135, docs/WEB.md |

## Planned

### Measure this version on real data and more lines
- The new schema on an index of several million torrents: import time, search, seed checks, disk space.
- The line limits with probes and seed checks on, beside a torrent client, on a busy evening, for
  days, and behind other routers. No router's own counters have been read yet.
- Seed checks with two workers and the server at once.
- The pace of the retries in the probe queue: a torrent whose probe failed can wait a long time, and
  nothing removes it.

### Find more Nostr relays through certificate transparency
Search the public certificate transparency logs (crt.sh or a log mirror) for new hostnames that
look like relays (`relay.`, `nostr.`, `nos.`, `wss.`, …). Confirm each candidate with a single
NIP-11 request (`GET` with `Accept: application/nostr+json`): a relay answers with its JSON
description. Anything else is dropped, and relays that require payment or authentication are
skipped. Confirmed relays go to the existing relay crawler with a new discovery source ("CT log"),
so the "where discoveries come from" card and the crawl map show whether it pays off. No IP-range
scanning: relays sit behind hostnames (SNI / virtual hosts), so scanning addresses would miss them
and would look like an attack. Cheap extra sources: relay lists published by monitors such as
nostr.watch, and relay lists in popular clients' public code.

### Header probes: what is left

Item C of the original plan, the probe engine, is built (see the table above). Left:

- Measure on real networks, under a watchdog that stops at the first router fault: bytes and packets
  per probe, how many peers answer, how many results are hash-checked, and what the router takes.
- A warning when no VPN is active. Probes connect to peers from the worker's own address; the worker
  only logs this at start.
- Game titles and covers from the console ids that `sniff` reads (GameTDB files, if GameTDB allows
  automated downloads; Wikidata).

The legal side of probes is in README "Legal" and docs/PROBES.md §7. Sharing pieces
(`MAGNETAR_PROBE_UPLOAD`) stays off by default.

### Track kinds: what D123 left out
D123–D126 read subtitle and audio kinds (SDH, forced, signs, commentary, audio description,
dub, …) from bytes a probe already fetches (docs/PROBES.md §11). Deferred, with why:
- **CEA-608 / 708 for H.264 / MPEG-2 in Matroska and MP4**, and AV1 T.35: one 16 KiB block per
  file at the first video sample. Measure the hit rate on real WEB-DL and HDTV releases first.
- **AC-3 bsmod in Matroska**: one block per AC-3 track (the frame is not read when the header
  gives the channels); the research expects bsmod 0 on almost all film tracks.
- **DTS ExSS asset type**: the value table (ETSI TS 102 114 §7.4) was not verified.
- **DVD IFO** audio and subpicture `code_extension` (forced, captions, director's comments,
  visually impaired) and **Blu-ray clpi / mpls** languages plus the secondary-audio hint: new
  parsers.
- **ASS style names** ("Sign", "Song", "OP", "ED") as a signs heuristic.
- **Torrent-name and external sidecar-file kinds** in `release.rs` / `torrents.attrs` (D44):
  hardsub / SUBBED / HC, DUBBED, Lektor, MVO / DVO, AD / DVS, `.sdh.srt`, `.forced.srt`,
  `Subs/N_English.srt`, the missing sidecar extensions, German DL / ML, NORDiC / SWESUB…; new
  name facets and a `PARSER_VERSION` bump. The classifier (`sniff::video::classify_name`) is
  pure and dependency-free, but core uses sniff only behind the `probe` feature: reusing it
  means sharing `kind.rs` with core.
- **Original vs dub from TMDB `original_language`**: that field is not stored today.
- **Language variants** (pt-BR, es-419, fr-CA, zh-Hans / zh-Hant, sr-Latn) from names and
  BCP 47.
- **Probe older torrents again for their track kinds**: costs peer traffic, so it needs a decision and
  a watchdog on the router (D109).
- **Server-side re-classification of stored names** when the classifier changes.
- **The rest**: MKV FlagEnabled, MP4 `txas` / `folw` / `alternate_group`, ATSC 0xCC, DVB EIT
  component_descriptor, SCTE-27, per-sample forced (PGS, VobSub, `frcd`), SDH detected from
  subtitle content, Ogg / ASF / FLV roles, and a sign-language video kind (DASH `sign`).

### Track corrections: what D128–D131 left out

- Codec, resolution and HDR corrections: the user corrects only what VLC shows per track
  (language, kinds, name, missing or extra tracks); machines detect the rest better.
- An offline correction queue on the phone: corrections are rare and the open sheet allows a
  retry, so a failed send is reported, not queued.
- Corrections in the result list's badges (only the detail's Detected card shows them).

### File kinds: what D137–D140 left out

- A "verified files only" toggle for the file-kind filter: today every probed file counts,
  verified or not (about 45 % of sampled torrents get no verified result, **UNVERIFIED** on
  real swarms); `probes.files_verified` and each file's `verified` are stored, so a
  second tag family (`fkv:` / `fgv:`) or a facet of its own would do it.
- A "main file only" toggle (the largest probed file's kind, today the `k:` tag no client
  offers as a filter).
- Kinds of files the probe did not target: the filter sees probed files only (up to 8 targets).

### DHT activity charts from worker data
The server does not crawl the DHT (D156), so it never lists feature `dht` and `stats.dht` is always
null: the web UI and the app do not offer the DHT activity charts or the crawler lines. The numbers
partly exist: the series `dht_torrents_added`, `dht_seen_<route>` and `dht_stored_<route>` are
counted from what workers send. `dht_hashes_seen`, `dht_fetch_ok`, `dht_fetch_fail` and `dht_blocked`
have no writer. To do: list the feature when workers feed DHT torrents, and count the missing series
from the server's answers to workers. Not designed yet.

### Say when search is incomplete
While the index is built the first time, the server's answers carry `partial: true` (docs/API.md). The
web UI and the app do not show it yet, so a search then looks complete when it is not.

### Screen stored Nostr torrents again when the blocklist changes
A new blocklist version screens what arrives from then on, and torrents found on the DHT are
classified again. No pass goes over the stored Nostr events (docs/DHT.md §7).

### DHT engine: collapse at extreme settings
At 8 nodes, 10,000 q/s and 8,192 lookups, both the D106 engine and the code before it sometimes
fall to about 20 % of their query cap, with the transaction map full (`busy`). Find out why before
raising limits further (docs/DHT.md §20.5). A home line never gets near these rates.
