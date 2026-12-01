use super::{tune_bm25_score_for_short_fields, GlobalRankingPlan, RankedDoc};
use crate::index::document::DocumentConverter;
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
    count: usize,
    length_sum: u64,
    maximum: f32,
}
pub(crate) struct GlobalRankingCollector {
    plan: Arc<GlobalRankingPlan>,
    converter: Arc<DocumentConverter>,
    schema: Schema,
    mode: RankingCollectionMode,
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
        }
    }
}
pub(crate) struct RankingSegment {
    plan: Arc<GlobalRankingPlan>,
    converter: Arc<DocumentConverter>,
    schema: Schema,
    mode: RankingCollectionMode,
    store: StoreReader,
    fruit: RankingSegmentFruit,
    error: Option<tantivy::TantivyError>,
}
impl RankingSegment {
    fn collect_document(&mut self, id: DocId, score: Score) -> tantivy::Result<()> {
        let stored: TantivyDocument = self.store.get(id)?;
        let document = self
            .converter
            .from_tantivy(stored, &self.schema, String::new())
            .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?;
        let mut key = self.plan.key(ScoredDocument { document, score });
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
                retain(
                    &mut self.fruit.heap,
                    Hit {
                        key,
                        plan: Arc::clone(&self.plan),
                    },
                    window,
                );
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
    fn harvest(self) -> Self::Fruit {
        self.error.map_or(Ok(self.fruit), Err)
    }
}
impl Collector for GlobalRankingCollector {
    type Fruit = RankingSelection;
    type Child = RankingSegment;
    fn for_segment(&self, _segment: u32, reader: &SegmentReader) -> tantivy::Result<Self::Child> {
        Ok(RankingSegment {
            plan: Arc::clone(&self.plan),
            converter: Arc::clone(&self.converter),
            schema: self.schema.clone(),
            mode: self.mode,
            store: reader.get_store_reader(8)?,
            fruit: RankingSegmentFruit {
                heap: BinaryHeap::new(),
                count: 0,
                length_sum: 0,
                maximum: f32::NEG_INFINITY,
            },
            error: None,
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
        }
        Ok(RankingSelection {
            documents: heap
                .into_sorted_vec()
                .into_iter()
                .map(|h| h.key.doc)
                .collect(),
            count,
            length_sum,
            maximum,
        })
    }
}
