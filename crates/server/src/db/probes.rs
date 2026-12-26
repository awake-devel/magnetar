//! Header probes: what a worker read in the first bytes of a torrent's files.
//!
//! - here: a report from the upload to its row ([`Upload`], [`finish`]) and back ([`probe_for`]).
//!   What a valid report is, its tags and its paths stay in [`crate::probes`];
//! - [`queue`]: the torrents still to probe, their leases, and the job that fills the queue;
//! - [`corrections`]: what the owner corrected. `probes.files` holds the detection as it came, and
//!   corrections are applied on read. `probes.tags`, for the search index, already has them.
//!
//! **Locks**, in this order: rows of `torrents` by id, then rows of `probe_queue` by id. Whoever
//! writes a probe or a correction holds the lock of the torrent and reads the other only then: no
//! upload loses a correction, no correction the tags of an upload, and no probe is added to a
//! torrent whose dict is being forgotten.

pub mod corrections;
pub mod queue;

use std::collections::HashSet;

use magnetar_core::hash::InfoHash;
use magnetar_core::metainfo::Fetched;
use magnetar_core::model::{ProbeFile, ProbeFileInfo, ProbeInfo, TorrentFile};
use serde_json::value::RawValue;
use sqlx::types::Json;
use sqlx::{Connection, FromRow, PgConnection, PgPool};

use super::files;
use super::pools::repeat_on_deadlock;
use super::types::Ts;
use crate::db::errors::{error_class, row_level};
use crate::fleet::proto::ProbeReport;
use crate::probe_fix::{StoredFix, apply};
use crate::probes::{MAX_JSON, shown_index, summary_of, validate};
use queue::{Answer, Recorded};

/// `probes.probe_version` of this program.
const VERSION: i16 = magnetar_core::probe::PROBE_VERSION as i16;

/// A report that was checked, for the torrent stored under `infohash`.
#[derive(Clone, Debug)]
pub struct Upload {
    infohash: InfoHash,
    report: ProbeReport,
}

/// Why nothing of a report can be stored: a code of [`validate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused(pub &'static str);

impl Refused {
    /// What it means for a leased torrent. The next probe would send the same, so the row is closed,
    /// except when the worker is newer than the server: an update ends that.
    pub fn answer(self) -> Answer {
        let outcome = format!("probe_refused:{}", self.0);
        match self.0 {
            "version" | "unreadable" => Answer::Retry(outcome),
            _ => Answer::Close(outcome),
        }
    }
}

impl Upload {
    /// [`Upload::new`] for a report as it came. It is decoded only here, one at a time and none above
    /// [`MAX_JSON`]: a decoded report can take a hundred times the memory of its JSON (D219).
    pub fn read(worker: &str, dict: &Fetched, json: &RawValue) -> Result<Self, Refused> {
        let report = if json.get().len() > MAX_JSON {
            Err("too_large")
        } else {
            serde_json::from_str(json.get()).map_err(|_| "unreadable")
        };
        match report {
            Ok(report) => Self::new(worker, dict, report),
            Err(code) => Err(refused(worker, InfoHash(dict.v1), code)),
        }
    }

    /// Check a report against the dict it came with, which the server has just verified: against all
    /// its files, not only the 5000 that are stored. Entries that do not fit are left out, and the
    /// report is then `partial`. It is refused when no entry is left. An entry beyond the stored
    /// files counts for the tags, but [`probe_for`] has no path to show it with.
    pub fn new(worker: &str, dict: &Fetched, mut report: ProbeReport) -> Result<Self, Refused> {
        let infohash = InfoHash(dict.v1);
        // Only the sizes are compared.
        let files: Vec<TorrentFile> = dict
            .info
            .files
            .iter()
            .map(|f| TorrentFile {
                path: String::new(),
                size: Some(f.size),
            })
            .collect();
        let refused = |code| refused(worker, infohash, code);
        if let Err(code) = validate(&report, &files) {
            // No entry can mend these, and the loop copies the report for each entry.
            if matches!(code, "version" | "status" | "file_count") {
                return Err(refused(code));
            }
            let sent = std::mem::take(&mut report.files);
            let n = sent.len();
            let mut met = HashSet::new();
            let mut kept = Vec::new();
            for f in sent {
                let mut one = report.clone();
                one.files.push(f);
                if validate(&one, &files).is_ok() && met.insert(one.files[0].i) {
                    kept.append(&mut one.files);
                }
            }
            if kept.is_empty() {
                return Err(refused(code));
            }
            let left_out = n - kept.len();
            report.files = kept;
            // Too many bytes are nobody's fault in particular.
            validate(&report, &files).map_err(refused)?;
            report.status = "partial".into();
            tracing::warn!(%worker, %infohash, "worker probe: {left_out} of {n} files left out: {code}");
        }
        Ok(Self { infohash, report })
    }
}

