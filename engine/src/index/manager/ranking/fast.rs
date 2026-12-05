//! Column-backed keys for a bounded top-K collector over matching records.
use super::complex_text::{ComplexRanks, ComplexText, TextMetrics, MAX_TERMS};
use super::fast_filters::{descending_score_rank, OptionalColumns};
use super::fast_text::{BasicRanks, TextColumn};
use super::prepared::{RankingColumns, SegmentIds};
use super::*;
use crate::index::document::DocumentConverter;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use tantivy::collector::sort_key::NaturalComparator;
use tantivy::collector::{
    Collector, SegmentCollector, SegmentSortKeyComputer, SortKeyComputer, TopNComputer,
};
use tantivy::index::SegmentId;
use tantivy::schema::Schema;
use tantivy::{DocAddress, DocId, Score, Searcher, SegmentReader};

const KEY_WIDTH: usize = 16;

/// Matching records are ranked in batches of this many per segment, so a
/// query holds at most one batch of record ids and ordinals at a time.
/// Ranks are memoized per value, so a batch needs only its own new values
/// ranked before its pushes. Larger batches decode each dictionary block
/// fewer times; tests use small batches to cross batch edges.
const RANK_BATCH: usize = if cfg!(test) { 64 } else { 65_536 };

#[derive(Clone, Copy)]
enum Part {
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
    ids: SegmentIds,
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
    errors: Arc<std::sync::Mutex<Option<String>>>,
}

