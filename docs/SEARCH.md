# Search index (ARCHITECTURE.md D43, D185–D190)

The server answers searches from an embedded [Tantivy](https://github.com/quickwit-oss/tantivy)
index (crate `tantivy` =0.27.0, MIT) kept next to its state. Postgres stays the source of truth: the
index is derived data and can be rebuilt at any time. It is the **only** search (D185): there is no
slower search in Postgres behind it, and no setting to turn it off. When the index fails, a search
answers 500 and a new index is built.

The phone searches its own SQLite cache (D12) offline, and the server through the API.

## Files

| What | Where |
|---|---|
| Index files | `MAGNETAR_SEARCH_INDEX_DIR`, default `<state dir>/search-index-v2` (docs/CONFIG.md) |
| Schema, analyzer, facets | `crates/server/src/search_index/schema.rs` (`VERSION`) |
| Text → query | `search_index/query.rs` |
| Filters, sorts, counts, facet counts | `search_index/collect.rs` (one pass over the matches) |
| The directory on disk | `search_index/dir.rs` |
| One index: open, write, commit | `search_index/generation.rs`; which segments are merged: `merge.rs` |
| Build / update loop | `search_index/mod.rs` |
| Postgres side (documents, change log) | `db/feed.rs`, behind the trait in `search_index/source.rs` |

In the directory:

- `index-<n>/`: one index each. The highest complete one answers. A higher one that is not complete is
  being built.
- `damaged/`: the last index that could not be read, moved aside. Deleted when a build needs the room.
- `serve.lock`: held by the one `serve` that uses the directory. It is not empty while it runs.

Nothing else in the directory is ever deleted. It may be a mount point.

## Documents

One document per torrent, known by its id in the table `torrents`. It is built from the torrent's
listings minus those of blocked publishers (`local_overrides`), and from the metadata fetched from the
DHT. The canonical listing is the one with the highest trust, then the oldest (D6). Fields:

- text (analyzer: split on non-alphanumerics, lowercase, ASCII folding, no stop words, no
  stemming): `title` (every distinct title of the torrent, canonical first, stored), `files` (the
  first 16 KiB of the file names), `description` (first 2000 characters);
- stored + fast: `created_at`, `total_size`, `file_count`, `trust` (canonical), `pow_bits`,
  `best_peers`, `category`, `media_id`, `media_year`, `media_rating`, `year`; fast only:
  `eligible_trust` (best publisher trust, 1000 for a locally trusted publisher) and `adult`; stored:
  `publisher_trust` (one per publisher), `infohash`, `event_id`, `pubkey`, `source_url`,
  `media_title`, `media_kind`, `attrs` (JSON, returned in every hit), `origin`;
- facets (keyword, fast): `f_category`, `f_category_path`, `f_media_kind`, `f_genre`, `f_year`
  from the media link shown to users (confidence ≥ 0.5, D40; `year` is the media year, else the
  year in the name); the release attributes (D44, docs/FILTERS.md): `f_language`, `f_subtitles`,
  `f_resolution`, `f_source`, `f_codec`, `f_hdr`, `f_audio`, `f_channels`, `f_edition`, `f_format`,
  `f_group`; `f_origin` (`nostr`, `dht`); and the header-probe facets below.

**DHT torrents** (D51, D73). A torrent with no unblocked listing has an empty `event_id` and `pubkey` and
trust 0. A torrent with both a listing and fetched metadata has both titles in its text, but one file list:
that of the best listing, or that of the metadata when the listing has none. `eligible_trust` is 1000 when the metadata was fetched, so DHT results pass any `min_trust`.

**Adult** (D52, D70): 1 when the canonical category is `porn`, or when the DHT classifier says `porn`.

**Header probes** (D122, D125, D137): `f_probe_language`, `f_probe_subtitles`, `f_probe_resolution`,
`f_probe_codec`, `f_probe_hdr`, `f_probe_audio`, `f_probe_sub_kind`, `f_probe_audio_kind`,
`f_probe_sub_format`, `f_probe_file_kind`, from `probes.tags` (docs/FILTERS.md "Probe filters"). Two
internal facets, `f_probe_sub_pair` and `f_probe_audio_pair` (tags `sp:{lang}:{kind}`,
`ap:{lang}:{kind}`), hold the language and kind of one track. A language filter with a kind filter of
the same family becomes one any-of filter on the pair facet (`probes::search_filters`). Facet counts
are then **projected** (`collect::Project`): the language facet (or the kind facet) of that family is
counted on the pair column, each pair value `{l}:{k}` counting as `l` when `k` is a wanted kind (as `k`
when `l` is a wanted language), at most once per document, over the documents passing every filter
except the pair filter. With only one side set, the other side's facet is projected the same way on
that side's values. That is the D44 disjunctive rule on single tracks: a chip's count is what picking
it as well returns.

**Seed counts** (D190). The document holds one number, `best_peers`: the larger of the tracker's seeders
and the DHT estimate, as the index was last told. It drives the seeders sort, `min_seeders`, `hide_dead`
and the D76 rule below. The index is told again only when the count moves for good (known or not, zero
or not, or by more than 25 % and more than 5), so most seed checks rewrite no document. The counts
shown in a result always come from Postgres.

## Open

`serve` opens the index before it listens. It **refuses to start**, with the path and the reason, when it
cannot use the directory: other files and no index in it, no permission, read-only, a file in its place,
or another `serve` that holds the lock (D187).

A new index is built when there is none, or when the one there

- is damaged (it goes to `damaged/`);
- was made for another database (`app_state` holds the id) or another `VERSION`;
- missed changes, or knows changes the database does not: the directory or the database was restored
  from a backup.

Each commit records the highest change it covers. The database keeps two marks (D189): `search_intent`,
written to disk before the commit, and `search_applied`, written after it. A crash between them leaves the
changes queued, and they are applied again. Nothing is rebuilt.

After a crash all index files are checked before they are used, because some damage makes Tantivy abort
the process.

## Build

A new index is built **beside** the old one, which goes on answering and following the changes (D186). The
commit that completes the new one is the switch. The old one is deleted after it.

- The walk goes from the newest torrent to the oldest, 4 queries of 2,000 torrents at once. The first
  commit comes after 16,000 torrents, each later one doubles, up to every 200,000. Each records its
  place, so a restart goes on from there.
- When no old index can answer (the first start, or it is damaged), searches get the part that is
  ready. Such a page has `partial: true`, and the web page and the app say so (D217). Facets and breakdowns answer 503 meanwhile, because their
  counts would be wrong. Saved-search notifications wait too.
- An old index that missed changes answers too: what was blocked since is taken out first, and it is
  marked partial.
- A build needs free disk space: for each missing torrent 1.5 times the bytes per document of the old
  index (1 KiB without one), plus 256 MiB. Without the room it is refused and the old index stays. With
  nothing to search at all, `serve` does not start. A running build stops when less than 256 MiB are
  free.
- A database read of a build that fails for a passing reason (no free connection, a lock or a statement
  timeout, a lost connection) is made again after 1, 4 and 10 seconds before the try is given up.
- A build that failed is tried again after 1 minute. The pause doubles, up to 1 hour, while the tries get
  nowhere. A try that committed more of the walk starts it again at 1 minute.

`GET /api/v1/stats` → `search_index`: `state` (`ready`, `building`, `error` = the build stopped and will be
tried again), `coverage` (`all`, `part`), `reason`, `docs`, `build_done`, `build_total`, `pending` (changes
waiting), `lag_secs`, `bytes`, `last_commit`, `error` (why the build stopped, or else why the last pass over
the changes failed; gone after the next good one).

Time: 68 s for 514,285 generated torrents with titles only, in a debug build. On real data
**UNVERIFIED**; the old build took about 35 s for 462,000.

## Updates

- Statement triggers append the id of every torrent touched by a write to `torrents`, `listings`,
  `torrent_media`, `media` (only when kind, title, year, rating or genres change), `probes` and
  `local_overrides` to `search_changes`, an append-only log. Seed counts are the exception: the
  statement that stores a check writes the log itself, only when the count moved.
- Changes are applied **once a minute** (`MAGNETAR_SEARCH_COMMIT_SECS`, 1 to 3600, default 60), or as soon
  as 5,000 wait (looked at every 5 s). An edit of the owner (a block or trust override, a track
  correction) wakes the loop at once, newest first (D188). So does a commit that blocked a torrent
  which was already stored (D215).
- One pass reads up to 5,000 changes, loads those torrents, replaces their documents in one commit
  (absent = deleted), then deletes exactly the log rows it read. A row that commits late with a lower id
  is simply read on the next pass. Changes made while no server runs wait in the log.
- A pass writes nothing when less than 64 MiB of disk are free. The changes wait, blocks included, and
  `error` in the stats says why.
- The probe facets hold **effective** values (D129): `probes.tags` is built from the detection with the
  owner's track corrections applied (docs/PROBES.md §12), by the probe writer and by every correction.
- **Segments**: a merge policy caps segments at 1/16 of the index (at least 200,000 documents), so broad
  queries use all search threads (processors − 2, at most 16). One thread writes outside a build, so a
  commit makes one segment. A segment with more than 30 % deleted documents is rewritten, at most one
  per pass. In a simulated two weeks this kept deleted documents under 25 %. **UNVERIFIED** on a real
  index.
- As many searches run at once as there are processors (at least 4); the others wait their turn.

The log line `couldn't find segment in SegmentManager` of Tantivy is harmless: a merge finished after its
segments were gone, and its result is dropped.

## Changing the schema

Raise `VERSION` in `schema.rs` on any change to the fields, the analyzer or the contents of a document. The
next start then builds a new index while the old one answers: a facet the old one lacks matches nothing.
A changed **analyzer** also needs another name in `TOKENIZER`, or queries on the old index are split in
the new way.

**Going back to a version before the rebuild:** it does not know the `index-<n>/` layout. It uses another
directory by default (`search-index`), so nothing is to be done. If you set `MAGNETAR_SEARCH_INDEX_DIR`
yourself, give it another path.

## Query

- Every word must match (title, file names or description). Per word: exact term with BM25,
  boosts title 3 > files 1.5 > description 0.6; the last word also as a prefix from 3 letters
  (constant score; descriptions from 4); fuzzy matching (Levenshtein, transposition = 1) at
  distance 1 from 5 letters and 2 from 8, on titles only, never on words containing digits
  (`s01e02` must not find `s01e01`, nor `2019` find `2018`), and not for a word already found as
  is in max(50, documents / 10 000) titles (`complete`, `french`: expanding those cost tens of
  milliseconds at 3 M documents and only added near-misses). A fuzzy match scores below an exact
  one, so a title holding the typo itself ranks first.
- Documents whose title holds every word get a flat +10 000, so title hits always rank above
  file-only and description-only hits; ties go to the newest.
- Adult documents are left out unless `include_adult` is set or `categories` selects `porn`
  (D52; query string `adult=1`).
- **Empty-query browse and the DHT** (D76): with no text (no words and no media token) and no source
  filter (`origins` empty, or both values), a **DHT-only** torrent (no listing) is listed only when peers
  are known (`best_peers` > 0; unknown or 0 → left out). A torrent whose metadata was just fetched
  counts: peers have served it, and their number is stored with it (D179). Any sort and any other filter
  keep the rule, except a header-probe filter (D122): it turns the rule off, since probed torrents are
  DHT finds whose peers sent pieces. Not affected: torrents with a listing, every text search, `media:`
  and `imdb:` tokens (title pages), and the explicit **DHT** chip (`origin=dht`), which lists every DHT
  result. The browse sheet's facet counts follow the list; Stats breakdowns (`/api/v1/stats/breakdown`)
  do not (they describe the catalogue). `Health.features`: `browse_checked_dht`. Test:
  `tests/it/dht_search_pg.rs`.
- Filters (`categories`, size range, `since`/`until`, `min_trust` incl. local trust overrides,
  `hide_dead`, `min_seeders`, media tokens such as `imdb:tt…` resolved to a media id through
  Postgres) and sorts (relevance, date, size, seeders, both directions, unknown last) run in one
  collector over fast columns. It counts every match, so `total` is exact.
- `hide_dead` leaves out torrents whose last answer was zero peers, however old that answer is. A
  torrent that was never answered is kept.
- `matched_file`: for hits whose title does not hold every word and that matched a word in a file
  name (one posting seek per hit), the file whose name matches the words best: exact > prefix >
  fuzzy per word, then the shorter path, among the first 1000 paths (one Postgres query per page,
  scored on a blocking thread).
- Date, size and category bounds apply to the canonical listing (what the result shows), not to any
  listing of the torrent. When the canonical listing is below `min_trust` but another publisher is
  trusted locally, the result still shows the canonical one. `rank` is the BM25 score (+10 000), not a
  0–1 value.

## Counts

The index counts exactly. `SearchPage.total_is_lower_bound` is true only together with `partial`: the index
does not hold every torrent yet.

## Facets

`GET /api/v1/facets?field=<name>&size=<n>&<search parameters>` → `FacetsResponse { field,
total, counts: [{value, count}] }`, most frequent first, over the results of the search
parameters (same parsing as `/api/v1/search`). Names: `category`, `category_path`,
`media_kind`, `genre`, `year`, and the D44 attributes `language`, `subtitles`, `resolution`,
`source`, `codec`, `hdr`, `audio`, `channels`, `edition`, `format`, `group`, the probe facets
(docs/FILTERS.md, `probe_file_kind` since D137). 400 for an unknown
name, 503 `search_index_unavailable` while no complete index answers, so the app hides facet UI
then. `POST /api/v1/facets` (D44) counts several at once over a
JSON `SearchQuery`; every facet is counted without its own filter (docs/FILTERS.md). `size`
applies to every field (at most 200); `sizes` (D137) overrides it per field, and
`probe_file_kind` may return up to 512 values.

## Benchmark (2026-10-26, on the old schema)

One laptop: 12 threads, NVMe, Postgres 18 in Docker. Data: a copy of a real index (466 870 events, 462 380
torrents, 34 525 seed counts, 131 003 media links), inflated ×7 with derived infohashes and
release-name variations of every title: 3 268 090 events, **3 236 660 torrents**, 18 GB in Postgres. Measured
with `tests/it/search_bench.rs` (`--release`), times taken around the whole search (index query + media
token lookup + matched-file query), 25 runs per query after one warm-up run.

The query code is the same today. The build and the updates are not: a change now shows within a minute,
and the size and build time were not measured again on real data.

| | |
|---|---|
| Full build | 3 236 660 documents in 221–269 s (12 000–14 700 docs/s; 4 document queries in flight, 4 writer threads); production size (462 k) ≈ 35 s |
| Index on disk | 2.2 GB, 32 segments (≈ 0.7 KiB per infohash; production size ≈ 320 MB) |
| Memory | process opening the built index: 38 MB anonymous after the query run, plus 655 MB of mapped index pages (page cache, reclaimable); while building: 1.2 GB peak RSS, of which ~680 MB anonymous (writer arenas, merges, row batches) |
| Update | one changed torrent → 0.2–0.35 s for one pass (log read + reload + commit + reader reload; 1.2 s once, under merge load right after the build) |
| Throughput | 8 concurrent clients, 296 queries in 7.2–7.5 s (40–41 queries/s) |

Latency, index already built (`MAGNETAR_BENCH_INDEX_DIR` reused, so the process did not build;
ms):

| query | p50 | p95 | max | total |
|---|---|---|---|---|
| browse `""` (date) | 15.6 | 19.9 | 20.4 | 3 236 660 |
| 1 letter `a` / `e` | 26.1 / 5.2 | 29.1 / 5.8 | 30.1 / 5.9 | 2 120 750 / 283 987 |
| 2 letters `th` / `le` | 1.7 / 18.9 | 2.3 / 20.9 | 2.3 / 21.2 | 27 398 / 1 241 386 |
| 3-letter prefix `the` / `one` | 31.8 / 9.1 | 36.6 / 10.8 | 40.6 / 11.2 | 1 005 264 / 135 623 |
| common `1080p` | 51.6 | 56.0 | 59.1 | 1 719 046 |
| common `french` / `multi` / `x265` | 26.9 / 28.8 / 17.8 | 28.7 / 30.7 / 21.0 | 28.8 / 30.8 / 23.8 | 808 053 / 813 015 / 391 964 |
| rare `chernobyl` / `documentaire` (both expanded with distance 2) | 49.8 / 49.4 | 54.2 / 50.4 | 61.8 / 50.7 | 840 / 50 876 |
| `the lord of the rings` / `game of thrones s01` / `lord rings 1080p` | 13.9 / 15.4 / 25.0 | 14.5 / 15.8 / 27.9 | 14.7 / 15.9 / 28.1 | 1 596 / 259 / 813 |
| typo `interstelar` / `matirx` / `ubuntoo` | 49.3 / 21.3 / 12.0 | 52.2 / 21.8 / 12.4 | 53.2 / 21.9 / 12.5 | 210 / 448 / 0 |
| 9 words `the lord of the rings complete integrale 1080p multi` | 27.2 | 29.4 | 33.6 | 0 |
| sorts: date, size, seeders × asc/desc, with `french` and browse (12 queries) | 18.0–42.7 | 19.3–54.0 | 20.2–57.5 | |
| filters (categories, ≥ 1 GiB, hide dead, ≥ 5 seeders, 1 year) `1080p` / browse | 61.6 / 34.5 | 69.7 / 40.2 | 71.3 / 41.5 | 39 253 / 47 887 |
| `min_trust` 20, browse / seeders `french` | 20.8 / 31.7 | 22.2 / 38.2 | 22.5 / 40.5 | 943 999 / 274 725 |
| page 10 (offset 180) | 18.1 | 21.6 | 21.7 | |
| **all 37 queries × 25 runs** | **26.2** | **51.6** | **71.3** | |
| facets `category` / `genre` (`french`) / `year`, one run | 11.7 / 20.0 / 18.9 | | | |

In the run that built the index in the same process (merges still running): p50 28.1 ms, p95
57.4 ms, max 76.0 ms. Before the merge-policy cap, the fuzzy gating and the matched-file
changes, the same set had p95 103–116 ms and maxima of 220 ms (the 9-word query, two words
expanded at distance 2 over titles and file names) and 139 ms (size sort over `french`, which
spent its time reading 5000-file lists of description-only hits for the matched-file line).

The search in Postgres that the index replaced, on the same 3.2 M rows (count capped at 1000, one run
each): `a` 33.9 s, `1080p` 129 s, `the lord of the rings` 2.2 s, `interstelar` 0.7 s, seeders sort over
`french` 138 s. That is why it is gone.

To run the benchmark on a database of your own (a copy, never the live one: it changes a title):

```sh
MAGNETAR_BENCH_DATABASE_URL=postgres://user:password@127.0.0.1:5432/copy \
MAGNETAR_BENCH_INDEX_DIR=$PWD/target/bench-index \
  cargo test --release -p magnetar-server --test it search_bench:: -- --ignored --nocapture
```

`tests/it/search_index.rs::latency_bounds_in_memory` runs the same query mix over 20 000 synthetic
documents in every `cargo test` (bound 1.5 s per query in debug builds, 150 ms in release: it
only catches pathologies such as an unbounded prefix expansion).
