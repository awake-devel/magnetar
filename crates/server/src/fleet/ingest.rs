//! DHT side of the worker endpoints (D97): triage against the fleet-wide `dht_seen`, and
//! uploads of what workers fetched. Nothing a worker says about a torrent's content is
//! trusted: an uploaded info dict is hashed again against the infohash it was triaged under,
//! then classified and screened by the server's own classifier and blocklist (exactly
//! [`persist::persist`], the one writer of fetched dicts). The protocol has no field for a
//! category or a verdict on a dict. Nothing here logs a name.
//!
//! D113: every upload item (dict or status report) must be for a hash the uploading worker
//! holds: queued in `dht_seen` with `holder` = that worker (set by its own triage). Anything
//! else is ignored, so a worker cannot upload for, finalise or block hashes another worker or
//! the server holds (a holder changes only an hour after the row was due). It *can* triage hashes
//! itself and then upload dicts it made up for them: that is bounded by the hourly triage cap
//! and traced by `torrents.supplied_by` (docs/WORKERS.md §7). A worker's block report
//! blocks only the sighted hash (origin `worker`, never stops Nostr ingest); its claimed hybrid
//! SHA-1 is dropped.
//!
//! D118: a hash leased to the worker for probe backfill (`probe_queue`, its lease not answered
//! yet) counts as held too. Its dict is stored like a triaged one, but also when the infohash is
//! known from Nostr (the backfill's point: Nostr-only torrents get their dict); a dict that is
//! stored already is never rewritten. Its status reports and block reports only close or
//! postpone the lease ([`probes::finish`]): they never touch `dht_seen` and a worker's block
//! report does not block a hash it was leased for probing.
//!
//! D117: a dict item may carry the worker's header probe. It is checked against the dict it
//! came with ([`Upload::read`]) and stored after the dicts of the upload are committed, only for
//! a torrent that has its dict and is not blocked; a refused probe (`probe_rejected`) never
//! costs its dict.
//!
//! An upload is written to its end once its body is read, whether its worker still waits or not
//! ([`super::to_the_end`]). A worker that got no answer sends the same one again, which finds the
//! hashes no longer held.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use magnetar_core::dht::Via;
use magnetar_core::hash::InfoHash;
use magnetar_core::metainfo::{FetchFailure, InfoError, Outcome, PeerError, outcome_from_raw};
use serde_json::value::RawValue;
use sqlx::PgPool;

use super::proto::*;
use super::{
    ApiResult, MAX_RESULTS, MAX_TRIAGE, UploadPermit, WorkerName, count, json, store_err,
    to_the_end, upload_body,
};
use crate::api::{ApiError, AppState};
use crate::crawlmap::{Layer, Metric};
use crate::db::errors::{error_class, may_pass_later};
use crate::db::persist::{self, End, FetchResult};
use crate::db::probes::queue::{self, Answer};
use crate::db::probes::{self, Finished, Upload};
use crate::db::torrents::Supply;
use crate::db::triage::{self, For, Sighting};
use crate::geo::{GeoCode, GeoMode};

/// Tries of [`finish`]. Each may first wait 5 s for a connection, and as long for a lock.
const FINISH_TRIES: u32 = 3;
/// Pause between them, for what fails at once: a connection that was lost, a deadlock.
const FINISH_PAUSE: Duration = Duration::from_secs(1);

/// Index of a route in `RouteTriple` order: sample, get_peers, announce.
pub fn route_index(v: Via) -> usize {
    match v {
        Via::Sample => 0,
        Via::GetPeers => 1,
        Via::Announce => 2,
    }
}

pub fn via_of(s: &str) -> Via {
    match s {
        "announce" => Via::Announce,
        "get_peers" => Via::GetPeers,
        _ => Via::Sample,
    }
}

