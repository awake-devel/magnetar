# Database schema

Postgres 18 holds everything the server knows. The schema is
`crates/server/migrations/20270101000000_schema.sql` plus the migrations after it. The comments in the
database are the reference for each table and index (`\d+ torrents` in `psql`). This page gives the
overview, the rules that keep the schema standard, how to add a migration, and what happens to older
databases. Decisions: D163 to D213 in ARCHITECTURE.md. Measurements: docs/BASELINE.md.

## The shape in five lines

- `torrents` is the hub: one row per infohash, whatever the source, with a small id that grows with time.
- `listings` is what a publisher says about a torrent, one row per Nostr event. It also says where a
  torrent comes from.
- `torrent_files` is the only copy of file names. `liveness` is the seed state and its schedule.
- `dht_seen` holds hashes that did not become a torrent.
- `search_changes` tells the search index what to rewrite. Postgres never searches text.

## The tables

Every table comment starts with a class, which says what losing the table would mean.

| Class | Meaning | Tables |
|---|---|---|
| `[user]` | Choices of the owner, or what must never be lost. A commit waits for the disk | `settings`, `local_overrides`, `saved_searches`, `web_sessions`, `probe_corrections`, `blocked_infohashes`, `blocked_events` |
| `[crawl]` | Collected; could be collected again, slowly | `torrents`, `torrent_files`, `listings`, `events`, `replaceable_heads`, `comments`, `reports`, `profiles`, `follows`, `mutes`, `relays`, `relay_lists`, `relay_list_meta`, `dht_seen`, `liveness`, `liveness_history`, `probes` |
| `[queue]` | Work to do, deleted by the reader | `search_changes`, `counter_deltas`, `liveness_leases`, `probe_queue`, `enrich_retry` |
| `[cache]` | Computed or downloaded again by the program | `trust_cache`, `counters`, `stats_series`, `media`, `media_extra`, `torrent_media`, `enrich_id_pairs`, `imdb_titles`, `imdb_names`, `imdb_episodes`, `anime_entries`, `anime_mappings`, `geo_counts_hourly`, `geo_counts_total`, `geo_as_names` |
| `[state]` | Where the program is | `app_state`, `jobs`, `cursors`, `sources`, `imdb_datasets`, `anime_datasets` |

`relays` also holds choices of the owner: relays added or switched off by hand.

Three more things to know:

- **The name shown** of a torrent is its best listing (highest trust, then oldest) of a publisher that is
  not blocked, else the name in its info dict. The view `torrent_rows` gives every name a torrent goes by.
- **The info dict** (fetched from peers and checked against the infohash) fills columns of `torrents`, all
  of them or none. File lists are stored once per different list: `variant` 0 comes from the dict, 1 and
  up are lists that publishers claim.
- **`jobs`** keeps the place of background work. A *walk* goes once over the existing torrents, for
  example after a new classifier version, and costs one read when it is finished. A *follower* passes each
  new torrent once, 2 minutes after it was stored (D167).

## Rules

**Checked by** says how a rule is kept:

- **catalogue**: a query over `pg_catalog` that must return no row. The queries are in
  `crates/server/tests/it/schema_rules.sql`, labelled `R1` to `R14`, and `schema_rules.rs` runs them on a
  freshly migrated schema; other tests run them again after an IMDb import.
- **file**: a test that reads the text of the migration files or of the source.
- **test**: a behaviour test.
- **review**: no program can judge it.

