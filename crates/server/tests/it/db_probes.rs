//! `magnetar_server::db::probes` (`common::test_db`): reports, corrections, the queue
//! with its leases, and the job `probe.fill`. The clock is that of Postgres, so tests move the rows.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::common::fixtures::*;
use crate::common::*;

use magnetar_core::api::ProbeCorrectionRequest;
use magnetar_core::hash::InfoHash;
use magnetar_core::model::{ProbeFile, TorrentFile};
use magnetar_core::probe::PROBE_VERSION;
use magnetar_server::db::jobs::{self, Ended, Jobs, Walk};
use magnetar_server::db::probes::queue::{
    Answer, BACKOFF_SECS, Fill, Filler, JOB, Leased, MAX_ATTEMPTS, Recorded, held, lease,
    moderated, release, stats,
};
use magnetar_server::db::probes::{Finished, Refused, Upload, corrections, finish, probe_for};
use magnetar_server::db::torrents::forget_dicts;
use magnetar_server::fleet::proto::ProbeReport;
use magnetar_server::probe_fix::FixError;
use serde_json::{Value as J, json};
use sqlx::types::chrono::{DateTime, Utc};
use sqlx::{AssertSqlSafe, FromRow, PgPool};
use tokio::sync::watch;

const TTL: Duration = Duration::from_secs(900);
pub(crate) const SIZE: u64 = 1_000_000;
pub(crate) const FILE: &[(&str, u64)] = &[("film.mkv", SIZE)];
const V: i16 = PROBE_VERSION as i16;

async fn sql(pool: &PgPool, sql: impl Into<String>) {
    sqlx::query(AssertSqlSafe(sql.into()))
        .execute(pool)
        .await
        .unwrap();
}

async fn num(pool: &PgPool, sql: impl std::fmt::Display) -> i64 {
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT ({sql})::int8")))
        .fetch_one(pool)
        .await
        .unwrap()
}

pub(crate) fn upload(n: u64, files: &[(&str, u64)], r: ProbeReport) -> Upload {
    Upload::new("eee", &fetched(n, "Film", files), r).unwrap()
}

/// A good probe of [`FILE`].
pub(crate) fn good(n: u64) -> Upload {
    upload(n, FILE, report(vec![mkv_file(0, SIZE)]))
}

/// Store one probe: was it taken?
pub(crate) async fn store(pool: &PgPool, u: Upload) -> bool {
    let f = finish(pool, "eee", &[u], &[]).await.unwrap();
    assert_eq!(f.stored + f.rejected, 1);
    f.stored == 1
}

