//! Column-backed keys for a bounded top-K collector over matching records.
use super::complex_text::{ComplexRanks, ComplexText, TextMetrics};
use super::count_rank::{each_match, Probe};
use super::fast_filters::{descending_score_rank, OptionalColumns};
use super::fast_text::{BasicRanks, TextColumn};
use super::prepared::{RankingColumns, SegmentIds, StaticValues};
use super::route::{ranking_route, CollectorReason, Route, RouteRequest};
use super::tagged_proximity::TagPositions;
use super::tagged_word::{text_from_tag, text_from_tags, SegmentTags, TagState};
use super::*;
use crate::index::document::DocumentConverter;
use crate::query::executor::distinct::{DistinctGroups, GroupTop, HitKeys, LocalKey};
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use tantivy::collector::sort_key::NaturalComparator;
use tantivy::collector::{
    Collector, SegmentCollector, SegmentSortKeyComputer, SortKeyComputer, TopNComputer,
};
use tantivy::index::SegmentId;
use tantivy::schema::Schema;
use tantivy::{DocAddress, DocId, Score, Searcher, SegmentReader};

pub(super) const KEY_WIDTH: usize = 16;

#[cfg(test)]
thread_local! {
    pub(super) static KEY_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static GLOBAL_KEYS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static ALL_KEYS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Matching records are ranked in batches of this many per segment, so a
/// query holds at most one batch of record ids and ordinals at a time.
/// Ranks are memoized per value, so a batch needs only its own new values
/// ranked before its pushes. Larger batches decode each dictionary block
/// fewer times; tests use small batches to cross batch edges.
const RANK_BATCH: usize = if cfg!(test) { 64 } else { 65_536 };

#[derive(Clone, Copy)]
pub(super) enum Part {
    Geo(u8),
    Typo,
    Attribute,
    Exact,
    Proximity,
    Words,
    Filters,
    Static { column: usize, ascending: bool },
}

/// Query text columns of one segment. Nothing is ranked when prepared.
#[derive(Clone)]
enum Text {
    Basic(Arc<Vec<TextColumn>>),
    Complex(Arc<ComplexText>),
}

/// Per query and segment: text columns with the ranks of the values that
/// matching records hold, filled as those records are met.
enum SegmentText {
    Basic(Arc<Vec<TextColumn>>, BasicRanks),
    Complex(Arc<ComplexText>, ComplexRanks),
}

#[derive(Clone)]
struct PreparedSegment {
    columns: Arc<RankingColumns>,
    // Opened per query: the shared column cache must not map segment files.
    ids: Arc<SegmentIds>,
    text: Option<Text>,
    filters: Option<Arc<OptionalColumns>>,
}

#[derive(Clone)]
pub(crate) struct FastRankingComputer {
    plan: Arc<GlobalRankingPlan>,
    parts: Arc<Vec<Part>>,
    segments: Arc<HashMap<SegmentId, PreparedSegment>>,
    converter: Arc<DocumentConverter>,
    schema: Schema,
    errors: Arc<RankingErrors>,
    /// Set on the tag route, one state per query word: text values come
    /// from posting-list tags, proximity from index positions.
    tag_states: Arc<Vec<Arc<TagState>>>,
    geo: Option<crate::query::executor::GeoSelections>,
}

impl FastRankingComputer {
    /// Opens the columns of every segment for a search that `ranking_route`
    /// sent to `Route::Fast` or `Route::Static`. A segment whose columns
    /// cannot serve the key sends the search to the stored-record collector
    /// with the reason.
    pub(crate) fn prepare(
        plan: Arc<GlobalRankingPlan>,
        searcher: &Searcher,
        converter: &Arc<DocumentConverter>,
        schema: &Schema,
        geo: Option<crate::query::executor::GeoSelections>,
    ) -> tantivy::Result<std::result::Result<Self, CollectorReason>> {
        Self::prepare_inner(plan, searcher, converter, schema, false, geo)
    }

    /// The tag route's ranker: no text column is opened, so array or nested
    /// text does not send the search to the stored-record collector.
    /// `with_tags` supplies the text values before it collects. The plan
    /// checks of `ranking_route` apply here too, since this runs before it.
    pub(crate) fn prepare_tagged(
        plan: Arc<GlobalRankingPlan>,
        searcher: &Searcher,
        converter: &Arc<DocumentConverter>,
        schema: &Schema,
    ) -> tantivy::Result<std::result::Result<Self, CollectorReason>> {
        let request = RouteRequest {
            window: 1,
            facets: false,
            all_matches: false,
            // R22: the tagged route refuses any request with distinct.
            grouped: false,
        };
        if let Route::Collector(reason) = ranking_route(&plan, request) {
            return Ok(Err(reason));
        }
        Self::prepare_inner(plan, searcher, converter, schema, true, None)
    }

    pub(crate) fn with_tags(mut self, states: Vec<Arc<TagState>>) -> Self {
        self.tag_states = Arc::new(states);
        self
    }

    fn prepare_inner(
        plan: Arc<GlobalRankingPlan>,
        searcher: &Searcher,
        converter: &Arc<DocumentConverter>,
        schema: &Schema,
        text_from_tags: bool,
        geo: Option<crate::query::executor::GeoSelections>,
    ) -> tantivy::Result<std::result::Result<Self, CollectorReason>> {
        if plan.geo.is_some() && geo.is_none() {
            return Ok(Err(CollectorReason::Geo));
        }
        // `ranking_route` already sent a plan without a cache to the collector.
        let Some(cache) = &plan.column_cache else {
            return Ok(Err(CollectorReason::NoColumnCache));
        };
        let (fields, parts) = key_parts(&plan);
        let needs_text = parts.iter().any(|part| {
            matches!(
                part,
                Part::Typo | Part::Attribute | Part::Exact | Part::Proximity | Part::Words
            )
        });
        let needs_filters = parts.iter().any(|part| matches!(part, Part::Filters));
        // Optional-filter summaries still cover whole dictionaries; past this
        // bound the complete exact collector ranks instead.
        let mut budget = 32 * 1024 * 1024;
        let mut text = Vec::new();
        for reader in searcher.segment_readers() {
            let segment_text = if needs_text && text_from_tags {
                Some(Text::Basic(Arc::new(Vec::new())))
            } else if needs_text {
                let Some(columns) = plan.searchable_text_columns(reader)? else {
                    return Ok(Err(CollectorReason::SearchableColumns));
                };
                if plan.query_terms.len() == 1 && !plan.all_query_words_optional {
                    Some(Text::Basic(Arc::new(columns)))
                } else {
                    // `ranking_route` admits 1..=MAX_TERMS words here.
                    let Some(complex) = ComplexText::prepare(&plan, columns) else {
                        return Ok(Err(CollectorReason::TooManyWords));
                    };
                    Some(Text::Complex(Arc::new(complex)))
                }
            } else {
                None
            };
            let filters = if needs_filters {
                let Some(columns) = OptionalColumns::prepare(&plan, reader, &mut budget)? else {
                    return Ok(Err(CollectorReason::OptionalFilterColumns));
                };
                Some(Arc::new(columns))
            } else {
                None
            };
            let Some(ids) = SegmentIds::open(reader)? else {
                return Ok(Err(CollectorReason::IdColumn));
            };
            text.push((ids, segment_text, filters));
        }
        // Built when a reload first showed each segment; a segment without
        // them sends this request to the exact ranker.
        let columns =
            match cache.lookup(&fields, searcher.segment_readers(), plan.rank_wait_until)? {
                Ok(columns) => columns,
                Err(reason) => return Ok(Err(reason)),
            };
        let segments = searcher
            .segment_readers()
            .iter()
            .zip(columns)
            .zip(text)
            .map(|((reader, columns), (ids, text, filters))| {
                (
                    reader.segment_id(),
                    PreparedSegment {
                        columns,
                        ids: Arc::new(ids),
                        text,
                        filters,
                    },
                )
            })
            .collect();
        Ok(Ok(Self {
            plan,
            parts: Arc::new(parts),
            segments: Arc::new(segments),
            converter: Arc::clone(converter),
            schema: schema.clone(),
            errors: Arc::new(RankingErrors::default()),
            tag_states: Arc::new(Vec::new()),
            geo,
        }))
    }

    /// The bounded top `window` over the matching records, in exactly the
    /// order of `TopDocs::with_limit(window).order_by(self)`. A segment's
    /// matching records are buffered in batches, so each batch's new text
    /// values are ranked in one ordered dictionary pass instead of one block
    /// decode per newly met value.
    pub(crate) fn collector(&self, window: usize) -> FastRankingCollector {
        FastRankingCollector {
            computer: self.clone(),
            window,
            batch: RANK_BATCH,
            groups: None,
        }
    }

    pub(crate) fn check_errors(&self) -> tantivy::Result<()> {
        let error = self.errors.message.lock().map_err(|_| {
            tantivy::TantivyError::InvalidArgument("ranking fallback error lock poisoned".into())
        })?;
        if let Some(error) = error.as_ref() {
            return Err(tantivy::TantivyError::InvalidArgument(error.clone()));
        }
        Ok(())
    }

    /// Every record participates in the cached static order. Alive bits are
    /// checked against this searcher's snapshot before taking a segment prefix.
    pub(crate) fn all_matches(
        &self,
        searcher: &Searcher,
        window: usize,
    ) -> tantivy::Result<Vec<(GlobalRankKey, DocAddress)>> {
        let mut heap = BinaryHeap::new();
        for (ordinal, reader) in searcher.segment_readers().iter().enumerate() {
            let mut computer = self.segment_sort_key_computer(reader)?;
            for &doc in self
                .static_order(reader)?
                .iter()
                .filter(|doc| !reader.is_deleted(**doc))
                .take(window)
            {
                let local = computer.segment_sort_key(doc, 0.0);
                let key = computer.convert_segment_sort_key(local);
                let hit = Reverse((key, DocAddress::new(ordinal as u32, doc)));
                if heap.len() < window {
                    heap.push(hit);
                } else if heap.peek().is_some_and(|worst| hit < *worst) {
                    *heap.peek_mut().unwrap() = hit;
                }
            }
        }
        Ok(heap
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse(hit)| hit)
            .collect())
    }
}

