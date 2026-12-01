//! Column-backed keys for Tantivy's bounded top-K collector.
use super::fast_text::{TextColumn, TextRank};
use super::prepared::RankingColumns;
use super::*;
use crate::index::document::DocumentConverter;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use tantivy::collector::sort_key::NaturalComparator;
use tantivy::collector::{SegmentSortKeyComputer, SortKeyComputer};
use tantivy::index::SegmentId;
use tantivy::schema::Schema;
use tantivy::{DocAddress, DocId, Score, Searcher, SegmentReader};

const KEY_WIDTH: usize = 16;

#[derive(Clone, Copy)]
enum Part {
    Typo,
    Attribute,
    Exact,
    Static { column: usize, ascending: bool },
}

#[derive(Clone)]
struct PreparedSegment {
    columns: Arc<RankingColumns>,
    text: Vec<TextColumn>,
}

#[derive(Clone)]
pub(crate) struct FastRankingComputer {
    plan: Arc<GlobalRankingPlan>,
    parts: Arc<Vec<Part>>,
    segments: Arc<HashMap<SegmentId, PreparedSegment>>,
    needs_text: bool,
}

impl FastRankingComputer {
    pub(crate) fn prepare(
        plan: Arc<GlobalRankingPlan>,
        searcher: &Searcher,
        converter: &DocumentConverter,
        schema: &Schema,
    ) -> tantivy::Result<Option<Self>> {
        let Some(cache) = &plan.column_cache else {
            return Ok(None);
        };
        if plan.strictness != 100
            || plan.query_terms.len() > 1
            || (!plan.query_terms.is_empty() && plan.all_query_words_optional)
            || plan
                .optional_filter_groups
                .as_ref()
                .is_some_and(|groups| !groups.is_empty())
        {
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
        let needs_text = parts
            .iter()
            .any(|part| !matches!(part, Part::Static { .. }));
        let mut text = Vec::new();
        for reader in searcher.segment_readers() {
            if needs_text {
                let Some(columns) = plan.prepare_text_columns(reader)? else {
                    return Ok(None);
                };
                text.push(columns);
            } else {
                text.push(Vec::new());
            }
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
            .map(|((reader, columns), text)| {
                (reader.segment_id(), PreparedSegment { columns, text })
            })
            .collect();
        Ok(Some(Self {
            plan,
            parts: Arc::new(parts),
            segments: Arc::new(segments),
            needs_text,
        }))
    }

    pub(crate) fn is_static(&self) -> bool {
        !self.needs_text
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
}

impl SegmentSortKeyComputer for FastRankingSegment {
    type SortKey = GlobalRankKey;
    type SegmentSortKey = LocalRankKey;
    type SegmentComparator = NaturalComparator;

    #[inline]
    fn segment_sort_key(&mut self, doc: DocId, _score: Score) -> LocalRankKey {
        let mut text = TextRank::default();
        for column in &self.prepared.text {
            let part = column.rank(doc);
            text.typo = text.typo.min(part.typo);
            text.attribute = text.attribute.min(part.attribute);
            text.exact |= part.exact;
            text.fallback |= part.fallback;
        }
        let mut ranks = [0; KEY_WIDTH];
        for (index, part) in self.parts.iter().enumerate() {
            ranks[index] = match *part {
                Part::Typo => u32::from(text.typo),
                Part::Attribute => self
                    .plan
                    .attribute_configs
                    .get(text.attribute)
                    .copied()
                    .flatten()
                    .map(|(rank, _)| rank as u32)
                    .unwrap_or(u32::MAX),
                Part::Exact => u32::from(!text.exact && text.fallback),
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
        GlobalRankKey {
            values,
            id: self.prepared.columns.ids[key.doc as usize].clone(),
        }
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
        })
    }
}
