-- Magnetar baseline schema (Postgres 18). The only starting point: it runs on an EMPTY schema and
-- replaces the 23 migrations of 2026-10/11. Rules, and the test that checks them: docs/SCHEMA.md.
--
-- Shape: `torrents` is the hub, one row per infohash, with a small sequential id. Every per-torrent
-- table is keyed by that id, so new rows go to the end of its btree. Random keys stay in two hot
-- btrees only: torrents_infohash_key and dht_seen_pkey.
--
-- Reading guide
--   *_at, *_until   timestamptz, a moment of our own clock
--   *_unix          bigint, Unix seconds copied from a signed Nostr event: returned unchanged,
--                   possibly wrong or in the future, never used to schedule our own work
--   hashes, keys    bytea with a length check; hex exists only in the API and in Rust
--   table comment   starts with the class of the table:
--     [user]   decided by the owner, or cannot be fetched again: synchronous commit, in the backup
--     [crawl]  can be fetched again: asynchronous commit
--     [queue]  work to do, emptied by its reader
--     [cache]  computed or downloaded, can be rebuilt
--     [state]  what the program remembers about itself
--   index comment   names the query it serves

SET LOCAL lock_timeout = '10s';

-- Never load over an older database. The server checks this first and explains it better
-- (docs/SCHEMA.md, "Old databases"); this is the second lock.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_class
               WHERE relnamespace = current_schema()::regnamespace
                 AND relkind IN ('r', 'p') AND relname <> '_sqlx_migrations') THEN
        RAISE EXCEPTION 'schema "%" already holds tables: the baseline needs an empty database',
            current_schema()
            USING HINT = 'Nothing was changed. Create a new database and copy the old torrents with "magnetar-server import".';
    END IF;
END
$$;

-- For imdb_names only (fuzzy title matching). Torrent text search is Tantivy, never SQL.
CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- ---------------------------------------------------------------------------------------------
-- 1. Program state, settings, counters
-- ---------------------------------------------------------------------------------------------