async fn tags(pool: &PgPool, id: i64) -> HashSet<String> {
    let t: Vec<String> = sqlx::query_scalar("SELECT tags FROM probes WHERE torrent_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    t.into_iter().collect()
}

#[derive(Clone, Debug, PartialEq, FromRow)]
struct Row {
    rank: i64,
    state: i16,
    attempts: i16,
    worker: Option<String>,
    last_outcome: Option<String>,
    due_at: Option<DateTime<Utc>>,
}

async fn row(pool: &PgPool, id: i64) -> Option<Row> {
    sqlx::query_as("SELECT * FROM probe_queue WHERE torrent_id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// `n` torrents with a dict by SQL, infohashes `ih(1)` to `ih(n)`, ids in the same order, never
/// checked.
async fn many(pool: &PgPool, n: u64) {
    dicts(pool, 1, n).await;
    sql(
        pool,
        "INSERT INTO liveness (torrent_id, lane, dht_only, due_at)
         SELECT id, 1, false, first_seen_at FROM torrents",
    )
    .await;
}

async fn dicts(pool: &PgPool, from: u64, to: u64) {
    sql(
        pool,
        format!(
            "INSERT INTO torrents (first_seen_at, fetched_at, total_size, file_count, metadata_size,
                                   category, discovered_via, title, first_source, infohash, attrs)
             SELECT now() - interval '400 days', now(), 1, 1, 1, 'video', 'sample', 'torrent ' || i, 1,
                    decode(lpad(to_hex(i), 40, '0'), 'hex'), '{{}}'
             FROM generate_series({from}, {to}) i ORDER BY i"
        ),
    )
    .await;
}

/// Put every torrent in the queue, the first one with the best rank.
async fn queue_all(pool: &PgPool) {
    sql(
        pool,
        "INSERT INTO probe_queue (torrent_id, rank) SELECT id, 1000000 - id FROM torrents",
    )
    .await;
}

async fn take(pool: &PgPool, worker: &str, max: usize) -> Leased {
    lease(pool, worker, max, TTL).await.unwrap()
}

fn runner(pool: &PgPool) -> Jobs {
    Jobs::new(pool.clone(), watch::channel(false).1)
}

/// Run a pass, even when one was just done.
async fn fill(pool: &PgPool, keep: i64, chunk: i64) -> Fill {
    let jobs = runner(pool);
    jobs.restart(JOB).await.unwrap();
    let mut f = Fill::sized(keep, chunk);
    assert_eq!(jobs.run(&mut f).await.unwrap(), Ended::Finished);
    f
}

// ---------------------------------------------------------------------------------------------
// Reports
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn probes_are_stored_and_shown_on_the_page_that_is_open() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let files = [("a.mkv", SIZE), ("b.mkv", 2 * SIZE)];
    let id = dht_torrent(pool, 1, "Film", &files).await;
    assert!(probe_for(pool, hash(1), &[]).await.unwrap().is_none());
    let r = report(vec![mkv_file(0, SIZE), mkv_file(1, 2 * SIZE)]);
    assert!(store(pool, upload(1, &files, r)).await);

    let file = |p: &str, s| TorrentFile {
        path: p.into(),
        size: Some(s),
    };
    let dict = [file("a.mkv", SIZE), file("b.mkv", 2 * SIZE)];
    let p = probe_for(pool, hash(1), &dict).await.unwrap().unwrap();
    assert_eq!((p.version, p.status.as_str()), (PROBE_VERSION, "ok"));
    assert!(p.verified && p.probed_at > NOW);
    assert_eq!(p.files[1].path, "b.mkv");
    assert_eq!(p.files[1].description, "Matroska video");
    // A listing that names them in another order, and one that leaves a file out.
    let listing = [file("b.mkv", 2 * SIZE), file("a.mkv", SIZE)];
    let p = probe_for(pool, hash(1), &listing).await.unwrap().unwrap();
    let at: Vec<_> = p.files.iter().map(|f| (f.dht_index, f.index)).collect();
    assert_eq!(at, [(0, 1), (1, 0)]);
    let p = probe_for(pool, hash(1), &listing[..1])
        .await
        .unwrap()
        .unwrap();
    assert_eq!((p.files.len(), p.files[0].dht_index), (1, 1));

    let t = tags(pool, id).await;
    assert!(
        t.contains("r:2160p") && t.contains("h:dolby_vision"),
        "{t:?}"
    );
    assert_eq!(
        num(
            pool,
            "SELECT count(*) FROM probes WHERE supplied_by = 'eee' AND files_probed = 2
                   AND files_verified = 2 AND bytes_in = 262144"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_probe_needs_a_dict_and_an_unblocked_torrent() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    dht_torrent(pool, 1, "Film", FILE).await;
    listing(pool, torrent(2, 1, NOW, 2, "listed only")).await;
    dht_torrent(pool, 3, "Film", FILE).await;
    // As the content screen does it: the block list first, the dict goes in the same transaction.
    sql(
        pool,
        format!(
            "INSERT INTO blocked_infohashes (infohash, rule_version, origin)
             VALUES ('\\x{}', 1, 'dht')",
            ih(3)
        ),
    )
    .await;
    // Nobody knows 4. Twice the same torrent counts once.
    let all = [good(1), good(1), good(2), good(3), good(4)];
    let f = finish(pool, "eee", &all, &[]).await.unwrap();
    assert_eq!((f.stored, f.rejected), (1, 4));
    assert_eq!(num(pool, "SELECT count(*) FROM probes").await, 1);
}

#[tokio::test]
async fn a_weaker_probe_does_not_replace_a_stronger_one() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = dht_torrent(pool, 1, "Film", FILE).await;
    let with = |v, verified| {
        let f = ProbeFile {
            verified,
            ..mkv_file(0, SIZE)
        };
        upload(
            1,
            FILE,
            ProbeReport {
                v,
                ..report(vec![f])
            },
        )
    };
    let version = || {
        num(
            pool,
            "SELECT probe_version * 10 + files_verified FROM probes",
        )
    };
    assert!(store(pool, with(PROBE_VERSION - 1, true)).await);
    // A newer version wins with less, an older one never does.
    assert!(store(pool, with(PROBE_VERSION, false)).await);
    assert!(!store(pool, with(PROBE_VERSION - 1, true)).await);
    assert_eq!(version().await, i64::from(V) * 10);
    assert!(store(pool, with(PROBE_VERSION, true)).await);
    assert!(!store(pool, with(PROBE_VERSION, false)).await);
    assert_eq!(version().await, i64::from(V) * 10 + 1);
    assert!(tags(pool, id).await.contains("r:2160p"));
}

/// PROBE-3: one entry that does not fit cost the whole report.
#[tokio::test]
async fn a_bad_entry_costs_only_itself() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let files = [("a.mkv", SIZE), ("b.mkv", SIZE), ("c.mkv", SIZE)];
    let id = dht_torrent(pool, 1, "Film", &files).await;
    let odd = ProbeFile {
        label: "video.trust_me".into(),
        ..mkv_file(2, SIZE)
    };
    let sent = vec![
        mkv_file(0, SIZE),
        mkv_file(1, SIZE + 1),
        mkv_file(9, SIZE),
        odd,
        mkv_file(0, SIZE),
    ];
    assert!(store(pool, upload(1, &files, report(sent))).await);
    assert_eq!(
        num(
            pool,
            "SELECT count(*) FROM probes WHERE status = 'partial' AND files_probed = 1
                   AND files->0->>'i' = '0'"
        )
        .await,
        1
    );
    assert!(tags(pool, id).await.contains("r:2160p"));
}

/// PROBE-3 as it was found: the stored list is cut at 5000 files, and the report was checked against
/// it. The largest file of a longer torrent is probed like any other.
#[tokio::test]
async fn a_file_beyond_the_stored_list_is_probed() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let names: Vec<String> = (0..5001).map(|i| format!("{i:04}.txt")).collect();
    let mut files: Vec<(&str, u64)> = names.iter().map(|n| (n.as_str(), 10)).collect();
    files[5000] = ("film.mkv", SIZE);
    let id = dht_torrent(pool, 1, "Film", &files).await;
    let u = upload(1, &files, report(vec![mkv_file(5000, SIZE)]));
    assert!(store(pool, u).await);
    assert!(tags(pool, id).await.contains("r:2160p"));
    // The page has no line for it.
    let shown = [TorrentFile {
        path: "0000.txt".into(),
        size: Some(10),
    }];
    let p = probe_for(pool, hash(1), &shown).await.unwrap().unwrap();
    assert_eq!((p.status.as_str(), p.files.len()), ("ok", 0));
}

