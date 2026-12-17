use once_cell::sync::Lazy;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::mem::size_of;
use std::ops::Bound;
use std::sync::{Arc, Mutex};
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::fastfield::FacetReader;
use tantivy::index::SegmentId;
use tantivy::schema::Facet;
use tantivy::{DocId, DocSet, Score, Searcher, SegmentOrdinal, SegmentReader, Term, TERMINATED};
use tantivy_common::BitSet;

#[cfg(test)]
thread_local! { static PLAN_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

const MAPPING_CACHE_MAX_ENTRIES: usize = 128;
const MAPPING_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const NO_COLLAPSED_FACET: usize = usize::MAX;

static FACET_MAPPING_CACHE: Lazy<Mutex<FacetMappingCache>> =
    Lazy::new(|| Mutex::new(FacetMappingCache::default()));

#[derive(Clone, Eq, Hash, PartialEq)]
struct FacetMappingKey {
    segment_id: SegmentId,
    field_name: String,
    roots: Vec<Facet>,
    memberships: bool,
}

struct FacetMappingCacheEntry {
    mapping: Arc<PreparedFacetMapping>,
    estimated_bytes: usize,
}

struct FacetMappingCache {
    entries: HashMap<FacetMappingKey, FacetMappingCacheEntry>,
    insertion_order: VecDeque<FacetMappingKey>,
    estimated_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for FacetMappingCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            insertion_order: VecDeque::new(),
            estimated_bytes: 0,
            max_entries: MAPPING_CACHE_MAX_ENTRIES,
            max_bytes: MAPPING_CACHE_MAX_BYTES,
        }
    }
}

impl FacetMappingCache {
    fn get(&self, key: &FacetMappingKey) -> Option<Arc<PreparedFacetMapping>> {
        self.entries
            .get(key)
            .map(|entry| Arc::clone(&entry.mapping))
    }

    fn insert(
        &mut self,
        key: FacetMappingKey,
        mapping: Arc<PreparedFacetMapping>,
    ) -> Arc<PreparedFacetMapping> {
        if let Some(existing) = self.get(&key) {
            return existing;
        }

        let estimated_bytes = mapping.estimated_bytes(&key);
        if estimated_bytes > self.max_bytes {
            return mapping;
        }
        self.evict_until_fits(estimated_bytes);
        self.estimated_bytes += estimated_bytes;
        self.insertion_order.push_back(key.clone());
        self.entries.insert(
            key,
            FacetMappingCacheEntry {
                mapping: Arc::clone(&mapping),
                estimated_bytes,
            },
        );
        mapping
    }

    fn evict_until_fits(&mut self, incoming_bytes: usize) {
        while self.entries.len() >= self.max_entries
            || self.estimated_bytes + incoming_bytes > self.max_bytes
        {
            let Some(oldest_key) = self.insertion_order.pop_front() else {
                break;
            };
            if let Some(oldest) = self.entries.remove(&oldest_key) {
                self.estimated_bytes = self.estimated_bytes.saturating_sub(oldest.estimated_bytes);
            }
        }
    }
}

struct PreparedFacetMapping {
    collapsed_id_by_facet_ord: Vec<usize>,
    collapsed_facets: Vec<Facet>,
    memberships: Option<Vec<FacetBits>>,
    max_doc: u32,
    _charge: Option<crate::index::memory_observer::CacheMemoryCharge>,
}

enum FacetBits {
    Dense(BitSet),
    Sparse(Vec<DocId>),
}

impl PreparedFacetMapping {
    fn build(reader: &FacetReader, roots: &[Facet]) -> tantivy::Result<Self> {
        let mut collapsed_id_by_facet_ord = vec![NO_COLLAPSED_FACET; reader.num_facets()];
        let mut collapsed_facets = Vec::new();
        let mut collapsed_ids = HashMap::new();

        // Seek requested roots; keep the existing ordinal-map cache budget.
        for root in roots {
            let prefix = if root.is_root() {
                String::new()
            } else {
                format!("{}\0", root.encoded_str())
            };
            let upper = format!("{}\u{1}", root.encoded_str());
            let mut range = reader.facet_dict().range().ge(prefix.as_bytes());
            if !root.is_root() {
                range = range.lt(upper.as_bytes());
            }
            let mut terms = range.into_stream()?;
            while terms.advance() {
                #[cfg(test)]
                PLAN_VISITS.with(|v| v.set(v.get() + 1));
                let facet_ord = terms.term_ord();
                let facet =
                    Facet::from_encoded(terms.key().to_vec()).map_err(std::io::Error::other)?;
                let Some(collapsed_facet) = collapse_to_requested_child(&facet, roots) else {
                    continue;
                };
                let next_id = collapsed_facets.len();
                let collapsed_id =
                    *collapsed_ids
                        .entry(collapsed_facet.clone())
                        .or_insert_with(|| {
                            collapsed_facets.push(collapsed_facet);
                            next_id
                        });
                collapsed_id_by_facet_ord[facet_ord as usize] = collapsed_id;
            }
        }

        Ok(Self {
            collapsed_id_by_facet_ord,
            collapsed_facets,
            memberships: None,
            max_doc: 0,
            _charge: None,
        })
    }

