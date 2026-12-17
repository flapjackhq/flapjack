//! Per-segment static rank arrays for configured ranking, shared by searches.
//!
//! Each segment gets one array per static attribute (the record's place among
//! that segment's values) and one for objectID. They are built from the
//! `_json_filter` fast columns when a reload first shows the segment, never by
//! a query and never under a lock a search or write takes. A request whose
//! attributes lack an array on any segment takes the exact ranker instead.
use super::route::CollectorReason;
use super::{
    parse_custom_ranking_specs, parse_ranking_criteria, RankingCriterion, RankingSortValue,
};
use crate::index::settings::IndexSettings;
use crate::MemoryObserver;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, TryLockError};
use tantivy::columnar::{Cardinality, DynamicColumn, StrColumn};
use tantivy::index::SegmentId;
use tantivy::{DocId, IndexReader, SegmentReader};

fn poisoned() -> tantivy::TantivyError {
    tantivy::TantivyError::InvalidArgument("ranking column cache lock poisoned".into())
}

#[derive(Default)]
pub(crate) struct RankingColumnsCache {
    state: Mutex<CacheState>,
    // Signalled when a build releases a segment claim, or a background job ends or queues.
    released: std::sync::Condvar,
    #[cfg(test)]
    built_segments: std::sync::atomic::AtomicUsize,
    // Arrays built (objectID and attribute arrays alike).
    #[cfg(test)]
    built_arrays: std::sync::atomic::AtomicUsize,
    // Background build threads started.
    #[cfg(test)]
    background_threads: std::sync::atomic::AtomicUsize,
    // Lookups that went to sleep waiting for a build, counted just before.
    #[cfg(test)]
    lookups_slept: std::sync::atomic::AtomicUsize,
    // Where this index's background builds take a slot.
    pool: background::PoolRef,
    // The newest facet table built, for whichever segments it was built on.
    facet_table: Mutex<Option<Arc<facet_table::FacetTable>>>,
    // Facet tables built and published.
    #[cfg(test)]
    facet_tables_built: std::sync::atomic::AtomicUsize,
    // Requests the facet table answered.
    #[cfg(any(test, feature = "test-support"))]
    facet_table_reads: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct CacheState {
    segments: HashMap<SegmentId, SegmentRanks>,
    // Claimed by a running build. Another build waits for that segment, then
    // builds only the arrays still missing on it: every build ends with its
    // own attributes on every segment, and no array is built twice.
    building: HashSet<SegmentId>,
    // The index's one background build thread, while it runs.
    background: Option<background::Background>,
}

/// An array, or why this segment takes the exact ranker for it
/// (`RanksUnsupported`, `RanksFailed` or `RanksRefused`).
type Built<T> = Result<Arc<T>, CollectorReason>;

struct SegmentRanks {
    short_prefixes: Option<Arc<super::tagged_word::ShortPrefixes>>,
    // Claimed once: building, ready or unavailable until this segment is merged.
    prefixes_attempted: bool,
    /// An error: the whole segment takes the exact ranker.
    ids: Built<Vec<u32>>,
    /// An error: this attribute takes the exact ranker on this segment.
    columns: HashMap<String, Built<RankingColumn>>,
    ordered: Arc<Mutex<PreparedOrder>>,
}

impl Default for SegmentRanks {
    // Every new entry gets its ids from the build that creates it.
    fn default() -> Self {
        Self {
            short_prefixes: None,
            prefixes_attempted: false,
            ids: Err(CollectorReason::RanksUnbuilt),
            columns: HashMap::new(),
            ordered: Arc::default(),
        }
    }
}

/// What one segment's build produced, inserted under the cache lock.
struct SegmentBuild {
    ids: Option<Built<Vec<u32>>>,
    columns: Vec<(String, Built<RankingColumn>)>,
}

impl RankingColumnsCache {
    pub(super) fn short_prefixes(
        &self,
        id: SegmentId,
    ) -> Option<Arc<super::tagged_word::ShortPrefixes>> {
        self.state
            .lock()
            .ok()?
            .segments
            .get(&id)?
            .short_prefixes
            .clone()
    }

    fn prefixes_pending(&self, reader: &IndexReader) -> bool {
        self.state.lock().is_ok_and(|state| {
            let searcher = reader.searcher();
            let segments = searcher.segment_readers();
            // No catalog-only job while missing/failed ids prevent routing.
            // A needed rank build already queues its own background pass.
            let usable = segments.iter().all(|segment| {
                state
                    .segments
                    .get(&segment.segment_id())
                    .is_some_and(|entry| entry.ids.is_ok())
            });
            usable
                && segments.iter().any(|segment| {
                    state
                        .segments
                        .get(&segment.segment_id())
                        .is_some_and(|entry| entry.ids.is_ok() && !entry.prefixes_attempted)
                })
        })
    }

