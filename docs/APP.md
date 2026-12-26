# The Android app: a pure server frontend (D79–D84)

The app was rebuilt from scratch in 2026-10. It is a thin Kotlin client
of the server's REST API (docs/API.md) and nothing else: no Rust, no uniffi, no JNA, no phone
crawler, no local search engine, no downloads. It keeps the package name `app.magnetar` and
the release key in `android/keystore/`, so it installs over the old app and keeps the user's
settings (§7).

## 1. What the app does (and does not)

| Tab | Content |
|---|---|
| **Search** | Search box with instant results (search as you type); filter sheet with live facet counts (category, languages, subtitles, resolution, source, codec, HDR, audio, genre, movie/series/anime, rating, years, **Source Nostr / DHT**, and with `probe_filters` what header probes read from the files: audio/subtitle track languages, picture class, video codec, HDR, audio format incl. Atmos, D122; with `probe_kinds` also audio track kind, subtitle kind and subtitle format, D126), sort; result list (title, media line "Title (year) · rating", attributes, size, seeders, source badge Nostr / DHT / both); torrent detail (media card with poster, overview in the server's preferred language (`MAGNETAR_TMDB_LANGS`), release attributes, files, swarm with **Check now** and the seeder history chart, trust, *Open magnet* / *Copy magnet*); title page grouping the releases of one movie/series |
| **Saved** | Saved searches (stored on the server), run one, delete, per-search "notify" (to change a query, save the new search and delete the old one; the web UI can edit); hourly notifications through the server's stateless poll |
| **Stats** | Health card, breakdown charts with cross-filtering, activity series, "Where discoveries come from" and the crawl map (§15), the four network graphs: web of trust, relays and publishers, title releases (from a title page), swarm (from a detail page) |
| **Settings** | Server URL + API token + *Test connection*; trust root with **Get my key from Amber** (NIP-55 `get_public_key`) and nsec rejection; trust threshold (pushed to the server); *Show adult content*; saved-search notifications on/off; TMDB / IMDb attribution; version |

Not in the app, by decision (D79):

- **No downloads**, neither on the phone (librqbit is gone with the ffi) nor a UI for the
  server's downloads. *Open magnet* hands `TorrentDetail.magnet` to an external torrent app
  (`Intent.ACTION_VIEW`, `ActivityNotFoundException` → copy instead); *Copy magnet* copies it.
- No phone crawler, sync, or SQLite search engine. The only local data are the settings and a
  small cache of recent pages for instant display and offline viewing (§5).
- No Google services or Play libraries, no Firebase, no analytics, no voice input.
- No adult detection of its own: the server classifies (D52, D69), the app only sends the
  user's switch (§6). The adult rules are not made stricter by the client.

## 2. Architecture

- **Kotlin + Jetpack Compose + Material 3**, single activity, `navigation-compose`.
- **Coroutines / Flow**: one `ViewModel` per screen exposing a `StateFlow<UiState>`; the
  search box feeds a `MutableStateFlow<String>` that is `debounce(250 ms)` + `mapLatest`, so a
  new keystroke cancels the request in flight (§4).
- **HTTP: OkHttp**, **JSON: kotlinx.serialization** (compiler plugin), both behind one class,
  `api.MagnetarApi`. No Retrofit (one more library for ~25 endpoints that are easier to read
  as plain functions).
- **Images: no image library (D85).** Posters are one image per detail / title page; they are
  fetched with the app's own `OkHttpClient` (bearer header, same pool) plus an OkHttp HTTP disk
  cache (`cacheDir/posters`, 30 MB), which honours the server's
  `Cache-Control: private, max-age=604800` + `ETag`, decoded with `BitmapFactory` (down-sampled
  to ≤ ~600 px high) and kept in a 16 MB memory LRU. Coil 3.6.3 was planned (D80) but pulls
  `accompanist-drawablepainter`, a JetBrains Compose foundation build and OkHttp 4 for ~60
  lines of work.
- **Charts: Compose `Canvas`, no chart library (D89).** The activity series, the breakdown
  bars/donuts, the year histogram, the crawl map's world choropleth (§15) and the graphs are all
  drawn with `Canvas` (own force layout, no graph or map library). Vico 3.3.1 (Apache-2.0) was checked but not re-added (§13).
- **Background: WorkManager** for the hourly saved-search poll (§8). No foreground service.
- **Settings: `SharedPreferences`** file `settings` (the old app's file, §7), wrapped by
  `settings.SettingsStore` exposing a `StateFlow<AppSettings>`. No DataStore: it would need a
  migration of its own and buys nothing for six values.

### Libraries (D80) — versions and licences checked on Maven Central, 2026-10-27

| Library | Version | Licence (POM) | Use |
|---|---|---|---|
| `com.squareup.okhttp3:okhttp` | 5.5.1 | Apache-2.0 | HTTP client |
| `org.jetbrains.kotlinx:kotlinx-serialization-json` | 1.12.0 (built with Kotlin 2.4.10) | Apache-2.0 | JSON |
| `org.jetbrains.kotlin.plugin.serialization` (Gradle plugin) | 2.4.21 (= the Kotlin / compose plugin version) | Apache-2.0 | compiler plugin |
| `org.jetbrains.kotlinx:kotlinx-coroutines-android` | 1.11.0 | Apache-2.0 | coroutines (kept) |
| ~~`io.coil-kt.coil3:coil-compose` + `coil-network-okhttp`~~ | 3.6.3 | Apache-2.0 | **not added** (D85): posters use OkHttp's cache + `BitmapFactory` |
| ~~`com.patrykandpatrick.vico:compose-m3`~~ | 3.3.1 (POM: Apache-2.0; deps `vico:compose` 3.3.1, `material3` 1.9.0, Kotlin stdlib 2.4.10) | Apache-2.0 | **not added** (D89): the series are drawn with Compose `Canvas` |
| AndroidX: compose BOM 2026.09.00, material3, material-icons-core, core-ktx 1.19.1, activity-compose 1.13.0, lifecycle-*-compose 2.11.0, navigation-compose 2.10.2, work-runtime-ktx 2.12.0 | (kept) | Apache-2.0 | UI, navigation, background work |
| test: `org.testng:testng` | 7.12.0 | Apache-2.0 (deps: jcommander 1.83 Apache-2.0, slf4j-api 2.0.16 MIT, webjars jquery 3.7.1 MIT; guice is optional, not pulled) | unit test runner, `useTestNG()` |
| test: `com.squareup.okhttp3:mockwebserver3` | 5.5.1 | Apache-2.0 | API client tests |
| test: `org.jetbrains.kotlinx:kotlinx-coroutines-test` | 1.11.0 | Apache-2.0 | `runTest` |

Removed: `net.java.dev.jna:jna` (the ffi is gone) and `junit:junit` 4.13.2, whose POM says Eclipse
Public License 1.0 — not in the allowed licence list, so the unit tests run on TestNG. Every addition in a later stage is checked
the same way (version and licence on its Maven Central page) and listed here.

## 3. Package layout

```
android/app/src/main/java/app/magnetar/
  MagnetarApp.kt          Application: settings store, API client, channels, legacy cleanup
  MainActivity.kt         single activity, deep link magnetar://torrent/{infohash}
  Notifications.kt        channel "saved_searches" (same id as the old app)
  api/
    MagnetarApi.kt        one suspend fun per endpoint, auth, error mapping
    Models.kt             @Serializable mirrors of magnetar_core::{api,model,query} types
    StatsModels.kt        the same for the Stats, graph and crawl-map answers
    TimingListener.kt     request timing
    ApiException.kt       sealed error type the UI renders
    Http.kt               shared OkHttpClient, timeouts per request class, Call.await()
  settings/
    AppSettings.kt        the values + checks (nsec rejection, URL normalisation)
    SettingsStore.kt      SharedPreferences "settings" + migration from the old app
    Nip19.kt SettingsChecks.kt  key decoding, checks of the URL, token and key fields
  cache/PageCache.kt      recent pages and details on disk (§5)
  data/Repository.kt      settings + service + /health features + cache, shared by the screens
  api/MagnetarService.kt  the interface the view models call (a fake in the unit tests)
  work/                   SavedSearchPollWorker, SavedSearchPolling (schedule), LegacyImport, PollLogic
  ui/
    AppShell.kt           Scaffold + bottom NavigationBar (Search, Saved, Stats, Settings) + NavHost
    theme/                MagnetarTheme, ChartColors (unchanged from the old app)
    search/ detail/ title/ saved/ stats/ graph/ crawlmap/ settings/ common/
android/app/src/main/assets/world_110m.bin  world outline of the crawl map (§15)
android/app/src/test/java/app/magnetar/   JVM unit tests (no emulator needed)
android/tools/world_map.py                makes world_110m.bin from Natural Earth (§15)
android/uitest/           emulator UI test over adb (uitest.py) + its fake server (§12)
```

Routes: `search`, `saved`, `stats`, `settings` (tabs); `torrent/{infohash}`, `title/{mediaId}`,
`graph?path=`, `crawl-map` pushed on top of the current tab. The deep link `magnetar://torrent/{infohash}`
(saved-search notifications) opens the detail.

## 4. API contract, errors and timeouts

### Screen → endpoint

| Screen / action | Endpoint(s) | Feature in `/health` |
|---|---|---|
| App start, Settings *Test connection* | `GET /health` (no auth) then `GET /api/v1/settings/trust` (checks the token) | — |
| Search list, browse (empty box) | `POST /api/v1/search` (`SearchQuery`, `limit` 50, `offset` paging) | `filters` for the release filters; `origin` for the source chip and badge |
| Filter sheet counts | `POST /api/v1/facets` `{query, fields, size, sizes?}` (disjunctive; `sizes: {"probe_file_kind": 400}` only with `probe_file_kinds`) | `facet_set` |
| File kind names (D137) | `GET /api/v1/probe/file-kinds` (groups and labels, cached per `/health` `version`) | `probe_file_kinds` |
| Sort | `SearchQuery.sort` + `descending` (`rating` needs `filters`) | — |
| Torrent detail | `GET /api/v1/torrents/{infohash}` (`TorrentDetail`: magnet, files, media + poster path, trust factors, DHT info, header probe (D121)) | — |
| Track corrections (D131) | `POST /api/v1/torrents/{infohash}/probe/corrections` `{device: "android", items}`, `DELETE /api/v1/torrents/{infohash}/probe/corrections/{id}`; both answer the effective `ProbeInfo` | `probe_corrections` |
| Poster | `GET /api/v1/media/{id}/poster` (bearer, ETag) | — |
| Check now | `POST /api/v1/torrents/{infohash}/liveness` | — |
| Seeder history chart | `GET /api/v1/torrents/{infohash}/liveness-history?days=90` | `liveness_history` |
| Title page | `POST /api/v1/media/{id}/releases` (`SearchQuery` with the active filters) | `media_releases` |
| Title releases graph / swarm graph | `GET /api/v1/graphs/media/{id}`, `GET /api/v1/graphs/swarm/{infohash}` | `graphs` |
| Saved list / create / notify switch / delete | `GET /api/v1/saved-searches`, `POST`, `PUT /{id}`, `DELETE /{id}` | `PUT /{id}`: `saved_search_poll` |
| Notifications (worker) | `GET /api/v1/saved-searches/poll?since=…[&adult=1]` | `saved_search_poll` |
| Stats health | `GET /api/v1/stats/health` | `stats` |
| Stats breakdowns (cross-filter) | `POST /api/v1/stats/breakdown` `{query, fields, top}` | `stats` |
| Stats "File kinds" (D139) | `POST /api/v1/stats/breakdown` `{query, fields: ["file_group"(, "file_kind")], top: 50, file_group?}` | `probe_file_kinds` |
| Stats activity | `GET /api/v1/stats/timeseries?metric=…&bucket=hour\|day&since=` | `stats` |
| Web of trust / relays graphs | `GET /api/v1/graphs/wot`, `GET /api/v1/graphs/relays` | `graphs` |
| Stats "Where discoveries come from" | `GET /api/v1/stats/sources` | `crawl_sources` |
| Crawl map | `GET /api/v1/stats/map?layer=dht\|nostr&window=day\|all` | `crawl_map` |
| Stats "Header probes" (workers, probe backfill, your corrections) | `GET /api/v1/stats` (`workers`, `probe_backfill`, `probe_corrections` only) | `workers` |
| Settings trust root + threshold | `GET` / `PUT /api/v1/settings/trust` `{root, threshold}` | — |

A query that uses a feature-gated field (release filters, rating sort, source chips) is never
sent to a server that lacks the feature: it would ignore the field and answer unfiltered
(docs/FILTERS.md). A feature the server does not list is hidden, with a one-line "needs a newer server" where a
whole section disappears. For example, on a server without `saved_search_poll` the Saved tab
still lists, creates and deletes searches, but notifications show "needs a newer server".

### JSON rules

- `Json { ignoreUnknownKeys = true; coerceInputValues = true; explicitNulls = false;
  encodeDefaults = true }`: newer server fields are ignored, an unknown enum value (a future
  category) becomes the field's default instead of failing the page, nulls are not sent.
- Field names are the Rust names (snake_case) via `@SerialName`; Kotlin names are camelCase.
- `u64` → `Long`, `u8`/`u32` → `Int`, `f32` → `Float`; infohashes and keys are `String`.

### Auth

`Authorization: Bearer <token>` is added by an interceptor **only to requests whose scheme,
host and port are the configured server's**, so a poster or a redirect to another host never
receives the token (OkHttp also drops it on a redirect to another host). The token is never
logged: there is no logging interceptor. A token with a character that cannot go into a header
(a pasted line break, a non-ASCII character) fails the call as `Unauthorized` with a message
saying so, before anything is sent; OkHttp would otherwise throw on its dispatcher thread and
kill the app.

### Timeouts and cancellation (search must never hang the UI)

All calls share one `OkHttpClient` (connect 5 s, read 15 s, write 15 s); each request class
then sets a **call timeout** (the whole request, DNS to last byte) through `newBuilder()`,
which shares the pool and dispatcher. The class also raises the read timeout to its call
timeout, since the server sends nothing until a seed check or poll is done and a 15 s read
timeout would cut a 45 s check:

| Class | Call timeout | Endpoints |
|---|---|---|
| `SEARCH` | 10 s | search, facets, releases |
| `DETAIL` | 15 s | detail, liveness history, trust settings, saved searches, health |
| `CHECK` | 45 s | check now (trackers + DHT on the server) |
| `STATS` | 30 s | stats, graphs |
| `POLL` | 60 s | saved-search poll (worker only) |

`suspend` functions wrap `Call.enqueue` in `suspendCancellableCoroutine` and `cancel()` the
OkHttp call when the coroutine is cancelled, so a stale search (a newer keystroke, leaving the
screen) frees its connection at once. All network work runs off the main thread (OkHttp's
dispatcher); JSON decoding runs on `Dispatchers.Default`.

### Errors

`ApiException` (sealed) is what screens render:

| Case | Type | UI |
|---|---|---|
| No server URL set | `NotConfigured` | "Set your server in Settings" + button |
| 401 | `Unauthorized` | "Token rejected" → Settings |
| 404 | `NotFound` | "Not on this server" |
| 503 `search_index_unavailable` | `IndexBuilding` | "The server is building its search index" + retry; cached page if any |
| other 4xx/5xx with `{"error","message"}` | `Http(status, code, message)` | the server's message |
| call/connect/read timeout | `Timeout` | "The server did not answer in time" + retry; cached page if any |
| other `IOException` | `Network` | "Server unreachable" + retry; cached page if any |
| bad JSON | `Decode` | "Unexpected answer from the server" |

Coroutine cancellation is never turned into an error.

## 5. Cache (D83)

`cache.PageCache` (search stage): the last pages and details as the server's JSON, in
`cacheDir/pages/`, keyed by SHA-256 of (server URL, endpoint, canonical request body incl. the
adult switch). Capped at 20 MB / 500 entries, least recently used first out; Android may also
clear `cacheDir`. Use: show the cached answer immediately (marked "cached · 5 min ago"), then
replace it with the server's; offline, the cached answer stays with an "Offline" banner.
Only search pages (first page), details, title pages and Stats answers are cached; posters are
in OkHttp's HTTP cache (`cacheDir/posters`, D85). Changing the server URL or token clears the cache. Nothing in the
cache comes from anywhere but the server's answers, so it never holds what the server filtered
out (the illegal-content blocklist works on the server, docs/DHT.md §7).

## 6. Adult switch

Off by default (fresh install and migration of an old install that never set it). It is sent
as `include_adult` (`false` or `true`) on every search, facet, breakdown and releases body,
and as `adult=1` on the saved-search poll when on (left out when off). Adult torrents are hidden, never deleted
(D52, D70); turning the switch on shows them again. Selecting category `porn` in the filter
sheet also shows them (server rule). For a server without `adult_filter` (pre-D52) the app
drops `category == porn` hits from the list itself, as the old app did. Nothing else: the app
has no detection of its own and does not make the server's stricter.

## 7. Upgrade from the old app (D81)

Same `applicationId` (`app.magnetar`), same release key (`android/keystore/keystore.properties`,
read by Gradle only), `versionCode` from the workspace version (≥ the installed one), so the
APK installs over the old app and Android keeps its data directory.

**Settings** (`SettingsStore`, schema `settings_version` 0 → 1, run on every start, idempotent):

| Old key (file `settings`) | New | Notes |
|---|---|---|
| `server_url` | `server_url` | trimmed, trailing `/` removed |
| `api_token` | `api_token` | |
| `root_npub` | `root_npub` | cleared if it holds an `nsec1…`/`ncryptsec1…` (never kept) |
| `trust_threshold` | `trust_threshold` | clamped 0–100; pushed to the server on the next Settings save |
| `show_adult` | `show_adult` | default false |
| `background_sync` | `notify_saved_searches` | the old switch ran crawl + saved-search poll; it now means the poll only |
| `cache_cap_mb`, `seed_relays` | removed | phone cache and phone crawler are gone |

File `ui`, key `asked_notifications` (one-time permission prompt) is kept as is.

**Leftovers of the old app**, removed at start: the unique WorkManager works
`crawl-sync` and `crawl-sync-now` (their worker class no longer exists) and the notification
channel `downloads`. The old app's saved searches lived only in its SQLite
file `databases/magnetar.db` (table `saved_searches(name, query JSON, notify)`); they are read
once with the platform `android.database.sqlite` (no library) and created on the server
(`POST /api/v1/saved-searches`, skipping a name + query already there); only after every one
was created are `magnetar.db*` and the old `files/rqbit/` state deleted. Files the old app
downloaded (`Android/data/app.magnetar/files/Download/magnetar/`) are left alone.

## 8. Notifications (D84)

- Channel id `saved_searches` ("Saved search alerts", default importance) — the old app's id,
  so the user's per-channel choices (sound, silenced) survive. `downloads` is deleted.
- `SavedSearchPollWorker`: unique periodic work `saved-search-poll`, every **1 h**,
  constraint *network connected* (no charging / unmetered requirement: one small request per
  hour), enqueued while `notify_saved_searches` is on and the server lists
  `saved_search_poll`, cancelled otherwise.
- Watermark: the poll's `watermark`, stored in prefs file `notify` together with the server
  URL it belongs to; a different server starts with a first poll (no hits, server clock).
- One notification per saved search with new hits (InboxStyle, 5 titles, "+N more"); tap →
  `magnetar://torrent/{infohash}` of the newest hit. `POST_NOTIFICATIONS` is asked once
  (API 33+), Settings can ask again.

## 9. Theme and accessibility

- `MagnetarTheme` and `ChartColors` are the old files unchanged: Material You (dynamic) colours
  on Android 12+, the fixed indigo/red palette before; dark follows the system; charts keep the
  colour-blind-checked categorical order (D47) with separate light/dark steps.
- Every icon-only button has a `contentDescription`; chart bars and graph nodes have a text
  label and number next to them and a `semantics` description; status colours (seeded / dead
  / unknown) always come with a word. Touch targets ≥ 48 dp. Text uses `sp` and follows the
  system font scale; layouts are tested at 200 %. The search box has `ImeAction.Search`.

## 10. Build (D79)

Plain Gradle: `scripts/build-android.sh` = `./gradlew testDebugUnitTest assembleDebug assembleRelease` (or
`GRADLE_TASKS`), creating the release key on first run as before. No cargo-ndk, no NDK, no
Rust. `android/app/build.gradle.kts` still reads `versionName` from `[workspace.package]
version` in `Cargo.toml`. `crates/ffi` and `crates/uniffi-bindgen` are removed from the
workspace (nothing else used them), and with them the `uniffi` and `rusqlite` workspace
dependencies. Release builds stay unminified for now (R8 with kotlinx.serialization needs its
keep rules checked first; tracked for the final stage).

Network security config: cleartext stays permitted (the server is chosen at runtime, often an
`http://` LAN or Tailscale address), and since OkHttp is governed by this file now, the
Settings warning for `http://` to a host that is neither loopback nor Tailscale (D39) is kept.

## 11. Stages

1. Server: API complete for a thin client (D76–D78, done).
2. **This document + the skeleton** (shell, theme, API client, settings store with
   migration, unit tests).
3. **Done (D85–D87)**: search, filter sheet, detail, title page, cache, and (brought forward
   from stage 4) saved searches, the poll worker and notifications, import of the old saved
   searches. Emulator UI test (§12).
4. **Done (D89–D91)**: Stats (charts, graphs, status) and the Settings screen (§13). The
   old stages 5 (stats and graphs) and 6 (settings) were merged into it.
5. Final integration check done (D94, §14). Not done: R8 minification (keep rules for
   kotlinx.serialization unchecked), so release builds stay unminified.

## 12. Search side as built (stage 3, D85–D87)

**Search** (`ui/search`). The text box feeds `SearchViewModel.onTextChange`; every change, filter,
sort, retry or settings change becomes one `SearchRequest` in a `StateFlow`, `debounce`d by
250 ms for keystrokes and 0 ms for the rest, then `collectLatest`: a newer request cancels the
one in flight (and with it the OkHttp call), so a late answer can never replace a newer one.
Each run: the cached first page, if any, shown at once with "cached · N min ago" (read before
`/health`, so offline it does not wait for the health call to fail, D88) → `/health` (cached per
server URL) → `POST /search` → the live page replaces it (scroll kept if the first hit
is the same) and is written to the cache. Offline / timeout / index building keep the cached
page with a banner; other errors clear it. The cache key is the query as asked (every filter,
before dropping those the server lacks) with the date preset instead of the clock, so "7 days" hits the same entry tomorrow. The list stops at the server's offset cap: after 10,000 hits it says
"No more results can be listed: refine the search." (`SearchQuery.MAX_OFFSET`, D212; the footer is
**UNVERIFIED** on a phone). Rows: media line
"Title (year) · ★ 7.4 ›" (tap = title page), title, size · peers (tracker S/L, else "≈N peers"
from `best_peers`) · dead · age, attribute badges (the old ffi `badges`, now `ui/common/Labels.kt`,
checked against the Rust parser's output in `LabelsTest`), "matched in file: …", and the
source badge (trust star / DHT / both). "1,000+" when `total_is_lower_bound`. With `partial` a line above
the list says "The search index is still being built: some torrents are missing." (D217, **UNVERIFIED** on a
phone).

**Filter sheet.** Opening it (and every draft change, 300 ms debounce) asks
`POST /facets {query: draft, fields: category, origin?, language…media_kind?, probe_*?, size: 40}`. Chip
order is fixed by the first counts seen (`ChipOrder`): a value that drops to 0 keeps its place,
disabled; new values append. The adult category chip is never disabled (with the switch off its
count is 0, and picking it is how the server shows those torrents). Back and swipe-down apply
like *Show N*. Release filters need `filters`, Source chips `origin`, counts `facet_set`, the
header-probe chips `probe_filters` (D122: a heading "From the files (probed torrents only)"
with audio track, subtitle track, picture, video track, HDR (probed, with *Any HDR*) and audio
format; languages labelled from ISO 639-2/B in `Labels.kt`);
the track-kind chips need `probe_kinds` as well (D126): *Audio track kind* (Original, Dubbed,
Voice-over, Audio description, Clear dialogue, Commentary, Music only, Karaoke, Alternate mix)
after *Audio track*, *Subtitle kind* (SDH, Closed captions, Forced, Signs & songs, Commentary,
Descriptions, Honorifics, Bilingual, Easy reader) and *Subtitle format* (Text, Image, Closed
captions 608/708) after *Subtitle track*, with the one-line hint "A kind with a language means
one track: French + SDH = a French SDH track." (the server pairs a language and a kind of the
same family on one track, D125). Without `probe_kinds` the kind facets are neither asked from
`/facets` nor shown (a selected one stays visible so it can be cleared) and never sent: a D122
server would ignore them and answer unfiltered; the Stats server card then lists "track-kind
filters" under "Needs a newer server for", so a kind kept from a saved search is not dropped
without a word. A kind a newer server counts and the app does
not know reads as words ("sign_language" → "Sign language");
`SearchFilters.supportedBy` drops what the server would ignore before anything is sent.

**Dropdowns (D140).** The sheet has one compact control per filter group instead of chip lists
(`ui/search/FilterDropdown.kt`): a Material 3 `ExposedDropdownMenuBox` whose anchor is an
`OutlinedTextField` with the title as label, the selection as value ("Any", "French", "French,
+2": the first selected value in option order, then how many more), a clear × (`dd_{field}_clear`,
"Clear {Title}") and the arrow; its accessible name is "{Title}: {summary}". Order: Category,
Source, Audio language, Subtitles, Resolution, Release source, Video codec, HDR, Audio, Genre,
Type, Published (radios: a pick closes it); then the heading "From the files (probed torrents
only)" (with the track-kind hint when a kind dropdown shows) with **File kind**, Audio track,
Audio track kind, Subtitle track, Subtitle kind, Subtitle format, Picture, Video track, HDR
(probed), Audio format; rating, year, size, seeders, dead and trust stay as they were. The menu
(`ExposedDropdownMenu`, at most 360 dp tall, scrolls inside) lists `DropdownMenuItem`s with a
leading checkbox (radio for Published), the label and the live count (read as "1 234 torrents");
a tap toggles without closing; an outside tap or Back closes it and keeps the picks; one menu is
open at a time. Values, counts, the disabled rule (count 0 and not selected, never the adult
category), `ChipOrder` stability, the visibility rules and `supportedBy` are unchanged. More than
12 values (and always File kind) make the anchor editable (`PrimaryEditable`): while open it is
a search box that filters by label or code, case and accents ignored. At the top of the sheet,
"Active filters" lists every selected value as a removable chip (`filter_active_{field}_{value}`,
Published as `date`; more than 3 labels of one file-kind group are one chip,
`filter_active_probe_file_kind_{label},{label},…`, "Documents and e-books except PDF document" or
"{Group}: {n} kinds", whose × removes them all, and the File kind summary and the Stats filter
row use the same chips, `fileKindChips`, D140 C3) with *Clear all* (`filter_clear_all`; the footer keeps its own next to
*Show N*). Test tags: `dd_{field}` (the box), `dd_{field}_search` (an editable anchor),
`opt_{field}_{value}`, `opt_probe_file_kind_group_{g}`, `opt_probe_file_kind_expand_{g}`.

**File kind (D137).** What the header probes identified by content (sniff labels such as
`video.mkv`, `exe.pe.dotnet`, in 15 groups), from every probed file of a torrent, verified or
not: a probed torrent matches when any of its probed files is of a picked kind (files outside
the probed ones are not seen). Offered with `probe_file_kinds` (kept while set without it, with
"Needs a newer server", so it can be cleared; never sent then). The menu shows groups with a
tri-state checkbox (`TriStateCheckbox`: checked = the group is picked, mixed = some of its
labels are), their count and an expand button; labels (catalogue names, counts) show under an
expanded group, collapsed by default. Groups are ordered by count (catalogue order without
counts); labels show when counted or picked (every catalogue label without counts). The facet is
asked with `sizes: {"probe_file_kind": 400}` so every counted group and label arrives. Names
come from `GET /api/v1/probe/file-kinds`, fetched once per server version
(`Repository.loadFileKinds`, memory then page cache); without it a group reads as its id with a
capital, a label as its id. Selection rules (`ui/search/FileKinds.kt`, the same test vectors as
the web client in `FileKindsTest`): picking a group drops its labels; every label of a group
picked becomes the group; unticking one label of a picked group leaves its other labels picked;
the selection is lowercase, deduplicated and sorted. The search box matches a label's name, id
and extensions and the group's name; while searching, only groups with a match show, expanded.
The Status tab's server card lists "file-kind filters" under "Needs a newer server for" on a
server without `probe_file_kinds`. Tested on the JVM (`FileKindsTest`, `SearchModelTest`,
`SearchViewModelTest`, `MagnetarApiTest`, `StatsSettingsViewModelTest`); the dropdowns, the
editable anchor with the soft keyboard, TalkBack and the File kinds card are **UNVERIFIED** on
a device (`uitest/uitest.py` was moved to the dropdown tags but not run).

**Detail** (`ui/detail`): media card (2:3 poster, facts, genres, overview, IMDb, *All releases*;
asked once more after 4 s when the poster or overview is still missing, D42), attributes line,
*Open magnet* / *Copy magnet*, swarm card (*Check now* = `POST …/liveness`, then the history is
reloaded; seeders step chart drawn with Canvas from `liveness-history?days=90`, seeders =
max(tracker, DHT estimate), unanswered points skipped; when only the number of peers met while the
metadata was fetched is known, it says "3 peers known when its metadata was fetched; no seed check
has answered yet", D179), DHT card or trust card, *Detected*
card (D121: `TorrentDetail.probe`, hidden when absent; one block per probed file, named from
the shown file list by `index`: sniff description, confidence, verified / unverified, container,
duration, bitrate, video codec and profile, resolution, fps, bit depth, HDR10 / HDR10+ / HLG /
Dolby Vision with profile, audio tracks with language, channels, Atmos / DTS:X and their kinds
(D126: "English · AC-3 2.0 · commentary", "French · AAC 2.0 · audio description"; order
original, dub, voice-over, audio description, clear dialogue, commentary, music only, karaoke,
alternate mix), one line per distinct subtitle track with language, kinds and format
("Subtitle: English · SDH · PGS", "Subtitle: unknown · CC · CEA-608", identical tracks grouped
as "Subtitle: French · SRT ×2", at most 10 lines then "Subtitles: N more tracks"; kinds in the
order forced, SDH, CC, signs & songs, commentary, descriptions, honorifics, bilingual, easy
reader; unknown kinds last, as words); the track `name` the probe stores was not shown until
D131 (free text from peers; shown since, as VLC shows it, see *Track corrections* below) and v1
probes carry no kinds (tests: `ProbeFormatTest`, `SearchModelTest`,
`SearchViewModelTest`, `ScreensViewModelTest`; UNVERIFIED on a device); console platform, title, title / content id, region, version, warnings for
`suspicious_executable` and `extension_mismatch`; then status, hash-check and probe age;
ISO 639-2 names from a built-in table, `ui/detail/ProbeFormat.kt`), file tree, trackers, tags,
description, comments (the newest 500, with the number of older ones that are not shown, D216), other publishers. Cached for offline viewing.

**Track corrections** (D128–D131, docs/PROBES.md §12, docs/API.md; `ui/detail/ProbeCorrection.kt`
pure, `ProbeCard.kt` UI). Only with `probe_corrections` in `/health`; without it the card is the
D126 one above. Each probed video file then shows its container and video lines, one row per
audio track, then one per subtitle track, **instead of** the "Audio:" lines and the grouped
subtitle lines:

- Row text: "Track {pos+1} · {language or "unknown language"} · {codec}{ channels} · {Dolby Atmos /
  DTS:X} · {kinds}" for audio, "Track {pos+1} · {language} · {kinds} · {codec}" for subtitles
  (codec last, as before). `pos` is the 0-based stored position the server sends, so the number is
  VLC's (same container order; exceptions in docs/PROBES.md §12, **UNVERIFIED** per container).
  A track the user added reads "Added · …" (no codec) and is marked *added by you*. The name, when
  there is one, is a second line in quotes, without bidi controls.
- Markers: *corrected* (the fix has `fields`), *✓ matches VLC* (a check), *not in the file* (the
  row struck through: removed tracks stay in the list and leave search). A correction the probe
  changed under (`review`) adds "⚠ The probe changed since you checked this track", or, on an
  added track, "⚠ The probe now lists a different number of tracks: check this added track".
- A corrected row has *Show detected* / *Hide detected*: "Detected: …", the current detection
  (`fix.detected`) told by the same formatter.
- Each row (and its edit button, "Edit audio track 2", "Edit added subtitle track") opens the
  editor. More than 10 subtitle rows: the first 10, then *Show all N subtitle tracks*.
- Per file: *Add a track the probe missed*, and *All tracks match VLC* while a detected track has
  no correction (one `set: []` item per such track; snackbar "Marked N tracks as checked").
- Under the files: "Corrections that no longer match the probe" (`ProbeInfo.unplaced`): "Movie.mkv:
  subtitle track 4 (was English · SDH · PGS): kinds CC", or "…: the file is no longer probed",
  each with *Remove* (the DELETE).

The editor is a bottom sheet titled "Audio track N", "Subtitle track N", "Added … track" or "Add a
track the probe missed", with the hint "Compare with VLC's Audio Track / Sub Track menu: tracks
are listed in the same order.", the detection ("Detected: …", "Name in the file: “…”"), *Audio* /
*Subtitle* segmented buttons when adding, the *Language* field (a picker with *Search languages*:
"Unknown / none" first, then one ISO 639-2/B code per language sorted by English name, "French
(fre)"; a search matches the name or the code, a /T code finds its /B language), *Kind* chips in
the D126 order, *Track name (as VLC shows it)* (bidi and control characters dropped, cut to 64
UTF-8 bytes on a code-point boundary), and on a detected track *This track doesn't exist*, which
disables the other fields. Buttons: *Cancel*, *Undo correction* when the track has one (DELETE
`fix.id`), and *Save* when the draft differs from the track, *Matches VLC* when it does not and the
track has no correction, *Still correct* when it does not and the track's correction is flagged
for review (it sends the correction again; the fresh snapshot clears the warning). While a
request is in flight a swipe, a scrim tap or back does not close the sheet, so a failure keeps the
draft. An expanded subtitle list stays expanded after a save.

Request items (`itemOf`): a detected track sends `file` (`ProbeFileInfo.dht_index`, the stored DHT
index, not the shown `index`), `track`, `pos` and in `set` the fields that differ from the
**detection** (so an edit keeps the other overrides; none = a check), values from the draft; "no
language" is a null in `set`, left out of the JSON (`explicitNulls = false`), which the server
reads as none. "Doesn't exist" sends `removed: true` only. The server replaces a detected
track's row on each save. An edit of an added track sends its correction `id` and all three
fields in `set` (the server keeps a field left out of `set`, so a cleared language, kinds or
name must be in it; an absent value is none); clearing all three is no item (*Undo correction*
instead). A new added track sends neither `id` nor `pos`, and its non-empty fields. Kinds are
sent sorted.

`DetailViewModel.saveCorrections` / `undoCorrection`: while sending the sheet's buttons are
disabled under a progress bar; the answer replaces `detail.probe` and the detail cache, snackbar
"Correction saved" / "Correction removed". A detail fetch (refresh, the media retry) that
started before a correction landed keeps the corrected probe and takes the rest. A failure keeps the sheet open with its draft:
"Offline: the correction was not saved" or "Couldn't save the correction: {reason}" (the
server's 400 message). No offline queue. `canCorrect` is read after `/health`; a cached detail
keeps the edit actions when the features are known, and sending then fails with the offline
message. Tests: `ProbeCorrectionTest`, `ScreensViewModelTest` (`saving a correction replaces the
probe and the cache`, `a detail fetch from before a correction keeps the corrected probe`, `a
failed correction keeps the draft and says why`, `corrections need probe_corrections`),
`MagnetarApiTest` (`probe corrections are posted and deleted on the torrent's
probe path`). **UNVERIFIED** on a device.

**Title page** (`ui/title`): `POST /media/{id}/releases` with the Search tab's filters (no text,
sort seeders); "N search filters apply · Show all" clears them; in-page chips for season,
resolution and language group narrow the server's groups without a request.

**Saved** (`ui/saved`, `work/`): list (sorted by name), tap = run on the Search tab, delete,
notify switch (`PUT`, only with `saved_search_poll`; otherwise a "needs a newer server" banner),
create from the Search tab's star with the current text, filters, sort and adult switch. The
poll worker and the legacy import are as §7 and §8 describe.

**Emulator UI test** (`android/uitest/uitest.py`, D86): drives the debug build over adb with
`uiautomator dump` + `input` (Compose test tags are resource ids via `testTagsAsResourceId`,
also set inside the sheet, dialog and menu windows). Writes and deterministic checks go to the
bundled `fake_server.py`; `--production URL` adds read-only flows and the timing measurement.

## 13. Stats, graphs and settings as built (stage 4, D89–D91)

**Stats** (`ui/stats`): three tabs in the screen.

- *Charts*: the health card (`GET /stats/health`): seed checks as one status bar of the torrents
  checked at least once (seeded / dead / no answer, each with its number and share) and,
  **separately**, "Not checked yet: N (x % of all)", since never checked is not a result; then
  index state, relays answering, linked titles, names to parse, last crawl, and the DHT
  crawler's lines (mode, nodes, uptime, discovery rate, queue, metadata rate and success,
  stored with the adult share, blocked as a count only, queries, router ports, address class).
  Then the breakdowns (`POST /stats/breakdown`, top 10; years in a second request, top 50):
  donuts for category, resolution, movie/series/anime, Nostr/DHT; bars for the rest; a year
  histogram. **Tap** a bar, slice or year: it becomes a cross-filter (chips at the top; every
  other chart is counted again with it, its own chart is not). **Long press**: Search with that
  value plus the active cross-filters (a publisher category becomes the search text); *Search
  these* runs the chips. Requests are one flow with `collectLatest`, so a newer tap cancels the
  counts in flight. The adult switch goes into every breakdown body. Activity: one metric at a
  time (`GET /stats/timeseries`), days or hours, the DHT metrics (`dht_torrents_added`,
  `dht_hashes_seen`, `dht_fetch_ok`, `dht_fetch_fail`, `dht_blocked` as a count) when the server
  lists feature `dht`. No current server lists it, because the server itself never crawls the DHT
  (D156), so the DHT metrics and the health card's DHT crawler lines are not shown (docs/ROADMAP.md
  "DHT activity charts from worker data").
  **File kinds** (D139, with `probe_file_kinds`; tag `breakdown_file_group`): one more
  `POST /stats/breakdown {query, fields: ["file_group"], top: 50}` in a flow of its own (cached
  like the others, a newer request cancels it), bars per group (`bar_file_group_{g}`, catalogue
  names) and the line "From N probed torrents. A torrent counts once under each kind it
  contains." (N = total − missing). The arrow on a group (`file_group_open_{g}`) adds
  `file_kind` with `file_group: g` and shows its labels under the card (`bar_file_kind_{label}`);
  it opens by itself when exactly one group is cross-filtered, and only this card is counted
  again. A tap cross-filters through `probe_file_kinds` with the dropdown's group / label rules
  (the card itself is counted without it, every other chart with it); long press and *Search
  these* carry it to Search, where the File kind dropdown shows the same selection.
