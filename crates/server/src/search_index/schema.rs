//! Index schema (D43): one document per infohash, built from its non-blocked events.
//!
//! Text fields share one analyzer (split on anything but letters/digits, lowercase, ASCII
//! folding: `Été` == `ete`); no stop words, no stemming. Numbers are stored and fast (filters and
//! sorts read the fast columns). `FACETS` lists the keyword fields the facet API counts and the
//! release/media filters of D44 test; adding one means a new entry here and a higher
//! [`VERSION`], which rebuilds the index on the next start.

use magnetar_core::model::{Category, MediaKind, Origin};
use magnetar_core::release::ReleaseAttrs;
use tantivy::schema::{
    FAST, Field, IndexRecordOption, NumericOptions, STORED, STRING, Schema, TextFieldIndexing,
    TextOptions,
};
use tantivy::tokenizer::{
    AsciiFoldingFilter, LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer,
};
use tantivy::{TantivyDocument, Term};

pub const TOKENIZER: &str = "magnetar";

/// Raise it on any change to fields, analyzer or document contents: a new index is built. The old
/// one answers meanwhile when [`Fields::of`] can read it, so a changed analyzer also needs
/// another name in `TOKENIZER`: queries on the old index would be split in the new way.
/// 2: release attributes (D44): `attrs`, `year`, the attribute facets, `year` facet = media
/// year else parsed year.
/// 3: `adult` (D52): canonical category `porn` or a DHT row classified `porn`.
/// 4: DHT documents (D51): stored `origin`, facet `origin` (`nostr` / `dht`), DHT titles and
/// file names searchable, `eligible_trust` lifted to `TRUSTED` when a DHT row exists.
/// 5: header-probe facets (D122): `probe_language probe_subtitles probe_resolution probe_codec
/// probe_hdr probe_audio` from the tags of the probe.
/// 6: probe kinds (D125): `probe_sub_kind probe_audio_kind probe_sub_format`, and the internal
/// pair facets `probe_sub_pair probe_audio_pair`.
/// 7: file kinds (D137): `probe_file_kind`, the groups (`fg:`) and labels (`fk:`) of every
/// probed file.
/// 8: the database of `crate::db`: a document is known by `torrents.id`, and of the seed check it
/// holds `liveness.indexed_peers` alone. A page takes the counts it shows from Postgres, so a
/// check that moves them little rewrites no document.
pub const VERSION: u32 = 8;

/// Descriptions are indexed up to this many characters (lower weight, mostly boilerplate).
pub const DESCRIPTION_CHARS: i32 = 2000;
/// File names are indexed up to this many characters of `files_text` per torrent.
pub const FILES_CHARS: i32 = 16 * 1024;

/// Unknown numbers are stored as this (sizes, peers, media fields).
pub const NONE: i64 = -1;
/// `publisher_trust` of a publisher with a local trust override: passes any threshold.
pub const TRUSTED: i64 = 1000;

pub fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(64))
        .filter(LowerCaser)
        .filter(AsciiFoldingFilter)
        .build()
}

/// A keyword field the facet API counts and the D44 filters test.
pub struct FacetDef {
    pub name: &'static str,
    pub values: fn(&IndexDoc) -> Vec<String>,
}

