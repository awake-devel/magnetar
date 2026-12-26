//! The signed events, through the ingest of today: it verifies, screens and parses them again. No column
//! is mapped by hand.

use std::collections::HashMap;

use futures::TryStreamExt;
use magnetar_core::hash::Key32;
use magnetar_core::ingest::{IngestOutcome, PAGE_EVENTS, pages};
use magnetar_core::model::{KIND_TORRENT, RawEvent, Rejection};
use sqlx::PgConnection;

use super::{Import, Progress, hub};
use crate::db::cpu;
use crate::db::nostr::ingest::ingest_page;

pub(super) const NAME: &str = "import.events";

/// Torrents first, because a comment needs its torrent; then as they were stored, because the first
/// listing names a torrent.
type Arrived = (bool, i64, Key32);

async fn order(old: &mut PgConnection) -> sqlx::Result<Vec<Arrived>> {
    let mut rows =
        sqlx::query_as::<_, (String, i32, i64)>("SELECT id, kind, received_at FROM events")
            .fetch(old);
    let mut all = Vec::new();
    while let Some((id, kind, at)) = rows.try_next().await? {
        // An id that is none is no event either: the check says so.
        if let Ok(id) = id.parse() {
            let at = at.clamp(0, 4_102_444_800);
            all.push((kind != i32::from(KIND_TORRENT), at, id));
        }
    }
    all.sort_unstable();
    Ok(all)
}

fn key((other, at, id): &Arrived) -> String {
    format!("{} {at:010} {id}", u8::from(*other))
}

pub(super) async fn run(imp: &Import, old: &mut PgConnection) -> sqlx::Result<()> {
    let Some(mut place) = imp.place(NAME).await? else {
        return Ok(());
    };
    let all = order(old).await?;
    let from = match &place.after {
        Some(after) => all.partition_point(|e| key(e) <= *after),
        None => 0,
    };
    let mut progress = Progress::new("events", all.len(), from);
    for chunk in all[from..].chunks(imp.opts.batch.min(PAGE_EVENTS)) {
        let ids: Vec<String> = chunk.iter().map(|(_, _, id)| id.to_string()).collect();
        let raws: Vec<(String, String)> =
            sqlx::query_as("SELECT id, raw FROM events WHERE id = ANY($1::text[])")
                .bind(&ids)
                .fetch_all(&mut *old)
                .await?;
        let events: Vec<RawEvent> = cpu(|| {
            let raws: HashMap<String, String> = raws.into_iter().collect();
            (ids.iter().filter_map(|id| raws.get(id)))
                .filter_map(|raw| RawEvent::from_json(raw).ok())
                .collect()
        });
        for page in pages(&events) {
            let done = ingest_page(&imp.pool, page, magnetar_core::now(), &|| ()).await?;
            for (e, outcome) in page.iter().zip(done) {
                if outcome == IngestOutcome::Rejected(Rejection::Unstorable) {
                    place.refused.push(e.id.clone());
                }
            }
        }
        // The old moment of arrival. After the page, so a kill in between leaves it to the next run,
        // which gets the page as duplicates.
        sqlx::query(
            "UPDATE events e SET received_at = to_timestamp(u.at) FROM unnest($1, $2) AS u(id, at)
             WHERE e.id = u.id AND e.received_at <> to_timestamp(u.at)",
        )
        .bind(chunk.iter().map(|(_, _, id)| *id).collect::<Vec<_>>())
        .bind(chunk.iter().map(|(_, at, _)| *at).collect::<Vec<_>>())
        .execute(&imp.pool)
        .await?;
        place.after = chunk.last().map(key);
        place.done += chunk.len() as u64;
        imp.save(&imp.pool, NAME, &place).await?;
        progress.add(chunk.len());
        imp.pause().await;
    }
    let empty = hub::remove_empty(&imp.pool).await?;
    if empty > 0 {
        tracing::info!("import: {empty} torrents left out, all their events were refused");
    }
    imp.finish(&imp.pool, NAME, &place).await
}
