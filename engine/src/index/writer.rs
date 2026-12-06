use crate::index::memory::WriterGuard;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};
use tantivy::merge_policy::{LogMergePolicy, MergePolicy};

pub(crate) type SharedMergePolicy = Arc<Mutex<Arc<dyn MergePolicy>>>;

pub(crate) fn shared_merge_policy() -> SharedMergePolicy {
    let policy: Arc<dyn MergePolicy> = Arc::new(LogMergePolicy::default());
    Arc::new(Mutex::new(policy))
}

pub struct ManagedIndexWriter {
    inner: tantivy::IndexWriter,
    _guard: WriterGuard,
    merge_policy: SharedMergePolicy,
}

impl ManagedIndexWriter {
    pub(crate) fn new(
        inner: tantivy::IndexWriter,
        guard: WriterGuard,
        merge_policy: SharedMergePolicy,
    ) -> Self {
        *merge_policy
            .lock()
            .expect("writer merge policy lock poisoned") = inner.get_merge_policy();
        ManagedIndexWriter {
            inner,
            _guard: guard,
            merge_policy,
        }
    }

    /// Observe the exact policy installed on the writer, including overrides.
    pub fn set_merge_policy(&self, policy: Box<dyn MergePolicy>) {
        let mut observed = self
            .merge_policy
            .lock()
            .expect("writer merge policy lock poisoned");
        self.inner.set_merge_policy(policy);
        *observed = self.inner.get_merge_policy();
    }

    pub(crate) fn wait_merging_threads(self) -> crate::error::Result<()> {
        let ManagedIndexWriter { inner, _guard, .. } = self;
        // Keep the budget slot until merge threads have finished writing files.
        let result = inner
            .wait_merging_threads()
            .map_err(|error| crate::error::FlapjackError::Tantivy(error.to_string()));
        drop(_guard);
        result
    }
}

impl Deref for ManagedIndexWriter {
    type Target = tantivy::IndexWriter;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for ManagedIndexWriter {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_policy_observation_shares_the_actual_writer_object() {
        let root = tempfile::TempDir::new().unwrap();
        let index = crate::index::Index::create_in_dir(root.path().join("source")).unwrap();
        let writer = index.writer().unwrap();
        assert!(Arc::ptr_eq(
            &writer.get_merge_policy(),
            &index.writer_merge_policy().unwrap()
        ));
        let mut configured = LogMergePolicy::default();
        configured.set_min_num_segments(64);
        configured.set_max_docs_before_merge(1);
        writer.set_merge_policy(Box::new(configured));
        assert!(Arc::ptr_eq(
            &writer.get_merge_policy(),
            &index.writer_merge_policy().unwrap()
        ));
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        assert!(Arc::ptr_eq(
            &writer.get_merge_policy(),
            &index.writer_merge_policy().unwrap()
        ));
    }
}
