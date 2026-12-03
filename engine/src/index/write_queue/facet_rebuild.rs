//! Ordered facet maintenance over one complete reader snapshot.
use super::*;
use crate::index::settings::IndexSettings;

pub(super) fn rebuild_facets(
    ctx: &WriteQueueContext,
    writer: &mut crate::index::ManagedIndexWriter,
    task_id: &str,
    requested: &IndexSettings,
    cancellation: &WriteQueueCancellation,
    publish_settings: bool,
) -> crate::error::Result<()> {
    mark_task_processing(&ctx.tasks, task_id);
    let previous = load_write_settings(&ctx.base_path, &ctx.tenant_id)?.unwrap_or_default();
    // Pending writes were committed by the caller. Recreate the writer's
    // segment analyzers before rewriting with a new language configuration.
    // HA metadata retains its separate settings-publication owner.
    let languages_changed =
        publish_settings && previous.index_languages != requested.index_languages;
    let configure = |settings: &IndexSettings| {
        ctx.index.reconfigure_tokenizers(
            &settings.index_languages,
            &settings.separators_to_index.chars().collect::<Vec<_>>(),
            &settings.keep_diacritics_on_characters,
            &IndexSettings::flatten_custom_normalization(settings),
        );
    };
    if languages_changed {
        configure(requested);
        if let Err(error) = writer.rollback() {
            configure(&previous);
            return Err(error.into());
        }
    }
    let result = rebuild_documents(
        ctx,
        writer,
        task_id,
        requested,
        cancellation,
        publish_settings,
        &previous,
    );
    if languages_changed && result.is_err() {
        configure(&previous);
    }
    result
}

fn rebuild_documents(
    ctx: &WriteQueueContext,
    writer: &mut crate::index::ManagedIndexWriter,
    task_id: &str,
    requested: &IndexSettings,
    cancellation: &WriteQueueCancellation,
    publish_settings: bool,
    previous: &IndexSettings,
) -> crate::error::Result<()> {
    let manager = ctx
        .manager
        .upgrade()
        .ok_or_else(|| crate::FlapjackError::Io("index manager dropped".into()))?;
    let mut indexing = requested.clone();
    // A query that captured the old settings may acquire the new searcher.
    // Keep both facet sets in that snapshot so either settings version is exact.
    for facet in &previous.attributes_for_faceting {
        if !indexing.attributes_for_faceting.contains(facet) {
            indexing.attributes_for_faceting.push(facet.clone());
        }
    }
    let searcher = ctx.index.reader().searcher();
    let schema = ctx.index.inner().schema();
    let id_field = schema.get_field("_id")?;
    let converter = ctx.index.converter();
    let mut count = 0;
    // Stream stored records, rather than paging offset-sized TopDocs heaps or
    // buffering the index. The single writer orders concurrent mutations after us.
    for segment in searcher.segment_readers() {
        let store = segment.get_store_reader(8)?;
        for doc_id in 0..segment.max_doc() {
            if cancellation.is_cancelled() {
                return Err(crate::FlapjackError::Io("facet rebuild cancelled".into()));
            }
            if segment.is_deleted(doc_id) {
                continue;
            }
            let stored: tantivy::TantivyDocument = store.get(doc_id)?;
            let document = converter.from_tantivy(stored, &schema, String::new())?;
            writer.delete_term(tantivy::Term::from_field_text(id_field, &document.id));
            writer.add_document(converter.to_tantivy(&document, Some(&indexing))?)?;
            count += 1;
        }
    }
    #[cfg(any(debug_assertions, test, feature = "test-support"))]
    if let Some(delay) = write_queue_test_commit_delay(&ctx.tenant_id) {
        std::thread::sleep(delay);
    }
    finalization::commit_writer_with_panic_guard(writer, &ctx.tenant_id, count, count, 0)?;
    // Do not expose new settings until their entire facet snapshot is durable.
    let _snapshot = ctx
        .index
        .settings_snapshot_lock
        .write()
        .map_err(|_| crate::FlapjackError::Io("settings snapshot lock poisoned".into()))?;
    ctx.index.reader().reload()?;
    if publish_settings {
        requested.save(ctx.base_path.join(&ctx.tenant_id).join("settings.json"))?;
        manager.invalidate_settings_cache(&ctx.tenant_id);
        manager.invalidate_facet_cache(&ctx.tenant_id);
        ctx.index.invalidate_searchable_paths_cache();
    }
    let numeric = ctx
        .tasks
        .get(task_id)
        .map(|task| task.numeric_id.to_string())
        .unwrap();
    for alias in [task_id, numeric.as_str()] {
        ctx.tasks.alter(alias, |_, mut task| {
            task.received_documents = count;
            task.indexed_documents = count;
            task
        });
    }
    Ok(())
}
