# HTTP API

The REST API of `magnetar-server`, endpoint by endpoint. The Android app and the web UI use nothing
else. The types are in `crates/core/src/api.rs`, `model.rs` and `query.rs`: JSON field names are the
Rust field names, and enum values are in `snake_case`. ARCHITECTURE.md §6 has the design.

## Basics

- **Base URL**: your server's address, for example `https://<host>`. JSON in and out.
- **Auth**: `Authorization: Bearer <MAGNETAR_API_TOKEN>` on everything except `GET /health`. Posters
  need it too, so an image loader must send the header. The web UI signs in with a cookie instead
  (see "Web sessions").
- **Query strings**: lists are comma-separated or repeated. Booleans are `1`/`0`, `true`/`false`,
  `yes`/`no` or `on`/`off`. An unknown parameter is ignored. A bad value for a known one gives 400.
- **JSON bodies**: at most 8 MiB. Unknown fields are ignored.
- **Older servers**: newer fields have a default, so an older server's answer still parses.
- **Time limit**: the server cuts a request after 60 s with a plain 408, not the JSON error below. A
  read of the database ends after 15 s with a 500, and stops when its client leaves (D200).
- **Expensive reads are bounded** (D201): searches and facet counts wait their turn when many run at
  once, and a cached chart or graph is computed once for all who ask. Nobody gets a 503 for it.

Try it:

```sh
curl http://127.0.0.1:8787/health
curl -H "Authorization: Bearer $MAGNETAR_API_TOKEN" 'http://127.0.0.1:8787/api/v1/search?q=ubuntu&limit=5'
```

### Errors

`{"error": "<code>", "message": "..."}`, with one of these codes:

| Status | Code | Meaning |
|---|---|---|
| 400 | `invalid` | A bad parameter or value |
| 400, 413, 415, 422 | `invalid_body` | The body is not JSON, is too large, or has the wrong shape |
| 401 | `unauthorized` | Token missing or wrong |
| 403 | `forbidden` | Web session only: CSRF token missing or wrong, or a request from another site |
| 404 | `not_found` | |
| 413 | `too_many_events` | More than 500 events in one batch |
| 429 | `rate_limited` | Wait for the number of seconds in `Retry-After` |
| 500 | `store`, `internal` | Database, search index or internal error. The details are only in the server log |
| 502 | `upstream`, `refused` | A relay, tracker or other service failed, or refused |
| 503 | `search_index_unavailable` | Facets and breakdowns only: no complete search index yet |
| 503 | `downloads_unavailable` | The server runs without the download engine |
| 503 | `budget` | The server may not contact more addresses for now (`MAGNETAR_NET_DESTS`, D150) |
| 504 | `timeout` | A relay, tracker or other service did not answer in time, or a seed check had no room |

The worker routes have more codes, see "Crawl workers".

### Feature detection

`GET /health` answers `{"status", "version", "db", "features": [...]}`. A client should hide what the
server does not list. `status` is `ok`, or `degraded` when a background loop of the server died (D147;
the log says which one). `db` says whether the database answers.

- **Always listed by this version**: `filters`, `facet_set`, `media_releases`, `liveness_history`, `stats`,
  `graphs`, `adult_filter`, `origin`, `saved_search_poll`, `browse_checked_dht`, `crawl_sources`,
  `crawl_map`, `probe_filters`, `probe_kinds`, `probe_corrections`, `probe_file_kinds`.
- **Listed only when on**: `workers` (worker tokens are set).
- **Not listed any more**: `dht`. The server has no DHT crawler of its own since D156: the workers
  crawl. `dht` in the stats answers is always null.

## Endpoints

### Search and torrents