    fn build_memberships(
        &mut self,
        reader: &SegmentReader,
        key: &FacetMappingKey,
        cap: usize,
    ) -> tantivy::Result<bool> {
        // Bitmap counting does not need the document-to-ordinal map.
        self.collapsed_id_by_facet_ord = Vec::new();
        self.max_doc = reader.max_doc().max(1);
        if self.estimated_bytes(key) > cap {
            return Ok(false);
        }
        let Some(_planning) = crate::MemoryObserver::global().reserve_cache(
            self.collapsed_facets.len() * size_of::<Option<tantivy::postings::TermInfo>>(),
        ) else {
            return Ok(false);
        };
        let field = reader.schema().get_field(&key.field_name)?;
        let inverted = reader.inverted_index(field)?;
        let dense = self.max_doc.div_ceil(64) as usize * 8;
        let mut plans = Vec::with_capacity(self.collapsed_facets.len());
        for facet in &self.collapsed_facets {
            plans.push(inverted.get_term_info(&Term::from_facet(field, facet))?);
        }
        let bytes = plans
            .iter()
            .map(|info| {
                size_of::<FacetBits>()
                    + dense.min(info.as_ref().map_or(0, |i| i.doc_freq as usize * 4))
            })
            .sum::<usize>();
        if self.estimated_bytes(key).saturating_add(bytes) > cap {
            return Ok(false);
        }
        let Some(mut charge) = crate::MemoryObserver::global().reserve_cache(bytes) else {
            return Ok(false);
        };
        let mut memberships = Vec::with_capacity(plans.len());
        for info in plans {
            let mut bits = if info.as_ref().map_or(0, |i| i.doc_freq as usize * 4) < dense {
                FacetBits::Sparse(Vec::with_capacity(
                    info.as_ref().map_or(0, |i| i.doc_freq as usize),
                ))
            } else {
                FacetBits::Dense(BitSet::with_max_value(self.max_doc))
            };
            if let Some(info) = info {
                let mut postings = inverted.read_postings_from_terminfo(
                    &info,
                    tantivy::schema::IndexRecordOption::Basic,
                )?;
                while postings.doc() != TERMINATED {
                    match &mut bits {
                        FacetBits::Dense(bits) => bits.insert(postings.doc()),
                        FacetBits::Sparse(docs) => docs.push(postings.doc()),
                    }
                    postings.advance();
                }
            }
            memberships.push(bits);
        }
        charge.shrink_to(memberships.iter().map(bitmap_bytes).sum());
        self.memberships = Some(memberships);
        self._charge = Some(charge);
        Ok(true)
    }

    fn estimated_bytes(&self, key: &FacetMappingKey) -> usize {
        size_of::<Self>()
            + self.collapsed_id_by_facet_ord.len() * size_of::<usize>()
            + self
                .memberships
                .as_ref()
                .map_or(0, |values| values.iter().map(bitmap_bytes).sum::<usize>())
            + self
                .collapsed_facets
                .iter()
                .map(|facet| size_of::<Facet>() + facet.encoded_str().len())
                .sum::<usize>()
            + key.field_name.len()
            + key
                .roots
                .iter()
                .map(|facet| size_of::<Facet>() + facet.encoded_str().len())
                .sum::<usize>()
            + size_of::<FacetMappingKey>()
            + size_of::<FacetMappingCacheEntry>()
    }
}

fn collapse_to_requested_child(facet: &Facet, roots: &[Facet]) -> Option<Facet> {
    roots.iter().find_map(|root| {
        if !root.is_prefix_of(facet) {
            return None;
        }
        let encoded = facet.encoded_str().as_bytes();
        let child_start = if root.is_root() {
            0
        } else {
            root.encoded_str().len() + 1
        };
        let child_end = encoded[child_start..]
            .iter()
            .position(|byte| *byte == 0)
            .map_or(encoded.len(), |offset| child_start + offset);
        Facet::from_encoded(encoded[..child_end].to_vec()).ok()
    })
}

