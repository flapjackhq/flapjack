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

    /// Flush all pending stamped work before clear. The native writer owns its
    /// queues and stamps, so no wrapper flag can omit a mutator reached by Deref.
    pub fn delete_all_documents(&mut self) -> tantivy::Result<tantivy::Opstamp> {
        self.inner.clear_pending_and_committed_documents()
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
    #[test]
    fn clear_after_delete_only_tail_preserves_body_and_increasing_stamps() {
        for add_first in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let index = crate::index::Index::create_in_dir(root.path().join("docs")).unwrap();
            let mut writer = index.writer().unwrap();
            let id = index.inner().schema().get_field("_id").unwrap();
            let doc = crate::types::Document::from_json(
                &serde_json::json!({"objectID":"same","title":"after-clear"}),
            )
            .unwrap();
            if add_first {
                let old = crate::types::Document::from_json(
                    &serde_json::json!({"objectID":"same","title":"before-clear"}),
                )
                .unwrap();
                writer
                    .add_document(index.converter().to_tantivy(&old, None).unwrap())
                    .unwrap();
            }
            let mut before = 0;
            for name in ["a", "b", "same"] {
                before = writer.delete_term(tantivy::Term::from_field_text(id, name));
            }
            let clear = writer.delete_all_documents().unwrap();
            writer.delete_term(tantivy::Term::from_field_text(id, "same"));
            let after = writer
                .add_document(index.converter().to_tantivy(&doc, None).unwrap())
                .unwrap();
            writer.commit().unwrap();
            index.reload().unwrap().build();
            let searcher = index.reader().searcher();
            let matches = searcher
                .search(
                    &tantivy::query::TermQuery::new(
                        tantivy::Term::from_field_text(id, "same"),
                        tantivy::schema::IndexRecordOption::Basic,
                    ),
                    &tantivy::collector::DocSetCollector,
                )
                .unwrap();
            assert_eq!(matches.len(), 1, "add_first={add_first}");
            let stored = searcher.doc(*matches.iter().next().unwrap()).unwrap();
            let body = index
                .converter()
                .from_tantivy(stored, &index.inner().schema(), "same".into())
                .unwrap()
                .to_json();
            assert_eq!(body["title"], "after-clear");
            assert_eq!(searcher.num_docs(), 1);
            assert!(
                clear > before,
                "clear rewound stamped work: before={before},clear={clear},add_first={add_first}"
            );
            assert!(after >= clear);
        }
    }

    #[test]
    fn clear_discards_uncommitted_tail_adds_and_preserves_policy() {
        for save_after_clear in [false, true] {
            let root = tempfile::TempDir::new().unwrap();
            let index = crate::index::Index::create_in_dir(root.path().join("docs")).unwrap();
            let mut writer = index.writer().unwrap();
            writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
            let policy = writer.get_merge_policy();
            let make = |title: &str| {
                crate::types::Document::from_json(
                    &serde_json::json!({"objectID":"same","title":title}),
                )
                .unwrap()
            };
            writer
                .add_document(
                    index
                        .converter()
                        .to_tantivy(&make("committed"), None)
                        .unwrap(),
                )
                .unwrap();
            writer.commit().unwrap();
            writer
                .add_document(
                    index
                        .converter()
                        .to_tantivy(&make("buffered"), None)
                        .unwrap(),
                )
                .unwrap();
            writer.delete_all_documents().unwrap();
            writer.delete_all_documents().unwrap();
            assert!(Arc::ptr_eq(&policy, &writer.get_merge_policy()));
            if save_after_clear {
                writer
                    .add_document(
                        index
                            .converter()
                            .to_tantivy(&make("after-clear"), None)
                            .unwrap(),
                    )
                    .unwrap();
            }
            writer.commit().unwrap();
            index.reload().unwrap().build();
            let searcher = index.reader().searcher();
            let addresses = searcher
                .search(
                    &tantivy::query::AllQuery,
                    &tantivy::collector::DocSetCollector,
                )
                .unwrap();
            for address in addresses {
                let stored = searcher.doc(address).unwrap();
                let body = index
                    .converter()
                    .from_tantivy(stored, &index.inner().schema(), String::new())
                    .unwrap()
                    .to_json();

                assert_eq!(body["title"], "after-clear");
            }
            let id = index.inner().schema().get_field("_id").unwrap();
            let by_id = tantivy::query::TermQuery::new(
                tantivy::Term::from_field_text(id, "same"),
                tantivy::schema::IndexRecordOption::Basic,
            );
            assert_eq!(
                searcher.search(&by_id, &tantivy::collector::Count).unwrap(),
                usize::from(save_after_clear)
            );
            assert_eq!(
                index.reader().searcher().num_docs(),
                u64::from(save_after_clear),
                "save_after_clear={save_after_clear}"
            );
            assert!(writer
                .get_merge_policy()
                .compute_merge_candidates(&index.inner().searchable_segment_metas().unwrap())
                .is_empty());
            assert!(Arc::ptr_eq(
                &writer.get_merge_policy(),
                &index.writer_merge_policy().unwrap()
            ));
        }
    }
}