impl FastRankingComputer {
    /// Every record of the segment in the key's static order: its static
    /// parts, then objectID (descending), as the key ties them.
    pub(super) fn static_order(&self, reader: &SegmentReader) -> tantivy::Result<Arc<Vec<DocId>>> {
        self.segments[&reader.segment_id()]
            .columns
            .complete_order(&self.static_parts())
    }

    /// The static order when it is already sorted; else `None`, and it is
    /// sorted in the background (`cached_order`).
    pub(super) fn cached_static_order(
        &self,
        reader: &SegmentReader,
    ) -> tantivy::Result<Option<Arc<Vec<DocId>>>> {
        self.segments[&reader.segment_id()]
            .columns
            .cached_order(&self.static_parts())
    }

    fn static_parts(&self) -> Vec<(usize, bool)> {
        self.parts
            .iter()
            .filter_map(|part| match part {
                Part::Static { column, ascending } => Some((*column, *ascending)),
                _ => None,
            })
            .collect()
    }

    /// The static columns a segment ranker opens (`StaticValues`).
    pub(super) fn static_columns(&self, reader: &SegmentReader) -> u64 {
        self.segments
            .get(&reader.segment_id())
            .map_or(0, |prepared| prepared.columns.fields.len() as u64)
    }

    /// The walk bounds every part of this key: text parts by the segment's
    /// floor (`TextFloor`), static parts by the static order.
    pub(super) fn walks(&self) -> bool {
        self.parts.iter().all(|part| {
            matches!(
                part,
                Part::Typo | Part::Attribute | Part::Exact | Part::Proximity | Part::Static { .. }
            )
        })
    }

