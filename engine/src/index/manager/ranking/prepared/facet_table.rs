//! The prepared facet table: each countable attribute's exact facet counts
//! over every live record of one reader's segments, built by a background
//! worker after each reload, never on a search thread.
//!
//! The empty query with facets (the first request of every InstantSearch
//! page) reads it instead of counting every record. It is keyed by the
//! segments and their delete stamps, never by Tantivy's generation id, which
//! restarts for every new reader: a search reads it only when the searcher
//! it holds has exactly those segments and deletes, so it never serves
//! counts of other data. Counts come from the request path's own collector
//! and extraction (`attribute_counts`), so they equal today's by
//! construction. Whether a request may read it is decided in
//! `search_phases/facet_table.rs`.
use super::RankingColumnsCache;
use crate::index::settings::IndexSettings;
use crate::query::executor::{attribute_counts, sort_and_truncate_facet_counts, MAX_FACET_VALUES};
use crate::types::{FacetCount, FacetRequest, FacetStats};
use crate::MemoryObserver;
use std::collections::BTreeMap;
use std::mem::size_of;
use std::path::Path;
use std::sync::{Arc, Weak};
use tantivy::index::SegmentId;
use tantivy::schema::Facet;
use tantivy::{DocSet, IndexReader, Opstamp, Searcher};

#[cfg(test)]
thread_local! { static BUILD_VALUES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// Values kept per attribute: Algolia's `maxValuesPerFacet` maximum, so
/// every request's top values are a prefix of these.
pub(crate) const TABLE_VALUES: usize = MAX_FACET_VALUES;
/// An attribute with more distinct values is left out of the table (SKUs,
/// EANs): requests naming it count as today.
pub(crate) const MAX_DISTINCT_VALUES: usize = 100_000;
/// The most bytes one index's table holds. Attributes that would pass it are
/// left out, in name order; requests naming them count as today.
pub(crate) const MAX_TABLE_BYTES: usize = 8 * 1024 * 1024;

/// Caps on what one table holds.
#[derive(Clone, Copy)]
pub(crate) struct Caps {
    pub(crate) distinct: usize,
    pub(crate) bytes: usize,
}

impl Caps {
    pub(crate) const SERVER: Caps = Caps {
        distinct: MAX_DISTINCT_VALUES,
        bytes: MAX_TABLE_BYTES,
    };
}

/// A searcher's segments with their delete stamps.
pub(crate) type SegmentsKey = BTreeMap<SegmentId, Option<Opstamp>>;

pub(crate) struct FacetTable {
    segments: Vec<(SegmentId, Option<Opstamp>)>,
    /// The countable attributes the build was asked for, sorted.
    asked: Vec<String>,
    /// Live records of those segments: the empty query's nbHits.
    records: usize,
    attributes: Vec<(String, AttributeCounts)>,
    #[cfg_attr(not(test), allow(dead_code))]
    bytes: usize,
    _charge: crate::index::memory_observer::CacheMemoryCharge,
}

/// One attribute's counts over every live record.
pub(crate) struct AttributeCounts {
    /// At most `TABLE_VALUES` values, in today's order (count descending,
    /// then value).
    pub(crate) top: Vec<FacetCount>,
    /// All distinct values, also those past `top`.
    pub(crate) distinct: usize,
    /// Over all values, not only `top`; `None` unless every value is a
    /// finite number.
    pub(crate) stats: Option<FacetStats>,
}

impl FacetTable {
    pub(crate) fn records(&self) -> usize {
        self.records
    }

    pub(crate) fn attribute(&self, name: &str) -> Option<&AttributeCounts> {
        self.attributes
            .binary_search_by(|(field, _)| field.as_str().cmp(name))
            .ok()
            .map(|position| &self.attributes[position].1)
    }

    fn has_segments(&self, segments: &SegmentsKey) -> bool {
        self.segments
            .iter()
            .map(|(id, deleted)| (id, deleted))
            .eq(segments.iter())
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Counts `asked` over every live record of `searcher`, with the request
    /// path's collector and extraction. Attributes over a cap are left out.
    fn build(
        searcher: &Searcher,
        asked: Vec<String>,
        caps: Caps,
        budget: &MemoryObserver,
    ) -> Option<Self> {
        // A retained-table budget plus four temporary budgets and reader
        // scratch: reserve before constructing any counting maps.
        let peak = caps.bytes.saturating_mul(5).saturating_add(1024 * 1024);
        let mut charge = budget.reserve_cache(peak)?;
        let mut asked = asked;
        asked.sort();
        asked.dedup();
        asked.shrink_to_fit();
        let segments: Vec<_> = searcher
            .generation()
            .segments()
            .iter()
            .map(|(id, deleted)| (*id, *deleted))
            .collect();
        // Account for the buffers actually retained, including capacity and
        // names. The collector's temporary count map is not a retained table.
        let mut bytes = size_of::<Self>()
            + asked.capacity() * size_of::<String>()
            + asked.iter().map(String::capacity).sum::<usize>()
            + segments.capacity() * size_of::<(SegmentId, Option<Opstamp>)>();
        if bytes > caps.bytes {
            return None;
        }
        let requests = countable_roots(&asked);
        let records = searcher.num_docs() as usize;
        let mut attributes = Vec::new();
        for request in &requests {
            let counts = match bounded_counts(searcher, request, caps) {
                Ok(Some(counts)) => counts,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%error, "facet table count failed; requests count as today");
                    return None;
                }
            };
            let (mut values, stats) = attribute_counts(&counts, request);
            let distinct = values.len();
            if distinct > caps.distinct {
                continue;
            }
            sort_and_truncate_facet_counts(&mut values, TABLE_VALUES);
            values.shrink_to_fit();
            let field = request.field.clone();
            let attribute_bytes = size_of::<(String, AttributeCounts)>()
                + field.capacity()
                + values.capacity() * size_of::<FacetCount>()
                + values
                    .iter()
                    .map(|value| value.path.capacity())
                    .sum::<usize>();
            if bytes + attribute_bytes > caps.bytes {
                continue;
            }
            bytes += attribute_bytes;
            attributes.push((
                field,
                AttributeCounts {
                    top: values,
                    distinct,
                    stats,
                },
            ));
        }
        attributes.shrink_to_fit();
        bytes +=
            (attributes.capacity() - attributes.len()) * size_of::<(String, AttributeCounts)>();
        if bytes > caps.bytes {
            tracing::warn!(bytes, "facet table memory refused; requests count as today");
            return None;
        }
        charge.shrink_to(bytes);
        Some(Self {
            _charge: charge,
            segments,
            asked,
            records,
            attributes,
            bytes,
        })
    }
}

