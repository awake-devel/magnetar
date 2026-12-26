# Stats, charts and graphs (D47)

The app's **Stats** tab shows what the server's index holds, how it grows, how healthy it is,
and four interactive network graphs. Everything is computed on the server and sent as small
aggregates; the phone draws them. Offline, the tab shows the last answers it cached (D83).

## Where things are in the app

The bottom bar has four tabs since the app rebuild (D79): Search, Saved, **Stats**, Settings.
Stats has three sections (docs/APP.md §13 for the rebuilt app):

| Section | What it shows |
|---|---|
| Charts | where discoveries come from (DHT routes, relay sources, machines) with a **Crawl map** button (docs/CRAWLMAP.md); health card; breakdowns of audio languages, resolutions, categories, sources, video codecs, HDR, audio formats, genres, movies/series/anime, publisher categories, years; file kinds of the probed torrents by group with a drill-down to labels (D139, with the `probe_file_kinds` feature); activity over time |
| Graphs | web of trust, relays and publishers (a title's releases open from its title page, a torrent's swarm from its detail page) |
| Status | server (version, missing features), search index, seed-check backlog, relays and crawler, DHT crawler (the phone keeps no torrent cache any more) |

**Cross-filtering.** Tap a bar, slice or year: it becomes a filter (chip row at the top) and
every other chart is counted again with it. A chart is never filtered by its own selection,
so "French" stays one bar among the other languages while the resolution chart shows French
releases only. **Long-press** a value to open Search with it (plus the active filters);
"Search these" runs a search with all active filters. Values that are not search filters
(publisher categories) open a text search.

**Activity.** Pick a metric and hours or days; pinch to zoom, drag sideways to pan, tap or
press for a value. Counters are columns (one per hour or day, UTC buckets), gauges a line. The app
offers the DHT metrics only with the feature `dht`, which the server never lists since D156 (it does not
crawl the DHT itself): a known limitation until they are derived from worker data (docs/ROADMAP.md).

**Health.** Seed checks are one bar of the last answer of the torrents (seeded / dead / never
answered); *not checked yet* is a separate line, since it is not a result. A torrent whose metadata
was just fetched counts as seeded before its first check (docs/LIVENESS.md). These totals are
counted once an hour.

**Detail page.** The swarm card shows the seeders/leechers history (step lines, last 90 days,
D45) and a button for the swarm graph.

**Graphs.** The view is fitted to the laid-out graph (double tap fits again); detached
islands and lone nodes stay next to the main cluster (D90). *List* shows the nodes as rows.
Pinch to zoom, drag to pan, tap a node: its details (trust score and why, seeders,
relay state…) and, depending on the node, *Open torrent*, *Open title*, *Copy npub* or
*Copy URL*. Node size = weight (torrents, seeders, publishers), colour = kind (one colour per
kind in every graph), a ring around a publisher = its trust score (full ring = 100). Labels
show for the subject, big nodes, the selection and its neighbours, and all of them once zoomed
in.

**Offline / older servers.** The rebuilt app (D79) has no local index: without a server the
tab asks for one; offline it shows the last cached answers (health, breakdowns, graphs) with
their age. A server older than D47 lacks the `stats`/`graphs` features in `/health`: the app
says so. While no complete search index exists (the first build, or after damage), breakdowns
answer 503 and the app shows "The server is building its search index" (and a cached answer, if
any). A later rebuild runs beside the old index and is not noticed here.

## Colours and numbers

Categorical colours are a fixed, colour-blind-checked order (adjacent pairs ΔE ≥ 8 under CVD
simulation, ≥ 15 normal vision), with separate steps for light and dark themes
(`ui/theme/ChartColors.kt`). Donuts are used only for fields with a short fixed vocabulary
(category, resolution, movie/series/anime) and a value keeps its colour slot whatever the
filters do to its rank; everything else is one-hue bars (magnitude). Seeded/dead/no answer use
reserved status colours, always with a label. Every bar and slice has its label and number
written next to it. Numbers follow the phone's locale ("1 234 567", "12,3 k" in French).

## API

All endpoints need the bearer token. Answers are cached on the server (breakdowns 2 min,
series 1 min, health and the totals of `/api/v1/stats` 30 s, graphs 5 min, the swarm graph 30 s since
a seed check changes it). When several clients ask for the same answer at once, it is computed once
and the others wait for it (D201).

**How old a number can be.** Every writer appends its counts to a small table, and the server adds
them up every 30 s (D183): series and route counts lag by that much. The number of torrents is exact.
The ranking of the publishers is counted at most every 5 minutes, the seed-check totals once an hour,
the leases a worker holds at most every 30 s.

### `GET|POST /api/v1/stats/breakdown`

