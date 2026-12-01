//! Exact field ordering with a bounded top-window heap per segment and at merge.
use super::sorting::SortValue;
use crate::types::SortOrder;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::{Column, StrColumn};
use tantivy::schema::{Field, OwnedValue};
use tantivy::store::StoreReader;
use tantivy::{DocAddress, DocId, Score, SegmentReader, TantivyDocument};

#[derive(Clone, Debug, PartialEq, Eq)]
struct OrderedValue {
    value: SortValue,
    ascending: bool,
}

impl Ord for OrderedValue {
    fn cmp(&self, other: &Self) -> Ordering {
        self.ascending.cmp(&other.ascending).then_with(|| {
            if self.ascending {
                self.value.cmp(&other.value)
            } else {
                other.value.cmp(&self.value)
            }
        })
    }
}
impl PartialOrd for OrderedValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug)]
pub(super) struct Hit {
    keys: Vec<OrderedValue>,
    address: DocAddress,
    score: Score,
}
impl Ord for Hit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.keys
            .cmp(&other.keys)
            .then_with(|| other.score.total_cmp(&self.score))
            .then(self.address.cmp(&other.address))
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

fn retain_best(heap: &mut BinaryHeap<Hit>, hit: Hit, window: usize) {
    if heap.len() < window {
        heap.push(hit);
    } else if heap.peek().is_some_and(|worst| hit < *worst) {
        *heap.peek_mut().unwrap() = hit;
    }
}

pub(super) struct FieldSortCollector {
    fields: Arc<Vec<(String, SortOrder)>>,
    window: usize,
    json_field: Field,
}
impl FieldSortCollector {
    pub(super) fn new(fields: Vec<(String, SortOrder)>, window: usize, json_field: Field) -> Self {
        Self {
            fields: Arc::new(fields),
            window,
            json_field,
        }
    }
}

struct ColumnReader {
    name: String,
    ascending: bool,
    signed: Option<Column<i64>>,
    unsigned: Option<Column<u64>>,
    float: Option<Column<f64>>,
    text: Option<StrColumn>,
}
impl ColumnReader {
    fn read(&self, doc: DocId) -> tantivy::Result<Option<SortValue>> {
        if let Some(value) = self.signed.as_ref().and_then(|c| c.first(doc)) {
            return Ok(Some(SortValue::Integer(value)));
        }
        if let Some(value) = self.unsigned.as_ref().and_then(|c| c.first(doc)) {
            return Ok(Some(SortValue::Unsigned(value)));
        }
        if let Some(value) = self.float.as_ref().and_then(|c| c.first(doc)) {
            return Ok(Some(SortValue::Float(value)));
        }
        if let Some(column) = &self.text {
            if let Some(ord) = column.term_ords(doc).next() {
                let mut text = String::new();
                column.ord_to_str(ord, &mut text)?;
                return Ok(Some(if self.name == "objectID" {
                    SortValue::Text(text)
                } else {
                    text.parse::<i64>()
                        .map(SortValue::Integer)
                        .unwrap_or(SortValue::Text(text))
                }));
            }
        }
        Ok(None)
    }
}

pub(super) struct FieldSortSegment {
    columns: Vec<ColumnReader>,
    store: StoreReader,
    json_field: Field,
    segment: u32,
    window: usize,
    heap: BinaryHeap<Hit>,
    error: Option<tantivy::TantivyError>,
}
impl FieldSortSegment {
    fn read_hit(&self, doc: DocId, score: Score) -> tantivy::Result<Hit> {
        let mut json = None;
        let mut keys = Vec::with_capacity(self.columns.len());
        for column in &self.columns {
            let value = match column.read(doc)? {
                Some(value) => value,
                None => {
                    if json.is_none() {
                        let stored: TantivyDocument = self.store.get(doc)?;
                        json = Some(
                            stored
                                .get_first(self.json_field)
                                .map(OwnedValue::from)
                                .unwrap_or(OwnedValue::Null),
                        );
                    }
                    SortValue::from_json(json.as_ref().unwrap(), &column.name)
                }
            };
            keys.push(OrderedValue {
                value,
                ascending: column.ascending,
            });
        }
        Ok(Hit {
            keys,
            address: DocAddress::new(self.segment, doc),
            score,
        })
    }
}
impl SegmentCollector for FieldSortSegment {
    type Fruit = tantivy::Result<Vec<Hit>>;
    fn collect(&mut self, doc: DocId, score: Score) {
        if self.error.is_some() || self.window == 0 {
            return;
        }
        match self.read_hit(doc, score) {
            Ok(hit) => retain_best(&mut self.heap, hit, self.window),
            Err(error) => self.error = Some(error),
        }
    }
    fn harvest(self) -> Self::Fruit {
        match self.error {
            Some(error) => Err(error),
            None => Ok(self.heap.into_vec()),
        }
    }
}
impl Collector for FieldSortCollector {
    type Fruit = Vec<(Score, DocAddress)>;
    type Child = FieldSortSegment;
    fn for_segment(&self, segment: u32, reader: &SegmentReader) -> tantivy::Result<Self::Child> {
        let ff = reader.fast_fields();
        let columns = self
            .fields
            .iter()
            .map(|(name, order)| {
                let path = if name == "objectID" {
                    "_id".to_string()
                } else {
                    format!("_json_filter.{name}")
                };
                Ok(ColumnReader {
                    name: name.clone(),
                    ascending: matches!(order, SortOrder::Asc),
                    signed: ff.column_opt(&path)?,
                    unsigned: ff.column_opt(&path)?,
                    float: ff.column_opt(&path)?,
                    text: ff.str(&path)?,
                })
            })
            .collect::<tantivy::Result<Vec<_>>>()?;
        Ok(FieldSortSegment {
            columns,
            store: reader.get_store_reader(8)?,
            json_field: self.json_field,
            segment,
            window: self.window,
            heap: BinaryHeap::new(),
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
        for fruit in fruits {
            for hit in fruit? {
                retain_best(&mut heap, hit, self.window);
            }
        }
        Ok(heap
            .into_sorted_vec()
            .into_iter()
            .map(|hit| (hit.score, hit.address))
            .collect())
    }
}
