//! The rules of docs/SCHEMA.md that a program can check: `schema_rules.sql` over the catalogue, and
//! the text of the migration files ("Adding a migration").

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use crate::common::*;

use magnetar_server::db::guard::BASELINE;
use magnetar_server::db::migrate::{SCHEMA, concurrent_index};
use sha2::{Digest, Sha256};
use sqlx::{Executor, PgPool};

const RULES: &str = include_str!("schema_rules.sql");

/// Rule and object of every violation in the current schema. Also for a schema that DDL outside the
/// migrations has changed, such as an IMDb import.
pub async fn violations(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as(RULES).fetch_all(pool).await.unwrap()
}

#[tokio::test]
async fn the_schema_keeps_its_rules() {
    let Some(db) = test_db().await else { return };
    assert_eq!(violations(db.pool()).await, []);
}

/// Every query of the file finds what it is for: each label of the file comes back.
#[tokio::test]
async fn every_rule_finds_a_violation() {
    let Some(db) = test_db().await else { return };
    db.pool()
        .execute(
            r#"CREATE TYPE bad_enum AS ENUM ('a');
            CREATE UNLOGGED TABLE bad (infohash text, torrent_id integer, created_at bigint,
                j json, flags text[], status text, s serial);
            CREATE INDEX "badIndex" ON bad (status);
            CREATE TABLE bad_parent (id bigint PRIMARY KEY);
            COMMENT ON TABLE bad_parent IS '[queue] x';
            CREATE TABLE bad_child (id bigint PRIMARY KEY, parent bigint REFERENCES bad_parent (id));
            COMMENT ON TABLE bad_child IS '[user] x';
            CREATE TRIGGER t BEFORE INSERT ON bad_child FOR EACH ROW
                EXECUTE FUNCTION suppress_redundant_updates_trigger();
            CREATE FUNCTION bad_trigger() RETURNS trigger LANGUAGE plpgsql AS
                $$ BEGIN UPDATE counters SET total = 0; RETURN NULL; END $$;
            CREATE INDEX dht_seen_status_idx ON dht_seen (status);
            ALTER TABLE liveness RESET (fillfactor);
            ALTER TABLE media ADD CONSTRAINT media_votes CHECK (votes > -5) NOT VALID;
            INSERT INTO media (kind, title) VALUES ('movie', 'a'), ('movie', 'b')"#,
        )
        .await
        .unwrap();
    db.pool()
        .execute("CREATE UNIQUE INDEX CONCURRENTLY media_kind_idx ON media (kind)")
        .await
        .unwrap_err();
    let found: BTreeSet<String> = violations(db.pool())
        .await
        .into_iter()
        .map(|(rule, _)| rule)
        .collect();
    let labels: BTreeSet<String> = RULES
        .split("SELECT '")
        .skip(1)
        .filter_map(|s| s.split('\'').next())
        .filter(|s| s.starts_with('R'))
        .map(str::to_string)
        .collect();
    assert!(labels.len() > 25, "{labels:?}");
    assert_eq!(found, labels);
}

// --- The files ---

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")
}

/// Name and text of every file but `CHECKSUMS`, sorted by name.
fn files() -> Vec<(String, String)> {
    let mut all: Vec<(String, String)> = std::fs::read_dir(dir())
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name() != "CHECKSUMS")
        .map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name, std::fs::read_to_string(e.path()).unwrap())
        })
        .collect();
    all.sort();
    all
}

/// Point 1: a merged file is never edited. After adding a file:
/// `cd crates/server/migrations && sha256sum <file> >> CHECKSUMS`.
#[test]
fn checksums_cover_every_file() {
    let listed = std::fs::read_to_string(dir().join("CHECKSUMS")).unwrap();
    let actual: String = files()
        .iter()
        .map(|(name, sql)| format!("{}  {name}\n", hex::encode(Sha256::digest(sql))))
        .collect();
    assert_eq!(listed, actual);
}

