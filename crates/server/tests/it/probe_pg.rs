//! Header probes (D117, docs/PROBES.md) end to end on the database schema: results uploaded with
//! a dict are checked against the dict and stored only for torrents the server did not block (adult
//! included, D119); a refused probe never costs its dict; the detail API shows them with the
//! server's paths; deleting the dict removes them. Then an in-process worker on a fake DHT probes
//! loopback fake seeders (`core` tests' `fake_seeder`): the allowed and the adult torrent are probed
//! and stored, the blocklisted one never gets a block request, a peer that never unchokes costs
//! nothing but the probe. Needs MAGNETAR_TEST_DATABASE_URL (else SKIPPED). Loopback only.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use magnetar_core::dht::Dht;
use magnetar_core::hash::InfoHash;
use magnetar_core::model::{Category, ProbeFile, ProbeGame};
use magnetar_core::probe::ProbeConfig;
use magnetar_server::db::torrents::forget_dicts;
use magnetar_server::fleet::proto::*;
use magnetar_server::worker::{self};
use sqlx::PgPool;

use crate::common::fixtures::*;
use crate::common::fleet::*;
use crate::common::*;
use crate::db_probes::{store, upload as probe_of};
use crate::fake_seeder::{self as fs, Opts, Torrent, Unchoke};

/// `info()`'s single display file.
const SIZE: u64 = INFO_SIZE;

const PROBE_ROWS: &str = "SELECT count(*) FROM probes p JOIN torrents t ON t.id = p.torrent_id
                          WHERE t.infohash = $1";
const DICT_ROWS: &str =
    "SELECT count(*) FROM torrents WHERE infohash = $1 AND fetched_at IS NOT NULL";

/// Set a column of a torrent the fixtures stored, as another classifier would have.
async fn set_category(pool: &PgPool, h: [u8; 20], category: &str) {
    sqlx::query("UPDATE torrents SET category = $2 WHERE infohash = $1")
        .bind(InfoHash(h))
        .bind(category)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn uploaded_probes_are_checked_stored_and_shown() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, _) = spawn(&db.store, 900).await;
    let c1 = client(&base, W1);

    // A good probe: stored with the dict, shown with the server's own path.
    let plain = info("Probe.Film.2024.2160p", "0");
    let h = sha1(&plain);
    let ih = hex::encode(h);
    triage_one(&c1, h).await;
    let a = upload(
        &c1,
        vec![with_probe(h, &plain, report(vec![mkv_file(0, SIZE)]))],
    )
    .await;
    assert_eq!(
        (a.stored, a.probe_stored, a.probe_rejected),
        (1, 1, 0),
        "{a:?}"
    );
    let d = detail(&base, &ih).await;
    let p = &d["probe"];
    assert_eq!(p["status"], "ok");
    assert_eq!(p["verified"], true);
    let f = &p["files"][0];
    assert_eq!(f["path"], "Probe.Film.2024.2160p.mkv", "{d}");
    assert_eq!(f["label"], "video.mkv");
    assert_eq!(f["description"], "Matroska video");
    assert_eq!(f["video"]["video"][0]["codec"], "hevc");
    let (by, tags): (String, Vec<String>) = sqlx::query_as(
        "SELECT p.supplied_by, p.tags FROM probes p JOIN torrents t ON t.id = p.torrent_id
         WHERE t.infohash = $1",
    )
    .bind(InfoHash(h))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(by, "w1");
    assert!(tags.iter().any(|t| t == "r:2160p") && tags.iter().any(|t| t == "h:dolby_vision"));

    // Refused probes never cost their dict: wrong size, index past the server's list,
    // unknown label, an invalid game id.
    let bad = [
        report(vec![mkv_file(0, SIZE - 1)]),
        report(vec![mkv_file(1, SIZE)]),
        report(vec![ProbeFile {
            label: "video.trust_me".into(),
            ..mkv_file(0, SIZE)
        }]),
        report(vec![ProbeFile {
            label: "game.ps5.pkg".into(),
            video: None,
            game: Some(ProbeGame {
                platform: "ps5".into(),
                db_id: Some("'; DROP TABLE x".into()),
                ..Default::default()
            }),
            ..mkv_file(0, SIZE)
        }]),
    ];
    for (k, r) in bad.into_iter().enumerate() {
        let raw = info(&format!("Probe.Bad.{k}.2024.1080p"), "0");
        let hb = sha1(&raw);
        triage_one(&c1, hb).await;
        let a = upload(&c1, vec![with_probe(hb, &raw, r)]).await;
        assert_eq!(
            (a.stored, a.probe_stored, a.probe_rejected),
            (1, 0, 1),
            "{k}: {a:?}"
        );
        assert_eq!(count(pool, PROBE_ROWS, hb).await, 0);
        assert_eq!(count(pool, DICT_ROWS, hb).await, 1, "{k}: the dict");
    }

    // A probe on a status report, or for a hash this worker does not hold: not stored.
    let raw = info("Probe.Status.2024.1080p", "0");
    let hs = sha1(&raw);
    triage_one(&c1, hs).await;
    let a = upload(
        &c1,
        vec![DhtResult {
            outcome: DhtOutcome::Failed {
                code: "timeout".into(),
            },
            ..with_probe(hs, &raw, report(vec![mkv_file(0, SIZE)]))
        }],
    )
    .await;
    assert_eq!((a.applied, a.probe_rejected, a.probe_stored), (1, 1, 0));
    let raw = info("Probe.Unheld.2024.1080p", "0");
    let hu = sha1(&raw);
    let a = upload(
        &c1,
        vec![with_probe(hu, &raw, report(vec![mkv_file(0, SIZE)]))],
    )
    .await;
    assert_eq!((a.ignored, a.probe_stored), (1, 0));
    assert_eq!(count(pool, PROBE_ROWS, hu).await, 0);

    // D119: adult by the server's own classification is stored and shown like any other.
    let raw = info("Studio.XXX.Probe.Scene.2024.1080p", "0");
    let hx = sha1(&raw);
    triage_one(&c1, hx).await;
    let a = upload(
        &c1,
        vec![with_probe(hx, &raw, report(vec![mkv_file(0, SIZE)]))],
    )
    .await;
    assert_eq!(
        (a.stored, a.probe_stored, a.probe_rejected),
        (1, 1, 0),
        "{a:?}"
    );
    let d = detail(&base, &hex::encode(hx)).await;
    assert_eq!(d["summary"]["category"], "porn", "{d}");
    assert_eq!(d["probe"]["files"][0]["label"], "video.mkv", "{d}");

    // Blocked by the server's own screen: no probe row (the blocklist is unchanged).
    let raw = info("Probe.Zorblax.2024.1080p", "0");
    let hx = sha1(&raw);
    triage_one(&c1, hx).await;
    let a = upload(
        &c1,
        vec![with_probe(hx, &raw, report(vec![mkv_file(0, SIZE)]))],
    )
    .await;
    assert_eq!((a.probe_stored, a.probe_rejected), (0, 1), "{a:?}");
    assert_eq!(count(pool, PROBE_ROWS, hx).await, 0);

    // The owner's reclassifying of the torrent as adult keeps the probe shown (D119).
    set_category(pool, h, "porn").await;
    assert_eq!(
        detail(&base, &ih).await["probe"]["files"][0]["label"],
        "video.mkv"
    );
    // Forgetting the dict (a sweep, `forget-worker`) removes the probe.
    let id: i64 = sqlx::query_scalar("SELECT id FROM torrents WHERE infohash = $1")
        .bind(InfoHash(h))
        .fetch_one(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    forget_dicts(&mut tx, &[id]).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(count(pool, PROBE_ROWS, h).await, 0);
}

