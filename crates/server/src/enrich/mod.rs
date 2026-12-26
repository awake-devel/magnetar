//! What the matcher of `db::enrich` (D40) takes from outside the database: its settings, the
//! names parsed from a torrent, and the choice among IMDb candidates. The IMDb files are
//! [`imdb`]; the loop, the links and the queue are `crate::db::enrich`.

pub mod imdb;

use std::collections::HashMap;
use std::time::Duration;

use magnetar_core::enrich::ids::StrongIds;
use magnetar_core::enrich::imdb_match::{self, Candidate, normalize, query_keys, rank};
use magnetar_core::enrich::parse::{ParsedName, parse_torrent};
use magnetar_core::model::{Category, MediaKind, TorrentFile};

use crate::config::Config;

/// What the loop needs from `Config`.
#[derive(Clone, Debug)]
pub struct EnrichConfig {
    /// None = MAGNETAR_IMDB=false (strong IDs only).
    pub imdb: Option<imdb::ImdbConfig>,
    pub refresh: Duration,
    /// pg_trgm fallback for unmatched video titles.
    pub fuzzy: bool,
}

impl EnrichConfig {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            imdb: cfg.imdb.then(|| imdb::ImdbConfig {
                dir: cfg.dataset_dir(),
                akas: cfg.imdb_akas,
                base_url: imdb::BASE_URL.into(),
                min_titles: imdb::MIN_TITLES,
            }),
            refresh: Duration::from_secs(cfg.imdb_refresh_hours.max(1) * 3600),
            fuzzy: true,
        }
    }
}

/// The parsed names of a torrent, with a later name (largest video file) filling the first
/// one's missing year/season/episode when both name the same title.
pub fn parsed_names(title: &str, files: &[TorrentFile]) -> Vec<ParsedName> {
    let mut parsed = parse_torrent(title, files);
    if parsed.len() > 1 {
        let (head, tail) = parsed.split_at_mut(1);
        let p0 = &mut head[0];
        let n0 = normalize(&p0.title);
        for p in tail.iter() {
            if normalize(&p.title) == n0 {
                p0.year = p0.year.or(p.year);
                if p0.season.is_none() && p0.episode.is_none() {
                    p0.season = p.season;
                    p0.episode = p.episode;
                }
                p0.is_series |= p.is_series;
            }
        }
    }
    parsed
}

/// Exact title match over every parsed name; the most confident one wins (first on ties).
pub(crate) fn best_title(
    parsed: &[ParsedName],
    cands: &HashMap<String, Vec<Candidate>>,
) -> Option<(usize, imdb_match::Ranked)> {
    let mut best: Option<(usize, imdb_match::Ranked)> = None;
    for (i, p) in parsed.iter().enumerate() {
        let main: Vec<String> = imdb_match::name_keys(&p.title);
        let mut list: Vec<Candidate> = Vec::new();
        for k in query_keys(p) {
            for c in cands.get(&k).into_iter().flatten() {
                let mut c = c.clone();
                c.main_title = main.contains(&k);
                match list.iter_mut().find(|x| x.id == c.id) {
                    Some(x) => x.main_title |= c.main_title,
                    None => list.push(c),
                }
            }
        }
        if let Some(r) = rank(p, &list)
            && best
                .as_ref()
                .is_none_or(|(_, b)| r.confidence > b.confidence)
        {
            best = Some((i, r));
        }
    }
    best
}

/// An offline title match.
#[derive(Clone, Debug)]
pub struct TitleMatch {
    /// tconst number.
    pub imdb: u32,
    pub confidence: f32,
    pub parsed: ParsedName,
    pub fuzzy: bool,
}

/// Kind for a row created from a torrent.
pub(crate) fn fallback_kind(
    category: Category,
    ids: &StrongIds,
    parsed: Option<&ParsedName>,
) -> MediaKind {
    if category == Category::Anime
        || ids.mal.is_some()
        || ids.anilist.is_some()
        || ids.anidb.is_some()
    {
        MediaKind::Anime
    } else if ids.tmdb_movie.is_some() {
        MediaKind::Movie
    } else if ids.tmdb_tv.is_some() || ids.tvdb.is_some() || parsed.is_some_and(|p| p.is_series) {
        MediaKind::Series
    } else {
        MediaKind::Movie
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_kinds() {
        let tv = StrongIds {
            tmdb_tv: Some(1),
            ..Default::default()
        };
        assert_eq!(fallback_kind(Category::Video, &tv, None), MediaKind::Series);
        assert_eq!(fallback_kind(Category::Anime, &tv, None), MediaKind::Anime);
        let mut ids = StrongIds {
            tmdb_movie: Some(2),
            ..Default::default()
        };
        assert_eq!(fallback_kind(Category::Video, &ids, None), MediaKind::Movie);
        ids.mal = Some(3);
        assert_eq!(fallback_kind(Category::Video, &ids, None), MediaKind::Anime);
    }
}
