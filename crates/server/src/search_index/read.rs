//! Queries on one index: search, facet counts, stored fields to summaries.

use magnetar_core::model::{MediaKind, Origin, TorrentSummary, npub};
use tantivy::query::{BooleanQuery, ConstScoreQuery, EnableScoring, Occur, Query, TermSetQuery};
use tantivy::schema::{Field, Value};
use tantivy::{DocSet, Result};
use tantivy::{TantivyDocument, Term};

use super::collect::{FacetCounts, FacetField, FacetTally, Filter, Project, SortBy, TopFiltered};
use super::generation::Generation;
use super::schema::{self, NONE};
use super::{IndexHit, IndexQuery, IndexResult, query};

impl Generation {
    fn query(&self, searcher: &tantivy::Searcher, words: &[String]) -> Box<dyn Query> {
        let max_df = query::fuzzy_max_df(searcher.num_docs());
        query::build(
            &self.fields,
            words,
            &|t| searcher.doc_freq(t).unwrap_or(0),
            max_df,
        )
    }

    /// The text query intersected with one term set per keyword filter (D122), each scoring 0
    /// so relevance is unchanged: the posting lists of the wanted values drive the match, so a
    /// rare filter visits its few documents instead of every match of the text (a browse visits
    /// the whole index). The collector still tests every filter on the fast columns; the term
    /// sets hold the same values (both come from the same `add_text`), so the hits and totals
    /// are those of the collector alone. Not for facet counts: a document failing one filter
    /// still counts for that filter's facet.
    fn filtered_query(
        &self,
        searcher: &tantivy::Searcher,
        words: &[String],
        filter: &Filter,
    ) -> Box<dyn Query> {
        let base = self.query(searcher, words);
        if filter.attrs.is_empty() {
            return base;
        }
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, base)];
        for a in &filter.attrs {
            // Not in an index built before the facet: the collector then matches nothing.
            let Ok(field) = self.fields.schema.get_field(&a.field) else {
                continue;
            };
            let terms = a.values.iter().map(|v| Term::from_field_text(field, v));
            clauses.push((
                Occur::Must,
                Box::new(ConstScoreQuery::new(
                    Box::new(TermSetQuery::new(terms)),
                    0.0,
                )),
            ));
        }
        Box::new(BooleanQuery::new(clauses))
    }

    /// Run one query. Blocking (CPU-bound: call through `spawn_blocking`).
    pub fn search(&self, q: &IndexQuery) -> Result<IndexResult> {
        let searcher = self.reader.searcher();
        let query = self.filtered_query(&searcher, &q.words, &q.filter);
        let collector = TopFiltered {
            filter: q.filter.clone(),
            sort: q.sort,
            descending: q.descending,
            k: q.offset + q.limit,
        };
        let (total, top) = searcher.search(&*query, &collector)?;
        // Which hits matched a word in their file names (most text hits match in the title, and
        // many of the others only in the description): one seek per hit.
        let files = (!q.words.is_empty())
            .then(|| {
                query::files_any(&self.fields, &q.words)
                    .weight(EnableScoring::disabled_from_searcher(&searcher))
            })
            .transpose()?;
        let mut hits = Vec::with_capacity(q.limit);
        for r in top.into_iter().skip(q.offset).take(q.limit) {
            let doc: TantivyDocument = searcher.doc(r.addr)?;
            let rank = if q.sort == SortBy::Relevance {
                r.key.0 as f32
            } else {
                0.0
            };
            let (summary, titles) = self.summary(&doc, rank, &q.filter);
            let stored = |f: Field| doc.get_first(f)?.as_i64();
            let file_matched = match &files {
                Some(w) if !query::all_match(&q.words, &titles) => {
                    let seg = searcher.segment_reader(r.addr.segment_ord);
                    let mut sc = w.scorer(seg, 1.0)?;
                    sc.seek(r.addr.doc_id) == r.addr.doc_id
                }
                _ => false,
            };
            hits.push(IndexHit {
                summary,
                file_matched,
                torrent_id: stored(self.fields.torrent_id).unwrap_or(NONE),
                files_variant: stored(self.fields.files_variant).and_then(|v| v.try_into().ok()),
                paths: Vec::new(),
            });
        }
        Ok(IndexResult {
            hits,
            total,
            partial: false,
        })
    }

    /// Full tallies of facets `names` over the hits of `q` (limit/offset/sort ignored), each
    /// without its own filter (D44): (hits with every filter, one tally per name). Ok(None)
    /// when a name is unknown. Blocking.
    pub fn facet_tallies(
        &self,
        q: &IndexQuery,
        names: &[String],
    ) -> Result<Option<(u64, Vec<FacetTally>)>> {
        let mut fields = Vec::with_capacity(names.len());
        for name in names {
            // A facet this index was built without counts as one no document has.
            if !schema::FACETS.iter().any(|f| f.name == name) {
                return Ok(None);
            }
            let field = schema::facet_field_name(name);
            // D125: with a language + kind pair filter, the language and kind facets of that
            // family are counted on the pair column, projected (one track having both).
            if let Some(projected) = projected_facet(&q.filter, name) {
                fields.push(projected);
                continue;
            }
            let filter = q.filter.attrs.iter().position(|a| a.field == field);
            fields.push(FacetField {
                field,
                filter,
                project: None,
            });
        }
        let searcher = self.reader.searcher();
        let query = self.query(&searcher, &q.words);
        let collector = FacetCounts {
            filter: q.filter.clone(),
            fields,
        };
        Ok(Some(searcher.search(&*query, &collector)?))
    }

    /// Stored fields → summary, plus all titles joined (for the title-match check).
    fn summary(
        &self,
        doc: &TantivyDocument,
        rank: f32,
        filter: &Filter,
    ) -> (TorrentSummary, String) {
        let f = &self.fields;
        let text = |field: Field| -> Option<String> {
            doc.get_first(field)
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        let int = |field: Field| -> i64 {
            doc.get_first(field)
                .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|u| u as i64)))
                .unwrap_or(NONE)
        };
        let opt_u32 = |field: Field| u32::try_from(int(field)).ok();
        let titles: Vec<&str> = doc.get_all(f.title).filter_map(|v| v.as_str()).collect();
        let pubkey = text(f.pubkey).unwrap_or_default();
        let origin = match text(f.origin).as_deref() {
            Some("dht") => Origin::Dht,
            Some("both") => Origin::Both,
            _ => Origin::Nostr,
        };
        let summary = TorrentSummary {
            infohash: text(f.infohash).unwrap_or_default(),
            event_id: text(f.event_id).unwrap_or_default(),
            title: titles.first().map(|t| t.to_string()).unwrap_or_default(),
            category: schema::category_from_code(u64::try_from(int(f.category)).unwrap_or(0)),
            total_size: u64::try_from(int(f.total_size)).ok(),
            file_count: opt_u32(f.file_count).unwrap_or(0),
            created_at: int(f.created_at),
            npub: npub(&pubkey),
            pubkey,
            // The page gets the counts of the seed check from Postgres (`Source::hydrate`).
            seeders: None,
            leechers: None,
            dead: None,
            trust: int(f.trust).clamp(0, 100) as u8,
            pow_bits: int(f.pow_bits).clamp(0, 255) as u8,
            // Publishers with an event passing the threshold;
            // a DHT-only document has none (D51).
            publisher_count: if origin == Origin::Dht {
                0
            } else {
                doc.get_all(f.publisher_trust)
                    .filter_map(|v| v.as_i64())
                    .filter(|t| *t >= filter.min_trust)
                    .count()
                    .max(1) as u32
            },
            source_url: text(f.source_url),
            rank,
            pinned: false,
            hidden: false,
            media_title: text(f.media_title),
            media_year: i32::try_from(int(f.media_year)).ok().filter(|y| *y >= 0),
            media_kind: text(f.media_kind).and_then(|k| k.parse::<MediaKind>().ok()),
            matched_file: None,
            media_id: Some(int(f.media_id)).filter(|id| *id != NONE),
            media_rating: Some(int(f.media_rating))
                .filter(|r| *r != NONE)
                .map(|r| r as f32 / 10.0),
            attrs: text(f.attrs).and_then(|j| serde_json::from_str(&j).ok()),
            origin,
            best_peers: opt_u32(f.best_peers),
        };
        (summary, titles.join(" "))
    }
}