pub const FACETS: &[FacetDef] = &[
    FacetDef {
        name: "category",
        values: |d| vec![d.category.as_str().to_string()],
    },
    FacetDef {
        name: "category_path",
        values: |d| d.category_path.iter().map(|c| c.to_lowercase()).collect(),
    },
    FacetDef {
        name: "media_kind",
        values: |d| {
            d.media
                .iter()
                .map(|m| media_kind_str(m.kind).to_string())
                .collect()
        },
    },
    FacetDef {
        name: "genre",
        // Sources disagree on case (IMDb `Drama`, anime lists `drama`).
        values: |d| {
            let mut g: Vec<String> = d
                .media
                .iter()
                .flat_map(|m| m.genres.iter().map(|g| g.trim().to_lowercase()))
                .filter(|g| !g.is_empty())
                .collect();
            g.sort_unstable();
            g.dedup();
            g
        },
    },
    FacetDef {
        name: "year",
        values: |d| d.year().map(|y| y.to_string()).into_iter().collect(),
    },
    // Release attributes (D44), lowercase codes of `ReleaseAttrs`.
    FacetDef {
        name: "language",
        values: |d| attr_list(d, |a| &a.languages),
    },
    FacetDef {
        name: "subtitles",
        values: |d| attr_list(d, |a| &a.subtitles),
    },
    FacetDef {
        name: "resolution",
        values: |d| attr_one(d, |a| &a.resolution),
    },
    FacetDef {
        name: "source",
        values: |d| attr_one(d, |a| &a.source),
    },
    FacetDef {
        name: "codec",
        values: |d| attr_one(d, |a| &a.video_codec),
    },
    FacetDef {
        name: "hdr",
        values: |d| attr_list(d, |a| &a.hdr),
    },
    FacetDef {
        name: "audio",
        values: |d| attr_list(d, |a| &a.audio),
    },
    FacetDef {
        name: "channels",
        values: |d| attr_one(d, |a| &a.channels),
    },
    FacetDef {
        name: "edition",
        values: |d| attr_list(d, |a| &a.editions),
    },
    FacetDef {
        name: "format",
        values: |d| attr_list(d, |a| &a.formats),
    },
    FacetDef {
        name: "group",
        values: |d| attr_one(d, |a| &a.group),
    },
    // Where the torrent is known from (D51): `nostr`, `dht`, or both values.
    FacetDef {
        name: "origin",
        values: |d| d.origin.sources().into_iter().map(str::to_string).collect(),
    },
    // Header probes (D122): what the files hold, from `probes.tags`
    // (`probes::facet_values`); empty for a torrent never probed.
    FacetDef {
        name: "probe_language",
        values: |d| crate::probes::facet_values("probe_language", &d.probe_tags),
    },
    FacetDef {
        name: "probe_subtitles",
        values: |d| crate::probes::facet_values("probe_subtitles", &d.probe_tags),
    },
    FacetDef {
        name: "probe_resolution",
        values: |d| crate::probes::facet_values("probe_resolution", &d.probe_tags),
    },
    FacetDef {
        name: "probe_codec",
        values: |d| crate::probes::facet_values("probe_codec", &d.probe_tags),
    },
    FacetDef {
        name: "probe_hdr",
        values: |d| crate::probes::facet_values("probe_hdr", &d.probe_tags),
    },
    FacetDef {
        name: "probe_audio",
        values: |d| crate::probes::facet_values("probe_audio", &d.probe_tags),
    },
    // Track kinds (D125). The pair facets hold `{lang}:{kind}` of single tracks: the filter a
    // language and a kind of the same family become (`probes::search_filters`), and what the
    // language and kind facets are counted on then (`collect::Project`).
    FacetDef {
        name: "probe_sub_kind",
        values: |d| crate::probes::facet_values("probe_sub_kind", &d.probe_tags),
    },
    FacetDef {
        name: "probe_audio_kind",
        values: |d| crate::probes::facet_values("probe_audio_kind", &d.probe_tags),
    },
    FacetDef {
        name: "probe_sub_format",
        values: |d| crate::probes::facet_values("probe_sub_format", &d.probe_tags),
    },
    FacetDef {
        name: "probe_sub_pair",
        values: |d| crate::probes::facet_values("probe_sub_pair", &d.probe_tags),
    },
    FacetDef {
        name: "probe_audio_pair",
        values: |d| crate::probes::facet_values("probe_audio_pair", &d.probe_tags),
    },
    // File kinds (D137): groups (no dot) and labels (with a dot) in one column, so both levels
    // are counted disjunctively against the one file-kind filter.
    FacetDef {
        name: "probe_file_kind",
        values: |d| crate::probes::facet_values("probe_file_kind", &d.probe_tags),
    },
];