pub(crate) struct PreparedFacetCollector {
    field_name: String,
    roots: BTreeSet<Facet>,
    #[cfg(test)]
    cache: Option<Arc<Mutex<FacetMappingCache>>>,
}

impl PreparedFacetCollector {
    pub(crate) fn for_field(field_name: impl ToString) -> Self {
        Self {
            field_name: field_name.to_string(),
            roots: BTreeSet::new(),
            #[cfg(test)]
            cache: None,
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, FacetMappingCache> {
        #[cfg(test)]
        if let Some(cache) = &self.cache {
            return cache.lock().unwrap_or_else(|p| p.into_inner());
        }
        mapping_cache()
    }

    pub(crate) fn add_facet<T>(&mut self, facet_from: T)
    where
        Facet: From<T>,
    {
        let facet = Facet::from(facet_from);
        for existing in &self.roots {
            assert!(
                !existing.is_prefix_of(&facet) && !facet.is_prefix_of(existing),
                "facet roots may not contain one another"
            );
        }
        self.roots.insert(facet);
    }

    fn mapping_for_segment(
        &self,
        reader: &SegmentReader,
        facet_reader: &FacetReader,
    ) -> tantivy::Result<Arc<PreparedFacetMapping>> {
        self.mapping_kind(reader, facet_reader, false, None)
    }

    fn mapping_kind(
        &self,
        reader: &SegmentReader,
        facet_reader: &FacetReader,
        memberships: bool,
        root: Option<&Facet>,
    ) -> tantivy::Result<Arc<PreparedFacetMapping>> {
        let key = FacetMappingKey {
            segment_id: reader.segment_id(),
            field_name: self.field_name.clone(),
            roots: root.map_or_else(|| self.roots.iter().cloned().collect(), |r| vec![r.clone()]),
            memberships,
        };
        if let Some(mapping) = self.cache().get(&key) {
            return Ok(mapping);
        }

        let mut mapping = PreparedFacetMapping::build(facet_reader, &key.roots)?;
        if memberships && !mapping.build_memberships(reader, &key, MAPPING_CACHE_MAX_BYTES)? {
            return Ok(Arc::new(mapping));
        }
        let mapping = Arc::new(mapping);
        Ok(self.cache().insert(key, mapping))
    }

    pub(crate) fn memberships(
        &self,
        searcher: &Searcher,
    ) -> tantivy::Result<Option<FacetMemberships>> {
        let mut maps = Vec::new();
        let mut ordinals = Vec::new();
        let mut bytes = 0;
        for (ordinal, reader) in searcher.segment_readers().iter().enumerate() {
            let facet_reader = reader.facet_reader(&self.field_name)?;
            for root in &self.roots {
                let mapping = self.mapping_kind(reader, &facet_reader, true, Some(root))?;
                let Some(bits) = &mapping.memberships else {
                    return Ok(None);
                };
                bytes += bits.iter().map(bitmap_bytes).sum::<usize>();
                if bytes > MAPPING_CACHE_MAX_BYTES {
                    return Ok(None);
                }
                maps.push(mapping);
                ordinals.push(ordinal);
            }
        }
        Ok(Some(FacetMemberships(
            maps,
            ordinals,
            searcher.segment_readers().len(),
        )))
    }
}

fn bitmap_bytes(bits: &FacetBits) -> usize {
    size_of::<FacetBits>()
        + match bits {
            FacetBits::Dense(bits) => bits.max_value().div_ceil(64) as usize * 8,
            FacetBits::Sparse(docs) => docs.capacity() * size_of::<DocId>(),
        }
}

pub(crate) struct FacetMemberships(Vec<Arc<PreparedFacetMapping>>, Vec<usize>, usize);

impl FacetMemberships {
    pub(crate) fn count(&self, matches: &[BitSet]) -> PreparedFacetCounts {
        assert_eq!(self.2, matches.len());
        assert_eq!(self.0.len(), self.1.len());
        let mut counts = BTreeMap::new();
        for (map, ordinal) in self.0.iter().zip(&self.1) {
            let members = &matches[*ordinal];
            assert_eq!(map.max_doc, members.max_value());
            for (facet, bits) in map
                .collapsed_facets
                .iter()
                .zip(map.memberships.as_ref().unwrap())
            {
                let count = match bits {
                    FacetBits::Dense(bits) => (0..bits.max_value().div_ceil(64))
                        .map(|i| u64::from(bits.tinyset(i).intersect(members.tinyset(i)).len()))
                        .sum::<u64>(),
                    FacetBits::Sparse(docs) => {
                        docs.iter().filter(|&&doc| members.contains(doc)).count() as u64
                    }
                };
                if count > 0 {
                    *counts.entry(facet.clone()).or_insert(0) += count;
                }
            }
        }
        PreparedFacetCounts {
            facet_counts: counts,
        }
    }
}

fn mapping_cache() -> std::sync::MutexGuard<'static, FacetMappingCache> {
    FACET_MAPPING_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) struct PreparedFacetSegmentCollector {
    #[cfg(any(test, feature = "test-support"))]
    collection_calls: Option<Arc<std::sync::atomic::AtomicU64>>,
    reader: FacetReader,
    mapping: Arc<PreparedFacetMapping>,
    counts: Vec<u64>,
}

#[cfg(test)]
impl PreparedFacetSegmentCollector {
    fn shares_mapping_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mapping, &other.mapping)
    }
}

