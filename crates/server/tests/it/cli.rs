//! The binary itself: CLI, serve lifecycle, and the network-bound commands.

use crate::common;

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::*;
use magnetar_core::query::SearchQuery;
use magnetar_core::store::Store;
use magnetar_server::db::run_lock::{Role, RunLock};
use sqlx::Executor;

use crate::common::fixtures::{age, dht_torrent, dht_torrent_from, listing};
use crate::db_enrich_anime::{Data, anime};
use crate::db_import::{empty_old, generate};
use crate::db_run_lock::{lock_holder, proxied};

const BIN: &str = env!("CARGO_BIN_EXE_magnetar-server");

#[test]
fn version_and_help() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("magnetar-server {}", magnetar_core::VERSION)
    );
    let out = Command::new(BIN).arg("--help").output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    for cmd in ["serve", "migrate", "import", "crawl-once", "selftest"] {
        assert!(help.contains(cmd), "{help}");
    }
}

#[test]
fn serve_requires_token() {
    let out = Command::new(BIN)
        .arg("serve")
        .env_remove("MAGNETAR_API_TOKEN")
        .env("DATABASE_URL", "postgres://nobody@127.0.0.1:1/none")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("MAGNETAR_API_TOKEN"));
}

/// `magnetar-ctl up` with a program whose `migrate` prints `why` and ends with `status`, for the first
/// `fails` times. Returns the exit code, what the user sees, and how often `migrate` ran.
#[cfg(target_os = "linux")]
fn ctl_up(status: i32, fails: u32, why: &str) -> (Option<i32>, String, usize) {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("magnetar-ctl-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let file = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let program = format!(
        "#!/bin/sh\n[ \"$1\" = migrate ] || exit 7\necho run >>'{runs}'\n\
         [ $(wc -l <'{runs}') -le {fails} ] || exit 0\necho '{why}' >&2\nexit {status}\n",
        runs = file("runs")
    );
    std::fs::write(file("server"), program).unwrap();
    std::fs::set_permissions(file("server"), PermissionsExt::from_mode(0o700)).unwrap();
    std::fs::write(
        file("env"),
        "DATABASE_URL=postgres://nobody@127.0.0.1:1/none\n",
    )
    .unwrap();
    std::fs::write(file("state/server.log"), "an older line\n").unwrap();
    let out = Command::new("sh")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/magnetar-ctl"
        ))
        .arg("up")
        .env("MAGNETAR_ENV_FILE", file("env"))
        .env("MAGNETAR_STATE_DIR", file("state"))
        .env("MAGNETAR_SERVER_BIN", file("server"))
        .env("MAGNETAR_BIND", format!("127.0.0.1:{}", free_port()))
        .output()
        .unwrap();
    let runs = std::fs::read_to_string(file("runs")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.code(), said, runs.lines().count())
}

/// Exit code 2 is a refusal, which waiting does not change; anything else may be a Postgres that starts.
#[cfg(target_os = "linux")]
#[test]
fn magnetar_ctl_repeats_a_failed_migrate_but_not_a_refused_one() {
    let refused = ctl_up(2, 99, "This database is of 2026.");
    assert_eq!(refused, (Some(2), "This database is of 2026.\n".into(), 1));
    // The third `migrate` succeeds. The program then refuses to serve, which ends the test.
    let (code, said, runs) = ctl_up(1, 2, "no connection");
    assert_eq!((code, runs), (Some(1), 3), "{said}");
    assert!(said.contains("server exited"), "{said}");
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The binary with none of the `MAGNETAR_*` settings of the caller.
fn magnetar(command: &str, database: &str) -> Command {
    let mut c = Command::new(BIN);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("MAGNETAR_") {
            c.env_remove(name);
        }
    }
    c.arg(command).env("DATABASE_URL", database);
    c
}

/// A `serve` that reaches nothing outside this machine, with its files in a directory of its own.
/// The directory is removed and the process killed when this is dropped.
struct Served {
    child: std::process::Child,
    base: String,
    dir: std::path::PathBuf,
}