#[test]
fn a_report_without_a_good_entry_is_refused_for_good() {
    let new = |r| Upload::new("eee", &fetched(1, "Film", FILE), r).unwrap_err();
    let wrong_size = report(vec![mkv_file(0, SIZE + 1)]);
    assert_eq!(new(wrong_size.clone()), Refused("size"));
    assert_eq!(
        Refused("size").answer(),
        Answer::Close("probe_refused:size".into())
    );
    assert_eq!(new(report(vec![])), Refused("file_count"));
    // Refused as a whole, before the entries are looked at one by one.
    let many = (0..17).map(|_| mkv_file(0, SIZE)).collect();
    assert_eq!(new(report(many)), Refused("file_count"));
    // As it comes from a worker: never decoded above the size that could be stored.
    let read = |json: String| {
        let json = serde_json::value::RawValue::from_string(json).unwrap();
        Upload::read("eee", &fetched(1, "Film", FILE), &json).map(|_| ())
    };
    let whole = report(vec![mkv_file(0, SIZE)]);
    assert_eq!(read(serde_json::to_string(&whole).unwrap()), Ok(()));
    let empty_entries = format!(r#"{{"files":[{}{{}}]}}"#, "{},".repeat(30_000));
    assert_eq!(read(empty_entries), Err(Refused("too_large")));
    assert_eq!(read(r#"{"v":"1"}"#.into()), Err(Refused("unreadable")));
    // A worker that is newer than the server: worth another try.
    let newer = ProbeReport {
        v: PROBE_VERSION + 1,
        ..report(vec![mkv_file(0, SIZE)])
    };
    assert_eq!(new(newer), Refused("version"));
    assert_eq!(
        Refused("version").answer(),
        Answer::Retry("probe_refused:version".into())
    );
}

/// D110: a row that the database refuses does not cost the others.
#[tokio::test]
async fn one_refused_row_does_not_cost_the_batch() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    for n in 1..=3 {
        dht_torrent(pool, n, "Film", FILE).await;
    }
    sql(pool, "ALTER TABLE probes ADD CHECK (bytes_in <> 7)").await;
    let bad = ProbeReport {
        bytes_in: 7,
        ..report(vec![mkv_file(0, SIZE)])
    };
    let all = [good(1), upload(2, FILE, bad), good(3)];
    let f = finish(pool, "eee", &all, &[]).await.unwrap();
    assert_eq!((f.stored, f.rejected), (2, 1));
}

// ---------------------------------------------------------------------------------------------
// Corrections
// ---------------------------------------------------------------------------------------------

pub(crate) fn movie(v: u16, subs: J) -> ProbeReport {
    let f = ProbeFile {
        video: Some(
            serde_json::from_value(json!({"container": "matroska",
                "video": [{"codec": "hevc", "width": 3840, "height": 2160}],
                "audio": [{"codec": "ac3", "channels": 2, "lang": "eng"}],
                "subs": subs}))
            .unwrap(),
        ),
        ..mkv_file(0, SIZE)
    };
    ProbeReport {
        v,
        ..report(vec![f])
    }
}

pub(crate) fn corr(items: J) -> ProbeCorrectionRequest {
    serde_json::from_value(json!({"device": "android", "items": items})).unwrap()
}

/// The first subtitle is Dutch, not English.
pub(crate) fn dutch() -> ProbeCorrectionRequest {
    corr(json!([{"file": 0, "track": "sub", "pos": 0, "set": ["lang"], "lang": "dut"}]))
}

pub(crate) fn english() -> Upload {
    let r = movie(PROBE_VERSION, json!([{"codec": "subrip", "lang": "eng"}]));
    upload(1, FILE, r)
}

pub(crate) fn page() -> Vec<TorrentFile> {
    vec![TorrentFile {
        path: "film.mkv".into(),
        size: Some(SIZE),
    }]
}

#[tokio::test]
async fn corrections_are_written_shown_edited_and_removed() {
    let Some(db) = test_db().await else { return };
    let pools = db.pools().await;
    let pool = &pools.user;
    let id = dht_torrent(pool, 1, "Film", FILE).await;
    let not_found = |r: Result<(), FixError>, what: &str| match r {
        Err(FixError::NotFound(m)) => assert_eq!(m, what),
        r => panic!("{r:?}"),
    };
    let r = corrections::correct(pool, hash(1), &dutch()).await;
    not_found(r, "no probe for this torrent");
    let r = corrections::correct(pool, hash(9), &dutch()).await;
    not_found(r, "unknown infohash");

    assert!(store(pool, english()).await);
    let req = corr(json!([
        {"file": 0, "track": "sub", "pos": 0, "set": ["lang", "kinds"], "lang": "dut",
         "kinds": ["sdh", "forced"]},
        {"file": 0, "track": "audio", "pos": 0, "set": []},
        {"file": 0, "track": "sub", "set": ["lang", "name"], "lang": "spa", "name": "Español"},
        {"file": 0, "track": "sub", "set": ["lang"], "lang": "ger"}]));
    corrections::correct(pool, hash(1), &req).await.unwrap();
    let t = tags(pool, id).await;
    assert!(!t.contains("s:eng"), "{t:?}");
    for want in ["s:spa", "s:ger", "sp:dut:forced", "sp:dut:sdh"] {
        assert!(t.contains(want), "{want}: {t:?}");
    }
    let p = probe_for(pool, hash(1), &page()).await.unwrap().unwrap();
    let v = p.files[0].video.as_ref().unwrap();
    let langs: Vec<_> = v.subs.iter().map(|s| s.lang.as_deref().unwrap()).collect();
    assert_eq!(
        langs,
        ["dut", "spa", "ger"],
        "added tracks as they were sent"
    );
    assert_eq!(v.subs[0].kinds, ["forced", "sdh"]);
    assert_eq!(v.subs[1].name.as_deref(), Some("Español"));
    // What the worker found is kept as it came.
    assert_eq!(
        num(
            pool,
            "SELECT count(*) FROM probes
                   WHERE files->0->'video'->'subs'->0->>'lang' = 'eng'"
        )
        .await,
        1
    );
    let s = corrections::stats(pool).await.unwrap();
    assert_ne!(s, Default::default());

    // Correct a corrected track again: the same row. Edit an added one by its id.
    let spanish = v.subs[1].fix.as_ref().unwrap().id;
    let req = corr(json!([
        {"file": 0, "track": "sub", "pos": 0, "set": ["lang"], "lang": "fre"},
        {"id": spanish, "file": 0, "track": "sub", "set": ["lang"], "lang": "por"}]));
    corrections::correct(pool, hash(1), &req).await.unwrap();
    assert_eq!(num(pool, "SELECT count(*) FROM probe_corrections").await, 4);
    let t = tags(pool, id).await;
    assert!(
        t.contains("s:fre") && t.contains("s:por") && !t.contains("s:dut"),
        "{t:?}"
    );
    assert!(!t.contains("s:spa"), "{t:?}");

    // One bad item: nothing is written.
    let req = corr(json!([
        {"file": 0, "track": "sub", "pos": 0, "set": ["lang"], "lang": "ita"},
        {"file": 0, "track": "sub", "pos": 7, "set": ["lang"], "lang": "ita"}]));
    let r = corrections::correct(pool, hash(1), &req).await;
    assert!(matches!(r, Err(FixError::Invalid(_))), "{r:?}");
    assert!(tags(pool, id).await.contains("s:fre"));

    // Back to the detection.
    let r = corrections::remove(pool, hash(1), 999).await;
    not_found(r, "no correction 999 on this torrent");
    dht_torrent(pool, 2, "Film", FILE).await;
    assert!(store(pool, good(2)).await);
    let r = corrections::remove(pool, hash(2), spanish).await;
    not_found(r, &format!("no correction {spanish} on this torrent"));
    let fixes = corrections::load(pool, &[hash(1)]).await.unwrap();
    for f in &fixes[&hash(1)] {
        corrections::remove(pool, hash(1), f.id).await.unwrap();
    }
    let t = tags(pool, id).await;
    assert!(t.contains("s:eng") && !t.contains("s:fre"), "{t:?}");
}

/// A confirmation ("as VLC shows it") changes no tag, so the search index hears nothing.
#[tokio::test]
async fn only_a_correction_that_changes_tags_reaches_the_index() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.user;
    dht_torrent(pool, 1, "Film", FILE).await;
    assert!(store(pool, english()).await);
    sql(pool, "DELETE FROM search_changes").await;
    let same = corr(json!([{"file": 0, "track": "sub", "pos": 0, "set": []}]));
    corrections::correct(pool, hash(1), &same).await.unwrap();
    assert_eq!(num(pool, "SELECT count(*) FROM search_changes").await, 0);
    corrections::correct(pool, hash(1), &dutch()).await.unwrap();
    assert_eq!(num(pool, "SELECT count(*) FROM search_changes").await, 1);
}

/// D127, D128: a correction follows its track into a later probe, and outlives the probe and the
/// torrent.
#[tokio::test]
async fn corrections_survive_probes_and_the_torrent() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.user;
    let id = dht_torrent(pool, 1, "Film", FILE).await;
    let teletext = |v, subs| upload(1, FILE, movie(v, subs));
    let old = json!([{"codec": "dvb_teletext", "lang": "eng"},
                     {"codec": "dvb_subtitle", "lang": "fre"}]);
    assert!(store(pool, teletext(PROBE_VERSION - 1, old)).await);
    corrections::correct(pool, hash(1), &dutch()).await.unwrap();
    // The new version finds the pages one by one; the English one is now second.
    let new = json!([{"codec": "dvb_teletext", "lang": "fre"},
                     {"codec": "dvb_teletext", "lang": "eng"},
                     {"codec": "dvb_subtitle", "lang": "fre"}]);
    let again = teletext(PROBE_VERSION, new);
    assert!(store(pool, again.clone()).await);
    let ok = |t: HashSet<String>| t.contains("s:dut") && !t.contains("s:eng");
    assert!(ok(tags(pool, id).await));

    let mut tx = pool.begin().await.unwrap();
    assert!(forget_dicts(&mut tx, &[id]).await.unwrap().is_empty());
    tx.commit().await.unwrap();
    assert_eq!(num(pool, "SELECT count(*) FROM probes").await, 0);
    let id = dht_torrent(pool, 1, "Film", FILE).await;
    assert!(store(pool, again).await);
    assert!(ok(tags(pool, id).await));
}