    // Rank arrays are already published. This neither holds their claim nor
    // makes a writer wait: inline preparation only queues this existing job.
    fn build_prefixes(
        weak: &std::sync::Weak<Self>,
        reader: &IndexReader,
        index: &str,
        budget: &MemoryObserver,
    ) {
        for segment in reader.searcher().segment_readers() {
            let Some(cache) = weak.upgrade() else {
                return;
            };
            let id = segment.segment_id();
            let Ok(mut state) = cache.state.lock() else {
                return;
            };
            let Some(entry) = state.segments.get_mut(&id) else {
                continue;
            };
            if entry.ids.is_err() || entry.prefixes_attempted {
                continue;
            }
            entry.prefixes_attempted = true;
            drop(state);
            // A queued or running catalog does not keep a closed index's
            // array job alive. Upgrade again only to publish its result.
            drop(cache);
            #[cfg(test)]
            test_hooks::checkpoint(&format!("short-prefix:{index}"), segment.max_doc());
            let start = std::time::Instant::now();
            let catalog = match super::tagged_word::ShortPrefixes::build(segment, budget) {
                Ok(catalog) => catalog,
                Err(error) => {
                    tracing::warn!(index, segment = %id.uuid_string(), %error,
                        "short-prefix catalog unavailable; keeping dictionary scan");
                    None
                }
            };
            if let Some(catalog) = &catalog {
                tracing::debug!(index, segment = %id.uuid_string(), terms = catalog.visited,
                    bytes = catalog.bytes, elapsed_ms = start.elapsed().as_secs_f64() * 1000.0,
                    "short-prefix catalog built");
            }
            let Some(cache) = weak.upgrade() else {
                return;
            };
            if let Ok(mut state) = cache.state.lock() {
                if let Some(entry) = state.segments.get_mut(&id) {
                    entry.short_prefixes = catalog.map(Arc::new);
                }
            };
        }
    }

