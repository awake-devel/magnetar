//! Deterministic local data for the web UI check (docs/WEB.md "Local check",
//! scripts/webcheck.sh): ~200 torrents with media, probes, track corrections, seed-check
//! history, saved searches, activity series, relays and crawl-map counters, plus a handful of
//! named fixtures (W1–W17) whose ids go to `--out` as JSON.
//!
//! ```text
//! cargo run --offline -p magnetar-server --example webcheck_seed -- \
//!   --admin-url postgres://magnetar:magnetar@127.0.0.1:54329/magnetar \
//!   --db magnetar_webcheck --reset --out fixtures.json [--now <unix>]
//! ```
//!
//! Safety: only a loopback Postgres on port 54329, only a database named
//! `magnetar_webcheck[a-z0-9_]*`; `--reset` drops and recreates that one database only. No
//! other network: torrents are written through the server's own write paths, every tracker is
//! `127.0.0.1:9`, and the keys are throwaway test keys derived from fixed strings.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, bail, ensure};
use magnetar_core::api::ProbeCorrectionRequest;
use magnetar_core::dht::Via;
use magnetar_core::enrich::ids::imdb_num;
use magnetar_core::hash::InfoHash;
use magnetar_core::ingest::IngestOutcome;
use magnetar_core::metainfo::fetch::Fetched;
use magnetar_core::metainfo::info::{InfoFile, InfoSummary};
use magnetar_core::model::{
    Liveness, LivenessSource, OverrideAction, ProbeFile, ProbeGame, RawEvent, SavedSearch,
};
use magnetar_core::query::SearchQuery;
use magnetar_core::store::{Store, keys};
use magnetar_server::PgStore;
use magnetar_server::db::pools::{self, Pools};
use magnetar_server::db::probes::{self, Upload, corrections};
use magnetar_server::db::torrents::{Dict, Supply, insert_dicts};
use magnetar_server::db::{liveness, migrate, stats as series};
use magnetar_server::fleet::ingest::via_of;
use magnetar_server::fleet::proto::ProbeReport;
use magnetar_server::stats;
use nostr::prelude::*;
use serde_json::{Value as J, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection};

const HOUR: i64 = 3600;
const DAY: i64 = 86400;
const GB: u64 = 1 << 30;
const MB: u64 = 1 << 20;
const TRACKERS: [&str; 2] = ["udp://127.0.0.1:9/announce", "http://127.0.0.1:9/announce"];

struct Args {
    admin_url: String,
    db: String,
    reset: bool,
    out: std::path::PathBuf,
    now: i64,
}

fn args() -> anyhow::Result<Args> {
    let mut admin_url = None;
    let mut db = None;
    let mut reset = false;
    let mut out = None;
    let mut now = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--admin-url" => admin_url = it.next(),
            "--db" => db = it.next(),
            "--reset" => reset = true,
            "--out" => out = it.next().map(Into::into),
            "--now" => now = Some(it.next().context("--now <unix>")?.parse()?),
            "-h" | "--help" => {
                println!(
                    "webcheck_seed --admin-url <loopback postgres url> --db magnetar_webcheck \
                     [--reset] --out <fixtures.json> [--now <unix>]"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}"),
        }
    }
    Ok(Args {
        admin_url: admin_url.context("--admin-url is required")?,
        db: db.context("--db is required")?,
        reset,
        out: out.context("--out is required")?,
        now: now.unwrap_or_else(magnetar_core::now),
    })
}

/// The refusals of the module doc: loopback, port 54329, a `magnetar_webcheck*` database.
fn check_target(admin: &str, db: &str) -> anyhow::Result<String> {
    let u = url::Url::parse(admin).context("--admin-url")?;
    ensure!(
        matches!(u.scheme(), "postgres" | "postgresql"),
        "--admin-url must be postgres://"
    );
    let host = u.host_str().unwrap_or_default();
    ensure!(
        matches!(host, "127.0.0.1" | "::1" | "[::1]" | "localhost"),
        "refusing a non-loopback Postgres host {host:?}"
    );
    ensure!(
        u.port() == Some(54329),
        "refusing a Postgres port other than 54329"
    );
    let rest = db
        .strip_prefix("magnetar_webcheck")
        .context("the database name must start with magnetar_webcheck")?;
    ensure!(
        rest.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "the database name must match ^magnetar_webcheck[a-z0-9_]*$"
    );
    let mut target = u.clone();
    target.set_path(&format!("/{db}"));
    Ok(target.to_string())
}

/// First 40 hex digits of sha256("webcheck:" + n).
fn ih(n: u64) -> String {
    hex::encode(&Sha256::digest(format!("webcheck:{n}").as_bytes())[..20])
}

/// Throwaway test keys: secret = sha256("webcheck-key:" + i).
fn key(i: u32) -> Keys {
    let sk = SecretKey::from_slice(&Sha256::digest(format!("webcheck-key:{i}").as_bytes()))
        .expect("32-byte secret");
    Keys::new(sk)
}

fn hexkey(k: &Keys) -> String {
    k.public_key().to_hex()
}

struct Seed {
    store: Arc<PgStore>,
    now: i64,
    n: u64,
    /// Name and files of every torrent made here, by infohash: what its info dict holds.
    dicts: HashMap<String, (String, Vec<(String, u64)>)>,
    fixtures: serde_json::Map<String, J>,
    warnings: Vec<String>,
}

fn hash(h: &str) -> anyhow::Result<InfoHash> {
    h.parse()
        .map_err(|_| anyhow::anyhow!("{h} is not an infohash"))
}

/// A Nostr torrent to publish.
struct Nt<'a> {
    key: &'a Keys,
    title: String,
    files: Vec<(String, u64)>,
    tags: Vec<&'static str>,
    desc: String,
    age: i64,
}

impl Seed {
    fn next(&mut self) -> u64 {
        self.n += 1;
        self.n
    }

    fn pool(&self) -> &sqlx::PgPool {
        &self.store.pools().crawl
    }

    /// The verified info dict of a torrent made here, as a crawl brings it. A torrent published
    /// without a file list is one file with the name of the torrent and `single` bytes.
    fn fetched(&self, h: &str, single: u64) -> anyhow::Result<Fetched> {
        let (name, files) = self
            .dicts
            .get(h)
            .with_context(|| format!("{h}: not made here"))?;
        let one = [(name.clone(), single)];
        let files = if files.is_empty() { &one[..] } else { files };
        let mut all_names = vec![name.clone()];
        all_names.extend(files.iter().map(|f| f.0.clone()));
        Ok(Fetched {
            sighted: hash(h)?.0,
            v1: hash(h)?.0,
            v2: None,
            info: InfoSummary {
                name: name.clone(),
                files: files
                    .iter()
                    .map(|(path, size)| InfoFile {
                        path: path.clone(),
                        size: *size,
                    })
                    .collect(),
                total_size: files.iter().map(|f| f.1).sum(),
                piece_length: Some(4_194_304),
                private: false,
                meta_version: None,
                has_pieces: true,
                has_file_tree: false,
                all_names,
            },
            metadata_size: 4096,
            peers_tried: 1,
            raw: None,
        })
    }

    /// Store the info dict of `f` through the server's own write path, fetched `age` seconds ago.
    /// Nothing happens when the torrent has its dict already. Returns the category it was given.
    async fn dict(
        &self,
        f: &Fetched,
        via: Via,
        peers: usize,
        from: Supply<'_>,
        age: i64,
    ) -> anyhow::Result<&'static str> {
        let (dict, _) = Dict::new(f, via, peers);
        let category = dict.category.as_str();
        let mut tx = self.pool().begin().await?;
        let stored = insert_dicts(&mut tx, &[dict], from).await?;
        if let Some(d) = stored.first() {
            sqlx::query(
                "UPDATE torrents SET fetched_at = to_timestamp($2),
                     first_seen_at = least(first_seen_at, to_timestamp($2)),
                     added_at = least(added_at, to_timestamp($2))
                 WHERE id = $1",
            )
            .bind(d.id)
            .bind(self.now - age)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(category)
    }

    /// A torrent published on Nostr is also found on the DHT (origin "both").
    async fn also_dht(&self, h: &str, via: &str, peers: usize, age: i64) -> anyhow::Result<()> {
        let f = self.fetched(h, 0)?;
        self.dict(&f, via_of(via), peers, Supply::default(), age)
            .await?;
        Ok(())
    }

    async fn ingest(&mut self, raw: RawEvent, what: &str) -> anyhow::Result<()> {
        let page = std::slice::from_ref(&raw);
        match self.store.ingest_page(page, self.now).await?.pop() {
            Some(IngestOutcome::Inserted) => {}
            other => self.warnings.push(format!("{what}: {other:?}")),
        }
        Ok(())
    }

    async fn sign(
        &self,
        k: &Keys,
        kind: u16,
        tags: Vec<Vec<String>>,
        content: &str,
        at: i64,
    ) -> anyhow::Result<RawEvent> {
        let tags: Vec<Tag> = tags
            .into_iter()
            .map(|t| Tag::parse(t).map_err(anyhow::Error::from))
            .collect::<anyhow::Result<_>>()?;
        let ev = EventBuilder::new(Kind::from(kind), content)
            .tags(tags)
            .custom_created_at(Timestamp::from(at as u64))
            .finalize(k)?;
        Ok(RawEvent::from_json(&ev.as_json())?)
    }