`POST` body `BreakdownRequest {query: SearchQuery, fields: [..], top, file_group}`; `GET` takes
`field=` (repeatable or comma-separated), `top=` and the search query string of
`/api/v1/search` (`lang=fr&res=1080p&cat=video&min_trust=0…`).

Fields: `language`, `subtitles`, `resolution`, `source`, `codec`, `hdr`, `audio`, `channels`,
`category`, `subcategory` (the publisher's `tcat` path), `genre`, `year`, `media_kind`,
`edition`, `format`, `group`, `file_group`, `file_kind` (D139, below), `origin` (Nostr / DHT,
D73; a torrent known from both counts under each). `top` default 10, max 50. Timeseries metrics also include the DHT series
`dht_torrents_added`, `dht_hashes_seen`, `dht_fetch_ok`, `dht_fetch_fail`, `dht_blocked`
(D74). Since D156 only `dht_torrents_added` is still written, by the statement that stores the
metadata; the other four were written by the server's own crawler, which is gone, and keep only
their history. `dht` (`DhtStats`) in `/api/v1/stats/health` and `/api/v1/stats` is always null:
workers report their DHT counters in `workers[].dht`.

```json
{"total": 501522, "computed_at": 1793000000,
 "breakdowns": [{"field": "language", "total": 501522,
   "counts": [{"value": "en", "count": 120345}, {"value": "fr", "count": 50211}],
   "other": 9120, "other_values": 41, "missing": 310200}]}
```

Each field is counted with every filter of `query` except its own (also for `category` and
the year range, which are counted in a pass of their own). Multi-valued fields (languages,
HDR, audio, genres) count a torrent once per value. `other` sums the values after the top
ones, `missing` counts torrents without any value. 503 `search_index_unavailable` while no
complete index exists (D43); the counts come from the index's facet collector, which also counts
documents without a value.

#### File kinds (D139, `features` lists `probe_file_kinds`)

`file_group` and `file_kind` count the content labels of every probed file (docs/FILTERS.md
"File kind"). Both come from the one `probe_file_kind` facet (served from one tally when both
are asked for). Counts are of **torrents**, not files: a torrent counts once under each group it
contains and once under each label, like the other multi-valued fields; file counts would be
dominated by packs. `BreakdownRequest.file_group` (`GET` `file_group=video`, `[a-z0-9_]{1,32}`,
else 400 `invalid`; part of the cache key) limits `file_kind` to one group's labels:

| Field | `counts` values | `total` | `missing` |
|---|---|---|---|
| `file_group` | groups (no dot) | counted | torrents never probed |
| `file_kind`, no `file_group` | labels (with a dot) | counted | torrents never probed |
| `file_kind`, `file_group=G` | labels starting with `G.` | counted | counted − torrents with a file of G (an unknown G: empty `counts`, `missing` = counted) |

Cross-filtering as for every field: both are counted with every filter of `query` except
`probe_file_kinds`, and the other fields are counted with it. `top`, `other`, `other_values`
as above (`top` up to 50).

```json
POST /api/v1/stats/breakdown
{"query":{"probe_file_kinds":["video"],"languages":["fr"]},"fields":["file_group","file_kind"],"top":50,"file_group":"video"}

{"total":1500000,"computed_at":1793000000,"breakdowns":[
 {"field":"file_group","total":1500000,"counts":[{"value":"video","count":66012},{"value":"subtitle","count":4021}],"other":0,"other_values":0,"missing":1412539},
 {"field":"file_kind","total":1500000,"counts":[{"value":"video.mkv","count":40110},{"value":"video.mp4","count":20022}],"other":12,"other_values":3,"missing":1433988}]}
```

(Illustrative numbers.) Probed torrents in view = `total − missing` of `file_group`.

### `GET /api/v1/stats/timeseries?metric=a,b&bucket=hour|day&since=<unix>`

| Metric | Kind | Source |
|---|---|---|
| `torrents_added` | counter | new torrents, counted by a trigger on `torrents` |
| `torrents_total` | gauge | derived: the current number of torrents minus what was added after each bucket |
| `torrents_published` | counter, per day | torrents by the day of their first listing, recomputed once a day. Torrents known only from the DHT have no such day |
| `relays_discovered` | counter | trigger on `relays` |
| `crawl_events` | counter | events stored by the relay crawler |
| `liveness_checks` | counter | seed checks, of the server and the workers |
| `db_size` | gauge | `pg_database_size`, sampled every 10 min |

Defaults: `bucket=day`; `since` = 48 h (hours) or 90 days (days), at most 31 days of hours or
10 years of days. Counter buckets without events are 0; gauge buckets without a sample are
left out. Buckets are UTC hours/days.

Storage: writers append to `counter_deltas`; the function `counters_fold()` moves the rows into
`counters` (one total per metric) and `stats_series (metric, bucket_at, value)` (one row per metric and
hour, kept 800 days; `torrents_published` holds days and is kept for ever). On a new database every
series starts empty. The import does not copy the old series (docs/SCHEMA.md "Old databases").

Per DHT route (D102): `dht_seen_sample`, `dht_seen_get_peers`, `dht_seen_announce` (hashes triaged for
the first time) and `dht_stored_sample`, `dht_stored_get_peers`, `dht_stored_announce` (torrents
stored).

`probe_backfill_dht_rows` (D118): metadata fetched again to probe a torrent that was known only from
Nostr. It is no discovery, so it is counted here and not in `dht_torrents_added`,
`dht_stored_<via>` or a worker's `stored_total`.

### `GET /api/v1/stats/sources`, `GET /api/v1/stats/map`

Where discoveries come from and the crawl map by country / network: docs/CRAWLMAP.md.

### `GET /api/v1/stats/health`

`StatsHealth {torrents, liveness: LivenessStats, search_index: SearchIndexStatus, relays:
{total, enabled, ok_24h, failing, productive}, crawler: CrawlerStatus, media_linked,
attrs_missing, computed_at}`. `attrs_missing` is always 0: the release attributes are written with the
torrent. The field stays for older apps.

### Graphs: `GET /api/v1/graphs/…`

`Graph {kind, nodes: [{id, kind, label, weight, score, detail: [..]}], edges: [{source,
target, weight, kind}], truncated, note}`; edges index into `nodes`; at most 200 nodes
(`MAX_GRAPH_NODES`), `truncated` when some were left out.

| Path | Nodes | Edges |
|---|---|---|
| `wot` | trust root, the root's follows that follow a top publisher (most such follows first), the top 100 publishers (trust score + its explanation, D18) | `follows` |
| `relays` | the top 100 publishers with a NIP-65 list, their write relays (sized by the torrents of their publishers; crawler state in the details) | `writes_to` |
| `media/{id}` | the title, its qualities, its 120 most seeded releases, their languages, release groups and seasons | `quality`, `language`, `group`, `season` |
| `swarm/{infohash}` | the torrent (seeders/leechers, best source), its trackers (state of the server's checker: answering, failing, backing off, not asked yet), the DHT (BEP 33 estimate), its publishers | `tracker`, `dht`, `published` |

Without a trust root, `wot` shows the top 150 publishers and who of them follows whom (with a
`note`). Which relay delivered an event is not recorded, so the relay graph uses the relays
publishers say they write to. Per-tracker seeder counts are not stored either (D16 keeps the
maximum over trackers), so the swarm graph shows which source gave the best answer.

404 for an unknown media or infohash; servers older than D47 also answer 404, which the
client turns into "no graph".

## Performance

Measured in October 2026 **on the old schema**: a copy of a real index (501 522 infohashes, with the
trust and relay tables), empty cache, release build, `tests/it/stats_bench.rs` (10 runs, p50 / max):

| Endpoint | p50 | max |
|---|---|---|
| breakdown, 11 fields, no filter | 21.0 ms | 23.8 ms |
| breakdown, 11 fields, `lang=fr` | 14.0 ms | 18.2 ms |
| breakdown, 11 fields, fr + 1080p + video | 12.7 ms | 13.1 ms |
| breakdown, 11 fields, text "2023" | 8.9 ms | 10.4 ms |
| timeseries, all metrics, hours / days / 10 years | 5.0 / 3.5 / 7.6 ms | 10.7 / 4.3 / 8.5 ms |
| health | 35.8 ms | 73.7 ms |
| graph `wot` (no root / most-following account as root: 109 nodes) | 6.2 / 12.3 ms | 8.4 / 13.5 ms |
| graph `relays` (103 nodes) | 4.5 ms | 6.5 ms |
| graph `media` (the title with most releases: 138 nodes, 363 edges) | 41.9 ms | 44.0 ms |
| graph `swarm` | 4.5 ms | 9.9 ms |

The breakdown runs its category pass (counted without the category filter) beside the main
pass. One earlier run, before the two passes ran side by side, had a single 238 ms outlier on
the text query (p50 11.9 ms); the bench asserts the p50 of every endpoint under 200 ms.

None of this was measured again on the new schema (**UNVERIFIED**).

On the phone, the layout (force-directed, O(n²) per step, at most 400 steps) runs on
`Dispatchers.Default` and publishes positions every 25 steps; drawing is one Canvas pass
(edges, circles, cached text layouts). Measured on the emulator only (stage 4 UI test: the
production web of trust, 107 nodes, laid out and tappable); not measured on a phone.

```
# a database of the current schema, with content; never the live one
MAGNETAR_BENCH_DATABASE_URL=postgres://user:password@127.0.0.1:5432/copy \
  cargo test --release -p magnetar-server --test it stats_bench:: -- --ignored --nocapture
```