/// One in-process worker with probes on, on a fake DHT, four loopback seeders: an allowed
/// torrent and an adult one (probed, verified, stored and shown; D119), a blocklisted one
/// (never a block request), and one whose peer never unchokes (its dict is stored without a
/// probe).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_probes_only_what_it_may() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let (base, bodies) = spawn(&db.store, 900).await;

    let mut net = Vec::new();
    let mut boot = Vec::new();
    for i in 0..6u8 {
        let ip = Ipv4Addr::new(127, 0, 61, 10 + i);
        let (d, _rx) = Dht::start(fake_cfg(ip, boot.clone())).await.unwrap();
        let a = SocketAddrV4::new(ip, d.local_ports()[0]);
        if boot.len() < 2 {
            boot.push(a);
        }
        net.push((d, a));
    }
    let seeder_ip = Ipv4Addr::new(127, 0, 62, 1);
    let kib = 1024u64;
    let plain = Torrent::new(
        "x",
        vec![("Probe.Movie.2024.2160p.mkv", mkv(2_000_000))],
        256 * kib,
    );
    let adult = Torrent::new(
        "x",
        vec![("Studio.XXX.Probe.Scene.2024.1080p.mkv", mkv(2_000_000))],
        256 * kib,
    );
    let blocked = Torrent::new(
        "x",
        vec![("Probe.Show.Zorblax.2024.720p.mkv", mkv(2_000_000))],
        256 * kib,
    );
    let shy = Torrent::new(
        "x",
        vec![("Probe.Shy.2024.1080p.mkv", mkv(2_000_000))],
        256 * kib,
    );
    let mut seeders = HashMap::new();
    for (name, t, o) in [
        ("plain", &plain, Opts::default()),
        ("adult", &adult, Opts::default()),
        ("blocked", &blocked, Opts::default()),
        (
            "shy",
            &shy,
            Opts {
                unchoke: Unchoke::Never,
                ..Opts::default()
            },
        ),
    ] {
        seeders.insert(name, (t.hash, fs::start_at(seeder_ip, t.clone(), o).await));
    }
    let (client, _crx) = Dht::start(fake_cfg(seeder_ip, vec![net[0].1]))
        .await
        .unwrap();
    for (k, (h, sd)) in seeders.values().enumerate() {
        announce(&client, net[k % net.len()].1, *h, sd.addr.port()).await;
    }

    let mut o = opts(&base, W1, Some(worker_dht(vec![0])), None);
    o.probe = Some(ProbeConfig {
        // No pace in the test: fetches finishing together must not take each other's turn.
        per_min: 6_000_000,
        parallel: 4,
        unchoke_wait: Duration::from_secs(2),
        stall: Duration::from_secs(2),
        session: Duration::from_secs(8),
        second_peer_after: Duration::from_millis(300),
        upload_linger: Duration::from_millis(300),
        ..ProbeConfig::default()
    });
    let dir = o.state_dir.clone();
    let (_tx, stop) = tokio::sync::watch::channel(false);
    let r = worker::run(o, stop, Some(Duration::from_secs(18)), {
        // Bootstrap from every fake node: they start read-only (no external address
        // vote yet), so none of them lists the others.
        let all: Vec<SocketAddrV4> = net.iter().map(|(_, a)| *a).collect();
        let base = tweak(Ipv4Addr::new(127, 0, 63, 1), net[0].1);
        move |c: &mut magnetar_core::dht::EngineConfig| {
            base(c);
            c.bootstrap = all;
        }
    })
    .await
    .unwrap();
    client.shutdown().await;
    let rep = serde_json::to_string(&r).unwrap();
    assert!(r.error.is_none(), "{rep}");
    let ps = r.dht.as_ref().unwrap().probe.clone().expect("probe stats");

    let hex_of = |n: &str| hex::encode(seeders[n].0);
    let of = |n: &str| seeders[n].0;
    // The allowed torrent: probed from its peer, verified (256 KiB pieces), stored, shown.
    assert_eq!(count(pool, PROBE_ROWS, of("plain")).await, 1, "{rep}");
    let d = detail(&base, &hex_of("plain")).await;
    let f = &d["probe"]["files"][0];
    assert_eq!(f["label"], "video.mkv", "{d}");
    assert_eq!(f["verified"], true);
    assert_eq!(f["path"], "Probe.Movie.2024.2160p.mkv");
    assert_eq!(f["video"]["video"][0]["codec"], "hevc");
    assert!(seeders["plain"].1.log().requests > 0);
    // Adult (D119): probed, stored and shown like the plain one.
    assert_eq!(count(pool, PROBE_ROWS, of("adult")).await, 1, "{rep}");
    let d = detail(&base, &hex_of("adult")).await;
    assert_eq!(d["summary"]["category"], "porn", "{d}");
    assert_eq!(d["probe"]["files"][0]["label"], "video.mkv", "{d}");
    assert!(seeders["adult"].1.log().requests > 0);
    // Blocklisted: the probe never asked its peers for a block.
    let l = seeders["blocked"].1.log();
    assert_eq!(l.requests, 0, "blocked got block requests: {rep}");
    assert_eq!(count(pool, PROBE_ROWS, of("blocked")).await, 0);
    let skipped: HashMap<String, u64> = ps.skipped.iter().cloned().collect();
    assert!(!skipped.contains_key("adult"), "{rep}");
    assert!(skipped.get("blocklist").copied().unwrap_or(0) >= 1, "{rep}");
    // Never unchoked: no probe, but the dict is stored all the same.
    assert_eq!(count(pool, DICT_ROWS, of("shy")).await, 1, "{rep}");
    assert_eq!(count(pool, PROBE_ROWS, of("shy")).await, 0);
    assert!(ps.choked >= 1, "{rep}");
    assert_eq!(ps.uploaded, 0, "upload off: nothing served");
    // On the wire: probes only with dicts, never on the blocked hash-only report.
    for (path, body) in bodies.lock().unwrap().iter() {
        if path != DHT_RESULTS {
            continue;
        }
        let up: DhtResults = serde_json::from_slice(body).unwrap();
        for it in up.items {
            if it.probe.is_some() {
                assert!(matches!(it.outcome, DhtOutcome::Metadata { .. }));
                assert!(
                    it.sighted == hex_of("plain") || it.sighted == hex_of("adult"),
                    "{}",
                    it.sighted
                );
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// D119: adult (category `porn` or the adult signal on the name) is no gate, on store or on read,
/// and a blocked hash is never stored; on a torrent with a listing and a dict, probe indexes point
/// into the listing's files, which the detail shows, an adult listing too.
#[tokio::test]
async fn probe_gates_and_indexes_follow_the_detail_shown() {
    let Some(db) = test_db().await else { return };
    let pool = db.pool();
    let base = spawn_server(&db.store).await;
    const FLAC: &[(&str, u64)] = &[("01.flac", 40_000_000)];
    let flac = |n| {
        let f = ProbeFile {
            label: "audio.flac".into(),
            video: None,
            flags: Vec::new(),
            ..mkv_file(0, 40_000_000)
        };
        probe_of(n, FLAC, report(vec![f]))
    };
    let shown = async |n: u64| detail(&base, &ih(n)).await["probe"]["files"][0].clone();

    // Adult signal on a non-visual majority (category `audio`, not `porn`): stored and shown.
    dht_torrent(pool, 0xad01, "Studio.XXX.Hits.2024", FLAC).await;
    set_category(pool, hash(0xad01).0, "audio").await;
    assert!(store(pool, flac(0xad01)).await);
    assert_eq!(shown(0xad01).await["index"], 0);

    // Category `porn`: stored and shown.
    dht_torrent(pool, 0xad03, "Plain.Scene.2024", FLAC).await;
    set_category(pool, hash(0xad03).0, "porn").await;
    assert!(store(pool, flac(0xad03)).await);
    assert_eq!(shown(0xad03).await["label"], "audio.flac");

    // A blocked hash (D53/D68) is never stored, though it has its dict.
    dht_torrent(pool, 0xad04, "Plain.Hits.2023", FLAC).await;
    sqlx::query(
        "INSERT INTO blocked_infohashes (infohash, rule_version, origin) VALUES ($1, 1, 'dht')",
    )
    .bind(hash(0xad04))
    .execute(pool)
    .await
    .unwrap();
    assert!(!store(pool, flac(0xad04)).await);
    assert_eq!(count(pool, PROBE_ROWS, hash(0xad04).0).await, 0);

    // Stored under a plain name, then the torrent reads as adult: the detail still shows it.
    dht_torrent(pool, 0xad02, "Plain.Hits.2024", FLAC).await;
    assert!(store(pool, flac(0xad02)).await);
    assert_eq!(shown(0xad02).await["index"], 0);
    sqlx::query("UPDATE torrents SET title = 'Studio.XXX.Hits.2024' WHERE infohash = $1")
        .bind(hash(0xad02))
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(shown(0xad02).await["index"], 0);

    // The listing and the dict list the files in different orders (and the listing with the root
    // folder): the probe of the dict's file 1 (b.mkv) is the listing's file 0.
    let files = [("a.nfo", 1_000), ("b.mkv", SIZE)];
    let both = |category, title: &str| {
        torrent(0xb0b0, 7, NOW, 0xb0b0, title)
            .size(SIZE + 1_000)
            .cat(category)
            .files(&[("Both.Film/b.mkv", SIZE), ("Both.Film/a.nfo", 1_000)])
    };
    dht_torrent(pool, 0xb0b0, "Both.Film", &files).await;
    assert!(
        store(
            pool,
            probe_of(0xb0b0, &files, report(vec![mkv_file(1, SIZE)]))
        )
        .await
    );
    listing(pool, both(Category::Video, "Both.Film")).await;
    let d = detail(&base, &ih(0xb0b0)).await;
    assert_eq!(d["summary"]["origin"], "both", "{d}");
    let f = &d["probe"]["files"][0];
    let at = f["index"].as_u64().unwrap() as usize;
    assert_eq!(at, 0, "{d}");
    assert_eq!(d["files"][at]["path"], "Both.Film/b.mkv");
    assert_eq!(f["path"], d["files"][at]["path"]);
    assert_eq!(f["label"], "video.mkv");

    // The listing the detail shows is adult: the probe is shown all the same.
    dht_torrent(pool, 0xb0b1, "Film.Two", &[("Film.Two.mkv", SIZE)]).await;
    let one = probe_of(
        0xb0b1,
        &[("Film.Two.mkv", SIZE)],
        report(vec![mkv_file(0, SIZE)]),
    );
    assert!(store(pool, one).await);
    let adult = torrent(0xb0b1, 7, NOW, 0xb0b1, "Film.Two")
        .size(SIZE)
        .cat(Category::Porn)
        .files(&[("Film.Two.mkv", SIZE)]);
    listing(pool, adult).await;
    let d = detail(&base, &ih(0xb0b1)).await;
    assert_eq!(d["summary"]["origin"], "both", "{d}");
    assert_eq!(d["probe"]["files"][0]["path"], "Film.Two.mkv", "{d}");
}