fn attr_list(d: &IndexDoc, f: fn(&ReleaseAttrs) -> &Vec<String>) -> Vec<String> {
    d.attrs.as_ref().map(|a| f(a).clone()).unwrap_or_default()
}

fn attr_one(d: &IndexDoc, f: fn(&ReleaseAttrs) -> &Option<String>) -> Vec<String> {
    d.attrs
        .as_ref()
        .and_then(|a| f(a).clone())
        .into_iter()
        .collect()
}

pub fn media_kind_str(k: MediaKind) -> &'static str {
    match k {
        MediaKind::Movie => "movie",
        MediaKind::Series => "series",
        MediaKind::Anime => "anime",
    }
}

pub fn category_code(c: Category) -> u64 {
    Category::ALL.iter().position(|x| *x == c).unwrap_or(0) as u64
}

pub fn category_from_code(code: u64) -> Category {
    Category::ALL
        .get(code as usize)
        .copied()
        .unwrap_or(Category::Other)
}

#[derive(Clone, Debug, PartialEq)]
pub struct DocMedia {
    pub id: i64,
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<i32>,
    pub rating: Option<f32>,
    pub genres: Vec<String>,
}

/// Everything one document holds, assembled from Postgres (`source::Source::load`).
#[derive(Clone, Debug, PartialEq)]
pub struct IndexDoc {
    pub infohash: String,
    /// `torrents.id`: what the document is deleted and replaced by. It never leaves the server.
    pub torrent_id: i64,
    /// The file list of the names shown, None without files.
    pub files_variant: Option<i16>,
    /// Canonical event (highest trust, then oldest, then lowest id; D6).
    pub event_id: String,
    pub pubkey: String,
    /// Distinct publishers of the non-blocked events.
    pub publishers: Vec<String>,
    /// Per publisher (same order): its best event trust, `TRUSTED` with a local trust override.
    pub publisher_trust: Vec<i64>,
    /// Canonical title first, then other events' distinct titles.
    pub titles: Vec<String>,
    pub files_text: String,
    pub description: String,
    pub category: Category,
    pub category_path: Vec<String>,
    pub created_at: i64,
    pub total_size: Option<u64>,
    pub file_count: u32,
    /// The canonical event's trust (the highest).
    pub trust: u8,
    pub pow_bits: u8,
    pub source_url: Option<String>,
    /// What filters and sorts read: the most peers the last answer found.
    pub best_peers: Option<u32>,
    pub media: Option<DocMedia>,
    /// Parsed release attributes (`torrents.attrs`, D44); None before they were computed.
    pub attrs: Option<ReleaseAttrs>,
    /// A DHT row of this infohash is classified `porn` (D52).
    pub dht_adult: bool,
    /// Nostr events, a DHT row, or both (D51). A DHT-only document has no event, publisher or
    /// trust (`event_id`, `pubkey` empty).
    pub origin: Origin,
    /// `probes.tags` (D117, D122): `r:2160p`, `a:fre`, …; empty when never probed.
    pub probe_tags: Vec<String>,
}

impl IndexDoc {
    /// The linked media's year, else the year in the release name (D44 year filter).
    pub fn year(&self) -> Option<i32> {
        self.media
            .as_ref()
            .and_then(|m| m.year)
            .or_else(|| self.attrs.as_ref().and_then(|a| a.year))
    }

    /// Hidden unless the query asks for adult content (D52).
    pub fn adult(&self) -> bool {
        self.category == Category::Porn || self.dht_adult
    }

    /// The trust a `min_trust` threshold is compared with: the best publisher's, and
    /// `TRUSTED` when the DHT holds the infohash (D51: its name and files are bound to the
    /// infohash, no publisher's claim is involved, so DHT results mix in equally).
    pub fn eligible_trust(&self) -> i64 {
        let best = self
            .publisher_trust
            .iter()
            .copied()
            .max()
            .unwrap_or(i64::from(self.trust));
        if self.origin.has_dht() {
            best.max(TRUSTED)
        } else {
            best
        }
    }
}

