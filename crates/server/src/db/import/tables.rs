//! The small tables of the import: each is three statements. `old` reads the old rows and `new` the new
//! ones in one common form (a key and a JSON object), `write` stores that form. The copy is `old` into
//! `write`, the check compares `old` with `new`, whole rows.

use futures::TryStreamExt;
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

/// A moment of the old database (`bigint`), cut to what a clock can say: no value may stop the import.
macro_rules! moment {
    ($column:literal) => {
        concat!(
            "CASE WHEN ",
            $column,
            " IS NOT NULL THEN least(greatest(",
            $column,
            ", 0), 4102444800) END"
        )
    };
}
/// The same from the new one.
macro_rules! unix {
    ($column:literal) => {
        concat!("extract(epoch FROM ", $column, ")::bigint")
    };
}
pub(super) use {moment, unix};

pub(super) struct Table {
    /// Name in the report: that of the new table, or part of it.
    pub name: &'static str,
    /// Columns: `k` text, `doc` jsonb, `why` text: the row is left out for this reason, `note` text: it
    /// is copied, but changed.
    pub old: &'static str,
    /// Columns: `k` text, `doc` jsonb.
    pub new: &'static str,
    /// `$1`: array of objects, `doc` with `k` added.
    pub write: &'static str,
    /// Run after the rows.
    pub then: Option<&'static str>,
}

