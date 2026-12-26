//! Actions which resolve only after the preceding numbered work is visible.
use super::*;
use crate::error::{FlapjackError, Result};

/// The channel owner calls this only after draining earlier APPLY work. The
/// reader is the worker's canonical index, never a separately opened manager view.
pub(super) fn delete_query_actions(
    ctx: &WriteQueueContext,
    filter: &str,
    max_matches: usize,
) -> Result<Vec<WriteAction>> {
    let filter = crate::filter_parser::parse_filter(filter)
        .map_err(|error| FlapjackError::InvalidQuery(format!("Filter parse error: {error}")))?;
    let settings = load_write_settings(&ctx.base_path, &ctx.tenant_id)?;
    let schema = ctx.index.inner().schema();
    let query =
        crate::query::FilterCompiler::new(schema).compile_exact(&filter, settings.as_ref())?;
    let searcher = ctx.index.reader().searcher();
    let ids = crate::IndexManager::matching_object_ids_on_searcher(
        &searcher,
        query.as_ref(),
        Some(max_matches),
    )?
    .ok_or(FlapjackError::HaOperationRefused)?;
    Ok(ids.into_iter().map(WriteAction::Delete).collect())
}

/// Zero-row authority is checked by the existing confirmation owner after this
/// ordered mark: confirmed tail, a full next-slot probe, then generation admit.
pub(super) fn mark_noop(ctx: &WriteQueueContext, task: &str) -> Result<()> {
    let numeric = mark_task_processing(&ctx.tasks, task);
    let tail = ctx.oplog.as_ref().map_or(0, |oplog| oplog.current_seq());
    ctx.admission_store.remove_task(task)?;
    for id in [task, numeric.as_str()] {
        ctx.tasks.alter(id, |_, mut info| {
            info.received_documents = 0;
            info.indexed_documents = 0;
            info.committed_oplog_seqs = Some(Arc::from([]));
            info.ha_noop_source_seq = Some(tail);
            info.status = TaskStatus::Succeeded;
            info
        });
    }
    Ok(())
}
