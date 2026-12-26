-- The schema of a Magnetar database of 2026: its 23 migrations one after the other, as they were, and
-- the table in which sqlx recorded them. For the tests of `magnetar-server import`, which reads such a
-- database. Never edited: databases with this schema exist.

-- ===== 20261025000000_init.sql =====

-- Magnetar server schema (ARCHITECTURE.md §4-§5, wot-relays.md §9, rust-crates.md §9).
-- Hex ids/pubkeys are lowercase text with the "C" collation so ordering is bytewise.

CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- Every stored event, verbatim (re-served by the relay endpoint and NIP-77).
CREATE TABLE events (
    id          text COLLATE "C" PRIMARY KEY,
    pubkey      text COLLATE "C" NOT NULL,
    kind        integer NOT NULL,
    created_at  bigint NOT NULL CHECK (created_at >= 0),
    raw         text NOT NULL,
    received_at bigint NOT NULL
);
CREATE INDEX events_kind_ts_id ON events (kind, created_at, id);
CREATE INDEX events_pubkey_kind ON events (pubkey, kind, created_at);
CREATE INDEX events_created_at ON events (created_at);

-- First value of every single-letter tag, for REQ #e/#x/#t/... filters.
CREATE TABLE event_tags (
    event_id text COLLATE "C" NOT NULL REFERENCES events (id) ON DELETE CASCADE,
    name     text COLLATE "C" NOT NULL,
    value    text COLLATE "C" NOT NULL,
    PRIMARY KEY (name, value, event_id)
);
CREATE INDEX event_tags_event ON event_tags (event_id);

-- One row per kind-2003 event (D6); grouped by infohash for presentation.
CREATE TABLE torrents (
    event_id      text COLLATE "C" PRIMARY KEY REFERENCES events (id) ON DELETE CASCADE,
    pubkey        text COLLATE "C" NOT NULL,
    created_at    bigint NOT NULL,
    infohash      text COLLATE "C" NOT NULL,
    infohash_v2   text,
    title         text NOT NULL DEFAULT '',
    description   text NOT NULL DEFAULT '',
    files         jsonb NOT NULL DEFAULT '[]',
    file_count    integer NOT NULL DEFAULT 0,
    files_text    text NOT NULL DEFAULT '',
    total_size    bigint,
    trackers      text[] NOT NULL DEFAULT '{}',
    category      text NOT NULL,
    category_path text[] NOT NULL DEFAULT '{}',
    hashtags      text[] NOT NULL DEFAULT '{}',
    external_ids  jsonb NOT NULL DEFAULT '[]',
    source_url    text,
    published_at  bigint,
    pow_bits      smallint NOT NULL DEFAULT 0,
    pow_committed smallint,
    -- clamp(publisher score + pow_bonus(pow_bits)), refreshed by put_trust.
    trust         smallint NOT NULL DEFAULT 0,
    search_tsv    tsvector GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', regexp_replace(coalesce(title, ''), '[._\-\[\]()+]+', ' ', 'g')), 'A') ||
        setweight(to_tsvector('simple', regexp_replace(coalesce(files_text, ''), '[._\-\[\]()+/]+', ' ', 'g')), 'B') ||
        setweight(to_tsvector('english', coalesce(description, '')), 'C')
    ) STORED
);
CREATE INDEX torrents_infohash ON torrents (infohash);
CREATE INDEX torrents_pubkey ON torrents (pubkey, created_at);
CREATE INDEX torrents_created_at ON torrents (created_at);
CREATE INDEX torrents_search_tsv ON torrents USING GIN (search_tsv);
CREATE INDEX torrents_title_trgm ON torrents USING GIN (lower(title) gin_trgm_ops);

CREATE TABLE comments (
    event_id         text COLLATE "C" PRIMARY KEY REFERENCES events (id) ON DELETE CASCADE,
    pubkey           text COLLATE "C" NOT NULL,
    created_at       bigint NOT NULL,
    kind             integer NOT NULL,
    torrent_event_id text COLLATE "C" NOT NULL,
    content          text NOT NULL
);
CREATE INDEX comments_torrent ON comments (torrent_event_id, created_at);
CREATE INDEX comments_pubkey ON comments (pubkey);

-- Replaceable heads: newest per (pubkey, kind, d); lowest id wins a created_at tie.
CREATE TABLE replaceable_heads (
    pubkey     text COLLATE "C" NOT NULL,
    kind       integer NOT NULL,
    d          text NOT NULL DEFAULT '',
    created_at bigint NOT NULL,
    event_id   text COLLATE "C" NOT NULL,
    PRIMARY KEY (pubkey, kind, d)
);

CREATE TABLE follows (
    follower text COLLATE "C" NOT NULL,
    followee text COLLATE "C" NOT NULL,
    PRIMARY KEY (follower, followee)
);
CREATE INDEX follows_followee ON follows (followee);

CREATE TABLE mutes (
    muter       text COLLATE "C" NOT NULL,
    target      text COLLATE "C" NOT NULL,
    source_kind integer NOT NULL,
    PRIMARY KEY (muter, target, source_kind)
);

CREATE TABLE reports (
    event_id    text COLLATE "C" PRIMARY KEY,
    reporter    text COLLATE "C" NOT NULL,
    target      text COLLATE "C" NOT NULL,
    report_type text NOT NULL,
    created_at  bigint NOT NULL
);
CREATE INDEX reports_reporter ON reports (reporter);
CREATE INDEX reports_target ON reports (target);

CREATE TABLE relay_lists (
    pubkey text COLLATE "C" NOT NULL,
    url    text NOT NULL,
    read   boolean NOT NULL,
    write  boolean NOT NULL,
    PRIMARY KEY (pubkey, url)
);

CREATE TABLE relay_list_meta (
    pubkey    text COLLATE "C" PRIMARY KEY,
    oversized boolean NOT NULL,
    source    text NOT NULL CHECK (source IN ('nip65', 'kind3_content'))
);

CREATE TABLE profiles (
    pubkey     text COLLATE "C" PRIMARY KEY,
    name       text,
    created_at bigint NOT NULL
);

-- One cached score per publisher (for the configured root, which is stored alongside).
CREATE TABLE trust_cache (
    pubkey        text COLLATE "C" PRIMARY KEY,
    root          text,
    score         smallint NOT NULL,
    factors       jsonb NOT NULL,
    computed_at   bigint NOT NULL,
    graph_version bigint NOT NULL
);

CREATE TABLE local_overrides (
    pubkey     text COLLATE "C" PRIMARY KEY,
    action     text NOT NULL CHECK (action IN ('block', 'trust')),
    created_at bigint NOT NULL
);

CREATE TABLE relays (
    url                  text PRIMARY KEY,
    source               text NOT NULL,
    enabled              boolean NOT NULL DEFAULT true,
    last_ok              bigint,
    last_err             text,
    consecutive_failures integer NOT NULL DEFAULT 0,
    next_try_at          bigint NOT NULL DEFAULT 0,
    events_found         bigint NOT NULL DEFAULT 0,
    supports_neg         boolean
);

CREATE TABLE cursors (
    relay          text NOT NULL,
    kind           integer NOT NULL,
    newest_seen    bigint,
    backfill_until bigint,
    backfill_done  boolean NOT NULL DEFAULT false,
    PRIMARY KEY (relay, kind)
);

CREATE TABLE liveness (
    infohash        text COLLATE "C" PRIMARY KEY,
    seeders         integer,
    leechers        integer,
    completed       integer,
    dht_peers_est   integer,
    source          text NOT NULL,
    trackers_ok     integer NOT NULL,
    trackers_failed integer NOT NULL,
    checked_at      bigint NOT NULL,
    expires_at      bigint NOT NULL
);
CREATE INDEX liveness_expires ON liveness (expires_at);

CREATE TABLE settings (
    key   text PRIMARY KEY,
    value text NOT NULL
);

CREATE TABLE saved_searches (
    id                   bigserial PRIMARY KEY,
    name                 text NOT NULL,
    query                jsonb NOT NULL,
    notify               boolean NOT NULL DEFAULT false,
    last_checked         bigint,
    last_seen_created_at bigint
);

CREATE TABLE meta (
    key   text PRIMARY KEY,
    value bigint NOT NULL
);
INSERT INTO meta (key, value) VALUES ('graph_version', 1);

-- ===== 20261026000000_enrich_imdb.sql =====

-- Metadata enrichment (D40, docs/ENRICHMENT.md): shared media tables + the private IMDb dataset.
-- Enriched data stays on this server: never republished to Nostr (IMDb non-commercial terms).

-- One identified film / series / anime. Rows are created lazily, only for titles some torrent
-- links to (not one per IMDb title). External ids are unique when present.
CREATE TABLE media (
    id            bigserial PRIMARY KEY,
    kind          text NOT NULL CHECK (kind IN ('movie', 'series', 'anime')),
    imdb          text UNIQUE,
    tmdb_movie    integer,
    tmdb_tv       integer,
    tvdb          integer,
    mal           integer,
    anilist       integer,
    anidb         integer,
    title         text NOT NULL,
    original_title text,
    year          integer,
    end_year      integer,
    genres        text[] NOT NULL DEFAULT '{}',
    rating        real,
    votes         integer,
    runtime_min   integer,
    updated_at    bigint NOT NULL
);
CREATE UNIQUE INDEX media_tmdb_movie ON media (tmdb_movie) WHERE tmdb_movie IS NOT NULL;
CREATE UNIQUE INDEX media_tmdb_tv ON media (tmdb_tv) WHERE tmdb_tv IS NOT NULL;
CREATE UNIQUE INDEX media_tvdb ON media (tvdb) WHERE tvdb IS NOT NULL;
CREATE UNIQUE INDEX media_mal ON media (mal) WHERE mal IS NOT NULL;
CREATE UNIQUE INDEX media_anilist ON media (anilist) WHERE anilist IS NOT NULL;
CREATE UNIQUE INDEX media_anidb ON media (anidb) WHERE anidb IS NOT NULL;