/// What a server needs before it can take a torrent: choices of the owner, block lists, relays, scores.
pub(super) const FIRST: &[Table] = &[
    Table {
        name: "blocked_infohashes",
        old: concat!(
            "SELECT infohash AS k, jsonb_build_object('at', ",
            moment!("blocked_at"),
            ", 'rule', rule_version, 'origin', origin) AS doc,
                CASE WHEN infohash !~ '^[0-9a-f]{40}$' THEN 'not a hash' END AS why, NULL AS note
             FROM blocked_infohashes"
        ),
        new: concat!(
            "SELECT encode(infohash, 'hex') AS k, jsonb_build_object('at', ",
            unix!("blocked_at"),
            ", 'rule', rule_version, 'origin', origin) AS doc FROM blocked_infohashes"
        ),
        write: "INSERT INTO blocked_infohashes (infohash, blocked_at, rule_version, origin)
             SELECT decode(k, 'hex'), to_timestamp(at), rule, origin
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k text, at bigint, rule smallint, origin text)
             ORDER BY k ON CONFLICT DO NOTHING",
        then: None,
    },
    Table {
        name: "blocked_events",
        old: concat!(
            "SELECT id AS k, jsonb_build_object('at', ",
            moment!("blocked_at"),
            ") AS doc, CASE WHEN id !~ '^[0-9a-f]{64}$' THEN 'not a hash' END AS why, NULL AS note
             FROM blocked_events"
        ),
        new: concat!(
            "SELECT encode(id, 'hex') AS k, jsonb_build_object('at', ",
            unix!("blocked_at"),
            ") AS doc FROM blocked_events"
        ),
        write: "INSERT INTO blocked_events (id, blocked_at)
             SELECT decode(k, 'hex'), to_timestamp(at)
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k text, at bigint)
             ORDER BY k ON CONFLICT DO NOTHING",
        then: None,
    },
    // The old id of the index belongs to the old index.
    Table {
        name: "settings",
        old: "SELECT key AS k, jsonb_build_object('value', value) AS doc,
                CASE WHEN octet_length(key) NOT BETWEEN 1 AND 100 THEN 'bad key' END AS why,
                NULL AS note
             FROM settings WHERE key <> 'search.index_id'",
        new: "SELECT key AS k, jsonb_build_object('value', value #>> '{}') AS doc FROM settings",
        write: "INSERT INTO settings (key, value) SELECT k, to_jsonb(value)
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k text, value text)
             ORDER BY k ON CONFLICT DO NOTHING",
        then: None,
    },
    Table {
        name: "local_overrides",
        old: concat!(
            "SELECT pubkey AS k, jsonb_build_object('action', action, 'at', ",
            moment!("created_at"),
            ") AS doc, CASE WHEN pubkey !~ '^[0-9a-f]{64}$' THEN 'not a key' END AS why, NULL AS note
             FROM local_overrides"
        ),
        new: concat!(
            "SELECT encode(pubkey, 'hex') AS k, jsonb_build_object('action', action, 'at', ",
            unix!("created_at"),
            ") AS doc FROM local_overrides"
        ),
        write: "INSERT INTO local_overrides (pubkey, action, created_at)
             SELECT decode(k, 'hex'), action, to_timestamp(at)
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k text, action text, at bigint)
             ORDER BY k ON CONFLICT DO NOTHING",
        then: None,
    },
    Table {
        name: "saved_searches",
        old: concat!(
            "SELECT id::text AS k, jsonb_build_object('name', name, 'query', query, 'notify', notify,
                'checked', ",
            moment!("last_checked"),
            ", 'seen', last_seen_created_at) AS doc,
                CASE WHEN jsonb_typeof(query) <> 'object' THEN 'not a query' END AS why, NULL AS note
             FROM saved_searches"
        ),
        new: concat!(
            "SELECT id::text AS k, jsonb_build_object('name', name, 'query', query, 'notify', notify,
                'checked', ",
            unix!("last_checked_at"),
            ", 'seen', seen_created_unix) AS doc FROM saved_searches"
        ),
        write: "INSERT INTO saved_searches (id, name, query, notify, last_checked_at, seen_created_unix)
             OVERRIDING SYSTEM VALUE
             SELECT k, name, query, notify, to_timestamp(checked), seen
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k bigint, name text, query jsonb,
                 notify boolean, checked bigint, seen bigint)
             ORDER BY k ON CONFLICT DO NOTHING",
        then: Some(
            "SELECT setval(pg_get_serial_sequence('saved_searches', 'id'),
                 (SELECT coalesce(max(id), 0) + 1 FROM saved_searches), false)",
        ),
    },
    Table {
        name: "probe_corrections",
        old: concat!(
            "SELECT id::text AS k, jsonb_build_object('infohash', infohash, 'file_i', file_i,
                'track', track, 'pos', pos, 'removed', removed, 'set_lang', set_lang, 'lang', lang,
                'set_kinds', set_kinds, 'kinds', to_jsonb(kinds), 'set_name', set_name, 'name', name,
                'detected', detected, 'device', device, 'created', ",
            moment!("created_at"),
            ", 'updated', ",
            moment!("updated_at"),
            ") AS doc, CASE WHEN infohash !~ '^[0-9a-f]{40}$' THEN 'not a hash' END AS why,
                NULL AS note
             FROM probe_corrections"
        ),
        new: concat!(
            "SELECT id::text AS k, jsonb_build_object('infohash', encode(infohash, 'hex'),
                'file_i', file_i, 'track', track, 'pos', pos, 'removed', removed,
                'set_lang', set_lang, 'lang', lang, 'set_kinds', set_kinds, 'kinds', to_jsonb(kinds),
                'set_name', set_name, 'name', name, 'detected', detected, 'device', device,
                'created', ",
            unix!("created_at"),
            ", 'updated', ",
            unix!("updated_at"),
            ") AS doc FROM probe_corrections"
        ),
        write: "INSERT INTO probe_corrections (id, infohash, file_i, track, pos, removed, set_lang, lang,
                 set_kinds, kinds, set_name, name, detected, device, created_at, updated_at)
             OVERRIDING SYSTEM VALUE
             SELECT k, decode(infohash, 'hex'), file_i, track, pos, removed, set_lang, lang, set_kinds,
                    kinds, set_name, name, detected, device, to_timestamp(created),
                    to_timestamp(updated)
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k bigint, infohash text, file_i integer,
                 track text, pos smallint, removed boolean, set_lang boolean, lang text,
                 set_kinds boolean, kinds text[], set_name boolean, name text, detected jsonb,
                 device text, created bigint, updated bigint)
             ORDER BY k ON CONFLICT DO NOTHING",
        then: Some(
            "SELECT setval(pg_get_serial_sequence('probe_corrections', 'id'),
                 (SELECT coalesce(max(id), 0) + 1 FROM probe_corrections), false)",
        ),
    },
    Table {
        name: "relays",
        old: concat!(
            "SELECT url AS k, jsonb_build_object('source', CASE WHEN known THEN source ELSE 'hint' END,
                'enabled', enabled, 'neg', supports_neg, 'failures', greatest(consecutive_failures, 0),
                'next', ",
            moment!("next_try_at"),
            ", 'ok', ",
            moment!("last_ok"),
            ", 'error', last_err, 'events', events_found, 'torrents', torrents_found,
                'cc', CASE WHEN octet_length(geo_cc) <= 2 THEN geo_cc END, 'asn', geo_asn,
                'placed', ",
            moment!("geo_checked_at"),
            ") AS doc, NULL AS why, CASE WHEN NOT known THEN 'unknown source, now hint' END AS note
             FROM relays, LATERAL (SELECT source IN ('seed', 'nip65', 'kind3', 'hint', 'nip66',
                                                     'manual') AS known) s"
        ),
        new: concat!(
            "SELECT url AS k, jsonb_build_object('source', source, 'enabled', enabled,
                'neg', supports_neg, 'failures', consecutive_failures, 'next', ",
            unix!("next_try_at"),
            ", 'ok', ",
            unix!("last_ok_at"),
            ", 'error', last_error, 'events', events_found, 'torrents', torrents_found,
                'cc', geo_cc, 'asn', geo_asn, 'placed', ",
            unix!("geo_checked_at"),
            ") AS doc FROM relays"
        ),
        write: "INSERT INTO relays (url, source, enabled, supports_neg, consecutive_failures, next_try_at,
                 last_ok_at, last_error, events_found, torrents_found, geo_cc, geo_asn, geo_checked_at)
             SELECT k, source, enabled, neg, failures, to_timestamp(next), to_timestamp(ok), error,
                    events, torrents, cc, asn, to_timestamp(placed)
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k text, source text, enabled boolean,
                 neg boolean, failures integer, next bigint, ok bigint, error text, events bigint,
                 torrents bigint, cc text, asn integer, placed bigint)
             ORDER BY k ON CONFLICT DO NOTHING",
        then: None,
    },
    // Before the events, which take their trust from here. `listings_done` stays false: the server
    // looks at the listings of each publisher once (`nostr::trust::finish`).
    Table {
        name: "trust_cache",
        old: concat!(
            "SELECT pubkey AS k, jsonb_build_object(
                'root', CASE WHEN root ~ '^[0-9a-f]{64}$' THEN root END, 'score', score,
                'factors', factors, 'at', ",
            moment!("computed_at"),
            ", 'graph', graph_version) AS doc,
                CASE WHEN pubkey !~ '^[0-9a-f]{64}$' THEN 'not a key'
                     WHEN score NOT BETWEEN 0 AND 100 OR jsonb_typeof(factors) <> 'array'
                     THEN 'not a score' END AS why, NULL AS note
             FROM trust_cache"
        ),
        new: concat!(
            "SELECT encode(pubkey, 'hex') AS k, jsonb_build_object('root', encode(root, 'hex'),
                'score', score, 'factors', factors, 'at', ",
            unix!("computed_at"),
            ", 'graph', graph_version) AS doc FROM trust_cache"
        ),
        write: "INSERT INTO trust_cache (pubkey, root, score, factors, computed_at, graph_version)
             SELECT decode(k, 'hex'), decode(root, 'hex'), score, factors, to_timestamp(at), graph
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k text, root text, score smallint,
                 factors jsonb, at bigint, graph bigint)
             ORDER BY k ON CONFLICT DO NOTHING",
        then: None,
    },
];