/// The binary holds the files of the directory (`build.rs` watches it).
#[test]
fn the_program_embeds_every_file() {
    let embedded: Vec<(i64, &str)> = SCHEMA.iter().map(|m| (m.version, m.sql.as_str())).collect();
    let files = files();
    let on_disk: Vec<(i64, &str)> = files
        .iter()
        .map(|(name, sql)| {
            (
                name.split('_').next().unwrap().parse().unwrap(),
                sql.as_str(),
            )
        })
        .collect();
    assert_eq!(embedded.len(), on_disk.len());
    assert!(embedded == on_disk, "run cargo build again");
}

#[test]
fn the_files_follow_the_rules() {
    let files = files();
    let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names_wrong(&names), Vec::<String>::new());
    for (name, sql) in &files[1..] {
        assert_eq!(file_wrong(sql), Vec::<String>::new(), "{name}");
    }
}

/// Point 2: `YYYYMMDDHHMMSS_what_changes.sql`, unique, the baseline first.
fn names_wrong(names: &[&str]) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut last = 0;
    for name in names {
        let number = name
            .strip_suffix(".sql")
            .and_then(|n| n.split_once('_'))
            .filter(|(digits, what)| {
                digits.len() == 14
                    && !what.is_empty()
                    && what
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            })
            .and_then(|(digits, _)| digits.parse::<i64>().ok())
            .filter(|n| {
                let part = |div: i64, len: i64| n / div % len;
                (1..=12).contains(&part(100_000_000, 100))
                    && (1..=31).contains(&part(1_000_000, 100))
                    && part(10_000, 100) < 24
                    && part(100, 100) < 60
                    && part(1, 100) < 60
            });
        match number {
            None => wrong.push(format!("{name}: not YYYYMMDDHHMMSS_what_changes.sql")),
            Some(n) if last == 0 && n != BASELINE => {
                wrong.push(format!("{name}: the baseline must be the first"));
            }
            Some(n) if n <= last => wrong.push(format!("{name}: number used twice")),
            Some(n) => last = n,
        }
    }
    wrong
}

/// One statement: its words in upper case, one-character signs, and literals as they are. Comments
/// are gone, a dollar-quoted body is `$$`.
struct Statement {
    words: Vec<String>,
    /// A line `-- allowed: <reason>` is just above it.
    allowed: bool,
}

impl Statement {
    fn starts(&self, with: &str) -> bool {
        starts(&self.words, with)
    }
}

fn starts(words: &[String], with: &str) -> bool {
    let with: Vec<&str> = with.split(' ').collect();
    words.len() >= with.len() && words.iter().zip(&with).all(|(a, b)| a == b)
}

fn has(words: &[String], what: &str) -> bool {
    (0..words.len()).any(|i| starts(&words[i..], what))
}

fn statements(sql: &str) -> Vec<Statement> {
    let mut out = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut allowed = false;
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        let len = if rest.starts_with("--") {
            let line = rest.lines().next().unwrap_or("");
            if words.is_empty() {
                allowed = line
                    .strip_prefix("-- allowed:")
                    .is_some_and(|reason| !reason.trim().is_empty());
            }
            line.len()
        } else if rest.starts_with("/*") {
            let mut depth = 0;
            let mut at = 0;
            loop {
                let r = &rest[at..];
                if r.starts_with("/*") {
                    depth += 1;
                    at += 2;
                } else if r.starts_with("*/") {
                    depth -= 1;
                    at += 2;
                } else {
                    at += r.chars().next().expect("unclosed comment").len_utf8();
                }
                if depth == 0 {
                    break at;
                }
            }
        } else if c == '\'' {
            let escapes = words.last().is_some_and(|w| w == "E");
            let mut end = 1;
            loop {
                let r = &rest[end..];
                if r.starts_with("''") || (escapes && r.starts_with('\\')) {
                    end += 1 + r[1..].chars().next().expect("unclosed text").len_utf8();
                } else if r.starts_with('\'') {
                    break;
                } else {
                    end += r.chars().next().expect("unclosed text").len_utf8();
                }
            }
            words.push(rest[..=end].to_string());
            end + 1
        } else if c == '"' {
            let end = 2 + rest[1..].find('"').expect("unclosed name");
            words.push(rest[..end].to_string());
            end
        } else if c == '$' {
            let tag = &rest[..2 + rest[1..].find('$').expect("unclosed body")];
            let body = rest[tag.len()..].find(tag).expect("unclosed body");
            words.push("$$".into());
            body + 2 * tag.len()
        } else if c.is_alphanumeric() || c == '_' {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '$'))
                .unwrap_or(rest.len());
            words.push(rest[..end].to_uppercase());
            end
        } else {
            if c == ';' {
                out.push(Statement {
                    words: std::mem::take(&mut words),
                    allowed,
                });
                allowed = false;
            } else if !c.is_whitespace() {
                words.push(c.to_string());
            }
            c.len_utf8()
        };
        rest = &rest[len..];
    }
    if !words.is_empty() {
        out.push(Statement { words, allowed });
    }
    out
}

