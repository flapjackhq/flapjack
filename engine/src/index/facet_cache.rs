//! Shared facet entries and their running admission byte count.
use super::{FacetCacheEntry, FacetCacheKey};
use dashmap::DashMap;
use std::sync::Mutex;

/// The same map shared by searches, write invalidation and memory pressure.
/// Account every mutation so admissions never rescan payloads for a byte total.
#[derive(Default)]
pub struct FacetCache {
    entries: DashMap<FacetCacheKey, FacetCacheEntry>,
    bytes: Mutex<usize>,
}

impl FacetCache {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains_key(&self, key: &FacetCacheKey) -> bool {
        self.entries.contains_key(key)
    }

    pub fn get(
        &self,
        key: &FacetCacheKey,
    ) -> Option<dashmap::mapref::one::Ref<'_, FacetCacheKey, FacetCacheEntry>> {
        self.entries.get(key)
    }

    pub fn iter(&self) -> dashmap::iter::Iter<'_, FacetCacheKey, FacetCacheEntry> {
        self.entries.iter()
    }

    pub fn insert(&self, key: FacetCacheKey, value: FacetCacheEntry) -> Option<FacetCacheEntry> {
        let mut bytes = self.bytes.lock().unwrap();
        let size = value.5;
        let previous = self.entries.insert(key, value);
        *bytes = *bytes - previous.as_ref().map_or(0, |entry| entry.5) + size;
        drop(bytes);
        previous
    }

    pub fn remove(&self, key: &FacetCacheKey) -> Option<(FacetCacheKey, FacetCacheEntry)> {
        let mut bytes = self.bytes.lock().unwrap();
        let removed = self.entries.remove(key);
        *bytes -= removed.as_ref().map_or(0, |(_, entry)| entry.5);
        removed
    }

    pub fn retain(&self, mut keep: impl FnMut(&FacetCacheKey, &FacetCacheEntry) -> bool) {
        let mut retired = Vec::with_capacity(self.entries.len());
        let mut bytes = self.bytes.lock().unwrap();
        self.entries.retain(|key, value| {
            if keep(key, value) {
                true
            } else {
                *bytes -= value.5;
                retired.push(std::sync::Arc::clone(value));
                false
            }
        });
        drop(bytes);
        // Large payloads are destroyed after releasing the accounting lock.
        drop(retired);
    }

    pub fn clear(&self) {
        self.retain(|_, _| false);
    }

    /// The caller has already copied the payload and key. Only map operations,
    /// an oldest-entry scan and running byte arithmetic hold this lock.
    pub(crate) fn admit(
        &self,
        key: FacetCacheKey,
        value: FacetCacheEntry,
        cap: usize,
        byte_cap: usize,
    ) {
        if cap == 0 || value.5 > byte_cap {
            return;
        }
        let mut retired = Vec::with_capacity(self.entries.len().max(cap) + 1);
        let Ok(mut bytes) = self.bytes.lock() else {
            return;
        };
        if let Some((_, previous)) = self.entries.remove(&key) {
            *bytes -= previous.5;
            retired.push(previous);
        }
        while self.entries.len() >= cap || *bytes + value.5 > byte_cap {
            // Clone one selected key, never clone/sort the whole key set.
            let oldest = self
                .entries
                .iter()
                .min_by_key(|entry| entry.0)
                .map(|entry| entry.key().clone());
            let Some(oldest) = oldest else {
                break;
            };
            if let Some((_, previous)) = self.entries.remove(&oldest) {
                *bytes -= previous.5;
                retired.push(previous);
            }
        }
        *bytes += value.5;
        self.entries.insert(key, value);
        drop(bytes);
        drop(retired);
    }

    #[cfg(test)]
    pub(crate) fn estimated_bytes(&self) -> usize {
        *self.bytes.lock().unwrap()
    }
}