    /// Publish a kind 2003 through the server's ingest path; returns (infohash, event id).
    async fn nostr(&mut self, t: Nt<'_>) -> anyhow::Result<(String, String)> {
        let n = self.next();
        let h = ih(n);
        let mut tags = vec![
            vec!["title".to_string(), t.title.clone()],
            vec!["x".to_string(), h.clone()],
        ];
        for (p, s) in &t.files {
            tags.push(vec!["file".into(), p.clone(), s.to_string()]);
        }
        for tr in TRACKERS {
            tags.push(vec!["tracker".into(), tr.into()]);
        }
        for tag in &t.tags {
            tags.push(vec!["t".into(), (*tag).into()]);
        }
        let raw = self
            .sign(t.key, 2003, tags, &t.desc, self.now - t.age)
            .await?;
        let id = raw.id.clone();
        self.ingest(raw, &t.title).await?;
        self.dicts.insert(h.clone(), (t.title, t.files));
        Ok((h, id))
    }

    /// The same torrent republished by another key (several publishers).
    async fn republish(
        &mut self,
        k: &Keys,
        h: &str,
        title: &str,
        files: &[(String, u64)],
        age: i64,
    ) -> anyhow::Result<()> {
        let mut tags = vec![
            vec!["title".to_string(), title.to_string()],
            vec!["x".to_string(), h.to_string()],
            vec!["t".into(), "movie".into()],
        ];
        for (p, s) in files {
            tags.push(vec!["file".into(), p.clone(), s.to_string()]);
        }
        tags.push(vec!["tracker".into(), TRACKERS[0].into()]);
        let raw = self.sign(k, 2003, tags, "", self.now - age).await?;
        self.ingest(raw, title).await
    }

    async fn comment(
        &mut self,
        k: &Keys,
        event_id: &str,
        content: &str,
        age: i64,
    ) -> anyhow::Result<()> {
        let tags = vec![vec![
            "e".to_string(),
            event_id.to_string(),
            String::new(),
            "root".to_string(),
        ]];
        let raw = self.sign(k, 2004, tags, content, self.now - age).await?;
        self.ingest(raw, "comment").await
    }

    /// A DHT-only torrent (as the crawler stores one). The server classifies it: a warning says
    /// when that is not the `category` the fixture was written for.
    async fn dht(
        &mut self,
        title: &str,
        files: &[(String, u64)],
        category: &str,
        via: &str,
        peers: usize,
        age: i64,
    ) -> anyhow::Result<String> {
        let n = self.next();
        let h = ih(n);
        self.dicts
            .insert(h.clone(), (title.to_string(), files.to_vec()));
        let f = self.fetched(&h, 0)?;
        let got = self
            .dict(&f, via_of(via), peers, Supply::default(), age)
            .await?;
        if got != category {
            self.warnings
                .push(format!("{title}: classified {got}, meant as {category}"));
        }
        Ok(h)
    }

    async fn link(
        &self,
        h: &str,
        media: i64,
        season: Option<i32>,
        episode: Option<i32>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO torrent_media (torrent_id, media_id, season, episode, method, confidence,
                 matcher_version, matched_at)
             SELECT id, $2, $3, $4, 'manual', 1, 1, to_timestamp($5) FROM torrents
             WHERE infohash = $1
             ON CONFLICT (torrent_id) DO UPDATE SET media_id = EXCLUDED.media_id,
                 season = EXCLUDED.season, episode = EXCLUDED.episode",
        )
        .bind(hash(h)?)
        .bind(media)
        .bind(season)
        .bind(episode)
        .bind(self.now)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// A stored seed check, fresh for a week (`liveness.enabled=false` keeps the loop idle). The
    /// server stores it as a check somebody asked for, at the time of the write; the times are
    /// then moved to where the fixture wants them.
    async fn live(
        &self,
        h: &str,
        seeders: u32,
        leechers: u32,
        dht: Option<u32>,
        checked_ago: i64,
    ) -> anyhow::Result<()> {
        let result = Liveness {
            infohash: h.to_string(),
            seeders: Some(seeders),
            leechers: Some(leechers),
            completed: Some(seeders * 3),
            dht_peers_est: dht,
            source: LivenessSource::Udp,
            trackers_ok: 1,
            trackers_failed: 1,
            checked_at: self.now - checked_ago,
            expires_at: self.now + 7 * DAY,
        };
        ensure!(
            liveness::record_forced(self.pool(), true, &result).await?,
            "{h}: no such torrent"
        );
        sqlx::query(
            "UPDATE liveness SET checked_at = to_timestamp($2), answered_at = to_timestamp($2),
                 fresh_until = to_timestamp($3), due_at = to_timestamp($3)
             WHERE torrent_id = (SELECT id FROM torrents WHERE infohash = $1)",
        )
        .bind(hash(h)?)
        .bind(self.now - checked_ago)
        .bind(self.now + 7 * DAY)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The weekly partitions of `liveness_history` that hold the last 13 weeks: the schema makes
    /// those from this week on only. Named as the schema names them, so its daily job drops them.
    async fn history_partitions(&self) -> anyhow::Result<()> {
        let make: Vec<String> = sqlx::query_scalar(
            "SELECT format('CREATE TABLE IF NOT EXISTS %I PARTITION OF liveness_history
                            FOR VALUES FROM (%L) TO (%L)',
                           'liveness_history_' || to_char(lo, 'YYYYMMDD'), lo, lo + 7)
             FROM (SELECT date_trunc('week', to_timestamp($1) AT TIME ZONE 'UTC')::date - 7 * i AS lo
                   FROM generate_series(0, 13) i) w",
        )
        .bind(self.now)
        .fetch_all(self.pool())
        .await?;
        for sql in make {
            // Built by the database from dates only.
            self.pool().execute(AssertSqlSafe(sql)).await?;
        }
        Ok(())
    }

    /// `days` of history, one point a day, with steps (a few days without an answer). The day of
    /// the last check keeps the point that check wrote.
    async fn history(&self, h: &str, days: i64, base: i64) -> anyhow::Result<()> {
        let mut at = Vec::new();
        let mut s = Vec::new();
        let mut l = Vec::new();
        let mut p = Vec::new();
        for d in 0..days {
            at.push(self.now - (days - d) * DAY);
            if d % 17 == 5 {
                s.push(None);
                l.push(None);
                p.push(None);
                continue;
            }
            let step = base + (d / 6) * 3 - (d % 6) / 3;
            s.push(Some(step.max(0) as i32));
            l.push(Some((step / 6).max(0) as i32));
            p.push(Some((step + 4) as i32));
        }
        sqlx::query(
            "INSERT INTO liveness_history (torrent_id, day, seeders, leechers, dht_peers_est)
             SELECT t.id, (to_timestamp(u.at) AT TIME ZONE 'UTC')::date, u.seeders, u.leechers,
                    u.peers_est
             FROM torrents t, unnest($2::bigint[], $3::int[], $4::int[], $5::int[])
                  AS u(at, seeders, leechers, peers_est)
             WHERE t.infohash = $1
             ON CONFLICT DO NOTHING",
        )
        .bind(hash(h)?)
        .bind(at)
        .bind(s)
        .bind(l)
        .bind(p)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// A header probe as the worker `eee` uploads it. For a torrent only known from Nostr the
    /// upload brings the info dict too, as a probe backfill lease does (D118): stored as a
    /// backfill, so it counts under `probe_backfill_dht_rows`, not as a DHT discovery.
    async fn probe(&mut self, h: &str, files: Vec<ProbeFile>, what: &str) -> anyhow::Result<()> {
        let f = self.fetched(h, files.first().map_or(0, |f| f.size))?;
        let from = Supply {
            worker: Some("eee"),
            backfill: true,
            ..Default::default()
        };
        self.dict(&f, Via::Sample, 2, from, 0).await?;
        let report = ProbeReport {
            v: magnetar_core::probe::PROBE_VERSION,
            status: "ok".into(),
            bytes_in: 262_144,
            uploaded: 0,
            peers: 2,
            files,
        };
        let upload = match Upload::new("eee", &f, report) {
            Ok(u) => u,
            Err(refused) => {
                self.warnings
                    .push(format!("probe {what}: refused: {}", refused.0));
                return Ok(());
            }
        };
        let o = probes::finish(self.pool(), "eee", &[upload], &[]).await?;
        if o.stored != 1 {
            self.warnings.push(format!(
                "probe {what}: stored {} rejected {}",
                o.stored, o.rejected
            ));
        }
        Ok(())
    }

    fn fixture(&mut self, name: &str, v: J) {
        self.fixtures.insert(name.into(), v);
    }
}

/// A probed file with a label only (no tracks), for the file kinds (D137).
fn kind_file(i: u32, size: u64, label: &str, verified: bool) -> ProbeFile {
    ProbeFile {
        i,
        size,
        label: label.into(),
        confidence: 95,
        verified,
        ..Default::default()
    }
}

fn video_file(i: u32, size: u64, video: J) -> ProbeFile {
    ProbeFile {
        i,
        size,
        label: "video.mkv".into(),
        confidence: 97,
        verified: true,
        video: Some(serde_json::from_value(video).expect("probe video")),
        ..Default::default()
    }
}

/// W1's mkv: Dolby Vision 8.1, 3 audio tracks, 15 subtitle tracks (`drop_last` / `renamed`
/// give the changed re-probe).
fn w1_video(renamed: bool, drop_last: bool) -> J {
    let mut subs = vec![
        json!({"codec": "subrip", "lang": "fre", "kinds": ["forced"]}),
        json!({"codec": "hdmv_pgs_subtitle", "lang": "eng", "kinds": ["sdh"],
               "name": if renamed { "English SDH (full)" } else { "English (SDH)" }}),
        json!({"codec": "eia_608", "kinds": ["cc"]}),
    ];
    let extra = [
        "ger", "spa", "ita", "por", "dut", "swe", "dan", "fin", "nor", "pol", "cze", "hun",
    ];
    for (k, lang) in extra.iter().enumerate() {
        let codec = if k % 2 == 0 {
            "subrip"
        } else {
            "hdmv_pgs_subtitle"
        };
        subs.push(json!({"codec": codec, "lang": lang}));
    }
    if drop_last {
        subs.pop();
    }
    json!({
        "container": "matroska",
        "duration_ms": 9_960_000u64,
        "bitrate_kbps": 62_000,
        "video": [{"codec": "hevc", "profile": "Main 10", "width": 3840, "height": 2160,
                   "fps_milli": 23976, "bit_depth": 10, "hdr": ["dolby_vision", "hdr10"],
                   "dv_profile": 8, "dv_compat": 1}],
        "audio": [
            {"codec": "eac3", "channels": 6, "lang": "fre", "atmos": true},
            {"codec": "ac3", "channels": 2, "lang": "eng", "kinds": ["commentary"],
             "name": if renamed { "Director's Commentary (2.0)" } else { "Director's Commentary" }},
            {"codec": "aac", "channels": 2, "lang": "eng"}],
        "subs": subs,
    })
}

struct MediaRow {
    kind: &'static str,
    title: &'static str,
    year: i32,
    rating: f32,
    votes: i32,
    runtime: i32,
    genres: &'static [&'static str],
    imdb: &'static str,
}