/// The parts of an ALTER TABLE, split at the commas outside brackets.
fn actions(words: &[String]) -> Vec<&[String]> {
    let mut depth = 0;
    words
        .split(|w| {
            match w.as_str() {
                "(" | "[" => depth += 1,
                ")" | "]" => depth -= 1,
                _ => {}
            }
            depth == 0 && w == ","
        })
        .collect()
}

/// Points 3 to 6, for a file after the baseline.
fn file_wrong(sql: &str) -> Vec<String> {
    let all = statements(sql);
    let mut wrong: Vec<String> = Vec::new();
    // sqlx decides by the first characters of the file.
    if sql.starts_with("-- no-transaction") {
        if sql.lines().next() != Some("-- no-transaction") {
            wrong.push("5: the first line is not exactly -- no-transaction".into());
        }
        if all.len() != 1 || concurrent_index(sql).is_none() {
            wrong.push("5: not one CREATE INDEX CONCURRENTLY name ON ...".into());
        }
        return wrong;
    }
    if all.first().map(|s| s.words.join(" ")).as_deref() != Some("SET LOCAL LOCK_TIMEOUT = '5s'") {
        wrong.push("3: the first statement is not SET LOCAL lock_timeout = '5s';".into());
    }
    // A table made in the same file is empty.
    let made: HashSet<&str> = all
        .iter()
        .filter(|s| s.starts("CREATE TABLE"))
        .filter_map(|s| s.words[2..].iter().find(|w| !is_filler(w)))
        .map(String::as_str)
        .collect();
    let mut added: Vec<&str> = Vec::new();
    for s in &all {
        let w = &s.words;
        let first = w.first().map_or("", String::as_str);
        // DO hides its statements from this test.
        if ["UPDATE", "DELETE", "TRUNCATE", "WITH", "MERGE", "DO"].contains(&first) && !s.allowed {
            wrong.push(format!("6: {first}: rows are changed by a job"));
        }
        if ["VACUUM", "CLUSTER"].contains(&first) {
            wrong.push(format!("4: {first} rewrites the table"));
        }
        if s.starts("CREATE INDEX") || s.starts("CREATE UNIQUE INDEX") {
            let on = w.iter().position(|w| w == "ON").unwrap_or(0);
            let table = w[on + 1..].iter().find(|w| !is_filler(w));
            if has(w, "IF NOT EXISTS") {
                wrong.push("5: IF NOT EXISTS accepts a half-built index".into());
            }
            if has(w, "CONCURRENTLY") || !table.is_some_and(|t| made.contains(t.as_str())) {
                wrong.push("5: an index on an existing table needs a file of its own".into());
            }
        }
        if !s.starts("ALTER TABLE") {
            continue;
        }
        let Some(at) = w[2..].iter().position(|w| !is_filler(w)) else {
            continue;
        };
        if made.contains(w[2 + at].as_str()) {
            continue;
        }
        for a in actions(&w[3 + at..]) {
            wrong.extend(action_wrong(a, &mut added).map(str::to_string));
        }
    }
    wrong
}