| Need | Endpoint | Notes |
|---|---|---|
| Search or browse | `GET` or `POST /api/v1/search` | Answers `SearchPage {hits, total, source, total_is_lower_bound, partial}`. Parameters: [below](#search-parameters) |
| Filter counts | `GET /api/v1/facets?field=...&size=20` plus search parameters, or `POST /api/v1/facets` with `{query, fields, size, sizes}` | How many results each filter value has (docs/FILTERS.md). `field` is required on `GET`. `size` is at most 200, or 512 for `probe_file_kind`. `sizes` sets it per field. 503 while no complete search index answers |
| File-kind names | `GET /api/v1/probe/file-kinds` | The same for the life of a server version. See "Header probes" |
| One torrent | `GET /api/v1/torrents/{infohash}` | `TorrentDetail`: summary, `magnet`, files, description, events, comments, trackers, `trust`, `media` for a matched title, `dht` for a torrent found in the DHT, `probe` when it was probed. `comments` holds the newest 500, oldest first; `comments_total` is the number of all (absent from older servers, D216). 404 when unknown |
| Check seeds now | `POST /api/v1/torrents/{infohash}/liveness` | `Liveness {seeders, leechers, dht_peers_est, source, checked_at, expires_at, ...}`. Takes up to 30 s. A check without an answer returns the stored result. Within a minute of the last check you get the stored result. More than 20 checks a minute on the whole server, or 2 at once, gives 429 |
| Seed history | `GET /api/v1/torrents/{infohash}/liveness-history?days=90` | Oldest first, at most one point a day. 90 days is the default and the maximum |
| Correct a probe result | `POST /api/v1/torrents/{infohash}/probe/corrections`, `DELETE .../corrections/{id}` | See "Track corrections" |

A search hit (`TorrentSummary`) holds, among others, `title`, `category`, `total_size`, `file_count`,
`created_at`, `seeders`, `leechers`, `dead`, `best_peers`, `trust`, `publisher_count`, `origin`
(`nostr`, `dht`, `both`), `media_id`, `media_title`, `media_year`, `media_kind`, `media_rating`,
`attrs` (resolution, languages and so on) and `matched_file`. `best_peers` is the larger of the
tracker's seeders and the DHT estimate: show it when `seeders` is null.

`liveness.source` says who gave the counts: `udp` or `http` (a tracker), `dht` (an estimate) or
`dht_values` (peers counted one by one), and `none` when nobody has answered yet. `discovery` is no
check: the count is the peers known when a worker fetched the metadata (D179). Say so instead of
showing it as a check.

`partial: true` means that the search index does not hold every torrent yet: it is being built, newest
torrents first, and no older index can answer. More results may come: tell the user (D217). `total` is then a lower bound
(`total_is_lower_bound`); in all other cases it is exact.

### Search parameters

| Query string | JSON (`SearchQuery`) | Notes |
|---|---|---|
| `q` | `text` | Empty = browse |
| `cat` | `categories` | |
| `min_size`, `max_size` | same | Bytes |
| `since`, `until` | same | Unix time |
| `min_seeders`, `hide_dead` | same | `hide_dead` leaves out torrents whose last answer was zero peers, however old that answer is |
| `min_trust` | same | Left out = the server's threshold |
| `adult` | `include_adult` | Off by default. Category `porn` shows adult torrents too. They are hidden, never deleted |
| `sort` | same | `relevance` (default), `date`, `size`, `seeders`, `rating`. Without text, `relevance` means `date` |
| `desc` | `descending` | **The default differs: on in a query string, off in JSON.** `relevance` is always best first |
| `limit`, `offset` | same | `limit`: 50 by default, 200 at most (higher values count as 200). `offset` above 10,000 gives 400 |
| `lang`, `sub`, `res`, `source`, `codec`, `hdr`, `audio` | `languages`, `subtitles`, `resolutions`, `sources`, `video_codecs`, `hdr`, `audio` | Read from the torrent's name (docs/FILTERS.md) |
| `genre`, `kind` | `genres`, `media_kinds` | Of the matched title |
| `min_rating`, `min_year`, `max_year` | same | Of the matched title |
| `origin` | `origins` | `nostr`, `dht` |
| `probe_*` | `probe_*` | See "Header probes" |

A list holds at most 400 distinct values, else 400 `invalid`.

**Browsing hides DHT torrents without peers** (D76): with no text and no `origin` or `probe_*` filter, a
torrent known only from the DHT is listed when the last count found peers. A freshly fetched one counts:
peers have just served its metadata (D179).

### Titles

| Need | Endpoint | Notes |
|---|---|---|
| Releases of a title | `GET /api/v1/media/{id}/releases` plus search parameters, or `POST` with a `SearchQuery` | `MediaReleases {media, total, truncated, groups}`. 404 for an unknown title |
| The same, not grouped | `GET /api/v1/media/{id}/torrents` plus search parameters | `SearchPage` |
| Poster | `GET /api/v1/media/{id}/poster` | Image bytes, cacheable for 7 days, with `ETag` and 304. 404 when there is none or TMDB is off. There are no backdrops or stills |

### Stats and graphs (docs/STATS.md)

| Endpoint | Notes |
|---|---|
| `GET /api/v1/stats` | Totals, and the state of the crawler, search index, seed checks and workers |
| `GET /api/v1/stats/breakdown?field=...&top=...` plus search parameters, or `POST` with a `BreakdownRequest` | Top values per field, over the whole index. `file_group` narrows the `file_kind` field. 503 while no complete search index answers |
| `GET /api/v1/stats/timeseries?metric=a,b&bucket=day&since=...` | `bucket`: `hour` or `day` (default) |
| `GET /api/v1/stats/health` | Seed-check and search-index backlogs, relay health, Nostr crawler state |
| `GET /api/v1/stats/sources`, `GET /api/v1/stats/map` | See "Crawl map" |
| `GET /api/v1/graphs/wot`, `/relays`, `/media/{id}`, `/swarm/{infohash}` | `Graph {kind, nodes, edges, truncated, note}` |

### Trust, relays, saved searches

| Endpoint | Notes |
|---|---|
| `GET` or `PUT /api/v1/settings/trust` | `{"root": "<npub or hex>" or null, "threshold": 0 to 100}`. A root set with `MAGNETAR_ROOT_NPUB` comes back at the next server start |
| `GET /api/v1/trust/{pubkey}` | `TrustScore` of a publisher |
| `PUT /api/v1/overrides/{pubkey}` | `{"action": "block"}`, `"trust"`, or `null` to clear. Answers 204. No endpoint lists the overrides |
| `GET` or `PUT /api/v1/relays` | The relays the server crawls. `PUT {"url", "enabled"}` answers the full list |
| `GET` or `POST /api/v1/saved-searches` | Create with `{"name", "query", "notify"}`. The name must not be empty |
| `GET`, `PUT` or `DELETE /api/v1/saved-searches/{id}` | `PUT` changes name, query and notify. A changed query restarts the server's own alerts for it. `DELETE` answers 204 |
| `GET /api/v1/saved-searches/poll` | See "Saved-search notifications" |

### Server downloads

Only with `MAGNETAR_DOWNLOADS` on, else 503.

| Endpoint | Notes |
|---|---|
| `GET /api/v1/downloads` | List of `DownloadInfo` |
| `POST /api/v1/downloads` | `{"magnet": "magnet:?..."}`. Answers a `DownloadInfo` |
| `POST /api/v1/downloads/{id}/pause`, `/resume` | 204 |
| `DELETE /api/v1/downloads/{id}` | 204. Files are kept unless you add `?delete_files=true` |

### Nostr events and relay

These two need the API token. A web session cookie does not open them.

| Endpoint | Notes |
|---|---|
| `POST /api/v1/events/batch` | Add signed Nostr events: `{"events": [...]}`, at most 500. Answers `{"results": [{"id", "accepted", "duplicate", "message"}]}`, in the order of the events |
| `GET /relay` | WebSocket: a Nostr relay (NIP-01) with NIP-77 sync over the server's events. Clients that cannot set headers may use `/relay?token=<API token>`. Limits: 16 MiB per message, 32 subscriptions, 10 filters per request |

What the answers mean, on both:

- An event the server has already is `duplicate: already have this event` and counts as accepted. Its id
  decides, before any signature is checked, so a changed copy under the same id gets the same answer and
  changes nothing.
- `invalid: event cannot be stored`: the database refuses a value of this event, and would refuse it
  again. The other events of the batch are not affected.
- `error: ...`: the database failed. Every event of that part of the batch gets it, and nothing of the
  part was stored: send them again.

## Saved-search notifications (D77)

`GET /api/v1/saved-searches/poll` runs the saved searches with `notify` (all of them with
`all=1`; `id=` narrows to a comma list) and returns what is new since the client's watermark:

```json
{"watermark": 1790000050,
 "results": [{"search": {"id": 1, "name": "Ubuntu", "query": {…}, "notify": true, …},
              "hits": [TorrentSummary, …], "truncated": false}]}
```

- The poll waits for the search index: while it does not cover every torrent yet, the answer has no
  hits and the same `watermark`, so nothing is skipped.
- Stateless on the server: nothing is written. The client stores `watermark` and sends it back
  as `since`. So two phones, a phone and the server's own ntfy notifier (D25) never take each
  other's new hits.
- First poll (no `since`): no hits, `watermark` = the server's clock.
- "New" = `created_at > since` (the publication time, as in the ntfy notifier): hits newest
  first, at most 200 per search; `truncated` when there were more, or may have been. The next
  watermark is the newest `created_at` returned, or `since` when nothing matched. An event
  that reaches the server late with an older `created_at` than the watermark is not reported
  (Nostr events are accepted up to 15 min in the future, so a watermark cannot run ahead by
  more than that). The same holds for a DHT torrent stored long after it was first sighted
  (its `created_at` is the first sighting). A torrent also shows up to a minute after it was
  stored (`MAGNETAR_SEARCH_COMMIT_SECS`): one stored in the last minute before a client's first
  poll is not reported to it. A per-arrival watermark would need an arrival time in the
  search index; not done.
- `adult=1` adds the client's adult switch to every query; otherwise each saved query's own
  `include_adult` applies.
- Each poll runs one search per saved search. The Android app polls once an hour.

## Crawl map (D101–D105)

`GET /api/v1/stats/sources` (`CrawlSources`: DHT routes with seen/stored and 48 h per hour,
relays by discovery source and the top relays, one line per crawling machine) and
`GET /api/v1/stats/map?layer=dht|nostr&window=day|all` (`CrawlMap`: counts by country and the
top 50 networks, `available`/`reason` when the geo database is off or missing, and the DB-IP
`attribution` a client must show with a link to https://db-ip.com). Features `crawl_sources`,
`crawl_map`. No answer contains an IP address (D101). Details: docs/CRAWLMAP.md.

## Crawl workers

`/api/v1/worker/*` is for `magnetar-server worker` only (worker tokens, docs/WORKERS.md): the
API token gets 401 there. All are `POST`: `hello`, `heartbeat`, `liveness/lease`,
`liveness/results`, `liveness/release`, `dht/triage`, `dht/results`, `probe/lease` and
`probe/release`, with the header `X-Magnetar-Worker-Api: 1`. Their own error codes are
`workers_disabled` (403), `worker_api_mismatch` (409) and `busy` (503 with `Retry-After`: all
slots for this worker are taken, or a row it needs stayed locked for 5 s; the same request may be
sent again). The two uploads (`liveness/results`, `dht/results`) have 60 s to send their body,
else 408, and are then written to their end, whoever still waits (D199).

`GET /api/v1/stats` has `workers`: one `WorkerStats` per configured worker, empty without workers.
It holds connected, version, leases held (counted at most every 30 s), seed results and metadata
per minute, the DHT state, and `net`, what the worker costs its line (D158, D161; absent from
older workers):

- `net.ledger`: addresses contacted in the last 300 s (`dests_300s`), new flows per second, router
  entries (estimated), and totals per kind of sender.
- `net.line`: the limits of the line, what counts against them, and how many units of work got their
  room (`admitted`) or not (`refused`), by kind.
- `net.conntrack`, `net.conntrack_max`, `net.conntrack_ceiling`, `net.dns_loss`: what the worker's own
  machine sees.
- `net.paused` (`conntrack`, `dns_loss`, `restart` or `dns_baseline`), `net.pauses`, `net.paused_secs`.
- `dht.collect`: how peers were found (`method` `source` or `lookup`), `dht.source`: questions to the
  nodes that named a hash, `dht.connects` and `dht.probe.connects`: TCP attempts and how they ended.

Fields of the worker protocol, all optional (worker API stays 1): `dht` in the lease request and in
`liveness/results` (false = this worker does not ask the DHT, D177; default true), `retry` in a triage
(sent before without an answer, D157), and the failure code `not_tried` (no packet was sent, so it is
no attempt, D159).

Worker wire additions for header probes (D117, docs/PROBES.md), all optional (worker API stays
1): `DhtResult.probe` (`ProbeReport {v, status, bytes_in, uploaded, peers, files: [ProbeFile]}`,
only with a `metadata` item), `DhtAck.probe_stored` / `probe_rejected`, and
`WorkerDhtState.probe` (`WorkerProbeState` counters) in the heartbeat and `workers[].dht`.
Probe backfill (D118, docs/PROBES.md §10), all optional too: the routes `probe/lease` and
`probe/release`, `DhtAck.backfill_stored` (new DHT rows from backfill dicts, not in `stored`),
`WorkerDhtState.discover` and `.backfill` (`WorkerBackfillState`),
`WorkerStats.backfill_*_total`, and `StatsResponse.probe_backfill` (`ProbeBackfillStats`: the
server's queue, absent without workers). The queue holds the best 200,000 torrents or so, not the
catalogue: `waiting` and `remaining` count what is in it, so do not make a percentage of them (D181).

## Header probes (D117)

`TorrentDetail.probe` (absent when the torrent was never probed; adult and BEP 27 private
torrents are probed too since D119, while older servers hid it on adult ones; older servers
never send it; the Android app shows it as the detail's "Detected" card since D121):

```json
"probe": {
  "version": 2, "probed_at": 1793500000, "status": "ok", "verified": true,
  "files": [{
    "index": 0, "path": "Movie.2024.2160p.mkv", "size": 6000000000,
    "label": "video.mkv", "description": "Matroska video", "confidence": 97, "verified": true,
    "flags": ["agreed"],
    "video": {"container": "matroska", "duration_ms": 7200000,
              "video": [{"codec": "hevc", "width": 3840, "height": 2160, "bit_depth": 10,
                         "hdr": ["dolby_vision", "hdr10"], "dv_profile": 8, "dv_compat": 1}],
              "audio": [{"codec": "eac3", "channels": 6, "lang": "fre", "atmos": true},
                        {"codec": "ac3", "channels": 2, "lang": "eng", "kinds": ["commentary"],
                         "name": "Director's Commentary"}],
              "subs": [{"codec": "hdmv_pgs_subtitle", "lang": "eng", "kinds": ["sdh"],
                        "name": "English (SDH)"},
                       {"codec": "subrip", "lang": "fre", "kinds": ["forced"]},
                       {"codec": "eia_608", "kinds": ["cc"]}]}
  }]
}
```

- `index` points into `files` of the same response (the Nostr event's list when there is one,
  else the one of the metadata fetched from the DHT); `path` is that entry's path. A probed file
  the shown list does not hold (matched by path, with or without the root folder, and size) is
  left out, and so is one beyond the 5,000 files the server stores.
- `label` is a sniff label id (`video.mkv`, `game.ps5.pkg`, `exe.pe`, …), `confidence` 80–100.
- `verified`: the bytes the detection read were SHA-1 checked against the torrent's piece
  hashes; `false` means 16 KiB blocks from one peer, not checked (docs/PROBES.md §3).
- `flags`: `extension_mismatch`, `suspicious_executable` (worth a warning in a client),
  `incomplete`, `agreed` (two peers gave the same verdict), `disagree`, `surprise_verified`,
  `surprise_changed`, `surprise_unverified`.
- `game` (console files): `platform` (`ps5`, `switch`, …), `kind`, `format`, `title_id`,
  `content_id`, `db_id`, `title`, `version`, `region`.
- `video[].dv_profile` / `dv_compat` (D121): the Dolby Vision profile and base-layer
  compatibility id (profile 8: 1 HDR10, 2 SDR, 4 HLG) from the configuration record, only with
  `dolby_vision` in `hdr`; probes stored by workers older than D121 have neither.
- `audio[].kinds` / `subs[].kinds` (D123, `version` 2): what kind of track it is, alphabetical,
  left out when none. Audio: `alternate`, `commentary`, `description` (audio description),
  `dialogue` (dialogue-enhanced), `dub`, `karaoke`, `music` (music & effects, isolated score),
  `original`, `voiceover`. Subtitles: `bilingual`, `cc`, `commentary`, `description`,
  `easy_reader`, `forced`, `honorifics`, `sdh`, `signs`. A `cc` subtitle with codec `eia_608` /
  `eia_708` and no language is a caption channel signalled in the video stream (one with a
  language comes from an ATSC caption_service_descriptor or an MP4 caption track).
  Probes of `version` 1 have none.
- `audio[].name` / `subs[].name` (D123): the track name as the file has it (at most 64 bytes, no
  control characters), kept so the server can re-classify later; free text from peers, so
  clients should clean it before showing it (the app shows it since D131, as VLC does, without
  bidi controls).
- `pos`, `fix`, `dht_index`, `unplaced` (D128–D130): track corrections, below.
- Languages are ISO 639-2/B lowercase. Every optional field is left out when unknown.

Search filters on probe results (D122, `features` lists `probe_filters`): `SearchQuery`
`probe_languages`, `probe_subtitles`, `probe_resolutions`, `probe_video_codecs`, `probe_hdr`,
`probe_audio` (query string `probe_lang`, `probe_sub`, `probe_res`, `probe_codec`, `probe_hdr`,
`probe_audio`) and the facets `probe_language`, `probe_subtitles`, `probe_resolution`,
`probe_codec`, `probe_hdr` (with `any`), `probe_audio` in `POST /api/v1/facets`; values and
rules in docs/FILTERS.md "Probe filters". All optional: older clients send none.

Track-kind filters (D125, `features` lists `probe_kinds`): `SearchQuery` `probe_sub_kinds`,
`probe_audio_kinds`, `probe_sub_formats` (query string `probe_sub_kind`, `probe_audio_kind`,
`probe_sub_format`, comma lists or repeated) and the facets `probe_sub_kind`, `probe_audio_kind`,
`probe_sub_format`. A language and a kind of the same family match one track having both (French
+ SDH = a French SDH track) and their facets are counted that way; docs/FILTERS.md "Track
kinds". A server without `probe_kinds` ignores the fields and answers unfiltered: send them
only to a server that lists it.

File kinds (D137–D139, `features` lists `probe_file_kinds`): `SearchQuery.probe_file_kinds`
(query string `probe_file_kind`, comma list or repeated), the facet `probe_file_kind` (groups and labels of every probed file in one facet),
`FacetsRequest.sizes` (per-field size, `{"probe_file_kind": 400}`, capped at 512 for that
field and 200 for the others; `GET /api/v1/facets?field=probe_file_kind&size=400` uses the
same cap), the Stats breakdowns `file_group` / `file_kind` with `BreakdownRequest.file_group`
(docs/STATS.md), and the catalogue of names:

`GET /api/v1/probe/file-kinds` (bearer token or web session cookie, 401 without) →
`FileKindCatalogue`: every group of sniff's registry in display order, each with every label
in registry order (`misc.*` included), `name` = the label's description. The answer is the same
for the life of a server version: cache it keyed by `/health` `version`.

```json
{"groups":[
  {"id":"video","name":"Video","labels":[
    {"id":"video.mkv","name":"Matroska video","extensions":["mkv","mk3d"]},
    {"id":"video.webm","name":"WebM video","extensions":["webm","mkv"]}]},
  {"id":"exe","name":"Executables","labels":[
    {"id":"exe.pe","name":"Windows PE executable",
     "extensions":["exe","dll","sys","scr","ocx","cpl","efi"]},
    {"id":"exe.pe.dotnet","name":".NET assembly","extensions":["exe","dll"]}]}
]}
```

(Shortened: every group and label is listed.) A group value (`video`) matches any of its labels, a
label value only itself (`exe.pe` is not `exe.pe.dotnet`); every probed file counts, verified or
not (docs/FILTERS.md "File kind"). A
server without `probe_file_kinds` ignores the field and answers unfiltered: send it, the facet,
`sizes`, `file_group` and the catalogue call only to a server that lists it.

## Track corrections (D128–D130)

`features` lists `probe_corrections`. The user corrects, per audio and subtitle track, what VLC
shows: the language, the kinds, the name, a track that does not exist, and a track the probe
missed. Corrections are stored apart from the detection, survive every re-probe and even the
torrent (they apply again when it comes back), and apply everywhere: the detail's `probe`, the
stored tags, search and the facet counts (docs/PROBES.md §12, docs/FILTERS.md). Not correctable: codec, resolution, HDR.

| Route | Body | Answer |
|---|---|---|
| `POST /api/v1/torrents/{infohash}/probe/corrections` | `ProbeCorrectionRequest` | 200 `ProbeInfo` (the same object as `TorrentDetail.probe`, effective) |
| `DELETE /api/v1/torrents/{infohash}/probe/corrections/{id}` | | 200 `ProbeInfo` (undo: back to the detection) |

Request (all items or none, 1–96 items):

```json
{"device":"android","items":[
  {"file":0,"track":"sub","pos":1,"set":["lang","kinds"],"lang":"fre","kinds":["forced"]},
  {"file":0,"track":"audio","pos":0,"set":[]},
  {"file":0,"track":"audio","pos":2,"removed":true},
  {"file":0,"track":"sub","set":["lang","kinds","name"],"lang":"spa","kinds":["forced"],"name":"Español (forzados)"},
  {"id":42,"file":0,"track":"sub","set":["lang"],"lang":"cat"}
]}
```

| Field | Meaning |
|---|---|
| `file` | `ProbeFileInfo.dht_index` |
| `track` | `audio` or `sub` |
| `pos` | 0-based position in the file's detected list (`pos` of the track in the detail) |
| `set` | Which of `lang`, `kinds`, `name` the item overrides; a field not in `set` is ignored. `"lang"` with `lang` absent, null, empty or `und` means "no language"; `"name"` with `name` absent means "no name"; `"kinds"` with `kinds` absent means none |
| `removed` | "This track doesn't exist" (default false): a detected track only, with nothing else |
| `id` | Edit an added track (fields not in `set` keep their values) |
| `device` | Optional, 1–32 printable bytes, default `api` (one token for every device, so the client names itself) |

- **`pos`, no `id`**: the correction of that detected track. One already anchored there is
  updated in place (fresh snapshot of the detection, new `at`); else a new one. `set: []` (not
  `removed`) is "matches VLC": a check, no override. A value equal to the current detection is
  dropped from `set`, so saving an unchanged value is a check.
- **No `pos`, no `id`**: a track the probe missed. It needs a language, a kind or a name.
- **`id`**: an added track's language, kinds or name. A detected track's correction is changed
  with `pos`, not `id`.
- Languages go through the server's normalisation (`fr`, `fra`, `FRE` → `fre`, `mri` → `mao`)
  and must then be one of the 89 ISO 639-2/B codes the app's picker offers
  (`probe_fix::CORRECTION_LANGS`), or the track's own detected code (setting it back is a check);
  any other code (`xyz`) is `unknown language code`; kinds are the
  closed lists of the track type (above), no duplicates; names are trimmed, ≤ 64 bytes, no
  control characters, empty = none.

Errors: 400 `invalid` with the message prefixed `item {n}: ` (n 0-based) where it concerns one
item: `items: 1 to 96 per request`, `track must be "audio" or "sub"`, `no probed video file
{file}`, `no subtitle track at pos {pos} (the file has {n})`, `unknown language code "{x}"`,
`"{k}" is not a subtitle kind` / `is not an audio kind`, `duplicate kind "{k}"`, `name is longer
than 64 bytes`, `name has control characters`, `unknown field "{x}" in set`, `removed takes no
other field`, `duplicate track`, `use pos to correct a detected track`, `an added track needs a
language, a kind or a name`, `too many tracks` (32 audio / 64 subtitle tracks per file with the
added ones), `too many corrections for this torrent` (256), `device must be 1 to 32 printable
bytes`. 404 `not_found`: `unknown infohash`, `no probe for this torrent`, an unknown `id`
(`no correction {id} on this torrent`). 401 without the token. A body of the wrong shape: 422
`invalid_body`.

What the detail adds (every field defaulted, absent ones left out):

```json
"probe": {
  "version": 2, "probed_at": 1793500000, "status": "ok", "verified": true,
  "files": [{
    "index": 0, "dht_index": 0, "path": "Movie.mkv", "size": 6000000000, "label": "video.mkv",
    "description": "Matroska video", "confidence": 97, "verified": true,
    "video": {"container": "matroska",
      "audio": [
        {"codec":"eac3","channels":6,"lang":"fre","atmos":true,"pos":0,
         "fix":{"id":17,"fields":[],"at":1793500100,"by":"android"}},
        {"codec":"ac3","channels":2,"lang":"fre","kinds":["commentary"],"name":"Commentaire","pos":1,
         "fix":{"id":18,"fields":["lang","name"],"detected":{"lang":"eng","kinds":["commentary"],"name":"Commentary"},
                "at":1793500200,"by":"android"}},
        {"codec":"aac","channels":2,"lang":"eng","pos":2,
         "fix":{"id":19,"fields":[],"removed":true,"detected":{"lang":"eng"},"at":1793500300,"by":"android"}}],
      "subs": [
        {"codec":"subrip","lang":"fre","kinds":["forced"],"pos":0},
        {"codec":"","lang":"spa","kinds":["forced"],"name":"Español (forzados)",
         "fix":{"id":42,"fields":["lang","kinds","name"],"added":true,"review":true,"at":1793500400,"by":"android"}}]}
  }],
  "unplaced": [
    {"id":9,"file":0,"path":"Movie.mkv","track":"sub","pos":3,"reason":"changed",
     "was":{"codec":"hdmv_pgs_subtitle","lang":"eng","kinds":["sdh"],"name":"English SDH"},
     "fields":["kinds"],"kinds":["cc"],"at":1793400000}]
}
```

- `dht_index` (always sent): the file's index in the list of the fetched metadata, what `file` names.
- Track values are **effective**: the detection with the correction's fields replaced. `pos`
  (always set on a detected track) is its 0-based position; the app shows "Track {pos+1}" as
  VLC numbers them. An added track has no `pos` and an empty `codec`.
- `fix`: `id` (for DELETE), `fields` (overridden, order `lang`, `kinds`, `name`; always sent,
  empty for a check or a removal), `removed`, `added`, `review` (the probe changed since the
  user checked: on an anchored track its language, kinds or name differ from the snapshot; on
  an added track the probe lists another number of tracks of that type), `detected` (the
  current detection of the track: on anchored tracks with `fields` or `removed`, on checks only
  with `review`), `at` (last edit), `by` (`device`).
- `unplaced`: corrections that anchor to no current track (`reason` `changed`: the probe now
  lists other tracks and none matches what the user corrected; `file`: the file is no longer
  probed). Kept, never applied to another track; `was` is the detection they were made on (none
  for an added track); DELETE removes one.
- **Older clients** (no `probe_corrections`) see the effective values, and also the removed
  tracks: they stay in the arrays, marked only by `fix.removed`, which such a client ignores.
  An older server has no routes (404): hide the edit actions without the feature.

`StatsResponse.probe_corrections` (always present on a server with the feature, zero counts
included; definitions in docs/PROBES.md §12):

```json
"probe_corrections": {
  "tracks": 140, "checked": 92, "corrected": 41, "removed": 7, "added": 4,
  "languages": {"checked": 120, "wrong": 6, "filled": 9},
  "names_changed": 3,
  "kinds": [{"track":"sub","kind":"sdh","source":"name","checked":31,"wrong":4},
            {"track":"sub","kind":"forced","source":"flags","checked":12,"wrong":1}],
  "missed": [{"track":"sub","kind":"forced","count":3}],
  "at": 1793500000
}
```

## Web sessions (D133)

With `MAGNETAR_WEB_UI` on (the default), the web UI (docs/WEB.md) signs in once with the API
token and then uses an HttpOnly session cookie instead of the bearer token. The bearer API is
unchanged: the app and the workers send `Authorization: Bearer`.

| Route | Auth | Answer |
|---|---|---|
| `POST /api/v1/web/login` `{"token": "…"}` | none | 200 `{"csrf", "expires_at", "created_at", "ntfy"}` + `Set-Cookie`; 401 `unauthorized` ("token rejected"); 400 `invalid_body` for bad JSON; 415 when not `application/json`; 413 over 1 KiB; 403 `forbidden` when `Sec-Fetch-Site` is present and not `same-origin`/`none`; 429 `rate_limited` + `Retry-After` for a wrong token after 5 failed sign-ins in a rolling minute, server-wide. The right token always signs in (D203) |
| `GET /api/v1/web/session` | cookie | 200 `{"csrf", "expires_at", "created_at", "ntfy"}` or 401 |
| `POST /api/v1/web/logout[?all=1]` | cookie + CSRF | 204 + a clearing `Set-Cookie` (`Max-Age=0`); `all=1` ends every web session |

- Cookie: `__Host-magnetar_session=<43 base64url chars>; Path=/; HttpOnly; SameSite=Strict;
  Secure; Max-Age=2592000` (30 days), always, whatever `Host` a proxy forwards (on plain http
  to `127.0.0.1` browsers treat loopback as secure and keep it). Only that name is read. The
  server stores only sha256 of the cookie's 32 random bytes (`web_sessions`); a session ends at
  expiry, on sign-out, or when `MAGNETAR_API_TOKEN` changes.
- `ntfy`: whether a topic is configured (the `ntfy.topic` setting or `MAGNETAR_NTFY_TOPIC`), so
  the UI can say whether saved-search alerts go out. The web UI uses no browser push.
- The cookie is accepted only on the routes the web UI calls (D153): `/api/v1/search`,
  `/api/v1/facets`, `/api/v1/probe/file-kinds`, `/api/v1/stats` and `/api/v1/stats/*`,
  `/api/v1/torrents/*`, `/api/v1/media/*`, `/api/v1/graphs/*`, `/api/v1/settings/trust`,
  `/api/v1/saved-searches` and `/api/v1/saved-searches/*`. Every other route needs the bearer
  token: `/relay`, `/api/v1/worker/*`, `/api/v1/events/batch`, `/api/v1/downloads*`,
  `/api/v1/relays`, `/api/v1/trust/*`, `/api/v1/overrides/*`, and any route added later until
  it is put on the list (`web_auth::cookie_allowed`). The cookie counts only when no
  `Authorization` header is sent (a wrong bearer token is not rescued by a cookie).
- CSRF: with the cookie, every method other than GET, HEAD and OPTIONS needs
  `X-CSRF-Token: <csrf>` and a `Sec-Fetch-Site` that is absent, `same-origin` or `none`;
  otherwise 403 `{"error": "forbidden", "message": "missing or bad CSRF token"}`.
- No CORS headers anywhere: other origins cannot read answers.

### Response headers (D134)

Every API and `/health` answer carries `X-Content-Type-Options: nosniff`,
`Referrer-Policy: no-referrer`, and `Cache-Control: no-store` unless the handler set its own
(posters keep `private, max-age=…`). Web UI responses carry the full set of docs/WEB.md
(CSP with Trusted Types and the one `magnetar` policy, `X-Frame-Options: DENY`, COOP/CORP, `Permissions-Policy`,
`X-Robots-Tag: noindex`). Bodies and status codes are unchanged.

## Not in the API

- **A list of blocked or trusted publishers.** A client that wants to show one keeps its own.
- **Pinned or hidden torrents.** That is up to the client.
- **Downloads to the phone or browser.** A client hands `TorrentDetail.magnet` to a torrent app, or uses
  the server downloads above.