    /// Segments whose rank arrays were built, by any caller.
    #[cfg(test)]
    pub(crate) fn built_segment_count(&self) -> usize {
        self.built_segments
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether every segment of the reader's searcher has arrays for `fields`.
    #[cfg(test)]
    pub(crate) fn ready_for_test(&self, fields: &[&str], reader: &IndexReader) -> bool {
        let fields: Vec<String> = fields.iter().map(|field| field.to_string()).collect();
        self.lookup(&fields, reader.searcher().segment_readers(), None)
            .unwrap()
            .is_ok()
    }

    /// Arrays built, by any caller.
    #[cfg(test)]
    pub(crate) fn built_array_count(&self) -> usize {
        self.built_arrays.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Segment ids holding any arrays.
    #[cfg(test)]
    pub(crate) fn cached_segment_ids(&self) -> HashSet<SegmentId> {
        self.state
            .lock()
            .unwrap()
            .segments
            .keys()
            .copied()
            .collect()
    }

    /// Builds the arrays `fields` need on every segment of the reader's
    /// current searcher that lacks them, on the calling thread. Only the
    /// brief claim and insert lock the cache; searches meanwhile take the
    /// exact ranker for unbuilt segments. A segment another build has claimed
    /// is waited for, never skipped: that build may lack attributes this one
    /// needs (a settings change during a cold open's build). Failures are
    /// logged and leave that segment on the exact ranker; nothing is returned
    /// to fail a reload.
    ///
    /// With `inline_limit`, segments of more records are neither built nor
    /// waited for; the result says whether any of them still needs work
    /// (or is held by another build), for the caller to hand to a
    /// background build.
    pub(crate) fn build_unseen(
        &self,
        reader: &IndexReader,
        fields: &[String],
        index: &str,
        budget: &MemoryObserver,
        inline_limit: Option<u32>,
    ) -> bool {
        // objectID arrays are built even with no static attribute: every
        // fast key ends with the id tie-break.
        let mut deferred = false;
        let searcher = reader.searcher();
        for segment in searcher.segment_readers() {
            let id = segment.segment_id();
            let Ok(mut state) = self.state.lock() else {
                return deferred;
            };
            if inline_limit.is_some_and(|limit| segment.max_doc() > limit) {
                deferred |= state.building.contains(&id)
                    || needs(state.segments.get(&id), fields).is_some();
                continue;
            }
            while state.building.contains(&id) {
                let Ok(next) = self.released.wait(state) else {
                    return deferred;
                };
                state = next;
            }
            let Some((need_ids, missing, retry)) = needs(state.segments.get(&id), fields) else {
                continue;
            };
            state.building.insert(id);
            drop(state);
            let claim = Claim { cache: self, id };
            let built = build_segment(segment, need_ids, &missing, index, budget, retry);
            // Counted before the insert, so arrays a test sees are counted.
            #[cfg(test)]
            self.built_segments
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            #[cfg(test)]
            self.built_arrays.fetch_add(
                missing.len() + usize::from(need_ids),
                std::sync::atomic::Ordering::SeqCst,
            );
            let Ok(mut state) = self.state.lock() else {
                return deferred;
            };
            let entry = state.segments.entry(id).or_default();
            if let Some(ids) = built.ids {
                entry.ids = ids;
            }
            for (field, column) in built.columns {
                // Only absent or refused arrays were built (under the claim).
                entry.columns.insert(field, column);
            }
            drop(state);
            drop(claim);
        }
        // Segments a merge or deletion removed never come back. Judge by the
        // newest searcher so a slower, older build cannot drop newer arrays.
        let live: HashSet<SegmentId> = reader
            .searcher()
            .segment_readers()
            .iter()
            .map(SegmentReader::segment_id)
            .collect();
        if let Ok(mut state) = self.state.lock() {
            state.segments.retain(|id, _| live.contains(id));
        }
        deferred
    }
}

/// Whether a segment needs its objectID array and which attribute arrays it
/// lacks, or `None` when it needs nothing or a failure keeps it on the exact
/// ranker. A memory refusal is retried by every later pass: the admit check
/// is one comparison, and a segment still too large stays refused. A build
/// error is not retried; a merge's new segment is built afresh. The last
/// value says whether this retries a refusal.
fn needs(entry: Option<&SegmentRanks>, fields: &[String]) -> Option<(bool, Vec<String>, bool)> {
    fn refused<T>(built: &Built<T>) -> bool {
        matches!(built, Err(CollectorReason::RanksRefused))
    }
    let Some(entry) = entry else {
        return Some((true, fields.to_vec(), false));
    };
    if entry.ids.is_err() && !refused(&entry.ids) {
        return None;
    }
    let missing: Vec<String> = fields
        .iter()
        .filter(|field| entry.columns.get(*field).is_none_or(refused))
        .cloned()
        .collect();
    let need_ids = refused(&entry.ids);
    let retry = need_ids
        || missing
            .iter()
            .any(|field| entry.columns.get(field).is_some_and(refused));
    (need_ids || !missing.is_empty()).then_some((need_ids, missing, retry))
}

/// Releases a build's claim on its segment, also when the build panics.
struct Claim<'a> {
    cache: &'a RankingColumnsCache,
    id: SegmentId,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.cache.state.lock() {
            state.building.remove(&self.id);
        }
        self.cache.released.notify_all();
    }
}

fn build_segment(
    segment: &SegmentReader,
    need_ids: bool,
    missing: &[String],
    index: &str,
    budget: &MemoryObserver,
    retrying_refusal: bool,
) -> SegmentBuild {
    // Every record of the segment is a slot, live or deleted.
    let arrays = missing.len() + usize::from(need_ids);
    let bytes = (segment.max_doc() as usize).saturating_mul(arrays * size_of::<u32>());
    let refused = |cause: CollectorReason| SegmentBuild {
        ids: need_ids.then_some(Err(cause)),
        columns: missing
            .iter()
            .map(|field| (field.clone(), Err(cause)))
            .collect(),
    };
    #[cfg(test)]
    let admits = !test_hooks::injected_refusal(index) && budget.admits(bytes);
    #[cfg(not(test))]
    let admits = budget.admits(bytes);
    if !admits {
        // Logged when the segment first becomes refused, not on each retry:
        // a memory-short host would log on every commit.
        if retrying_refusal {
            return refused(CollectorReason::RanksRefused);
        }
        #[cfg(test)]
        test_hooks::note_refusal_log(index);
        let (heap, limit) = (
            budget.heap_allocated_bytes(),
            budget.system_memory_limit().0,
        );
        return refused(CollectorReason::RanksRefused).logged(
            index,
            segment,
            &format!(
            "memory budget refused {bytes} bytes for {arrays} arrays (heap {heap} of limit {limit})"
        ),
        );
    }
    #[cfg(any(test, feature = "test-support"))]
    test_hooks::checkpoint(index, segment.max_doc());
    let result = (|| -> tantivy::Result<SegmentBuild> {
        #[cfg(test)]
        if test_hooks::injected_failure(index) {
            return Err(tantivy::TantivyError::InvalidArgument(
                "injected rank build failure".into(),
            ));
        }
        let unsupported = CollectorReason::RanksUnsupported;
        let ids = if need_ids {
            Some(id_ranks(segment)?.map(Arc::new).ok_or(unsupported))
        } else {
            None
        };
        let mut columns = Vec::with_capacity(missing.len());
        for field in missing {
            columns.push((
                field.clone(),
                RankingColumn::build(segment, field)?
                    .map(Arc::new)
                    .ok_or(unsupported),
            ));
        }
        Ok(SegmentBuild { ids, columns })
    })();
    match result {
        Ok(built) => {
            if retrying_refusal {
                tracing::info!(
                    "[RANKING {index}] segment {} built after an earlier memory refusal",
                    segment.segment_id().uuid_string()
                );
            }
            built
        }
        Err(error) => refused(CollectorReason::RanksFailed).logged(
            index,
            segment,
            &format!("rank build failed: {error}"),
        ),
    }
}

impl SegmentBuild {
    fn logged(self, index: &str, segment: &SegmentReader, reason: &dyn std::fmt::Display) -> Self {
        tracing::warn!(
            "[RANKING {index}] segment {} ({} records) takes the exact ranker: {reason}",
            segment.segment_id().uuid_string(),
            segment.max_doc()
        );
        self
    }
}

/// Equal ids share an ordinal, and the greatest id takes rank 0. `None`
/// unless every record, deleted ones included, has exactly one id.
fn id_ranks(segment: &SegmentReader) -> tantivy::Result<Option<Vec<u32>>> {
    let Some(SegmentIds(ids)) = SegmentIds::open(segment)? else {
        return Ok(None);
    };
    let last = ids.num_terms().saturating_sub(1) as u64;
    Ok(Some(
        (0..segment.max_doc())
            .map(|doc| (last - ids.ords().first(doc).unwrap_or(last)) as u32)
            .collect(),
    ))
}

/// Attributes ranked by the index's own settings and by the settings of its
/// virtual replicas (including HA replica views), which read this index.
/// Other settings (interleaving, request overrides) find no array for their
/// attributes and take the exact ranker.
pub(crate) fn configured_static_fields(dir: &Path) -> Vec<String> {
    let Ok(own) = IndexSettings::load(dir.join("settings.json")) else {
        return Vec::new();
    };
    let mut all = vec![own.clone()];
    for entry in own.replicas.iter().flatten() {
        if let Ok(crate::index::replica::ReplicaEntry::Virtual(name)) =
            crate::index::replica::parse_replica_entry(entry)
        {
            if let Some(parent) = dir.parent() {
                if let Ok(settings) = IndexSettings::load(parent.join(name).join("settings.json")) {
                    all.push(settings);
                }
            }
        }
    }
    all.extend(
        own.ha_replica_settings
            .iter()
            .flatten()
            .map(|(_, s)| s.clone()),
    );
    let mut fields = BTreeSet::new();
    for settings in &all {
        fields.extend(
            parse_custom_ranking_specs(Some(settings))
                .into_iter()
                .map(|spec| spec.field),
        );
        fields.extend(
            parse_ranking_criteria(Some(settings))
                .into_iter()
                .filter_map(|criterion| match criterion {
                    RankingCriterion::Field(spec) => Some(spec.field),
                    _ => None,
                }),
        );
    }
    fields.into_iter().collect()
}

/// A reload whose new segments have no rank arrays yet. Every reload site
/// chooses where the build runs: `build` on its own thread after the locks
/// a search needs are released, or `spawn` when the caller must not wait
/// (cold open, settings changes, whole-index replacements).
#[must_use = "choose where the rank build runs: build() or spawn()"]
pub struct UnbuiltRanks {
    pub(crate) cache: Arc<RankingColumnsCache>,
    pub(crate) reader: IndexReader,
    pub(crate) dir: PathBuf,
}

impl UnbuiltRanks {
    /// Builds on this thread. The caller waits for the segments lacking
    /// arrays, and also for any segment another build holds: right after a
    /// cold open or settings change, that can be most of a whole-index build.
    pub fn build(self) {
        self.spawn_facet_table();
        self.run_arrays(None);
        self.prepare_default_order();
        let index = self.dir.file_name().unwrap_or_default().to_string_lossy();
        RankingColumnsCache::build_prefixes(
            &Arc::downgrade(&self.cache),
            &self.reader,
            &index,
            MemoryObserver::global(),
        );
    }

