-- Each query returns the violations of one rule of docs/SCHEMA.md; an empty result is a pass.
-- schema_rules.rs runs them in the schema of its test (current_schema()). `_sqlx_migrations` belongs
-- to sqlx and is left out.
-- Partitions (relispartition) are covered by their parent.

-- R1 names: snake_case; indexes and constraints end in _pkey, _key, _idx, _fkey or a named check
SELECT 'R1 name' AS rule, relname FROM pg_class WHERE relnamespace = current_schema()::regnamespace AND relname !~ '^[a-z][a-z0-9_]*$' AND relname NOT LIKE '\_sqlx\_migrations%'
UNION ALL SELECT 'R1 index name', c.relname FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
 WHERE c.relnamespace = current_schema()::regnamespace AND NOT c.relispartition AND c.relname !~ '_(pkey|key|idx)$'
-- R2 comments: class on tables, a Retention, a comment on every plain index
UNION ALL SELECT 'R2 table class', c.relname FROM pg_class c WHERE relnamespace = current_schema()::regnamespace AND relkind IN ('r', 'p') AND relname <> '_sqlx_migrations'
 AND coalesce(obj_description(c.oid, 'pg_class'), '') !~ '^\[(user|crawl|queue|cache|state)\] '
UNION ALL SELECT 'R2 retention', c.relname FROM pg_class c WHERE relnamespace = current_schema()::regnamespace AND relkind IN ('r', 'p') AND relname <> '_sqlx_migrations'
 AND obj_description(c.oid, 'pg_class') !~ '^\[queue\]' AND obj_description(c.oid, 'pg_class') !~ 'Retention: '
UNION ALL SELECT 'R2 index comment', c.relname FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
 WHERE c.relnamespace = current_schema()::regnamespace AND NOT c.relispartition AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = c.oid AND k.contype IN ('p', 'u'))
 AND obj_description(c.oid, 'pg_class') IS NULL
-- R3 keys: every table has a primary key (imdb_names excepted)
UNION ALL SELECT 'R3 primary key', c.relname FROM pg_class c WHERE relnamespace = current_schema()::regnamespace AND relkind IN ('r', 'p') AND relname <> 'imdb_names'
 AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'p')
UNION ALL SELECT 'R3 torrent_id is bigint and leads the key', c.relname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
 WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p') AND NOT c.relispartition AND a.attname = 'torrent_id'
 AND (a.atttypid <> 'int8'::regtype OR NOT EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid AND i.indkey[0] = a.attnum)) AND c.relname <> 'search_changes'
UNION ALL SELECT 'R3 infohash lives in four tables', c.relname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
 WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p') AND a.attname = 'infohash' AND c.relname NOT IN ('torrents', 'dht_seen', 'blocked_infohashes', 'probe_corrections')
-- R4 hashes are bytea with a length check or a foreign key
UNION ALL SELECT 'R4 hash column', c.relname || '.' || a.attname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
 WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped
 AND a.attname ~ '(^|_)(infohash|infohash_v2|pubkey|event_id|publisher|follower|followee|muter|reporter|hash)$'
 AND (a.atttypid <> 'bytea'::regtype OR NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conrelid = c.oid AND a.attnum = ANY (k.conkey) AND (k.contype = 'f' OR (k.contype = 'c' AND pg_get_constraintdef(k.oid) ~ 'octet_length'))))
-- R5 time: *_at and *_until <=> timestamptz, *_unix => bigint
UNION ALL SELECT 'R5 time column', c.relname || '.' || a.attname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
 WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p') AND NOT c.relispartition AND a.attnum > 0 AND NOT a.attisdropped AND c.relname <> '_sqlx_migrations'
 AND ((a.atttypid = 'timestamptz'::regtype) <> (a.attname ~ '(^at|_at|_until)$') OR (a.attname ~ '_unix$' AND a.atttypid <> 'int8'::regtype) OR a.atttypid IN ('timestamp'::regtype, 'time'::regtype, 'timetz'::regtype))
-- R6 types never used
UNION ALL SELECT 'R6 type', c.relname || '.' || a.attname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
 WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped AND a.atttypid IN ('json'::regtype, 'varchar'::regtype, 'bpchar'::regtype, 'money'::regtype)
UNION ALL SELECT 'R6 enum type', typname FROM pg_type WHERE typnamespace = current_schema()::regnamespace AND typtype = 'e'
UNION ALL SELECT 'R6 id must be identity', c.relname FROM pg_attrdef d JOIN pg_class c ON c.oid = d.adrelid WHERE c.relnamespace = current_schema()::regnamespace AND pg_get_expr(d.adbin, d.adrelid) ~ 'nextval'
-- R7 value sets: a column with one of these names carries a CHECK
UNION ALL SELECT 'R7 value set without CHECK', c.relname || '.' || a.attname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
 WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p') AND a.attname IN ('status', 'state', 'lane', 'via', 'category', 'origin', 'method', 'action', 'layer', 'matcher', 'track')
 AND c.relname <> 'anime_entries' AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'c' AND a.attnum = ANY (k.conkey))