-- Which media an infohash is (one link per infohash). method 'manual' is never overwritten.
CREATE TABLE torrent_media (
    infohash        text COLLATE "C" PRIMARY KEY,
    media_id        bigint NOT NULL REFERENCES media ON DELETE CASCADE,
    season          integer,
    episode         integer,
    method          text NOT NULL CHECK (method IN ('itag', 'desc_link', 'offline_title', 'api_search', 'manual')),
    confidence      real NOT NULL,
    matcher_version integer NOT NULL,
    matched_at      bigint NOT NULL
);
CREATE INDEX torrent_media_media ON torrent_media (media_id);

-- Private to the IMDb enricher: infohashes already looked at (matched or not) by a matcher
-- version, so the loop only touches new torrents, a newer matcher or a newer dataset.
-- A new event for the infohash deletes its row (PgStore::put_torrent), so links in a later
-- description are picked up. pending_title: title matching was wanted but found nothing (or no
-- dataset was loaded yet); retried after the next dataset import.
CREATE TABLE enrich_checked (
    infohash        text COLLATE "C" PRIMARY KEY,
    matcher_version integer NOT NULL,
    checked_at      bigint NOT NULL,
    pending_title   boolean NOT NULL DEFAULT false
);
CREATE INDEX enrich_checked_pending ON enrich_checked (checked_at) WHERE pending_title;

-- IMDb non-commercial datasets (datasets.imdbws.com), filtered to movie/tvMovie/video/tvSeries/
-- tvMiniSeries/tvSpecial (non-adult) + ratings. UNLOGGED: rebuilt from the downloaded files,
-- so WAL is skipped on import; after a crash Postgres truncates them and the next import
-- reloads them from the local files (enrich::imdb checks for an empty table).
CREATE UNLOGGED TABLE imdb_titles (
    id             integer PRIMARY KEY,   -- tconst without "tt"
    title_type     smallint NOT NULL,     -- core::enrich::imdb_match::TitleType
    title          text NOT NULL,
    original_title text,
    year           smallint,
    end_year       smallint,
    runtime_min    integer,
    genres         text[] NOT NULL DEFAULT '{}',
    rating         real,
    votes          integer NOT NULL DEFAULT 0
);

-- Normalised names (primaryTitle, originalTitle, optional akas) → title. Exact-match index plus
-- a trigram index for the low-confidence fuzzy fallback.
CREATE UNLOGGED TABLE imdb_names (
    norm   text COLLATE "C" NOT NULL,
    id     integer NOT NULL,
    source smallint NOT NULL              -- 1 primary, 2 original, 3 aka
);
CREATE INDEX imdb_names_norm ON imdb_names (norm);
CREATE INDEX imdb_names_trgm ON imdb_names USING GIN (norm gin_trgm_ops);

-- tvEpisode → parent series, so an i-tag / link to an episode resolves to its series.
-- ~9.7M episodes packed by tconst >> 8: one row per bucket, `data` = 9-byte records
-- [tconst & 0xff: u8][parent: u32 LE][season: i16 LE][episode: i16 LE] (i16::MIN = unknown).
-- 1 row per episode with a btree took 600 MB; packed it is ~10x smaller (docs/ENRICHMENT.md).
CREATE UNLOGGED TABLE imdb_episodes (
    bucket integer PRIMARY KEY,
    data   bytea NOT NULL
);

-- Last import per dataset file.
CREATE TABLE imdb_datasets (
    name          text PRIMARY KEY,       -- e.g. 'title.basics'
    last_modified text,                   -- HTTP Last-Modified of the imported file
    bytes         bigint NOT NULL,
    rows          bigint NOT NULL,
    imported_at   bigint NOT NULL
);

-- ===== 20261026000100_enrich_id_pairs.sql =====

-- D40 (review): private to the IMDb enricher. For each torrent that links an IMDb id, the other
-- external ids it carries, with that IMDb id. Description links of another kind are attached to
-- the IMDb row only when the evidence agrees: an id seen next to two different IMDb ids is a
-- template link (YGG's themoviedb.org/movie/324544 under other films' releases) and is never
-- attached; one seen next to a single IMDb id is, when it is deliberate (an i tag) or the
-- title of the TMDB-only row holding it is one of the IMDb title's names.
CREATE TABLE enrich_id_pairs (
    kind     smallint NOT NULL,             -- 0 tmdb_movie, 1 tmdb_tv, 2 tvdb, 3 mal, 4 anilist, 5 anidb
    value    integer NOT NULL,
    infohash text COLLATE "C" NOT NULL,
    imdb     integer NOT NULL,              -- tconst without "tt"
    PRIMARY KEY (kind, value, infohash)
);

-- ===== 20261027000100_anime_datasets.sql =====

-- Offline anime datasets (D41, docs/ENRICHMENT-ANIME.md). Private to crates/server/src/enrich_anime.rs.
-- Matches are written to the shared media / torrent_media tables (created by the IMDb migration);
-- nothing here references them, so this file does not depend on migration order.

-- anime-offline-database (cedya77 continuation of manami-project; ODbL 1.0 + DbCL 1.0).
-- Replaced wholesale on every import; id = position in the imported file.
CREATE TABLE anime_entries (
    id            integer PRIMARY KEY,
    mal           integer,
    anilist       integer,
    anidb         integer,
    kitsu         integer,
    title         text NOT NULL,
    synonyms      text[] NOT NULL DEFAULT '{}',
    kind          text NOT NULL,
    episodes      integer,
    season        text,
    year          integer,
    status        text,
    score         real,
    duration_secs integer,
    tags          text[] NOT NULL DEFAULT '{}',
    picture       text
);
CREATE INDEX anime_entries_mal ON anime_entries (mal) WHERE mal IS NOT NULL;

-- Fribb anime-lists anime-list-full.json: entry → TVDB / TMDB / IMDb with season and offset.
CREATE TABLE anime_mappings (
    id          integer PRIMARY KEY,
    kind        text,
    mal         integer,
    anilist     integer,
    anidb       integer,
    imdb        text[] NOT NULL DEFAULT '{}',
    tmdb_tv     integer,
    tmdb_movie  integer[] NOT NULL DEFAULT '{}',
    tvdb        integer,
    season_tvdb integer,
    season_tmdb integer,
    offset_tvdb integer,
    offset_tmdb integer
);

-- One row per dataset ('aod', 'fribb'): what was imported and the validators for conditional GET.
CREATE TABLE anime_datasets (
    name          text PRIMARY KEY,
    source        text NOT NULL,
    version       text,
    etag          text,
    last_modified text,
    sha256        text NOT NULL,
    rows          integer NOT NULL,
    imported_at   bigint NOT NULL,
    checked_at    bigint NOT NULL
);

-- Torrents the anime matcher has looked at, so unmatched ones are retried only when the
-- datasets or the matcher change.
CREATE TABLE anime_attempts (
    infohash        text COLLATE "C" PRIMARY KEY,
    dataset         text NOT NULL,
    matcher_version integer NOT NULL,
    matched         boolean NOT NULL,
    tried_at        bigint NOT NULL
);

-- ===== 20261027200000_tmdb_media_extra.sql =====

-- TMDB decoration cache (D42, docs/ENRICHMENT-TMDB.md). Owned by enrich/tmdb.
-- Needs `media` (enrich/imdb migration). Rows are refreshed or purged within 6 months
-- (TMDB API terms §1.C). source: 'tmdb' (details per lang), 'tmdb_season:<n>' (episode names per
-- lang), 'tmdb_find' (imdb -> tmdb lookup, lang ''), 'tmdb_image' (cached poster, lang '').
-- Merge/deploy only after enrich/imdb: fail with an explicit message instead of a bare
-- 'relation "media" does not exist' if that migration is missing.
DO $$
BEGIN
    IF to_regclass('media') IS NULL THEN
        RAISE EXCEPTION 'media_extra needs the media table from enrich/imdb (migration 20261026000000_enrich_imdb.sql): merge enrich/imdb before enrich/tmdb';
    END IF;
END
$$;
CREATE TABLE media_extra (
    media_id   bigint REFERENCES media (id) ON DELETE CASCADE,
    source     text,
    lang       text,
    json       jsonb NOT NULL,
    fetched_at bigint NOT NULL,
    PRIMARY KEY (media_id, source, lang)
);
CREATE INDEX media_extra_fetched ON media_extra (fetched_at);

-- ===== 20261028000000_search_index.sql =====

-- Search index support (ARCHITECTURE.md D43). The Tantivy index under <state dir>/search-index
-- is derived from these tables; Postgres stays the source of truth.