/// Two connections: a correction and an upload for the same torrent. Whoever comes second reads what
/// the first one wrote.
#[tokio::test]
async fn an_upload_and_a_correction_do_not_miss_each_other() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool().clone();
    let id = dht_torrent(&pool, 1, "Film", FILE).await;
    assert!(store(&pool, english()).await);
    const LOCK: &str = "SELECT id FROM torrents WHERE id = $1 FOR NO KEY UPDATE";

    // The correction waits while an upload replaces the probe: now the first track is a new one, and
    // the English one second.
    let mut first = pool.begin().await.unwrap();
    sqlx::query(LOCK)
        .bind(id)
        .execute(&mut *first)
        .await
        .unwrap();
    let p = pool.clone();
    let second = tokio::spawn(async move {
        let r =
            corr(json!([{"file": 0, "track": "sub", "pos": 1, "set": ["lang"], "lang": "dut"}]));
        corrections::correct(&p, hash(1), &r).await
    });
    db.until_someone_blocked().await;
    sqlx::query(
        "UPDATE probes SET files = jsonb_set(files, '{0,video,subs}',
             '[{\"codec\": \"ass\", \"lang\": \"ger\"}, {\"codec\": \"subrip\", \"lang\": \"eng\"}]')",
    )
    .execute(&mut *first)
    .await
    .unwrap();
    first.commit().await.unwrap();
    second.await.unwrap().unwrap();
    let t = tags(&pool, id).await;
    assert!(
        t.contains("s:ger") && t.contains("s:dut") && !t.contains("s:eng"),
        "{t:?}"
    );

    // The upload waits while a correction is written.
    sql(&pool, "DELETE FROM probe_corrections").await;
    let mut first = pool.begin().await.unwrap();
    sqlx::query(LOCK)
        .bind(id)
        .execute(&mut *first)
        .await
        .unwrap();
    let p = pool.clone();
    let second = tokio::spawn(async move { store(&p, english()).await });
    db.until_someone_blocked().await;
    sqlx::query(
        "INSERT INTO probe_corrections (infohash, file_i, track, pos, set_lang, lang, detected)
         VALUES ($1, 0, 'sub', 0, true, 'dut',
                 '{\"v\": 2, \"n\": 1, \"codec\": \"subrip\", \"lang\": \"eng\"}')",
    )
    .bind(hash(1))
    .execute(&mut *first)
    .await
    .unwrap();
    first.commit().await.unwrap();
    assert!(second.await.unwrap());
    let t = tags(&pool, id).await;
    assert!(t.contains("s:dut") && !t.contains("s:eng"), "{t:?}");
}

// ---------------------------------------------------------------------------------------------
// Leases
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn leases_go_by_rank_and_retries_come_last() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 6).await;
    queue_all(pool).await;
    // 1 and 2 are due again, 2 for longer; 3 is not due yet; 4 is with a worker that vanished.
    sql(
        pool,
        "UPDATE probe_queue q SET state = 2, attempts = 1, due_at = now() - s * interval '1 s'
         FROM (VALUES (1, 10), (2, 20), (3, -100)) v (n, s), torrents t
         WHERE t.id = q.torrent_id AND t.title = 'torrent ' || v.n",
    )
    .await;
    sql(
        pool,
        "UPDATE probe_queue q SET state = 1, worker = 'gone', due_at = now() - interval '5 s'
         FROM torrents t WHERE t.id = q.torrent_id AND t.title = 'torrent 4'",
    )
    .await;
    let l = take(pool, "eee", 10).await;
    assert_eq!(l.items, [5, 6, 2, 1, 4].map(hash));
    assert_eq!(take(pool, "other", 10).await, Leased::default());
    let who = held(pool, "eee", &[hash(4), hash(3)]).await.unwrap();
    assert_eq!(who, HashSet::from([hash(4)]));
    assert!(held(pool, "gone", &[hash(4)]).await.unwrap().is_empty());
}