fn is_filler(word: &str) -> bool {
    ["IF", "NOT", "EXISTS", "ONLY"].contains(&word)
}

/// One action of an ALTER TABLE on a table with data. `added`: constraints of this file so far.
fn action_wrong<'a>(a: &'a [String], added: &mut Vec<&'a str>) -> Option<&'static str> {
    let any = |list: &[&str]| list.iter().any(|w| has(a, w));
    if any(&[
        "SET LOGGED",
        "SET UNLOGGED",
        "SET ACCESS METHOD",
        "SET TABLESPACE",
    ]) {
        return Some("4: rewrites the table");
    }
    if starts(a, "VALIDATE CONSTRAINT") {
        return added
            .contains(&a.get(2)?.as_str())
            .then_some("5: VALIDATE CONSTRAINT belongs in the next file");
    }
    if starts(a, "ALTER") {
        return if any(&["SET NOT NULL"]) {
            Some("5: SET NOT NULL reads the table: add a NOT NULL constraint as NOT VALID")
        } else {
            // ALTER [COLUMN] name TYPE | SET DATA TYPE
            let name = if starts(a, "ALTER COLUMN") { 2 } else { 1 };
            let rest = a.get(name + 1..)?;
            (starts(rest, "TYPE") || starts(rest, "SET DATA TYPE"))
                .then_some("4: ALTER COLUMN ... TYPE rewrites the table")
        };
    }
    if !starts(a, "ADD") {
        return None;
    }
    let second = a.get(1)?.as_str();
    if [
        "CONSTRAINT",
        "CHECK",
        "FOREIGN",
        "UNIQUE",
        "PRIMARY",
        "EXCLUDE",
        "NOT",
    ]
    .contains(&second)
    {
        if second == "CONSTRAINT" {
            added.push(a.get(2)?);
        }
        return if any(&["USING INDEX"]) {
            None
        } else if any(&["UNIQUE", "PRIMARY KEY", "EXCLUDE"]) {
            Some("5: build the index CONCURRENTLY, then ADD CONSTRAINT ... USING INDEX")
        } else {
            (!any(&["NOT VALID"])).then_some("5: the constraint is not added as NOT VALID")
        };
    }
    // ADD [COLUMN] name type ...
    let default = a.iter().position(|w| w == "DEFAULT");
    if any(&["IDENTITY", "STORED", "SERIAL", "BIGSERIAL", "SMALLSERIAL"]) {
        return Some("4: this new column rewrites the table");
    }
    if let Some(d) = default {
        // now() is the same for all rows, so it is stored once.
        let call = a[d..].windows(2).any(|w| {
            w[1] == "("
                && w[0] != "NOW"
                && w[0].starts_with(|c: char| c.is_alphabetic() || c == '_')
        });
        if call && !any(&["CHECK"]) {
            return Some("4: a default that is computed for each row rewrites the table");
        }
    }
    if any(&["CHECK", "REFERENCES", "UNIQUE", "PRIMARY KEY"]) {
        return Some("5: add the constraint of a new column on its own, as NOT VALID");
    }
    (any(&["NOT NULL"]) && default.is_none())
        .then_some("4: a new column is nullable or has a constant default")
}

#[test]
fn wrong_names_are_found() {
    let base = "20270101000000_schema.sql";
    assert_eq!(names_wrong(&[base, "20270102030405_x_2.sql"]), [""; 0]);
    for bad in [
        "20270102_x.sql",
        "20271302030405_x.sql",
        "20270102250405_x.sql",
        "20270102030405.sql",
        "20270102030405_X.sql",
        "20270102030405_x.up",
        "notes.txt",
    ] {
        assert_eq!(names_wrong(&[base, bad]).len(), 1, "{bad}");
    }
    assert_eq!(names_wrong(&["20261112000000_x.sql", base]).len(), 1);
    let twice = ["20270102030405_a.sql", "20270102030405_b.sql"];
    assert_eq!(names_wrong(&[base, twice[0], twice[1]]).len(), 1);
}

