//! Real Directory injection for cross-crate writer-lifecycle HTTP tests.
use super::*;

impl IndexManager {
    /// Start the real sampler's window at the measured writes, after seed setup.
    pub fn reset_backpressure_sampler_for_test_support(&self, name: &str) {
        crate::index::write_queue::backpressure::remove_tenant_state(&self.base_path, name);
    }

    /// Observe real shared-budget contention without replacing its handoff.
    pub fn writer_waiter_present_for_test_support(&self, name: &str) -> Result<bool> {
        Ok(self
            .get_or_load(name)?
            .memory_budget()
            .writer_waiter_handoff()
            .is_some())
    }

    /// Install a fixture directory before this tenant has any write worker.
    pub fn install_directory_for_test_support(
        &self,
        name: &str,
        directory: Box<dyn tantivy::Directory>,
        budget: Arc<crate::index::memory::MemoryBudget>,
    ) -> Result<()> {
        assert!(!self.write_queues.contains_key(name));
        let mut index = Index::open_with_budget(self.base_path.join(name), budget)?;
        index.inner = tantivy::Index::open(directory)?;
        Index::register_tokenizers(&index.inner, true, &[], "", &[], None);
        index.reader = index
            .inner
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()?;
        self.cache_loaded_index(name, Arc::new(index));
        Ok(())
    }
}