    pub(super) fn pair_candidates_first(&self) -> bool {
        let at = self
            .parts
            .iter()
            .position(Part::is_static)
            .unwrap_or(self.parts.len());
        // This source is a single adjacent pair's co-location intersection.
        self.tag_states.len() == 2
            && self.tag_proximity()
            && self.parts[at..].iter().all(Part::is_static)
    }

    pub(super) fn plan(&self) -> &GlobalRankingPlan {
        &self.plan
    }

    /// The key holds the typo part before the exact part.
    pub(super) fn typo_before_exact(&self) -> bool {
        let at = |wanted: fn(&Part) -> bool| self.parts.iter().position(wanted);
        match (
            at(|p| matches!(p, Part::Typo)),
            at(|p| matches!(p, Part::Exact)),
        ) {
            (Some(typo), Some(exact)) => typo < exact,
            _ => false,
        }
    }

    /// Tags already materialized by the exact facet pass, on the same reader.
    pub(super) fn tag_ranker(&self, reader: &SegmentReader) -> tantivy::Result<FastRankingSegment> {
        self.segment_computer(reader, None)
    }

    /// A segment's ranker for the walk: tags from `probe`, or, without one,
    /// no tag at all (floor keys only).
    pub(super) fn ranker(
        &self,
        reader: &SegmentReader,
        probe: Option<Probe>,
    ) -> tantivy::Result<FastRankingSegment> {
        self.segment_computer_with(reader, probe, false)
    }
}

/// The best text values any not yet ranked match of a segment can hold:
/// the walk's floor, with the static parts of the next record in the
/// static order.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TextFloor {
    pub typo: u32,
    pub proximity: u32,
    pub attribute: u32,
    pub exact: u32,
}

impl FastRankingSegment {
    /// Ordinal keys are comparable within this segment, without dictionary reads.
    pub(super) fn local_key(&mut self, doc: DocId) -> LocalRankKey {
        self.segment_sort_key(doc, 0.0)
    }
    pub(super) fn global_key(&self, key: LocalRankKey) -> GlobalRankKey {
        self.convert_segment_sort_key(key)
    }

    /// Reject a local loser before reading positions. The actual tag values,
    /// the best possible proximity and this record's static key bound its
    /// complete key. A local top-window loser cannot enter the global page.
    pub(super) fn competitive_local_key(
        &mut self,
        doc: DocId,
        worst: Option<&LocalRankKey>,
        proximity_floor: u32,
    ) -> tantivy::Result<Option<LocalRankKey>> {
        let Some(worst) = worst.filter(|_| self.text.is_some() && !self.tag_states.is_empty())
        else {
            return Ok(Some(self.local_key(doc)));
        };
        let text = self.tagged_metrics(doc, false)?;
        let mut floor = TextFloor {
            typo: u32::from(text.typo),
            proximity: proximity_floor,
            attribute: text.attribute,
            exact: u32::from(text.exact),
        };
        if self.local_floor_key(doc, floor) < *worst {
            return Ok(None);
        }
        floor.proximity = if self.tag_proximity {
            u32::from(self.tagged_proximity(doc)?)
        } else {
            0
        };
        #[cfg(test)]
        KEY_ROWS.with(|v| v.set(v.get() + 1));
        Ok(Some(self.local_floor_key(doc, floor)))
    }

    /// A key no worse than any match at or after `doc` in the static order
    /// whose text is no better than `floor`. `walks` admitted the parts.
    fn local_floor_key(&self, doc: DocId, floor: TextFloor) -> LocalRankKey {
        let mut ranks = [0; KEY_WIDTH];
        for (index, part) in self.parts.iter().enumerate() {
            ranks[index] = match *part {
                Part::Typo => floor.typo,
                Part::Attribute => floor.attribute,
                Part::Exact => floor.exact,
                Part::Proximity => floor.proximity,
                Part::Static { column, ascending } => {
                    self.prepared.columns.columns[column].rank(doc, ascending)
                }
                Part::Words | Part::Filters | Part::Geo(_) => 0,
            };
        }
        ranks[self.parts.len()] = self.prepared.columns.id_ranks[doc as usize];
        LocalRankKey { ranks, doc }
    }