- *Graphs*: web of trust and relays cards; the title-releases graph opens from the title page's
  top bar and the swarm graph from the detail's swarm card (both need `graphs`). Graph screen
  (`ui/graph`): force layout off the main thread (D90), fitted to the view, pinch / drag / double
  tap to fit, tap a node for its card (*Open torrent*, *Open title*, *Copy npub*, *Copy URL*),
  *List* for the nodes as rows.
- *Status*: server (state, version, features it lacks), search index (state, searchable torrents,
  changes queued and their age, last update, size), seed checks (status bar, due now with the
  time to clear it at the last hour's pace, never checked, checked in 24 h, checks per hour,
  trackers backing off, last batch), relays and crawler, DHT crawler.

Health, breakdowns and graphs are cached (D83) and shown at once with "cached · N ago", kept
offline; the features of the last `/health` answer are cached too, so a server that is down when
the tab opens still gets the cached charts and graphs (D92). A server without `stats` gets a
one-line "older than the app" instead of the charts.

**Settings** (`ui/settings`), D91: Server (URL, token, *Test connection*), Trust (root key, *Get
my key from Amber*, threshold, *Save*), Content (*Show adult content*), Notifications
(*Saved-search alerts*, permission state, *Allow*), About (versions, TMDB / IMDb attribution).
Text fields are saved with *Save*; the switches apply at once.