    /// On a writer thread after its own commit, which wrote `records`
    /// records: builds here only segments no larger than that (the commit's
    /// own segment), and starts a background build for any larger segment
    /// still lacking arrays (a merge's output, a cold open's or a settings
    /// change's segments) without waiting for it. Searches take the exact
    /// ranker on those segments until it ends.
    pub fn build_own(self, records: u32) {
        if self.run_arrays(Some(records)) {
            self.spawn();
        } else {
            self.spawn_catalog();
            self.spawn_facet_table();
        }
    }

    /// Prepare the primary's known formula with its arrays, off the query
    /// path. Request overrides and other views retain their existing lazy
    /// orders. Writer-owned inline builds do not call this or wait for it.
    fn prepare_default_order(&self) {
        let settings = IndexSettings::load(self.dir.join("settings.json")).unwrap_or_default();
        let plan = super::GlobalRankingPlan::basic("", &[], Some(&settings));
        let (fields, parts) = super::fast::key_parts(&plan);
        let order: Vec<_> = parts
            .iter()
            .filter_map(|part| match part {
                super::fast::Part::Static { column, ascending } => Some((*column, *ascending)),
                _ => None,
            })
            .collect();
        let searcher = self.reader.searcher();
        let Ok(Ok(columns)) = self.cache.lookup(&fields, searcher.segment_readers(), None) else {
            return;
        };
        for columns in columns {
            if let Err(error) = columns.complete_order(&order) {
                tracing::debug!(%error, "configured static order remains unavailable");
            }
        }
    }