/// Count one direct-child facet at a time. The inverted facet field already
/// has ancestor terms, so a child's posting set counts each record once even
/// when it holds several descendants. No vector spans the whole dictionary.
fn bounded_counts(
    searcher: &Searcher,
    request: &FacetRequest,
    caps: Caps,
) -> tantivy::Result<Option<crate::query::executor::PreparedFacetCounts>> {
    let field = searcher.schema().get_field("_facets")?;
    let root = Facet::from(&request.path);
    let prefix = format!("{}\0", root.encoded_str());
    let upper = format!("{}\u{1}", root.encoded_str());
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut bytes = 0usize;
    // Four retained-table budgets cover temporary nodes, extraction and sort
    // buffers. Charge this peak before the build; never fill an unbounded map.
    let byte_cap = caps.bytes.saturating_mul(4);
    for reader in searcher.segment_readers() {
        let inverted = reader.inverted_index(field)?;
        let mut terms = inverted
            .terms()
            .range()
            .ge(prefix.as_bytes())
            .lt(upper.as_bytes())
            .into_stream()?;
        while terms.advance() {
            if terms.key()[prefix.len()..].contains(&0) {
                continue;
            }
            let encoded = std::str::from_utf8(terms.key()).map_err(|error| {
                tantivy::TantivyError::InvalidArgument(format!("invalid facet term: {error}"))
            })?;
            let info = terms.value();
            let count = if reader.num_deleted_docs() == 0 {
                u64::from(info.doc_freq)
            } else {
                let mut postings = inverted
                    .read_postings_from_terminfo(info, tantivy::schema::IndexRecordOption::Basic)?;
                let mut count = 0;
                while postings.doc() != tantivy::TERMINATED {
                    count += u64::from(!reader.is_deleted(postings.doc()));
                    postings.advance();
                }
                count
            };
            if count == 0 {
                continue;
            }
            if let Some(total) = counts.get_mut(encoded) {
                *total += count;
                continue;
            }
            #[cfg(test)]
            BUILD_VALUES.with(|seen| seen.set(seen.get() + 1));
            // Conservative space for B-tree nodes, both extraction vectors,
            // decoded paths and the sort scratch, before copying this key.
            let incoming = 256usize.saturating_add(encoded.len().saturating_mul(4));
            if counts.len() >= caps.distinct || bytes.saturating_add(incoming) > byte_cap {
                return Ok(None);
            }
            bytes += incoming;
            counts.insert(encoded.to_owned(), count);
        }
    }
    let facets = counts
        .into_iter()
        .map(|(encoded, count)| {
            Facet::from_encoded(encoded.into_bytes())
                .map(|facet| (facet, count))
                .map_err(|error| {
                    tantivy::TantivyError::InvalidArgument(format!("invalid facet term: {error}"))
                })
        })
        .collect::<tantivy::Result<BTreeMap<_, _>>>()?;
    Ok(Some(
        crate::query::executor::PreparedFacetCounts::from_counts(facets),
    ))
}