fn refused(worker: &str, infohash: InfoHash, code: &'static str) -> Refused {
    tracing::warn!(%worker, %infohash, "worker probe refused: {code}");
    Refused(code)
}

/// What [`finish`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Finished {
    pub stored: u32,
    /// The torrent has no dict or is blocked, or a better probe is stored.
    pub rejected: u32,
    pub queue: Recorded,
}

/// Store the probes of an upload and close the leases it answers, in one transaction, after the
/// dicts of the same upload are stored. A stored probe also takes its torrent out of the queue when
/// nobody asked for it, or when another worker has it.
///
/// Of two reports for one torrent the first counts, and of two answers the first. Without `uploads`
/// it only answers.
pub async fn finish(
    pool: &PgPool,
    worker: &str,
    uploads: &[Upload],
    answers: &[(InfoHash, Answer)],
) -> sqlx::Result<Finished> {
    if uploads.is_empty() && answers.is_empty() {
        return Ok(Finished::default());
    }
    repeat_on_deadlock(|| async {
        let mut tx = pool.begin().await?;
        let stored = put(&mut tx, worker, uploads).await?;
        let queue = queue::close(&mut tx, worker, answers, &stored).await?;
        tx.commit().await?;
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Ok(Finished {
            stored: count(stored.len()),
            rejected: count(uploads.len() - stored.len()),
            queue,
        })
    })
    .await
}

/// A row of `probes`.
struct Row<'a> {
    id: i64,
    report: &'a ProbeReport,
    tags: String,
}

/// The tags of a detection with its corrections.
fn tags(files: &[ProbeFile], version: u16, fixes: &[StoredFix]) -> Vec<String> {
    summary_of(&apply(files, version, fixes).0).tags
}