/// Due torrents that no try was made for, or whose lease ran out, get up to a quarter of each lease
/// while others wait, whatever their rank. Retries of a failed try do not, and what one side leaves
/// free goes to the other.
#[tokio::test]
async fn a_lease_without_a_try_gets_a_quarter_of_each_lease() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 30).await;
    queue_all(pool).await;
    // 1 to 3 come back not tried, the worker of 4 vanishes, 5 fails.
    assert_eq!(take(pool, "eee", 5).await.items, [1, 2, 3, 4, 5].map(hash));
    let a = [
        (hash(1), Answer::NotTried),
        (hash(2), Answer::NotTried),
        (hash(3), Answer::NotTried),
        (hash(5), Answer::Retry("no_peers".into())),
    ];
    let r = finish(pool, "eee", &[], &a).await.unwrap().queue;
    assert_eq!(r.retried, 4);
    // The failed one is due for longest, then 1, 2, 3 and the vanished one.
    sql(
        pool,
        "UPDATE probe_queue q SET due_at = now() - v.s * interval '1 min'
         FROM (VALUES (5, 9), (1, 4), (2, 3), (3, 2), (4, 1)) v (n, s), torrents t
         WHERE t.id = q.torrent_id AND t.title = 'torrent ' || v.n",
    )
    .await;
    // A pass neither lifts nor counts them.
    fill(pool, 100, 100).await;
    let waiting = "SELECT count(*) FROM probe_queue WHERE state = 0";
    assert_eq!(num(pool, waiting).await, 25);
    // Less than four places: no share.
    assert_eq!(take(pool, "a", 3).await.items, [6, 7, 8].map(hash));
    // Two of eight, those due longest; the waiting ones come first in the answer.
    let l = take(pool, "b", 8).await;
    assert_eq!(l.items, [9, 10, 11, 12, 13, 14, 1, 2].map(hash));
    // 16 wait: 15 of them and 3 and 4, not yet the failed one.
    let l = take(pool, "c", 17).await;
    let mut want: Vec<u64> = (15..=29).collect();
    want.extend([3, 4]);
    assert_eq!(l.items, want.into_iter().map(hash).collect::<Vec<_>>());
    // One waits: what it leaves free goes to the due ones, the failed one among them.
    assert_eq!(take(pool, "d", 8).await.items, [30, 5].map(hash));
    let tries = "SELECT sum(attempts) FROM probe_queue";
    assert_eq!(num(pool, tries).await, 1);

    // Nothing waits, and more are due than the share: they take the whole lease.
    sql(
        pool,
        "UPDATE probe_queue SET due_at = now() - interval '1 min' WHERE state = 1",
    )
    .await;
    assert_eq!(take(pool, "e", 8).await.items.len(), 8);
}

/// Two workers at the same moment: the second passes over the rows of the first and does not wait.
#[tokio::test]
async fn two_workers_never_get_the_same_torrent() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 20).await;
    queue_all(pool).await;
    let mut other = pool.begin().await.unwrap();
    let locked: Vec<i64> = sqlx::query_scalar(
        "SELECT torrent_id FROM probe_queue ORDER BY rank DESC LIMIT 5 FOR UPDATE",
    )
    .fetch_all(&mut *other)
    .await
    .unwrap();
    assert_eq!(locked.len(), 5);
    let l = take(pool, "eee", 5).await;
    assert_eq!(l.items, [6, 7, 8, 9, 10].map(hash));
    other.rollback().await.unwrap();

    let (a, b) = tokio::join!(take(pool, "a", 8), take(pool, "b", 8));
    let all: HashSet<InfoHash> = a.items.iter().chain(&b.items).copied().collect();
    assert_eq!(all.len(), a.items.len() + b.items.len(), "one went to both");
    let rest = take(pool, "c", 20).await.items.len();
    assert_eq!(all.len() + rest, 15);
}

/// What changed since a torrent was queued is seen at the lease, and others fill the places.
#[tokio::test]
async fn a_lease_clears_away_what_needs_no_probe() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    dht_torrent(pool, 1, "Film", FILE).await;
    let blocked = dht_torrent(pool, 2, "Film", FILE).await;
    // Without a dict: 3 below the threshold, 4 above it, 5 from a blocked publisher, 6 from a
    // trusted one, 7 is dropped by a dict that came since.
    for (n, key) in [(3, 1), (4, 1), (5, 2), (6, 3)] {
        listing(pool, torrent(n, key, NOW, n, "listed")).await;
    }
    sql(
        pool,
        format!(
            "UPDATE listings SET trust = 50 WHERE torrent_id IN
                 (SELECT id FROM torrents WHERE infohash IN ('\\x{}', '\\x{}'));",
            ih(4),
            ih(5)
        ),
    )
    .await;
    sql(
        pool,
        format!(
            "INSERT INTO local_overrides (pubkey, action)
             VALUES ('\\x{}', 'block'), ('\\x{}', 'trust')",
            hex64(2),
            hex64(3)
        ),
    )
    .await;
    queue_all(pool).await;
    // As an import would leave it: stored without going through `finish`.
    sql(
        pool,
        format!(
            "INSERT INTO probes (torrent_id, bytes_in, probe_version, files_probed, files_verified,
                                 status, supplied_by, tags, files)
             SELECT id, 1, {V}, 0, 0, 'ok', 'eee', '{{}}', '[]' FROM torrents
             WHERE infohash = '\\x{}'",
            ih(1)
        ),
    )
    .await;
    sql(
        pool,
        format!(
            "INSERT INTO blocked_infohashes (infohash, rule_version, origin)
             VALUES ('\\x{}', 1, 'dht')",
            ih(2)
        ),
    )
    .await;
    let l = take(pool, "eee", 2).await;
    assert_eq!(l.items, [hash(4), hash(6)], "{l:?}");
    assert_eq!((l.probed, l.closed, l.moderated), (1, 1, 2));
    let r = row(pool, blocked).await.unwrap();
    assert_eq!((r.state, r.last_outcome.as_deref()), (3, Some("blocked")));
    assert_eq!(num(pool, "SELECT count(*) FROM probe_queue").await, 3);
    let all: Vec<InfoHash> = (1..=6).map(hash).collect();
    let m = moderated(pool, &all).await.unwrap();
    assert_eq!(m, HashSet::from([hash(3), hash(5)]));
    // The owner's threshold, as the settings page writes it.
    sql(
        pool,
        "INSERT INTO settings (key, value) VALUES ('trust.threshold', '60')",
    )
    .await;
    let m = moderated(pool, &all).await.unwrap();
    assert_eq!(m, HashSet::from([hash(3), hash(4), hash(5)]));
}

