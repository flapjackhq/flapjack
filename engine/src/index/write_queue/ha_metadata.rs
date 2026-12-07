//! HA metadata runs on the existing per-index write worker, never waiting on S3.
use super::*;
use crate::index::ha_log::metadata::{MetadataAction, Plan};

pub(super) async fn apply(
    ctx: &WriteQueueContext,
    writer: &mut Option<crate::index::ManagedIndexWriter>,
    pending: &mut Vec<WriteOp>,
    op: &WriteOp,
    action: &MetadataAction,
    cancellation: &WriteQueueCancellation,
) -> crate::error::Result<()> {
    let manager = ctx
        .manager
        .upgrade()
        .ok_or_else(|| crate::FlapjackError::Io("index manager dropped".into()))?;
    #[cfg(any(test, feature = "fault-injection"))]
    metadata_flush_checkpoint(ctx, pending.len()).await?;
    if let Err(error) = flush_pending_batch(ctx, writer, pending, cancellation).await {
        // No metadata append was attempted. Settle this task as well as the
        // preceding document tasks before the worker exits, so a settings
        // operation waiting here cannot strand the engine-wide settings queue.
        finalization::mark_tasks_failed(&ctx.tasks, std::slice::from_ref(&op.task_id), &error);
        ctx.admission_store.remove_task(&op.task_id)?;
        return Err(error);
    }
    mark_task_processing(&ctx.tasks, &op.task_id);
    let before = async {
        let epoch = manager.observe_index_epoch(&ctx.tenant_id)?;
        let admission = manager.guard_index_epoch(&ctx.tenant_id, epoch)?;
        if action.replay.is_none() {
            let generation = ctx
                .tasks
                .get(&op.task_id)
                .and_then(|task| task.ha_registration_generation)
                .ok_or(crate::FlapjackError::WriteAckTimeout)?;
            manager
                .ha_log()
                .ok_or(crate::FlapjackError::WriteAckTimeout)?
                .validate_admission_generation(&ctx.tenant_id, generation)?;
        }
        let path = ctx.base_path.join(&ctx.tenant_id);
        #[allow(unused_mut)]
        let mut plan = Plan::prepare(&path, &action.operation, &action.payload)?;
        if let Plan::Settings(settings) = &plan {
            manager.prepare_ha_replica_settings(&ctx.tenant_id, settings.as_ref().clone())?;
        }
        if let (Plan::ReplaceStage(stage), None) = (&plan, &action.replay) {
            // Another id's part 0 would discard an open job's stage on every
            // peer. Refused here, at the serial admission point, with no row.
            manager
                .ha_replace_jobs()
                .refuse_foreign_stage(&ctx.tenant_id, &stage.id)?;
        }
        let duplicate = plan.prior_stage_sequence(&path, action.replay.is_some())?;
        #[cfg(feature = "vector-search")]
        if action.replay.is_none() && duplicate.is_none() {
            if let Plan::ReplaceStage(stage) = &mut plan {
                let settings = load_write_settings(&ctx.base_path, &ctx.tenant_id)?;
                super::ha_replace::resolve_vectors(
                    &ctx.index,
                    settings.as_ref(),
                    &ctx.tenant_id,
                    stage,
                )
                .await?;
            }
        }
        if matches!(&plan, Plan::Clear | Plan::ReplaceCommit(_)) {
            // Acquire before append: native lock refusal must leave no clear row.
            writer_lifecycle::writer_for_queue(ctx, writer, cancellation).await?;
        }
        let rebuild_settings = if let Plan::Settings(settings) = &plan {
            let previous = load_write_settings(&ctx.base_path, &ctx.tenant_id)?.unwrap_or_default();
            // The one record-rewrite rule, plus any facet-list change, which
            // HA has always rewritten.
            settings.requires_record_rewrite_from(&previous)
                || previous.attributes_for_faceting != settings.attributes_for_faceting
        } else {
            false
        };
        if rebuild_settings {
            // Refuse a native lock before append, but apply no native effect yet.
            writer_lifecycle::writer_for_queue(ctx, writer, cancellation).await?;
        }
        Ok::<_, crate::FlapjackError>((plan, admission, rebuild_settings, duplicate))
    }
    .await;
    let (plan, _admission, rebuild_settings, duplicate) = match before {
        Ok(value) => value,
        Err(error) => {
            if let Some(context) = action.replay.as_ref().and_then(|_| {
                ctx.oplog
                    .as_ref()
                    .and_then(|oplog| oplog.ha_index_context())
            }) {
                // The source row already exists on either worker path. Hold
                // its captured generation; never fail a numbered replay task.
                context.fail_pipeline(&error);
                if context.config().pipeline_enabled() {
                    return Err(error); // Join both pipeline stages and close their writer.
                }
                // The original worker parks, with this task nonterminal. Its
                // replay waiter observes the hold and releases apply_gate; a
                // later removal uses the normal successful drain/close path.
                return Ok(());
            }
            finalization::mark_tasks_failed(&ctx.tasks, std::slice::from_ref(&op.task_id), &error);
            ctx.admission_store.remove_task(&op.task_id)?;
            return Ok(());
        }
    };
    if let Some(sequence) = duplicate {
        // The preceding queued copy has completed its file effect. Its exact
        // row remains the certificate: this retry never creates a second row.
        finish_duplicate(ctx, op, sequence)?;
        return Ok(());
    }
    let mut payload = match &plan {
        Plan::ReplaceStage(stage) if action.replay.is_none() => serde_json::to_value(stage)?,
        _ => action.payload.clone(),
    };
    if action.replay.is_none() {
        let number = match &action.client {
            Some(client) => client.number,
            None => {
                ctx.tasks
                    .get(&op.task_id)
                    .ok_or_else(|| crate::FlapjackError::TaskNotFound(op.task_id.clone()))?
                    .numeric_id
            }
        };
        crate::index::ha_log::task_numbers::TaskFrame {
            number,
            ordinal: 0,
            total: 1,
            eligible: true,
        }
        .insert(&mut payload)?;
    }
    let append = manager.append_ha_metadata_row(
        &ctx.tenant_id,
        &op.task_id,
        &action.operation,
        payload,
        action.replay.as_ref(),
    );
    #[cfg(test)]
    let append =
        writer_lifecycle::pending_checkpoint(&ctx.tenant_id, "ha_metadata_append_wait", append);
    let appended = if ctx
        .oplog
        .as_ref()
        .and_then(|oplog| oplog.ha_pipeline_context())
        .is_some()
    {
        // Cancellation may stop a pending finalization acquisition. Once the
        // receipt exists, its publication below remains one synchronous effect.
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let error = super::ha_pipeline::cancelled_error();
                if action.replay.is_none() {
                    // This future has only awaited finalization. Once acquired,
                    // append runs synchronously through its receipt: cancellation
                    // winning this select proves that no local row was appended.
                    finalization::mark_tasks_failed(&ctx.tasks, std::slice::from_ref(&op.task_id), &error);
                    ctx.admission_store.remove_task(&op.task_id)?;
                } else {
                    // A replay's source row already exists; retain its hold and
                    // ambiguous task evidence even without a new local append.
                    uncertain(ctx, op, &error);
                }
                return Err(error);
            },
            receipt = append => receipt,
        }
    } else {
        append.await
    };
    let mut receipt = match appended {
        Ok(receipt) => receipt,
        Err(error) => {
            uncertain(ctx, op, &error);
            return Err(error);
        }
    };
    // There is no await between append, file publication and its watermark.
    // The receipt fences snapshots and other appends through the complete effect.
    let result = (|| {
        let entry = receipt.read_entry()?;
        #[cfg(any(test, feature = "fault-injection"))]
        metadata_effect_checkpoint(ctx, entry.seq)?;
        if let Some(source) = &action.replay {
            if source.seq != entry.seq {
                return Err(crate::FlapjackError::Io(
                    "HA metadata changed sequence coordinates".into(),
                ));
            }
        }
        if matches!(&plan, Plan::Clear) {
            let active = writer
                .as_mut()
                .ok_or_else(|| crate::FlapjackError::Io("clear writer missing".into()))?;
            active.delete_all_documents()?;
            active.commit()?;
            // A clear leaves no segment to build.
            ctx.index.reload()?.build();
            manager.invalidate_facet_cache(&ctx.tenant_id);
            manager.clear_ha_record_vectors(&ctx.tenant_id)?;
        } else if let Plan::ReplaceCommit(commit) = &plan {
            let active = writer
                .as_mut()
                .ok_or_else(|| crate::FlapjackError::Io("replacement writer missing".into()))?;
            let settings = load_write_settings(&ctx.base_path, &ctx.tenant_id)?;
            super::ha_replace::apply(
                &manager,
                &ctx.index,
                active,
                settings.as_ref(),
                &ctx.tenant_id,
                super::ha_replace::RecordedCommit {
                    commit,
                    sequence: entry.seq,
                    context: ctx
                        .oplog
                        .as_ref()
                        .and_then(|oplog| oplog.ha_index_context())
                        .as_ref(),
                },
            )?;
            manager.invalidate_facet_cache(&ctx.tenant_id);
        } else if let Plan::Settings(settings) = &plan {
            if rebuild_settings {
                let active = writer
                    .as_mut()
                    .ok_or_else(|| crate::FlapjackError::Io("settings writer missing".into()))?;
                if let Err(error) = facet_rebuild::rebuild_facets(
                    ctx,
                    active,
                    &op.task_id,
                    settings,
                    cancellation,
                    true,
                ) {
                    let _ = active.rollback();
                    return Err(error);
                }
                manager.materialize_ha_replica_views(&ctx.tenant_id, settings)?;
            } else {
                plan.apply(&manager, &ctx.tenant_id)?;
            }
        } else {
            plan.apply_entry(&manager, &ctx.tenant_id, entry.seq)?;
        }
        let context = ctx
            .oplog
            .as_ref()
            .and_then(|oplog| oplog.ha_index_context());
        crate::index::ha_log::task_numbers::record_applied_tasks(
            ctx.oplog.as_deref(),
            &ctx.base_path.join(&ctx.tenant_id),
            std::slice::from_ref(&entry),
        )?;
        receipt.commit_effect()?;
        if matches!(&plan, Plan::ReplaceCommit(_)) {
            #[cfg(any(test, feature = "fault-injection"))]
            crate::index::ha_log::replace_commit::checkpoint(entry.seq, "after_watermark")?;
            crate::index::ha_log::replace_commit::cleanup(
                &ctx.base_path.join(&ctx.tenant_id),
                entry.seq,
            )?;
        }
        ctx.admission_store.remove_task(&op.task_id)?;
        if let Some(client) = &action.client {
            let generation = ctx
                .tasks
                .get(&op.task_id)
                .and_then(|task| task.ha_registration_generation);
            for alias in [&client.id, &client.number.to_string()] {
                ctx.tasks.alter(alias, |_, mut task| {
                    if task.id == client.id && task.ha_registration_generation == generation {
                        task.committed_oplog_seqs = Some(Arc::from([entry.seq]));
                        task.received_documents = 1;
                    }
                    task
                });
            }
        }
        let numeric = ctx
            .tasks
            .get(&op.task_id)
            .ok_or_else(|| crate::FlapjackError::TaskNotFound(op.task_id.clone()))?
            .numeric_id
            .to_string();
        for id in [&op.task_id, &numeric] {
            ctx.tasks.alter(id, |_, mut task| {
                task.committed_oplog_seqs = Some(Arc::from([entry.seq]));
                task.status = TaskStatus::Succeeded;
                task.received_documents = 1;
                task.indexed_documents = 1;
                task
            });
        }
        if let Some(context) = context {
            context.publish_applied(entry.seq);
        }
        Ok(())
    })();
    if let Err(error) = &result {
        uncertain(ctx, op, error);
    }
    result
}