/// The request each attribute would make (`/<name>`), leaving out names the
/// collector cannot count beside the others: an invalid or root path, or one
/// whose path contains another's (`a` and `a/b`), which today's collector
/// refuses to hold together.
fn countable_roots(asked: &[String]) -> Vec<FacetRequest> {
    let roots: Vec<(String, Option<Facet>)> = asked
        .iter()
        .map(|name| {
            let path = format!("/{name}");
            let facet = Facet::from_text(&path)
                .ok()
                .filter(|facet| !facet.is_root());
            (path, facet)
        })
        .collect();
    asked
        .iter()
        .zip(&roots)
        .filter_map(|(name, (path, facet))| {
            let facet = facet.as_ref()?;
            let alone = roots.iter().all(|(other_path, other)| {
                other_path == path
                    || other.as_ref().is_none_or(|other| {
                        !other.is_prefix_of(facet) && !facet.is_prefix_of(other)
                    })
            });
            alone.then(|| FacetRequest {
                field: name.clone(),
                path: path.clone(),
                value_query: None,
            })
        })
        .collect()
}

impl RankingColumnsCache {
    /// The table built on exactly `segments` (ids and delete stamps), if it
    /// is the one this index holds. Never builds and never waits.
    pub(crate) fn facet_table(&self, segments: &SegmentsKey) -> Option<Arc<FacetTable>> {
        let table = self.facet_table.lock().ok()?.clone()?;
        table.has_segments(segments).then_some(table)
    }

