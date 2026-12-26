//! Track corrections of the owner (D128 to D130): `probe_corrections`, a `[user]` table keyed by
//! infohash. Where a correction applies, and what a request may say, is [`crate::probe_fix`]. These
//! functions run on the `user` pool.

use std::collections::HashMap;

use magnetar_core::api::{ProbeCorrectionRequest, ProbeCorrectionStats};
use magnetar_core::hash::InfoHash;
use magnetar_core::model::ProbeFile;
use sqlx::postgres::PgArguments;
use sqlx::query::Query;
use sqlx::types::Json;
use sqlx::{FromRow, PgConnection, PgExecutor, PgPool, Postgres};

use super::super::pools::begin_write;
use super::super::types::Ts;
use crate::probe_fix::{FixError, NewFix, Snapshot, StoredFix, Track, Write, accuracy, plan};

#[derive(FromRow)]
struct Row {
    infohash: InfoHash,
    id: i64,
    file_i: i32,
    track: String,
    pos: Option<i16>,
    removed: bool,
    set_lang: bool,
    lang: Option<String>,
    set_kinds: bool,
    kinds: Vec<String>,
    set_name: bool,
    name: Option<String>,
    detected: Json<Snapshot>,
    device: String,
    created_at: Ts,
    updated_at: Ts,
}

impl Row {
    fn fix(self) -> Option<StoredFix> {
        Some(StoredFix {
            id: self.id,
            file_i: u32::try_from(self.file_i).ok()?,
            track: Track::parse(&self.track)?,
            pos: self.pos.and_then(|p| u16::try_from(p).ok()),
            removed: self.removed,
            set_lang: self.set_lang,
            lang: self.lang,
            set_kinds: self.set_kinds,
            kinds: self.kinds,
            set_name: self.set_name,
            name: self.name,
            detected: self.detected.0,
            device: self.device,
            created_at: self.created_at.0,
            updated_at: self.updated_at.0,
        })
    }
}

/// The corrections of these torrents, newest first. A torrent without any is left out.
pub async fn load(
    ex: impl PgExecutor<'_>,
    hashes: &[InfoHash],
) -> sqlx::Result<HashMap<InfoHash, Vec<StoredFix>>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT * FROM probe_corrections WHERE infohash = ANY ($1)
         ORDER BY updated_at DESC, id DESC",
    )
    .bind(hashes)
    .fetch_all(ex)
    .await?;
    let mut out: HashMap<InfoHash, Vec<StoredFix>> = HashMap::new();
    for r in rows {
        let infohash = r.infohash;
        if let Some(f) = r.fix() {
            out.entry(infohash).or_default().push(f);
        }
    }
    Ok(out)
}

/// The probe that a correction is about.
struct Probed {
    id: i64,
    version: u16,
    files: Vec<ProbeFile>,
}

/// Lock the torrent, then read its probe: the lock may have waited for an upload (rule 21b).
async fn lock_probe(conn: &mut PgConnection, infohash: InfoHash) -> Result<Probed, FixError> {
    let id: Option<i64> =
        sqlx::query_scalar("SELECT id FROM torrents WHERE infohash = $1 FOR NO KEY UPDATE")
            .bind(infohash)
            .fetch_optional(&mut *conn)
            .await?;
    let id = id.ok_or_else(|| FixError::NotFound("unknown infohash".into()))?;
    let row: Option<(i16, Json<Vec<ProbeFile>>)> =
        sqlx::query_as("SELECT probe_version, files FROM probes WHERE torrent_id = $1")
            .bind(id)
            .fetch_optional(conn)
            .await?;
    let (version, files) =
        row.ok_or_else(|| FixError::NotFound("no probe for this torrent".into()))?;
    Ok(Probed {
        id,
        version: u16::try_from(version).unwrap_or(0),
        files: files.0,
    })
}

/// Write the tags again if the corrections change them. Otherwise the search index hears nothing.
async fn retag(conn: &mut PgConnection, infohash: InfoHash, p: &Probed) -> sqlx::Result<()> {
    let fixes = load(&mut *conn, &[infohash]).await?;
    let fixes = fixes.get(&infohash).map_or(&[][..], Vec::as_slice);
    sqlx::query("UPDATE probes SET tags = $2 WHERE torrent_id = $1 AND tags IS DISTINCT FROM $2")
        .bind(p.id)
        .bind(super::tags(&p.files, p.version, fixes))
        .execute(conn)
        .await?;
    Ok(())
}