fn finish_duplicate(
    ctx: &WriteQueueContext,
    op: &WriteOp,
    sequence: u64,
) -> crate::error::Result<()> {
    let numeric = ctx
        .tasks
        .get(&op.task_id)
        .ok_or_else(|| crate::FlapjackError::TaskNotFound(op.task_id.clone()))?
        .numeric_id
        .to_string();
    ctx.admission_store.remove_task(&op.task_id)?;
    for alias in [&op.task_id, &numeric] {
        ctx.tasks.alter(alias, |_, mut task| {
            task.committed_oplog_seqs = Some(Arc::from([sequence]));
            task.status = TaskStatus::Succeeded;
            task.received_documents = 1;
            task.indexed_documents = 0;
            task
        });
    }
    Ok(())
}

#[track_caller]
fn uncertain(ctx: &WriteQueueContext, op: &WriteOp, error: &crate::FlapjackError) {
    // This is the observed local tail, not a new publication certificate. An
    // append error may leave it unchanged; this task remains uncertified below.
    let sequence = ctx.oplog.as_ref().map(|oplog| oplog.current_seq());
    tracing::error!(
        call_site = %std::panic::Location::caller(),
        task_id = %op.task_id,
        ?sequence,
        %error,
        "HA metadata outcome uncertain"
    );
    #[cfg(any(test, feature = "fault-injection"))]
    if let Err(checkpoint_error) =
        metadata_named_checkpoint(ctx, "FLAPJACK_HA_TEST_METADATA_UNCERTAIN_GATE", 0)
    {
        // The real failure must still hold its generation if a test gate fails.
        tracing::warn!(%checkpoint_error, "metadata uncertainty test gate failed");
    }
    // Locally finished, without a publication certificate: wire task polling
    // remains notPublished. Do not block the global settings worker on S3 or
    // claim a failed/no-row outcome after an uncertain append.
    let numeric = ctx
        .tasks
        .get(&op.task_id)
        .map(|task| task.numeric_id.to_string());
    for id in std::iter::once(op.task_id.as_str()).chain(numeric.as_deref()) {
        ctx.tasks.alter(id, |_, mut task| {
            task.status = TaskStatus::Succeeded;
            task.committed_oplog_seqs = None;
            task
        });
    }
    if let Some(context) = ctx
        .oplog
        .as_ref()
        .and_then(|oplog| oplog.ha_index_context())
    {
        // Also owns isolated restore and stopped replay. Never consult a new
        // registration for this captured worker's uncertain durable effect.
        context.fail_pipeline(error);
        // Record publication owns its cache cleanup under the write guard.
        // Append errors and cancelled appends have not changed vector memory.
        // An error after successful replacement publication can retain its new,
        // matching cache and files; the captured hold prevents serving them.
        // This worker has not completed; its native writer slot may be empty.
    }
}