    /// Tables this index has built and published.
    #[cfg(test)]
    pub(crate) fn facet_tables_built(&self) -> usize {
        self.facet_tables_built
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Replaces the held table, for tests that need one built on other data.
    #[cfg(test)]
    pub(crate) fn replace_facet_table_for_test(&self, table: Option<Arc<FacetTable>>) {
        *self.facet_table.lock().unwrap() = table;
    }

    /// The held table, whatever segments it was built on.
    #[cfg(test)]
    pub(crate) fn held_facet_table_for_test(&self) -> Option<Arc<FacetTable>> {
        self.facet_table.lock().unwrap().clone()
    }

    /// The side worker's job: builds the table of the reader's current
    /// segments for the index's countable attributes and publishes it. Holds
    /// the cache only weakly while counting, so a closed index is not kept.
    pub(super) fn build_facet_table(
        weak: &Weak<Self>,
        reader: &IndexReader,
        dir: &Path,
        index: &str,
        budget: &MemoryObserver,
    ) {
        let mut asked: Vec<String> = IndexSettings::load(dir.join("settings.json"))
            .map(|settings| settings.countable_facet_set().into_iter().collect())
            .unwrap_or_default();
        asked.sort();
        let searcher = reader.searcher();
        {
            let Some(cache) = weak.upgrade() else {
                return;
            };
            let Ok(mut held) = cache.facet_table.lock() else {
                return;
            };
            if held.as_ref().is_some_and(|table| {
                table.has_segments(searcher.generation().segments()) && table.asked == asked
            }) {
                return;
            }
            // The old table now matches only searchers taken before this
            // reload; it is freed so two tables are never held at once.
            *held = None;
        }
        if asked.is_empty() || !budget.admits(0) {
            return;
        }
        #[cfg(any(test, feature = "test-support"))]
        super::test_hooks::checkpoint(&format!("facet-table:{index}"), u32::MAX);
        let started = std::time::Instant::now();
        let table = FacetTable::build(&searcher, asked, Caps::SERVER, budget);
        if let Some(table) = &table {
            tracing::debug!(
                index,
                records = table.records,
                attributes = table.attributes.len(),
                bytes = table.bytes,
                elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
                "facet table built"
            );
        }
        let Some(cache) = weak.upgrade() else {
            return;
        };
        let Ok(mut held) = cache.facet_table.lock() else {
            return;
        };
        #[cfg(test)]
        if table.is_some() {
            cache
                .facet_tables_built
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        *held = table.map(Arc::new);
    }
}

/// Builds a table of `searcher` directly, for tests of serving rules.
#[cfg(test)]
pub(crate) fn build_for_test(searcher: &Searcher, asked: &[&str], caps: Caps) -> Arc<FacetTable> {
    let asked = asked.iter().map(|name| name.to_string()).collect();
    Arc::new(FacetTable::build(searcher, asked, caps, MemoryObserver::global()).unwrap())
}

#[cfg(any(test, feature = "test-support"))]
impl RankingColumnsCache {
    /// Counts a request the table answered.
    pub(crate) fn note_facet_table_read(&self) {
        self.facet_table_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(any(test, feature = "test-support"))]
impl crate::IndexManager {
    /// Requests of `tenant` its facet table has answered.
    pub fn facet_table_reads_for_test(&self, tenant: &str) -> usize {
        self.get_or_load(tenant)
            .unwrap()
            .ranking_columns
            .facet_table_reads
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Waits up to 20 s for the background build to publish a table of
    /// `tenant`'s current segments.
    pub fn wait_for_facet_table_for_test(&self, tenant: &str) -> bool {
        let index = self.get_or_load(tenant).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let searcher = index.reader().searcher();
            if index
                .ranking_columns
                .facet_table(searcher.generation().segments())
                .is_some()
            {
                return true;
            }
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Builds `tenant`'s table of its current segments on this thread, with
    /// attributes of more than `distinct_cap` values left out, and holds it.
    /// Call after `wait_for_facet_table_for_test`, so no background build
    /// replaces it.
    pub fn build_facet_table_now_for_test(&self, tenant: &str, distinct_cap: usize) {
        let index = self.get_or_load(tenant).unwrap();
        let mut asked: Vec<String> = self
            .get_settings(tenant)
            .map(|settings| settings.countable_facet_set().into_iter().collect())
            .unwrap_or_default();
        asked.sort();
        let caps = Caps {
            distinct: distinct_cap,
            ..Caps::SERVER
        };
        let table = FacetTable::build(
            &index.reader().searcher(),
            asked,
            caps,
            MemoryObserver::global(),
        );
        *index.ranking_columns.facet_table.lock().unwrap() = table.map(Arc::new);
    }

    /// Drops `tenant`'s table: its searches count as without one.
    pub fn drop_facet_table_for_test(&self, tenant: &str) {
        let index = self.get_or_load(tenant).unwrap();
        *index.ranking_columns.facet_table.lock().unwrap() = None;
    }
}

#[cfg(test)]
pub(crate) fn build_with_peak_probe_for_test(
    searcher: &Searcher,
    asked: &[&str],
    caps: Caps,
    observer: &MemoryObserver,
) -> (Arc<FacetTable>, usize) {
    BUILD_VALUES.with(|seen| seen.set(0));
    let table = FacetTable::build(
        searcher,
        asked.iter().map(|name| name.to_string()).collect(),
        caps,
        observer,
    )
    .unwrap();
    (Arc::new(table), BUILD_VALUES.with(std::cell::Cell::get))
}