pub async fn triage(
    State(st): State<AppState>,
    Extension(WorkerName(name)): Extension<WorkerName>,
    body: Result<Json<TriageRequest>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Json<TriageResponse>> {
    let r = json(body)?;
    if r.items.len() > MAX_TRIAGE {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!("at most {MAX_TRIAGE} hashes per triage"),
        ));
    }
    let counting = st.crawlmap.mode() != GeoMode::Off;
    let mut batch: Vec<Sighting> = Vec::with_capacity(r.items.len());
    let mut by_route = [0u64; 3];
    for i in &r.items {
        let Ok(hash) = i.h.parse::<InfoHash>() else {
            continue;
        };
        let via = via_of(&i.via);
        by_route[route_index(via)] += 1;
        // D105: the worker resolved the node to codes; counted as `hashes` below.
        let geo = (counting && (i.cc.is_some() || i.asn.is_some()))
            .then(|| GeoCode::from_parts(i.cc.as_deref(), i.asn));
        batch.push(Sighting { hash, via, geo });
    }
    let now = magnetar_core::now();
    let crawl = &st.store.pools().crawl;
    // D113: at most `triage_new_per_hour` new hashes per worker (a token holder chooses what
    // it triages, and every new hash it is handed can be filled with a dict of its own).
    let reserved = st.fleet.reserve_new(&name, batch.len(), now);
    let by = For {
        worker: Some(&name),
        fetch_known: st.fleet.config().fetch_known,
        new_limit: reserved.map(|n| n as u64),
    };
    let res = triage::triage(crawl, &batch, by).await;
    if let Some(n) = reserved {
        let used = res.as_ref().map_or(0, |o| o.fresh as usize);
        st.fleet.refund_new(&name, n.saturating_sub(used));
    }
    let mut o = res.map_err(store_err)?;
    if r.retry {
        // The answer to the first try was lost: the hashes it queued are this worker's, not due
        // for anyone, and would wait for their lease to end.
        let hashes: Vec<InfoHash> = batch.iter().map(|s| s.hash).collect();
        let mut again = triage::held(crawl, &name, &hashes)
            .await
            .map_err(store_err)?;
        for h in &o.queued {
            again.remove(h);
        }
        o.queued.extend(again);
    }
    // Only now: a worker sends a failed request again until it is answered, and each try would
    // count. (An answer lost on its way is still counted twice.)
    for c in batch.iter().filter_map(|s| s.geo) {
        st.crawlmap.add(Layer::Dht, Metric::Hashes, c, 1);
    }
    st.crawlmap.add_upload(&r.geo_nodes, &r.as_names);
    if o.capped > 0 && st.fleet.note_capped(&name, o.capped, now) {
        tracing::warn!(
            worker = %name,
            capped = o.capped,
            per_hour = st.fleet.config().triage_new_per_hour,
            "worker triage: new hashes over MAGNETAR_WORKER_TRIAGE_NEW_PER_HOUR, not queued"
        );
    }
    st.fleet.with(&name, |e| {
        e.triaged += batch.len() as u64;
        e.queued += o.queued.len() as u64;
        for (t, n) in e.triaged_by_route.iter_mut().zip(by_route) {
            *t += n;
        }
    });
    Ok(Json(TriageResponse {
        fetch: o.queued.iter().map(InfoHash::to_string).collect(),
        blocked: count(o.blocked),
        known: count(o.known),
        capped: count(o.capped),
    }))
}

/// One upload item for a hash the worker holds, decoded.
struct Parsed {
    h: InfoHash,
    /// Held through a probe-backfill lease (D118), not a triage.
    backfill: bool,
    via: Via,
    peers: usize,
    kind: Kind,
    /// The worker's header probe (D117), only on a dict item. Not decoded yet.
    probe: Option<Box<RawValue>>,
}

enum Kind {
    /// Raw info dict, verified next (emptied once verified).
    Dict(Vec<u8>),
    /// The worker's own block list stopped it: the version of its rules. Recorded under origin
    /// `worker` (D113), so what a worker's word blocked can be told apart, and cleared, if its
    /// token leaks. The claimed hybrid SHA-1 is not used: the server never saw the dict, and the
    /// claim let a worker block any hash, even one queued by someone else; a hybrid sighted under
    /// its v1 is fetched and screened on its own.
    Block(i16),
    Report(Result<Outcome, FetchFailure>),
}