#[tokio::test]
async fn answers_move_a_lease_on() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    for n in 1..=8 {
        dht_torrent(pool, n, "Film", FILE).await;
    }
    queue_all(pool).await;
    assert_eq!(take(pool, "eee", 7).await.items.len(), 7);
    let retry = |s: &str| Answer::Retry(s.into());
    let f = finish(
        pool,
        "eee",
        &[good(1), good(8)],
        &[
            (hash(1), Answer::Dict),
            (hash(2), Answer::Dict),
            (hash(3), retry("no_peers\n")),
            (hash(4), Answer::NotTried),
            (hash(5), Answer::Close("v2_only".into())),
            (hash(6), Answer::Moderated),
            // The first answer counts; 8 was not leased, 99 is unknown.
            (hash(2), Answer::Close("late".into())),
            (hash(8), retry("not leased")),
            (hash(99), retry("unknown")),
        ],
    )
    .await
    .unwrap();
    let queue = Recorded {
        probed: 1,
        retried: 3,
        closed: 2,
    };
    assert_eq!(
        f,
        Finished {
            stored: 2,
            rejected: 0,
            queue
        }
    );
    type Seen = (String, i16, i16, Option<String>, Option<i64>);
    let rows: Vec<Seen> = sqlx::query_as(
        "SELECT right(encode(t.infohash, 'hex'), 1), q.state, q.attempts, q.last_outcome,
                round(extract(epoch FROM q.due_at - now()) / 60)::int8
         FROM probe_queue q JOIN torrents t ON t.id = q.torrent_id ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let r =
        |n: &str, state, tries, last: &str, due| (n.into(), state, tries, Some(last.into()), due);
    // 1 and 8 have a probe, 6 is hidden: gone. 7 is still out.
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows[..4],
        [
            r("2", 2, 1, "no_probe", Some(360)),
            r("3", 2, 1, "no_peers", Some(360)),
            r("4", 2, 0, "not_tried", Some(360)),
            r("5", 3, 1, "v2_only", None),
        ]
    );
    assert_eq!(
        (rows[4].0.as_str(), rows[4].1, rows[4].4),
        ("7", 1, Some(15))
    );

    // Only the holder answers, and once.
    let ans = [(hash(7), retry("timeout")), (hash(3), retry("timeout"))];
    let f = finish(pool, "other", &[], &ans).await.unwrap();
    assert_eq!(f, Finished::default());
    let f = finish(pool, "eee", &[], &ans).await.unwrap();
    assert_eq!(f.queue.retried, 1);
}

#[tokio::test]
async fn four_tries_with_longer_and_longer_waits() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let id = dht_torrent(pool, 1, "Film", FILE).await;
    queue_all(pool).await;
    for n in 1..=MAX_ATTEMPTS {
        assert_eq!(take(pool, "eee", 1).await.items, [hash(1)]);
        let a = [(hash(1), Answer::Retry("no_peers".into()))];
        let r = finish(pool, "eee", &[], &a).await.unwrap().queue;
        let r1 = row(pool, id).await.unwrap();
        assert_eq!((r1.attempts, r1.worker), (n, None));
        if n < MAX_ATTEMPTS {
            assert_eq!((r.retried, r1.state), (1, 2));
            let wait = (r1.due_at.unwrap() - Utc::now()).num_seconds();
            let want = BACKOFF_SECS[n as usize - 1];
            assert!((wait - want).abs() < 60, "{wait} s after try {n}");
            assert!(take(pool, "eee", 1).await.items.is_empty());
            sql(pool, "UPDATE probe_queue SET due_at = now()").await;
        } else {
            assert_eq!((r.closed, r1.state, r1.due_at), (1, 3, None));
        }
    }
    assert!(take(pool, "eee", 1).await.items.is_empty());
}

#[tokio::test]
async fn a_stopping_worker_gives_its_leases_back() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 3).await;
    queue_all(pool).await;
    sql(
        pool,
        "UPDATE probe_queue SET state = 2, attempts = 1, due_at = now()
         WHERE torrent_id = (SELECT max(id) FROM torrents)",
    )
    .await;
    assert_eq!(take(pool, "eee", 3).await.items.len(), 3);
    let all = [1, 2, 3, 9].map(hash);
    assert_eq!(release(pool, "other", &all).await.unwrap(), 0);
    assert_eq!(release(pool, "eee", &all).await.unwrap(), 3);
    assert_eq!(
        num(pool, "SELECT count(*) FROM probe_queue WHERE state = 0").await,
        2
    );
    assert_eq!(take(pool, "other", 3).await.items, [1, 2, 3].map(hash));
}

#[tokio::test]
async fn the_status_page_counts() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    for n in 1..=5 {
        dht_torrent(pool, n, "Film", FILE).await;
    }
    fill(pool, 100, 100).await;
    let given = take(pool, "eee", 4).await.items;
    let one = (1..=5).find(|n| hash(*n) == given[0]).unwrap();
    let ans = [
        (given[0], Answer::Dict),
        (given[1], Answer::Retry("timeout".into())),
        (given[2], Answer::Close("oversize".into())),
    ];
    finish(pool, "eee", &[good(one)], &ans).await.unwrap();
    let s = stats(pool).await.unwrap();
    assert_eq!((s.probed, s.remaining), (1, 3));
    assert_eq!((s.waiting, s.leased, s.retrying), (1, 1, 1));
    assert_eq!(s.closed, [("oversize".to_string(), 1)]);
    assert!(s.filled_at.is_some_and(|t| t > NOW) && !s.filling);
}

// ---------------------------------------------------------------------------------------------
// probe.fill
// ---------------------------------------------------------------------------------------------

async fn queued(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT t.title FROM probe_queue q JOIN torrents t ON t.id = q.torrent_id
         ORDER BY q.rank DESC, t.id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// BG-7 and the trap of the plan: the queue holds the best of the whole catalogue, and a well seeded
/// torrent with the highest id is one of them. It never grows far beyond its size.
#[tokio::test]
async fn one_pass_keeps_the_best_of_all_torrents() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 1000).await;
    sql(
        pool,
        "UPDATE liveness SET seeders = 1000 WHERE torrent_id = (SELECT max(id) FROM torrents)",
    )
    .await;
    // How long the queue ever was.
    sql(pool, "CREATE TABLE high (n int8)").await;
    sql(
        pool,
        "CREATE FUNCTION high() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             INSERT INTO high SELECT count(*) FROM probe_queue; RETURN NULL; END $$",
    )
    .await;
    sql(
        pool,
        "CREATE TRIGGER high AFTER INSERT ON probe_queue FOR EACH STATEMENT EXECUTE FUNCTION high()",
    )
    .await;
    // The others: each newer than the one before, so each is better than all in the queue.
    sql(
        pool,
        "UPDATE torrents t SET first_seen_at = first_seen_at + n * interval '1 minute'
         FROM (SELECT id, row_number() OVER (ORDER BY id) n FROM torrents) o WHERE o.id = t.id",
    )
    .await;
    let f = fill(pool, 50, 10).await;
    let q = queued(pool).await;
    assert_eq!(q.len(), 50);
    let best: Vec<String> = (951..=1000).rev().map(|n| format!("torrent {n}")).collect();
    assert_eq!(q, best);
    assert_eq!(f.queued - f.trimmed, 50);
    let high = num(pool, "SELECT max(n) FROM high").await;
    assert!((200..=250).contains(&high), "{high}");

    // The best ones are the oldest: after the first cut nothing is added in vain.
    sql(pool, "TRUNCATE probe_queue").await;
    sql(
        pool,
        "UPDATE torrents t SET first_seen_at = first_seen_at - n * interval '2 minutes'
         FROM (SELECT id, row_number() OVER (ORDER BY id) n FROM torrents) o WHERE o.id = t.id",
    )
    .await;
    let f = fill(pool, 50, 10).await;
    assert_eq!(f.queued, 201);
    assert_eq!(queued(pool).await[..2], ["torrent 1000", "torrent 1"]);
}