/// Write the probes of torrents that have a dict and are not blocked, and return those written.
async fn put(conn: &mut PgConnection, worker: &str, uploads: &[Upload]) -> sqlx::Result<Vec<i64>> {
    let mut met = HashSet::new();
    let uploads: Vec<&Upload> = uploads.iter().filter(|u| met.insert(u.infohash)).collect();
    if uploads.is_empty() {
        return Ok(Vec::new());
    }
    let hashes: Vec<InfoHash> = uploads.iter().map(|u| u.infohash).collect();
    let ids: Vec<(i64, InfoHash)> = sqlx::query_as(
        "SELECT t.id, t.infohash FROM torrents t
         WHERE t.infohash = ANY ($1) AND t.fetched_at IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM blocked_infohashes b WHERE b.infohash = t.infohash)
         ORDER BY t.id FOR NO KEY UPDATE OF t",
    )
    .bind(&hashes)
    .fetch_all(&mut *conn)
    .await?;
    // A statement of its own: the lock may have waited for a correction (rule 21b).
    let fixes = corrections::load(&mut *conn, &hashes).await?;
    let mut rows = Vec::with_capacity(ids.len());
    for (id, infohash) in ids {
        let Some(u) = uploads.iter().find(|u| u.infohash == infohash) else {
            continue;
        };
        let fixes = fixes.get(&infohash).map_or(&[][..], Vec::as_slice);
        rows.push(Row {
            id,
            report: &u.report,
            // No tag holds a newline: labels, codecs, languages and kinds are tokens.
            tags: tags(&u.report.files, u.report.v, fixes).join("\n"),
        });
    }
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut sp = conn.begin().await?;
    match upsert(&mut sp, worker, &rows).await {
        Ok(stored) => {
            sp.commit().await?;
            return Ok(stored);
        }
        Err(e) if row_level(&e) => sp.rollback().await?,
        Err(e) => return Err(e),
    }
    // One of them is refused by the database: the others are stored all the same (D110).
    let mut stored = Vec::new();
    for row in &rows {
        let mut sp = conn.begin().await?;
        match upsert(&mut sp, worker, std::slice::from_ref(row)).await {
            Ok(one) => {
                sp.commit().await?;
                stored.extend(one);
            }
            Err(e) if row_level(&e) => {
                sp.rollback().await?;
                tracing::warn!("worker probe: row skipped: {}", error_class(&e));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(stored)
}

/// A stored probe is only replaced by one of a newer version, or by one of the same version that
/// verified at least as many files.
async fn upsert(conn: &mut PgConnection, worker: &str, rows: &[Row<'_>]) -> sqlx::Result<Vec<i64>> {
    fn col<'a, T>(rows: &'a [Row<'a>], f: impl Fn(&'a Row<'a>) -> T) -> Vec<T> {
        rows.iter().map(f).collect()
    }
    let small = |n: usize| i16::try_from(n).unwrap_or(i16::MAX);
    sqlx::query_scalar(
        r#"
        INSERT INTO probes AS p (torrent_id, bytes_in, probe_version, files_probed, files_verified,
                                 status, supplied_by, tags, files)
        SELECT id, bytes_in, version, probed, verified, status, $1, string_to_array(tags, E'\n'), files
        FROM unnest($2, $3, $4, $5, $6, $7, $8, $9)
          AS u(id, bytes_in, version, probed, verified, status, tags, files)
        ORDER BY id
        ON CONFLICT (torrent_id) DO UPDATE SET probed_at = now(), bytes_in = EXCLUDED.bytes_in,
            probe_version = EXCLUDED.probe_version, files_probed = EXCLUDED.files_probed,
            files_verified = EXCLUDED.files_verified, status = EXCLUDED.status,
            supplied_by = EXCLUDED.supplied_by, tags = EXCLUDED.tags, files = EXCLUDED.files
        WHERE EXCLUDED.probe_version > p.probe_version
           OR (EXCLUDED.probe_version = p.probe_version
               AND EXCLUDED.files_verified >= p.files_verified)
        RETURNING torrent_id
        "#,
    )
    .bind(worker)
    .bind(col(rows, |r| r.id))
    .bind(col(rows, |r| {
        i32::try_from(r.report.bytes_in).unwrap_or(i32::MAX)
    }))
    .bind(col(rows, |r| r.report.v as i16))
    .bind(col(rows, |r| small(r.report.files.len())))
    .bind(col(rows, |r| {
        small(r.report.files.iter().filter(|f| f.verified).count())
    }))
    .bind(col(rows, |r| r.report.status.as_str()))
    .bind(col(rows, |r| r.tags.as_str()))
    .bind(col(rows, |r| Json(&r.report.files)))
    .fetch_all(conn)
    .await
}

/// A probe of an old database, for [`insert_old`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct OldProbe {
    pub infohash: InfoHash,
    pub probed: i64,
    pub bytes_in: i32,
    pub version: i16,
    pub files_probed: i16,
    pub files_verified: i16,
    pub status: String,
    pub supplied_by: Option<String>,
    pub files: Vec<ProbeFile>,
}

/// Store probes of an old database (import) with their own dates, for the torrents that have a dict. The
/// tags are computed again, with the corrections, which must be there already. One that is there stays.
pub async fn insert_old(conn: &mut PgConnection, probes: &[OldProbe]) -> sqlx::Result<()> {
    let hashes: Vec<InfoHash> = probes.iter().map(|p| p.infohash).collect();
    let fixes = corrections::load(&mut *conn, &hashes).await?;
    let tags: Vec<String> = (probes.iter())
        .map(|p| {
            let fixes = fixes.get(&p.infohash).map_or(&[][..], Vec::as_slice);
            tags(&p.files, u16::try_from(p.version).unwrap_or(0), fixes).join("\n")
        })
        .collect();
    sqlx::query(
        r#"
        INSERT INTO probes (torrent_id, probed_at, bytes_in, probe_version, files_probed,
                            files_verified, status, supplied_by, tags, files)
        SELECT t.id, to_timestamp(u.probed), u.bytes_in, u.version, u.files_probed,
               u.files_verified, u.status, u.supplied_by, string_to_array(u.tags, E'\n'), u.files
        FROM ROWS FROM (jsonb_to_recordset($1) AS (infohash text, probed bigint, bytes_in integer,
                 version smallint, files_probed smallint, files_verified smallint, status text,
                 supplied_by text, files jsonb), unnest($2::text[]))
             AS u(infohash, probed, bytes_in, version, files_probed, files_verified, status,
                  supplied_by, files, tags)
        JOIN torrents t ON t.infohash = decode(u.infohash, 'hex') AND t.fetched_at IS NOT NULL
        ORDER BY t.id
        ON CONFLICT (torrent_id) DO NOTHING
        "#,
    )
    .bind(Json(probes))
    .bind(tags)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(FromRow)]
struct Stored {
    probe_version: i16,
    probed_at: Ts,
    status: String,
    files_probed: i16,
    files_verified: i16,
    files: Json<Vec<ProbeFile>>,
    title: Option<String>,
    paths: Option<String>,
    sizes: Option<Vec<Option<i64>>>,
}

/// The probe of a torrent for its detail page, corrections applied. `shown` is the file list of that
/// page, a listing's or the dict's: indexes point into it, paths come from it, and files that are
/// not in it are left out. None: never probed.
pub async fn probe_for(
    pool: &PgPool,
    infohash: InfoHash,
    shown: &[TorrentFile],
) -> sqlx::Result<Option<ProbeInfo>> {
    let row: Option<Stored> = sqlx::query_as(
        "SELECT p.probe_version, p.probed_at, p.status, p.files_probed, p.files_verified, p.files,
                t.title, f.paths, f.sizes
         FROM torrents t JOIN probes p ON p.torrent_id = t.id
         LEFT JOIN torrent_files f ON f.torrent_id = t.id AND f.variant = 0
         WHERE t.infohash = $1",
    )
    .bind(infohash)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let fixes = corrections::load(pool, &[infohash])
        .await?
        .remove(&infohash)
        .unwrap_or_default();
    let version = u16::try_from(row.probe_version).unwrap_or(0);
    let (effective, unplaced) = apply(&row.files.0, version, &fixes);
    let title = row.title.unwrap_or_default();
    let dict = files::decode(
        &row.paths.unwrap_or_default(),
        &row.sizes.unwrap_or_default(),
    );
    let place = |i: u32| shown_index(&title, &dict, shown, i as usize);
    let path = |i: u32| {
        place(i)
            .and_then(|at| shown.get(at))
            .or_else(|| dict.get(i as usize))
            .map_or(String::new(), |f| f.path.clone())
    };
    Ok(Some(ProbeInfo {
        version,
        probed_at: row.probed_at.0,
        status: row.status,
        verified: row.files_probed > 0 && row.files_verified == row.files_probed,
        unplaced: unplaced
            .into_iter()
            .map(|u| u.info(path(u.fix.file_i)))
            .collect(),
        files: effective
            .into_iter()
            .filter_map(|f| {
                let at = place(f.i)?;
                Some(ProbeFileInfo {
                    index: u32::try_from(at).ok()?,
                    dht_index: f.i,
                    path: shown[at].path.clone(),
                    size: f.size,
                    description: sniff::label::info(&f.label)
                        .map_or(String::new(), |l| l.description.to_string()),
                    label: f.label,
                    confidence: f.confidence,
                    verified: f.verified,
                    flags: f.flags,
                    game: f.game,
                    video: f.video,
                })
            })
            .collect(),
    }))
}
