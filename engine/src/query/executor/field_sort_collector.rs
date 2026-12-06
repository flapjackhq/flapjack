//! Exact field ordering with a bounded top-window heap per segment and at merge.
use super::distinct::{DistinctGroups, GroupTop, HitKeys, LocalKey};
use super::sorting::SortValue;
use crate::types::SortOrder;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::{Cardinality, Column, StrColumn};
use tantivy::schema::{Field, OwnedValue};
use tantivy::store::StoreReader;
use tantivy::{DocAddress, DocId, Score, SegmentReader, TantivyDocument};

/// A segment's objectID column is a bytewise-sorted dictionary of distinct
/// strings, so comparing two of its ordinals gives exactly the `String`
/// comparison of their values. Ordinals are only meaningful inside their own
/// segment: `harvest` decodes them to text before any cross-segment merge.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SortKey {
    Value(SortValue),
    Ordinal(u64),
}

impl Ord for SortKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Value(a), Self::Value(b)) => a.cmp(b),
            (Self::Ordinal(a), Self::Ordinal(b)) => a.cmp(b),
            // A column is in ordinal form for a whole segment and decoded
            // before merging, so the two forms never meet; keep a total order.
            (Self::Ordinal(_), Self::Value(_)) => Ordering::Less,
            (Self::Value(_), Self::Ordinal(_)) => Ordering::Greater,
        }
    }
}
impl PartialOrd for SortKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OrderedValue {
    value: SortKey,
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
    /// Under grouping, the group's key text, set at harvest for the merge.
    group: Option<Box<[u8]>>,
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
    groups: Option<Arc<DistinctGroups>>,
    #[cfg(test)]
    conversions: Arc<std::sync::atomic::AtomicUsize>,
}
impl FieldSortCollector {
    pub(super) fn new(fields: Vec<(String, SortOrder)>, window: usize, json_field: Field) -> Self {
        Self {
            fields: Arc::new(fields),
            window,
            json_field,
            groups: None,
            #[cfg(test)]
            conversions: Arc::default(),
        }
    }

    /// Under `distinct: 1`, holds the best `window` groups, each with its
    /// best record, instead of the best `window` records.
    pub(super) fn grouped(mut self, groups: Option<Arc<DistinctGroups>>) -> Self {
        self.groups = groups;
        self
    }

    /// Counts ordinal-to-string conversions of text sort columns.
    #[cfg(test)]
    pub(super) fn conversion_counter(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.conversions)
    }
}

struct ColumnReader {
    name: String,
    ascending: bool,
    /// objectID with a value for every document: compare ordinals.
    ordinals: bool,
    signed: Option<Column<i64>>,
    unsigned: Option<Column<u64>>,
    float: Option<Column<f64>>,
    text: Option<StrColumn>,
    #[cfg(test)]
    conversions: Arc<std::sync::atomic::AtomicUsize>,
}
impl ColumnReader {
    fn read(&self, doc: DocId) -> tantivy::Result<Option<SortKey>> {
        if let Some(value) = self.signed.as_ref().and_then(|c| c.first(doc)) {
            return Ok(Some(SortKey::Value(SortValue::Integer(value))));
        }
        if let Some(value) = self.unsigned.as_ref().and_then(|c| c.first(doc)) {
            return Ok(Some(SortKey::Value(SortValue::Unsigned(value))));
        }
        if let Some(value) = self.float.as_ref().and_then(|c| c.first(doc)) {
            return Ok(Some(SortKey::Value(SortValue::Float(value))));
        }
        if let Some(column) = &self.text {
            if let Some(ord) = column.term_ords(doc).next() {
                if self.ordinals {
                    return Ok(Some(SortKey::Ordinal(ord)));
                }
                let text = self.decode(column, ord)?;
                return Ok(Some(SortKey::Value(if self.name == "objectID" {
                    SortValue::Text(text)
                } else {
                    text.parse::<i64>()
                        .map(SortValue::Integer)
                        .unwrap_or(SortValue::Text(text))
                })));
            }
        }
        Ok(None)
    }

    fn decode(&self, column: &StrColumn, ord: u64) -> tantivy::Result<String> {
        let mut text = String::new();
        column.ord_to_str(ord, &mut text)?;
        #[cfg(test)]
        self.conversions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(text)
    }

    /// Replaces this column's ordinal with its text, for cross-segment merging.
    fn decode_key(&self, key: &mut SortKey) -> tantivy::Result<()> {
        if let (SortKey::Ordinal(ord), Some(column)) = (&*key, &self.text) {
            *key = SortKey::Value(SortValue::Text(self.decode(column, *ord)?));
        }
        Ok(())
    }
}