#[tokio::test]
async fn ranks_go_by_peers_then_age_and_old_probes_last() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 9).await;
    let at = |n: u64, set: &str| {
        let set = set.to_string();
        async move {
            sql(
                pool,
                format!(
                    "UPDATE liveness SET {set}
                     WHERE torrent_id = (SELECT id FROM torrents WHERE infohash = '\\x{}')",
                    ih(n)
                ),
            )
            .await
        }
    };
    at(1, "seeders = 0").await;
    at(2, "seeders = 5").await;
    at(3, "seeders = 0, dht_peers_est = 900").await;
    at(4, "seeders = 7").await;
    // Same power of two as 2: the newer goes first. 5 and 6 were never checked.
    for n in [4, 6] {
        sql(
            pool,
            format!(
                "UPDATE torrents SET first_seen_at = now() WHERE infohash = '\\x{}'",
                ih(n)
            ),
        )
        .await;
    }
    // 7: probed. 8: probed by an older version, however many seeders it has. 9: tried and closed.
    sql(
        pool,
        format!(
            "INSERT INTO probes (torrent_id, bytes_in, probe_version, files_probed, files_verified,
                                 status, supplied_by, tags, files)
             SELECT id, 1, CASE infohash WHEN '\\x{}' THEN {V} ELSE {V} - 1 END, 0, 0, 'ok', 'eee',
                    '{{}}', '[]'
             FROM torrents WHERE infohash IN ('\\x{0}', '\\x{}')",
            ih(7),
            ih(8)
        ),
    )
    .await;
    at(8, "seeders = 5000").await;
    sql(
        pool,
        format!(
            "INSERT INTO probe_queue (torrent_id, rank, state, attempts, leased_at)
             SELECT id, 5, 3, 4, now() FROM torrents WHERE infohash = '\\x{}'",
            ih(9)
        ),
    )
    .await;
    fill(pool, 100, 4).await;
    let l = take(pool, "eee", 10).await;
    assert_eq!(l.items, [3, 4, 2, 6, 5, 1, 8].map(hash));
}

/// All torrents to probe again have the same rank, so the cut cannot choose among them. They still do
/// not all come in.
#[tokio::test]
async fn equal_ranks_do_not_fill_the_queue_without_end() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 500).await;
    sql(
        pool,
        format!(
            "INSERT INTO probes (torrent_id, bytes_in, probe_version, files_probed, files_verified,
                                 status, supplied_by, tags, files)
             SELECT id, 1, {V} - 1, 0, 0, 'ok', 'eee', '{{}}', '[]' FROM torrents"
        ),
    )
    .await;
    // 20 steps until the first cut, then none; the next pass knows that from its start.
    for _ in 0..2 {
        fill(pool, 50, 10).await;
        assert_eq!(num(pool, "SELECT count(*) FROM probe_queue").await, 200);
    }
}

/// Only what a search shows and may be stored is queued. An adult torrent is no exception (D119).
#[tokio::test]
async fn hidden_and_blocked_torrents_are_not_queued() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    dht_torrent(pool, 1, "dict", FILE).await;
    dht_torrent(pool, 2, "blocked", FILE).await;
    sql(pool, "UPDATE torrents SET category = 'porn'").await;
    for (n, key, title) in [
        (3, 1, "low"),
        (4, 2, "good"),
        (5, 3, "blocked key"),
        (6, 4, "trusted key"),
    ] {
        listing(pool, torrent(n, key, NOW, n, title)).await;
    }
    sql(
        pool,
        format!(
            "UPDATE listings SET trust = 50 WHERE publisher IN ('\\x{}', '\\x{}')",
            hex64(2),
            hex64(3)
        ),
    )
    .await;
    sql(
        pool,
        format!(
            "INSERT INTO local_overrides (pubkey, action)
             VALUES ('\\x{}', 'block'), ('\\x{}', 'trust')",
            hex64(3),
            hex64(4)
        ),
    )
    .await;
    sql(
        pool,
        format!(
            "INSERT INTO blocked_infohashes (infohash, rule_version, origin)
             VALUES ('\\x{}', 1, 'dht')",
            ih(2)
        ),
    )
    .await;
    fill(pool, 100, 100).await;
    let l = take(pool, "eee", 10).await;
    let got: HashSet<InfoHash> = l.items.into_iter().collect();
    assert_eq!(got, [1, 4, 6].map(hash).into_iter().collect());
    assert_eq!(
        (l.closed, l.moderated),
        (0, 0),
        "nothing was queued in vain"
    );
    assert!(store(pool, good(1)).await);
}

/// A waiting torrent moves up with its seeders; with the rank of its first day it would be cut.
#[tokio::test]
async fn a_new_pass_gives_waiting_rows_the_rank_of_today() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 30).await;
    fill(pool, 100, 100).await;
    let leased = take(pool, "eee", 1).await.items;
    sql(
        pool,
        "UPDATE liveness SET seeders = 100 WHERE torrent_id = (SELECT max(id) FROM torrents)",
    )
    .await;
    let before = num(pool, "SELECT rank FROM probe_queue WHERE state = 1").await;
    sql(
        pool,
        "UPDATE torrents SET first_seen_at = first_seen_at + interval '1 day'",
    )
    .await;
    let f = fill(pool, 5, 7).await;
    assert_eq!(f.queued, 0);
    let l = take(pool, "eee", 1).await;
    assert_eq!(l.items, [hash(30)]);
    // The leased row is left alone.
    let after = num(
        pool,
        format!(
            "SELECT rank FROM probe_queue q JOIN torrents t ON t.id = q.torrent_id
             WHERE t.infohash = '\\x{}'",
            leased[0]
        ),
    )
    .await;
    assert_eq!(after, before);
}

/// The cut takes rows by rank while others lock them by id: it passes over a row that is being
/// leased and does not wait.
#[tokio::test]
async fn the_cut_does_not_wait_for_a_lease() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 20).await;
    queue_all(pool).await;
    let mut other = pool.begin().await.unwrap();
    let id: i64 =
        sqlx::query_scalar("SELECT torrent_id FROM probe_queue ORDER BY rank LIMIT 1 FOR UPDATE")
            .fetch_one(&mut *other)
            .await
            .unwrap();
    let mut f = Fill::sized(5, 10);
    // Past the last torrent: only the cut.
    let last = tokio::time::timeout(Duration::from_secs(4), f.step(pool, i64::MAX - 1))
        .await
        .expect("it waits")
        .unwrap();
    assert_eq!((last, f.trimmed), (None, 14));
    other.commit().await.unwrap();
    assert_eq!(row(pool, id).await.unwrap().state, 0);
    assert_eq!(num(pool, "SELECT count(*) FROM probe_queue").await, 6);
}

