//! One native replacement effect shared by the live worker and local recovery.
use super::*;
use crate::index::ha_log::replace_commit::Commit;

pub(crate) fn apply(
    index: &Arc<crate::index::Index>,
    writer: &mut crate::index::ManagedIndexWriter,
    settings: Option<&crate::index::settings::IndexSettings>,
    tenant: &str,
    path: &std::path::Path,
    commit: &Commit,
    sequence: u64,
) -> crate::error::Result<()> {
    // delete_all rewinds the native operation counter. Preserve any preceding
    // recovery writes first, just as the live queue flushes pending documents.
    writer.commit()?;
    writer.delete_all_documents()?;
    let id_field = index.inner().schema().get_field("_id")?;
    #[cfg(feature = "vector-search")]
    let embedders = parse_embedder_configs(settings, tenant);
    #[cfg(not(feature = "vector-search"))]
    let _ = tenant;
    for part in 0..commit.parts {
        for record in commit.read_part(path, part)?.records {
            let document = Document::from_json(&record)?;
            let mut prepared = PreparedWriteOperation::new(String::new(), String::new());
            prepare_document_write(
                &mut WritePreparationContext {
                    index,
                    settings,
                    writer,
                    id_field,
                    #[cfg(feature = "vector-search")]
                    embedder_configs: &embedders,
                },
                &mut prepared,
                document,
                // Validate and convert before staging any delete. A rejected
                // later duplicate must not erase its earlier accepted record.
                DocumentWriteMode::Add,
            );
            for (id, _, native) in prepared.valid_docs {
                writer.delete_term(tantivy::Term::from_field_text(id_field, &id));
                writer.add_document(native)?;
            }
            // These preparation-only rows/vectors are intentionally not logged
            // or installed; the sole persistent operation is replace_commit.
        }
    }
    #[cfg(any(test, feature = "fault-injection"))]
    crate::index::ha_log::replace_commit::checkpoint(sequence, "before_commit")?;
    writer.commit()?;
    index.reader().reload()?;
    index.invalidate_searchable_paths_cache();
    #[cfg(any(test, feature = "fault-injection"))]
    crate::index::ha_log::replace_commit::checkpoint(sequence, "after_commit")?;
    commit.write_marker(path, sequence)?;
    Ok(())
}