**Emulator UI test** (`android/uitest`): stage 4 adds, on the fake server, the health card and
"not checked yet", tap = cross-filter (request body checked), long press = Search with the value
and the cross-filters, the activity chart, the web-of-trust graph (tap on the laid-out subject
node, then the node list), the Status tab, Settings *Test connection*, an nsec typed into the
root field (nothing of it stays), *Save* sending `PUT /settings/trust` with the hex root and the
threshold, and the adult switch reaching the charts. With `--production`: the health card,
the breakdowns and the web-of-trust graph, read-only (the Settings flow is never run there).

## 14. Final notes (integration check, D94)

- **Upgrade path proven on the emulator**: `dist/magnetar-v0.2.0.apk` installed, server URL,
  API token and trust root typed into its Settings, then `adb install -r` of the new release
  APK (same certificate, SHA-256 checked with `apksigner`; same `app.magnetar`, versionCode
  200): all three were in the new Settings screen and *Test connection* accepted the token; the
  first search answered with no setup. The trust threshold and the adult switch were left at
  their defaults in that run (the migration of both is covered by the unit tests in `SettingsStoreTest`).
- **Signing**: the build reads `android/keystore/` relative to the Gradle root. A worktree has
  no keystore (gitignored), and `scripts/build-android.sh` would then **generate a new key**,
  giving an APK that cannot update the installed app. Build release APKs from the main checkout,
  or point `android/keystore` at the main checkout's directory for the build only (what D94 did,
  link removed afterwards); never copy the key.
