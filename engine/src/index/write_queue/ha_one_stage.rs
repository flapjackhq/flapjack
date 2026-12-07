//! One-stage HA cache mutation, native commit and failure cleanup share one guard.
use super::*;

enum Completion {
    Committed(u64),
    Compensated(crate::FlapjackError),
}

pub(super) fn commit(
    ctx: &WriteQueueContext,
    finalization_context: &WriteFinalizationContext<'_>,
    writer: &mut crate::index::ManagedIndexWriter,
    batch: &mut PreparedWriteBatch,
    permit: &mut Option<crate::index::oplog::OpLogFinalizationPermit>,
    floor: Option<u64>,
    tasks: &[String],
) -> crate::error::Result<()> {
    let context = ctx
        .oplog
        .as_ref()
        .and_then(|log| log.ha_index_context())
        .ok_or(crate::FlapjackError::WriteAckTimeout)?;
    let manager = ctx
        .manager
        .upgrade()
        .ok_or(crate::FlapjackError::WriteAckTimeout)?;
    let completion =
        ha_publication::publish_with_guard(&manager, &ctx.tenant_id, Some(&context), |_guard| {
            let native =
                vectors::apply_deferred_vectors(finalization_context, &mut batch.operations)
                    .and_then(|()| {
                        finalization::commit_writer_with_panic_guard(
                            writer,
                            &ctx.tenant_id,
                            batch.added_count,
                            batch.deleted_count,
                            batch.rejected_count,
                        )
                    });
            let build_secs = match native {
                Ok(build_secs) => build_secs,
                Err(error) => {
                    let error = settle_failed_batch(ctx, permit, floor, tasks, error, || {
                        finalization_context
                            .vector_undo
                            .rollback(&ctx.vector_ctx.vector_indices, &ctx.tenant_id)
                    })?;
                    // A fully retracted pre-commit batch needs no generation hold.
                    return Ok(Completion::Compensated(error));
                }
            };
            finalization_context.vector_undo.commit();
            finalization::publish_ha_search_state(
                finalization_context,
                &batch.operations,
                build_secs,
            )?;
            Ok(Completion::Committed(build_secs))
        })?;
    match completion {
        Completion::Committed(build_secs) => {
            // Keep the existing single version/task transaction; only its place
            // moves. Searches can read the coherent native view during its sync.
            if let Err(error) = publish_committed_batch(
                finalization_context,
                permit.as_ref(),
                &batch.operations,
                build_secs,
                tasks,
                true,
            ) {
                return ha_publication::publish(&manager, &ctx.tenant_id, Some(&context), || {
                    Err(error)
                });
            }
            if let Some(permit) = permit {
                permit.mark_safe();
            }
            Ok(())
        }
        Completion::Compensated(error) => Err(error),
    }
}