| | Rule | Checked by |
|---|---|---|
| **Names** | | |
| 1 | `snake_case`. Tables are plural, except what is not a list (`dht_seen`, `liveness`). Indexes end in `_idx`, unique constraints in `_key`, triggers are named `table_after_event`. | catalogue R1 (endings) |
| 2 | Every table comment starts with its class and says what a row is. Every index that is not a constraint has a comment naming the query it serves. No reader, no index. | catalogue R2 (presence); review (truth) |
| **Keys and types** | | |
| 3 | Every table has a primary key. Exception: `imdb_names`, which is loaded by COPY and replaced as a whole. | catalogue R3 |
| 4 | A per-torrent table is keyed by `torrent_id bigint`, first in its key. `infohash` exists only in `torrents`, `dht_seen`, `blocked_infohashes` and `probe_corrections`. The id never leaves the server. | catalogue R3; review (the id) |
| 5 | Generated ids are `bigint GENERATED ALWAYS AS IDENTITY`, never `serial`. | catalogue R6 |
| 6 | Hashes, event ids and public keys are `bytea` with a length check (20 or 32). Hex exists only in the API and the worker protocol. | catalogue R4 |
| 7 | Our own clock is `timestamptz`, in a column ending in `_at` or `_until`. A time signed by someone else is `bigint` seconds, in a column ending in `_unix`: return it unchanged, never schedule with it. | catalogue R5 |
| 8 | A closed set of values is `text` + `CHECK`. In `dht_seen`, `liveness`, `probe_queue`, `enrich_*` and `imdb_names` it is a `smallint` + `CHECK`, with the meaning in the column comment. No ENUM type: a value cannot be removed from one. | catalogue R6, R7 |
| 9 | No `json`, `varchar`, `char(n)` or `money`. | catalogue R6 |
| **Nulls** | | |
| 10 | NULL means "not known", and the comment says so when it means anything else. Text and numbers that always exist are `NOT NULL`. Arrays and booleans are always `NOT NULL` (empty array, false). Exception: `relays.supports_neg` (not tried). | catalogue R8 (arrays, booleans); review (the rest) |
| 11 | Columns that are only valid together have a named `CHECK`. | review |
| **Foreign keys** | | |
| 12 | A crawl table references its parent with `ON DELETE CASCADE`, and the child column has an index that starts with it. Exceptions: `sources` (never deleted); `search_changes` and `liveness_history` have no key, because they must outlive the torrent. | catalogue R9 |
| 13 | A `[user]` table never references a crawl table. The crawl data can then be reset without losing the owner's choices. | catalogue R9 |
| **Triggers and counters** | | |
| 14 | A trigger is `AFTER`, per statement, and only appends to `search_changes` or `counter_deltas`. One more task is allowed: removing a torrent that has neither a dict nor a listing. A trigger never updates a row. | catalogue R10 (tables, timing, no `UPDATE`) |
| 15 | A counter that several writers share is never updated in place: they append to `counter_deltas`, and only `counters_fold()` (and the import, once) writes `counters`. A total with **one** writer task that adds up in memory may be updated: `geo_counts_hourly`, `geo_counts_total`, `relays.events_found`, `relays.torrents_found`. No other exception. | file (searches the Rust source for writes to `counters`); review (the list) |
| 16 | A seed check queues a search change only when `peers_moved()` says so, never through a trigger. "Still dead" writes nothing to the index. | catalogue R10 (no trigger on `liveness`); test |
| **Queues and jobs** | | |
| 17 | A queue row is deleted by the reader that did the work, by its id or its unchanged `due_at`. Never by a range of ids: a smaller id can commit later. | test |
| 18 | A queue table has its own autovacuum settings. Exception: `liveness_leases`, a few dozen rows. | catalogue R12 |
| 19 | A walk over a table keeps its place in `jobs`. A finished walk costs one read at start. | test |
| 20 | Code that follows `torrents.id` stops before the first row younger than 2 minutes (`added_at`), and every writer has `transaction_timeout = 60s`: ids are given out before commit. An id is passed once, so whoever changes what a follower looked at queues the torrent again (`enrich_retry`). | test |
| 21 | Crawl writes are one statement per kind of row per batch. Row by row only as the fallback after a row-level error. | review |
| 21a | **Locks in key order**, for `UPDATE` and `DELETE` too: an `INSERT` is sorted; an `UPDATE` or `DELETE` of several rows first locks them in a `MATERIALIZED` CTE with `ORDER BY key FOR UPDATE`. `UPDATE ... FROM` alone locks in join order. A cleaner uses `SKIP LOCKED`. After a deadlock (SQLSTATE 40P01) the batch is repeated once. | test (overlapping batches of torrents, dicts, Nostr pages and seed checks) |
| 21b | **Lock, then look.** A decision about rows another transaction may add or change is made in a second statement, after the lock. All transactions are READ COMMITTED: only a new statement sees what the lock waited for. Where there is no row to lock yet, an advisory lock does it: storing info dicts takes it shared, blocking hashes takes it alone (D174). | test (two connections) |
| 21c | A transaction that joins arrays of parameters calls `plan_for_arrays` first. From the sixth run Postgres may otherwise use a plan made for arrays of ten elements (D175). | review |
| **Growth** | | |
| 22 | Every table comment has a `Retention:`. A queue may say who empties it instead. | catalogue R2 |
| 23 | History is partitioned and dropped by partition, never deleted by row. `liveness_history`: one partition per week, 13 weeks. | review |
| 24 | `dht_seen` has only its primary key, so its status changes write no index: keep it so. `liveness` has two indexes, and a check always writes both, because `due_at` is indexed; a third would add one write to every check. Both have `fillfactor = 85`. | catalogue R13 |
| **JSONB and UNLOGGED** | | |
| 25 | JSONB is for documents read as a whole (`attrs`, `files`, `factors`, `query`, `doc`). A field used in `WHERE`, `ORDER BY` or a join becomes a column. The top type is checked. | review |
| 26 | No UNLOGGED table: a crash empties it, and nothing notices. Staging tables that are swapped in are logged too, because the swap keeps the property. | catalogue R11, also after an IMDb import |
| **Durability** | | |
| 27 | Each kind of connection has its settings ([below](#connections)). | test |
| 27a | One `serve` or `import` per database (D202, [below](#one-program-at-a-time)). A maintenance connection never inserts into `torrents` while a follower runs: rule 20 needs the 60 s limit. | test; review |
| 28 | Always synchronous: `[user]` tables, both block lists, and `search_intent`. The indexer loads the documents, writes `search_intent`, commits the index, then deletes the ids it applied and writes `search_applied` in one transaction. The synchronous write also flushes every commit the documents were read from, so the index is never ahead of the database. **Only `search_applied` is compared with the index at start.** An intent above it is a crash in between: the ids are still queued and are applied again (D189). | test |
| 29 | A backup needs at least the `[user]` tables and the relays the owner added or switched off. `scripts/backup.sh` dumps the whole database. | review |

### Connections

`MAGNETAR_DB_POOL` (10) is the total of both pools: half each, at least 2 (D165).

| Connections | For | Settings |
|---|---|---|
| pool `user` | the API, and everything the owner decides | commits wait for the disk; `statement_timeout` 15 s. A write lifts that limit and waits at most 15 s for a lock. Postgres looks every second whether the client is still there, so a read that was given up stops (D200) |
| pool `crawl` | data that can be fetched again | commits do not wait for the disk (a crash of Postgres can lose the last second); `lock_timeout` 5 s, `transaction_timeout` 60 s |
| maintenance, single connections | migrations, the IMDb import, partitions, the lock of the running program | commits wait for the disk; `lock_timeout` 5 s, no limit on a statement or transaction, `maintenance_work_mem` 256 MB; slow statements are not logged. As in the pool `user`, Postgres looks every second whether the program is still there, so a stopped one gives its locks back (D225) |
| import of an older database | `magnetar-server import` | as maintenance, with the triggers for counters and the search index silent (it does both itself, at its end) |
| the older database | read by the import | read-only, enforced by Postgres |

### One program at a time

`serve` and `import` hold the same advisory lock for as long as they run, on a connection of its own. The
second one says who holds it and ends: `serve` with exit code 1, `import` with 2. The lock is looked at
every 10 s and taken again after a restart of Postgres. When another program really took it, `serve`
stops. The lock belongs to one schema, not to the whole database.

## Adding a migration

A migration runs at start, on a database that is in use and may hold 10 million torrents. The numbers are
the ones the test `the_files_follow_the_rules` prints.

1. **Append only.** A file that was merged is never edited. `migrations/CHECKSUMS` lists the sha256 of each
   file (`sha256sum -c CHECKSUMS`); a changed or missing line fails the tests, and a file that is
   not listed stops the build (D221).
2. **Number:** `YYYYMMDDHHMMSS_what_changes.sql`, UTC, above every number on `main` when it is merged. If
   another branch was merged first, rename yours.
3. **First statement:** `SET LOCAL lock_timeout = '5s';`. If the lock is not free, the start fails and is
   tried again. It never blocks the others.
4. **No table rewrite.** Allowed: a new table; a new nullable column; a new column with a constant default.
   Refused on a table with data: `ALTER COLUMN ... TYPE`; a new column with an identity, a stored generated
   value, a default computed for each row, or `NOT NULL` without a default; `SET LOGGED`, `SET UNLOGGED`,
   `SET TABLESPACE`, `VACUUM`, `CLUSTER`.
5. **No long lock.**
   - Add a `CHECK`, a foreign key or a `NOT NULL` constraint as `NOT VALID`, on its own and not inside `ADD
     COLUMN`, and `VALIDATE CONSTRAINT` in the next file. `ALTER COLUMN ... SET NOT NULL` is refused.
   - Create an index on an existing table with `CREATE INDEX CONCURRENTLY name ON ...`, the only statement of
     a file whose first line is `-- no-transaction`. Point 3 does not apply to that file. Never `IF NOT
     EXISTS`: it accepts a half-built index.
   - A `UNIQUE` or `PRIMARY KEY` constraint uses an index built that way (`ADD CONSTRAINT ... USING INDEX`).
6. **No backfill.** No `UPDATE`, `DELETE`, `TRUNCATE`, `MERGE`, `WITH` or `DO` as a statement. Write a job:
   small batches by id, its place in `jobs`. Readers accept both forms until it is done. A small, bounded
   change is let through by a line `-- allowed: <reason>` just above the statement.
7. **Removing takes two releases:** first the code stops using the column, then a migration drops it.
8. **Update the comments** of what changed, and add a decision row to ARCHITECTURE.md.

A table made in the same file is empty, so points 4 and 5 do not apply to it.

**What the server does at start.** It checks the database ([below](#old-databases)), then takes a lock, by
trying every 100 ms: waiting in Postgres would deadlock with an index build of another process. Then it runs
the pending files one at a time. sqlx records a `-- no-transaction` file only after it ran, so a crash can
leave the index without the record. That is why the server drops the index such a file names, with a log line,
just before it runs the file. Both run without a lock timeout, because an index build waits for every open
transaction, for example a backup; it blocks neither reads nor writes meanwhile. An invalid index or a
constraint that was never validated is reported in the log, and `magnetar-server selftest` fails on it (R14).
**UNVERIFIED**: an index build on a table of 10 million rows.

DDL outside migrations exists in three places only: `liveness_history_partitions()`; the index drop above; and
the IMDb import (logged `*_new` tables, then a swap of names), which must leave the schema as it found it:
checks, index names and comments.

## Old databases

There is no migration from the databases of 2026 (up to v0.3.2-redeploy1). The server looks before it
migrates, reads only, and stops with one message and **exit code 2**. It changes nothing.

| It finds | It says |
|---|---|
| A database of 2026 | `This database was made by Magnetar 2026 and cannot be upgraded. Nothing was changed. Create a new empty database, then copy the torrents with "magnetar-server import --from <old url>". See docs/SCHEMA.md.` |
| Tables, but none of Magnetar's records | `This database is not empty and was not made by Magnetar. Nothing was changed.` |
| A version this program does not know | `This database was made by a newer Magnetar (<version>). Update the program.` |
| Postgres older than 18 | `Postgres 18 or later is needed, this is <version>.` |
| An import that was not finished | `An import into this database is not finished: torrents are missing. Run the same "magnetar-server import" command again until it is complete, or use a new empty database.` |

There are two more locks. The baseline refuses to run on a schema that holds tables. And an old program cannot
damage a new database: it stops when it finds a migration it does not know.

### The import

The steps for an installation are in docs/DOCKER.md, "Changing over from a version of 2026", and
docs/LINUX.md. In short:

```sh
magnetar-server migrate                          # the new, empty database (DATABASE_URL)
magnetar-server import --from <old url>          # or MAGNETAR_IMPORT_FROM, which hides the password
```

| Option | Default | |
|---|---|---|
| `--from`, `MAGNETAR_IMPORT_FROM` | none | The old database. It must be at the last migration of 2026 |
| `--pause-ms`, `MAGNETAR_IMPORT_PAUSE_MS` | `50` | Pause after each batch (1,000 torrents or 500 events): more is gentler on the disk |
| `--report` | `import-report.json` in the state directory | Where the report goes |

**Order.** Block lists, settings, overrides, saved searches, track corrections, relays and trust scores; the
torrents of both sources with file lists and seed state; the signed events, verified and screened again; how
far each relay was read; header probes; title links made by hand; then the counters.

**Not copied:** the history of seed counts, hourly charts, hashes heard of in the DHT, waiting work, sign-ins
of the web UI, IMDb and anime data, the search index. Categories, attributes and everything else the program
computes are computed again.

**Stopping.** The command can be killed at any point and run again: it goes on where it was, and loses at most
one batch. Until it is finished, `serve` and every command that writes refuse to start: with exit code 2, or
1 while the import is running (D211). `migrate` is allowed. The old database is only read. No program ever deletes it.

**The check.** At the end both databases are read next to each other: every event, torrent, seed state, probe
and row of the small tables, and 10,000 random torrents field by field. Each difference must have a reason, and
the reason is found again from the old row. The report holds counts, hashes, keys and field names, no title and
no file name.

| Exit code | Meaning |
|---|---|
| 0 | Everything is copied, and every difference has a reason |
| 1 | Stopped by an error. Run the same command again |
| 2 | Refused, nothing was written. The message says why |
| 3 | Everything is copied, but a difference has no reason, or a rule of the new schema is broken. Read the report |

Tested with every kind of row, and with a kill at every step. One real index was copied too, with no unexplained difference
([BASELINE.md](BASELINE.md)).
