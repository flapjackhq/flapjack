//! Complete HA settings effects before startup publishes the recovered watermark.
use super::*;
use crate::index::ha_log::metadata::Plan;
use crate::index::oplog::OpLogEntry;

impl IndexManager {
    pub(super) fn recover_ha_settings(
        &self,
        tenant: &str,
        path: &Path,
        index: &Arc<Index>,
        ops: &[OpLogEntry],
    ) -> Result<()> {
        for entry in ops.iter().filter(|entry| entry.op_type == "settings") {
            let Plan::Settings(requested) = Plan::prepare(path, &entry.op_type, &entry.payload)?
            else {
                unreachable!("settings operation has a settings plan");
            };
            let file = path.join("settings.json");
            let previous = if file.exists() {
                IndexSettings::load(&file)?
            } else {
                IndexSettings::default()
            };
            // File equality is not a completion certificate for an uncommitted
            // row. Rebuild on every retry, including recovery from older engines.
            let mut writer = index.writer()?;
            index.reconfigure_tokenizers(
                &requested.index_languages,
                &requested.separators_to_index.chars().collect::<Vec<_>>(),
                &requested.keep_diacritics_on_characters,
                &IndexSettings::flatten_custom_normalization(&requested),
            );
            // Reset cached segment analyzers, as in the live ordered worker.
            writer.rollback()?;
            let mut indexing = (*requested).clone();
            for facet in &previous.attributes_for_faceting {
                if !indexing.attributes_for_faceting.contains(facet) {
                    indexing.attributes_for_faceting.push(facet.clone());
                }
            }
            let searcher = index.reader().searcher();
            let schema = index.inner().schema();
            let id = schema.get_field("_id")?;
            for segment in searcher.segment_readers() {
                let store = segment.get_store_reader(8)?;
                for doc_id in 0..segment.max_doc() {
                    if segment.is_deleted(doc_id) {
                        continue;
                    }
                    let stored: tantivy::TantivyDocument = store.get(doc_id)?;
                    let document =
                        index
                            .converter()
                            .from_tantivy(stored, &schema, String::new())?;
                    writer.delete_term(tantivy::Term::from_field_text(id, &document.id));
                    writer
                        .add_document(index.converter().to_tantivy(&document, Some(&indexing))?)?;
                }
            }
            writer.commit()?;
            // A settings rewrite of every record, during catch-up: build on
            // another thread.
            index.reload()?.spawn();
            // A kill before this save repeats the rebuild; after it the native
            // commit is already durable. The caller advances committed_seq last.
            // Startup catch-up runs before the manager's HA owner is installed.
            // Use the canonical publisher here, not a later cold-load hook:
            // validate names and materialize every view before the watermark.
            self.apply_ha_replica_settings(tenant, &requested)?;
            index.invalidate_searchable_paths_cache();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::oplog::{OpLog, OpLogOperation, OpLogOrigin};

    #[tokio::test]
    #[serial_test::serial]
    async fn slice4_a5_same_disk_recovery_raises_floor_above_unuploaded_client_number() {
        struct Flag(Option<std::ffi::OsString>);
        impl Drop for Flag {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("FLAPJACK_HA_S3_LOG", value),
                    None => std::env::remove_var("FLAPJACK_HA_S3_LOG"),
                }
            }
        }
        let _flag = Flag(std::env::var_os("FLAPJACK_HA_S3_LOG"));
        std::env::set_var("FLAPJACK_HA_S3_LOG", "1");
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("docs");
        std::fs::create_dir(&path).unwrap();
        let schema = crate::index::schema::Schema::builder().build();
        let index = Arc::new(Index::create(&path, schema).unwrap());
        let settings = IndexSettings::default();
        settings.save(path.join("settings.json")).unwrap();
        // Before HaLog installation, the canonical recovery predicate uses the
        // enabled flag and durable journal's presence, not in-memory task state.
        std::fs::write(path.join(crate::index::ha_log::STATE_FILE), b"{}").unwrap();
        let observed = chrono::Utc::now().timestamp_millis() + 600_000;
        let mut payload = serde_json::to_value(settings).unwrap();
        crate::index::ha_log::task_numbers::TaskFrame {
            number: observed,
            ordinal: 0,
            total: 1,
            eligible: true,
        }
        .insert(&mut payload)
        .unwrap();
        let oplog = OpLog::open(&path.join("oplog"), "docs", "local-node").unwrap();
        oplog
            .append_operations_for_task(
                "unuploaded-settings",
                vec![OpLogOperation::replicated(
                    "settings",
                    payload,
                    OpLogOrigin::new(1, "local-node"),
                )],
            )
            .unwrap();
        drop(oplog);
        let manager = IndexManager::new_with_node_id(root.path(), "local-node");
        manager
            .next_task_numeric_id
            .store(observed, AtomicOrdering::Release);
        manager.recover_from_oplog("docs", &index, &path).unwrap();
        assert_eq!(crate::index::oplog::read_committed_seq(&path), 1);
        assert!(
            manager.get_task(&format!("task_docs_{observed}")).is_err(),
            "restart does not reconstruct a client task map"
        );
        assert!(
            manager.next_numeric_task_id() > observed,
            "recovered unuploaded task number was reused"
        );
        manager.graceful_shutdown().await;
    }
}