#[test]
fn wrong_statements_are_found() {
    for (point, sql) in [
        ("4", "ALTER TABLE media ALTER COLUMN year TYPE bigint"),
        ("4", "ALTER TABLE media ALTER year SET DATA TYPE bigint"),
        (
            "4",
            "ALTER TABLE media ADD COLUMN n bigint GENERATED ALWAYS AS IDENTITY",
        ),
        (
            "4",
            "ALTER TABLE media ADD n int GENERATED ALWAYS AS (year + 1) STORED",
        ),
        (
            "4",
            "ALTER TABLE media ADD COLUMN n uuid DEFAULT gen_random_uuid()",
        ),
        (
            "4",
            "ALTER TABLE media ADD COLUMN a int, ADD COLUMN n bigserial",
        ),
        ("4", "ALTER TABLE media ADD COLUMN n int NOT NULL"),
        ("4", "ALTER TABLE IF EXISTS ONLY media SET UNLOGGED"),
        ("4", "alter table media set logged"),
        ("4", "VACUUM FULL media"),
        ("5", "ALTER TABLE media ADD CONSTRAINT c CHECK (year > 0)"),
        (
            "5",
            "ALTER TABLE media ADD FOREIGN KEY (year) REFERENCES b (id)",
        ),
        ("5", "ALTER TABLE media ADD CONSTRAINT c NOT NULL year"),
        ("5", "ALTER TABLE media ADD CONSTRAINT c UNIQUE (year)"),
        (
            "5",
            "ALTER TABLE media ADD COLUMN n int CHECK (n > abs(-1))",
        ),
        ("5", "ALTER TABLE media ALTER COLUMN year SET NOT NULL"),
        (
            "5",
            "ALTER TABLE media ADD CONSTRAINT c CHECK (year > 0) NOT VALID;
             ALTER TABLE media VALIDATE CONSTRAINT c",
        ),
        ("5", "CREATE INDEX media_year_idx ON media (year)"),
        (
            "5",
            "CREATE UNIQUE INDEX media_year_idx ON ONLY media (year)",
        ),
        (
            "5",
            "CREATE INDEX CONCURRENTLY media_year_idx ON media (year)",
        ),
        (
            "5",
            "CREATE TABLE b (id int); CREATE INDEX IF NOT EXISTS b_idx ON b (id)",
        ),
        ("6", "UPDATE media SET year = 1"),
        ("6", "/* a /* b */ c */ delete FROM media"),
        ("6", "TRUNCATE media"),
        ("6", "WITH a AS (SELECT 1) UPDATE media SET year = 1"),
        ("6", "DO $$ BEGIN UPDATE media SET year = 1; END $$"),
        ("6", "-- allowed:\nUPDATE media SET year = 1"),
        (
            "6",
            "-- allowed: ten rows\nSELECT 1; UPDATE media SET year = 1",
        ),
        (
            "6",
            "-- allowed: ten rows\n-- and more\nUPDATE media SET year = 1",
        ),
        ("6", "SELECT ';''\n--', E'\\';'; UPDATE media SET year = 1"),
    ] {
        let wrong = file_wrong(&format!("SET LOCAL lock_timeout = '5s';\n{sql};\n"));
        assert_eq!(wrong.len(), 1, "{sql}: {wrong:?}");
        assert!(wrong[0].starts_with(point), "{sql}: {wrong:?}");
    }
    for sql in [
        "",
        "SELECT 1;",
        "SET lock_timeout = '5s';",
        "SET LOCAL lock_timeout = '10s';",
        "SELECT 1; SET LOCAL lock_timeout = '5s';",
        " -- no-transaction\nSELECT 1;",
    ] {
        assert!(file_wrong(sql).iter().any(|w| w.starts_with('3')), "{sql}");
    }
    let index = "CREATE INDEX CONCURRENTLY media_year_idx ON media (year);";
    for sql in [
        format!("-- no-transaction\n{index} {index}"),
        format!("-- no-transaction please\n{index}"),
        "-- no-transaction\nCREATE INDEX media_year_idx ON media (year);".into(),
        "-- no-transaction\nCREATE INDEX CONCURRENTLY IF NOT EXISTS a_idx ON media (year);".into(),
    ] {
        assert_eq!(file_wrong(&sql).len(), 1, "{sql}");
    }
}