const MEDIA: &[MediaRow] = &[
    MediaRow {
        kind: "movie",
        title: "Dune: Part Two",
        year: 2024,
        rating: 8.5,
        votes: 812_000,
        runtime: 166,
        genres: &["Action", "Adventure", "Drama"],
        imdb: "tt15239678",
    },
    MediaRow {
        kind: "movie",
        title: "Big Buck Bunny",
        year: 2008,
        rating: 6.4,
        votes: 4_100,
        runtime: 10,
        genres: &["Animation", "Comedy", "Short"],
        imdb: "tt1254207",
    },
    MediaRow {
        kind: "movie",
        title: "Webcheck Horizon",
        year: 2021,
        rating: 7.1,
        votes: 52_000,
        runtime: 128,
        genres: &["Sci-Fi", "Thriller"],
        imdb: "tt9000003",
    },
    MediaRow {
        kind: "movie",
        title: "The Quiet Harbor",
        year: 2019,
        rating: 6.8,
        votes: 23_000,
        runtime: 112,
        genres: &["Drama"],
        imdb: "tt9000004",
    },
    MediaRow {
        kind: "movie",
        title: "Paper Lanterns",
        year: 2016,
        rating: 7.6,
        votes: 88_000,
        runtime: 104,
        genres: &["Romance", "Drama"],
        imdb: "tt9000005",
    },
    MediaRow {
        kind: "movie",
        title: "Iron Meridian",
        year: 2023,
        rating: 5.9,
        votes: 14_000,
        runtime: 131,
        genres: &["Action"],
        imdb: "tt9000006",
    },
    MediaRow {
        kind: "movie",
        title: "Les Ombres du Nord",
        year: 2012,
        rating: 7.3,
        votes: 9_800,
        runtime: 98,
        genres: &["Crime", "Drama"],
        imdb: "tt9000007",
    },
    MediaRow {
        kind: "movie",
        title: "Glass Orchard",
        year: 1999,
        rating: 8.0,
        votes: 310_000,
        runtime: 142,
        genres: &["Mystery", "Drama"],
        imdb: "tt9000008",
    },
    MediaRow {
        kind: "movie",
        title: "Northbound",
        year: 2005,
        rating: 6.1,
        votes: 7_200,
        runtime: 95,
        genres: &["Comedy"],
        imdb: "tt9000009",
    },
    MediaRow {
        kind: "movie",
        title: "Saltwater Kings",
        year: 2022,
        rating: 6.9,
        votes: 33_000,
        runtime: 119,
        genres: &["Adventure", "Family"],
        imdb: "tt9000010",
    },
    MediaRow {
        kind: "movie",
        title: "Midnight Cartography",
        year: 2018,
        rating: 7.8,
        votes: 120_000,
        runtime: 137,
        genres: &["Sci-Fi", "Drama"],
        imdb: "tt9000011",
    },
    MediaRow {
        kind: "movie",
        title: "The Last Lighthouse",
        year: 2010,
        rating: 7.0,
        votes: 41_000,
        runtime: 108,
        genres: &["Horror", "Thriller"],
        imdb: "tt9000012",
    },
    MediaRow {
        kind: "series",
        title: "The Expanse",
        year: 2015,
        rating: 8.5,
        votes: 190_000,
        runtime: 43,
        genres: &["Sci-Fi", "Drama", "Mystery"],
        imdb: "tt3230854",
    },
    MediaRow {
        kind: "series",
        title: "Harbor Lights",
        year: 2020,
        rating: 7.4,
        votes: 18_000,
        runtime: 50,
        genres: &["Drama"],
        imdb: "tt9000014",
    },
    MediaRow {
        kind: "series",
        title: "Station Nine",
        year: 2017,
        rating: 7.9,
        votes: 64_000,
        runtime: 45,
        genres: &["Crime", "Thriller"],
        imdb: "tt9000015",
    },
    MediaRow {
        kind: "series",
        title: "Le Bureau des Cartes",
        year: 2014,
        rating: 8.2,
        votes: 30_000,
        runtime: 55,
        genres: &["Drama", "Thriller"],
        imdb: "tt9000016",
    },
    MediaRow {
        kind: "series",
        title: "Copper Valley",
        year: 2021,
        rating: 6.6,
        votes: 9_000,
        runtime: 42,
        genres: &["Western"],
        imdb: "tt9000017",
    },
    MediaRow {
        kind: "series",
        title: "Small Hours",
        year: 2019,
        rating: 7.2,
        votes: 12_000,
        runtime: 30,
        genres: &["Comedy"],
        imdb: "tt9000018",
    },
    MediaRow {
        kind: "series",
        title: "Deep Field",
        year: 2023,
        rating: 8.0,
        votes: 21_000,
        runtime: 52,
        genres: &["Sci-Fi"],
        imdb: "tt9000019",
    },
    MediaRow {
        kind: "series",
        title: "The Archive",
        year: 2011,
        rating: 7.5,
        votes: 47_000,
        runtime: 47,
        genres: &["Mystery"],
        imdb: "tt9000020",
    },
    MediaRow {
        kind: "anime",
        title: "Sky Garden Chronicles",
        year: 2022,
        rating: 8.1,
        votes: 25_000,
        runtime: 24,
        genres: &["Animation", "Fantasy"],
        imdb: "tt9000021",
    },
    MediaRow {
        kind: "anime",
        title: "Mecha Lantern",
        year: 2018,
        rating: 7.4,
        votes: 11_000,
        runtime: 24,
        genres: &["Animation", "Action"],
        imdb: "tt9000022",
    },
    MediaRow {
        kind: "anime",
        title: "Tea House Detectives",
        year: 2020,
        rating: 7.8,
        votes: 8_000,
        runtime: 23,
        genres: &["Animation", "Mystery"],
        imdb: "tt9000023",
    },
    MediaRow {
        kind: "anime",
        title: "Wind Courier",
        year: 2016,
        rating: 8.3,
        votes: 40_000,
        runtime: 24,
        genres: &["Animation", "Adventure"],
        imdb: "tt9000024",
    },
    MediaRow {
        kind: "anime",
        title: "Starfall Academy",
        year: 2024,
        rating: 6.9,
        votes: 5_000,
        runtime: 24,
        genres: &["Animation", "Comedy"],
        imdb: "tt9000025",
    },
];

fn slug(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' => Some(c),
            ' ' | '-' => Some('.'),
            _ => None,
        })
        .collect()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let a = args()?;
    let target = check_target(&a.admin_url, &a.db)?;
    magnetar_core::http::install_crypto_provider();
    magnetar_core::blocklist::install(magnetar_core::blocklist::Blocklist::builtin()?);

    let mut admin = PgConnection::connect(&a.admin_url)
        .await
        .context("connect to the admin database")?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(&a.db)
            .fetch_one(&mut admin)
            .await?;
    if a.reset {
        // The name was checked above (^magnetar_webcheck[a-z0-9_]*$): safe to splice.
        admin
            .execute(AssertSqlSafe(format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                a.db
            )))
            .await?;
        admin
            .execute(AssertSqlSafe(format!("CREATE DATABASE {}", a.db)))
            .await?;
    } else if exists {
        bail!("{} exists: pass --reset to recreate it", a.db);
    } else {
        admin
            .execute(AssertSqlSafe(format!("CREATE DATABASE {}", a.db)))
            .await?;
    }
    admin.close().await?;
    // The scratch database lives in the same cluster, so pg_trgm is created there too.
    let mut c = PgConnection::connect(&target).await?;
    c.execute("CREATE EXTENSION IF NOT EXISTS pg_trgm").await?;
    c.close().await?;

    // The schema first, on a connection without the limits of the pools.
    let mut c = pools::maintenance(&target).await?;
    migrate::run(&mut c).await?;
    c.close().await?;
    let store = Arc::new(PgStore::new(Pools::connect(&target, 5).await?));
    let mut s = Seed {
        store: store.clone(),
        now: a.now,
        n: 0,
        dicts: HashMap::new(),
        fixtures: serde_json::Map::new(),
        warnings: Vec::new(),
    };
    s.history_partitions().await?;
    seed(&mut s).await?;

    let out = J::Object(std::mem::take(&mut s.fixtures));
    std::fs::write(&a.out, serde_json::to_string_pretty(&out)?)
        .with_context(|| format!("write {}", a.out.display()))?;
    let torrents: i64 = sqlx::query_scalar("SELECT count(*) FROM torrents")
        .fetch_one(s.pool())
        .await?;
    println!(
        "seeded {} ({} torrents, now = {}); fixtures in {}",
        a.db,
        torrents,
        a.now,
        a.out.display()
    );
    for w in &s.warnings {
        eprintln!("warning: {w}");
    }
    Ok(())
}