CREATE TABLE settings (
    key        text        PRIMARY KEY CHECK (octet_length(key) BETWEEN 1 AND 100),
    value      jsonb       NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE settings IS
    '[user] Settings changed through the API. Retention: for ever.';

CREATE TABLE app_state (
    key        text        PRIMARY KEY CHECK (octet_length(key) BETWEEN 1 AND 100),
    num        bigint,
    doc        jsonb,
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT app_state_one_value CHECK (num_nonnulls(num, doc) = 1)
);
COMMENT ON TABLE app_state IS
    '[state] Single values the server remembers: index id, search_intent and search_applied, blocklist version, last computed totals. Progress of a walk goes in jobs instead. Retention: for ever.';

CREATE TABLE jobs (
    name        text        PRIMARY KEY CHECK (octet_length(name) BETWEEN 1 AND 100),
    version     integer     NOT NULL DEFAULT 0,
    cursor      bigint      NOT NULL DEFAULT 0,
    stop_at_id  bigint,
    started_at  timestamptz,
    updated_at  timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    detail      jsonb
) WITH (fillfactor = 50);
COMMENT ON TABLE jobs IS
    '[state] Progress of background work over ids, one row each. A walk resumes at cursor, ends at stop_at_id, and starts over only when version or detail->>''input'' differs from what the code expects, so a finished walk costs one read at start. A follower never ends. A matcher has both, as two rows: enrich.anime follows new ids, enrich.anime.walk goes over the old ones. Retention: for ever.';
COMMENT ON COLUMN jobs.version IS
    'Version of the code the walk is for. Compared for equality, not order: a downgrade followed by an upgrade walks again.';
COMMENT ON COLUMN jobs.detail IS
    'Free notes of the job. input: identity of the data the walk is for, when that can change without the code (anime: aod:<sha>+fribb:<sha>).';
COMMENT ON COLUMN jobs.cursor IS
    'Last torrents.id done; for dht_seen.prune, the next heap block.';
COMMENT ON COLUMN jobs.stop_at_id IS
    'Highest torrents.id when the walk started: newer rows were already written by the current code. Null: a follower, which never ends.';
COMMENT ON COLUMN jobs.finished_at IS 'Null while there is work left. Always null for a follower.';

CREATE TABLE counter_deltas (
    id     bigint      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    metric text        NOT NULL,
    n      bigint      NOT NULL,
    at     timestamptz NOT NULL DEFAULT now()
) WITH (autovacuum_vacuum_scale_factor = 0, autovacuum_vacuum_threshold = 5000,
        autovacuum_vacuum_insert_scale_factor = 0, autovacuum_vacuum_insert_threshold = 20000);
COMMENT ON TABLE counter_deltas IS
    '[queue] Increments, appended by every writer instead of updating a shared row. Emptied by counters_fold(), every 30 s.';

CREATE TABLE counters (
    metric text   PRIMARY KEY,
    total  bigint NOT NULL
);
COMMENT ON TABLE counters IS
    '[cache] Total per metric since the start; metric torrents is the current number of torrents. Only writer: counters_fold(). Retention: for ever, one row per metric.';

CREATE TABLE stats_series (
    metric    text        NOT NULL,
    bucket_at timestamptz NOT NULL,
    value     bigint      NOT NULL,
    PRIMARY KEY (metric, bucket_at)
);
COMMENT ON TABLE stats_series IS
    '[cache] One value per metric and UTC hour (UTC day for torrents_published). Writers: counters_fold(), and the stats loop for gauges. Retention: 800 days, except torrents_published, recomputed once a day and kept for ever.';

-- ---------------------------------------------------------------------------------------------
-- 2. Nostr: events, relays, web of trust
-- ---------------------------------------------------------------------------------------------

CREATE TABLE events (
    id           bytea       PRIMARY KEY CHECK (octet_length(id) = 32),
    pubkey       bytea       NOT NULL CHECK (octet_length(pubkey) = 32),
    created_unix bigint      NOT NULL CHECK (created_unix >= 0),
    received_at  timestamptz NOT NULL DEFAULT now(),
    kind         integer     NOT NULL CHECK (kind BETWEEN 0 AND 65535),
    raw          text        COMPRESSION lz4 NOT NULL,
    tags         text[]      COMPRESSION lz4 NOT NULL DEFAULT '{}'
);
CREATE INDEX events_created_id_idx ON events (created_unix, id);
COMMENT ON INDEX events_created_id_idx IS 'NIP-77 sync and relay requests without a kind: a time range, in (created, id) order.';
CREATE INDEX events_kind_created_id_idx ON events (kind, created_unix, id);
COMMENT ON INDEX events_kind_created_id_idx IS 'Relay requests by kind, newest first.';
CREATE INDEX events_pubkey_kind_created_idx ON events (pubkey, kind, created_unix);
COMMENT ON INDEX events_pubkey_kind_created_idx IS 'Relay requests by author, and deletions.';
-- fastupdate off: without a pending list no insert ever pays for a flush.
CREATE INDEX events_tags_idx ON events USING gin (tags) WITH (fastupdate = off);
COMMENT ON INDEX events_tags_idx IS 'Exact #x, #t, #e ... filters of the relay endpoint: one lookup per tag (tags @> array of one). Not text search.';
COMMENT ON TABLE events IS
    '[crawl] Every stored Nostr event, served again by the relay endpoint and NIP-77. Retention: until replaced, deleted by its author or blocked.';
COMMENT ON COLUMN events.raw IS 'The signed event exactly as received; the signature is checked against it.';
COMMENT ON COLUMN events.tags IS
    'First value of each single-letter tag, as letter:value. A value over 128 bytes is stored as letter#sha256hex, by the one helper the writer and the filter share (a GIN key is limited to about 2.7 kB).';

CREATE TABLE replaceable_heads (
    pubkey       bytea   NOT NULL CHECK (octet_length(pubkey) = 32),
    kind         integer NOT NULL,
    d            text    NOT NULL DEFAULT '',
    created_unix bigint  NOT NULL,
    event_id     bytea   NOT NULL,
    PRIMARY KEY (pubkey, kind, d),
    CONSTRAINT replaceable_heads_event_id_key UNIQUE (event_id),
    CONSTRAINT replaceable_heads_event_id_fkey FOREIGN KEY (event_id)
        REFERENCES events (id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
);
COMMENT ON TABLE replaceable_heads IS
    '[crawl] Newest event per (pubkey, kind, d); at equal times the lowest id wins. The foreign key is deferred because the head moves before its event is inserted. Retention: with its event.';

CREATE TABLE profiles (
    pubkey       bytea  PRIMARY KEY CHECK (octet_length(pubkey) = 32),
    name         text,
    created_unix bigint NOT NULL
);
COMMENT ON TABLE profiles IS '[crawl] Display name from kind 0. Retention: replaced by a newer profile.';

CREATE TABLE follows (
    follower bytea NOT NULL CHECK (octet_length(follower) = 32),
    followee bytea NOT NULL CHECK (octet_length(followee) = 32),
    PRIMARY KEY (follower, followee)
);
CREATE INDEX follows_followee_idx ON follows (followee);
COMMENT ON INDEX follows_followee_idx IS 'Trust score: who follows this publisher.';
COMMENT ON TABLE follows IS
    '[crawl] Edges of kind 3 lists. Retention: replaced as a whole per follower.';

CREATE TABLE mutes (
    muter       bytea   NOT NULL CHECK (octet_length(muter) = 32),
    target      bytea   NOT NULL CHECK (octet_length(target) = 32),
    source_kind integer NOT NULL,
    PRIMARY KEY (muter, target, source_kind)
);
COMMENT ON TABLE mutes IS
    '[crawl] Public mute lists (kinds 10000 and 30007). Retention: replaced as a whole per muter and kind.';

CREATE TABLE reports (
    event_id     bytea  PRIMARY KEY REFERENCES events (id) ON DELETE CASCADE,
    reporter     bytea  NOT NULL CHECK (octet_length(reporter) = 32),
    target       bytea  NOT NULL CHECK (octet_length(target) = 32),
    report_type  text   NOT NULL,
    created_unix bigint NOT NULL
);
CREATE INDEX reports_reporter_idx ON reports (reporter);
COMMENT ON INDEX reports_reporter_idx IS 'Trust score: reports made by the followed accounts.';
COMMENT ON TABLE reports IS '[crawl] Kind 1984 reports. Retention: with its event.';

CREATE TABLE comments (
    event_id         bytea   PRIMARY KEY REFERENCES events (id) ON DELETE CASCADE,
    pubkey           bytea   NOT NULL CHECK (octet_length(pubkey) = 32),
    torrent_event_id bytea   NOT NULL CHECK (octet_length(torrent_event_id) = 32),
    created_unix     bigint  NOT NULL,
    kind             integer NOT NULL,
    content          text    NOT NULL
);
CREATE INDEX comments_torrent_created_idx ON comments (torrent_event_id, created_unix);
COMMENT ON INDEX comments_torrent_created_idx IS 'Detail page: comments of one torrent event, by time.';
CREATE INDEX comments_pubkey_idx ON comments (pubkey);
COMMENT ON INDEX comments_pubkey_idx IS 'Trust score: comments written by one account.';
COMMENT ON TABLE comments IS
    '[crawl] Comments on a torrent event (kinds 2004 and 1111). No foreign key on torrent_event_id: a comment can arrive before its torrent. Retention: with its event.';

CREATE TABLE relay_lists (
    pubkey bytea   NOT NULL CHECK (octet_length(pubkey) = 32),
    url    text    NOT NULL,
    read   boolean NOT NULL,
    write  boolean NOT NULL,
    PRIMARY KEY (pubkey, url)
);
COMMENT ON TABLE relay_lists IS
    '[crawl] Relays each account names (NIP-65, or an old kind 3). Retention: replaced as a whole per account.';

CREATE TABLE relay_list_meta (
    pubkey    bytea   PRIMARY KEY CHECK (octet_length(pubkey) = 32),
    oversized boolean NOT NULL,
    source    text    NOT NULL CHECK (source IN ('nip65', 'kind3_content'))
);
COMMENT ON TABLE relay_list_meta IS
    '[crawl] Where a relay list came from and whether it is too long to follow. Retention: replaced with the list.';

CREATE TABLE trust_cache (
    pubkey        bytea       PRIMARY KEY CHECK (octet_length(pubkey) = 32),
    root          bytea       CHECK (octet_length(root) = 32),
    score         smallint    NOT NULL CHECK (score BETWEEN 0 AND 100),
    factors       jsonb       NOT NULL CHECK (jsonb_typeof(factors) = 'array'),
    computed_at   timestamptz NOT NULL,
    graph_version bigint      NOT NULL,
    listings_done boolean     NOT NULL DEFAULT false
);
COMMENT ON TABLE trust_cache IS
    '[cache] Last trust score per publisher. Retention: one row per publisher, overwritten.';
COMMENT ON COLUMN trust_cache.root IS 'Key of the owner the score was computed for. Null: no owner key set.';
COMMENT ON COLUMN trust_cache.graph_version IS 'app_state graph_version at that time; a lower value means stale.';
COMMENT ON COLUMN trust_cache.listings_done IS
    'Whether listings.trust already follows this score. Set to false with a score that changes it, to true after the last batch: one publisher can own most listings, so a change is many transactions and can be interrupted.';

CREATE TABLE local_overrides (
    pubkey     bytea       PRIMARY KEY CHECK (octet_length(pubkey) = 32),
    action     text        NOT NULL CHECK (action IN ('block', 'trust')),
    created_at timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE local_overrides IS
    '[user] Publishers the owner blocks or trusts. Retention: until the owner removes it.';

CREATE TABLE relays (
    url                  text        PRIMARY KEY,
    source               text        NOT NULL
                         CHECK (source IN ('seed', 'nip65', 'kind3', 'hint', 'nip66', 'manual')),
    enabled              boolean     NOT NULL DEFAULT true,
    supports_neg         boolean,
    consecutive_failures integer     NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    added_at             timestamptz NOT NULL DEFAULT now(),
    next_try_at          timestamptz NOT NULL DEFAULT 'epoch',
    last_ok_at           timestamptz,
    last_error           text,
    events_found         bigint      NOT NULL DEFAULT 0,
    torrents_found       bigint      NOT NULL DEFAULT 0,
    geo_cc               text        CHECK (octet_length(geo_cc) <= 2),
    geo_asn              integer,
    geo_checked_at       timestamptz
);
COMMENT ON TABLE relays IS
    '[crawl] Nostr relays: health, yield, country and network of the host (never an address). Rows with source manual, and enabled = false, are choices of the owner: they are in the backup. events_found and torrents_found are totals with one writer, the relay crawler. Retention: for ever, a few thousand rows.';
COMMENT ON COLUMN relays.supports_neg IS 'Whether the relay speaks NIP-77. Null: not tried.';

CREATE TABLE cursors (
    relay               text    NOT NULL REFERENCES relays (url) ON DELETE CASCADE,
    kind                integer NOT NULL,
    newest_unix         bigint,
    backfill_until_unix bigint,
    sweep_top_unix      bigint,
    sweep_low_unix      bigint,
    backfill_done       boolean NOT NULL DEFAULT false,
    PRIMARY KEY (relay, kind),
    CONSTRAINT cursors_sweep_pair CHECK (num_nulls(sweep_top_unix, sweep_low_unix) IN (0, 2)),
    CONSTRAINT cursors_sweep_order CHECK (sweep_low_unix <= sweep_top_unix)
);
COMMENT ON TABLE cursors IS
    '[state] How far each relay was read, per kind, in event time. Retention: with its relay.';
COMMENT ON COLUMN cursors.newest_unix IS 'Everything up to here was read. Moves only when a forward sweep ends.';
COMMENT ON COLUMN cursors.sweep_low_unix IS
    'An unfinished forward sweep: it started at sweep_top_unix and has read down to here. The next run goes on from here to newest_unix, then sets newest_unix to sweep_top_unix and clears both.';

-- ---------------------------------------------------------------------------------------------
-- 3. Block lists (hash or id only, never a name)
-- ---------------------------------------------------------------------------------------------

CREATE TABLE blocked_infohashes (
    infohash     bytea       PRIMARY KEY CHECK (octet_length(infohash) = 20),
    blocked_at   timestamptz NOT NULL DEFAULT now(),
    rule_version smallint    NOT NULL,
    origin       text        NOT NULL CHECK (origin IN ('dht', 'nostr', 'sweep', 'worker'))
);
COMMENT ON TABLE blocked_infohashes IS
    '[user] Illegal content (D53), hash only. A program writes it, but losing it means downloading those names again to refuse them: synchronous commit, in the backup. Natural key, because the torrent must not exist. Retention: for ever.';
COMMENT ON COLUMN blocked_infohashes.origin IS
    'Where it was refused. worker: reported by a crawl worker, so it stops DHT triage but does not hide a Nostr torrent.';

CREATE TABLE blocked_events (
    id         bytea       PRIMARY KEY CHECK (octet_length(id) = 32),
    blocked_at timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE blocked_events IS
    '[user] Nostr events refused by D53, id only, so that a sync does not fetch them again. Retention: for ever.';

-- ---------------------------------------------------------------------------------------------
-- 4. Torrents: the hub, file lists, what publishers claim
-- ---------------------------------------------------------------------------------------------

CREATE TABLE sources (
    id   smallint PRIMARY KEY,
    name text     NOT NULL UNIQUE
);
COMMENT ON TABLE sources IS
    '[state] Where torrents come from. The only provision for sites and feeds: a new source is one row here (added by a migration) plus rows in listings. Retention: for ever.';
INSERT INTO sources (id, name) VALUES (1, 'nostr'), (2, 'dht');

CREATE TABLE torrents (
    id             bigint      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    first_seen_at  timestamptz NOT NULL,
    added_at       timestamptz NOT NULL DEFAULT now(),
    -- The info dict, checked against the infohash. All null until it is fetched.
    fetched_at     timestamptz,
    total_size     bigint      CHECK (total_size >= 0),
    file_count     integer     CHECK (file_count >= 0),
    metadata_size  integer     CHECK (metadata_size >= 0),
    piece_length   integer     CHECK (piece_length >= 0),
    peers_seen     integer     NOT NULL DEFAULT 0 CHECK (peers_seen >= 0),
    first_source   smallint    NOT NULL REFERENCES sources (id),
    infohash       bytea       NOT NULL CHECK (octet_length(infohash) = 20),
    infohash_v2    bytea       CHECK (octet_length(infohash_v2) = 32),
    category       text        CHECK (category IN ('video', 'audio', 'application', 'game',
                                   'porn', 'anime', 'book', 'picture', 'other')),
    discovered_via text        CHECK (discovered_via IN ('sample', 'announce', 'get_peers')),
    supplied_by    text        CHECK (octet_length(supplied_by) BETWEEN 1 AND 32),
    title          text,
    attrs          jsonb       CHECK (jsonb_typeof(attrs) = 'object'),
    CONSTRAINT torrents_infohash_key UNIQUE (infohash),
    CONSTRAINT torrents_dict_all_or_nothing CHECK (
        num_nulls(fetched_at, total_size, file_count, metadata_size, category, discovered_via,
                  title) IN (0, 7))
) WITH (autovacuum_vacuum_insert_scale_factor = 0.05, autovacuum_analyze_scale_factor = 0.05);
CREATE INDEX torrents_anime_idx ON torrents (id) WHERE category = 'anime';
COMMENT ON INDEX torrents_anime_idx IS 'Job enrich.anime.walk, after a change of dataset or matcher.';
COMMENT ON TABLE torrents IS
    '[crawl] One row per infohash, whatever the source: the hub. Holds only what does not depend on who said it. A seed check never touches it. Its writer also inserts the liveness row, and the torrent_files row when there is a list. Retention: for ever, unless blocked or left without a dict and a listing.';
COMMENT ON COLUMN torrents.id IS
    'Never leaves the server: the API speaks infohash. Grows with time, so ORDER BY id DESC is newest first. Followers must stay 2 minutes behind (added_at), because ids are given out before commit.';
COMMENT ON COLUMN torrents.first_seen_at IS
    'Oldest known moment: first DHT sighting, or the oldest listing (never later than now). Drives the re-check interval, and the date shown for a torrent without a listing.';
COMMENT ON COLUMN torrents.peers_seen IS 'Peers known when the dict was fetched.';
COMMENT ON COLUMN torrents.category IS
    'From the dict only. A classifier change is the job ''reclassify'', which writes only the rows whose category changes.';
COMMENT ON COLUMN torrents.supplied_by IS
    'Worker that uploaded the dict. After a token leak: the command that calls forget_dicts() in batches.';
COMMENT ON COLUMN torrents.attrs IS
    'core::release::ReleaseAttrs of the first name known, written with the row. Null only inside a transaction that called forget_dicts(). A parser change is the job ''attrs'', which writes only rows whose attrs differ.';

CREATE TABLE torrent_files (
    torrent_id bigint   NOT NULL REFERENCES torrents (id) ON DELETE CASCADE,
    variant    smallint NOT NULL DEFAULT 0 CHECK (variant >= 0),
    paths      text     COMPRESSION lz4 NOT NULL CHECK (paths <> ''),
    sizes      bigint[] COMPRESSION lz4 NOT NULL,
    PRIMARY KEY (torrent_id, variant),
    CONSTRAINT torrent_files_same_length CHECK (
        cardinality(sizes) = cardinality(string_to_array(paths, E'\n')))
) WITH (autovacuum_vacuum_insert_scale_factor = 0.05);
COMMENT ON TABLE torrent_files IS
    '[crawl] File lists: the only copy of file names. At most 5000 files; file_count on torrents or listings is the real number. Retention: with its torrent.';
COMMENT ON COLUMN torrent_files.variant IS
    '0: from the info dict. 1 and up: lists claimed by listings, one row per different list.';
COMMENT ON COLUMN torrent_files.paths IS
    'Paths joined by newline, in file order. The writer turns a newline inside a name into a space and an empty name into ''_''. It never drops a file: header probes address files by position.';
COMMENT ON COLUMN torrent_files.sizes IS 'Same order as paths. A null element is an unknown size.';

CREATE TABLE listings (
    id             bigint   GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    torrent_id     bigint   NOT NULL REFERENCES torrents (id) ON DELETE CASCADE,
    created_unix   bigint   NOT NULL,
    published_unix bigint,
    total_size     bigint   CHECK (total_size >= 0),
    file_count     integer  NOT NULL DEFAULT 0 CHECK (file_count >= 0),
    source_id      smallint NOT NULL REFERENCES sources (id),
    files_variant  smallint,
    pow_bits       smallint NOT NULL DEFAULT 0,
    pow_committed  smallint,
    trust          smallint NOT NULL DEFAULT 0 CHECK (trust BETWEEN 0 AND 100),
    event_id       bytea    REFERENCES events (id) ON DELETE CASCADE,
    publisher      bytea    CHECK (octet_length(publisher) = 32),
    infohash_v2    bytea    CHECK (octet_length(infohash_v2) = 32),
    category       text     NOT NULL CHECK (category IN ('video', 'audio', 'application', 'game',
                                'porn', 'anime', 'book', 'picture', 'other')),
    title          text     NOT NULL DEFAULT '',
    source_url     text,
    category_path  text[]   NOT NULL DEFAULT '{}',
    hashtags       text[]   NOT NULL DEFAULT '{}',
    trackers       text[]   NOT NULL DEFAULT '{}',
    external_ids   jsonb    NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(external_ids) = 'array'),
    description    text     COMPRESSION lz4 NOT NULL DEFAULT '',
    CONSTRAINT listings_event_id_key UNIQUE (event_id),
    CONSTRAINT listings_nostr_has_event CHECK (
        source_id <> 1 OR (event_id IS NOT NULL AND publisher IS NOT NULL))
);
CREATE INDEX listings_torrent_created_idx ON listings (torrent_id, created_unix);
COMMENT ON INDEX listings_torrent_created_idx IS
    'Every read of a torrent: its listings; the cascade from torrents; and the daily count of torrents_published, from the index alone.';
CREATE INDEX listings_publisher_created_idx ON listings (publisher, created_unix);
COMMENT ON INDEX listings_publisher_created_idx IS 'Trust score and publisher page: first post, number, posts per hour (index only).';
CREATE INDEX listings_bridge_idx ON listings (publisher) WHERE source_url IS NOT NULL;
COMMENT ON INDEX listings_bridge_idx IS 'Trust score: does this publisher copy another site. Without it the answer "no" reads every listing of the publisher.';
CREATE INDEX listings_anime_idx ON listings (torrent_id) WHERE category = 'anime';
COMMENT ON INDEX listings_anime_idx IS 'Job enrich.anime.walk, for torrents whose dict is missing or says another category.';
COMMENT ON TABLE listings IS
    '[crawl] What one publisher says about a torrent: today one row per kind 2003 event. Never verified. The title shown is the best listing of a publisher that is not blocked (trust, then oldest), else the dict in torrents. A DHT-only torrent has no row here. Retention: with its event or torrent.';
COMMENT ON COLUMN listings.files_variant IS
    'The row of torrent_files with the list this listing claims. Null: it lists no file. No foreign key: the cascade from torrents would fail on it.';
COMMENT ON COLUMN listings.pow_committed IS 'Target written in the NIP-13 nonce tag; pow_bits is the work really done.';
COMMENT ON COLUMN listings.trust IS
    'Score of the publisher plus this event''s proof of work. After a new score: rewritten only where it changes, 5000 listings per transaction (trust_cache.listings_done).';
COMMENT ON COLUMN listings.trackers IS 'Trackers the publisher gives; seed checks use the union over the listings.';

-- ---------------------------------------------------------------------------------------------
-- 5. DHT triage
-- ---------------------------------------------------------------------------------------------

CREATE TABLE dht_seen (
    first_seen_at   timestamptz NOT NULL,
    last_seen_at    timestamptz NOT NULL,
    next_attempt_at timestamptz,
    src_asn         integer,
    via             smallint    NOT NULL CHECK (via BETWEEN 0 AND 2),
    status          smallint    NOT NULL CHECK (status IN (0, 2, 3, 4, 5, 6, 8)),
    attempts        smallint    NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    infohash        bytea       PRIMARY KEY CHECK (octet_length(infohash) = 20),
    src_cc          text        CHECK (octet_length(src_cc) <= 2),
    holder          text        CHECK (octet_length(holder) <= 32),
    last_error      text        CHECK (octet_length(last_error) <= 32),
    CONSTRAINT dht_seen_queued_has_end CHECK (status <> 0 OR next_attempt_at IS NOT NULL)
) WITH (fillfactor = 85, autovacuum_vacuum_scale_factor = 0.05,
        autovacuum_vacuum_insert_scale_factor = 0.05);
COMMENT ON TABLE dht_seen IS
    '[crawl] Hashes triaged but not stored. Natural key: most never become a torrent. It has no other index, so that a status change stays inside its page. Retention: queued and failed rows go 7 days after next_attempt_at (last_seen_at when that is null), final verdicts (3 to 8) 90 days after last_seen_at. Above a row budget (default 20 million, about 3.6 GB) the 7 days are shortened, down to 1 hour. Job dht_seen.prune walks the heap by block range.';
COMMENT ON COLUMN dht_seen.status IS
    '0 queued, 2 failed, 3 invalid, 4 private, 5 v2 only, 6 too large, 8 alias of a stored hybrid. 1 and 7 were used by the old schema.';
COMMENT ON COLUMN dht_seen.next_attempt_at IS
    'Queued: end of the holder''s lease. Failed: when it may be tried again; null after the fourth failure: not again while the row exists.';
COMMENT ON COLUMN dht_seen.via IS '0 sample, 1 announce, 2 get_peers.';
COMMENT ON COLUMN dht_seen.holder IS
    'Worker that queued the hash: only it may upload the result. Null: nobody in particular.';
COMMENT ON COLUMN dht_seen.src_cc IS
    'Country (and network, src_asn) of the node that named the hash. Null: not resolved. Never an address (D101).';

-- ---------------------------------------------------------------------------------------------
-- 6. Seed checks
-- ---------------------------------------------------------------------------------------------

CREATE TABLE liveness (
    torrent_id      bigint      PRIMARY KEY REFERENCES torrents (id) ON DELETE CASCADE,
    -- Schedule
    due_at          timestamptz NOT NULL,
    checked_at      timestamptz,
    hot_until       timestamptz,
    -- Last answer
    answered_at     timestamptz,
    fresh_until     timestamptz,
    seeders         integer     CHECK (seeders >= 0),
    leechers        integer     CHECK (leechers >= 0),
    completed       integer     CHECK (completed >= 0),
    dht_peers_est   integer     CHECK (dht_peers_est >= 0),
    -- What the search index and the history were last told
    indexed_peers   integer,
    history_peers   integer,
    history_day     date,
    lane            smallint    NOT NULL CHECK (lane BETWEEN 0 AND 4),
    dead_streak     smallint    NOT NULL DEFAULT 0 CHECK (dead_streak >= 0),
    error_streak    smallint    NOT NULL DEFAULT 0 CHECK (error_streak >= 0),
    trackers_ok     smallint    NOT NULL DEFAULT 0 CHECK (trackers_ok >= 0),
    trackers_failed smallint    NOT NULL DEFAULT 0 CHECK (trackers_failed >= 0),
    dht_only        boolean     NOT NULL DEFAULT false,
    source          text        NOT NULL DEFAULT 'none' CHECK (source IN
                        ('udp', 'http', 'dht', 'dht_values', 'discovery', 'none')),
    checked_by      text        CHECK (octet_length(checked_by) BETWEEN 1 AND 32),
    CONSTRAINT liveness_answer_has_source CHECK ((answered_at IS NULL) = (source = 'none')),
    CONSTRAINT liveness_answer_has_end CHECK ((answered_at IS NULL) = (fresh_until IS NULL)),
    CONSTRAINT liveness_new_lane_unchecked CHECK (lane <> 1 OR checked_at IS NULL)
) WITH (fillfactor = 85, autovacuum_vacuum_scale_factor = 0.05,
        autovacuum_analyze_scale_factor = 0.05);
CREATE INDEX liveness_lane_due_idx ON liveness (dht_only, lane, due_at);
COMMENT ON INDEX liveness_lane_due_idx IS 'Claim of seed checks: the next due rows of each lane, with or without those that only a checker with DHT can answer.';
COMMENT ON TABLE liveness IS
    '[crawl] Seed state and schedule, one row per torrent, inserted with it. One check is one UPDATE. Retention: with its torrent.';
COMMENT ON COLUMN liveness.lane IS
    '4 viewed, 3 matches a saved search, 2 shown in search results (for one check), 1 new and never checked (due_at is first_seen_at, read newest first), 0 everything else (oldest due first).';
COMMENT ON COLUMN liveness.hot_until IS 'Lanes 3 and 4 fall back to 0 after this moment, and are checked at least every 6 hours until then. Null in the other lanes.';
COMMENT ON COLUMN liveness.checked_at IS 'Last real check, answered or not.';
COMMENT ON COLUMN liveness.answered_at IS
    'When the counts below were learned. A check without an answer leaves them alone.';
COMMENT ON COLUMN liveness.fresh_until IS 'The counts are shown as current until then. Not in the search index: there, dead means that the last answer was zero.';
COMMENT ON COLUMN liveness.source IS
    'Where the counts come from. discovery: the peers seen while the dict was fetched; checked_at is then null.';
COMMENT ON COLUMN liveness.checked_by IS
    'Worker whose answer the counts are (whose check, when there is no answer yet); null for the server itself. Shows whose numbers to distrust after a token leak.';
COMMENT ON COLUMN liveness.dht_only IS
    'Only the DHT can tell: no listing names a tracker that can be scraped, and no public tracker answered the last time. Never handed to a checker without DHT, whose miss would mean nothing. Written by the DHT insert and by each check; a listing with a tracker clears it.';
COMMENT ON COLUMN liveness.indexed_peers IS
    'Best of seeders and dht_peers_est when the search index was last told. A document holds THIS value, also when it is rewritten for another reason, so peers_moved() always compares with what the index has. Zero here and zero there always agree.';
COMMENT ON COLUMN liveness.history_peers IS 'The same for liveness_history, at history_day.';

CREATE TABLE liveness_leases (
    id          bigint      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    leased_at   timestamptz NOT NULL DEFAULT now(),
    expires_at  timestamptz NOT NULL,
    worker      text        NOT NULL CHECK (octet_length(worker) <= 32),
    torrent_ids bigint[]    NOT NULL CHECK (cardinality(torrent_ids) BETWEEN 1 AND 5000),
    CONSTRAINT liveness_leases_ends_later CHECK (expires_at > leased_at)
);
COMMENT ON TABLE liveness_leases IS
    '[queue] One row per batch handed out, not per torrent: a claim does not touch liveness, and the due query skips the ids of leases that have not expired. The table is a few dozen rows, so it has no index. A worker that stops gives ids back: they leave the array, or the row goes. Only the newest lease of a torrent counts. Changed only under the advisory lock of the claim. Retention: deleted when its batch is answered, or 1 hour after expires_at.';
COMMENT ON COLUMN liveness_leases.worker IS 'Empty text: the server itself.';

CREATE TABLE liveness_history (
    torrent_id    bigint  NOT NULL,
    day           date    NOT NULL,
    seeders       integer CHECK (seeders >= 0),
    leechers      integer CHECK (leechers >= 0),
    dht_peers_est integer CHECK (dht_peers_est >= 0),
    PRIMARY KEY (torrent_id, day)
) PARTITION BY RANGE (day);
COMMENT ON TABLE liveness_history IS
    '[crawl] Seed counts over time, for the chart on the detail page: at most one point per UTC day, and only when peers_moved(). The chart extends the last point to answered_at. No foreign key: ids are never reused, and rows of a deleted torrent leave with their partition. Retention: 13 weeks, one partition per week, dropped by liveness_history_partitions().';

-- Creates the partitions of this week and the next `ahead`, drops the weeks that ended more than
-- `keep_days` ago, returns how many it changed. Called at start and once a day. It looks at the
-- children of the parent, not at names, so another schema on the search path cannot confuse it.
CREATE FUNCTION liveness_history_partitions(ahead integer DEFAULT 8, keep_days integer DEFAULT 91)
RETURNS integer LANGUAGE plpgsql AS $$
DECLARE
    parent  regclass := 'liveness_history'::regclass;
    home    text := (SELECT n.nspname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                     WHERE c.oid = 'liveness_history'::regclass);
    today   date := (now() AT TIME ZONE 'UTC')::date;
    monday  date := date_trunc('week', now() AT TIME ZONE 'UTC')::date;
    lo      date;
    part    text;
    changed integer := 0;
BEGIN
    FOR i IN 0..ahead LOOP
        lo := monday + i * 7;
        part := 'liveness_history_' || to_char(lo, 'YYYYMMDD');
        IF NOT EXISTS (SELECT 1 FROM pg_inherits h JOIN pg_class c ON c.oid = h.inhrelid
                       WHERE h.inhparent = parent AND c.relname = part) THEN
            EXECUTE format('CREATE TABLE %I.%I PARTITION OF %s FOR VALUES FROM (%L) TO (%L)',
                           home, part, parent, lo, lo + 7);
            EXECUTE format('COMMENT ON TABLE %I.%I IS %L', home, part,
                           '[crawl] One week of liveness_history. Retention: dropped as a whole.');
            changed := changed + 1;
        END IF;
    END LOOP;
    FOR part IN
        SELECT c.relname FROM pg_inherits h JOIN pg_class c ON c.oid = h.inhrelid
        WHERE h.inhparent = parent AND c.relname ~ '^liveness_history_[0-9]{8}$'
          AND to_date(right(c.relname, 8), 'YYYYMMDD') + 7 < today - keep_days
    LOOP
        EXECUTE format('DROP TABLE %I.%I', home, part);
        changed := changed + 1;
    END LOOP;
    RETURN changed;
END
$$;
COMMENT ON FUNCTION liveness_history_partitions(integer, integer) IS
    'Creates the coming weekly partitions and drops the old ones. Called at start and once a day.';
SELECT liveness_history_partitions();

CREATE FUNCTION peers_moved(was integer, cur integer) RETURNS boolean
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN was IS NULL OR cur IS NULL THEN was IS DISTINCT FROM cur
                ELSE (was = 0) <> (cur = 0) OR abs(cur - was) > greatest(5, was / 4) END
$$;
COMMENT ON FUNCTION peers_moved(integer, integer) IS
    'Is this change worth telling the search index or the history: known or not, zero or not, or by more than 25 % and more than 5.';

-- ---------------------------------------------------------------------------------------------
-- 7. Header probes
-- ---------------------------------------------------------------------------------------------

CREATE TABLE probes (
    torrent_id     bigint      PRIMARY KEY REFERENCES torrents (id) ON DELETE CASCADE,
    probed_at      timestamptz NOT NULL DEFAULT now(),
    bytes_in       integer     NOT NULL CHECK (bytes_in >= 0),
    probe_version  smallint    NOT NULL,
    files_probed   smallint    NOT NULL CHECK (files_probed >= 0),
    files_verified smallint    NOT NULL CHECK (files_verified BETWEEN 0 AND files_probed),
    status         text        NOT NULL CHECK (status IN ('ok', 'partial')),
    supplied_by    text        CHECK (octet_length(supplied_by) BETWEEN 1 AND 32),
    tags           text[]      NOT NULL DEFAULT '{}',
    files          jsonb       COMPRESSION lz4 NOT NULL CHECK (jsonb_typeof(files) = 'array')
);
COMMENT ON TABLE probes IS
    '[crawl] What a worker read in the first bytes of the files. Only for torrents with a dict. Retention: with its torrent; replaced by a newer probe version.';
COMMENT ON COLUMN probes.files IS 'At most 16 ProbeFile, as detected. probe_corrections are applied on read.';
COMMENT ON COLUMN probes.tags IS 'Facets for the search index (r:2160p, a:fre ...), after corrections.';

CREATE TABLE probe_queue (
    torrent_id   bigint      PRIMARY KEY REFERENCES torrents (id) ON DELETE CASCADE,
    rank         bigint      NOT NULL,
    due_at       timestamptz,
    leased_at    timestamptz,
    state        smallint    NOT NULL DEFAULT 0 CHECK (state BETWEEN 0 AND 3),
    attempts     smallint    NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    worker       text        CHECK (octet_length(worker) BETWEEN 1 AND 32),
    last_outcome text        CHECK (octet_length(last_outcome) <= 32),
    CONSTRAINT probe_queue_leased_has_worker CHECK ((state = 1) = (worker IS NOT NULL)),
    CONSTRAINT probe_queue_waiting_has_time CHECK ((state IN (1, 2)) = (due_at IS NOT NULL))
) WITH (autovacuum_vacuum_scale_factor = 0.05);
CREATE INDEX probe_queue_new_idx ON probe_queue (rank DESC) WHERE state = 0;
COMMENT ON INDEX probe_queue_new_idx IS 'Lease: never tried torrents, best seeded first.';
CREATE INDEX probe_queue_due_idx ON probe_queue (due_at) WHERE state IN (1, 2);
COMMENT ON INDEX probe_queue_due_idx IS 'Lease: retries that are due and leases that ran out.';
CREATE INDEX probe_queue_untried_idx ON probe_queue (due_at) WHERE state = 1 OR (state = 2 AND attempts = 0);
COMMENT ON INDEX probe_queue_untried_idx IS 'Lease, its share for due torrents that no try was made for or whose lease ran out. Without the failed tries, which pile up due.';
COMMENT ON TABLE probe_queue IS
    '[queue] Older torrents still to probe: the best ranked 200000 of the whole catalogue. The job probe.fill reads every torrent, keeps the highest ranks and deletes the surplus; a new pass starts when fewer than 50000 rows wait. Rows of states 1 to 3 come on top of the 200000. Retention: a stored probe deletes the row; closed rows go after 90 days; a row of state 1 or of state 2 without a try gets up to a quarter of each lease once it is due; a retry of a failed try stays until state 0 cannot fill a lease.';
COMMENT ON COLUMN probe_queue.state IS
    '0 waiting, never tried, 1 leased until due_at, 2 retry at due_at, 3 closed.';
COMMENT ON COLUMN probe_queue.rank IS 'Seed tier times 10^10 plus first_seen in seconds: higher goes first.';

CREATE TABLE probe_corrections (
    id         bigint      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    infohash   bytea       NOT NULL CHECK (octet_length(infohash) = 20),
    file_i     integer     NOT NULL CHECK (file_i >= 0),
    track      text        NOT NULL CHECK (track IN ('audio', 'sub')),
    pos        smallint    CHECK (pos >= 0),
    removed    boolean     NOT NULL DEFAULT false,
    set_lang   boolean     NOT NULL DEFAULT false,
    lang       text        CHECK (lang ~ '^[a-z]{3}$'),
    set_kinds  boolean     NOT NULL DEFAULT false,
    kinds      text[]      NOT NULL DEFAULT '{}',
    set_name   boolean     NOT NULL DEFAULT false,
    name       text        CHECK (octet_length(name) BETWEEN 1 AND 64),
    detected   jsonb       NOT NULL,
    device     text        NOT NULL DEFAULT 'api' CHECK (octet_length(device) BETWEEN 1 AND 32),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK (set_lang OR lang IS NULL),
    CHECK (set_kinds OR kinds = '{}'),
    CHECK (set_name OR name IS NULL),
    CHECK (NOT removed OR (pos IS NOT NULL AND NOT set_lang AND NOT set_kinds AND NOT set_name)),
    CHECK (pos IS NOT NULL OR set_lang OR set_kinds OR set_name)
);
CREATE INDEX probe_corrections_infohash_idx ON probe_corrections (infohash);
COMMENT ON INDEX probe_corrections_infohash_idx IS 'Detail page and probe writer: corrections of one torrent.';
COMMENT ON TABLE probe_corrections IS
    '[user] Track corrections the owner made while watching. Keyed by infohash, without a foreign key, so that they survive a reset of the crawl data. Retention: until the owner removes it.';
COMMENT ON COLUMN probe_corrections.file_i IS 'Position of the file in the info dict (torrent_files variant 0), from 0.';
COMMENT ON COLUMN probe_corrections.pos IS 'Position of the track in the file. Null: a track the probe missed.';
COMMENT ON COLUMN probe_corrections.lang IS 'With set_lang: the language, or null for "no language".';
COMMENT ON COLUMN probe_corrections.detected IS 'The track as detected at that time: shows when a newer probe makes the correction useless.';

-- ---------------------------------------------------------------------------------------------
-- 8. Titles: media, links, matching work, datasets
-- ---------------------------------------------------------------------------------------------

CREATE TABLE media (
    id             bigint      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    updated_at     timestamptz NOT NULL DEFAULT now(),
    imdb           integer     UNIQUE CHECK (imdb > 0),
    tmdb_movie     integer     UNIQUE,
    tmdb_tv        integer     UNIQUE,
    tvdb           integer     UNIQUE,
    mal            integer     UNIQUE,
    anilist        integer     UNIQUE,
    anidb          integer     UNIQUE,
    year           integer,
    end_year       integer,
    votes          integer,
    runtime_min    integer,
    rating         real,
    kind           text        NOT NULL CHECK (kind IN ('movie', 'series', 'anime')),
    title          text        NOT NULL,
    original_title text,
    genres         text[]      NOT NULL DEFAULT '{}'
);
COMMENT ON TABLE media IS
    '[cache] A film, series or anime that a torrent is or was linked to. Private: IMDb data is not republished. Retention: for ever, about 100 thousand rows.';
COMMENT ON COLUMN media.imdb IS
    'The number in ttNNNNNNN, as in imdb_titles.id. Text form: tt and at least 7 digits, zero padded. 0 and numbers over 2147483647 occur in events: the parser drops them.';

CREATE TABLE media_extra (
    media_id   bigint      NOT NULL REFERENCES media (id) ON DELETE CASCADE,
    source     text        NOT NULL,
    lang       text        NOT NULL DEFAULT '',
    fetched_at timestamptz NOT NULL DEFAULT now(),
    doc        jsonb       COMPRESSION lz4 NOT NULL,
    PRIMARY KEY (media_id, source, lang)
);
CREATE INDEX media_extra_fetched_idx ON media_extra (fetched_at);
COMMENT ON INDEX media_extra_fetched_idx IS 'Purge of old TMDB answers.';
COMMENT ON TABLE media_extra IS
    '[cache] TMDB answers per title and language. Retention: under 6 months (TMDB terms).';

CREATE TABLE torrent_media (
    torrent_id      bigint      PRIMARY KEY REFERENCES torrents (id) ON DELETE CASCADE,
    media_id        bigint      NOT NULL REFERENCES media (id) ON DELETE CASCADE,
    matched_at      timestamptz NOT NULL DEFAULT now(),
    season          integer,
    episode         integer,
    confidence      real        NOT NULL CHECK (confidence BETWEEN 0 AND 1),
    matcher_version smallint    NOT NULL,
    method          text        NOT NULL CHECK (method IN ('itag', 'desc_link', 'offline_title',
                                                           'api_search', 'manual'))
);
CREATE INDEX torrent_media_media_id_idx ON torrent_media (media_id);
COMMENT ON INDEX torrent_media_media_id_idx IS 'Title page: torrents of one title; and re-indexing when a title changes.';
COMMENT ON TABLE torrent_media IS
    '[cache] Which title a torrent is, found by a matcher; one per torrent. A matcher never overwrites method manual. Retention: with its torrent.';
COMMENT ON COLUMN torrent_media.matcher_version IS
    'Which matcher wrote the link, and its version: from 1000 the anime matcher, below it the IMDb and TMDB one.';

CREATE TABLE enrich_retry (
    torrent_id bigint      NOT NULL REFERENCES torrents (id) ON DELETE CASCADE,
    due_at     timestamptz NOT NULL DEFAULT now(),
    matcher    smallint    NOT NULL CHECK (matcher IN (1, 2)),
    attempts   smallint    NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    PRIMARY KEY (torrent_id, matcher)
) WITH (autovacuum_vacuum_scale_factor = 0.05);
CREATE INDEX enrich_retry_due_idx ON enrich_retry (matcher, due_at);
COMMENT ON INDEX enrich_retry_due_idx IS 'Each matcher: the next torrents to look at again.';
COMMENT ON TABLE enrich_retry IS
    '[queue] Torrents a matcher must look at AGAIN. A new torrent needs no row: each matcher follows torrents.id with a row in jobs. A torrent that gets a second source (a listing, or its dict) is queued here for both matchers, because the followers may have passed it. No title found: due again after 7, 14, 28 ... days, never on every dataset import. While the anime matcher is off (MAGNETAR_ANIME_DB=false) nobody reads its rows (matcher 2): they stay and their number grows, one per torrent that gets a second source, until it is on again. Retention: deleted when a title is found or after 6 attempts; the rows of a matcher that is off are kept.';
COMMENT ON COLUMN enrich_retry.matcher IS '1 IMDb and TMDB, 2 anime.';
COMMENT ON COLUMN enrich_retry.due_at IS
    'Also the guard against a lost update: a pass changes or deletes a row only if due_at is still what it read. So a re-queue always writes due_at = now(), never least(due_at, now()).';

CREATE TABLE enrich_id_pairs (
    torrent_id bigint   NOT NULL REFERENCES torrents (id) ON DELETE CASCADE,
    value      integer  NOT NULL,
    imdb       integer  NOT NULL,
    kind       smallint NOT NULL CHECK (kind BETWEEN 0 AND 5),
    PRIMARY KEY (kind, value, torrent_id)
);
CREATE INDEX enrich_id_pairs_torrent_idx ON enrich_id_pairs (torrent_id);
COMMENT ON INDEX enrich_id_pairs_torrent_idx IS 'Rewrite of the pairs of one torrent; and the cascade from torrents.';
COMMENT ON TABLE enrich_id_pairs IS
    '[cache] External ids seen beside an IMDb id in one torrent: tells a real pair from a link that comes with a template. Retention: with its torrent.';
COMMENT ON COLUMN enrich_id_pairs.kind IS '0 tmdb_movie, 1 tmdb_tv, 2 tvdb, 3 mal, 4 anilist, 5 anidb.';

CREATE TABLE imdb_titles (
    id             integer  PRIMARY KEY,
    year           smallint,
    end_year       smallint,
    title_type     smallint NOT NULL,
    runtime_min    integer,
    votes          integer  NOT NULL DEFAULT 0,
    rating         real,
    title          text     NOT NULL,
    original_title text,
    genres         text[]   NOT NULL DEFAULT '{}'
);
COMMENT ON TABLE imdb_titles IS
    '[cache] IMDb dataset, private use only. Logged on purpose: an UNLOGGED table is emptied by a crash. Retention: replaced as a whole by the importer, which loads logged *_new tables with the same comments, checks and index names and swaps them in (one of the two places outside migrations where DDL is allowed; the other is the partitions).';

CREATE TABLE imdb_names (
    id     integer  NOT NULL,
    source smallint NOT NULL CHECK (source IN (1, 2, 3)),
    norm   text     COLLATE "C" NOT NULL
);
CREATE INDEX imdb_names_norm_idx ON imdb_names (norm);
COMMENT ON INDEX imdb_names_norm_idx IS 'Title matching: exact normalised name.';
CREATE INDEX imdb_names_trgm_idx ON imdb_names USING gin (norm gin_trgm_ops);
COMMENT ON INDEX imdb_names_trgm_idx IS 'Title matching: similar names, when the exact lookup finds nothing.';
COMMENT ON TABLE imdb_names IS
    '[cache] Normalised names of imdb_titles. No primary key: loaded by COPY and only ever replaced as a whole. Retention: with imdb_titles.';
COMMENT ON COLUMN imdb_names.source IS '1 primary, 2 original, 3 other (akas).';

CREATE TABLE imdb_episodes (
    bucket integer PRIMARY KEY,
    data   bytea   NOT NULL CHECK (octet_length(data) % 9 = 0)
);
COMMENT ON TABLE imdb_episodes IS
    '[cache] Episode to series, packed: one row per 256 ids, 9 bytes per episode (enrich::imdb::episode_record). Retention: with imdb_titles.';

CREATE TABLE imdb_datasets (
    name          text        PRIMARY KEY,
    last_modified text,
    bytes         bigint      NOT NULL,
    rows          bigint      NOT NULL,
    imported_at   timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE imdb_datasets IS '[state] Last import of each IMDb file. Retention: one row per file.';
COMMENT ON COLUMN imdb_datasets.last_modified IS 'HTTP header, kept as sent: it goes back in If-Modified-Since.';

CREATE TABLE anime_entries (
    id            integer PRIMARY KEY,
    mal           integer,
    anilist       integer,
    anidb         integer,
    kitsu         integer,
    episodes      integer,
    year          integer,
    duration_secs integer,
    score         real,
    title         text    NOT NULL,
    kind          text    NOT NULL,
    season        text,
    status        text,
    picture       text,
    synonyms      text[]  NOT NULL DEFAULT '{}',
    tags          text[]  NOT NULL DEFAULT '{}'
);
COMMENT ON TABLE anime_entries IS
    '[cache] anime-offline-database, read in full into memory. id: position in the file. Retention: replaced as a whole.';

CREATE TABLE anime_mappings (
    id          integer   PRIMARY KEY,
    mal         integer,
    anilist     integer,
    anidb       integer,
    tmdb_tv     integer,
    tvdb        integer,
    season_tvdb integer,
    season_tmdb integer,
    offset_tvdb integer,
    offset_tmdb integer,
    kind        text,
    imdb        integer[] NOT NULL DEFAULT '{}',
    tmdb_movie  integer[] NOT NULL DEFAULT '{}'
);
COMMENT ON TABLE anime_mappings IS
    '[cache] Fribb anime-lists: ids of one anime on other sites, read in full into memory. Retention: replaced as a whole.';

CREATE TABLE anime_datasets (
    name          text        PRIMARY KEY,
    source        text        NOT NULL,
    version       text,
    etag          text,
    last_modified text,
    sha256        text        NOT NULL,
    rows          integer     NOT NULL,
    imported_at   timestamptz NOT NULL,
    checked_at    timestamptz NOT NULL
);
COMMENT ON TABLE anime_datasets IS
    '[state] Last import of each anime dataset and its HTTP validators. Retention: one row per dataset.';
COMMENT ON COLUMN anime_datasets.sha256 IS 'Hex, as in the published checksum file; never compared with a hash column.';

-- ---------------------------------------------------------------------------------------------
-- 9. Search index feed
-- ---------------------------------------------------------------------------------------------

CREATE TABLE search_changes (
    id         bigint      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    torrent_id bigint      NOT NULL,
    queued_at  timestamptz NOT NULL DEFAULT now()
) WITH (autovacuum_vacuum_scale_factor = 0, autovacuum_vacuum_threshold = 10000,
        autovacuum_vacuum_insert_scale_factor = 0, autovacuum_vacuum_insert_threshold = 50000);
COMMENT ON TABLE search_changes IS
    '[queue] Torrents whose Tantivy document is out of date. Append only; a torrent can be there twice. The indexer deletes exactly the ids it applied, never a range: a smaller id can commit later. No foreign key: a deleted torrent must still leave the index.';

-- ---------------------------------------------------------------------------------------------
-- 10. Crawl map (no address, raw or hashed, in any column: D101)
-- ---------------------------------------------------------------------------------------------

CREATE TABLE geo_counts_hourly (
    bucket_at timestamptz NOT NULL,
    value     bigint      NOT NULL,
    asn       integer     NOT NULL,
    layer     text        NOT NULL CHECK (layer IN ('dht', 'nostr')),
    metric    text        NOT NULL,
    cc        text        NOT NULL CHECK (octet_length(cc) <= 2),
    PRIMARY KEY (bucket_at, layer, metric, cc, asn)
);
COMMENT ON TABLE geo_counts_hourly IS
    '[cache] Discoveries by country and network, per hour. Empty cc and asn 0: unknown. One writer, which adds up in memory. Retention: 49 hours.';

CREATE TABLE geo_counts_total (
    value  bigint  NOT NULL,
    asn    integer NOT NULL,
    layer  text    NOT NULL CHECK (layer IN ('dht', 'nostr')),
    metric text    NOT NULL,
    cc     text    NOT NULL CHECK (octet_length(cc) <= 2),
    PRIMARY KEY (layer, metric, cc, asn)
);
COMMENT ON TABLE geo_counts_total IS
    '[cache] The same counts since app_state crawl_map_since, by the same writer. Retention: for ever, bounded by the number of networks.';

CREATE TABLE geo_as_names (
    asn        integer     PRIMARY KEY CHECK (asn > 0),
    org        text        NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE geo_as_names IS
    '[cache] Public name of each network number. Retention: for ever, bounded by the number of networks.';

-- ---------------------------------------------------------------------------------------------
-- 11. The owner's searches and sessions
-- ---------------------------------------------------------------------------------------------

CREATE TABLE saved_searches (
    id                bigint      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    last_checked_at   timestamptz,
    seen_created_unix bigint,
    notify            boolean     NOT NULL DEFAULT false,
    name              text        NOT NULL,
    query             jsonb       NOT NULL CHECK (jsonb_typeof(query) = 'object')
);
COMMENT ON TABLE saved_searches IS
    '[user] Saved searches. Retention: until the owner removes it.';
COMMENT ON COLUMN saved_searches.seen_created_unix IS
    'Date of the newest result already notified, on the date the API shows (event time, or first_seen_at).';

CREATE TABLE web_sessions (
    id_hash      bytea       PRIMARY KEY CHECK (octet_length(id_hash) = 32),
    created_at   timestamptz NOT NULL DEFAULT now(),
    expires_at   timestamptz NOT NULL,
    last_seen_at timestamptz NOT NULL DEFAULT now(),
    csrf         text        NOT NULL,
    token_fp     text        NOT NULL,
    user_agent   text        CHECK (octet_length(user_agent) <= 200)
);
CREATE INDEX web_sessions_expires_idx ON web_sessions (expires_at);
COMMENT ON INDEX web_sessions_expires_idx IS 'Purge of expired sessions.';
COMMENT ON TABLE web_sessions IS
    '[user] Browser sessions: only the sha256 of the cookie. Retention: until expires_at, sign-out, or a change of the API token.';
COMMENT ON COLUMN web_sessions.token_fp IS 'Fingerprint of the API token the session was opened with; another one ends the session.';

-- ---------------------------------------------------------------------------------------------
-- 12. Triggers: they tell the search index and count torrents and relays, nothing else.
--     All are per statement and only append rows; none updates a shared row.
--     liveness has none on purpose: its writer queues a change only when peers_moved().
--     The four marked "bulk load" stay silent during "magnetar-server import", which sets
--     magnetar.bulk_load = on in its own transactions, then sets the counters itself and has the
--     whole index built.
-- ---------------------------------------------------------------------------------------------

CREATE FUNCTION torrents_after_insert() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_changes (torrent_id) SELECT id FROM new_rows ORDER BY id;
    INSERT INTO counter_deltas (metric, n)
        SELECT v.metric, c.n FROM (SELECT count(*) AS n FROM new_rows) c
        CROSS JOIN (VALUES ('torrents'), ('torrents_added')) AS v (metric)
        WHERE c.n > 0;
    RETURN NULL;
END
$$;
CREATE TRIGGER torrents_after_insert AFTER INSERT ON torrents
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT                                                            -- bulk load
    WHEN (current_setting('magnetar.bulk_load', true) IS DISTINCT FROM 'on')
    EXECUTE FUNCTION torrents_after_insert();

CREATE FUNCTION torrents_after_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_changes (torrent_id)
        SELECT n.id FROM new_rows n JOIN old_rows o ON o.id = n.id
        WHERE (n.first_seen_at, n.fetched_at, n.title, n.category, n.total_size, n.file_count,
               n.attrs)
              IS DISTINCT FROM
              (o.first_seen_at, o.fetched_at, o.title, o.category, o.total_size, o.file_count,
               o.attrs)
        ORDER BY n.id;
    RETURN NULL;
END
$$;
CREATE TRIGGER torrents_after_update AFTER UPDATE ON torrents
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION torrents_after_update();

CREATE FUNCTION torrents_after_delete() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_changes (torrent_id) SELECT id FROM old_rows ORDER BY id;
    INSERT INTO counter_deltas (metric, n)
        SELECT 'torrents', -c.n FROM (SELECT count(*) AS n FROM old_rows) c WHERE c.n > 0;
    RETURN NULL;
END
$$;
CREATE TRIGGER torrents_after_delete AFTER DELETE ON torrents
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION torrents_after_delete();

-- For tables with a torrent_id column.
CREATE FUNCTION search_changes_new() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_changes (torrent_id) SELECT DISTINCT torrent_id FROM new_rows;
    RETURN NULL;
END
$$;
CREATE FUNCTION search_changes_old() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_changes (torrent_id) SELECT DISTINCT torrent_id FROM old_rows;
    RETURN NULL;
END
$$;

CREATE TRIGGER listings_after_insert AFTER INSERT ON listings
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT                                                            -- bulk load
    WHEN (current_setting('magnetar.bulk_load', true) IS DISTINCT FROM 'on')
    EXECUTE FUNCTION search_changes_new();
CREATE TRIGGER listings_after_update AFTER UPDATE ON listings
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new();

-- A torrent with neither a dict nor a listing has nothing left to show. The lock comes first, in
-- a statement of its own: it waits for a transaction that is adding a listing, and the DELETE
-- then sees that listing, because each statement of a READ COMMITTED transaction has a new
-- snapshot. In one statement, the torrent and the new listing would both be lost.
CREATE FUNCTION listings_after_delete() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_changes (torrent_id) SELECT DISTINCT torrent_id FROM old_rows;
    PERFORM 1 FROM torrents WHERE id IN (SELECT torrent_id FROM old_rows) ORDER BY id FOR UPDATE;
    DELETE FROM torrents t
        WHERE t.id IN (SELECT torrent_id FROM old_rows) AND t.fetched_at IS NULL
          AND NOT EXISTS (SELECT 1 FROM listings l WHERE l.torrent_id = t.id);
    RETURN NULL;
END
$$;
CREATE TRIGGER listings_after_delete AFTER DELETE ON listings
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION listings_after_delete();

CREATE TRIGGER torrent_media_after_insert AFTER INSERT ON torrent_media
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new();
CREATE TRIGGER torrent_media_after_update AFTER UPDATE ON torrent_media
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new();
CREATE TRIGGER torrent_media_after_delete AFTER DELETE ON torrent_media
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION search_changes_old();

CREATE TRIGGER probes_after_insert AFTER INSERT ON probes
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT                                                            -- bulk load
    WHEN (current_setting('magnetar.bulk_load', true) IS DISTINCT FROM 'on')
    EXECUTE FUNCTION search_changes_new();
CREATE TRIGGER probes_after_update AFTER UPDATE ON probes
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new();
CREATE TRIGGER probes_after_delete AFTER DELETE ON probes
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION search_changes_old();

CREATE FUNCTION relays_after_insert() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO counter_deltas (metric, n)
        SELECT 'relays_discovered', c.n FROM (SELECT count(*) AS n FROM new_rows) c WHERE c.n > 0;
    RETURN NULL;
END
$$;
CREATE TRIGGER relays_after_insert AFTER INSERT ON relays
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT                                                            -- bulk load
    WHEN (current_setting('magnetar.bulk_load', true) IS DISTINCT FROM 'on')
    EXECUTE FUNCTION relays_after_insert();

-- Only the fields the index holds; the weekly IMDb refresh rewrites votes everywhere.
CREATE FUNCTION media_after_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_changes (torrent_id)
        SELECT tm.torrent_id FROM new_rows n
        JOIN old_rows o ON o.id = n.id
        JOIN torrent_media tm ON tm.media_id = n.id
        WHERE (n.kind, n.title, n.year, n.rating, n.genres)
              IS DISTINCT FROM (o.kind, o.title, o.year, o.rating, o.genres);
    RETURN NULL;
END
$$;
CREATE TRIGGER media_after_update AFTER UPDATE ON media
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION media_after_update();

-- The listings of a blocked publisher are left out of the documents.
CREATE FUNCTION local_overrides_new() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_changes (torrent_id)
        SELECT DISTINCT l.torrent_id FROM listings l JOIN new_rows n ON n.pubkey = l.publisher;
    RETURN NULL;
END
$$;
CREATE FUNCTION local_overrides_old() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_changes (torrent_id)
        SELECT DISTINCT l.torrent_id FROM listings l JOIN old_rows o ON o.pubkey = l.publisher;
    RETURN NULL;
END
$$;
CREATE TRIGGER local_overrides_after_insert AFTER INSERT ON local_overrides
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION local_overrides_new();
CREATE TRIGGER local_overrides_after_update AFTER UPDATE ON local_overrides
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION local_overrides_new();
CREATE TRIGGER local_overrides_after_delete AFTER DELETE ON local_overrides
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION local_overrides_old();

-- ---------------------------------------------------------------------------------------------
-- 13. Functions called by the server, and the one view
-- ---------------------------------------------------------------------------------------------

CREATE FUNCTION counters_fold() RETURNS void LANGUAGE sql AS $$
    WITH d AS (
        DELETE FROM counter_deltas RETURNING metric, n, at
    ), totals AS (
        INSERT INTO counters AS c (metric, total)
        SELECT metric, sum(n)::bigint FROM d GROUP BY metric ORDER BY metric
        ON CONFLICT (metric) DO UPDATE SET total = c.total + EXCLUDED.total
    )
    INSERT INTO stats_series AS s (metric, bucket_at, value)
    SELECT metric, date_bin(interval '1 hour', at, timestamptz '2026-01-01 00:00:00+00'),
           sum(n)::bigint
    FROM d WHERE metric <> 'torrents' GROUP BY 1, 2 ORDER BY 1, 2
    ON CONFLICT (metric, bucket_at) DO UPDATE SET value = s.value + EXCLUDED.value
$$;
COMMENT ON FUNCTION counters_fold() IS
    'Moves the increments into counters and the hourly series: the only code that updates them. torrents is a level, not a flow, so it has no series.';

CREATE FUNCTION forget_dicts(ids bigint[]) RETURNS SETOF bigint LANGUAGE plpgsql AS $$
BEGIN
    -- First and alone, for the reason given at listings_after_delete().
    PERFORM 1 FROM torrents WHERE id = ANY (ids) ORDER BY id FOR UPDATE;
    DELETE FROM torrents t
        WHERE t.id = ANY (ids)
          AND NOT EXISTS (SELECT 1 FROM listings l WHERE l.torrent_id = t.id);
    DELETE FROM probes WHERE torrent_id = ANY (ids);
    -- A listing that claims the same list keeps it, as a list of its own.
    WITH shared AS (
        SELECT l.torrent_id, (SELECT max(f.variant) + 1 FROM torrent_files f
                              WHERE f.torrent_id = l.torrent_id)::smallint AS variant
        FROM listings l WHERE l.torrent_id = ANY (ids) AND l.files_variant = 0
        GROUP BY l.torrent_id
    ), moved AS (
        UPDATE torrent_files f SET variant = s.variant FROM shared s
        WHERE f.torrent_id = s.torrent_id AND f.variant = 0
    )
    UPDATE listings l SET files_variant = s.variant FROM shared s
        WHERE l.torrent_id = s.torrent_id AND l.files_variant = 0;
    DELETE FROM torrent_files WHERE torrent_id = ANY (ids) AND variant = 0;
    RETURN QUERY
        UPDATE torrents t SET fetched_at = NULL, total_size = NULL, file_count = NULL,
            metadata_size = NULL, piece_length = NULL, peers_seen = 0, category = NULL,
            discovered_via = NULL, supplied_by = NULL, title = NULL, attrs = NULL
        WHERE t.id = ANY (ids) AND t.fetched_at IS NOT NULL RETURNING t.id;
END
$$;
COMMENT ON FUNCTION forget_dicts(bigint[]) IS
    'Removes what came from info dicts: a block, a sweep, or a leaked worker token. A torrent that a publisher also listed stays, without its dict; the others are deleted. Returns the torrents that stay: their attrs are null, because they may come from the removed name, and the caller must write them again from the listing before it commits.';

CREATE VIEW torrent_rows AS
    SELECT l.torrent_id, t.infohash, s.name AS origin, l.id AS listing_id, l.event_id,
           l.publisher, l.created_unix, l.trust, l.title, l.description, l.category,
           l.category_path, l.external_ids, l.total_size, l.file_count, f.paths, f.sizes
    FROM listings l
    JOIN torrents t ON t.id = l.torrent_id
    JOIN sources s ON s.id = l.source_id
    LEFT JOIN torrent_files f ON f.torrent_id = l.torrent_id AND f.variant = l.files_variant
    UNION ALL
    SELECT t.id, t.infohash, 'dht'::text, NULL::bigint, NULL::bytea,
           NULL::bytea, extract(epoch FROM t.first_seen_at)::bigint, (-1)::smallint, t.title,
           ''::text, t.category, '{}'::text[], '[]'::jsonb, t.total_size, t.file_count, f.paths,
           f.sizes
    FROM torrents t
    LEFT JOIN torrent_files f ON f.torrent_id = t.id AND f.variant = 0
    WHERE t.fetched_at IS NOT NULL;
COMMENT ON VIEW torrent_rows IS
    'One row per name a torrent goes by: each listing, then the dict (trust -1). For matchers and parsers; always filter by torrent_id. ORDER BY trust DESC, created_unix, listing_id puts the one to display first, once blocked publishers are left out.';

-- ---------------------------------------------------------------------------------------------
-- 14. First rows
-- ---------------------------------------------------------------------------------------------

-- search_intent is written with a synchronous commit before each Tantivy commit; search_applied
-- after it, together with the delete from search_changes. Only search_applied is compared with
-- the index at start: an intent above it is a crash in between, and the rows are still queued.
INSERT INTO app_state (key, num) VALUES
    ('graph_version', 1),
    ('dht_blocklist_version', 0),
    ('search_intent', 0),
    ('search_applied', 0),
    ('stats_since', extract(epoch FROM now())::bigint),
    ('crawl_map_since', extract(epoch FROM now())::bigint);
INSERT INTO app_state (key, doc) VALUES
    ('search_index_id', to_jsonb(gen_random_uuid()::text));
INSERT INTO counters (metric, total) VALUES ('torrents', 0);