    fn run_arrays(&self, inline_limit: Option<u32>) -> bool {
        let index = self
            .dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let fields = configured_static_fields(&self.dir);
        self.cache.build_unseen(
            &self.reader,
            &fields,
            &index,
            MemoryObserver::global(),
            inline_limit,
        )
    }
}

/// One attribute's place of every record among one segment's values, in the
/// order of `compare_ordered_ranking_value` ascending; missing ranks last.
pub(super) struct RankingColumn {
    ranks: Vec<u32>,
    non_missing: u32,
}

/// Distinct values of one column, in that column's own type.
enum Distinct {
    I64(Vec<i64>),
    U64(Vec<u64>),
    F64(Vec<f64>),
    Bool,
    // Final rank per dictionary ordinal.
    Str(Vec<u32>),
}

impl RankingColumn {
    /// `None` when a column cannot reproduce the stored-value order: several
    /// values for one record, or an integer a float column cannot hold.
    fn build(segment: &SegmentReader, field: &str) -> tantivy::Result<Option<Self>> {
        let Some(columns) = open_columns(segment, field)? else {
            return Ok(None);
        };
        if columns
            .iter()
            .any(|column| cardinality(column) == Cardinality::Multivalued)
        {
            return Ok(None);
        }
        let docs = segment.max_doc();
        let mut numbers: Vec<RankingSortValue> = Vec::new();
        let mut distinct = Vec::with_capacity(columns.len());
        let mut texts = 0u32;
        let mut numeric_terms: Vec<(usize, i64)> = Vec::new();
        for column in &columns {
            distinct.push(match column {
                DynamicColumn::I64(c) => {
                    let mut values: Vec<i64> = (0..docs).filter_map(|d| c.first(d)).collect();
                    values.sort_unstable();
                    values.dedup();
                    numbers.extend(values.iter().map(|v| RankingSortValue::Integer(*v)));
                    Distinct::I64(values)
                }
                DynamicColumn::U64(c) => {
                    let mut values: Vec<u64> = (0..docs).filter_map(|d| c.first(d)).collect();
                    values.sort_unstable();
                    values.dedup();
                    // Stored u64 values read back as i64, wrapping past i64::MAX.
                    numbers.extend(values.iter().map(|v| RankingSortValue::Integer(*v as i64)));
                    Distinct::U64(values)
                }
                DynamicColumn::F64(c) => {
                    let mut values: Vec<f64> = (0..docs).filter_map(|d| c.first(d)).collect();
                    values.sort_unstable_by(|a, b| a.total_cmp(b));
                    values.dedup_by(|a, b| a.total_cmp(b).is_eq());
                    // An integer stored with floats may have been rounded: only
                    // the record knows.
                    const EXACT: f64 = (1u64 << 53) as f64;
                    if values.iter().any(|v| v.fract() == 0.0 && v.abs() >= EXACT) {
                        return Ok(None);
                    }
                    numbers.extend(values.iter().map(|v| RankingSortValue::Float(*v)));
                    Distinct::F64(values)
                }
                DynamicColumn::Bool(_) => {
                    numbers.extend([RankingSortValue::Integer(0), RankingSortValue::Integer(1)]);
                    Distinct::Bool
                }
                DynamicColumn::Str(c) => {
                    // Text sorts bytewise, as the dictionary does; numeric
                    // strings rank as integers among the numbers.
                    let mut ranks = Vec::with_capacity(c.num_terms());
                    super::fast_text::visit_text_values(c, |text| {
                        match text.parse::<i64>() {
                            Ok(value) => {
                                numeric_terms.push((ranks.len(), value));
                                numbers.push(RankingSortValue::Integer(value));
                                ranks.push(0);
                            }
                            Err(_) => {
                                ranks.push(texts);
                                texts += 1;
                            }
                        }
                        Ok(())
                    })?;
                    Distinct::Str(ranks)
                }
                _ => return Ok(None),
            });
        }
        numbers.sort_unstable();
        numbers.dedup();
        let base = numbers.len() as u32;
        let rank_of = |value: RankingSortValue| match numbers.binary_search(&value) {
            Ok(rank) => rank as u32,
            Err(_) => unreachable!("every column value was collected"),
        };
        let non_missing = base + texts;
        let mut ranks = vec![non_missing; docs as usize];
        for (column, distinct) in columns.iter().zip(distinct) {
            let mut set = |doc: DocId, rank: u32| -> bool {
                let slot = &mut ranks[doc as usize];
                let free = *slot == non_missing;
                *slot = rank;
                free
            };
            let ok = match (column, distinct) {
                (DynamicColumn::I64(c), Distinct::I64(values)) => {
                    let table: Vec<u32> = values
                        .iter()
                        .map(|v| rank_of(RankingSortValue::Integer(*v)))
                        .collect();
                    (0..docs).all(|d| {
                        c.first(d)
                            .is_none_or(|v| set(d, table[values.binary_search(&v).unwrap()]))
                    })
                }
                (DynamicColumn::U64(c), Distinct::U64(values)) => {
                    let table: Vec<u32> = values
                        .iter()
                        .map(|v| rank_of(RankingSortValue::Integer(*v as i64)))
                        .collect();
                    (0..docs).all(|d| {
                        c.first(d)
                            .is_none_or(|v| set(d, table[values.binary_search(&v).unwrap()]))
                    })
                }
                (DynamicColumn::F64(c), Distinct::F64(values)) => {
                    let table: Vec<u32> = values
                        .iter()
                        .map(|v| rank_of(RankingSortValue::Float(*v)))
                        .collect();
                    (0..docs).all(|d| {
                        c.first(d).is_none_or(|v| {
                            set(
                                d,
                                table[values.binary_search_by(|p| p.total_cmp(&v)).unwrap()],
                            )
                        })
                    })
                }
                (DynamicColumn::Bool(c), Distinct::Bool) => {
                    let table = [
                        rank_of(RankingSortValue::Integer(0)),
                        rank_of(RankingSortValue::Integer(1)),
                    ];
                    (0..docs).all(|d| c.first(d).is_none_or(|v| set(d, table[usize::from(v)])))
                }
                (DynamicColumn::Str(c), Distinct::Str(mut table)) => {
                    for rank in table.iter_mut() {
                        *rank += base;
                    }
                    for &(ord, value) in &numeric_terms {
                        table[ord] = rank_of(RankingSortValue::Integer(value));
                    }
                    (0..docs).all(|d| {
                        c.ords()
                            .first(d)
                            .is_none_or(|ord| set(d, table[ord as usize]))
                    })
                }
                _ => unreachable!("distinct values follow their column"),
            };
            // A record with values in two columns held an array.
            if !ok {
                return Ok(None);
            }
        }
        Ok(Some(Self { ranks, non_missing }))
    }