async fn seed(s: &mut Seed) -> anyhow::Result<()> {
    let now = s.now;
    // ---- keys, profiles, follows, settings -------------------------------------------------
    let root = key(0);
    let pubs: Vec<Keys> = (1..=8).map(key).collect();
    let low = key(9);
    let blocked = key(10);
    let names = [
        "Aurora Releases",
        "nordic-encodes",
        "CinemaVault",
        "<svg onload=console.error('XSS-FIRED')>",
        "SubSquad FR",
        "AnimeLantern",
        "linux-isos",
        "GameShelf",
    ];
    for (k, name) in pubs.iter().zip(names) {
        let raw = s
            .sign(
                k,
                0,
                vec![],
                &json!({"name": name}).to_string(),
                now - 30 * DAY,
            )
            .await?;
        s.ingest(raw, "profile").await?;
    }
    for (k, name) in [(&low, "low-trust uploader"), (&blocked, "blocked uploader")] {
        let raw = s
            .sign(
                k,
                0,
                vec![],
                &json!({"name": name}).to_string(),
                now - 30 * DAY,
            )
            .await?;
        s.ingest(raw, "profile").await?;
    }
    let mut follows: Vec<Vec<String>> = pubs
        .iter()
        .map(|k| vec!["p".to_string(), hexkey(k)])
        .collect();
    follows.push(vec!["p".into(), hexkey(&blocked)]);
    let raw = s.sign(&root, 3, follows, "", now - 20 * DAY).await?;
    s.ingest(raw, "root contact list").await?;
    // The publishers follow each other a little (a denser web of trust graph).
    for (i, k) in pubs.iter().enumerate() {
        let tags = vec![
            vec!["p".to_string(), hexkey(&pubs[(i + 1) % pubs.len()])],
            vec!["p".to_string(), hexkey(&pubs[(i + 3) % pubs.len()])],
        ];
        let raw = s.sign(k, 3, tags, "", now - 19 * DAY).await?;
        s.ingest(raw, "contact list").await?;
    }
    let st = &*s.store;
    st.set_setting(
        keys::TRUST_ROOT,
        &serde_json::to_string(&Some(hexkey(&root)))?,
    )
    .await?;
    st.set_setting(keys::TRUST_THRESHOLD, "20").await?;
    st.set_setting(keys::LIVENESS_ENABLED, "\"false\"").await?;
    st.set_override(&hexkey(&blocked), Some(OverrideAction::Block))
        .await?;
    s.fixture(
        "keys",
        json!({
            "root_hex": hexkey(&root),
            "root_npub": root.public_key().to_bech32()?,
            "test_nsec": root.secret_key().to_bech32()?,
            "note": "throwaway test keys derived from fixed strings; never use them elsewhere",
            "publishers": pubs.iter().map(hexkey).collect::<Vec<_>>(),
            "below_threshold": hexkey(&low),
            "blocked": hexkey(&blocked),
        }),
    );

    // ---- media ------------------------------------------------------------------------------
    let mut media_ids = Vec::new();
    for (i, m) in MEDIA.iter().enumerate() {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO media (kind, imdb, title, year, end_year, genres, rating, votes,
                 runtime_min, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, to_timestamp($10)) RETURNING id",
        )
        .bind(m.kind)
        .bind(imdb_num(m.imdb).map(|n| n as i32))
        .bind(m.title)
        .bind(m.year)
        .bind((m.kind != "movie").then_some(m.year + 3))
        .bind(m.genres.iter().map(|g| g.to_string()).collect::<Vec<_>>())
        .bind(m.rating)
        .bind(m.votes)
        .bind(m.runtime)
        .bind(now)
        .fetch_one(s.pool())
        .await?;
        for (lang, overview) in [
            (
                "en-US",
                format!("{}: an overview for the local web check.", m.title),
            ),
            (
                "fr-FR",
                format!("{} : un résumé pour la vérification locale.", m.title),
            ),
        ] {
            let text = json!({"tmdb_kind": if m.kind == "movie" { "movie" } else { "tv" },
                "tmdb_id": 900_000 + i as u32, "title": m.title, "overview": overview,
                "tagline": null, "poster_path": null, "backdrop_path": null});
            sqlx::query(
                "INSERT INTO media_extra (media_id, source, lang, doc, fetched_at)
                 VALUES ($1, 'tmdb', $2, $3, to_timestamp($4))",
            )
            .bind(id)
            .bind(lang)
            .bind(text)
            .bind(now - DAY)
            .execute(s.pool())
            .await?;
        }
        media_ids.push(id);
    }
    let mid = |title: &str| -> i64 {
        let i = MEDIA.iter().position(|m| m.title == title).expect("media");
        media_ids[i]
    };

    // ---- named fixtures ---------------------------------------------------------------------
    // W1: Dune, 3 publishers, comments, full probe, corrections, a changed re-probe, history.
    let w1_title =
        "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.HDR10.MULTi.TrueHD.Atmos.7.1-WEBCHECK";
    let w1_size = 78 * GB;
    let w1_files = vec![(format!("{w1_title}/{w1_title}.mkv"), w1_size)];
    let (w1, w1_event) = s
        .nostr(Nt {
            key: &pubs[0],
            title: w1_title.into(),
            files: w1_files.clone(),
            tags: vec!["movie", "uhd"],
            desc: "<p>Dune: Part Two</p><p>Remux of the UHD disc. <b>MULTi</b> &amp; Atmos.</p>"
                .into(),
            age: 3 * DAY,
        })
        .await?;
    for (k, age) in [(&pubs[1], 2 * DAY), (&pubs[2], DAY)] {
        s.republish(k, &w1, w1_title, &w1_files, age).await?;
    }
    s.comment(&pubs[3], &w1_event, "Great remux, thanks!", 2 * DAY)
        .await?;
    s.comment(&pubs[4], &w1_event, "French track is VFF, checked.", DAY)
        .await?;
    s.link(&w1, mid("Dune: Part Two"), None, None).await?;
    s.live(&w1, 42, 7, Some(55), 2 * HOUR).await?;
    s.history(&w1, 90, 20).await?;
    s.probe(
        &w1,
        vec![video_file(0, w1_size, w1_video(false, false))],
        "W1",
    )
    .await?;
    let req: ProbeCorrectionRequest = serde_json::from_value(json!({
        "device": "seed",
        "items": [
            {"file": 0, "track": "audio", "pos": 0, "set": []},
            {"file": 0, "track": "audio", "pos": 1, "set": ["lang", "name"], "lang": "fre",
             "name": "Commentaire du réalisateur"},
            {"file": 0, "track": "audio", "pos": 2, "removed": true, "set": []},
            {"file": 0, "track": "sub", "pos": 1, "set": []},
            {"file": 0, "track": "sub", "pos": 14, "set": ["lang"], "lang": "slo"},
            {"file": 0, "track": "sub", "set": ["lang", "kinds", "name"], "lang": "spa",
             "kinds": ["forced"], "name": "Español (forzados)"}
        ]
    }))?;
    if let Err(e) = corrections::correct(s.pool(), hash(&w1)?, &req).await {
        s.warnings.push(format!("W1 corrections: {e:?}"));
    }
    // The probe changes: the commentary track (same place, same audio count) gets another name,
    // so its correction asks for a review; the SDH track is renamed and the last subtitle track
    // is gone, so with the subtitle count changed those corrections are unplaced.
    s.probe(
        &w1,
        vec![video_file(0, w1_size, w1_video(true, true))],
        "W1 re-probe",
    )
    .await?;
    let probe = s
        .store
        .torrent_detail(&w1, now)
        .await?
        .and_then(|d| d.probe)
        .map(|p| serde_json::to_value(p).unwrap_or_default());
    let review = probe
        .as_ref()
        .map(|p| p.to_string().contains("\"review\":true"))
        .unwrap_or(false);
    let unplaced = probe
        .as_ref()
        .and_then(|p| p.get("unplaced").and_then(|u| u.as_array()).map(Vec::len))
        .unwrap_or(0);
    if !review || unplaced == 0 {
        s.warnings.push(format!(
            "W1: expected a review flag and an unplaced correction, got review={review} unplaced={unplaced}"
        ));
    }
    s.fixture(
        "W1",
        json!({"infohash": w1, "title": w1_title, "media_id": mid("Dune: Part Two"),
               "review": review, "unplaced": unplaced}),
    );

    // W2: DHT-only, probed, seeded (so it shows in an empty-text browse, D76).
    let w2_title = "Big.Buck.Bunny.2008.1080p.BluRay.x264-WEBCHECK";
    let w2_size = 2 * GB;
    let w2 = s
        .dht(
            w2_title,
            &[(format!("{w2_title}.mkv"), w2_size)],
            "video",
            "sample",
            14,
            5 * DAY,
        )
        .await?;
    s.link(&w2, mid("Big Buck Bunny"), None, None).await?;
    s.live(&w2, 18, 2, Some(25), 3 * HOUR).await?;
    s.history(&w2, 20, 8).await?;
    s.probe(
        &w2,
        vec![video_file(
            0,
            w2_size,
            json!({"container": "matroska", "duration_ms": 596_000u64,
                "video": [{"codec": "h264", "width": 1920, "height": 1080, "bit_depth": 8}],
                "audio": [{"codec": "ac3", "channels": 6, "lang": "eng"},
                          {"codec": "aac", "channels": 2, "lang": "eng", "kinds": ["commentary"],
                           "name": "Commentary"}],
                "subs": [{"codec": "subrip", "lang": "fre", "kinds": ["forced"]}]}),
        )],
        "W2",
    )
    .await?;
    s.fixture("W2", json!({"infohash": w2, "title": w2_title}));

    // W3: both origins, an application, no probe.
    let w3_title = "ubuntu-24.04.3-desktop-amd64.iso";
    let (w3, _) = s
        .nostr(Nt {
            key: &pubs[6],
            title: w3_title.into(),
            files: vec![(w3_title.into(), 6 * GB)],
            tags: vec!["software", "linux"],
            desc: "Official image.".into(),
            age: 10 * DAY,
        })
        .await?;
    s.also_dht(&w3, "get_peers", 40, 9 * DAY).await?;
    s.live(&w3, 311, 12, Some(400), HOUR).await?;
    s.fixture("W3", json!({"infohash": w3, "title": w3_title}));

    // W4: hostile strings everywhere (none uses alert: a JS dialog would block the browser).
    // Track names carry bidi controls but no C0/C1 control characters: the server refuses
    // those in a probe upload (workers strip them), so they never reach a client.
    let w4_title =
        "<img src=x onerror=console.error('XSS-FIRED')> \"q\" & <b>b</b> \u{202E}gpj.exe";
    let long_name = format!("{}.mkv", "Very.Long.File.Name.".repeat(15));
    let w4_size = 700 * MB;
    let (w4, w4_event) = s
        .nostr(Nt {
            key: &pubs[3],
            title: w4_title.into(),
            files: vec![
                ("../../etc/passwd".into(), 4096),
                (
                    "<script>console.error('XSS-FIRED')</script>.mkv".into(),
                    w4_size,
                ),
                (long_name.clone(), 10 * MB),
            ],
            tags: vec!["movie"],
            desc: "<script>console.error('XSS-FIRED')</script><a href=\"javascript:console.error('XSS-FIRED')\">x</a> &amp; <p>para</p>".into(),
            age: 6 * HOUR,
        })
        .await?;
    s.comment(
        &pubs[5],
        &w4_event,
        "<img src=x onerror=console.error('XSS-FIRED')><a href=\"javascript:console.error('XSS-FIRED')\">x</a>",
        2 * HOUR,
    )
    .await?;
    s.live(&w4, 3, 1, None, 5 * HOUR).await?;
    s.probe(
        &w4,
        vec![ProbeFile {
            flags: vec!["suspicious_executable".into(), "extension_mismatch".into()],
            ..video_file(
                1,
                w4_size,
                json!({"container": "matroska",
                    "video": [{"codec": "h264", "width": 1280, "height": 720}],
                    "audio": [{"codec": "aac", "channels": 2, "lang": "eng",
                               "name": "\u{202E}kcart\u{2066} javascript:console.error('XSS-FIRED')\u{2069}\u{200F}x"}],
                    "subs": [{"codec": "subrip", "lang": "eng",
                              "name": "<img src=x onerror=console.error('XSS-FIRED')>"}]}),
            )
        }],
        "W4",
    )
    .await?;
    s.fixture(
        "W4",
        json!({"infohash": w4, "title": w4_title, "long_file": long_name}),
    );

    // W5: The Expanse season 5, two qualities per episode, a season pack and a complete pack.
    let expanse = mid("The Expanse");
    let mut w5 = Vec::new();
    for ep in 1..=10 {
        for (res, lang, codec, k) in [
            ("1080p", "FRENCH", "x264", 4usize),
            ("2160p", "MULTi", "x265", 1),
        ] {
            let title = format!("The.Expanse.S05E{ep:02}.{lang}.{res}.WEB-DL.{codec}-WEBCHECK");
            let size = if res == "2160p" { 4 * GB } else { 1300 * MB };
            let (h, _) = s
                .nostr(Nt {
                    key: &pubs[k],
                    title: title.clone(),
                    files: vec![(format!("{title}.mkv"), size)],
                    tags: vec!["tv"],
                    desc: String::new(),
                    age: (40 - ep) * DAY,
                })
                .await?;
            s.link(&h, expanse, Some(5), Some(ep as i32)).await?;
            s.live(&h, (ep as u32 * 7) % 40 + 1, 2, None, 6 * HOUR)
                .await?;
            w5.push(h);
        }
    }
    for (title, season) in [
        ("The.Expanse.S05.MULTi.1080p.BluRay.x264-WEBCHECK", Some(5)),
        (
            "The.Expanse.Complete.Series.MULTi.1080p.BluRay.x265-WEBCHECK",
            None,
        ),
    ] {
        let (h, _) = s
            .nostr(Nt {
                key: &pubs[1],
                title: title.into(),
                files: (1..=3)
                    .map(|e| (format!("{title}/Episode.{e:02}.mkv"), 1500 * MB))
                    .collect(),
                tags: vec!["tv"],
                desc: String::new(),
                age: 20 * DAY,
            })
            .await?;
        s.link(&h, expanse, season, None).await?;
        s.live(&h, 25, 4, None, 6 * HOUR).await?;
        w5.push(h);
    }
    s.fixture(
        "W5",
        json!({"media_id": expanse, "title": "The Expanse", "infohashes": w5}),
    );

    // W6: adult, hidden by default.
    let w6_title = "Webcheck.Adult.Fixture.XXX.1080p.MP4-WEBCHECK";
    let (w6, _) = s
        .nostr(Nt {
            key: &pubs[2],
            title: w6_title.into(),
            files: vec![(format!("{w6_title}.mp4"), GB)],
            tags: vec!["porn"],
            desc: String::new(),
            age: 4 * DAY,
        })
        .await?;
    s.live(&w6, 9, 1, None, 8 * HOUR).await?;
    s.fixture("W6", json!({"infohash": w6, "title": w6_title}));

    // W7: a PS5 package and a disguised executable.
    let w7_title = "Webcheck.Racer.PS5-WEBCHECK";
    let (w7, _) = s
        .nostr(Nt {
            key: &pubs[7],
            title: w7_title.into(),
            files: vec![
                ("Webcheck.Racer.PS5/game.pkg".into(), 30 * GB),
                ("Webcheck.Racer.PS5/Trailer.mkv".into(), 50 * MB),
            ],
            tags: vec!["game"],
            desc: String::new(),
            age: 7 * DAY,
        })
        .await?;
    s.probe(
        &w7,
        vec![
            ProbeFile {
                i: 0,
                size: 30 * GB,
                label: "game.ps5.pkg".into(),
                confidence: 95,
                verified: true,
                game: Some(ProbeGame {
                    platform: "ps5".into(),
                    kind: Some("package".into()),
                    format: Some("PS5 PKG".into()),
                    title_id: Some("PPSA01234".into()),
                    title: Some("Webcheck Racer".into()),
                    version: Some("01.000.000".into()),
                    region: Some("EU".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ProbeFile {
                i: 1,
                size: 50 * MB,
                label: "exe.pe".into(),
                confidence: 99,
                verified: true,
                flags: vec!["extension_mismatch".into(), "suspicious_executable".into()],
                ..Default::default()
            },
        ],
        "W7",
    )
    .await?;
    s.live(&w7, 5, 3, None, 4 * HOUR).await?;
    s.fixture("W7", json!({"infohash": w7, "title": w7_title}));

    // W8 dead (checked, 0 seeders); W9 never checked.
    let (w8, _) = s
        .nostr(Nt {
            key: &pubs[0],
            title: "Northbound.2005.720p.WEBRip.x264.AAC-WEBCHECK".into(),
            files: vec![(
                "Northbound.2005.720p.WEBRip.x264.AAC-WEBCHECK.mp4".into(),
                900 * MB,
            )],
            tags: vec!["movie"],
            desc: String::new(),
            age: 50 * DAY,
        })
        .await?;
    s.link(&w8, mid("Northbound"), None, None).await?;
    s.live(&w8, 0, 0, Some(0), 2 * HOUR).await?;
    s.history(&w8, 30, 0).await?;
    let (w9, _) = s
        .nostr(Nt {
            key: &pubs[1],
            title: "Glass.Orchard.1999.1080p.BluRay.DTS.x264-WEBCHECK".into(),
            files: vec![(
                "Glass.Orchard.1999.1080p.BluRay.DTS.x264-WEBCHECK.mkv".into(),
                12 * GB,
            )],
            tags: vec!["movie"],
            desc: String::new(),
            age: HOUR,
        })
        .await?;
    s.link(&w9, mid("Glass Orchard"), None, None).await?;
    s.fixture("W8", json!({"infohash": w8}));
    s.fixture("W9", json!({"infohash": w9}));

    // W10 from the below-threshold publisher; W11 from the blocked one.
    let (w10, _) = s
        .nostr(Nt {
            key: &low,
            title: "Saltwater.Kings.2022.1080p.WEB-DL.ENG.x264-LOWTRUST".into(),
            files: vec![(
                "Saltwater.Kings.2022.1080p.WEB-DL.ENG.x264-LOWTRUST.mkv".into(),
                3 * GB,
            )],
            tags: vec!["movie"],
            desc: String::new(),
            age: 2 * DAY,
        })
        .await?;
    s.live(&w10, 6, 1, None, 3 * HOUR).await?;
    let (w11, _) = s
        .nostr(Nt {
            key: &blocked,
            title: "Iron.Meridian.2023.1080p.WEB-DL.ENG.x264-BLOCKED".into(),
            files: vec![(
                "Iron.Meridian.2023.1080p.WEB-DL.ENG.x264-BLOCKED.mkv".into(),
                3 * GB,
            )],
            tags: vec!["movie"],
            desc: String::new(),
            age: 2 * DAY,
        })
        .await?;
    s.live(&w11, 6, 1, None, 3 * HOUR).await?;
    s.fixture("W10", json!({"infohash": w10}));
    s.fixture("W11", json!({"infohash": w11}));

    // W12: anime with Japanese audio and English signs & songs subtitles.
    let w12_title = "[WebcheckSubs] Sky Garden Chronicles - 07 [1080p][HEVC][AAC].mkv";
    let w12_size = 600 * MB;
    let (w12, _) = s
        .nostr(Nt {
            key: &pubs[5],
            title: w12_title.into(),
            files: vec![(w12_title.into(), w12_size)],
            tags: vec!["anime"],
            desc: String::new(),
            age: 12 * HOUR,
        })
        .await?;
    s.link(&w12, mid("Sky Garden Chronicles"), Some(1), Some(7))
        .await?;
    s.live(&w12, 64, 9, None, HOUR).await?;
    s.probe(
        &w12,
        vec![video_file(
            0,
            w12_size,
            json!({"container": "matroska", "duration_ms": 1_420_000u64,
                "video": [{"codec": "hevc", "width": 1920, "height": 1080, "bit_depth": 10}],
                "audio": [{"codec": "aac", "channels": 2, "lang": "jpn", "kinds": ["original"]}],
                "subs": [{"codec": "ass", "lang": "eng", "kinds": ["signs"],
                          "name": "Signs & Songs"},
                         {"codec": "ass", "lang": "eng", "name": "Full Subtitles"}]}),
        )],
        "W12",
    )
    .await?;
    s.fixture("W12", json!({"infohash": w12, "title": w12_title}));

    // W13–W17: file kinds of every probed file (D137). W13's text file is not the largest,
    // W14's JPEG is unverified, W15 holds three document labels, W16 an installer beside an
    // archive, W17 only a .NET assembly (`exe.pe` must not match it).
    // (path, label, size, verified)
    type KindFile = (&'static str, &'static str, u64, bool);
    let kinds: [(&str, &str, &[KindFile]); 5] = [
        (
            "W13",
            "Webcheck.Linux.Live.2025.amd64",
            &[
                ("webcheck-live-2025-amd64.iso", "disc.iso9660", 3 * GB, true),
                ("SHA256SUMS", "text.checksum", 2_000, false),
            ],
        ),
        (
            "W14",
            "Webcheck.Quartet.Studio.Album.2024.FLAC",
            &[
                ("01 - Opening.flac", "audio.flac", 40 * MB, true),
                ("02 - Second Movement.flac", "audio.flac", 38 * MB, true),
                ("cover.jpg", "image.jpeg", 2 * MB, false),
            ],
        ),
        (
            "W15",
            "Webcheck.Reading.Bundle.2025.EPUB.PDF.CBZ",
            &[
                ("Webcheck Novel.epub", "doc.epub", 3 * MB, true),
                ("Webcheck Manual.pdf", "doc.pdf", 9 * MB, true),
                ("Webcheck Comic 01.cbz", "doc.cbz", 80 * MB, true),
            ],
        ),
        (
            "W16",
            "Webcheck.Studio.Tools.2025.x64",
            &[
                (
                    "Webcheck.Studio.Tools.2025.x64.zip",
                    "archive.zip",
                    900 * MB,
                    true,
                ),
                ("setup.exe", "exe.pe.nsis", 120 * MB, true),
                ("tools/webcheck-cli.exe", "exe.pe", 8 * MB, true),
                ("redist/webcheck-runtime.msi", "package.msi", 30 * MB, true),
            ],
        ),
        (
            "W17",
            "Webcheck.Dotnet.Utility.1.2",
            &[("WebcheckUtility.dll", "exe.pe.dotnet", 2 * MB, true)],
        ),
    ];
    for (name, title, files) in kinds {
        let (h, _) = s
            .nostr(Nt {
                key: &pubs[6],
                title: title.into(),
                files: files
                    .iter()
                    .map(|(p, _, size, _)| (format!("{title}/{p}"), *size))
                    .collect(),
                tags: vec!["software"],
                desc: format!("{title}: file kinds for the local web check."),
                age: 3 * DAY,
            })
            .await?;
        s.probe(
            &h,
            files
                .iter()
                .enumerate()
                .map(|(i, (_, label, size, verified))| ProbeFile {
                    i: i as u32,
                    size: *size,
                    label: (*label).into(),
                    confidence: 95,
                    verified: *verified,
                    ..Default::default()
                })
                .collect(),
            name,
        )
        .await?;
        s.live(&h, 12, 2, None, 3 * HOUR).await?;
        s.fixture(name, json!({"infohash": h, "title": title}));
    }

    // ---- the bulk: Nostr torrents in every category ------------------------------------------
    let movies: Vec<&MediaRow> = MEDIA.iter().filter(|m| m.kind == "movie").collect();
    let res = ["720p", "1080p", "2160p"];
    let langs = ["MULTi.VFF", "FRENCH", "VOSTFR", "ENG"];
    let codecs = ["x264", "x265", "AV1"];
    let hdrs = ["", ".HDR10", ".DV"];
    let audios = ["DTS", "TrueHD.Atmos", "AAC"];
    let sources = ["BluRay", "WEB-DL", "REMUX"];
    let mut bulk = 0u64;
    for i in 0..60usize {
        let m = movies[i % movies.len()];
        let r = res[i % 3];
        let title = format!(
            "{}.{}.{}.{}.{}{}.{}.{}-WEBCHECK",
            slug(m.title),
            m.year,
            langs[i % 4],
            r,
            sources[(i / 3) % 3],
            if r == "2160p" { hdrs[(i / 2) % 3] } else { "" },
            audios[(i / 4) % 3],
            codecs[(i / 5) % 3],
        );
        let size = match r {
            "720p" => 900 * MB,
            "1080p" => 3 * GB,
            _ => 18 * GB,
        } + (i as u64) * MB;
        let k = &pubs[i % 6];
        let (h, _) = s
            .nostr(Nt {
                key: k,
                title: title.clone(),
                files: vec![
                    (format!("{title}/{title}.mkv"), size),
                    (format!("{title}/Subs/French.srt"), 80_000),
                    (format!("{title}/{title}.nfo"), 4_000),
                ],
                tags: vec!["movie"],
                desc: String::new(),
                age: (i as i64 % 45) * DAY + (i as i64) * HOUR,
            })
            .await?;
        let mi = MEDIA
            .iter()
            .position(|x| x.title == m.title)
            .expect("media");
        s.link(&h, media_ids[mi], None, None).await?;
        // Every third movie probed (labels only, no tracks), so the File kind filter and the
        // Stats "File kinds" card have counts that differ (D137, D139): video and subtitles,
        // and on every sixth the .nfo as text.
        if i % 3 == 0 {
            let mut files = vec![
                kind_file(0, size, "video.mkv", true),
                kind_file(1, 80_000, "subtitle.srt", false),
            ];
            if i % 6 == 0 {
                files.push(kind_file(2, 4_000, "text.nfo", false));
            }
            s.probe(&h, files, &format!("bulk movie {i}")).await?;
        }
        if i % 5 != 0 {
            s.live(
                &h,
                ((i * 13) % 90) as u32,
                ((i * 7) % 20) as u32,
                None,
                (i as i64 % 30) * HOUR,
            )
            .await?;
        }
        bulk += 1;
    }
    for i in 0..16usize {
        let m = &MEDIA[13 + i % 7];
        let title = format!(
            "{}.S{:02}E{:02}.{}.{}.WEB-DL.{}-WEBCHECK",
            slug(m.title),
            1 + i % 3,
            1 + i % 8,
            langs[i % 4],
            res[1 + i % 2],
            codecs[i % 2],
        );
        let (h, _) = s
            .nostr(Nt {
                key: &pubs[i % 5],
                title: title.clone(),
                files: vec![(format!("{title}.mkv"), 1200 * MB + i as u64 * MB)],
                tags: vec!["tv"],
                desc: String::new(),
                age: (i as i64 + 1) * 2 * DAY,
            })
            .await?;
        s.link(
            &h,
            media_ids[13 + i % 7],
            Some(1 + (i % 3) as i32),
            Some(1 + (i % 8) as i32),
        )
        .await?;
        s.live(&h, (i * 5) as u32 % 30, 1, None, 4 * HOUR).await?;
        bulk += 1;
    }
    for i in 0..10usize {
        let m = &MEDIA[20 + i % 5];
        let title = format!(
            "[WebcheckSubs] {} - {:02} [{}][VOSTFR].mkv",
            m.title,
            i + 1,
            res[1 + i % 2]
        );
        let (h, _) = s
            .nostr(Nt {
                key: &pubs[5],
                title: title.clone(),
                files: vec![(title.clone(), 500 * MB)],
                tags: vec!["anime"],
                desc: String::new(),
                age: (i as i64 + 1) * DAY,
            })
            .await?;
        s.link(&h, media_ids[20 + i % 5], Some(1), Some(i as i32 + 1))
            .await?;
        s.live(&h, 10 + i as u32, 2, None, 5 * HOUR).await?;
        bulk += 1;
    }
    // The last column is the probed label of `data.bin` (D137), "" = not probed.
    let others: [(&str, &str, u64, &str); 18] = [
        (
            "Webcheck.Band.Live.2019.FLAC.24bit",
            "music",
            900 * MB,
            "audio.flac",
        ),
        (
            "Orchestra.Webcheck.Symphonies.MP3.320",
            "music",
            300 * MB,
            "audio.mpeg",
        ),
        (
            "Webcheck.Audiobook.The.Long.Road.M4B",
            "audiobook",
            400 * MB,
            "audio.m4a",
        ),
        (
            "debian-13.1.0-amd64-netinst.iso",
            "linux",
            700 * MB,
            "disc.iso9660",
        ),
        (
            "Webcheck.Office.Suite.2025.x64",
            "software",
            2 * GB,
            "exe.pe.inno",
        ),
        (
            "fedora-workstation-42-x86_64.iso",
            "linux",
            2 * GB,
            "disc.iso9660",
        ),
        ("Webcheck.Puzzle.Quest.GOG", "game", 5 * GB, "archive.7z"),
        (
            "Webcheck.Kart.Switch.NSP",
            "game",
            8 * GB,
            "game.switch.nsp",
        ),
        ("Webcheck.Cookbook.2024.EPUB", "ebook", 20 * MB, "doc.epub"),
        ("Webcheck.Comics.Vol.1-5.CBZ", "comic", 600 * MB, "doc.cbz"),
        (
            "Webcheck.Manga.Tome.01.FRENCH.CBZ",
            "manga",
            120 * MB,
            "doc.cbz",
        ),
        (
            "Webcheck.Wallpapers.4K.Pack",
            "picture",
            1500 * MB,
            "image.png",
        ),
        (
            "Webcheck.Photo.Archive.2020",
            "image",
            3 * GB,
            "archive.rar5",
        ),
        ("Webcheck.Misc.Dataset.2025", "other", 10 * GB, ""),
        ("Webcheck.Fonts.Collection", "other", 200 * MB, "font.ttf"),
        ("Webcheck.Podcast.Season.3", "audio", 800 * MB, "audio.mpeg"),
        (
            "Webcheck.Retro.Games.Pack.psx",
            "psx",
            4 * GB,
            "game.ps1.bin",
        ),
        ("Webcheck.Lecture.Notes.PDF", "book", 50 * MB, "doc.pdf"),
    ];
    for (i, (title, tag, size, label)) in others.iter().enumerate() {
        let (h, _) = s
            .nostr(Nt {
                key: &pubs[6 + i % 2],
                title: (*title).into(),
                files: vec![(format!("{title}/data.bin"), *size)],
                tags: vec![tag],
                desc: format!("{title}: seeded for the local web check."),
                age: (i as i64 + 2) * DAY,
            })
            .await?;
        if !label.is_empty() {
            s.probe(&h, vec![kind_file(0, *size, label, i % 4 != 1)], title)
                .await?;
        }
        if i % 3 != 2 {
            s.live(&h, (i * 11 % 50) as u32, 3, None, 7 * HOUR).await?;
        }
        bulk += 1;
    }

    // ---- DHT-only torrents ------------------------------------------------------------------
    let vias = ["sample", "get_peers", "announce"];
    for i in 0..60usize {
        let (title, cat) = match i % 6 {
            0 => (
                format!(
                    "Midnight.Cartography.2018.{}.BluRay.x265-DHT{i}",
                    res[i % 3]
                ),
                "video",
            ),
            1 => (format!("Some.Album.{i}.FLAC"), "audio"),
            2 => (
                format!("[DHTSubs] Wind Courier - {:02} [1080p].mkv", i),
                "anime",
            ),
            3 => (
                format!(
                    "Station.Nine.S02E{:02}.FRENCH.1080p.WEB.x264-DHT",
                    i % 10 + 1
                ),
                "video",
            ),
            4 => (format!("tool-{i}-linux-x86_64.tar.gz"), "application"),
            _ => (
                format!("Les.Ombres.du.Nord.2012.MULTi.1080p.WEB-DL.x264-DHT{i}"),
                "video",
            ),
        };
        // The server classifies a dict by its files.
        let file = match cat {
            "audio" => format!("{title}/01 - Track.flac"),
            "application" => title.clone(),
            _ => format!("{title}.mkv"),
        };
        let h = s
            .dht(
                &title,
                &[(file, GB + i as u64 * 10 * MB)],
                cat,
                vias[i % 3],
                i % 30,
                (i as i64 % 40) * DAY + i as i64 * 600,
            )
            .await?;
        if i % 6 == 0 {
            s.link(&h, mid("Midnight Cartography"), None, None).await?;
        }
        // Some DHT rows are seed-checked (they then show in browse, D76).
        if i % 4 == 0 {
            s.live(&h, (i % 17) as u32, 1, Some((i % 23) as u32), 9 * HOUR)
                .await?;
        }
    }
    // Twenty Nostr torrents also on the DHT ("both").
    let both: Vec<String> = sqlx::query_scalar(
        "SELECT encode(t.infohash, 'hex') FROM torrents t
         WHERE t.fetched_at IS NULL
           AND EXISTS (SELECT 1 FROM listings l
                       WHERE l.torrent_id = t.id AND l.category = 'video')
         ORDER BY t.infohash LIMIT 20",
    )
    .fetch_all(s.pool())
    .await?;
    for (i, h) in both.iter().enumerate() {
        s.also_dht(h, vias[i % 3], 5, (i as i64 + 1) * DAY).await?;
    }
    s.fixture(
        "counts",
        json!({"bulk_nostr": bulk, "dht_only": 60, "both": both.len()}),
    );

    // ---- saved searches ---------------------------------------------------------------------
    let q = |f: &dyn Fn(&mut SearchQuery)| {
        let mut q = SearchQuery {
            descending: true,
            ..Default::default()
        };
        f(&mut q);
        q
    };
    for (name, query, notify) in
        [
            (
                "Dune 4K",
                q(&|q: &mut SearchQuery| {
                    q.text = "dune".into();
                    q.resolutions = vec!["2160p".into()];
                }),
                true,
            ),
            (
                "French SDH subtitles",
                q(&|q: &mut SearchQuery| {
                    q.probe_languages = vec!["fre".into()];
                    q.probe_sub_kinds = vec!["sdh".into()];
                }),
                false,
            ),
            ("All torrents", q(&|_: &mut SearchQuery| {}), false),
            (
                "<img src=x onerror=console.error('XSS-FIRED')>",
                q(&|q: &mut SearchQuery| {
                    q.media_kinds = vec![magnetar_core::model::MediaKind::Series]
                }),
                false,
            ),
        ]
    {
        s.store
            .put_saved_search(&SavedSearch {
                id: 0,
                name: name.into(),
                query,
                notify,
                last_checked: Some(now - 20 * 60),
                last_seen_created_at: None,
            })
            .await?;
    }

    // ---- activity series --------------------------------------------------------------------
    let hours = 60 * 24;
    let first = (now / HOUR) * HOUR - (hours - 1) * HOUR;
    for (mi, metric) in stats::METRICS.iter().enumerate() {
        if matches!(*metric, stats::TORRENTS_TOTAL | stats::TORRENTS_PUBLISHED) {
            continue;
        }
        let mut buckets = Vec::new();
        let mut values = Vec::new();
        for h in 0..hours {
            let b = first + h * HOUR;
            let hour_of_day = (b / HOUR) % 24;
            let v = if *metric == stats::DB_SIZE {
                (2 << 30) + h * 3_000_000
            } else {
                let wave = 10 + (hour_of_day - 12).abs() * 3;
                ((wave * (mi as i64 + 2)) + (h % 7) * 5) / 2
            };
            buckets.push(b);
            values.push(v);
        }
        sqlx::query(
            "INSERT INTO stats_series (metric, bucket_at, value)
             SELECT $1, to_timestamp(u.b), u.v FROM unnest($2::bigint[], $3::bigint[]) AS u(b, v)
             ON CONFLICT (metric, bucket_at) DO UPDATE SET value = EXCLUDED.value",
        )
        .bind(*metric)
        .bind(buckets)
        .bind(values)
        .execute(s.pool())
        .await?;
    }
    series::published(s.pool(), now).await?;

    // ---- relays -----------------------------------------------------------------------------
    #[allow(clippy::type_complexity)]
    let relays: [(&str, &str, i64, i64, Option<&str>, &str, i32); 12] = [
        (
            "wss://relay.webcheck-one.example",
            "seed",
            4200,
            900,
            None,
            "FR",
            16276,
        ),
        (
            "wss://relay.webcheck-two.example",
            "seed",
            3100,
            640,
            None,
            "DE",
            24940,
        ),
        (
            "wss://nos.webcheck.example",
            "nip66",
            2500,
            300,
            None,
            "US",
            13335,
        ),
        (
            "wss://monitor.webcheck.example",
            "nip66",
            800,
            120,
            None,
            "NL",
            14061,
        ),
        (
            "wss://inbox.webcheck.example",
            "nip65",
            600,
            80,
            None,
            "US",
            16509,
        ),
        (
            "wss://outbox.webcheck.example",
            "nip65",
            450,
            40,
            None,
            "JP",
            2516,
        ),
        (
            "wss://contacts.webcheck.example",
            "kind3",
            300,
            25,
            None,
            "BR",
            28573,
        ),
        (
            "wss://hint.webcheck.example",
            "hint",
            120,
            9,
            None,
            "CA",
            577,
        ),
        (
            "wss://manual.webcheck.example",
            "manual",
            90,
            5,
            None,
            "FR",
            12322,
        ),
        ("wss://203.0.113.9", "nip66", 60, 3, None, "GB", 2856),
        (
            "wss://broken.webcheck.example",
            "seed",
            0,
            0,
            Some("connect: refused"),
            "",
            0,
        ),
        (
            "wss://quiet.webcheck.example",
            "kind3",
            0,
            0,
            None,
            "SE",
            3301,
        ),
    ];
    for (i, (url, source, events, torrents, err, cc, asn)) in relays.iter().enumerate() {
        sqlx::query(
            "INSERT INTO relays (url, source, enabled, last_ok_at, last_error,
                 consecutive_failures, events_found, torrents_found, geo_cc, geo_asn,
                 geo_checked_at)
             VALUES ($1, $2, true, to_timestamp($3), $4, $5, $6, $7, $8, $9, to_timestamp($10))
             ON CONFLICT (url) DO NOTHING",
        )
        .bind(url)
        .bind(source)
        .bind(err.is_none().then_some(now - (i as i64 + 1) * 600))
        .bind(err)
        .bind(if err.is_some() { 4 } else { 0 })
        .bind(events)
        .bind(torrents)
        .bind((!cc.is_empty()).then_some(*cc))
        .bind((*asn != 0).then_some(*asn))
        .bind(now - DAY)
        .execute(s.pool())
        .await?;
    }

    // ---- crawl map counters -----------------------------------------------------------------
    let countries = [
        ("FR", 16276),
        ("US", 13335),
        ("DE", 24940),
        ("NL", 14061),
        ("JP", 2516),
        ("BR", 28573),
        ("GB", 2856),
        ("CA", 577),
        ("SE", 3301),
        ("ES", 3352),
        ("IT", 3269),
        ("PL", 5617),
        ("RU", 12389),
        ("CN", 4134),
        ("IN", 9829),
        ("AU", 1221),
        ("KR", 4766),
        ("MX", 8151),
        ("AR", 7303),
        ("ZA", 37457),
        ("TR", 9121),
        ("UA", 15895),
        ("RO", 8708),
        ("CZ", 5610),
        ("FI", 790),
        ("NO", 2119),
        ("BE", 5432),
        ("CH", 3303),
        ("AT", 8447),
        ("PT", 3243),
    ];
    let layers: [(&str, &[&str]); 2] = [
        ("dht", &["hashes", "stored", "nodes"]),
        ("nostr", &["events", "torrents"]),
    ];
    let last_hour = (now / HOUR) * HOUR;
    for (layer, metrics) in layers {
        for (mi, metric) in metrics.iter().enumerate() {
            let mut ccs = Vec::new();
            let mut asns = Vec::new();
            let mut totals = Vec::new();
            for (ci, (cc, asn)) in countries.iter().enumerate() {
                ccs.push(cc.to_string());
                asns.push(*asn);
                totals.push(((30 - ci as i64) * (30 - ci as i64) * 40 + 7) / (mi as i64 + 1));
            }
            ccs.push(String::new());
            asns.push(0);
            totals.push(500 / (mi as i64 + 1));
            sqlx::query(
                "INSERT INTO geo_counts_total (layer, metric, cc, asn, value)
                 SELECT $1, $2, u.cc, u.asn, u.v
                 FROM unnest($3::text[], $4::int[], $5::bigint[]) AS u(cc, asn, v)",
            )
            .bind(layer)
            .bind(metric)
            .bind(&ccs)
            .bind(&asns)
            .bind(&totals)
            .execute(s.pool())
            .await?;
            let (mut b, mut c, mut a, mut v) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            for h in 0..48 {
                for (i, cc) in ccs.iter().enumerate() {
                    if (i + h as usize).is_multiple_of(3) {
                        continue;
                    }
                    b.push(last_hour - h * HOUR);
                    c.push(cc.clone());
                    a.push(asns[i]);
                    v.push((totals[i] / 200).max(1) + h % 5);
                }
            }
            sqlx::query(
                "INSERT INTO geo_counts_hourly (layer, metric, bucket_at, cc, asn, value)
                 SELECT $1, $2, to_timestamp(u.b), u.cc, u.asn, u.v
                 FROM unnest($3::bigint[], $4::text[], $5::int[], $6::bigint[])
                      AS u(b, cc, asn, v)",
            )
            .bind(layer)
            .bind(metric)
            .bind(b)
            .bind(c)
            .bind(a)
            .bind(v)
            .execute(s.pool())
            .await?;
        }
    }
    let as_names = [
        (16276, "OVH SAS"),
        (13335, "Cloudflare, Inc."),
        (24940, "Hetzner Online GmbH"),
        (14061, "DigitalOcean, LLC"),
        (2516, "KDDI CORPORATION"),
        (28573, "Claro NXT Telecomunicacoes Ltda"),
        (2856, "British Telecommunications PLC"),
        (577, "Bell Canada"),
        (3301, "Telia Company AB"),
        (12322, "Free SAS"),
    ];
    for (asn, org) in as_names {
        sqlx::query(
            "INSERT INTO geo_as_names (asn, org, updated_at) VALUES ($1, $2, to_timestamp($3))",
        )
        .bind(asn)
        .bind(org)
        .bind(now - DAY)
        .execute(s.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO app_state (key, num) VALUES ('crawl_map_since', $1)
         ON CONFLICT (key) DO UPDATE SET num = EXCLUDED.num, updated_at = now()",
    )
    .bind(now - 20 * DAY)
    .execute(s.pool())
    .await?;

    // ---- probe backfill queue ---------------------------------------------------------------
    let unprobed: Vec<i64> = sqlx::query_scalar(
        "SELECT t.id FROM torrents t
         WHERE NOT EXISTS (SELECT 1 FROM probes p WHERE p.torrent_id = t.id)
         ORDER BY t.infohash LIMIT 40",
    )
    .fetch_all(s.pool())
    .await?;
    let outcomes = [
        Some("no_peers"),
        Some("adult"),
        Some("oversize"),
        Some("timeout"),
        None,
    ];
    for (i, id) in unprobed.iter().enumerate() {
        // `probe_queue.state`: 0 waiting, 1 leased until `due`, 2 retry at `due`, 3 closed.
        #[allow(clippy::type_complexity)]
        let (state, due, attempts, outcome, worker, leased): (
            i16,
            Option<i64>,
            i16,
            Option<&str>,
            Option<&str>,
            Option<i64>,
        ) = match i % 8 {
            0..=2 => (0, None, 0, None, None, None),
            3 => (1, Some(now + 600), 1, None, Some("eee"), Some(now - 60)),
            4 => (2, Some(now + 3600), 2, Some("timeout"), None, None),
            _ => (3, None, 3, outcomes[i % outcomes.len()], None, None),
        };
        sqlx::query(
            "INSERT INTO probe_queue (torrent_id, rank, state, due_at, attempts, last_outcome,
                 worker, leased_at)
             VALUES ($1, $2, $3, to_timestamp($4), $5, $6, $7, to_timestamp($8))
             ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(now - i as i64 * 100)
        .bind(state)
        .bind(due)
        .bind(attempts)
        .bind(outcome)
        .bind(worker)
        .bind(leased)
        .execute(s.pool())
        .await?;
    }
    // ---- trackers -----------------------------------------------------------------------------
    // Ingest drops loopback trackers (nip35::valid_tracker), so the published ones never reach
    // the rows. Written here instead: the detail shows "Trackers (2)" and "Check now" scrapes
    // only 127.0.0.1:9 (DHT-only torrents have none; the check server runs with
    // MAGNETAR_LIVENESS_FALLBACK_TRACKERS=false, so nothing public is asked for them).
    // With a tracker to scrape, a checker without DHT may have them too (`liveness.dht_only`).
    sqlx::query(
        "WITH named AS (UPDATE listings SET trackers = $1 WHERE cardinality(trackers) = 0
                        RETURNING torrent_id)
         UPDATE liveness SET dht_only = false
         WHERE torrent_id IN (SELECT torrent_id FROM named) AND dht_only",
    )
    .bind(TRACKERS.iter().map(|t| t.to_string()).collect::<Vec<_>>())
    .execute(s.pool())
    .await?;

    s.fixture(
        "notes",
        json!({
            "trust": "scores are computed by the server's trust loop when it starts",
            "tmdb": "overviews are seeded in media_extra but shown only with TMDB on (off locally); posters 404 locally",
            "trackers": TRACKERS,
        }),
    );
    Ok(())
}