/// Hold the exact pending-document/metadata boundary in local fault builds.
#[cfg(any(test, feature = "fault-injection"))]
pub(super) async fn metadata_flush_checkpoint(
    ctx: &WriteQueueContext,
    pending: usize,
) -> crate::error::Result<()> {
    if ctx.tenant_id != "docs" {
        return Ok(());
    }
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_METADATA_FLUSH_GATE") else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    std::fs::write(path.with_extension("reached"), pending.to_string())?;
    while !path.with_extension("release").exists() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(())
}

// Pause a received document after queue creation has completed. Reset the
// flush clock after this artificial pause so the next queued metadata action
// can exercise its own preceding-document flush deterministically.
#[cfg(any(test, feature = "fault-injection"))]
pub(super) async fn document_checkpoint(ctx: &WriteQueueContext) -> crate::error::Result<bool> {
    if ctx.tenant_id != "docs" {
        return Ok(false);
    }
    let Some(path) = std::env::var_os("FLAPJACK_HA_TEST_DOCUMENT_GATE") else {
        return Ok(false);
    };
    let path = std::path::PathBuf::from(path);
    std::fs::write(path.with_extension("reached"), b"pending\n")?;
    while !path.with_extension("release").exists() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(true)
}

/// A synchronous crash seam inside the synced metadata publication receipt.
#[cfg(any(test, feature = "fault-injection"))]
fn metadata_effect_checkpoint(ctx: &WriteQueueContext, seq: u64) -> crate::error::Result<()> {
    metadata_named_checkpoint(ctx, "FLAPJACK_HA_TEST_METADATA_EFFECT_GATE", seq)
}

#[cfg(any(test, feature = "fault-injection"))]
pub(super) fn metadata_named_checkpoint(
    ctx: &WriteQueueContext,
    variable: &str,
    seq: u64,
) -> crate::error::Result<()> {
    if ctx.tenant_id != "docs" {
        return Ok(());
    }
    let Some(path) = std::env::var_os(variable) else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    if !path.with_extension("armed").exists() {
        return Ok(());
    }
    std::fs::write(path.with_extension("reached"), seq.to_string())?;
    while !path.with_extension("release").exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

#[cfg(test)]
#[path = "ha_metadata_log_tests.rs"]
mod log_tests;