impl Served {
    fn command(database: &str, port: u16, dir: &std::path::Path) -> Command {
        let mut c = magnetar("serve", database);
        c.env("MAGNETAR_API_TOKEN", TOKEN)
            .env("MAGNETAR_BIND", format!("127.0.0.1:{port}"))
            // No relay, dataset, tracker, DHT node or address database is asked.
            .env("MAGNETAR_NOSTR_CRAWL", "false")
            .env("MAGNETAR_IMDB", "false")
            .env("MAGNETAR_ANIME_DB", "false")
            .env("MAGNETAR_GEOIP", "off")
            .env("MAGNETAR_LIVENESS_DHT", "false")
            .env("MAGNETAR_LIVENESS_FALLBACK_TRACKERS", "false")
            .env("MAGNETAR_DHT_PROBE", "off")
            .env("MAGNETAR_DOWNLOADS", "false")
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        c
    }

    /// Start it and wait until `/health` answers.
    async fn start(database: &str) -> Self {
        let port = free_port();
        let dir = std::env::temp_dir().join(format!("magnetar-serve-{port}"));
        std::fs::create_dir_all(&dir).unwrap();
        // A file, not a pipe: nobody reads it while the server runs, and a full pipe stops it.
        let log = std::fs::File::create(dir.join("stderr")).unwrap();
        let mut command = Self::command(database, port, &dir);
        let child = command.stderr(log).spawn().unwrap();
        let mut s = Self {
            child,
            base: format!("http://127.0.0.1:{port}"),
            dir,
        };
        let http = magnetar_core::http::client(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(r) = http.get(format!("{}/health", s.base)).send().await
                && r.status().is_success()
            {
                return s;
            }
            let ended = s.child.try_wait().unwrap();
            if ended.is_some() || Instant::now() >= deadline {
                panic!("server never became healthy ({ended:?}): {}", s.said());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// What it wrote to stderr so far.
    fn said(&self) -> String {
        std::fs::read_to_string(self.dir.join("stderr")).unwrap_or_default()
    }

    /// SIGTERM, and the exit status.
    async fn stop(mut self) -> std::process::ExitStatus {
        let killed = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(killed.success());
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s;
            }
            assert!(
                Instant::now() < deadline,
                "serve did not exit after SIGTERM"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `serve` on an empty database: it makes the schema, /health answers, auth is enforced, a search
/// and the status answer, and SIGTERM exits cleanly. `migrate` afterwards has nothing to do.
#[tokio::test]
async fn serve_starts_on_an_empty_database_and_stops() {
    let Some(db) = bare_db().await else { return };
    let url = db.scoped_url();
    let served = Served::start(&url).await;
    let http = magnetar_core::http::client(Duration::from_secs(5)).unwrap();
    let get = |path: &str| http.get(format!("{}{path}", served.base));
    let r = get("/api/v1/stats").send().await.unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::UNAUTHORIZED);
    let r = get("/api/v1/stats")
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    let stats: magnetar_core::api::StatsResponse = r.json().await.unwrap();
    assert_eq!((stats.store.torrents, stats.store.events), (0, 0));
    assert!(stats.liveness.is_some_and(|l| l.enabled));
    let r = get("/api/v1/search")
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let page: magnetar_core::query::SearchPage = r.json().await.unwrap();
    assert_eq!(page.total, 0);
    for path in [
        "/api/v1/stats/health",
        "/api/v1/relays",
        "/api/v1/settings/trust",
    ] {
        let r = get(path).bearer_auth(TOKEN).send().await.unwrap();
        assert!(r.status().is_success(), "{path}: {}", r.status());
    }
    // The loops are alive: none ended or panicked at its first round.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let health: serde_json::Value = get("/health").send().await.unwrap().json().await.unwrap();
    assert_eq!(health["status"], "ok", "{health}");

    let status = served.stop().await;
    assert!(status.success(), "exit status {status:?}");
    let out = magnetar("migrate", &url).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "migrations applied"
    );
}

/// Rule 27a: one server or import on a database. The second one says who is there and stops; the
/// first one goes on, and gives the lock back when it ends.
#[tokio::test]
async fn a_second_serve_on_the_same_database_stops_with_a_message() {
    let Some(db) = bare_db().await else { return };
    let url = db.scoped_url();
    let first = Served::start(&url).await;
    let second = |dir: &std::path::Path| {
        Served::command(&url, free_port(), dir)
            .env("RUST_LOG", "off")
            .output()
            .unwrap()
    };
    let out = second(&first.dir.join("second"));
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.contains("\"magnetar serve\" is running on this database"),
        "{said}"
    );
    assert!(said.contains("stop that one first"), "{said}");
    let http = magnetar_core::http::client(Duration::from_secs(5)).unwrap();
    let r = http.get(format!("{}/health", first.base)).send().await;
    assert!(r.unwrap().status().is_success(), "the first one goes on");

    assert!(first.stop().await.success());
    let again = Served::start(&url).await;
    assert!(again.stop().await.success());
}

/// The connection of the lock stands still while Postgres keeps its session, as in a stall of the
/// disk or the network: that session is the server's own, not another program. It goes on.
#[tokio::test]
async fn serve_survives_a_stall_of_its_lock_connection() {
    let Some(db) = bare_db().await else { return };
    let stalled = Arc::new(AtomicUsize::new(0));
    let mut served = Served::start(&proxied(&db, stalled.clone()).await).await;
    let old = lock_holder(&db).await.expect("the lock is held");
    // The first connection of `serve` is that of the lock.
    stalled.store(1, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(90);
    while lock_holder(&db).await.is_none_or(|pid| pid == old) {
        let ended = served.child.try_wait().unwrap();
        assert!(ended.is_none(), "it stopped: {}", served.said());
        assert!(Instant::now() < deadline, "the lock was not taken again");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let http = magnetar_core::http::client(Duration::from_secs(5)).unwrap();
    let r = http.get(format!("{}/health", served.base)).send().await;
    assert!(r.unwrap().status().is_success());
    assert!(served.stop().await.success());
}

/// Rule 27a, both ways: no import into the database of a running `serve`, and no `serve` while one
/// runs. The refused one names the other and has written nothing.
#[tokio::test]
async fn serve_and_import_keep_each_other_out() {
    let Some(old) = empty_old().await else { return };
    let new = bare_db().await.unwrap();
    let url = new.scoped_url();
    let served = Served::start(&url).await;
    let import = || {
        magnetar("import", &url)
            .args(["--from", &old.scoped_url(), "--pause-ms", "0"])
            .env("XDG_STATE_HOME", served.dir.join("import"))
            .env("RUST_LOG", "off")
            .output()
            .unwrap()
    };
    let out = import();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{said}");
    assert!(said.contains("import refused"), "{said}");
    assert!(
        said.contains("\"magnetar serve\" is running on this database"),
        "{said}"
    );
    let begun: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE name LIKE 'import%'")
        .fetch_one(new.pool())
        .await
        .unwrap();
    assert_eq!(begun, 0);

    let empty = bare_db().await.unwrap();
    let lock = RunLock::take(&empty.scoped_url(), Role::Import)
        .await
        .unwrap();
    let out = Served::command(&empty.scoped_url(), free_port(), &served.dir.join("second"))
        .env("RUST_LOG", "off")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.contains("\"magnetar import\" is running on this database"),
        "{said}"
    );
    let tables: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pg_tables WHERE schemaname = current_schema()")
            .fetch_one(empty.pool())
            .await
            .unwrap();
    assert_eq!(tables, 0, "it made the schema without the lock");
    drop(lock);
    assert!(served.stop().await.success());
}

/// An import killed half way: one torrent that a server or a command stores then would make it
/// impossible to finish, so nothing that writes starts before it is complete. `migrate` does, because a
/// newer program may have to go on with it.
#[tokio::test]
async fn nothing_writes_on_an_unfinished_import() {
    let Some(old) = empty_old().await else { return };
    generate(old.pool(), 6000).await;
    let new = test_db().await.unwrap();
    let url = new.scoped_url();
    let dir = std::env::temp_dir().join(format!("magnetar-half-{}", free_port()));
    let import = |pause: &str| {
        let mut c = magnetar("import", &url);
        c.args(["--from", &old.scoped_url(), "--pause-ms", pause])
            .env("XDG_STATE_HOME", &dir)
            .env("RUST_LOG", "off")
            .stdout(Stdio::null());
        c
    };
    let stored = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM torrents")
            .fetch_one(new.pool())
            .await
            .unwrap()
    };
    let mut child = import("500").stderr(Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while lock_holder(&new).await.is_none() {
        assert!(Instant::now() < deadline, "it never began");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // While it runs, a command is told who is there. Later it may work: code 1.
    let (code, _, said) = report(&mut magnetar("attrs", &url));
    assert_eq!(code, Some(1), "{said}");
    assert!(
        said.contains("\"magnetar import\" is running on this database"),
        "{said}"
    );

    while stored().await == 0 {
        assert!(Instant::now() < deadline, "no torrent came");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    child.kill().unwrap();
    child.wait().unwrap();
    // Postgres frees the lock of the killed one a moment later.
    while lock_holder(&new).await.is_some() {
        assert!(Instant::now() < deadline, "the lock");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let half = stored().await;
    assert!((1..6000).contains(&half), "{half}");
    let mut commands = vec![Served::command(&url, free_port(), &dir)];
    for (command, more) in [
        ("attrs", None),
        ("enrich", None),
        ("forget-worker", Some("eee")),
        ("recheck-worker", Some("eee")),
    ] {
        let mut c = magnetar(command, &url);
        c.args(more).env("MAGNETAR_IMDB", "false");
        commands.push(c);
    }
    for mut command in commands {
        let mut child = command
            .env("RUST_LOG", "off")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A `serve` that starts would not end.
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("{command:?} runs");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{command:?}: {said}");
        assert!(
            said.starts_with("An import into this database is not finished"),
            "{command:?}: {said}"
        );
    }
    let out = magnetar("migrate", &url).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stored().await, half);

    let out = import("0").output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert_eq!(stored().await, 6000);
    assert!(Served::start(&url).await.stop().await.success());
    let _ = std::fs::remove_dir_all(dir);
}

/// Another program takes the lock while the connection of `serve` is lost: `serve` stops by itself,
/// names it, and does not end as if it had been asked to.
#[tokio::test]
async fn serve_stops_when_another_program_has_its_lock() {
    let Some(db) = bare_db().await else { return };
    let url = db.scoped_url();
    let mut served = Served::start(&url).await;
    let pid = lock_holder(&db).await.expect("the lock is held");
    let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(pid)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(ended);
    let _other = RunLock::take(&url, Role::Import).await.unwrap();
    // It looks every 10 s, and has 25 s for the stop.
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = served.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "it goes on without the lock");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let said = served.said();
    assert_eq!(status.code(), Some(1), "{said}");
    assert!(said.contains("the lock of this server was lost"), "{said}");
    assert!(said.contains("\"magnetar import\""), "{said}");
}

/// A database of Magnetar 2026 is refused by every command that opens it: the message alone on
/// stderr, exit code 2, nothing changed.
#[tokio::test]
async fn a_database_of_2026_stops_the_program_with_code_2() {
    let Some(db) = bare_db().await else { return };
    db.pool()
        .execute(
            "CREATE TABLE _sqlx_migrations (version bigint PRIMARY KEY, description text NOT NULL,
                 installed_on timestamptz NOT NULL DEFAULT now(), success boolean NOT NULL,
                 checksum bytea NOT NULL, execution_time bigint NOT NULL);
             INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (20261025000000, 'init', true, '', 0);
             CREATE TABLE torrents (infohash text PRIMARY KEY);
             INSERT INTO torrents VALUES ('kept')",
        )
        .await
        .unwrap();
    let url = db.scoped_url();
    let dir = std::env::temp_dir().join(format!("magnetar-refused-{}", free_port()));
    let message = "This database was made by Magnetar 2026 and cannot be upgraded. Nothing was \
                   changed. Create a new empty database, then copy the torrents with \
                   \"magnetar-server import --from <old url>\". See docs/SCHEMA.md.";
    let mut serve = Served::command(&url, free_port(), &dir);
    let mut migrate = magnetar("migrate", &url);
    for command in [&mut serve, &mut migrate] {
        let out = command.env("RUST_LOG", "off").output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), message);
    }
    let kept: Vec<String> = sqlx::query_scalar("SELECT infohash FROM torrents")
        .fetch_all(db.pool())
        .await
        .unwrap();
    assert_eq!(kept, ["kept"]);
    let _ = std::fs::remove_dir_all(dir);
}

/// A command that prints a report: its exit code, the JSON on stdout (null when there is none) and
/// stderr.
fn report(command: &mut Command) -> (Option<i32>, serde_json::Value, String) {
    let out = command.env("RUST_LOG", "off").output().unwrap();
    let json = serde_json::from_slice(&out.stdout).unwrap_or_default();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.code(), json, err)
}