    pub(super) fn floor_key(&self, doc: DocId, floor: TextFloor) -> GlobalRankKey {
        #[allow(unused_mut)]
        let mut key = self.convert_segment_sort_key(self.local_floor_key(doc, floor));
        // The mutant drops the first static part's value (missing loses in
        // either direction).
        #[cfg(test)]
        if let (Some(super::walk::Part::Static), Some(first)) = (
            super::walk::MUTANT.with(std::cell::Cell::get),
            self.parts.iter().position(Part::is_static),
        ) {
            key.values[first].0 = RankingSortValue::Missing;
        }
        key
    }
}

impl Part {
    pub(super) fn is_static(&self) -> bool {
        matches!(self, Part::Static { .. })
    }
}

/// The configured attributes the key reads (sorted, distinct) and the key's
/// parts in formula order.
pub(super) fn key_parts(plan: &GlobalRankingPlan) -> (Vec<String>, Vec<Part>) {
    let fields: Vec<_> = plan
        .ranking_criteria
        .iter()
        .flat_map(|criterion| match criterion {
            RankingCriterion::Custom => plan
                .custom_specs
                .iter()
                .map(|s| s.field.clone())
                .collect::<Vec<_>>(),
            RankingCriterion::Field(spec) => vec![spec.field.clone()],
            _ => Vec::new(),
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let parts = compile_parts(plan, &fields);
    (fields, parts)
}

fn compile_parts(plan: &GlobalRankingPlan, fields: &[String]) -> Vec<Part> {
    let mut parts = Vec::new();
    for criterion in &plan.ranking_criteria {
        match criterion {
            RankingCriterion::Geo if plan.geo.is_some() => {
                parts.extend([Part::Geo(32), Part::Geo(0)])
            }
            RankingCriterion::Custom => {
                for spec in &plan.custom_specs {
                    parts.push(Part::Static {
                        column: fields.binary_search(&spec.field).unwrap(),
                        ascending: spec.asc,
                    });
                }
            }
            RankingCriterion::Field(spec) => parts.push(Part::Static {
                column: fields.binary_search(&spec.field).unwrap(),
                ascending: spec.asc,
            }),
            RankingCriterion::Typo if !plan.query_terms.is_empty() => parts.push(Part::Typo),
            RankingCriterion::Attribute if !plan.query_terms.is_empty() => {
                parts.push(Part::Attribute)
            }
            RankingCriterion::Exact if !plan.query_terms.is_empty() => parts.push(Part::Exact),
            RankingCriterion::Proximity if plan.query_terms.len() > 1 => {
                parts.push(Part::Proximity)
            }
            RankingCriterion::Words
                if !plan.query_terms.is_empty() && plan.all_query_words_optional =>
            {
                parts.push(Part::Words)
            }
            RankingCriterion::Filters
                if plan
                    .optional_filter_groups
                    .as_ref()
                    .is_some_and(|groups| !groups.is_empty()) =>
            {
                parts.push(Part::Filters)
            }
            _ => {}
        }
    }
    parts
}

#[derive(Clone, Debug)]
pub(crate) struct LocalRankKey {
    ranks: [u32; KEY_WIDTH],
    doc: DocId,
}

impl Ord for LocalRankKey {
    fn cmp(&self, other: &Self) -> Ordering {
        other.ranks.cmp(&self.ranks)
    }
}
impl PartialOrd for LocalRankKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for LocalRankKey {
    fn eq(&self, other: &Self) -> bool {
        self.ranks == other.ranks
    }
}
impl Eq for LocalRankKey {}

#[derive(Default)]
struct RankingErrors {
    message: std::sync::Mutex<Option<String>>,
    id_failed: std::sync::atomic::AtomicBool,
}

/// Only the final cross-segment tie-break needs decoded object IDs. The
/// source is opened per query, so retained keys cannot pin old files later.
#[derive(Clone)]
struct RankId {
    source: Arc<SegmentIds>,
    doc: DocId,
    // The prepared ordinal is reversed: the greatest ID has rank zero.
    ordinal: u32,
    value: std::sync::OnceLock<String>,
    errors: Arc<RankingErrors>,
}

impl RankId {
    fn value(&self) -> &str {
        self.value.get_or_init(|| {
            self.source.get(self.doc).unwrap_or_else(|error| {
                // Comparisons cannot return Result; the outer query checks
                // this channel before answering, after final heap sorting.
                if let Ok(mut errors) = self.errors.message.lock() {
                    errors.get_or_insert_with(|| error.to_string());
                }
                self.errors
                    .id_failed
                    .store(true, std::sync::atomic::Ordering::Release);
                String::new()
            })
        })
    }

    fn failed(&self) -> bool {
        self.errors
            .id_failed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn fallback(&self, other: &Self) -> Ordering {
        Arc::as_ptr(&self.source)
            .cmp(&Arc::as_ptr(&other.source))
            .then_with(|| other.ordinal.cmp(&self.ordinal))
    }

    fn cmp(&self, other: &Self) -> Ordering {
        if Arc::ptr_eq(&self.source, &other.source) {
            return other.ordinal.cmp(&self.ordinal);
        }
        if self.failed() {
            return self.fallback(other);
        }
        let left = self.value();
        if self.failed() {
            return self.fallback(other);
        }
        let right = other.value();
        if self.failed() {
            self.fallback(other)
        } else {
            left.cmp(right)
        }
    }
}

impl std::fmt::Debug for RankId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RankId")
            .field("doc", &self.doc)
            .field("ordinal", &self.ordinal)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlobalRankKey {
    values: Vec<(RankingSortValue, bool)>,
    id: RankId,
}

impl Ord for GlobalRankKey {
    fn cmp(&self, other: &Self) -> Ordering {
        for ((a, ascending), (b, _)) in self.values.iter().zip(&other.values) {
            let cmp = compare_ordered_ranking_value(a, b, *ascending).reverse();
            if cmp.is_ne() {
                return cmp;
            }
        }
        self.id.cmp(&other.id)
    }
}
impl PartialOrd for GlobalRankKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for GlobalRankKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for GlobalRankKey {}

pub(crate) struct FastRankingSegment {
    geo: Option<Arc<Vec<(DocId, crate::query::executor::SelectedGeo)>>>,
    plan: Arc<GlobalRankingPlan>,
    parts: Arc<Vec<Part>>,
    prepared: PreparedSegment,
    text: Option<SegmentText>,
    converter: Arc<DocumentConverter>,
    schema: Schema,
    // Static values of the winners, read back for the cross-segment merge.
    values: StaticValues,
    // Opened on the first record that needs its stored fields, which is rare.
    reader: SegmentReader,
    store: Option<tantivy::store::StoreReader>,
    errors: Arc<RankingErrors>,
    // Batched collection bounds the value memo between batches. One record
    // at a time (`TopDocs::order_by`), it is bounded before each record.
    batched: bool,
    tag_states: Arc<Vec<Arc<TagState>>>,
    /// Each word's tags in this segment, built on the first record.
    tags: Vec<Arc<SegmentTags>>,
    /// One word has no aggregation or position work on the record path.
    single_tag: Option<Arc<SegmentTags>>,
    tag_proximity: bool,
    /// Opened on the first record when the key holds proximity.
    positions: Option<TagPositions>,
    /// Count, then rank: each word's tag read from its lists per record
    /// instead of built (`count_rank`).
    probe: Option<Probe>,
}

impl FastRankingSegment {
    fn bound_memo(&mut self) {
        match &mut self.text {
            Some(SegmentText::Basic(_, ranks)) => ranks.bound_memo(&self.converter),
            Some(SegmentText::Complex(text, ranks)) => text.bound_memo(ranks, &self.converter),
            None => {}
        }
    }

    /// Ranks, in one ordered pass per column, the values `docs` hold.
    fn rank_values_of(&mut self, docs: &[DocId]) -> tantivy::Result<()> {
        if !self.tag_states.is_empty() {
            return Ok(());
        }
        match &mut self.text {
            Some(SegmentText::Basic(columns, ranks)) => {
                ranks.rank_values_of(&self.plan, columns, docs, &self.converter)
            }
            Some(SegmentText::Complex(text, ranks)) => {
                text.rank_values_of(ranks, docs, &self.plan, &self.converter)
            }
            None => Ok(()),
        }
    }

    fn metrics(&mut self, doc: DocId, score: Score) -> tantivy::Result<(TextMetrics, f32)> {
        if !self.batched {
            self.bound_memo();
        }
        let metrics = if let Some(tag) = &self.single_tag {
            let text = text_from_tag(&self.plan, tag.get(doc));
            TextMetrics {
                typo: text.typo,
                attribute: text.attribute,
                exact: text.exact,
                nonempty: true,
                ..Default::default()
            }
        } else if !self.tag_states.is_empty() && self.text.is_some() {
            self.tagged_metrics(doc, true)?
        } else {
            match &mut self.text {
                None => TextMetrics::default(),
                Some(SegmentText::Complex(text, ranks)) => {
                    text.rank(ranks, doc, &self.plan, &self.converter)?
                }
                Some(SegmentText::Basic(columns, ranks)) => {
                    let text = ranks.rank(&self.plan, columns, doc, &self.converter)?;
                    TextMetrics {
                        typo: text.typo,
                        attribute: self
                            .plan
                            .attribute_configs
                            .get(text.attribute)
                            .copied()
                            .flatten()
                            .map(|(rank, _)| rank as u32)
                            .unwrap_or(u32::MAX),
                        exact: u8::from(!text.exact && text.fallback),
                        nonempty: text.non_empty,
                        ..Default::default()
                    }
                }
            }
        };
        if self.text.is_some() && !metrics.nonempty {
            // A row can match without configured text, for example through a
            // broadened query or a filter. Its canonical all-field fallback is
            // rare and must remain exact.
            if self.store.is_none() {
                self.store = Some(self.reader.get_store_reader(8)?);
            }
            let store = self.store.as_ref().expect("opened above");
            let stored: tantivy::TantivyDocument = store.get(doc)?;
            let document = self
                .converter
                .from_tantivy(stored, &self.schema, String::new())
                .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?;
            let ranked = self.plan.key(ScoredDocument { document, score });
            return Ok((
                TextMetrics {
                    typo: ranked.typo_bucket,
                    proximity: ranked.proximity_bucket,
                    attribute: ranked.best_attribute_index as u32,
                    exact: ranked.exact_vs_prefix,
                    words: ranked.words_matched as u32,
                    nonempty: false,
                },
                ranked.optional_filter_score,
            ));
        }
        Ok((
            metrics,
            self.prepared
                .filters
                .as_ref()
                .map(|filters| filters.score(doc))
                .unwrap_or(0.0),
        ))
    }
}

impl FastRankingSegment {
    /// A routed record's text values: every word's tag, and proximity from
    /// the words' positions when the key holds it.
    fn tagged_metrics(&mut self, doc: DocId, with_positions: bool) -> tantivy::Result<TextMetrics> {
        let words = self.tag_states.len();
        let mut tags = [0u32; super::complex_text::MAX_TERMS];
        if let Some(probe) = &mut self.probe {
            probe.tags(doc, &mut tags[..words]);
        } else {
            if self.tags.is_empty() {
                for state in self.tag_states.iter() {
                    self.tags.push(state.segment(&self.reader)?);
                }
            }
            for (tag, word) in tags.iter_mut().zip(&self.tags) {
                *tag = word.get(doc);
            }
        }
        if words == 1 {
            let text = text_from_tag(&self.plan, tags[0]);
            return Ok(TextMetrics {
                typo: text.typo,
                attribute: text.attribute,
                exact: text.exact,
                nonempty: true,
                ..Default::default()
            });
        }
        // The tag query yields only records whose every tag is not zero.
        #[cfg(test)]
        self.tag_states[0].note_multiword_record();
        let text = text_from_tags(&self.plan, &tags[..words]);
        let proximity = if with_positions && self.tag_proximity {
            self.tagged_proximity(doc)?
        } else {
            0
        };
        Ok(TextMetrics {
            typo: text.typo,
            proximity,
            attribute: text.attribute,
            exact: text.exact,
            // The words criterion counts only when every word is optional,
            // which keeps today's path (R8).
            words: 0,
            nonempty: true,
        })
    }

    fn tagged_proximity(&mut self, doc: DocId) -> tantivy::Result<u8> {
        if self.positions.is_none() {
            self.positions = Some(TagPositions::open(
                &self.tag_states,
                &self.reader,
                self.plan.effective_min_proximity,
                self.probe.as_ref(),
            )?);
        }
        self.positions
            .as_mut()
            .expect("opened above")
            .proximity(doc, self.probe.as_mut())
    }
}

impl SegmentSortKeyComputer for FastRankingSegment {
    type SortKey = GlobalRankKey;
    type SegmentSortKey = LocalRankKey;
    type SegmentComparator = NaturalComparator;

    #[inline]
    fn segment_sort_key(&mut self, doc: DocId, score: Score) -> LocalRankKey {
        #[cfg(test)]
        KEY_ROWS.with(|v| v.set(v.get() + 1));
        let (text, filter_score) = match self.metrics(doc, score) {
            Ok(metrics) => metrics,
            Err(error) => {
                // Sort callbacks cannot return Result. Fail the whole query
                // after collection, never silently omit or return this row.
                if let Ok(mut errors) = self.errors.message.lock() {
                    errors.get_or_insert_with(|| error.to_string());
                }
                (
                    TextMetrics {
                        typo: 3,
                        proximity: 255,
                        attribute: u32::MAX,
                        exact: 1,
                        ..Default::default()
                    },
                    0.0,
                )
            }
        };
        let geo_rank =
            self.plan
                .geo
                .as_ref()
                .zip(self.geo.as_ref())
                .map_or(0, |(params, points)| {
                    points
                        .binary_search_by_key(&doc, |p| p.0)
                        .ok()
                        .and_then(|i| points[i].1.distance)
                        .map_or(0, |distance| super::geo_distance_rank(params, distance))
                });
        let mut ranks = [0; KEY_WIDTH];
        for (index, part) in self.parts.iter().enumerate() {
            ranks[index] = match *part {
                Part::Geo(shift) => (geo_rank >> shift) as u32,
                Part::Typo => u32::from(text.typo),
                Part::Attribute => text.attribute,
                Part::Exact => u32::from(text.exact),
                Part::Proximity => u32::from(text.proximity),
                Part::Words => u32::MAX - text.words,
                Part::Filters => descending_score_rank(filter_score),
                Part::Static { column, ascending } => {
                    self.prepared.columns.columns[column].rank(doc, ascending)
                }
            };
        }
        ranks[self.parts.len()] = self.prepared.columns.id_ranks[doc as usize];
        LocalRankKey { ranks, doc }
    }

    fn convert_segment_sort_key(&self, key: LocalRankKey) -> GlobalRankKey {
        #[cfg(test)]
        GLOBAL_KEYS.with(|v| v.set(v.get() + 1));
        let values = self
            .parts
            .iter()
            .enumerate()
            .map(|(index, part)| match *part {
                Part::Static { column, ascending } => (
                    self.values.get(column, key.doc).unwrap_or_else(|error| {
                        // Sort callbacks cannot return Result; fail the query after collection.
                        if let Ok(mut errors) = self.errors.message.lock() {
                            errors.get_or_insert_with(|| error.to_string());
                        }
                        RankingSortValue::Missing
                    }),
                    ascending,
                ),
                _ => (RankingSortValue::Integer(i64::from(key.ranks[index])), true),
            })
            .collect();
        let id = RankId {
            source: Arc::clone(&self.prepared.ids),
            doc: key.doc,
            ordinal: key.ranks[self.parts.len()],
            value: std::sync::OnceLock::new(),
            errors: Arc::clone(&self.errors),
        };
        GlobalRankKey { values, id }
    }
}

impl SortKeyComputer for FastRankingComputer {
    type SortKey = GlobalRankKey;
    type Child = FastRankingSegment;
    type Comparator = NaturalComparator;

    fn segment_sort_key_computer(&self, reader: &SegmentReader) -> tantivy::Result<Self::Child> {
        self.segment_computer(reader, None)
    }
}

impl FastRankingComputer {
    pub(super) fn tag_proximity(&self) -> bool {
        self.tag_states.len() > 1
            && self
                .parts
                .iter()
                .any(|part| matches!(part, Part::Proximity))
    }

    /// A segment's key computer; with a probe, tags are read per record and
    /// none is built.
    fn segment_computer(
        &self,
        reader: &SegmentReader,
        probe: Option<Probe>,
    ) -> tantivy::Result<FastRankingSegment> {
        let build = probe.is_none();
        self.segment_computer_with(reader, probe, build)
    }

    /// `build`: one word's tag is built for the segment (no probe).
    fn segment_computer_with(
        &self,
        reader: &SegmentReader,
        probe: Option<Probe>,
        build: bool,
    ) -> tantivy::Result<FastRankingSegment> {
        let prepared = self.segments.get(&reader.segment_id()).ok_or_else(|| {
            tantivy::TantivyError::InvalidArgument("ranking snapshot segment missing".into())
        })?;
        Ok(FastRankingSegment {
            geo: self
                .geo
                .as_ref()
                .and_then(|g| g.get(&reader.segment_id()).cloned()),
            values: StaticValues::open(reader, &prepared.columns.fields)?,
            plan: Arc::clone(&self.plan),
            parts: Arc::clone(&self.parts),
            prepared: prepared.clone(),
            converter: Arc::clone(&self.converter),
            schema: self.schema.clone(),
            reader: reader.clone(),
            store: None,
            text: prepared.text.clone().map(|text| match text {
                Text::Basic(columns) => {
                    let ranks = BasicRanks::new(&columns);
                    SegmentText::Basic(columns, ranks)
                }
                Text::Complex(text) => {
                    let ranks = text.ranks();
                    SegmentText::Complex(text, ranks)
                }
            }),
            errors: Arc::clone(&self.errors),
            batched: false,
            tag_states: Arc::clone(&self.tag_states),
            tags: Vec::new(),
            single_tag: match self.tag_states.as_slice() {
                [word] if prepared.text.is_some() && build => Some(word.segment(reader)?),
                _ => None,
            },
            tag_proximity: self.tag_proximity(),
            positions: None,
            probe,
        })
    }

    /// Ranks exactly each segment's counted matches: the same pushes, in the
    /// same order, as `collector(window)` over a search matching them, each
    /// match's tags from `probe` instead of a build.
    pub(crate) fn rank_counted(
        &self,
        searcher: &Searcher,
        window: usize,
        matches: Vec<tantivy_common::BitSet>,
        mut probe: impl FnMut(&SegmentReader) -> tantivy::Result<Option<Probe>>,
    ) -> tantivy::Result<Vec<(GlobalRankKey, DocAddress)>> {
        let collector = self.collector(window);
        let mut fruits = Vec::new();
        for ((ordinal, reader), matches) in
            searcher.segment_readers().iter().enumerate().zip(matches)
        {
            if matches.len() == 0 {
                continue;
            }
            let probe = probe(reader)?;
            let mut segment = collector.segment_collector(ordinal as u32, reader, probe)?;
            each_match(matches, |doc| segment.collect(doc, 0.0));
            fruits.push(segment.harvest());
        }
        collector.merge_fruits(fruits)
    }
}

pub(crate) struct FastRankingCollector {
    computer: FastRankingComputer,
    window: usize,
    batch: usize,
    groups: Option<Arc<DistinctGroups>>,
}

impl FastRankingCollector {
    /// Under `distinct: 1`, holds the best `window` groups, each with its
    /// best record, instead of the best `window` records.
    pub(crate) fn grouped(mut self, groups: Option<Arc<DistinctGroups>>) -> Self {
        self.groups = groups;
        self
    }
}

/// A segment's retained window: records, or groups with their best record.
enum Retained {
    Records(TopNComputer<LocalRankKey, DocId, NaturalComparator>),
    // A larger key ranks first, so the group container (smallest first)
    // holds it reversed.
    Groups(Box<(HitKeys, GroupTop<Reverse<LocalRankKey>, LocalKey>)>),
}

/// A retained hit, with its group's key text when grouped.
type SegmentHit = (GlobalRankKey, DocAddress, Option<Box<[u8]>>);

pub(crate) struct FastRankingSegmentCollector {
    segment: FastRankingSegment,
    segment_ord: u32,
    batch: usize,
    docs: Vec<DocId>,
    top: Option<Retained>,
    failed: Option<tantivy::TantivyError>,
}

impl FastRankingSegmentCollector {
    /// Ranks the new values of the buffered batch in one ordered dictionary
    /// pass, then pushes the batch's keys in document order.
    fn flush(&mut self) {
        let Some(top) = self.top.as_mut() else {
            self.docs.clear();
            return;
        };
        if self.failed.is_none() && !self.docs.is_empty() {
            self.segment.converter.note_rank_batch(self.docs.len());
            match self.segment.rank_values_of(&self.docs) {
                Ok(()) => {
                    for &doc in &self.docs {
                        let key = self.segment.segment_sort_key(doc, 0.0);
                        match top {
                            Retained::Records(top) => top.push(key, doc),
                            Retained::Groups(retained) => {
                                let (keys, groups) = &mut **retained;
                                let key = Reverse(key);
                                // The group key is read only for a record
                                // that can still enter the window.
                                if !groups.admits(&key) {
                                    continue;
                                }
                                match keys.read(doc) {
                                    Ok(group) => groups.offer(group, key),
                                    Err(error) => {
                                        self.failed = Some(error);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(error) => self.failed = Some(error),
            }
        }
        self.docs.clear();
    }
}

impl SegmentCollector for FastRankingSegmentCollector {
    type Fruit = tantivy::Result<Vec<SegmentHit>>;

    fn collect(&mut self, doc: DocId, _score: Score) {
        if self.top.is_none() {
            return;
        }
        self.docs.push(doc);
        if self.docs.len() >= self.batch {
            self.flush();
        }
    }

    /// Same pushes in the same document order, with the same comparator, as
    /// tantivy's own segment collector for `TopDocs::order_by`.
    fn harvest(mut self) -> Self::Fruit {
        self.flush();
        if let Some(error) = self.failed.take() {
            return Err(error);
        }
        let Some(top) = self.top.take() else {
            return Ok(Vec::new());
        };
        match top {
            Retained::Records(top) => Ok(top
                .into_vec()
                .into_iter()
                .map(|hit| {
                    (
                        self.segment.convert_segment_sort_key(hit.sort_key),
                        DocAddress::new(self.segment_ord, hit.doc),
                        None,
                    )
                })
                .collect()),
            Retained::Groups(retained) => {
                let (keys, groups) = *retained;
                Ok(keys
                    .harvest(groups)?
                    .into_iter()
                    .map(|(Reverse(key), text)| {
                        let address = DocAddress::new(self.segment_ord, key.doc);
                        (
                            self.segment.convert_segment_sort_key(key),
                            address,
                            Some(text),
                        )
                    })
                    .collect())
            }
        }
    }
}

impl Collector for FastRankingCollector {
    type Fruit = Vec<(GlobalRankKey, DocAddress)>;
    type Child = FastRankingSegmentCollector;

    fn for_segment(
        &self,
        segment_ord: u32,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        self.segment_collector(segment_ord, reader, None)
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(
        &self,
        fruits: Vec<tantivy::Result<Vec<SegmentHit>>>,
    ) -> tantivy::Result<Self::Fruit> {
        self.merge(fruits)
    }
}

impl FastRankingCollector {
    fn segment_collector(
        &self,
        segment_ord: u32,
        reader: &SegmentReader,
        probe: Option<Probe>,
    ) -> tantivy::Result<FastRankingSegmentCollector> {
        let mut segment = self.computer.segment_computer(reader, probe)?;
        segment.batched = true;
        Ok(FastRankingSegmentCollector {
            segment,
            segment_ord,
            batch: self.batch,
            docs: Vec::new(),
            top: match (&self.groups, self.window) {
                (_, 0) => None,
                (Some(groups), window) => Some(Retained::Groups(Box::new((
                    HitKeys::open(reader, segment_ord, groups)?,
                    GroupTop::new(window),
                )))),
                (None, window) => Some(Retained::Records(TopNComputer::new_with_comparator(
                    window,
                    NaturalComparator,
                ))),
            },
            failed: None,
        })
    }

    fn merge(
        &self,
        fruits: Vec<tantivy::Result<Vec<SegmentHit>>>,
    ) -> tantivy::Result<Vec<(GlobalRankKey, DocAddress)>> {
        if self.window == 0 {
            return Ok(Vec::new());
        }
        if self.groups.is_some() {
            // Each segment's best groups suffice; join them on the key text
            // and keep each group's better record.
            let mut top = GroupTop::new(self.window);
            for fruit in fruits {
                for (key, address, text) in fruit? {
                    top.offer(
                        text.expect("a grouped segment names its groups"),
                        Reverse((key, address)),
                    );
                }
            }
            return Ok(top
                .into_hits()
                .into_iter()
                .map(|Reverse(hit)| hit)
                .collect());
        }
        let mut top = TopNComputer::new_with_comparator(self.window, NaturalComparator);
        for fruit in fruits {
            for (key, address, _) in fruit? {
                top.push(key, address);
            }
        }
        Ok(top
            .into_sorted_vec()
            .into_iter()
            .map(|hit| (hit.sort_key, hit.doc))
            .collect())
    }
}

#[cfg(test)]
#[path = "lazy_id_tests.rs"]
mod lazy_id_tests;
