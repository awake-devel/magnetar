# Roadmap

What the published version already has, what is being rebuilt, and what is agreed but not started.
Finished work is described in the release notes (docs/release-notes/) and in ARCHITECTURE.md.

## In the published version (v0.3.2-redeploy1)

These items were on this roadmap and are built. What is still missing from them is under "Planned".

| Item | State | More |
|---|---|---|
| Crawl workers: seed checks and DHT crawl on other machines | built, run on two machines | docs/WORKERS.md |
| File type detector (`crates/sniff`) | built | D116, crates/sniff/README.md |
| Header probes on workers, off by default, and their backfill | built, run on two workers; load on the line **UNVERIFIED** | D117, D118, docs/PROBES.md |
| Probe results in the app and web UI, and as search filters | built; app **UNVERIFIED** on a phone | D121, D122, docs/FILTERS.md |
| Subtitle and audio track kinds | built | D123-D126, docs/PROBES.md §11 |
| Track corrections by the user | built; app **UNVERIFIED** on a phone | D128-D131, docs/PROBES.md §12 |
| File-kind filter and statistics | built | D137-D140, docs/FILTERS.md |
| Peer exchange for probes, receive only | built; its gain is **UNVERIFIED** | D143, docs/PROBES.md §13 |
| Web UI | built | D132-D135, docs/WEB.md |

## In progress, not released: the rebuild

**Nothing in this section is in a version you can download.** No date is promised.

- **A limit on the number of addresses contacted.** The published version limits queries per second,
  which does not bound what a router has to remember (docs/WORKERS.md "What sends traffic"). The
  rebuild counts the distinct addresses instead. One 30-minute run on a home fibre line, with at most
  1,024 addresses per 5 minutes: latency unchanged at 5.2 ms, at most 890 addresses held, 374 torrents
  stored. This is one run on one line. Runs of several hours are not tested.
- **A new database schema.** An older database will not be upgraded in place. A command that copies its
  torrents once into the new database is being written.
- **No DHT crawl on the main server.** Only workers will crawl the DHT.

Part of this work is in the open pull request #19 (D147-D156).

## Planned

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
- **Torrent-name and external sidecar-file kinds** in `release.rs` / `torrent_attrs` (D44):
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
  real swarms); `probe_attrs.files_verified` and each file's `verified` are stored, so a
  second tag family (`fkv:` / `fgv:`) or a facet of its own would do it.
- A "main file only" toggle (the largest probed file's kind, today the `k:` tag no client
  offers as a filter).
- Kinds of files the probe did not target: the filter sees probed files only (up to 8 targets).

### DHT engine: collapse at extreme settings
At 8 nodes, 10,000 q/s and 8,192 lookups, both the D106 engine and the code before it sometimes
fall to about 20 % of their query cap, with the transaction map full (`busy`). Find out why before
raising limits further (docs/DHT.md §20.5). A home line never gets near these rates.

## Low priority

### App: stop infinite scroll at the search offset cap
Since D110 the server answers 400 above `offset` 10 000 (`query::MAX_OFFSET`). The app's
infinite scroll asks for `offset = hits shown`, so a list scrolled past 10 000 hits (200 pages
of 50) shows an error message instead of more hits. The app should stop loading at the cap and
say "refine the search" instead, as the web UI does.