/// Only once every event is in: a cursor says that all before it is stored.
pub(super) const CURSORS: Table = Table {
    name: "cursors",
    old:
        "SELECT c.relay || ' ' || c.kind AS k, jsonb_build_object('relay', c.relay, 'kind', c.kind,
            'newest', c.newest_seen, 'until', c.backfill_until, 'done', c.backfill_done) AS doc,
            CASE WHEN r.url IS NULL THEN 'its relay is not known' END AS why, NULL AS note
         FROM cursors c LEFT JOIN relays r ON r.url = c.relay",
    new: "SELECT relay || ' ' || kind AS k, jsonb_build_object('relay', relay, 'kind', kind,
            'newest', newest_unix, 'until', backfill_until_unix, 'done', backfill_done) AS doc
         FROM cursors",
    write: "INSERT INTO cursors (relay, kind, newest_unix, backfill_until_unix, backfill_done)
         SELECT relay, kind, newest, until, done
         FROM jsonb_to_recordset($1::text::jsonb) AS x(relay text, kind integer, newest bigint,
             until bigint, done boolean)
         ORDER BY relay, kind ON CONFLICT DO NOTHING",
    then: None,
};

pub(super) const LINKS: &str = "torrent_media, by hand";

/// The titles of the links that the owner made, under their old ids, then the links. What the matchers
/// found is not copied: they run again.
pub(super) const MEDIA: &[Table] = &[
    Table {
        name: "media, linked by hand",
        old: concat!(
            "SELECT id::text AS k, jsonb_build_object('kind', kind, 'imdb', tt, 'tmdb_movie', tmdb_movie,
                'tmdb_tv', tmdb_tv, 'tvdb', tvdb, 'mal', mal, 'anilist', anilist, 'anidb', anidb,
                'title', title, 'original_title', original_title, 'year', year, 'end_year', end_year,
                'genres', to_jsonb(genres), 'rating', rating, 'votes', votes, 'runtime', runtime_min,
                'at', ",
            moment!("updated_at"),
            ") AS doc, NULL AS why,
                CASE WHEN imdb IS NOT NULL AND tt IS NULL THEN 'IMDb id out of range, left empty' END
                    AS note
             FROM media m, LATERAL (SELECT CASE WHEN imdb ~ '^tt[0-9]{1,18}$' THEN
                 CASE WHEN substr(imdb, 3)::bigint BETWEEN 1 AND 2147483647
                      THEN substr(imdb, 3)::bigint END END AS tt) i
             WHERE EXISTS (SELECT 1 FROM torrent_media l WHERE l.media_id = m.id
                                                           AND l.method = 'manual')"
        ),
        new: concat!(
            "SELECT id::text AS k, jsonb_build_object('kind', kind, 'imdb', imdb, 'tmdb_movie', tmdb_movie,
                'tmdb_tv', tmdb_tv, 'tvdb', tvdb, 'mal', mal, 'anilist', anilist, 'anidb', anidb,
                'title', title, 'original_title', original_title, 'year', year, 'end_year', end_year,
                'genres', to_jsonb(genres), 'rating', rating, 'votes', votes, 'runtime', runtime_min,
                'at', ",
            unix!("updated_at"),
            ") AS doc FROM media"
        ),
        write: "INSERT INTO media (id, kind, imdb, tmdb_movie, tmdb_tv, tvdb, mal, anilist, anidb, title,
                 original_title, year, end_year, genres, rating, votes, runtime_min, updated_at)
             OVERRIDING SYSTEM VALUE
             SELECT k, kind, imdb, tmdb_movie, tmdb_tv, tvdb, mal, anilist, anidb, title,
                    original_title, year, end_year, genres, rating, votes, runtime, to_timestamp(at)
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k bigint, kind text, imdb integer,
                 tmdb_movie integer, tmdb_tv integer, tvdb integer, mal integer, anilist integer,
                 anidb integer, title text, original_title text, year integer, end_year integer,
                 genres text[], rating real, votes integer, runtime integer, at bigint)
             ORDER BY k ON CONFLICT DO NOTHING",
        // `reserve_title_ids` did it.
        then: None,
    },
    Table {
        name: LINKS,
        old: concat!(
            "SELECT infohash AS k, jsonb_build_object('media', media_id, 'season', season,
                'episode', episode, 'confidence', least(greatest(confidence, 0::real), 1::real),
                'version', least(greatest(matcher_version, 0), 999), 'at', ",
            moment!("matched_at"),
            ") AS doc, CASE WHEN infohash !~ '^[0-9a-f]{40}$' THEN 'not a hash' END AS why,
                NULL AS note
             FROM torrent_media WHERE method = 'manual'"
        ),
        new: concat!(
            "SELECT encode(t.infohash, 'hex') AS k, jsonb_build_object('media', m.media_id,
                'season', m.season, 'episode', m.episode, 'confidence', m.confidence,
                'version', m.matcher_version, 'at', ",
            unix!("m.matched_at"),
            ") AS doc FROM torrent_media m JOIN torrents t ON t.id = m.torrent_id
             WHERE m.method = 'manual'"
        ),
        write: "INSERT INTO torrent_media (torrent_id, media_id, matched_at, season, episode, confidence,
                 matcher_version, method)
             SELECT t.id, x.media, to_timestamp(x.at), x.season, x.episode, x.confidence, x.version,
                    'manual'
             FROM jsonb_to_recordset($1::text::jsonb) AS x(k text, media bigint, season integer,
                 episode integer, confidence real, version smallint, at bigint)
             JOIN torrents t ON t.infohash = decode(x.k, 'hex')
             JOIN media m ON m.id = x.media
             ORDER BY t.id ON CONFLICT DO NOTHING",
        then: None,
    },
];

