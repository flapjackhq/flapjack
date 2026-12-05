//! Immutable ordinal columns for configured static ranking, shared by searches.
use super::{compare_ordered_ranking_value, extract_custom_ranking_value, RankingSortValue};
use crate::index::document::DocumentConverter;
use std::collections::{HashMap, VecDeque};
use std::mem::size_of;
use std::sync::{Arc, Mutex};
use tantivy::columnar::{Cardinality, StrColumn};
use tantivy::index::SegmentId;
use tantivy::schema::Schema;
use tantivy::{DocId, SegmentReader, TantivyDocument};

const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_FIELD_SETS: usize = 4;

fn poisoned() -> tantivy::TantivyError {
    tantivy::TantivyError::InvalidArgument("ranking column cache lock poisoned".into())
}

#[derive(Default)]
pub(crate) struct RankingColumnsCache {
    sets: Mutex<VecDeque<CachedFields>>,
    build: Mutex<()>,
}

struct CachedFields {
    fields: Vec<String>,
    segments: HashMap<SegmentId, Arc<RankingColumns>>,
    bytes: usize,
}

impl RankingColumnsCache {
    fn lookup(
        &self,
        fields: &[String],
        readers: &[SegmentReader],
    ) -> tantivy::Result<HashMap<SegmentId, Arc<RankingColumns>>> {
        let mut sets = self.sets.lock().map_err(|_| poisoned())?;
        let Some(position) = sets.iter().position(|set| set.fields == fields) else {
            return Ok(HashMap::new());
        };
        let mut set = sets.remove(position).unwrap();
        // Segments a merge or deletion removed never come back: drop their
        // columns on the first lookup after the reader moves on. A search on
        // an older snapshot at that moment rebuilds what it needs.
        let live: std::collections::HashSet<SegmentId> =
            readers.iter().map(SegmentReader::segment_id).collect();
        let mut removed = 0;
        set.segments.retain(|id, data| {
            let keep = live.contains(id);
            if !keep {
                removed += data.bytes;
            }
            keep
        });
        set.bytes -= removed;
        let result = readers
            .iter()
            .filter_map(|reader| {
                set.segments
                    .get(&reader.segment_id())
                    .map(|data| (reader.segment_id(), Arc::clone(data)))
            })
            .collect();
        sets.push_back(set);
        Ok(result)
    }

    /// Segment ids held for any field set.
    #[cfg(test)]
    pub(crate) fn cached_segment_ids(&self) -> std::collections::HashSet<SegmentId> {
        self.sets
            .lock()
            .unwrap()
            .iter()
            .flat_map(|set| set.segments.keys().copied())
            .collect()
    }

    pub(super) fn prepare(
        &self,
        fields: &[String],
        readers: &[SegmentReader],
        converter: &DocumentConverter,
        schema: &Schema,
    ) -> tantivy::Result<Option<Vec<Arc<RankingColumns>>>> {
        let known = self.lookup(fields, readers)?;
        if known.len() == readers.len() {
            return Ok(Some(
                readers
                    .iter()
                    .map(|r| Arc::clone(&known[&r.segment_id()]))
                    .collect(),
            ));
        }
        // Cold construction is serialized, while other warmed field sets can
        // still be looked up without waiting for stored-field decoding.
        let _building = self.build.lock().map_err(|_| poisoned())?;
        let mut known = self.lookup(fields, readers)?;
        let mut bytes = known.values().map(|data| data.bytes).sum::<usize>();
        for reader in readers {
            if known.contains_key(&reader.segment_id()) {
                continue;
            }
            let Some(data) = RankingColumns::build(fields, reader, converter, schema)? else {
                return Ok(None);
            };
            bytes = bytes.saturating_add(data.bytes);
            // Stop during construction as well as at admission: many small
            // segments must not accumulate an unbounded temporary field set.
            if bytes > MAX_BYTES {
                return Ok(None);
            }
            known.insert(reader.segment_id(), Arc::new(data));
        }
        let result = readers
            .iter()
            .map(|r| Arc::clone(&known[&r.segment_id()]))
            .collect();
        let mut sets = self.sets.lock().map_err(|_| poisoned())?;
        sets.retain(|set| set.fields != fields);
        while sets.len() >= MAX_FIELD_SETS
            || sets.iter().map(|set| set.bytes).sum::<usize>() + bytes > MAX_BYTES
        {
            sets.pop_front();
        }
        // Replacing the set also retires obsolete segment IDs. In-flight
        // searches retain their own immutable Arcs and reader snapshots.
        sets.push_back(CachedFields {
            fields: fields.to_vec(),
            segments: known,
            bytes,
        });
        Ok(Some(result))
    }
}