#[test]
fn right_files_pass() {
    for sql in [
        "-- no-transaction\n-- For the title page.\nCREATE INDEX CONCURRENTLY media_year_idx\n    ON media (year) WHERE year > 0;\n",
        "-- Why.\nSET LOCAL lock_timeout = '5s';
         CREATE TABLE b (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, at timestamptz
             NOT NULL DEFAULT clock_timestamp(), n int CHECK (n > 0));
         CREATE INDEX b_n_idx ON b (n);
         ALTER TABLE b ADD CONSTRAINT b_n CHECK (n < 9);
         COMMENT ON TABLE b IS '[crawl] It''s; UPDATE me. Retention: none';
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $f$
             BEGIN DELETE FROM b; UPDATE b SET n = 1; RETURN NULL; END $f$;
         CREATE TRIGGER b_after_update AFTER UPDATE ON b FOR EACH STATEMENT EXECUTE FUNCTION f();
         INSERT INTO sources (id, name) VALUES (3, 'x') ON CONFLICT (id) DO UPDATE SET name = 'x';
         ALTER TABLE media ADD COLUMN a int, ADD COLUMN b text[] NOT NULL DEFAULT '{}',
             ADD COLUMN c timestamptz NOT NULL DEFAULT now(), ADD d numeric(5, 2) DEFAULT 1;
         ALTER TABLE media ADD CONSTRAINT media_a CHECK (a IN (1, 2)) NOT VALID,
             ADD CONSTRAINT media_a_nn NOT NULL a NOT VALID;
         ALTER TABLE media VALIDATE CONSTRAINT media_older;
         ALTER TABLE media ADD CONSTRAINT media_y_key UNIQUE USING INDEX media_y_key;
         ALTER TABLE media DROP COLUMN gone, ALTER COLUMN type SET DEFAULT 1;
         -- allowed: ten rows, written by hand
         DELETE FROM sources WHERE id = 3;",
    ] {
        assert_eq!(file_wrong(sql), [""; 0]);
    }
}

/// Rule 15: `counters` is written by `counters_fold()` alone, and once by the import.
#[test]
fn no_code_writes_the_counters() {
    fn writes(sql: &str) -> usize {
        let words: Vec<String> = sql
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
            .map(str::to_uppercase)
            .collect();
        let text = words.join(" ") + " ";
        [
            "INTO COUNTERS ",
            "UPDATE COUNTERS ",
            "DELETE FROM COUNTERS ",
        ]
        .iter()
        .map(|w| text.matches(w).count())
        .sum()
    }
    assert_eq!(writes("INSERT INTO\n  counters (metric)"), 1);
    assert_eq!(
        writes("update counters SET total = 1; DELETE FROM counters"),
        2
    );
    assert_eq!(
        writes("INSERT INTO counter_deltas (metric, n) SELECT total FROM counters"),
        0
    );
    let import = Path::new("src/db/import.rs");
    let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    let mut seen = 0;
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|x| x == "rs") {
                seen += 1;
                let source = std::fs::read_to_string(&path).unwrap();
                let allowed = usize::from(path.ends_with(import));
                assert_eq!(
                    writes(&source),
                    allowed,
                    "{} writes counters",
                    path.display()
                );
            }
        }
    }
    assert!(seen > 40);
}