/// New titles get ids above all that the old database ever gave out. Old ids live on outside of it, in
/// the text of saved searches (`media:123`), bookmarks and the caches of clients (posters), and must
/// find nothing rather than another title.
pub(super) async fn reserve_title_ids(old: &mut PgConnection, pool: &PgPool) -> sqlx::Result<()> {
    let last: i64 = sqlx::query_scalar(
        "SELECT greatest(max(id), 0,
                         pg_sequence_last_value(pg_get_serial_sequence('media', 'id')::regclass))
         FROM media",
    )
    .fetch_one(old)
    .await?;
    sqlx::query("SELECT setval(pg_get_serial_sequence('media', 'id'), $1 + 1, false)")
        .bind(last)
        .execute(pool)
        .await?;
    Ok(())
}

/// Copy a table, from its first row: what is there already stays. Returns the rows read.
pub(super) async fn copy(
    old: &mut PgConnection,
    pool: &PgPool,
    table: &Table,
    batch: usize,
) -> sqlx::Result<u64> {
    let mut read = 0;
    let mut docs: Vec<String> = Vec::new();
    {
        let sql = AssertSqlSafe(format!(
            "SELECT (doc || jsonb_build_object('k', k))::text FROM ({}) s WHERE why IS NULL",
            table.old
        ));
        let mut rows = sqlx::query_scalar::<_, String>(sql).fetch(old);
        while let Some(doc) = rows.try_next().await? {
            read += 1;
            docs.push(doc);
            if docs.len() == batch {
                write(pool, table, &docs).await?;
                docs.clear();
            }
        }
    }
    write(pool, table, &docs).await?;
    if let Some(sql) = table.then {
        sqlx::query(sql).execute(pool).await?;
    }
    Ok(read)
}

async fn write(pool: &PgPool, table: &Table, docs: &[String]) -> sqlx::Result<()> {
    if docs.is_empty() {
        return Ok(());
    }
    sqlx::query(table.write)
        .bind(format!("[{}]", docs.join(",")))
        .execute(pool)
        .await?;
    Ok(())
}