-- R8 arrays and booleans are never null
UNION ALL SELECT 'R8 nullable array or boolean', c.relname || '.' || a.attname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_type t ON t.oid = a.atttypid
 WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped AND NOT a.attnotnull AND (t.typcategory = 'A' OR t.oid = 'bool'::regtype) AND (c.relname, a.attname) <> ('relays', 'supports_neg')
-- R9 foreign keys: cascade, a leading index on the child, none from a user table
UNION ALL SELECT 'R9 foreign key without index', conrelid::regclass || '.' || conname FROM pg_constraint k WHERE connamespace = current_schema()::regnamespace AND contype = 'f' AND confrelid <> 'sources'::regclass
 AND NOT EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = k.conrelid AND i.indpred IS NULL AND i.indkey[0] = k.conkey[1])
UNION ALL SELECT 'R9 foreign key without cascade', conrelid::regclass || '.' || conname FROM pg_constraint WHERE connamespace = current_schema()::regnamespace AND contype = 'f' AND confdeltype <> 'c' AND confrelid <> 'sources'::regclass
UNION ALL SELECT 'R9 user table with foreign key', conrelid::regclass || '.' || conname FROM pg_constraint WHERE connamespace = current_schema()::regnamespace AND contype = 'f' AND obj_description(conrelid, 'pg_class') ~ '^\[user\]'
UNION ALL SELECT 'R9 torrent_id without foreign key', c.relname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p') AND NOT c.relispartition AND a.attname = 'torrent_id'
 AND c.relname NOT IN ('search_changes', 'liveness_history') AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'f' AND a.attnum = ANY (k.conkey))
-- R10 triggers: per statement, AFTER, only on the known tables; their functions never UPDATE
UNION ALL SELECT 'R10 row or BEFORE trigger', tgname FROM pg_trigger g JOIN pg_class c ON c.oid = g.tgrelid WHERE c.relnamespace = current_schema()::regnamespace AND NOT tgisinternal AND (tgtype & 3) <> 0
UNION ALL SELECT 'R10 trigger on another table', c.relname FROM pg_trigger g JOIN pg_class c ON c.oid = g.tgrelid WHERE c.relnamespace = current_schema()::regnamespace AND NOT tgisinternal
 AND c.relname NOT IN ('torrents', 'listings', 'torrent_media', 'probes', 'media', 'local_overrides', 'relays')
UNION ALL SELECT 'R10 trigger function updates', proname FROM pg_proc WHERE pronamespace = current_schema()::regnamespace AND prorettype = 'trigger'::regtype AND prosrc ~* '(^|\s)UPDATE\s'
-- R11 no UNLOGGED table
UNION ALL SELECT 'R11 unlogged', relname FROM pg_class WHERE relnamespace = current_schema()::regnamespace AND relkind IN ('r', 'p') AND relpersistence <> 'p'
-- R12 queues have their own autovacuum settings (leases: a few dozen rows)
UNION ALL SELECT 'R12 queue autovacuum', c.relname FROM pg_class c WHERE relnamespace = current_schema()::regnamespace AND relkind = 'r' AND obj_description(c.oid, 'pg_class') ~ '^\[queue\]' AND c.relname <> 'liveness_leases'
 AND coalesce(array_to_string(reloptions, ','), '') !~ 'autovacuum_vacuum_scale_factor'
-- R13 hot rows stay HOT: these tables get no further index, fillfactor under 100
UNION ALL SELECT 'R13 extra index', t.n FROM (VALUES ('dht_seen', 1), ('liveness', 2)) t(n, m) WHERE (SELECT count(*) FROM pg_index WHERE indrelid = t.n::regclass) <> t.m
UNION ALL SELECT 'R13 fillfactor', relname FROM pg_class WHERE relnamespace = current_schema()::regnamespace AND relname IN ('dht_seen', 'liveness') AND coalesce(array_to_string(reloptions, ','), '') !~ 'fillfactor=85'
-- R14 every not-validated constraint and invalid index was finished
UNION ALL SELECT 'R14 not valid', conname FROM pg_constraint WHERE connamespace = current_schema()::regnamespace AND NOT convalidated
UNION ALL SELECT 'R14 invalid index', indexrelid::regclass::text FROM pg_index JOIN pg_class c ON c.oid = indexrelid WHERE c.relnamespace = current_schema()::regnamespace AND NOT indisvalid
ORDER BY 1, 2;