/// The language or kind facet `name` counted on its family's pair column (D125), so that each
/// chip's count is what picking it returns, or None (counted as usual):
/// - with a pair filter (language and kind both set), on that filter's values: the pair
///   filter's values are every `{lang}:{kind}` asked (`probes::search_filters`), so both sides
///   come back from them;
/// - with only the other side set (a language filter when `name` is the kind facet, or the
///   reverse), on that side's values, without that filter: picking a value of `name` would
///   turn both into one pair filter (review of D125). With only the same side set, or neither,
///   the usual count is already right.
fn projected_facet(filter: &Filter, name: &str) -> Option<FacetField> {
    let (lang, kind, pair) = crate::probes::PAIR_FACETS
        .iter()
        .find(|(l, k, _)| *l == name || *k == name)?;
    let field = schema::facet_field_name(pair);
    let keep_left = name == *lang;
    if let Some(at) = filter.attrs.iter().position(|a| a.field == field) {
        let mut other: Vec<String> = Vec::new();
        for v in &filter.attrs[at].values {
            if let Some((l, k)) = v.split_once(':') {
                let side = if keep_left { k } else { l };
                if !other.iter().any(|o| o == side) {
                    other.push(side.to_string());
                }
            }
        }
        return Some(FacetField {
            field,
            filter: Some(at),
            project: Some(Project { keep_left, other }),
        });
    }
    let other_side = schema::facet_field_name(if keep_left { kind } else { lang });
    let at = filter.attrs.iter().position(|a| a.field == other_side)?;
    Some(FacetField {
        field,
        filter: Some(at),
        project: Some(Project {
            keep_left,
            other: filter.attrs[at].values.clone(),
        }),
    })
}
