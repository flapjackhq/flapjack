use super::{tune_bm25_score_for_short_fields, GlobalRankingPlan, RankedDoc};
use crate::index::document::DocumentConverter;
use crate::query::executor::distinct::{DistinctGroups, GroupTop, HitKeys, LocalKey};
use crate::types::ScoredDocument;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::schema::Schema;
use tantivy::store::StoreReader;
use tantivy::{DocId, Score, SegmentReader, TantivyDocument};

#[derive(Clone, Copy)]
pub(crate) enum RankingCollectionMode {
    Lengths,
    Maximum {
        average: f32,
    },
    Top {
        window: usize,
        average: f32,
        threshold: Option<f32>,
    },
}
impl RankingCollectionMode {
    fn window(self) -> usize {
        match self {
            Self::Top { window, .. } => window,
            _ => 0,
        }
    }
}

struct Hit {
    key: RankedDoc,
    plan: Arc<GlobalRankingPlan>,
}
impl Ord for Hit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.plan.compare_global(&self.key, &other.key)
    }
}
impl PartialOrd for Hit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Hit {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Hit {}
fn retain(heap: &mut BinaryHeap<Hit>, hit: Hit, window: usize) {
    if window == 0 {
        return;
    }
    if heap.len() < window {
        heap.push(hit);
    } else if heap.peek().is_some_and(|worst| hit < *worst) {
        *heap.peek_mut().unwrap() = hit;
    }
}

pub(crate) struct RankingSelection {
    pub documents: Vec<ScoredDocument>,
    pub count: usize,
    pub length_sum: u64,
    pub maximum: f32,
}
pub(crate) struct RankingSegmentFruit {
    heap: BinaryHeap<Hit>,
    /// Under grouping: each held group's best hit and the group's key text.
    groups: Vec<(Hit, Box<[u8]>)>,
    count: usize,
    length_sum: u64,
    maximum: f32,
}
pub(crate) struct GlobalRankingCollector {
    plan: Arc<GlobalRankingPlan>,
    converter: Arc<DocumentConverter>,
    schema: Schema,
    mode: RankingCollectionMode,
    groups: Option<Arc<DistinctGroups>>,
    geo: Option<crate::query::executor::GeoSelections>,
}
impl GlobalRankingCollector {
    pub(crate) fn new(
        plan: Arc<GlobalRankingPlan>,
        converter: Arc<DocumentConverter>,
        schema: Schema,
        mode: RankingCollectionMode,
    ) -> Self {
        Self {
            plan,
            converter,
            schema,
            mode,
            groups: None,
            geo: None,
        }
    }

    pub(crate) fn with_geo_selections(
        mut self,
        geo: Option<crate::query::executor::GeoSelections>,
    ) -> Self {
        self.geo = geo;
        self
    }