impl SegmentCollector for PreparedFacetSegmentCollector {
    type Fruit = PreparedFacetCounts;

    fn collect(&mut self, doc: DocId, _: Score) {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(calls) = &self.collection_calls {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let mut previous_collapsed_id = NO_COLLAPSED_FACET;
        // Cold facet evidence put more than 99% in collection. Reusing only the
        // immutable segment plan preserves per-document counts; the prepared-mapping
        // unit test and executor facet parity fail if collapse or deduplication changes.
        for facet_ord in self.reader.facet_ords(doc) {
            let collapsed_id = self.mapping.collapsed_id_by_facet_ord[facet_ord as usize];
            if collapsed_id != NO_COLLAPSED_FACET && collapsed_id != previous_collapsed_id {
                self.counts[collapsed_id] += 1;
            }
            previous_collapsed_id = collapsed_id;
        }
    }

    fn harvest(self) -> Self::Fruit {
        let facet_counts = self
            .mapping
            .collapsed_facets
            .iter()
            .cloned()
            .zip(self.counts)
            .filter(|(_, count)| *count > 0)
            .collect();
        PreparedFacetCounts { facet_counts }
    }
}

impl Collector for PreparedFacetCollector {
    type Fruit = PreparedFacetCounts;
    type Child = PreparedFacetSegmentCollector;