/// The commands that work on the store, each as its own process on one database: `attrs`,
/// `recheck-worker`, `forget-worker`, `enrich` and `enrich-anime` print a JSON report, and the store shows what they did. Nothing leaves this machine: the anime
/// datasets are files, and `enrich` runs without IMDb and without a TMDB token.
#[tokio::test]
async fn the_commands_work_on_the_store_and_print_json() {
    use magnetar_server::db::liveness::{Checker, claim, record};
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let url = db.scoped_url();
    let num =
        async |sql: &'static str| -> i64 { sqlx::query_scalar(sql).fetch_one(pool).await.unwrap() };
    const FILE: &[(&str, u64)] = &[("film.mkv", 1_500_000_000)];
    // A torrent only the worker w1 brought, one the server found, and a listed one whose dict
    // came from w1.
    dht_torrent_from(
        pool,
        Some("w1"),
        1,
        "Some.Film.2020.1080p.BluRay.x264-GRP",
        FILE,
    )
    .await;
    dht_torrent(pool, 2, "Other.Film.2019.720p.WEB.x264-GRP", FILE).await;
    listing(
        pool,
        torrent(3, 1, NOW, 3, "Listed.Film.2018.2160p.WEB.x265-GRP"),
    )
    .await;
    dht_torrent_from(
        pool,
        Some("w1"),
        3,
        "Listed.Film.2018.2160p.WEB.x265-GRP",
        FILE,
    )
    .await;

    // attrs: the first run parses what an older parser left, a second one has nothing to do, and
    // --force reads every torrent again.
    pool.execute("UPDATE torrents SET attrs = '{}'")
        .await
        .unwrap();
    let (code, json, err) = report(&mut magnetar("attrs", &url));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(json, serde_json::json!({"scanned": 3, "written": 3}));
    assert_eq!(
        num("SELECT count(*) FROM torrents WHERE attrs ->> 'resolution' IS NOT NULL").await,
        3
    );
    let (_, json, _) = report(&mut magnetar("attrs", &url));
    assert_eq!(json, serde_json::json!({"scanned": 0, "written": 0}));
    let (_, json, _) = report(magnetar("attrs", &url).arg("--force"));
    assert_eq!(json, serde_json::json!({"scanned": 3, "written": 0}));

    // recheck-worker: what w1 counted is due again, what the server counted is not.
    pool.execute("UPDATE liveness SET due_at = now() - interval '1 second'")
        .await
        .unwrap();
    let ttl = Duration::from_secs(600);
    for (name, n) in [("w1", 1), ("w2", 2)] {
        let who = Checker { name, dht: true };
        let due = claim(pool, who, 1, ttl).await.unwrap();
        assert_eq!(due.len(), 1);
        let answer = magnetar_core::model::Liveness {
            infohash: due[0].infohash.to_string(),
            seeders: Some(n),
            leechers: Some(0),
            completed: None,
            dht_peers_est: None,
            source: magnetar_core::model::LivenessSource::Udp,
            trackers_ok: 1,
            trackers_failed: 0,
            checked_at: NOW,
            expires_at: NOW,
        };
        assert_eq!(record(pool, who, &[answer]).await.unwrap().accepted, 1);
    }
    let due = "SELECT count(*) FROM liveness WHERE checked_by IS NOT NULL AND due_at <= now()";
    assert_eq!(num(due).await, 0);
    let (code, json, err) = report(magnetar("recheck-worker", &url).arg("w1"));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(json, serde_json::json!({"torrents": 1}));
    assert_eq!(num(due).await, 1);

    // forget-worker: its dicts go, the listed torrent stays without one.
    let (code, json, err) = report(magnetar("forget-worker", &url).arg("w1"));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        json,
        serde_json::json!({"dicts": 2, "kept": 1, "probes": 0})
    );
    assert_eq!(num("SELECT count(*) FROM torrents").await, 2);
    assert_eq!(
        num("SELECT count(*) FROM torrents WHERE fetched_at IS NOT NULL").await,
        1
    );
    assert_eq!(
        num("SELECT count(*) FROM torrents WHERE supplied_by = 'w1'").await,
        0
    );

    // enrich without IMDb: no import, the video torrent is looked at (strong ids only), and the
    // report counts both torrents.
    let (code, json, err) = report(magnetar("enrich", &url).env("MAGNETAR_IMDB", "false"));
    assert_eq!(code, Some(0), "{err}");
    assert!(json["import"].is_null(), "{json}");
    assert_eq!(
        (&json["enrich"]["checked"], &json["enrich"]["unmatched"]),
        (&serde_json::json!(1), &serde_json::json!(1)),
        "{json}"
    );
    let counted: i64 = json["coverage"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["torrents"].as_i64().unwrap())
        .sum();
    assert_eq!(counted, 2, "{json}");

    // enrich-anime: both datasets from files, then the anime torrent is matched.
    let data = Data::new();
    let file = |name: &str| data.dir.join(name).to_string_lossy().into_owned();
    let t = anime(4, "[SubsPlease] Golden Kamuy - 38 (1080p) [F1434F11].mkv");
    let id = listing(pool, t).await.torrent_id;
    // The matchers stay behind the newest torrents.
    age(pool).await;
    let (code, json, err) = report(
        magnetar("enrich-anime", &url)
            .env("MAGNETAR_ANIME_AOD_URL", file("aod.jsonl"))
            .env("MAGNETAR_ANIME_FRIBB_URL", file("fribb.json")),
    );
    assert_eq!(code, Some(0), "{err}");
    let outcomes: Vec<&str> = json["refresh"]["datasets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["imported", "imported"], "{json}");
    assert!(json["index_entries"].as_u64().unwrap() > 0, "{json}");
    let linked: i64 =
        sqlx::query_scalar("SELECT count(*) FROM torrent_media WHERE torrent_id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(linked, 1, "{json}");
}

/// Both commands for a leaked worker token say in their help what must be done first.
#[test]
fn the_worker_commands_say_to_remove_the_token_first() {
    for command in ["forget-worker", "recheck-worker"] {
        let out = Command::new(BIN)
            .args([command, "--help"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let help = String::from_utf8_lossy(&out.stdout).replace('\n', " ");
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            help.contains("First remove its token from MAGNETAR_WORKER_TOKENS, then restart the server, then run this"),
            "{command}: {help}"
        );
    }
}

/// TMDB answers must go after 6 months (TMDB terms), also on a server whose token was removed:
/// the purge of the rows does not wait for a token.
#[tokio::test]
async fn serve_without_a_tmdb_token_purges_old_answers() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let media: i64 = sqlx::query_scalar(
        "INSERT INTO media (kind, title) VALUES ('movie', 'Kept title') RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_extra (media_id, source, lang, fetched_at, doc)
         VALUES ($1, 'tmdb_details', 'en-US', now() - interval '181 days', '{}'),
                ($1, 'tmdb_details', 'fr-FR', now() - interval '170 days', '{}'),
                ($1, 'other', '', now() - interval '400 days', '{}')",
    )
    .bind(media)
    .execute(pool)
    .await
    .unwrap();
    let left = || async {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT source, lang FROM media_extra ORDER BY 1, 2")
                .fetch_all(pool)
                .await
                .unwrap();
        rows
    };
    let served = Served::start(&db.scoped_url()).await;
    let deadline = Instant::now() + Duration::from_secs(20);
    while left().await.len() == 3 {
        assert!(Instant::now() < deadline, "the old answer was never purged");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let want = [("other", ""), ("tmdb_details", "fr-FR")].map(|(s, l)| (s.into(), l.into()));
    assert_eq!(left().await, want);
    assert!(served.stop().await.success());
}

/// Real relays. Run with `--ignored` after merge (needs core::crawler + nip35 + ingest).
#[tokio::test]
#[ignore = "network"]
async fn crawl_once_end_to_end() {
    let Some(db) = bare_db().await else { return };
    let out = magnetar("crawl-once", &db.scoped_url())
        .args(["--seconds", "60"])
        .env(
            "MAGNETAR_SEED_RELAYS",
            "wss://nos.lol,wss://relay.primal.net",
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: magnetar_core::crawler::CrawlReport = serde_json::from_slice(&out.stdout).unwrap();
    eprintln!("{report:?}");
    assert!(report.inserted > 0);
    let st = db.store.stats().await.unwrap();
    assert!(st.torrents > 0 && st.relays > 0);
    let page = TestIndex::of(&db.store)
        .await
        .search(
            &SearchQuery {
                min_trust: Some(0),
                ..Default::default()
            },
            magnetar_core::now(),
        )
        .await
        .unwrap();
    assert!(page.total > 0);
}

/// DB + DNS + TLS NIP-11 + UDP tracker against the real network.
#[tokio::test]
#[ignore = "network"]
async fn selftest_against_network() {
    let Some(db) = bare_db().await else { return };
    let out = magnetar("selftest", &db.scoped_url()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    eprintln!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success());
    assert!(stdout.contains("selftest passed"));
}