    /// Under `distinct: 1`, `Top` holds the best `window` groups, each with
    /// its best record, instead of the best `window` records.
    pub(crate) fn grouped(mut self, groups: Option<Arc<DistinctGroups>>) -> Self {
        self.groups = groups;
        self
    }
}
pub(crate) struct RankingSegment {
    plan: Arc<GlobalRankingPlan>,
    converter: Arc<DocumentConverter>,
    schema: Schema,
    mode: RankingCollectionMode,
    store: StoreReader,
    fruit: RankingSegmentFruit,
    groups: Option<(HitKeys, GroupTop<Hit, LocalKey>)>,
    error: Option<tantivy::TantivyError>,
    geo: Option<Arc<Vec<(DocId, crate::query::executor::SelectedGeo)>>>,
}
impl RankingSegment {
    fn collect_document(&mut self, id: DocId, score: Score) -> tantivy::Result<()> {
        let stored: TantivyDocument = self.store.get(id)?;
        let document = self
            .converter
            .from_tantivy(stored, &self.schema, String::new())
            .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?;
        let selected = self.geo.as_ref().and_then(|points| {
            points
                .binary_search_by_key(&id, |(id, _)| *id)
                .ok()
                .map(|position| points[position].1)
        });
        let mut key = self
            .plan
            .key_with_geo(ScoredDocument { document, score }, selected);
        self.fruit.count += 1;
        match self.mode {
            RankingCollectionMode::Lengths => self.fruit.length_sum += key.doc_len_tokens as u64,
            RankingCollectionMode::Maximum { average } => {
                self.fruit.maximum = self.fruit.maximum.max(tune_bm25_score_for_short_fields(
                    score,
                    key.doc_len_tokens,
                    average,
                ));
            }
            RankingCollectionMode::Top {
                window,
                average,
                threshold,
            } => {
                if let Some(threshold) = threshold {
                    key.doc.score =
                        tune_bm25_score_for_short_fields(score, key.doc_len_tokens, average);
                    if key.doc.score < threshold {
                        return Ok(());
                    }
                }
                let hit = Hit {
                    key,
                    plan: Arc::clone(&self.plan),
                };
                match &mut self.groups {
                    None => retain(&mut self.fruit.heap, hit, window),
                    Some((keys, groups)) => {
                        if groups.admits(&hit) {
                            groups.offer(keys.read(id)?, hit);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
impl SegmentCollector for RankingSegment {
    type Fruit = tantivy::Result<RankingSegmentFruit>;
    fn collect(&mut self, doc: DocId, score: Score) {
        if self.error.is_none() {
            if let Err(error) = self.collect_document(doc, score) {
                self.error = Some(error);
            }
        }
    }
    fn harvest(mut self) -> Self::Fruit {
        if let Some(error) = self.error {
            return Err(error);
        }
        if let Some((keys, groups)) = self.groups {
            self.fruit.groups = keys.harvest(groups)?;
        }
        Ok(self.fruit)
    }
}
impl Collector for GlobalRankingCollector {
    type Fruit = RankingSelection;
    type Child = RankingSegment;
    fn for_segment(&self, segment: u32, reader: &SegmentReader) -> tantivy::Result<Self::Child> {
        Ok(RankingSegment {
            plan: Arc::clone(&self.plan),
            converter: Arc::clone(&self.converter),
            schema: self.schema.clone(),
            mode: self.mode,
            store: reader.get_store_reader(8)?,
            fruit: RankingSegmentFruit {
                heap: BinaryHeap::new(),
                groups: Vec::new(),
                count: 0,
                length_sum: 0,
                maximum: f32::NEG_INFINITY,
            },
            groups: match (&self.groups, self.mode) {
                (Some(groups), RankingCollectionMode::Top { window, .. }) => Some((
                    HitKeys::open(reader, segment, groups)?,
                    GroupTop::new(window),
                )),
                _ => None,
            },
            error: None,
            geo: self
                .geo
                .as_ref()
                .and_then(|geo| geo.get(&reader.segment_id()).cloned()),
        })
    }
    fn requires_scoring(&self) -> bool {
        true
    }
    fn merge_fruits(
        &self,
        fruits: Vec<<Self::Child as SegmentCollector>::Fruit>,
    ) -> tantivy::Result<Self::Fruit> {
        let mut heap = BinaryHeap::new();
        // Each segment's best groups suffice; join them on the key text.
        let mut groups = GroupTop::new(self.mode.window());
        let mut count = 0;
        let mut length_sum = 0;
        let mut maximum = f32::NEG_INFINITY;
        for fruit in fruits {
            let fruit = fruit?;
            count += fruit.count;
            length_sum += fruit.length_sum;
            maximum = maximum.max(fruit.maximum);
            for hit in fruit.heap {
                retain(&mut heap, hit, self.mode.window());
            }
            for (hit, text) in fruit.groups {
                groups.offer(text, hit);
            }
        }
        let hits = if self.groups.is_some() {
            groups.into_hits()
        } else {
            heap.into_sorted_vec()
        };
        Ok(RankingSelection {
            documents: hits.into_iter().map(|h| h.key.doc).collect(),
            count,
            length_sum,
            maximum,
        })
    }
}