pub(super) struct RankingColumn {
    values: Vec<RankingSortValue>,
    ranks: Vec<u32>,
    non_missing: u32,
}

impl RankingColumn {
    fn build(values: Vec<RankingSortValue>) -> Self {
        let mut order: Vec<_> = (0..values.len() as u32).collect();
        order.sort_unstable_by(|a, b| {
            compare_ordered_ranking_value(&values[*a as usize], &values[*b as usize], true)
        });
        let mut dictionary: Vec<RankingSortValue> = Vec::new();
        let mut ranks = vec![0; values.len()];
        for doc in order {
            let value = &values[doc as usize];
            if dictionary
                .last()
                .is_none_or(|last| compare_ordered_ranking_value(last, value, true).is_ne())
            {
                dictionary.push(value.clone());
            }
            ranks[doc as usize] = (dictionary.len() - 1) as u32;
        }
        let missing = matches!(dictionary.last(), Some(RankingSortValue::Missing));
        let non_missing = dictionary.len() as u32 - u32::from(missing);
        Self {
            values: dictionary,
            ranks,
            non_missing,
        }
    }

    pub(super) fn rank(&self, doc: DocId, ascending: bool) -> u32 {
        let rank = self.ranks[doc as usize];
        if ascending || rank >= self.non_missing {
            rank
        } else {
            self.non_missing - 1 - rank
        }
    }

    pub(super) fn value(&self, rank: u32, ascending: bool) -> RankingSortValue {
        let canonical = if ascending || rank >= self.non_missing {
            rank
        } else {
            self.non_missing - 1 - rank
        };
        self.values[canonical as usize].clone()
    }

    fn bytes(&self) -> usize {
        self.ranks.capacity() * size_of::<u32>()
            + self.values.capacity() * size_of::<RankingSortValue>()
            + self.values.iter().map(text_bytes).sum::<usize>()
    }
}

fn text_bytes(value: &RankingSortValue) -> usize {
    match value {
        RankingSortValue::Text(text) => text.capacity(),
        _ => 0,
    }
}

type StaticOrder = Vec<(usize, bool)>;
const MAX_STATIC_ORDERS: usize = 4;
type PreparedOrder = VecDeque<(StaticOrder, Arc<Vec<DocId>>)>;

/// Record ids from the `_id` fast column. Its dictionary is sorted bytewise,
/// exactly as ids compare, so ordinals order ids without reading the store.
/// Opened per query and never cached: a cached column would keep the files
/// of merged-away segments mapped.
#[derive(Clone)]
pub(super) struct SegmentIds(StrColumn);

impl SegmentIds {
    /// `None` unless every record, deleted ones included, has exactly one id.
    pub(super) fn open(reader: &SegmentReader) -> tantivy::Result<Option<Self>> {
        Ok(reader
            .fast_fields()
            .str("_id")?
            .filter(|ids| ids.ords().get_cardinality() == Cardinality::Full)
            .map(Self))
    }