- **Sizes**: release APK 10.2 MB, debug 14.6 MB (old release 61.4 MB with the Rust library).
- **UI test**: `android/uitest/uitest.py` needs the debug build (it writes settings with
  `run-as`), so a debug APK replaces the release one on the emulator (different key: uninstall
  first). On a slow emulator `input text` right after a tap can lose its first character; rerun.
- **Adult content**: unchanged from D70; the app has no detection of its own and sends the
  Settings switch with every request.
- Open: R8 minification; a test on a real phone; posters (`/media/{id}/poster`) were not part of
  the integration smoke test (no TMDB token on the test server).

## 15. Where discoveries come from, and the crawl map

Two Stats additions, each shown only when `/health` lists its feature (an older server gets
neither, and the Status tab names them under "Needs a newer server for"). Both answers are
counts only: no IP address is in them, and the app never shows, stores or sends one (a top-relay
URL whose host is an IP literal is redacted to `wss://(IP address)` as it is decoded, before the
cache sees it). Both are cached per request like the other Stats answers (D83, D92) and shown
at once with "cached · N ago", kept offline with "Offline:", cleared by any other error.

**"Where discoveries come from"** (`GET /api/v1/stats/sources`, feature `crawl_sources`): a card
on the Charts tab after Activity (`ui/stats/SourcesCard.kt`, helpers in `SourcesModel.kt`).