#[derive(Clone)]
pub struct Fields {
    pub schema: Schema,
    pub infohash: Field,
    pub torrent_id: Field,
    pub files_variant: Field,
    pub event_id: Field,
    pub pubkey: Field,
    pub publishers: Field,
    pub title: Field,
    pub files: Field,
    pub description: Field,
    pub source_url: Field,
    pub media_title: Field,
    pub media_kind: Field,
    pub category: Field,
    pub created_at: Field,
    pub total_size: Field,
    pub file_count: Field,
    pub trust: Field,
    /// Best `publisher_trust` (fast): the document passes `min_trust` iff this reaches it.
    pub eligible_trust: Field,
    /// Stored, one per publisher: publisher_count under a threshold = values reaching it.
    pub publisher_trust: Field,
    pub pow_bits: Field,
    pub best_peers: Field,
    pub media_id: Field,
    pub media_year: Field,
    /// IMDb-style rating × 10 (NONE when unknown).
    pub media_rating: Field,
    /// Media year, else parsed year (NONE when unknown).
    pub year: Field,
    /// `ReleaseAttrs` as JSON (stored).
    pub attrs: Field,
    /// 1 = adult (D52), fast.
    pub adult: Field,
    /// `nostr` | `dht` | `both` (D51), stored.
    pub origin: Field,
    /// One keyword field per `FACETS` entry, same order; None in an index older than the facet.
    pub facets: Vec<Option<Field>>,
}

pub fn facet_field_name(name: &str) -> String {
    format!("f_{name}")
}

impl Default for Fields {
    fn default() -> Self {
        let mut b = Schema::builder();
        let text = |stored: bool| {
            let o = TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer(TOKENIZER)
                    .set_index_option(IndexRecordOption::WithFreqs),
            );
            if stored { o.set_stored() } else { o }
        };
        let num: NumericOptions = NumericOptions::default().set_fast().set_stored();
        let infohash = b.add_text_field("infohash", STRING | STORED);
        let torrent_id = b.add_i64_field(
            "torrent_id",
            NumericOptions::default().set_indexed().set_stored(),
        );
        let files_variant =
            b.add_i64_field("files_variant", NumericOptions::default().set_stored());
        let event_id = b.add_text_field("event_id", STORED);
        let pubkey = b.add_text_field("pubkey", STORED);
        let publishers = b.add_text_field("publishers", STRING);
        let title = b.add_text_field("title", text(true));
        let files = b.add_text_field("files", text(false));
        let description = b.add_text_field("description", text(false));
        let source_url = b.add_text_field("source_url", STORED);
        let media_title = b.add_text_field("media_title", STORED);
        let media_kind = b.add_text_field("media_kind", STORED);
        let category = b.add_u64_field("category", num.clone());
        let created_at = b.add_i64_field("created_at", num.clone());
        let total_size = b.add_i64_field("total_size", num.clone());
        let file_count = b.add_i64_field("file_count", num.clone());
        let trust = b.add_i64_field("trust", num.clone());
        let eligible_trust =
            b.add_i64_field("eligible_trust", NumericOptions::default().set_fast());
        let publisher_trust =
            b.add_i64_field("publisher_trust", NumericOptions::default().set_stored());
        let pow_bits = b.add_i64_field("pow_bits", num.clone());
        let best_peers = b.add_i64_field("best_peers", num.clone());
        let media_id = b.add_i64_field("media_id", num.clone());
        let media_year = b.add_i64_field("media_year", num.clone());
        let media_rating = b.add_i64_field("media_rating", num.clone());
        let year = b.add_i64_field("year", num);
        let attrs = b.add_text_field("attrs", STORED);
        let adult = b.add_u64_field("adult", NumericOptions::default().set_fast());
        let origin = b.add_text_field("origin", STORED);
        let facets = FACETS
            .iter()
            .map(|f| Some(b.add_text_field(&facet_field_name(f.name), STRING | FAST)))
            .collect();
        Fields {
            schema: b.build(),
            infohash,
            torrent_id,
            files_variant,
            event_id,
            pubkey,
            publishers,
            title,
            files,
            description,
            source_url,
            media_title,
            media_kind,
            category,
            created_at,
            total_size,
            file_count,
            trust,
            eligible_trust,
            publisher_trust,
            pow_bits,
            best_peers,
            media_id,
            media_year,
            media_rating,
            year,
            attrs,
            adult,
            origin,
            facets,
        }
    }
}