#[tokio::test]
async fn closed_rows_go_after_90_days() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 2).await;
    sql(
        pool,
        "INSERT INTO probe_queue (torrent_id, rank, state, attempts, leased_at)
         SELECT id, 1, 3, 4, now() - CASE title WHEN 'torrent 1' THEN 91 ELSE 89 END * interval '1 day'
         FROM torrents",
    )
    .await;
    fill(pool, 100, 100).await;
    assert_eq!(take(pool, "eee", 5).await.items, [hash(1)], "tried again");
    assert_eq!(
        num(pool, "SELECT count(*) FROM probe_queue WHERE state = 3").await,
        1
    );
}

async fn until_filled(f: &Filler) {
    let end = Instant::now() + Duration::from_secs(20);
    while f.filling() {
        assert!(Instant::now() < end, "still filling");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// PROBE-4: a pass read the whole catalogue at every start and every 6 hours, whether or not a worker
/// wanted anything.
#[tokio::test]
async fn a_pass_runs_only_for_a_worker_and_when_the_queue_is_low() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 10).await;
    let filler = Filler::new(pool.clone(), runner(pool));
    assert!(!filler.filling());
    assert_eq!(jobs::state(pool, JOB).await.unwrap(), None, "nobody asked");

    assert!(filler.asked().await.unwrap());
    until_filled(&filler).await;
    let first = jobs::state(pool, JOB).await.unwrap().unwrap();
    assert!(first.finished_at.is_some());
    assert_eq!(num(pool, "SELECT count(*) FROM probe_queue").await, 10);

    // Asked again, and after a restart: the last pass is recent.
    assert!(!filler.asked().await.unwrap());
    let filler = Filler::new(pool.clone(), runner(pool));
    assert!(!filler.asked().await.unwrap());
    assert_eq!(jobs::state(pool, JOB).await.unwrap().unwrap(), first);

    // Six hours later, with a queue that is long enough, then with a short one.
    let later =
        "UPDATE jobs SET finished_at = now() - interval '7 hours' WHERE name = 'probe.fill'";
    sql(pool, later).await;
    dicts(pool, 11, 50_000).await;
    sql(
        pool,
        "INSERT INTO probe_queue (torrent_id, rank) SELECT id, 9 FROM torrents
         ON CONFLICT DO NOTHING",
    )
    .await;
    assert!(!filler.asked().await.unwrap(), "50,000 wait");
    assert_eq!(take(pool, "eee", 1).await.items.len(), 1);
    assert!(filler.asked().await.unwrap());
    until_filled(&filler).await;
    let second = jobs::state(pool, JOB).await.unwrap().unwrap();
    assert!(second.finished_at.is_some() && second.started_at != first.started_at);
}

/// A restart in the middle of a pass goes on from there, at the next request of a worker. A new probe
/// version starts a new one at once.
#[tokio::test]
async fn an_interrupted_pass_goes_on() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    many(pool, 10).await;
    let half = num(pool, "SELECT min(id) + 4 FROM torrents").await;
    sql(
        pool,
        format!(
            "INSERT INTO jobs (name, version, cursor, stop_at_id, started_at)
             SELECT 'probe.fill', {V}, {half}, max(id), now() FROM torrents"
        ),
    )
    .await;
    let filler = Filler::new(pool.clone(), runner(pool));
    assert!(filler.asked().await.unwrap());
    until_filled(&filler).await;
    let q: HashSet<String> = queued(pool).await.into_iter().collect();
    assert_eq!(q, (6..=10).map(|n| format!("torrent {n}")).collect());

    sql(pool, format!("UPDATE jobs SET version = {V} - 1")).await;
    assert!(filler.asked().await.unwrap());
    until_filled(&filler).await;
    assert_eq!(queued(pool).await.len(), 10);
}

/// A pass over `MAGNETAR_BENCH_DOCS` torrents (default 1 million), then leases and answers of 256:
///
///   cargo test --release -p magnetar-server --test it db_probes::bench -- --ignored --nocapture
#[tokio::test]
#[ignore = "benchmark"]
async fn bench_fill_and_lease() {
    let Some(db) = test_db().await else { return };
    let pool = &db.pools().await.crawl;
    let n: u64 = std::env::var("MAGNETAR_BENCH_DOCS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000);
    // In parts: a statement of the crawl pool has a time limit.
    let big = db.pool();
    many(big, n).await;
    sql(
        big,
        "UPDATE liveness SET seeders = torrent_id % 50 WHERE torrent_id % 3 > 0",
    )
    .await;
    sql(big, "VACUUM (ANALYZE) torrents").await;
    sql(big, "VACUUM (ANALYZE) liveness").await;
    let mut f = Fill::default();
    let (mut after, mut steps) = (0, Vec::new());
    let t = Instant::now();
    loop {
        let one = Instant::now();
        let last = f.step(pool, after).await.unwrap();
        steps.push(one.elapsed());
        match last {
            Some(l) => after = l,
            None => break,
        }
    }
    let total = t.elapsed();
    steps.sort();
    eprintln!(
        "{n} torrents: pass {total:?} without pauses, {} steps, median {:?}, max {:?}; {f:?}",
        steps.len(),
        steps[steps.len() / 2],
        steps[steps.len() - 1]
    );
    // More than 200,000 by those with the rank of the last one: all were first seen at once.
    let left = num(big, "SELECT count(*) FROM probe_queue").await;
    assert!((200_000..202_000).contains(&left), "{left}");
    let (mut leases, mut answers) = (Vec::new(), Vec::new());
    for _ in 0..50 {
        let t = Instant::now();
        let l = take(pool, "eee", 256).await;
        leases.push(t.elapsed());
        assert_eq!(l.items.len(), 256);
        let a: Vec<_> = l
            .items
            .into_iter()
            .map(|h| (h, Answer::Retry("no_peers".into())))
            .collect();
        let t = Instant::now();
        finish(pool, "eee", &[], &a).await.unwrap();
        answers.push(t.elapsed());
    }
    leases.sort();
    answers.sort();
    let t = Instant::now();
    stats(pool).await.unwrap();
    eprintln!(
        "lease of 256: median {:?} max {:?}; answers median {:?} max {:?}; status page {:?}",
        leases[25],
        leases[49],
        answers[25],
        answers[49],
        t.elapsed()
    );
}