    pub(super) fn rank(&self, doc: DocId, ascending: bool) -> u32 {
        let rank = self.ranks[doc as usize];
        if ascending || rank >= self.non_missing {
            rank
        } else {
            self.non_missing - 1 - rank
        }
    }
}

fn cardinality(column: &DynamicColumn) -> Cardinality {
    match column {
        DynamicColumn::I64(c) => c.get_cardinality(),
        DynamicColumn::U64(c) => c.get_cardinality(),
        DynamicColumn::F64(c) => c.get_cardinality(),
        DynamicColumn::Bool(c) => c.get_cardinality(),
        DynamicColumn::Str(c) => c.ords().get_cardinality(),
        _ => Cardinality::Multivalued,
    }
}

/// The fast columns of one attribute path, or `None` when objects live under
/// it: such a path can mix scalars and objects in one array.
fn open_columns(
    segment: &SegmentReader,
    field: &str,
) -> tantivy::Result<Option<Vec<DynamicColumn>>> {
    if field.split('.').any(str::is_empty) {
        return Ok(None);
    }
    let fast = segment.fast_fields();
    let name = format!("_json_filter.{field}");
    if !fast.dynamic_subpath_column_handles(&name)?.is_empty() {
        return Ok(None);
    }
    fast.dynamic_column_handles(&name)?
        .into_iter()
        .map(|handle| handle.open())
        .collect::<std::io::Result<Vec<_>>>()
        .map(Some)
        .map_err(Into::into)
}

/// Static values read back from the fast columns, for the few winners whose
/// keys are compared across segments. Opened per query and segment: a cached
/// column would keep the files of merged-away segments mapped.
pub(super) struct StaticValues(Vec<Vec<DynamicColumn>>);

impl StaticValues {
    pub(super) fn open(segment: &SegmentReader, fields: &[String]) -> tantivy::Result<Self> {
        fields
            .iter()
            .map(|field| {
                open_columns(segment, field)?.ok_or_else(|| {
                    tantivy::TantivyError::InvalidArgument(format!(
                        "ranking columns of {field} changed shape"
                    ))
                })
            })
            .collect::<tantivy::Result<_>>()
            .map(Self)
    }

