//! Immutable ordinal columns for configured static ranking, shared by searches.
use super::{compare_ordered_ranking_value, extract_custom_ranking_value, RankingSortValue};
use crate::index::document::DocumentConverter;
use std::collections::{HashMap, VecDeque};
use std::mem::size_of;
use std::sync::{Arc, Mutex};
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
        let set = sets.remove(position).unwrap();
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

pub(super) struct RankingColumns {
    pub(super) columns: Vec<RankingColumn>,
    pub(super) ids: Vec<String>,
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
                + size_of::<String>()
                + 2 * size_of::<u32>(),
        );
        if fixed > MAX_BYTES * 2 {
            return Ok(None);
        }
        let store = reader.get_store_reader(8)?;
        let mut values: Vec<Vec<RankingSortValue>> =
            fields.iter().map(|_| Vec::with_capacity(count)).collect();
        let mut ids = Vec::with_capacity(count);
        let mut variable = 0usize;
        for doc in 0..reader.max_doc() {
            let stored: TantivyDocument = store.get(doc)?;
            let document = converter
                .from_tantivy(stored, schema, String::new())
                .map_err(|e| tantivy::TantivyError::InvalidArgument(e.to_string()))?;
            variable = variable.saturating_add(document.id.capacity());
            for (column, field) in values.iter_mut().zip(fields) {
                let value = extract_custom_ranking_value(&document, field);
                variable = variable.saturating_add(text_bytes(&value));
                column.push(value);
            }
            if fixed.saturating_add(variable) > MAX_BYTES * 2 {
                return Ok(None);
            }
            ids.push(document.id);
        }
        let columns: Vec<_> = values.into_iter().map(RankingColumn::build).collect();
        let mut order: Vec<_> = (0..reader.max_doc()).collect();
        order.sort_unstable_by(|a, b| ids[*b as usize].cmp(&ids[*a as usize]));
        let mut id_ranks = vec![0; count];
        let mut rank = 0;
        for (position, doc) in order.iter().copied().enumerate() {
            if position > 0 && ids[doc as usize] != ids[order[position - 1] as usize] {
                rank += 1;
            }
            id_ranks[doc as usize] = rank;
        }
        let bytes = columns.iter().map(RankingColumn::bytes).sum::<usize>()
            + ids.capacity() * size_of::<String>()
            + ids.iter().map(String::capacity).sum::<usize>()
            + id_ranks.capacity() * size_of::<u32>()
            + MAX_STATIC_ORDERS * count * size_of::<DocId>();
        Ok(Some(Self {
            columns,
            ids,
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
        let mut order: Vec<_> = (0..self.ids.len() as u32).collect();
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