impl Fields {
    /// The fields of an index built with another version: every field of this one, by name
    /// and with the same options, except facets, which it may lack. None = it cannot be read.
    pub fn of(schema: Schema) -> Option<Self> {
        let want = Fields::default();
        if schema == want.schema {
            return Some(want);
        }
        let find = |f: Field| {
            let entry = want.schema.get_field_entry(f);
            let found = schema.get_field(entry.name()).ok()?;
            (schema.get_field_entry(found) == entry).then_some(found)
        };
        // A facet of the same name with other options is not one it lacks.
        let facets = want.facets.iter().flatten().map(|f| {
            let name = want.schema.get_field_name(*f);
            match schema.get_field(name) {
                Ok(_) => find(*f).map(Some),
                Err(_) => Some(None),
            }
        });
        Some(Fields {
            infohash: find(want.infohash)?,
            torrent_id: find(want.torrent_id)?,
            files_variant: find(want.files_variant)?,
            event_id: find(want.event_id)?,
            pubkey: find(want.pubkey)?,
            publishers: find(want.publishers)?,
            title: find(want.title)?,
            files: find(want.files)?,
            description: find(want.description)?,
            source_url: find(want.source_url)?,
            media_title: find(want.media_title)?,
            media_kind: find(want.media_kind)?,
            category: find(want.category)?,
            created_at: find(want.created_at)?,
            total_size: find(want.total_size)?,
            file_count: find(want.file_count)?,
            trust: find(want.trust)?,
            eligible_trust: find(want.eligible_trust)?,
            publisher_trust: find(want.publisher_trust)?,
            pow_bits: find(want.pow_bits)?,
            best_peers: find(want.best_peers)?,
            media_id: find(want.media_id)?,
            media_year: find(want.media_year)?,
            media_rating: find(want.media_rating)?,
            year: find(want.year)?,
            attrs: find(want.attrs)?,
            adult: find(want.adult)?,
            origin: find(want.origin)?,
            facets: facets.collect::<Option<_>>()?,
            schema,
        })
    }

    pub fn infohash_term(&self, infohash: &str) -> Term {
        Term::from_field_text(self.infohash, infohash)
    }

    /// The document of the torrent with this id.
    pub fn id_term(&self, torrent_id: i64) -> Term {
        Term::from_field_i64(self.torrent_id, torrent_id)
    }

    /// Every document with an event of `pubkey`.
    pub fn publisher_term(&self, pubkey: &str) -> Term {
        Term::from_field_text(self.publishers, pubkey)
    }

