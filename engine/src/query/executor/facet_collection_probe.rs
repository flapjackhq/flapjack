//! Test-only, segment-scoped counts of actual facet collection calls.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tantivy::index::SegmentId;

static CALLS: LazyLock<Mutex<HashMap<SegmentId, Arc<AtomicU64>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn counter(segment: SegmentId) -> Arc<AtomicU64> {
    Arc::clone(CALLS.lock().unwrap().entry(segment).or_default())
}

pub(super) fn subscribed(segment: SegmentId) -> Option<Arc<AtomicU64>> {
    CALLS.lock().unwrap().get(&segment).cloned()
}

impl crate::IndexManager {
    /// Subscribe to and sum actual facet collection calls for this reader.
    pub fn facet_collection_calls_for_test(&self, tenant: &str) -> u64 {
        self.get_or_load(tenant)
            .unwrap()
            .reader()
            .searcher()
            .segment_readers()
            .iter()
            .map(|reader| counter(reader.segment_id()).load(Ordering::Relaxed))
            .sum()
    }
}