    pub(super) fn get(&self, doc: DocId) -> tantivy::Result<String> {
        let mut id = String::new();
        let found = match self.0.ords().first(doc) {
            Some(ord) => self.0.ord_to_str(ord, &mut id)?,
            None => false,
        };
        if !found {
            return Err(tantivy::TantivyError::InvalidArgument(format!(
                "record {doc} has no id"
            )));
        }
        Ok(id)
    }
}

pub(super) struct RankingColumns {
    pub(super) columns: Vec<RankingColumn>,
    pub(super) id_ranks: Vec<u32>,
    bytes: usize,
    ordered: Mutex<PreparedOrder>,
}

impl RankingColumns {
    fn build(
        fields: &[String],
        reader: &SegmentReader,
        converter: &DocumentConverter,
        schema: &Schema,
    ) -> tantivy::Result<Option<Self>> {
        let count = reader.max_doc() as usize;
        let fixed = count.saturating_mul(
            fields
                .len()
                .saturating_mul(size_of::<RankingSortValue>() + size_of::<u32>())
                + 2 * size_of::<u32>(),
        );
        if fixed > MAX_BYTES * 2 {
            return Ok(None);
        }
        // Equal ids share an ordinal, and the greatest id takes rank 0.
        let Some(SegmentIds(ids)) = SegmentIds::open(reader)? else {
            return Ok(None);
        };
        let last = ids.num_terms().saturating_sub(1) as u64;
        let id_ranks: Vec<u32> = (0..reader.max_doc())
            .map(|doc| (last - ids.ords().first(doc).unwrap_or(last)) as u32)
            .collect();
        // Stored records are decoded only for configured ranking fields.
        let mut values: Vec<Vec<RankingSortValue>> =
            fields.iter().map(|_| Vec::with_capacity(count)).collect();
        if !fields.is_empty() {
            let store = reader.get_store_reader(8)?;
            let mut variable = 0usize;
            for doc in 0..reader.max_doc() {
                let stored: TantivyDocument = store.get(doc)?;
                let document = converter
                    .from_tantivy(stored, schema, String::new())
                    .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?;
                for (column, field) in values.iter_mut().zip(fields) {
                    let value = extract_custom_ranking_value(&document, field);
                    variable = variable.saturating_add(text_bytes(&value));
                    column.push(value);
                }
                if fixed.saturating_add(variable) > MAX_BYTES * 2 {
                    return Ok(None);
                }
            }
        }
        let columns: Vec<_> = values.into_iter().map(RankingColumn::build).collect();
        let bytes = columns.iter().map(RankingColumn::bytes).sum::<usize>()
            + id_ranks.capacity() * size_of::<u32>()
            + MAX_STATIC_ORDERS * count * size_of::<DocId>();
        Ok(Some(Self {
            columns,
            id_ranks,
            bytes,
            ordered: Mutex::new(VecDeque::new()),
        }))
    }

    pub(super) fn complete_order(
        &self,
        fields: &[(usize, bool)],
    ) -> tantivy::Result<Arc<Vec<DocId>>> {
        let mut cached = self.ordered.lock().map_err(|_| poisoned())?;
        if let Some(position) = cached.iter().position(|(key, _)| key == fields) {
            let entry = cached.remove(position).unwrap();
            let order = Arc::clone(&entry.1);
            cached.push_back(entry);
            return Ok(order);
        }
        let mut order: Vec<_> = (0..self.id_ranks.len() as u32).collect();
        order.sort_unstable_by(|a, b| {
            for &(column, ascending) in fields {
                let comparison = self.columns[column]
                    .rank(*a, ascending)
                    .cmp(&self.columns[column].rank(*b, ascending));
                if comparison.is_ne() {
                    return comparison;
                }
            }
            self.id_ranks[*a as usize]
                .cmp(&self.id_ranks[*b as usize])
                .then(a.cmp(b))
        });
        let order = Arc::new(order);
        if cached.len() == MAX_STATIC_ORDERS {
            cached.pop_front();
        }
        cached.push_back((fields.to_vec(), Arc::clone(&order)));
        Ok(order)
    }
}