-- Change log for the index: every write that changes what a search returns for an infohash
-- appends a row here, from triggers, so no write path (store, enrichers, raw SQL) can forget.
-- Append-only, so a writer never waits on a row lock held by another transaction. The indexer
-- reads the oldest rows, re-indexes their infohashes, then deletes exactly the ids it read: a
-- row committed late with a lower id is simply picked up on the next pass.
CREATE TABLE search_changes (
    id        bigserial PRIMARY KEY,
    infohash  text COLLATE "C" NOT NULL,
    queued_at bigint NOT NULL
);

CREATE FUNCTION search_changes_mark(ihs text[]) RETURNS void LANGUAGE sql AS $$
    INSERT INTO search_changes (infohash, queued_at)
    SELECT DISTINCT ih, extract(epoch FROM now())::bigint FROM unnest(ihs) AS ih
    WHERE ih IS NOT NULL
$$;

-- Statement-level triggers with transition tables: one INSERT per statement, however many
-- rows it touched (put_trust updates a publisher's torrents in one statement).
CREATE FUNCTION search_changes_new_rows() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM search_changes_mark(ARRAY(SELECT infohash FROM new_rows));
    RETURN NULL;
END
$$;

CREATE FUNCTION search_changes_old_rows() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM search_changes_mark(ARRAY(SELECT infohash FROM old_rows));
    RETURN NULL;
END
$$;

CREATE TRIGGER search_changes_ins AFTER INSERT ON torrents
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE TRIGGER search_changes_upd AFTER UPDATE ON torrents
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE TRIGGER search_changes_del AFTER DELETE ON torrents
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_old_rows();

CREATE TRIGGER search_changes_ins AFTER INSERT ON liveness
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE TRIGGER search_changes_upd AFTER UPDATE ON liveness
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE TRIGGER search_changes_del AFTER DELETE ON liveness
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_old_rows();

CREATE TRIGGER search_changes_ins AFTER INSERT ON torrent_media
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE TRIGGER search_changes_upd AFTER UPDATE ON torrent_media
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE TRIGGER search_changes_del AFTER DELETE ON torrent_media
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_old_rows();

-- A media row change reaches every linked infohash, but only when a field the index holds
-- changed (the weekly IMDb refresh rewrites votes of every row).
CREATE FUNCTION search_changes_media() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM search_changes_mark(ARRAY(
        SELECT tm.infohash FROM new_rows n
        JOIN old_rows o ON o.id = n.id
        JOIN torrent_media tm ON tm.media_id = n.id
        WHERE (n.kind, n.title, n.year, n.rating, n.genres)
              IS DISTINCT FROM (o.kind, o.title, o.year, o.rating, o.genres)));
    RETURN NULL;
END
$$;
CREATE TRIGGER search_changes_upd AFTER UPDATE ON media
    REFERENCING NEW TABLE AS new_rows OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION search_changes_media();

-- Block/trust overrides are baked into the documents (a blocked publisher's events are left
-- out), so an override change re-indexes that publisher's torrents.
CREATE FUNCTION search_changes_overrides() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        PERFORM search_changes_mark(ARRAY(
            SELECT t.infohash FROM torrents t WHERE t.pubkey IN (SELECT pubkey FROM old_rows)));
    ELSE
        PERFORM search_changes_mark(ARRAY(
            SELECT t.infohash FROM torrents t WHERE t.pubkey IN (SELECT pubkey FROM new_rows)));
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER search_changes_ins AFTER INSERT ON local_overrides
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_overrides();
CREATE TRIGGER search_changes_upd AFTER UPDATE ON local_overrides
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_overrides();
CREATE TRIGGER search_changes_del AFTER DELETE ON local_overrides
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_overrides();

-- Counters for /api/v1/stats and the crawler's publisher ranking, which used to scan the whole
-- torrents table (wide rows: 3 GB for 466k events, 14 s cold for count(DISTINCT infohash)).
-- torrent_infohashes also gives the full index build a narrow keyset to walk.
CREATE TABLE torrent_infohashes (
    infohash text COLLATE "C" PRIMARY KEY,
    events   integer NOT NULL
);
CREATE TABLE publisher_counts (
    pubkey   text COLLATE "C" PRIMARY KEY,
    torrents integer NOT NULL
);
CREATE INDEX publisher_counts_rank ON publisher_counts (torrents DESC, pubkey);

INSERT INTO torrent_infohashes (infohash, events)
    SELECT infohash, count(*) FROM torrents GROUP BY infohash;
INSERT INTO publisher_counts (pubkey, torrents)
    SELECT pubkey, count(*) FROM torrents GROUP BY pubkey;
INSERT INTO meta (key, value) VALUES ('infohash_count', (SELECT count(*) FROM torrent_infohashes));

CREATE FUNCTION torrent_counts_ins() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    fresh bigint;
BEGIN
    WITH up AS (
        INSERT INTO torrent_infohashes AS ti (infohash, events)
        SELECT infohash, count(*) FROM new_rows GROUP BY infohash ORDER BY infohash
        ON CONFLICT (infohash) DO UPDATE SET events = ti.events + EXCLUDED.events
        RETURNING (xmax = 0) AS inserted)
    SELECT count(*) FILTER (WHERE inserted) INTO fresh FROM up;
    IF fresh > 0 THEN
        UPDATE meta SET value = value + fresh WHERE key = 'infohash_count';
    END IF;
    INSERT INTO publisher_counts AS pc (pubkey, torrents)
        SELECT pubkey, count(*) FROM new_rows GROUP BY pubkey ORDER BY pubkey
        ON CONFLICT (pubkey) DO UPDATE SET torrents = pc.torrents + EXCLUDED.torrents;
    RETURN NULL;
END
$$;

CREATE FUNCTION torrent_counts_del() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    gone bigint;
BEGIN
    UPDATE torrent_infohashes ti SET events = ti.events - d.n
        FROM (SELECT infohash, count(*) AS n FROM old_rows GROUP BY infohash) d
        WHERE ti.infohash = d.infohash;
    WITH del AS (DELETE FROM torrent_infohashes WHERE events <= 0
                 AND infohash IN (SELECT infohash FROM old_rows) RETURNING 1)
    SELECT count(*) INTO gone FROM del;
    IF gone > 0 THEN
        UPDATE meta SET value = value - gone WHERE key = 'infohash_count';
    END IF;
    UPDATE publisher_counts pc SET torrents = pc.torrents - d.n
        FROM (SELECT pubkey, count(*) AS n FROM old_rows GROUP BY pubkey) d
        WHERE pc.pubkey = d.pubkey;
    DELETE FROM publisher_counts WHERE torrents <= 0 AND pubkey IN (SELECT pubkey FROM old_rows);
    RETURN NULL;
END
$$;

CREATE TRIGGER torrent_counts_ins AFTER INSERT ON torrents
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION torrent_counts_ins();
CREATE TRIGGER torrent_counts_del AFTER DELETE ON torrents
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION torrent_counts_del();

-- Identifies this database to the index (an index built from another database is rebuilt).
INSERT INTO settings (key, value) VALUES ('search.index_id', to_json(gen_random_uuid()::text)::text)
    ON CONFLICT (key) DO NOTHING;

-- ===== 20261029000000_release_attrs.sql =====

-- Parsed release attributes per infohash (ARCHITECTURE.md D44, docs/FILTERS.md): resolution,
-- source, codecs, HDR, audio, languages, subtitles, group, season/episode, year, editions,
-- music/book formats. `attrs` is `core::release::ReleaseAttrs` as JSON; the columns the SQL
-- search filters on are generated from it, so writers only ever set `attrs`.
--
-- Written by `PgStore::put_torrent` for new infohashes (first event wins: same files, and the
-- title differences between publishers are minor) and by the backfill (`attrs::backfill`),
-- which re-parses rows whose `parser_version` is older than `release::PARSER_VERSION`.

-- jsonb array of strings → text[] (IMMUTABLE so generated columns can use it).
CREATE FUNCTION jsonb_text_array(j jsonb) RETURNS text[] LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT coalesce(array_agg(x ORDER BY ord), '{}')
    FROM jsonb_array_elements_text(CASE WHEN jsonb_typeof(j) = 'array' THEN j ELSE '[]' END)
         WITH ORDINALITY AS t(x, ord)
$$;

CREATE TABLE torrent_attrs (
    infohash       text COLLATE "C" PRIMARY KEY
                   REFERENCES torrent_infohashes (infohash) ON DELETE CASCADE,
    parser_version smallint NOT NULL,
    attrs          jsonb NOT NULL,
    resolution     text GENERATED ALWAYS AS (attrs ->> 'resolution') STORED,
    source         text GENERATED ALWAYS AS (attrs ->> 'source') STORED,
    video_codec    text GENERATED ALWAYS AS (attrs ->> 'video_codec') STORED,
    hdr            text[] GENERATED ALWAYS AS (jsonb_text_array(attrs -> 'hdr')) STORED,
    audio          text[] GENERATED ALWAYS AS (jsonb_text_array(attrs -> 'audio')) STORED,
    languages      text[] GENERATED ALWAYS AS (jsonb_text_array(attrs -> 'languages')) STORED,
    subtitles      text[] GENERATED ALWAYS AS (jsonb_text_array(attrs -> 'subtitles')) STORED,
    year           integer GENERATED ALWAYS AS ((attrs ->> 'year')::integer) STORED
);
-- The backfill looks for rows of an older parser.
CREATE INDEX torrent_attrs_version ON torrent_attrs (parser_version);

-- Attribute changes reach the search index like every other change (D43).
CREATE TRIGGER search_changes_ins AFTER INSERT ON torrent_attrs
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
-- A re-parse that comes out the same (only `parser_version` moves) is not a change.
CREATE FUNCTION search_changes_attrs() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM search_changes_mark(ARRAY(
        SELECT n.infohash FROM new_rows n JOIN old_rows o ON o.infohash = n.infohash
        WHERE n.attrs IS DISTINCT FROM o.attrs));
    RETURN NULL;
END
$$;
CREATE TRIGGER search_changes_upd AFTER UPDATE ON torrent_attrs
    REFERENCING NEW TABLE AS new_rows OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION search_changes_attrs();
CREATE TRIGGER search_changes_del AFTER DELETE ON torrent_attrs
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_old_rows();

-- ===== 20261030000000_liveness_schedule.sql =====

-- Seed checks at scale (ARCHITECTURE.md D45, docs/LIVENESS.md): a schedule row per infohash
-- that the checker picks due rows from through one index, and a downsampled history.

-- `due_at` is when the next check is due. A never-checked infohash has `due_at = -born`: due at
-- once, newest first, and ahead of every re-check (those are positive). `prio` picks the lane:
-- 3 viewed (detail page), 2 matches a saved search, 1 in search results, 0 the rest; a boost
-- lasts until `hot_until`, the first check after that puts the row back in lane 0.
CREATE TABLE liveness_schedule (
    infohash     text COLLATE "C" PRIMARY KEY
                 REFERENCES torrent_infohashes (infohash) ON DELETE CASCADE,
    born         bigint NOT NULL,
    due_at       bigint NOT NULL,
    prio         smallint NOT NULL DEFAULT 0,
    hot_until    bigint,
    checked_at   bigint,
    dead_streak  smallint NOT NULL DEFAULT 0,
    error_streak smallint NOT NULL DEFAULT 0,
    history_at   bigint
);
-- The due query reads each lane in due order and stops at the batch size.
CREATE INDEX liveness_schedule_due ON liveness_schedule (prio, due_at);

INSERT INTO liveness_schedule (infohash, born, due_at, checked_at, dead_streak, error_streak)
SELECT b.infohash, b.born, coalesce(l.expires_at, -b.born), l.checked_at,
       CASE WHEN greatest(l.seeders, l.dht_peers_est) = 0 THEN 1 ELSE 0 END,
       CASE WHEN l.source = 'none' THEN 1 ELSE 0 END
FROM (SELECT infohash, min(created_at) AS born FROM torrents GROUP BY infohash) b
JOIN torrent_infohashes ti ON ti.infohash = b.infohash
LEFT JOIN liveness l ON l.infohash = b.infohash;

-- New infohashes are scheduled by the insert itself; an earlier event of a known one moves
-- `born` back (and, while never checked, its place in the queue). Runs after
-- `torrent_counts_ins` (triggers fire in name order), which creates the torrent_infohashes row.
CREATE FUNCTION liveness_schedule_ins() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO liveness_schedule AS s (infohash, born, due_at)
        SELECT infohash, min(created_at), -min(created_at) FROM new_rows
        GROUP BY infohash ORDER BY infohash
        ON CONFLICT (infohash) DO UPDATE SET born = EXCLUDED.born,
            due_at = CASE WHEN s.checked_at IS NULL THEN EXCLUDED.due_at ELSE s.due_at END
        WHERE EXCLUDED.born < s.born;
    RETURN NULL;
END
$$;
CREATE TRIGGER torrent_schedule_ins AFTER INSERT ON torrents
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION liveness_schedule_ins();

-- Seeders/leechers over time: at most one point per infohash every ~6 h, unchanged values at
-- most weekly, kept 90 days (pruned by the checker). `at` grows with time, so a BRIN index
-- serves the pruning for a few pages.
CREATE TABLE liveness_history (
    infohash  text COLLATE "C" NOT NULL
              REFERENCES torrent_infohashes (infohash) ON DELETE CASCADE,
    at        bigint NOT NULL,
    seeders   integer,
    leechers  integer,
    peers_est integer,
    PRIMARY KEY (infohash, at)
);
CREATE INDEX liveness_history_at ON liveness_history USING brin (at);

-- The answers we already have are the first points.
INSERT INTO liveness_history (infohash, at, seeders, leechers, peers_est)
SELECT l.infohash, l.checked_at, l.seeders, l.leechers, l.dht_peers_est
FROM liveness l JOIN torrent_infohashes ti ON ti.infohash = l.infohash
WHERE l.source <> 'none';
UPDATE liveness_schedule s SET history_at = l.checked_at
FROM liveness l WHERE l.infohash = s.infohash AND l.source <> 'none';

-- ===== 20261030000100_drop_liveness_expires.sql =====

-- The due query reads `liveness_schedule` since D45, so nothing uses this index any more; it
-- only cost an index write per check and kept updates of `liveness` from being HOT.
DROP INDEX IF EXISTS liveness_expires;

-- ===== 20261031000000_stats_series.sql =====

-- Activity charts (ARCHITECTURE.md D47, docs/STATS.md): one row per metric and hour (UTC).
-- Counters add up within their hour: `torrents_added` and `relays_discovered` by the triggers
-- below, `crawl_events` and `liveness_checks` by the daemons. Gauges (`db_size`) keep the last
-- sample of their hour, written by the stats loop. `torrents_published` holds whole days
-- (bucket = day start) and is recomputed by the stats loop from `liveness_schedule.born`.
CREATE TABLE stats_series (
    metric text NOT NULL,
    bucket bigint NOT NULL,
    value  bigint NOT NULL,
    PRIMARY KEY (metric, bucket)
);

-- Add `n` to the current hour of a counter (transaction time, like every row it counts).
CREATE FUNCTION stats_bump(m text, n bigint) RETURNS void LANGUAGE sql AS $$
    INSERT INTO stats_series AS s (metric, bucket, value)
    VALUES (m, (extract(epoch FROM now())::bigint / 3600) * 3600, n)
    ON CONFLICT (metric, bucket) DO UPDATE SET value = s.value + EXCLUDED.value
$$;

-- New infohashes are counted where `meta.infohash_count` already is (D43's counter trigger),
-- so the two never disagree and no extra trigger runs per insert.
CREATE OR REPLACE FUNCTION torrent_counts_ins() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    fresh bigint;
BEGIN
    WITH up AS (
        INSERT INTO torrent_infohashes AS ti (infohash, events)
        SELECT infohash, count(*) FROM new_rows GROUP BY infohash ORDER BY infohash
        ON CONFLICT (infohash) DO UPDATE SET events = ti.events + EXCLUDED.events
        RETURNING (xmax = 0) AS inserted)
    SELECT count(*) FILTER (WHERE inserted) INTO fresh FROM up;
    IF fresh > 0 THEN
        UPDATE meta SET value = value + fresh WHERE key = 'infohash_count';
        PERFORM stats_bump('torrents_added', fresh);
    END IF;
    INSERT INTO publisher_counts AS pc (pubkey, torrents)
        SELECT pubkey, count(*) FROM new_rows GROUP BY pubkey ORDER BY pubkey
        ON CONFLICT (pubkey) DO UPDATE SET torrents = pc.torrents + EXCLUDED.torrents;
    RETURN NULL;
END
$$;

-- Only rows really inserted are in an INSERT's transition table (not the ON CONFLICT updates).
CREATE FUNCTION stats_relays_ins() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    n bigint;
BEGIN
    SELECT count(*) INTO n FROM new_rows;
    IF n > 0 THEN
        PERFORM stats_bump('relays_discovered', n);
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER stats_relays_ins AFTER INSERT ON relays
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION stats_relays_ins();

-- The counters run from here on. Torrents added before are backfilled once from
-- `events.received_at` by the stats loop (a full scan of `torrents`: not in a migration).
INSERT INTO meta (key, value) VALUES ('stats_since', extract(epoch FROM now())::bigint)
    ON CONFLICT (key) DO NOTHING;

-- ===== 20261101000000_dht.sql =====

-- Native DHT crawler (ARCHITECTURE.md D49–D55, docs/DHT.md §2.3).
-- Nostr tables and their foreign keys are untouched: DHT torrents live in `dht_torrents`, keyed by
-- infohash, and infohash-level readers move to the `torrent_rows` view.

-- `ADD COLUMN … DEFAULT false` is metadata-only (PG ≥ 11) but takes an ACCESS EXCLUSIVE lock on
-- torrent_infohashes: fail the start loudly instead of queueing behind a stray session.
SET LOCAL lock_timeout = '10s';

-- An infohash row now exists while it has Nostr events OR a DHT row.
ALTER TABLE torrent_infohashes ADD COLUMN dht boolean NOT NULL DEFAULT false;

-- Verified metadata fetched from peers (BEP 9): name and files are bound to the infohash by SHA-1.
CREATE TABLE dht_torrents (
    infohash        text COLLATE "C" PRIMARY KEY,           -- v1, 40 lowercase hex
    infohash_v2     text,                                    -- 64 hex SHA-256, hybrid torrents only
    title           text NOT NULL,                           -- info.name (name.utf-8 preferred)
    files           jsonb NOT NULL DEFAULT '[]',             -- [{path,size}], padding dropped, first 5000
    file_count      integer NOT NULL,                        -- real count (may exceed 5000)
    files_text      text NOT NULL DEFAULT '',                -- paths joined by '\n', first 64 KiB
    total_size      bigint NOT NULL,
    category        text NOT NULL,                           -- core::model::Category snake_case
    metadata_size   integer NOT NULL,
    piece_length    integer,
    first_seen      bigint NOT NULL,                         -- first time the hash reached triage
    fetched_at      bigint NOT NULL,
    discovered_via  text NOT NULL CHECK (discovered_via IN ('sample','announce','get_peers')),
    peers_seen      integer NOT NULL DEFAULT 0,              -- distinct peers known at fetch time
    classifier_version smallint NOT NULL,
    search_tsv      tsvector GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', regexp_replace(title, '[._\-\[\]()+]+', ' ', 'g')), 'A') ||
        setweight(to_tsvector('simple', regexp_replace(files_text, '[._\-\[\]()+/]+', ' ', 'g')), 'B')
    ) STORED
);
CREATE INDEX dht_torrents_search_tsv ON dht_torrents USING GIN (search_tsv);  -- SQL fallback (D11)
CREATE INDEX dht_torrents_first_seen ON dht_torrents (first_seen);

-- Hashes the crawler has triaged but not (yet) stored: the persisted fetch queue. Stored ones
-- leave this table (dht_torrents is their record); blocked ones go to blocked_infohashes.
-- status: 0 queued, 2 failed, 3 invalid, 4 private, 5 v2_only, 6 oversize, 7 skipped_known, 8 alias
-- via:    0 sample, 1 announce, 2 get_peers
-- A queued row holds a lease (next_attempt_at = queued time + 1 h): a fetch that never ran
-- (queue overflow, crash) comes due again in the retry loop. NULL = never retried.
CREATE TABLE dht_seen (
    infohash        bytea PRIMARY KEY CHECK (length(infohash) = 20),
    first_seen      bigint NOT NULL,
    last_seen       bigint NOT NULL,                         -- last time it was (re)queued
    via             smallint NOT NULL,
    status          smallint NOT NULL,
    attempts        smallint NOT NULL DEFAULT 0,
    next_attempt_at bigint,
    last_error      text
);
CREATE INDEX dht_seen_retry ON dht_seen (next_attempt_at) WHERE next_attempt_at IS NOT NULL;

-- D53: illegal content. Only the hash, never a name; from any origin.
CREATE TABLE blocked_infohashes (
    infohash     text COLLATE "C" PRIMARY KEY,
    blocked_at   bigint NOT NULL,
    rule_version smallint NOT NULL,
    origin       text NOT NULL CHECK (origin IN ('dht','nostr','sweep'))
);
-- Nostr events rejected by D53 (id only), so NIP-77 does not fetch them again on every sync.
CREATE TABLE blocked_events (
    id         text COLLATE "C" PRIMARY KEY,
    blocked_at bigint NOT NULL
);

-- Counters, schedule and the index log, as torrent_counts_ins / liveness_schedule_ins do for
-- torrents. Same-event triggers fire in name order: dht_counts_ins (creates the infohash row)
-- before dht_schedule_ins (liveness_schedule has an FK to it).
CREATE FUNCTION dht_counts_ins() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    fresh bigint;
BEGIN
    WITH up AS (
        INSERT INTO torrent_infohashes AS ti (infohash, events, dht)
        SELECT infohash, 0, true FROM new_rows ORDER BY infohash
        ON CONFLICT (infohash) DO UPDATE SET dht = true
        RETURNING (xmax = 0) AS inserted)
    SELECT count(*) FILTER (WHERE inserted) INTO fresh FROM up;
    IF fresh > 0 THEN
        UPDATE meta SET value = value + fresh WHERE key = 'infohash_count';
        PERFORM stats_bump('torrents_added', fresh);
    END IF;
    -- A batch whose rows all hit ON CONFLICT DO NOTHING still fires this statement trigger with
    -- an empty transition table: no zero rows in stats_series.
    SELECT count(*) INTO fresh FROM new_rows;
    IF fresh > 0 THEN
        PERFORM stats_bump('dht_torrents_added', fresh);
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER dht_counts_ins AFTER INSERT ON dht_torrents
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION dht_counts_ins();

CREATE FUNCTION dht_schedule_ins() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO liveness_schedule AS s (infohash, born, due_at)
        SELECT infohash, first_seen, -first_seen FROM new_rows ORDER BY infohash
        ON CONFLICT (infohash) DO NOTHING;      -- a Nostr row already scheduled it
    RETURN NULL;
END
$$;
CREATE TRIGGER dht_schedule_ins AFTER INSERT ON dht_torrents
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION dht_schedule_ins();

CREATE FUNCTION dht_counts_del() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    gone bigint;
BEGIN
    UPDATE torrent_infohashes SET dht = false WHERE infohash IN (SELECT infohash FROM old_rows);
    WITH del AS (DELETE FROM torrent_infohashes WHERE events <= 0 AND NOT dht
                 AND infohash IN (SELECT infohash FROM old_rows) RETURNING 1)
    SELECT count(*) INTO gone FROM del;
    IF gone > 0 THEN
        UPDATE meta SET value = value - gone WHERE key = 'infohash_count';
    END IF;
    RETURN NULL;
END
$$;
CREATE TRIGGER dht_counts_del AFTER DELETE ON dht_torrents
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION dht_counts_del();

CREATE TRIGGER search_changes_ins AFTER INSERT ON dht_torrents
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE TRIGGER search_changes_upd AFTER UPDATE ON dht_torrents
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE TRIGGER search_changes_del AFTER DELETE ON dht_torrents
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_old_rows();

-- The Nostr delete trigger must not drop an infohash the DHT still holds (same body as
-- 20261028000000_search_index.sql plus "AND NOT dht").
CREATE OR REPLACE FUNCTION torrent_counts_del() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    gone bigint;
BEGIN
    UPDATE torrent_infohashes ti SET events = ti.events - d.n
        FROM (SELECT infohash, count(*) AS n FROM old_rows GROUP BY infohash) d
        WHERE ti.infohash = d.infohash;
    WITH del AS (DELETE FROM torrent_infohashes WHERE events <= 0 AND NOT dht
                 AND infohash IN (SELECT infohash FROM old_rows) RETURNING 1)
    SELECT count(*) INTO gone FROM del;
    IF gone > 0 THEN
        UPDATE meta SET value = value - gone WHERE key = 'infohash_count';
    END IF;
    UPDATE publisher_counts pc SET torrents = pc.torrents - d.n
        FROM (SELECT pubkey, count(*) AS n FROM old_rows GROUP BY pubkey) d
        WHERE pc.pubkey = d.pubkey;
    DELETE FROM publisher_counts WHERE torrents <= 0 AND pubkey IN (SELECT pubkey FROM old_rows);
    RETURN NULL;
END
$$;

-- Infohash-level readers: every source, Nostr rows first in canonical order (trust DESC).
CREATE VIEW torrent_rows AS
    SELECT event_id, pubkey, created_at, infohash, infohash_v2, title, description, files,
           file_count, files_text, total_size, trackers, category, category_path, hashtags,
           external_ids, source_url, published_at, pow_bits, trust, search_tsv,
           'nostr'::text AS origin
    FROM torrents
    UNION ALL
    SELECT ''::text COLLATE "C", ''::text COLLATE "C", first_seen, infohash, infohash_v2, title,
           ''::text, files, file_count, files_text, total_size, '{}'::text[], category,
           '{}'::text[], '{}'::text[], '[]'::jsonb, NULL::text, NULL::bigint, 0::smallint,
           (-1)::smallint,                     -- below every publisher: Nostr wins canonical
           search_tsv, 'dht'::text
    FROM dht_torrents;

INSERT INTO meta (key, value) VALUES ('dht_blocklist_version', 0) ON CONFLICT (key) DO NOTHING;

-- ===== 20261102000000_liveness_leases.sql =====

-- Crawl workers (ARCHITECTURE.md D98, docs/WORKERS.md): seed-check leases. Whoever takes due
-- infohashes (a worker, or the server's own checker under the holder '') moves their
-- `liveness_schedule.due_at` to the lease's end and records the holder here, in one
-- transaction under an advisory lock, so no two holders get the same infohash. A result is
-- accepted from a worker only while it still holds the row; writing any result deletes the
-- row. An unanswered lease needs no cleanup to come back: its `due_at` is the lease's end.
-- No foreign key: a torrent deleted meanwhile only leaves a row that the hourly maintenance
-- removes once it is a day past its end.
CREATE TABLE liveness_leases (
    infohash   text COLLATE "C" PRIMARY KEY,
    worker     text NOT NULL,
    leased_at  bigint NOT NULL,
    expires_at bigint NOT NULL
);
CREATE INDEX liveness_leases_worker ON liveness_leases (worker, expires_at);

-- ===== 20261103000000_crawl_map.sql =====

-- Crawl map (ARCHITECTURE.md D101–D105, docs/CRAWLMAP.md): where discoveries come from.
--
-- PRIVACY (D101): no column below holds an IP address, raw or hashed. Addresses are resolved
-- to (country, AS number) in memory when counted and dropped; only those codes and aggregate
-- counters are written. `tests/it/crawl_map.rs` checks this schema for address-like columns.

-- Metadata-only changes (nullable / constant default), but they lock the tables briefly.
SET LOCAL lock_timeout = '10s';

-- Country / AS number of the node that told us about a hash (sampled node, querier,
-- announcer), resolved at triage; read when the hash is stored, to count "stored" per country
-- and network. NULL = not resolved (geo off, or rows older than this migration); '' / 0 =
-- resolved but not in the database.
ALTER TABLE dht_seen ADD COLUMN src_cc text, ADD COLUMN src_asn integer;

-- Relays: new torrent events first delivered (kind 2003, counted from here on) and where the
-- relay's host resolved to at the last check (no address kept).
ALTER TABLE relays
    ADD COLUMN torrents_found bigint NOT NULL DEFAULT 0,
    ADD COLUMN geo_cc text,
    ADD COLUMN geo_asn integer,
    ADD COLUMN geo_checked_at bigint;

-- Aggregate counters by country and network. layer: 'dht' | 'nostr'; metric: dht 'hashes',
-- 'stored', 'nodes'; nostr 'events', 'torrents'. cc '' / asn 0 = unknown. Hourly rows are kept
-- 49 h (the "last 24 h" window); the totals since counting started are kept forever.
CREATE TABLE geo_counts_hourly (
    layer  text   NOT NULL,
    metric text   NOT NULL,
    bucket bigint NOT NULL,
    cc     text   NOT NULL,
    asn    integer NOT NULL,
    value  bigint NOT NULL,
    PRIMARY KEY (layer, metric, bucket, cc, asn)
);
CREATE INDEX geo_counts_hourly_bucket ON geo_counts_hourly (bucket);

CREATE TABLE geo_counts_total (
    layer  text   NOT NULL,
    metric text   NOT NULL,
    cc     text   NOT NULL,
    asn    integer NOT NULL,
    value  bigint NOT NULL,
    PRIMARY KEY (layer, metric, cc, asn)
);

-- AS organisation names (public registry data from the ASN database), by AS number.
CREATE TABLE geo_as_names (
    asn        integer PRIMARY KEY,
    org        text   NOT NULL,
    updated_at bigint NOT NULL
);

-- Per-route hourly counters for the "where discoveries come from" card (stats_series):
-- dht_seen_<via> = hashes first triaged through a route (new dht_seen rows; rows re-queued
-- by ON CONFLICT are not in an INSERT's transition table), dht_stored_<via> = DHT torrents
-- stored, by discovered_via.
CREATE FUNCTION dht_seen_via_ins() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    r record;
BEGIN
    FOR r IN SELECT via, count(*) AS n FROM new_rows GROUP BY via ORDER BY via LOOP
        PERFORM stats_bump(CASE r.via WHEN 0 THEN 'dht_seen_sample' WHEN 1 THEN 'dht_seen_announce'
                                      ELSE 'dht_seen_get_peers' END, r.n);
    END LOOP;
    RETURN NULL;
END
$$;
CREATE TRIGGER dht_seen_via_ins AFTER INSERT ON dht_seen
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION dht_seen_via_ins();

CREATE FUNCTION dht_stored_via_ins() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    r record;
BEGIN
    FOR r IN SELECT discovered_via, count(*) AS n FROM new_rows GROUP BY 1 ORDER BY 1 LOOP
        PERFORM stats_bump('dht_stored_' || r.discovered_via, r.n);
    END LOOP;
    RETURN NULL;
END
$$;
CREATE TRIGGER dht_stored_via_ins AFTER INSERT ON dht_torrents
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION dht_stored_via_ins();

INSERT INTO meta (key, value) VALUES ('crawl_map_since', extract(epoch FROM now())::bigint)
    ON CONFLICT (key) DO NOTHING;

-- ===== 20261104113000_dht_seen_holder.sql =====

-- Fleet trust (ARCHITECTURE.md D113, docs/WORKERS.md §7): who holds a queued DHT hash.
--
-- `holder` is the crawl worker a queued `dht_seen` row was handed to by its triage; NULL = the
-- server's own crawler (its triage and its retry loop). An upload (info dict or status report)
-- from a worker is applied only to rows it holds, so a worker cannot inject a dict for a hash
-- it was never given, nor finalise another worker's or the server's hashes.
--
-- Worker block reports are recorded under origin 'worker' (was 'dht'), so the hashes blocked on
-- a worker's word can be told apart and cleared if a worker token leaks.

-- Metadata-only column; the check is re-validated on a small table. Both lock briefly.
SET LOCAL lock_timeout = '10s';

ALTER TABLE dht_seen ADD COLUMN holder text;

ALTER TABLE blocked_infohashes DROP CONSTRAINT IF EXISTS blocked_infohashes_origin_check;
ALTER TABLE blocked_infohashes ADD CONSTRAINT blocked_infohashes_origin_check
    CHECK (origin IN ('dht', 'nostr', 'sweep', 'worker')) NOT VALID;
ALTER TABLE blocked_infohashes VALIDATE CONSTRAINT blocked_infohashes_origin_check;

-- ===== 20261104120000_fleet_supplier.sql =====

-- Fleet trust, round 2 (ARCHITECTURE.md D113, docs/WORKERS.md §1 item 6 and §7).
--
-- `dht_torrents.supplied_by`: the crawl worker whose uploaded info dict a row was stored from
-- (NULL = the server's own crawler, and every row stored before this migration). A worker token
-- holder can still triage hashes of its choosing and upload dicts it made for them (within the
-- hourly cap, MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR); after a token leak
-- `DELETE FROM dht_torrents WHERE supplied_by = '<worker>'` removes what it added (counts and
-- the search index follow through the existing triggers).

-- Nullable column without a default: metadata only, no table rewrite.
SET LOCAL lock_timeout = '10s';

ALTER TABLE dht_torrents ADD COLUMN supplied_by text;

-- ===== 20261105000000_probes.sql =====

-- Header probes (ARCHITECTURE.md D117, docs/PROBES.md): what a crawl worker's probe read from
-- a torrent's files (real file type, console ids, video / audio quality), uploaded with the
-- info dict it fetched and checked by the server against its own file list.
--
-- Only for DHT rows (the dict is the trust anchor, D113): `probe_attrs` references
-- `dht_torrents`, so deleting the row (by `supplied_by` after a token leak, or any other way)
-- removes its probe. Written only for rows the server classified as not adult and did not
-- block. Only `ok` and `partial` results are stored; failures are worker counts.
--
-- `tags` holds facets for a later search filter (`k:video`, `r:2160p`, `v:hevc`,
-- `h:dolby_vision`, `a:fre`, `p:ps5`, ...). No GIN index on it yet: with `ORDER BY probed_at
-- LIMIT` it collapses to a full backward scan on rare tag mixes (check1 #3); the facets go to
-- the search index when filters land. No `search_changes` trigger for the same reason.

SET LOCAL lock_timeout = '10s';

CREATE TABLE probe_attrs (
    infohash       text COLLATE "C" PRIMARY KEY
                   REFERENCES dht_torrents (infohash) ON DELETE CASCADE,
    probe_version  smallint NOT NULL,
    probed_at      bigint NOT NULL,
    supplied_by    text,                                   -- the worker that probed it
    status         text NOT NULL CHECK (status IN ('ok', 'partial')),
    files_probed   smallint NOT NULL,
    files_verified smallint NOT NULL,
    bytes_in       integer NOT NULL,
    -- Summary of the main payload (the largest probed file).
    kind           text,                                   -- label family: video, game, ...
    platform       text,
    title_id       text,
    container      text,
    vcodec         text,
    height         integer,
    hdr            text[] NOT NULL DEFAULT '{}',
    bit_depth      smallint,
    duration_ms    bigint,
    audio_codecs   text[] NOT NULL DEFAULT '{}',
    audio_langs    text[] NOT NULL DEFAULT '{}',           -- ISO 639-2/B
    sub_langs      text[] NOT NULL DEFAULT '{}',
    flags          text[] NOT NULL DEFAULT '{}',
    tags           text[] NOT NULL DEFAULT '{}'
);
CREATE INDEX probe_attrs_probed_at ON probe_attrs (probed_at);

-- Per-file results ([ProbeFile], at most 16 per torrent, at most 64 KiB), kept apart from the
-- narrow summary so summary scans stay small (storage report S4).
CREATE TABLE probe_files (
    infohash text COLLATE "C" PRIMARY KEY REFERENCES probe_attrs (infohash) ON DELETE CASCADE,
    files    jsonb NOT NULL
);

-- ===== 20261106000000_probe_backfill.sql =====

-- Header-probe backfill (ARCHITECTURE.md D118, docs/PROBES.md §10): torrents indexed before
-- probes existed (DHT rows and Nostr-only rows) are probed by crawl workers that lease them,
-- fetch the info dict again from the swarm (verified against the infohash) and probe through
-- the same connection.
--
-- One row per infohash still to probe. The server fills it in the background from
-- `torrent_infohashes` (keyset walk, `server::probe_backfill::fill_pass`), skipping rows that
-- already have a probe, blocked hashes and category `porn`; the full adult rule (the worker's
-- `Classification::adult`) is applied when a row is leased.
--
-- `due_at` is the one ordering key, as `liveness_schedule.due_at` (D45):
--   * negative = never tried: `rank`, i.e. -(seeders tier × 10^10 + born), so torrents with
--     the most known seeders come first, then the newest; never-tried rows all come before
--     any retry;
--   * positive = leased until then, or waiting for a retry (backoff after no peers, a failed
--     fetch or a probe that did not land);
--   * NULL = closed (adult, blocked, private, gone, or every attempt used): never leased again.
-- A probe stored for the infohash (by backfill or by a new-find probe) deletes the row.
--
-- The lease is the row itself (`worker`, `expires_at`): an unanswered lease needs no cleanup,
-- its `due_at` is the lease's end. Results are accepted from the worker the row was leased to
-- (D113 hold rule); recording one clears `worker`, so a hash is answered once per lease.
-- No foreign key: a torrent deleted meanwhile is closed (`gone`) when it is next leased.

SET LOCAL lock_timeout = '10s';

CREATE TABLE probe_backfill (
    infohash     text COLLATE "C" PRIMARY KEY,
    rank         bigint NOT NULL,          -- the never-tried due_at (negative), kept for release
    due_at       bigint,
    attempts     smallint NOT NULL DEFAULT 0,
    last_outcome text,                     -- no_peers, connect, timeout, no_probe, adult, ...
    worker       text,                     -- lease holder, NULL once answered
    leased_at    bigint,
    expires_at   bigint
);
-- The lease reads due rows in due order and stops at the batch size.
CREATE INDEX probe_backfill_due ON probe_backfill (due_at) WHERE due_at IS NOT NULL;

-- A backfill dict for a Nostr-only torrent inserts a dht_torrents row that is not a DHT
-- discovery. The backfill writer marks its transaction (`SET LOCAL`-scoped
-- `magnetar.origin = 'backfill'`, `server::dht::persist::persist_backfill_batch`); these
-- triggers then count the rows under `probe_backfill_dht_rows` instead of
-- `dht_torrents_added` and `dht_stored_<via>`. Bodies otherwise as 20261101000000_dht.sql and
-- 20261103000000_crawl_map.sql.
CREATE OR REPLACE FUNCTION dht_counts_ins() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    fresh bigint;
BEGIN
    WITH up AS (
        INSERT INTO torrent_infohashes AS ti (infohash, events, dht)
        SELECT infohash, 0, true FROM new_rows ORDER BY infohash
        ON CONFLICT (infohash) DO UPDATE SET dht = true
        RETURNING (xmax = 0) AS inserted)
    SELECT count(*) FILTER (WHERE inserted) INTO fresh FROM up;
    IF fresh > 0 THEN
        UPDATE meta SET value = value + fresh WHERE key = 'infohash_count';
        PERFORM stats_bump('torrents_added', fresh);
    END IF;
    -- A batch whose rows all hit ON CONFLICT DO NOTHING still fires this statement trigger with
    -- an empty transition table: no zero rows in stats_series.
    SELECT count(*) INTO fresh FROM new_rows;
    IF fresh > 0 THEN
        IF current_setting('magnetar.origin', true) IS NOT DISTINCT FROM 'backfill' THEN
            PERFORM stats_bump('probe_backfill_dht_rows', fresh);
        ELSE
            PERFORM stats_bump('dht_torrents_added', fresh);
        END IF;
    END IF;
    RETURN NULL;
END
$$;

CREATE OR REPLACE FUNCTION dht_stored_via_ins() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    r record;
BEGIN
    IF current_setting('magnetar.origin', true) IS NOT DISTINCT FROM 'backfill' THEN
        RETURN NULL;
    END IF;
    FOR r IN SELECT discovered_via, count(*) AS n FROM new_rows GROUP BY 1 ORDER BY 1 LOOP
        PERFORM stats_bump('dht_stored_' || r.discovered_via, r.n);
    END LOOP;
    RETURN NULL;
END
$$;

-- ===== 20261107000000_probe_adult.sql =====

-- Header probes and their backfill include adult and BEP 27 private torrents (ARCHITECTURE.md
-- D119, user decisions of 2026-11-03). The hard blocklist (D53/D68: `blocked_infohashes`, the
-- worker's screen) is unchanged.
--
-- Backfill rows closed as `adult` (at lease time) or `private` (a worker's answer) are queued
-- again exactly as a fresh row is (20261106000000_probe_backfill.sql): due_at = rank (the
-- never-tried order), no attempts, no outcome, no lease. Torrents the fill skipped as category
-- `porn` were never queued: the next fill pass (the first backfill lease after the server
-- starts) queues them.
--
-- Closed rows (due_at NULL) are outside the probe_backfill_due partial index, so this is one
-- sequential pass over the table; only the matching rows are written.

SET LOCAL lock_timeout = '10s';

UPDATE probe_backfill
   SET due_at = rank, attempts = 0, last_outcome = NULL,
       worker = NULL, leased_at = NULL, expires_at = NULL
 WHERE due_at IS NULL AND last_outcome IN ('adult', 'private');

-- ===== 20261108220000_probe_search.sql =====

-- Search filters on header-probe results (ARCHITECTURE.md D122, docs/FILTERS.md "Probe
-- filters"). The facets go to the search index (index SCHEMA_VERSION 5 reads
-- `probe_attrs.tags`), not to a GIN index here: with `ORDER BY … LIMIT` a `tags` GIN collapses
-- on rare tag mixes (D117), and the index's one-pass collector counts facets disjunctively.
--
-- 1. A probe written, replaced or removed (directly or by the `dht_torrents` cascade) re-indexes
--    its torrent through the change log, as the other search inputs do (D43).
-- 2. The resolution class now follows the width too (`probes::resolution`): a 2.39:1 UHD film
--    (3840×1606) is `r:2160p`, not `r:1080p`. Stored rows get their `r:` tag recomputed from the
--    main probed file (largest size, then lowest index, as `probes::summary` picks it) in
--    `probe_files`; rows whose main file has no video height keep their tags.
-- Re-runnable (`OR REPLACE`): `probe_search::stored_rows_get_the_width_aware_class` runs it again.

SET LOCAL lock_timeout = '10s';

CREATE OR REPLACE TRIGGER search_changes_ins AFTER INSERT ON probe_attrs
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE OR REPLACE TRIGGER search_changes_upd AFTER UPDATE ON probe_attrs
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_new_rows();
CREATE OR REPLACE TRIGGER search_changes_del AFTER DELETE ON probe_attrs
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION search_changes_old_rows();

WITH main AS (
    SELECT f.infohash,
           (m.e -> 'video' -> 'video' -> 0 ->> 'width')::bigint AS w,
           (m.e -> 'video' -> 'video' -> 0 ->> 'height')::bigint AS h
    FROM probe_files f
    CROSS JOIN LATERAL (
        SELECT e FROM jsonb_array_elements(f.files) e
        ORDER BY (e ->> 'size')::bigint DESC, (e ->> 'i')::bigint ASC
        LIMIT 1) m
), cls AS (
    SELECT infohash,
           'r:' || CASE
               WHEN greatest(h, coalesce(w * 9 / 16, 0)) >= 2000 THEN '2160p'
               WHEN greatest(h, coalesce(w * 9 / 16, 0)) >= 1000 THEN '1080p'
               WHEN greatest(h, coalesce(w * 9 / 16, 0)) >= 700 THEN '720p'
               WHEN greatest(h, coalesce(w * 9 / 16, 0)) >= 560 THEN '576p'
               WHEN greatest(h, coalesce(w * 9 / 16, 0)) >= 470 THEN '480p'
               ELSE 'sd' END AS tag
    FROM main WHERE h IS NOT NULL
)
UPDATE probe_attrs p
   SET tags = array(SELECT t FROM unnest(p.tags) t WHERE t NOT LIKE 'r:%') || c.tag
  FROM cls c
 WHERE c.infohash = p.infohash AND NOT (c.tag = ANY (p.tags));

-- ===== 20261109000000_probe_corrections.sql =====

-- Track corrections (ARCHITECTURE.md D128, docs/PROBES.md §12): what the user checked in VLC,
-- stored apart from the detections (`probe_files`) and never written by a probe. Anchored to
-- the current tracks on read (`probe_fix::anchor`). References `dht_torrents`, not
-- `probe_attrs`: a probe deleted after a worker token leak (docs/WORKERS.md §7) and probed
-- again gets its corrections back. No `search_changes` trigger: a correction write recomputes
-- `probe_attrs` in the same transaction, whose D122 triggers log the change.
SET LOCAL lock_timeout = '10s';

CREATE TABLE probe_corrections (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    infohash    text COLLATE "C" NOT NULL REFERENCES dht_torrents (infohash) ON DELETE CASCADE,
    file_i      integer NOT NULL CHECK (file_i >= 0),
    track       text NOT NULL CHECK (track IN ('audio', 'sub')),
    pos         smallint CHECK (pos >= 0),            -- NULL: a track the probe missed
    removed     boolean NOT NULL DEFAULT false,       -- "This track doesn't exist"
    set_lang    boolean NOT NULL DEFAULT false,
    lang        text CHECK (lang ~ '^[a-z]{3}$'),     -- NULL with set_lang: no language
    set_kinds   boolean NOT NULL DEFAULT false,
    kinds       text[] NOT NULL DEFAULT '{}',
    set_name    boolean NOT NULL DEFAULT false,
    name        text CHECK (octet_length(name) BETWEEN 1 AND 64),
    detected    jsonb NOT NULL,                       -- snapshot at correction time (§1)
    device      text NOT NULL DEFAULT 'api' CHECK (octet_length(device) BETWEEN 1 AND 32),
    created_at  bigint NOT NULL,
    updated_at  bigint NOT NULL,
    CHECK (set_lang OR lang IS NULL),
    CHECK (set_kinds OR kinds = '{}'),
    CHECK (set_name OR name IS NULL),
    CHECK (NOT removed OR (pos IS NOT NULL AND NOT set_lang AND NOT set_kinds AND NOT set_name)),
    CHECK (pos IS NOT NULL OR set_lang OR set_kinds OR set_name)
);
CREATE INDEX probe_corrections_infohash ON probe_corrections (infohash);

-- ===== 20261110000000_web_sessions.sql =====

-- Web UI sessions (D133): an HttpOnly cookie stands for the API token in the browser.
-- The cookie holds 32 random bytes; only their sha256 is stored. A session dies at expires_at,
-- on sign-out, or when the API token changes (token_fp no longer matches).
CREATE TABLE web_sessions (
    id_hash    bytea  PRIMARY KEY,          -- sha256 of the 32 random cookie bytes
    csrf       text   NOT NULL,             -- 43-char base64url of 32 random bytes
    token_fp   text   NOT NULL,             -- first 16 hex of sha256(API token) at login
    created_at bigint NOT NULL,
    expires_at bigint NOT NULL,
    last_seen  bigint NOT NULL,
    user_agent text                         -- first 200 bytes, display only
);
CREATE INDEX web_sessions_expires ON web_sessions (expires_at);

-- ===== 20261111000000_probe_file_kinds.sql =====

-- File kinds of every probed file (ARCHITECTURE.md D137, D138; docs/FILTERS.md "File kind").
-- `probes::summary_of` now tags each probed file, verified or not, with `fk:{label}` (the sniff
-- label, `fk:exe.pe.dotnet`) and `fg:{group}` (the label before its first `.`, `fg:exe`); the
-- search index (SCHEMA_VERSION 7) reads them as the `probe_file_kind` facet. Stored rows get
-- the same tags from `probe_files.files` here, without a re-probe: corrections (D128) change
-- tracks only, never a file's label, so the stored labels are the effective ones.
--
-- One statement inside the migration transaction, run before the server serves anything (no
-- worker upload competes for the rows); `lock_timeout` makes it fail fast instead of waiting.
-- Rows whose `fk:`/`fg:` set is already right are skipped, so a second run updates nothing
-- (`it::probe_search::file_kind_migration_matches_summary_of` runs it twice and compares each
-- row with `summary_of`). The statement trigger of 20261108220000 queues the updated rows for
-- re-indexing; the v7 rebuild covers them anyway (D138).

SET LOCAL lock_timeout = '10s';

WITH k AS (
    SELECT f.infohash, array_agg(DISTINCT v.tag) AS tags
    FROM probe_files f
    CROSS JOIN LATERAL jsonb_array_elements(f.files) e
    CROSS JOIN LATERAL (VALUES ('fk:' || (e ->> 'label')),
                               ('fg:' || split_part(e ->> 'label', '.', 1))) v(tag)
    WHERE coalesce(e ->> 'label', '') <> ''
    GROUP BY f.infohash
)
UPDATE probe_attrs p
   SET tags = array(SELECT t FROM unnest(p.tags) t WHERE t NOT LIKE 'fg:%' AND t NOT LIKE 'fk:%')
              || k.tags
  FROM k
 WHERE k.infohash = p.infohash
   AND NOT (p.tags @> k.tags
            AND k.tags @> array(SELECT t FROM unnest(p.tags) t
                                WHERE t LIKE 'fg:%' OR t LIKE 'fk:%'));

-- ===== 20261112000000_enrich_due.sql =====

-- Enrichment work queue (ARCHITECTURE.md D144, docs/ENRICHMENT.md §1).
--
-- `enrich::due` used to anti-join torrent_infohashes with enrich_checked on every batch: with
-- 2.4 M rows in each and the few due rows spread over the key space, that walked both primary
-- keys (2.6 s, 2.56 M buffer hits) once per batch, all day. `enrich_due` holds the infohashes
-- that may need a look, so finding them costs what they number, not the table size.
--
-- The queue is a SUPERSET of "no current check": `due` re-checks each candidate against the old
-- predicate and drops the ones that are not due (row gone, or checked since), so a spurious row
-- is harmless and a missing one is the only bug. Rows get in through:
--   * a new torrent_infohashes row (trigger below; Nostr and DHT alike, every writer),
--   * a DELETE from enrich_checked of a torrent that still exists (trigger below: the forced
--     rechecks of put_torrent, the heal queries, the rematch run),
--   * a matcher upgrade (enrich::sync_queue at the first batch, meta `enrich_queue_version`),
--   * this migration's backfill.
-- Pending-title retries (checked row, `pending_title`, `checked_at` <= dataset import) are NOT
-- queued: the partial index `enrich_checked_pending` already finds them in proportion to their
-- number.
--
-- Locks: CREATE TRIGGER takes SHARE ROW EXCLUSIVE on torrent_infohashes and enrich_checked until
-- the commit, which also makes the backfill race-free (a torrent inserted after the commit is
-- caught by the trigger, none can slip in between). Fail the start loudly instead of queueing
-- behind a stray session. Cost: one anti-join over both tables (the old query without LIMIT),
-- about 3 s warm at 2.4 M rows, tens of seconds on a cold, loaded disk (the old query peaked at
-- 47 s); writers wait for it.
SET LOCAL lock_timeout = '10s';

CREATE SEQUENCE IF NOT EXISTS enrich_due_seq;
CREATE TABLE IF NOT EXISTS enrich_due (
    infohash text COLLATE "C" PRIMARY KEY,
    -- Queue order (oldest first) and a version for the guarded clean-up in `due`: a trigger that
    -- re-queues an infohash gives it a new seq, so a clean-up that read the old one cannot drop it.
    seq      bigint NOT NULL DEFAULT nextval('enrich_due_seq')
) WITH (autovacuum_vacuum_scale_factor = 0.02, autovacuum_vacuum_threshold = 50);
CREATE INDEX IF NOT EXISTS enrich_due_seq_idx ON enrich_due (seq);

CREATE OR REPLACE FUNCTION enrich_due_new() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO enrich_due (infohash)
        SELECT infohash FROM new_rows ORDER BY infohash
        ON CONFLICT (infohash) DO UPDATE SET seq = nextval('enrich_due_seq');
    RETURN NULL;
END
$$;
DROP TRIGGER IF EXISTS enrich_due_new ON torrent_infohashes;
CREATE TRIGGER enrich_due_new AFTER INSERT ON torrent_infohashes
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION enrich_due_new();

CREATE OR REPLACE FUNCTION enrich_due_recheck() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO enrich_due (infohash)
        SELECT o.infohash FROM old_rows o
        WHERE EXISTS (SELECT 1 FROM torrent_infohashes t WHERE t.infohash = o.infohash)
        ORDER BY o.infohash
        ON CONFLICT (infohash) DO UPDATE SET seq = nextval('enrich_due_seq');
    RETURN NULL;
END
$$;
DROP TRIGGER IF EXISTS enrich_due_recheck ON enrich_checked;
CREATE TRIGGER enrich_due_recheck AFTER DELETE ON enrich_checked
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION enrich_due_recheck();

-- Everything with no check at all. Rows checked with an older matcher version are queued by
-- `enrich::sync_queue` (the migration does not know MATCHER_VERSION), pending retries need no
-- queue.
INSERT INTO enrich_due (infohash)
    SELECT t.infohash FROM torrent_infohashes t
    WHERE NOT EXISTS (SELECT 1 FROM enrich_checked c WHERE c.infohash = t.infohash)
    ON CONFLICT (infohash) DO NOTHING;

-- Make the next start sync the matcher version again (a re-run of this file in a test).
DELETE FROM meta WHERE key = 'enrich_queue_version';

-- ===== _sqlx_migrations =====

CREATE TABLE _sqlx_migrations (
    version        bigint      PRIMARY KEY,
    description    text        NOT NULL,
    installed_on   timestamptz NOT NULL DEFAULT now(),
    success        boolean     NOT NULL,
    checksum       bytea       NOT NULL,
    execution_time bigint      NOT NULL
);
INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES
    (20261025000000, 'init', true, '', 0),
    (20261026000000, 'enrich imdb', true, '', 0),
    (20261026000100, 'enrich id pairs', true, '', 0),
    (20261027000100, 'anime datasets', true, '', 0),
    (20261027200000, 'tmdb media extra', true, '', 0),
    (20261028000000, 'search index', true, '', 0),
    (20261029000000, 'release attrs', true, '', 0),
    (20261030000000, 'liveness schedule', true, '', 0),
    (20261030000100, 'drop liveness expires', true, '', 0),
    (20261031000000, 'stats series', true, '', 0),
    (20261101000000, 'dht', true, '', 0),
    (20261102000000, 'liveness leases', true, '', 0),
    (20261103000000, 'crawl map', true, '', 0),
    (20261104113000, 'dht seen holder', true, '', 0),
    (20261104120000, 'fleet supplier', true, '', 0),
    (20261105000000, 'probes', true, '', 0),
    (20261106000000, 'probe backfill', true, '', 0),
    (20261107000000, 'probe adult', true, '', 0),
    (20261108220000, 'probe search', true, '', 0),
    (20261109000000, 'probe corrections', true, '', 0),
    (20261110000000, 'web sessions', true, '', 0),
    (20261111000000, 'probe file kinds', true, '', 0),
    (20261112000000, 'enrich due', true, '', 0);