- *DHT*: one row per route — *Sampling (BEP 51)* (`sample`), *Lookups (get_peers)* (`get_peers`,
  hashes we saw because other nodes' lookups reached us), *Announces* (`announce`) — with two
  one-hue bars, hashes seen and torrents stored, on one scale, and the conversion (stored / seen,
  one decimal under 10 %). Under it the last 48 hours as stacked columns per route (categorical
  slots in that fixed route order, legend with labels), *Seen* / *Stored*; tap a column for its
  hour and the count per route.
- *Nostr*: relays by how the server found them (`nip66` → "NIP-66 monitors", `seed` → "Seed
  list", …) as bars of relays with enabled / delivered / events / torrents written under each;
  the top relays (URL without `wss://`, events, torrents, source, answering or not, country code
  and AS organisation when known). Torrent counts per relay started at `torrents_since`, which
  the card says ("Torrents counted since …").
- *Machines*: the server and each crawl worker with *connected* / *not connected* (a status dot
  plus the word), triaged, queued, metadata fetched, stored and stored/min, seed checks.
- A **Crawl map** button when the server also lists `crawl_map`.

**Crawl map** (route `crawl-map`, `ui/crawlmap`; `GET /api/v1/stats/map`, feature `crawl_map`):
*DHT discoveries* / *Nostr relays*, *Day* (last 24 h) / *All* (since `since`), and a chip per
metric of the answer's `metrics` (DHT: hashes they gave us, torrents stored from them, nodes
heard from once per UTC day; Nostr: relays, events, torrents, placed by where the relay's host
resolves). A newer choice cancels the request in flight; another layer goes back to its first
metric. The world is a choropleth on a Compose `Canvas`: countries filled on a sequential
one-hue log scale (`ChartColors.mapLow` → `mapHigh`: darker = more in light theme, brighter =
more in dark theme), countries with no count in the neutral `mapEmpty`, a legend with the
minimum and maximum. Tap a country for its name (the phone's language), code and every metric
with its share; tap again to clear. Pinch to zoom (up to 8×), drag to move once zoomed (unzoomed,
a drag scrolls the page), double tap to reset. Below: *Top countries* and *Top networks (AS)*
(AS number and organisation, country code) with the selected metric and its share of the total,
15 rows then *Show all*, and "Location unknown: N" for the `unknown` count. When the answer says
`available: false`, a banner gives the reason — the server's geo database is off (`disabled`),
not downloaded yet (`missing`) or unreadable (`invalid`) — and whatever counts came back are
still drawn. A server without the endpoint (404) gets "This server has no crawl map".

**Attributions**, in a bar at the bottom of the map screen that never scrolls away: "IP
Geolocation by DB-IP" linking to https://db-ip.com, "CC BY 4.0" and the month of the server's
country database (`database.country_build`) when it is sent (the DB-IP Lite licence asks for a
link back on every page that shows its results); "Map: Natural Earth (public domain)".

**World outline asset**: `app/src/main/assets/world_110m.bin`, **32,137 bytes** (23,786 deflated in
the APK; the whole feature adds ≈ 170 KB to the debug APK, 14.38 → 14.55 MB). Made by `android/tools/world_map.py` (standard library only) from
Natural Earth 1:110m Admin 0 countries, public domain
(`https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_110m_admin_0_countries.geojson`,
downloaded 2026-10-27, SHA-256 `6866c877…c977f`):

```sh
python3 -I android/tools/world_map.py ne_110m_admin_0_countries.geojson android/app/src/main/assets/world_110m.bin 0.1
# 174 countries, 280 rings, 10365 -> 7716 points, 32137 bytes (tolerance 0.1 deg)
```

Rings are clipped to 58° S – 84° N (Antarctica falls out), simplified with Douglas–Peucker at
0.1°, projected equirectangular and quantised to 0.1° (3600 × 1420 units, `u16`). A country is
keyed by `ISO_A2`, else `ISO_A2_EH` (France, Norway: `ISO_A2` is -99 there), else the country IP
geolocation reports for it (N. Cyprus → CY, Somaliland → SO); features with one code are merged.
The format is in the script's header. `WorldMapAsset` reads and parses it once per process on
`Dispatchers.Default` into one even-odd `Path` per country; taps are hit-tested on the parsed
rings, not on the paths.

**Tests** (`CrawlMapTest`, `MagnetarApiTest`): both answers parse in full, with unknown fields and
with missing fields (`{}`); the map's layer / window go into the query and anything else is
refused before a request; IP-literal relay hosts are redacted; the asset parses (size under
100 KB, FR / US / NO / XK / TW present, Antarctica absent, ring and point counts sane, all points
inside the map), points of Paris, Oslo, Berlin, Brasília, Tokyo land in their country and the
Atlantic in none, a truncated or padded asset is refused; the log scale, country names (en/fr),
build month, labels and the conversion format; the Stats view model asks for sources only when
`crawl_sources` is listed (an older server: no request, no card, no button), keeps them offline
from the cache; the map view model per layer / window, metric reset, cancellation, selection,
offline cache per request, 404.


**"Header probes"** (D117, D118, docs/PROBES.md §10; `GET /api/v1/stats`, asked only when
`/health` lists `workers`): a card at the end of the Status tab (`ui/stats/ProbesCard.kt`,
helpers in `ProbesModel.kt`), left out when the answer has no `probe_backfill` (older server,
no workers) or the request fails. It shows *Probed*, *In the queue*, *Waiting / leased /
retrying* and *Closed* with one line per outcome (`closed` pairs, most first; the blank outcome the server
sends for rows closed without one shows as *unknown*), when the queue was
last filled and when the counts were taken. There is no percentage: the server keeps only the best
200,000 or so candidates in the queue (D181), which says nothing about how much is left to probe.
One block per worker follows: connected or not,
badges *discovery off* (`dht.discover: false`; an older worker sends none and discovers),
*backfill on* (`dht.backfill` present), *probes on* (`dht.probe`), the server's
`backfill_*_total` counters and the heartbeat's in-worker / fetched / no peers / failed / lease
errors. A worker name that is an IP literal is redacted on decode, as on the sources card. The
Activity chart offers `probe_backfill_dht_rows` ("Probe backfill DHT rows") only when the server
sent `probe_backfill` (an older server refuses the metric); a picked chart that is no longer
offered (another server, the counts gone) falls back to the total. Cached as `stats/fleet` like the
other Stats answers. Tests: `ProbeStatsTest`, `MagnetarApiTest` (`fleet stats …`).

**"Your corrections"** (D130, D131): the same card ends with the detector accuracy the server
counts from the user's track corrections (`probe_corrections` of `GET /api/v1/stats`; the card is
also shown without `probe_backfill` once `tracks + added > 0`): *Tracks checked*, *Matched VLC*,
*Corrected*, *Not in the file*, *Added by you*, *Languages* ("6 of 120 wrong, 9 filled in"), up to
8 kind lines in the server's order ("SDH (subtitles) from track names" → "4 of 31 wrong", "Forced
(subtitles) from file flags"; `source` `name` = the track-name classifier, anything else = file
flags) and up to 4 "… missed" lines (kinds the user added). Counted on the snapshots the server
took when each correction was made (docs/PROBES.md §12). Asked only with `workers`, like the rest
of the card. Test: `StatsFormatTest` (`correction stats lines`).