    /// The record's value, as the stored record would rank it.
    pub(super) fn get(&self, field: usize, doc: DocId) -> tantivy::Result<RankingSortValue> {
        for column in &self.0[field] {
            let value = match column {
                DynamicColumn::I64(c) => c.first(doc).map(RankingSortValue::Integer),
                DynamicColumn::U64(c) => c.first(doc).map(|v| RankingSortValue::Integer(v as i64)),
                DynamicColumn::F64(c) => c.first(doc).map(RankingSortValue::Float),
                DynamicColumn::Bool(c) => c
                    .first(doc)
                    .map(|v| RankingSortValue::Integer(i64::from(v))),
                DynamicColumn::Str(c) => match c.ords().first(doc) {
                    Some(ord) => {
                        let mut text = String::new();
                        c.ord_to_str(ord, &mut text)?;
                        Some(match text.parse::<i64>() {
                            Ok(value) => RankingSortValue::Integer(value),
                            Err(_) => RankingSortValue::Text(text),
                        })
                    }
                    None => None,
                },
                _ => None,
            };
            if let Some(value) = value {
                return Ok(value);
            }
        }
        Ok(RankingSortValue::Missing)
    }
}

type StaticOrder = Vec<(String, bool)>;
const MAX_STATIC_ORDERS: usize = 4;

/// A segment's sorted static orders, newest use last, and the orders a
/// background sort is making.
#[derive(Default)]
struct PreparedOrder {
    orders: VecDeque<(StaticOrder, Arc<Vec<DocId>>)>,
    sorting: Vec<StaticOrder>,
}

/// Background order sorts running at once, process-wide, at most.
const MAX_SORTS: usize = 2;
pub(crate) static SORTS: AtomicUsize = AtomicUsize::new(0);

// Sorts run on this thread, lookups here that found no sorted order, and
// this thread's cap on background sorts.
#[cfg(test)]
thread_local! {
    pub(super) static ID_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static FAIL_ID_READS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static SORTED_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    pub(crate) static MISSED_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    pub(crate) static SORT_CAP: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_SORTS) };
}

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
        #[cfg(test)]
        {
            ID_READS.with(|n| n.set(n.get() + 1));
            if FAIL_ID_READS.with(std::cell::Cell::get) {
                return Err(tantivy::TantivyError::InvalidArgument(
                    "injected objectID read failure".into(),
                ));
            }
        }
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

/// One segment's arrays for one request's attributes.
pub(super) struct RankingColumns {
    pub(super) columns: Vec<Arc<RankingColumn>>,
    pub(super) id_ranks: Arc<Vec<u32>>,
    pub(super) fields: Vec<String>,
    ordered: Arc<Mutex<PreparedOrder>>,
}

impl RankingColumns {
    pub(super) fn complete_order(
        &self,
        fields: &[(usize, bool)],
    ) -> tantivy::Result<Arc<Vec<DocId>>> {
        let key: StaticOrder = fields
            .iter()
            .map(|&(column, ascending)| (self.fields[column].clone(), ascending))
            .collect();
        let mut cached = self.ordered.lock().map_err(|_| poisoned())?;
        if let Some(order) = cached.find(&key) {
            return Ok(order);
        }
        let order = Arc::new(sort_order(&self.columns, &self.id_ranks, fields));
        cached.insert(key, Arc::clone(&order));
        Ok(order)
    }