fn failure(code: &str) -> Option<FetchFailure> {
    let f = |error, peers_tried, skipped| FetchFailure {
        error,
        oversize: false,
        peers_tried,
        skipped,
    };
    Some(match code {
        "no_peers" => f(PeerError::Filtered, 0, 0),
        "fake_peers" => f(PeerError::Filtered, 0, 1),
        "not_tried" => f(PeerError::NotTried, 0, 0),
        c => f(PeerError::from_code(c)?, 1, 0),
    })
}

/// One upload: verify, then write through the one writer of fetched dicts.
pub async fn dht_results(
    State(st): State<AppState>,
    Extension(WorkerName(name)): Extension<WorkerName>,
    Extension(permit): Extension<Arc<UploadPermit>>,
    req: Request,
) -> ApiResult<Json<DhtAck>> {
    let r = upload_body(&st, req).await?;
    to_the_end(permit, store_results(st, name, r)).await
}

async fn store_results(st: AppState, name: String, r: SentResults) -> ApiResult<Json<DhtAck>> {
    if r.items.len() > MAX_RESULTS {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!("at most {MAX_RESULTS} results per upload"),
        ));
    }
    let crawl = &st.store.pools().crawl;
    let fleet = st.fleet.clone();
    let crawlmap = st.crawlmap.clone();
    let cfg = fleet.config();
    let now = magnetar_core::now();
    let mut ack = DhtAck::default();
    // No hello on record (a restarted server, D146): the worker's limit is unknown, so its
    // oversize reports are never final; the hash is retried, by a worker with room if needed.
    let worker_max = fleet.with(&name, |e| e.hello.as_ref().map_or(0, |h| h.metadata_max));

    // Only hashes this worker holds (D113); the rest is ignored before any decoding. Each hash
    // counts once: the first item for it that decodes and verifies, so a malformed copy does
    // not shadow a good one later in the same upload.
    let sighted: Vec<InfoHash> = r
        .items
        .iter()
        .filter_map(|it| it.sighted.parse().ok())
        .collect();
    let mine = triage::held(crawl, &name, &sighted)
        .await
        .map_err(store_err)?;
    // D118: or leased to it for probe backfill.
    let others: Vec<InfoHash> = sighted
        .iter()
        .filter(|h| !mine.contains(*h))
        .copied()
        .collect();
    let leased = queue::held(crawl, &name, &others)
        .await
        .map_err(store_err)?;

    // Decode first (base64, status codes); dicts are verified together off the async threads.
    let mut items: Vec<Parsed> = Vec::new();
    // Hashes already settled by a valid status report: a later dict for them is not verified.
    let mut reported: HashSet<InfoHash> = HashSet::new();
    for it in r.items {
        let Ok(h) = it.sighted.parse::<InfoHash>() else {
            ack.rejected += 1;
            continue;
        };
        let backfill = !mine.contains(&h) && leased.contains(&h);
        if !(mine.contains(&h) || backfill) || reported.contains(&h) {
            ack.ignored += 1;
            continue;
        }
        let via = via_of(&it.via);
        let peers = it.peers_seen as usize;
        let probe = it.probe;
        if probe.is_some() && !matches!(it.outcome, DhtOutcome::Metadata { .. }) {
            // A probe only travels with the dict it was read for (D117).
            ack.probe_rejected += 1;
        }
        let kind = match it.outcome {
            DhtOutcome::Metadata { raw } => match data_encoding::BASE64.decode(raw.as_bytes()) {
                Ok(b) => Kind::Dict(b),
                Err(_) => {
                    ack.rejected += 1;
                    continue;
                }
            },
            DhtOutcome::Blocked { rule_version, .. } => Kind::Block(rule_version),
            DhtOutcome::Private => Kind::Report(Ok(Outcome::Private)),
            DhtOutcome::V2Only => Kind::Report(Ok(Outcome::V2Only)),
            DhtOutcome::Invalid { code } => match InfoError::from_code(&code) {
                Some(e) => Kind::Report(Ok(Outcome::Invalid(e))),
                None => {
                    ack.rejected += 1;
                    continue;
                }
            },
            // Final only when the worker's limit is at least the server's: a smaller worker
            // leaves the torrent to someone with room (normal backoff, retried later).
            DhtOutcome::Oversize => Kind::Report(Err(FetchFailure {
                error: PeerError::Oversize,
                oversize: worker_max >= cfg.metadata_max as u64,
                peers_tried: 1,
                skipped: 0,
            })),
            DhtOutcome::Failed { code } => match failure(&code) {
                Some(f) => Kind::Report(Err(f)),
                None => {
                    ack.rejected += 1;
                    continue;
                }
            },
        };
        if !matches!(kind, Kind::Dict(_)) {
            reported.insert(h);
        }
        let probe = probe.filter(|_| matches!(kind, Kind::Dict(_)));
        items.push(Parsed {
            h,
            backfill,
            via,
            peers,
            kind,
            probe,
        });
    }

    // Verify every decoded dict (an earlier bad copy must not hide a later good one).
    let mut verdicts = Vec::new();
    if items.iter().any(|p| matches!(p.kind, Kind::Dict(_))) {
        let _permit = fleet.verify.acquire().await.map_err(|_| {
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "internal", "shutting down")
        })?;
        let max = cfg.metadata_max;
        let (back, v) = tokio::task::spawn_blocking(move || {
            let v: Vec<_> = items
                .iter_mut()
                .map(|p| match &mut p.kind {
                    Kind::Dict(raw) => {
                        let o = outcome_from_raw(p.h.0, raw, max);
                        *raw = Vec::new();
                        Some(o)
                    }
                    _ => None,
                })
                .collect();
            (items, v)
        })
        .await
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "verify"))?;
        items = back;
        verdicts = v;
    }
    verdicts.resize_with(items.len(), || None);

    // D118: Nostr-only backfill hashes moderated since they were leased (checked again here).
    let bf_hashes: Vec<InfoHash> = items
        .iter()
        .filter(|p| p.backfill && matches!(p.kind, Kind::Dict(_)))
        .map(|p| p.h)
        .collect();
    let hidden = queue::moderated(crawl, &bf_hashes)
        .await
        .map_err(store_err)?;
    // The first valid item per hash wins; later ones are ignored.
    let mut results: Vec<FetchResult> = Vec::new();
    // Triaged hashes whose item is a status report: `applied` once it is written.
    let mut reports: HashSet<InfoHash> = HashSet::new();
    // D118: verified dicts of backfill leases, and the answer for each lease.
    let mut bf_results: Vec<FetchResult> = Vec::new();
    let mut answers: Vec<(InfoHash, Answer)> = Vec::new();
    let mut blocked: Vec<(InfoHash, i16)> = Vec::new();
    let mut done: HashSet<InfoHash> = HashSet::new();
    // D117: probes of verified dicts that passed the check against their dict.
    let mut uploads: Vec<Upload> = Vec::new();
    for (p, verdict) in items.into_iter().zip(verdicts) {
        if done.contains(&p.h) {
            ack.ignored += 1;
            continue;
        }
        if p.backfill {
            let answer = match (p.kind, verdict) {
                // Moderated since the lease (D118): no dict, no probe.
                (Kind::Dict(_), Some(Ok(Outcome::Ok(_)))) if hidden.contains(&p.h) => {
                    if p.probe.is_some() {
                        ack.probe_rejected += 1;
                    }
                    ack.applied += 1;
                    Answer::Moderated
                }
                (Kind::Dict(_), Some(Ok(Outcome::Ok(f)))) => {
                    // A refused probe closes the lease its way; the dict is stored all the same.
                    let answer = match p.probe.map(|report| Upload::read(&name, &f, &report)) {
                        Some(Ok(u)) => {
                            uploads.push(u);
                            Answer::Dict
                        }
                        Some(Err(refused)) => {
                            ack.probe_rejected += 1;
                            refused.answer()
                        }
                        None => Answer::Dict,
                    };
                    bf_results.push(FetchResult {
                        sighted: p.h,
                        via: Via::GetPeers,
                        peers_seen: p.peers,
                        end: End::Dict(f),
                    });
                    answer
                }
                (Kind::Dict(_), Some(Ok(o))) => {
                    if p.probe.is_some() {
                        ack.probe_rejected += 1;
                    }
                    ack.applied += 1;
                    Answer::Close(outcome_code(&Ok(o)))
                }
                (Kind::Dict(_), Some(Err(e))) => {
                    if p.probe.is_some() {
                        ack.probe_rejected += 1;
                    }
                    ack.rejected += 1;
                    tracing::warn!(
                        worker = %name,
                        infohash = %p.h,
                        "worker backfill upload refused: {e:?}"
                    );
                    continue;
                }
                (Kind::Dict(_), None) => unreachable!("every dict is verified"),
                // Its own blocklist stopped it: closed here, never blocked on its word.
                (Kind::Block(_), _) => {
                    ack.applied += 1;
                    Answer::Close("worker_blocked".into())
                }
                (Kind::Report(r), _) => {
                    ack.applied += 1;
                    match &r {
                        // Nobody was dialled: no try is counted.
                        Err(f) if f.not_tried() => Answer::NotTried,
                        // A failure, or an oversize report from a worker whose limit is below
                        // the server's (`oversize` false, as on a new find): another worker
                        // with more room gets it on a later lease.
                        Err(f) if !f.oversize => Answer::Retry(f.code().into()),
                        // D119: a worker older than D119 refuses private dicts; an updated
                        // worker probes them, so the lease is tried again later.
                        Ok(Outcome::Private) => Answer::Retry(outcome_code(&r)),
                        _ => Answer::Close(outcome_code(&r)),
                    }
                }
            };
            done.insert(p.h);
            answers.push((p.h, answer));
            continue;
        }
        let end = match (p.kind, verdict) {
            (Kind::Dict(_), Some(Ok(outcome))) => {
                match (p.probe, &outcome) {
                    (Some(report), Outcome::Ok(f)) => match Upload::read(&name, f, &report) {
                        Ok(u) => uploads.push(u),
                        Err(_) => ack.probe_rejected += 1,
                    },
                    (Some(_), _) => ack.probe_rejected += 1,
                    (None, _) => {}
                }
                End::from(Ok(outcome))
            }
            (Kind::Dict(_), Some(Err(e))) => {
                if p.probe.is_some() {
                    ack.probe_rejected += 1;
                }
                ack.rejected += 1;
                tracing::warn!(
                    worker = %name,
                    infohash = %p.h,
                    "worker upload refused: {e:?}"
                );
                continue;
            }
            (Kind::Dict(_), None) => unreachable!("every dict is verified"),
            (Kind::Block(v), _) => {
                done.insert(p.h);
                blocked.push((p.h, v));
                continue;
            }
            (Kind::Report(r), _) => {
                reports.insert(p.h);
                End::from(r)
            }
        };
        done.insert(p.h);
        results.push(FetchResult {
            sighted: p.h,
            via: p.via,
            peers_seen: p.peers,
            end,
        });
    }
    let verified = results
        .iter()
        .chain(&bf_results)
        .filter(|r| matches!(r.end, End::Dict(_)))
        .count() as u64;

    // Only those it still holds, looked at again under the lock of their rows.
    let worker_blocked = triage::worker_blocked(crawl, &name, &blocked)
        .await
        .map_err(store_err)?;
    ack.blocked += count(worker_blocked);
    ack.ignored += count((blocked.len() as u64).saturating_sub(worker_blocked));
    let screen = fleet.screen.as_deref();
    let mut stored = 0u64;
    // D113: each stored torrent records the worker that supplied it (`supplied_by`).
    let from = Supply {
        worker: Some(&name),
        fetch_known: cfg.fetch_known,
        backfill: false,
    };
    // Per batch: its blocks are committed, also when a later batch fails.
    let show_blocks = |o: &persist::Persisted| {
        if o.forgotten > 0 {
            st.store.wake_search_index();
        }
    };
    let written = async {
        for chunk in results.chunks(persist::BATCH_MAX) {
            let o = persist::persist(crawl, chunk, screen, from).await?;
            crawlmap.add_stored(&o.stored_geo);
            show_blocks(&o);
            stored += o.stored;
            ack.stored += count(o.stored);
            ack.not_new += count(o.not_new);
            ack.blocked += count(o.blocked);
            // A status counts once it is written: not when, between the look above and the write,
            // an earlier copy of this upload was stored or another worker took the hash over.
            // `late` holds such dicts too, so the reports are counted, not derived from it.
            ack.ignored += count(o.late.len() as u64);
            let written =
                |r: &&FetchResult| reports.contains(&r.sighted) && !o.late.contains(&r.sighted);
            ack.applied += count(chunk.iter().filter(written).count() as u64);
        }
        // D118: backfill dicts, stored also when the infohash is known from Nostr (a dict that is
        // there already is `not_new`, never rewritten). A new dict is not a discovery: counted in
        // `backfill_stored` only (not `stored`, the worker's `stored_total` or the DHT series).
        let from = Supply {
            backfill: true,
            ..from
        };
        for chunk in bf_results.chunks(persist::BATCH_MAX) {
            let o = persist::persist(crawl, chunk, screen, from).await?;
            show_blocks(&o);
            ack.backfill_stored += count(o.stored);
            ack.not_new += count(o.not_new);
            ack.blocked += count(o.blocked);
        }
        Ok(())
    }
    .await;
    // After the dicts are committed: the probes, and the leases this upload answers. A probe
    // of a new find also takes its torrent out of the backfill queue. When a batch of dicts failed
    // the upload comes again, but without the hashes of the batches before it, which are no longer
    // held: their probes are stored now. The leases wait for the dicts.
    let answers = if written.is_ok() { &answers[..] } else { &[] };
    let fin = finish(crawl, &name, &uploads, answers).await;
    written.map_err(store_err)?;
    let fin = fin.map_err(store_err)?;
    ack.probe_stored += fin.stored;
    ack.probe_rejected += fin.rejected;
    fleet.note_backfill(
        &name,
        u64::from(fin.queue.probed),
        u64::from(fin.queue.retried + fin.queue.closed),
    );
    let rejected = u64::from(ack.rejected);
    fleet.with(&name, |e| {
        e.metadata += verified;
        e.metadata_rate.add(now, verified);
        e.stored += stored;
        e.blocked += worker_blocked;
        e.rejected += rejected;
    });
    Ok(Json(ack))
}