impl FastRankingComputer {
    pub(crate) fn prepare(
        plan: Arc<GlobalRankingPlan>,
        searcher: &Searcher,
        converter: &Arc<DocumentConverter>,
        schema: &Schema,
    ) -> tantivy::Result<Option<Self>> {
        let Some(cache) = &plan.column_cache else {
            return Ok(None);
        };
        if plan.geo.is_some() || plan.strictness != 100 || plan.query_terms.len() > MAX_TERMS {
            return Ok(None);
        }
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
        let parts = compile_parts(&plan, &fields);
        if parts.len() >= KEY_WIDTH {
            return Ok(None);
        }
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
            let segment_text = if needs_text {
                let Some(columns) = plan.searchable_text_columns(reader)? else {
                    return Ok(None);
                };
                if plan.query_terms.len() == 1 && !plan.all_query_words_optional {
                    Some(Text::Basic(Arc::new(columns)))
                } else {
                    let Some(complex) = ComplexText::prepare(&plan, columns) else {
                        return Ok(None);
                    };
                    Some(Text::Complex(Arc::new(complex)))
                }
            } else {
                None
            };
            let filters = if needs_filters {
                let Some(columns) = OptionalColumns::prepare(&plan, reader, &mut budget)? else {
                    return Ok(None);
                };
                Some(Arc::new(columns))
            } else {
                None
            };
            let Some(ids) = SegmentIds::open(reader)? else {
                return Ok(None);
            };
            text.push((ids, segment_text, filters));
        }
        let Some(columns) =
            cache.prepare(&fields, searcher.segment_readers(), converter, schema)?
        else {
            return Ok(None);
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
                        ids,
                        text,
                        filters,
                    },
                )
            })
            .collect();
        Ok(Some(Self {
            plan,
            parts: Arc::new(parts),
            segments: Arc::new(segments),
            converter: Arc::clone(converter),
            schema: schema.clone(),
            errors: Arc::new(std::sync::Mutex::new(None)),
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
        }
    }

    pub(crate) fn is_static(&self) -> bool {
        self.parts
            .iter()
            .all(|part| matches!(part, Part::Static { .. }))
    }

    pub(crate) fn check_errors(&self) -> tantivy::Result<()> {
        let error = self.errors.lock().map_err(|_| {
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
        let order: Vec<_> = self
            .parts
            .iter()
            .filter_map(|part| match part {
                Part::Static { column, ascending } => Some((*column, *ascending)),
                _ => None,
            })
            .collect();
        let mut heap = BinaryHeap::new();
        for (ordinal, reader) in searcher.segment_readers().iter().enumerate() {
            let mut computer = self.segment_sort_key_computer(reader)?;
            let data = &self.segments[&reader.segment_id()].columns;
            for &doc in data
                .complete_order(&order)?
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

fn compile_parts(plan: &GlobalRankingPlan, fields: &[String]) -> Vec<Part> {
    let mut parts = Vec::new();
    for criterion in &plan.ranking_criteria {
        match criterion {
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

#[derive(Clone, Debug)]
pub(crate) struct GlobalRankKey {
    values: Vec<(RankingSortValue, bool)>,
    id: String,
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
    plan: Arc<GlobalRankingPlan>,
    parts: Arc<Vec<Part>>,
    prepared: PreparedSegment,
    text: Option<SegmentText>,
    converter: Arc<DocumentConverter>,
    schema: Schema,
    // Opened on the first record that needs its stored fields, which is rare.
    reader: SegmentReader,
    store: Option<tantivy::store::StoreReader>,
    errors: Arc<std::sync::Mutex<Option<String>>>,
    // Batched collection bounds the value memo between batches. One record
    // at a time (`TopDocs::order_by`), it is bounded before each record.
    batched: bool,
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
        let metrics = match &mut self.text {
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

impl SegmentSortKeyComputer for FastRankingSegment {
    type SortKey = GlobalRankKey;
    type SegmentSortKey = LocalRankKey;
    type SegmentComparator = NaturalComparator;

    #[inline]
    fn segment_sort_key(&mut self, doc: DocId, score: Score) -> LocalRankKey {
        let (text, filter_score) = match self.metrics(doc, score) {
            Ok(metrics) => metrics,
            Err(error) => {
                // Sort callbacks cannot return Result. Fail the whole query
                // after collection, never silently omit or return this row.
                if let Ok(mut errors) = self.errors.lock() {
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
        let mut ranks = [0; KEY_WIDTH];
        for (index, part) in self.parts.iter().enumerate() {
            ranks[index] = match *part {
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
        let values = self
            .parts
            .iter()
            .enumerate()
            .map(|(index, part)| match *part {
                Part::Static { column, ascending } => (
                    self.prepared.columns.columns[column].value(key.ranks[index], ascending),
                    ascending,
                ),
                _ => (RankingSortValue::Integer(i64::from(key.ranks[index])), true),
            })
            .collect();
        let id = self.prepared.ids.get(key.doc).unwrap_or_else(|error| {
            // Sort callbacks cannot return Result; fail the query after collection.
            if let Ok(mut errors) = self.errors.lock() {
                errors.get_or_insert_with(|| error.to_string());
            }
            String::new()
        });
        GlobalRankKey { values, id }
    }
}

impl SortKeyComputer for FastRankingComputer {
    type SortKey = GlobalRankKey;
    type Child = FastRankingSegment;
    type Comparator = NaturalComparator;

    fn segment_sort_key_computer(&self, reader: &SegmentReader) -> tantivy::Result<Self::Child> {
        let prepared = self.segments.get(&reader.segment_id()).ok_or_else(|| {
            tantivy::TantivyError::InvalidArgument("ranking snapshot segment missing".into())
        })?;
        Ok(FastRankingSegment {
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
        })
    }
}

pub(crate) struct FastRankingCollector {
    computer: FastRankingComputer,
    window: usize,
    batch: usize,
}

pub(crate) struct FastRankingSegmentCollector {
    segment: FastRankingSegment,
    segment_ord: u32,
    batch: usize,
    docs: Vec<DocId>,
    top: Option<TopNComputer<LocalRankKey, DocId, NaturalComparator>>,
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
                        top.push(self.segment.segment_sort_key(doc, 0.0), doc);
                    }
                }
                Err(error) => self.failed = Some(error),
            }
        }
        self.docs.clear();
    }
}

impl SegmentCollector for FastRankingSegmentCollector {
    type Fruit = tantivy::Result<Vec<(GlobalRankKey, DocAddress)>>;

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
        Ok(top
            .into_vec()
            .into_iter()
            .map(|hit| {
                (
                    self.segment.convert_segment_sort_key(hit.sort_key),
                    DocAddress::new(self.segment_ord, hit.doc),
                )
            })
            .collect())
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
        let mut segment = self.computer.segment_sort_key_computer(reader)?;
        segment.batched = true;
        Ok(FastRankingSegmentCollector {
            segment,
            segment_ord,
            batch: self.batch,
            docs: Vec::new(),
            top: (self.window > 0)
                .then(|| TopNComputer::new_with_comparator(self.window, NaturalComparator)),
            failed: None,
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(
        &self,
        fruits: Vec<tantivy::Result<Vec<(GlobalRankKey, DocAddress)>>>,
    ) -> tantivy::Result<Self::Fruit> {
        if self.window == 0 {
            return Ok(Vec::new());
        }
        let mut top = TopNComputer::new_with_comparator(self.window, NaturalComparator);
        for fruit in fruits {
            for (key, address) in fruit? {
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