pub(super) struct FieldSortSegment {
    columns: Vec<ColumnReader>,
    store: StoreReader,
    json_field: Field,
    segment: u32,
    window: usize,
    heap: BinaryHeap<Hit>,
    groups: Option<(HitKeys, GroupTop<Hit, LocalKey>)>,
    error: Option<tantivy::TantivyError>,
}
impl FieldSortSegment {
    /// The match's hit, or `None` when it cannot enter the full heap.
    fn read_hit(&self, doc: DocId, score: Score) -> tantivy::Result<Option<Hit>> {
        let mut json = None;
        // Allocated only once the first key has been checked.
        let mut keys = Vec::new();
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
                    SortKey::Value(SortValue::from_json(json.as_ref().unwrap(), &column.name))
                }
            };
            let key = OrderedValue {
                value,
                ascending: column.ascending,
            };
            if keys.is_empty() {
                if self.loses_on_first_ordinal(&key) {
                    return Ok(None);
                }
                keys.reserve_exact(self.columns.len());
            }
            keys.push(key);
        }
        Ok(Some(Hit {
            keys,
            address: DocAddress::new(self.segment, doc),
            score,
            group: None,
        }))
    }

    /// With the heap full, a first key that is an ordinal strictly worse
    /// than the worst retained hit's first key cannot enter the heap, so the
    /// match is rejected before its hit is built (no allocation, no other
    /// column). Equal first keys still take the full comparison.
    /// Under grouping the worst retained hit is the worst group's best, so
    /// a match losing to it cannot improve any held group either.
    fn loses_on_first_ordinal(&self, first: &OrderedValue) -> bool {
        let worst = match &self.groups {
            Some((_, groups)) => groups.threshold(),
            None => self.heap.peek().filter(|_| self.heap.len() >= self.window),
        };
        matches!(first.value, SortKey::Ordinal(_))
            && worst.is_some_and(|worst| *first > worst.keys[0])
    }

    fn retain(&mut self, doc: DocId, hit: Hit) -> tantivy::Result<()> {
        match &mut self.groups {
            None => retain_best(&mut self.heap, hit, self.window),
            Some((keys, groups)) => {
                // The group key is read only for a match that can enter.
                if groups.admits(&hit) {
                    groups.offer(keys.read(doc)?, hit);
                }
            }
        }
        Ok(())
    }
}
impl SegmentCollector for FieldSortSegment {
    type Fruit = tantivy::Result<Vec<Hit>>;
    fn collect(&mut self, doc: DocId, score: Score) {
        if self.error.is_some() || self.window == 0 {
            return;
        }
        if let Err(error) = self
            .read_hit(doc, score)
            .and_then(|hit| hit.map_or(Ok(()), |hit| self.retain(doc, hit)))
        {
            self.error = Some(error);
        }
    }
    fn harvest(self) -> Self::Fruit {
        if let Some(error) = self.error {
            return Err(error);
        }
        // Only this segment's retained window is decoded to text.
        let mut hits = match self.groups {
            None => self.heap.into_vec(),
            Some((keys, groups)) => keys
                .harvest(groups)?
                .into_iter()
                .map(|(hit, text)| Hit {
                    group: Some(text),
                    ..hit
                })
                .collect(),
        };
        for hit in &mut hits {
            for (column, key) in self.columns.iter().zip(&mut hit.keys) {
                column.decode_key(&mut key.value)?;
            }
        }
        Ok(hits)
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
                let text: Option<StrColumn> = ff.str(&path)?;
                // Other text fields parse numeric-looking values as integers,
                // so their dictionary order is not their sort order. A record
                // without an objectID value would fall back to stored JSON.
                let ordinals = name == "objectID"
                    && text
                        .as_ref()
                        .is_some_and(|c| c.ords().get_cardinality() == Cardinality::Full);
                Ok(ColumnReader {
                    name: name.clone(),
                    ascending: matches!(order, SortOrder::Asc),
                    ordinals,
                    signed: ff.column_opt(&path)?,
                    unsigned: ff.column_opt(&path)?,
                    float: ff.column_opt(&path)?,
                    text,
                    #[cfg(test)]
                    conversions: Arc::clone(&self.conversions),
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
            groups: match &self.groups {
                Some(groups) if self.window > 0 => Some((
                    HitKeys::open(reader, segment, groups)?,
                    GroupTop::new(self.window),
                )),
                _ => None,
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
        if self.groups.is_some() {
            // Each segment's best groups suffice; join them on the key text.
            let mut groups = GroupTop::new(self.window);
            for fruit in fruits {
                for mut hit in fruit? {
                    let text = hit
                        .group
                        .take()
                        .expect("a grouped segment names its groups");
                    groups.offer(text, hit);
                }
            }
            return Ok(groups
                .into_hits()
                .into_iter()
                .map(|hit| (hit.score, hit.address))
                .collect());
        }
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