    pub fn document(&self, d: &IndexDoc) -> TantivyDocument {
        let mut doc = TantivyDocument::new();
        doc.add_text(self.infohash, &d.infohash);
        doc.add_i64(self.torrent_id, d.torrent_id);
        if let Some(v) = d.files_variant {
            doc.add_i64(self.files_variant, i64::from(v));
        }
        doc.add_text(self.event_id, &d.event_id);
        doc.add_text(self.pubkey, &d.pubkey);
        for p in &d.publishers {
            doc.add_text(self.publishers, p);
        }
        for t in &d.titles {
            doc.add_text(self.title, t);
        }
        if !d.files_text.is_empty() {
            doc.add_text(self.files, &d.files_text);
        }
        if !d.description.is_empty() {
            doc.add_text(self.description, &d.description);
        }
        if let Some(u) = &d.source_url {
            doc.add_text(self.source_url, u);
        }
        doc.add_u64(self.category, category_code(d.category));
        doc.add_i64(self.created_at, d.created_at);
        doc.add_i64(
            self.total_size,
            d.total_size
                .and_then(|s| i64::try_from(s).ok())
                .unwrap_or(NONE),
        );
        doc.add_i64(self.file_count, i64::from(d.file_count));
        doc.add_i64(self.trust, i64::from(d.trust));
        doc.add_i64(self.eligible_trust, d.eligible_trust());
        doc.add_text(self.origin, d.origin.as_str());
        for t in &d.publisher_trust {
            doc.add_i64(self.publisher_trust, *t);
        }
        doc.add_i64(self.pow_bits, i64::from(d.pow_bits));
        doc.add_i64(self.best_peers, d.best_peers.map_or(NONE, i64::from));
        match &d.media {
            Some(m) => {
                doc.add_text(self.media_title, &m.title);
                doc.add_text(self.media_kind, media_kind_str(m.kind));
                doc.add_i64(self.media_id, m.id);
                doc.add_i64(self.media_year, m.year.map_or(NONE, i64::from));
                doc.add_i64(
                    self.media_rating,
                    m.rating.map_or(NONE, |r| (r * 10.0).round() as i64),
                );
            }
            None => {
                doc.add_i64(self.media_id, NONE);
                doc.add_i64(self.media_year, NONE);
                doc.add_i64(self.media_rating, NONE);
            }
        }
        doc.add_i64(self.year, d.year().map_or(NONE, i64::from));
        doc.add_u64(self.adult, u64::from(d.adult()));
        if let Some(a) = &d.attrs
            && let Ok(j) = serde_json::to_string(a)
        {
            doc.add_text(self.attrs, j);
        }
        for (def, field) in FACETS.iter().zip(&self.facets) {
            let Some(field) = *field else { continue };
            for v in (def.values)(d) {
                doc.add_text(field, v);
            }
        }
        doc
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn with(change: impl FnOnce(&mut Vec<Value>)) -> Option<Fields> {
        let mut v = serde_json::to_value(&Fields::default().schema).unwrap();
        change(v.as_array_mut().unwrap());
        Fields::of(serde_json::from_value(v).unwrap())
    }

    fn at(v: &mut [Value], name: &str) -> usize {
        v.iter().position(|e| e["name"] == name).unwrap()
    }

    /// What an index of another version may lack: a facet, nothing else.
    #[test]
    fn fields_of_another_version() {
        let now = Fields::default();
        assert_eq!(with(|_| {}).unwrap().title, now.title);
        // Other places, one facet less, a field this version does not know.
        let f = with(|v| {
            let (title, facet) = (at(v, "title"), at(v, "f_category"));
            let last = v.len() - 1;
            v.swap(title, last);
            let gone = v.iter().position(|e| e["name"] == "f_category").unwrap();
            assert_eq!(gone, facet);
            let mut extra = v[facet].clone();
            extra["name"] = "f_later".into();
            v[facet] = extra;
        })
        .unwrap();
        assert_ne!(f.title, now.title);
        assert_eq!(f.schema.get_field_name(f.title), "title");
        assert_eq!(f.facets.iter().filter(|f| f.is_none()).count(), 1);
        assert_eq!(f.facets.len(), FACETS.len());
        // Without `torrent_id`: an index of the database before `crate::db` (version 7), whose
        // documents are known by their infohash.
        for missing in ["title", "infohash", "publishers", "torrent_id"] {
            let f = with(|v| {
                let i = at(v, missing);
                v.remove(i);
            });
            assert!(f.is_none(), "without {missing}");
        }
        // The same name with other options would be read wrongly.
        for changed in ["title", "f_category"] {
            let f = with(|v| {
                let (from, to) = (at(v, "infohash"), at(v, changed));
                v[to]["options"] = v[from]["options"].clone();
                v[to]["options"]["fast"] = false.into();
                v[to]["options"]["stored"] = true.into();
            });
            assert!(f.is_none(), "{changed} with other options");
        }
    }
}