/// [`probes::finish`], again after every failure that may pass (a lock, no free connection, a second
/// deadlock, a lost connection): the dicts are stored, so the same upload sent again would not bring
/// their probes. A probe that was stored after all, with only the answer lost, is stored again.
async fn finish(
    crawl: &PgPool,
    worker: &str,
    uploads: &[Upload],
    answers: &[(InfoHash, Answer)],
) -> sqlx::Result<Finished> {
    let mut tries = 1;
    loop {
        match probes::finish(crawl, worker, uploads, answers).await {
            Err(e) if may_pass_later(&e) && tries < FINISH_TRIES => {
                tries += 1;
                tokio::time::sleep(FINISH_PAUSE).await;
            }
            Err(e) => {
                // Here, because the caller answers with the failure of the dicts if there is one.
                tracing::warn!(
                    worker,
                    probes = uploads.len(),
                    "worker upload: probes not stored: {}",
                    error_class(&e)
                );
                return Err(e);
            }
            done => return done,
        }
    }
}

/// The code a status (or a verified but unstorable dict) is recorded under.
fn outcome_code(r: &Result<Outcome, FetchFailure>) -> String {
    match r {
        Ok(Outcome::Ok(_)) => "ok".into(),
        Ok(Outcome::Private) => "private".into(),
        Ok(Outcome::V2Only) => "v2_only".into(),
        Ok(Outcome::Invalid(e)) => e.code().into(),
        Err(f) => f.code().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// At a stop the pool is closed for good: nothing to wait for.
    #[tokio::test]
    async fn no_second_try_on_a_closed_pool() {
        let pool = PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap();
        pool.close().await;
        let started = std::time::Instant::now();
        let e = finish(&pool, "w1", &[], &[(InfoHash([1; 20]), Answer::NotTried)]).await;
        assert!(matches!(e, Err(sqlx::Error::PoolClosed)), "{e:?}");
        assert!(started.elapsed() < FINISH_PAUSE);
    }

    #[test]
    fn failure_codes_round_trip() {
        for code in [
            "no_peers",
            "fake_peers",
            "not_tried",
            "connect",
            "timeout",
            "hash_mismatch",
        ] {
            assert_eq!(failure(code).unwrap().code(), code);
        }
        assert!(failure("nonsense").is_none());
    }
}