/// `POST /api/v1/torrents/{infohash}/probe/corrections`: every item or none.
pub async fn correct(
    pool: &PgPool,
    infohash: InfoHash,
    req: &ProbeCorrectionRequest,
) -> Result<(), FixError> {
    let mut tx = begin_write(pool).await?;
    let probed = lock_probe(&mut tx, infohash).await?;
    let fixes = load(&mut *tx, &[infohash])
        .await?
        .remove(&infohash)
        .unwrap_or_default();
    let plan = plan(req, &probed.files, probed.version, &fixes)?;
    let (mut new, mut ids, mut edits) = (Vec::new(), Vec::new(), Vec::new());
    for w in &plan.writes {
        match w {
            Write::Insert(f) => new.push(f),
            Write::Update(id, f) => {
                ids.push(*id);
                edits.push(f);
            }
        }
    }
    if !new.is_empty() {
        // In the order of the request: added tracks are shown in the order of their ids.
        bind(sqlx::query(INSERT), &new)
            .bind(infohash)
            .bind(&plan.device)
            .execute(&mut *tx)
            .await?;
    }
    if !edits.is_empty() {
        bind(sqlx::query(UPDATE), &edits)
            .bind(infohash)
            .bind(&plan.device)
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
    }
    retag(&mut tx, infohash, &probed).await?;
    tx.commit().await?;
    Ok(())
}

const INSERT: &str = "
    INSERT INTO probe_corrections (file_i, track, pos, removed, set_lang, lang, set_kinds, kinds,
                                   set_name, name, detected, infohash, device)
    SELECT file_i, track, pos, removed, set_lang, lang, set_kinds, string_to_array(kinds, ','),
           set_name, name, detected, $12, $13
    FROM unnest($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) WITH ORDINALITY
      AS u(file_i, track, pos, removed, set_lang, lang, set_kinds, kinds, set_name, name, detected, n)
    ORDER BY n";

/// The rows need no lock of their own: whoever writes them holds the torrent.
const UPDATE: &str = "
    UPDATE probe_corrections c SET file_i = u.file_i, track = u.track, pos = u.pos,
        removed = u.removed, set_lang = u.set_lang, lang = u.lang, set_kinds = u.set_kinds,
        kinds = string_to_array(u.kinds, ','), set_name = u.set_name, name = u.name,
        detected = u.detected, device = $13, updated_at = now()
    FROM unnest($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $14)
      AS u(file_i, track, pos, removed, set_lang, lang, set_kinds, kinds, set_name, name, detected, id)
    WHERE c.id = u.id AND c.infohash = $12";

type PgQuery<'q> = Query<'q, Postgres, PgArguments>;

/// $1 to $11 of [`INSERT`] and [`UPDATE`]. No kind holds a comma (closed lists).
fn bind<'q>(q: PgQuery<'q>, fixes: &[&'q NewFix]) -> PgQuery<'q> {
    fn col<'q, T>(fixes: &[&'q NewFix], f: impl Fn(&'q NewFix) -> T) -> Vec<T> {
        fixes.iter().map(|x| f(x)).collect()
    }
    q.bind(col(fixes, |f| i32::try_from(f.file_i).unwrap_or(i32::MAX)))
        .bind(col(fixes, |f| f.track.as_str()))
        .bind(col(fixes, |f| {
            f.pos.map(|p| i16::try_from(p).unwrap_or(i16::MAX))
        }))
        .bind(col(fixes, |f| f.removed))
        .bind(col(fixes, |f| f.set_lang))
        .bind(col(fixes, |f| f.lang.as_deref()))
        .bind(col(fixes, |f| f.set_kinds))
        .bind(col(fixes, |f| f.kinds.join(",")))
        .bind(col(fixes, |f| f.set_name))
        .bind(col(fixes, |f| f.name.as_deref()))
        .bind(col(fixes, |f| Json(&f.detected)))
}

/// `DELETE /api/v1/torrents/{infohash}/probe/corrections/{id}`: back to the detection.
pub async fn remove(pool: &PgPool, infohash: InfoHash, id: i64) -> Result<(), FixError> {
    let mut tx = begin_write(pool).await?;
    let probed = lock_probe(&mut tx, infohash).await?;
    let gone = sqlx::query("DELETE FROM probe_corrections WHERE infohash = $1 AND id = $2")
        .bind(infohash)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if gone == 0 {
        return Err(FixError::NotFound(format!(
            "no correction {id} on this torrent"
        )));
    }
    retag(&mut tx, infohash, &probed).await?;
    tx.commit().await?;
    Ok(())
}

/// How often the detector was right (`StatsResponse.probe_corrections`): reads the whole table,
/// which one owner fills by hand.
pub async fn stats(pool: &PgPool) -> sqlx::Result<ProbeCorrectionStats> {
    let rows: Vec<Row> = sqlx::query_as("SELECT * FROM probe_corrections")
        .fetch_all(pool)
        .await?;
    let fixes: Vec<StoredFix> = rows.into_iter().filter_map(Row::fix).collect();
    Ok(accuracy(&fixes, magnetar_core::now()))
}