    /// The order when it is sorted; else `None` (the search takes the tags)
    /// and, when there is room, one background thread sorts it, off the
    /// search thread and outside the lock, so a later search finds it. It
    /// never waits: a sort under the lock (`complete_order`) is a miss.
    /// It never evicts: with four orders cached or being sorted, or
    /// `MAX_SORTS` sorts running, no sort starts and this order keeps the
    /// tags, as on main.
    pub(super) fn cached_order(
        &self,
        fields: &[(usize, bool)],
    ) -> tantivy::Result<Option<Arc<Vec<DocId>>>> {
        let key: StaticOrder = fields
            .iter()
            .map(|&(column, ascending)| (self.fields[column].clone(), ascending))
            .collect();
        let mut cached = match self.ordered.try_lock() {
            Ok(cached) => cached,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => return Err(poisoned()),
        };
        if let Some(order) = cached.find(&key) {
            return Ok(Some(order));
        }
        #[cfg(test)]
        MISSED_HERE.with(|missed| missed.set(missed.get() + 1));
        let full = cached.orders.len() + cached.sorting.len() >= MAX_STATIC_ORDERS;
        #[cfg(not(test))]
        let cap = MAX_SORTS;
        #[cfg(test)]
        let cap = SORT_CAP.with(std::cell::Cell::get);
        if full
            || cached.sorting.contains(&key)
            || SORTS
                .fetch_update(SeqCst, SeqCst, |running| {
                    (running < cap).then_some(running + 1)
                })
                .is_err()
        {
            return Ok(None);
        }
        cached.sorting.push(key.clone());
        drop(cached);
        let mark = key.clone();
        let (columns, id_ranks) = (self.columns.clone(), Arc::clone(&self.id_ranks));
        let (ordered, fields) = (Arc::clone(&self.ordered), fields.to_vec());
        let sort = move || {
            let sorted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sort_order(&columns, &id_ranks, &fields)
            }));
            if let Ok(mut cached) = ordered.lock() {
                // Cleared either way, so a later search can retry.
                cached.sorting.retain(|sorting| *sorting != key);
                match sorted {
                    Ok(order) if cached.orders.len() < MAX_STATIC_ORDERS => {
                        cached.orders.push_back((key, Arc::new(order)));
                    }
                    Ok(_) => {}
                    Err(_) => tracing::warn!("static order sort panicked; a later search retries"),
                }
            }
            SORTS.fetch_sub(1, SeqCst);
        };
        if let Err(error) = std::thread::Builder::new()
            .name("static-order".into())
            .spawn(sort)
        {
            tracing::warn!(%error, "static order sort unavailable; this search keeps the tags");
            SORTS.fetch_sub(1, SeqCst);
            let mut cached = self.ordered.lock().map_err(|_| poisoned())?;
            cached.sorting.retain(|sorting| *sorting != mark);
        }
        Ok(None)
    }

    /// Holds the real order lock until the test releases it. The timeout only
    /// prevents a broken test from stranding the thread; `waiting` proves order.
    #[cfg(test)]
    pub(super) fn hold_orders_for_test(
        &self,
    ) -> (
        std::thread::JoinHandle<()>,
        std::sync::mpsc::Sender<()>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let ordered = Arc::clone(&self.ordered);
        let waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = Arc::clone(&waiting);
        let (tx, rx) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = ordered.lock().unwrap();
            held.store(true, SeqCst);
            tx.send(()).unwrap();
            let _ = released.recv_timeout(std::time::Duration::from_secs(20));
            held.store(false, SeqCst);
        });
        rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        (holder, release, waiting)
    }
}

impl PreparedOrder {
    fn find(&mut self, key: &StaticOrder) -> Option<Arc<Vec<DocId>>> {
        let position = self.orders.iter().position(|(k, _)| k == key)?;
        let entry = self.orders.remove(position)?;
        let order = Arc::clone(&entry.1);
        self.orders.push_back(entry);
        Some(order)
    }

    fn insert(&mut self, key: StaticOrder, order: Arc<Vec<DocId>>) {
        if self.orders.len() == MAX_STATIC_ORDERS {
            self.orders.pop_front();
        }
        self.orders.push_back((key, order));
    }
}

/// Every record id of the segment in the static parts' order, then objectID.
fn sort_order(
    columns: &[Arc<RankingColumn>],
    id_ranks: &[u32],
    fields: &[(usize, bool)],
) -> Vec<DocId> {
    #[cfg(test)]
    SORTED_HERE.with(|sorted| sorted.set(sorted.get() + 1));
    let mut order: Vec<_> = (0..id_ranks.len() as u32).collect();
    order.sort_unstable_by(|a, b| {
        for &(column, ascending) in fields {
            let comparison = columns[column]
                .rank(*a, ascending)
                .cmp(&columns[column].rank(*b, ascending));
            if comparison.is_ne() {
                return comparison;
            }
        }
        id_ranks[*a as usize]
            .cmp(&id_ranks[*b as usize])
            .then(a.cmp(b))
    });
    order
}

mod background;
pub(crate) mod facet_table;
#[cfg(test)]
pub(crate) use background::{server_pool, BuildPool};

#[cfg(test)]
pub(crate) use test_hooks::{
    fail_static_rank_builds_for_test, hold_static_rank_builds_for_test,
    hold_static_rank_builds_over_for_test, panic_static_rank_builds_for_test,
    refusal_logs_for_test, refuse_static_rank_builds_for_test, HoldGuard,
};

#[cfg(any(test, feature = "test-support"))]
mod test_hooks;