    fn for_segment(
        &self,
        _: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let facet_reader = reader.facet_reader(&self.field_name)?;
        let mapping = self.mapping_for_segment(reader, &facet_reader)?;
        let counts = vec![0; mapping.collapsed_facets.len()];
        Ok(PreparedFacetSegmentCollector {
            #[cfg(any(test, feature = "test-support"))]
            collection_calls: super::facet_collection_probe::subscribed(reader.segment_id()),
            reader: facet_reader,
            mapping,
            counts,
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, segment_counts: Vec<Self::Fruit>) -> tantivy::Result<Self::Fruit> {
        let mut facet_counts = BTreeMap::new();
        for segment in segment_counts {
            for (facet, count) in segment.facet_counts {
                *facet_counts.entry(facet).or_insert(0) += count;
            }
        }
        Ok(PreparedFacetCounts { facet_counts })
    }
}

#[derive(Clone, Default)]
pub(crate) struct PreparedFacetCounts {
    facet_counts: BTreeMap<Facet, u64>,
}

impl PreparedFacetCounts {
    pub(crate) fn from_counts(facet_counts: BTreeMap<Facet, u64>) -> Self {
        Self { facet_counts }
    }

    pub(crate) fn get<T>(&self, facet_from: T) -> impl Iterator<Item = (&Facet, u64)>
    where
        Facet: From<T>,
    {
        let facet = Facet::from(facet_from);
        let lower_bound = Bound::Excluded(facet.clone());
        let upper_bound = if facet.is_root() {
            Bound::Unbounded
        } else {
            let mut encoded_after = facet.encoded_str().to_owned();
            encoded_after.push('\u{1}');
            let facet_after = Facet::from_encoded(encoded_after.into_bytes())
                .expect("facet bounds are valid UTF-8");
            Bound::Excluded(facet_after)
        };
        self.facet_counts
            .range((lower_bound, upper_bound))
            .map(|(facet, count)| (facet, *count))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FacetMappingCache, FacetMappingKey, PreparedFacetCollector, PreparedFacetMapping,
        NO_COLLAPSED_FACET,
    };
    use std::sync::Arc;
    use tantivy::collector::Collector;
    use tantivy::query::AllQuery;
    use tantivy::schema::{Facet, FacetOptions, Schema};
    use tantivy::{doc, Index};

    #[test]
    fn prepared_mapping_is_reused_without_changing_hierarchical_counts() {
        let mut schema_builder = Schema::builder();
        let facet_field = schema_builder.add_facet_field("_facets", FacetOptions::default());
        let index = Index::create_in_ram(schema_builder.build());
        let mut writer = index.writer(15_000_000).unwrap();
        writer
            .add_document(doc!(
                facet_field => Facet::from("/category/electronics/phones"),
                facet_field => Facet::from("/category/electronics/laptops"),
                facet_field => Facet::from("/brand/Acme"),
            ))
            .unwrap();
        writer
            .add_document(doc!(
                facet_field => Facet::from("/category/electronics/phones"),
                facet_field => Facet::from("/brand/Other"),
            ))
            .unwrap();
        writer
            .add_document(doc!(
                facet_field => Facet::from("/category/books/fiction"),
                facet_field => Facet::from("/brand/Acme"),
            ))
            .unwrap();
        let mut noise = tantivy::TantivyDocument::default();
        for id in 0..5000 {
            noise.add_facet(facet_field, Facet::from(&format!("/unused/{id}")));
        }
        writer.add_document(noise).unwrap();
        writer.commit().unwrap();

        let searcher = index.reader().unwrap().searcher();
        let mut collector = PreparedFacetCollector::for_field("_facets");
        collector.add_facet("/category");
        collector.add_facet("/brand");

        super::PLAN_VISITS.with(|v| v.set(0));
        let first = collector
            .for_segment(0, searcher.segment_reader(0))
            .unwrap();
        assert!(
            super::PLAN_VISITS.with(std::cell::Cell::get) < 16,
            "unrequested facet dictionaries must not be decoded"
        );
        let second = collector
            .for_segment(0, searcher.segment_reader(0))
            .unwrap();
        assert!(first.shares_mapping_with(&second));

        let counts = searcher.search(&AllQuery, &collector).unwrap();
        let categories: Vec<(String, u64)> = counts
            .get("/category")
            .map(|(facet, count)| (facet.to_path_string(), count))
            .collect();
        let brands: Vec<(String, u64)> = counts
            .get("/brand")
            .map(|(facet, count)| (facet.to_path_string(), count))
            .collect();
        assert_eq!(
            categories,
            vec![
                ("/category/books".to_string(), 1),
                ("/category/electronics".to_string(), 2),
            ]
        );
        assert_eq!(
            brands,
            vec![
                ("/brand/Acme".to_string(), 2),
                ("/brand/Other".to_string(), 1),
            ]
        );
    }

    #[test]
    fn prepared_mapping_cache_enforces_entry_and_byte_limits() {
        let mut cache = FacetMappingCache {
            max_entries: 2,
            max_bytes: 1_000,
            ..FacetMappingCache::default()
        };
        for _ in 0..3 {
            let key = FacetMappingKey {
                segment_id: tantivy::index::SegmentId::generate_random(),
                field_name: "_facets".to_string(),
                roots: vec![Facet::from("/category")],
                memberships: false,
            };
            let mapping = Arc::new(PreparedFacetMapping {
                collapsed_id_by_facet_ord: vec![NO_COLLAPSED_FACET],
                collapsed_facets: Vec::new(),
                memberships: None,
                max_doc: 0,
                _charge: None,
            });
            cache.insert(key, mapping);
        }
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.estimated_bytes <= cache.max_bytes);

        let entries_before_oversized_insert = cache.entries.len();
        let oversized_key = FacetMappingKey {
            segment_id: tantivy::index::SegmentId::generate_random(),
            field_name: "_facets".to_string(),
            roots: vec![Facet::from("/category")],
            memberships: false,
        };
        let oversized_mapping = Arc::new(PreparedFacetMapping {
            collapsed_id_by_facet_ord: vec![NO_COLLAPSED_FACET; 200],
            collapsed_facets: Vec::new(),
            memberships: None,
            max_doc: 0,
            _charge: None,
        });
        cache.insert(oversized_key, oversized_mapping);
        assert_eq!(cache.entries.len(), entries_before_oversized_insert);
    }

    #[test]
    fn bitmap_counts_keep_hierarchy_deletes_and_memory_refusal() {
        let mut schema = Schema::builder();
        let id = schema.add_text_field("id", tantivy::schema::STRING);
        let field = schema.add_facet_field("_facets", FacetOptions::default());
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        writer.add_document(doc!(id=>"a",field=>Facet::from("/category/a/x"),field=>Facet::from("/category/a/y"),field=>Facet::from("/brand/A"))).unwrap();
        writer
            .add_document(
                doc!(id=>"b",field=>Facet::from("/category/b/x"),field=>Facet::from("/brand/B")),
            )
            .unwrap();
        writer
            .add_document(
                doc!(id=>"c",field=>Facet::from("/category/a/z"),field=>Facet::from("/brand/C")),
            )
            .unwrap();
        writer.commit().unwrap();
        let mut collector = PreparedFacetCollector::for_field("_facets");
        collector.add_facet("/category");
        collector.add_facet("/brand");
        let mut earlier = None;
        for deleted in [false, true] {
            if deleted {
                writer.delete_term(tantivy::Term::from_field_text(id, "c"));
                writer.commit().unwrap();
            }
            // Raw Tantivy fixture: open the committed snapshot each time;
            // there is no Flapjack Index owner or rank cache in this test.
            let reader = index.reader().unwrap();
            let searcher = reader.searcher();
            let maps = collector.memberships(&searcher).unwrap().unwrap();
            let mut matches = Vec::new();
            for r in searcher.segment_readers() {
                let mut bits = tantivy_common::BitSet::with_max_value(r.max_doc().max(1));
                for doc in r.doc_ids_alive() {
                    bits.insert(doc);
                }
                matches.push(bits);
            }
            let exact = searcher.search(&AllQuery, &collector).unwrap();
            assert_eq!(maps.count(&matches).facet_counts, exact.facet_counts);
            if let Some(old) = &earlier {
                assert!(Arc::ptr_eq(old, &maps.0[0]));
            }
            earlier = Some(Arc::clone(&maps.0[0]));
            let r = searcher.segment_reader(0);
            let key = FacetMappingKey {
                segment_id: r.segment_id(),
                field_name: "_facets".into(),
                roots: collector.roots.iter().cloned().collect(),
                memberships: true,
            };
            let mut refused =
                PreparedFacetMapping::build(&r.facet_reader("_facets").unwrap(), &key.roots)
                    .unwrap();
            assert!(!refused.build_memberships(r, &key, 0).unwrap());
            assert!(refused.memberships.is_none());
        }
        writer.wait_merging_threads().unwrap();
    }
    #[test]
    fn sparse_facet_memberships_fit_without_duplicating_shared_roots() {
        let mut schema = Schema::builder();
        let field = schema.add_facet_field("_facets", FacetOptions::default());
        let index = Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for i in 0..10000 {
            writer.add_document(doc!(field=>Facet::from("/brand/Common"),field=>Facet::from(&format!("/brand/b{}",i%100)),field=>Facet::from(&format!("/category/c{}",i%10)))).unwrap();
        }
        writer.commit().unwrap();
        writer.wait_merging_threads().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let cache = Arc::new(super::Mutex::new(FacetMappingCache::default()));
        let mut both = PreparedFacetCollector::for_field("_facets");
        both.cache = Some(Arc::clone(&cache));
        both.add_facet("/brand");
        both.add_facet("/category");
        let maps = both.memberships(&searcher).unwrap().unwrap();
        let mut brand = PreparedFacetCollector::for_field("_facets");
        brand.cache = Some(cache);
        brand.add_facet("/brand");
        let subset = brand.memberships(&searcher).unwrap().unwrap();
        let mut seen = std::collections::HashSet::new();
        let bytes = maps
            .0
            .iter()
            .chain(&subset.0)
            .filter(|m| seen.insert(Arc::as_ptr(m)))
            .map(|m| {
                m.memberships
                    .as_ref()
                    .unwrap()
                    .iter()
                    .map(super::bitmap_bytes)
                    .sum::<usize>()
            })
            .sum::<usize>();
        let dense = 111 * 10000_u32.div_ceil(64) as usize * 8;
        assert!(
            bytes < dense / 2,
            "shared sparse storage must fit: {bytes} vs dense {dense}"
        );
        let mut bits = tantivy_common::BitSet::with_max_value(10000);
        for i in 0..10000 {
            bits.insert(i);
        }
        assert_eq!(
            maps.count(&[bits]).facet_counts,
            searcher.search(&AllQuery, &both).unwrap().facet_counts
        );
    }
}
